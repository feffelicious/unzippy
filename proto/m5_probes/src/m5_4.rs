use crate::deflate_core::{
    FastBitReader, FastDistTable, FastLLTable, ParseDynErr, SCAN_FAST_BYTES, SCAN_WINDOW_BYTES,
    find_candidate_block_start, fixed_fast_tables, parse_dynamic_lengths_detailed,
    probe_stream_profile_skip_stored, scan_stored_block_start, verify_block_chain_fast,
};
use crate::zip_mini::load_single_deflate_entry;
use std::path::Path;
use std::time::Instant;

#[derive(Default)]
struct RejectStats {
    total_bits: u64,
    rej_hdr_btype: u64,
    rej_hlit_hdist: u64,
    rej_cl_table: u64,
    rej_lengths: u64,
    rej_eob_zero: u64,
    rej_kraft: u64,
    rej_fast_build: u64,
    rej_verify_chain: u64,
    accepted: u64,
    prefilter_ns: u64,
    parse_verify_ns: u64,
}

fn instrument_dynamic_scan(
    window: &[u8],
    scan_end_bit: usize,
    total_window_bits: usize,
    fixed_fast: &(FastLLTable, FastDistTable),
    st: &mut RejectStats,
) -> Option<usize> {
    let max_dyn_bit = scan_end_bit.min(window.len().saturating_sub(4).saturating_mul(8));
    let mut t0 = Instant::now();
    for bit in 0..max_dyn_bit {
        if bit + 16 >= total_window_bits {
            break;
        }
        st.total_bits += 1;
        let byte_idx = bit >> 3;
        let bit_off = bit & 7;
        let word = u32::from_le_bytes([
            window[byte_idx],
            window[byte_idx + 1],
            window[byte_idx + 2],
            window[byte_idx + 3],
        ]) >> bit_off;
        if (word & 0x07) != 0b100 {
            st.rej_hdr_btype += 1;
            continue;
        }
        let hlit_raw = (word >> 3) & 0x1F;
        let hdist_raw = (word >> 8) & 0x1F;
        if hlit_raw > 29 || hdist_raw > 29 {
            st.rej_hlit_hdist += 1;
            continue;
        }
        st.prefilter_ns += t0.elapsed().as_nanos() as u64;
        let tp = Instant::now();
        let mut br = FastBitReader::new(window, bit + 3, total_window_bits);
        match parse_dynamic_lengths_detailed(&mut br) {
            Err(ParseDynErr::Header) | Err(ParseDynErr::ClTable) => {
                st.rej_cl_table += 1;
                st.parse_verify_ns += tp.elapsed().as_nanos() as u64;
                t0 = Instant::now();
                continue;
            }
            Err(ParseDynErr::Lengths) => {
                st.rej_lengths += 1;
                st.parse_verify_ns += tp.elapsed().as_nanos() as u64;
                t0 = Instant::now();
                continue;
            }
            Err(ParseDynErr::EobZero) => {
                st.rej_eob_zero += 1;
                st.parse_verify_ns += tp.elapsed().as_nanos() as u64;
                t0 = Instant::now();
                continue;
            }
            Err(ParseDynErr::Kraft) => {
                st.rej_kraft += 1;
                st.parse_verify_ns += tp.elapsed().as_nanos() as u64;
                t0 = Instant::now();
                continue;
            }
            Ok((lens, hlit, total)) => {
                let (Some(ll), Some(dist)) = (
                    FastLLTable::build(&lens[..hlit], true),
                    FastDistTable::build(&lens[hlit..total], true, true),
                ) else {
                    st.rej_fast_build += 1;
                    st.parse_verify_ns += tp.elapsed().as_nanos() as u64;
                    t0 = Instant::now();
                    continue;
                };
                if verify_block_chain_fast(
                    window,
                    bit,
                    total_window_bits,
                    Some((&ll, &dist, br)),
                    fixed_fast,
                ) {
                    st.accepted += 1;
                    st.parse_verify_ns += tp.elapsed().as_nanos() as u64;
                    return Some(bit);
                }
                st.rej_verify_chain += 1;
                st.parse_verify_ns += tp.elapsed().as_nanos() as u64;
                t0 = Instant::now();
            }
        }
    }
    st.prefilter_ns += t0.elapsed().as_nanos() as u64;
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn avx2_stored_scan(
    window: &[u8],
    scan_end_bit: usize,
    total_window_bits: usize,
    fixed_fast: &(FastLLTable, FastDistTable),
) -> Option<usize> {
    use std::arch::x86_64::*;
    let scan_end_byte = (scan_end_bit / 8).min(window.len().saturating_sub(4));
    let ptr = window.as_ptr();
    let all_ff = _mm256_set1_epi8(-1i8);
    let mut b = 1usize;
    while b + 32 <= scan_end_byte {
        // Test byte offsets `b .. b+32`: `len` is at `b..b+2`, `nlen` is at `b+2..b+4`.
        // `cmpeq_epi16` on even offsets `b, b+2, ...` and odd offsets `b+1, b+3, ...`.
        let v_even_l = unsafe { _mm256_loadu_si256(ptr.add(b) as *const __m256i) };
        let v_even_n = unsafe { _mm256_loadu_si256(ptr.add(b + 2) as *const __m256i) };
        let m_even = _mm256_movemask_epi8(_mm256_cmpeq_epi16(
            _mm256_xor_si256(v_even_l, v_even_n),
            all_ff,
        )) as u32;

        let v_odd_l = unsafe { _mm256_loadu_si256(ptr.add(b + 1) as *const __m256i) };
        let v_odd_n = unsafe { _mm256_loadu_si256(ptr.add(b + 3) as *const __m256i) };
        let m_odd = _mm256_movemask_epi8(_mm256_cmpeq_epi16(
            _mm256_xor_si256(v_odd_l, v_odd_n),
            all_ff,
        )) as u32;

        let mut combined = (m_even & 0x5555_5555) | ((m_odd & 0x5555_5555) << 1);
        while combined != 0 {
            let lane = combined.trailing_zeros() as usize;
            combined &= combined - 1;
            let pos = b + lane;
            let len = u16::from_le_bytes([window[pos], window[pos + 1]]);
            if len != 0 && len < 1024 {
                continue;
            }
            let has_hdr = if pos >= 2 {
                let prev = u16::from_le_bytes([window[pos - 2], window[pos - 1]]);
                (6..=13).any(|k| ((prev >> k) & 0x07) == 0)
            } else {
                let prev = window[pos - 1];
                (0..=5).any(|k| ((prev >> k) & 0x07) == 0)
            };
            if !has_hdr {
                continue;
            }
            let next_bit = (pos + 4 + len as usize) * 8;
            if next_bit + 16 >= total_window_bits {
                continue;
            }
            if verify_block_chain_fast(window, next_bit, total_window_bits, None, fixed_fast) {
                return Some(next_bit);
            }
        }
        b += 32;
    }
    for pos in b..scan_end_byte {
        let len = u16::from_le_bytes([window[pos], window[pos + 1]]);
        if len != 0 && len < 1024 {
            continue;
        }
        let nlen = u16::from_le_bytes([window[pos + 2], window[pos + 3]]);
        if (len ^ nlen) != 0xFFFF {
            continue;
        }
        let has_hdr = if pos >= 2 {
            let prev = u16::from_le_bytes([window[pos - 2], window[pos - 1]]);
            (6..=13).any(|k| ((prev >> k) & 0x07) == 0)
        } else {
            let prev = window[pos - 1];
            (0..=5).any(|k| ((prev >> k) & 0x07) == 0)
        };
        if !has_hdr {
            continue;
        }
        let next_bit = (pos + 4 + len as usize) * 8;
        if next_bit + 16 >= total_window_bits {
            continue;
        }
        if verify_block_chain_fast(window, next_bit, total_window_bits, None, fixed_fast) {
            return Some(next_bit);
        }
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "bmi2")]
unsafe fn avx2_find_candidate(
    window: &[u8],
    scan_end_bit: usize,
    total_window_bits: usize,
    fixed_fast: &(FastLLTable, FastDistTable),
    skip_stored_pass: bool,
) -> Option<usize> {
    use std::arch::x86_64::*;

    if !skip_stored_pass
        && let Some(bit) = unsafe { avx2_stored_scan(window, scan_end_bit, total_window_bits, fixed_fast) }
    {
        return Some(bit);
    }

    let max_dyn_bit = scan_end_bit.min(window.len().saturating_sub(4).saturating_mul(8));
    let max_dyn_byte = max_dyn_bit >> 3;
    let ptr = window.as_ptr();
    let m07 = _mm256_set1_epi8(0x07);
    let c04 = _mm256_set1_epi8(0x04);
    let mf0 = _mm256_set1_epi8(0xF0u8 as i8);
    let m1e = _mm256_set1_epi8(0x1E);

    let mut byte_idx = 0usize;
    while byte_idx + 34 <= max_dyn_byte {
        let v0 = unsafe { _mm256_loadu_si256(ptr.add(byte_idx) as *const __m256i) };
        let v1 = unsafe { _mm256_loadu_si256(ptr.add(byte_idx + 1) as *const __m256i) };
        let v2 = unsafe { _mm256_loadu_si256(ptr.add(byte_idx + 2) as *const __m256i) };

        let mut masks = [0u32; 8];
        let mut any_hit = 0u32;
        for s in 0..8usize {
            let (b0, b1) = if s == 0 {
                (v0, v1)
            } else {
                let lo_mask = _mm256_set1_epi8((0xFFu8 >> s) as i8);
                let hi_mask = _mm256_set1_epi8((0xFFu8 << (8 - s)) as i8);
                let s_r = _mm256_set1_epi16(s as i16);
                let _ = s_r;
                // Compile-time constant shifts required by intrinsics.
                let (sr0, sl1, sr1, sl2) = match s {
                    1 => (_mm256_srli_epi16::<1>(v0), _mm256_slli_epi16::<7>(v1), _mm256_srli_epi16::<1>(v1), _mm256_slli_epi16::<7>(v2)),
                    2 => (_mm256_srli_epi16::<2>(v0), _mm256_slli_epi16::<6>(v1), _mm256_srli_epi16::<2>(v1), _mm256_slli_epi16::<6>(v2)),
                    3 => (_mm256_srli_epi16::<3>(v0), _mm256_slli_epi16::<5>(v1), _mm256_srli_epi16::<3>(v1), _mm256_slli_epi16::<5>(v2)),
                    4 => (_mm256_srli_epi16::<4>(v0), _mm256_slli_epi16::<4>(v1), _mm256_srli_epi16::<4>(v1), _mm256_slli_epi16::<4>(v2)),
                    5 => (_mm256_srli_epi16::<5>(v0), _mm256_slli_epi16::<3>(v1), _mm256_srli_epi16::<5>(v1), _mm256_slli_epi16::<3>(v2)),
                    6 => (_mm256_srli_epi16::<6>(v0), _mm256_slli_epi16::<2>(v1), _mm256_srli_epi16::<6>(v1), _mm256_slli_epi16::<2>(v2)),
                    7 => (_mm256_srli_epi16::<7>(v0), _mm256_slli_epi16::<1>(v1), _mm256_srli_epi16::<7>(v1), _mm256_slli_epi16::<1>(v2)),
                    _ => unreachable!(),
                };
                (
                    _mm256_or_si256(_mm256_and_si256(sr0, lo_mask), _mm256_and_si256(sl1, hi_mask)),
                    _mm256_or_si256(_mm256_and_si256(sr1, lo_mask), _mm256_and_si256(sl2, hi_mask)),
                )
            };
            let ok_hdr = _mm256_cmpeq_epi8(_mm256_and_si256(b0, m07), c04);
            let bad_hlit = _mm256_cmpeq_epi8(_mm256_and_si256(b0, mf0), mf0);
            let bad_hdist = _mm256_cmpeq_epi8(_mm256_and_si256(b1, m1e), m1e);
            let ok = _mm256_andnot_si256(_mm256_or_si256(bad_hlit, bad_hdist), ok_hdr);
            let mm = _mm256_movemask_epi8(ok) as u32;
            masks[s] = mm;
            any_hit |= mm;
        }
        if any_hit != 0 {
            // Process candidate bits in exact ascending bit order to guarantee identical
            // accepted boundary across all 8 bit alignments!
            let mut active_bytes = any_hit;
            while active_bytes != 0 {
                let off = active_bytes.trailing_zeros() as usize;
                active_bytes &= active_bytes - 1;
                let byte_bit = 1u32 << off;
                for (s, &mm) in masks.iter().enumerate() {
                    if (mm & byte_bit) == 0 {
                        continue;
                    }
                    let bit = (byte_idx + off) * 8 + s;
                    if bit >= max_dyn_bit || bit + 16 >= total_window_bits {
                        continue;
                    }
                    let mut br = FastBitReader::new(window, bit + 3, total_window_bits);
                    let Ok((lens, hlit, total)) = parse_dynamic_lengths_detailed(&mut br) else {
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
            }
        }
        byte_idx += 32;
    }

    for bit in (byte_idx * 8)..max_dyn_bit {
        if bit + 16 >= total_window_bits {
            break;
        }
        let bi = bit >> 3;
        let bo = bit & 7;
        let word = u32::from_le_bytes([
            window[bi],
            window[bi + 1],
            window[bi + 2],
            window[bi + 3],
        ]) >> bo;
        if (word & 0x07) != 0b100 || ((word >> 3) & 0x1F) > 29 || ((word >> 8) & 0x1F) > 29 {
            continue;
        }
        let mut br = FastBitReader::new(window, bit + 3, total_window_bits);
        let Ok((lens, hlit, total)) = parse_dynamic_lengths_detailed(&mut br) else {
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
        return unsafe { avx2_stored_scan(window, scan_end_bit, total_window_bits, fixed_fast) };
    }
    None
}

fn median(vals: &mut [f64]) -> f64 {
    vals.sort_by(|a, b| a.total_cmp(b));
    vals[vals.len() / 2]
}

pub fn run(corpora_dir: &Path) -> Result<String, String> {
    let fixed = fixed_fast_tables();
    let mut entries = Vec::new();

    for name in [
        "single-huge-real",
        "single-huge",
        "uneven-binary-512m",
        "sync-flush-binary-512m",
    ] {
        let zip_path = corpora_dir.join(format!("{name}.zip"));
        let entry = load_single_deflate_entry(&zip_path)?;
        let skip_stored = probe_stream_profile_skip_stored(&entry.comp_data, entry.uncomp_size, &fixed);
        let chunk_comp = ((4 * 1024 * 1024u64 * entry.comp_data.len() as u64)
            / entry.uncomp_size.max(1))
        .clamp(128 * 1024, 8 * 1024 * 1024) as usize;
        let num_targets = (entry.comp_data.len() / chunk_comp).saturating_sub(1);
        // Sample up to 64 evenly distributed Stage A windows per corpus.
        let stride = (num_targets / 64).max(1);
        let mut windows: Vec<(&[u8], usize, usize)> = Vec::new();
        for i in (1..=num_targets).step_by(stride) {
            let start = i * chunk_comp;
            if start + 64 >= entry.comp_data.len() {
                continue;
            }
            let avail = (entry.comp_data.len() - start).min(SCAN_WINDOW_BYTES);
            let first_avail = avail.min(SCAN_FAST_BYTES);
            let first_scan = (first_avail / 3)
                .max(first_avail.min(64 * 1024))
                .min(chunk_comp);
            windows.push((&entry.comp_data[start..start + first_avail], first_scan * 8, first_avail * 8));
        }

        // Part 1: rejection stats (also verify 100% parity across all 8 bit alignments).
        let mut st = RejectStats::default();
        let mut parity_mismatches = 0usize;
        for &(win, scan_bits, total_bits) in &windows {
            if !skip_stored && scan_stored_block_start(win, scan_bits, total_bits, &fixed).is_some() {
                // Still check parity for full find_candidate_block_start below.
            } else {
                let _ = instrument_dynamic_scan(win, scan_bits, total_bits, &fixed, &mut st);
            }
            let base_res = find_candidate_block_start(win, scan_bits, total_bits, &fixed, skip_stored);
            #[cfg(target_arch = "x86_64")]
            let avx_res = if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("bmi2")
            {
                unsafe { avx2_find_candidate(win, scan_bits, total_bits, &fixed, skip_stored) }
            } else {
                base_res
            };
            #[cfg(not(target_arch = "x86_64"))]
            let avx_res = base_res;
            if base_res != avx_res {
                parity_mismatches += 1;
            }
        }
        if parity_mismatches != 0 {
            return Err(format!("{name}: {parity_mismatches} boundary mismatches vs Wave 3C BMI2"));
        }

        // Part 2: median of 9 runs comparing Wave 3C BMI2 vs AVX2+BMI2.
        let mut bmi2_ms = Vec::with_capacity(9);
        let mut avx2_ms = Vec::with_capacity(9);
        for r in 0..10 {
            let t0 = Instant::now();
            let mut acc_b = 0usize;
            for &(win, scan_bits, total_bits) in &windows {
                if let Some(b) = find_candidate_block_start(win, scan_bits, total_bits, &fixed, skip_stored) {
                    acc_b = acc_b.wrapping_add(b);
                }
            }
            let dt_b = t0.elapsed().as_secs_f64() * 1000.0;

            let t1 = Instant::now();
            let mut acc_a = 0usize;
            for &(win, scan_bits, total_bits) in &windows {
                #[cfg(target_arch = "x86_64")]
                let res = unsafe { avx2_find_candidate(win, scan_bits, total_bits, &fixed, skip_stored) };
                #[cfg(not(target_arch = "x86_64"))]
                let res = find_candidate_block_start(win, scan_bits, total_bits, &fixed, skip_stored);
                if let Some(b) = res {
                    acc_a = acc_a.wrapping_add(b);
                }
            }
            let dt_a = t1.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(acc_b, acc_a);
            if r > 0 {
                bmi2_ms.push(dt_b);
                avx2_ms.push(dt_a);
            }
        }

        let b_med = median(&mut bmi2_ms);
        let a_med = median(&mut avx2_ms);
        let cut_pct = ((b_med - a_med) / b_med) * 100.0;
        let speedup = b_med / a_med;

        entries.push(format!(
            "    {{\n      \"corpus\": \"{name}\",\n      \"windows\": {},\n      \"skip_stored_profile\": {skip_stored},\n      \"parity_mismatches\": {parity_mismatches},\n      \"reject_stats\": {{\n        \"total_bits\": {},\n        \"rej_hdr_btype\": {},\n        \"rej_hlit_hdist\": {},\n        \"rej_cl_table\": {},\n        \"rej_lengths\": {},\n        \"rej_eob_zero\": {},\n        \"rej_kraft\": {},\n        \"rej_fast_build\": {},\n        \"rej_verify_chain\": {},\n        \"accepted\": {},\n        \"prefilter_ms\": {:.3},\n        \"parse_verify_ms\": {:.3}\n      }},\n      \"bmi2_find_ms\": {b_med:.3},\n      \"avx2_bmi2_find_ms\": {a_med:.3},\n      \"reduction_pct\": {cut_pct:.2},\n      \"speedup\": {speedup:.3},\n      \"pass_20pct_gate\": {}\n    }}",
            windows.len(),
            st.total_bits,
            st.rej_hdr_btype,
            st.rej_hlit_hdist,
            st.rej_cl_table,
            st.rej_lengths,
            st.rej_eob_zero,
            st.rej_kraft,
            st.rej_fast_build,
            st.rej_verify_chain,
            st.accepted,
            st.prefilter_ns as f64 / 1_000_000.0,
            st.parse_verify_ns as f64 / 1_000_000.0,
            cut_pct >= 20.0,
        ));
    }

    Ok(format!(
        "{{\n  \"probe\": \"M5.4\",\n  \"kill_gate_reduction_pct\": 20.0,\n  \"results\": [\n{}\n  ]\n}}",
        entries.join(",\n")
    ))
}
