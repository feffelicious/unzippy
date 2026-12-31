use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractMode {
    Smart,
    Here,
    Folder,
    Pick,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuiArgs {
    pub mode: ExtractMode,
    pub overwrite: bool,
    pub auto_rename: bool,
    pub open_folder: bool,
    pub install: bool,
    pub uninstall: bool,
    pub add_to_path: bool,
    pub quiet: bool,
    pub show_help: bool,
    pub archives: Vec<PathBuf>,
}

impl Default for GuiArgs {
    fn default() -> Self {
        Self {
            mode: ExtractMode::Smart,
            overwrite: false,
            auto_rename: false,
            open_folder: false,
            install: false,
            uninstall: false,
            add_to_path: false,
            quiet: false,
            show_help: false,
            archives: Vec::new(),
        }
    }
}

pub fn parse_args<I>(iter: I) -> Result<GuiArgs, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut out = GuiArgs::default();
    let mut args = iter.into_iter();
    let mut positional_only = false;

    while let Some(arg) = args.next() {
        if positional_only {
            out.archives.push(PathBuf::from(arg));
            continue;
        }
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "--" => positional_only = true,
            "-h" | "--help" => out.show_help = true,
            "--mode" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--mode requires smart|here|folder|pick".to_owned())?;
                out.mode = match v.to_string_lossy().to_ascii_lowercase().as_str() {
                    "smart" => ExtractMode::Smart,
                    "here" => ExtractMode::Here,
                    "folder" => ExtractMode::Folder,
                    "pick" => ExtractMode::Pick,
                    other => return Err(format!("unknown mode '{other}'")),
                };
            }
            "-f" | "--overwrite" => out.overwrite = true,
            "--auto-rename" => out.auto_rename = true,
            "--open-folder" => out.open_folder = true,
            "--install" => out.install = true,
            "--uninstall" => out.uninstall = true,
            "--add-to-path" => out.add_to_path = true,
            "-q" | "--quiet" => out.quiet = true,
            other if other.starts_with('-') && other != "-" => {
                return Err(format!("unknown option '{other}'"));
            }
            _ => out.archives.push(PathBuf::from(arg)),
        }
    }
    if out.install && out.uninstall {
        return Err("--install and --uninstall cannot be combined".to_owned());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_modes_flags_and_multiple_archives() {
        let a = parse_args(os(&[
            "--mode",
            "folder",
            "--auto-rename",
            "--open-folder",
            "one.zip",
            "two.zip",
        ]))
        .unwrap();
        assert_eq!(a.mode, ExtractMode::Folder);
        assert!(a.auto_rename);
        assert!(a.open_folder);
        assert_eq!(a.archives.len(), 2);
    }

    #[test]
    fn parses_install_and_rejects_conflict() {
        let a = parse_args(os(&["--install", "--add-to-path", "--quiet"])).unwrap();
        assert!(a.install && a.add_to_path && a.quiet);
        assert!(parse_args(os(&["--install", "--uninstall"])).is_err());
        assert!(parse_args(os(&["--mode", "bogus"])).is_err());
    }
}
