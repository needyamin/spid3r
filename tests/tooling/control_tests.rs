//! `spid3r control` integration tests.
//!
//! Every test runs the CLI as a subprocess with `SPID3R_CONFIG_DIR` and
//! `SPID3R_STATE_DIR` pinned to a per-test temp dir, so no test can read or
//! mutate a developer machine's real configuration (same pattern as the other
//! CLI integration suites).

use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;

/// Serialise tests that mutate process-global cwd (each test runs the CLI in
/// its own temp cwd via current_dir, which is per-Command — but temp dir
/// creation + cleanup is easier to reason about serially).
static LOCK: Mutex<()> = Mutex::new(());

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_spid3r"))
}

struct Sandbox {
    _guard: std::sync::MutexGuard<'static, ()>,
    config_dir: PathBuf,
    state_dir: PathBuf,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.config_dir);
        let _ = std::fs::remove_dir_all(&self.state_dir);
    }
}

fn sandbox(tag: &str) -> Sandbox {
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base = std::env::temp_dir().join(format!(
        "spid3r-control-tests-{}-{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let config_dir = base.join("config");
    let state_dir = base.join("state");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    Sandbox {
        _guard: guard,
        config_dir,
        state_dir,
    }
}

impl Sandbox {
    fn command(&self, args: &[&str]) -> Command {
        let mut c = bin();
        c.args(args)
            .env_remove("SPID3R_PATH")
            .env("SPID3R_CONFIG_DIR", &self.config_dir)
            .env("SPID3R_STATE_DIR", &self.state_dir);
        // Keep the repo's own spid3r.ini (if any) out of the lookup: the
        // exe-dir candidate still wins over the sandbox, so pin SPID3R_INI to
        // a path inside the sandbox that does not exist.
        c.env("SPID3R_INI", self.config_dir.join("spid3r.ini"));
        c
    }
}

fn ini_in(sandbox: &Sandbox) -> PathBuf {
    sandbox.config_dir.join("spid3r.ini")
}

#[test]
fn status_runs_without_any_configuration() {
    let sb = sandbox("status-bare");
    let out = sb.command(&["control", "status"]).output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("spid3r "), "missing version line: {stdout}");
    assert!(stdout.contains("no spid3r.ini yet"), "{stdout}");
    assert!(stdout.contains("state  :"), "{stdout}");
}

#[test]
fn ini_init_writes_the_default_file_and_is_idempotent() {
    let sb = sandbox("ini-init");
    let out = sb.command(&["control", "ini", "--init"]).output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let written = ini_in(&sb);
    assert!(written.is_file(), "default ini not written");
    let text = std::fs::read_to_string(&written).unwrap();
    assert!(text.contains("spid3r.ini"), "{text}");
    assert!(text.contains("[security]"), "{text}");

    // Second run without --force refuses to overwrite.
    let before = std::fs::read_to_string(&written).unwrap();
    let out2 = sb.command(&["control", "ini", "--init"]).output().unwrap();
    assert!(out2.status.success());
    let stdout = String::from_utf8_lossy(&out2.stdout);
    assert!(stdout.contains("already exists"), "{stdout}");
    assert_eq!(std::fs::read_to_string(&written).unwrap(), before);
}

#[test]
fn ini_help_lists_search_order() {
    let sb = sandbox("ini-info");
    let out = sb.command(&["control", "ini"]).output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("search order"), "{stdout}");
    assert!(stdout.contains("no spid3r.ini found"), "{stdout}");
}

#[test]
fn control_help_and_unknown_subcommand_exit_codes() {
    let sb = sandbox("help");
    let out = sb.command(&["control", "help"]).output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("USAGE"), "{stdout}");

    let out2 = sb
        .command(&["control", "definitely-not-a-subcommand"])
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(2));
}

#[test]
fn help_is_registered_in_the_top_level_cli() {
    let out = bin().args(["control", "--help"]).output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("spid3r control"), "{stdout}");
    assert!(stdout.contains("spid3r control safety"), "{stdout}");
}

#[test]
fn safety_lists_capability_switches_with_states() {
    let sb = sandbox("safety");
    let out = sb.command(&["control", "safety"]).output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Default state: the four deny_* capability gates are OPEN by default.
    assert!(stdout.contains("capabilities open: 4 of 4"), "{stdout}");
    assert!(stdout.contains("Filesystem access"), "{stdout}");
    assert!(stdout.contains("security.deny_filesystem"), "{stdout}");
    assert!(stdout.contains("OPEN"), "{stdout}");
}

#[test]
fn config_set_bootstraps_the_ini_into_the_config_dir() {
    let sb = sandbox("config-bootstrap");
    // No ini exists yet. Saving must create one in the CONFIG dir — never
    // silently target the exe directory (config::save's old fallback).
    let out = sb
        .command(&["control", "config", "set", "debug.enabled", "true"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ini = ini_in(&sb);
    assert!(
        ini.is_file(),
        "ini was not bootstrapped into the config dir"
    );
    let text = std::fs::read_to_string(&ini).unwrap();
    assert!(text.contains("enabled = true"), "{text}");

    // The value survives a reload (a fresh process re-reads the file).
    let out2 = sb
        .command(&["control", "config", "get", "debug.enabled"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out2.stdout);
    assert!(stdout.contains("debug.enabled = true"), "{stdout}");
}

#[test]
fn config_set_rejects_schema_violations_and_keeps_the_old_value() {
    let sb = sandbox("config-invalid");
    // Bootstrap a good ini first.
    let _ = sb
        .command(&["control", "config", "set", "net.timeout_ms", "9600"])
        .output()
        .unwrap();
    // net.timeout_ms is an Int; "not-a-number" must be rejected.
    let out = sb
        .command(&["control", "config", "set", "net.timeout_ms", "not-a-number"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    // The on-disk value is untouched.
    let text = std::fs::read_to_string(ini_in(&sb)).unwrap();
    assert!(text.contains("timeout_ms = 9600"), "{text}");
}

#[test]
fn config_reset_restores_the_schema_default() {
    let sb = sandbox("config-reset");
    let _ = sb
        .command(&["control", "config", "set", "net.timeout_ms", "9999"])
        .output()
        .unwrap();
    let out = sb
        .command(&["control", "config", "reset", "net.timeout_ms"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = std::fs::read_to_string(ini_in(&sb)).unwrap();
    assert!(text.contains("timeout_ms = 30000"), "{text}");
}

#[test]
fn config_list_groups_known_keys() {
    let sb = sandbox("config-list");
    let out = sb.command(&["control", "config", "list"]).output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("security.deny_filesystem"), "{stdout}");
    assert!(stdout.contains("debug.enabled"), "{stdout}");
    assert!(stdout.contains("spid3r.engine"), "{stdout}");
}

/// Regression: the --op passthrough once read the params from the wrong argv
/// index, feeding the literal string "--params" to every op — which broke
/// every params-carrying call (config_set/get) while the
/// parameterless display ops kept working. The panel's safety toggles went
/// through this path, so the bug silently disabled them.
#[test]
fn op_passthrough_parses_params_after_the_flag() {
    let sb = sandbox("op-passthrough");
    let out = sb
        .command(&[
            "control",
            "--op",
            "config_set",
            "--params",
            r#"{"key":"debug.enabled","value":"true"}"#,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = std::fs::read_to_string(ini_in(&sb)).unwrap();
    assert!(text.contains("enabled = true"), "{text}");

    let out2 = sb
        .command(&[
            "control",
            "--op",
            "config_get",
            "--params",
            r#"{"key":"debug.enabled"}"#,
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out2.stdout);
    assert!(stdout.contains(r#""value":"true""#), "{stdout}");
}

/// Panel/CLI parity enforcement: EVERY top-level command `spid3r --help`
/// advertises must be decidable by the control panel — runnable with captured
/// output (`lang_exec`), runnable in its own terminal / window
/// (`lang_terminal`), or in the documented non-runnable set (`control` /
/// `config` are driven through their structured ops; `lsp` is a long-running
/// stdio server). This is what makes the desktop panel (`spid3r-control.exe`)
/// and the CLI provably cover the same language surface: a new CLI command
/// cannot ship without a panel decision.
#[test]
fn every_cli_command_is_panel_decidable() {
    let out = bin().arg("--help").output().expect("run spid3r --help");
    assert!(out.status.success(), "--help failed");
    let text = String::from_utf8_lossy(&out.stdout);

    // Top-level commands are the lowercase first words of the indented
    // command lines, e.g. "    run [--engine tree|vm] ...". Command lines use
    // EXACTLY 4 spaces; wrapped description continuations are aligned deeper
    // (so a prose line like "    ...and VM runtime fusion peeks" is not
    // mistaken for a command).
    let mut commands: Vec<String> = Vec::new();
    for line in text.lines() {
        if !line.starts_with("    ") || line.starts_with("     ") {
            continue;
        }
        let t = line.trim_start();
        let first = t.split([' ', '<', '[']).next().unwrap_or("");
        if first.is_empty() || !first.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            continue;
        }
        if first == "spid3r" {
            continue; // the "spid3r <command> [options]" usage header
        }
        if !commands.iter().any(|c| c == first) {
            commands.push(first.to_string());
        }
    }
    assert!(
        commands.len() >= 25,
        "parsed too few commands from --help ({:?})",
        commands
    );

    for cmd in &commands {
        let exec = spid3r_lang::control::lang::lang_exec_allowed(cmd);
        let term = spid3r_lang::control::lang::lang_terminal_allowed(cmd);
        let non = spid3r_lang::control::lang::lang_non_runnable(cmd);
        assert!(
            exec || term || non,
            "CLI command '{}' has no panel decision: not in lang_exec ALLOWED, \
             not a lang_terminal command, and not in the documented non-runnable set",
            cmd
        );
        // A command must be decidable by exactly one path.
        assert!(
            (exec as u8) + (term as u8) + (non as u8) == 1,
            "CLI command '{}' is ambiguously decidable (exec={} terminal={} non={})",
            cmd,
            exec,
            term,
            non
        );
    }

    // The interactive trio must be terminal-runnable, never exec-runnable:
    // `repl` / `debug` / `gui` would occupy the captured-output path until the
    // wall-clock timeout with nothing to show.
    for cmd in ["repl", "debug", "gui"] {
        assert!(
            spid3r_lang::control::lang::lang_terminal_allowed(cmd),
            "'{}' must stay terminal-runnable",
            cmd
        );
        assert!(
            !spid3r_lang::control::lang::lang_exec_allowed(cmd),
            "'{}' must not be exec-runnable (it is interactive)",
            cmd
        );
    }
}

#[test]
fn control_logs_reload_and_reset_all_work() {
    let sb = sandbox("ops-extended");

    // config_reload
    let out = sb
        .command(&["control", "config", "reload"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("reloaded"));

    // logs_tail
    let out = sb.command(&["control", "logs", "10"]).output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // config_reset_all on a single section
    let out = sb
        .command(&["control", "config", "set", "net.timeout_ms", "12345"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let out = sb
        .command(&["control", "config", "reset-all", "net"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = sb
        .command(&["control", "config", "get", "net.timeout_ms"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "net.timeout_ms = 30000"
    );
}

#[test]
fn ini_init_force_overwrites_existing_file() {
    let sb = sandbox("ini-force");
    let path = ini_in(&sb);
    std::fs::write(&path, "; custom content\n[net]\ntimeout_ms = 1234\n").unwrap();

    let out = sb
        .command(&["control", "ini", "--init", "--force"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("default ini written"), "{stdout}");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("timeout_ms = 1234"), "{text}");
    assert!(text.contains("[spid3r]"), "{text}");
}

#[test]
fn logs_tail_honors_unquoted_json_number_param() {
    let sb = sandbox("logs-tail-num");
    let log_file = sb.state_dir.join("panel-tail-test.log");
    std::fs::write(&log_file, "line1\nline2\nline3\nline4\n").unwrap();

    let out = sb
        .command(&["control", "--op", "logs_tail", "--params", r#"{"n":2}"#])
        .env("SPID3R_LOG_FILE", &log_file)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("line3\\nline4"), "{stdout}");
    assert!(!stdout.contains("line1"), "{stdout}");
}

#[test]
fn config_list_emits_canonical_enum_kind() {
    let sb = sandbox("config-list-enum");
    let out = sb
        .command(&["control", "--op", "config_list", "--params", "{}"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("spid3r.engine|Enum|"), "{stdout}");
    assert!(!stdout.contains("Enum(["), "{stdout}");
}

#[test]
fn config_set_allows_clearing_optional_string_key_to_empty() {
    let sb = sandbox("config-clear-str");
    let set_out = sb
        .command(&["control", "config", "set", "modules.path", "/tmp/custom"])
        .output()
        .unwrap();
    assert!(set_out.status.success());

    let clear_out = sb
        .command(&[
            "control",
            "--op",
            "config_set",
            "--params",
            r#"{"key":"modules.path","value":""}"#,
        ])
        .output()
        .unwrap();
    assert!(
        clear_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&clear_out.stderr)
    );

    let get_out = sb
        .command(&["control", "config", "get", "modules.path"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&get_out.stdout).trim(),
        "modules.path ="
    );
}

#[test]
fn config_set_rejects_invalid_timezone() {
    let sb = sandbox("config-invalid-tz");
    let out = sb
        .command(&[
            "control",
            "config",
            "set",
            "runtime.timezone",
            "Not/A_Real_Zone",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unknown timezone"), "{stderr}");
    assert!(!ini_in(&sb).exists(), "rejected write must not create ini");
}

#[test]
fn lang_read_and_write_resolve_relative_paths_against_cwd() {
    let sb = sandbox("lang-rel-cwd");
    let proj = sb.state_dir.join("proj");
    std::fs::create_dir_all(proj.join("src")).unwrap();
    let proj_str = proj.display().to_string().replace('\\', "\\\\");

    let w_params = format!(
        r#"{{"path":"src/app.matrix","cwd":"{}","text":"fn main() {{ return 0; }}"}}"#,
        proj_str
    );
    let w_out = sb
        .command(&["control", "--op", "lang_write", "--params", &w_params])
        .output()
        .unwrap();
    assert!(
        w_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&w_out.stderr)
    );
    assert!(proj.join("src/app.matrix").is_file());

    let r_params = format!(r#"{{"path":"src/app.matrix","cwd":"{}"}}"#, proj_str);
    let r_out = sb
        .command(&["control", "--op", "lang_read", "--params", &r_params])
        .output()
        .unwrap();
    assert!(
        r_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&r_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&r_out.stdout);
    assert!(stdout.contains("fn main() { return 0; }"), "{stdout}");
}

#[test]
fn cp01_save_preserves_comments_env_profiles_no_env_bake_and_alias_roundtrip() {
    let sb = sandbox("cp01");
    let ini = ini_in(&sb);
    let initial = "# keep this user comment\n[debug]\nenabled = false\n\n[env.production]\nmax_workers = 128\n";
    std::fs::write(&ini, initial).unwrap();

    // Save debug.enabled with transient env overrides set — env vars must NOT bake into disk!
    let out = sb
        .command(&["control", "config", "set", "debug.enabled", "true"])
        .env("SPID3R_NET_TIMEOUT_MS", "7777")
        .env("SPID3R_PATH", "C:\\baked_from_env")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let after = std::fs::read_to_string(&ini).unwrap();
    assert!(
        after.contains("# keep this user comment"),
        "comment wiped:\n{after}"
    );
    assert!(
        after.contains("[env.production]"),
        "[env.production] wiped:\n{after}"
    );
    assert!(
        after.contains("max_workers = 128"),
        "env profile key wiped:\n{after}"
    );
    assert!(
        !after.contains("7777"),
        "process env baked to disk:\n{after}"
    );
    assert!(
        !after.contains("baked_from_env"),
        "SPID3R_PATH baked to disk:\n{after}"
    );
    assert!(
        !after.contains("[errors]"),
        "errors.display alias materialized:\n{after}"
    );

    // Alias round-trip: toggle debug.log_stdout true -> save unrelated -> toggle false
    assert!(sb
        .command(&["control", "config", "set", "debug.log_stdout", "true"])
        .output()
        .unwrap()
        .status
        .success());
    assert!(sb
        .command(&["control", "config", "set", "debug.enabled", "false"])
        .output()
        .unwrap()
        .status
        .success());
    assert!(sb
        .command(&["control", "config", "set", "debug.log_stdout", "false"])
        .output()
        .unwrap()
        .status
        .success());
    let get_disp = sb
        .command(&["control", "config", "get", "errors.display"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&get_disp.stdout).trim(),
        "errors.display = false"
    );
}

#[test]
fn cp02_config_get_and_list_preserve_secrets_and_block_redacted_placeholder() {
    let sb = sandbox("cp02");
    let pk = "a".repeat(64);
    assert!(sb
        .command(&["control", "config", "set", "packages.trust_pk", &pk])
        .output()
        .unwrap()
        .status
        .success());
    let g_pk = sb
        .command(&["control", "config", "get", "packages.trust_pk"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&g_pk.stdout).contains(&pk),
        "pk was redacted: {}",
        String::from_utf8_lossy(&g_pk.stdout)
    );

    let url = "https://alice:s3cretPass@registry.example.com/pkgs";
    assert!(sb
        .command(&["control", "config", "set", "packages.registry", url])
        .output()
        .unwrap()
        .status
        .success());
    let g_reg = sb
        .command(&["control", "config", "get", "packages.registry"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&g_reg.stdout).contains(url),
        "registry URL was redacted: {}",
        String::from_utf8_lossy(&g_reg.stdout)
    );

    let l_out = sb
        .command(&["control", "--op", "config_list", "--params", "{}"])
        .output()
        .unwrap();
    let l_stdout = String::from_utf8_lossy(&l_out.stdout);
    assert!(
        l_stdout.contains(&pk) && l_stdout.contains(url),
        "config_list redacted secrets: {l_stdout}"
    );

    // Placeholder write must be rejected
    let bad = sb
        .command(&[
            "control",
            "config",
            "set",
            "packages.registry",
            "[redacted sha256:da59c74b2703]",
        ])
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(1));
    let g_after = sb
        .command(&["control", "config", "get", "packages.registry"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&g_after.stdout).contains(url));
}

#[test]
fn cp03_unknown_key_does_not_lock_out_config_set_or_safety_restrict_all() {
    let sb = sandbox("cp03");
    let ini = ini_in(&sb);
    std::fs::write(
        &ini,
        "[custom]\nfoo = 1\n[security]\ndeny_filesystem = false\n",
    )
    .unwrap();

    let out = sb
        .command(&["control", "config", "set", "debug.enabled", "true"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "unknown key locked out config set: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let safe = sb
        .command(&["control", "--op", "safety_restrict_all", "--params", "{}"])
        .output()
        .unwrap();
    assert!(
        safe.status.success(),
        "unknown key locked out safety_restrict_all: {}",
        String::from_utf8_lossy(&safe.stderr)
    );

    let disk = std::fs::read_to_string(&ini).unwrap();
    assert!(
        disk.contains("foo = 1")
            && disk.contains("deny_filesystem = true")
            && disk.contains("enabled = true"),
        "{disk}"
    );
}

#[test]
fn cp04_ini_init_targets_config_dir_and_list_preserves_pipe_values() {
    let sb = sandbox("cp04");
    let exe_dir = sb.state_dir.join("isolated_bin");
    std::fs::create_dir_all(&exe_dir).unwrap();
    let exe_name = if cfg!(windows) {
        "spid3r.exe"
    } else {
        "spid3r"
    };
    let isolated_exe = exe_dir.join(exe_name);
    std::fs::copy(env!("CARGO_BIN_EXE_spid3r"), &isolated_exe).unwrap();

    let init_out = Command::new(&isolated_exe)
        .args(["control", "ini", "--init"])
        .env_remove("SPID3R_INI")
        .env("SPID3R_CONFIG_DIR", &sb.config_dir)
        .env("SPID3R_STATE_DIR", &sb.state_dir)
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    assert!(
        !exe_dir.join("spid3r.ini").exists(),
        "ini --init must NOT write into exe dir"
    );
    assert!(
        sb.config_dir.join("spid3r.ini").is_file(),
        "ini --init must write into SPID3R_CONFIG_DIR"
    );

    assert!(sb
        .command(&["control", "config", "set", "modules.path", "foo|bar"])
        .output()
        .unwrap()
        .status
        .success());
    let list_cli = sb.command(&["control", "config", "list"]).output().unwrap();
    assert!(String::from_utf8_lossy(&list_cli.stdout).contains("foo|bar"));
    let list_op = sb
        .command(&["control", "--op", "config_list", "--params", "{}"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&list_op.stdout).contains("\"items\":["));
    assert!(String::from_utf8_lossy(&list_op.stdout).contains("\"value\":\"foo|bar\""));
}

#[test]
fn cp05_logging_audit_writes_entries_on_safety_and_config_mutations() {
    let sb = sandbox("cp05");
    let log_file = sb.state_dir.join("audit.log");
    assert!(sb
        .command(&["control", "config", "set", "logging.audit", "true"])
        .env("SPID3R_LOG_FILE", &log_file)
        .output()
        .unwrap()
        .status
        .success());
    assert!(sb
        .command(&["control", "--op", "safety_restrict_all", "--params", "{}"])
        .env("SPID3R_LOG_FILE", &log_file)
        .output()
        .unwrap()
        .status
        .success());
    let log = std::fs::read_to_string(&log_file).unwrap();
    assert!(
        log.contains("audit: config_set: logging.audit = true"),
        "log:\n{log}"
    );
    assert!(log.contains("audit: safety_restrict_all:"), "log:\n{log}");
}

#[test]
fn cp06_control_logs_clear_and_errors_log_file_tail_and_clear() {
    let sb = sandbox("cp06");
    let main_log = sb.state_dir.join("main.log");
    let err_log = sb.state_dir.join("errors.log");
    std::fs::write(&main_log, "2026-01-01T00:00:00Z info: main_entry\n").unwrap();
    std::fs::write(&err_log, "2026-01-01T00:00:00Z err: err_entry\n").unwrap();
    assert!(sb
        .command(&[
            "control",
            "config",
            "set",
            "errors.log_file",
            err_log.to_str().unwrap()
        ])
        .output()
        .unwrap()
        .status
        .success());

    let err_tail = sb
        .command(&["control", "logs", "--errors", "10"])
        .env("SPID3R_LOG_FILE", &main_log)
        .output()
        .unwrap();
    assert!(err_tail.status.success());
    assert!(String::from_utf8_lossy(&err_tail.stdout).contains("err_entry"));

    let bad_arg = sb
        .command(&["control", "logs", "bogus"])
        .env("SPID3R_LOG_FILE", &main_log)
        .output()
        .unwrap();
    assert_eq!(bad_arg.status.code(), Some(2));

    let clr = sb
        .command(&["control", "logs", "clear"])
        .env("SPID3R_LOG_FILE", &main_log)
        .output()
        .unwrap();
    assert!(
        clr.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&clr.stderr)
    );
    assert_eq!(std::fs::read_to_string(&main_log).unwrap(), "");
    assert_eq!(std::fs::read_to_string(&err_log).unwrap(), "");
}

#[test]
fn cp07_lang_exec_leading_double_dash_and_lang_files_includes_spider_toml() {
    let sb = sandbox("cp07");
    assert!(sb
        .command(&["control", "ini", "--init"])
        .output()
        .unwrap()
        .status
        .success());
    let proj = sb.state_dir.join("cp07_proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(
        proj.join("spider.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        proj.join("app.matrix"),
        "fn main() { println(args().join(\",\")); }\n",
    )
    .unwrap();
    let proj_str = proj.display().to_string().replace('\\', "\\\\");

    let files_out = sb
        .command(&[
            "control",
            "--op",
            "lang_files",
            "--params",
            &format!(r#"{{"dir":"{}"}}"#, proj_str),
        ])
        .output()
        .unwrap();
    assert!(files_out.status.success());
    let f_stdout = String::from_utf8_lossy(&files_out.stdout);
    assert!(
        f_stdout.contains("spider.toml") && f_stdout.contains("app.matrix"),
        "{f_stdout}"
    );

    let exec_params = format!(
        r#"{{"cmd":"run","file":"app.matrix","args":"-- hello world","cwd":"{}"}}"#,
        proj_str
    );
    let exec_out = sb
        .command(&["control", "--op", "lang_exec", "--params", &exec_params])
        .output()
        .unwrap();
    assert!(
        exec_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&exec_out.stderr)
    );
    let e_stdout = String::from_utf8_lossy(&exec_out.stdout);
    assert!(
        e_stdout.contains("\"code\":\"0\"") && e_stdout.contains("hello,world"),
        "{e_stdout}"
    );
}

#[test]
fn cp08_panel_html_contracts_and_max_steps_scope() {
    let panel = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/control/panel.rs"),
    )
    .unwrap();
    assert!(
        panel.contains("jit: 'JIT [jit]'"),
        "missing [jit] section title"
    );
    assert!(
        panel.contains("s.ini_errors"),
        "panel must surface ini_errors"
    );
    assert!(
        panel.contains("const pmReady = s.spkm_gui_found === 'true';"),
        "pmReady must check spkm_gui_found"
    );
    assert!(
        panel.contains("if (_activeTab === 'safety')"),
        "reloadIni must refresh active tab"
    );
    assert!(
        panel.contains("id=\"log-source\""),
        "Logs tab must allow selecting errors.log"
    );
    assert!(
        !panel.contains("'publish','unpack','test'"),
        "unpack must not be in globalOnly"
    );
    assert!(
        panel.contains("langParams(cmd, document.getElementById('lang-args').value.trim())"),
        "langTerm must forward lang-args"
    );
    assert!(
        panel.contains(".endsWith('.matrixc')"),
        "picker must guard binary .matrixc files"
    );
}

#[test]
fn cp09_config_validate_reads_fresh_disk_and_surfaces_advisories() {
    let sb = sandbox("cp09");
    let safe_dir = sb.state_dir.join("allowed_dir");
    std::fs::create_dir_all(&safe_dir).unwrap();
    let ini = ini_in(&sb);
    std::fs::write(
        &ini,
        format!(
            "[security]\nbasedir = {}\ndeny_process = false\n",
            safe_dir.display()
        ),
    )
    .unwrap();

    let out = sb
        .command(&["control", "--op", "config_validate", "--params", "{}"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"valid\":\"true\""), "{stdout}");
    assert!(
        stdout.contains("deny_process"),
        "expected security advisory mentioning deny_process: {stdout}"
    );

    // Corrupt INI on disk externally: config_validate must re-read disk immediately.
    std::fs::write(&ini, "[net]\ntimeout_ms = not-a-number\n").unwrap();
    let out2 = sb
        .command(&["control", "--op", "config_validate", "--params", "{}"])
        .output()
        .unwrap();
    assert!(out2.status.success());
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        stdout2.contains("\"valid\":\"false\"") && stdout2.contains("timeout_ms"),
        "expected fresh-disk validation failure: {stdout2}"
    );
}

#[test]
fn cp10_status_reads_fresh_env_engine_jit_and_log_metadata() {
    let sb = sandbox("cp10");
    let ini = ini_in(&sb);
    std::fs::write(
        &ini,
        "[spid3r]\nenv = staging\nengine = tree\n\n[jit]\nenabled = eager\n",
    )
    .unwrap();

    let out = sb
        .command(&["control", "--op", "status", "--params", "{}"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    for expected in [
        "\"env\":\"staging\"",
        "\"engine\":\"tree\"",
        "\"jit\":\"eager\"",
        "\"log_path\":",
        "\"log_enabled\":",
        "\"toolchain_exe\":",
        "\"os_arch\":",
    ] {
        assert!(stdout.contains(expected), "missing {expected} in {stdout}");
    }
}

#[test]
fn cp11_safety_allow_all_and_overview_confinement_fields() {
    let sb = sandbox("cp11");
    let safe_dir = sb.state_dir.join("confined");
    std::fs::create_dir_all(&safe_dir).unwrap();
    assert!(sb
        .command(&[
            "control",
            "config",
            "set",
            "security.basedir",
            safe_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap()
        .status
        .success());
    assert!(sb
        .command(&[
            "control",
            "config",
            "set",
            "security.disable_natives",
            "exec_capture,spawn_process",
        ])
        .output()
        .unwrap()
        .status
        .success());

    assert!(sb
        .command(&["control", "--op", "safety_restrict_all", "--params", "{}"])
        .output()
        .unwrap()
        .status
        .success());
    let ov1 = sb
        .command(&["control", "--op", "safety_overview", "--params", "{}"])
        .output()
        .unwrap();
    let s1 = String::from_utf8_lossy(&ov1.stdout);
    assert!(s1.contains("\"open\":\"0\""), "{s1}");
    assert!(s1.contains("exec_capture,spawn_process"), "{s1}");
    assert!(s1.contains("\"basedir\":"), "{s1}");

    let allow = sb
        .command(&["control", "--op", "safety_allow_all", "--params", "{}"])
        .output()
        .unwrap();
    assert!(
        allow.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&allow.stderr)
    );
    let ov2 = sb
        .command(&["control", "--op", "safety_overview", "--params", "{}"])
        .output()
        .unwrap();
    let s2 = String::from_utf8_lossy(&ov2.stdout);
    assert!(s2.contains("\"open\":\"4\""), "{s2}");
    assert!(
        s2.contains("deny_process"),
        "expected advisory when basedir is set with deny_process=false: {s2}"
    );
}

#[test]
fn cp12_config_list_emits_integer_min_max_bounds() {
    let sb = sandbox("cp12");
    let out = sb
        .command(&["control", "--op", "config_list", "--params", "{}"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(r#""key":"spid3r.max_workers""#)
            && stdout.contains(r#""min":"1","max":"4096""#),
        "missing max_workers min/max bounds: {stdout}"
    );
    assert!(
        stdout.contains(r#""key":"jit.code_cache_mb""#)
            && stdout.contains(r#""min":"1","max":"1024""#),
        "missing jit.code_cache_mb min/max bounds: {stdout}"
    );
}

#[test]
fn cp13_logs_rotate_and_rotated_source_tail() {
    let sb = sandbox("cp13");
    let log_file = sb.state_dir.join("rotate-test.log");
    std::fs::write(
        &log_file,
        "2026-01-01T00:00:00Z info: before_rotate_1\n2026-01-01T00:00:01Z warn: before_rotate_2\n",
    )
    .unwrap();

    let rot = sb
        .command(&["control", "logs", "rotate"])
        .env("SPID3R_LOG_FILE", &log_file)
        .output()
        .unwrap();
    assert!(
        rot.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&rot.stderr)
    );
    assert!(String::from_utf8_lossy(&rot.stdout).contains("rotated log to"));
    let rotated = log_file.with_extension("log.1");
    assert!(rotated.is_file(), "rotated log file .log.1 missing");

    let tail_cli = sb
        .command(&["control", "logs", "--rotated", "10"])
        .env("SPID3R_LOG_FILE", &log_file)
        .output()
        .unwrap();
    assert!(tail_cli.status.success());
    let cli_out = String::from_utf8_lossy(&tail_cli.stdout);
    assert!(cli_out.contains("before_rotate_1"), "{cli_out}");

    let tail_op = sb
        .command(&[
            "control",
            "--op",
            "logs_tail",
            "--params",
            r#"{"source":"rotated","n":10}"#,
        ])
        .env("SPID3R_LOG_FILE", &log_file)
        .output()
        .unwrap();
    assert!(tail_op.status.success());
    let op_out = String::from_utf8_lossy(&tail_op.stdout);
    assert!(op_out.contains("\"rotated_exists\":\"true\""), "{op_out}");
    assert!(op_out.contains("\"total_lines\":\"2\""), "{op_out}");
    assert!(op_out.contains("\"size_bytes\":"), "{op_out}");
    assert!(op_out.contains("\"logging_enabled\":"), "{op_out}");
}

#[test]
fn cp14_panel_ui_overhaul_contracts() {
    let panel = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/control/panel.rs"),
    )
    .unwrap();
    for needle in [
        "[data-theme=\"dark\"]",
        "ov-hero",
        "lang-hero",
        "safety-hero-card",
        "cfg-hero",
        "log-hero",
        "<optgroup",
        "NO_FILE_CMDS",
        "OPTIONAL_FILE_CMDS",
        "safety_allow_all",
        "logs_rotate",
        "ini_info",
        "lang-gutter",
        "lang-out-foot",
        "safety-basedir",
        "safety-disable-natives",
    ] {
        assert!(panel.contains(needle), "panel.rs missing {needle}");
    }
    assert!(
        !panel.contains("low.includes('ok')"),
        "panel.rs must not use substring 'ok' log severity matching"
    );
}

#[test]
fn cp15_project_ini_overlay_visibility_and_init_project() {
    let sb = sandbox("cp15");
    let proj = sb.state_dir.join("proj");
    std::fs::create_dir_all(&proj).unwrap();

    // Initialize a safe project-root spid3r.ini via `control ini --init --project`.
    let init_out = bin()
        .args(["control", "ini", "--init", "--project"])
        .current_dir(&proj)
        .env("SPID3R_CONFIG_DIR", &sb.config_dir)
        .env("SPID3R_STATE_DIR", &sb.state_dir)
        .env_remove("SPID3R_INI")
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    assert!(proj.join("spid3r.ini").is_file());

    // Override a Project-scoped key and try a HostOnly key.
    std::fs::write(
        proj.join("spid3r.ini"),
        "[runtime]\ntimezone = Asia/Dhaka\n[packages]\nallow_insecure_git = true\n",
    )
    .unwrap();

    let info_out = bin()
        .args(["control", "--op", "ini_info", "--params", "{}"])
        .current_dir(&proj)
        .env("SPID3R_CONFIG_DIR", &sb.config_dir)
        .env("SPID3R_STATE_DIR", &sb.state_dir)
        .env_remove("SPID3R_INI")
        .output()
        .unwrap();
    assert!(info_out.status.success());
    let info_s = String::from_utf8_lossy(&info_out.stdout);
    assert!(
        info_s.contains("\"project_active\":") && info_s.contains("spid3r.ini"),
        "{info_s}"
    );

    let list_out = bin()
        .args(["control", "--op", "config_list", "--params", "{}"])
        .current_dir(&proj)
        .env("SPID3R_CONFIG_DIR", &sb.config_dir)
        .env("SPID3R_STATE_DIR", &sb.state_dir)
        .env_remove("SPID3R_INI")
        .env_remove("SPID3R_RUNTIME_TIMEZONE")
        .output()
        .unwrap();
    assert!(list_out.status.success());
    let list_s = String::from_utf8_lossy(&list_out.stdout);
    assert!(
        list_s.contains("\"key\":\"runtime.timezone\"")
            && list_s.contains("\"project_overridden\":true"),
        "expected project_overridden:true on runtime.timezone: {list_s}"
    );

    let val_out = bin()
        .args(["control", "--op", "config_validate", "--params", "{}"])
        .current_dir(&proj)
        .env("SPID3R_CONFIG_DIR", &sb.config_dir)
        .env("SPID3R_STATE_DIR", &sb.state_dir)
        .env_remove("SPID3R_INI")
        .output()
        .unwrap();
    assert!(val_out.status.success());
    let val_s = String::from_utf8_lossy(&val_out.stdout);
    assert!(
        val_s.contains("host-only key") && val_s.contains("packages.allow_insecure_git"),
        "expected host-only warning in advisories: {val_s}"
    );
}
