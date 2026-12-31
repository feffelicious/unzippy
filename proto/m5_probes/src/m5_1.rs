use crate::deflate_core::{
    EARLY_HANDOFF_MIN_COMP_BITS, MarkerStep, WINDOW_SIZE, decode_chunk_markers_fast,
    find_target_split_mem, fixed_fast_tables, is_stored_start_independent,
    probe_stream_profile_skip_stored, stream_zlib_range_crc,
};
use crate::zip_mini::load_single_deflate_entry;
use std::path::Path;
use std::time::Instant;

fn fmt_opt_f64(v: Option<f64>) -> String {
    match v {
        Some(x) => format!("{x:.2}"),
        None => "null".into(),
    }
}

pub fn run(corpora_dir: &Path) -> Result<String, String> {
    let fixed = fixed_fast_tables();
    let corpora = [
        ("uneven-binary-512m", 60.49f64, 106.7f64, 139.0f64),
        ("sync-flush-binary-512m", 51.78, 92.7, 115.4),
        ("single-huge-real", 0.40, 125.1, 139.2),
        ("single-huge", 3.13, 194.1, 229.4),
    ];
    let w = 16usize;
    let caps_mib = [4usize, 8usize, 16usize];
    let mut json_entries = Vec::new();

    for (name, base_direct_pct_win, base_wall_win_ms, base_wall_linux_ms) in corpora {
        let zip_path = corpora_dir.join(format!("{name}.zip"));
        if !zip_path.exists() {
            return Err(format!("missing {}", zip_path.display()));
        }
        let entry = load_single_deflate_entry(&zip_path)?;
        let skip_stored = probe_stream_profile_skip_stored(&entry.comp_data, entry.uncomp_size, &fixed);
        let step = entry.comp_data.len() / w;
        let max_scan = step;

        let t_find0 = Instant::now();
        let mut splits = Vec::with_capacity(w + 1);
        splits.push(0usize);
        for i in 1..w {
            let target = i * step;
            if let Some(bit) = find_target_split_mem(&entry.comp_data, target, max_scan, &fixed, skip_stored)
                && bit > *splits.last().unwrap() + 32 * 1024 * 8
                && bit < entry.comp_data.len() * 8
            {
                splits.push(bit);
            }
        }
        splits.push(entry.comp_data.len() * 8);
        let find_ms = t_find0.elapsed().as_secs_f64() * 1000.0;
        let total_segs = splits.len() - 1;
        let interior_segs = total_segs.saturating_sub(1);

        let mut cap_results = Vec::new();
        for cap_mib in caps_mib {
            let max_symbols = cap_mib * 1024 * 1024;
            let mut cleared = 0usize;
            let mut stored_indep = 0usize;
            let mut fallback = 0usize;
            let mut failed = 0usize;
            let mut clearance_bytes: Vec<usize> = Vec::new();
            let mut marker_total = 0u64;
            let mut direct_total = 0u64;

            // Seg 0 is always 100% direct (known empty dict).
            let seg_results: Vec<(usize, u64, u64, bool, bool, bool, Option<usize>)> =
                std::thread::scope(|s| {
                    let mut handles = Vec::new();
                    for k in 0..total_segs {
                        let start_bit = splits[k];
                        let end_bit = splits[k + 1];
                        let is_last = k + 1 == total_segs;
                        let comp = &entry.comp_data;
                        let fx = &fixed;
                        handles.push(s.spawn(move || {
                            let mut out_buf = vec![0u8; 256 * 1024];
                            if k == 0 {
                                let (bytes, _crc) = stream_zlib_range_crc(
                                    comp, start_bit, end_bit, is_last, None, &mut out_buf,
                                )
                                .unwrap_or((0, 0));
                                return (k, 0u64, bytes as u64, true, false, false, Some(0));
                            }
                            let start_byte = start_bit >> 3;
                            let end_byte = if is_last {
                                comp.len()
                            } else {
                                (end_bit >> 3).min(comp.len() - 1) + 1
                            };
                            let slice = &comp[start_byte..end_byte];
                            let rel_start = start_bit - start_byte * 8;
                            let rel_end = end_bit - start_byte * 8;
                            if is_stored_start_independent(slice, rel_start, rel_end, is_last) {
                                let (bytes, _crc) = stream_zlib_range_crc(
                                    comp, start_bit, end_bit, is_last, None, &mut out_buf,
                                )
                                .unwrap_or((0, 0));
                                return (k, 0u64, bytes as u64, true, true, false, Some(0));
                            }
                            let mut prefix = Vec::new();
                            let mut max_wd = 0u16;
                            match decode_chunk_markers_fast(
                                slice,
                                rel_start,
                                rel_end,
                                is_last,
                                max_symbols,
                                true,
                                &mut prefix,
                                &mut max_wd,
                                fx,
                            ) {
                                MarkerStep::Cleared { handoff_bit, dict } => {
                                    let abs_handoff = start_byte * 8 + handoff_bit;
                                    let plen = prefix.len();
                                    drop(prefix);
                                    let (body_bytes, _crc) = stream_zlib_range_crc(
                                        comp,
                                        abs_handoff,
                                        end_bit,
                                        is_last,
                                        Some(&dict[..]),
                                        &mut out_buf,
                                    )
                                    .unwrap_or((0, 0));
                                    (k, plen as u64, body_bytes as u64, true, false, false, Some(plen))
                                }
                                MarkerStep::ReachedEnd { .. } => {
                                    let plen = prefix.len();
                                    (k, plen as u64, 0u64, false, false, false, None)
                                }
                                MarkerStep::ExceededMaxOut => {
                                    // Marker cap hit -> fallback streaming/prefix needed
                                    (k, max_symbols as u64, 0u64, false, false, true, None)
                                }
                                MarkerStep::Failed => (k, 0u64, 0u64, false, false, false, None),
                            }
                        }));
                    }
                    handles.into_iter().map(|h| h.join().unwrap()).collect()
                });
            // Re-time pure parallel execution cleanly for 4/8/16 MiB.
            let t_par = Instant::now();
            let seg_results_timed: Vec<(usize, u64, u64, bool, bool, bool, Option<usize>)> =
                std::thread::scope(|s| {
                    let mut handles = Vec::new();
                    for k in 0..total_segs {
                        let start_bit = splits[k];
                        let end_bit = splits[k + 1];
                        let is_last = k + 1 == total_segs;
                        let comp = &entry.comp_data;
                        let fx = &fixed;
                        handles.push(s.spawn(move || {
                            let mut out_buf = vec![0u8; 256 * 1024];
                            if k == 0 {
                                let (bytes, _crc) = stream_zlib_range_crc(
                                    comp, start_bit, end_bit, is_last, None, &mut out_buf,
                                )
                                .unwrap_or((0, 0));
                                return (k, 0u64, bytes as u64, true, false, false, Some(0));
                            }
                            let start_byte = start_bit >> 3;
                            let end_byte = if is_last {
                                comp.len()
                            } else {
                                (end_bit >> 3).min(comp.len() - 1) + 1
                            };
                            let slice = &comp[start_byte..end_byte];
                            let rel_start = start_bit - start_byte * 8;
                            let rel_end = end_bit - start_byte * 8;
                            if is_stored_start_independent(slice, rel_start, rel_end, is_last) {
                                let (bytes, _crc) = stream_zlib_range_crc(
                                    comp, start_bit, end_bit, is_last, None, &mut out_buf,
                                )
                                .unwrap_or((0, 0));
                                return (k, 0u64, bytes as u64, true, true, false, Some(0));
                            }
                            let mut prefix = Vec::new();
                            let mut max_wd = 0u16;
                            match decode_chunk_markers_fast(
                                slice,
                                rel_start,
                                rel_end,
                                is_last,
                                max_symbols,
                                true,
                                &mut prefix,
                                &mut max_wd,
                                fx,
                            ) {
                                MarkerStep::Cleared { handoff_bit, dict } => {
                                    let abs_handoff = start_byte * 8 + handoff_bit;
                                    let plen = prefix.len();
                                    drop(prefix);
                                    let (body_bytes, _crc) = stream_zlib_range_crc(
                                        comp,
                                        abs_handoff,
                                        end_bit,
                                        is_last,
                                        Some(&dict[..]),
                                        &mut out_buf,
                                    )
                                    .unwrap_or((0, 0));
                                    (k, plen as u64, body_bytes as u64, true, false, false, Some(plen))
                                }
                                MarkerStep::ReachedEnd { .. } => {
                                    let plen = prefix.len();
                                    (k, plen as u64, 0u64, false, false, false, None)
                                }
                                MarkerStep::ExceededMaxOut => {
                                    (k, max_symbols as u64, 0u64, false, false, true, None)
                                }
                                MarkerStep::Failed => (k, 0u64, 0u64, false, false, false, None),
                            }
                        }));
                    }
                    handles.into_iter().map(|h| h.join().unwrap()).collect()
                });
            let zlib_wall_ms = t_par.elapsed().as_secs_f64() * 1000.0;
            let _ = seg_results;

            for (k, m_bytes, d_bytes, is_cleared, is_stored, is_fb, clr_opt) in seg_results_timed {
                marker_total += m_bytes;
                direct_total += d_bytes;
                if k == 0 {
                    continue;
                }
                if is_stored {
                    stored_indep += 1;
                    cleared += 1;
                    clearance_bytes.push(0);
                } else if is_cleared {
                    cleared += 1;
                    if let Some(cb) = clr_opt {
                        clearance_bytes.push(cb);
                    }
                } else if is_fb {
                    fallback += 1;
                } else {
                    failed += 1;
                }
            }
            clearance_bytes.sort_unstable();
            let c_min = clearance_bytes.first().copied();
            let c_med = if clearance_bytes.is_empty() {
                None
            } else {
                Some(clearance_bytes[clearance_bytes.len() / 2])
            };
            let c_p90 = if clearance_bytes.is_empty() {
                None
            } else {
                Some(clearance_bytes[(clearance_bytes.len() * 9) / 10])
            };
            let c_max = clearance_bytes.last().copied();
            let direct_pct = if entry.uncomp_size > 0 {
                (direct_total as f64 / entry.uncomp_size as f64) * 100.0
            } else {
                0.0
            };
            let delta_pp = direct_pct - base_direct_pct_win;
            let total_est_wall_ms = find_ms + zlib_wall_ms;
            let pass_direct = delta_pp >= 15.0;
            let fits_default_512m = cap_mib * 2 * (w - 1) <= 512;
            let _ = (WINDOW_SIZE, EARLY_HANDOFF_MIN_COMP_BITS);

            cap_results.push(format!(
                "        {{\"cap_mib\": {cap_mib}, \"fits_512m_budget\": {fits_default_512m}, \"cleared_interior\": {cleared}, \"stored_indep\": {stored_indep}, \"fallback_exceeded_cap\": {fallback}, \"reached_end_or_failed\": {failed}, \"interior_total\": {interior_segs}, \"clearance_min_bytes\": {}, \"clearance_med_bytes\": {}, \"clearance_p90_bytes\": {}, \"clearance_max_bytes\": {}, \"marker_mib\": {:.2}, \"direct_mib\": {:.2}, \"direct_pct\": {:.2}, \"baseline_direct_pct\": {:.2}, \"delta_pp\": {:.2}, \"zlib_cont_wall_ms\": {:.2}, \"est_total_wall_ms\": {:.2}, \"pass_15pp_gate\": {pass_direct}}}",
                c_min.map_or("null".into(), |v| v.to_string()),
                c_med.map_or("null".into(), |v| v.to_string()),
                c_p90.map_or("null".into(), |v| v.to_string()),
                c_max.map_or("null".into(), |v| v.to_string()),
                marker_total as f64 / (1024.0 * 1024.0),
                direct_total as f64 / (1024.0 * 1024.0),
                direct_pct,
                base_direct_pct_win,
                delta_pp,
                zlib_wall_ms,
                total_est_wall_ms,
            ));
        }

        let _ = fmt_opt_f64;
        json_entries.push(format!(
            "    {{\n      \"corpus\": \"{name}\",\n      \"comp_mib\": {:.2},\n      \"uncomp_mib\": {:.2},\n      \"skip_stored_profile\": {skip_stored},\n      \"macro_segments\": {total_segs},\n      \"stage_a_wall_ms\": {:.2},\n      \"baseline_win_wall_ms\": {base_wall_win_ms:.2},\n      \"baseline_linux_wall_ms\": {base_wall_linux_ms:.2},\n      \"baseline_win_direct_pct\": {base_direct_pct_win:.2},\n      \"caps\": [\n{}\n      ]\n    }}",
            entry.comp_size as f64 / (1024.0 * 1024.0),
            entry.uncomp_size as f64 / (1024.0 * 1024.0),
            find_ms,
            cap_results.join(",\n"),
        ));
    }

    Ok(format!(
        "{{\n  \"probe\": \"M5.1\",\n  \"description\": \"Bounded W=16 macro-segment -t mode (kill-gate: >= +15 pp direct output vs Wave 3C ring on uneven-binary-512m inside --max-mem)\",\n  \"results\": [\n{}\n  ]\n}}",
        json_entries.join(",\n")
    ))
}
