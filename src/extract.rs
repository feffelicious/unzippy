use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::codec::{
    DEFAULT_WHOLE_BUFFER_CAP, LibdeflateDecoder, SharedBudgetPool, ZstdDecoder,
    compute_memory_plan, crc32_whole, stream_deflate_entry, stream_deflate_entry_overlapped,
    stream_stored_entry, stream_stored_entry_overlapped, stream_zstd_entry,
    stream_zstd_entry_overlapped,
};
use crate::error::{Result, UnzippyError};
use crate::fs::{
    DestFs, DirOpenGate, FileMeta, dir_cache_cap_for_host, max_fd_workers_for_host,
    open_and_prepare_dirs,
};
use crate::io::{ArchiveFile, ArchiveReader};
use crate::parallel_deflate::{ParallelDeflateOutcome, decode_deflate_parallel};
use crate::plan::{DEFAULT_MAX_DEPTH, DEFAULT_MAX_DIRS, ExtractionPlan, PlanLimits, PlannedEntry, build_plan};
use crate::zip::{METHOD_DEFLATE, METHOD_STORED, METHOD_ZSTD, parse_index, read_and_verify_lfh};

pub const TINY_MAX_FILES: usize = 8;
pub const TINY_MAX_BYTES: u64 = 512 * 1024;
pub const OVERLAP_CHUNK_COUNT: usize = 4;
pub const OVERLAP_CHUNK_BYTES: usize = 2 * 1024 * 1024;
pub const OVERLAP_FALLBACK_CHUNK_BYTES: usize = 1024 * 1024;
pub const OVERLAP_MIN_ENTRY_BYTES: u64 = 2 * 1024 * 1024;
pub const DEFAULT_PARALLEL_DEFLATE_MIN_COMP: u64 = 32 * 1024 * 1024;
pub const DEFAULT_PARALLEL_DEFLATE_MAX_RATIO: u64 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedMode {
    PerDirOpenLimit(usize),
    DirBatch,
    Unrestricted,
}

impl Default for SchedMode {
    fn default() -> Self {
        if cfg!(windows) {
            SchedMode::DirBatch
        } else {
            SchedMode::Unrestricted
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressMode {
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone)]
pub struct ExtractOptions {
    pub overwrite: bool,
    pub verify_only: bool,
    pub restore_times: bool,
    pub threads: Option<usize>, // None or Some(0) = auto
    pub max_mem: usize,
    pub max_index_mem: usize,
    pub max_depth: usize,
    pub max_dirs: usize,
    pub max_output: Option<u64>,
    pub whole_buffer_cap: usize,
    pub force_parallel: bool,
    pub sched_mode: SchedMode,
    pub overlap_streaming: bool,
    pub parallel_deflate: bool,
    pub parallel_deflate_min_comp: u64,
    pub parallel_deflate_max_ratio: u64,
    pub progress: ProgressMode,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        let total_ram = detect_system_ram_bytes();
        let max_mem = (total_ram / 4).clamp(8 * 1024 * 1024, 512 * 1024 * 1024);
        let max_index_mem = (total_ram / 10).clamp(128 * 1024 * 1024, 1024 * 1024 * 1024);
        Self {
            overwrite: false,
            verify_only: false,
            restore_times: true,
            threads: None,
            max_mem,
            max_index_mem,
            max_depth: DEFAULT_MAX_DEPTH,
            max_dirs: DEFAULT_MAX_DIRS,
            max_output: None,
            whole_buffer_cap: DEFAULT_WHOLE_BUFFER_CAP,
            force_parallel: false,
            sched_mode: SchedMode::default(),
            overlap_streaming: false,
            parallel_deflate: true,
            parallel_deflate_min_comp: DEFAULT_PARALLEL_DEFLATE_MIN_COMP,
            parallel_deflate_max_ratio: DEFAULT_PARALLEL_DEFLATE_MAX_RATIO,
            progress: ProgressMode::Auto,
        }
    }
}

fn format_bytes_human(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB)
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB)
    }
}

fn write_progress_line(done: u64, total: u64, elapsed: Duration) {
    let secs = elapsed.as_secs_f64();
    let pct = if total > 0 {
        (done as f64 * 100.0 / total as f64).min(100.0)
    } else {
        100.0
    };
    let mib_s = if secs > 0.0 {
        (done as f64 / (1024.0 * 1024.0)) / secs
    } else {
        0.0
    };
    let mut stderr = std::io::stderr().lock();
    let _ = write!(
        stderr,
        "\r{pct:5.1}%  {} / {}  {mib_s:.1} MiB/s  {secs:.1}s\x1b[K",
        format_bytes_human(done),
        format_bytes_human(total),
    );
    let _ = stderr.flush();
}

fn clear_progress_line() {
    let mut stderr = std::io::stderr().lock();
    let _ = write!(stderr, "\r\x1b[K");
    let _ = stderr.flush();
}

/// Lightweight background stderr progress reporter for multi-threaded runs.
/// Silent for the first 500 ms; updates every 100 ms; clears the line on Drop if printed.
struct ProgressReporter {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ProgressReporter {
    fn start(done: Arc<AtomicU64>, total: u64, t0: Instant) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let mut printed = false;
            let delay = Duration::from_millis(500);
            let tick = Duration::from_millis(100);
            let (mu, cv) = &*stop_bg;
            let mut guard = mu.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if *guard {
                    break;
                }
                let elapsed = t0.elapsed();
                let wait = if elapsed < delay { delay - elapsed } else { tick };
                let (g, _) = cv
                    .wait_timeout(guard, wait)
                    .unwrap_or_else(|e| e.into_inner());
                guard = g;
                if *guard {
                    break;
                }
                if t0.elapsed() >= delay {
                    write_progress_line(done.load(Ordering::Relaxed), total, t0.elapsed());
                    printed = true;
                }
            }
            drop(guard);
            if printed {
                clear_progress_line();
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for ProgressReporter {
    fn drop(&mut self) {
        let (mu, cv) = &*self.stop;
        *mu.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Strictly single-threaded inline throttled progress printer (for `-j 1`).
pub(crate) struct InlineProgress {
    t0: Instant,
    last_print: Option<Instant>,
    total: u64,
    done: u64,
}

impl InlineProgress {
    fn new(t0: Instant, total: u64) -> Self {
        Self {
            t0,
            last_print: None,
            total,
            done: 0,
        }
    }

    #[inline]
    fn add(&mut self, bytes: u64) {
        self.done = self.done.saturating_add(bytes);
        let now = Instant::now();
        if now.duration_since(self.t0) < Duration::from_millis(500) {
            return;
        }
        if self
            .last_print
            .is_some_and(|lp| now.duration_since(lp) < Duration::from_millis(100))
        {
            return;
        }
        write_progress_line(self.done, self.total, now.duration_since(self.t0));
        self.last_print = Some(now);
    }

    fn finish(self) {
        if self.last_print.is_some() {
            clear_progress_line();
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct ExtractStats {
    pub files: usize,
    pub dirs_validated: usize,
    pub bytes: u64,
    pub whole_buffer_entries: usize,
    pub streaming_entries: usize,
    pub peak_pool_retained: usize,
    pub workers_used: usize,
    pub elapsed: Duration,
}

#[cfg(windows)]
pub fn detect_system_ram_bytes() -> usize {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 {
        (ms.ullTotalPhys as usize).max(64 * 1024 * 1024)
    } else {
        512 * 1024 * 1024
    }
}

#[cfg(unix)]
pub fn detect_system_ram_bytes() -> usize {
    let pages = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) };
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if pages > 0 && page_size > 0 {
        (pages as usize)
            .saturating_mul(page_size as usize)
            .max(64 * 1024 * 1024)
    } else {
        512 * 1024 * 1024
    }
}

pub(crate) struct WorkerState {
    reader: ArchiveReader,
    dec: LibdeflateDecoder,
    zstd_dec: Option<ZstdDecoder>,
    small_comp: Vec<u8>,
    small_out: Vec<u8>,
    stream_in: Vec<u8>,
    stream_out: Vec<u8>,
    whole_count: usize,
    stream_count: usize,
    files_done: usize,
    dirs_done: usize,
    bytes_done: u64,
    par_workers_used: usize,
}

impl WorkerState {
    fn new(
        archive: &ArchiveFile,
        small_scratch_each: usize,
        stream_in_each: usize,
        stream_out_each: usize,
    ) -> Result<Self> {
        let reader = archive.open_worker_handle()?;
        let dec = LibdeflateDecoder::new()?;
        Ok(Self {
            reader,
            dec,
            zstd_dec: None,
            small_comp: vec![0u8; small_scratch_each],
            small_out: vec![0u8; small_scratch_each],
            stream_in: vec![0u8; stream_in_each],
            stream_out: vec![0u8; stream_out_each],
            whole_count: 0,
            stream_count: 0,
            files_done: 0,
            dirs_done: 0,
            bytes_done: 0,
            par_workers_used: 0,
        })
    }

    #[inline]
    fn zstd_dec(&mut self) -> Result<&mut ZstdDecoder> {
        if self.zstd_dec.is_none() {
            self.zstd_dec = Some(ZstdDecoder::new()?);
        }
        Ok(self.zstd_dec.as_mut().unwrap())
    }
}

pub fn run(
    archive_path: &Path,
    dest_dir: &Path,
    opts: &ExtractOptions,
    cancel: Arc<AtomicBool>,
) -> Result<ExtractStats> {
    let t0 = Instant::now();
    let auto_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let max_fd_workers = max_fd_workers_for_host();
    let mem_plan = compute_memory_plan(opts.max_mem, opts.threads, auto_threads, max_fd_workers)?;

    // Stage 0: Open archive.
    let archive = ArchiveFile::open(archive_path)?;

    // Stage 1: Parse EOCD / ZIP64 / Central Directory (exit 3 on rejection).
    let index = parse_index(&archive, opts.max_index_mem)?;

    // Stage 2: Pre-write CD validation, path safety, trie planning (exit 3 on rejection).
    let limits = PlanLimits {
        max_index_mem: opts.max_index_mem,
        max_depth: opts.max_depth,
        max_dirs: opts.max_dirs,
        max_output: opts.max_output,
    };
    let plan = build_plan(&index, &limits)?;
    drop(index);

    // Determine effective worker count (Milestone 2 keeps `-j 1` strictly single-threaded).
    let is_tiny = plan.total_files <= TINY_MAX_FILES && plan.total_uncomp_bytes <= TINY_MAX_BYTES;
    let workers = if opts.threads == Some(1) || (!opts.force_parallel && is_tiny) {
        1
    } else {
        mem_plan.workers.min(plan.entries.len().max(1))
    };

    // Stage 3: Prepare destination root & upfront directories (skip in `-t` mode).
    let dest_fs = if opts.verify_only {
        None
    } else {
        let cache_cap = dir_cache_cap_for_host(workers);
        Some(open_and_prepare_dirs(
            dest_dir,
            &plan.dirs,
            archive.id(),
            cache_cap,
            workers,
        )?)
    };

    let pool = SharedBudgetPool::new(mem_plan.shared_pool_cap);
    let mut stats = ExtractStats {
        workers_used: workers,
        ..ExtractStats::default()
    };

    let spare_cores_overlap = opts.threads != Some(1)
        && !is_tiny
        && mem_plan.workers > 1
        && plan.large_queue.len() < mem_plan.workers;
    let allow_overlap = dest_fs.is_some()
        && opts.threads != Some(1)
        && (opts.overlap_streaming || spare_cores_overlap);
    let allow_par_deflate = opts.threads != Some(1)
        && opts.parallel_deflate
        && mem_plan.workers >= 2
        && plan.large_queue.len() < mem_plan.workers;
    let par_workers = if allow_par_deflate {
        mem_plan.workers
    } else {
        0
    };

    let show_progress = plan.total_uncomp_bytes > 0
        && match opts.progress {
            ProgressMode::Always => true,
            ProgressMode::Never => false,
            ProgressMode::Auto => std::io::stderr().is_terminal(),
        };
    let live_progress = if show_progress && opts.threads != Some(1) {
        Some(Arc::new(AtomicU64::new(0)))
    } else {
        None
    };
    let _reporter = live_progress
        .as_ref()
        .map(|p| ProgressReporter::start(Arc::clone(p), plan.total_uncomp_bytes, t0));

    if workers <= 1 {
        let mut ws = WorkerState::new(
            &archive,
            mem_plan.small_scratch_each,
            mem_plan.stream_in_each,
            mem_plan.stream_out_each,
        )?;
        let mut inline_prog = if show_progress && opts.threads == Some(1) {
            Some(InlineProgress::new(t0, plan.total_uncomp_bytes))
        } else {
            None
        };
        for &idx in plan
            .large_queue
            .iter()
            .chain(plan.dir_queues.iter().flat_map(|q| q.iter()))
        {
            if cancel.load(Ordering::Relaxed) {
                if let Some(ip) = inline_prog.take() {
                    ip.finish();
                }
                return Err(UnzippyError::runtime("cancelled"));
            }
            let prev_bytes = ws.bytes_done;
            let res = process_entry(
                &archive,
                &plan,
                &plan.entries[idx],
                dest_fs.as_ref(),
                None,
                allow_overlap,
                par_workers,
                opts,
                &pool,
                &cancel,
                live_progress.as_deref(),
                inline_prog.as_mut(),
                &mut ws,
            );
            if let Err(e) = res {
                if let Some(ip) = inline_prog.take() {
                    ip.finish();
                }
                return Err(e);
            }
            if let Some(p) = live_progress.as_deref()
                && ws.bytes_done > prev_bytes
                && plan.entries[idx].uncomp_size <= opts.whole_buffer_cap as u64
            {
                p.fetch_add(ws.bytes_done - prev_bytes, Ordering::Relaxed);
            }
        }
        if let Some(ip) = inline_prog.take() {
            ip.finish();
        }
        stats.files = ws.files_done;
        stats.dirs_validated = ws.dirs_done;
        stats.bytes = ws.bytes_done;
        stats.whole_buffer_entries = ws.whole_count;
        stats.streaming_entries = ws.stream_count;
        if ws.par_workers_used > stats.workers_used {
            stats.workers_used = ws.par_workers_used;
        }
    } else {
        let num_dirs = plan.dir_queues.len();
        let large_cursor = AtomicUsize::new(0);
        let next_unclaimed_dir = AtomicUsize::new(0);
        let dir_cursors: Vec<AtomicUsize> = (0..num_dirs).map(|_| AtomicUsize::new(0)).collect();
        let open_limit = match opts.sched_mode {
            SchedMode::PerDirOpenLimit(n) => n,
            SchedMode::DirBatch | SchedMode::Unrestricted => 0,
        };
        let dir_gates: Vec<DirOpenGate> = (0..plan.dirs.len())
            .map(|_| DirOpenGate::new(open_limit))
            .collect();
        let first_err: Mutex<Option<UnzippyError>> = Mutex::new(None);

        let record_err = |err: UnzippyError| {
            let mut slot = first_err.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(err);
            }
            cancel.store(true, Ordering::Relaxed);
        };

        let worker_results: Vec<(usize, usize, u64, usize, usize, usize)> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for worker_id in 0..workers {
                let archive_ref = &archive;
                let plan_ref = &plan;
                let dest_ref = dest_fs.as_ref();
                let pool_ref = &pool;
                let cancel_ref = &cancel;
                let progress_ref = live_progress.as_deref();
                let large_cur_ref = &large_cursor;
                let next_dir_ref = &next_unclaimed_dir;
                let dir_curs_ref = &dir_cursors;
                let dir_gates_ref = &dir_gates;
                let err_cb = &record_err;
                let small_each = mem_plan.small_scratch_each;
                let sin_each = mem_plan.stream_in_each;
                let sout_each = mem_plan.stream_out_each;
                let sched_mode = opts.sched_mode;

                handles.push(s.spawn(move || {
                    let mut ws = match WorkerState::new(archive_ref, small_each, sin_each, sout_each)
                    {
                        Ok(w) => w,
                        Err(e) => {
                            err_cb(e);
                            return (0, 0, 0, 0, 0, 0);
                        }
                    };

                    // Phase A: Drain LPT large_queue descending by uncompressed size.
                    loop {
                        if cancel_ref.load(Ordering::Relaxed) {
                            break;
                        }
                        let pos = large_cur_ref.fetch_add(1, Ordering::Relaxed);
                        let Some(&idx) = plan_ref.large_queue.get(pos) else {
                            break;
                        };
                        let entry = &plan_ref.entries[idx];
                        let gate = dir_gates_ref.get(entry.parent_dir as usize);
                        if let Err(e) = process_entry(
                            archive_ref,
                            plan_ref,
                            entry,
                            dest_ref,
                            gate,
                            allow_overlap,
                            par_workers,
                            opts,
                            pool_ref,
                            cancel_ref,
                            progress_ref,
                            None,
                            &mut ws,
                        ) {
                            err_cb(e);
                            break;
                        }
                    }

                    // Phase B: Claim unclaimed directories first (high locality, low contention).
                    loop {
                        if cancel_ref.load(Ordering::Relaxed) {
                            break;
                        }
                        let d = next_dir_ref.fetch_add(1, Ordering::Relaxed);
                        if d >= num_dirs {
                            break;
                        }
                        let q = &plan_ref.dir_queues[d];
                        let cur = &dir_curs_ref[d];
                        loop {
                            if cancel_ref.load(Ordering::Relaxed) {
                                break;
                            }
                            let pos = cur.fetch_add(1, Ordering::Relaxed);
                            let Some(&idx) = q.get(pos) else {
                                break;
                            };
                            let entry = &plan_ref.entries[idx];
                            let gate = dir_gates_ref.get(entry.parent_dir as usize);
                            if let Err(e) = process_entry(
                                archive_ref,
                                plan_ref,
                                entry,
                                dest_ref,
                                gate,
                                allow_overlap,
                                par_workers,
                                opts,
                                pool_ref,
                                cancel_ref,
                                progress_ref,
                                None,
                                &mut ws,
                            ) {
                                err_cb(e);
                                break;
                            }
                        }
                    }

                    // Phase C: Work-stealing across active directories (disabled in DirBatch).
                    if sched_mode != SchedMode::DirBatch && num_dirs > 0 {
                        for offset in 0..num_dirs {
                            if cancel_ref.load(Ordering::Relaxed) {
                                break;
                            }
                            let d = (worker_id + offset) % num_dirs;
                            let q = &plan_ref.dir_queues[d];
                            let cur = &dir_curs_ref[d];
                            loop {
                                if cancel_ref.load(Ordering::Relaxed) {
                                    break;
                                }
                                let pos = cur.fetch_add(1, Ordering::Relaxed);
                                let Some(&idx) = q.get(pos) else {
                                    break;
                                };
                                let entry = &plan_ref.entries[idx];
                                let gate = dir_gates_ref.get(entry.parent_dir as usize);
                                if let Err(e) = process_entry(
                                    archive_ref,
                                    plan_ref,
                                    entry,
                                    dest_ref,
                                    gate,
                                    allow_overlap,
                                    par_workers,
                                    opts,
                                    pool_ref,
                                    cancel_ref,
                                    progress_ref,
                                    None,
                                    &mut ws,
                                ) {
                                    err_cb(e);
                                    break;
                                }
                            }
                        }
                    }

                    (
                        ws.files_done,
                        ws.dirs_done,
                        ws.bytes_done,
                        ws.whole_count,
                        ws.stream_count,
                        ws.par_workers_used,
                    )
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or((0, 0, 0, 0, 0, 0)))
                .collect()
        });

        if let Some(err) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(err);
        }
        for (f, d, b, w, st, pw) in worker_results {
            stats.files += f;
            stats.dirs_validated += d;
            stats.bytes += b;
            stats.whole_buffer_entries += w;
            stats.streaming_entries += st;
            if pw > stats.workers_used {
                stats.workers_used = pw;
            }
        }
    }

    stats.peak_pool_retained = pool.peak_retained_bytes();
    stats.elapsed = t0.elapsed();
    Ok(stats)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn process_entry(
    archive: &ArchiveFile,
    plan: &ExtractionPlan,
    entry: &PlannedEntry,
    dest_fs: Option<&DestFs>,
    open_gate: Option<&DirOpenGate>,
    allow_overlap: bool,
    par_workers: usize,
    opts: &ExtractOptions,
    pool: &SharedBudgetPool,
    cancel: &AtomicBool,
    live_progress: Option<&AtomicU64>,
    mut inline_prog: Option<&mut InlineProgress>,
    ws: &mut WorkerState,
) -> Result<()> {
    // Explicit directory entry: read-time LFH + empty payload + CRC check (O7/O31).
    if entry.is_dir {
        let (_lfh, coalesced) = read_and_verify_lfh(
            &ws.reader,
            entry.lfh_offset,
            entry.next_lfh_offset,
            entry.method,
            entry.comp_size,
            &entry.display_name,
            Some(&mut ws.small_comp),
        )?;
        if entry.method == METHOD_DEFLATE || entry.method == METHOD_ZSTD {
            let mut empty_out = [0u8; 0];
            let mut tmp = Vec::new();
            let comp_slice: &[u8] = if let Some((start, end)) = coalesced {
                &ws.small_comp[start..end]
            } else {
                let comp_len = entry.comp_size as usize;
                tmp.resize(comp_len, 0);
                ws.reader
                    .read_exact_at(_lfh.data_offset, &mut tmp)
                    .map_err(|e| {
                        UnzippyError::runtime_entry(
                            &entry.display_name,
                            format!("failed reading directory payload: {e}"),
                        )
                    })?;
                &tmp
            };
            if entry.method == METHOD_DEFLATE {
                ws.dec
                    .decompress_exact(comp_slice, &mut empty_out, 0, &entry.display_name)?;
            } else {
                let zdec = match ws.zstd_dec.as_mut() {
                    Some(d) => d,
                    None => {
                        ws.zstd_dec = Some(ZstdDecoder::new()?);
                        ws.zstd_dec.as_mut().unwrap()
                    }
                };
                zdec.decompress_exact(comp_slice, &mut empty_out, 0, &entry.display_name)?;
            }
        }
        ws.dirs_done += 1;
        return Ok(());
    }

    // Regular file entry: check small-scratch whole-buffer path first.
    let fits_small = entry.comp_size <= ws.small_comp.len() as u64
        && entry.uncomp_size <= ws.small_out.len() as u64
        && entry.uncomp_size <= opts.whole_buffer_cap as u64;

    if fits_small {
        let (lfh, coalesced) = read_and_verify_lfh(
            &ws.reader,
            entry.lfh_offset,
            entry.next_lfh_offset,
            entry.method,
            entry.comp_size,
            &entry.display_name,
            Some(&mut ws.small_comp),
        )?;
        let comp_len = entry.comp_size as usize;
        let uncomp_len = entry.uncomp_size as usize;

        let comp_slice: &[u8] = if let Some((start, end)) = coalesced {
            &ws.small_comp[start..end]
        } else {
            ws.reader
                .read_exact_at(lfh.data_offset, &mut ws.small_comp[..comp_len])
                .map_err(|e| {
                    UnzippyError::runtime_entry(
                        &entry.display_name,
                        format!("failed reading payload: {e}"),
                    )
                })?;
            &ws.small_comp[..comp_len]
        };

        let out_slice = if entry.method == METHOD_STORED {
            let crc = crc32_whole(comp_slice);
            if crc != entry.crc32 {
                return Err(UnzippyError::runtime_entry(
                    &entry.display_name,
                    format!("CRC-32 mismatch: got {crc:#010x}, expected {:#010x}", entry.crc32),
                ));
            }
            comp_slice
        } else if entry.method == METHOD_DEFLATE {
            ws.dec.decompress_exact(
                comp_slice,
                &mut ws.small_out[..uncomp_len],
                uncomp_len,
                &entry.display_name,
            )?;
            let buf = &ws.small_out[..uncomp_len];
            let crc = crc32_whole(buf);
            if crc != entry.crc32 {
                return Err(UnzippyError::runtime_entry(
                    &entry.display_name,
                    format!("CRC-32 mismatch: got {crc:#010x}, expected {:#010x}", entry.crc32),
                ));
            }
            buf
        } else {
            let zdec = match ws.zstd_dec.as_mut() {
                Some(d) => d,
                None => {
                    ws.zstd_dec = Some(ZstdDecoder::new()?);
                    ws.zstd_dec.as_mut().unwrap()
                }
            };
            zdec.decompress_exact(
                comp_slice,
                &mut ws.small_out[..uncomp_len],
                uncomp_len,
                &entry.display_name,
            )?;
            let buf = &ws.small_out[..uncomp_len];
            let crc = crc32_whole(buf);
            if crc != entry.crc32 {
                return Err(UnzippyError::runtime_entry(
                    &entry.display_name,
                    format!("CRC-32 mismatch: got {crc:#010x}, expected {:#010x}", entry.crc32),
                ));
            }
            buf
        };

        if let Some(fs) = dest_fs {
            let meta = FileMeta {
                mtime: entry.mtime,
                creator_os: entry.creator_os,
                external_attrs: entry.external_attrs,
            };
            fs.write_entry_file(
                &plan.dirs,
                entry.parent_dir,
                &entry.file_name,
                entry.uncomp_size,
                meta,
                opts.overwrite,
                opts.restore_times,
                open_gate,
                &entry.display_name,
                |guard| {
                    if !out_slice.is_empty() {
                        guard.write_all(out_slice, &entry.display_name)?;
                    }
                    Ok(())
                },
            )?;
        }
        ws.whole_count += 1;
        ws.files_done += 1;
        ws.bytes_done += entry.uncomp_size;
        if let Some(ip) = inline_prog.as_mut() {
            ip.add(entry.uncomp_size);
        }
        return Ok(());
    }

    // Read & verify LFH for medium/large entries.
    let (lfh, _) = read_and_verify_lfh(
        &ws.reader,
        entry.lfh_offset,
        entry.next_lfh_offset,
        entry.method,
        entry.comp_size,
        &entry.display_name,
        None,
    )?;

    // Medium whole-buffer path via SharedBudgetPool (if <= whole_buffer_cap).
    if entry.uncomp_size <= opts.whole_buffer_cap as u64
        && let Ok(comp_len) = usize::try_from(entry.comp_size)
        && let Ok(uncomp_len) = usize::try_from(entry.uncomp_size)
        && let Some(mut pair) = pool.try_acquire(
            comp_len,
            if entry.method == METHOD_STORED { 0 } else { uncomp_len },
        )
    {
        pair.comp.resize(comp_len, 0);
        ws.reader
            .read_exact_at(lfh.data_offset, &mut pair.comp)
            .map_err(|e| {
                UnzippyError::runtime_entry(
                    &entry.display_name,
                    format!("failed reading payload: {e}"),
                )
            })?;

        let out_slice: &[u8] = if entry.method == METHOD_STORED {
            let crc = crc32_whole(&pair.comp);
            if crc != entry.crc32 {
                return Err(UnzippyError::runtime_entry(
                    &entry.display_name,
                    format!("CRC-32 mismatch: got {crc:#010x}, expected {:#010x}", entry.crc32),
                ));
            }
            &pair.comp
        } else {
            pair.out.resize(uncomp_len, 0);
            if entry.method == METHOD_DEFLATE {
                ws.dec
                    .decompress_exact(&pair.comp, &mut pair.out, uncomp_len, &entry.display_name)?;
            } else {
                ws.zstd_dec()?
                    .decompress_exact(&pair.comp, &mut pair.out, uncomp_len, &entry.display_name)?;
            }
            let crc = crc32_whole(&pair.out);
            if crc != entry.crc32 {
                return Err(UnzippyError::runtime_entry(
                    &entry.display_name,
                    format!("CRC-32 mismatch: got {crc:#010x}, expected {:#010x}", entry.crc32),
                ));
            }
            &pair.out
        };

        if let Some(fs) = dest_fs {
            let meta = FileMeta {
                mtime: entry.mtime,
                creator_os: entry.creator_os,
                external_attrs: entry.external_attrs,
            };
            fs.write_entry_file(
                &plan.dirs,
                entry.parent_dir,
                &entry.file_name,
                entry.uncomp_size,
                meta,
                opts.overwrite,
                opts.restore_times,
                open_gate,
                &entry.display_name,
                |guard| {
                    if !out_slice.is_empty() {
                        guard.write_all(out_slice, &entry.display_name)?;
                    }
                    Ok(())
                },
            )?;
        }
        ws.whole_count += 1;
        ws.files_done += 1;
        ws.bytes_done += entry.uncomp_size;
        if let Some(ip) = inline_prog.as_mut() {
            ip.add(entry.uncomp_size);
        }
        return Ok(());
    }

    // Streaming bounded-memory fallback (always used above whole_buffer_cap or when pool is full).
    let try_par_deflate = par_workers >= 2
        && entry.method == METHOD_DEFLATE
        && entry.comp_size >= opts.parallel_deflate_min_comp
        && entry.uncomp_size <= entry.comp_size.saturating_mul(opts.parallel_deflate_max_ratio);
    if let Some(fs) = dest_fs {
        let meta = FileMeta {
            mtime: entry.mtime,
            creator_os: entry.creator_os,
            external_attrs: entry.external_attrs,
        };
        let mut par_used = 0usize;
        fs.write_entry_file(
            &plan.dirs,
            entry.parent_dir,
            &entry.file_name,
            entry.uncomp_size,
            meta,
            opts.overwrite,
            opts.restore_times,
            open_gate,
            &entry.display_name,
            |guard| {
                if try_par_deflate {
                    let wrote_any = AtomicBool::new(false);
                    let res = decode_deflate_parallel(
                        archive,
                        lfh.data_offset,
                        entry.comp_size,
                        entry.uncomp_size,
                        entry.crc32,
                        par_workers,
                        pool.cap(),
                        false,
                        &entry.display_name,
                        cancel,
                        live_progress,
                        |chunk| {
                            wrote_any.store(true, Ordering::Relaxed);
                            guard.write_all(chunk, &entry.display_name)
                        },
                    )?;
                    match res {
                        ParallelDeflateOutcome::Completed { workers_used } => {
                            par_used = workers_used;
                            return Ok(());
                        }
                        ParallelDeflateOutcome::FallbackToSerial
                            if !wrote_any.load(Ordering::Relaxed) => {}
                        ParallelDeflateOutcome::FallbackToSerial => {
                            return Err(UnzippyError::runtime_entry(
                                &entry.display_name,
                                "parallel DEFLATE fell back after emitting bytes",
                            ));
                        }
                    }
                }
                let overlap = if allow_overlap && entry.uncomp_size >= OVERLAP_MIN_ENTRY_BYTES {
                    pool.try_acquire_overlap_chunks(OVERLAP_CHUNK_COUNT, OVERLAP_CHUNK_BYTES)
                        .or_else(|| {
                            pool.try_acquire_overlap_chunks(
                                OVERLAP_CHUNK_COUNT,
                                OVERLAP_FALLBACK_CHUNK_BYTES,
                            )
                        })
                } else {
                    None
                };
                if let Some(mut ov) = overlap {
                    let chunks = std::mem::take(&mut ov.chunks);
                    match entry.method {
                        METHOD_DEFLATE => stream_deflate_entry_overlapped(
                            &ws.reader,
                            lfh.data_offset,
                            entry.comp_size,
                            entry.uncomp_size,
                            entry.crc32,
                            &mut ws.stream_in,
                            chunks,
                            &entry.display_name,
                            cancel,
                            |chunk| {
                                guard.write_all(chunk, &entry.display_name)?;
                                if let Some(p) = live_progress {
                                    p.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                                }
                                Ok(())
                            },
                        ),
                        METHOD_STORED => stream_stored_entry_overlapped(
                            &ws.reader,
                            lfh.data_offset,
                            entry.comp_size,
                            entry.crc32,
                            chunks,
                            &entry.display_name,
                            cancel,
                            |chunk| {
                                guard.write_all(chunk, &entry.display_name)?;
                                if let Some(p) = live_progress {
                                    p.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                                }
                                Ok(())
                            },
                        ),
                        METHOD_ZSTD => {
                            let zdec = match ws.zstd_dec.as_mut() {
                                Some(d) => d,
                                None => {
                                    ws.zstd_dec = Some(ZstdDecoder::new()?);
                                    ws.zstd_dec.as_mut().unwrap()
                                }
                            };
                            stream_zstd_entry_overlapped(
                                &ws.reader,
                                lfh.data_offset,
                                entry.comp_size,
                                entry.uncomp_size,
                                entry.crc32,
                                zdec,
                                &mut ws.stream_in,
                                chunks,
                                &entry.display_name,
                                cancel,
                                |chunk| {
                                    guard.write_all(chunk, &entry.display_name)?;
                                    if let Some(p) = live_progress {
                                        p.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                                    }
                                    Ok(())
                                },
                            )
                        }
                        _ => unreachable!(),
                    }
                } else {
                    match entry.method {
                        METHOD_DEFLATE => stream_deflate_entry(
                            &ws.reader,
                            lfh.data_offset,
                            entry.comp_size,
                            entry.uncomp_size,
                            entry.crc32,
                            &mut ws.stream_in,
                            &mut ws.stream_out,
                            &entry.display_name,
                            cancel,
                            |chunk| {
                                guard.write_all(chunk, &entry.display_name)?;
                                if let Some(p) = live_progress {
                                    p.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                                }
                                if let Some(ip) = inline_prog.as_mut() {
                                    ip.add(chunk.len() as u64);
                                }
                                Ok(())
                            },
                        ),
                        METHOD_STORED => stream_stored_entry(
                            &ws.reader,
                            lfh.data_offset,
                            entry.comp_size,
                            entry.crc32,
                            &mut ws.stream_out,
                            &entry.display_name,
                            cancel,
                            |chunk| {
                                guard.write_all(chunk, &entry.display_name)?;
                                if let Some(p) = live_progress {
                                    p.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                                }
                                if let Some(ip) = inline_prog.as_mut() {
                                    ip.add(chunk.len() as u64);
                                }
                                Ok(())
                            },
                        ),
                        METHOD_ZSTD => {
                            let zdec = match ws.zstd_dec.as_mut() {
                                Some(d) => d,
                                None => {
                                    ws.zstd_dec = Some(ZstdDecoder::new()?);
                                    ws.zstd_dec.as_mut().unwrap()
                                }
                            };
                            stream_zstd_entry(
                                &ws.reader,
                                lfh.data_offset,
                                entry.comp_size,
                                entry.uncomp_size,
                                entry.crc32,
                                zdec,
                                &mut ws.stream_in,
                                &mut ws.stream_out,
                                &entry.display_name,
                                cancel,
                                |chunk| {
                                    guard.write_all(chunk, &entry.display_name)?;
                                    if let Some(p) = live_progress {
                                        p.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                                    }
                                    if let Some(ip) = inline_prog.as_mut() {
                                        ip.add(chunk.len() as u64);
                                    }
                                    Ok(())
                                },
                            )
                        }
                        _ => unreachable!(),
                    }
                }
            },
        )?;
        if par_used > ws.par_workers_used {
            ws.par_workers_used = par_used;
        }
    } else {
        let mut par_done = false;
        if try_par_deflate {
            let res = decode_deflate_parallel(
                archive,
                lfh.data_offset,
                entry.comp_size,
                entry.uncomp_size,
                entry.crc32,
                par_workers,
                pool.cap(),
                true,
                &entry.display_name,
                cancel,
                live_progress,
                |_| Ok(()),
            )?;
            if let ParallelDeflateOutcome::Completed { workers_used } = res {
                if workers_used > ws.par_workers_used {
                    ws.par_workers_used = workers_used;
                }
                par_done = true;
            }
        }
        if !par_done {
            match entry.method {
                METHOD_DEFLATE => stream_deflate_entry(
                    &ws.reader,
                    lfh.data_offset,
                    entry.comp_size,
                    entry.uncomp_size,
                    entry.crc32,
                    &mut ws.stream_in,
                    &mut ws.stream_out,
                    &entry.display_name,
                    cancel,
                    |chunk| {
                        if let Some(p) = live_progress {
                            p.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                        }
                        if let Some(ip) = inline_prog.as_mut() {
                            ip.add(chunk.len() as u64);
                        }
                        Ok(())
                    },
                )?,
                METHOD_STORED => stream_stored_entry(
                    &ws.reader,
                    lfh.data_offset,
                    entry.comp_size,
                    entry.crc32,
                    &mut ws.stream_out,
                    &entry.display_name,
                    cancel,
                    |chunk| {
                        if let Some(p) = live_progress {
                            p.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                        }
                        if let Some(ip) = inline_prog.as_mut() {
                            ip.add(chunk.len() as u64);
                        }
                        Ok(())
                    },
                )?,
                METHOD_ZSTD => {
                    let zdec = match ws.zstd_dec.as_mut() {
                        Some(d) => d,
                        None => {
                            ws.zstd_dec = Some(ZstdDecoder::new()?);
                            ws.zstd_dec.as_mut().unwrap()
                        }
                    };
                    stream_zstd_entry(
                        &ws.reader,
                        lfh.data_offset,
                        entry.comp_size,
                        entry.uncomp_size,
                        entry.crc32,
                        zdec,
                        &mut ws.stream_in,
                        &mut ws.stream_out,
                        &entry.display_name,
                        cancel,
                        |chunk| {
                            if let Some(p) = live_progress {
                                p.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                            }
                            if let Some(ip) = inline_prog.as_mut() {
                                ip.add(chunk.len() as u64);
                            }
                            Ok(())
                        },
                    )?
                }
                _ => unreachable!(),
            }
        }
    }
    ws.stream_count += 1;
    ws.files_done += 1;
    ws.bytes_done += entry.uncomp_size;
    Ok(())
}
