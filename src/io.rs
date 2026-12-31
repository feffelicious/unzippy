use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use crate::error::{Result, UnzippyError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    #[cfg(windows)]
    pub volume_serial: u32,
    #[cfg(windows)]
    pub file_index: u64,
    #[cfg(unix)]
    pub dev: u64,
    #[cfg(unix)]
    pub ino: u64,
}

pub struct ArchiveFile {
    path: PathBuf,
    file: File,
    len: u64,
    id: FileId,
}

impl ArchiveFile {
    pub fn open(path: &Path) -> Result<Self> {
        let file = open_archive_readonly(path)?;
        let meta = file.metadata().map_err(|e| {
            UnzippyError::runtime(format!("cannot stat archive '{}': {e}", path.display()))
        })?;
        if !meta.is_file() {
            return Err(UnzippyError::runtime(format!(
                "archive '{}' is not a regular file",
                path.display()
            )));
        }
        let len = meta.len();
        #[cfg(target_os = "macos")]
        apply_macos_read_hints(&file, len);
        let id = file_id(&file).map_err(|e| {
            UnzippyError::runtime(format!(
                "cannot query file identity for '{}': {e}",
                path.display()
            ))
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            len,
            id,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn id(&self) -> FileId {
        self.id
    }

    pub fn primary_reader(&self) -> &File {
        &self.file
    }

    pub fn open_worker_handle(&self) -> Result<ArchiveReader> {
        let f = open_archive_readonly(&self.path)?;
        #[cfg(target_os = "macos")]
        apply_macos_read_hints(&f, self.len);
        Ok(ArchiveReader {
            file: f,
            read_calls: std::sync::atomic::AtomicU64::new(0),
            #[cfg(target_os = "macos")]
            archive_len: self.len,
        })
    }

    pub fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        pread_exact(&self.file, offset, buf)
    }
}

pub struct ArchiveReader {
    file: File,
    read_calls: std::sync::atomic::AtomicU64,
    #[cfg(target_os = "macos")]
    archive_len: u64,
}

impl ArchiveReader {
    pub fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.read_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        #[cfg(target_os = "macos")]
        maybe_macos_rdadvise_next(&self.file, self.archive_len, offset, buf.len());
        pread_exact(&self.file, offset, buf)
    }

    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.read_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        pread(&self.file, offset, buf)
    }

    #[inline]
    pub fn read_calls(&self) -> u64 {
        self.read_calls.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(target_os = "macos")]
const MACOS_LARGE_IO_MIN_BYTES: u64 = 64 * 1024 * 1024;

#[cfg(target_os = "macos")]
fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name)
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

#[cfg(target_os = "macos")]
fn macos_nocache_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| env_flag_enabled("UNZIPPY_MACOS_NOCACHE"))
}

#[cfg(target_os = "macos")]
fn macos_rdadvise_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| env_flag_enabled("UNZIPPY_MACOS_RDADVISE"))
}

#[cfg(target_os = "macos")]
fn apply_macos_read_hints(file: &File, len: u64) {
    use std::os::unix::io::AsRawFd;
    if len < MACOS_LARGE_IO_MIN_BYTES {
        return;
    }
    let fd = file.as_raw_fd();
    if macos_nocache_enabled() {
        let _ = unsafe { libc::fcntl(fd, libc::F_NOCACHE, 1) };
    }
    if macos_rdadvise_enabled() {
        let _ = unsafe { libc::fcntl(fd, libc::F_RDAHEAD, 1) };
        let initial = len.min(16 * 1024 * 1024) as libc::c_int;
        let radv = libc::radvisory {
            ra_offset: 0,
            ra_count: initial,
        };
        let _ = unsafe { libc::fcntl(fd, libc::F_RDADVISE, &radv) };
    }
}

#[cfg(target_os = "macos")]
fn maybe_macos_rdadvise_next(file: &File, archive_len: u64, offset: u64, read_len: usize) {
    use std::os::unix::io::AsRawFd;
    if archive_len < MACOS_LARGE_IO_MIN_BYTES
        || read_len < 512 * 1024
        || !macos_rdadvise_enabled()
    {
        return;
    }
    let next_off = offset.saturating_add(read_len as u64);
    if next_off >= archive_len {
        return;
    }
    let advise_len = (archive_len - next_off)
        .min((read_len as u64).min(4 * 1024 * 1024)) as libc::c_int;
    if advise_len > 0 {
        let radv = libc::radvisory {
            ra_offset: next_off as libc::off_t,
            ra_count: advise_len,
        };
        let _ = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_RDADVISE, &radv) };
    }
}

#[cfg(windows)]
fn open_archive_readonly(path: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    // Share READ only (no SHARE_WRITE / SHARE_DELETE) so external processes cannot
    // delete or rename the archive while we are reading it.
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
        .map_err(|e| {
            UnzippyError::runtime(format!("cannot open archive '{}': {e}", path.display()))
        })
}

#[cfg(unix)]
fn open_archive_readonly(path: &Path) -> Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|e| {
            UnzippyError::runtime(format!("cannot open archive '{}': {e}", path.display()))
        })
}

#[cfg(windows)]
pub fn file_id(file: &File) -> io::Result<FileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as _, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(FileId {
        volume_serial: info.dwVolumeSerialNumber,
        file_index: ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64),
    })
}

#[cfg(unix)]
pub fn file_id(file: &File) -> io::Result<FileId> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    Ok(FileId {
        dev: m.dev(),
        ino: m.ino(),
    })
}

#[cfg(windows)]
pub fn pread(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

#[cfg(unix)]
pub fn pread(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

pub fn pread_exact(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        let n = pread(file, offset, buf)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading archive",
            ));
        }
        offset = offset.checked_add(n as u64).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "archive read offset overflow")
        })?;
        buf = &mut buf[n..];
    }
    Ok(())
}
