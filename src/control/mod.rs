//! `spid3r control` — the local runtime control surface.
//!
//! One subcommand that ties local runtime administration together:
//!
//! - `spid3r control [status]`  dashboard: version, resolved `spid3r.ini`,
//!   state dir, and INI validation
//! - `spid3r control safety`  capability switches (`security.deny_*`)
//! - `spid3r control config`  read/write/reset/reload/validate `spid3r.ini`
//! - `spid3r control ini [--init] [--force]`  show or write the default `spid3r.ini`
//! - `spid3r control logs [N]`  tail the diagnostic log
//!
//! The CLI and the `spid3r-control` desktop panel (see [`ops`]) call the same
//! operation layer, so the two surfaces always agree on every control action.

pub mod lang;
pub mod ops;

// The desktop panel shares this module so it can reach `ops` via `super`.
// Compiled only when wry/tao are available (the `gui` feature).
#[cfg(feature = "gui")]
pub mod panel;

/// `spid3r control [status|safety|ini|config|logs]`
pub fn cmd_control(args: &[String]) -> i32 {
    // Raw op passthrough: `spid3r control --op NAME --params '{...}'`. Same
    // operations the panel's IPC surface uses — this is what the UI test
    // harness drives, so the browser page and the CLI are provably exercising
    // identical code. Not documented in --help: it is a test/dev hook.
    if args.first().map(String::as_str) == Some("--op") {
        let op = args.get(1).cloned().unwrap_or_default();
        // `--params` is a flag; the JSON is the argument AFTER it. Position
        // lookup (not a fixed index) so flag order does not matter — getting
        // this wrong silently fed "--params" itself as the params object.
        let params = args
            .iter()
            .position(|a| a == "--params")
            .and_then(|i| args.get(i + 1))
            .cloned()
            .unwrap_or_else(|| "{}".to_string());
        return match ops::dispatch(&op, &params) {
            Ok(json) => {
                println!("{}", json);
                0
            }
            Err(e) => {
                eprintln!("error[control]: {}", e);
                1
            }
        };
    }
    let sub = args.first().map(String::as_str).unwrap_or("status");
    match sub {
        "status" | "dashboard" => print_status(),
        "panel" | "gui" => cmd_panel(),
        "safety" => {
            if args
                .get(1)
                .is_some_and(|a| a == "--help" || a == "-h" || a == "help")
            {
                println!("USAGE:\n    spid3r control safety    Show capability switches (deny_*)");
                0
            } else {
                print_safety()
            }
        }
        "ini" => cmd_ini(&args[1.min(args.len())..]),
        "config" => cmd_config(&args[1.min(args.len())..]),
        "logs" => cmd_logs(&args[1.min(args.len())..]),
        "--help" | "help" | "-h" => {
            print!(
                "USAGE:\n    \
                 spid3r control [status]        Machine-wide runtime dashboard\n    \
                 spid3r control panel           Open the Spid3r Control Panel GUI\n    \
                 spid3r control safety          Capability switches (deny_*)\n    \
                 spid3r control config set KEY VALUE | get KEY | reset KEY | reset-all [SEC] | reload | validate | list\n    \
                 spid3r control ini [--init] [--force]\n    \
                 spid3r control logs [--errors|--rotated] [N] | rotate | clear [--errors|--main|--all]\n"
            );
            0
        }
        other => {
            eprintln!(
                "error[control]: unknown subcommand '{}' (try: spid3r control help)",
                other
            );
            2
        }
    }
}

fn cmd_panel() -> i32 {
    if !ops::has_graphical_display() {
        eprintln!(
            "error[control]: no graphical display detected (DISPLAY / WAYLAND_DISPLAY unset); manage spid3r.ini headlessly with 'spid3r control status|safety|config|ini|logs' or 'spid3r -c <path>'"
        );
        return 1;
    }
    #[cfg(feature = "gui")]
    {
        match panel::run() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("error[control]: {}", e);
                1
            }
        }
    }
    #[cfg(not(feature = "gui"))]
    {
        if let Some(exe) = lang::find_control_exe() {
            let mut c = std::process::Command::new(&exe);
            c.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            match c.spawn() {
                Ok(_) => {
                    println!("opened {}", exe.display());
                    0
                }
                Err(e) => {
                    eprintln!("error[control]: cannot launch {}: {}", exe.display(), e);
                    1
                }
            }
        } else {
            eprintln!(
                "error[control]: desktop panel requires the 'gui' feature (or spid3r-control on PATH)"
            );
            1
        }
    }
}

fn print_safety() -> i32 {
    match ops::dispatch("safety_overview", "{}") {
        Ok(json) => {
            let open = ops::field(&json, "open").unwrap_or_default();
            let total = ops::field(&json, "total").unwrap_or_default();
            println!(
                "capabilities open: {} of {} (restricted is the safe state)\n",
                open, total
            );
            if let Some(items) = ops::field(&json, "items") {
                for row in items.lines() {
                    let parts: Vec<&str> = row.splitn(5, '|').collect();
                    if parts.len() != 5 {
                        continue;
                    }
                    let (key, state, label, consequence, value) =
                        (parts[0], parts[1], parts[2], parts[3], parts[4]);
                    println!(
                        "[{}] {} ({})\n    {}: {} = {}\n",
                        if state == "open" { "OPEN " } else { "SAFE " },
                        label,
                        consequence,
                        key,
                        value,
                        if state == "open" {
                            "open"
                        } else {
                            "restricted"
                        },
                    );
                }
            }
            0
        }
        Err(e) => {
            eprintln!("error[control]: {}", e);
            1
        }
    }
}

fn print_status() -> i32 {
    match ops::dispatch("status", "{}") {
        Ok(json) => {
            println!("{}", ops::render_status_text(&json));
            0
        }
        Err(e) => {
            eprintln!("error[control]: {}", e);
            1
        }
    }
}

fn cmd_ini(args: &[String]) -> i32 {
    if args
        .iter()
        .any(|a| a == "--help" || a == "-h" || a == "help")
    {
        println!(
            "USAGE:\n    spid3r control ini [--init [--project] [--force]]\n\nShow spid3r.ini search order or initialize the default host or project config file."
        );
        return 0;
    }
    let init = args.iter().any(|a| a == "--init");
    let force = args.iter().any(|a| a == "--force");
    let project = args.iter().any(|a| a == "--project");
    if !init {
        match ops::dispatch("ini_info", "{}") {
            Ok(json) => {
                println!("{}", ops::render_ini_info_text(&json));
                0
            }
            Err(e) => {
                eprintln!("error[control]: {}", e);
                1
            }
        }
    } else {
        let params = format!("{{\"force\":{},\"project\":{}}}", force, project);
        match ops::dispatch("ini_init", &params) {
            Ok(json) => {
                println!("{}", ops::field(&json, "message").unwrap_or_default());
                0
            }
            Err(e) => {
                eprintln!("error[control]: {}", e);
                1
            }
        }
    }
}

/// `spid3r control config set|get|reset|validate|list` — the panel's config
/// editing surface on the CLI, including the ini bootstrap (`set`/`reset`
/// create a per-user spid3r.ini when none exists, instead of silently
/// targeting the install directory).
fn cmd_config(args: &[String]) -> i32 {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest = &args[1.min(args.len())..];
    let result = match sub {
        "set" => match (rest.first(), rest.get(1)) {
            (Some(key), Some(value)) => ops::dispatch(
                "config_set",
                &format!(
                    "{{\"key\":{},\"value\":{}}}",
                    ops::jstr(key),
                    ops::jstr(value)
                ),
            ),
            _ => return usage_err("control config set needs KEY and VALUE"),
        },
        "get" => match rest.first() {
            Some(key) => ops::dispatch("config_get", &format!("{{\"key\":{}}}", ops::jstr(key))),
            None => return usage_err("control config get needs KEY"),
        },
        "reset" => match rest.first() {
            Some(key) => ops::dispatch("config_reset", &format!("{{\"key\":{}}}", ops::jstr(key))),
            None => return usage_err("control config reset needs KEY"),
        },
        "reset-all" => {
            let sec = rest.first().map(String::as_str).unwrap_or("");
            ops::dispatch(
                "config_reset_all",
                &format!("{{\"section\":{}}}", ops::jstr(sec)),
            )
        }
        "reload" => ops::dispatch("config_reload", "{}"),
        "validate" => ops::dispatch("config_validate", "{}"),
        "list" => ops::dispatch("config_list", "{}"),
        "--help" | "help" | "-h" => {
            print!(
                "USAGE:\n    \
                 spid3r control config set KEY VALUE\n    \
                 spid3r control config get KEY\n    \
                 spid3r control config reset KEY        Restore the schema default\n    \
                 spid3r control config reset-all [SEC]  Restore all defaults (or one section)\n    \
                 spid3r control config reload           Reload spid3r.ini live\n    \
                 spid3r control config validate\n    \
                 spid3r control config list\n"
            );
            return 0;
        }
        other => return usage_err(&format!("unknown config subcommand '{}'", other)),
    };
    match result {
        Ok(json) => match sub {
            "get" => {
                println!(
                    "{} = {}",
                    ops::field(&json, "key").unwrap_or_default(),
                    ops::field(&json, "value").unwrap_or_default()
                );
                0
            }
            "list" => {
                let cfg = crate::config::snapshot();
                for k in crate::config::schema::KEYS {
                    let dotted = k.dotted();
                    let val = cfg.get(&dotted).unwrap_or(k.default);
                    let kind_name = match k.kind {
                        crate::config::schema::ConfigValue::Bool => "Bool",
                        crate::config::schema::ConfigValue::Int => "Int",
                        crate::config::schema::ConfigValue::Str => "Str",
                        crate::config::schema::ConfigValue::List => "List",
                        crate::config::schema::ConfigValue::Enum(_) => "Enum",
                    };
                    println!("{:<28} {:<6} {}", dotted, kind_name, val);
                }
                0
            }
            "validate" => {
                let errors = ops::field(&json, "errors").unwrap_or_default();
                if ops::field(&json, "valid").as_deref() == Some("false") {
                    eprintln!("{}", errors);
                    1
                } else {
                    println!("configuration valid");
                    0
                }
            }
            _ => {
                println!("{}", ops::field(&json, "message").unwrap_or_default());
                0
            }
        },
        Err(e) => {
            eprintln!("error[control]: {}", e);
            1
        }
    }
}

fn usage_err(msg: &str) -> i32 {
    eprintln!("error[control]: {}", msg);
    2
}

fn cmd_logs(args: &[String]) -> i32 {
    if args
        .iter()
        .any(|a| a == "--help" || a == "-h" || a == "help")
    {
        println!(
            "USAGE:\n    spid3r control logs [--errors|--rotated] [N]\n    spid3r control logs rotate\n    spid3r control logs clear [--errors|--main|--all]"
        );
        return 0;
    }
    if args.first().map(String::as_str) == Some("rotate") {
        if args.len() > 1 {
            return usage_err("logs rotate takes no arguments");
        }
        return match ops::dispatch("logs_rotate", "{}") {
            Ok(json) => {
                println!("{}", ops::field(&json, "message").unwrap_or_default());
                0
            }
            Err(e) => {
                eprintln!("error[control]: {}", e);
                1
            }
        };
    }
    if args.first().map(String::as_str) == Some("clear") {
        let mut source = "all";
        for a in &args[1..] {
            match a.as_str() {
                "--errors" => source = "errors",
                "--main" => source = "main",
                "--all" => source = "all",
                other => return usage_err(&format!("unknown logs clear option '{}'", other)),
            }
        }
        let params = format!("{{\"source\":{}}}", ops::jstr(source));
        return match ops::dispatch("logs_clear", &params) {
            Ok(json) => {
                let p = ops::field(&json, "path").unwrap_or_default();
                if p.is_empty() {
                    println!("cleared");
                } else {
                    println!("cleared {}", p);
                }
                0
            }
            Err(e) => {
                eprintln!("error[control]: {}", e);
                1
            }
        };
    }

    let mut source = "main";
    let mut n: usize = 50;
    let mut saw_n = false;
    for a in args {
        match a.as_str() {
            "--errors" => source = "errors",
            "--rotated" => source = "rotated",
            other => {
                if !saw_n {
                    if let Ok(parsed) = other.parse::<usize>() {
                        n = parsed;
                        saw_n = true;
                        continue;
                    }
                }
                return usage_err(&format!(
                    "unknown logs argument '{}' (usage: spid3r control logs [--errors|--rotated] [N] | rotate | clear [--errors|--main|--all])",
                    other
                ));
            }
        }
    }
    let params = format!("{{\"n\":\"{}\",\"source\":{}}}", n, ops::jstr(source));
    match ops::dispatch("logs_tail", &params) {
        Ok(json) => {
            if let Some(p) = ops::field(&json, "path") {
                if !p.is_empty() {
                    println!("# {}", p);
                }
            }
            if let Some(text) = ops::field(&json, "text") {
                for line in text.lines() {
                    println!("{}", line);
                }
            }
            0
        }
        Err(e) => {
            eprintln!("error[control]: {}", e);
            1
        }
    }
}
