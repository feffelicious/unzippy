use crate::deflate_core::{
    INPLACE_HEADROOM, INPLACE_TAILROOM, LibdeflateDecoder, MARKER_BIT, MarkerStep,
    RESOLVE_TILE_BYTES, WINDOW_SIZE, crc32_update, crc32_whole, decode_chunk_markers_fast,
    fill_lut, find_target_split_mem, fixed_fast_tables, inflate_bit_range_inplace, make_lut,
    probe_stream_profile_skip_stored, resolve_u16_lut_crc_tiled, resolve_u16_lut_into_vec_crc,
};
use crate::zip_mini::load_single_deflate_entry;
use std::path::Path;
use std::time::Instant;

fn build_dual_dicts() -> (Box<[u8; WINDOW_SIZE]>, Box<[u8; WINDOW_SIZE]>) {
    let mut dict_a = Box::new([0u8; WINDOW_SIZE]);
    let mut dict_b = Box::new([0u8; WINDOW_SIZE]);
    for j in 0..WINDOW_SIZE {
        let lo = (j & 0xFF) as u8;
        let hi = (j >> 8) as u8;
        dict_a[j] = lo;
        dict_b[j] = lo.wrapping_add(1 + hi);
    }
    (dict_a, dict_b)
}

fn verify_bijection(dict_a: &[u8; WINDOW_SIZE], dict_b: &[u8; WINDOW_SIZE]) -> Result<(), String> {
    for j in 0..WINDOW_SIZE {
        let a = dict_a[j];
        let b = dict_b[j];
        let delta = b.wrapping_sub(a);
        if !(1..=128).contains(&delta) {
            return Err(format!("bad delta {delta} at j={j}"));
        }
        let recovered = (((delta - 1) as usize) << 8) | (a as usize);
        if recovered != j {
            return Err(format!("bijection mismatch at j={j}: got {recovered}"));
        }
    }
    Ok(())
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn avx2_patch_slice(
    out_a: &mut [u8],
    out_b: &[u8],
    pred_win: &[u8],
) -> Result<usize, &'static str> {
    use std::arch::x86_64::*;
    debug_assert_eq!(out_a.len(), out_b.len());
    let n = out_a.len();
    let wlen = pred_win.len();
    let mut i = 0usize;
    let mut patched = 0usize;
    let a_ptr = out_a.as_mut_ptr();
    let b_ptr = out_b.as_ptr();
    while i + 32 <= n {
        let va = unsafe { _mm256_loadu_si256(a_ptr.add(i) as *const __m256i) };
        let vb = unsafe { _mm256_loadu_si256(b_ptr.add(i) as *const __m256i) };
        let eq = _mm256_cmpeq_epi8(va, vb);
        let mask = _mm256_movemask_epi8(eq);
        if mask != -1 {
            let mut m = !(mask as u32);
            while m != 0 {
                let lane = m.trailing_zeros() as usize;
                m &= m - 1;
                let idx = i + lane;
                let a = unsafe { *a_ptr.add(idx) };
                let b = unsafe { *b_ptr.add(idx) };
                let delta = b.wrapping_sub(a);
                if delta == 0 || delta > 128 {
                    return Err("invalid dual-dict delta");
                }
                let j = (((delta - 1) as usize) << 8) | (a as usize);
                let win_dist = WINDOW_SIZE - j;
                if win_dist > wlen {
                    return Err("back-reference exceeds predecessor window");
                }
                unsafe {
                    *a_ptr.add(idx) = pred_win[wlen - win_dist];
                }
                patched += 1;
            }
        }
        i += 32;
    }
    while i < n {
        let a = unsafe { *a_ptr.add(i) };
        let b = unsafe { *b_ptr.add(i) };
        let delta = b.wrapping_sub(a);
        if delta != 0 {
            if delta > 128 {
                return Err("invalid dual-dict delta tail");
            }
            let j = (((delta - 1) as usize) << 8) | (a as usize);
            let win_dist = WINDOW_SIZE - j;
            if win_dist > wlen {
                return Err("back-reference exceeds predecessor window tail");
            }
            unsafe {
                *a_ptr.add(i) = pred_win[wlen - win_dist];
            }
            patched += 1;
        }
        i += 1;
    }
    Ok(patched)
}

fn scalar_patch_slice(out_a: &mut [u8], out_b: &[u8], pred_win: &[u8]) -> Result<usize, &'static str> {
    let wlen = pred_win.len();
    let mut patched = 0usize;
    for (a, &b) in out_a.iter_mut().zip(out_b.iter()) {
        let delta = b.wrapping_sub(*a);
        if delta != 0 {
            if delta > 128 {
                return Err("invalid dual-dict delta");
            }
            let j = (((delta - 1) as usize) << 8) | (*a as usize);
            let win_dist = WINDOW_SIZE - j;
            if win_dist > wlen {
                return Err("back-reference exceeds predecessor window");
            }
            *a = pred_win[wlen - win_dist];
            patched += 1;
        }
    }
    Ok(patched)
}

fn patch_and_crc(
    out_a: &mut [u8],
    out_b: &[u8],
    pred_win: &[u8],
    tiled: bool,
) -> Result<(u32, usize), &'static str> {
    let mut patched = 0usize;
    if !tiled {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                patched = unsafe { avx2_patch_slice(out_a, out_b, pred_win)? };
            } else {
                patched = scalar_patch_slice(out_a, out_b, pred_win)?;
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            patched = scalar_patch_slice(out_a, out_b, pred_win)?;
        }
        let crc = crc32_whole(out_a);
        Ok((crc, patched))
    } else {
        let mut crc = 0u32;
        for (ta, tb) in out_a
            .chunks_mut(RESOLVE_TILE_BYTES)
            .zip(out_b.chunks(RESOLVE_TILE_BYTES))
        {
            #[cfg(target_arch = "x86_64")]
            {
                if std::arch::is_x86_feature_detected!("avx2") {
                    patched += unsafe { avx2_patch_slice(ta, tb, pred_win)? };
                } else {
                    patched += scalar_patch_slice(ta, tb, pred_win)?;
                }
            }
            #[cfg(not(target_arch = "x86_64"))]
            {
                patched += scalar_patch_slice(ta, tb, pred_win)?;
            }
            crc = crc32_update(crc, ta);
        }
        Ok((crc, patched))
    }
}

fn can_publish_speculative_tail(out_a: &[u8], out_b: &[u8]) -> bool {
    out_a.len() >= WINDOW_SIZE
        && out_a.len() == out_b.len()
        && out_a[out_a.len() - WINDOW_SIZE..] == out_b[out_b.len() - WINDOW_SIZE..]
}

fn run_edge_case_tests(
    dict_a: &[u8; WINDOW_SIZE],
    dict_b: &[u8; WINDOW_SIZE],
) -> Result<(), String> {
    use flate2::{Compress, Compression, FlushCompress};
    // Build a predecessor window (32 KiB pseudo-random), then compress chunks of 0, 1, 32767, 32768 B
    // that explicitly back-reference the predecessor window via flate2 set_dictionary!
    let mut pred = vec![0u8; WINDOW_SIZE];
    let mut state = 0x1234_5678u32;
    for b in &mut pred {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        *b = (state >> 24) as u8;
    }

    let mut ld = LibdeflateDecoder::new();
    let mut tiny = Vec::new();
    let mut comp_buf = Vec::new();
    let mut out_a = Vec::new();
    let mut out_b = Vec::new();

    for len in [0usize, 1usize, 32_767usize, 32_768usize] {
        let payload: Vec<u8> = if len == 0 {
            Vec::new()
        } else {
            // Mix predecessor references and literals.
            let mut p = Vec::with_capacity(len);
            p.extend_from_slice(&pred[WINDOW_SIZE - len..]);
            if len >= 16 {
                p[5] ^= 0x5A;
                p[len - 3] ^= 0x33;
            }
            p
        };
        let mut comp = Compress::new(Compression::default(), false);
        comp.set_dictionary(&pred).map_err(|e| e.to_string())?;
        let mut compressed = vec![0u8; len + 1024];
        let st = comp
            .compress(&payload, &mut compressed, FlushCompress::Finish)
            .map_err(|e| e.to_string())?;
        if st != flate2::Status::StreamEnd {
            return Err(format!("edge len={len}: expected StreamEnd, got {st:?}"));
        }
        compressed.truncate(comp.total_out() as usize);

        comp_buf.clear();
        comp_buf.resize(INPLACE_HEADROOM + compressed.len() + INPLACE_TAILROOM, 0);
        comp_buf[INPLACE_HEADROOM..INPLACE_HEADROOM + compressed.len()].copy_from_slice(&compressed);

        let (_bf, off_a) = inflate_bit_range_inplace(
            &mut ld,
            &mut tiny,
            &mut comp_buf,
            compressed.len(),
            0,
            0,
            compressed.len() * 8,
            true,
            Some(&dict_a[..]),
            len + 64,
            &mut out_a,
        )
        .map_err(|e| format!("edge len={len} pass A: {e}"))?;
        comp_buf[INPLACE_HEADROOM..INPLACE_HEADROOM + compressed.len()].copy_from_slice(&compressed);
        let (_bf2, off_b) = inflate_bit_range_inplace(
            &mut ld,
            &mut tiny,
            &mut comp_buf,
            compressed.len(),
            0,
            0,
            compressed.len() * 8,
            true,
            Some(&dict_b[..]),
            len + 64,
            &mut out_b,
        )
        .map_err(|e| format!("edge len={len} pass B: {e}"))?;

        let sa = &mut out_a[off_a..];
        let sb = &out_b[off_b..];
        assert_eq!(sa.len(), len);
        assert_eq!(sb.len(), len);
        if len < WINDOW_SIZE && can_publish_speculative_tail(sa, sb) {
            return Err(format!("edge len={len}: short chunk must NOT publish speculative tail"));
        }
        let (crc, _patched) = patch_and_crc(sa, sb, &pred, false)
            .map_err(|e| format!("edge len={len} patch: {e}"))?;
        if sa != payload.as_slice() {
            return Err(format!("edge len={len}: byte mismatch after patch"));
        }
        if crc != crc32_whole(&payload) {
            return Err(format!("edge len={len}: CRC mismatch"));
        }
    }
    Ok(())
}

struct ChunkSample {
    start_bit: usize,
    end_bit: usize,
    pred_win: Box<[u8; WINDOW_SIZE]>,
    expected_len: usize,
    expected_crc: u32,
    marker_count: usize,
    total_len: usize,
    is_last: bool,
}

fn collect_chunks(
    comp_data: &[u8],
    uncomp_size: u64,
    max_chunks: usize,
) -> Result<Vec<ChunkSample>, String> {
    let fixed = fixed_fast_tables();
    let skip_stored = probe_stream_profile_skip_stored(comp_data, uncomp_size, &fixed);
    let target_uncomp = 4 * 1024 * 1024u64;
    let chunk_comp = ((target_uncomp * comp_data.len() as u64) / uncomp_size.max(1))
        .clamp(128 * 1024, 8 * 1024 * 1024) as usize;
    let mut splits = vec![0usize];
    let num_targets = (comp_data.len() / chunk_comp).min(max_chunks + 8);
    for i in 1..=num_targets {
        let target = i * chunk_comp;
        if let Some(bit) = find_target_split_mem(comp_data, target, chunk_comp, &fixed, skip_stored)
            && bit > *splits.last().unwrap() + 32 * 1024 * 8
            && bit < comp_data.len() * 8
        {
            splits.push(bit);
        }
    }
    if splits.len() < 3 {
        return Err("too few splits discovered".into());
    }

    let mut ld = LibdeflateDecoder::new();
    let mut tiny = Vec::new();
    let mut comp_buf = Vec::new();
    let mut out = Vec::new();
    let mut win = Box::new([0u8; WINDOW_SIZE]);
    let mut win_len = 0usize;
    let mut samples = Vec::new();
    let mut prefix = Vec::new();
    let mut max_wd = 0u16;

    for k in 0..splits.len() - 1 {
        let start_bit = splits[k];
        let end_bit = splits[k + 1];
        let start_byte = start_bit >> 3;
        let end_byte_incl = (end_bit >> 3).min(comp_data.len() - 1);
        let read_len = end_byte_incl - start_byte + 1;
        comp_buf.clear();
        comp_buf.resize(INPLACE_HEADROOM + read_len + INPLACE_TAILROOM, 0);
        comp_buf[INPLACE_HEADROOM..INPLACE_HEADROOM + read_len]
            .copy_from_slice(&comp_data[start_byte..start_byte + read_len]);
        let dict = if win_len == 0 {
            None
        } else {
            Some(&win[WINDOW_SIZE - win_len..])
        };
        let Ok((_bf, out_off)) = inflate_bit_range_inplace(
            &mut ld,
            &mut tiny,
            &mut comp_buf,
            read_len,
            start_byte,
            start_bit,
            end_bit,
            false,
            dict,
            64 * 1024 * 1024,
            &mut out,
        ) else {
            return Err(format!("sequential decode failed at chunk {k} (start_bit={start_bit} end_bit={end_bit} read_len={read_len})"));
        };
        let slice = &out[out_off..];
        let crc = crc32_whole(slice);
        if k >= 1 && win_len == WINDOW_SIZE && samples.len() < max_chunks && slice.len() >= WINDOW_SIZE {
            // Measure marker count for reporting.
            prefix.clear();
            let raw_slice = &comp_data[start_byte..start_byte + read_len];
            let mcount = match decode_chunk_markers_fast(
                raw_slice,
                start_bit - start_byte * 8,
                end_bit - start_byte * 8,
                false,
                16 * 1024 * 1024,
                true,
                &mut prefix,
                &mut max_wd,
                &fixed,
            ) {
                MarkerStep::Cleared { .. } | MarkerStep::ReachedEnd { .. } => {
                    prefix.iter().filter(|&&v| v >= MARKER_BIT).count()
                }
                _ => 0,
            };
            let mut pred_copy = Box::new([0u8; WINDOW_SIZE]);
            pred_copy.copy_from_slice(&win[..]);
            samples.push(ChunkSample {
                start_bit,
                end_bit,
                pred_win: pred_copy,
                expected_len: slice.len(),
                expected_crc: crc,
                marker_count: mcount,
                total_len: slice.len(),
                is_last: false,
            });
        }
        // Update rolling window.
        if slice.len() >= WINDOW_SIZE {
            win.copy_from_slice(&slice[slice.len() - WINDOW_SIZE..]);
            win_len = WINDOW_SIZE;
        } else {
            let keep = (win_len + slice.len()).min(WINDOW_SIZE);
            let drop_n = win_len + slice.len() - keep;
            if drop_n < win_len {
                win.copy_within(WINDOW_SIZE - win_len + drop_n..WINDOW_SIZE, WINDOW_SIZE - keep);
            }
            win[WINDOW_SIZE - slice.len()..].copy_from_slice(slice);
            win_len = keep;
        }
        if samples.len() >= max_chunks {
            break;
        }
    }
    Ok(samples)
}

fn median(vals: &mut [f64]) -> f64 {
    vals.sort_by(|a, b| a.total_cmp(b));
    vals[vals.len() / 2]
}

fn bench_chunk_set(
    label: &str,
    comp_data: &[u8],
    samples: &[&ChunkSample],
    dict_a: &[u8; WINDOW_SIZE],
    dict_b: &[u8; WINDOW_SIZE],
) -> Result<String, String> {
    let fixed = fixed_fast_tables();
    let mut ld = LibdeflateDecoder::new();
    let mut tiny = Vec::new();
    let mut comp_buf = Vec::new();
    let mut out_a = Vec::new();
    let mut out_b = Vec::new();
    let mut work_out = Vec::new();
    let mut prefix = Vec::new();
    let mut lut = make_lut();

    let total_bytes: u64 = samples.iter().map(|s| s.expected_len as u64).sum();
    let total_markers: u64 = samples.iter().map(|s| s.marker_count as u64).sum();
    let marker_pct = if total_bytes > 0 {
        (total_markers as f64 / total_bytes as f64) * 100.0
    } else {
        0.0
    };

    // Correctness pass first!
    for s in samples {
        let start_byte = s.start_bit >> 3;
        let end_byte_incl = (s.end_bit >> 3).min(comp_data.len() - 1);
        let read_len = end_byte_incl - start_byte + 1;
        comp_buf.clear();
        comp_buf.resize(INPLACE_HEADROOM + read_len + INPLACE_TAILROOM, 0);
        comp_buf[INPLACE_HEADROOM..INPLACE_HEADROOM + read_len]
            .copy_from_slice(&comp_data[start_byte..start_byte + read_len]);
        let (_bf, off_a) = inflate_bit_range_inplace(
            &mut ld,
            &mut tiny,
            &mut comp_buf,
            read_len,
            start_byte,
            s.start_bit,
            s.end_bit,
            s.is_last,
            Some(&dict_a[..]),
            s.expected_len + 64,
            &mut out_a,
        )
        .map_err(|e| format!("{label} oracle A failed: {e}"))?;
        comp_buf[INPLACE_HEADROOM..INPLACE_HEADROOM + read_len]
            .copy_from_slice(&comp_data[start_byte..start_byte + read_len]);
        let (_bf2, off_b) = inflate_bit_range_inplace(
            &mut ld,
            &mut tiny,
            &mut comp_buf,
            read_len,
            start_byte,
            s.start_bit,
            s.end_bit,
            s.is_last,
            Some(&dict_b[..]),
            s.expected_len + 64,
            &mut out_b,
        )
        .map_err(|e| format!("{label} oracle B failed: {e}"))?;
        let (crc, _) = patch_and_crc(
            &mut out_a[off_a..],
            &out_b[off_b..],
            &s.pred_win[..],
            false,
        )
        .map_err(|e| format!("{label} patch failed: {e}"))?;
        if out_a[off_a..].len() != s.expected_len || crc != s.expected_crc {
            return Err(format!("{label} oracle mismatch: len {} vs {}, crc {:x} vs {:x}", out_a[off_a..].len(), s.expected_len, crc, s.expected_crc));
        }
    }

    let runs = 7usize;
    let mut base_marker_ms = Vec::with_capacity(runs);
    let mut base_resolve_ext_ms = Vec::with_capacity(runs);
    let mut base_resolve_t_ms = Vec::with_capacity(runs);
    let mut base_ext_tot_ms = Vec::with_capacity(runs);
    let mut base_t_tot_ms = Vec::with_capacity(runs);

    let mut ora_a_ms = Vec::with_capacity(runs);
    let mut ora_b_ms = Vec::with_capacity(runs);
    let mut ora_patch_whole_ms = Vec::with_capacity(runs);
    let mut ora_patch_tiled_ms = Vec::with_capacity(runs);
    let mut ora_whole_tot_ms = Vec::with_capacity(runs);
    let mut ora_tiled_tot_ms = Vec::with_capacity(runs);

    for r in 0..(runs + 1) {
        let mut bm = 0.0f64;
        let mut bre = 0.0f64;
        let mut brt = 0.0f64;
        for s in samples {
            let start_byte = s.start_bit >> 3;
            let end_byte_incl = (s.end_bit >> 3).min(comp_data.len() - 1);
            let read_len = end_byte_incl - start_byte + 1;
            comp_buf.clear();
            comp_buf.resize(INPLACE_HEADROOM + read_len + INPLACE_TAILROOM, 0);
            comp_buf[INPLACE_HEADROOM..INPLACE_HEADROOM + read_len]
                .copy_from_slice(&comp_data[start_byte..start_byte + read_len]);
            prefix.clear();
            let mut max_wd = 0u16;
            let t0 = Instant::now();
            let step = decode_chunk_markers_fast(
                &comp_buf[INPLACE_HEADROOM..INPLACE_HEADROOM + read_len],
                s.start_bit - start_byte * 8,
                s.end_bit - start_byte * 8,
                s.is_last,
                s.expected_len + 1024,
                true,
                &mut prefix,
                &mut max_wd,
                &fixed,
            );
            if let MarkerStep::Cleared { handoff_bit, dict } = step {
                let (_bf, boff) = inflate_bit_range_inplace(
                    &mut ld,
                    &mut tiny,
                    &mut comp_buf,
                    read_len,
                    start_byte,
                    start_byte * 8 + handoff_bit,
                    s.end_bit,
                    s.is_last,
                    Some(&dict[..]),
                    s.expected_len + 1024,
                    &mut work_out,
                )
                .unwrap();
                let _bcrc = crc32_whole(&work_out[boff..]);
            }
            bm += t0.elapsed().as_secs_f64() * 1000.0;

            let t1 = Instant::now();
            fill_lut(&mut lut, &s.pred_win[..], max_wd);
            let _ecrc = resolve_u16_lut_into_vec_crc(&prefix, &mut out_a, &lut, max_wd != 0);
            bre += t1.elapsed().as_secs_f64() * 1000.0;

            let t2 = Instant::now();
            fill_lut(&mut lut, &s.pred_win[..], max_wd);
            let _tcrc = resolve_u16_lut_crc_tiled(&prefix, &lut, max_wd != 0);
            brt += t2.elapsed().as_secs_f64() * 1000.0;
        }
        if r > 0 {
            base_marker_ms.push(bm);
            base_resolve_ext_ms.push(bre);
            base_resolve_t_ms.push(brt);
            base_ext_tot_ms.push(bm + bre);
            base_t_tot_ms.push(bm + brt);
        }

        let mut oa = 0.0f64;
        let mut ob = 0.0f64;
        let mut opw = 0.0f64;
        let mut opt = 0.0f64;
        for s in samples {
            let start_byte = s.start_bit >> 3;
            let end_byte_incl = (s.end_bit >> 3).min(comp_data.len() - 1);
            let read_len = end_byte_incl - start_byte + 1;
            comp_buf.clear();
            comp_buf.resize(INPLACE_HEADROOM + read_len + INPLACE_TAILROOM, 0);
            comp_buf[INPLACE_HEADROOM..INPLACE_HEADROOM + read_len]
                .copy_from_slice(&comp_data[start_byte..start_byte + read_len]);
            let first_saved = comp_buf[INPLACE_HEADROOM];
            let last_saved = comp_buf[INPLACE_HEADROOM + read_len - 1];

            let t0 = Instant::now();
            let (_bf, off_a) = inflate_bit_range_inplace(
                &mut ld,
                &mut tiny,
                &mut comp_buf,
                read_len,
                start_byte,
                s.start_bit,
                s.end_bit,
                s.is_last,
                Some(&dict_a[..]),
                s.expected_len + 64,
                &mut out_a,
            )
            .unwrap();
            oa += t0.elapsed().as_secs_f64() * 1000.0;

            // Restore only the two overwritten boundary bytes (zero payload memcpy).
            comp_buf[INPLACE_HEADROOM] = first_saved;
            comp_buf[INPLACE_HEADROOM + read_len - 1] = last_saved;

            let t1 = Instant::now();
            let (_bf2, off_b) = inflate_bit_range_inplace(
                &mut ld,
                &mut tiny,
                &mut comp_buf,
                read_len,
                start_byte,
                s.start_bit,
                s.end_bit,
                s.is_last,
                Some(&dict_b[..]),
                s.expected_len + 64,
                &mut out_b,
            )
            .unwrap();
            ob += t1.elapsed().as_secs_f64() * 1000.0;

            let t2 = Instant::now();
            let _ = patch_and_crc(&mut out_a[off_a..], &out_b[off_b..], &s.pred_win[..], false).unwrap();
            opw += t2.elapsed().as_secs_f64() * 1000.0;

            // Restore out_a by quick single pass for tiled timing (separate run).
            comp_buf[INPLACE_HEADROOM] = first_saved;
            comp_buf[INPLACE_HEADROOM + read_len - 1] = last_saved;
            let (_bf3, off_a2) = inflate_bit_range_inplace(
                &mut ld,
                &mut tiny,
                &mut comp_buf,
                read_len,
                start_byte,
                s.start_bit,
                s.end_bit,
                s.is_last,
                Some(&dict_a[..]),
                s.expected_len + 64,
                &mut out_a,
            )
            .unwrap();
            let t3 = Instant::now();
            let _ = patch_and_crc(&mut out_a[off_a2..], &out_b[off_b..], &s.pred_win[..], true).unwrap();
            opt += t3.elapsed().as_secs_f64() * 1000.0;
        }
        if r > 0 {
            ora_a_ms.push(oa);
            ora_b_ms.push(ob);
            ora_patch_whole_ms.push(opw);
            ora_patch_tiled_ms.push(opt);
            ora_whole_tot_ms.push(oa + ob + opw);
            ora_tiled_tot_ms.push(oa + ob + opt);
        }
    }

    let bm = median(&mut base_marker_ms);
    let bre = median(&mut base_resolve_ext_ms);
    let brt = median(&mut base_resolve_t_ms);
    let bet = median(&mut base_ext_tot_ms);
    let btt = median(&mut base_t_tot_ms);
    let oa = median(&mut ora_a_ms);
    let ob = median(&mut ora_b_ms);
    let opw = median(&mut ora_patch_whole_ms);
    let opt = median(&mut ora_patch_tiled_ms);
    let owt = median(&mut ora_whole_tot_ms);
    let ott = median(&mut ora_tiled_tot_ms);

    let sp_vs_ext_whole = bet / owt;
    let sp_vs_t_whole = btt / owt;
    let sp_vs_t_tiled = btt / ott;

    Ok(format!(
        "    {{\n      \"label\": \"{label}\",\n      \"chunks\": {},\n      \"total_mib\": {:.2},\n      \"marker_pct\": {:.3},\n      \"baseline_marker_ms\": {bm:.3},\n      \"baseline_resolve_ext_ms\": {bre:.3},\n      \"baseline_resolve_t_ms\": {brt:.3},\n      \"baseline_ext_total_ms\": {bet:.3},\n      \"baseline_t_total_ms\": {btt:.3},\n      \"oracle_dict_a_ms\": {oa:.3},\n      \"oracle_dict_b_ms\": {ob:.3},\n      \"oracle_patch_crc_whole_ms\": {opw:.3},\n      \"oracle_patch_crc_tiled_ms\": {opt:.3},\n      \"oracle_whole_total_ms\": {owt:.3},\n      \"oracle_tiled_total_ms\": {ott:.3},\n      \"speedup_vs_ext_whole\": {sp_vs_ext_whole:.3},\n      \"speedup_vs_t_whole\": {sp_vs_t_whole:.3},\n      \"speedup_vs_t_tiled\": {sp_vs_t_tiled:.3},\n      \"pass_1_25x_vs_t\": {},\n      \"pass_1_25x_vs_ext\": {}\n    }}",
        samples.len(),
        total_bytes as f64 / (1024.0 * 1024.0),
        marker_pct,
        sp_vs_t_tiled >= 1.25 || sp_vs_t_whole >= 1.25,
        sp_vs_ext_whole >= 1.25,
    ))
}

pub fn run(corpora_dir: &Path) -> Result<String, String> {
    let (dict_a, dict_b) = build_dual_dicts();
    verify_bijection(&dict_a, &dict_b)?;
    run_edge_case_tests(&dict_a, &dict_b)?;

    let mut results = Vec::new();
    for name in ["single-huge-real", "single-huge", "uneven-binary-512m"] {
        let zip_path = corpora_dir.join(format!("{name}.zip"));
        let entry = load_single_deflate_entry(&zip_path)?;
        let chunks = collect_chunks(&entry.comp_data, entry.uncomp_size, 32)?;
        let refs: Vec<&ChunkSample> = chunks.iter().collect();
        results.push(bench_chunk_set(name, &entry.comp_data, &refs, &dict_a, &dict_b)?);

        if name == "uneven-binary-512m" {
            let low_marker: Vec<&ChunkSample> = chunks
                .iter()
                .filter(|c| (c.marker_count as f64 / c.total_len.max(1) as f64) <= 0.15)
                .collect();
            if !low_marker.is_empty() {
                results.push(bench_chunk_set(
                    "uneven-binary-512m-low-markers",
                    &entry.comp_data,
                    &low_marker,
                    &dict_a,
                    &dict_b,
                )?);
            }
        }
    }

    Ok(format!(
        "{{\n  \"probe\": \"M5.2\",\n  \"bijection_verified\": true,\n  \"edge_cases_0_1_32767_32768_verified\": true,\n  \"kill_gate_threshold\": 1.25,\n  \"results\": [\n{}\n  ]\n}}",
        results.join(",\n")
    ))
}
