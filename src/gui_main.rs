//! `spid3r-gui` — slim, LLVM-free standalone Spid3r GUI runner binary (Phase 4, GUI-01).
//!
//! Used in two modes:
//!
//! 1. **Single-file standalone app mode (primary):** `spid3r bundle --target desktop --single-file`
//!    clones `spid3r-gui`, optionally patches its PE icon/version/manifest on Windows, and appends
//!    an encrypted/obfuscated (and optionally Ed25519-signed `MAGIC_V2`) `SPID3R-PAYLOAD` trailer
//!    containing compiled `.matrixc` bytecode, `app_meta.json`, and UI assets. At launch,
//!    `spid3r-gui` detects its own trailer and executes the embedded bytecode + `PageSource::Memory`
//!    assets **directly in-process** — zero temp-disk extraction, zero child process spawn, zero
//!    LLVM dependency.
//! 2. **Direct runner mode:** When invoked without an embedded payload, `spid3r-gui` acts as a
//!    lightweight GUI launcher (`spid3r-gui app.matrixc`, `spid3r-gui --gui <args...>`,
//!    `spid3r-gui --version`, `spid3r-gui --help`).

#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // Mode 1: Self-hosted embedded payload (single-file standalone GUI app).
    // Check our own executable for a `SPID3R-PAYLOAD` trailer (v1 or Ed25519 v2)
    // without allocating entry bodies yet (`|_| false` still validates trailer
    // bounds and Ed25519 signatures fail-closed).
    if let Ok(self_exe) = std::env::current_exe() {
        match spid3r_lang::native::payload::read_filtered(&self_exe, |_| false) {
            Ok(Some(_)) => {
                let mut gui_args = Vec::with_capacity(args.len() + 1);
                gui_args.push("--payload".to_string());
                gui_args.push(self_exe.to_string_lossy().into_owned());
                gui_args.extend_from_slice(&args[1..]);
                let code = match spid3r_lang::gui::cmd_gui(&gui_args) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("{}", e);
                        1
                    }
                };
                std::process::exit(code);
            }
            Ok(None) => {}
            Err(e) => {
                // Corrupt or untrusted Ed25519 payload trailer: fail closed with exit 4.
                eprintln!("error[payload]: {}", e);
                std::process::exit(4);
            }
        }
    }

    // Mode 2: Standalone runner invocation (no payload attached).
    let Some(first) = args.get(1).map(String::as_str) else {
        eprintln!(
            "error[usage]: spid3r-gui expects a .matrix/.matrixc program or an embedded payload (try --help)"
        );
        std::process::exit(2);
    };

    match first {
        "--version" | "-V" => {
            println!("spid3r-gui {}", spid3r_lang::VERSION);
            std::process::exit(0);
        }
        "--help" | "-h" => {
            println!(
                "Spid3r Standalone GUI Runner {}\n\n\
                 USAGE:\n    \
                 spid3r-gui <app.matrix|app.matrixc> [gui flags...]  Run a Spid3r GUI program\n    \
                 spid3r-gui --gui <args...>                          Forward arguments to `spid3r gui`\n    \
                 spid3r-gui --payload <file> [args...]               Run a packaged SPID3R-PAYLOAD app\n    \
                 spid3r-gui --version                                Print version\n\n\
                 When a SPID3R-PAYLOAD trailer is appended to this binary (via\n\
                 `spid3r bundle --target desktop --single-file`), launching it boots\n\
                 the embedded bytecode and UI assets directly in-process.",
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
        _ => {
            let code = match spid3r_lang::gui::cmd_gui(&args[1..]) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("{}", e);
                    1
                }
            };
            std::process::exit(code);
        }
    }
}
