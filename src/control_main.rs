//! `spid3r-control` — the Spid3r Control Panel desktop application.
//!
//! A separate binary (bundled beside `spid3r` across Windows NSIS/MSIX, macOS,
//! and Linux) that opens the webview control panel over the same control ops
//! the `spid3r control` CLI uses. Built only when the `gui` feature is enabled:
//! core-only builds skip it so headless `spid3r` CLI builds stay free of
//! GTK/WebKit dependencies on Linux.
//!
//! Also supports `spid3r-control --gui <args...>` so installed GUI apps such as
//! `spkm-gui.matrixc` can run through the GUI host even when `spid3r` CLI is
//! built headless (Linux tarballs).

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(first) = args.get(1).map(String::as_str) {
        match first {
            "--version" | "-V" => {
                println!("spid3r-control {}", spid3r_lang::VERSION);
                std::process::exit(0);
            }
            "--help" | "-h" => {
                println!(
                    "Spid3r Control Panel {}\n\n\
                     USAGE:\n    \
                     spid3r-control                     Open the Spid3r Control Panel GUI\n    \
                     spid3r-control --gui <args...>     Run a Spid3r GUI program or .matrixc payload\n    \
                     spid3r-control --compile <args...> Compile a Spid3r GUI source to .matrixc bytecode\n    \
                     spid3r-control --version           Print version",
                    spid3r_lang::VERSION
                );
                std::process::exit(0);
            }
            "--gui" => {
                let code = match spid3r_lang::gui::cmd_gui(&args[2..]) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("{}", e);
                        1
                    }
                };
                std::process::exit(code);
            }
            "--compile" => {
                let mut argv = vec!["spid3r".to_string(), "compile".to_string()];
                argv.extend_from_slice(&args[2..]);
                std::process::exit(spid3r_lang::cli::run(argv));
            }
            other => {
                eprintln!(
                    "error[usage]: unknown spid3r-control option '{}' (try --help)",
                    other
                );
                std::process::exit(2);
            }
        }
    }

    let code = match spid3r_lang::control::panel::run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error[control]: {}", e);
            1
        }
    };
    std::process::exit(code);
}
