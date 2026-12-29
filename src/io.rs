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
        Ok(ArchiveReader { file: f })
    }

    pub fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        pread_exact(&self.file, offset, buf)
    }
}

pub struct ArchiveReader {
    file: File,
}

impl ArchiveReader {
    pub fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        pread_exact(&self.file, offset, buf)
    }

    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        pread(&self.file, offset, buf)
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
