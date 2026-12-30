use std::path::PathBuf;
use std::process::ExitCode as StdExitCode;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};

use unzippy::error::{ExitCode, Result, UnzippyError};
use unzippy::extract::{ExtractOptions, ProgressMode, SchedMode, run};
use unzippy::plan::validate_default_dest_stem;

static GLOBAL_CANCEL: OnceLock<Arc<AtomicBool>> = OnceLock::new();

fn global_cancel() -> Arc<AtomicBool> {
    GLOBAL_CANCEL
        .get_or_init(|| Arc::new(AtomicBool::new(false)))
        .clone()
}

fn install_ctrl_c_handler() {
    let _ = global_cancel();
    #[cfg(windows)]
    unsafe {
        unsafe extern "system" fn handler(_ctrl_type: u32) -> i32 {
            if let Some(flag) = GLOBAL_CANCEL.get() {
                flag.store(true, Ordering::SeqCst);
            }
            1
        }
        let _ = windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(handler), 1);
    }
    #[cfg(unix)]
    unsafe {
        extern "C" fn handler(_sig: libc::c_int) {
            if let Some(flag) = GLOBAL_CANCEL.get() {
                flag.store(true, Ordering::SeqCst);
            }
        }
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        let _ = libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

struct CliArgs {
    archive: PathBuf,
    dest: Option<PathBuf>,
    opts: ExtractOptions,
    stats: bool,
}

fn parse_size(s: &str) -> Result<usize> {
    let s = s.trim();
    if s.is_empty() {
        return Err(UnzippyError::usage("empty size value"));
    }
    let (num_str, mult) = if let Some(p) = s.strip_suffix("GiB").or_else(|| s.strip_suffix("G")).or_else(|| s.strip_suffix("g")) {
        (p, 1024usize * 1024 * 1024)
    } else if let Some(p) = s.strip_suffix("MiB").or_else(|| s.strip_suffix("M")).or_else(|| s.strip_suffix("m")) {
        (p, 1024usize * 1024)
    } else if let Some(p) = s.strip_suffix("KiB").or_else(|| s.strip_suffix("K")).or_else(|| s.strip_suffix("k")) {
        (p, 1024usize)
    } else if let Some(p) = s.strip_suffix('B').or_else(|| s.strip_suffix('b')) {
        (p, 1usize)
    } else {
        (s, 1usize)
    };
    let n: usize = num_str
        .trim()
        .parse()
        .map_err(|_| UnzippyError::usage(format!("invalid size value '{s}'")))?;
    n.checked_mul(mult)
        .ok_or_else(|| UnzippyError::usage(format!("size value overflow: '{s}'")))
}

fn parse_args() -> Result<Option<CliArgs>> {
    let mut args = std::env::args_os().skip(1);
    let mut archive: Option<PathBuf> = None;
    let mut dest: Option<PathBuf> = None;
    let mut opts = ExtractOptions::default();
    if let Ok(v) = std::env::var("UNZIPPY_SCHED") {
        opts.sched_mode = match v.to_ascii_lowercase().as_str() {
            "dirbatch" => SchedMode::DirBatch,
            "unrestricted" | "open0" => SchedMode::Unrestricted,
            s if s.starts_with("open") => {
                let n: usize = s[4..]
                    .parse()
                    .map_err(|_| UnzippyError::usage(format!("invalid UNZIPPY_SCHED='{v}'")))?;
                SchedMode::PerDirOpenLimit(n)
            }
            _ => return Err(UnzippyError::usage(format!("invalid UNZIPPY_SCHED='{v}'"))),
        };
    }
    if let Ok(v) = std::env::var("UNZIPPY_OVERLAP") {
        opts.overlap_streaming = match v.to_ascii_lowercase().as_str() {
            "0" | "false" | "no" | "off" => false,
            "1" | "true" | "yes" | "on" => true,
            _ => return Err(UnzippyError::usage(format!("invalid UNZIPPY_OVERLAP='{v}'"))),
        };
    }
    if let Ok(v) = std::env::var("UNZIPPY_WHOLE_CAP") {
        opts.whole_buffer_cap = parse_size(&v)?;
    }
    if let Ok(v) = std::env::var("UNZIPPY_PAR_DEFLATE") {
        opts.parallel_deflate = match v.to_ascii_lowercase().as_str() {
            "0" | "false" | "no" | "off" => false,
            "1" | "true" | "yes" | "on" => true,
            _ => return Err(UnzippyError::usage(format!("invalid UNZIPPY_PAR_DEFLATE='{v}'"))),
        };
    }
    if let Ok(v) = std::env::var("UNZIPPY_PAR_DEFLATE_MIN") {
        opts.parallel_deflate_min_comp = parse_size(&v)? as u64;
    }
    if let Ok(v) = std::env::var("UNZIPPY_PAR_DEFLATE_MAX_RATIO") {
        let ratio = v
            .trim()
            .parse()
            .map_err(|_| UnzippyError::usage(format!("invalid UNZIPPY_PAR_DEFLATE_MAX_RATIO='{v}'")))?;
        opts.parallel_deflate_max_ratio = ratio;
        opts.parallel_deflate_verify_max_ratio = ratio;
    }
    let mut stats = false;

    while let Some(arg) = args.next() {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "-h" | "--help" => {
                println!(
                    "Usage: unzippy <ARCHIVE> [-d <DIR>] [-f] [-j <N>] [-t] [-q] [--progress] [-V] [--no-times] [--max-mem <SIZE>] [--max-index-mem <SIZE>] [--max-depth <N>] [--max-dirs <N>] [--max-output <SIZE>] [--stats]"
                );
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("unzippy {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "-d" => {
                let v = args.next().ok_or_else(|| UnzippyError::usage("-d requires a directory"))?;
                dest = Some(PathBuf::from(v));
            }
            "-f" | "--overwrite" => opts.overwrite = true,
            "-j" => {
                let v = args.next().ok_or_else(|| UnzippyError::usage("-j requires a thread count"))?;
                let n: usize = v
                    .to_string_lossy()
                    .parse()
                    .map_err(|_| UnzippyError::usage("invalid -j value"))?;
                opts.threads = Some(n);
            }
            "-t" | "--test" => opts.verify_only = true,
            "-q" | "--quiet" => opts.progress = ProgressMode::Never,
            "--progress" => opts.progress = ProgressMode::Always,
            "--no-times" => opts.restore_times = false,
            "--stats" => stats = true,
            "--max-mem" => {
                let v = args.next().ok_or_else(|| UnzippyError::usage("--max-mem requires a size"))?;
                opts.max_mem = parse_size(&v.to_string_lossy())?;
            }
            "--max-index-mem" => {
                let v = args.next().ok_or_else(|| UnzippyError::usage("--max-index-mem requires a size"))?;
                opts.max_index_mem = parse_size(&v.to_string_lossy())?;
            }
            "--max-depth" => {
                let v = args.next().ok_or_else(|| UnzippyError::usage("--max-depth requires a number"))?;
                opts.max_depth = v
                    .to_string_lossy()
                    .parse()
                    .map_err(|_| UnzippyError::usage("invalid --max-depth value"))?;
            }
            "--max-dirs" => {
                let v = args.next().ok_or_else(|| UnzippyError::usage("--max-dirs requires a number"))?;
                opts.max_dirs = v
                    .to_string_lossy()
                    .parse()
                    .map_err(|_| UnzippyError::usage("invalid --max-dirs value"))?;
            }
            "--max-output" => {
                let v = args.next().ok_or_else(|| UnzippyError::usage("--max-output requires a size"))?;
                opts.max_output = Some(parse_size(&v.to_string_lossy())? as u64);
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(UnzippyError::usage(format!("unknown option '{other}'")));
            }
            _ => {
                if archive.is_some() {
                    return Err(UnzippyError::usage("only one archive argument is allowed"));
                }
                archive = Some(PathBuf::from(arg));
            }
        }
    }

    let archive = archive.ok_or_else(|| UnzippyError::usage("missing <ARCHIVE> argument"))?;
    Ok(Some(CliArgs {
        archive,
        dest,
        opts,
        stats,
    }))
}

fn main_inner() -> Result<()> {
    let Some(cli) = parse_args()? else {
        return Ok(());
    };
    let dest = if cli.opts.verify_only {
        PathBuf::new()
    } else if let Some(d) = cli.dest {
        d
    } else {
        // Owner decision #3: auto-create `<archive_stem>/` in cwd when `-d` is omitted.
        let stem = validate_default_dest_stem(&cli.archive)?;
        PathBuf::from(stem)
    };

    install_ctrl_c_handler();
    let cancel_for_run = global_cancel();

    let res = run(&cli.archive, &dest, &cli.opts, cancel_for_run)?;
    if cli.stats {
        let secs = res.elapsed.as_secs_f64();
        let mib = res.bytes as f64 / (1024.0 * 1024.0);
        let mib_s = if secs > 0.0 { mib / secs } else { 0.0 };
        eprintln!(
            "files={} dirs_checked={} bytes={} elapsed={:.4}s throughput={:.1} MiB/s workers={} whole={} stream={} pool_peak={}",
            res.files,
            res.dirs_validated,
            res.bytes,
            secs,
            mib_s,
            res.workers_used,
            res.whole_buffer_entries,
            res.streaming_entries,
            res.peak_pool_retained
        );
    }
    Ok(())
}

fn main() -> StdExitCode {
    match main_inner() {
        Ok(()) => StdExitCode::from(ExitCode::Ok as u8),
        Err(err) => {
            eprintln!("unzippy: {err}");
            StdExitCode::from(err.code as u8)
        }
    }
}
