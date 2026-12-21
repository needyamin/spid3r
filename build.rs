//! Build script for the Spid3r compiler.
//!
//! Two jobs:
//!
//! 1. **Windows installer** (`cargo build --release` on Windows): writes
//!    `dist/Spid3r-Setup-<version>.exe` with NSIS. See
//!    [`windows_installer`]. Set `SPID3R_NO_INSTALLER=1` to skip it.
//! 2. **LLVM linking** for the `native` (AOT backend) feature, below.
//!
//! `inkwell`/`llvm-sys` are built with `no-llvm-linking` because llvm-sys does
//! not support dynamic LLVM linking on Windows and requires `llvm-config`
//! elsewhere; instead we link the LLVM C API library ourselves:
//!
//! - Windows: `LLVM-C.lib` (import library for `LLVM-C.dll`, which the official
//!   LLVM installer ships) found via `SPID3R_LLVM_LIB_DIR`, else
//!   `LLVM_SYS_231_PREFIX`, else the default install paths.
//! - Linux/macOS: `llvm-config --libdir` + `-lLLVM-N`, else Homebrew prefixes.
//!
//! On Windows we also copy `LLVM-C.dll` next to the built binaries so
//! `cargo run` / `cargo test` work without touching PATH.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

/// WebView2 bootstrapper acquisition: opt-in, checksum-verified, fail-closed
/// (audit A-11). Kept in its own file so `tests/artifact_hardening.rs` can
/// exercise the exact logic the build runs.
#[path = "build_support/webview2.rs"]
mod webview2;

#[allow(dead_code)]
#[path = "src/stdlib/deflate.rs"]
mod deflate;

use webview2::sha256;

fn main() {
    // Files this script `#[path]`-includes are build inputs too: without these
    // directives a change to the hash implementation or the WebView2 policy
    // would not rerun the build script.
    println!("cargo:rerun-if-changed=build_support/webview2.rs");
    println!("cargo:rerun-if-changed=src/pkg/sha256.rs");
    println!("cargo:rerun-if-changed=src/stdlib/deflate.rs");
    // The host triple the toolchain was actually built for.
    //
    // `default_triple()` in `src/native/link.rs` used to be a hand-written
    // table, so on a `*-windows-gnu` or `*-linux-musl` host it reported the
    // MSVC/glibc triple and `spid3r build --target <host>` rejected the host's
    // own triple. Cargo already knows the answer; pass it through.
    println!("cargo:rerun-if-env-changed=TARGET");
    if let Ok(target) = env::var("TARGET") {
        if !target.is_empty() {
            println!("cargo:rustc-env=SPID3R_TARGET={target}");
        }
    }
    // The compiler version for `spid3r info` (runtime_info::rustc_version
    // reads RUSTC_VERSION; without this it printed "unknown").
    if let Ok(rustc) = env::var("RUSTC") {
        if let Ok(out) = Command::new(&rustc).arg("-V").output() {
            let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !v.is_empty() {
                println!("cargo:rustc-env=RUSTC_VERSION={}", v.replace('\n', " "));
            }
        }
    }
    if env::var_os("CARGO_FEATURE_NATIVE").is_some() {
        native_llvm();
    }
    embedded_stdlib();
    windows_installer();
    if env::var_os("CARGO_CFG_TARGET_OS").as_deref() == Some(std::ffi::OsStr::new("windows")) {
        windows_resources();
    }
}

/// Emit the `stdlib/*.matrix` sources as a static table.
///
/// The table is compiled into every target, not only wasm32: a browser has no
/// filesystem, a single-file app runs from a synthetic path with no `stdlib/`
/// beside it, and the installer no longer ships the sources at all. The module
/// loader consults the table only after the filesystem search fails, so a
/// project-local `stdlib/` still wins.
fn embedded_stdlib() {
    println!("cargo:rerun-if-changed=stdlib");
    let out_dir = match env::var("OUT_DIR") {
        Ok(d) => PathBuf::from(d),
        Err(_) => return,
    };
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(read) = fs::read_dir("stdlib") {
        for entry in read.flatten() {
            let path = entry.path();
            if !matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("matrix") | Some("mt")
            ) {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                entries.push((stem.to_string(), path));
            }
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut compressed = Vec::new();
    let mut index = Vec::with_capacity(entries.len());
    let mut src_hashes: std::collections::HashMap<String, [u8; 32]> =
        std::collections::HashMap::with_capacity(entries.len());
    for (name, path) in entries {
        println!("cargo:rerun-if-changed={}", path.display());
        let content = fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!("failed to read stdlib module {}: {}", path.display(), e);
        });
        src_hashes.insert(name.clone(), sha256::sha256_bytes(content.as_bytes()));
        let comp = deflate::deflate_raw(content.as_bytes());
        let start = compressed.len();
        compressed.extend_from_slice(&comp);
        let end = compressed.len();
        index.push((name, start, end));
    }
    let bin_dest = out_dir.join("embedded_stdlib.deflate");
    if fs::write(&bin_dest, &compressed).is_err() {
        println!("cargo:warning=could not write embedded_stdlib.deflate");
    }

    // Optional verified precompiled stdlib bytecode bundle (`SP3B`).
    // Only entries whose SHA-256 matches the live `stdlib/<name>.matrix` source
    // and whose bytecode format version matches `FORMAT_VERSION_CHECKSUM` (3)
    // are embedded.
    let bundle_path = PathBuf::from("stdlib/precompiled_stdlib.bin");
    println!("cargo:rerun-if-changed={}", bundle_path.display());
    let mut bc_compressed = Vec::new();
    let mut bc_index: Vec<(String, usize, usize)> = Vec::new();
    const EXPECTED_BC_FORMAT_VERSION: u32 = 3;
    if let Ok(bundle) = fs::read(&bundle_path) {
        if bundle.len() >= 12 && &bundle[0..4] == b"SP3B" {
            let fmt_ver = u32::from_le_bytes([bundle[4], bundle[5], bundle[6], bundle[7]]);
            let count = u32::from_le_bytes([bundle[8], bundle[9], bundle[10], bundle[11]]) as usize;
            if fmt_ver == EXPECTED_BC_FORMAT_VERSION {
                let mut pos = 12usize;
                let mut ok = true;
                let mut parsed: Vec<(String, [u8; 32], usize, usize)> = Vec::with_capacity(count);
                for _ in 0..count {
                    if pos + 2 > bundle.len() {
                        ok = false;
                        break;
                    }
                    let name_len = u16::from_le_bytes([bundle[pos], bundle[pos + 1]]) as usize;
                    pos += 2;
                    if pos + name_len + 32 + 4 > bundle.len() {
                        ok = false;
                        break;
                    }
                    let Ok(name) = std::str::from_utf8(&bundle[pos..pos + name_len]) else {
                        ok = false;
                        break;
                    };
                    pos += name_len;
                    let mut hash = [0u8; 32];
                    hash.copy_from_slice(&bundle[pos..pos + 32]);
                    pos += 32;
                    let payload_start = pos;
                    let pub_count = u32::from_le_bytes([
                        bundle[pos],
                        bundle[pos + 1],
                        bundle[pos + 2],
                        bundle[pos + 3],
                    ]) as usize;
                    pos += 4;
                    for _ in 0..pub_count {
                        if pos + 2 > bundle.len() {
                            ok = false;
                            break;
                        }
                        let plen = u16::from_le_bytes([bundle[pos], bundle[pos + 1]]) as usize;
                        pos += 2;
                        if pos + plen > bundle.len() {
                            ok = false;
                            break;
                        }
                        pos += plen;
                    }
                    if !ok || pos + 4 > bundle.len() {
                        ok = false;
                        break;
                    }
                    let dep_count = u32::from_le_bytes([
                        bundle[pos],
                        bundle[pos + 1],
                        bundle[pos + 2],
                        bundle[pos + 3],
                    ]) as usize;
                    pos += 4;
                    for _ in 0..dep_count {
                        if pos + 2 > bundle.len() {
                            ok = false;
                            break;
                        }
                        let dlen = u16::from_le_bytes([bundle[pos], bundle[pos + 1]]) as usize;
                        pos += 2;
                        if pos + dlen > bundle.len() {
                            ok = false;
                            break;
                        }
                        pos += dlen;
                    }
                    if !ok || pos + 4 > bundle.len() {
                        ok = false;
                        break;
                    }
                    let bc_len = u32::from_le_bytes([
                        bundle[pos],
                        bundle[pos + 1],
                        bundle[pos + 2],
                        bundle[pos + 3],
                    ]) as usize;
                    pos += 4;
                    if pos + bc_len > bundle.len() {
                        ok = false;
                        break;
                    }
                    pos += bc_len;
                    parsed.push((name.to_string(), hash, payload_start, pos));
                }
                if ok && pos == bundle.len() {
                    for (name, hash, pstart, pend) in parsed {
                        if src_hashes.get(&name) == Some(&hash) {
                            let comp = deflate::deflate_raw(&bundle[pstart..pend]);
                            let start = bc_compressed.len();
                            bc_compressed.extend_from_slice(&comp);
                            let end = bc_compressed.len();
                            bc_index.push((name, start, end));
                        }
                    }
                }
            }
        }
    }
    let bc_dest = out_dir.join("embedded_stdlib_bc.deflate");
    if fs::write(&bc_dest, &bc_compressed).is_err() {
        println!("cargo:warning=could not write embedded_stdlib_bc.deflate");
    }

    let mut src = String::from(
        "// Generated by build.rs: DEFLATE-compressed stdlib sources & verified precompiled bytecode.\n\
         pub static EMBEDDED_STDLIB_DEFLATE: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/embedded_stdlib.deflate\"));\n\
         pub static EMBEDDED_STDLIB_INDEX: &[(&str, usize, usize)] = &[\n",
    );
    for (name, start, end) in index {
        src.push_str(&format!("    ({:?}, {}, {}),\n", name, start, end));
    }
    src.push_str(
        "];\n\
         pub static EMBEDDED_STDLIB_BC_DEFLATE: &[u8] = include_bytes!(concat!(env!(\"OUT_DIR\"), \"/embedded_stdlib_bc.deflate\"));\n\
         pub static EMBEDDED_STDLIB_BC_INDEX: &[(&str, usize, usize)] = &[\n",
    );
    for (name, start, end) in bc_index {
        src.push_str(&format!("    ({:?}, {}, {}),\n", name, start, end));
    }
    src.push_str("];\n");
    let dest = out_dir.join("embedded_stdlib.rs");
    if fs::write(&dest, src).is_err() {
        println!("cargo:warning=could not write embedded_stdlib.rs");
    }
}

/// Build `Spid3r-Setup-<version>.exe` for `cargo build --release` on Windows.
///
/// A build script runs before its own crate is compiled, so the installer's
/// `spid3r.exe` comes from a nested release build into `<target>/installer`
/// (same features, guarded against recursion by `SPID3R_INSTALLER_NESTED`).
/// NSIS is taken from `packaging/nsis/nsis/nsis-3.10/` or `PATH`; without it
/// the step is skipped with a warning.
fn windows_installer() {
    println!("cargo:rerun-if-env-changed=SPID3R_NO_INSTALLER");
    println!("cargo:rerun-if-env-changed=SPID3R_PACKAGE");
    println!("cargo:rerun-if-env-changed=SPID3R_BUILD_INSTALLER");
    println!("cargo:rerun-if-env-changed=SPID3R_INSTALLER");

    let is_env_truthy = |val: &str| {
        let v = val.trim();
        v == "1"
            || v.eq_ignore_ascii_case("true")
            || v.eq_ignore_ascii_case("yes")
            || v.eq_ignore_ascii_case("on")
    };
    let is_env_falsy = |val: &str| {
        let v = val.trim();
        v == "0"
            || v.eq_ignore_ascii_case("false")
            || v.eq_ignore_ascii_case("no")
            || v.eq_ignore_ascii_case("off")
    };

    let no_installer = env::var("SPID3R_NO_INSTALLER")
        .map(|v| v.trim().is_empty() || is_env_truthy(&v))
        .unwrap_or(false);

    let explicit_disable = [
        "SPID3R_PACKAGE",
        "SPID3R_BUILD_INSTALLER",
        "SPID3R_INSTALLER",
    ]
    .iter()
    .any(|key| env::var(key).map(|v| is_env_falsy(&v)).unwrap_or(false));

    let packaging_requested = [
        "SPID3R_PACKAGE",
        "SPID3R_BUILD_INSTALLER",
        "SPID3R_INSTALLER",
    ]
    .iter()
    .any(|key| env::var(key).map(|v| is_env_truthy(&v)).unwrap_or(false));

    let is_release = env::var("PROFILE").as_deref() == Ok("release");

    if (!is_release && !packaging_requested)
        || env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || no_installer
        || explicit_disable
        || env::var_os("SPID3R_INSTALLER_NESTED").is_some()
    {
        return;
    }
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let installer_dir = root.join("dist");
    let _ = fs::create_dir_all(&installer_dir);
    let installer_name = format!("Spid3r-Setup-{version}.exe");
    let installer_path = installer_dir.join(&installer_name);
    // Only inputs the installer actually reads. Documentation, examples and
    // benchmarks used to be packaged, so they were watched here too; now that
    // the payload is the toolchain only, watching them just forced a
    // multi-minute installer rebuild on every doc edit.
    for input in [
        "src",
        "build.rs",
        "Cargo.toml",
        "Cargo.lock",
        "stdlib",
        "packaging/nsis/spid3r.nsi",
        "packaging/nsis/LICENSE.txt",
        "packaging/nsis/assets",
        "packaging/vscode/spid3r-formatter.vsix",
        "packaging/vscode/spid3r-formatter.vsix.sha256",
    ] {
        println!("cargo:rerun-if-changed={}", root.join(input).display());
    }

    let nsis_dir = root.join("packaging").join("nsis");
    let makensis = [
        Some(nsis_dir.join("nsis").join("nsis-3.10").join("makensis.exe")),
        Some(nsis_dir.join("nsis").join("makensis.exe")),
        Some(PathBuf::from(r"C:\Program Files (x86)\NSIS\makensis.exe")),
        Some(PathBuf::from(r"C:\Program Files\NSIS\makensis.exe")),
        find_on_path("makensis.exe"),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.is_file());
    let Some(makensis) = makensis else {
        println!(
            "cargo:warning=installer skipped: makensis.exe not found \
             (put NSIS 3.x in packaging/nsis/nsis/nsis-3.10/ or on PATH)"
        );
        return;
    };

    // <target>/<profile>/build/<pkg>-<hash>/out -> <target>
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap_or_default());
    let target_root = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .or_else(|| out_dir.ancestors().nth(4).map(|p| p.to_path_buf()))
        .unwrap_or_else(|| root.join("target"));
    let nested_dir = target_root.join("installer");
    let triple = env::var("TARGET").unwrap_or_default();
    let gui = env::var_os("CARGO_FEATURE_GUI").is_some();
    let native = env::var_os("CARGO_FEATURE_NATIVE").is_some();
    let tls = env::var_os("CARGO_FEATURE_TLS").is_some();
    let mut features = Vec::new();
    if gui {
        features.push("gui");
    }
    if native {
        features.push("native");
    }
    if tls {
        features.push("tls");
    }
    // `spid3r build` needs LLVM-C.dll to start, plus LLVM-C.lib and the
    // runtime staticlib to link programs; all three ship next to spid3r.exe.
    let mut native_files = Vec::new();
    if native {
        match (windows_llvm_dll(), windows_llvm_lib_dir()) {
            (Some(dll), Some(lib_dir)) => {
                native_files.push(("LLVM_DLL", dll));
                native_files.push(("LLVM_LIB", lib_dir.join("LLVM-C.lib")));
            }
            _ => {
                println!(
                    "cargo:warning=installer skipped: the native backend needs LLVM-C.dll \
                     and LLVM-C.lib (install LLVM 23.1+; see docs/BUILDING.md)"
                );
                return;
            }
        }
    }

    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut build = Command::new(cargo);
    build
        .current_dir(&root)
        .args(["build", "--release", "--bin", "spid3r"]);
    // The control panel rides along whenever the gui stack is available.
    if gui {
        build.arg("--bin").arg("spid3r-control");
    }
    build
        .args(["--lib", "--no-default-features"])
        .arg("--target")
        .arg(&triple)
        .arg("--target-dir")
        .arg(&nested_dir)
        .env("SPID3R_INSTALLER_NESTED", "1");
    if !features.is_empty() {
        build.arg("--features").arg(features.join(","));
    }
    match build.status() {
        Ok(s) if s.success() => {}
        Ok(s) => {
            println!("cargo:warning=installer skipped: nested release build failed ({s})");
            return;
        }
        Err(e) => {
            println!("cargo:warning=installer skipped: cannot run cargo: {e}");
            return;
        }
    }
    let release_dir = if nested_dir
        .join(&triple)
        .join("release")
        .join("spid3r.exe")
        .is_file()
    {
        nested_dir.join(&triple).join("release")
    } else if nested_dir.join("release").join("spid3r.exe").is_file() {
        nested_dir.join("release")
    } else if target_root
        .join(&triple)
        .join("release")
        .join("spid3r.exe")
        .is_file()
    {
        target_root.join(&triple).join("release")
    } else if target_root.join("release").join("spid3r.exe").is_file() {
        target_root.join("release")
    } else {
        nested_dir.join(&triple).join("release")
    };
    let exe = release_dir.join("spid3r.exe");
    if !exe.is_file() {
        println!(
            "cargo:warning=installer skipped: {} not found",
            exe.display()
        );
        return;
    }
    let calc_exe = release_dir.join("calculator.exe");
    if native {
        native_files.push(("RUNTIME_LIB", release_dir.join("spid3r_lang.lib")));
    }
    let webview2 = if gui {
        webview2_bootstrapper(&nsis_dir)
    } else {
        None
    };

    let mut nsis = Command::new(&makensis);
    nsis.current_dir(&nsis_dir)
        .arg("/V2")
        .arg(format!("/DAPPVERSION={version}"))
        .arg(format!("/DOUTFILE={}", installer_path.display()))
        .arg(format!("/DWITH_GUI={}", if gui { 1 } else { 0 }))
        .arg(format!("/DWITH_NATIVE={}", if native { 1 } else { 0 }))
        .arg(format!("/DSPID3R_EXE={}", exe.display()));
    if gui {
        // The control panel rides in the same nested release dir as
        // spid3r.exe; pass it only when the nested build produced it.
        let control = exe
            .parent()
            .map(|d| d.join("spid3r-control.exe"))
            .filter(|c| c.is_file());
        if let Some(control) = control {
            nsis.arg(format!("/DCONTROL_EXE={}", control.display()));
        }
    }
    if gui && calc_exe.is_file() {
        nsis.arg(format!("/DCALCULATOR_EXE={}", calc_exe.display()));
    }
    for (name, path) in &native_files {
        nsis.arg(format!("/D{name}={}", path.display()));
    }
    if let Some(setup) = &webview2 {
        nsis.arg(format!("/DWEBVIEW2_SETUP={}", setup.display()));
    }
    if let Some(vsix) = verified_formatter_vsix(&root) {
        nsis.arg(format!("/DFORMATTER_VSIX={}", vsix.display()));
    } else {
        nsis.arg("/DFORMATTER_VSIX=");
    }
    let output = nsis.arg("spid3r.nsi").output();
    match output {
        Ok(o) if o.status.success() && installer_path.is_file() => {
            // Report only when packaging was asked for explicitly. Cargo
            // replays a build script's `cargo:warning=` output from its cache,
            // so an unconditional success message reappears on every later
            // `cargo build --release` — including the 0.1s no-op ones, where it
            // reads as if the installer had just been rebuilt. A plain release
            // build still writes the file; it just does not narrate it.
            if packaging_requested {
                let bundled = if webview2.is_some() {
                    "WebView2 bootstrapper bundled"
                } else {
                    "WebView2 bootstrapper not bundled, opt-in via SPID3R_FETCH_WEBVIEW2=1"
                };
                println!(
                    "cargo:warning=installer written: {} — {bundled}",
                    installer_path.display()
                );
            }
        }
        Ok(o) if o.status.success() => {
            println!(
                "cargo:warning=installer skipped: makensis reported success but {} was not found",
                installer_path.display()
            );
        }
        Ok(o) => {
            let log = String::from_utf8_lossy(&o.stdout).to_string()
                + &String::from_utf8_lossy(&o.stderr);
            for line in log.lines().filter(|l| !l.trim().is_empty()) {
                println!("cargo:warning=makensis: {line}");
            }
            println!(
                "cargo:warning=installer skipped: makensis failed ({})",
                o.status
            );
        }
        Err(e) => println!("cargo:warning=installer skipped: cannot run makensis: {e}"),
    }
}

/// Microsoft's Evergreen WebView2 bootstrapper, bundled only when the operator
/// opts in and the download verifies (see `build_support/webview2.rs`). A plain
/// release build performs **no** network access; a partial or tampered download
/// is discarded instead of being cached as usable (audit A-11).
fn webview2_bootstrapper(nsis_dir: &std::path::Path) -> Option<PathBuf> {
    println!("cargo:rerun-if-env-changed=SPID3R_FETCH_WEBVIEW2");
    println!("cargo:rerun-if-env-changed=SPID3R_WEBVIEW2_SHA256");
    webview2::ensure(nsis_dir)
}

/// Fail-closed SHA-256 verification for the bundled offline IDE formatter VSIX.
fn verified_formatter_vsix(root: &std::path::Path) -> Option<PathBuf> {
    let dir = root.join("packaging").join("vscode");
    let vsix = dir.join("spid3r-formatter.vsix");
    let sha_file = dir.join("spid3r-formatter.vsix.sha256");
    if !vsix.is_file() {
        return None;
    }
    let Ok(raw_sha) = fs::read_to_string(&sha_file) else {
        println!(
            "cargo:warning=formatter extension rejected: missing {}",
            sha_file.display()
        );
        return None;
    };
    let expected = raw_sha.split_whitespace().next().unwrap_or("").trim();
    if expected.len() != 64 || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
        println!(
            "cargo:warning=formatter extension rejected: invalid digest in {}",
            sha_file.display()
        );
        return None;
    }
    match webview2::verify_file(&vsix, expected, 1024) {
        Ok(_) => Some(vsix),
        Err(e) => {
            println!("cargo:warning=formatter extension rejected: {e}");
            None
        }
    }
}

fn find_on_path(exe: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(exe))
        .find(|p| p.is_file())
}

fn native_llvm() {
    println!("cargo:rerun-if-env-changed=SPID3R_LLVM_LIB_DIR");
    println!("cargo:rerun-if-env-changed=LLVM_SYS_231_PREFIX");
    println!("cargo:rerun-if-env-changed=SPID3R_LLVM_BIN_DIR");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    if target_os == "windows" {
        windows_llvm();
    } else {
        unix_llvm();
    }

    // Drop LLVM-C.dll next to the produced binaries (Windows) so `cargo run`,
    // `cargo test` (whose test executables live in deps/), and the installer
    // work without LLVM's bin directory on PATH.
    if target_os == "windows" {
        if let Some(dll) = windows_llvm_dll() {
            let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap_or_default());
            // <target>/<profile>/build/<pkg>-<hash>/out -> <target>/<profile>
            if let Some(profile) = out_dir.ancestors().nth(3) {
                for dir in [profile.to_path_buf(), profile.join("deps")] {
                    let _ = fs::create_dir_all(&dir);
                    let _ = fs::copy(&dll, dir.join("LLVM-C.dll"));
                }
            }
        } else {
            println!(
                "cargo:warning=LLVM-C.dll not found; spid3r.exe will need LLVM's bin \
                 directory on PATH (or set SPID3R_LLVM_BIN_DIR). See docs/BUILDING.md."
            );
        }
    }
}

/// Directory holding `LLVM-C.lib` (Windows).
fn windows_llvm_lib_dir() -> Option<PathBuf> {
    [
        env::var_os("SPID3R_LLVM_LIB_DIR").map(PathBuf::from),
        env::var_os("LLVM_SYS_231_PREFIX").map(|p| PathBuf::from(p).join("lib")),
        // The unzipped official release archive (the documented install layout,
        // `C:\LLVM-23`), then the stock installer's path (LLVM 23.1 overwrites
        // it in place, so this stays version-correct).
        Some(PathBuf::from(r"C:\LLVM-23\lib")),
        Some(PathBuf::from(r"C:\Program Files\LLVM\lib")),
        Some(PathBuf::from(r"C:\Program Files (x86)\LLVM\lib")),
    ]
    .into_iter()
    .flatten()
    .find(|d| d.join("LLVM-C.lib").is_file())
}

/// `LLVM-C.dll` (Windows), which a native-enabled spid3r.exe loads at startup.
fn windows_llvm_dll() -> Option<PathBuf> {
    [
        env::var_os("SPID3R_LLVM_BIN_DIR").map(PathBuf::from),
        env::var_os("LLVM_SYS_231_PREFIX").map(|p| PathBuf::from(p).join("bin")),
        Some(PathBuf::from(r"C:\LLVM-23\bin")),
        Some(PathBuf::from(r"C:\Program Files\LLVM\bin")),
        Some(PathBuf::from(r"C:\Program Files (x86)\LLVM\bin")),
    ]
    .into_iter()
    .flatten()
    .map(|d| d.join("LLVM-C.dll"))
    .find(|p| p.is_file())
}

fn windows_llvm() {
    match windows_llvm_lib_dir() {
        Some(dir) => {
            let dir = dir.display().to_string();
            println!("cargo:rustc-link-search=native={dir}");
            println!("cargo:rustc-link-lib=dylib=LLVM-C");

            // Delay-load LLVM-C.dll instead of importing it at startup.
            //
            // Only `spid3r build` calls into LLVM; `spid3r gui` and `spid3r exec`
            // never do. As a load-time import the DLL had to sit beside the
            // executable or on PATH, which meant a binary extracted from an
            // embedded payload (`build --bundle-runtime`) died with
            // 0xC0000135 STATUS_DLL_NOT_FOUND on a machine without Spid3r
            // installed — the exact machine that flag exists for.
            //
            // Delay-loading moves the requirement to the first actual LLVM
            // call, so a GUI-only run needs nothing but the system DLLs.
            println!("cargo:rustc-link-arg=/DELAYLOAD:LLVM-C.dll");
            println!("cargo:rustc-link-arg=delayimp.lib");
            // When dead-stripping removes every LLVM reference (release builds,
            // and anything that never calls into the AOT backend) the linker
            // reports LNK4199 for the now-pointless delay-load hook. That is
            // the intended outcome, so keep it out of the build output.
            println!("cargo:rustc-link-arg=-ignore:4199");
        }
        None => {
            println!(
                "cargo:warning=LLVM 23 not found for the `native` backend. \
                 Install LLVM 23.1+ (https://github.com/llvm/llvm-project/releases) \
                 or set SPID3R_LLVM_LIB_DIR. See docs/BUILDING.md."
            );
        }
    }
}

fn unix_llvm() {
    // Respect explicit environment overrides first (same precedence as Windows).
    if let Some(dir) = env::var_os("SPID3R_LLVM_LIB_DIR") {
        let p = PathBuf::from(&dir);
        if p.is_dir() {
            emit_unix_llvm_link(&p.display().to_string());
            return;
        }
    }
    if let Some(prefix) = env::var_os("LLVM_SYS_231_PREFIX") {
        let p = PathBuf::from(&prefix).join("lib");
        if p.is_dir() {
            emit_unix_llvm_link(&p.display().to_string());
            return;
        }
    }
    // Prefer llvm-config when available. Probe the distro wrapper and the
    // Debian version-suffixed binary, each by its LITERAL name (parameter-list
    // invocation, no shell, no interpolated program path).
    let mut libdir: Option<String> = None;
    if let Ok(out) = Command::new("llvm-config").arg("--libdir").output() {
        if out.status.success() {
            let d = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !d.is_empty() {
                libdir = Some(d);
            }
        }
    }
    if libdir.is_none() {
        if let Ok(out) = Command::new("llvm-config-23").arg("--libdir").output() {
            if out.status.success() {
                let d = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !d.is_empty() {
                    libdir = Some(d);
                }
            }
        }
    }
    if let Some(d) = libdir {
        emit_unix_llvm_link(&d);
        return;
    }

    // Homebrew fallback.
    for base in [
        "/opt/homebrew/opt/llvm@23/lib",
        "/usr/local/opt/llvm@23/lib",
    ] {
        if PathBuf::from(base).is_dir() {
            println!("cargo:rustc-link-search=native={base}");
            println!("cargo:rustc-link-lib=dylib=LLVM");
            return;
        }
    }

    println!(
        "cargo:warning=LLVM 23 not found for the `native` backend. \
         Install llvm-23 development packages and llvm-config, or set \
         LLVM_SYS_231_PREFIX. See docs/BUILDING.md."
    );
}

/// Emit the link directive for the dylib that ACTUALLY exists in the resolved
/// libdir: Debian/Ubuntu ship the versioned `libLLVM-23.so[.1]` (rust-lld
/// hard-fails on a missing unversioned `-lLLVM`), Homebrew/macOS ship
/// `libLLVM.dylib`. Only when neither is present fall back to trying both
/// names (legacy behaviour).
fn emit_unix_llvm_link(libdir: &str) {
    println!("cargo:rustc-link-search=native={libdir}");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "linux" {
        // Search beside the binary, in ./lib (direct tarball extract), and in
        // ../lib (install.sh bin/ + lib/ layout) so release tarballs that bundle
        // libLLVM.so.23.1 (and any non-base transitive shared libs) run on clean
        // hosts with no system libllvm23. --disable-new-dtags emits DT_RPATH so
        // transitive DT_NEEDED dependencies of libLLVM also search lib/.
        println!("cargo:rustc-link-arg=-Wl,--disable-new-dtags");
        println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN:$ORIGIN/lib:$ORIGIN/../lib");
    } else if target_os == "macos" {
        // Embed both the build-time LLVM libdir (required for @rpath dylibs such
        // as conda-forge osx-64 libLLVM) and relocatable @executable_path search
        // paths for unpacked tarballs.
        println!("cargo:rustc-link-arg=-Wl,-rpath,{libdir}");
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path");
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path/lib");
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path/../lib");
    }
    let dir = PathBuf::from(libdir);
    let has_unversioned = dir.join("libLLVM.so").is_file() || dir.join("libLLVM.dylib").is_file();
    let has_versioned =
        dir.join("libLLVM-23.so").is_file() || dir.join("libLLVM-23.so.1").is_file();
    if has_unversioned {
        println!("cargo:rustc-link-lib=dylib=LLVM");
    } else if has_versioned {
        println!("cargo:rustc-link-lib=dylib=LLVM-23");
    } else {
        println!("cargo:rustc-link-lib=dylib=LLVM-23");
        println!("cargo:rustc-link-lib=dylib=LLVM");
    }
}

fn windows_resources() {
    let out_dir = match env::var("OUT_DIR") {
        Ok(d) => PathBuf::from(d),
        Err(_) => return,
    };
    let manifest_path = out_dir.join("spid3r.manifest");
    let manifest_content = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage>
    </windowsSettings>
  </application>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
      <supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}"/>
      <supportedOS Id="{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}"/>
      <supportedOS Id="{35138b9a-5d96-4fbd-8e2d-a2440225f93a}"/>
    </application>
  </compatibility>
</assembly>"#;
    let _ = fs::write(&manifest_path, manifest_content);

    let manifest_escaped = manifest_path.to_string_lossy().replace('\\', "/");
    let ico_line = {
        let ico_path = PathBuf::from("packaging/nsis/assets/spid3r.ico");
        if ico_path.is_file() {
            let abs_ico = fs::canonicalize(&ico_path).unwrap_or(ico_path);
            Some(format!(
                "1 ICON \"{}\"\n",
                abs_ico.to_string_lossy().replace('\\', "/")
            ))
        } else {
            None
        }
    };

    // Try finding rc.exe from Windows Kits or PATH
    let mut rc_exe = None;
    let base = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = fs::read_dir(&base) {
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|v| v.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .map(|s| s.starts_with("10."))
                    .unwrap_or(false)
            })
            .collect();
        versions.sort();
        if let Some(latest) = versions.last() {
            let cand = latest.join("x64").join("rc.exe");
            if cand.is_file() {
                rc_exe = Some(cand);
            }
        }
    }
    let rc_cmd = rc_exe.unwrap_or_else(|| PathBuf::from("rc.exe"));

    // `rustc-link-arg-bin` applies to exactly one bin target, so each binary
    // needs its own .res. Sharing one would hand calculator.exe version info
    // that claims OriginalFilename "spid3r.exe" — visible in the Properties
    // dialog — and, before this, left it with no icon at all because only the
    // spid3r bin was ever given the resource.
    let bins = vec![
        ("spid3r", "Spid3r Language Toolchain", "spid3r.exe"),
        ("sp", "Spid3r Language Toolchain", "sp.exe"),
        ("yamc", "Spid3r Native AOT Compiler (YamLLVM)", "yamc.exe"),
        ("yamcvm", "Spid3r Bytecode Compiler", "yamcvm.exe"),
        ("spvm", "Spid3r Virtual Machine (spvm_rt)", "spvm.exe"),
        ("spkg", "Spid3r Package Manager", "spkg.exe"),
        (
            "spid3r-control",
            "Spid3r Control Panel",
            "spid3r-control.exe",
        ),
    ];

    // Derive the version from the crate so a Cargo.toml bump cannot leave the
    // Windows Properties dialog (and the .rc resource) claiming an old version.
    // FILEVERSION/PRODUCTVERSION are numeric commas; the string values keep
    // the dotted form. A pre-release suffix (e.g. "1.1.0-beta.1") is stripped
    // for the numeric quad, which only accepts integers.
    let pkg_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let numeric_version = pkg_version
        .split(['-', '+'])
        .next()
        .unwrap_or("0.0.0")
        .to_string();
    let quad_version = {
        let mut parts: Vec<String> = numeric_version.split('.').map(String::from).collect();
        while parts.len() < 4 {
            parts.push("0".into());
        }
        parts.truncate(4);
        parts.join(",")
    };

    for (bin, description, original) in bins {
        let rc_path = out_dir.join(format!("{bin}.rc"));
        let res_path = out_dir.join(format!("{bin}.res"));

        let mut rc_content = format!("1 24 \"{}\"\n", manifest_escaped);
        if let Some(ref ico) = ico_line {
            rc_content.push_str(ico);
        }
        rc_content.push_str(&format!(
            r#"1 VERSIONINFO
FILEVERSION {quad_version}
PRODUCTVERSION {quad_version}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904b0"
        BEGIN
            VALUE "FileDescription", "{description}"
            VALUE "FileVersion", "{numeric_version}.0"
            VALUE "InternalName", "{bin}"
            VALUE "OriginalFilename", "{original}"
            VALUE "ProductName", "Spid3r"
            VALUE "ProductVersion", "{numeric_version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
        ));

        if fs::write(&rc_path, rc_content).is_err() {
            continue;
        }

        match Command::new(&rc_cmd)
            .arg("/nologo")
            .arg("/fo")
            .arg(&res_path)
            .arg(&rc_path)
            .status()
        {
            Ok(status) if status.success() && res_path.is_file() => {
                println!("cargo:rustc-link-arg-bin={}={}", bin, res_path.display());
            }
            Ok(status) => {
                println!("cargo:warning=rc.exe failed for {bin} with status {status}");
            }
            Err(e) => {
                println!("cargo:warning=failed to invoke rc.exe for {bin}: {e}");
            }
        }
    }
}
