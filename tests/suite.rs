use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use unzippy::extract::{ExtractOptions, run};
use unzippy::plan::validate_default_dest_stem;
use unzippy::{ExitCode, UnzippyError};

fn crc32(data: &[u8]) -> u32 {
    unsafe {
        libdeflate_sys::libdeflate_crc32(0, data.as_ptr() as *const _, data.len())
    }
}

fn deflate_raw(data: &[u8]) -> Vec<u8> {
    use flate2::{Compress, Compression, FlushCompress};
    let mut comp = Compress::new(Compression::default(), false);
    let mut out = vec![0u8; data.len() + 64];
    comp.compress(data, &mut out, FlushCompress::Finish).unwrap();
    out.truncate(comp.total_out() as usize);
    out
}

fn zstd_raw(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; zstd_safe::compress_bound(data.len())];
    let n = zstd_safe::compress(&mut out, data, 3).unwrap();
    out.truncate(n);
    out
}

#[derive(Clone)]
struct ZipEntrySpec<'a> {
    name: &'a [u8],
    flags: u16,
    method: u16,
    crc: u32,
    comp: Vec<u8>,
    uncomp_size: u64,
    lfh_extra: Vec<u8>,
    cd_extra: Vec<u8>,
    creator_os: u8,
    ext_attrs: u32,
    disk_start: u16,
    lfh_sig: u32,
    cd_sig: u32,
    lfh_method_override: Option<u16>,
    lfh_flags_override: Option<u16>,
}

impl<'a> ZipEntrySpec<'a> {
    fn stored(name: &'a str, data: &[u8]) -> Self {
        Self {
            name: name.as_bytes(),
            flags: 0x0800,
            method: 0,
            crc: crc32(data),
            comp: data.to_vec(),
            uncomp_size: data.len() as u64,
            lfh_extra: Vec::new(),
            cd_extra: Vec::new(),
            creator_os: 3,
            ext_attrs: 0o100644 << 16,
            disk_start: 0,
            lfh_sig: 0x0403_4B50,
            cd_sig: 0x0201_4B50,
            lfh_method_override: None,
            lfh_flags_override: None,
        }
    }

    fn deflated(name: &'a str, data: &[u8]) -> Self {
        Self {
            name: name.as_bytes(),
            flags: 0x0800,
            method: 8,
            crc: crc32(data),
            comp: deflate_raw(data),
            uncomp_size: data.len() as u64,
            lfh_extra: Vec::new(),
            cd_extra: Vec::new(),
            creator_os: 3,
            ext_attrs: 0o100644 << 16,
            disk_start: 0,
            lfh_sig: 0x0403_4B50,
            cd_sig: 0x0201_4B50,
            lfh_method_override: None,
            lfh_flags_override: None,
        }
    }

    fn zstd(name: &'a str, data: &[u8]) -> Self {
        Self {
            name: name.as_bytes(),
            flags: 0x0800,
            method: 93,
            crc: crc32(data),
            comp: zstd_raw(data),
            uncomp_size: data.len() as u64,
            lfh_extra: Vec::new(),
            cd_extra: Vec::new(),
            creator_os: 3,
            ext_attrs: 0o100644 << 16,
            disk_start: 0,
            lfh_sig: 0x0403_4B50,
            cd_sig: 0x0201_4B50,
            lfh_method_override: None,
            lfh_flags_override: None,
        }
    }
}

fn build_zip(entries: &[ZipEntrySpec<'_>], comment: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut offsets = Vec::new();
    for e in entries {
        offsets.push(out.len() as u32);
        out.extend_from_slice(&e.lfh_sig.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // ver needed
        out.extend_from_slice(&e.lfh_flags_override.unwrap_or(e.flags).to_le_bytes());
        out.extend_from_slice(&e.lfh_method_override.unwrap_or(e.method).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // dos time
        out.extend_from_slice(&((2026 - 1980) << 9 | 12 << 5 | 29u16).to_le_bytes()); // dos date
        out.extend_from_slice(&e.crc.to_le_bytes());
        out.extend_from_slice(&(e.comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(e.uncomp_size as u32).to_le_bytes());
        out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(e.lfh_extra.len() as u16).to_le_bytes());
        out.extend_from_slice(e.name);
        out.extend_from_slice(&e.lfh_extra);
        out.extend_from_slice(&e.comp);
    }
    let cd_start = out.len() as u32;
    for (i, e) in entries.iter().enumerate() {
        out.extend_from_slice(&e.cd_sig.to_le_bytes());
        let vmb = ((e.creator_os as u16) << 8) | 20;
        out.extend_from_slice(&vmb.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&e.flags.to_le_bytes());
        out.extend_from_slice(&e.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&((2026 - 1980) << 9 | 12 << 5 | 29u16).to_le_bytes());
        out.extend_from_slice(&e.crc.to_le_bytes());
        out.extend_from_slice(&(e.comp.len() as u32).to_le_bytes());
        out.extend_from_slice(&(e.uncomp_size as u32).to_le_bytes());
        out.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&(e.cd_extra.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&e.disk_start.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        out.extend_from_slice(&e.ext_attrs.to_le_bytes());
        out.extend_from_slice(&offsets[i].to_le_bytes());
        out.extend_from_slice(e.name);
        out.extend_from_slice(&e.cd_extra);
    }
    let cd_size = (out.len() as u32) - cd_start;
    let cnt = entries.len() as u16;
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&cnt.to_le_bytes());
    out.extend_from_slice(&cnt.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_start.to_le_bytes());
    out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
    out.extend_from_slice(comment);
    out
}

fn empty_eocd(cd_offset: u32) -> Vec<u8> {
    let mut e = Vec::with_capacity(22);
    e.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    e.extend_from_slice(&0u16.to_le_bytes());
    e.extend_from_slice(&0u16.to_le_bytes());
    e.extend_from_slice(&0u16.to_le_bytes());
    e.extend_from_slice(&0u16.to_le_bytes());
    e.extend_from_slice(&0u32.to_le_bytes());
    e.extend_from_slice(&cd_offset.to_le_bytes());
    e.extend_from_slice(&0u16.to_le_bytes());
    e
}

fn temp_dir(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("unzippy-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

fn run_serial(zip_path: &Path, dest: &Path, opts: ExtractOptions) -> Result<unzippy::ExtractStats, UnzippyError> {
    let mut o = opts;
    o.threads = Some(1);
    run(zip_path, dest, &o, Arc::new(AtomicBool::new(false)))
}

#[test]
fn round_trip_empty_and_root_markers() {
    let td = temp_dir("empty-root");
    // Genuine empty ordinary archive at offset 0.
    let z_empty = td.join("empty.zip");
    fs::write(&z_empty, empty_eocd(0)).unwrap();
    let d1 = td.join("d1");
    let st = run_serial(&z_empty, &d1, ExtractOptions::default()).unwrap();
    assert_eq!(st.files, 0);

    // Genuine root directory markers (`./` and `././`).
    let mut r1 = ZipEntrySpec::stored("./", &[]);
    r1.ext_attrs = 0o040755 << 16;
    let mut r2 = ZipEntrySpec::stored("././", &[]);
    r2.ext_attrs = 0o040755 << 16;
    let f = ZipEntrySpec::deflated("dir/hello.txt", b"hello world");
    let z_root = td.join("root.zip");
    fs::write(&z_root, build_zip(&[r1, r2, f], b"")).unwrap();
    let d2 = td.join("d2");
    let st = run_serial(&z_root, &d2, ExtractOptions::default()).unwrap();
    assert_eq!(st.files, 1);
    assert_eq!(st.dirs_validated, 2);
    assert_eq!(fs::read(d2.join("dir/hello.txt")).unwrap(), b"hello world");
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn default_dest_stem_rules() {
    assert_eq!(validate_default_dest_stem(Path::new("foo.zip")).unwrap(), "foo");
    assert_eq!(validate_default_dest_stem(Path::new("archive.tar.zip")).unwrap(), "archive.tar");
    if cfg!(windows) {
        assert_eq!(validate_default_dest_stem(Path::new("NUL.zip")).unwrap_err().code, ExitCode::Usage);
        assert_eq!(validate_default_dest_stem(Path::new("COM1.zip")).unwrap_err().code, ExitCode::Usage);
    }
    assert_eq!(validate_default_dest_stem(Path::new(".zip")).unwrap_err().code, ExitCode::Usage);
}

#[test]
fn creator_os_unix_bits_only_checked_for_unix() {
    let td = temp_dir("creator-os");
    // DOS creator (0) with misleading symlink mode bits in upper 16 bits must extract normally!
    let mut e = ZipEntrySpec::stored("dos_file.txt", b"ok");
    e.creator_os = 0;
    e.ext_attrs = 0o120777 << 16;
    let z = td.join("dos.zip");
    fs::write(&z, build_zip(&[e], b"")).unwrap();
    let d = td.join("out");
    run_serial(&z, &d, ExtractOptions::default()).unwrap();
    assert_eq!(fs::read(d.join("dos_file.txt")).unwrap(), b"ok");

    // Unix creator (3) with symlink mode MUST be rejected with exit code 3.
    let mut u = ZipEntrySpec::stored("link", b"target");
    u.creator_os = 3;
    u.ext_attrs = 0o120777 << 16;
    let z2 = td.join("unix_sym.zip");
    fs::write(&z2, build_zip(&[u], b"")).unwrap();
    let err = run_serial(&z2, &td.join("out2"), ExtractOptions::default()).unwrap_err();
    assert_eq!(err.code, ExitCode::Rejected);
    assert!(!td.join("out2").exists());
    let _ = fs::remove_dir_all(&td);
}

#[cfg(windows)]
#[test]
fn windows_ntfs_sharp_s_coexists() {
    let td = temp_dir("sharp-s");
    let e1 = ZipEntrySpec::stored("straße.txt", b"sharp");
    let e2 = ZipEntrySpec::stored("strasse.txt", b"double");
    let z = td.join("de.zip");
    fs::write(&z, build_zip(&[e1, e2], b"")).unwrap();
    let d = td.join("out");
    run_serial(&z, &d, ExtractOptions::default()).unwrap();
    assert_eq!(fs::read(d.join("straße.txt")).unwrap(), b"sharp");
    assert_eq!(fs::read(d.join("strasse.txt")).unwrap(), b"double");
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn o30_comment_zip_never_hijacks_damaged_outer() {
    let td = temp_dir("o30");
    let nested = build_zip(&[ZipEntrySpec::stored("b.txt", b"nested")], b"");
    // 1. Intact outer + intact nested => ambiguous (exit 3).
    let both = build_zip(&[ZipEntrySpec::stored("a.txt", b"outer")], &nested);
    let p_both = td.join("both.zip");
    fs::write(&p_both, &both).unwrap();
    assert_eq!(
        run_serial(&p_both, &td.join("o1"), ExtractOptions::default()).unwrap_err().code,
        ExitCode::Rejected
    );

    // 2. Corrupted outer LFH + intact nested => exit 3.
    let mut bad_lfh = both.clone();
    bad_lfh[0] = b'X';
    let p_lfh = td.join("bad_lfh.zip");
    fs::write(&p_lfh, &bad_lfh).unwrap();
    assert_eq!(
        run_serial(&p_lfh, &td.join("o2"), ExtractOptions::default()).unwrap_err().code,
        ExitCode::Rejected
    );

    // 3. Corrupted outer CD signature + intact nested => exit 3.
    let mut bad_cd = both.clone();
    let cd_pos = bad_cd.windows(4).position(|w| w == [0x50, 0x4b, 0x01, 0x02]).unwrap();
    bad_cd[cd_pos] = b'X';
    let p_cd = td.join("bad_cd.zip");
    fs::write(&p_cd, &bad_cd).unwrap();
    assert_eq!(
        run_serial(&p_cd, &td.join("o3"), ExtractOptions::default()).unwrap_err().code,
        ExitCode::Rejected
    );

    // 4. Corrupted outer EOCD cd_size (47->45) + intact nested => exit 3.
    let outer_eocd_pos = both.windows(4).position(|w| w == [0x50, 0x4b, 0x05, 0x06]).unwrap();
    let mut bad_size = both.clone();
    bad_size[outer_eocd_pos + 12] = bad_size[outer_eocd_pos + 12].saturating_sub(2);
    let p_sz = td.join("bad_size.zip");
    fs::write(&p_sz, &bad_size).unwrap();
    assert_eq!(
        run_serial(&p_sz, &td.join("o4"), ExtractOptions::default()).unwrap_err().code,
        ExitCode::Rejected
    );

    // 5. Corrupted outer EOCD entry count (1->2) + intact nested => exit 3.
    let mut bad_cnt = both.clone();
    bad_cnt[outer_eocd_pos + 8] = 2;
    bad_cnt[outer_eocd_pos + 10] = 2;
    let p_cnt = td.join("bad_cnt.zip");
    fs::write(&p_cnt, &bad_cnt).unwrap();
    assert_eq!(
        run_serial(&p_cnt, &td.join("o5"), ExtractOptions::default()).unwrap_err().code,
        ExitCode::Rejected
    );

    // 6. Embedded empty EOCD in comment of valid 2-entry archive => extracts both files!
    let valid_two = build_zip(
        &[ZipEntrySpec::stored("x.txt", b"1"), ZipEntrySpec::stored("y.txt", b"2")],
        &empty_eocd(0),
    );
    let p_empty_cmt = td.join("empty_cmt.zip");
    fs::write(&p_empty_cmt, &valid_two).unwrap();
    let d_ok = td.join("ok");
    let st = run_serial(&p_empty_cmt, &d_ok, ExtractOptions::default()).unwrap();
    assert_eq!(st.files, 2);

    // 7. Embedded empty EOCD with cd_offset=180 in comment of valid archive => still extracts both!
    let valid_two_180 = build_zip(
        &[ZipEntrySpec::stored("x.txt", b"1"), ZipEntrySpec::stored("y.txt", b"2")],
        &empty_eocd(180),
    );
    let p_180 = td.join("empty_cmt_180.zip");
    fs::write(&p_180, &valid_two_180).unwrap();
    let st = run_serial(&p_180, &td.join("ok180"), ExtractOptions::default()).unwrap();
    assert_eq!(st.files, 2);
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn o31_deflate_stream_end_and_exact_consumption() {
    let td = temp_dir("o31");
    let cases: &[(&str, &[u8], u32, u64)] = &[
        // Truncated missing final block (`73 04`)
        ("trunc.bin", &[0x73, 0x04], crc32(b"a"), 1),
        // Trailing compressed byte (`03 00 00`)
        ("trail.bin", &[0x03, 0x00, 0x00], crc32(b""), 0),
        // Non-final empty stored block (`00 00 00 ff ff`)
        ("nonfinal.bin", &[0x00, 0x00, 0x00, 0xff, 0xff], crc32(b""), 0),
    ];
    for (name, bytes, crc, uncomp) in cases {
        let mut e = ZipEntrySpec::stored(name, &[]);
        e.method = 8;
        e.comp = bytes.to_vec();
        e.uncomp_size = *uncomp;
        e.crc = *crc;
        let z = td.join(format!("{name}.zip"));
        fs::write(&z, build_zip(&[e], b"")).unwrap();

        // Whole-buffer path must reject.
        let o_wb = ExtractOptions {
            whole_buffer_cap: 1024,
            ..Default::default()
        };
        let err = run_serial(&z, &td.join(format!("wb-{name}")), o_wb).unwrap_err();
        assert_eq!(err.code, ExitCode::Runtime, "whole-buffer should fail for {name}");

        // Forced streaming path must reject (cap = 0? Use verify_only with whole_buffer_cap=0).
        let o_st = ExtractOptions {
            whole_buffer_cap: 0,
            verify_only: true,
            ..Default::default()
        };
        let err2 = run_serial(&z, &td.join("unused"), o_st).unwrap_err();
        assert_eq!(err2.code, ExitCode::Runtime, "streaming -t should fail for {name}");
    }
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn o7_lfh_extra_overlap_and_bad_entry_exit_codes() {
    let td = temp_dir("o7");
    // Entry 0 bad LFH signature => exit code 3, untouched destination.
    let mut e0_bad = ZipEntrySpec::stored("a.txt", b"a");
    e0_bad.lfh_sig = 0xDEAD_BEEF;
    let z0 = td.join("bad0.zip");
    fs::write(&z0, build_zip(&[e0_bad], b"")).unwrap();
    let d0 = td.join("d0");
    assert_eq!(run_serial(&z0, &d0, ExtractOptions::default()).unwrap_err().code, ExitCode::Rejected);
    assert!(!d0.exists());

    // Entry 1 bad LFH signature => exit code 1.
    let e0 = ZipEntrySpec::stored("a.txt", b"a");
    let mut e1_bad = ZipEntrySpec::stored("b.txt", b"b");
    e1_bad.lfh_sig = 0xDEAD_BEEF;
    let z1 = td.join("bad1.zip");
    fs::write(&z1, build_zip(&[e0, e1_bad], b"")).unwrap();
    let d1 = td.join("d1");
    assert_eq!(run_serial(&z1, &d1, ExtractOptions::default()).unwrap_err().code, ExitCode::Runtime);

    // Differing LFH extra vs CD extra that actually pushes payload past next_lfh_offset => exit 1.
    let mut raw = build_zip(
        &[ZipEntrySpec::stored("a", b"x"), ZipEntrySpec::stored("b", b"y")],
        b"",
    );
    // Patch entry 0's LFH extra_len field (bytes 28..30) from 0 to 4 WITHOUT shifting entry 1.
    raw[28] = 4;
    raw[29] = 0;
    let z_ov = td.join("ov.zip");
    fs::write(&z_ov, raw).unwrap();
    let d_ov = td.join("dov");
    assert_eq!(run_serial(&z_ov, &d_ov, ExtractOptions::default()).unwrap_err().code, ExitCode::Runtime);
    assert!(!d_ov.join("a").exists());
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn o20_o34_deep_path_rejected_without_oom() {
    let td = temp_dir("deep");
    let mut deep = String::new();
    for _ in 0..32_767 {
        deep.push_str("a/");
    }
    deep.push('x');
    let e = ZipEntrySpec::stored(&deep, b"");
    let z = td.join("deep.zip");
    fs::write(&z, build_zip(&[e], b"")).unwrap();
    let d = td.join("out");
    assert_eq!(run_serial(&z, &d, ExtractOptions::default()).unwrap_err().code, ExitCode::Rejected);
    assert!(!d.exists());
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn o10_memory_admission_and_whole_buffer_boundary() {
    let td = temp_dir("mem");
    let payload: Vec<u8> = (0..(128 * 1024 + 1)).map(|i| ((i * 31) & 0xFF) as u8).collect();
    let z = td.join("boundary.zip");
    fs::write(
        &z,
        build_zip(
            &[
                ZipEntrySpec::deflated("below.bin", &payload[..64 * 1024 - 1]),
                ZipEntrySpec::deflated("at.bin", &payload[..64 * 1024]),
                ZipEntrySpec::deflated("above.bin", &payload[..64 * 1024 + 1]),
            ],
            b"",
        ),
    )
    .unwrap();

    // Explicit -j 32 under 8 MiB must fail upfront with exit code 2.
    let o_bad = ExtractOptions {
        max_mem: 8 * 1024 * 1024,
        threads: Some(32),
        ..Default::default()
    };
    assert_eq!(
        run(&z, &td.join("bad"), &o_bad, Arc::new(AtomicBool::new(false)))
            .unwrap_err()
            .code,
        ExitCode::Usage
    );

    // Check boundary with whole_buffer_cap = 64 KiB.
    let o = ExtractOptions {
        whole_buffer_cap: 64 * 1024,
        ..Default::default()
    };
    let d = td.join("out");
    let st = run_serial(&z, &d, o).unwrap();
    assert_eq!(st.whole_buffer_entries, 2);
    assert_eq!(st.streaming_entries, 1);
    assert_eq!(fs::read(d.join("below.bin")).unwrap(), &payload[..64 * 1024 - 1]);
    assert_eq!(fs::read(d.join("at.bin")).unwrap(), &payload[..64 * 1024]);
    assert_eq!(fs::read(d.join("above.bin")).unwrap(), &payload[..64 * 1024 + 1]);
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn overwrite_protects_hardlink_readonly_and_self_archive() {
    let td = temp_dir("overwrite");
    let ext_file = td.join("external.txt");
    fs::write(&ext_file, b"EXTERNAL-ORIGINAL").unwrap();

    let d = td.join("dest");
    fs::create_dir_all(&d).unwrap();
    let target = d.join("target.txt");
    fs::hard_link(&ext_file, &target).unwrap();

    // Mark target read-only on Windows/Unix to verify `-f` handles read-only targets too!
    let mut perms = fs::metadata(&target).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&target, perms).unwrap();

    let z = td.join("upd.zip");
    fs::write(&z, build_zip(&[ZipEntrySpec::deflated("target.txt", b"NEW-CONTENT")], b"")).unwrap();

    // Without `-f` => refuses overwrite (exit code 1).
    let err = run_serial(&z, &d, ExtractOptions::default()).unwrap_err();
    assert_eq!(err.code, ExitCode::Runtime);

    // With `-f` => atomically replaces directory entry WITHOUT modifying external hard-link peer!
    let o_f = ExtractOptions {
        overwrite: true,
        ..Default::default()
    };
    run_serial(&z, &d, o_f.clone()).unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"NEW-CONTENT");
    assert_eq!(fs::read(&ext_file).unwrap(), b"EXTERNAL-ORIGINAL");

    // Failed streamed overwrite must preserve previous target intact and remove temp sibling!
    let mut bad_e = ZipEntrySpec::deflated("target.txt", b"SHOULD-FAIL");
    bad_e.crc ^= 0xFFFF_FFFF;
    let z_bad = td.join("bad_upd.zip");
    fs::write(&z_bad, build_zip(&[bad_e], b"")).unwrap();
    let mut o_bad = o_f.clone();
    o_bad.whole_buffer_cap = 0; // force streaming
    assert_eq!(run_serial(&z_bad, &d, o_bad).unwrap_err().code, ExitCode::Runtime);
    assert_eq!(fs::read(&target).unwrap(), b"NEW-CONTENT");
    let leftovers: Vec<_> = fs::read_dir(&d)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".unzippy."))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

    // Self-archive overwrite rejected cleanly.
    let self_zip = d.join("self.zip");
    fs::write(&self_zip, build_zip(&[ZipEntrySpec::stored("self.zip", b"clobber")], b"")).unwrap();
    assert_eq!(run_serial(&self_zip, &d, o_f).unwrap_err().code, ExitCode::Runtime);

    // Clean read-only flag before removing temp_dir.
    #[cfg(windows)]
    {
        let mut p = fs::metadata(&ext_file).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        p.set_readonly(false);
        let _ = fs::set_permissions(&ext_file, p);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&ext_file, fs::Permissions::from_mode(0o644));
    }
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn cli_auto_dest_stem_extraction() {
    let td = temp_dir("cli-stem");
    let zip_path = td.join("sample_bundle.zip");
    fs::write(&zip_path, build_zip(&[ZipEntrySpec::deflated("hi.txt", b"yo")], b"")).unwrap();
    let bin = env!("CARGO_BIN_EXE_unzippy");
    let status = Command::new(bin)
        .current_dir(&td)
        .args(["sample_bundle.zip", "-j", "1"])
        .status()
        .unwrap();
    assert!(status.success(), "expected exit 0, got {status}");
    assert_eq!(fs::read(td.join("sample_bundle/hi.txt")).unwrap(), b"yo");
    let _ = fs::remove_dir_all(&td);
}

fn run_parallel(
    zip_path: &Path,
    dest: &Path,
    threads: Option<usize>,
    mut opts: ExtractOptions,
) -> Result<unzippy::ExtractStats, UnzippyError> {
    opts.threads = threads;
    opts.force_parallel = true;
    run(zip_path, dest, &opts, Arc::new(AtomicBool::new(false)))
}

#[test]
fn parallel_suite_multi_dir_and_workers() {
    let td = temp_dir("par-suite");
    let mut specs = Vec::new();
    let names: Vec<String> = (0..64).map(|i| format!("d{}/f{i}.bin", i % 8)).collect();
    let payloads: Vec<Vec<u8>> = (0..64)
        .map(|i| vec![(i * 37) as u8; 1024 + (i % 7) * 512])
        .collect();
    for i in 0..64 {
        let s = if i % 2 == 0 {
            ZipEntrySpec::deflated(&names[i], &payloads[i])
        } else {
            ZipEntrySpec::stored(&names[i], &payloads[i])
        };
        specs.push(s);
    }
    let z = td.join("many.zip");
    fs::write(&z, build_zip(&specs, b"")).unwrap();

    for threads in [Some(1), Some(2), None] {
        let d = td.join(format!("out-{threads:?}"));
        let st = run_parallel(&z, &d, threads, ExtractOptions::default()).unwrap();
        assert_eq!(st.files, 64);
        for i in 0..64 {
            assert_eq!(fs::read(d.join(&names[i])).unwrap(), payloads[i]);
        }
    }
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn parallel_streaming_overlap_and_error_cleanup() {
    let td = temp_dir("par-overlap");
    let big_def: Vec<u8> = (0..(3 * 1024 * 1024)).map(|i| ((i * 13) % 251) as u8).collect();
    let big_sto: Vec<u8> = (0..(3 * 1024 * 1024)).map(|i| ((i * 29) % 241) as u8).collect();

    let z = td.join("big.zip");
    fs::write(
        &z,
        build_zip(
            &[
                ZipEntrySpec::deflated("big_def.bin", &big_def),
                ZipEntrySpec::stored("big_sto.bin", &big_sto),
            ],
            b"",
        ),
    )
    .unwrap();

    let d = td.join("out");
    let o = ExtractOptions {
        whole_buffer_cap: 0, // force streaming + overlap ring buffers (>= 2 MiB)
        overlap_streaming: true,
        ..Default::default()
    };
    let st = run_parallel(&z, &d, Some(4), o.clone()).unwrap();
    assert_eq!(st.files, 2);
    assert_eq!(st.streaming_entries, 2);
    assert!(st.peak_pool_retained > 0, "expected overlap pool chunks to be reserved");
    assert_eq!(fs::read(d.join("big_def.bin")).unwrap(), big_def);
    assert_eq!(fs::read(d.join("big_sto.bin")).unwrap(), big_sto);

    // Corrupt CRC of a >2 MiB overlapped streamed file -> must fail (exit 1) and remove partial file!
    let mut bad = ZipEntrySpec::deflated("corrupt_big.bin", &big_def);
    bad.crc ^= 0xDEAD_BEEF;
    let z_bad = td.join("bad_big.zip");
    fs::write(&z_bad, build_zip(&[bad], b"")).unwrap();
    let d_bad = td.join("out_bad");
    let err = run_parallel(&z_bad, &d_bad, Some(4), o).unwrap_err();
    assert_eq!(err.code, ExitCode::Runtime);
    assert!(!d_bad.join("corrupt_big.bin").exists());
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn parallel_max_mem_budget_enforced() {
    let td = temp_dir("par-mem");
    let payload: Vec<u8> = (0..(1024 * 1024)).map(|i| (i % 199) as u8).collect();
    let names: Vec<String> = (0..12).map(|i| format!("f{i}.bin")).collect();
    let specs: Vec<ZipEntrySpec<'_>> = names
        .iter()
        .map(|n| ZipEntrySpec::deflated(n, &payload))
        .collect();
    let z = td.join("mem.zip");
    fs::write(&z, build_zip(&specs, b"")).unwrap();

    let d = td.join("out");
    let o = ExtractOptions {
        max_mem: 8 * 1024 * 1024,
        whole_buffer_cap: 16 * 1024 * 1024,
        ..Default::default()
    };
    let st = run_parallel(&z, &d, Some(4), o).unwrap();
    assert_eq!(st.files, 12);
    assert!(
        st.peak_pool_retained <= 8 * 1024 * 1024,
        "peak_pool_retained {} exceeded 8 MiB",
        st.peak_pool_retained
    );
    for n in &names {
        assert_eq!(fs::read(d.join(n)).unwrap(), payload);
    }
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn tiled_2979_eocd_dos_rejected_fast() {
    let td = temp_dir("eocd-dos");
    // 2,979 back-to-back 22-byte EOCD records (65,538 bytes).
    let mut data = Vec::with_capacity(2979 * 22);
    for i in 0..2979usize {
        let comment_len = ((2979 - 1 - i) * 22) as u16;
        let mut rec = Vec::with_capacity(22);
        rec.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        rec.extend_from_slice(&0u16.to_le_bytes());
        rec.extend_from_slice(&0u16.to_le_bytes());
        rec.extend_from_slice(&1u16.to_le_bytes());
        rec.extend_from_slice(&1u16.to_le_bytes());
        rec.extend_from_slice(&46u32.to_le_bytes());
        rec.extend_from_slice(&0u32.to_le_bytes());
        rec.extend_from_slice(&comment_len.to_le_bytes());
        data.extend_from_slice(&rec);
    }
    let z = td.join("dos.zip");
    fs::write(&z, &data).unwrap();
    let t0 = std::time::Instant::now();
    let err = run_serial(&z, &td.join("out"), ExtractOptions::default()).unwrap_err();
    assert_eq!(err.code, ExitCode::Rejected);
    assert!(t0.elapsed() < std::time::Duration::from_secs(2));
    assert!(!td.join("out").exists());
    let _ = fs::remove_dir_all(&td);
}

fn build_zip64_single(name: &str, data: &[u8], bad_record_size: bool) -> Vec<u8> {
    let comp = deflate_raw(data);
    let crc = crc32(data);
    let mut out = Vec::new();
    let lfh_off = out.len() as u64;
    let mut z64_extra = Vec::new();
    z64_extra.extend_from_slice(&0x0001u16.to_le_bytes());
    z64_extra.extend_from_slice(&24u16.to_le_bytes()); // uncomp + comp + offset
    z64_extra.extend_from_slice(&(data.len() as u64).to_le_bytes());
    z64_extra.extend_from_slice(&(comp.len() as u64).to_le_bytes());
    z64_extra.extend_from_slice(&lfh_off.to_le_bytes());

    // LFH
    out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
    out.extend_from_slice(&45u16.to_le_bytes());
    out.extend_from_slice(&0x0800u16.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&((2026 - 1980) << 9 | 12 << 5 | 29u16).to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(comp.len() as u32).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&comp);

    // CD
    let cd_start = out.len() as u64;
    out.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
    out.extend_from_slice(&((3u16 << 8) | 45).to_le_bytes());
    out.extend_from_slice(&45u16.to_le_bytes());
    out.extend_from_slice(&0x0800u16.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&((2026 - 1980) << 9 | 12 << 5 | 29u16).to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // sentinel comp
    out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // sentinel uncomp
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&(z64_extra.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(0o100644u32 << 16).to_le_bytes());
    out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // sentinel lfh_off
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(&z64_extra);
    let cd_size = (out.len() as u64) - cd_start;

    // ZIP64 EOCD
    let eocd64_off = out.len() as u64;
    let rec_size: u64 = if bad_record_size { 40 } else { 44 };
    out.extend_from_slice(&0x0606_4B50u32.to_le_bytes());
    out.extend_from_slice(&rec_size.to_le_bytes());
    out.extend_from_slice(&45u16.to_le_bytes());
    out.extend_from_slice(&45u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // disk_num
    out.extend_from_slice(&0u32.to_le_bytes()); // cd_start_disk
    out.extend_from_slice(&1u64.to_le_bytes()); // entries_on_disk
    out.extend_from_slice(&1u64.to_le_bytes()); // total_entries
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_start.to_le_bytes());

    // ZIP64 EOCD Locator
    out.extend_from_slice(&0x0706_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&eocd64_off.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());

    // Legacy EOCD with sentinels
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn zip64_extra_and_locator_round_trip() {
    let td = temp_dir("zip64");
    let z_ok = td.join("ok64.zip");
    fs::write(&z_ok, build_zip64_single("hello64.txt", b"zip64 works!", false)).unwrap();
    let d = td.join("out");
    run_parallel(&z_ok, &d, Some(2), ExtractOptions::default()).unwrap();
    assert_eq!(fs::read(d.join("hello64.txt")).unwrap(), b"zip64 works!");

    let z_bad = td.join("bad64.zip");
    fs::write(&z_bad, build_zip64_single("bad64.txt", b"nope", true)).unwrap();
    let err = run_serial(&z_bad, &td.join("out_bad"), ExtractOptions::default()).unwrap_err();
    assert_eq!(err.code, ExitCode::Rejected);
    assert!(!td.join("out_bad").exists());
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn extended_timestamp_0x5455_restored_and_skipped() {
    let td = temp_dir("mtime-5455");
    let target_epoch: u32 = 1_700_000_000; // 2023-11-14T22:13:20Z
    let mut cd_extra = Vec::new();
    cd_extra.extend_from_slice(&0x5455u16.to_le_bytes());
    cd_extra.extend_from_slice(&5u16.to_le_bytes());
    cd_extra.push(0x01); // mtime present
    cd_extra.extend_from_slice(&target_epoch.to_le_bytes());

    let mut e = ZipEntrySpec::stored("ts.txt", b"timestamped");
    e.cd_extra = cd_extra;
    let z = td.join("ts.zip");
    fs::write(&z, build_zip(&[e], b"")).unwrap();

    let d1 = td.join("with_times");
    run_parallel(&z, &d1, Some(2), ExtractOptions::default()).unwrap();
    let m1 = fs::metadata(d1.join("ts.txt")).unwrap().modified().unwrap();
    let secs1 = m1.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    assert_eq!(secs1, target_epoch as u64);

    let d2 = td.join("no_times");
    let o2 = ExtractOptions {
        restore_times: false,
        ..Default::default()
    };
    run_parallel(&z, &d2, Some(2), o2).unwrap();
    let m2 = fs::metadata(d2.join("ts.txt")).unwrap().modified().unwrap();
    let secs2 = m2.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    assert_ne!(secs2, target_epoch as u64);
    let _ = fs::remove_dir_all(&td);
}

#[test]
fn fuzz_parse_plan_seeds_no_panic() {
    use unzippy::plan::{DEFAULT_MAX_DEPTH, DEFAULT_MAX_DIRS, PlanLimits, build_plan};
    use unzippy::zip::parse_index_from_slice;

    let seeds: Vec<Vec<u8>> = vec![
        vec![],
        vec![0u8; 21],
        vec![0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0, 0, 0],
        empty_eocd(0),
        empty_eocd(123),
        build_zip(&[ZipEntrySpec::deflated("ok/a.txt", b"hello")], b""),
        build_zip64_single("z64.bin", b"zip64 payload", false),
        build_zip64_single("z64_bad.bin", b"bad", true),
        (0..2048u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect(),
    ];
    let limits = PlanLimits {
        max_index_mem: 4 * 1024 * 1024,
        max_depth: DEFAULT_MAX_DEPTH,
        max_dirs: DEFAULT_MAX_DIRS,
        max_output: Some(64 * 1024 * 1024),
        resolve_times: true,
        verify_only: false,
    };
    for seed in &seeds {
        let Ok(index) = parse_index_from_slice(seed, 4 * 1024 * 1024) else {
            continue;
        };
        let Ok(plan) = build_plan(&index, &limits) else {
            continue;
        };
        for dir in &plan.dirs[1..] {
            assert!(!dir.name.is_empty());
            assert_ne!(dir.name, "..");
            assert!(!dir.name.contains('/'));
        }
        for entry in &plan.entries {
            assert!(entry.next_lfh_offset <= index.cd_start);
        }
    }
}

fn make_realistic_entropy_payload(size: usize) -> Vec<u8> {
    // Mix structured English/JSON-like records with deterministic PRNG tokens to hit ~3-4x deflate ratio.
    let templates: [&[u8]; 4] = [
        b"{\"event\":\"request\",\"service\":\"edge-gw\",\"status\":200,\"region\":\"eu-central-1\",\"payload\":\"",
        b"SELECT id, user_id, path, size_bytes, crc32 FROM archive_entries ORDER BY offset LIMIT 64; ",
        b"INFO worker=04 elapsed_ms=12.48 bytes_read=65536 cache=hit retry=0 trace=",
        b"pub fn decode_block(src: &[u8], dst: &mut [u8]) -> Result<usize, Error> { Ok(0) } // ",
    ];
    let mut out = Vec::with_capacity(size);
    let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
    let hex = b"0123456789abcdef";
    while out.len() < size {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let tpl = templates[((s >> 32) as usize) % templates.len()];
        let take = tpl.len().min(size - out.len());
        out.extend_from_slice(&tpl[..take]);
        if out.len() >= size {
            break;
        }
        // Emit 16..=40 pseudo-random bytes (lowers compressibility toward ~3-4x).
        let n_hex = 16 + (((s >> 16) as usize) % 24);
        for _ in 0..n_hex {
            if out.len() >= size {
                break;
            }
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
            out.push(hex[((s >> 28) & 0xF) as usize]);
        }
        if out.len() < size {
            out.push(b'\n');
        }
    }
    out
}

fn make_mixed_stored_dynamic_payload(size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(size);
    let mut s: u64 = 0x1234_5678_9ABC_DEF0;
    let chunk = 512 * 1024;
    let mut idx = 0usize;
    while out.len() < size {
        let take = chunk.min(size - out.len());
        if idx % 2 == 0 {
            // Incompressible block -> zlib emits Stored (BTYPE=00) block.
            for _ in 0..take {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                out.push((s >> 33) as u8);
            }
        } else {
            // Compressible text -> zlib emits Dynamic (BTYPE=10) block.
            out.extend_from_slice(&make_realistic_entropy_payload(take));
        }
        idx += 1;
    }
    out
}

fn deflate_default(data: &[u8]) -> Vec<u8> {
    use flate2::{Compress, Compression, FlushCompress};
    let mut comp = Compress::new(Compression::default(), false);
    let mut out = vec![0u8; data.len() + data.len() / 16 + 1024];
    let st = comp.compress(data, &mut out, FlushCompress::Finish).unwrap();
    assert_eq!(st, flate2::Status::StreamEnd);
    out.truncate(comp.total_out() as usize);
    out
}

#[test]
fn phase2_parallel_deflate_round_trip_and_modes() {
    let td = temp_dir("phase2-rt");

    // 1. Mixed Stored + Dynamic (~16 MiB, ~8 MiB compressed -> triggers parallel splits).
    let mixed = make_mixed_stored_dynamic_payload(16 * 1024 * 1024);
    let mixed_spec = ZipEntrySpec {
        name: b"mixed.bin",
        flags: 0x0800,
        method: 8,
        crc: crc32(&mixed),
        comp: deflate_default(&mixed),
        uncomp_size: mixed.len() as u64,
        lfh_extra: Vec::new(),
        cd_extra: Vec::new(),
        creator_os: 3,
        ext_attrs: 0o100644 << 16,
        disk_start: 0,
        lfh_sig: 0x0403_4B50,
        cd_sig: 0x0201_4B50,
        lfh_method_override: None,
        lfh_flags_override: None,
    };
    let z_mixed = td.join("mixed.zip");
    fs::write(&z_mixed, build_zip(&[mixed_spec], b"")).unwrap();

    let o_par = ExtractOptions {
        threads: Some(4),
        whole_buffer_cap: 0, // force streaming path so parallel DEFLATE runs on test fixtures
        parallel_deflate: true,
        parallel_deflate_min_comp: 64 * 1024,
        ..Default::default()
    };
    let d_mixed = td.join("out_mixed");
    let st_m = run(&z_mixed, &d_mixed, &o_par, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(st_m.files, 1);
    assert_eq!(fs::read(d_mixed.join("mixed.bin")).unwrap(), mixed);

    // Verify-only `-t` mode matches cleanly too.
    let o_test = ExtractOptions {
        verify_only: true,
        ..o_par.clone()
    };
    let st_t = run(&z_mixed, &td.join("unused"), &o_test, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(st_t.files, 1);
    assert!(!td.join("unused").exists());

    // 2. Realistic ~3.5x entropy data (~20 MiB uncompressed -> ~5 MiB compressed, Dynamic blocks).
    let real = make_realistic_entropy_payload(20 * 1024 * 1024);
    let real_spec = ZipEntrySpec {
        name: b"real.txt",
        flags: 0x0800,
        method: 8,
        crc: crc32(&real),
        comp: deflate_default(&real),
        uncomp_size: real.len() as u64,
        lfh_extra: Vec::new(),
        cd_extra: Vec::new(),
        creator_os: 3,
        ext_attrs: 0o100644 << 16,
        disk_start: 0,
        lfh_sig: 0x0403_4B50,
        cd_sig: 0x0201_4B50,
        lfh_method_override: None,
        lfh_flags_override: None,
    };
    let z_real = td.join("real.zip");
    fs::write(&z_real, build_zip(&[real_spec], b"")).unwrap();
    let d_real = td.join("out_real");
    let st_r = run(&z_real, &d_real, &o_par, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(st_r.files, 1);
    assert!(st_r.workers_used >= 2, "expected parallel DEFLATE workers >= 2, got {}", st_r.workers_used);
    assert_eq!(fs::read(d_real.join("real.txt")).unwrap(), real);

    // 3. Tight `--max-mem 16 MiB` must complete cleanly without OOM.
    let o_tight = ExtractOptions {
        max_mem: 16 * 1024 * 1024,
        ..o_par.clone()
    };
    let d_tight = td.join("out_tight");
    run(&z_real, &d_tight, &o_tight, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(fs::read(d_tight.join("real.txt")).unwrap(), real);

    // 4. Multi-block small compressible (~2 MiB) & single-block fallback.
    let small_comp_data = make_realistic_entropy_payload(2 * 1024 * 1024);
    let z_small = td.join("small.zip");
    fs::write(&z_small, build_zip(&[ZipEntrySpec::deflated("small.bin", &small_comp_data)], b"")).unwrap();
    let d_small = td.join("out_small");
    run(&z_small, &d_small, &o_par, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(fs::read(d_small.join("small.bin")).unwrap(), small_comp_data);

    let single_block = vec![b'A'; 128 * 1024];
    let z_single = td.join("single.zip");
    fs::write(&z_single, build_zip(&[ZipEntrySpec::deflated("single.bin", &single_block)], b"")).unwrap();
    let d_single = td.join("out_single");
    run(&z_single, &d_single, &o_par, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(fs::read(d_single.join("single.bin")).unwrap(), single_block);

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn phase2_parallel_deflate_rejects_bad_crc_trailing_and_truncated() {
    let td = temp_dir("phase2-err");
    let data = make_mixed_stored_dynamic_payload(4 * 1024 * 1024);
    let comp = deflate_default(&data);
    let valid_crc = crc32(&data);

    let o_par = ExtractOptions {
        threads: Some(4),
        whole_buffer_cap: 0, // force streaming path so parallel DEFLATE runs on test fixtures
        parallel_deflate: true,
        parallel_deflate_min_comp: 64 * 1024,
        ..Default::default()
    };

    // 1. Corrupt CRC.
    let mut bad_crc = ZipEntrySpec {
        name: b"bad_crc.bin",
        flags: 0x0800,
        method: 8,
        crc: valid_crc ^ 0xFFFF_FFFF,
        comp: comp.clone(),
        uncomp_size: data.len() as u64,
        lfh_extra: Vec::new(),
        cd_extra: Vec::new(),
        creator_os: 3,
        ext_attrs: 0o100644 << 16,
        disk_start: 0,
        lfh_sig: 0x0403_4B50,
        cd_sig: 0x0201_4B50,
        lfh_method_override: None,
        lfh_flags_override: None,
    };
    let z_crc = td.join("crc.zip");
    fs::write(&z_crc, build_zip(&[bad_crc.clone()], b"")).unwrap();
    let d_crc = td.join("out_crc");
    let err = run(&z_crc, &d_crc, &o_par, Arc::new(AtomicBool::new(false))).unwrap_err();
    assert_eq!(err.code, ExitCode::Runtime);
    assert!(!d_crc.join("bad_crc.bin").exists());

    // 2. Trailing compressed byte after BFINAL.
    bad_crc.name = b"trailing.bin";
    bad_crc.crc = valid_crc;
    bad_crc.comp.push(0x00);
    let z_trail = td.join("trail.zip");
    fs::write(&z_trail, build_zip(&[bad_crc.clone()], b"")).unwrap();
    let d_trail = td.join("out_trail");
    let err2 = run(&z_trail, &d_trail, &o_par, Arc::new(AtomicBool::new(false))).unwrap_err();
    assert_eq!(err2.code, ExitCode::Runtime);
    assert!(!d_trail.join("trailing.bin").exists());

    // 3. Truncated compressed stream.
    bad_crc.name = b"trunc.bin";
    bad_crc.comp = comp[..comp.len() - 64].to_vec();
    let z_trunc = td.join("trunc.zip");
    fs::write(&z_trunc, build_zip(&[bad_crc], b"")).unwrap();
    let d_trunc = td.join("out_trunc");
    let err3 = run(&z_trunc, &d_trunc, &o_par, Arc::new(AtomicBool::new(false))).unwrap_err();
    assert_eq!(err3.code, ExitCode::Runtime);
    assert!(!d_trunc.join("trunc.bin").exists());

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn zstd_round_trip_small_medium_large_and_dir() {
    let td = temp_dir("zstd-rt");
    let small = b"hello zstd small payload!".repeat(64);
    let medium: Vec<u8> = (0..(512 * 1024)).map(|i| ((i * 17) % 251) as u8).collect();
    let large: Vec<u8> = (0..(3 * 1024 * 1024)).map(|i| ((i * 31) % 241) as u8).collect();
    let mut zdir = ZipEntrySpec::zstd("zdir/", &[]);
    zdir.ext_attrs = 0o040755 << 16;

    let z = td.join("zstd.zip");
    fs::write(
        &z,
        build_zip(
            &[
                zdir,
                ZipEntrySpec::zstd("empty.bin", &[]),
                ZipEntrySpec::zstd("small.txt", &small),
                ZipEntrySpec::zstd("med.bin", &medium),
                ZipEntrySpec::zstd("large.bin", &large),
            ],
            b"",
        ),
    )
    .unwrap();

    // 1. Serial (`-j 1`) covering small-scratch, pooled whole-buffer, and streaming.
    let d_ser = td.join("out_ser");
    let st_ser = run_serial(&z, &d_ser, ExtractOptions::default()).unwrap();
    assert_eq!(st_ser.files, 4);
    assert_eq!(st_ser.dirs_validated, 1);
    assert_eq!(fs::read(d_ser.join("empty.bin")).unwrap(), b"");
    assert_eq!(fs::read(d_ser.join("small.txt")).unwrap(), small);
    assert_eq!(fs::read(d_ser.join("med.bin")).unwrap(), medium);
    assert_eq!(fs::read(d_ser.join("large.bin")).unwrap(), large);

    // 2. Parallel (`Some(4)`) with forced overlapped streaming (`whole_buffer_cap: 0`).
    let d_par = td.join("out_par");
    let o_par = ExtractOptions {
        whole_buffer_cap: 0,
        overlap_streaming: true,
        ..Default::default()
    };
    let st_par = run_parallel(&z, &d_par, Some(4), o_par).unwrap();
    assert_eq!(st_par.files, 4);
    // `empty.bin` has `uncomp_size == 0 <= whole_buffer_cap (0)`, so it takes whole-buffer;
    // the 3 non-empty entries (`small.txt`, `med.bin`, `large.bin`) all stream.
    assert_eq!(st_par.streaming_entries, 3);
    assert_eq!(st_par.whole_buffer_entries, 1);
    assert_eq!(fs::read(d_par.join("empty.bin")).unwrap(), b"");
    assert_eq!(fs::read(d_par.join("small.txt")).unwrap(), small);
    assert_eq!(fs::read(d_par.join("med.bin")).unwrap(), medium);
    assert_eq!(fs::read(d_par.join("large.bin")).unwrap(), large);

    // 3. Verify-only (`-t`).
    let o_test = ExtractOptions {
        verify_only: true,
        ..Default::default()
    };
    let st_t = run_parallel(&z, &td.join("unused"), Some(4), o_test).unwrap();
    assert_eq!(st_t.files, 4);
    assert_eq!(st_t.dirs_validated, 1);
    assert!(!td.join("unused").exists());

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn zstd_integrity_truncation_trailing_multiframe_overflow_and_rejection() {
    let td = temp_dir("zstd-int");
    let data = b"zstd integrity test data line\n".repeat(4096);
    let comp = zstd_raw(&data);
    let valid_crc = crc32(&data);

    let o_wb = ExtractOptions {
        whole_buffer_cap: 16 * 1024 * 1024,
        ..Default::default()
    };
    let o_st = ExtractOptions {
        whole_buffer_cap: 0,
        ..Default::default()
    };

    // 1. Concatenated valid Zstd frames must succeed on both whole-buffer and streaming paths.
    let part1 = b"first zstd frame payload\n".repeat(128);
    let part2 = b"second zstd frame payload!\n".repeat(256);
    let mut joined_raw = part1.clone();
    joined_raw.extend_from_slice(&part2);
    let mut joined_comp = zstd_raw(&part1);
    joined_comp.extend_from_slice(&zstd_raw(&part2));
    let mut multi_e = ZipEntrySpec::zstd("multi.bin", &[]);
    multi_e.comp = joined_comp;
    multi_e.uncomp_size = joined_raw.len() as u64;
    multi_e.crc = crc32(&joined_raw);
    let z_multi = td.join("multi.zip");
    fs::write(&z_multi, build_zip(&[multi_e], b"")).unwrap();
    let d_m1 = td.join("m_wb");
    run_serial(&z_multi, &d_m1, o_wb.clone()).unwrap();
    assert_eq!(fs::read(d_m1.join("multi.bin")).unwrap(), joined_raw);
    let d_m2 = td.join("m_st");
    run_serial(&z_multi, &d_m2, o_st.clone()).unwrap();
    assert_eq!(fs::read(d_m2.join("multi.bin")).unwrap(), joined_raw);

    // 2. Runtime errors on BOTH whole-buffer and streaming paths.
    let bad_cases: Vec<(&str, Vec<u8>, u64, u32)> = vec![
        ("trunc", comp[..comp.len() - 5].to_vec(), data.len() as u64, valid_crc),
        (
            "trail00",
            {
                let mut v = comp.clone();
                v.push(0x00);
                v
            },
            data.len() as u64,
            valid_crc,
        ),
        (
            "trailff",
            {
                let mut v = comp.clone();
                v.push(0xFF);
                v
            },
            data.len() as u64,
            valid_crc,
        ),
        ("under_uncomp", comp.clone(), (data.len() - 1) as u64, valid_crc),
        ("over_uncomp", comp.clone(), (data.len() + 1) as u64, valid_crc),
        ("bad_crc", comp.clone(), data.len() as u64, valid_crc ^ 0xFFFF_FFFF),
    ];

    for (label, cbytes, uncomp, crc) in bad_cases {
        let mut e = ZipEntrySpec::zstd("bad.bin", &[]);
        e.comp = cbytes;
        e.uncomp_size = uncomp;
        e.crc = crc;
        let zp = td.join(format!("{label}.zip"));
        fs::write(&zp, build_zip(&[e], b"")).unwrap();

        let dwb = td.join(format!("wb-{label}"));
        let err_wb = run_serial(&zp, &dwb, o_wb.clone()).unwrap_err();
        assert_eq!(err_wb.code, ExitCode::Runtime, "whole-buffer should fail for {label}");
        assert!(!dwb.join("bad.bin").exists());

        let dst = td.join(format!("st-{label}"));
        let err_st = run_serial(&zp, &dst, o_st.clone()).unwrap_err();
        assert_eq!(err_st.code, ExitCode::Runtime, "streaming should fail for {label}");
        assert!(!dst.join("bad.bin").exists());
    }

    // 3. Upfront rejection (exit 3) for Zstd comp_size < 4 and unsupported method 98 (PPMd).
    let mut tiny_z = ZipEntrySpec::zstd("tiny.bin", &[]);
    tiny_z.comp = vec![0x28, 0xB5, 0x2F];
    tiny_z.uncomp_size = 0;
    tiny_z.crc = 0;
    let z_tiny = td.join("tiny_z.zip");
    fs::write(&z_tiny, build_zip(&[tiny_z], b"")).unwrap();
    let d_tiny = td.join("out_tiny");
    assert_eq!(run_serial(&z_tiny, &d_tiny, ExtractOptions::default()).unwrap_err().code, ExitCode::Rejected);
    assert!(!d_tiny.exists());

    let mut ppmd = ZipEntrySpec::stored("ppmd.bin", b"not actually ppmd");
    ppmd.method = 98;
    let z_ppmd = td.join("ppmd.zip");
    fs::write(&z_ppmd, build_zip(&[ppmd], b"")).unwrap();
    let d_ppmd = td.join("out_ppmd");
    assert_eq!(run_serial(&z_ppmd, &d_ppmd, ExtractOptions::default()).unwrap_err().code, ExitCode::Rejected);
    assert!(!d_ppmd.exists());

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn cli_version_flag() {
    let bin = env!("CARGO_BIN_EXE_unzippy");
    for flag in ["--version", "-V"] {
        let out = Command::new(bin).arg(flag).output().unwrap();
        assert!(out.status.success(), "{flag} failed: {:?}", out.status);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            concat!("unzippy ", env!("CARGO_PKG_VERSION"))
        );
    }
}

#[test]
fn phase2_parallel_deflate_incompressible_stored_blocks_scales() {
    let td = temp_dir("phase2-incomp");
    // Build deterministic 24 MiB ~2%-compressed payload (97% LCG pseudo-random + 3% periodic markers),
    // mimicking an already-compressed GeoTIFF wrapped in Deflate (`BTYPE=00` Stored + Dynamic blocks).
    let total_size = 24 * 1024 * 1024;
    let mut data = Vec::with_capacity(total_size);
    let mut state: u64 = 0x1234_5678_9ABC_DEF0;
    let marker = [0x00u8, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06];
    while data.len() < total_size {
        let rand_end = (data.len() + 32_000).min(total_size);
        while data.len() < rand_end {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let bytes = state.to_le_bytes();
            let take = (rand_end - data.len()).min(8);
            data.extend_from_slice(&bytes[..take]);
        }
        let mark_end = (data.len() + 800).min(total_size);
        let mut mi = 0usize;
        while data.len() < mark_end {
            data.push(marker[mi & 7]);
            mi += 1;
        }
    }

    let z = td.join("incomp.zip");
    fs::write(
        &z,
        build_zip(&[ZipEntrySpec::deflated("fake_geotiff.tif", &data)], b""),
    )
    .unwrap();

    let o_par = ExtractOptions {
        threads: Some(4),
        whole_buffer_cap: 0,
        parallel_deflate: true,
        parallel_deflate_min_comp: 64 * 1024,
        ..Default::default()
    };
    let d_out = td.join("out");
    let st = run(&z, &d_out, &o_par, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(st.files, 1);
    assert!(
        st.workers_used >= 2,
        "expected parallel waves on 2%-compressed Stored+Dynamic stream, got workers_used={}",
        st.workers_used
    );
    assert_eq!(fs::read(d_out.join("fake_geotiff.tif")).unwrap(), data);

    // Verify `-t` mode also executes parallel waves.
    let o_test = ExtractOptions {
        verify_only: true,
        ..o_par
    };
    let st_t = run(&z, &td.join("unused"), &o_test, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(st_t.files, 1);
    assert!(
        st_t.workers_used >= 2,
        "expected parallel waves in -t mode, got workers_used={}",
        st_t.workers_used
    );

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn cli_list_mode_and_glob_entry_filtering() {
    let td = temp_dir("list-filter");
    let mut d_docs = ZipEntrySpec::stored("docs/", &[]);
    d_docs.ext_attrs = 0o040755 << 16;
    let mut d_unused = ZipEntrySpec::stored("unused/nested/", &[]);
    d_unused.ext_attrs = 0o040755 << 16;

    let z = td.join("bundle.zip");
    fs::write(
        &z,
        build_zip(
            &[
                d_docs,
                d_unused,
                ZipEntrySpec::deflated("docs/readme.md", b"hello docs"),
                ZipEntrySpec::zstd("docs/guide.md", b"hello zstd guide"),
                ZipEntrySpec::stored("images/map.tif", b"TIFFDATA"),
                ZipEntrySpec::deflated("unused/nested/skip.txt", b"do not extract"),
            ],
            b"",
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_unzippy");

    // 1. Full `-l` listing (zero extraction, shows Stored/Defl/Zstd + footer).
    let list_all = Command::new(bin).args(["-l", z.to_str().unwrap()]).output().unwrap();
    assert!(list_all.status.success(), "list failed: {:?}", list_all);
    let stdout_all = String::from_utf8_lossy(&list_all.stdout);
    assert!(stdout_all.contains("docs/readme.md"), "{stdout_all}");
    assert!(stdout_all.contains("docs/guide.md"), "{stdout_all}");
    assert!(stdout_all.contains("Zstd"), "{stdout_all}");
    assert!(stdout_all.contains("images/map.tif"), "{stdout_all}");
    assert!(stdout_all.contains("4 files, 2 dirs"), "{stdout_all}");

    // 2. Filtered `-l` with `*.md`.
    let list_md = Command::new(bin)
        .args([z.to_str().unwrap(), "-l", "*.md"])
        .output()
        .unwrap();
    assert!(list_md.status.success());
    let stdout_md = String::from_utf8_lossy(&list_md.stdout);
    assert!(stdout_md.contains("docs/readme.md"), "{stdout_md}");
    assert!(stdout_md.contains("docs/guide.md"), "{stdout_md}");
    assert!(!stdout_md.contains("images/map.tif"), "{stdout_md}");
    assert!(!stdout_md.contains("skip.txt"), "{stdout_md}");
    assert!(stdout_md.contains("2 files"), "{stdout_md}");

    // 3. Selective extraction (`*.tif` and `docs/*.md`) must ONLY create matched dirs/files!
    let out_sel = td.join("sel");
    let ext = Command::new(bin)
        .args([
            z.to_str().unwrap(),
            "-d",
            out_sel.to_str().unwrap(),
            "*.tif",
            "docs/readme.md",
        ])
        .output()
        .unwrap();
    assert!(ext.status.success(), "selective extract failed: {:?}", ext);
    assert_eq!(fs::read(out_sel.join("images/map.tif")).unwrap(), b"TIFFDATA");
    assert_eq!(fs::read(out_sel.join("docs/readme.md")).unwrap(), b"hello docs");
    assert!(!out_sel.join("docs/guide.md").exists());
    assert!(!out_sel.join("unused").exists(), "unneeded dirs must be pruned!");

    // 4. Selective `-t` verification with directory prefix `docs/`.
    let test_sel = Command::new(bin)
        .args([z.to_str().unwrap(), "-t", "docs/", "--stats"])
        .output()
        .unwrap();
    assert!(test_sel.status.success());
    let stderr_t = String::from_utf8_lossy(&test_sel.stderr);
    assert!(stderr_t.contains("files=2"), "{stderr_t}");

    // 5. Non-matching pattern exits cleanly with 0 files and does not create dest dir.
    let out_none = td.join("none");
    let ext_none = Command::new(bin)
        .args([z.to_str().unwrap(), "-d", out_none.to_str().unwrap(), "*.nope"])
        .output()
        .unwrap();
    assert!(ext_none.status.success());
    assert!(!out_none.exists());

    // 6. Conflicting `-l -t` returns ExitCode::Usage (2).
    let conflict = Command::new(bin)
        .args([z.to_str().unwrap(), "-l", "-t"])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(ExitCode::Usage as i32));

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn m42_seek_index_round_trip_and_tamper_resistance() {
    use unzippy::seek_index::SeekIndexStore;

    let td = temp_dir("m42-seek-index");
    let data = make_realistic_entropy_payload(20 * 1024 * 1024);
    let comp = deflate_default(&data);
    let valid_crc = crc32(&data);
    let spec = ZipEntrySpec {
        name: b"real_huge.txt",
        flags: 0x0800,
        method: 8,
        crc: valid_crc,
        comp: comp.clone(),
        uncomp_size: data.len() as u64,
        lfh_extra: Vec::new(),
        cd_extra: Vec::new(),
        creator_os: 3,
        ext_attrs: 0o100644 << 16,
        disk_start: 0,
        lfh_sig: 0x0403_4B50,
        cd_sig: 0x0201_4B50,
        lfh_method_override: None,
        lfh_flags_override: None,
    };
    let z = td.join("real.zip");
    fs::write(&z, build_zip(std::slice::from_ref(&spec), b"")).unwrap();
    let idx_path = td.join("real.uzpx");

    let base_opts = ExtractOptions {
        threads: Some(4),
        whole_buffer_cap: 0,
        parallel_deflate: true,
        parallel_deflate_min_comp: 64 * 1024,
        seek_index: Some(idx_path.clone()),
        ..Default::default()
    };

    // 1. Pass 1 (`-t`): builds and atomically publishes verified sidecar.
    let o_pass1 = ExtractOptions {
        verify_only: true,
        ..base_opts.clone()
    };
    let st1 = run(&z, &td.join("unused"), &o_pass1, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(st1.files, 1);
    assert_eq!(st1.seek_hint_chunks_verified, 0);
    assert!(!st1.seek_hint_rejected);
    assert!(idx_path.is_file(), "sidecar should be written on pass 1");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&idx_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "sidecar must be created with 0600 permissions");
    }

    let loaded = SeekIndexStore::load_untrusted(&idx_path);
    assert_eq!(loaded.entries.len(), 1);
    assert!(
        loaded.entries[0].splits.len() >= 2,
        "expected >= 2 recorded splits, got {}",
        loaded.entries[0].splits.len()
    );

    // 2. Pass 2 (extract AND `-t`): consumes verified hints directly via libdeflate.
    let d_pass2 = td.join("out_pass2");
    let st2 = run(&z, &d_pass2, &base_opts, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(st2.files, 1);
    assert!(
        st2.seek_hint_chunks_verified >= 2,
        "expected >= 2 verified hint chunks, got {}",
        st2.seek_hint_chunks_verified
    );
    assert!(!st2.seek_hint_rejected);
    assert_eq!(fs::read(d_pass2.join("real_huge.txt")).unwrap(), data);

    let st2_t = run(&z, &td.join("unused"), &o_pass1, Arc::new(AtomicBool::new(false))).unwrap();
    assert!(st2_t.seek_hint_chunks_verified >= 2);
    assert!(!st2_t.seek_hint_rejected);

    // 3. Adversarial Tamper A: flip 1 bit in dictionary of split 0 -> MUST detect, reject, and recover!
    let mut tampered_dict = loaded.clone();
    assert!(!tampered_dict.entries[0].splits[0].tail.is_empty());
    tampered_dict.entries[0].splits[0].tail[0] ^= 0x01;
    let tamper_dict_path = td.join("tamper_dict.uzpx");
    tampered_dict.save_atomic(&tamper_dict_path).unwrap();

    let o_tdict = ExtractOptions {
        seek_index: Some(tamper_dict_path.clone()),
        ..base_opts.clone()
    };
    let d_tdict = td.join("out_tdict");
    let st_td = run(&z, &d_tdict, &o_tdict, Arc::new(AtomicBool::new(false))).unwrap();
    assert!(
        st_td.seek_hint_rejected,
        "1-bit dictionary tamper must trigger hint rejection"
    );
    assert_eq!(fs::read(d_tdict.join("real_huge.txt")).unwrap(), data);
    // Wave 0.2b: rejected sidecar was replaced with freshly verified splits -> next run succeeds cleanly!
    let d_tdict2 = td.join("out_tdict2");
    let st_td2 = run(&z, &d_tdict2, &o_tdict, Arc::new(AtomicBool::new(false))).unwrap();
    assert!(
        !st_td2.seek_hint_rejected && st_td2.seek_hint_chunks_verified >= 1,
        "replaced sidecar should verify cleanly on subsequent run: {st_td2:?}"
    );
    assert_eq!(fs::read(d_tdict2.join("real_huge.txt")).unwrap(), data);

    // 4. Adversarial Tamper B: shift split 0 bit offset -> MUST detect, reject, recover, and replace!
    let mut tampered_off = loaded.clone();
    tampered_off.entries[0].splits[0].start_bit += 7;
    let tamper_off_path = td.join("tamper_off.uzpx");
    tampered_off.save_atomic(&tamper_off_path).unwrap();

    let o_toff = ExtractOptions {
        seek_index: Some(tamper_off_path.clone()),
        ..base_opts.clone()
    };
    let d_toff = td.join("out_toff");
    let st_to = run(&z, &d_toff, &o_toff, Arc::new(AtomicBool::new(false))).unwrap();
    assert!(
        st_to.seek_hint_rejected,
        "shifted split bit offset must trigger hint rejection"
    );
    assert_eq!(fs::read(d_toff.join("real_huge.txt")).unwrap(), data);
    let d_toff2 = td.join("out_toff2");
    let st_to2 = run(&z, &d_toff2, &o_toff, Arc::new(AtomicBool::new(false))).unwrap();
    assert!(
        !st_to2.seek_hint_rejected && st_to2.seek_hint_chunks_verified >= 1,
        "replaced sidecar after offset tamper should verify cleanly: {st_to2:?}"
    );
    assert_eq!(fs::read(d_toff2.join("real_huge.txt")).unwrap(), data);

    // 5. Wave 0.3 (O40): Non-sidecar file is preserved byte-for-byte (never overwritten), exit 0.
    let corrupt_path = td.join("corrupt.uzpx");
    fs::write(&corrupt_path, b"NOT_A_VALID_SEEK_INDEX").unwrap();
    let o_corrupt = ExtractOptions {
        seek_index: Some(corrupt_path.clone()),
        ..base_opts.clone()
    };
    let d_corrupt = td.join("out_corrupt");
    run(&z, &d_corrupt, &o_corrupt, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(fs::read(d_corrupt.join("real_huge.txt")).unwrap(), data);
    assert_eq!(
        fs::read(&corrupt_path).unwrap(),
        b"NOT_A_VALID_SEEK_INDEX",
        "unrecognized non-sidecar file must be preserved byte-for-byte"
    );

    // 6. Bad archive CRC must STILL fail (exit 1) even when a sidecar file is passed.
    let mut bad_spec = spec;
    bad_spec.crc ^= 0xDEAD_BEEF;
    let z_bad = td.join("bad_crc.zip");
    fs::write(&z_bad, build_zip(&[bad_spec], b"")).unwrap();
    let d_bad = td.join("out_bad");
    let err = run(&z_bad, &d_bad, &base_opts, Arc::new(AtomicBool::new(false))).unwrap_err();
    assert_eq!(err.code, ExitCode::Runtime);
    assert!(!d_bad.join("real_huge.txt").exists());

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn wave03_seek_index_safety_exclusion_and_preservation() {
    let td = temp_dir("wave03_seek_safety");

    // Archive with a large Deflate entry plus a valid 16-byte empty UZPX0001 file at `cache.uzpx`
    // and `sub/cache2.uzpx` (testing O40, O46, O47, O48).
    let mut huge_data = Vec::with_capacity(8 * 1024 * 1024);
    let mut rng = 0x55AA_1234_9988_7766u64;
    for i in 0..(8 * 1024 * 1024) {
        if i % 5 == 0 {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            huge_data.push((rng >> 56) as u8);
        } else {
            huge_data.push(((i * 19 + (i >> 8)) % 241) as u8);
        }
    }
    let valid_empty_uzpx = b"UZPX0001\x00\x00\x00\x00\x00\x00\x00\x00".to_vec();
    let huge_comp = deflate_raw(&huge_data);
    let make_entry = |name: &'static [u8], method: u16, comp: Vec<u8>, raw: &[u8]| ZipEntrySpec {
        name,
        flags: 0x0800,
        method,
        crc: crc32(raw),
        comp,
        uncomp_size: raw.len() as u64,
        lfh_extra: Vec::new(),
        cd_extra: Vec::new(),
        creator_os: 3,
        ext_attrs: 0o100644 << 16,
        disk_start: 0,
        lfh_sig: 0x0403_4B50,
        cd_sig: 0x0201_4B50,
        lfh_method_override: None,
        lfh_flags_override: None,
    };
    let z = td.join("archive.zip");
    let archive_bytes = build_zip(
        &[
            make_entry(b"big.bin", 8, huge_comp, &huge_data),
            make_entry(b"cache.uzpx", 0, valid_empty_uzpx.clone(), &valid_empty_uzpx),
            make_entry(b"sub/cache2.uzpx", 0, valid_empty_uzpx.clone(), &valid_empty_uzpx),
        ],
        b"",
    );
    fs::write(&z, &archive_bytes).unwrap();

    let base_opts = ExtractOptions {
        threads: Some(4),
        max_mem: 128 * 1024 * 1024,
        whole_buffer_cap: 0,
        parallel_deflate: true,
        parallel_deflate_min_comp: 512 * 1024,
        progress: unzippy::extract::ProgressMode::Never,
        ..ExtractOptions::default()
    };

    // 1. O40: Passing the input archive itself as `--seek-index` MUST fail with ExitCode::Usage
    //    and leave the archive completely intact byte-for-byte.
    let err_self = run(
        &z,
        &td.join("out_self"),
        &ExtractOptions {
            verify_only: true,
            seek_index: Some(z.clone()),
            ..base_opts.clone()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap_err();
    assert_eq!(err_self.code, ExitCode::Usage);
    assert_eq!(fs::read(&z).unwrap(), archive_bytes);

    // 2. O47: Extracting when `--seek-index` collides with a planned output file (even containing
    //    valid `UZPX0001` bytes) MUST be refused before any write (both fresh and `-f` overwrite).
    let out_fresh = td.join("out_fresh");
    let err_fresh = run(
        &z,
        &out_fresh,
        &ExtractOptions {
            seek_index: Some(out_fresh.join("cache.uzpx")),
            ..base_opts.clone()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap_err();
    assert_eq!(err_fresh.code, ExitCode::Usage);
    assert!(!out_fresh.join("cache.uzpx").exists());

    // Subdirectory + `./..` path normalization collision check.
    let err_sub = run(
        &z,
        &out_fresh,
        &ExtractOptions {
            seek_index: Some(out_fresh.join("sub").join("..").join("sub").join("cache2.uzpx")),
            ..base_opts.clone()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap_err();
    assert_eq!(err_sub.code, ExitCode::Usage);

    // `-f` overwrite collision check: existing file MUST remain completely untouched!
    let out_ov = td.join("out_ov");
    fs::create_dir_all(&out_ov).unwrap();
    let existing_payload = b"UZPX0001\x00\x00\x00\x00\x00\x00\x00\x00";
    fs::write(out_ov.join("cache.uzpx"), existing_payload).unwrap();
    let err_ov = run(
        &z,
        &out_ov,
        &ExtractOptions {
            overwrite: true,
            seek_index: Some(out_ov.join("cache.uzpx")),
            ..base_opts.clone()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap_err();
    assert_eq!(err_ov.code, ExitCode::Usage);
    assert_eq!(fs::read(out_ov.join("cache.uzpx")).unwrap(), existing_payload);

    // O48 (Unix): symlinked output folder must not slip past destination exclusion.
    #[cfg(unix)]
    {
        let real_dir = td.join("real_out_sym");
        fs::create_dir_all(&real_dir).unwrap();
        let sym_dir = td.join("sym_out_link");
        std::os::unix::fs::symlink(&real_dir, &sym_dir).unwrap();
        let err_sym = run(
            &z,
            &sym_dir,
            &ExtractOptions {
                seek_index: Some(real_dir.join("cache.uzpx")),
                ..base_opts.clone()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap_err();
        assert_eq!(err_sym.code, ExitCode::Usage);
        assert!(!real_dir.join("cache.uzpx").exists());
    }

    // 3. Non-conflicting cases MUST still succeed:
    //    (a) `-t` with same path, (b) sidecar next to output folder, (c) unused name inside output
    //    folder, (d) path whose archive entry was filtered out.
    let sidecar_next = td.join("valid_sidecar.uzpx");
    run(
        &z,
        &td.join("unused"),
        &ExtractOptions {
            verify_only: true,
            seek_index: Some(sidecar_next.clone()),
            ..base_opts.clone()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    let orig_sidecar_bytes = fs::read(&sidecar_next).unwrap();
    assert!(orig_sidecar_bytes.starts_with(b"UZPX0001"));

    // Filtered run matching only `big.bin` -> `out_filt/cache.uzpx` is NOT a planned output -> allowed!
    let out_filt = td.join("out_filt");
    run(
        &z,
        &out_filt,
        &ExtractOptions {
            patterns: vec!["big.bin".to_owned()],
            seek_index: Some(out_filt.join("cache.uzpx")),
            ..base_opts.clone()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert!(out_filt.join("cache.uzpx").exists());
    assert_eq!(fs::read(out_filt.join("big.bin")).unwrap(), huge_data);

    // 4. O32: Repeated valid run + filtered-empty run + BudgetSkipped run all preserve sidecar byte-for-byte!
    //    (a) Repeated valid run:
    run(
        &z,
        &td.join("unused2"),
        &ExtractOptions {
            verify_only: true,
            seek_index: Some(sidecar_next.clone()),
            ..base_opts.clone()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(fs::read(&sidecar_next).unwrap(), orig_sidecar_bytes);

    //    (b) Filtered run matching no large entries:
    run(
        &z,
        &td.join("out_small_only"),
        &ExtractOptions {
            patterns: vec!["cache.uzpx".to_owned()],
            seek_index: Some(sidecar_next.clone()),
            ..base_opts.clone()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(fs::read(&sidecar_next).unwrap(), orig_sidecar_bytes);

    //    (c) BudgetSkipped (existing sidecar larger than remaining `--max-index-mem`):
    run(
        &z,
        &td.join("out_budget_skip"),
        &ExtractOptions {
            max_index_mem: 32 * 1024, // fits CD/plan, too small for valid_sidecar.uzpx
            seek_index: Some(sidecar_next.clone()),
            ..base_opts.clone()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(
        fs::read(&sidecar_next).unwrap(),
        orig_sidecar_bytes,
        "BudgetSkipped sidecar must be preserved byte-for-byte"
    );

    // 5. O40: Unrecognized files (text, empty, newer version, truncated UZPX0001) preserved byte-for-byte!
    for (fname, content) in [
        ("notes.txt", b"do not delete me".as_slice()),
        ("empty.bin", b"".as_slice()),
        ("newer.uzpx", b"UZPX0002\x00\x00\x00\x00\x00\x00\x00\x00".as_slice()),
        ("trunc.uzpx", b"UZPX0001\x01\x00".as_slice()),
    ] {
        let p = td.join(fname);
        fs::write(&p, content).unwrap();
        run(
            &z,
            &td.join(format!("out_unrec_{fname}")),
            &ExtractOptions {
                verify_only: true,
                seek_index: Some(p.clone()),
                ..base_opts.clone()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(
            fs::read(&p).unwrap(),
            content,
            "unrecognized file {fname} must be preserved byte-for-byte"
        );
    }

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn wave1a1_lazy_dos_time_skips_verify_and_no_times_while_preserving_list() {
    let td = temp_dir("wave1a1_lazy_dos_time");
    let z = td.join("dos_only.zip");
    let specs: Vec<ZipEntrySpec> = (0..64)
        .map(|i| {
            let name = Box::leak(format!("f_{i:02}.txt").into_boxed_str()).as_bytes();
            ZipEntrySpec {
                name,
                flags: 0x0800,
                method: 0,
                crc: crc32(b"abc"),
                comp: b"abc".to_vec(),
                uncomp_size: 3,
                lfh_extra: Vec::new(),
                cd_extra: Vec::new(),
                creator_os: 3,
                ext_attrs: 0o100644 << 16,
                disk_start: 0,
                lfh_sig: 0x0403_4B50,
                cd_sig: 0x0201_4B50,
                lfh_method_override: None,
                lfh_flags_override: None,
            }
        })
        .collect();
    fs::write(&z, build_zip(&specs, b"")).unwrap();

    // 1. `-t` must perform ZERO DOS-time OS conversions.
    let st_t = run(
        &z,
        &td.join("unused"),
        &ExtractOptions {
            verify_only: true,
            threads: Some(1),
            ..ExtractOptions::default()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(st_t.files, 64);
    assert_eq!(st_t.dos_time_os_calls, 0, "-t must skip all DOS-time OS calls");

    // 2. `--no-times` extract must perform ZERO DOS-time OS conversions.
    let st_nt = run(
        &z,
        &td.join("out_nt"),
        &ExtractOptions {
            restore_times: false,
            threads: Some(1),
            ..ExtractOptions::default()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(st_nt.files, 64);
    assert_eq!(
        st_nt.dos_time_os_calls, 0,
        "--no-times extract must skip all DOS-time OS calls"
    );

    // 3. `-l` MUST still resolve and display timestamps even when `restore_times: false` (`--no-times`).
    let list = unzippy::extract::list_archive(
        &z,
        &ExtractOptions {
            restore_times: false,
            ..ExtractOptions::default()
        },
    )
    .unwrap();
    assert_eq!(list.entries.len(), 64);
    assert!(
        list.entries.iter().all(|e| e.mtime.is_some()),
        "-l must preserve timestamps even under --no-times"
    );

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn wave1b_per_dir_active_cap_enforces_bound_and_completes_skewed_trees() {
    let td = temp_dir("wave1b_active_cap");
    let z = td.join("skewed.zip");

    // 1 hot root dir (240 files) + 8 side subdirs (12 files each) = 336 small files.
    let mut owned_specs: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(336);
    for i in 0..240usize {
        let name = format!("hot_{i:04}.txt").into_bytes();
        let body = format!("hot-payload-{i:04}-{}", "x".repeat(64)).into_bytes();
        owned_specs.push((name, body));
    }
    for d in 0..8usize {
        for i in 0..12usize {
            let name = format!("sub_{d:02}/f_{i:03}.txt").into_bytes();
            let body = format!("sub-{d}-file-{i}-{}", "y".repeat(48)).into_bytes();
            owned_specs.push((name, body));
        }
    }
    let specs: Vec<ZipEntrySpec> = owned_specs
        .iter()
        .map(|(name, body)| ZipEntrySpec {
            name: name.as_slice(),
            flags: 0x0800,
            method: 8,
            crc: crc32(body),
            comp: deflate_raw(body),
            uncomp_size: body.len() as u64,
            lfh_extra: Vec::new(),
            cd_extra: Vec::new(),
            creator_os: 3,
            ext_attrs: 0o100644 << 16,
            disk_start: 0,
            lfh_sig: 0x0403_4B50,
            cd_sig: 0x0201_4B50,
            lfh_method_override: None,
            lfh_flags_override: None,
        })
        .collect();
    fs::write(&z, build_zip(&specs, b"")).unwrap();

    for cap in [1usize, 2, 3, 4] {
        let out = td.join(format!("out_cap_{cap}"));
        let st = run(
            &z,
            &out,
            &ExtractOptions {
                threads: Some(8),
                sched_mode: unzippy::extract::SchedMode::PerDirActiveCap(cap),
                progress: unzippy::extract::ProgressMode::Never,
                ..ExtractOptions::default()
            },
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(st.files, owned_specs.len());
        assert!(
            st.dir_active_peak >= 1 && st.dir_active_peak <= cap,
            "cap={cap} saw dir_active_peak={}",
            st.dir_active_peak
        );
        for (name, body) in &owned_specs {
            let p = out.join(std::str::from_utf8(name).unwrap());
            assert_eq!(&fs::read(&p).unwrap(), body, "mismatch for {:?}", p);
        }
    }

    // Verify mode (`-t`) stays unrestricted regardless of `PerDirActiveCap`.
    let st_t = run(
        &z,
        &td.join("unused"),
        &ExtractOptions {
            verify_only: true,
            threads: Some(8),
            sched_mode: unzippy::extract::SchedMode::PerDirActiveCap(1),
            progress: unzippy::extract::ProgressMode::Never,
            ..ExtractOptions::default()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(st_t.files, owned_specs.len());

    let _ = fs::remove_dir_all(&td);
}

#[cfg(target_os = "linux")]
#[test]
fn wave2a_linux_otmpfile_deflate_positioned_extract_and_overwrite_rollback() {
    let td = temp_dir("wave2a_linux_pos_deflate");
    let plain_len = 66 * 1024 * 1024usize; // >= POSITIONED_MIN_BYTES (64 MiB)
    let mut plain = vec![0u8; plain_len];
    let mut rng = 0x1122_3344_5566_7788u64;
    let mut tile = vec![0u8; 4096];
    for b in &mut tile {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (rng >> 56) as u8;
    }
    for (blk, chunk) in plain.chunks_mut(tile.len()).enumerate() {
        chunk.copy_from_slice(&tile);
        for i in (0..4096).step_by(5) {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            chunk[i] = ((rng >> 56) as u8) ^ (blk as u8);
        }
    }
    let comp = deflate_raw(&plain);
    let expected_crc = crc32(&plain);
    let make_zip = |crc_val: u32, path: &std::path::Path| {
        let spec = ZipEntrySpec {
            name: b"huge_pos.bin",
            flags: 0x0800,
            method: 8,
            crc: crc_val,
            comp: comp.clone(),
            uncomp_size: plain_len as u64,
            lfh_extra: Vec::new(),
            cd_extra: Vec::new(),
            creator_os: 3,
            ext_attrs: 0o100644 << 16,
            disk_start: 0,
            lfh_sig: 0x0403_4B50,
            cd_sig: 0x0201_4B50,
            lfh_method_override: None,
            lfh_flags_override: None,
        };
        fs::write(path, build_zip(&[spec], b"")).unwrap();
    };

    let z_ok = td.join("ok.zip");
    let z_bad = td.join("bad.zip");
    make_zip(expected_crc, &z_ok);
    make_zip(expected_crc ^ 0xDEAD_BEEF, &z_bad);

    let out = td.join("out");
    let opts = ExtractOptions {
        threads: Some(6),
        max_mem: 256 * 1024 * 1024,
        positioned_deflate: unzippy::extract::PositionedDeflateMode::On,
        positioned_deflate_writers: 2,
        parallel_deflate_min_comp: 4 * 1024 * 1024,
        progress: unzippy::extract::ProgressMode::Never,
        ..ExtractOptions::default()
    };

    // 1) Fresh positioned extraction on O_TMPFILE -> exact on-disk bytes.
    let st = run(&z_ok, &out, &opts, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(st.files, 1);
    assert_eq!(st.bytes, plain_len as u64);
    let extracted = fs::read(out.join("huge_pos.bin")).unwrap();
    assert_eq!(extracted.len(), plain.len());
    assert_eq!(crc32(&extracted), expected_crc);
    assert_eq!(extracted, plain);

    // 2) `-f` overwrite with bad-CRC archive MUST fail, preserve existing target byte-for-byte,
    //    and leave zero `.unzippy.*.tmp` leftovers in `out`.
    let sentinel = b"original-valuable-payload-must-survive";
    fs::write(out.join("huge_pos.bin"), sentinel).unwrap();
    let err = run(
        &z_bad,
        &out,
        &ExtractOptions {
            overwrite: true,
            ..opts.clone()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap_err();
    assert!(err.to_string().contains("CRC-32"), "unexpected err: {err}");
    assert_eq!(fs::read(out.join("huge_pos.bin")).unwrap(), sentinel);
    let leftovers: Vec<_> = fs::read_dir(&out)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

    // 3) `-f` overwrite with valid archive succeeds atomically.
    run(
        &z_ok,
        &out,
        &ExtractOptions {
            overwrite: true,
            ..opts
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(fs::read(out.join("huge_pos.bin")).unwrap(), plain);

    let _ = fs::remove_dir_all(&td);
}

#[cfg(windows)]
#[test]
fn wave2b_windows_positioned_deflate_extract_overwrite_rollback_and_auto_fs_gate() {
    let td = temp_dir("wave2b_win_pos_deflate");
    let plain_len = 66 * 1024 * 1024usize; // >= POSITIONED_MIN_BYTES (64 MiB)
    let mut plain = vec![0u8; plain_len];
    let mut rng = 0x5566_7788_1122_3344u64;
    let mut tile = vec![0u8; 4096];
    for b in &mut tile {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (rng >> 56) as u8;
    }
    for (blk, chunk) in plain.chunks_mut(tile.len()).enumerate() {
        chunk.copy_from_slice(&tile);
        for i in (0..4096).step_by(5) {
            rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
            chunk[i] = ((rng >> 56) as u8) ^ (blk as u8);
        }
    }
    let comp = deflate_raw(&plain);
    let expected_crc = crc32(&plain);
    let make_zip = |crc_val: u32, path: &std::path::Path| {
        let spec = ZipEntrySpec {
            name: b"huge_pos_win.bin",
            flags: 0x0800,
            method: 8,
            crc: crc_val,
            comp: comp.clone(),
            uncomp_size: plain_len as u64,
            lfh_extra: Vec::new(),
            cd_extra: Vec::new(),
            creator_os: 0,
            ext_attrs: 0,
            disk_start: 0,
            lfh_sig: 0x0403_4B50,
            cd_sig: 0x0201_4B50,
            lfh_method_override: None,
            lfh_flags_override: None,
        };
        fs::write(path, build_zip(&[spec], b"")).unwrap();
    };

    let z_ok = td.join("ok.zip");
    let z_bad = td.join("bad.zip");
    make_zip(expected_crc, &z_ok);
    make_zip(expected_crc ^ 0xDEAD_BEEF, &z_bad);

    let opts = ExtractOptions {
        threads: Some(6),
        max_mem: 256 * 1024 * 1024,
        positioned_deflate: unzippy::extract::PositionedDeflateMode::On,
        positioned_deflate_writers: 2,
        parallel_deflate_min_comp: 4 * 1024 * 1024,
        progress: unzippy::extract::ProgressMode::Never,
        ..ExtractOptions::default()
    };

    // 1) Fresh positioned extraction on bad-CRC archive must leave ZERO files (`FileDispositionInfo(1)`).
    let out_bad = td.join("out_bad");
    let err = run(&z_bad, &out_bad, &opts, Arc::new(AtomicBool::new(false))).unwrap_err();
    assert!(err.to_string().contains("CRC-32"), "unexpected err: {err}");
    let entries_after_bad: Vec<_> = fs::read_dir(&out_bad)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        entries_after_bad.is_empty(),
        "failed fresh positioned extract left files behind: {entries_after_bad:?}"
    );

    // 2) Fresh positioned extraction on valid archive produces exact on-disk bytes.
    let out = td.join("out_ok");
    let st = run(&z_ok, &out, &opts, Arc::new(AtomicBool::new(false))).unwrap();
    assert_eq!(st.files, 1);
    assert_eq!(st.bytes, plain_len as u64);
    let extracted = fs::read(out.join("huge_pos_win.bin")).unwrap();
    assert_eq!(extracted.len(), plain.len());
    assert_eq!(crc32(&extracted), expected_crc);
    assert_eq!(extracted, plain);

    // 3) `-f` overwrite with bad-CRC archive preserves original target and leaves zero `.tmp` leftovers.
    let sentinel = b"windows-original-payload-must-survive";
    fs::write(out.join("huge_pos_win.bin"), sentinel).unwrap();
    let err2 = run(
        &z_bad,
        &out,
        &ExtractOptions {
            overwrite: true,
            ..opts.clone()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap_err();
    assert!(err2.to_string().contains("CRC-32"), "unexpected err: {err2}");
    assert_eq!(fs::read(out.join("huge_pos_win.bin")).unwrap(), sentinel);
    let leftovers: Vec<_> = fs::read_dir(&out)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

    // 4) `-f` overwrite with valid archive succeeds atomically.
    run(
        &z_ok,
        &out,
        &ExtractOptions {
            overwrite: true,
            ..opts.clone()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(fs::read(out.join("huge_pos_win.bin")).unwrap(), plain);

    // 5) Default `Auto` mode extracts cleanly on both NTFS and ReFS.
    let out_auto = td.join("out_auto");
    let st_auto = run(
        &z_ok,
        &out_auto,
        &ExtractOptions {
            positioned_deflate: unzippy::extract::PositionedDeflateMode::Auto,
            ..opts.clone()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(st_auto.files, 1);
    assert_eq!(fs::read(out_auto.join("huge_pos_win.bin")).unwrap(), plain);

    // 6) `-j 1` stays strictly single-threaded even if `PositionedDeflateMode::On` is requested.
    let out_j1 = td.join("out_j1");
    let st_j1 = run(
        &z_ok,
        &out_j1,
        &ExtractOptions {
            threads: Some(1),
            ..opts
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(st_j1.workers_used, 1);
    assert_eq!(fs::read(out_j1.join("huge_pos_win.bin")).unwrap(), plain);

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn wave3b_streaming_reuse_invalidates_coalesced_lfh_cache() {
    let td = temp_dir("wave3b_lfh_cache_invalidate");
    let a_plain = vec![b'A'; 128];
    let b_plain = vec![0x5Au8; 3 * 1024 * 1024]; // Highly repetitive -> < 40 KiB compressed.
    let c_plain = vec![b'C'; 128];

    // Pack all 3 entries contiguously inside one directory so a single 256 KiB
    // `prefetch_lfh_run` caches [a_before, b_stream_3m, c_after] in `ws.small_comp`.
    let make_spec = |name: &'static [u8], method: u16, comp: Vec<u8>, plain: &[u8]| ZipEntrySpec {
        name,
        flags: 0x0800,
        method,
        crc: crc32(plain),
        comp,
        uncomp_size: plain.len() as u64,
        lfh_extra: Vec::new(),
        cd_extra: Vec::new(),
        creator_os: 0,
        ext_attrs: 0,
        disk_start: 0,
        lfh_sig: 0x0403_4B50,
        cd_sig: 0x0201_4B50,
        lfh_method_override: None,
        lfh_flags_override: None,
    };

    // 1) Deflate streaming middle entry (`b_stream_3m.bin` > 2 MiB `whole_buffer_cap`).
    let b_deflate = deflate_raw(&b_plain);
    assert!(
        b_deflate.len() < 40 * 1024,
        "expected < 40 KiB compressed, got {}",
        b_deflate.len()
    );
    let z_def = td.join("deflate_run.zip");
    fs::write(
        &z_def,
        build_zip(
            &[
                make_spec(b"dir/a_before.txt", 8, deflate_raw(&a_plain), &a_plain),
                make_spec(b"dir/b_stream_3m.bin", 8, b_deflate, &b_plain),
                make_spec(b"dir/c_after.txt", 8, deflate_raw(&c_plain), &c_plain),
            ],
            b"",
        ),
    )
    .unwrap();

    // 2) Zstd streaming middle entry.
    let z_zstd = td.join("zstd_run.zip");
    fs::write(
        &z_zstd,
        build_zip(
            &[
                make_spec(b"dir/a_before.txt", 8, deflate_raw(&a_plain), &a_plain),
                make_spec(b"dir/b_stream_3m.bin", 93, zstd_raw(&b_plain), &b_plain),
                make_spec(b"dir/c_after.txt", 8, deflate_raw(&c_plain), &c_plain),
            ],
            b"",
        ),
    )
    .unwrap();

    for (label, zpath) in [("deflate", &z_def), ("zstd", &z_zstd)] {
        let base_opts = ExtractOptions {
            threads: Some(1),
            whole_buffer_cap: 2 * 1024 * 1024,
            auto_scale_whole_buffer_cap: false,
            progress: unzippy::extract::ProgressMode::Never,
            ..ExtractOptions::default()
        };

        // Extract mode.
        let out = td.join(format!("out_{label}"));
        let st = run(zpath, &out, &base_opts, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(st.whole_buffer_entries, 2, "{label} extract whole");
        assert_eq!(st.streaming_entries, 1, "{label} extract stream");
        assert_eq!(fs::read(out.join("dir/a_before.txt")).unwrap(), a_plain);
        assert_eq!(fs::read(out.join("dir/b_stream_3m.bin")).unwrap(), b_plain);
        assert_eq!(fs::read(out.join("dir/c_after.txt")).unwrap(), c_plain);

        // Verify (`-t`) mode.
        let st_t = run(
            zpath,
            &td.join("unused"),
            &ExtractOptions {
                verify_only: true,
                ..base_opts
            },
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(st_t.whole_buffer_entries, 2, "{label} -t whole");
        assert_eq!(st_t.streaming_entries, 1, "{label} -t stream");
    }

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn wave3c_global_lfh_verify_coalesces_cross_directory_interleaved_and_filtered() {
    let td = temp_dir("wave3c_global_lfh_verify");
    let mut owned: Vec<(String, Vec<u8>)> = Vec::new();
    let mut specs: Vec<ZipEntrySpec<'_>> = Vec::new();

    // 200 tiny Deflate files interleaved round-robin across 20 directories.
    for f in 0..10usize {
        for d in 0..20usize {
            let name = format!("d{d:02}/f{f}.txt");
            let body = format!("payload-{d}-{f}-{}", "xyz".repeat(8)).into_bytes();
            owned.push((name, body));
        }
    }
    let big1_body = vec![0x33u8; 5 * 1024 * 1024]; // > LARGE_ENTRY_THRESHOLD (4 MiB)
    let big2_body = vec![0x77u8; 5 * 1024 * 1024];

    for (name, body) in &owned {
        specs.push(ZipEntrySpec {
            name: name.as_bytes(),
            flags: 0x0800,
            method: 8,
            crc: crc32(body),
            comp: deflate_raw(body),
            uncomp_size: body.len() as u64,
            lfh_extra: Vec::new(),
            cd_extra: Vec::new(),
            creator_os: 0,
            ext_attrs: 0,
            disk_start: 0,
            lfh_sig: 0x0403_4B50,
            cd_sig: 0x0201_4B50,
            lfh_method_override: None,
            lfh_flags_override: None,
        });
    }
    specs.push(ZipEntrySpec {
        name: b"empty_dir/",
        flags: 0x0800,
        method: 0,
        crc: 0,
        comp: Vec::new(),
        uncomp_size: 0,
        lfh_extra: Vec::new(),
        cd_extra: Vec::new(),
        creator_os: 3,
        ext_attrs: 0o040755 << 16,
        disk_start: 0,
        lfh_sig: 0x0403_4B50,
        cd_sig: 0x0201_4B50,
        lfh_method_override: None,
        lfh_flags_override: None,
    });
    for (name, body) in [(b"big1.bin".as_slice(), &big1_body), (b"big2.bin".as_slice(), &big2_body)]
    {
        specs.push(ZipEntrySpec {
            name,
            flags: 0x0800,
            method: 8,
            crc: crc32(body),
            comp: deflate_raw(body),
            uncomp_size: body.len() as u64,
            lfh_extra: Vec::new(),
            cd_extra: Vec::new(),
            creator_os: 0,
            ext_attrs: 0,
            disk_start: 0,
            lfh_sig: 0x0403_4B50,
            cd_sig: 0x0201_4B50,
            lfh_method_override: None,
            lfh_flags_override: None,
        });
    }

    let zpath = td.join("interleaved.zip");
    fs::write(&zpath, build_zip(&specs, b"")).unwrap();

    // 1) `-j 1 -t` MUST coalesce across directories (< 30 read_calls vs > 200 without coalescing).
    let st_j1 = run(
        &zpath,
        &td.join("unused"),
        &ExtractOptions {
            verify_only: true,
            threads: Some(1),
            progress: unzippy::extract::ProgressMode::Never,
            ..ExtractOptions::default()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(st_j1.files, 202);
    assert_eq!(st_j1.dirs_validated, 1);
    assert!(
        st_j1.read_calls < 30,
        "expected cross-directory coalescing with read_calls < 30, got {}",
        st_j1.read_calls
    );

    // 2) `-j 4 -t` MUST also pass cleanly with coalesced reads.
    let st_j4 = run(
        &zpath,
        &td.join("unused"),
        &ExtractOptions {
            verify_only: true,
            threads: Some(4),
            progress: unzippy::extract::ProgressMode::Never,
            ..ExtractOptions::default()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(st_j4.files, 202);
    assert_eq!(st_j4.dirs_validated, 1);
    assert!(
        st_j4.read_calls < 30,
        "expected parallel cross-directory coalescing with read_calls < 30, got {}",
        st_j4.read_calls
    );

    // 3) Filtered `-t` (`d0*/`) verifies exact subset (dirs d00..d09 * 10 files = 100 files).
    let st_filt = run(
        &zpath,
        &td.join("unused"),
        &ExtractOptions {
            verify_only: true,
            threads: Some(4),
            patterns: vec!["d0*/".to_owned()],
            progress: unzippy::extract::ProgressMode::Never,
            ..ExtractOptions::default()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(st_filt.files, 100);
    assert_eq!(st_filt.dirs_validated, 0);

    // 4) Extract mode still extracts all 202 files identically.
    let out = td.join("out");
    let st_ext = run(
        &zpath,
        &out,
        &ExtractOptions {
            threads: Some(4),
            progress: unzippy::extract::ProgressMode::Never,
            ..ExtractOptions::default()
        },
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert_eq!(st_ext.files, 202);
    for (name, body) in &owned {
        assert_eq!(&fs::read(out.join(name)).unwrap(), body);
    }
    assert_eq!(fs::read(out.join("big1.bin")).unwrap(), big1_body);
    assert_eq!(fs::read(out.join("big2.bin")).unwrap(), big2_body);

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn smart_dest_auto_rename_and_progress_json() {
    let td = temp_dir("smart_dest_json");
    let bin = env!("CARGO_BIN_EXE_unzippy");

    // 1) Single top-level directory archive -> extracts directly to <parent>/pkg/ (no pkg/pkg/).
    let single_zip = td.join("wrapper.zip");
    fs::write(
        &single_zip,
        build_zip(
            &[
                ZipEntrySpec::deflated("pkg/hello.txt", b"hello world"),
                ZipEntrySpec::deflated("pkg/sub/data.bin", b"0123456789"),
            ],
            b"",
        ),
    )
    .unwrap();
    let parent1 = td.join("out_single");
    fs::create_dir_all(&parent1).unwrap();
    let out1 = Command::new(bin)
        .args([
            single_zip.to_str().unwrap(),
            "-d",
            parent1.to_str().unwrap(),
            "--smart-dest",
            "--progress-json",
        ])
        .output()
        .unwrap();
    assert!(out1.status.success(), "stderr: {}", String::from_utf8_lossy(&out1.stderr));
    assert_eq!(fs::read(parent1.join("pkg/hello.txt")).unwrap(), b"hello world");
    assert_eq!(fs::read(parent1.join("pkg/sub/data.bin")).unwrap(), b"0123456789");
    assert!(!parent1.join("wrapper").exists());
    let stdout1 = String::from_utf8(out1.stdout).unwrap();
    let lines1: Vec<&str> = stdout1.lines().collect();
    assert!(lines1.first().is_some_and(|l| l.contains("\"event\":\"start\"")), "stdout: {stdout1}");
    assert!(lines1.last().is_some_and(|l| l.contains("\"event\":\"done\"") && l.contains("\"files\":2")), "stdout: {stdout1}");

    // 2) Conflict without --auto-rename returns exit 1 + JSON error event.
    let conflict = Command::new(bin)
        .args([
            single_zip.to_str().unwrap(),
            "-d",
            parent1.to_str().unwrap(),
            "--smart-dest",
            "--progress-json",
        ])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(1));
    let conflict_out = String::from_utf8(conflict.stdout).unwrap();
    assert!(
        conflict_out.contains("\"event\":\"error\"") && conflict_out.contains("\"code\":1"),
        "conflict stdout: {conflict_out}"
    );

    // 3) --auto-rename extracts into wrapper (2)/pkg/hello.txt without clobbering pkg/.
    let renamed = Command::new(bin)
        .args([
            single_zip.to_str().unwrap(),
            "-d",
            parent1.to_str().unwrap(),
            "--smart-dest",
            "--auto-rename",
        ])
        .output()
        .unwrap();
    assert!(renamed.status.success(), "stderr: {}", String::from_utf8_lossy(&renamed.stderr));
    assert_eq!(
        fs::read(parent1.join("wrapper (2)/pkg/hello.txt")).unwrap(),
        b"hello world"
    );

    // 4) Multi-item root archive -> extracts into <parent>/multi/.
    let multi_zip = td.join("multi.zip");
    fs::write(
        &multi_zip,
        build_zip(
            &[
                ZipEntrySpec::deflated("a.txt", b"aaa"),
                ZipEntrySpec::deflated("b.txt", b"bbb"),
            ],
            b"",
        ),
    )
    .unwrap();
    let parent2 = td.join("out_multi");
    fs::create_dir_all(&parent2).unwrap();
    let out2 = Command::new(bin)
        .args([
            multi_zip.to_str().unwrap(),
            "-d",
            parent2.to_str().unwrap(),
            "--smart-dest",
        ])
        .output()
        .unwrap();
    assert!(out2.status.success(), "stderr: {}", String::from_utf8_lossy(&out2.stderr));
    assert_eq!(fs::read(parent2.join("multi/a.txt")).unwrap(), b"aaa");
    assert_eq!(fs::read(parent2.join("multi/b.txt")).unwrap(), b"bbb");

    // 5) -l --progress-json rejected with exit 2.
    let bad = Command::new(bin)
        .args(["-l", "--progress-json", multi_zip.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));

    // 6) Direct library ProgressState check via run_with_progress.
    let prog = unzippy::extract::ProgressState::new();
    let st = unzippy::extract::run_with_progress(
        &multi_zip,
        &parent2,
        &ExtractOptions {
            smart_dest: true,
            auto_rename: true,
            progress: unzippy::extract::ProgressMode::Never,
            ..ExtractOptions::default()
        },
        Arc::new(AtomicBool::new(false)),
        Some(Arc::clone(&prog)),
    )
    .unwrap();
    assert_eq!(st.files, 2);
    assert_eq!(st.bytes, 6);
    assert!(st.final_dest.ends_with("multi (2)"));
    assert_eq!(prog.bytes_done.load(std::sync::atomic::Ordering::Relaxed), 6);
    assert_eq!(prog.total_bytes.load(std::sync::atomic::Ordering::Relaxed), 6);
    assert_eq!(prog.files_done.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert_eq!(prog.total_files.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert_eq!(prog.phase.load(std::sync::atomic::Ordering::Relaxed), 3);

    let _ = fs::remove_dir_all(&td);
}

fn encrypt_zipcrypto(password: &[u8], check_byte: u8, payload: &[u8]) -> Vec<u8> {
    let mut keys = unzippy::crypto::ZipCryptoKeys::new(password);
    let mut out = Vec::with_capacity(12 + payload.len());
    for i in 0..11u8 {
        out.push(keys.encrypt_byte(i.wrapping_mul(17).wrapping_add(3)));
    }
    out.push(keys.encrypt_byte(check_byte));
    for &b in payload {
        out.push(keys.encrypt_byte(b));
    }
    out
}

fn build_winzip_aes_entry<'a>(
    name: &'a str,
    plain: &[u8],
    password: &[u8],
    version: u16,
    strength: u8,
    actual_method: u16,
) -> ZipEntrySpec<'a> {
    use aes::cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray};
    use hmac::{Hmac, Mac};
    use sha1::Sha1;

    let (salt, key_len): (Vec<u8>, usize) = match strength {
        1 => (vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88], 16),
        2 => (
            vec![0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80, 0x90, 0xA0, 0xB0, 0xC0],
            24,
        ),
        _ => ((1u8..=16).collect(), 32),
    };
    let raw_comp = match actual_method {
        0 => plain.to_vec(),
        8 => deflate_raw(plain),
        _ => panic!("unsupported test actual_method"),
    };
    let mut dk = vec![0u8; 2 * key_len + 2];
    pbkdf2::pbkdf2_hmac::<Sha1>(password, &salt, 1000, &mut dk);
    let enc_key = &dk[..key_len];
    let mac_key = &dk[key_len..2 * key_len];
    let pw_verify = [dk[2 * key_len], dk[2 * key_len + 1]];

    let mut ct = raw_comp;
    let mut counter = [0u8; 16];
    counter[0] = 1;
    let mut ks = [0u8; 16];
    let mut ks_pos = 16usize;
    let encrypt_block = |blk: &mut [u8; 16]| {
        let ga = GenericArray::from_mut_slice(blk);
        match key_len {
            16 => aes::Aes128::new_from_slice(enc_key).unwrap().encrypt_block(ga),
            24 => aes::Aes192::new_from_slice(enc_key).unwrap().encrypt_block(ga),
            _ => aes::Aes256::new_from_slice(enc_key).unwrap().encrypt_block(ga),
        }
    };
    for b in &mut ct {
        if ks_pos == 16 {
            ks = counter;
            encrypt_block(&mut ks);
            for c in &mut counter {
                let (next, ov) = c.overflowing_add(1);
                *c = next;
                if !ov {
                    break;
                }
            }
            ks_pos = 0;
        }
        *b ^= ks[ks_pos];
        ks_pos += 1;
    }

    let mut hmac = <Hmac<Sha1> as Mac>::new_from_slice(mac_key).unwrap();
    hmac.update(&ct);
    let mac = hmac.finalize().into_bytes();

    let mut comp = Vec::with_capacity(salt.len() + 2 + ct.len() + 10);
    comp.extend_from_slice(&salt);
    comp.extend_from_slice(&pw_verify);
    comp.extend_from_slice(&ct);
    comp.extend_from_slice(&mac[..10]);

    let mut extra = Vec::with_capacity(11);
    extra.extend_from_slice(&0x9901u16.to_le_bytes());
    extra.extend_from_slice(&7u16.to_le_bytes());
    extra.extend_from_slice(&version.to_le_bytes());
    extra.extend_from_slice(b"AE");
    extra.push(strength);
    extra.extend_from_slice(&actual_method.to_le_bytes());

    ZipEntrySpec {
        name: name.as_bytes(),
        flags: 0x0801, // UTF-8 + encrypted
        method: 99,
        crc: if version == 2 { 0 } else { crc32(plain) },
        comp,
        uncomp_size: plain.len() as u64,
        lfh_extra: extra.clone(),
        cd_extra: extra,
        creator_os: 3,
        ext_attrs: 0o100644 << 16,
        disk_start: 0,
        lfh_sig: 0x0403_4B50,
        cd_sig: 0x0201_4B50,
        lfh_method_override: None,
        lfh_flags_override: None,
    }
}

#[test]
fn extended_codecs_bzip2_lzma_deflate64_round_trip_and_tamper() {
    use std::io::Write;

    let td = temp_dir("ext_codecs");
    let bin = env!("CARGO_BIN_EXE_unzippy");
    let payload: Vec<u8> = b"unzippy extended codecs test payload 0123456789!\n"
        .iter()
        .copied()
        .cycle()
        .take(8192)
        .collect();

    // 1) BZip2 (method 12)
    let mut bz_enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
    bz_enc.write_all(&payload).unwrap();
    let bz_comp = bz_enc.finish().unwrap();
    let mut e_bz = ZipEntrySpec::stored("data.bz2.txt", &payload);
    e_bz.method = 12;
    e_bz.comp = bz_comp;

    // 2) LZMA (method 14) with 4-byte ZIP header + 5-byte props + raw LZMA stream (no EOS)
    let opts = lzma_rust2::LzmaOptions::with_preset(1);
    let props_byte = opts.get_props();
    let dict_size = opts.dict_size;
    let mut lz_raw = Vec::new();
    {
        let mut w = lzma_rust2::LzmaWriter::new_no_header(
            &mut lz_raw,
            &opts,
            false,
        )
        .unwrap();
        w.write_all(&payload).unwrap();
        w.finish().unwrap();
    }
    let mut lz_comp = Vec::with_capacity(9 + lz_raw.len());
    lz_comp.extend_from_slice(&[9, 20, 5, 0]);
    lz_comp.push(props_byte);
    lz_comp.extend_from_slice(&dict_size.to_le_bytes());
    lz_comp.extend_from_slice(&lz_raw);
    let mut e_lz = ZipEntrySpec::stored("data.lzma.txt", &payload);
    e_lz.method = 14;
    e_lz.comp = lz_comp;

    // 3) Deflate64 (method 9) — Huffman+LZ77 stream without DEFLATE symbol 285 (len 258 differs in Deflate64).
    let d64_payload: Vec<u8> = (0..1024usize)
        .map(|i| ((i.wrapping_mul(37) ^ (i >> 3)).wrapping_add(13)) as u8)
        .collect();
    let mut e_d64 = ZipEntrySpec::deflated("data.d64.txt", &d64_payload);
    e_d64.method = 9;

    let zpath = td.join("ext.zip");
    fs::write(&zpath, build_zip(&[e_bz.clone(), e_lz, e_d64], b"")).unwrap();

    // Listing shows human-readable names without decompression.
    let list_out = Command::new(bin)
        .args(["-l", zpath.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(list_out.status.success(), "{}", String::from_utf8_lossy(&list_out.stderr));
    let listing = String::from_utf8(list_out.stdout).unwrap();
    assert!(listing.contains("BZip2"), "listing: {listing}");
    assert!(listing.contains("LZMA"), "listing: {listing}");
    assert!(listing.contains("Defl64"), "listing: {listing}");

    // Verify (-t) passes.
    let test_out = Command::new(bin)
        .args(["-t", zpath.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(test_out.status.success(), "{}", String::from_utf8_lossy(&test_out.stderr));

    // Full extraction matches byte-for-byte.
    let dst = td.join("out");
    let ext_out = Command::new(bin)
        .args([zpath.to_str().unwrap(), "-d", dst.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(ext_out.status.success(), "{}", String::from_utf8_lossy(&ext_out.stderr));
    assert_eq!(fs::read(dst.join("data.bz2.txt")).unwrap(), payload, "mismatch for data.bz2.txt");
    assert_eq!(fs::read(dst.join("data.lzma.txt")).unwrap(), payload, "mismatch for data.lzma.txt");
    assert_eq!(fs::read(dst.join("data.d64.txt")).unwrap(), d64_payload, "mismatch for data.d64.txt");

    // Tampered BZip2 payload fails cleanly and leaves no partial file.
    let mut bad_bz = e_bz;
    let mid = bad_bz.comp.len() / 2;
    bad_bz.comp[mid] ^= 0xFF;
    let bad_zip = td.join("bad_bz.zip");
    fs::write(&bad_zip, build_zip(&[bad_bz], b"")).unwrap();
    let bad_dst = td.join("bad_out");
    let bad_res = Command::new(bin)
        .args([bad_zip.to_str().unwrap(), "-d", bad_dst.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!bad_res.status.success());
    assert!(!bad_dst.join("data.bz2.txt").exists());

    let _ = fs::remove_dir_all(&td);
}

#[test]
fn encrypted_zipcrypto_and_winzip_aes_round_trip_and_wrong_password() {
    let td = temp_dir("enc_zip");
    let bin = env!("CARGO_BIN_EXE_unzippy");
    let pw = b"s3cr3t-unzippy!";
    let plain_a = b"Hello ZipCrypto Stored World! ".repeat(20);
    let plain_b = b"Hello ZipCrypto Deflate World! ".repeat(80);
    let plain_c = b"Hello WinZip AES-128 AE-1 World! ".repeat(60);
    let plain_d = b"Hello WinZip AES-256 AE-2 World! ".repeat(120);

    let mut e_zc_stored = ZipEntrySpec::stored("zc_stored.txt", &plain_a);
    e_zc_stored.flags |= 1;
    e_zc_stored.comp = encrypt_zipcrypto(pw, (e_zc_stored.crc >> 24) as u8, &plain_a);

    let mut e_zc_defl = ZipEntrySpec::deflated("zc_defl.txt", &plain_b);
    let raw_defl = e_zc_defl.comp.clone();
    e_zc_defl.flags |= 1;
    e_zc_defl.comp = encrypt_zipcrypto(pw, (e_zc_defl.crc >> 24) as u8, &raw_defl);

    let e_aes128 = build_winzip_aes_entry("aes128.txt", &plain_c, pw, 1, 1, 0);
    let e_aes256 = build_winzip_aes_entry("aes256.txt", &plain_d, pw, 2, 3, 8);

    let zpath = td.join("encrypted.zip");
    fs::write(
        &zpath,
        build_zip(&[e_zc_stored, e_zc_defl, e_aes128, e_aes256.clone()], b""),
    )
    .unwrap();

    // 1) Listing works without password and marks encrypted methods with '*'.
    let list_out = Command::new(bin)
        .args(["-l", zpath.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(list_out.status.success(), "{}", String::from_utf8_lossy(&list_out.stderr));
    let listing = String::from_utf8(list_out.stdout).unwrap();
    assert!(listing.contains("Stored*"), "listing: {listing}");
    assert!(listing.contains("Defl*"), "listing: {listing}");

    // 2) Missing password fails cleanly (exit 1) with zero dirs created & single JSON error.
    let no_pw_dst = td.join("no_pw");
    let no_pw = Command::new(bin)
        .args([
            zpath.to_str().unwrap(),
            "-d",
            no_pw_dst.to_str().unwrap(),
            "--progress-json",
        ])
        .output()
        .unwrap();
    assert_eq!(no_pw.status.code(), Some(1));
    assert!(!no_pw_dst.exists());
    let no_pw_stdout = String::from_utf8(no_pw.stdout).unwrap();
    let no_pw_lines: Vec<&str> = no_pw_stdout.lines().collect();
    assert_eq!(no_pw_lines.len(), 1, "expected single JSON error line, got: {no_pw_stdout}");
    assert!(
        no_pw_lines[0].contains("\"event\":\"error\"") && no_pw_lines[0].contains("password required"),
        "stdout: {no_pw_stdout}"
    );

    // 3) Wrong password fails with "wrong password" and leaves zero files.
    let bad_pw_dst = td.join("bad_pw");
    let bad_pw = Command::new(bin)
        .args([
            zpath.to_str().unwrap(),
            "-d",
            bad_pw_dst.to_str().unwrap(),
            "-P",
            "wrong",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_pw.status.code(), Some(1));
    let bad_pw_err = String::from_utf8_lossy(&bad_pw.stderr);
    assert!(bad_pw_err.contains("wrong password"), "stderr: {bad_pw_err}");
    assert!(!bad_pw_dst.join("aes256.txt").exists());

    // 4) Correct password via -P extracts all 4 entries bit-identically.
    let dst1 = td.join("out_flag");
    let ok1 = Command::new(bin)
        .args([
            zpath.to_str().unwrap(),
            "-d",
            dst1.to_str().unwrap(),
            "-P",
            "s3cr3t-unzippy!",
        ])
        .output()
        .unwrap();
    assert!(ok1.status.success(), "stderr: {}", String::from_utf8_lossy(&ok1.stderr));
    assert_eq!(fs::read(dst1.join("zc_stored.txt")).unwrap(), plain_a);
    assert_eq!(fs::read(dst1.join("zc_defl.txt")).unwrap(), plain_b);
    assert_eq!(fs::read(dst1.join("aes128.txt")).unwrap(), plain_c);
    assert_eq!(fs::read(dst1.join("aes256.txt")).unwrap(), plain_d);

    // 5) Correct password via UNZIPPY_PASSWORD env var passes `-t`.
    let ok_env = Command::new(bin)
        .args(["-t", zpath.to_str().unwrap()])
        .env("UNZIPPY_PASSWORD", "s3cr3t-unzippy!")
        .output()
        .unwrap();
    assert!(ok_env.status.success(), "stderr: {}", String::from_utf8_lossy(&ok_env.stderr));

    // 6) Tampered AES-256 auth tag fails with MAC error and leaves zero files on disk.
    let mut tampered = e_aes256;
    let last = tampered.comp.len() - 1;
    tampered.comp[last] ^= 0x55;
    let bad_mac_zip = td.join("bad_mac.zip");
    fs::write(&bad_mac_zip, build_zip(&[tampered], b"")).unwrap();
    let bad_mac_dst = td.join("bad_mac_out");
    let bad_mac = Command::new(bin)
        .args([
            bad_mac_zip.to_str().unwrap(),
            "-d",
            bad_mac_dst.to_str().unwrap(),
            "-P",
            "s3cr3t-unzippy!",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_mac.status.code(), Some(1));
    let bad_mac_err = String::from_utf8_lossy(&bad_mac.stderr);
    assert!(
        bad_mac_err.contains("authentication tag"),
        "stderr: {bad_mac_err}"
    );
    assert!(!bad_mac_dst.join("aes256.txt").exists());

    let _ = fs::remove_dir_all(&td);
}
