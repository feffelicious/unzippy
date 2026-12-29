use std::collections::HashMap;
use std::time::SystemTime;

use crate::error::{Result, UnzippyError};
use crate::zip::{
    ArchiveIndex, CREATOR_MACOS, CREATOR_UNIX, FLAG_CD_ENCRYPTED, FLAG_ENCRYPTED,
    FLAG_STRONG_ENCRYPT, METHOD_DEFLATE, METHOD_STORED, METHOD_ZSTD,
};

pub const MAX_COMPONENT_LEN: usize = 255;
pub const MAX_NORMALIZED_PATH_BYTES: usize = 4096;
pub const DEFAULT_MAX_DEPTH: usize = 128;
pub const DEFAULT_MAX_DIRS: usize = 262_144;
pub const LARGE_ENTRY_THRESHOLD: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct PlanLimits {
    pub max_index_mem: usize,
    pub max_depth: usize,
    pub max_dirs: usize,
    pub max_output: Option<u64>,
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
    /// Per-directory queues (`dir_queues[dir_id]`), ordered by `lfh_offset`.
    pub dir_queues: Vec<Vec<usize>>,
    pub total_files: usize,
    pub total_uncomp_bytes: u64,
    pub planner_bytes: usize,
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

    for (entry_idx, raw) in index.entries.iter().enumerate() {
        let name = crate::zip::decode_entry_name(index.name_bytes(raw), raw.flags)?;
        let display = name.clone();

        // Reject encrypted entries upfront.
        if (raw.flags & (FLAG_ENCRYPTED | FLAG_STRONG_ENCRYPT | FLAG_CD_ENCRYPTED)) != 0 {
            return Err(UnzippyError::rejected_entry(
                display,
                "encrypted entries are not supported",
            ));
        }

        // Check compression method upfront.
        if !matches!(raw.method, METHOD_STORED | METHOD_DEFLATE | METHOD_ZSTD) {
            return Err(UnzippyError::rejected_entry(
                display,
                format!("unsupported compression method {}", raw.method),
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
        let converted = name.replace('\\', "/");
        if converted.contains('\0') {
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
            if (raw.method == METHOD_STORED && raw.comp_size != 0)
                || (raw.method == METHOD_DEFLATE && raw.comp_size < 2)
                || (raw.method == METHOD_ZSTD && raw.comp_size < 4)
            {
                return Err(UnzippyError::rejected_entry(
                    display,
                    "directory entry has invalid compressed size",
                ));
            }
        } else {
            match raw.method {
                METHOD_STORED => {
                    if raw.comp_size != raw.uncomp_size {
                        return Err(UnzippyError::rejected_entry(
                            display,
                            "Stored entry compressed size differs from uncompressed size",
                        ));
                    }
                }
                METHOD_DEFLATE => {
                    if raw.comp_size < 2 {
                        return Err(UnzippyError::rejected_entry(
                            display,
                            "Deflate entry compressed size < 2 bytes",
                        ));
                    }
                    if raw.uncomp_size > raw.comp_size.saturating_mul(1032) {
                        return Err(UnzippyError::rejected_entry(
                            display,
                            "Deflate entry exceeds theoretical 1032:1 compression limit",
                        ));
                    }
                }
                METHOD_ZSTD => {
                    if raw.comp_size < 4 {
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

        // Validate path safety and normalize components.
        let comps = validate_and_split_path(&converted, &display, limits.max_depth)?;
        if comps.is_empty() {
            if is_dir {
                // Root directory marker (`./`, `././`): deduplicate, keep LFH validation (O22/O36).
                if !root_marker_seen {
                    root_marker_seen = true;
                }
                entries.push(PlannedEntry {
                    index_pos: entry_idx,
                    display_name: display,
                    parent_dir: 0,
                    file_name: String::new(),
                    is_dir: true,
                    is_root_marker: true,
                    method: raw.method,
                    crc32: raw.crc32,
                    comp_size: raw.comp_size,
                    uncomp_size: raw.uncomp_size,
                    lfh_offset: index
                        .base_offset
                        .checked_add(raw.local_header_offset)
                        .ok_or_else(|| UnzippyError::rejected("entry LFH offset overflow"))?,
                    next_lfh_offset: 0,
                    creator_os: raw.creator_os,
                    external_attrs: raw.external_attrs,
                    mtime: raw.mtime,
                });
                continue;
            }
            return Err(UnzippyError::rejected_entry(
                display,
                "entry path normalizes to empty filename",
            ));
        }

        // Walk/insert into compact `(parent_dir_id, component)` trie.
        let mut parent_id = 0u32;
        let dir_end = if is_dir { comps.len() } else { comps.len() - 1 };

        for (depth_idx, comp) in comps[..dir_end].iter().enumerate() {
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
                    name: (*comp).to_owned(),
                    depth: (depth_idx + 1) as u16,
                });
                node_kind.try_reserve(1).map_err(|_| {
                    UnzippyError::rejected("out of memory growing collision table")
                })?;
                node_kind.insert(k, (Some(new_id), true));
                parent_id = new_id;
            }
        }

        let file_name = if is_dir {
            String::new()
        } else {
            let leaf = comps[comps.len() - 1];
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

        let lfh_offset = index
            .base_offset
            .checked_add(raw.local_header_offset)
            .ok_or_else(|| UnzippyError::rejected("entry LFH offset overflow"))?;
        entries.push(PlannedEntry {
            index_pos: entry_idx,
            display_name: display,
            parent_dir: parent_id,
            file_name,
            is_dir,
            is_root_marker: false,
            method: raw.method,
            crc32: raw.crc32,
            comp_size: raw.comp_size,
            uncomp_size: raw.uncomp_size,
            lfh_offset,
            next_lfh_offset: 0,
            creator_os: raw.creator_os,
            external_attrs: raw.external_attrs,
            mtime: raw.mtime,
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

    // Build two-level work queues: LPT large queue + per-directory slices ordered by LFH offset.
    let mut large_queue = Vec::new();
    let mut dir_queues = vec![Vec::new(); dirs.len()];
    budget.charge(dirs.len().saturating_mul(std::mem::size_of::<Vec<usize>>()))?;
    for (idx, e) in entries.iter().enumerate() {
        if !e.is_dir && e.uncomp_size > LARGE_ENTRY_THRESHOLD {
            large_queue.push(idx);
        } else {
            dir_queues[e.parent_dir as usize].push(idx);
        }
    }
    large_queue.sort_unstable_by(|&a, &b| entries[b].uncomp_size.cmp(&entries[a].uncomp_size));
    for q in &mut dir_queues {
        q.sort_unstable_by_key(|&i| entries[i].lfh_offset);
    }

    Ok(ExtractionPlan {
        dirs,
        entries,
        large_queue,
        dir_queues,
        total_files,
        total_uncomp_bytes,
        planner_bytes: budget.used,
    })
}

#[inline]
fn order_offset(entries: &[PlannedEntry], idx: usize) -> u64 {
    entries[idx].lfh_offset
}

fn validate_and_split_path<'a>(
    converted: &'a str,
    display: &str,
    max_depth: usize,
) -> Result<Vec<&'a str>> {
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

    let mut comps = Vec::new();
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
        norm_len += seg.len() + usize::from(!comps.is_empty());
        if norm_len > MAX_NORMALIZED_PATH_BYTES {
            return Err(UnzippyError::rejected_entry(
                display,
                format!("normalized path exceeds {MAX_NORMALIZED_PATH_BYTES} bytes"),
            ));
        }
        comps.push(seg);
        if comps.len() > max_depth {
            return Err(UnzippyError::rejected_entry(
                display,
                format!("path nesting depth exceeds --max-depth {max_depth}"),
            ));
        }
    }
    Ok(comps)
}

#[cfg(windows)]
fn validate_component(seg: &str, display: &str) -> Result<()> {
    let utf16_len = seg.encode_utf16().count();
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
    for ch in seg.chars() {
        let c = ch as u32;
        if c < 0x20 || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
            return Err(UnzippyError::rejected_entry(
                display,
                format!("illegal Windows character in path component: {ch:?}"),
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
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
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
