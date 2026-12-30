use std::io;
use std::path::Path;
use std::time::SystemTime;

use crate::error::Result;
use crate::io::FileId;
use crate::plan::DirNode;

#[cfg(windows)]
pub mod win;
#[cfg(unix)]
pub mod unix;

#[cfg(windows)]
pub use win::{
    AnchoredDir, AsyncPositionedHandle, DestFs, DirHandle, FileGuard, PositionedWriteSession,
    RawDirHandle,
};
#[cfg(unix)]
pub use unix::{
    AnchoredDir, AsyncPositionedHandle, DestFs, DirHandle, FileGuard, PositionedWriteSession,
    RawDirHandle,
};

pub const PREALLOC_MIN_BYTES: u64 = 256 * 1024;
pub const POSITIONED_MIN_BYTES: u64 = 64 * 1024 * 1024;
pub const POSITIONED_WRITER_HANDLES: usize = 4;
pub const DEFAULT_DIR_CACHE_CAP: usize = 1024;

/// Lightweight per-directory concurrent open-slot limiter (`limit == 0` = unrestricted).
/// Held ONLY across the `open`/`NtCreateFile` creation syscall — never across decode,
/// write, timestamp, or close.
pub struct DirOpenGate {
    limit: usize,
    active: std::sync::Mutex<usize>,
    cvar: std::sync::Condvar,
}

pub struct OpenPermit<'a> {
    gate: Option<&'a DirOpenGate>,
}

impl DirOpenGate {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            active: std::sync::Mutex::new(0),
            cvar: std::sync::Condvar::new(),
        }
    }

    pub fn acquire(&self) -> OpenPermit<'_> {
        if self.limit == 0 {
            return OpenPermit { gate: None };
        }
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= self.limit {
            active = self.cvar.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        OpenPermit { gate: Some(self) }
    }
}

impl Drop for OpenPermit<'_> {
    fn drop(&mut self) {
        if let Some(gate) = self.gate {
            let mut active = gate.active.lock().unwrap_or_else(|e| e.into_inner());
            *active -= 1;
            gate.cvar.notify_one();
        }
    }
}

/// Platform-neutral helper to open/create destination root and upfront directory trie.
pub fn open_and_prepare_dirs(
    dest_root: &Path,
    dirs: &[DirNode],
    archive_id: FileId,
    max_cache_cap: usize,
    workers: usize,
) -> Result<DestFs> {
    let fs = DestFs::open_root(dest_root, archive_id, max_cache_cap)?;
    if dirs.len() > 1 {
        fs.create_all_dirs(dirs, workers)?;
    }
    Ok(fs)
}

#[derive(Debug, Clone, Copy)]
pub struct FileMeta {
    pub mtime: Option<SystemTime>,
    pub creator_os: u8,
    pub external_attrs: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateResult {
    Created,
    AlreadyExists,
}

pub fn write_all_raw<F: FnMut(&[u8]) -> io::Result<()>>(
    data: &[u8],
    mut write_fn: F,
) -> io::Result<()> {
    if !data.is_empty() {
        write_fn(data)?;
    }
    Ok(())
}

/// Helper to query Unix `RLIMIT_NOFILE` worker cap (`None` on Windows).
#[cfg(windows)]
pub fn max_fd_workers_for_host() -> Option<usize> {
    None
}

#[cfg(unix)]
pub fn max_fd_workers_for_host() -> Option<usize> {
    unix::raise_and_query_nofile_workers().ok()
}

#[cfg(windows)]
pub fn dir_cache_cap_for_host(workers: usize) -> usize {
    DEFAULT_DIR_CACHE_CAP.max(workers)
}

#[cfg(unix)]
pub fn dir_cache_cap_for_host(workers: usize) -> usize {
    unix::clamped_dir_cache_cap(workers, DEFAULT_DIR_CACHE_CAP)
}
