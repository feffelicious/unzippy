#[cfg(windows)]
pub fn run(args: &[String]) -> Result<String, String> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::process::Command;
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_NON_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT,
        FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
    };
    use windows_sys::Win32::Foundation::{
        GENERIC_WRITE, HANDLE, STATUS_SUCCESS, UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_WRITE_DATA, GetFileSizeEx, SYNCHRONIZE, WriteFile,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};

    if args.first().map(|s| s.as_str()) == Some("--child") {
        let dir = Path::new(&args[1]);
        let name = &args[2];
        let write_bytes: usize = args[3].parse().map_err(|e| format!("{e}"))?;
        let alloc_bytes: i64 = 16 * 1024 * 1024;
        let dir_wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let parent_h = unsafe {
            windows_sys::Win32::Storage::FileSystem::CreateFileW(
                dir_wide.as_ptr(),
                windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                windows_sys::Win32::Storage::FileSystem::OPEN_EXISTING,
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if parent_h == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return Err("open parent dir failed".into());
        }
        let name_u16: Vec<u16> = name.encode_utf16().collect();
        let bytes = (name_u16.len() * 2) as u16;
        let us = UNICODE_STRING {
            Length: bytes,
            MaximumLength: bytes,
            Buffer: name_u16.as_ptr() as *mut u16,
        };
        let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
        oa.Length = std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32;
        oa.RootDirectory = parent_h;
        oa.ObjectName = &us as *const _ as *mut _;
        let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        let mut handle: HANDLE = std::ptr::null_mut();
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                GENERIC_WRITE | FILE_WRITE_DATA | SYNCHRONIZE,
                &oa,
                &mut iosb,
                &alloc_bytes,
                FILE_ATTRIBUTE_NORMAL,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                FILE_CREATE,
                FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
                std::ptr::null(),
                0,
            )
        };
        if status != STATUS_SUCCESS {
            return Err(format!("NtCreateFile failed: {status:#010x}"));
        }
        if write_bytes > 0 {
            let buf = vec![0xA5u8; write_bytes];
            let mut written = 0u32;
            let ok = unsafe {
                WriteFile(
                    handle,
                    buf.as_ptr(),
                    write_bytes as u32,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || written as usize != write_bytes {
                return Err("WriteFile failed".into());
            }
        }
        // Hard kill WITHOUT CloseHandle to verify AllocationSize does not extend visible EOF!
        unsafe { TerminateProcess(GetCurrentProcess(), 99) };
        unreachable!();
    }

    if args.len() < 2 {
        return Err("usage: m5_5_hardkill <refs_dir> <ntfs_dir>".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut entries = Vec::new();
    let mut all_pass = true;
    for (label, dir_str) in [("ReFS", &args[0]), ("NTFS", &args[1])] {
        let dir = Path::new(dir_str);
        let _ = std::fs::remove_dir_all(dir);
        std::fs::create_dir_all(dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
        for write_bytes in [0usize, 4096usize] {
            let fname = format!("hardkill_{write_bytes}.bin");
            let status = Command::new(&exe)
                .args(["m5_5_hardkill", "--child", dir_str, &fname, &write_bytes.to_string()])
                .status()
                .map_err(|e| format!("spawn child: {e}"))?;
            let path = dir.join(&fname);
            let meta_len = std::fs::metadata(&path)
                .map_err(|e| format!("metadata {}: {e}", path.display()))?
                .len();
            // Also check via Win32 GetFileSizeEx directly.
            let p_wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            let mut api_size = -1i64;
            let fh = unsafe {
                windows_sys::Win32::Storage::FileSystem::CreateFileW(
                    p_wide.as_ptr(),
                    windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null(),
                    windows_sys::Win32::Storage::FileSystem::OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                )
            };
            if fh != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
                let mut sz = 0i64;
                if unsafe { GetFileSizeEx(fh, &mut sz) } != 0 {
                    api_size = sz;
                }
                unsafe { windows_sys::Win32::Foundation::CloseHandle(fh) };
            }
            let _ = std::ptr::null::<c_void>();
            let pass = status.code() == Some(99)
                && meta_len == write_bytes as u64
                && api_size == write_bytes as i64;
            if !pass {
                all_pass = false;
            }
            entries.push(format!(
                "    {{\"fs\": \"{label}\", \"alloc_bytes\": 16777216, \"written_bytes\": {write_bytes}, \"child_exit_code\": {}, \"metadata_len\": {meta_len}, \"get_file_size_ex\": {api_size}, \"pass\": {pass}}}",
                status.code().unwrap_or(-1),
            ));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    Ok(format!(
        "{{\n  \"probe\": \"M5.5-hardkill\",\n  \"all_pass\": {all_pass},\n  \"results\": [\n{}\n  ]\n}}",
        entries.join(",\n")
    ))
}

#[cfg(not(windows))]
pub fn run(_args: &[String]) -> Result<String, String> {
    Err("m5_5_hardkill is Windows-only".into())
}
