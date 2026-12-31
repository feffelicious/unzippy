use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use zlib_rs::crc32::crc32_combine;

use crate::codec::{ZstdDecoder, crc32_whole};
use crate::error::{Result, UnzippyError};
use crate::fs::AsyncPositionedHandle;
use crate::io::{ArchiveFile, ArchiveReader};

const STORED_SLICE_BYTES: usize = 4 * 1024 * 1024;
const ZSTD_FRAME_MAGIC: u32 = 0xFD2F_B528;
const ZSTD_SKIPPABLE_MAGIC_MASK: u32 = 0xFFFF_FFF0;
const ZSTD_SKIPPABLE_MAGIC_BASE: u32 = 0x184D_2A50;

/// Metadata for one validated Zstd frame (RFC 8878 §3.1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZstdFrameSpan {
    pub offset: u64,
    pub comp_len: u64,
    pub uncomp_len: u64,
    pub window_bytes: u64,
    pub skippable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParallelCodecOutcome {
    Completed { workers_used: usize },
    FallbackToSerial,
}

fn read_u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn read_u16_le(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

fn read_u64_le(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

/// Strictly walk Zstd frame boundaries per RFC 8878 §3.1.1 (NO magic-byte scanning).
/// Handles:
/// - Skippable frames (`0x184D2A50..=0x184D2A5F`)
/// - Block types per §3.1.1.2: Raw (`0`, advance by `block_size`), RLE (`1`, advance by `1`),
///   Compressed (`2`, advance by `block_size`), Reserved (`3`, reject)
/// - Optional 4-byte `Content_Checksum`
///
/// Returns `Ok(None)` if any frame lacks `Frame_Content_Size`, uses a reserved block type,
/// is malformed, or does not sum to exact `(comp_size, uncomp_size)`.
pub fn walk_zstd_frames(
    reader: &ArchiveReader,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
) -> Result<Option<Vec<ZstdFrameSpan>>> {
    let mut frames = Vec::new();
    let mut pos = 0u64;
    let mut total_uncomp = 0u64;
    let mut hdr = [0u8; 18];
    let mut blk_hdr = [0u8; 3];

    while pos < comp_size {
        if comp_size - pos < 4 {
            return Ok(None);
        }
        if reader
            .read_exact_at(data_offset + pos, &mut hdr[..4])
            .is_err()
        {
            return Ok(None);
        }
        let magic = read_u32_le(&hdr[..4]);

        if (magic & ZSTD_SKIPPABLE_MAGIC_MASK) == ZSTD_SKIPPABLE_MAGIC_BASE {
            if comp_size - pos < 8 {
                return Ok(None);
            }
            if reader
                .read_exact_at(data_offset + pos + 4, &mut hdr[..4])
                .is_err()
            {
                return Ok(None);
            }
            let skip_len = read_u32_le(&hdr[..4]) as u64;
            let frame_len = match skip_len.checked_add(8) {
                Some(v) if v <= comp_size - pos => v,
                _ => return Ok(None),
            };
            frames.push(ZstdFrameSpan {
                offset: pos,
                comp_len: frame_len,
                uncomp_len: 0,
                window_bytes: 0,
                skippable: true,
            });
            pos += frame_len;
            continue;
        }

        if magic != ZSTD_FRAME_MAGIC || comp_size - pos < 5 {
            return Ok(None);
        }

        if reader
            .read_exact_at(data_offset + pos + 4, &mut hdr[..1])
            .is_err()
        {
            return Ok(None);
        }
        let fhd = hdr[0];
        let fcs_flag = (fhd >> 6) & 0x03;
        let single_segment = (fhd & 0x20) != 0;
        let reserved = (fhd & 0x08) != 0;
        let has_checksum = (fhd & 0x04) != 0;
        let dict_id_flag = fhd & 0x03;
        if reserved {
            return Ok(None);
        }

        let win_desc_len = usize::from(!single_segment);
        let dict_id_len = match dict_id_flag {
            0 => 0usize,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        let fcs_len = match fcs_flag {
            0 => usize::from(single_segment),
            1 => 2,
            2 => 4,
            _ => 8,
        };
        // Parallel decode requires every non-skippable frame to declare Frame_Content_Size.
        if fcs_len == 0 {
            return Ok(None);
        }
        let rest_len = win_desc_len + dict_id_len + fcs_len;
        if comp_size - pos < (5 + rest_len) as u64 {
            return Ok(None);
        }
        if reader
            .read_exact_at(data_offset + pos + 5, &mut hdr[..rest_len])
            .is_err()
        {
            return Ok(None);
        }
        let mut cursor = 0usize;
        let mut win_desc = 0u8;
        if win_desc_len == 1 {
            win_desc = hdr[cursor];
            cursor += 1;
        }
        cursor += dict_id_len;
        let fcs = match fcs_len {
            1 => hdr[cursor] as u64,
            2 => read_u16_le(&hdr[cursor..cursor + 2]) as u64 + 256,
            4 => read_u32_le(&hdr[cursor..cursor + 4]) as u64,
            8 => read_u64_le(&hdr[cursor..cursor + 8]),
            _ => unreachable!(),
        };

        let window_bytes = if single_segment {
            fcs
        } else {
            let exponent = (win_desc >> 3) as u32;
            let mantissa = (win_desc & 0x07) as u64;
            let window_log = 10u32.saturating_add(exponent);
            if window_log >= 63 {
                return Ok(None);
            }
            let base = 1u64 << window_log;
            base.saturating_add((base / 8).saturating_mul(mantissa))
        };

        // Walk blocks per RFC 8878 §3.1.1.2.
        let mut bpos = pos + (5 + rest_len) as u64;
        loop {
            if comp_size - bpos < 3 {
                return Ok(None);
            }
            if reader
                .read_exact_at(data_offset + bpos, &mut blk_hdr)
                .is_err()
            {
                return Ok(None);
            }
            let bh = (blk_hdr[0] as u32)
                | ((blk_hdr[1] as u32) << 8)
                | ((blk_hdr[2] as u32) << 16);
            let last_block = (bh & 1) != 0;
            let block_type = (bh >> 1) & 0x03;
            let block_size = (bh >> 3) as u64;
            bpos += 3;

            let payload_len = match block_type {
                0 => block_size, // Raw_Block
                1 => 1,          // RLE_Block: single byte repeated block_size times
                2 => block_size, // Compressed_Block
                _ => return Ok(None), // Reserved_Block
            };
            if payload_len > comp_size - bpos {
                return Ok(None);
            }
            bpos += payload_len;
            if last_block {
                break;
            }
        }
        if has_checksum {
            if comp_size - bpos < 4 {
                return Ok(None);
            }
            bpos += 4;
        }

        let frame_len = bpos - pos;
        total_uncomp = match total_uncomp.checked_add(fcs) {
            Some(v) if v <= uncomp_size => v,
            _ => return Ok(None),
        };
        frames.push(ZstdFrameSpan {
            offset: pos,
            comp_len: frame_len,
            uncomp_len: fcs,
            window_bytes,
            skippable: false,
        });
        pos = bpos;
    }

    if pos != comp_size || total_uncomp != uncomp_size {
        return Ok(None);
    }
    Ok(Some(frames))
}

/// Parallel Stored (method 0) reader + CRC-32 combiner strictly bounded by `pool_budget_bytes`.
#[allow(clippy::too_many_arguments)]
pub fn decode_stored_parallel(
    archive: &ArchiveFile,
    data_offset: u64,
    comp_size: u64,
    expected_crc: u32,
    workers: usize,
    pool_budget_bytes: usize,
    skip_write: bool,
    entry_name: &str,
    cancel: &AtomicBool,
    progress: Option<&AtomicUsize>,
    mut on_chunk: impl FnMut(&[u8]) -> Result<()>,
) -> Result<ParallelCodecOutcome> {
    if workers < 2 || comp_size < (STORED_SLICE_BYTES as u64) * 2 {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    }
    if skip_write {
        let wave_workers = workers.min((comp_size / (STORED_SLICE_BYTES as u64)).max(1) as usize);
        if wave_workers < 2 {
            return Ok(ParallelCodecOutcome::FallbackToSerial);
        }
        let buf_bytes = (pool_budget_bytes / wave_workers).clamp(256 * 1024, 1024 * 1024);
        let align = 64 * 1024u64;
        let mut ranges: Vec<(u64, u64)> = Vec::with_capacity(wave_workers);
        let mut prev_end = 0u64;
        for w in 0..wave_workers {
            let start = prev_end;
            let end = if w + 1 == wave_workers {
                comp_size
            } else {
                let raw = ((w as u64 + 1) * comp_size) / (wave_workers as u64);
                let aligned = (raw / align) * align;
                aligned.max(start).min(comp_size)
            };
            if end > start {
                ranges.push((start, end));
            }
            prev_end = end;
        }
        if ranges.len() < 2 {
            return Ok(ParallelCodecOutcome::FallbackToSerial);
        }
        let eff_workers = ranges.len();
        let mut readers = Vec::with_capacity(eff_workers);
        for _ in 0..eff_workers {
            readers.push(archive.open_worker_handle()?);
        }

        let results: Vec<Result<(u32, u64)>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(eff_workers);
            for (reader, (start, end)) in readers.iter_mut().zip(ranges.iter().copied()) {
                handles.push(s.spawn(move || -> Result<(u32, u64)> {
                    let mut buf = vec![0u8; buf_bytes];
                    let mut hasher = crc32fast::Hasher::new();
                    let mut pos = start;
                    while pos < end {
                        if cancel.load(Ordering::Relaxed) {
                            return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
                        }
                        let want = (end - pos).min(buf_bytes as u64) as usize;
                        reader
                            .read_exact_at(data_offset + pos, &mut buf[..want])
                            .map_err(|e| {
                                UnzippyError::runtime_entry(
                                    entry_name,
                                    format!("read failed: {e}"),
                                )
                            })?;
                        hasher.update(&buf[..want]);
                        pos += want as u64;
                        if let Some(p) = progress {
                            p.fetch_add(want, Ordering::Relaxed);
                        }
                    }
                    Ok((hasher.finalize(), end - start))
                }));
            }
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(UnzippyError::runtime_entry(
                            entry_name,
                            "parallel stored worker panicked",
                        ))
                    })
                })
                .collect()
        });

        let mut running_crc = 0u32;
        let mut total_bytes = 0u64;
        for res in results {
            let (crc, len) = res?;
            running_crc = crc32_combine(running_crc, crc, len);
            total_bytes += len;
        }
        if total_bytes != comp_size {
            return Err(UnzippyError::runtime_entry(
                entry_name,
                format!("stored size mismatch: got {total_bytes}, expected {comp_size}"),
            ));
        }
        if running_crc != expected_crc {
            return Err(UnzippyError::runtime_entry(
                entry_name,
                format!("CRC-32 mismatch: got {running_crc:#010x}, expected {expected_crc:#010x}"),
            ));
        }
        return Ok(ParallelCodecOutcome::Completed {
            workers_used: eff_workers,
        });
    }
    let num_slices = comp_size.div_ceil(STORED_SLICE_BYTES as u64) as usize;
    let slice_bytes = (pool_budget_bytes / workers.max(1))
        .clamp(256 * 1024, STORED_SLICE_BYTES);
    let num_slices_eff = if slice_bytes == STORED_SLICE_BYTES {
        num_slices
    } else {
        comp_size.div_ceil(slice_bytes as u64) as usize
    };
    if num_slices_eff < 2 {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    }
    let wave_workers = workers.min(num_slices_eff);

    let mut readers = Vec::with_capacity(wave_workers);
    for _ in 0..wave_workers {
        readers.push(archive.open_worker_handle()?);
    }

    let mut running_crc = 0u32;
    let mut total_bytes = 0u64;
    let mut slice_idx = 0usize;

    while slice_idx < num_slices_eff {
        if cancel.load(Ordering::Relaxed) {
            return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
        }
        let batch = (num_slices_eff - slice_idx).min(wave_workers);
        let results: Vec<Result<(Vec<u8>, u32)>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(batch);
            for (w, reader) in readers.iter_mut().take(batch).enumerate() {
                let start = ((slice_idx + w) as u64) * (slice_bytes as u64);
                let len = (comp_size - start).min(slice_bytes as u64) as usize;
                let off = data_offset + start;
                handles.push(s.spawn(move || -> Result<(Vec<u8>, u32)> {
                    let mut buf = vec![0u8; len];
                    reader.read_exact_at(off, &mut buf).map_err(|e| {
                        UnzippyError::runtime_entry(entry_name, format!("read failed: {e}"))
                    })?;
                    let crc = crc32_whole(&buf);
                    if skip_write {
                        buf.clear();
                        buf.shrink_to_fit();
                        Ok((Vec::new(), crc))
                    } else {
                        Ok((buf, crc))
                    }
                }));
            }
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(UnzippyError::runtime_entry(
                            entry_name,
                            "parallel stored worker panicked",
                        ))
                    })
                })
                .collect()
        });

        for (w, res) in results.into_iter().enumerate() {
            let (buf, crc) = res?;
            let start = ((slice_idx + w) as u64) * (slice_bytes as u64);
            let len = (comp_size - start).min(slice_bytes as u64);
            if !skip_write {
                on_chunk(&buf)?;
            }
            running_crc = crc32_combine(running_crc, crc, len);
            total_bytes += len;
            if let Some(p) = progress {
                p.fetch_add(len as usize, Ordering::Relaxed);
            }
        }
        slice_idx += batch;
    }

    if total_bytes != comp_size {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("stored size mismatch: got {total_bytes}, expected {comp_size}"),
        ));
    }
    if running_crc != expected_crc {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("CRC-32 mismatch: got {running_crc:#010x}, expected {expected_crc:#010x}"),
        ));
    }
    Ok(ParallelCodecOutcome::Completed {
        workers_used: wave_workers,
    })
}

/// Parallel Stored (method 0) extraction writing directly to independent async positioned handles.
#[allow(clippy::too_many_arguments)]
pub fn decode_stored_parallel_positioned(
    archive: &ArchiveFile,
    data_offset: u64,
    comp_size: u64,
    expected_crc: u32,
    workers: usize,
    pool_budget_bytes: usize,
    handles: &mut [AsyncPositionedHandle],
    entry_name: &str,
    cancel: &AtomicBool,
    progress: Option<&AtomicU64>,
) -> Result<ParallelCodecOutcome> {
    if workers < 2 || handles.len() < 2 || comp_size < (STORED_SLICE_BYTES as u64) * 2 {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    }
    let slice_bytes = (pool_budget_bytes / workers.max(1)).clamp(256 * 1024, STORED_SLICE_BYTES);
    let num_slices = comp_size.div_ceil(slice_bytes as u64) as usize;
    let n_workers = workers.min(handles.len()).min(num_slices);
    if n_workers < 2 {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    }

    let mut readers = Vec::with_capacity(n_workers);
    for _ in 0..n_workers {
        readers.push(archive.open_worker_handle()?);
    }
    let slice_crcs: Mutex<Vec<Option<(u32, u64)>>> = Mutex::new(vec![None; num_slices]);
    let next_slice = AtomicUsize::new(0);
    let first_err: Mutex<Option<UnzippyError>> = Mutex::new(None);
    let failed = AtomicBool::new(false);

    std::thread::scope(|s| {
        for (reader, handle) in readers
            .into_iter()
            .zip(handles.iter_mut().take(n_workers))
        {
            let crcs_ref = &slice_crcs;
            let next_ref = &next_slice;
            let err_ref = &first_err;
            let failed_ref = &failed;
            s.spawn(move || {
                let mut buf = vec![0u8; slice_bytes];
                loop {
                    if failed_ref.load(Ordering::Relaxed) || cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                    if idx >= num_slices {
                        break;
                    }
                    let start = (idx as u64) * (slice_bytes as u64);
                    let len = (comp_size - start).min(slice_bytes as u64) as usize;
                    if let Err(e) = reader.read_exact_at(data_offset + start, &mut buf[..len]) {
                        let mut slot = err_ref.lock().unwrap_or_else(|e| e.into_inner());
                        if slot.is_none() {
                            *slot = Some(UnzippyError::runtime_entry(
                                entry_name,
                                format!("read failed: {e}"),
                            ));
                        }
                        failed_ref.store(true, Ordering::Relaxed);
                        break;
                    }
                    let crc = crc32_whole(&buf[..len]);
                    if let Err(e) = handle.write_all_at(start, &buf[..len], entry_name) {
                        let mut slot = err_ref.lock().unwrap_or_else(|e| e.into_inner());
                        if slot.is_none() {
                            *slot = Some(e);
                        }
                        failed_ref.store(true, Ordering::Relaxed);
                        break;
                    }
                    crcs_ref.lock().unwrap_or_else(|e| e.into_inner())[idx] =
                        Some((crc, len as u64));
                    if let Some(p) = progress {
                        p.fetch_add(len as u64, Ordering::Relaxed);
                    }
                }
            });
        }
    });

    if let Some(e) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(e);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
    }

    let slots = slice_crcs.into_inner().unwrap_or_else(|e| e.into_inner());
    let mut running_crc = 0u32;
    let mut total_bytes = 0u64;
    for slot in slots {
        let Some((crc, len)) = slot else {
            return Err(UnzippyError::runtime_entry(
                entry_name,
                "internal: missing stored slice during parallel positioned write",
            ));
        };
        running_crc = crc32_combine(running_crc, crc, len);
        total_bytes += len;
    }

    if total_bytes != comp_size {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("stored size mismatch: got {total_bytes}, expected {comp_size}"),
        ));
    }
    if running_crc != expected_crc {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("CRC-32 mismatch: got {running_crc:#010x}, expected {expected_crc:#010x}"),
        ));
    }
    Ok(ParallelCodecOutcome::Completed {
        workers_used: n_workers,
    })
}

/// Crate-private positioned sink abstraction for Wave 2C-2 unit/adversarial testing.
trait ZstdPosSink: Send {
    fn write_all_at(&mut self, offset: u64, data: &[u8], entry_name: &str) -> Result<()>;
}

impl ZstdPosSink for AsyncPositionedHandle {
    #[inline]
    fn write_all_at(&mut self, offset: u64, data: &[u8], entry_name: &str) -> Result<()> {
        AsyncPositionedHandle::write_all_at(self, offset, data, entry_name)
    }
}

const ZSTD_IN_BUF_BYTES: usize = 256 * 1024;
const ZSTD_DCTX_OVERHEAD_BYTES: u64 = 256 * 1024;
const ZSTD_POS_COUPLED_OUT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ZstdPosPlan {
    decoupled: bool,
    n_decoders: usize,
    n_writers: usize,
    chunk_bytes: usize,
    total_bufs: usize,
}

impl ZstdPosPlan {
    #[cfg(test)]
    fn peak_bytes(&self, max_win: u64) -> u64 {
        let per_dec = max_win.saturating_add(ZSTD_IN_BUF_BYTES as u64 + ZSTD_DCTX_OVERHEAD_BYTES);
        (self.n_decoders as u64)
            .saturating_mul(per_dec)
            .saturating_add((self.total_bufs as u64).saturating_mul(self.chunk_bytes as u64))
    }
}

/// Joint concurrency and memory planner for Wave 2C-2 parallel multi-frame Zstd positioned writes.
/// Strictly guarantees:
/// - `n_decoders + n_writers <= workers` (decoupled) or `n_decoders == n_writers <= workers` (coupled),
/// - `n_writers <= handles_len`,
/// - `n_decoders * (max_win + 512 KiB) + total_bufs * chunk_bytes <= pool_budget_bytes`.
fn compute_zstd_pos_plan(
    workers: usize,
    handles_len: usize,
    num_frames: usize,
    max_win: u64,
    pool_budget_bytes: usize,
    allow_decoupled: bool,
) -> Option<ZstdPosPlan> {
    if workers < 2 || handles_len < 2 || num_frames < 2 || pool_budget_bytes == 0 {
        return None;
    }
    let per_dec = max_win.saturating_add(ZSTD_IN_BUF_BYTES as u64 + ZSTD_DCTX_OVERHEAD_BYTES);
    let budget = pool_budget_bytes as u64;

    // Wave 2C-2: Decouple decode workers from positioned write handles when enabled (Windows
    // async OVERLAPPED writes gain 1.44x-1.83x; Linux ext4 coupled pwrite stays faster due to
    // L2/L3-local copy_from_user and single-inode i_rwsem). Keep total threads <= `workers`
    // and cap decoder/buffer counts to stay L3-cache-friendly.
    if allow_decoupled && workers > handles_len && workers >= 4 {
        let n_writers = handles_len.min(workers / 2).max(1);
        let max_dec = (workers - n_writers).min(num_frames).min((n_writers * 2).min(8));
        if max_dec >= 2 {
            let mut best: Option<ZstdPosPlan> = None;
            for &chunk_bytes in &[2 * 1024 * 1024usize, 1024 * 1024, 512 * 1024] {
                let min_bufs = (n_writers + 2).min(max_dec + n_writers).max(2);
                let min_buf_cost = (min_bufs as u64).saturating_mul(chunk_bytes as u64);
                let min_total = min_buf_cost.saturating_add(per_dec.saturating_mul(2));
                if budget < min_total {
                    continue;
                }
                let avail_for_dec = budget - min_buf_cost;
                let n_dec = ((avail_for_dec / per_dec) as usize).min(max_dec);
                if n_dec < 2 {
                    continue;
                }
                let rem_for_bufs = budget.saturating_sub((n_dec as u64).saturating_mul(per_dec));
                let max_bufs_by_mem = (rem_for_bufs / (chunk_bytes as u64)) as usize;
                // Keep active output buffers compact (<= 20 MiB at 2 MiB chunks) so decoded
                // chunks stay L3-resident between decoder CRC and writer `WriteFile`/`pwrite`.
                let desired_bufs = (n_dec + n_writers).min(10);
                let total_bufs = max_bufs_by_mem.min(desired_bufs);
                if total_bufs < 2 {
                    continue;
                }
                let cand = ZstdPosPlan {
                    decoupled: true,
                    n_decoders: n_dec,
                    n_writers,
                    chunk_bytes,
                    total_bufs,
                };
                if n_dec == max_dec && total_bufs >= desired_bufs {
                    return Some(cand);
                }
                let take = match best {
                    None => true,
                    Some(prev) => {
                        cand.n_decoders > prev.n_decoders
                            || (cand.n_decoders == prev.n_decoders
                                && cand.chunk_bytes > prev.chunk_bytes)
                    }
                };
                if take {
                    best = Some(cand);
                }
            }
            if best.is_some() {
                return best;
            }
        }
    }

    // Coupled fallback for small thread counts (`workers <= handles_len`) or ultra-tight budgets.
    let mut best_coupled: Option<ZstdPosPlan> = None;
    let max_coupled = workers.min(handles_len).min(num_frames);
    for &chunk_bytes in &[
        ZSTD_POS_COUPLED_OUT_BYTES,
        2 * 1024 * 1024,
        1024 * 1024,
        512 * 1024,
    ] {
        let per_worker = per_dec.saturating_add(chunk_bytes as u64);
        if per_worker == 0 || per_worker > budget {
            continue;
        }
        let n = ((budget / per_worker) as usize).min(max_coupled);
        if n < 2 {
            continue;
        }
        let cand = ZstdPosPlan {
            decoupled: false,
            n_decoders: n,
            n_writers: n,
            chunk_bytes,
            total_bufs: n,
        };
        if n == max_coupled {
            return Some(cand);
        }
        if best_coupled.is_none_or(|prev| cand.n_decoders > prev.n_decoders) {
            best_coupled = Some(cand);
        }
    }
    best_coupled
}

/// Parallel multi-frame Zstd (`method 93`) extraction writing frames directly to async positioned handles.
#[allow(clippy::too_many_arguments)]
pub fn decode_zstd_multiframe_parallel_positioned(
    archive: &ArchiveFile,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    expected_crc: u32,
    workers: usize,
    pool_budget_bytes: usize,
    handles: &mut [AsyncPositionedHandle],
    entry_name: &str,
    cancel: &AtomicBool,
    progress: Option<&AtomicU64>,
) -> Result<ParallelCodecOutcome> {
    decode_zstd_multiframe_parallel_positioned_inner(
        archive,
        data_offset,
        comp_size,
        uncomp_size,
        expected_crc,
        workers,
        pool_budget_bytes,
        cfg!(windows),
        handles,
        entry_name,
        cancel,
        progress,
    )
}

#[allow(clippy::too_many_arguments)]
fn decode_zstd_multiframe_parallel_positioned_inner<S: ZstdPosSink>(
    archive: &ArchiveFile,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    expected_crc: u32,
    workers: usize,
    pool_budget_bytes: usize,
    allow_decoupled: bool,
    handles: &mut [S],
    entry_name: &str,
    cancel: &AtomicBool,
    progress: Option<&AtomicU64>,
) -> Result<ParallelCodecOutcome> {
    if workers < 2 || handles.len() < 2 {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    }
    let walker_reader = archive.open_worker_handle()?;
    let Some(frames) = walk_zstd_frames(&walker_reader, data_offset, comp_size, uncomp_size)? else {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    };
    drop(walker_reader);

    let real_frames: Vec<ZstdFrameSpan> = frames.into_iter().filter(|f| !f.skippable).collect();
    if real_frames.len() < 2 {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    }

    let mut frame_out_offsets = Vec::with_capacity(real_frames.len());
    let mut off_acc = 0u64;
    for f in &real_frames {
        frame_out_offsets.push(off_acc);
        off_acc = match off_acc.checked_add(f.uncomp_len) {
            Some(v) => v,
            None => return Ok(ParallelCodecOutcome::FallbackToSerial),
        };
    }
    if off_acc != uncomp_size {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    }

    let max_win = real_frames.iter().map(|f| f.window_bytes).max().unwrap_or(0);
    let Some(plan) = compute_zstd_pos_plan(
        workers,
        handles.len(),
        real_frames.len(),
        max_win,
        pool_budget_bytes,
        allow_decoupled,
    ) else {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    };

    let window_log_max = (64u32.saturating_sub(max_win.max(1024).leading_zeros())).clamp(10, 31);
    let mut readers = Vec::with_capacity(plan.n_decoders);
    for _ in 0..plan.n_decoders {
        readers.push(archive.open_worker_handle()?);
    }
    let frame_results: Mutex<Vec<Option<(u32, u64)>>> = Mutex::new(vec![None; real_frames.len()]);
    let next_frame = AtomicUsize::new(0);
    let first_err: Mutex<Option<UnzippyError>> = Mutex::new(None);
    let failed = AtomicBool::new(false);
    let bytes_written = AtomicU64::new(0);

    let record_err = |err_ref: &Mutex<Option<UnzippyError>>, failed_ref: &AtomicBool, e: UnzippyError| {
        let mut slot = err_ref.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(e);
        }
        failed_ref.store(true, Ordering::Release);
    };

    if plan.decoupled {
        struct ZstdWriteChunk {
            offset: u64,
            buf: Vec<u8>,
            len: usize,
        }
        struct QueueState {
            free_bufs: Vec<Vec<u8>>,
            unallocated_bufs: usize,
            write_queue: VecDeque<ZstdWriteChunk>,
            active_decoders: usize,
            aborted: bool,
        }
        struct QueueShared {
            mu: Mutex<QueueState>,
            cv_free: Condvar,
            cv_write: Condvar,
        }
        impl QueueShared {
            fn abort_all(&self) {
                let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                g.aborted = true;
                self.cv_free.notify_all();
                self.cv_write.notify_all();
            }

            fn acquire_buf(&self, chunk_bytes: usize, failed: &AtomicBool, cancel: &AtomicBool) -> Option<Vec<u8>> {
                let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if g.aborted || failed.load(Ordering::Acquire) || cancel.load(Ordering::Relaxed) {
                        if !g.aborted {
                            g.aborted = true;
                            self.cv_free.notify_all();
                            self.cv_write.notify_all();
                        }
                        return None;
                    }
                    if let Some(buf) = g.free_bufs.pop() {
                        return Some(buf);
                    }
                    if g.unallocated_bufs > 0 {
                        g.unallocated_bufs -= 1;
                        drop(g);
                        // Parallel first-touch allocation on worker threads, strictly capped at `plan.total_bufs`.
                        return Some(vec![0u8; chunk_bytes]);
                    }
                    let (ng, _) = self
                        .cv_free
                        .wait_timeout(g, std::time::Duration::from_millis(5))
                        .unwrap_or_else(|e| e.into_inner());
                    g = ng;
                }
            }

            fn push_write(&self, chunk: ZstdWriteChunk) {
                let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                g.write_queue.push_back(chunk);
                self.cv_write.notify_one();
            }

            fn pop_write(&self, failed: &AtomicBool, cancel: &AtomicBool) -> Option<ZstdWriteChunk> {
                let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if g.aborted || failed.load(Ordering::Acquire) || cancel.load(Ordering::Relaxed) {
                        if !g.aborted {
                            g.aborted = true;
                            self.cv_free.notify_all();
                            self.cv_write.notify_all();
                        }
                        return None;
                    }
                    if !g.write_queue.is_empty() {
                        // Pop the lowest-offset ready chunk (queue length <= 10) to minimize
                        // filesystem extent fragmentation and VDL/writeback skips.
                        let mut best_i = 0usize;
                        let mut best_off = g.write_queue[0].offset;
                        for (i, c) in g.write_queue.iter().enumerate().skip(1) {
                            if c.offset < best_off {
                                best_off = c.offset;
                                best_i = i;
                            }
                        }
                        return g.write_queue.remove(best_i);
                    }
                    if g.active_decoders == 0 {
                        return None;
                    }
                    let (ng, _) = self
                        .cv_write
                        .wait_timeout(g, std::time::Duration::from_millis(5))
                        .unwrap_or_else(|e| e.into_inner());
                    g = ng;
                }
            }

            fn recycle_buf(&self, buf: Vec<u8>) {
                let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                g.free_bufs.push(buf);
                self.cv_free.notify_one();
            }

            fn finish_decoder(&self) {
                let mut g = self.mu.lock().unwrap_or_else(|e| e.into_inner());
                g.active_decoders = g.active_decoders.saturating_sub(1);
                if g.active_decoders == 0 {
                    self.cv_write.notify_all();
                }
            }
        }
        struct DecoderGuard<'a>(&'a QueueShared);
        impl Drop for DecoderGuard<'_> {
            fn drop(&mut self) {
                self.0.finish_decoder();
            }
        }

        let shared = QueueShared {
            mu: Mutex::new(QueueState {
                free_bufs: Vec::with_capacity(plan.total_bufs),
                unallocated_bufs: plan.total_bufs,
                write_queue: VecDeque::with_capacity(plan.total_bufs),
                active_decoders: plan.n_decoders,
                aborted: false,
            }),
            cv_free: Condvar::new(),
            cv_write: Condvar::new(),
        };

        std::thread::scope(|s| {
            // Spawn `plan.n_writers` dedicated positioned writer threads.
            for handle in handles.iter_mut().take(plan.n_writers) {
                let shared_ref = &shared;
                let err_ref = &first_err;
                let failed_ref = &failed;
                let written_ref = &bytes_written;
                s.spawn(move || {
                    while let Some(chunk) = shared_ref.pop_write(failed_ref, cancel) {
                        if let Err(e) =
                            handle.write_all_at(chunk.offset, &chunk.buf[..chunk.len], entry_name)
                        {
                            record_err(err_ref, failed_ref, e);
                            shared_ref.abort_all();
                            break;
                        }
                        written_ref.fetch_add(chunk.len as u64, Ordering::Relaxed);
                        if let Some(p) = progress {
                            p.fetch_add(chunk.len as u64, Ordering::Relaxed);
                        }
                        shared_ref.recycle_buf(chunk.buf);
                    }
                });
            }

            // Spawn `plan.n_decoders` Zstd decode worker threads.
            for reader in readers {
                let frames_ref = &real_frames;
                let offsets_ref = &frame_out_offsets;
                let results_ref = &frame_results;
                let next_ref = &next_frame;
                let err_ref = &first_err;
                let failed_ref = &failed;
                let shared_ref = &shared;
                let chunk_bytes = plan.chunk_bytes;
                s.spawn(move || {
                    let _done_guard = DecoderGuard(shared_ref);
                    let mut dec = match ZstdDecoder::new() {
                        Ok(d) => d,
                        Err(e) => {
                            record_err(err_ref, failed_ref, e);
                            shared_ref.abort_all();
                            return;
                        }
                    };
                    if let Err(e) = dec.set_window_log_max(window_log_max, entry_name) {
                        record_err(err_ref, failed_ref, e);
                        shared_ref.abort_all();
                        return;
                    }
                    let mut in_buf = vec![0u8; ZSTD_IN_BUF_BYTES];

                    let mut run_frame =
                        |frame: ZstdFrameSpan, frame_out_off: u64| -> Result<(u32, u64)> {
                            let mut hasher = crc32fast::Hasher::new();
                            let mut in_rem = frame.comp_len;
                            let mut in_pos = 0usize;
                            let mut in_len = 0usize;
                            let mut cur_off = data_offset + frame.offset;
                            let mut produced_total = 0u64;
                            let mut queued_off = 0u64;
                            let mut out_buf = shared_ref
                                .acquire_buf(chunk_bytes, failed_ref, cancel)
                                .ok_or_else(|| {
                                    UnzippyError::runtime_entry(entry_name, "cancelled")
                                })?;
                            let mut filled = 0usize;
                            let mut done = false;

                            while !done {
                                if failed_ref.load(Ordering::Acquire)
                                    || cancel.load(Ordering::Relaxed)
                                {
                                    return Err(UnzippyError::runtime_entry(
                                        entry_name,
                                        "cancelled",
                                    ));
                                }
                                if in_pos == in_len && in_rem > 0 {
                                    let want = (in_buf.len() as u64).min(in_rem) as usize;
                                    reader.read_exact_at(cur_off, &mut in_buf[..want]).map_err(
                                        |e| {
                                            UnzippyError::runtime_entry(
                                                entry_name,
                                                format!("read failed: {e}"),
                                            )
                                        },
                                    )?;
                                    cur_off += want as u64;
                                    in_rem -= want as u64;
                                    in_pos = 0;
                                    in_len = want;
                                }
                                let (consumed, produced, hint) = dec.stream_step(
                                    &in_buf[in_pos..in_len],
                                    &mut out_buf[filled..],
                                    entry_name,
                                )?;
                                in_pos += consumed;
                                if produced > 0 {
                                    produced_total = produced_total.saturating_add(produced as u64);
                                    if produced_total > frame.uncomp_len {
                                        return Err(UnzippyError::runtime_entry(
                                            entry_name,
                                            "Zstd frame exceeded declared Frame_Content_Size",
                                        ));
                                    }
                                    filled += produced;
                                    if filled == out_buf.len() {
                                        let write_off = frame_out_off + queued_off;
                                        let write_end =
                                            write_off.checked_add(filled as u64).ok_or_else(
                                                || {
                                                    UnzippyError::runtime_entry(
                                                        entry_name,
                                                        "Zstd positioned offset overflow",
                                                    )
                                                },
                                            )?;
                                        if write_end > uncomp_size {
                                            return Err(UnzippyError::runtime_entry(
                                                entry_name,
                                                "Zstd positioned write exceeds declared size",
                                            ));
                                        }
                                        hasher.update(&out_buf[..filled]);
                                        let full_buf = std::mem::take(&mut out_buf);
                                        shared_ref.push_write(ZstdWriteChunk {
                                            offset: write_off,
                                            buf: full_buf,
                                            len: filled,
                                        });
                                        queued_off += filled as u64;
                                        filled = 0;
                                        if !(hint == 0 && in_rem == 0 && in_pos == in_len) {
                                            out_buf = shared_ref
                                                .acquire_buf(chunk_bytes, failed_ref, cancel)
                                                .ok_or_else(|| {
                                                    UnzippyError::runtime_entry(
                                                        entry_name,
                                                        "cancelled",
                                                    )
                                                })?;
                                        }
                                    }
                                }
                                if hint == 0 && in_rem == 0 && in_pos == in_len {
                                    done = true;
                                } else if consumed == 0
                                    && produced == 0
                                    && in_rem == 0
                                    && in_pos == in_len
                                {
                                    return Err(UnzippyError::runtime_entry(
                                        entry_name,
                                        "truncated Zstd frame",
                                    ));
                                }
                            }

                            if filled > 0 {
                                let write_off = frame_out_off + queued_off;
                                let write_end =
                                    write_off.checked_add(filled as u64).ok_or_else(|| {
                                        UnzippyError::runtime_entry(
                                            entry_name,
                                            "Zstd positioned offset overflow",
                                        )
                                    })?;
                                if write_end > uncomp_size {
                                    return Err(UnzippyError::runtime_entry(
                                        entry_name,
                                        "Zstd positioned write exceeds declared size",
                                    ));
                                }
                                hasher.update(&out_buf[..filled]);
                                shared_ref.push_write(ZstdWriteChunk {
                                    offset: write_off,
                                    buf: out_buf,
                                    len: filled,
                                });
                            } else if !out_buf.is_empty() {
                                shared_ref.recycle_buf(out_buf);
                            }

                            if produced_total != frame.uncomp_len {
                                return Err(UnzippyError::runtime_entry(
                                    entry_name,
                                    "Zstd frame output size mismatch",
                                ));
                            }
                            Ok((hasher.finalize(), produced_total))
                        };

                    loop {
                        if failed_ref.load(Ordering::Acquire) || cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= frames_ref.len() {
                            break;
                        }
                        match run_frame(frames_ref[idx], offsets_ref[idx]) {
                            Ok(pair) => {
                                results_ref.lock().unwrap_or_else(|e| e.into_inner())[idx] =
                                    Some(pair);
                            }
                            Err(e) => {
                                record_err(err_ref, failed_ref, e);
                                shared_ref.abort_all();
                                break;
                            }
                        }
                    }
                });
            }
        });
    } else {
        std::thread::scope(|s| {
            for (reader, handle) in readers
                .into_iter()
                .zip(handles.iter_mut().take(plan.n_writers))
            {
                let frames_ref = &real_frames;
                let offsets_ref = &frame_out_offsets;
                let results_ref = &frame_results;
                let next_ref = &next_frame;
                let err_ref = &first_err;
                let failed_ref = &failed;
                let written_ref = &bytes_written;
                let chunk_bytes = plan.chunk_bytes;
                s.spawn(move || {
                    let mut dec = match ZstdDecoder::new() {
                        Ok(d) => d,
                        Err(e) => {
                            record_err(err_ref, failed_ref, e);
                            return;
                        }
                    };
                    if let Err(e) = dec.set_window_log_max(window_log_max, entry_name) {
                        record_err(err_ref, failed_ref, e);
                        return;
                    }
                    let mut in_buf = vec![0u8; ZSTD_IN_BUF_BYTES];
                    let mut out_buf = vec![0u8; chunk_bytes];

                    let mut run_frame =
                        |frame: ZstdFrameSpan, frame_out_off: u64| -> Result<(u32, u64)> {
                            let mut hasher = crc32fast::Hasher::new();
                            let mut in_rem = frame.comp_len;
                            let mut in_pos = 0usize;
                            let mut in_len = 0usize;
                            let mut cur_off = data_offset + frame.offset;
                            let mut produced_total = 0u64;
                            let mut written = 0u64;
                            let mut filled = 0usize;
                            let mut done = false;

                            while !done {
                                if failed_ref.load(Ordering::Acquire)
                                    || cancel.load(Ordering::Relaxed)
                                {
                                    return Err(UnzippyError::runtime_entry(
                                        entry_name,
                                        "cancelled",
                                    ));
                                }
                                if in_pos == in_len && in_rem > 0 {
                                    let want = (in_buf.len() as u64).min(in_rem) as usize;
                                    reader.read_exact_at(cur_off, &mut in_buf[..want]).map_err(
                                        |e| {
                                            UnzippyError::runtime_entry(
                                                entry_name,
                                                format!("read failed: {e}"),
                                            )
                                        },
                                    )?;
                                    cur_off += want as u64;
                                    in_rem -= want as u64;
                                    in_pos = 0;
                                    in_len = want;
                                }
                                let (consumed, produced, hint) = dec.stream_step(
                                    &in_buf[in_pos..in_len],
                                    &mut out_buf[filled..],
                                    entry_name,
                                )?;
                                in_pos += consumed;
                                if produced > 0 {
                                    produced_total = produced_total.saturating_add(produced as u64);
                                    if produced_total > frame.uncomp_len {
                                        return Err(UnzippyError::runtime_entry(
                                            entry_name,
                                            "Zstd frame exceeded declared Frame_Content_Size",
                                        ));
                                    }
                                    filled += produced;
                                    if filled == out_buf.len() {
                                        hasher.update(&out_buf[..filled]);
                                        handle.write_all_at(
                                            frame_out_off + written,
                                            &out_buf[..filled],
                                            entry_name,
                                        )?;
                                        written += filled as u64;
                                        written_ref.fetch_add(filled as u64, Ordering::Relaxed);
                                        if let Some(p) = progress {
                                            p.fetch_add(filled as u64, Ordering::Relaxed);
                                        }
                                        filled = 0;
                                    }
                                }
                                if hint == 0 && in_rem == 0 && in_pos == in_len {
                                    done = true;
                                } else if consumed == 0
                                    && produced == 0
                                    && in_rem == 0
                                    && in_pos == in_len
                                {
                                    return Err(UnzippyError::runtime_entry(
                                        entry_name,
                                        "truncated Zstd frame",
                                    ));
                                }
                            }

                            if filled > 0 {
                                hasher.update(&out_buf[..filled]);
                                handle.write_all_at(
                                    frame_out_off + written,
                                    &out_buf[..filled],
                                    entry_name,
                                )?;
                                written_ref.fetch_add(filled as u64, Ordering::Relaxed);
                                if let Some(p) = progress {
                                    p.fetch_add(filled as u64, Ordering::Relaxed);
                                }
                            }
                            if produced_total != frame.uncomp_len {
                                return Err(UnzippyError::runtime_entry(
                                    entry_name,
                                    "Zstd frame output size mismatch",
                                ));
                            }
                            Ok((hasher.finalize(), produced_total))
                        };

                    loop {
                        if failed_ref.load(Ordering::Acquire) || cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= frames_ref.len() {
                            break;
                        }
                        match run_frame(frames_ref[idx], offsets_ref[idx]) {
                            Ok(pair) => {
                                results_ref.lock().unwrap_or_else(|e| e.into_inner())[idx] =
                                    Some(pair);
                            }
                            Err(e) => {
                                record_err(err_ref, failed_ref, e);
                                break;
                            }
                        }
                    }
                });
            }
        });
    }

    if let Some(e) = first_err.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(e);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
    }

    let results = frame_results.into_inner().unwrap_or_else(|e| e.into_inner());
    let mut running_crc = 0u32;
    let mut total_out = 0u64;
    for res in results {
        let Some((fcrc, flen)) = res else {
            return Err(UnzippyError::runtime_entry(
                entry_name,
                "internal: missing Zstd frame during parallel positioned write",
            ));
        };
        running_crc = crc32_combine(running_crc, fcrc, flen);
        total_out += flen;
    }

    if total_out != uncomp_size || bytes_written.load(Ordering::Relaxed) != uncomp_size {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("Zstd size mismatch: got {total_out}, expected {uncomp_size}"),
        ));
    }
    if running_crc != expected_crc {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("CRC-32 mismatch: got {running_crc:#010x}, expected {expected_crc:#010x}"),
        ));
    }
    let workers_used = if plan.decoupled {
        plan.n_decoders + plan.n_writers
    } else {
        plan.n_decoders
    };
    Ok(ParallelCodecOutcome::Completed { workers_used })
}

/// Parallel multi-frame Zstd (`method 93`) verification (`-t`) and bounded extraction.
/// In `-t` mode, each worker holds only one frame's bounded `DCtx` + streaming buffers.
/// In extract mode, parallel decode proceeds only if every frame's `uncomp_len` fits inside
/// its permit slot.
#[allow(clippy::too_many_arguments)]
pub fn decode_zstd_multiframe_parallel(
    archive: &ArchiveFile,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    expected_crc: u32,
    workers: usize,
    pool_budget_bytes: usize,
    skip_write: bool,
    entry_name: &str,
    cancel: &AtomicBool,
    mut on_chunk: impl FnMut(&[u8]) -> Result<()>,
) -> Result<ParallelCodecOutcome> {
    if workers < 2 {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    }
    let walker_reader = archive.open_worker_handle()?;
    let Some(frames) = walk_zstd_frames(&walker_reader, data_offset, comp_size, uncomp_size)? else {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    };
    drop(walker_reader);

    let real_frames: Vec<ZstdFrameSpan> = frames.into_iter().filter(|f| !f.skippable).collect();
    if real_frames.len() < 2 {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    }

    // Check per-frame memory bounds against `pool_budget_bytes`.
    let max_win = real_frames.iter().map(|f| f.window_bytes).max().unwrap_or(0);
    let max_out = real_frames.iter().map(|f| f.uncomp_len).max().unwrap_or(0);
    let per_worker_need = if skip_write {
        max_win.saturating_add(512 * 1024)
    } else {
        max_win.saturating_add(max_out).saturating_add(512 * 1024)
    };
    if per_worker_need == 0 || per_worker_need > pool_budget_bytes as u64 {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    }
    let wave_workers = workers
        .min(real_frames.len())
        .min((pool_budget_bytes as u64 / per_worker_need) as usize);
    if wave_workers < 2 {
        return Ok(ParallelCodecOutcome::FallbackToSerial);
    }

    let window_log_max = (64u32.saturating_sub(max_win.max(1024).leading_zeros())).clamp(10, 31);
    let next_idx = AtomicUsize::new(0);
    let mut readers = Vec::with_capacity(wave_workers);
    for _ in 0..wave_workers {
        readers.push(archive.open_worker_handle()?);
    }

    let mut running_crc = 0u32;
    let mut total_out = 0u64;
    let mut batch_start = 0usize;

    while batch_start < real_frames.len() {
        if cancel.load(Ordering::Relaxed) {
            return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
        }
        let batch_len = (real_frames.len() - batch_start).min(wave_workers);
        let batch_slice = &real_frames[batch_start..batch_start + batch_len];
        let _ = &next_idx;

        let results: Vec<Result<(u32, u64, Vec<u8>)>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(batch_len);
            for (w, reader) in readers.iter_mut().take(batch_len).enumerate() {
                let frame = batch_slice[w];
                let off = data_offset + frame.offset;
                handles.push(s.spawn(move || -> Result<(u32, u64, Vec<u8>)> {
                    let mut dec = ZstdDecoder::new()?;
                    dec.set_window_log_max(window_log_max, entry_name)?;
                    let mut in_buf = vec![0u8; 256 * 1024];
                    let mut out_buf = vec![0u8; 256 * 1024];
                    let mut full_out = if skip_write {
                        Vec::new()
                    } else {
                        Vec::with_capacity(frame.uncomp_len as usize)
                    };
                    let mut hasher = crc32fast::Hasher::new();
                    let mut in_rem = frame.comp_len;
                    let mut in_pos = 0usize;
                    let mut in_len = 0usize;
                    let mut cur_off = off;
                    let mut produced_total = 0u64;
                    let mut done = false;

                    while !done {
                        if cancel.load(Ordering::Relaxed) {
                            return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
                        }
                        if in_pos == in_len && in_rem > 0 {
                            let want = (in_buf.len() as u64).min(in_rem) as usize;
                            reader.read_exact_at(cur_off, &mut in_buf[..want]).map_err(|e| {
                                UnzippyError::runtime_entry(entry_name, format!("read failed: {e}"))
                            })?;
                            cur_off += want as u64;
                            in_rem -= want as u64;
                            in_pos = 0;
                            in_len = want;
                        }
                        let (consumed, produced, hint) = dec.stream_step(
                            &in_buf[in_pos..in_len],
                            &mut out_buf,
                            entry_name,
                        )?;
                        in_pos += consumed;
                        if produced > 0 {
                            produced_total = produced_total.saturating_add(produced as u64);
                            if produced_total > frame.uncomp_len {
                                return Err(UnzippyError::runtime_entry(
                                    entry_name,
                                    "Zstd frame exceeded declared Frame_Content_Size",
                                ));
                            }
                            hasher.update(&out_buf[..produced]);
                            if !skip_write {
                                full_out.extend_from_slice(&out_buf[..produced]);
                            }
                        }
                        if hint == 0 && in_rem == 0 && in_pos == in_len {
                            done = true;
                        } else if consumed == 0 && produced == 0 && in_rem == 0 && in_pos == in_len {
                            return Err(UnzippyError::runtime_entry(
                                entry_name,
                                "truncated Zstd frame",
                            ));
                        }
                    }

                    if produced_total != frame.uncomp_len {
                        return Err(UnzippyError::runtime_entry(
                            entry_name,
                            "Zstd frame output size mismatch",
                        ));
                    }
                    Ok((hasher.finalize(), produced_total, full_out))
                }));
            }
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(UnzippyError::runtime_entry(
                            entry_name,
                            "parallel Zstd worker panicked",
                        ))
                    })
                })
                .collect()
        });

        for res in results {
            let (fcrc, flen, fbuf) = res?;
            if !skip_write && !fbuf.is_empty() {
                on_chunk(&fbuf)?;
            }
            running_crc = crc32_combine(running_crc, fcrc, flen);
            total_out += flen;
        }
        batch_start += batch_len;
    }

    if total_out != uncomp_size {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("Zstd size mismatch: got {total_out}, expected {uncomp_size}"),
        ));
    }
    if running_crc != expected_crc {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("CRC-32 mismatch: got {running_crc:#010x}, expected {expected_crc:#010x}"),
        ));
    }
    Ok(ParallelCodecOutcome::Completed {
        workers_used: wave_workers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zstd_walker_handles_rle_blocks_and_rejects_reserved() {
        // Build a synthetic Zstd frame containing:
        //   Magic (4B) + FHD (1B: single_segment=1, fcs_flag=0 -> 1B FCS) + FCS (1B = 100)
        //   + RLE block header (last=1, type=1, size=100) + 1 payload byte (0x41)
        let mut buf = Vec::new();
        buf.extend_from_slice(&ZSTD_FRAME_MAGIC.to_le_bytes());
        buf.push(0x20); // Single_Segment=1, FCS_Flag=0 (1-byte FCS)
        buf.push(100); // FCS = 100
        let bh: u32 = 1 | (1 << 1) | (100 << 3); // last=1, type=RLE(1), size=100
        buf.extend_from_slice(&bh.to_le_bytes()[..3]);
        buf.push(0x41); // RLE payload = 1 byte!
        // Append a second identical frame.
        let frame1_len = buf.len() as u64;
        buf.extend_from_within(0..frame1_len as usize);

        let p1 = std::env::temp_dir().join(format!("unzippy-zstd-rle-{}.bin", std::process::id()));
        std::fs::write(&p1, &buf).unwrap();
        let archive = ArchiveFile::open(&p1).unwrap();
        let reader = archive.open_worker_handle().unwrap();

        let frames = walk_zstd_frames(&reader, 0, buf.len() as u64, 200)
            .unwrap()
            .expect("RLE multi-frame should parse cleanly");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].comp_len, frame1_len);
        assert_eq!(frames[0].uncomp_len, 100);
        assert_eq!(frames[1].offset, frame1_len);
        drop(reader);
        drop(archive);
        let _ = std::fs::remove_file(&p1);

        // Now flip Block_Type to Reserved (3) -> must reject cleanly.
        let bad_bh: u32 = 1 | (3 << 1) | (100 << 3);
        let mut bad = buf.clone();
        bad[6..9].copy_from_slice(&bad_bh.to_le_bytes()[..3]);
        let p2 = std::env::temp_dir().join(format!("unzippy-zstd-bad-{}.bin", std::process::id()));
        std::fs::write(&p2, &bad).unwrap();
        let a2 = ArchiveFile::open(&p2).unwrap();
        let r2 = a2.open_worker_handle().unwrap();
        assert!(walk_zstd_frames(&r2, 0, bad.len() as u64, 200).unwrap().is_none());
        drop(r2);
        drop(a2);
        let _ = std::fs::remove_file(&p2);
    }

    #[test]
    fn wave2c2_zstd_pos_plan_respects_thread_and_memory_budgets_exhaustively() {
        for &workers in &[1usize, 2, 3, 4, 6, 8, 12, 16] {
            for &handles in &[1usize, 2, 4] {
                for &frames in &[1usize, 2, 4, 16] {
                    for &max_win in &[64 * 1024u64, 2 * 1024 * 1024, 4 * 1024 * 1024, 8 * 1024 * 1024]
                    {
                        for &budget in &[
                            2 * 1024 * 1024usize,
                            8 * 1024 * 1024,
                            16 * 1024 * 1024,
                            24 * 1024 * 1024,
                            32 * 1024 * 1024,
                            64 * 1024 * 1024,
                            256 * 1024 * 1024,
                            500 * 1024 * 1024,
                        ] {
                            for &allow_decoupled in &[false, true] {
                                if let Some(plan) = compute_zstd_pos_plan(
                                    workers,
                                    handles,
                                    frames,
                                    max_win,
                                    budget,
                                    allow_decoupled,
                                ) {
                                    assert!(
                                        plan.peak_bytes(max_win) <= budget as u64,
                                        "budget exceeded: plan={plan:?} peak={} budget={budget} max_win={max_win}",
                                        plan.peak_bytes(max_win)
                                    );
                                    assert!(plan.n_writers >= 1 && plan.n_writers <= handles);
                                    assert!(plan.n_decoders >= 2 && plan.n_decoders <= frames);
                                    let total_threads = if plan.decoupled {
                                        plan.n_decoders + plan.n_writers
                                    } else {
                                        plan.n_decoders
                                    };
                                    assert!(
                                        total_threads <= workers,
                                        "threads exceeded: plan={plan:?} workers={workers}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        // Verify 16T and 8T hosts decouple cleanly under default 500 MiB / 256 MiB budgets.
        let p16 = compute_zstd_pos_plan(16, 4, 16, 4 * 1024 * 1024, 500 * 1024 * 1024, true)
            .unwrap();
        assert!(p16.decoupled);
        assert_eq!(p16.n_writers, 4);
        assert_eq!(p16.n_decoders, 8);
        assert!(p16.n_decoders + p16.n_writers <= 16);

        let p8 = compute_zstd_pos_plan(8, 4, 16, 4 * 1024 * 1024, 256 * 1024 * 1024, true)
            .unwrap();
        assert!(p8.decoupled);
        assert_eq!(p8.n_writers, 4);
        assert_eq!(p8.n_decoders, 4);

        let p_coupled =
            compute_zstd_pos_plan(16, 4, 16, 4 * 1024 * 1024, 500 * 1024 * 1024, false).unwrap();
        assert!(!p_coupled.decoupled);
        assert_eq!(p_coupled.n_decoders, 4);
        assert_eq!(p_coupled.n_writers, 4);
    }

    struct MockZstdSinkState {
        buf: Mutex<Vec<u8>>,
        extents: Mutex<Vec<(u64, u64)>>,
        fail_after_writes: Option<usize>,
        writes_seen: AtomicUsize,
        delay_offset_zero_ms: u64,
        cancel_after_writes: Option<(usize, std::sync::Arc<AtomicBool>)>,
    }

    struct MockZstdSink {
        state: std::sync::Arc<MockZstdSinkState>,
    }

    impl ZstdPosSink for MockZstdSink {
        fn write_all_at(&mut self, offset: u64, data: &[u8], entry_name: &str) -> Result<()> {
            let n = self.state.writes_seen.fetch_add(1, Ordering::Relaxed);
            if let Some((limit, ref flag)) = self.state.cancel_after_writes
                && n >= limit
            {
                flag.store(true, Ordering::Relaxed);
            }
            if let Some(fail_at) = self.state.fail_after_writes
                && n >= fail_at
            {
                return Err(UnzippyError::runtime_entry(entry_name, "simulated ENOSPC"));
            }
            if self.state.delay_offset_zero_ms > 0 && offset == 0 {
                std::thread::sleep(std::time::Duration::from_millis(
                    self.state.delay_offset_zero_ms,
                ));
            }
            let start = offset as usize;
            let end = start + data.len();
            {
                let mut g = self.state.buf.lock().unwrap();
                if g.len() < end {
                    g.resize(end, 0);
                }
                g[start..end].copy_from_slice(data);
            }
            self.state
                .extents
                .lock()
                .unwrap()
                .push((offset, offset + data.len() as u64));
            Ok(())
        }
    }

    fn build_multiframe_zstd_stream(num_frames: usize, frame_len: usize) -> (Vec<u8>, Vec<u8>) {
        let mut plain = Vec::with_capacity(num_frames * frame_len);
        let mut comp = Vec::new();
        let mut rng = 0xCAFE_BABE_1234_5678u64;
        for f in 0..num_frames {
            let mut frame_plain = vec![0u8; frame_len];
            for (i, b) in frame_plain.iter_mut().enumerate() {
                if i % 64 < 48 {
                    *b = ((i + f * 17) & 0xFF) as u8;
                } else {
                    rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                    *b = (rng >> 56) as u8;
                }
            }
            let bound = zstd_safe::compress_bound(frame_plain.len());
            let mut dst = vec![0u8; bound];
            let n = zstd_safe::compress(&mut dst, &frame_plain, 1).unwrap();
            comp.extend_from_slice(&dst[..n]);
            plain.extend_from_slice(&frame_plain);
        }
        (plain, comp)
    }

    #[test]
    fn wave2c2_decoupled_zstd_positioned_out_of_order_exact_bytes_and_tight_budget() {
        let (plain, comp) = build_multiframe_zstd_stream(8, 3 * 1024 * 1024);
        let crc = crc32_whole(&plain);
        let p = std::env::temp_dir().join(format!(
            "unzippy-wave2c2-ok-{}.zst",
            std::process::id()
        ));
        std::fs::write(&p, &comp).unwrap();
        let archive = ArchiveFile::open(&p).unwrap();

        // 1) Normal decoupled run (10 workers -> 6 decoders + 4 writers) with artificial delay at offset 0.
        let state = std::sync::Arc::new(MockZstdSinkState {
            buf: Mutex::new(Vec::new()),
            extents: Mutex::new(Vec::new()),
            fail_after_writes: None,
            writes_seen: AtomicUsize::new(0),
            delay_offset_zero_ms: 25,
            cancel_after_writes: None,
        });
        let mut sinks: Vec<MockZstdSink> = (0..4)
            .map(|_| MockZstdSink {
                state: state.clone(),
            })
            .collect();
        let cancel = AtomicBool::new(false);
        let progress = AtomicU64::new(0);
        let outcome = decode_zstd_multiframe_parallel_positioned_inner(
            &archive,
            0,
            comp.len() as u64,
            plain.len() as u64,
            crc,
            10,
            128 * 1024 * 1024,
            true,
            &mut sinks,
            "multiframe.zst",
            &cancel,
            Some(&progress),
        )
        .unwrap();
        assert_eq!(
            outcome,
            ParallelCodecOutcome::Completed { workers_used: 10 }
        );
        assert_eq!(progress.load(Ordering::Relaxed), plain.len() as u64);
        let got = state.buf.lock().unwrap().clone();
        assert_eq!(got, plain);
        let mut exts = state.extents.lock().unwrap().clone();
        exts.sort_by_key(|&(s, _)| s);
        let mut cursor = 0u64;
        for (s, e) in exts {
            assert_eq!(s, cursor, "gap or overlap in positioned Zstd extents");
            cursor = e;
        }
        assert_eq!(cursor, plain.len() as u64);

        // 2) Tight budget (16 MiB) where buffer pool is small -> still completes with exact bytes & no deadlock.
        let state_tight = std::sync::Arc::new(MockZstdSinkState {
            buf: Mutex::new(Vec::new()),
            extents: Mutex::new(Vec::new()),
            fail_after_writes: None,
            writes_seen: AtomicUsize::new(0),
            delay_offset_zero_ms: 0,
            cancel_after_writes: None,
        });
        let mut sinks_tight: Vec<MockZstdSink> = (0..4)
            .map(|_| MockZstdSink {
                state: state_tight.clone(),
            })
            .collect();
        let outcome_tight = decode_zstd_multiframe_parallel_positioned_inner(
            &archive,
            0,
            comp.len() as u64,
            plain.len() as u64,
            crc,
            12,
            16 * 1024 * 1024,
            true,
            &mut sinks_tight,
            "multiframe_tight.zst",
            &cancel,
            None,
        )
        .unwrap();
        assert!(matches!(
            outcome_tight,
            ParallelCodecOutcome::Completed { .. }
        ));
        assert_eq!(*state_tight.buf.lock().unwrap(), plain);

        drop(archive);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn wave2c2_decoupled_zstd_error_cancel_and_bad_crc_clean() {
        let (plain, comp) = build_multiframe_zstd_stream(8, 2 * 1024 * 1024);
        let crc = crc32_whole(&plain);
        let p = std::env::temp_dir().join(format!(
            "unzippy-wave2c2-err-{}.zst",
            std::process::id()
        ));
        std::fs::write(&p, &comp).unwrap();
        let archive = ArchiveFile::open(&p).unwrap();

        // 1) Simulated ENOSPC after 1 write -> clean error, no deadlock.
        let state_err = std::sync::Arc::new(MockZstdSinkState {
            buf: Mutex::new(Vec::new()),
            extents: Mutex::new(Vec::new()),
            fail_after_writes: Some(1),
            writes_seen: AtomicUsize::new(0),
            delay_offset_zero_ms: 0,
            cancel_after_writes: None,
        });
        let mut sinks_err: Vec<MockZstdSink> = (0..4)
            .map(|_| MockZstdSink {
                state: state_err.clone(),
            })
            .collect();
        let cancel = AtomicBool::new(false);
        let err = decode_zstd_multiframe_parallel_positioned_inner(
            &archive,
            0,
            comp.len() as u64,
            plain.len() as u64,
            crc,
            10,
            128 * 1024 * 1024,
            true,
            &mut sinks_err,
            "err.zst",
            &cancel,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("ENOSPC"), "unexpected err: {err}");

        // 2) External cancellation mid-stream -> wakes all decoders & writers cleanly.
        let cancel_arc = std::sync::Arc::new(AtomicBool::new(false));
        let state_cancel = std::sync::Arc::new(MockZstdSinkState {
            buf: Mutex::new(Vec::new()),
            extents: Mutex::new(Vec::new()),
            fail_after_writes: None,
            writes_seen: AtomicUsize::new(0),
            delay_offset_zero_ms: 0,
            cancel_after_writes: Some((1, cancel_arc.clone())),
        });
        let mut sinks_cancel: Vec<MockZstdSink> = (0..4)
            .map(|_| MockZstdSink {
                state: state_cancel.clone(),
            })
            .collect();
        let err_c = decode_zstd_multiframe_parallel_positioned_inner(
            &archive,
            0,
            comp.len() as u64,
            plain.len() as u64,
            crc,
            10,
            128 * 1024 * 1024,
            true,
            &mut sinks_cancel,
            "cancel.zst",
            &cancel_arc,
            None,
        )
        .unwrap_err();
        assert!(err_c.to_string().contains("cancelled"), "unexpected err: {err_c}");

        // 3) Bad CRC -> rejected cleanly.
        let state_crc = std::sync::Arc::new(MockZstdSinkState {
            buf: Mutex::new(Vec::new()),
            extents: Mutex::new(Vec::new()),
            fail_after_writes: None,
            writes_seen: AtomicUsize::new(0),
            delay_offset_zero_ms: 0,
            cancel_after_writes: None,
        });
        let mut sinks_crc: Vec<MockZstdSink> = (0..4)
            .map(|_| MockZstdSink {
                state: state_crc.clone(),
            })
            .collect();
        let err_crc = decode_zstd_multiframe_parallel_positioned_inner(
            &archive,
            0,
            comp.len() as u64,
            plain.len() as u64,
            crc ^ 0x1234_5678,
            10,
            128 * 1024 * 1024,
            true,
            &mut sinks_crc,
            "badcrc.zst",
            &AtomicBool::new(false),
            None,
        )
        .unwrap_err();
        assert!(err_crc.to_string().contains("CRC-32"), "unexpected err: {err_crc}");

        drop(archive);
        let _ = std::fs::remove_file(&p);
    }
}
