#[cfg(windows)]
pub mod com;

/// Metadata for the Windows 11 top-level `IExplorerCommand` submenu entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub title: &'static str,
    pub mode: &'static str,
    pub tooltip: &'static str,
}

pub const SUBCOMMANDS: &[CommandSpec] = &[
    CommandSpec {
        title: "Extract here (smart)",
        mode: "smart",
        tooltip: "Extract directly if single folder, otherwise into <archive_name>/",
    },
    CommandSpec {
        title: "Extract to folder…",
        mode: "pick",
        tooltip: "Choose a destination folder",
    },
    CommandSpec {
        title: "Extract to <name>\\",
        mode: "folder",
        tooltip: "Extract into a subfolder named after each archive",
    },
];

/// Quote a single Windows command-line argument per `CommandLineToArgvW` rules.
pub fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| matches!(c, ' ' | '\t' | '"')) {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// Filter selected shell items to `.zip` files (case-insensitive) and preserve order.
pub fn filter_zip_paths(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .filter(|p| p.to_ascii_lowercase().ends_with(".zip"))
        .cloned()
        .collect()
}

/// Build the full `CreateProcessW` command line for `unzippy-gui.exe`.
pub fn build_gui_command_line(gui_exe: &str, mode: &str, zip_paths: &[String]) -> String {
    let mut parts = Vec::with_capacity(3 + zip_paths.len());
    parts.push(quote_win_arg(gui_exe));
    parts.push("--mode".to_owned());
    parts.push(quote_win_arg(mode));
    for p in zip_paths {
        parts.push(quote_win_arg(p));
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_windows_paths_with_spaces_and_trailing_backslashes() {
        assert_eq!(quote_win_arg("smart"), "smart");
        assert_eq!(quote_win_arg(r"C:\My Files\a.zip"), r#""C:\My Files\a.zip""#);
        assert_eq!(quote_win_arg(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quote_win_arg(r#"a"b"#), r#""a\"b""#);
    }

    #[test]
    fn filters_zip_paths_and_builds_command_line() {
        let input = vec![
            r"C:\Downloads\Archive One.ZIP".to_owned(),
            r"C:\Downloads\readme.txt".to_owned(),
            r"C:\Downloads\two.zip".to_owned(),
        ];
        let zips = filter_zip_paths(&input);
        assert_eq!(zips.len(), 2);
        let cmd = build_gui_command_line(r"C:\Apps\Unzippy\unzippy-gui.exe", "smart", &zips);
        assert_eq!(
            cmd,
            r#"C:\Apps\Unzippy\unzippy-gui.exe --mode smart "C:\Downloads\Archive One.ZIP" C:\Downloads\two.zip"#
        );
    }
}
