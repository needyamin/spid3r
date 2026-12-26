//! The reference runner: a tree-walk interpreter over the checked AST.
//! It stays the oracle for the bytecode virtual machine.

mod fast;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::ast::*;
use crate::diagnostics::{Diagnostic, Phase, Span};
use crate::environment::{self, Env};
use crate::sched::Scheduler;
use crate::value::collections::{self, FxHashMap};
use crate::value::{FunctionData, InstanceData, Value};

/// Maximum Spid3r call depth before the interpreter reports a stack overflow.
/// Deep recursion is a Spid3r error, not a Rust panic. The guard is checked on
/// every call, and the program runs on a thread with a large stack, so this
/// limit - not the OS stack size - is what stops runaway recursion.
pub const MAX_CALL_DEPTH: usize = 1_000;

#[cfg(not(target_arch = "wasm32"))]
// The program thread's stack. `MAX_CALL_DEPTH` (1000) is a documented
// language guarantee, and an interpreter frame costs tens of KB (the large
// `Diagnostic` sits in every `Result` on the call path), so 1000 levels need
// ~60 MB. 64 MiB left no margin: the depth-guard test passed locally but
// aborted with a stack overflow on macOS CI (different frame layout). 256 MiB
// is a virtual reservation, committed only as used.
const RUN_STACK_BYTES: usize = 256 * 1024 * 1024;

/// Stack size for REPL evaluation threads (same rationale as RUN_STACK_BYTES).
pub const REPL_STACK_BYTES: usize = 64 * 1024 * 1024;

/// Result of executing a statement: a value, a control-flow signal, or an error.
/// Errors are boxed (`Box<Diagnostic>`) so `Flow` and `Result<Value, Flow>` stay
/// compact (32 bytes) on every recursive `eval`/`exec_stmt` frame (Track 5 TW-3).
pub enum Flow {
    Value(Value),
    Return(Value),
    Break,
    Continue,
    Error(Box<Diagnostic>),
    /// An error no `try`/`catch` may intercept — currently only execution
    /// budget exhaustion. It propagates exactly like `Error` except that the
    /// `try` statement does not match it.
    Fatal(Box<Diagnostic>),
}

/// Public sweep handle for other crates in this workspace (`modules`) that
/// run interpreter entry points; see [`GuardSweep`].
pub struct GuardSweepPublic<'a> {
    interp: &'a Interp,
    mark: usize,
}

impl<'a> GuardSweepPublic<'a> {
    pub fn new(interp: &'a Interp) -> Self {
        GuardSweepPublic {
            interp,
            mark: interp.guard_mark(),
        }
    }
}

impl Drop for GuardSweepPublic<'_> {
    fn drop(&mut self) {
        self.interp.release_guards(self.mark);
    }
}

/// Releases every mutex this interpreter still holds when the entry-point
/// stack frame goes away.
///
/// A panic is never caught *inside* the engine — it unwinds out of the whole
/// run — so a sweep at each entry point (program run, spawned task, module
/// load) covers every user frame. On the normal path the sweep is a no-op:
/// the call boundaries already released their guards, so nothing is left
/// above the entry mark. The sweep lives at entry points, not per block, so
/// deep recursion does not pay extra stack per frame.
struct GuardSweep<'a> {
    interp: &'a Interp,
    mark: usize,
}

impl Drop for GuardSweep<'_> {
    fn drop(&mut self) {
        self.interp.release_guards(self.mark);
    }
}

#[derive(Clone)]
enum TraceCallee {
    Func(Option<String>),
    FuncArc(Arc<FunctionData>),
    Method(Arc<crate::value::ClassData>, Arc<FunctionData>),
    Ctor(Arc<crate::value::ClassData>),
}

impl TraceCallee {
    fn to_name(&self) -> Option<String> {
        match self {
            TraceCallee::Func(n) => n.clone(),
            TraceCallee::FuncArc(fd) => fd.proto.name.clone(),
            TraceCallee::Method(c, fd) => Some(format!(
                "{}::{}",
                c.name,
                fd.proto.name.as_deref().unwrap_or("")
            )),
            TraceCallee::Ctor(c) => Some(format!("{}::new", c.name)),
        }
    }
}

pub struct Interp {
    pub globals: Env,
    pub sched: Arc<Scheduler>,
    pub modules: Arc<Mutex<crate::modules::ModuleCache>>,
    pub file: Arc<str>,
    pub module_dirs: Vec<PathBuf>,
    /// Mutex guards held by the current scope; released at block exit. Each
    /// entry unlocks its mutex when dropped, so a panic unwinding through the
    /// interpreter cannot leave a user mutex locked.
    pub guards: Mutex<Vec<crate::sched::MutexGuardToken>>,
    guards_len: AtomicUsize,
    pub is_module: bool,
    pub public_names: Mutex<HashSet<String>>,
    /// Active call frames for error traces: (callee, call site).
    call_stack: Mutex<Vec<(TraceCallee, Span)>>,
    depth: AtomicUsize,
    /// Call-depth limit (`spid3r run --max-call-depth`); the engine default
    /// until the flag tightens it.
    max_call_depth: usize,
    /// Execution budget (`Engine::budget` / `spid3r run --budget`). `None`
    /// costs one `Option` check per charge site. Spawned tasks inherit a
    /// clone, so the whole run shares one allowance.
    budget: Option<crate::budget::Budget>,
    /// Wall-clock deadline (`runtime.wall_clock_limit_ms`); `None` = no
    /// deadline. Cloned into tasks and module interpreters so the whole run
    /// draws one deadline; expiry is fatal.
    wall_clock: Option<crate::budget::WallClock>,
    /// Heap cap (`runtime.memory_limit_mb`); `None` = unlimited. Shared like
    /// the budget; exceeding it is a catchable runtime error.
    mem_limit: Option<crate::budget::MemLimit>,
    /// Skip joining background tasks when `run_program` returns so a desktop
    /// GUI window can keep running until the window loop tears down.
    defer_task_drain: bool,
    /// Host-installed extra natives (for example `gui_*`) propagated to every
    /// imported module interpreter and spawned child interpreter.
    extra_natives: Arc<Mutex<Vec<ExtraNativeDef>>>,
}

pub(crate) type ExtraNativeDef = (
    &'static str,
    fn(&crate::value::NativeCtx, Vec<Value>) -> Result<Value, String>,
);

/// Lets builtin collections call Spid3r functions back (higher-order methods
/// such as `list.map(f)`, `filter`, `reduce`). The tree interpreter calls the
/// function value directly and re-enters `call_function`.
struct InterpCallbackHost<'a> {
    interp: &'a Interp,
    span: Span,
}

impl crate::value::collections::CallbackHost for InterpCallbackHost<'_> {
    fn call_callback(&mut self, f: &Value, args: Vec<Value>) -> Result<Value, String> {
        match self.interp.call_value(f.clone(), args, &self.span) {
            Ok(v) => Ok(v),
            Err(Flow::Error(d)) => {
                // This seam only carries a String, so stash the user-thrown
                // value for the engine's method-call seam to rebind in
                // `catch` (audit A-9) — otherwise `l.map(f)` where `f` throws
                // an object degrades the payload to its display string.
                crate::sched::stash_error_thrown(d.thrown.clone());
                Err(match &d.thrown {
                    Some(v) => crate::value::display_value(v),
                    None => d.message.clone(),
                })
            }
            // A fatal error (budget exhaustion) is not an ordinary callback
            // failure: the collection method propagates the message as its
            // error, which the enclosing statement turns back into an error —
            // and the next budget charge (already exhausted) is fatal again.
            Err(Flow::Fatal(d)) => Err(d.message.clone()),
            Err(Flow::Return(v)) => Ok(v),
            Err(_) => Err("invalid control flow in a callback".to_string()),
        }
    }
}

impl Interp {
    pub fn new(file: Arc<str>, module_dirs: Vec<PathBuf>) -> Self {
        let interp = Interp {
            globals: environment::new_global(),
            sched: Scheduler::shared(),
            modules: Arc::new(Mutex::new(crate::modules::ModuleCache::new())),
            file,
            module_dirs,
            guards: Mutex::new(Vec::new()),
            guards_len: AtomicUsize::new(0),
            is_module: false,
            public_names: Mutex::new(HashSet::new()),
            call_stack: Mutex::new(Vec::new()),
            depth: AtomicUsize::new(0),
            max_call_depth: MAX_CALL_DEPTH,
            budget: None,
            wall_clock: None,
            mem_limit: None,
            defer_task_drain: false,
            extra_natives: Arc::new(Mutex::new(Vec::new())),
        };
        crate::stdlib::install(&interp.globals, interp.sched.clone());
        interp.install_builtin_classes();
        interp
    }

    pub fn set_defer_task_drain(&mut self, defer: bool) {
        self.defer_task_drain = defer;
    }

    pub fn install_extra_natives(&self, defs: &[ExtraNativeDef]) {
        for (name, func) in defs {
            let native = crate::value::NativeFn { name, func: *func };
            environment::define(&self.globals, name, Value::Native(Arc::new(native)));
        }
        let mut guard = self.extra_natives.lock().unwrap();
        for &(name, func) in defs {
            if let Some(slot) = guard.iter_mut().find(|(n, _)| *n == name) {
                slot.1 = func;
            } else {
                guard.push((name, func));
            }
        }
    }

    pub(crate) fn extra_natives_handle(&self) -> Arc<Mutex<Vec<ExtraNativeDef>>> {
        self.extra_natives.clone()
    }

    /// The global environment this interpreter installed its builtins into.
    ///
    /// The debugger uses it to evaluate `print`/`watch` expressions: it binds
    /// the paused frame's locals as globals and evaluates there, so a watch can
    /// use anything the program can (`len(x)`, `json_write(v)`, a closure it
    /// closed over, ...) without a second evaluator existing.
    pub(crate) fn globals(&self) -> &Env {
        &self.globals
    }

    /// A module-side interpreter: its own globals, module mode, sharing the
    /// scheduler and the module cache with the importer.
    #[allow(clippy::too_many_arguments)] // the shared handles a child interpreter needs
    pub fn module_interp(
        file: Arc<str>,
        module_dirs: Vec<PathBuf>,
        sched: Arc<Scheduler>,
        modules: Arc<Mutex<crate::modules::ModuleCache>>,
        _importer_globals: Env,
        budget: Option<crate::budget::Budget>,
        max_call_depth: usize,
        wall_clock: Option<crate::budget::WallClock>,
        mem_limit: Option<crate::budget::MemLimit>,
    ) -> Self {
        let interp = Interp {
            globals: environment::new_global(),
            sched,
            modules,
            file,
            module_dirs,
            guards: Mutex::new(Vec::new()),
            guards_len: AtomicUsize::new(0),
            is_module: true,
            public_names: Mutex::new(HashSet::new()),
            call_stack: Mutex::new(Vec::new()),
            depth: AtomicUsize::new(0),
            max_call_depth,
            budget,
            wall_clock,
            mem_limit,
            defer_task_drain: false,
            extra_natives: Arc::new(Mutex::new(Vec::new())),
        };
        crate::stdlib::install(&interp.globals, interp.sched.clone());
        interp.install_builtin_classes();
        interp
    }

    /// A task-side interpreter sharing globals, scheduler, and module cache.
    pub fn shared(
        globals: Env,
        sched: Arc<Scheduler>,
        modules: Arc<Mutex<crate::modules::ModuleCache>>,
        file: Arc<str>,
        module_dirs: Vec<PathBuf>,
    ) -> Self {
        Interp {
            globals,
            sched,
            modules,
            file,
            module_dirs,
            guards: Mutex::new(Vec::new()),
            guards_len: AtomicUsize::new(0),
            is_module: false,
            public_names: Mutex::new(HashSet::new()),
            call_stack: Mutex::new(Vec::new()),
            depth: AtomicUsize::new(0),
            max_call_depth: MAX_CALL_DEPTH,
            budget: None,
            wall_clock: None,
            mem_limit: None,
            defer_task_drain: false,
            extra_natives: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn install_builtin_classes(&self) {
        // The root class. `extends Object` works; classes without a parent
        // simply have none.
        let object = crate::value::new_class(
            "Object".to_string(),
            None,
            Vec::new(),
            Vec::new(),
            HashMap::new(),
            None,
        );
        environment::define(&self.globals, "Object", Value::Class(object));
    }

    /// Run a whole program file: top-level statements first, then `main`.
    /// Returns the process exit code.
    ///
    /// Execution happens on a dedicated large-stack thread so that runaway
    /// recursion is stopped by MAX_CALL_DEPTH with a clean diagnostic instead
    /// of a Rust stack overflow.
    pub fn run_program(&self, program: &Program) -> Result<i32, Diagnostic> {
        if let Some(message) = crate::stdlib::fs_policy::execution_refusal() {
            return Err(Diagnostic::new(Phase::Runtime, message));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let result = std::thread::scope(|s| {
                let handle = std::thread::Builder::new()
                    .name("spid3r-tree-run".to_string())
                    .stack_size(RUN_STACK_BYTES)
                    .spawn_scoped(s, || {
                        struct ThreadTlsCleanup;
                        impl Drop for ThreadTlsCleanup {
                            fn drop(&mut self) {
                                fast::clear_thread_local_caches();
                                crate::value::collections::seq::clear_thread_local_pools();
                                crate::value::gc::flush_local_registry();
                            }
                        }
                        let _tls_cleanup = ThreadTlsCleanup;
                        self.run_program_inner(program)
                    })
                    .expect("failed to start the spid3r program thread");
                match handle.join() {
                    Ok(result) => result,
                    Err(_) => Err(Diagnostic::new(
                        Phase::Runtime,
                        "the program thread panicked; this is a bug in spid3r",
                    )),
                }
            });
            // Join-on-exit (audit A-3): wait for tasks `main` left running so
            // their output is not lost to process teardown — also on the error
            // path, where a failing program may still have live tasks.
            // GUI mode defers this drain until the window event loop tears down.
            if !self.defer_task_drain {
                crate::sched::join_tasks_at_exit();
            }
            result
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.run_program_inner(program)
        }
    }

    /// Run program inline on the current thread without spawning a new OS thread.
    /// Used by WebAssembly and embedded/in-memory callers.
    pub fn run_program_inline(&self, program: &Program) -> Result<i32, Diagnostic> {
        if let Some(message) = crate::stdlib::fs_policy::execution_refusal() {
            return Err(Diagnostic::new(Phase::Runtime, message));
        }
        let result = self.run_program_inner(program);
        // Same join-on-exit contract as `run_program` (audit A-3), so an
        // embedding host does not lose output written by spawned tasks.
        #[cfg(not(target_arch = "wasm32"))]
        crate::sched::join_tasks_at_exit();
        result
    }

    /// Run a module body: every top-level statement, and **no `fn main`
    /// required**.
    ///
    /// [`run_program`] is the *program* entry: it executes the top level and
    /// then calls `main`. A module has no entry point — the definitions are the
    /// point — so a loader needs this instead. A Spid3r-source plugin is exactly
    /// that case: its `public fn`s must be bound without inventing a `main`.
    pub fn run_module(&self, program: &Program) -> Result<(), Diagnostic> {
        if let Some(message) = crate::stdlib::fs_policy::execution_refusal() {
            return Err(Diagnostic::new(Phase::Runtime, message));
        }
        let _guard_sweep = GuardSweep {
            interp: self,
            mark: self.guard_mark(),
        };
        let lowered = crate::lower::lower(program);
        let _active = crate::sched::enter_active();
        let env = self.globals.clone();
        for stmt in &lowered.as_ref().stmts {
            match self.exec_stmt(stmt, &env) {
                Flow::Value(_) => {}
                Flow::Error(d) | Flow::Fatal(d) => return Err(*d),
                other => return Err(self.invalid_flow(&other, stmt.span())),
            }
        }
        Ok(())
    }

    fn make_invoker(&self) -> crate::stdlib::eventloop::CallbackInvoker {
        let globals = self.globals.clone();
        let sched = self.sched.clone();
        let modules = self.modules.clone();
        let file = self.file.clone();
        let module_dirs = self.module_dirs.clone();
        let budget = self.budget.clone();
        let wall_clock = self.wall_clock.clone();
        let mem_limit = self.mem_limit.clone();
        let max_depth = self.max_call_depth;
        let extra_natives = self.extra_natives.clone();
        Arc::new(move |cb, args| {
            let fd = match cb {
                Value::Function(f) => f,
                other => {
                    return Err(format!(
                        "event loop callback must be a function, found {}",
                        crate::value::type_name(&other)
                    ))
                }
            };
            let mut interp = Interp::shared(
                globals.clone(),
                sched.clone(),
                modules.clone(),
                file.clone(),
                module_dirs.clone(),
            );
            interp.extra_natives = extra_natives.clone();
            interp.set_budget(budget.clone());
            interp.set_wall_clock(wall_clock.clone());
            interp.set_mem_limit(mem_limit.clone());
            interp.max_call_depth = max_depth;
            let _inv_guard = crate::stdlib::eventloop::push_invoker(interp.make_invoker());
            let _guard_sweep = GuardSweep {
                interp: &interp,
                mark: 0,
            };
            let span = Span::new(file.clone(), 0, 0, 0);
            match interp.call_function(&fd, args, &span) {
                Ok(v) => Ok(v),
                Err(Flow::Error(d)) | Err(Flow::Fatal(d)) => Err(d.message),
                Err(_) => Err("unexpected control flow in event loop callback".to_string()),
            }
        })
    }

    fn run_program_inner(&self, program: &Program) -> Result<i32, Diagnostic> {
        let _limit_guard = crate::budget::ActiveLimitGuard::enter(
            self.budget.clone(),
            self.wall_clock.as_ref(),
            self.mem_limit.as_ref(),
        );
        let _inv_guard = crate::stdlib::eventloop::push_invoker(self.make_invoker());
        // `extern fn` resolves at link time, and the tree interpreter links
        // nothing. Refuse before running a single statement rather than
        // defining a function whose body is empty — a silent `null` return is
        // the one outcome worse than an error.
        if let Some(name) = program.stmts.iter().find_map(|s| match s {
            Stmt::Fn(f) if f.is_extern => Some(f.name.clone().unwrap_or_default()),
            _ => None,
        }) {
            return Err(Diagnostic::new(
                Phase::Usage,
                format!(
                    "extern fn '{name}' needs a native executable: the tree interpreter cannot call C. \
                     Build with `spid3r build`."
                ),
            ));
        }
        if let Some(name) = find_aot_intrinsic_in_program(program) {
            return Err(Diagnostic::new(
                Phase::Usage,
                format!(
                    "'{name}' needs a native executable: the tree interpreter cannot call C. \
                     Build with `spid3r build`."
                ),
            ));
        }
        // On a panic (which unwinds out of the whole run), release every user
        // mutex this interpreter still holds; see `GuardSweep`.
        let _guard_sweep = GuardSweep {
            interp: self,
            mark: self.guard_mark(),
        };
        // Every backend executes the *lowered* AST, never the parser's output
        // directly (see `crate::lower`). The pass is the identity today, so this
        // borrows rather than clones.
        let lowered = crate::lower::lower(program);
        let program = lowered.as_ref();
        // Count this thread as executing Spid3r code: the GC gate allows a
        // collection only when the caller is the only active thread (audit A-4).
        let _active = crate::sched::enter_active();
        let env = self.globals.clone();
        for stmt in &program.stmts {
            match self.exec_stmt(stmt, &env) {
                Flow::Value(_) => {}
                Flow::Error(d) => return Err(*d),
                Flow::Fatal(d) => return Err(*d),
                other => return Err(self.invalid_flow(&other, stmt.span())),
            }
        }
        let main = environment::get(&self.globals, "main");
        let main = match main {
            Some(Value::Function(fd)) => fd,
            Some(_) => {
                return Err(Diagnostic::new(
                    Phase::Semantic,
                    "main must be a function: fn main() { ... }",
                ))
            }
            None => return Ok(0),
        };
        let span = main.proto.span.clone();
        let v = match self.call_function_arc(&main, Vec::new(), &span) {
            Ok(v) => v,
            Err(Flow::Error(d)) => return Err(*d),
            Err(Flow::Fatal(d)) => return Err(*d),
            Err(_) => {
                return Err(Diagnostic::new(
                    Phase::Runtime,
                    "main ended with invalid control flow",
                ))
            }
        };
        Ok(match v {
            Value::Int(i) => i as i32,
            _ => 0,
        })
    }

    pub(crate) fn invalid_flow(&self, f: &Flow, span: &Span) -> Diagnostic {
        let what = match f {
            Flow::Return(_) => "return outside a function",
            Flow::Break => "break outside a loop",
            Flow::Continue => "continue outside a loop",
            _ => "invalid control flow",
        };
        Diagnostic::at(Phase::Runtime, span.clone(), what)
    }

    // ------------------------------------------------------------- errors

    /// Build a runtime error. Cold path: kept out of line so the (large)
    /// `Diagnostic` locals do not land in the frame of every caller — the
    /// interpreter recurses once per call level, and inflating `eval`'s frame
    /// multiplies directly into the recursion stack budget.
    #[inline(never)]
    pub fn rt(&self, span: &Span, msg: impl Into<String>) -> Flow {
        Flow::Error(Box::new(
            Diagnostic::at(Phase::Runtime, span.clone(), msg).with_trace(self.trace_frames(span)),
        ))
    }

    /// Build a fatal runtime error: same shape as [`Interp::rt`], but no
    /// `try`/`catch` may intercept it. Used for execution-budget exhaustion.
    #[inline(never)]
    pub fn fatal(&self, span: &Span, msg: impl Into<String>) -> Flow {
        Flow::Fatal(Box::new(
            Diagnostic::at(Phase::Runtime, span.clone(), msg).with_trace(self.trace_frames(span)),
        ))
    }

    /// Charge one budget unit; returns the fatal flow when the budget is
    /// exhausted. `None` (the default) costs one `Option` check.
    #[inline]
    fn charge_budget(&self, span: &Span) -> Option<Flow> {
        match &self.budget {
            Some(b) if !b.charge(1) => Some(self.fatal(span, "execution budget exhausted")),
            _ => None,
        }
    }

    /// Install an execution budget (`Engine::budget`, `spid3r run --budget`).
    /// `None` (the default) means unlimited.
    pub fn set_budget(&mut self, budget: Option<crate::budget::Budget>) {
        self.budget = budget;
    }

    /// Install the wall-clock deadline (`runtime.wall_clock_limit_ms`).
    /// `None` (the default) means unlimited; expiry is fatal.
    pub fn set_wall_clock(&mut self, wall_clock: Option<crate::budget::WallClock>) {
        self.wall_clock = wall_clock;
    }

    /// Install the heap cap (`runtime.memory_limit_mb`). `None` (the default)
    /// means unlimited; exceeding it is catchable.
    pub fn set_mem_limit(&mut self, mem_limit: Option<crate::budget::MemLimit>) {
        self.mem_limit = mem_limit;
    }

    /// Enforce the wall-clock deadline and the heap cap at a statement
    /// boundary or a post-native-call guard. The wall clock is fatal (like
    /// budget exhaustion); the memory cap is a catchable runtime error. The
    /// memory check itself is O(1) amortized: the heap estimate is cached in
    /// the collector and refreshed at most once per rescan interval.
    #[inline]
    fn check_limits(&self, span: &Span) -> Option<Flow> {
        if let Some(wc) = &self.wall_clock {
            if wc.exceeded() {
                return Some(self.fatal(span, wc.message()));
            }
        }
        if let Some(ml) = &self.mem_limit {
            if let Some(msg) = ml.check() {
                return Some(self.rt(span, msg));
            }
        }
        None
    }

    #[inline]
    fn native_err(&self, span: &Span, msg: String) -> Flow {
        if let Some(wc) = &self.wall_clock {
            if wc.exceeded() {
                return self.fatal(span, wc.message());
            }
        }
        if msg == "execution budget exhausted"
            && self.budget.as_ref().is_some_and(|b| b.exhausted())
        {
            return self.fatal(span, msg);
        }
        self.rt(span, msg)
    }

    /// Tighten the call-depth limit (`spid3r run --max-call-depth`). Must be
    /// at least 1; the engine default is [`MAX_CALL_DEPTH`].
    pub fn set_max_call_depth(&mut self, limit: usize) {
        self.max_call_depth = limit.max(1);
    }

    /// The stack-overflow diagnostic, naming the limit when the flag set a
    /// non-default one, so `--max-call-depth` failures are self-describing.
    fn depth_error(&self, span: &Span) -> Flow {
        if self.max_call_depth == MAX_CALL_DEPTH {
            self.rt(span, "stack overflow: call depth limit reached")
        } else {
            self.rt(
                span,
                format!(
                    "stack overflow: call depth limit reached (limit {})",
                    self.max_call_depth
                ),
            )
        }
    }

    /// Share this interpreter's budget (clone) with a child interpreter —
    /// spawned tasks and module initialization draw one allowance.
    pub(crate) fn budget_handle(&self) -> Option<crate::budget::Budget> {
        self.budget.clone()
    }

    /// Share the wall-clock deadline (clone) with a child interpreter.
    pub(crate) fn wall_clock_handle(&self) -> Option<crate::budget::WallClock> {
        self.wall_clock.clone()
    }

    /// Share the heap cap (clone) with a child interpreter.
    pub(crate) fn mem_limit_handle(&self) -> Option<crate::budget::MemLimit> {
        self.mem_limit.clone()
    }

    /// The configured call-depth limit, for a child interpreter (modules).
    pub(crate) fn max_call_depth(&self) -> usize {
        self.max_call_depth
    }

    // ------------------------------------------------------------ statements

    #[inline]
    fn guard_mark(&self) -> usize {
        self.guards_len.load(Ordering::Relaxed)
    }

    #[inline]
    fn release_guards(&self, mark: usize) {
        if self.guards_len.load(Ordering::Relaxed) <= mark {
            return;
        }
        let mut guards = self.guards.lock().unwrap();
        while guards.len() > mark {
            // Dropping the token unlocks the mutex (and wakes a waiter).
            guards.pop();
        }
        self.guards_len.store(guards.len(), Ordering::Relaxed);
    }

    #[inline]
    fn block_needs_env(stmts: &[Stmt]) -> bool {
        stmts.iter().any(|s| {
            matches!(
                s,
                Stmt::Let { .. }
                    | Stmt::Const { .. }
                    | Stmt::Fn(_)
                    | Stmt::Class(_)
                    | Stmt::Import { .. }
            )
        })
    }

    pub fn exec_block(&self, stmts: &[Stmt], env: &Env) -> Flow {
        for s in stmts {
            // Execution budget: one unit per statement.
            if let Some(flow) = self.charge_budget(s.span()) {
                return flow;
            }
            // Wall-clock deadline / heap cap, checked at every statement
            // boundary (same cadence as the budget).
            if let Some(flow) = self.check_limits(s.span()) {
                return flow;
            }
            // Cycle collection at a statement boundary (no-op unless SPID3R_GC).
            crate::value::gc::maybe_collect();
            // Cancellation point: a cancelled task stops at the next
            // statement boundary.
            if crate::sched::current_task_cancelled() {
                return self.rt(s.span(), "task cancelled");
            }
            match self.exec_stmt(s, env) {
                Flow::Value(_) => continue,
                other => return other,
            }
        }
        Flow::Value(Value::Null)
    }

    pub fn exec_stmt(&self, s: &Stmt, env: &Env) -> Flow {
        match s {
            // `crate::lower` rewrites `yield` into the generator form; seeing
            // one here is a pipeline bug.
            Stmt::Yield { span, .. } => self.rt(
                span,
                "internal error: a `yield` reached the interpreter without lowering",
            ),
            // `crate::lower` turns an enum into constructor functions; a backend
            // must never see the declaration itself.
            Stmt::LetTuple { span, .. } | Stmt::LetPat { span, .. } => {
                Flow::Error(Box::new(crate::diagnostics::Diagnostic::at(
                    crate::diagnostics::Phase::Runtime,
                    span.clone(),
                    "internal error: a destructuring `let` reached the interpreter without \
                 lowering (this is a bug in spid3r)",
                )))
            }
            Stmt::Defer { span, .. } => Flow::Error(Box::new(crate::diagnostics::Diagnostic::at(
                crate::diagnostics::Phase::Runtime,
                span.clone(),
                "internal error: a `defer` reached the interpreter without lowering \
                 (this is a bug in spid3r)",
            ))),
            Stmt::Enum(e) => Flow::Error(Box::new(crate::diagnostics::Diagnostic::at(
                crate::diagnostics::Phase::Runtime,
                e.span.clone(),
                "internal error: an enum declaration reached the interpreter without \
                 lowering (this is a bug in spid3r)",
            ))),
            Stmt::Import { path, alias, span } => {
                match crate::modules::load_import(self, path, alias.as_deref(), span) {
                    Ok(names) => {
                        if let Some(selections) = alias
                            .as_deref()
                            .and_then(crate::modules::parse_import_selections)
                        {
                            for (export_name, local_name) in selections {
                                if let Some((_, value, is_const)) =
                                    names.iter().find(|(n, _, _)| n == &export_name)
                                {
                                    if *is_const {
                                        environment::define_const(env, &local_name, value.clone());
                                    } else {
                                        environment::define(env, &local_name, value.clone());
                                    }
                                }
                            }
                        } else if let Some(alias_name) = alias {
                            let mut entries = Vec::new();
                            let mut frozen = crate::value::collections::FxHashSet::default();
                            for (name, value, is_const) in names {
                                let key = crate::value::MapKey::Str(name.into());
                                if is_const {
                                    // A `public const` export stays immutable
                                    // through the namespace as well.
                                    frozen.insert(key.clone());
                                }
                                entries.push((key, value));
                            }
                            // The alias is a **module namespace**: a read-only view
                            // of the module's exports. `mu.get()` calls the
                            // module's `get`, and the namespace cannot be mutated.
                            let map_val = Value::Map(crate::value::new_ref(
                                crate::value::collections::MapData::named_namespace(
                                    Some(alias_name.clone()),
                                    entries,
                                    frozen,
                                ),
                            ));
                            environment::define_const(env, alias_name, map_val);
                        } else {
                            for (name, value, is_const) in names {
                                if is_const {
                                    environment::define_const(env, &name, value);
                                } else {
                                    environment::define(env, &name, value);
                                }
                            }
                        }
                        Flow::Value(Value::Null)
                    }
                    Err(d) => {
                        // A module whose initialization exhausted the shared
                        // budget must surface as fatal, not as a catchable
                        // import error. The same holds for the shared wall-clock
                        // deadline.
                        if let Some(b) = &self.budget {
                            if b.exhausted() {
                                return self.fatal(s.span(), "execution budget exhausted");
                            }
                        }
                        if let Some(wc) = &self.wall_clock {
                            if wc.exceeded() {
                                return self.fatal(s.span(), wc.message());
                            }
                        }
                        Flow::Error(Box::new(d))
                    }
                }
            }
            Stmt::Fn(proto) => {
                if let Some(name) = &proto.name {
                    let f =
                        Value::Function(crate::value::new_function((**proto).clone(), env.clone()));
                    environment::define(env, name, f);
                    if self.is_module && proto.vis == Vis::Public {
                        self.public_names.lock().unwrap().insert(name.clone());
                    }
                }
                Flow::Value(Value::Null)
            }
            Stmt::Class(decl) => {
                let class = self.build_class(decl, env);
                environment::define(env, &decl.name, Value::Class(class));
                if self.is_module && decl.vis == Vis::Public {
                    self.public_names.lock().unwrap().insert(decl.name.clone());
                }
                Flow::Value(Value::Null)
            }
            Stmt::Interface(decl) => {
                if self.is_module && decl.vis == Vis::Public {
                    self.public_names.lock().unwrap().insert(decl.name.clone());
                }
                Flow::Value(Value::Null)
            }
            Stmt::Let {
                name, value, vis, ..
            } => {
                let v = match value {
                    Some(e) => match self.eval(e, env) {
                        Ok(v) => v,
                        Err(f) => return f,
                    },
                    None => Value::Null,
                };
                environment::define(env, name, v);
                if self.is_module && *vis == Vis::Public {
                    self.public_names.lock().unwrap().insert(name.clone());
                }
                Flow::Value(Value::Null)
            }
            Stmt::Const {
                name, value, vis, ..
            } => {
                let v = match self.eval(value, env) {
                    Ok(v) => v,
                    Err(f) => return f,
                };
                environment::define_const(env, name, v);
                if self.is_module && *vis == Vis::Public {
                    self.public_names.lock().unwrap().insert(name.clone());
                }
                Flow::Value(Value::Null)
            }
            Stmt::If {
                cond,
                then,
                elifs,
                els,
                ..
            } => {
                let c = match self.eval(cond, env) {
                    Ok(v) => v,
                    Err(f) => return f,
                };
                if crate::value::truthy(&c) {
                    let mark = self.guard_mark();
                    let r = if Self::block_needs_env(&then.stmts) {
                        let benv = environment::child(env);
                        self.exec_block(&then.stmts, &benv)
                    } else {
                        self.exec_block(&then.stmts, env)
                    };
                    self.release_guards(mark);
                    return r;
                }
                for (ec, eb) in elifs {
                    let c = match self.eval(ec, env) {
                        Ok(v) => v,
                        Err(f) => return f,
                    };
                    if crate::value::truthy(&c) {
                        let mark = self.guard_mark();
                        let r = if Self::block_needs_env(&eb.stmts) {
                            let benv = environment::child(env);
                            self.exec_block(&eb.stmts, &benv)
                        } else {
                            self.exec_block(&eb.stmts, env)
                        };
                        self.release_guards(mark);
                        return r;
                    }
                }
                if let Some(eb) = els {
                    let mark = self.guard_mark();
                    let r = if Self::block_needs_env(&eb.stmts) {
                        let benv = environment::child(env);
                        self.exec_block(&eb.stmts, &benv)
                    } else {
                        self.exec_block(&eb.stmts, env)
                    };
                    self.release_guards(mark);
                    return r;
                }
                Flow::Value(Value::Null)
            }
            Stmt::While { cond, body, .. } => {
                let needs_env = Self::block_needs_env(&body.stmts);
                loop {
                    // Budget: one unit per iteration, so an empty-body loop
                    // still consumes allowance (the body's statements charge
                    // on top of this).
                    if let Some(flow) = self.charge_budget(cond.span()) {
                        return flow;
                    }
                    // A `while(true)` body that only blocks (e.g. `sleep_ms`)
                    // returns between boundaries: the deadline and the heap
                    // cap must be checked here too.
                    if let Some(flow) = self.check_limits(cond.span()) {
                        return flow;
                    }
                    let c = match self.eval(cond, env) {
                        Ok(v) => v,
                        Err(f) => return f,
                    };
                    if !crate::value::truthy(&c) {
                        return Flow::Value(Value::Null);
                    }
                    let mark = self.guard_mark();
                    let res = if needs_env {
                        let benv = environment::child(env);
                        self.exec_block(&body.stmts, &benv)
                    } else {
                        self.exec_block(&body.stmts, env)
                    };
                    match res {
                        Flow::Value(_) => {
                            self.release_guards(mark);
                        }
                        Flow::Break => {
                            self.release_guards(mark);
                            return Flow::Value(Value::Null);
                        }
                        Flow::Continue => {
                            self.release_guards(mark);
                        }
                        other => {
                            self.release_guards(mark);
                            return other;
                        }
                    }
                }
            }
            Stmt::ForIn {
                var, iter, body, ..
            } => {
                let iter_val = match self.eval(iter, env) {
                    Ok(v) => v,
                    Err(f) => return f,
                };
                if collections::is_generator_map(&iter_val) {
                    loop {
                        if let Some(flow) = self.charge_budget(iter.span()) {
                            let _ = collections::gen_close(&iter_val);
                            return flow;
                        }
                        if let Some(flow) = self.check_limits(iter.span()) {
                            let _ = collections::gen_close(&iter_val);
                            return flow;
                        }
                        let item = match collections::gen_pull_next(&iter_val) {
                            Ok(Some(v)) => v,
                            Ok(None) => return Flow::Value(Value::Null),
                            Err(msg) => {
                                let _ = collections::gen_close(&iter_val);
                                return self.rt(iter.span(), msg);
                            }
                        };
                        let ienv = environment::child(env);
                        environment::define(&ienv, var, item);
                        let mark = self.guard_mark();
                        match self.exec_block(&body.stmts, &ienv) {
                            Flow::Value(_) | Flow::Continue => {
                                self.release_guards(mark);
                            }
                            Flow::Break => {
                                self.release_guards(mark);
                                let _ = collections::gen_close(&iter_val);
                                return Flow::Value(Value::Null);
                            }
                            other => {
                                self.release_guards(mark);
                                let _ = collections::gen_close(&iter_val);
                                return other;
                            }
                        }
                    }
                }
                if let Value::Instance(ref inst) = iter_val {
                    let has_next = {
                        let ib = inst.lock().unwrap();
                        Self::find_method(&ib.class, "next").is_some()
                    };
                    if has_next {
                        loop {
                            if let Some(flow) = self.charge_budget(iter.span()) {
                                return flow;
                            }
                            if let Some(flow) = self.check_limits(iter.span()) {
                                return flow;
                            }
                            let next_val = match self.call_instance_method(
                                inst,
                                "next",
                                Vec::new(),
                                iter.span(),
                            ) {
                                Ok(v) => v,
                                Err(f) => return f,
                            };
                            let item = match next_val {
                                Value::Option(Some(opt)) => opt.0.clone(),
                                Value::Option(None) => return Flow::Value(Value::Null),
                                other => {
                                    return self.rt(
                                        iter.span(),
                                        format!(
                                            "Iterator.next() must return option (some(v) or none), found {}",
                                            crate::value::type_name(&other)
                                        ),
                                    );
                                }
                            };
                            let ienv = environment::child(env);
                            environment::define(&ienv, var, item);
                            let mark = self.guard_mark();
                            match self.exec_block(&body.stmts, &ienv) {
                                Flow::Value(_) | Flow::Continue => {
                                    self.release_guards(mark);
                                }
                                Flow::Break => {
                                    self.release_guards(mark);
                                    return Flow::Value(Value::Null);
                                }
                                other => {
                                    self.release_guards(mark);
                                    return other;
                                }
                            }
                        }
                    }
                }
                let items = match collections::iter_values(&iter_val) {
                    Ok(items) => items,
                    Err(msg) => return self.rt(iter.span(), msg),
                };
                for item in items {
                    // Budget: one unit per iteration (an empty body still
                    // consumes allowance).
                    if let Some(flow) = self.charge_budget(iter.span()) {
                        return flow;
                    }
                    if let Some(flow) = self.check_limits(iter.span()) {
                        return flow;
                    }
                    let ienv = environment::child(env);
                    environment::define(&ienv, var, item);
                    let mark = self.guard_mark();
                    match self.exec_block(&body.stmts, &ienv) {
                        Flow::Value(_) => {
                            self.release_guards(mark);
                        }
                        Flow::Break => {
                            self.release_guards(mark);
                            return Flow::Value(Value::Null);
                        }
                        Flow::Continue => {
                            self.release_guards(mark);
                        }
                        other => {
                            self.release_guards(mark);
                            return other;
                        }
                    }
                }
                Flow::Value(Value::Null)
            }
            Stmt::ForC {
                init,
                cond,
                post,
                body,
                ..
            } => {
                let lenv = environment::child(env);
                match self.exec_stmt(init, &lenv) {
                    Flow::Value(_) => {}
                    other => return other,
                }
                let needs_env = Self::block_needs_env(&body.stmts);
                loop {
                    // Budget: one unit per iteration, matching `while` / `for-in`
                    // (SEC-V1: C-style loops previously charged no step budget).
                    if let Some(flow) = self.charge_budget(cond.span()) {
                        return flow;
                    }
                    let c = match self.eval(cond, &lenv) {
                        Ok(v) => v,
                        Err(f) => return f,
                    };
                    if !crate::value::truthy(&c) {
                        return Flow::Value(Value::Null);
                    }
                    // Same iteration-level enforcement as `while`/`for-in`.
                    if let Some(flow) = self.check_limits(cond.span()) {
                        return flow;
                    }
                    let mark = self.guard_mark();
                    let body_flow = if needs_env {
                        let benv = environment::child(&lenv);
                        self.exec_block(&body.stmts, &benv)
                    } else {
                        self.exec_block(&body.stmts, &lenv)
                    };
                    self.release_guards(mark);
                    match body_flow {
                        Flow::Value(_) => {}
                        Flow::Break => return Flow::Value(Value::Null),
                        Flow::Continue => {}
                        other => return other,
                    }
                    match self.eval(post, &lenv) {
                        Ok(_) => {}
                        Err(f) => return f,
                    }
                }
            }
            Stmt::Return { value, span: _ } => {
                let v = match value {
                    Some(e) => match self.eval(e, env) {
                        Ok(v) => v,
                        Err(f) => return f,
                    },
                    None => Value::Null,
                };
                Flow::Return(v)
            }
            Stmt::Break { .. } => Flow::Break,
            Stmt::Continue { .. } => Flow::Continue,
            Stmt::Block(b) => {
                let mark = self.guard_mark();
                let r = if Self::block_needs_env(&b.stmts) {
                    let benv = environment::child(env);
                    self.exec_block(&b.stmts, &benv)
                } else {
                    self.exec_block(&b.stmts, env)
                };
                self.release_guards(mark);
                r
            }
            Stmt::Expr(e) => match self.eval(e, env) {
                Ok(v) => Flow::Value(v),
                Err(f) => f,
            },
            Stmt::Spawn { callable, span } => {
                let f = match self.eval(callable, env) {
                    Ok(v) => v,
                    Err(flow) => return flow,
                };
                let fd = match f {
                    Value::Function(fd) => fd,
                    other => {
                        return self.rt(
                            span,
                            format!(
                                "spawn expects a function, found {}",
                                crate::value::type_name(&other)
                            ),
                        )
                    }
                };
                let globals = self.globals.clone();
                let sched = self.sched.clone();
                let modules = self.modules.clone();
                let file = self.file.clone();
                let module_dirs = self.module_dirs.clone();
                let budget = self.budget.clone();
                let wall_clock = self.wall_clock.clone();
                let mem_limit = self.mem_limit.clone();
                let max_depth = self.max_call_depth;
                let extra_natives = self.extra_natives.clone();
                let span2 = span.clone();
                let handle = self.sched.spawn_job(Box::new(move || {
                    let mut interp = Interp::shared(globals, sched, modules, file, module_dirs);
                    interp.extra_natives = extra_natives;
                    // The task draws from the same allowance as its spawner.
                    interp.set_budget(budget);
                    interp.set_wall_clock(wall_clock);
                    interp.set_mem_limit(mem_limit);
                    interp.max_call_depth = max_depth;
                    let _inv_guard = crate::stdlib::eventloop::push_invoker(interp.make_invoker());
                    let _inv_guard = crate::stdlib::eventloop::push_invoker(interp.make_invoker());
                    // A panic in the task releases the task's mutexes (see
                    // `GuardSweep`).
                    let _guard_sweep = GuardSweep {
                        interp: &interp,
                        mark: 0,
                    };
                    // Surface the user-thrown value across the task boundary
                    // so `join`/`await` rethrow is structural: `catch` on the
                    // joining side rebinds the original value, not its display
                    // string (audit A-9).
                    match interp.call_function(&fd, Vec::new(), &span2) {
                        Ok(v) => crate::sched::TaskOutcome {
                            result: Ok(v),
                            thrown: None,
                        },
                        Err(Flow::Error(d)) => crate::sched::TaskOutcome {
                            thrown: d.thrown.clone(),
                            result: Err(match &d.thrown {
                                Some(v) => crate::value::display_value(v),
                                None => d.message.clone(),
                            }),
                        },
                        // A fatal error stops the task with its message; the
                        // shared budget stays exhausted, so the task's joiner
                        // fails at its next charge site too.
                        Err(Flow::Fatal(d)) => crate::sched::TaskOutcome {
                            result: Err(d.message.clone()),
                            thrown: None,
                        },
                        Err(_) => crate::sched::TaskOutcome {
                            result: Err("invalid control flow in task".to_string()),
                            thrown: None,
                        },
                    }
                }));
                Flow::Value(Value::Task(handle))
            }
            Stmt::Try {
                body,
                catch,
                finally,
                ..
            } => {
                let benv = environment::child(env);
                let mark = self.guard_mark();
                let body_flow = self.exec_block(&body.stmts, &benv);
                self.release_guards(mark);
                let mut result = match body_flow {
                    Flow::Error(d) => match catch {
                        Some(cc) => {
                            let cenv = environment::child(env);
                            let bound = match d.thrown {
                                Some(v) => v,
                                None => Value::Str(d.message.into()),
                            };
                            environment::define(&cenv, &cc.name, bound);
                            let cmark = self.guard_mark();
                            let r = self.exec_block(&cc.body.stmts, &cenv);
                            self.release_guards(cmark);
                            r
                        }
                        None => Flow::Error(d),
                    },
                    other => other,
                };
                if let Some(fb) = finally {
                    let fenv = environment::child(env);
                    let fmark = self.guard_mark();
                    let fr = self.exec_block(&fb.stmts, &fenv);
                    self.release_guards(fmark);
                    if !matches!(fr, Flow::Value(_)) {
                        result = fr;
                    }
                }
                result
            }
            Stmt::Throw { value, span } => {
                let v = match self.eval(value, env) {
                    Ok(v) => v,
                    Err(f) => return f,
                };
                let mut d = Diagnostic::at(Phase::Runtime, span.clone(), "uncaught throw")
                    .with_trace(self.trace_frames(span));
                d.thrown = Some(v);
                Flow::Error(Box::new(d))
            }
            Stmt::TypeAlias(_) => Flow::Value(Value::Null),
        }
    }

    // ----------------------------------------------------------- expressions

    pub fn eval(&self, e: &Expr, env: &Env) -> Result<Value, Flow> {
        match e {
            // Surface-only nodes: `crate::lower` rewrites these into a temp plus
            // statements before any backend runs. Reaching one here means the
            // lowering pass was skipped, which is an internal bug, not a program
            // error — report it instead of aborting the host.
            Expr::NamedArg { span, .. } => Err(self.rt(
                span,
                "internal error: a named argument reached the interpreter without lowering",
            )),
            Expr::If { span, .. }
            | Expr::Coalesce { span, .. }
            | Expr::Match { span, .. }
            | Expr::Propagate(_, span) => Err(self.rt(
                span,
                "internal error: a surface-only expression reached the interpreter \
                     without lowering (this is a bug in spid3r)",
            )),
            // `obj?.field` — the null-safe dot (F-4): a null receiver AND a
            // missing map key both read as null; every other failure (an
            // instance without the field, a non-fieldable type) stays the
            // same catchable error plain `.` raises.
            Expr::OptField { object, name, span } => {
                let obj = self.eval(object, env)?;
                match &obj {
                    Value::Null => Ok(Value::Null),
                    Value::Map(_) => match self.field_get(&obj, name, span) {
                        Ok(v) => Ok(v),
                        Err(_) => Ok(Value::Null),
                    },
                    _ => self.field_get(&obj, name, span),
                }
            }
            Expr::Int(i, _) => Ok(Value::Int(*i)),
            Expr::Float(f, _) => Ok(Value::Float(*f)),
            Expr::Bool(b, _) => Ok(Value::Bool(*b)),
            Expr::Null(_) => Ok(Value::Null),
            Expr::Str(s, _) => Ok(Value::Str(s.clone().into())),
            Expr::Ident(name, span) => {
                if name == "none" {
                    return Ok(Value::Option(None));
                }
                match environment::get(env, name) {
                    Some(v) => Ok(v),
                    None => Err(self.rt(span, format!("unknown name '{}'", name))),
                }
            }
            Expr::List(items, span) => {
                let mut vals = Vec::with_capacity(items.len());
                for it in items {
                    vals.push(self.eval(it, env)?);
                }
                collections::construct("list", vals).map_err(|msg| self.rt(span, msg))
            }
            Expr::Fn(proto) => Ok(Value::Function(crate::value::new_function(
                (**proto).clone(),
                env.clone(),
            ))),
            Expr::Unary { op, expr, span } => {
                let v = self.eval(expr, env)?;
                match op {
                    UnOp::Not => Ok(Value::Bool(!crate::value::truthy(&v))),
                    UnOp::Neg => match v {
                        Value::Int(i) => Ok(Value::Int(
                            crate::value::checked_neg(i).map_err(|e| self.rt(span, e))?,
                        )),
                        Value::Float(f) => Ok(Value::Float(-f)),
                        other => match self.unary_operator_call(&other, "__neg__", span) {
                            Some(res) => res,
                            None => {
                                let msg = match &other {
                                    Value::Native(n) if n.name == "inf" || n.name == "nan" => {
                                        format!(
                                            "cannot negate builtin function '{}' (call it as -{}())",
                                            n.name, n.name
                                        )
                                    }
                                    _ => {
                                        format!("cannot negate {}", crate::value::type_name(&other))
                                    }
                                };
                                Err(self.rt(span, msg))
                            }
                        },
                    },
                }
            }
            Expr::Binary { op, l, r, span } => {
                let lv = self.eval(l, env)?;
                let rv = self.eval(r, env)?;
                self.eval_binary(*op, lv, rv, span)
            }
            Expr::Logical { op, l, r, .. } => {
                let lv = self.eval(l, env)?;
                match op {
                    LogOp::And => {
                        if !crate::value::truthy(&lv) {
                            return Ok(Value::Bool(false));
                        }
                        let rv = self.eval(r, env)?;
                        Ok(Value::Bool(crate::value::truthy(&rv)))
                    }
                    LogOp::Or => {
                        if crate::value::truthy(&lv) {
                            return Ok(Value::Bool(true));
                        }
                        let rv = self.eval(r, env)?;
                        Ok(Value::Bool(crate::value::truthy(&rv)))
                    }
                }
            }
            Expr::Assign {
                target,
                op,
                value,
                span,
            } => {
                let v = self.eval(value, env)?;
                match &**target {
                    Expr::Ident(name, _) => {
                        let new_v = if *op == AssignOp::Assign {
                            v
                        } else {
                            let old = match environment::get(env, name) {
                                Some(v) => v,
                                None => {
                                    return Err(self.rt(span, format!("unknown name '{}'", name)))
                                }
                            };
                            self.compound(*op, old, v, span)?
                        };
                        if let Err(e) = environment::assign(env, name, new_v.clone()) {
                            return Err(self.rt(
                                span,
                                match e {
                                    environment::AssignError::Const(n) => {
                                        format!("cannot assign to const '{}'", n)
                                    }
                                    environment::AssignError::Unbound(n) => {
                                        format!("unknown name '{}'", n)
                                    }
                                },
                            ));
                        }
                        Ok(new_v)
                    }
                    Expr::Index { object, index, .. } => {
                        let obj = self.eval(object, env)?;
                        let idx = self.eval(index, env)?;
                        let new_v = if *op == AssignOp::Assign {
                            v
                        } else {
                            let old = self.index_get(&obj, &idx, span)?;
                            self.compound(*op, old, v, span)?
                        };
                        self.index_set(&obj, &idx, new_v.clone(), span)?;
                        Ok(new_v)
                    }
                    Expr::Field { object, name, .. } => {
                        let obj = self.eval(object, env)?;
                        let new_v = if *op == AssignOp::Assign {
                            v
                        } else {
                            let old = self.field_get(&obj, name, span)?;
                            self.compound(*op, old, v, span)?
                        };
                        self.field_set(&obj, name, new_v.clone(), span)?;
                        Ok(new_v)
                    }
                    _ => Err(self.rt(span, "invalid assignment target")),
                }
            }
            Expr::Call {
                callee, args, span, ..
            } => {
                if let Expr::Ident(name, _) = &**callee {
                    if collections::is_constructor(name) {
                        let mut vals = Vec::with_capacity(args.len());
                        for a in args {
                            vals.push(self.eval(a, env)?);
                        }
                        return collections::construct(name, vals)
                            .map_err(|msg| self.rt(span, msg));
                    }
                }
                let f = self.eval(callee, env)?;
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval(a, env)?);
                }
                self.call_value(f, vals, span)
            }
            Expr::Method {
                object,
                name,
                args,
                span,
            } => {
                let obj = self.eval(object, env)?;
                if let Value::MutexVal(m) = &obj {
                    if name == "lock" {
                        if !args.is_empty() {
                            return Err(self.rt(span, "lock takes no arguments"));
                        }
                        // A self-deadlock (this context already holds the
                        // mutex) is a catchable runtime error, not a hang;
                        // wall-clock expiry while parked is fatal (SEC-V2).
                        let v = m.lock().map_err(|e| self.native_err(span, e))?;
                        let mut guards = self.guards.lock().unwrap();
                        guards.push(crate::sched::MutexGuardToken::new(m.clone()));
                        self.guards_len.store(guards.len(), Ordering::Relaxed);
                        return Ok(v);
                    }
                    if name == "unlock" {
                        if !args.is_empty() {
                            return Err(self.rt(span, "unlock takes no arguments"));
                        }
                        m.unlock();
                        // The mutex was released explicitly: disarm this
                        // scope's token so the block-exit release does not
                        // unlock it a second time (which could free a lock
                        // another task now legitimately holds).
                        let mut guards = self.guards.lock().unwrap();
                        for g in guards.iter_mut() {
                            if let Some(held) = g.mutex() {
                                if std::sync::Arc::ptr_eq(held, m) {
                                    g.disarm();
                                }
                            }
                        }
                        return Ok(Value::Null);
                    }
                }
                if let Value::RwLockVal(rw) = &obj {
                    match name.as_str() {
                        "read_lock" => {
                            if !args.is_empty() {
                                return Err(self.rt(span, "read_lock takes no arguments"));
                            }
                            let v = rw.read_lock().map_err(|e| self.native_err(span, e))?;
                            let mut guards = self.guards.lock().unwrap();
                            guards.push(crate::sched::MutexGuardToken::new_rw_read(rw.clone()));
                            self.guards_len.store(guards.len(), Ordering::Relaxed);
                            return Ok(v);
                        }
                        "try_read_lock" => {
                            if !args.is_empty() {
                                return Err(self.rt(span, "try_read_lock takes no arguments"));
                            }
                            let ok = rw.try_read_lock();
                            if ok {
                                let mut guards = self.guards.lock().unwrap();
                                guards.push(crate::sched::MutexGuardToken::new_rw_read(rw.clone()));
                                self.guards_len.store(guards.len(), Ordering::Relaxed);
                            }
                            return Ok(Value::Bool(ok));
                        }
                        "read_unlock" => {
                            if !args.is_empty() {
                                return Err(self.rt(span, "read_unlock takes no arguments"));
                            }
                            rw.read_unlock().map_err(|e| self.native_err(span, e))?;
                            let mut guards = self.guards.lock().unwrap();
                            for g in guards.iter_mut().rev() {
                                if let Some(held) = g.rw_read() {
                                    if std::sync::Arc::ptr_eq(held, rw) {
                                        g.disarm();
                                        break;
                                    }
                                }
                            }
                            return Ok(Value::Null);
                        }
                        "write_lock" => {
                            if !args.is_empty() {
                                return Err(self.rt(span, "write_lock takes no arguments"));
                            }
                            let v = rw.write_lock().map_err(|e| self.native_err(span, e))?;
                            let mut guards = self.guards.lock().unwrap();
                            guards.push(crate::sched::MutexGuardToken::new_rw_write(rw.clone()));
                            self.guards_len.store(guards.len(), Ordering::Relaxed);
                            return Ok(v);
                        }
                        "try_write_lock" => {
                            if !args.is_empty() {
                                return Err(self.rt(span, "try_write_lock takes no arguments"));
                            }
                            let ok = rw.try_write_lock();
                            if ok {
                                let mut guards = self.guards.lock().unwrap();
                                guards
                                    .push(crate::sched::MutexGuardToken::new_rw_write(rw.clone()));
                                self.guards_len.store(guards.len(), Ordering::Relaxed);
                            }
                            return Ok(Value::Bool(ok));
                        }
                        "write_unlock" => {
                            if !args.is_empty() {
                                return Err(self.rt(span, "write_unlock takes no arguments"));
                            }
                            rw.write_unlock().map_err(|e| self.native_err(span, e))?;
                            let mut guards = self.guards.lock().unwrap();
                            for g in guards.iter_mut().rev() {
                                if let Some(held) = g.rw_write() {
                                    if std::sync::Arc::ptr_eq(held, rw) {
                                        g.disarm();
                                        break;
                                    }
                                }
                            }
                            return Ok(Value::Null);
                        }
                        _ => {}
                    }
                }
                if let Value::Instance(inst) = &obj {
                    let mut vals = Vec::with_capacity(args.len());
                    for a in args {
                        vals.push(self.eval(a, env)?);
                    }
                    return self.call_instance_method(inst, name, vals, span);
                }
                if let Value::Class(class) = &obj {
                    let mut vals = Vec::with_capacity(args.len());
                    for a in args {
                        vals.push(self.eval(a, env)?);
                    }
                    return self.call_class_method(class, obj.clone(), name, vals, span);
                }
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval(a, env)?);
                }
                let mut host = InterpCallbackHost {
                    interp: self,
                    span: span.clone(),
                };
                match collections::call_method_host(&mut host, &obj, name, vals) {
                    Ok(v) => Ok(v),
                    Err(msg) => {
                        let thrown = crate::sched::take_error_thrown();
                        if let Some(wc) = &self.wall_clock {
                            if wc.exceeded() {
                                return Err(self.fatal(span, wc.message()));
                            }
                        }
                        if msg == "execution budget exhausted"
                            && self.budget.as_ref().is_some_and(|b| b.exhausted())
                        {
                            return Err(self.fatal(span, msg));
                        }
                        // Callbacks and `task.join()` stash the user-thrown
                        // value behind their String error; rebind it here so
                        // `catch` sees the original value (audit A-9).
                        let mut d = Diagnostic::at(Phase::Runtime, span.clone(), msg)
                            .with_trace(self.trace_frames(span));
                        if let Some(v) = thrown {
                            d.thrown = Some(v);
                        }
                        Err(Flow::Error(Box::new(d)))
                    }
                }
            }
            Expr::Index {
                object,
                index,
                span,
            } => {
                let obj = self.eval(object, env)?;
                let idx = self.eval(index, env)?;
                self.index_get(&obj, &idx, span)
            }
            Expr::Field { object, name, span } => {
                let obj = self.eval(object, env)?;
                self.field_get(&obj, name, span)
            }
            // A bare `super` is not a value (the checker rejects it); the
            // lowering turns every legal use into a `SuperCall`.
            // `super(...)` / `super.m(...)`: the parent class's constructor or
            // method, called on the current instance. The work lives in a
            // `#[inline(never)]` helper: inlining it into `eval` would grow
            // every expression frame, and the interpreter recurses once per
            // call level — the recursion stack budget is per-frame cost.
            Expr::SuperCall {
                parent,
                method,
                args,
                span,
            } => self.eval_super_call(parent, method, args, env, span),
            // A bare `super` is not a value (the checker rejects it); the
            // lowering turns every legal use into a `SuperCall`.
            Expr::Super { span } => Err(self.rt(
                span,
                "super must be called: write super(...) or super.method(...)",
            )),
            Expr::New {
                class, args, span, ..
            } => {
                let c = match environment::get(env, class) {
                    Some(Value::Class(c)) => c,
                    Some(_) => return Err(self.rt(span, format!("'{}' is not a class", class))),
                    None => return Err(self.rt(span, format!("unknown class '{}'", class))),
                };
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval(a, env)?);
                }
                self.new_instance(&c, vals, span)
            }
            Expr::Spawn { callable, span } => {
                let f = self.eval(callable, env)?;
                let fd = match f {
                    Value::Function(fd) => fd,
                    other => {
                        return Err(self.rt(
                            span,
                            format!(
                                "spawn expects a function, found {}",
                                crate::value::type_name(&other)
                            ),
                        ))
                    }
                };
                let globals = self.globals.clone();
                let sched = self.sched.clone();
                let modules = self.modules.clone();
                let file = self.file.clone();
                let module_dirs = self.module_dirs.clone();
                let budget = self.budget.clone();
                let wall_clock = self.wall_clock.clone();
                let mem_limit = self.mem_limit.clone();
                let max_depth = self.max_call_depth;
                let extra_natives = self.extra_natives.clone();
                let span2 = span.clone();
                let handle = self.sched.spawn_job(Box::new(move || {
                    let mut interp = Interp::shared(globals, sched, modules, file, module_dirs);
                    interp.extra_natives = extra_natives;
                    // The task draws from the same allowance as its spawner.
                    interp.set_budget(budget);
                    interp.set_wall_clock(wall_clock);
                    interp.set_mem_limit(mem_limit);
                    interp.max_call_depth = max_depth;
                    let _inv_guard = crate::stdlib::eventloop::push_invoker(interp.make_invoker());
                    let _inv_guard = crate::stdlib::eventloop::push_invoker(interp.make_invoker());
                    // A panic in the task releases the task's mutexes (see
                    // `GuardSweep`).
                    let _guard_sweep = GuardSweep {
                        interp: &interp,
                        mark: 0,
                    };
                    // Surface the user-thrown value across the task boundary
                    // so `join`/`await` rethrow is structural: `catch` on the
                    // joining side rebinds the original value, not its display
                    // string (audit A-9).
                    match interp.call_function(&fd, Vec::new(), &span2) {
                        Ok(v) => crate::sched::TaskOutcome {
                            result: Ok(v),
                            thrown: None,
                        },
                        Err(Flow::Error(d)) => crate::sched::TaskOutcome {
                            thrown: d.thrown.clone(),
                            result: Err(match &d.thrown {
                                Some(v) => crate::value::display_value(v),
                                None => d.message.clone(),
                            }),
                        },
                        // A fatal error stops the task with its message; the
                        // shared budget stays exhausted, so the task's joiner
                        // fails at its next charge site too.
                        Err(Flow::Fatal(d)) => crate::sched::TaskOutcome {
                            result: Err(d.message.clone()),
                            thrown: None,
                        },
                        Err(_) => crate::sched::TaskOutcome {
                            result: Err("invalid control flow in task".to_string()),
                            thrown: None,
                        },
                    }
                }));
                Ok(Value::Task(handle))
            }
            Expr::Await(inner, span) => {
                let v = self.eval(inner, env)?;
                match v {
                    Value::Task(t) => match t.join() {
                        Ok(v) => Ok(v),
                        Err(msg) => {
                            if let Some(wc) = &self.wall_clock {
                                if wc.exceeded() {
                                    return Err(self.fatal(span, wc.message()));
                                }
                            }
                            if msg == "execution budget exhausted"
                                && self.budget.as_ref().is_some_and(|b| b.exhausted())
                            {
                                return Err(self.fatal(span, msg));
                            }
                            // A task that threw a user value rethrows it
                            // structurally so `catch` rebinds the original
                            // value, not a string (audit A-9).
                            let mut d = Diagnostic::at(
                                Phase::Runtime,
                                span.clone(),
                                format!("task failed: {}", msg),
                            )
                            .with_trace(self.trace_frames(span));
                            if let Some(v) = t.thrown_value() {
                                d.thrown = Some(v);
                            }
                            Err(Flow::Error(Box::new(d)))
                        }
                    },
                    Value::Channel(c) => {
                        let val = c.recv();
                        if let Some(flow) = self.check_limits(span) {
                            return Err(flow);
                        }
                        Ok(val)
                    }
                    other => Err(self.rt(
                        span,
                        format!(
                            "await expects a task or a channel, found {}",
                            crate::value::type_name(&other)
                        ),
                    )),
                }
            }
            Expr::Try { span, .. } => Err(self.rt(span, "try expression was not lowered")),
        }
    }

    fn compound(&self, op: AssignOp, old: Value, new: Value, span: &Span) -> Result<Value, Flow> {
        let (bin, in_place) = match op {
            AssignOp::Assign => return Ok(new),
            AssignOp::AddAssign => (BinOp::Add, "__iadd__"),
            AssignOp::SubAssign => (BinOp::Sub, "__isub__"),
            AssignOp::MulAssign => (BinOp::Mul, "__imul__"),
            AssignOp::DivAssign => (BinOp::Div, "__idiv__"),
            AssignOp::ModAssign => (BinOp::Mod, "__imod__"),
        };
        if let Some(res) = self.operator_call(&old, &new, in_place, span) {
            return res;
        }
        self.eval_binary(bin, old, new, span)
    }

    pub fn eval_binary(&self, op: BinOp, l: Value, r: Value, span: &Span) -> Result<Value, Flow> {
        use Value::*;
        match op {
            BinOp::Add => match (&l, &r) {
                (Int(a), Int(b)) => Ok(Int(
                    crate::value::checked_int("+", *a, *b).map_err(|e| self.rt(span, e))?
                )),
                (Int(a), Float(b)) => Ok(Float(*a as f64 + b)),
                (Float(a), Int(b)) => Ok(Float(a + *b as f64)),
                (Float(a), Float(b)) => Ok(Float(a + b)),
                (Str(a), Str(b)) => Ok(Str(crate::budget::concat_strings_checked(a, b)
                    .map_err(|e| self.rt(span, e))?
                    .into())),
                _ => match self
                    .operator_call(&l, &r, "__add__", span)
                    .or_else(|| self.operator_call(&r, &l, "__radd__", span))
                {
                    Some(res) => res,
                    None => Err(self.rt(
                        span,
                        format!(
                            "cannot add {} and {}",
                            crate::value::type_name(&l),
                            crate::value::type_name(&r)
                        ),
                    )),
                },
            },
            BinOp::Sub => match (&l, &r) {
                (Int(a), Int(b)) => Ok(Int(
                    crate::value::checked_int("-", *a, *b).map_err(|e| self.rt(span, e))?
                )),
                (Int(a), Float(b)) => Ok(Float(*a as f64 - b)),
                (Float(a), Int(b)) => Ok(Float(a - *b as f64)),
                (Float(a), Float(b)) => Ok(Float(a - b)),
                _ => match self
                    .operator_call(&l, &r, "__sub__", span)
                    .or_else(|| self.operator_call(&r, &l, "__rsub__", span))
                {
                    Some(res) => res,
                    None => Err(self.rt(
                        span,
                        format!(
                            "cannot subtract {} from {}",
                            crate::value::type_name(&r),
                            crate::value::type_name(&l)
                        ),
                    )),
                },
            },
            BinOp::Mul => match (&l, &r) {
                (Int(a), Int(b)) => Ok(Int(
                    crate::value::checked_int("*", *a, *b).map_err(|e| self.rt(span, e))?
                )),
                (Int(a), Float(b)) => Ok(Float(*a as f64 * b)),
                (Float(a), Int(b)) => Ok(Float(a * *b as f64)),
                (Float(a), Float(b)) => Ok(Float(a * b)),
                _ => match self
                    .operator_call(&l, &r, "__mul__", span)
                    .or_else(|| self.operator_call(&r, &l, "__rmul__", span))
                {
                    Some(res) => res,
                    None => Err(self.rt(
                        span,
                        format!(
                            "cannot multiply {} and {}",
                            crate::value::type_name(&l),
                            crate::value::type_name(&r)
                        ),
                    )),
                },
            },
            BinOp::Div => match (&l, &r) {
                (Int(a), Int(b)) => Ok(Int(
                    crate::value::checked_int_div(*a, *b).map_err(|e| self.rt(span, e))?
                )),
                (Int(a), Float(b)) => Ok(Float(*a as f64 / b)),
                (Float(a), Int(b)) => Ok(Float(a / *b as f64)),
                (Float(a), Float(b)) => Ok(Float(a / b)),
                _ => match self
                    .operator_call(&l, &r, "__div__", span)
                    .or_else(|| self.operator_call(&r, &l, "__rdiv__", span))
                {
                    Some(res) => res,
                    None => Err(self.rt(
                        span,
                        format!(
                            "cannot divide {} by {}",
                            crate::value::type_name(&l),
                            crate::value::type_name(&r)
                        ),
                    )),
                },
            },
            BinOp::Mod => match (&l, &r) {
                (Int(a), Int(b)) => Ok(Int(
                    crate::value::checked_int_mod(*a, *b).map_err(|e| self.rt(span, e))?
                )),
                (Int(a), Float(b)) => Ok(Float(*a as f64 % b)),
                (Float(a), Int(b)) => Ok(Float(a % *b as f64)),
                (Float(a), Float(b)) => Ok(Float(a % b)),
                _ => match self
                    .operator_call(&l, &r, "__mod__", span)
                    .or_else(|| self.operator_call(&r, &l, "__rmod__", span))
                {
                    Some(res) => res,
                    None => Err(self.rt(
                        span,
                        format!(
                            "cannot take {} mod {}",
                            crate::value::type_name(&l),
                            crate::value::type_name(&r)
                        ),
                    )),
                },
            },
            BinOp::Eq => {
                if let Some(res) = self
                    .operator_call(&l, &r, "__eq__", span)
                    .or_else(|| self.operator_call(&r, &l, "__eq__", span))
                {
                    return res;
                }
                Ok(Bool(crate::value::values_equal(&l, &r)))
            }
            BinOp::Ne => {
                if let Some(res) = self
                    .operator_call(&l, &r, "__ne__", span)
                    .or_else(|| self.operator_call(&r, &l, "__ne__", span))
                {
                    return res;
                }
                if let Some(res) = self
                    .operator_call(&l, &r, "__eq__", span)
                    .or_else(|| self.operator_call(&r, &l, "__eq__", span))
                {
                    return res.map(|v| Bool(!crate::value::truthy(&v)));
                }
                Ok(Bool(!crate::value::values_equal(&l, &r)))
            }
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let is_numeric_float = matches!(
                    (&l, &r),
                    (Float(_), Float(_)) | (Int(_), Float(_)) | (Float(_), Int(_))
                );
                let ord = match (&l, &r) {
                    (Int(_), Int(_))
                    | (Int(_), Float(_))
                    | (Float(_), Int(_))
                    | (Float(_), Float(_)) => crate::value::cmp_numeric(&l, &r),
                    (Str(a), Str(b)) => Some(a.cmp(b)),
                    _ => None,
                };
                match ord {
                    Some(o) => {
                        let res = match op {
                            BinOp::Lt => o.is_lt(),
                            BinOp::Le => o.is_le(),
                            BinOp::Gt => o.is_gt(),
                            _ => o.is_ge(),
                        };
                        Ok(Bool(res))
                    }
                    None if is_numeric_float => Ok(Bool(false)),
                    None => {
                        let (fwd, rev) = match op {
                            BinOp::Lt => ("__lt__", "__gt__"),
                            BinOp::Le => ("__le__", "__ge__"),
                            BinOp::Gt => ("__gt__", "__lt__"),
                            _ => ("__ge__", "__le__"),
                        };
                        if let Some(res) = self
                            .operator_call(&l, &r, fwd, span)
                            .or_else(|| self.operator_call(&r, &l, rev, span))
                        {
                            return res;
                        }
                        Err(self.rt(
                            span,
                            format!(
                                "cannot compare {} and {}",
                                crate::value::type_name(&l),
                                crate::value::type_name(&r)
                            ),
                        ))
                    }
                }
            }
        }
    }

    fn index_get(&self, obj: &Value, idx: &Value, span: &Span) -> Result<Value, Flow> {
        if let Value::Instance(inst) = obj {
            let has = {
                let ib = inst.lock().unwrap();
                Self::find_method(&ib.class, "__getitem__").is_some()
            };
            if has {
                return self.call_instance_method(inst, "__getitem__", vec![idx.clone()], span);
            }
        }
        collections::index_get(obj, idx).map_err(|msg| self.rt(span, msg))
    }

    fn index_set(&self, obj: &Value, idx: &Value, v: Value, span: &Span) -> Result<(), Flow> {
        if let Value::Instance(inst) = obj {
            let has = {
                let ib = inst.lock().unwrap();
                Self::find_method(&ib.class, "__setitem__").is_some()
            };
            if has {
                let _ =
                    self.call_instance_method(inst, "__setitem__", vec![idx.clone(), v], span)?;
                return Ok(());
            }
        }
        collections::index_set(obj, idx, v).map_err(|msg| self.rt(span, msg))
    }

    fn field_get(&self, obj: &Value, name: &str, span: &Span) -> Result<Value, Flow> {
        match obj {
            Value::Instance(inst) => {
                let ib = inst.lock().unwrap();
                match ib.class.slot_index.get(name) {
                    Some(&slot) => Ok(ib.slots[slot].clone()),
                    None => Err(self.rt(
                        span,
                        format!("instance of {} has no field '{}'", ib.class.name, name),
                    )),
                }
            }
            Value::Map(m) => {
                let guard = m.lock().unwrap();
                match guard.get_str(name) {
                    Some(v) => Ok(v.clone()),
                    None => {
                        Err(self.rt(span, crate::value::collections::missing_map_key_str(name)))
                    }
                }
            }
            other => Err(self.rt(span, crate::value::no_field_error(other, name))),
        }
    }

    fn field_set(&self, obj: &Value, name: &str, v: Value, span: &Span) -> Result<(), Flow> {
        match obj {
            Value::Instance(inst) => {
                let mut ib = inst.lock().unwrap();
                match ib.class.slot_index.get(name).copied() {
                    Some(slot) => {
                        ib.slots[slot] = v;
                        Ok(())
                    }
                    None => Err(self.rt(
                        span,
                        format!("instance of {} has no field '{}'", ib.class.name, name),
                    )),
                }
            }
            other => Err(self.rt(span, crate::value::no_field_error(other, name))),
        }
    }

    // --------------------------------------------------------------- calling

    /// Operator overloading: a value that carries a callable `__add__`
    /// (or `__sub__`/`__mul__`/`__div__`) field handles the operator.
    /// Maps (the stdlib numeric types) and class instances both qualify.
    /// `None` means "no overload": the caller reports its usual type error.
    fn operator_call(
        &self,
        l: &Value,
        r: &Value,
        method: &str,
        span: &Span,
    ) -> Option<Result<Value, Flow>> {
        match l {
            // A map carries the dunder as a value.
            Value::Map(_) => {
                let f = self.field_get(l, method, span).ok()?;
                if !matches!(
                    f,
                    Value::Function(_)
                        | Value::Native(_)
                        | Value::NativeClosure(_)
                        | Value::Class(_)
                ) {
                    return None;
                }
                Some(self.call_value(f, vec![l.clone(), r.clone()], span))
            }
            // A class instance carries it as a *method*, and `field_get` only
            // sees declared fields - so operator overloading on a class never
            // dispatched (the documented "a map or a class instance" was only
            // half true). Resolve the method through the class chain and call
            // it on the instance, exactly like `obj.op(x)`.
            Value::Instance(inst) => {
                let has = {
                    let ib = inst.lock().unwrap();
                    Self::find_method(&ib.class, method).is_some()
                };
                if !has {
                    return None;
                }
                Some(self.call_instance_method(inst, method, vec![r.clone()], span))
            }
            _ => None,
        }
    }

    /// Unary counterpart of [`Self::operator_call`]: `__neg__` receives just
    /// the receiver, not a right-hand operand.
    fn unary_operator_call(
        &self,
        v: &Value,
        method: &str,
        span: &Span,
    ) -> Option<Result<Value, Flow>> {
        match v {
            // A map carries the dunder as a value.
            Value::Map(_) => {
                let f = self.field_get(v, method, span).ok()?;
                if !matches!(
                    f,
                    Value::Function(_)
                        | Value::Native(_)
                        | Value::NativeClosure(_)
                        | Value::Class(_)
                ) {
                    return None;
                }
                Some(self.call_value(f, vec![v.clone()], span))
            }
            // A class instance carries it as a *method*, and `field_get` only
            // sees declared fields — the same defect the binary path above
            // documents. Resolve through the class chain and call it on the
            // instance, exactly like `obj.__neg__()` and the VM's
            // `try_unary_operator`.
            Value::Instance(inst) => {
                let has = {
                    let ib = inst.lock().unwrap();
                    Self::find_method(&ib.class, method).is_some()
                };
                if !has {
                    return None;
                }
                Some(self.call_instance_method(inst, method, Vec::new(), span))
            }
            _ => None,
        }
    }

    fn stringify_value(&self, v: &Value, span: &Span) -> Result<crate::value::ThinArcStr, Flow> {
        match v {
            Value::Int(i) => Ok(crate::stdlib::int_to_string_value(*i)),
            Value::Str(s) => Ok(s.clone()),
            Value::Instance(_) | Value::Map(_) => {
                if let Some(res) = self.unary_operator_call(v, "__str__", span) {
                    let val = res?;
                    match val {
                        Value::Str(s) => Ok(s),
                        other => Err(self.rt(
                            span,
                            format!(
                                "__str__ must return a string, got {}",
                                crate::value::type_name(&other)
                            ),
                        )),
                    }
                } else {
                    Ok(crate::value::display_value(v).into())
                }
            }
            other => Ok(crate::value::display_value(other).into()),
        }
    }

    pub fn call_value(&self, f: Value, args: Vec<Value>, span: &Span) -> Result<Value, Flow> {
        match f {
            Value::Function(fd) => self.call_function_arc(&fd, args, span),
            Value::Native(n) => {
                if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl())
                    && args.len() == 1
                {
                    let s = self.stringify_value(&args[0], span)?;
                    if let Some(flow) = self.check_limits(span) {
                        return Err(flow);
                    }
                    return Ok(Value::Str(s));
                }
                let args = if crate::stdlib::is_print_native(n.func)
                    && args
                        .iter()
                        .any(|a| matches!(a, Value::Instance(_) | Value::Map(_)))
                {
                    let mut out = Vec::with_capacity(args.len());
                    for a in args {
                        if matches!(a, Value::Instance(_) | Value::Map(_)) {
                            out.push(Value::Str(self.stringify_value(&a, span)?));
                        } else {
                            out.push(a);
                        }
                    }
                    out
                } else {
                    args
                };
                let ctx = crate::value::NativeCtx {
                    sched: self.sched.clone(),
                };
                let v = (n.func)(&ctx, args).map_err(|msg| self.native_err(span, msg))?;
                // A native may block (sleep, sockets, files) for a long time:
                // enforce the wall-clock deadline and the heap cap as soon as
                // it returns, mirroring the VM's post-call guard.
                if let Some(flow) = self.check_limits(span) {
                    return Err(flow);
                }
                Ok(v)
            }
            Value::NativeClosure(n) => {
                let ctx = crate::value::NativeCtx {
                    sched: self.sched.clone(),
                };
                let v = (n.func)(&ctx, args).map_err(|msg| self.native_err(span, msg))?;
                if let Some(flow) = self.check_limits(span) {
                    return Err(flow);
                }
                Ok(v)
            }
            Value::Class(cd) => self.new_instance(&cd, args, span),
            other => Err(self.rt(
                span,
                format!("{} is not callable", crate::value::type_name(&other)),
            )),
        }
    }

    pub(crate) fn call_function_arc(
        &self,
        fd: &Arc<FunctionData>,
        args: Vec<Value>,
        span: &Span,
    ) -> Result<Value, Flow> {
        let depth = self.depth.fetch_add(1, Ordering::Relaxed);
        if depth >= self.max_call_depth {
            self.depth.fetch_sub(1, Ordering::Relaxed);
            return Err(self.depth_error(span));
        }
        self.call_stack
            .lock()
            .unwrap()
            .push((TraceCallee::FuncArc(fd.clone()), span.clone()));
        let result = if let Some(rfn) = fast::get_or_resolve(fd) {
            self.exec_resolved_fn(fd, &rfn, args, span)
        } else {
            self.call_function_inner(fd, args, span)
        };
        self.call_stack.lock().unwrap().pop();
        self.depth.fetch_sub(1, Ordering::Relaxed);
        result
    }

    pub(crate) fn call_function_arc_1(
        &self,
        fd: &Arc<FunctionData>,
        arg0: Value,
        span: &Span,
    ) -> Result<Value, Flow> {
        let depth = self.depth.fetch_add(1, Ordering::Relaxed);
        if depth >= self.max_call_depth {
            self.depth.fetch_sub(1, Ordering::Relaxed);
            return Err(self.depth_error(span));
        }
        self.call_stack
            .lock()
            .unwrap()
            .push((TraceCallee::FuncArc(fd.clone()), span.clone()));
        let result = if let Some(rfn) = fast::get_or_resolve(fd) {
            self.exec_resolved_fn_1(fd, &rfn, arg0, span)
        } else {
            self.call_function_inner(fd, vec![arg0], span)
        };
        self.call_stack.lock().unwrap().pop();
        self.depth.fetch_sub(1, Ordering::Relaxed);
        result
    }

    pub fn call_function(
        &self,
        fd: &FunctionData,
        args: Vec<Value>,
        span: &Span,
    ) -> Result<Value, Flow> {
        let depth = self.depth.fetch_add(1, Ordering::Relaxed);
        if depth >= self.max_call_depth {
            self.depth.fetch_sub(1, Ordering::Relaxed);
            return Err(self.depth_error(span));
        }
        // Track the frame for error traces: (callee, call site).
        self.call_stack
            .lock()
            .unwrap()
            .push((TraceCallee::Func(fd.proto.name.clone()), span.clone()));
        let result = self.call_function_inner(fd, args, span);
        self.call_stack.lock().unwrap().pop();
        self.depth.fetch_sub(1, Ordering::Relaxed);
        result
    }

    /// Build an error trace from the current call stack, most recent frame
    /// first: the innermost function is shown at the error position, and every
    /// outer frame at the call site where it invoked the frame below it.
    /// Consecutive frames that name the same function at the same file:line
    /// are collapsed (same rule as the VM's `capture_trace`), so a deep
    /// self-recursion prints one frame per recursion site instead of one per
    /// level — the two engines then produce identical traces for identical
    /// programs.
    fn trace_frames(&self, err_span: &Span) -> Vec<crate::diagnostics::TraceFrame> {
        let stack = self.call_stack.lock().unwrap();
        let mut out: Vec<crate::diagnostics::TraceFrame> = Vec::new();
        let push = |out: &mut Vec<crate::diagnostics::TraceFrame>,
                    func: Option<String>,
                    span: Span| {
            if let Some(last) = out.last() {
                let same =
                    last.func == func && last.span.line == span.line && last.span.file == span.file;
                if same {
                    return;
                }
            }
            out.push(crate::diagnostics::TraceFrame { func, span });
        };
        if let Some((callee, _)) = stack.last() {
            push(&mut out, callee.to_name(), err_span.clone());
        } else if self.is_module {
            // LB-31: top-level throw during module initialization reports `<module init>`.
            push(
                &mut out,
                Some("<module init>".to_string()),
                err_span.clone(),
            );
        }
        for k in (0..stack.len()).rev() {
            // The frame below sits at the call site of the frame above.
            if let Some((_, call_site)) = stack.get(k + 1) {
                push(&mut out, stack[k].0.to_name(), call_site.clone());
            }
        }
        if self.is_module {
            if let Some((_, call_site)) = stack.first() {
                push(
                    &mut out,
                    Some("<module init>".to_string()),
                    call_site.clone(),
                );
            }
        }
        out
    }

    fn call_function_inner(
        &self,
        fd: &FunctionData,
        args: Vec<Value>,
        span: &Span,
    ) -> Result<Value, Flow> {
        if args.len() < fd.proto.min_arity() || args.len() > fd.proto.params.len() {
            let (min, max) = (fd.proto.min_arity(), fd.proto.params.len());
            let want = if min == max {
                format!("{} argument(s)", max)
            } else {
                format!("{} to {} argument(s)", min, max)
            };
            return Err(self.rt(
                span,
                format!(
                    "{} expects {}, got {}",
                    fd.proto.name.as_deref().unwrap_or("fn"),
                    want,
                    args.len()
                ),
            ));
        }
        let argc = args.len();
        let mut vars =
            FxHashMap::with_capacity_and_hasher(fd.proto.params.len(), Default::default());
        for (p, v) in fd.proto.params.iter().zip(args) {
            vars.insert(p.name.clone(), v);
        }
        // Fill omitted trailing parameters from their constant defaults. The
        // checker guarantees defaults are literals, so evaluation cannot touch
        // the environment.
        for p in fd.proto.params.iter().skip(argc) {
            if let Some(d) = &p.default {
                vars.insert(p.name.clone(), self.eval(d, &self.globals)?);
            }
        }
        let fenv = environment::child_with_vars(&fd.env, vars);
        let mark = self.guard_mark();
        let flow = self.exec_block(&fd.proto.body.stmts, &fenv);
        self.release_guards(mark);
        match flow {
            Flow::Value(v) => Ok(v),
            Flow::Return(v) => Ok(v),
            Flow::Break => Err(self.rt(span, "break outside a loop")),
            Flow::Continue => Err(self.rt(span, "continue outside a loop")),
            Flow::Error(d) => Err(Flow::Error(d)),
            Flow::Fatal(d) => Err(Flow::Fatal(d)),
        }
    }

    fn build_class(&self, decl: &ClassDecl, env: &Env) -> Arc<crate::value::ClassData> {
        let parent = decl.parent.as_ref().and_then(|p| {
            environment::get(env, p).and_then(|v| match v {
                Value::Class(c) => Some(c),
                _ => None,
            })
        });
        let mut methods = HashMap::new();
        for m in &decl.methods {
            if let Some(name) = &m.name {
                let fd = crate::value::new_function(m.clone(), env.clone());
                methods.insert(name.clone(), (m.vis, fd));
            }
        }
        let ctor = methods.get("new").map(|(_, f)| f.clone());
        crate::value::new_class(
            decl.name.clone(),
            parent,
            decl.interfaces.clone(),
            decl.fields
                .iter()
                .map(|f| (f.name.clone(), f.vis))
                .collect(),
            methods,
            ctor,
        )
    }

    /// O(1) lookup in the flattened MRO method table (`TR-1`).
    #[inline]
    fn find_method(class: &Arc<crate::value::ClassData>, name: &str) -> Option<Arc<FunctionData>> {
        class.flat_methods.get(name).map(|(_, fd)| fd.clone())
    }

    pub fn new_instance(
        &self,
        class: &Arc<crate::value::ClassData>,
        args: Vec<Value>,
        span: &Span,
    ) -> Result<Value, Flow> {
        let slots = vec![Value::Null; class.slot_names.len()];
        let instance = crate::value::new_ref(InstanceData {
            class: class.clone(),
            slots,
        });
        let obj = Value::Instance(instance.clone());
        // run the constructor (child first, then up the chain)
        let ctor = {
            let mut cur: Option<Arc<crate::value::ClassData>> = Some(class.clone());
            let mut found = None;
            while let Some(c) = cur {
                if let Some(fd) = &c.ctor {
                    found = Some(fd.clone());
                    break;
                }
                cur = c.parent.clone();
            }
            found
        };
        if let Some(ctor) = ctor {
            // Constructor parameters do not include self; self is bound here.
            if args.len() < ctor.proto.min_arity() || args.len() > ctor.proto.params.len() {
                let (min, max) = (ctor.proto.min_arity(), ctor.proto.params.len());
                let want = if min == max {
                    format!("{} argument(s)", max)
                } else {
                    format!("{} to {} argument(s)", min, max)
                };
                return Err(self.rt(
                    span,
                    format!("new {} expects {}, got {}", class.name, want, args.len()),
                ));
            }
            let depth = self.depth.fetch_add(1, Ordering::Relaxed);
            if depth >= self.max_call_depth {
                self.depth.fetch_sub(1, Ordering::Relaxed);
                return Err(self.depth_error(span));
            }
            self.call_stack
                .lock()
                .unwrap()
                .push((TraceCallee::Ctor(class.clone()), span.clone()));
            let mut vars = FxHashMap::with_capacity_and_hasher(
                ctor.proto.params.len() + 1,
                Default::default(),
            );
            vars.insert("self".to_string(), obj.clone());
            let argc = args.len();
            for (p, v) in ctor.proto.params.iter().zip(args) {
                vars.insert(p.name.clone(), v);
            }
            for p in ctor.proto.params.iter().skip(argc) {
                if let Some(d) = &p.default {
                    vars.insert(p.name.clone(), self.eval(d, &self.globals)?);
                }
            }
            let fenv = environment::child_with_vars(&ctor.env, vars);
            let mark = self.guard_mark();
            let flow = self.exec_block(&ctor.proto.body.stmts, &fenv);
            self.release_guards(mark);
            self.call_stack.lock().unwrap().pop();
            self.depth.fetch_sub(1, Ordering::Relaxed);
            match flow {
                Flow::Value(_) | Flow::Return(_) => {}
                Flow::Break => return Err(self.rt(span, "break outside a loop")),
                Flow::Continue => return Err(self.rt(span, "continue outside a loop")),
                Flow::Error(d) => return Err(Flow::Error(d)),
                Flow::Fatal(d) => return Err(Flow::Fatal(d)),
            }
        } else if !args.is_empty() {
            return Err(self.rt(
                span,
                format!(
                    "new {} expects 0 argument(s), got {}",
                    class.name,
                    args.len()
                ),
            ));
        }
        Ok(obj)
    }

    fn call_instance_method(
        &self,
        inst: &crate::value::Ref<InstanceData>,
        name: &str,
        args: Vec<Value>,
        span: &Span,
    ) -> Result<Value, Flow> {
        let class = { inst.lock().unwrap().class.clone() };
        self.call_class_method(&class, Value::Instance(inst.clone()), name, args, span)
    }

    /// Evaluate a resolved `super` call. Kept out of line (see the match arm).
    #[inline(never)]
    fn eval_super_call(
        &self,
        parent: &str,
        method: &Option<String>,
        args: &[Expr],
        env: &Env,
        span: &Span,
    ) -> Result<Value, Flow> {
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(self.eval(a, env)?);
        }
        self.call_super(parent, method.as_deref(), vals, env, span)
    }

    /// `super(...)` / `super.m(...)`.
    ///
    /// The receiver is the current instance (`self`); the target is the
    /// parent class resolved by the lowering. A constructor call runs the
    /// parent's constructor on the *same* instance (the instance already
    /// exists — it is being initialized), and a method call runs the parent's
    /// implementation with the same receiver.
    #[inline(never)]
    fn call_super(
        &self,
        parent: &str,
        method: Option<&str>,
        args: Vec<Value>,
        env: &environment::Env,
        span: &Span,
    ) -> Result<Value, Flow> {
        let recv = environment::get(env, "self");
        let inst = match recv {
            Some(Value::Instance(inst)) => inst,
            _ => return Err(self.rt(span, "super is only available inside a class method")),
        };
        if parent.is_empty() {
            return Err(self.rt(
                span,
                "super is not available: this class has no parent class",
            ));
        }
        // Resolve the parent in the *calling* scope first: a class defined in
        // an imported module lives in that module's globals, not in the
        // script's (which only receives the module's `public` names). Falling
        // back to `self.globals` keeps the script case working unchanged.
        let found =
            environment::get(env, parent).or_else(|| environment::get(&self.globals, parent));
        let class = match found {
            Some(Value::Class(c)) => c,
            Some(_) => return Err(self.rt(span, format!("'{}' is not a class", parent))),
            None => return Err(self.rt(span, format!("unknown class '{}'", parent))),
        };
        match method {
            Some(m) => self.call_class_method(&class, Value::Instance(inst), m, args, span),
            None => self.call_parent_constructor(&class, &inst, args, span),
        }
    }

    /// Run the parent class's constructor on the instance being initialized.
    fn call_parent_constructor(
        &self,
        class: &Arc<crate::value::ClassData>,
        inst: &crate::value::Ref<InstanceData>,
        args: Vec<Value>,
        span: &Span,
    ) -> Result<Value, Flow> {
        let mut cur = Some(class.clone());
        let mut found = None;
        while let Some(c) = cur {
            if let Some(ct) = &c.ctor {
                found = Some((c.name.clone(), ct.clone()));
                break;
            }
            cur = c.parent.clone();
        }
        let (ctor_class_name, ctor) = match found {
            Some(pair) => pair,
            None => return Err(self.rt(span, format!("class '{}' has no constructor", class.name))),
        };
        // Constructor parameters do not include self; self is bound here.
        if args.len() < ctor.proto.min_arity() || args.len() > ctor.proto.params.len() {
            let (min, max) = (ctor.proto.min_arity(), ctor.proto.params.len());
            let want = if min == max {
                format!("{} argument(s)", max)
            } else {
                format!("{} to {} argument(s)", min, max)
            };
            return Err(self.rt(
                span,
                format!(
                    "constructor {}::new expects {}, got {}",
                    ctor_class_name,
                    want,
                    args.len()
                ),
            ));
        }
        let depth = self.depth.fetch_add(1, Ordering::Relaxed);
        if depth >= self.max_call_depth {
            self.depth.fetch_sub(1, Ordering::Relaxed);
            return Err(self.depth_error(span));
        }
        self.call_stack
            .lock()
            .unwrap()
            .push((TraceCallee::Ctor(class.clone()), span.clone()));
        let mut vars =
            FxHashMap::with_capacity_and_hasher(ctor.proto.params.len() + 1, Default::default());
        vars.insert("self".to_string(), Value::Instance(inst.clone()));
        let argc = args.len();
        for (p, v) in ctor.proto.params.iter().zip(args) {
            vars.insert(p.name.clone(), v);
        }
        for p in ctor.proto.params.iter().skip(argc) {
            if let Some(d) = &p.default {
                vars.insert(p.name.clone(), self.eval(d, &self.globals)?);
            }
        }
        let fenv = environment::child_with_vars(&ctor.env, vars);
        let mark = self.guard_mark();
        let flow = self.exec_block(&ctor.proto.body.stmts, &fenv);
        self.release_guards(mark);
        self.call_stack.lock().unwrap().pop();
        self.depth.fetch_sub(1, Ordering::Relaxed);
        match flow {
            Flow::Value(_) | Flow::Return(_) => Ok(Value::Null),
            Flow::Break => Err(self.rt(span, "break outside a loop")),
            Flow::Continue => Err(self.rt(span, "continue outside a loop")),
            Flow::Error(d) => Err(Flow::Error(d)),
            Flow::Fatal(d) => Err(Flow::Fatal(d)),
        }
    }

    /// Call a method of `class` (searching its inheritance chain) on `recv`.
    fn call_class_method(
        &self,
        class: &Arc<crate::value::ClassData>,
        recv: Value,
        name: &str,
        args: Vec<Value>,
        span: &Span,
    ) -> Result<Value, Flow> {
        let fd = match Self::find_method(class, name) {
            Some(fd) => fd,
            None => {
                // LB-22: built-in runtime class identity method when not overridden.
                if name == "class_name" {
                    if !args.is_empty() {
                        return Err(self.rt(
                            span,
                            format!(
                                "method class_name expects 0 argument(s), got {}",
                                args.len()
                            ),
                        ));
                    }
                    return Ok(Value::Str(class.name.as_str().into()));
                }
                return Err(self.rt(
                    span,
                    format!("class {} has no method '{}'", class.name, name),
                ));
            }
        };
        if args.len() + 1 < fd.proto.min_arity() || args.len() + 1 > fd.proto.params.len() {
            let (min, max) = (fd.proto.min_arity(), fd.proto.params.len());
            let want = if min == max {
                format!("{} argument(s)", max - 1)
            } else {
                format!("{} to {} argument(s)", min - 1, max - 1)
            };
            return Err(self.rt(
                span,
                format!("method {} expects {}, got {}", name, want, args.len()),
            ));
        }
        let depth = self.depth.fetch_add(1, Ordering::Relaxed);
        if depth >= self.max_call_depth {
            self.depth.fetch_sub(1, Ordering::Relaxed);
            return Err(self.depth_error(span));
        }
        self.call_stack
            .lock()
            .unwrap()
            .push((TraceCallee::Method(class.clone(), fd.clone()), span.clone()));
        if let Some(rfn) = fast::get_or_resolve(&fd) {
            let result = if args.is_empty() {
                self.exec_resolved_fn_1(&fd, &rfn, recv, span)
            } else {
                self.exec_resolved_fn_with_self(&fd, &rfn, recv, args, span)
            };
            self.call_stack.lock().unwrap().pop();
            self.depth.fetch_sub(1, Ordering::Relaxed);
            return result;
        }
        let obj = recv;
        let mut vars =
            FxHashMap::with_capacity_and_hasher(fd.proto.params.len(), Default::default());
        vars.insert("self".to_string(), obj);
        let argc = args.len();
        for (p, v) in fd.proto.params.iter().skip(1).zip(args) {
            vars.insert(p.name.clone(), v);
        }
        for p in fd.proto.params.iter().skip(1 + argc) {
            if let Some(d) = &p.default {
                vars.insert(p.name.clone(), self.eval(d, &self.globals)?);
            }
        }
        let fenv = environment::child_with_vars(&fd.env, vars);
        let mark = self.guard_mark();
        let flow = self.exec_block(&fd.proto.body.stmts, &fenv);
        self.release_guards(mark);
        self.call_stack.lock().unwrap().pop();
        self.depth.fetch_sub(1, Ordering::Relaxed);
        match flow {
            Flow::Value(v) | Flow::Return(v) => Ok(v),
            Flow::Break => Err(self.rt(span, "break outside a loop")),
            Flow::Continue => Err(self.rt(span, "continue outside a loop")),
            Flow::Error(d) => Err(Flow::Error(d)),
            Flow::Fatal(d) => Err(Flow::Fatal(d)),
        }
    }
}

fn find_aot_intrinsic_in_program(program: &Program) -> Option<&'static str> {
    fn check_block(b: &Block) -> Option<&'static str> {
        b.stmts.iter().find_map(check_stmt)
    }
    fn check_stmt(s: &Stmt) -> Option<&'static str> {
        match s {
            Stmt::Expr(e) => check_expr(e),
            Stmt::Let { value: Some(e), .. } => check_expr(e),
            Stmt::Return { value: Some(e), .. } => check_expr(e),
            Stmt::If {
                cond, then, els, ..
            } => check_expr(cond)
                .or_else(|| check_block(then))
                .or_else(|| els.as_deref().and_then(check_block)),
            Stmt::While { cond, body, .. } => check_expr(cond).or_else(|| check_block(body)),
            Stmt::ForIn { iter, body, .. } => check_expr(iter).or_else(|| check_block(body)),
            Stmt::Block(b) => check_block(b),
            Stmt::Fn(f) => check_block(&f.body),
            Stmt::Class(c) => c.methods.iter().find_map(|m| check_block(&m.body)),
            Stmt::Try {
                body,
                catch,
                finally,
                ..
            } => check_block(body)
                .or_else(|| catch.as_ref().and_then(|c| check_block(&c.body)))
                .or_else(|| finally.as_deref().and_then(check_block)),
            _ => None,
        }
    }
    fn check_expr(e: &Expr) -> Option<&'static str> {
        match e {
            Expr::Call { callee, args, .. } => {
                if let Expr::Ident(name, _) = &**callee {
                    match name.as_str() {
                        "ffi_callback" => return Some("ffi_callback"),
                        "dl_open" => return Some("dl_open"),
                        "dl_sym" => return Some("dl_sym"),
                        "dl_close" => return Some("dl_close"),
                        "dl_call" => return Some("dl_call"),
                        _ => {}
                    }
                }
                check_expr(callee).or_else(|| args.iter().find_map(check_expr))
            }
            Expr::Binary { l, r, .. } => check_expr(l).or_else(|| check_expr(r)),
            Expr::Unary { expr, .. } => check_expr(expr),
            Expr::Assign { target, value, .. } => check_expr(target).or_else(|| check_expr(value)),
            Expr::List(xs, _) => xs.iter().find_map(check_expr),
            Expr::Fn(f) => check_block(&f.body),
            _ => None,
        }
    }
    program.stmts.iter().find_map(check_stmt)
}
