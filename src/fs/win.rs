use std::collections::HashMap;
use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
    FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT, FILE_RENAME_IGNORE_READONLY_ATTRIBUTE,
    FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS, FILE_SYNCHRONOUS_IO_NONALERT,
    NtCreateFile,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    NTSTATUS, STATUS_OBJECT_NAME_COLLISION, STATUS_OBJECT_NAME_EXISTS, STATUS_SUCCESS,
    UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, DELETE, FILE_ALLOCATION_INFO,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_DISPOSITION_INFO, FILE_READ_ATTRIBUTES,
    FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_GENERIC_WRITE, FileAllocationInfo,
    FileBasicInfo, FileDispositionInfo, GetFileInformationByHandle, GetVolumeInformationByHandleW,
    OPEN_EXISTING, SYNCHRONIZE, SetFileInformationByHandle, WriteFile,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, GetOverlappedResult, IO_STATUS_BLOCK, OVERLAPPED,
};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent};

#[repr(C)]
struct FileRenameInfoExLayout {
    flags: u32,
    root_directory: HANDLE,
    file_name_length: u32,
    file_name: [u16; 1],
}

use crate::error::{Result, UnzippyError};
use crate::fs::{
    DEFAULT_DIR_CACHE_CAP, DirOpenGate, FileMeta, POSITIONED_MIN_BYTES, PREALLOC_MIN_BYTES,
};
use crate::io::FileId;
use crate::plan::DirNode;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);
static FS_DEBUG: OnceLock<bool> = OnceLock::new();

#[inline]
fn fs_debug_enabled() -> bool {
    *FS_DEBUG.get_or_init(|| {
        std::env::var("UNZIPPY_FS_DEBUG")
            .is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true"))
    })
}

pub type RawDirHandle = HANDLE;

/// Anchored directory handle held across a directory batch to avoid per-file `dir_cache` mutex lookups.
pub struct AnchoredDir {
    _owned: Option<std::sync::Arc<DirHandle>>,
    raw: HANDLE,
}

impl AnchoredDir {
    #[inline]
    pub fn raw(&self) -> RawDirHandle {
        self.raw
    }
}

const STATUS_OBJ_COLLISION: NTSTATUS = STATUS_OBJECT_NAME_COLLISION;
const STATUS_OBJ_EXISTS: NTSTATUS = STATUS_OBJECT_NAME_EXISTS;

/// Owned Windows HANDLE wrapper.
pub struct DirHandle(HANDLE);
unsafe impl Send for DirHandle {}
unsafe impl Sync for DirHandle {}

impl DirHandle {
    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for DirHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

pub struct DestFs {
    root: DirHandle,
    archive_id: FileId,
    is_refs: bool,
    cache_cap: usize,
    dir_cache: Mutex<HashMap<u32, std::sync::Arc<DirHandle>>>,
    dbg_files: AtomicU64,
    dbg_create_ns: AtomicU64,
    dbg_write_ns: AtomicU64,
    dbg_mtime_ns: AtomicU64,
    dbg_close_ns: AtomicU64,
}

impl Drop for DestFs {
    fn drop(&mut self) {
        if fs_debug_enabled() {
            let files = self.dbg_files.load(Ordering::Relaxed);
            if files > 0 {
                eprintln!(
                    "win_fs: files={} create_cpu_ms={:.1} write_cpu_ms={:.1} mtime_cpu_ms={:.1} close_cpu_ms={:.1}",
                    files,
                    self.dbg_create_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0,
                    self.dbg_write_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0,
                    self.dbg_mtime_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0,
                    self.dbg_close_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0,
                );
            }
        }
    }
}

unsafe impl Send for DestFs {}
unsafe impl Sync for DestFs {}

impl DestFs {
    pub fn open_root(dest_root: &Path, archive_id: FileId, max_cache_cap: usize) -> Result<Self> {
        std::fs::create_dir_all(dest_root).map_err(|e| {
            UnzippyError::runtime(format!(
                "cannot create destination directory '{}': {e}",
                dest_root.display()
            ))
        })?;
        let meta = std::fs::metadata(dest_root).map_err(|e| {
            UnzippyError::runtime(format!(
                "cannot stat destination '{}': {e}",
                dest_root.display()
            ))
        })?;
        if !meta.is_dir() {
            return Err(UnzippyError::runtime(format!(
                "destination '{}' exists and is not a directory",
                dest_root.display()
            )));
        }

        let wide = to_wide_null(dest_root.as_os_str());
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            return Err(UnzippyError::runtime(format!(
                "cannot open destination directory '{}': {}",
                dest_root.display(),
                io::Error::last_os_error()
            )));
        }
        let is_refs = is_refs_volume(h);
        Ok(Self {
            root: DirHandle(h),
            archive_id,
            is_refs,
            cache_cap: max_cache_cap.clamp(1, DEFAULT_DIR_CACHE_CAP),
            dir_cache: Mutex::new(HashMap::new()),
            dbg_files: AtomicU64::new(0),
            dbg_create_ns: AtomicU64::new(0),
            dbg_write_ns: AtomicU64::new(0),
            dbg_mtime_ns: AtomicU64::new(0),
            dbg_close_ns: AtomicU64::new(0),
        })
    }

    /// Returns `true` when the destination volume cleared the Wave 2 positioned-Deflate gate.
    /// On Windows, ReFS achieves 1.6×–2.6× with 0/150 tail stalls, whereas NTFS regresses
    /// sharply under out-of-order writes due to synchronous VDL zero-filling locks.
    #[inline]
    pub fn supports_auto_positioned_deflate(&self) -> bool {
        self.is_refs
    }

    pub fn create_all_dirs(&self, dirs: &[DirNode], workers: usize) -> Result<()> {
        if workers <= 1 || dirs.len() < 64 {
            return self.create_all_dirs_serial(dirs);
        }

        // Compute depth per node (`dirs` is topologically ordered: parent < child).
        let mut depths = vec![0usize; dirs.len()];
        let mut max_depth = 0usize;
        for (i, node) in dirs.iter().enumerate().skip(1) {
            let d = if node.parent == 0 {
                1
            } else {
                depths[node.parent as usize] + 1
            };
            depths[i] = d;
            if d > max_depth {
                max_depth = d;
            }
        }
        let mut levels: Vec<Vec<u32>> = vec![Vec::new(); max_depth];
        for (i, &d) in depths.iter().enumerate().skip(1) {
            levels[d - 1].push(i as u32);
        }

        for level in levels {
            if level.is_empty() {
                continue;
            }
            // Group entries in this depth level by parent handle so threads never contend
            // on the same parent directory index.
            let mut by_parent: HashMap<u32, Vec<u32>> = HashMap::new();
            for id in level {
                let p = dirs[id as usize].parent;
                by_parent.entry(p).or_default().push(id);
            }
            let total_in_level: usize = by_parent.values().map(|v| v.len()).sum();
            if total_in_level < 32 || by_parent.len() < 4 {
                for (parent_id, children) in by_parent {
                    self.create_parent_batch(dirs, parent_id, &children)?;
                }
                continue;
            }

            let batches: Vec<(u32, Vec<u32>)> = by_parent.into_iter().collect();
            let cursor = AtomicU64::new(0);
            let first_err: Mutex<Option<UnzippyError>> = Mutex::new(None);
            let n_threads = workers.min(batches.len());

            std::thread::scope(|s| {
                for _ in 0..n_threads {
                    let batches_ref = &batches;
                    let cursor_ref = &cursor;
                    let err_ref = &first_err;
                    s.spawn(move || loop {
                        if err_ref.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                            break;
                        }
                        let idx = cursor_ref.fetch_add(1, Ordering::Relaxed) as usize;
                        let Some((parent_id, children)) = batches_ref.get(idx) else {
                            break;
                        };
                        if let Err(e) = self.create_parent_batch(dirs, *parent_id, children) {
                            let mut slot = err_ref.lock().unwrap_or_else(|e| e.into_inner());
                            if slot.is_none() {
                                *slot = Some(e);
                            }
                            break;
                        }
                    });
                }
            });

            if let Some(err) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
                return Err(err);
            }
        }
        Ok(())
    }

    fn create_parent_batch(&self, dirs: &[DirNode], parent_id: u32, children: &[u32]) -> Result<()> {
        let parent_arc = if parent_id == 0 {
            None
        } else {
            Some(self.get_dir_handle(dirs, parent_id)?)
        };
        let parent_h = parent_arc.as_ref().map_or(self.root.0, |h| h.0);
        let mut to_cache = Vec::new();
        let need_cache = {
            let cache = self.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.len() < self.cache_cap
        };
        for &id in children {
            let h = nt_open_or_create_dir(parent_h, &dirs[id as usize].name)?;
            if need_cache && to_cache.len() < 16 {
                to_cache.push((id, std::sync::Arc::new(h)));
            }
        }
        if !to_cache.is_empty() {
            let mut cache = self.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
            for (id, h) in to_cache {
                if cache.len() >= self.cache_cap {
                    break;
                }
                cache.insert(id, h);
            }
        }
        Ok(())
    }

    fn create_all_dirs_serial(&self, dirs: &[DirNode]) -> Result<()> {
        let mut cache = self.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
        for (i, node) in dirs.iter().enumerate().skip(1) {
            let parent_arc = if node.parent == 0 {
                None
            } else if let Some(h) = cache.get(&node.parent) {
                Some(h.clone())
            } else {
                drop(cache);
                let h = self.get_dir_handle(dirs, node.parent)?;
                cache = self.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
                Some(h)
            };
            let parent_h = parent_arc.as_ref().map_or(self.root.0, |h| h.0);
            let h = nt_open_or_create_dir(parent_h, &node.name)?;
            if cache.len() < self.cache_cap {
                cache.insert(i as u32, std::sync::Arc::new(h));
            }
            // Otherwise `h` is dropped cleanly here; later children re-open via `get_dir_handle`.
        }
        Ok(())
    }

    pub fn get_dir_handle(&self, dirs: &[DirNode], dir_id: u32) -> Result<std::sync::Arc<DirHandle>> {
        if dir_id == 0 {
            // Re-borrow root via a duplicated? Better: caller handles root separately.
            return Err(UnzippyError::runtime("internal: use root_handle() for dir_id 0"));
        }
        {
            let cache = self.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(h) = cache.get(&dir_id) {
                return Ok(h.clone());
            }
        }
        // Walk from nearest cached ancestor down to dir_id.
        let mut chain = Vec::new();
        let mut cur = dir_id;
        let mut ancestor: Option<std::sync::Arc<DirHandle>> = None;
        {
            let cache = self.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
            while cur != 0 {
                if let Some(h) = cache.get(&cur) {
                    ancestor = Some(h.clone());
                    break;
                }
                chain.push(cur);
                cur = dirs[cur as usize].parent;
            }
        }
        chain.reverse();
        let mut current = ancestor;
        for id in chain {
            let parent_raw = current.as_ref().map_or(self.root.0, |h| h.0);
            let h = std::sync::Arc::new(nt_open_existing_dir_nofollow(
                parent_raw,
                &dirs[id as usize].name,
            )?);
            let mut cache = self.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= self.cache_cap
                && let Some(&evict_k) = cache.keys().next()
            {
                cache.remove(&evict_k);
            }
            cache.insert(id, h.clone());
            current = Some(h);
        }
        Ok(current.unwrap())
    }

    pub fn root_handle(&self) -> HANDLE {
        self.root.0
    }

    pub fn archive_id(&self) -> FileId {
        self.archive_id
    }

    pub fn open_dir_ref(&self, dirs: &[DirNode], dir_id: u32) -> Result<AnchoredDir> {
        if dir_id == 0 {
            Ok(AnchoredDir {
                _owned: None,
                raw: self.root.0,
            })
        } else {
            let h = self.get_dir_handle(dirs, dir_id)?;
            let raw = h.0;
            Ok(AnchoredDir {
                _owned: Some(h),
                raw,
            })
        }
    }

    /// Create or safely overwrite a file relative to the anchored parent directory handle.
    /// Calls `write_fn` with an open handle; commits atomically according to `docs/plan.md` §3.5.
    #[allow(clippy::too_many_arguments)]
    pub fn write_entry_file(
        &self,
        dirs: &[DirNode],
        dir_id: u32,
        file_name: &str,
        expected_size: u64,
        meta: FileMeta,
        overwrite: bool,
        restore_times: bool,
        open_gate: Option<&DirOpenGate>,
        entry_display: &str,
        write_fn: impl FnOnce(&mut FileGuard) -> Result<()>,
    ) -> Result<()> {
        let dir_ref = self.open_dir_ref(dirs, dir_id)?;
        self.write_entry_file_in_dir(
            dir_ref.raw(),
            file_name,
            expected_size,
            meta,
            overwrite,
            restore_times,
            open_gate,
            entry_display,
            write_fn,
        )
    }

    /// Same as `write_entry_file`, using an already-anchored parent directory handle held
    /// across a directory batch (eliminates per-file `dir_cache` mutex lookups).
    #[allow(clippy::too_many_arguments)]
    pub fn write_entry_file_in_dir(
        &self,
        dir_h: RawDirHandle,
        file_name: &str,
        expected_size: u64,
        meta: FileMeta,
        overwrite: bool,
        restore_times: bool,
        open_gate: Option<&DirOpenGate>,
        entry_display: &str,
        write_fn: impl FnOnce(&mut FileGuard) -> Result<()>,
    ) -> Result<()> {
        let dbg = fs_debug_enabled();
        let t_create = dbg.then(Instant::now);
        let create_res = {
            let _permit = open_gate.map(|g| g.acquire());
            if expected_size >= POSITIONED_MIN_BYTES {
                nt_create_exclusive_shareable(dir_h, file_name)
            } else {
                nt_create_exclusive(dir_h, file_name)
            }
        };
        if let Some(t) = t_create {
            self.dbg_create_ns
                .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        match create_res {
            Ok(h) => {
                let mut guard = FileGuard::new(dir_h, file_name.to_owned(), h);
                if expected_size >= PREALLOC_MIN_BYTES {
                    let _ = set_allocation_only(guard.handle(), expected_size);
                }
                let t_write = dbg.then(Instant::now);
                write_fn(&mut guard)?;
                if let Some(t) = t_write {
                    self.dbg_write_ns
                        .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                if restore_times && let Some(mtime) = meta.mtime {
                    let t_mtime = dbg.then(Instant::now);
                    set_handle_mtime(guard.handle(), mtime, entry_display)?;
                    if let Some(t) = t_mtime {
                        self.dbg_mtime_ns
                            .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    }
                }
                let t_close = dbg.then(Instant::now);
                guard.close_checked(entry_display)?;
                if let Some(t) = t_close {
                    self.dbg_close_ns
                        .fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    self.dbg_files.fetch_add(1, Ordering::Relaxed);
                }
                guard.commit();
                Ok(())
            }
            Err(status) if overwrite && (status == STATUS_OBJ_COLLISION || status == STATUS_OBJ_EXISTS) => {
                self.overwrite_via_sibling_temp(
                    dir_h,
                    file_name,
                    expected_size,
                    meta,
                    restore_times,
                    open_gate,
                    entry_display,
                    write_fn,
                )
            }
            Err(status) if status == STATUS_OBJ_COLLISION || status == STATUS_OBJ_EXISTS => {
                Err(UnzippyError::runtime_entry(
                    entry_display,
                    "destination file already exists (use -f to overwrite)",
                ))
            }
            Err(status) => Err(UnzippyError::runtime_entry(
                entry_display,
                format!("NtCreateFile failed (status {status:#010x})"),
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn overwrite_via_sibling_temp(
        &self,
        dir_h: HANDLE,
        file_name: &str,
        expected_size: u64,
        meta: FileMeta,
        restore_times: bool,
        open_gate: Option<&DirOpenGate>,
        entry_display: &str,
        write_fn: impl FnOnce(&mut FileGuard) -> Result<()>,
    ) -> Result<()> {
        let pid = std::process::id();
        let (tmp_name, tmp_h) = loop {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let name = format!(".unzippy.{pid}.{seq}.tmp");
            let res = {
                let _permit = open_gate.map(|g| g.acquire());
                if expected_size >= POSITIONED_MIN_BYTES {
                    nt_create_exclusive_shareable(dir_h, &name)
                } else {
                    nt_create_exclusive(dir_h, &name)
                }
            };
            match res {
                Ok(h) => break (name, h),
                Err(s) if s == STATUS_OBJ_COLLISION || s == STATUS_OBJ_EXISTS => continue,
                Err(s) => {
                    return Err(UnzippyError::runtime_entry(
                        entry_display,
                        format!("failed creating temp sibling (status {s:#010x})"),
                    ));
                }
            }
        };

        let mut guard = FileGuard::new(dir_h, tmp_name.clone(), tmp_h);
        if expected_size >= PREALLOC_MIN_BYTES {
            let _ = set_allocation_only(guard.handle(), expected_size);
        }
        write_fn(&mut guard)?;
        if restore_times && let Some(mtime) = meta.mtime {
            set_handle_mtime(guard.handle(), mtime, entry_display)?;
        }
        // O33 / O40: Close & error-check the write handle BEFORE atomic replacement!
        guard.close_checked(entry_display)?;

        // Inspect existing target relative to anchored parent handle WITHOUT following links.
        let (target_is_readonly, target_links) =
            inspect_existing_target(dir_h, file_name, self.archive_id, entry_display)?;

        // Reopen temp sibling with DELETE-only access for FileRenameInfoEx.
        let del_h = nt_open_for_delete(dir_h, &tmp_name).map_err(|s| {
            UnzippyError::runtime_entry(
                entry_display,
                format!("failed reopening temp sibling for replace (status {s:#010x})"),
            )
        })?;
        guard.replace_handle(del_h);

        // Atomic replace (irreversible commit point).
        rename_replace(
            dir_h,
            guard.handle(),
            file_name,
            target_is_readonly,
            target_links,
            entry_display,
        )?;
        guard.commit();

        // Post-replacement close of the DELETE-only handle.
        let h = guard.take_raw();
        let ok = unsafe { CloseHandle(h) };
        if ok == 0 {
            let err = io::Error::last_os_error();
            return Err(UnzippyError::runtime_entry(
                entry_display,
                format!("replacement already committed, but closing DELETE handle failed: {err}"),
            ));
        }
        Ok(())
    }
}

/// Universal RAII guard for fresh files and `-f` temp siblings.
pub struct FileGuard {
    parent_h: HANDLE,
    file_name: String,
    handle: HANDLE,
    committed: bool,
}

unsafe impl Send for FileGuard {}

impl FileGuard {
    pub fn new(parent_h: HANDLE, file_name: String, handle: HANDLE) -> Self {
        Self {
            parent_h,
            file_name,
            handle,
            committed: false,
        }
    }

    pub fn handle(&self) -> HANDLE {
        self.handle
    }

    pub fn write_all(&mut self, mut data: &[u8], entry_display: &str) -> Result<()> {
        while !data.is_empty() {
            let chunk = data.len().min(u32::MAX as usize) as u32;
            let mut written: u32 = 0;
            let ok = unsafe {
                WriteFile(
                    self.handle,
                    data.as_ptr(),
                    chunk,
                    &mut written,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(UnzippyError::runtime_entry(
                    entry_display,
                    format!("write failed: {}", io::Error::last_os_error()),
                ));
            }
            if written == 0 {
                return Err(UnzippyError::runtime_entry(
                    entry_display,
                    "write returned 0 bytes",
                ));
            }
            data = &data[written as usize..];
        }
        Ok(())
    }

    pub fn close_checked(&mut self, entry_display: &str) -> Result<()> {
        if self.handle.is_null() || self.handle == INVALID_HANDLE_VALUE {
            return Ok(());
        }
        let h = std::mem::replace(&mut self.handle, INVALID_HANDLE_VALUE);
        let ok = unsafe { CloseHandle(h) };
        if ok == 0 {
            return Err(UnzippyError::runtime_entry(
                entry_display,
                format!("close failed: {}", io::Error::last_os_error()),
            ));
        }
        Ok(())
    }

    pub fn replace_handle(&mut self, new_h: HANDLE) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.handle) };
        }
        self.handle = new_h;
    }

    pub fn take_raw(&mut self) -> HANDLE {
        std::mem::replace(&mut self.handle, INVALID_HANDLE_VALUE)
    }

    pub fn commit(&mut self) {
        self.committed = true;
    }

    /// Open `handle_count` independent `FILE_FLAG_OVERLAPPED`-equivalent async write handles
    /// to the same file on NTFS, verify volume/file identity on every handle against TOCTOU,
    /// and arm `FileDispositionInfo(1)` so NTFS deletes the file even on hard kill.
    ///
    /// Returns `None` on non-NTFS volumes (FAT/exFAT/SMB/network shares) or any open/check failure.
    pub fn try_begin_positioned(
        &mut self,
        handle_count: usize,
    ) -> Option<PositionedWriteSession<'_>> {
        if handle_count < 2 || self.handle.is_null() || self.handle == INVALID_HANDLE_VALUE {
            return None;
        }
        if !is_positioned_safe_volume(self.handle) {
            return None;
        }
        let expected = query_file_info(self.handle).ok()?;

        // Open all extra async handles BEFORE setting FileDispositionInfo(1),
        // otherwise NTFS rejects opens with STATUS_DELETE_PENDING.
        let mut handles = Vec::with_capacity(handle_count);
        for _ in 0..handle_count {
            let h = nt_open_extra_overlapped(self.parent_h, &self.file_name).ok()?;
            let info = match query_file_info(h) {
                Ok(i) => i,
                Err(_) => {
                    unsafe { CloseHandle(h) };
                    return None;
                }
            };
            if info.dwVolumeSerialNumber != expected.dwVolumeSerialNumber
                || info.nFileIndexHigh != expected.nFileIndexHigh
                || info.nFileIndexLow != expected.nFileIndexLow
            {
                unsafe { CloseHandle(h) };
                return None;
            }
            let ev = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if ev.is_null() {
                unsafe { CloseHandle(h) };
                return None;
            }
            handles.push(AsyncPositionedHandle { handle: h, event: ev });
        }

        if set_file_disposition(self.handle, true).is_err() {
            return None;
        }

        Some(PositionedWriteSession {
            guard: self,
            handles,
            disarmed: false,
        })
    }
}

/// Exclusive async write handle (no `FILE_SYNCHRONOUS_IO_NONALERT`) owned by one writer thread.
pub struct AsyncPositionedHandle {
    handle: HANDLE,
    event: HANDLE,
}

unsafe impl Send for AsyncPositionedHandle {}

impl AsyncPositionedHandle {
    pub fn write_all_at(&mut self, mut offset: u64, mut data: &[u8], entry_display: &str) -> Result<()> {
        while !data.is_empty() {
            let chunk = data.len().min(u32::MAX as usize) as u32;
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.Anonymous.Anonymous.Offset = offset as u32;
            ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
            ov.hEvent = self.event;

            if unsafe { ResetEvent(self.event) } == 0 {
                return Err(UnzippyError::runtime_entry(
                    entry_display,
                    format!("ResetEvent failed: {}", io::Error::last_os_error()),
                ));
            }

            let mut written: u32 = 0;
            let ok = unsafe { WriteFile(self.handle, data.as_ptr(), chunk, &mut written, &mut ov) };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                if err == ERROR_IO_PENDING {
                    if unsafe { GetOverlappedResult(self.handle, &ov, &mut written, 1) } == 0 {
                        let wait_err = unsafe { GetLastError() };
                        unsafe {
                            CancelIoEx(self.handle, &ov);
                            let mut drained: u32 = 0;
                            let _ = GetOverlappedResult(self.handle, &ov, &mut drained, 1);
                        }
                        return Err(UnzippyError::runtime_entry(
                            entry_display,
                            format!(
                                "positioned write failed: {}",
                                io::Error::from_raw_os_error(wait_err as i32)
                            ),
                        ));
                    }
                } else {
                    return Err(UnzippyError::runtime_entry(
                        entry_display,
                        format!(
                            "positioned write failed: {}",
                            io::Error::from_raw_os_error(err as i32)
                        ),
                    ));
                }
            }
            if written == 0 {
                return Err(UnzippyError::runtime_entry(
                    entry_display,
                    "positioned write returned 0 bytes",
                ));
            }
            offset = offset.checked_add(written as u64).ok_or_else(|| {
                UnzippyError::runtime_entry(entry_display, "positioned write offset overflow")
            })?;
            data = &data[written as usize..];
        }
        Ok(())
    }

    pub fn close_checked(&mut self, entry_display: &str) -> Result<()> {
        if !self.event.is_null() {
            let ev = std::mem::replace(&mut self.event, std::ptr::null_mut());
            unsafe { CloseHandle(ev) };
        }
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            let h = std::mem::replace(&mut self.handle, INVALID_HANDLE_VALUE);
            if unsafe { CloseHandle(h) } == 0 {
                return Err(UnzippyError::runtime_entry(
                    entry_display,
                    format!("closing async write handle failed: {}", io::Error::last_os_error()),
                ));
            }
        }
        Ok(())
    }
}

impl Drop for AsyncPositionedHandle {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                CancelIoEx(self.handle, std::ptr::null());
                CloseHandle(self.handle);
            }
            self.handle = INVALID_HANDLE_VALUE;
        }
        if !self.event.is_null() {
            unsafe { CloseHandle(self.event) };
            self.event = std::ptr::null_mut();
        }
    }
}

/// Active multi-handle positioned write session protected by `FileDispositionInfo(1)`.
pub struct PositionedWriteSession<'a> {
    guard: &'a mut FileGuard,
    handles: Vec<AsyncPositionedHandle>,
    disarmed: bool,
}

impl PositionedWriteSession<'_> {
    pub fn handles_mut(&mut self) -> &mut [AsyncPositionedHandle] {
        &mut self.handles
    }

    /// Close all extra async handles first (required before `guard.close_checked()` / rename),
    /// then clear `FileDispositionInfo(0)` once all integrity checks have passed.
    pub fn finish_and_commit(mut self, entry_display: &str) -> Result<()> {
        for h in &mut self.handles {
            h.close_checked(entry_display)?;
        }
        self.handles.clear();
        set_file_disposition(self.guard.handle(), false).map_err(|e| {
            UnzippyError::runtime_entry(
                entry_display,
                format!("clearing FileDispositionInfo failed: {e}"),
            )
        })?;
        self.disarmed = true;
        Ok(())
    }

    /// Close extra async handles and restore synchronous writes on `guard` (used only when
    /// zero bytes were written during `FallbackToSerial`).
    pub fn cancel_and_restore_sync(mut self, entry_display: &str) -> Result<()> {
        for h in &mut self.handles {
            h.close_checked(entry_display)?;
        }
        self.handles.clear();
        set_file_disposition(self.guard.handle(), false).map_err(|e| {
            UnzippyError::runtime_entry(
                entry_display,
                format!("clearing FileDispositionInfo on fallback failed: {e}"),
            )
        })?;
        self.disarmed = true;
        Ok(())
    }
}

impl Drop for PositionedWriteSession<'_> {
    fn drop(&mut self) {
        self.handles.clear();
        // When `!self.disarmed`, intentionally leave `FileDispositionInfo(1)` armed on
        // `self.guard.handle()` so NTFS auto-deletes the file when the last handle closes.
    }
}

impl Drop for FileGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.handle) };
            self.handle = INVALID_HANDLE_VALUE;
        }
        if !self.committed {
            let _ = nt_unlink_relative(self.parent_h, &self.file_name);
        }
    }
}

fn to_wide_null(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn make_unicode_string(utf16: &[u16]) -> UNICODE_STRING {
    let bytes = (utf16.len() * 2) as u16;
    UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: utf16.as_ptr() as *mut u16,
    }
}

fn nt_open_or_create_dir(parent_h: HANDLE, comp: &str) -> Result<DirHandle> {
    let name_u16: Vec<u16> = comp.encode_utf16().collect();
    let mut us = make_unicode_string(&name_u16);
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = parent_h;
    oa.ObjectName = &mut us;
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let mut handle: HANDLE = std::ptr::null_mut();

    let status = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &oa,
            &mut iosb,
            std::ptr::null(),
            FILE_ATTRIBUTE_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            windows_sys::Wdk::Storage::FileSystem::FILE_OPEN_IF,
            FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status != STATUS_SUCCESS {
        return Err(UnzippyError::runtime_entry(
            comp,
            format!("cannot create directory (NTSTATUS {status:#010x})"),
        ));
    }
    let dir = DirHandle(handle);
    let info = query_file_info(dir.0).map_err(|e| {
        UnzippyError::runtime_entry(comp, format!("cannot inspect directory: {e}"))
    })?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(UnzippyError::runtime_entry(
            comp,
            "destination directory component is a symlink or junction",
        ));
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        return Err(UnzippyError::runtime_entry(
            comp,
            "destination directory component exists and is not a directory",
        ));
    }
    Ok(dir)
}

fn nt_open_existing_dir_nofollow(parent_h: HANDLE, comp: &str) -> Result<DirHandle> {
    let name_u16: Vec<u16> = comp.encode_utf16().collect();
    let us = make_unicode_string(&name_u16);
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = parent_h;
    oa.ObjectName = &us as *const _ as *mut _;
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let mut handle: HANDLE = std::ptr::null_mut();

    let status = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &oa,
            &mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status != STATUS_SUCCESS {
        return Err(UnzippyError::runtime_entry(
            comp,
            format!("cannot open directory handle (NTSTATUS {status:#010x})"),
        ));
    }
    let dir = DirHandle(handle);
    let info = query_file_info(dir.0).map_err(|e| {
        UnzippyError::runtime_entry(comp, format!("cannot inspect directory: {e}"))
    })?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(UnzippyError::runtime_entry(
            comp,
            "destination directory component became a symlink or junction",
        ));
    }
    Ok(dir)
}

fn nt_create_exclusive_with_share_and_access(
    parent_h: HANDLE,
    file_name: &str,
    desired_access: u32,
    share_access: u32,
) -> std::result::Result<HANDLE, NTSTATUS> {
    let name_u16: Vec<u16> = file_name.encode_utf16().collect();
    let us = make_unicode_string(&name_u16);
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = parent_h;
    oa.ObjectName = &us as *const _ as *mut _;
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let mut handle: HANDLE = std::ptr::null_mut();

    let status = unsafe {
        NtCreateFile(
            &mut handle,
            desired_access,
            &oa,
            &mut iosb,
            std::ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            share_access,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
            std::ptr::null(),
            0,
        )
    };
    if status == STATUS_SUCCESS {
        Ok(handle)
    } else {
        Err(status)
    }
}

fn nt_create_exclusive(parent_h: HANDLE, file_name: &str) -> std::result::Result<HANDLE, NTSTATUS> {
    nt_create_exclusive_with_share_and_access(
        parent_h,
        file_name,
        GENERIC_WRITE | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES | DELETE | SYNCHRONIZE,
        FILE_SHARE_READ,
    )
}

fn nt_create_exclusive_shareable(
    parent_h: HANDLE,
    file_name: &str,
) -> std::result::Result<HANDLE, NTSTATUS> {
    nt_create_exclusive_with_share_and_access(
        parent_h,
        file_name,
        GENERIC_WRITE
            | FILE_WRITE_DATA
            | FILE_WRITE_ATTRIBUTES
            | FILE_READ_ATTRIBUTES
            | DELETE
            | SYNCHRONIZE,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
    )
}

fn nt_open_extra_overlapped(
    parent_h: HANDLE,
    file_name: &str,
) -> std::result::Result<HANDLE, NTSTATUS> {
    let name_u16: Vec<u16> = file_name.encode_utf16().collect();
    let us = make_unicode_string(&name_u16);
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = parent_h;
    oa.ObjectName = &us as *const _ as *mut _;
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let mut handle: HANDLE = std::ptr::null_mut();

    // Explicitly omit FILE_SYNCHRONOUS_IO_NONALERT for true async OVERLAPPED I/O.
    // Match CreateFileW's exact `FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES` mask (0x00120196).
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES,
            &oa,
            &mut iosb,
            std::ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
            std::ptr::null(),
            0,
        )
    };
    if status == STATUS_SUCCESS {
        Ok(handle)
    } else {
        Err(status)
    }
}

fn volume_fs_name(h: HANDLE) -> Option<String> {
    let mut fs_name = [0u16; 32];
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            h,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    let len = fs_name.iter().position(|&c| c == 0).unwrap_or(fs_name.len());
    Some(String::from_utf16_lossy(&fs_name[..len]))
}

fn is_refs_volume(h: HANDLE) -> bool {
    volume_fs_name(h).is_some_and(|fs| fs.eq_ignore_ascii_case("ReFS"))
}

fn is_positioned_safe_volume(h: HANDLE) -> bool {
    volume_fs_name(h)
        .is_some_and(|fs| fs.eq_ignore_ascii_case("NTFS") || fs.eq_ignore_ascii_case("ReFS"))
}

fn set_file_disposition(h: HANDLE, delete_file: bool) -> io::Result<()> {
    let disp = FILE_DISPOSITION_INFO {
        DeleteFile: u8::from(delete_file),
    };
    let ok = unsafe {
        SetFileInformationByHandle(
            h,
            FileDispositionInfo,
            &disp as *const _ as *const c_void,
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn nt_open_for_delete(parent_h: HANDLE, file_name: &str) -> std::result::Result<HANDLE, NTSTATUS> {
    let name_u16: Vec<u16> = file_name.encode_utf16().collect();
    let us = make_unicode_string(&name_u16);
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = parent_h;
    oa.ObjectName = &us as *const _ as *mut _;
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let mut handle: HANDLE = std::ptr::null_mut();

    let status = unsafe {
        NtCreateFile(
            &mut handle,
            DELETE | SYNCHRONIZE,
            &oa,
            &mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status == STATUS_SUCCESS {
        Ok(handle)
    } else {
        Err(status)
    }
}

fn nt_unlink_relative(parent_h: HANDLE, file_name: &str) -> io::Result<()> {
    let h = nt_open_for_delete(parent_h, file_name)
        .map_err(|s| io::Error::other(format!("NTSTATUS {s:#010x}")))?;
    let disp = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    let ok = unsafe {
        SetFileInformationByHandle(
            h,
            FileDispositionInfo,
            &disp as *const _ as *const c_void,
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    let err = if ok == 0 {
        Some(io::Error::last_os_error())
    } else {
        None
    };
    unsafe { CloseHandle(h) };
    if let Some(e) = err { Err(e) } else { Ok(()) }
}

fn inspect_existing_target(
    parent_h: HANDLE,
    file_name: &str,
    archive_id: FileId,
    entry_display: &str,
) -> Result<(bool, u32)> {
    let name_u16: Vec<u16> = file_name.encode_utf16().collect();
    let us = make_unicode_string(&name_u16);
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = parent_h;
    oa.ObjectName = &us as *const _ as *mut _;
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let mut handle: HANDLE = std::ptr::null_mut();

    let status = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &oa,
            &mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_BACKUP_INTENT,
            std::ptr::null(),
            0,
        )
    };
    if status != STATUS_SUCCESS {
        return Err(UnzippyError::runtime_entry(
            entry_display,
            format!("cannot inspect existing target (NTSTATUS {status:#010x})"),
        ));
    }
    let info_res = query_file_info(handle);
    unsafe { CloseHandle(handle) };
    let info = info_res.map_err(|e| {
        UnzippyError::runtime_entry(entry_display, format!("cannot stat existing target: {e}"))
    })?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(UnzippyError::runtime_entry(
            entry_display,
            "refusing to overwrite symlink or junction",
        ));
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return Err(UnzippyError::runtime_entry(
            entry_display,
            "refusing to overwrite directory with file",
        ));
    }
    let target_id = FileId {
        volume_serial: info.dwVolumeSerialNumber,
        file_index: ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64),
    };
    if target_id == archive_id {
        return Err(UnzippyError::runtime_entry(
            entry_display,
            "refusing to overwrite the input archive itself",
        ));
    }
    Ok((
        (info.dwFileAttributes & FILE_ATTRIBUTE_READONLY) != 0,
        info.nNumberOfLinks,
    ))
}

fn clear_readonly_if_single_link(parent_h: HANDLE, target_name: &str) {
    let name_u16: Vec<u16> = target_name.encode_utf16().collect();
    let us = make_unicode_string(&name_u16);
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = parent_h;
    oa.ObjectName = &us as *const _ as *mut _;
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    let mut handle: HANDLE = std::ptr::null_mut();

    let status = unsafe {
        NtCreateFile(
            &mut handle,
            FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | SYNCHRONIZE,
            &oa,
            &mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_FOR_BACKUP_INTENT,
            std::ptr::null(),
            0,
        )
    };
    if status != STATUS_SUCCESS {
        return;
    }
    if let Ok(info) = query_file_info(handle)
        && info.nNumberOfLinks <= 1
        && (info.dwFileAttributes & FILE_ATTRIBUTE_READONLY) != 0
    {
        let new_attrs = (info.dwFileAttributes & !FILE_ATTRIBUTE_READONLY).max(FILE_ATTRIBUTE_NORMAL);
        let basic = FILE_BASIC_INFO {
            CreationTime: 0,
            LastAccessTime: 0,
            LastWriteTime: 0,
            ChangeTime: 0,
            FileAttributes: new_attrs,
        };
        unsafe {
            SetFileInformationByHandle(
                handle,
                FileBasicInfo,
                &basic as *const _ as *const c_void,
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            );
        }
    }
    unsafe { CloseHandle(handle) };
}

fn rename_replace(
    parent_h: HANDLE,
    tmp_del_h: HANDLE,
    target_name: &str,
    target_is_readonly: bool,
    target_links: u32,
    entry_display: &str,
) -> Result<()> {
    // Use NtSetInformationFile with FileRenameInformationEx (class 65) which officially
    // accepts a relative RootDirectory handle and avoids Win32 SetFileInformationByHandle's
    // RootDirectory restrictions (os error 87).
    const FILE_RENAME_INFORMATION: u32 = 10;
    const FILE_RENAME_INFORMATION_EX: u32 = 65;

    let name_u16: Vec<u16> = target_name.encode_utf16().collect();
    let name_bytes = name_u16.len() * 2;
    let header_len = std::mem::offset_of!(FileRenameInfoExLayout, file_name);
    let total_size = header_len + name_bytes;
    let mut buf = vec![0u64; total_size.div_ceil(8)];
    unsafe {
        let info = buf.as_mut_ptr() as *mut FileRenameInfoExLayout;
        (*info).flags = FILE_RENAME_REPLACE_IF_EXISTS
            | FILE_RENAME_POSIX_SEMANTICS
            | FILE_RENAME_IGNORE_READONLY_ATTRIBUTE;
        (*info).root_directory = parent_h;
        (*info).file_name_length = name_bytes as u32;
        std::ptr::copy_nonoverlapping(name_u16.as_ptr(), (*info).file_name.as_mut_ptr(), name_u16.len());

        let mut iosb: IO_STATUS_BLOCK = std::mem::zeroed();
        let status = windows_sys::Wdk::Storage::FileSystem::NtSetInformationFile(
            tmp_del_h,
            &mut iosb,
            buf.as_ptr() as *const c_void,
            total_size as u32,
            FILE_RENAME_INFORMATION_EX as i32,
        );
        if status == STATUS_SUCCESS {
            return Ok(());
        }

        // Fallback for non-NTFS volumes (FAT32/exFAT) that reject POSIX_SEMANTICS/IGNORE_READONLY.
        // Only clear READONLY when target has no external hard-link peers.
        if target_is_readonly && target_links <= 1 {
            clear_readonly_if_single_link(parent_h, target_name);
        }
        let basic_hdr = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
        let basic_size = basic_hdr + name_bytes;
        let mut basic_buf = vec![0u64; basic_size.div_ceil(8)];
        let binfo = basic_buf.as_mut_ptr() as *mut FILE_RENAME_INFO;
        (*binfo).Anonymous.ReplaceIfExists = 1;
        (*binfo).RootDirectory = parent_h;
        (*binfo).FileNameLength = name_bytes as u32;
        std::ptr::copy_nonoverlapping(name_u16.as_ptr(), (*binfo).FileName.as_mut_ptr(), name_u16.len());
        let mut iosb2: IO_STATUS_BLOCK = std::mem::zeroed();
        let status2 = windows_sys::Wdk::Storage::FileSystem::NtSetInformationFile(
            tmp_del_h,
            &mut iosb2,
            basic_buf.as_ptr() as *const c_void,
            basic_size as u32,
            FILE_RENAME_INFORMATION as i32,
        );
        if status2 == STATUS_SUCCESS {
            return Ok(());
        }
        Err(UnzippyError::runtime_entry(
            entry_display,
            format!("atomic replace failed (FileRenameInformationEx: {status:#010x}; fallback: {status2:#010x})"),
        ))
    }
}

fn query_file_info(h: HANDLE) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(h, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

fn set_allocation_only(h: HANDLE, size: u64) -> io::Result<()> {
    // Reserves extents WITHOUT extending visible EOF (O27).
    let info = FILE_ALLOCATION_INFO {
        AllocationSize: size as i64,
    };
    let ok = unsafe {
        SetFileInformationByHandle(
            h,
            FileAllocationInfo,
            &info as *const _ as *const c_void,
            std::mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_handle_mtime(h: HANDLE, mtime: SystemTime, entry_display: &str) -> Result<()> {
    const EPOCH_DIFF_TICKS: i64 = 116_444_736_000_000_000;
    let Ok(dur) = mtime.duration_since(UNIX_EPOCH) else {
        return Ok(());
    };
    let ticks = EPOCH_DIFF_TICKS
        .saturating_add((dur.as_secs() as i64).saturating_mul(10_000_000))
        .saturating_add((dur.subsec_nanos() / 100) as i64);
    let info = FILE_BASIC_INFO {
        CreationTime: 0,
        LastAccessTime: 0,
        LastWriteTime: ticks,
        ChangeTime: 0,
        FileAttributes: 0,
    };
    let ok = unsafe {
        SetFileInformationByHandle(
            h,
            FileBasicInfo,
            &info as *const _ as *const c_void,
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(UnzippyError::runtime_entry(
            entry_display,
            format!("setting timestamp failed: {}", io::Error::last_os_error()),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "unzippy_win_pos_{tag}_{}_{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn positioned_write_out_of_order_commit_and_abort() {
        let dir = temp_test_dir("ooo");
        let fs = DestFs::open_root(
            &dir,
            FileId {
                volume_serial: 0,
                file_index: u64::MAX,
            },
            16,
        )
        .unwrap();
        let meta = FileMeta {
            mtime: None,
            creator_os: 0,
            external_attrs: 0,
        };

        // 1) Out-of-order 4-handle commit produces exact bytes.
        let chunk_sz = 64 * 1024;
        let parts: Vec<Vec<u8>> = (0..4u8)
            .map(|i| vec![0xA0 + i; chunk_sz])
            .collect();
        let mut expected = Vec::with_capacity(chunk_sz * 4);
        for p in &parts {
            expected.extend_from_slice(p);
        }
        let h_ok = nt_create_exclusive_shareable(fs.root_handle(), "committed.bin").unwrap();
        let mut guard_ok = FileGuard::new(fs.root_handle(), "committed.bin".to_owned(), h_ok);
        let mut sess = guard_ok
            .try_begin_positioned(4)
            .expect("NTFS temp dir should support positioned writes");
        for (idx, part) in [(3, &parts[3]), (1, &parts[1]), (0, &parts[0]), (2, &parts[2])] {
            sess.handles_mut()[idx]
                .write_all_at((idx * chunk_sz) as u64, part, "committed.bin")
                .unwrap();
        }
        sess.finish_and_commit("committed.bin").unwrap();
        guard_ok.close_checked("committed.bin").unwrap();
        guard_ok.commit();
        let got = std::fs::read(dir.join("committed.bin")).unwrap();
        assert_eq!(got, expected);

        // 2) Dropping PositionedWriteSession without commit leaves FileDispositionInfo(1) armed.
        let h_abort = nt_create_exclusive_shareable(fs.root_handle(), "aborted.bin").unwrap();
        let mut guard_abort = FileGuard::new(fs.root_handle(), "aborted.bin".to_owned(), h_abort);
        let mut sess_abort = guard_abort
            .try_begin_positioned(2)
            .expect("NTFS temp dir should support positioned writes");
        sess_abort.handles_mut()[1]
            .write_all_at(64 * 1024, &parts[0], "aborted.bin")
            .unwrap();
        drop(sess_abort);
        // Mark guard committed so FileGuard::drop does NOT call nt_unlink_relative —
        // proving FileDispositionInfo(1) itself deletes the file on handle close!
        guard_abort.commit();
        drop(guard_abort);
        assert!(!dir.join("aborted.bin").exists());

        let _ = meta;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn positioned_write_cancel_and_restore_sync() {
        let dir = temp_test_dir("restore");
        let fs = DestFs::open_root(
            &dir,
            FileId {
                volume_serial: 0,
                file_index: u64::MAX,
            },
            16,
        )
        .unwrap();
        let h = nt_create_exclusive_shareable(fs.root_handle(), "fallback.bin").unwrap();
        let mut guard = FileGuard::new(fs.root_handle(), "fallback.bin".to_owned(), h);
        let sess = guard
            .try_begin_positioned(2)
            .expect("NTFS temp dir should support positioned writes");
        sess.cancel_and_restore_sync("fallback.bin").unwrap();
        let payload = b"sync fallback payload intact after disarming disposition";
        guard.write_all(payload, "fallback.bin").unwrap();
        guard.close_checked("fallback.bin").unwrap();
        guard.commit();
        assert_eq!(std::fs::read(dir.join("fallback.bin")).unwrap(), payload);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn positioned_write_overwrite_rollback() {
        let dir = temp_test_dir("rollback");
        let dest = dir.join("target.bin");
        let sentinel = b"ORIGINAL_SENTINEL_DATA_DO_NOT_CORRUPT".repeat(128);
        std::fs::write(&dest, &sentinel).unwrap();

        let fs = DestFs::open_root(
            &dir,
            FileId {
                volume_serial: 0,
                file_index: u64::MAX,
            },
            16,
        )
        .unwrap();
        let meta = FileMeta {
            mtime: None,
            creator_os: 0,
            external_attrs: 0,
        };
        let res = fs.write_entry_file(
            &[],
            0,
            "target.bin",
            POSITIONED_MIN_BYTES,
            meta,
            true,
            false,
            None,
            "target.bin",
            |guard| {
                let mut sess = guard
                    .try_begin_positioned(2)
                    .expect("NTFS temp dir should support positioned writes");
                sess.handles_mut()[0].write_all_at(4096, b"partial", "target.bin")?;
                Err(UnzippyError::runtime_entry("target.bin", "simulated failure"))
            },
        );
        assert!(res.is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), sentinel);
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["target.bin".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
