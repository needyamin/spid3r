//! GUI layer (Phase 6 of the plan): run a Spid3r program inside a desktop
//! window with an embedded webview.
//!
//! The model is deliberately small:
//!
//! 1. `spid3r gui prog.matrix` runs the program on the tree interpreter
//!    **first**. The program builds the UI: it registers event handlers with
//!    `gui_on` and queues initial JavaScript with `gui_eval` / `gui_set_html`.
//! 2. A `tao` window opens with a `wry` webview showing a page (built-in by
//!    default, or `--html page.html`).
//! 3. When the page is up it receives a `ready` event; the program's queued
//!    JavaScript is then evaluated in order.
//! 4. The page talks back through `window.spid3r.emit(event, payload)`. The
//!    window's event loop dispatches each event to the registered handler as
//!    `handler(event, payload)` and evaluates any JavaScript it queues.
//!
//! `--dry-run` performs the whole flow without a window: queued JavaScript is
//! printed (`js: …`) instead of evaluated. That is what the integration tests
//! assert against — a real window cannot be driven headlessly.
//!
//! Two engines can drive a GUI program. The tree interpreter runs `.matrix`
//! source and is the most feature-complete engine (`spawn`, `import` and
//! friends behave exactly as they do under `run`). The VM runs compiled
//! `.matrixc` bytecode, which is what `build --bytecode` ships so the
//! executable carries no source. Select it with `--engine vm`, or implicitly by
//! passing a `.matrixc` file or embedding one in a payload.

pub mod bridge;
pub mod icon;
pub mod window;
pub use window::PageSource;
pub use window::WindowOptions;
pub use window::DEFAULT_PAGE;

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use crate::ast::Program;
use crate::diagnostics::{Diagnostic, Phase};
use crate::environment::{self, Env};
use crate::interpreter::Interp;
use crate::modules;
use crate::parser;
use crate::semantic;
use crate::value::{NativeCtx, NativeFn, Value};

fn usage(msg: impl Into<String>) -> Diagnostic {
    Diagnostic::new(Phase::Usage, format!("usage error: {}", msg.into()))
}

fn gui_error(msg: impl Into<String>) -> Diagnostic {
    Diagnostic::new(Phase::Runtime, msg.into())
}

fn parse_positive_dim(flag: &str, raw: &str) -> Result<f64, Diagnostic> {
    let v: f64 = raw
        .parse()
        .map_err(|_| usage(format!("{} expects a positive number, got '{}'", flag, raw)))?;
    if !v.is_finite() || v <= 0.0 || v > 16384.0 {
        return Err(usage(format!(
            "{} must be between 1 and 16384, got '{}'",
            flag, raw
        )));
    }
    Ok(v)
}

fn parse_size_pair(flag: &str, raw: &str) -> Result<(f64, f64), Diagnostic> {
    let Some((w_s, h_s)) = raw.split_once('x').or_else(|| raw.split_once('X')) else {
        return Err(usage(format!(
            "{} expects WxH (e.g. 800x600), got '{}'",
            flag, raw
        )));
    };
    Ok((
        parse_positive_dim(flag, w_s.trim())?,
        parse_positive_dim(flag, h_s.trim())?,
    ))
}

fn parse_theme_str(raw: &str) -> Result<bridge::WindowTheme, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "light" => Ok(bridge::WindowTheme::Light),
        "dark" => Ok(bridge::WindowTheme::Dark),
        "system" | "auto" | "" => Ok(bridge::WindowTheme::System),
        other => Err(format!(
            "theme expects 'light', 'dark', or 'system', got '{}'",
            other
        )),
    }
}

/// `spid3r gui file.matrix [--html page.html] [--dry-run] ...`
pub fn cmd_gui(args: &[String]) -> Result<i32, Diagnostic> {
    let mut file: Option<String> = None;
    let mut html: Option<String> = None;
    let mut payload: Option<String> = None;
    let mut entry: Option<String> = None;
    let mut dry_run = false;
    let mut persist = false;
    let mut engine_vm = false;
    let mut sandbox = false;
    let mut budget: Option<u64> = None;
    let mut max_steps: Option<u64> = None;
    let mut max_call_depth: Option<usize> = None;
    let mut win_opts = WindowOptions::default();
    // Everything after the program file: what the program sees in `args()`.
    // Flags and their values are consumed below and never leak into it — a GUI
    // program used to see `["--html", "page.html"]` as its own arguments.
    let mut script_args: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                // One source of truth: `cli::subcommand_help` owns the text and
                // `dispatch` prints it too, so a direct call to this function
                // cannot drift from `spid3r gui --help`.
                if let Some(help) = crate::cli::subcommand_help("gui") {
                    println!("{}", help);
                }
                return Ok(0);
            }
            "--engine" => {
                i += 1;
                match args.get(i).map(|s| s.as_str()) {
                    Some("vm") => engine_vm = true,
                    Some("tree") => engine_vm = false,
                    Some(other) => {
                        return Err(usage(format!(
                            "--engine expects 'tree' or 'vm', got '{}'",
                            other
                        )))
                    }
                    None => return Err(usage("--engine needs 'tree' or 'vm'")),
                }
            }
            "--html" => {
                i += 1;
                html = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| usage("--html needs a path"))?,
                );
            }
            "--icon" => {
                i += 1;
                let p = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| usage("--icon needs a path (.ico or .png)"))?;
                win_opts.icon = Some(p);
            }
            "--width" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| usage("--width needs a pixel value"))?;
                win_opts.width = parse_positive_dim("--width", raw)?;
            }
            "--height" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| usage("--height needs a pixel value"))?;
                win_opts.height = parse_positive_dim("--height", raw)?;
            }
            "--min-size" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| usage("--min-size needs WxH (e.g. 800x600)"))?;
                win_opts.min_size = Some(parse_size_pair("--min-size", raw)?);
            }
            "--maximized" => win_opts.maximized = true,
            "--fullscreen" => win_opts.fullscreen = true,
            "--theme" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| usage("--theme needs 'light', 'dark', or 'system'"))?;
                win_opts.theme = Some(parse_theme_str(raw).map_err(usage)?);
            }
            "--bg-color" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| usage("--bg-color needs a hex color (e.g. #1e1e1e)"))?;
                win_opts.bg_color = Some(bridge::parse_hex_color(raw).map_err(usage)?);
            }
            "--devtools" => win_opts.devtools = true,
            "--clipboard" => win_opts.clipboard = true,
            "--no-clipboard" => win_opts.clipboard = false,
            "--media-capture" => win_opts.media_capture = true,
            "--no-media-capture" => win_opts.media_capture = false,
            "--zoom" => win_opts.zoom = true,
            "--dry-run" => dry_run = true,
            "--persist" => persist = true,
            "--sandbox" => sandbox = true,
            "--budget" => {
                i += 1;
                match args.get(i) {
                    Some(v) => match v.parse::<u64>() {
                        Ok(n) => budget = Some(n),
                        Err(_) => {
                            return Err(usage(format!(
                                "--budget expects a non-negative step count, got '{}'",
                                v
                            )))
                        }
                    },
                    None => return Err(usage("--budget needs a step count")),
                }
            }
            a if a.starts_with("--budget=") => {
                let v = a.strip_prefix("--budget=").unwrap();
                match v.parse::<u64>() {
                    Ok(n) => budget = Some(n),
                    Err(_) => {
                        return Err(usage(format!(
                            "--budget expects a non-negative step count, got '{}'",
                            v
                        )))
                    }
                }
            }
            "--max-steps" => {
                i += 1;
                match args.get(i) {
                    Some(v) => match v.parse::<u64>() {
                        Ok(n) => max_steps = Some(n),
                        Err(_) => {
                            return Err(usage(format!(
                                "--max-steps expects a non-negative step count, got '{}'",
                                v
                            )))
                        }
                    },
                    None => return Err(usage("--max-steps needs a step count")),
                }
            }
            a if a.starts_with("--max-steps=") => {
                let v = a.strip_prefix("--max-steps=").unwrap();
                match v.parse::<u64>() {
                    Ok(n) => max_steps = Some(n),
                    Err(_) => {
                        return Err(usage(format!(
                            "--max-steps expects a non-negative step count, got '{}'",
                            v
                        )))
                    }
                }
            }
            "--max-call-depth" => {
                i += 1;
                match args.get(i) {
                    Some(v) => match v.parse::<usize>() {
                        Ok(n) if n >= 1 => max_call_depth = Some(n),
                        Ok(_) => return Err(usage("--max-call-depth must be at least 1")),
                        Err(_) => {
                            return Err(usage(format!(
                                "--max-call-depth expects a depth, got '{}'",
                                v
                            )))
                        }
                    },
                    None => return Err(usage("--max-call-depth needs a depth")),
                }
            }
            a if a.starts_with("--max-call-depth=") => {
                let v = a.strip_prefix("--max-call-depth=").unwrap();
                match v.parse::<usize>() {
                    Ok(n) if n >= 1 => max_call_depth = Some(n),
                    Ok(_) => return Err(usage("--max-call-depth must be at least 1")),
                    Err(_) => {
                        return Err(usage(format!(
                            "--max-call-depth expects a depth, got '{}'",
                            v
                        )))
                    }
                }
            }
            "--payload" => {
                i += 1;
                payload = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| usage("--payload needs an executable path"))?,
                );
            }
            "--entry" => {
                i += 1;
                entry = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| usage("--entry needs an embedded program name"))?,
                );
            }
            other if other.starts_with('-') => {
                return Err(usage(format!("unknown option '{}'", other)));
            }
            other => {
                if payload.is_some() || file.is_some() {
                    // Positional arguments after the program belong to the
                    // program, exactly as they do for `spid3r run`. With
                    // `--payload` there is no file slot to fill at all: the
                    // payload already carries the program, so the first
                    // positional is already a program argument.
                    script_args.push(other.to_string());
                } else {
                    file = Some(other.to_string());
                }
            }
        }
        i += 1;
    }
    if sandbox {
        win_opts.media_capture = false;
    }
    if payload.is_some() && file.is_some() {
        return Err(usage(
            "--payload and a source file are mutually exclusive: the payload \
             already carries the program",
        ));
    }
    if entry.is_some() && payload.is_none() {
        return Err(usage("--entry can only be used with --payload"));
    }
    let loaded = match (&payload, &file) {
        (Some(exe), _) => load_packaged(exe, html.as_deref(), entry.as_deref())?,
        (None, Some(f)) => {
            let path = Path::new(f);
            if !path.is_file() {
                return Err(usage(format!("'{}' is not a file", f)));
            }
            let page = match html.as_deref() {
                Some(h) => PageSource::File(h.to_string()),
                None => PageSource::Builtin,
            };
            let file_id: Arc<str> = Arc::from(f.as_str());
            let display = f.clone();
            if path.extension().and_then(|x| x.to_str()) == Some("matrixc") {
                let bytes = std::fs::read(path)
                    .map_err(|e| usage(format!("cannot read '{}': {}", f, e)))?;
                Loaded {
                    source: None,
                    bytecode: Some(bytes),
                    file_id,
                    display,
                    page,
                    meta: None,
                }
            } else {
                let src = std::fs::read_to_string(path)
                    .map_err(|e| usage(format!("cannot read '{}': {}", f, e)))?;
                Loaded {
                    source: Some(src),
                    bytecode: None,
                    file_id,
                    display,
                    page,
                    meta: None,
                }
            }
        }
        (None, None) => return Err(usage("gui needs a source file: spid3r gui file.matrix")),
    };

    // Apply embedded `app_meta.json` defaults from single-file payloads before
    // Phase 1 runs, so the script's own `gui_*` calls still take precedence.
    let mut app_id_override: Option<String> = None;
    if let Some(meta) = &loaded.meta {
        if let Some(w) = meta.width {
            win_opts.width = w;
        }
        if let Some(h) = meta.height {
            win_opts.height = h;
        }
        if let (Some(mw), Some(mh)) = (meta.min_width, meta.min_height) {
            win_opts.min_size = Some((mw, mh));
        }
        if let Some(r) = meta.resizable {
            win_opts.resizable = r;
        }
        if let Some(d) = meta.decorations {
            win_opts.decorations = d;
        }
        if let Some(t) = meta.theme {
            win_opts.theme = Some(t);
        }
        if let Some(ref ic) = meta.icon_entry {
            if win_opts.icon.is_none() {
                win_opts.icon = Some(ic.clone());
            }
        }
        if let Some(p) = meta.persist {
            if p {
                persist = true;
            }
        }
        if let Some(ref id) = meta.identifier {
            app_id_override = Some(id.clone());
        }
    }

    if budget.is_some() && max_steps.is_some() {
        return Err(usage("specify only one of --budget and --max-steps"));
    }
    let mut budget = budget.or(max_steps);

    crate::stdlib::set_script_args(script_args);

    // `--dry-run` replays the GUI bridge headlessly without opening a window.
    // Arm the stdlib sandbox automatically in dry-run mode (as well as when
    // `--sandbox` is passed explicitly) so evaluating a program in dry-run
    // cannot write files, spawn processes, hit the network, or mutate env vars.
    if sandbox || dry_run {
        crate::stdlib::arm_sandbox();
    }
    let cfg = crate::config::snapshot();
    let run_limits = crate::budget::run_limits(&cfg);
    if budget.is_none() {
        budget = crate::budget::configured_max_steps(&cfg);
    }
    if max_call_depth.is_none() {
        max_call_depth = crate::budget::configured_max_call_depth(&cfg);
    }

    bridge::reset();
    bridge::set_mode(dry_run, sandbox);
    if let Some(ref meta) = loaded.meta {
        if let Some(ref title) = meta.title {
            bridge::set_title(title);
        }
    }
    let dirs = modules::default_module_dirs();

    // Bytecode wins when both are present: it is what the build embedded on
    // purpose, and running it is the entire point of shipping `.matrixc`.
    let (runtime, code) = if let Some(bytes) = loaded.bytecode {
        let func = crate::vm::bytecode::deserialize_vmfunc(&bytes).map_err(|e| {
            gui_error(format!(
                "cannot load bytecode from '{}': {}",
                loaded.display, e
            ))
        })?;
        let mut vm = crate::vm::Vm::new(loaded.file_id.clone(), dirs);
        vm.set_defer_task_drain(true);
        vm.set_budget(budget.map(crate::budget::Budget::new));
        if let Some(n) = max_call_depth {
            vm.set_max_call_depth(n);
        }
        vm.set_wall_clock(run_limits.0.clone());
        vm.set_mem_limit(run_limits.1.clone());
        install_vm(&mut vm);
        // Phase 1: the program builds the UI. Handlers are registered and the
        // initial JavaScript is queued; nothing touches the window yet.
        let code = vm.run_compiled(Arc::new(func))?;
        (Runtime::Vm(Rc::new(RefCell::new(vm))), code)
    } else {
        let src = loaded
            .source
            .ok_or_else(|| gui_error("no program to run"))?;
        // Run parse + semantic check (+ tree-interp Phase 1) on a big-stack
        // worker thread so deep AST recursion cannot overflow a 1 MiB main
        // stack, then join back to the OS main thread BEFORE `window::open()`
        // creates `tao::EventLoop` (mandatory on macOS AppKit and Linux GTK).
        fn gui_parse_check(
            src: &str,
            file_id: Arc<str>,
            display: &str,
        ) -> Result<Program, Diagnostic> {
            let program: Program = parser::parse_file(src, file_id)?;
            let has_main = program
                .stmts
                .iter()
                .any(|s| matches!(s, crate::ast::Stmt::Fn(f) if f.name.as_deref() == Some("main")));
            if !has_main {
                return Err(Diagnostic::new(
                    Phase::Semantic,
                    "a GUI program needs fn main()",
                ));
            }
            let warnings = semantic::check_file_with_warnings(&program, true, display)?;
            for w in &warnings {
                if w.message.contains("explicit call to 'main'") {
                    eprintln!("{}", w.render());
                }
            }
            Ok(program)
        }
        fn gui_run_tree(
            src: &str,
            fid: Arc<str>,
            disp: &str,
            dirs: Vec<std::path::PathBuf>,
            budget: Option<u64>,
            max_call_depth: Option<usize>,
            run_limits: (
                Option<crate::budget::WallClock>,
                Option<crate::budget::MemLimit>,
            ),
        ) -> Result<(Arc<Interp>, i32), Diagnostic> {
            let program = gui_parse_check(src, fid.clone(), disp)?;
            let mut interp = Interp::new(fid, dirs);
            interp.set_defer_task_drain(true);
            interp.set_budget(budget.map(crate::budget::Budget::new));
            if let Some(n) = max_call_depth {
                interp.set_max_call_depth(n);
            }
            interp.set_wall_clock(run_limits.0);
            interp.set_mem_limit(run_limits.1);
            let interp = Arc::new(interp);
            let policy_defs = gui_policy_defs();
            interp.install_extra_natives(&policy_defs);
            let code = interp.run_program(&program)?;
            Ok((interp, code))
        }
        if engine_vm {
            let src_c = src.clone();
            let fid_c = loaded.file_id.clone();
            let disp_c = loaded.display.clone();
            let program = match std::thread::Builder::new()
                .name("spid3r-gui-check".to_string())
                .stack_size(512 * 1024 * 1024)
                .spawn(move || gui_parse_check(&src_c, fid_c, &disp_c))
            {
                Ok(h) => match h.join() {
                    Ok(res) => res?,
                    Err(p) => std::panic::resume_unwind(p),
                },
                Err(_) => gui_parse_check(&src, loaded.file_id.clone(), &loaded.display)?,
            };
            let mut vm = crate::vm::Vm::new(loaded.file_id.clone(), dirs);
            vm.set_defer_task_drain(true);
            vm.set_budget(budget.map(crate::budget::Budget::new));
            if let Some(n) = max_call_depth {
                vm.set_max_call_depth(n);
            }
            vm.set_wall_clock(run_limits.0.clone());
            vm.set_mem_limit(run_limits.1.clone());
            install_vm(&mut vm);
            let code = vm.run_program(&program)?;
            (Runtime::Vm(Rc::new(RefCell::new(vm))), code)
        } else {
            let src_c = src.clone();
            let fid_c = loaded.file_id.clone();
            let disp_c = loaded.display.clone();
            let dirs_c = dirs.clone();
            let limits_c = run_limits.clone();
            let (interp, code) = match std::thread::Builder::new()
                .name("spid3r-gui-init".to_string())
                .stack_size(512 * 1024 * 1024)
                .spawn(move || {
                    gui_run_tree(
                        &src_c,
                        fid_c,
                        &disp_c,
                        dirs_c,
                        budget,
                        max_call_depth,
                        limits_c,
                    )
                }) {
                Ok(h) => match h.join() {
                    Ok(res) => res?,
                    Err(p) => std::panic::resume_unwind(p),
                },
                Err(_) => gui_run_tree(
                    &src,
                    loaded.file_id.clone(),
                    &loaded.display,
                    dirs,
                    budget,
                    max_call_depth,
                    run_limits,
                )?,
            };
            (Runtime::Tree(interp), code)
        }
    };

    // Phase 2: show it on the OS main thread. `--dry-run` prints the queued
    // JavaScript instead of opening a window (what the test suite uses).
    if dry_run {
        window::dry_run(&runtime);
        crate::sched::join_tasks_at_exit();
    } else {
        // A packaged app keeps its assets in memory; letting the webview cache
        // them to disk would put the UI source back on the filesystem.
        let ephemeral = payload.is_some() && !persist;
        let app_id =
            app_id_override.unwrap_or_else(|| app_identity(payload.as_deref().or(file.as_deref())));
        window::open(runtime, loaded.page, ephemeral, &app_id, win_opts).map_err(gui_error)?;
    }
    Ok(code)
}

/// Short, stable id for the app this process is running, used to key its
/// WebView2 profile.
///
/// Two packaged apps must not share a profile: under `--persist` the webview
/// keeps `localStorage`, and one origin for every app would let app A read
/// what app B stored. The identity is therefore the executable that carries
/// the program (`--payload`) or the program file itself, canonicalised so
/// `./App.exe` and `App.exe` land on the same profile. The hash keeps the
/// folder name short and free of the path's illegal-for-a-filename characters.
fn app_identity(target: Option<&str>) -> String {
    let raw = target.unwrap_or("spid3r");
    let resolved = std::fs::canonicalize(raw)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| raw.to_string());
    let hex = crate::pkg::sha256_hex(resolved.as_bytes());
    hex[..16].to_string()
}

/// Optional default window/profile metadata embedded as `app_meta.json` by
/// `spid3r bundle --target desktop --single-file` (from `spider.toml` `[app]`).
#[derive(Clone, Debug, Default)]
struct PayloadAppMeta {
    title: Option<String>,
    identifier: Option<String>,
    width: Option<f64>,
    height: Option<f64>,
    min_width: Option<f64>,
    min_height: Option<f64>,
    resizable: Option<bool>,
    decorations: Option<bool>,
    theme: Option<bridge::WindowTheme>,
    icon_entry: Option<String>,
    persist: Option<bool>,
}

fn parse_payload_app_meta(raw: &[u8]) -> Option<PayloadAppMeta> {
    let text = std::str::from_utf8(raw).ok()?;
    let val = crate::stdlib::json_parse_text(text).ok()?;
    let Value::Map(map) = val else {
        return None;
    };
    let guard = crate::value::lock_ref(&map);
    let get = |k: &str| -> Option<&Value> { guard.get_str(k) };
    let get_str = |k: &str| -> Option<String> {
        match get(k)? {
            Value::Str(s) if !s.trim().is_empty() => Some(s.to_string()),
            _ => None,
        }
    };
    let get_f64 = |k: &str| -> Option<f64> {
        match get(k)? {
            Value::Int(i) if *i > 0 && *i <= 16384 => Some(*i as f64),
            Value::Float(f) if f.is_finite() && *f > 0.0 && *f <= 16384.0 => Some(*f),
            _ => None,
        }
    };
    let get_bool = |k: &str| -> Option<bool> {
        match get(k)? {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    };
    let title = get_str("product_name").or_else(|| get_str("title"));
    let identifier = get_str("identifier");
    let theme = get_str("theme").and_then(|s| parse_theme_str(&s).ok());
    Some(PayloadAppMeta {
        title,
        identifier,
        width: get_f64("width"),
        height: get_f64("height"),
        min_width: get_f64("min_width"),
        min_height: get_f64("min_height"),
        resizable: get_bool("resizable"),
        decorations: get_bool("decorations"),
        theme,
        icon_entry: get_str("icon_entry"),
        persist: get_bool("persist"),
    })
}

/// What `gui` found to run: source text, bytecode, or neither, plus the page.
struct Loaded {
    source: Option<String>,
    bytecode: Option<Vec<u8>>,
    file_id: Arc<str>,
    display: String,
    page: PageSource,
    meta: Option<PayloadAppMeta>,
}

/// Resolve the program and page for `gui --payload <exe>`.
///
/// Prefers the payload embedded by `spid3r build --embed`. Falls back to the
/// folder layout beside the executable (a `.matrix` plus `ui/index.html`), so
/// a launcher built without `--embed` still runs while it is developed.
fn load_packaged(exe: &str, html: Option<&str>, entry: Option<&str>) -> Result<Loaded, Diagnostic> {
    let exe_path = Path::new(exe);
    if !exe_path.is_file() {
        return Err(usage(format!("--payload '{}': no such file", exe)));
    }

    // The runtime copy in a `--bundle-runtime` payload is ~10 MB that the GUI
    // never serves; parse it but do not copy it into the page's file map.
    let entries = crate::native::payload::read_filtered(exe_path, |name| {
        name != crate::native::payload::RUNTIME_ENTRY
    })
    .map_err(gui_error)?;
    if let Some(entries) = entries {
        let mut files = std::collections::HashMap::new();
        for (name, data) in entries {
            files.insert(name, data);
        }
        // LB-10: honor explicit `--entry <name>`, prefer `main.*`, and refuse
        // to guess alphabetically when multiple candidate programs are embedded.
        let (bytecode_name, source_name) = select_payload_program(exe, &files, entry)?;
        // Read the program before `files` moves into the page source.
        let bytecode = bytecode_name.as_ref().map(|n| files[n].clone());
        let source = match (&bytecode, &source_name) {
            // A payload that has bytecode does not need its source, and a build
            // that embeds only bytecode has none to read.
            (Some(_), _) => None,
            (None, Some(n)) => Some(
                std::str::from_utf8(&files[n])
                    .map_err(|_| gui_error(format!("embedded program '{}' is not valid UTF-8", n)))?
                    .to_string(),
            ),
            (None, None) => None,
        };
        // Read optional `app_meta.json` before `files` moves into the page source.
        let meta = files
            .get("app_meta.json")
            .and_then(|bytes| parse_payload_app_meta(bytes));
        // `--html` names an entry inside the payload. A file on disk is NOT
        // accepted here: the payload is what the app ships, and a page picked
        // up from wherever the process happens to run is not that app's UI —
        // it is a page the runtime cannot account for.
        // LB-11: when `--html` is omitted and the payload embeds no HTML page,
        // fall back to `PageSource::Builtin` (matching loose-file `spid3r gui`)
        // so `gui_set_html(...)` / inline-HTML apps work inside single-file payloads.
        let page = match html {
            Some(h) if files.contains_key(h) => PageSource::Memory {
                entry: h.to_string(),
                files: Arc::new(files),
            },
            Some(h) => {
                return Err(gui_error(format!(
                    "--html '{}' is not an entry in '{}'; the payload has: {}",
                    h,
                    exe,
                    html_entries(&files)
                )))
            }
            None => match pick(&files, "ui/index.html", ".html") {
                Some(entry) => PageSource::Memory {
                    entry,
                    files: Arc::new(files),
                },
                None => PageSource::Builtin,
            },
        };
        let program_name = bytecode_name.or(source_name).unwrap_or_default();
        let display = format!("{}/{}", exe, program_name);
        let file_id: Arc<str> = Arc::from(display.as_str());
        return Ok(Loaded {
            source,
            bytecode,
            file_id,
            display,
            page,
            meta,
        });
    }

    // No payload: run the loose files beside the executable. Bytecode wins for
    // the same reason as above. Treat an empty parent path (e.g. bare filename
    // `app.exe`) as `.` so `std::fs::read_dir` looks in the current directory.
    let base = match exe_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let loose = |ext: &str| -> Option<std::path::PathBuf> {
        std::fs::read_dir(base)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|x| x.to_str()) == Some(ext))
    };
    let (bytecode_path, matrix) = if let Some(req) = entry {
        let p = base.join(req);
        if !p.is_file() {
            return Err(gui_error(format!(
                "--entry '{}' not found beside '{}'",
                req, exe
            )));
        }
        if p.extension().and_then(|x| x.to_str()) == Some("matrixc") {
            (Some(p), None)
        } else {
            (None, Some(p))
        }
    } else {
        (loose("matrixc"), loose("matrix").or_else(|| loose("mt")))
    };
    let chosen = bytecode_path
        .clone()
        .or_else(|| matrix.clone())
        .ok_or_else(|| {
            gui_error(format!(
                "'{}' has no embedded payload, and no .matrix or .matrixc program sits beside it",
                exe
            ))
        })?;
    let display = chosen.display().to_string();
    let bytecode = match &bytecode_path {
        Some(p) => Some(
            std::fs::read(p)
                .map_err(|e| gui_error(format!("cannot read '{}': {}", p.display(), e)))?,
        ),
        None => None,
    };
    let source = match (&bytecode, &matrix) {
        (Some(_), _) => None,
        (None, Some(p)) => Some(
            std::fs::read_to_string(p)
                .map_err(|e| gui_error(format!("cannot read '{}': {}", p.display(), e)))?,
        ),
        (None, None) => None,
    };
    let file_id: Arc<str> = Arc::from(display.as_str());
    let page = match html {
        Some(h) => PageSource::File(h.to_string()),
        None => {
            let page = base.join("ui").join("index.html");
            match page.is_file() {
                true => PageSource::File(page.display().to_string()),
                false => PageSource::Builtin,
            }
        }
    };
    Ok(Loaded {
        source,
        bytecode,
        file_id,
        display,
        page,
        meta: None,
    })
}

/// Select the embedded program from a payload, honoring `--entry <name>`,
/// preferring `main.*`, and refusing to guess alphabetically when multiple
/// candidate programs exist (`LB-10`).
fn select_payload_program(
    exe: &str,
    files: &std::collections::HashMap<String, Vec<u8>>,
    entry: Option<&str>,
) -> Result<(Option<String>, Option<String>), Diagnostic> {
    let mut bytecode_candidates: Vec<&str> = files
        .keys()
        .map(|k| k.as_str())
        .filter(|k| k.ends_with(".matrixc"))
        .collect();
    bytecode_candidates.sort();

    let mut source_candidates: Vec<&str> = files
        .keys()
        .map(|k| k.as_str())
        .filter(|k| k.ends_with(".matrix") || k.ends_with(".mt"))
        .collect();
    source_candidates.sort();

    if let Some(req) = entry {
        let norm = req.replace('\\', "/");
        let norm = norm.strip_prefix("./").unwrap_or(&norm);
        if files.contains_key(norm) {
            if norm.ends_with(".matrixc") {
                return Ok((Some(norm.to_string()), None));
            }
            if norm.ends_with(".matrix") || norm.ends_with(".mt") {
                return Ok((None, Some(norm.to_string())));
            }
            return Err(gui_error(format!(
                "--entry '{}' in '{}' is not a .matrixc, .matrix, or .mt program",
                req, exe
            )));
        }
        let mut all: Vec<&str> = bytecode_candidates
            .iter()
            .chain(source_candidates.iter())
            .copied()
            .collect();
        all.sort();
        let avail = if all.is_empty() {
            "none".to_string()
        } else {
            all.join(", ")
        };
        return Err(gui_error(format!(
            "--entry '{}' is not an entry in '{}'; available programs: {}",
            req, exe, avail
        )));
    }

    // Bytecode first: a build that ships `.matrixc` ships no source at all,
    // and one that ships both should run the compiled form.
    if !bytecode_candidates.is_empty() {
        if files.contains_key("main.matrixc") {
            return Ok((Some("main.matrixc".to_string()), None));
        }
        if bytecode_candidates.len() == 1 {
            return Ok((Some(bytecode_candidates[0].to_string()), None));
        }
        return Err(gui_error(format!(
            "'{}' embeds multiple .matrixc programs ({}); pass `--entry <name>` to choose one",
            exe,
            bytecode_candidates.join(", ")
        )));
    }

    if !source_candidates.is_empty() {
        if files.contains_key("main.matrix") {
            return Ok((None, Some("main.matrix".to_string())));
        }
        if files.contains_key("main.mt") {
            return Ok((None, Some("main.mt".to_string())));
        }
        if source_candidates.len() == 1 {
            return Ok((None, Some(source_candidates[0].to_string())));
        }
        return Err(gui_error(format!(
            "'{}' embeds multiple programs ({}); pass `--entry <name>` to choose one",
            exe,
            source_candidates.join(", ")
        )));
    }

    Err(gui_error(format!(
        "'{}' carries an embedded payload but no .matrixc or .matrix program in it",
        exe
    )))
}

/// Pick `preferred` if present, else the alphabetically first key ending in
/// `suffix`.
fn pick(
    files: &std::collections::HashMap<String, Vec<u8>>,
    preferred: &str,
    suffix: &str,
) -> Option<String> {
    if files.contains_key(preferred) {
        return Some(preferred.to_string());
    }
    files.keys().filter(|k| k.ends_with(suffix)).min().cloned()
}

/// The HTML entries in a payload, for the `--html` "not found" message.
fn html_entries(files: &std::collections::HashMap<String, Vec<u8>>) -> String {
    let mut names: Vec<&str> = files
        .keys()
        .map(|k| k.as_str())
        .filter(|k| k.ends_with(".html") || k.ends_with(".htm"))
        .collect();
    names.sort();
    if names.is_empty() {
        "no .html entries".to_string()
    } else {
        names.join(", ")
    }
}

// ---------------------------------------------------------------------------
// language natives
// ---------------------------------------------------------------------------

type GuiNative = fn(&NativeCtx, Vec<Value>) -> Result<Value, String>;

/// The GUI natives, installed on top of the standard library.
const GUI_NATIVES: &[(&str, GuiNative)] = &[
    ("gui_eval", n_eval),
    ("gui_set_html", n_set_html),
    ("gui_on", n_on),
    ("gui_emit", n_emit),
    ("gui_ipc_handle", n_ipc_handle),
    ("gui_ipc_handle_async", n_ipc_handle_async),
    ("gui_ipc_reply", n_ipc_reply),
    ("gui_ipc_reject", n_ipc_reject),
    ("gui_send", n_send),
    ("gui_blob_put", n_blob_put),
    ("gui_blob_delete", n_blob_delete),
    ("gui_title", n_title),
    ("gui_icon", n_icon),
    ("gui_size", n_size),
    ("gui_min_size", n_min_size),
    ("gui_maximize", n_maximize),
    ("gui_minimize", n_minimize),
    ("gui_position", n_position),
    ("gui_center", n_center),
    ("gui_always_on_top", n_always_on_top),
    ("gui_fullscreen", n_fullscreen),
    ("gui_resizable", n_resizable),
    ("gui_decorations", n_decorations),
    ("gui_theme", n_theme),
    ("gui_bg_color", n_bg_color),
    ("gui_devtools", n_devtools),
    ("gui_cancel_close", n_cancel_close),
    ("gui_close", n_close),
    ("gui_clipboard_read", n_clipboard_read),
    ("gui_clipboard_write", n_clipboard_write),
    ("gui_open_url", n_open_url),
    ("gui_file_dialog", n_file_dialog),
    ("gui_save_dialog", n_save_dialog),
    ("gui_folder_dialog", n_folder_dialog),
    ("gui_message_dialog", n_message_dialog),
    ("gui_notify", n_notify),
];

/// Privileged OS desktop controls that are hard-denied under `--sandbox`
/// (and under `security.deny_filesystem` / `security.deny_process` as
/// applicable). This list is a subset of `crate::embed::Capability::Gui`
/// (audit GUI-02); `gui_icon` is the ninth `Capability::Gui` native and is
/// guarded by `security.basedir` + the filesystem deny flag.
const PRIVILEGED_GUI_OS_NATIVES: &[&str] = &[
    "gui_clipboard_read",
    "gui_clipboard_write",
    "gui_open_url",
    "gui_file_dialog",
    "gui_save_dialog",
    "gui_folder_dialog",
    "gui_message_dialog",
    "gui_notify",
];

/// Build the policy-filtered GUI native table shared by both the tree
/// interpreter (`install`) and the bytecode VM (`install_vm`).
///
/// SEC-F3 (audit fix): all GUI natives flow through `apply_policy_to_defs`,
/// honoring `security.disable_natives`, pin failures, `security.deny_filesystem`,
/// `--sandbox`, and `security.basedir` on file/icon natives.
///
/// GUI-02: `apply_policy_to_defs` also applies `Capability::Gui` stubs for the
/// sandbox / `security.deny_filesystem` / `security.deny_process` cases, and
/// this function additionally honors `bridge::is_explicit_sandbox()` (the
/// `spid3r gui --sandbox` / dry-run marker) for the 8 OS desktop controls.
/// Window-control natives (`gui_title`, `gui_size`, …) and `gui_blob_*` act
/// only on the app's own window and in-memory blob table, so they stay
/// available under `--sandbox` to let a sandboxed GUI render.
fn gui_policy_defs() -> Vec<crate::stdlib::NativeDef> {
    let mut defs: Vec<crate::stdlib::NativeDef> = GUI_NATIVES
        .iter()
        .map(|(name, func)| (*name, *func))
        .collect();
    let sandboxed = crate::stdlib::sandbox_armed();
    let dry_run_mock = bridge::is_dry_run() && !bridge::is_explicit_sandbox();
    crate::stdlib::apply_policy_to_defs(&mut defs, sandboxed, Some(guarded_gui));
    let pol = crate::stdlib::fs_policy::policy();
    let deny_fs = sandboxed || pol.deny_filesystem;
    let deny_os_controls = (sandboxed && !dry_run_mock)
        || bridge::is_explicit_sandbox()
        || pol.deny_filesystem
        || pol.deny_process;

    if !pol.pin_failed_at_initialization {
        for (name, func) in defs.iter_mut() {
            if pol.disabled_natives.iter().any(|d| d == *name) {
                continue;
            }
            if *name == "gui_icon" && deny_fs {
                *func = gui_icon_fs_denied;
            } else if PRIVILEGED_GUI_OS_NATIVES.contains(name) && deny_os_controls {
                *func = gui_os_sandbox_denied;
            }
        }
    }
    defs
}

fn gui_icon_fs_denied(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err("sandboxed: filesystem access denied".to_string())
}

fn gui_os_sandbox_denied(_ctx: &NativeCtx, _args: Vec<Value>) -> Result<Value, String> {
    Err("sandboxed: desktop OS control denied under --sandbox / security policy".to_string())
}

/// SEC-F3: basedir guard for `gui_icon` — the GUI native that reads a
/// script-controlled path from disk.
fn guarded_gui(name: &str) -> Option<crate::vm::NativeImpl> {
    if name != "gui_icon" {
        return None;
    }
    Some(
        |ctx: &NativeCtx, args: Vec<Value>| -> Result<Value, String> {
            if let Some(Value::Str(p)) = args.first() {
                crate::stdlib::fs_policy::check_path(p)?;
            }
            let inner = GUI_NATIVES
                .iter()
                .find(|(n, _)| *n == "gui_icon")
                .map(|(_, f)| *f);
            match inner {
                Some(f) => f(ctx, args),
                None => Err("gui_icon is not available".to_string()),
            }
        },
    )
}

/// Install the GUI natives into a program's global table.
pub fn install(globals: &Env) {
    for (name, func) in gui_policy_defs() {
        let native = NativeFn { name, func };
        environment::define(globals, name, Value::Native(Arc::new(native)));
    }
}

/// The same table, for the bytecode VM.
///
/// A program shipped as `.matrixc` runs on the VM, which keeps its globals in a
/// `HashMap` rather than an `Env`. Without this the compiled program would find
/// every `gui_*` name undefined — and, worse, `type_of(gui_title)` would be
/// null, so a launcher-shaped `main()` would take its `run_payload()` branch
/// and try to start a second copy of the app.
pub fn install_vm(vm: &mut crate::vm::Vm) {
    let defs = gui_policy_defs();
    vm.define_natives(&defs);
}

/// The engine a GUI program runs on.
///
/// The window layer needs exactly one thing from it — "call this handler with
/// (event, payload)" — so the two engines meet here and nowhere else.
///
/// The VM lives behind `Rc<RefCell<_>>` rather than `Arc<Mutex<_>>`: the window
/// event loop runs on the thread that called `open`, and the VM is neither
/// `Send` nor `Sync`, so sharing it across threads would be a lie.
#[derive(Clone)]
pub enum Runtime {
    /// Source, run by the tree-walking interpreter.
    Tree(Arc<Interp>),
    /// Serialized bytecode, run by the VM.
    Vm(Rc<RefCell<crate::vm::Vm>>),
}

fn arg_count(name: &str, args: &[Value], want: usize) -> Result<(), String> {
    if args.len() == want {
        Ok(())
    } else {
        Err(format!(
            "{} expects {} argument(s), got {}",
            name,
            want,
            args.len()
        ))
    }
}

fn want_str(name: &str, v: &Value) -> Result<String, String> {
    match v {
        Value::Str(s) => Ok(s.to_string()),
        other => Err(format!(
            "{} expects a string, found {}",
            name,
            crate::value::type_name(other)
        )),
    }
}

fn is_callable(v: &Value) -> bool {
    matches!(
        v,
        // Tree-interpreter callables.
        Value::Function(_)
            | Value::Native(_)
            | Value::NativeClosure(_)
            | Value::Class(_)
            // VM callables: a compiled program passes `VFunc`/`VClass` where a
            // tree program passes `Function`/`Class`, so both spellings have to
            // be accepted or `gui_on` rejects every handler under `--engine vm`.
            | Value::VFunc(_)
            | Value::VClass(_)
    )
}

/// `gui_eval(js)` — evaluate `js` in the page, in order.
fn n_eval(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_eval", &args, 1)?;
    let js = want_str("gui_eval", &args[0])?;
    bridge::push_js(&js);
    Ok(Value::Null)
}

/// `gui_set_html(html)` — set the app root's content in the page.
fn n_set_html(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_set_html", &args, 1)?;
    let html = want_str("gui_set_html", &args[0])?;
    bridge::push_js(&format!(
        "document.getElementById('spid3r-root').innerHTML = {};",
        bridge::json_quote(&html)
    ));
    Ok(Value::Null)
}

/// `gui_on(event, handler)` — call `handler(event, payload)` (or `handler(payload)`
/// for a 1-arg callback) for every `event` the page emits. Re-registering
/// replaces the handler.
fn n_on(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_on", &args, 2)?;
    let event = want_str("gui_on", &args[0])?;
    if !is_callable(&args[1]) {
        return Err(format!(
            "gui_on expects a function as the handler, found {}",
            crate::value::type_name(&args[1])
        ));
    }
    let (arity, span) = match &args[1] {
        Value::Function(fd) => {
            let min = fd.proto.min_arity();
            let max = if fd.proto.is_variadic {
                usize::MAX
            } else {
                fd.proto.params.len()
            };
            let arity = classify_handler_arity(min, max)?;
            (arity, Some(fd.proto.span.clone()))
        }
        Value::VFunc(vf) => {
            let arity = classify_handler_arity(vf.min_arity, vf.arity)?;
            (arity, vf.chunk.inst_spans.first().cloned())
        }
        _ => (bridge::HandlerArity::TwoArgs, None),
    };
    bridge::set_handler_entry(
        &event,
        bridge::HandlerEntry {
            handler: args[1].clone(),
            arity,
            span,
        },
    );
    Ok(Value::Null)
}

fn classify_handler_arity(min: usize, max: usize) -> Result<bridge::HandlerArity, String> {
    if min <= 2 && max >= 2 {
        Ok(bridge::HandlerArity::TwoArgs)
    } else if min <= 1 && max >= 1 {
        Ok(bridge::HandlerArity::OneArg)
    } else {
        let range = if min == max {
            format!("{}", min)
        } else {
            format!("{}..={}", min, max)
        };
        Err(format!(
            "gui_on handler must accept 1 argument (payload) or 2 arguments (event, payload), but requires {} argument(s)",
            range
        ))
    }
}

/// `gui_emit(event, payload)` — queue an event as if the page emitted it.
/// Useful for program-driven UI updates and for testing handlers.
fn n_emit(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_emit", &args, 2)?;
    let event = want_str("gui_emit", &args[0])?;
    let payload = want_str("gui_emit", &args[1])?;
    bridge::push_event(&event, &payload);
    Ok(Value::Null)
}

/// `gui_title(text)` — title of the window (read when the window opens).
fn n_title(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_title", &args, 1)?;
    let title = want_str("gui_title", &args[0])?;
    bridge::set_title(&title);
    Ok(Value::Null)
}

fn want_pos_num(name: &str, v: &Value) -> Result<f64, String> {
    let n = match v {
        Value::Int(i) => *i as f64,
        Value::Float(f) => *f,
        other => {
            return Err(format!(
                "{} expects a number, found {}",
                name,
                crate::value::type_name(other)
            ))
        }
    };
    if !n.is_finite() || n <= 0.0 || n > 16384.0 {
        return Err(format!("{} dimension must be between 1 and 16384", name));
    }
    Ok(n)
}

fn want_bool(name: &str, v: &Value) -> Result<bool, String> {
    match v {
        Value::Bool(b) => Ok(*b),
        other => Err(format!(
            "{} expects a bool, found {}",
            name,
            crate::value::type_name(other)
        )),
    }
}

/// `gui_icon(path)` — set the window & taskbar icon from a `.ico`/`.png` path or payload entry.
fn n_icon(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_icon", &args, 1)?;
    let path = want_str("gui_icon", &args[0])?;
    bridge::push_window_cmd(bridge::WindowCommand::Icon(path));
    Ok(Value::Null)
}

/// `gui_size(width, height)` — set the window's logical inner size.
fn n_size(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_size", &args, 2)?;
    let w = want_pos_num("gui_size", &args[0])?;
    let h = want_pos_num("gui_size", &args[1])?;
    bridge::push_window_cmd(bridge::WindowCommand::Size(w, h));
    Ok(Value::Null)
}

/// `gui_min_size(width, height)` — set the window's minimum logical inner size.
fn n_min_size(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_min_size", &args, 2)?;
    let w = want_pos_num("gui_min_size", &args[0])?;
    let h = want_pos_num("gui_min_size", &args[1])?;
    bridge::push_window_cmd(bridge::WindowCommand::MinSize(w, h));
    Ok(Value::Null)
}

/// `gui_maximize([bool])` — maximize (default `true`) or unmaximize the window.
fn n_maximize(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let val = match args.len() {
        0 => true,
        1 => want_bool("gui_maximize", &args[0])?,
        n => {
            return Err(format!(
                "gui_maximize expects 0 or 1 argument(s), got {}",
                n
            ))
        }
    };
    bridge::push_window_cmd(bridge::WindowCommand::Maximized(val));
    Ok(Value::Null)
}

/// `gui_fullscreen(bool)` — enter or exit borderless fullscreen mode.
fn n_fullscreen(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_fullscreen", &args, 1)?;
    let val = want_bool("gui_fullscreen", &args[0])?;
    bridge::push_window_cmd(bridge::WindowCommand::Fullscreen(val));
    Ok(Value::Null)
}

/// `gui_resizable(bool)` — enable or disable user resizing of the window.
fn n_resizable(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_resizable", &args, 1)?;
    let val = want_bool("gui_resizable", &args[0])?;
    bridge::push_window_cmd(bridge::WindowCommand::Resizable(val));
    Ok(Value::Null)
}

/// `gui_decorations(bool)` — show or hide native window titlebar and borders.
fn n_decorations(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_decorations", &args, 1)?;
    let val = want_bool("gui_decorations", &args[0])?;
    bridge::push_window_cmd(bridge::WindowCommand::Decorations(val));
    Ok(Value::Null)
}

/// `gui_theme(mode)` — set native window theme (`"dark"`, `"light"`, or `"system"`).
fn n_theme(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_theme", &args, 1)?;
    let raw = want_str("gui_theme", &args[0])?;
    let theme = parse_theme_str(&raw)?;
    bridge::push_window_cmd(bridge::WindowCommand::Theme(theme));
    Ok(Value::Null)
}

/// `gui_bg_color(hex)` — set webview background color (`#RRGGBB` or `#RRGGBBAA`).
fn n_bg_color(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_bg_color", &args, 1)?;
    let raw = want_str("gui_bg_color", &args[0])?;
    let (r, g, b, a) = bridge::parse_hex_color(&raw)?;
    bridge::push_window_cmd(bridge::WindowCommand::BgColor(r, g, b, a));
    Ok(Value::Null)
}

/// `gui_devtools(bool)` — enable/open or close WebView DevTools.
fn n_devtools(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_devtools", &args, 1)?;
    let val = want_bool("gui_devtools", &args[0])?;
    bridge::push_window_cmd(bridge::WindowCommand::DevTools(val));
    Ok(Value::Null)
}

/// `gui_cancel_close()` — cancel the pending window close from a `before_close` / `close` handler.
fn n_cancel_close(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_cancel_close", &args, 0)?;
    bridge::cancel_close();
    Ok(Value::Null)
}

/// `gui_close()` — close the GUI window cleanly.
fn n_close(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_close", &args, 0)?;
    bridge::push_window_cmd(bridge::WindowCommand::Close);
    Ok(Value::Null)
}

/// `gui_ipc_handle(method, handler)` — register a bidirectional RPC handler
/// invoked from JS via `await window.spid3r.invoke(method, args)`.
fn n_ipc_handle(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_ipc_handle", &args, 2)?;
    let method = want_str("gui_ipc_handle", &args[0])?;
    if method.trim().is_empty() {
        return Err("gui_ipc_handle method name must not be empty".to_string());
    }
    if !is_callable(&args[1]) {
        return Err(format!(
            "gui_ipc_handle expects a function as the handler, found {}",
            crate::value::type_name(&args[1])
        ));
    }
    let (arity, span) = match &args[1] {
        Value::Function(f) => {
            let ar = if f.proto.params.len() == 2 {
                bridge::HandlerArity::TwoArgs
            } else {
                bridge::HandlerArity::OneArg
            };
            (ar, Some(f.proto.span.clone()))
        }
        Value::VFunc(f) => {
            let ar = if f.arity == 2 {
                bridge::HandlerArity::TwoArgs
            } else {
                bridge::HandlerArity::OneArg
            };
            (ar, None)
        }
        _ => (bridge::HandlerArity::OneArg, None),
    };
    bridge::set_ipc_handler(
        &method,
        bridge::HandlerEntry {
            handler: args[1].clone(),
            arity,
            span,
        },
    );
    Ok(Value::Null)
}

/// `gui_ipc_handle_async(method, handler)` — register a deferred RPC handler
/// `handler(req_id, args)` that settles `window.spid3r.invoke(method, args)`
/// later via `gui_ipc_reply(req_id, value)` or `gui_ipc_reject(req_id, msg)`
/// (including from background `spawn` workers).
fn n_ipc_handle_async(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_ipc_handle_async", &args, 2)?;
    let method = want_str("gui_ipc_handle_async", &args[0])?;
    if method.trim().is_empty() {
        return Err("gui_ipc_handle_async method name must not be empty".to_string());
    }
    if !is_callable(&args[1]) {
        return Err(format!(
            "gui_ipc_handle_async expects a function as the handler, found {}",
            crate::value::type_name(&args[1])
        ));
    }
    let span = match &args[1] {
        Value::Function(f) => {
            let min = f.proto.min_arity();
            let max = if f.proto.is_variadic {
                usize::MAX
            } else {
                f.proto.params.len()
            };
            if min > 2 || max < 2 {
                return Err(format!(
                    "gui_ipc_handle_async handler must accept 2 arguments (req_id, args), found {}..={}",
                    min, max
                ));
            }
            Some(f.proto.span.clone())
        }
        Value::VFunc(f) => {
            if f.min_arity > 2 || f.arity < 2 {
                return Err(format!(
                    "gui_ipc_handle_async handler must accept 2 arguments (req_id, args), found {}..={}",
                    f.min_arity, f.arity
                ));
            }
            f.chunk.inst_spans.first().cloned()
        }
        _ => None,
    };
    bridge::set_ipc_handler_async(
        &method,
        bridge::HandlerEntry {
            handler: args[1].clone(),
            arity: bridge::HandlerArity::TwoArgs,
            span,
        },
    );
    Ok(Value::Null)
}

fn want_nonneg_req_id(who: &str, v: &Value) -> Result<u64, String> {
    match v {
        Value::Int(i) if *i >= 0 => Ok(*i as u64),
        Value::Int(i) => Err(format!(
            "{} expects a non-negative integer req_id, got {}",
            who, i
        )),
        other => Err(format!(
            "{} expects an integer req_id, found {}",
            who,
            crate::value::type_name(other)
        )),
    }
}

/// `gui_ipc_reply(req_id, value)` -> `bool`: resolve a pending async `invoke` request.
fn n_ipc_reply(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_ipc_reply", &args, 2)?;
    let req_id = want_nonneg_req_id("gui_ipc_reply", &args[0])?;
    let (ok_flag, js_payload): (bool, String) = if let Value::Result(res) = &args[1] {
        match &**res.as_ref() {
            Ok(inner) => match crate::stdlib::json_write_text(inner) {
                Ok(json) => (true, bridge::escape_js_json(&json)),
                Err(e) => (false, bridge::json_quote(&e)),
            },
            Err(err_v) => (
                false,
                bridge::json_quote(&crate::value::display_value(err_v)),
            ),
        }
    } else {
        match crate::stdlib::json_write_text(&args[1]) {
            Ok(json) => (true, bridge::escape_js_json(&json)),
            Err(e) => (false, bridge::json_quote(&e)),
        }
    };
    if !bridge::take_pending_ipc(req_id) {
        return Ok(Value::Bool(false));
    }
    bridge::push_js(&format!(
        "window.spid3r.__reply({}, {}, {});",
        req_id,
        if ok_flag { "true" } else { "false" },
        js_payload
    ));
    Ok(Value::Bool(true))
}

/// `gui_ipc_reject(req_id, message)` -> `bool`: reject a pending async `invoke` request.
fn n_ipc_reject(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_ipc_reject", &args, 2)?;
    let req_id = want_nonneg_req_id("gui_ipc_reject", &args[0])?;
    let msg = match &args[1] {
        Value::Str(s) => s.to_string(),
        other => crate::value::display_value(other),
    };
    if !bridge::take_pending_ipc(req_id) {
        return Ok(Value::Bool(false));
    }
    bridge::push_js(&format!(
        "window.spid3r.__reply({}, false, {});",
        req_id,
        bridge::json_quote(&msg)
    ));
    Ok(Value::Bool(true))
}

/// `gui_send(event, value)` — push structured JSON to page listeners registered via `window.spid3r.on(event, fn)`.
fn n_send(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_send", &args, 2)?;
    let event = want_str("gui_send", &args[0])?;
    if event.trim().is_empty() {
        return Err("gui_send event name must not be empty".to_string());
    }
    let json = crate::stdlib::json_write_text(&args[1])?;
    let escaped = bridge::escape_js_json(&json);
    bridge::push_js(&format!(
        "window.spid3r.__dispatch({}, {});",
        bridge::json_quote(&event),
        escaped
    ));
    Ok(Value::Null)
}

/// `gui_blob_put(bytes_or_str[, mime])` -> `ok(url_path)` / `err(msg)` served over `/__ipc_blob/<token>`.
fn n_blob_put(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if !(1..=2).contains(&args.len()) {
        return Err(format!(
            "gui_blob_put expects 1 or 2 argument(s), got {}",
            args.len()
        ));
    }
    let (data, default_mime) = match &args[0] {
        Value::Bytes(b) => (b.lock().unwrap().clone(), "application/octet-stream"),
        Value::Str(s) => (s.as_bytes().to_vec(), "application/octet-stream"),
        other => {
            return Err(format!(
                "gui_blob_put expects bytes or string, found {}",
                crate::value::type_name(other)
            ));
        }
    };
    let mime = match args.get(1) {
        None | Some(Value::Null) => default_mime.to_string(),
        Some(v) => want_str("gui_blob_put", v)?,
    };
    match bridge::put_blob(data, mime) {
        Ok(url) => crate::value::collections::construct("ok", vec![Value::Str(url.into())]),
        Err(msg) => crate::value::collections::construct("err", vec![Value::Str(msg.into())]),
    }
}

/// `gui_blob_delete(url_path)` -> `ok(bool)` / `err(msg)`.
fn n_blob_delete(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_blob_delete", &args, 1)?;
    let url = want_str("gui_blob_delete", &args[0])?;
    match bridge::delete_blob(&url) {
        Ok(deleted) => crate::value::collections::construct("ok", vec![Value::Bool(deleted)]),
        Err(msg) => crate::value::collections::construct("err", vec![Value::Str(msg.into())]),
    }
}

/// `gui_minimize([bool])` — minimize or restore the window.
fn n_minimize(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    let val = match args.len() {
        0 => true,
        1 => want_bool("gui_minimize", &args[0])?,
        n => {
            return Err(format!(
                "gui_minimize expects 0 or 1 argument(s), got {}",
                n
            ))
        }
    };
    bridge::push_window_cmd(bridge::WindowCommand::Minimized(val));
    Ok(Value::Null)
}

fn want_coord(name: &str, v: &Value) -> Result<f64, String> {
    let n = match v {
        Value::Int(i) => *i as f64,
        Value::Float(f) => *f,
        other => {
            return Err(format!(
                "{} expects a number, found {}",
                name,
                crate::value::type_name(other)
            ))
        }
    };
    if !n.is_finite() || !(-32768.0..=32768.0).contains(&n) {
        return Err(format!(
            "{} coordinate must be between -32768 and 32768, got {}",
            name, n
        ));
    }
    Ok(n)
}

/// `gui_position(x, y)` — move the window to logical screen coordinates `(x, y)`.
fn n_position(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_position", &args, 2)?;
    let x = want_coord("gui_position", &args[0])?;
    let y = want_coord("gui_position", &args[1])?;
    bridge::push_window_cmd(bridge::WindowCommand::Position(x, y));
    Ok(Value::Null)
}

/// `gui_center()` — center the window on its current/primary monitor.
fn n_center(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_center", &args, 0)?;
    bridge::push_window_cmd(bridge::WindowCommand::Center);
    Ok(Value::Null)
}

/// `gui_always_on_top(bool)` — keep the window above other windows.
fn n_always_on_top(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_always_on_top", &args, 1)?;
    let val = want_bool("gui_always_on_top", &args[0])?;
    bridge::push_window_cmd(bridge::WindowCommand::AlwaysOnTop(val));
    Ok(Value::Null)
}

/// Strict URL allowlist for `gui_open_url` (Phase 4, SEC-F3):
/// permits ONLY `https://`, `http://`, or `mailto:` with zero control chars,
/// whitespace, or shell metacharacters.
pub(crate) fn validate_open_url(raw: &str) -> Result<String, String> {
    let url = raw.trim();
    if url.is_empty() || url.len() > 4096 {
        return Err("gui_open_url: URL must be between 1 and 4096 characters".to_string());
    }
    if url
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
    {
        return Err(
            "gui_open_url: URL must not contain whitespace or control characters".to_string(),
        );
    }
    if url
        .chars()
        .any(|c| matches!(c, '"' | '\'' | '`' | '$' | '|' | '&' | ';' | '<' | '>'))
    {
        return Err("gui_open_url: URL contains disallowed shell metacharacters".to_string());
    }
    let lower = url.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("https://") {
        r
    } else if let Some(r) = lower.strip_prefix("http://") {
        r
    } else if let Some(r) = lower.strip_prefix("mailto:") {
        r
    } else {
        return Err(format!(
            "gui_open_url: only https://, http://, and mailto: URLs are permitted (rejected '{}')",
            url
        ));
    };
    if rest.is_empty() {
        return Err("gui_open_url: URL target after scheme must not be empty".to_string());
    }
    Ok(url.to_string())
}

/// `gui_open_url(url)` — open an allowlisted external URL in the OS default handler.
fn n_open_url(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_open_url", &args, 1)?;
    let raw = want_str("gui_open_url", &args[0])?;
    let url = validate_open_url(&raw)?;
    if bridge::is_dry_run() {
        bridge::push_js(&format!("/* dry-run open_url: {} */", url));
        return Ok(Value::Bool(true));
    }
    #[cfg(target_os = "windows")]
    let status = std::process::Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", &url])
        .status();
    #[cfg(target_os = "macos")]
    let status = std::process::Command::new("open").arg(&url).status();
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let status = std::process::Command::new("xdg-open").arg(&url).status();

    match status {
        Ok(st) if st.success() => Ok(Value::Bool(true)),
        Ok(st) => Err(format!("gui_open_url failed with status {}", st)),
        Err(e) => Err(format!("gui_open_url failed: {}", e)),
    }
}

/// `gui_clipboard_read()` — read UTF-8 text from the OS clipboard.
fn n_clipboard_read(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_clipboard_read", &args, 0)?;
    if bridge::is_dry_run() {
        return Ok(Value::Str(bridge::mock_clipboard_get().into()));
    }
    #[cfg(target_os = "windows")]
    let out = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-Clipboard -Raw",
        ])
        .output();
    #[cfg(target_os = "macos")]
    let out = std::process::Command::new("pbpaste").output();
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let out = std::process::Command::new("wl-paste")
        .arg("--no-newline")
        .output()
        .or_else(|_| {
            std::process::Command::new("xclip")
                .args(["-o", "-selection", "clipboard"])
                .output()
        })
        .or_else(|_| std::process::Command::new("xsel").arg("-ob").output());

    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout)
                .trim_end_matches(['\r', '\n'])
                .to_string();
            Ok(Value::Str(s.into()))
        }
        Ok(_) => Ok(Value::Str("".into())),
        Err(e) => Err(format!("gui_clipboard_read failed: {}", e)),
    }
}

/// `gui_clipboard_write(text)` — write UTF-8 text to the OS clipboard via stdin.
fn n_clipboard_write(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    use std::io::Write;
    use std::process::Stdio;
    arg_count("gui_clipboard_write", &args, 1)?;
    let text = want_str("gui_clipboard_write", &args[0])?;
    if bridge::is_dry_run() {
        bridge::mock_clipboard_set(&text);
        return Ok(Value::Bool(true));
    }
    #[cfg(target_os = "windows")]
    let mut child = std::process::Command::new("clip.exe")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("gui_clipboard_write failed: {}", e))?;
    #[cfg(target_os = "macos")]
    let mut child = std::process::Command::new("pbcopy")
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("gui_clipboard_write failed: {}", e))?;
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let mut child = std::process::Command::new("wl-copy")
        .stdin(Stdio::piped())
        .spawn()
        .or_else(|_| {
            std::process::Command::new("xclip")
                .args(["-i", "-selection", "clipboard"])
                .stdin(Stdio::piped())
                .spawn()
        })
        .or_else(|_| {
            std::process::Command::new("xsel")
                .arg("-ib")
                .stdin(Stdio::piped())
                .spawn()
        })
        .map_err(|e| format!("gui_clipboard_write failed: {}", e))?;

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(text.as_bytes());
    }
    let st = child
        .wait()
        .map_err(|e| format!("gui_clipboard_write wait failed: {}", e))?;
    Ok(Value::Bool(st.success()))
}

fn dialog_opt_str(args: &[Value], key: &str) -> Option<String> {
    let Some(Value::Map(m)) = args.first() else {
        return None;
    };
    let g = crate::value::lock_ref(m);
    match g.get_str(key) {
        Some(Value::Str(s)) => Some(s.to_string()),
        _ => None,
    }
}

fn run_dialog_and_validate(
    dry_env_var: &str,
    live_fn: impl FnOnce() -> Result<Option<String>, String>,
) -> Result<Value, String> {
    let selected = if bridge::is_dry_run() {
        std::env::var(dry_env_var)
            .ok()
            .filter(|s| !s.trim().is_empty())
    } else {
        live_fn()?
    };
    match selected {
        Some(path) => {
            // SEC-F3: enforce `security.basedir` if configured.
            crate::stdlib::fs_policy::check_path(&path)?;
            Ok(Value::Str(path.into()))
        }
        None => Ok(Value::Null),
    }
}

/// `gui_file_dialog([opts])` — native open-file dialog returning selected path or `null`.
fn n_file_dialog(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() > 1 {
        return Err(format!(
            "gui_file_dialog expects 0 or 1 argument(s), got {}",
            args.len()
        ));
    }
    let title = dialog_opt_str(&args, "title").unwrap_or_else(|| "Open File".to_string());
    run_dialog_and_validate("SPID3R_GUI_MOCK_FILE", || {
        #[cfg(target_os = "windows")]
        {
            let out = std::process::Command::new("powershell.exe")
                .env("SPID3R_DLG_TITLE", &title)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-STA",
                    "-Command",
                    "Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.OpenFileDialog; $d.Title = $env:SPID3R_DLG_TITLE; if ($d.ShowDialog() -eq 'OK') { Write-Output $d.FileName }",
                ])
                .output()
                .map_err(|e| format!("gui_file_dialog failed: {}", e))?;
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok(if s.is_empty() { None } else { Some(s) })
        }
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("osascript")
                .args([
                    "-e",
                    "on run argv\nPOSIX path of (choose file with prompt (item 1 of argv))\nend run",
                    &title,
                ])
                .output()
                .map_err(|e| format!("gui_file_dialog failed: {}", e))?;
            if !out.status.success() {
                return Ok(None);
            }
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok(if s.is_empty() { None } else { Some(s) })
        }
        #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
        {
            let out = std::process::Command::new("zenity")
                .args(["--file-selection", "--title", &title])
                .output()
                .or_else(|_| {
                    std::process::Command::new("kdialog")
                        .args(["--getopenfilename", ".", "--title", &title])
                        .output()
                })
                .map_err(|e| format!("gui_file_dialog failed: {}", e))?;
            if !out.status.success() {
                return Ok(None);
            }
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok(if s.is_empty() { None } else { Some(s) })
        }
    })
}

/// `gui_save_dialog([opts])` — native save-file dialog returning selected path or `null`.
fn n_save_dialog(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() > 1 {
        return Err(format!(
            "gui_save_dialog expects 0 or 1 argument(s), got {}",
            args.len()
        ));
    }
    let title = dialog_opt_str(&args, "title").unwrap_or_else(|| "Save File".to_string());
    run_dialog_and_validate("SPID3R_GUI_MOCK_SAVE", || {
        #[cfg(target_os = "windows")]
        {
            let out = std::process::Command::new("powershell.exe")
                .env("SPID3R_DLG_TITLE", &title)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-STA",
                    "-Command",
                    "Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.SaveFileDialog; $d.Title = $env:SPID3R_DLG_TITLE; if ($d.ShowDialog() -eq 'OK') { Write-Output $d.FileName }",
                ])
                .output()
                .map_err(|e| format!("gui_save_dialog failed: {}", e))?;
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok(if s.is_empty() { None } else { Some(s) })
        }
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("osascript")
                .args([
                    "-e",
                    "on run argv\nPOSIX path of (choose file name with prompt (item 1 of argv))\nend run",
                    &title,
                ])
                .output()
                .map_err(|e| format!("gui_save_dialog failed: {}", e))?;
            if !out.status.success() {
                return Ok(None);
            }
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok(if s.is_empty() { None } else { Some(s) })
        }
        #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
        {
            let out = std::process::Command::new("zenity")
                .args([
                    "--file-selection",
                    "--save",
                    "--confirm-overwrite",
                    "--title",
                    &title,
                ])
                .output()
                .or_else(|_| {
                    std::process::Command::new("kdialog")
                        .args(["--getsavefilename", ".", "--title", &title])
                        .output()
                })
                .map_err(|e| format!("gui_save_dialog failed: {}", e))?;
            if !out.status.success() {
                return Ok(None);
            }
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok(if s.is_empty() { None } else { Some(s) })
        }
    })
}

/// `gui_folder_dialog([opts])` — native directory picker returning selected path or `null`.
fn n_folder_dialog(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() > 1 {
        return Err(format!(
            "gui_folder_dialog expects 0 or 1 argument(s), got {}",
            args.len()
        ));
    }
    let title = dialog_opt_str(&args, "title").unwrap_or_else(|| "Select Folder".to_string());
    run_dialog_and_validate("SPID3R_GUI_MOCK_FOLDER", || {
        #[cfg(target_os = "windows")]
        {
            let out = std::process::Command::new("powershell.exe")
                .env("SPID3R_DLG_TITLE", &title)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-STA",
                    "-Command",
                    "Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.FolderBrowserDialog; $d.Description = $env:SPID3R_DLG_TITLE; if ($d.ShowDialog() -eq 'OK') { Write-Output $d.SelectedPath }",
                ])
                .output()
                .map_err(|e| format!("gui_folder_dialog failed: {}", e))?;
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok(if s.is_empty() { None } else { Some(s) })
        }
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("osascript")
                .args([
                    "-e",
                    "on run argv\nPOSIX path of (choose folder with prompt (item 1 of argv))\nend run",
                    &title,
                ])
                .output()
                .map_err(|e| format!("gui_folder_dialog failed: {}", e))?;
            if !out.status.success() {
                return Ok(None);
            }
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok(if s.is_empty() { None } else { Some(s) })
        }
        #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
        {
            let out = std::process::Command::new("zenity")
                .args(["--file-selection", "--directory", "--title", &title])
                .output()
                .or_else(|_| {
                    std::process::Command::new("kdialog")
                        .args(["--getexistingdirectory", ".", "--title", &title])
                        .output()
                })
                .map_err(|e| format!("gui_folder_dialog failed: {}", e))?;
            if !out.status.success() {
                return Ok(None);
            }
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok(if s.is_empty() { None } else { Some(s) })
        }
    })
}

/// `gui_message_dialog(title, message, [level])` — native OS alert dialog.
fn n_message_dialog(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    if args.len() < 2 || args.len() > 3 {
        return Err(format!(
            "gui_message_dialog expects 2 or 3 arguments (title, message[, level]), got {}",
            args.len()
        ));
    }
    let title = want_str("gui_message_dialog", &args[0])?;
    let message = want_str("gui_message_dialog", &args[1])?;
    let level = if args.len() == 3 {
        want_str("gui_message_dialog", &args[2])?
            .trim()
            .to_ascii_lowercase()
    } else {
        "info".to_string()
    };
    if !matches!(level.as_str(), "info" | "warning" | "error") {
        return Err(format!(
            "gui_message_dialog level must be 'info', 'warning', or 'error', got '{}'",
            level
        ));
    }
    if bridge::is_dry_run() {
        bridge::push_js(&format!(
            "/* dry-run message_dialog({}): {} - {} */",
            level, title, message
        ));
        return Ok(Value::Bool(true));
    }
    #[cfg(target_os = "windows")]
    {
        let icon = match level.as_str() {
            "warning" => "Warning",
            "error" => "Error",
            _ => "Information",
        };
        let _ = std::process::Command::new("powershell.exe")
            .env("SPID3R_MSG_TITLE", &title)
            .env("SPID3R_MSG_BODY", &message)
            .env("SPID3R_MSG_ICON", icon)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-STA",
                "-Command",
                "Add-Type -AssemblyName System.Windows.Forms; [void][System.Windows.Forms.MessageBox]::Show($env:SPID3R_MSG_BODY, $env:SPID3R_MSG_TITLE, 'OK', $env:SPID3R_MSG_ICON)",
            ])
            .status();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("osascript")
            .args([
                "-e",
                "on run argv\ndisplay alert (item 1 of argv) message (item 2 of argv)\nend run",
                &title,
                &message,
            ])
            .status();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let flag = match level.as_str() {
            "warning" => "--warning",
            "error" => "--error",
            _ => "--info",
        };
        let _ = std::process::Command::new("zenity")
            .args([flag, "--title", &title, "--text", &message])
            .status();
    }
    Ok(Value::Bool(true))
}

/// `gui_notify(title, body)` — native desktop notification.
fn n_notify(_ctx: &NativeCtx, args: Vec<Value>) -> Result<Value, String> {
    arg_count("gui_notify", &args, 2)?;
    let title = want_str("gui_notify", &args[0])?;
    let body = want_str("gui_notify", &args[1])?;
    if bridge::is_dry_run() {
        bridge::push_js(&format!("/* dry-run notify: {} - {} */", title, body));
        return Ok(Value::Bool(true));
    }
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("powershell.exe")
            .env("SPID3R_NOTIF_TITLE", &title)
            .env("SPID3R_NOTIF_BODY", &body)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-STA",
                "-Command",
                "Add-Type -AssemblyName System.Windows.Forms; $n = New-Object System.Windows.Forms.NotifyIcon; $n.Icon = [System.Drawing.SystemIcons]::Information; $n.Visible = $true; $n.ShowBalloonTip(3000, $env:SPID3R_NOTIF_TITLE, $env:SPID3R_NOTIF_BODY, 'Info'); Start-Sleep -Milliseconds 200; $n.Dispose()",
            ])
            .status();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("osascript")
            .args([
                "-e",
                "on run argv\ndisplay notification (item 2 of argv) with title (item 1 of argv)\nend run",
                &title,
                &body,
            ])
            .status();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("notify-send")
            .args(["--", &title, &body])
            .status();
    }
    Ok(Value::Bool(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_natives_match_canonical_stdlib_list() {
        let runtime_names: Vec<&str> = GUI_NATIVES.iter().map(|(n, _)| *n).collect();
        assert_eq!(
            runtime_names.as_slice(),
            crate::stdlib::GUI_NATIVE_NAMES,
            "GUI_NATIVES and crate::stdlib::GUI_NATIVE_NAMES must stay in 1:1 sync"
        );
    }

    /// GUI-02: the capability/deny table (`Capability::Gui`) must cover every
    /// privileged OS control plus the disk-reading `gui_icon`, and
    /// `Engine::deny(Capability::Gui)` must block them.
    #[test]
    fn gui_capability_covers_privileged_os_controls_and_icon() {
        use crate::embed::Capability;
        let gui_caps = Capability::Gui.natives();
        for name in PRIVILEGED_GUI_OS_NATIVES {
            assert!(
                gui_caps.contains(name),
                "Capability::Gui must cover privileged GUI native '{}'",
                name
            );
        }
        assert!(
            gui_caps.contains(&"gui_icon"),
            "Capability::Gui must cover gui_icon (reads a disk path)"
        );
        // Every name in the capability table is a real GUI native.
        for name in gui_caps {
            assert!(
                crate::stdlib::GUI_NATIVE_NAMES.contains(name),
                "Capability::Gui lists '{}' which is not a GUI native",
                name
            );
        }
        // Engine::deny(Capability::Gui) turns each into a catchable denial.
        let engine = crate::embed::Engine::new().deny(Capability::Gui);
        let out = engine
            .run(
                "gui_cap_denied",
                r#"fn main() {
                    try { gui_open_url("https://example.com"); println("open_url allowed"); }
                    catch e { println("denied"); }
                    try { gui_clipboard_read(); println("clipboard allowed"); }
                    catch e { println("denied"); }
                    return 0;
                }"#,
            )
            .expect("script runs");
        assert_eq!(out.exit_code, 0);
        assert!(
            !out.output.contains("allowed"),
            "Capability::Gui denial must block privileged GUI natives: {}",
            out.output
        );
        assert_eq!(out.output.matches("denied").count(), 2, "{}", out.output);
    }

    #[test]
    fn open_url_allowlist_blocks_dangerous_schemes_and_injection() {
        for ok in [
            "https://example.com/docs?q=1#top",
            "http://localhost:8080/health",
            "mailto:dev@example.com",
        ] {
            assert!(validate_open_url(ok).is_ok(), "expected allowed: {ok}");
        }
        for bad in [
            "file:///C:/Windows/System32/cmd.exe",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "ms-msdt:/id",
            "https://example.com & calc.exe",
            "https://example.com\"&calc",
            "https://example.com\nrm -rf /",
            "https://",
            "",
        ] {
            assert!(validate_open_url(bad).is_err(), "expected rejected: {bad}");
        }
    }

    #[test]
    fn ipc_invoke_rpc_success_and_error_propagation() {
        let _serial = bridge::test_lock();
        let src = r#"
fn main() -> int {
    gui_ipc_handle("add", fn(args) {
        return args["a"] + args["b"];
    });
    gui_ipc_handle("boom", fn(args) {
        throw "bad request";
    });
    return 0;
}
"#;
        let prog = parser::parse_file(src, Arc::from("ipc_test.matrix")).unwrap();
        let (vfunc, _) = crate::vm::compile_program(&prog, "ipc_test.matrix", &[]).unwrap();
        let mut vm = crate::vm::Vm::new(Arc::from("ipc_test.matrix"), vec![]);
        bridge::reset();
        bridge::set_mode(true, false);
        install_vm(&mut vm);
        vm.run_compiled(Arc::new(vfunc)).unwrap();
        let rt = Runtime::Vm(Rc::new(RefCell::new(vm)));

        // Simulate `window.spid3r.invoke("add", {a: 19, b: 23})` and `"boom"` and missing method.
        let env1 = bridge::decode_ipc_envelope(r#"{"id":1,"invoke":"add","args":{"a":19,"b":23}}"#)
            .expect("decode add");
        assert_eq!(
            env1,
            bridge::IpcMessage::Invoke {
                id: 1,
                method: "add".to_string(),
                args_json: r#"{"a":19,"b":23}"#.to_string(),
            }
        );
        bridge::push_ipc_request(1, "add", r#"{"a":19,"b":23}"#);
        bridge::push_ipc_request(2, "boom", "null");
        bridge::push_ipc_request(3, "missing", "null");
        window::dispatch(&rt);
        let replies = bridge::take_out();
        assert_eq!(replies.len(), 3, "replies: {:?}", replies);
        assert_eq!(replies[0], "window.spid3r.__reply(1, true, 42);");
        assert!(
            replies[1].starts_with("window.spid3r.__reply(2, false, ")
                && replies[1].contains("bad request"),
            "reply[1]: {}",
            replies[1]
        );
        assert!(
            replies[2].starts_with("window.spid3r.__reply(3, false, ")
                && replies[2].contains("no IPC handler registered"),
            "reply[2]: {}",
            replies[2]
        );
        // Verify mock clipboard & window commands work cleanly in dry-run without touching OS.
        let sched = crate::sched::Scheduler::shared();
        let ctx = NativeCtx { sched };
        n_clipboard_write(&ctx, vec![Value::Str("hello-clip".into())]).unwrap();
        assert!(matches!(
            n_clipboard_read(&ctx, vec![]).unwrap(),
            Value::Str(s) if s.as_ref() == "hello-clip"
        ));
        assert!(matches!(
            n_open_url(&ctx, vec![Value::Str("https://spid3r.dev".into())]).unwrap(),
            Value::Bool(true)
        ));
        assert!(matches!(
            n_notify(
                &ctx,
                vec![Value::Str("Title".into()), Value::Str("Body".into())]
            )
            .unwrap(),
            Value::Bool(true)
        ));
        // Explicit --sandbox must deny privileged OS controls in gui_policy_defs().
        bridge::set_mode(true, true);
        let defs = gui_policy_defs();
        for priv_name in PRIVILEGED_GUI_OS_NATIVES {
            let f = defs
                .iter()
                .find(|(n, _)| n == priv_name)
                .map(|(_, f)| *f)
                .expect("native exists");
            let res = f(&ctx, vec![]);
            assert!(
                res.is_err() && res.unwrap_err().contains("sandboxed"),
                "{} must be denied under --sandbox",
                priv_name
            );
        }
        bridge::reset();
    }

    #[test]
    fn async_ipc_spawn_reply_reject_and_structured_send() {
        let _serial = bridge::test_lock();
        let src = r#"
fn main() -> int {
    gui_ipc_handle_async("work", fn(req_id, args) {
        spawn fn() {
            if args["fail"] == true {
                gui_ipc_reject(req_id, "worker rejected");
            } else {
                let first = gui_ipc_reply(req_id, map("doubled", args["n"] * 2));
                let second = gui_ipc_reply(req_id, "duplicate");
                gui_send("audit", map("first", first, "second", second));
            }
            return null;
        };
        return null;
    });
    gui_ipc_handle_async("boom_sync", fn(req_id, args) {
        throw "immediate async fail";
    });
    return 0;
}
"#;
        let prog = parser::parse_file(src, Arc::from("async_ipc_test.matrix")).unwrap();
        let (vfunc, _) = crate::vm::compile_program(&prog, "async_ipc_test.matrix", &[]).unwrap();
        let mut vm = crate::vm::Vm::new(Arc::from("async_ipc_test.matrix"), vec![]);
        bridge::reset();
        bridge::set_mode(true, false);
        install_vm(&mut vm);
        vm.run_compiled(Arc::new(vfunc)).unwrap();
        let rt = Runtime::Vm(Rc::new(RefCell::new(vm)));

        bridge::push_ipc_request(10, "work", r#"{"n":21,"fail":false}"#);
        bridge::push_ipc_request(11, "work", r#"{"n":0,"fail":true}"#);
        bridge::push_ipc_request(12, "boom_sync", "null");
        window::dispatch(&rt);
        crate::sched::join_tasks_at_exit();

        let out = bridge::take_out();
        assert!(
            out.iter()
                .any(|s| s == r#"window.spid3r.__reply(10, true, {"doubled":42});"#),
            "missing async reply in {:?}",
            out
        );
        assert!(
            out.iter().any(|s| s
                == r#"window.spid3r.__dispatch("audit", {"first":true,"second":false});"#
                || s == r#"window.spid3r.__dispatch("audit", {"second":false,"first":true});"#),
            "missing double-reply audit in {:?}",
            out
        );
        assert!(
            out.iter()
                .any(|s| s == r#"window.spid3r.__reply(11, false, "worker rejected");"#),
            "missing async reject in {:?}",
            out
        );
        assert!(
            out.iter().any(|s| {
                s.starts_with("window.spid3r.__reply(12, false, ")
                    && s.contains("immediate async fail")
            }),
            "missing sync throw auto-reject in {:?}",
            out
        );
        bridge::reset();
    }
}
