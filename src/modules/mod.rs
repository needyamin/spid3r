//! Module loading: `import "name";` resolves relative to the importing file
//! first, then the documented search path. Modules are cached by canonical
//! path. Circular imports fail.
//!
//! Resolution itself lives in [`resolve`] and is the **only** implementation:
//! the tree interpreter, the bytecode compiler, the VM's run-time fallback and
//! the AOT flattener all call [`resolve::resolve_module`]. Vendored
//! dependencies installed by `spidr install` are on that search path (see
//! [`default_module_dirs`]); the package manager itself is [`crate::pkg`].

pub mod graph;
pub mod resolve;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::ast::Program;
use crate::diagnostics::{Diagnostic, Phase, Span};
use crate::interpreter::{Flow, Interp};
use crate::parser;
use crate::sched::Scheduler;
use crate::semantic;
use crate::value::Value;

#[derive(Default)]
pub struct ModuleCache {
    /// Exports per resolved module path: `(name, value, is_const)`.
    pub loaded: HashMap<PathBuf, Vec<(String, Value, bool)>>,
    /// Modules currently being loaded, with the thread that claimed them.
    /// Claiming and consulting happen under the same lock as `loaded`, so two
    /// tasks importing the same new module cannot both load it (the
    /// check-then-act race the audit found): the second task *waits*.
    pub in_progress: Vec<(PathBuf, std::thread::ThreadId)>,
}

/// The result of trying to claim a module path for loading.
pub enum Claim {
    /// Served from the cache; the exports are the load's result.
    AlreadyLoaded(Vec<(String, Value, bool)>),
    /// The *current thread* already has this path in flight — a genuine
    /// import cycle.
    Cyclic(String),
    /// Wall-clock deadline expired while waiting for another task's load (N-8).
    Aborted(String),
    /// This thread may load the module; the [`LoadClaim`] guard releases the
    /// path on drop (including a panic), waking any waiter.
    Acquired(LoadClaim),
}

/// N-6: Under `--sandbox` or `security.deny_filesystem`, redact lex/parse
/// diagnostics from imported disk modules so neither the real disk path nor
/// offending token text is disclosed.
pub fn sanitize_import_parse_err(spec: &str, d: Diagnostic) -> Diagnostic {
    if crate::stdlib::sandbox_armed() || crate::stdlib::fs_policy::policy().deny_filesystem {
        Diagnostic::new(
            d.phase,
            format!("failed to parse imported module '{}'", spec),
        )
    } else {
        d
    }
}

/// Atomically claim `resolved` for loading: consult the cache, treat a
/// same-thread in-flight claim as a cycle, and **wait** while another task is
/// loading the same path (then re-check the cache; if that load failed, retry
/// the claim here so the error surfaces with this task's span).
pub fn claim_load(modules: &Arc<Mutex<ModuleCache>>, resolved: &Path, path: &str) -> Claim {
    let mut guard = modules.lock().unwrap_or_else(|e| e.into_inner());
    let mut sliced = false;
    loop {
        if let Some(exports) = guard.loaded.get(resolved) {
            return Claim::AlreadyLoaded(exports.clone());
        }
        let owner = guard
            .in_progress
            .iter()
            .find(|(p, _)| p == resolved)
            .map(|(_, t)| *t);
        match owner {
            Some(t) if t == std::thread::current().id() => {
                // Our own chain is loading this path: a genuine cycle.
                let chain: Vec<PathBuf> =
                    guard.in_progress.iter().map(|(p, _)| p.clone()).collect();
                return Claim::Cyclic(circular_import_message(&chain, path));
            }
            Some(_) => {
                // Another task is loading it: wait for it to finish, polling
                // the wall-clock deadline when armed (N-8).
                if !sliced && !crate::budget::active_wall_armed() {
                    guard = LOAD_DONE.wait(guard).unwrap_or_else(|e| e.into_inner());
                } else {
                    sliced = true;
                    if let Some(msg) = crate::budget::active_wall_message() {
                        return Claim::Aborted(msg);
                    }
                    let (g, _) = LOAD_DONE
                        .wait_timeout(guard, std::time::Duration::from_millis(50))
                        .unwrap_or_else(|e| e.into_inner());
                    guard = g;
                }
            }
            None => {
                guard
                    .in_progress
                    .push((resolved.to_path_buf(), std::thread::current().id()));
                return Claim::Acquired(LoadClaim {
                    modules: modules.clone(),
                    resolved: resolved.to_path_buf(),
                    done: false,
                });
            }
        }
    }
}

/// Signalled whenever a path leaves `in_progress`. A module-level condvar
/// (rather than a field) so `claim_load` can move its `MutexGuard` into
/// `wait` — the pairing rule is that every user of this condvar holds the
/// module cache's mutex.
static LOAD_DONE: std::sync::Condvar = std::sync::Condvar::new();

/// A held load claim: releases the path and wakes waiters on drop, so a
/// panicked loader cannot leave other tasks waiting forever.
pub struct LoadClaim {
    modules: Arc<Mutex<ModuleCache>>,
    resolved: PathBuf,
    done: bool,
}

impl LoadClaim {
    /// Record successful exports and release the claim.
    pub fn complete(mut self, exports: Vec<(String, Value, bool)>) {
        self.done = true;
        let mut cache = self.modules.lock().unwrap_or_else(|e| e.into_inner());
        cache.finish(&self.resolved, Some(exports));
    }
}

impl Drop for LoadClaim {
    fn drop(&mut self) {
        if !self.done {
            let mut cache = self.modules.lock().unwrap_or_else(|e| e.into_inner());
            cache.finish(&self.resolved, None);
        }
    }
}

impl ModuleCache {
    pub fn new() -> Self {
        ModuleCache {
            loaded: HashMap::new(),
            in_progress: Vec::new(),
        }
    }

    /// Complete a claim: record the exports (or just release the path when
    /// the load failed) and wake every waiter.
    pub fn finish(&mut self, resolved: &Path, exports: Option<Vec<(String, Value, bool)>>) {
        self.in_progress.retain(|(p, _)| p != resolved);
        if let Some(exports) = exports {
            self.loaded.insert(resolved.to_path_buf(), exports);
        }
        LOAD_DONE.notify_all();
    }
}

/// Build the diagnostic message for a circular import: the in-progress load
/// chain (`a.matrix -> b.matrix`) followed by the offending path, in the
/// wording shared by the tree interpreter and the VM. Mirrors the tree's
/// chain rendering exactly: file names when available, full paths otherwise.
pub fn circular_import_message(in_progress: &[PathBuf], path: &str) -> String {
    let mut chain: Vec<String> = in_progress
        .iter()
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| p.to_string_lossy().to_string())
        })
        .collect();
    chain.push(path.to_string());
    format!(
        "circular import of '{}' (chain: {})",
        path,
        chain.join(" -> ")
    )
}

/// The chain to show in a cycle message.
///
/// The compile-time traversals (bytecode and AOT) seed their in-progress list
/// with the program entry, because a program importing itself is also a cycle.
/// The tree interpreter never claims the entry — it is the program, not an
/// imported module — so its chain starts at the first imported module.
///
/// By construction the seeded entry is always element 0 and is never removed,
/// so dropping it (when anything follows) makes all three backends produce
/// byte-identical text, which is what `docs/ENGINE_CONTRACT.md` requires. A
/// single-element chain is kept: that is a program importing itself, and the
/// tree names it too.
pub fn cycle_chain(in_progress: &[PathBuf]) -> Vec<PathBuf> {
    if in_progress.len() > 1 {
        in_progress[1..].to_vec()
    } else {
        in_progress.to_vec()
    }
}

/// Import paths are search-relative by contract (importing file's directory,
/// then SPID3R_PATH / vendor walk-up / ./stdlib). Absolute paths, drive/UNC
/// prefixes, root-anchored forms, and `..` components would escape those
/// search roots entirely, so both resolution paths (semantic checking and
/// loading) reject them with a clear diagnostic.
pub fn check_import_path(path: &str) -> Result<(), Diagnostic> {
    let p = std::path::Path::new(path);
    // `<` and `>` are rejected on every platform: they are illegal in a Windows
    // filename anyway, and the synthetic embedded-module marker is
    // `<stdlib>/name.matrix` — a spec containing angle brackets must never be
    // confused with a module served from the embedded table.
    if p.is_absolute()
        || p.has_root()
        || path.contains(':')
        || path.contains('<')
        || path.contains('>')
        || p.components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(Diagnostic::new(
            Phase::Semantic,
            format!(
                "invalid module path '{}': imports are relative to the importing file and the module search path (no absolute paths, drive letters, or '..'); use project-root-relative paths or SPID3R_PATH",
                path
            ),
        ));
    }
    Ok(())
}

/// Resolve an import for the tree interpreter.
///
/// A thin adapter over [`resolve::resolve_module`]: the interpreter's search
/// list is the documented default plus whatever the host added through
/// `add_module_dir`. Every other backend calls the shared resolver directly,
/// so all four agree by construction.
fn resolve_for_import(
    interp: &Interp,
    path: &str,
    alias: Option<&str>,
    span: &Span,
) -> Result<PathBuf, Diagnostic> {
    resolve::resolve_import(
        interp.file.as_ref(),
        path,
        alias,
        span.file.as_ref(),
        &interp.module_dirs,
    )
    .map(|r| r.path)
}

/// `fs::canonicalize`, with Windows' `\\?\C:\...` device prefix reduced back
/// to `C:\...` for local drives (UNC `\\?\UNC\...` paths are kept as-is).
/// Shared by the interpreter's module cache, the VM compiler (import keys),
/// and the VM's module cache so all three key modules identically.
pub fn canonical_key(p: &std::path::Path) -> PathBuf {
    let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = canon.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if rest.len() >= 2 && rest.as_bytes()[1] == b':' {
            return PathBuf::from(rest);
        }
    }
    canon
}

/// Load a module and return its exported names with their mutability
/// (`true` = `const`). Imported names are defined by the caller in the
/// importing scope.
/// Prefix of the synthetic path a module gets when it is served from the
/// embedded stdlib table instead of the filesystem.
pub const EMBEDDED_PREFIX: &str = "<stdlib>/";

/// Prefix of the synthetic path a module gets when registered in the
/// in-memory virtual module table (used by `spid3r.wasm` / browser hosts).
pub const VIRTUAL_PREFIX: &str = "<vfs>/";

static VIRTUAL_MODULES: std::sync::Mutex<Option<std::collections::HashMap<String, String>>> =
    std::sync::Mutex::new(None);

fn normalize_virtual_key(name: &str) -> String {
    let s = name.trim().replace('\\', "/");
    let s = s.strip_prefix("./").unwrap_or(&s);
    let s = s
        .strip_suffix(".matrix")
        .or_else(|| s.strip_suffix(".mt"))
        .unwrap_or(s);
    s.to_string()
}

/// Register an in-memory module source for `import "<name>"` (used by WASM hosts).
pub fn register_virtual_module(name: &str, src: &str) {
    let key = normalize_virtual_key(name);
    let mut g = VIRTUAL_MODULES.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(std::collections::HashMap::new);
    map.insert(key, src.to_string());
}

/// Clear all registered virtual modules.
pub fn clear_virtual_modules() {
    let mut g = VIRTUAL_MODULES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = g.as_mut() {
        map.clear();
    }
}

/// Synthetic path for a registered virtual module, if any.
pub fn virtual_path(spec: &str) -> Option<PathBuf> {
    let key = normalize_virtual_key(spec);
    let g = VIRTUAL_MODULES.lock().unwrap_or_else(|e| e.into_inner());
    if g.as_ref().is_some_and(|m| m.contains_key(&key)) {
        Some(PathBuf::from(format!("{}{}.matrix", VIRTUAL_PREFIX, key)))
    } else {
        None
    }
}

fn virtual_module_source(name: &str) -> Option<String> {
    let key = normalize_virtual_key(name);
    let g = VIRTUAL_MODULES.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref().and_then(|m| m.get(&key).cloned())
}

/// Embedded stdlib source for `name`.
///
/// The table is compiled into every build, not just wasm32. On native targets
/// it is only consulted after the filesystem search fails (see [`resolve`]),
/// so a project-local `stdlib/` still wins. Without it, a single-file app that
/// ships `.matrix` source (`--embed app.matrix`) could not resolve a single
/// stdlib import on a machine with no Spid3r install: the payload's synthetic
/// `<exe>/app.matrix` path has no `stdlib/` beside it and the extracted runtime
/// lives alone in the user cache.
fn embedded_module(name: &str) -> Option<&'static str> {
    crate::stdlib_embed::source(name)
}

/// The synthetic path for an embedded module, if this build has one.
///
/// Every resolver (`resolve` here, the checker's, and the VM compiler's) falls
/// back to this, so `import "json"` works in a browser with no filesystem.
pub fn embedded_path(path: &str) -> Option<PathBuf> {
    embedded_module(path).map(|_| PathBuf::from(format!("{}{}.matrix", EMBEDDED_PREFIX, path)))
}

/// Read a module's source. Marker paths from [`virtual_path`] and
/// [`embedded_path`] resolve to their in-memory tables; everything else is a
/// normal file read.
pub fn read_module_source(path: &std::path::Path) -> std::io::Result<String> {
    if let Some(name) = path.to_str().and_then(|s| s.strip_prefix(VIRTUAL_PREFIX)) {
        let bare = name
            .strip_suffix(".matrix")
            .or_else(|| name.strip_suffix(".mt"))
            .unwrap_or(name);
        if let Some(src) = virtual_module_source(bare) {
            return Ok(src);
        }
    }
    if let Some(name) = path.to_str().and_then(|s| s.strip_prefix(EMBEDDED_PREFIX)) {
        let bare = name
            .strip_suffix(".matrix")
            .or_else(|| name.strip_suffix(".mt"))
            .unwrap_or(name);
        if let Some(src) = embedded_module(bare) {
            return Ok(src.to_string());
        }
    }
    std::fs::read_to_string(path)
}

pub fn load(
    interp: &Interp,
    path: &str,
    span: &Span,
) -> Result<Vec<(String, Value, bool)>, Diagnostic> {
    load_import(interp, path, None, span)
}

pub fn load_import(
    interp: &Interp,
    path: &str,
    alias: Option<&str>,
    span: &Span,
) -> Result<Vec<(String, Value, bool)>, Diagnostic> {
    let resolved = resolve_for_import(interp, path, alias, span)?;
    // Claim the path atomically with the cache check: two tasks importing the
    // same new module must load it exactly once (the second waits), and a
    // same-thread re-entry is the genuine circular-import error.
    let _claim = match crate::modules::claim_load(&interp.modules, &resolved, path) {
        Claim::AlreadyLoaded(exports) => return Ok(exports),
        Claim::Cyclic(message) => {
            return Err(Diagnostic::at(Phase::Semantic, span.clone(), message))
        }
        Claim::Aborted(message) => {
            return Err(Diagnostic::at(Phase::Runtime, span.clone(), message))
        }
        Claim::Acquired(claim) => claim,
    };
    let src = read_module_source(&resolved).map_err(|e| {
        Diagnostic::at(
            Phase::Semantic,
            span.clone(),
            format!("cannot import '{}': {}", path, e),
        )
    })?;
    let file: Arc<str> = Arc::from(resolved.to_string_lossy().to_string());
    let program: Program =
        parser::parse_file(&src, file.clone()).map_err(|e| sanitize_import_parse_err(path, e))?;
    // Check the module with its REAL path: the semantic pass resolves the
    // module's own `import`s relative to the importing file, and "<memory>"
    // (the default) would break that for any module that imports another
    // module from a different working directory.
    semantic::check_file(&program, false, &resolved.to_string_lossy())?;
    // A module is a program too: it goes through the same lowering seam as the
    // entry file, so a desugaring rule applies inside imported code as well.
    let lowered = crate::lower::lower(&program);
    let program = lowered.as_ref();

    let mut module_dirs = interp.module_dirs.clone();
    if let Some(dir) = resolved.parent() {
        module_dirs.push(dir.to_path_buf());
    }
    let minterp = Interp::module_interp(
        file,
        module_dirs,
        interp.sched.clone(),
        interp.modules.clone(),
        interp.globals.clone(),
        interp.budget_handle(),
        interp.max_call_depth(),
        interp.wall_clock_handle(),
        interp.mem_limit_handle(),
    );
    {
        let extra = interp.extra_natives_handle();
        let defs = extra.lock().unwrap().clone();
        if !defs.is_empty() {
            minterp.install_extra_natives(&defs);
        }
    }
    let mut result: Result<Vec<(String, Value)>, Diagnostic> = Ok(Vec::new());
    // A panic while the module body runs releases the module's mutexes (see
    // the interpreter's `GuardSweep`).
    let _guard_sweep = crate::interpreter::GuardSweepPublic::new(&minterp);
    for stmt in &program.stmts {
        // Fatal (budget exhaustion) propagates like an error here; the
        // importer re-raises it as fatal (see `Stmt::Import`).
        if let Flow::Error(d) | Flow::Fatal(d) = minterp.exec_stmt(stmt, &minterp.globals) {
            result = Err(*d);
            break;
        }
    }
    result?;

    let public = minterp.public_names.lock().unwrap().clone();
    // Const-ness of public bindings, straight from the module AST: a `public
    // const x` export must stay immutable in the importer too.
    let const_names: std::collections::HashSet<String> = program
        .stmts
        .iter()
        .filter_map(|s| match s {
            crate::ast::Stmt::Const { name, vis, .. } if *vis == crate::ast::Vis::Public => {
                Some(name.clone())
            }
            _ => None,
        })
        .collect();
    let mut exports = Vec::new();
    for name in public {
        if let Some(v) = crate::environment::get(&minterp.globals, &name) {
            exports.push((name.clone(), v, const_names.contains(&name)));
        }
    }
    // Record the exports and release the claim (waking any task that waited).
    _claim.complete(exports.clone());
    Ok(exports)
}

/// Search path from the SPID3R_PATH environment variable, plus ./stdlib.
///
/// Kept as a plain directory list because the LSP, the bundler and the CLI
/// only need the roots, not their trust tier. The resolver itself uses
/// [`resolve::search_roots`], which carries the origin alongside each root.
pub fn default_module_dirs() -> Vec<PathBuf> {
    resolve::search_roots()
        .into_iter()
        .map(|(p, _)| p)
        .collect()
}

/// Nearest `vendor/` directory at or above the current working directory.
pub fn find_vendor_dir() -> Option<PathBuf> {
    let mut dir = std::env::current_dir().ok()?;
    loop {
        let candidate = dir.join("vendor");
        if candidate.is_dir() {
            return Some(candidate);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// Public names of an imported module with their mutability, for the semantic
/// pass. Resolves and parses the module; full checking happens when the module
/// is loaded at run time. `true` = the name is a `const` binding, so an
/// assignment to it in the importer is rejected at check time.
pub fn public_names_of(
    path: &str,
    importer_file: &str,
    span: &Span,
) -> Result<Vec<(String, bool)>, Diagnostic> {
    public_names_of_in(path, importer_file, span, &[])
}

/// Like [`public_names_of`], with extra module search roots appended after
/// the defaults (embedding API: the host's `add_module_dir` directories).
pub fn public_names_of_in(
    path: &str,
    importer_file: &str,
    span: &Span,
    extra_dirs: &[std::path::PathBuf],
) -> Result<Vec<(String, bool)>, Diagnostic> {
    module_info_of_in(path, importer_file, span, extra_dirs).map(|(names, _)| names)
}

/// What a module scan returns: the exported names (name, is_const) and the
/// unexported declarations found while scanning ((module display name, local
/// name, declaration kind)) — the latter feeds the unexported-symbol
/// diagnostic. Factored out so the signature stays under clippy's
/// type-complexity limit (CI runs clippy with `-D warnings`).
pub type ModuleScan = (Vec<(String, bool)>, Vec<(String, String, &'static str)>);

/// Parse a selective-import alias descriptor `"{A,B:C}"` into `(export_name, local_name)` pairs.
pub fn parse_import_selections(alias: &str) -> Option<Vec<(String, String)>> {
    let inner = alias.strip_prefix('{')?.strip_suffix('}')?;
    let mut out = Vec::new();
    for item in inner.split(',').filter(|s| !s.is_empty()) {
        if let Some((exp, loc)) = item.split_once(':') {
            out.push((exp.to_string(), loc.to_string()));
        } else {
            out.push((item.to_string(), item.to_string()));
        }
    }
    Some(out)
}

#[derive(Clone, Debug, Default)]
pub struct ModuleExports {
    pub names: Vec<(String, bool)>,
    pub unexported: Vec<(String, String, &'static str)>,
    pub classes: Vec<crate::ast::ClassDecl>,
    /// Transitive base classes imported by this module (e.g. via selective
    /// `import { A } from "a"; public class B extends A {}`) so downstream
    /// importers can resolve inherited members on `B` without bringing `A`
    /// into the importer's own value scope (LB-39).
    pub ancestor_classes: Vec<crate::ast::ClassDecl>,
    pub interfaces: Vec<crate::ast::InterfaceDecl>,
    pub enums: Vec<crate::ast::EnumDecl>,
    pub type_aliases: Vec<crate::ast::TypeAliasDecl>,
    /// Public functions (including `public extern fn`) declared directly in
    /// this module so `Lower` can reorder named arguments and keep `extern fn`
    /// callees direct across imports (`BUG-001`, `BUG-004`).
    pub fns: Vec<crate::ast::FnProto>,
}

/// Scoped cache of parsed module ASTs keyed by canonical path so repeated scans
/// across semantic passes, module graphs, and AOT flattening avoid re-reading
/// and re-parsing the same `.matrix` file (COMP-01).
pub type ParsedModuleCache = crate::value::collections::FxHashMap<PathBuf, Arc<Program>>;

/// Result error from [`parallel_parse_modules`]: either an I/O read failure
/// (formatted with the caller's import specifier & span) or a lexer/parser
/// diagnostic.
#[derive(Clone, Debug)]
pub enum ModuleParseErr {
    Io(String),
    Parse(Diagnostic),
}

fn parse_one_module(raw: &Path) -> Result<Arc<Program>, ModuleParseErr> {
    let src = read_module_source(raw).map_err(|e| ModuleParseErr::Io(e.to_string()))?;
    let file: Arc<str> = Arc::from(raw.to_string_lossy().to_string());
    parser::parse_file(&src, file)
        .map(Arc::new)
        .map_err(ModuleParseErr::Parse)
}

/// COMP-01: Read, lex, and parse a batch of distinct module paths concurrently
/// across up to `min(available_parallelism, 8)` worker threads using
/// `std::thread::scope` (zero `unsafe`). Single-module batches and `wasm32`
/// run inline with zero thread-spawn overhead.
pub fn parallel_parse_modules(
    paths: &[PathBuf],
) -> crate::value::collections::FxHashMap<PathBuf, Result<Arc<Program>, ModuleParseErr>> {
    use crate::value::collections::{FxHashMap, FxHashSet};

    let mut seen: FxHashSet<PathBuf> = FxHashSet::default();
    let mut unique: Vec<(PathBuf, &PathBuf)> = Vec::with_capacity(paths.len());
    for raw in paths {
        let canon = canonical_key(raw);
        if seen.insert(canon.clone()) {
            unique.push((canon, raw));
        }
    }

    let mut out: FxHashMap<PathBuf, Result<Arc<Program>, ModuleParseErr>> =
        FxHashMap::with_capacity_and_hasher(unique.len(), Default::default());
    if unique.is_empty() {
        return out;
    }

    #[cfg(not(target_arch = "wasm32"))]
    let workers = if unique.len() >= 2 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(8)
            .min(unique.len())
    } else {
        1
    };
    #[cfg(target_arch = "wasm32")]
    let workers = 1usize;

    if workers <= 1 {
        for (canon, raw) in unique {
            out.insert(canon, parse_one_module(raw));
        }
        return out;
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let next = AtomicUsize::new(0);
        let items: &[(PathBuf, &PathBuf)] = &unique;
        type BatchItem = (usize, Result<Arc<Program>, ModuleParseErr>);
        let batches: Vec<Vec<BatchItem>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    s.spawn(|| {
                        let mut local = Vec::new();
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            if i >= items.len() {
                                break;
                            }
                            local.push((i, parse_one_module(items[i].1)));
                        }
                        local
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_default())
                .collect()
        });
        for batch in batches {
            for (i, res) in batch {
                out.insert(unique[i].0.clone(), res);
            }
        }
    }

    out
}

/// Pre-populate `cache` by lexing & parsing any uncached paths in `paths`
/// concurrently (ignoring errors so each caller still reports errors in exact
/// source/topological order with its own span and wording).
pub fn pre_parse_into_cache(paths: &[PathBuf], cache: &mut ParsedModuleCache) {
    let missing: Vec<PathBuf> = paths
        .iter()
        .filter(|p| !cache.contains_key(&canonical_key(p)))
        .cloned()
        .collect();
    if missing.len() < 2 {
        return;
    }
    for (canon, res) in parallel_parse_modules(&missing) {
        if let Ok(prog) = res {
            cache.insert(canon, prog);
        }
    }
}

pub fn module_exports_of_in(
    path: &str,
    importer_file: &str,
    span: &Span,
    extra_dirs: &[std::path::PathBuf],
) -> Result<ModuleExports, Diagnostic> {
    let mut parsed_cache = ParsedModuleCache::default();
    module_exports_of_in_cached(path, importer_file, span, extra_dirs, &mut parsed_cache)
}

pub fn module_exports_of_in_cached(
    path: &str,
    importer_file: &str,
    span: &Span,
    extra_dirs: &[std::path::PathBuf],
    parsed_cache: &mut ParsedModuleCache,
) -> Result<ModuleExports, Diagnostic> {
    module_exports_of_in_cached_with_alias(
        path,
        None,
        importer_file,
        span,
        extra_dirs,
        parsed_cache,
    )
}

pub fn module_exports_of_in_cached_with_alias(
    path: &str,
    alias: Option<&str>,
    importer_file: &str,
    span: &Span,
    extra_dirs: &[std::path::PathBuf],
    parsed_cache: &mut ParsedModuleCache,
) -> Result<ModuleExports, Diagnostic> {
    let mut visited = crate::value::collections::FxHashMap::default();
    let mut visiting = Vec::new();
    if !importer_file.is_empty() {
        visiting.push(canonical_key(std::path::Path::new(importer_file)));
    }
    module_exports_inner(
        path,
        alias,
        importer_file,
        span,
        extra_dirs,
        &mut visited,
        &mut visiting,
        true,
        parsed_cache,
    )
}

type StdlibExportStamp = Option<(u64, Option<std::time::SystemTime>)>;
type StdlibExportMap =
    std::collections::HashMap<(std::path::PathBuf, bool), (StdlibExportStamp, ModuleExports)>;

/// Process-wide export signature cache for embedded `<stdlib>/*.matrix` and
/// shipped disk `stdlib/*.matrix` modules (`p3_t4`) so fresh `Checker` / CLI /
/// LSP sessions never re-lex or re-parse unchanged stdlib sources. Disk entries
/// carry a `(len, modified)` stamp so local edits invalidate automatically.
fn stdlib_export_cache() -> &'static std::sync::OnceLock<std::sync::RwLock<StdlibExportMap>> {
    static CACHE: std::sync::OnceLock<std::sync::RwLock<StdlibExportMap>> =
        std::sync::OnceLock::new();
    &CACHE
}

fn stdlib_file_stamp(path: &std::path::Path) -> StdlibExportStamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

/// Returns `(entries, hits)` telemetry for the embedded stdlib export cache (`p3_t4`).
static STDLIB_EXPORT_CACHE_HITS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

pub fn stdlib_export_cache_stats() -> (usize, usize) {
    let entries = stdlib_export_cache()
        .get()
        .and_then(|rw| rw.read().ok())
        .map(|m| m.len())
        .unwrap_or(0);
    (
        entries,
        STDLIB_EXPORT_CACHE_HITS.load(std::sync::atomic::Ordering::Relaxed),
    )
}

#[allow(clippy::too_many_arguments)]
fn module_exports_inner(
    path: &str,
    alias: Option<&str>,
    importer_file: &str,
    span: &Span,
    extra_dirs: &[std::path::PathBuf],
    visited: &mut crate::value::collections::FxHashMap<(std::path::PathBuf, bool), ModuleExports>,
    visiting: &mut Vec<std::path::PathBuf>,
    direct: bool,
    parsed_cache: &mut ParsedModuleCache,
) -> Result<ModuleExports, Diagnostic> {
    let resolved =
        resolve::resolve_import(importer_file, path, alias, span.file.as_ref(), extra_dirs)
            .map_err(|mut e| {
                e.span = Some(span.clone());
                e
            })?
            .path;
    let canon = canonical_key(&resolved);
    let is_embedded_stdlib = resolved.to_string_lossy().starts_with(EMBEDDED_PREFIX);
    let is_shipped_stdlib = !is_embedded_stdlib && resolve::is_shipped_stdlib_file(&resolved);
    let cache_stamp: Option<StdlibExportStamp> = if is_embedded_stdlib {
        Some(None)
    } else if is_shipped_stdlib {
        stdlib_file_stamp(&resolved).map(Some)
    } else {
        None
    };
    if let Some(ref want_stamp) = cache_stamp {
        if let Some(rw) = stdlib_export_cache().get() {
            if let Ok(guard) = rw.read() {
                if let Some((cached_stamp, hit)) = guard.get(&(canon.clone(), direct)) {
                    if cached_stamp == want_stamp {
                        STDLIB_EXPORT_CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return Ok(hit.clone());
                    }
                }
            }
        }
    }
    if let Some(pos) = visiting.iter().position(|p| p == &canon) {
        let mut chain: Vec<String> = visiting[pos..]
            .iter()
            .map(|p| {
                p.file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("module")
                    .to_string()
            })
            .collect();
        chain.push(path.to_string());
        return Err(Diagnostic::at(
            Phase::Semantic,
            span.clone(),
            format!(
                "circular import of '{}' (chain: {})",
                path,
                chain.join(" -> ")
            ),
        ));
    }
    if let Some(cached) = visited.get(&(canon.clone(), direct)) {
        return Ok(cached.clone());
    }
    visiting.push(canon.clone());
    let program: Arc<Program> = if let Some(cached) = parsed_cache.get(&canon) {
        Arc::clone(cached)
    } else {
        let src = match read_module_source(&resolved) {
            Ok(s) => s,
            Err(e) => {
                visiting.pop();
                return Err(Diagnostic::at(
                    Phase::Semantic,
                    span.clone(),
                    format!("cannot import '{}': {}", path, e),
                ));
            }
        };
        let file: Arc<str> = Arc::from(resolved.to_string_lossy().to_string());
        let p = match parser::parse_file(&src, file) {
            Ok(p) => Arc::new(p),
            Err(e) => {
                visiting.pop();
                return Err(sanitize_import_parse_err(path, e));
            }
        };
        parsed_cache.insert(canon.clone(), Arc::clone(&p));
        p
    };
    let mod_display = resolved
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
        .to_string();
    let mut out = ModuleExports::default();
    let resolved_str = resolved.to_string_lossy().to_string();
    // Pre-parse any sibling sub-imports concurrently before deterministic walk.
    let sub_paths: Vec<PathBuf> = program
        .stmts
        .iter()
        .filter_map(|stmt| match stmt {
            crate::ast::Stmt::Import {
                path: sub_path,
                alias: None,
                span: sub_span,
            } => resolve::resolve_import(
                &resolved_str,
                sub_path,
                None,
                sub_span.file.as_ref(),
                extra_dirs,
            )
            .ok()
            .map(|r| r.path),
            crate::ast::Stmt::Import {
                path: sub_path,
                alias: Some(sub_alias),
                span: sub_span,
            } if parse_import_selections(sub_alias).is_some()
                || resolve::is_synthetic_stdlib_import(
                    sub_path,
                    Some(sub_alias),
                    sub_span.file.as_ref(),
                ) =>
            {
                resolve::resolve_import(
                    &resolved_str,
                    sub_path,
                    Some(sub_alias),
                    sub_span.file.as_ref(),
                    extra_dirs,
                )
                .ok()
                .map(|r| r.path)
            }
            _ => None,
        })
        .collect();
    pre_parse_into_cache(&sub_paths, parsed_cache);
    for stmt in &program.stmts {
        match stmt {
            crate::ast::Stmt::Import {
                path: sub_path,
                alias: None,
                span: sub_span,
            } => {
                let sub = match module_exports_inner(
                    sub_path,
                    None,
                    &resolved_str,
                    sub_span,
                    extra_dirs,
                    visited,
                    visiting,
                    false,
                    parsed_cache,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        visiting.pop();
                        return Err(e);
                    }
                };
                out.classes.extend(sub.classes);
                out.ancestor_classes.extend(sub.ancestor_classes);
                out.interfaces.extend(sub.interfaces);
                out.enums.extend(sub.enums);
            }
            crate::ast::Stmt::Import {
                path: sub_path,
                alias: Some(sub_alias),
                span: sub_span,
            } => {
                if let Some(sel) = parse_import_selections(sub_alias) {
                    let sub = match module_exports_inner(
                        sub_path,
                        Some(sub_alias),
                        &resolved_str,
                        sub_span,
                        extra_dirs,
                        visited,
                        visiting,
                        false,
                        parsed_cache,
                    ) {
                        Ok(s) => s,
                        Err(e) => {
                            visiting.pop();
                            return Err(e);
                        }
                    };
                    out.ancestor_classes.extend(sub.ancestor_classes);
                    for c in sub.classes {
                        for (exp, loc) in &sel {
                            if exp == &c.name && loc != &c.name {
                                let mut aliased = c.clone();
                                aliased.name = loc.clone();
                                out.ancestor_classes.push(aliased);
                            }
                        }
                        out.ancestor_classes.push(c);
                    }
                    for i in sub.interfaces {
                        for (exp, loc) in &sel {
                            if exp == &i.name && loc != &i.name {
                                let mut aliased = i.clone();
                                aliased.name = loc.clone();
                                out.interfaces.push(aliased);
                            }
                        }
                        if sel.iter().any(|(exp, _)| exp == &i.name) {
                            out.interfaces.push(i);
                        }
                    }
                }
            }
            crate::ast::Stmt::Fn(f) if direct => {
                if let Some(n) = &f.name {
                    if f.vis == crate::ast::Vis::Public {
                        out.names.push((n.clone(), false));
                        out.fns.push((**f).clone());
                    } else {
                        out.unexported.push((n.clone(), mod_display.clone(), "fn"));
                    }
                }
            }
            crate::ast::Stmt::Class(c) => {
                if c.vis == crate::ast::Vis::Public {
                    if direct {
                        out.names.push((c.name.clone(), false));
                    }
                    out.classes.push((**c).clone());
                } else if direct {
                    out.unexported
                        .push((c.name.clone(), mod_display.clone(), "class"));
                }
            }
            crate::ast::Stmt::Interface(i) => {
                if i.vis == crate::ast::Vis::Public {
                    if direct {
                        out.names.push((i.name.clone(), false));
                    }
                    out.interfaces.push((**i).clone());
                } else if direct {
                    out.unexported
                        .push((i.name.clone(), mod_display.clone(), "interface"));
                }
            }
            crate::ast::Stmt::TypeAlias(ta) => {
                if ta.vis == crate::ast::Vis::Public {
                    if direct {
                        out.names.push((ta.name.clone(), false));
                    }
                    out.type_aliases.push((**ta).clone());
                } else if direct {
                    out.unexported
                        .push((ta.name.clone(), mod_display.clone(), "type alias"));
                }
            }
            crate::ast::Stmt::Enum(e) => {
                let self_named = e.variants.iter().any(|v| v.name == e.name);
                if e.vis == crate::ast::Vis::Public {
                    if direct {
                        if !self_named {
                            out.names.push((e.name.clone(), true));
                        }
                        for v in &e.variants {
                            out.names.push((v.name.clone(), false));
                        }
                    }
                    out.enums.push((**e).clone());
                } else if direct {
                    if !self_named {
                        out.unexported
                            .push((e.name.clone(), mod_display.clone(), "enum"));
                    }
                    for v in &e.variants {
                        out.unexported
                            .push((v.name.clone(), mod_display.clone(), "enum"));
                    }
                }
            }
            crate::ast::Stmt::Let { name, vis, .. } if direct => {
                if *vis == crate::ast::Vis::Public {
                    out.names.push((name.clone(), false));
                } else {
                    out.unexported
                        .push((name.clone(), mod_display.clone(), "let"));
                }
            }
            crate::ast::Stmt::Const { name, vis, .. } if direct => {
                if *vis == crate::ast::Vis::Public {
                    out.names.push((name.clone(), true));
                } else {
                    out.unexported
                        .push((name.clone(), mod_display.clone(), "const"));
                }
            }
            _ => {}
        }
    }
    visiting.pop();
    if let Some(stamp) = cache_stamp {
        let cache = stdlib_export_cache()
            .get_or_init(|| std::sync::RwLock::new(std::collections::HashMap::new()));
        if let Ok(mut guard) = cache.write() {
            guard.insert((canon.clone(), direct), (stamp, out.clone()));
        }
    }
    visited.insert((canon, direct), out.clone());
    Ok(out)
}

/// What a module scan returns: the exported names (name, is_const), the
/// unexported declarations found while scanning ((module display name, local
/// name, declaration kind)), and the public function prototypes (for
/// cross-module arity checking in `spid3r check`).
pub type ModuleScanWithFuncs = (
    Vec<(String, bool)>,
    Vec<(String, String, &'static str)>,
    Vec<crate::ast::FnProto>,
);

pub fn module_info_of_in(
    path: &str,
    importer_file: &str,
    span: &Span,
    extra_dirs: &[std::path::PathBuf],
) -> Result<ModuleScan, Diagnostic> {
    module_info_with_funcs_in(path, importer_file, span, extra_dirs)
        .map(|(names, unexported, _)| (names, unexported))
}

pub fn module_info_with_funcs_in(
    path: &str,
    importer_file: &str,
    span: &Span,
    extra_dirs: &[std::path::PathBuf],
) -> Result<ModuleScanWithFuncs, Diagnostic> {
    let mut parsed_cache = ParsedModuleCache::default();
    module_info_with_funcs_in_cached(path, importer_file, span, extra_dirs, &mut parsed_cache)
}

pub fn module_info_with_funcs_in_cached(
    path: &str,
    importer_file: &str,
    span: &Span,
    extra_dirs: &[std::path::PathBuf],
    parsed_cache: &mut ParsedModuleCache,
) -> Result<ModuleScanWithFuncs, Diagnostic> {
    module_info_with_funcs_in_cached_with_alias(
        path,
        None,
        importer_file,
        span,
        extra_dirs,
        parsed_cache,
    )
}

pub fn module_info_with_funcs_in_cached_with_alias(
    path: &str,
    alias: Option<&str>,
    importer_file: &str,
    span: &Span,
    extra_dirs: &[std::path::PathBuf],
    parsed_cache: &mut ParsedModuleCache,
) -> Result<ModuleScanWithFuncs, Diagnostic> {
    // Same resolver as every backend, so the names the checker sees come from
    // the same file the engines will load. The diagnostic carries this
    // import's span instead of the module-internal one the resolver builds.
    let resolved =
        resolve::resolve_import(importer_file, path, alias, span.file.as_ref(), extra_dirs)
            .map_err(|mut e| {
                e.span = Some(span.clone());
                e
            })?
            .path;
    let canon = canonical_key(&resolved);
    let program: Arc<Program> = if let Some(cached) = parsed_cache.get(&canon) {
        Arc::clone(cached)
    } else {
        let src = read_module_source(&resolved).map_err(|e| {
            Diagnostic::at(
                Phase::Semantic,
                span.clone(),
                format!("cannot import '{}': {}", path, e),
            )
        })?;
        let file: Arc<str> = Arc::from(resolved.to_string_lossy().to_string());
        let p = Arc::new(
            parser::parse_file(&src, file).map_err(|e| sanitize_import_parse_err(path, e))?,
        );
        parsed_cache.insert(canon, Arc::clone(&p));
        p
    };
    let mod_display = resolved
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(path)
        .to_string();
    let mut names = Vec::new();
    let mut unexported = Vec::new();
    let mut funcs = Vec::new();
    for stmt in &program.stmts {
        match stmt {
            crate::ast::Stmt::Fn(f) => {
                if let Some(n) = &f.name {
                    if f.vis == crate::ast::Vis::Public {
                        names.push((n.clone(), false));
                        funcs.push((**f).clone());
                    } else {
                        unexported.push((n.clone(), mod_display.clone(), "fn"));
                    }
                }
            }
            crate::ast::Stmt::Class(c) => {
                if c.vis == crate::ast::Vis::Public {
                    names.push((c.name.clone(), false));
                } else {
                    unexported.push((c.name.clone(), mod_display.clone(), "class"));
                }
            }
            crate::ast::Stmt::Interface(i) => {
                if i.vis == crate::ast::Vis::Public {
                    names.push((i.name.clone(), false));
                } else {
                    unexported.push((i.name.clone(), mod_display.clone(), "interface"));
                }
            }
            crate::ast::Stmt::TypeAlias(ta) => {
                if ta.vis == crate::ast::Vis::Public {
                    names.push((ta.name.clone(), false));
                } else {
                    unexported.push((ta.name.clone(), mod_display.clone(), "type alias"));
                }
            }
            crate::ast::Stmt::Enum(e) => {
                let self_named = e.variants.iter().any(|v| v.name == e.name);
                if e.vis == crate::ast::Vis::Public {
                    if !self_named {
                        names.push((e.name.clone(), true));
                    }
                    for v in &e.variants {
                        names.push((v.name.clone(), false));
                    }
                } else {
                    if !self_named {
                        unexported.push((e.name.clone(), mod_display.clone(), "enum"));
                    }
                    for v in &e.variants {
                        unexported.push((v.name.clone(), mod_display.clone(), "enum"));
                    }
                }
            }
            crate::ast::Stmt::Let { name, vis, .. } => {
                if *vis == crate::ast::Vis::Public {
                    names.push((name.clone(), false));
                } else {
                    unexported.push((name.clone(), mod_display.clone(), "let"));
                }
            }
            crate::ast::Stmt::Const { name, vis, .. } => {
                if *vis == crate::ast::Vis::Public {
                    names.push((name.clone(), true));
                } else {
                    unexported.push((name.clone(), mod_display.clone(), "const"));
                }
            }
            _ => {}
        }
    }
    Ok((names, unexported, funcs))
}

/// Convenience for tests: a fresh interpreter with the default module dirs.
pub fn fresh_interp(file: &str) -> (Interp, Arc<Scheduler>) {
    let interp = Interp::new(Arc::from(file), default_module_dirs());
    let sched = interp.sched.clone();
    (interp, sched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comp01_parallel_parse_modules_parses_batch_deterministically() {
        let dir = std::env::temp_dir().join(format!(
            "spid3r_comp01_par_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let mut paths = Vec::new();
        for i in 0..6 {
            let p = dir.join(format!("m{}.matrix", i));
            std::fs::write(
                &p,
                format!("public fn f{}(x: int) -> int {{ return x + {}; }}\n", i, i),
            )
            .unwrap();
            paths.push(p);
        }
        // Include a duplicate path to verify deduplication.
        paths.push(paths[0].clone());

        let parsed = parallel_parse_modules(&paths);
        assert_eq!(parsed.len(), 6);
        for (i, p) in paths.iter().take(6).enumerate() {
            let canon = canonical_key(p);
            let prog = parsed
                .get(&canon)
                .expect("module missing from parallel parse")
                .as_ref()
                .expect("module failed to parse");
            assert_eq!(prog.stmts.len(), 1);
            match &prog.stmts[0] {
                crate::ast::Stmt::Fn(f) => {
                    assert_eq!(f.name.as_deref(), Some(format!("f{}", i).as_str()));
                }
                other => panic!("expected Fn stmt, got {:?}", other),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p3_t4_stdlib_export_cache_hits_across_fresh_checkers() {
        let span = Span::new("<test>", 1, 1, 0);
        let first = module_exports_of_in("web", "<test>", &span, &[])
            .expect("web stdlib exports should load");
        let (entries_after_first, hits_after_first) = stdlib_export_cache_stats();
        assert!(entries_after_first >= 1);

        let second = module_exports_of_in("web", "<test>", &span, &[])
            .expect("web stdlib exports should hit cache");
        let (_, hits_after_second) = stdlib_export_cache_stats();
        assert!(
            hits_after_second > hits_after_first,
            "expected stdlib export cache hit across fresh caches"
        );
        assert_eq!(first.names, second.names);
    }
}
