use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

thread_local! {
    static DOS_TIME_OS_CALLS: Cell<u64> = const { Cell::new(0) };
}

/// Total OS local-time conversion calls performed on the current thread by
/// `dos_datetime_to_local_system_time`.
pub fn dos_time_os_calls() -> u64 {
    DOS_TIME_OS_CALLS.with(Cell::get)
}

use crate::error::{Result, UnzippyError};
use crate::io::{ArchiveFile, ArchiveReader};

const SIG_LFH: u32 = 0x0403_4B50;
const SIG_CD: u32 = 0x0201_4B50;
const SIG_EOCD: u32 = 0x0605_4B50;
const SIG_EOCD64: u32 = 0x0606_4B50;
const SIG_LOC64: u32 = 0x0706_4B50;

const EOCD_LEN: usize = 22;
const LOC64_LEN: usize = 20;
const EOCD64_MIN_LEN: usize = 56; // 4 sig + 8 size + 44 fields
const CD_MIN_LEN: usize = 46;
const LFH_LEN: usize = 30;
const MAX_COMMENT: usize = 65_535;
const MAX_SECONDARY_CANDIDATES: usize = 8;
const MAX_SECONDARY_BYTES: u64 = 256 * 1024 * 1024;
const SFX64_SCAN_WINDOW: u64 = 64 * 1024 + EOCD64_MIN_LEN as u64;

pub const METHOD_STORED: u16 = 0;
pub const METHOD_DEFLATE: u16 = 8;
pub const METHOD_DEFLATE64: u16 = 9;
pub const METHOD_BZIP2: u16 = 12;
pub const METHOD_LZMA: u16 = 14;
pub const METHOD_ZSTD: u16 = 93;
pub const METHOD_WINZIP_AES: u16 = 99;

pub const FLAG_ENCRYPTED: u16 = 1 << 0;
pub const FLAG_DATA_DESCRIPTOR: u16 = 1 << 3;
pub const FLAG_PATCHED_DATA: u16 = 1 << 5;
pub const FLAG_STRONG_ENCRYPT: u16 = 1 << 6;
pub const FLAG_UTF8: u16 = 1 << 11;
pub const FLAG_CD_ENCRYPTED: u16 = 1 << 13;

pub const CREATOR_UNIX: u8 = 3;
pub const CREATOR_MACOS: u8 = 19;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AesExtra {
    pub version: u16,
    pub strength: u8,
    pub actual_method: u16,
}

#[derive(Debug, Clone)]
pub struct RawEntry {
    pub name_start: usize,
    pub name_len: usize,
    pub flags: u16,
    pub method: u16,
    pub crc32: u32,
    pub comp_size: u64,
    pub uncomp_size: u64,
    pub local_header_offset: u64,
    pub creator_os: u8,
    pub external_attrs: u32,
    /// Authoritative UTC timestamp from `0x5455` (Extended Timestamp) or `0x000A` (NTFS) extra.
    pub utc_mtime: Option<SystemTime>,
    /// Raw DOS date/time fields for lazy local-timezone conversion (Wave 1A-1).
    pub dos_date: u16,
    pub dos_time: u16,
    /// Parsed WinZip AE-x (`0x9901`) extra field, if present.
    pub aes_extra: Option<AesExtra>,
}

impl RawEntry {
    /// Resolve entry mtime, preserving `0x5455` / `0x000A` UTC precedence over DOS local time.
    #[inline]
    pub fn resolve_mtime(&self) -> Option<SystemTime> {
        self.utc_mtime
            .or_else(|| dos_datetime_to_local_system_time(self.dos_date, self.dos_time))
    }
}

pub struct ArchiveIndex {
    pub base_offset: u64,
    pub cd_start: u64,
    pub cd_buf: Vec<u8>,
    pub entries: Vec<RawEntry>,
    pub bytes_used: usize,
}

impl ArchiveIndex {
    pub fn name_bytes(&self, entry: &RawEntry) -> &[u8] {
        &self.cd_buf[entry.name_start..entry.name_start + entry.name_len]
    }
}

#[inline]
fn le_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn le_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn le_u64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off], b[off + 1], b[off + 2], b[off + 3], b[off + 4], b[off + 5], b[off + 6], b[off + 7],
    ])
}

struct CandidateInfo {
    base_offset: u64,
    cd_start: u64,
    cd_size: u64,
    total_entries: u64,
    is_empty: bool,
}

struct ValidatedCandidate {
    base_offset: u64,
    cd_start: u64,
    cd_buf: Vec<u8>,
    entries: Vec<RawEntry>,
    bytes_used: usize,
}

pub fn parse_index(archive: &ArchiveFile, max_index_mem: usize) -> Result<ArchiveIndex> {
    parse_index_with_reader(
        archive.len(),
        &|offset, buf| archive.read_exact_at(offset, buf),
        max_index_mem,
    )
}

pub fn parse_index_from_slice(data: &[u8], max_index_mem: usize) -> Result<ArchiveIndex> {
    parse_index_with_reader(
        data.len() as u64,
        &|offset, buf| {
            let start = usize::try_from(offset).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "offset overflow")
            })?;
            let end = start.checked_add(buf.len()).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "range overflow")
            })?;
            let slice = data.get(start..end).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "unexpected EOF")
            })?;
            buf.copy_from_slice(slice);
            Ok(())
        },
        max_index_mem,
    )
}

fn parse_index_with_reader(
    file_len: u64,
    read_exact_at: &dyn Fn(u64, &mut [u8]) -> std::io::Result<()>,
    max_index_mem: usize,
) -> Result<ArchiveIndex> {
    if file_len < EOCD_LEN as u64 {
        return Err(UnzippyError::rejected("file too small to be a ZIP archive"));
    }

    let tail_len = file_len.min((MAX_COMMENT + EOCD_LEN) as u64) as usize;
    let tail_start = file_len - tail_len as u64;
    let mut tail = vec![0u8; tail_len];
    read_exact_at(tail_start, &mut tail)
        .map_err(|e| UnzippyError::runtime(format!("failed reading archive tail: {e}")))?;

    // Collect EOF-matching EOCD candidates ordered outermost-first (smallest offset).
    let mut candidates = Vec::new();
    let max_pos = tail_len - EOCD_LEN;
    for i in 0..=max_pos {
        if le_u32(&tail, i) == SIG_EOCD {
            let comment_len = le_u16(&tail, i + 20) as usize;
            if i + EOCD_LEN + comment_len == tail_len {
                candidates.push(i);
            }
        }
    }

    if candidates.is_empty() {
        return Err(UnzippyError::rejected(
            "end-of-central-directory signature not found",
        ));
    }

    // O30: Inspect the OUTERMOST EOF-matching EOCD candidate FIRST, BEFORE applying
    // size, count, or multipart filters. If it fails ANY check, fail immediately with
    // exit code 3 and NEVER fall through to any candidate inside its comment.
    let outer_tail_off = candidates[0];
    let outer_pos = tail_start + outer_tail_off as u64;
    let outer_info = validate_eocd_header(read_exact_at, &tail, tail_start, outer_tail_off, file_len)?;
    let outer_valid = load_and_validate_cd(read_exact_at, &outer_info, max_index_mem, true)?;

    // Check remaining candidates strictly for ambiguity (within secondary work caps).
    let secondary_byte_cap = MAX_SECONDARY_BYTES.min((max_index_mem as u64).saturating_mul(2));
    let mut sec_walks = 0usize;
    let mut sec_bytes = 0u64;
    for &c_tail_off in &candidates[1..] {
        let c_pos = tail_start + c_tail_off as u64;
        if c_pos < outer_pos + EOCD_LEN as u64 {
            // Overlapping EOCD bytes inside the outer record itself are ignored.
            continue;
        }
        let Ok(c_info) = validate_eocd_header(read_exact_at, &tail, tail_start, c_tail_off, file_len)
        else {
            continue;
        };
        if c_info.is_empty {
            // Strict empty-archive rule already rejected non-byte-0 empty candidates above.
            continue;
        }
        sec_walks += 1;
        if sec_walks > MAX_SECONDARY_CANDIDATES {
            return Err(UnzippyError::rejected(
                "EOCD discovery exceeded secondary candidate limit",
            ));
        }
        sec_bytes = sec_bytes.saturating_add(c_info.cd_size);
        if sec_bytes > secondary_byte_cap {
            return Err(UnzippyError::rejected(
                "EOCD discovery exceeded secondary byte limit",
            ));
        }
        if c_info.cd_size > max_index_mem as u64 {
            continue;
        }
        if load_and_validate_cd(read_exact_at, &c_info, max_index_mem, false).is_ok() {
            return Err(UnzippyError::rejected(
                "ambiguous archive: multiple valid ZIP central directories found",
            ));
        }
    }

    Ok(ArchiveIndex {
        base_offset: outer_valid.base_offset,
        cd_start: outer_valid.cd_start,
        cd_buf: outer_valid.cd_buf,
        entries: outer_valid.entries,
        bytes_used: outer_valid.bytes_used,
    })
}

fn validate_eocd_header(
    read_exact_at: &dyn Fn(u64, &mut [u8]) -> std::io::Result<()>,
    tail: &[u8],
    tail_start: u64,
    tail_off: usize,
    file_len: u64,
) -> Result<CandidateInfo> {
    let eocd = &tail[tail_off..tail_off + EOCD_LEN];
    let candidate_pos = tail_start + tail_off as u64;
    let disk_num = le_u16(eocd, 4);
    let cd_start_disk = le_u16(eocd, 6);
    let entries_on_disk = le_u16(eocd, 8);
    let total_entries_16 = le_u16(eocd, 10);
    let cd_size_32 = le_u32(eocd, 12);
    let cd_off_32 = le_u32(eocd, 16);
    let comment_len = le_u16(eocd, 20) as u64;

    if candidate_pos + EOCD_LEN as u64 + comment_len != file_len {
        return Err(UnzippyError::rejected("EOCD comment length mismatch"));
    }

    let has_loc64 = if candidate_pos >= LOC64_LEN as u64 {
        let mut loc_buf = [0u8; LOC64_LEN];
        let loc_pos = candidate_pos - LOC64_LEN as u64;
        if tail_off >= LOC64_LEN {
            loc_buf.copy_from_slice(&tail[tail_off - LOC64_LEN..tail_off]);
        } else {
            read_exact_at(loc_pos, &mut loc_buf)
                .map_err(|e| UnzippyError::runtime(format!("failed reading ZIP64 locator: {e}")))?;
        }
        if le_u32(&loc_buf, 0) == SIG_LOC64 {
            Some((loc_pos, loc_buf))
        } else {
            None
        }
    } else {
        None
    };

    if let Some((locator_pos, loc_buf)) = has_loc64 {
        let disk_with_eocd64 = le_u32(&loc_buf, 4);
        let loc_eocd64_off = le_u64(&loc_buf, 8);
        let total_disks = le_u32(&loc_buf, 16);
        if disk_with_eocd64 != 0 || total_disks != 1 {
            return Err(UnzippyError::rejected(
                "multipart/split ZIP64 archive is not supported",
            ));
        }

        // Resolve ZIP64 EOCD: direct offset first (base_offset = 0), then bounded SFX scan.
        let (eocd64_pos, base_offset, eocd64_hdr) = if loc_eocd64_off
            .checked_add(EOCD64_MIN_LEN as u64)
            .is_some_and(|end| end <= locator_pos)
            && read_sig(read_exact_at, loc_eocd64_off)? == SIG_EOCD64
        {
            let mut hdr = [0u8; EOCD64_MIN_LEN];
            read_exact_at(loc_eocd64_off, &mut hdr)
                .map_err(|e| UnzippyError::runtime(format!("failed reading ZIP64 EOCD: {e}")))?;
            (loc_eocd64_off, 0u64, hdr)
        } else {
            let scan_end = locator_pos.saturating_sub(EOCD64_MIN_LEN as u64);
            let scan_start = locator_pos.saturating_sub(SFX64_SCAN_WINDOW);
            if scan_end < scan_start || locator_pos < EOCD64_MIN_LEN as u64 {
                return Err(UnzippyError::rejected("invalid ZIP64 EOCD offset"));
            }
            let scan_len = (locator_pos - scan_start) as usize;
            let mut scan = vec![0u8; scan_len];
            read_exact_at(scan_start, &mut scan)
                .map_err(|e| UnzippyError::runtime(format!("failed scanning ZIP64 EOCD: {e}")))?;
            let mut found = None;
            let limit = scan_len - EOCD64_MIN_LEN;
            for i in (0..=limit).rev() {
                if le_u32(&scan, i) == SIG_EOCD64 {
                    let rec_size = le_u64(&scan, i + 4);
                    let pos = scan_start + i as u64;
                    if rec_size >= 44
                        && pos
                            .checked_add(12)
                            .and_then(|v| v.checked_add(rec_size))
                            == Some(locator_pos)
                        && let Some(base) = pos.checked_sub(loc_eocd64_off)
                    {
                        let mut hdr = [0u8; EOCD64_MIN_LEN];
                        hdr.copy_from_slice(&scan[i..i + EOCD64_MIN_LEN]);
                        found = Some((pos, base, hdr));
                        break;
                    }
                }
            }
            found.ok_or_else(|| {
                UnzippyError::rejected("ZIP64 EOCD record not found within bounded scan window")
            })?
        };

        // Enforce record_size >= 44 and exact adjacency to locator on BOTH direct and SFX paths.
        let rec_size = le_u64(&eocd64_hdr, 4);
        if rec_size < 44
            || eocd64_pos
                .checked_add(12)
                .and_then(|v| v.checked_add(rec_size))
                != Some(locator_pos)
        {
            return Err(UnzippyError::rejected(
                "malformed ZIP64 EOCD size or locator adjacency",
            ));
        }
        let disk64 = le_u32(&eocd64_hdr, 16);
        let cd_disk64 = le_u32(&eocd64_hdr, 20);
        let entries_on_disk64 = le_u64(&eocd64_hdr, 24);
        let total_entries64 = le_u64(&eocd64_hdr, 32);
        let cd_size64 = le_u64(&eocd64_hdr, 40);
        let cd_off64 = le_u64(&eocd64_hdr, 48);

        if disk64 != 0 || cd_disk64 != 0 || entries_on_disk64 != total_entries64 {
            return Err(UnzippyError::rejected(
                "multipart/split ZIP64 archive is not supported",
            ));
        }

        // Consistency of every non-sentinel legacy EOCD field with resolved ZIP64 field.
        if (disk_num != 0xFFFF && u32::from(disk_num) != disk64)
            || (cd_start_disk != 0xFFFF && u32::from(cd_start_disk) != cd_disk64)
            || (entries_on_disk != 0xFFFF && u64::from(entries_on_disk) != entries_on_disk64)
            || (total_entries_16 != 0xFFFF && u64::from(total_entries_16) != total_entries64)
            || (cd_size_32 != 0xFFFF_FFFF && u64::from(cd_size_32) != cd_size64)
            || (cd_off_32 != 0xFFFF_FFFF && u64::from(cd_off_32) != cd_off64)
        {
            return Err(UnzippyError::rejected(
                "inconsistent legacy EOCD and ZIP64 EOCD fields",
            ));
        }

        let cd_start = base_offset
            .checked_add(cd_off64)
            .ok_or_else(|| UnzippyError::rejected("ZIP64 CD offset overflow"))?;
        let cd_end = cd_start
            .checked_add(cd_size64)
            .ok_or_else(|| UnzippyError::rejected("ZIP64 CD end overflow"))?;
        if cd_end > eocd64_pos {
            return Err(UnzippyError::rejected("ZIP64 CD extends past ZIP64 EOCD"));
        }

        if total_entries64 == 0 {
            // Strict empty ZIP64 archive rule: must start at byte 0 with zero CD.
            if eocd64_pos != 0
                || cd_size64 != 0
                || cd_off64 != 0
                || entries_on_disk64 != 0
                || locator_pos != 12 + rec_size
                || loc_eocd64_off != 0
            {
                return Err(UnzippyError::rejected(
                    "invalid empty ZIP64 archive (must start at offset 0)",
                ));
            }
            return Ok(CandidateInfo {
                base_offset: 0,
                cd_start: 0,
                cd_size: 0,
                total_entries: 0,
                is_empty: true,
            });
        }

        if total_entries64 > cd_size64 / CD_MIN_LEN as u64 {
            return Err(UnzippyError::rejected(
                "ZIP64 central directory too small for declared entry count",
            ));
        }

        return Ok(CandidateInfo {
            base_offset,
            cd_start,
            cd_size: cd_size64,
            total_entries: total_entries64,
            is_empty: false,
        });
    }

    // Non-ZIP64 EOCD path.
    if disk_num != 0 || cd_start_disk != 0 || entries_on_disk != total_entries_16 {
        return Err(UnzippyError::rejected(
            "multipart/split ZIP archive is not supported",
        ));
    }
    if entries_on_disk == 0xFFFF
        || total_entries_16 == 0xFFFF
        || cd_size_32 == 0xFFFF_FFFF
        || cd_off_32 == 0xFFFF_FFFF
    {
        return Err(UnzippyError::rejected(
            "EOCD contains ZIP64 sentinel without ZIP64 locator",
        ));
    }

    let cd_size = u64::from(cd_size_32);
    let cd_off = u64::from(cd_off_32);
    let total_entries = u64::from(total_entries_16);
    let cd_rel_end = cd_off
        .checked_add(cd_size)
        .ok_or_else(|| UnzippyError::rejected("CD offset + size overflow"))?;
    if cd_rel_end > candidate_pos {
        return Err(UnzippyError::rejected("central directory extends past EOCD"));
    }
    let base_offset = candidate_pos - cd_rel_end;
    let cd_start = base_offset + cd_off;

    if total_entries == 0 {
        if cd_size != 0 || cd_off != 0 || candidate_pos != 0 {
            return Err(UnzippyError::rejected(
                "invalid empty ZIP archive (must start at offset 0)",
            ));
        }
        return Ok(CandidateInfo {
            base_offset: 0,
            cd_start: 0,
            cd_size: 0,
            total_entries: 0,
            is_empty: true,
        });
    }

    if total_entries > cd_size / CD_MIN_LEN as u64 {
        return Err(UnzippyError::rejected(
            "central directory too small for declared entry count",
        ));
    }

    Ok(CandidateInfo {
        base_offset,
        cd_start,
        cd_size,
        total_entries,
        is_empty: false,
    })
}

fn read_sig(
    read_exact_at: &dyn Fn(u64, &mut [u8]) -> std::io::Result<()>,
    offset: u64,
) -> Result<u32> {
    let mut b = [0u8; 4];
    read_exact_at(offset, &mut b)
        .map_err(|e| UnzippyError::runtime(format!("failed reading signature at {offset}: {e}")))?;
    Ok(u32::from_le_bytes(b))
}

fn load_and_validate_cd(
    read_exact_at: &dyn Fn(u64, &mut [u8]) -> std::io::Result<()>,
    info: &CandidateInfo,
    max_index_mem: usize,
    report_budget_detail: bool,
) -> Result<ValidatedCandidate> {
    if info.is_empty {
        return Ok(ValidatedCandidate {
            base_offset: info.base_offset,
            cd_start: info.cd_start,
            cd_buf: Vec::new(),
            entries: Vec::new(),
            bytes_used: 0,
        });
    }

    let cd_size_usize = usize::try_from(info.cd_size)
        .map_err(|_| UnzippyError::rejected("central directory size exceeds addressable memory"))?;
    let count_usize = usize::try_from(info.total_entries)
        .map_err(|_| UnzippyError::rejected("entry count exceeds addressable memory"))?;
    let entry_bytes = count_usize
        .checked_mul(std::mem::size_of::<RawEntry>())
        .ok_or_else(|| UnzippyError::rejected("entry table size overflow"))?;
    let required = cd_size_usize
        .checked_add(entry_bytes)
        .ok_or_else(|| UnzippyError::rejected("index memory size overflow"))?;

    if required > max_index_mem {
        let msg = if report_budget_detail {
            format!(
                "ZIP index requires {required} bytes, exceeding --max-index-mem {max_index_mem}; pass a larger --max-index-mem"
            )
        } else {
            "secondary candidate exceeds --max-index-mem".to_string()
        };
        return Err(UnzippyError::rejected(msg));
    }

    let mut cd_buf = Vec::new();
    cd_buf.try_reserve_exact(cd_size_usize).map_err(|_| {
        UnzippyError::rejected(format!(
            "failed to allocate {cd_size_usize} bytes for central directory (--max-index-mem {max_index_mem})"
        ))
    })?;
    cd_buf.resize(cd_size_usize, 0);
    read_exact_at(info.cd_start, &mut cd_buf)
        .map_err(|e| UnzippyError::runtime(format!("failed reading central directory: {e}")))?;

    let mut entries = Vec::new();
    entries.try_reserve_exact(count_usize).map_err(|_| {
        UnzippyError::rejected(format!(
            "failed to allocate {entry_bytes} bytes for entry table (--max-index-mem {max_index_mem})"
        ))
    })?;

    let mut pos = 0usize;
    for idx in 0..count_usize {
        if pos + CD_MIN_LEN > cd_buf.len() {
            return Err(UnzippyError::rejected(format!(
                "truncated central directory at entry {idx}"
            )));
        }
        if le_u32(&cd_buf, pos) != SIG_CD {
            return Err(UnzippyError::rejected(format!(
                "invalid central directory signature at entry {idx}"
            )));
        }
        let version_made_by = le_u16(&cd_buf, pos + 4);
        let creator_os = (version_made_by >> 8) as u8;
        let flags = le_u16(&cd_buf, pos + 8);
        let method = le_u16(&cd_buf, pos + 10);
        let dos_time = le_u16(&cd_buf, pos + 12);
        let dos_date = le_u16(&cd_buf, pos + 14);
        let crc32 = le_u32(&cd_buf, pos + 16);
        let comp_32 = le_u32(&cd_buf, pos + 20);
        let uncomp_32 = le_u32(&cd_buf, pos + 24);
        let name_len = le_u16(&cd_buf, pos + 28) as usize;
        let extra_len = le_u16(&cd_buf, pos + 30) as usize;
        let comment_len = le_u16(&cd_buf, pos + 32) as usize;
        let disk_start_16 = le_u16(&cd_buf, pos + 34);
        let external_attrs = le_u32(&cd_buf, pos + 38);
        let lh_off_32 = le_u32(&cd_buf, pos + 42);

        let rec_end = pos
            .checked_add(CD_MIN_LEN)
            .and_then(|v| v.checked_add(name_len))
            .and_then(|v| v.checked_add(extra_len))
            .and_then(|v| v.checked_add(comment_len))
            .ok_or_else(|| UnzippyError::rejected("CD record length overflow"))?;
        if rec_end > cd_buf.len() {
            return Err(UnzippyError::rejected(format!(
                "CD record {idx} extends past central directory"
            )));
        }

        let name_start = pos + CD_MIN_LEN;
        let extra_start = name_start + name_len;
        let extra = &cd_buf[extra_start..extra_start + extra_len];

        let mut comp_size = u64::from(comp_32);
        let mut uncomp_size = u64::from(uncomp_32);
        let mut local_header_offset = u64::from(lh_off_32);
        let mut disk_start = u32::from(disk_start_16);
        let mut mtime = None;
        let mut aes_extra = None;

        let mut ep = 0usize;
        while ep + 4 <= extra.len() {
            let tag = le_u16(extra, ep);
            let len = le_u16(extra, ep + 2) as usize;
            ep += 4;
            if ep + len > extra.len() {
                return Err(UnzippyError::rejected(format!(
                    "truncated extra field {tag:#06x} at entry {idx}"
                )));
            }
            let data = &extra[ep..ep + len];
            ep += len;

            match tag {
                0x0001 => {
                    // PKWARE APPNOTE §4.5.3 strict order.
                    let mut zp = 0usize;
                    if uncomp_32 == 0xFFFF_FFFF {
                        if zp + 8 > data.len() {
                            return Err(UnzippyError::rejected("truncated ZIP64 uncomp_size"));
                        }
                        uncomp_size = le_u64(data, zp);
                        zp += 8;
                    }
                    if comp_32 == 0xFFFF_FFFF {
                        if zp + 8 > data.len() {
                            return Err(UnzippyError::rejected("truncated ZIP64 comp_size"));
                        }
                        comp_size = le_u64(data, zp);
                        zp += 8;
                    }
                    if lh_off_32 == 0xFFFF_FFFF {
                        if zp + 8 > data.len() {
                            return Err(UnzippyError::rejected(
                                "truncated ZIP64 local_header_offset",
                            ));
                        }
                        local_header_offset = le_u64(data, zp);
                        zp += 8;
                    }
                    if disk_start_16 == 0xFFFF {
                        if zp + 4 > data.len() {
                            return Err(UnzippyError::rejected("truncated ZIP64 disk_start"));
                        }
                        disk_start = le_u32(data, zp);
                    }
                }
                0x5455 if len >= 5 && (data[0] & 0x01) != 0 => {
                    // Info-ZIP Extended Timestamp (UTC seconds since Unix epoch).
                    let secs = i32::from_le_bytes([data[1], data[2], data[3], data[4]]);
                    if secs >= 0 {
                        mtime = Some(UNIX_EPOCH + Duration::from_secs(secs as u64));
                    }
                }
                0x000A if mtime.is_none() && len >= 32 => {
                    // NTFS extra field (100ns ticks since 1601-01-01 UTC).
                    let mut np = 4usize;
                    while np + 4 <= data.len() {
                        let attr_tag = le_u16(data, np);
                        let attr_len = le_u16(data, np + 2) as usize;
                        np += 4;
                        if np + attr_len > data.len() {
                            break;
                        }
                        if attr_tag == 0x0001 && attr_len >= 8 {
                            let ticks = le_u64(data, np);
                            mtime = ntfs_ticks_to_system_time(ticks);
                            break;
                        }
                        np += attr_len;
                    }
                }
                0x9901 if len == 7 && &data[2..4] == b"AE" => {
                    let version = le_u16(data, 0);
                    let strength = data[4];
                    let actual_method = le_u16(data, 5);
                    if (1..=2).contains(&version) && (1..=3).contains(&strength) {
                        aes_extra = Some(AesExtra {
                            version,
                            strength,
                            actual_method,
                        });
                    }
                }
                _ => {}
            }
        }

        // Reject per-entry multipart references (O35).
        if disk_start != 0 {
            return Err(UnzippyError::rejected(format!(
                "multipart entry (disk_start={disk_start}) at index {idx} is not supported"
            )));
        }
        // Reject unresolved ZIP64 sentinels.
        if (uncomp_32 == 0xFFFF_FFFF && extra.is_empty())
            || (comp_32 == 0xFFFF_FFFF && extra.is_empty())
            || (lh_off_32 == 0xFFFF_FFFF && extra.is_empty())
            || (disk_start_16 == 0xFFFF && extra.is_empty())
        {
            return Err(UnzippyError::rejected(format!(
                "entry {idx} has ZIP64 sentinel without ZIP64 extra field"
            )));
        }

        entries.push(RawEntry {
            name_start,
            name_len,
            flags,
            method,
            crc32,
            comp_size,
            uncomp_size,
            local_header_offset,
            creator_os,
            external_attrs,
            utc_mtime: mtime,
            dos_date,
            dos_time,
            aes_extra,
        });
        pos = rec_end;
    }

    if pos != cd_buf.len() {
        return Err(UnzippyError::rejected(
            "central directory contains trailing garbage bytes",
        ));
    }

    // Verify first entry's LFH signature (exit code 3 on failure, per O14).
    let first_lh = info
        .base_offset
        .checked_add(entries[0].local_header_offset)
        .ok_or_else(|| UnzippyError::rejected("entry 0 local header offset overflow"))?;
    if first_lh
        .checked_add(LFH_LEN as u64)
        .is_none_or(|e| e > info.cd_start)
    {
        return Err(UnzippyError::rejected(
            "entry 0 local header extends past central directory",
        ));
    }
    if read_sig(read_exact_at, first_lh)? != SIG_LFH {
        return Err(UnzippyError::rejected(
            "invalid local file header signature on entry 0",
        ));
    }

    let bytes_used = cd_buf.capacity() + entries.capacity() * std::mem::size_of::<RawEntry>();
    Ok(ValidatedCandidate {
        base_offset: info.base_offset,
        cd_start: info.cd_start,
        cd_buf,
        entries,
        bytes_used,
    })
}

/// Validated LFH header info returned by read-time LFH inspection.
#[derive(Debug, Clone, Copy)]
pub struct VerifiedLfh {
    pub data_offset: u64,
    pub flags: u16,
    pub method: u16,
}

/// Verify an LFH + compressed payload already resident inside a pre-read coalesced slice
/// covering `[buf_start_offset .. buf_start_offset + buf.len())`.
/// Returns `Ok(Some((lfh, rel_data_start, rel_data_end)))` on hit, or `Ok(None)` if the entry
/// extends past `buf` (caller falls back to `read_and_verify_lfh`).
#[allow(clippy::too_many_arguments)]
pub fn verify_lfh_in_slice(
    buf: &[u8],
    buf_start_offset: u64,
    lfh_offset: u64,
    next_lfh_offset: u64,
    cd_method: u16,
    cd_encrypted: bool,
    comp_size: u64,
    entry_name: &str,
) -> Result<Option<(VerifiedLfh, usize, usize)>> {
    if lfh_offset
        .checked_add(LFH_LEN as u64)
        .is_none_or(|e| e > next_lfh_offset)
    {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            "local file header extends past next entry or central directory",
        ));
    }
    if lfh_offset < buf_start_offset {
        return Ok(None);
    }
    let Ok(rel_lfh) = usize::try_from(lfh_offset - buf_start_offset) else {
        return Ok(None);
    };
    let Some(hdr_end) = rel_lfh.checked_add(LFH_LEN) else {
        return Ok(None);
    };
    if hdr_end > buf.len() {
        return Ok(None);
    }
    let lfh = parse_verify_lfh_bytes(
        &buf[rel_lfh..hdr_end],
        lfh_offset,
        next_lfh_offset,
        cd_method,
        cd_encrypted,
        comp_size,
        entry_name,
    )?;
    let Ok(rel_data) = usize::try_from(lfh.data_offset - buf_start_offset) else {
        return Ok(None);
    };
    let Ok(comp_len) = usize::try_from(comp_size) else {
        return Ok(None);
    };
    let Some(rel_end) = rel_data.checked_add(comp_len) else {
        return Ok(None);
    };
    if rel_end <= buf.len() {
        Ok(Some((lfh, rel_data, rel_end)))
    } else {
        Ok(None)
    }
}

/// Read and verify an LFH, optionally coalescing small LFH + compressed payload into `buf`.
/// Returns `Ok((lfh, Some(payload_end_in_buf)))` if the entire payload is already in `buf`,
/// or `Ok((lfh, None))` if caller should read `comp_size` bytes from `lfh.data_offset`.
#[allow(clippy::too_many_arguments)]
pub fn read_and_verify_lfh(
    reader: &ArchiveReader,
    lfh_offset: u64,
    next_lfh_offset: u64,
    cd_method: u16,
    cd_encrypted: bool,
    comp_size: u64,
    entry_name: &str,
    coalesce_buf: Option<&mut [u8]>,
) -> Result<(VerifiedLfh, Option<(usize, usize)>)> {
    if lfh_offset.checked_add(LFH_LEN as u64).is_none_or(|e| e > next_lfh_offset) {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            "local file header extends past next entry or central directory",
        ));
    }
    let region_len = next_lfh_offset - lfh_offset;

    if let Some(buf) = coalesce_buf
        && !buf.is_empty()
    {
        let read_len = (buf.len() as u64).min(region_len) as usize;
        if read_len >= LFH_LEN {
            reader
                .read_exact_at(lfh_offset, &mut buf[..read_len])
                .map_err(|e| {
                    UnzippyError::runtime_entry(entry_name, format!("failed reading LFH: {e}"))
                })?;
            let lfh = parse_verify_lfh_bytes(
                &buf[..LFH_LEN],
                lfh_offset,
                next_lfh_offset,
                cd_method,
                cd_encrypted,
                comp_size,
                entry_name,
            )?;
            let rel_data = (lfh.data_offset - lfh_offset) as usize;
            let rel_end = (rel_data as u64).checked_add(comp_size);
            if let Some(end) = rel_end
                && end <= read_len as u64
            {
                return Ok((lfh, Some((rel_data, end as usize))));
            }
            return Ok((lfh, None));
        }
    }

    let mut hdr = [0u8; LFH_LEN];
    reader.read_exact_at(lfh_offset, &mut hdr).map_err(|e| {
        UnzippyError::runtime_entry(entry_name, format!("failed reading LFH: {e}"))
    })?;
    let lfh = parse_verify_lfh_bytes(
        &hdr,
        lfh_offset,
        next_lfh_offset,
        cd_method,
        cd_encrypted,
        comp_size,
        entry_name,
    )?;
    Ok((lfh, None))
}

fn parse_verify_lfh_bytes(
    hdr: &[u8],
    lfh_offset: u64,
    next_lfh_offset: u64,
    cd_method: u16,
    cd_encrypted: bool,
    comp_size: u64,
    entry_name: &str,
) -> Result<VerifiedLfh> {
    if le_u32(hdr, 0) != SIG_LFH {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            "invalid local file header signature",
        ));
    }
    let flags = le_u16(hdr, 6);
    let method = le_u16(hdr, 8);
    let name_len = le_u16(hdr, 26) as u64;
    let extra_len = le_u16(hdr, 28) as u64;

    if (flags & (FLAG_STRONG_ENCRYPT | FLAG_CD_ENCRYPTED)) != 0 {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            "strong/central-directory encryption is not supported",
        ));
    }
    let lfh_encrypted = (flags & FLAG_ENCRYPTED) != 0;
    if lfh_encrypted != cd_encrypted {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            "LFH encryption flag disagrees with central directory",
        ));
    }
    if method != cd_method {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("LFH compression method {method} disagrees with CD method {cd_method}"),
        ));
    }
    let data_offset = lfh_offset
        .checked_add(LFH_LEN as u64)
        .and_then(|v| v.checked_add(name_len))
        .and_then(|v| v.checked_add(extra_len))
        .ok_or_else(|| UnzippyError::runtime_entry(entry_name, "LFH data offset overflow"))?;
    let data_end = data_offset
        .checked_add(comp_size)
        .ok_or_else(|| UnzippyError::runtime_entry(entry_name, "entry payload end overflow"))?;
    if data_end > next_lfh_offset {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!(
                "entry payload ({data_offset}..{data_end}) overlaps next entry or CD at {next_lfh_offset}"
            ),
        ));
    }

    Ok(VerifiedLfh {
        data_offset,
        flags,
        method,
    })
}

fn ntfs_ticks_to_system_time(ticks: u64) -> Option<SystemTime> {
    // Seconds between 1601-01-01 and 1970-01-01.
    const EPOCH_DIFF_TICKS: u64 = 116_444_736_000_000_000;
    let unix_ticks = ticks.checked_sub(EPOCH_DIFF_TICKS)?;
    let secs = unix_ticks / 10_000_000;
    let nanos = ((unix_ticks % 10_000_000) * 100) as u32;
    UNIX_EPOCH.checked_add(Duration::new(secs, nanos))
}

/// Bounded exact raw `(dos_date, dos_time)` memoization cache for extract and `-l` (Wave 1A-2).
/// Preserves exact OS local-timezone conversion parity (including calendar edge cases like Feb 31
/// and DST transitions) while avoiding repeated OS calls for duplicate DOS timestamps.
pub struct DosTimeCache {
    map: HashMap<u32, Option<SystemTime>>,
    max_entries: usize,
    last_key: u32,
    last_val: Option<SystemTime>,
    has_last: bool,
}

impl DosTimeCache {
    pub const DEFAULT_MAX_ENTRIES: usize = 16_384;

    pub fn new(max_entries: usize) -> Self {
        Self {
            map: HashMap::new(),
            max_entries,
            last_key: 0,
            last_val: None,
            has_last: false,
        }
    }

    #[inline]
    pub fn resolve(&mut self, entry: &RawEntry) -> Option<SystemTime> {
        if let Some(utc) = entry.utc_mtime {
            return Some(utc);
        }
        self.convert(entry.dos_date, entry.dos_time)
    }

    #[inline]
    pub fn convert(&mut self, dos_date: u16, dos_time: u16) -> Option<SystemTime> {
        let key = ((dos_date as u32) << 16) | (dos_time as u32);
        if self.has_last && self.last_key == key {
            return self.last_val;
        }
        if let Some(&val) = self.map.get(&key) {
            self.last_key = key;
            self.last_val = val;
            self.has_last = true;
            return val;
        }
        let val = dos_datetime_to_local_system_time(dos_date, dos_time);
        if self.map.len() < self.max_entries {
            self.map.insert(key, val);
        }
        self.last_key = key;
        self.last_val = val;
        self.has_last = true;
        val
    }
}

/// Convert DOS date/time to UTC `SystemTime`, interpreting the input as LOCAL time
/// per PKWARE APPNOTE §4.4.6 (returns `None` on out-of-range fields).
pub fn dos_datetime_to_local_system_time(dos_date: u16, dos_time: u16) -> Option<SystemTime> {
    let day = (dos_date & 0x1F) as u32;
    let month = ((dos_date >> 5) & 0x0F) as u32;
    let year = ((dos_date >> 9) & 0x7F) as i32 + 1980;
    let sec = ((dos_time & 0x1F) * 2) as u32;
    let min = ((dos_time >> 5) & 0x3F) as u32;
    let hour = ((dos_time >> 11) & 0x1F) as u32;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    local_ymdhms_to_system_time(year, month, day, hour, min, sec)
}

#[cfg(windows)]
fn local_ymdhms_to_system_time(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
) -> Option<SystemTime> {
    DOS_TIME_OS_CALLS.with(|c| c.set(c.get().saturating_add(1)));
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime};
    let local = SYSTEMTIME {
        wYear: year as u16,
        wMonth: month as u16,
        wDayOfWeek: 0,
        wDay: day as u16,
        wHour: hour as u16,
        wMinute: min as u16,
        wSecond: sec as u16,
        wMilliseconds: 0,
    };
    let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut ft: FILETIME = unsafe { std::mem::zeroed() };
    unsafe {
        if TzSpecificLocalTimeToSystemTime(std::ptr::null(), &local, &mut utc) == 0 {
            return None;
        }
        if SystemTimeToFileTime(&utc, &mut ft) == 0 {
            return None;
        }
    }
    let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    ntfs_ticks_to_system_time(ticks)
}

#[cfg(unix)]
fn local_ymdhms_to_system_time(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
) -> Option<SystemTime> {
    DOS_TIME_OS_CALLS.with(|c| c.set(c.get().saturating_add(1)));
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month as i32 - 1;
    tm.tm_mday = day as i32;
    tm.tm_hour = hour as i32;
    tm.tm_min = min as i32;
    tm.tm_sec = sec as i32;
    tm.tm_isdst = -1;
    let t = unsafe { libc::mktime(&mut tm) };
    if t < 0 {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::from_secs(t as u64))
}

/// Decode a ZIP entry filename: UTF-8 when bit 11 is set (reject invalid UTF-8);
/// otherwise accept valid UTF-8 and fall back to CP437.
pub fn decode_entry_name_cow(raw: &[u8], flags: u16) -> Result<Cow<'_, str>> {
    if (flags & FLAG_UTF8) != 0 {
        return std::str::from_utf8(raw)
            .map(Cow::Borrowed)
            .map_err(|_| UnzippyError::rejected("entry name has UTF-8 flag but invalid UTF-8"));
    }
    if let Ok(s) = std::str::from_utf8(raw) {
        return Ok(Cow::Borrowed(s));
    }
    let mut out = String::with_capacity(raw.len());
    for &b in raw {
        out.push(if b < 0x80 {
            b as char
        } else {
            CP437[(b - 0x80) as usize]
        });
    }
    Ok(Cow::Owned(out))
}

pub fn decode_entry_name(raw: &[u8], flags: u16) -> Result<String> {
    decode_entry_name_cow(raw, flags).map(Cow::into_owned)
}

const CP437: [char; 128] = [
    '\u{00C7}', '\u{00FC}', '\u{00E9}', '\u{00E2}', '\u{00E4}', '\u{00E0}', '\u{00E5}', '\u{00E7}',
    '\u{00EA}', '\u{00EB}', '\u{00E8}', '\u{00EF}', '\u{00EE}', '\u{00EC}', '\u{00C4}', '\u{00C5}',
    '\u{00C9}', '\u{00E6}', '\u{00C6}', '\u{00F4}', '\u{00F6}', '\u{00F2}', '\u{00FB}', '\u{00F9}',
    '\u{00FF}', '\u{00D6}', '\u{00DC}', '\u{00A2}', '\u{00A3}', '\u{00A5}', '\u{20A7}', '\u{0192}',
    '\u{00E1}', '\u{00ED}', '\u{00F3}', '\u{00FA}', '\u{00F1}', '\u{00D1}', '\u{00AA}', '\u{00BA}',
    '\u{00BF}', '\u{2310}', '\u{00AC}', '\u{00BD}', '\u{00BC}', '\u{00A1}', '\u{00AB}', '\u{00BB}',
    '\u{2591}', '\u{2592}', '\u{2593}', '\u{2502}', '\u{2524}', '\u{2561}', '\u{2562}', '\u{2556}',
    '\u{2555}', '\u{2563}', '\u{2551}', '\u{2557}', '\u{255D}', '\u{255C}', '\u{255B}', '\u{2510}',
    '\u{2514}', '\u{2534}', '\u{252C}', '\u{251C}', '\u{2500}', '\u{253C}', '\u{255E}', '\u{255F}',
    '\u{255A}', '\u{2554}', '\u{2569}', '\u{2566}', '\u{2560}', '\u{2550}', '\u{256C}', '\u{2567}',
    '\u{2568}', '\u{2564}', '\u{2565}', '\u{2559}', '\u{2558}', '\u{2552}', '\u{2553}', '\u{256B}',
    '\u{256A}', '\u{2518}', '\u{250C}', '\u{2588}', '\u{2584}', '\u{258C}', '\u{2590}', '\u{2580}',
    '\u{03B1}', '\u{00DF}', '\u{0393}', '\u{03C0}', '\u{03A3}', '\u{03C3}', '\u{00B5}', '\u{03C4}',
    '\u{03A6}', '\u{0398}', '\u{03A9}', '\u{03B4}', '\u{221E}', '\u{03C6}', '\u{03B5}', '\u{2229}',
    '\u{2261}', '\u{00B1}', '\u{2265}', '\u{2264}', '\u{2320}', '\u{2321}', '\u{00F7}', '\u{2248}',
    '\u{00B0}', '\u{2219}', '\u{00B7}', '\u{221A}', '\u{207F}', '\u{00B2}', '\u{25A0}', '\u{00A0}',
];

#[cfg(test)]
mod tests {
    use super::*;

    fn make_lfh_entry(method: u16, name: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(LFH_LEN + name.len() + payload.len());
        v.extend_from_slice(&SIG_LFH.to_le_bytes());
        v.extend_from_slice(&20u16.to_le_bytes()); // version needed
        v.extend_from_slice(&0u16.to_le_bytes()); // flags
        v.extend_from_slice(&method.to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes()); // time
        v.extend_from_slice(&0u16.to_le_bytes()); // date
        v.extend_from_slice(&0u32.to_le_bytes()); // crc
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(&(name.len() as u16).to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes()); // extra_len
        v.extend_from_slice(name);
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn verify_lfh_in_slice_coalesced_runs_and_validation() {
        let e1 = make_lfh_entry(METHOD_STORED, b"a.txt", b"hello");
        let e2 = make_lfh_entry(METHOD_DEFLATE, b"b.txt", b"compressed_bytes");
        let mut buf = Vec::new();
        let off1 = 100u64;
        buf.extend_from_slice(&e1);
        let off2 = off1 + e1.len() as u64;
        buf.extend_from_slice(&e2);
        let end2 = off2 + e2.len() as u64;

        let (lfh1, s1, e1_end) =
            verify_lfh_in_slice(&buf, off1, off1, off2, METHOD_STORED, false, 5, "a.txt")
                .unwrap()
                .expect("entry 1 hit");
        assert_eq!(lfh1.data_offset, off1 + LFH_LEN as u64 + 5);
        assert_eq!(&buf[s1..e1_end], b"hello");

        let (lfh2, s2, e2_end) =
            verify_lfh_in_slice(&buf, off1, off2, end2, METHOD_DEFLATE, false, 16, "b.txt")
                .unwrap()
                .expect("entry 2 hit");
        assert_eq!(lfh2.method, METHOD_DEFLATE);
        assert_eq!(&buf[s2..e2_end], b"compressed_bytes");

        // Method mismatch on entry 2 must fail loudly.
        assert!(verify_lfh_in_slice(&buf, off1, off2, end2, METHOD_STORED, false, 16, "b.txt").is_err());

        // Truncated buffer returns Ok(None) so caller falls back to direct read.
        assert!(
            verify_lfh_in_slice(&buf[..buf.len() - 1], off1, off2, end2, METHOD_DEFLATE, false, 16, "b.txt")
                .unwrap()
                .is_none()
        );

        // Corrupt signature on entry 2 must fail loudly.
        let mut bad = buf.clone();
        bad[e1.len()] ^= 0xFF;
        assert!(verify_lfh_in_slice(&bad, off1, off2, end2, METHOD_DEFLATE, false, 16, "b.txt").is_err());

        // Invalid next_lfh_offset < lfh_offset + LFH_LEN must fail loudly.
        assert!(verify_lfh_in_slice(&buf, off1, off1, off1 + 10, METHOD_STORED, false, 5, "a.txt").is_err());
    }

    #[test]
    fn dos_time_cache_parity_and_bounded_memoization() {
        let pack = |y: u16, m: u16, d: u16, h: u16, min: u16, s2: u16| {
            (((y - 1980) << 9) | (m << 5) | d, (h << 11) | (min << 5) | s2)
        };
        let cases: &[(u16, u16)] = &[
            pack(2026, 12, 29, 12, 0, 0),
            pack(2024, 2, 29, 23, 59, 29), // leap day
            pack(2025, 2, 29, 12, 30, 0),  // non-leap Feb 29
            pack(2026, 2, 31, 10, 0, 0),   // Feb 31 edge
            pack(2026, 3, 29, 2, 30, 0),   // DST spring
            pack(2026, 10, 25, 2, 30, 0),  // DST fall
            (0, 0),                        // invalid month/day
        ];
        let mut cache = DosTimeCache::new(4);
        for _ in 0..10 {
            for &(dd, dt) in cases {
                let got = cache.convert(dd, dt);
                let direct = dos_datetime_to_local_system_time(dd, dt);
                assert_eq!(got, direct, "parity mismatch for date={dd:#x} time={dt:#x}");
            }
        }

        // Distinct repeated timestamp should trigger only 1 OS call across 100 lookups.
        let mut cache2 = DosTimeCache::new(64);
        let d = ((2026 - 1980) << 9) | (6 << 5) | 15;
        let t = (14 << 11) | (22 << 5) | 10;
        let c0 = dos_time_os_calls();
        let expected = dos_datetime_to_local_system_time(d, t);
        let c1 = dos_time_os_calls();
        assert_eq!(c1 - c0, 1);
        for _ in 0..100 {
            assert_eq!(cache2.convert(d, t), expected);
        }
        let c2 = dos_time_os_calls();
        assert_eq!(c2 - c1, 1, "100 identical lookups must only invoke OS once");
    }
}
