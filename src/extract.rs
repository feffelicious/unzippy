use std::io::{IsTerminal, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::codec::{
    DEFAULT_WHOLE_BUFFER_CAP, LibdeflateDecoder, SharedBudgetPool, ZstdDecoder,
    compute_memory_plan, crc32_whole, effective_whole_buffer_cap, stream_deflate_entry,
    stream_deflate_entry_overlapped, stream_extended_entry, stream_stored_entry,
    stream_stored_entry_overlapped, stream_zstd_entry, stream_zstd_entry_overlapped,
};
use crate::error::{Result, UnzippyError};
use crate::fs::{
    DestFs, DirOpenGate, FileMeta, POSITIONED_MIN_BYTES, POSITIONED_WRITER_HANDLES, RawDirHandle,
    dir_cache_cap_for_host, max_fd_workers_for_host, open_and_prepare_dirs,
};
use crate::io::{ArchiveFile, ArchiveReader};
use crate::parallel_codecs::{
    ParallelCodecOutcome, decode_stored_parallel, decode_stored_parallel_positioned,
    decode_zstd_multiframe_parallel, decode_zstd_multiframe_parallel_positioned,
};
use crate::parallel_deflate::{
    ParallelDeflateOutcome, decode_deflate_parallel, decode_deflate_parallel_positioned,
};
use crate::plan::{
    DEFAULT_MAX_DEPTH, DEFAULT_MAX_DIRS, ExtractionPlan, PlanLimits, PlannedEntry, build_plan,
    collision_key, entry_matches_any, filter_plan, normalize_match_path,
    validate_default_dest_stem,
};
use crate::seek_index::{
    EntryKey, EntrySeekHints, MAX_SIDECAR_BYTES, SeekIndexLoadState, SeekIndexStore,
};
use crate::zip::{
    CREATOR_MACOS, CREATOR_UNIX, DosTimeCache, FLAG_CD_ENCRYPTED, FLAG_ENCRYPTED,
    FLAG_STRONG_ENCRYPT, METHOD_BZIP2, METHOD_DEFLATE, METHOD_DEFLATE64, METHOD_LZMA,
    METHOD_STORED, METHOD_ZSTD, decode_entry_name, parse_index, read_and_verify_lfh,
    verify_lfh_in_slice,
};

pub const TINY_MAX_FILES: usize = 8;
pub const TINY_MAX_BYTES: u64 = 512 * 1024;
pub const OVERLAP_CHUNK_COUNT: usize = 4;
pub const OVERLAP_CHUNK_BYTES: usize = 2 * 1024 * 1024;
pub const OVERLAP_FALLBACK_CHUNK_BYTES: usize = 1024 * 1024;
pub const OVERLAP_MIN_ENTRY_BYTES: u64 = 2 * 1024 * 1024;
pub const DEFAULT_PARALLEL_DEFLATE_MIN_COMP: u64 = 8 * 1024 * 1024;
pub const DEFAULT_PARALLEL_DEFLATE_HIGH_RATIO_MIN_COMP: u64 = 32 * 1024 * 1024;
pub const DEFAULT_PARALLEL_STORED_MIN_COMP: u64 = 32 * 1024 * 1024;
pub const DEFAULT_PARALLEL_DEFLATE_MAX_RATIO: u64 = 16;
pub const DEFAULT_PARALLEL_DEFLATE_VERIFY_MAX_RATIO: u64 = 64;
const MIN_PAR_DEFLATE_POOL_BYTES: usize = 12 * 1024 * 1024;
const PAR_HEADROOM_CAP_BYTES: usize = 64 * 1024 * 1024;
const SIG_SMALL_FILES: usize = 64;
const SIG_SMALL_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct EntryGrant {
    par_helpers: usize,
    overlap_writer: bool,
    max_pool_bytes: usize,
}

#[derive(Debug, Clone, Copy)]
struct LargeCandidate {
    comp_size: u64,
    uncomp_size: u64,
    par_eligible: bool,
    streaming_eligible: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct LaunchPlan {
    grants: Vec<EntryGrant>,
    reserved_total: usize,
    other_outer: usize,
    small_outer: usize,
    free_slots: usize,
}

/// Proportional floor + largest-remainder allocation of `budget` slots across `(idx, weight)` items.
fn alloc_proportional(budget: usize, items: &[(usize, u64)]) -> Vec<(usize, usize)> {
    if budget == 0 || items.is_empty() {
        return Vec::new();
    }
    let total: u128 = items.iter().map(|&(_, w)| w as u128).sum();
    if total == 0 {
        return Vec::new();
    }
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(items.len());
    let mut rems: Vec<(u128, usize, usize)> = Vec::with_capacity(items.len());
    let mut used = 0usize;
    for (pos, &(idx, w)) in items.iter().enumerate() {
        let num = (budget as u128) * (w as u128);
        let q = (num / total) as usize;
        let r = num % total;
        used += q;
        out.push((idx, q));
        rems.push((r, idx, pos));
    }
    let left = budget.saturating_sub(used);
    rems.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for &(_, _, pos) in rems.iter().take(left) {
        out[pos].1 += 1;
    }
    out
}

/// Deterministic 4-step launch allocator per `docs/plan-v2.md` M1.4.
/// - `workers` is always `mem_plan.workers` (never entry-clamped local `workers`).
/// - Guarantees `reserved_total <= workers`, complete partition, no `clamp` panic,
///   bounded single-pass Step 3b, and no double-counting between Step 2 and Step 4.
#[allow(clippy::too_many_arguments)]
fn compute_launch_plan(
    workers: usize,
    pool_cap: usize,
    headroom: usize,
    skip_write: bool,
    min_useful_h: usize,
    writer_cost: usize,
    other_small_count: usize,
    other_small_bytes: u64,
    large: &[LargeCandidate],
) -> LaunchPlan {
    let mut grants = vec![EntryGrant::default(); large.len()];
    if workers < 2 || large.is_empty() {
        let small_outer = other_small_count.min(workers);
        return LaunchPlan {
            grants,
            reserved_total: 0,
            other_outer: large.len().min(workers),
            small_outer: if large.is_empty() { small_outer } else { workers.saturating_sub(large.len()).min(other_small_count) },
            free_slots: workers
                .saturating_sub(large.len().min(workers))
                .saturating_sub(if large.is_empty() { small_outer } else { 0 }),
        };
    }

    let has_sig_small = other_small_count >= SIG_SMALL_FILES || other_small_bytes >= SIG_SMALL_BYTES;
    let total_large_comp: u128 = large.iter().map(|c| c.comp_size as u128).sum();
    let total_large_uncomp: u128 = large.iter().map(|c| c.uncomp_size as u128).sum();
    let usable_pool = pool_cap.saturating_sub(headroom);
    let w_m1 = (workers - 1) as u128;

    let mut reserved_total = 0usize;
    let mut step1_reserved = vec![false; large.len()];
    let mut step1_forced_serial = vec![false; large.len()];
    let mut step1_reserved_count = 0usize;

    // Phase 1a: Overlap-dominant streaming entries (`!skip_write`, `uncomp_size > whole_buffer_cap`).
    if !skip_write {
        let overlap_cost = 1 + writer_cost;
        let mut ov_cands: Vec<usize> = large
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                !c.par_eligible
                    && c.streaming_eligible
                    && (c.uncomp_size as u128) * w_m1
                        > 2 * total_large_uncomp.saturating_sub(c.uncomp_size as u128)
            })
            .map(|(i, _)| i)
            .collect();
        ov_cands.sort_by(|&a, &b| {
            large[b]
                .uncomp_size
                .cmp(&large[a].uncomp_size)
                .then_with(|| a.cmp(&b))
        });
        for idx in ov_cands {
            let min_outer_cand = usize::from(has_sig_small || large.len() > step1_reserved_count + 1);
            if reserved_total + overlap_cost <= workers.saturating_sub(min_outer_cand) {
                grants[idx].overlap_writer = true;
                step1_reserved[idx] = true;
                step1_reserved_count += 1;
                reserved_total += overlap_cost;
            }
        }
    }

    // Phase 1b: Parallel-dominant eligible entries.
    let mut par_cands: Vec<usize> = large
        .iter()
        .enumerate()
        .filter(|(i, c)| {
            !step1_reserved[*i]
                && c.par_eligible
                && (c.comp_size as u128) * w_m1
                    > 2 * total_large_comp.saturating_sub(c.comp_size as u128)
        })
        .map(|(i, _)| i)
        .collect();
    par_cands.sort_by(|&a, &b| {
        large[b]
            .comp_size
            .cmp(&large[a].comp_size)
            .then_with(|| a.cmp(&b))
    });

    if !par_cands.is_empty() {
        let min_outer = usize::from(
            has_sig_small || large.len() > step1_reserved_count + par_cands.len(),
        );
        let par_budget = workers
            .saturating_sub(reserved_total)
            .saturating_sub(min_outer);
        let min_target = 1 + min_useful_h;
        if par_budget < min_target {
            for idx in par_cands {
                step1_forced_serial[idx] = true;
            }
        } else if par_cands.len() == 1 {
            let idx = par_cands[0];
            let raw = ((workers as u128) * (large[idx].comp_size as u128) + total_large_comp / 2)
                .checked_div(total_large_comp)
                .map_or(min_target, |v| v as usize);
            let target = raw.clamp(min_target, par_budget);
            grants[idx].par_helpers = target - 1;
            grants[idx].max_pool_bytes = usable_pool.saturating_mul(target) / workers;
            step1_reserved[idx] = true;
            reserved_total += target;
        } else {
            let mut active = par_cands;
            while !active.is_empty() {
                let items: Vec<(usize, u64)> =
                    active.iter().map(|&i| (i, large[i].comp_size)).collect();
                let alloc = alloc_proportional(par_budget, &items);
                if let Some((drop_idx, _)) = alloc
                    .iter()
                    .rev()
                    .find(|&&(_, slots)| slots < min_target)
                    .copied()
                {
                    active.retain(|&i| i != drop_idx);
                    continue;
                }
                for (idx, slots) in alloc {
                    grants[idx].par_helpers = slots - 1;
                    grants[idx].max_pool_bytes = usable_pool.saturating_mul(slots) / workers;
                    step1_reserved[idx] = true;
                    reserved_total += slots;
                }
                break;
            }
        }
    }

    debug_assert!(reserved_total <= workers);

    // Step 2: Unreserved `large` entries & outer workers (no small-file double-counting).
    let other_large: Vec<usize> = (0..large.len()).filter(|&i| !step1_reserved[i]).collect();
    let avail = workers.saturating_sub(reserved_total);
    let other_outer = other_large.len().min(avail);
    let mut free_slots = avail.saturating_sub(other_outer);

    // Step 3a: Idle slots -> parallel-eligible `other_large \ step1_forced_serial`.
    let mut step3_active: Vec<usize> = other_large
        .iter()
        .copied()
        .filter(|&i| !step1_forced_serial[i] && large[i].par_eligible)
        .collect();
    if free_slots > 0 && !step3_active.is_empty() {
        while !step3_active.is_empty() && free_slots > 0 {
            let items: Vec<(usize, u64)> = step3_active
                .iter()
                .map(|&i| (i, large[i].comp_size))
                .collect();
            let alloc = alloc_proportional(free_slots, &items);
            if let Some((drop_idx, _)) = alloc
                .iter()
                .rev()
                .find(|&&(_, h)| h < min_useful_h)
                .copied()
            {
                step3_active.retain(|&i| i != drop_idx);
                continue;
            }
            let mut granted_any = false;
            for (idx, h) in alloc {
                if h >= min_useful_h {
                    grants[idx].par_helpers = h;
                    grants[idx].max_pool_bytes = usable_pool.saturating_mul(1 + h) / workers;
                    free_slots = free_slots.saturating_sub(h);
                    granted_any = true;
                }
            }
            if !granted_any {
                break;
            }
            break;
        }
    }

    // Step 3b: Single bounded pass for leftover overlap-writer grants.
    if !skip_write && free_slots > 0 {
        for &idx in &other_large {
            if grants[idx].par_helpers > 0
                || grants[idx].overlap_writer
                || !large[idx].streaming_eligible
            {
                continue;
            }
            if writer_cost == 1 && free_slots == 0 {
                break;
            }
            grants[idx].overlap_writer = true;
            free_slots = free_slots.saturating_sub(writer_cost);
        }
    }

    // Step 4: Small-file outer workers (sole owner of small-entry workers).
    let small_outer = free_slots.min(other_small_count);
    free_slots = free_slots.saturating_sub(small_outer);

    LaunchPlan {
        grants,
        reserved_total,
        other_outer,
        small_outer,
        free_slots,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedMode {
    PerDirOpenLimit(usize),
    /// Linux Wave 1B: cap concurrent active workers inside small-file directories while
    /// routing excess workers non-blockingly to other directories.
    PerDirActiveCap(usize),
    DirBatch,
    Unrestricted,
}

pub const DEFAULT_LINUX_DIR_ACTIVE_CAP: usize = 4;
const SMALL_DIR_MEAN_MAX_BYTES: u64 = 256 * 1024;

impl Default for SchedMode {
    fn default() -> Self {
        if cfg!(windows) {
            SchedMode::DirBatch
        } else if cfg!(target_os = "linux") {
            SchedMode::PerDirActiveCap(DEFAULT_LINUX_DIR_ACTIVE_CAP)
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
    Json,
}

/// Lock-free progress snapshot shared with desktop GUI frontends (e.g. `unzippy-gui`).
pub struct ProgressState {
    pub bytes_done: Arc<AtomicU64>,
    pub total_bytes: AtomicU64,
    pub files_done: AtomicU64,
    pub total_files: AtomicU64,
    /// `0` = planning, `1` = creating directories, `2` = extracting, `3` = done.
    pub phase: AtomicU8,
}

impl ProgressState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            bytes_done: Arc::new(AtomicU64::new(0)),
            total_bytes: AtomicU64::new(0),
            files_done: AtomicU64::new(0),
            total_files: AtomicU64::new(0),
            phase: AtomicU8::new(0),
        })
    }
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PositionedDeflateMode {
    /// Enable automatically only on destination filesystems that cleared the Wave 2 gate
    /// (currently Windows ReFS; stays off on Windows NTFS and Linux `ext4`).
    Auto,
    /// Force positioned multi-writer Deflate whenever the file guard supports positioned I/O.
    On,
    /// Always use ordered streaming writes for parallel Deflate.
    Off,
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
    pub auto_scale_whole_buffer_cap: bool,
    pub force_parallel: bool,
    pub sched_mode: SchedMode,
    pub overlap_streaming: bool,
    pub parallel_deflate: bool,
    pub parallel_deflate_min_comp: u64,
    pub parallel_stored_min_comp: u64,
    pub parallel_deflate_max_ratio: u64,
    pub parallel_deflate_verify_max_ratio: u64,
    /// Wave 2: K-handle out-of-order positioned writes for huge Deflate entries
    /// (`>= POSITIONED_MIN_BYTES`). Defaults to `Auto` (Windows ReFS only).
    pub positioned_deflate: PositionedDeflateMode,
    /// Number of positioned write handles/threads carved from the entry worker budget.
    pub positioned_deflate_writers: usize,
    pub progress: ProgressMode,
    pub smart_dest: bool,
    pub auto_rename: bool,
    pub patterns: Vec<String>,
    pub seek_index: Option<PathBuf>,
    pub password: Option<String>,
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
            auto_scale_whole_buffer_cap: true,
            force_parallel: false,
            sched_mode: SchedMode::default(),
            overlap_streaming: false,
            parallel_deflate: true,
            parallel_deflate_min_comp: DEFAULT_PARALLEL_DEFLATE_MIN_COMP,
            parallel_stored_min_comp: DEFAULT_PARALLEL_STORED_MIN_COMP,
            parallel_deflate_max_ratio: DEFAULT_PARALLEL_DEFLATE_MAX_RATIO,
            parallel_deflate_verify_max_ratio: DEFAULT_PARALLEL_DEFLATE_VERIFY_MAX_RATIO,
            positioned_deflate: PositionedDeflateMode::Auto,
            positioned_deflate_writers: POSITIONED_WRITER_HANDLES,
            progress: ProgressMode::Auto,
            smart_dest: false,
            auto_rename: false,
            patterns: Vec::new(),
            seek_index: None,
            password: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ListedEntry {
    pub name: String,
    pub is_dir: bool,
    pub method: u16,
    pub encrypted: bool,
    pub crc32: u32,
    pub comp_size: u64,
    pub uncomp_size: u64,
    pub mtime: Option<SystemTime>,
}

#[derive(Debug, Clone)]
pub struct ListSummary {
    pub entries: Vec<ListedEntry>,
    pub total_files: usize,
    pub total_dirs: usize,
    pub total_comp_bytes: u64,
    pub total_uncomp_bytes: u64,
}

/// Zero-decompression Central Directory listing (`-l` / `--list`), respecting
/// `--max-index-mem` and optional glob filter patterns.
pub fn list_archive(archive_path: &Path, opts: &ExtractOptions) -> Result<ListSummary> {
    let archive = ArchiveFile::open(archive_path)?;
    let index = parse_index(&archive, opts.max_index_mem)?;
    let mut entries = Vec::with_capacity(index.entries.len());
    let mut total_files = 0usize;
    let mut total_dirs = 0usize;
    let mut total_comp_bytes = 0u64;
    let mut total_uncomp_bytes = 0u64;
    let mut dos_time_cache = DosTimeCache::new(DosTimeCache::DEFAULT_MAX_ENTRIES);

    for raw in &index.entries {
        let name = decode_entry_name(index.name_bytes(raw), raw.flags)?;
        let norm = normalize_match_path(&name);
        if !opts.patterns.is_empty() && !entry_matches_any(&norm, &opts.patterns) {
            continue;
        }
        let is_unix_creator = raw.creator_os == CREATOR_UNIX || raw.creator_os == CREATOR_MACOS;
        let unix_ftype = if is_unix_creator {
            ((raw.external_attrs >> 16) as u16) & 0o170000
        } else {
            0
        };
        let is_dir = name.ends_with('/')
            || name.ends_with('\\')
            || (raw.uncomp_size == 0
                && ((is_unix_creator && unix_ftype == 0o040000)
                    || ((raw.external_attrs & 0x10) != 0)));
        let encrypted =
            (raw.flags & (FLAG_ENCRYPTED | FLAG_STRONG_ENCRYPT | FLAG_CD_ENCRYPTED)) != 0;
        if is_dir {
            total_dirs += 1;
        } else {
            total_files += 1;
            total_comp_bytes = total_comp_bytes.saturating_add(raw.comp_size);
            total_uncomp_bytes = total_uncomp_bytes.saturating_add(raw.uncomp_size);
        }
        let eff_method = raw.aes_extra.map_or(raw.method, |ae| ae.actual_method);
        entries.push(ListedEntry {
            name,
            is_dir,
            method: eff_method,
            encrypted,
            crc32: raw.crc32,
            comp_size: raw.comp_size,
            uncomp_size: raw.uncomp_size,
            // Always resolve listing timestamps even if `--no-times` was supplied (Wave 1A-1/1A-2).
            mtime: dos_time_cache.resolve(raw),
        });
    }

    Ok(ListSummary {
        entries,
        total_files,
        total_dirs,
        total_comp_bytes,
        total_uncomp_bytes,
    })
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    // Howard Hinnant's civil-from-days algorithm (exact Gregorian calendar, UTC).
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

fn format_utc_mtime(mtime: Option<SystemTime>) -> String {
    let Some(t) = mtime else {
        return "---------- -----".to_owned();
    };
    let secs = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(_) => return "---------- -----".to_owned(),
    };
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}")
}

fn format_ratio(uncomp: u64, comp: u64) -> String {
    if uncomp == 0 {
        return "  0%".to_owned();
    }
    if comp <= uncomp {
        let saved = uncomp - comp;
        let pct = ((saved as u128 * 100 + (uncomp as u128 / 2)) / uncomp as u128) as u64;
        format!("{pct:3}%")
    } else {
        let extra = comp - uncomp;
        let pct = ((extra as u128 * 100 + (uncomp as u128 / 2)) / uncomp as u128)
            .min(999) as u64;
        format!("-{pct:2}%")
    }
}

fn format_method(method: u16, encrypted: bool) -> String {
    let base = match method {
        METHOD_STORED => "Stored".to_owned(),
        METHOD_DEFLATE => "Defl".to_owned(),
        METHOD_DEFLATE64 => "Defl64".to_owned(),
        METHOD_BZIP2 => "BZip2".to_owned(),
        METHOD_LZMA => "LZMA".to_owned(),
        METHOD_ZSTD => "Zstd".to_owned(),
        other => format!("M{other}"),
    };
    if encrypted {
        format!("{base}*")
    } else {
        base
    }
}

pub fn format_list_table(summary: &ListSummary, out: &mut impl Write) -> std::io::Result<()> {
    writeln!(
        out,
        "{:>11}  {:<6} {:>11} {:>4} {:<16} {:<8}  Name",
        "Length", "Method", "Size", "Cmpr", "Date (UTC)", "CRC-32"
    )?;
    writeln!(
        out,
        "-----------  ------ ----------- ---- ---------------- --------  ----"
    )?;
    for e in &summary.entries {
        let method = format_method(e.method, e.encrypted);
        let ratio = format_ratio(e.uncomp_size, e.comp_size);
        let mtime = format_utc_mtime(e.mtime);
        writeln!(
            out,
            "{:>11}  {:<6} {:>11} {:>4} {} {:08x}  {}",
            e.uncomp_size, method, e.comp_size, ratio, mtime, e.crc32, e.name
        )?;
    }
    writeln!(
        out,
        "-----------         ----------- ----                            ----"
    )?;
    let total_ratio = format_ratio(summary.total_uncomp_bytes, summary.total_comp_bytes);
    let count_str = match (summary.total_files, summary.total_dirs) {
        (1, 0) => "1 file".to_owned(),
        (f, 0) => format!("{f} files"),
        (1, 1) => "1 file, 1 dir".to_owned(),
        (1, d) => format!("1 file, {d} dirs"),
        (f, 1) => format!("{f} files, 1 dir"),
        (f, d) => format!("{f} files, {d} dirs"),
    };
    writeln!(
        out,
        "{:>11}         {:>11} {:>4}                            {}",
        summary.total_uncomp_bytes, summary.total_comp_bytes, total_ratio, count_str
    )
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

    fn start_json(state: Arc<ProgressState>, t0: Instant) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let tick = Duration::from_millis(50);
            let (mu, cv) = &*stop_bg;
            let mut guard = mu.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if *guard {
                    break;
                }
                let (g, _) = cv
                    .wait_timeout(guard, tick)
                    .unwrap_or_else(|e| e.into_inner());
                guard = g;
                if *guard {
                    break;
                }
                let b_done = state.bytes_done.load(Ordering::Relaxed);
                let b_tot = state.total_bytes.load(Ordering::Relaxed);
                let f_done = state.files_done.load(Ordering::Relaxed);
                let f_tot = state.total_files.load(Ordering::Relaxed);
                let ms = t0.elapsed().as_millis();
                let mut stdout = std::io::stdout().lock();
                let _ = writeln!(
                    stdout,
                    "{{\"event\":\"progress\",\"bytes_done\":{b_done},\"total_bytes\":{b_tot},\"files_done\":{f_done},\"total_files\":{f_tot},\"elapsed_ms\":{ms}}}"
                );
                let _ = stdout.flush();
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
    pub peak_index_bytes: usize,
    pub dos_time_os_calls: u64,
    pub read_calls: u64,
    pub dir_active_peak: usize,
    pub workers_used: usize,
    pub seek_hint_chunks_verified: usize,
    pub seek_hint_rejected: bool,
    pub final_dest: PathBuf,
    pub reveal_path: PathBuf,
    pub elapsed: Duration,
}

fn pick_unique_dir(parent: &Path, stem: &str) -> PathBuf {
    for n in 2..=u32::MAX {
        let cand = parent.join(format!("{stem} ({n})"));
        if !cand.exists() {
            return cand;
        }
    }
    parent.join(stem)
}

fn pick_unique_sibling(dest_dir: &Path) -> PathBuf {
    let parent = dest_dir.parent().unwrap_or_else(|| Path::new("."));
    let name = dest_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("extracted");
    pick_unique_dir(parent, name)
}

fn resolve_effective_dest(
    archive_path: &Path,
    dest_dir: &Path,
    plan: &ExtractionPlan,
    opts: &ExtractOptions,
) -> Result<(PathBuf, PathBuf)> {
    if opts.verify_only {
        return Ok((PathBuf::new(), PathBuf::new()));
    }
    if opts.smart_dest {
        let stem = validate_default_dest_stem(archive_path)?;
        if let Some(top_dir) = plan.single_top_level_dir() {
            let top_path = dest_dir.join(top_dir);
            if !top_path.exists() || opts.overwrite {
                Ok((dest_dir.to_path_buf(), top_path))
            } else if opts.auto_rename {
                let unique = pick_unique_dir(dest_dir, &stem);
                Ok((unique.clone(), unique))
            } else {
                Err(UnzippyError::runtime_entry(
                    top_dir,
                    "destination already exists (use -f to overwrite)",
                ))
            }
        } else {
            let base = dest_dir.join(&stem);
            if !base.exists() || opts.overwrite {
                Ok((base.clone(), base))
            } else if opts.auto_rename {
                let unique = pick_unique_dir(dest_dir, &stem);
                Ok((unique.clone(), unique))
            } else {
                Ok((base.clone(), base))
            }
        }
    } else if opts.auto_rename && dest_dir.exists() && !opts.overwrite {
        let unique = pick_unique_sibling(dest_dir);
        Ok((unique.clone(), unique))
    } else {
        Ok((dest_dir.to_path_buf(), dest_dir.to_path_buf()))
    }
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
    lfh_cache_start: u64,
    lfh_cache_len: usize,
    whole_count: usize,
    stream_count: usize,
    files_done: usize,
    dirs_done: usize,
    bytes_done: u64,
    par_workers_used: usize,
    seek_hint_chunks_verified: usize,
    seek_hint_rejected: bool,
}

impl WorkerState {
    fn new(archive: &ArchiveFile, small_scratch_each: usize) -> Result<Self> {
        let reader = archive.open_worker_handle()?;
        let dec = LibdeflateDecoder::new()?;
        Ok(Self {
            reader,
            dec,
            zstd_dec: None,
            small_comp: vec![0u8; small_scratch_each],
            small_out: vec![0u8; small_scratch_each],
            lfh_cache_start: 0,
            lfh_cache_len: 0,
            whole_count: 0,
            stream_count: 0,
            files_done: 0,
            dirs_done: 0,
            bytes_done: 0,
            par_workers_used: 0,
            seek_hint_chunks_verified: 0,
            seek_hint_rejected: false,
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

pub(crate) struct SeekRecorder {
    max_budget: usize,
    used_bytes: usize,
    upserts: Vec<EntrySeekHints>,
    removals: Vec<EntryKey>,
}

impl SeekRecorder {
    fn new(max_budget: usize) -> Self {
        Self {
            max_budget,
            used_bytes: 0,
            upserts: Vec::new(),
            removals: Vec::new(),
        }
    }

    fn remaining_budget(&self) -> usize {
        self.max_budget.saturating_sub(self.used_bytes)
    }

    fn push_upsert(&mut self, entry: EntrySeekHints) {
        let cost: usize = entry
            .key
            .name
            .len()
            .saturating_add(
                entry
                    .splits
                    .iter()
                    .map(|s| s.tail.len().saturating_add(std::mem::size_of::<crate::seek_index::SeekSplit>()))
                    .sum::<usize>(),
            );
        if self.used_bytes.saturating_add(cost) <= self.max_budget {
            self.used_bytes = self.used_bytes.saturating_add(cost);
            self.upserts.push(entry);
        }
    }

    fn push_removal(&mut self, key: EntryKey) {
        self.removals.push(key);
    }
}

/// Normalize lexical `.` / `..` components and canonicalize the deepest existing on-disk
/// ancestor so symlinked output directories (`O48`) resolve to their real path before comparing.
fn resolve_path_for_collision(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };

    // Lexical normalization first so `a/b/../c` collapses before walking ancestors.
    let mut norm = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !norm.pop() {
                    norm.push(comp);
                }
            }
            other => norm.push(other),
        }
    }

    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = norm.as_path();
    loop {
        if let Ok(canon) = std::fs::canonicalize(cur) {
            let mut out = strip_verbatim_prefix(canon);
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        let Some(name) = cur.file_name() else {
            return strip_verbatim_prefix(norm);
        };
        tail.push(name.to_os_string());
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => cur = p,
            _ => return strip_verbatim_prefix(norm),
        }
    }
}

#[cfg(windows)]
fn strip_verbatim_prefix(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p
    }
}

#[cfg(not(windows))]
fn strip_verbatim_prefix(p: PathBuf) -> PathBuf {
    p
}

fn path_collision_parts(resolved: &Path) -> (String, Vec<String>) {
    let mut prefix_key = String::new();
    let mut parts = Vec::new();
    for comp in resolved.components() {
        match comp {
            Component::Prefix(p) => {
                prefix_key = p.as_os_str().to_string_lossy().to_ascii_uppercase();
            }
            Component::RootDir => {
                prefix_key.push('/');
            }
            Component::Normal(s) => {
                parts.push(collision_key(&s.to_string_lossy()));
            }
            Component::CurDir | Component::ParentDir => {}
        }
    }
    (prefix_key, parts)
}

/// Reject `--seek-index` if it points to the input archive itself (by OS file ID, `O40`).
fn reject_seek_index_matching_archive(archive: &ArchiveFile, seek_path: &Path) -> Result<()> {
    if let Ok(f) = std::fs::File::open(seek_path)
        && let Ok(sid) = crate::io::file_id(&f)
        && sid == archive.id()
    {
        return Err(UnzippyError::usage(format!(
            "--seek-index '{}' cannot point to the input archive",
            seek_path.display()
        )));
    }
    Ok(())
}

/// Exclude `--seek-index` from all planned extraction destinations (`O47` + `O48`)
/// using on-disk resolved paths and OS-aware `collision_key` matching before any write.
fn reject_seek_index_matching_planned_outputs(
    dest_dir: &Path,
    plan: &ExtractionPlan,
    seek_path: &Path,
) -> Result<()> {
    let dest_resolved = resolve_path_for_collision(dest_dir);
    let seek_resolved = resolve_path_for_collision(seek_path);
    let (dest_pref, dest_parts) = path_collision_parts(&dest_resolved);
    let (seek_pref, seek_parts) = path_collision_parts(&seek_resolved);

    if dest_pref != seek_pref
        || seek_parts.len() < dest_parts.len()
        || seek_parts[..dest_parts.len()] != dest_parts[..]
    {
        return Ok(());
    }
    let rel = &seek_parts[dest_parts.len()..];
    if rel.is_empty() {
        return Err(UnzippyError::usage(format!(
            "--seek-index '{}' cannot equal destination directory '{}'",
            seek_path.display(),
            dest_dir.display()
        )));
    }

    let mut cur_dir = 0u32;
    for (idx, comp_key) in rel.iter().enumerate() {
        let is_last = idx + 1 == rel.len();
        // Check planned files in `cur_dir`.
        for e in &plan.entries {
            if !e.is_dir
                && !e.is_root_marker
                && e.parent_dir == cur_dir
                && collision_key(&e.file_name) == *comp_key
            {
                return Err(UnzippyError::usage(format!(
                    "--seek-index '{}' collides with planned extraction output '{}'",
                    seek_path.display(),
                    e.display_name
                )));
            }
        }
        // Check child directories in `cur_dir`.
        let matching_child = plan.dirs.iter().enumerate().skip(1).find_map(|(d_idx, dn)| {
            if dn.parent == cur_dir && collision_key(&dn.name) == *comp_key {
                Some(d_idx as u32)
            } else {
                None
            }
        });
        if is_last {
            if matching_child.is_some() {
                return Err(UnzippyError::usage(format!(
                    "--seek-index '{}' collides with planned extraction directory",
                    seek_path.display()
                )));
            }
            return Ok(());
        }
        match matching_child {
            Some(next_dir) => cur_dir = next_dir,
            None => return Ok(()),
        }
    }
    Ok(())
}

pub fn run(
    archive_path: &Path,
    dest_dir: &Path,
    opts: &ExtractOptions,
    cancel: Arc<AtomicBool>,
) -> Result<ExtractStats> {
    run_with_progress(archive_path, dest_dir, opts, cancel, None)
}

pub fn run_with_progress(
    archive_path: &Path,
    dest_dir: &Path,
    opts: &ExtractOptions,
    cancel: Arc<AtomicBool>,
    external_progress: Option<Arc<ProgressState>>,
) -> Result<ExtractStats> {
    let t0 = Instant::now();
    let dos_calls_before = crate::zip::dos_time_os_calls();
    let auto_threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let max_fd_workers = max_fd_workers_for_host();
    let mem_plan = compute_memory_plan(opts.max_mem, opts.threads, auto_threads, max_fd_workers)?;

    // Stage 0: Open archive.
    let archive = ArchiveFile::open(archive_path)?;
    if let Some(seek_path) = opts.seek_index.as_deref() {
        reject_seek_index_matching_archive(&archive, seek_path)?;
    }

    // Stage 1: Parse EOCD / ZIP64 / Central Directory (exit 3 on rejection).
    let index = parse_index(&archive, opts.max_index_mem)?;

    // Stage 2: Pre-write CD validation, path safety, trie planning (exit 3 on rejection).
    let limits = PlanLimits {
        max_index_mem: opts.max_index_mem,
        max_depth: opts.max_depth,
        max_dirs: opts.max_dirs,
        max_output: opts.max_output,
        resolve_times: !opts.verify_only && opts.restore_times,
        verify_only: opts.verify_only,
    };
    let plan = build_plan(&index, &limits)?;
    drop(index);
    let plan = filter_plan(plan, &opts.patterns);

    let (effective_dest, reveal_path) = resolve_effective_dest(archive_path, dest_dir, &plan, opts)?;
    let dest_dir = effective_dest.as_path();

    if !opts.verify_only
        && let Some(seek_path) = opts.seek_index.as_deref()
    {
        reject_seek_index_matching_planned_outputs(dest_dir, &plan, seek_path)?;
    }

    let is_json = opts.progress == ProgressMode::Json;
    let prog_state = external_progress.unwrap_or_else(ProgressState::new);
    prog_state
        .total_bytes
        .store(plan.total_uncomp_bytes, Ordering::Relaxed);
    prog_state
        .total_files
        .store(plan.total_files as u64, Ordering::Relaxed);

    if plan.has_encrypted_entries && opts.password.is_none() {
        return Err(UnzippyError::runtime(
            "archive is password-protected (password required; use -P or UNZIPPY_PASSWORD)",
        ));
    }

    if is_json {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(
            stdout,
            "{{\"event\":\"start\",\"total_bytes\":{},\"total_files\":{},\"dest\":\"{}\",\"reveal\":\"{}\"}}",
            plan.total_uncomp_bytes,
            plan.total_files,
            json_escape(&effective_dest.to_string_lossy()),
            json_escape(&reveal_path.to_string_lossy()),
        );
        let _ = stdout.flush();
    }

    if plan.entries.is_empty() && !opts.patterns.is_empty() {
        prog_state.phase.store(3, Ordering::Relaxed);
        return Ok(ExtractStats {
            workers_used: 0,
            peak_index_bytes: plan.planner_bytes,
            dos_time_os_calls: crate::zip::dos_time_os_calls().saturating_sub(dos_calls_before),
            final_dest: effective_dest,
            reveal_path,
            elapsed: t0.elapsed(),
            ..ExtractStats::default()
        });
    }

    // Determine effective worker count (Milestone 2 keeps `-j 1` strictly single-threaded).
    let is_tiny = plan.total_files <= TINY_MAX_FILES && plan.total_uncomp_bytes <= TINY_MAX_BYTES;
    let has_zstd = plan.entries.iter().any(|e| e.method == METHOD_ZSTD);
    let mut mem_plan = mem_plan;
    let workers = if opts.threads == Some(1) || (!opts.force_parallel && is_tiny) {
        1
    } else {
        mem_plan.workers.min(plan.entries.len().max(1))
    };
    // M2.4 zero-pool safeguard for Zstd archives (e.g., 8 MiB --max-mem on 16 CPUs):
    // - Automatic concurrency or clamped tiny archives reclaim unused worker baselines so
    //   at least a minimal serial Zstd DCtx + frame buffer fits in the shared pool.
    // - Explicit `-j` that leaves zero pool capacity fails cleanly (exit 2) before creating files.
    const MIN_ZSTD_POOL_BYTES: usize = 256 * 1024;
    if has_zstd && mem_plan.shared_pool_cap < MIN_ZSTD_POOL_BYTES {
        let is_explicit_j = matches!(opts.threads, Some(n) if n >= 1);
        let reclaimed_cap = opts.max_mem.saturating_sub(workers.saturating_mul(512 * 1024));
        if reclaimed_cap >= MIN_ZSTD_POOL_BYTES {
            mem_plan.shared_pool_cap = reclaimed_cap;
        } else if is_explicit_j {
            return Err(UnzippyError::usage(format!(
                "-j {workers} with --max-mem {} leaves insufficient pool capacity for Zstd entries (need at least {MIN_ZSTD_POOL_BYTES} bytes)",
                opts.max_mem
            )));
        } else {
            let max_zstd_workers = opts
                .max_mem
                .saturating_sub(MIN_ZSTD_POOL_BYTES)
                .checked_div(512 * 1024)
                .unwrap_or(1)
                .max(1);
            mem_plan.workers = mem_plan.workers.min(max_zstd_workers);
            mem_plan.shared_pool_cap = opts
                .max_mem
                .saturating_sub(mem_plan.workers.saturating_mul(512 * 1024));
        }
    }

    // Stage 3: Prepare destination root & upfront directories (skip in `-t` mode).
    prog_state.phase.store(1, Ordering::Relaxed);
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

    // Wave 1C + Wave 2: Resolve effective whole-buffer cap and per-filesystem positioned Deflate
    // mode once on the opened destination root so launch planning and `process_entry` agree.
    let eff_whole_cap = effective_whole_buffer_cap(
        opts.whole_buffer_cap,
        opts.auto_scale_whole_buffer_cap,
        workers,
    );
    let huge_entry_count = plan
        .large_queue
        .iter()
        .filter(|&&i| plan.entries[i].uncomp_size >= POSITIONED_MIN_BYTES)
        .count();
    let allow_pos_multi =
        cfg!(any(windows, target_os = "linux")) && !opts.verify_only && huge_entry_count < 4;
    let pos_deflate_enabled = allow_pos_multi
        && match opts.positioned_deflate {
            PositionedDeflateMode::Auto => dest_fs
                .as_ref()
                .is_some_and(DestFs::supports_auto_positioned_deflate),
            PositionedDeflateMode::On => true,
            PositionedDeflateMode::Off => false,
        };
    let mut eff_opts = opts.clone();
    eff_opts.whole_buffer_cap = eff_whole_cap;
    eff_opts.positioned_deflate = if pos_deflate_enabled {
        PositionedDeflateMode::On
    } else {
        PositionedDeflateMode::Off
    };
    let opts = &eff_opts;

    let pool = SharedBudgetPool::new(mem_plan.shared_pool_cap);
    let remaining_index_budget = opts.max_index_mem.saturating_sub(plan.planner_bytes);
    let mut peak_index_bytes = plan.planner_bytes;
    let (loaded_seek_index, can_save_seek_index, loaded_seek_live_bytes) =
        if let Some(seek_path) = opts.seek_index.as_deref() {
            match SeekIndexStore::load_untrusted_bounded(seek_path, remaining_index_budget) {
                SeekIndexLoadState::Missing => (None, true, 0usize),
                SeekIndexLoadState::Loaded { store, live_bytes } => {
                    peak_index_bytes =
                        peak_index_bytes.max(plan.planner_bytes.saturating_add(live_bytes));
                    (Some(store), true, live_bytes)
                }
                SeekIndexLoadState::BudgetSkipped { file_bytes } => {
                    eprintln!(
                        "unzippy: warning: skipping seek-index '{}' ({file_bytes} bytes exceeds remaining --max-index-mem); existing file preserved",
                        seek_path.display()
                    );
                    (None, false, 0usize)
                }
                SeekIndexLoadState::Unrecognized { reason } => {
                    eprintln!(
                        "unzippy: warning: ignoring seek-index '{}' ({reason}); existing file preserved",
                        seek_path.display()
                    );
                    (None, false, 0usize)
                }
            }
        } else {
            (None, false, 0usize)
        };
    let record_budget = remaining_index_budget
        .saturating_sub(loaded_seek_live_bytes)
        .min(MAX_SIDECAR_BYTES);
    let recorded_seek_entries: Mutex<SeekRecorder> = Mutex::new(SeekRecorder::new(record_budget));
    let seek_recorder_opt = if can_save_seek_index {
        Some(&recorded_seek_entries)
    } else {
        None
    };
    let mut stats = ExtractStats {
        workers_used: workers,
        ..ExtractStats::default()
    };

    // M1.3 + M1.4: Conditional headroom + deterministic 4-step launch allocation.
    let other_small_count = plan.small_entry_count();
    let other_small_bytes = plan.small_entry_bytes();
    let has_non_huge_pool_users = other_small_count > 0
        || plan
            .large_queue
            .iter()
            .any(|&i| plan.entries[i].uncomp_size <= opts.whole_buffer_cap as u64);
    let headroom = if has_non_huge_pool_users {
        (pool.cap() / 4).min(PAR_HEADROOM_CAP_BYTES)
    } else {
        0
    };
    let allow_stored_verify =
        opts.verify_only && !(cfg!(target_os = "linux") && huge_entry_count >= 4);
    let large_cands: Vec<LargeCandidate> = plan
        .large_queue
        .iter()
        .map(|&i| {
            let e = &plan.entries[i];
            let has_seek_cand = loaded_seek_index.as_ref().is_some_and(|s| {
                s.has_candidate(e.comp_size, e.uncomp_size, e.crc32, &e.display_name)
            });
            let par_eligible = !e.encryption.is_encrypted()
                && opts.threads != Some(1)
                && match e.method {
                    METHOD_DEFLATE => deflate_entry_par_eligible(
                        e.comp_size,
                        e.uncomp_size,
                        has_seek_cand,
                        opts,
                    ),
                    // M2.4 + M3.2: Parallel Stored and multi-frame Zstd accelerate `-t`, and
                    // Windows/Linux extract >= 64 MiB via positioned writes when fewer than 4
                    // huge entries already run concurrently.
                    METHOD_STORED => {
                        (allow_stored_verify
                            || (allow_pos_multi && e.uncomp_size >= POSITIONED_MIN_BYTES))
                            && e.comp_size >= opts.parallel_stored_min_comp
                    }
                    METHOD_ZSTD => {
                        (opts.verify_only
                            || (allow_pos_multi && e.uncomp_size >= POSITIONED_MIN_BYTES))
                            && e.comp_size >= 8 * 1024 * 1024
                    }
                    _ => false,
                };
            let streaming_eligible = e.uncomp_size > opts.whole_buffer_cap as u64;
            LargeCandidate {
                comp_size: e.comp_size,
                uncomp_size: e.uncomp_size,
                par_eligible,
                streaming_eligible,
            }
        })
        .collect();
    let launch_plan = if opts.threads == Some(1) || (!opts.force_parallel && is_tiny) {
        LaunchPlan {
            grants: vec![EntryGrant::default(); plan.large_queue.len()],
            reserved_total: 0,
            other_outer: 0,
            small_outer: 0,
            free_slots: 0,
        }
    } else {
        compute_launch_plan(
            mem_plan.workers,
            pool.cap(),
            headroom,
            opts.verify_only,
            1,
            0,
            other_small_count,
            other_small_bytes,
            &large_cands,
        )
    };
    let base_allow_overlap = dest_fs.is_some() && opts.threads != Some(1) && opts.overlap_streaming;
    let grant_for_entry: std::collections::HashMap<usize, EntryGrant> = plan
        .large_queue
        .iter()
        .enumerate()
        .map(|(pos, &entry_idx)| (entry_idx, launch_plan.grants[pos]))
        .collect();

    let show_tty_progress = plan.total_uncomp_bytes > 0
        && match opts.progress {
            ProgressMode::Always => true,
            ProgressMode::Never | ProgressMode::Json => false,
            ProgressMode::Auto => std::io::stderr().is_terminal(),
        };
    let live_progress: Option<&AtomicU64> = Some(&prog_state.bytes_done);
    let files_done_atomic: Option<&AtomicU64> = Some(&prog_state.files_done);
    let _reporter = if is_json {
        Some(ProgressReporter::start_json(Arc::clone(&prog_state), t0))
    } else if show_tty_progress && opts.threads != Some(1) {
        Some(ProgressReporter::start(
            Arc::clone(&prog_state.bytes_done),
            plan.total_uncomp_bytes,
            t0,
        ))
    } else {
        None
    };
    prog_state.phase.store(2, Ordering::Relaxed);

    if workers <= 1 {
        let mut ws = WorkerState::new(&archive, mem_plan.small_scratch_each)?;
        let mut inline_prog = if show_tty_progress && opts.threads == Some(1) {
            Some(InlineProgress::new(t0, plan.total_uncomp_bytes))
        } else {
            None
        };
        // Serial path (`-j 1` or single-entry): drain large_queue, then per-directory queues
        // with M3.3 multi-LFH read coalescing and batch-held anchored parent handles.
        for &idx in &plan.large_queue {
            if cancel.load(Ordering::Relaxed) {
                if let Some(ip) = inline_prog.take() {
                    ip.finish();
                }
                return Err(UnzippyError::runtime("cancelled"));
            }
            let grant = grant_for_entry.get(&idx).copied().unwrap_or_default();
            let entry_par_workers = if grant.par_helpers >= 1 {
                1 + grant.par_helpers
            } else {
                0
            };
            let entry_allow_overlap =
                base_allow_overlap || (dest_fs.is_some() && grant.overlap_writer);
            let res = process_entry(
                &archive,
                &plan,
                &plan.entries[idx],
                dest_fs.as_ref(),
                None,
                None,
                entry_allow_overlap,
                entry_par_workers,
                grant.max_pool_bytes,
                loaded_seek_index.as_ref(),
                seek_recorder_opt,
                opts,
                &pool,
                &cancel,
                live_progress,
                files_done_atomic,
                inline_prog.as_mut(),
                &mut ws,
            );
            if let Err(e) = res {
                if let Some(ip) = inline_prog.take() {
                    ip.finish();
                }
                return Err(e);
            }
        }
        if opts.verify_only {
            let q = &plan.global_small_queue;
            for pos in 0..q.len() {
                if cancel.load(Ordering::Relaxed) {
                    if let Some(ip) = inline_prog.take() {
                        ip.finish();
                    }
                    return Err(UnzippyError::runtime("cancelled"));
                }
                prefetch_lfh_run(&plan, q, pos, q.len(), &mut ws);
                let idx = q[pos];
                let res = process_entry(
                    &archive,
                    &plan,
                    &plan.entries[idx],
                    None,
                    None,
                    None,
                    false,
                    0,
                    0,
                    None,
                    None,
                    opts,
                    &pool,
                    &cancel,
                    live_progress,
                    files_done_atomic,
                    inline_prog.as_mut(),
                    &mut ws,
                );
                if let Err(e) = res {
                    if let Some(ip) = inline_prog.take() {
                        ip.finish();
                    }
                    return Err(e);
                }
            }
        } else {
            for (d, q) in plan.dir_queues.iter().enumerate() {
                if q.is_empty() {
                    continue;
                }
                let anchored = match dest_fs.as_ref() {
                    Some(fs) => match fs.open_dir_ref(&plan.dirs, d as u32) {
                        Ok(a) => Some(a),
                        Err(e) => {
                            if let Some(ip) = inline_prog.take() {
                                ip.finish();
                            }
                            return Err(e);
                        }
                    },
                    None => None,
                };
                let dir_h = anchored.as_ref().map(|a| a.raw());
                for pos in 0..q.len() {
                    if cancel.load(Ordering::Relaxed) {
                        if let Some(ip) = inline_prog.take() {
                            ip.finish();
                        }
                        return Err(UnzippyError::runtime("cancelled"));
                    }
                    prefetch_lfh_run(&plan, q, pos, q.len(), &mut ws);
                    let idx = q[pos];
                    let res = process_entry(
                        &archive,
                        &plan,
                        &plan.entries[idx],
                        dest_fs.as_ref(),
                        dir_h,
                        None,
                        base_allow_overlap,
                        0,
                        0,
                        None,
                        None,
                        opts,
                        &pool,
                        &cancel,
                        live_progress,
                        files_done_atomic,
                        inline_prog.as_mut(),
                        &mut ws,
                    );
                    if let Err(e) = res {
                        if let Some(ip) = inline_prog.take() {
                            ip.finish();
                        }
                        return Err(e);
                    }
                }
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
        stats.read_calls = ws.reader.read_calls();
        stats.seek_hint_chunks_verified = ws.seek_hint_chunks_verified;
        stats.seek_hint_rejected = ws.seek_hint_rejected;
        stats.dir_active_peak = usize::from(ws.files_done > 0);
        if ws.par_workers_used > stats.workers_used {
            stats.workers_used = ws.par_workers_used;
        }
    } else {
        let num_dirs = plan.dir_queues.len();
        let large_cursor = AtomicUsize::new(0);
        let global_small_cursor = AtomicUsize::new(0);
        let verify_batch = (plan.global_small_queue.len() / (workers * 2)).clamp(16, 64);
        let next_unclaimed_dir = AtomicUsize::new(0);
        let dir_cursors: Vec<AtomicUsize> = (0..num_dirs).map(|_| AtomicUsize::new(0)).collect();
        // M1.5: `-t` verification writes zero files, so DirBatch / DirOpenGate provide
        // no filesystem lock benefit and would force one worker to drain flat directories.
        let sched_mode = if opts.verify_only {
            SchedMode::Unrestricted
        } else {
            opts.sched_mode
        };
        let open_limit = match sched_mode {
            SchedMode::PerDirOpenLimit(n) => n,
            SchedMode::PerDirActiveCap(_) | SchedMode::DirBatch | SchedMode::Unrestricted => 0,
        };
        let dir_gates: Vec<DirOpenGate> = (0..plan.dirs.len())
            .map(|_| DirOpenGate::new(open_limit))
            .collect();
        let dir_active: Vec<AtomicUsize> = (0..num_dirs).map(|_| AtomicUsize::new(0)).collect();
        let dir_active_peak = AtomicUsize::new(0);
        let dir_active_caps: Vec<usize> = match sched_mode {
            SchedMode::PerDirActiveCap(cap) if cap > 0 => plan
                .dir_queues
                .iter()
                .map(|q| {
                    if q.is_empty() {
                        usize::MAX
                    } else {
                        let sum: u64 = q.iter().map(|&i| plan.entries[i].uncomp_size).sum();
                        let mean = sum / (q.len() as u64);
                        if mean <= SMALL_DIR_MEAN_MAX_BYTES {
                            cap
                        } else {
                            usize::MAX
                        }
                    }
                })
                .collect(),
            _ => vec![usize::MAX; num_dirs],
        };
        let first_err: Mutex<Option<UnzippyError>> = Mutex::new(None);

        let record_err = |err: UnzippyError| {
            let mut slot = first_err.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(err);
            }
            cancel.store(true, Ordering::Relaxed);
        };

        #[derive(Default)]
        struct WorkerOutcome {
            files: usize,
            dirs: usize,
            bytes: u64,
            whole: usize,
            stream: usize,
            read_calls: u64,
            par_workers: usize,
            hint_verified: usize,
            hint_rejected: bool,
        }

        let worker_results: Vec<WorkerOutcome> =
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(workers);
                for worker_id in 0..workers {
                    let archive_ref = &archive;
                    let plan_ref = &plan;
                    let dest_ref = dest_fs.as_ref();
                    let pool_ref = &pool;
                    let cancel_ref = &cancel;
                    let progress_ref = live_progress;
                    let files_done_ref = files_done_atomic;
                    let large_cur_ref = &large_cursor;
                    let global_small_cur_ref = &global_small_cursor;
                    let next_dir_ref = &next_unclaimed_dir;
                    let dir_curs_ref = &dir_cursors;
                    let dir_gates_ref = &dir_gates;
                    let dir_active_ref = &dir_active;
                    let dir_peak_ref = &dir_active_peak;
                    let dir_caps_ref = &dir_active_caps;
                    let err_cb = &record_err;
                    let small_each = mem_plan.small_scratch_each;
                    let eff_sched_mode = sched_mode;
                    let grants_ref = &grant_for_entry;
                    let seek_store_ref = loaded_seek_index.as_ref();
                    let seek_rec_ref = seek_recorder_opt;

                    handles.push(s.spawn(move || {
                        let mut ws = match WorkerState::new(archive_ref, small_each) {
                            Ok(w) => w,
                            Err(e) => {
                                err_cb(e);
                                return WorkerOutcome::default();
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
                            let grant = grants_ref.get(&idx).copied().unwrap_or_default();
                            let entry_par_workers = if grant.par_helpers >= 1 {
                                1 + grant.par_helpers
                            } else {
                                0
                            };
                            let entry_allow_overlap =
                                base_allow_overlap || (dest_ref.is_some() && grant.overlap_writer);
                            let gate = dir_gates_ref.get(entry.parent_dir as usize);
                            if let Err(e) = process_entry(
                                archive_ref,
                                plan_ref,
                                entry,
                                dest_ref,
                                None,
                                gate,
                                entry_allow_overlap,
                                entry_par_workers,
                                grant.max_pool_bytes,
                                seek_store_ref,
                                seek_rec_ref,
                                opts,
                                pool_ref,
                                cancel_ref,
                                progress_ref,
                                files_done_ref,
                                None,
                                &mut ws,
                            ) {
                                err_cb(e);
                                break;
                            }
                        }

                    // Wave 3C: In `-t` verify mode, drain one global LFH-ordered small/dir queue
                    // across all directories for maximum cross-directory multi-LFH coalescing.
                    if opts.verify_only {
                        let q = &plan_ref.global_small_queue;
                        let mut failed_verify = false;
                        loop {
                            if cancel_ref.load(Ordering::Relaxed) {
                                break;
                            }
                            let start_pos =
                                global_small_cur_ref.fetch_add(verify_batch, Ordering::Relaxed);
                            if start_pos >= q.len() {
                                break;
                            }
                            let end_pos = (start_pos + verify_batch).min(q.len());
                            for pos in start_pos..end_pos {
                                if cancel_ref.load(Ordering::Relaxed) {
                                    failed_verify = true;
                                    break;
                                }
                                prefetch_lfh_run(plan_ref, q, pos, end_pos, &mut ws);
                                let entry = &plan_ref.entries[q[pos]];
                                if let Err(e) = process_entry(
                                    archive_ref,
                                    plan_ref,
                                    entry,
                                    None,
                                    None,
                                    None,
                                    false,
                                    0,
                                    0,
                                    None,
                                    None,
                                    opts,
                                    pool_ref,
                                    cancel_ref,
                                    progress_ref,
                                    files_done_ref,
                                    None,
                                    &mut ws,
                                ) {
                                    err_cb(e);
                                    failed_verify = true;
                                    break;
                                }
                            }
                            if failed_verify {
                                break;
                            }
                        }
                        return WorkerOutcome {
                            files: ws.files_done,
                            dirs: ws.dirs_done,
                            bytes: ws.bytes_done,
                            whole: ws.whole_count,
                            stream: ws.stream_count,
                            read_calls: ws.reader.read_calls(),
                            par_workers: ws.par_workers_used,
                            hint_verified: ws.seek_hint_chunks_verified,
                            hint_rejected: ws.seek_hint_rejected,
                        };
                    }

                    // Phase B: Claim unclaimed directories first (high locality, low contention).
                    // Hold one anchored parent directory handle across the directory batch and
                    // claim contiguous 32-entry runs for M3.3 multi-LFH read coalescing.
                    struct DirActiveGuard<'a>(&'a AtomicUsize);
                    impl Drop for DirActiveGuard<'_> {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                    let try_enter_dir = |d: usize| -> Option<DirActiveGuard<'_>> {
                        let cap = dir_caps_ref[d];
                        let active = &dir_active_ref[d];
                        if cap == usize::MAX {
                            let new_val = active.fetch_add(1, Ordering::AcqRel) + 1;
                            dir_peak_ref.fetch_max(new_val, Ordering::Relaxed);
                            return Some(DirActiveGuard(active));
                        }
                        let mut cur = active.load(Ordering::Relaxed);
                        loop {
                            if cur >= cap {
                                return None;
                            }
                            match active.compare_exchange_weak(
                                cur,
                                cur + 1,
                                Ordering::AcqRel,
                                Ordering::Relaxed,
                            ) {
                                Ok(_) => {
                                    dir_peak_ref.fetch_max(cur + 1, Ordering::Relaxed);
                                    return Some(DirActiveGuard(active));
                                }
                                Err(actual) => cur = actual,
                            }
                        }
                    };

                    const CLAIM_BATCH: usize = 32;
                    loop {
                        if cancel_ref.load(Ordering::Relaxed) {
                            break;
                        }
                        let d = next_dir_ref.fetch_add(1, Ordering::Relaxed);
                        if d >= num_dirs {
                            break;
                        }
                        let q = &plan_ref.dir_queues[d];
                        if q.is_empty() {
                            continue;
                        }
                        let Some(_dir_guard) = try_enter_dir(d) else {
                            continue;
                        };
                        let cur = &dir_curs_ref[d];
                        let anchored = match dest_ref {
                            Some(fs) => match fs.open_dir_ref(&plan_ref.dirs, d as u32) {
                                Ok(a) => Some(a),
                                Err(e) => {
                                    err_cb(e);
                                    break;
                                }
                            },
                            None => None,
                        };
                        let dir_h = anchored.as_ref().map(|a| a.raw());
                        let gate = dir_gates_ref.get(d);
                        let mut failed_dir = false;
                        loop {
                            if cancel_ref.load(Ordering::Relaxed) {
                                break;
                            }
                            let start_pos = cur.fetch_add(CLAIM_BATCH, Ordering::Relaxed);
                            if start_pos >= q.len() {
                                break;
                            }
                            let end_pos = (start_pos + CLAIM_BATCH).min(q.len());
                            for pos in start_pos..end_pos {
                                if cancel_ref.load(Ordering::Relaxed) {
                                    break;
                                }
                                prefetch_lfh_run(plan_ref, q, pos, end_pos, &mut ws);
                                let entry = &plan_ref.entries[q[pos]];
                                if let Err(e) = process_entry(
                                    archive_ref,
                                    plan_ref,
                                    entry,
                                    dest_ref,
                                    dir_h,
                                    gate,
                                    base_allow_overlap,
                                    0,
                                    0,
                                    None,
                                    None,
                                    opts,
                                    pool_ref,
                                    cancel_ref,
                                    progress_ref,
                                    files_done_ref,
                                    None,
                                    &mut ws,
                                ) {
                                    err_cb(e);
                                    failed_dir = true;
                                    break;
                                }
                            }
                            if failed_dir {
                                break;
                            }
                        }
                        if failed_dir {
                            break;
                        }
                    }

                    // Phase C: Non-blocking work-stealing across active directories (disabled in DirBatch).
                    // Under `PerDirActiveCap(N)`, skip directories already at their active worker cap
                    // so excess workers steal other directories or exit cleanly without lock thrashing.
                    if eff_sched_mode != SchedMode::DirBatch && num_dirs > 0 {
                        loop {
                            let mut did_work = false;
                            let mut failed_any = false;
                            for offset in 0..num_dirs {
                                if cancel_ref.load(Ordering::Relaxed) {
                                    failed_any = true;
                                    break;
                                }
                                let d = (worker_id + offset) % num_dirs;
                                let q = &plan_ref.dir_queues[d];
                                let cur = &dir_curs_ref[d];
                                if cur.load(Ordering::Relaxed) >= q.len() {
                                    continue;
                                }
                                let Some(_dir_guard) = try_enter_dir(d) else {
                                    continue;
                                };
                                if cur.load(Ordering::Relaxed) >= q.len() {
                                    continue;
                                }
                                let anchored = match dest_ref {
                                    Some(fs) => match fs.open_dir_ref(&plan_ref.dirs, d as u32) {
                                        Ok(a) => Some(a),
                                        Err(e) => {
                                            err_cb(e);
                                            failed_any = true;
                                            break;
                                        }
                                    },
                                    None => None,
                                };
                                let dir_h = anchored.as_ref().map(|a| a.raw());
                                let gate = dir_gates_ref.get(d);
                                let mut failed_dir = false;
                                loop {
                                    if cancel_ref.load(Ordering::Relaxed) {
                                        failed_dir = true;
                                        break;
                                    }
                                    let start_pos = cur.fetch_add(CLAIM_BATCH, Ordering::Relaxed);
                                    if start_pos >= q.len() {
                                        break;
                                    }
                                    did_work = true;
                                    let end_pos = (start_pos + CLAIM_BATCH).min(q.len());
                                    for pos in start_pos..end_pos {
                                        if cancel_ref.load(Ordering::Relaxed) {
                                            failed_dir = true;
                                            break;
                                        }
                                        prefetch_lfh_run(plan_ref, q, pos, end_pos, &mut ws);
                                        let entry = &plan_ref.entries[q[pos]];
                                        if let Err(e) = process_entry(
                                            archive_ref,
                                            plan_ref,
                                            entry,
                                            dest_ref,
                                            dir_h,
                                            gate,
                                            base_allow_overlap,
                                            0,
                                            0,
                                            None,
                                            None,
                                            opts,
                                            pool_ref,
                                            cancel_ref,
                                            progress_ref,
                                            files_done_ref,
                                            None,
                                            &mut ws,
                                        ) {
                                            err_cb(e);
                                            failed_dir = true;
                                            break;
                                        }
                                    }
                                    if failed_dir {
                                        break;
                                    }
                                }
                                if failed_dir {
                                    failed_any = true;
                                    break;
                                }
                            }
                            if failed_any || !did_work {
                                break;
                            }
                        }
                    }

                    WorkerOutcome {
                        files: ws.files_done,
                        dirs: ws.dirs_done,
                        bytes: ws.bytes_done,
                        whole: ws.whole_count,
                        stream: ws.stream_count,
                        read_calls: ws.reader.read_calls(),
                        par_workers: ws.par_workers_used,
                        hint_verified: ws.seek_hint_chunks_verified,
                        hint_rejected: ws.seek_hint_rejected,
                    }
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_default())
                .collect()
        });

        if let Some(err) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(err);
        }
        stats.dir_active_peak = dir_active_peak.load(Ordering::Relaxed);
        for w in worker_results {
            stats.files += w.files;
            stats.dirs_validated += w.dirs;
            stats.bytes += w.bytes;
            stats.whole_buffer_entries += w.whole;
            stats.streaming_entries += w.stream;
            stats.read_calls += w.read_calls;
            stats.seek_hint_chunks_verified += w.hint_verified;
            stats.seek_hint_rejected |= w.hint_rejected;
            if w.par_workers > stats.workers_used {
                stats.workers_used = w.par_workers;
            }
        }
    }

    if can_save_seek_index
        && let Some(seek_path) = opts.seek_index.as_deref()
    {
        let rec = recorded_seek_entries
            .into_inner()
            .unwrap_or_else(|e| e.into_inner());
        if !rec.upserts.is_empty() || !rec.removals.is_empty() {
            let mut store = loaded_seek_index.unwrap_or_default();
            for key in rec.removals {
                store.remove(&key);
            }
            for e in rec.upserts {
                store.upsert(e);
            }
            let live_after = store.live_memory_bytes();
            let max_save_enc = remaining_index_budget
                .saturating_sub(live_after)
                .min(MAX_SIDECAR_BYTES);
            if store.fit_within_limits(max_save_enc) {
                let enc_bytes = store.encoded_size();
                peak_index_bytes = peak_index_bytes.max(
                    plan.planner_bytes
                        .saturating_add(store.live_memory_bytes())
                        .saturating_add(enc_bytes),
                );
                if let Err(e) = store.save_atomic(seek_path) {
                    eprintln!(
                        "unzippy: warning: could not save seek-index '{}': {e}",
                        seek_path.display()
                    );
                }
            } else {
                eprintln!(
                    "unzippy: warning: skipping seek-index save for '{}' (exceeds --max-index-mem or format limit)",
                    seek_path.display()
                );
            }
        }
    }

    stats.peak_pool_retained = pool.peak_retained_bytes();
    stats.peak_index_bytes = peak_index_bytes;
    stats.dos_time_os_calls = crate::zip::dos_time_os_calls().saturating_sub(dos_calls_before);
    stats.final_dest = effective_dest;
    stats.reveal_path = reveal_path;
    stats.elapsed = t0.elapsed();
    prog_state.phase.store(3, Ordering::Relaxed);
    Ok(stats)
}

/// M3.3: Coalesce a bounded contiguous run of neighboring small entries in LFH-offset order
/// into `ws.small_comp` in a single `read_exact_at` syscall (zero extra RAM).
fn prefetch_lfh_run(
    plan: &ExtractionPlan,
    q: &[usize],
    pos: usize,
    end_pos: usize,
    ws: &mut WorkerState,
) {
    const MAX_COALESCE_GAP: u64 = 4096;
    let cap = ws.small_comp.len();
    if cap < 64 {
        return;
    }
    let entry = &plan.entries[q[pos]];
    if entry.comp_size > cap as u64 {
        return;
    }
    let cache_end = ws.lfh_cache_start.saturating_add(ws.lfh_cache_len as u64);
    if ws.lfh_cache_len > 0
        && entry.lfh_offset >= ws.lfh_cache_start
        && entry.next_lfh_offset <= cache_end
    {
        return;
    }

    let run_start = entry.lfh_offset;
    let mut run_end = entry.next_lfh_offset;
    if run_end <= run_start || run_end - run_start > cap as u64 {
        return;
    }
    for &next_idx in &q[pos + 1..end_pos] {
        let ne = &plan.entries[next_idx];
        if ne.lfh_offset < run_end || ne.lfh_offset - run_end > MAX_COALESCE_GAP {
            break;
        }
        if ne.next_lfh_offset < ne.lfh_offset || ne.next_lfh_offset - run_start > cap as u64 {
            break;
        }
        run_end = ne.next_lfh_offset;
    }
    let run_len = (run_end - run_start) as usize;
    if ws
        .reader
        .read_exact_at(run_start, &mut ws.small_comp[..run_len])
        .is_ok()
    {
        ws.lfh_cache_start = run_start;
        ws.lfh_cache_len = run_len;
    } else {
        ws.lfh_cache_len = 0;
    }
}

/// Wave 3B: Reuse mutually exclusive `ws.small_comp` / `ws.small_out` allocations while
/// slicing per OS & codec to keep L1d/L2 hot and avoid Linux lazy-fault bursts.
#[inline]
fn streaming_slice_lens(method: u16, verify_only: bool, buf_len: usize) -> (usize, usize) {
    const STREAM_64K: usize = 64 * 1024;
    let (in_want, out_want) = match method {
        METHOD_ZSTD => (STREAM_64K, STREAM_64K),
        METHOD_STORED => {
            if cfg!(windows) {
                (buf_len, buf_len)
            } else {
                (STREAM_64K, STREAM_64K)
            }
        }
        _ => {
            if cfg!(windows) {
                (buf_len, buf_len)
            } else if verify_only {
                (STREAM_64K, STREAM_64K)
            } else {
                (STREAM_64K, buf_len)
            }
        }
    };
    (in_want.min(buf_len), out_want.min(buf_len))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn process_entry(
    archive: &ArchiveFile,
    plan: &ExtractionPlan,
    entry: &PlannedEntry,
    dest_fs: Option<&DestFs>,
    anchored_dir: Option<RawDirHandle>,
    open_gate: Option<&DirOpenGate>,
    allow_overlap: bool,
    par_workers: usize,
    max_par_pool_bytes: usize,
    seek_store: Option<&SeekIndexStore>,
    seek_recorder: Option<&Mutex<SeekRecorder>>,
    opts: &ExtractOptions,
    pool: &SharedBudgetPool,
    cancel: &AtomicBool,
    live_progress: Option<&AtomicU64>,
    files_done: Option<&AtomicU64>,
    mut inline_prog: Option<&mut InlineProgress>,
    ws: &mut WorkerState,
) -> Result<()> {
    let is_extended = entry.encryption.is_encrypted()
        || !matches!(entry.method, METHOD_STORED | METHOD_DEFLATE | METHOD_ZSTD);
    let pw_bytes = opts.password.as_deref().map(str::as_bytes).unwrap_or(&[]);

    // Explicit directory entry: read-time LFH + empty payload + CRC check (O7/O31).
    if entry.is_dir {
        let cached = if ws.lfh_cache_len > 0 {
            verify_lfh_in_slice(
                &ws.small_comp[..ws.lfh_cache_len],
                ws.lfh_cache_start,
                entry.lfh_offset,
                entry.next_lfh_offset,
                entry.raw_method,
                entry.encryption.is_encrypted(),
                entry.comp_size,
                &entry.display_name,
            )?
        } else {
            None
        };
        let (_lfh, coalesced) = if let Some((lfh, s, e)) = cached {
            (lfh, Some((s, e)))
        } else {
            ws.lfh_cache_len = 0;
            read_and_verify_lfh(
                &ws.reader,
                entry.lfh_offset,
                entry.next_lfh_offset,
                entry.raw_method,
                entry.encryption.is_encrypted(),
                entry.comp_size,
                &entry.display_name,
                Some(&mut ws.small_comp),
            )?
        };
        if is_extended {
            ws.lfh_cache_len = 0;
            stream_extended_entry(
                &ws.reader,
                _lfh.data_offset,
                entry.comp_size,
                0,
                0,
                entry.method,
                entry.flags,
                entry.dos_time,
                entry.encryption,
                pw_bytes,
                opts.max_mem,
                &mut ws.small_out[..16],
                &entry.display_name,
                cancel,
                |_| Ok(()),
            )?;
        } else if entry.method == METHOD_DEFLATE || entry.method == METHOD_ZSTD {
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
    let fits_small = !is_extended
        && entry.comp_size <= ws.small_comp.len() as u64
        && entry.uncomp_size <= ws.small_out.len() as u64
        && entry.uncomp_size <= opts.whole_buffer_cap as u64;

    if fits_small {
        let cached = if ws.lfh_cache_len > 0 {
            verify_lfh_in_slice(
                &ws.small_comp[..ws.lfh_cache_len],
                ws.lfh_cache_start,
                entry.lfh_offset,
                entry.next_lfh_offset,
                entry.raw_method,
                entry.encryption.is_encrypted(),
                entry.comp_size,
                &entry.display_name,
            )?
        } else {
            None
        };
        let (lfh, coalesced) = if let Some((lfh, s, e)) = cached {
            (lfh, Some((s, e)))
        } else {
            ws.lfh_cache_len = 0;
            read_and_verify_lfh(
                &ws.reader,
                entry.lfh_offset,
                entry.next_lfh_offset,
                entry.raw_method,
                entry.encryption.is_encrypted(),
                entry.comp_size,
                &entry.display_name,
                Some(&mut ws.small_comp),
            )?
        };
        let comp_len = entry.comp_size as usize;
        let uncomp_len = entry.uncomp_size as usize;

        let comp_slice: &[u8] = if let Some((start, end)) = coalesced {
            &ws.small_comp[start..end]
        } else {
            ws.lfh_cache_len = 0;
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
            let write_body = |guard: &mut crate::fs::FileGuard| {
                if !out_slice.is_empty() {
                    guard.write_all(out_slice, &entry.display_name)?;
                }
                Ok(())
            };
            if let Some(dir_h) = anchored_dir {
                fs.write_entry_file_in_dir(
                    dir_h,
                    &entry.file_name,
                    entry.uncomp_size,
                    meta,
                    opts.overwrite,
                    opts.restore_times,
                    open_gate,
                    &entry.display_name,
                    write_body,
                )?;
            } else {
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
                    write_body,
                )?;
            }
        }
        ws.whole_count += 1;
        ws.files_done += 1;
        ws.bytes_done += entry.uncomp_size;
        if let Some(p) = live_progress {
            p.fetch_add(entry.uncomp_size, Ordering::Relaxed);
        }
        if let Some(fd) = files_done {
            fd.fetch_add(1, Ordering::Relaxed);
        }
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
        entry.raw_method,
        entry.encryption.is_encrypted(),
        entry.comp_size,
        &entry.display_name,
        None,
    )?;

    // Medium whole-buffer path via SharedBudgetPool (if <= whole_buffer_cap).
    if !is_extended
        && entry.uncomp_size <= opts.whole_buffer_cap as u64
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
            if entry.method == METHOD_DEFLATE {
                ws.dec.decompress_exact_into_vec(
                    &pair.comp,
                    &mut pair.out,
                    uncomp_len,
                    &entry.display_name,
                )?;
            } else {
                pair.out.resize(uncomp_len, 0);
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
            let write_body = |guard: &mut crate::fs::FileGuard| {
                if !out_slice.is_empty() {
                    guard.write_all(out_slice, &entry.display_name)?;
                }
                Ok(())
            };
            if let Some(dir_h) = anchored_dir {
                fs.write_entry_file_in_dir(
                    dir_h,
                    &entry.file_name,
                    entry.uncomp_size,
                    meta,
                    opts.overwrite,
                    opts.restore_times,
                    open_gate,
                    &entry.display_name,
                    write_body,
                )?;
            } else {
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
                    write_body,
                )?;
            }
        }
        ws.whole_count += 1;
        ws.files_done += 1;
        ws.bytes_done += entry.uncomp_size;
        if let Some(p) = live_progress {
            p.fetch_add(entry.uncomp_size, Ordering::Relaxed);
        }
        if let Some(fd) = files_done {
            fd.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(ip) = inline_prog.as_mut() {
            ip.add(entry.uncomp_size);
        }
        return Ok(());
    }

    // Streaming bounded-memory fallback (always used above whole_buffer_cap or when pool is full).
    let entry_key_for_par = if seek_store.is_some() || seek_recorder.is_some() {
        Some(EntryKey {
            data_offset: lfh.data_offset,
            comp_size: entry.comp_size,
            uncomp_size: entry.uncomp_size,
            crc32: entry.crc32,
            name: entry.display_name.clone(),
        })
    } else {
        None
    };
    let entry_seek_hints_for_par = entry_key_for_par
        .as_ref()
        .and_then(|k| seek_store.and_then(|s| s.find(k)))
        .map(|h| h.splits.as_slice());
    let try_par_deflate = !is_extended
        && par_workers >= 2
        && entry.method == METHOD_DEFLATE
        && deflate_entry_par_eligible(
            entry.comp_size,
            entry.uncomp_size,
            entry_seek_hints_for_par.is_some(),
            opts,
        );
    let try_par_stored = !is_extended
        && (opts.verify_only
            || (cfg!(any(windows, target_os = "linux")) && entry.uncomp_size >= POSITIONED_MIN_BYTES))
        && par_workers >= 2
        && entry.method == METHOD_STORED
        && entry.comp_size >= opts.parallel_stored_min_comp;
    let try_par_zstd = !is_extended
        && (opts.verify_only
            || (cfg!(any(windows, target_os = "linux")) && entry.uncomp_size >= POSITIONED_MIN_BYTES))
        && par_workers >= 2
        && entry.method == METHOD_ZSTD
        && entry.comp_size >= 8 * 1024 * 1024;
    if let Some(fs) = dest_fs {
        let meta = FileMeta {
            mtime: entry.mtime,
            creator_os: entry.creator_os,
            external_attrs: entry.external_attrs,
        };
        let mut par_used = 0usize;
        let mut entry_hint_verified = 0usize;
        let mut entry_hint_rejected = false;
        let mut entry_recorded_splits = None;
        let entry_key = entry_key_for_par;
        let entry_seek_hints = entry_seek_hints_for_par;
        let record_seek_max_bytes = seek_recorder
            .map(|r| r.lock().unwrap_or_else(|e| e.into_inner()).remaining_budget())
            .unwrap_or(0);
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
                let mut eff_allow_overlap = allow_overlap;
                if try_par_deflate {
                    let par_max = max_par_pool_bytes.max(MIN_PAR_DEFLATE_POOL_BYTES);
                    if let Some(permit) =
                        pool.try_acquire_permit_range(MIN_PAR_DEFLATE_POOL_BYTES, par_max)
                    {
                        let desired_pos_k = opts
                            .positioned_deflate_writers
                            .min(par_workers.saturating_sub(2))
                            .max(1);
                        let try_pos = opts.positioned_deflate == PositionedDeflateMode::On
                            && entry.uncomp_size >= POSITIONED_MIN_BYTES
                            && par_workers >= 3
                            && opts.positioned_deflate_writers >= 1;
                        if try_pos
                            && let Some(mut sess) = guard.try_begin_positioned(desired_pos_k)
                        {
                            let res = decode_deflate_parallel_positioned(
                                archive,
                                lfh.data_offset,
                                entry.comp_size,
                                entry.uncomp_size,
                                entry.crc32,
                                par_workers,
                                permit.bytes(),
                                entry_seek_hints,
                                record_seek_max_bytes,
                                sess.handles_mut(),
                                &entry.display_name,
                                cancel,
                                live_progress,
                            )?;
                            drop(permit);
                            match res {
                                ParallelDeflateOutcome::Completed {
                                    workers_used,
                                    recorded_splits,
                                    hint_chunks_verified,
                                    hint_rejected,
                                } => {
                                    sess.finish_and_commit(&entry.display_name)?;
                                    par_used = workers_used;
                                    entry_hint_verified = hint_chunks_verified;
                                    entry_hint_rejected = hint_rejected;
                                    entry_recorded_splits = recorded_splits;
                                    return Ok(());
                                }
                                ParallelDeflateOutcome::FallbackToSerial => {
                                    sess.cancel_and_restore_sync(&entry.display_name)?;
                                    if entry_seek_hints.is_some() {
                                        entry_hint_rejected = true;
                                    }
                                    eff_allow_overlap = opts.threads != Some(1);
                                }
                            }
                        } else {
                            let wrote_any = AtomicBool::new(false);
                            let res = decode_deflate_parallel(
                                archive,
                                lfh.data_offset,
                                entry.comp_size,
                                entry.uncomp_size,
                                entry.crc32,
                                par_workers,
                                permit.bytes(),
                                false,
                                entry_seek_hints,
                                record_seek_max_bytes,
                                &entry.display_name,
                                cancel,
                                live_progress,
                                |chunk| {
                                    wrote_any.store(true, Ordering::Relaxed);
                                    guard.write_all(chunk, &entry.display_name)
                                },
                            )?;
                            drop(permit);
                            match res {
                                ParallelDeflateOutcome::Completed {
                                    workers_used,
                                    recorded_splits,
                                    hint_chunks_verified,
                                    hint_rejected,
                                } => {
                                    par_used = workers_used;
                                    entry_hint_verified = hint_chunks_verified;
                                    entry_hint_rejected = hint_rejected;
                                    entry_recorded_splits = recorded_splits;
                                    return Ok(());
                                }
                                ParallelDeflateOutcome::FallbackToSerial
                                    if !wrote_any.load(Ordering::Relaxed) =>
                                {
                                    if entry_seek_hints.is_some() {
                                        entry_hint_rejected = true;
                                    }
                                    eff_allow_overlap = opts.threads != Some(1);
                                }
                                ParallelDeflateOutcome::FallbackToSerial => {
                                    return Err(UnzippyError::runtime_entry(
                                        &entry.display_name,
                                        "parallel DEFLATE fell back after emitting bytes",
                                    ));
                                }
                            }
                        }
                    } else {
                        eff_allow_overlap = opts.threads != Some(1);
                    }
                }
                if try_par_stored {
                    if let Some(permit) = pool.try_acquire_permit_range(
                        2 * 1024 * 1024,
                        max_par_pool_bytes.max(16 * 1024 * 1024),
                    )
                        && let Some(mut pos_session) =
                            guard.try_begin_positioned(par_workers.min(POSITIONED_WRITER_HANDLES))
                    {
                        let res = decode_stored_parallel_positioned(
                            archive,
                            lfh.data_offset,
                            entry.comp_size,
                            entry.crc32,
                            par_workers,
                            permit.bytes(),
                            pos_session.handles_mut(),
                            &entry.display_name,
                            cancel,
                            live_progress,
                        )?;
                        drop(permit);
                        match res {
                            ParallelCodecOutcome::Completed { workers_used } => {
                                pos_session.finish_and_commit(&entry.display_name)?;
                                par_used = workers_used;
                                return Ok(());
                            }
                            ParallelCodecOutcome::FallbackToSerial => {
                                pos_session.cancel_and_restore_sync(&entry.display_name)?;
                            }
                        }
                    }
                    eff_allow_overlap = opts.threads != Some(1);
                }
                if try_par_zstd {
                    if let Some(permit) = pool.try_acquire_permit_range(
                        8 * 1024 * 1024,
                        max_par_pool_bytes.max(32 * 1024 * 1024),
                    )
                        && let Some(mut pos_session) =
                            guard.try_begin_positioned(par_workers.min(POSITIONED_WRITER_HANDLES))
                    {
                        let res = decode_zstd_multiframe_parallel_positioned(
                            archive,
                            lfh.data_offset,
                            entry.comp_size,
                            entry.uncomp_size,
                            entry.crc32,
                            par_workers,
                            permit.bytes(),
                            pos_session.handles_mut(),
                            &entry.display_name,
                            cancel,
                            live_progress,
                        )?;
                        drop(permit);
                        match res {
                            ParallelCodecOutcome::Completed { workers_used } => {
                                pos_session.finish_and_commit(&entry.display_name)?;
                                par_used = workers_used;
                                return Ok(());
                            }
                            ParallelCodecOutcome::FallbackToSerial => {
                                pos_session.cancel_and_restore_sync(&entry.display_name)?;
                            }
                        }
                    }
                    eff_allow_overlap = opts.threads != Some(1);
                }
                let overlap = if !is_extended
                    && eff_allow_overlap
                    && entry.uncomp_size >= OVERLAP_MIN_ENTRY_BYTES
                {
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
                // Wave 3B: Streaming paths reuse `ws.small_comp` / `ws.small_out` (sliced per OS
                // & codec); unconditionally invalidate any coalesced LFH cache.
                ws.lfh_cache_len = 0;
                let (sin_len, sout_len) = streaming_slice_lens(
                    entry.method,
                    false,
                    ws.small_comp.len().min(ws.small_out.len()),
                );
                if is_extended {
                    stream_extended_entry(
                        &ws.reader,
                        lfh.data_offset,
                        entry.comp_size,
                        entry.uncomp_size,
                        entry.crc32,
                        entry.method,
                        entry.flags,
                        entry.dos_time,
                        entry.encryption,
                        pw_bytes,
                        opts.max_mem,
                        &mut ws.small_out[..sout_len.min(64 * 1024)],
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
                } else if let Some(mut ov) = overlap {
                    let chunks = std::mem::take(&mut ov.chunks);
                    match entry.method {
                        METHOD_DEFLATE => stream_deflate_entry_overlapped(
                            &ws.reader,
                            lfh.data_offset,
                            entry.comp_size,
                            entry.uncomp_size,
                            entry.crc32,
                            &mut ws.small_comp[..sin_len],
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
                                &mut ws.small_comp[..sin_len],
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
                            &mut ws.small_comp[..sin_len],
                            &mut ws.small_out[..sout_len],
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
                            &mut ws.small_out[..sout_len],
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
                                &mut ws.small_comp[..sin_len],
                                &mut ws.small_out[..sout_len],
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
        ws.seek_hint_chunks_verified += entry_hint_verified;
        ws.seek_hint_rejected |= entry_hint_rejected;
        if let (Some(rec), Some(key)) = (seek_recorder, entry_key) {
            if let Some(splits) = entry_recorded_splits {
                rec.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_upsert(EntrySeekHints { key, splits });
            } else if entry_hint_rejected {
                rec.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_removal(key);
            }
        }
    } else {
        let mut par_done = false;
        if try_par_deflate {
            let par_max = max_par_pool_bytes.max(MIN_PAR_DEFLATE_POOL_BYTES);
            if let Some(permit) =
                pool.try_acquire_permit_range(MIN_PAR_DEFLATE_POOL_BYTES, par_max)
            {
                let entry_key = entry_key_for_par;
                let entry_seek_hints = entry_seek_hints_for_par;
                let record_seek_max_bytes = seek_recorder
                    .map(|r| r.lock().unwrap_or_else(|e| e.into_inner()).remaining_budget())
                    .unwrap_or(0);
                let res = decode_deflate_parallel(
                    archive,
                    lfh.data_offset,
                    entry.comp_size,
                    entry.uncomp_size,
                    entry.crc32,
                    par_workers,
                    permit.bytes(),
                    true,
                    entry_seek_hints,
                    record_seek_max_bytes,
                    &entry.display_name,
                    cancel,
                    live_progress,
                    |_| Ok(()),
                )?;
                drop(permit);
                match res {
                    ParallelDeflateOutcome::Completed {
                        workers_used,
                        recorded_splits,
                        hint_chunks_verified,
                        hint_rejected,
                    } => {
                        if workers_used > ws.par_workers_used {
                            ws.par_workers_used = workers_used;
                        }
                        ws.seek_hint_chunks_verified += hint_chunks_verified;
                        ws.seek_hint_rejected |= hint_rejected;
                        if let (Some(rec), Some(key)) = (seek_recorder, entry_key) {
                            if let Some(splits) = recorded_splits {
                                rec.lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push_upsert(EntrySeekHints { key, splits });
                            } else if hint_rejected {
                                rec.lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push_removal(key);
                            }
                        }
                        par_done = true;
                    }
                    ParallelDeflateOutcome::FallbackToSerial => {
                        if entry_seek_hints.is_some() {
                            ws.seek_hint_rejected = true;
                            if let (Some(rec), Some(key)) = (seek_recorder, entry_key) {
                                rec.lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .push_removal(key);
                            }
                        }
                    }
                }
            }
        }
        if !par_done && try_par_stored {
            let stored_max = (par_workers.saturating_mul(1024 * 1024))
                .min(max_par_pool_bytes)
                .max(2 * 1024 * 1024);
            if let Some(permit) = pool.try_acquire_permit_range(2 * 1024 * 1024, stored_max) {
                let res = decode_stored_parallel(
                    archive,
                    lfh.data_offset,
                    entry.comp_size,
                    entry.crc32,
                    par_workers,
                    permit.bytes(),
                    true,
                    &entry.display_name,
                    cancel,
                    None,
                    |_| Ok(()),
                )?;
                drop(permit);
                if let ParallelCodecOutcome::Completed { workers_used } = res {
                    if workers_used > ws.par_workers_used {
                        ws.par_workers_used = workers_used;
                    }
                    if let Some(p) = live_progress {
                        p.fetch_add(entry.uncomp_size, Ordering::Relaxed);
                    }
                    par_done = true;
                }
            }
        }
        if !par_done
            && try_par_zstd
            && let Some(permit) = pool.try_acquire_permit_range(
                8 * 1024 * 1024,
                max_par_pool_bytes.max(8 * 1024 * 1024),
            )
        {
            let res = decode_zstd_multiframe_parallel(
                archive,
                lfh.data_offset,
                entry.comp_size,
                entry.uncomp_size,
                entry.crc32,
                par_workers,
                permit.bytes(),
                true,
                &entry.display_name,
                cancel,
                |_| Ok(()),
            )?;
            drop(permit);
            if let ParallelCodecOutcome::Completed { workers_used } = res {
                if workers_used > ws.par_workers_used {
                    ws.par_workers_used = workers_used;
                }
                if let Some(p) = live_progress {
                    p.fetch_add(entry.uncomp_size, Ordering::Relaxed);
                }
                par_done = true;
            }
        }
        if !par_done {
            // Wave 3B: Streaming reuse invalidates any coalesced LFH cache slice.
            ws.lfh_cache_len = 0;
            let (sin_len, sout_len) = streaming_slice_lens(
                entry.method,
                true,
                ws.small_comp.len().min(ws.small_out.len()),
            );
            if is_extended {
                stream_extended_entry(
                    &ws.reader,
                    lfh.data_offset,
                    entry.comp_size,
                    entry.uncomp_size,
                    entry.crc32,
                    entry.method,
                    entry.flags,
                    entry.dos_time,
                    entry.encryption,
                    pw_bytes,
                    opts.max_mem,
                    &mut ws.small_out[..sout_len.min(64 * 1024)],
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
                )?;
            } else {
                match entry.method {
                METHOD_DEFLATE => stream_deflate_entry(
                    &ws.reader,
                    lfh.data_offset,
                    entry.comp_size,
                    entry.uncomp_size,
                    entry.crc32,
                    &mut ws.small_comp[..sin_len],
                    &mut ws.small_out[..sout_len],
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
                    &mut ws.small_out[..sout_len],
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
                        &mut ws.small_comp[..sin_len],
                        &mut ws.small_out[..sout_len],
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
    }
    ws.stream_count += 1;
    ws.files_done += 1;
    ws.bytes_done += entry.uncomp_size;
    if let Some(fd) = files_done {
        fd.fetch_add(1, Ordering::Relaxed);
    }
    Ok(())
}

fn deflate_entry_par_eligible(
    comp_size: u64,
    uncomp_size: u64,
    has_seek_hints: bool,
    opts: &ExtractOptions,
) -> bool {
    if !opts.parallel_deflate || comp_size < opts.parallel_deflate_min_comp {
        return false;
    }
    let eff_max_ratio = if opts.verify_only || has_seek_hints {
        opts.parallel_deflate_verify_max_ratio
    } else {
        opts.parallel_deflate_max_ratio
    };
    if uncomp_size > comp_size.saturating_mul(eff_max_ratio) {
        return false;
    }
    // Wave 1D: Unhinted high-ratio Deflate (> parallel_deflate_max_ratio, e.g. 16x..64x in -t)
    // spends ~10x CPU resolving markers, so retain the 32 MiB floor for unhinted high-ratio
    // entries at the default threshold while still honoring explicit overrides.
    let is_unhinted_high_ratio =
        !has_seek_hints && uncomp_size > comp_size.saturating_mul(opts.parallel_deflate_max_ratio);
    !(is_unhinted_high_ratio
        && opts.parallel_deflate_min_comp == DEFAULT_PARALLEL_DEFLATE_MIN_COMP
        && comp_size < DEFAULT_PARALLEL_DEFLATE_HIGH_RATIO_MIN_COMP)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_par(comp_mib: u64, uncomp_mib: u64) -> LargeCandidate {
        LargeCandidate {
            comp_size: comp_mib * 1024 * 1024,
            uncomp_size: uncomp_mib * 1024 * 1024,
            par_eligible: true,
            streaming_eligible: uncomp_mib > 16,
        }
    }

    fn mk_inelig(comp_mib: u64, uncomp_mib: u64) -> LargeCandidate {
        LargeCandidate {
            comp_size: comp_mib * 1024 * 1024,
            uncomp_size: uncomp_mib * 1024 * 1024,
            par_eligible: false,
            streaming_eligible: uncomp_mib > 16,
        }
    }

    #[test]
    fn launch_plan_matches_all_m14_scenarios() {
        let pool = 500 * 1024 * 1024;
        // 1 huge + 1 tiny sidecar on W = 8 -> H = 7 (wave_workers = 8).
        let p = compute_launch_plan(8, pool, 0, true, 1, 0, 1, 90, &[mk_par(5300, 5400)]);
        assert_eq!(p.grants[0].par_helpers, 7);
        assert_eq!(p.reserved_total, 8);

        // Bounds guard: W = 2 with 63 vs 64 tiny neighbors (no clamp panic).
        let p63 = compute_launch_plan(2, pool, 0, true, 1, 0, 63, 6300, &[mk_par(79, 512)]);
        assert_eq!(p63.grants[0].par_helpers, 1);
        let p64 = compute_launch_plan(2, pool, 0, true, 1, 0, 64, 6400, &[mk_par(79, 512)]);
        assert_eq!(p64.grants[0].par_helpers, 0);
        assert_eq!(p64.other_outer, 1);
        assert_eq!(p64.small_outer, 1);

        // Mixed dominant codecs at W = 8 (both orders), writer_cost = 0 and 1.
        let a = mk_par(128, 128);
        let b = mk_inelig(15, 512);
        for pair in [[a, b], [b, a]] {
            let p0 = compute_launch_plan(8, pool, 0, false, 1, 0, 0, 0, &pair);
            assert!(p0.reserved_total <= 8);
            let p1 = compute_launch_plan(8, pool, 0, false, 2, 1, 0, 0, &pair);
            assert!(p1.reserved_total <= 8);
        }

        // huge-plus-many: 1 x ~79 MiB + 40 x 5 MiB (~6.5x = 31 MiB total comp) on W = 16 -> H = 10.
        let mut hpm = vec![mk_par(79, 512)];
        hpm.extend((0..40).map(|_| mk_inelig(1, 5)));
        let ph = compute_launch_plan(16, pool, 64 * 1024 * 1024, false, 1, 0, 0, 0, &hpm);
        assert_eq!(ph.grants[0].par_helpers, 10);
        assert_eq!(ph.other_outer, 5);

        // three-large-plus-20k-small: 3 x 5 MiB + 20k small on W = 16 -> 0 reserved, 3 + 13 = 16.
        let tl = vec![mk_inelig(1, 5); 3];
        let pt = compute_launch_plan(16, pool, 64 * 1024 * 1024, false, 1, 0, 20_000, 10_000_000, &tl);
        assert_eq!(pt.reserved_total, 0);
        assert_eq!(pt.other_outer, 3);
        assert_eq!(pt.small_outer, 13);

        // equal-huge-plus-sidecars: 5 + 5 on W = 8 -> 3 entries at H = 1.
        let eq5 = vec![mk_par(64, 128); 5];
        let pe = compute_launch_plan(8, pool, 0, true, 1, 0, 5, 500, &eq5);
        assert_eq!(pe.grants.iter().filter(|g| g.par_helpers == 1).count(), 3);
        assert_eq!(pe.other_outer, 5);

        // 16 equal on W = 16 -> all serial.
        let eq16 = vec![mk_par(64, 128); 16];
        let p16 = compute_launch_plan(16, pool, 0, true, 1, 0, 0, 0, &eq16);
        assert!(p16.grants.iter().all(|g| g.par_helpers == 0));

        // 8 equal on W = 16 -> all 8 at H = 1.
        let eq8 = vec![mk_par(64, 128); 8];
        let p8 = compute_launch_plan(16, pool, 0, true, 1, 0, 0, 0, &eq8);
        assert!(p8.grants.iter().all(|g| g.par_helpers == 1));
        assert_eq!(p8.reserved_total, 16);

        // 9 small files, no large files on W = 16 -> 0 other_outer, 9 small_outer.
        let ps = compute_launch_plan(16, pool, 0, true, 1, 0, 9, 9000, &[]);
        assert_eq!(ps.other_outer, 0);
        assert_eq!(ps.small_outer, 9);

        // 5 stored large on W = 8 -> Step 3b single bounded pass grants overlap writers.
        let st5 = vec![mk_inelig(200, 200); 5];
        let pst = compute_launch_plan(8, pool, 0, false, 1, 0, 0, 0, &st5);
        assert_eq!(pst.other_outer, 5);
        assert!(pst.grants.iter().all(|g| g.overlap_writer));
    }

    #[test]
    fn wave1d_deflate_and_stored_thresholds_stay_decoupled_and_guard_high_ratio() {
        let mut opts = ExtractOptions::default();
        assert_eq!(opts.parallel_deflate_min_comp, 8 * 1024 * 1024);
        assert_eq!(opts.parallel_stored_min_comp, 32 * 1024 * 1024);

        const MIB: u64 = 1024 * 1024;
        // Normal-ratio (~2.5x) entries parallelize from 8 MiB compressed up in both modes.
        assert!(!deflate_entry_par_eligible(5 * MIB, 12 * MIB, false, &opts));
        assert!(deflate_entry_par_eligible(10 * MIB, 25 * MIB, false, &opts));
        assert!(deflate_entry_par_eligible(20 * MIB, 50 * MIB, false, &opts));

        // Unhinted high-ratio (34x, e.g. huge-plus-many 15 MiB -> 512 MiB) stays serial below 32 MiB
        // even in `-t`, while >= 32 MiB high-ratio (e.g. single-huge 48 MiB -> 1 GiB) still runs parallel.
        opts.verify_only = true;
        assert!(!deflate_entry_par_eligible(15 * MIB, 512 * MIB, false, &opts));
        assert!(deflate_entry_par_eligible(48 * MIB, 1024 * MIB, false, &opts));
        // Hinted high-ratio entries skip marker decoding and remain eligible from 8 MiB.
        assert!(deflate_entry_par_eligible(15 * MIB, 512 * MIB, true, &opts));
    }
}
