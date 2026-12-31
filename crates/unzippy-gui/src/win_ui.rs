use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use unzippy::extract::{ExtractOptions, ExtractStats, ProgressMode, ProgressState, run_with_progress};
use unzippy::plan::validate_default_dest_stem;
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    CreateFontW, CreateSolidBrush, DeleteObject, FW_NORMAL, FW_SEMIBOLD, HBRUSH, HDC, HFONT,
    SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::{
    BST_CHECKED, BST_UNCHECKED, ICC_PROGRESS_CLASS, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX,
    InitCommonControlsEx, PBM_SETPOS, PBM_SETRANGE32, PROGRESS_CLASSW,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows_sys::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows_sys::Win32::UI::Shell::{
    FOS_ALLOWMULTISELECT, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CW_USEDEFAULT,
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, ES_PASSWORD,
    GWLP_USERDATA, GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowTextLengthW,
    GetWindowTextW, IDC_ARROW, IsDialogMessageW, KillTimer, LoadCursorW, MB_ICONERROR,
    MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_YESNOCANCEL, MSG, MessageBoxW, PostMessageW,
    PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOW, SendMessageW, SetTimer,
    SetWindowLongPtrW, SetWindowTextW, ShowWindow, TranslateMessage, WM_APP, WM_CLOSE, WM_COMMAND,
    WM_CTLCOLORBTN, WM_CTLCOLORSTATIC, WM_DESTROY, WM_SETFONT, WM_TIMER, WNDCLASSEXW, WS_BORDER,
    WS_CAPTION, WS_CHILD, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};
use windows_sys::core::{GUID, PWSTR};

use crate::cli::ExtractMode;
use crate::win_reg::{
    add_dir_to_user_path, install_shell_integration, is_dark_mode, uninstall_shell_integration,
};

const WM_APP_DONE: u32 = WM_APP + 1;
const TIMER_TICK: usize = 1;
const SHOW_DELAY: Duration = Duration::from_millis(300);

const ID_HEADER: isize = 101;
const ID_DEST: isize = 102;
const ID_BAR: isize = 103;
const ID_STATS: isize = 104;
const ID_OPEN_CHK: isize = 105;
const ID_CANCEL: isize = 106;

const ID_BTN_EXTRACT: isize = 201;
const ID_BTN_INSTALL: isize = 202;
const ID_BTN_UNINSTALL: isize = 203;
const ID_BTN_CLOSE: isize = 204;

const CLSID_FILE_OPEN_DIALOG: GUID = GUID {
    data1: 0xDC1C_5A9C,
    data2: 0xE88A,
    data3: 0x4DDE,
    data4: [0xA5, 0xA1, 0x60, 0xF8, 0x2A, 0x20, 0xAE, 0xF7],
};
const IID_IFILE_OPEN_DIALOG: GUID = GUID {
    data1: 0xD57C_7288,
    data2: 0xD4AD,
    data3: 0x4768,
    data4: [0xBE, 0x02, 0x9D, 0x96, 0x95, 0x32, 0xD9, 0x60],
};

#[repr(C)]
struct ComObj {
    vtbl: *const *const usize,
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

unsafe fn com_release(obj: *mut ComObj) {
    if !obj.is_null() {
        let release: unsafe extern "system" fn(*mut ComObj) -> u32 =
            unsafe { std::mem::transmute(*(*obj).vtbl.add(2)) };
        unsafe { release(obj) };
    }
}

unsafe fn shell_item_path(item: *mut ComObj) -> Option<PathBuf> {
    let get_display_name: unsafe extern "system" fn(*mut ComObj, i32, *mut PWSTR) -> i32 =
        unsafe { std::mem::transmute(*(*item).vtbl.add(5)) };
    let mut psz: PWSTR = ptr::null_mut();
    let hr = unsafe { get_display_name(item, SIGDN_FILESYSPATH, &mut psz) };
    if hr < 0 || psz.is_null() {
        return None;
    }
    let mut len = 0usize;
    while unsafe { *psz.add(len) } != 0 {
        len += 1;
    }
    let slice = unsafe { std::slice::from_raw_parts(psz, len) };
    let path = PathBuf::from(String::from_utf16_lossy(slice));
    unsafe { CoTaskMemFree(psz as *const c_void) };
    Some(path)
}

pub fn pick_folder(title: &str) -> Option<PathBuf> {
    unsafe {
        let _ = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let mut dlg: *mut ComObj = ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_FILE_OPEN_DIALOG,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IFILE_OPEN_DIALOG,
            &mut dlg as *mut *mut ComObj as *mut *mut c_void,
        );
        if hr < 0 || dlg.is_null() {
            CoUninitialize();
            return None;
        }
        let get_options: unsafe extern "system" fn(*mut ComObj, *mut u32) -> i32 =
            std::mem::transmute(*(*dlg).vtbl.add(10));
        let set_options: unsafe extern "system" fn(*mut ComObj, u32) -> i32 =
            std::mem::transmute(*(*dlg).vtbl.add(9));
        let set_title: unsafe extern "system" fn(*mut ComObj, *const u16) -> i32 =
            std::mem::transmute(*(*dlg).vtbl.add(17));
        let show: unsafe extern "system" fn(*mut ComObj, HWND) -> i32 =
            std::mem::transmute(*(*dlg).vtbl.add(3));
        let get_result: unsafe extern "system" fn(*mut ComObj, *mut *mut ComObj) -> i32 =
            std::mem::transmute(*(*dlg).vtbl.add(20));

        let mut opts = 0u32;
        if get_options(dlg, &mut opts) >= 0 {
            let _ = set_options(dlg, opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
        }
        let title_w = wide_null(title);
        let _ = set_title(dlg, title_w.as_ptr());

        let mut picked = None;
        if show(dlg, ptr::null_mut()) >= 0 {
            let mut item: *mut ComObj = ptr::null_mut();
            if get_result(dlg, &mut item) >= 0 && !item.is_null() {
                picked = shell_item_path(item);
                com_release(item);
            }
        }
        com_release(dlg);
        CoUninitialize();
        picked
    }
}

pub fn pick_zip_files() -> Vec<PathBuf> {
    unsafe {
        let _ = CoInitializeEx(ptr::null(), COINIT_APARTMENTTHREADED as u32);
        let mut dlg: *mut ComObj = ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_FILE_OPEN_DIALOG,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IFILE_OPEN_DIALOG,
            &mut dlg as *mut *mut ComObj as *mut *mut c_void,
        );
        if hr < 0 || dlg.is_null() {
            CoUninitialize();
            return Vec::new();
        }
        let get_options: unsafe extern "system" fn(*mut ComObj, *mut u32) -> i32 =
            std::mem::transmute(*(*dlg).vtbl.add(10));
        let set_options: unsafe extern "system" fn(*mut ComObj, u32) -> i32 =
            std::mem::transmute(*(*dlg).vtbl.add(9));
        let set_types: unsafe extern "system" fn(*mut ComObj, u32, *const COMDLG_FILTERSPEC) -> i32 =
            std::mem::transmute(*(*dlg).vtbl.add(4));
        let set_title: unsafe extern "system" fn(*mut ComObj, *const u16) -> i32 =
            std::mem::transmute(*(*dlg).vtbl.add(17));
        let show: unsafe extern "system" fn(*mut ComObj, HWND) -> i32 =
            std::mem::transmute(*(*dlg).vtbl.add(3));
        let get_results: unsafe extern "system" fn(*mut ComObj, *mut *mut ComObj) -> i32 =
            std::mem::transmute(*(*dlg).vtbl.add(27));

        let mut opts = 0u32;
        if get_options(dlg, &mut opts) >= 0 {
            let _ = set_options(dlg, opts | FOS_FORCEFILESYSTEM | FOS_ALLOWMULTISELECT);
        }
        let name_w = wide_null("ZIP Archives (*.zip)");
        let spec_w = wide_null("*.zip");
        let filter = COMDLG_FILTERSPEC {
            pszName: name_w.as_ptr(),
            pszSpec: spec_w.as_ptr(),
        };
        let _ = set_types(dlg, 1, &filter);
        let title_w = wide_null("Select ZIP archive(s) to extract");
        let _ = set_title(dlg, title_w.as_ptr());

        let mut paths = Vec::new();
        if show(dlg, ptr::null_mut()) >= 0 {
            let mut arr: *mut ComObj = ptr::null_mut();
            if get_results(dlg, &mut arr) >= 0 && !arr.is_null() {
                let get_count: unsafe extern "system" fn(*mut ComObj, *mut u32) -> i32 =
                    std::mem::transmute(*(*arr).vtbl.add(7));
                let get_item_at: unsafe extern "system" fn(*mut ComObj, u32, *mut *mut ComObj) -> i32 =
                    std::mem::transmute(*(*arr).vtbl.add(8));
                let mut count = 0u32;
                if get_count(arr, &mut count) >= 0 {
                    for i in 0..count {
                        let mut item: *mut ComObj = ptr::null_mut();
                        if get_item_at(arr, i, &mut item) >= 0 && !item.is_null() {
                            if let Some(p) = shell_item_path(item) {
                                paths.push(p);
                            }
                            com_release(item);
                        }
                    }
                }
                com_release(arr);
            }
        }
        com_release(dlg);
        CoUninitialize();
        paths
    }
}

pub fn msg_info(title: &str, body: &str) {
    let t = wide_null(title);
    let b = wide_null(body);
    unsafe {
        MessageBoxW(ptr::null_mut(), b.as_ptr(), t.as_ptr(), MB_OK | MB_ICONINFORMATION);
    }
}

pub fn msg_error(title: &str, body: &str) {
    let t = wide_null(title);
    let b = wide_null(body);
    unsafe {
        MessageBoxW(ptr::null_mut(), b.as_ptr(), t.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

fn open_in_explorer(path: &Path) {
    let op = wide_null("open");
    let target = wide_null(&path.to_string_lossy());
    unsafe {
        ShellExecuteW(
            ptr::null_mut(),
            op.as_ptr(),
            target.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOW,
        );
    }
}

fn init_common_controls() {
    let icc = INITCOMMONCONTROLSEX {
        dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_PROGRESS_CLASS | ICC_STANDARD_CLASSES,
    };
    unsafe {
        InitCommonControlsEx(&icc);
    }
}

fn apply_dark_titlebar(hwnd: HWND, dark: bool) {
    if dark {
        let on: i32 = 1;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                &on as *const i32 as *const c_void,
                std::mem::size_of::<i32>() as u32,
            );
        }
    }
}

fn scale_px(px: i32, dpi: u32) -> i32 {
    (px as i64 * dpi as i64 / 96) as i32
}

fn make_font(dpi: u32, pt: i32, semibold: bool) -> HFONT {
    let height = -((pt * dpi as i32) / 72);
    let face = wide_null("Segoe UI");
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            if semibold { FW_SEMIBOLD as i32 } else { FW_NORMAL as i32 },
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            face.as_ptr(),
        )
    }
}

fn fmt_bytes(b: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    let bf = b as f64;
    if bf >= GIB {
        format!("{:.2} GiB", bf / GIB)
    } else if bf >= MIB {
        format!("{:.1} MiB", bf / MIB)
    } else if bf >= KIB {
        format!("{:.0} KiB", bf / KIB)
    } else {
        format!("{b} B")
    }
}

fn fmt_rate(bps: f64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bps >= GIB {
        format!("{:.2} GiB/s", bps / GIB)
    } else {
        format!("{:.1} MiB/s", bps / MIB)
    }
}

struct ProgressWindowState {
    dark: bool,
    bg_brush: HBRUSH,
    font_title: HFONT,
    font_body: HFONT,
    lbl_header: HWND,
    lbl_dest: HWND,
    bar: HWND,
    lbl_stats: HWND,
    chk_open: HWND,
    btn_cancel: HWND,
    prog: Arc<ProgressState>,
    cancel: Arc<AtomicBool>,
    t0: Instant,
    shown: bool,
    open_folder: bool,
    result: Arc<Mutex<Option<unzippy::error::Result<ExtractStats>>>>,
    done_result: Option<unzippy::error::Result<ExtractStats>>,
}

unsafe extern "system" fn progress_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut ProgressWindowState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *ptr };
    match msg {
        WM_TIMER if wparam == TIMER_TICK => {
            let elapsed = st.t0.elapsed();
            if !st.shown && elapsed >= SHOW_DELAY {
                st.shown = true;
                unsafe { ShowWindow(hwnd, SW_SHOW) };
            }
            if st.shown {
                let b_done = st.prog.bytes_done.load(Ordering::Relaxed);
                let b_tot = st.prog.total_bytes.load(Ordering::Relaxed);
                let f_done = st.prog.files_done.load(Ordering::Relaxed);
                let f_tot = st.prog.total_files.load(Ordering::Relaxed);
                let pct = if b_tot > 0 {
                    ((b_done as f64 / b_tot as f64) * 100.0).min(100.0)
                } else {
                    0.0
                };
                unsafe {
                    SendMessageW(st.bar, PBM_SETPOS, (pct * 10.0) as usize, 0);
                }
                let secs = elapsed.as_secs_f64();
                let bps = if secs > 0.05 { b_done as f64 / secs } else { 0.0 };
                let eta = if bps > 1.0 && b_tot > b_done {
                    let rem = ((b_tot - b_done) as f64 / bps).ceil() as u64;
                    format!("  •  ~{rem}s left")
                } else {
                    String::new()
                };
                let stats_text = format!(
                    "{pct:.1}%  •  {} / {}  •  {}{eta}  •  {f_done} / {f_tot} files",
                    fmt_bytes(b_done),
                    fmt_bytes(b_tot),
                    fmt_rate(bps),
                );
                let sw = wide_null(&stats_text);
                unsafe { SetWindowTextW(st.lbl_stats, sw.as_ptr()) };
            }
            0
        }
        WM_APP_DONE => {
            unsafe {
                KillTimer(hwnd, TIMER_TICK);
                let checked = SendMessageW(st.chk_open, BM_GETCHECK, 0, 0) as u32;
                st.open_folder = checked == BST_CHECKED;
                st.done_result = st.result.lock().unwrap_or_else(|e| e.into_inner()).take();
                DestroyWindow(hwnd);
            }
            0
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as isize;
            if id == ID_CANCEL {
                st.cancel.store(true, Ordering::SeqCst);
                let txt = wide_null("Cancelling...");
                unsafe {
                    SetWindowTextW(st.btn_cancel, txt.as_ptr());
                    EnableWindow(st.btn_cancel, 0);
                }
                return 0;
            }
            if id == ID_OPEN_CHK {
                let checked = unsafe { SendMessageW(st.chk_open, BM_GETCHECK, 0, 0) } as u32;
                st.open_folder = checked == BST_CHECKED;
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            st.cancel.store(true, Ordering::SeqCst);
            let txt = wide_null("Cancelling...");
            unsafe {
                SetWindowTextW(st.btn_cancel, txt.as_ptr());
                EnableWindow(st.btn_cancel, 0);
            }
            0
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = wparam as HDC;
            let ctrl = lparam as HWND;
            unsafe {
                SetBkMode(hdc, TRANSPARENT as i32);
                let fg = if st.dark {
                    if ctrl == st.lbl_dest || ctrl == st.lbl_stats {
                        rgb(172, 172, 182)
                    } else {
                        rgb(242, 242, 247)
                    }
                } else if ctrl == st.lbl_dest || ctrl == st.lbl_stats {
                    rgb(86, 86, 94)
                } else {
                    rgb(24, 24, 28)
                };
                SetTextColor(hdc, fg);
            }
            st.bg_brush as LRESULT
        }
        WM_DESTROY => {
            unsafe {
                KillTimer(hwnd, TIMER_TICK);
                PostQuitMessage(0);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn run_single_with_progress_ui(
    header: &str,
    archive: &Path,
    dest: &Path,
    opts: &ExtractOptions,
    open_folder_default: bool,
) -> (unzippy::error::Result<ExtractStats>, bool) {
    init_common_controls();
    let dark = is_dark_mode();
    let hinst = unsafe { GetModuleHandleW(ptr::null()) };
    let cls_name = wide_null("UnzippyProgressWnd");
    let bg_brush = unsafe {
        CreateSolidBrush(if dark {
            rgb(28, 28, 30)
        } else {
            rgb(248, 248, 250)
        })
    };
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(progress_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: ptr::null_mut(),
        hCursor: unsafe { LoadCursorW(ptr::null_mut(), IDC_ARROW) },
        hbrBackground: bg_brush,
        lpszMenuName: ptr::null(),
        lpszClassName: cls_name.as_ptr(),
        hIconSm: ptr::null_mut(),
    };
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    let title_w = wide_null("Unzippy");
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            cls_name.as_ptr(),
            title_w.as_ptr(),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            520,
            210,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        )
    };
    let dpi = unsafe { GetDpiForWindow(hwnd).max(96) };
    let w = scale_px(520, dpi);
    let h = scale_px(210, dpi);
    let sx = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let sy = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let x = ((sx - w) / 2).max(0);
    let y = ((sy - h) / 2).max(0);
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            ptr::null_mut(),
            x,
            y,
            w,
            h,
            0,
        );
    }
    apply_dark_titlebar(hwnd, dark);

    let font_title = make_font(dpi, 11, true);
    let font_body = make_font(dpi, 9, false);
    let pad = scale_px(18, dpi);
    let inner_w = scale_px(468, dpi);
    let static_cls = wide_null("STATIC");
    let btn_cls = wide_null("BUTTON");
    let bar_cls = PROGRESS_CLASSW;

    let hdr_w = wide_null(header);
    let dest_txt = format!("To: {}", dest.display());
    let dest_w = wide_null(&dest_txt);
    let stats_w = wide_null("Preparing...");
    let chk_w = wide_null("Open destination folder when done");
    let cancel_w = wide_null("Cancel");

    let lbl_header = unsafe {
        CreateWindowExW(
            0,
            static_cls.as_ptr(),
            hdr_w.as_ptr(),
            WS_CHILD | WS_VISIBLE,
            pad,
            scale_px(14, dpi),
            inner_w,
            scale_px(24, dpi),
            hwnd,
            ID_HEADER as _,
            hinst,
            ptr::null(),
        )
    };
    let lbl_dest = unsafe {
        CreateWindowExW(
            0,
            static_cls.as_ptr(),
            dest_w.as_ptr(),
            WS_CHILD | WS_VISIBLE,
            pad,
            scale_px(40, dpi),
            inner_w,
            scale_px(20, dpi),
            hwnd,
            ID_DEST as _,
            hinst,
            ptr::null(),
        )
    };
    let bar = unsafe {
        CreateWindowExW(
            0,
            bar_cls,
            ptr::null(),
            WS_CHILD | WS_VISIBLE,
            pad,
            scale_px(68, dpi),
            inner_w,
            scale_px(22, dpi),
            hwnd,
            ID_BAR as _,
            hinst,
            ptr::null(),
        )
    };
    let lbl_stats = unsafe {
        CreateWindowExW(
            0,
            static_cls.as_ptr(),
            stats_w.as_ptr(),
            WS_CHILD | WS_VISIBLE,
            pad,
            scale_px(98, dpi),
            inner_w,
            scale_px(20, dpi),
            hwnd,
            ID_STATS as _,
            hinst,
            ptr::null(),
        )
    };
    let chk_open = unsafe {
        CreateWindowExW(
            0,
            btn_cls.as_ptr(),
            chk_w.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_AUTOCHECKBOX as u32,
            pad,
            scale_px(130, dpi),
            scale_px(290, dpi),
            scale_px(24, dpi),
            hwnd,
            ID_OPEN_CHK as _,
            hinst,
            ptr::null(),
        )
    };
    let btn_cancel = unsafe {
        CreateWindowExW(
            0,
            btn_cls.as_ptr(),
            cancel_w.as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            pad + inner_w - scale_px(96, dpi),
            scale_px(126, dpi),
            scale_px(96, dpi),
            scale_px(30, dpi),
            hwnd,
            ID_CANCEL as _,
            hinst,
            ptr::null(),
        )
    };

    unsafe {
        SendMessageW(lbl_header, WM_SETFONT, font_title as usize, 1);
        SendMessageW(lbl_dest, WM_SETFONT, font_body as usize, 1);
        SendMessageW(lbl_stats, WM_SETFONT, font_body as usize, 1);
        SendMessageW(chk_open, WM_SETFONT, font_body as usize, 1);
        SendMessageW(btn_cancel, WM_SETFONT, font_body as usize, 1);
        SendMessageW(bar, PBM_SETRANGE32, 0, 1000);
        SendMessageW(
            chk_open,
            BM_SETCHECK,
            if open_folder_default {
                BST_CHECKED as usize
            } else {
                BST_UNCHECKED as usize
            },
            0,
        );
    }

    let prog = ProgressState::new();
    let cancel = Arc::new(AtomicBool::new(false));
    let result_slot: Arc<Mutex<Option<unzippy::error::Result<ExtractStats>>>> =
        Arc::new(Mutex::new(None));

    let mut state = Box::new(ProgressWindowState {
        dark,
        bg_brush,
        font_title,
        font_body,
        lbl_header,
        lbl_dest,
        bar,
        lbl_stats,
        chk_open,
        btn_cancel,
        prog: Arc::clone(&prog),
        cancel: Arc::clone(&cancel),
        t0: Instant::now(),
        shown: false,
        open_folder: open_folder_default,
        result: Arc::clone(&result_slot),
        done_result: None,
    });
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, &mut *state as *mut _ as isize);
        SetTimer(hwnd, TIMER_TICK, 50, None);
    }

    let archive_owned = archive.to_path_buf();
    let dest_owned = dest.to_path_buf();
    let opts_owned = opts.clone();
    let hwnd_raw = hwnd as usize;
    let cancel_bg = Arc::clone(&cancel);
    let prog_bg = Arc::clone(&prog);
    let res_bg = Arc::clone(&result_slot);
    let worker: JoinHandle<()> = std::thread::spawn(move || {
        let res = run_with_progress(&archive_owned, &dest_owned, &opts_owned, cancel_bg, Some(prog_bg));
        *res_bg.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
        unsafe {
            let _ = PostMessageW(hwnd_raw as HWND, WM_APP_DONE, 0, 0);
        }
    });

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    unsafe {
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    let _ = worker.join();
    let open_after = state.open_folder;
    let final_res = state
        .done_result
        .take()
        .unwrap_or_else(|| Err(unzippy::error::UnzippyError::runtime("cancelled")));

    unsafe {
        DeleteObject(state.font_title as _);
        DeleteObject(state.font_body as _);
        DeleteObject(state.bg_brush as _);
    }
    let _ = state.lbl_header;
    (final_res, open_after)
}

fn ask_conflict_action(archive_name: &str, stem: &str) -> ConflictChoice {
    let title = wide_null("Unzippy - Destination Already Exists");
    let body = wide_null(&format!(
        "Some destination files for '{archive_name}' already exist.\n\n\
         Yes: Extract to a new numbered folder ('{stem} (2)')\n\
         No: Overwrite existing files atomically\n\
         Cancel: Abort"
    ));
    let rc = unsafe {
        MessageBoxW(
            ptr::null_mut(),
            body.as_ptr(),
            title.as_ptr(),
            MB_YESNOCANCEL | MB_ICONQUESTION,
        )
    };
    match rc {
        6 => ConflictChoice::AutoRename, // IDYES
        7 => ConflictChoice::Overwrite,  // IDNO
        _ => ConflictChoice::Cancel,
    }
}

enum ConflictChoice {
    AutoRename,
    Overwrite,
    Cancel,
}

const ID_PW_EDIT: isize = 301;
const ID_PW_OK: isize = 1;
const ID_PW_CANCEL: isize = 2;

struct PasswordState {
    dark: bool,
    bg_brush: HBRUSH,
    edit: HWND,
    accepted: Option<String>,
}

unsafe extern "system" fn password_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PasswordState;
    if msg == WM_COMMAND && !ptr.is_null() {
        let st = unsafe { &mut *ptr };
        let id = (wparam & 0xFFFF) as isize;
        if id == ID_PW_OK {
            let len = unsafe { GetWindowTextLengthW(st.edit) };
            let mut buf = vec![0u16; (len as usize).saturating_add(1)];
            let copied = unsafe { GetWindowTextW(st.edit, buf.as_mut_ptr(), buf.len() as i32) };
            let pw = String::from_utf16_lossy(&buf[..copied.max(0) as usize]);
            buf.fill(0);
            st.accepted = Some(pw);
            unsafe { DestroyWindow(hwnd) };
            return 0;
        }
        if id == ID_PW_CANCEL {
            st.accepted = None;
            unsafe { DestroyWindow(hwnd) };
            return 0;
        }
    }
    if msg == WM_CLOSE {
        unsafe { DestroyWindow(hwnd) };
        return 0;
    }
    if msg == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return 0;
    }
    if (msg == WM_CTLCOLORSTATIC || msg == WM_CTLCOLORBTN) && !ptr.is_null() {
        let st = unsafe { &*ptr };
        if st.dark {
            let hdc = wparam as HDC;
            unsafe {
                SetBkMode(hdc, TRANSPARENT as i32);
                SetTextColor(hdc, rgb(240, 244, 250));
            }
            return st.bg_brush as LRESULT;
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn ask_password(archive_name: &str, retry: bool) -> Option<String> {
    init_common_controls();
    let dark = is_dark_mode();
    let bg_color = if dark { rgb(32, 34, 42) } else { rgb(245, 246, 250) };
    let bg_brush = unsafe { CreateSolidBrush(bg_color) };
    let hinst = unsafe { GetModuleHandleW(ptr::null()) };
    let class_name = wide_null("UnzippyPasswordWindow");
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(password_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: ptr::null_mut(),
        hCursor: unsafe { LoadCursorW(ptr::null_mut(), IDC_ARROW) },
        hbrBackground: bg_brush,
        lpszMenuName: ptr::null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: ptr::null_mut(),
    };
    unsafe { RegisterClassExW(&wc) };

    let win_w = 410;
    let win_h = 172;
    let sx = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let sy = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let x = (sx - win_w) / 2;
    let y = (sy - win_h) / 2;
    let title = wide_null("Unzippy - Password Required");
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            x,
            y,
            win_w,
            win_h,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        )
    };
    if hwnd.is_null() {
        unsafe { DeleteObject(bg_brush as _) };
        return None;
    }
    if dark {
        let on: i32 = 1;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                &on as *const _ as *const c_void,
                std::mem::size_of::<i32>() as u32,
            );
        }
    }
    let dpi = unsafe { GetDpiForWindow(hwnd).max(96) };
    let font_body = unsafe {
        CreateFontW(
            -(13 * dpi as i32 / 96),
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            1,
            0,
            0,
            0,
            0,
            wide_null("Segoe UI").as_ptr(),
        )
    };
    let prompt_text = if retry {
        format!("Wrong password for '{archive_name}'. Try again:")
    } else {
        format!("Enter password for '{archive_name}':")
    };
    let static_cls = wide_null("STATIC");
    let edit_cls = wide_null("EDIT");
    let btn_cls = wide_null("BUTTON");
    let lbl = unsafe {
        CreateWindowExW(
            0,
            static_cls.as_ptr(),
            wide_null(&prompt_text).as_ptr(),
            WS_CHILD | WS_VISIBLE,
            18,
            16,
            356,
            24,
            hwnd,
            ptr::null_mut(),
            hinst,
            ptr::null(),
        )
    };
    let edit = unsafe {
        CreateWindowExW(
            0,
            edit_cls.as_ptr(),
            wide_null("").as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | ES_PASSWORD as u32 | ES_AUTOHSCROLL as u32,
            18,
            46,
            356,
            26,
            hwnd,
            ID_PW_EDIT as _,
            hinst,
            ptr::null(),
        )
    };
    let ok_btn = unsafe {
        CreateWindowExW(
            0,
            btn_cls.as_ptr(),
            wide_null("Unlock").as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
            196,
            88,
            84,
            28,
            hwnd,
            ID_PW_OK as _,
            hinst,
            ptr::null(),
        )
    };
    let cancel_btn = unsafe {
        CreateWindowExW(
            0,
            btn_cls.as_ptr(),
            wide_null("Cancel").as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            290,
            88,
            84,
            28,
            hwnd,
            ID_PW_CANCEL as _,
            hinst,
            ptr::null(),
        )
    };
    for ctrl in [lbl, edit, ok_btn, cancel_btn] {
        unsafe { SendMessageW(ctrl, WM_SETFONT, font_body as WPARAM, 1) };
    }

    let mut state = Box::new(PasswordState {
        dark,
        bg_brush,
        edit,
        accepted: None,
    });
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, &mut *state as *mut _ as isize);
        ShowWindow(hwnd, SW_SHOW);
        SetFocus(edit);
    }

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    unsafe {
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        DeleteObject(font_body as _);
        DeleteObject(bg_brush as _);
    }
    state.accepted
}

pub fn run_extract_queue(
    archives: &[PathBuf],
    mode: ExtractMode,
    overwrite: bool,
    auto_rename: bool,
    open_folder_default: bool,
) -> i32 {
    if archives.is_empty() {
        return 0;
    }
    let picked_parent = if mode == ExtractMode::Pick {
        match pick_folder("Select destination folder") {
            Some(p) => Some(p),
            None => return 0,
        }
    } else {
        None
    };

    let mut open_after = open_folder_default;
    let total = archives.len();
    for (idx, archive) in archives.iter().enumerate() {
        let name = archive
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("archive.zip");
        let parent = picked_parent
            .clone()
            .unwrap_or_else(|| {
                archive
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."))
            });
        let stem = validate_default_dest_stem(archive).unwrap_or_else(|_| "extracted".to_owned());
        let (dest_base, smart_dest) = match mode {
            ExtractMode::Smart | ExtractMode::Pick => (parent.clone(), true),
            ExtractMode::Here => (parent.clone(), false),
            ExtractMode::Folder => (parent.join(&stem), false),
        };
        let header = if total > 1 {
            format!("[{}/{}] Extracting {}...", idx + 1, total, name)
        } else {
            format!("Extracting {}...", name)
        };

        let mut cur_overwrite = overwrite;
        let mut cur_auto_rename = auto_rename;
        let mut cur_password: Option<String> = None;
        loop {
            let opts = ExtractOptions {
                overwrite: cur_overwrite,
                auto_rename: cur_auto_rename,
                smart_dest,
                progress: ProgressMode::Never,
                password: cur_password.clone(),
                ..ExtractOptions::default()
            };
            let (res, checked) =
                run_single_with_progress_ui(&header, archive, &dest_base, &opts, open_after);
            open_after = checked;
            match res {
                Ok(stats) => {
                    if open_after && !stats.reveal_path.as_os_str().is_empty() {
                        open_in_explorer(&stats.reveal_path);
                    }
                    break;
                }
                Err(e) => {
                    let msg = e.to_string();
                    if msg == "cancelled" || msg.ends_with(": cancelled") {
                        return 0;
                    }
                    if msg.contains("password required") || msg.contains("wrong password") {
                        let retry = msg.contains("wrong password");
                        match ask_password(name, retry) {
                            Some(pw) if !pw.is_empty() => {
                                cur_password = Some(pw);
                                continue;
                            }
                            _ => return 0,
                        }
                    }
                    if !cur_overwrite
                        && !cur_auto_rename
                        && msg.contains("already exists")
                    {
                        match ask_conflict_action(name, &stem) {
                            ConflictChoice::AutoRename => {
                                cur_auto_rename = true;
                                continue;
                            }
                            ConflictChoice::Overwrite => {
                                cur_overwrite = true;
                                continue;
                            }
                            ConflictChoice::Cancel => return 0,
                        }
                    }
                    msg_error("Unzippy", &format!("Failed extracting '{name}':\n\n{msg}"));
                    return e.code as i32;
                }
            }
        }
    }
    0
}

struct LauncherState {
    dark: bool,
    bg_brush: HBRUSH,
    action: Option<LauncherAction>,
}

#[derive(Clone, Copy)]
enum LauncherAction {
    Extract,
    Install,
    Uninstall,
}

unsafe extern "system" fn launcher_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut LauncherState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *ptr };
    match msg {
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as isize;
            match id {
                ID_BTN_EXTRACT => {
                    st.action = Some(LauncherAction::Extract);
                    unsafe { DestroyWindow(hwnd) };
                    0
                }
                ID_BTN_INSTALL => {
                    st.action = Some(LauncherAction::Install);
                    unsafe { DestroyWindow(hwnd) };
                    0
                }
                ID_BTN_UNINSTALL => {
                    st.action = Some(LauncherAction::Uninstall);
                    unsafe { DestroyWindow(hwnd) };
                    0
                }
                ID_BTN_CLOSE => {
                    unsafe { DestroyWindow(hwnd) };
                    0
                }
                _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
            }
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = wparam as HDC;
            unsafe {
                SetBkMode(hdc, TRANSPARENT as i32);
                SetTextColor(
                    hdc,
                    if st.dark {
                        rgb(242, 242, 247)
                    } else {
                        rgb(24, 24, 28)
                    },
                );
            }
            st.bg_brush as LRESULT
        }
        WM_CLOSE => {
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub fn run_launcher(exe_path: &Path) -> i32 {
    init_common_controls();
    let dark = is_dark_mode();
    let hinst = unsafe { GetModuleHandleW(ptr::null()) };
    let cls_name = wide_null("UnzippyLauncherWnd");
    let bg_brush = unsafe {
        CreateSolidBrush(if dark {
            rgb(28, 28, 30)
        } else {
            rgb(248, 248, 250)
        })
    };
    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(launcher_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst,
        hIcon: ptr::null_mut(),
        hCursor: unsafe { LoadCursorW(ptr::null_mut(), IDC_ARROW) },
        hbrBackground: bg_brush,
        lpszMenuName: ptr::null(),
        lpszClassName: cls_name.as_ptr(),
        hIconSm: ptr::null_mut(),
    };
    unsafe {
        let _ = RegisterClassExW(&wc);
    }
    let title_w = wide_null("Unzippy");
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            cls_name.as_ptr(),
            title_w.as_ptr(),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            430,
            260,
            ptr::null_mut(),
            ptr::null_mut(),
            hinst,
            ptr::null(),
        )
    };
    let dpi = unsafe { GetDpiForWindow(hwnd).max(96) };
    let w = scale_px(430, dpi);
    let h = scale_px(260, dpi);
    let sx = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let sy = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            ptr::null_mut(),
            ((sx - w) / 2).max(0),
            ((sy - h) / 2).max(0),
            w,
            h,
            0,
        );
    }
    apply_dark_titlebar(hwnd, dark);

    let font_title = make_font(dpi, 12, true);
    let font_body = make_font(dpi, 9, false);
    let static_cls = wide_null("STATIC");
    let btn_cls = wide_null("BUTTON");
    let pad = scale_px(20, dpi);
    let bw = scale_px(374, dpi);

    let lbl = unsafe {
        CreateWindowExW(
            0,
            static_cls.as_ptr(),
            wide_null("Unzippy — Ultra-fast .zip extractor").as_ptr(),
            WS_CHILD | WS_VISIBLE,
            pad,
            scale_px(16, dpi),
            bw,
            scale_px(26, dpi),
            hwnd,
            0 as _,
            hinst,
            ptr::null(),
        )
    };
    let b_ext = unsafe {
        CreateWindowExW(
            0,
            btn_cls.as_ptr(),
            wide_null("Extract a .zip archive...").as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            pad,
            scale_px(56, dpi),
            bw,
            scale_px(34, dpi),
            hwnd,
            ID_BTN_EXTRACT as _,
            hinst,
            ptr::null(),
        )
    };
    let b_ins = unsafe {
        CreateWindowExW(
            0,
            btn_cls.as_ptr(),
            wide_null("Install Explorer Context Menu && Open With (+ PATH)").as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            pad,
            scale_px(100, dpi),
            bw,
            scale_px(34, dpi),
            hwnd,
            ID_BTN_INSTALL as _,
            hinst,
            ptr::null(),
        )
    };
    let b_uni = unsafe {
        CreateWindowExW(
            0,
            btn_cls.as_ptr(),
            wide_null("Uninstall Explorer Context Menu").as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            pad,
            scale_px(144, dpi),
            bw,
            scale_px(34, dpi),
            hwnd,
            ID_BTN_UNINSTALL as _,
            hinst,
            ptr::null(),
        )
    };
    let b_cls = unsafe {
        CreateWindowExW(
            0,
            btn_cls.as_ptr(),
            wide_null("Close").as_ptr(),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            pad + bw - scale_px(90, dpi),
            scale_px(188, dpi),
            scale_px(90, dpi),
            scale_px(28, dpi),
            hwnd,
            ID_BTN_CLOSE as _,
            hinst,
            ptr::null(),
        )
    };

    unsafe {
        SendMessageW(lbl, WM_SETFONT, font_title as usize, 1);
        for b in [b_ext, b_ins, b_uni, b_cls] {
            SendMessageW(b, WM_SETFONT, font_body as usize, 1);
        }
    }

    let mut state = Box::new(LauncherState {
        dark,
        bg_brush,
        action: None,
    });
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, &mut *state as *mut _ as isize);
        ShowWindow(hwnd, SW_SHOW);
    }

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    unsafe {
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            if IsDialogMessageW(hwnd, &msg) == 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        DeleteObject(font_title as _);
        DeleteObject(font_body as _);
        DeleteObject(bg_brush as _);
    }

    match state.action {
        Some(LauncherAction::Extract) => {
            let files = pick_zip_files();
            run_extract_queue(&files, ExtractMode::Smart, false, false, true)
        }
        Some(LauncherAction::Install) => {
            let mut res = install_shell_integration(exe_path);
            if res.is_ok()
                && let Some(dir) = exe_path.parent()
            {
                res = add_dir_to_user_path(dir);
            }
            match res {
                Ok(()) => {
                    msg_info(
                        "Unzippy",
                        "Installed Explorer context menu, Open With handler, and user PATH.\n\n\
                         On Windows 11, look under 'Show more options' (Shift+F10) → Unzippy.\n\
                         To make Unzippy your default .zip app: Right-click a .zip → Open with → Choose another app → Unzippy → Always.",
                    );
                    0
                }
                Err(e) => {
                    msg_error("Unzippy", &format!("Install failed:\n\n{e}"));
                    1
                }
            }
        }
        Some(LauncherAction::Uninstall) => {
            uninstall_shell_integration(exe_path);
            msg_info("Unzippy", "Removed Unzippy Explorer context menu and user PATH entry.");
            0
        }
        None => 0,
    }
}
