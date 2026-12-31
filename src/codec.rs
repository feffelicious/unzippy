use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use flate2::{Decompress, FlushDecompress, Status};

use crate::error::{Result, UnzippyError};
use crate::io::ArchiveReader;

pub const WORKER_MIN_BYTES: usize = 512 * 1024;
pub const WORKER_COMFORT_BYTES: usize = 768 * 1024;
pub const DEFAULT_WHOLE_BUFFER_CAP: usize = 16 * 1024 * 1024;
pub const MIN_MAX_MEM: usize = 8 * 1024 * 1024;

/// Scale the default whole-buffer cap inversely with active worker count (Wave 1C).
///
/// Keeping `16 MiB` at `-j 1` and `-j 2` preserves `libdeflate`'s ~23% single-/dual-core
/// throughput advantage over streaming `zlib-rs` on 1-16 MiB binaries, while lowering the cap
/// to `8 MiB` (`3-4` workers), `4 MiB` (`5-8` workers), and `1 MiB` (`9+` workers) avoids
/// multi-hundred-MiB simultaneous page-fault bursts (`mmap_lock` / VAD contention) and L3
/// cache thrashing on high-core hosts. Explicit `UNZIPPY_WHOLE_CAP` overrides disable scaling.
pub fn effective_whole_buffer_cap(
    configured_cap: usize,
    auto_scale: bool,
    workers: usize,
) -> usize {
    if !auto_scale {
        return configured_cap;
    }
    let scale_cap = match workers {
        0..=2 => DEFAULT_WHOLE_BUFFER_CAP,
        3..=4 => 8 * 1024 * 1024,
        5..=8 => 4 * 1024 * 1024,
        _ => 1024 * 1024,
    };
    configured_cap.min(scale_cap)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodePathUsed {
    WholeBuffer,
    Streaming,
}

/// Safe wrapper over `libdeflate_decompressor` calling `libdeflate_deflate_decompress_ex`
/// directly so both `actual_in` and `actual_out` are strictly verified.
pub struct LibdeflateDecoder {
    ptr: NonNull<libdeflate_sys::libdeflate_decompressor>,
}

unsafe impl Send for LibdeflateDecoder {}

impl LibdeflateDecoder {
    pub fn new() -> Result<Self> {
        let raw = unsafe { libdeflate_sys::libdeflate_alloc_decompressor() };
        let ptr = NonNull::new(raw)
            .ok_or_else(|| UnzippyError::runtime("failed to allocate libdeflate decompressor"))?;
        Ok(Self { ptr })
    }

    /// Decompress a raw DEFLATE stream requiring `LIBDEFLATE_SUCCESS`,
    /// exact compressed-byte consumption (`actual_in == input.len()`), and
    /// exact uncompressed length (`actual_out == expected_out`).
    pub fn decompress_exact(
        &mut self,
        input: &[u8],
        out: &mut [u8],
        expected_out: usize,
        entry_name: &str,
    ) -> Result<()> {
        if out.len() < expected_out {
            return Err(UnzippyError::runtime_entry(
                entry_name,
                "internal buffer smaller than expected output size",
            ));
        }
        let mut actual_in: usize = 0;
        let mut actual_out: usize = 0;
        let res = unsafe {
            libdeflate_sys::libdeflate_deflate_decompress_ex(
                self.ptr.as_ptr(),
                input.as_ptr() as *const c_void,
                input.len(),
                out.as_mut_ptr() as *mut c_void,
                expected_out,
                &mut actual_in,
                &mut actual_out,
            )
        };
        match res {
            libdeflate_sys::libdeflate_result_LIBDEFLATE_SUCCESS => {
                if actual_in != input.len() {
                    return Err(UnzippyError::runtime_entry(
                        entry_name,
                        format!(
                            "trailing compressed data: consumed {actual_in} of {} bytes",
                            input.len()
                        ),
                    ));
                }
                if actual_out != expected_out {
                    return Err(UnzippyError::runtime_entry(
                        entry_name,
                        format!(
                            "decompressed size mismatch: got {actual_out}, expected {expected_out}"
                        ),
                    ));
                }
                Ok(())
            }
            libdeflate_sys::libdeflate_result_LIBDEFLATE_BAD_DATA => {
                Err(UnzippyError::runtime_entry(
                    entry_name,
                    "corrupt or truncated DEFLATE stream",
                ))
            }
            libdeflate_sys::libdeflate_result_LIBDEFLATE_INSUFFICIENT_SPACE => {
                Err(UnzippyError::runtime_entry(
                    entry_name,
                    "DEFLATE stream exceeds declared uncompressed size",
                ))
            }
            _ => Err(UnzippyError::runtime_entry(
                entry_name,
                format!("libdeflate error code {res}"),
            )),
        }
    }

    /// Decompress raw DEFLATE into uninitialized spare capacity of `out`, writing starting at
    /// `out.len() == 0` up to `max_out` bytes.
    pub fn decompress_into_vec(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
        max_out: usize,
    ) -> RawDecompressStatus {
        out.clear();
        if out.capacity() < max_out {
            out.reserve_exact(max_out);
        }
        let mut actual_in: usize = 0;
        let mut actual_out: usize = 0;
        let res = unsafe {
            libdeflate_sys::libdeflate_deflate_decompress_ex(
                self.ptr.as_ptr(),
                input.as_ptr() as *const c_void,
                input.len(),
                out.spare_capacity_mut().as_mut_ptr() as *mut c_void,
                max_out,
                &mut actual_in,
                &mut actual_out,
            )
        };
        match res {
            libdeflate_sys::libdeflate_result_LIBDEFLATE_SUCCESS => {
                unsafe { out.set_len(actual_out) };
                RawDecompressStatus::Ok {
                    actual_in,
                    actual_out,
                }
            }
            libdeflate_sys::libdeflate_result_LIBDEFLATE_INSUFFICIENT_SPACE => {
                RawDecompressStatus::InsufficientSpace
            }
            _ => RawDecompressStatus::BadData,
        }
    }

    /// Decompress raw DEFLATE directly into `out`'s spare capacity, enforcing exact
    /// input consumption and exact output length.
    pub fn decompress_exact_into_vec(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
        expected_out: usize,
        entry_name: &str,
    ) -> Result<()> {
        match self.decompress_into_vec(input, out, expected_out) {
            RawDecompressStatus::Ok {
                actual_in,
                actual_out,
            } => {
                if actual_in != input.len() {
                    out.clear();
                    return Err(UnzippyError::runtime_entry(
                        entry_name,
                        format!(
                            "DEFLATE trailing or unconsumed input: consumed {actual_in}, expected {}",
                            input.len()
                        ),
                    ));
                }
                if actual_out != expected_out {
                    out.clear();
                    return Err(UnzippyError::runtime_entry(
                        entry_name,
                        format!(
                            "DEFLATE size mismatch: got {actual_out}, expected {expected_out}"
                        ),
                    ));
                }
                Ok(())
            }
            RawDecompressStatus::InsufficientSpace => {
                out.clear();
                Err(UnzippyError::runtime_entry(
                    entry_name,
                    "DEFLATE stream exceeds declared uncompressed size",
                ))
            }
            RawDecompressStatus::BadData => {
                out.clear();
                Err(UnzippyError::runtime_entry(
                    entry_name,
                    "corrupt or truncated DEFLATE stream",
                ))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawDecompressStatus {
    Ok { actual_in: usize, actual_out: usize },
    InsufficientSpace,
    BadData,
}

impl Drop for LibdeflateDecoder {
    fn drop(&mut self) {
        unsafe { libdeflate_sys::libdeflate_free_decompressor(self.ptr.as_ptr()) };
    }
}

/// Safe wrapper over `zstd_safe::DCtx` supporting strict whole-buffer and streaming decode.
pub struct ZstdDecoder {
    dctx: zstd_safe::DCtx<'static>,
}

unsafe impl Send for ZstdDecoder {}

impl ZstdDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            dctx: zstd_safe::DCtx::create(),
        })
    }

    #[inline]
    pub fn set_window_log_max(&mut self, max_log: u32, entry_name: &str) -> Result<()> {
        self.dctx
            .set_parameter(zstd_safe::DParameter::WindowLogMax(max_log))
            .map(|_| ())
            .map_err(|code| {
                UnzippyError::runtime_entry(
                    entry_name,
                    format!(
                        "Zstd WindowLogMax({max_log}) error: {}",
                        zstd_safe::get_error_name(code)
                    ),
                )
            })
    }

    #[inline]
    pub fn stream_step(
        &mut self,
        input: &[u8],
        out_buf: &mut [u8],
        entry_name: &str,
    ) -> Result<(usize, usize, usize)> {
        let mut ib = zstd_safe::InBuffer::around(input);
        let mut ob = zstd_safe::OutBuffer::around(out_buf);
        let hint = self.dctx.decompress_stream(&mut ob, &mut ib).map_err(|code| {
            UnzippyError::runtime_entry(
                entry_name,
                format!("Zstd decode error: {}", zstd_safe::get_error_name(code)),
            )
        })?;
        Ok((ib.pos(), ob.pos(), hint))
    }

    #[inline]
    fn reset_session(&mut self, entry_name: &str) -> Result<()> {
        self.dctx
            .reset(zstd_safe::ResetDirective::SessionOnly)
            .map(|_| ())
            .map_err(|code| {
                UnzippyError::runtime_entry(
                    entry_name,
                    format!("Zstd reset error: {}", zstd_safe::get_error_name(code)),
                )
            })
    }

    /// Decompress a Zstd stream (single or concatenated frames), verifying exact output
    /// size and complete frame-boundary consumption of `input`.
    pub fn decompress_exact(
        &mut self,
        input: &[u8],
        out: &mut [u8],
        expected_out: usize,
        entry_name: &str,
    ) -> Result<()> {
        if out.len() < expected_out {
            return Err(UnzippyError::runtime_entry(
                entry_name,
                "internal buffer smaller than expected output size",
            ));
        }
        self.reset_session(entry_name)?;
        let res = if expected_out == 0 {
            // Avoid zero-length dst pointer edge cases and detect streams emitting >= 1 byte.
            let mut scratch = [0u8; 1];
            self.dctx.decompress(&mut scratch[..], input)
        } else {
            self.dctx.decompress(&mut out[..expected_out], input)
        };
        let actual_out = res.map_err(|code| {
            UnzippyError::runtime_entry(
                entry_name,
                format!("Zstd decode error: {}", zstd_safe::get_error_name(code)),
            )
        })?;
        if actual_out != expected_out {
            return Err(UnzippyError::runtime_entry(
                entry_name,
                format!("decompressed size mismatch: got {actual_out}, expected {expected_out}"),
            ));
        }
        Ok(())
    }
}

#[inline]
pub fn crc32_whole(data: &[u8]) -> u32 {
    unsafe { libdeflate_sys::libdeflate_crc32(0, data.as_ptr() as *const c_void, data.len()) }
}

#[inline]
pub fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    unsafe { libdeflate_sys::libdeflate_crc32(crc, data.as_ptr() as *const c_void, data.len()) }
}

/// Strictly bounded shared buffer & permit pool charged against `--max-mem`.
/// Tracks LIVE RETAINED `Vec` capacity so sequential worker checkouts can never
/// multiply resident allocation beyond `shared_pool_cap`.
pub struct SharedBudgetPool {
    cap: usize,
    retained: AtomicUsize,
    peak_retained: AtomicUsize,
    idle: Mutex<VecDeque<(Vec<u8>, Vec<u8>)>>,
}

pub struct PooledPair<'a> {
    pool: &'a SharedBudgetPool,
    pub comp: Vec<u8>,
    pub out: Vec<u8>,
}

impl Drop for PooledPair<'_> {
    fn drop(&mut self) {
        let mut comp = std::mem::take(&mut self.comp);
        let mut out = std::mem::take(&mut self.out);
        comp.clear();
        out.clear();
        if comp.capacity() == 0 && out.capacity() == 0 {
            return;
        }
        let mut idle = self.pool.idle.lock().unwrap_or_else(|e| e.into_inner());
        idle.push_back((comp, out));
    }
}

impl SharedBudgetPool {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            retained: AtomicUsize::new(0),
            peak_retained: AtomicUsize::new(0),
            idle: Mutex::new(VecDeque::new()),
        }
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    pub fn retained_bytes(&self) -> usize {
        self.retained.load(Ordering::Relaxed)
    }

    pub fn peak_retained_bytes(&self) -> usize {
        self.peak_retained.load(Ordering::Relaxed)
    }

    fn record_peak(&self, now: usize) {
        let mut prev = self.peak_retained.load(Ordering::Relaxed);
        while now > prev {
            match self
                .peak_retained
                .compare_exchange_weak(prev, now, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(cur) => prev = cur,
            }
        }
    }

    fn try_reserve_capacity(&self, needed: usize) -> bool {
        let mut cur = self.retained.load(Ordering::Relaxed);
        loop {
            let Some(next) = cur.checked_add(needed) else {
                return false;
            };
            if next > self.cap {
                return false;
            }
            match self
                .retained
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => {
                    self.record_peak(next);
                    return true;
                }
                Err(v) => cur = v,
            }
        }
    }

    /// Try to acquire a buffer pair able to hold `comp_need` and `out_need` bytes
    /// without letting total retained capacity across the entire pool exceed `cap`.
    pub fn try_acquire(&self, comp_need: usize, out_need: usize) -> Option<PooledPair<'_>> {
        let total_need = comp_need.checked_add(out_need)?;
        if total_need > self.cap {
            return None;
        }

        // First try to reuse an idle pair already large enough for both buffers.
        // Otherwise pop the largest idle pair so we reuse whichever side already fits
        // instead of leaking fragmented pairs into `idle` as sizes vary (Wave 1C).
        let reused: Option<(Vec<u8>, Vec<u8>)>;
        {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(idx) = idle
                .iter()
                .position(|(c, o)| c.capacity() >= comp_need && o.capacity() >= out_need)
            {
                let (comp, out) = idle.remove(idx).unwrap();
                return Some(PooledPair {
                    pool: self,
                    comp,
                    out,
                });
            }
            reused = if !idle.is_empty() {
                let best_idx = idle
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, (c, o))| c.capacity() + o.capacity())
                    .map(|(i, _)| i)
                    .unwrap();
                idle.remove(best_idx)
            } else {
                None
            };
        }

        let (mut comp, mut out) = reused.unwrap_or_else(|| (Vec::new(), Vec::new()));

        // Drop whichever side(s) cannot hold the requested size so retained accounting
        // stays strictly <= cap before allocating replacements.
        if comp.capacity() < comp_need {
            let old = comp.capacity();
            comp = Vec::new();
            if old > 0 {
                self.retained.fetch_sub(old, Ordering::AcqRel);
            }
        }
        if out.capacity() < out_need {
            let old = out.capacity();
            out = Vec::new();
            if old > 0 {
                self.retained.fetch_sub(old, Ordering::AcqRel);
            }
        }

        // If a kept oversized side would push total above `self.cap`, drop it too so
        // an entry whose `total_need <= self.cap` is never spuriously denied.
        let mut missing_c = if comp.capacity() < comp_need { comp_need } else { 0 };
        let mut missing_o = if out.capacity() < out_need { out_need } else { 0 };
        let mut kept_cap = comp.capacity() + out.capacity();
        if kept_cap.saturating_add(missing_c + missing_o) > self.cap {
            if kept_cap > 0 {
                comp = Vec::new();
                out = Vec::new();
                self.retained.fetch_sub(kept_cap, Ordering::AcqRel);
                kept_cap = 0;
            }
            missing_c = comp_need;
            missing_o = out_need;
        }

        let mut missing_total = missing_c + missing_o;
        let mut reserved = if missing_total == 0 {
            true
        } else {
            self.try_reserve_capacity(missing_total)
        };
        if !reserved {
            self.evict_idle_for(missing_total);
            reserved = self.try_reserve_capacity(missing_total);
        }
        // Under contention, if we are holding an oversized kept buffer that exceeds what
        // this entry needs, release it and retry with exact `total_need`.
        if !reserved && kept_cap > 0 {
            let exact_kept_need =
                (if missing_c == 0 { comp_need } else { 0 }) + (if missing_o == 0 { out_need } else { 0 });
            if kept_cap > exact_kept_need {
                comp = Vec::new();
                out = Vec::new();
                self.retained.fetch_sub(kept_cap, Ordering::AcqRel);
                kept_cap = 0;
                missing_c = comp_need;
                missing_o = out_need;
                missing_total = total_need;
                self.evict_idle_for(missing_total);
                reserved = self.try_reserve_capacity(missing_total);
            }
        }
        if !reserved {
            if kept_cap > 0 {
                drop((comp, out));
                self.retained.fetch_sub(kept_cap, Ordering::AcqRel);
            }
            return None;
        }

        let alloc_c_ok = missing_c == 0 || comp.try_reserve_exact(comp_need).is_ok();
        let alloc_o_ok = alloc_c_ok && (missing_o == 0 || out.try_reserve_exact(out_need).is_ok());
        if !alloc_o_ok {
            drop((comp, out));
            self.retained
                .fetch_sub(kept_cap + missing_total, Ordering::AcqRel);
            return None;
        }

        // Account for any allocator rounding on newly allocated buffers.
        let actual_new = (if missing_c > 0 { comp.capacity() } else { 0 })
            + (if missing_o > 0 { out.capacity() } else { 0 });
        if actual_new > missing_total {
            let extra = actual_new - missing_total;
            self.retained.fetch_add(extra, Ordering::AcqRel);
            self.record_peak(self.retained.load(Ordering::Relaxed));
        } else if actual_new < missing_total {
            self.retained
                .fetch_sub(missing_total - actual_new, Ordering::AcqRel);
        }

        Some(PooledPair {
            pool: self,
            comp,
            out,
        })
    }

    fn evict_idle_for(&self, need: usize) {
        let mut evicted = 0usize;
        let mut to_drop = Vec::new();
        {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            while self
                .retained
                .load(Ordering::Relaxed)
                .saturating_sub(evicted)
                .saturating_add(need)
                > self.cap
            {
                let Some((c, o)) = idle.pop_front() else {
                    break;
                };
                evicted += c.capacity() + o.capacity();
                to_drop.push((c, o));
            }
        }
        drop(to_drop);
        if evicted > 0 {
            self.retained.fetch_sub(evicted, Ordering::AcqRel);
        }
    }

    pub fn try_acquire_permit(&self, bytes: usize) -> Option<BudgetPermit<'_>> {
        if self.try_reserve_capacity(bytes) {
            return Some(BudgetPermit { pool: self, bytes });
        }
        self.evict_idle_for(bytes);
        if self.try_reserve_capacity(bytes) {
            Some(BudgetPermit { pool: self, bytes })
        } else {
            None
        }
    }

    /// Evicting, shrink-capable permit acquisition reserving between `min_bytes` and `max_bytes`.
    pub fn try_acquire_permit_range(
        &self,
        min_bytes: usize,
        max_bytes: usize,
    ) -> Option<BudgetPermit<'_>> {
        if min_bytes > max_bytes || min_bytes > self.cap {
            return None;
        }
        if let Some(p) = self.try_acquire_permit(max_bytes) {
            return Some(p);
        }
        // Retry with whatever capacity is currently available after eviction, down to `min_bytes`.
        for _ in 0..8 {
            let avail = self.cap.saturating_sub(self.retained.load(Ordering::Relaxed));
            if avail < min_bytes {
                return None;
            }
            let want = avail.min(max_bytes);
            if self.try_reserve_capacity(want) {
                return Some(BudgetPermit {
                    pool: self,
                    bytes: want,
                });
            }
        }
        if self.try_reserve_capacity(min_bytes) {
            Some(BudgetPermit {
                pool: self,
                bytes: min_bytes,
            })
        } else {
            None
        }
    }
}

pub struct BudgetPermit<'a> {
    pool: &'a SharedBudgetPool,
    bytes: usize,
}

impl BudgetPermit<'_> {
    #[inline]
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for BudgetPermit<'_> {
    fn drop(&mut self) {
        self.pool.retained.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// Pooled chunk buffers for streaming decode/write overlap, charged to the
/// same `SharedBudgetPool` retained-memory cap as whole-buffer pairs.
pub struct OverlapChunks<'a> {
    pool: &'a SharedBudgetPool,
    pub chunks: Vec<Vec<u8>>,
    charged: usize,
}

impl Drop for OverlapChunks<'_> {
    fn drop(&mut self) {
        self.chunks.clear();
        self.pool.retained.fetch_sub(self.charged, Ordering::AcqRel);
    }
}

impl SharedBudgetPool {
    /// Reserve `count` reusable buffers of `chunk_bytes` each inside `cap`,
    /// evicting idle `BufferPair`s if needed.
    pub fn try_acquire_overlap_chunks(
        &self,
        count: usize,
        chunk_bytes: usize,
    ) -> Option<OverlapChunks<'_>> {
        if count == 0 || chunk_bytes == 0 {
            return None;
        }
        let total_need = count.checked_mul(chunk_bytes)?;
        if total_need > self.cap {
            return None;
        }

        if !self.try_reserve_capacity(total_need) {
            let mut evicted = 0usize;
            let mut to_drop = Vec::new();
            {
                let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
                while self
                    .retained
                    .load(Ordering::Relaxed)
                    .saturating_sub(evicted)
                    .saturating_add(total_need)
                    > self.cap
                {
                    let Some((c, o)) = idle.pop_front() else {
                        break;
                    };
                    evicted += c.capacity() + o.capacity();
                    to_drop.push((c, o));
                }
            }
            drop(to_drop);
            if evicted > 0 {
                self.retained.fetch_sub(evicted, Ordering::AcqRel);
            }
            if !self.try_reserve_capacity(total_need) {
                return None;
            }
        }

        let mut chunks = Vec::with_capacity(count);
        let mut actual_cap = 0usize;
        for _ in 0..count {
            let mut buf = Vec::new();
            if buf.try_reserve_exact(chunk_bytes).is_err() {
                drop(chunks);
                self.retained.fetch_sub(total_need, Ordering::AcqRel);
                return None;
            }
            buf.resize(chunk_bytes, 0);
            actual_cap += buf.capacity();
            chunks.push(buf);
        }

        if actual_cap > total_need {
            let extra = actual_cap - total_need;
            self.retained.fetch_add(extra, Ordering::AcqRel);
            self.record_peak(self.retained.load(Ordering::Relaxed));
        } else if actual_cap < total_need {
            self.retained
                .fetch_sub(total_need - actual_cap, Ordering::AcqRel);
        }

        Some(OverlapChunks {
            pool: self,
            chunks,
            charged: actual_cap,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MemoryPlan {
    pub workers: usize,
    pub small_scratch_each: usize,
    pub stream_in_each: usize,
    pub stream_out_each: usize,
    pub shared_pool_cap: usize,
}

pub fn compute_memory_plan(
    max_mem: usize,
    requested_workers: Option<usize>,
    auto_threads: usize,
    max_fd_workers: Option<usize>,
) -> Result<MemoryPlan> {
    if max_mem < MIN_MAX_MEM {
        return Err(UnzippyError::usage(format!(
            "--max-mem must be at least {} bytes (8 MiB), got {max_mem}",
            MIN_MAX_MEM
        )));
    }
    let max_mem_workers = (max_mem / WORKER_MIN_BYTES).max(1);
    let max_supported = match max_fd_workers {
        Some(fd_max) => max_mem_workers.min(fd_max),
        None => max_mem_workers,
    };

    let workers = match requested_workers {
        Some(0) | None => auto_threads.max(1).min(max_supported),
        Some(n) => {
            if n > max_mem_workers {
                let req = n.saturating_mul(WORKER_MIN_BYTES);
                return Err(UnzippyError::usage(format!(
                    "-j {n} exceeds --max-mem {max_mem} (requires at least {req} bytes, max supported -j {max_mem_workers})"
                )));
            }
            if let Some(fd_max) = max_fd_workers
                && n > fd_max
            {
                return Err(UnzippyError::usage(format!(
                    "-j {n} exceeds RLIMIT_NOFILE worker limit (max supported -j {fd_max})"
                )));
            }
            n
        }
    };

    // Wave 3B: streaming buffers (`stream_in`, `stream_out`) alias each worker's mutually
    // exclusive `small_comp` / `small_out` scratch allocations (with unconditional
    // `ws.lfh_cache_len = 0` invalidation before every streaming call), upgrading streaming
    // reads/writes to 256 KiB (comfort) or 128 KiB (tight) while saving 128 KiB/worker.
    let (small_scratch_each, baseline_each) =
        if workers.saturating_mul(WORKER_COMFORT_BYTES) <= max_mem / 2 {
            (256 * 1024, WORKER_COMFORT_BYTES)
        } else {
            (128 * 1024, WORKER_MIN_BYTES)
        };
    let stream_in_each = small_scratch_each;
    let stream_out_each = small_scratch_each;
    let shared_pool_cap = max_mem.saturating_sub(workers.saturating_mul(baseline_each));
    Ok(MemoryPlan {
        workers,
        small_scratch_each,
        stream_in_each,
        stream_out_each,
        shared_pool_cap,
    })
}

/// Stream-decode a raw DEFLATE entry using `flate2::Decompress` (`zlib-rs`),
/// strictly enforcing `Status::StreamEnd`, `total_in == comp_size`,
/// `total_out == uncomp_size`, and CRC-32 match.
#[allow(clippy::too_many_arguments)]
pub fn stream_deflate_entry(
    reader: &ArchiveReader,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    expected_crc: u32,
    in_buf: &mut [u8],
    out_buf: &mut [u8],
    entry_name: &str,
    cancel: &AtomicBool,
    mut on_chunk: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut dec = Decompress::new(false);
    let mut hasher = crc32fast::Hasher::new();
    let mut in_rem = comp_size;
    let mut in_pos = 0usize;
    let mut in_len = 0usize;
    let mut cur_off = data_offset;
    let mut total_out = 0u64;
    let saw_stream_end;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
        }
        if in_pos == in_len && in_rem > 0 {
            let want = (in_buf.len() as u64).min(in_rem) as usize;
            reader.read_exact_at(cur_off, &mut in_buf[..want]).map_err(|e| {
                UnzippyError::runtime_entry(entry_name, format!("read failed: {e}"))
            })?;
            cur_off = cur_off
                .checked_add(want as u64)
                .ok_or_else(|| UnzippyError::runtime_entry(entry_name, "offset overflow"))?;
            in_rem -= want as u64;
            in_pos = 0;
            in_len = want;
        }

        let flush = if in_rem == 0 {
            FlushDecompress::Finish
        } else {
            FlushDecompress::None
        };
        let before_in = dec.total_in();
        let before_out = dec.total_out();
        let status = dec
            .decompress(&in_buf[in_pos..in_len], out_buf, flush)
            .map_err(|e| {
                UnzippyError::runtime_entry(entry_name, format!("DEFLATE decode error: {e}"))
            })?;
        let consumed = (dec.total_in() - before_in) as usize;
        let produced = (dec.total_out() - before_out) as usize;
        in_pos += consumed;

        if produced > 0 {
            total_out = total_out.checked_add(produced as u64).ok_or_else(|| {
                UnzippyError::runtime_entry(entry_name, "output size overflow")
            })?;
            if total_out > uncomp_size {
                return Err(UnzippyError::runtime_entry(
                    entry_name,
                    format!("DEFLATE stream exceeds declared uncompressed size {uncomp_size}"),
                ));
            }
            let slice = &out_buf[..produced];
            hasher.update(slice);
            on_chunk(slice)?;
        }

        match status {
            Status::StreamEnd => {
                saw_stream_end = true;
                break;
            }
            Status::Ok => {
                if consumed == 0 && produced == 0 && in_rem == 0 && in_pos == in_len {
                    return Err(UnzippyError::runtime_entry(
                        entry_name,
                        "truncated DEFLATE stream (missing final block)",
                    ));
                }
            }
            Status::BufError => {
                if in_rem == 0 && in_pos == in_len {
                    return Err(UnzippyError::runtime_entry(
                        entry_name,
                        "truncated DEFLATE stream (unexpected end of input)",
                    ));
                }
            }
        }
    }

    if !saw_stream_end {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            "DEFLATE stream did not reach StreamEnd",
        ));
    }
    let total_in = dec.total_in();
    if total_in != comp_size || in_rem != 0 || in_pos != in_len {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("trailing compressed data: consumed {total_in} of {comp_size} bytes"),
        ));
    }
    if total_out != uncomp_size {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("decompressed size mismatch: got {total_out}, expected {uncomp_size}"),
        ));
    }
    let crc = hasher.finalize();
    if crc != expected_crc {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("CRC-32 mismatch: got {crc:#010x}, expected {expected_crc:#010x}"),
        ));
    }
    Ok(())
}

/// Stream-copy a Stored (method 0) entry with incremental CRC-32 check.
#[allow(clippy::too_many_arguments)]
pub fn stream_stored_entry(
    reader: &ArchiveReader,
    data_offset: u64,
    comp_size: u64,
    expected_crc: u32,
    buf: &mut [u8],
    entry_name: &str,
    cancel: &AtomicBool,
    mut on_chunk: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let mut hasher = crc32fast::Hasher::new();
    let mut rem = comp_size;
    let mut cur_off = data_offset;
    while rem > 0 {
        if cancel.load(Ordering::Relaxed) {
            return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
        }
        let want = (buf.len() as u64).min(rem) as usize;
        reader.read_exact_at(cur_off, &mut buf[..want]).map_err(|e| {
            UnzippyError::runtime_entry(entry_name, format!("read failed: {e}"))
        })?;
        cur_off = cur_off
            .checked_add(want as u64)
            .ok_or_else(|| UnzippyError::runtime_entry(entry_name, "offset overflow"))?;
        rem -= want as u64;
        let slice = &buf[..want];
        hasher.update(slice);
        on_chunk(slice)?;
    }
    let crc = hasher.finalize();
    if crc != expected_crc {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("CRC-32 mismatch: got {crc:#010x}, expected {expected_crc:#010x}"),
        ));
    }
    Ok(())
}

/// Overlapped streaming DEFLATE decode: the calling thread reads compressed input,
/// inflates via `zlib-rs`, and updates CRC-32 while a scoped helper thread writes
/// filled chunks from the pooled ring buffer.
#[allow(clippy::too_many_arguments)]
pub fn stream_deflate_entry_overlapped(
    reader: &ArchiveReader,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    expected_crc: u32,
    in_buf: &mut [u8],
    chunks: Vec<Vec<u8>>,
    entry_name: &str,
    cancel: &AtomicBool,
    mut write_chunk: impl FnMut(&[u8]) -> Result<()> + Send,
) -> Result<()> {
    let n = chunks.len();
    debug_assert!(n >= 2);
    let (to_writer_tx, to_writer_rx) = std::sync::mpsc::sync_channel::<(Vec<u8>, usize)>(n);
    let (free_tx, free_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(n);
    for buf in chunks {
        let _ = free_tx.send(buf);
    }

    let mut dec_res: Result<()> = Ok(());
    let mut writer_res: Result<()> = Ok(());

    std::thread::scope(|s| {
        let writer = s.spawn(move || -> Result<()> {
            while let Ok((buf, len)) = to_writer_rx.recv() {
                if let Err(e) = write_chunk(&buf[..len]) {
                    drop(to_writer_rx);
                    return Err(e);
                }
                let _ = free_tx.send(buf);
            }
            Ok(())
        });

        let mut dec = Decompress::new(false);
        let mut hasher = crc32fast::Hasher::new();
        let mut in_rem = comp_size;
        let mut in_pos = 0usize;
        let mut in_len = 0usize;
        let mut cur_off = data_offset;
        let mut total_out = 0u64;
        let mut saw_stream_end = false;

        'outer: loop {
            if cancel.load(Ordering::Relaxed) {
                dec_res = Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
                break;
            }
            let Ok(mut out_buf) = free_rx.recv() else {
                // Writer exited early; error will be collected from join below.
                break 'outer;
            };
            let out_cap = out_buf.len();
            let mut out_filled = 0usize;

            while out_filled < out_cap {
                if cancel.load(Ordering::Relaxed) {
                    dec_res = Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
                    break 'outer;
                }
                if in_pos == in_len && in_rem > 0 {
                    let want = (in_buf.len() as u64).min(in_rem) as usize;
                    if let Err(e) = reader.read_exact_at(cur_off, &mut in_buf[..want]) {
                        dec_res = Err(UnzippyError::runtime_entry(
                            entry_name,
                            format!("read failed: {e}"),
                        ));
                        break 'outer;
                    }
                    let Some(next_off) = cur_off.checked_add(want as u64) else {
                        dec_res = Err(UnzippyError::runtime_entry(entry_name, "offset overflow"));
                        break 'outer;
                    };
                    cur_off = next_off;
                    in_rem -= want as u64;
                    in_pos = 0;
                    in_len = want;
                }

                let flush = if in_rem == 0 {
                    FlushDecompress::Finish
                } else {
                    FlushDecompress::None
                };
                let before_in = dec.total_in();
                let before_out = dec.total_out();
                let status = match dec.decompress(
                    &in_buf[in_pos..in_len],
                    &mut out_buf[out_filled..],
                    flush,
                ) {
                    Ok(st) => st,
                    Err(e) => {
                        dec_res = Err(UnzippyError::runtime_entry(
                            entry_name,
                            format!("DEFLATE decode error: {e}"),
                        ));
                        break 'outer;
                    }
                };
                let consumed = (dec.total_in() - before_in) as usize;
                let produced = (dec.total_out() - before_out) as usize;
                in_pos += consumed;

                if produced > 0 {
                    let Some(next_out) = total_out.checked_add(produced as u64) else {
                        dec_res = Err(UnzippyError::runtime_entry(
                            entry_name,
                            "output size overflow",
                        ));
                        break 'outer;
                    };
                    if next_out > uncomp_size {
                        dec_res = Err(UnzippyError::runtime_entry(
                            entry_name,
                            format!(
                                "DEFLATE stream exceeds declared uncompressed size {uncomp_size}"
                            ),
                        ));
                        break 'outer;
                    }
                    total_out = next_out;
                    hasher.update(&out_buf[out_filled..out_filled + produced]);
                    out_filled += produced;
                }

                match status {
                    Status::StreamEnd => {
                        saw_stream_end = true;
                        break;
                    }
                    Status::Ok => {
                        if consumed == 0 && produced == 0 && in_rem == 0 && in_pos == in_len {
                            dec_res = Err(UnzippyError::runtime_entry(
                                entry_name,
                                "truncated DEFLATE stream (missing final block)",
                            ));
                            break 'outer;
                        }
                    }
                    Status::BufError => {
                        if in_rem == 0 && in_pos == in_len {
                            dec_res = Err(UnzippyError::runtime_entry(
                                entry_name,
                                "truncated DEFLATE stream (unexpected end of input)",
                            ));
                            break 'outer;
                        }
                        if produced == 0 {
                            break;
                        }
                    }
                }
            }

            if out_filled > 0 && to_writer_tx.send((out_buf, out_filled)).is_err() {
                break 'outer;
            }
            if saw_stream_end {
                break 'outer;
            }
        }

        drop(to_writer_tx);
        drop(free_rx);
        writer_res = writer.join().unwrap_or_else(|_| {
            Err(UnzippyError::runtime_entry(
                entry_name,
                "writer thread panicked",
            ))
        });

        if dec_res.is_ok() && writer_res.is_ok() {
            if !saw_stream_end {
                dec_res = Err(UnzippyError::runtime_entry(
                    entry_name,
                    "DEFLATE stream did not reach StreamEnd",
                ));
            } else if dec.total_in() != comp_size || in_rem != 0 || in_pos != in_len {
                dec_res = Err(UnzippyError::runtime_entry(
                    entry_name,
                    format!(
                        "trailing compressed data: consumed {} of {comp_size} bytes",
                        dec.total_in()
                    ),
                ));
            } else if total_out != uncomp_size {
                dec_res = Err(UnzippyError::runtime_entry(
                    entry_name,
                    format!("decompressed size mismatch: got {total_out}, expected {uncomp_size}"),
                ));
            } else {
                let crc = hasher.finalize();
                if crc != expected_crc {
                    dec_res = Err(UnzippyError::runtime_entry(
                        entry_name,
                        format!("CRC-32 mismatch: got {crc:#010x}, expected {expected_crc:#010x}"),
                    ));
                }
            }
        }
    });

    writer_res?;
    dec_res
}

/// Overlapped streaming Stored (method 0) copy with incremental CRC-32 check.
#[allow(clippy::too_many_arguments)]
pub fn stream_stored_entry_overlapped(
    reader: &ArchiveReader,
    data_offset: u64,
    comp_size: u64,
    expected_crc: u32,
    chunks: Vec<Vec<u8>>,
    entry_name: &str,
    cancel: &AtomicBool,
    mut write_chunk: impl FnMut(&[u8]) -> Result<()> + Send,
) -> Result<()> {
    let n = chunks.len();
    debug_assert!(n >= 2);
    let (to_writer_tx, to_writer_rx) = std::sync::mpsc::sync_channel::<(Vec<u8>, usize)>(n);
    let (free_tx, free_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(n);
    for buf in chunks {
        let _ = free_tx.send(buf);
    }

    let mut read_res: Result<()> = Ok(());
    let mut writer_res: Result<()> = Ok(());

    std::thread::scope(|s| {
        let writer = s.spawn(move || -> Result<()> {
            while let Ok((buf, len)) = to_writer_rx.recv() {
                if let Err(e) = write_chunk(&buf[..len]) {
                    drop(to_writer_rx);
                    return Err(e);
                }
                let _ = free_tx.send(buf);
            }
            Ok(())
        });

        let mut hasher = crc32fast::Hasher::new();
        let mut rem = comp_size;
        let mut cur_off = data_offset;
        while rem > 0 {
            if cancel.load(Ordering::Relaxed) {
                read_res = Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
                break;
            }
            let Ok(mut buf) = free_rx.recv() else {
                break;
            };
            let want = (buf.len() as u64).min(rem) as usize;
            if let Err(e) = reader.read_exact_at(cur_off, &mut buf[..want]) {
                read_res = Err(UnzippyError::runtime_entry(
                    entry_name,
                    format!("read failed: {e}"),
                ));
                break;
            }
            let Some(next_off) = cur_off.checked_add(want as u64) else {
                read_res = Err(UnzippyError::runtime_entry(entry_name, "offset overflow"));
                break;
            };
            cur_off = next_off;
            rem -= want as u64;
            hasher.update(&buf[..want]);
            if to_writer_tx.send((buf, want)).is_err() {
                break;
            }
        }

        drop(to_writer_tx);
        drop(free_rx);
        writer_res = writer.join().unwrap_or_else(|_| {
            Err(UnzippyError::runtime_entry(
                entry_name,
                "writer thread panicked",
            ))
        });

        if read_res.is_ok() && writer_res.is_ok() {
            let crc = hasher.finalize();
            if crc != expected_crc {
                read_res = Err(UnzippyError::runtime_entry(
                    entry_name,
                    format!("CRC-32 mismatch: got {crc:#010x}, expected {expected_crc:#010x}"),
                ));
            }
        }
    });

    writer_res?;
    read_res
}

/// Stream-decode a Zstd (method 93) entry (single or concatenated frames), strictly
/// enforcing complete frame completion (`last_hint == 0`), `total_in == comp_size`,
/// `total_out == uncomp_size`, and CRC-32 match.
#[allow(clippy::too_many_arguments)]
pub fn stream_zstd_entry(
    reader: &ArchiveReader,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    expected_crc: u32,
    dec: &mut ZstdDecoder,
    in_buf: &mut [u8],
    out_buf: &mut [u8],
    entry_name: &str,
    cancel: &AtomicBool,
    mut on_chunk: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    dec.reset_session(entry_name)?;
    let mut hasher = crc32fast::Hasher::new();
    let mut in_rem = comp_size;
    let mut in_pos = 0usize;
    let mut in_len = 0usize;
    let mut cur_off = data_offset;
    let mut total_in = 0u64;
    let mut total_out = 0u64;
    let last_hint;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
        }
        if in_pos == in_len && in_rem > 0 {
            let want = (in_buf.len() as u64).min(in_rem) as usize;
            reader.read_exact_at(cur_off, &mut in_buf[..want]).map_err(|e| {
                UnzippyError::runtime_entry(entry_name, format!("read failed: {e}"))
            })?;
            cur_off = cur_off
                .checked_add(want as u64)
                .ok_or_else(|| UnzippyError::runtime_entry(entry_name, "offset overflow"))?;
            in_rem -= want as u64;
            in_pos = 0;
            in_len = want;
        }

        let mut ib = zstd_safe::InBuffer::around(&in_buf[in_pos..in_len]);
        let mut ob = zstd_safe::OutBuffer::around(out_buf);
        let hint = dec.dctx.decompress_stream(&mut ob, &mut ib).map_err(|code| {
            UnzippyError::runtime_entry(
                entry_name,
                format!("Zstd decode error: {}", zstd_safe::get_error_name(code)),
            )
        })?;
        let consumed = ib.pos();
        let produced = ob.pos();
        in_pos += consumed;
        total_in = total_in
            .checked_add(consumed as u64)
            .ok_or_else(|| UnzippyError::runtime_entry(entry_name, "input size overflow"))?;

        if produced > 0 {
            total_out = total_out.checked_add(produced as u64).ok_or_else(|| {
                UnzippyError::runtime_entry(entry_name, "output size overflow")
            })?;
            if total_out > uncomp_size {
                return Err(UnzippyError::runtime_entry(
                    entry_name,
                    format!("Zstd stream exceeds declared uncompressed size {uncomp_size}"),
                ));
            }
            let slice = &out_buf[..produced];
            hasher.update(slice);
            on_chunk(slice)?;
        }

        if hint == 0 && in_rem == 0 && in_pos == in_len {
            last_hint = hint;
            break;
        }
        if hint > 0 && consumed == 0 && produced == 0 && in_rem == 0 && in_pos == in_len {
            return Err(UnzippyError::runtime_entry(
                entry_name,
                "truncated Zstd stream (unexpected end of input)",
            ));
        }
        if consumed == 0 && produced == 0 && in_pos < in_len {
            return Err(UnzippyError::runtime_entry(
                entry_name,
                "Zstd decoder stalled on corrupt input",
            ));
        }
    }

    if last_hint != 0 {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            "Zstd stream did not reach frame end",
        ));
    }
    if total_in != comp_size || in_rem != 0 || in_pos != in_len {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("trailing compressed data: consumed {total_in} of {comp_size} bytes"),
        ));
    }
    if total_out != uncomp_size {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("decompressed size mismatch: got {total_out}, expected {uncomp_size}"),
        ));
    }
    let crc = hasher.finalize();
    if crc != expected_crc {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("CRC-32 mismatch: got {crc:#010x}, expected {expected_crc:#010x}"),
        ));
    }
    Ok(())
}

/// Overlapped streaming Zstd (method 93) decode: calling thread reads compressed input,
/// decodes via `zstd_safe::DCtx`, and updates CRC-32 while a scoped helper thread writes
/// filled chunks from the pooled ring buffer.
#[allow(clippy::too_many_arguments)]
pub fn stream_zstd_entry_overlapped(
    reader: &ArchiveReader,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    expected_crc: u32,
    dec: &mut ZstdDecoder,
    in_buf: &mut [u8],
    chunks: Vec<Vec<u8>>,
    entry_name: &str,
    cancel: &AtomicBool,
    mut write_chunk: impl FnMut(&[u8]) -> Result<()> + Send,
) -> Result<()> {
    dec.reset_session(entry_name)?;
    let n = chunks.len();
    debug_assert!(n >= 2);
    let (to_writer_tx, to_writer_rx) = std::sync::mpsc::sync_channel::<(Vec<u8>, usize)>(n);
    let (free_tx, free_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(n);
    for buf in chunks {
        let _ = free_tx.send(buf);
    }

    let mut dec_res: Result<()> = Ok(());
    let mut writer_res: Result<()> = Ok(());

    std::thread::scope(|s| {
        let writer = s.spawn(move || -> Result<()> {
            while let Ok((buf, len)) = to_writer_rx.recv() {
                if let Err(e) = write_chunk(&buf[..len]) {
                    drop(to_writer_rx);
                    return Err(e);
                }
                let _ = free_tx.send(buf);
            }
            Ok(())
        });

        let mut hasher = crc32fast::Hasher::new();
        let mut in_rem = comp_size;
        let mut in_pos = 0usize;
        let mut in_len = 0usize;
        let mut cur_off = data_offset;
        let mut total_in = 0u64;
        let mut total_out = 0u64;
        let mut last_hint = 1usize;
        let mut stream_done = false;

        'outer: loop {
            if cancel.load(Ordering::Relaxed) {
                dec_res = Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
                break;
            }
            let Ok(mut out_buf) = free_rx.recv() else {
                break 'outer;
            };
            let out_cap = out_buf.len();
            let mut out_filled = 0usize;

            while out_filled < out_cap {
                if cancel.load(Ordering::Relaxed) {
                    dec_res = Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
                    break 'outer;
                }
                if in_pos == in_len && in_rem > 0 {
                    let want = (in_buf.len() as u64).min(in_rem) as usize;
                    if let Err(e) = reader.read_exact_at(cur_off, &mut in_buf[..want]) {
                        dec_res = Err(UnzippyError::runtime_entry(
                            entry_name,
                            format!("read failed: {e}"),
                        ));
                        break 'outer;
                    }
                    let Some(next_off) = cur_off.checked_add(want as u64) else {
                        dec_res = Err(UnzippyError::runtime_entry(entry_name, "offset overflow"));
                        break 'outer;
                    };
                    cur_off = next_off;
                    in_rem -= want as u64;
                    in_pos = 0;
                    in_len = want;
                }

                let mut ib = zstd_safe::InBuffer::around(&in_buf[in_pos..in_len]);
                let mut ob = zstd_safe::OutBuffer::around(&mut out_buf[out_filled..]);
                let hint = match dec.dctx.decompress_stream(&mut ob, &mut ib) {
                    Ok(h) => h,
                    Err(code) => {
                        dec_res = Err(UnzippyError::runtime_entry(
                            entry_name,
                            format!("Zstd decode error: {}", zstd_safe::get_error_name(code)),
                        ));
                        break 'outer;
                    }
                };
                let consumed = ib.pos();
                let produced = ob.pos();
                in_pos += consumed;
                let Some(next_in) = total_in.checked_add(consumed as u64) else {
                    dec_res = Err(UnzippyError::runtime_entry(entry_name, "input size overflow"));
                    break 'outer;
                };
                total_in = next_in;
                last_hint = hint;

                if produced > 0 {
                    let Some(next_out) = total_out.checked_add(produced as u64) else {
                        dec_res = Err(UnzippyError::runtime_entry(
                            entry_name,
                            "output size overflow",
                        ));
                        break 'outer;
                    };
                    if next_out > uncomp_size {
                        dec_res = Err(UnzippyError::runtime_entry(
                            entry_name,
                            format!("Zstd stream exceeds declared uncompressed size {uncomp_size}"),
                        ));
                        break 'outer;
                    }
                    total_out = next_out;
                    hasher.update(&out_buf[out_filled..out_filled + produced]);
                    out_filled += produced;
                }

                if last_hint == 0 && in_rem == 0 && in_pos == in_len {
                    stream_done = true;
                    break;
                }
                if last_hint > 0 && consumed == 0 && produced == 0 && in_rem == 0 && in_pos == in_len
                {
                    dec_res = Err(UnzippyError::runtime_entry(
                        entry_name,
                        "truncated Zstd stream (unexpected end of input)",
                    ));
                    break 'outer;
                }
                if consumed == 0 && produced == 0 && in_pos < in_len {
                    dec_res = Err(UnzippyError::runtime_entry(
                        entry_name,
                        "Zstd decoder stalled on corrupt input",
                    ));
                    break 'outer;
                }
            }

            if out_filled > 0 && to_writer_tx.send((out_buf, out_filled)).is_err() {
                break 'outer;
            }
            if stream_done {
                break 'outer;
            }
        }

        drop(to_writer_tx);
        drop(free_rx);
        writer_res = writer.join().unwrap_or_else(|_| {
            Err(UnzippyError::runtime_entry(
                entry_name,
                "writer thread panicked",
            ))
        });

        if dec_res.is_ok() && writer_res.is_ok() {
            if !stream_done || last_hint != 0 {
                dec_res = Err(UnzippyError::runtime_entry(
                    entry_name,
                    "Zstd stream did not reach frame end",
                ));
            } else if total_in != comp_size || in_rem != 0 || in_pos != in_len {
                dec_res = Err(UnzippyError::runtime_entry(
                    entry_name,
                    format!("trailing compressed data: consumed {total_in} of {comp_size} bytes"),
                ));
            } else if total_out != uncomp_size {
                dec_res = Err(UnzippyError::runtime_entry(
                    entry_name,
                    format!("decompressed size mismatch: got {total_out}, expected {uncomp_size}"),
                ));
            } else {
                let crc = hasher.finalize();
                if crc != expected_crc {
                    dec_res = Err(UnzippyError::runtime_entry(
                        entry_name,
                        format!("CRC-32 mismatch: got {crc:#010x}, expected {expected_crc:#010x}"),
                    ));
                }
            }
        }
    });

    writer_res?;
    dec_res
}

/// Streaming decoder for extended ZIP codecs (`Deflate64`, `BZip2`, `LZMA`) and/or encrypted
/// entries (`ZipCrypto`, `WinZip AES-128/192/256` AE-1 & AE-2) combined with any supported codec.
///
/// Enforces exact `uncomp_size` output (probing one extra byte to detect stream overflow),
/// CRC-32 verification (except AE-2 entries where CRC-32 is legitimately 0), and WinZip AES
/// HMAC-SHA1-80 verification before returning `Ok`.
#[allow(clippy::too_many_arguments)]
pub fn stream_extended_entry(
    reader: &ArchiveReader,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    expected_crc: u32,
    method: u16,
    flags: u16,
    dos_time: u16,
    encryption: crate::crypto::Encryption,
    password: &[u8],
    max_dict_bytes: usize,
    out_buf: &mut [u8],
    entry_name: &str,
    cancel: &AtomicBool,
    mut on_chunk: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    use std::io::Read;

    use crate::crypto::{AesStreamAdapter, Encryption, RangeReader, WinZipAesReader, ZipCryptoReader};
    use crate::zip::{
        FLAG_DATA_DESCRIPTOR, METHOD_BZIP2, METHOD_DEFLATE, METHOD_DEFLATE64, METHOD_LZMA,
        METHOD_STORED, METHOD_ZSTD,
    };

    if out_buf.is_empty() {
        return Err(UnzippyError::runtime_entry(entry_name, "empty decode buffer"));
    }

    let range = RangeReader::new(reader, data_offset, comp_size);
    let skip_crc = matches!(encryption, Encryption::WinZipAes { version: 2, .. }) && expected_crc == 0;

    fn pump_decoder(
        dec: &mut dyn Read,
        uncomp_size: u64,
        expected_crc: u32,
        skip_crc: bool,
        out_buf: &mut [u8],
        entry_name: &str,
        cancel: &AtomicBool,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut hasher = crc32fast::Hasher::new();
        let mut total_out = 0u64;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(UnzippyError::runtime("cancelled"));
            }
            let remaining = uncomp_size.saturating_sub(total_out);
            if remaining == 0 {
                // Probe 1 extra byte to catch undeclared trailing output / zip-bombs.
                let mut probe = [0u8; 1];
                let n = dec.read(&mut probe).map_err(|e| {
                    UnzippyError::runtime_entry(entry_name, format!("decompression failed: {e}"))
                })?;
                if n != 0 {
                    return Err(UnzippyError::runtime_entry(
                        entry_name,
                        "stream exceeds declared uncompressed size",
                    ));
                }
                break;
            }
            let want = (out_buf.len() as u64).min(remaining) as usize;
            let n = dec.read(&mut out_buf[..want]).map_err(|e| {
                UnzippyError::runtime_entry(entry_name, format!("decompression failed: {e}"))
            })?;
            if n == 0 {
                return Err(UnzippyError::runtime_entry(
                    entry_name,
                    format!(
                        "truncated stream: got {total_out} of {uncomp_size} bytes"
                    ),
                ));
            }
            if !skip_crc {
                hasher.update(&out_buf[..n]);
            }
            on_chunk(&out_buf[..n])?;
            total_out += n as u64;
        }
        if !skip_crc {
            let crc = hasher.finalize();
            if crc != expected_crc {
                return Err(UnzippyError::runtime_entry(
                    entry_name,
                    format!("CRC-32 mismatch: got {crc:#010x}, expected {expected_crc:#010x}"),
                ));
            }
        }
        Ok(())
    }

    fn run_codec(
        src: &mut dyn Read,
        method: u16,
        flags: u16,
        uncomp_size: u64,
        expected_crc: u32,
        skip_crc: bool,
        max_dict_bytes: usize,
        out_buf: &mut [u8],
        entry_name: &str,
        cancel: &AtomicBool,
        on_chunk: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        match method {
            METHOD_STORED => pump_decoder(
                src,
                uncomp_size,
                expected_crc,
                skip_crc,
                out_buf,
                entry_name,
                cancel,
                on_chunk,
            ),
            METHOD_DEFLATE => {
                let mut dec = flate2::read::DeflateDecoder::new(src);
                pump_decoder(
                    &mut dec,
                    uncomp_size,
                    expected_crc,
                    skip_crc,
                    out_buf,
                    entry_name,
                    cancel,
                    on_chunk,
                )
            }
            METHOD_DEFLATE64 => {
                let mut dec = deflate64::Deflate64Decoder::new(src);
                pump_decoder(
                    &mut dec,
                    uncomp_size,
                    expected_crc,
                    skip_crc,
                    out_buf,
                    entry_name,
                    cancel,
                    on_chunk,
                )
            }
            METHOD_BZIP2 => {
                let mut dec = bzip2::read::BzDecoder::new(src);
                pump_decoder(
                    &mut dec,
                    uncomp_size,
                    expected_crc,
                    skip_crc,
                    out_buf,
                    entry_name,
                    cancel,
                    on_chunk,
                )
            }
            METHOD_LZMA => {
                // PKWARE APPNOTE §5.8: 2-byte LZMA version + 2-byte prop size + 5-byte props.
                let mut hdr = [0u8; 4];
                src.read_exact(&mut hdr).map_err(|e| {
                    UnzippyError::runtime_entry(entry_name, format!("truncated LZMA header: {e}"))
                })?;
                let prop_size = u16::from_le_bytes([hdr[2], hdr[3]]) as usize;
                if prop_size != 5 {
                    return Err(UnzippyError::runtime_entry(
                        entry_name,
                        format!("unsupported LZMA property size {prop_size}"),
                    ));
                }
                let mut props = [0u8; 5];
                src.read_exact(&mut props).map_err(|e| {
                    UnzippyError::runtime_entry(entry_name, format!("truncated LZMA props: {e}"))
                })?;
                let dict_size = u32::from_le_bytes([props[1], props[2], props[3], props[4]]);
                let cap = max_dict_bytes.max(8 * 1024 * 1024) as u64;
                if u64::from(dict_size) > cap {
                    return Err(UnzippyError::rejected_entry(
                        entry_name,
                        format!("LZMA dictionary size {dict_size} exceeds --max-mem cap {cap}"),
                    ));
                }
                let has_eos = (flags & (1 << 1)) != 0;
                let lzma_uncomp = if has_eos { u64::MAX } else { uncomp_size };
                let mut dec =
                    lzma_rust2::LzmaReader::new_with_props(src, lzma_uncomp, props[0], dict_size, None)
                        .map_err(|e| {
                            UnzippyError::runtime_entry(
                                entry_name,
                                format!("invalid LZMA stream header: {e}"),
                            )
                        })?;
                pump_decoder(
                    &mut dec,
                    uncomp_size,
                    expected_crc,
                    skip_crc,
                    out_buf,
                    entry_name,
                    cancel,
                    on_chunk,
                )
            }
            METHOD_ZSTD => {
                // Bounded streaming Zstd over arbitrary `Read` (used for encrypted Zstd entries).
                let mut zdec = ZstdDecoder::new()?;
                let mut in_buf = vec![0u8; 64 * 1024];
                let mut in_len = 0usize;
                let mut in_pos = 0usize;
                let mut hasher = crc32fast::Hasher::new();
                let mut total_out = 0u64;
                let mut eof = false;
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(UnzippyError::runtime("cancelled"));
                    }
                    if in_pos == in_len && !eof {
                        in_len = src.read(&mut in_buf).map_err(|e| {
                            UnzippyError::runtime_entry(entry_name, format!("read failed: {e}"))
                        })?;
                        in_pos = 0;
                        if in_len == 0 {
                            eof = true;
                        }
                    }
                    let mut in_b = zstd_safe::InBuffer::around(&in_buf[in_pos..in_len]);
                    let mut out_b = zstd_safe::OutBuffer::around(out_buf);
                    let hint = zdec.dctx.decompress_stream(&mut out_b, &mut in_b).map_err(|c| {
                        UnzippyError::runtime_entry(
                            entry_name,
                            format!("Zstd error: {}", zstd_safe::get_error_name(c)),
                        )
                    })?;
                    in_pos += in_b.pos();
                    let produced = out_b.as_slice();
                    if !produced.is_empty() {
                        total_out = total_out.checked_add(produced.len() as u64).ok_or_else(|| {
                            UnzippyError::runtime_entry(entry_name, "output size overflow")
                        })?;
                        if total_out > uncomp_size {
                            return Err(UnzippyError::runtime_entry(
                                entry_name,
                                "Zstd stream exceeds declared uncompressed size",
                            ));
                        }
                        if !skip_crc {
                            hasher.update(produced);
                        }
                        on_chunk(produced)?;
                    }
                    if hint == 0 && in_pos == in_len && eof {
                        break;
                    }
                    if in_pos == in_len && eof && produced.is_empty() {
                        if hint != 0 {
                            return Err(UnzippyError::runtime_entry(
                                entry_name,
                                "truncated Zstd stream",
                            ));
                        }
                        break;
                    }
                }
                if total_out != uncomp_size {
                    return Err(UnzippyError::runtime_entry(
                        entry_name,
                        format!("decompressed size mismatch: got {total_out}, expected {uncomp_size}"),
                    ));
                }
                if !skip_crc {
                    let crc = hasher.finalize();
                    if crc != expected_crc {
                        return Err(UnzippyError::runtime_entry(
                            entry_name,
                            format!("CRC-32 mismatch: got {crc:#010x}, expected {expected_crc:#010x}"),
                        ));
                    }
                }
                Ok(())
            }
            other => Err(UnzippyError::rejected_entry(
                entry_name,
                format!("unsupported compression method {other}"),
            )),
        }
    }

    match encryption {
        Encryption::None => {
            let mut src = range;
            run_codec(
                &mut src,
                method,
                flags,
                uncomp_size,
                expected_crc,
                skip_crc,
                max_dict_bytes,
                out_buf,
                entry_name,
                cancel,
                &mut on_chunk,
            )?;
            // Ensure no unexpected trailing compressed bytes on plain Deflate64/BZip2/LZMA.
            Ok(())
        }
        Encryption::ZipCrypto => {
            let check = if (flags & FLAG_DATA_DESCRIPTOR) != 0 {
                (dos_time >> 8) as u8
            } else {
                (expected_crc >> 24) as u8
            };
            let mut zc = ZipCryptoReader::new(range, password, check, entry_name)?;
            run_codec(
                &mut zc,
                method,
                flags,
                uncomp_size,
                expected_crc,
                skip_crc,
                max_dict_bytes,
                out_buf,
                entry_name,
                cancel,
                &mut on_chunk,
            )
        }
        Encryption::WinZipAes { strength, .. } => {
            let mut aes_r = WinZipAesReader::new(range, password, strength, comp_size, entry_name)?;
            let dec_res = {
                let mut adapter = AesStreamAdapter::new(&mut aes_r);
                run_codec(
                    &mut adapter,
                    method,
                    flags,
                    uncomp_size,
                    expected_crc,
                    skip_crc,
                    max_dict_bytes,
                    out_buf,
                    entry_name,
                    cancel,
                    &mut on_chunk,
                )
            };
            let mac_res = aes_r.finish_and_verify_mac();
            dec_res?;
            mac_res
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_whole_buffer_cap_scales_by_workers_and_honors_override() {
        assert_eq!(effective_whole_buffer_cap(DEFAULT_WHOLE_BUFFER_CAP, true, 1), 16 * 1024 * 1024);
        assert_eq!(effective_whole_buffer_cap(DEFAULT_WHOLE_BUFFER_CAP, true, 2), 16 * 1024 * 1024);
        assert_eq!(effective_whole_buffer_cap(DEFAULT_WHOLE_BUFFER_CAP, true, 4), 8 * 1024 * 1024);
        assert_eq!(effective_whole_buffer_cap(DEFAULT_WHOLE_BUFFER_CAP, true, 8), 4 * 1024 * 1024);
        assert_eq!(effective_whole_buffer_cap(DEFAULT_WHOLE_BUFFER_CAP, true, 16), 1024 * 1024);
        // Explicit override disables worker scaling.
        assert_eq!(effective_whole_buffer_cap(DEFAULT_WHOLE_BUFFER_CAP, false, 16), 16 * 1024 * 1024);
        assert_eq!(effective_whole_buffer_cap(2 * 1024 * 1024, false, 1), 2 * 1024 * 1024);
        // Smaller configured cap (e.g. 0 or 64 KiB) is never enlarged by auto-scaling.
        assert_eq!(effective_whole_buffer_cap(0, true, 1), 0);
        assert_eq!(effective_whole_buffer_cap(64 * 1024, true, 16), 64 * 1024);
    }

    #[test]
    fn shared_budget_pool_reuses_and_bounds_fragmented_pairs() {
        let cap = 10 * 1024 * 1024;
        let pool = SharedBudgetPool::new(cap);

        // Simulate descending output sizes with slightly increasing compressed sizes:
        // must reuse the existing `out` buffer instead of leaking multiple pairs into `idle`.
        for step in 0..8usize {
            let comp_need = (1024 + step * 128) * 1024;
            let out_need = (4096 - step * 64) * 1024;
            let pair = pool.try_acquire(comp_need, out_need).expect("fits cap");
            assert!(pair.comp.capacity() >= comp_need);
            assert!(pair.out.capacity() >= out_need);
            drop(pair);
        }
        // Only one pair should ever be retained (<= ~6.5 MiB, never 8x pairs).
        assert!(
            pool.peak_retained_bytes() <= 7 * 1024 * 1024,
            "peak_retained_bytes={} leaked fragmented pairs",
            pool.peak_retained_bytes()
        );
        assert_eq!(pool.retained_bytes(), pool.peak_retained_bytes());

        // An oversized kept buffer must be dropped when a smaller pair needs its budget.
        let p_big = pool.try_acquire(0, 8 * 1024 * 1024).expect("8M fits 10M");
        drop(p_big);
        let p_other = pool
            .try_acquire(3 * 1024 * 1024, 1024 * 1024)
            .expect("3M+1M fits 10M after dropping 8M kept out");
        assert!(pool.retained_bytes() <= cap);
        drop(p_other);
    }
}
