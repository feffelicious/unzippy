#![allow(dead_code)]

use libdeflate_sys::{
    libdeflate_alloc_decompressor, libdeflate_crc32, libdeflate_deflate_decompress_ex,
    libdeflate_decompressor, libdeflate_free_decompressor,
    libdeflate_result_LIBDEFLATE_INSUFFICIENT_SPACE, libdeflate_result_LIBDEFLATE_SUCCESS,
};
use std::ffi::c_void;
use std::ptr::NonNull;

pub const WINDOW_SIZE: usize = 32 * 1024;
pub const INPLACE_HEADROOM: usize = WINDOW_SIZE + 64;
pub const INPLACE_TAILROOM: usize = SENTINEL.len() + 8;
pub const SENTINEL: [u8; 4] = [0x55, 0x33, 0x69, 0x4B];
pub const MARKER_BIT: u16 = 0x8000;
pub const LUT_LEN: usize = 65536;
pub const RESOLVE_TILE_BYTES: usize = 32 * 1024;
pub const EARLY_HANDOFF_MIN_COMP_BITS: usize = 16 * 1024 * 8;
pub const SCAN_FAST_BYTES: usize = 192 * 1024;
pub const SCAN_WINDOW_BYTES: usize = 384 * 1024;
pub const MAX_CONSECUTIVE_EMPTY_STORED: usize = 64;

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

const FAST_LL_BITS: u32 = 10;
const FAST_LL_SIZE: usize = 1 << FAST_LL_BITS;
const FAST_DIST_BITS: u32 = 9;
const FAST_DIST_SIZE: usize = 1 << FAST_DIST_BITS;

#[inline]
pub fn crc32_whole(data: &[u8]) -> u32 {
    unsafe { libdeflate_crc32(0, data.as_ptr() as *const c_void, data.len()) }
}

#[inline]
pub fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    unsafe { libdeflate_crc32(crc, data.as_ptr() as *const c_void, data.len()) }
}

pub struct LibdeflateDecoder {
    ptr: NonNull<libdeflate_decompressor>,
}
unsafe impl Send for LibdeflateDecoder {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawDecompressStatus {
    Ok { actual_in: usize, actual_out: usize },
    InsufficientSpace,
    BadData,
}

impl LibdeflateDecoder {
    pub fn new() -> Self {
        let ptr = NonNull::new(unsafe { libdeflate_alloc_decompressor() }).expect("alloc libdeflate");
        Self { ptr }
    }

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
        let mut actual_in = 0usize;
        let mut actual_out = 0usize;
        let res = unsafe {
            libdeflate_deflate_decompress_ex(
                self.ptr.as_ptr(),
                input.as_ptr() as *const c_void,
                input.len(),
                out.spare_capacity_mut().as_mut_ptr() as *mut c_void,
                max_out,
                &mut actual_in,
                &mut actual_out,
            )
        };
        if res == libdeflate_result_LIBDEFLATE_SUCCESS {
            unsafe { out.set_len(actual_out) };
            RawDecompressStatus::Ok {
                actual_in,
                actual_out,
            }
        } else if res == libdeflate_result_LIBDEFLATE_INSUFFICIENT_SPACE {
            RawDecompressStatus::InsufficientSpace
        } else {
            RawDecompressStatus::BadData
        }
    }
}

impl Drop for LibdeflateDecoder {
    fn drop(&mut self) {
        unsafe { libdeflate_free_decompressor(self.ptr.as_ptr()) };
    }
}

pub struct SmallBitWriter {
    pub buf: [u8; 16],
    pub bit_pos: usize,
}

impl SmallBitWriter {
    pub fn new() -> Self {
        Self {
            buf: [0u8; 16],
            bit_pos: 0,
        }
    }

    #[inline]
    pub fn write_bits(&mut self, val: u32, count: u8) {
        for i in 0..count {
            let bit = ((val >> i) & 1) as u8;
            let byte_idx = self.bit_pos >> 3;
            let bit_idx = self.bit_pos & 7;
            self.buf[byte_idx] |= bit << bit_idx;
            self.bit_pos += 1;
        }
    }

    fn write_empty_fixed_block(&mut self) {
        self.write_bits(0b010, 3);
        self.write_bits(0, 7);
    }

    fn write_empty_dynamic_block(&mut self) {
        self.write_bits(0b100, 3);
        self.write_bits(0, 5);
        self.write_bits(0, 5);
        self.write_bits(15, 4);
        let mut cl = [0u8; 19];
        cl[2] = 1;
        cl[3] = 2;
        cl[17] = 2;
        for len in cl {
            self.write_bits(len as u32, 3);
        }
        self.write_bits(0, 1);
        self.write_bits(127, 7);
        self.write_bits(0, 1);
        self.write_bits(107, 7);
        self.write_bits(0b11, 2);
        self.write_bits(0b01, 2);
        self.write_bits(0, 1);
    }
}

pub fn build_align_prefix(bit_in_byte: u8, first_byte: u8) -> ([u8; 16], usize) {
    let b = bit_in_byte & 7;
    if b == 0 {
        return ([0u8; 16], 0);
    }
    let mut bw = SmallBitWriter::new();
    let (dyn_cnt, fix_cnt) = match b {
        1 => (1, 1),
        2 => (0, 1),
        3 => (1, 2),
        4 => (0, 2),
        5 => (1, 3),
        6 => (0, 3),
        7 => (1, 0),
        _ => unreachable!(),
    };
    for _ in 0..dyn_cnt {
        bw.write_empty_dynamic_block();
    }
    for _ in 0..fix_cnt {
        bw.write_empty_fixed_block();
    }
    let last_idx = bw.bit_pos >> 3;
    let keep_mask = !((1u8 << b) - 1);
    bw.buf[last_idx] |= first_byte & keep_mask;
    (bw.buf, last_idx + 1)
}

pub fn write_sentinel_bits(bw: &mut SmallBitWriter) {
    bw.write_bits(0b011, 3);
    for &lit in &SENTINEL {
        bw.write_bits((48u8 + lit).reverse_bits() as u32, 8);
    }
    bw.write_bits(0, 7);
}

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

pub struct FastBitReader<'a> {
    data: &'a [u8],
    pub byte_pos: usize,
    pub bitbuf: u64,
    pub bits_in_buf: u32,
    end_bit: usize,
}

impl<'a> FastBitReader<'a> {
    #[inline]
    pub fn new(data: &'a [u8], start_bit: usize, end_bit: usize) -> Self {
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
            self.bitbuf |= u64::from_le_bytes(tmp) << self.bits_in_buf;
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
    pub fn bit_pos(&self) -> usize {
        self.byte_pos * 8 - self.bits_in_buf as usize
    }

    #[inline(always)]
    pub fn bits_left(&self) -> usize {
        self.end_bit.saturating_sub(self.bit_pos())
    }

    #[inline(always)]
    fn drop_bits(&mut self, count: u32) {
        self.bitbuf >>= count;
        self.bits_in_buf -= count;
    }

    #[inline(always)]
    pub fn read_bits(&mut self, count: u32) -> Option<u32> {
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
    pub fn align_to_byte(&mut self) -> Option<u8> {
        let rem = self.bit_pos() & 7;
        if rem == 0 {
            return Some(0);
        }
        Some(self.read_bits((8 - rem) as u32)? as u8)
    }

    #[inline]
    pub fn read_u16_aligned(&mut self) -> Option<u16> {
        if self.bits_left() < 16 {
            return None;
        }
        let b = self.bit_pos() >> 3;
        let v = u16::from_le_bytes([self.data[b], self.data[b + 1]]);
        self.set_bit_pos((b + 2) * 8);
        Some(v)
    }

    #[inline]
    pub fn read_bytes_aligned(&mut self, len: usize) -> Option<&'a [u8]> {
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
                max_bits = max_bits.max(l);
                total_syms += 1;
            }
        }
        if total_syms == 0 {
            return None;
        }
        let mut left = 1i32;
        for &c in counts.iter().skip(1) {
            left = (left << 1) - c as i32;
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
            max_bits = max_bits.max(l);
            total_syms += 1;
        }
    }
    if total_syms == 0 {
        return allow_empty;
    }
    let mut left = 1i32;
    for &c in counts.iter().skip(1) {
        left = (left << 1) - c as i32;
        if left < 0 {
            return false;
        }
    }
    left == 0 || (allow_single_code && total_syms == 1 && max_bits == 1)
}

#[derive(Clone, Copy, Debug)]
pub enum ParseDynErr {
    Header,
    ClTable,
    Lengths,
    EobZero,
    Kraft,
}

#[inline(always)]
pub fn parse_dynamic_lengths_detailed(
    br: &mut FastBitReader<'_>,
) -> Result<([u8; 316], usize, usize), ParseDynErr> {
    let hlit = br.read_bits(5).ok_or(ParseDynErr::Header)? as usize + 257;
    let hdist = br.read_bits(5).ok_or(ParseDynErr::Header)? as usize + 1;
    let hclen = br.read_bits(4).ok_or(ParseDynErr::Header)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return Err(ParseDynErr::Header);
    }
    let mut cl_lens = [0u8; 19];
    for &idx in CL_ORDER.iter().take(hclen) {
        cl_lens[idx] = br.read_bits(3).ok_or(ParseDynErr::Header)? as u8;
    }
    let cl_table = ClTable::build(&cl_lens).ok_or(ParseDynErr::ClTable)?;
    let total = hlit + hdist;
    let mut lens = [0u8; 316];
    let mut i = 0usize;
    while i < total {
        let sym = cl_table.decode(br).ok_or(ParseDynErr::Lengths)?;
        match sym {
            0..=15 => {
                lens[i] = sym;
                i += 1;
            }
            16 => {
                if i == 0 {
                    return Err(ParseDynErr::Lengths);
                }
                let rep = br.read_bits(2).ok_or(ParseDynErr::Lengths)? as usize + 3;
                if i + rep > total {
                    return Err(ParseDynErr::Lengths);
                }
                let prev = lens[i - 1];
                lens[i..i + rep].fill(prev);
                i += rep;
            }
            17 => {
                let rep = br.read_bits(3).ok_or(ParseDynErr::Lengths)? as usize + 3;
                if i + rep > total {
                    return Err(ParseDynErr::Lengths);
                }
                lens[i..i + rep].fill(0);
                i += rep;
            }
            18 => {
                let rep = br.read_bits(7).ok_or(ParseDynErr::Lengths)? as usize + 11;
                if i + rep > total {
                    return Err(ParseDynErr::Lengths);
                }
                lens[i..i + rep].fill(0);
                i += rep;
            }
            _ => return Err(ParseDynErr::Lengths),
        }
    }
    if lens[256] == 0 {
        return Err(ParseDynErr::EobZero);
    }
    if !is_valid_huffman_lengths(&lens[..hlit], true, false)
        || !is_valid_huffman_lengths(&lens[hlit..total], true, true)
    {
        return Err(ParseDynErr::Kraft);
    }
    Ok((lens, hlit, total))
}

#[inline(always)]
fn parse_dynamic_lengths(br: &mut FastBitReader<'_>) -> Option<([u8; 316], usize, usize)> {
    parse_dynamic_lengths_detailed(br).ok()
}

pub struct FastLLTable {
    primary: [u32; FAST_LL_SIZE],
    max_bits: u8,
    counts: [u16; 16],
    symbols: [u16; 288],
    first_code: [u32; 16],
    first_sym: [usize; 16],
}

impl FastLLTable {
    pub fn build(lengths: &[u8], allow_single_code: bool) -> Option<Self> {
        let mut counts = [0u16; 16];
        let mut max_bits = 0u8;
        let mut total_syms = 0usize;
        for &l in lengths {
            if l > 15 {
                return None;
            }
            if l > 0 {
                counts[l as usize] += 1;
                max_bits = max_bits.max(l);
                total_syms += 1;
            }
        }
        if total_syms == 0 {
            return None;
        }
        let mut left = 1i32;
        for &c in counts.iter().skip(1) {
            left = (left << 1) - c as i32;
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

pub struct FastDistTable {
    primary: [u32; FAST_DIST_SIZE],
    max_bits: u8,
    counts: [u16; 16],
    symbols: [u16; 32],
    first_code: [u32; 16],
    first_sym: [usize; 16],
}

impl FastDistTable {
    pub fn build(lengths: &[u8], allow_single_code: bool, allow_empty: bool) -> Option<Self> {
        let mut counts = [0u16; 16];
        let mut max_bits = 0u8;
        let mut total_syms = 0usize;
        for &l in lengths {
            if l > 15 {
                return None;
            }
            if l > 0 {
                counts[l as usize] += 1;
                max_bits = max_bits.max(l);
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
        let mut left = 1i32;
        for &c in counts.iter().skip(1) {
            left = (left << 1) - c as i32;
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

pub fn fixed_fast_tables() -> (FastLLTable, FastDistTable) {
    let mut ll = [0u8; 288];
    ll[0..=143].fill(8);
    ll[144..=255].fill(9);
    ll[256..=279].fill(7);
    ll[280..=287].fill(8);
    let d = [5u8; 32];
    (
        FastLLTable::build(&ll, false).unwrap(),
        FastDistTable::build(&d, false, false).unwrap(),
    )
}

fn parse_dynamic_fast_tables(br: &mut FastBitReader<'_>) -> Option<(FastLLTable, FastDistTable)> {
    let (lens, hlit, total) = parse_dynamic_lengths(br)?;
    let ll = FastLLTable::build(&lens[..hlit], true)?;
    let dist = FastDistTable::build(&lens[hlit..total], true, true)?;
    Some((ll, dist))
}

#[inline(always)]
fn push_match_u16(prefix: &mut Vec<u16>, max_win_dist: &mut u16, distance: usize, length: usize) {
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

#[inline]
fn ensure_fast_prefix_cap(prefix: &mut Vec<u16>, max_symbols: usize) {
    let cur = prefix.len();
    if cur.saturating_add(288) > max_symbols || prefix.capacity().saturating_sub(cur) >= 288 {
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

#[inline]
fn ensure_prefix_cap_bounded(prefix: &mut Vec<u16>, need_extra: usize, max_symbols: usize) {
    let cur = prefix.len();
    let need_total = cur.saturating_add(need_extra);
    if prefix.capacity() >= need_total {
        return;
    }
    let target = need_total.min(max_symbols.saturating_add(16));
    if target > prefix.capacity() {
        prefix.reserve_exact(target - cur);
    }
}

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

pub enum MarkerStep {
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
                        let eb = match br.read_bits(LEN_EXTRA[li] as u32) {
                            Some(v) => v,
                            None => return MarkerStep::Failed,
                        };
                        let length = LEN_BASE[li] as usize + eb as usize;
                        let Some(dsym) = dist.decode_checked(&mut br) else {
                            return MarkerStep::Failed;
                        };
                        if dsym >= 30 {
                            return MarkerStep::Failed;
                        }
                        let di = dsym as usize;
                        let deb = match br.read_bits(DIST_EXTRA[di] as u32) {
                            Some(v) => v,
                            None => return MarkerStep::Failed,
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
pub fn decode_chunk_markers_fast(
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
    if std::arch::is_x86_feature_detected!("bmi2") {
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

pub fn make_lut() -> Box<[u8; LUT_LEN]> {
    let mut b = vec![0u8; LUT_LEN].into_boxed_slice();
    for (i, slot) in b[..256].iter_mut().enumerate() {
        *slot = i as u8;
    }
    b.try_into().unwrap()
}

pub fn fill_lut(lut: &mut [u8; LUT_LEN], win: &[u8], max_win_dist: u16) {
    let max_wd = max_win_dist as usize;
    if max_wd > 0 {
        let src_tail = &win[win.len() - max_wd..];
        let dst_lut = &mut lut[0x8000..0x8000 + max_wd];
        for (d, &b) in dst_lut.iter_mut().zip(src_tail.iter().rev()) {
            *d = b;
        }
    }
}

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

pub fn resolve_u16_lut_into_vec_crc(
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
    for (s_tile, d_tile) in src
        .chunks(RESOLVE_TILE_BYTES)
        .zip(spare.chunks_mut(RESOLVE_TILE_BYTES))
    {
        unsafe {
            #[cfg(target_arch = "x86_64")]
            if !has_markers && std::arch::is_x86_feature_detected!("avx2") {
                narrow_u16_clean_avx2(s_tile, d_tile.as_mut_ptr() as *mut u8);
            } else {
                resolve_u16_scalar_raw(s_tile, d_tile.as_mut_ptr() as *mut u8, lut);
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                let _ = has_markers;
                resolve_u16_scalar_raw(s_tile, d_tile.as_mut_ptr() as *mut u8, lut);
            }
        }
        let init_tile =
            unsafe { std::slice::from_raw_parts(d_tile.as_ptr() as *const u8, d_tile.len()) };
        crc = crc32_update(crc, init_tile);
    }
    unsafe { out.set_len(plen) };
    crc
}

pub fn resolve_u16_lut_crc_tiled(src: &[u16], lut: &[u8; LUT_LEN], has_markers: bool) -> u32 {
    let mut tile = [0u8; RESOLVE_TILE_BYTES];
    let mut crc = 0u32;
    for chunk in src.chunks(RESOLVE_TILE_BYTES) {
        let n = chunk.len();
        unsafe {
            #[cfg(target_arch = "x86_64")]
            if !has_markers && std::arch::is_x86_feature_detected!("avx2") {
                narrow_u16_clean_avx2(chunk, tile.as_mut_ptr());
            } else {
                resolve_u16_scalar_raw(chunk, tile.as_mut_ptr(), lut);
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                let _ = has_markers;
                resolve_u16_scalar_raw(chunk, tile.as_mut_ptr(), lut);
            }
        }
        crc = crc32_update(crc, &tile[..n]);
    }
    crc
}

pub fn is_stored_start_independent(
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
        if stored_bytes >= WINDOW_SIZE || bfinal != 0 {
            return true;
        }
    }
}

#[inline(always)]
pub fn decode_huff_block_verify(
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
                    return if tokens > 0 { Some((tokens, out_bytes)) } else { None };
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
                    return if tokens > 0 { Some((tokens, out_bytes)) } else { None };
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
                return if tokens > 0 { Some((tokens, out_bytes)) } else { None };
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

#[inline(always)]
pub fn verify_block_chain_fast(
    window: &[u8],
    start_bit: usize,
    total_window_bits: usize,
    first_dyn: Option<(&FastLLTable, &FastDistTable, FastBitReader<'_>)>,
    fixed_fast: &(FastLLTable, FastDistTable),
) -> bool {
    let safe_end_byte = total_window_bits.min(window.len().saturating_mul(8)) >> 3;
    let mut blocks_ok = 0usize;
    let mut total_out = 0usize;
    let mut clean_bytes = 0usize;
    let mut consecutive_empty = 0usize;

    let mut br = if let Some((ll, dist, mut dyn_br)) = first_dyn {
        let Some((_t, out_bytes)) =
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
                let Some((_t, out_bytes)) =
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
            return true;
        }
    }
    total_out >= 4096
}

pub fn scan_stored_block_start(
    window: &[u8],
    scan_end_bit: usize,
    total_window_bits: usize,
    fixed_fast: &(FastLLTable, FastDistTable),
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
        let next_bit = (b + 4 + len as usize) * 8;
        if next_bit + 16 >= total_window_bits {
            continue;
        }
        if verify_block_chain_fast(window, next_bit, total_window_bits, None, fixed_fast) {
            return Some(next_bit);
        }
    }
    None
}

#[inline(always)]
fn find_candidate_block_start_impl(
    window: &[u8],
    scan_end_bit: usize,
    total_window_bits: usize,
    fixed_fast: &(FastLLTable, FastDistTable),
    skip_stored_pass: bool,
) -> Option<usize> {
    if !skip_stored_pass
        && let Some(bit) = scan_stored_block_start(window, scan_end_bit, total_window_bits, fixed_fast)
    {
        return Some(bit);
    }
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
        ) {
            return Some(bit);
        }
    }
    if skip_stored_pass {
        return scan_stored_block_start(window, scan_end_bit, total_window_bits, fixed_fast);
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
) -> Option<usize> {
    find_candidate_block_start_impl(
        window,
        scan_end_bit,
        total_window_bits,
        fixed_fast,
        skip_stored_pass,
    )
}

pub fn find_candidate_block_start(
    window: &[u8],
    scan_end_bit: usize,
    total_window_bits: usize,
    fixed_fast: &(FastLLTable, FastDistTable),
    skip_stored_pass: bool,
) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("bmi2") {
        return unsafe {
            find_candidate_block_start_bmi2(
                window,
                scan_end_bit,
                total_window_bits,
                fixed_fast,
                skip_stored_pass,
            )
        };
    }
    find_candidate_block_start_impl(
        window,
        scan_end_bit,
        total_window_bits,
        fixed_fast,
        skip_stored_pass,
    )
}

pub fn probe_stream_profile_skip_stored(
    comp_data: &[u8],
    uncomp_size: u64,
    fixed_fast: &(FastLLTable, FastDistTable),
) -> bool {
    let comp_size = comp_data.len() as u64;
    if comp_size < 32 * 1024 * 1024 || uncomp_size.saturating_mul(2) < comp_size.saturating_mul(3) {
        return false;
    }
    for off in [comp_size / 4, comp_size.saturating_mul(5) / 8] {
        let off_u = off as usize;
        let avail = comp_data.len().saturating_sub(off_u).min(SCAN_FAST_BYTES);
        if avail < 64 {
            continue;
        }
        if scan_stored_block_start(
            &comp_data[off_u..off_u + avail],
            (avail / 2) * 8,
            avail * 8,
            fixed_fast,
        )
        .is_some()
        {
            return false;
        }
    }
    true
}

pub fn find_target_split_mem(
    comp_data: &[u8],
    start_byte: usize,
    max_scan_bytes: usize,
    fixed_fast: &(FastLLTable, FastDistTable),
    skip_stored_pass: bool,
) -> Option<usize> {
    if start_byte + 16 >= comp_data.len() {
        return None;
    }
    let avail = (comp_data.len() - start_byte).min(SCAN_WINDOW_BYTES);
    let first_avail = avail.min(SCAN_FAST_BYTES);
    let max_rel_bits = max_scan_bytes.saturating_mul(8);
    let first_scan = (first_avail / 3)
        .max(first_avail.min(64 * 1024))
        .min(max_scan_bytes);
    if let Some(rel_bit) = find_candidate_block_start(
        &comp_data[start_byte..start_byte + first_avail],
        first_scan * 8,
        first_avail * 8,
        fixed_fast,
        skip_stored_pass,
    ) && rel_bit < max_rel_bits
    {
        return Some(start_byte * 8 + rel_bit);
    }
    if avail > first_avail {
        let full_scan = (avail / 2).min(max_scan_bytes);
        if let Some(rel_bit) = find_candidate_block_start(
            &comp_data[start_byte..start_byte + avail],
            full_scan * 8,
            avail * 8,
            fixed_fast,
            skip_stored_pass,
        ) && rel_bit < max_rel_bits
        {
            return Some(start_byte * 8 + rel_bit);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn inflate_bit_range_inplace(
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
) -> Result<(bool, usize), &'static str> {
    let payload_start = INPLACE_HEADROOM;
    let payload_end = payload_start + payload_len;
    if comp_buf.len() < payload_end + INPLACE_TAILROOM {
        return Err("buf too small");
    }
    let rel_start = handoff_bit.checked_sub(base_byte * 8).ok_or("start underflow")?;
    let rel_end = end_bit.checked_sub(base_byte * 8).ok_or("end underflow")?;
    if rel_end < rel_start {
        return Err("end < start");
    }
    let start_byte = rel_start >> 3;
    let start_b = (rel_start & 7) as u8;
    let end_byte = rel_end >> 3;
    let end_b = (rel_end & 7) as u8;
    let dslice = dict.unwrap_or(&[]);
    if dslice.len() > WINDOW_SIZE {
        return Err("dict > WINDOW_SIZE");
    }
    let dlen = dslice.len();
    let cap = dlen + max_out_bytes + if is_last_chunk { 0 } else { SENTINEL.len() };

    let status = if start_byte == end_byte && !is_last_chunk {
        tiny_scratch.clear();
        if dlen > 0 {
            let len_u16 = dlen as u16;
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
        let first_byte = comp_buf[payload_start + start_byte];
        for bi in start_b..end_b {
            bw.write_bits(((first_byte >> bi) & 1) as u32, 1);
        }
        write_sentinel_bits(&mut bw);
        let nbytes = bw.bit_pos.div_ceil(8);
        tiny_scratch.extend_from_slice(&bw.buf[..nbytes]);
        dec.decompress_into_vec(tiny_scratch, out, cap)
    } else if start_b == 0 && is_last_chunk && dlen == 0 {
        let slice = &comp_buf[payload_start + start_byte..payload_end];
        match dec.decompress_into_vec(slice, out, cap) {
            RawDecompressStatus::Ok { actual_in, actual_out }
                if actual_in == slice.len() && actual_out >= dlen =>
            {
                RawDecompressStatus::Ok { actual_in, actual_out }
            }
            RawDecompressStatus::Ok { .. } => RawDecompressStatus::BadData,
            other => other,
        }
    } else {
        let first_idx = payload_start + start_byte;
        let first_byte = comp_buf[first_idx];
        let (align, align_len) = build_align_prefix(start_b, first_byte);
        let mid_start = if start_b == 0 { first_idx } else { first_idx + 1 };
        let mid_end = if is_last_chunk {
            payload_end
        } else {
            payload_start + end_byte
        };
        let dict_hdr_len = if dlen > 0 { 5 + dlen } else { 0 };
        let in_start = mid_start - (dict_hdr_len + align_len);
        let mut cursor = in_start;
        if dlen > 0 {
            let len_u16 = dlen as u16;
            comp_buf[cursor] = 0x00;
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
            let last_partial = if end_b > 0 { comp_buf[mid_end] } else { 0 };
            let (tail, tail_len) = build_sentinel_tail(last_partial, end_b);
            comp_buf[mid_end..mid_end + tail_len].copy_from_slice(&tail[..tail_len]);
            mid_end + tail_len
        };
        let slice = &comp_buf[in_start..in_end];
        match dec.decompress_into_vec(slice, out, cap) {
            RawDecompressStatus::Ok { actual_in, actual_out }
                if actual_in == slice.len() && actual_out >= dlen =>
            {
                RawDecompressStatus::Ok { actual_in, actual_out }
            }
            RawDecompressStatus::Ok { .. } => RawDecompressStatus::BadData,
            other => other,
        }
    };

    match status {
        RawDecompressStatus::InsufficientSpace => Err("overflow"),
        RawDecompressStatus::BadData => Err("bad_data"),
        RawDecompressStatus::Ok { actual_out, .. } => {
            if is_last_chunk {
                if actual_out - dlen > max_out_bytes {
                    return Err("overflow");
                }
                Ok((true, dlen))
            } else {
                if actual_out < dlen + SENTINEL.len()
                    || out[actual_out - SENTINEL.len()..actual_out] != SENTINEL
                {
                    return Err("sentinel_mismatch");
                }
                out.truncate(actual_out - SENTINEL.len());
                Ok((false, dlen))
            }
        }
    }
}

pub fn build_aligned_range_bytes(
    comp_data: &[u8],
    start_bit: usize,
    end_bit: usize,
    is_last_chunk: bool,
) -> Vec<u8> {
    let start_byte = start_bit >> 3;
    let start_b = (start_bit & 7) as u8;
    let end_byte = if is_last_chunk {
        comp_data.len()
    } else {
        end_bit >> 3
    };
    let end_b = if is_last_chunk { 0 } else { (end_bit & 7) as u8 };
    let mut v = Vec::with_capacity((end_byte.saturating_sub(start_byte)) + 32);
    if start_byte == end_byte && !is_last_chunk {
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
        let fb = comp_data[start_byte];
        for bi in start_b..end_b {
            bw.write_bits(((fb >> bi) & 1) as u32, 1);
        }
        write_sentinel_bits(&mut bw);
        let n = bw.bit_pos.div_ceil(8);
        v.extend_from_slice(&bw.buf[..n]);
        return v;
    }
    let (align, align_len) = build_align_prefix(start_b, comp_data[start_byte]);
    if align_len > 0 {
        v.extend_from_slice(&align[..align_len]);
    }
    let mid_start = if start_b == 0 { start_byte } else { start_byte + 1 };
    v.extend_from_slice(&comp_data[mid_start..end_byte]);
    if !is_last_chunk {
        let lp = if end_b > 0 { comp_data[end_byte] } else { 0 };
        let (tail, tail_len) = build_sentinel_tail(lp, end_b);
        v.extend_from_slice(&tail[..tail_len]);
    }
    v
}

/// Stream a compressed bit range with `flate2` (zlib-rs backend) using a fixed 256 KiB output
/// buffer, returning `(emitted_bytes_without_sentinel, crc32)`.
pub fn stream_zlib_range_crc(
    comp_data: &[u8],
    start_bit: usize,
    end_bit: usize,
    is_last_chunk: bool,
    dict: Option<&[u8]>,
    out_buf: &mut [u8],
) -> Result<(usize, u32), String> {
    let input = build_aligned_range_bytes(comp_data, start_bit, end_bit, is_last_chunk);
    let mut dec = flate2::Decompress::new(false);
    if let Some(d) = dict
        && !d.is_empty()
    {
        dec.set_dictionary(d).map_err(|e| format!("set_dict: {e}"))?;
    }
    let mut in_pos = 0usize;
    let mut total_out = 0usize;
    let mut crc = 0u32;
    let mut tail_hold = [0u8; 4];
    let mut hold_len = 0usize;
    let strip = if is_last_chunk { 0 } else { SENTINEL.len() };

    loop {
        let prev_in = dec.total_in() as usize;
        let prev_out = dec.total_out() as usize;
        let st = dec
            .decompress(&input[in_pos..], out_buf, flate2::FlushDecompress::None)
            .map_err(|e| format!("zlib decompress: {e}"))?;
        let d_in = dec.total_in() as usize - prev_in;
        let d_out = dec.total_out() as usize - prev_out;
        in_pos += d_in;
        if d_out > 0 {
            let chunk = &out_buf[..d_out];
            if strip == 0 {
                crc = crc32_update(crc, chunk);
                total_out += d_out;
            } else if hold_len + d_out <= strip {
                tail_hold[hold_len..hold_len + d_out].copy_from_slice(chunk);
                hold_len += d_out;
            } else {
                let emit = hold_len + d_out - strip;
                if emit <= hold_len {
                    crc = crc32_update(crc, &tail_hold[..emit]);
                    total_out += emit;
                    let rem = hold_len - emit;
                    tail_hold.copy_within(emit..hold_len, 0);
                    tail_hold[rem..rem + d_out].copy_from_slice(chunk);
                    hold_len = rem + d_out;
                } else {
                    if hold_len > 0 {
                        crc = crc32_update(crc, &tail_hold[..hold_len]);
                        total_out += hold_len;
                    }
                    let from_chunk = emit - hold_len;
                    crc = crc32_update(crc, &chunk[..from_chunk]);
                    total_out += from_chunk;
                    tail_hold[..strip].copy_from_slice(&chunk[from_chunk..d_out]);
                    hold_len = strip;
                }
            }
        }
        match st {
            flate2::Status::StreamEnd => {
                if !is_last_chunk && (hold_len != strip || tail_hold != SENTINEL) {
                    return Err("sentinel mismatch".into());
                }
                return Ok((total_out, crc));
            }
            flate2::Status::Ok | flate2::Status::BufError => {
                if d_in == 0 && d_out == 0 {
                    return Err("stalled".into());
                }
            }
        }
    }
}
