use std::path::Path;
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ,
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};
use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
};

const SUBKEY_MENU: &str = r"Software\Classes\SystemFileAssociations\.zip\shell\Unzippy";
const SUBKEY_APP: &str = r"Software\Classes\Applications\unzippy-gui.exe";
const SUBKEY_PROGID: &str = r"Software\Classes\Unzippy.ZipArchive";
const SUBKEY_OPENWITH: &str = r"Software\Classes\.zip\OpenWithProgids";
const PROGID_VALUE: &str = "Unzippy.ZipArchive";
const SUBKEY_ENV: &str = r"Environment";
const SUBKEY_THEME: &str = r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize";

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn set_sz(root: HKEY, subkey: &str, name: Option<&str>, val: &str) -> Result<(), String> {
    let sk = wide_null(subkey);
    let mut hkey: HKEY = ptr::null_mut();
    let rc = unsafe {
        RegCreateKeyExW(
            root,
            sk.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            ptr::null(),
            &mut hkey,
            ptr::null_mut(),
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(format!("RegCreateKeyExW({subkey}) failed: {rc}"));
    }
    let name_w = name.map(wide_null);
    let val_w = wide_null(val);
    let rc2 = unsafe {
        RegSetValueExW(
            hkey,
            name_w.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            0,
            REG_SZ,
            val_w.as_ptr() as *const u8,
            (val_w.len() * 2) as u32,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if rc2 != ERROR_SUCCESS {
        return Err(format!("RegSetValueExW({subkey}) failed: {rc2}"));
    }
    Ok(())
}

fn delete_tree(root: HKEY, subkey: &str) {
    let sk = wide_null(subkey);
    unsafe {
        let _ = RegDeleteTreeW(root, sk.as_ptr());
    }
}

fn delete_value(root: HKEY, subkey: &str, name: &str) {
    let sk = wide_null(subkey);
    let mut hkey: HKEY = ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(root, sk.as_ptr(), 0, KEY_WRITE, &mut hkey) };
    if rc == ERROR_SUCCESS {
        let nw = wide_null(name);
        unsafe {
            let _ = RegDeleteValueW(hkey, nw.as_ptr());
            RegCloseKey(hkey);
        }
    }
}

fn query_string(root: HKEY, subkey: &str, name: &str) -> Option<(String, u32)> {
    let sk = wide_null(subkey);
    let mut hkey: HKEY = ptr::null_mut();
    if unsafe { RegOpenKeyExW(root, sk.as_ptr(), 0, KEY_READ, &mut hkey) } != ERROR_SUCCESS {
        return None;
    }
    let nw = wide_null(name);
    let mut typ: u32 = 0;
    let mut bytes: u32 = 0;
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            nw.as_ptr(),
            ptr::null_mut(),
            &mut typ,
            ptr::null_mut(),
            &mut bytes,
        )
    };
    if rc != ERROR_SUCCESS || bytes == 0 {
        unsafe { RegCloseKey(hkey) };
        return None;
    }
    let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
    let rc2 = unsafe {
        RegQueryValueExW(
            hkey,
            nw.as_ptr(),
            ptr::null_mut(),
            &mut typ,
            buf.as_mut_ptr() as *mut u8,
            &mut bytes,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if rc2 != ERROR_SUCCESS {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some((String::from_utf16_lossy(&buf[..end]), typ))
}

pub fn is_dark_mode() -> bool {
    let sk = wide_null(SUBKEY_THEME);
    let mut hkey: HKEY = ptr::null_mut();
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sk.as_ptr(), 0, KEY_READ, &mut hkey) }
        != ERROR_SUCCESS
    {
        return false;
    }
    let nw = wide_null("AppsUseLightTheme");
    let mut val: u32 = 1;
    let mut bytes: u32 = 4;
    let mut typ: u32 = 0;
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            nw.as_ptr(),
            ptr::null_mut(),
            &mut typ,
            &mut val as *mut u32 as *mut u8,
            &mut bytes,
        )
    };
    unsafe { RegCloseKey(hkey) };
    rc == ERROR_SUCCESS && val == 0
}

fn notify_shell_and_env() {
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, ptr::null(), ptr::null());
        let env_w = wide_null("Environment");
        let mut _res: usize = 0;
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST as HWND,
            WM_SETTINGCHANGE,
            0,
            env_w.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            1000,
            &mut _res,
        );
    }
}

pub fn install_shell_integration(exe_path: &Path) -> Result<(), String> {
    let exe = exe_path.to_string_lossy();
    let icon = format!("{exe},0");

    // Cascading context menu on `.zip` (HKCU, no admin required).
    set_sz(HKEY_CURRENT_USER, SUBKEY_MENU, Some("MUIVerb"), "Unzippy")?;
    set_sz(HKEY_CURRENT_USER, SUBKEY_MENU, Some("Icon"), &icon)?;
    set_sz(HKEY_CURRENT_USER, SUBKEY_MENU, Some("SubCommands"), "")?;

    let items = [
        ("01_smart", "Extract Here (Smart)", "smart"),
        ("02_folder", "Extract to Folder", "folder"),
        ("03_here", "Extract Directly Here", "here"),
        ("04_pick", "Extract to...", "pick"),
    ];
    for (id, label, mode) in items {
        let item_key = format!(r"{SUBKEY_MENU}\shell\{id}");
        let cmd_key = format!(r"{item_key}\command");
        let cmd = format!("\"{exe}\" --mode {mode} \"%1\"");
        set_sz(HKEY_CURRENT_USER, &item_key, None, label)?;
        set_sz(HKEY_CURRENT_USER, &item_key, Some("Icon"), &icon)?;
        set_sz(HKEY_CURRENT_USER, &cmd_key, None, &cmd)?;
    }

    // "Open with" + ProgID so users can make Unzippy their default `.zip` handler.
    let open_cmd = format!("\"{exe}\" --mode smart \"%1\"");
    set_sz(HKEY_CURRENT_USER, SUBKEY_APP, Some("FriendlyAppName"), "Unzippy")?;
    set_sz(
        HKEY_CURRENT_USER,
        &format!(r"{SUBKEY_APP}\shell\open\command"),
        None,
        &open_cmd,
    )?;
    set_sz(
        HKEY_CURRENT_USER,
        &format!(r"{SUBKEY_APP}\SupportedTypes"),
        Some(".zip"),
        "",
    )?;

    set_sz(HKEY_CURRENT_USER, SUBKEY_PROGID, None, "ZIP Archive (Unzippy)")?;
    set_sz(
        HKEY_CURRENT_USER,
        &format!(r"{SUBKEY_PROGID}\DefaultIcon"),
        None,
        &icon,
    )?;
    set_sz(
        HKEY_CURRENT_USER,
        &format!(r"{SUBKEY_PROGID}\shell\open\command"),
        None,
        &open_cmd,
    )?;
    set_sz(HKEY_CURRENT_USER, SUBKEY_OPENWITH, Some(PROGID_VALUE), "")?;

    notify_shell_and_env();
    Ok(())
}

pub fn add_dir_to_user_path(dir: &Path) -> Result<(), String> {
    let dir_str = dir.to_string_lossy();
    let dir_norm = dir_str.trim_end_matches('\\').to_ascii_lowercase();
    let (existing, typ) = query_string(HKEY_CURRENT_USER, SUBKEY_ENV, "Path")
        .unwrap_or_else(|| (String::new(), REG_EXPAND_SZ));
    let already_present = existing
        .split(';')
        .any(|p| p.trim().trim_end_matches('\\').to_ascii_lowercase() == dir_norm);
    if already_present {
        return Ok(());
    }
    let updated = if existing.trim().is_empty() {
        dir_str.into_owned()
    } else if existing.ends_with(';') {
        format!("{existing}{dir_str}")
    } else {
        format!("{existing};{dir_str}")
    };
    let sk = wide_null(SUBKEY_ENV);
    let mut hkey: HKEY = ptr::null_mut();
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            sk.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            ptr::null(),
            &mut hkey,
            ptr::null_mut(),
        )
    };
    if rc != ERROR_SUCCESS {
        return Err(format!("RegCreateKeyExW(Environment) failed: {rc}"));
    }
    let nw = wide_null("Path");
    let vw = wide_null(&updated);
    let save_type = if typ == REG_SZ || typ == REG_EXPAND_SZ {
        typ
    } else {
        REG_EXPAND_SZ
    };
    let rc2 = unsafe {
        RegSetValueExW(
            hkey,
            nw.as_ptr(),
            0,
            save_type,
            vw.as_ptr() as *const u8,
            (vw.len() * 2) as u32,
        )
    };
    unsafe { RegCloseKey(hkey) };
    if rc2 != ERROR_SUCCESS {
        return Err(format!("RegSetValueExW(Path) failed: {rc2}"));
    }
    notify_shell_and_env();
    Ok(())
}

pub fn remove_dir_from_user_path(dir: &Path) {
    let Some((existing, typ)) = query_string(HKEY_CURRENT_USER, SUBKEY_ENV, "Path") else {
        return;
    };
    let dir_norm = dir.to_string_lossy().trim_end_matches('\\').to_ascii_lowercase();
    let kept: Vec<&str> = existing
        .split(';')
        .filter(|p| {
            let t = p.trim();
            !t.is_empty() && t.trim_end_matches('\\').to_ascii_lowercase() != dir_norm
        })
        .collect();
    let updated = kept.join(";");
    if updated == existing {
        return;
    }
    let sk = wide_null(SUBKEY_ENV);
    let mut hkey: HKEY = ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, sk.as_ptr(), 0, KEY_WRITE, &mut hkey) };
    if rc == ERROR_SUCCESS {
        let nw = wide_null("Path");
        let vw = wide_null(&updated);
        let save_type = if typ == REG_SZ || typ == REG_EXPAND_SZ {
            typ
        } else {
            REG_EXPAND_SZ
        };
        unsafe {
            let _ = RegSetValueExW(
                hkey,
                nw.as_ptr(),
                0,
                save_type,
                vw.as_ptr() as *const u8,
                (vw.len() * 2) as u32,
            );
            RegCloseKey(hkey);
        }
    }
}

pub fn uninstall_shell_integration(exe_path: &Path) {
    delete_tree(HKEY_CURRENT_USER, SUBKEY_MENU);
    delete_tree(HKEY_CURRENT_USER, SUBKEY_APP);
    delete_tree(HKEY_CURRENT_USER, SUBKEY_PROGID);
    delete_value(HKEY_CURRENT_USER, SUBKEY_OPENWITH, PROGID_VALUE);
    if let Some(dir) = exe_path.parent() {
        remove_dir_from_user_path(dir);
    }
    let _ = ERROR_FILE_NOT_FOUND;
    notify_shell_and_env();
}
