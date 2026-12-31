#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg_attr(not(windows), allow(dead_code))]
mod cli;
#[cfg(windows)]
mod win_reg;
#[cfg(windows)]
mod win_ui;

fn main() {
    #[cfg(not(windows))]
    {
        eprintln!("unzippy-gui is Windows-only; use Unzippy.app on macOS or unzippy CLI.");
        std::process::exit(0);
    }

    #[cfg(windows)]
    {
        let args = match cli::parse_args(std::env::args_os().skip(1)) {
            Ok(a) => a,
            Err(e) => {
                win_ui::msg_error("Unzippy", &e);
                std::process::exit(2);
            }
        };
        if args.show_help {
            win_ui::msg_info(
                "Unzippy GUI",
                "Usage: unzippy-gui.exe [--mode smart|here|folder|pick] [--overwrite] [--auto-rename] [--open-folder] <ARCHIVE>...\n\n\
                 Shell integration:\n  --install        Register HKCU Explorer context menu & Open With\n  --add-to-path    Add Unzippy folder to user PATH\n  --uninstall      Remove HKCU registration and PATH entry\n  --quiet          Suppress confirmation dialogs",
            );
            std::process::exit(0);
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("unzippy-gui.exe"));

        if args.install || args.add_to_path {
            if args.install
                && let Err(e) = win_reg::install_shell_integration(&exe)
            {
                if !args.quiet {
                    win_ui::msg_error("Unzippy", &format!("Context menu install failed:\n\n{e}"));
                }
                std::process::exit(1);
            }
            if args.add_to_path
                && let Some(dir) = exe.parent()
                && let Err(e) = win_reg::add_dir_to_user_path(dir)
            {
                if !args.quiet {
                    win_ui::msg_error("Unzippy", &format!("Failed updating user PATH:\n\n{e}"));
                }
                std::process::exit(1);
            }
            if !args.quiet {
                win_ui::msg_info("Unzippy", "Unzippy shell integration installed.");
            }
            std::process::exit(0);
        }

        if args.uninstall {
            win_reg::uninstall_shell_integration(&exe);
            if !args.quiet {
                win_ui::msg_info("Unzippy", "Unzippy shell integration removed.");
            }
            std::process::exit(0);
        }

        let code = if args.archives.is_empty() {
            win_ui::run_launcher(&exe)
        } else {
            win_ui::run_extract_queue(
                &args.archives,
                args.mode,
                args.overwrite,
                args.auto_rename,
                args.open_folder,
            )
        };
        std::process::exit(code);
    }
}
