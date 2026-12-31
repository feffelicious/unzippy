use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(target_arch = "x86_64")]
#[inline]
fn use_bmi2_fast_path() -> bool {
    static USE_BMI2: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *USE_BMI2.get_or_init(|| {
        let disabled = std::env::var("UNZIPPY_DISABLE_BMI2").is_ok_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        });
        !disabled && std::arch::is_x86_feature_detected!("bmi2")
    })
}

use zlib_rs::crc32::crc32_combine;
use zlib_rs::{Inflate, InflateFlush, Status};

use crate::codec::{LibdeflateDecoder, RawDecompressStatus, crc32_update, crc32_whole};
use crate::error::{Result, UnzippyError};
use crate::fs::AsyncPositionedHandle;
use crate::io::{ArchiveFile, ArchiveReader};
use crate::seek_index::{MAX_SIDECAR_BYTES, MAX_SPLITS_PER_ENTRY, SeekIndexStore, SeekSplit};

pub(crate) trait PositionedSink: Send {
    fn write_all_at(&mut self, offset: u64, data: &[u8], entry_display: &str) -> Result<()>;
}

impl PositionedSink for AsyncPositionedHandle {
    #[inline]
    fn write_all_at(&mut self, offset: u64, data: &[u8], entry_display: &str) -> Result<()> {
        AsyncPositionedHandle::write_all_at(self, offset, data, entry_display)
    }
}

const WINDOW_SIZE: usize = 32 * 1024;
const INPLACE_HEADROOM: usize = WINDOW_SIZE + 64; // 5-byte Stored dict header + 32 KiB dict + align prefix
const INPLACE_TAILROOM: usize = SENTINEL.len() + 8; // 42-bit sentinel tail (<= 7 bytes) + slack
const MIN_COMP_READ_CAP_BYTES: usize = 256 * 1024;
const SENTINEL: [u8; 4] = [0x55, 0x33, 0x69, 0x4B];
const MIN_SHARED_POOL_BYTES: usize = 12 * 1024 * 1024;
const MIN_CHUNK_COMP_BYTES: u64 = 128 * 1024;
const MAX_CHUNK_COMP_BYTES: u64 = 8 * 1024 * 1024;
const TARGET_CHUNK_UNCOMP_BYTES: u64 = 4 * 1024 * 1024;
const SCAN_FAST_BYTES: usize = 192 * 1024;
const SCAN_WINDOW_BYTES: u64 = 384 * 1024;
const MAX_CHUNK_OUT_CAP_BYTES: usize = 16 * 1024 * 1024;
const MAX_WAVE_RECOVERIES: usize = 32;
const MARKER_BIT: u16 = 0x8000;
const MARKER_MASK: u16 = 0x7FFF;
const LUT_LEN: usize = 65536;
const STREAM_BUF_BYTES: usize = 1024 * 1024;
const EARLY_HANDOFF_MIN_COMP_BITS: usize = 16 * 1024 * 8;

const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParallelDeflateOutcome {
    Completed {
        workers_used: usize,
        recorded_splits: Option<Vec<SeekSplit>>,
        hint_chunks_verified: usize,
        hint_rejected: bool,
    },
    FallbackToSerial,
}

/// LSB-first bit writer for tiny synthetic RFC 1951 alignment/sentinel frames.
struct SmallBitWriter {
    buf: [u8; 16],
    bit_pos: usize,
}

impl SmallBitWriter {
    fn new() -> Self {
        Self {
            buf: [0u8; 16],
            bit_pos: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, val: u32, count: u8) {
        for i in 0..count {
            let bit = ((val >> i) & 1) as u8;
            let byte_idx = self.bit_pos >> 3;
            let bit_idx = self.bit_pos & 7;
            self.buf[byte_idx] |= bit << bit_idx;
            self.bit_pos += 1;
        }
    }

    fn write_empty_fixed_block(&mut self) {
        // BFINAL=0 (1b: 0), BTYPE=01 (2b LSB-first: 1, 0), EOB 256 (7b: 0000000) -> 10 bits.
        self.write_bits(0b010, 3);
        self.write_bits(0, 7);
    }

    fn write_empty_dynamic_block(&mut self) {
        // 95 bits total (95 % 8 == 7, odd):
        // BFINAL=0, BTYPE=10 (LSB-first 0,1), HLIT=0, HDIST=0, HCLEN=15.
        self.write_bits(0b100, 3);
        self.write_bits(0, 5);
        self.write_bits(0, 5);
        self.write_bits(15, 4);

        // Code-length code lengths: sym 18 -> 1, sym 0 -> 2, sym 1 -> 2 (Kraft sum = 1.0).
        let mut cl = [0u8; 19];
        cl[2] = 1; // CL_ORDER[2] = 18
        cl[3] = 2; // CL_ORDER[3] = 0
        cl[17] = 2; // CL_ORDER[17] = 1
        for len in cl {
            self.write_bits(len as u32, 3);
        }
        // sym 18 -> "0" (0, 1b); sym 0 -> "10" (0b01, 2b); sym 1 -> "11" (0b11, 2b).
        // 138 zeros + 118 zeros = 256 zeros (syms 0..=255).
        self.write_bits(0, 1);
        self.write_bits(127, 7);
        self.write_bits(0, 1);
        self.write_bits(107, 7);
        self.write_bits(0b11, 2); // sym 256 len = 1
        self.write_bits(0b01, 2); // dist 0 len = 0
        self.write_bits(0, 1); // EOB sym 256
    }
}

/// Produce a zero-output RFC 1951 prefix ending exactly before bit `bit_in_byte` of `first_byte`,
/// merging the upper `8 - bit_in_byte` bits of `first_byte` into the final byte so callers can
/// feed `&comp[byte_off + 1..]` directly to `zlib_rs::Inflate` with zero bit shifting.
pub fn build_align_prefix(bit_in_byte: u8, first_byte: u8) -> ([u8; 16], usize) {
    let b = bit_in_byte & 7;
    if b == 0 {
        return ([0u8; 16], 0);
    }
    let mut bw = SmallBitWriter::new();
    let (dyn_cnt, fix_cnt) = match b {
        1 => (1, 1), // 105 % 8 == 1
        2 => (0, 1), //  10 % 8 == 2
        3 => (1, 2), // 115 % 8 == 3
        4 => (0, 2), //  20 % 8 == 4
        5 => (1, 3), // 125 % 8 == 5
        6 => (0, 3), //  30 % 8 == 6
        7 => (1, 0), //  95 % 8 == 7
        _ => unreachable!(),
    };
    for _ in 0..dyn_cnt {
        bw.write_empty_dynamic_block();
    }
    for _ in 0..fix_cnt {
        bw.write_empty_fixed_block();
    }
    debug_assert_eq!(bw.bit_pos & 7, b as usize);
    let last_idx = bw.bit_pos >> 3;
    let keep_mask = !((1u8 << b) - 1);
    bw.buf[last_idx] |= first_byte & keep_mask;
    (bw.buf, last_idx + 1)
}

/// Produce a 42-bit end-of-chunk sentinel (`BFINAL=1`, Fixed Huffman, 4 literal `SENTINEL` bytes,
/// EOB `256`), preserving the low `keep_bits` (`0..=7`) of `last_partial_byte`.
pub fn build_sentinel_tail(last_partial_byte: u8, keep_bits: u8) -> ([u8; 8], usize) {
    let kb = keep_bits & 7;
    let mut bw = SmallBitWriter::new();
    if kb > 0 {
        bw.write_bits((last_partial_byte & ((1u8 << kb) - 1)) as u32, kb);
    }
    write_sentinel_bits(&mut bw);
    let len = bw.bit_pos.div_ceil(8);
    let mut out = [0u8; 8];
    out.copy_from_slice(&bw.buf[..8]);
    (out, len)
}

fn write_sentinel_bits(bw: &mut SmallBitWriter) {
    bw.write_bits(0b011, 3); // BFINAL=1, BTYPE=01
    for &lit in &SENTINEL {
        debug_assert!(lit < 144);
        bw.write_bits((48u8 + lit).reverse_bits() as u32, 8);
    }
    bw.write_bits(0, 7); // EOB 256
}

/// Register-cached 64-bit LSB-first bit reader for high-speed RFC 1951 decoding.
struct FastBitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bitbuf: u64,
    bits_in_buf: u32,
    end_bit: usize,
}

impl<'a> FastBitReader<'a> {
    #[inline]
    fn new(data: &'a [u8], start_bit: usize, end_bit: usize) -> Self {
        let clamped_end = end_bit.min(data.len().saturating_mul(8));
        let byte_pos = start_bit >> 3;
        let bit_off = (start_bit & 7) as u32;
        let mut br = Self {
            data,
            byte_pos,
            bitbuf: 0,
            bits_in_buf: 0,
            end_bit: clamped_end,
        };
        if bit_off > 0 && byte_pos < data.len() {
            br.bitbuf = (data[byte_pos] >> bit_off) as u64;
            br.bits_in_buf = 8 - bit_off;
            br.byte_pos += 1;
        }
        br.refill();
        br
    }

    #[inline(always)]
    fn refill(&mut self) {
        if self.bits_in_buf >= 32 {
            return;
        }
        self.refill_full();
    }

    #[inline(always)]
    fn refill_full(&mut self) {
        if self.bits_in_buf >= 56 {
            return;
        }
        if self.byte_pos + 8 <= self.data.len() {
            let mut tmp = [0u8; 8];
            tmp.copy_from_slice(&self.data[self.byte_pos..self.byte_pos + 8]);
            let word = u64::from_le_bytes(tmp);
            self.bitbuf |= word << self.bits_in_buf;
            let bytes_consumed = (63 - self.bits_in_buf) >> 3;
            self.byte_pos += bytes_consumed as usize;
            self.bits_in_buf += bytes_consumed * 8;
        } else {
            while self.bits_in_buf <= 56 && self.byte_pos < self.data.len() {
                self.bitbuf |= (self.data[self.byte_pos] as u64) << self.bits_in_buf;
                self.byte_pos += 1;
                self.bits_in_buf += 8;
            }
        }
    }

    #[inline(always)]
    fn bit_pos(&self) -> usize {
        self.byte_pos * 8 - self.bits_in_buf as usize
    }

    #[inline(always)]
    fn bits_left(&self) -> usize {
        self.end_bit.saturating_sub(self.bit_pos())
    }

    #[inline(always)]
    fn drop_bits(&mut self, count: u32) {
        self.bitbuf >>= count;
        self.bits_in_buf -= count;
    }

    #[inline(always)]
    fn read_bits(&mut self, count: u32) -> Option<u32> {
        if count == 0 {
            return Some(0);
        }
        if self.bits_in_buf < count {
            self.refill();
        }
        if self.bits_left() < count as usize {
            return None;
        }
        let v = (self.bitbuf & ((1u64 << count) - 1)) as u32;
        self.drop_bits(count);
        Some(v)
    }

    #[inline]
    fn align_to_byte(&mut self) -> Option<u8> {
        let rem = self.bit_pos() & 7;
        if rem == 0 {
            return Some(0);
        }
        let need = (8 - rem) as u32;
        Some(self.read_bits(need)? as u8)
    }

    #[inline]
    fn read_u16_aligned(&mut self) -> Option<u16> {
        debug_assert_eq!(self.bit_pos() & 7, 0);
        if self.bits_left() < 16 {
            return None;
        }
        let b = self.bit_pos() >> 3;
        let v = u16::from_le_bytes([self.data[b], self.data[b + 1]]);
        self.set_bit_pos((b + 2) * 8);
        Some(v)
    }

    #[inline]
    fn read_bytes_aligned(&mut self, len: usize) -> Option<&'a [u8]> {
        debug_assert_eq!(self.bit_pos() & 7, 0);
        if self.bits_left() < len.saturating_mul(8) {
            return None;
        }
        let b = self.bit_pos() >> 3;
        self.set_bit_pos((b + len) * 8);
        Some(&self.data[b..b + len])
    }

    #[inline]
    fn set_bit_pos(&mut self, bit: usize) {
        self.byte_pos = bit >> 3;
        self.bitbuf = 0;
        self.bits_in_buf = 0;
        let bit_off = (bit & 7) as u32;
        if bit_off > 0 && self.byte_pos < self.data.len() {
            self.bitbuf = (self.data[self.byte_pos] >> bit_off) as u64;
            self.bits_in_buf = 8 - bit_off;
            self.byte_pos += 1;
        }
        self.refill();
    }
}

/// Zero-allocation 7-bit lookup table for RFC 1951 code-length alphabets (128 bytes on stack).
/// Entry format: `(symbol << 3) | len` (`0` = invalid).
struct ClTable {
    lut: [u8; 128],
}

impl ClTable {
    fn build(lengths: &[u8]) -> Option<Self> {
        let mut counts = [0u16; 8];
        let mut max_bits = 0u8;
        let mut total_syms = 0usize;
        for &l in lengths {
            if l > 7 {
                return None;
            }
            if l > 0 {
                counts[l as usize] += 1;
                if l > max_bits {
                    max_bits = l;
                }
                total_syms += 1;
            }
        }
        if total_syms == 0 {
            return None;
        }
        let mut left: i32 = 1;
        for &c in counts.iter().skip(1) {
            left <<= 1;
            left -= c as i32;
            if left < 0 {
                return None;
            }
        }
        if left > 0 && !(total_syms == 1 && max_bits == 1) {
            return None;
        }

        let mut next_code = [0u32; 8];
        let mut code = 0u32;
        for bits in 1..=7usize {
            code = (code + counts[bits - 1] as u32) << 1;
            next_code[bits] = code;
        }

        let mut lut = [0u8; 128];
        for (sym, &len) in lengths.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let l = len as usize;
            let c = next_code[l];
            next_code[l] += 1;
            let rev = (c as u8).reverse_bits() >> (8 - l);
            let step = 1usize << l;
            let entry = ((sym as u8) << 3) | len;
            let mut k = rev as usize;
            while k < 128 {
                lut[k] = entry;
                k += step;
            }
        }
        Some(Self { lut })
    }

    #[inline(always)]
    fn decode(&self, br: &mut FastBitReader<'_>) -> Option<u8> {
        if br.bits_in_buf < 7 {
            br.refill();
        }
        let entry = self.lut[(br.bitbuf & 0x7F) as usize];
        let len = (entry & 7) as u32;
        if len == 0 || br.bits_left() < len as usize {
            return None;
        }
        br.drop_bits(len);
        Some(entry >> 3)
    }
}

#[inline]
fn is_valid_huffman_lengths(lengths: &[u8], allow_single_code: bool, allow_empty: bool) -> bool {
    let mut counts = [0u16; 16];
    let mut max_bits = 0u8;
    let mut total_syms = 0usize;
    for &l in lengths {
        if l > 15 {
            return false;
        }
        if l > 0 {
            counts[l as usize] += 1;
            if l > max_bits {
                max_bits = l;
            }
            total_syms += 1;
        }
    }
    if total_syms == 0 {
        return allow_empty;
    }
    let mut left: i32 = 1;
    for &c in counts.iter().skip(1) {
        left <<= 1;
        left -= c as i32;
        if left < 0 {
            return false;
        }
    }
    left == 0 || (allow_single_code && total_syms == 1 && max_bits == 1)
}

#[inline(always)]
fn parse_dynamic_lengths(br: &mut FastBitReader<'_>) -> Option<([u8; 316], usize, usize)> {
    let hlit = br.read_bits(5)? as usize + 257;
    let hdist = br.read_bits(5)? as usize + 1;
    let hclen = br.read_bits(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return None;
    }
    let mut cl_lens = [0u8; 19];
    for &idx in CL_ORDER.iter().take(hclen) {
        cl_lens[idx] = br.read_bits(3)? as u8;
    }
    let cl_table = ClTable::build(&cl_lens)?;
    let total = hlit + hdist;
    let mut lens = [0u8; 316];
    let mut i = 0usize;
    while i < total {
        let sym = cl_table.decode(br)?;
        match sym {
            0..=15 => {
                lens[i] = sym;
                i += 1;
            }
            16 => {
                if i == 0 {
                    return None;
                }
                let rep = br.read_bits(2)? as usize + 3;
                if i + rep > total {
                    return None;
                }
                let prev = lens[i - 1];
                lens[i..i + rep].fill(prev);
                i += rep;
            }
            17 => {
                let rep = br.read_bits(3)? as usize + 3;
                if i + rep > total {
                    return None;
                }
                lens[i..i + rep].fill(0);
                i += rep;
            }
            18 => {
                let rep = br.read_bits(7)? as usize + 11;
                if i + rep > total {
                    return None;
                }
                lens[i..i + rep].fill(0);
                i += rep;
            }
            _ => return None,
        }
    }
    if lens[256] == 0 {
        return None;
    }
    if !is_valid_huffman_lengths(&lens[..hlit], true, false)
        || !is_valid_huffman_lengths(&lens[hlit..total], true, true)
    {
        return None;
    }
    Some((lens, hlit, total))
}

const FAST_LL_BITS: u32 = 10;
const FAST_LL_SIZE: usize = 1 << FAST_LL_BITS;
const FAST_DIST_BITS: u32 = 9;
const FAST_DIST_SIZE: usize = 1 << FAST_DIST_BITS;
const RESOLVE_TILE_BYTES: usize = 32 * 1024;

/// Packed `u32` literal/length Huffman table (4 KiB L1-hot primary):
/// - bits `0..4`: code length (`0` if `> 10` bits or invalid -> `decode_slow_reg`)
/// - bit `31 == 0`: literal byte in bits `8..16`
/// - bit `31 == 1 && bit 30 == 1`: EOB (symbol `256`)
/// - bit `31 == 1 && bit 30 == 0`: length `base` in bits `16..26`, `extra_bits` in bits `8..12`
struct FastLLTable {
    primary: [u32; FAST_LL_SIZE],
    max_bits: u8,
    counts: [u16; 16],
    symbols: [u16; 288],
    first_code: [u32; 16],
    first_sym: [usize; 16],
}

impl FastLLTable {
    fn build(lengths: &[u8], allow_single_code: bool) -> Option<Self> {
        let mut counts = [0u16; 16];
        let mut max_bits = 0u8;
        let mut total_syms = 0usize;
        for &l in lengths {
            if l > 15 {
                return None;
            }
            if l > 0 {
                counts[l as usize] += 1;
                if l > max_bits {
                    max_bits = l;
                }
                total_syms += 1;
            }
        }
        if total_syms == 0 {
            return None;
        }
        let mut left: i32 = 1;
        for &c in counts.iter().skip(1) {
            left <<= 1;
            left -= c as i32;
            if left < 0 {
                return None;
            }
        }
        if left > 0 && !(allow_single_code && total_syms == 1 && max_bits == 1) {
            return None;
        }

        let mut offsets = [0usize; 16];
        let mut next_code = [0u32; 16];
        let mut first_code = [0u32; 16];
        let mut first_sym = [0usize; 16];
        let mut code = 0u32;
        let mut sym_off = 0usize;
        for bits in 1..=15usize {
            code = (code + counts[bits - 1] as u32) << 1;
            next_code[bits] = code;
            first_code[bits] = code;
            first_sym[bits] = sym_off;
            offsets[bits] = sym_off;
            sym_off += counts[bits] as usize;
        }

        let mut symbols = [0u16; 288];
        let mut primary = [0u32; FAST_LL_SIZE];
        for (sym, &len) in lengths.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let l = len as usize;
            let idx = offsets[l];
            offsets[l] += 1;
            symbols[idx] = sym as u16;
            let c = next_code[l];
            next_code[l] += 1;
            if l <= FAST_LL_BITS as usize {
                let entry = if sym < 256 {
                    ((sym as u32) << 8) | (len as u32)
                } else if sym == 256 {
                    (1u32 << 31) | (1u32 << 30) | (len as u32)
                } else if sym <= 285 {
                    let li = sym - 257;
                    (1u32 << 31)
                        | ((LEN_BASE[li] as u32) << 16)
                        | ((LEN_EXTRA[li] as u32) << 8)
                        | (len as u32)
                } else {
                    0
                };
                if entry != 0 {
                    let rev = (c as u16).reverse_bits() >> (16 - l);
                    let step = 1usize << l;
                    let mut k = rev as usize;
                    while k < FAST_LL_SIZE {
                        primary[k] = entry;
                        k += step;
                    }
                }
            }
        }
        Some(Self {
            primary,
            max_bits,
            counts,
            symbols,
            first_code,
            first_sym,
        })
    }

    #[inline(always)]
    fn decode_slow_reg(&self, bitbuf: &mut u64, bits_in_buf: &mut u32) -> Option<u16> {
        if self.max_bits == 0 {
            return None;
        }
        let mut code = 0u32;
        let mut bb = *bitbuf;
        for bits in 1..=(self.max_bits as usize) {
            code = (code << 1) | ((bb & 1) as u32);
            bb >>= 1;
            let cnt = self.counts[bits] as u32;
            if cnt > 0 && code >= self.first_code[bits] && code - self.first_code[bits] < cnt {
                *bitbuf >>= bits as u32;
                *bits_in_buf -= bits as u32;
                let idx = self.first_sym[bits] + (code - self.first_code[bits]) as usize;
                return Some(self.symbols[idx]);
            }
        }
        None
    }

    #[inline(always)]
    fn decode_slow_buf(&self, br: &mut FastBitReader<'_>) -> Option<u16> {
        self.decode_slow_reg(&mut br.bitbuf, &mut br.bits_in_buf)
    }

    #[inline(always)]
    fn decode_checked(&self, br: &mut FastBitReader<'_>) -> Option<u16> {
        if br.bits_in_buf < 15 {
            br.refill_full();
        }
        let entry = self.primary[(br.bitbuf & ((FAST_LL_SIZE - 1) as u64)) as usize];
        let len = entry & 0xF;
        if len > 0 {
            if (entry as i32) >= 0 && (entry & (1u32 << 30)) == 0 {
                if br.bits_left() < len as usize {
                    return None;
                }
                br.drop_bits(len);
                return Some(((entry >> 8) & 0xFF) as u16);
            }
            if (entry as i32) < 0 && (entry & (1u32 << 30)) != 0 {
                if br.bits_left() < len as usize {
                    return None;
                }
                br.drop_bits(len);
                return Some(256);
            }
        }
        // Fallback to exact bit-by-bit decode for compound 2-literal, length, or >11-bit codes near EOF.
        if self.max_bits == 0 {
            return None;
        }
        let mut code = 0u32;
        for bits in 1..=(self.max_bits as usize) {
            let bit = br.read_bits(1)?;
            code = (code << 1) | bit;
            let cnt = self.counts[bits] as u32;
            if cnt > 0 && code >= self.first_code[bits] && code - self.first_code[bits] < cnt {
                let idx = self.first_sym[bits] + (code - self.first_code[bits]) as usize;
                return Some(self.symbols[idx]);
            }
        }
        None
    }
}

/// Packed `u32` distance Huffman table (2 KiB L1-hot primary):
/// - bits `0..4`: code length (`0` if `> 9` bits or invalid -> `decode_slow_buf`)
/// - bits `8..12`: `DIST_EXTRA`
/// - bits `16..32`: `DIST_BASE`
struct FastDistTable {
    primary: [u32; FAST_DIST_SIZE],
    max_bits: u8,
    counts: [u16; 16],
    symbols: [u16; 32],
    first_code: [u32; 16],
    first_sym: [usize; 16],
}

impl FastDistTable {
    fn build(lengths: &[u8], allow_single_code: bool, allow_empty: bool) -> Option<Self> {
        let mut counts = [0u16; 16];
        let mut max_bits = 0u8;
        let mut total_syms = 0usize;
        for &l in lengths {
            if l > 15 {
                return None;
            }
            if l > 0 {
                counts[l as usize] += 1;
                if l > max_bits {
                    max_bits = l;
                }
                total_syms += 1;
            }
        }
        if total_syms == 0 {
            if !allow_empty {
                return None;
            }
            return Some(Self {
                primary: [0u32; FAST_DIST_SIZE],
                max_bits: 0,
                counts,
                symbols: [0u16; 32],
                first_code: [0u32; 16],
                first_sym: [0usize; 16],
            });
        }
        let mut left: i32 = 1;
        for &c in counts.iter().skip(1) {
            left <<= 1;
            left -= c as i32;
            if left < 0 {
                return None;
            }
        }
        if left > 0 && !(allow_single_code && total_syms == 1 && max_bits == 1) {
            return None;
        }

        let mut offsets = [0usize; 16];
        let mut next_code = [0u32; 16];
        let mut first_code = [0u32; 16];
        let mut first_sym = [0usize; 16];
        let mut code = 0u32;
        let mut sym_off = 0usize;
        for bits in 1..=15usize {
            code = (code + counts[bits - 1] as u32) << 1;
            next_code[bits] = code;
            first_code[bits] = code;
            first_sym[bits] = sym_off;
            offsets[bits] = sym_off;
            sym_off += counts[bits] as usize;
        }

        let mut symbols = [0u16; 32];
        let mut primary = [0u32; FAST_DIST_SIZE];
        for (sym, &len) in lengths.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let l = len as usize;
            let idx = offsets[l];
            offsets[l] += 1;
            symbols[idx] = sym as u16;
            let c = next_code[l];
            next_code[l] += 1;
            if l <= FAST_DIST_BITS as usize && sym < 30 {
                let entry = ((DIST_BASE[sym] as u32) << 16)
                    | ((DIST_EXTRA[sym] as u32) << 8)
                    | (len as u32);
                let rev = (c as u16).reverse_bits() >> (16 - l);
                let step = 1usize << l;
                let mut k = rev as usize;
                while k < FAST_DIST_SIZE {
                    primary[k] = entry;
                    k += step;
                }
            }
        }
        Some(Self {
            primary,
            max_bits,
            counts,
            symbols,
            first_code,
            first_sym,
        })
    }

    #[inline(always)]
    fn decode_slow_reg(&self, bitbuf: &mut u64, bits_in_buf: &mut u32) -> Option<u16> {
        if self.max_bits == 0 {
            return None;
        }
        let mut code = 0u32;
        let mut bb = *bitbuf;
        for bits in 1..=(self.max_bits as usize) {
            code = (code << 1) | ((bb & 1) as u32);
            bb >>= 1;
            let cnt = self.counts[bits] as u32;
            if cnt > 0 && code >= self.first_code[bits] && code - self.first_code[bits] < cnt {
                *bitbuf >>= bits as u32;
                *bits_in_buf -= bits as u32;
                let idx = self.first_sym[bits] + (code - self.first_code[bits]) as usize;
                return Some(self.symbols[idx]);
            }
        }
        None
    }

    #[inline(always)]
    fn decode_slow_buf(&self, br: &mut FastBitReader<'_>) -> Option<u16> {
        self.decode_slow_reg(&mut br.bitbuf, &mut br.bits_in_buf)
    }

    #[inline(always)]
    fn decode_checked(&self, br: &mut FastBitReader<'_>) -> Option<u16> {
        if self.max_bits == 0 {
            return None;
        }
        let mut code = 0u32;
        for bits in 1..=(self.max_bits as usize) {
            let bit = br.read_bits(1)?;
            code = (code << 1) | bit;
            let cnt = self.counts[bits] as u32;
            if cnt > 0 && code >= self.first_code[bits] && code - self.first_code[bits] < cnt {
                let idx = self.first_sym[bits] + (code - self.first_code[bits]) as usize;
                return Some(self.symbols[idx]);
            }
        }
        None
    }
}

fn fixed_fast_tables() -> (FastLLTable, FastDistTable) {
    let mut ll = [0u8; 288];
    ll[0..=143].fill(8);
    ll[144..=255].fill(9);
    ll[256..=279].fill(7);
    ll[280..=287].fill(8);
    let d = [5u8; 32];
    (
        FastLLTable::build(&ll, false).expect("valid fixed ll"),
        FastDistTable::build(&d, false, false).expect("valid fixed dist"),
    )
}

fn parse_dynamic_fast_tables(br: &mut FastBitReader<'_>) -> Option<(FastLLTable, FastDistTable)> {
    let (lens, hlit, total) = parse_dynamic_lengths(br)?;
    let ll = FastLLTable::build(&lens[..hlit], true)?;
    let dist = FastDistTable::build(&lens[hlit..total], true, true)?;
    Some((ll, dist))
}

#[inline(always)]
fn push_match_u16(
    prefix: &mut Vec<u16>,
    max_win_dist: &mut u16,
    distance: usize,
    length: usize,
) {
    let cur_len = prefix.len();
    if distance <= cur_len {
        let src_start = cur_len - distance;
        if distance >= length {
            prefix.extend_from_within(src_start..src_start + length);
        } else if distance == 1 {
            let fill = prefix[src_start];
            prefix.resize(cur_len + length, fill);
        } else {
            prefix.reserve(length);
            let mut copied = 0usize;
            while copied < length {
                let take = (distance + copied).min(length - copied);
                prefix.extend_from_within(src_start..src_start + take);
                copied += take;
            }
        }
    } else {
        prefix.reserve(length);
        let unresolved = (distance - cur_len).min(length);
        *max_win_dist = (*max_win_dist).max((distance - cur_len) as u16);
        for j in 0..unresolved {
            let win_dist = distance - cur_len - j;
            prefix.push(MARKER_BIT | ((win_dist - 1) as u16));
        }
        let rem = length - unresolved;
        if rem > 0 {
            if distance >= rem {
                prefix.extend_from_within(0..rem);
            } else {
                let mut copied = 0usize;
                while copied < rem {
                    let take = (distance + copied).min(rem - copied);
                    prefix.extend_from_within(0..take);
                    copied += take;
                }
            }
        }
    }
}

/// Grow `prefix` in bounded steps up to `max_symbols + 16` so the fast loop has >= 288 `u16`s
/// of writable spare capacity without ever exceeding `max_symbols + 16`.
#[inline]
fn ensure_fast_prefix_cap(prefix: &mut Vec<u16>, max_symbols: usize) {
    let cur = prefix.len();
    if cur.saturating_add(288) > max_symbols {
        return;
    }
    if prefix.capacity().saturating_sub(cur) >= 288 {
        return;
    }
    let cap_limit = max_symbols.saturating_add(16);
    let target = (prefix.capacity().max(64 * 1024).saturating_mul(2))
        .max(cur.saturating_add(288))
        .min(cap_limit);
    if target > prefix.capacity() {
        prefix.reserve_exact(target - cur);
    }
}

/// Exact bounded capacity growth for `prefix` in Stored / tail paths so `prefix.capacity()`
/// never exceeds `max_symbols + 16`.
#[inline]
fn ensure_prefix_cap_bounded(prefix: &mut Vec<u16>, need_extra: usize, max_symbols: usize) {
    let cur = prefix.len();
    let need_total = cur.saturating_add(need_extra);
    if prefix.capacity() >= need_total {
        return;
    }
    let cap_limit = max_symbols.saturating_add(16);
    let target = need_total.min(cap_limit);
    if target > prefix.capacity() {
        prefix.reserve_exact(target - cur);
    }
}

/// Fast word-at-a-time (`u64` / `[u64; 2]`) LZ77 match copy into raw `prefix` buffer.
///
/// # Safety
/// - `base` must point to a valid writable allocation of at least `out_len + length + 16` `u16`s.
/// - `base[0..out_len]` must be initialized.
/// - `1 <= distance <= WINDOW_SIZE` and `1 <= length <= 258`.
#[inline(always)]
unsafe fn copy_match_u16_fast(
    base: *mut u16,
    out_len: usize,
    max_win_dist: &mut u16,
    distance: usize,
    length: usize,
) {
    if distance <= out_len {
        let dst = unsafe { base.add(out_len) };
        let src = unsafe { dst.sub(distance) };
        let end = unsafe { dst.add(length) };
        if distance >= 4 {
            // SAFETY: `distance >= 4` implies `src[0..4]` is strictly `< dst`, and `+16` slop holds.
            unsafe {
                std::ptr::write_unaligned(
                    dst as *mut u64,
                    std::ptr::read_unaligned(src as *const u64),
                );
            }
            if length > 4 {
                if distance >= 8 {
                    unsafe {
                        std::ptr::write_unaligned(
                            dst.add(4) as *mut u64,
                            std::ptr::read_unaligned(src.add(4) as *const u64),
                        );
                    }
                    if length > 8 {
                        let mut s = unsafe { src.add(8) };
                        let mut d = unsafe { dst.add(8) };
                        while d < end {
                            unsafe {
                                std::ptr::write_unaligned(
                                    d as *mut [u64; 2],
                                    std::ptr::read_unaligned(s as *const [u64; 2]),
                                );
                                s = s.add(8);
                                d = d.add(8);
                            }
                        }
                    }
                } else {
                    let mut s = unsafe { src.add(4) };
                    let mut d = unsafe { dst.add(4) };
                    while d < end {
                        unsafe {
                            std::ptr::write_unaligned(
                                d as *mut u64,
                                std::ptr::read_unaligned(s as *const u64),
                            );
                            s = s.add(4);
                            d = d.add(4);
                        }
                    }
                }
            }
        } else if distance == 1 {
            let v = unsafe { *src } as u64;
            let fill = v.wrapping_mul(0x0001_0001_0001_0001u64);
            let mut d = dst;
            while d < end {
                unsafe {
                    std::ptr::write_unaligned(d as *mut u64, fill);
                    d = d.add(4);
                }
            }
        } else if distance == 2 {
            let pair = unsafe { std::ptr::read_unaligned(src as *const u32) } as u64;
            let fill = pair | (pair << 32);
            let mut d = dst;
            while d < end {
                unsafe {
                    std::ptr::write_unaligned(d as *mut u64, fill);
                    d = d.add(4);
                }
            }
        } else {
            // distance == 3
            for i in 0..length {
                unsafe {
                    *dst.add(i) = *src.add(i);
                }
            }
        }
    } else {
        let unresolved = (distance - out_len).min(length);
        *max_win_dist = (*max_win_dist).max((distance - out_len) as u16);
        let dst = unsafe { base.add(out_len) };
        for j in 0..unresolved {
            let win_dist = distance - out_len - j;
            unsafe {
                *dst.add(j) = MARKER_BIT | ((win_dist - 1) as u16);
            }
        }
        let rem = length - unresolved;
        if rem > 0 {
            let dst2 = unsafe { dst.add(unresolved) };
            for i in 0..rem {
                unsafe {
                    *dst2.add(i) = *base.add(i);
                }
            }
        }
    }
}

/// Fast dense `Vec<u16>` marker decoder using packed `u32` Huffman tables, register-hoisted
/// branchless 64-bit bitbuffer refill, 3-literal / literal+match speculation, and raw `u64`/`u128`
/// LZ77 copies with zero per-token bounds/capacity checks in the hot loop.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn decode_chunk_markers_fast_impl(
    data: &[u8],
    start_bit: usize,
    stop_bit: usize,
    is_last_chunk: bool,
    max_symbols: usize,
    check_early_handoff: bool,
    prefix: &mut Vec<u16>,
    max_win_dist: &mut u16,
    fixed: &(FastLLTable, FastDistTable),
) -> MarkerStep {
    *max_win_dist = 0;
    let safe_end_byte = stop_bit.min(data.len().saturating_mul(8)) >> 3;
    let mut br = FastBitReader::new(data, start_bit, stop_bit);
    let data_ptr = data.as_ptr();

    loop {
        let bp = br.bit_pos();
        if !is_last_chunk && bp == stop_bit {
            return MarkerStep::ReachedEnd {
                saw_bfinal: false,
                end_bit: bp,
            };
        }
        if !is_last_chunk && bp > stop_bit {
            return MarkerStep::Failed;
        }
        let Some(bfinal) = br.read_bits(1) else {
            return MarkerStep::Failed;
        };
        let Some(btype) = br.read_bits(2) else {
            return MarkerStep::Failed;
        };
        match btype {
            0 => {
                if br.align_to_byte().is_none() {
                    return MarkerStep::Failed;
                }
                let (Some(len), Some(nlen)) = (br.read_u16_aligned(), br.read_u16_aligned()) else {
                    return MarkerStep::Failed;
                };
                if (len ^ nlen) != 0xFFFF {
                    return MarkerStep::Failed;
                }
                let Some(bytes) = br.read_bytes_aligned(len as usize) else {
                    return MarkerStep::Failed;
                };
                if prefix.len() + bytes.len() > max_symbols {
                    return MarkerStep::ExceededMaxOut;
                }
                ensure_prefix_cap_bounded(prefix, bytes.len(), max_symbols);
                prefix.extend(bytes.iter().map(|&b| b as u16));
            }
            1 | 2 => {
                let dyn_pair;
                let (ll, dist) = if btype == 1 {
                    (&fixed.0, &fixed.1)
                } else {
                    let Some(pair) = parse_dynamic_fast_tables(&mut br) else {
                        return MarkerStep::Failed;
                    };
                    dyn_pair = pair;
                    (&dyn_pair.0, &dyn_pair.1)
                };
                'block: loop {
                    ensure_fast_prefix_cap(prefix, max_symbols);
                    let fast_out_limit = prefix
                        .capacity()
                        .saturating_sub(288)
                        .min(max_symbols.saturating_sub(288));

                    if br.byte_pos + 8 <= safe_end_byte
                        && prefix.len() <= fast_out_limit
                        && br.bits_in_buf <= 63
                    {
                        let mut bitbuf = br.bitbuf;
                        let mut bits_in_buf = br.bits_in_buf;
                        let mut byte_pos = br.byte_pos;
                        let mut out_len = prefix.len();
                        let base_ptr = prefix.as_mut_ptr();
                        let ll_pri = &ll.primary;
                        let dist_pri = &dist.primary;
                        let mut hit_eob = false;
                        let mut failed = false;

                        while byte_pos + 8 <= safe_end_byte && out_len <= fast_out_limit {
                            // Branchless 64-bit refill: guarantees `bits_in_buf in 56..=63`.
                            let word = unsafe {
                                std::ptr::read_unaligned(data_ptr.add(byte_pos) as *const u64)
                            }
                            .to_le();
                            bitbuf |= word << bits_in_buf;
                            byte_pos += ((63 - bits_in_buf) >> 3) as usize;
                            bits_in_buf |= 56;

                            let mut entry = ll_pri[(bitbuf & ((FAST_LL_SIZE - 1) as u64)) as usize];
                            let mut len = entry & 0xF;
                            if len != 0 {
                                if (entry as i32) >= 0 {
                                    unsafe {
                                        *base_ptr.add(out_len) = ((entry >> 8) & 0xFF) as u16;
                                    }
                                    out_len += 1;
                                    bitbuf >>= len;
                                    bits_in_buf -= len;

                                    // Speculate 2nd token from the same >= 46-bit buffer.
                                    let entry2 =
                                        ll_pri[(bitbuf & ((FAST_LL_SIZE - 1) as u64)) as usize];
                                    let len2 = entry2 & 0xF;
                                    if len2 != 0 && (entry2 as i32) >= 0 {
                                        unsafe {
                                            *base_ptr.add(out_len) = ((entry2 >> 8) & 0xFF) as u16;
                                        }
                                        out_len += 1;
                                        bitbuf >>= len2;
                                        bits_in_buf -= len2;

                                        // Speculate 3rd literal from the same >= 36-bit buffer.
                                        let entry3 =
                                            ll_pri[(bitbuf & ((FAST_LL_SIZE - 1) as u64)) as usize];
                                        let len3 = entry3 & 0xF;
                                        if len3 != 0 && (entry3 as i32) >= 0 {
                                            unsafe {
                                                *base_ptr.add(out_len) =
                                                    ((entry3 >> 8) & 0xFF) as u16;
                                            }
                                            out_len += 1;
                                            bitbuf >>= len3;
                                            bits_in_buf -= len3;
                                        }
                                        continue;
                                    } else if len2 != 0 && (entry2 & (1u32 << 30)) == 0 {
                                        // 2nd token is a fast match; worst-case bits = 10+5+15+13 = 43 <= 46.
                                        entry = entry2;
                                        len = len2;
                                    } else {
                                        continue;
                                    }
                                } else if (entry & (1u32 << 30)) != 0 {
                                    bitbuf >>= len;
                                    bits_in_buf -= len;
                                    hit_eob = true;
                                    break;
                                }

                                // Fast-table length + distance match (branchless extra-bit reads).
                                bitbuf >>= len;
                                bits_in_buf -= len;
                                let leb = (entry >> 8) & 0xF;
                                let extra = (bitbuf & ((1u64 << leb) - 1)) as usize;
                                bitbuf >>= leb;
                                bits_in_buf -= leb;
                                let length = ((entry >> 16) & 0x3FF) as usize + extra;

                                let dentry =
                                    dist_pri[(bitbuf & ((FAST_DIST_SIZE - 1) as u64)) as usize];
                                let dlen = dentry & 0xF;
                                let distance = if dlen != 0 {
                                    bitbuf >>= dlen;
                                    bits_in_buf -= dlen;
                                    let deb_bits = (dentry >> 8) & 0xF;
                                    let deb = (bitbuf & ((1u64 << deb_bits) - 1)) as usize;
                                    bitbuf >>= deb_bits;
                                    bits_in_buf -= deb_bits;
                                    (dentry >> 16) as usize + deb
                                } else {
                                    let Some(dsym) = dist.decode_slow_reg(&mut bitbuf, &mut bits_in_buf)
                                    else {
                                        failed = true;
                                        break;
                                    };
                                    if dsym >= 30 {
                                        failed = true;
                                        break;
                                    }
                                    let di = dsym as usize;
                                    let deb_bits = DIST_EXTRA[di] as u32;
                                    let deb = (bitbuf & ((1u64 << deb_bits) - 1)) as usize;
                                    bitbuf >>= deb_bits;
                                    bits_in_buf -= deb_bits;
                                    DIST_BASE[di] as usize + deb
                                };
                                if distance == 0 || distance > WINDOW_SIZE {
                                    failed = true;
                                    break;
                                }
                                unsafe {
                                    copy_match_u16_fast(
                                        base_ptr,
                                        out_len,
                                        max_win_dist,
                                        distance,
                                        length,
                                    );
                                }
                                out_len += length;
                            } else {
                                // Slow LL code (> 10 bits). `bits_in_buf >= 56` covers worst-case 48b match.
                                let Some(sym) = ll.decode_slow_reg(&mut bitbuf, &mut bits_in_buf) else {
                                    failed = true;
                                    break;
                                };
                                if sym < 256 {
                                    unsafe {
                                        *base_ptr.add(out_len) = sym;
                                    }
                                    out_len += 1;
                                } else if sym == 256 {
                                    hit_eob = true;
                                    break;
                                } else if sym <= 285 {
                                    let li = (sym - 257) as usize;
                                    let leb = LEN_EXTRA[li] as u32;
                                    let eb = (bitbuf & ((1u64 << leb) - 1)) as usize;
                                    bitbuf >>= leb;
                                    bits_in_buf -= leb;
                                    let length = LEN_BASE[li] as usize + eb;
                                    let Some(dsym) =
                                        dist.decode_slow_reg(&mut bitbuf, &mut bits_in_buf)
                                    else {
                                        failed = true;
                                        break;
                                    };
                                    if dsym >= 30 {
                                        failed = true;
                                        break;
                                    }
                                    let di = dsym as usize;
                                    let deb_bits = DIST_EXTRA[di] as u32;
                                    let deb = (bitbuf & ((1u64 << deb_bits) - 1)) as usize;
                                    bitbuf >>= deb_bits;
                                    bits_in_buf -= deb_bits;
                                    let distance = DIST_BASE[di] as usize + deb;
                                    if distance == 0 || distance > WINDOW_SIZE {
                                        failed = true;
                                        break;
                                    }
                                    unsafe {
                                        copy_match_u16_fast(
                                            base_ptr,
                                            out_len,
                                            max_win_dist,
                                            distance,
                                            length,
                                        );
                                    }
                                    out_len += length;
                                } else {
                                    failed = true;
                                    break;
                                }
                            }
                        }

                        br.bitbuf = bitbuf;
                        br.bits_in_buf = bits_in_buf;
                        br.byte_pos = byte_pos;
                        unsafe {
                            prefix.set_len(out_len);
                        }
                        if failed {
                            return MarkerStep::Failed;
                        }
                        if hit_eob {
                            break 'block;
                        }
                        if br.byte_pos + 8 <= safe_end_byte
                            && prefix.len().saturating_add(288) <= max_symbols
                        {
                            continue 'block;
                        }
                    }

                    // Safe tail path for final <= 8 input bytes or final <= 288 output symbols.
                    let Some(sym) = ll.decode_checked(&mut br) else {
                        return MarkerStep::Failed;
                    };
                    if sym < 256 {
                        if prefix.len() >= max_symbols {
                            return MarkerStep::ExceededMaxOut;
                        }
                        ensure_prefix_cap_bounded(prefix, 1, max_symbols);
                        prefix.push(sym);
                    } else if sym == 256 {
                        break 'block;
                    } else if sym <= 285 {
                        let li = (sym - 257) as usize;
                        let Some(eb) = br.read_bits(LEN_EXTRA[li] as u32) else {
                            return MarkerStep::Failed;
                        };
                        let length = LEN_BASE[li] as usize + eb as usize;
                        let Some(dsym) = dist.decode_checked(&mut br) else {
                            return MarkerStep::Failed;
                        };
                        if dsym >= 30 {
                            return MarkerStep::Failed;
                        }
                        let di = dsym as usize;
                        let Some(deb) = br.read_bits(DIST_EXTRA[di] as u32) else {
                            return MarkerStep::Failed;
                        };
                        let distance = DIST_BASE[di] as usize + deb as usize;
                        if distance == 0 || distance > WINDOW_SIZE {
                            return MarkerStep::Failed;
                        }
                        if prefix.len() + length > max_symbols {
                            return MarkerStep::ExceededMaxOut;
                        }
                        ensure_prefix_cap_bounded(prefix, length, max_symbols);
                        push_match_u16(prefix, max_win_dist, distance, length);
                    } else {
                        return MarkerStep::Failed;
                    }
                }
            }
            _ => return MarkerStep::Failed,
        }

        if bfinal != 0 {
            if is_last_chunk {
                return MarkerStep::ReachedEnd {
                    saw_bfinal: true,
                    end_bit: br.bit_pos(),
                };
            }
            return MarkerStep::Failed;
        }

        if check_early_handoff
            && prefix.len() >= WINDOW_SIZE
            && br.bits_left() >= EARLY_HANDOFF_MIN_COMP_BITS
        {
            let tail = &prefix[prefix.len() - WINDOW_SIZE..];
            if tail.iter().all(|&v| v < MARKER_BIT) {
                let mut dict = Box::new([0u8; WINDOW_SIZE]);
                for (dst, &src) in dict.iter_mut().zip(tail) {
                    *dst = src as u8;
                }
                return MarkerStep::Cleared {
                    handoff_bit: br.bit_pos(),
                    dict,
                };
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "bmi2")]
#[allow(clippy::too_many_arguments)]
unsafe fn decode_chunk_markers_fast_bmi2(
    data: &[u8],
    start_bit: usize,
    stop_bit: usize,
    is_last_chunk: bool,
    max_symbols: usize,
    check_early_handoff: bool,
    prefix: &mut Vec<u16>,
    max_win_dist: &mut u16,
    fixed: &(FastLLTable, FastDistTable),
) -> MarkerStep {
    decode_chunk_markers_fast_impl(
        data,
        start_bit,
        stop_bit,
        is_last_chunk,
        max_symbols,
        check_early_handoff,
        prefix,
        max_win_dist,
        fixed,
    )
}

#[allow(clippy::too_many_arguments)]
fn decode_chunk_markers_fast(
    data: &[u8],
    start_bit: usize,
    stop_bit: usize,
    is_last_chunk: bool,
    max_symbols: usize,
    check_early_handoff: bool,
    prefix: &mut Vec<u16>,
    max_win_dist: &mut u16,
    fixed: &(FastLLTable, FastDistTable),
) -> MarkerStep {
    #[cfg(target_arch = "x86_64")]
    if use_bmi2_fast_path() {
        return unsafe {
            decode_chunk_markers_fast_bmi2(
                data,
                start_bit,
                stop_bit,
                is_last_chunk,
                max_symbols,
                check_early_handoff,
                prefix,
                max_win_dist,
                fixed,
            )
        };
    }
    decode_chunk_markers_fast_impl(
        data,
        start_bit,
        stop_bit,
        is_last_chunk,
        max_symbols,
        check_early_handoff,
        prefix,
        max_win_dist,
        fixed,
    )
}

/// Scalar 8x-unrolled `u16 -> u8` resolve via a 64 KiB lookup table into raw `dst`.
///
/// # Safety
/// `dst` must be writable for at least `src.len()` bytes.
#[inline]
unsafe fn resolve_u16_scalar_raw(src: &[u16], dst: *mut u8, lut: &[u8; LUT_LEN]) {
    let (s_chunks, s_rem) = src.as_chunks::<8>();
    let mut d = dst;
    for sc in s_chunks {
        let word = u64::from_ne_bytes([
            lut[sc[0] as usize],
            lut[sc[1] as usize],
            lut[sc[2] as usize],
            lut[sc[3] as usize],
            lut[sc[4] as usize],
            lut[sc[5] as usize],
            lut[sc[6] as usize],
            lut[sc[7] as usize],
        ]);
        unsafe {
            std::ptr::write_unaligned(d as *mut u64, word);
            d = d.add(8);
        }
    }
    for &s in s_rem {
        unsafe {
            *d = lut[s as usize];
            d = d.add(1);
        }
    }
}

/// Pure AVX2 narrow for marker-free `u16` slices (`max_win_dist == 0`): 32 bytes per iteration
/// with zero branches and zero 64 KiB LUT traffic.
///
/// # Safety
/// Caller must verify `is_x86_feature_detected!("avx2")`, all elements `< 256`, and `dst` writable.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn narrow_u16_clean_avx2(src: &[u16], dst: *mut u8) {
    use std::arch::x86_64::*;

    let mut i = 0usize;
    let n = src.len();
    let s_ptr = src.as_ptr();
    while i + 32 <= n {
        let v0 = unsafe { _mm256_loadu_si256(s_ptr.add(i) as *const __m256i) };
        let v1 = unsafe { _mm256_loadu_si256(s_ptr.add(i + 16) as *const __m256i) };
        let p = _mm256_packus_epi16(v0, v1);
        let ordered = _mm256_permute4x64_epi64::<0xD8>(p);
        unsafe {
            _mm256_storeu_si256(dst.add(i) as *mut __m256i, ordered);
        }
        i += 32;
    }
    while i < n {
        unsafe {
            *dst.add(i) = *s_ptr.add(i) as u8;
        }
        i += 1;
    }
}

/// Pure AArch64 NEON narrow for marker-free `u16` slices (`max_win_dist == 0`): 16 bytes per iteration.
///
/// # Safety
/// All elements must be `< 256`, and `dst` must be writable for `src.len()` bytes.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn narrow_u16_clean_neon(src: &[u16], dst: *mut u8) {
    use std::arch::aarch64::*;

    let mut i = 0usize;
    let n = src.len();
    let s_ptr = src.as_ptr();
    while i + 16 <= n {
        let v0 = unsafe { vld1q_u16(s_ptr.add(i)) };
        let v1 = unsafe { vld1q_u16(s_ptr.add(i + 8)) };
        let packed = vcombine_u8(vmovn_u16(v0), vmovn_u16(v1));
        unsafe {
            vst1q_u8(dst.add(i), packed);
        }
        i += 16;
    }
    while i < n {
        unsafe {
            *dst.add(i) = *s_ptr.add(i) as u8;
        }
        i += 1;
    }
}

/// Dispatch `u16 -> u8` resolve:
/// - When `has_markers == false` (`max_win_dist == 0`): pure branchless AVX2 / NEON narrow.
/// - When `has_markers == true`: 100% branchless 8x-unrolled scalar LUT (avoids per-vector
///   mispredictions and microcoded gather penalties).
///
/// # Safety
/// `dst` must be writable for at least `src.len()` bytes.
#[inline]
unsafe fn resolve_u16_raw(src: &[u16], dst: *mut u8, lut: &[u8; LUT_LEN], has_markers: bool) {
    if !has_markers {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                unsafe {
                    narrow_u16_clean_avx2(src, dst);
                }
                return;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            unsafe {
                narrow_u16_clean_neon(src, dst);
            }
            return;
        }
    }
    unsafe {
        resolve_u16_scalar_raw(src, dst, lut);
    }
}

/// Resolve `src` directly into `out`'s uninitialized spare capacity in L1d-resident 8 KiB tiles
/// (`8 KiB` tile + `32.25 KiB` active LUT fits cleanly inside a 48 KiB L1d cache), fusing CRC-32
/// on each tile while still hot in L1d.
fn resolve_u16_lut_into_vec_crc(
    src: &[u16],
    out: &mut Vec<u8>,
    lut: &[u8; LUT_LEN],
    has_markers: bool,
) -> u32 {
    let plen = src.len();
    out.clear();
    if out.capacity() < plen {
        out.reserve_exact(plen);
    }
    let spare = &mut out.spare_capacity_mut()[..plen];
    let mut crc = 0u32;
    if !has_markers {
        for (s_tile, d_tile) in src
            .chunks(RESOLVE_TILE_BYTES)
            .zip(spare.chunks_mut(RESOLVE_TILE_BYTES))
        {
            unsafe {
                resolve_u16_raw(s_tile, d_tile.as_mut_ptr() as *mut u8, lut, false);
            }
            let init_tile =
                unsafe { std::slice::from_raw_parts(d_tile.as_ptr() as *const u8, d_tile.len()) };
            crc = crc32_update(crc, init_tile);
        }
    } else {
        for (s_tile, d_tile) in src
            .chunks(RESOLVE_TILE_BYTES)
            .zip(spare.chunks_mut(RESOLVE_TILE_BYTES))
        {
            unsafe {
                resolve_u16_scalar_raw(s_tile, d_tile.as_mut_ptr() as *mut u8, lut);
            }
            let init_tile =
                unsafe { std::slice::from_raw_parts(d_tile.as_ptr() as *const u8, d_tile.len()) };
            crc = crc32_update(crc, init_tile);
        }
    }
    unsafe { out.set_len(plen) };
    crc
}

/// Branchless 8x-unrolled `u16 -> u8` resolve via a 64 KiB lookup table:
/// `lut[0..256]` is identity and `lut[0x8000..0x8000 + max_win_dist]` holds `win` reversed.
#[inline]
fn resolve_u16_lut(src: &[u16], dst: &mut [u8], lut: &[u8; LUT_LEN]) {
    debug_assert_eq!(src.len(), dst.len());
    let (s_chunks, s_rem) = src.as_chunks::<8>();
    let (d_chunks, d_rem) = dst.as_chunks_mut::<8>();
    for (sc, dc) in s_chunks.iter().zip(d_chunks.iter_mut()) {
        *dc = [
            lut[sc[0] as usize],
            lut[sc[1] as usize],
            lut[sc[2] as usize],
            lut[sc[3] as usize],
            lut[sc[4] as usize],
            lut[sc[5] as usize],
            lut[sc[6] as usize],
            lut[sc[7] as usize],
        ];
    }
    for (&s, d) in s_rem.iter().zip(d_rem.iter_mut()) {
        *d = lut[s as usize];
    }
}

/// Separate cold-path SIMD narrow + CRC-32 for marker-free chunks (`max_win_dist == 0`).
#[inline(never)]
fn resolve_u16_clean_crc_tiled(src: &[u16], lut: &[u8; LUT_LEN]) -> u32 {
    let mut tile = [0u8; RESOLVE_TILE_BYTES];
    let mut crc = 0u32;
    for chunk in src.chunks(RESOLVE_TILE_BYTES) {
        let n = chunk.len();
        unsafe {
            resolve_u16_raw(chunk, tile.as_mut_ptr(), lut, false);
        }
        crc = crc32_update(crc, &tile[..n]);
    }
    crc
}

/// L1-resident 32 KiB tiled resolve + CRC-32 for `-t` mode (zero heap write traffic).
fn resolve_u16_lut_crc_tiled(src: &[u16], lut: &[u8; LUT_LEN]) -> u32 {
    let mut tile = [0u8; RESOLVE_TILE_BYTES];
    let mut crc = 0u32;
    for chunk in src.chunks(RESOLVE_TILE_BYTES) {
        let n = chunk.len();
        resolve_u16_lut(chunk, &mut tile[..n], lut);
        crc = crc32_update(crc, &tile[..n]);
    }
    crc
}

enum MarkerStep {
    Cleared {
        handoff_bit: usize,
        dict: Box<[u8; WINDOW_SIZE]>,
    },
    ReachedEnd {
        saw_bfinal: bool,
        end_bit: usize,
    },
    ExceededMaxOut,
    Failed,
}

/// M2.2: Detect chunks whose leading valid `BTYPE=00` Stored-block run emits `>= 32 KiB`
/// (or comprises the entire chunk), making the chunk provably independent of prior history.
fn is_stored_start_independent(
    data: &[u8],
    rel_start: usize,
    rel_end: usize,
    is_last_chunk: bool,
) -> bool {
    let mut br = FastBitReader::new(data, rel_start, rel_end);
    let mut stored_bytes = 0usize;
    loop {
        let bp = br.bit_pos();
        if !is_last_chunk && bp == rel_end {
            return stored_bytes > 0;
        }
        if !is_last_chunk && bp > rel_end {
            return false;
        }
        let Some(bfinal) = br.read_bits(1) else {
            return false;
        };
        let Some(btype) = br.read_bits(2) else {
            return false;
        };
        if btype != 0 {
            return stored_bytes >= WINDOW_SIZE;
        }
        if bfinal != 0 && !is_last_chunk {
            return false;
        }
        if br.align_to_byte().is_none() {
            return false;
        }
        let (Some(len), Some(nlen)) = (br.read_u16_aligned(), br.read_u16_aligned()) else {
            return false;
        };
        if (len ^ nlen) != 0xFFFF {
            return false;
        }
        if br.read_bytes_aligned(len as usize).is_none() {
            return false;
        }
        stored_bytes = stored_bytes.saturating_add(len as usize);
        if stored_bytes >= WINDOW_SIZE {
            return true;
        }
        if bfinal != 0 {
            return true;
        }
    }
}

/// M4.1: Lightweight stream classification from at most two 192 KiB Stored-block probes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamProfile {
    StoredDominated,
    DynamicOnly,
}

impl StreamProfile {
    #[inline]
    fn as_str(self) -> &'static str {
        match self {
            Self::StoredDominated => "stored",
            Self::DynamicOnly => "dynamic",
        }
    }

    #[inline]
    fn skip_stored_pass(self) -> bool {
        matches!(self, Self::DynamicOnly)
    }
}

/// Maximum consecutive `Z_SYNC_FLUSH` empty Stored blocks (`LEN=0, NLEN=0xFFFF`) skipped
/// inside `verify_block_chain_fast` before rejecting degenerate streams (Wave 1F).
const MAX_CONSECUTIVE_EMPTY_STORED: usize = 64;

/// Pass 1: Byte-aligned Stored blocks (`LEN == 0` sync-flush marker or `LEN >= 1024`,
/// `LEN ^ NLEN == 0xFFFF`).
/// Returns `next_bit = (b + 4 + len) * 8`, which is exact and byte-aligned.
fn scan_stored_block_start(
    window: &[u8],
    scan_end_bit: usize,
    total_window_bits: usize,
    fixed_fast: &(FastLLTable, FastDistTable),
    empty_stored_skipped: &mut usize,
) -> Option<usize> {
    let scan_end_byte = (scan_end_bit / 8).min(window.len().saturating_sub(4));
    for b in 1..scan_end_byte {
        let len = u16::from_le_bytes([window[b], window[b + 1]]);
        if len != 0 && len < 1024 {
            continue;
        }
        let nlen = u16::from_le_bytes([window[b + 2], window[b + 3]]);
        if (len ^ nlen) != 0xFFFF {
            continue;
        }
        let has_hdr = if b >= 2 {
            let prev = u16::from_le_bytes([window[b - 2], window[b - 1]]);
            (6..=13).any(|k| ((prev >> k) & 0x07) == 0)
        } else {
            let prev = window[b - 1];
            (0..=5).any(|k| ((prev >> k) & 0x07) == 0)
        };
        if !has_hdr {
            continue;
        }
        let next_byte = b + 4 + len as usize;
        let next_bit = next_byte * 8;
        if next_bit + 16 >= total_window_bits {
            continue;
        }
        let mut local_skipped = 0usize;
        if verify_block_chain_fast(
            window,
            next_bit,
            total_window_bits,
            None,
            fixed_fast,
            &mut local_skipped,
        ) {
            *empty_stored_skipped = empty_stored_skipped
                .saturating_add(local_skipped)
                .saturating_add(usize::from(len == 0));
            return Some(next_bit);
        }
    }
    None
}

/// Single-pass O(1)-memory Huffman block validator using packed `u32` tables.
/// Returns `(tokens, out_bytes)` on EOB (`256`) if `tokens > 0`.
#[inline(always)]
fn decode_huff_block_verify(
    br: &mut FastBitReader<'_>,
    ll: &FastLLTable,
    dist: &FastDistTable,
    safe_end_byte: usize,
    clean_bytes: &mut usize,
) -> Option<(usize, usize)> {
    let mut tokens = 0usize;
    let mut out_bytes = 0usize;
    loop {
        if br.bits_in_buf < 48 && br.byte_pos + 8 <= safe_end_byte {
            br.refill_full();
        }
        if br.bits_in_buf >= 48 && br.byte_pos <= safe_end_byte {
            let entry = ll.primary[(br.bitbuf & ((FAST_LL_SIZE - 1) as u64)) as usize];
            let len = entry & 0xF;
            let (length, distance) = if len != 0 {
                br.drop_bits(len);
                if (entry as i32) >= 0 {
                    tokens += 1;
                    out_bytes += 1;
                    *clean_bytes = clean_bytes.saturating_add(1);
                    let entry2 = ll.primary[(br.bitbuf & ((FAST_LL_SIZE - 1) as u64)) as usize];
                    let len2 = entry2 & 0xF;
                    if len2 != 0 && (entry2 as i32) >= 0 {
                        br.drop_bits(len2);
                        tokens += 1;
                        out_bytes += 1;
                        *clean_bytes = clean_bytes.saturating_add(1);
                    }
                    if tokens > 1_048_576 {
                        return None;
                    }
                    continue;
                }
                if (entry & (1u32 << 30)) != 0 {
                    return if tokens > 0 {
                        Some((tokens, out_bytes))
                    } else {
                        None
                    };
                }
                let leb = (entry >> 8) & 0xF;
                let extra = (br.bitbuf & ((1u64 << leb) - 1)) as usize;
                br.drop_bits(leb);
                let l = ((entry >> 16) & 0x3FF) as usize + extra;
                let dentry = dist.primary[(br.bitbuf & ((FAST_DIST_SIZE - 1) as u64)) as usize];
                let dlen = dentry & 0xF;
                let d = if dlen != 0 {
                    br.drop_bits(dlen);
                    let deb_bits = (dentry >> 8) & 0xF;
                    let deb = (br.bitbuf & ((1u64 << deb_bits) - 1)) as usize;
                    br.drop_bits(deb_bits);
                    (dentry >> 16) as usize + deb
                } else {
                    let dsym = dist.decode_slow_buf(br)?;
                    if dsym >= 30 {
                        return None;
                    }
                    let di = dsym as usize;
                    let deb_bits = DIST_EXTRA[di] as u32;
                    let deb = (br.bitbuf & ((1u64 << deb_bits) - 1)) as usize;
                    br.drop_bits(deb_bits);
                    DIST_BASE[di] as usize + deb
                };
                (l, d)
            } else {
                let sym = ll.decode_slow_buf(br)?;
                if sym < 256 {
                    tokens += 1;
                    out_bytes += 1;
                    *clean_bytes = clean_bytes.saturating_add(1);
                    if tokens > 1_048_576 {
                        return None;
                    }
                    continue;
                } else if sym == 256 {
                    return if tokens > 0 {
                        Some((tokens, out_bytes))
                    } else {
                        None
                    };
                } else if sym <= 285 {
                    let li = (sym - 257) as usize;
                    let leb = LEN_EXTRA[li] as u32;
                    let eb = if leb == 0 {
                        0
                    } else {
                        let v = (br.bitbuf & ((1u64 << leb) - 1)) as usize;
                        br.drop_bits(leb);
                        v
                    };
                    let l = LEN_BASE[li] as usize + eb;
                    let dsym = dist.decode_slow_buf(br)?;
                    if dsym >= 30 {
                        return None;
                    }
                    let di = dsym as usize;
                    let deb_bits = DIST_EXTRA[di] as u32;
                    let deb = if deb_bits == 0 {
                        0
                    } else {
                        let v = (br.bitbuf & ((1u64 << deb_bits) - 1)) as usize;
                        br.drop_bits(deb_bits);
                        v
                    };
                    (l, DIST_BASE[di] as usize + deb)
                } else {
                    return None;
                }
            };
            if distance == 0 || distance > WINDOW_SIZE {
                return None;
            }
            if distance <= *clean_bytes {
                *clean_bytes = clean_bytes.saturating_add(length);
            } else {
                *clean_bytes = 0;
            }
            tokens += 1;
            out_bytes += length;
        } else {
            let sym = ll.decode_checked(br)?;
            if sym < 256 {
                tokens += 1;
                out_bytes += 1;
                *clean_bytes = clean_bytes.saturating_add(1);
            } else if sym == 256 {
                return if tokens > 0 {
                    Some((tokens, out_bytes))
                } else {
                    None
                };
            } else if sym <= 285 {
                let li = (sym - 257) as usize;
                let eb = br.read_bits(LEN_EXTRA[li] as u32)?;
                let length = LEN_BASE[li] as usize + eb as usize;
                let dsym = dist.decode_checked(br)?;
                if dsym >= 30 {
                    return None;
                }
                let di = dsym as usize;
                let deb = br.read_bits(DIST_EXTRA[di] as u32)?;
                let distance = DIST_BASE[di] as usize + deb as usize;
                if distance == 0 || distance > WINDOW_SIZE {
                    return None;
                }
                if distance <= *clean_bytes {
                    *clean_bytes = clean_bytes.saturating_add(length);
                } else {
                    *clean_bytes = 0;
                }
                tokens += 1;
                out_bytes += length;
            } else {
                return None;
            }
        }
        if tokens > 1_048_576 {
            return None;
        }
    }
}

/// Confirm a candidate interior block start using packed `u32` tables and O(1) memory.
/// Accepts when either `clean_bytes >= WINDOW_SIZE` (after >= 1 valid block) OR
/// `(blocks_ok >= 2 && total_out >= 4096)`.
///
/// Wave 1F: Empty `Z_SYNC_FLUSH` Stored blocks (`BTYPE=00, LEN=0, NLEN=0xFFFF`) are stepped
/// over without incrementing `blocks_ok` (capped at `MAX_CONSECUTIVE_EMPTY_STORED`).
#[inline(always)]
fn verify_block_chain_fast(
    window: &[u8],
    start_bit: usize,
    total_window_bits: usize,
    first_dyn: Option<(&FastLLTable, &FastDistTable, FastBitReader<'_>)>,
    fixed_fast: &(FastLLTable, FastDistTable),
    empty_stored_skipped: &mut usize,
) -> bool {
    let safe_end_byte = total_window_bits.min(window.len().saturating_mul(8)) >> 3;
    let mut blocks_ok = 0usize;
    let mut total_out = 0usize;
    let mut clean_bytes = 0usize;
    let mut consecutive_empty = 0usize;
    let mut local_empty_skipped = 0usize;

    let mut br = if let Some((ll, dist, mut dyn_br)) = first_dyn {
        let Some((_toks, out_bytes)) =
            decode_huff_block_verify(&mut dyn_br, ll, dist, safe_end_byte, &mut clean_bytes)
        else {
            return false;
        };
        blocks_ok = 1;
        total_out = out_bytes;
        if clean_bytes >= WINDOW_SIZE {
            return true;
        }
        dyn_br
    } else {
        FastBitReader::new(window, start_bit, total_window_bits)
    };

    while blocks_ok < 2 {
        let Some(bfinal) = br.read_bits(1) else {
            return false;
        };
        if bfinal != 0 {
            return false;
        }
        let Some(btype) = br.read_bits(2) else {
            return false;
        };
        match btype {
            0 => {
                if br.align_to_byte().is_none() {
                    return false;
                }
                let (Some(len), Some(nlen)) = (br.read_u16_aligned(), br.read_u16_aligned()) else {
                    return false;
                };
                if (len ^ nlen) != 0xFFFF {
                    return false;
                }
                if len == 0 {
                    consecutive_empty += 1;
                    if consecutive_empty > MAX_CONSECUTIVE_EMPTY_STORED {
                        return false;
                    }
                    local_empty_skipped += 1;
                    continue;
                }
                consecutive_empty = 0;
                if br.read_bytes_aligned(len as usize).is_none() {
                    return false;
                }
                clean_bytes = clean_bytes.saturating_add(len as usize);
                total_out += len as usize;
            }
            1 | 2 => {
                let dyn_pair;
                let (ll, dist) = if btype == 1 {
                    (&fixed_fast.0, &fixed_fast.1)
                } else {
                    let Some(pair) = parse_dynamic_fast_tables(&mut br) else {
                        return false;
                    };
                    dyn_pair = pair;
                    (&dyn_pair.0, &dyn_pair.1)
                };
                let Some((_toks, out_bytes)) =
                    decode_huff_block_verify(&mut br, ll, dist, safe_end_byte, &mut clean_bytes)
                else {
                    return false;
                };
                consecutive_empty = 0;
                total_out += out_bytes;
            }
            _ => return false,
        }
        blocks_ok += 1;
        if clean_bytes >= WINDOW_SIZE {
            *empty_stored_skipped = empty_stored_skipped.saturating_add(local_empty_skipped);
            return true;
        }
    }
    if total_out >= 4096 {
        *empty_stored_skipped = empty_stored_skipped.saturating_add(local_empty_skipped);
        true
    } else {
        false
    }
}

/// Fast two-pass candidate block-boundary scan with zero heap allocation:
/// 1. Byte-aligned `BTYPE=00` Stored-block scan (skipped first when `skip_stored_pass` is true).
/// 2. Bit-level `BFINAL=0, BTYPE=10` Dynamic Huffman scan with Kraft pre-filter and single-pass
///    `FastLLTable`/`FastDistTable` verification (reusing parsed tables for block 1).
///
/// When `skip_stored_pass` is true and Pass 2 finds nothing, falls back to Pass 1.
#[inline(always)]
fn find_candidate_block_start_impl(
    window: &[u8],
    scan_end_bit: usize,
    total_window_bits: usize,
    fixed_fast: &(FastLLTable, FastDistTable),
    skip_stored_pass: bool,
    empty_stored_skipped: &mut usize,
) -> Option<usize> {
    if !skip_stored_pass
        && let Some(bit) = scan_stored_block_start(
            window,
            scan_end_bit,
            total_window_bits,
            fixed_fast,
            empty_stored_skipped,
        )
    {
        return Some(bit);
    }

    // Pass 2: Dynamic Huffman block starts (`BFINAL=0, BTYPE=10`).
    let max_dyn_bit = scan_end_bit.min(window.len().saturating_sub(4).saturating_mul(8));
    for bit in 0..max_dyn_bit {
        if bit + 16 >= total_window_bits {
            break;
        }
        let byte_idx = bit >> 3;
        let bit_off = bit & 7;
        let word = u32::from_le_bytes([
            window[byte_idx],
            window[byte_idx + 1],
            window[byte_idx + 2],
            window[byte_idx + 3],
        ]) >> bit_off;
        if (word & 0x07) != 0b100 {
            continue;
        }
        let hlit_raw = (word >> 3) & 0x1F;
        let hdist_raw = (word >> 8) & 0x1F;
        if hlit_raw > 29 || hdist_raw > 29 {
            continue;
        }
        let mut br = FastBitReader::new(window, bit + 3, total_window_bits);
        let Some((lens, hlit, total)) = parse_dynamic_lengths(&mut br) else {
            continue;
        };
        let Some(ll) = FastLLTable::build(&lens[..hlit], true) else {
            continue;
        };
        let Some(dist) = FastDistTable::build(&lens[hlit..total], true, true) else {
            continue;
        };
        if verify_block_chain_fast(
            window,
            bit,
            total_window_bits,
            Some((&ll, &dist, br)),
            fixed_fast,
            empty_stored_skipped,
        ) {
            return Some(bit);
        }
    }

    if skip_stored_pass {
        return scan_stored_block_start(
            window,
            scan_end_bit,
            total_window_bits,
            fixed_fast,
            empty_stored_skipped,
        );
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "bmi2")]
unsafe fn find_candidate_block_start_bmi2(
    window: &[u8],
    scan_end_bit: usize,
    total_window_bits: usize,
    fixed_fast: &(FastLLTable, FastDistTable),
    skip_stored_pass: bool,
    empty_stored_skipped: &mut usize,
) -> Option<usize> {
    find_candidate_block_start_impl(
        window,
        scan_end_bit,
        total_window_bits,
        fixed_fast,
        skip_stored_pass,
        empty_stored_skipped,
    )
}

fn find_candidate_block_start(
    window: &[u8],
    scan_end_bit: usize,
    total_window_bits: usize,
    fixed_fast: &(FastLLTable, FastDistTable),
    skip_stored_pass: bool,
    empty_stored_skipped: &mut usize,
) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    if use_bmi2_fast_path() {
        return unsafe {
            find_candidate_block_start_bmi2(
                window,
                scan_end_bit,
                total_window_bits,
                fixed_fast,
                skip_stored_pass,
                empty_stored_skipped,
            )
        };
    }
    find_candidate_block_start_impl(
        window,
        scan_end_bit,
        total_window_bits,
        fixed_fast,
        skip_stored_pass,
        empty_stored_skipped,
    )
}

/// M4.1: Sample up to two 192 KiB windows (`< 1 MiB` total) on large compressible entries
/// to decide whether to skip Pass 1 Stored scanning during Stage A discovery.
fn probe_stream_profile(
    reader: &ArchiveReader,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    fixed_fast: &(FastLLTable, FastDistTable),
) -> StreamProfile {
    if comp_size < 32 * 1024 * 1024 || uncomp_size.saturating_mul(2) < comp_size.saturating_mul(3) {
        return StreamProfile::StoredDominated;
    }
    let mut win = vec![0u8; SCAN_FAST_BYTES];
    let mut probe_skipped = 0usize;
    for off in [comp_size / 4, comp_size.saturating_mul(5) / 8] {
        let avail = (comp_size.saturating_sub(off)).min(SCAN_FAST_BYTES as u64) as usize;
        if avail < 64 {
            continue;
        }
        if reader
            .read_exact_at(data_offset + off, &mut win[..avail])
            .is_ok()
            && scan_stored_block_start(
                &win[..avail],
                (avail / 2) * 8,
                avail * 8,
                fixed_fast,
                &mut probe_skipped,
            )
            .is_some()
        {
            return StreamProfile::StoredDominated;
        }
    }
    StreamProfile::DynamicOnly
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InflateRangeResult {
    Ok { saw_bfinal: bool, out_offset: usize },
    ExceededMaxOut,
    Failed,
}

/// Feed a compressed bit range `[handoff_bit .. end_bit)` into `libdeflate` **in place**
/// using checked front headroom (`INPLACE_HEADROOM`) and rear tailroom (`INPLACE_TAILROOM`),
/// priming any prior sliding window via a byte-aligned `BTYPE=00` Stored block prefix and
/// appending the 42-bit sentinel on non-last chunks with ZERO payload `memcpy`.
///
/// Layout of `comp_buf`:
///   - `[0 .. INPLACE_HEADROOM]` = writable front headroom
///   - `[INPLACE_HEADROOM .. INPLACE_HEADROOM + payload_len]` = raw compressed payload
///   - `[INPLACE_HEADROOM + payload_len .. INPLACE_HEADROOM + payload_len + INPLACE_TAILROOM]` = writable tailroom
///
/// Callers must not re-read `comp_buf` after this call returns (boundary bytes may be overwritten).
/// Returns `out_offset = dlen` so callers can slice `&out[out_offset..]` with zero `memmove`.
#[allow(clippy::too_many_arguments)]
fn inflate_bit_range_inplace(
    dec: &mut LibdeflateDecoder,
    tiny_scratch: &mut Vec<u8>,
    comp_buf: &mut [u8],
    payload_len: usize,
    base_byte: usize,
    handoff_bit: usize,
    end_bit: usize,
    is_last_chunk: bool,
    dict: Option<&[u8]>,
    max_out_bytes: usize,
    out: &mut Vec<u8>,
) -> InflateRangeResult {
    let payload_start = INPLACE_HEADROOM;
    let Some(payload_end) = payload_start.checked_add(payload_len) else {
        return InflateRangeResult::Failed;
    };
    if comp_buf.len() < payload_end.saturating_add(INPLACE_TAILROOM) {
        return InflateRangeResult::Failed;
    }

    let Some(rel_start) = handoff_bit.checked_sub(base_byte * 8) else {
        return InflateRangeResult::Failed;
    };
    let Some(rel_end) = end_bit.checked_sub(base_byte * 8) else {
        return InflateRangeResult::Failed;
    };
    if rel_end < rel_start {
        return InflateRangeResult::Failed;
    }

    let start_byte = rel_start >> 3;
    let start_b = (rel_start & 7) as u8;
    let end_byte = rel_end >> 3;
    let end_b = (rel_end & 7) as u8;

    let dslice = dict.unwrap_or(&[]);
    if dslice.len() > WINDOW_SIZE {
        return InflateRangeResult::Failed;
    }
    let dlen = dslice.len();

    let cap = dlen
        .saturating_add(max_out_bytes)
        .saturating_add(if is_last_chunk { 0 } else { SENTINEL.len() });

    let status = if start_byte == end_byte && !is_last_chunk {
        // Rare single-byte chunk: build in tiny_scratch without disturbing comp_buf layout.
        tiny_scratch.clear();
        if dlen > 0 {
            let len_u16 = dlen as u16;
            tiny_scratch.reserve(5 + dlen + 32);
            tiny_scratch.push(0x00);
            tiny_scratch.extend_from_slice(&len_u16.to_le_bytes());
            tiny_scratch.extend_from_slice(&(!len_u16).to_le_bytes());
            tiny_scratch.extend_from_slice(dslice);
        }
        let mut bw = SmallBitWriter::new();
        let (align, align_len) = build_align_prefix(start_b, 0);
        let align_bits = if start_b == 0 {
            0
        } else {
            (align_len - 1) * 8 + start_b as usize
        };
        for i in 0..align_bits {
            bw.write_bits(((align[i >> 3] >> (i & 7)) & 1) as u32, 1);
        }
        let Some(&first_byte) = comp_buf.get(payload_start + start_byte) else {
            return InflateRangeResult::Failed;
        };
        for bi in start_b..end_b {
            bw.write_bits(((first_byte >> bi) & 1) as u32, 1);
        }
        write_sentinel_bits(&mut bw);
        let nbytes = bw.bit_pos.div_ceil(8);
        tiny_scratch.extend_from_slice(&bw.buf[..nbytes]);
        match dec.decompress_into_vec(tiny_scratch, out, cap) {
            RawDecompressStatus::Ok {
                actual_in,
                actual_out,
            } if actual_in == tiny_scratch.len() && actual_out >= dlen => {
                RawDecompressStatus::Ok {
                    actual_in,
                    actual_out,
                }
            }
            RawDecompressStatus::Ok { .. } => RawDecompressStatus::BadData,
            other => other,
        }
    } else if start_b == 0 && is_last_chunk && dlen == 0 {
        // Already byte-aligned final chunk with no dict: zero writes at all.
        let Some(in_start) = payload_start.checked_add(start_byte) else {
            return InflateRangeResult::Failed;
        };
        if in_start > payload_end {
            return InflateRangeResult::Failed;
        }
        let slice = &comp_buf[in_start..payload_end];
        match dec.decompress_into_vec(slice, out, cap) {
            RawDecompressStatus::Ok {
                actual_in,
                actual_out,
            } if actual_in == slice.len() && actual_out >= dlen => RawDecompressStatus::Ok {
                actual_in,
                actual_out,
            },
            RawDecompressStatus::Ok { .. } => RawDecompressStatus::BadData,
            other => other,
        }
    } else {
        // Zero-copy in-place path: stamp align prefix + Stored dict header into front headroom
        // and sentinel tail into rear tailroom with ZERO payload memcpy.
        let Some(first_idx) = payload_start.checked_add(start_byte) else {
            return InflateRangeResult::Failed;
        };
        let Some(&first_byte) = comp_buf.get(first_idx) else {
            return InflateRangeResult::Failed;
        };
        let (align, align_len) = build_align_prefix(start_b, first_byte);
        let mid_start = if start_b == 0 {
            first_idx
        } else {
            first_idx + 1
        };
        let mid_end = if is_last_chunk {
            payload_end
        } else {
            let Some(e) = payload_start.checked_add(end_byte) else {
                return InflateRangeResult::Failed;
            };
            if e > payload_end {
                return InflateRangeResult::Failed;
            }
            e
        };
        if mid_start > mid_end {
            return InflateRangeResult::Failed;
        }

        let dict_hdr_len = if dlen > 0 { 5 + dlen } else { 0 };
        let Some(prefix_total) = dict_hdr_len.checked_add(align_len) else {
            return InflateRangeResult::Failed;
        };
        let Some(in_start) = mid_start.checked_sub(prefix_total) else {
            return InflateRangeResult::Failed;
        };
        let mut cursor = in_start;
        if dlen > 0 {
            let len_u16 = dlen as u16;
            comp_buf[cursor] = 0x00; // BFINAL=0, BTYPE=00
            comp_buf[cursor + 1..cursor + 3].copy_from_slice(&len_u16.to_le_bytes());
            comp_buf[cursor + 3..cursor + 5].copy_from_slice(&(!len_u16).to_le_bytes());
            comp_buf[cursor + 5..cursor + 5 + dlen].copy_from_slice(dslice);
            cursor += 5 + dlen;
        }
        if align_len > 0 {
            comp_buf[cursor..cursor + align_len].copy_from_slice(&align[..align_len]);
        }

        let in_end = if is_last_chunk {
            mid_end
        } else {
            let last_partial = if end_b > 0 {
                let Some(&b) = comp_buf.get(mid_end) else {
                    return InflateRangeResult::Failed;
                };
                b
            } else {
                0
            };
            let (tail, tail_len) = build_sentinel_tail(last_partial, end_b);
            let Some(end_pos) = mid_end.checked_add(tail_len) else {
                return InflateRangeResult::Failed;
            };
            if end_pos > comp_buf.len() {
                return InflateRangeResult::Failed;
            }
            comp_buf[mid_end..end_pos].copy_from_slice(&tail[..tail_len]);
            end_pos
        };

        let slice = &comp_buf[in_start..in_end];
        match dec.decompress_into_vec(slice, out, cap) {
            RawDecompressStatus::Ok {
                actual_in,
                actual_out,
            } if actual_in == slice.len() && actual_out >= dlen => RawDecompressStatus::Ok {
                actual_in,
                actual_out,
            },
            RawDecompressStatus::Ok { .. } => RawDecompressStatus::BadData,
            other => other,
        }
    };

    match status {
        RawDecompressStatus::InsufficientSpace => InflateRangeResult::ExceededMaxOut,
        RawDecompressStatus::BadData => InflateRangeResult::Failed,
        RawDecompressStatus::Ok { actual_out, .. } => {
            if is_last_chunk {
                if actual_out - dlen > max_out_bytes {
                    return InflateRangeResult::ExceededMaxOut;
                }
                InflateRangeResult::Ok {
                    saw_bfinal: true,
                    out_offset: dlen,
                }
            } else {
                if actual_out < dlen + SENTINEL.len()
                    || out[actual_out - SENTINEL.len()..actual_out] != SENTINEL
                {
                    return InflateRangeResult::Failed;
                }
                out.truncate(actual_out - SENTINEL.len());
                InflateRangeResult::Ok {
                    saw_bfinal: false,
                    out_offset: dlen,
                }
            }
        }
    }
}

fn update_tail_window(tail: &mut [u8; WINDOW_SIZE], tail_len: &mut usize, data: &[u8]) {
    if data.is_empty() {
        return;
    }
    if data.len() >= WINDOW_SIZE {
        tail.copy_from_slice(&data[data.len() - WINDOW_SIZE..]);
        *tail_len = WINDOW_SIZE;
    } else {
        let cur = *tail_len;
        let combined = cur + data.len();
        if combined <= WINDOW_SIZE {
            tail[cur..cur + data.len()].copy_from_slice(data);
            *tail_len = combined;
        } else {
            let drop_n = combined - WINDOW_SIZE;
            tail.copy_within(drop_n..cur, 0);
            tail[WINDOW_SIZE - data.len()..].copy_from_slice(data);
            *tail_len = WINDOW_SIZE;
        }
    }
}

/// Persistent reusable slot across the barrier-free sliding-window ring.
struct WaveSlot {
    prefix: Vec<u16>,
    body: Vec<u8>,
    body_offset: usize,
    body_len: usize,
    out: Vec<u8>,
    out_offset: usize,
    out_len: usize,
    tail_u16: Vec<u16>,
    direct_tail: Vec<u8>,
    win_before: Box<[u8; WINDOW_SIZE]>,
    win_before_len: usize,
    max_win_dist: u16,
    ok: bool,
    start_bit: usize,
    end_bit: usize,
    saw_bfinal: bool,
    prefix_crc: u32,
    body_crc: u32,
    used_direct: bool,
    used_stored_bypass: bool,
    used_cascade_direct: bool,
    used_hint_idx: Option<usize>,
    tried_with_known_tail: bool,
    overflow: bool,
    /// Wave 2: verified logical output byte offset reserved at `k_tail` (explicitly distinct
    /// from buffer-internal `out_offset` / `body_offset`).
    file_offset: u64,
    /// Wave 2: exact chunk byte length computed at `k_tail` (`out_len + body_len` or
    /// `prefix.len() + body_len`), asserted equal at `k_commit`.
    expected_chunk_bytes: u64,
}

impl WaveSlot {
    fn new() -> Self {
        Self {
            prefix: Vec::new(),
            body: Vec::new(),
            body_offset: 0,
            body_len: 0,
            out: Vec::new(),
            out_offset: 0,
            out_len: 0,
            tail_u16: Vec::with_capacity(WINDOW_SIZE),
            direct_tail: Vec::new(),
            win_before: Box::new([0u8; WINDOW_SIZE]),
            win_before_len: 0,
            max_win_dist: 0,
            ok: false,
            start_bit: 0,
            end_bit: 0,
            saw_bfinal: false,
            prefix_crc: 0,
            body_crc: 0,
            used_direct: false,
            used_stored_bypass: false,
            used_cascade_direct: false,
            used_hint_idx: None,
            tried_with_known_tail: false,
            overflow: false,
            file_offset: 0,
            expected_chunk_bytes: 0,
        }
    }

    fn reset(&mut self) {
        self.prefix.clear();
        self.body.clear();
        self.body_offset = 0;
        self.body_len = 0;
        self.out.clear();
        self.out_offset = 0;
        self.out_len = 0;
        self.tail_u16.clear();
        self.direct_tail.clear();
        self.win_before_len = 0;
        self.max_win_dist = 0;
        self.ok = false;
        self.saw_bfinal = false;
        self.prefix_crc = 0;
        self.body_crc = 0;
        self.used_direct = false;
        self.used_stored_bypass = false;
        self.used_cascade_direct = false;
        self.used_hint_idx = None;
        self.tried_with_known_tail = false;
        self.overflow = false;
        self.file_offset = 0;
        self.expected_chunk_bytes = 0;
    }

    fn extract_tail_u16_from(&mut self, body_slice: &[u8]) {
        fill_tail_u16(&mut self.tail_u16, &self.prefix, body_slice);
    }
}

fn fill_tail_u16(tail_u16: &mut Vec<u16>, prefix: &[u16], body_slice: &[u8]) {
    tail_u16.clear();
    let blen = body_slice.len();
    if blen >= WINDOW_SIZE {
        for &b in &body_slice[blen - WINDOW_SIZE..] {
            tail_u16.push(b as u16);
        }
    } else {
        let need_from_prefix = (WINDOW_SIZE - blen).min(prefix.len());
        let pstart = prefix.len() - need_from_prefix;
        tail_u16.extend_from_slice(&prefix[pstart..]);
        for &b in body_slice {
            tail_u16.push(b as u16);
        }
    }
}

/// Stream-decode sequentially from `start_bit` to real EOF (`comp_size`) using
/// `zlib_rs::Inflate` primed with left-aligned `tail_window[..*tail_len]` and `build_align_prefix`.
#[allow(clippy::too_many_arguments)]
fn stream_sequential_to_eof(
    reader: &ArchiveReader,
    data_offset: u64,
    comp_size: u64,
    start_bit: usize,
    tail_window: &mut [u8; WINDOW_SIZE],
    tail_len: &mut usize,
    running_crc: &mut u32,
    total_written: &mut u64,
    uncomp_size: u64,
    entry_name: &str,
    cancel: &AtomicBool,
    progress: Option<&AtomicU64>,
    on_chunk: &mut impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let start_byte = (start_bit >> 3) as u64;
    let start_b = (start_bit & 7) as u8;

    let mut inf = Inflate::new(false, 15);
    if *tail_len > 0 {
        inf.set_dictionary(&tail_window[..*tail_len]).map_err(|e| {
            UnzippyError::runtime_entry(entry_name, format!("set_dictionary failed: {e:?}"))
        })?;
    }

    let mut out_buf = vec![0u8; STREAM_BUF_BYTES];
    let mut in_buf = vec![0u8; STREAM_BUF_BYTES];
    let mut expected_in = 0u64;
    let mut saw_end = false;

    let mut flush_out = |slice: &[u8]| -> Result<()> {
        if slice.is_empty() {
            return Ok(());
        }
        *total_written = total_written.checked_add(slice.len() as u64).ok_or_else(|| {
            UnzippyError::runtime_entry(entry_name, "output size overflow")
        })?;
        if *total_written > uncomp_size {
            return Err(UnzippyError::runtime_entry(
                entry_name,
                format!("DEFLATE stream exceeds declared uncompressed size {uncomp_size}"),
            ));
        }
        let mut h = crc32fast::Hasher::new();
        h.update(slice);
        *running_crc = crc32_combine(*running_crc, h.finalize(), slice.len() as u64);
        update_tail_window(tail_window, tail_len, slice);
        if let Some(p) = progress {
            p.fetch_add(slice.len() as u64, Ordering::Relaxed);
        }
        on_chunk(slice)
    };

    let feed = |inf: &mut Inflate,
                slice: &[u8],
                flush: InflateFlush,
                out_buf: &mut [u8],
                flush_out: &mut dyn FnMut(&[u8]) -> Result<()>,
                expected_in: &mut u64|
     -> Result<bool> {
        *expected_in += slice.len() as u64;
        let mut off = 0usize;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
            }
            let before_in = inf.total_in();
            let before_out = inf.total_out();
            let st = inf.decompress(&slice[off..], out_buf, flush).map_err(|e| {
                UnzippyError::runtime_entry(entry_name, format!("DEFLATE decode error: {e:?}"))
            })?;
            let consumed = (inf.total_in() - before_in) as usize;
            let produced = (inf.total_out() - before_out) as usize;
            off += consumed;
            if produced > 0 {
                flush_out(&out_buf[..produced])?;
            }
            match st {
                Status::StreamEnd => return Ok(true),
                Status::Ok => {
                    if matches!(flush, InflateFlush::NoFlush) && off == slice.len() {
                        return Ok(false);
                    }
                    if consumed == 0 && produced == 0 && off == slice.len() {
                        return Err(UnzippyError::runtime_entry(
                            entry_name,
                            "truncated DEFLATE stream (missing final block)",
                        ));
                    }
                }
                Status::BufError => {
                    if matches!(flush, InflateFlush::NoFlush) && off == slice.len() {
                        return Ok(false);
                    }
                    if consumed == 0 && produced == 0 {
                        return Err(UnzippyError::runtime_entry(
                            entry_name,
                            "truncated DEFLATE stream (unexpected end of input)",
                        ));
                    }
                }
            }
        }
    };

    let mid_start = if start_b > 0 {
        let mut b = [0u8; 1];
        reader
            .read_exact_at(data_offset + start_byte, &mut b)
            .map_err(|e| UnzippyError::runtime_entry(entry_name, format!("read failed: {e}")))?;
        let (align, align_len) = build_align_prefix(start_b, b[0]);
        if feed(
            &mut inf,
            &align[..align_len],
            InflateFlush::NoFlush,
            &mut out_buf,
            &mut flush_out,
            &mut expected_in,
        )? {
            return Err(UnzippyError::runtime_entry(
                entry_name,
                "DEFLATE alignment prefix unexpectedly ended stream",
            ));
        }
        start_byte + 1
    } else {
        start_byte
    };

    let mut cur = mid_start;
    while cur < comp_size {
        let want = (in_buf.len() as u64).min(comp_size - cur) as usize;
        reader
            .read_exact_at(data_offset + cur, &mut in_buf[..want])
            .map_err(|e| UnzippyError::runtime_entry(entry_name, format!("read failed: {e}")))?;
        cur += want as u64;
        let flush = if cur == comp_size {
            InflateFlush::Finish
        } else {
            InflateFlush::NoFlush
        };
        if feed(
            &mut inf,
            &in_buf[..want],
            flush,
            &mut out_buf,
            &mut flush_out,
            &mut expected_in,
        )? {
            saw_end = true;
            break;
        }
    }

    if !saw_end {
        Err(UnzippyError::runtime_entry(
            entry_name,
            "truncated DEFLATE stream (did not reach StreamEnd)",
        ))
    } else if inf.total_in() != expected_in {
        Err(UnzippyError::runtime_entry(
            entry_name,
            format!(
                "trailing compressed data: consumed {} of {expected_in} bytes",
                inf.total_in()
            ),
        ))
    } else {
        Ok(())
    }
}

const SINGLE_CHUNK_STREAM_BUF: usize = 256 * 1024;
const OUT_SLACK_BYTES: usize = WINDOW_SIZE + SENTINEL.len();

enum SingleChunkOutcome {
    Ok {
        saw_bfinal: bool,
        bytes: u64,
        crc: u32,
    },
    BadBoundary,
    OutputLimitExceeded,
    Cancelled,
    IoErr(UnzippyError),
}

/// Bounded-memory (`~512 KiB`) streaming decode of one exact DEFLATE bit interval
/// `[start_bit .. end_bit)` using `zlib_rs::Inflate` primed with `tail_window[..*tail_len]`.
/// When `!is_last`, appends `build_sentinel_tail` and requires exact `SENTINEL` verification
/// and exact input byte consumption so false splits / tampered hints return `BadBoundary`.
#[allow(clippy::too_many_arguments)]
fn stream_single_chunk_range(
    reader: &ArchiveReader,
    data_offset: u64,
    comp_size: u64,
    start_bit: usize,
    end_bit: usize,
    is_last: bool,
    tail_window: &mut [u8; WINDOW_SIZE],
    tail_len: &mut usize,
    max_output_bytes: u64,
    entry_name: &str,
    cancel: &AtomicBool,
    mut on_chunk: impl FnMut(&[u8]) -> Result<()>,
) -> SingleChunkOutcome {
    if end_bit <= start_bit || (end_bit >> 3) > comp_size as usize {
        return SingleChunkOutcome::BadBoundary;
    }
    let start_byte = (start_bit >> 3) as u64;
    let start_b = (start_bit & 7) as u8;
    let end_byte = (end_bit >> 3) as u64;
    let end_b = (end_bit & 7) as u8;
    if !is_last && start_byte >= end_byte {
        return SingleChunkOutcome::BadBoundary;
    }

    let mut inf = Inflate::new(false, 15);
    if *tail_len > 0 && inf.set_dictionary(&tail_window[..*tail_len]).is_err() {
        return SingleChunkOutcome::BadBoundary;
    }

    let mut out_buf = vec![0u8; SINGLE_CHUNK_STREAM_BUF];
    let mut in_buf = vec![0u8; SINGLE_CHUNK_STREAM_BUF];
    let mut expected_in = 0u64;
    let mut saw_end = false;
    let mut emitted_bytes = 0u64;
    let mut chunk_crc = 0u32;

    // For non-final chunks, hold back the trailing 4 bytes so `SENTINEL` is never emitted.
    let mut hold = [0u8; SENTINEL.len()];
    let mut hold_len = 0usize;

    let mut emit_verified = |slice: &[u8]| -> std::result::Result<(), SingleChunkOutcome> {
        if slice.is_empty() {
            return Ok(());
        }
        let Some(next) = emitted_bytes.checked_add(slice.len() as u64) else {
            return Err(SingleChunkOutcome::OutputLimitExceeded);
        };
        if next > max_output_bytes {
            return Err(SingleChunkOutcome::OutputLimitExceeded);
        }
        emitted_bytes = next;
        chunk_crc = crc32_update(chunk_crc, slice);
        update_tail_window(tail_window, tail_len, slice);
        if let Err(e) = on_chunk(slice) {
            return Err(SingleChunkOutcome::IoErr(e));
        }
        Ok(())
    };

    let mut handle_produced = |slice: &[u8]| -> std::result::Result<(), SingleChunkOutcome> {
        if slice.is_empty() {
            return Ok(());
        }
        if is_last {
            return emit_verified(slice);
        }
        let s_len = SENTINEL.len();
        if slice.len() >= s_len {
            if hold_len > 0 {
                emit_verified(&hold[..hold_len])?;
            }
            let emit_len = slice.len() - s_len;
            if emit_len > 0 {
                emit_verified(&slice[..emit_len])?;
            }
            hold.copy_from_slice(&slice[emit_len..]);
            hold_len = s_len;
        } else {
            let total = hold_len + slice.len();
            if total <= s_len {
                hold[hold_len..total].copy_from_slice(slice);
                hold_len = total;
            } else {
                let flush_n = total - s_len;
                emit_verified(&hold[..flush_n])?;
                let keep = hold_len - flush_n;
                hold.copy_within(flush_n..hold_len, 0);
                hold[keep..keep + slice.len()].copy_from_slice(slice);
                hold_len = s_len;
            }
        }
        Ok(())
    };

    let feed = |inf: &mut Inflate,
                slice: &[u8],
                flush: InflateFlush,
                out_buf: &mut [u8],
                handle: &mut dyn FnMut(&[u8]) -> std::result::Result<(), SingleChunkOutcome>,
                expected_in: &mut u64|
     -> std::result::Result<bool, SingleChunkOutcome> {
        *expected_in += slice.len() as u64;
        let mut off = 0usize;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(SingleChunkOutcome::Cancelled);
            }
            let before_in = inf.total_in();
            let before_out = inf.total_out();
            let st = match inf.decompress(&slice[off..], out_buf, flush) {
                Ok(st) => st,
                Err(_) => return Err(SingleChunkOutcome::BadBoundary),
            };
            let consumed = (inf.total_in() - before_in) as usize;
            let produced = (inf.total_out() - before_out) as usize;
            off += consumed;
            if produced > 0 {
                handle(&out_buf[..produced])?;
            }
            match st {
                Status::StreamEnd => return Ok(true),
                Status::Ok => {
                    if matches!(flush, InflateFlush::NoFlush) && off == slice.len() {
                        return Ok(false);
                    }
                    if consumed == 0 && produced == 0 && off == slice.len() {
                        return Err(SingleChunkOutcome::BadBoundary);
                    }
                }
                Status::BufError => {
                    if matches!(flush, InflateFlush::NoFlush) && off == slice.len() {
                        return Ok(false);
                    }
                    if consumed == 0 && produced == 0 {
                        return Err(SingleChunkOutcome::BadBoundary);
                    }
                }
            }
        }
    };

    let mid_start = if start_b > 0 {
        let mut b = [0u8; 1];
        if let Err(e) = reader.read_exact_at(data_offset + start_byte, &mut b) {
            return SingleChunkOutcome::IoErr(UnzippyError::runtime_entry(
                entry_name,
                format!("read failed: {e}"),
            ));
        }
        let (align, align_len) = build_align_prefix(start_b, b[0]);
        match feed(
            &mut inf,
            &align[..align_len],
            InflateFlush::NoFlush,
            &mut out_buf,
            &mut handle_produced,
            &mut expected_in,
        ) {
            Ok(true) => return SingleChunkOutcome::BadBoundary,
            Ok(false) => start_byte + 1,
            Err(e) => return e,
        }
    } else {
        start_byte
    };

    let mid_end = if is_last { comp_size } else { end_byte };
    let mut cur = mid_start;
    while cur < mid_end {
        let want = (in_buf.len() as u64).min(mid_end - cur) as usize;
        if let Err(e) = reader.read_exact_at(data_offset + cur, &mut in_buf[..want]) {
            return SingleChunkOutcome::IoErr(UnzippyError::runtime_entry(
                entry_name,
                format!("read failed: {e}"),
            ));
        }
        cur += want as u64;
        let flush = if is_last && cur == mid_end {
            InflateFlush::Finish
        } else {
            InflateFlush::NoFlush
        };
        match feed(
            &mut inf,
            &in_buf[..want],
            flush,
            &mut out_buf,
            &mut handle_produced,
            &mut expected_in,
        ) {
            Ok(true) => {
                saw_end = true;
                break;
            }
            Ok(false) => {}
            Err(e) => return e,
        }
    }

    if !is_last {
        if saw_end {
            // Unexpected BFINAL before end_bit on a non-last chunk.
            return SingleChunkOutcome::BadBoundary;
        }
        let last_partial = if end_b > 0 {
            let mut b = [0u8; 1];
            if let Err(e) = reader.read_exact_at(data_offset + end_byte, &mut b) {
                return SingleChunkOutcome::IoErr(UnzippyError::runtime_entry(
                    entry_name,
                    format!("read failed: {e}"),
                ));
            }
            b[0]
        } else {
            0
        };
        let (tail_bytes, tail_b_len) = build_sentinel_tail(last_partial, end_b);
        match feed(
            &mut inf,
            &tail_bytes[..tail_b_len],
            InflateFlush::Finish,
            &mut out_buf,
            &mut handle_produced,
            &mut expected_in,
        ) {
            Ok(true) => saw_end = true,
            Ok(false) => return SingleChunkOutcome::BadBoundary,
            Err(e) => return e,
        }
        if !saw_end
            || inf.total_in() != expected_in
            || hold_len != SENTINEL.len()
            || hold != SENTINEL
        {
            return SingleChunkOutcome::BadBoundary;
        }
        SingleChunkOutcome::Ok {
            saw_bfinal: false,
            bytes: emitted_bytes,
            crc: chunk_crc,
        }
    } else {
        if !saw_end || inf.total_in() != expected_in {
            return SingleChunkOutcome::BadBoundary;
        }
        SingleChunkOutcome::Ok {
            saw_bfinal: true,
            bytes: emitted_bytes,
            crc: chunk_crc,
        }
    }
}

/// Push one verified split into `recorded_splits` while enforcing both `max_record_bytes`
/// (live + encoded budget) and `MAX_SIDECAR_BYTES`, thinning in place if needed.
fn push_recorded_split_bounded(
    recorded_splits: &mut Vec<SeekSplit>,
    recorded_live_bytes: &mut usize,
    start_bit: u64,
    tail: &[u8],
    max_record_bytes: usize,
) {
    if max_record_bytes == 0 {
        return;
    }
    if recorded_splits
        .last()
        .is_some_and(|prev| prev.start_bit >= start_bit)
    {
        return;
    }
    // Cap encoded splits comfortably below MAX_SIDECAR_BYTES (leave header/name headroom).
    let hard_cap = max_record_bytes.min(MAX_SIDECAR_BYTES.saturating_sub(64 * 1024));
    let entry_cost = tail.len().saturating_add(std::mem::size_of::<SeekSplit>() + 10);
    if entry_cost > hard_cap {
        return;
    }
    while recorded_splits.len() >= MAX_SPLITS_PER_ENTRY
        || recorded_live_bytes.saturating_add(entry_cost) > hard_cap
    {
        if recorded_splits.len() <= 1 {
            return;
        }
        SeekIndexStore::thin_splits_halve(recorded_splits);
        *recorded_live_bytes = recorded_splits
            .iter()
            .map(|s| s.tail.len().saturating_add(std::mem::size_of::<SeekSplit>() + 10))
            .sum();
    }
    recorded_splits.push(SeekSplit {
        start_bit,
        tail: tail.to_vec(),
    });
    *recorded_live_bytes = recorded_live_bytes.saturating_add(entry_cost);
}

#[allow(clippy::too_many_arguments)]
fn find_target_split(
    reader: &ArchiveReader,
    data_offset: u64,
    comp_size: u64,
    start_byte: u64,
    max_scan_bytes: usize,
    win: &mut [u8],
    fixed_fast: &(FastLLTable, FastDistTable),
    skip_stored_pass: bool,
    empty_stored_skipped: &mut usize,
) -> Option<usize> {
    if start_byte + 16 >= comp_size {
        return None;
    }
    let avail = (comp_size - start_byte).min(SCAN_WINDOW_BYTES) as usize;
    let first_avail = avail.min(SCAN_FAST_BYTES);
    reader
        .read_exact_at(data_offset + start_byte, &mut win[..first_avail])
        .ok()?;
    let max_rel_bits = max_scan_bytes.saturating_mul(8);
    let first_scan = (first_avail / 3)
        .max(first_avail.min(64 * 1024))
        .min(max_scan_bytes);
    if let Some(rel_bit) = find_candidate_block_start(
        &win[..first_avail],
        first_scan * 8,
        first_avail * 8,
        fixed_fast,
        skip_stored_pass,
        empty_stored_skipped,
    )
        && rel_bit < max_rel_bits
    {
        return Some((start_byte as usize) * 8 + rel_bit);
    }
    if avail > first_avail {
        reader
            .read_exact_at(
                data_offset + start_byte + first_avail as u64,
                &mut win[first_avail..avail],
            )
            .ok()?;
        let full_scan = (avail / 2).min(max_scan_bytes);
        if let Some(rel_bit) = find_candidate_block_start(
            &win[..avail],
            full_scan * 8,
            avail * 8,
            fixed_fast,
            skip_stored_pass,
            empty_stored_skipped,
        )
            && rel_bit < max_rel_bits
        {
            return Some((start_byte as usize) * 8 + rel_bit);
        }
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetState {
    Pending,
    InProgress,
    Found(usize),
    Missed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Empty,
    Decoding {
        k: usize,
        epoch: u64,
    },
    DecodedDirect {
        k: usize,
        epoch: u64,
    },
    DecodedMarkers {
        k: usize,
        epoch: u64,
    },
    ReadyToResolve {
        k: usize,
        epoch: u64,
    },
    Resolving {
        k: usize,
        epoch: u64,
    },
    /// Wave 2: verified bytes are ready to dispatch out-of-order to the K-handle positioned
    /// writer pool at exact logical `offset` (reserved by `tail_out_offset` at `k_tail`).
    ReadyToWrite {
        k: usize,
        epoch: u64,
        offset: u64,
    },
    ReadyToCommit {
        k: usize,
        epoch: u64,
    },
    Failed {
        k: usize,
        epoch: u64,
        overflow: bool,
        tried_with_known_tail: bool,
    },
}

struct Sched {
    target_results: Vec<TargetState>,
    next_find_idx: usize,
    next_split_publish_idx: usize,
    splits: Vec<usize>,
    all_splits_discovered: bool,
    slot_states: Vec<SlotState>,
    k_commit: usize,
    k_tail: usize,
    next_decode_k: usize,
    decode_gen: u64,
    known_tail_k: usize,
    known_tail_len: usize,
    known_tail: Box<[u8; WINDOW_SIZE]>,
    retry_direct_k: Option<usize>,
    recovery_at: Option<usize>,
    bfinal_at_k: Option<usize>,
    hints_active: bool,
    active_decode_workers: usize,
    active_worker_limit: usize,
    stop_after_tail: bool,
    done: bool,
    aborted: bool,
}

fn publish_ready_splits(sched: &mut Sched, total_comp_bits: usize, min_gap_bits: usize) {
    while sched.next_split_publish_idx < sched.target_results.len() {
        match sched.target_results[sched.next_split_publish_idx] {
            TargetState::Found(bit) => {
                if bit < total_comp_bits
                    && bit.saturating_sub(*sched.splits.last().unwrap()) >= min_gap_bits
                {
                    sched.splits.push(bit);
                }
                sched.next_split_publish_idx += 1;
            }
            TargetState::Missed => {
                sched.next_split_publish_idx += 1;
            }
            TargetState::Pending | TargetState::InProgress => break,
        }
    }
    if sched.next_split_publish_idx == sched.target_results.len() && !sched.all_splits_discovered {
        if *sched.splits.last().unwrap() < total_comp_bits {
            sched.splits.push(total_comp_bits);
        }
        sched.all_splits_discovered = true;
    }
}

struct WriteChunk {
    out: Vec<u8>,
    out_off: usize,
    body: Vec<u8>,
    body_off: usize,
    file_offset: u64,
}

struct PosWriteQueueInner {
    queue: VecDeque<WriteChunk>,
    closed: bool,
    err: Option<UnzippyError>,
}

/// M2.3: Require `ratio * MIN_CHUNK_COMP_BYTES <= granted_cap / 2` in exact integer arithmetic.
#[inline]
fn high_ratio_fits_granted_cap(comp_size: u64, uncomp_size: u64, granted_cap: usize) -> bool {
    if comp_size == 0 || granted_cap == 0 {
        return false;
    }
    (uncomp_size as u128)
        .saturating_mul(MIN_CHUNK_COMP_BYTES as u128)
        .saturating_mul(2)
        <= (comp_size as u128).saturating_mul(granted_cap as u128)
}

enum WorkerJob {
    Resolve {
        k: usize,
        epoch: u64,
    },
    Find {
        idx: usize,
        start_byte: u64,
    },
    Decode {
        k: usize,
        epoch: u64,
        start_bit: usize,
        end_bit: usize,
        is_last: bool,
        has_known_tail: bool,
        tail_len: usize,
        hint_idx: Option<usize>,
    },
}

/// Barrier-free sliding-window parallel DEFLATE decoder with pipelined Stage A discovery,
/// speculative direct cascade, Stored-start bypass (M2.2), opt-in verified seek-index hints
/// (M4.2), fast `u32` Huffman tables, 64 KiB branchless LUT resolve, parallel CRC-32, and
/// Cap unhinted normal-ratio Deflate chunk buffers at 4 MiB (Wave 3A-2) so each slot's
/// `u16` marker buffer (<= 8 MiB) + output buffer stays L3-hot instead of inflating to
/// 7-16 MiB on 512 MiB default budgets (`-10%` to `-24%` decode/resolve CPU and fewer
/// first-touch page faults). High-ratio verify (`>16x`) keeps full 16 MiB cap so
/// `MIN_CHUNK_COMP_BYTES * ratio` chunks stay parallel.
const UNHINTED_L3_CHUNK_CAP_BYTES: usize = 4 * 1024 * 1024;
const MAX_RING_SLOTS: usize = 32;
const WORKER_FIXED_HINT_BYTES: usize = 80 * 1024;
const WORKER_FIXED_UNHINT_BYTES: usize = SCAN_WINDOW_BYTES as usize + LUT_LEN + WINDOW_SIZE + 48 * 1024;
const SLOT_FIXED_HINT_BYTES: usize = 64 * 1024;
const SLOT_FIXED_UNHINT_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeflateJointPlan {
    wave_workers: usize,
    ring_size: usize,
    writer_queue_cap: usize,
    max_chunk_out_bytes: usize,
    max_comp_read: usize,
    chunk_comp_bytes: u64,
    overflow_reserve_bytes: usize,
    budgeted_total_bytes: usize,
}

/// Exact worst-case live retained capacity inside `decode_deflate_parallel` across ALL buffers
/// (compressed input buffers, `work_out`, `slot.prefix`, `slot.out` + `slot.body` capped jointly,
/// recycled writer-queue `(out, body)` pairs, dictionary/sentinel slack, scan windows, LUTs,
/// slot metadata, and the coordinator overflow reserve).
#[allow(clippy::too_many_arguments)]
fn deflate_joint_budget_bytes(
    wave_workers: usize,
    ring_size: usize,
    writer_queue_cap: usize,
    max_chunk_out_bytes: usize,
    max_comp_read: usize,
    overflow_reserve_bytes: usize,
    skip_write: bool,
    has_hints: bool,
) -> usize {
    let comp_buf_cap = max_comp_read
        .saturating_add(INPLACE_HEADROOM)
        .saturating_add(INPLACE_TAILROOM);
    let out_single = max_chunk_out_bytes.saturating_add(OUT_SLACK_BYTES);
    let out_pair = max_chunk_out_bytes.saturating_add(OUT_SLACK_BYTES.saturating_mul(2));
    let prefix_bytes = max_chunk_out_bytes
        .saturating_add(16)
        .saturating_mul(std::mem::size_of::<u16>());
    let reserve_total = if overflow_reserve_bytes > 0 {
        overflow_reserve_bytes
            .saturating_add(OUT_SLACK_BYTES)
            .saturating_add(comp_buf_cap)
    } else {
        0
    };

    if skip_write {
        if has_hints {
            wave_workers
                .saturating_mul(comp_buf_cap + out_single + WORKER_FIXED_HINT_BYTES)
                .saturating_add(ring_size.saturating_mul(SLOT_FIXED_HINT_BYTES))
                .saturating_add(reserve_total)
        } else {
            // In `-t`, `work_out` is reused for both direct and marker-body decode.
            wave_workers
                .saturating_mul(comp_buf_cap + out_single + WORKER_FIXED_UNHINT_BYTES)
                .saturating_add(ring_size.saturating_mul(prefix_bytes + SLOT_FIXED_UNHINT_BYTES))
                .saturating_add(reserve_total)
        }
    } else if has_hints {
        wave_workers
            .saturating_mul(comp_buf_cap + WORKER_FIXED_HINT_BYTES)
            .saturating_add(ring_size.saturating_mul(out_single + SLOT_FIXED_HINT_BYTES))
            .saturating_add(writer_queue_cap.saturating_mul(out_single))
            .saturating_add(reserve_total)
    } else {
        // Every extract slot and recycled writer-queue pair enforces `out.cap + body.cap <= out_pair`.
        wave_workers
            .saturating_mul(comp_buf_cap + WORKER_FIXED_UNHINT_BYTES)
            .saturating_add(
                ring_size.saturating_mul(prefix_bytes + out_pair + SLOT_FIXED_UNHINT_BYTES),
            )
            .saturating_add(writer_queue_cap.saturating_mul(out_pair))
            .saturating_add(reserve_total)
    }
}

/// Maximum `max_chunk_out_bytes` that keeps `deflate_joint_budget_bytes(...) <= shared_pool_cap`.
#[allow(clippy::too_many_arguments)]
fn max_chunk_cap_for_joint_budget(
    shared_pool_cap: usize,
    wave_workers: usize,
    ring_size: usize,
    writer_queue_cap: usize,
    max_comp_read: usize,
    overflow_reserve_bytes: usize,
    skip_write: bool,
    has_hints: bool,
) -> usize {
    let base = deflate_joint_budget_bytes(
        wave_workers,
        ring_size,
        writer_queue_cap,
        0,
        max_comp_read,
        overflow_reserve_bytes,
        skip_write,
        has_hints,
    );
    if base >= shared_pool_cap {
        return 0;
    }
    let avail = shared_pool_cap - base;
    let coeff = if skip_write {
        if has_hints {
            wave_workers
        } else {
            wave_workers + ring_size * 2
        }
    } else if has_hints {
        ring_size + writer_queue_cap
    } else {
        ring_size * 3 + writer_queue_cap
    };
    if coeff == 0 {
        return 0;
    }
    (avail / coeff).min(MAX_CHUNK_OUT_CAP_BYTES)
}

/// Joint Wave `0.1` + `0.2` + `0.2b` + `0.3` planner:
/// - Never panics for any `workers` / `num_chunks` (`0.1`).
/// - Derives nominal chunk target from the actual grant and handles `MIN_CHUNK_COMP_BYTES` floor (`0.2`).
/// - Pre-sizes active workers & compressed-read allowance for hinted runs with `~2x` headroom (`0.2b`).
/// - Strictly enforces `budgeted_total_bytes <= shared_pool_cap` across all live buffers (`0.3`).
#[allow(clippy::too_many_arguments)]
fn compute_deflate_joint_plan(
    workers: usize,
    comp_size: u64,
    uncomp_size: u64,
    shared_pool_cap: usize,
    skip_write: bool,
    hint_splits: &[SeekSplit],
    high_ratio_verify: bool,
    pos_writers: usize,
) -> Option<DeflateJointPlan> {
    let has_hints = !hint_splits.is_empty();
    let total_comp_bits = usize::try_from(comp_size.saturating_mul(8)).ok()?;
    // Wave 2: Carve positioned writer threads out of the granted worker budget so
    // `compute_workers + pos_writers <= workers` (at least 2 compute workers when eligible).
    let effective_workers = if !skip_write && pos_writers > 0 {
        workers.saturating_sub(pos_writers).max(2)
    } else {
        workers
    };
    let desired_wq = |w: usize| -> usize {
        if skip_write {
            0
        } else if pos_writers > 0 {
            (pos_writers + 2).clamp(4, 8)
        } else {
            w.clamp(2, 6)
        }
    };

    // Carve an overflow retry reserve when the pool has comfortable headroom (`0.2` / `0.2b`).
    let mut overflow_reserve_bytes = if shared_pool_cap >= 96 * 1024 * 1024 {
        MAX_CHUNK_OUT_CAP_BYTES
    } else if shared_pool_cap >= 48 * 1024 * 1024 {
        8 * 1024 * 1024
    } else {
        0
    };

    if has_hints {
        let num_chunks = hint_splits.len() + 1;
        let max_ring = MAX_RING_SLOTS.min(num_chunks).max(1);

        // Compute hinted chunk compressed spans to size workers (`~2x` output headroom) and `max_comp_read`.
        let mut spans: Vec<usize> = Vec::with_capacity(num_chunks);
        let mut prev_bit = 0usize;
        for h in hint_splits {
            let sb = h.start_bit as usize;
            let span = (sb >> 3).saturating_sub(prev_bit >> 3).saturating_add(1);
            spans.push(span);
            prev_bit = sb;
        }
        let last_span = (comp_size as usize)
            .saturating_sub(prev_bit >> 3)
            .max(1);
        spans.push(last_span);
        spans.sort_unstable();
        let p75_span = spans[(spans.len().saturating_mul(3) / 4).min(spans.len() - 1)];
        let p90_span = spans[(spans.len().saturating_mul(9) / 10).min(spans.len() - 1)];

        let est_typical_uncomp = if comp_size > 0 {
            ((p75_span as u128)
                .saturating_mul(uncomp_size as u128)
                / (comp_size as u128))
                .clamp(512 * 1024, MAX_CHUNK_OUT_CAP_BYTES as u128) as usize
        } else {
            2 * 1024 * 1024
        };
        let desired_out_cap = est_typical_uncomp
            .saturating_mul(2)
            .clamp(2 * 1024 * 1024, MAX_CHUNK_OUT_CAP_BYTES);
        let desired_comp_read = p90_span
            .saturating_add(64 * 1024)
            .clamp(MIN_COMP_READ_CAP_BYTES, MAX_CHUNK_COMP_BYTES as usize);

        for &reserve in &[overflow_reserve_bytes, 0usize] {
            let mut wave_workers = effective_workers.clamp(1, max_ring);
            loop {
                let comp_cap_limit = (shared_pool_cap / 4)
                    .checked_div(wave_workers.max(1))
                    .unwrap_or(MIN_COMP_READ_CAP_BYTES)
                    .saturating_sub(INPLACE_HEADROOM + INPLACE_TAILROOM)
                    .clamp(MIN_COMP_READ_CAP_BYTES, MAX_CHUNK_COMP_BYTES as usize);
                let max_comp_read = desired_comp_read.min(comp_cap_limit);

                let (mut ring_size, wq) = if skip_write {
                    let min_r = (wave_workers + 4).min(max_ring);
                    ((wave_workers * 2).clamp(min_r, max_ring), 0usize)
                } else {
                    let wq = desired_wq(wave_workers);
                    let min_r = (wave_workers + 2).min(max_ring);
                    ((wave_workers * 2).clamp(min_r, max_ring), wq)
                };

                while !skip_write
                    && ring_size > wave_workers
                    && max_chunk_cap_for_joint_budget(
                        shared_pool_cap,
                        wave_workers,
                        ring_size,
                        wq,
                        max_comp_read,
                        reserve,
                        skip_write,
                        true,
                    ) < desired_out_cap
                {
                    ring_size = ring_size.saturating_sub(4).max(wave_workers);
                }

                let cap = max_chunk_cap_for_joint_budget(
                    shared_pool_cap,
                    wave_workers,
                    ring_size,
                    wq,
                    max_comp_read,
                    reserve,
                    skip_write,
                    true,
                );
                let comp_fits = max_comp_read >= p75_span.min(MAX_CHUNK_COMP_BYTES as usize);
                if (cap >= desired_out_cap && comp_fits) || wave_workers <= 2 {
                    if cap >= 512 * 1024 {
                        let total = deflate_joint_budget_bytes(
                            wave_workers,
                            ring_size,
                            wq,
                            cap,
                            max_comp_read,
                            reserve,
                            skip_write,
                            true,
                        );
                        debug_assert!(total <= shared_pool_cap);
                        return Some(DeflateJointPlan {
                            wave_workers,
                            ring_size,
                            writer_queue_cap: wq,
                            max_chunk_out_bytes: cap,
                            max_comp_read,
                            chunk_comp_bytes: p75_span.max(MIN_CHUNK_COMP_BYTES as usize) as u64,
                            overflow_reserve_bytes: reserve,
                            budgeted_total_bytes: total,
                        });
                    }
                    break;
                }
                wave_workers = if wave_workers > 8 {
                    (wave_workers - 2).max(2)
                } else {
                    (wave_workers - 1).max(2)
                };
            }
        }
        return None;
    }

    // Unhinted mode (`0.2` + `0.3`): derive chunk target from the actual jointly budgeted grant.
    let initial_chunk_comp = if uncomp_size > 0 {
        TARGET_CHUNK_UNCOMP_BYTES
            .saturating_mul(comp_size)
            .checked_div(uncomp_size)
            .unwrap_or(MIN_CHUNK_COMP_BYTES)
    } else {
        MIN_CHUNK_COMP_BYTES
    }
    .clamp(MIN_CHUNK_COMP_BYTES, MAX_CHUNK_COMP_BYTES);

    let mut chunk_comp_bytes = initial_chunk_comp;
    let mut wave_workers = effective_workers.clamp(1, MAX_RING_SLOTS);
    let mut final_plan: Option<DeflateJointPlan> = None;

    for _iter in 0..4 {
        let num_chunks_est = (comp_size / chunk_comp_bytes) as usize;
        if num_chunks_est < 2 {
            return None;
        }
        let max_ring = MAX_RING_SLOTS.min(num_chunks_est).max(1);
        wave_workers = wave_workers.clamp(1, max_ring);

        let max_comp_read = ((chunk_comp_bytes as usize).saturating_mul(2))
            .clamp(MIN_COMP_READ_CAP_BYTES, MAX_CHUNK_COMP_BYTES as usize);

        let compute_for_w = |w: usize, reserve: usize, comp_read: usize| -> (usize, usize, usize) {
            let max_r = MAX_RING_SLOTS.min(num_chunks_est).max(1);
            let w_clamped = w.clamp(1, max_r);
            if skip_write {
                let mut r = if high_ratio_verify {
                    w_clamped
                } else {
                    let min_r = (w_clamped + 4).min(max_r);
                    (w_clamped * 2).clamp(min_r, max_r)
                };
                while r > w_clamped
                    && max_chunk_cap_for_joint_budget(
                        shared_pool_cap,
                        w_clamped,
                        r,
                        0,
                        comp_read,
                        reserve,
                        true,
                        false,
                    ) < 7 * 1024 * 1024
                {
                    r = r.saturating_sub(4).max(w_clamped);
                }
                let cap = max_chunk_cap_for_joint_budget(
                    shared_pool_cap,
                    w_clamped,
                    r,
                    0,
                    comp_read,
                    reserve,
                    true,
                    false,
                );
                (r, 0, cap)
            } else {
                let wq = desired_wq(w_clamped);
                let min_r = (w_clamped + 2).min(max_r);
                let mut r = (w_clamped * 2).clamp(min_r, max_r);
                while r > w_clamped
                    && max_chunk_cap_for_joint_budget(
                        shared_pool_cap,
                        w_clamped,
                        r,
                        wq,
                        comp_read,
                        reserve,
                        false,
                        false,
                    ) < 6 * 1024 * 1024
                {
                    r = r.saturating_sub(4).max(w_clamped);
                }
                let cap = max_chunk_cap_for_joint_budget(
                    shared_pool_cap,
                    w_clamped,
                    r,
                    wq,
                    comp_read,
                    reserve,
                    false,
                    false,
                );
                (r, wq, cap)
            }
        };

        let (mut ring_size, mut wq, mut cap) =
            compute_for_w(wave_workers, overflow_reserve_bytes, max_comp_read);
        while cap < 2 * 1024 * 1024 && wave_workers > 2 {
            wave_workers = (wave_workers / 2).max(2);
            let res = compute_for_w(wave_workers, overflow_reserve_bytes, max_comp_read);
            ring_size = res.0;
            wq = res.1;
            cap = res.2;
        }
        if cap < 512 * 1024 && overflow_reserve_bytes > 0 {
            overflow_reserve_bytes = 0;
            let res = compute_for_w(wave_workers, 0, max_comp_read);
            ring_size = res.0;
            wq = res.1;
            cap = res.2;
        }
        let min_chunk_out_headroom = if comp_size > 0 {
            ((MIN_CHUNK_COMP_BYTES as u128).saturating_mul(uncomp_size as u128)
                / (comp_size as u128))
                .saturating_mul(2)
                .min(MAX_CHUNK_OUT_CAP_BYTES as u128) as usize
        } else {
            UNHINTED_L3_CHUNK_CAP_BYTES
        };
        let low_ratio = uncomp_size.saturating_mul(2) < comp_size.saturating_mul(3);
        let low_ratio_large = low_ratio && comp_size >= 512 * 1024 * 1024;
        if low_ratio_large && cap < 8 * 1024 * 1024 && !skip_write && ring_size > wave_workers {
            let mut r = ring_size;
            while r > wave_workers {
                let nr = r.saturating_sub(2).max(wave_workers);
                let nc = max_chunk_cap_for_joint_budget(
                    shared_pool_cap,
                    wave_workers,
                    nr,
                    wq,
                    max_comp_read,
                    overflow_reserve_bytes,
                    false,
                    false,
                );
                r = nr;
                if nc >= 8 * 1024 * 1024 {
                    ring_size = r;
                    cap = nc;
                    break;
                }
            }
        }
        let l3_cap_limit = if high_ratio_verify {
            MAX_CHUNK_OUT_CAP_BYTES
        } else if low_ratio_large && cap >= 8 * 1024 * 1024 {
            8 * 1024 * 1024
        } else {
            UNHINTED_L3_CHUNK_CAP_BYTES
                .max(min_chunk_out_headroom)
                .min(MAX_CHUNK_OUT_CAP_BYTES)
        };
        if cap > l3_cap_limit {
            cap = l3_cap_limit;
        }
        if cap < 512 * 1024 {
            return None;
        }

        // Wave 0.2: derive effective nominal chunk target from actual grant so cap >= 2x nominal.
        let eff_nominal_uncomp = TARGET_CHUNK_UNCOMP_BYTES
            .min((cap as u64) / 2)
            .max(512 * 1024);
        let new_chunk_comp = if uncomp_size > 0 {
            eff_nominal_uncomp
                .saturating_mul(comp_size)
                .checked_div(uncomp_size)
                .unwrap_or(MIN_CHUNK_COMP_BYTES)
        } else {
            MIN_CHUNK_COMP_BYTES
        }
        .clamp(MIN_CHUNK_COMP_BYTES, MAX_CHUNK_COMP_BYTES);

        // If `MIN_CHUNK_COMP_BYTES` prevents meeting `cap >= 2x expected_out`, lower ring/workers.
        let expected_out = if comp_size > 0 {
            ((new_chunk_comp as u128).saturating_mul(uncomp_size as u128) / (comp_size as u128))
                as usize
        } else {
            0
        };
        if new_chunk_comp == MIN_CHUNK_COMP_BYTES && cap < expected_out.saturating_mul(2) {
            let tight_comp_read = ((new_chunk_comp as usize).saturating_mul(2))
                .clamp(MIN_COMP_READ_CAP_BYTES, MAX_CHUNK_COMP_BYTES as usize);
            while ring_size > wave_workers && cap < expected_out.saturating_mul(2) {
                ring_size = ring_size.saturating_sub(4).max(wave_workers);
                cap = max_chunk_cap_for_joint_budget(
                    shared_pool_cap,
                    wave_workers,
                    ring_size,
                    wq,
                    tight_comp_read,
                    overflow_reserve_bytes,
                    skip_write,
                    false,
                );
            }
            while wave_workers > 2 && cap < expected_out.saturating_mul(2) {
                wave_workers = (wave_workers - 1).max(2);
                ring_size = ring_size.min(wave_workers);
                wq = if skip_write {
                    0
                } else if pos_writers > 0 {
                    (pos_writers + 2).clamp(2, 8).min(wq)
                } else {
                    wave_workers.clamp(2, 4)
                };
                cap = max_chunk_cap_for_joint_budget(
                    shared_pool_cap,
                    wave_workers,
                    ring_size,
                    wq,
                    tight_comp_read,
                    overflow_reserve_bytes,
                    skip_write,
                    false,
                );
            }
            if cap < expected_out {
                return None;
            }
        }

        let new_comp_read = ((new_chunk_comp as usize).saturating_mul(2))
            .clamp(MIN_COMP_READ_CAP_BYTES, MAX_CHUNK_COMP_BYTES as usize);
        let updated_cap = max_chunk_cap_for_joint_budget(
            shared_pool_cap,
            wave_workers,
            ring_size,
            wq,
            new_comp_read,
            overflow_reserve_bytes,
            skip_write,
            false,
        )
        .min(l3_cap_limit);
        if updated_cap < 512 * 1024 {
            return None;
        }
        let total = deflate_joint_budget_bytes(
            wave_workers,
            ring_size,
            wq,
            updated_cap,
            new_comp_read,
            overflow_reserve_bytes,
            skip_write,
            false,
        );
        debug_assert!(total <= shared_pool_cap);
        final_plan = Some(DeflateJointPlan {
            wave_workers,
            ring_size,
            writer_queue_cap: wq,
            max_chunk_out_bytes: updated_cap,
            max_comp_read: new_comp_read,
            chunk_comp_bytes: new_chunk_comp,
            overflow_reserve_bytes,
            budgeted_total_bytes: total,
        });

        // Converged when chunk_comp_bytes stabilized within 5%.
        let diff = chunk_comp_bytes.abs_diff(new_chunk_comp);
        chunk_comp_bytes = new_chunk_comp;
        if diff <= (chunk_comp_bytes / 20).max(4096) {
            break;
        }
    }

    let _ = total_comp_bits;
    final_plan
}

/// Parallel DEFLATE decode with single ordered output callback (used for `-t`,
/// small files, macOS, and fallback when positioned writes are unavailable).
#[allow(clippy::too_many_arguments)]
pub fn decode_deflate_parallel<F>(
    archive: &ArchiveFile,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    expected_crc: u32,
    workers: usize,
    shared_pool_cap: usize,
    skip_write: bool,
    seek_hints: Option<&[SeekSplit]>,
    record_seek_max_bytes: usize,
    entry_name: &str,
    cancel: &AtomicBool,
    progress: Option<&AtomicU64>,
    on_chunk: F,
) -> Result<ParallelDeflateOutcome>
where
    F: FnMut(&[u8]) -> Result<()> + Send,
{
    decode_deflate_parallel_inner::<F, AsyncPositionedHandle>(
        archive,
        data_offset,
        comp_size,
        uncomp_size,
        expected_crc,
        workers,
        shared_pool_cap,
        skip_write,
        seek_hints,
        record_seek_max_bytes,
        entry_name,
        cancel,
        progress,
        Some(on_chunk),
        None,
    )
}

/// Wave 2: Parallel DEFLATE decode with K-handle out-of-order positioned writes
/// (`pwrite` on Linux `O_TMPFILE`, `FILE_FLAG_OVERLAPPED` on Windows).
/// Logical offsets are reserved strictly in order via `tail_out_offset` at `k_tail`,
/// asserted equal to `total_written` at `k_commit`, and any sequential recovery after a
/// positioned write emits strictly via `write_all_at` starting at verified `total_written`.
#[allow(clippy::too_many_arguments)]
pub fn decode_deflate_parallel_positioned(
    archive: &ArchiveFile,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    expected_crc: u32,
    workers: usize,
    shared_pool_cap: usize,
    seek_hints: Option<&[SeekSplit]>,
    record_seek_max_bytes: usize,
    handles: &mut [AsyncPositionedHandle],
    entry_name: &str,
    cancel: &AtomicBool,
    progress: Option<&AtomicU64>,
) -> Result<ParallelDeflateOutcome> {
    decode_deflate_parallel_with_positioned(
        archive,
        data_offset,
        comp_size,
        uncomp_size,
        expected_crc,
        workers,
        shared_pool_cap,
        seek_hints,
        record_seek_max_bytes,
        handles,
        entry_name,
        cancel,
        progress,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_deflate_parallel_with_positioned<S: PositionedSink>(
    archive: &ArchiveFile,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    expected_crc: u32,
    workers: usize,
    shared_pool_cap: usize,
    seek_hints: Option<&[SeekSplit]>,
    record_seek_max_bytes: usize,
    handles: &mut [S],
    entry_name: &str,
    cancel: &AtomicBool,
    progress: Option<&AtomicU64>,
) -> Result<ParallelDeflateOutcome> {
    if handles.is_empty() {
        return Ok(ParallelDeflateOutcome::FallbackToSerial);
    }
    decode_deflate_parallel_inner::<fn(&[u8]) -> Result<()>, S>(
        archive,
        data_offset,
        comp_size,
        uncomp_size,
        expected_crc,
        workers,
        shared_pool_cap,
        false,
        seek_hints,
        record_seek_max_bytes,
        entry_name,
        cancel,
        progress,
        None,
        Some(handles),
    )
}

#[allow(clippy::too_many_arguments)]
fn decode_deflate_parallel_inner<F, S>(
    archive: &ArchiveFile,
    data_offset: u64,
    comp_size: u64,
    uncomp_size: u64,
    expected_crc: u32,
    workers: usize,
    shared_pool_cap: usize,
    skip_write: bool,
    seek_hints: Option<&[SeekSplit]>,
    record_seek_max_bytes: usize,
    entry_name: &str,
    cancel: &AtomicBool,
    progress: Option<&AtomicU64>,
    mut on_chunk: Option<F>,
    mut positioned_handles: Option<&mut [S]>,
) -> Result<ParallelDeflateOutcome>
where
    F: FnMut(&[u8]) -> Result<()> + Send,
    S: PositionedSink,
{
    if workers < 2 || shared_pool_cap < MIN_SHARED_POOL_BYTES || comp_size < MIN_CHUNK_COMP_BYTES * 2
    {
        return Ok(ParallelDeflateOutcome::FallbackToSerial);
    }
    let pos_writers = if !skip_write {
        positioned_handles.as_ref().map_or(0, |h| h.len())
    } else {
        0
    };
    let is_positioned = pos_writers > 0;
    let total_comp_bits = usize::try_from(comp_size.saturating_mul(8)).unwrap_or(usize::MAX);
    if total_comp_bits == usize::MAX {
        return Ok(ParallelDeflateOutcome::FallbackToSerial);
    }

    let debug_enabled = std::env::var("UNZIPPY_PAR_DEFLATE_DEBUG")
        .is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true"));
    let high_ratio_verify = skip_write && uncomp_size > comp_size.saturating_mul(16);

    let hint_splits: &[SeekSplit] = match seek_hints {
        Some(hs)
            if !hs.is_empty()
                && hs.len() <= MAX_SPLITS_PER_ENTRY
                && hs[0].start_bit > 0
                && hs.windows(2).all(|w| w[0].start_bit < w[1].start_bit)
                && usize::try_from(hs[hs.len() - 1].start_bit)
                    .is_ok_and(|b| b < total_comp_bits)
                && hs.iter().all(|s| s.tail.len() <= WINDOW_SIZE) =>
        {
            hs
        }
        _ => &[],
    };
    let has_hints = !hint_splits.is_empty();

    // Wave 0.1 + 0.2 + 0.2b + 0.3 + Wave 2: Joint live-memory planning across ALL buffers.
    let Some(DeflateJointPlan {
        wave_workers,
        ring_size,
        writer_queue_cap,
        max_chunk_out_bytes,
        max_comp_read,
        chunk_comp_bytes,
        overflow_reserve_bytes,
        budgeted_total_bytes: _,
    }) = compute_deflate_joint_plan(
        workers,
        comp_size,
        uncomp_size,
        shared_pool_cap,
        skip_write,
        hint_splits,
        high_ratio_verify,
        pos_writers,
    )
    else {
        return Ok(ParallelDeflateOutcome::FallbackToSerial);
    };

    let targets: Vec<u64> = if has_hints {
        Vec::new()
    } else {
        let num_targets = (comp_size / chunk_comp_bytes) as usize;
        if num_targets < 2 {
            return Ok(ParallelDeflateOutcome::FallbackToSerial);
        }
        (1..num_targets)
            .map(|i| (i as u64) * chunk_comp_bytes)
            .collect()
    };
    let num_targets_total = targets.len();
    let max_scan_bytes = chunk_comp_bytes as usize;
    let min_gap_bits = 32 * 1024 * 8;
    let max_prefix_symbols = max_chunk_out_bytes;
    let max_out_pair_cap = max_chunk_out_bytes.saturating_add(OUT_SLACK_BYTES.saturating_mul(2));

    if !has_hints
        && high_ratio_verify
        && !high_ratio_fits_granted_cap(comp_size, uncomp_size, max_chunk_out_bytes)
    {
        if debug_enabled {
            let ratio = uncomp_size as f64 / comp_size.max(1) as f64;
            let max_ratio = max_chunk_out_bytes as f64 / (MIN_CHUNK_COMP_BYTES as f64 * 2.0);
            eprintln!(
                "par_deflate: skip entry={entry_name} reason=ratio_guard ratio={ratio:.1}x max_ratio={max_ratio:.1}x granted_cap_mib={:.1}",
                max_chunk_out_bytes as f64 / (1024.0 * 1024.0)
            );
        }
        return Ok(ParallelDeflateOutcome::FallbackToSerial);
    }

    let fixed_fast = fixed_fast_tables();

    let slots: Vec<Mutex<WaveSlot>> = (0..ring_size)
        .map(|_| Mutex::new(WaveSlot::new()))
        .collect();
    let mut readers: Vec<ArchiveReader> = Vec::with_capacity(wave_workers);
    for _ in 0..wave_workers {
        readers.push(archive.open_worker_handle()?);
    }
    let ordered_reader = archive.open_worker_handle()?;
    let stream_profile = if has_hints {
        StreamProfile::DynamicOnly
    } else {
        probe_stream_profile(
            &ordered_reader,
            data_offset,
            comp_size,
            uncomp_size,
            &fixed_fast,
        )
    };
    let skip_stored_pass = stream_profile.skip_stored_pass();

    let initial_splits = if has_hints {
        let mut sp = Vec::with_capacity(hint_splits.len() + 2);
        sp.push(0usize);
        for h in hint_splits {
            sp.push(h.start_bit as usize);
        }
        sp.push(total_comp_bits);
        sp
    } else {
        vec![0usize]
    };

    let sched_state = (
        Mutex::new(Sched {
            target_results: vec![TargetState::Pending; targets.len()],
            next_find_idx: 0,
            next_split_publish_idx: 0,
            splits: initial_splits,
            all_splits_discovered: has_hints,
            slot_states: vec![SlotState::Empty; ring_size],
            k_commit: 0,
            k_tail: 0,
            next_decode_k: 0,
            decode_gen: 0,
            known_tail_k: 0,
            known_tail_len: 0,
            known_tail: Box::new([0u8; WINDOW_SIZE]),
            retry_direct_k: None,
            recovery_at: None,
            bfinal_at_k: None,
            hints_active: has_hints,
            active_decode_workers: 0,
            active_worker_limit: wave_workers,
            stop_after_tail: false,
            done: false,
            aborted: false,
        }),
        Condvar::new(),
    );

    let entry_t0 = Instant::now();
    let find_cpu_ns = AtomicU64::new(0);
    let decode_cpu_ns = AtomicU64::new(0);
    let resolve_cpu_ns = AtomicU64::new(0);
    let mut writer_wait_ms = 0.0f64;
    let mut marker_bytes = 0u64;
    let mut direct_bytes = 0u64;
    let mut cascade_chunks = 0usize;
    let mut stored_bypass_chunks = 0usize;
    let mut hint_chunks_verified = 0usize;
    let mut hint_rejected = false;
    let mut recorded_splits: Vec<SeekSplit> = Vec::new();
    let mut recorded_live_bytes = 0usize;
    let mut overflow_retries = 0usize;
    let mut consecutive_hint_retries = 0usize;

    let mut tail_window = [0u8; WINDOW_SIZE];
    let mut tail_len = 0usize;
    let mut running_crc = 0u32;
    let mut total_written = 0u64;
    // Wave 2: Dedicated logical output offset reservation cursor maintained strictly inside
    // `k_tail` (and synced on `pending_oversize_kt` once `k_commit == kt`); never derived
    // from `total_written`, which advances later in `k_commit`.
    let mut tail_out_offset = 0u64;
    let mut pos_bytes_queued = 0u64;
    let pos_bytes_written = AtomicU64::new(0);
    let mut parallel_bytes = 0u64;
    let mut committed_chunks = 0usize;
    let mut recoveries = 0usize;
    let mut recoveries_overflow = 0usize;
    let mut recoveries_false_split = 0usize;
    let empty_stored_skipped = AtomicUsize::new(0);
    let mut final_splits = 0usize;
    let mut verified_bit = 0usize;
    let mut saw_real_stream_end = false;
    let mut early_fallback = false;
    let mut outcome: Result<()> = Ok(());

    // Coordinator overflow-reserve buffers (lazy-allocated on first outlier chunk, budgeted in `0.3`).
    let mut overflow_ld: Option<LibdeflateDecoder> = None;
    let mut overflow_tiny_scratch: Vec<u8> = Vec::new();
    let mut overflow_comp_buf: Vec<u8> = Vec::new();
    let mut overflow_out_buf: Vec<u8> = Vec::new();

    // Per-chunk streaming writer channel (`!skip_write`, ordered mode) + shared recycled buffer pool
    // (used identically by ordered and Wave 2 positioned writers to enforce strict `--max-mem`).
    let writer_chan_cap = writer_queue_cap.max(1);
    let (to_writer_tx, to_writer_rx) = std::sync::mpsc::sync_channel::<WriteChunk>(writer_chan_cap);
    let (recycled_tx, recycled_rx) =
        std::sync::mpsc::sync_channel::<(Vec<u8>, Vec<u8>)>(writer_chan_cap);
    if !skip_write {
        for _ in 0..writer_queue_cap {
            let _ = recycled_tx.send((Vec::new(), Vec::new()));
        }
    }
    let pos_queue = (
        Mutex::new(PosWriteQueueInner {
            queue: VecDeque::with_capacity(writer_chan_cap),
            closed: false,
            err: None,
        }),
        Condvar::new(),
    );

    let mut fallback_writer: Option<F> = None;
    let mut writer_err: Option<UnzippyError> = None;

    std::thread::scope(|s| {
        let writer_handle = if !skip_write && !is_positioned {
            let mut cb = on_chunk.take().expect("ordered callback required when !is_positioned");
            let r_tx = recycled_tx.clone();
            Some(s.spawn(move || -> (F, Option<UnzippyError>) {
                while let Ok(mut wc) = to_writer_rx.recv() {
                    if wc.out_off < wc.out.len()
                        && let Err(e) = cb(&wc.out[wc.out_off..])
                    {
                        return (cb, Some(e));
                    }
                    if wc.body_off < wc.body.len()
                        && let Err(e) = cb(&wc.body[wc.body_off..])
                    {
                        return (cb, Some(e));
                    }
                    wc.out.clear();
                    wc.body.clear();
                    let _ = r_tx.send((wc.out, wc.body));
                }
                (cb, None)
            }))
        } else {
            None
        };

        let mut pos_writer_handles = Vec::with_capacity(pos_writers);
        if is_positioned
            && let Some(handles) = positioned_handles.as_deref_mut()
        {
            for handle in handles.iter_mut() {
                let (pq_mu, pq_cv) = &pos_queue;
                let (s_mu, s_cv) = &sched_state;
                let r_tx = recycled_tx.clone();
                let written_ref = &pos_bytes_written;
                pos_writer_handles.push(s.spawn(move || {
                    loop {
                        let wc = {
                            let mut q = pq_mu.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if q.err.is_some() {
                                    return;
                                }
                                if let Some(wc) = q.queue.pop_front() {
                                    break wc;
                                }
                                if q.closed {
                                    return;
                                }
                                q = pq_cv.wait(q).unwrap_or_else(|e| e.into_inner());
                            }
                        };
                        let mut off = wc.file_offset;
                        let mut wrote_this = 0u64;
                        let mut res: Result<()> = Ok(());
                        if wc.out_off < wc.out.len() {
                            let slice = &wc.out[wc.out_off..];
                            res = handle.write_all_at(off, slice, entry_name);
                            if res.is_ok() {
                                off += slice.len() as u64;
                                wrote_this += slice.len() as u64;
                            }
                        }
                        if res.is_ok() && wc.body_off < wc.body.len() {
                            let slice = &wc.body[wc.body_off..];
                            res = handle.write_all_at(off, slice, entry_name);
                            if res.is_ok() {
                                wrote_this += slice.len() as u64;
                            }
                        }
                        let mut out_buf = wc.out;
                        let mut body_buf = wc.body;
                        out_buf.clear();
                        body_buf.clear();
                        if let Err(e) = res {
                            {
                                let mut q = pq_mu.lock().unwrap_or_else(|e| e.into_inner());
                                if q.err.is_none() {
                                    q.err = Some(e);
                                }
                                q.closed = true;
                                while let Some(mut rem) = q.queue.pop_front() {
                                    rem.out.clear();
                                    rem.body.clear();
                                    let _ = r_tx.send((rem.out, rem.body));
                                }
                                pq_cv.notify_all();
                            }
                            let _ = r_tx.send((out_buf, body_buf));
                            let mut sched = s_mu.lock().unwrap_or_else(|e| e.into_inner());
                            sched.aborted = true;
                            s_cv.notify_all();
                            return;
                        }
                        written_ref.fetch_add(wrote_this, Ordering::Release);
                        let _ = r_tx.send((out_buf, body_buf));
                        s_cv.notify_all();
                    }
                }));
            }
        }

        let mut worker_handles = Vec::with_capacity(wave_workers);
        for reader in readers {
            let slots_ref = &slots;
            let (sched_mu, sched_cv) = &sched_state;
            let targets_ref = &targets;
            let fixed_fast_ref = &fixed_fast;
            let find_ns_ref = &find_cpu_ns;
            let dec_ns_ref = &decode_cpu_ns;
            let res_ns_ref = &resolve_cpu_ns;
            let empty_stored_ref = &empty_stored_skipped;

            worker_handles.push(s.spawn(move || {
                let Ok(mut ld) = LibdeflateDecoder::new() else {
                    return;
                };
                let mut comp_buf = Vec::new();
                let mut tiny_scratch = Vec::new();
                let mut scan_win = if has_hints {
                    Vec::new()
                } else {
                    vec![0u8; SCAN_WINDOW_BYTES as usize]
                };
                let mut work_out = Vec::new();
                let mut local_tail = Box::new([0u8; WINDOW_SIZE]);
                let mut lut_box = if has_hints {
                    Vec::new().into_boxed_slice()
                } else {
                    let mut b = vec![0u8; LUT_LEN].into_boxed_slice();
                    for (i, slot) in b[..256].iter_mut().enumerate() {
                        *slot = i as u8;
                    }
                    b
                };

                loop {
                    let job = {
                        let mut sched = sched_mu.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if sched.done || sched.aborted || cancel.load(Ordering::Relaxed) {
                                return;
                            }

                            // Priority 1: Resolve(k) in [k_commit .. k_tail).
                            let mut picked_resolve = None;
                            for k in sched.k_commit..sched.k_tail {
                                if let SlotState::ReadyToResolve { k: sk, epoch } =
                                    sched.slot_states[k % ring_size]
                                    && sk == k
                                {
                                    sched.slot_states[k % ring_size] =
                                        SlotState::Resolving { k, epoch };
                                    picked_resolve = Some(WorkerJob::Resolve { k, epoch });
                                    break;
                                }
                            }
                            if let Some(j) = picked_resolve {
                                break j;
                            }

                            // Priority 2: RetryDirect(k) directly unblocks k_tail.
                            if let Some(k) = sched.retry_direct_k.take() {
                                if k + 1 < sched.splits.len()
                                    && matches!(
                                        sched.slot_states[k % ring_size],
                                        SlotState::Empty
                                    )
                                {
                                    let tail_len = sched.known_tail_len;
                                    if tail_len > 0 {
                                        local_tail[..tail_len]
                                            .copy_from_slice(&sched.known_tail[..tail_len]);
                                    }
                                    let start_bit = sched.splits[k];
                                    let end_bit = sched.splits[k + 1];
                                    let is_last = end_bit == total_comp_bits;
                                    let epoch = sched.decode_gen;
                                    sched.slot_states[k % ring_size] =
                                        SlotState::Decoding { k, epoch };
                                    sched.active_decode_workers += 1;
                                    break WorkerJob::Decode {
                                        k,
                                        epoch,
                                        start_bit,
                                        end_bit,
                                        is_last,
                                        has_known_tail: true,
                                        tail_len,
                                        hint_idx: None,
                                    };
                                } else {
                                    sched.retry_direct_k = Some(k);
                                }
                            }

                            // Priority 3: Keep-fed Find (pipelined Stage A).
                            let ready_chunks =
                                sched.splits.len().saturating_sub(1 + sched.next_decode_k);
                            if !sched.stop_after_tail
                                && sched.bfinal_at_k.is_none()
                                && sched.next_find_idx < targets_ref.len()
                                && sched.next_find_idx < sched.next_split_publish_idx + ring_size
                                && (ready_chunks < 2
                                    || sched.next_decode_k >= sched.k_commit + ring_size)
                            {
                                let idx = sched.next_find_idx;
                                sched.next_find_idx += 1;
                                sched.target_results[idx] = TargetState::InProgress;
                                break WorkerJob::Find {
                                    idx,
                                    start_byte: targets_ref[idx],
                                };
                            }

                            // Priority 4: Decode(k) with Speculative Direct Cascade.
                            if !sched.stop_after_tail
                                && sched.recovery_at.is_none()
                                && sched.bfinal_at_k.is_none()
                                && sched.active_decode_workers < sched.active_worker_limit
                                && sched.next_decode_k < sched.k_commit + ring_size
                                && sched.next_decode_k + 1 < sched.splits.len()
                                && matches!(
                                    sched.slot_states[sched.next_decode_k % ring_size],
                                    SlotState::Empty
                                )
                            {
                                let k = sched.next_decode_k;
                                sched.next_decode_k += 1;
                                let (has_known_tail, tail_len, hint_idx) = if sched.hints_active {
                                    if k == 0 {
                                        (true, 0, None)
                                    } else if k - 1 < hint_splits.len() {
                                        (true, hint_splits[k - 1].tail.len(), Some(k - 1))
                                    } else {
                                        (false, 0, None)
                                    }
                                } else {
                                    let known = k == sched.known_tail_k;
                                    let tl = if known {
                                        let tl = sched.known_tail_len;
                                        if tl > 0 {
                                            local_tail[..tl]
                                                .copy_from_slice(&sched.known_tail[..tl]);
                                        }
                                        tl
                                    } else {
                                        0
                                    };
                                    (known, tl, None)
                                };
                                let start_bit = sched.splits[k];
                                let end_bit = sched.splits[k + 1];
                                let is_last = end_bit == total_comp_bits;
                                let epoch = sched.decode_gen;
                                sched.slot_states[k % ring_size] =
                                    SlotState::Decoding { k, epoch };
                                sched.active_decode_workers += 1;
                                break WorkerJob::Decode {
                                    k,
                                    epoch,
                                    start_bit,
                                    end_bit,
                                    is_last,
                                    has_known_tail,
                                    tail_len,
                                    hint_idx,
                                };
                            }

                            // Priority 5: Background prefetch Find.
                            if !sched.stop_after_tail
                                && sched.bfinal_at_k.is_none()
                                && sched.next_find_idx < targets_ref.len()
                                && sched.next_find_idx
                                    < sched.next_split_publish_idx + ring_size * 2
                            {
                                let idx = sched.next_find_idx;
                                sched.next_find_idx += 1;
                                sched.target_results[idx] = TargetState::InProgress;
                                break WorkerJob::Find {
                                    idx,
                                    start_byte: targets_ref[idx],
                                };
                            }

                            sched = sched_cv
                                .wait_timeout(sched, Duration::from_millis(5))
                                .unwrap_or_else(|e| e.into_inner())
                                .0;
                        }
                    };

                    match job {
                        WorkerJob::Resolve { k, epoch } => {
                            let t0 = if debug_enabled {
                                Some(Instant::now())
                            } else {
                                None
                            };
                            let (ok, file_offset, has_bytes) = {
                                let mut slot_guard =
                                    slots_ref[k % ring_size].lock().unwrap_or_else(|e| e.into_inner());
                                let slot = &mut *slot_guard;
                                let plen = slot.prefix.len();
                                if plen > 0 {
                                    let wlen = slot.win_before_len;
                                    let max_wd = slot.max_win_dist as usize;
                                    if max_wd > wlen {
                                        slot.ok = false;
                                    } else {
                                        if lut_box.is_empty() {
                                            let mut b = vec![0u8; LUT_LEN].into_boxed_slice();
                                            for (i, s) in b[..256].iter_mut().enumerate() {
                                                *s = i as u8;
                                            }
                                            lut_box = b;
                                        }
                                        let lut: &mut [u8; LUT_LEN] =
                                            (&mut *lut_box).try_into().unwrap();
                                        if max_wd > 0 {
                                            let src_tail = &slot.win_before[wlen - max_wd..wlen];
                                            let dst_lut = &mut lut[0x8000..0x8000 + max_wd];
                                            for (d, &b) in
                                                dst_lut.iter_mut().zip(src_tail.iter().rev())
                                            {
                                                *d = b;
                                            }
                                        }
                                        let has_markers = slot.max_win_dist != 0;
                                        if skip_write {
                                            slot.prefix_crc = if !has_markers {
                                                resolve_u16_clean_crc_tiled(&slot.prefix, lut)
                                            } else {
                                                resolve_u16_lut_crc_tiled(&slot.prefix, lut)
                                            };
                                            slot.out_offset = 0;
                                            slot.out_len = plen;
                                        } else {
                                            // Enforce joint `slot.out.cap + slot.body.cap <= max_out_pair_cap` (`0.3`).
                                            if slot.out.capacity().saturating_add(slot.body.capacity())
                                                > max_out_pair_cap
                                                && slot.out.capacity() > plen
                                            {
                                                slot.out = Vec::new();
                                            }
                                            slot.prefix_crc = resolve_u16_lut_into_vec_crc(
                                                &slot.prefix,
                                                &mut slot.out,
                                                lut,
                                                has_markers,
                                            );
                                            slot.out_offset = 0;
                                            slot.out_len = plen;
                                        }
                                    }
                                }
                                (slot.ok, slot.file_offset, slot.out_len > 0 || slot.body_len > 0)
                            };
                            if let Some(t) = t0 {
                                res_ns_ref.fetch_add(
                                    t.elapsed().as_nanos() as u64,
                                    Ordering::Relaxed,
                                );
                            }
                            let mut sched = sched_mu.lock().unwrap_or_else(|e| e.into_inner());
                            sched.slot_states[k % ring_size] = if ok {
                                if is_positioned && has_bytes {
                                    SlotState::ReadyToWrite {
                                        k,
                                        epoch,
                                        offset: file_offset,
                                    }
                                } else {
                                    SlotState::ReadyToCommit { k, epoch }
                                }
                            } else {
                                SlotState::Failed {
                                    k,
                                    epoch,
                                    overflow: false,
                                    tried_with_known_tail: true,
                                }
                            };
                            sched_cv.notify_all();
                        }
                        WorkerJob::Find { idx, start_byte } => {
                            let t0 = if debug_enabled {
                                Some(Instant::now())
                            } else {
                                None
                            };
                            if scan_win.is_empty() {
                                scan_win.resize(SCAN_WINDOW_BYTES as usize, 0);
                            }
                            let mut local_empty_skipped = 0usize;
                            let found = find_target_split(
                                &reader,
                                data_offset,
                                comp_size,
                                start_byte,
                                max_scan_bytes,
                                &mut scan_win,
                                fixed_fast_ref,
                                skip_stored_pass,
                                &mut local_empty_skipped,
                            );
                            if local_empty_skipped > 0 {
                                empty_stored_ref
                                    .fetch_add(local_empty_skipped, Ordering::Relaxed);
                            }
                            if let Some(t) = t0 {
                                find_ns_ref.fetch_add(
                                    t.elapsed().as_nanos() as u64,
                                    Ordering::Relaxed,
                                );
                            }
                            let mut sched = sched_mu.lock().unwrap_or_else(|e| e.into_inner());
                            sched.target_results[idx] = match found {
                                Some(bit) => TargetState::Found(bit),
                                None => TargetState::Missed,
                            };
                            publish_ready_splits(&mut sched, total_comp_bits, min_gap_bits);
                            sched_cv.notify_all();
                        }
                        WorkerJob::Decode {
                            k,
                            epoch,
                            start_bit,
                            end_bit,
                            is_last,
                            has_known_tail,
                            tail_len: local_tail_len,
                            hint_idx,
                        } => {
                            let t0 = if debug_enabled {
                                Some(Instant::now())
                            } else {
                                None
                            };
                            let start_byte = start_bit >> 3;
                            let end_byte_incl = if is_last {
                                (comp_size as usize).saturating_sub(1)
                            } else {
                                (end_bit >> 3).min((comp_size as usize).saturating_sub(1))
                            };
                            let read_len = end_byte_incl.saturating_sub(start_byte) + 1;

                            let (slot_ok, used_direct, overflow, tried_with_known_tail) =
                                if read_len > max_comp_read {
                                    let mut slot_guard = slots_ref[k % ring_size]
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    slot_guard.reset();
                                    slot_guard.start_bit = start_bit;
                                    slot_guard.end_bit = end_bit;
                                    slot_guard.overflow = true;
                                    slot_guard.tried_with_known_tail = true;
                                    (false, false, true, true)
                                } else {
                                    let buf_need = INPLACE_HEADROOM + read_len + INPLACE_TAILROOM;
                                    if comp_buf.len() < buf_need {
                                        if comp_buf.capacity() < buf_need {
                                            comp_buf.reserve_exact(buf_need - comp_buf.len());
                                        }
                                        comp_buf.resize(buf_need, 0);
                                    }
                                    let read_ok = reader
                                        .read_exact_at(
                                            data_offset + start_byte as u64,
                                            &mut comp_buf
                                                [INPLACE_HEADROOM..INPLACE_HEADROOM + read_len],
                                        )
                                        .is_ok();

                                    let mut slot_guard = slots_ref[k % ring_size]
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    let slot = &mut *slot_guard;
                                    slot.reset();
                                    slot.start_bit = start_bit;
                                    slot.end_bit = end_bit;

                                    if !read_ok {
                                        slot.tried_with_known_tail = has_known_tail;
                                        (false, false, false, has_known_tail)
                                    } else {
                                        let rel_start = start_bit - start_byte * 8;
                                        let rel_end = end_bit - start_byte * 8;
                                        let stored_indep = !has_known_tail
                                            && is_stored_start_independent(
                                                &comp_buf
                                                    [INPLACE_HEADROOM..INPLACE_HEADROOM + read_len],
                                                rel_start,
                                                rel_end,
                                                is_last,
                                            );
                                        if has_known_tail || stored_indep {
                                            let dict = if let Some(hi) = hint_idx {
                                                let t = &hint_splits[hi].tail;
                                                if t.is_empty() { None } else { Some(t.as_slice()) }
                                            } else if has_known_tail && local_tail_len > 0 {
                                                Some(&local_tail[..local_tail_len])
                                            } else {
                                                None
                                            };
                                            if !skip_write && slot.body.capacity() > 0 {
                                                slot.body = Vec::new();
                                            }
                                            let out_vec = if skip_write {
                                                &mut work_out
                                            } else {
                                                &mut slot.out
                                            };
                                            match inflate_bit_range_inplace(
                                                &mut ld,
                                                &mut tiny_scratch,
                                                &mut comp_buf,
                                                read_len,
                                                start_byte,
                                                start_bit,
                                                end_bit,
                                                is_last,
                                                dict,
                                                max_chunk_out_bytes,
                                                out_vec,
                                            ) {
                                                InflateRangeResult::Ok {
                                                    saw_bfinal,
                                                    out_offset,
                                                } => {
                                                    let slice = &out_vec[out_offset..];
                                                    slot.prefix_crc = crc32_whole(slice);
                                                    slot.out_offset = out_offset;
                                                    slot.out_len = slice.len();
                                                    let ttake = slice.len().min(WINDOW_SIZE);
                                                    slot.direct_tail.extend_from_slice(
                                                        &slice[slice.len() - ttake..],
                                                    );
                                                    if skip_write {
                                                        out_vec.clear();
                                                    }
                                                    slot.saw_bfinal = saw_bfinal;
                                                    slot.used_direct = true;
                                                    slot.used_stored_bypass = stored_indep;
                                                    slot.used_cascade_direct =
                                                        has_known_tail && k > 0 && hint_idx.is_none();
                                                    slot.used_hint_idx = hint_idx;
                                                    slot.tried_with_known_tail = true;
                                                    slot.ok = true;
                                                    (true, true, false, true)
                                                }
                                                InflateRangeResult::ExceededMaxOut => {
                                                    slot.overflow = true;
                                                    slot.tried_with_known_tail = true;
                                                    (false, false, true, true)
                                                }
                                                InflateRangeResult::Failed => {
                                                    slot.tried_with_known_tail = has_known_tail;
                                                    (false, false, false, has_known_tail)
                                                }
                                            }
                                        } else {
                                            let marker_step = decode_chunk_markers_fast(
                                                &comp_buf
                                                    [INPLACE_HEADROOM..INPLACE_HEADROOM + read_len],
                                                rel_start,
                                                rel_end,
                                                is_last,
                                                max_prefix_symbols,
                                                true,
                                                &mut slot.prefix,
                                                &mut slot.max_win_dist,
                                                fixed_fast_ref,
                                            );
                                            match marker_step {
                                                MarkerStep::Cleared { handoff_bit, dict } => {
                                                    let abs_handoff = start_byte * 8 + handoff_bit;
                                                    let body_max_out = max_chunk_out_bytes
                                                        .saturating_sub(slot.prefix.len());
                                                    let body_cap_limit = body_max_out
                                                        .saturating_add(OUT_SLACK_BYTES);
                                                    if !skip_write {
                                                        if slot
                                                            .out
                                                            .capacity()
                                                            .saturating_add(body_cap_limit)
                                                            > max_out_pair_cap
                                                        {
                                                            slot.out = Vec::new();
                                                        }
                                                        if slot.body.capacity() > body_cap_limit {
                                                            slot.body = Vec::new();
                                                        }
                                                    }
                                                    let body_vec = if skip_write {
                                                        &mut work_out
                                                    } else {
                                                        &mut slot.body
                                                    };
                                                    match inflate_bit_range_inplace(
                                                        &mut ld,
                                                        &mut tiny_scratch,
                                                        &mut comp_buf,
                                                        read_len,
                                                        start_byte,
                                                        abs_handoff,
                                                        end_bit,
                                                        is_last,
                                                        Some(&dict[..]),
                                                        body_max_out,
                                                        body_vec,
                                                    ) {
                                                        InflateRangeResult::Ok {
                                                            saw_bfinal,
                                                            out_offset,
                                                        } => {
                                                            let bslice = &body_vec[out_offset..];
                                                            slot.body_crc = crc32_whole(bslice);
                                                            slot.body_offset = out_offset;
                                                            slot.body_len = bslice.len();
                                                            fill_tail_u16(
                                                                &mut slot.tail_u16,
                                                                &slot.prefix,
                                                                bslice,
                                                            );
                                                            if skip_write {
                                                                body_vec.clear();
                                                            }
                                                            slot.saw_bfinal = saw_bfinal;
                                                            slot.ok = true;
                                                            (true, false, false, false)
                                                        }
                                                        InflateRangeResult::ExceededMaxOut => {
                                                            slot.overflow = true;
                                                            (false, false, true, false)
                                                        }
                                                        InflateRangeResult::Failed => {
                                                            (false, false, false, false)
                                                        }
                                                    }
                                                }
                                                MarkerStep::ReachedEnd {
                                                    saw_bfinal,
                                                    end_bit: rel_end_done,
                                                } => {
                                                    if !skip_write && slot.body.capacity() > 0 {
                                                        slot.body = Vec::new();
                                                    }
                                                    slot.end_bit = start_byte * 8 + rel_end_done;
                                                    slot.saw_bfinal = saw_bfinal;
                                                    slot.extract_tail_u16_from(&[]);
                                                    slot.ok = true;
                                                    (true, false, false, false)
                                                }
                                                MarkerStep::ExceededMaxOut => {
                                                    slot.overflow = true;
                                                    (false, false, true, false)
                                                }
                                                MarkerStep::Failed => (false, false, false, false),
                                            }
                                        }
                                    }
                                };

                            if let Some(t) = t0 {
                                dec_ns_ref.fetch_add(
                                    t.elapsed().as_nanos() as u64,
                                    Ordering::Relaxed,
                                );
                            }

                            let mut sched = sched_mu.lock().unwrap_or_else(|e| e.into_inner());
                            sched.active_decode_workers =
                                sched.active_decode_workers.saturating_sub(1);
                            if epoch != sched.decode_gen
                                || sched.recovery_at.is_some_and(|rk| k >= rk)
                            {
                                if matches!(
                                    sched.slot_states[k % ring_size],
                                    SlotState::Decoding { k: sk, epoch: sg }
                                        if sk == k && sg == epoch
                                ) {
                                    sched.slot_states[k % ring_size] = SlotState::Empty;
                                }
                            } else {
                                sched.slot_states[k % ring_size] = if slot_ok {
                                    if used_direct {
                                        SlotState::DecodedDirect { k, epoch }
                                    } else {
                                        SlotState::DecodedMarkers { k, epoch }
                                    }
                                } else {
                                    SlotState::Failed {
                                        k,
                                        epoch,
                                        overflow,
                                        tried_with_known_tail,
                                    }
                                };
                            }
                            sched_cv.notify_all();
                        }
                    }
                }
            }));
        }

        // Main Coordinator loop: two cursors `k_tail` (verifies sliding tail & triggers
        // Resolve / RetryDirect / OversizeRetry / Recovery) and `k_commit` (CRC-32 combine & streaming write).
        let (sched_mu, sched_cv) = &sched_state;
        let mut resolve_tmp = [0u8; WINDOW_SIZE];
        let mut pending_recovery_overflow = false;
        let mut pending_oversize_kt: Option<usize> = None;
        let mut sched = sched_mu.lock().unwrap_or_else(|e| e.into_inner());

        loop {
            if cancel.load(Ordering::Relaxed) {
                outcome = Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
                sched.aborted = true;
                sched_cv.notify_all();
                break;
            }

            if sched.all_splits_discovered
                && sched.splits.len() <= 2
                && sched.k_tail == 0
                && sched.k_commit == 0
            {
                early_fallback = true;
                sched.done = true;
                sched_cv.notify_all();
                break;
            }

            let mut made_progress = false;

            // Advance `k_tail` as far as possible.
            while !sched.stop_after_tail
                && sched.bfinal_at_k.is_none()
                && sched.recovery_at.is_none()
                && sched.retry_direct_k.is_none()
                && pending_oversize_kt.is_none()
                && sched.k_tail < sched.k_commit + ring_size
            {
                let kt = sched.k_tail;
                let cur_gen = sched.decode_gen;
                match sched.slot_states[kt % ring_size] {
                    SlotState::DecodedDirect { k, epoch } if k == kt && epoch == cur_gen => {
                        let (
                            ok,
                            start_bit,
                            end_bit,
                            saw_bfinal,
                            tried_known,
                            used_hint_idx,
                            tail_copy,
                            chunk_len,
                        ) = {
                            let slot =
                                slots[k % ring_size].lock().unwrap_or_else(|e| e.into_inner());
                            let ok = slot.ok && slot.start_bit == verified_bit;
                            let tc = if ok {
                                let n = slot.direct_tail.len().min(WINDOW_SIZE);
                                if n > 0 {
                                    resolve_tmp[..n].copy_from_slice(&slot.direct_tail[..n]);
                                }
                                n
                            } else {
                                0
                            };
                            let clen = (slot.out_len as u64).saturating_add(slot.body_len as u64);
                            (
                                ok,
                                slot.start_bit,
                                slot.end_bit,
                                slot.saw_bfinal,
                                slot.tried_with_known_tail,
                                slot.used_hint_idx,
                                tc,
                                clen,
                            )
                        };
                        let _ = start_bit;
                        // M4.2: Every speculative hinted chunk MUST match the independently
                        // established predecessor sliding window byte-for-byte before commit.
                        let hint_tail_valid = match used_hint_idx {
                            None => true,
                            Some(hi) => {
                                hi < hint_splits.len()
                                    && hint_splits[hi].tail.as_slice() == &tail_window[..tail_len]
                            }
                        };
                        if ok && hint_tail_valid {
                            // Wave 2 pre-write bounds check BEFORE reserving `tail_out_offset`
                            // or queueing any positioned write.
                            let Some(next_tail_off) = tail_out_offset.checked_add(chunk_len) else {
                                outcome = Err(UnzippyError::runtime_entry(
                                    entry_name,
                                    "output size overflow",
                                ));
                                sched.aborted = true;
                                sched_cv.notify_all();
                                break;
                            };
                            if next_tail_off > uncomp_size {
                                outcome = Err(UnzippyError::runtime_entry(
                                    entry_name,
                                    format!(
                                        "DEFLATE stream exceeds declared uncompressed size {uncomp_size}"
                                    ),
                                ));
                                sched.aborted = true;
                                sched_cv.notify_all();
                                break;
                            }
                            let chunk_offset = tail_out_offset;
                            tail_out_offset = next_tail_off;
                            {
                                let mut slot = slots[k % ring_size]
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                slot.file_offset = chunk_offset;
                                slot.expected_chunk_bytes = chunk_len;
                            }

                            if used_hint_idx.is_some() {
                                hint_chunks_verified += 1;
                                consecutive_hint_retries = 0;
                            }
                            if tail_copy > 0 {
                                update_tail_window(
                                    &mut tail_window,
                                    &mut tail_len,
                                    &resolve_tmp[..tail_copy],
                                );
                            }
                            verified_bit = end_bit;
                            if record_seek_max_bytes > 0
                                && !has_hints
                                && !saw_bfinal
                                && verified_bit > 0
                                && verified_bit < total_comp_bits
                            {
                                push_recorded_split_bounded(
                                    &mut recorded_splits,
                                    &mut recorded_live_bytes,
                                    verified_bit as u64,
                                    &tail_window[..tail_len],
                                    record_seek_max_bytes,
                                );
                            }
                            sched.slot_states[k % ring_size] = if is_positioned && chunk_len > 0 {
                                SlotState::ReadyToWrite {
                                    k,
                                    epoch,
                                    offset: chunk_offset,
                                }
                            } else {
                                SlotState::ReadyToCommit { k, epoch }
                            };
                            if saw_bfinal {
                                sched.bfinal_at_k = Some(k);
                            }
                            sched.k_tail += 1;
                            sched.known_tail_k = sched.k_tail;
                            sched.known_tail_len = tail_len;
                            if tail_len > 0 {
                                sched.known_tail[..tail_len]
                                    .copy_from_slice(&tail_window[..tail_len]);
                            }
                            made_progress = true;
                        } else if sched.hints_active {
                            // Untrusted sidecar hint mismatch/tampering: quarantine all remaining
                            // speculative chunks and stream/re-record cleanly from verified_bit.
                            hint_rejected = true;
                            sched.hints_active = false;
                            sched.decode_gen += 1;
                            sched.stop_after_tail = true;
                            if record_seek_max_bytes > 0 && kt > 1 {
                                for h in hint_splits.iter().take(kt - 1) {
                                    push_recorded_split_bounded(
                                        &mut recorded_splits,
                                        &mut recorded_live_bytes,
                                        h.start_bit,
                                        &h.tail,
                                        record_seek_max_bytes,
                                    );
                                }
                            }
                            for st in &mut sched.slot_states {
                                match *st {
                                    SlotState::DecodedDirect { k: sk, .. }
                                    | SlotState::DecodedMarkers { k: sk, .. }
                                    | SlotState::Failed { k: sk, .. }
                                        if sk >= kt =>
                                    {
                                        *st = SlotState::Empty;
                                    }
                                    _ => {}
                                }
                            }
                            made_progress = true;
                            break;
                        } else if !tried_known {
                            sched.slot_states[k % ring_size] = SlotState::Empty;
                            sched.retry_direct_k = Some(k);
                            made_progress = true;
                            break;
                        } else {
                            pending_recovery_overflow = false;
                            sched.recovery_at = Some(kt);
                            sched.decode_gen += 1;
                            for st in &mut sched.slot_states {
                                match *st {
                                    SlotState::DecodedDirect { k: sk, .. }
                                    | SlotState::DecodedMarkers { k: sk, .. }
                                    | SlotState::Failed { k: sk, .. }
                                        if sk >= kt =>
                                    {
                                        *st = SlotState::Empty;
                                    }
                                    _ => {}
                                }
                            }
                            made_progress = true;
                            break;
                        }
                    }
                    SlotState::DecodedMarkers { k, epoch } if k == kt && epoch == cur_gen => {
                        let (ok, end_bit, saw_bfinal, prefix_empty, chunk_len) = {
                            let mut slot =
                                slots[k % ring_size].lock().unwrap_or_else(|e| e.into_inner());
                            if !slot.ok
                                || slot.start_bit != verified_bit
                                || (slot.max_win_dist as usize) > tail_len
                            {
                                (false, 0, false, false, 0u64)
                            } else {
                                let tlen_u16 = slot.tail_u16.len();
                                let mut marker_ok = true;
                                for (dst, &sym) in
                                    resolve_tmp[..tlen_u16].iter_mut().zip(&slot.tail_u16)
                                {
                                    if sym < MARKER_BIT {
                                        *dst = sym as u8;
                                    } else {
                                        let win_dist = (sym & MARKER_MASK) as usize + 1;
                                        if win_dist > tail_len {
                                            marker_ok = false;
                                            break;
                                        }
                                        *dst = tail_window[tail_len - win_dist];
                                    }
                                }
                                if !marker_ok {
                                    (false, 0, false, false, 0u64)
                                } else {
                                    // Wave 2 invariant: for marker chunks, `slot.out_len` stays 0
                                    // until Resolve completes; always use `prefix.len() + body_len`.
                                    let clen = (slot.prefix.len() as u64)
                                        .saturating_add(slot.body_len as u64);
                                    if tail_len > 0 {
                                        slot.win_before[..tail_len]
                                            .copy_from_slice(&tail_window[..tail_len]);
                                    }
                                    slot.win_before_len = tail_len;
                                    (true, slot.end_bit, slot.saw_bfinal, slot.prefix.is_empty(), clen)
                                }
                            }
                        };
                        if ok {
                            // Wave 2 pre-write bounds check BEFORE updating tail or queueing resolve/write.
                            let Some(next_tail_off) = tail_out_offset.checked_add(chunk_len) else {
                                outcome = Err(UnzippyError::runtime_entry(
                                    entry_name,
                                    "output size overflow",
                                ));
                                sched.aborted = true;
                                sched_cv.notify_all();
                                break;
                            };
                            if next_tail_off > uncomp_size {
                                outcome = Err(UnzippyError::runtime_entry(
                                    entry_name,
                                    format!(
                                        "DEFLATE stream exceeds declared uncompressed size {uncomp_size}"
                                    ),
                                ));
                                sched.aborted = true;
                                sched_cv.notify_all();
                                break;
                            }
                            let chunk_offset = tail_out_offset;
                            tail_out_offset = next_tail_off;
                            let tlen_u16 = {
                                let mut slot = slots[k % ring_size]
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                slot.file_offset = chunk_offset;
                                slot.expected_chunk_bytes = chunk_len;
                                slot.tail_u16.len()
                            };
                            update_tail_window(
                                &mut tail_window,
                                &mut tail_len,
                                &resolve_tmp[..tlen_u16],
                            );
                            verified_bit = end_bit;
                            if record_seek_max_bytes > 0
                                && !has_hints
                                && !saw_bfinal
                                && verified_bit > 0
                                && verified_bit < total_comp_bits
                            {
                                push_recorded_split_bounded(
                                    &mut recorded_splits,
                                    &mut recorded_live_bytes,
                                    verified_bit as u64,
                                    &tail_window[..tail_len],
                                    record_seek_max_bytes,
                                );
                            }
                            sched.slot_states[k % ring_size] = if prefix_empty {
                                if is_positioned && chunk_len > 0 {
                                    SlotState::ReadyToWrite {
                                        k,
                                        epoch,
                                        offset: chunk_offset,
                                    }
                                } else {
                                    SlotState::ReadyToCommit { k, epoch }
                                }
                            } else {
                                SlotState::ReadyToResolve { k, epoch }
                            };
                            if saw_bfinal {
                                sched.bfinal_at_k = Some(k);
                            }
                            sched.k_tail += 1;
                            sched.known_tail_k = sched.k_tail;
                            sched.known_tail_len = tail_len;
                            if tail_len > 0 {
                                sched.known_tail[..tail_len]
                                    .copy_from_slice(&tail_window[..tail_len]);
                            }
                            made_progress = true;
                        } else {
                            sched.slot_states[k % ring_size] = SlotState::Empty;
                            sched.retry_direct_k = Some(k);
                            made_progress = true;
                            break;
                        }
                    }
                    SlotState::Failed {
                        k,
                        epoch,
                        overflow,
                        tried_with_known_tail,
                    } if k == kt && epoch == cur_gen => {
                        if overflow {
                            // Wave 0.2 & 0.2b: Resource-cap failure (output ExceededMaxOut OR
                            // compressed-input read_len > max_comp_read). Separate from hint
                            // tamper / false splits: check predecessor hint tail first, then
                            // decode ONLY chunk `kt` cleanly without flushing successor chunks!
                            let pred_hint_ok = if sched.hints_active && kt > 0 {
                                let hi = kt - 1;
                                hi < hint_splits.len()
                                    && hint_splits[hi].tail.as_slice() == &tail_window[..tail_len]
                            } else {
                                true
                            };
                            if !pred_hint_ok {
                                hint_rejected = true;
                                sched.hints_active = false;
                                sched.decode_gen += 1;
                                sched.stop_after_tail = true;
                                if record_seek_max_bytes > 0 && kt > 1 {
                                    for h in hint_splits.iter().take(kt - 1) {
                                        push_recorded_split_bounded(
                                            &mut recorded_splits,
                                            &mut recorded_live_bytes,
                                            h.start_bit,
                                            &h.tail,
                                            record_seek_max_bytes,
                                        );
                                    }
                                }
                                for st in &mut sched.slot_states {
                                    match *st {
                                        SlotState::DecodedDirect { k: sk, .. }
                                        | SlotState::DecodedMarkers { k: sk, .. }
                                        | SlotState::Failed { k: sk, .. }
                                            if sk >= kt =>
                                        {
                                            *st = SlotState::Empty;
                                        }
                                        _ => {}
                                    }
                                }
                                made_progress = true;
                                break;
                            }
                            pending_oversize_kt = Some(kt);
                            made_progress = true;
                            break;
                        } else if sched.hints_active {
                            hint_rejected = true;
                            sched.hints_active = false;
                            sched.decode_gen += 1;
                            sched.stop_after_tail = true;
                            if record_seek_max_bytes > 0 && kt > 1 {
                                for h in hint_splits.iter().take(kt - 1) {
                                    push_recorded_split_bounded(
                                        &mut recorded_splits,
                                        &mut recorded_live_bytes,
                                        h.start_bit,
                                        &h.tail,
                                        record_seek_max_bytes,
                                    );
                                }
                            }
                            for st in &mut sched.slot_states {
                                match *st {
                                    SlotState::DecodedDirect { k: sk, .. }
                                    | SlotState::DecodedMarkers { k: sk, .. }
                                    | SlotState::Failed { k: sk, .. }
                                        if sk >= kt =>
                                    {
                                        *st = SlotState::Empty;
                                    }
                                    _ => {}
                                }
                            }
                            made_progress = true;
                            break;
                        } else if !tried_with_known_tail {
                            sched.slot_states[k % ring_size] = SlotState::Empty;
                            sched.retry_direct_k = Some(k);
                            made_progress = true;
                            break;
                        } else {
                            pending_recovery_overflow = false;
                            sched.recovery_at = Some(kt);
                            sched.decode_gen += 1;
                            for st in &mut sched.slot_states {
                                match *st {
                                    SlotState::DecodedDirect { k: sk, .. }
                                    | SlotState::DecodedMarkers { k: sk, .. }
                                    | SlotState::Failed { k: sk, .. }
                                        if sk >= kt =>
                                    {
                                        *st = SlotState::Empty;
                                    }
                                    _ => {}
                                }
                            }
                            made_progress = true;
                            break;
                        }
                    }
                    _ => break,
                }
            }

            // Execute recovery once all in-flight `Decoding` workers `>= rk` have drained.
            if let Some(rk) = sched.recovery_at {
                let any_decoding_ge_rk = sched
                    .slot_states
                    .iter()
                    .any(|st| matches!(st, SlotState::Decoding { k, .. } if *k >= rk));
                if !any_decoding_ge_rk {
                    for st in &mut sched.slot_states {
                        match *st {
                            SlotState::DecodedDirect { k, .. }
                            | SlotState::DecodedMarkers { k, .. }
                            | SlotState::Failed { k, .. }
                                if k >= rk =>
                            {
                                *st = SlotState::Empty;
                            }
                            _ => {}
                        }
                    }
                    let is_last_chunk =
                        rk + 1 < sched.splits.len() && sched.splits[rk + 1] == total_comp_bits;
                    if recoveries >= MAX_WAVE_RECOVERIES
                        || is_last_chunk
                        || rk + 1 >= sched.splits.len()
                    {
                        sched.stop_after_tail = true;
                        sched.recovery_at = None;
                        made_progress = true;
                    } else if pending_recovery_overflow {
                        let lo_bit = verified_bit;
                        let hi_bit = sched.splits[rk + 1];
                        let mid_byte = ((lo_bit + hi_bit) / 2) >> 3;
                        let avail = (comp_size.saturating_sub(mid_byte as u64))
                            .min(SCAN_WINDOW_BYTES) as usize;
                        drop(sched);
                        let mut inserted_bit = None;
                        if avail >= 32 {
                            let mut win = vec![0u8; avail];
                            if ordered_reader
                                .read_exact_at(data_offset + mid_byte as u64, &mut win)
                                .is_ok()
                            {
                                let scan_bytes = (avail / 2).max(avail.min(32 * 1024));
                                let mut local_empty_skipped = 0usize;
                                if let Some(rel_bit) = find_candidate_block_start(
                                    &win,
                                    scan_bytes * 8,
                                    avail * 8,
                                    &fixed_fast,
                                    skip_stored_pass,
                                    &mut local_empty_skipped,
                                ) {
                                    if local_empty_skipped > 0 {
                                        empty_stored_skipped
                                            .fetch_add(local_empty_skipped, Ordering::Relaxed);
                                    }
                                    let mid_bit = mid_byte * 8 + rel_bit;
                                    if mid_bit > lo_bit + min_gap_bits
                                        && mid_bit + min_gap_bits < hi_bit
                                    {
                                        inserted_bit = Some(mid_bit);
                                    }
                                }
                            }
                        }
                        sched = sched_mu.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(mid_bit) = inserted_bit {
                            sched.splits.insert(rk + 1, mid_bit);
                            recoveries += 1;
                            recoveries_overflow += 1;
                            sched.next_decode_k = rk;
                        } else {
                            sched.stop_after_tail = true;
                        }
                        sched.recovery_at = None;
                        made_progress = true;
                    } else {
                        sched.splits.remove(rk + 1);
                        recoveries += 1;
                        recoveries_false_split += 1;
                        sched.next_decode_k = rk;
                        sched.recovery_at = None;
                        made_progress = true;
                    }
                }
            }

            // Wave 2: Dispatch any verified ready chunks in `k_commit..k_tail` out-of-order
            // to the K-handle positioned writer pool (never holding `sched` while blocking on I/O).
            if is_positioned && !sched.aborted && !sched.done {
                let kc_start = sched.k_commit;
                let kt_end = sched.k_tail;
                for j in kc_start..kt_end {
                    if let SlotState::ReadyToWrite { k, epoch, offset } =
                        sched.slot_states[j % ring_size]
                        && k == j
                    {
                        let recycled_pair = match recycled_rx.try_recv() {
                            Ok(p) => Some(p),
                            Err(std::sync::mpsc::TryRecvError::Empty) if j == sched.k_commit => {
                                drop(sched);
                                let ww_t0 = if debug_enabled {
                                    Some(Instant::now())
                                } else {
                                    None
                                };
                                let p = recycled_rx.recv().ok();
                                if let Some(t) = ww_t0 {
                                    writer_wait_ms += t.elapsed().as_secs_f64() * 1000.0;
                                }
                                sched = sched_mu.lock().unwrap_or_else(|e| e.into_inner());
                                p
                            }
                            Err(std::sync::mpsc::TryRecvError::Empty) => break,
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                sched.aborted = true;
                                sched_cv.notify_all();
                                break;
                            }
                        };
                        let Some((mut empty_out, mut empty_body)) = recycled_pair else {
                            sched.aborted = true;
                            sched_cv.notify_all();
                            break;
                        };
                        let (wc, wc_bytes) = {
                            let mut slot = slots[k % ring_size]
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            assert_eq!(
                                slot.file_offset, offset,
                                "positioned slot offset invariant violated"
                            );
                            std::mem::swap(&mut empty_out, &mut slot.out);
                            let out_off = slot.out_offset;
                            slot.out_offset = 0;
                            std::mem::swap(&mut empty_body, &mut slot.body);
                            let body_off = slot.body_offset;
                            slot.body_offset = 0;
                            let bytes = empty_out.len().saturating_sub(out_off) as u64
                                + empty_body.len().saturating_sub(body_off) as u64;
                            (
                                WriteChunk {
                                    out: empty_out,
                                    out_off,
                                    body: empty_body,
                                    body_off,
                                    file_offset: offset,
                                },
                                bytes,
                            )
                        };
                        let pushed = {
                            let (pq_mu, pq_cv) = &pos_queue;
                            let mut q = pq_mu.lock().unwrap_or_else(|e| e.into_inner());
                            if q.closed || q.err.is_some() {
                                drop(q);
                                let _ = recycled_tx.send((wc.out, wc.body));
                                false
                            } else {
                                q.queue.push_back(wc);
                                pq_cv.notify_one();
                                true
                            }
                        };
                        if !pushed {
                            sched.aborted = true;
                            sched_cv.notify_all();
                            break;
                        }
                        pos_bytes_queued = pos_bytes_queued.saturating_add(wc_bytes);
                        sched.slot_states[j % ring_size] = SlotState::ReadyToCommit { k, epoch };
                        made_progress = true;
                        if sched.aborted || sched.done {
                            break;
                        }
                    }
                }
            }

            // Advance `k_commit` as far as possible.
            while sched.k_commit < sched.k_tail {
                let kc = sched.k_commit;
                match sched.slot_states[kc % ring_size] {
                    SlotState::ReadyToCommit { k, .. } if k == kc => {
                        let (
                            ok,
                            out_len,
                            body_len,
                            prefix_crc,
                            body_crc,
                            used_direct,
                            used_stored_bypass,
                            used_cascade_direct,
                            is_bfinal,
                            end_bit,
                            slot_file_offset,
                            slot_expected_bytes,
                        ) = {
                            let slot =
                                slots[k % ring_size].lock().unwrap_or_else(|e| e.into_inner());
                            (
                                slot.ok,
                                slot.out_len,
                                slot.body_len,
                                slot.prefix_crc,
                                slot.body_crc,
                                slot.used_direct,
                                slot.used_stored_bypass,
                                slot.used_cascade_direct,
                                slot.saw_bfinal,
                                slot.end_bit,
                                slot.file_offset,
                                slot.expected_chunk_bytes,
                            )
                        };
                        if !ok {
                            outcome = Err(UnzippyError::runtime_entry(
                                entry_name,
                                "DEFLATE prefix marker out of bounds during resolve",
                            ));
                            sched.aborted = true;
                            sched_cv.notify_all();
                            break;
                        }
                        let chunk_bytes = out_len as u64 + body_len as u64;
                        // Wave 2 invariant: logical offset reserved at `k_tail` MUST match
                        // exact `total_written` at `k_commit`, and resolved length MUST match.
                        assert_eq!(
                            slot_file_offset, total_written,
                            "Wave 2 commit offset mismatch: slot_file_offset={slot_file_offset} != total_written={total_written}"
                        );
                        assert_eq!(
                            chunk_bytes, slot_expected_bytes,
                            "Wave 2 commit length mismatch: chunk_bytes={chunk_bytes} != expected={slot_expected_bytes}"
                        );
                        let Some(next_total) = total_written.checked_add(chunk_bytes) else {
                            outcome =
                                Err(UnzippyError::runtime_entry(entry_name, "output size overflow"));
                            sched.aborted = true;
                            sched_cv.notify_all();
                            break;
                        };
                        if next_total > uncomp_size {
                            outcome = Err(UnzippyError::runtime_entry(
                                entry_name,
                                format!(
                                    "DEFLATE stream exceeds declared uncompressed size {uncomp_size}"
                                ),
                            ));
                            sched.aborted = true;
                            sched_cv.notify_all();
                            break;
                        }
                        total_written = next_total;
                        committed_chunks += 1;
                        parallel_bytes += chunk_bytes;
                        if out_len > 0 {
                            if debug_enabled {
                                if used_direct {
                                    direct_bytes += out_len as u64;
                                } else {
                                    marker_bytes += out_len as u64;
                                }
                            }
                            running_crc = crc32_combine(running_crc, prefix_crc, out_len as u64);
                        }
                        if body_len > 0 {
                            if debug_enabled {
                                direct_bytes += body_len as u64;
                            }
                            running_crc = crc32_combine(running_crc, body_crc, body_len as u64);
                        }
                        if debug_enabled {
                            if used_stored_bypass {
                                stored_bypass_chunks += 1;
                            }
                            if used_cascade_direct {
                                cascade_chunks += 1;
                            }
                        }
                        if let Some(p) = progress
                            && chunk_bytes > 0
                        {
                            p.fetch_add(chunk_bytes, Ordering::Relaxed);
                        }

                        let has_write = !skip_write && !is_positioned && (out_len > 0 || body_len > 0);
                        if has_write {
                            drop(sched);
                            let ww_t0 = if debug_enabled {
                                Some(Instant::now())
                            } else {
                                None
                            };
                            let Ok((mut empty_out, mut empty_body)) = recycled_rx.recv() else {
                                sched = sched_mu.lock().unwrap_or_else(|e| e.into_inner());
                                sched.aborted = true;
                                sched_cv.notify_all();
                                break;
                            };
                            if let Some(t) = ww_t0 {
                                writer_wait_ms += t.elapsed().as_secs_f64() * 1000.0;
                            }
                            let wc = {
                                let mut slot = slots[k % ring_size]
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                std::mem::swap(&mut empty_out, &mut slot.out);
                                let out_off = slot.out_offset;
                                slot.out_offset = 0;
                                std::mem::swap(&mut empty_body, &mut slot.body);
                                let body_off = slot.body_offset;
                                slot.body_offset = 0;
                                WriteChunk {
                                    out: empty_out,
                                    out_off,
                                    body: empty_body,
                                    body_off,
                                    file_offset: slot_file_offset,
                                }
                            };
                            let send_err = to_writer_tx.send(wc).is_err();
                            sched = sched_mu.lock().unwrap_or_else(|e| e.into_inner());
                            if send_err {
                                sched.aborted = true;
                                sched_cv.notify_all();
                                break;
                            }
                        }

                        sched.slot_states[k % ring_size] = SlotState::Empty;
                        sched.k_commit += 1;
                        made_progress = true;

                        if is_bfinal {
                            saw_real_stream_end = true;
                            if end_bit.div_ceil(8) != comp_size as usize {
                                outcome = Err(UnzippyError::runtime_entry(
                                    entry_name,
                                    format!(
                                        "trailing compressed data: consumed {} of {comp_size} bytes",
                                        end_bit.div_ceil(8)
                                    ),
                                ));
                            }
                            sched.done = true;
                            sched_cv.notify_all();
                            break;
                        }
                    }
                    SlotState::Failed { .. } => {
                        outcome = Err(UnzippyError::runtime_entry(
                            entry_name,
                            "DEFLATE prefix marker out of bounds during resolve",
                        ));
                        sched.aborted = true;
                        sched_cv.notify_all();
                        break;
                    }
                    _ => break,
                }
            }

            if sched.done || sched.aborted {
                break;
            }

            // Wave 0.2 & 0.2b: Single-chunk verified oversize retry once `k_commit == kt`.
            // All already-decoded successor chunks (`k > kt`) stay intact in the ring!
            if let Some(kt) = pending_oversize_kt
                && sched.k_commit == kt
            {
                let start_bit = sched.splits[kt];
                let end_bit = if kt + 1 < sched.splits.len() {
                    sched.splits[kt + 1]
                } else {
                    total_comp_bits
                };
                let is_last = end_bit == total_comp_bits;
                let was_hinted = sched.hints_active;
                drop(sched);

                assert_eq!(
                    tail_out_offset, total_written,
                    "Wave 2 oversize retry offset invariant violated"
                );
                let rem_uncomp = uncomp_size.saturating_sub(total_written);
                let mut retry_write_off = total_written;
                let mut send_verified_slice = |mut slice: &[u8]| -> Result<()> {
                    while !slice.is_empty() {
                        let take = slice.len().min(max_chunk_out_bytes);
                        let ww_t0 = if debug_enabled {
                            Some(Instant::now())
                        } else {
                            None
                        };
                        let Ok((mut empty_out, mut empty_body)) = recycled_rx.recv() else {
                            return Err(UnzippyError::runtime_entry(
                                entry_name,
                                "writer channel closed during oversize chunk commit",
                            ));
                        };
                        if let Some(t) = ww_t0 {
                            writer_wait_ms += t.elapsed().as_secs_f64() * 1000.0;
                        }
                        if empty_body.capacity() > 0 {
                            empty_body = Vec::new();
                        }
                        empty_out.clear();
                        if empty_out.capacity() < take {
                            empty_out.reserve_exact(take);
                        }
                        empty_out.extend_from_slice(&slice[..take]);
                        let wc = WriteChunk {
                            out: empty_out,
                            out_off: 0,
                            body: empty_body,
                            body_off: 0,
                            file_offset: retry_write_off,
                        };
                        if is_positioned {
                            let (pq_mu, pq_cv) = &pos_queue;
                            let mut q = pq_mu.lock().unwrap_or_else(|e| e.into_inner());
                            if q.closed || q.err.is_some() {
                                drop(q);
                                let _ = recycled_tx.send((wc.out, wc.body));
                                return Err(UnzippyError::runtime_entry(
                                    entry_name,
                                    "positioned writer queue closed during oversize chunk commit",
                                ));
                            }
                            q.queue.push_back(wc);
                            pq_cv.notify_one();
                            pos_bytes_queued = pos_bytes_queued.saturating_add(take as u64);
                        } else if to_writer_tx.send(wc).is_err() {
                            return Err(UnzippyError::runtime_entry(
                                entry_name,
                                "writer channel send failed during oversize chunk commit",
                            ));
                        }
                        retry_write_off = retry_write_off
                            .checked_add(take as u64)
                            .ok_or_else(|| {
                                UnzippyError::runtime_entry(entry_name, "output offset overflow")
                            })?;
                        slice = &slice[take..];
                    }
                    Ok(())
                };

                let retry_res = if start_bit != verified_bit || end_bit <= start_bit {
                    SingleChunkOutcome::BadBoundary
                } else {
                    let start_byte = start_bit >> 3;
                    let end_byte_incl = if is_last {
                        (comp_size as usize).saturating_sub(1)
                    } else {
                        (end_bit >> 3).min((comp_size as usize).saturating_sub(1))
                    };
                    let read_len = end_byte_incl.saturating_sub(start_byte) + 1;
                    let mut fast_res: Option<SingleChunkOutcome> = None;

                    // Fast path: 1-shot `libdeflate` into the budgeted overflow reserve (<= 16 MiB).
                    if overflow_reserve_bytes > max_chunk_out_bytes && read_len <= max_comp_read {
                        let buf_need = INPLACE_HEADROOM + read_len + INPLACE_TAILROOM;
                        if overflow_comp_buf.len() < buf_need {
                            if overflow_comp_buf.capacity() < buf_need {
                                overflow_comp_buf.reserve_exact(buf_need - overflow_comp_buf.len());
                            }
                            overflow_comp_buf.resize(buf_need, 0);
                        }
                        if ordered_reader
                            .read_exact_at(
                                data_offset + start_byte as u64,
                                &mut overflow_comp_buf
                                    [INPLACE_HEADROOM..INPLACE_HEADROOM + read_len],
                            )
                            .is_ok()
                        {
                            if overflow_ld.is_none() {
                                overflow_ld = LibdeflateDecoder::new().ok();
                            }
                            if let Some(ld) = overflow_ld.as_mut() {
                                let dict = if tail_len > 0 {
                                    Some(&tail_window[..tail_len])
                                } else {
                                    None
                                };
                                match inflate_bit_range_inplace(
                                    ld,
                                    &mut overflow_tiny_scratch,
                                    &mut overflow_comp_buf,
                                    read_len,
                                    start_byte,
                                    start_bit,
                                    end_bit,
                                    is_last,
                                    dict,
                                    overflow_reserve_bytes,
                                    &mut overflow_out_buf,
                                ) {
                                    InflateRangeResult::Ok {
                                        saw_bfinal,
                                        out_offset,
                                    } => {
                                        let slice = &overflow_out_buf[out_offset..];
                                        if slice.len() as u64 > rem_uncomp {
                                            fast_res =
                                                Some(SingleChunkOutcome::OutputLimitExceeded);
                                        } else {
                                            let crc = crc32_whole(slice);
                                            update_tail_window(&mut tail_window, &mut tail_len, slice);
                                            let write_ok = if !skip_write {
                                                send_verified_slice(slice)
                                            } else {
                                                Ok(())
                                            };
                                            fast_res = Some(match write_ok {
                                                Ok(()) => SingleChunkOutcome::Ok {
                                                    saw_bfinal,
                                                    bytes: slice.len() as u64,
                                                    crc,
                                                },
                                                Err(e) => SingleChunkOutcome::IoErr(e),
                                            });
                                        }
                                        overflow_out_buf.clear();
                                    }
                                    InflateRangeResult::Failed => {
                                        fast_res = Some(SingleChunkOutcome::BadBoundary);
                                    }
                                    InflateRangeResult::ExceededMaxOut => {
                                        // Exceeded reserve too -> fall through to bounded streaming.
                                    }
                                }
                            }
                        }
                    }

                    match fast_res {
                        Some(r) => r,
                        None if skip_write => {
                            let mut local_tail = tail_window;
                            let mut local_tail_len = tail_len;
                            let r = stream_single_chunk_range(
                                &ordered_reader,
                                data_offset,
                                comp_size,
                                start_bit,
                                end_bit,
                                is_last,
                                &mut local_tail,
                                &mut local_tail_len,
                                rem_uncomp,
                                entry_name,
                                cancel,
                                |_| Ok(()),
                            );
                            if matches!(r, SingleChunkOutcome::Ok { .. }) {
                                tail_window = local_tail;
                                tail_len = local_tail_len;
                            }
                            r
                        }
                        None => {
                            // Extract mode fallback (> reserve OR read_len > max_comp_read):
                            // Pass 1 proves exact boundary & CRC in ~512 KiB BEFORE writing a byte;
                            // Pass 2 emits the proven chunk cleanly through the writer channel.
                            let mut probe_tail = tail_window;
                            let mut probe_tail_len = tail_len;
                            let probe = stream_single_chunk_range(
                                &ordered_reader,
                                data_offset,
                                comp_size,
                                start_bit,
                                end_bit,
                                is_last,
                                &mut probe_tail,
                                &mut probe_tail_len,
                                rem_uncomp,
                                entry_name,
                                cancel,
                                |_| Ok(()),
                            );
                            match probe {
                                SingleChunkOutcome::Ok { .. } => stream_single_chunk_range(
                                    &ordered_reader,
                                    data_offset,
                                    comp_size,
                                    start_bit,
                                    end_bit,
                                    is_last,
                                    &mut tail_window,
                                    &mut tail_len,
                                    rem_uncomp,
                                    entry_name,
                                    cancel,
                                    &mut send_verified_slice,
                                ),
                                other => other,
                            }
                        }
                    }
                };

                sched = sched_mu.lock().unwrap_or_else(|e| e.into_inner());
                pending_oversize_kt = None;

                match retry_res {
                    SingleChunkOutcome::Ok {
                        saw_bfinal,
                        bytes,
                        crc,
                    } => {
                        overflow_retries += 1;
                        total_written += bytes;
                        tail_out_offset = total_written;
                        running_crc = crc32_combine(running_crc, crc, bytes);
                        committed_chunks += 1;
                        parallel_bytes += bytes;
                        if debug_enabled {
                            direct_bytes += bytes;
                        }
                        if let Some(p) = progress
                            && bytes > 0
                        {
                            p.fetch_add(bytes, Ordering::Relaxed);
                        }
                        verified_bit = end_bit;
                        if was_hinted && kt > 0 {
                            hint_chunks_verified += 1;
                        }
                        if record_seek_max_bytes > 0
                            && !has_hints
                            && !saw_bfinal
                            && verified_bit > 0
                            && verified_bit < total_comp_bits
                        {
                            push_recorded_split_bounded(
                                &mut recorded_splits,
                                &mut recorded_live_bytes,
                                verified_bit as u64,
                                &tail_window[..tail_len],
                                record_seek_max_bytes,
                            );
                        }
                        sched.slot_states[kt % ring_size] = SlotState::Empty;
                        sched.k_tail += 1;
                        sched.k_commit += 1;
                        sched.known_tail_k = sched.k_tail;
                        sched.known_tail_len = tail_len;
                        if tail_len > 0 {
                            sched.known_tail[..tail_len]
                                .copy_from_slice(&tail_window[..tail_len]);
                        }
                        if was_hinted {
                            consecutive_hint_retries += 1;
                            if consecutive_hint_retries >= 4 && sched.active_worker_limit > 2 {
                                sched.active_worker_limit = (sched.active_worker_limit / 2).max(2);
                                consecutive_hint_retries = 0;
                            }
                        }
                        made_progress = true;
                        if saw_bfinal {
                            saw_real_stream_end = true;
                            if end_bit.div_ceil(8) != comp_size as usize {
                                outcome = Err(UnzippyError::runtime_entry(
                                    entry_name,
                                    format!(
                                        "trailing compressed data: consumed {} of {comp_size} bytes",
                                        end_bit.div_ceil(8)
                                    ),
                                ));
                            }
                            sched.done = true;
                            sched_cv.notify_all();
                            break;
                        }
                    }
                    SingleChunkOutcome::OutputLimitExceeded => {
                        outcome = Err(UnzippyError::runtime_entry(
                            entry_name,
                            format!("DEFLATE stream exceeds declared uncompressed size {uncomp_size}"),
                        ));
                        sched.aborted = true;
                        sched_cv.notify_all();
                        break;
                    }
                    SingleChunkOutcome::Cancelled => {
                        outcome = Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
                        sched.aborted = true;
                        sched_cv.notify_all();
                        break;
                    }
                    SingleChunkOutcome::IoErr(e) => {
                        outcome = Err(e);
                        sched.aborted = true;
                        sched_cv.notify_all();
                        break;
                    }
                    SingleChunkOutcome::BadBoundary => {
                        if was_hinted {
                            hint_rejected = true;
                            sched.hints_active = false;
                            sched.decode_gen += 1;
                            sched.stop_after_tail = true;
                            if record_seek_max_bytes > 0 && kt > 1 {
                                for h in hint_splits.iter().take(kt - 1) {
                                    push_recorded_split_bounded(
                                        &mut recorded_splits,
                                        &mut recorded_live_bytes,
                                        h.start_bit,
                                        &h.tail,
                                        record_seek_max_bytes,
                                    );
                                }
                            }
                        } else {
                            pending_recovery_overflow = false;
                            sched.recovery_at = Some(kt);
                            sched.decode_gen += 1;
                        }
                        for st in &mut sched.slot_states {
                            match *st {
                                SlotState::DecodedDirect { k: sk, .. }
                                | SlotState::DecodedMarkers { k: sk, .. }
                                | SlotState::Failed { k: sk, .. }
                                    if sk >= kt =>
                                {
                                    *st = SlotState::Empty;
                                }
                                _ => {}
                            }
                        }
                        made_progress = true;
                    }
                }
            }

            if sched.done || sched.aborted {
                break;
            }

            if sched.stop_after_tail && sched.k_commit == sched.k_tail {
                sched.done = true;
                sched_cv.notify_all();
                break;
            }
            if sched.all_splits_discovered
                && sched.k_tail >= sched.splits.len().saturating_sub(1)
                && sched.k_commit == sched.k_tail
                && sched.recovery_at.is_none()
                && sched.retry_direct_k.is_none()
                && pending_oversize_kt.is_none()
            {
                sched.done = true;
                sched_cv.notify_all();
                break;
            }

            if made_progress {
                sched_cv.notify_all();
            } else {
                sched = sched_cv
                    .wait_timeout(sched, Duration::from_millis(5))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }

        final_splits = sched.splits.len().saturating_sub(1);
        drop(sched);

        for wh in worker_handles {
            let _ = wh.join();
        }

        drop(to_writer_tx);
        if let Some(wh) = writer_handle {
            let (cb, werr) = wh
                .join()
                .unwrap_or_else(|_| panic!("parallel DEFLATE writer thread panicked"));
            fallback_writer = Some(cb);
            writer_err = werr;
        }
        if is_positioned {
            {
                let (pq_mu, pq_cv) = &pos_queue;
                let mut q = pq_mu.lock().unwrap_or_else(|e| e.into_inner());
                q.closed = true;
                pq_cv.notify_all();
            }
            for pwh in pos_writer_handles {
                if pwh.join().is_err() && writer_err.is_none() {
                    writer_err = Some(UnzippyError::runtime_entry(
                        entry_name,
                        "parallel DEFLATE positioned writer thread panicked",
                    ));
                }
            }
            let (pq_mu, _) = &pos_queue;
            if let Some(e) = pq_mu.lock().unwrap_or_else(|e| e.into_inner()).err.take()
                && writer_err.is_none()
            {
                writer_err = Some(e);
            }
        }
        drop(recycled_tx);
        drop(recycled_rx);
    });

    if let Some(e) = writer_err {
        return Err(e);
    }
    outcome?;

    if !hint_rejected && (early_fallback || (!saw_real_stream_end && total_written == 0 && parallel_bytes == 0)) {
        return Ok(ParallelDeflateOutcome::FallbackToSerial);
    }

    if is_positioned {
        let written_disk = pos_bytes_written.load(Ordering::Acquire);
        assert_eq!(
            written_disk, pos_bytes_queued,
            "Wave 2 positioned coverage mismatch: written={written_disk} != queued={pos_bytes_queued}"
        );
        assert_eq!(
            pos_bytes_queued, total_written,
            "Wave 2 positioned extent mismatch: queued={pos_bytes_queued} != total_written={total_written}"
        );
    }

    // If recovery or hint rejection stopped early, finish cleanly from `verified_bit` to real EOF.
    // On hint rejection with recording enabled (`0.2b`), scan & record fresh verified splits
    // in one pass so the stale/tampered sidecar is replaced instead of repeating rejection.
    //
    // Wave 2 mandatory recovery invariant: after ANY positioned write, sequential recovery MUST
    // emit strictly via positioned I/O (`write_all_at`) starting at exact verified `total_written`
    // (never appending at the OS file cursor, which `pwrite` leaves at 0).
    let seq_before = total_written;
    let mut seq_pos_offset = total_written;
    if !saw_real_stream_end {
        let mut seq_pos_handle = if is_positioned {
            positioned_handles.and_then(|hs| hs.first_mut())
        } else {
            None
        };
        let mut emit_fallback = |slice: &[u8]| -> Result<()> {
            if skip_write || slice.is_empty() {
                Ok(())
            } else if let Some(h) = seq_pos_handle.as_deref_mut() {
                h.write_all_at(seq_pos_offset, slice, entry_name)?;
                seq_pos_offset = seq_pos_offset
                    .checked_add(slice.len() as u64)
                    .ok_or_else(|| {
                        UnzippyError::runtime_entry(entry_name, "sequential recovery offset overflow")
                    })?;
                pos_bytes_written.fetch_add(slice.len() as u64, Ordering::Release);
                Ok(())
            } else {
                fallback_writer
                    .as_mut()
                    .expect("writer reclaimed")
                    .call_mut_chunk(slice)
            }
        };
        if hint_rejected && record_seek_max_bytes > 0 {
            let step_comp = if uncomp_size > 0 {
                TARGET_CHUNK_UNCOMP_BYTES
                    .saturating_mul(comp_size)
                    .checked_div(uncomp_size)
                    .unwrap_or(MIN_CHUNK_COMP_BYTES)
            } else {
                MIN_CHUNK_COMP_BYTES
            }
            .clamp(MIN_CHUNK_COMP_BYTES, MAX_CHUNK_COMP_BYTES);
            let mut scan_win = vec![0u8; SCAN_WINDOW_BYTES as usize];
            let mut search_byte = ((verified_bit >> 3) as u64).saturating_add(step_comp);
            let mut misses = 0usize;
            while search_byte + 64 < comp_size && misses < 4 {
                if cancel.load(Ordering::Relaxed) {
                    return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
                }
                let mut local_empty_skipped = 0usize;
                let Some(cand_bit) = find_target_split(
                    &ordered_reader,
                    data_offset,
                    comp_size,
                    search_byte,
                    step_comp as usize,
                    &mut scan_win,
                    &fixed_fast,
                    false,
                    &mut local_empty_skipped,
                ) else {
                    search_byte = search_byte.saturating_add(step_comp);
                    misses += 1;
                    continue;
                };
                if local_empty_skipped > 0 {
                    empty_stored_skipped.fetch_add(local_empty_skipped, Ordering::Relaxed);
                }
                if cand_bit <= verified_bit + min_gap_bits
                    || cand_bit + min_gap_bits >= total_comp_bits
                {
                    search_byte = ((cand_bit >> 3) as u64).saturating_add(step_comp);
                    continue;
                }
                let rem_uncomp = uncomp_size.saturating_sub(total_written);
                let mut probe_tail = tail_window;
                let mut probe_tail_len = tail_len;
                let probe = stream_single_chunk_range(
                    &ordered_reader,
                    data_offset,
                    comp_size,
                    verified_bit,
                    cand_bit,
                    false,
                    &mut probe_tail,
                    &mut probe_tail_len,
                    rem_uncomp,
                    entry_name,
                    cancel,
                    |_| Ok(()),
                );
                match probe {
                    SingleChunkOutcome::Ok { bytes, crc, .. } => {
                        if !skip_write {
                            let res2 = stream_single_chunk_range(
                                &ordered_reader,
                                data_offset,
                                comp_size,
                                verified_bit,
                                cand_bit,
                                false,
                                &mut tail_window,
                                &mut tail_len,
                                rem_uncomp,
                                entry_name,
                                cancel,
                                &mut emit_fallback,
                            );
                            match res2 {
                                SingleChunkOutcome::Ok { .. } => {}
                                SingleChunkOutcome::IoErr(e) => return Err(e),
                                SingleChunkOutcome::Cancelled => {
                                    return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
                                }
                                _ => break,
                            }
                        } else {
                            tail_window = probe_tail;
                            tail_len = probe_tail_len;
                        }
                        total_written += bytes;
                        running_crc = crc32_combine(running_crc, crc, bytes);
                        if let Some(p) = progress
                            && bytes > 0
                        {
                            p.fetch_add(bytes, Ordering::Relaxed);
                        }
                        verified_bit = cand_bit;
                        push_recorded_split_bounded(
                            &mut recorded_splits,
                            &mut recorded_live_bytes,
                            verified_bit as u64,
                            &tail_window[..tail_len],
                            record_seek_max_bytes,
                        );
                        search_byte = ((verified_bit >> 3) as u64).saturating_add(step_comp);
                        misses = 0;
                    }
                    SingleChunkOutcome::OutputLimitExceeded => {
                        return Err(UnzippyError::runtime_entry(
                            entry_name,
                            format!("DEFLATE stream exceeds declared uncompressed size {uncomp_size}"),
                        ));
                    }
                    SingleChunkOutcome::Cancelled => {
                        return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
                    }
                    SingleChunkOutcome::IoErr(e) => return Err(e),
                    SingleChunkOutcome::BadBoundary => {
                        search_byte = ((cand_bit >> 3) as u64).saturating_add(step_comp);
                        misses += 1;
                    }
                }
            }
        }
        stream_sequential_to_eof(
            &ordered_reader,
            data_offset,
            comp_size,
            verified_bit,
            &mut tail_window,
            &mut tail_len,
            &mut running_crc,
            &mut total_written,
            uncomp_size,
            entry_name,
            cancel,
            progress,
            &mut emit_fallback,
        )?;
    }
    let seq_bytes = total_written.saturating_sub(seq_before);
    let pos_written_total = pos_bytes_written.load(Ordering::Acquire);
    if is_positioned && !skip_write {
        assert_eq!(
            pos_written_total, total_written,
            "Wave 2 final positioned coverage mismatch: written={pos_written_total} != total={total_written}"
        );
    }

    if debug_enabled {
        let mib = 1024.0 * 1024.0;
        let wall_ms = entry_t0.elapsed().as_secs_f64() * 1000.0;
        eprint!("\r\x1b[K");
        eprintln!(
            "par_deflate: profile={} targets={} splits={} ring={} workers={} pos_writers={} recoveries={} rec_overflow={} rec_false_split={} overflow_retries={} empty_stored_skipped={} cascade={} stored_bypass={} hints_ok={} hint_rejected={} par_mib={:.1} seq_mib={:.1} pos_mib={:.1} max_chunk_mib={:.1} wall_ms={:.1} find_cpu_ms={:.1} decode_cpu_ms={:.1} resolve_cpu_ms={:.1} writer_wait_ms={:.1} marker_mib={:.1} direct_mib={:.1}",
            stream_profile.as_str(),
            num_targets_total,
            final_splits,
            ring_size,
            wave_workers,
            pos_writers,
            recoveries,
            recoveries_overflow,
            recoveries_false_split,
            overflow_retries,
            empty_stored_skipped.load(Ordering::Relaxed),
            cascade_chunks,
            stored_bypass_chunks,
            hint_chunks_verified,
            hint_rejected,
            parallel_bytes as f64 / mib,
            seq_bytes as f64 / mib,
            pos_written_total as f64 / mib,
            max_chunk_out_bytes as f64 / mib,
            wall_ms,
            find_cpu_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0,
            decode_cpu_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0,
            resolve_cpu_ns.load(Ordering::Relaxed) as f64 / 1_000_000.0,
            writer_wait_ms,
            marker_bytes as f64 / mib,
            direct_bytes as f64 / mib,
        );
    }

    if total_written != uncomp_size {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("decompressed size mismatch: got {total_written}, expected {uncomp_size}"),
        ));
    }
    if running_crc != expected_crc {
        return Err(UnzippyError::runtime_entry(
            entry_name,
            format!("CRC-32 mismatch: got {running_crc:#010x}, expected {expected_crc:#010x}"),
        ));
    }
    Ok(ParallelDeflateOutcome::Completed {
        workers_used: if committed_chunks >= 2 {
            (wave_workers + pos_writers).min(workers)
        } else {
            1
        },
        recorded_splits: if record_seek_max_bytes > 0
            && (!has_hints || hint_rejected)
            && !recorded_splits.is_empty()
        {
            Some(recorded_splits)
        } else {
            None
        },
        hint_chunks_verified,
        hint_rejected,
    })
}

trait ChunkSink {
    fn call_mut_chunk(&mut self, slice: &[u8]) -> Result<()>;
}

impl<F: FnMut(&[u8]) -> Result<()>> ChunkSink for F {
    #[inline]
    fn call_mut_chunk(&mut self, slice: &[u8]) -> Result<()> {
        (self)(slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn align_prefix_and_sentinel_all_64_bit_offsets() {
        let payload: Vec<u8> = (0..8192).map(|i| ((i * 31 + (i >> 3)) % 251) as u8).collect();
        let mut comp = vec![0u8; payload.len() + 256];
        let mut c = flate2::Compress::new(flate2::Compression::default(), false);
        c.compress(&payload, &mut comp, flate2::FlushCompress::Finish)
            .unwrap();
        comp.truncate(c.total_out() as usize);

        let dict = [0xABu8; WINDOW_SIZE];
        let total_bits = comp.len() * 8;
        let real_end_bit = match decode_chunk_markers_fast(
            &comp,
            0,
            total_bits,
            true,
            payload.len() + 16,
            false,
            &mut Vec::new(),
            &mut 0u16,
            &fixed_fast_tables(),
        ) {
            MarkerStep::ReachedEnd {
                saw_bfinal: true,
                end_bit,
            } => end_bit,
            _ => panic!("failed to find exact DEFLATE end bit"),
        };
        let mut ld = LibdeflateDecoder::new().unwrap();
        let mut in_scratch = Vec::new();

        for start_off in 0..8usize {
            for end_off in 0..8usize {
                let total_shifted_bits = start_off + total_bits + end_off;
                let mut shifted = vec![0u8; total_shifted_bits.div_ceil(8) + 2];
                for bit_i in 0..real_end_bit {
                    let v = (comp[bit_i >> 3] >> (bit_i & 7)) & 1;
                    let dst = start_off + bit_i;
                    shifted[dst >> 3] |= v << (dst & 7);
                }
                let mut inf = Inflate::new(false, 15);
                inf.set_dictionary(&dict).unwrap();
                let (align, align_len) = build_align_prefix(start_off as u8, shifted[0]);
                let mut out = vec![0u8; payload.len() + 64];
                let mut written = 0usize;
                if align_len > 0 {
                    let st = inf
                        .decompress(&align[..align_len], &mut out[written..], InflateFlush::NoFlush)
                        .unwrap();
                    assert_eq!(st, Status::Ok);
                    written = inf.total_out() as usize;
                    assert_eq!(written, 0);
                }
                let mid_start = if start_off == 0 { 0 } else { 1 };
                let st = inf
                    .decompress(&shifted[mid_start..], &mut out[written..], InflateFlush::Finish)
                    .unwrap();
                assert_eq!(st, Status::StreamEnd, "failed for ({start_off}, {end_off})");
                written = inf.total_out() as usize;
                assert_eq!(&out[..written], payload.as_slice());

                // Verify `libdeflate` zero-copy in-place `inflate_bit_range_inplace` with None, 100B, and 32KiB dicts.
                let exact_len = (start_off + real_end_bit).div_ceil(8);
                for dopt in [None, Some(&dict[..100]), Some(&dict[..])] {
                    let mut cbuf = vec![0u8; INPLACE_HEADROOM + exact_len + INPLACE_TAILROOM];
                    cbuf[INPLACE_HEADROOM..INPLACE_HEADROOM + exact_len]
                        .copy_from_slice(&shifted[..exact_len]);
                    let mut lout = Vec::new();
                    let res = inflate_bit_range_inplace(
                        &mut ld,
                        &mut in_scratch,
                        &mut cbuf,
                        exact_len,
                        0,
                        start_off,
                        start_off + real_end_bit,
                        true,
                        dopt,
                        payload.len(),
                        &mut lout,
                    );
                    let expected_off = dopt.map_or(0, |d| d.len());
                    assert_eq!(
                        res,
                        InflateRangeResult::Ok {
                            saw_bfinal: true,
                            out_offset: expected_off
                        },
                        "libdeflate failed for ({start_off}, {end_off}, dlen={expected_off})"
                    );
                    assert_eq!(&lout[expected_off..], payload.as_slice());
                }
            }
        }

        // Verify `ExceededMaxOut` and trailing-byte rejection on `libdeflate` `inflate_bit_range_inplace`.
        let mut lout = Vec::new();
        let mut cbuf = vec![0u8; INPLACE_HEADROOM + comp.len() + INPLACE_TAILROOM];
        cbuf[INPLACE_HEADROOM..INPLACE_HEADROOM + comp.len()].copy_from_slice(&comp);
        assert_eq!(
            inflate_bit_range_inplace(
                &mut ld,
                &mut in_scratch,
                &mut cbuf,
                comp.len(),
                0,
                0,
                total_bits,
                true,
                Some(&dict[..]),
                payload.len() - 1,
                &mut lout,
            ),
            InflateRangeResult::ExceededMaxOut
        );
        let mut comp_trail = comp.clone();
        comp_trail.push(0x00);
        let mut cbuf_trail = vec![0u8; INPLACE_HEADROOM + comp_trail.len() + INPLACE_TAILROOM];
        cbuf_trail[INPLACE_HEADROOM..INPLACE_HEADROOM + comp_trail.len()]
            .copy_from_slice(&comp_trail);
        assert_eq!(
            inflate_bit_range_inplace(
                &mut ld,
                &mut in_scratch,
                &mut cbuf_trail,
                comp_trail.len(),
                0,
                0,
                comp_trail.len() * 8,
                true,
                Some(&dict[..]),
                payload.len(),
                &mut lout,
            ),
            InflateRangeResult::Failed
        );

        let msg = b"hello world from sentinel test!!";
        for start_off in 0..8usize {
            let mut raw = vec![0u8; msg.len() + 16];
            let mut pos = start_off + 3;
            while (pos & 7) != 0 {
                pos += 1;
            }
            let len_byte = pos >> 3;
            let len = msg.len() as u16;
            raw[len_byte..len_byte + 2].copy_from_slice(&len.to_le_bytes());
            raw[len_byte + 2..len_byte + 4].copy_from_slice(&(!len).to_le_bytes());
            raw[len_byte + 4..len_byte + 4 + msg.len()].copy_from_slice(msg);
            let stored_end_bit = (len_byte + 4 + msg.len()) * 8;
            for end_off in 0..8usize {
                if end_off == 0 {
                    let mut cbuf = vec![0u8; INPLACE_HEADROOM + raw.len() + INPLACE_TAILROOM];
                    cbuf[INPLACE_HEADROOM..INPLACE_HEADROOM + raw.len()].copy_from_slice(&raw);
                    let mut out = Vec::new();
                    let saw = inflate_bit_range_inplace(
                        &mut ld,
                        &mut in_scratch,
                        &mut cbuf,
                        raw.len(),
                        0,
                        start_off,
                        stored_end_bit,
                        false,
                        Some(&dict[..]),
                        1024,
                        &mut out,
                    );
                    assert_eq!(
                        saw,
                        InflateRangeResult::Ok {
                            saw_bfinal: false,
                            out_offset: WINDOW_SIZE
                        }
                    );
                    assert_eq!(&out[WINDOW_SIZE..], msg.as_slice());
                } else {
                    let mut inf = Inflate::new(false, 15);
                    inf.set_dictionary(&dict).unwrap();
                    let mut sw = SmallBitWriter::new();
                    sw.write_bits(0, end_off as u8);
                    write_sentinel_bits(&mut sw);
                    let slen = sw.bit_pos.div_ceil(8);
                    let (pre, pre_len) = build_align_prefix(end_off as u8, sw.buf[0]);
                    let mut tmp = [0u8; 64];
                    if pre_len > 0 {
                        assert_eq!(
                            inf.decompress(&pre[..pre_len], &mut tmp, InflateFlush::NoFlush)
                                .unwrap(),
                            Status::Ok
                        );
                    }
                    let st = inf
                        .decompress(&sw.buf[1..slen], &mut tmp, InflateFlush::Finish)
                        .unwrap();
                    assert_eq!(st, Status::StreamEnd);
                    assert_eq!(&tmp[..inf.total_out() as usize], SENTINEL.as_slice());
                }
            }
        }
    }

    #[test]
    fn tail_window_left_aligned_and_wraps_cleanly() {
        let mut tail = [0xFFu8; WINDOW_SIZE];
        let mut tail_len = 0usize;

        let part1: Vec<u8> = (0..100).map(|i| i as u8).collect();
        let part2: Vec<u8> = (0..200).map(|i| (100 + i) as u8).collect();
        update_tail_window(&mut tail, &mut tail_len, &part1);
        assert_eq!(tail_len, 100);
        assert_eq!(&tail[..tail_len], part1.as_slice());

        update_tail_window(&mut tail, &mut tail_len, &part2);
        assert_eq!(tail_len, 300);
        assert_eq!(&tail[..100], part1.as_slice());
        assert_eq!(&tail[100..300], part2.as_slice());

        let part3: Vec<u8> = (0..32_700).map(|i| (i % 251) as u8).collect();
        update_tail_window(&mut tail, &mut tail_len, &part3);
        assert_eq!(tail_len, WINDOW_SIZE);
        assert_eq!(&tail[..68], &part2[132..200]);
        assert_eq!(&tail[68..], part3.as_slice());
        assert_eq!(tail[tail_len - 1], part3[part3.len() - 1]);
    }

    #[test]
    fn find_candidate_stored_block_returns_exact_byte_aligned_boundary() {
        let fixed = fixed_fast_tables();
        let stored_payload: Vec<u8> = (0..4096).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
        let tail_payload: Vec<u8> = (0..12_000).map(|i| ((i * 31 + (i >> 4)) & 0xFF) as u8).collect();
        let mut tail_comp = vec![0u8; tail_payload.len() + 256];
        let mut c = flate2::Compress::new(flate2::Compression::default(), false);
        c.compress(&tail_payload, &mut tail_comp, flate2::FlushCompress::Finish)
            .unwrap();
        tail_comp.truncate(c.total_out() as usize);

        // Construct synthetic Stored blocks followed by two non-final Stored blocks (>= 4096 symbols)
        // so `verify_block_chain` succeeds deterministically across pad bits `1..=5`.
        let mut raw_stream = Vec::new();
        for pad in 1..=5u8 {
            raw_stream.clear();
            // Byte 0: non-zero low pad bits, then `BFINAL=0, BTYPE=00` (3 zero bits).
            let mut bw = SmallBitWriter::new();
            bw.write_bits((1u32 << pad) - 1, pad); // low `pad` bits = 1
            bw.write_bits(0, 3); // BFINAL=0, BTYPE=00
            raw_stream.push(bw.buf[0]);
            let len = stored_payload.len() as u16;
            raw_stream.extend_from_slice(&len.to_le_bytes());
            raw_stream.extend_from_slice(&(!len).to_le_bytes());
            raw_stream.extend_from_slice(&stored_payload);
            let expected_next_bit = raw_stream.len() * 8;

            // Append two non-final Stored blocks (>= 4096 symbols total) right at `expected_next_bit`.
            for _ in 0..2 {
                raw_stream.push(0x00); // BFINAL=0, BTYPE=00
                let blen: u16 = 4096;
                raw_stream.extend_from_slice(&blen.to_le_bytes());
                raw_stream.extend_from_slice(&(!blen).to_le_bytes());
                raw_stream.extend_from_slice(&tail_payload[..4096]);
            }
            raw_stream.extend_from_slice(&tail_comp);

            let mut skipped = 0usize;
            let got = find_candidate_block_start(
                &raw_stream,
                (expected_next_bit / 8).min(raw_stream.len()) * 8,
                raw_stream.len() * 8,
                &fixed,
                false,
                &mut skipped,
            );
            assert_eq!(
                got,
                Some(expected_next_bit),
                "pad={pad} should resolve to exact byte-aligned end of Stored block"
            );
        }
    }

    #[test]
    fn decode_chunk_markers_tracks_max_win_dist_beyond_tail() {
        let fixed = fixed_fast_tables();
        // Build a Fixed-Huffman non-final block emitting:
        // 1) a back-reference with length=3, distance=500 (cur_len=0 -> unresolved win_dist=500)
        // 2) >32 KiB of literal bytes so tail_u16 is completely marker-free while prefix[0]
        //    retains the out-of-range marker (win_dist = 500).
        struct VecBitWriter {
            buf: Vec<u8>,
            acc: u64,
            bits: u32,
        }
        impl VecBitWriter {
            fn write(&mut self, val: u32, len: u8) {
                self.acc |= (val as u64) << self.bits;
                self.bits += len as u32;
                while self.bits >= 8 {
                    self.buf.push(self.acc as u8);
                    self.acc >>= 8;
                    self.bits -= 8;
                }
            }
            fn write_msb(&mut self, code: u32, len: u8) {
                self.write(code.reverse_bits() >> (32 - len), len);
            }
            fn finish(mut self) -> (Vec<u8>, usize) {
                let total_bits = self.buf.len() * 8 + self.bits as usize;
                if self.bits > 0 {
                    self.buf.push(self.acc as u8);
                }
                (self.buf, total_bits)
            }
        }
        let mut vw = VecBitWriter {
            buf: Vec::new(),
            acc: 0,
            bits: 0,
        };
        vw.write(0b010, 3); // BFINAL=0, BTYPE=01 (Fixed)
        vw.write_msb(257 - 256, 7); // length=3
        vw.write_msb(17, 5); // dsym=17 (base 385, extra_bits=7)
        vw.write(500 - 385, 7); // distance=500
        for i in 0..(WINDOW_SIZE + 64) {
            let b = (i & 0x7F) as u32; // <= 127 -> 8-bit fixed code
            vw.write_msb(0b0011_0000 + b, 8);
        }
        vw.write_msb(0, 7); // EOB (sym 256)
        let (comp, stop_bit) = vw.finish();

        let mut prefix = Vec::new();
        let mut max_win_dist = 0u16;
        let step = decode_chunk_markers_fast(
            &comp,
            0,
            stop_bit,
            false,
            WINDOW_SIZE + 256,
            false,
            &mut prefix,
            &mut max_win_dist,
            &fixed,
        );
        assert!(matches!(step, MarkerStep::ReachedEnd { .. }));
        assert_eq!(max_win_dist, 500);
        // Trailing 32 KiB tail has zero unresolved markers (all < MARKER_BIT),
        // proving Phase 2 MUST check `max_win_dist > tail_len` separately!
        let tail = &prefix[prefix.len() - WINDOW_SIZE..];
        assert!(tail.iter().all(|&s| s < MARKER_BIT));
    }

    #[test]
    fn fast_decoder_and_lut_resolve_match_zlib_rs() {
        struct VecBitWriter {
            buf: Vec<u8>,
            acc: u64,
            bits: u32,
        }
        impl VecBitWriter {
            fn write(&mut self, val: u32, len: u8) {
                self.acc |= (val as u64) << self.bits;
                self.bits += len as u32;
                while self.bits >= 8 {
                    self.buf.push(self.acc as u8);
                    self.acc >>= 8;
                    self.bits -= 8;
                }
            }
            fn write_msb(&mut self, code: u32, len: u8) {
                self.write(code.reverse_bits() >> (32 - len), len);
            }
            fn write_lit(&mut self, b: u8) {
                assert!(b <= 143);
                self.write_msb(0b0011_0000 + b as u32, 8);
            }
            fn write_match(&mut self, length: usize, distance: usize) {
                let li = LEN_BASE
                    .iter()
                    .rposition(|&base| base as usize <= length)
                    .unwrap();
                let lsym = 257 + li;
                if lsym <= 279 {
                    self.write_msb((lsym - 256) as u32, 7);
                } else {
                    self.write_msb(0b1100_0000 + (lsym - 280) as u32, 8);
                }
                if LEN_EXTRA[li] > 0 {
                    self.write((length - LEN_BASE[li] as usize) as u32, LEN_EXTRA[li]);
                }
                let di = DIST_BASE
                    .iter()
                    .rposition(|&base| base as usize <= distance)
                    .unwrap();
                self.write_msb(di as u32, 5);
                if DIST_EXTRA[di] > 0 {
                    self.write((distance - DIST_BASE[di] as usize) as u32, DIST_EXTRA[di]);
                }
            }
            fn finish(mut self) -> (Vec<u8>, usize) {
                let total_bits = self.buf.len() * 8 + self.bits as usize;
                if self.bits > 0 {
                    self.buf.push(self.acc as u8);
                }
                (self.buf, total_bits)
            }
        }

        let fixed_fast = fixed_fast_tables();
        let dict: Vec<u8> = (0..WINDOW_SIZE).map(|i| ((i * 73 + 11) % 127) as u8).collect();
        let mut vw = VecBitWriter {
            buf: Vec::new(),
            acc: 0,
            bits: 0,
        };
        vw.write(0b011, 3); // BFINAL=1, BTYPE=01 (Fixed)
        vw.write_lit(b'A');
        vw.write_lit(b'B');
        vw.write_lit(b'C');
        vw.write_match(18, 5); // cross-chunk distance > cur_len && rem > cur_len
        vw.write_match(9, 1);
        vw.write_match(11, 2);
        vw.write_match(13, 3);
        vw.write_match(25, 7);
        vw.write_match(100, 31);
        vw.write_match(40, 120);
        // Emit > 40 KiB of literals so `resolve_u16_lut_crc_tiled` crosses multiple 32 KiB tiles
        // and the interior `refill_full` 2-literal unroll runs extensively.
        for i in 0..42_000usize {
            vw.write_lit(b' ' + (i % 90) as u8);
        }
        vw.write_msb(0, 7);
        let (comp, stop_bit) = vw.finish();

        let mut inf = Inflate::new(false, 15);
        inf.set_dictionary(&dict).unwrap();
        let mut expected = vec![0u8; 48_000];
        let st = inf
            .decompress(&comp, &mut expected, InflateFlush::Finish)
            .unwrap();
        assert_eq!(st, Status::StreamEnd);
        expected.truncate(inf.total_out() as usize);
        let expected_crc = crc32_whole(&expected);

        let mut prefix = Vec::new();
        let mut max_wd = 0u16;
        let step = decode_chunk_markers_fast(
            &comp,
            0,
            stop_bit,
            true,
            48_000,
            false,
            &mut prefix,
            &mut max_wd,
            &fixed_fast,
        );
        assert!(matches!(
            step,
            MarkerStep::ReachedEnd {
                saw_bfinal: true,
                ..
            }
        ));
        assert!(max_wd as usize <= dict.len());

        let mut lut_box = vec![0u8; LUT_LEN].into_boxed_slice();
        for (i, slot) in lut_box[..256].iter_mut().enumerate() {
            *slot = i as u8;
        }
        let lut: &mut [u8; LUT_LEN] = (&mut *lut_box).try_into().unwrap();
        let mw = max_wd as usize;
        for (d, &b) in lut[0x8000..0x8000 + mw]
            .iter_mut()
            .zip(dict[dict.len() - mw..].iter().rev())
        {
            *d = b;
        }

        let mut resolved = Vec::new();
        let resolved_crc = resolve_u16_lut_into_vec_crc(&prefix, &mut resolved, lut, max_wd != 0);
        assert_eq!(resolved, expected);
        assert_eq!(resolved_crc, expected_crc);
        assert_eq!(crc32_whole(&resolved), expected_crc);
        assert_eq!(resolve_u16_lut_crc_tiled(&prefix, lut), expected_crc);
    }

    #[test]
    fn stored_start_independent_detection() {
        let append_stored = |dst: &mut Vec<u8>, bfinal: bool, payload: &[u8]| {
            assert!(payload.len() <= u16::MAX as usize);
            dst.push(if bfinal { 0x01 } else { 0x00 });
            let len = payload.len() as u16;
            dst.extend_from_slice(&len.to_le_bytes());
            dst.extend_from_slice(&(!len).to_le_bytes());
            dst.extend_from_slice(payload);
        };

        // >= 32 KiB Stored prefix followed by a non-Stored block header (BTYPE=01) -> true.
        let mut s = Vec::new();
        append_stored(&mut s, false, &vec![0x42u8; WINDOW_SIZE]);
        s.push(0b011); // BFINAL=1, BTYPE=01
        assert!(is_stored_start_independent(&s, 0, s.len() * 8, true));
        assert!(is_stored_start_independent(&s, 0, (s.len() - 1) * 8, false));

        // Short Stored-only final chunks (1, 16_000, 32_767 bytes) -> true.
        for n in [1usize, 16_000, 32_767] {
            let mut b = Vec::new();
            append_stored(&mut b, true, &vec![0x17u8; n]);
            assert!(is_stored_start_independent(&b, 0, b.len() * 8, true));
            // Premature BFINAL=1 on non-last chunk -> false.
            assert!(!is_stored_start_independent(&b, 0, b.len() * 8, false));
        }

        // < 32 KiB Stored followed by Huffman block -> false.
        let mut short_then_huff = Vec::new();
        append_stored(&mut short_then_huff, false, &vec![0x11u8; WINDOW_SIZE - 1]);
        short_then_huff.push(0b010); // BFINAL=0, BTYPE=01
        assert!(!is_stored_start_independent(
            &short_then_huff,
            0,
            short_then_huff.len() * 8,
            false
        ));

        // Corrupt LEN ^ NLEN -> false.
        let mut bad = Vec::new();
        bad.push(0x00);
        bad.extend_from_slice(&10u16.to_le_bytes());
        bad.extend_from_slice(&0x1234u16.to_le_bytes());
        bad.extend_from_slice(&[0u8; 10]);
        assert!(!is_stored_start_independent(&bad, 0, bad.len() * 8, false));
    }

    #[test]
    fn parallel_deflate_mixed_direct_and_short_trailing_chunks() {
        let append_stored = |comp: &mut Vec<u8>, plain: &mut Vec<u8>, bfinal: bool, data: &[u8]| {
            let mut off = 0usize;
            while off < data.len() {
                let take = (data.len() - off).min(32 * 1024);
                let is_end = bfinal && off + take == data.len();
                comp.push(if is_end { 0x01 } else { 0x00 });
                let len = take as u16;
                comp.extend_from_slice(&len.to_le_bytes());
                comp.extend_from_slice(&(!len).to_le_bytes());
                comp.extend_from_slice(&data[off..off + take]);
                plain.extend_from_slice(&data[off..off + take]);
                off += take;
            }
        };

        for trailing_len in [1usize, 16_000, 32_767] {
            let mut comp = Vec::new();
            let mut plain = Vec::new();

            // 3 x 4 MiB Stored segments (>= 12 MiB -> num_targets = 3) with a short
            // trailing final Stored block of `trailing_len` bytes.
            for seg in 0..3u8 {
                let block: Vec<u8> = (0..4 * 1024 * 1024)
                    .map(|i| ((i * 73 + seg as usize * 31 + (i >> 5)) & 0xFF) as u8)
                    .collect();
                append_stored(&mut comp, &mut plain, false, &block);
            }
            let tail: Vec<u8> = (0..trailing_len)
                .map(|i| ((i * 19 + 7) & 0xFF) as u8)
                .collect();
            append_stored(&mut comp, &mut plain, true, &tail);

            let expected_crc = crc32_whole(&plain);
            let tmp_path = std::env::temp_dir().join(format!(
                "unzippy_m25_mixed_{}_{}.bin",
                std::process::id(),
                trailing_len
            ));
            std::fs::write(&tmp_path, &comp).unwrap();
            let archive = ArchiveFile::open(&tmp_path).unwrap();

            for skip_write in [true, false] {
                let cancel = AtomicBool::new(false);
                let mut got = Vec::new();
                let res = decode_deflate_parallel(
                    &archive,
                    0,
                    comp.len() as u64,
                    plain.len() as u64,
                    expected_crc,
                    4,
                    96 * 1024 * 1024,
                    skip_write,
                    None,
                    0,
                    "mixed.bin",
                    &cancel,
                    None,
                    |chunk| {
                        got.extend_from_slice(chunk);
                        Ok(())
                    },
                )
                .unwrap();
                assert!(
                    matches!(res, ParallelDeflateOutcome::Completed { .. }),
                    "trailing_len={trailing_len} skip_write={skip_write} res={res:?}"
                );
                if !skip_write {
                    assert_eq!(got.len(), plain.len());
                    assert_eq!(crc32_whole(&got), expected_crc);
                    assert_eq!(got, plain);
                }
            }
            drop(archive);
            let _ = std::fs::remove_file(&tmp_path);
        }
    }

    #[test]
    fn parallel_deflate_cancellation_wakes_immediately() {
        let mut comp = Vec::new();
        for seg in 0..3u8 {
            let block: Vec<u8> = (0..4 * 1024 * 1024)
                .map(|i| ((i * 53 + seg as usize * 17) & 0xFF) as u8)
                .collect();
            let mut off = 0usize;
            while off < block.len() {
                let take = (block.len() - off).min(32 * 1024);
                let is_end = seg == 2 && off + take == block.len();
                comp.push(if is_end { 0x01 } else { 0x00 });
                let len = take as u16;
                comp.extend_from_slice(&len.to_le_bytes());
                comp.extend_from_slice(&(!len).to_le_bytes());
                comp.extend_from_slice(&block[off..off + take]);
                off += take;
            }
        }
        let tmp_path = std::env::temp_dir().join(format!(
            "unzippy_m25_cancel_{}.bin",
            std::process::id()
        ));
        std::fs::write(&tmp_path, &comp).unwrap();
        let archive = ArchiveFile::open(&tmp_path).unwrap();

        let cancel = AtomicBool::new(true);
        let t0 = Instant::now();
        let err = decode_deflate_parallel(
            &archive,
            0,
            comp.len() as u64,
            12 * 1024 * 1024,
            0,
            4,
            96 * 1024 * 1024,
            true,
            None,
            0,
            "cancel.bin",
            &cancel,
            None,
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert!(err.to_string().contains("cancelled"), "got err: {err}");

        drop(archive);
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn m23_high_ratio_granted_cap_boundary() {
        let mib = 1024 * 1024usize;
        // 34.35x at 10.42 MiB (single-huge on 16 threads / 500 MiB pool) -> fits!
        assert!(high_ratio_fits_granted_cap(
            62_526_000,
            2_147_483_648,
            524_288_000 / 48
        ));
        // Exact 64x boundary at 16 MiB cap -> fits; 65x -> rejected; 100x -> rejected!
        assert!(high_ratio_fits_granted_cap(40 * 1024 * 1024, 64 * 40 * 1024 * 1024, 16 * mib));
        assert!(!high_ratio_fits_granted_cap(40 * 1024 * 1024, 65 * 40 * 1024 * 1024, 16 * mib));
        assert!(!high_ratio_fits_granted_cap(
            40 * 1024 * 1024,
            100 * 40 * 1024 * 1024,
            16 * mib
        ));
        // Single byte above exact 64x boundary at 16 MiB cap -> rejected!
        assert!(!high_ratio_fits_granted_cap(128 * 1024, 64 * 128 * 1024 + 1, 16 * mib));
    }

    #[test]
    fn cl_table_build_and_decode() {
        // Multi-symbol canonical lengths: sym 0 -> len 1 (0), sym 1 -> len 2 (10), sym 2 -> len 2 (11).
        let mut lens = [0u8; 19];
        lens[0] = 1;
        lens[1] = 2;
        lens[2] = 2;
        let tbl = ClTable::build(&lens).expect("valid cl table");
        // LSB-first bits: 0 (sym 0), 01 (MSB 10 -> sym 1), 11 (MSB 11 -> sym 2).
        let data = [0b001_1010_u8, 0x00];
        let mut br = FastBitReader::new(&data, 0, 16);
        assert_eq!(tbl.decode(&mut br), Some(0));
        assert_eq!(tbl.decode(&mut br), Some(1));
        assert_eq!(tbl.decode(&mut br), Some(2));

        // Single-code table allowed (sym 16 -> len 1).
        let mut single = [0u8; 19];
        single[16] = 1;
        let stbl = ClTable::build(&single).expect("single-code cl table");
        let z = [0u8; 2];
        let mut br2 = FastBitReader::new(&z, 0, 16);
        assert_eq!(stbl.decode(&mut br2), Some(16));

        // Reject empty, >7 bit length, oversubscribed, and incomplete (>1 symbol).
        assert!(ClTable::build(&[0u8; 19]).is_none());
        let mut too_long = [0u8; 19];
        too_long[0] = 8;
        assert!(ClTable::build(&too_long).is_none());
        let mut oversub = [0u8; 19];
        oversub[0] = 1;
        oversub[1] = 1;
        oversub[2] = 1;
        assert!(ClTable::build(&oversub).is_none());
        let mut incomplete = [0u8; 19];
        incomplete[0] = 2;
        incomplete[1] = 2;
        assert!(ClTable::build(&incomplete).is_none());
    }

    #[test]
    fn verify_block_chain_fast_accepts_stored_dynamic_and_rejects_noise() {
        let fixed = fixed_fast_tables();

        // 1) Two consecutive valid Stored blocks (>= 4096 bytes) -> accepted.
        let mut stored_stream = Vec::new();
        for _ in 0..2 {
            stored_stream.push(0x00); // BFINAL=0, BTYPE=00
            let len: u16 = 2500;
            stored_stream.extend_from_slice(&len.to_le_bytes());
            stored_stream.extend_from_slice(&(!len).to_le_bytes());
            stored_stream.resize(stored_stream.len() + len as usize, 0x42);
        }
        let mut skipped = 0usize;
        assert!(verify_block_chain_fast(
            &stored_stream,
            0,
            stored_stream.len() * 8,
            None,
            &fixed,
            &mut skipped
        ));

        // 2) Single non-final Dynamic Huffman block emitting >= 32 KiB -> accepted immediately.
        let payload: Vec<u8> = (0..(WINDOW_SIZE + 8192))
            .map(|i| ((i * 37 + (i >> 5)) & 0xFF) as u8)
            .collect();
        let mut dyn_comp = vec![0u8; payload.len() + 256];
        let mut c = flate2::Compress::new(flate2::Compression::new(6), false);
        c.compress(&payload, &mut dyn_comp, flate2::FlushCompress::Sync)
            .unwrap();
        dyn_comp.truncate(c.total_out() as usize);
        let mut br = FastBitReader::new(&dyn_comp, 0, dyn_comp.len() * 8);
        assert_eq!(br.read_bits(1), Some(0)); // BFINAL=0
        assert_eq!(br.read_bits(2), Some(2)); // BTYPE=10 (Dynamic)
        let (ll, dist) = parse_dynamic_fast_tables(&mut br).expect("valid dynamic block");
        assert!(verify_block_chain_fast(
            &dyn_comp,
            0,
            dyn_comp.len() * 8,
            Some((&ll, &dist, br)),
            &fixed,
            &mut skipped
        ));

        // 3) Pseudo-random noise -> rejected.
        let noise: Vec<u8> = (0..4096)
            .map(|i| ((i * 1103515245usize + 12345) >> 16) as u8)
            .collect();
        assert!(!verify_block_chain_fast(
            &noise,
            0,
            noise.len() * 8,
            None,
            &fixed,
            &mut skipped
        ));
    }

    #[test]
    fn probe_stream_profile_classifies_dynamic_vs_stored() {
        let fixed = fixed_fast_tables();
        let tmp_dir = std::env::temp_dir();

        // Low-ratio (< 1.5x) immediately returns StoredDominated without reading.
        let stored_path = tmp_dir.join(format!("unzippy_probe_stored_{}.bin", std::process::id()));
        let mut stored_buf = vec![0u8; 256 * 1024];
        for off in [0usize, 64 * 1024] {
            stored_buf[off] = 0x00;
            let len: u16 = 32768;
            stored_buf[off + 1..off + 3].copy_from_slice(&len.to_le_bytes());
            stored_buf[off + 3..off + 5].copy_from_slice(&(!len).to_le_bytes());
        }
        std::fs::write(&stored_path, &stored_buf).unwrap();
        let arc_s = ArchiveFile::open(&stored_path).unwrap();
        let rdr_s = arc_s.open_worker_handle().unwrap();
        assert_eq!(
            probe_stream_profile(&rdr_s, 0, 40 * 1024 * 1024, 42 * 1024 * 1024, &fixed),
            StreamProfile::StoredDominated
        );
        drop(rdr_s);
        drop(arc_s);
        let _ = std::fs::remove_file(&stored_path);

        // Pure Dynamic (synthetic compressible stream, no Stored headers) -> DynamicOnly.
        let dyn_path = tmp_dir.join(format!("unzippy_probe_dyn_{}.bin", std::process::id()));
        let mut raw = Vec::with_capacity(2 * 1024 * 1024);
        for i in 0..2 * 1024 * 1024usize {
            raw.push(((i.wrapping_mul(13) ^ (i >> 7)) & 0x7F) as u8);
        }
        let mut comp = vec![0u8; raw.len() + 4096];
        let mut c = flate2::Compress::new(flate2::Compression::new(6), false);
        c.compress(&raw, &mut comp, flate2::FlushCompress::Finish)
            .unwrap();
        comp.truncate(c.total_out() as usize);
        // Repeat compressed payload to exceed 32 MiB threshold without creating Stored headers.
        let f = std::fs::File::create(&dyn_path).unwrap();
        let mut w = std::io::BufWriter::new(f);
        let target_len = 33 * 1024 * 1024usize;
        let mut written = 0usize;
        while written < target_len {
            let take = comp.len().min(target_len - written);
            std::io::Write::write_all(&mut w, &comp[..take]).unwrap();
            written += take;
        }
        drop(w);
        let arc_d = ArchiveFile::open(&dyn_path).unwrap();
        let rdr_d = arc_d.open_worker_handle().unwrap();
        assert_eq!(
            probe_stream_profile(
                &rdr_d,
                0,
                target_len as u64,
                (target_len as u64) * 4,
                &fixed
            ),
            StreamProfile::DynamicOnly
        );
        drop(rdr_d);
        drop(arc_d);
        let _ = std::fs::remove_file(&dyn_path);
    }

    #[test]
    fn copy_match_u16_fast_matches_reference_all_distances_and_lengths() {
        let distances = [1usize, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 33, 64, 128];
        let lengths = [1usize, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 64, 129, 258];

        // 1) Local matches (distance <= out_len)
        for &dist in &distances {
            for &len in &lengths {
                let mut fast: Vec<u16> = (0..200u16)
                    .map(|i| if i % 7 == 0 { MARKER_BIT | (i * 3) } else { i & 0xFF })
                    .collect();
                let mut ref_v = fast.clone();
                let mut fast_wd = 0u16;
                let mut ref_wd = 0u16;
                fast.reserve_exact(len + 16);
                let out_len = fast.len();
                unsafe {
                    copy_match_u16_fast(fast.as_mut_ptr(), out_len, &mut fast_wd, dist, len);
                    fast.set_len(out_len + len);
                }
                push_match_u16(&mut ref_v, &mut ref_wd, dist, len);
                assert_eq!(fast, ref_v, "local mismatch dist={dist} len={len}");
                assert_eq!(fast_wd, ref_wd);
            }
        }

        // 2) Cross-boundary matches (distance > out_len, both pure unresolved and partial wrap)
        for &init_len in &[0usize, 1, 3, 7, 16] {
            for &dist in &[1usize, 2, 4, 8, 20, 500, WINDOW_SIZE] {
                if dist <= init_len {
                    continue;
                }
                for &len in &[3usize, 5, 16, 40, 258] {
                    let mut fast: Vec<u16> = (0..init_len as u16).map(|i| (i * 17) & 0xFF).collect();
                    let mut ref_v = fast.clone();
                    let mut fast_wd = 0u16;
                    let mut ref_wd = 0u16;
                    fast.reserve_exact(len + 16);
                    let out_len = fast.len();
                    unsafe {
                        copy_match_u16_fast(fast.as_mut_ptr(), out_len, &mut fast_wd, dist, len);
                        fast.set_len(out_len + len);
                    }
                    push_match_u16(&mut ref_v, &mut ref_wd, dist, len);
                    assert_eq!(
                        fast, ref_v,
                        "cross mismatch init={init_len} dist={dist} len={len}"
                    );
                    assert_eq!(fast_wd, ref_wd);
                }
            }
        }
    }

    #[test]
    fn simd_resolve_u16_matches_scalar_across_lengths_and_marker_positions() {
        let mut lut_box = vec![0u8; LUT_LEN].into_boxed_slice();
        for (i, slot) in lut_box[..256].iter_mut().enumerate() {
            *slot = i as u8;
        }
        for i in 0..WINDOW_SIZE {
            lut_box[(MARKER_BIT as usize) + i] = ((i * 131 + 17) & 0xFF) as u8;
        }
        let lut: &[u8; LUT_LEN] = (&*lut_box).try_into().unwrap();

        // Test every length 0..=67 across pure-clean, pure-marker (including 0xFFFF), and mixed lanes.
        for n in 0..=67usize {
            let clean: Vec<u16> = (0..n).map(|i| ((i * 29 + 3) & 0xFF) as u16).collect();
            let all_markers: Vec<u16> = (0..n)
                .map(|i| {
                    if i == 0 {
                        0xFFFF // boundary index 65535
                    } else {
                        MARKER_BIT | ((i * 997) & 0x7FFF) as u16
                    }
                })
                .collect();
            for (src, has_markers) in [(&clean, false), (&all_markers, true)] {
                let mut got = vec![0u8; n];
                let mut expected = vec![0u8; n];
                unsafe {
                    resolve_u16_raw(src, got.as_mut_ptr(), lut, has_markers);
                    resolve_u16_scalar_raw(src, expected.as_mut_ptr(), lut);
                }
                assert_eq!(got, expected, "resolve mismatch for len={n}");
                let mut out_vec = Vec::new();
                let crc_vec = resolve_u16_lut_into_vec_crc(src, &mut out_vec, lut, has_markers);
                let crc_tiled = if !has_markers {
                    resolve_u16_clean_crc_tiled(src, lut)
                } else {
                    resolve_u16_lut_crc_tiled(src, lut)
                };
                assert_eq!(out_vec, expected);
                assert_eq!(crc_vec, crc32_whole(&expected));
                assert_eq!(crc_tiled, crc_vec);
            }
        }

        // Single marker at every exact lane position 0..32 inside a 32-element buffer.
        for pos in 0..32usize {
            let mut src: Vec<u16> = (0..32u16).map(|i| (i * 7 + 1) & 0xFF).collect();
            src[pos] = MARKER_BIT | ((pos as u16) * 111 + 5);
            let mut got = vec![0u8; 32];
            let mut expected = vec![0u8; 32];
            unsafe {
                resolve_u16_raw(&src, got.as_mut_ptr(), lut, true);
                resolve_u16_scalar_raw(&src, expected.as_mut_ptr(), lut);
            }
            assert_eq!(got, expected, "single marker lane mismatch at pos={pos}");
        }
    }

    #[test]
    fn compute_deflate_joint_plan_exhaustive_never_panics_and_respects_budget() {
        let pool_caps = [
            12 * 1024 * 1024,
            64 * 1024 * 1024,
            192 * 1024 * 1024,
            256 * 1024 * 1024,
            512 * 1024 * 1024,
        ];
        // Synthetic hint splits for hinted-mode checks.
        let make_hints = |n: usize, comp: u64| -> Vec<SeekSplit> {
            let step = (comp * 8) / (n as u64 + 1).max(2);
            (1..=n)
                .map(|i| SeekSplit {
                    start_bit: (i as u64) * step,
                    tail: Vec::new(),
                })
                .collect()
        };
        let hint_sets = [
            (2usize, 4 * 1024 * 1024u64, make_hints(1, 4 * 1024 * 1024)),
            (36, 40 * 1024 * 1024, make_hints(35, 40 * 1024 * 1024)),
            (256, 280 * 1024 * 1024, make_hints(255, 280 * 1024 * 1024)),
        ];

        for workers in 2..=256usize {
            for &pool_cap in &pool_caps {
                for skip_write in [false, true] {
                    let pos_set: &[usize] = if skip_write { &[0] } else { &[0, 2, 4, 8] };
                    for &pos_w in pos_set {
                        // Unhinted sweep across ratios & chunk counts
                        for &(comp_mib, ratio) in &[(4u64, 3u64), (60, 34), (275, 4), (512, 1)] {
                            let comp = comp_mib * 1024 * 1024;
                            let uncomp = comp * ratio;
                            let high_ratio = skip_write && ratio > 16;
                            if let Some(plan) = compute_deflate_joint_plan(
                                workers,
                                comp,
                                uncomp,
                                pool_cap,
                                skip_write,
                                &[],
                                high_ratio,
                                pos_w,
                            ) {
                                assert!(plan.wave_workers >= 1 && plan.wave_workers <= MAX_RING_SLOTS);
                                assert!(plan.ring_size >= plan.wave_workers && plan.ring_size <= MAX_RING_SLOTS);
                                assert!(
                                    plan.budgeted_total_bytes <= pool_cap,
                                    "over budget: {} > {} (w={workers} pos_w={pos_w} cap={pool_cap})",
                                    plan.budgeted_total_bytes,
                                    pool_cap
                                );
                                if skip_write {
                                    assert_eq!(plan.writer_queue_cap, 0);
                                } else {
                                    assert!(plan.writer_queue_cap >= 2);
                                }
                            }
                        }
                        // Hinted sweep
                        for &(_nc, comp, ref hs) in &hint_sets {
                            if let Some(plan) = compute_deflate_joint_plan(
                                workers,
                                comp,
                                comp * 4,
                                pool_cap,
                                skip_write,
                                hs,
                                false,
                                pos_w,
                            ) {
                                assert!(plan.wave_workers >= 1 && plan.wave_workers <= MAX_RING_SLOTS);
                                assert!(plan.ring_size >= plan.wave_workers && plan.ring_size <= MAX_RING_SLOTS);
                                assert!(
                                    plan.budgeted_total_bytes <= pool_cap,
                                    "hinted over budget: {} > {} (pos_w={pos_w})",
                                    plan.budgeted_total_bytes,
                                    pool_cap
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn mixed_marker_prefix_and_direct_body_stays_within_joint_budget() {
        // Construct a compressible payload with a high-entropy section followed by repetitive
        // data so marker decode triggers early handoff (`MarkerStep::Cleared`) into `slot.body`
        // while `slot.prefix` holds markers — exercising the mixed prefix+body extract path.
        let mut plain = Vec::with_capacity(12 * 1024 * 1024);
        let mut s = 0x1234_5678_9ABC_DEF0u64;
        for i in 0..(12 * 1024 * 1024) {
            if (i / (2 * 1024 * 1024)) % 2 == 0 {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                plain.push((s >> 56) as u8);
            } else {
                plain.push((i % 251) as u8);
            }
        }
        let mut comp = Vec::new();
        {
            let mut enc = flate2::write::DeflateEncoder::new(&mut comp, flate2::Compression::default());
            std::io::Write::write_all(&mut enc, &plain).unwrap();
            enc.finish().unwrap();
        }
        let expected_crc = crc32_whole(&plain);
        let tmp_path = std::env::temp_dir().join(format!(
            "unzippy_03_mixed_body_{}.bin",
            std::process::id()
        ));
        std::fs::write(&tmp_path, &comp).unwrap();
        let archive = ArchiveFile::open(&tmp_path).unwrap();

        // Tight 24 MiB pool with 4 workers exercises both joint cap and mixed prefix+body recycling.
        for skip_write in [false, true] {
            let cancel = AtomicBool::new(false);
            let mut got = Vec::new();
            let res = decode_deflate_parallel(
                &archive,
                0,
                comp.len() as u64,
                plain.len() as u64,
                expected_crc,
                4,
                24 * 1024 * 1024,
                skip_write,
                None,
                0,
                "mixed_body.bin",
                &cancel,
                None,
                |chunk| {
                    got.extend_from_slice(chunk);
                    Ok(())
                },
            )
            .unwrap();
            assert!(matches!(res, ParallelDeflateOutcome::Completed { .. }));
            if !skip_write {
                assert_eq!(got, plain);
            }
        }
        drop(archive);
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn hinted_compressed_span_boundary_and_thinned_reuse_succeeds_without_rejection() {
        // Build a ~8 MiB compressed Deflate stream and test:
        // (1) thinned sidecar where a merged interval spans > max_comp_read (triggers compressed-input
        //     overflow recovery via `stream_single_chunk_range`, NOT hint rejection), and
        // (2) exact interior byte-boundary merged interval requiring `span + 1` inclusive read.
        let mut plain = Vec::with_capacity(20 * 1024 * 1024);
        let mut s = 0xCAFE_BABE_1122_3344u64;
        for i in 0..(20 * 1024 * 1024) {
            if (i & 7) == 0 {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
                plain.push((s >> 48) as u8);
            } else {
                plain.push(((i * 13 + (i >> 9)) % 239) as u8);
            }
        }
        let mut comp = Vec::new();
        {
            let mut enc = flate2::write::DeflateEncoder::new(&mut comp, flate2::Compression::default());
            std::io::Write::write_all(&mut enc, &plain).unwrap();
            enc.finish().unwrap();
        }
        let expected_crc = crc32_whole(&plain);
        let tmp_path = std::env::temp_dir().join(format!(
            "unzippy_02b_thinned_{}.bin",
            std::process::id()
        ));
        std::fs::write(&tmp_path, &comp).unwrap();
        let archive = ArchiveFile::open(&tmp_path).unwrap();

        // Pass 1: record verified splits.
        let cancel = AtomicBool::new(false);
        let res1 = decode_deflate_parallel(
            &archive,
            0,
            comp.len() as u64,
            plain.len() as u64,
            expected_crc,
            4,
            64 * 1024 * 1024,
            true,
            None,
            16 * 1024 * 1024,
            "thinned.bin",
            &cancel,
            None,
            |_| Ok(()),
        )
        .unwrap();
        let mut splits = match res1 {
            ParallelDeflateOutcome::Completed {
                recorded_splits: Some(sp),
                ..
            } => sp,
            other => panic!("expected recorded splits, got {other:?}"),
        };
        assert!(splits.len() >= 2, "need >= 2 splits, got {}", splits.len());

        // Thin splits by half (increasing compressed span of each merged chunk).
        SeekIndexStore::thin_splits_halve(&mut splits);
        assert!(!splits.is_empty());

        // Pass 2: replay thinned splits under a tight 16 MiB pool (small max_comp_read & cap)
        // in both `-t` and extract modes — must succeed with `hint_rejected == false` and bit-exact output!
        for skip_write in [true, false] {
            let mut got = Vec::new();
            let res2 = decode_deflate_parallel(
                &archive,
                0,
                comp.len() as u64,
                plain.len() as u64,
                expected_crc,
                4,
                16 * 1024 * 1024,
                skip_write,
                Some(&splits),
                0,
                "thinned.bin",
                &cancel,
                None,
                |chunk| {
                    got.extend_from_slice(chunk);
                    Ok(())
                },
            )
            .unwrap();
            match res2 {
                ParallelDeflateOutcome::Completed {
                    hint_rejected,
                    hint_chunks_verified,
                    ..
                } => {
                    assert!(!hint_rejected, "thinned sidecar must not reject hints (skip_write={skip_write})");
                    assert!(hint_chunks_verified >= 1);
                }
                other => panic!("unexpected outcome: {other:?}"),
            }
            if !skip_write {
                assert_eq!(got, plain);
            }
        }
        drop(archive);
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn wave1f_rejects_malformed_empty_stored_and_caps_consecutive_empty() {
        let fixed = fixed_fast_tables();

        let append_non_empty_stored = |buf: &mut Vec<u8>, len: u16| {
            buf.push(0x00); // BFINAL=0, BTYPE=00
            buf.extend_from_slice(&len.to_le_bytes());
            buf.extend_from_slice(&(!len).to_le_bytes());
            buf.resize(buf.len() + len as usize, 0x5A);
        };

        // 1) Malformed empty Stored (LEN=0, NLEN != 0xFFFF) MUST be rejected.
        for bad_nlen in [0x0000u16, 0xFFFE, 0x1234] {
            let mut s = Vec::new();
            s.push(0x00);
            s.extend_from_slice(&0u16.to_le_bytes());
            s.extend_from_slice(&bad_nlen.to_le_bytes());
            append_non_empty_stored(&mut s, 3000);
            append_non_empty_stored(&mut s, 3000);
            let mut skipped = 0usize;
            assert!(
                !verify_block_chain_fast(&s, 0, s.len() * 8, None, &fixed, &mut skipped),
                "malformed NLEN={bad_nlen:#06x} must be rejected"
            );
            assert_eq!(skipped, 0);
        }

        // 2) Pure empty Stored blocks with no real data MUST NOT count toward `blocks_ok`.
        let mut only_empty = Vec::new();
        for _ in 0..8 {
            only_empty.extend_from_slice(&[0x00, 0x00, 0x00, 0xFF, 0xFF]);
        }
        let mut skipped = 0usize;
        assert!(!verify_block_chain_fast(
            &only_empty,
            0,
            only_empty.len() * 8,
            None,
            &fixed,
            &mut skipped
        ));
        assert_eq!(skipped, 0);

        // 3) Exactly `MAX_CONSECUTIVE_EMPTY_STORED` (64) empty Stored blocks before 2 real blocks -> accepted.
        let mut at_cap = Vec::new();
        for _ in 0..MAX_CONSECUTIVE_EMPTY_STORED {
            at_cap.extend_from_slice(&[0x00, 0x00, 0x00, 0xFF, 0xFF]);
        }
        append_non_empty_stored(&mut at_cap, 3000);
        append_non_empty_stored(&mut at_cap, 3000);
        let mut skipped = 0usize;
        assert!(verify_block_chain_fast(
            &at_cap,
            0,
            at_cap.len() * 8,
            None,
            &fixed,
            &mut skipped
        ));
        assert_eq!(skipped, MAX_CONSECUTIVE_EMPTY_STORED);

        // 4) `MAX_CONSECUTIVE_EMPTY_STORED + 1` (65) consecutive empty Stored blocks -> rejected.
        let mut over_cap = Vec::new();
        for _ in 0..=MAX_CONSECUTIVE_EMPTY_STORED {
            over_cap.extend_from_slice(&[0x00, 0x00, 0x00, 0xFF, 0xFF]);
        }
        append_non_empty_stored(&mut over_cap, 3000);
        append_non_empty_stored(&mut over_cap, 3000);
        let mut skipped = 0usize;
        assert!(!verify_block_chain_fast(
            &over_cap,
            0,
            over_cap.len() * 8,
            None,
            &fixed,
            &mut skipped
        ));
        assert_eq!(skipped, 0);
    }

    #[test]
    fn wave1f_sync_flush_stream_skips_empty_stored_and_decodes_bit_exact() {
        let fixed = fixed_fast_tables();

        // Build a 12 MiB realistic binary stream compressed with `Z_SYNC_FLUSH` every 128 KiB.
        let plain_len = 12 * 1024 * 1024;
        let mut plain = Vec::with_capacity(plain_len);
        let mut rng = 0x1357_9BDF_2468_ACE0u64;
        let mut seed_chunk = vec![0u8; 4096];
        for b in &mut seed_chunk {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            *b = (rng >> 56) as u8;
        }
        while plain.len() < plain_len {
            let off = plain.len();
            let block_idx = off / 4096;
            for i in 0..4096 {
                if i % 16 == 0 {
                    rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                    plain.push((rng >> 56) as u8);
                } else {
                    plain.push(seed_chunk[(i + block_idx * 13) & 4095]);
                }
            }
        }
        plain.truncate(plain_len);

        let mut c = flate2::Compress::new(flate2::Compression::new(6), false);
        let mut comp = Vec::with_capacity(plain_len / 2);
        let mut out_tmp = vec![0u8; 256 * 1024];
        let step = 128 * 1024;
        let mut pos = 0usize;
        while pos < plain.len() {
            let end = (pos + step).min(plain.len());
            let flush = if end == plain.len() {
                flate2::FlushCompress::Finish
            } else {
                flate2::FlushCompress::Sync
            };
            let mut in_pos = pos;
            loop {
                let bi = c.total_in();
                let bo = c.total_out();
                let st = c.compress(&plain[in_pos..end], &mut out_tmp, flush).unwrap();
                in_pos += (c.total_in() - bi) as usize;
                let prod = (c.total_out() - bo) as usize;
                comp.extend_from_slice(&out_tmp[..prod]);
                if flush == flate2::FlushCompress::Finish {
                    if st == flate2::Status::StreamEnd {
                        break;
                    }
                } else if in_pos == end && prod < out_tmp.len() {
                    break;
                }
            }
            pos = end;
        }

        // Verify Stage A finds a valid boundary inside the middle of the sync-flushed stream
        // and records skipped empty Stored blocks.
        let mid = comp.len() / 2;
        let win = &comp[mid..(mid + 256 * 1024).min(comp.len())];
        let mut skipped = 0usize;
        let found = find_candidate_block_start(
            win,
            (win.len() / 2) * 8,
            win.len() * 8,
            &fixed,
            false,
            &mut skipped,
        );
        assert!(found.is_some(), "Stage A must find a valid Z_SYNC_FLUSH boundary");
        assert!(skipped >= 1, "expected empty_stored_skipped >= 1, got {skipped}");

        // Differential end-to-end parallel decode vs original plaintext.
        let expected_crc = crc32_whole(&plain);
        let tmp_path = std::env::temp_dir().join(format!(
            "unzippy_wave1f_sync_{}.bin",
            std::process::id()
        ));
        std::fs::write(&tmp_path, &comp).unwrap();
        let archive = ArchiveFile::open(&tmp_path).unwrap();
        let cancel = AtomicBool::new(false);
        let mut got = Vec::with_capacity(plain.len());
        let res = decode_deflate_parallel(
            &archive,
            0,
            comp.len() as u64,
            plain.len() as u64,
            expected_crc,
            4,
            64 * 1024 * 1024,
            false,
            None,
            0,
            "sync_flush.bin",
            &cancel,
            None,
            |chunk| {
                got.extend_from_slice(chunk);
                Ok(())
            },
        )
        .unwrap();
        assert!(matches!(res, ParallelDeflateOutcome::Completed { .. }));
        assert_eq!(got, plain);
        drop(archive);
        let _ = std::fs::remove_file(&tmp_path);
    }

    struct MockPosState {
        buf: Vec<u8>,
        extents: Vec<(u64, usize)>,
        max_end_seen: u64,
        fail_after_bytes: Option<u64>,
        delay_zero_ms: u64,
        wrote_bytes: u64,
        cancel_on_first_write: Option<std::sync::Arc<AtomicBool>>,
    }

    struct MockPosSink {
        state: std::sync::Arc<Mutex<MockPosState>>,
    }

    impl PositionedSink for MockPosSink {
        fn write_all_at(&mut self, offset: u64, data: &[u8], entry_display: &str) -> Result<()> {
            let (delay_ms, cancel_flag) = {
                let st = self.state.lock().unwrap();
                (
                    if offset == 0 { st.delay_zero_ms } else { 0 },
                    st.cancel_on_first_write.clone(),
                )
            };
            if let Some(c) = cancel_flag {
                c.store(true, Ordering::Relaxed);
            }
            if delay_ms > 0 {
                // Wait deterministically for at least one higher-offset chunk to finish so
                // slow debug CI runners never flake, while fast runs proceed in <= 2 ms.
                let deadline = Instant::now() + Duration::from_millis(delay_ms);
                while Instant::now() < deadline {
                    if self
                        .state
                        .lock()
                        .unwrap()
                        .extents
                        .iter()
                        .any(|&(off, _)| off > 0)
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            let mut st = self.state.lock().unwrap();
            let end = offset.saturating_add(data.len() as u64);
            st.max_end_seen = st.max_end_seen.max(end);
            if let Some(limit) = st.fail_after_bytes
                && st.wrote_bytes.saturating_add(data.len() as u64) > limit
            {
                return Err(UnzippyError::runtime_entry(
                    entry_display,
                    "simulated ENOSPC / short positioned write",
                ));
            }
            let off_u = offset as usize;
            let end_u = off_u + data.len();
            if st.buf.len() < end_u {
                st.buf.resize(end_u, 0);
            }
            st.buf[off_u..end_u].copy_from_slice(data);
            st.extents.push((offset, data.len()));
            st.wrote_bytes = st.wrote_bytes.saturating_add(data.len() as u64);
            Ok(())
        }
    }

    fn make_wave2_test_stream(plain_mib: usize) -> (Vec<u8>, Vec<u8>, u32) {
        let plain_len = plain_mib * 1024 * 1024;
        let mut plain = Vec::with_capacity(plain_len);
        let mut rng = 0xCAFE_BABE_1357_2468u64;
        let mut template = vec![0u8; 4096];
        for b in &mut template {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            *b = (rng >> 56) as u8;
        }
        // Mix low-ratio (markers + direct) and slightly higher-ratio blocks so marker
        // resolution AND multiple chunks happen reliably.
        let mut block = 0usize;
        while plain.len() < plain_len {
            let dense = (block / 256) % 2 == 0;
            let stride = if dense { 3 } else { 11 };
            for i in 0..4096 {
                if i % stride == 0 {
                    rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                    plain.push((rng >> 56) as u8);
                } else {
                    plain.push(template[(i + block * 7) & 4095]);
                }
            }
            block += 1;
        }
        plain.truncate(plain_len);
        let mut comp = Vec::with_capacity(plain_len / 2);
        let mut enc = flate2::write::DeflateEncoder::new(&mut comp, flate2::Compression::new(4));
        std::io::Write::write_all(&mut enc, &plain).unwrap();
        enc.finish().unwrap();
        let crc = crc32_whole(&plain);
        (plain, comp, crc)
    }

    fn assert_exact_contiguous_coverage(extents: &[(u64, usize)], expected_total: u64) {
        let mut sorted: Vec<(u64, u64)> = extents
            .iter()
            .filter(|&&(_, len)| len > 0)
            .map(|&(off, len)| (off, off + len as u64))
            .collect();
        sorted.sort_by_key(|&(s, _)| s);
        let mut cursor = 0u64;
        for (s, e) in sorted {
            assert_eq!(s, cursor, "gap or overlap in positioned writes: expected {cursor}, got {s}..{e}");
            cursor = e;
        }
        assert_eq!(cursor, expected_total, "total covered bytes {cursor} != {expected_total}");
    }

    #[test]
    fn wave2_positioned_out_of_order_writes_and_lagging_commit_exact_bytes() {
        let (plain, comp, crc) = make_wave2_test_stream(14);
        let tmp_path = std::env::temp_dir().join(format!(
            "unzippy_wave2_ooo_{}.bin",
            std::process::id()
        ));
        std::fs::write(&tmp_path, &comp).unwrap();
        let archive = ArchiveFile::open(&tmp_path).unwrap();
        let cancel = AtomicBool::new(false);

        // 1) Unhinted (with marker resolution + deterministic wait on offset==0 so later chunks finish first).
        let st1 = std::sync::Arc::new(Mutex::new(MockPosState {
            buf: Vec::new(),
            extents: Vec::new(),
            max_end_seen: 0,
            fail_after_bytes: None,
            delay_zero_ms: 2_000,
            wrote_bytes: 0,
            cancel_on_first_write: None,
        }));
        let mut sinks1: Vec<MockPosSink> = (0..4)
            .map(|_| MockPosSink {
                state: std::sync::Arc::clone(&st1),
            })
            .collect();
        let res1 = decode_deflate_parallel_with_positioned(
            &archive,
            0,
            comp.len() as u64,
            plain.len() as u64,
            crc,
            8,
            64 * 1024 * 1024,
            None,
            1024 * 1024,
            &mut sinks1,
            "ooo_unhinted.bin",
            &cancel,
            None,
        )
        .unwrap();
        let splits = match res1 {
            ParallelDeflateOutcome::Completed {
                recorded_splits: Some(sp),
                ..
            } => sp,
            other => panic!("expected Completed with recorded splits, got {other:?}"),
        };
        assert!(splits.len() >= 2, "expected >= 2 splits, got {}", splits.len());
        {
            let g = st1.lock().unwrap();
            assert_exact_contiguous_coverage(&g.extents, plain.len() as u64);
            assert_eq!(g.buf, plain, "unhinted out-of-order bytes mismatch");
            // Verify out-of-order completion occurred (offset==0 finished after a higher offset).
            let zero_pos = g.extents.iter().position(|&(off, _)| off == 0).unwrap();
            assert!(
                zero_pos > 0,
                "expected offset==0 to complete after a higher offset (extents={:?})",
                &g.extents[..g.extents.len().min(6)]
            );
        }

        // 2) Hinted mode with out-of-order completion.
        let st2 = std::sync::Arc::new(Mutex::new(MockPosState {
            buf: Vec::new(),
            extents: Vec::new(),
            max_end_seen: 0,
            fail_after_bytes: None,
            delay_zero_ms: 2_000,
            wrote_bytes: 0,
            cancel_on_first_write: None,
        }));
        let mut sinks2: Vec<MockPosSink> = (0..4)
            .map(|_| MockPosSink {
                state: std::sync::Arc::clone(&st2),
            })
            .collect();
        let res2 = decode_deflate_parallel_with_positioned(
            &archive,
            0,
            comp.len() as u64,
            plain.len() as u64,
            crc,
            8,
            64 * 1024 * 1024,
            Some(&splits),
            0,
            &mut sinks2,
            "ooo_hinted.bin",
            &cancel,
            None,
        )
        .unwrap();
        match res2 {
            ParallelDeflateOutcome::Completed {
                hint_chunks_verified,
                hint_rejected,
                ..
            } => {
                assert!(!hint_rejected);
                assert!(hint_chunks_verified >= 1);
            }
            other => panic!("expected hinted Completed, got {other:?}"),
        }
        {
            let g = st2.lock().unwrap();
            assert_exact_contiguous_coverage(&g.extents, plain.len() as u64);
            assert_eq!(g.buf, plain, "hinted out-of-order bytes mismatch");
        }

        drop(archive);
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn wave2_positioned_mid_stream_recovery_writes_at_verified_offset_not_cursor_zero() {
        let (plain, comp, crc) = make_wave2_test_stream(14);
        let tmp_path = std::env::temp_dir().join(format!(
            "unzippy_wave2_recover_{}.bin",
            std::process::id()
        ));
        std::fs::write(&tmp_path, &comp).unwrap();
        let archive = ArchiveFile::open(&tmp_path).unwrap();
        let cancel = AtomicBool::new(false);

        // First record valid splits via `-t`.
        let res_rec = decode_deflate_parallel(
            &archive,
            0,
            comp.len() as u64,
            plain.len() as u64,
            crc,
            4,
            64 * 1024 * 1024,
            true,
            None,
            1024 * 1024,
            "rec.bin",
            &cancel,
            None,
            |_| Ok(()),
        )
        .unwrap();
        let mut bad_splits = match res_rec {
            ParallelDeflateOutcome::Completed {
                recorded_splits: Some(sp),
                ..
            } => sp,
            other => panic!("expected recorded splits, got {other:?}"),
        };
        assert!(bad_splits.len() >= 2);
        // Corrupt the 2nd hint tail so chunk 0 & chunk 1 write via positioned writers and
        // chunk 2 triggers hint rejection + mid-stream sequential recovery!
        let corrupt_idx = bad_splits.len().min(2) - 1;
        if let Some(b) = bad_splits[corrupt_idx].tail.first_mut() {
            *b ^= 0xFF;
        }

        for record_budget in [0usize, 1024 * 1024] {
            let st = std::sync::Arc::new(Mutex::new(MockPosState {
                buf: Vec::new(),
                extents: Vec::new(),
                max_end_seen: 0,
                fail_after_bytes: None,
                delay_zero_ms: 0,
                wrote_bytes: 0,
                cancel_on_first_write: None,
            }));
            let mut sinks: Vec<MockPosSink> = (0..3)
                .map(|_| MockPosSink {
                    state: std::sync::Arc::clone(&st),
                })
                .collect();
            let res = decode_deflate_parallel_with_positioned(
                &archive,
                0,
                comp.len() as u64,
                plain.len() as u64,
                crc,
                6,
                64 * 1024 * 1024,
                Some(&bad_splits),
                record_budget,
                &mut sinks,
                "recover.bin",
                &cancel,
                None,
            )
            .unwrap();
            match res {
                ParallelDeflateOutcome::Completed { hint_rejected, .. } => {
                    assert!(hint_rejected, "corrupt hint must trigger hint_rejected");
                }
                other => panic!("expected Completed after recovery, got {other:?}"),
            }
            let g = st.lock().unwrap();
            assert_exact_contiguous_coverage(&g.extents, plain.len() as u64);
            assert_eq!(g.buf, plain, "recovered on-disk bytes must match plaintext byte-for-byte");
        }

        drop(archive);
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn wave2_positioned_error_cancel_trailing_and_prewrite_bounds_reject() {
        let (plain, comp, crc) = make_wave2_test_stream(16);
        let tmp_path = std::env::temp_dir().join(format!(
            "unzippy_wave2_err_{}.bin",
            std::process::id()
        ));
        std::fs::write(&tmp_path, &comp).unwrap();
        let archive = ArchiveFile::open(&tmp_path).unwrap();

        // 1) Simulated ENOSPC / short write after 2 MiB -> clean Err, zero hang.
        {
            let cancel = AtomicBool::new(false);
            let st = std::sync::Arc::new(Mutex::new(MockPosState {
                buf: Vec::new(),
                extents: Vec::new(),
                max_end_seen: 0,
                fail_after_bytes: Some(2 * 1024 * 1024),
                delay_zero_ms: 0,
                wrote_bytes: 0,
                cancel_on_first_write: None,
            }));
            let mut sinks: Vec<MockPosSink> = (0..4)
                .map(|_| MockPosSink {
                    state: std::sync::Arc::clone(&st),
                })
                .collect();
            let err = decode_deflate_parallel_with_positioned(
                &archive,
                0,
                comp.len() as u64,
                plain.len() as u64,
                crc,
                8,
                64 * 1024 * 1024,
                None,
                0,
                &mut sinks,
                "enospc.bin",
                &cancel,
                None,
            )
            .unwrap_err();
            assert!(err.to_string().contains("ENOSPC") || err.to_string().contains("closed"));
        }

        // 2) External cancellation mid-write -> clean Err, zero hang.
        {
            let cancel = std::sync::Arc::new(AtomicBool::new(false));
            let st = std::sync::Arc::new(Mutex::new(MockPosState {
                buf: Vec::new(),
                extents: Vec::new(),
                max_end_seen: 0,
                fail_after_bytes: None,
                delay_zero_ms: 0,
                wrote_bytes: 0,
                cancel_on_first_write: Some(std::sync::Arc::clone(&cancel)),
            }));
            let mut sinks: Vec<MockPosSink> = (0..4)
                .map(|_| MockPosSink {
                    state: std::sync::Arc::clone(&st),
                })
                .collect();
            let _ = decode_deflate_parallel_with_positioned(
                &archive,
                0,
                comp.len() as u64,
                plain.len() as u64,
                crc,
                8,
                64 * 1024 * 1024,
                None,
                0,
                &mut sinks,
                "cancel.bin",
                &cancel,
                None,
            );
            assert!(cancel.load(Ordering::Relaxed));
        }

        // 3) Pre-write bounds check: declared uncomp_size smaller than actual stream MUST
        //    abort BEFORE queueing any write extending past declared uncomp_size!
        {
            let declared_small = (plain.len() as u64) - 2 * 1024 * 1024;
            let cancel = AtomicBool::new(false);
            let st = std::sync::Arc::new(Mutex::new(MockPosState {
                buf: Vec::new(),
                extents: Vec::new(),
                max_end_seen: 0,
                fail_after_bytes: None,
                delay_zero_ms: 0,
                wrote_bytes: 0,
                cancel_on_first_write: None,
            }));
            let mut sinks: Vec<MockPosSink> = (0..4)
                .map(|_| MockPosSink {
                    state: std::sync::Arc::clone(&st),
                })
                .collect();
            let res = decode_deflate_parallel_with_positioned(
                &archive,
                0,
                comp.len() as u64,
                declared_small,
                crc,
                8,
                64 * 1024 * 1024,
                None,
                0,
                &mut sinks,
                "bounds.bin",
                &cancel,
                None,
            );
            assert!(res.is_err(), "stream exceeding declared uncomp_size must fail");
            let max_end = st.lock().unwrap().max_end_seen;
            assert!(
                max_end <= declared_small,
                "pre-write bounds check violated: wrote up to {max_end} > {declared_small}"
            );
        }

        // 4) Trailing compressed byte after BFINAL=1 -> rejected.
        {
            let mut comp_trail = comp.clone();
            comp_trail.push(0xAA);
            let tmp_trail = std::env::temp_dir().join(format!(
                "unzippy_wave2_trail_{}.bin",
                std::process::id()
            ));
            std::fs::write(&tmp_trail, &comp_trail).unwrap();
            let arc_t = ArchiveFile::open(&tmp_trail).unwrap();
            let cancel = AtomicBool::new(false);
            let st = std::sync::Arc::new(Mutex::new(MockPosState {
                buf: Vec::new(),
                extents: Vec::new(),
                max_end_seen: 0,
                fail_after_bytes: None,
                delay_zero_ms: 0,
                wrote_bytes: 0,
                cancel_on_first_write: None,
            }));
            let mut sinks: Vec<MockPosSink> = (0..4)
                .map(|_| MockPosSink {
                    state: std::sync::Arc::clone(&st),
                })
                .collect();
            let res = decode_deflate_parallel_with_positioned(
                &arc_t,
                0,
                comp_trail.len() as u64,
                plain.len() as u64,
                crc,
                8,
                64 * 1024 * 1024,
                None,
                0,
                &mut sinks,
                "trailing.bin",
                &cancel,
                None,
            );
            assert!(res.is_err(), "trailing byte after BFINAL=1 must be rejected");
            drop(arc_t);
            let _ = std::fs::remove_file(&tmp_trail);
        }

        drop(archive);
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn wave2_positioned_oversize_chunk_retry_preserves_exact_offsets() {
        // Uneven stream (low ratio then high ratio) under tight 28 MiB pool so an interior
        // chunk overflows `max_chunk_out_bytes` and triggers `pending_oversize_kt` in positioned mode.
        let mut plain = Vec::with_capacity(18 * 1024 * 1024);
        let mut rng = 0x9988_7766_5544_3322u64;
        for _ in 0..(6 * 1024 * 1024) {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            plain.push((rng >> 56) as u8);
        }
        for i in 0..(6 * 1024 * 1024) {
            plain.push((i & 0x1F) as u8);
        }
        for _ in 0..(6 * 1024 * 1024) {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            plain.push((rng >> 56) as u8);
        }
        let mut comp = Vec::with_capacity(plain.len());
        let mut enc = flate2::write::DeflateEncoder::new(&mut comp, flate2::Compression::new(4));
        std::io::Write::write_all(&mut enc, &plain).unwrap();
        enc.finish().unwrap();
        let crc = crc32_whole(&plain);

        let tmp_path = std::env::temp_dir().join(format!(
            "unzippy_wave2_oversize_{}.bin",
            std::process::id()
        ));
        std::fs::write(&tmp_path, &comp).unwrap();
        let archive = ArchiveFile::open(&tmp_path).unwrap();
        let cancel = AtomicBool::new(false);
        let st = std::sync::Arc::new(Mutex::new(MockPosState {
            buf: Vec::new(),
            extents: Vec::new(),
            max_end_seen: 0,
            fail_after_bytes: None,
            delay_zero_ms: 0,
            wrote_bytes: 0,
            cancel_on_first_write: None,
        }));
        let mut sinks: Vec<MockPosSink> = (0..2)
            .map(|_| MockPosSink {
                state: std::sync::Arc::clone(&st),
            })
            .collect();
        let res = decode_deflate_parallel_with_positioned(
            &archive,
            0,
            comp.len() as u64,
            plain.len() as u64,
            crc,
            6,
            28 * 1024 * 1024,
            None,
            0,
            &mut sinks,
            "oversize_pos.bin",
            &cancel,
            None,
        )
        .unwrap();
        assert!(matches!(res, ParallelDeflateOutcome::Completed { .. }));
        let g = st.lock().unwrap();
        assert_exact_contiguous_coverage(&g.extents, plain.len() as u64);
        assert_eq!(g.buf, plain, "oversize retry positioned bytes mismatch");
        drop(archive);
        let _ = std::fs::remove_file(&tmp_path);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn wave3a_bmi2_decoder_and_scanner_match_baseline() {
        if !std::arch::is_x86_feature_detected!("bmi2") {
            return;
        }
        let (_plain, comp, _crc) = make_wave2_test_stream(2);
        let fixed = fixed_fast_tables();
        let total_bits = comp.len() * 8;

        // 1) Scanner parity across several interior windows (both stored-first and skip-stored).
        for &offset_frac in &[1usize, 3, 5, 7] {
            let start = (comp.len() * offset_frac / 10).min(comp.len().saturating_sub(1));
            let win = &comp[start..];
            let scan_end = win.len().saturating_sub(16) * 8;
            let win_bits = win.len() * 8;
            for &skip_stored in &[false, true] {
                let mut e_base = 0usize;
                let mut e_bmi2 = 0usize;
                let r_base = find_candidate_block_start_impl(
                    win,
                    scan_end,
                    win_bits,
                    &fixed,
                    skip_stored,
                    &mut e_base,
                );
                let r_bmi2 = unsafe {
                    find_candidate_block_start_bmi2(
                        win,
                        scan_end,
                        win_bits,
                        &fixed,
                        skip_stored,
                        &mut e_bmi2,
                    )
                };
                assert_eq!(
                    r_base, r_bmi2,
                    "scanner mismatch at offset_frac={offset_frac} skip_stored={skip_stored}"
                );
                assert_eq!(e_base, e_bmi2);
            }
        }

        // 2) Marker decoder parity from stream start (full stream) and from a discovered split.
        let mut starts = vec![0usize];
        let win = &comp[comp.len() / 4..];
        let mut e = 0usize;
        if let Some(rel) = find_candidate_block_start_impl(
            win,
            win.len().saturating_sub(16) * 8,
            win.len() * 8,
            &fixed,
            true,
            &mut e,
        ) {
            starts.push((comp.len() / 4) * 8 + rel);
        }
        for start_bit in starts {
            let mut p_base = Vec::new();
            let mut p_bmi2 = Vec::new();
            let mut d_base = 0u16;
            let mut d_bmi2 = 0u16;
            let s_base = decode_chunk_markers_fast_impl(
                &comp,
                start_bit,
                total_bits,
                true,
                3 * 1024 * 1024,
                false,
                &mut p_base,
                &mut d_base,
                &fixed,
            );
            let s_bmi2 = unsafe {
                decode_chunk_markers_fast_bmi2(
                    &comp,
                    start_bit,
                    total_bits,
                    true,
                    3 * 1024 * 1024,
                    false,
                    &mut p_bmi2,
                    &mut d_bmi2,
                    &fixed,
                )
            };
            match (s_base, s_bmi2) {
                (
                    MarkerStep::ReachedEnd {
                        saw_bfinal: b1,
                        end_bit: e1,
                    },
                    MarkerStep::ReachedEnd {
                        saw_bfinal: b2,
                        end_bit: e2,
                    },
                ) => {
                    assert_eq!((b1, e1), (b2, e2));
                }
                (MarkerStep::Failed, MarkerStep::Failed)
                | (MarkerStep::ExceededMaxOut, MarkerStep::ExceededMaxOut) => {}
                (
                    MarkerStep::Cleared {
                        handoff_bit: h1,
                        dict: d1,
                    },
                    MarkerStep::Cleared {
                        handoff_bit: h2,
                        dict: d2,
                    },
                ) => {
                    assert_eq!(h1, h2);
                    assert_eq!(d1, d2);
                }
                (a, b) => panic!(
                    "MarkerStep mismatch: base={} bmi2={}",
                    std::mem::discriminant(&a).eq(&std::mem::discriminant(&MarkerStep::Failed)),
                    std::mem::discriminant(&b).eq(&std::mem::discriminant(&MarkerStep::Failed))
                ),
            }
            assert_eq!(d_base, d_bmi2);
            assert_eq!(p_base, p_bmi2);
        }
    }

    #[test]
    fn low_ratio_exempts_l3_cap_for_large_incompressible_streams() {
        // Exact sksTradhojd04.zip dimensions on an 8-core MacBook Air with 512 MiB default pool.
        let sks_comp = 5_603_244_541u64;
        let sks_uncomp = 5_708_900_245u64;
        let pool = 512 * 1024 * 1024usize;
        for skip_write in [true, false] {
            let plan = compute_deflate_joint_plan(
                8,
                sks_comp,
                sks_uncomp,
                pool,
                skip_write,
                &[],
                false,
                0,
            )
            .expect("sksTradhojd04 plan must succeed");
            assert_eq!(
                plan.max_chunk_out_bytes,
                8 * 1024 * 1024,
                "skip_write={skip_write}: expected exact 8 MiB cap for >=512 MiB low-ratio stream"
            );
            assert!(
                plan.chunk_comp_bytes >= 3_800_000,
                "skip_write={skip_write}: expected ~4 MiB nominal chunks (got {})",
                plan.chunk_comp_bytes
            );
            assert!(plan.budgeted_total_bytes <= pool);
        }

        // Smaller < 512 MiB incompressible archive (256 MiB huge-incompressible) keeps 4 MiB L3 cap.
        let small_incomp = compute_deflate_joint_plan(
            8,
            251 * 1024 * 1024,
            256 * 1024 * 1024,
            pool,
            true,
            &[],
            false,
            0,
        )
        .expect("huge-incompressible plan must succeed");
        assert_eq!(small_incomp.max_chunk_out_bytes, UNHINTED_L3_CHUNK_CAP_BYTES);

        // 3.3x compressible stream (single-huge-real) keeps 4 MiB L3 cap.
        let comp_plan = compute_deflate_joint_plan(
            8,
            158 * 1024 * 1024,
            1024 * 1024 * 1024,
            pool,
            true,
            &[],
            false,
            0,
        )
        .expect("single-huge-real plan must succeed");
        assert_eq!(comp_plan.max_chunk_out_bytes, UNHINTED_L3_CHUNK_CAP_BYTES);

        // 16T default 512 MiB pool where 8 MiB cap does not fit falls back cleanly to 4 MiB cap
        // (avoids non-power-of-two 3.65 MiB nominal chunks that dropped stored_bypass on 16T).
        let plan_16t = compute_deflate_joint_plan(
            16,
            sks_comp,
            sks_uncomp,
            pool,
            true,
            &[],
            false,
            0,
        )
        .expect("sksTradhojd04 16T plan must succeed");
        assert_eq!(plan_16t.max_chunk_out_bytes, UNHINTED_L3_CHUNK_CAP_BYTES);
    }
}
