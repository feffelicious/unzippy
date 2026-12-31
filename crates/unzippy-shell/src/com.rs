//! Minimal hand-rolled COM server implementing `IExplorerCommand` + `IEnumExplorerCommand`
//! for the Windows 11 top-level File Explorer context menu.

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::{HMODULE, MAX_PATH};
use windows_sys::Win32::System::Com::{CoTaskMemAlloc, CoTaskMemFree};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows_sys::Win32::UI::Shell::SIGDN_FILESYSPATH;
use windows_sys::core::{GUID, PWSTR};

use crate::{SUBCOMMANDS, build_gui_command_line, filter_zip_paths};

const S_OK: i32 = 0;
const S_FALSE: i32 = 1;
const E_NOTIMPL: i32 = 0x8000_4001u32 as i32;
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;
const E_POINTER: i32 = 0x8000_4003u32 as i32;
const E_FAIL: i32 = 0x8000_4005u32 as i32;
const CLASS_E_NOAGGREGATION: i32 = 0x8004_0110u32 as i32;
const CLASS_E_CLASSNOTAVAILABLE: i32 = 0x8004_0111u32 as i32;

const ECF_DEFAULT: u32 = 0;
const ECF_HASSUBCOMMANDS: u32 = 0x001;
const ECS_ENABLED: u32 = 0;
const ECS_HIDDEN: u32 = 2;

/// CLSID `{8F6C6D59-3E8E-4A3F-B5F0-9D4C957B2E12}` — matches `AppxManifest.xml`.
pub const CLSID_UNZIPPY_CMD: GUID = GUID {
    data1: 0x8F6C_6D59,
    data2: 0x3E8E,
    data3: 0x4A3F,
    data4: [0xB5, 0xF0, 0x9D, 0x4C, 0x95, 0x7B, 0x2E, 0x12],
};

const IID_IUNKNOWN: GUID = GUID {
    data1: 0x0000_0000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

const IID_ICLASS_FACTORY: GUID = GUID {
    data1: 0x0000_0001,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

const IID_IEXPLORER_COMMAND: GUID = GUID {
    data1: 0xA08C_E4D0,
    data2: 0xFA25,
    data3: 0x44AB,
    data4: [0xB5, 0x7C, 0xC7, 0xB1, 0xC3, 0x23, 0xE0, 0xB9],
};

const IID_IENUM_EXPLORER_COMMAND: GUID = GUID {
    data1: 0xA888_26F8,
    data2: 0x186F,
    data3: 0x4987,
    data4: [0xAA, 0xDE, 0xEA, 0x0C, 0xEF, 0x8F, 0xBF, 0xE8],
};

static DLL_REF_COUNT: AtomicI32 = AtomicI32::new(0);

#[inline]
fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

fn alloc_cotask_wide(s: &str) -> PWSTR {
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    let byte_len = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        let mem = CoTaskMemAlloc(byte_len) as *mut u16;
        if mem.is_null() {
            return ptr::null_mut();
        }
        ptr::copy_nonoverlapping(wide.as_ptr(), mem, wide.len());
        mem
    }
}

fn wide_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        String::from_utf16_lossy(slice)
    }
}

fn gui_exe_path() -> Option<PathBuf> {
    let mut hmod: HMODULE = ptr::null_mut();
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            gui_exe_path as *const () as *const u16,
            &mut hmod,
        )
    };
    if ok == 0 || hmod.is_null() {
        return None;
    }
    let mut buf = vec![0u16; MAX_PATH as usize];
    let n = unsafe { GetModuleFileNameW(hmod, buf.as_mut_ptr(), buf.len() as u32) };
    if n == 0 {
        return None;
    }
    let dll = PathBuf::from(String::from_utf16_lossy(&buf[..n as usize]));
    Some(dll.parent()?.join("unzippy-gui.exe"))
}

#[repr(C)]
struct ComVtblBase {
    vtbl: *const *const c_void,
}

unsafe fn extract_paths_from_item_array(psi_array: *mut c_void) -> Vec<String> {
    if psi_array.is_null() {
        return Vec::new();
    }
    let mut out = Vec::new();
    unsafe {
        let obj = psi_array as *const ComVtblBase;
        let vtbl = (*obj).vtbl;
        // IShellItemArray::GetCount is slot 7, GetItemAt is slot 8.
        let get_count: extern "system" fn(*mut c_void, *mut u32) -> i32 =
            std::mem::transmute(*vtbl.add(7));
        let get_item_at: extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 =
            std::mem::transmute(*vtbl.add(8));
        let mut count: u32 = 0;
        if get_count(psi_array, &mut count) != S_OK {
            return out;
        }
        for i in 0..count {
            let mut item: *mut c_void = ptr::null_mut();
            if get_item_at(psi_array, i, &mut item) != S_OK || item.is_null() {
                continue;
            }
            let item_obj = item as *const ComVtblBase;
            let item_vtbl = (*item_obj).vtbl;
            // IShellItem::GetDisplayName is slot 5, IUnknown::Release is slot 2.
            let get_display_name: extern "system" fn(*mut c_void, i32, *mut PWSTR) -> i32 =
                std::mem::transmute(*item_vtbl.add(5));
            let release: extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*item_vtbl.add(2));
            let mut psz: PWSTR = ptr::null_mut();
            if get_display_name(item, SIGDN_FILESYSPATH, &mut psz) == S_OK && !psz.is_null() {
                let s = wide_to_string(psz);
                CoTaskMemFree(psz as *const c_void);
                if !s.is_empty() {
                    out.push(s);
                }
            }
            release(item);
        }
    }
    out
}

fn launch_gui(mode: &str, psi_array: *mut c_void) -> i32 {
    let raw_paths = unsafe { extract_paths_from_item_array(psi_array) };
    let zips = filter_zip_paths(&raw_paths);
    if zips.is_empty() {
        return E_FAIL;
    }
    let Some(gui_path) = gui_exe_path() else {
        return E_FAIL;
    };
    let gui_str = gui_path.to_string_lossy();
    let cmd = build_gui_command_line(&gui_str, mode, &zips);
    let mut cmd_w: Vec<u16> = cmd.encode_utf16().collect();
    cmd_w.push(0);
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        CreateProcessW(
            ptr::null(),
            cmd_w.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            0,
            ptr::null(),
            ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return E_FAIL;
    }
    unsafe {
        windows_sys::Win32::Foundation::CloseHandle(pi.hThread);
        windows_sys::Win32::Foundation::CloseHandle(pi.hProcess);
    }
    S_OK
}

// ---------------------------------------------------------------------------
// IExplorerCommand implementation (root menu when `sub_index == None`, child otherwise)
// ---------------------------------------------------------------------------

#[repr(C)]
struct ExplorerCommand {
    vtbl: *const ExplorerCommandVtbl,
    refs: AtomicU32,
    sub_index: Option<usize>,
}

#[repr(C)]
struct ExplorerCommandVtbl {
    query_interface: extern "system" fn(*mut ExplorerCommand, *const GUID, *mut *mut c_void) -> i32,
    add_ref: extern "system" fn(*mut ExplorerCommand) -> u32,
    release: extern "system" fn(*mut ExplorerCommand) -> u32,
    get_title: extern "system" fn(*mut ExplorerCommand, *mut c_void, *mut PWSTR) -> i32,
    get_icon: extern "system" fn(*mut ExplorerCommand, *mut c_void, *mut PWSTR) -> i32,
    get_tooltip: extern "system" fn(*mut ExplorerCommand, *mut c_void, *mut PWSTR) -> i32,
    get_canonical_name: extern "system" fn(*mut ExplorerCommand, *mut GUID) -> i32,
    get_state: extern "system" fn(*mut ExplorerCommand, *mut c_void, i32, *mut u32) -> i32,
    invoke: extern "system" fn(*mut ExplorerCommand, *mut c_void, *mut c_void) -> i32,
    get_flags: extern "system" fn(*mut ExplorerCommand, *mut u32) -> i32,
    enum_subcommands: extern "system" fn(*mut ExplorerCommand, *mut *mut c_void) -> i32,
}

static EXPLORER_CMD_VTBL: ExplorerCommandVtbl = ExplorerCommandVtbl {
    query_interface: cmd_qi,
    add_ref: cmd_add_ref,
    release: cmd_release,
    get_title: cmd_get_title,
    get_icon: cmd_get_icon,
    get_tooltip: cmd_get_tooltip,
    get_canonical_name: cmd_get_canonical_name,
    get_state: cmd_get_state,
    invoke: cmd_invoke,
    get_flags: cmd_get_flags,
    enum_subcommands: cmd_enum_subcommands,
};

impl ExplorerCommand {
    fn new(sub_index: Option<usize>) -> *mut Self {
        DLL_REF_COUNT.fetch_add(1, Ordering::Relaxed);
        Box::into_raw(Box::new(Self {
            vtbl: &EXPLORER_CMD_VTBL,
            refs: AtomicU32::new(1),
            sub_index,
        }))
    }
}

extern "system" fn cmd_qi(
    this: *mut ExplorerCommand,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    unsafe {
        let iid = &*riid;
        if guid_eq(iid, &IID_IUNKNOWN) || guid_eq(iid, &IID_IEXPLORER_COMMAND) {
            *ppv = this as *mut c_void;
            cmd_add_ref(this);
            S_OK
        } else {
            *ppv = ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

extern "system" fn cmd_add_ref(this: *mut ExplorerCommand) -> u32 {
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

extern "system" fn cmd_release(this: *mut ExplorerCommand) -> u32 {
    unsafe {
        let prev = (*this).refs.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            std::sync::atomic::fence(Ordering::Acquire);
            drop(Box::from_raw(this));
            DLL_REF_COUNT.fetch_sub(1, Ordering::Relaxed);
        }
        prev - 1
    }
}

extern "system" fn cmd_get_title(
    this: *mut ExplorerCommand,
    _psi_array: *mut c_void,
    ppsz: *mut PWSTR,
) -> i32 {
    if ppsz.is_null() {
        return E_POINTER;
    }
    let title = unsafe {
        match (*this).sub_index {
            None => "Unzippy",
            Some(i) => SUBCOMMANDS[i].title,
        }
    };
    let s = alloc_cotask_wide(title);
    if s.is_null() {
        return E_FAIL;
    }
    unsafe { *ppsz = s };
    S_OK
}

extern "system" fn cmd_get_icon(
    this: *mut ExplorerCommand,
    _psi_array: *mut c_void,
    ppsz: *mut PWSTR,
) -> i32 {
    if ppsz.is_null() {
        return E_POINTER;
    }
    if unsafe { (*this).sub_index.is_some() } {
        unsafe { *ppsz = ptr::null_mut() };
        return E_NOTIMPL;
    }
    let Some(gui) = gui_exe_path() else {
        unsafe { *ppsz = ptr::null_mut() };
        return E_FAIL;
    };
    let icon = format!("{},0", gui.display());
    let s = alloc_cotask_wide(&icon);
    if s.is_null() {
        return E_FAIL;
    }
    unsafe { *ppsz = s };
    S_OK
}

extern "system" fn cmd_get_tooltip(
    this: *mut ExplorerCommand,
    _psi_array: *mut c_void,
    ppsz: *mut PWSTR,
) -> i32 {
    if ppsz.is_null() {
        return E_POINTER;
    }
    let tip = unsafe {
        match (*this).sub_index {
            None => "Extract .zip archives with Unzippy",
            Some(i) => SUBCOMMANDS[i].tooltip,
        }
    };
    let s = alloc_cotask_wide(tip);
    if s.is_null() {
        return E_FAIL;
    }
    unsafe { *ppsz = s };
    S_OK
}

extern "system" fn cmd_get_canonical_name(
    this: *mut ExplorerCommand,
    pguid: *mut GUID,
) -> i32 {
    if pguid.is_null() {
        return E_POINTER;
    }
    unsafe {
        *pguid = match (*this).sub_index {
            None => CLSID_UNZIPPY_CMD,
            Some(i) => GUID {
                data1: CLSID_UNZIPPY_CMD.data1.wrapping_add((i as u32) + 1),
                ..CLSID_UNZIPPY_CMD
            },
        };
    }
    S_OK
}

extern "system" fn cmd_get_state(
    this: *mut ExplorerCommand,
    psi_array: *mut c_void,
    _ok_to_be_slow: i32,
    pstate: *mut u32,
) -> i32 {
    if pstate.is_null() {
        return E_POINTER;
    }
    let show = if unsafe { (*this).sub_index.is_some() } || psi_array.is_null() {
        true
    } else {
        !filter_zip_paths(&unsafe { extract_paths_from_item_array(psi_array) }).is_empty()
    };
    unsafe {
        *pstate = if show { ECS_ENABLED } else { ECS_HIDDEN };
    }
    S_OK
}

extern "system" fn cmd_invoke(
    this: *mut ExplorerCommand,
    psi_array: *mut c_void,
    _pbc: *mut c_void,
) -> i32 {
    let mode = unsafe {
        match (*this).sub_index {
            None => "smart",
            Some(i) => SUBCOMMANDS[i].mode,
        }
    };
    launch_gui(mode, psi_array)
}

extern "system" fn cmd_get_flags(this: *mut ExplorerCommand, pflags: *mut u32) -> i32 {
    if pflags.is_null() {
        return E_POINTER;
    }
    unsafe {
        *pflags = if (*this).sub_index.is_none() {
            ECF_HASSUBCOMMANDS
        } else {
            ECF_DEFAULT
        };
    }
    S_OK
}

extern "system" fn cmd_enum_subcommands(
    this: *mut ExplorerCommand,
    ppenum: *mut *mut c_void,
) -> i32 {
    if ppenum.is_null() {
        return E_POINTER;
    }
    if unsafe { (*this).sub_index.is_some() } {
        unsafe { *ppenum = ptr::null_mut() };
        return E_NOTIMPL;
    }
    unsafe { *ppenum = EnumExplorerCommand::new(0) as *mut c_void };
    S_OK
}

// ---------------------------------------------------------------------------
// IEnumExplorerCommand implementation
// ---------------------------------------------------------------------------

#[repr(C)]
struct EnumExplorerCommand {
    vtbl: *const EnumExplorerCommandVtbl,
    refs: AtomicU32,
    pos: AtomicUsize,
}

#[repr(C)]
struct EnumExplorerCommandVtbl {
    query_interface: extern "system" fn(*mut EnumExplorerCommand, *const GUID, *mut *mut c_void) -> i32,
    add_ref: extern "system" fn(*mut EnumExplorerCommand) -> u32,
    release: extern "system" fn(*mut EnumExplorerCommand) -> u32,
    next: extern "system" fn(*mut EnumExplorerCommand, u32, *mut *mut c_void, *mut u32) -> i32,
    skip: extern "system" fn(*mut EnumExplorerCommand, u32) -> i32,
    reset: extern "system" fn(*mut EnumExplorerCommand) -> i32,
    clone: extern "system" fn(*mut EnumExplorerCommand, *mut *mut c_void) -> i32,
}

static ENUM_CMD_VTBL: EnumExplorerCommandVtbl = EnumExplorerCommandVtbl {
    query_interface: enum_qi,
    add_ref: enum_add_ref,
    release: enum_release,
    next: enum_next,
    skip: enum_skip,
    reset: enum_reset,
    clone: enum_clone,
};

impl EnumExplorerCommand {
    fn new(start: usize) -> *mut Self {
        DLL_REF_COUNT.fetch_add(1, Ordering::Relaxed);
        Box::into_raw(Box::new(Self {
            vtbl: &ENUM_CMD_VTBL,
            refs: AtomicU32::new(1),
            pos: AtomicUsize::new(start),
        }))
    }
}

extern "system" fn enum_qi(
    this: *mut EnumExplorerCommand,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    unsafe {
        let iid = &*riid;
        if guid_eq(iid, &IID_IUNKNOWN) || guid_eq(iid, &IID_IENUM_EXPLORER_COMMAND) {
            *ppv = this as *mut c_void;
            enum_add_ref(this);
            S_OK
        } else {
            *ppv = ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

extern "system" fn enum_add_ref(this: *mut EnumExplorerCommand) -> u32 {
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

extern "system" fn enum_release(this: *mut EnumExplorerCommand) -> u32 {
    unsafe {
        let prev = (*this).refs.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            std::sync::atomic::fence(Ordering::Acquire);
            drop(Box::from_raw(this));
            DLL_REF_COUNT.fetch_sub(1, Ordering::Relaxed);
        }
        prev - 1
    }
}

extern "system" fn enum_next(
    this: *mut EnumExplorerCommand,
    celt: u32,
    out: *mut *mut c_void,
    fetched: *mut u32,
) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    let mut written = 0u32;
    let total = SUBCOMMANDS.len();
    unsafe {
        while written < celt {
            let idx = (*this).pos.load(Ordering::Relaxed);
            if idx >= total {
                break;
            }
            (*this).pos.store(idx + 1, Ordering::Relaxed);
            *out.add(written as usize) = ExplorerCommand::new(Some(idx)) as *mut c_void;
            written += 1;
        }
        if !fetched.is_null() {
            *fetched = written;
        }
    }
    if written == celt { S_OK } else { S_FALSE }
}

extern "system" fn enum_skip(this: *mut EnumExplorerCommand, celt: u32) -> i32 {
    let total = SUBCOMMANDS.len();
    unsafe {
        let cur = (*this).pos.load(Ordering::Relaxed);
        let next = cur.saturating_add(celt as usize);
        if next <= total {
            (*this).pos.store(next, Ordering::Relaxed);
            S_OK
        } else {
            (*this).pos.store(total, Ordering::Relaxed);
            S_FALSE
        }
    }
}

extern "system" fn enum_reset(this: *mut EnumExplorerCommand) -> i32 {
    unsafe { (*this).pos.store(0, Ordering::Relaxed) };
    S_OK
}

extern "system" fn enum_clone(
    this: *mut EnumExplorerCommand,
    ppenum: *mut *mut c_void,
) -> i32 {
    if ppenum.is_null() {
        return E_POINTER;
    }
    unsafe {
        let pos = (*this).pos.load(Ordering::Relaxed);
        *ppenum = EnumExplorerCommand::new(pos) as *mut c_void;
    }
    S_OK
}

// ---------------------------------------------------------------------------
// IClassFactory + DLL entry points
// ---------------------------------------------------------------------------

#[repr(C)]
struct ClassFactory {
    vtbl: *const ClassFactoryVtbl,
    refs: AtomicU32,
}

#[repr(C)]
struct ClassFactoryVtbl {
    query_interface: extern "system" fn(*mut ClassFactory, *const GUID, *mut *mut c_void) -> i32,
    add_ref: extern "system" fn(*mut ClassFactory) -> u32,
    release: extern "system" fn(*mut ClassFactory) -> u32,
    create_instance: extern "system" fn(*mut ClassFactory, *mut c_void, *const GUID, *mut *mut c_void) -> i32,
    lock_server: extern "system" fn(*mut ClassFactory, i32) -> i32,
}

static CLASS_FACTORY_VTBL: ClassFactoryVtbl = ClassFactoryVtbl {
    query_interface: cf_qi,
    add_ref: cf_add_ref,
    release: cf_release,
    create_instance: cf_create_instance,
    lock_server: cf_lock_server,
};

impl ClassFactory {
    fn new() -> *mut Self {
        DLL_REF_COUNT.fetch_add(1, Ordering::Relaxed);
        Box::into_raw(Box::new(Self {
            vtbl: &CLASS_FACTORY_VTBL,
            refs: AtomicU32::new(1),
        }))
    }
}

extern "system" fn cf_qi(
    this: *mut ClassFactory,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    unsafe {
        let iid = &*riid;
        if guid_eq(iid, &IID_IUNKNOWN) || guid_eq(iid, &IID_ICLASS_FACTORY) {
            *ppv = this as *mut c_void;
            cf_add_ref(this);
            S_OK
        } else {
            *ppv = ptr::null_mut();
            E_NOINTERFACE
        }
    }
}

extern "system" fn cf_add_ref(this: *mut ClassFactory) -> u32 {
    unsafe { (*this).refs.fetch_add(1, Ordering::Relaxed) + 1 }
}

extern "system" fn cf_release(this: *mut ClassFactory) -> u32 {
    unsafe {
        let prev = (*this).refs.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            std::sync::atomic::fence(Ordering::Acquire);
            drop(Box::from_raw(this));
            DLL_REF_COUNT.fetch_sub(1, Ordering::Relaxed);
        }
        prev - 1
    }
}

extern "system" fn cf_create_instance(
    _this: *mut ClassFactory,
    punk_outer: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if !punk_outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    if riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    let cmd = ExplorerCommand::new(None);
    let hr = cmd_qi(cmd, riid, ppv);
    cmd_release(cmd);
    hr
}

extern "system" fn cf_lock_server(_this: *mut ClassFactory, flock: i32) -> i32 {
    if flock != 0 {
        DLL_REF_COUNT.fetch_add(1, Ordering::Relaxed);
    } else {
        DLL_REF_COUNT.fetch_sub(1, Ordering::Relaxed);
    }
    S_OK
}

/// # Safety
/// Standard COM entry point; `rclsid`, `riid`, and `ppv` must be valid pointers or null.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_POINTER;
    }
    unsafe {
        if !guid_eq(&*rclsid, &CLSID_UNZIPPY_CMD) {
            *ppv = ptr::null_mut();
            return CLASS_E_CLASSNOTAVAILABLE;
        }
    }
    let cf = ClassFactory::new();
    let hr = cf_qi(cf, riid, ppv);
    cf_release(cf);
    hr
}

#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> i32 {
    if DLL_REF_COUNT.load(Ordering::Relaxed) == 0 {
        S_OK
    } else {
        S_FALSE
    }
}
