use std::path::PathBuf;
use std::process::ExitCode as StdExitCode;
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};

use unzippy::error::{ExitCode, Result, UnzippyError};
use unzippy::extract::{
    ExtractOptions, PositionedDeflateMode, ProgressMode, SchedMode, format_list_table,
    json_escape, list_archive, run,
};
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
    list_only: bool,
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
            "unrestricted" | "open0" | "active0" => SchedMode::Unrestricted,
            s if s.starts_with("open") => {
                let n: usize = s[4..]
                    .parse()
                    .map_err(|_| UnzippyError::usage(format!("invalid UNZIPPY_SCHED='{v}'")))?;
                SchedMode::PerDirOpenLimit(n)
            }
            s if s.starts_with("active") => {
                let n: usize = s[6..]
                    .parse()
                    .map_err(|_| UnzippyError::usage(format!("invalid UNZIPPY_SCHED='{v}'")))?;
                if n == 0 {
                    SchedMode::Unrestricted
                } else {
                    SchedMode::PerDirActiveCap(n)
                }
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
        opts.auto_scale_whole_buffer_cap = false;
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
    if let Ok(v) = std::env::var("UNZIPPY_POS_DEFLATE") {
        opts.positioned_deflate = match v.to_ascii_lowercase().as_str() {
            "auto" => PositionedDeflateMode::Auto,
            "0" | "false" | "no" | "off" => PositionedDeflateMode::Off,
            "1" | "true" | "yes" | "on" => PositionedDeflateMode::On,
            _ => return Err(UnzippyError::usage(format!("invalid UNZIPPY_POS_DEFLATE='{v}'"))),
        };
    }
    if let Ok(v) = std::env::var("UNZIPPY_POS_DEFLATE_WRITERS") {
        let k: usize = v.trim().parse().map_err(|_| {
            UnzippyError::usage(format!("invalid UNZIPPY_POS_DEFLATE_WRITERS='{v}'"))
        })?;
        if k == 0 || k > 16 {
            return Err(UnzippyError::usage(format!(
                "UNZIPPY_POS_DEFLATE_WRITERS must be 1..=16, got {k}"
            )));
        }
        opts.positioned_deflate_writers = k;
    }
    let mut stats = false;
    let mut list_only = false;
    let mut positional_only = false;

    while let Some(arg) = args.next() {
        if positional_only {
            if archive.is_none() {
                archive = Some(PathBuf::from(arg));
            } else {
                opts.patterns.push(arg.to_string_lossy().into_owned());
            }
            continue;
        }
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "--" => positional_only = true,
            "-h" | "--help" => {
                println!(
                    "Usage: unzippy <ARCHIVE> [PATTERN]... [OPTIONS]\n\
                     \n\
                     Options:\n\
                     \x20 -d <DIR>              Extract into <DIR> (default: <archive_stem>/)\n\
                     \x20 -l, --list            List archive contents without extracting\n\
                     \x20 -t, --test            Verify integrity (CRC-32 + stream end) without writing\n\
                     \x20 -f, --overwrite       Overwrite existing regular files atomically\n\
                     \x20 -P, --password <PW>   Password for encrypted archives (or UNZIPPY_PASSWORD)\n\
                     \x20 -j <N>                Worker thread count (0 = auto, 1 = strictly single-threaded)\n\
                     \x20 -q, --quiet           Suppress progress output\n\
                     \x20 --progress            Force progress output even when stderr is not a TTY\n\
                     \x20 --progress-json       Emit NDJSON progress events to stdout\n\
                     \x20 --smart-dest          Extract single-top-dir archives directly, else <stem>/\n\
                     \x20 --auto-rename         Auto-number existing destination folders (<stem> (2))\n\
                     \x20 --no-times            Skip restoring file modification times\n\
                     \x20 --max-mem <SIZE>      Total worker/buffer RAM cap (e.g. 256M, 1G)\n\
                     \x20 --max-index-mem <SZ>  Central Directory + plan memory cap\n\
                     \x20 --max-depth <N>       Maximum directory nesting depth\n\
                     \x20 --max-dirs <N>        Maximum unique directories\n\
                     \x20 --max-output <SIZE>   Maximum total uncompressed output bytes\n\
                     \x20 --seek-index <PATH>   Opt-in verified DEFLATE seek-index sidecar (read/write)\n\
                     \x20 --stats               Print throughput and worker stats to stderr\n\
                     \x20 -V, --version         Print version\n\
                     \x20 -h, --help            Print this help\n\
                     \n\
                     Patterns:\n\
                     \x20 Optional glob patterns (* matches across '/', ? matches 1 char, 'dir/' matches a subtree)."
                );
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("unzippy {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "-l" | "--list" => list_only = true,
            "-d" => {
                let v = args.next().ok_or_else(|| UnzippyError::usage("-d requires a directory"))?;
                dest = Some(PathBuf::from(v));
            }
            "-f" | "--overwrite" => opts.overwrite = true,
            "-P" | "--password" => {
                let v = args
                    .next()
                    .ok_or_else(|| UnzippyError::usage("-P/--password requires a value"))?;
                opts.password = Some(v.to_string_lossy().into_owned());
            }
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
            "--progress-json" => opts.progress = ProgressMode::Json,
            "--smart-dest" => opts.smart_dest = true,
            "--auto-rename" => opts.auto_rename = true,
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
            "--seek-index" => {
                let v = args.next().ok_or_else(|| UnzippyError::usage("--seek-index requires a file path"))?;
                opts.seek_index = Some(PathBuf::from(v));
            }
            other if other.starts_with('-') && other != "-" => {
                return Err(UnzippyError::usage(format!("unknown option '{other}'")));
            }
            _ => {
                if archive.is_none() {
                    archive = Some(PathBuf::from(arg));
                } else {
                    opts.patterns.push(arg.to_string_lossy().into_owned());
                }
            }
        }
    }

    if list_only && opts.verify_only {
        return Err(UnzippyError::usage("-l/--list cannot be combined with -t/--test"));
    }
    if list_only && dest.is_some() {
        return Err(UnzippyError::usage("-l/--list cannot be combined with -d"));
    }
    if list_only && opts.seek_index.is_some() {
        return Err(UnzippyError::usage(
            "-l/--list cannot be combined with --seek-index",
        ));
    }
    if list_only && opts.progress == ProgressMode::Json {
        return Err(UnzippyError::usage(
            "-l/--list cannot be combined with --progress-json",
        ));
    }

    let archive = archive.ok_or_else(|| UnzippyError::usage("missing <ARCHIVE> argument"))?;
    if opts.password.is_none()
        && let Ok(pw) = std::env::var("UNZIPPY_PASSWORD")
        && !pw.is_empty()
    {
        opts.password = Some(pw);
    }
    Ok(Some(CliArgs {
        archive,
        dest,
        list_only,
        opts,
        stats,
    }))
}

fn main_inner(json_mode: &mut bool) -> Result<()> {
    let Some(cli) = parse_args()? else {
        return Ok(());
    };
    *json_mode = cli.opts.progress == ProgressMode::Json;
    if cli.list_only {
        let summary = list_archive(&cli.archive, &cli.opts)?;
        let mut stdout = std::io::stdout().lock();
        format_list_table(&summary, &mut stdout)
            .map_err(|e| UnzippyError::runtime(format!("failed writing listing: {e}")))?;
        return Ok(());
    }
    let dest = if cli.opts.verify_only {
        PathBuf::new()
    } else if let Some(d) = cli.dest {
        d
    } else if cli.opts.smart_dest {
        PathBuf::from(".")
    } else {
        // Owner decision #3: auto-create `<archive_stem>/` in cwd when `-d` is omitted.
        let stem = validate_default_dest_stem(&cli.archive)?;
        PathBuf::from(stem)
    };

    install_ctrl_c_handler();
    let cancel_for_run = global_cancel();

    let mut opts = cli.opts;
    let can_prompt = !*json_mode && {
        use std::io::IsTerminal;
        std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
    };
    let mut attempts = 0usize;
    let res = loop {
        match run(&cli.archive, &dest, &opts, cancel_for_run.clone()) {
            Ok(stats) => break stats,
            Err(err) => {
                let msg = err.to_string();
                let needs_pw = msg.contains("password required") || msg.contains("wrong password");
                if can_prompt && needs_pw && attempts < 3 {
                    attempts += 1;
                    let prompt = if msg.contains("wrong password") {
                        "Wrong password. Try again: "
                    } else {
                        "Password: "
                    };
                    match read_password_tty(prompt) {
                        Some(pw) if !pw.is_empty() => {
                            opts.password = Some(pw);
                            continue;
                        }
                        _ => return Err(err),
                    }
                }
                return Err(err);
            }
        }
    };
    if *json_mode {
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(
            stdout,
            "{{\"event\":\"done\",\"files\":{},\"bytes\":{},\"elapsed_ms\":{},\"dest\":\"{}\",\"reveal\":\"{}\"}}",
            res.files,
            res.bytes,
            res.elapsed.as_millis(),
            json_escape(&res.final_dest.to_string_lossy()),
            json_escape(&res.reveal_path.to_string_lossy()),
        );
        let _ = stdout.flush();
    }
    if cli.stats {
        let secs = res.elapsed.as_secs_f64();
        let mib = res.bytes as f64 / (1024.0 * 1024.0);
        let mib_s = if secs > 0.0 { mib / secs } else { 0.0 };
        eprintln!(
            "files={} dirs_checked={} bytes={} elapsed={:.4}s throughput={:.1} MiB/s workers={} whole={} stream={} pool_peak={} index_peak={} dos_time_os={} read_calls={} dir_active_peak={} hints_ok={} hint_rejected={}",
            res.files,
            res.dirs_validated,
            res.bytes,
            secs,
            mib_s,
            res.workers_used,
            res.whole_buffer_entries,
            res.streaming_entries,
            res.peak_pool_retained,
            res.peak_index_bytes,
            res.dos_time_os_calls,
            res.read_calls,
            res.dir_active_peak,
            res.seek_hint_chunks_verified,
            res.seek_hint_rejected,
        );
    }
    Ok(())
}

fn read_password_tty(prompt: &str) -> Option<String> {
    use std::io::Write;
    let mut stderr = std::io::stderr().lock();
    let _ = write!(stderr, "{prompt}");
    let _ = stderr.flush();
    drop(stderr);

    #[cfg(windows)]
    let line = {
        use windows_sys::Win32::System::Console::{
            ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
        };
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let mut orig_mode: u32 = 0;
        let restored = unsafe { GetConsoleMode(handle, &mut orig_mode) != 0 };
        if restored {
            unsafe { SetConsoleMode(handle, orig_mode & !ENABLE_ECHO_INPUT) };
        }
        let mut s = String::new();
        let ok = std::io::stdin().read_line(&mut s).is_ok();
        if restored {
            unsafe { SetConsoleMode(handle, orig_mode) };
        }
        eprintln!();
        if !ok {
            return None;
        }
        s
    };

    #[cfg(unix)]
    let line = {
        use std::os::unix::io::AsRawFd;
        let fd = std::io::stdin().as_raw_fd();
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        let restored = unsafe { libc::tcgetattr(fd, &mut orig) == 0 };
        if restored {
            let mut no_echo = orig;
            no_echo.c_lflag &= !libc::ECHO;
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &no_echo) };
        }
        let mut s = String::new();
        let ok = std::io::stdin().read_line(&mut s).is_ok();
        if restored {
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &orig) };
        }
        eprintln!();
        if !ok {
            return None;
        }
        s
    };

    let trimmed = line.trim_end_matches(&['\r', '\n'][..]).to_owned();
    Some(trimmed)
}

fn main() -> StdExitCode {
    let mut json_mode = false;
    match main_inner(&mut json_mode) {
        Ok(()) => StdExitCode::from(ExitCode::Ok as u8),
        Err(err) => {
            if json_mode {
                use std::io::Write;
                let mut stdout = std::io::stdout().lock();
                let _ = writeln!(
                    stdout,
                    "{{\"event\":\"error\",\"code\":{},\"message\":\"{}\"}}",
                    err.code as u8,
                    json_escape(&err.to_string()),
                );
                let _ = stdout.flush();
            }
            eprintln!("unzippy: {err}");
            StdExitCode::from(err.code as u8)
        }
    }
}
