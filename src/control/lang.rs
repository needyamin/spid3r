//! Language-toolchain control ops: the panel's (and `spid3r control --op`'s)
//! way to drive the `spid3r` compiler/VM itself — run, check, compile, build,
//! test, fmt, and project/package management — plus a small source editor.
//!
//! Every toolchain action runs the real `spid3r` binary as a child process
//! (never in-process), so the panel gets exactly the CLI's behaviour, exit
//! codes and sandbox flags, and a crashing program cannot take the panel down.
//! The subcommand is checked against a closed allow-list and arguments are
//! passed as an argv vector, never through a shell.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::ops::{field, jstr};

/// One-shot toolchain commands the panel may run through `lang_exec`. This is
/// the FULL CLI surface minus documented exclusions:
///
///   - `repl`, `debug`, `gui`  → interactive; run through `op_lang_terminal`
///     (own console / window) instead of the captured-output exec path.
///   - `lsp`                   → a long-running stdio server; it would occupy
///     the exec path until the wall-clock timeout with nothing to show.
///
/// `control` and `config` are not here because the panel drives their exact
/// operations directly through `ops::dispatch` (status / safety_overview /
/// config_* / logs_tail) — the same ops the `spid3r control` CLI uses, so
/// both surfaces stay provably identical. `tests/control_tests.rs` enforces
/// this whitelist against `spid3r --help` so a new CLI command cannot ship
/// without a panel decision.
const ALLOWED: &[&str] = &[
    "run",
    "check",
    "compile",
    "build",
    "test",
    "fmt",
    "doc",
    "disasm",
    "exec",
    "modules",
    "init",
    "install",
    "pack",
    "unpack",
    "dist",
    "bench",
    "info",
    "neofetch",
    "version",
    "magic",
    "bundle",
    // Package / registry one-shots and module tooling (parity with the CLI).
    "add",
    "audit",
    "cache",
    "freeze",
    "list",
    "outdated",
    "publish",
    "remove",
    "search",
    "show",
    "tool",
    "verify",
    "verify-runtime",
    "tree",
    "help",
    // Stage-0 oracle dumps (SH-5): deterministic captured-output one-shots,
    // same shape as `disasm`.
    "tokens",
    "parse",
];

/// Commands that run interactively in their own console / window instead of
/// the captured-output exec path.
const TERMINAL: &[&str] = &["repl", "debug", "gui"];

/// Commands deliberately NOT panel-runnable, with the reason surfaced in the
/// parity test: `control` and `config` are driven through their structured
/// `ops::dispatch` operations (never by re-execing the CLI), and `lsp` is a
/// long-running stdio server that would occupy the exec path until the
/// wall-clock timeout.
const NON_RUNNABLE: &[&str] = &["control", "config", "lsp"];

/// Single authority for "can the panel run this command with captured
/// output?" — used by `op_lang_exec`, reported by `op_lang_info` and enforced
/// against `spid3r --help` by `tests/control_tests.rs`.
pub fn lang_exec_allowed(cmd: &str) -> bool {
    ALLOWED.contains(&cmd)
}

/// Single authority for "does this command open in its own terminal /
/// window?" — used by `op_lang_terminal`.
pub fn lang_terminal_allowed(cmd: &str) -> bool {
    TERMINAL.contains(&cmd)
}

/// Single authority for the documented non-runnable set.
pub fn lang_non_runnable(cmd: &str) -> bool {
    NON_RUNNABLE.contains(&cmd)
}

/// Output cap per stream, so a chatty program cannot balloon the IPC reply.
const MAX_OUTPUT: usize = 256 * 1024;
/// Wall-clock limit for one toolchain action.
const TIMEOUT: Duration = Duration::from_secs(120);
/// Editable source types (the editor is for project files, not arbitrary I/O).
const EDITABLE_EXT: &[&str] = &["matrix", "mt", "toml", "html", "md", "txt", "json"];

/// Locate the `spid3r` toolchain binary. Inside `spid3r-control` the current
/// exe is the PANEL, so spawning it would open another panel — look for the
/// sibling `spid3r` first and fall back to PATH.
pub fn toolchain_exe() -> PathBuf {
    let name = if cfg!(windows) {
        "spid3r.exe"
    } else {
        "spid3r"
    };
    if let Ok(me) = std::env::current_exe() {
        let stem = me
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if stem == "spid3r" || stem == "sp" {
            return me;
        }
        if let Some(dir) = me.parent() {
            let sib = dir.join(name);
            if sib.is_file() {
                return sib;
            }
            let alt = dir.join(if cfg!(windows) { "sp.exe" } else { "sp" });
            if alt.is_file() {
                return alt;
            }
        }
    }
    PathBuf::from(name)
}

/// Split an argument string on whitespace, honouring `"double quotes"`.
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    let mut has = false;
    for c in s.chars() {
        match c {
            '"' => {
                in_q = !in_q;
                has = true;
            }
            c if c.is_whitespace() && !in_q => {
                if has {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has {
        out.push(cur);
    }
    out
}

fn drain<R: std::io::Read + Send + 'static>(mut r: R) -> std::thread::JoinHandle<Vec<u8>> {
    crate::value::mark_multithreaded();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match r.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    // Keep draining past the cap so the child never blocks
                    // on a full pipe; just stop storing.
                    if buf.len() < MAX_OUTPUT {
                        let take = n.min(MAX_OUTPUT - buf.len());
                        buf.extend_from_slice(&chunk[..take]);
                    }
                }
            }
        }
        buf
    })
}

fn valid_dir(cwd: &str) -> Result<Option<PathBuf>, String> {
    if cwd.trim().is_empty() {
        return Ok(None);
    }
    let p = PathBuf::from(cwd.trim());
    if p.is_dir() {
        Ok(Some(p))
    } else {
        Err(format!("working directory '{}' does not exist", cwd))
    }
}

/// `lang_exec` — params: `cmd` (allow-listed subcommand), `file` (optional,
/// first positional), `args` (extra flags/args, whitespace-split), `cwd`.
pub fn op_lang_exec(params: &str) -> Result<String, String> {
    let cmd = field(params, "cmd").unwrap_or_default();
    if !lang_exec_allowed(&cmd) {
        return Err(format!(
            "'{}' is not a panel-runnable command (allowed: {})",
            cmd,
            ALLOWED.join(", ")
        ));
    }
    let file = field(params, "file").unwrap_or_default();
    let extra = field(params, "args").unwrap_or_default();
    let cwd = valid_dir(&field(params, "cwd").unwrap_or_default())?;

    let mut argv: Vec<String> = vec![cmd.clone()];
    // Flags first, then the file: `run --sandbox app.matrix`. Trailing args
    // after `--` (including a leading `-- foo`) go after the file so `run` and
    // `exec` forward them to the program rather than treating `--` as a flag.
    let tokens = split_args(&extra);
    let (flags, tail) = match tokens.iter().position(|t| t == "--") {
        Some(idx) => (&tokens[..idx], &tokens[idx + 1..]),
        None => (&tokens[..], &tokens[0..0]),
    };
    argv.extend(flags.iter().cloned());
    if !file.trim().is_empty() {
        argv.push(file.trim().to_string());
    }
    if !tail.is_empty() {
        argv.push("--".to_string());
        argv.extend(tail.iter().cloned());
    }

    let exe = toolchain_exe();
    let mut c = std::process::Command::new(&exe);
    c.args(&argv)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(d) = &cwd {
        c.current_dir(d);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let started = Instant::now();
    let mut child = c
        .spawn()
        .map_err(|e| format!("cannot start {}: {}", exe.display(), e))?;
    let out_h = child.stdout.take().map(drain);
    let err_h = child.stderr.take().map(drain);

    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if started.elapsed() > TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(format!("wait failed: {}", e)),
        }
    };
    let stdout = out_h
        .map(|h| h.join().unwrap_or_default())
        .unwrap_or_default();
    let stderr = err_h
        .map(|h| h.join().unwrap_or_default())
        .unwrap_or_default();
    let code = match status {
        Some(s) => s
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".into()),
        None => "timeout".into(),
    };
    let ms = started.elapsed().as_millis();
    let _ = timed_out;
    Ok(format!(
        "{{\"code\":{},\"command\":{},\"stdout\":{},\"stderr\":{},\"ms\":\"{}\"}}",
        jstr(&code),
        jstr(&format!("spid3r {}", argv.join(" "))),
        jstr(&String::from_utf8_lossy(&stdout)),
        jstr(&String::from_utf8_lossy(&stderr)),
        ms
    ))
}

/// Locate a sibling binary beside the running executable or `toolchain_exe()`.
fn find_sibling_file(names: &[&str]) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(me) = std::env::current_exe() {
        if let Some(d) = me.parent() {
            dirs.push(d.to_path_buf());
        }
    }
    let tc = toolchain_exe();
    if let Some(d) = tc.parent() {
        if !d.as_os_str().is_empty() && !dirs.iter().any(|x| x == d) {
            dirs.push(d.to_path_buf());
        }
    }
    for dir in &dirs {
        for name in names {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Locate an executable by searching `PATH` (without executing it).
fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for name in names {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Locate the installed `spkm` CLI binary (sibling to the toolchain first, then PATH).
pub fn find_spkm_cli() -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["spkm.exe", "spkm"]
    } else {
        &["spkm"]
    };
    find_sibling_file(names).or_else(|| find_on_path(names))
}

/// Locate the installed `spid3r-self` compiler binary (sibling first, then PATH).
pub fn find_selfhost_cli() -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["spid3r-self.exe", "spid3r-self"]
    } else {
        &["spid3r-self"]
    };
    find_sibling_file(names).or_else(|| find_on_path(names))
}

/// Locate the installed `spkm-gui` launcher binary (sibling first, then PATH).
pub fn find_spkm_gui_binary() -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) {
        &["spkm-gui.exe", "spkm-gui"]
    } else {
        &["spkm-gui"]
    };
    find_sibling_file(names).or_else(|| find_on_path(names))
}

/// Locate `spkm-gui.matrixc` (or dev-tree `spkm/src/gui.mt`) for launching via
/// `spid3r-control --gui` or `spid3r gui`.
pub fn find_spkm_gui_target() -> Option<PathBuf> {
    if let Some(p) = find_sibling_file(&[
        "spkm-gui.matrixc",
        "share/spid3r/spkm-gui.matrixc",
        "../share/spid3r/spkm-gui.matrixc",
    ]) {
        return Some(p);
    }
    if let Ok(cwd) = std::env::current_dir() {
        for rel in ["spkm/src/gui.mt", "src/gui.mt"] {
            let cand = cwd.join(rel);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn find_spkm_gui_html() -> Option<PathBuf> {
    if let Some(p) = find_sibling_file(&[
        "spkm-gui.html",
        "share/spid3r/spkm-gui.html",
        "../share/spid3r/spkm-gui.html",
    ]) {
        return Some(p);
    }
    if let Ok(cwd) = std::env::current_dir() {
        let cand = cwd.join("spkm/index.html");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

pub(crate) fn find_control_exe() -> Option<PathBuf> {
    if let Ok(me) = std::env::current_exe() {
        let stem = me
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if stem == "spid3r-control" {
            return Some(me);
        }
    }
    let names: &[&str] = if cfg!(windows) {
        &["spid3r-control.exe", "spid3r-control"]
    } else {
        &["spid3r-control"]
    };
    find_sibling_file(names).or_else(|| find_on_path(names))
}

/// True when the Spid3r Package Manager GUI can be launched from this installation.
pub fn spkm_gui_available() -> bool {
    find_spkm_gui_binary().is_some() || find_spkm_gui_target().is_some()
}

/// Build a `PATH` string with the Spid3r bin directory and `state/bin` prepended
/// so launched shells and GUI tools can find `spid3r`, `spkm`, `spkg`, and
/// installed tools even when the user opted out of global PATH changes.
pub(crate) fn prepend_spid3r_path(existing: Option<std::ffi::OsString>) -> std::ffi::OsString {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let tc = toolchain_exe();
    if let Some(d) = tc.parent() {
        if !d.as_os_str().is_empty() && d.is_dir() {
            dirs.push(d.to_path_buf());
        }
    }
    if let Ok(me) = std::env::current_exe() {
        if let Some(d) = me.parent() {
            if !dirs.iter().any(|x| x == d) && d.is_dir() {
                dirs.push(d.to_path_buf());
            }
        }
    }
    let tool_bin = crate::config::state_dir().join("bin");
    if !dirs.iter().any(|x| x == &tool_bin) {
        dirs.push(tool_bin);
    }
    if let Some(cur) = existing {
        for p in std::env::split_paths(&cur) {
            if !p.as_os_str().is_empty() && !dirs.iter().any(|x| x == &p) {
                dirs.push(p);
            }
        }
    }
    std::env::join_paths(dirs).unwrap_or_default()
}

#[cfg_attr(target_os = "windows", allow(dead_code))]
pub(crate) fn shell_quote_posix(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

#[cfg(target_os = "macos")]
fn applescript_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Spawn a POSIX terminal running `shell_script` in `cwd` (macOS & Linux/Unix).
#[cfg(not(target_os = "windows"))]
fn spawn_unix_terminal(
    shell_script: &str,
    cwd: Option<&Path>,
    path_env: &std::ffi::OsStr,
) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    {
        let mut full = String::new();
        if let Some(d) = cwd {
            full.push_str("cd ");
            full.push_str(&shell_quote_posix(&d.display().to_string()));
            full.push_str(" && ");
        }
        full.push_str("export PATH=");
        full.push_str(&shell_quote_posix(&path_env.to_string_lossy()));
        full.push_str(" && ");
        full.push_str(shell_script);
        let script = format!(
            "tell application \"Terminal\"\nactivate\ndo script \"{}\"\nend tell",
            applescript_escape(&full)
        );
        std::process::Command::new("osascript")
            .args(["-e", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot launch macOS Terminal: {}", e))?;
        Ok("Terminal.app".to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let candidates: &[(&str, &[&str])] = &[
            ("x-terminal-emulator", &["-e", "sh", "-c"]),
            ("gnome-terminal", &["--", "sh", "-c"]),
            ("konsole", &["-e", "sh", "-c"]),
            ("xfce4-terminal", &["-e", "sh", "-c"]),
            ("mate-terminal", &["-e", "sh", "-c"]),
            ("lxterminal", &["-e", "sh", "-c"]),
            ("kitty", &["sh", "-c"]),
            ("alacritty", &["-e", "sh", "-c"]),
            ("wezterm", &["start", "--", "sh", "-c"]),
            ("xterm", &["-e", "sh", "-c"]),
        ];
        for (term, prefix) in candidates {
            if find_on_path(&[term]).is_none() {
                continue;
            }
            let mut c = std::process::Command::new(term);
            c.args(*prefix)
                .arg(shell_script)
                .env("PATH", path_env)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            if let Some(d) = cwd {
                c.current_dir(d);
            }
            if c.spawn().is_ok() {
                return Ok((*term).to_string());
            }
        }
        Err("no terminal emulator found (tried x-terminal-emulator, gnome-terminal, konsole, xfce4-terminal, kitty, alacritty, xterm)".into())
    }
}

/// `launch_package_manager` — launch the Spid3r Package Manager GUI (`spkm-gui`)
/// detached from the Control Panel, optionally anchored to a project `cwd`.
pub fn op_launch_package_manager(params: &str) -> Result<String, String> {
    let cwd = valid_dir(&field(params, "cwd").unwrap_or_default())?;
    let path_env = prepend_spid3r_path(std::env::var_os("PATH"));

    // 1. Prefer installed spkm-gui binary beside the toolchain / on PATH.
    if let Some(gui_bin) = find_spkm_gui_binary() {
        let mut c = std::process::Command::new(&gui_bin);
        c.env("PATH", &path_env)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Some(d) = &cwd {
            c.current_dir(d);
        }
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        c.spawn()
            .map_err(|e| format!("cannot start {}: {}", gui_bin.display(), e))?;
        return Ok(format!(
            "{{\"message\":{}}}",
            jstr("Opened Spid3r Package Manager")
        ));
    }

    // 2. Fallback: launch spkm-gui.matrixc (or dev spkm/src/gui.mt) via
    //    spid3r-control --gui or spid3r gui.
    let target = find_spkm_gui_target().ok_or_else(|| {
        "Spid3r Package Manager (spkm-gui) is not installed beside the toolchain".to_string()
    })?;
    let html = find_spkm_gui_html();
    let (host, prefix): (PathBuf, &str) = if let Some(ctrl) = find_control_exe() {
        (ctrl, "--gui")
    } else {
        (toolchain_exe(), "gui")
    };

    let mut c = std::process::Command::new(&host);
    c.arg(prefix).arg(&target);
    if let Some(h) = &html {
        c.arg("--html").arg(h);
    }
    c.env("PATH", &path_env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(d) = &cwd {
        c.current_dir(d);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c.spawn().map_err(|e| {
        format!(
            "cannot launch Package Manager via {}: {}",
            host.display(),
            e
        )
    })?;
    Ok(format!(
        "{{\"message\":{}}}",
        jstr("Opened Spid3r Package Manager")
    ))
}

/// `launch_shell` — open an interactive Spid3r Command Shell terminal with the
/// Spid3r toolchain and `spkm` pre-configured on `PATH` across Windows, macOS,
/// and Linux.
pub fn op_launch_shell(params: &str) -> Result<String, String> {
    let cwd = valid_dir(&field(params, "cwd").unwrap_or_default())?;
    let path_env = prepend_spid3r_path(std::env::var_os("PATH"));

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let comspec = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string());
        let mut c = std::process::Command::new(&comspec);
        c.args([
            "/K",
            "title Spid3r Shell & spid3r version & echo Welcome to Spid3r! Type spid3r --help or spkm --help for commands.",
        ])
        .env("PATH", &path_env)
        .creation_flags(0x0000_0010); // CREATE_NEW_CONSOLE
        if let Some(d) = &cwd {
            c.current_dir(d);
        }
        c.spawn()
            .map_err(|e| format!("cannot start Spid3r Shell ({}): {}", comspec, e))?;
        Ok(format!("{{\"message\":{}}}", jstr("Opened Spid3r Shell")))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let user_shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let script = format!(
            "spid3r version; printf '\\nWelcome to Spid3r! Type spid3r --help or spkm --help for commands.\\n\\n'; exec {} -i",
            shell_quote_posix(&user_shell)
        );
        let term = spawn_unix_terminal(&script, cwd.as_deref(), &path_env)?;
        Ok(format!(
            "{{\"message\":{}}}",
            jstr(&format!("Opened Spid3r Shell ({})", term))
        ))
    }
}

/// `lang_terminal` — open an interactive tool (`repl`, `debug`) or a GUI
/// program (`gui`) in its own window, detached from the panel.
pub fn op_lang_terminal(params: &str) -> Result<String, String> {
    let cmd = field(params, "cmd").unwrap_or_default();
    if !lang_terminal_allowed(&cmd) {
        return Err(format!("'{}' cannot be opened in a terminal window", cmd));
    }
    let file = field(params, "file").unwrap_or_default();
    let extra = field(params, "args").unwrap_or_default();
    let cwd = valid_dir(&field(params, "cwd").unwrap_or_default())?;
    if cmd != "repl" && file.trim().is_empty() {
        return Err(format!("{} needs a source file", cmd));
    }
    let mut argv = vec![cmd.clone()];
    argv.extend(split_args(&extra));
    if !file.trim().is_empty() {
        argv.push(file.trim().to_string());
    }
    let path_env = prepend_spid3r_path(std::env::var_os("PATH"));
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new(toolchain_exe());
        c.args(&argv).env("PATH", &path_env);
        if let Some(d) = &cwd {
            c.current_dir(d);
        }
        // CREATE_NEW_CONSOLE for console tools; gui programs bring their own window.
        if cmd != "gui" {
            c.creation_flags(0x0000_0010);
        } else {
            c.creation_flags(0x0800_0000);
        }
        c.spawn()
            .map_err(|e| format!("cannot start spid3r: {}", e))?;
        Ok(format!(
            "{{\"message\":{}}}",
            jstr(&format!("opened: spid3r {}", argv.join(" ")))
        ))
    }
    #[cfg(not(target_os = "windows"))]
    {
        if cmd == "gui" {
            let (host, host_args): (PathBuf, Vec<String>) = if let Some(ctrl) = find_control_exe() {
                let mut v = vec!["--gui".to_string()];
                v.extend(argv.iter().skip(1).cloned());
                (ctrl, v)
            } else {
                (toolchain_exe(), argv.clone())
            };
            let mut c = std::process::Command::new(&host);
            c.args(&host_args)
                .env("PATH", &path_env)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            if let Some(d) = &cwd {
                c.current_dir(d);
            }
            c.spawn()
                .map_err(|e| format!("cannot start {}: {}", host.display(), e))?;
            return Ok(format!(
                "{{\"message\":{}}}",
                jstr(&format!("opened: spid3r {}", argv.join(" ")))
            ));
        }
        let exe = toolchain_exe();
        let mut parts = vec![shell_quote_posix(&exe.display().to_string())];
        for a in &argv {
            parts.push(shell_quote_posix(a));
        }
        let user_shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let script = format!(
            "{}; exec {} -i",
            parts.join(" "),
            shell_quote_posix(&user_shell)
        );
        spawn_unix_terminal(&script, cwd.as_deref(), &path_env)?;
        Ok(format!(
            "{{\"message\":{}}}",
            jstr(&format!("opened: spid3r {}", argv.join(" ")))
        ))
    }
}

/// Cached `(toolchain_exe, version_string)` so visiting the Language tab never
/// re-spawns `spid3r version` on every switch.
static LANG_INFO_CACHE: OnceLock<(PathBuf, Option<String>)> = OnceLock::new();

fn probe_lang_info() -> &'static (PathBuf, Option<String>) {
    LANG_INFO_CACHE.get_or_init(|| {
        let exe = toolchain_exe();
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("version").stdin(std::process::Stdio::null());
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let ver = cmd.output().ok().filter(|o| o.status.success()).map(|o| {
            let raw = String::from_utf8_lossy(&o.stdout);
            if let Some(v_line) = raw.lines().find(|l| l.trim_start().starts_with("Version")) {
                let v = v_line.split_whitespace().nth(1).unwrap_or("");
                if !v.is_empty() {
                    return format!("spid3r {} (language {})", v, crate::LANGUAGE_VERSION);
                }
            }
            raw.lines().next().unwrap_or("").trim().to_string()
        });
        (exe, ver)
    })
}

/// `lang_info` — toolchain location and version string (cached after first probe).
pub fn op_lang_info() -> Result<String, String> {
    let (exe, ver) = probe_lang_info();
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    Ok(format!(
        "{{\"exe\":{},\"found\":\"{}\",\"version\":{},\"cwd\":{},\"commands\":{}}}",
        jstr(&exe.display().to_string()),
        ver.is_some(),
        jstr(ver.as_deref().unwrap_or("")),
        jstr(&cwd),
        jstr(&ALLOWED.join(",")),
    ))
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn quick_access_dirs() -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    let mut push_unique = |label: &str, path: PathBuf| {
        if path.is_dir() && !out.iter().any(|(_, p)| p == &path) {
            out.push((label.to_string(), path));
        }
    };
    if let Some(home) = user_home_dir() {
        push_unique("Home", home.clone());
        let od_desktop = home.join("OneDrive").join("Desktop");
        if od_desktop.is_dir() {
            push_unique("Desktop", od_desktop);
        } else {
            push_unique("Desktop", home.join("Desktop"));
        }
        let od_docs = home.join("OneDrive").join("Documents");
        if od_docs.is_dir() {
            push_unique("Documents", od_docs);
        } else {
            push_unique("Documents", home.join("Documents"));
        }
        push_unique("Global Packages", home.join(".spkm").join("global"));
    }
    #[cfg(target_os = "windows")]
    {
        for letter in b'A'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            let p = PathBuf::from(&root);
            if p.is_dir() {
                push_unique(&format!("Drive ({}:)", letter as char), p);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        push_unique("Root (/)", PathBuf::from("/"));
    }
    out
}

/// `list_dirs` — fast, pure-Rust directory listing for the in-app Folder Browser.
/// Zero subprocesses, zero shell flashes; returns subdirectories + quick pins.
pub fn op_list_dirs(params: &str) -> Result<String, String> {
    let dir_param = field(params, "dir").unwrap_or_default();
    let root = match valid_dir(&dir_param)? {
        Some(p) => p,
        None => std::env::current_dir()
            .ok()
            .filter(|p| p.is_dir())
            .or_else(user_home_dir)
            .unwrap_or_else(|| PathBuf::from(".")),
    };
    let parent = root
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let is_proj = root.join("spider.toml").is_file();

    let mut dirs: Vec<(String, String, bool)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&root) {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let upper = name.to_uppercase();
            if upper == "$RECYCLE.BIN" || upper == "SYSTEM VOLUME INFORMATION" {
                continue;
            }
            let full = p.display().to_string();
            let sub_proj = p.join("spider.toml").is_file();
            dirs.push((name, full, sub_proj));
        }
    }
    dirs.sort_by_key(|a| a.0.to_lowercase());
    dirs.truncate(300);

    let dir_rows: Vec<String> = dirs
        .iter()
        .filter(|(n, p, _)| {
            !n.contains('|') && !n.contains('\n') && !p.contains('|') && !p.contains('\n')
        })
        .map(|(n, p, proj)| format!("{}|{}|{}", n, p, if *proj { "1" } else { "0" }))
        .collect();
    let dir_items: Vec<String> = dirs
        .iter()
        .map(|(n, p, proj)| {
            format!(
                "{{\"name\":{},\"path\":{},\"proj\":{}}}",
                jstr(n),
                jstr(p),
                if *proj { "true" } else { "false" }
            )
        })
        .collect();
    let quick = quick_access_dirs();
    let quick_rows: Vec<String> = quick
        .iter()
        .map(|(label, p)| format!("{}|{}", label, p.display()))
        .collect();
    let quick_items: Vec<String> = quick
        .iter()
        .map(|(label, p)| {
            format!(
                "{{\"label\":{},\"path\":{}}}",
                jstr(label),
                jstr(&p.display().to_string())
            )
        })
        .collect();

    Ok(format!(
        "{{\"dir\":{},\"parent\":{},\"is_proj\":\"{}\",\"dirs\":{},\"dir_items\":[{}],\"quick\":{},\"quick_items\":[{}]}}",
        jstr(&root.display().to_string()),
        jstr(&parent),
        is_proj,
        jstr(&dir_rows.join("\n")),
        dir_items.join(","),
        jstr(&quick_rows.join("\n")),
        quick_items.join(","),
    ))
}

const SKIP_DIRS: &[&str] = &[
    "target",
    "vendor",
    ".git",
    "node_modules",
    "dist",
    ".workbuddy-ai",
];

fn walk(dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > 4 || out.len() >= 500 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        let name = e.file_name().to_string_lossy().to_string();
        if p.is_dir() {
            if !SKIP_DIRS.contains(&name.as_str()) {
                walk(&p, depth + 1, out);
            }
        } else if name == "spider.toml"
            || matches!(
                p.extension().and_then(|x| x.to_str()),
                Some("matrix") | Some("mt") | Some("matrixc")
            )
        {
            out.push(p.display().to_string());
        }
    }
}

/// `lang_files` — `.matrix` / `.matrixc` files under `dir` (default: cwd).
pub fn op_lang_files(params: &str) -> Result<String, String> {
    let dir = field(params, "dir").unwrap_or_default();
    let root = match valid_dir(&dir)? {
        Some(p) => p,
        None => std::env::current_dir().map_err(|e| e.to_string())?,
    };
    let mut files = Vec::new();
    walk(&root, 0, &mut files);
    Ok(format!(
        "{{\"dir\":{},\"files\":{}}}",
        jstr(&root.display().to_string()),
        jstr(&files.join("\n"))
    ))
}

fn editable(path: &str) -> Result<PathBuf, String> {
    let p = PathBuf::from(path.trim());
    let ext = p
        .extension()
        .and_then(|x| x.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    if !EDITABLE_EXT.contains(&ext.as_str()) {
        return Err(format!(
            "the editor only opens {} files",
            EDITABLE_EXT.join("/")
        ));
    }
    Ok(p)
}

fn resolve_editor_path(raw: &str, cwd: &str) -> Result<PathBuf, String> {
    let p = editable(raw)?;
    if p.is_relative() {
        if let Some(dir) = valid_dir(cwd)? {
            return Ok(dir.join(p));
        }
    }
    Ok(p)
}

/// `lang_read` — read a source file (max 2 MiB), resolving relative paths
/// against `cwd` when supplied.
pub fn op_lang_read(params: &str) -> Result<String, String> {
    let raw_path = field(params, "path").unwrap_or_default();
    let cwd = field(params, "cwd").unwrap_or_default();
    let path = resolve_editor_path(&raw_path, &cwd)?;
    let mut f = std::fs::File::open(&path).map_err(|e| format!("{}: {}", path.display(), e))?;
    let mut buf = Vec::new();
    f.by_ref()
        .take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > 2 * 1024 * 1024 {
        return Err("file is larger than 2 MiB".into());
    }
    let text = String::from_utf8(buf).map_err(|_| "file is not valid UTF-8".to_string())?;
    Ok(format!(
        "{{\"path\":{},\"text\":{}}}",
        jstr(&path.display().to_string()),
        jstr(&text)
    ))
}

/// `lang_write` — save a source file (creating parent dirs is NOT done: the
/// directory must exist, so a typo cannot scatter folders around the disk).
pub fn op_lang_write(params: &str) -> Result<String, String> {
    let raw_path = field(params, "path").unwrap_or_default();
    let cwd = field(params, "cwd").unwrap_or_default();
    let path = resolve_editor_path(&raw_path, &cwd)?;
    let text = field(params, "text").unwrap_or_default();
    if text.len() > 2 * 1024 * 1024 {
        return Err("refusing to write more than 2 MiB".into());
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.is_dir() {
            return Err(format!("directory {} does not exist", parent.display()));
        }
    }
    std::fs::write(&path, text.as_bytes()).map_err(|e| format!("{}: {}", path.display(), e))?;
    Ok(format!(
        "{{\"message\":{}}}",
        jstr(&format!("saved {} ({} bytes)", path.display(), text.len()))
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_args() {
        assert_eq!(
            split_args(r#"--budget 100 "my file.matrix" -x"#),
            vec!["--budget", "100", "my file.matrix", "-x"]
        );
        assert!(split_args("   ").is_empty());
    }

    #[test]
    fn rejects_unlisted_commands() {
        assert!(op_lang_exec(r#"{"cmd":"repl"}"#).is_err());
        assert!(op_lang_exec(r#"{"cmd":"rm"}"#).is_err());
    }

    #[test]
    fn editor_extension_allowlist() {
        assert!(editable("a.matrix").is_ok());
        assert!(editable("a.exe").is_err());
        assert!(editable("noext").is_err());
    }

    #[test]
    fn lang_read_write_resolve_relative_path_against_cwd() {
        let dir =
            std::env::temp_dir().join(format!("spid3r-control-lang-rel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let params_w = format!(
            "{{\"path\":\"src/main.matrix\",\"cwd\":{},\"text\":\"fn main() {{ return 0; }}\"}}",
            jstr(&dir.display().to_string())
        );
        assert!(op_lang_write(&params_w).is_ok());
        let params_r = format!(
            "{{\"path\":\"src/main.matrix\",\"cwd\":{}}}",
            jstr(&dir.display().to_string())
        );
        let read = op_lang_read(&params_r).unwrap();
        assert_eq!(
            field(&read, "text").as_deref(),
            Some("fn main() { return 0; }")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_quote_posix_escapes_single_quotes_safely() {
        assert_eq!(shell_quote_posix("/tmp/my app"), "'/tmp/my app'");
        assert_eq!(shell_quote_posix("a'b"), "'a'\\''b'");
    }

    #[test]
    fn launch_ops_reject_nonexistent_cwd() {
        let bad = r#"{"cwd":"__definitely_does_not_exist_spid3r_dir__"}"#;
        assert!(op_launch_package_manager(bad).is_err());
        assert!(op_launch_shell(bad).is_err());
    }

    #[test]
    fn prepend_spid3r_path_includes_state_bin_without_duplicates() {
        let joined = prepend_spid3r_path(None);
        let parts: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert!(!parts.is_empty());
        let expected_bin = crate::config::state_dir().join("bin");
        assert!(parts.contains(&expected_bin));
    }

    #[test]
    fn list_dirs_lists_subdirs_and_detects_spider_toml() {
        let dir =
            std::env::temp_dir().join(format!("spid3r-control-list-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("alpha_proj")).unwrap();
        std::fs::write(
            dir.join("alpha_proj").join("spider.toml"),
            "[package]\nname = \"alpha\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("beta_plain")).unwrap();

        let params = format!("{{\"dir\":{}}}", jstr(&dir.display().to_string()));
        let res = op_list_dirs(&params).unwrap();
        let rows = field(&res, "dirs").unwrap();
        assert!(rows
            .lines()
            .any(|l| l.starts_with("alpha_proj|") && l.ends_with("|1")));
        assert!(rows
            .lines()
            .any(|l| l.starts_with("beta_plain|") && l.ends_with("|0")));
        assert!(op_list_dirs(r#"{"dir":"__nonexistent_spid3r_dir_xyz__"}"#).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
