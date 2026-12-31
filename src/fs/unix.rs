use std::collections::HashMap;
use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use crate::error::{Result, UnzippyError};
#[cfg(target_os = "linux")]
use crate::fs::POSITIONED_MIN_BYTES;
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
            let created_fresh = if rc == 0 {
                true
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(UnzippyError::runtime_entry(
                        name,
                        format!("mkdirat failed: {err}"),
                    ));
                }
                false
            };
            let want_cache = need_cache && to_cache.len() < 16;
            // If `mkdirat` just created this directory fresh and we don't need to cache its fd,
            // it cannot be a pre-existing symlink — skip the redundant `openat` + `close`.
            if created_fresh && !want_cache {
                continue;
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
            if want_cache {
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
            let created_fresh = if rc == 0 {
                true
            } else {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(UnzippyError::runtime_entry(
                        &node.name,
                        format!("mkdirat failed: {err}"),
                    ));
                }
                false
            };
            let want_cache = cache.len() < self.cache_cap;
            if created_fresh && !want_cache {
                continue;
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
            if want_cache {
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

    /// Wave 2A: Linux `ext4` buffered `pwrite` serializes on `i_rwsem` (1.03×–1.07×, below the
    /// 1.30× gate), so automatic positioned Deflate stays off on Unix (`UNZIPPY_POS_DEFLATE=1`
    /// still enables Linux `O_TMPFILE` positioned writes for testing or future filesystems).
    #[inline]
    pub fn supports_auto_positioned_deflate(&self) -> bool {
        false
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
        let open_mode = desired_open_mode(meta);

        #[cfg(target_os = "linux")]
        if expected_size >= POSITIONED_MIN_BYTES {
            if !overwrite {
                let mut st: libc::stat = unsafe { std::mem::zeroed() };
                if unsafe {
                    libc::fstatat(dir_fd, cname.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW)
                } == 0
                {
                    return Err(UnzippyError::runtime_entry(
                        entry_display,
                        "destination file already exists (use -f to overwrite)",
                    ));
                }
            }
            if let Some(tmp_fd) = open_otmpfile_in_dir(dir_fd, open_mode) {
                return self.write_otmpfile_entry(
                    dir_fd,
                    cname,
                    tmp_fd,
                    expected_size,
                    meta,
                    overwrite,
                    restore_times,
                    open_gate,
                    entry_display,
                    write_fn,
                );
            }
        }

        let fd = {
            let _permit = open_gate.map(|g| g.acquire());
            unsafe {
                libc::openat(
                    dir_fd,
                    cname.as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    open_mode as libc::c_uint,
                )
            }
        };
        if fd >= 0 {
            let mut guard = FileGuard::new(dir_fd, cname, fd);
            if expected_size >= PREALLOC_MIN_BYTES {
                preallocate_keep_size(guard.fd(), expected_size);
            }
            #[cfg(target_os = "macos")]
            apply_macos_write_nocache(guard.fd(), expected_size);
            write_fn(&mut guard)?;
            apply_unix_mtime(guard.fd(), meta, restore_times, entry_display)?;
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
                        open_mode as libc::c_uint,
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
        #[cfg(target_os = "macos")]
        apply_macos_write_nocache(guard.fd(), expected_size);
        write_fn(&mut guard)?;
        apply_unix_mtime(guard.fd(), meta, restore_times, entry_display)?;
        // O33/O40: Close & error-check temp file BEFORE renameat.
        guard.close_checked(entry_display)?;

        // Inspect existing target without following symlinks.
        self.verify_overwrite_target(dir_fd, &cname, entry_display)?;

        if unsafe { libc::renameat(dir_fd, tmp_c.as_ptr(), dir_fd, cname.as_ptr()) } != 0 {
            return Err(UnzippyError::runtime_entry(
                entry_display,
                format!("renameat failed: {}", io::Error::last_os_error()),
            ));
        }
        guard.commit();
        Ok(())
    }

    fn verify_overwrite_target(
        &self,
        dir_fd: RawDirHandle,
        cname: &CString,
        entry_display: &str,
    ) -> Result<()> {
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
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[allow(clippy::too_many_arguments)]
    fn write_otmpfile_entry(
        &self,
        dir_fd: RawDirHandle,
        cname: CString,
        tmp_fd: libc::c_int,
        expected_size: u64,
        meta: FileMeta,
        overwrite: bool,
        restore_times: bool,
        open_gate: Option<&DirOpenGate>,
        entry_display: &str,
        write_fn: impl FnOnce(&mut FileGuard) -> Result<()>,
    ) -> Result<()> {
        let mut guard = FileGuard::new_otmpfile(dir_fd, tmp_fd);
        preallocate_keep_size(guard.fd(), expected_size);
        write_fn(&mut guard)?;
        apply_unix_mtime(guard.fd(), meta, restore_times, entry_display)?;

        // Try direct atomic no-clobber publication first (covers both `!overwrite` and fresh `-f`).
        let link_res = {
            let _permit = open_gate.map(|g| g.acquire());
            link_fd_into_dir(guard.fd(), dir_fd, &cname)
        };
        match link_res {
            Ok(()) => {
                // Attach published name before checked close so close failure unlinks it cleanly.
                guard.attach_name(cname);
                guard.close_checked(entry_display)?;
                guard.commit();
                return Ok(());
            }
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {
                if !overwrite {
                    return Err(UnzippyError::runtime_entry(
                        entry_display,
                        "destination file already exists (use -f to overwrite)",
                    ));
                }
            }
            Err(e) => {
                return Err(UnzippyError::runtime_entry(
                    entry_display,
                    format!("linkat publish failed: {e}"),
                ));
            }
        }

        // Overwrite path (`-f` and target already exists): link to sibling temp name, close &
        // error-check BEFORE renameat (O33/O40), verify target, and rename atomically.
        let pid = std::process::id();
        let tmp_c = loop {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tname = CString::new(format!(".unzippy.{pid}.{seq}.tmp")).unwrap();
            let res = {
                let _permit = open_gate.map(|g| g.acquire());
                link_fd_into_dir(guard.fd(), dir_fd, &tname)
            };
            match res {
                Ok(()) => break tname,
                Err(e) if e.raw_os_error() == Some(libc::EEXIST) => continue,
                Err(e) => {
                    return Err(UnzippyError::runtime_entry(
                        entry_display,
                        format!("linkat temp sibling failed: {e}"),
                    ));
                }
            }
        };
        guard.attach_name(tmp_c.clone());
        guard.close_checked(entry_display)?;
        self.verify_overwrite_target(dir_fd, &cname, entry_display)?;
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
    name: Option<CString>,
    fd: libc::c_int,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    otmpfile: bool,
    committed: bool,
}

impl FileGuard {
    fn new(parent_fd: libc::c_int, name: CString, fd: libc::c_int) -> Self {
        Self {
            parent_fd,
            name: Some(name),
            fd,
            otmpfile: false,
            committed: false,
        }
    }

    #[cfg(target_os = "linux")]
    fn new_otmpfile(parent_fd: libc::c_int, fd: libc::c_int) -> Self {
        Self {
            parent_fd,
            name: None,
            fd,
            otmpfile: true,
            committed: false,
        }
    }

    #[cfg(target_os = "linux")]
    fn attach_name(&mut self, name: CString) {
        self.name = Some(name);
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

    #[cfg(target_os = "linux")]
    pub fn try_begin_positioned(&mut self, handle_count: usize) -> Option<PositionedWriteSession<'_>> {
        if !self.otmpfile || self.fd < 0 || handle_count == 0 {
            return None;
        }
        let handles = vec![AsyncPositionedHandle { fd: self.fd }; handle_count];
        Some(PositionedWriteSession {
            _guard: self,
            handles,
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn try_begin_positioned(&mut self, _handle_count: usize) -> Option<PositionedWriteSession<'_>> {
        None
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct AsyncPositionedHandle {
    fd: libc::c_int,
}

#[cfg(target_os = "linux")]
impl AsyncPositionedHandle {
    pub fn write_all_at(&mut self, mut offset: u64, mut data: &[u8], entry_display: &str) -> Result<()> {
        while !data.is_empty() {
            let off = libc::off_t::try_from(offset).map_err(|_| {
                UnzippyError::runtime_entry(entry_display, "pwrite offset overflow")
            })?;
            let n = unsafe {
                libc::pwrite(
                    self.fd,
                    data.as_ptr() as *const libc::c_void,
                    data.len(),
                    off,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(UnzippyError::runtime_entry(
                    entry_display,
                    format!("pwrite failed: {err}"),
                ));
            }
            if n == 0 {
                return Err(UnzippyError::runtime_entry(
                    entry_display,
                    "pwrite returned 0 bytes",
                ));
            }
            let written = n as usize;
            data = &data[written..];
            offset += written as u64;
        }
        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
pub struct AsyncPositionedHandle;

#[cfg(not(target_os = "linux"))]
impl AsyncPositionedHandle {
    pub fn write_all_at(&mut self, _offset: u64, _data: &[u8], entry_display: &str) -> Result<()> {
        Err(UnzippyError::runtime_entry(
            entry_display,
            "positioned writes are not enabled on this platform",
        ))
    }
}

#[cfg(target_os = "linux")]
pub struct PositionedWriteSession<'a> {
    _guard: &'a mut FileGuard,
    handles: Vec<AsyncPositionedHandle>,
}

#[cfg(target_os = "linux")]
impl PositionedWriteSession<'_> {
    pub fn handles_mut(&mut self) -> &mut [AsyncPositionedHandle] {
        &mut self.handles
    }

    pub fn finish_and_commit(self, _entry_display: &str) -> Result<()> {
        Ok(())
    }

    pub fn cancel_and_restore_sync(self, _entry_display: &str) -> Result<()> {
        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
pub struct PositionedWriteSession<'a>(std::marker::PhantomData<&'a mut FileGuard>);

#[cfg(not(target_os = "linux"))]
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
        if !self.committed
            && let Some(ref name) = self.name
        {
            unsafe { libc::unlinkat(self.parent_fd, name.as_ptr(), 0) };
        }
    }
}

#[cfg(target_os = "linux")]
fn proc_self_fd_available() -> bool {
    static AVAIL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *AVAIL.get_or_init(|| unsafe { libc::access(c"/proc/self/fd".as_ptr(), libc::F_OK) == 0 })
}

#[cfg(target_os = "linux")]
fn open_otmpfile_in_dir(dir_fd: libc::c_int, open_mode: u32) -> Option<libc::c_int> {
    if !proc_self_fd_available() {
        return None;
    }
    let fd = unsafe {
        libc::openat(
            dir_fd,
            c".".as_ptr(),
            libc::O_TMPFILE | libc::O_WRONLY | libc::O_CLOEXEC,
            open_mode as libc::c_uint,
        )
    };
    if fd >= 0 { Some(fd) } else { None }
}

#[cfg(target_os = "linux")]
fn link_fd_into_dir(
    fd: libc::c_int,
    dir_fd: libc::c_int,
    target_name: &CString,
) -> std::result::Result<(), io::Error> {
    let proc_path = CString::new(format!("/proc/self/fd/{fd}")).unwrap();
    let rc = unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            proc_path.as_ptr(),
            dir_fd,
            target_name.as_ptr(),
            libc::AT_SYMLINK_FOLLOW,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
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

#[cfg(target_os = "macos")]
fn apply_macos_write_nocache(fd: libc::c_int, expected_size: u64) {
    const MACOS_NOCACHE_MIN_BYTES: u64 = 64 * 1024 * 1024;
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if expected_size < MACOS_NOCACHE_MIN_BYTES {
        return;
    }
    let enabled = *ENABLED.get_or_init(|| {
        std::env::var("UNZIPPY_MACOS_NOCACHE").is_ok_and(|v| {
            matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
        })
    });
    if enabled {
        let _ = unsafe { libc::fcntl(fd, libc::F_NOCACHE, 1) };
    }
}

/// Compute the `openat(..., mode)` permission bits directly so the kernel applies
/// `mode & !umask` atomically during inode creation, eliminating a separate `fchmod` syscall.
#[inline]
fn desired_open_mode(meta: FileMeta) -> u32 {
    if meta.creator_os == CREATOR_UNIX || meta.creator_os == CREATOR_MACOS {
        let raw_mode = (meta.external_attrs >> 16) & 0o777;
        if raw_mode != 0 {
            return raw_mode;
        }
    }
    0o666
}

fn apply_unix_mtime(
    fd: libc::c_int,
    meta: FileMeta,
    restore_times: bool,
    entry_display: &str,
) -> Result<()> {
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn test_meta() -> FileMeta {
        FileMeta {
            mtime: None,
            creator_os: 0,
            external_attrs: 0,
        }
    }

    #[test]
    fn linux_otmpfile_positioned_out_of_order_commit_and_abort() {
        let dir = std::env::temp_dir().join(format!("unzippy_linux_pos_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fs = DestFs::open_root(&dir, FileId { dev: 0, ino: 0 }, 16).unwrap();

        // Write 4 x 1 MiB extents out-of-order (last extent first!) using expected_size >= 64 MiB
        // to exercise O_TMPFILE + pwrite + linkat.
        let chunk_len = 1024 * 1024usize;
        let expected_chunks: Vec<Vec<u8>> = (0..4u8)
            .map(|i| vec![0x30 + i; chunk_len])
            .collect();

        fs.write_entry_file_in_dir(
            fs.root.fd(),
            "committed.bin",
            POSITIONED_MIN_BYTES,
            test_meta(),
            false,
            false,
            None,
            "committed.bin",
            |guard| {
                let mut sess = guard
                    .try_begin_positioned(4)
                    .expect("O_TMPFILE positioned session should open on Linux temp_dir");
                let handles = sess.handles_mut();
                // Write in reverse order: extent 3, 2, 1, 0.
                for idx in (0..4usize).rev() {
                    handles[idx].write_all_at(
                        (idx * chunk_len) as u64,
                        &expected_chunks[idx],
                        "committed.bin",
                    )?;
                }
                sess.finish_and_commit("committed.bin")
            },
        )
        .unwrap();

        let data = std::fs::read(dir.join("committed.bin")).unwrap();
        assert_eq!(data.len(), 4 * chunk_len);
        for (idx, chunk) in expected_chunks.iter().enumerate() {
            assert_eq!(&data[idx * chunk_len..(idx + 1) * chunk_len], chunk.as_slice());
        }

        // Error before commit must leave ZERO visible file on disk.
        let err = fs.write_entry_file_in_dir(
            fs.root.fd(),
            "aborted.bin",
            POSITIONED_MIN_BYTES,
            test_meta(),
            false,
            false,
            None,
            "aborted.bin",
            |guard| {
                let mut sess = guard.try_begin_positioned(2).unwrap();
                sess.handles_mut()[0].write_all_at(
                    (3 * chunk_len) as u64,
                    &expected_chunks[3],
                    "aborted.bin",
                )?;
                Err(UnzippyError::runtime_entry("aborted.bin", "simulated crc fail"))
            },
        );
        assert!(err.is_err());
        assert!(!dir.join("aborted.bin").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_otmpfile_no_clobber_and_overwrite_rollback() {
        let dir = std::env::temp_dir().join(format!("unzippy_linux_ovw_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.bin");
        std::fs::write(&target, b"ORIGINAL_DATA").unwrap();
        let fs = DestFs::open_root(&dir, FileId { dev: 0, ino: 0 }, 16).unwrap();

        // 1) `!overwrite` fails upfront and leaves original untouched.
        let err = fs.write_entry_file_in_dir(
            fs.root.fd(),
            "target.bin",
            POSITIONED_MIN_BYTES,
            test_meta(),
            false,
            false,
            None,
            "target.bin",
            |_guard| Ok(()),
        );
        assert!(err.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"ORIGINAL_DATA");

        // 2) `overwrite=true` error mid-write rolls back completely (original untouched, no .tmp).
        let err2 = fs.write_entry_file_in_dir(
            fs.root.fd(),
            "target.bin",
            POSITIONED_MIN_BYTES,
            test_meta(),
            true,
            false,
            None,
            "target.bin",
            |guard| {
                let mut sess = guard.try_begin_positioned(2).unwrap();
                sess.handles_mut()[0].write_all_at(4096, b"NEW_PARTIAL", "target.bin")?;
                Err(UnzippyError::runtime_entry("target.bin", "boom"))
            },
        );
        assert!(err2.is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"ORIGINAL_DATA");
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 1);

        // 3) `overwrite=true` success atomically replaces target with zero .tmp leftovers.
        fs.write_entry_file_in_dir(
            fs.root.fd(),
            "target.bin",
            POSITIONED_MIN_BYTES,
            test_meta(),
            true,
            false,
            None,
            "target.bin",
            |guard| {
                let mut sess = guard.try_begin_positioned(2).unwrap();
                sess.handles_mut()[1].write_all_at(4, b"EFGH", "target.bin")?;
                sess.handles_mut()[0].write_all_at(0, b"ABCD", "target.bin")?;
                sess.finish_and_commit("target.bin")
            },
        )
        .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"ABCDEFGH");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_otmpfile_forced_sigkill_leaves_no_partial_file() {
        static FINAL_EXTENT: [u8; 4096] = [0xAB; 4096];
        let dir = std::env::temp_dir().join(format!("unzippy_linux_kill_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cdir = CString::new(dir.as_os_str().as_bytes()).unwrap();
        let dir_fd = unsafe {
            libc::open(
                cdir.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        assert!(dir_fd >= 0);

        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            // Child: strictly async-signal-safe syscalls only.
            let fd = unsafe {
                libc::openat(
                    dir_fd,
                    c".".as_ptr(),
                    libc::O_TMPFILE | libc::O_WRONLY | libc::O_CLOEXEC,
                    0o666,
                )
            };
            if fd >= 0 {
                // Write the final extent at offset 12 MiB (leaving a hole before it), then SIGKILL!
                let _ = unsafe {
                    libc::pwrite(
                        fd,
                        FINAL_EXTENT.as_ptr() as *const libc::c_void,
                        FINAL_EXTENT.len(),
                        12 * 1024 * 1024,
                    )
                };
            }
            unsafe { libc::raise(libc::SIGKILL) };
            unsafe { libc::_exit(99) };
        }
        let mut status: libc::c_int = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid);
        assert!(libc::WIFSIGNALED(status));
        assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
        unsafe { libc::close(dir_fd) };

        // Directory must be 100% empty — zero deceptive partial/holey file survived SIGKILL.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
