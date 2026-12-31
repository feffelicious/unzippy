fn main() {
    #[cfg(windows)]
    compile_win32_resources();
}

#[cfg(windows)]
fn compile_win32_resources() {
    use std::path::PathBuf;
    use std::process::Command;

    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let rc_path = manifest_dir.join("../../packaging/windows/unzippy-gui.rc");
    let ico_path = manifest_dir.join("../../packaging/assets/unzippy.ico");
    let xml_path = manifest_dir.join("../../packaging/windows/unzippy-gui.manifest");
    println!("cargo:rerun-if-changed={}", rc_path.display());
    println!("cargo:rerun-if-changed={}", ico_path.display());
    println!("cargo:rerun-if-changed={}", xml_path.display());

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let res_path = out_dir.join("unzippy-gui.res");

    let rc_exe = find_rc_exe();
    let Some(rc) = rc_exe else {
        println!("cargo:warning=rc.exe not found; building unzippy-gui without embedded icon/manifest");
        return;
    };

    let status = Command::new(rc)
        .args(["/nologo", "/fo"])
        .arg(&res_path)
        .arg(&rc_path)
        .status();

    match status {
        Ok(st) if st.success() && res_path.exists() => {
            println!("cargo:rustc-link-arg-bins={}", res_path.display());
        }
        Ok(st) => {
            println!("cargo:warning=rc.exe exited with {st}; skipping embedded resources");
        }
        Err(e) => {
            println!("cargo:warning=failed running rc.exe: {e}; skipping embedded resources");
        }
    }
}

#[cfg(windows)]
fn find_rc_exe() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    use std::process::Command;

    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let pf86 = std::env::var("ProgramFiles(x86)").ok()?;
    let kits_bin = PathBuf::from(pf86).join(r"Windows Kits\10\bin");
    let mut best: Option<(String, PathBuf)> = None;
    for entry in std::fs::read_dir(kits_bin).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("10.") {
            continue;
        }
        let cand = entry.path().join("x64").join("rc.exe");
        if cand.is_file()
            && best
                .as_ref()
                .is_none_or(|(prev, _)| name.as_str() > prev.as_str())
        {
            best = Some((name, cand));
        }
    }
    best.map(|(_, p)| p)
}
