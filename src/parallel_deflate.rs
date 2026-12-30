use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use zlib_rs::crc32::crc32_combine;
use zlib_rs::{Inflate, InflateFlush, Status};

use crate::codec::{LibdeflateDecoder, RawDecompressStatus, crc32_update, crc32_whole};
use crate::error::{Result, UnzippyError};
use crate::io::{ArchiveFile, ArchiveReader};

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
const PROBE_MAX_SYMBOLS: usize = 128 * 1024;
const MAX_CHUNK_OUT_CAP_BYTES: usize = 16 * 1024 * 1024;
const MAX_WAVE_BATCH: usize = 64;
const MAX_WAVE_RECOVERIES: usize = 32;
const MARKER_BIT: u16 = 0x8000;
const MARKER_MASK: u16 = 0x7FFF;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParallelDeflateOutcome {
    Completed { workers_used: usize },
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

const PRIMARY_BITS: u32 = 10;
const PRIMARY_SIZE: usize = 1 << PRIMARY_BITS;

/// Canonical RFC 1951 Huffman table with 10-bit L1-hot primary lookup (2 KiB) and slow path.
struct HuffTable {
    primary: [u16; PRIMARY_SIZE], // low 4 bits = len (0 if >10 or invalid), high 12 bits = symbol
    max_bits: u8,
    counts: [u16; 16],
    symbols: Vec<u16>,
    first_code: [u32; 16],
    first_sym: [usize; 16],
}

impl HuffTable {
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
                primary: [0u16; PRIMARY_SIZE],
                max_bits: 0,
                counts,
                symbols: Vec::new(),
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

        let mut symbols = vec![0u16; total_syms];
        let mut primary = [0u16; PRIMARY_SIZE];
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
            if l <= PRIMARY_BITS as usize {
                let rev = (c as u16).reverse_bits() >> (16 - l);
                let step = 1usize << l;
                let entry = ((sym as u16) << 4) | (len as u16);
                let mut k = rev as usize;
                while k < PRIMARY_SIZE {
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
    fn decode(&self, br: &mut FastBitReader<'_>) -> Option<u16> {
        if br.bits_in_buf < 15 {
            br.refill();
        }
        let peek = (br.bitbuf & ((PRIMARY_SIZE - 1) as u64)) as usize;
        let entry = self.primary[peek];
        let len = (entry & 0xF) as u32;
        if len > 0 {
            if br.bits_left() < len as usize {
                return None;
            }
            br.drop_bits(len);
            return Some(entry >> 4);
        }
        self.decode_slow(br)
    }

    #[cold]
    fn decode_slow(&self, br: &mut FastBitReader<'_>) -> Option<u16> {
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

fn fixed_tables() -> (HuffTable, HuffTable) {
    let mut ll = [0u8; 288];
    ll[0..=143].fill(8);
    ll[144..=255].fill(9);
    ll[256..=279].fill(7);
    ll[280..=287].fill(8);
    let d = [5u8; 32];
    (
        HuffTable::build(&ll, false, false).expect("valid fixed ll"),
        HuffTable::build(&d, false, false).expect("valid fixed dist"),
    )
}

fn parse_dynamic_tables(br: &mut FastBitReader<'_>) -> Option<(HuffTable, HuffTable)> {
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
    let cl_table = HuffTable::build(&cl_lens, true, false)?;
    let total = hlit + hdist;
    let mut lens = [0u8; 286 + 30];
    let mut i = 0usize;
    while i < total {
        let sym = cl_table.decode(br)?;
        match sym {
            0..=15 => {
                lens[i] = sym as u8;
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
    let ll = HuffTable::build(&lens[..hlit], true, false)?;
    let dist = HuffTable::build(&lens[hlit..total], true, true)?;
    Some((ll, dist))
}

const FAST_LL_BITS: u32 = 10;
const FAST_LL_SIZE: usize = 1 << FAST_LL_BITS;
const FAST_DIST_BITS: u32 = 9;
const FAST_DIST_SIZE: usize = 1 << FAST_DIST_BITS;

/// Packed `u32` literal/length Huffman table (4 KiB L1-hot primary):
/// - bits `0..4`: code length (`0` if `> 10` bits or invalid -> `decode_slow_buf`)
/// - bit `31 == 0`: literal byte in bits `8..16`
/// - bit `31 == 1 && bit 30 == 1`: EOB (symbol `256`)
/// - bit `31 == 1 && bit 30 == 0`: length `base` in bits `16..26`, `extra_bits` in bits `8..12`
struct FastLLTable {
    primary: [u32; FAST_LL_SIZE],
    max_bits: u8,
    counts: [u16; 16],
    symbols: Vec<u16>,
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

        let mut symbols = vec![0u16; total_syms];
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

    #[cold]
    fn decode_slow_buf(&self, br: &mut FastBitReader<'_>) -> Option<u16> {
        if self.max_bits == 0 {
            return None;
        }
        let mut code = 0u32;
        let mut bits_buf = br.bitbuf;
        for bits in 1..=(self.max_bits as usize) {
            code = (code << 1) | ((bits_buf & 1) as u32);
            bits_buf >>= 1;
            let cnt = self.counts[bits] as u32;
            if cnt > 0 && code >= self.first_code[bits] && code - self.first_code[bits] < cnt {
                br.drop_bits(bits as u32);
                let idx = self.first_sym[bits] + (code - self.first_code[bits]) as usize;
                return Some(self.symbols[idx]);
            }
        }
        None
    }

    #[inline(always)]
    fn decode_checked(&self, br: &mut FastBitReader<'_>) -> Option<u16> {
        if br.bits_in_buf < 15 {
            br.refill_full();
        }
        let entry = self.primary[(br.bitbuf & ((FAST_LL_SIZE - 1) as u64)) as usize];
        let len = entry & 0xF;
        if len > 0 {
            if br.bits_left() < len as usize {
                return None;
            }
            br.drop_bits(len);
            if (entry as i32) >= 0 {
                return Some(((entry >> 8) & 0xFF) as u16);
            }
            if (entry & (1u32 << 30)) != 0 {
                return Some(256);
            }
        }
        // Fallback to exact bit-by-bit decode for >10-bit or length symbols near EOF.
        let mut code = 0u32;
        let mut saved_pos = br.bit_pos();
        let _ = &mut saved_pos;
        if len > 0 {
            // Length symbol already consumed; match LEN_BASE to recover symbol or decode from table.
            let base = ((entry >> 16) & 0x3FF) as u16;
            if let Some(li) = LEN_BASE.iter().position(|&b| b == base) {
                return Some(257 + li as u16);
            }
            return None;
        }
        if self.max_bits == 0 {
            return None;
        }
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
    symbols: Vec<u16>,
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
                symbols: Vec::new(),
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

        let mut symbols = vec![0u16; total_syms];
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

    #[cold]
    fn decode_slow_buf(&self, br: &mut FastBitReader<'_>) -> Option<u16> {
        if self.max_bits == 0 {
            return None;
        }
        let mut code = 0u32;
        let mut bits_buf = br.bitbuf;
        for bits in 1..=(self.max_bits as usize) {
            code = (code << 1) | ((bits_buf & 1) as u32);
            bits_buf >>= 1;
            let cnt = self.counts[bits] as u32;
            if cnt > 0 && code >= self.first_code[bits] && code - self.first_code[bits] < cnt {
                br.drop_bits(bits as u32);
                let idx = self.first_sym[bits] + (code - self.first_code[bits]) as usize;
                return Some(self.symbols[idx]);
            }
        }
        None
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
    let cl_table = HuffTable::build(&cl_lens, true, false)?;
    let total = hlit + hdist;
    let mut lens = [0u8; 286 + 30];
    let mut i = 0usize;
    while i < total {
        let sym = cl_table.decode(br)?;
        match sym {
            0..=15 => {
                lens[i] = sym as u8;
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

/// Fast dense `Vec<u16>` marker decoder using packed `u32` Huffman tables, single `refill_full`
/// per LZ77 token, 2-literal unrolling, and doubling `extend_from_within` for overlapping copies.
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
    *max_win_dist = 0;
    let safe_end_byte = stop_bit.min(data.len().saturating_mul(8)) >> 3;
    let mut br = FastBitReader::new(data, start_bit, stop_bit);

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
                    return MarkerStep::Failed;
                }
                prefix.reserve(bytes.len());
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
                                if prefix.len() >= max_symbols {
                                    return MarkerStep::Failed;
                                }
                                prefix.push(((entry >> 8) & 0xFF) as u16);
                                // Speculatively peek a second literal from the same 48-bit buffer.
                                let entry2 =
                                    ll.primary[(br.bitbuf & ((FAST_LL_SIZE - 1) as u64)) as usize];
                                let len2 = entry2 & 0xF;
                                if len2 != 0 && (entry2 as i32) >= 0 && prefix.len() < max_symbols {
                                    br.drop_bits(len2);
                                    prefix.push(((entry2 >> 8) & 0xFF) as u16);
                                }
                                continue;
                            }
                            if (entry & (1u32 << 30)) != 0 {
                                break;
                            }
                            let leb = (entry >> 8) & 0xF;
                            let extra = if leb == 0 {
                                0
                            } else {
                                let v = (br.bitbuf & ((1u64 << leb) - 1)) as usize;
                                br.drop_bits(leb);
                                v
                            };
                            let l = ((entry >> 16) & 0x3FF) as usize + extra;
                            let dentry =
                                dist.primary[(br.bitbuf & ((FAST_DIST_SIZE - 1) as u64)) as usize];
                            let dlen = dentry & 0xF;
                            let d = if dlen != 0 {
                                br.drop_bits(dlen);
                                let deb_bits = (dentry >> 8) & 0xF;
                                let deb = if deb_bits == 0 {
                                    0
                                } else {
                                    let v = (br.bitbuf & ((1u64 << deb_bits) - 1)) as usize;
                                    br.drop_bits(deb_bits);
                                    v
                                };
                                (dentry >> 16) as usize + deb
                            } else {
                                let Some(dsym) = dist.decode_slow_buf(&mut br) else {
                                    return MarkerStep::Failed;
                                };
                                if dsym >= 30 {
                                    return MarkerStep::Failed;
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
                                DIST_BASE[di] as usize + deb
                            };
                            (l, d)
                        } else {
                            let Some(sym) = ll.decode_slow_buf(&mut br) else {
                                return MarkerStep::Failed;
                            };
                            if sym < 256 {
                                if prefix.len() >= max_symbols {
                                    return MarkerStep::Failed;
                                }
                                prefix.push(sym);
                                continue;
                            } else if sym == 256 {
                                break;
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
                                let Some(dsym) = dist.decode_slow_buf(&mut br) else {
                                    return MarkerStep::Failed;
                                };
                                if dsym >= 30 {
                                    return MarkerStep::Failed;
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
                                return MarkerStep::Failed;
                            }
                        };
                        if distance == 0 || distance > WINDOW_SIZE {
                            return MarkerStep::Failed;
                        }
                        if prefix.len() + length > max_symbols {
                            return MarkerStep::Failed;
                        }
                        push_match_u16(prefix, max_win_dist, distance, length);
                    } else {
                        let Some(sym) = ll.decode_checked(&mut br) else {
                            return MarkerStep::Failed;
                        };
                        if sym < 256 {
                            if prefix.len() >= max_symbols {
                                return MarkerStep::Failed;
                            }
                            prefix.push(sym);
                        } else if sym == 256 {
                            break;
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
                                return MarkerStep::Failed;
                            }
                            push_match_u16(prefix, max_win_dist, distance, length);
                        } else {
                            return MarkerStep::Failed;
                        }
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

/// Branchless 8x-unrolled `u16 -> u8` resolve via a 64 KiB lookup table:
/// `lut[0..256]` is identity and `lut[0x8000..0x8000 + max_win_dist]` holds `win` reversed.
#[inline]
fn resolve_u16_lut(src: &[u16], dst: &mut [u8], lut: &[u8; 65536]) {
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

/// Resolve `src` directly into `out`'s uninitialized spare capacity using packed 8-byte writes
/// (zero-fill eliminated, 1 store per 8 resolved bytes).
fn resolve_u16_lut_into_vec(src: &[u16], out: &mut Vec<u8>, lut: &[u8; 65536]) {
    let plen = src.len();
    out.clear();
    out.reserve(plen);
    let spare = &mut out.spare_capacity_mut()[..plen];
    let (s_chunks, s_rem) = src.as_chunks::<8>();
    let (d_chunks, d_rem) = spare.as_chunks_mut::<8>();
    for (sc, dc) in s_chunks.iter().zip(d_chunks.iter_mut()) {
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
        // SAFETY: `dc` is 8 contiguous `MaybeUninit<u8>` bytes; unaligned 8-byte write initializes all 8.
        unsafe {
            std::ptr::write_unaligned(dc.as_mut_ptr() as *mut u64, word);
        }
    }
    for (&s, d) in s_rem.iter().zip(d_rem.iter_mut()) {
        d.write(lut[s as usize]);
    }
    unsafe { out.set_len(plen) };
}

/// L1-resident 32 KiB tiled resolve + CRC-32 for `-t` mode (zero heap write traffic).
fn resolve_u16_lut_crc_tiled(src: &[u16], lut: &[u8; 65536]) -> u32 {
    let mut tile = [0u8; 32 * 1024];
    let mut crc = 0u32;
    for chunk in src.chunks(32 * 1024) {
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
    Failed,
}

/// High-speed bulk-copy marker decoder. Avoids per-byte branch checks for local matches
/// (`extend_from_within` for non-overlapping copies) and removes per-byte `unresolved_tail_pos`
/// tracking, checking for a marker-free trailing 32 KiB window only at block boundaries.
#[allow(clippy::too_many_arguments)]
fn decode_chunk_markers(
    data: &[u8],
    start_bit: usize,
    stop_bit: usize,
    is_last_chunk: bool,
    max_symbols: usize,
    check_early_handoff: bool,
    prefix: &mut Vec<u16>,
    max_win_dist: &mut u16,
    fixed: &(HuffTable, HuffTable),
) -> MarkerStep {
    *max_win_dist = 0;
    let mut br = FastBitReader::new(data, start_bit, stop_bit);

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
                    return MarkerStep::Failed;
                }
                prefix.reserve(bytes.len());
                for &b in bytes {
                    prefix.push(b as u16);
                }
            }
            1 | 2 => {
                let dyn_pair;
                let (ll, dist) = if btype == 1 {
                    (&fixed.0, &fixed.1)
                } else {
                    let Some(pair) = parse_dynamic_tables(&mut br) else {
                        return MarkerStep::Failed;
                    };
                    dyn_pair = pair;
                    (&dyn_pair.0, &dyn_pair.1)
                };
                loop {
                    let Some(sym) = ll.decode(&mut br) else {
                        return MarkerStep::Failed;
                    };
                    if sym < 256 {
                        if prefix.len() >= max_symbols {
                            return MarkerStep::Failed;
                        }
                        prefix.push(sym);
                    } else if sym == 256 {
                        break;
                    } else if sym <= 285 {
                        let li = (sym - 257) as usize;
                        let Some(eb) = br.read_bits(LEN_EXTRA[li] as u32) else {
                            return MarkerStep::Failed;
                        };
                        let length = LEN_BASE[li] as usize + eb as usize;
                        let Some(dsym) = dist.decode(&mut br) else {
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
                        let cur_len = prefix.len();
                        if cur_len + length > max_symbols {
                            return MarkerStep::Failed;
                        }
                        if distance <= cur_len {
                            let src_start = cur_len - distance;
                            if distance >= length {
                                prefix.extend_from_within(src_start..src_start + length);
                            } else {
                                prefix.reserve(length);
                                for i in 0..length {
                                    let v = prefix[src_start + i];
                                    prefix.push(v);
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
                                // Remaining bytes refer back into prefix starting at index 0.
                                for i in 0..rem {
                                    let v = prefix[i];
                                    prefix.push(v);
                                }
                            }
                        }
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

        // Autovectorized scan at block boundary: hand off to SIMD `zlib_rs::Inflate` if clean.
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

/// Fast two-pass candidate block-boundary scan:
/// 1. Byte-aligned `BTYPE=00` Stored-block scan returning the exact byte-aligned start bit
///    of the *following* block (eliminates Stored-block bit-offset ambiguity).
/// 2. Bit-level `BFINAL=0, BTYPE=10` Dynamic Huffman scan (if Pass 1 finds nothing).
fn find_candidate_block_start(
    window: &[u8],
    scan_end_bit: usize,
    total_window_bits: usize,
    fixed: &(HuffTable, HuffTable),
) -> Option<usize> {
    let mut probe = Vec::with_capacity(PROBE_MAX_SYMBOLS.min(WINDOW_SIZE + 512));
    let scan_end_byte = (scan_end_bit / 8).min(window.len().saturating_sub(4));

    // Pass 1: Byte-aligned Stored blocks (`LEN >= 1024`, `LEN ^ NLEN == 0xFFFF`).
    // Returns `next_bit = (b + 4 + len) * 8`, which is 100% exact and byte-aligned.
    for b in 1..scan_end_byte {
        let len = u16::from_le_bytes([window[b], window[b + 1]]);
        if len < 1024 {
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
        probe.clear();
        let mut _max_wd = 0u16;
        let step = decode_chunk_markers(
            window,
            next_bit,
            total_window_bits,
            false,
            PROBE_MAX_SYMBOLS,
            true,
            &mut probe,
            &mut _max_wd,
            fixed,
        );
        if matches!(step, MarkerStep::Cleared { .. })
            || verify_block_chain(window, next_bit, total_window_bits, fixed)
        {
            return Some(next_bit);
        }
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
        if parse_dynamic_tables(&mut br).is_none() {
            continue;
        }

        probe.clear();
        let mut _max_wd = 0u16;
        let step = decode_chunk_markers(
            window,
            bit,
            total_window_bits,
            false,
            PROBE_MAX_SYMBOLS,
            true,
            &mut probe,
            &mut _max_wd,
            fixed,
        );
        if matches!(step, MarkerStep::Cleared { .. })
            || verify_block_chain(window, bit, total_window_bits, fixed)
        {
            return Some(bit);
        }
    }
    None
}

/// Confirm a candidate interior block start by decoding through at least 2 consecutive
/// non-final valid blocks with at least 4096 decoded symbols, using O(1) memory.
fn verify_block_chain(
    window: &[u8],
    start_bit: usize,
    total_window_bits: usize,
    fixed: &(HuffTable, HuffTable),
) -> bool {
    let mut br = FastBitReader::new(window, start_bit, total_window_bits);
    let mut blocks_ok = 0usize;
    let mut total_syms = 0usize;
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
                if len == 0 || (len ^ nlen) != 0xFFFF {
                    return false;
                }
                if br.read_bytes_aligned(len as usize).is_none() {
                    return false;
                }
                total_syms += len as usize;
            }
            1 | 2 => {
                let dyn_pair;
                let (ll, dist) = if btype == 1 {
                    (&fixed.0, &fixed.1)
                } else {
                    let Some(pair) = parse_dynamic_tables(&mut br) else {
                        return false;
                    };
                    dyn_pair = pair;
                    (&dyn_pair.0, &dyn_pair.1)
                };
                let mut syms = 0usize;
                loop {
                    let Some(sym) = ll.decode(&mut br) else {
                        return false;
                    };
                    if sym < 256 {
                        syms += 1;
                    } else if sym == 256 {
                        break;
                    } else if sym <= 285 {
                        let li = (sym - 257) as usize;
                        if br.read_bits(LEN_EXTRA[li] as u32).is_none() {
                            return false;
                        }
                        let Some(dsym) = dist.decode(&mut br) else {
                            return false;
                        };
                        if dsym >= 30 {
                            return false;
                        }
                        if br.read_bits(DIST_EXTRA[dsym as usize] as u32).is_none() {
                            return false;
                        }
                        syms += 1;
                    } else {
                        return false;
                    }
                    if syms > 1_048_576 {
                        return false;
                    }
                }
                if syms == 0 {
                    return false;
                }
                total_syms += syms;
            }
            _ => return false,
        }
        blocks_ok += 1;
    }
    total_syms >= 4096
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

/// Persistent reusable slot across dynamic work-stealing waves.
struct WaveSlot {
    prefix: Vec<u16>,
    body: Vec<u8>,
    body_offset: usize,
    body_len: usize,
    out: Vec<u8>,
    out_offset: usize,
    out_len: usize,
    tail_u16: Vec<u16>,
    s0_tail: Vec<u8>,
    max_win_dist: u16,
    ok: bool,
    start_bit: usize,
    end_bit: usize,
    saw_bfinal: bool,
    prefix_crc: u32,
    body_crc: u32,
    used_direct: bool,
    slot0_overflow: bool,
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
            s0_tail: Vec::new(),
            max_win_dist: 0,
            ok: false,
            start_bit: 0,
            end_bit: 0,
            saw_bfinal: false,
            prefix_crc: 0,
            body_crc: 0,
            used_direct: false,
            slot0_overflow: false,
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
        self.s0_tail.clear();
        self.max_win_dist = 0;
        self.ok = false;
        self.saw_bfinal = false;
        self.prefix_crc = 0;
        self.body_crc = 0;
        self.used_direct = false;
        self.slot0_overflow = false;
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

#[derive(Clone, Copy)]
#[allow(clippy::large_enum_variant)]
enum WaveCmd {
    Decode {
        start_bits: [usize; 64],
        end_bits: [usize; 64],
        is_last: [bool; 64],
        w: usize,
        slot0_tail_len: usize,
    },
    Resolve {
        good_count: usize,
    },
    Done,
}

/// Barrier-synchronized parallel wave DEFLATE decoder with fast `u64` BitReader,
/// persistent worker pool (zero per-wave OS thread spawns), parallel marker resolution,
/// parallel CRC-32, recycled buffers, and overlapped writer.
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
    entry_name: &str,
    cancel: &AtomicBool,
    progress: Option<&AtomicU64>,
    mut on_chunk: F,
) -> Result<ParallelDeflateOutcome>
where
    F: FnMut(&[u8]) -> Result<()> + Send,
{
    if workers < 2 || shared_pool_cap < MIN_SHARED_POOL_BYTES || comp_size < MIN_CHUNK_COMP_BYTES * 2
    {
        return Ok(ParallelDeflateOutcome::FallbackToSerial);
    }
    let total_comp_bits = usize::try_from(comp_size.saturating_mul(8)).unwrap_or(usize::MAX);
    if total_comp_bits == usize::MAX {
        return Ok(ParallelDeflateOutcome::FallbackToSerial);
    }

    let target_comp = if uncomp_size > 0 {
        TARGET_CHUNK_UNCOMP_BYTES
            .saturating_mul(comp_size)
            .checked_div(uncomp_size)
            .unwrap_or(MIN_CHUNK_COMP_BYTES)
    } else {
        MIN_CHUNK_COMP_BYTES
    };
    let chunk_comp_bytes = target_comp.clamp(MIN_CHUNK_COMP_BYTES, MAX_CHUNK_COMP_BYTES);
    let num_targets = (comp_size / chunk_comp_bytes) as usize;
    if num_targets < 2 {
        return Ok(ParallelDeflateOutcome::FallbackToSerial);
    }
    let targets: Vec<u64> = (1..num_targets)
        .map(|i| (i as u64) * chunk_comp_bytes)
        .collect();

    let fixed = fixed_tables();
    let fixed_fast = fixed_fast_tables();
    let stage_a_t0 = Instant::now();

    // Stage A: parallel two-step block-boundary discovery (192 KiB first, 384 KiB on miss).
    let next_target = AtomicUsize::new(0);
    let found_bits: Mutex<Vec<usize>> = Mutex::new(Vec::with_capacity(targets.len()));
    let disc_workers = workers.min(targets.len());

    std::thread::scope(|s| {
        for _ in 0..disc_workers {
            let next_ref = &next_target;
            let targets_ref = &targets;
            let found_ref = &found_bits;
            let fixed_ref = &fixed;
            s.spawn(move || {
                let Ok(reader) = archive.open_worker_handle() else {
                    return;
                };
                let mut win = vec![0u8; SCAN_WINDOW_BYTES as usize];
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                    let Some(&start_byte) = targets_ref.get(idx) else {
                        break;
                    };
                    if start_byte + 16 >= comp_size {
                        continue;
                    }
                    let avail = (comp_size - start_byte).min(SCAN_WINDOW_BYTES) as usize;
                    let first_avail = avail.min(SCAN_FAST_BYTES);
                    if reader
                        .read_exact_at(data_offset + start_byte, &mut win[..first_avail])
                        .is_err()
                    {
                        continue;
                    }
                    let first_scan = (first_avail / 3).max(first_avail.min(64 * 1024));
                    if let Some(rel_bit) = find_candidate_block_start(
                        &win[..first_avail],
                        first_scan * 8,
                        first_avail * 8,
                        fixed_ref,
                    ) {
                        found_ref
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((start_byte as usize) * 8 + rel_bit);
                        continue;
                    }
                    if avail > first_avail {
                        if reader
                            .read_exact_at(
                                data_offset + start_byte + first_avail as u64,
                                &mut win[first_avail..avail],
                            )
                            .is_err()
                        {
                            continue;
                        }
                        let full_scan = avail / 2;
                        if let Some(rel_bit) = find_candidate_block_start(
                            &win[..avail],
                            full_scan * 8,
                            avail * 8,
                            fixed_ref,
                        ) {
                            found_ref
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .push((start_byte as usize) * 8 + rel_bit);
                        }
                    }
                }
            });
        }
    });

    if cancel.load(Ordering::Relaxed) {
        return Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
    }

    let num_targets_total = targets.len();
    let stage_a_ms = stage_a_t0.elapsed().as_secs_f64() * 1000.0;
    let mut raw_splits = found_bits.into_inner().unwrap_or_else(|e| e.into_inner());
    raw_splits.sort_unstable();
    raw_splits.dedup();

    let min_gap_bits = 32 * 1024 * 8;
    let mut splits = Vec::with_capacity(raw_splits.len() + 2);
    splits.push(0usize);
    for bit in raw_splits {
        if bit < total_comp_bits && bit.saturating_sub(*splits.last().unwrap()) >= min_gap_bits {
            splits.push(bit);
        }
    }
    splits.push(total_comp_bits);

    let mut num_chunks = splits.len() - 1;
    if num_chunks < 2 {
        return Ok(ParallelDeflateOutcome::FallbackToSerial);
    }

    // Budget wave_workers, dynamic work-stealing batch_size, and max_chunk_out_bytes
    // strictly inside `shared_pool_cap`.
    let mut wave_workers = workers.min(num_chunks);
    let (batch_size, max_chunk_out_bytes) = if skip_write {
        let mut batch = (wave_workers * 3).min(32).min(num_chunks);
        while batch > wave_workers
            && shared_pool_cap / (batch * 2 + wave_workers) < 8 * 1024 * 1024
        {
            batch = (batch - wave_workers).max(wave_workers);
        }
        let mut cap =
            (shared_pool_cap / (batch * 2 + wave_workers)).min(MAX_CHUNK_OUT_CAP_BYTES);
        while cap < 2 * 1024 * 1024 && wave_workers > 2 {
            wave_workers = (wave_workers / 2).max(2);
            batch = batch.min(wave_workers);
            cap = (shared_pool_cap / (batch * 2 + wave_workers)).min(MAX_CHUNK_OUT_CAP_BYTES);
        }
        (batch, cap)
    } else {
        let mut batch = (wave_workers * 3).min(32).min(num_chunks);
        while batch > wave_workers
            && shared_pool_cap / (batch * 2 + wave_workers * 2) < 7 * 1024 * 1024
        {
            batch = (batch - wave_workers).max(wave_workers);
        }
        let mut cap =
            (shared_pool_cap / (batch * 2 + wave_workers * 2)).min(MAX_CHUNK_OUT_CAP_BYTES);
        while cap < 2 * 1024 * 1024 && wave_workers > 2 {
            wave_workers = (wave_workers / 2).max(2);
            batch = batch.min(wave_workers);
            cap = (shared_pool_cap / (batch * 2 + wave_workers * 2)).min(MAX_CHUNK_OUT_CAP_BYTES);
        }
        (batch, cap)
    };
    if max_chunk_out_bytes < 512 * 1024 {
        return Ok(ParallelDeflateOutcome::FallbackToSerial);
    }
    // Scale `max_prefix_symbols` = `max_chunk_out_bytes` (so a full chunk fits in `prefix: Vec<u16>`).
    let max_prefix_symbols = max_chunk_out_bytes;
    // M1.3: Hard permit-backed cap on compressed read per worker slot (checked before resizing `comp_buf`).
    let per_worker_comp_budget = (shared_pool_cap / 4) / wave_workers.max(1);
    let max_comp_read = per_worker_comp_budget
        .saturating_sub(INPLACE_HEADROOM + INPLACE_TAILROOM)
        .clamp(MIN_COMP_READ_CAP_BYTES, MAX_CHUNK_COMP_BYTES as usize);

    let slots: Vec<Mutex<WaveSlot>> = (0..batch_size)
        .map(|_| Mutex::new(WaveSlot::new()))
        .collect();
    let mut readers: Vec<ArchiveReader> = Vec::with_capacity(wave_workers);
    for _ in 0..wave_workers {
        readers.push(archive.open_worker_handle()?);
    }
    let ordered_reader = archive.open_worker_handle()?;

    let win_before: Vec<Mutex<(Box<[u8; WINDOW_SIZE]>, usize)>> = (0..batch_size)
        .map(|_| Mutex::new((Box::new([0u8; WINDOW_SIZE]), 0usize)))
        .collect();
    let slot0_tail: Mutex<[u8; WINDOW_SIZE]> = Mutex::new([0u8; WINDOW_SIZE]);
    let cmd_mu: Mutex<WaveCmd> = Mutex::new(WaveCmd::Done);
    let decode_cursor = AtomicUsize::new(0);
    let resolve_cursor = AtomicUsize::new(1);
    let barrier = std::sync::Barrier::new(wave_workers + 1);

    let mut tail_window = [0u8; WINDOW_SIZE];
    let mut tail_len = 0usize;
    let mut running_crc = 0u32;
    let mut total_written = 0u64;
    let mut parallel_bytes = 0u64;
    let mut waves_run = 0usize;
    let mut recoveries = 0usize;
    let mut verified_bit = 0usize;
    let mut saw_real_stream_end = false;
    let mut outcome: Result<()> = Ok(());
    let debug_enabled = std::env::var("UNZIPPY_PAR_DEFLATE_DEBUG")
        .is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true"));
    let mut decode_ms = 0.0f64;
    let mut resolve_ms = 0.0f64;
    let mut writer_wait_ms = 0.0f64;
    let mut marker_bytes = 0u64;
    let mut direct_bytes = 0u64;

    // Dedicated writer thread (active only when `!skip_write`) overlaps Wave m disk I/O
    // with Wave m+1 parallel decode & resolve using 1 recycled wave vector.
    let (to_writer_tx, to_writer_rx) =
        std::sync::mpsc::sync_channel::<Vec<(Vec<u8>, usize)>>(1);
    let (recycled_tx, recycled_rx) =
        std::sync::mpsc::sync_channel::<Vec<(Vec<u8>, usize)>>(1);
    let mut spare_wave: Vec<(Vec<u8>, usize)> =
        (0..(batch_size * 2)).map(|_| (Vec::new(), 0usize)).collect();
    if !skip_write {
        let _ = recycled_tx.send(std::mem::take(&mut spare_wave));
    }

    let mut fallback_writer: Option<F> = None;
    let mut writer_err: Option<UnzippyError> = None;

    std::thread::scope(|s| {
        let writer_handle = if !skip_write {
            Some(s.spawn(move || -> (F, Option<UnzippyError>) {
                while let Ok(mut wave_bufs) = to_writer_rx.recv() {
                    for (b, off) in &mut wave_bufs {
                        if *off < b.len()
                            && let Err(e) = on_chunk(&b[*off..])
                        {
                            return (on_chunk, Some(e));
                        }
                        b.clear();
                        *off = 0;
                    }
                    let _ = recycled_tx.send(wave_bufs);
                }
                (on_chunk, None)
            }))
        } else {
            None
        };

        // Spawn `wave_workers` persistent threads ONCE for the entire entry.
        // Worker-local `comp_buf`, `inflate_in`, `LibdeflateDecoder` (and `work_out`/`work_body`
        // in `-t` mode) stay O(wave_workers) regardless of `batch_size`.
        let mut worker_handles = Vec::with_capacity(wave_workers);
        for reader in readers {
            let slots_ref = &slots;
            let wb_ref = &win_before;
            let s0_tail_ref = &slot0_tail;
            let cmd_ref = &cmd_mu;
            let dec_cur_ref = &decode_cursor;
            let res_cur_ref = &resolve_cursor;
            let bar_ref = &barrier;
            let fixed_fast_ref = &fixed_fast;

            worker_handles.push(s.spawn(move || {
                let Ok(mut ld) = LibdeflateDecoder::new() else {
                    loop {
                        bar_ref.wait();
                        let cur_cmd = *cmd_ref.lock().unwrap_or_else(|e| e.into_inner());
                        if matches!(cur_cmd, WaveCmd::Done) {
                            break;
                        }
                        bar_ref.wait();
                    }
                    return;
                };
                let mut comp_buf = Vec::new();
                let mut tiny_scratch = Vec::new();
                let mut work_out = Vec::new();
                let mut work_body = Vec::new();
                let mut lut_box = vec![0u8; 65536].into_boxed_slice();
                for (i, slot) in lut_box[..256].iter_mut().enumerate() {
                    *slot = i as u8;
                }

                loop {
                    bar_ref.wait();
                    let cur_cmd = *cmd_ref.lock().unwrap_or_else(|e| e.into_inner());
                    match cur_cmd {
                        WaveCmd::Done => break,
                        WaveCmd::Decode {
                            start_bits,
                            end_bits,
                            is_last: is_last_arr,
                            w,
                            slot0_tail_len,
                        } => loop {
                            let i = dec_cur_ref.fetch_add(1, Ordering::Relaxed);
                            if i >= w {
                                break;
                            }
                            let start_bit = start_bits[i];
                            let end_bit = end_bits[i];
                            let is_last = is_last_arr[i];

                            let start_byte = start_bit >> 3;
                            let end_byte_incl = if is_last {
                                (comp_size as usize).saturating_sub(1)
                            } else {
                                (end_bit >> 3).min((comp_size as usize).saturating_sub(1))
                            };
                            let read_len = end_byte_incl.saturating_sub(start_byte) + 1;
                            // M1.3: Enforce hard compressed-range cap before resizing `comp_buf`.
                            if read_len > max_comp_read {
                                let mut slot_guard =
                                    slots_ref[i].lock().unwrap_or_else(|e| e.into_inner());
                                slot_guard.reset();
                                slot_guard.start_bit = start_bit;
                                slot_guard.end_bit = end_bit;
                                slot_guard.slot0_overflow = true;
                                continue;
                            }
                            let buf_need = INPLACE_HEADROOM + read_len + INPLACE_TAILROOM;
                            if comp_buf.len() < buf_need {
                                comp_buf.resize(buf_need, 0);
                            }
                            let read_ok = reader
                                .read_exact_at(
                                    data_offset + start_byte as u64,
                                    &mut comp_buf[INPLACE_HEADROOM..INPLACE_HEADROOM + read_len],
                                )
                                .is_ok();

                            let mut slot_guard =
                                slots_ref[i].lock().unwrap_or_else(|e| e.into_inner());
                            let slot = &mut *slot_guard;
                            slot.reset();
                            slot.start_bit = start_bit;
                            slot.end_bit = end_bit;
                            if !read_ok {
                                continue;
                            }

                            if i == 0 {
                                let tail_guard =
                                    s0_tail_ref.lock().unwrap_or_else(|e| e.into_inner());
                                let dict = if slot0_tail_len == 0 {
                                    None
                                } else {
                                    Some(&tail_guard[..slot0_tail_len])
                                };
                                let out_vec = if skip_write { &mut work_out } else { &mut slot.out };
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
                                        slot.s0_tail.extend_from_slice(&slice[slice.len() - ttake..]);
                                        if skip_write {
                                            out_vec.clear();
                                        }
                                        slot.saw_bfinal = saw_bfinal;
                                        slot.used_direct = true;
                                        slot.ok = true;
                                    }
                                    InflateRangeResult::ExceededMaxOut => {
                                        slot.slot0_overflow = true;
                                    }
                                    InflateRangeResult::Failed => {}
                                }
                            } else {
                                let rel_start = start_bit - start_byte * 8;
                                let rel_end = end_bit - start_byte * 8;
                                let marker_step = decode_chunk_markers_fast(
                                    &comp_buf[INPLACE_HEADROOM..INPLACE_HEADROOM + read_len],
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
                                        let body_vec = if skip_write {
                                            &mut work_body
                                        } else {
                                            &mut slot.body
                                        };
                                        if let InflateRangeResult::Ok {
                                            saw_bfinal,
                                            out_offset,
                                        } = inflate_bit_range_inplace(
                                            &mut ld,
                                            &mut tiny_scratch,
                                            &mut comp_buf,
                                            read_len,
                                            start_byte,
                                            abs_handoff,
                                            end_bit,
                                            is_last,
                                            Some(&dict[..]),
                                            max_chunk_out_bytes,
                                            body_vec,
                                        ) {
                                            let bslice = &body_vec[out_offset..];
                                            slot.body_crc = crc32_whole(bslice);
                                            slot.body_offset = out_offset;
                                            slot.body_len = bslice.len();
                                            fill_tail_u16(&mut slot.tail_u16, &slot.prefix, bslice);
                                            if skip_write {
                                                body_vec.clear();
                                            }
                                            slot.saw_bfinal = saw_bfinal;
                                            slot.ok = true;
                                        }
                                    }
                                    MarkerStep::ReachedEnd {
                                        saw_bfinal,
                                        end_bit: rel_end_done,
                                    } => {
                                        slot.end_bit = start_byte * 8 + rel_end_done;
                                        slot.saw_bfinal = saw_bfinal;
                                        slot.extract_tail_u16_from(&[]);
                                        slot.ok = true;
                                    }
                                    MarkerStep::Failed => {}
                                }
                            }
                        },
                        WaveCmd::Resolve { good_count } => loop {
                            let i = res_cur_ref.fetch_add(1, Ordering::Relaxed);
                            if i >= good_count {
                                break;
                            }
                            let mut slot_guard =
                                slots_ref[i].lock().unwrap_or_else(|e| e.into_inner());
                            let slot = &mut *slot_guard;
                            let plen = slot.prefix.len();
                            if plen > 0 {
                                let wb_guard =
                                    wb_ref[i].lock().unwrap_or_else(|e| e.into_inner());
                                let wlen = wb_guard.1;
                                let win = &wb_guard.0[..wlen];
                                // M1.2 defense-in-depth: validate `max_win_dist <= wlen` ONCE outside
                                // the branchless 64 KiB LUT resolve loop.
                                let max_wd = slot.max_win_dist as usize;
                                if max_wd > wlen {
                                    slot.ok = false;
                                    continue;
                                }
                                let lut: &mut [u8; 65536] = (&mut *lut_box).try_into().unwrap();
                                if max_wd > 0 {
                                    let src_tail = &win[wlen - max_wd..wlen];
                                    let dst_lut = &mut lut[0x8000..0x8000 + max_wd];
                                    for (d, &b) in dst_lut.iter_mut().zip(src_tail.iter().rev()) {
                                        *d = b;
                                    }
                                }
                                if skip_write {
                                    slot.prefix_crc = resolve_u16_lut_crc_tiled(&slot.prefix, lut);
                                    slot.out_offset = 0;
                                    slot.out_len = plen;
                                } else {
                                    resolve_u16_lut_into_vec(&slot.prefix, &mut slot.out, lut);
                                    slot.prefix_crc = crc32_whole(&slot.out);
                                    slot.out_offset = 0;
                                    slot.out_len = plen;
                                }
                            }
                        },
                    }
                    bar_ref.wait();
                }
            }));
        }

        let mut wave_start = 0usize;
        let max_cmd_w = batch_size.min(MAX_WAVE_BATCH);
        while wave_start < num_chunks {
            if cancel.load(Ordering::Relaxed) {
                outcome = Err(UnzippyError::runtime_entry(entry_name, "cancelled"));
                break;
            }
            let w = (num_chunks - wave_start).min(max_cmd_w);
            waves_run += 1;

            let mut start_bits = [0usize; 64];
            let mut end_bits = [0usize; 64];
            let mut is_last_arr = [false; 64];
            for j in 0..w {
                let k = wave_start + j;
                start_bits[j] = splits[k];
                end_bits[j] = splits[k + 1];
                is_last_arr[j] = k == num_chunks - 1;
            }

            // Phase 1: Dynamic work-stealing Decode across `w` chunks on `wave_workers` threads.
            if tail_len > 0 {
                let mut s0 = slot0_tail.lock().unwrap_or_else(|e| e.into_inner());
                s0[..tail_len].copy_from_slice(&tail_window[..tail_len]);
            }
            decode_cursor.store(0, Ordering::Relaxed);
            *cmd_mu.lock().unwrap_or_else(|e| e.into_inner()) = WaveCmd::Decode {
                start_bits,
                end_bits,
                is_last: is_last_arr,
                w,
                slot0_tail_len: tail_len,
            };
            let dec_t0 = if debug_enabled { Some(Instant::now()) } else { None };
            barrier.wait(); // start Decode
            barrier.wait(); // wait for Decode completion
            if let Some(t) = dec_t0 {
                decode_ms += t.elapsed().as_secs_f64() * 1000.0;
            }

            // Phase 2: Main thread propagates only the <= 32 KiB tail windows across `0..w`.
            let mut good_count = 0usize;
            let mut resolve_tmp = [0u8; WINDOW_SIZE];
            let mut wave_hit_bfinal = false;
            let mut wave_end_bit = verified_bit;

            for i in 0..w {
                let slot = slots[i].lock().unwrap_or_else(|e| e.into_inner());
                if !slot.ok || slot.start_bit != verified_bit {
                    break;
                }
                if i == 0 {
                    if slot.used_direct {
                        update_tail_window(&mut tail_window, &mut tail_len, &slot.s0_tail);
                    }
                    verified_bit = slot.end_bit;
                    wave_end_bit = slot.end_bit;
                    good_count += 1;
                    if slot.saw_bfinal {
                        wave_hit_bfinal = true;
                        break;
                    }
                    continue;
                }

                {
                    let mut wb = win_before[i].lock().unwrap_or_else(|e| e.into_inner());
                    wb.0.copy_from_slice(&tail_window);
                    wb.1 = tail_len;
                }

                if (slot.max_win_dist as usize) > tail_len {
                    break;
                }

                let tlen_u16 = slot.tail_u16.len();
                let mut marker_ok = true;
                for (dst, &sym) in resolve_tmp[..tlen_u16].iter_mut().zip(&slot.tail_u16) {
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
                    break;
                }
                update_tail_window(&mut tail_window, &mut tail_len, &resolve_tmp[..tlen_u16]);
                verified_bit = slot.end_bit;
                wave_end_bit = slot.end_bit;
                good_count += 1;
                if slot.saw_bfinal {
                    wave_hit_bfinal = true;
                    break;
                }
            }

            // Phase 3: Dynamic work-stealing Resolve `prefix -> out` & CRC-32 across `1..good_count`.
            if good_count > 1 {
                resolve_cursor.store(1, Ordering::Relaxed);
                *cmd_mu.lock().unwrap_or_else(|e| e.into_inner()) = WaveCmd::Resolve { good_count };
                let res_t0 = if debug_enabled { Some(Instant::now()) } else { None };
                barrier.wait(); // start Resolve
                barrier.wait(); // wait for Resolve completion
                if let Some(t) = res_t0 {
                    resolve_ms += t.elapsed().as_secs_f64() * 1000.0;
                }
            }

            // Phase 4: O(1) crc32_combine, size checks, and overlapped wave send.
            let mut size_err = false;
            let mut wave_bytes = 0u64;
            for slot_mu in &slots[..good_count] {
                let slot = slot_mu.lock().unwrap_or_else(|e| e.into_inner());
                if !slot.ok {
                    outcome = Err(UnzippyError::runtime_entry(
                        entry_name,
                        "DEFLATE prefix marker out of bounds during resolve",
                    ));
                    size_err = true;
                    break;
                }
                let chunk_bytes = slot.out_len as u64 + slot.body_len as u64;
                let Some(next_total) = total_written.checked_add(chunk_bytes) else {
                    outcome = Err(UnzippyError::runtime_entry(entry_name, "output size overflow"));
                    size_err = true;
                    break;
                };
                if next_total > uncomp_size {
                    outcome = Err(UnzippyError::runtime_entry(
                        entry_name,
                        format!("DEFLATE stream exceeds declared uncompressed size {uncomp_size}"),
                    ));
                    size_err = true;
                    break;
                }
                total_written = next_total;
                wave_bytes += chunk_bytes;
                if slot.out_len > 0 {
                    if debug_enabled {
                        if slot.used_direct {
                            direct_bytes += slot.out_len as u64;
                        } else {
                            marker_bytes += slot.out_len as u64;
                        }
                    }
                    running_crc =
                        crc32_combine(running_crc, slot.prefix_crc, slot.out_len as u64);
                }
                if slot.body_len > 0 {
                    if debug_enabled {
                        direct_bytes += slot.body_len as u64;
                    }
                    running_crc = crc32_combine(running_crc, slot.body_crc, slot.body_len as u64);
                }
            }
            if size_err {
                break;
            }
            if good_count >= 2 {
                parallel_bytes += wave_bytes;
            }
            if let Some(p) = progress
                && wave_bytes > 0
            {
                p.fetch_add(wave_bytes, Ordering::Relaxed);
            }

            if !skip_write && good_count > 0 {
                let ww_t0 = if debug_enabled { Some(Instant::now()) } else { None };
                let Ok(mut wave_bufs) = recycled_rx.recv() else {
                    break;
                };
                if let Some(t) = ww_t0 {
                    writer_wait_ms += t.elapsed().as_secs_f64() * 1000.0;
                }
                for (i, slot_mu) in slots[..good_count].iter().enumerate() {
                    let mut slot = slot_mu.lock().unwrap_or_else(|e| e.into_inner());
                    std::mem::swap(&mut wave_bufs[i * 2].0, &mut slot.out);
                    wave_bufs[i * 2].1 = slot.out_offset;
                    slot.out_offset = 0;
                    std::mem::swap(&mut wave_bufs[i * 2 + 1].0, &mut slot.body);
                    wave_bufs[i * 2 + 1].1 = slot.body_offset;
                    slot.body_offset = 0;
                }
                if to_writer_tx.send(wave_bufs).is_err() {
                    break;
                }
            }

            if wave_hit_bfinal {
                saw_real_stream_end = true;
                if wave_end_bit.div_ceil(8) != comp_size as usize {
                    outcome = Err(UnzippyError::runtime_entry(
                        entry_name,
                        format!(
                            "trailing compressed data: consumed {} of {comp_size} bytes",
                            wave_end_bit.div_ceil(8)
                        ),
                    ));
                }
                break;
            }

            if good_count == w {
                wave_start += w;
            } else if good_count > 0 {
                // Advance past the verified prefix so the failing chunk becomes Slot 0 next wave.
                wave_start += good_count;
            } else {
                // `good_count == 0`: Slot 0 failed on `[verified_bit .. splits[wave_start + 1]]`.
                if wave_start + 1 >= num_chunks || recoveries >= MAX_WAVE_RECOVERIES {
                    break;
                }
                let s0_overflow = slots[0]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .slot0_overflow;
                if s0_overflow {
                    let lo_bit = verified_bit;
                    let hi_bit = splits[wave_start + 1];
                    let mid_byte = ((lo_bit + hi_bit) / 2) >> 3;
                    let avail = (comp_size.saturating_sub(mid_byte as u64)).min(SCAN_WINDOW_BYTES) as usize;
                    let mut inserted = false;
                    if avail >= 32 {
                        let mut win = vec![0u8; avail];
                        if ordered_reader
                            .read_exact_at(data_offset + mid_byte as u64, &mut win)
                            .is_ok()
                        {
                            let scan_bytes = (avail / 2).max(avail.min(32 * 1024));
                            if let Some(rel_bit) =
                                find_candidate_block_start(&win, scan_bytes * 8, avail * 8, &fixed)
                            {
                                let mid_bit = mid_byte * 8 + rel_bit;
                                if mid_bit > lo_bit + min_gap_bits
                                    && mid_bit + min_gap_bits < hi_bit
                                {
                                    splits.insert(wave_start + 1, mid_bit);
                                    num_chunks += 1;
                                    recoveries += 1;
                                    inserted = true;
                                }
                            }
                        }
                    }
                    if !inserted {
                        break;
                    }
                } else {
                    // False-positive split at `splits[wave_start + 1]`; drop it and keep going.
                    splits.remove(wave_start + 1);
                    num_chunks -= 1;
                    recoveries += 1;
                }
            }
        }

        // Shut down all persistent workers cleanly before joining.
        *cmd_mu.lock().unwrap_or_else(|e| e.into_inner()) = WaveCmd::Done;
        barrier.wait();
        for wh in worker_handles {
            let _ = wh.join();
        }

        // Close writer channel and reclaim `on_chunk` (plus any writer error).
        drop(to_writer_tx);
        drop(recycled_rx);
        if let Some(wh) = writer_handle {
            let (cb, werr) = wh.join().unwrap_or_else(|_| {
                panic!("parallel DEFLATE writer thread panicked")
            });
            fallback_writer = Some(cb);
            writer_err = werr;
        }
    });

    if let Some(e) = writer_err {
        return Err(e);
    }
    outcome?;

    // If a wave stopped early (false split or oversized chunk), stream ONCE from `verified_bit` to EOF.
    let seq_before = total_written;
    if !saw_real_stream_end {
        if skip_write {
            let mut noop = |_s: &[u8]| Ok(());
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
                &mut noop,
            )?;
        } else {
            let mut cb = fallback_writer.expect("writer reclaimed");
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
                &mut cb,
            )?;
        }
    }
    let seq_bytes = total_written.saturating_sub(seq_before);

    if debug_enabled {
        let mib = 1024.0 * 1024.0;
        eprint!("\r\x1b[K");
        eprintln!(
            "par_deflate: targets={} splits={} waves={} batch={} recoveries={} par_mib={:.1} seq_mib={:.1} max_chunk_mib={:.1} stage_a_ms={:.1} decode_ms={:.1} resolve_ms={:.1} writer_wait_ms={:.1} marker_mib={:.1} direct_mib={:.1}",
            num_targets_total,
            num_chunks,
            waves_run,
            batch_size,
            recoveries,
            parallel_bytes as f64 / mib,
            seq_bytes as f64 / mib,
            max_chunk_out_bytes as f64 / mib,
            stage_a_ms,
            decode_ms,
            resolve_ms,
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
        workers_used: if parallel_bytes > 0 { wave_workers } else { 1 },
    })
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
        let real_end_bit = match decode_chunk_markers(
            &comp,
            0,
            total_bits,
            true,
            payload.len() + 16,
            false,
            &mut Vec::new(),
            &mut 0u16,
            &fixed_tables(),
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
        let fixed = fixed_tables();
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

            let got = find_candidate_block_start(
                &raw_stream,
                (expected_next_bit / 8).min(raw_stream.len()) * 8,
                raw_stream.len() * 8,
                &fixed,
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
        let fixed = fixed_tables();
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
        let step = decode_chunk_markers(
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

        let mut lut_box = vec![0u8; 65536].into_boxed_slice();
        for (i, slot) in lut_box[..256].iter_mut().enumerate() {
            *slot = i as u8;
        }
        let lut: &mut [u8; 65536] = (&mut *lut_box).try_into().unwrap();
        let mw = max_wd as usize;
        for (d, &b) in lut[0x8000..0x8000 + mw]
            .iter_mut()
            .zip(dict[dict.len() - mw..].iter().rev())
        {
            *d = b;
        }

        let mut resolved = Vec::new();
        resolve_u16_lut_into_vec(&prefix, &mut resolved, lut);
        assert_eq!(resolved, expected);
        assert_eq!(crc32_whole(&resolved), expected_crc);
        assert_eq!(resolve_u16_lut_crc_tiled(&prefix, lut), expected_crc);
    }
}
