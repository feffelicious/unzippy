use std::borrow::Cow;
use std::collections::HashMap;
use std::time::SystemTime;

use crate::crypto::Encryption;
use crate::error::{Result, UnzippyError};
use crate::zip::{
    ArchiveIndex, CREATOR_MACOS, CREATOR_UNIX, DosTimeCache, FLAG_CD_ENCRYPTED, FLAG_ENCRYPTED,
    FLAG_STRONG_ENCRYPT, METHOD_BZIP2, METHOD_DEFLATE, METHOD_DEFLATE64, METHOD_LZMA,
    METHOD_STORED, METHOD_WINZIP_AES, METHOD_ZSTD,
};

pub const MAX_COMPONENT_LEN: usize = 255;
pub const MAX_NORMALIZED_PATH_BYTES: usize = 4096;
pub const DEFAULT_MAX_DEPTH: usize = 128;
pub const DEFAULT_MAX_DIRS: usize = 262_144;
pub const LARGE_ENTRY_THRESHOLD: u64 = 4 * 1024 * 1024;
/// In `-t` verify mode (`global_small_queue`), route medium entries (`> 256 KiB`) into the
/// LPT-sorted `large_queue` so clustered medium files never create a batch tail straggler,
/// while pure small files (`<= 256 KiB`) coalesce maximally across directories.
pub const VERIFY_LARGE_ENTRY_THRESHOLD: u64 = 256 * 1024;

#[derive(Debug, Clone)]
pub struct PlanLimits {
    pub max_index_mem: usize,
    pub max_depth: usize,
    pub max_dirs: usize,
    pub max_output: Option<u64>,
    /// Whether file DOS timestamps must be converted to local `SystemTime` (false in `-t` / `--no-times`).
    pub resolve_times: bool,
    /// Wave 3C: When verifying (`-t`), build one global LFH-ordered small-entry queue across
    /// directories instead of per-directory queues (retaining `large_queue` LPT scheduling).
    pub verify_only: bool,
}

/// Compact directory trie node: NEVER stores full concatenated path strings.
#[derive(Debug, Clone)]
pub struct DirNode {
    pub parent: u32, // u32::MAX for children of root; index 0 is root ("")
    pub name: String,
    pub depth: u16,
}

#[derive(Debug, Clone)]
pub struct PlannedEntry {
    pub index_pos: usize,
    pub display_name: String,
    pub parent_dir: u32,
    pub file_name: String, // empty for explicit directory entries
    pub is_dir: bool,
    pub is_root_marker: bool,
    pub method: u16,
    /// Raw compression method recorded in CD/LFH (99 for WinZip AES, else same as `method`).
    pub raw_method: u16,
    pub flags: u16,
    pub dos_time: u16,
    pub encryption: Encryption,
    pub crc32: u32,
    pub comp_size: u64,
    pub uncomp_size: u64,
    pub lfh_offset: u64,
    pub next_lfh_offset: u64,
    pub creator_os: u8,
    pub external_attrs: u32,
    pub mtime: Option<SystemTime>,
}

pub struct ExtractionPlan {
    /// Deduplicated directories in depth order. `dirs[0]` is the root sentinel (`""`).
    pub dirs: Vec<DirNode>,
    /// All planned entries (files + explicit directories needing read-time LFH validation).
    pub entries: Vec<PlannedEntry>,
    /// Indices into `entries` for large files (> 4 MiB), sorted descending by `uncomp_size`.
    pub large_queue: Vec<usize>,
    /// Per-directory queues (`dir_queues[dir_id]`), ordered by `lfh_offset` (extract mode).
    pub dir_queues: Vec<Vec<usize>>,
    /// Global LFH-ordered small/dir queue populated only in `-t` verify mode (Wave 3C).
    pub global_small_queue: Vec<usize>,
    pub verify_only: bool,
    pub has_encrypted_entries: bool,
    pub total_files: usize,
    pub total_uncomp_bytes: u64,
    pub planner_bytes: usize,
}

impl ExtractionPlan {
    pub fn small_entry_count(&self) -> usize {
        if self.verify_only {
            self.global_small_queue.len()
        } else {
            self.dir_queues.iter().map(|q| q.len()).sum()
        }
    }

    pub fn small_entry_bytes(&self) -> u64 {
        if self.verify_only {
            self.global_small_queue
                .iter()
                .map(|&i| self.entries[i].uncomp_size)
                .sum()
        } else {
            self.dir_queues
                .iter()
                .flat_map(|q| q.iter())
                .map(|&i| self.entries[i].uncomp_size)
                .sum()
        }
    }

    /// Returns `Some(name)` when every non-directory entry sits inside a single top-level
    /// directory (and no loose files sit at root), so `--smart-dest` can avoid `foo/foo/`.
    pub fn single_top_level_dir(&self) -> Option<&str> {
        if self.entries.iter().any(|e| !e.is_dir && e.parent_dir == 0) {
            return None;
        }
        let mut only_name: Option<&str> = None;
        for d in self.dirs.iter().skip(1) {
            if d.parent == 0 {
                if only_name.is_some() {
                    return None;
                }
                only_name = Some(d.name.as_str());
            }
        }
        only_name
    }
}

struct BudgetTracker {
    used: usize,
    limit: usize,
}

impl BudgetTracker {
    fn new(already_used: usize, limit: usize) -> Result<Self> {
        if already_used > limit {
            return Err(UnzippyError::rejected(format!(
                "index/planner memory {already_used} exceeds --max-index-mem {limit}"
            )));
        }
        Ok(Self {
            used: already_used,
            limit,
        })
    }

    fn charge(&mut self, bytes: usize) -> Result<()> {
        let next = self.used.checked_add(bytes).ok_or_else(|| {
            UnzippyError::rejected("index/planner memory accounting overflow")
        })?;
        if next > self.limit {
            return Err(UnzippyError::rejected(format!(
                "ZIP index + plan requires at least {next} bytes, exceeding --max-index-mem {}; pass a larger --max-index-mem",
                self.limit
            )));
        }
        self.used = next;
        Ok(())
    }
}

pub fn build_plan(index: &ArchiveIndex, limits: &PlanLimits) -> Result<ExtractionPlan> {
    let mut budget = BudgetTracker::new(index.bytes_used, limits.max_index_mem)?;

    // dirs[0] is the destination root sentinel.
    let mut dirs = vec![DirNode {
        parent: u32::MAX,
        name: String::new(),
        depth: 0,
    }];
    // Map (parent_dir_id, os_collision_key) -> (dir_id, is_dir_or_file).
    // true = directory, false = file.
    let mut node_kind: HashMap<(u32, String), (Option<u32>, bool)> = HashMap::new();
    let mut entries: Vec<PlannedEntry> = Vec::new();
    entries.try_reserve(index.entries.len()).map_err(|_| {
        UnzippyError::rejected(format!(
            "failed to allocate planned entries table (--max-index-mem {})",
            limits.max_index_mem
        ))
    })?;
    budget.charge(index.entries.len().saturating_mul(std::mem::size_of::<PlannedEntry>()))?;

    let mut total_files = 0usize;
    let mut total_uncomp_bytes = 0u64;
    let mut root_marker_seen = false;
    let mut has_encrypted_entries = false;
    let mut dos_time_cache = DosTimeCache::new(DosTimeCache::DEFAULT_MAX_ENTRIES);
    // Reusable scratch across entries (Wave 1E): avoids per-entry Vec/String churn while
    // retaining randomized HashMap hashing on `node_kind`.
    let mut comp_spans: Vec<(usize, usize)> = Vec::with_capacity(16);
    let mut last_dir_comps: Vec<String> = Vec::with_capacity(16);
    let mut last_parent_id: u32 = 0;

    for (entry_idx, raw) in index.entries.iter().enumerate() {
        let name = crate::zip::decode_entry_name_cow(index.name_bytes(raw), raw.flags)?;
        let display: &str = name.as_ref();

        // Reject strong / central-directory encryption upfront (ZipCrypto & WinZip AES supported).
        if (raw.flags & (FLAG_STRONG_ENCRYPT | FLAG_CD_ENCRYPTED)) != 0 {
            return Err(UnzippyError::rejected_entry(
                display,
                "strong/central-directory encryption is not supported",
            ));
        }

        let (encryption, eff_method) = if (raw.flags & FLAG_ENCRYPTED) != 0 {
            has_encrypted_entries = true;
            if raw.method == METHOD_WINZIP_AES {
                let ae = raw.aes_extra.ok_or_else(|| {
                    UnzippyError::rejected_entry(
                        display,
                        "WinZip AES entry missing 0x9901 extra field",
                    )
                })?;
                (
                    Encryption::WinZipAes {
                        version: ae.version,
                        strength: ae.strength,
                    },
                    ae.actual_method,
                )
            } else {
                (Encryption::ZipCrypto, raw.method)
            }
        } else {
            if raw.method == METHOD_WINZIP_AES {
                return Err(UnzippyError::rejected_entry(
                    display,
                    "method 99 (WinZip AES) entry is missing encryption flag",
                ));
            }
            (Encryption::None, raw.method)
        };

        let enc_overhead = encryption.overhead_bytes().ok_or_else(|| {
            UnzippyError::rejected_entry(display, "unsupported AES encryption strength")
        })?;
        if raw.comp_size < enc_overhead {
            return Err(UnzippyError::rejected_entry(
                display,
                "encrypted entry compressed size smaller than encryption framing",
            ));
        }
        let payload_comp_size = raw.comp_size - enc_overhead;

        // Check compression method upfront.
        if !matches!(
            eff_method,
            METHOD_STORED
                | METHOD_DEFLATE
                | METHOD_DEFLATE64
                | METHOD_BZIP2
                | METHOD_LZMA
                | METHOD_ZSTD
        ) {
            return Err(UnzippyError::rejected_entry(
                display,
                format!("unsupported compression method {eff_method}"),
            ));
        }

        // Check Unix special modes ONLY when creator_os is Unix (3) or macOS (19) (O6).
        let is_unix_creator = raw.creator_os == CREATOR_UNIX || raw.creator_os == CREATOR_MACOS;
        let unix_mode = if is_unix_creator {
            (raw.external_attrs >> 16) as u16
        } else {
            0
        };
        let unix_ftype = unix_mode & 0o170000;
        if is_unix_creator && unix_ftype != 0 && unix_ftype != 0o100000 && unix_ftype != 0o040000 {
            return Err(UnzippyError::rejected_entry(
                display,
                format!("special filesystem entry (mode {unix_mode:#o}) is not supported"),
            ));
        }

        // Normalize separators FIRST and classify directory BEFORE dropping `.` / duplicates (O22/O36).
        let converted: Cow<'_, str> = if display.as_bytes().contains(&b'\\') {
            Cow::Owned(display.replace('\\', "/"))
        } else {
            Cow::Borrowed(display)
        };
        if converted.as_bytes().contains(&0) {
            return Err(UnzippyError::rejected_entry(
                display,
                "entry path contains embedded NUL byte",
            ));
        }
        let trailing_slash = converted.ends_with('/');
        let has_dir_attr = raw.uncomp_size == 0
            && ((is_unix_creator && unix_ftype == 0o040000)
                || ((raw.external_attrs & 0x10) != 0));
        let is_dir = trailing_slash || has_dir_attr;

        // Validate sizes and zip-bomb bounds per entry type.
        if is_dir {
            if raw.uncomp_size != 0 || raw.crc32 != 0 {
                return Err(UnzippyError::rejected_entry(
                    display,
                    "directory entry has non-zero uncompressed size or CRC-32",
                ));
            }
            if (eff_method == METHOD_STORED && payload_comp_size != 0)
                || (eff_method == METHOD_DEFLATE && payload_comp_size < 2)
                || (eff_method == METHOD_DEFLATE64 && payload_comp_size < 2)
                || (eff_method == METHOD_BZIP2 && payload_comp_size < 14)
                || (eff_method == METHOD_LZMA && payload_comp_size < 9)
                || (eff_method == METHOD_ZSTD && payload_comp_size < 4)
            {
                return Err(UnzippyError::rejected_entry(
                    display,
                    "directory entry has invalid compressed size",
                ));
            }
        } else {
            match eff_method {
                METHOD_STORED => {
                    if payload_comp_size != raw.uncomp_size {
                        return Err(UnzippyError::rejected_entry(
                            display,
                            "Stored entry compressed size differs from uncompressed size",
                        ));
                    }
                }
                METHOD_DEFLATE => {
                    if payload_comp_size < 2 {
                        return Err(UnzippyError::rejected_entry(
                            display,
                            "Deflate entry compressed size < 2 bytes",
                        ));
                    }
                    if raw.uncomp_size > payload_comp_size.saturating_mul(1032) {
                        return Err(UnzippyError::rejected_entry(
                            display,
                            "Deflate entry exceeds theoretical 1032:1 compression limit",
                        ));
                    }
                }
                METHOD_DEFLATE64 => {
                    if payload_comp_size < 2 {
                        return Err(UnzippyError::rejected_entry(
                            display,
                            "Deflate64 entry compressed size < 2 bytes",
                        ));
                    }
                    if raw.uncomp_size > payload_comp_size.saturating_mul(2048) {
                        return Err(UnzippyError::rejected_entry(
                            display,
                            "Deflate64 entry exceeds safe compression ratio limit",
                        ));
                    }
                }
                METHOD_BZIP2 => {
                    if payload_comp_size < 14 {
                        return Err(UnzippyError::rejected_entry(
                            display,
                            "BZip2 entry compressed size < 14 bytes",
                        ));
                    }
                }
                METHOD_LZMA => {
                    if payload_comp_size < 9 {
                        return Err(UnzippyError::rejected_entry(
                            display,
                            "LZMA entry compressed size < 9 bytes",
                        ));
                    }
                }
                METHOD_ZSTD => {
                    if payload_comp_size < 4 {
                        return Err(UnzippyError::rejected_entry(
                            display,
                            "Zstd entry compressed size < 4 bytes",
                        ));
                    }
                    // Note: Zstd RLE blocks can legitimately exceed 1032:1 on sparse/zero data,
                    // so Deflate's mathematical 1032:1 cap is not applied here. Runtime streaming
                    // enforces exact `total_out == uncomp_size`, and `--max-output` bounds total output.
                }
                _ => unreachable!(),
            }
            total_uncomp_bytes = total_uncomp_bytes
                .checked_add(raw.uncomp_size)
                .ok_or_else(|| UnzippyError::rejected("total uncompressed size overflow"))?;
            if let Some(max_out) = limits.max_output
                && total_uncomp_bytes > max_out
            {
                return Err(UnzippyError::rejected(format!(
                    "archive uncompressed size exceeds --max-output {max_out}"
                )));
            }
            total_files += 1;
        }

        // Validate path safety and normalize components into reusable `comp_spans`.
        let (parent_id, file_name, is_root_marker) = {
            comp_spans.clear();
            let conv_str = converted.as_ref();
            validate_and_split_path(conv_str, display, limits.max_depth, &mut comp_spans)?;
            if comp_spans.is_empty() {
                if is_dir {
                    // Root directory marker (`./`, `././`): deduplicate, keep LFH validation (O22/O36).
                    if !root_marker_seen {
                        root_marker_seen = true;
                    }
                    (0u32, String::new(), true)
                } else {
                    return Err(UnzippyError::rejected_entry(
                        display,
                        "entry path normalizes to empty filename",
                    ));
                }
            } else {
                // Walk/insert into compact `(parent_dir_id, component)` trie, fast-pathing
                // consecutive entries sharing the exact same parent directory components.
                let dir_end = if is_dir { comp_spans.len() } else { comp_spans.len() - 1 };
                let mut parent_id = 0u32;
                let dir_cache_hit = dir_end > 0
                    && dir_end == last_dir_comps.len()
                    && comp_spans[..dir_end]
                        .iter()
                        .zip(last_dir_comps.iter())
                        .all(|(&(s, e), b)| &conv_str[s..e] == b.as_str());
                if dir_cache_hit {
                    parent_id = last_parent_id;
                } else if dir_end > 0 {
                    for (depth_idx, &(s, e)) in comp_spans[..dir_end].iter().enumerate() {
                        let comp = &conv_str[s..e];
                        let key = collision_key(comp);
                        let k = (parent_id, key);
                        if let Some(&(existing_dir_id, existing_is_dir)) = node_kind.get(&k) {
                            if !existing_is_dir {
                                return Err(UnzippyError::rejected_entry(
                                    display,
                                    "path conflicts with an existing file entry",
                                ));
                            }
                            parent_id = existing_dir_id.unwrap();
                        } else {
                            if dirs.len() > limits.max_dirs {
                                return Err(UnzippyError::rejected_entry(
                                    display,
                                    format!("archive exceeds --max-dirs {}", limits.max_dirs),
                                ));
                            }
                            let node_bytes = std::mem::size_of::<DirNode>()
                                + comp.len()
                                + k.1.len()
                                + std::mem::size_of::<((u32, String), (Option<u32>, bool))>()
                                + 16;
                            budget.charge(node_bytes)?;
                            let new_id = dirs.len() as u32;
                            dirs.try_reserve(1).map_err(|_| {
                                UnzippyError::rejected("out of memory growing directory trie")
                            })?;
                            dirs.push(DirNode {
                                parent: parent_id,
                                name: comp.to_owned(),
                                depth: (depth_idx + 1) as u16,
                            });
                            node_kind.try_reserve(1).map_err(|_| {
                                UnzippyError::rejected("out of memory growing collision table")
                            })?;
                            node_kind.insert(k, (Some(new_id), true));
                            parent_id = new_id;
                        }
                    }
                    // Update cached parent components in place to avoid fresh String allocations.
                    last_dir_comps.truncate(dir_end);
                    for (i, &(s, e)) in comp_spans[..dir_end].iter().enumerate() {
                        let comp = &conv_str[s..e];
                        if let Some(slot) = last_dir_comps.get_mut(i) {
                            slot.clear();
                            slot.push_str(comp);
                        } else {
                            last_dir_comps.push(comp.to_owned());
                        }
                    }
                    last_parent_id = parent_id;
                }

                let file_name = if is_dir {
                    String::new()
                } else {
                    let (ls, le) = comp_spans[comp_spans.len() - 1];
                    let leaf = &conv_str[ls..le];
                    let key = collision_key(leaf);
                    let k = (parent_id, key);
                    if node_kind.contains_key(&k) {
                        return Err(UnzippyError::rejected_entry(
                            display,
                            "duplicate target path or file/directory collision",
                        ));
                    }
                    budget.charge(
                        leaf.len()
                            + k.1.len()
                            + std::mem::size_of::<((u32, String), (Option<u32>, bool))>()
                            + 16,
                    )?;
                    node_kind.try_reserve(1).map_err(|_| {
                        UnzippyError::rejected("out of memory growing collision table")
                    })?;
                    node_kind.insert(k, (None, false));
                    leaf.to_owned()
                };
                (parent_id, file_name, false)
            }
        };

        let lfh_offset = index
            .base_offset
            .checked_add(raw.local_header_offset)
            .ok_or_else(|| UnzippyError::rejected("entry LFH offset overflow"))?;
        let mtime = if is_dir || !limits.resolve_times {
            raw.utc_mtime
        } else {
            dos_time_cache.resolve(raw)
        };
        drop(converted);
        entries.push(PlannedEntry {
            index_pos: entry_idx,
            display_name: name.into_owned(),
            parent_dir: parent_id,
            file_name,
            is_dir,
            is_root_marker,
            method: eff_method,
            raw_method: raw.method,
            flags: raw.flags,
            dos_time: raw.dos_time,
            encryption,
            crc32: raw.crc32,
            comp_size: raw.comp_size,
            uncomp_size: raw.uncomp_size,
            lfh_offset,
            next_lfh_offset: 0,
            creator_os: raw.creator_os,
            external_attrs: raw.external_attrs,
            mtime,
        });
    }

    // Free collision map immediately before building work queues.
    drop(node_kind);

    // CD-level non-overlap check across ALL entries (files + explicit directories).
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_unstable_by_key(|&i| entries[i].lfh_offset);
    for w in 0..order.len() {
        let cur = order[w];
        let next_off = if w + 1 < order.len() {
            order_offset(&entries, order[w + 1])
        } else {
            index.cd_start
        };
        let lfh = entries[cur].lfh_offset;
        if w + 1 < order.len() && lfh >= next_off {
            return Err(UnzippyError::rejected_entry(
                entries[cur].display_name.clone(),
                "overlapping local file header offsets detected",
            ));
        }
        let min_end = lfh
            .checked_add(30)
            .and_then(|v| v.checked_add(entries[cur].comp_size))
            .ok_or_else(|| UnzippyError::rejected("entry offset + size overflow"))?;
        if min_end > next_off {
            return Err(UnzippyError::rejected_entry(
                entries[cur].display_name.clone(),
                "overlapping entry payload detected in central directory",
            ));
        }
        entries[cur].next_lfh_offset = next_off;
    }

    // Build two-level work queues: LPT large queue + either one global LFH-ordered small queue
    // (`-t`, Wave 3C) or per-directory slices ordered by LFH offset (extract mode).
    let mut large_queue = Vec::new();
    let (dir_queues, global_small_queue) = if limits.verify_only {
        let mut gsq = Vec::with_capacity(entries.len());
        for &idx in &order {
            let e = &entries[idx];
            if !e.is_dir && e.uncomp_size > VERIFY_LARGE_ENTRY_THRESHOLD {
                large_queue.push(idx);
            } else {
                gsq.push(idx);
            }
        }
        (Vec::new(), gsq)
    } else {
        let mut dqs = vec![Vec::new(); dirs.len()];
        budget.charge(dirs.len().saturating_mul(std::mem::size_of::<Vec<usize>>()))?;
        for (idx, e) in entries.iter().enumerate() {
            if !e.is_dir && e.uncomp_size > LARGE_ENTRY_THRESHOLD {
                large_queue.push(idx);
            } else {
                dqs[e.parent_dir as usize].push(idx);
            }
        }
        for q in &mut dqs {
            q.sort_unstable_by_key(|&i| entries[i].lfh_offset);
        }
        (dqs, Vec::new())
    };
    large_queue.sort_unstable_by(|&a, &b| entries[b].uncomp_size.cmp(&entries[a].uncomp_size));

    Ok(ExtractionPlan {
        dirs,
        entries,
        large_queue,
        dir_queues,
        global_small_queue,
        verify_only: limits.verify_only,
        has_encrypted_entries,
        total_files,
        total_uncomp_bytes,
        planner_bytes: budget.used,
    })
}

/// Reconstruct the normalized forward-slash path of a planned entry (with trailing `/` for dirs).
pub fn normalized_entry_path(dirs: &[DirNode], entry: &PlannedEntry) -> String {
    if entry.is_root_marker {
        return String::new();
    }
    let mut parts: Vec<&str> = Vec::new();
    let mut cur = entry.parent_dir;
    while cur != 0 && cur != u32::MAX {
        let node = &dirs[cur as usize];
        parts.push(node.name.as_str());
        cur = node.parent;
    }
    parts.reverse();
    let mut out = String::new();
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            out.push('/');
        }
        out.push_str(p);
    }
    if entry.is_dir {
        if !out.is_empty() {
            out.push('/');
        }
    } else {
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(&entry.file_name);
    }
    out
}

/// Normalize a raw ZIP path string for glob matching (`\` -> `/`, strip leading `./` or `/`).
pub fn normalize_match_path(raw: &str) -> String {
    let replaced = raw.replace('\\', "/");
    let mut s = replaced.as_str();
    loop {
        if let Some(rest) = s.strip_prefix('/') {
            s = rest;
        } else if let Some(rest) = s.strip_prefix("./") {
            s = rest;
        } else {
            break;
        }
    }
    s.to_owned()
}

/// Iterative two-pointer wildcard matcher (`*` matches 0+ chars including `/`; `?` matches 1 char).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Match a normalized archive path against a single user glob pattern:
/// - `*` matches any characters (including `/`), so `*.tif` matches files in any subdirectory.
/// - `?` matches any single character.
/// - A trailing `/` pattern (e.g. `docs/`) matches that directory and all entries beneath it.
pub fn entry_matches_pattern(normalized_path: &str, raw_pattern: &str) -> bool {
    let pat = normalize_match_path(raw_pattern);
    if pat.is_empty() {
        return false;
    }
    if pat.ends_with('/') {
        if pat.contains('*') || pat.contains('?') {
            let with_star = format!("{pat}*");
            glob_match(&pat, normalized_path) || glob_match(&with_star, normalized_path)
        } else {
            normalized_path == pat || normalized_path.starts_with(&pat)
        }
    } else {
        glob_match(&pat, normalized_path)
            || (normalized_path.ends_with('/')
                && glob_match(&pat, normalized_path.trim_end_matches('/')))
    }
}

pub fn entry_matches_any(normalized_path: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return true;
    }
    patterns
        .iter()
        .any(|p| entry_matches_pattern(normalized_path, p))
}

/// Filter a validated `ExtractionPlan` down to entries matching `patterns` and prune
/// unneeded directories so selective extraction only creates ancestor directories of matches.
pub fn filter_plan(plan: ExtractionPlan, patterns: &[String]) -> ExtractionPlan {
    if patterns.is_empty() {
        return plan;
    }
    let mut kept_entries = Vec::new();
    let mut used_dir = vec![false; plan.dirs.len()];
    used_dir[0] = true;

    for entry in plan.entries {
        let norm = normalized_entry_path(&plan.dirs, &entry);
        if !norm.is_empty() && entry_matches_any(&norm, patterns) {
            let mut cur = entry.parent_dir;
            while cur != 0 && cur != u32::MAX && !used_dir[cur as usize] {
                used_dir[cur as usize] = true;
                cur = plan.dirs[cur as usize].parent;
            }
            kept_entries.push(entry);
        }
    }

    let mut new_dirs = Vec::new();
    let mut old_to_new = vec![0u32; plan.dirs.len()];
    for (old_id, node) in plan.dirs.into_iter().enumerate() {
        if !used_dir[old_id] {
            continue;
        }
        let new_id = new_dirs.len() as u32;
        old_to_new[old_id] = new_id;
        let new_parent = if node.parent == u32::MAX {
            u32::MAX
        } else {
            old_to_new[node.parent as usize]
        };
        new_dirs.push(DirNode {
            parent: new_parent,
            name: node.name,
            depth: node.depth,
        });
    }

    let mut total_files = 0usize;
    let mut total_uncomp_bytes = 0u64;
    let mut large_queue = Vec::new();
    let mut dir_queues = if plan.verify_only {
        Vec::new()
    } else {
        vec![Vec::new(); new_dirs.len()]
    };
    let mut global_small_queue = Vec::new();

    let large_threshold = if plan.verify_only {
        VERIFY_LARGE_ENTRY_THRESHOLD
    } else {
        LARGE_ENTRY_THRESHOLD
    };
    for (idx, entry) in kept_entries.iter_mut().enumerate() {
        entry.parent_dir = old_to_new[entry.parent_dir as usize];
        if !entry.is_dir {
            total_files += 1;
            total_uncomp_bytes = total_uncomp_bytes.saturating_add(entry.uncomp_size);
        }
        if !entry.is_dir && entry.uncomp_size > large_threshold {
            large_queue.push(idx);
        } else if plan.verify_only {
            global_small_queue.push(idx);
        } else {
            dir_queues[entry.parent_dir as usize].push(idx);
        }
    }
    large_queue.sort_unstable_by(|&a, &b| {
        kept_entries[b].uncomp_size.cmp(&kept_entries[a].uncomp_size)
    });
    if plan.verify_only {
        global_small_queue.sort_unstable_by_key(|&i| kept_entries[i].lfh_offset);
    } else {
        for q in &mut dir_queues {
            q.sort_unstable_by_key(|&i| kept_entries[i].lfh_offset);
        }
    }

    let has_encrypted_entries = kept_entries.iter().any(|e| e.encryption.is_encrypted());
    ExtractionPlan {
        dirs: new_dirs,
        entries: kept_entries,
        large_queue,
        dir_queues,
        global_small_queue,
        verify_only: plan.verify_only,
        has_encrypted_entries,
        total_files,
        total_uncomp_bytes,
        planner_bytes: plan.planner_bytes,
    }
}

#[inline]
fn order_offset(entries: &[PlannedEntry], idx: usize) -> u64 {
    entries[idx].lfh_offset
}

fn validate_and_split_path(
    converted: &str,
    display: &str,
    max_depth: usize,
    comp_spans: &mut Vec<(usize, usize)>,
) -> Result<()> {
    if converted.starts_with('/') {
        return Err(UnzippyError::rejected_entry(
            display,
            "absolute path is not allowed",
        ));
    }
    // Reject Windows drive prefix (`C:...`) or UNC-style prefixes.
    let bytes = converted.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(UnzippyError::rejected_entry(
            display,
            "drive-letter path is not allowed",
        ));
    }
    if converted.len() > MAX_NORMALIZED_PATH_BYTES {
        return Err(UnzippyError::rejected_entry(
            display,
            format!("normalized path exceeds {MAX_NORMALIZED_PATH_BYTES} bytes"),
        ));
    }

    let base_ptr = converted.as_ptr() as usize;
    let mut norm_len = 0usize;
    for seg in converted.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(UnzippyError::rejected_entry(
                display,
                "parent directory traversal ('..') is not allowed",
            ));
        }
        validate_component(seg, display)?;
        norm_len += seg.len() + usize::from(!comp_spans.is_empty());
        if norm_len > MAX_NORMALIZED_PATH_BYTES {
            return Err(UnzippyError::rejected_entry(
                display,
                format!("normalized path exceeds {MAX_NORMALIZED_PATH_BYTES} bytes"),
            ));
        }
        let start = seg.as_ptr() as usize - base_ptr;
        comp_spans.push((start, start + seg.len()));
        if comp_spans.len() > max_depth {
            return Err(UnzippyError::rejected_entry(
                display,
                format!("path nesting depth exceeds --max-depth {max_depth}"),
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn validate_component(seg: &str, display: &str) -> Result<()> {
    let utf16_len = if seg.is_ascii() {
        seg.len()
    } else {
        seg.encode_utf16().count()
    };
    if utf16_len > MAX_COMPONENT_LEN {
        return Err(UnzippyError::rejected_entry(
            display,
            format!("path component exceeds {MAX_COMPONENT_LEN} UTF-16 code units"),
        ));
    }
    if seg.ends_with('.') || seg.ends_with(' ') {
        return Err(UnzippyError::rejected_entry(
            display,
            "path component ending with dot or space is not allowed on Windows",
        ));
    }
    for &b in seg.as_bytes() {
        if b < 0x20 || matches!(b, b'<' | b'>' | b':' | b'"' | b'|' | b'?' | b'*') {
            return Err(UnzippyError::rejected_entry(
                display,
                format!("illegal Windows character in path component: {:?}", b as char),
            ));
        }
    }
    if is_windows_reserved_name(seg) {
        return Err(UnzippyError::rejected_entry(
            display,
            format!("Windows reserved device name '{seg}' is not allowed"),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn validate_component(seg: &str, display: &str) -> Result<()> {
    if seg.len() > MAX_COMPONENT_LEN {
        return Err(UnzippyError::rejected_entry(
            display,
            format!("path component exceeds {MAX_COMPONENT_LEN} bytes"),
        ));
    }
    Ok(())
}

pub fn is_windows_reserved_name(seg: &str) -> bool {
    let stem = seg.split('.').next().unwrap_or(seg);
    let stem = stem.trim_end_matches(' ');
    let b = stem.as_bytes();
    match b.len() {
        3 => {
            stem.eq_ignore_ascii_case("CON")
                || stem.eq_ignore_ascii_case("PRN")
                || stem.eq_ignore_ascii_case("AUX")
                || stem.eq_ignore_ascii_case("NUL")
        }
        4 => {
            let d = b[3];
            (b'1'..=b'9').contains(&d)
                && (b[..3].eq_ignore_ascii_case(b"COM") || b[..3].eq_ignore_ascii_case(b"LPT"))
        }
        _ => false,
    }
}

/// Validate a derived default destination stem (`<archive_stem>/`) when `-d` is omitted.
pub fn validate_default_dest_stem(archive_path: &std::path::Path) -> Result<String> {
    let Some(fname_os) = archive_path.file_name() else {
        return Err(UnzippyError::usage(
            "cannot derive default output directory name from archive path; pass -d <DIR>",
        ));
    };
    let fname = fname_os.to_str().ok_or_else(|| {
        UnzippyError::usage("archive filename is not valid UTF-8; pass -d <DIR>")
    })?;
    // Strip trailing `.zip` (case-insensitive) so dotfiles like `.zip` yield "" (not ".zip").
    let stem = if fname.len() >= 4 && fname[fname.len() - 4..].eq_ignore_ascii_case(".zip") {
        &fname[..fname.len() - 4]
    } else {
        archive_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
    };
    if stem.is_empty() || stem == "." || stem == ".." {
        return Err(UnzippyError::usage(format!(
            "cannot derive safe output directory from archive filename '{}'; pass -d <DIR>",
            archive_path.display()
        )));
    }
    if cfg!(windows)
        && (stem.ends_with('.')
            || stem.ends_with(' ')
            || is_windows_reserved_name(stem)
            || stem
                .chars()
                .any(|ch| (ch as u32) < 0x20 || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/' | '\\')))
    {
        return Err(UnzippyError::usage(format!(
            "derived output directory '{stem}' is unsafe on Windows; pass -d <DIR>"
        )));
    }
    Ok(stem.to_owned())
}

/// OS-specific collision key:
/// - Windows: 1:1 per-UTF-16-code-unit uppercase matching NTFS `$UpCase`
///   (`straße.txt` and `strasse.txt` MUST remain distinct, O23).
/// - macOS: simple lowercase + NFC check.
/// - Linux: exact bytes.
#[cfg(windows)]
pub fn collision_key(component: &str) -> String {
    // Wave 1E: exact NTFS `$UpCase` match for 0x00..=0x7F without Win32/UTF-16 allocations.
    if component.is_ascii() {
        return component.to_ascii_uppercase();
    }
    collision_key_ntfs_os(component)
}

#[cfg(windows)]
fn collision_key_ntfs_os(component: &str) -> String {
    use windows_sys::Win32::Globalization::{
        LCMAP_UPPERCASE, LCMapStringEx, LOCALE_NAME_INVARIANT,
    };
    let src: Vec<u16> = component.encode_utf16().collect();
    if src.is_empty() {
        return String::new();
    }
    let mut dst = vec![0u16; src.len()];
    let written = unsafe {
        LCMapStringEx(
            LOCALE_NAME_INVARIANT,
            LCMAP_UPPERCASE,
            src.as_ptr(),
            src.len() as i32,
            dst.as_mut_ptr(),
            dst.len() as i32,
            std::ptr::null(),
            std::ptr::null(),
            0,
        )
    };
    if written as usize == dst.len() {
        String::from_utf16_lossy(&dst)
    } else {
        // Fallback: strictly 1:1 char uppercase for single-code-unit mappings.
        component
            .chars()
            .map(|c| {
                let mut it = c.to_uppercase();
                let first = it.next().unwrap_or(c);
                if it.next().is_some() { c } else { first }
            })
            .collect()
    }
}

#[cfg(target_os = "macos")]
pub fn collision_key(component: &str) -> String {
    if component.is_ascii() {
        return component.to_ascii_lowercase();
    }
    // Simple 1:1 lowercase approximation (exact NFC/NFD parity refined in macOS CI).
    component
        .chars()
        .map(|c| {
            let mut it = c.to_lowercase();
            let first = it.next().unwrap_or(c);
            if it.next().is_some() { c } else { first }
        })
        .collect()
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn collision_key(component: &str) -> String {
    component.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_reserved_name_matches_all_devices_without_alloc() {
        for ok in ["", "a", "co", "com0", "com10", "lpt0", "lpt10", "console", "file.txt"] {
            assert!(!is_windows_reserved_name(ok), "unexpected reserved: {ok}");
        }
        for bad in [
            "con", "CON", "Prn.txt", "aux .log", "NUL.", "com1", "COM9.bin", "lpt1", "LPT9   .txt",
        ] {
            assert!(is_windows_reserved_name(bad), "missed reserved: {bad}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_collision_key_ascii_fast_path_matches_lcmapstringex() {
        // Verify exact byte-for-byte parity across every ASCII byte 0x00..=0x7F.
        for b in 0u8..=0x7Fu8 {
            let s = String::from(b as char);
            assert_eq!(
                collision_key(&s),
                collision_key_ntfs_os(&s),
                "ASCII parity mismatch at byte {b:#04x}"
            );
        }
        // Verify non-ASCII NTFS $UpCase preserves sharp-s distinction (O23) and maps umlauts.
        assert_ne!(collision_key("straße.txt"), collision_key("strasse.txt"));
        assert_eq!(collision_key("über.txt"), collision_key("ÜBER.TXT"));
    }
}
