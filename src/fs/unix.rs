use std::collections::HashMap;
use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use crate::error::{Result, UnzippyError};
use crate::fs::{DirOpenGate, FileMeta, PREALLOC_MIN_BYTES};
use crate::io::FileId;
use crate::plan::DirNode;
use crate::zip::{CREATOR_MACOS, CREATOR_UNIX};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub type RawDirHandle = libc::c_int;

pub struct AnchoredDir {
    _owned: Option<Arc<DirHandle>>,
    raw: libc::c_int,
}

impl AnchoredDir {
    #[inline]
    pub fn raw(&self) -> RawDirHandle {
        self.raw
    }
}

pub struct DirHandle(libc::c_int);

impl DirHandle {
    pub fn fd(&self) -> libc::c_int {
        self.0
    }
}

impl Drop for DirHandle {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe { libc::close(self.0) };
        }
    }
}

pub fn raise_and_query_nofile_workers() -> Result<usize> {
    let mut rl: libc::rlimit = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } != 0 {
        return Err(UnzippyError::runtime(format!(
            "getrlimit(RLIMIT_NOFILE) failed: {}",
            io::Error::last_os_error()
        )));
    }
    let target = rl.rlim_max.min(4096);
    if rl.rlim_cur < target {
        rl.rlim_cur = target;
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &rl) } == 0 {
            // updated
        } else {
            let _ = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) };
        }
    }
    let soft = rl.rlim_cur as usize;
    if soft < 19 {
        return Err(UnzippyError::usage(format!(
            "RLIMIT_NOFILE soft limit ({soft}) is too low; need at least 19"
        )));
    }
    Ok(soft.saturating_sub(3 + 1 + 12) / 3)
}

pub fn clamped_dir_cache_cap(workers: usize, tuned_cap: usize) -> usize {
    let mut rl: libc::rlimit = unsafe { std::mem::zeroed() };
    let soft = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) } == 0 {
        rl.rlim_cur as usize
    } else {
        return workers.max(1).min(tuned_cap);
    };
    let budget = soft.saturating_sub(3 + 1 + 2 * workers + 12);
    tuned_cap.max(workers).min(budget).max(1)
}

pub struct DestFs {
    root: DirHandle,
    archive_id: FileId,
    cache_cap: usize,
    /// Process umask captured once per extraction before spawning workers.
    /// Note: POSIX `umask()` is process-global, so concurrent library callers
    /// must not mutate the process mask mid-capture.
    umask: u32,
    dir_cache: Mutex<HashMap<u32, Arc<DirHandle>>>,
}

impl DestFs {
    pub fn open_root(dest_root: &Path, archive_id: FileId, max_cache_cap: usize) -> Result<Self> {
        std::fs::create_dir_all(dest_root).map_err(|e| {
            UnzippyError::runtime(format!(
                "cannot create destination '{}': {e}",
                dest_root.display()
            ))
        })?;
        let umask = unsafe {
            let m = libc::umask(0);
            libc::umask(m);
            m as u32
        };
        let cpath = CString::new(dest_root.as_os_str().as_bytes())
            .map_err(|_| UnzippyError::runtime("destination path contains NUL byte"))?;
        let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(UnzippyError::runtime(format!(
                "cannot open destination directory '{}': {}",
                dest_root.display(),
                io::Error::last_os_error()
            )));
        }
        Ok(Self {
            root: DirHandle(fd),
            archive_id,
            cache_cap: max_cache_cap.max(1),
            umask,
            dir_cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn create_all_dirs(&self, dirs: &[DirNode], workers: usize) -> Result<()> {
        if workers <= 1 || dirs.len() < 64 {
            return self.create_all_dirs_serial(dirs);
        }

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
        let pfd = parent_arc.as_ref().map_or(self.root.0, |h| h.0);
        let mut to_cache = Vec::new();
        let need_cache = {
            let cache = self.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.len() < self.cache_cap
        };
        for &id in children {
            let name = &dirs[id as usize].name;
            let cname = CString::new(name.as_bytes())
                .map_err(|_| UnzippyError::runtime_entry(name, "directory name has NUL"))?;
            let rc = unsafe { libc::mkdirat(pfd, cname.as_ptr(), 0o777) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(UnzippyError::runtime_entry(
                        name,
                        format!("mkdirat failed: {err}"),
                    ));
                }
            }
            let dfd = unsafe {
                libc::openat(
                    pfd,
                    cname.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if dfd < 0 {
                return Err(UnzippyError::runtime_entry(
                    name,
                    format!("openat dir failed (symlink?): {}", io::Error::last_os_error()),
                ));
            }
            if need_cache && to_cache.len() < 16 {
                to_cache.push((id, Arc::new(DirHandle(dfd))));
            } else {
                unsafe { libc::close(dfd) };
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
            let parent_fd = if node.parent == 0 {
                self.root.0
            } else {
                cache.get(&node.parent).map(|h| h.0).unwrap_or(-1)
            };
            let owned_parent;
            let pfd = if parent_fd >= 0 {
                parent_fd
            } else {
                owned_parent = self.open_dir_chain(dirs, node.parent)?;
                owned_parent.0
            };
            let cname = CString::new(node.name.as_bytes())
                .map_err(|_| UnzippyError::runtime_entry(&node.name, "directory name has NUL"))?;
            let rc = unsafe { libc::mkdirat(pfd, cname.as_ptr(), 0o777) };
            if rc != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(UnzippyError::runtime_entry(
                        &node.name,
                        format!("mkdirat failed: {err}"),
                    ));
                }
            }
            let dfd = unsafe {
                libc::openat(
                    pfd,
                    cname.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if dfd < 0 {
                return Err(UnzippyError::runtime_entry(
                    &node.name,
                    format!("openat dir failed (symlink?): {}", io::Error::last_os_error()),
                ));
            }
            if cache.len() < self.cache_cap {
                cache.insert(i as u32, Arc::new(DirHandle(dfd)));
            } else {
                unsafe { libc::close(dfd) };
            }
        }
        Ok(())
    }

    fn open_dir_chain(&self, dirs: &[DirNode], dir_id: u32) -> Result<DirHandle> {
        let mut chain = Vec::new();
        let mut cur = dir_id;
        while cur != 0 {
            chain.push(cur);
            cur = dirs[cur as usize].parent;
        }
        chain.reverse();
        let mut parent_fd = self.root.0;
        let mut last: Option<DirHandle> = None;
        for id in chain {
            let cname = CString::new(dirs[id as usize].name.as_bytes())
                .map_err(|_| UnzippyError::runtime("directory name has NUL"))?;
            let fd = unsafe {
                libc::openat(
                    parent_fd,
                    cname.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                return Err(UnzippyError::runtime_entry(
                    &dirs[id as usize].name,
                    format!("openat failed: {}", io::Error::last_os_error()),
                ));
            }
            parent_fd = fd;
            last = Some(DirHandle(fd));
        }
        Ok(last.unwrap())
    }

    pub fn get_dir_handle(&self, dirs: &[DirNode], dir_id: u32) -> Result<Arc<DirHandle>> {
        {
            let cache = self.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(h) = cache.get(&dir_id) {
                return Ok(h.clone());
            }
        }
        let h = Arc::new(self.open_dir_chain(dirs, dir_id)?);
        let mut cache = self.dir_cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= self.cache_cap
            && let Some(&k) = cache.keys().next()
        {
            cache.remove(&k);
        }
        cache.insert(dir_id, h.clone());
        Ok(h)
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

    #[allow(clippy::too_many_arguments)]
    pub fn write_entry_file_in_dir(
        &self,
        dir_fd: RawDirHandle,
        file_name: &str,
        expected_size: u64,
        meta: FileMeta,
        overwrite: bool,
        restore_times: bool,
        open_gate: Option<&DirOpenGate>,
        entry_display: &str,
        write_fn: impl FnOnce(&mut FileGuard) -> Result<()>,
    ) -> Result<()> {
        let cname = CString::new(file_name.as_bytes())
            .map_err(|_| UnzippyError::runtime_entry(entry_display, "filename has NUL"))?;

        let fd = {
            let _permit = open_gate.map(|g| g.acquire());
            unsafe {
                libc::openat(
                    dir_fd,
                    cname.as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    0o666,
                )
            }
        };
        if fd >= 0 {
            let mut guard = FileGuard::new(dir_fd, cname, fd);
            if expected_size >= PREALLOC_MIN_BYTES {
                preallocate_keep_size(guard.fd(), expected_size);
            }
            write_fn(&mut guard)?;
            apply_unix_meta(guard.fd(), meta, self.umask, restore_times, entry_display)?;
            guard.close_checked(entry_display)?;
            guard.commit();
            return Ok(());
        }

        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EEXIST) {
            return Err(UnzippyError::runtime_entry(
                entry_display,
                format!("openat create failed: {err}"),
            ));
        }
        if !overwrite {
            return Err(UnzippyError::runtime_entry(
                entry_display,
                "destination file already exists (use -f to overwrite)",
            ));
        }

        let pid = std::process::id();
        let (tmp_c, tmp_fd) = loop {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tname = CString::new(format!(".unzippy.{pid}.{seq}.tmp")).unwrap();
            let tfd = {
                let _permit = open_gate.map(|g| g.acquire());
                unsafe {
                    libc::openat(
                        dir_fd,
                        tname.as_ptr(),
                        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                        0o666,
                    )
                }
            };
            if tfd >= 0 {
                break (tname, tfd);
            }
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::EEXIST) {
                return Err(UnzippyError::runtime_entry(
                    entry_display,
                    format!("creating temp sibling failed: {e}"),
                ));
            }
        };

        let mut guard = FileGuard::new(dir_fd, tmp_c.clone(), tmp_fd);
        if expected_size >= PREALLOC_MIN_BYTES {
            preallocate_keep_size(guard.fd(), expected_size);
        }
        write_fn(&mut guard)?;
        apply_unix_meta(guard.fd(), meta, self.umask, restore_times, entry_display)?;
        // O33/O40: Close & error-check temp file BEFORE renameat.
        guard.close_checked(entry_display)?;

        // Inspect existing target without following symlinks.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(dir_fd, cname.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0
        {
            return Err(UnzippyError::runtime_entry(
                entry_display,
                format!("fstatat target failed: {}", io::Error::last_os_error()),
            ));
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(UnzippyError::runtime_entry(
                entry_display,
                "refusing to overwrite non-regular file or symlink",
            ));
        }
        let target_id = FileId {
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
        };
        if target_id == self.archive_id {
            return Err(UnzippyError::runtime_entry(
                entry_display,
                "refusing to overwrite the input archive itself",
            ));
        }

        if unsafe { libc::renameat(dir_fd, tmp_c.as_ptr(), dir_fd, cname.as_ptr()) } != 0 {
            return Err(UnzippyError::runtime_entry(
                entry_display,
                format!("renameat failed: {}", io::Error::last_os_error()),
            ));
        }
        guard.commit();
        Ok(())
    }
}

pub struct FileGuard {
    parent_fd: libc::c_int,
    name: CString,
    fd: libc::c_int,
    committed: bool,
}

impl FileGuard {
    fn new(parent_fd: libc::c_int, name: CString, fd: libc::c_int) -> Self {
        Self {
            parent_fd,
            name,
            fd,
            committed: false,
        }
    }

    pub fn fd(&self) -> libc::c_int {
        self.fd
    }

    pub fn write_all(&mut self, mut data: &[u8], entry_display: &str) -> Result<()> {
        while !data.is_empty() {
            let n = unsafe {
                libc::write(
                    self.fd,
                    data.as_ptr() as *const libc::c_void,
                    data.len(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(UnzippyError::runtime_entry(
                    entry_display,
                    format!("write failed: {err}"),
                ));
            }
            if n == 0 {
                return Err(UnzippyError::runtime_entry(
                    entry_display,
                    "write returned 0 bytes",
                ));
            }
            data = &data[n as usize..];
        }
        Ok(())
    }

    pub fn close_checked(&mut self, entry_display: &str) -> Result<()> {
        if self.fd < 0 {
            return Ok(());
        }
        let fd = std::mem::replace(&mut self.fd, -1);
        if unsafe { libc::close(fd) } != 0 {
            return Err(UnzippyError::runtime_entry(
                entry_display,
                format!("close failed: {}", io::Error::last_os_error()),
            ));
        }
        Ok(())
    }

    pub fn commit(&mut self) {
        self.committed = true;
    }

    pub fn try_begin_positioned(&mut self, _handle_count: usize) -> Option<PositionedWriteSession<'_>> {
        None
    }
}

pub struct AsyncPositionedHandle;

impl AsyncPositionedHandle {
    pub fn write_all_at(&mut self, _offset: u64, _data: &[u8], entry_display: &str) -> Result<()> {
        Err(UnzippyError::runtime_entry(
            entry_display,
            "positioned writes are not enabled on this platform",
        ))
    }
}

pub struct PositionedWriteSession<'a>(std::marker::PhantomData<&'a mut FileGuard>);

impl PositionedWriteSession<'_> {
    pub fn handles_mut(&mut self) -> &mut [AsyncPositionedHandle] {
        &mut []
    }

    pub fn finish_and_commit(self, _entry_display: &str) -> Result<()> {
        Ok(())
    }

    pub fn cancel_and_restore_sync(self, _entry_display: &str) -> Result<()> {
        Ok(())
    }
}

impl Drop for FileGuard {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe { libc::close(self.fd) };
            self.fd = -1;
        }
        if !self.committed {
            unsafe { libc::unlinkat(self.parent_fd, self.name.as_ptr(), 0) };
        }
    }
}

fn preallocate_keep_size(fd: libc::c_int, size: u64) {
    #[cfg(target_os = "linux")]
    unsafe {
        let _ = libc::fallocate(fd, libc::FALLOC_FL_KEEP_SIZE, 0, size as libc::off_t);
    }
    #[cfg(target_os = "macos")]
    unsafe {
        let store = libc::fstore_t {
            fst_flags: libc::F_ALLOCATECONTIG,
            fst_posmode: libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: size as libc::off_t,
            fst_bytesalloc: 0,
        };
        if libc::fcntl(fd, libc::F_PREALLOCATE, &store) != 0 {
            let store2 = libc::fstore_t {
                fst_flags: libc::F_ALLOCATEALL,
                fst_posmode: libc::F_PEOFPOSMODE,
                fst_offset: 0,
                fst_length: size as libc::off_t,
                fst_bytesalloc: 0,
            };
            let _ = libc::fcntl(fd, libc::F_PREALLOCATE, &store2);
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = (fd, size);
}

fn apply_unix_meta(
    fd: libc::c_int,
    meta: FileMeta,
    umask: u32,
    restore_times: bool,
    entry_display: &str,
) -> Result<()> {
    if meta.creator_os == CREATOR_UNIX || meta.creator_os == CREATOR_MACOS {
        let raw_mode = (meta.external_attrs >> 16) & 0o777;
        if raw_mode != 0 {
            let safe_mode = (raw_mode & !umask) as libc::mode_t;
            if unsafe { libc::fchmod(fd, safe_mode) } != 0 {
                return Err(UnzippyError::runtime_entry(
                    entry_display,
                    format!("fchmod failed: {}", io::Error::last_os_error()),
                ));
            }
        }
    }
    if restore_times
        && let Some(mtime) = meta.mtime
        && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
    {
        let ts = [
            libc::timespec {
                tv_sec: dur.as_secs() as libc::time_t,
                tv_nsec: dur.subsec_nanos() as _,
            },
            libc::timespec {
                tv_sec: dur.as_secs() as libc::time_t,
                tv_nsec: dur.subsec_nanos() as _,
            },
        ];
        if unsafe { libc::futimens(fd, ts.as_ptr()) } != 0 {
            return Err(UnzippyError::runtime_entry(
                entry_display,
                format!("futimens failed: {}", io::Error::last_os_error()),
            ));
        }
    }
    Ok(())
}
