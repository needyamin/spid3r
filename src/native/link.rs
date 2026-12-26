//! Final steps of the native backend: emit an object file for the target
//! triple, then link it against `libspid3r.a` (the runtime staticlib) into a
//! native executable — the same way rustc links a program.
//!
//! Toolchain resolution is per host OS and needs no Rust dependency, only
//! external linkers:
//! - Windows: MSVC `link.exe` (BuildTools) with the Windows SDK CRT import
//!   libraries; falls back to `clang`/`gcc` (MinGW) and `zig cc`.
//! - macOS: `clang`/`cc`.
//! - Linux: `cc`/`clang`.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::ast::Program;
use crate::diagnostics::{Diagnostic, Phase};
use crate::stdlib::GUI_NATIVE_NAMES;

fn err(msg: impl Into<String>) -> Diagnostic {
    Diagnostic::new(Phase::Usage, msg.into())
}

/// Default output name for a program (`hello.matrix` -> `hello` / `hello.exe`).
pub fn default_exe(stem: &str) -> String {
    if cfg!(windows) {
        format!("{}.exe", stem)
    } else {
        stem.to_string()
    }
}

/// Give an extensionless `-o` path the platform's executable suffix.
///
/// `spid3r build app.matrix -o app` used to write a file called `app`, which
/// Windows will not run (no association, no `.exe`). An explicit extension is
/// used verbatim, matching `spid3r compile -o`.
fn normalize_exe_path(out: String, triple: &str) -> String {
    if Path::new(&out).extension().is_some() {
        return out;
    }
    if triple.contains("windows") {
        format!("{}.exe", out)
    } else {
        out
    }
}

fn has_gui_natives(program: &Program) -> bool {
    fn check_expr(e: &crate::ast::Expr) -> bool {
        match e {
            crate::ast::Expr::Ident(name, _) => {
                crate::stdlib::GUI_NATIVE_NAMES.contains(&name.as_str())
            }
            crate::ast::Expr::Call { callee, args, .. } => {
                check_expr(callee) || args.iter().any(check_expr)
            }
            crate::ast::Expr::Method { object, args, .. } => {
                check_expr(object) || args.iter().any(check_expr)
            }
            crate::ast::Expr::Unary { expr, .. } => check_expr(expr),
            crate::ast::Expr::Binary { l, r, .. } | crate::ast::Expr::Logical { l, r, .. } => {
                check_expr(l) || check_expr(r)
            }
            crate::ast::Expr::Assign { target, value, .. } => {
                check_expr(target) || check_expr(value)
            }
            crate::ast::Expr::List(items, _) => items.iter().any(check_expr),
            crate::ast::Expr::Index { object, index, .. } => {
                check_expr(object) || check_expr(index)
            }
            crate::ast::Expr::Field { object, .. } => check_expr(object),
            crate::ast::Expr::OptField { object, .. } => check_expr(object),
            crate::ast::Expr::New { args, .. } => args.iter().any(check_expr),
            crate::ast::Expr::Await(expr, _) => check_expr(expr),
            crate::ast::Expr::Spawn { callable, .. } => check_expr(callable),
            crate::ast::Expr::Fn(proto) => check_block(&proto.body),
            crate::ast::Expr::NamedArg { value, .. } => check_expr(value),
            crate::ast::Expr::Propagate(expr, _) => check_expr(expr),
            crate::ast::Expr::SuperCall { args, .. } => args.iter().any(check_expr),
            crate::ast::Expr::If {
                cond, then, els, ..
            } => {
                check_expr(cond)
                    || check_block(then)
                    || els.as_deref().map(check_block).unwrap_or(false)
            }
            crate::ast::Expr::Match {
                scrutinee, arms, ..
            } => {
                check_expr(scrutinee)
                    || arms.iter().any(|arm| {
                        arm.guard.as_ref().map(check_expr).unwrap_or(false)
                            || check_block(&arm.body)
                    })
            }
            crate::ast::Expr::Coalesce { l, r, .. } => check_expr(l) || check_expr(r),
            _ => false,
        }
    }
    fn check_block(b: &crate::ast::Block) -> bool {
        b.stmts.iter().any(check_stmt)
    }
    fn check_stmt(s: &crate::ast::Stmt) -> bool {
        match s {
            crate::ast::Stmt::Expr(e) => check_expr(e),
            crate::ast::Stmt::Let { value: Some(e), .. }
            | crate::ast::Stmt::Const { value: e, .. } => check_expr(e),
            crate::ast::Stmt::LetTuple { value, .. } | crate::ast::Stmt::LetPat { value, .. } => {
                check_expr(value)
            }
            crate::ast::Stmt::Defer { body, .. } => check_stmt(body),
            crate::ast::Stmt::If {
                cond,
                then,
                elifs,
                els,
                ..
            } => {
                check_expr(cond)
                    || check_block(then)
                    || elifs.iter().any(|(c, b)| check_expr(c) || check_block(b))
                    || els.as_deref().map(check_block).unwrap_or(false)
            }
            crate::ast::Stmt::While { cond, body, .. } => check_expr(cond) || check_block(body),
            crate::ast::Stmt::ForIn { iter, body, .. } => check_expr(iter) || check_block(body),
            crate::ast::Stmt::ForC {
                init,
                cond,
                post,
                body,
                ..
            } => check_stmt(init) || check_expr(cond) || check_expr(post) || check_block(body),
            crate::ast::Stmt::Return { value: Some(e), .. } => check_expr(e),
            crate::ast::Stmt::Throw { value, .. } => check_expr(value),
            crate::ast::Stmt::Fn(f) => check_block(&f.body),
            crate::ast::Stmt::Class(c) => c.methods.iter().any(|m| check_block(&m.body)),
            crate::ast::Stmt::Block(b) => check_block(b),
            crate::ast::Stmt::Spawn { callable, .. } => check_expr(callable),
            crate::ast::Stmt::Yield { value, .. } => check_expr(value),
            crate::ast::Stmt::Try {
                body,
                catch,
                finally,
                ..
            } => {
                check_block(body)
                    || catch
                        .as_ref()
                        .map(|c| check_block(&c.body))
                        .unwrap_or(false)
                    || finally.as_deref().map(check_block).unwrap_or(false)
            }
            _ => false,
        }
    }
    program.stmts.iter().any(check_stmt)
}

/// Windows PE subsystem of the produced executable.
///
/// A `console` binary owns a terminal window; a `windows` binary does not, which
/// is what a GUI application (or a launcher for one) needs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Subsystem {
    #[default]
    Console,
    Windows,
}

#[derive(Debug, Default, Clone)]
pub struct BuildMeta {
    pub icon: Option<PathBuf>,
    pub product_name: Option<String>,
    pub version: Option<String>,
    pub subsystem: Subsystem,
    /// Build even though GUI natives are not linked (launcher builds). The
    /// natives resolve to null at runtime; every guard below honours this.
    pub allow_gui: bool,
    /// Append the running `spid3r` executable to the payload, so the launcher
    /// can start its own runtime copy on a machine without Spid3r installed.
    pub bundle_runtime: bool,
    /// Optional target CPU override (`x86-64`, `x86-64-v2`, `x86-64-v3`, `native`).
    pub target_cpu: Option<String>,
    /// DP-5: allow runtime `dl_open`/`dl_sym`/`dl_close`/`dl_call` FFI.
    pub allow_dlopen: bool,
    /// R12.3: enforce AOT instruction-step budget.
    pub enforce_budget: Option<i64>,
    /// R9.4: freestanding profile (no scheduler/net/full stdlib, custom entry).
    pub freestanding: bool,
    /// R9.4: custom entry point symbol name for freestanding builds (default `main` on host).
    pub entry: Option<String>,
    /// R9.5: explicit sysroot path for cross-compilation.
    pub sysroot: Option<PathBuf>,
    /// R9.4/R9.5: emit target object file + `.sha256` without linking.
    pub emit_obj: bool,
    /// Zero-GC freestanding Ring-0 kernel profile (`--profile=kernel`).
    pub kernel_profile: bool,
}

/// Check whether a deserialized bytecode chunk (including nested functions and
/// embedded modules) references any `gui_*` native by name (`LB-12`).
fn chunk_uses_gui_natives(chunk: &crate::vm::bytecode::Chunk) -> bool {
    for c in &chunk.constants {
        if let crate::value::Value::Str(s) = c {
            if GUI_NATIVE_NAMES.contains(&s.as_ref()) {
                return true;
            }
        }
    }
    for f in &chunk.functions {
        if chunk_uses_gui_natives(&f.chunk) {
            return true;
        }
    }
    for m in &chunk.modules {
        if chunk_uses_gui_natives(&m.func.chunk) {
            return true;
        }
    }
    false
}

/// The program compiled when `--bytecode` is given WITH `--bundle-runtime`.
///
/// Deliberately trivial: it must not mention anything from the application, or
/// the application's symbols and literals end up in the native image again.
/// `run_payload_strict()` finds the bundled runtime, anchors the working
/// directory and hands the payload over — and, unlike `run_payload()`, treats a
/// *missing* payload as fatal so stripping the 24-byte trailer cannot redirect
/// the launch to an installed binary on `PATH`.
const LAUNCHER_STUB_STRICT: &str = "\
fn main() {
    return run_payload_strict();
}
";

/// The program compiled when `--bytecode` is given WITHOUT `--bundle-runtime`
/// (`LB-12`). Calls `run_payload()` so the launcher uses an installed `spid3r`
/// runtime (or reports a clear missing-runtime message instead of claiming the
/// payload was truncated).
const LAUNCHER_STUB_FALLBACK: &str = "\
fn main() {
    return run_payload();
}
";

/// A private, per-build scratch directory under the system temp directory.
///
/// Intermediates (`.o`, `.manifest`, `.rc`, `.res`) used to be written to
/// `%TEMP%\spid3r_<stem>_<pid>.*`, which is predictable: a same-user process
/// could pre-create a hardlink at that path and have the compiler overwrite an
/// unrelated file, or hand `rc.exe`/`link.exe` a doctored resource. A fresh
/// directory with an unpredictable suffix, removed by `Drop` on both the success
/// and the failure path, closes that.
struct TempBuildDir(PathBuf);

impl TempBuildDir {
    fn new() -> Result<Self, Diagnostic> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut last: Option<std::io::Error> = None;
        for attempt in 0..8u32 {
            let name = if attempt == 0 {
                format!("spid3r-build-{}-{}", pid, nanos)
            } else {
                format!("spid3r-build-{}-{}-{}", pid, nanos, attempt)
            };
            let dir = base.join(name);
            // `create_dir`, not `create_dir_all`: an existing path is an error,
            // so a planted directory is never silently reused.
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(TempBuildDir(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    last = Some(e);
                    continue;
                }
                Err(e) => {
                    return Err(Diagnostic::new(
                        Phase::Build,
                        format!(
                            "cannot create a scratch directory in '{}': {}",
                            base.display(),
                            e
                        ),
                    ))
                }
            }
        }
        Err(Diagnostic::new(
            Phase::Build,
            format!(
                "cannot create a private scratch directory in '{}': {}",
                base.display(),
                last.map(|e| e.to_string()).unwrap_or_default()
            ),
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempBuildDir {
    fn drop(&mut self) {
        // Best effort: a leftover directory is harmless, a panic is not.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The `spid3r build` command.
pub fn cmd_build(args: &[String]) -> Result<i32, Diagnostic> {
    let mut file: Option<String> = None;
    let mut out: Option<String> = None;
    let mut target: Option<String> = None;
    let mut target_cpu: Option<String> = None;
    let mut release = false;
    let mut strict_types = false;
    let mut icon: Option<PathBuf> = None;
    let mut product_name: Option<String> = None;
    let mut version: Option<String> = None;
    let mut subsystem = Subsystem::Console;
    let mut allow_gui = false;
    let mut bundle_runtime = false;
    let mut allow_dlopen = false;
    let mut enforce_budget: Option<i64> = None;
    let mut freestanding = false;
    let mut entry: Option<String> = None;
    let mut sysroot: Option<PathBuf> = None;
    let mut emit_obj = false;
    let mut kernel_profile = false;
    let mut bytecode: Option<PathBuf> = None;
    let mut embed: Vec<String> = Vec::new();
    let mut staging: Vec<String> = Vec::new();
    let mut link_libs: Vec<String> = Vec::new();
    let mut no_auto_ffi = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                // One source of truth: `spid3r <cmd> --help` is answered by
                // `cli::subcommand_help`, and a direct call to this function
                // prints the same text instead of a second, drifting copy.
                if let Some(help) = crate::cli::subcommand_help("build") {
                    println!("{}", help);
                }
                return Ok(0);
            }
            "-o" => {
                i += 1;
                out = Some(args.get(i).cloned().ok_or_else(|| err("-o needs a path"))?);
            }
            "--target" => {
                i += 1;
                target = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| err("--target needs a triple"))?,
                );
            }
            "--target-cpu" => {
                i += 1;
                let cpu = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| err("--target-cpu needs a CPU name"))?;
                match cpu.as_str() {
                    "x86-64" | "x86-64-v2" | "x86-64-v3" | "native" => {
                        target_cpu = Some(cpu);
                    }
                    other => {
                        return Err(err(format!(
                            "--target-cpu must be 'x86-64', 'x86-64-v2', 'x86-64-v3', or 'native', got '{}'",
                            other
                        )));
                    }
                }
            }
            "--release" => release = true,
            "--strict-types" => strict_types = true,
            // `extern fn` needs a library to resolve against. Repeatable, and a
            // bare name means `-l<name>` / `<name>.lib`.
            "--link-lib" => {
                i += 1;
                link_libs.push(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| err("--link-lib needs a name or path"))?,
                );
            }
            "--icon" => {
                i += 1;
                let p = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| err("--icon needs a path"))?;
                icon = Some(PathBuf::from(p));
            }
            "--product-name" => {
                i += 1;
                product_name = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| err("--product-name needs a name"))?,
                );
            }
            "--version" => {
                i += 1;
                version = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| err("--version needs a version string"))?,
                );
            }
            "--subsystem" => {
                i += 1;
                let kind = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| err("--subsystem needs a kind: console or windows"))?;
                subsystem = match kind.as_str() {
                    "console" => Subsystem::Console,
                    "windows" | "gui" => Subsystem::Windows,
                    other => {
                        return Err(err(format!(
                            "--subsystem must be 'console' or 'windows', got '{}'",
                            other
                        )));
                    }
                };
            }
            "--allow-gui" => allow_gui = true,
            "--bundle-runtime" => bundle_runtime = true,
            "--allow-dlopen" => allow_dlopen = true,
            "--no-auto-ffi" => no_auto_ffi = true,
            "--enforce-budget" => {
                i += 1;
                let raw = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| err("--enforce-budget needs a positive integer step limit"))?;
                let n: i64 = raw.parse().map_err(|_| {
                    err(format!("--enforce-budget expects an integer, got '{raw}'"))
                })?;
                if n <= 0 {
                    return Err(err("--enforce-budget must be > 0"));
                }
                enforce_budget = Some(n);
            }
            "--freestanding" => freestanding = true,
            "--entry" => {
                i += 1;
                entry = Some(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| err("--entry needs a symbol name"))?,
                );
            }
            "--sysroot" => {
                i += 1;
                sysroot = Some(PathBuf::from(
                    args.get(i)
                        .cloned()
                        .ok_or_else(|| err("--sysroot needs a directory path"))?,
                ));
            }
            "--emit-obj" => emit_obj = true,
            "--profile" => {
                i += 1;
                let prof = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| err("--profile needs 'standard' or 'kernel'"))?;
                match prof.as_str() {
                    "standard" => kernel_profile = false,
                    "kernel" => kernel_profile = true,
                    other => {
                        return Err(err(format!(
                            "--profile must be 'standard' or 'kernel', got '{}'",
                            other
                        )));
                    }
                }
            }
            other if other.starts_with("--profile=") => {
                let prof = &other["--profile=".len()..];
                match prof {
                    "standard" => kernel_profile = false,
                    "kernel" => kernel_profile = true,
                    _ => {
                        return Err(err(format!(
                            "--profile must be 'standard' or 'kernel', got '{}'",
                            prof
                        )));
                    }
                }
            }
            "--bytecode" => {
                i += 1;
                let v = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| err("--bytecode needs a .matrixc file"))?;
                if v.starts_with("--") {
                    return Err(err(format!(
                        "--bytecode expects a *.matrixc file path, got flag '{}' \
                         (usage: --bytecode <app.matrixc>)",
                        v
                    )));
                }
                bytecode = Some(PathBuf::from(v));
            }
            "--embed" => {
                i += 1;
                let v = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| err("--embed needs a file or directory"))?;
                if v.starts_with("--") {
                    return Err(err(format!(
                        "--embed expects a file or directory path, got flag '{}'",
                        v
                    )));
                }
                embed.push(v);
            }
            "--staging" => {
                i += 1;
                let v = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| err("--staging needs a file or directory"))?;
                if v.starts_with("--") {
                    return Err(err(format!(
                        "--staging expects a file or directory path, got flag '{}'",
                        v
                    )));
                }
                staging.push(v);
            }
            other if other.starts_with('-') => {
                return Err(err(format!("unknown option '{}'", other)));
            }
            other => {
                if file.is_some() {
                    return Err(err("build takes exactly one source file"));
                }
                file = Some(other.to_string());
            }
        }
        i += 1;
    }
    // Before anything else that could reach the AOT backend: on a machine
    // without a loadable LLVM-C.dll the process died with 0xC06D007E
    // (STATUS_DELAY_LOAD_FAILED) the moment the delay-loaded import was first
    // touched — no `error[...]`, no output file, no clue. Say what is missing.
    if cfg!(windows) && find_llvm_dll().is_none() {
        let mut diag = Diagnostic::new(
            Phase::Build,
            "LLVM-C.dll not found (needed to compile with the native backend); \
             install LLVM 23.1+ or set SPID3R_LLVM_BIN_DIR — see docs/BUILDING.md",
        );
        if let Some(note) = llvm_dll_elsewhere() {
            diag = diag.with_note(note);
        }
        return Err(diag);
    }
    // Pin the genuine DLL by absolute path. The delay-load import resolves by
    // bare name, and the loader searches the application directory and the
    // current directory before `PATH` — so without this, a `LLVM-C.dll` dropped
    // beside `spid3r.exe` or into the project being built runs its `DllMain`
    // inside the toolchain. Must happen before any LLVM call.
    #[cfg(windows)]
    preload_llvm_c();

    let file = file.ok_or_else(|| err("build needs a source file: spid3r build file.matrix"))?;
    for w in crate::config::suspicious_key_warnings(&crate::config::snapshot()) {
        eprintln!("{}", w);
    }
    crate::cli::check_vendor_integrity_for(Some(&file))?;

    // front end: read, parse, semantic-check (programs must have a main)
    let path = Path::new(&file);
    if !path.is_file() {
        return Err(err(format!("'{}' is not a file", file)));
    }

    // Verified automatic [ffi] linking from enclosing spider.toml + spider.lock.
    let mut runtime_ffi_copies: Vec<(PathBuf, String)> = Vec::new();
    if !no_auto_ffi && !freestanding {
        let ffi_links = crate::pkg::ffi_link::collect_project_ffi_links(path).map_err(err)?;
        if !ffi_links.sources.is_empty() {
            eprintln!("note: auto-linking FFI: {}", ffi_links.sources.join("; "));
        }
        for lib in ffi_links.link_libs {
            if !link_libs.contains(&lib) {
                link_libs.push(lib);
            }
        }
        runtime_ffi_copies = ffi_links.runtime_copies;
    }

    // Libraries for `extern fn` symbols, recorded before any linking happens.
    set_link_libs(link_libs);
    // An icon that cannot be read used to be skipped silently, so a typo in
    // `--icon app.ico` produced an executable with the default icon and no
    // indication anything went wrong.
    if let Some(ref ico) = icon {
        if !ico.is_file() {
            return Err(err(format!("--icon '{}' is not a file", ico.display())));
        }
        if ico.metadata().map(|m| m.len() == 0).unwrap_or(true) {
            return Err(err(format!("--icon '{}' is empty", ico.display())));
        }
    }
    // `--bytecode` compiles a stub launcher instead of the application.
    //
    // This is what keeps the app out of the native image: without it the whole
    // program is AOT-compiled into the exe (every function body, every string
    // literal, and a symbol name per function) even though a packaged run only
    // ever executes `main` → `run_payload`. The stub is three lines and calls
    // nothing but the runtime.
    let mut bytecode_bytes: Option<Vec<u8>> = None;
    let (src, file_id): (String, std::sync::Arc<str>) = match &bytecode {
        Some(bc) => {
            if !bc.is_file() {
                return Err(err(format!("--bytecode '{}' is not a file", bc.display())));
            }
            // LB-49: reject non-*.matrixc extensions up front before printing
            // anything, so build never prints `bytecode program: ...` and then
            // aborts claiming the payload contains no program.
            if bc.extension().and_then(|e| e.to_str()) != Some("matrixc") {
                return Err(err(format!(
                    "--bytecode expects a *.matrixc file, got '{}' \
                     (compile with `spid3r compile <file> -o <name>.matrixc`)",
                    bc.display()
                )));
            }
            let bytes = std::fs::read(bc).map_err(|e| {
                Diagnostic::new(
                    Phase::Build,
                    format!("--bytecode: cannot read '{}': {}", bc.display(), e),
                )
            })?;
            // Validate here, not at first launch: a truncated or unrelated file
            // used to build fine and then fail inside the GUI on the target
            // machine, where the error is invisible for a windows-subsystem exe.
            let vm_func = crate::vm::bytecode::deserialize_vmfunc(&bytes).map_err(|e| {
                Diagnostic::new(
                    Phase::Build,
                    format!(
                        "--bytecode '{}' is not valid Spid3r bytecode: {} \
                         (recompile it with `spid3r compile`)",
                        bc.display(),
                        e
                    ),
                )
            })?;
            // LB-12: inform clearly when a GUI bytecode launcher is built
            // without `--bundle-runtime`, and use `run_payload()` instead of
            // `run_payload_strict()` so launching it does not claim the payload
            // is missing or truncated.
            if !bundle_runtime && chunk_uses_gui_natives(&vm_func.chunk) {
                eprintln!(
                    "note: --bytecode '{}' uses GUI natives without --bundle-runtime; \
                     the launcher will require an installed `spid3r` runtime at launch \
                     (pass --bundle-runtime for a self-contained app)",
                    bc.display()
                );
            }
            bytecode_bytes = Some(bytes);
            let stub = if bundle_runtime {
                LAUNCHER_STUB_STRICT
            } else {
                LAUNCHER_STUB_FALLBACK
            };
            (stub.to_string(), std::sync::Arc::from("<launcher>"))
        }
        None => (
            std::fs::read_to_string(path)
                .map_err(|e| err(format!("cannot read '{}': {}", file, e)))?,
            std::sync::Arc::from(file.as_str()),
        ),
    };
    if kernel_profile {
        freestanding = true;
        emit_obj = true;
    }

    let program: Program = crate::parser::parse_file(&src, file_id.clone())?;
    let ext = crate::semantic::Externals {
        strict_types,
        ..Default::default()
    };
    crate::semantic::check_file_with(&program, !kernel_profile, &file, &ext)?;

    let mut gui_natives = has_gui_natives(&program);
    if gui_natives && !allow_gui {
        return Err(Diagnostic::new(
            Phase::Build,
            "program uses GUI natives; the AOT backend does not link the WebView bridge — run it with `spid3r gui`, or pass --allow-gui to build a launcher that hands off to it",
        ));
    }

    // Flatten `import` into one self-contained program so the AOT backend
    // compiles a single module (it has no runtime import window).
    let program = crate::native::modules::flatten_imports(&program, &file)?;

    gui_natives = gui_natives || has_gui_natives(&program);
    if gui_natives && !allow_gui {
        return Err(Diagnostic::new(
            Phase::Build,
            "program uses GUI natives; the AOT backend does not link the WebView bridge — run it with `spid3r gui`, or pass --allow-gui to build a launcher that hands off to it",
        ));
    }
    if gui_natives {
        eprintln!(
            "warning: GUI natives are not linked in AOT builds; they resolve to null, \
             so this binary only works as a launcher for `spid3r gui`"
        );
    }

    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("program")
        .to_string();
    let triple = target.unwrap_or_else(default_triple);
    // The linker invocation is the host's (MSVC on Windows, cc elsewhere) and
    // pulls the host runtime library, so a foreign triple only produced a
    // confusing linker error after a successful compile.
    let host = default_triple();
    if triple != host {
        if !(triple.starts_with("x86_64-") || triple.starts_with("aarch64-")) {
            return Err(err(format!(
                "--target '{}' is not supported: supported cross architectures are x86_64-* and aarch64-* (host is '{}')",
                triple, host
            )));
        }
        if !emit_obj && sysroot.is_none() {
            return Err(err(format!(
                "--target '{}' requires --sysroot <dir> (or --emit-obj for object-only cross output); host is '{}'",
                triple, host
            )));
        }
    }
    if let Some(ref sr) = sysroot {
        if !sr.is_dir() {
            return Err(err(format!(
                "--sysroot '{}' does not exist or is not a directory",
                sr.display()
            )));
        }
    }
    let out = if emit_obj {
        out.unwrap_or_else(|| {
            let ext = if triple.contains("windows") {
                "obj"
            } else {
                "o"
            };
            format!("{}.{}", stem, ext)
        })
    } else {
        normalize_exe_path(out.unwrap_or_else(|| default_exe(&stem)), &triple)
    };
    let out_path = PathBuf::from(&out);

    let meta = BuildMeta {
        icon,
        product_name,
        version,
        subsystem,
        allow_gui,
        bundle_runtime,
        target_cpu,
        allow_dlopen,
        enforce_budget,
        freestanding,
        entry,
        sysroot,
        emit_obj,
        kernel_profile,
    };

    // Collect and validate the payload *before* compiling and linking: a bad
    // `--embed`/`--bytecode` combination used to be detected after the linker
    // had already written the executable, so the build failed but left a
    // half-finished artifact behind (and wasted a full AOT compile).
    let mut entries = if embed.is_empty() && staging.is_empty() {
        Vec::new()
    } else {
        collect_embed_and_staging(&embed, &staging, path)?
    };
    // `--bytecode` embeds the compiled program under its own file name; the
    // payload reader prefers a `.matrixc` entry over a `.matrix` one.
    let mut bytecode_summary: Option<(String, usize)> = None;
    if let Some(bc) = &bytecode {
        let name = bc
            .file_name()
            .map(|n| n.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| "app.matrixc".to_string());
        // Already read and validated above; reuse the bytes instead of a
        // second read that could pick up a different file.
        let data = bytecode_bytes.take().ok_or_else(|| {
            Diagnostic::new(Phase::Build, "--bytecode: program bytes are missing")
        })?;
        if entries.iter().any(|(n, _)| n == &name) {
            return Err(Diagnostic::new(
                Phase::Build,
                format!(
                    "--bytecode '{}' collides with an --embed/--staging entry of the same name",
                    name
                ),
            ));
        }
        bytecode_summary = Some((name.clone(), data.len()));
        entries.push((name, data));
    }
    // Two `--embed`/`--staging` specs can expand to the same entry name (`--embed ui
    // --embed ui/index.html`): the payload reader folds entries into a map, so
    // which copy won used to depend on iteration order. Reject it here, while
    // the user can still tell which flag to drop.
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (name, _) in &entries {
        if !seen.insert(name.as_str()) {
            return Err(Diagnostic::new(
                Phase::Build,
                format!(
                    "--embed/--staging produced two entries named '{}'; the payload cannot hold both \
                     (check for a repeated or overlapping --embed/--staging path)",
                    name
                ),
            ));
        }
    }
    // A payload without a program is dead weight: `run_payload()` refuses it at
    // launch ("no .matrixc or .matrix program"), and for a windows-subsystem exe
    // that refusal is invisible. This used to be checked for `--bundle-runtime`
    // only, so `build launcher.matrix --embed ui` exited 0 and produced a binary
    // that could never start.
    let has_program = entries
        .iter()
        .any(|(n, _)| n.ends_with(".matrix") || n.ends_with(".mt") || n.ends_with(".matrixc"));
    if !has_program && (bundle_runtime || !entries.is_empty()) {
        return Err(Diagnostic::new(
            Phase::Build,
            "the payload would contain no program: add `--bytecode app.matrixc` or \
             `--embed app.matrix` (a payload without a program cannot be launched)",
        ));
    }
    if let Some((name, len)) = bytecode_summary {
        println!("bytecode program: {} ({} bytes)", name, len);
    }
    // `--bundle-runtime` ships the toolchain itself: the launcher hands off to
    // a runtime extracted from this payload, so the target machine needs no
    // Spid3r install. The entry name is what `run_payload()` looks for.
    let mut runtime_len: Option<usize> = None;
    if bundle_runtime {
        let self_exe = std::env::current_exe().map_err(|e| {
            Diagnostic::new(
                Phase::Build,
                format!("--bundle-runtime: cannot locate the running spid3r: {}", e),
            )
        })?;
        let data = std::fs::read(&self_exe).map_err(|e| {
            Diagnostic::new(
                Phase::Build,
                format!(
                    "--bundle-runtime: cannot read '{}': {}",
                    self_exe.display(),
                    e
                ),
            )
        })?;
        runtime_len = Some(data.len());
        entries.push((crate::native::payload::RUNTIME_ENTRY.to_string(), data));
    }

    // Every intermediate lives in one private directory for this build, and
    // `TempBuildDir`'s `Drop` removes it on both the success and the failure
    // path. Predictable names in the shared temp directory
    // (`spid3r_{stem}_{pid}.o`) let a same-user process pre-create a hardlink
    // there (`mklink /H`) and have the compiler clobber an arbitrary file — or
    // feed a doctored `.res` to the linker.
    let build_dir = TempBuildDir::new()?;
    let obj_path = build_dir.path().join(format!("spid3r_{}.o", stem));
    let report = build_native(
        &program,
        &triple,
        release,
        &obj_path,
        &out_path,
        &meta,
        build_dir.path(),
    )?;
    if !emit_obj && !runtime_ffi_copies.is_empty() {
        let out_dir = out_path
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for (src_lib, fname) in &runtime_ffi_copies {
            if fname.is_empty()
                || fname == "."
                || fname == ".."
                || fname.contains('/')
                || fname.contains('\\')
                || fname.contains(':')
            {
                return Err(Diagnostic::new(
                    Phase::Build,
                    format!("refusing unsafe runtime library filename '{}'", fname),
                ));
            }
            let dst = out_dir.join(fname);
            if let Ok(dmeta) = std::fs::symlink_metadata(&dst) {
                if dmeta.file_type().is_symlink() {
                    return Err(Diagnostic::new(
                        Phase::Build,
                        format!(
                            "refusing to overwrite symlinked runtime library '{}'",
                            dst.display()
                        ),
                    ));
                }
            }
            let tmp = out_dir.join(format!(".tmp_{}_{}_{}", fname, std::process::id(), nanos));
            std::fs::copy(src_lib, &tmp).map_err(|e| {
                Diagnostic::new(
                    Phase::Build,
                    format!("cannot stage runtime library '{}': {}", fname, e),
                )
            })?;
            if let Err(e) = std::fs::rename(&tmp, &dst) {
                let _ = std::fs::remove_file(&tmp);
                return Err(Diagnostic::new(
                    Phase::Build,
                    format!("cannot install runtime library '{}': {}", dst.display(), e),
                ));
            }
        }
    }
    if !entries.is_empty() {
        let total: usize = entries.iter().map(|(_, d)| d.len()).sum();
        let sign_seed = {
            let mut found = None;
            for var in ["SPID3R_PAYLOAD_SIGN_KEY", "SPID3R_SIGN_KEY"] {
                if let Ok(val) = std::env::var(var) {
                    if !val.trim().is_empty() {
                        let seed =
                            crate::native::payload::parse_seed_hex(&val, var).map_err(err)?;
                        found = Some(seed);
                        break;
                    }
                }
            }
            found
        };
        if let Some(seed) = sign_seed {
            let pk =
                crate::native::payload::append_signed(&out_path, &entries, &seed).map_err(|e| {
                    Diagnostic::new(
                        Phase::Build,
                        format!(
                            "cannot embed signed files into '{}': {}",
                            out_path.display(),
                            e
                        ),
                    )
                })?;
            println!(
                "embedded {} signed file(s), {} bytes (Ed25519 pubkey: {})",
                entries.len(),
                total,
                crate::pkg::sha256::hex_encode(&pk)
            );
        } else {
            crate::native::payload::append(&out_path, &entries).map_err(|e| {
                Diagnostic::new(
                    Phase::Build,
                    format!("cannot embed files into '{}': {}", out_path.display(), e),
                )
            })?;
            println!("embedded {} file(s), {} bytes", entries.len(), total);
        }
        if let Some(len) = runtime_len {
            println!(
                "bundled runtime: {} bytes (app runs without an installed spid3r)",
                len
            );
        }
    }
    println!("{}", report);
    Ok(0)
}

/// Compile a parsed, checked program to an AOT native executable at `out_path`
/// without printing CLI build banners (used by `spid3r run --native` cache).
pub fn build_program_aot(
    program: &Program,
    stem: &str,
    out_path: &Path,
    release: bool,
    enforce_budget: Option<i64>,
) -> Result<(), Diagnostic> {
    if has_gui_natives(program) {
        return Err(Diagnostic::new(
            Phase::Build,
            "program uses GUI natives; the AOT backend does not link the WebView bridge — run it with `spid3r gui`",
        ));
    }
    let triple = default_triple();
    let build_dir = TempBuildDir::new()?;
    let obj_path = build_dir.path().join(format!("spid3r_{}.o", stem));
    let meta = BuildMeta {
        enforce_budget,
        ..BuildMeta::default()
    };
    let _ = build_native(
        program,
        &triple,
        release,
        &obj_path,
        out_path,
        &meta,
        build_dir.path(),
    )?;
    Ok(())
}

/// Ceilings for one `--embed` walk.
///
/// `Path::is_dir()` follows reparse points and `mklink /J` needs no privileges,
/// so `--embed ui` over a tree containing a junction used to either sweep
/// unrelated files (a junction to `C:\Users`) or recurse until the stack or the
/// disk ran out (a junction cycle). The limits below turn both into a
/// diagnostic, and the depth cap also bounds a cycle the symlink check misses.
const MAX_EMBED_DEPTH: usize = 32;
const MAX_EMBED_ENTRIES: usize = 10_000;
const MAX_EMBED_BYTES: u64 = 512 * 1024 * 1024;

/// Running totals for one `--embed` walk.
#[derive(Default)]
struct EmbedBudget {
    entries: usize,
    bytes: u64,
}

impl EmbedBudget {
    fn limit_error(what: &str, limit: impl std::fmt::Display) -> Diagnostic {
        Diagnostic::new(
            Phase::Usage,
            format!(
                "--embed: {} limit exceeded ({}); narrow the --embed paths",
                what, limit
            ),
        )
    }
}

/// Expand `--embed` and `--staging` specs into `(path, contents)` pairs.
///
/// `--embed` keeps paths relative to the source file's directory (`--embed ui`
/// becomes `ui/index.html`, `ui/app.js`, etc.) and consistently rejects any
/// path outside that directory — both absolute paths and `..` traversals —
/// pointing the user at `--staging` (`LB-53`).
///
/// `--staging` accepts external build/staging files or directories and re-roots
/// their contents cleanly into the payload root (`LB-13`). Dot-entries and
/// symlinks are skipped in both modes.
fn collect_embed_and_staging(
    embed_specs: &[String],
    staging_specs: &[String],
    source: &Path,
) -> Result<Vec<(String, Vec<u8>)>, Diagnostic> {
    let base_raw = source.parent().unwrap_or(Path::new("."));
    let base = if base_raw.as_os_str().is_empty() {
        Path::new(".")
    } else {
        base_raw
    };
    let base_canon = std::fs::canonicalize(base).unwrap_or_else(|_| base.to_path_buf());
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    let mut budget = EmbedBudget::default();

    for spec in embed_specs {
        let spec_path = Path::new(spec);
        // Resolve relative specs against the source file's directory so builds
        // do not depend on the caller's working directory.
        let p = if spec_path.is_absolute() {
            spec_path.to_path_buf()
        } else {
            base.join(spec_path)
        };
        let md = std::fs::symlink_metadata(&p).map_err(|_| {
            Diagnostic::new(
                Phase::Usage,
                format!(
                    "--embed '{}': no such file or directory (looked in '{}')",
                    spec,
                    base.display()
                ),
            )
        })?;
        if md.file_type().is_symlink() {
            return Err(Diagnostic::new(
                Phase::Usage,
                format!(
                    "--embed '{}': symbolic links and junctions are not followed",
                    spec
                ),
            ));
        }
        // LB-53: unify external-path rejection for both absolute paths and `..`
        // traversals. Any path that resolves outside `base` is rejected cleanly
        // with a pointer to `--staging <path>`.
        let p_canon = std::fs::canonicalize(&p).map_err(|e| {
            Diagnostic::new(
                Phase::Usage,
                format!("--embed '{}': cannot resolve path: {}", spec, e),
            )
        })?;
        if p_canon.strip_prefix(&base_canon).is_err() {
            return Err(Diagnostic::new(
                Phase::Usage,
                format!(
                    "--embed '{}': path is outside '{}' (not a safe relative path); \
                     use `--staging <path>` to re-root external artifacts into the payload",
                    spec,
                    base.display()
                ),
            ));
        }
        if md.is_dir() {
            collect_dir(&p_canon, &base_canon, &mut out, 0, &mut budget)?;
        } else if md.is_file() {
            push_entry(&p_canon, &base_canon, &mut out, &mut budget)?;
        } else {
            return Err(Diagnostic::new(
                Phase::Usage,
                format!("--embed '{}': not a regular file or directory", spec),
            ));
        }
    }

    for spec in staging_specs {
        let p = Path::new(spec);
        let md = std::fs::symlink_metadata(p).map_err(|_| {
            Diagnostic::new(
                Phase::Usage,
                format!("--staging '{}': no such file or directory", spec),
            )
        })?;
        if md.file_type().is_symlink() {
            return Err(Diagnostic::new(
                Phase::Usage,
                format!(
                    "--staging '{}': symbolic links and junctions are not followed",
                    spec
                ),
            ));
        }
        if md.is_dir() {
            collect_dir(p, p, &mut out, 0, &mut budget)?;
        } else if md.is_file() {
            let base_name = p
                .file_name()
                .ok_or_else(|| {
                    Diagnostic::new(
                        Phase::Usage,
                        format!("--staging '{}': cannot determine file name", spec),
                    )
                })?
                .to_string_lossy()
                .replace('\\', "/");
            push_named_entry(p, base_name, &mut out, &mut budget)?;
        } else {
            return Err(Diagnostic::new(
                Phase::Usage,
                format!("--staging '{}': not a regular file or directory", spec),
            ));
        }
    }

    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn collect_dir(
    dir: &Path,
    base: &Path,
    out: &mut Vec<(String, Vec<u8>)>,
    depth: usize,
    budget: &mut EmbedBudget,
) -> Result<(), Diagnostic> {
    if depth >= MAX_EMBED_DEPTH {
        return Err(EmbedBudget::limit_error(
            &format!("recursion depth (at '{}')", dir.display()),
            MAX_EMBED_DEPTH,
        ));
    }
    let mut children: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| {
            Diagnostic::new(
                Phase::Usage,
                format!("cannot read '{}': {}", dir.display(), e),
            )
        })?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .map(|n| !n.starts_with('.'))
                .unwrap_or(false)
        })
        .collect();
    children.sort();
    for child in children {
        // `symlink_metadata` does not follow the link, unlike `is_dir()` /
        // `is_file()`: a junction must be skipped, not walked.
        let md = match std::fs::symlink_metadata(&child) {
            Ok(md) => md,
            Err(e) => {
                eprintln!(
                    "warning: --embed: cannot inspect '{}': {} (skipped)",
                    child.display(),
                    e
                );
                continue;
            }
        };
        let ft = md.file_type();
        if ft.is_symlink() {
            eprintln!(
                "warning: --embed: '{}' is a symbolic link or junction; not followed (skipped)",
                child.display()
            );
            continue;
        }
        if ft.is_dir() {
            collect_dir(&child, base, out, depth + 1, budget)?;
        } else if ft.is_file() {
            push_entry(&child, base, out, budget)?;
        }
    }
    Ok(())
}

fn push_entry(
    file: &Path,
    base: &Path,
    out: &mut Vec<(String, Vec<u8>)>,
    budget: &mut EmbedBudget,
) -> Result<(), Diagnostic> {
    let rel = file.strip_prefix(base).map_err(|_| {
        Diagnostic::new(
            Phase::Usage,
            format!(
                "--embed: '{}' is outside '{}' (use `--staging <path>` to re-root external artifacts)",
                file.display(),
                base.display()
            ),
        )
    })?;
    let name = rel.to_string_lossy().replace('\\', "/");
    push_named_entry(file, name, out, budget)
}

fn push_named_entry(
    file: &Path,
    name: String,
    out: &mut Vec<(String, Vec<u8>)>,
    budget: &mut EmbedBudget,
) -> Result<(), Diagnostic> {
    if budget.entries + 1 > MAX_EMBED_ENTRIES {
        return Err(EmbedBudget::limit_error("file count", MAX_EMBED_ENTRIES));
    }
    // Check the size before reading: a single multi-gigabyte file must not be
    // pulled into memory only to be rejected afterwards.
    let size = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
    if budget.bytes.saturating_add(size) > MAX_EMBED_BYTES {
        return Err(EmbedBudget::limit_error(
            "total size (MiB)",
            MAX_EMBED_BYTES / (1024 * 1024),
        ));
    }
    let data = std::fs::read(file).map_err(|e| {
        Diagnostic::new(
            Phase::Usage,
            format!("cannot read '{}': {}", file.display(), e),
        )
    })?;
    budget.entries += 1;
    budget.bytes = budget.bytes.saturating_add(data.len() as u64);
    out.push((name, data));
    Ok(())
}

/// Compile + link, returning a short human-readable report.
///
/// `tmp` is a private scratch directory owned by the caller (see
/// [`TempBuildDir`]); every intermediate goes there.
pub fn build_native(
    program: &Program,
    triple: &str,
    opt: bool,
    obj_path: &Path,
    out_path: &Path,
    meta: &BuildMeta,
    tmp: &Path,
) -> Result<String, Diagnostic> {
    if has_gui_natives(program) && !meta.allow_gui {
        return Err(Diagnostic::new(
            Phase::Build,
            "program uses GUI natives; the AOT backend does not link the WebView bridge — run it with `spid3r gui`, or pass --allow-gui to build a launcher that hands off to it",
        ));
    }
    // 1. LLVM IR
    let module = crate::native::ir::build_module_with_opts(
        program,
        "spid3r_program",
        &crate::native::ir::IrOptions {
            target_triple: Some(triple.to_string()),
            allow_dlopen: meta.allow_dlopen,
            enforce_budget: meta.enforce_budget,
            freestanding: meta.freestanding,
            entry_symbol: meta.entry.clone(),
            kernel_profile: meta.kernel_profile,
        },
    )
    .map_err(|e| Diagnostic::new(Phase::Usage, e))?;
    if std::env::var_os("SPID3R_DUMP_IR").is_some() {
        eprintln!("{}", module.to_string());
    }
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent).map_err(|e| {
                Diagnostic::new(
                    Phase::Usage,
                    format!(
                        "cannot create output directory '{}': {}",
                        parent.display(),
                        e
                    ),
                )
            })?;
        }
    }
    // 2. object file (COMP-02: content-addressed .o cache skips LLVM codegen on unchanged IR)
    let obj_target = if meta.emit_obj { out_path } else { obj_path };
    let cache_key = if obj_cache_enabled() {
        Some(obj_cache_key_ext(
            triple,
            meta.target_cpu.as_deref(),
            opt,
            meta.freestanding,
            meta.kernel_profile,
            meta.entry.as_deref(),
            &module.to_string(),
        ))
    } else {
        None
    };
    let cache_hit = cache_key
        .as_deref()
        .is_some_and(|key| obj_cache_try_restore(key, obj_target));
    if !cache_hit {
        let profile = if meta.kernel_profile {
            crate::native::llvm::EmitProfile::Kernel
        } else {
            crate::native::llvm::EmitProfile::Standard
        };
        crate::native::llvm::emit_object_with_profile(
            &module,
            triple,
            meta.target_cpu.as_deref(),
            opt,
            profile,
            obj_target,
        )
        .map_err(|e| Diagnostic::new(Phase::Usage, e))?;
        if let Some(key) = cache_key.as_deref() {
            obj_cache_store(key, obj_target);
        }
    }
    if meta.emit_obj {
        write_sha256_sidecar(out_path)?;
        return Ok(format!(
            "emitted object {} ({} {} bit, {})",
            out_path.display(),
            triple,
            if triple.contains("i686") || triple.contains("i586") {
                32
            } else {
                64
            },
            if opt { "release" } else { "debug" }
        ));
    }
    // 3. link against the runtime staticlib
    link_executable(obj_path, out_path, triple, meta, opt, tmp)?;
    if triple != default_triple() {
        write_sha256_sidecar(out_path)?;
    }
    Ok(format!(
        "built {} ({} {} bit, {})",
        out_path.display(),
        triple,
        if triple.contains("i686") || triple.contains("i586") {
            32
        } else {
            64
        },
        if opt { "release" } else { "debug" }
    ))
}

/// The host triple, matching LLVM's notion.
///
/// Prefers the triple the toolchain was built for, which `build.rs` passes
/// through as `SPID3R_TARGET`. The table below is only a fallback: it assumes
/// MSVC on Windows and glibc on Linux, so it misreports a `*-windows-gnu` or
/// `*-linux-musl` host and `--target <host triple>` was then rejected as
/// foreign by [`cmd_build`].
pub fn default_triple() -> String {
    if let Some(target) = option_env!("SPID3R_TARGET") {
        if !target.is_empty() {
            return target.to_string();
        }
    }
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "x86_64-pc-windows-msvc".to_string(),
        ("windows", "x86") => "i686-pc-windows-msvc".to_string(),
        ("windows", "aarch64") => "aarch64-pc-windows-msvc".to_string(),
        ("macos", "x86_64") => "x86_64-apple-darwin".to_string(),
        ("macos", "aarch64") => "aarch64-apple-darwin".to_string(),
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu".to_string(),
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu".to_string(),
        ("linux", "x86") => "i686-unknown-linux-gnu".to_string(),
        (os, arch) => format!("{}-unknown-{}", arch, os),
    }
}

/// Locate the directory holding the LLVM-C import library / shared library,
/// mirroring `build.rs`'s search order. The installer ships `LLVM-C.lib` next
/// to `spid3r.exe`, so that directory is tried right after the overrides.
fn find_llvm_lib_dir() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("SPID3R_LLVM_LIB_DIR") {
        let p = PathBuf::from(p);
        if p.is_dir() {
            return Some(p);
        }
    }
    if cfg!(windows) {
        if let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(Path::to_path_buf))
        {
            if dir.join("LLVM-C.lib").is_file() {
                return Some(dir);
            }
        }
    }
    if let Ok(p) = std::env::var("LLVM_SYS_231_PREFIX") {
        let dir = Path::new(&p).join("lib");
        if dir.is_dir() {
            return Some(dir);
        }
    }
    if !cfg!(windows) {
        for cmd in ["llvm-config-23", "llvm-config", "llvm-config-24"] {
            if let Ok(out) = Command::new(cmd).arg("--libdir").output() {
                if out.status.success() {
                    let dir =
                        PathBuf::from(String::from_utf8_lossy(&out.stdout).trim().to_string());
                    if dir.is_dir() {
                        return Some(dir);
                    }
                }
            }
        }
    }
    let candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\LLVM-23\lib",
            r"C:\Program Files\LLVM\lib",
            r"C:\Program Files (x86)\LLVM\lib",
        ]
    } else if cfg!(target_os = "macos") {
        &["/usr/local/lib", "/opt/homebrew/lib", "/usr/lib"]
    } else {
        &[
            "/usr/lib/llvm-23/lib",
            "/usr/lib/llvm-24/lib",
            "/usr/local/lib",
            "/usr/lib/x86_64-linux-gnu",
            "/usr/lib",
        ]
    };
    candidates
        .iter()
        .map(Path::new)
        .find(|p| p.is_dir())
        .map(|p| p.to_path_buf())
}

/// Locate `LLVM-C.dll` for the pre-flight check **and** for the preload.
///
/// Two jobs, and the order below serves the second:
///
/// * Diagnose a missing DLL before the delay-load stub aborts the process with
///   `0xC06D007E` (no `error[...]`, no output file).
/// * Pick the file [`preload_llvm_c`] loads by absolute path. The delay-load
///   import resolves `LLVM-C.dll` by **bare name** through the unhardened
///   loader search, where the application directory and the *current
///   directory* both win over `PATH` — so a `LLVM-C.dll` dropped beside
///   `spid3r.exe`, or in a project directory a developer just cloned, would run
///   its `DllMain` inside the toolchain. Loading the genuine file first makes
///   the later `LoadLibrary("LLVM-C.dll")` return that module.
///
/// Order: explicit overrides → standard LLVM install locations → `PATH`
/// **excluding** the current directory and the executable's own directory →
/// the executable's directory last (the installer and `build.rs` put the DLL
/// there, and that directory is already trusted for the running binary).
fn find_llvm_dll() -> Option<PathBuf> {
    const NAME: &str = "LLVM-C.dll";

    // 1. Explicit overrides.
    if let Ok(dir) = std::env::var("SPID3R_LLVM_BIN_DIR") {
        let dll = Path::new(&dir).join(NAME);
        if dll.is_file() {
            prepend_to_path(Path::new(&dir));
            return Some(dll);
        }
    }
    if let Ok(prefix) = std::env::var("LLVM_SYS_231_PREFIX") {
        let dll = Path::new(&prefix).join("bin").join(NAME);
        if dll.is_file() {
            return Some(dll);
        }
    }
    // 2. The unzipped official release archive (the documented layout,
    //    `C:\LLVM-23`), then the stock installer's locations. The order
    //    matters: whichever DLL this returns is PINNED by `preload_llvm_c`,
    //    so a machine with both LLVM 18 and LLVM 23 must resolve 23 here —
    //    the code links against LLVM 23's C API and an older DLL misses its
    //    newer entry points (0xC06D007F before the first diagnostic).
    for base in [
        r"C:\LLVM-23\bin",
        r"C:\Program Files\LLVM\bin",
        r"C:\Program Files (x86)\LLVM\bin",
    ] {
        let dll = Path::new(base).join(NAME);
        if dll.is_file() {
            return Some(dll);
        }
    }
    // 3. `PATH`, minus the two directories the loader searches before it.
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(Path::to_path_buf));
    let cwd = std::env::current_dir().ok();
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            if cwd.as_deref() == Some(dir.as_path()) || exe_dir.as_deref() == Some(dir.as_path()) {
                continue;
            }
            let dll = dir.join(NAME);
            if dll.is_file() {
                return Some(dll);
            }
        }
    }
    // 4. Beside the executable: the installer layout.
    exe_dir.map(|d| d.join(NAME)).filter(|p| p.is_file())
}

/// Load `LLVM-C.dll` by absolute path before the delay-load import resolves it
/// by name.
///
/// Windows matches loaded modules by base name, so the delay-load helper's
/// later `LoadLibrary("LLVM-C.dll")` returns this module instead of searching
/// the application/current directory first. A failure here is not fatal: the
/// import still resolves the old way, and the caller has already established
/// that some copy exists.
#[cfg(windows)]
fn preload_llvm_c() {
    let Some(dll) = find_llvm_dll() else {
        return;
    };
    // SAFETY: `load_library_ex_w` builds a NUL-terminated UTF-16 buffer from a
    // valid path. The returned handle is intentionally never freed: dropping it
    // would unload the module while generated code can still call into it.
    if !unsafe { win::load_library_ex_w(&dll) } {
        crate::logging::record("build", &format!("could not preload '{}'", dll.display()));
    }
}

/// The one Win32 call needed to pin `LLVM-C.dll`.
#[cfg(windows)]
mod win {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(
            file_name: *const u16,
            file: *mut core::ffi::c_void,
            flags: u32,
        ) -> *mut core::ffi::c_void;
    }

    /// `LoadLibraryExW(path, NULL, LOAD_WITH_ALTERED_SEARCH_PATH)`.
    ///
    /// The altered-search flag makes the DLL's own dependencies resolve beside
    /// it rather than against the process search order.
    ///
    /// # Safety
    /// Caller must keep the returned handle alive for as long as the module is
    /// needed (this call site never frees it).
    pub unsafe fn load_library_ex_w(path: &Path) -> bool {
        const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let handle = LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            LOAD_WITH_ALTERED_SEARCH_PATH,
        );
        !handle.is_null()
    }
}

/// Put `dir` first on `PATH` for the rest of the process.
///
/// A delay-loaded import resolves through the loader's normal search, so this is
/// what makes `SPID3R_LLVM_BIN_DIR` mean anything at run time. Child processes
/// (`link.exe`, `rc.exe`) inherit the extra entry, which is harmless.
fn prepend_to_path(dir: &Path) {
    let mut paths = vec![dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    if let Ok(joined) = std::env::join_paths(paths) {
        std::env::set_var("PATH", joined);
    }
}

/// Where else a copy of `LLVM-C.dll` sits, for the "not found" note.
///
/// Reporting this is the difference between "install LLVM" (wrong — it *is*
/// installed) and "LLVM is installed, but its `bin` directory is not on `PATH`".
fn llvm_dll_elsewhere() -> Option<String> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("LLVM_SYS_231_PREFIX") {
        dirs.push(Path::new(&p).join("bin"));
    }
    dirs.push(PathBuf::from(r"C:\LLVM-23\bin"));
    dirs.push(PathBuf::from(r"C:\Program Files\LLVM\bin"));
    dirs.push(PathBuf::from(r"C:\Program Files (x86)\LLVM\bin"));
    dirs.iter()
        .map(|d| d.join("LLVM-C.dll"))
        .find(|p| p.is_file())
        .map(|p| {
            format!(
                "'{}' exists but is not on PATH; add that directory to PATH \
                 (or set SPID3R_LLVM_BIN_DIR to it)",
                p.display()
            )
        })
}

fn write_sha256_sidecar(artifact: &Path) -> Result<(), Diagnostic> {
    let bytes = std::fs::read(artifact).map_err(|e| {
        Diagnostic::new(
            Phase::Build,
            format!(
                "cannot read '{}' for sha256 sidecar: {e}",
                artifact.display()
            ),
        )
    })?;
    let hex = crate::pkg::sha256_hex(&bytes);
    let fname = artifact
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("artifact");
    let sidecar = PathBuf::from(format!("{}.sha256", artifact.display()));
    std::fs::write(&sidecar, format!("{hex}  {fname}\n")).map_err(|e| {
        Diagnostic::new(
            Phase::Build,
            format!("cannot write '{}': {e}", sidecar.display()),
        )
    })?;
    Ok(())
}

/// Find `libspid3r.a` / `spid3r.lib` inside an explicit `--sysroot`.
fn find_sysroot_staticlib(sysroot: &Path, triple: &str) -> Result<PathBuf, Diagnostic> {
    let lib_name = if triple.contains("windows") {
        "spid3r_lang.lib"
    } else {
        "libspid3r_lang.a"
    };
    let candidates = [
        sysroot.join("lib").join(lib_name),
        sysroot.join("usr").join("lib").join(lib_name),
        sysroot.join(lib_name),
    ];
    for c in &candidates {
        if c.is_file() {
            return Ok(c.clone());
        }
    }
    Err(err(format!(
        "cross-compile for '{}' requires '{}' inside --sysroot '{}'",
        triple,
        lib_name,
        sysroot.display()
    )))
}

/// Find `libspid3r.a` / `spid3r.lib` via environment overrides, sysroot layout,
/// or Cargo target directories (see [`super::find_staticlib`]).
fn find_staticlib() -> Result<PathBuf, Diagnostic> {
    super::find_staticlib()
}

/// Locate an ELF64 linker for `x86_64-unknown-yamos` (`ld.lld`, `x86_64-elf-ld`, or `ld`).
fn find_yamos_linker() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("SPID3R_YAM_LINKER") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Program Files\LLVM\bin\ld.lld.exe",
            r"C:\LLVM-23\bin\ld.lld.exe",
            r"C:\Program Files (x86)\LLVM\bin\ld.lld.exe",
        ]
    } else {
        &["/usr/bin/ld.lld", "/usr/local/bin/ld.lld"]
    };
    for c in candidates {
        let p = Path::new(c);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    for tool in ["ld.lld", "x86_64-elf-ld", "ld"] {
        if let Some(p) = which_program(tool) {
            return Some(p);
        }
    }
    None
}

fn find_sysroot_file(sysroot: &Path, name: &str) -> Option<PathBuf> {
    [
        sysroot.join("lib").join(name),
        sysroot.join("usr").join("lib").join(name),
        sysroot.join(name),
    ]
    .into_iter()
    .find(|p| p.is_file())
}

/// SEC-B: Verify YamOS `libspid3r_lang.a` against `runtime-manifest.json` (SHA-256 + Ed25519).
/// Defaults `SPID3R_RUNTIME_REQUIRE_PIN=1` for `x86_64-unknown-yamos` unless explicitly disabled.
fn verify_yamos_runtime_manifest(lib: &Path, sysroot: &Path) -> Result<(), Diagnostic> {
    let require_pin = match std::env::var("SPID3R_RUNTIME_REQUIRE_PIN") {
        Ok(v) => !matches!(v.trim(), "0" | "false" | "FALSE" | "no" | "NO"),
        Err(_) => true,
    };
    let manifest_path = [
        lib.parent().map(|d| d.join("runtime-manifest.json")),
        Some(sysroot.join("lib").join("runtime-manifest.json")),
        Some(
            sysroot
                .join("usr")
                .join("lib")
                .join("runtime-manifest.json"),
        ),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.is_file());

    let Some(mpath) = manifest_path else {
        if require_pin {
            return Err(Diagnostic::new(
                Phase::Corrupt,
                format!(
                    "YamOS runtime staticlib '{}' has no signed runtime-manifest.json (SPID3R_RUNTIME_REQUIRE_PIN=1)",
                    lib.display()
                ),
            ));
        }
        return Ok(());
    };
    let text = std::fs::read_to_string(&mpath).map_err(|e| {
        Diagnostic::new(
            Phase::Corrupt,
            format!("cannot read runtime manifest '{}': {e}", mpath.display()),
        )
    })?;
    let val = crate::stdlib::json_parse_str(&text).map_err(|e| {
        Diagnostic::new(
            Phase::Corrupt,
            format!(
                "invalid JSON in runtime manifest '{}': {e}",
                mpath.display()
            ),
        )
    })?;
    let crate::value::Value::Map(m) = val else {
        return Err(Diagnostic::new(
            Phase::Corrupt,
            format!(
                "runtime manifest '{}' must be a JSON object",
                mpath.display()
            ),
        ));
    };
    let get_str = |map: &crate::value::collections::MapData, key: &str| -> Option<String> {
        let idx = map.find(&crate::value::MapKey::Str(key.into()))?;
        match map.get_value_at(idx) {
            Some(crate::value::Value::Str(s)) => Some(s.to_string()),
            _ => None,
        }
    };
    let guard = m.lock().unwrap();
    let expected_sha = get_str(&guard, "staticlib_sha256")
        .or_else(|| get_str(&guard, "sha256"))
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| {
            Diagnostic::new(
                Phase::Corrupt,
                format!(
                    "runtime manifest '{}' has invalid staticlib_sha256",
                    mpath.display()
                ),
            )
        })?;
    let staticlib_name = get_str(&guard, "staticlib_name").unwrap_or_default();
    let lib_bytes = std::fs::read(lib).map_err(|e| {
        Diagnostic::new(
            Phase::Corrupt,
            format!("cannot read runtime staticlib '{}': {e}", lib.display()),
        )
    })?;
    let actual_sha = crate::pkg::sha256_hex(&lib_bytes);
    if actual_sha != expected_sha {
        return Err(Diagnostic::new(
            Phase::Corrupt,
            format!(
                "runtime staticlib integrity check failed for '{}': expected {}, got {}",
                lib.display(),
                expected_sha,
                actual_sha
            ),
        ));
    }

    let sec_b = guard
        .find(&crate::value::MapKey::Str("sec_b".into()))
        .and_then(|i| guard.get_value_at(i));
    if let Some(crate::value::Value::Map(sm)) = sec_b {
        let sg = sm.lock().unwrap();
        let pk_hex = get_str(&sg, "pubkey_hex")
            .map(|s| s.trim().to_ascii_lowercase())
            .ok_or_else(|| {
                Diagnostic::new(Phase::Corrupt, "runtime manifest sec_b missing pubkey_hex")
            })?;
        let payload = get_str(&sg, "payload").ok_or_else(|| {
            Diagnostic::new(Phase::Corrupt, "runtime manifest sec_b missing payload")
        })?;
        let sig_hex = get_str(&sg, "sig_hex").ok_or_else(|| {
            Diagnostic::new(Phase::Corrupt, "runtime manifest sec_b missing sig_hex")
        })?;
        let trusted_ok = match std::env::var("SPID3R_RUNTIME_TRUST_PK") {
            Ok(v) if !v.trim().is_empty() => {
                v.split(',').any(|k| k.trim().eq_ignore_ascii_case(&pk_hex))
            }
            _ => pk_hex == crate::YAMOS_RUNTIME_TRUST_PK_HEX,
        };
        if !trusted_ok {
            return Err(Diagnostic::new(
                Phase::Corrupt,
                format!("runtime manifest signed by untrusted key {}", pk_hex),
            ));
        }
        let expected_payload = format!("SPID3R-SEC-B-V1:{staticlib_name}:{expected_sha}");
        if payload != expected_payload {
            return Err(Diagnostic::new(
                Phase::Corrupt,
                "runtime manifest sec_b payload mismatch",
            ));
        }
        let pk_b = crate::pkg::sha256::hex_decode(&pk_hex)
            .filter(|b| b.len() == 32)
            .ok_or_else(|| Diagnostic::new(Phase::Corrupt, "invalid sec_b pubkey_hex"))?;
        let sig_b = crate::pkg::sha256::hex_decode(sig_hex.trim())
            .filter(|b| b.len() == 64)
            .ok_or_else(|| Diagnostic::new(Phase::Corrupt, "invalid sec_b sig_hex"))?;
        let mut pk_arr = [0u8; 32];
        pk_arr.copy_from_slice(&pk_b);
        let mut sig_arr = [0u8; 64];
        sig_arr.copy_from_slice(&sig_b);
        if !crate::pkg::ed25519::verify(&pk_arr, payload.as_bytes(), &sig_arr) {
            return Err(Diagnostic::new(
                Phase::Corrupt,
                "runtime manifest SEC-B Ed25519 signature verification failed",
            ));
        }
    } else if require_pin {
        return Err(Diagnostic::new(
            Phase::Corrupt,
            "runtime manifest missing SEC-B Ed25519 signature block",
        ));
    }
    Ok(())
}

fn link_yamos(
    obj: &Path,
    out: &Path,
    lib: &Path,
    sysroot: &Path,
    opt: bool,
) -> Result<(), Diagnostic> {
    verify_yamos_runtime_manifest(lib, sysroot)?;
    let linker = find_yamos_linker().ok_or_else(|| {
        err("cross-linking 'x86_64-unknown-yamos' requires 'ld.lld' (LLVM) or 'x86_64-elf-ld' on PATH (or SPID3R_YAM_LINKER)")
    })?;
    let pal_lib = find_sysroot_file(sysroot, "libyam_pal.a").ok_or_else(|| {
        err(format!(
            "YamOS cross-link requires 'libyam_pal.a' inside --sysroot '{}'",
            sysroot.display()
        ))
    })?;
    let crt0 = find_sysroot_file(sysroot, "crt0.o");
    let ld_script = find_sysroot_file(sysroot, "yamos.ld");

    let mut args: Vec<String> = vec![
        "-nostdlib".to_string(),
        "-static".to_string(),
        "-z".to_string(),
        "max-page-size=0x1000".to_string(),
        "--gc-sections".to_string(),
    ];
    if let Some(ref script) = ld_script {
        args.push("-T".to_string());
        args.push(script.display().to_string());
    }
    if opt {
        args.push("--strip-all".to_string());
    }
    if let Some(ref c0) = crt0 {
        args.push(c0.display().to_string());
    }
    args.push(obj.display().to_string());
    args.extend(user_link_args());
    args.push("--start-group".to_string());
    args.push(lib.display().to_string());
    args.push(pal_lib.display().to_string());
    if let Some(libgcc) = find_sysroot_file(sysroot, "libgcc.a") {
        args.push(libgcc.display().to_string());
    }
    args.push("--end-group".to_string());
    args.push("-o".to_string());
    args.push(out.display().to_string());
    run_linker(&linker, &args)
}

/// Link the emitted object + runtime staticlib into the final executable.
fn link_executable(
    obj: &Path,
    out: &Path,
    triple: &str,
    meta: &BuildMeta,
    opt: bool,
    tmp: &Path,
) -> Result<(), Diagnostic> {
    if triple != default_triple() {
        let sr = meta
            .sysroot
            .as_ref()
            .ok_or_else(|| err(format!("--target '{}' requires --sysroot <dir>", triple)))?;
        let lib = find_sysroot_staticlib(sr, triple)?;
        if triple == "x86_64-unknown-yamos" {
            return link_yamos(obj, out, &lib, sr, opt);
        }
        let driver = which_program("clang").ok_or_else(|| {
            err(format!(
                "cross-linking '{}' requires 'clang' on PATH",
                triple
            ))
        })?;
        let mut cmd = std::process::Command::new(driver);
        cmd.arg(format!("--target={triple}"))
            .arg(format!("--sysroot={}", sr.display()))
            .arg(obj)
            .arg(&lib)
            .arg("-o")
            .arg(out);
        if opt {
            cmd.arg("-O2");
        }
        let status = cmd
            .output()
            .map_err(|e| err(format!("cross-link failed: {e}")))?;
        if !status.status.success() {
            return Err(err(format!(
                "cross-link for '{}' failed:\n{}",
                triple,
                String::from_utf8_lossy(&status.stderr)
            )));
        }
        return Ok(());
    }
    let lib = find_staticlib()?;
    if cfg!(windows) {
        link_windows(obj, out, &lib, meta, opt, tmp)
    } else if cfg!(target_os = "macos") {
        link_plain("clang", obj, out, &lib, triple, &[], opt)
    } else {
        let cc = if which_program("clang").is_some() {
            "clang"
        } else {
            "cc"
        };
        link_plain(cc, obj, out, &lib, triple, &[], opt)
    }
}

// ---------------------------------------------------------------------------
// Windows: MSVC link.exe with the Windows SDK + MSVC CRT import libraries
// ---------------------------------------------------------------------------

fn vs_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(p) = std::env::var("VCINSTALLDIR") {
        roots.push(PathBuf::from(p));
    }
    for base in [
        r"C:\Program Files\Microsoft Visual Studio",
        r"C:\Program Files (x86)\Microsoft Visual Studio",
    ] {
        let p = PathBuf::from(base);
        if let Ok(entries) = std::fs::read_dir(&p) {
            for e in entries.flatten() {
                for edition in ["BuildTools", "Enterprise", "Professional", "Community"] {
                    let vc = e.path().join(edition).join("VC").join("Tools").join("MSVC");
                    if let Ok(versions) = std::fs::read_dir(&vc) {
                        let mut dirs: Vec<PathBuf> = versions.flatten().map(|v| v.path()).collect();
                        dirs.sort();
                        if let Some(latest) = dirs.last() {
                            roots.push(latest.clone());
                        }
                    }
                }
            }
        }
    }
    roots
}

fn winsdk_lib_root() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let base = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\Lib");
    if let Ok(entries) = std::fs::read_dir(&base) {
        let mut versions: Vec<PathBuf> = entries.flatten().map(|v| v.path()).collect();
        versions.sort();
        if let Some(latest) = versions.last() {
            roots.push(latest.clone());
        }
    }
    roots
}

/// Escape a string for use inside a `.rc` `VALUE` line.
///
/// `--product-name` and `--version` are user input pasted into an RC file;
/// a quote or a newline there ended the string and started a new directive,
/// which either broke `rc.exe` (no icon, no version info, no warning) or
/// injected resources.
fn rc_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// The icon to embed when the caller did not pass `--icon`.
///
/// Resolved against the *running* `spid3r` executable first, because that is the
/// installed layout: the NSIS installer drops `spid3r.ico` next to `spid3r.exe`,
/// so `spid3r build app.matrix` from any directory gets the product icon.
///
/// The old behaviour looked only at `packaging/nsis/assets/spid3r.ico` relative
/// to the current directory, so any build started outside the repo silently
/// produced an executable with the default blank Windows icon — no error, no
/// warning. `SPID3R_ICON` overrides everything for callers who want a different
/// product icon without passing `--icon` on every build.
fn default_icon() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = std::env::var_os("SPID3R_ICON") {
        candidates.push(PathBuf::from(p));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("spid3r.ico"));
        }
    }
    // Developer layout: `cargo run` out of a checkout.
    candidates.push(PathBuf::from("packaging/nsis/assets/spid3r.ico"));
    candidates.into_iter().find(|p| p.is_file())
}

fn compile_windows_resources(
    out: &Path,
    meta: &BuildMeta,
    sdk_latest: &Path,
    tmp: &Path,
) -> Result<Option<PathBuf>, String> {
    let icon_requested = meta.icon.is_some();
    let ver = sdk_latest
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or_default();
    let mut rc_cand = sdk_latest
        .parent()
        .and_then(|p| p.parent())
        .map(|p| p.join("bin").join(ver).join("x64").join("rc.exe"))
        .unwrap_or_default();
    if !rc_cand.is_file() {
        match which_program("rc") {
            Some(p) => rc_cand = p,
            None if icon_requested => {
                return Err(
                    "rc.exe (the Windows SDK resource compiler) was not found, so --icon cannot \
                     be embedded; install the Windows 10/11 SDK (see docs/BUILDING.md)"
                        .to_string(),
                )
            }
            None => return Ok(None),
        }
    }

    let stem = out.file_stem().and_then(|s| s.to_str()).unwrap_or("app");

    // `tmp` is the per-build scratch directory: the names below only have to be
    // unique within it, not across processes.
    let manifest_path = tmp.join(format!("spid3r_manifest_{}.manifest", stem));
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
    let _ = std::fs::write(&manifest_path, manifest_content);

    let rc_path = tmp.join(format!("spid3r_res_{}.rc", stem));
    let res_path = tmp.join(format!("spid3r_res_{}.res", stem));

    let manifest_escaped = manifest_path.to_string_lossy().replace('\\', "/");
    let mut rc_content = format!("1 24 \"{}\"\n", manifest_escaped);

    let icon_path = meta.icon.clone().or_else(default_icon);

    if let Some(ico) = icon_path {
        let abs_ico = std::fs::canonicalize(&ico).unwrap_or(ico);
        rc_content.push_str(&format!(
            "1 ICON \"{}\"\n",
            abs_ico.to_string_lossy().replace('\\', "/")
        ));
    }

    let prod_name = rc_escape(meta.product_name.as_deref().unwrap_or(stem));
    let ver_str = rc_escape(meta.version.as_deref().unwrap_or("1.0.0"));
    let parts: Vec<u16> = meta
        .version
        .as_deref()
        .unwrap_or("1.0.0")
        .split('.')
        .filter_map(|p| p.trim().parse::<u16>().ok())
        .collect();
    let v0 = parts.first().copied().unwrap_or(1);
    let v1 = parts.get(1).copied().unwrap_or(0);
    let v2 = parts.get(2).copied().unwrap_or(0);
    let v3 = parts.get(3).copied().unwrap_or(0);

    rc_content.push_str(&format!(
        "1 VERSIONINFO\nFILEVERSION {v0},{v1},{v2},{v3}\nPRODUCTVERSION {v0},{v1},{v2},{v3}\nFILEFLAGSMASK 0x3fL\nFILEFLAGS 0x0L\nFILEOS 0x40004L\nFILETYPE 0x1L\nFILESUBTYPE 0x0L\nBEGIN\n    BLOCK \"StringFileInfo\"\n    BEGIN\n        BLOCK \"040904b0\"\n        BEGIN\n            VALUE \"FileDescription\", \"{prod_name}\"\n            VALUE \"FileVersion\", \"{v0}.{v1}.{v2}.{v3}\"\n            VALUE \"InternalName\", \"{stem}\"\n            VALUE \"OriginalFilename\", \"{stem}.exe\"\n            VALUE \"ProductName\", \"{prod_name}\"\n            VALUE \"ProductVersion\", \"{ver_str}\"\n        END\n    END\n    BLOCK \"VarFileInfo\"\n    BEGIN\n        VALUE \"Translation\", 0x409, 1200\n    END\nEND\n"
    ));

    if let Err(e) = std::fs::write(&rc_path, &rc_content) {
        let _ = std::fs::remove_file(&manifest_path);
        return Err(format!("cannot write '{}': {}", rc_path.display(), e));
    }

    let output = std::process::Command::new(&rc_cand)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .output();

    let _ = std::fs::remove_file(&manifest_path);
    let _ = std::fs::remove_file(&rc_path);

    match output {
        Ok(o) if o.status.success() && res_path.is_file() => Ok(Some(res_path)),
        Ok(o) if icon_requested => {
            let log = String::from_utf8_lossy(&o.stdout).to_string()
                + &String::from_utf8_lossy(&o.stderr);
            let detail = log.trim();
            Err(if detail.is_empty() {
                format!("rc.exe failed ({})", o.status)
            } else {
                format!("rc.exe rejected the resources: {}", detail)
            })
        }
        Ok(_) => Ok(None),
        Err(e) if icon_requested => Err(format!("cannot run '{}': {}", rc_cand.display(), e)),
        Err(_) => Ok(None),
    }
}

fn link_windows(
    obj: &Path,
    out: &Path,
    lib: &Path,
    meta: &BuildMeta,
    opt: bool,
    tmp: &Path,
) -> Result<(), Diagnostic> {
    let use_lto = std::env::var("SPID3R_RUNTIME_LTO").as_deref() == Ok("1");
    let prefer_lld = std::env::var("SPID3R_LINKER")
        .map(|v| v.eq_ignore_ascii_case("lld"))
        .unwrap_or(false);
    let mut link_exe: Option<PathBuf> = None;
    let mut libs_dir: Option<PathBuf> = None;
    for root in vs_roots() {
        let cand = root
            .join("bin")
            .join("HostX64")
            .join("x64")
            .join("link.exe");
        if cand.is_file() {
            link_exe = Some(cand);
            libs_dir = Some(root.join("lib").join("x64"));
            break;
        }
    }
    if use_lto || prefer_lld || link_exe.is_none() {
        let lld_cands = [
            std::env::var_os("LLVM_SYS_231_PREFIX")
                .map(|p| PathBuf::from(p).join("bin").join("lld-link.exe")),
            Some(PathBuf::from(r"C:\LLVM-23\bin\lld-link.exe")),
            which_program("lld-link"),
        ];
        if let Some(lld) = lld_cands.into_iter().flatten().find(|p| p.is_file()) {
            link_exe = Some(lld);
        }
    }
    if link_exe.is_none() {
        // fall back to a link.exe on PATH that is not Git/MSYS coreutils' link shim
        if let Some(p) = which_program("link") {
            let lower = p.to_string_lossy().to_ascii_lowercase();
            if !lower.contains("\\usr\\bin\\link") && !lower.contains("/usr/bin/link") {
                link_exe = Some(p);
            }
        }
    }
    let link_exe = link_exe.ok_or_else(|| {
        err(
            "no MSVC linker (link.exe) found; install Visual Studio Build Tools \
             (see docs/BUILDING.md)",
        )
    })?;

    let sdk = winsdk_lib_root();
    if sdk.is_empty() {
        return Err(err(
            "no Windows SDK found; install the Windows 10/11 SDK (see docs/BUILDING.md)",
        ));
    }
    let sdk_latest = &sdk[0];

    let mut args: Vec<String> = vec![
        "-nologo".to_string(),
        format!("-out:{}", out.display()),
        match meta.subsystem {
            Subsystem::Console => "-subsystem:console".to_string(),
            Subsystem::Windows => "-subsystem:windows".to_string(),
        },
        "-nodefaultlib".to_string(),
        obj.display().to_string(),
        lib.display().to_string(),
    ];
    // `extern fn` symbols live in the libraries the user named.
    args.extend(user_link_args());
    // The generated entry point is `main`. Under the Windows subsystem the
    // linker would otherwise look for WinMain/WinMainCRTStartup, so pin the CRT
    // startup that calls main and exits with its return value.
    if meta.subsystem == Subsystem::Windows {
        args.push("-entry:mainCRTStartup".to_string());
    }
    if let Some(dir) = &libs_dir {
        args.push(format!("-libpath:{}", dir.display()));
    }
    args.push(format!(
        "-libpath:{}",
        sdk_latest.join("ucrt").join("x64").display()
    ));
    args.push(format!(
        "-libpath:{}",
        sdk_latest.join("um").join("x64").display()
    ));
    // The staticlib also contains the compiler's inkwell bindings. They are
    // reachable from `spid3r build`, never from an application, but a
    // non-optimised link keeps whatever the linker pulls in — so without
    // delay-loading, a `build` without `--release` produced an exe that
    // imported LLVM-C.dll and died with STATUS_DLL_NOT_FOUND (0xC0000135) on
    // the very machine `--bundle-runtime` exists for. Delay-loading moves the
    // requirement to the first actual LLVM call, which an app never makes.
    // Optional: `LLVM-C.lib` may resolve through the `LIB` environment variable
    // (a VS developer prompt) instead, and a `--release` build strips every
    // LLVM reference with `-opt:ref`, so the import library is never consulted.
    // Requiring a directory here broke both cases for no reason — pass the name
    // regardless and let the linker decide.
    let llvm_lib_dir = find_llvm_lib_dir();
    if let Some(dir) = &llvm_lib_dir {
        args.push(format!("-libpath:{}", dir.display()));
    }
    args.push("LLVM-C.lib".to_string());
    args.push("/DELAYLOAD:LLVM-C.dll".to_string());
    args.push("delayimp.lib".to_string());
    // With `-opt:ref` the LLVM references are stripped entirely, and the
    // linker then warns that the delay-load import has nothing to hook
    // (LNK4199). That is the desired outcome, not a problem.
    args.push("-ignore:4199".to_string());
    if opt {
        args.push("-opt:ref,icf".to_string());
    } else {
        args.push("-opt:noref,noicf".to_string());
    }
    // Zero PE COFF and Debug/Export TimeDateStamp for bit-reproducible builds (OBS-001).
    args.push("-Brepro".to_string());
    // headroom above MAX_CALL_DEPTH frames (default 1MB is tight in debug
    // builds where every value lives in its own stack slot)
    args.push("-stack:4194304".to_string());
    // Everything above is CRT-independent; the two candidate CRT sets are
    // appended per attempt below, and the rest of the argument list is identical
    // between them.
    let mut tail_args: Vec<String> = Vec::new();
    for l in [
        "kernel32.lib",
        "ntdll.lib",
        "userenv.lib",
        "ws2_32.lib",
        "dbghelp.lib",
        "advapi32.lib",
        // LB-03: Windows SChannel / CryptoAPI import libs for TLS-enabled
        // spid3r_lang.lib (dead-stripped by /OPT:REF when unused).
        "secur32.lib",
        "crypt32.lib",
        "ncrypt.lib",
    ] {
        tail_args.push(l.to_string());
    }
    let res_file = compile_windows_resources(out, meta, sdk_latest, tmp).map_err(|e| {
        Diagnostic::new(
            Phase::Build,
            format!(
                "cannot embed Windows resources into '{}': {}",
                out.display(),
                e
            ),
        )
    })?;
    if let Some(ref r) = res_file {
        tail_args.push(r.display().to_string());
    }

    // The import libraries Rust's std needs. Which CRT variant they must come
    // from follows the *runtime staticlib's* build: `.cargo/config.toml` links
    // the static CRT on Windows, so the staticlib references `memcpy`,
    // `__CxxFrameHandler3` and friends from `libcmt`/`libvcruntime`, not their
    // `__imp_` DLL-import counterparts. Passing `vcruntime.lib` there instead
    // would re-introduce a VCRUNTIME140.dll import in every built app — the
    // very dependency static linking removes.
    //
    // `cfg!(target_feature)` describes *this* binary, which is not the same
    // thing: `find_staticlib()` resolves the library independently
    // (`SPID3R_RUNTIME_LIB`, or the newest `deps/spid3r_lang-*.lib`), so a
    // stale or overridden staticlib mismatches the CRT set and the link fails
    // with LNK2019 `__imp_*` / LNK2005 that point nowhere. Rather than guess,
    // try the preferred set and fall back to the other one.
    const STATIC_CRT: &[&str] = &["libcmt.lib", "libvcruntime.lib", "libucrt.lib"];
    const DYNAMIC_CRT: &[&str] = &["msvcrt.lib", "vcruntime.lib", "ucrt.lib"];
    let (preferred, alternate) = if cfg!(target_feature = "crt-static") {
        (STATIC_CRT, DYNAMIC_CRT)
    } else {
        (DYNAMIC_CRT, STATIC_CRT)
    };

    let attempt = |crt: &[&str]| -> Result<(), Diagnostic> {
        let mut args = args.clone();
        for l in crt {
            args.push((*l).to_string());
        }
        args.extend(tail_args.iter().cloned());
        run_linker(&link_exe, &args)
    };

    let outcome = match attempt(preferred) {
        Ok(()) => Ok(()),
        Err(first) if is_crt_mismatch(&first.message) => {
            // Report the *first* failure if the retry fails too: it names the
            // symbols the program actually needs, while the second attempt's
            // error is an artefact of guessing wrong.
            attempt(alternate).map_err(|_| first)
        }
        Err(e) => Err(e),
    };
    if let Some(ref r) = res_file {
        let _ = std::fs::remove_file(r);
    }
    outcome.map_err(|e| llvm_link_hint(e, llvm_lib_dir.is_some()))
}

/// Does this linker output look like a CRT / import-library mismatch?
///
/// `LNK2019` (unresolved symbol, typically `__imp_*`), `LNK2005` (duplicate
/// symbol), `LNK4098` (conflicting CRT) and a bare `__imp_` mention all mean the
/// import libraries do not match the staticlib's CRT.
fn is_crt_mismatch(message: &str) -> bool {
    ["LNK2019", "LNK2005", "LNK4098", "__imp_"]
        .iter()
        .any(|needle| message.contains(needle))
}

/// Replace a bare "cannot open LLVM-C.lib" failure with an actionable one.
///
/// Only when the library directory was unknown: then the linker had to find the
/// import library on its own (through `LIB`), and it did not. When the directory
/// *was* known the failure means something else, and rewriting it would hide the
/// real cause.
fn llvm_link_hint(e: Diagnostic, llvm_dir_known: bool) -> Diagnostic {
    if llvm_dir_known {
        return e;
    }
    if !(e.message.contains("LLVM-C.lib") || e.message.contains("LNK1181")) {
        return e;
    }
    Diagnostic::new(
        Phase::Build,
        "cannot locate LLVM-C.lib, which the runtime static library links against; \
         install LLVM 23.1+ or set SPID3R_LLVM_LIB_DIR (see docs/BUILDING.md)",
    )
    .with_note(e.message)
}

// ---------------------------------------------------------------------------
// macOS / Linux: the system C driver
// ---------------------------------------------------------------------------
// COMP-02: Fast Linker Auto-Detection & Content-Addressed Object Cache
// ---------------------------------------------------------------------------

const OBJ_CACHE_MAX_ENTRIES: usize = 64;

fn obj_cache_enabled() -> bool {
    std::env::var("SPID3R_OBJ_CACHE")
        .map(|v| v != "0" && !v.eq_ignore_ascii_case("false") && !v.eq_ignore_ascii_case("off"))
        .unwrap_or(true)
}

fn obj_cache_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("SPID3R_OBJ_CACHE_DIR") {
        if !custom.is_empty() {
            return PathBuf::from(custom);
        }
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local).join("spid3r").join("obj_cache");
    }
    #[cfg(not(windows))]
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("spid3r").join("obj_cache");
        }
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home)
            .join(".cache")
            .join("spid3r")
            .join("obj_cache");
    }
    std::env::temp_dir().join("spid3r_obj_cache")
}

fn obj_cache_key(
    triple: &str,
    target_cpu: Option<&str>,
    opt: bool,
    freestanding: bool,
    entry: Option<&str>,
    ir_text: &str,
) -> String {
    obj_cache_key_ext(triple, target_cpu, opt, freestanding, false, entry, ir_text)
}

fn obj_cache_key_ext(
    triple: &str,
    target_cpu: Option<&str>,
    opt: bool,
    freestanding: bool,
    kernel_profile: bool,
    entry: Option<&str>,
    ir_text: &str,
) -> String {
    let mut material = Vec::with_capacity(ir_text.len() + 192);
    material.extend_from_slice(b"spid3r-obj-cache-v1\0");
    material.extend_from_slice(env!("CARGO_PKG_VERSION").as_bytes());
    material.push(0);
    material.extend_from_slice(triple.as_bytes());
    material.push(0);
    material.extend_from_slice(target_cpu.unwrap_or("default").as_bytes());
    material.push(0);
    material.push(if opt { b'1' } else { b'0' });
    material.push(if freestanding { b'1' } else { b'0' });
    material.push(if kernel_profile { b'1' } else { b'0' });
    material.extend_from_slice(entry.unwrap_or("main").as_bytes());
    material.push(0);
    material.extend_from_slice(ir_text.as_bytes());
    crate::pkg::sha256_hex(&material)
}

fn obj_cache_try_restore(key: &str, dst: &Path) -> bool {
    let src = obj_cache_dir().join(format!("{}.o", key));
    if !src.is_file() {
        return false;
    }
    std::fs::copy(&src, dst).is_ok()
}

fn obj_cache_store(key: &str, src: &Path) {
    let dir = obj_cache_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let dst = dir.join(format!("{}.o", key));
    if dst.is_file() {
        return;
    }
    let tmp = dir.join(format!(".tmp.{}.{}.o", std::process::id(), key));
    if std::fs::copy(src, &tmp).is_ok() && std::fs::rename(&tmp, &dst).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    // Bound cache size by pruning oldest `.o` files beyond OBJ_CACHE_MAX_ENTRIES.
    if let Ok(rd) = std::fs::read_dir(&dir) {
        let mut entries: Vec<(std::time::SystemTime, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) != Some("o")
                    || p.file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.starts_with('.'))
                {
                    return None;
                }
                let mtime = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                Some((mtime, p))
            })
            .collect();
        if entries.len() > OBJ_CACHE_MAX_ENTRIES {
            entries.sort_by_key(|(t, _)| *t);
            let remove_n = entries.len() - OBJ_CACHE_MAX_ENTRIES;
            for (_, p) in entries.into_iter().take(remove_n) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// COMP-02: Auto-detect `mold` or `lld` on Linux (or honor `SPID3R_LINKER`),
/// returning the driver flag (`-fuse-ld=mold` / `-fuse-ld=lld`) if available.
fn detect_unix_fast_linker_flag() -> Option<&'static str> {
    if cfg!(windows) || cfg!(target_os = "macos") {
        return None;
    }
    if let Ok(req) = std::env::var("SPID3R_LINKER") {
        let low = req.trim().to_ascii_lowercase();
        match low.as_str() {
            "" | "auto" => {}
            "mold" => return Some("-fuse-ld=mold"),
            "lld" => return Some("-fuse-ld=lld"),
            "bfd" | "ld" | "default" | "system" => return None,
            _ => return None,
        }
    }
    if which_program("mold").is_some() {
        Some("-fuse-ld=mold")
    } else if which_program("ld.lld").is_some() {
        Some("-fuse-ld=lld")
    } else {
        None
    }
}

fn is_fast_linker_driver_error(msg: &str) -> bool {
    msg.contains("invalid linker name")
        || msg.contains("cannot find 'ld.lld'")
        || msg.contains("cannot find 'mold'")
        || msg.contains("cannot find 'ld.mold'")
        || msg.contains("unrecognized command-line option '-fuse-ld")
        || msg.contains("unsupported option '-fuse-ld")
}

fn link_plain(
    cc: &str,
    obj: &Path,
    out: &Path,
    lib: &Path,
    _triple: &str,
    extra: &[&str],
    opt: bool,
) -> Result<(), Diagnostic> {
    let exe = which_program(cc).ok_or_else(|| {
        err(format!(
            "no '{}' linker found; install a C toolchain (see docs/BUILDING.md)",
            cc
        ))
    })?;
    let mut args: Vec<String> = vec![obj.display().to_string()];
    if opt && std::env::var("SPID3R_RUNTIME_LTO").as_deref() == Ok("1") {
        args.push("-flto".to_string());
    }
    let user_args = user_link_args();
    let user_set_ld = user_args.iter().any(|a| a.starts_with("-fuse-ld="));
    let fast_ld_flag = if user_set_ld {
        None
    } else {
        detect_unix_fast_linker_flag()
    };
    if let Some(flag) = fast_ld_flag {
        args.push(flag.to_string());
    }
    args.extend(user_args);
    if !cfg!(windows) && !cfg!(target_os = "macos") {
        args.push("-Wl,--start-group".to_string());
        args.push(lib.display().to_string());
        args.push("-Wl,--end-group".to_string());
        // SRV-LINK1: drop unreferenced optional/LLVM shared libs from DT_NEEDED
        // so standalone Linux AOT binaries do not map ~50 MiB libLLVM.so at startup
        // or require LLVM installed in slim production containers.
        args.push("-Wl,--as-needed".to_string());
        args.push("-lstdc++".to_string());
    } else {
        args.push(lib.display().to_string());
    }
    args.extend([
        "-o".to_string(),
        out.display().to_string(),
        "-lpthread".to_string(),
        "-ldl".to_string(),
        "-lm".to_string(),
    ]);
    // LB-03: OS TLS libraries for TLS-enabled spid3r_lang staticlibs.
    if cfg!(target_os = "macos") {
        args.extend([
            "-framework".to_string(),
            "Security".to_string(),
            "-framework".to_string(),
            "CoreFoundation".to_string(),
        ]);
    } else if cfg!(feature = "tls") {
        args.extend(["-lssl".to_string(), "-lcrypto".to_string()]);
    }
    if opt {
        if cfg!(target_os = "macos") {
            args.push("-Wl,-dead_strip".to_string());
        } else {
            args.push("-Wl,--gc-sections".to_string());
            args.push("-Wl,--strip-all".to_string());
            args.push("-Wl,--build-id=sha1".to_string());
        }
    } else {
        if cfg!(target_os = "macos") {
            args.push("-Wl,-dead_strip".to_string());
        } else if !cfg!(windows) {
            args.push("-Wl,--gc-sections".to_string());
            args.push("-Wl,--build-id=sha1".to_string());
        }
    }
    if !extra.is_empty() {
        if !cfg!(windows) && !cfg!(target_os = "macos") {
            args.push("-Wl,--no-as-needed".to_string());
        }
        for e in extra {
            args.push(e.to_string());
        }
        if !cfg!(windows) && !cfg!(target_os = "macos") {
            args.push("-Wl,--as-needed".to_string());
        }
    }
    if cfg!(target_os = "linux") {
        let old_dtags = "-Wl,--disable-new-dtags".to_string();
        if !args.contains(&old_dtags) {
            args.push(old_dtags);
        }
        let origin_rpath = "-Wl,-rpath,$ORIGIN:$ORIGIN/lib:$ORIGIN/../lib".to_string();
        if !args.contains(&origin_rpath) {
            args.push(origin_rpath);
        }
    }
    // SRV-LINK1: try linking WITHOUT libLLVM / llvm-config flags first.
    // Standard AOT executables have zero live references to LLVM symbols
    // (the runtime's JIT handle is type-erased and `--gc-sections` drops dead
    // compiler code), whereas passing `-lLLVM-23` to GNU ld records a stale
    // `DT_NEEDED: libLLVM.so.23.1` (~50 MiB RSS + 10 transitive libs) because
    // GNU ld evaluates `--as-needed` before `--gc-sections`. Only binaries that
    // actually call LLVM-C via `extern fn` (like `selfhost/main.matrix`) need
    // the fallback LLVM link below.
    let first_err = match run_linker(&exe, &args) {
        Ok(()) => return Ok(()),
        Err(e) => {
            let msg = format!("{e}");
            if let Some(flag) = fast_ld_flag {
                if is_fast_linker_driver_error(&msg) {
                    args.retain(|a| a != flag);
                    match run_linker(&exe, &args) {
                        Ok(()) => return Ok(()),
                        Err(e2) => {
                            let msg2 = format!("{e2}");
                            if !msg2.contains("LLVM") && !msg2.contains("llvm") {
                                return Err(e2);
                            }
                            e2
                        }
                    }
                } else if !msg.contains("LLVM") && !msg.contains("llvm") {
                    return Err(e);
                } else {
                    e
                }
            } else if !msg.contains("LLVM") && !msg.contains("llvm") {
                return Err(e);
            } else {
                e
            }
        }
    };
    // Query llvm-config for any additional system libs and ldflags if present.
    if !cfg!(windows) {
        for cmd in ["llvm-config-23", "llvm-config", "llvm-config-24"] {
            if let Ok(out) = Command::new(cmd)
                .args(["--ldflags", "--system-libs"])
                .output()
            {
                if out.status.success() {
                    let out_text = String::from_utf8_lossy(&out.stdout);
                    for word in out_text.split_whitespace() {
                        if !args.iter().any(|a| a == word) {
                            args.push(word.to_string());
                        }
                    }
                    break;
                }
            }
        }
    }
    if let Some(dir) = find_llvm_lib_dir() {
        let flag = format!("-L{}", dir.display());
        if !args.contains(&flag) {
            args.push(flag);
        }
        if !cfg!(windows) {
            let rpath = format!("-Wl,-rpath,{}", dir.display());
            if !args.contains(&rpath) {
                args.push(rpath);
            }
        }
    }
    let mut llvm_candidates: Vec<Vec<String>> = Vec::new();
    if !cfg!(windows) {
        for cmd in ["llvm-config-23", "llvm-config", "llvm-config-24"] {
            if let Ok(out) = Command::new(cmd).arg("--libs").output() {
                if out.status.success() {
                    let out_text = String::from_utf8_lossy(&out.stdout);
                    let flags: Vec<String> =
                        out_text.split_whitespace().map(|s| s.to_string()).collect();
                    if !flags.is_empty() {
                        llvm_candidates.push(flags);
                    }
                    break;
                }
            }
        }
    }
    let fallback_names: &[&str] = if cfg!(target_os = "macos") {
        &["-lLLVM"]
    } else {
        &["-lLLVM-23", "-lLLVM-24", "-lLLVM"]
    };
    for name in fallback_names {
        llvm_candidates.push(vec![name.to_string()]);
    }
    let _ = first_err;
    // Each group is one complete attempt: the first is whatever `llvm-config`
    // says this machine needs, the rest are spellings tried when that library
    // is simply absent (Debian ships `libLLVM-23.so`, Homebrew `libLLVM.dylib`,
    // and neither answers to the other's name).
    //
    // What a failure means is the subtle part. Retrying is only legitimate
    // while the error is "that library does not exist". A GENUINE link error —
    // an undefined program symbol, a duplicate definition, a `--link-lib` that
    // does not resolve — is the answer, and walking on to the fallback names
    // would replace it with a later `cannot find -lLLVM` that names nothing the
    // user can act on. That masking is what made
    // tests/ffi.rs::a_missing_symbol_fails_at_build_not_at_run report a missing
    // LLVM instead of the missing symbol on the CI runner, where `-lLLVM-18`
    // resolves fine and only the LLVM-19 / unversioned fallbacks do not.
    let mut genuine_err: Option<Diagnostic> = None;
    let mut absent_err: Option<Diagnostic> = None;
    for lgroup in llvm_candidates {
        let mut attempt = args.clone();
        for lname in lgroup {
            attempt.push(lname);
        }
        match run_linker(&exe, &attempt) {
            Ok(()) => return Ok(()),
            Err(e) => {
                if llvm_library_absent(&format!("{e}")) {
                    absent_err = Some(e);
                } else if genuine_err.is_none() {
                    // Keep the FIRST real failure. Later attempts differ only
                    // in the LLVM spelling, so they would report the same
                    // problem less specifically.
                    genuine_err = Some(e);
                }
            }
        }
    }
    Err(genuine_err.unwrap_or_else(|| {
        // Every attempt failed for the same reason: the library is not on the
        // search path. Say so, and keep the linker's own line as context.
        let detail = absent_err.map(|e| format!("\n  {e}")).unwrap_or_default();
        err(format!(
            "cannot locate the LLVM shared library (libLLVM-23.so / libLLVM.dylib); \
             set SPID3R_LLVM_LIB_DIR to the directory that holds it{detail}"
        ))
    }))
}

/// Did the linker fail because the LLVM shared library itself is missing?
///
/// Retrying with another spelling is only sensible for that one condition, and
/// every way a linker words it names the library it could not find — so
/// requiring `-lLLVM` in the message keeps an absent `--link-lib` (or any other
/// missing library) classified as a genuine error instead of being retried and
/// masked by the fallback names.
fn llvm_library_absent(message: &str) -> bool {
    const MISSING: &[&str] = &[
        "cannot find",            // GNU ld / gold: "cannot find -lLLVM-18"
        "unable to find library", // lld: "unable to find library -lLLVM"
        "library not found",      // macOS ld64: "library not found for -lLLVM"
    ];
    message.contains("-lLLVM") && MISSING.iter().any(|m| message.contains(m))
}

/// Look up a program on `PATH` (Windows also tries the `.exe` suffix).
///
/// `pub(crate)` because `run_payload()` in the standard library resolves the
/// installed runtime the same way instead of duplicating the search.
fn which_program(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    let exts: Vec<String> = if cfg!(windows) {
        vec![".exe".to_string(), "".to_string()]
    } else {
        vec!["".to_string()]
    };
    for dir in std::env::split_paths(&paths) {
        for ext in &exts {
            let cand = dir.join(format!("{}{}", name, ext));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Extra libraries requested with `spidr build --link-lib …`.
///
/// Process-global rather than threaded through `build_native`: one build per
/// process, and every call site in between would otherwise carry a parameter it
/// does not use.
static EXTRA_LIBS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Record the libraries a build should link. Later calls replace earlier ones.
pub fn set_link_libs(libs: Vec<String>) {
    let mut slot = EXTRA_LIBS.lock().unwrap_or_else(|e| e.into_inner());
    *slot = libs;
}

/// Turn one `--link-lib` spec into a linker argument.
///
/// A path is passed through untouched. A bare name becomes `-l<name>` on Unix
/// and `<name>.lib` under MSVC, which is what a user typing `--link-lib m`
/// means on each platform.
fn link_arg(spec: &str) -> String {
    let lower = spec.to_ascii_lowercase();
    let looks_like_path = spec.contains('/')
        || spec.contains('\\')
        || lower.ends_with(".a")
        || lower.ends_with(".lib")
        || lower.ends_with(".so")
        || lower.ends_with(".dylib")
        || lower.ends_with(".o")
        || lower.ends_with(".obj");
    if looks_like_path {
        return spec.to_string();
    }
    if cfg!(windows) {
        format!("{}.lib", spec)
    } else {
        format!("-l{}", spec)
    }
}

/// The linker arguments for the recorded libraries.
fn user_link_args() -> Vec<String> {
    let libs = EXTRA_LIBS.lock().unwrap_or_else(|e| e.into_inner());
    libs.iter().map(|s| link_arg(s)).collect()
}

fn run_linker(exe: &Path, args: &[String]) -> Result<(), Diagnostic> {
    let out = Command::new(exe)
        .args(args)
        .output()
        .map_err(|e| err(format!("cannot run the linker '{}': {}", exe.display(), e)))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(err(format!(
            "linking failed ({}):\n{}{}",
            exe.display(),
            stdout.trim(),
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!("\n{}", stderr.trim())
            }
        )));
    }
    Ok(())
}

/// A standalone native executable cannot link a plugin the toolchain loads from
/// disk, so `build` refuses such a program at compile time. The checker already
/// rejects the name; this turns that into an explanation when a plugin on the
/// search path would have provided it.
#[cfg(test)]
mod tests {
    use super::llvm_library_absent;

    /// Only "the LLVM library is not on the search path" may trigger a retry
    /// with the next spelling; the three linkers word it three ways.
    #[test]
    fn a_missing_llvm_library_is_recognised() {
        // GNU ld / ld.bfd (Debian, Ubuntu).
        assert!(llvm_library_absent(
            "error[link]: linking failed (/usr/bin/cc):\n\
             /usr/bin/ld.bfd: cannot find -lLLVM-18: No such file or directory"
        ));
        // lld.
        assert!(llvm_library_absent(
            "ld.lld: error: unable to find library -lLLVM"
        ));
        // macOS ld64.
        assert!(llvm_library_absent("ld: library not found for -lLLVM"));
    }

    /// The CI regression this guards: an undefined program symbol must surface
    /// verbatim. Retrying it produced a later `cannot find -lLLVM`, so
    /// `a_missing_symbol_fails_at_build_not_at_run` saw a toolchain error
    /// instead of the symbol it was asserting on.
    #[test]
    fn a_genuine_link_error_is_not_a_missing_library() {
        assert!(!llvm_library_absent(
            "/usr/bin/ld.bfd: /tmp/spid3r_ffi_missing_1/app.o: in function `main':\n\
             app.o: undefined reference to `no_such_symbol'"
        ));
        // A `--link-lib` that does not resolve is the user's error, not ours.
        assert!(!llvm_library_absent(
            "/usr/bin/ld.bfd: cannot find -lfoo: No such file or directory"
        ));
    }

    #[test]
    fn comp02_obj_cache_key_and_fast_linker_detection() {
        let k1 = super::obj_cache_key(
            "x86_64-unknown-linux-gnu",
            Some("native"),
            true,
            false,
            Some("main"),
            "define i32 @main() { ret i32 0 }",
        );
        let k2 = super::obj_cache_key(
            "x86_64-unknown-linux-gnu",
            Some("native"),
            true,
            false,
            Some("main"),
            "define i32 @main() { ret i32 0 }",
        );
        let k3 = super::obj_cache_key(
            "x86_64-unknown-linux-gnu",
            Some("native"),
            false,
            false,
            Some("main"),
            "define i32 @main() { ret i32 0 }",
        );
        assert_eq!(k1, k2);
        assert_ne!(k1, k3);
        assert!(super::is_fast_linker_driver_error(
            "clang: error: invalid linker name in argument '-fuse-ld=mold'"
        ));
        assert!(!super::is_fast_linker_driver_error(
            "undefined reference to `foo'"
        ));
    }

    #[test]
    fn link_arg_recognizes_object_files_and_preserves_bare_system_libs() {
        assert_eq!(super::link_arg("shim.obj"), "shim.obj");
        assert_eq!(super::link_arg("cmath.o"), "cmath.o");
        assert_eq!(super::link_arg("SHIM.OBJ"), "SHIM.OBJ");
        assert_eq!(super::link_arg("./shim.obj"), "./shim.obj");
        assert_eq!(super::link_arg("foo.lib"), "foo.lib");
        assert_eq!(super::link_arg("libfoo.a"), "libfoo.a");
        if cfg!(windows) {
            assert_eq!(super::link_arg("ws2_32"), "ws2_32.lib");
        } else {
            assert_eq!(super::link_arg("m"), "-lm");
        }
    }
}
