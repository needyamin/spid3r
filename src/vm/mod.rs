//! The Spid3r bytecode virtual machine.
//!
//! A register-free stack machine: each `CallFrame` owns a `slots` vector that
//! doubles as its operand stack and its locals (clox style). Calls push a new
//! frame and `continue` the main loop; `OpReturn` pops the frame. Closures are
//! `Arc<VmFunc>` carrying `UpvalueCell`s so they remain `Send` and correct
//! across spawned tasks. All value operations (construct, method dispatch,
//! indexing, length, iteration, equality, display) are delegated to the shared
//! `value::collections` layer, keeping the VM semantically identical to the
//! tree-walk interpreter.

pub mod bytecode;
mod compiler;
mod coverage;
pub mod dap;
mod debug;
pub mod decode;
pub mod jit;
#[cfg(all(feature = "jit-x86", target_arch = "x86_64"))]
pub mod jit_x86_64;
mod opt;
pub mod prof_export;

pub use debug::{DebugState, StepMode, DEBUG_QUIT};
pub use jit::{JitConfig, JitMode};
pub use opt::{last_opt_stats, optimize_script, OptStats};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::ast::{BinOp, Program, UnOp};
use crate::diagnostics::{Diagnostic, Phase, Span};
use crate::modules::ModuleCache;
use crate::parser;
use crate::sched::Scheduler;
use crate::semantic;
use crate::value::collections;
use crate::value::{
    gc, new_ref, truthy, type_name, values_equal, NativeCtx, NativeFn, UpvalueCell, Value, VmClass,
    VmFunc, VmInstanceData,
};
use crate::vm::bytecode::*;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use crate::vm::compiler::compile_program_from_source;
pub use crate::vm::compiler::{compile_program, compile_program_unoptimized};

/// Modules embedded by the compiler (keyed by import literal) so `exec` can run a
/// `.matrixc` without re-reading source: the compiled script function plus the
/// list of its exported public names.
type EmbeddedModules = Arc<Mutex<HashMap<String, (Arc<VmFunc>, Vec<String>)>>>;

/// The function-pointer half of [`NativeFn`], named so `define_natives` can take
/// a slice of them without tripping `clippy::type_complexity`.
pub type NativeImpl = fn(&NativeCtx, Vec<Value>) -> Result<Value, String>;

/// Maximum Spid3r call depth before the VM reports a stack overflow.
pub const MAX_CALL_DEPTH: usize = 1_000;

/// A runtime error. `thrown` carries the user value for `throw`; `trace` is
/// the runtime call stack captured when the error surfaces (see
/// `capture_trace`).
#[derive(Clone, Debug)]
struct VmError {
    thrown: Option<Value>,
    message: String,
    span: Span,
    trace: Vec<crate::diagnostics::TraceFrame>,
    /// A fatal error is never catchable: `unwind` skips every handler.
    /// Currently only execution-budget exhaustion sets it.
    fatal: bool,
}

impl VmError {
    fn to_diag(&self) -> Diagnostic {
        Diagnostic {
            // A `VmError` is only ever raised while *executing* (compile-time
            // failures return a `Diagnostic` directly), so it is a runtime error
            // and must read `error[runtime]` — the same as the tree interpreter.
            // `Phase::Vm` stays reserved for malformed bytecode (validator /
            // deserialize). Before this, the same program reported a different
            // phase depending on `--engine`; tests/engine_matrix.rs caught it.
            phase: Phase::Runtime,
            severity: crate::diagnostics::Severity::Error,
            lint: crate::diagnostics::Lint::None,
            message: self.message.clone(),
            span: Some(self.span.clone()),
            thrown: self.thrown.clone(),
            trace: self.trace.clone(),
            extras: None,
        }
    }

    /// The string a spawned task's error carries across the task boundary:
    /// the user-thrown value when there is one (so `join`/`await` rethrow
    /// surfaces `boom`, not a generic "uncaught throw"), else the message.
    fn task_error_string(&self) -> String {
        match &self.thrown {
            Some(v) => crate::value::display_value(v),
            None => self.message.clone(),
        }
    }
}

/// Where a `try` handler currently is in its lifecycle.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HandlerPhase {
    Try,
    Catch,
    Finally,
}

struct Handler {
    has_catch: bool,
    catch_slot: u8,
    catch_target: usize,
    finally_target: usize,
    stack_len: usize,
    frame_depth: usize,
    phase: HandlerPhase,
    pending_return: Option<Value>,
    reraise: Option<VmError>,
}

/// How a frame names itself in a stack trace.
///
/// The qualified form (`Class::method`, `Class::new`) has to survive until a
/// trace is built, but building it eagerly means a heap `String` per method
/// call for a value that is almost never read. Holding the pieces costs two
/// `Arc` increments instead.
#[derive(Clone)]
enum FrameLabel {
    /// No qualified name: fall back to `func.name`.
    Fn,
    /// Top-level initialization of an imported module (`LB-31`).
    ModuleInit,
    Method {
        class: Arc<VmClass>,
        method: crate::value::ThinArcStr,
    },
    Ctor {
        class: Arc<VmClass>,
    },
}

impl FrameLabel {
    /// The trace label, or `None` to fall back to the function's own name.
    fn render(&self) -> Option<String> {
        match self {
            FrameLabel::Fn => None,
            FrameLabel::ModuleInit => Some("<module init>".to_string()),
            FrameLabel::Method { class, method } => Some(format!("{}::{}", class.name, method)),
            FrameLabel::Ctor { class } => Some(format!("{}::new", class.name)),
        }
    }
}

/// One function activation.
struct ForInGenState {
    slot: usize,
    marker_ptr: usize,
    gen: Value,
    is_iterator: bool,
    fetched_idx: Option<i64>,
    fetched_val: Value,
    done: bool,
}

struct CallFrame {
    func: Arc<VmFunc>,
    /// The globals this frame resolves names against: the defining module's
    /// map, not the caller's (see `VmFunc::globals`).
    globals: crate::value::Ref<HashMap<String, Value>>,
    /// Display name for stack traces, kept as pieces rather than a formatted
    /// String. Building `"Class::method"` eagerly cost a heap allocation and a
    /// `format!` on EVERY method call, for a label that is only read when a
    /// trace is built — i.e. on error. The pieces are two `Arc` clones
    /// (atomic increments, no allocation); `render()` formats on demand.
    label: FrameLabel,
    ip: usize,
    /// Byte offset of the instruction currently executing (or waiting on a
    /// call) in this frame, recorded before `ip` advances past its operands.
    inst_ip: usize,
    /// Fast-path return `pc` saved by `CallGlobal1` (`u32::MAX` when unset).
    ret_pc: u32,
    /// Cached `DecodedChunk` held while a callee runs from `CallGlobal1`.
    decoded: Option<Arc<decode::DecodedChunk>>,
    slot_base: usize,
    slot_len: usize,
    ret_stack_top: usize,
    /// Captured locals: slot index -> shared cell. Created lazily on first
    /// capture so reads/writes of that local stay in sync after the frame
    /// returns and across tasks.
    captured: Vec<Option<UpvalueCell>>,
    /// Per-activation cells for this function's OWN captured locals (indices
    /// `[0..func.own_upvalues]`). Fresh on every call so two activations of
    /// the same closure never share captured state (recursion, repeated
    /// calls); the enclosing-captured cells live on the `VmFunc` instance in
    /// `func.upvalues[own..]` and are shared intentionally.
    own_cells: Vec<UpvalueCell>,
    /// Mutexes locked in this frame (released on return, like `finally`).
    /// Each token unlocks its mutex when dropped, so a panic unwinding
    /// through the VM cannot leave a user mutex locked.
    guards: Vec<crate::sched::MutexGuardToken>,
    /// When `Some`, `OpReturn` from this frame pushes this value instead of
    /// the function's own return (used by class constructors).
    ctor_result: Option<Value>,
    /// Active lazy generator iterators in `for x in gen()` loops (`DX-1`).
    forin_gens: Vec<ForInGenState>,
}

/// The virtual machine.
pub struct Vm {
    globals: crate::value::Ref<HashMap<String, Value>>,
    /// Names bound as `public const` by imported modules: the VM-level
    /// counterpart of the tree's per-environment const sets. `SetGlobal`
    /// refuses to rebind these names. Source-compiled programs never emit
    /// such an assignment (the semantic pass rejects it at compile time),
    /// so the runtime check only fires for crafted bytecode.
    global_consts: Arc<Mutex<HashSet<String>>>,
    /// The constants **declared by this script** (top-level `const`). A
    /// module VM gets its own set, so the module can report exactly which of
    /// its exports are `public const` (the importer freezes those in the
    /// namespace).
    consts: Arc<Mutex<HashSet<String>>>,
    sched: Arc<Scheduler>,
    modules: Arc<Mutex<ModuleCache>>,
    file: Arc<str>,
    module_dirs: Vec<PathBuf>,
    /// Modules embedded by the compiler, keyed by the import literal, so that
    /// `exec` can run a `.matrixc` without re-reading any `.matrix` source.
    embedded: EmbeddedModules,
    frames: Vec<CallFrame>,
    handlers: Vec<Handler>,
    error: Option<VmError>,
    depth: usize,
    /// When non-zero, `run` returns as soon as the frame stack shrinks back to
    /// this depth (used by synchronous callback calls: `list.map(f)` pushes a
    /// frame for `f`, runs to this depth, and takes its return value).
    stop: usize,
    /// Active debugger session (`spid3r debug`); `None` in normal runs.
    debug: Option<DebugState>,
    /// N2.1 observer bitmask, kept in sync by the three install paths
    /// (`enable_debug`, `enable_profiling`, `enable_coverage`): bit 0 debug,
    /// bit 1 coverage, bit 2 prof. Zero means no observer is attached, which
    /// lets the dispatch prelude run its trimmed form; any observer restores
    /// the exact original per-instruction sequence (prof counts, coverage
    /// line hits, pause/step location are all unchanged).
    obs: u8,
    /// Line coverage (`spid3r run --coverage`); `None` in normal runs, so the
    /// hot loop pays one `Option` check per instruction when disabled.
    coverage: Option<coverage::Coverage>,
    /// Shared coverage sink across spawned tasks, event-loop callbacks, and
    /// dynamically imported module VMs (`BUG-001`). Each VM records into its
    /// own local `coverage` with zero per-instruction locking, then merges into
    /// this sink when finishing (and on `Drop` for child VMs).
    shared_coverage: Option<Arc<Mutex<coverage::Coverage>>>,
    /// Opcode profiler (`spid3r run --prof`); `None` in normal runs, so the
    /// hot loop pays a single well-predicted `Option` check per instruction.
    prof: Option<Profiler>,
    /// Monomorphic inline cache for `Invoke` on instances: a direct-mapped
    /// table indexed by (chunk address, instruction offset), storing the
    /// class identity and the resolved method.
    ///
    /// This used to be `HashMap<(usize, usize), InvokeCache>`. Two things
    /// were wrong with that on the hot path: every method call paid a
    /// SipHash of a two-word key, and keeping the table bounded meant a
    /// `len() > 4096` branch plus a wholesale `clear()` that threw away every
    /// other site's entry. A fixed-size direct-mapped table has neither: the
    /// index is a shift, an xor and a mask, and an insert simply overwrites
    /// the one slot it collides with, so memory is bounded by construction
    /// and no site can evict the whole cache.
    ///
    /// Correctness does not depend on the cache: an entry is used only when
    /// the stored (chunk_ptr, ip) matches the site AND the class identity
    /// matches, and the class check is a complete invalidation key because a
    /// `VmClass` is immutable once built (`methods` is a plain HashMap inside
    /// an `Arc`, with no `&mut` path). Redefining a class produces a new
    /// `Arc<VmClass>`, hence a new identity, hence a miss.
    invoke_cache: Vec<Option<InvokeCache>>,
    /// Lazily-allocated 4-entry polymorphic inline cache table for `DecodedOp::Invoke`
    /// (`VM-4`). Stays empty (`Vec::new()`) on cold scripts without instance method calls,
    /// and drops cleanly with the VM (zero GC cycles).
    invoke_pics: Vec<InvokePicSlot>,
    /// Direct-mapped monomorphic inline cache for `FieldGet` / `FieldGetSoft` /
    /// `FieldSet` on class instances (`Value::VInstance`): `(chunk_ptr, ip,
    /// class_ptr)` -> resolved field slot index. Eliminates the per-access
    /// `VmClass::slot_index` SipHash lookup on hot instance methods.
    instance_field_cache: Vec<Option<InstanceFieldCache>>,
    /// Direct-mapped monomorphic inline cache for `FieldGet` / `FieldGetSoft` on
    /// maps: `(chunk address, instruction offset)` → resolved entry index.
    /// Every hit is re-validated under the map lock (identity, name, generation
    /// and the key at the cached index) and the value is read fresh, so
    /// correctness never depends on the cache.
    map_cache: Vec<Option<MapFieldCache>>,
    /// Direct-mapped generation-guarded cache for `GetGlobal`: `(globals_ptr,
    /// chunk_ptr, const_idx, VM_GLOBAL_GEN)` → resolved `Value`. Bypasses the
    /// `globals` mutex lock and `HashMap` lookup while no global binding has
    /// changed.
    global_cache: Vec<Option<GlobalCacheEntry>>,
    /// Ring cache for `try_fused_prefix_string` (`prefix + string(i)`
    /// where `0 <= i < 64`), avoiding repeated formatting and `Arc<str>` heap
    /// allocation when keys cycle (e.g. `r % 64`).
    prefix_str_cache: Vec<Option<(crate::value::ThinArcStr, i64, crate::value::ThinArcStr, u64)>>,
    /// Cached `(globals_ptr, chunk_ptr, gidx, gen, is_string_native)` check for
    /// `try_fused_prefix_string`, `is_canonical_string_global`, and `CallGlobal1CmpConstJump`.
    prefix_global_cache: (usize, usize, u16, u64, bool),
    /// True for child VMs created via `Vm::with_shared` (uses compact inline cache sizes).
    is_child_vm: bool,
    /// 1-slot cache for non-escaping 1-upvalue closures (`make_closure`):
    /// `(fproto_ptr, globals_ptr, cell0_ptr, Arc<VmFunc>)`, reused only when
    /// `Arc::strong_count == 1` so identity comparisons (`f1 == f2`) on live
    /// closures remain 100% distinct.
    closure_cache: Option<(usize, usize, usize, Arc<VmFunc>)>,
    /// Master switch for the Phase 1 runtime superinstruction peeks. `true`
    /// by default; `spid3r run --engine vm --no-opt` sets it to `false` so
    /// `--no-opt` really disables every optimizer (compile-time pass AND
    /// runtime peeks). Inline caches are not peeks and stay enabled, exactly
    /// like `invoke_cache`.
    opt_enabled: bool,
    /// Tier-1 LLVM 23 ORC v2 LLJIT configuration (`Phase 3`, default `Off`).
    jit_config: jit::JitConfig,
    /// Set for one `run_loop` step after a JIT poll-limit deopt so Tier-0 advances
    /// past `orig_ip` without re-entering JIT at the exact same IP.
    jit_skip_next_entry: bool,
    /// VM creation timestamp and dynamic JIT work counter for cold-DLL vs. warm-LLVM
    /// adaptive tiering (`P3-3`).
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) vm_start: std::time::Instant,
    pub(super) jit_work_units: u64,
    /// Reusable deopt spill buffers for Tier-1 JIT calls (avoids zeroing 1 KiB per call).
    #[cfg(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    ))]
    jit_out_tags: [i64; jit::MAX_JIT_SLOTS],
    #[cfg(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    ))]
    jit_out_vals: [i64; jit::MAX_JIT_SLOTS],
    /// Recycled `CallFrame::slots` buffers to avoid malloc/free on every call.
    /// Contiguous value/operand stack shared across all active `CallFrame`s.
    /// Each frame owns `reg_stack[slot_base .. slot_base + slot_len]` (the
    /// active top frame owns `reg_stack[slot_base..]`).
    reg_stack: Vec<Value>,
    /// LIFO pool of recently popped leaf/recursive `CallFrame`s and their decoded chunks (cap 64).
    frame_pool: Vec<(CallFrame, Arc<decode::DecodedChunk>)>,
    /// Reusable local slots scratch buffer for zero-frame pure-leaf calls.
    leaf_slots: Vec<Value>,
    /// Execution budget (`Engine::budget` / `spid3r run --budget`, spelled
    /// `--max-steps` as an alias): charged in batches at the instruction
    /// poll. `None` costs one `Option` check per poll, not per instruction.
    budget: Option<crate::budget::Budget>,
    /// Wall-clock deadline (`runtime.wall_clock_limit_ms`); `None` = no
    /// deadline. Shared with spawned task VMs and module VMs so the whole
    /// run draws one deadline; expiry is fatal.
    wall_clock: Option<crate::budget::WallClock>,
    /// Heap cap (`runtime.memory_limit_mb`); `None` = unlimited. Exceeding
    /// it is a catchable runtime error.
    mem_limit: Option<crate::budget::MemLimit>,
    /// Configured call-depth limit (`spid3r run --max-call-depth`); the
    /// engine default until the flag tightens it.
    max_depth: usize,
    /// Lazily-flushed growable string buffer for consecutive `s = s + rhs`
    /// local appends: `(frame_index, slot_index, owned_buffer)`.
    pending_str: Option<(usize, usize, String)>,
    /// Active `StrAppendMark`..`StrAppendFinish` transaction for rollback safety:
    /// `(frame_index, slot_index, orig_len, stack_sentinel_pos)`.
    /// If flushed/unwound before `StrAppendFinish`, `slots[stack_sentinel_pos]`
    /// receives the intermediate string and `pending_str` rolls back to `orig_len`
    /// before updating `slots[slot_index]`.
    pending_str_tx: Option<(usize, usize, usize, usize)>,
    /// Reusable scratch buffer for `EvalStrTemplate` and `PrefixStrModSet`.
    scratch_str: String,
    /// Skip joining background tasks at the end of `run_compiled` (used by
    /// desktop GUI mode until the window loop tears down).
    defer_task_drain: bool,
    /// Extra host-registered natives (for example `gui_*`) propagated to child
    /// module VMs and spawned task VMs.
    extra_natives: Arc<Mutex<Vec<(&'static str, NativeImpl)>>>,
}

/// Global mutation generation counter for `Vm::global_cache` (Track 4 VM-4).
/// Bumped whenever any global binding is inserted or modified.
static VM_GLOBAL_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// True once any closure in the process has executed `OpCode::SetUpvalue`.
/// As long as this is `false`, a frame's `slots[s]` and `*captured[s]` are
/// guaranteed to hold the exact same value whenever `SetLocal` / fused writes
/// update both.
static UPVALUE_MUTATED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[inline]
fn bump_global_gen() {
    VM_GLOBAL_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

const GLOBAL_CACHE_SLOTS: usize = 256;
const CHILD_GLOBAL_CACHE_SLOTS: usize = 32;
const PREFIX_STR_CACHE_SLOTS: usize = 64;
const CHILD_PREFIX_STR_CACHE_SLOTS: usize = 16;

#[derive(Clone)]
struct GlobalCacheEntry {
    globals_ptr: usize,
    chunk_ptr: usize,
    const_idx: u16,
    gen: u64,
    val: Value,
    decoded: Option<Arc<decode::DecodedChunk>>,
}

#[derive(Clone, Copy)]
struct InstanceFieldCache {
    chunk_ptr: usize,
    ip: usize,
    class_ptr: usize,
    slot_idx: usize,
}

/// One inline-cache entry: the class the method was resolved on (by `Arc`
/// identity, so redefining a class invalidates the entry) and the method.
///
/// `_chunk` is a lifetime pin: it keeps the cached site's chunk alive for as
/// long as the entry exists, so the `(chunk address, ip)` key can never be
/// confused by a freed chunk whose address was reused by a different one.
#[derive(Clone)]
struct InvokeCache {
    _chunk: Arc<Chunk>,
    /// The full key, stored so a direct-mapped slot can be validated after a
    /// collision. `chunk_ptr` duplicates what `_chunk` pins, deliberately:
    /// the pin guarantees the address is still ours, the stored copy lets us
    /// compare it without dereferencing.
    chunk_ptr: usize,
    ip: usize,
    class: usize,
    class_arc: Arc<VmClass>,
    method_name: crate::value::ThinArcStr,
    func: Arc<VmFunc>,
}

const INVOKE_PIC_SLOTS: usize = 256;
const CHILD_INVOKE_PIC_SLOTS: usize = 32;

#[derive(Clone)]
struct InvokePicEntry {
    class_id: u64,
    class: Arc<VmClass>,
    method_name: crate::value::ThinArcStr,
    func: Arc<VmFunc>,
    decoded: Option<Arc<decode::DecodedChunk>>,
}

#[derive(Clone, Default)]
struct InvokePicSlot {
    chunk_ptr: usize,
    orig_ip: u32,
    len: u8,
    entries: [Option<InvokePicEntry>; decode::PIC_MAX_ENTRIES],
}

/// Slots in the direct-mapped invoke cache. Must be a power of two. 1024
/// entries of ~48 bytes is ~48 KB per VM; a real program has far fewer invoke
/// sites than that, and a collision only costs one re-resolution.
const INVOKE_CACHE_SLOTS: usize = 1024;
const CHILD_INVOKE_CACHE_SLOTS: usize = 32;

#[inline]
fn invoke_cache_index_masked(chunk_ptr: usize, ip: usize, len: usize) -> usize {
    // Arc allocations are at least 8-byte aligned, so the low bits of
    // `chunk_ptr` carry little information; shift them out and mix in the
    // instruction offset instead.
    ((chunk_ptr >> 4) ^ ip) & (len - 1)
}

/// One map-field inline-cache entry. `_chunk` is the same lifetime pin as
/// `InvokeCache`: it keeps the cached site's chunk alive so the
/// `(chunk address, ip)` key can never be confused with a freed chunk whose
/// address was reused. `map` is a strong `Arc` pin used for identity checks.
#[derive(Clone)]
struct MapFieldCache {
    _chunk: Arc<Chunk>,
    chunk_ptr: usize,
    ip: usize,
    /// Shared `MapShape::id` (`>= 1` for shaped maps, `0` for `General` fallback).
    shape_id: u64,
    /// Strong `Arc` identity pin used only when `shape_id == 0` (`General` fallback).
    map: Option<crate::value::Ref<collections::MapData>>,
    name: crate::value::ThinArcStr,
    generation: u64,
    /// `None` = the key was missing at fill time.
    /// For `shape_id != 0`, `index` is uniquely determined by `(shape_id, name)`.
    index: Option<usize>,
}

// ------------------------------------------------------------------ profiler

/// Opcode execution counts for `spid3r run --prof`. Indexed by the raw opcode
/// byte (the full byte range — `OpCode::from_u8` already rejected anything
#[derive(Clone, Default)]
struct ProfFuncStat {
    calls: u64,
    self_insts: u64,
    incl_insts: u64,
    self_ns: u128,
    active_depth: usize,
}

#[derive(Clone)]
struct ProfFrame {
    name: String,
    self_insts: u64,
    incl_insts: u64,
    self_ns: u128,
    enter_us: u64,
    #[cfg(not(target_arch = "wasm32"))]
    segment_start: std::time::Instant,
}

/// else before the counter sees it), so counting is one array increment.
struct Profiler {
    counts: [u64; 256],
    instructions: u64,
    funcs: HashMap<String, ProfFuncStat>,
    stack: Vec<ProfFrame>,
    folded: HashMap<String, (u64, u128)>,
    line_allocs: HashMap<(String, u32), u64>,
    trace_events: Vec<prof_export::ProfTraceEvent>,
    gc_start: crate::value::gc::GcStats,
    #[cfg(not(target_arch = "wasm32"))]
    run_start: std::time::Instant,
}

impl Default for Profiler {
    fn default() -> Self {
        Profiler {
            counts: [0u64; 256],
            instructions: 0,
            funcs: HashMap::new(),
            stack: Vec::new(),
            folded: HashMap::new(),
            line_allocs: HashMap::new(),
            trace_events: Vec::new(),
            gc_start: crate::value::gc::stats(),
            #[cfg(not(target_arch = "wasm32"))]
            run_start: std::time::Instant::now(),
        }
    }
}

impl Profiler {
    fn now_us(&self) -> u64 {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.run_start.elapsed().as_micros() as u64
        }
        #[cfg(target_arch = "wasm32")]
        {
            0
        }
    }

    fn enter_frame(&mut self, name: &str) {
        #[cfg(not(target_arch = "wasm32"))]
        let now = std::time::Instant::now();
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(caller) = self.stack.last_mut() {
            caller.self_ns += now
                .saturating_duration_since(caller.segment_start)
                .as_nanos();
        }
        let enter_us = self.now_us();
        let stat = self.funcs.entry(name.to_string()).or_default();
        stat.calls += 1;
        stat.active_depth += 1;
        self.stack.push(ProfFrame {
            name: name.to_string(),
            self_insts: 0,
            incl_insts: 0,
            self_ns: 0,
            enter_us,
            #[cfg(not(target_arch = "wasm32"))]
            segment_start: now,
        });
    }

    fn exit_frame(&mut self) {
        let Some(frame) = self.stack.pop() else {
            return;
        };
        #[cfg(not(target_arch = "wasm32"))]
        let now = std::time::Instant::now();
        #[cfg(not(target_arch = "wasm32"))]
        let frame_ns = frame.self_ns
            + now
                .saturating_duration_since(frame.segment_start)
                .as_nanos();
        #[cfg(target_arch = "wasm32")]
        let frame_ns = frame.self_ns;

        let mut key = String::new();
        for f in &self.stack {
            if !key.is_empty() {
                key.push(';');
            }
            key.push_str(&f.name);
        }
        if !key.is_empty() {
            key.push(';');
        }
        key.push_str(&frame.name);
        let entry = self.folded.entry(key).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(frame.self_insts);
        entry.1 = entry.1.saturating_add(frame_ns);

        if self.trace_events.len() < 100_000 {
            let end_us = self.now_us();
            let dur_us = end_us.saturating_sub(frame.enter_us);
            self.trace_events.push(prof_export::ProfTraceEvent {
                name: frame.name.clone(),
                cat: "vm",
                ts_us: frame.enter_us,
                dur_us,
                self_insts: frame.self_insts,
            });
        }

        if let Some(caller) = self.stack.last_mut() {
            caller.incl_insts += frame.incl_insts;
            #[cfg(not(target_arch = "wasm32"))]
            {
                caller.segment_start = now;
            }
        }
        if let Some(stat) = self.funcs.get_mut(&frame.name) {
            stat.self_insts += frame.self_insts;
            stat.self_ns += frame_ns;
            if stat.active_depth <= 1 {
                stat.incl_insts += frame.incl_insts;
            }
            stat.active_depth = stat.active_depth.saturating_sub(1);
        }
    }

    fn count(&mut self, opcode_byte: u8) {
        self.counts[opcode_byte as usize] += 1;
        self.instructions += 1;
        if let Some(top) = self.stack.last_mut() {
            top.self_insts += 1;
            top.incl_insts += 1;
        }
    }

    fn record_alloc(&mut self, span: &Span) {
        if span.line > 0 {
            *self
                .line_allocs
                .entry((span.file.as_str().to_string(), span.line))
                .or_insert(0) += 1;
        }
    }

    fn snapshot(&self, script: &str) -> prof_export::ProfSnapshot {
        let mut fn_map = self.funcs.clone();
        let mut folded_map = self.folded.clone();
        if !self.stack.is_empty() {
            let mut open = self.stack.clone();
            while let Some(frame) = open.pop() {
                let mut key = String::new();
                for f in &open {
                    if !key.is_empty() {
                        key.push(';');
                    }
                    key.push_str(&f.name);
                }
                if !key.is_empty() {
                    key.push(';');
                }
                key.push_str(&frame.name);
                let e = folded_map.entry(key).or_insert((0, 0));
                e.0 = e.0.saturating_add(frame.self_insts);
                e.1 = e.1.saturating_add(frame.self_ns);

                if let Some(caller) = open.last_mut() {
                    caller.incl_insts += frame.incl_insts;
                }
                if let Some(stat) = fn_map.get_mut(&frame.name) {
                    stat.self_insts += frame.self_insts;
                    stat.self_ns += frame.self_ns;
                    if stat.active_depth <= 1 {
                        stat.incl_insts += frame.incl_insts;
                    }
                    stat.active_depth = stat.active_depth.saturating_sub(1);
                }
            }
        }
        let mut folded: Vec<(String, u64, u64)> = folded_map
            .into_iter()
            .map(|(k, (insts, ns))| (k, insts, (ns / 1000) as u64))
            .collect();
        folded.sort_by(|a, b| a.0.cmp(&b.0));

        let mut funcs: Vec<(String, u64, u64, u64, u64)> = fn_map
            .into_iter()
            .map(|(name, st)| {
                (
                    name,
                    st.calls,
                    st.self_insts,
                    st.incl_insts,
                    (st.self_ns / 1000) as u64,
                )
            })
            .collect();
        funcs.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));

        let mut line_allocs: Vec<(String, u32, u64)> = self
            .line_allocs
            .iter()
            .map(|((f, l), &c)| (f.clone(), *l, c))
            .collect();
        line_allocs.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));

        let gc_end = crate::value::gc::stats();
        let wall_us = self.now_us();
        let gc_minor_us = gc_end
            .total_minor_us
            .saturating_sub(self.gc_start.total_minor_us);
        let gc_full_us = gc_end
            .total_full_us
            .saturating_sub(self.gc_start.total_full_us);
        let gc_total_us = gc_minor_us.saturating_add(gc_full_us);
        let gc_share_pct = if wall_us > 0 {
            100.0 * (gc_total_us as f64) / (wall_us as f64)
        } else {
            0.0
        };
        prof_export::ProfSnapshot {
            engine: "vm".to_string(),
            script: script.to_string(),
            total_insts: self.instructions,
            wall_us,
            folded,
            funcs,
            line_allocs,
            trace_events: self.trace_events.clone(),
            gc_minor_delta: gc_end
                .minor_collections
                .saturating_sub(self.gc_start.minor_collections),
            gc_full_delta: gc_end
                .full_collections
                .saturating_sub(self.gc_start.full_collections),
            gc_minor_us,
            gc_full_us,
            gc_total_us,
            gc_share_pct,
            gc_max_minor_us: gc_end.max_minor_us,
            gc_max_full_us: gc_end.max_full_us,
            gc_live_cells: gc_end.nursery_cells + gc_end.tenured_cells,
        }
    }

    fn report(&self) -> String {
        let mut rows: Vec<(u64, &'static str)> = (0u8..=u8::MAX)
            .filter_map(|b| {
                let count = self.counts[b as usize];
                if count == 0 {
                    return None;
                }
                OpCode::from_u8(b).map(|op| (count, op.name()))
            })
            .collect();
        rows.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        let denom = self.instructions.max(1) as f64;
        let mut out = String::from("==== vm profile ====\n");
        out.push_str(&format!("instructions: {}\n", self.instructions));
        out.push_str("  count  %   opcode\n");
        for (count, name) in &rows {
            out.push_str(&format!(
                "{:>8}  {:>4.1}%  {}\n",
                count,
                100.0 * *count as f64 / denom,
                name
            ));
        }

        // Fold any live frames on `self.stack` (e.g. mid-run or uncaught error)
        // into a snapshot so self_insts across functions always sums cleanly.
        let mut fn_map = self.funcs.clone();
        if !self.stack.is_empty() {
            let mut open = self.stack.clone();
            while let Some(frame) = open.pop() {
                if let Some(caller) = open.last_mut() {
                    caller.incl_insts += frame.incl_insts;
                }
                if let Some(stat) = fn_map.get_mut(&frame.name) {
                    stat.self_insts += frame.self_insts;
                    stat.self_ns += frame.self_ns;
                    if stat.active_depth <= 1 {
                        stat.incl_insts += frame.incl_insts;
                    }
                    stat.active_depth = stat.active_depth.saturating_sub(1);
                }
            }
        }
        let mut fn_rows: Vec<(String, ProfFuncStat)> = fn_map.into_iter().collect();
        fn_rows.sort_by(|a, b| b.1.self_insts.cmp(&a.1.self_insts).then(a.0.cmp(&b.0)));
        if !fn_rows.is_empty() {
            out.push_str("\n==== function profile (self-time) ====\n");
            out.push_str(
                "  function                  calls  self_insts    %  incl_insts   self_ms\n",
            );
            for (name, stat) in &fn_rows {
                let pct = 100.0 * (stat.self_insts as f64) / denom;
                let self_ms = (stat.self_ns as f64) / 1_000_000.0;
                out.push_str(&format!(
                    "  fn {:<24}  calls: {:>6}  self_insts: {:>8} ({:>4.1}%)  incl_insts: {:>8}  self_ms: {:>8.3}\n",
                    name, stat.calls, stat.self_insts, pct, stat.incl_insts, self_ms
                ));
            }
        }
        let gc_end = crate::value::gc::stats();
        let wall_us = self.now_us();
        let gc_minor_delta = gc_end
            .minor_collections
            .saturating_sub(self.gc_start.minor_collections);
        let gc_full_delta = gc_end
            .full_collections
            .saturating_sub(self.gc_start.full_collections);
        let gc_minor_us = gc_end
            .total_minor_us
            .saturating_sub(self.gc_start.total_minor_us);
        let gc_full_us = gc_end
            .total_full_us
            .saturating_sub(self.gc_start.total_full_us);
        let gc_total_us = gc_minor_us.saturating_add(gc_full_us);
        let gc_share_pct = if wall_us > 0 {
            100.0 * (gc_total_us as f64) / (wall_us as f64)
        } else {
            0.0
        };
        out.push_str(&format!(
            "\ngc: minor={} ({} us, max {} us) full={} ({} us, max {} us) total={} us ({:.1}% of wall) live_cells={}\n",
            gc_minor_delta,
            gc_minor_us,
            gc_end.max_minor_us,
            gc_full_delta,
            gc_full_us,
            gc_end.max_full_us,
            gc_total_us,
            gc_share_pct,
            gc_end.nursery_cells + gc_end.tenured_cells
        ));
        out
    }
}

/// N2.1 observer bitmask bits (see `Vm::obs`).
const OBS_DEBUG: u8 = 1;
const OBS_COVERAGE: u8 = 2;
const OBS_PROF: u8 = 4;

#[inline(always)]
fn vm_resolve_idx(len: usize, raw: i64) -> Option<usize> {
    let res = if raw < 0 { len as i64 + raw } else { raw };
    if res >= 0 && (res as usize) < len {
        Some(res as usize)
    } else {
        None
    }
}

#[inline(always)]
fn vm_index_set_vec(d: &crate::value::Ref<collections::VecData>, idx: i64, v_ref: &Value) -> bool {
    let non_scalar = !crate::value::collections::seq::is_non_recursive_scalar(v_ref);
    if non_scalar {
        let in_bounds = d.with_ref(|g| vm_resolve_idx(g.len(), idx).is_some());
        if !in_bounds {
            return false;
        }
        crate::value::collections::seq::track_if_untracked(v_ref);
    }
    let mut need_track_list = false;
    let written = d.with_mut(|g| {
        let Some(u) = vm_resolve_idx(g.len(), idx) else {
            return false;
        };
        if non_scalar && !g.gc_tracked {
            g.gc_tracked = true;
            need_track_list = true;
        }
        match v_ref {
            Value::Int(n) => {
                g.set_i64_at(u, *n);
            }
            Value::Float(f) => {
                g.set_f64_at(u, *f);
            }
            _ => {
                g.set_item(u, v_ref.clone());
            }
        }
        true
    });
    if written && need_track_list {
        crate::value::gc::track(d.clone());
    }
    written
}

#[inline(always)]
fn vm_index_set_map_str(
    m: &crate::value::Ref<collections::MapData>,
    k: &str,
    v_ref: &Value,
    keep_val: bool,
) -> bool {
    let non_scalar = !crate::value::collections::seq::is_non_recursive_scalar(v_ref);
    if non_scalar {
        crate::value::collections::seq::track_if_untracked(v_ref);
    }
    let mut need_track_map = false;
    let written = m.with_mut(|g| {
        if g.namespace || g.enum_variant {
            false
        } else {
            let v = if keep_val {
                v_ref.clone()
            } else {
                match v_ref {
                    Value::Int(i) => Value::Int(*i),
                    Value::Float(x) => Value::Float(*x),
                    Value::Bool(b) => Value::Bool(*b),
                    Value::Null => Value::Null,
                    other => other.clone(),
                }
            };
            let nt = g.needs_track_for(&v);
            if g.try_set_str_fast(k, v).is_ok() {
                if nt {
                    need_track_map = true;
                }
                true
            } else {
                false
            }
        }
    });
    if written && need_track_map {
        crate::value::gc::track(m.clone());
    }
    written
}

#[inline(always)]
fn vm_index_set_map_int(
    m: &crate::value::Ref<collections::MapData>,
    key_i: i64,
    v_ref: &Value,
    keep_val: bool,
) -> bool {
    let non_scalar = !crate::value::collections::seq::is_non_recursive_scalar(v_ref);
    if non_scalar {
        crate::value::collections::seq::track_if_untracked(v_ref);
    }
    let mut need_track_map = false;
    let written = m.with_mut(|g| {
        if g.namespace || g.enum_variant {
            false
        } else {
            let v = if keep_val {
                v_ref.clone()
            } else {
                match v_ref {
                    Value::Int(i) => Value::Int(*i),
                    Value::Float(x) => Value::Float(*x),
                    Value::Bool(b) => Value::Bool(*b),
                    Value::Null => Value::Null,
                    other => other.clone(),
                }
            };
            let nt = g.needs_track_for(&v);
            if g.try_set_int(key_i, v).is_ok() {
                if nt {
                    need_track_map = true;
                }
                true
            } else {
                false
            }
        }
    });
    if written && need_track_map {
        crate::value::gc::track(m.clone());
    }
    written
}

#[inline(always)]
fn vm_index2_get_vec(
    outer: &crate::value::Ref<collections::VecData>,
    i_idx: i64,
    k_idx: i64,
) -> Option<Value> {
    crate::value::with_ref(outer, |g| {
        let ri = vm_resolve_idx(g.len(), i_idx)?;
        let collections::VecStorage::Any(rows) = g.storage() else {
            return None;
        };
        match &rows[ri] {
            Value::List(row) | Value::VecDyn(row) => {
                if Arc::ptr_eq(outer, row) {
                    let rk = vm_resolve_idx(g.len(), k_idx)?;
                    g.get(rk)
                } else {
                    crate::value::with_ref(row, |rg| {
                        let rk = vm_resolve_idx(rg.len(), k_idx)?;
                        rg.get(rk)
                    })
                }
            }
            Value::Tuple(t) => crate::value::with_ref(t, |items| {
                let rk = vm_resolve_idx(items.len(), k_idx)?;
                Some(items[rk].clone())
            }),
            _ => None,
        }
    })
}

impl Drop for Vm {
    fn drop(&mut self) {
        if self.is_child_vm {
            self.flush_coverage_to_shared();
        }
    }
}

impl Vm {
    /// Create a VM with its own globals (natives + `Object`) and module cache.
    pub fn new(file: Arc<str>, module_dirs: Vec<PathBuf>) -> Self {
        let mut vm = Vm {
            globals: Arc::new(crate::value::FastMutex::new(HashMap::new())),
            global_consts: Arc::new(Mutex::new(HashSet::new())),
            consts: Arc::new(Mutex::new(HashSet::new())),
            sched: Scheduler::shared(),
            modules: Arc::new(Mutex::new(ModuleCache::new())),
            file,
            module_dirs,
            embedded: Arc::new(Mutex::new(HashMap::new())),
            frames: Vec::with_capacity(16),
            handlers: Vec::new(),
            error: None,
            depth: 0,
            stop: 0,
            debug: None,
            obs: 0,
            coverage: None,
            shared_coverage: None,
            prof: None,
            invoke_cache: Vec::new(),
            invoke_pics: Vec::new(),
            instance_field_cache: Vec::new(),
            map_cache: Vec::new(),
            global_cache: Vec::new(),
            prefix_str_cache: Vec::new(),
            prefix_global_cache: (0, 0, 0, 0, false),
            is_child_vm: false,
            closure_cache: None,
            opt_enabled: true,
            jit_config: jit::JitConfig::default(),
            jit_skip_next_entry: false,
            #[cfg(not(target_arch = "wasm32"))]
            vm_start: std::time::Instant::now(),
            jit_work_units: 0,
            #[cfg(any(
                all(feature = "native", not(target_arch = "wasm32")),
                all(feature = "jit-x86", target_arch = "x86_64")
            ))]
            jit_out_tags: [0i64; jit::MAX_JIT_SLOTS],
            #[cfg(any(
                all(feature = "native", not(target_arch = "wasm32")),
                all(feature = "jit-x86", target_arch = "x86_64")
            ))]
            jit_out_vals: [0i64; jit::MAX_JIT_SLOTS],
            reg_stack: Vec::with_capacity(256),
            frame_pool: Vec::with_capacity(32),
            leaf_slots: Vec::with_capacity(16),
            budget: None,
            wall_clock: None,
            mem_limit: None,
            max_depth: MAX_CALL_DEPTH,
            pending_str: None,
            pending_str_tx: None,
            scratch_str: String::with_capacity(128),
            defer_task_drain: false,
            extra_natives: Arc::new(Mutex::new(Vec::new())),
        };
        vm.install_stdlib();
        vm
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

    /// Enforce the wall-clock deadline and the heap cap. The wall clock is
    /// fatal (like budget exhaustion); the memory cap is catchable. Returns
    /// `true` when a limit fired and `self.error` now holds it.
    fn limits_fired(&mut self) -> bool {
        let wall_hit = self.wall_clock.as_ref().is_some_and(|wc| wc.exceeded());
        if wall_hit {
            let msg = self.wall_clock.as_ref().unwrap().message();
            self.fail_fatal(msg);
            return true;
        }
        if let Some(msg) = self.mem_limit.as_ref().and_then(|ml| ml.check()) {
            self.fail(msg);
            return true;
        }
        false
    }

    /// Tighten the call-depth limit (`spid3r run --max-call-depth`). Must be
    /// at least 1; the engine default is [`MAX_CALL_DEPTH`].
    pub fn set_max_call_depth(&mut self, limit: usize) {
        self.max_depth = limit.max(1);
    }

    /// Enable or disable the Phase 1 runtime superinstruction peeks.
    /// `spid3r run --engine vm --no-opt` calls `set_opt_enabled(false)` so the
    /// flag turns off **both** the compile-time optimizer pass and the runtime
    /// peeks. Inline caches are unaffected (see the `opt_enabled` field docs).
    pub fn set_opt_enabled(&mut self, enabled: bool) {
        self.opt_enabled = enabled;
    }

    /// Configure Tier-1 LLVM ORC v2 LLJIT (`--jit[=off|auto|eager]` / `spid3r.ini` `[jit]`).
    /// Unconditionally forces `JitMode::Off` when `--sandbox` is active (`AGENTS.md` §3).
    pub fn set_jit_config(&mut self, mut cfg: jit::JitConfig) {
        if crate::stdlib::sandbox_armed() {
            cfg.mode = jit::JitMode::Off;
        }
        self.jit_config = cfg;
    }

    #[inline]
    fn jit_effectively_enabled(&self) -> bool {
        #[cfg(any(
            all(feature = "native", not(target_arch = "wasm32")),
            all(feature = "jit-x86", target_arch = "x86_64")
        ))]
        {
            self.jit_config.is_enabled()
                && self.obs == 0
                && self.opt_enabled
                && !crate::stdlib::sandbox_armed()
        }
        #[cfg(not(any(
            all(feature = "native", not(target_arch = "wasm32")),
            all(feature = "jit-x86", target_arch = "x86_64")
        )))]
        {
            false
        }
    }

    /// Adaptive cold-DLL vs. warm-LLVM threshold check for `JitMode::Auto` (`P3-3` / Phase 2).
    #[cfg_attr(
        not(any(
            all(feature = "native", not(target_arch = "wasm32")),
            all(feature = "jit-x86", target_arch = "x86_64")
        )),
        allow(dead_code)
    )]
    #[inline]
    pub(super) fn should_tier_up_auto(
        &self,
        counter: u32,
        cfg_threshold: u32,
        warm_threshold: u32,
        default_threshold: u32,
    ) -> bool {
        if counter < cfg_threshold.min(warm_threshold) {
            return false;
        }
        if jit::is_llvm_loaded() {
            true
        } else if cfg_threshold < default_threshold {
            counter >= cfg_threshold
        } else if counter < cfg_threshold {
            false
        } else if self.jit_work_units >= 800_000 {
            true
        } else {
            let check_time = (self.jit_work_units & 4095) == 0
                || (crate::value::is_multithreaded() && (self.jit_work_units & 4095) < 64);
            if !check_time {
                return false;
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                self.vm_start.elapsed() >= std::time::Duration::from_millis(18)
            }
            #[cfg(target_arch = "wasm32")]
            {
                false
            }
        }
    }

    /// Adaptive function tier-up decision returning `(should_tier_up, compile_sync)`.
    /// Tiny loop-free leaves stay on Tier-0 while LLVM is cold, then promote once warm
    /// at `WARM_TINY_LEAF_CALLS` without waiting for `DEFAULT_THRESHOLD_CALLS`.
    #[inline]
    pub(super) fn should_tier_up_auto_fn(&self, calls: u32, is_tiny_leaf: bool) -> (bool, bool) {
        let warm = jit::is_llvm_loaded();
        if is_tiny_leaf {
            if !warm {
                return (false, false);
            }
            return (calls >= jit::WARM_TINY_LEAF_CALLS, false);
        }
        if calls
            < self
                .jit_config
                .threshold_calls
                .min(jit::WARM_THRESHOLD_CALLS)
        {
            return (false, false);
        }
        if warm {
            return (true, self.depth >= 8);
        }
        if self.jit_config.threshold_calls < jit::DEFAULT_THRESHOLD_CALLS {
            return (calls >= self.jit_config.threshold_calls, false);
        }
        if calls < self.jit_config.threshold_calls {
            return (false, false);
        }
        if self.depth >= 8 {
            return (true, true);
        }
        if self.jit_work_units >= 800_000 {
            return (true, false);
        }
        let check_time = (self.jit_work_units & 4095) == 0
            || (crate::value::is_multithreaded() && (self.jit_work_units & 4095) < 64);
        if !check_time {
            return (false, false);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            (
                self.vm_start.elapsed() >= std::time::Duration::from_millis(18),
                false,
            )
        }
        #[cfg(target_arch = "wasm32")]
        {
            (false, false)
        }
    }

    #[inline]
    fn note_jit_work(&mut self, delta: u64) {
        if self.jit_config.mode == jit::JitMode::Auto && !jit::is_llvm_loaded() {
            self.jit_work_units = self.jit_work_units.saturating_add(delta);
        }
    }

    pub fn set_defer_task_drain(&mut self, defer: bool) {
        self.defer_task_drain = defer;
    }

    /// A VM that shares globals/imported-const names/scheduler/module cache
    /// with another (used for spawned tasks and imported modules).
    #[allow(clippy::too_many_arguments)] // the shared handles a child VM needs
    fn with_shared(
        globals: crate::value::Ref<HashMap<String, Value>>,
        global_consts: Arc<Mutex<HashSet<String>>>,
        consts: Arc<Mutex<HashSet<String>>>,
        sched: Arc<Scheduler>,
        modules: Arc<Mutex<ModuleCache>>,
        embedded: EmbeddedModules,
        file: Arc<str>,
        module_dirs: Vec<PathBuf>,
    ) -> Self {
        Vm {
            globals,
            global_consts,
            consts,
            sched,
            modules,
            embedded,
            file,
            module_dirs,
            frames: Vec::with_capacity(8),
            handlers: Vec::new(),
            error: None,
            depth: 0,
            stop: 0,
            debug: None,
            obs: 0,
            coverage: None,
            shared_coverage: None,
            prof: None,
            invoke_cache: Vec::new(),
            invoke_pics: Vec::new(),
            instance_field_cache: Vec::new(),
            map_cache: Vec::new(),
            global_cache: Vec::new(),
            prefix_str_cache: Vec::new(),
            prefix_global_cache: (0, 0, 0, 0, false),
            is_child_vm: true,
            closure_cache: None,
            opt_enabled: true,
            jit_config: jit::JitConfig::default(),
            jit_skip_next_entry: false,
            #[cfg(not(target_arch = "wasm32"))]
            vm_start: std::time::Instant::now(),
            jit_work_units: 0,
            #[cfg(any(
                all(feature = "native", not(target_arch = "wasm32")),
                all(feature = "jit-x86", target_arch = "x86_64")
            ))]
            jit_out_tags: [0i64; jit::MAX_JIT_SLOTS],
            #[cfg(any(
                all(feature = "native", not(target_arch = "wasm32")),
                all(feature = "jit-x86", target_arch = "x86_64")
            ))]
            jit_out_vals: [0i64; jit::MAX_JIT_SLOTS],
            reg_stack: Vec::new(),
            frame_pool: Vec::new(),
            leaf_slots: Vec::new(),
            budget: None,
            wall_clock: None,
            mem_limit: None,
            max_depth: MAX_CALL_DEPTH,
            pending_str: None,
            pending_str_tx: None,
            scratch_str: String::new(),
            defer_task_drain: false,
            extra_natives: Arc::new(Mutex::new(Vec::new())),
        }
    }

    #[inline(always)]
    fn ensure_invoke_cache_slot(&mut self, chunk_ptr: usize, ip: usize) -> usize {
        if self.invoke_cache.is_empty() {
            let cap = if self.is_child_vm {
                CHILD_INVOKE_CACHE_SLOTS
            } else {
                INVOKE_CACHE_SLOTS
            };
            self.invoke_cache = vec![None; cap];
        }
        invoke_cache_index_masked(chunk_ptr, ip, self.invoke_cache.len())
    }

    #[cfg(test)]
    #[inline(always)]
    fn ensure_invoke_pic_slot(&mut self, chunk_ptr: usize, orig_ip: u32) -> usize {
        if self.invoke_pics.is_empty() {
            let cap = if self.is_child_vm {
                CHILD_INVOKE_PIC_SLOTS
            } else {
                INVOKE_PIC_SLOTS
            };
            self.invoke_pics = vec![InvokePicSlot::default(); cap];
        }
        ((chunk_ptr >> 4) ^ (orig_ip as usize)) & (self.invoke_pics.len() - 1)
    }

    #[inline(always)]
    fn ensure_instance_field_cache_slot(&mut self, chunk_ptr: usize, ip: usize) -> usize {
        if self.instance_field_cache.is_empty() {
            let cap = if self.is_child_vm {
                CHILD_INVOKE_CACHE_SLOTS
            } else {
                INVOKE_CACHE_SLOTS
            };
            self.instance_field_cache = vec![None; cap];
        }
        invoke_cache_index_masked(chunk_ptr, ip, self.instance_field_cache.len())
    }

    #[inline(always)]
    fn ensure_map_cache_slot(&mut self, chunk_ptr: usize, ip: usize) -> usize {
        if self.map_cache.is_empty() {
            let cap = if self.is_child_vm {
                CHILD_INVOKE_CACHE_SLOTS
            } else {
                INVOKE_CACHE_SLOTS
            };
            self.map_cache = vec![None; cap];
        }
        invoke_cache_index_masked(chunk_ptr, ip, self.map_cache.len())
    }

    #[inline(always)]
    fn ensure_global_cache_slot(&mut self, chunk_ptr: usize, idx: usize) -> usize {
        if self.global_cache.is_empty() {
            let cap = if self.is_child_vm {
                CHILD_GLOBAL_CACHE_SLOTS
            } else {
                GLOBAL_CACHE_SLOTS
            };
            self.global_cache = vec![None; cap];
        }
        ((chunk_ptr >> 4) ^ idx) & (self.global_cache.len() - 1)
    }

    #[inline(always)]
    fn ensure_prefix_str_cache(
        &mut self,
    ) -> &mut Vec<Option<(crate::value::ThinArcStr, i64, crate::value::ThinArcStr, u64)>> {
        if self.prefix_str_cache.is_empty() {
            let cap = if self.is_child_vm {
                CHILD_PREFIX_STR_CACHE_SLOTS
            } else {
                PREFIX_STR_CACHE_SLOTS
            };
            self.prefix_str_cache = vec![None; cap];
        }
        &mut self.prefix_str_cache
    }

    /// Resolve a constant-name map field read (`FieldGet` / `FieldGetSoft`)
    /// through the per-VM monomorphic inline cache.
    ///
    /// The cache stores only an **index**, never a value. On every hit the
    /// map lock is taken first and the cached entry is re-validated by map
    /// identity, field name, `MapData::generation`, and equality of the key
    /// at that index; the returned value is then read fresh from `entries`.
    /// Correctness therefore does **not** depend on the generation counter:
    /// even a path that mutates `MapData` without bumping it (e.g. the GC's
    /// `gc_clear`) cannot yield a stale value. The generation is a cheap
    /// invalidation signal that keeps the cache from re-walking after any
    /// ordinary mutation.
    ///
    /// `IndexGet` (`obj[key]` with a dynamic key) is deliberately NOT cached:
    /// `MapData::index` is already an O(1) `HashMap`, and a per-site cache
    /// would thrash on workloads with many distinct keys (the Phase 0 `map`
    /// fixture rotates 64 keys at one site). Constant-name dot access is
    /// monomorphic, which is exactly the case an inline cache can help.
    fn cached_map_field_get(
        &mut self,
        nf: usize,
        ip: usize,
        map: &crate::value::Ref<collections::MapData>,
        name: &crate::value::ThinArcStr,
    ) -> Option<Value> {
        let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
        let slot_idx = self.ensure_map_cache_slot(chunk_ptr, ip);
        let guard = crate::value::lock_ref(map);
        let sid = guard.shape_id();
        let hit: Option<Option<usize>> = self.map_cache[slot_idx].as_ref().and_then(|c| {
            if c.chunk_ptr != chunk_ptr || c.ip != ip || c.name.as_ref() != name.as_ref() {
                return None;
            }
            if sid != 0 {
                if c.shape_id == sid {
                    return Some(c.index);
                }
                return None;
            }
            if c.shape_id != 0
                || !c.map.as_ref().is_some_and(|cm| Arc::ptr_eq(cm, map))
                || c.generation != guard.generation
            {
                return None;
            }
            match c.index {
                Some(i) if guard.key_str_eq_at(i, name.as_ref()) => Some(Some(i)),
                None => Some(None),
                _ => None,
            }
        });
        let index: Option<usize> = match hit {
            Some(v) => v,
            None => {
                let found = guard.find_str(name.as_ref());
                let chunk = self.frames[nf].func.chunk.clone();
                self.map_cache[slot_idx] = Some(MapFieldCache {
                    _chunk: chunk,
                    chunk_ptr,
                    ip,
                    shape_id: sid,
                    map: if sid != 0 { None } else { Some(map.clone()) },
                    name: name.clone(),
                    generation: guard.generation,
                    index: found,
                });
                found
            }
        };
        index.and_then(|i| guard.get_value_at(i).cloned())
    }

    fn install_stdlib(&mut self) {
        bump_global_gen();
        let object = VmClass::build("Object".to_string(), None, Vec::new(), HashMap::new(), None);
        self.globals
            .lock()
            .unwrap()
            .insert("Object".to_string(), Value::VClass(object));
    }

    // --------------------------------------------------------- top-level run

    /// Run a program file: top-level statements, then `main`. Returns the
    /// process exit code.
    pub fn run_program(&mut self, program: &Program) -> Result<i32, Diagnostic> {
        if let Some(message) = crate::stdlib::fs_policy::execution_refusal() {
            return Err(Diagnostic::new(Phase::Runtime, message));
        }
        let (script, _public) = compile_program(program, self.file.as_ref(), &self.module_dirs)?;
        self.run_compiled(Arc::new(script))
    }

    /// Compile and run an incremental program chunk against this VM's existing
    /// globals (used by the stateful WASM session). When `invoke_main` is
    /// true, also invokes `main()` after top-level statements finish.
    pub fn run_chunk(&mut self, program: &Program, invoke_main: bool) -> Result<i32, Diagnostic> {
        if let Some(message) = crate::stdlib::fs_policy::execution_refusal() {
            return Err(Diagnostic::new(Phase::Runtime, message));
        }
        let (script, _public) = compile_program(program, self.file.as_ref(), &self.module_dirs)?;
        let _inv_guard = crate::stdlib::eventloop::push_invoker(self.make_invoker());
        let _active = crate::sched::enter_active();
        {
            let mut emb = self.embedded.lock().unwrap();
            for m in &script.chunk.modules {
                emb.insert(m.key.clone(), (m.func.clone(), m.public.clone()));
            }
        }
        validate_chunk(&script.chunk)?;
        if let Some(c) = self.coverage.as_mut() {
            c.instrument(&script.chunk);
        }
        self.frames.clear();
        self.reg_stack.clear();
        self.stop = 0;
        self.call_vfunc_frame(Arc::new(script), Vec::new(), FrameLabel::Fn)
            .map_err(|e| {
                self.frames.clear();
                self.reg_stack.clear();
                e.to_diag()
            })?;
        let _ = self.run().map_err(|e| {
            self.frames.clear();
            self.reg_stack.clear();
            e.to_diag()
        })?;
        if invoke_main {
            let main = self.globals.lock().unwrap().get("main").cloned();
            if let Some(Value::VFunc(f)) = main {
                self.call_vfunc_frame(f, Vec::new(), FrameLabel::Fn)
                    .map_err(|e| {
                        self.frames.clear();
                        self.reg_stack.clear();
                        e.to_diag()
                    })?;
                let ret = self.run().map_err(|e| {
                    self.frames.clear();
                    self.reg_stack.clear();
                    e.to_diag()
                })?;
                self.finalize_coverage();
                return Ok(match ret {
                    Value::Int(i) => i as i32,
                    _ => 0,
                });
            }
        }
        self.finalize_coverage();
        Ok(0)
    }

    fn make_invoker(&self) -> crate::stdlib::eventloop::CallbackInvoker {
        let globals = self.globals.clone();
        let global_consts = self.global_consts.clone();
        let consts = self.consts.clone();
        let sched = self.sched.clone();
        let modules = self.modules.clone();
        let embedded = self.embedded.clone();
        let file = self.file.clone();
        let module_dirs = self.module_dirs.clone();
        let budget = self.budget.clone();
        let wall_clock = self.wall_clock.clone();
        let mem_limit = self.mem_limit.clone();
        let max_depth = self.max_depth;
        let opt_enabled = self.opt_enabled;
        let jit_config = self.jit_config;
        let shared_coverage = self.shared_coverage.clone();
        let extra_natives = self.extra_natives.clone();
        let globals_key = Arc::as_ptr(&globals) as usize;
        Arc::new(move |cb, args| {
            let fd = match cb {
                Value::VFunc(f) => f,
                other => {
                    return Err(format!(
                        "event loop callback must be a function, found {}",
                        crate::value::type_name(&other)
                    ))
                }
            };
            thread_local! {
                static TL_VM_CACHE: std::cell::RefCell<Option<(usize, Vm)>> =
                    const { std::cell::RefCell::new(None) };
            }
            let mut vm = TL_VM_CACHE
                .try_with(|c| {
                    if let Ok(mut slot) = c.try_borrow_mut() {
                        if slot.as_ref().is_some_and(|(k, _)| *k == globals_key) {
                            return slot.take().map(|(_, v)| v);
                        }
                    }
                    None
                })
                .ok()
                .flatten()
                .unwrap_or_else(|| {
                    let mut v = Vm::with_shared(
                        globals.clone(),
                        global_consts.clone(),
                        consts.clone(),
                        sched.clone(),
                        modules.clone(),
                        embedded.clone(),
                        file.clone(),
                        module_dirs.clone(),
                    );
                    v.budget = budget.clone();
                    v.wall_clock = wall_clock.clone();
                    v.mem_limit = mem_limit.clone();
                    v.max_depth = max_depth;
                    v.opt_enabled = opt_enabled;
                    v.jit_config = jit_config;
                    v.extra_natives = extra_natives.clone();
                    v
                });
            vm.frames.clear();
            vm.reg_stack.clear();
            vm.stop = 0;
            vm.attach_shared_coverage(shared_coverage.clone());
            let _inv_guard = crate::stdlib::eventloop::push_invoker(vm.make_invoker());
            let out = vm.run_function(fd, args).map_err(|e| e.to_diag().message);
            vm.flush_coverage_to_shared();
            vm.frames.clear();
            vm.reg_stack.clear();
            let _ = TL_VM_CACHE.try_with(|c| {
                if let Ok(mut slot) = c.try_borrow_mut() {
                    *slot = Some((globals_key, vm));
                }
            });
            out
        })
    }

    /// Run a script function that has already been compiled (e.g. loaded from a
    /// `.matrixc` file by `exec`). Mirrors the tail of `run_program`.
    pub fn run_compiled(&mut self, script: Arc<VmFunc>) -> Result<i32, Diagnostic> {
        let _limit_guard = crate::budget::ActiveLimitGuard::enter(
            self.budget.clone(),
            self.wall_clock.as_ref(),
            self.mem_limit.as_ref(),
        );
        let _inv_guard = crate::stdlib::eventloop::push_invoker(self.make_invoker());
        if let Some(message) = crate::stdlib::fs_policy::execution_refusal() {
            return Err(Diagnostic::new(Phase::Runtime, message));
        }
        // Count this thread as executing Spid3r code: the GC gate allows a
        // collection only when the caller is the only active thread (audit A-4).
        let _active = crate::sched::enter_active();
        // Populate the embedded-module table so `import` inside the program can
        // resolve from the self-contained `.matrixc` without re-reading source.
        {
            let mut emb = self.embedded.lock().unwrap();
            for m in &script.chunk.modules {
                emb.insert(m.key.clone(), (m.func.clone(), m.public.clone()));
            }
        }
        validate_chunk(&script.chunk)?;
        if let Some(c) = self.coverage.as_mut() {
            c.instrument(&script.chunk);
        }
        let result = (|| {
            self.call_vfunc_frame(script, Vec::new(), FrameLabel::Fn)
                .map_err(|e| e.to_diag())?;
            let _ = self.run().map_err(|e| e.to_diag())?;
            let main = self.globals.lock().unwrap().get("main").cloned();
            match main {
                Some(Value::VFunc(f)) => {
                    self.call_vfunc_frame(f, Vec::new(), FrameLabel::Fn)
                        .map_err(|e| e.to_diag())?;
                    let ret = self.run().map_err(|e| e.to_diag())?;
                    match ret {
                        Value::Int(i) => Ok(i as i32),
                        _ => Ok(0),
                    }
                }
                Some(_) => Err(Diagnostic::new(
                    Phase::Semantic,
                    "main must be a function: fn main() { ... }",
                )),
                None => Ok(0),
            }
        })();
        // Join-on-exit (audit A-3): the VM runs on the caller thread, so wait
        // for tasks `main` left running before reporting the exit code.
        // GUI mode defers this drain until the window loop tears down.
        if !self.defer_task_drain {
            crate::sched::join_tasks_at_exit();
        }
        self.finalize_coverage();
        result
    }

    /// Run a module: top-level statements only, then collect its public names.
    fn run_module(&mut self, program: &Program) -> Result<Vec<(String, Value, bool)>, Diagnostic> {
        let (script, public) = compile_program(program, self.file.as_ref(), &self.module_dirs)?;
        // Mirror `run_compiled`: expose any embedded modules to the import path.
        {
            let mut emb = self.embedded.lock().unwrap();
            for m in &script.chunk.modules {
                emb.insert(m.key.clone(), (m.func.clone(), m.public.clone()));
            }
        }
        validate_chunk(&script.chunk)?;
        if let Some(c) = self.coverage.as_mut() {
            c.instrument(&script.chunk);
        }
        self.call_vfunc_frame(Arc::new(script), Vec::new(), FrameLabel::ModuleInit)
            .map_err(|e| e.to_diag())?;
        let _ = self.run().map_err(|e| e.to_diag())?;
        // Const-ness of public bindings, from the module AST (mirrors the
        // tree runner's export flags).
        let consts: HashSet<String> = program
            .stmts
            .iter()
            .filter_map(|s| match s {
                crate::ast::Stmt::Const { name, vis, .. } if *vis == crate::ast::Vis::Public => {
                    Some(name.clone())
                }
                _ => None,
            })
            .collect();
        let g = self.globals.lock().unwrap();
        let mut exports = Vec::new();
        for name in public {
            if let Some(v) = g.get(&name) {
                let c = consts.contains(&name);
                exports.push((name, v.clone(), c));
            }
        }
        Ok(exports)
    }

    /// Run a single function to completion (used by spawned tasks).
    fn run_function(&mut self, fd: Arc<VmFunc>, args: Vec<Value>) -> Result<Value, VmError> {
        self.call_vfunc_frame(fd, args, FrameLabel::Fn)?;
        self.run()
    }

    /// Call a Spid3r function value synchronously and return its result. Used
    /// by higher-order collection methods (`list.map(f)` and friends): the
    /// callback runs as a frame in THIS vm (sharing globals, scheduler and
    /// upvalue cells) and `run` returns as soon as the frame stack shrinks
    /// back to the current depth. Handler/depth state is deliberately NOT
    /// reset, so a `try` around the call still catches a callback's `throw`.
    /// Operator overloading: a map (the stdlib numeric types) or a class
    /// instance that carries a callable `__add__`/`__sub__`/`__mul__`/
    /// `__div__` handles the operator. `None` means "no overload": the caller
    /// reports its usual type error.
    fn try_operator(
        &mut self,
        l: &Value,
        r: &Value,
        method: &str,
    ) -> Option<Result<Value, String>> {
        let f = match l {
            Value::Map(_) => {
                crate::value::collections::index_get(l, &Value::Str(method.into())).ok()?
            }
            Value::VInstance(inst) => {
                let cls = inst.lock().unwrap().class.clone();
                Value::VFunc(find_method_vclass(&cls, method)?)
            }
            _ => return None,
        };
        if !matches!(
            f,
            Value::VFunc(_) | Value::Native(_) | Value::NativeClosure(_)
        ) {
            return None;
        }
        Some(
            self.call_value_sync(&f, vec![l.clone(), r.clone()])
                .map_err(|e| e.message),
        )
    }

    /// Unary operator dispatch (`__neg__`, `__str__`): same lookup as `try_operator`,
    /// preserving the full `VmError` (`thrown`, `span`, `trace`).
    fn try_unary_operator_vm(&mut self, v: &Value, method: &str) -> Option<Result<Value, VmError>> {
        let f = match v {
            Value::Map(_) => {
                crate::value::collections::index_get(v, &Value::Str(method.into())).ok()?
            }
            Value::VInstance(inst) => {
                let cls = inst.lock().unwrap().class.clone();
                Value::VFunc(find_method_vclass(&cls, method)?)
            }
            _ => return None,
        };
        if !matches!(
            f,
            Value::VFunc(_) | Value::Native(_) | Value::NativeClosure(_)
        ) {
            return None;
        }
        Some(self.call_value_sync(&f, vec![v.clone()]))
    }

    /// Unary operator dispatch (`__neg__`): same lookup as `try_operator`,
    /// but the method is called with the receiver alone.
    fn try_unary_operator(&mut self, v: &Value, method: &str) -> Option<Result<Value, String>> {
        self.try_unary_operator_vm(v, method)
            .map(|r| r.map_err(|e| e.message))
    }

    fn stringify_value_vm(&mut self, v: &Value) -> Result<crate::value::ThinArcStr, VmError> {
        match v {
            Value::Int(i) => Ok(crate::stdlib::int_to_string_value(*i)),
            Value::Str(s) => Ok(s.clone()),
            Value::VInstance(_) | Value::Map(_) => match self.try_unary_operator_vm(v, "__str__") {
                Some(Ok(Value::Str(s))) => Ok(s),
                Some(Ok(other)) => Err(VmError {
                    fatal: false,
                    thrown: None,
                    message: format!("__str__ must return a string, got {}", type_name(&other)),
                    span: self.cur_span(),
                    trace: Vec::new(),
                }),
                Some(Err(e)) => Err(e),
                None => Ok(crate::value::display_value(v).into()),
            },
            other => Ok(crate::value::display_value(other).into()),
        }
    }

    fn format_print_args_vm(&mut self, args: Vec<Value>) -> Result<Vec<Value>, VmError> {
        if !args
            .iter()
            .any(|a| matches!(a, Value::VInstance(_) | Value::Map(_)))
        {
            return Ok(args);
        }
        let mut out = Vec::with_capacity(args.len());
        for a in args {
            if matches!(a, Value::VInstance(_) | Value::Map(_)) {
                out.push(Value::Str(self.stringify_value_vm(&a)?));
            } else {
                out.push(a);
            }
        }
        Ok(out)
    }

    /// Ternary operator dispatch (`__setitem__`): calls `obj.__setitem__(idx, val)`
    /// on a class instance when defined (`LB-32`).
    fn try_ternary_operator(
        &mut self,
        obj: &Value,
        a: &Value,
        b: &Value,
        method: &str,
    ) -> Option<Result<Value, String>> {
        let f = match obj {
            Value::VInstance(inst) => {
                let cls = inst.lock().unwrap().class.clone();
                Value::VFunc(find_method_vclass(&cls, method)?)
            }
            _ => return None,
        };
        Some(
            self.call_value_sync(&f, vec![obj.clone(), a.clone(), b.clone()])
                .map_err(|e| e.message),
        )
    }

    /// Install extra native functions into this VM's globals.
    ///
    /// `install_stdlib` only knows the language's own natives; the GUI bridge
    /// lives in `crate::gui` and registers itself through this hook, exactly as
    /// it does for the tree interpreter via `gui::install(&interp.globals)`.
    pub fn define_natives(&mut self, defs: &[(&'static str, NativeImpl)]) {
        bump_global_gen();
        {
            let mut globals = self.globals.lock().unwrap();
            for (name, func) in defs {
                let native = NativeFn { name, func: *func };
                globals.insert(name.to_string(), Value::Native(Arc::new(native)));
            }
        }
        let mut extra = self.extra_natives.lock().unwrap();
        for &(name, func) in defs {
            if let Some(slot) = extra.iter_mut().find(|(n, _)| *n == name) {
                slot.1 = func;
            } else {
                extra.push((name, func));
            }
        }
    }

    /// Call a callable value from outside the VM.
    ///
    /// The GUI event loop uses this to dispatch `gui_on` handlers once the
    /// initial program has finished. Errors are flattened to their message,
    /// the same way operator dispatch reports them.
    pub fn call_value(&mut self, f: &Value, args: Vec<Value>) -> Result<Value, String> {
        self.call_value_sync(f, args).map_err(|e| e.message)
    }

    /// Call a callable value from outside the VM, preserving full span and
    /// stack-trace diagnostics on runtime error.
    pub fn call_value_diag(&mut self, f: &Value, args: Vec<Value>) -> Result<Value, Diagnostic> {
        self.call_value_sync(f, args).map_err(|e| e.to_diag())
    }

    fn call_value_sync(&mut self, f: &Value, args: Vec<Value>) -> Result<Value, VmError> {
        match f {
            Value::VFunc(fd) => {
                let saved = self.stop;
                self.stop = self.frames.len();
                let r = self
                    .call_vfunc_frame(fd.clone(), args, FrameLabel::Fn)
                    .and_then(|_| self.run_loop());
                self.stop = saved;
                r
            }
            Value::Native(n) => {
                if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl())
                    && args.len() == 1
                {
                    return Ok(Value::Str(self.stringify_value_vm(&args[0])?));
                }
                let args = if crate::stdlib::is_print_native(n.func) {
                    self.format_print_args_vm(args)?
                } else {
                    args
                };
                let ctx = crate::value::NativeCtx {
                    sched: self.sched.clone(),
                };
                (n.func)(&ctx, args).map_err(|m| VmError {
                    fatal: false,
                    thrown: None,
                    message: m,
                    span: self.cur_span(),
                    trace: Vec::new(),
                })
            }
            Value::NativeClosure(n) => {
                let ctx = crate::value::NativeCtx {
                    sched: self.sched.clone(),
                };
                (n.func)(&ctx, args).map_err(|m| VmError {
                    fatal: false,
                    thrown: None,
                    message: m,
                    span: self.cur_span(),
                    trace: Vec::new(),
                })
            }
            Value::VClass(c) => {
                let saved = self.stop;
                self.stop = self.frames.len();
                let r = self.new_instance_vm(c.clone(), args).and_then(|_| {
                    if self.frames.len() > self.stop {
                        self.run_loop()
                    } else {
                        Ok(self
                            .frames
                            .last()
                            .and_then(|f| {
                                (self.reg_stack.len() > f.slot_base)
                                    .then(|| self.reg_stack.pop().unwrap())
                            })
                            .unwrap_or(Value::Null))
                    }
                });
                self.stop = saved;
                r
            }
            Value::Class(cd) => {
                let vc = tree_class_to_vclass(cd);
                let saved = self.stop;
                self.stop = self.frames.len();
                let r = self.new_instance_vm(vc, args).and_then(|_| {
                    if self.frames.len() > self.stop {
                        self.run_loop()
                    } else {
                        Ok(self
                            .frames
                            .last()
                            .and_then(|f| {
                                (self.reg_stack.len() > f.slot_base)
                                    .then(|| self.reg_stack.pop().unwrap())
                            })
                            .unwrap_or(Value::Null))
                    }
                });
                self.stop = saved;
                r
            }
            other => Err(VmError {
                fatal: false,
                thrown: None,
                message: format!("{} is not callable", type_name(other)),
                span: self.cur_span(),
                trace: Vec::new(),
            }),
        }
    }

    // ----------------------------------------------------------- the loop

    /// Start a fresh top-level run: clear error state and execute until the
    /// frame stack is empty (or until `stop` is reached, for nested sync calls).
    fn run(&mut self) -> Result<Value, VmError> {
        if self.stop == 0 {
            self.handlers.clear();
            self.error = None;
            self.depth = 0;
        }
        self.run_loop()
    }

    /// Enable opcode profiling for this VM (`spid3r run --prof`). Counts every
    /// executed instruction by opcode and per function; the report is retrieved
    /// with [`Self::profiling_report`] after the run.
    pub fn enable_profiling(&mut self) {
        let mut prof = Profiler::default();
        for (idx, frame) in self.frames.iter().enumerate() {
            let name = Self::frame_prof_name(&frame.label, &frame.func, idx == 0);
            prof.enter_frame(&name);
        }
        self.prof = Some(prof);
        self.refresh_obs();
    }

    fn frame_prof_name(label: &FrameLabel, func: &VmFunc, is_root: bool) -> String {
        label
            .render()
            .or_else(|| func.name.clone())
            .unwrap_or_else(|| {
                if is_root {
                    "<main>".to_string()
                } else {
                    "<anonymous>".to_string()
                }
            })
    }

    fn close_all_forin_gens(gens: Vec<ForInGenState>) {
        for g in gens.into_iter().rev() {
            if !g.done && !g.is_iterator {
                let _ = collections::gen_close(&g.gen);
            }
        }
    }

    #[inline(always)]
    fn close_dropped_forin_gens(&mut self, nf: usize) {
        if !self.frames[nf].forin_gens.is_empty() {
            self.close_dropped_forin_gens_cold(nf);
        }
    }

    #[cold]
    fn close_dropped_forin_gens_cold(&mut self, nf: usize) {
        let slen = self.slot_slice(nf).len();
        while let Some(last) = self.frames[nf].forin_gens.last() {
            if last.slot < slen {
                break;
            }
            let g = self.frames[nf].forin_gens.pop().unwrap();
            if !g.done && !g.is_iterator {
                let _ = collections::gen_close(&g.gen);
            }
        }
    }

    #[inline]
    fn take_forin_gen_item(
        gens: &mut [ForInGenState],
        t: &crate::value::Ref<crate::value::TupleData>,
        idx: i64,
    ) -> Option<Value> {
        let ptr = Arc::as_ptr(t) as usize;
        if let Some(entry) = gens.iter_mut().rev().find(|g| g.marker_ptr == ptr) {
            if entry.fetched_idx == Some(idx) {
                entry.fetched_idx = None;
                return Some(std::mem::replace(&mut entry.fetched_val, Value::Null));
            }
        }
        None
    }

    fn forin_pull_iterator(&mut self, nf: usize, gi: usize) -> Result<Option<Value>, VmError> {
        let g = self.frames[nf].forin_gens[gi].gen.clone();
        let next_fn = match &g {
            Value::VInstance(inst) => {
                let cls = inst.lock().unwrap().class.clone();
                find_method_vclass(&cls, "next")
            }
            _ => None,
        };
        let Some(next_fn) = next_fn else {
            self.frames[nf].forin_gens[gi].done = true;
            return Err(VmError {
                fatal: false,
                thrown: None,
                message: "iterator object has no next() method".to_string(),
                span: self.cur_span(),
                trace: Vec::new(),
            });
        };
        match self.call_value_sync(&Value::VFunc(next_fn), vec![g]) {
            Ok(Value::Option(Some(opt))) => Ok(Some(opt.0.clone())),
            Ok(Value::Option(None)) => {
                self.frames[nf].forin_gens[gi].done = true;
                Ok(None)
            }
            Ok(other) => {
                self.frames[nf].forin_gens[gi].done = true;
                Err(VmError {
                    fatal: false,
                    thrown: None,
                    message: format!(
                        "Iterator.next() must return option (some(v) or none), found {}",
                        crate::value::type_name(&other)
                    ),
                    span: self.cur_span(),
                    trace: Vec::new(),
                })
            }
            Err(err) => {
                self.frames[nf].forin_gens[gi].done = true;
                Err(err)
            }
        }
    }

    fn forin_gen_len_step(&mut self, nf: usize, gi: usize, idx: i64) -> Result<i64, VmError> {
        let done = self.frames[nf].forin_gens[gi].done;
        if done {
            return Ok(idx);
        }
        if self.frames[nf].forin_gens[gi].fetched_idx == Some(idx) {
            return Ok(idx + 1);
        }
        let is_iter = self.frames[nf].forin_gens[gi].is_iterator;
        if is_iter {
            match self.forin_pull_iterator(nf, gi)? {
                Some(item) => {
                    let entry = &mut self.frames[nf].forin_gens[gi];
                    entry.fetched_idx = Some(idx);
                    entry.fetched_val = item;
                    Ok(idx + 1)
                }
                None => Ok(idx),
            }
        } else {
            let g = self.frames[nf].forin_gens[gi].gen.clone();
            match collections::gen_pull_next(&g) {
                Ok(Some(item)) => {
                    let entry = &mut self.frames[nf].forin_gens[gi];
                    entry.fetched_idx = Some(idx);
                    entry.fetched_val = item;
                    Ok(idx + 1)
                }
                Ok(None) => {
                    self.frames[nf].forin_gens[gi].done = true;
                    Ok(idx)
                }
                Err(msg) => {
                    self.frames[nf].forin_gens[gi].done = true;
                    Err(VmError {
                        fatal: false,
                        thrown: None,
                        message: msg,
                        span: self.cur_span(),
                        trace: Vec::new(),
                    })
                }
            }
        }
    }

    fn pop_frame(&mut self) -> Option<CallFrame> {
        let mut popped = self.frames.pop();
        if let Some(ref mut f) = popped {
            self.reg_stack.truncate(f.ret_stack_top);
            if !f.forin_gens.is_empty() {
                Self::close_all_forin_gens(std::mem::take(&mut f.forin_gens));
            }
            if self.obs & OBS_PROF != 0 {
                if let Some(p) = self.prof.as_mut() {
                    p.exit_frame();
                }
            }
        }
        popped
    }

    /// Collect line coverage for the next run.
    pub fn enable_coverage(&mut self) {
        self.coverage = Some(coverage::Coverage::default());
        self.shared_coverage = Some(Arc::new(Mutex::new(coverage::Coverage::default())));
        self.jit_config.mode = jit::JitMode::Off;
        self.refresh_obs();
    }

    /// Attach a shared coverage collector to a child VM (spawned task,
    /// event-loop callback, or imported module). Keeps per-instruction hits
    /// lock-free in `self.coverage` and disables JIT so every line is recorded.
    fn attach_shared_coverage(&mut self, shared: Option<Arc<Mutex<coverage::Coverage>>>) {
        if let Some(s) = shared {
            if self.coverage.is_none() {
                self.coverage = Some(coverage::Coverage::default());
            }
            self.shared_coverage = Some(s);
            self.jit_config.mode = jit::JitMode::Off;
            self.refresh_obs();
        }
    }

    /// Drain this VM's local coverage counts into the shared sink so sibling
    /// threads / `join()` callers observe every executed line immediately.
    fn flush_coverage_to_shared(&mut self) {
        if let (Some(shared), Some(local)) = (self.shared_coverage.as_ref(), self.coverage.as_mut())
        {
            if let Ok(mut guard) = shared.lock() {
                guard.merge(local);
            }
        }
    }

    /// Pull all child-VM coverage counts merged into the shared sink into this
    /// root VM's local `Coverage` before reporting via `coverage()`.
    fn finalize_coverage(&mut self) {
        if let (Some(shared), Some(local)) = (self.shared_coverage.as_ref(), self.coverage.as_mut())
        {
            if let Ok(mut guard) = shared.lock() {
                local.merge(&mut guard);
            }
        }
    }

    /// N2.1: recompute the observer bitmask from the three install fields.
    /// Called from every install path so a prelude keyed on `obs == 0` can
    /// never miss a late observer attach.
    fn refresh_obs(&mut self) {
        self.obs = (self.debug.is_some() as u8)
            | ((self.coverage.is_some() as u8) << 1)
            | ((self.prof.is_some() as u8) << 2);
    }

    /// Credit the instruction the innermost frame is about to execute.
    fn coverage_hit(&mut self) {
        let Some(f) = self.frames.last() else {
            return;
        };
        let span = f.func.chunk.span_at(f.ip);
        if let Some(c) = self.coverage.as_mut() {
            c.record(&span.file, span.line);
        }
    }

    /// The coverage collected so far, if any.
    pub fn coverage(&self) -> Option<&coverage::Coverage> {
        self.coverage.as_ref()
    }

    /// The profiling report: total instructions and per-opcode counts, hot
    /// opcodes first. Empty (and stderr-silent) unless profiling was enabled.
    pub fn profiling_report(&self) -> String {
        match &self.prof {
            Some(p) => p.report(),
            None => String::new(),
        }
    }

    /// Structured profiling snapshot for flamegraph HTML / Chrome Trace JSON export (`DX-01`).
    pub fn profiling_snapshot(&self, script: &str) -> Option<prof_export::ProfSnapshot> {
        self.prof.as_ref().map(|p| p.snapshot(script))
    }

    fn run_loop(&mut self) -> Result<Value, VmError> {
        // Cancellation poll: a spawned task checks the flag every
        // CANCEL_POLL_INTERVAL instructions, so `task_cancel` stops a runaway
        // task without waiting for it to reach a call boundary.
        const CANCEL_POLL_INTERVAL: u32 = 2048;
        let mut cancel_poll: u32 = 0;
        loop {
            cancel_poll = cancel_poll.wrapping_add(1);
            if cancel_poll >= CANCEL_POLL_INTERVAL {
                cancel_poll = 0;
                // Execution budget: charged in one batch per poll, so the hot
                // loop pays this only every CANCEL_POLL_INTERVAL instructions.
                // Exhaustion is fatal — no handler may swallow it.
                if let Some(budget) = &self.budget {
                    if !budget.charge(CANCEL_POLL_INTERVAL as i64) {
                        self.fail_fatal("execution budget exhausted");
                        continue;
                    }
                }
                // Wall-clock deadline (fatal) and heap cap (catchable), on
                // the same poll cadence as the budget.
                if self.error.is_none() && self.limits_fired() {
                    continue;
                }
                if crate::sched::current_task_cancelled() {
                    self.fail("task cancelled");
                    continue;
                }
                // Cycle collection at the VM's periodic poll point — the VM's
                // analogue of the interpreter's statement boundary (the trigger
                // docs/GC.md's design specifies for both engines). Without it a
                // VM program that allocates cyclic garbage in a loop leaks every
                // cell until process exit (the tree engine collects them; the
                // VM never did). Safe here: an instruction boundary holds every
                // live value as a strong `Value` reference (frame slots, Rust
                // locals), so each is an external root; `maybe_collect` itself
                // no-ops unless the allocation threshold is reached and this is
                // the only thread executing Spid3r code.
                crate::value::gc::maybe_collect();
            }
            if let Some(mut err) = self.error.take() {
                self.flush_pending_str();
                // Capture the runtime call stack while the frames are still
                // alive: this is the single funnel every VM error passes
                // through, so attaching the trace here covers all of them.
                if err.trace.is_empty() {
                    err.trace = self.capture_trace();
                }
                self.unwind(err)?;
                if self.error.is_some() {
                    continue;
                }
            }
            if self.jit_skip_next_entry {
                self.jit_skip_next_entry = false;
            } else if self.obs == 0
                && self.opt_enabled
                && self.frames.last().is_some_and(|f| f.captured.is_empty())
            {
                if let Some(res) = self.run_decoded_loop(&mut cancel_poll, CANCEL_POLL_INTERVAL) {
                    self.flush_pending_str();
                    return Ok(res);
                }
                if self.error.is_some() || cancel_poll >= CANCEL_POLL_INTERVAL {
                    continue;
                }
                self.jit_skip_next_entry = false;
            }
            let nf = self.frames.len() - 1;
            let mut ip = self.frames[nf].ip;
            // N2.1 dispatch-prelude trim. With no observer attached, the ip
            // read above feeds the fetch directly — nothing between them can
            // move `ip`, so one inst_ip write replaces the write / re-read /
            // write sequence. With any observer attached (--prof /
            // --coverage / debug stepping) the exact original sequence below
            // runs, so observer behaviour (prof counts, coverage line hits,
            // pause/step location) is unchanged. `obs` is maintained by the
            // three install paths.
            if self.obs == 0 {
                self.frames[nf].inst_ip = ip;
            } else {
                self.frames[nf].inst_ip = ip;
                // Debugger: may pause here (breakpoints, stepping). It runs
                // before the instruction so the paused location is what is
                // about to run. The mask bits are equivalent to the
                // corresponding Option checks — `refresh_obs` is the only
                // writer and every install path calls it.
                if self.obs & OBS_DEBUG != 0 {
                    self.flush_pending_str();
                    self.debug_hook()?;
                }
                if self.obs & OBS_COVERAGE != 0 {
                    self.coverage_hit();
                }
                ip = self.frames[nf].ip;
                self.frames[nf].inst_ip = ip;
            }
            // Bounds-checked fetch (audit A-8): `validate_chunk` rejects chunks
            // that can fall off the end, but a corrupt `.matrixc` (or a future
            // opcode whose length changes) must still fail as a clean VM error
            // instead of panicking the host on `code[ip]`.
            let b = match self.frames[nf].func.chunk.code.get(ip) {
                Some(&b) => b,
                None => {
                    let len = self.frames[nf].func.chunk.code.len();
                    self.fail(format!(
                        "instruction pointer {} is outside the code section ({} bytes)",
                        ip, len
                    ));
                    continue;
                }
            };
            let op: OpCode = match OpCode::from_u8(b) {
                Some(o) => o,
                None => {
                    self.fail(format!("invalid opcode 0x{:02x} at offset {}", b, ip));
                    continue;
                }
            };
            if self.obs & OBS_PROF != 0 {
                if let Some(p) = self.prof.as_mut() {
                    p.count(b);
                    if matches!(
                        op,
                        OpCode::Closure
                            | OpCode::Construct
                            | OpCode::Class
                            | OpCode::Spawn
                            | OpCode::ForEachInit
                    ) {
                        let sp = self.frames[nf].func.chunk.span_at(ip);
                        p.record_alloc(&sp);
                    }
                }
            }
            match op {
                OpCode::Constant => {
                    let idx = self.code_u16(nf, ip + 1) as usize;
                    // Phase 1 fused superinstruction C. Excluded whenever an
                    // observer must see the individual opcodes (--prof
                    // counts, --coverage line hits, debug stepping), when a
                    // captured upvalue could change GetLocal's behavior, or
                    // when a pending string builder needs its generic flush.
                    // `continue` returns to the loop head so the 2048-dispatch
                    // budget / wall / heap / cancel / GC cadence is unchanged.
                    if self.opt_enabled
                        && self.debug.is_none()
                        && self.prof.is_none()
                        && self.coverage.is_none()
                        && self.pending_str.is_none()
                        && self.frames[nf].captured.is_empty()
                    {
                        if let Some(next) = self.try_fused_prefix_string(nf, ip, idx) {
                            self.frames[nf].ip = next;
                            continue;
                        }
                    }
                    let v = self.const_at(nf, idx);
                    self.frames[nf].ip = ip + 3;
                    self.reg_stack.push(v);
                }
                OpCode::Null => {
                    self.frames[nf].ip = ip + 1;
                    self.reg_stack.push(Value::Null);
                }
                OpCode::True => {
                    self.frames[nf].ip = ip + 1;
                    self.reg_stack.push(Value::Bool(true));
                }
                OpCode::False => {
                    self.frames[nf].ip = ip + 1;
                    self.reg_stack.push(Value::Bool(false));
                }
                OpCode::None => {
                    self.frames[nf].ip = ip + 1;
                    self.reg_stack.push(Value::Option(None));
                }
                OpCode::Pop => {
                    self.frames[nf].ip = ip + 1;
                    let _ = self.pop_top();
                    self.close_dropped_forin_gens(nf);
                }
                OpCode::GetLocal => {
                    let slot = self.code_u8(nf, ip + 1) as usize;
                    // The `GetLocal a; GetLocal b; Less; JumpIfFalse` and
                    // `GetLocal a; GetLocal b; Add; SetLocal; Pop` patterns
                    // below are runtime fusions, exactly like the Phase 1
                    // prefix peeks. They therefore obey the SAME gate: they
                    // are taken only on the default optimized path
                    // (`opt_enabled`), never under `--prof` / `--coverage`
                    // and never under the debugger. Before this gate existed
                    // they ran under `--prof`, so the profiler counted a
                    // fused pair as ONE instruction and silently under-counted
                    // the original opcode sequence by ~23%. Instrumentation
                    // now observes every original opcode, which is what
                    // `tests/engine_matrix.rs` pins.
                    if self.opt_enabled
                        && self.debug.is_none()
                        && self.prof.is_none()
                        && self.coverage.is_none()
                        && (self.frames[nf].captured.is_empty()
                            || !UPVALUE_MUTATED.load(std::sync::atomic::Ordering::Relaxed))
                    {
                        let code = &self.frames[nf].func.chunk.code;
                        if let Some(&next_op) = code.get(ip + 2) {
                            if next_op == OpCode::GetLocal as u8 {
                                let slot_b = code[ip + 3] as usize;
                                if let Some(&op2) = code.get(ip + 4) {
                                    if (op2 == OpCode::Less as u8
                                        || op2 == OpCode::LessEq as u8
                                        || op2 == OpCode::Greater as u8
                                        || op2 == OpCode::GreaterEq as u8
                                        || op2 == OpCode::Equal as u8
                                        || op2 == OpCode::NotEqual as u8)
                                        && matches!(
                                            code.get(ip + 5),
                                            Some(&b)
                                                if b == OpCode::JumpIfFalse as u8
                                                    || b == OpCode::JumpIfTrue as u8
                                        )
                                    {
                                        // `rotate_loops` moves the `while`
                                        // condition to the bottom of the
                                        // body, so the emitted jump is
                                        // JumpIfTrue (back to the body)
                                        // rather than JumpIfFalse (exit).
                                        // Fuse both polarities here across all
                                        // integer comparisons.
                                        let inverted =
                                            code.get(ip + 5) == Some(&(OpCode::JumpIfTrue as u8));
                                        if let (Some(&Value::Int(a)), Some(&Value::Int(b))) = (
                                            self.reg_stack.get(self.frames[nf].slot_base + (slot)),
                                            self.reg_stack
                                                .get(self.frames[nf].slot_base + (slot_b)),
                                        ) {
                                            if let (Some(&lo), Some(&hi)) =
                                                (code.get(ip + 6), code.get(ip + 7))
                                            {
                                                let off = i16::from_le_bytes([lo, hi]);
                                                let cond = if op2 == OpCode::Less as u8 {
                                                    a < b
                                                } else if op2 == OpCode::LessEq as u8 {
                                                    a <= b
                                                } else if op2 == OpCode::Greater as u8 {
                                                    a > b
                                                } else if op2 == OpCode::GreaterEq as u8 {
                                                    a >= b
                                                } else if op2 == OpCode::Equal as u8 {
                                                    a == b
                                                } else {
                                                    a != b
                                                };
                                                // JumpIfFalse jumps when the
                                                // condition is FALSE;
                                                // JumpIfTrue when TRUE.
                                                let take_branch = cond == inverted;
                                                let next = if !take_branch {
                                                    Some(ip + 8)
                                                } else {
                                                    let t = (ip + 8) as i64 + off as i64;
                                                    (t >= 0 && (t as usize) < code.len())
                                                        .then_some(t as usize)
                                                };
                                                // An out-of-range target must
                                                // fall through so generic
                                                // dispatch emits "invalid jump
                                                // target", not an ip error.
                                                if let Some(next) = next {
                                                    self.frames[nf].ip = next;
                                                    continue;
                                                }
                                            }
                                        }
                                    } else if (op2 == OpCode::Add as u8
                                        || op2 == OpCode::Sub as u8
                                        || op2 == OpCode::Mul as u8
                                        || op2 == OpCode::Div as u8
                                        || op2 == OpCode::Mod as u8)
                                        && code.get(ip + 5) == Some(&(OpCode::SetLocal as u8))
                                        && code.get(ip + 7) == Some(&(OpCode::Pop as u8))
                                    {
                                        let dst = code[ip + 6] as usize;
                                        // VM-1 + VM-2: Batched unboxed `i64`
                                        // accumulator range loop:
                                        //   s = s + i; i = i + 1; while i < n
                                        if op2 == OpCode::Add as u8
                                            && dst == slot
                                            && slot != slot_b
                                            && self.pending_str.is_none()
                                            && ip + 25 <= code.len()
                                            && code[ip + 8] == OpCode::GetLocal as u8
                                            && code[ip + 9] as usize == slot_b
                                            && code[ip + 10] == OpCode::Constant as u8
                                            && code[ip + 13] == OpCode::Add as u8
                                            && code[ip + 14] == OpCode::SetLocal as u8
                                            && code[ip + 15] as usize == slot_b
                                            && code[ip + 16] == OpCode::Pop as u8
                                            && code[ip + 17] == OpCode::GetLocal as u8
                                            && code[ip + 18] as usize == slot_b
                                            && code[ip + 19] == OpCode::GetLocal as u8
                                            && code[ip + 21] == OpCode::Less as u8
                                            && code[ip + 22] == OpCode::JumpIfTrue as u8
                                            && i16::from_le_bytes([code[ip + 23], code[ip + 24]])
                                                == -25
                                        {
                                            let slot_n = code[ip + 20] as usize;
                                            let step_cidx =
                                                u16::from_le_bytes([code[ip + 11], code[ip + 12]])
                                                    as usize;
                                            if slot_n != slot
                                                && slot_n != slot_b
                                                && matches!(
                                                    self.frames[nf]
                                                        .func
                                                        .chunk
                                                        .constants
                                                        .get(step_cidx),
                                                    Some(Value::Int(1))
                                                )
                                            {
                                                if let (
                                                    Some(&Value::Int(mut s_cur)),
                                                    Some(&Value::Int(mut i_cur)),
                                                    Some(&Value::Int(n_lim)),
                                                ) = (
                                                    self.reg_stack
                                                        .get(self.frames[nf].slot_base + (slot)),
                                                    self.reg_stack
                                                        .get(self.frames[nf].slot_base + (slot_b)),
                                                    self.reg_stack
                                                        .get(self.frames[nf].slot_base + (slot_n)),
                                                ) {
                                                    let mut steps = 0u32;
                                                    while steps < 64 {
                                                        let (Some(ns), Some(ni)) = (
                                                            s_cur.checked_add(i_cur),
                                                            i_cur.checked_add(1),
                                                        ) else {
                                                            break;
                                                        };
                                                        s_cur = ns;
                                                        i_cur = ni;
                                                        steps += 1;
                                                        if i_cur >= n_lim {
                                                            break;
                                                        }
                                                    }
                                                    if steps > 0 {
                                                        self.reg_stack
                                                            [self.frames[nf].slot_base + slot] =
                                                            Value::Int(s_cur);
                                                        self.reg_stack
                                                            [self.frames[nf].slot_base + slot_b] =
                                                            Value::Int(i_cur);
                                                        self.frames[nf].ip = if i_cur < n_lim {
                                                            ip
                                                        } else {
                                                            ip + 25
                                                        };
                                                        continue;
                                                    }
                                                }
                                            }
                                        }
                                        // N3 back-edge fold, computed BEFORE the
                                        // mutable slot write so the immutable
                                        // `code` borrow never overlaps it: fold
                                        // the loop-back-edge Jump into the fused
                                        // increment (identical semantics — Jump
                                        // is unconditional and pure ip; an
                                        // out-of-bounds target leaves `next`
                                        // before the Jump so the generic handler
                                        // produces its exact "invalid jump
                                        // target").
                                        let folded: Option<usize> = {
                                            let n0 = ip + 8;
                                            if code.get(n0) == Some(&(OpCode::Jump as u8)) {
                                                match (code.get(n0 + 1), code.get(n0 + 2)) {
                                                    (Some(&lo), Some(&hi)) => {
                                                        let t = (n0 as i64 + 3)
                                                            + i16::from_le_bytes([lo, hi]) as i64;
                                                        (t >= 0 && (t as usize) < code.len())
                                                            .then_some(t as usize)
                                                    }
                                                    _ => None,
                                                }
                                            } else {
                                                None
                                            }
                                        };
                                        if let (Some(&Value::Int(a)), Some(&Value::Int(b))) = (
                                            self.reg_stack.get(self.frames[nf].slot_base + (slot)),
                                            self.reg_stack
                                                .get(self.frames[nf].slot_base + (slot_b)),
                                        ) {
                                            if dst
                                                < (self.reg_stack.len() - self.frames[nf].slot_base)
                                            {
                                                // Same mapping as the
                                                // GetLocal+Constant write-back
                                                // arm below, and as the generic
                                                // OpCode::Sub/Mul/Div/Mod arms:
                                                // checked_* for + - * / %, so
                                                // i64::MIN % -1 overflows like
                                                // i64::MIN / -1. Anything else
                                                // falls through so the generic
                                                // path raises the identical
                                                // error.
                                                let computed: Option<i64> =
                                                    if op2 == OpCode::Add as u8 {
                                                        a.checked_add(b)
                                                    } else if op2 == OpCode::Sub as u8 {
                                                        a.checked_sub(b)
                                                    } else if op2 == OpCode::Mul as u8 {
                                                        a.checked_mul(b)
                                                    } else if op2 == OpCode::Div as u8 {
                                                        if b != 0 {
                                                            a.checked_div(b)
                                                        } else {
                                                            None
                                                        }
                                                    } else if b != 0 {
                                                        a.checked_rem(b)
                                                    } else {
                                                        None
                                                    };
                                                if let Some(v) = computed {
                                                    if self.pending_str.as_ref().is_some_and(
                                                        |&(pf, ps, _)| pf == nf && ps == dst,
                                                    ) {
                                                        self.pending_str = None;
                                                    }
                                                    if let Some(Some(c)) =
                                                        self.frames[nf].captured.get(dst)
                                                    {
                                                        *crate::value::lock_ref(c) = Value::Int(v);
                                                    }
                                                    self.reg_stack
                                                        [self.frames[nf].slot_base + dst] =
                                                        Value::Int(v);
                                                    self.frames[nf].ip = folded.unwrap_or(ip + 8);
                                                    continue;
                                                }
                                            }
                                        }
                                        // W3.2: extend the pending-string
                                        // append to the two-local shape
                                        // (`s = s + t`).
                                        else if op2 == OpCode::Add as u8
                                            && dst == slot
                                            && slot_b != slot
                                        {
                                            if self.pending_str.as_ref().is_some_and(
                                                |&(pf, ps, _)| pf == nf && ps == slot_b,
                                            ) {
                                                self.flush_pending_str();
                                            }
                                            if let (Some(Value::Str(lhs)), Some(Value::Str(rhs))) = (
                                                self.reg_stack
                                                    .get(self.frames[nf].slot_base + (slot)),
                                                self.reg_stack
                                                    .get(self.frames[nf].slot_base + (slot_b)),
                                            ) {
                                                let (lhs, rhs) = (lhs.clone(), rhs.clone());
                                                if self.pending_str.as_ref().is_some_and(
                                                    |&(pf, ps, _)| pf == nf && ps == slot,
                                                ) {
                                                    let append_res =
                                                        if let Some((_, _, ref mut buf)) =
                                                            self.pending_str
                                                        {
                                                            crate::budget::append_string_checked(
                                                                buf, &rhs,
                                                            )
                                                        } else {
                                                            Ok(())
                                                        };
                                                    match append_res {
                                                        Ok(()) => {
                                                            self.frames[nf].ip =
                                                                folded.unwrap_or(ip + 8);
                                                            continue;
                                                        }
                                                        Err(m) => {
                                                            self.pending_str = None;
                                                            self.frames[nf].ip = ip + 5;
                                                            self.fail(m);
                                                            continue;
                                                        }
                                                    }
                                                }
                                                self.flush_pending_str();
                                                match crate::budget::concat_strings_checked(
                                                    &lhs, &rhs,
                                                ) {
                                                    Ok(buf) => {
                                                        self.pending_str = Some((nf, slot, buf));
                                                        self.frames[nf].ip =
                                                            folded.unwrap_or(ip + 8);
                                                        continue;
                                                    }
                                                    Err(m) => {
                                                        self.frames[nf].ip = ip + 5;
                                                        self.fail(m);
                                                        continue;
                                                    }
                                                }
                                            }
                                        }
                                    } else if op2 == OpCode::IndexGet as u8
                                        && self.pending_str.is_none()
                                    {
                                        // VM-1: Fused `GetLocal(arr) + GetLocal(idx) + IndexGet`
                                        // (+ optional `Add; SetLocal dst; Pop`).
                                        let elem: Option<Value> = match (
                                            self.reg_stack.get(self.frames[nf].slot_base + (slot)),
                                            self.reg_stack
                                                .get(self.frames[nf].slot_base + (slot_b)),
                                        ) {
                                            (Some(Value::Map(m)), Some(Value::Str(k))) => {
                                                let guard = crate::value::lock_ref(m);
                                                guard.get_str(k.as_ref()).cloned()
                                            }
                                            (Some(Value::Map(m)), Some(Value::Int(n))) => {
                                                let guard = crate::value::lock_ref(m);
                                                guard.get_int(*n).cloned()
                                            }
                                            (
                                                Some(Value::List(d) | Value::VecDyn(d)),
                                                Some(Value::Int(n)),
                                            ) => {
                                                let guard = crate::value::lock_ref(d);
                                                let len = guard.len();
                                                let resolved =
                                                    if *n < 0 { len as i64 + *n } else { *n };
                                                if resolved >= 0 && (resolved as usize) < len {
                                                    guard.get(resolved as usize)
                                                } else {
                                                    None
                                                }
                                            }
                                            _ => None,
                                        };
                                        if let Some(val) = elem {
                                            if let Value::Int(v_int) = val {
                                                if code.get(ip + 5) == Some(&(OpCode::Add as u8))
                                                    && code.get(ip + 6)
                                                        == Some(&(OpCode::SetLocal as u8))
                                                    && code.get(ip + 8)
                                                        == Some(&(OpCode::Pop as u8))
                                                {
                                                    let dst = code[ip + 7] as usize;
                                                    let slen = self.reg_stack.len()
                                                        - self.frames[nf].slot_base;
                                                    if slen > 0 && dst < slen - 1 {
                                                        if let Some(&Value::Int(acc_int)) = (self
                                                            .reg_stack
                                                            .len()
                                                            > self.frames[nf].slot_base)
                                                            .then(|| self.reg_stack.last().unwrap())
                                                        {
                                                            if let Some(sum) =
                                                                acc_int.checked_add(v_int)
                                                            {
                                                                (self.reg_stack.len()
                                                                    > self.frames[nf].slot_base)
                                                                    .then(|| {
                                                                        self.reg_stack
                                                                            .pop()
                                                                            .unwrap()
                                                                    });
                                                                self.reg_stack[self.frames[nf]
                                                                    .slot_base
                                                                    + dst] = Value::Int(sum);
                                                                self.frames[nf].ip = ip + 9;
                                                                continue;
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            self.reg_stack.push(val);
                                            self.frames[nf].ip = ip + 5;
                                            continue;
                                        }
                                    } else if op2 == OpCode::Invoke as u8
                                        && self.pending_str.is_none()
                                        && ip + 8 < code.len()
                                    {
                                        // VM-1: Fused `GetLocal(xs) + GetLocal(v) + Invoke("push", 1) + Pop`
                                        // and `GetLocal(acc) + GetLocal(xs) + Invoke("pop", 0) + Add + SetLocal(acc) + Pop`.
                                        let m_idx = u16::from_le_bytes([code[ip + 5], code[ip + 6]])
                                            as usize;
                                        let argc = code[ip + 7];
                                        if argc == 1 && code[ip + 8] == OpCode::Pop as u8 {
                                            let is_push = matches!(
                                                self.frames[nf].func.chunk.constants.get(m_idx),
                                                Some(Value::Str(s)) if s.as_ref() == "push"
                                            );
                                            if is_push {
                                                let pushed = match (
                                                    self.reg_stack
                                                        .get(self.frames[nf].slot_base + (slot)),
                                                    self.reg_stack
                                                        .get(self.frames[nf].slot_base + (slot_b)),
                                                ) {
                                                    (
                                                        Some(Value::List(d) | Value::VecDyn(d)),
                                                        Some(v),
                                                    ) => {
                                                        let d = d.clone();
                                                        let v = v.clone();
                                                        let non_scalar = !crate::value::collections::seq::is_non_recursive_scalar(&v);
                                                        if non_scalar {
                                                            crate::value::collections::seq::track_if_untracked(&v);
                                                        }
                                                        let push_res = {
                                                            let mut g = crate::value::lock_ref(&d);
                                                            let nt =
                                                                non_scalar && g.needs_track_for(&v);
                                                            g.try_push_item(v).map(|()| nt)
                                                        };
                                                        match push_res {
                                                            Ok(track_self) => {
                                                                if track_self {
                                                                    crate::value::gc::track(d);
                                                                }
                                                                Ok(true)
                                                            }
                                                            Err(msg) => Err(msg),
                                                        }
                                                    }
                                                    _ => Ok(false),
                                                };
                                                match pushed {
                                                    Ok(true) => {
                                                        self.frames[nf].ip = ip + 9;
                                                        continue;
                                                    }
                                                    Ok(false) => {}
                                                    Err(msg) => {
                                                        self.frames[nf].ip = ip + 4;
                                                        self.fail(msg);
                                                        continue;
                                                    }
                                                }
                                            }
                                        } else if argc == 0
                                            && ip + 11 < code.len()
                                            && code[ip + 8] == OpCode::Add as u8
                                            && code[ip + 9] == OpCode::SetLocal as u8
                                            && code[ip + 10] as usize == slot
                                            && code[ip + 11] == OpCode::Pop as u8
                                        {
                                            let is_pop = matches!(
                                                self.frames[nf].func.chunk.constants.get(m_idx),
                                                Some(Value::Str(s)) if s.as_ref() == "pop"
                                            );
                                            if is_pop {
                                                let folded_pop: Option<usize> = {
                                                    let n0 = ip + 12;
                                                    if code.get(n0) == Some(&(OpCode::Jump as u8)) {
                                                        match (code.get(n0 + 1), code.get(n0 + 2)) {
                                                            (Some(&lo), Some(&hi)) => {
                                                                let t = (n0 as i64 + 3)
                                                                    + i16::from_le_bytes([lo, hi])
                                                                        as i64;
                                                                (t >= 0
                                                                    && (t as usize) < code.len())
                                                                .then_some(t as usize)
                                                            }
                                                            _ => None,
                                                        }
                                                    } else {
                                                        None
                                                    }
                                                };
                                                let new_acc = match (
                                                    self.reg_stack
                                                        .get(self.frames[nf].slot_base + (slot)),
                                                    self.reg_stack
                                                        .get(self.frames[nf].slot_base + (slot_b)),
                                                ) {
                                                    (
                                                        Some(&Value::Int(acc)),
                                                        Some(Value::List(d) | Value::VecDyn(d)),
                                                    ) => {
                                                        let mut guard = crate::value::lock_ref(d);
                                                        match guard.last() {
                                                            Some(Value::Int(last_i)) => {
                                                                if let Some(sum) =
                                                                    acc.checked_add(last_i)
                                                                {
                                                                    guard.pop_item();
                                                                    Some(sum)
                                                                } else {
                                                                    None
                                                                }
                                                            }
                                                            _ => None,
                                                        }
                                                    }
                                                    _ => None,
                                                };
                                                if let Some(sum) = new_acc {
                                                    self.reg_stack
                                                        [self.frames[nf].slot_base + slot] =
                                                        Value::Int(sum);
                                                    self.frames[nf].ip =
                                                        folded_pop.unwrap_or(ip + 12);
                                                    continue;
                                                }
                                            }
                                        }
                                    // Phase 1 fused superinstructions.
                                    // A: GetLocal a; GetLocal b; Mul;
                                    //    GetLocal c; LessEq; JumpIfFalse off
                                    //    (e.g. `while d * d <= n`). 11 bytes.
                                    } else if op2 == OpCode::Mul as u8
                                        && self.prof.is_none()
                                        && self.coverage.is_none()
                                        && self.pending_str.is_none()
                                        && code.get(ip + 5) == Some(&(OpCode::GetLocal as u8))
                                        && code.get(ip + 7) == Some(&(OpCode::LessEq as u8))
                                        && matches!(
                                            code.get(ip + 8),
                                            Some(&b)
                                                if b == OpCode::JumpIfFalse as u8
                                                    || b == OpCode::JumpIfTrue as u8
                                        )
                                    {
                                        let inverted =
                                            code.get(ip + 8) == Some(&(OpCode::JumpIfTrue as u8));
                                        if let (Some(&sc), Some(&lo), Some(&hi)) =
                                            (code.get(ip + 6), code.get(ip + 9), code.get(ip + 10))
                                        {
                                            let slot_c = sc as usize;
                                            if let (
                                                Some(&Value::Int(a)),
                                                Some(&Value::Int(b)),
                                                Some(&Value::Int(c)),
                                            ) = (
                                                self.reg_stack
                                                    .get(self.frames[nf].slot_base + (slot)),
                                                self.reg_stack
                                                    .get(self.frames[nf].slot_base + (slot_b)),
                                                self.reg_stack
                                                    .get(self.frames[nf].slot_base + (slot_c)),
                                            ) {
                                                // Mirrors generic Mul (:1392).
                                                // None => fall through so
                                                // vm_eval_binary raises the
                                                // identical overflow error.
                                                if let Some(prod) = a.checked_mul(b) {
                                                    // JumpIfFalse jumps when
                                                    // the condition is FALSE;
                                                    // JumpIfTrue when TRUE.
                                                    let take_branch = (prod <= c) == inverted;
                                                    let next = if !take_branch {
                                                        Some(ip + 11)
                                                    } else {
                                                        let off = i16::from_le_bytes([lo, hi]);
                                                        let t = (ip + 11) as i64 + off as i64;
                                                        (t >= 0 && (t as usize) < code.len())
                                                            .then_some(t as usize)
                                                    };
                                                    // An out-of-range target
                                                    // must fall through so
                                                    // generic dispatch emits
                                                    // "invalid jump target",
                                                    // not an ip error.
                                                    if let Some(next) = next {
                                                        self.frames[nf].ip = next;
                                                        continue;
                                                    }
                                                }
                                            }
                                        }
                                    // B: GetLocal a; GetLocal b; Mod;
                                    //    Constant k; Equal; JumpIfFalse off
                                    //    (e.g. `if n % d == 0`). 12 bytes.
                                    } else if op2 == OpCode::Mod as u8
                                        && self.prof.is_none()
                                        && self.coverage.is_none()
                                        && self.pending_str.is_none()
                                        && code.get(ip + 5) == Some(&(OpCode::Constant as u8))
                                        && code.get(ip + 8) == Some(&(OpCode::Equal as u8))
                                        && code.get(ip + 9) == Some(&(OpCode::JumpIfFalse as u8))
                                    {
                                        if let (Some(&c0), Some(&c1), Some(&lo), Some(&hi)) = (
                                            code.get(ip + 6),
                                            code.get(ip + 7),
                                            code.get(ip + 10),
                                            code.get(ip + 11),
                                        ) {
                                            let cidx = u16::from_le_bytes([c0, c1]) as usize;
                                            if let (
                                                Some(&Value::Int(a)),
                                                Some(&Value::Int(b)),
                                                Some(&Value::Int(k)),
                                            ) = (
                                                self.reg_stack
                                                    .get(self.frames[nf].slot_base + (slot)),
                                                self.reg_stack
                                                    .get(self.frames[nf].slot_base + (slot_b)),
                                                self.frames[nf].func.chunk.constants.get(cidx),
                                            ) {
                                                // checked_rem (NOT a new
                                                // wrapping_* call site): None
                                                // on b == 0 or MIN % -1 falls
                                                // through to generic Mod, which
                                                // yields the exact error or the
                                                // exact wrapping_rem result.
                                                if let Some(rem) = a.checked_rem(b) {
                                                    let off = i16::from_le_bytes([lo, hi]);
                                                    let next = if rem == k {
                                                        Some(ip + 12)
                                                    } else {
                                                        let t = (ip + 12) as i64 + off as i64;
                                                        (t >= 0 && (t as usize) < code.len())
                                                            .then_some(t as usize)
                                                    };
                                                    if let Some(next) = next {
                                                        self.frames[nf].ip = next;
                                                        continue;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            } else if next_op == OpCode::Constant as u8 && ip + 5 < code.len() {
                                let cidx =
                                    u16::from_le_bytes([code[ip + 3], code[ip + 4]]) as usize;
                                let op2 = code[ip + 5];
                                if (op2 == OpCode::Add as u8
                                    || op2 == OpCode::Sub as u8
                                    || op2 == OpCode::Mul as u8
                                    || op2 == OpCode::Div as u8
                                    || op2 == OpCode::Mod as u8)
                                    && code.get(ip + 6) == Some(&(OpCode::SetLocal as u8))
                                    && code.get(ip + 8) == Some(&(OpCode::Pop as u8))
                                {
                                    let dst = code[ip + 7] as usize;
                                    // N3 back-edge fold, computed BEFORE the
                                    // mutable slot write (same rationale as the
                                    // GetLocal+Add arm above): fold the
                                    // loop-back-edge Jump into the fused
                                    // increment; an out-of-bounds target leaves
                                    // `next` before the Jump so the generic
                                    // handler produces its exact error.
                                    let folded: Option<usize> = {
                                        let n0 = ip + 9;
                                        if code.get(n0) == Some(&(OpCode::Jump as u8)) {
                                            match (code.get(n0 + 1), code.get(n0 + 2)) {
                                                (Some(&lo), Some(&hi)) => {
                                                    let t = (n0 as i64 + 3)
                                                        + i16::from_le_bytes([lo, hi]) as i64;
                                                    (t >= 0 && (t as usize) < code.len())
                                                        .then_some(t as usize)
                                                }
                                                _ => None,
                                            }
                                        } else {
                                            None
                                        }
                                    };
                                    if let (Some(&Value::Int(a)), Some(&Value::Int(b))) = (
                                        self.reg_stack.get(self.frames[nf].slot_base + (slot)),
                                        self.frames[nf].func.chunk.constants.get(cidx),
                                    ) {
                                        if dst < (self.reg_stack.len() - self.frames[nf].slot_base)
                                        {
                                            // Each op reproduces its generic
                                            // handler exactly (OpCode::Sub /
                                            // Mul / Div / Mod below):
                                            // checked_* for + - * / % (so
                                            // i64::MIN % -1 overflows like
                                            // i64::MIN / -1). None, or a zero
                                            // divisor, falls through to generic
                                            // dispatch so overflow / division
                                            // by zero raise the identical error.
                                            let computed: Option<i64> = if op2 == OpCode::Add as u8
                                            {
                                                a.checked_add(b)
                                            } else if op2 == OpCode::Sub as u8 {
                                                a.checked_sub(b)
                                            } else if op2 == OpCode::Mul as u8 {
                                                a.checked_mul(b)
                                            } else if op2 == OpCode::Div as u8 {
                                                if b != 0 {
                                                    a.checked_div(b)
                                                } else {
                                                    None
                                                }
                                            } else if b != 0 {
                                                a.checked_rem(b)
                                            } else {
                                                None
                                            };
                                            if let Some(v) = computed {
                                                if self.pending_str.as_ref().is_some_and(
                                                    |&(pf, ps, _)| pf == nf && ps == dst,
                                                ) {
                                                    self.pending_str = None;
                                                }
                                                // VM-1: `IncLocalJumpIfLess` — fold rotated
                                                // loop back-edge `[Pop..]; GetLocal dst;
                                                // (GetLocal lim | Constant lim); Less; JumpIfTrue off`
                                                // directly into the increment.
                                                if folded.is_none()
                                                    && dst == slot
                                                    && self.pending_str.is_none()
                                                {
                                                    let n0 = ip + 9;
                                                    let mut p = n0;
                                                    while p < n0 + 4
                                                        && code.get(p) == Some(&(OpCode::Pop as u8))
                                                    {
                                                        p += 1;
                                                    }
                                                    let pops = p - n0;
                                                    let slen = self.reg_stack.len()
                                                        - self.frames[nf].slot_base;
                                                    if slen >= pops
                                                        && dst < slen - pops
                                                        && code.get(p)
                                                            == Some(&(OpCode::GetLocal as u8))
                                                        && code.get(p + 1) == Some(&(dst as u8))
                                                    {
                                                        if code.get(p + 2)
                                                            == Some(&(OpCode::GetLocal as u8))
                                                            && code.get(p + 4)
                                                                == Some(&(OpCode::Less as u8))
                                                            && code.get(p + 5)
                                                                == Some(&(OpCode::JumpIfTrue as u8))
                                                        {
                                                            if let (
                                                                Some(&lim_s),
                                                                Some(&lo),
                                                                Some(&hi),
                                                            ) = (
                                                                code.get(p + 3),
                                                                code.get(p + 6),
                                                                code.get(p + 7),
                                                            ) {
                                                                let lim_slot = lim_s as usize;
                                                                if lim_slot < slen - pops {
                                                                    let lim_opt = if lim_slot == dst
                                                                    {
                                                                        Some(v)
                                                                    } else {
                                                                        match self.reg_stack.get(
                                                                            self.frames[nf]
                                                                                .slot_base
                                                                                + lim_slot,
                                                                        ) {
                                                                            Some(&Value::Int(
                                                                                l,
                                                                            )) => Some(l),
                                                                            _ => None,
                                                                        }
                                                                    };
                                                                    if let Some(lim) = lim_opt {
                                                                        let off =
                                                                            i16::from_le_bytes([
                                                                                lo, hi,
                                                                            ]);
                                                                        let next = if v < lim {
                                                                            let t = (p + 8) as i64
                                                                                + off as i64;
                                                                            (t >= 0
                                                                                && (t as usize)
                                                                                    < code.len())
                                                                            .then_some(t as usize)
                                                                        } else {
                                                                            Some(p + 8)
                                                                        };
                                                                        if let Some(next_ip) = next
                                                                        {
                                                                            if pops > 0 {
                                                                                let fb_t = self
                                                                                    .frames[nf]
                                                                                    .slot_base;
                                                                                self.reg_stack
                                                                                    .truncate(
                                                                                        fb_t + slen
                                                                                            - pops,
                                                                                    );
                                                                            }
                                                                            if let Some(Some(cap)) =
                                                                                self.frames[nf]
                                                                                    .captured
                                                                                    .get(dst)
                                                                            {
                                                                                *crate::value::lock_ref(cap) =
                                                                                    Value::Int(v);
                                                                            }
                                                                            self.reg_stack[self
                                                                                .frames[nf]
                                                                                .slot_base
                                                                                + dst] =
                                                                                Value::Int(v);
                                                                            self.frames[nf].ip =
                                                                                next_ip;
                                                                            continue;
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        } else if code.get(p + 2)
                                                            == Some(&(OpCode::Constant as u8))
                                                            && code.get(p + 5)
                                                                == Some(&(OpCode::Less as u8))
                                                            && code.get(p + 6)
                                                                == Some(&(OpCode::JumpIfTrue as u8))
                                                        {
                                                            if let (
                                                                Some(&c0),
                                                                Some(&c1),
                                                                Some(&lo),
                                                                Some(&hi),
                                                            ) = (
                                                                code.get(p + 3),
                                                                code.get(p + 4),
                                                                code.get(p + 7),
                                                                code.get(p + 8),
                                                            ) {
                                                                let lim_cidx =
                                                                    u16::from_le_bytes([c0, c1])
                                                                        as usize;
                                                                if let Some(&Value::Int(lim)) = self
                                                                    .frames[nf]
                                                                    .func
                                                                    .chunk
                                                                    .constants
                                                                    .get(lim_cidx)
                                                                {
                                                                    let off = i16::from_le_bytes([
                                                                        lo, hi,
                                                                    ]);
                                                                    let next = if v < lim {
                                                                        let t = (p + 9) as i64
                                                                            + off as i64;
                                                                        (t >= 0
                                                                            && (t as usize)
                                                                                < code.len())
                                                                        .then_some(t as usize)
                                                                    } else {
                                                                        Some(p + 9)
                                                                    };
                                                                    if let Some(next_ip) = next {
                                                                        if pops > 0 {
                                                                            let fb_t = self.frames
                                                                                [nf]
                                                                                .slot_base;
                                                                            self.reg_stack
                                                                                .truncate(
                                                                                    fb_t + slen
                                                                                        - pops,
                                                                                );
                                                                        }
                                                                        if let Some(Some(cap)) =
                                                                            self.frames[nf]
                                                                                .captured
                                                                                .get(dst)
                                                                        {
                                                                            *crate::value::lock_ref(
                                                                                cap,
                                                                            ) = Value::Int(v);
                                                                        }
                                                                        self.reg_stack[self
                                                                            .frames[nf]
                                                                            .slot_base
                                                                            + dst] = Value::Int(v);
                                                                        self.frames[nf].ip =
                                                                            next_ip;
                                                                        continue;
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                                if let Some(Some(cap)) =
                                                    self.frames[nf].captured.get(dst)
                                                {
                                                    *crate::value::lock_ref(cap) = Value::Int(v);
                                                }
                                                self.reg_stack[self.frames[nf].slot_base + dst] =
                                                    Value::Int(v);
                                                self.frames[nf].ip = folded.unwrap_or(ip + 9);
                                                continue;
                                            }
                                        }
                                    } else if op2 == OpCode::Add as u8 && dst == slot {
                                        if let Some(Value::Str(rhs)) =
                                            self.frames[nf].func.chunk.constants.get(cidx).cloned()
                                        {
                                            if self
                                                .pending_str
                                                .as_ref()
                                                .is_some_and(|&(pf, ps, _)| pf == nf && ps == slot)
                                            {
                                                let append_res = if let Some((_, _, ref mut buf)) =
                                                    self.pending_str
                                                {
                                                    crate::budget::append_string_checked(buf, &rhs)
                                                } else {
                                                    Ok(())
                                                };
                                                match append_res {
                                                    Ok(()) => {
                                                        self.frames[nf].ip = ip + 9;
                                                        continue;
                                                    }
                                                    Err(m) => {
                                                        self.pending_str = None;
                                                        self.frames[nf].ip = ip + 6;
                                                        self.fail(m);
                                                        continue;
                                                    }
                                                }
                                            }
                                            self.flush_pending_str();
                                            if let Some(Value::Str(lhs)) = self
                                                .reg_stack
                                                .get(self.frames[nf].slot_base + (slot))
                                                .cloned()
                                            {
                                                match crate::budget::concat_strings_checked(
                                                    &lhs, &rhs,
                                                ) {
                                                    Ok(buf) => {
                                                        self.pending_str = Some((nf, slot, buf));
                                                        self.frames[nf].ip = ip + 9;
                                                        continue;
                                                    }
                                                    Err(m) => {
                                                        self.frames[nf].ip = ip + 6;
                                                        self.fail(m);
                                                        continue;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                } else if let (Some(&Value::Int(a)), Some(&Value::Int(b))) = (
                                    self.reg_stack.get(self.frames[nf].slot_base + (slot)),
                                    self.frames[nf].func.chunk.constants.get(cidx),
                                ) {
                                    if op2 == OpCode::Mul as u8 {
                                        if let Some(v) = a.checked_mul(b) {
                                            if code.get(ip + 6) == Some(&(OpCode::Constant as u8))
                                                && code.get(ip + 9) == Some(&(OpCode::Mod as u8))
                                            {
                                                let c2 = u16::from_le_bytes([
                                                    code[ip + 7],
                                                    code[ip + 8],
                                                ])
                                                    as usize;
                                                if let Some(&Value::Int(m)) =
                                                    self.frames[nf].func.chunk.constants.get(c2)
                                                {
                                                    if m != 0 {
                                                        if let Some(r) = v.checked_rem(m) {
                                                            self.frames[nf].ip = ip + 10;
                                                            self.reg_stack.push(Value::Int(r));
                                                            continue;
                                                        }
                                                    }
                                                }
                                            }
                                            self.frames[nf].ip = ip + 6;
                                            self.reg_stack.push(Value::Int(v));
                                            continue;
                                        }
                                    } else if op2 == OpCode::Div as u8 && b != 0 {
                                        if let Some(v) = a.checked_div(b) {
                                            self.frames[nf].ip = ip + 6;
                                            self.reg_stack.push(Value::Int(v));
                                            continue;
                                        }
                                    } else if op2 == OpCode::Mod as u8 && b != 0 {
                                        if let Some(r) = a.checked_rem(b) {
                                            self.frames[nf].ip = ip + 6;
                                            self.reg_stack.push(Value::Int(r));
                                            continue;
                                        }
                                    } else if op2 == OpCode::Sub as u8 {
                                        if let Some(v) = a.checked_sub(b) {
                                            self.frames[nf].ip = ip + 6;
                                            self.reg_stack.push(Value::Int(v));
                                            continue;
                                        }
                                    } else if op2 == OpCode::Add as u8 {
                                        if let Some(v) = a.checked_add(b) {
                                            self.frames[nf].ip = ip + 6;
                                            self.reg_stack.push(Value::Int(v));
                                            continue;
                                        }
                                    } else if (op2 == OpCode::Less as u8
                                        || op2 == OpCode::LessEq as u8
                                        || op2 == OpCode::Greater as u8
                                        || op2 == OpCode::GreaterEq as u8
                                        || op2 == OpCode::Equal as u8
                                        || op2 == OpCode::NotEqual as u8)
                                        && matches!(
                                            code.get(ip + 6),
                                            Some(&opc)
                                                if opc == OpCode::JumpIfFalse as u8
                                                    || opc == OpCode::JumpIfTrue as u8
                                        )
                                    {
                                        if let (Some(&lo), Some(&hi)) =
                                            (code.get(ip + 7), code.get(ip + 8))
                                        {
                                            let inverted = code.get(ip + 6)
                                                == Some(&(OpCode::JumpIfTrue as u8));
                                            let off = i16::from_le_bytes([lo, hi]);
                                            let cond = if op2 == OpCode::Less as u8 {
                                                a < b
                                            } else if op2 == OpCode::LessEq as u8 {
                                                a <= b
                                            } else if op2 == OpCode::Greater as u8 {
                                                a > b
                                            } else if op2 == OpCode::GreaterEq as u8 {
                                                a >= b
                                            } else if op2 == OpCode::Equal as u8 {
                                                a == b
                                            } else {
                                                a != b
                                            };
                                            let take_branch = cond == inverted;
                                            let next = if !take_branch {
                                                Some(ip + 9)
                                            } else {
                                                let t = (ip + 9) as i64 + off as i64;
                                                (t >= 0 && (t as usize) < code.len())
                                                    .then_some(t as usize)
                                            };
                                            if let Some(next) = next {
                                                self.frames[nf].ip = next;
                                                continue;
                                            }
                                        }
                                    }
                                }
                            } else if next_op == OpCode::Invoke as u8
                                && self.pending_str.is_none()
                                && ip + 12 < code.len()
                                && code[ip + 5] == 0
                                && code[ip + 6] == OpCode::Constant as u8
                                && code[ip + 9] == OpCode::Greater as u8
                                && matches!(
                                    code[ip + 10],
                                    b if b == OpCode::JumpIfFalse as u8
                                        || b == OpCode::JumpIfTrue as u8
                                )
                            {
                                // VM-1: Fused `GetLocal(xs) + Invoke("len", 0) + Constant(k) + Greater + JumpIfFalse/True`.
                                let m_idx =
                                    u16::from_le_bytes([code[ip + 3], code[ip + 4]]) as usize;
                                let c_idx =
                                    u16::from_le_bytes([code[ip + 7], code[ip + 8]]) as usize;
                                let is_len = matches!(
                                    self.frames[nf].func.chunk.constants.get(m_idx),
                                    Some(Value::Str(s)) if s.as_ref() == "len"
                                );
                                if is_len {
                                    if let (
                                        Some(Value::List(d) | Value::VecDyn(d)),
                                        Some(&Value::Int(k)),
                                    ) = (
                                        self.reg_stack.get(self.frames[nf].slot_base + (slot)),
                                        self.frames[nf].func.chunk.constants.get(c_idx),
                                    ) {
                                        let len = crate::value::lock_ref(d).len() as i64;
                                        let inverted = code[ip + 10] == OpCode::JumpIfTrue as u8;
                                        let off =
                                            i16::from_le_bytes([code[ip + 11], code[ip + 12]]);
                                        let take_branch = (len > k) == inverted;
                                        let next = if !take_branch {
                                            Some(ip + 13)
                                        } else {
                                            let t = (ip + 13) as i64 + off as i64;
                                            (t >= 0 && (t as usize) < code.len())
                                                .then_some(t as usize)
                                        };
                                        if let Some(next_ip) = next {
                                            self.frames[nf].ip = next_ip;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if self
                        .pending_str
                        .as_ref()
                        .is_some_and(|&(pf, ps, _)| pf == nf && ps == slot)
                    {
                        self.flush_pending_str();
                    }
                    self.frames[nf].ip = ip + 2;
                    // VM-04: an out-of-range local slot is a malformed-chunk
                    // error, not a silent `null` (which masked verifier bugs).
                    let v = {
                        let f = &self.frames[nf];
                        if let Some(Some(c)) = f.captured.get(slot) {
                            Some(crate::value::lock_ref(c).clone())
                        } else {
                            let fb_g = f.slot_base;
                            self.reg_stack.get(fb_g + slot).cloned()
                        }
                    };
                    let Some(v) = v else {
                        let len = self.reg_stack.len() - self.frames[nf].slot_base;
                        self.fail(format!(
                            "GetLocal: local slot {} out of range (frame has {} slots)",
                            slot, len
                        ));
                        continue;
                    };
                    self.reg_stack.push(v);
                }
                OpCode::SetLocal => {
                    let slot = self.code_u8(nf, ip + 1) as usize;
                    if self
                        .pending_str
                        .as_ref()
                        .is_some_and(|&(pf, ps, _)| pf == nf && ps == slot)
                    {
                        self.pending_str = None;
                    }
                    self.frames[nf].ip = ip + 2;
                    // Peek (do not pop) the assigned value: in the clox shared
                    // stack model an assignment leaves its value on top so the
                    // enclosing expression/statement balances it with `OpPop`.
                    let v = (self.reg_stack.len() > self.frames[nf].slot_base)
                        .then(|| self.reg_stack.last().unwrap())
                        .cloned()
                        .unwrap_or(Value::Null);
                    // VM-04: reject out-of-range slots instead of growing the
                    // frame's slot vector without bound. Valid bytecode always
                    // declares the local (initializer on top) before SetLocal.
                    let captured_cell = match self.frames[nf].captured.get(slot) {
                        Some(Some(c)) => Some(c.clone()),
                        _ => None,
                    };
                    if let Some(c) = captured_cell {
                        *crate::value::lock_ref(&c) = v.clone();
                    }
                    if slot < (self.reg_stack.len() - self.frames[nf].slot_base) {
                        self.reg_stack[self.frames[nf].slot_base + slot] = v;
                    } else {
                        let len = self.reg_stack.len() - self.frames[nf].slot_base;
                        self.fail(format!(
                            "SetLocal: local slot {} out of range (frame has {} slots)",
                            slot, len
                        ));
                        continue;
                    }
                }
                OpCode::GetGlobal => {
                    let idx = self.code_u16(nf, ip + 1) as usize;
                    let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
                    let globals_ptr = Arc::as_ptr(&self.frames[nf].globals) as usize;
                    let cur_gen = VM_GLOBAL_GEN.load(std::sync::atomic::Ordering::Relaxed);
                    let cache_slot = self.ensure_global_cache_slot(chunk_ptr, idx);
                    let cached = match &self.global_cache[cache_slot] {
                        Some(c)
                            if c.globals_ptr == globals_ptr
                                && c.chunk_ptr == chunk_ptr
                                && c.const_idx == idx as u16
                                && c.gen == cur_gen =>
                        {
                            Some(c.val.clone())
                        }
                        _ => None,
                    };
                    let v = match cached {
                        Some(v) => v,
                        None => match self.frames[nf].func.chunk.constants.get(idx) {
                            Some(Value::Str(name)) => {
                                let hit = crate::value::lock_ref(&self.frames[nf].globals)
                                    .get(name.as_ref())
                                    .cloned();
                                let resolved = match hit {
                                    Some(v) => v,
                                    None => crate::stdlib::resolve_builtin_native(name.as_ref())
                                        .map(Value::Native)
                                        .unwrap_or(Value::Null),
                                };
                                self.global_cache[cache_slot] = Some(GlobalCacheEntry {
                                    globals_ptr,
                                    chunk_ptr,
                                    const_idx: idx as u16,
                                    gen: cur_gen,
                                    val: resolved.clone(),
                                    decoded: match &resolved {
                                        Value::VFunc(fd) => fd
                                            .chunk
                                            .decoded
                                            .get_or_init(|| {
                                                decode::DecodedChunk::compile(&fd.chunk)
                                            })
                                            .clone(),
                                        _ => None,
                                    },
                                });
                                resolved
                            }
                            _ => {
                                self.frames[nf].ip = ip + 3;
                                self.fail("global name is not a string");
                                continue;
                            }
                        },
                    };
                    // VM-4: Fused `GetGlobal("string") + GetLocal(a) + Call(1)`
                    // (+ optional `Constant("..."); Equal/NotEqual; JumpIfFalse/True`).
                    if self.opt_enabled
                        && self.obs == 0
                        && self.pending_str.is_none()
                        && self.frames[nf].captured.is_empty()
                    {
                        if let Value::Native(n) = &v {
                            if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl()) {
                                let code = &self.frames[nf].func.chunk.code;
                                if ip + 6 < code.len()
                                    && code[ip + 3] == OpCode::GetLocal as u8
                                    && code[ip + 5] == OpCode::Call as u8
                                    && code[ip + 6] == 1
                                {
                                    let arg_slot = code[ip + 4] as usize;
                                    if let Some(&Value::Int(arg_i)) =
                                        self.reg_stack.get(self.frames[nf].slot_base + (arg_slot))
                                    {
                                        let s = crate::stdlib::int_to_string_value(arg_i);
                                        if ip + 13 < code.len()
                                            && code[ip + 7] == OpCode::Constant as u8
                                            && (code[ip + 10] == OpCode::Equal as u8
                                                || code[ip + 10] == OpCode::NotEqual as u8)
                                            && matches!(
                                                code[ip + 11],
                                                b if b == OpCode::JumpIfFalse as u8
                                                    || b == OpCode::JumpIfTrue as u8
                                            )
                                        {
                                            let c_idx =
                                                u16::from_le_bytes([code[ip + 8], code[ip + 9]])
                                                    as usize;
                                            if let Some(Value::Str(rhs_s)) =
                                                self.frames[nf].func.chunk.constants.get(c_idx)
                                            {
                                                let eq = s.as_ref() == rhs_s.as_ref();
                                                let cond = if code[ip + 10] == OpCode::Equal as u8 {
                                                    eq
                                                } else {
                                                    !eq
                                                };
                                                let inverted =
                                                    code[ip + 11] == OpCode::JumpIfTrue as u8;
                                                let off = i16::from_le_bytes([
                                                    code[ip + 12],
                                                    code[ip + 13],
                                                ]);
                                                let take_branch = cond == inverted;
                                                let next = if !take_branch {
                                                    Some(ip + 14)
                                                } else {
                                                    let t = (ip + 14) as i64 + off as i64;
                                                    (t >= 0 && (t as usize) < code.len())
                                                        .then_some(t as usize)
                                                };
                                                if let Some(next_ip) = next {
                                                    self.frames[nf].ip = next_ip;
                                                    continue;
                                                }
                                            }
                                        }
                                        self.reg_stack.push(Value::Str(s));
                                        self.frames[nf].ip = ip + 7;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    self.frames[nf].ip = ip + 3;
                    self.reg_stack.push(v);
                }
                OpCode::SetGlobal => {
                    let idx = self.code_u16(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 3;
                    let name = match self.const_at(nf, idx) {
                        Value::Str(s) => s,
                        _ => {
                            self.fail("global name is not a string");
                            continue;
                        }
                    };
                    let v = (self.reg_stack.len() > self.frames[nf].slot_base)
                        .then(|| self.reg_stack.last().unwrap())
                        .cloned()
                        .unwrap_or(Value::Null);
                    // Imported `public const` names are immutable: the tree
                    // rejects the rebind in `environment::assign` with this
                    // same message. Declarations (`DefineGlobal`) stay
                    // unchecked — the tree's `environment::define` does not
                    // consult const sets either.
                    if self.global_consts.lock().unwrap().contains(name.as_ref()) {
                        self.fail(format!("cannot assign to const '{}'", name));
                        continue;
                    }
                    bump_global_gen();
                    let mut g = crate::value::lock_ref(&self.frames[nf].globals);
                    match g.get_mut(name.as_ref()) {
                        Some(slot) => *slot = v,
                        None => {
                            g.insert(name.to_string(), v);
                        }
                    }
                }
                OpCode::DefineGlobal => {
                    let idx = self.code_u16(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 3;
                    let name = match self.const_at(nf, idx) {
                        Value::Str(s) => s,
                        _ => {
                            self.fail("global name is not a string");
                            continue;
                        }
                    };
                    let v = self.pop_top();
                    bump_global_gen();
                    crate::value::lock_ref(&self.frames[nf].globals).insert(name.to_string(), v);
                }
                OpCode::DefineConst => {
                    let idx = self.code_u16(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 3;
                    let name = match self.const_at(nf, idx) {
                        Value::Str(s) => s,
                        _ => {
                            self.fail("global name is not a string");
                            continue;
                        }
                    };
                    let v = self.pop_top();
                    // Record the name as a constant of this script, so a
                    // rebind is rejected and an importing module sees the
                    // export as a `public const`.
                    self.consts.lock().unwrap().insert(name.to_string());
                    bump_global_gen();
                    crate::value::lock_ref(&self.frames[nf].globals).insert(name.to_string(), v);
                }
                OpCode::SuperCtor | OpCode::SuperMethod => {
                    let is_ctor = matches!(op, OpCode::SuperCtor);
                    let (pidx, midx, argc, next_ip) = if is_ctor {
                        let pidx = self.code_u16(nf, ip + 1) as usize;
                        let argc = self.code_u8(nf, ip + 3) as usize;
                        (pidx, 0usize, argc, ip + 4)
                    } else {
                        let pidx = self.code_u16(nf, ip + 1) as usize;
                        let midx = self.code_u16(nf, ip + 3) as usize;
                        let argc = self.code_u8(nf, ip + 5) as usize;
                        (pidx, midx, argc, ip + 6)
                    };
                    self.frames[nf].ip = next_ip;
                    let parent = match self.const_at(nf, pidx) {
                        Value::Str(s) => s.to_string(),
                        _ => {
                            self.fail("super: parent class name is not a string");
                            continue;
                        }
                    };
                    let method = if is_ctor {
                        None
                    } else {
                        match self.const_at(nf, midx) {
                            Value::Str(s) => Some(s.to_string()),
                            _ => {
                                self.fail("super: method name is not a string");
                                continue;
                            }
                        }
                    };
                    // The receiver is the executing frame's `self` (slot 0).
                    let recv = self
                        .reg_stack
                        .get(self.frames[nf].slot_base)
                        .cloned()
                        .unwrap_or(Value::Null);
                    let args = self.pop_n(argc);
                    // The parent class lives in the globals of the module
                    // that *defined* this class - which is the executing
                    // frame's map, not the VM's top-level one. A module's
                    // classes are not installed in the importer's globals, so
                    // looking in `self.globals` found nothing and `super()`
                    // failed for every class defined in an imported module.
                    let class = {
                        let g = self.frames[nf].globals.clone();
                        let g = g.lock().unwrap();
                        match g.get(&parent) {
                            Some(Value::VClass(c)) => Some(c.clone()),
                            _ => None,
                        }
                    };
                    let Some(class) = class else {
                        self.fail(format!("super: unknown class '{}'", parent));
                        continue;
                    };
                    let target = match &method {
                        Some(m) => match find_method_vclass(&class, m) {
                            Some(fd) => fd,
                            None => {
                                self.fail(format!("class {} has no method '{}'", class.name, m));
                                continue;
                            }
                        },
                        None => {
                            let mut cur = Some(class.clone());
                            let mut found = None;
                            while let Some(c) = cur {
                                if let Some(ct) = &c.ctor {
                                    found = Some(ct.clone());
                                    break;
                                }
                                cur = c.parent.clone();
                            }
                            match found {
                                Some(c) => c,
                                None => {
                                    self.fail(format!("class {} has no constructor", class.name));
                                    continue;
                                }
                            }
                        }
                    };
                    let want = match &method {
                        // A method takes `self` explicitly; a constructor gets
                        // a synthetic one.
                        Some(_) => argc + 1,
                        None => argc + 1,
                    };
                    if want < target.min_arity || want > target.arity {
                        let want_msg = if target.min_arity == target.arity {
                            format!("{} argument(s)", target.arity - 1)
                        } else {
                            format!(
                                "{} to {} argument(s)",
                                target.min_arity - 1,
                                target.arity - 1
                            )
                        };
                        self.fail(format!(
                            "{} expects {}, got {}",
                            target.name.as_deref().unwrap_or("fn"),
                            want_msg,
                            argc
                        ));
                        continue;
                    }
                    let mut call_args = Vec::with_capacity(want);
                    call_args.push(recv);
                    call_args.extend(args);
                    // `super()` is rare, so materialising the name here is
                    // fine; the hot Invoke path below keeps the pieces.
                    let label = match &method {
                        Some(m) => FrameLabel::Method {
                            class: class.clone(),
                            method: crate::value::ThinArcStr::from(m.as_str()),
                        },
                        None => FrameLabel::Ctor {
                            class: class.clone(),
                        },
                    };
                    if let Err(e) = self.call_vfunc_frame(target, call_args, label) {
                        self.error = Some(e);
                        continue;
                    }
                }
                OpCode::GetUpvalue => {
                    let slot = self.code_u8(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 2;
                    let v = {
                        let f = &self.frames[nf];
                        match f.func.upvalues.get(slot).cloned() {
                            Some(c) => crate::value::lock_ref(&c).clone(),
                            None => Value::Null,
                        }
                    };
                    self.reg_stack.push(v);
                }
                OpCode::SetUpvalue => {
                    UPVALUE_MUTATED.store(true, std::sync::atomic::Ordering::Relaxed);
                    let slot = self.code_u8(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 2;
                    // Peek (do not pop), matching `SetLocal`.
                    let v = (self.reg_stack.len() > self.frames[nf].slot_base)
                        .then(|| self.reg_stack.last().unwrap())
                        .cloned()
                        .unwrap_or(Value::Null);
                    let f = &mut self.frames[nf];
                    if let Some(c) = f.func.upvalues.get(slot).cloned() {
                        *crate::value::lock_ref(&c) = v;
                    }
                }
                OpCode::Closure => {
                    self.flush_pending_str();
                    let idx = self.code_u16(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 3;
                    let fproto = self.func_proto_at(nf, idx);
                    let closure = self.make_closure(fproto, nf);
                    self.reg_stack.push(Value::VFunc(closure));
                }
                OpCode::Class => {
                    self.flush_pending_str();
                    let idx = self.code_u16(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 3;
                    let cproto = self.class_proto_at(nf, idx);
                    match self.build_class(cproto, nf) {
                        Ok(vclass) => self.reg_stack.push(Value::VClass(vclass)),
                        Err(e) => {
                            // If the module's initialization exhausted the
                            // shared budget (or the shared wall-clock
                            // deadline), the import failure must be fatal:
                            // `try { import ... } catch { }` may not swallow it.
                            if self.budget.as_ref().is_some_and(|b| b.exhausted())
                                || self.wall_clock.as_ref().is_some_and(|wc| wc.exceeded())
                            {
                                self.error = Some(VmError { fatal: true, ..e });
                            } else {
                                self.error = Some(e);
                            }
                            continue;
                        }
                    }
                }
                OpCode::Add => {
                    let r = self.pop_top();
                    if let (Some(&Value::Int(a)), Value::Int(b)) = (
                        (self.reg_stack.len() > self.frames[nf].slot_base)
                            .then(|| self.reg_stack.last().unwrap()),
                        &r,
                    ) {
                        if let Some(sum) = a.checked_add(*b) {
                            if self.debug.is_none()
                                && (self.frames[nf].captured.is_empty()
                                    || !UPVALUE_MUTATED.load(std::sync::atomic::Ordering::Relaxed))
                            {
                                let code = &self.frames[nf].func.chunk.code;
                                if code.get(ip + 1) == Some(&(OpCode::SetLocal as u8))
                                    && code.get(ip + 3) == Some(&(OpCode::Pop as u8))
                                {
                                    let dst = code[ip + 2] as usize;
                                    let slen = self.reg_stack.len() - self.frames[nf].slot_base;
                                    if dst < slen - 1 {
                                        if self
                                            .pending_str
                                            .as_ref()
                                            .is_some_and(|&(pf, ps, _)| pf == nf && ps == dst)
                                        {
                                            self.pending_str = None;
                                        }
                                        if let Some(Some(cap)) = self.frames[nf].captured.get(dst) {
                                            *crate::value::lock_ref(cap) = Value::Int(sum);
                                        }
                                        (self.reg_stack.len() > self.frames[nf].slot_base)
                                            .then(|| self.reg_stack.pop().unwrap());
                                        self.reg_stack[self.frames[nf].slot_base + dst] =
                                            Value::Int(sum);
                                        self.frames[nf].ip = ip + 4;
                                        continue;
                                    }
                                }
                            }
                            *self.reg_stack.last_mut().unwrap() = Value::Int(sum);
                            self.frames[nf].ip = ip + 1;
                            continue;
                        }
                    }
                    let l = self.pop_top();
                    let res = match (&l, &r) {
                        (Value::Int(a), Value::Int(b)) => {
                            crate::value::checked_int("+", *a, *b).map(Value::Int)
                        }
                        (Value::Str(a), Value::Str(b)) => {
                            crate::budget::concat_strings_checked(a, b)
                                .map(|s| Value::Str(s.into()))
                        }
                        _ => match self
                            .try_operator(&l, &r, "__add__")
                            .or_else(|| self.try_operator(&r, &l, "__radd__"))
                        {
                            Some(over) => over,
                            None => vm_eval_binary(BinOp::Add, l.clone(), r.clone()),
                        },
                    };
                    match res {
                        Ok(v) => {
                            if self.debug.is_none() && self.frames[nf].captured.is_empty() {
                                let code = &self.frames[nf].func.chunk.code;
                                if code.get(ip + 1) == Some(&(OpCode::SetLocal as u8))
                                    && code.get(ip + 3) == Some(&(OpCode::Pop as u8))
                                {
                                    let dst = code[ip + 2] as usize;
                                    if dst < (self.reg_stack.len() - self.frames[nf].slot_base) {
                                        if self
                                            .pending_str
                                            .as_ref()
                                            .is_some_and(|&(pf, ps, _)| pf == nf && ps == dst)
                                        {
                                            self.pending_str = None;
                                        }
                                        self.reg_stack[self.frames[nf].slot_base + dst] = v;
                                        self.frames[nf].ip = ip + 4;
                                        continue;
                                    }
                                }
                            }
                            self.frames[nf].ip = ip + 1;
                            self.reg_stack.push(v);
                        }
                        Err(m) => {
                            self.frames[nf].ip = ip + 1;
                            self.fail(m);
                        }
                    }
                }
                OpCode::Sub => {
                    self.frames[nf].ip = ip + 1;
                    let r = self.pop_top();
                    if let (Some(Value::Int(a)), Value::Int(b)) = (self.reg_stack.last_mut(), &r) {
                        if let Some(v) = a.checked_sub(*b) {
                            *a = v;
                            continue;
                        }
                    }
                    let l = self.pop_top();
                    match match self
                        .try_operator(&l, &r, "__sub__")
                        .or_else(|| self.try_operator(&r, &l, "__rsub__"))
                    {
                        Some(over) => over,
                        None => vm_eval_binary(BinOp::Sub, l.clone(), r.clone()),
                    } {
                        Ok(v) => self.reg_stack.push(v),
                        Err(m) => self.fail(m),
                    }
                }
                OpCode::Mul => {
                    self.frames[nf].ip = ip + 1;
                    let r = self.pop_top();
                    if let (Some(Value::Int(a)), Value::Int(b)) = (self.reg_stack.last_mut(), &r) {
                        if let Some(v) = a.checked_mul(*b) {
                            *a = v;
                            continue;
                        }
                    }
                    let l = self.pop_top();
                    match match self
                        .try_operator(&l, &r, "__mul__")
                        .or_else(|| self.try_operator(&r, &l, "__rmul__"))
                    {
                        Some(over) => over,
                        None => vm_eval_binary(BinOp::Mul, l.clone(), r.clone()),
                    } {
                        Ok(v) => self.reg_stack.push(v),
                        Err(m) => self.fail(m),
                    }
                }
                OpCode::Div => {
                    self.frames[nf].ip = ip + 1;
                    let r = self.pop_top();
                    if let (Some(Value::Int(a)), Value::Int(b)) = (self.reg_stack.last_mut(), &r) {
                        if *b != 0 {
                            if let Some(res) = a.checked_div(*b) {
                                *a = res;
                                continue;
                            }
                        }
                    }
                    let l = self.pop_top();
                    match match self
                        .try_operator(&l, &r, "__div__")
                        .or_else(|| self.try_operator(&r, &l, "__rdiv__"))
                    {
                        Some(over) => over,
                        None => vm_eval_binary(BinOp::Div, l.clone(), r.clone()),
                    } {
                        Ok(v) => self.reg_stack.push(v),
                        Err(m) => self.fail(m),
                    }
                }
                OpCode::Mod => {
                    self.frames[nf].ip = ip + 1;
                    let r = self.pop_top();
                    if let (Some(Value::Int(a)), Value::Int(b)) = (self.reg_stack.last_mut(), &r) {
                        if *b != 0 {
                            if let Some(res) = a.checked_rem(*b) {
                                *a = res;
                                continue;
                            }
                        }
                    }
                    let l = self.pop_top();
                    match match self
                        .try_operator(&l, &r, "__mod__")
                        .or_else(|| self.try_operator(&r, &l, "__rmod__"))
                    {
                        Some(over) => over,
                        None => vm_eval_binary(BinOp::Mod, l.clone(), r.clone()),
                    } {
                        Ok(v) => self.reg_stack.push(v),
                        Err(m) => self.fail(m),
                    }
                }
                OpCode::IAdd | OpCode::ISub | OpCode::IMul | OpCode::IDiv | OpCode::IMod => {
                    self.frames[nf].ip = ip + 1;
                    let r = self.pop_top();
                    let l = self.pop_top();
                    let (idunder, fwd, rev, bin) = match op {
                        OpCode::IAdd => ("__iadd__", "__add__", "__radd__", BinOp::Add),
                        OpCode::ISub => ("__isub__", "__sub__", "__rsub__", BinOp::Sub),
                        OpCode::IMul => ("__imul__", "__mul__", "__rmul__", BinOp::Mul),
                        OpCode::IDiv => ("__idiv__", "__div__", "__rdiv__", BinOp::Div),
                        _ => ("__imod__", "__mod__", "__rmod__", BinOp::Mod),
                    };
                    let res = match (&l, &r, bin) {
                        (Value::Int(a), Value::Int(b), BinOp::Add) => {
                            crate::value::checked_int("+", *a, *b).map(Value::Int)
                        }
                        (Value::Int(a), Value::Int(b), BinOp::Sub) => {
                            crate::value::checked_int("-", *a, *b).map(Value::Int)
                        }
                        (Value::Int(a), Value::Int(b), BinOp::Mul) => {
                            crate::value::checked_int("*", *a, *b).map(Value::Int)
                        }
                        (Value::Str(a), Value::Str(b), BinOp::Add) => {
                            crate::budget::concat_strings_checked(a, b)
                                .map(|s| Value::Str(s.into()))
                        }
                        _ => match self
                            .try_operator(&l, &r, idunder)
                            .or_else(|| self.try_operator(&l, &r, fwd))
                            .or_else(|| self.try_operator(&r, &l, rev))
                        {
                            Some(over) => over,
                            None => vm_eval_binary(bin, l, r),
                        },
                    };
                    match res {
                        Ok(v) => {
                            if op == OpCode::IAdd
                                && self.debug.is_none()
                                && self.frames[nf].captured.is_empty()
                            {
                                let code = &self.frames[nf].func.chunk.code;
                                if code.get(ip + 1) == Some(&(OpCode::SetLocal as u8))
                                    && code.get(ip + 3) == Some(&(OpCode::Pop as u8))
                                {
                                    let dst = code[ip + 2] as usize;
                                    if dst < (self.reg_stack.len() - self.frames[nf].slot_base) {
                                        if self
                                            .pending_str
                                            .as_ref()
                                            .is_some_and(|&(pf, ps, _)| pf == nf && ps == dst)
                                        {
                                            self.pending_str = None;
                                        }
                                        self.reg_stack[self.frames[nf].slot_base + dst] = v;
                                        self.frames[nf].ip = ip + 4;
                                        continue;
                                    }
                                }
                            }
                            self.reg_stack.push(v);
                        }
                        Err(m) => self.fail(m),
                    }
                }
                OpCode::Neg => {
                    self.frames[nf].ip = ip + 1;
                    let v = self.pop_top();
                    let res = match self.try_unary_operator(&v, "__neg__") {
                        Some(over) => over,
                        None => vm_eval_unary(UnOp::Neg, v),
                    };
                    match res {
                        Ok(x) => self.reg_stack.push(x),
                        Err(m) => self.fail(m),
                    }
                }
                OpCode::Not => {
                    self.frames[nf].ip = ip + 1;
                    let v = self.pop_top();
                    match vm_eval_unary(UnOp::Not, v) {
                        Ok(x) => self.reg_stack.push(x),
                        Err(m) => self.fail(m),
                    }
                }
                OpCode::Equal => {
                    self.frames[nf].ip = ip + 1;
                    let r = self.pop_top();
                    if let (Some(Value::Int(a)), Value::Int(b)) = (
                        (self.reg_stack.len() > self.frames[nf].slot_base)
                            .then(|| self.reg_stack.last().unwrap()),
                        &r,
                    ) {
                        let res = *a == *b;
                        *self.reg_stack.last_mut().unwrap() = Value::Bool(res);
                        continue;
                    }
                    let l = self.pop_top();
                    match self
                        .try_operator(&l, &r, "__eq__")
                        .or_else(|| self.try_operator(&r, &l, "__eq__"))
                    {
                        Some(Ok(v)) => self.reg_stack.push(v),
                        Some(Err(m)) => self.fail(m),
                        None => self.reg_stack.push(Value::Bool(values_equal(&l, &r))),
                    }
                }
                OpCode::NotEqual => {
                    self.frames[nf].ip = ip + 1;
                    let r = self.pop_top();
                    if let (Some(Value::Int(a)), Value::Int(b)) = (
                        (self.reg_stack.len() > self.frames[nf].slot_base)
                            .then(|| self.reg_stack.last().unwrap()),
                        &r,
                    ) {
                        let res = *a != *b;
                        *self.reg_stack.last_mut().unwrap() = Value::Bool(res);
                        continue;
                    }
                    let l = self.pop_top();
                    if let Some(res) = self
                        .try_operator(&l, &r, "__ne__")
                        .or_else(|| self.try_operator(&r, &l, "__ne__"))
                    {
                        match res {
                            Ok(v) => self.reg_stack.push(v),
                            Err(m) => self.fail(m),
                        }
                    } else if let Some(res) = self
                        .try_operator(&l, &r, "__eq__")
                        .or_else(|| self.try_operator(&r, &l, "__eq__"))
                    {
                        match res {
                            Ok(v) => self.reg_stack.push(Value::Bool(!truthy(&v))),
                            Err(m) => self.fail(m),
                        }
                    } else {
                        self.reg_stack.push(Value::Bool(!values_equal(&l, &r)));
                    }
                }
                OpCode::Less => {
                    self.frames[nf].ip = ip + 1;
                    let r = self.pop_top();
                    if let (Some(Value::Int(a)), Value::Int(b)) = (
                        (self.reg_stack.len() > self.frames[nf].slot_base)
                            .then(|| self.reg_stack.last().unwrap()),
                        &r,
                    ) {
                        let res = *a < *b;
                        *self.reg_stack.last_mut().unwrap() = Value::Bool(res);
                        continue;
                    }
                    let l = self.pop_top();
                    match match self
                        .try_operator(&l, &r, "__lt__")
                        .or_else(|| self.try_operator(&r, &l, "__gt__"))
                    {
                        Some(over) => over,
                        None => vm_eval_binary(BinOp::Lt, l, r),
                    } {
                        Ok(v) => self.reg_stack.push(v),
                        Err(m) => self.fail(m),
                    }
                }
                OpCode::LessEq => {
                    self.frames[nf].ip = ip + 1;
                    let r = self.pop_top();
                    if let (Some(Value::Int(a)), Value::Int(b)) = (
                        (self.reg_stack.len() > self.frames[nf].slot_base)
                            .then(|| self.reg_stack.last().unwrap()),
                        &r,
                    ) {
                        let res = *a <= *b;
                        *self.reg_stack.last_mut().unwrap() = Value::Bool(res);
                        continue;
                    }
                    let l = self.pop_top();
                    match match self
                        .try_operator(&l, &r, "__le__")
                        .or_else(|| self.try_operator(&r, &l, "__ge__"))
                    {
                        Some(over) => over,
                        None => vm_eval_binary(BinOp::Le, l, r),
                    } {
                        Ok(v) => self.reg_stack.push(v),
                        Err(m) => self.fail(m),
                    }
                }
                OpCode::Greater => {
                    self.frames[nf].ip = ip + 1;
                    let r = self.pop_top();
                    if let (Some(Value::Int(a)), Value::Int(b)) = (
                        (self.reg_stack.len() > self.frames[nf].slot_base)
                            .then(|| self.reg_stack.last().unwrap()),
                        &r,
                    ) {
                        let res = *a > *b;
                        *self.reg_stack.last_mut().unwrap() = Value::Bool(res);
                        continue;
                    }
                    let l = self.pop_top();
                    match match self
                        .try_operator(&l, &r, "__gt__")
                        .or_else(|| self.try_operator(&r, &l, "__lt__"))
                    {
                        Some(over) => over,
                        None => vm_eval_binary(BinOp::Gt, l, r),
                    } {
                        Ok(v) => self.reg_stack.push(v),
                        Err(m) => self.fail(m),
                    }
                }
                OpCode::GreaterEq => {
                    self.frames[nf].ip = ip + 1;
                    let r = self.pop_top();
                    if let (Some(Value::Int(a)), Value::Int(b)) = (
                        (self.reg_stack.len() > self.frames[nf].slot_base)
                            .then(|| self.reg_stack.last().unwrap()),
                        &r,
                    ) {
                        let res = *a >= *b;
                        *self.reg_stack.last_mut().unwrap() = Value::Bool(res);
                        continue;
                    }
                    let l = self.pop_top();
                    match match self
                        .try_operator(&l, &r, "__ge__")
                        .or_else(|| self.try_operator(&r, &l, "__le__"))
                    {
                        Some(over) => over,
                        None => vm_eval_binary(BinOp::Ge, l, r),
                    } {
                        Ok(v) => self.reg_stack.push(v),
                        Err(m) => self.fail(m),
                    }
                }
                OpCode::Jump => {
                    let off = self.code_i16(nf, ip + 1);
                    let target = (ip as i64 + 3 + off as i64) as usize;
                    if target >= self.frames[nf].func.chunk.code.len() {
                        self.fail("invalid jump target");
                        continue;
                    }
                    self.frames[nf].ip = target;
                }
                OpCode::JumpIfFalse => {
                    let off = self.code_i16(nf, ip + 1);
                    let v = self.pop_top();
                    if !truthy(&v) {
                        let target = (ip as i64 + 3 + off as i64) as usize;
                        if target >= self.frames[nf].func.chunk.code.len() {
                            self.fail("invalid jump target");
                            continue;
                        }
                        self.frames[nf].ip = target;
                    } else {
                        self.frames[nf].ip = ip + 3;
                    }
                }
                OpCode::JumpIfTrue => {
                    let off = self.code_i16(nf, ip + 1);
                    let v = self.pop_top();
                    if truthy(&v) {
                        let target = (ip as i64 + 3 + off as i64) as usize;
                        if target >= self.frames[nf].func.chunk.code.len() {
                            self.fail("invalid jump target");
                            continue;
                        }
                        self.frames[nf].ip = target;
                    } else {
                        self.frames[nf].ip = ip + 3;
                    }
                }
                OpCode::Loop => {
                    let off = self.code_i16(nf, ip + 1);
                    let target = (ip as i64 + 3 + off as i64) as usize;
                    if target >= self.frames[nf].func.chunk.code.len() {
                        self.fail("invalid jump target");
                        continue;
                    }
                    self.frames[nf].ip = target;
                }
                OpCode::Call => {
                    let argc = self.code_u8(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 2;
                    let slen = self.reg_stack.len() - self.frames[nf].slot_base;
                    if argc == 1 && slen >= 2 {
                        match &self.reg_stack[self.frames[nf].slot_base..][slen - 2] {
                            Value::Native(n) => {
                                // Phase 2 security fix: gate the inline on the
                                // INSTALLED function pointer, never on `n.name`.
                                if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl())
                                {
                                    let arg = (self.reg_stack.len() > self.frames[nf].slot_base)
                                        .then(|| self.reg_stack.pop().unwrap())
                                        .unwrap();
                                    (self.reg_stack.len() > self.frames[nf].slot_base)
                                        .then(|| self.reg_stack.pop().unwrap());
                                    let s: crate::value::ThinArcStr = match arg {
                                        Value::Int(i) => crate::stdlib::int_to_string_value(i),
                                        Value::Str(s) => s,
                                        other @ (Value::VInstance(_) | Value::Map(_)) => {
                                            match self.stringify_value_vm(&other) {
                                                Ok(s) => s,
                                                Err(e) => {
                                                    self.error = Some(e);
                                                    continue;
                                                }
                                            }
                                        }
                                        other => crate::value::display_value(&other).into(),
                                    };
                                    self.reg_stack.push(Value::Str(s));
                                    continue;
                                } else if std::ptr::fn_addr_eq(
                                    n.func,
                                    crate::stdlib::inline_len_impl(),
                                ) {
                                    let arg = (self.reg_stack.len() > self.frames[nf].slot_base)
                                        .then(|| self.reg_stack.pop().unwrap())
                                        .unwrap();
                                    (self.reg_stack.len() > self.frames[nf].slot_base)
                                        .then(|| self.reg_stack.pop().unwrap());
                                    match collections::len_of(&arg) {
                                        Ok(len) => self.reg_stack.push(Value::Int(len as i64)),
                                        Err(msg) => self.fail(msg),
                                    }
                                    continue;
                                }
                            }
                            Value::VFunc(fd)
                                if self.opt_enabled
                                    && self.obs == 0
                                    && self.pending_str.is_none()
                                    && fd.arity == 1
                                    && fd.min_arity == 1
                                    && fd.own_upvalues == 0
                                    && fd.chunk.code.len() == 6
                                    && fd.chunk.code[0] == OpCode::GetLocal as u8
                                    && fd.chunk.code[1] == 0
                                    && fd.chunk.code[2] == OpCode::GetUpvalue as u8
                                    && fd.chunk.code[4] == OpCode::Add as u8
                                    && fd.chunk.code[5] == OpCode::Return as u8 =>
                            {
                                let u_idx = fd.chunk.code[3] as usize;
                                let sum_opt = match (
                                    &self.reg_stack[self.frames[nf].slot_base..][slen - 1],
                                    fd.upvalues.get(u_idx),
                                ) {
                                    (Value::Int(a), Some(cell)) => {
                                        match &*crate::value::lock_ref(cell) {
                                            Value::Int(b) => a.checked_add(*b),
                                            _ => None,
                                        }
                                    }
                                    _ => None,
                                };
                                if let Some(sum) = sum_opt {
                                    (self.reg_stack.len() > self.frames[nf].slot_base)
                                        .then(|| self.reg_stack.pop().unwrap());
                                    self.reg_stack[self.frames[nf].slot_base + slen - 2] =
                                        Value::Int(sum);
                                    continue;
                                }
                            }
                            _ => {}
                        }
                    }
                    let args = self.pop_n(argc);
                    let callee = self.pop_top();
                    match callee {
                        Value::VFunc(fd) => {
                            if let Err(e) = self.call_vfunc_frame(fd, args, FrameLabel::Fn) {
                                self.error = Some(e);
                                continue;
                            }
                        }
                        Value::Native(n) => {
                            if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl())
                                && args.len() == 1
                            {
                                match self.stringify_value_vm(&args[0]) {
                                    Ok(s) => self.reg_stack.push(Value::Str(s)),
                                    Err(e) => {
                                        self.error = Some(e);
                                        continue;
                                    }
                                }
                            } else {
                                let args = if crate::stdlib::is_print_native(n.func) {
                                    match self.format_print_args_vm(args) {
                                        Ok(a) => a,
                                        Err(e) => {
                                            self.error = Some(e);
                                            continue;
                                        }
                                    }
                                } else {
                                    args
                                };
                                let ctx = NativeCtx {
                                    sched: self.sched.clone(),
                                };
                                match (n.func)(&ctx, args) {
                                    Ok(v) => self.reg_stack.push(v),
                                    Err(msg) => self.fail_native(msg),
                                }
                            }
                        }
                        Value::NativeClosure(n) => {
                            let ctx = NativeCtx {
                                sched: self.sched.clone(),
                            };
                            match (n.func)(&ctx, args) {
                                Ok(v) => self.reg_stack.push(v),
                                Err(msg) => self.fail_native(msg),
                            }
                        }
                        Value::VClass(c) => {
                            if let Err(e) = self.new_instance_vm(c, args) {
                                self.error = Some(e);
                                continue;
                            }
                        }
                        Value::Class(cd) => {
                            let vc = tree_class_to_vclass(&cd);
                            if let Err(e) = self.new_instance_vm(vc, args) {
                                self.error = Some(e);
                                continue;
                            }
                        }
                        other => self.fail(format!("{} is not callable", type_name(&other))),
                    }
                    // Cancellation point after the call returns (S-23).
                    self.cancel_guard_vm();
                }
                OpCode::Invoke => {
                    let idx = self.code_u16(nf, ip + 1) as usize;
                    let argc = self.code_u8(nf, ip + 3) as usize;
                    self.frames[nf].ip = ip + 4;
                    let slen = self.reg_stack.len() - self.frames[nf].slot_base;
                    if slen > argc {
                        let recv_idx = slen - 1 - argc;
                        // VM-3 fast path: check `VInstance` / `VClass` in
                        // `invoke_cache` before cloning the method name constant.
                        if matches!(
                            self.reg_stack[self.frames[nf].slot_base + recv_idx],
                            Value::VInstance(_) | Value::VClass(_)
                        ) {
                            let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
                            let class_id =
                                match &self.reg_stack[self.frames[nf].slot_base..][recv_idx] {
                                    Value::VInstance(inst) => {
                                        Arc::as_ptr(&crate::value::lock_ref(inst).class) as usize
                                    }
                                    Value::VClass(c) => Arc::as_ptr(c) as usize,
                                    _ => unreachable!(),
                                };
                            let slot_idx = self.ensure_invoke_cache_slot(chunk_ptr, ip);
                            let hit = match &self.invoke_cache[slot_idx] {
                                Some(c)
                                    if c.chunk_ptr == chunk_ptr
                                        && c.ip == ip
                                        && c.class == class_id =>
                                {
                                    Some((
                                        c.func.clone(),
                                        c.class_arc.clone(),
                                        c.method_name.clone(),
                                    ))
                                }
                                _ => None,
                            };
                            if let Some((fd, class, method_name)) = hit {
                                if argc + 1 < fd.min_arity || argc + 1 > fd.arity {
                                    self.reg_stack
                                        .truncate(self.frames[nf].slot_base + (recv_idx));
                                    let want = if fd.min_arity == fd.arity {
                                        format!("{} argument(s)", fd.arity - 1)
                                    } else {
                                        format!(
                                            "{} to {} argument(s)",
                                            fd.min_arity - 1,
                                            fd.arity - 1
                                        )
                                    };
                                    self.fail(format!(
                                        "method {} expects {}, got {}",
                                        method_name, want, argc
                                    ));
                                    continue;
                                }
                                let mut call_args = Vec::with_capacity(argc + 1);
                                let fb_inv = self.frames[nf].slot_base;
                                call_args.extend(self.reg_stack.drain((fb_inv + recv_idx)..));
                                let label = FrameLabel::Method {
                                    class,
                                    method: method_name,
                                };
                                if let Err(e) = self.call_vfunc_frame(fd, call_args, label) {
                                    self.error = Some(e);
                                }
                                continue;
                            }
                        }
                    }
                    let name = match self.const_at(nf, idx) {
                        Value::Str(s) => s,
                        _ => {
                            self.fail("method name is not a string");
                            continue;
                        }
                    };
                    if slen > argc {
                        let recv_idx = slen - 1 - argc;
                        match &self.reg_stack[self.frames[nf].slot_base..][recv_idx] {
                            Value::List(d) | Value::VecDyn(d) => {
                                let mname = name.as_ref();
                                if mname == "push" && argc == 1 {
                                    let val = (self.reg_stack.len() > self.frames[nf].slot_base)
                                        .then(|| self.reg_stack.pop().unwrap())
                                        .unwrap();
                                    let d = match (self.reg_stack.len() > self.frames[nf].slot_base)
                                        .then(|| self.reg_stack.pop().unwrap())
                                        .unwrap()
                                    {
                                        Value::List(d) | Value::VecDyn(d) => d,
                                        _ => unreachable!(),
                                    };
                                    let non_scalar =
                                        !crate::value::collections::seq::is_non_recursive_scalar(
                                            &val,
                                        );
                                    if non_scalar {
                                        crate::value::collections::seq::track_if_untracked(&val);
                                    }
                                    let push_res = {
                                        let mut g = crate::value::lock_ref(&d);
                                        let nt = non_scalar && g.needs_track_for(&val);
                                        g.try_push_item(val).map(|()| nt)
                                    };
                                    match push_res {
                                        Ok(track_self) => {
                                            if track_self {
                                                crate::value::gc::track(d);
                                            }
                                            self.reg_stack.push(Value::Null);
                                        }
                                        Err(msg) => {
                                            self.fail(msg);
                                        }
                                    }
                                    continue;
                                } else if mname == "pop" && argc == 0 {
                                    let popped = crate::value::lock_ref(d).pop_item();
                                    if let Some(v) = popped {
                                        self.reg_stack[self.frames[nf].slot_base + recv_idx] = v;
                                        continue;
                                    }
                                } else if mname == "len" && argc == 0 {
                                    let n = crate::value::lock_ref(d).len() as i64;
                                    self.reg_stack[self.frames[nf].slot_base + recv_idx] =
                                        Value::Int(n);
                                    continue;
                                }
                            }
                            Value::MutexVal(m) => {
                                let m = m.clone();
                                let mname = name.as_ref();
                                if mname == "lock" && argc == 0 {
                                    match m.lock() {
                                        Ok(v) => {
                                            self.frames[nf].guards.push(
                                                crate::sched::MutexGuardToken::new(m.clone()),
                                            );
                                            self.reg_stack[self.frames[nf].slot_base + recv_idx] =
                                                v;
                                            continue;
                                        }
                                        Err(msg) => {
                                            self.fail_native(msg);
                                            continue;
                                        }
                                    }
                                }
                                if mname == "unlock" && argc == 0 {
                                    m.unlock();
                                    for g in self.frames[nf].guards.iter_mut() {
                                        if let Some(held) = g.mutex() {
                                            if std::sync::Arc::ptr_eq(held, &m) {
                                                g.disarm();
                                            }
                                        }
                                    }
                                    self.reg_stack[self.frames[nf].slot_base + recv_idx] =
                                        Value::Null;
                                    continue;
                                }
                                if (mname == "with" || mname == "query") && argc == 1 {
                                    let args = self.pop_n(argc);
                                    let obj = self.pop_top();
                                    match self.host_callback_method(&obj, &name, args) {
                                        Ok(v) => self.reg_stack.push(v),
                                        Err(e) => self.error = Some(e),
                                    }
                                    continue;
                                }
                            }
                            Value::RwLockVal(rw) => {
                                let rw = rw.clone();
                                let mname = name.as_ref();
                                if mname == "read_lock" && argc == 0 {
                                    match rw.read_lock() {
                                        Ok(v) => {
                                            self.frames[nf].guards.push(
                                                crate::sched::MutexGuardToken::new_rw_read(
                                                    rw.clone(),
                                                ),
                                            );
                                            self.reg_stack[self.frames[nf].slot_base + recv_idx] =
                                                v;
                                            continue;
                                        }
                                        Err(msg) => {
                                            self.fail_native(msg);
                                            continue;
                                        }
                                    }
                                }
                                if mname == "try_read_lock" && argc == 0 {
                                    let ok = rw.try_read_lock();
                                    if ok {
                                        self.frames[nf].guards.push(
                                            crate::sched::MutexGuardToken::new_rw_read(rw.clone()),
                                        );
                                    }
                                    self.reg_stack[self.frames[nf].slot_base + recv_idx] =
                                        Value::Bool(ok);
                                    continue;
                                }
                                if mname == "read_unlock" && argc == 0 {
                                    match rw.read_unlock() {
                                        Ok(()) => {
                                            for g in self.frames[nf].guards.iter_mut().rev() {
                                                if let Some(held) = g.rw_read() {
                                                    if std::sync::Arc::ptr_eq(held, &rw) {
                                                        g.disarm();
                                                        break;
                                                    }
                                                }
                                            }
                                            self.reg_stack[self.frames[nf].slot_base + recv_idx] =
                                                Value::Null;
                                            continue;
                                        }
                                        Err(msg) => {
                                            self.fail_native(msg);
                                            continue;
                                        }
                                    }
                                }
                                if mname == "write_lock" && argc == 0 {
                                    match rw.write_lock() {
                                        Ok(v) => {
                                            self.frames[nf].guards.push(
                                                crate::sched::MutexGuardToken::new_rw_write(
                                                    rw.clone(),
                                                ),
                                            );
                                            self.reg_stack[self.frames[nf].slot_base + recv_idx] =
                                                v;
                                            continue;
                                        }
                                        Err(msg) => {
                                            self.fail_native(msg);
                                            continue;
                                        }
                                    }
                                }
                                if mname == "try_write_lock" && argc == 0 {
                                    let ok = rw.try_write_lock();
                                    if ok {
                                        self.frames[nf].guards.push(
                                            crate::sched::MutexGuardToken::new_rw_write(rw.clone()),
                                        );
                                    }
                                    self.reg_stack[self.frames[nf].slot_base + recv_idx] =
                                        Value::Bool(ok);
                                    continue;
                                }
                                if mname == "write_unlock" && argc == 0 {
                                    match rw.write_unlock() {
                                        Ok(()) => {
                                            for g in self.frames[nf].guards.iter_mut().rev() {
                                                if let Some(held) = g.rw_write() {
                                                    if std::sync::Arc::ptr_eq(held, &rw) {
                                                        g.disarm();
                                                        break;
                                                    }
                                                }
                                            }
                                            self.reg_stack[self.frames[nf].slot_base + recv_idx] =
                                                Value::Null;
                                            continue;
                                        }
                                        Err(msg) => {
                                            self.fail_native(msg);
                                            continue;
                                        }
                                    }
                                }
                                if (mname == "with_read" || mname == "with_write") && argc == 1 {
                                    let args = self.pop_n(argc);
                                    let obj = self.pop_top();
                                    match self.host_callback_method(&obj, &name, args) {
                                        Ok(v) => self.reg_stack.push(v),
                                        Err(e) => self.error = Some(e),
                                    }
                                    continue;
                                }
                            }
                            Value::Map(m) => {
                                let mname = name.as_ref();
                                // VM-3: Single-lock map method dispatch using
                                // `crate::value::lock_ref` and `find_str`.
                                let is_ns = {
                                    let g = crate::value::lock_ref(m);
                                    g.namespace || g.enum_variant
                                };
                                if is_ns {
                                    let args = self.pop_n(argc);
                                    let obj = self.pop_top();
                                    match self.host_callback_method(&obj, &name, args) {
                                        Ok(v) => self.reg_stack.push(v),
                                        Err(e) => self.error = Some(e),
                                    }
                                    continue;
                                }
                                if mname == "set" && argc == 2 {
                                    let val = (self.reg_stack.len() > self.frames[nf].slot_base)
                                        .then(|| self.reg_stack.pop().unwrap())
                                        .unwrap();
                                    let key = (self.reg_stack.len() > self.frames[nf].slot_base)
                                        .then(|| self.reg_stack.pop().unwrap())
                                        .unwrap();
                                    if let Ok(mk) = crate::value::as_map_key(&key) {
                                        let non_scalar = !crate::value::collections::seq::is_non_recursive_scalar(&val);
                                        if non_scalar {
                                            crate::value::collections::seq::track_if_untracked(
                                                &val,
                                            );
                                        }
                                        let mut track_m = None;
                                        let mut set_err = None;
                                        if let Value::Map(m) =
                                            &self.reg_stack[self.frames[nf].slot_base..][recv_idx]
                                        {
                                            let mut g = crate::value::lock_ref(m);
                                            let nt = non_scalar && g.needs_track_for(&val);
                                            match g.try_set_key(mk, val) {
                                                Ok(()) => {
                                                    if nt {
                                                        track_m = Some(m.clone());
                                                    }
                                                }
                                                Err(msg) => set_err = Some(msg),
                                            }
                                        }
                                        if let Some(msg) = set_err {
                                            (self.reg_stack.len() > self.frames[nf].slot_base)
                                                .then(|| self.reg_stack.pop().unwrap());
                                            self.fail(msg);
                                            continue;
                                        }
                                        if let Some(m) = track_m {
                                            crate::value::gc::track(m);
                                        }
                                        if self.opt_enabled
                                            && self.obs == 0
                                            && self.frames[nf].func.chunk.code.get(ip + 4)
                                                == Some(&(OpCode::Pop as u8))
                                        {
                                            (self.reg_stack.len() > self.frames[nf].slot_base)
                                                .then(|| self.reg_stack.pop().unwrap());
                                            self.frames[nf].ip = ip + 5;
                                            continue;
                                        }
                                        self.reg_stack[self.frames[nf].slot_base + recv_idx] =
                                            Value::Null;
                                        continue;
                                    } else {
                                        self.reg_stack.push(key);
                                        self.reg_stack.push(val);
                                    }
                                } else if mname == "get" && argc == 1 {
                                    let key = (self.reg_stack.len() > self.frames[nf].slot_base)
                                        .then(|| self.reg_stack.pop().unwrap())
                                        .unwrap();
                                    let found = match (
                                        &self.reg_stack[self.frames[nf].slot_base..][recv_idx],
                                        &key,
                                    ) {
                                        (Value::Map(m), Value::Str(s)) => {
                                            let guard = crate::value::lock_ref(m);
                                            guard.get_str(s.as_ref()).cloned()
                                        }
                                        (Value::Map(m), other_k) => {
                                            if let Ok(mk) = crate::value::as_map_key(other_k) {
                                                let guard = crate::value::lock_ref(m);
                                                guard
                                                    .find(&mk)
                                                    .and_then(|i| guard.get_value_at(i))
                                                    .cloned()
                                            } else {
                                                None
                                            }
                                        }
                                        _ => None,
                                    };
                                    if let Some(v) = found {
                                        self.reg_stack[self.frames[nf].slot_base + recv_idx] = v;
                                        continue;
                                    } else {
                                        self.reg_stack.push(key);
                                    }
                                } else if mname == "len" && argc == 0 {
                                    let n = crate::value::lock_ref(m).len() as i64;
                                    self.reg_stack[self.frames[nf].slot_base + recv_idx] =
                                        Value::Int(n);
                                    continue;
                                } else if mname == "has" && argc == 1 {
                                    let key = (self.reg_stack.len() > self.frames[nf].slot_base)
                                        .then(|| self.reg_stack.pop().unwrap())
                                        .unwrap();
                                    let has_opt = match (
                                        &self.reg_stack[self.frames[nf].slot_base..][recv_idx],
                                        &key,
                                    ) {
                                        (Value::Map(m), Value::Str(s)) => Some(
                                            crate::value::lock_ref(m)
                                                .find_str(s.as_ref())
                                                .is_some(),
                                        ),
                                        (Value::Map(m), other_k) => {
                                            crate::value::as_map_key(other_k).ok().map(|mk| {
                                                crate::value::lock_ref(m).find(&mk).is_some()
                                            })
                                        }
                                        _ => None,
                                    };
                                    if let Some(b) = has_opt {
                                        self.reg_stack[self.frames[nf].slot_base + recv_idx] =
                                            Value::Bool(b);
                                        continue;
                                    } else {
                                        self.reg_stack.push(key);
                                    }
                                } else if !collections::seq::is_builtin_map_method(mname) {
                                    let found = if let Value::Map(m) =
                                        &self.reg_stack[self.frames[nf].slot_base..][recv_idx]
                                    {
                                        let guard = crate::value::lock_ref(m);
                                        guard.get_str(mname).cloned()
                                    } else {
                                        None
                                    };
                                    match found {
                                        Some(callee) => {
                                            let mut call_args = Vec::with_capacity(argc);
                                            let fb_inv = self.frames[nf].slot_base;
                                            call_args.extend(
                                                self.reg_stack.drain((fb_inv + recv_idx + 1)..),
                                            );
                                            (self.reg_stack.len() > self.frames[nf].slot_base)
                                                .then(|| self.reg_stack.pop().unwrap());
                                            match callee {
                                                Value::VFunc(fd) => {
                                                    if let Err(e) = self.call_vfunc_frame(
                                                        fd,
                                                        call_args,
                                                        FrameLabel::Fn,
                                                    ) {
                                                        self.error = Some(e);
                                                        continue;
                                                    }
                                                }
                                                Value::Native(n) => {
                                                    let ctx = NativeCtx {
                                                        sched: self.sched.clone(),
                                                    };
                                                    match (n.func)(&ctx, call_args) {
                                                        Ok(v) => self.reg_stack.push(v),
                                                        Err(msg) => self.fail_native(msg),
                                                    }
                                                }
                                                Value::NativeClosure(n) => {
                                                    let ctx = NativeCtx {
                                                        sched: self.sched.clone(),
                                                    };
                                                    match (n.func)(&ctx, call_args) {
                                                        Ok(v) => self.reg_stack.push(v),
                                                        Err(msg) => self.fail_native(msg),
                                                    }
                                                }
                                                Value::VClass(c) => {
                                                    if let Err(e) =
                                                        self.new_instance_vm(c, call_args)
                                                    {
                                                        self.error = Some(e);
                                                        continue;
                                                    }
                                                }
                                                Value::Class(cd) => {
                                                    let vc = tree_class_to_vclass(&cd);
                                                    if let Err(e) =
                                                        self.new_instance_vm(vc, call_args)
                                                    {
                                                        self.error = Some(e);
                                                        continue;
                                                    }
                                                }
                                                other => {
                                                    self.fail(format!(
                                                        "'{}' is not callable (found {})",
                                                        name,
                                                        type_name(&other)
                                                    ));
                                                }
                                            }
                                            continue;
                                        }
                                        None => {
                                            self.reg_stack
                                                .truncate(self.frames[nf].slot_base + (recv_idx));
                                            self.fail(format!(
                                                "map has no method or function '{}'",
                                                name
                                            ));
                                            continue;
                                        }
                                    }
                                }
                            }
                            Value::Str(s) if name.as_ref() == "len" && argc == 0 => {
                                let n = s.char_len() as i64;
                                self.reg_stack[self.frames[nf].slot_base + recv_idx] =
                                    Value::Int(n);
                                continue;
                            }
                            Value::VInstance(_) | Value::VClass(_) => {
                                let class =
                                    match &self.reg_stack[self.frames[nf].slot_base..][recv_idx] {
                                        Value::VInstance(inst) => {
                                            crate::value::lock_ref(inst).class.clone()
                                        }
                                        Value::VClass(c) => c.clone(),
                                        _ => unreachable!(),
                                    };
                                let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
                                let class_id = Arc::as_ptr(&class) as usize;
                                let slot_idx = self.ensure_invoke_cache_slot(chunk_ptr, ip);
                                let resolved = match find_method_vclass(&class, &name) {
                                    Some(fd) => {
                                        self.invoke_cache[slot_idx] = Some(InvokeCache {
                                            _chunk: self.frames[nf].func.chunk.clone(),
                                            chunk_ptr,
                                            ip,
                                            class: class_id,
                                            class_arc: class.clone(),
                                            method_name: name.clone(),
                                            func: fd.clone(),
                                        });
                                        Some(fd)
                                    }
                                    None => None,
                                };
                                match resolved {
                                    Some(fd) => {
                                        if argc + 1 < fd.min_arity || argc + 1 > fd.arity {
                                            self.reg_stack
                                                .truncate(self.frames[nf].slot_base + (recv_idx));
                                            let want = if fd.min_arity == fd.arity {
                                                format!("{} argument(s)", fd.arity - 1)
                                            } else {
                                                format!(
                                                    "{} to {} argument(s)",
                                                    fd.min_arity - 1,
                                                    fd.arity - 1
                                                )
                                            };
                                            self.fail(format!(
                                                "method {} expects {}, got {}",
                                                name, want, argc
                                            ));
                                            continue;
                                        }
                                        let mut call_args = Vec::with_capacity(argc + 1);
                                        let fb_inv = self.frames[nf].slot_base;
                                        call_args
                                            .extend(self.reg_stack.drain((fb_inv + recv_idx)..));
                                        let label = FrameLabel::Method {
                                            class: class.clone(),
                                            method: name.clone(),
                                        };
                                        if let Err(e) = self.call_vfunc_frame(fd, call_args, label)
                                        {
                                            self.error = Some(e);
                                            continue;
                                        }
                                    }
                                    None => {
                                        self.reg_stack
                                            .truncate(self.frames[nf].slot_base + (recv_idx));
                                        if name.as_ref() == "class_name" {
                                            // LB-22: built-in runtime class identity method.
                                            if argc != 0 {
                                                self.fail(format!(
                                                    "method class_name expects 0 argument(s), got {}",
                                                    argc
                                                ));
                                            } else {
                                                self.reg_stack
                                                    .push(Value::Str(class.name.as_str().into()));
                                            }
                                        } else {
                                            self.fail(format!(
                                                "class {} has no method '{}'",
                                                class.name, name
                                            ));
                                        }
                                    }
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }
                    let args = self.pop_n(argc);
                    let obj = self.pop_top();
                    if collections::is_callback_method(&name) {
                        match &obj {
                            Value::List(d) | Value::VecDyn(d) => {
                                let items = d.lock().unwrap().clone_items();
                                match self.list_callback_vm(&obj, &items, &name, args) {
                                    Ok(v) => self.reg_stack.push(v),
                                    Err(e) => self.error = Some(e),
                                }
                                continue;
                            }
                            // `option.map(f)` / `result.and_then(f)` take a
                            // callback too. Without this arm the VM fell back to
                            // the no-callbacks dispatcher and reported
                            // "higher-order methods … not supported in this
                            // context" while the tree engine ran it fine.
                            Value::Option(_) | Value::Result(_) => {
                                match self.host_callback_method(&obj, &name, args) {
                                    Ok(v) => self.reg_stack.push(v),
                                    Err(e) => self.error = Some(e),
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }
                    match collections::call_method(&obj, &name, args) {
                        Ok(v) => self.reg_stack.push(v),
                        Err(msg) => {
                            // Callbacks and `task.join()` stash the thrown
                            // user value behind their String error; rebind it
                            // here so `catch` sees the original value
                            // (audit A-9).
                            let mut err = VmError {
                                fatal: false,
                                thrown: None,
                                message: msg,
                                span: self.cur_span(),
                                trace: Vec::new(),
                            };
                            if let Some(v) = crate::sched::take_error_thrown() {
                                err.thrown = Some(v);
                            }
                            self.error = Some(err);
                        }
                    }
                    // Cancellation point after the method returns (S-23):
                    // `join`, socket reads and friends block inside here.
                    self.cancel_guard_vm();
                }
                OpCode::IndexGet => {
                    self.frames[nf].ip = ip + 1;
                    let idx = self.pop_top();
                    let obj = self.pop_top();
                    if !self.frames[nf].forin_gens.is_empty() {
                        if let (Value::Tuple(ref t), Value::Int(n)) = (&obj, &idx) {
                            if let Some(item) =
                                Self::take_forin_gen_item(&mut self.frames[nf].forin_gens, t, *n)
                            {
                                self.reg_stack.push(item);
                                continue;
                            }
                        }
                    }
                    // N1.2 Map fast path: for the two hot key shapes (string
                    // / int) this inlines the exact lock -> find -> clone
                    // sequence and the exact `missing key {}` text of
                    // `collections::index_get`'s Map arm, skipping only the
                    // generic dispatcher hop and the `as_map_key` conversion
                    // round-trip. A per-site index cache cannot beat the O(1)
                    // `MapData::find` for dynamic keys (the key must be
                    // hashed either way), so this is a dispatch trim, not a
                    // cache. Every other receiver/key shape keeps the
                    // generic path.
                    let res = match (&obj, &idx) {
                        (Value::Map(m), Value::Str(k)) => {
                            let guard = crate::value::lock_ref(m);
                            match guard.get_str(k.as_ref()) {
                                Some(v) => Ok(v.clone()),
                                None => Err(collections::missing_map_key_str(k.as_ref())),
                            }
                        }
                        (Value::Map(m), Value::Int(n)) => {
                            let guard = crate::value::lock_ref(m);
                            match guard.get_int(*n) {
                                Some(v) => Ok(v.clone()),
                                None => Err(collections::missing_map_key_int(*n)),
                            }
                        }
                        (Value::List(d) | Value::VecDyn(d), Value::Int(n)) => {
                            let guard = crate::value::lock_ref(d);
                            let len = guard.len();
                            let resolved = if *n < 0 { len as i64 + *n } else { *n };
                            if resolved >= 0 && (resolved as usize) < len {
                                Ok(guard.get(resolved as usize).unwrap())
                            } else {
                                Err(format!("index {} out of bounds for length {}", n, len))
                            }
                        }
                        (Value::VInstance(_), _) => {
                            match self.try_operator(&obj, &idx, "__getitem__") {
                                Some(over) => over,
                                None => collections::index_get(&obj, &idx),
                            }
                        }
                        _ => collections::index_get(&obj, &idx),
                    };
                    match res {
                        Ok(v) => self.reg_stack.push(v),
                        Err(msg) => self.fail(msg),
                    }
                }
                OpCode::IndexSet => {
                    self.frames[nf].ip = ip + 1;
                    let v = self.pop_top();
                    let idx = self.pop_top();
                    let obj = self.pop_top();
                    let res = if matches!(&obj, Value::VInstance(_)) {
                        match self.try_ternary_operator(&obj, &idx, &v, "__setitem__") {
                            Some(Ok(_)) => Ok(()),
                            Some(Err(msg)) => Err(msg),
                            None => collections::index_set(&obj, &idx, v.clone()),
                        }
                    } else {
                        collections::index_set(&obj, &idx, v.clone())
                    };
                    match res {
                        // Leave the assigned value on the stack, matching
                        // `SetLocal`/`SetGlobal` (see the FieldSet note).
                        Ok(()) => self.reg_stack.push(v),
                        Err(msg) => self.fail(msg),
                    }
                }
                OpCode::FieldGet => {
                    let idx = self.code_u16(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 3;
                    let obj = self.pop_top();
                    match obj {
                        Value::VInstance(inst) => {
                            let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
                            let cache_idx = self.ensure_instance_field_cache_slot(chunk_ptr, ip);
                            let ib = crate::value::lock_ref(&inst);
                            let class_ptr = Arc::as_ptr(&ib.class) as usize;
                            if let Some(c) = &self.instance_field_cache[cache_idx] {
                                if c.chunk_ptr == chunk_ptr
                                    && c.ip == ip
                                    && c.class_ptr == class_ptr
                                {
                                    let val = ib.slots[c.slot_idx].clone();
                                    drop(ib);
                                    self.reg_stack.push(val);
                                    continue;
                                }
                            }
                            let name = match self.frames[nf].func.chunk.constants.get(idx) {
                                Some(Value::Str(s)) => s.clone(),
                                _ => {
                                    drop(ib);
                                    self.fail("field name is not a string");
                                    continue;
                                }
                            };
                            match ib.class.slot_index.get(name.as_ref()) {
                                Some(&i) => {
                                    let val = ib.slots[i].clone();
                                    drop(ib);
                                    self.instance_field_cache[cache_idx] =
                                        Some(InstanceFieldCache {
                                            chunk_ptr,
                                            ip,
                                            class_ptr,
                                            slot_idx: i,
                                        });
                                    self.reg_stack.push(val);
                                }
                                None => {
                                    let err = format!(
                                        "instance of {} has no field '{}'",
                                        ib.class.name, name
                                    );
                                    drop(ib);
                                    self.fail(err);
                                }
                            }
                        }
                        Value::Map(m) => {
                            let name = match self.frames[nf].func.chunk.constants.get(idx) {
                                Some(Value::Str(s)) => s.clone(),
                                _ => {
                                    self.fail("field name is not a string");
                                    continue;
                                }
                            };
                            match self.cached_map_field_get(nf, ip, &m, &name) {
                                Some(val) => self.reg_stack.push(val),
                                None => self.fail(collections::missing_map_key_str(name.as_ref())),
                            }
                        }
                        other => {
                            let name = match self.frames[nf].func.chunk.constants.get(idx) {
                                Some(Value::Str(s)) => s.clone(),
                                _ => {
                                    self.fail("field name is not a string");
                                    continue;
                                }
                            };
                            self.fail(crate::value::no_field_error(&other, name.as_ref()))
                        }
                    }
                }
                // `obj?.field` (F-4): like `FieldGet`, except a null receiver
                // and a missing map key push `null` instead of failing. Every
                // other failure matches `FieldGet` exactly.
                OpCode::FieldGetSoft => {
                    let idx = self.code_u16(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 3;
                    let obj = self.pop_top();
                    let name = match self.frames[nf].func.chunk.constants.get(idx) {
                        Some(Value::Str(s)) => s.clone(),
                        _ => {
                            self.fail("field name is not a string");
                            continue;
                        }
                    };
                    match obj {
                        Value::Null => self.reg_stack.push(Value::Null),
                        Value::Map(m) => match self.cached_map_field_get(nf, ip, &m, &name) {
                            Some(val) => self.reg_stack.push(val),
                            None => self.reg_stack.push(Value::Null),
                        },
                        other => match other {
                            Value::VInstance(inst) => {
                                let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
                                let cache_idx =
                                    self.ensure_instance_field_cache_slot(chunk_ptr, ip);
                                let ib = crate::value::lock_ref(&inst);
                                let class_ptr = Arc::as_ptr(&ib.class) as usize;
                                if let Some(c) = &self.instance_field_cache[cache_idx] {
                                    if c.chunk_ptr == chunk_ptr
                                        && c.ip == ip
                                        && c.class_ptr == class_ptr
                                    {
                                        let val = ib.slots[c.slot_idx].clone();
                                        drop(ib);
                                        self.reg_stack.push(val);
                                        continue;
                                    }
                                }
                                match ib.class.slot_index.get(name.as_ref()) {
                                    Some(&i) => {
                                        let val = ib.slots[i].clone();
                                        drop(ib);
                                        self.instance_field_cache[cache_idx] =
                                            Some(InstanceFieldCache {
                                                chunk_ptr,
                                                ip,
                                                class_ptr,
                                                slot_idx: i,
                                            });
                                        self.reg_stack.push(val);
                                    }
                                    None => {
                                        let err = format!(
                                            "instance of {} has no field '{}'",
                                            ib.class.name, name
                                        );
                                        drop(ib);
                                        self.fail(err);
                                    }
                                }
                            }
                            other => self.fail(crate::value::no_field_error(&other, name.as_ref())),
                        },
                    }
                }
                OpCode::FieldSet => {
                    let idx = self.code_u16(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 3;
                    let v = self.pop_top();
                    let obj = self.pop_top();
                    match obj {
                        Value::VInstance(inst) => {
                            let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
                            let cache_idx = self.ensure_instance_field_cache_slot(chunk_ptr, ip);
                            let mut ib = crate::value::lock_ref(&inst);
                            let class_ptr = Arc::as_ptr(&ib.class) as usize;
                            if let Some(c) = &self.instance_field_cache[cache_idx] {
                                if c.chunk_ptr == chunk_ptr
                                    && c.ip == ip
                                    && c.class_ptr == class_ptr
                                {
                                    ib.slots[c.slot_idx] = v.clone();
                                    drop(ib);
                                    self.reg_stack.push(v);
                                    continue;
                                }
                            }
                            let name = match self.frames[nf].func.chunk.constants.get(idx) {
                                Some(Value::Str(s)) => s.clone(),
                                _ => {
                                    drop(ib);
                                    self.fail("field name is not a string");
                                    continue;
                                }
                            };
                            match ib.class.slot_index.get(name.as_ref()) {
                                Some(&i) => {
                                    ib.slots[i] = v.clone();
                                    drop(ib);
                                    self.instance_field_cache[cache_idx] =
                                        Some(InstanceFieldCache {
                                            chunk_ptr,
                                            ip,
                                            class_ptr,
                                            slot_idx: i,
                                        });
                                    self.reg_stack.push(v);
                                }
                                None => {
                                    let err = format!(
                                        "instance of {} has no field '{}'",
                                        ib.class.name, name
                                    );
                                    drop(ib);
                                    self.fail(err);
                                }
                            }
                        }
                        other => {
                            let field_name = match self.frames[nf].func.chunk.constants.get(idx) {
                                Some(Value::Str(s)) => s.clone(),
                                _ => {
                                    self.fail("field name is not a string");
                                    continue;
                                }
                            };
                            self.fail(crate::value::no_field_error(&other, field_name.as_ref()))
                        }
                    }
                }
                OpCode::Construct => {
                    let idx = self.code_u16(nf, ip + 1) as usize;
                    let argc = self.code_u8(nf, ip + 3) as usize;
                    self.frames[nf].ip = ip + 4;
                    let name = match self.const_at(nf, idx) {
                        Value::Str(s) => s,
                        _ => {
                            self.fail("constructor name is not a string");
                            continue;
                        }
                    };
                    let args = self.pop_n(argc);
                    match collections::construct(&name, args) {
                        Ok(v) => self.reg_stack.push(v),
                        Err(msg) => self.fail(msg),
                    }
                }
                OpCode::Return => {
                    let ret = self.pop_top();
                    if self.error.is_some() {
                        // pop_top underflowed on a malformed (crafted)
                        // chunk: route through the normal error funnel at
                        // the top of the run loop instead of falling
                        // through to `return Ok`, which would swallow the
                        // failure.
                        continue;
                    }
                    let nf = self.frames.len() - 1;
                    // If returning from inside a `finally` block, pop that handler
                    // and cancel any pending re-raise from its `try`/`catch`.
                    while self.handlers.last().is_some_and(|h| {
                        h.frame_depth == self.frames.len() && h.phase == HandlerPhase::Finally
                    }) {
                        self.handlers.pop();
                    }
                    // If still inside a `try` or `catch` in this frame, run its
                    // `finally` block first and defer the return until `EndTry`.
                    if self
                        .handlers
                        .last()
                        .is_some_and(|h| h.frame_depth == self.frames.len())
                    {
                        self.flush_pending_str();
                        let h = self.handlers.last_mut().unwrap();
                        h.phase = HandlerPhase::Finally;
                        h.pending_return = Some(ret);
                        let stack_len = h.stack_len;
                        let finally_target = h.finally_target;
                        self.reg_stack
                            .truncate(self.frames[nf].slot_base + (stack_len));
                        self.close_dropped_forin_gens(nf);
                        self.frames[nf].ip = finally_target;
                        continue;
                    }
                    if self
                        .pending_str
                        .as_ref()
                        .is_some_and(|&(pf, _, _)| pf == nf)
                    {
                        self.pending_str = None;
                    }
                    let ctor = self.frames[nf].ctor_result.take();
                    let ret_or_ctor = ctor.unwrap_or(ret);
                    if !self.frames[nf].guards.is_empty() {
                        // Dropping the tokens unlocks the mutexes (and wakes
                        // any waiter).
                        let _ = std::mem::take(&mut self.frames[nf].guards);
                    }
                    let _ = self.pop_frame();
                    self.depth = self.depth.saturating_sub(1);
                    if self.frames.len() == self.stop {
                        return Ok(ret_or_ctor);
                    }
                    self.reg_stack.push(ret_or_ctor);
                }
                OpCode::Try => {
                    let has_catch = self.code_u8(nf, ip + 1) != 0;
                    let catch_slot = self.code_u8(nf, ip + 2);
                    let catch_off = self.code_i16(nf, ip + 3);
                    let finally_off = self.code_i16(nf, ip + 5);
                    let operand_end = ip + 7;
                    // VM-03: defence-in-depth bounds check on the computed catch
                    // and finally targets. The validator checks these too, but a
                    // future verifier regression must not turn into an
                    // out-of-range instruction pointer.
                    let code_len = self.frames[nf].func.chunk.code.len();
                    let catch_target: Option<usize> =
                        usize::try_from(operand_end as i64 + catch_off as i64)
                            .ok()
                            .filter(|&t| t < code_len);
                    let finally_target: Option<usize> =
                        usize::try_from(operand_end as i64 + finally_off as i64)
                            .ok()
                            .filter(|&t| t < code_len);
                    let (Some(catch_target), Some(finally_target)) = (catch_target, finally_target)
                    else {
                        self.fail("try handler target out of range");
                        continue;
                    };
                    self.frames[nf].ip = operand_end;
                    self.handlers.push(Handler {
                        has_catch,
                        catch_slot,
                        catch_target,
                        finally_target,
                        stack_len: (self.reg_stack.len() - self.frames[nf].slot_base),
                        frame_depth: self.frames.len(),
                        phase: HandlerPhase::Try,
                        pending_return: None,
                        reraise: None,
                    });
                }
                OpCode::EnterFinally => {
                    self.frames[nf].ip = ip + 1;
                    if let Some(h) = self.handlers.last_mut() {
                        h.phase = HandlerPhase::Finally;
                    }
                }
                OpCode::Dup => {
                    self.frames[nf].ip = ip + 1;
                    let v = self.pop_top();
                    self.reg_stack.push(v.clone());
                    self.reg_stack.push(v);
                }
                OpCode::Dup2 => {
                    self.frames[nf].ip = ip + 1;
                    let b = self.pop_top();
                    let a = self.pop_top();
                    self.reg_stack.push(a.clone());
                    self.reg_stack.push(b.clone());
                    self.reg_stack.push(a);
                    self.reg_stack.push(b);
                }
                OpCode::Rotate => {
                    // `a b c d` with depth 4 -> `b c d a`: the value `depth`
                    // positions down moves to the top, the values above it
                    // shift down one. Assignment lowering uses this to keep
                    // `IndexSet`/`FieldSet`'s `[.. target, value]` order while
                    // evaluating the RHS before the target expressions.
                    self.flush_pending_str();
                    let depth = self.code_u8(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 2;
                    if depth < 2 || (self.reg_stack.len() - self.frames[nf].slot_base) < depth {
                        self.fail("rotate depth out of range");
                        continue;
                    }
                    let moved = self.reg_stack.remove(self.reg_stack.len() - depth);
                    self.reg_stack.push(moved);
                }
                OpCode::CaptureSync => {
                    self.flush_pending_str();
                    let slot = self.code_u8(nf, ip + 1) as usize;
                    let idx = self.code_u8(nf, ip + 2) as usize;
                    self.frames[nf].ip = ip + 3;
                    if self.frames[nf]
                        .captured
                        .get(slot)
                        .and_then(|c| c.as_ref())
                        .is_some()
                    {
                        continue;
                    }
                    // A-13 (VM side): the capture cell is a registered cell
                    // (its `GcTrace for Value` impl emits the captured value),
                    // so `VmFunc -> cell -> captured value` edges are visible
                    // to the collector and the recursion cycle of a nested
                    // named function is collectible.
                    let cell = new_ref(
                        self.reg_stack
                            .get(self.frames[nf].slot_base + slot)
                            .cloned()
                            .unwrap_or(Value::Null),
                    );
                    if idx < self.frames[nf].own_cells.len() {
                        self.frames[nf].own_cells[idx] = cell.clone();
                    }
                    let cap = &mut self.frames[nf].captured;
                    if slot >= cap.len() {
                        cap.resize(slot + 1, None);
                    }
                    cap[slot] = Some(cell);
                }
                OpCode::Uncapture => {
                    let slot = self.code_u8(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 2;
                    if let Some(entry) = self.frames[nf].captured.get_mut(slot) {
                        *entry = None;
                    }
                }
                OpCode::EndTry => {
                    self.frames[nf].ip = ip + 1;
                    let popped = self.handlers.pop();
                    if let Some(re) = popped.as_ref().and_then(|h| h.reraise.clone()) {
                        self.error = Some(re);
                    } else if let Some(ret) = popped.and_then(|h| h.pending_return) {
                        self.flush_pending_str();
                        if let Some(outer) = self
                            .handlers
                            .last_mut()
                            .filter(|h| h.frame_depth == self.frames.len())
                        {
                            outer.phase = HandlerPhase::Finally;
                            outer.pending_return = Some(ret);
                            let stack_len = outer.stack_len;
                            let finally_target = outer.finally_target;
                            self.reg_stack
                                .truncate(self.frames[nf].slot_base + (stack_len));
                            self.close_dropped_forin_gens(nf);
                            self.frames[nf].ip = finally_target;
                            continue;
                        }
                        let ctor = self.frames[nf].ctor_result.take();
                        let ret_or_ctor = ctor.unwrap_or(ret);
                        if !self.frames[nf].guards.is_empty() {
                            // Dropping the tokens unlocks the mutexes.
                            let _ = std::mem::take(&mut self.frames[nf].guards);
                        }
                        let _ = self.pop_frame();
                        self.depth = self.depth.saturating_sub(1);
                        if self.frames.len() == self.stop {
                            return Ok(ret_or_ctor);
                        }
                        self.reg_stack.push(ret_or_ctor);
                    }
                }
                OpCode::Throw => {
                    self.frames[nf].ip = ip + 1;
                    let v = self.pop_top();
                    self.error = Some(VmError {
                        fatal: false,
                        thrown: Some(v),
                        message: "uncaught throw".into(),
                        span: self.cur_span(),
                        trace: Vec::new(),
                    });
                }
                OpCode::Await => {
                    self.frames[nf].ip = ip + 1;
                    let v = self.pop_top();
                    match v {
                        Value::Task(t) => match t.join() {
                            Ok(val) => self.reg_stack.push(val),
                            Err(msg) => {
                                // A task that threw a user value rethrows it
                                // structurally so `catch` rebinds the original
                                // value, not a string (audit A-9).
                                let mut err = VmError {
                                    fatal: false,
                                    thrown: None,
                                    message: format!("task failed: {}", msg),
                                    span: self.cur_span(),
                                    trace: Vec::new(),
                                };
                                if let Some(v) = t.thrown_value() {
                                    err.thrown = Some(v);
                                }
                                self.error = Some(err);
                            }
                        },
                        Value::Channel(c) => {
                            let val = c.recv();
                            self.reg_stack.push(val);
                        }
                        other => self.fail(format!(
                            "await expects a task or a channel, found {}",
                            type_name(&other)
                        )),
                    }
                    // Cancellation point after the blocking join/recv (S-23).
                    self.cancel_guard_vm();
                }
                OpCode::Spawn => {
                    self.frames[nf].ip = ip + 1;
                    let callable = self.pop_top();
                    let fd = match callable {
                        Value::VFunc(f) => f,
                        other => {
                            self.fail(format!(
                                "spawn expects a function, found {}",
                                type_name(&other)
                            ));
                            continue;
                        }
                    };
                    let globals = self.globals.clone();
                    let sched = self.sched.clone();
                    let modules = self.modules.clone();
                    let embedded = self.embedded.clone();
                    let file = self.file.clone();
                    let module_dirs = self.module_dirs.clone();
                    let global_consts = self.global_consts.clone();
                    let consts = self.consts.clone();
                    let budget = self.budget.clone();
                    let wall_clock = self.wall_clock.clone();
                    let mem_limit = self.mem_limit.clone();
                    let max_depth = self.max_depth;
                    let opt_enabled = self.opt_enabled;
                    let jit_config = self.jit_config;
                    let shared_coverage = self.shared_coverage.clone();
                    let extra_natives = self.extra_natives.clone();
                    let handle = self.sched.spawn_job(Box::new(move || {
                        let mut vm = Vm::with_shared(
                            globals,
                            global_consts,
                            consts,
                            sched,
                            modules,
                            embedded,
                            file,
                            module_dirs,
                        );
                        // The task draws from the same allowance as its spawner.
                        vm.budget = budget;
                        vm.wall_clock = wall_clock;
                        vm.mem_limit = mem_limit;
                        vm.max_depth = max_depth;
                        vm.opt_enabled = opt_enabled;
                        vm.jit_config = jit_config;
                        vm.extra_natives = extra_natives;
                        vm.attach_shared_coverage(shared_coverage);
                        let _inv_guard = crate::stdlib::eventloop::push_invoker(vm.make_invoker());
                        // Carry the thrown value across the task boundary so
                        // `join`/`await` rethrow is structural: `catch` on the
                        // joining side rebinds the original value (audit A-9).
                        let run_res = vm.run_function(fd, Vec::new());
                        vm.flush_coverage_to_shared();
                        match run_res {
                            Ok(v) => crate::sched::TaskOutcome {
                                result: Ok(v),
                                thrown: None,
                            },
                            Err(e) => crate::sched::TaskOutcome {
                                thrown: e.thrown.clone(),
                                result: Err(e.task_error_string()),
                            },
                        }
                    }));
                    self.reg_stack.push(Value::Task(handle));
                }
                OpCode::Import => {
                    let idx = self.code_u16(nf, ip + 1) as usize;
                    self.frames[nf].ip = ip + 3;
                    let path = match self.const_at(nf, idx) {
                        Value::Str(s) => s,
                        _ => {
                            self.fail("import path is not a string");
                            continue;
                        }
                    };
                    match self.import_module(&path) {
                        Ok(exports) => {
                            // Record which exports are `public const` before
                            // binding them: global assignment consults this
                            // set (mirrors the tree's `define_const`).
                            {
                                let mut consts = self.global_consts.lock().unwrap();
                                for (n, _v, is_const) in &exports {
                                    if *is_const {
                                        consts.insert(n.clone());
                                    }
                                }
                            }
                            let frame_globals = self.frames[nf].globals.clone();
                            bump_global_gen();
                            let mut g = frame_globals.lock().unwrap();
                            for (n, v, _is_const) in exports {
                                g.insert(n, v);
                            }
                            self.reg_stack.push(Value::Null);
                        }
                        Err(e) => {
                            // If the module's initialization exhausted the
                            // shared budget (or the shared wall-clock
                            // deadline), the import failure must be fatal:
                            // `try { import ... } catch { }` may not swallow it.
                            if self.budget.as_ref().is_some_and(|b| b.exhausted())
                                || self.wall_clock.as_ref().is_some_and(|wc| wc.exceeded())
                            {
                                self.error = Some(VmError { fatal: true, ..e });
                            } else {
                                self.error = Some(e);
                            }
                            continue;
                        }
                    }
                }
                OpCode::ImportAs => {
                    let path_idx = self.code_u16(nf, ip + 1) as usize;
                    let alias_idx = self.code_u16(nf, ip + 3) as usize;
                    self.frames[nf].ip = ip + 5;
                    let path = match self.const_at(nf, path_idx) {
                        Value::Str(s) => s,
                        _ => {
                            self.fail("import path is not a string");
                            continue;
                        }
                    };
                    let alias = match self.const_at(nf, alias_idx) {
                        Value::Str(s) => s,
                        _ => {
                            self.fail("import alias is not a string");
                            continue;
                        }
                    };
                    match self.import_module(&path) {
                        Ok(exports) => {
                            bump_global_gen();
                            if let Some(selections) =
                                crate::modules::parse_import_selections(&alias)
                            {
                                let mut consts = self.global_consts.lock().unwrap();
                                let frame_globals = self.frames[nf].globals.clone();
                                let mut g = frame_globals.lock().unwrap();
                                for (export_name, local_name) in selections {
                                    if let Some((_, value, is_const)) =
                                        exports.iter().find(|(n, _, _)| n == &export_name)
                                    {
                                        if *is_const {
                                            consts.insert(local_name.clone());
                                        }
                                        g.insert(local_name, value.clone());
                                    }
                                }
                                self.reg_stack.push(Value::Null);
                                continue;
                            }
                            let mut entries = Vec::new();
                            let mut frozen = collections::FxHashSet::default();
                            for (name, value, is_const) in exports {
                                let key = crate::value::MapKey::Str(name.into());
                                if is_const {
                                    // A `public const` export stays immutable
                                    // through the namespace as well.
                                    frozen.insert(key.clone());
                                }
                                entries.push((key, value));
                            }
                            // The alias is a **module namespace**: a read-only
                            // view of the module's exports (see the tree
                            // engine's import path).
                            let map_val =
                                Value::Map(new_ref(collections::MapData::named_namespace(
                                    Some(alias.to_string()),
                                    entries,
                                    frozen,
                                )));
                            {
                                let mut consts = self.global_consts.lock().unwrap();
                                consts.insert(alias.to_string());
                            }
                            let frame_globals = self.frames[nf].globals.clone();
                            let mut g = frame_globals.lock().unwrap();
                            g.insert(alias.to_string(), map_val);
                            self.reg_stack.push(Value::Null);
                        }
                        Err(e) => {
                            // If the module's initialization exhausted the
                            // shared budget (or the shared wall-clock
                            // deadline), the import failure must be fatal:
                            // `try { import ... } catch { }` may not swallow it.
                            if self.budget.as_ref().is_some_and(|b| b.exhausted())
                                || self.wall_clock.as_ref().is_some_and(|wc| wc.exceeded())
                            {
                                self.error = Some(VmError { fatal: true, ..e });
                            } else {
                                self.error = Some(e);
                            }
                            continue;
                        }
                    }
                }
                OpCode::Truthy => {
                    self.frames[nf].ip = ip + 1;
                    let v = self.pop_top();
                    self.reg_stack.push(Value::Bool(truthy(&v)));
                }
                OpCode::ForEachInit => {
                    self.frames[nf].ip = ip + 1;
                    let v = self.pop_top();
                    if collections::is_generator_map(&v) {
                        let marker = Value::tuple(Vec::new());
                        let Value::Tuple(ref t) = marker else {
                            unreachable!()
                        };
                        let marker_ptr = Arc::as_ptr(t) as usize;
                        let slot = self.reg_stack.len() - self.frames[nf].slot_base;
                        self.frames[nf].forin_gens.push(ForInGenState {
                            slot,
                            marker_ptr,
                            gen: v,
                            is_iterator: false,
                            fetched_idx: None,
                            fetched_val: Value::Null,
                            done: false,
                        });
                        self.reg_stack.push(marker);
                    } else if matches!(&v, Value::VInstance(inst) if {
                        let cls = inst.lock().unwrap().class.clone();
                        find_method_vclass(&cls, "next").is_some()
                    }) {
                        let marker = Value::tuple(Vec::new());
                        let Value::Tuple(ref t) = marker else {
                            unreachable!()
                        };
                        let marker_ptr = Arc::as_ptr(t) as usize;
                        let slot = self.reg_stack.len() - self.frames[nf].slot_base;
                        self.frames[nf].forin_gens.push(ForInGenState {
                            slot,
                            marker_ptr,
                            gen: v,
                            is_iterator: true,
                            fetched_idx: None,
                            fetched_val: Value::Null,
                            done: false,
                        });
                        self.reg_stack.push(marker);
                    } else {
                        match collections::iter_values(&v) {
                            Ok(items) => self.reg_stack.push(Value::tuple(items)),
                            Err(msg) => self.fail(msg),
                        }
                    }
                }
                OpCode::Len => {
                    self.frames[nf].ip = ip + 1;
                    let v = self.pop_top();
                    if !self.frames[nf].forin_gens.is_empty() {
                        if let Value::Tuple(ref t) = v {
                            let ptr = Arc::as_ptr(t) as usize;
                            if let Some(gi) = self.frames[nf]
                                .forin_gens
                                .iter()
                                .rposition(|g| g.marker_ptr == ptr)
                            {
                                if let Some(&Value::Int(idx)) = (self.reg_stack.len()
                                    > self.frames[nf].slot_base)
                                    .then(|| self.reg_stack.last().unwrap())
                                {
                                    if idx >= 0 {
                                        match self.forin_gen_len_step(nf, gi, idx) {
                                            Ok(n) => self.reg_stack.push(Value::Int(n)),
                                            Err(err) => self.error = Some(err),
                                        }
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    match collections::len_of(&v) {
                        Ok(n) => self.reg_stack.push(Value::Int(n as i64)),
                        Err(msg) => self.fail(msg),
                    }
                }
            }
        }
    }

    // --------------------------------------------------------- frame helpers

    /// Snapshot the call stack for an error trace, most recent frame first.
    /// Each frame contributes its function name and the span of the
    /// instruction it is currently at (`inst_ip`).
    fn capture_trace(&self) -> Vec<crate::diagnostics::TraceFrame> {
        let mut out = Vec::with_capacity(self.frames.len());
        for f in self.frames.iter().rev() {
            // `span_at` maps a byte offset to the span of the instruction that
            // contains it (inst_spans is indexed by instruction, not by byte).
            let span = f.func.chunk.span_at(f.inst_ip);
            let name = f.label.render().or_else(|| f.func.name.clone());
            if let Some(last) = out.last() {
                let last: &crate::diagnostics::TraceFrame = last;
                if last.func == name && last.span.line == span.line && last.span.file == span.file {
                    continue;
                }
            }
            out.push(crate::diagnostics::TraceFrame { func: name, span });
        }
        out
    }

    #[inline(always)]
    fn slot_slice(&self, frame_idx: usize) -> &[Value] {
        let f = &self.frames[frame_idx];
        let end = if frame_idx + 1 == self.frames.len() {
            self.reg_stack.len()
        } else {
            f.slot_base + f.slot_len
        };
        &self.reg_stack[f.slot_base..end]
    }

    #[inline(always)]
    fn save_caller_slot_len(&mut self, frame_idx: usize, end_abs: usize) {
        let base = self.frames[frame_idx].slot_base;
        self.frames[frame_idx].slot_len = end_abs.saturating_sub(base);
    }

    /// Phase 1 fused superinstruction C (runtime pattern peek, exactly like
    /// the two GetLocal patterns at the top of the dispatch loop):
    ///
    ///   Constant p; GetGlobal g; GetLocal s; Constant k; Mod; Call 1; Add
    ///   Constant p; GetGlobal g; GetLocal s; Call 1; Add
    ///
    /// i.e. `prefix + string(local % k)` / `prefix + string(local)` - the
    /// hot key-construction expression in map-heavy scripts such as
    /// `benchmarks/compare/map.matrix`. The whole sequence has a NET +1 stack
    /// effect, so the fused path pushes exactly one `Value::Str` and sets
    /// `ip` past the sequence; no other state is touched.
    ///
    /// No new OpCode, no Chunk field, no .matrixc / bytecode format change and
    /// no optimiser edit: both optimised and `--no-opt` bytecode expose the
    /// same bytes, so this is an engine speedup, not a semantic difference.
    /// Instrumentation, debug stepping, captured (upvalue) locals and a
    /// pending string builder are excluded by the caller.
    ///
    /// Every guard that could change the result returns `None` so generic
    /// dispatch runs the original opcodes:
    ///   - `checked_rem` is `None` for b == 0 and i64::MIN % -1, preserving
    ///     the exact generic error / wrapping_rem result;
    ///   - the global is resolved on EVERY hit, so a script that rebinds
    ///     `string` falls through instead of being inlined stale;
    ///   - `int_to_string_value` is the same shared authority used by the
    ///     `string` builtin and the inlined `Call string` fast path.
    #[inline]
    fn try_fused_prefix_string(
        &mut self,
        nf: usize,
        ip: usize,
        prefix_idx: usize,
    ) -> Option<usize> {
        let (prefix, gidx, value, next) = {
            let frame = &self.frames[nf];
            let chunk = &frame.func.chunk;
            let code = &chunk.code;
            let prefix = match chunk.constants.get(prefix_idx) {
                Some(Value::Str(s)) => s.clone(),
                _ => return None,
            };
            if code.get(ip + 3) != Some(&(OpCode::GetGlobal as u8))
                || code.get(ip + 6) != Some(&(OpCode::GetLocal as u8))
            {
                return None;
            }
            let gidx = u16::from_le_bytes([*code.get(ip + 4)?, *code.get(ip + 5)?]) as usize;
            let slot = *code.get(ip + 7)? as usize;

            let (value, next) = if code.get(ip + 8) == Some(&(OpCode::Constant as u8))
                && code.get(ip + 11) == Some(&(OpCode::Mod as u8))
                && code.get(ip + 12) == Some(&(OpCode::Call as u8))
                && code.get(ip + 13) == Some(&1)
                && code.get(ip + 14) == Some(&(OpCode::Add as u8))
            {
                let kidx = u16::from_le_bytes([*code.get(ip + 9)?, *code.get(ip + 10)?]) as usize;
                let a = match self.slot_slice(nf).get(slot) {
                    Some(Value::Int(a)) => *a,
                    _ => return None,
                };
                let b = match chunk.constants.get(kidx) {
                    Some(Value::Int(b)) => *b,
                    _ => return None,
                };
                (a.checked_rem(b)?, ip + 15)
            } else if code.get(ip + 8) == Some(&(OpCode::Call as u8))
                && code.get(ip + 9) == Some(&1)
                && code.get(ip + 10) == Some(&(OpCode::Add as u8))
            {
                let a = match self.slot_slice(nf).get(slot) {
                    Some(Value::Int(a)) => *a,
                    _ => return None,
                };
                (a, ip + 11)
            } else {
                return None;
            };
            (prefix, gidx, value, next)
        };

        // VM-4: Generation-guarded check that `gidx` resolves to the canonical
        // `string` native. Re-verified whenever `VM_GLOBAL_GEN` bumps.
        let globals_ptr = Arc::as_ptr(&self.frames[nf].globals) as usize;
        let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
        let cur_gen = VM_GLOBAL_GEN.load(std::sync::atomic::Ordering::Relaxed);
        let is_string_native = if self.prefix_global_cache.0 == globals_ptr
            && self.prefix_global_cache.1 == chunk_ptr
            && self.prefix_global_cache.2 == gidx as u16
            && self.prefix_global_cache.3 == cur_gen
        {
            self.prefix_global_cache.4
        } else {
            let frame = &self.frames[nf];
            let name = match frame.func.chunk.constants.get(gidx) {
                Some(Value::Str(s)) => s,
                _ => return None,
            };
            let ok = {
                let globals = crate::value::lock_ref(&frame.globals);
                match globals.get(name.as_ref()) {
                    Some(Value::Native(n)) => {
                        std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl())
                    }
                    Some(_) => false,
                    None => crate::stdlib::resolve_builtin_native(name.as_ref()).is_some_and(|n| {
                        std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl())
                    }),
                }
            };
            self.prefix_global_cache = (globals_ptr, chunk_ptr, gidx as u16, cur_gen, ok);
            ok
        };
        if !is_string_native {
            return None;
        }

        // VM-3 + VM-4: If the constructed key is immediately consumed by
        // `Invoke("get", 1)` on a `Value::Map` already on top of `slots`
        // (e.g. `m.get("k" + string(i))`), look up the stack `&str` directly
        // via `MapData::find_str` without allocating an `Arc<str>` on the heap!
        if prefix.len() + 24 <= 64 {
            let mut dec = [0u8; 24];
            let mut dpos = dec.len();
            let neg = value < 0;
            let mut u = value.unsigned_abs();
            loop {
                dpos -= 1;
                dec[dpos] = b'0' + (u % 10) as u8;
                u /= 10;
                if u == 0 {
                    break;
                }
            }
            if neg {
                dpos -= 1;
                dec[dpos] = b'-';
            }
            let dslice = &dec[dpos..];
            let plen = prefix.len();
            let total = plen + dslice.len();
            let mut buf = [0u8; 64];
            buf[..plen].copy_from_slice(prefix.as_bytes());
            buf[plen..total].copy_from_slice(dslice);
            if let Ok(s) = std::str::from_utf8(&buf[..total]) {
                let frame = &mut self.frames[nf];
                let code = &frame.func.chunk.code;
                if next + 3 < code.len()
                    && code[next] == OpCode::Invoke as u8
                    && code[next + 3] == 1
                {
                    let m_idx = u16::from_le_bytes([code[next + 1], code[next + 2]]) as usize;
                    let is_get = matches!(
                        frame.func.chunk.constants.get(m_idx),
                        Some(Value::Str(ms)) if ms.as_ref() == "get"
                    );
                    if is_get {
                        let fb = frame.slot_base;
                        let fslots = &mut self.reg_stack[fb..];
                        let found_opt = match fslots.last() {
                            Some(Value::Map(m)) => {
                                let guard = crate::value::lock_ref(m);
                                if !guard.namespace {
                                    guard.get_str(s).cloned()
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        };
                        if let Some(val) = found_opt {
                            if let Value::Int(v_int) = val {
                                if next + 7 < code.len()
                                    && code[next + 4] == OpCode::Add as u8
                                    && code[next + 5] == OpCode::SetLocal as u8
                                    && code[next + 7] == OpCode::Pop as u8
                                {
                                    let dst = code[next + 6] as usize;
                                    let slen = fslots.len();
                                    if slen >= 2 && dst < slen - 2 {
                                        if let Value::Int(acc_int) = fslots[slen - 2] {
                                            if let Some(sum) = acc_int.checked_add(v_int) {
                                                self.reg_stack.truncate(fb + slen - 2);
                                                self.reg_stack[fb + dst] = Value::Int(sum);
                                                return Some(next + 8);
                                            }
                                        }
                                    }
                                }
                            }
                            *self.reg_stack.last_mut().unwrap() = val;
                            return Some(next + 4);
                        }
                    }
                } else if next + 6 < code.len()
                    && code[next] == OpCode::GetLocal as u8
                    && code[next + 2] == OpCode::Invoke as u8
                    && code[next + 5] == 2
                    && code[next + 6] == OpCode::Pop as u8
                {
                    let val_slot = code[next + 1] as usize;
                    let m_idx = u16::from_le_bytes([code[next + 3], code[next + 4]]) as usize;
                    let is_set = matches!(
                        frame.func.chunk.constants.get(m_idx),
                        Some(Value::Str(ms)) if ms.as_ref() == "set"
                    );
                    let fb = frame.slot_base;
                    if is_set && val_slot + 1 < self.reg_stack.len() - fb {
                        let val = self.reg_stack[fb + val_slot].clone();
                        let non_scalar =
                            !crate::value::collections::seq::is_non_recursive_scalar(&val);
                        if non_scalar {
                            crate::value::collections::seq::track_if_untracked(&val);
                        }
                        let mut track_m = None;
                        let did_set = match self.reg_stack.last() {
                            Some(Value::Map(m)) => {
                                let mut guard = crate::value::lock_ref(m);
                                if !guard.namespace && !guard.enum_variant {
                                    let nt = non_scalar && guard.needs_track_for(&val);
                                    if guard
                                        .try_set_key(
                                            crate::value::MapKey::Str(
                                                crate::value::collections::intern_key(s),
                                            ),
                                            val,
                                        )
                                        .is_ok()
                                    {
                                        if nt {
                                            track_m = Some(m.clone());
                                        }
                                        true
                                    } else {
                                        false
                                    }
                                } else {
                                    false
                                }
                            }
                            _ => false,
                        };
                        if let Some(m) = track_m {
                            crate::value::gc::track(m);
                        }
                        if did_set {
                            self.reg_stack.pop();
                            return Some(next + 7);
                        }
                    }
                }
                let arc_s = if (0..64).contains(&value) {
                    let cache = self.ensure_prefix_str_cache();
                    let cslot = (value as usize) & (cache.len() - 1);
                    if let Some((ref cp, cv, ref cs, _ch)) = cache[cslot] {
                        if cp.as_str() == prefix.as_str() && cv == value {
                            cs.clone()
                        } else {
                            let h = crate::value::collections::fx_hash_str(s);
                            let a = crate::value::ThinArcStr::from(s);
                            cache[cslot] = Some((prefix.clone(), value, a.clone(), h));
                            a
                        }
                    } else {
                        let h = crate::value::collections::fx_hash_str(s);
                        let a = crate::value::ThinArcStr::from(s);
                        cache[cslot] = Some((prefix.clone(), value, a.clone(), h));
                        a
                    }
                } else {
                    crate::value::ThinArcStr::from(s)
                };
                self.reg_stack.push(Value::Str(arc_s));
                return Some(next);
            }
        }

        let suffix = crate::stdlib::int_to_string_value(value);
        let mut out = String::with_capacity(prefix.len() + suffix.len());
        out.push_str(&prefix);
        out.push_str(&suffix);
        self.reg_stack
            .push(Value::Str(crate::value::ThinArcStr::from(out)));
        Some(next)
    }

    #[inline]
    fn flush_pending_str(&mut self) {
        let tx = self.pending_str_tx.take();
        if let Some((fidx, slot, mut buf)) = self.pending_str.take() {
            if let Some((tx_f, tx_s, orig_len, sentinel_pos)) = tx {
                if tx_f == fidx && tx_s == slot {
                    if let Some(f) = self.frames.get(tx_f) {
                        let abs_sent = f.slot_base + sentinel_pos;
                        let end = if tx_f + 1 == self.frames.len() {
                            self.reg_stack.len()
                        } else {
                            f.slot_base + f.slot_len
                        };
                        if abs_sent < end && matches!(self.reg_stack[abs_sent], Value::Null) {
                            self.reg_stack[abs_sent] = Value::Str(buf.as_str().into());
                        }
                    }
                    buf.truncate(orig_len);
                }
            }
            if let Some(f) = self.frames.get(fidx) {
                let val = Value::Str(buf.into());
                if let Some(Some(c)) = f.captured.get(slot) {
                    *c.lock().unwrap() = val.clone();
                }
                let abs_slot = f.slot_base + slot;
                let end = if fidx + 1 == self.frames.len() {
                    self.reg_stack.len()
                } else {
                    f.slot_base + f.slot_len
                };
                if abs_slot < end {
                    self.reg_stack[abs_slot] = val;
                }
            }
        }
    }

    fn pop_top(&mut self) -> Value {
        let nf = self.frames.len() - 1;
        let fb = self.frames[nf].slot_base;
        if self.reg_stack.len() > fb {
            let v = self.reg_stack.pop().unwrap();
            let new_len = self.reg_stack.len() - fb;
            if self
                .pending_str
                .as_ref()
                .is_some_and(|&(pf, ps, _)| pf == nf && ps >= new_len)
            {
                self.pending_str = None;
            }
            v
        } else {
            self.fail("stack underflow: not enough operands on the stack");
            Value::Null
        }
    }

    fn pop_n(&mut self, n: usize) -> Vec<Value> {
        let nf = self.frames.len() - 1;
        let fb = self.frames[nf].slot_base;
        let len = self.reg_stack.len() - fb;
        if len < n {
            self.fail("stack underflow: not enough operands on the stack");
            return vec![Value::Null; n];
        }
        let new_len = len - n;
        if self
            .pending_str
            .as_ref()
            .is_some_and(|&(pf, ps, _)| pf == nf && ps >= new_len)
        {
            self.pending_str = None;
        }
        self.reg_stack.drain(fb + new_len..).collect()
    }

    fn call_vfunc_frame(
        &mut self,
        fd: Arc<VmFunc>,
        mut args: Vec<Value>,
        label: FrameLabel,
    ) -> Result<(), VmError> {
        if args.len() < fd.min_arity || args.len() > fd.arity {
            let want = if fd.min_arity == fd.arity {
                format!("{} argument(s)", fd.arity)
            } else {
                format!("{} to {} argument(s)", fd.min_arity, fd.arity)
            };
            return Err(VmError {
                fatal: false,
                thrown: None,
                message: format!(
                    "{} expects {}, got {}",
                    fd.name.as_deref().unwrap_or("fn"),
                    want,
                    args.len()
                ),
                span: self.cur_span(),
                trace: Vec::new(),
            });
        }
        // Fill omitted trailing parameters from the baked constant defaults.
        // Every caller routes through here, so short calls never reach the
        // frame with uninitialized slots.
        let missing = fd.arity.saturating_sub(args.len());
        if missing > 0 {
            let Some(start) = fd.defaults.len().checked_sub(missing) else {
                return Err(VmError {
                    fatal: true,
                    thrown: None,
                    message: format!(
                        "{}: invalid bytecode prototype ({} default(s) cannot cover {} missing argument(s))",
                        fd.name.as_deref().unwrap_or("fn"),
                        fd.defaults.len(),
                        missing
                    ),
                    span: self.cur_span(),
                    trace: Vec::new(),
                });
            };
            for v in &fd.defaults[start..] {
                args.push(v.clone());
            }
        }
        if self.depth >= self.max_depth {
            let message = if self.max_depth == MAX_CALL_DEPTH {
                "stack overflow: call depth limit reached".to_string()
            } else {
                format!(
                    "stack overflow: call depth limit reached (limit {})",
                    self.max_depth
                )
            };
            return Err(VmError {
                fatal: false,
                thrown: None,
                message,
                span: self.cur_span(),
                trace: Vec::new(),
            });
        }
        self.depth += 1;
        // A-13 (VM side): pre-created cells are registered like every capture
        // cell. The compiler's `CaptureSync` replaces the placeholder for a
        // captured slot before any closure can read it; the placeholder exists
        // so the cell list is indexable and, on a malformed chunk that skips
        // `CaptureSync`, the fallback still yields a tracked cell.
        let own_cells = if fd.own_upvalues == 0 {
            Vec::new()
        } else {
            (0..fd.own_upvalues as usize)
                .map(|_| new_ref(Value::Null))
                .collect()
        };
        let frame_globals = fd.globals.clone().unwrap_or_else(|| self.globals.clone());
        if self.obs & OBS_PROF != 0 {
            let prof_name = Self::frame_prof_name(&label, &fd, self.frames.is_empty());
            if let Some(p) = self.prof.as_mut() {
                p.enter_frame(&prof_name);
            }
        }
        let callee_base = self.reg_stack.len();
        if let Some(caller_idx) = self.frames.len().checked_sub(1) {
            self.save_caller_slot_len(caller_idx, callee_base);
        }
        let slot_len = args.len();
        self.reg_stack.extend(args);
        self.frames.push(CallFrame {
            func: fd,
            globals: frame_globals,
            label,
            ip: 0,
            inst_ip: 0,
            ret_pc: u32::MAX,
            decoded: None,
            slot_base: callee_base,
            slot_len,
            ret_stack_top: callee_base,
            captured: Vec::new(),
            own_cells,
            guards: Vec::new(),
            ctor_result: None,
            forin_gens: Vec::new(),
        });
        Ok(())
    }

    /// Build a runtime `VmFunc` (with upvalue cells) from a prototype. Each of
    /// the prototype's upvalue slots is an *index into the enclosing frame's own
    /// upvalue list* (clox style): the cell lives in `parent.func.upvalues`, so a
    /// nested closure shares the exact cell the defining frame uses. This keeps
    /// closures correct across arbitrary nesting and after the defining frame
    /// has returned (the `Arc` keeps the cell alive).
    fn make_closure(&mut self, fproto: std::sync::Arc<VmFuncProto>, nf: usize) -> Arc<VmFunc> {
        let defining_globals = self
            .frames
            .last()
            .map(|f| f.globals.clone())
            .unwrap_or_else(|| self.globals.clone());
        if fproto.upvalues.len() == 1 {
            let eslot = fproto.upvalues[0];
            let is_enclosing = (eslot & 0x80) != 0;
            let slot = (eslot & 0x7f) as usize;
            let cell_opt = if !is_enclosing {
                self.frames[nf].own_cells.get(slot).cloned()
            } else {
                self.frames[nf].func.upvalues.get(slot).cloned()
            };
            if let Some(cell0) = cell_opt {
                let fp_ptr = Arc::as_ptr(&fproto) as usize;
                let gp_ptr = Arc::as_ptr(&defining_globals) as usize;
                let cp_ptr = Arc::as_ptr(&cell0) as usize;
                if let Some((cfp, cgp, ccp, ref cached_fn)) = self.closure_cache {
                    if cfp == fp_ptr
                        && cgp == gp_ptr
                        && ccp == cp_ptr
                        && Arc::strong_count(cached_fn) == 1
                    {
                        return cached_fn.clone();
                    }
                }
                let built = gc::track_immutable(Arc::new(VmFunc {
                    globals: Some(defining_globals),
                    name: fproto.name.clone(),
                    arity: fproto.arity,
                    min_arity: fproto.min_arity,
                    defaults: fproto.defaults.clone(),
                    is_async: fproto.is_async,
                    chunk: fproto.chunk.clone(),
                    upvalues: vec![cell0],
                    own_upvalues: fproto.own_upvalues,
                    debug_locals: fproto.debug_locals.clone(),
                }));
                self.closure_cache = Some((fp_ptr, gp_ptr, cp_ptr, built.clone()));
                return built;
            }
        }
        let mut upvalues: Vec<UpvalueCell> = Vec::with_capacity(fproto.upvalues.len());
        // Bit 7 == 0 (`0x00..=0x7f`) addresses the parent frame's per-activation
        // cell for its own captured local (`own_cells[slot]`); bit 7 == 1
        // (`0x80..=0xff`) addresses the parent function's enclosing upvalues
        // (`func.upvalues[slot]`).
        for &eslot in &fproto.upvalues {
            let is_enclosing = (eslot & 0x80) != 0;
            let slot = (eslot & 0x7f) as usize;
            let cell = if !is_enclosing {
                match self.frames[nf].own_cells.get(slot) {
                    Some(c) => c.clone(),
                    None => {
                        let val = self
                            .frames
                            .get(nf)
                            .and_then(|_| self.slot_slice(nf).get(slot).cloned())
                            .unwrap_or(Value::Null);
                        // A-13 (VM side): registered, like every capture cell
                        // (see the Capture opcode).
                        new_ref(val)
                    }
                }
            } else {
                match self.frames[nf].func.upvalues.get(slot) {
                    Some(c) => c.clone(),
                    None => {
                        let val = self
                            .frames
                            .get(nf)
                            .and_then(|_| self.slot_slice(nf).get(slot).cloned())
                            .unwrap_or(Value::Null);
                        new_ref(val)
                    }
                }
            };
            upvalues.push(cell);
        }
        // A-13 (VM side): every closure is a registered cell.
        gc::track_immutable(Arc::new(VmFunc {
            globals: Some(defining_globals),
            name: fproto.name.clone(),
            arity: fproto.arity,
            min_arity: fproto.min_arity,
            defaults: fproto.defaults.clone(),
            is_async: fproto.is_async,
            // Cheap Arc clone: every closure from the same prototype shares
            // one immutable bytecode chunk.
            chunk: fproto.chunk.clone(),
            upvalues,
            own_upvalues: fproto.own_upvalues,
            debug_locals: fproto.debug_locals.clone(),
        }))
    }

    /// Build a `VmClass` from its prototype, resolving the parent by name from
    /// globals and lifting method prototypes into `VmFunc` values.
    fn build_class(&mut self, cproto: VmClassProto, nf: usize) -> Result<Arc<VmClass>, VmError> {
        let parent = match &cproto.parent {
            Some(p) => {
                let g = self.globals.lock().unwrap();
                match g.get(p) {
                    Some(Value::VClass(c)) => Some(c.clone()),
                    Some(Value::Class(cd)) => Some(tree_class_to_vclass(cd)),
                    _ => {
                        return Err(VmError {
                            fatal: false,
                            thrown: None,
                            message: format!("unknown class '{}'", p),
                            span: self.cur_span(),
                            trace: Vec::new(),
                        })
                    }
                }
            }
            None => None,
        };
        let mut methods: HashMap<String, (crate::ast::Vis, Arc<VmFunc>)> = HashMap::new();
        let mut ctor = None;
        for (name, vis, fidx, is_ctor) in &cproto.methods {
            let fproto = self.func_proto_at(nf, *fidx as usize);
            let fd = self.make_closure(fproto, nf);
            methods.insert(name.clone(), (*vis, fd.clone()));
            if *is_ctor {
                ctor = Some(fd);
            }
        }
        Ok(VmClass::build(
            cproto.name,
            parent,
            cproto.fields,
            methods,
            ctor,
        ))
    }

    /// Create an instance and run its constructor (if any). The constructed
    /// instance is placed on the caller's stack by `OpReturn` of the ctor
    /// frame.
    fn new_instance_vm(&mut self, class: Arc<VmClass>, args: Vec<Value>) -> Result<(), VmError> {
        // One Null slot per flattened field, laid out by the class. The ctor
        // assigns through the same slots (`FieldSet`), so a field is never
        // missing — reading one before the ctor writes it yields null, which
        // is what the old pre-populated map produced too.
        let instance = VmInstanceData {
            class: class.clone(),
            slots: vec![Value::Null; class.slot_names.len()],
        };
        let obj = Value::VInstance(new_ref(instance));
        let ctor = {
            let mut cur = Some(class.clone());
            let mut found = None;
            while let Some(c) = cur {
                if let Some(ct) = &c.ctor {
                    found = Some(ct.clone());
                    break;
                }
                cur = c.parent.clone();
            }
            found
        };
        match ctor {
            Some(ctor) => {
                if args.len() + 1 < ctor.min_arity || args.len() + 1 > ctor.arity {
                    let want = if ctor.min_arity == ctor.arity {
                        format!("{} argument(s)", ctor.arity - 1)
                    } else {
                        format!("{} to {} argument(s)", ctor.min_arity - 1, ctor.arity - 1)
                    };
                    return Err(VmError {
                        fatal: false,
                        thrown: None,
                        message: format!("new {} expects {}, got {}", class.name, want, args.len()),
                        span: self.cur_span(),
                        trace: Vec::new(),
                    });
                }
                let mut call_args = Vec::with_capacity(args.len() + 1);
                call_args.push(obj.clone());
                call_args.extend(args);
                // Constructor frames read `Class::new` in stack traces.
                let label = FrameLabel::Ctor {
                    class: class.clone(),
                };
                self.call_vfunc_frame(ctor, call_args, label)?;
                let nf = self.frames.len() - 1;
                self.frames[nf].ctor_result = Some(obj);
            }
            None => {
                if !args.is_empty() {
                    return Err(VmError {
                        fatal: false,
                        thrown: None,
                        message: format!(
                            "new {} expects 0 argument(s), got {}",
                            class.name,
                            args.len()
                        ),
                        span: self.cur_span(),
                        trace: Vec::new(),
                    });
                }
                self.reg_stack.push(obj);
            }
        }
        Ok(())
    }

    // ------------------------------------------------------- exception unwind

    fn unwind(&mut self, err: VmError) -> Result<(), VmError> {
        self.flush_pending_str();
        if err.fatal {
            // A fatal error (execution budget exhausted) bypasses every
            // handler: user `try` must not be able to swallow the stop and
            // keep running. Tear the run down to its boundary so the caller
            // resumes on a clean frame stack.
            while self.frames.len() > self.stop {
                let _nf = self.frames.len() - 1;
                let _ = std::mem::take(&mut self.frames[_nf].guards);
                let _ = self.pop_frame();
                self.depth = self.depth.saturating_sub(1);
            }
            self.handlers.clear();
            self.error = None;
            return Err(err);
        }
        while let Some(mut h) = self.handlers.pop() {
            // `stop` bounds this synchronous run: frames at index >= `stop` and
            // handlers with `frame_depth > stop` belong to it, everything below
            // belongs to the OUTER run that called `call_value_sync` (for
            // example the `try` around a `list.sort_by(cmp)` when `cmp`
            // throws). Consuming an outer handler here would catch the error in
            // a frame whose nested frames are already gone, leaving the frame
            // stack below `stop` — and the next `Return` then popped past the
            // boundary and panicked on an empty stack (Invariant #3).
            if h.frame_depth <= self.stop {
                self.handlers.push(h);
                // Tear this run's frames down to the boundary so the outer run
                // resumes on a clean stack.
                while self.frames.len() > self.stop {
                    let nf = self.frames.len() - 1;
                    if !self.frames[nf].guards.is_empty() {
                        // Dropping the tokens unlocks the mutexes (and wakes
                        // any waiter).
                        let _ = std::mem::take(&mut self.frames[nf].guards);
                    }
                    let _ = self.pop_frame();
                    self.depth = self.depth.saturating_sub(1);
                }
                self.error = Some(err.clone());
                return Err(err);
            }
            while self.frames.len() > h.frame_depth {
                let nf = self.frames.len() - 1;
                if !self.frames[nf].guards.is_empty() {
                    // Dropping the tokens unlocks the mutexes.
                    let _ = std::mem::take(&mut self.frames[nf].guards);
                }
                let _ = self.pop_frame();
                self.depth = self.depth.saturating_sub(1);
            }
            {
                let top_nf = self.frames.len() - 1;
                let top_base = self.frames[top_nf].slot_base;
                self.reg_stack.truncate(top_base + h.stack_len);
                self.close_dropped_forin_gens(top_nf);
            }
            let thrown = err
                .thrown
                .clone()
                .unwrap_or_else(|| Value::Str(err.message.clone().into()));
            match h.phase {
                HandlerPhase::Try => {
                    if h.has_catch {
                        let catch_slot = h.catch_slot;
                        let catch_target = h.catch_target;
                        h.phase = HandlerPhase::Catch;
                        self.handlers.push(h);
                        let top = self.frames.last_mut().unwrap();
                        let abs_slot = top.slot_base + catch_slot as usize;
                        if abs_slot >= self.reg_stack.len() {
                            self.reg_stack.resize(abs_slot + 1, Value::Null);
                        }
                        self.reg_stack[abs_slot] = thrown;
                        top.ip = catch_target;
                        return Ok(());
                    } else {
                        let finally_target = h.finally_target;
                        h.phase = HandlerPhase::Finally;
                        h.reraise = Some(VmError {
                            fatal: false,
                            thrown: err.thrown.clone(),
                            message: err.message.clone(),
                            span: err.span.clone(),
                            trace: err.trace.clone(),
                        });
                        self.handlers.push(h);
                        let top = self.frames.last_mut().unwrap();
                        top.ip = finally_target;
                        return Ok(());
                    }
                }
                HandlerPhase::Catch => {
                    let finally_target = h.finally_target;
                    h.phase = HandlerPhase::Finally;
                    h.reraise = Some(VmError {
                        fatal: false,
                        thrown: err.thrown.clone(),
                        message: err.message.clone(),
                        span: err.span.clone(),
                        trace: err.trace.clone(),
                    });
                    self.handlers.push(h);
                    let top = self.frames.last_mut().unwrap();
                    top.ip = finally_target;
                    return Ok(());
                }
                HandlerPhase::Finally => {
                    continue;
                }
            }
        }
        for f in &mut self.frames[self.stop..] {
            if !f.forin_gens.is_empty() {
                Self::close_all_forin_gens(std::mem::take(&mut f.forin_gens));
            }
        }
        self.error = Some(err.clone());
        Err(err)
    }

    // ------------------------------------------------------------- modules

    fn resolve_module_path(&self, path: &str) -> Result<PathBuf, VmError> {
        // The `Import` op carries the module's RESOLVED path, not the source
        // literal. An absolute operand is therefore already a filesystem path
        // and must not be run through the import-spec validator (which
        // correctly rejects absolute specs). This is the one case where the
        // run-time fallback legitimately bypasses `resolve_module`: an older
        // `.matrixc` whose embedded table lacks this import.
        let operand = Path::new(path);
        if operand.is_absolute() && operand.is_file() {
            return Ok(crate::modules::canonical_key(operand));
        }
        crate::modules::resolve::resolve_module(self.file.as_ref(), path, &self.module_dirs)
            .map(|r| r.path)
            .map_err(|e| VmError {
                fatal: false,
                thrown: None,
                message: e.message,
                span: self.cur_span(),
                trace: Vec::new(),
            })
    }

    fn import_module(&mut self, path: &str) -> Result<Vec<(String, Value, bool)>, VmError> {
        // 1. Self-contained path: the module was embedded into the `.matrixc`
        //    at compile time. Run its script in a child VM that shares our
        //    globals and the (flat, transitive) embedded table, so even nested
        //    imports resolve without any `.matrix` source on disk.
        {
            let emb = self.embedded.lock().unwrap();
            if let Some((func, public)) = emb.get(path) {
                let func = func.clone();
                let public = public.clone();
                drop(emb);
                // The embedded table is keyed by the resolved (canonical)
                // module path — the `Import` op now carries that same string —
                // so one module has exactly one entry and one execution. The
                // module cache consult/record below mirrors the source path.
                // When no source exists on disk (pure `.matrixc` exec), fall
                // back to a key derived from the import operand itself, which
                // is already spelling-independent.
                let resolved = self
                    .resolve_module_path(path)
                    .ok()
                    .unwrap_or_else(|| PathBuf::from(format!("<embedded:{}>", path)));
                // Claim the path atomically (cache check + in-progress): two
                // tasks importing the same new module load it exactly once.
                let claim = match crate::modules::claim_load(&self.modules, &resolved, path) {
                    crate::modules::Claim::AlreadyLoaded(exports) => {
                        return Ok(exports);
                    }
                    crate::modules::Claim::Cyclic(message) => {
                        return Err(VmError {
                            fatal: false,
                            thrown: None,
                            message,
                            span: self.cur_span(),
                            trace: Vec::new(),
                        });
                    }
                    crate::modules::Claim::Aborted(message) => {
                        return Err(VmError {
                            fatal: true,
                            thrown: None,
                            message,
                            span: self.cur_span(),
                            trace: Vec::new(),
                        });
                    }
                    crate::modules::Claim::Acquired(claim) => claim,
                };
                // A module runs against its OWN globals map: sharing the
                // importer's map let one module's `mul` overwrite another's
                // (a same-named function in two modules resolved to whichever
                // loaded last). Functions created while the module runs
                // capture this map, so the module's internals stay isolated
                // and only its exports cross the boundary.
                let globals: crate::value::Ref<HashMap<String, Value>> =
                    Arc::new(crate::value::FastMutex::new(HashMap::new()));
                let sched = self.sched.clone();
                let modules = self.modules.clone();
                let embedded = self.embedded.clone();
                let file = self.file.clone();
                let module_dirs = self.module_dirs.clone();
                let global_consts = self.global_consts.clone();
                let mut mvm = Vm::with_shared(
                    globals,
                    global_consts,
                    // A module VM keeps its own constant set: it reports
                    // exactly which of its exports are `public const`.
                    Arc::new(Mutex::new(HashSet::new())),
                    sched,
                    modules,
                    embedded,
                    file,
                    module_dirs,
                );
                // Module initialization draws from the importer's budget and
                // shares its deadline/heap cap.
                mvm.budget = self.budget.clone();
                mvm.wall_clock = self.wall_clock.clone();
                mvm.mem_limit = self.mem_limit.clone();
                mvm.max_depth = self.max_depth;
                mvm.opt_enabled = self.opt_enabled;
                mvm.jit_config = self.jit_config;
                mvm.attach_shared_coverage(self.shared_coverage.clone());
                // Seed the builtins into the module's own globals (see the
                // source path's note).
                mvm.install_stdlib();
                {
                    let extra = self.extra_natives.lock().unwrap().clone();
                    if !extra.is_empty() {
                        mvm.define_natives(&extra);
                    }
                }
                let out = mvm.run_module_from_func(func, public);
                mvm.flush_coverage_to_shared();
                match &out {
                    Ok(exports) => claim.complete(exports.clone()),
                    // The claim drops here: the path is released and any
                    // waiting task retries (and reproduces) the failure.
                    Err(_) => drop(claim),
                }
                return out;
            }
        }
        // 2. Fallback: resolve from source on disk (REPL, an older `.matrixc`
        //    that did not embed this import, or a transitive import that was not
        //    embedded for some reason).
        let resolved = self.resolve_module_path(path)?;
        // Claim the path atomically (see the embedded path above): one load
        // per module, concurrent importers wait, same-thread re-entry is the
        // circular-import error.
        let claim = match crate::modules::claim_load(&self.modules, &resolved, path) {
            crate::modules::Claim::AlreadyLoaded(exports) => {
                return Ok(exports);
            }
            crate::modules::Claim::Cyclic(message) => {
                return Err(VmError {
                    fatal: false,
                    thrown: None,
                    message,
                    span: self.cur_span(),
                    trace: Vec::new(),
                });
            }
            crate::modules::Claim::Aborted(message) => {
                return Err(VmError {
                    fatal: true,
                    thrown: None,
                    message,
                    span: self.cur_span(),
                    trace: Vec::new(),
                });
            }
            crate::modules::Claim::Acquired(claim) => claim,
        };
        let precompiled = if self.obs == 0 && self.opt_enabled {
            resolved
                .to_str()
                .and_then(|s| s.strip_prefix(crate::modules::EMBEDDED_PREFIX))
                .and_then(crate::stdlib_embed::precompiled_module)
        } else {
            None
        };
        if let Some((func, public, deps)) = precompiled {
            let func_arc = Arc::new(func);
            {
                let mut emb = self.embedded.lock().unwrap();
                for dep_key in deps {
                    if emb.contains_key(&dep_key) {
                        continue;
                    }
                    if let Some(dep_bare) = dep_key.strip_prefix(crate::modules::EMBEDDED_PREFIX) {
                        if let Some((df, dpub, _)) =
                            crate::stdlib_embed::precompiled_module(dep_bare)
                        {
                            emb.insert(dep_key, (Arc::new(df), dpub));
                        }
                    }
                }
            }
            let globals: crate::value::Ref<HashMap<String, Value>> =
                Arc::new(crate::value::FastMutex::new(HashMap::new()));
            let mut mvm = Vm::with_shared(
                globals,
                self.global_consts.clone(),
                Arc::new(Mutex::new(HashSet::new())),
                self.sched.clone(),
                self.modules.clone(),
                self.embedded.clone(),
                Arc::from(resolved.to_string_lossy().to_string()),
                self.module_dirs.clone(),
            );
            mvm.budget = self.budget.clone();
            mvm.wall_clock = self.wall_clock.clone();
            mvm.mem_limit = self.mem_limit.clone();
            mvm.max_depth = self.max_depth;
            mvm.opt_enabled = self.opt_enabled;
            mvm.jit_config = self.jit_config;
            mvm.attach_shared_coverage(self.shared_coverage.clone());
            mvm.install_stdlib();
            {
                let extra = self.extra_natives.lock().unwrap().clone();
                if !extra.is_empty() {
                    mvm.define_natives(&extra);
                }
            }
            let out = mvm.run_module_from_func(func_arc, public);
            mvm.flush_coverage_to_shared();
            match &out {
                Ok(exports) => claim.complete(exports.clone()),
                Err(_) => drop(claim),
            }
            return out;
        }
        let src = crate::modules::read_module_source(&resolved).map_err(|e| VmError {
            fatal: false,
            thrown: None,
            message: format!("cannot import '{}': {}", path, e),
            span: self.cur_span(),
            trace: Vec::new(),
        })?;
        let file: Arc<str> = Arc::from(resolved.to_string_lossy().to_string());
        let program = parser::parse_file(&src, file.clone())
            .map_err(|d| crate::modules::sanitize_import_parse_err(path, d))
            .map_err(|d| VmError {
                fatal: false,
                thrown: None,
                message: d.message,
                span: d.span.unwrap_or_else(|| self.cur_span()),
                trace: Vec::new(),
            })?;
        semantic::check_file(&program, false, &resolved.to_string_lossy()).map_err(|d| {
            VmError {
                fatal: false,
                thrown: None,
                message: d.message,
                span: d.span.unwrap_or_else(|| self.cur_span()),
                trace: Vec::new(),
            }
        })?;
        let mut module_dirs = self.module_dirs.clone();
        if let Some(dir) = resolved.parent() {
            module_dirs.push(dir.to_path_buf());
        }
        let mut mvm = Vm::with_shared(
            // Own globals map: see the embedded path's isolation note.
            Arc::new(crate::value::FastMutex::new(HashMap::new())),
            self.global_consts.clone(),
            // A module VM keeps its own constant set (see the embedded path).
            Arc::new(Mutex::new(HashSet::new())),
            self.sched.clone(),
            self.modules.clone(),
            self.embedded.clone(),
            file,
            module_dirs,
        );
        // A module's globals start empty; the builtins must be seeded or the
        // module cannot even call `len` (they used to arrive via the shared
        // importer map).
        mvm.install_stdlib();
        {
            let extra = self.extra_natives.lock().unwrap().clone();
            if !extra.is_empty() {
                mvm.define_natives(&extra);
            }
        }
        // Module initialization draws from the importer's budget, and shares
        // its deadline/heap cap.
        mvm.budget = self.budget.clone();
        mvm.wall_clock = self.wall_clock.clone();
        mvm.mem_limit = self.mem_limit.clone();
        mvm.max_depth = self.max_depth;
        mvm.opt_enabled = self.opt_enabled;
        mvm.jit_config = self.jit_config;
        mvm.attach_shared_coverage(self.shared_coverage.clone());
        let budget_exhausted = self.budget.as_ref().is_some_and(|b| b.exhausted());
        let wall_exceeded = self.wall_clock.as_ref().is_some_and(|wc| wc.exceeded());
        let exports = mvm.run_module(&program).map_err(|d| VmError {
            fatal: false,
            thrown: d.thrown,
            message: d.message,
            span: d.span.unwrap_or_else(|| self.cur_span()),
            trace: d.trace,
        });
        mvm.flush_coverage_to_shared();
        let exports = match exports {
            // A module whose initialization exhausted the shared budget (or
            // the shared wall-clock deadline) must surface as fatal, not as
            // a catchable import error.
            Err(e) if budget_exhausted || wall_exceeded => Err(VmError { fatal: true, ..e }),
            other => other,
        };
        match &exports {
            Ok(ex) => claim.complete(ex.clone()),
            // The claim drops here: release the path and wake any waiter.
            Err(_) => drop(claim),
        }
        exports
    }

    /// Run an already-compiled module script function and collect its exported
    /// public names. Shares this VM's globals, so the caller sees the imported
    /// definitions. Used for embedded modules (self-contained `.matrixc`).
    /// Const-ness is unknowable here (no AST in bytecode); the semantic pass
    /// rejected any assignment to an imported const at compile time.
    fn run_module_from_func(
        &mut self,
        func: Arc<VmFunc>,
        public: Vec<String>,
    ) -> Result<Vec<(String, Value, bool)>, VmError> {
        if let Err(e) = validate_chunk(&func.chunk) {
            return Err(VmError {
                fatal: false,
                thrown: None,
                message: e.message,
                span: self.cur_span(),
                trace: Vec::new(),
            });
        }
        if let Some(c) = self.coverage.as_mut() {
            c.instrument(&func.chunk);
        }
        self.call_vfunc_frame(func, Vec::new(), FrameLabel::ModuleInit)?;
        let _ = self.run()?;
        let g = self.globals.lock().unwrap();
        // Const-ness comes from the module's own constant set (populated by
        // `DefineConst` while the module ran), so an embedded module reports
        // its `public const` exports exactly like a source module does.
        let consts = self.consts.lock().unwrap().clone();
        let mut exports = Vec::new();
        for name in &public {
            if let Some(v) = g.get(name) {
                exports.push((name.clone(), v.clone(), consts.contains(name)));
            }
        }
        Ok(exports)
    }

    /// Higher-order list methods for the VM: iterate the snapshot and call the
    /// callback synchronously via `call_value_sync`. The iteration logic itself
    /// lives in `collections` (shared with the tree interpreter); this wrapper
    /// supplies the engine side of the `CallbackHost` trait.
    /// Run an option/result combinator whose argument is a script function.
    fn host_callback_method(
        &mut self,
        receiver: &Value,
        name: &str,
        args: Vec<Value>,
    ) -> Result<Value, VmError> {
        struct VmHost<'a> {
            vm: &'a mut Vm,
        }
        impl crate::value::collections::CallbackHost for VmHost<'_> {
            fn call_callback(&mut self, f: &Value, args: Vec<Value>) -> Result<Value, String> {
                self.vm.call_value_sync(f, args).map_err(|e| {
                    crate::sched::stash_error_thrown(e.thrown.clone());
                    match &e.thrown {
                        Some(v) => crate::value::display_value(v),
                        None => e.message,
                    }
                })
            }
        }
        let mut host = VmHost { vm: self };
        crate::value::collections::call_method_host(&mut host, receiver, name, args).map_err(
            |msg| {
                let mut err = VmError {
                    fatal: false,
                    thrown: None,
                    message: msg,
                    span: self.cur_span(),
                    trace: Vec::new(),
                };
                if let Some(v) = crate::sched::take_error_thrown() {
                    err.thrown = Some(v);
                }
                err
            },
        )
    }

    fn list_callback_vm(
        &mut self,
        receiver: &Value,
        items: &[Value],
        name: &str,
        args: Vec<Value>,
    ) -> Result<Value, VmError> {
        struct VmHost<'a> {
            vm: &'a mut Vm,
        }
        impl crate::value::collections::CallbackHost for VmHost<'_> {
            fn call_callback(&mut self, f: &Value, args: Vec<Value>) -> Result<Value, String> {
                // Same rule as the tree engine and as the task boundary:
                // surface the user's thrown value rather than the generic
                // "uncaught throw" message. The String-only error channel
                // loses the value itself, so stash it for the CallMethod seam
                // to rebind in `catch` (audit A-9).
                self.vm.call_value_sync(f, args).map_err(|e| {
                    crate::sched::stash_error_thrown(e.thrown.clone());
                    match &e.thrown {
                        Some(v) => crate::value::display_value(v),
                        None => e.message,
                    }
                })
            }
        }
        let mut host = VmHost { vm: self };
        crate::value::collections::list_callback_method(
            &mut host,
            Some(receiver),
            items,
            name,
            &args,
        )
        .map_err(|msg| {
            // Rebind a thrown user value stashed by the callback host so
            // `catch` sees the original value, not a string (audit A-9).
            let mut err = VmError {
                fatal: false,
                thrown: None,
                message: msg,
                span: self.cur_span(),
                trace: Vec::new(),
            };
            if let Some(v) = crate::sched::take_error_thrown() {
                err.thrown = Some(v);
            }
            err
        })
    }

    // ------------------------------------------------------------- code read

    fn code_u8(&self, nf: usize, p: usize) -> u8 {
        *self.frames[nf].func.chunk.code.get(p).unwrap_or(&0)
    }

    fn code_u16(&self, nf: usize, p: usize) -> u16 {
        let c = &self.frames[nf].func.chunk.code;
        let mut a = [0u8; 2];
        if p + 1 < c.len() {
            a[0] = c[p];
            a[1] = c[p + 1];
        }
        u16::from_le_bytes(a)
    }

    fn code_i16(&self, nf: usize, p: usize) -> i16 {
        self.code_u16(nf, p) as i16
    }

    fn const_at(&self, nf: usize, idx: usize) -> Value {
        self.frames[nf]
            .func
            .chunk
            .constants
            .get(idx)
            .cloned()
            .unwrap_or(Value::Null)
    }

    fn func_proto_at(&self, nf: usize, idx: usize) -> std::sync::Arc<VmFuncProto> {
        self.frames[nf]
            .func
            .chunk
            .functions
            .get(idx)
            .cloned()
            .unwrap_or_else(|| {
                std::sync::Arc::new(VmFuncProto {
                    name: None,
                    arity: 0,
                    min_arity: 0,
                    defaults: Vec::new(),
                    is_async: false,
                    upvalues: Vec::new(),
                    own_upvalues: 0,
                    chunk: std::sync::Arc::new(Chunk::new()),
                    debug_locals: Vec::new(),
                })
            })
    }

    fn class_proto_at(&self, nf: usize, idx: usize) -> VmClassProto {
        self.frames[nf]
            .func
            .chunk
            .classes
            .get(idx)
            .cloned()
            .unwrap_or_else(|| VmClassProto {
                name: String::new(),
                parent: None,
                fields: Vec::new(),
                methods: Vec::new(),
            })
    }

    fn cur_span(&self) -> Span {
        match self.frames.last() {
            Some(frame) => frame.func.chunk.span_at(frame.inst_ip),
            None => Span::new(self.file.clone(), 0, 0, 0),
        }
    }

    fn fail(&mut self, msg: impl Into<String>) {
        self.error = Some(VmError {
            fatal: false,
            thrown: None,
            message: msg.into(),
            span: self.cur_span(),
            trace: Vec::new(),
        });
    }

    /// Raise a fatal runtime error: no `try` handler may intercept it.
    fn fail_fatal(&mut self, msg: impl Into<String>) {
        self.error = Some(VmError {
            fatal: true,
            thrown: None,
            message: msg.into(),
            span: self.cur_span(),
            trace: Vec::new(),
        });
    }

    /// Record an error from a native call, escalating to fatal when the
    /// engine's wall-clock deadline expired or its step budget was exhausted
    /// inside a blocking native (e.g. `event_loop_run`).
    fn fail_native(&mut self, msg: String) {
        if let Some(wc) = &self.wall_clock {
            if wc.exceeded() {
                let wmsg = wc.message();
                self.fail_fatal(wmsg);
                return;
            }
        }
        if msg == "execution budget exhausted"
            && self.budget.as_ref().is_some_and(|b| b.exhausted())
        {
            self.fail_fatal(msg);
            return;
        }
        self.fail(msg);
    }

    /// Cancellation point after a blocking operation returns (audit S-23,
    /// VM half). The loop poll counts *instructions*, so a body that blocks
    /// — `sleep_ms`, a socket read with a timeout, `join`, `recv` — burns
    /// wall-clock time the poll cannot see: a cancelled task kept running for
    /// `poll_interval × body cost` (measured 2.1 s for a 5 ms sleeper on a
    /// fast desktop; >3 s on a slow macOS CI runner, where the tree engine
    /// stops within one sleep). Checking here bounds the latency to a single
    /// operation, mirroring the native backend's `cancel_guard`. A real error
    /// from the operation wins: cancellation is sticky, so the next operation
    /// re-raises it.
    ///
    /// The same guard enforces the wall-clock deadline (fatal) and the heap
    /// cap (catchable) after every call — a blocking native can consume a
    /// whole budget's worth of wall time between polls.
    fn cancel_guard_vm(&mut self) {
        if let Some(err) = self.error.as_mut() {
            // SEC-V2: if a blocking method (`recv`, `join`, `await`) returned
            // a non-fatal error after the wall-clock deadline expired or the
            // step budget was exhausted, escalate it to fatal so `try`/`catch`
            // cannot swallow the deadline or execute catch bodies past it.
            if !err.fatal {
                if let Some(wc) = &self.wall_clock {
                    if wc.exceeded() {
                        err.fatal = true;
                        err.thrown = None;
                        err.message = wc.message();
                        return;
                    }
                }
                if err.message == "execution budget exhausted"
                    && self.budget.as_ref().is_some_and(|b| b.exhausted())
                {
                    err.fatal = true;
                    err.thrown = None;
                }
            }
            return;
        }
        if self.limits_fired() {
            return;
        }
        if crate::sched::current_task_cancelled() {
            self.fail("task cancelled");
        }
    }

    #[inline]
    fn resolve_global_fast(&mut self, nf: usize, idx: usize) -> Option<Value> {
        let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
        let globals_ptr = Arc::as_ptr(&self.frames[nf].globals) as usize;
        let cur_gen = VM_GLOBAL_GEN.load(std::sync::atomic::Ordering::Relaxed);
        let cache_slot = self.ensure_global_cache_slot(chunk_ptr, idx);
        if let Some(c) = &self.global_cache[cache_slot] {
            if c.globals_ptr == globals_ptr
                && c.chunk_ptr == chunk_ptr
                && c.const_idx == idx as u16
                && c.gen == cur_gen
            {
                return Some(c.val.clone());
            }
        }
        let name = match self.frames[nf].func.chunk.constants.get(idx) {
            Some(Value::Str(s)) => s.clone(),
            _ => return None,
        };
        let hit = crate::value::lock_ref(&self.frames[nf].globals)
            .get(name.as_ref())
            .cloned();
        let resolved = match hit {
            Some(v) => v,
            None => crate::stdlib::resolve_builtin_native(name.as_ref())
                .map(Value::Native)
                .unwrap_or(Value::Null),
        };
        self.global_cache[cache_slot] = Some(GlobalCacheEntry {
            globals_ptr,
            chunk_ptr,
            const_idx: idx as u16,
            gen: cur_gen,
            val: resolved.clone(),
            decoded: match &resolved {
                Value::VFunc(fd) => fd
                    .chunk
                    .decoded
                    .get_or_init(|| decode::DecodedChunk::compile(&fd.chunk))
                    .clone(),
                _ => None,
            },
        });
        Some(resolved)
    }

    #[inline]
    fn is_canonical_string_global(&mut self, nf: usize, gidx: usize) -> bool {
        let globals_ptr = Arc::as_ptr(&self.frames[nf].globals) as usize;
        let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
        let cur_gen = VM_GLOBAL_GEN.load(std::sync::atomic::Ordering::Relaxed);
        if self.prefix_global_cache.0 == globals_ptr
            && self.prefix_global_cache.1 == chunk_ptr
            && self.prefix_global_cache.2 == gidx as u16
            && self.prefix_global_cache.3 == cur_gen
        {
            return self.prefix_global_cache.4;
        }
        let Some(val) = self.resolve_global_fast(nf, gidx) else {
            return false;
        };
        let ok = matches!(
            val,
            Value::Native(n) if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl())
        );
        self.prefix_global_cache = (globals_ptr, chunk_ptr, gidx as u16, cur_gen, ok);
        ok
    }

    #[inline]
    fn decoded_for_frame(&self, nf: usize) -> Option<Arc<decode::DecodedChunk>> {
        let chunk = &self.frames[nf].func.chunk;
        chunk
            .decoded
            .get_or_init(|| decode::DecodedChunk::compile(chunk))
            .clone()
    }

    fn push_i64_decimal_into(buf: &mut String, n: i64) {
        if (0..10).contains(&n) {
            buf.push((b'0' + n as u8) as char);
            return;
        }
        let mut tmp = [0u8; 24];
        let mut pos = tmp.len();
        let neg = n < 0;
        let mut u = n.unsigned_abs();
        while u >= 100 {
            let rem = (u % 100) as usize;
            u /= 100;
            pos -= 2;
            tmp[pos] = b'0' + (rem / 10) as u8;
            tmp[pos + 1] = b'0' + (rem % 10) as u8;
        }
        if u >= 10 {
            pos -= 2;
            tmp[pos] = b'0' + (u / 10) as u8;
            tmp[pos + 1] = b'0' + (u % 10) as u8;
        } else {
            pos -= 1;
            tmp[pos] = b'0' + u as u8;
        }
        if neg {
            pos -= 1;
            tmp[pos] = b'-';
        }
        if let Ok(s) = std::str::from_utf8(&tmp[pos..]) {
            buf.push_str(s);
        }
    }

    #[inline]
    fn eval_prefix_mod_str_cached(
        cache: &mut [Option<(crate::value::ThinArcStr, i64, crate::value::ThinArcStr, u64)>],
        scratch: &mut String,
        prefix: &crate::value::ThinArcStr,
        val: i64,
    ) -> (crate::value::ThinArcStr, u64) {
        if (0..64).contains(&val) && !cache.is_empty() {
            let cslot = (val as usize) & (cache.len() - 1);
            if let Some((ref cp, cv, ref cs, ch)) = cache[cslot] {
                if cp.as_str() == prefix.as_str() && cv == val {
                    return (cs.clone(), ch);
                }
            }
            let mut buf = std::mem::take(scratch);
            buf.clear();
            buf.push_str(prefix.as_str());
            Self::push_i64_decimal_into(&mut buf, val);
            let h = crate::value::collections::fx_hash_str(buf.as_str());
            let a = crate::value::ThinArcStr::from(buf.as_str());
            *scratch = buf;
            cache[cslot] = Some((prefix.clone(), val, a.clone(), h));
            (a, h)
        } else {
            let mut buf = std::mem::take(scratch);
            buf.clear();
            buf.push_str(prefix.as_str());
            Self::push_i64_decimal_into(&mut buf, val);
            let h = crate::value::collections::fx_hash_str(buf.as_str());
            let a = crate::value::ThinArcStr::from(buf.as_str());
            *scratch = buf;
            (a, h)
        }
    }

    fn try_batch_prefix_map_lookup(
        &mut self,
        cur_dec: &decode::DecodedChunk,
        nf: usize,
        pc_u: usize,
        [str_dst, str_cidx, gidx, var_slot, div_ic]: [usize; 5],
        cancel_poll: &mut u32,
        poll_limit: u32,
    ) -> Option<(usize, bool)> {
        use decode::{CmpKind, DecodedOp};

        let op1 = cur_dec.insts.get(pc_u + 1)?;
        let op2 = cur_dec.insts.get(pc_u + 2)?;
        if op1.op != DecodedOp::AddLocalIndexGet2 || op2.op != DecodedOp::IncCmpJumpLocal {
            return None;
        }
        let acc_slot = op1.a as usize;
        let cont_slot = op1.b as usize;
        let key_slot = op1.c as usize;

        let inc_slot = op2.a as usize;
        let step = cur_dec.int_consts[op2.b as usize];
        let lim_is_const = (op2.aux & 1) != 0;
        let inc_jtrue = (op2.aux & 2) != 0;
        let cmp = CmpKind::from_u8(op2.aux >> 2);
        let target = op2.d as usize;
        let pops = op2.ext as usize;

        if target != pc_u {
            return None;
        }
        let fb = self.frames[nf].slot_base;
        let slen = self.reg_stack.len() - fb;
        if acc_slot >= slen || cont_slot >= slen || var_slot >= slen || inc_slot >= slen {
            return None;
        }
        if str_dst == u16::MAX as usize {
            if key_slot != slen || pops != 1 {
                return None;
            }
        } else if str_dst >= slen || key_slot != str_dst || pops != 0 {
            return None;
        }
        if acc_slot == cont_slot
            || acc_slot == inc_slot
            || acc_slot == var_slot
            || acc_slot == str_dst
            || cont_slot == inc_slot
            || cont_slot == str_dst
            || inc_slot == str_dst
        {
            return None;
        }
        let lim_val = if lim_is_const {
            cur_dec.int_consts[op2.c as usize]
        } else {
            let lim_slot = op2.c as usize;
            if lim_slot >= slen
                || lim_slot == acc_slot
                || lim_slot == inc_slot
                || lim_slot == str_dst
            {
                return None;
            }
            match self.reg_stack.get(fb + lim_slot) {
                Some(&Value::Int(l)) => l,
                _ => return None,
            }
        };
        if !self.is_canonical_string_global(nf, gidx) {
            return None;
        }
        let div = cur_dec.int_consts[div_ic];
        let prefix_s = match self.frames[nf].func.chunk.constants.get(str_cidx) {
            Some(Value::Str(s)) => s.clone(),
            _ => return None,
        };

        let &Value::Int(mut acc) = self.reg_stack.get(fb + acc_slot)? else {
            return None;
        };
        let &Value::Int(mut idx) = self.reg_stack.get(fb + inc_slot)? else {
            return None;
        };
        let var_is_inc = var_slot == inc_slot;
        let static_var = if var_is_inc {
            0
        } else {
            match self.reg_stack.get(fb + var_slot) {
                Some(&Value::Int(v)) => v,
                _ => return None,
            }
        };
        let Value::Map(m) = self.reg_stack.get(fb + cont_slot)? else {
            return None;
        };
        let m_arc = m.clone();

        enum LoopEnd {
            Fallback(Option<crate::value::ThinArcStr>),
            BatchCap(Option<crate::value::ThinArcStr>),
            Yield(Option<crate::value::ThinArcStr>),
            ExitLoop(Option<crate::value::ThinArcStr>),
        }

        let need_last_key = str_dst != u16::MAX as usize;
        let _ = self.ensure_prefix_str_cache();
        let cache = &mut self.prefix_str_cache;
        let scratch = &mut self.scratch_str;
        let mut steps: u32 = 0;

        let end = crate::value::with_ref(&m_arc, |guard| {
            if guard.namespace {
                return None;
            }
            let mut last_key: Option<crate::value::ThinArcStr> = None;
            let end = loop {
                let raw_var = if var_is_inc { idx } else { static_var };
                let Some(val) = raw_var.checked_rem(div) else {
                    break LoopEnd::Fallback(last_key);
                };
                let (key_val_opt, cached_arc_opt) = if (0..64).contains(&val) {
                    let cslot = (val as usize) & (cache.len() - 1);
                    let hit = matches!(
                        cache[cslot],
                        Some((ref cp, cv, _, _)) if cp.as_str() == prefix_s.as_str() && cv == val
                    );
                    if !hit {
                        let _ = Self::eval_prefix_mod_str_cached(cache, scratch, &prefix_s, val);
                    }
                    if let Some((_, _, ref cs, ch)) = cache[cslot] {
                        (
                            match guard.get_str_with_hash(cs.as_str(), ch) {
                                Some(&Value::Int(v)) => Some(v),
                                _ => None,
                            },
                            if need_last_key {
                                Some(cs.clone())
                            } else {
                                None
                            },
                        )
                    } else {
                        unreachable!()
                    }
                } else {
                    let (a, h) = Self::eval_prefix_mod_str_cached(cache, scratch, &prefix_s, val);
                    (
                        match guard.get_str_with_hash(a.as_str(), h) {
                            Some(&Value::Int(v)) => Some(v),
                            _ => None,
                        },
                        if need_last_key { Some(a) } else { None },
                    )
                };
                let Some(map_v) = key_val_opt else {
                    break LoopEnd::Fallback(last_key);
                };
                let Some(next_acc) = acc.checked_add(map_v) else {
                    break LoopEnd::Fallback(last_key);
                };
                let Some(next_idx) = idx.checked_add(step) else {
                    break LoopEnd::Fallback(last_key);
                };
                acc = next_acc;
                idx = next_idx;
                if need_last_key {
                    last_key = cached_arc_opt;
                }
                if cmp.eval_i64(idx, lim_val) == inc_jtrue {
                    steps += 1;
                    if (*cancel_poll).saturating_add(steps) >= poll_limit {
                        break LoopEnd::Yield(last_key);
                    }
                    if steps >= 128 {
                        break LoopEnd::BatchCap(last_key);
                    }
                } else {
                    break LoopEnd::ExitLoop(last_key);
                }
            };
            Some(end)
        })?;

        let flush = |slots: &mut [Value], lk: Option<crate::value::ThinArcStr>| {
            if let Some(Value::Int(r)) = slots.get_mut(acc_slot) {
                *r = acc;
            } else {
                slots[acc_slot] = Value::Int(acc);
            }
            if let Some(Value::Int(r)) = slots.get_mut(inc_slot) {
                *r = idx;
            } else {
                slots[inc_slot] = Value::Int(idx);
            }
            if let Some(k) = lk {
                slots[str_dst] = Value::Str(k);
            }
        };

        match end {
            LoopEnd::Fallback(lk) => {
                if steps == 0 && lk.is_none() {
                    return None;
                }
                {
                    let fb = self.frames[nf].slot_base;
                    flush(&mut self.reg_stack[fb..], lk);
                }
                *cancel_poll = cancel_poll.saturating_add(steps);
                None
            }
            LoopEnd::BatchCap(lk) => {
                {
                    let fb = self.frames[nf].slot_base;
                    flush(&mut self.reg_stack[fb..], lk);
                }
                *cancel_poll = cancel_poll.saturating_add(steps);
                Some((pc_u, false))
            }
            LoopEnd::ExitLoop(lk) => {
                {
                    let fb = self.frames[nf].slot_base;
                    flush(&mut self.reg_stack[fb..], lk);
                }
                *cancel_poll = cancel_poll.saturating_add(steps);
                Some((pc_u + 3, false))
            }
            LoopEnd::Yield(lk) => {
                {
                    let fb = self.frames[nf].slot_base;
                    flush(&mut self.reg_stack[fb..], lk);
                }
                *cancel_poll = cancel_poll.saturating_add(steps);
                Some((pc_u, true))
            }
        }
    }

    /// Verify all entry preconditions (`SelfGlobal`, `CanonicalStringGlobal`,
    /// `BitwiseGlobal`) for a compiled Tier-1 JIT chunk before executing native code.
    #[cfg(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    ))]
    fn verify_jit_guards(
        &self,
        func: &Arc<VmFunc>,
        globals: &crate::value::Ref<HashMap<String, Value>>,
        guards: &[jit::JitEntryGuard],
    ) -> bool {
        if guards.is_empty() {
            return true;
        }
        let g = crate::value::lock_ref(globals);
        for guard in guards {
            match *guard {
                jit::JitEntryGuard::SelfGlobal { gidx } => {
                    let Some(Value::Str(name)) = func.chunk.constants.get(gidx as usize) else {
                        return false;
                    };
                    if !matches!(g.get(name.as_ref()), Some(Value::VFunc(f)) if Arc::ptr_eq(f, func))
                    {
                        return false;
                    }
                }
                jit::JitEntryGuard::CanonicalStringGlobal { gidx } => {
                    let Some(Value::Str(name)) = func.chunk.constants.get(gidx as usize) else {
                        return false;
                    };
                    let ok = match g.get(name.as_ref()) {
                        Some(Value::Native(n)) => {
                            std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl())
                        }
                        Some(_) => false,
                        None => {
                            crate::stdlib::resolve_builtin_native(name.as_ref()).is_some_and(|n| {
                                std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl())
                            })
                        }
                    };
                    if !ok {
                        return false;
                    }
                }
                jit::JitEntryGuard::CanonicalLenGlobal { gidx } => {
                    let Some(Value::Str(name)) = func.chunk.constants.get(gidx as usize) else {
                        return false;
                    };
                    let ok = match g.get(name.as_ref()) {
                        Some(Value::Native(n)) => {
                            std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_len_impl())
                        }
                        Some(_) => false,
                        None => {
                            crate::stdlib::resolve_builtin_native(name.as_ref()).is_some_and(|n| {
                                std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_len_impl())
                            })
                        }
                    };
                    if !ok {
                        return false;
                    }
                }
                jit::JitEntryGuard::BitwiseGlobal { gidx, kind } => {
                    let Some(Value::Str(name)) = func.chunk.constants.get(gidx as usize) else {
                        return false;
                    };
                    let target_fn = match kind {
                        0 => crate::stdlib::inline_bit_and_impl(),
                        1 => crate::stdlib::inline_bit_or_impl(),
                        2 => crate::stdlib::inline_bit_xor_impl(),
                        3 => crate::stdlib::inline_shl_impl(),
                        _ => crate::stdlib::inline_shr_impl(),
                    };
                    let ok = match g.get(name.as_ref()) {
                        Some(Value::Native(n)) => std::ptr::fn_addr_eq(n.func, target_fn),
                        Some(_) => false,
                        None => crate::stdlib::resolve_builtin_native(name.as_ref())
                            .is_some_and(|n| std::ptr::fn_addr_eq(n.func, target_fn)),
                    };
                    if !ok {
                        return false;
                    }
                }
                jit::JitEntryGuard::GlobalVFunc { gidx, func_ptr } => {
                    let Some(Value::Str(name)) = func.chunk.constants.get(gidx as usize) else {
                        return false;
                    };
                    let ok = matches!(
                        g.get(name.as_ref()),
                        Some(Value::VFunc(f)) if Arc::as_ptr(f) as usize == func_ptr
                    );
                    if !ok {
                        return false;
                    }
                }
            }
        }
        true
    }

    /// Resolve a global constant name from an arbitrary `(chunk, globals)` pair
    /// (used when materializing an elided `GetGlobal` slot during JIT deopt).
    #[cfg(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    ))]
    fn lookup_global_for_deopt(
        func: &VmFunc,
        globals: &crate::value::Ref<HashMap<String, Value>>,
        gidx: u16,
    ) -> Option<Value> {
        let Value::Str(name) = func.chunk.constants.get(gidx as usize)? else {
            return None;
        };
        let g = crate::value::lock_ref(globals);
        if let Some(v) = g.get(name.as_ref()) {
            return Some(v.clone());
        }
        crate::stdlib::resolve_builtin_native(name.as_ref()).map(Value::Native)
    }

    /// Attempt to compile (if hot) and execute a Tier-1 JIT function directly
    /// with scalar `args`. Returns:
    /// - `None`: ineligible, not yet hot, non-scalar args, or guard failed -> run Tier-0.
    /// - `Some(Ok(ret_val))`: completed natively!
    /// - `Some(Err((orig_ip, slots)))`: deopted natively; caller must materialize
    ///   `(orig_ip, slots)` into a `CallFrame` and resume Tier-0.
    #[cfg(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    ))]
    #[allow(clippy::too_many_arguments)]
    fn try_exec_jit_direct(
        &mut self,
        func: &Arc<VmFunc>,
        globals: &crate::value::Ref<HashMap<String, Value>>,
        dec: &Arc<decode::DecodedChunk>,
        args: &[Value],
        call_depth: usize,
        cancel_poll: &mut u32,
        poll_limit: u32,
    ) -> Option<Result<Value, (usize, Vec<Value>)>> {
        if !self.jit_effectively_enabled()
            || func.own_upvalues != 0
            || !func.upvalues.is_empty()
            || args.len() < func.min_arity
            || args.len() > func.arity
            || func.arity > jit::MAX_JIT_ARITY
        {
            return None;
        }
        let slot = match dec.jit.get() {
            Some(s) => s,
            None => {
                if self.jit_config.mode == jit::JitMode::Auto
                    && dec.jit_queued.load(std::sync::atomic::Ordering::Relaxed)
                {
                    return None;
                }
                let is_tiny = jit::is_tiny_loop_free_leaf(dec);
                let (hot, compile_sync) = if self.jit_config.mode == jit::JitMode::Eager {
                    (true, true)
                } else {
                    self.should_tier_up_auto_fn(dec.feedback.calls(), is_tiny)
                };
                if !hot {
                    return None;
                }
                if !jit::is_chunk_eligible(
                    &func.chunk,
                    dec,
                    func.name.as_deref(),
                    func.arity,
                    self.jit_config.mode,
                ) {
                    if !(self.jit_config.mode == jit::JitMode::Auto
                        && is_tiny
                        && !jit::is_llvm_loaded())
                    {
                        dec.jit.get_or_init(|| jit::JitCacheSlot::Ineligible);
                    }
                    return None;
                }
                if self.jit_config.mode == jit::JitMode::Auto && !compile_sync {
                    if !dec
                        .jit_queued
                        .swap(true, std::sync::atomic::Ordering::AcqRel)
                    {
                        jit::enqueue_bg_chunk(
                            func.chunk.clone(),
                            dec.clone(),
                            func.name.clone(),
                            func.arity,
                            self.jit_config.code_cache_mb,
                        );
                    }
                    return None;
                }
                dec.jit.get_or_init(|| {
                    match jit::compile_chunk(
                        &func.chunk,
                        dec,
                        func.name.as_deref(),
                        func.arity,
                        self.jit_config.code_cache_mb,
                    ) {
                        Some(compiled) => jit::JitCacheSlot::Compiled(compiled),
                        None => jit::JitCacheSlot::Ineligible,
                    }
                })
            }
        };
        let compiled = match slot {
            jit::JitCacheSlot::Compiled(c) => c,
            jit::JitCacheSlot::Ineligible => return None,
        };
        if !self.verify_jit_guards(func, globals, &compiled.guards) {
            return None;
        }
        let mut in_tags = [0i64; jit::MAX_JIT_ARITY];
        let mut in_vals = [0i64; jit::MAX_JIT_ARITY];
        for (i, a) in args.iter().enumerate() {
            let (t, v) = jit::encode_scalar(a)?;
            in_tags[i] = t;
            in_vals[i] = v;
        }
        // p1_t4: fill omitted trailing scalar default parameters directly at JIT entry.
        if args.len() < func.arity {
            let expected_defs = func.arity - func.min_arity;
            if func.defaults.len() != expected_defs {
                return None;
            }
            for i in args.len()..func.arity {
                let def_val = func.defaults.get(i - func.min_arity)?;
                let (t, v) = jit::encode_scalar(def_val)?;
                in_tags[i] = t;
                in_vals[i] = v;
            }
        }
        let has_limits =
            self.budget.is_some() || self.wall_clock.is_some() || self.mem_limit.is_some();
        let effective_poll_limit = if has_limits {
            poll_limit as u64
        } else {
            4_194_304u64
        };
        let mut poll_u64 = if has_limits {
            *cancel_poll as u64
        } else {
            0u64
        };
        let res = compiled.native.call(
            &in_tags[..compiled.arity],
            &in_vals[..compiled.arity],
            &mut self.jit_out_tags[..compiled.max_slots],
            &mut self.jit_out_vals[..compiled.max_slots],
            &mut poll_u64,
            effective_poll_limit,
            call_depth as u64,
            self.max_depth as u64,
        );
        if has_limits {
            *cancel_poll = poll_u64.min(u32::MAX as u64) as u32;
        } else if poll_u64 >= effective_poll_limit {
            *cancel_poll = poll_limit;
        } else {
            *cancel_poll = (*cancel_poll).saturating_add(1).min(poll_limit);
        }
        if res.status == jit::JIT_STATUS_RETURN {
            return Some(Ok(jit::decode_scalar(res.ret_tag, res.ret_bits)));
        }
        // Exact Tier-0 deoptimization recovery (`JitDeoptPoint`).
        let dp = *compiled.deopt_points.get(res.deopt_id as usize)?;
        let mut slots = Vec::with_capacity((dp.live_slots as usize).max(16));
        for i in 0..dp.live_slots as usize {
            slots.push(jit::decode_scalar(
                self.jit_out_tags[i],
                self.jit_out_vals[i],
            ));
        }
        if let Some((slot_idx, gidx)) = dp.restore_callee {
            if let Some(callee) = Self::lookup_global_for_deopt(func, globals, gidx) {
                if (slot_idx as usize) < slots.len() {
                    slots[slot_idx as usize] = callee;
                }
            }
        }
        self.jit_skip_next_entry = true;
        Some(Err((dp.orig_ip as usize, slots)))
    }

    /// Snapshot globals, method targets, and field slot layouts referenced in
    /// `[header_pc .. end_pc_excl]` so background OSR compiles cleanly (`p7_5`).
    #[cfg(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    ))]
    fn snapshot_osr_loop(
        chunk: &bytecode::Chunk,
        dec: &decode::DecodedChunk,
        header_pc: usize,
        globals: &crate::value::Ref<std::collections::HashMap<String, Value>>,
        slots_ref: &[Value],
    ) -> jit::BgOsrSnapshot {
        use crate::value::collections::FxHashMap;
        let mut loop_end_pc = header_pc;
        for (pc, ins) in dec.insts.iter().enumerate().skip(header_pc) {
            if (matches!(
                ins.op,
                decode::DecodedOp::Jump
                    | decode::DecodedOp::JumpIfFalse
                    | decode::DecodedOp::JumpIfTrue
                    | decode::DecodedOp::Loop
                    | decode::DecodedOp::IncCmpJumpLocal
                    | decode::DecodedOp::AddLocalIncCmpJump
                    | decode::DecodedOp::IncMulCmpJumpLocal
                    | decode::DecodedOp::CmpJumpLocal2
                    | decode::DecodedOp::CmpJumpLocalConst
                    | decode::DecodedOp::MulCmpJumpLocal3
                    | decode::DecodedOp::ModEqZeroJump
                    | decode::DecodedOp::CallGlobal1CmpConstJump
            ) || (ins.op == decode::DecodedOp::CmpEqStrIndexLocal && (ins.aux & 2) != 0))
                && ins.d as usize == header_pc
            {
                loop_end_pc = pc;
            }
        }
        let end_excl = (loop_end_pc + 1).min(dec.insts.len());
        let mut globals_map: FxHashMap<u16, jit::OsrFnSnapshot> = FxHashMap::default();
        let mut invokes_map: jit::OsrInvokesMap = FxHashMap::default();
        let mut fields_map: FxHashMap<(u16, u16), (u64, u16)> = FxHashMap::default();
        let mut gidx_list: Vec<u16> = Vec::new();
        let mut invoke_req: Vec<(u16, u16)> = Vec::new();
        let mut field_req: Vec<(u16, u16)> = Vec::new();
        let mut recent_locals: Vec<u16> = Vec::new();

        for ins in &dec.insts[header_pc..end_excl] {
            match ins.op {
                decode::DecodedOp::GetGlobal | decode::DecodedOp::CallGlobal1 => {
                    if !gidx_list.contains(&ins.a) {
                        gidx_list.push(ins.a);
                    }
                }
                decode::DecodedOp::GetLocal => {
                    recent_locals.push(ins.a);
                    if recent_locals.len() > 8 {
                        recent_locals.remove(0);
                    }
                }
                decode::DecodedOp::InvokeLocal0 | decode::DecodedOp::InvokeLocal1 => {
                    let pair = (ins.a, ins.b);
                    if !invoke_req.contains(&pair) {
                        invoke_req.push(pair);
                    }
                }
                decode::DecodedOp::Invoke => {
                    for &ls in &recent_locals {
                        let pair = (ls, ins.a);
                        if !invoke_req.contains(&pair) {
                            invoke_req.push(pair);
                        }
                    }
                    recent_locals.clear();
                }
                decode::DecodedOp::FieldGetLocal
                | decode::DecodedOp::FieldSetLocalPop
                | decode::DecodedOp::FieldAugLocalPop => {
                    let pair = (ins.a, ins.b);
                    if !field_req.contains(&pair) {
                        field_req.push(pair);
                    }
                }
                _ => {}
            }
        }
        if !gidx_list.is_empty() {
            crate::value::with_ref(globals, |g| {
                for &gidx in &gidx_list {
                    if let Some(Value::Str(name)) = chunk.constants.get(gidx as usize) {
                        if let Some(Value::VFunc(vf)) = g.get(name.as_ref()) {
                            globals_map.insert(
                                gidx,
                                jit::OsrFnSnapshot::from_vm_func(vf, Arc::as_ptr(vf) as usize),
                            );
                        }
                    }
                }
            });
        }
        for (obj_slot, name_cidx) in invoke_req {
            if let Some(Value::Str(mname)) = chunk.constants.get(name_cidx as usize) {
                if let Some(Value::VInstance(inst_ref)) = slots_ref.get(obj_slot as usize) {
                    if let Some(val) = inst_ref.with_ref(|ib| {
                        let (_, mfunc) = ib.class.flat_methods.get(mname.as_ref())?;
                        Some((
                            ib.class.id,
                            jit::OsrFnSnapshot::from_vm_func(mfunc, Arc::as_ptr(mfunc) as usize),
                            Arc::new(ib.class.slot_index.clone()),
                        ))
                    }) {
                        invokes_map.insert((obj_slot, name_cidx), val);
                    }
                }
            }
        }
        for (obj_slot, name_cidx) in field_req {
            if let Some(Value::Str(fname)) = chunk.constants.get(name_cidx as usize) {
                if let Some(Value::VInstance(inst_ref)) = slots_ref.get(obj_slot as usize) {
                    if let Some(pair) = inst_ref.with_ref(|ib| {
                        let &fidx = ib.class.slot_index.get(fname.as_ref())?;
                        Some((ib.class.id, fidx as u16))
                    }) {
                        fields_map.insert((obj_slot, name_cidx), pair);
                    }
                }
            }
        }
        jit::BgOsrSnapshot {
            globals: globals_map,
            invokes: invokes_map,
            fields: fields_map,
        }
    }

    /// Attempt to enter a Tier-1 Loop-OSR compiled loop at decoded `header_pc` (`Phase 4`).
    /// Returns:
    /// - `None`: not hot / ineligible / guard miss -> continue Tier-0 at `header_pc`.
    /// - `Some(Some(exit_pc))`: normal loop exit; caller jumps directly to `exit_pc`.
    /// - `Some(None)`: poll safepoint / overflow / div0 / guard deopt; frame IP & slots
    ///   are restored and caller returns `None` from `run_decoded_loop`.
    #[cfg(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    ))]
    fn try_exec_osr_loop(
        &mut self,
        nf: usize,
        cur_dec: &Arc<decode::DecodedChunk>,
        header_pc: usize,
        cancel_poll: &mut u32,
        poll_limit: u32,
    ) -> Option<Option<usize>> {
        if !self.jit_effectively_enabled()
            || self.pending_str.is_some()
            || !self.frames[nf].forin_gens.is_empty()
        {
            return None;
        }
        let (osr_queued, osr_cell) = cur_dec.osr_entry(header_pc)?;
        let fb_osr = self.frames[nf].slot_base;
        let header_depth = self.reg_stack.len() - fb_osr;
        if header_depth > jit::MAX_JIT_SLOTS {
            return None;
        }
        let slot = match osr_cell.get() {
            Some(s) => s,
            None => {
                if self.jit_config.mode == jit::JitMode::Auto
                    && osr_queued.load(std::sync::atomic::Ordering::Relaxed)
                {
                    return None;
                }
                let func = self.frames[nf].func.clone();
                let globals = self.frames[nf].globals.clone();
                let slots_ref = &self.reg_stack[fb_osr..];
                let compile_sync = if self.jit_config.mode == jit::JitMode::Eager {
                    if !jit::is_osr_eligible(&func.chunk, cur_dec, header_pc, header_depth) {
                        osr_cell.get_or_init(|| jit::OsrCacheSlot::Ineligible);
                        return None;
                    }
                    true
                } else {
                    let backedges = cur_dec.feedback.backedges();
                    let warm = jit::is_llvm_loaded();
                    let min_thresh = if warm {
                        self.jit_config.threshold_osr.min(jit::WARM_THRESHOLD_OSR)
                    } else {
                        self.jit_config.threshold_osr
                    };
                    if backedges < min_thresh {
                        return None;
                    }
                    if !jit::is_osr_eligible(&func.chunk, cur_dec, header_pc, header_depth) {
                        osr_cell.get_or_init(|| jit::OsrCacheSlot::Ineligible);
                        return None;
                    }
                    if self.jit_config.threshold_osr < jit::DEFAULT_THRESHOLD_OSR {
                        false
                    } else {
                        match jit::evaluate_osr_cost_model(
                            &func.chunk,
                            cur_dec,
                            header_pc,
                            slots_ref,
                            warm,
                        ) {
                            jit::OsrTierDecision::CompileSync => true,
                            jit::OsrTierDecision::CompileBg => false,
                            jit::OsrTierDecision::Skip => return None,
                            jit::OsrTierDecision::Unknown => {
                                let fallback_ok = backedges >= 250_000
                                    && self.should_tier_up_auto(
                                        backedges,
                                        250_000,
                                        jit::WARM_THRESHOLD_OSR,
                                        250_000,
                                    );
                                if !fallback_ok {
                                    return None;
                                }
                                false
                            }
                        }
                    }
                };
                if self.jit_config.mode == jit::JitMode::Auto && !compile_sync {
                    if !osr_queued.swap(true, std::sync::atomic::Ordering::AcqRel) {
                        let snap = Self::snapshot_osr_loop(
                            &func.chunk,
                            cur_dec,
                            header_pc,
                            &globals,
                            slots_ref,
                        );
                        jit::enqueue_bg_osr(
                            func.chunk.clone(),
                            cur_dec.clone(),
                            header_pc,
                            header_depth,
                            self.jit_config.code_cache_mb,
                            snap,
                        );
                    }
                    return None;
                }
                osr_cell.get_or_init(|| {
                    match jit::compile_osr_loop(
                        &func.chunk,
                        cur_dec,
                        header_pc,
                        header_depth,
                        self.jit_config.code_cache_mb,
                        |gidx| {
                            let Value::Str(name) = func.chunk.constants.get(gidx as usize)? else {
                                return None;
                            };
                            let g = crate::value::lock_ref(&globals);
                            match g.get(name.as_ref()) {
                                Some(Value::VFunc(vf)) => Some(vf.clone()),
                                _ => None,
                            }
                        },
                        |obj_slot, name_cidx| {
                            let Value::Str(mname) = func.chunk.constants.get(name_cidx as usize)?
                            else {
                                return None;
                            };
                            let Some(Value::VInstance(inst_ref)) = slots_ref.get(obj_slot as usize)
                            else {
                                return None;
                            };
                            inst_ref.with_ref(|ib| {
                                let (_, mfunc) = ib.class.flat_methods.get(mname.as_ref())?;
                                Some((ib.class.id, mfunc.clone(), ib.class.clone()))
                            })
                        },
                        |obj_slot, name_cidx| {
                            let Value::Str(fname) = func.chunk.constants.get(name_cidx as usize)?
                            else {
                                return None;
                            };
                            let Some(Value::VInstance(inst_ref)) = slots_ref.get(obj_slot as usize)
                            else {
                                return None;
                            };
                            inst_ref.with_ref(|ib| {
                                let &fidx = ib.class.slot_index.get(fname.as_ref())?;
                                Some((ib.class.id, fidx as u16))
                            })
                        },
                    ) {
                        Some(compiled) => jit::OsrCacheSlot::Compiled(compiled),
                        None => jit::OsrCacheSlot::Ineligible,
                    }
                })
            }
        };
        let compiled = match slot {
            jit::OsrCacheSlot::Compiled(c) => {
                cur_dec
                    .has_compiled_osr
                    .store(true, std::sync::atomic::Ordering::Release);
                c
            }
            jit::OsrCacheSlot::Ineligible => return None,
        };
        if compiled.header_depth != header_depth {
            return None;
        }
        let func = self.frames[nf].func.clone();
        let globals = self.frames[nf].globals.clone();
        if !self.verify_jit_guards(&func, &globals, &compiled.guards) {
            return None;
        }

        let active_mask = compiled.read_mask | compiled.write_mask;
        let mut in_tags = [0i64; jit::MAX_JIT_SLOTS];
        let mut in_vals = [0i64; jit::MAX_JIT_SLOTS];
        for s in 0..header_depth {
            if (active_mask & (1u64 << s)) != 0 {
                let (t, v) = jit::encode_scalar(&self.reg_stack[fb_osr + s])?;
                in_tags[s] = t;
                in_vals[s] = v;
            }
        }
        if let Some(ref hi) = compiled.hoisted_instance {
            let Some(Value::VInstance(inst_ref)) =
                self.reg_stack.get(fb_osr + hi.local_slot as usize)
            else {
                return None;
            };
            let ok = inst_ref.with_ref(|ib| {
                if ib.class.id != hi.class_id {
                    return false;
                }
                for hf in &hi.fields {
                    let Some(fv) = ib.slots.get(hf.field_idx as usize) else {
                        return false;
                    };
                    let Some((t, v)) = jit::encode_scalar(fv) else {
                        return false;
                    };
                    in_tags[hf.jit_slot as usize] = t;
                    in_vals[hf.jit_slot as usize] = v;
                }
                true
            });
            if !ok {
                return None;
            }
        }

        let mut str_pins: Vec<crate::value::ThinArcStr> =
            Vec::with_capacity(compiled.hoisted_strs.len());
        for hs in &compiled.hoisted_strs {
            let Some(Value::Str(s)) = self.reg_stack.get(fb_osr + hs.local_slot as usize) else {
                return None;
            };
            if !s.is_ascii() {
                return None;
            }
            in_tags[hs.jit_slot as usize] = s.len() as i64;
            in_vals[hs.jit_slot as usize] = s.as_bytes().as_ptr() as usize as i64;
            str_pins.push(s.clone());
        }
        let mut vec_meta: Vec<(usize, crate::value::Ref<collections::VecData>, bool)> =
            Vec::with_capacity(compiled.hoisted_vecs.len());
        let mut map_meta: Vec<(usize, crate::value::Ref<collections::MapData>)> =
            Vec::with_capacity(compiled.hoisted_map_keys.len());
        for hv in &compiled.hoisted_vecs {
            match self.reg_stack.get(fb_osr + hv.local_slot as usize) {
                Some(Value::List(d) | Value::VecDyn(d)) => {
                    let ptr_id = Arc::as_ptr(d) as usize;
                    if let Some(entry) = vec_meta.iter_mut().find(|(p, _, _)| *p == ptr_id) {
                        entry.2 |= hv.writable;
                    } else {
                        vec_meta.push((ptr_id, d.clone(), hv.writable));
                    }
                }
                Some(Value::Str(s)) => {
                    if hv.writable || !s.is_ascii_fast() {
                        return None;
                    }
                    str_pins.push(s.clone());
                }
                Some(Value::Map(m)) => {
                    if hv.writable {
                        return None;
                    }
                    let ptr_id = Arc::as_ptr(m) as usize;
                    if !map_meta.iter().any(|(p, _)| *p == ptr_id) {
                        map_meta.push((ptr_id, m.clone()));
                    }
                }
                _ => return None,
            }
        }
        for mk in &compiled.hoisted_map_keys {
            let Some(Value::Map(m)) = self.reg_stack.get(fb_osr + mk.local_slot as usize) else {
                return None;
            };
            let ptr_id = Arc::as_ptr(m) as usize;
            if !map_meta.iter().any(|(p, _)| *p == ptr_id) {
                map_meta.push((ptr_id, m.clone()));
            }
        }
        if vec_meta.len() > 1 {
            vec_meta.sort_unstable_by_key(|(p, _, _)| *p);
        }
        if map_meta.len() > 1 {
            map_meta.sort_unstable_by_key(|(p, _)| *p);
        }
        let mut locked_vecs: Vec<(
            usize,
            bool,
            crate::value::FastMutexGuard<'_, collections::VecData>,
        )> = Vec::with_capacity(vec_meta.len());
        for (ptr_id, ref arc, writable) in &vec_meta {
            locked_vecs.push((*ptr_id, *writable, crate::value::lock_ref(arc)));
        }
        let mut locked_maps: Vec<(
            usize,
            crate::value::FastMutexGuard<'_, collections::MapData>,
        )> = Vec::with_capacity(map_meta.len());
        for (ptr_id, ref arc) in &map_meta {
            locked_maps.push((*ptr_id, crate::value::lock_ref(arc)));
        }
        for hv in &compiled.hoisted_vecs {
            match self.reg_stack.get(fb_osr + hv.local_slot as usize) {
                Some(Value::List(d) | Value::VecDyn(d)) => {
                    let ptr_id = Arc::as_ptr(d) as usize;
                    let (_, _, guard) = locked_vecs.iter_mut().find(|(p, _, _)| *p == ptr_id)?;
                    match guard.storage_mut() {
                        collections::VecStorage::Int(v) => {
                            in_tags[hv.jit_slot as usize] = (v.len() as i64) << 2;
                            in_vals[hv.jit_slot as usize] = v.as_mut_ptr() as usize as i64;
                        }
                        collections::VecStorage::Float(v) => {
                            in_tags[hv.jit_slot as usize] = ((v.len() as i64) << 2) | 1;
                            in_vals[hv.jit_slot as usize] = v.as_mut_ptr() as usize as i64;
                        }
                        _ => {
                            return None;
                        }
                    }
                }
                Some(Value::Str(s)) => {
                    in_tags[hv.jit_slot as usize] = ((s.len() as i64) << 2) | 2;
                    in_vals[hv.jit_slot as usize] = s.as_bytes().as_ptr() as usize as i64;
                }
                Some(Value::Map(m)) => {
                    let ptr_id = Arc::as_ptr(m) as usize;
                    let (_, guard) = locked_maps.iter_mut().find(|(p, _)| *p == ptr_id)?;
                    if guard.namespace {
                        return None;
                    }
                    let (slots_ptr, mask) = guard.ensure_dense_sso_i64()?;
                    in_tags[hv.jit_slot as usize] = ((mask as i64) << 2) | 3;
                    in_vals[hv.jit_slot as usize] = slots_ptr as usize as i64;
                }
                _ => return None,
            }
        }
        for mk in &compiled.hoisted_map_keys {
            let Some(Value::Map(m)) = self.reg_stack.get(fb_osr + mk.local_slot as usize) else {
                return None;
            };
            let ptr_id = Arc::as_ptr(m) as usize;
            let (_, guard) = locked_maps.iter().find(|(p, _)| *p == ptr_id)?;
            if guard.namespace {
                return None;
            }
            let cached_ptr = mk.cached_map_ptr.load(std::sync::atomic::Ordering::Relaxed);
            let cached_gen = mk.cached_gen.load(std::sync::atomic::Ordering::Relaxed);
            let idx = if cached_ptr == ptr_id && cached_gen == guard.generation {
                mk.cached_idx.load(std::sync::atomic::Ordering::Relaxed) as usize
            } else {
                let (ks, h) = cur_dec.str_keys.get(mk.str_key_idx as usize)?;
                let found = guard.find_str_bytes_with_hash(ks.as_bytes(), *h)?;
                mk.cached_idx
                    .store(found as u32, std::sync::atomic::Ordering::Relaxed);
                mk.cached_gen
                    .store(guard.generation, std::sync::atomic::Ordering::Relaxed);
                mk.cached_map_ptr
                    .store(ptr_id, std::sync::atomic::Ordering::Relaxed);
                found
            };
            let val = guard.get_value_at(idx)?;
            let (t, v) = jit::encode_scalar_or_sso(val)?;
            in_tags[mk.jit_slot as usize] = t;
            in_vals[mk.jit_slot as usize] = v;
        }
        for hl in &compiled.hoisted_lens {
            let len_i: i64 = match self.reg_stack.get(fb_osr + hl.local_slot as usize) {
                Some(Value::List(d) | Value::VecDyn(d)) => {
                    let ptr_id = Arc::as_ptr(d) as usize;
                    if let Some((_, _, g)) = locked_vecs.iter().find(|(p, _, _)| *p == ptr_id) {
                        g.len() as i64
                    } else {
                        crate::value::with_ref(d, |g| g.len() as i64)
                    }
                }
                Some(Value::Str(s)) => s.char_len() as i64,
                Some(Value::Bytes(b)) => crate::value::with_ref(b, |g| g.len() as i64),
                Some(Value::Map(m)) => {
                    let ptr_id = Arc::as_ptr(m) as usize;
                    if let Some((_, g)) = locked_maps.iter().find(|(p, _)| *p == ptr_id) {
                        if g.namespace {
                            return None;
                        }
                        g.len() as i64
                    } else {
                        crate::value::with_ref(m, |g| {
                            if g.namespace {
                                None
                            } else {
                                Some(g.len() as i64)
                            }
                        })?
                    }
                }
                Some(Value::Set(s)) => crate::value::with_ref(s, |g| g.items.len() as i64),
                Some(Value::Tuple(t)) => crate::value::with_ref(t, |g| g.len() as i64),
                _ => return None,
            };
            in_tags[hl.jit_slot as usize] = jit::JIT_TAG_INT;
            in_vals[hl.jit_slot as usize] = len_i;
        }

        let has_limits =
            self.budget.is_some() || self.wall_clock.is_some() || self.mem_limit.is_some();
        let effective_poll_limit = if has_limits {
            poll_limit as u64
        } else {
            4_194_304u64
        };
        let mut poll_u64 = if has_limits {
            *cancel_poll as u64
        } else {
            0u64
        };
        let res = compiled.native.call(
            &in_tags[..compiled.max_slots],
            &in_vals[..compiled.max_slots],
            &mut self.jit_out_tags[..compiled.max_slots],
            &mut self.jit_out_vals[..compiled.max_slots],
            &mut poll_u64,
            effective_poll_limit,
            self.depth as u64,
            self.max_depth as u64,
        );
        for (_, writable, ref mut guard) in &mut locked_vecs {
            if *writable {
                guard.bump_data();
            }
        }
        drop(locked_maps);
        drop(locked_vecs);
        drop(map_meta);
        drop(vec_meta);
        drop(str_pins);
        if has_limits {
            *cancel_poll = poll_u64.min(u32::MAX as u64) as u32;
        } else if poll_u64 >= effective_poll_limit {
            *cancel_poll = poll_limit;
        } else {
            *cancel_poll = (*cancel_poll).saturating_add(1).min(poll_limit);
        }

        let dp = *compiled.deopt_points.get(res.deopt_id as usize)?;

        // Write back hoisted instance fields on BOTH normal exit and deopt.
        if let Some(ref hi) = compiled.hoisted_instance {
            if let Some(Value::VInstance(inst_ref)) =
                self.reg_stack.get(fb_osr + hi.local_slot as usize).cloned()
            {
                inst_ref.with_mut(|ib| {
                    for hf in &hi.fields {
                        let js = hf.jit_slot as usize;
                        if let Some(dst) = ib.slots.get_mut(hf.field_idx as usize) {
                            *dst = jit::decode_scalar(self.jit_out_tags[js], self.jit_out_vals[js]);
                        }
                    }
                });
            }
        }

        // Write back modified scalar locals in `0..header_depth` + any operand stack values.
        for s in 0..header_depth {
            if fb_osr + s >= self.reg_stack.len() {
                break;
            }
            if (compiled.write_mask & (1u64 << s)) != 0 {
                self.reg_stack[fb_osr + s] =
                    jit::decode_scalar(self.jit_out_tags[s], self.jit_out_vals[s]);
            }
        }
        self.reg_stack.truncate(fb_osr + header_depth);
        let live = dp.live_slots as usize;
        for s in header_depth..live {
            self.reg_stack.push(jit::decode_scalar(
                self.jit_out_tags[s],
                self.jit_out_vals[s],
            ));
        }
        if let Some((slot_idx, gidx)) = dp.restore_callee {
            if let Some(callee) = Self::lookup_global_for_deopt(&func, &globals, gidx) {
                if fb_osr + (slot_idx as usize) < self.reg_stack.len() {
                    self.reg_stack[fb_osr + slot_idx as usize] = callee;
                }
            }
        }

        if let Some(exit_pc) = dp.target_pc {
            return Some(Some(exit_pc as usize));
        }
        self.frames[nf].ip = dp.orig_ip as usize;
        self.frames[nf].inst_ip = dp.orig_ip as usize;
        self.jit_skip_next_entry = true;
        Some(None)
    }

    #[cfg(not(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    )))]
    fn try_exec_osr_loop(
        &mut self,
        _nf: usize,
        _cur_dec: &Arc<decode::DecodedChunk>,
        _header_pc: usize,
        _cancel_poll: &mut u32,
        _poll_limit: u32,
    ) -> Option<Option<usize>> {
        None
    }

    #[cfg(not(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    )))]
    #[allow(clippy::too_many_arguments)]
    fn try_exec_jit_direct(
        &mut self,
        _func: &Arc<VmFunc>,
        _globals: &crate::value::Ref<HashMap<String, Value>>,
        _dec: &Arc<decode::DecodedChunk>,
        _args: &[Value],
        _call_depth: usize,
        _cancel_poll: &mut u32,
        _poll_limit: u32,
    ) -> Option<Result<Value, (usize, Vec<Value>)>> {
        None
    }

    /// Execute pre-decoded superinstructions while `obs == 0 && opt_enabled`
    /// with no captured locals or pending string buffers. Returns `Some(val)`
    /// when the top-level run finishes, or `None` to sync back to `run_loop`
    /// at the exact `frame.ip` for fallback / error / cancellation polling.
    fn run_decoded_loop(&mut self, cancel_poll: &mut u32, poll_limit: u32) -> Option<Value> {
        use decode::{BinKind, CmpKind, DecodedOp, StrPartKind};

        let mut nf = self.frames.len().checked_sub(1)?;
        let mut fb = self.frames[nf].slot_base;
        let mut cur_dec = self.decoded_for_frame(nf)?;
        let pc = cur_dec.ip_to_pc.get(self.frames[nf].ip).copied()?;
        if pc == u32::MAX {
            return None;
        }
        let mut pc_u = pc as usize;
        if pc_u == 0 {
            cur_dec
                .feedback
                .bump_call_capped(self.jit_config.threshold_calls.max(1024));
            self.note_jit_work(1);
            let queued_auto = self.jit_config.mode == jit::JitMode::Auto
                && cur_dec.jit.get().is_none()
                && cur_dec
                    .jit_queued
                    .load(std::sync::atomic::Ordering::Relaxed);
            let ready = !queued_auto
                && (cur_dec.jit.get().is_some()
                    || self.jit_config.mode == jit::JitMode::Eager
                    || self
                        .should_tier_up_auto_fn(
                            cur_dec.feedback.calls(),
                            jit::is_tiny_loop_free_leaf(&cur_dec),
                        )
                        .0);
            if ready
                && self.jit_effectively_enabled()
                && !matches!(cur_dec.jit.get(), Some(jit::JitCacheSlot::Ineligible))
                && !self
                    .handlers
                    .last()
                    .is_some_and(|h| h.frame_depth == self.frames.len())
                && self.frames[nf].guards.is_empty()
                && self.frames[nf].ctor_result.is_none()
            {
                let func_arc = self.frames[nf].func.clone();
                let globals_arc = self.frames[nf].globals.clone();
                let arity = func_arc.arity;
                if self.reg_stack.len() - fb == arity {
                    let args_copy: Vec<Value> = self.reg_stack[fb..].to_vec();
                    if let Some(jit_out) = self.try_exec_jit_direct(
                        &func_arc,
                        &globals_arc,
                        &cur_dec,
                        &args_copy,
                        self.depth,
                        cancel_poll,
                        poll_limit,
                    ) {
                        match jit_out {
                            Ok(ret_val) => {
                                let _ = self.pop_frame();
                                self.depth = self.depth.saturating_sub(1);
                                if self.frames.len() == self.stop {
                                    self.frame_pool.clear();
                                    return Some(ret_val);
                                }
                                self.reg_stack.push(ret_val);
                                return None;
                            }
                            Err((deopt_ip, deopt_slots)) => {
                                self.reg_stack.truncate(fb);
                                self.reg_stack.extend(deopt_slots);
                                self.frames[nf].ip = deopt_ip;
                                self.frames[nf].inst_ip = deopt_ip;
                                return None;
                            }
                        }
                    }
                }
            }
        }

        loop {
            let inst = *cur_dec.insts.get(pc_u)?;

            macro_rules! fallback {
                () => {{
                    self.flush_pending_str();
                    self.frames[nf].ip = inst.orig_ip as usize;
                    self.frames[nf].inst_ip = inst.orig_ip as usize;
                    return None;
                }};
            }

            macro_rules! flush_if {
                ($slot:expr) => {{
                    let _s = $slot;
                    if self
                        .pending_str
                        .as_ref()
                        .is_some_and(|&(f, ps, _)| f == nf && ps == _s)
                    {
                        self.flush_pending_str();
                    }
                }};
            }

            macro_rules! set_int_slot {
                ($slots:expr, $idx:expr, $val:expr) => {{
                    let v = $val;
                    if let Some(Value::Int(r)) = $slots.get_mut($idx) {
                        *r = v;
                    } else {
                        $slots[$idx] = Value::Int(v);
                    }
                }};
            }

            macro_rules! jump_to {
                ($target:expr) => {{
                    let target = $target;
                    if target <= pc_u {
                        *cancel_poll = cancel_poll.saturating_add(1);
                        let osr_cap = self.jit_config.threshold_osr.saturating_add(2_000_000);
                        if self.jit_config.threshold_osr < 64 || cur_dec.feedback.backedges() < 64 {
                            cur_dec.feedback.add_backedges_capped(1, osr_cap);
                        } else if (*cancel_poll & 63) == 0 {
                            cur_dec.feedback.add_backedges_capped(64, osr_cap);
                        }
                        if (*cancel_poll & 63) == 0 {
                            self.note_jit_work(64);
                        }
                        if *cancel_poll >= poll_limit {
                            let next_ip = cur_dec.insts[target].orig_ip as usize;
                            self.frames[nf].ip = next_ip;
                            self.frames[nf].inst_ip = next_ip;
                            return None;
                        }
                        if self.jit_config.mode != jit::JitMode::Off
                            && !cur_dec.osr_entries.is_empty()
                            && self.pending_str.is_none()
                            && self.frames[nf].forin_gens.is_empty()
                        {
                            let skip_auto_probe = self.jit_config.mode == jit::JitMode::Auto
                                && !cur_dec
                                    .has_compiled_osr
                                    .load(std::sync::atomic::Ordering::Relaxed)
                                && self.jit_config.threshold_osr >= 256
                                && (*cancel_poll & 255) != 0;
                            let try_osr = if skip_auto_probe {
                                false
                            } else {
                                match cur_dec.osr_entry(target) {
                                    Some((queued, cell)) => match cell.get() {
                                        Some(jit::OsrCacheSlot::Compiled(_)) => true,
                                        Some(jit::OsrCacheSlot::Ineligible) => false,
                                        None => {
                                            if self.jit_config.mode == jit::JitMode::Eager {
                                                true
                                            } else {
                                                let backedges = cur_dec.feedback.backedges();
                                                let warm = jit::is_llvm_loaded();
                                                let min_t = if warm {
                                                    self.jit_config
                                                        .threshold_osr
                                                        .min(jit::WARM_THRESHOLD_OSR)
                                                } else {
                                                    self.jit_config.threshold_osr
                                                };
                                                let check_due = self.jit_config.threshold_osr < 256
                                                    || (*cancel_poll & 255) == 0;
                                                let due = backedges >= min_t
                                                    && (self.jit_config.threshold_osr
                                                        < jit::DEFAULT_THRESHOLD_OSR
                                                        || (backedges < osr_cap
                                                            && (backedges & 16_383) <= 256));
                                                check_due
                                                    && !queued
                                                        .load(std::sync::atomic::Ordering::Relaxed)
                                                    && due
                                            }
                                        }
                                    },
                                    None => false,
                                }
                            };
                            if try_osr {
                                if let Some(osr_res) = self.try_exec_osr_loop(
                                    nf,
                                    &cur_dec,
                                    target,
                                    cancel_poll,
                                    poll_limit,
                                ) {
                                    match osr_res {
                                        Some(exit_pc) => {
                                            pc_u = exit_pc;
                                            continue;
                                        }
                                        None => return None,
                                    }
                                }
                            }
                        }
                    }
                    pc_u = target;
                }};
            }

            match inst.op {
                DecodedOp::StrAppendLocalConst => {
                    let s_slot = inst.a as usize;
                    let rhs_str = match self.frames[nf].func.chunk.constants.get(inst.b as usize) {
                        Some(Value::Str(s)) => s.clone(),
                        _ => fallback!(),
                    };
                    if let Some((f, ps, ref mut buf)) = self.pending_str {
                        if f == nf && ps == s_slot {
                            if crate::budget::append_string_checked(buf, rhs_str.as_ref()).is_err()
                            {
                                fallback!();
                            }
                            pc_u += 1;
                            continue;
                        }
                    }
                    let cur_opt = match self.reg_stack.get(fb + (s_slot)) {
                        Some(Value::Str(s)) => Some(s.clone()),
                        _ => None,
                    };
                    let Some(cur) = cur_opt else {
                        fallback!();
                    };
                    if self.pending_str.is_some() {
                        self.flush_pending_str();
                    }
                    let Ok(buf) =
                        crate::budget::concat_strings_checked(cur.as_ref(), rhs_str.as_ref())
                    else {
                        fallback!();
                    };
                    self.pending_str = Some((nf, s_slot, buf));
                    pc_u += 1;
                }
                DecodedOp::StrAppendMark => {
                    let s_slot = inst.a as usize;
                    if self.pending_str_tx.is_some() {
                        self.flush_pending_str();
                    }
                    if let Some((f, ps, ref buf)) = self.pending_str {
                        if f == nf && ps == s_slot {
                            let orig_len = buf.len();
                            let sentinel_pos = self.reg_stack.len() - fb;
                            self.pending_str_tx = Some((nf, s_slot, orig_len, sentinel_pos));
                            self.reg_stack.push(Value::Null);
                            pc_u += 1;
                            continue;
                        }
                    }
                    let cur_opt = match self.reg_stack.get(fb + (s_slot)) {
                        Some(Value::Str(s)) => Some(s.clone()),
                        _ => None,
                    };
                    if let Some(cur) = cur_opt {
                        if self.pending_str.is_some() {
                            self.flush_pending_str();
                        }
                        let orig_len = cur.len();
                        let sentinel_pos = self.reg_stack.len() - fb;
                        self.pending_str = Some((nf, s_slot, cur.as_ref().to_owned()));
                        self.pending_str_tx = Some((nf, s_slot, orig_len, sentinel_pos));
                        self.reg_stack.push(Value::Null);
                        pc_u += 1;
                    } else {
                        let Some(v) = self.reg_stack.get(fb + (s_slot)).cloned() else {
                            fallback!();
                        };
                        self.reg_stack.push(v);
                        pc_u += 1;
                    }
                }
                DecodedOp::StrAppendStep => {
                    let s_slot = inst.a as usize;
                    let slen = self.reg_stack.len() - fb;
                    if slen < 2 || s_slot >= slen - 2 {
                        fallback!();
                    }
                    let rhs = (self.reg_stack.len() > fb)
                        .then(|| self.reg_stack.pop().unwrap())
                        .unwrap();
                    let lhs = (self.reg_stack.len() > fb)
                        .then(|| self.reg_stack.pop().unwrap())
                        .unwrap();
                    let sentinel_pos = self.reg_stack.len() - fb;
                    if let Some((tx_f, tx_s, orig_len, tx_pos)) = self.pending_str_tx {
                        if tx_f == nf
                            && tx_s == s_slot
                            && tx_pos == sentinel_pos
                            && matches!(lhs, Value::Null)
                        {
                            if let Some((f, ps, ref mut buf)) = self.pending_str {
                                if f == nf && ps == s_slot {
                                    if let Value::Str(rs) = &rhs {
                                        if crate::budget::append_string_checked(buf, rs.as_ref())
                                            .is_ok()
                                        {
                                            self.reg_stack.push(Value::Null);
                                            pc_u += 1;
                                            continue;
                                        }
                                    }
                                    let real_lhs = Value::Str(buf.as_str().into());
                                    buf.truncate(orig_len);
                                    self.pending_str_tx = None;
                                    self.flush_pending_str();
                                    self.reg_stack.push(real_lhs);
                                    self.reg_stack.push(rhs);
                                    fallback!();
                                }
                            }
                        }
                    }
                    if let (Value::Int(a), Value::Int(b)) = (&lhs, &rhs) {
                        if let Some(sum) = a.checked_add(*b) {
                            self.reg_stack.push(Value::Int(sum));
                            pc_u += 1;
                            continue;
                        }
                    }
                    self.reg_stack.push(lhs);
                    self.reg_stack.push(rhs);
                    fallback!();
                }
                DecodedOp::StrAppendFinish => {
                    let s_slot = inst.a as usize;
                    let slen = self.reg_stack.len() - fb;
                    if slen < 2 || s_slot >= slen - 2 {
                        fallback!();
                    }
                    let rhs = (self.reg_stack.len() > fb)
                        .then(|| self.reg_stack.pop().unwrap())
                        .unwrap();
                    let lhs = (self.reg_stack.len() > fb)
                        .then(|| self.reg_stack.pop().unwrap())
                        .unwrap();
                    let sentinel_pos = self.reg_stack.len() - fb;
                    let tx = self.pending_str_tx.take();
                    if let Some((f, ps, ref mut buf)) = self.pending_str {
                        if f == nf && ps == s_slot && matches!(lhs, Value::Null) {
                            if let Value::Str(rs) = &rhs {
                                if crate::budget::append_string_checked(buf, rs.as_ref()).is_ok() {
                                    pc_u += 1;
                                    continue;
                                }
                            }
                            let real_lhs = Value::Str(buf.as_str().into());
                            if let Some((tx_f, tx_s, orig_len, tx_pos)) = tx {
                                if tx_f == nf && tx_s == s_slot && tx_pos == sentinel_pos {
                                    buf.truncate(orig_len);
                                }
                            }
                            self.flush_pending_str();
                            self.reg_stack.push(real_lhs);
                            self.reg_stack.push(rhs);
                            fallback!();
                        }
                    }
                    if let (Value::Str(ls), Value::Str(rs)) = (&lhs, &rhs) {
                        if self.pending_str.is_some() {
                            self.flush_pending_str();
                        }
                        if let Ok(buf) =
                            crate::budget::concat_strings_checked(ls.as_ref(), rs.as_ref())
                        {
                            self.pending_str = Some((nf, s_slot, buf));
                            pc_u += 1;
                            continue;
                        }
                    }
                    if matches!(lhs, Value::Null) {
                        if let (Some(Value::Str(cur)), Value::Str(rs)) =
                            (self.reg_stack.get(fb + (s_slot)), &rhs)
                        {
                            let cur_s = cur.clone();
                            if self.pending_str.is_some() {
                                self.flush_pending_str();
                            }
                            if let Ok(buf) =
                                crate::budget::concat_strings_checked(cur_s.as_ref(), rs.as_ref())
                            {
                                self.pending_str = Some((nf, s_slot, buf));
                                pc_u += 1;
                                continue;
                            }
                        }
                    }
                    if let (Value::Int(a), Value::Int(b)) = (&lhs, &rhs) {
                        if let Some(sum) = a.checked_add(*b) {
                            let slots = &mut self.reg_stack[fb..];
                            set_int_slot!(slots, s_slot, sum);
                            pc_u += 1;
                            continue;
                        }
                    }
                    let restore_lhs = if matches!(lhs, Value::Null)
                        && matches!(self.reg_stack.get(fb + (s_slot)), Some(Value::Str(_)))
                    {
                        self.reg_stack[fb + s_slot].clone()
                    } else {
                        lhs
                    };
                    self.reg_stack.push(restore_lhs);
                    self.reg_stack.push(rhs);
                    fallback!();
                }
                DecodedOp::AddLocalConst => {
                    let dst = inst.a as usize;
                    let src = inst.b as usize;
                    let c = cur_dec.int_consts[inst.c as usize];
                    let slots = &mut self.reg_stack[fb..];
                    if dst >= slots.len() {
                        fallback!();
                    }
                    let Some(&Value::Int(a)) = slots.get(src) else {
                        fallback!();
                    };
                    let Some(sum) = a.checked_add(c) else {
                        fallback!();
                    };
                    set_int_slot!(slots, dst, sum);
                    pc_u += 1;
                }
                DecodedOp::SubLocalConst => {
                    let dst = inst.a as usize;
                    let src = inst.b as usize;
                    let c = cur_dec.int_consts[inst.c as usize];
                    let slots = &mut self.reg_stack[fb..];
                    if dst >= slots.len() {
                        fallback!();
                    }
                    let Some(&Value::Int(a)) = slots.get(src) else {
                        fallback!();
                    };
                    let Some(diff) = a.checked_sub(c) else {
                        fallback!();
                    };
                    set_int_slot!(slots, dst, diff);
                    pc_u += 1;
                }
                DecodedOp::BinOpLocal2Set => {
                    let dst = inst.a as usize;
                    let sa = inst.b as usize;
                    let sb = inst.c as usize;
                    let bk = BinKind::from_u8(inst.aux);
                    if bk == BinKind::Add && dst == sa && sa != sb {
                        flush_if!(sb);
                        if let Some((f, ps, ref mut buf)) = self.pending_str {
                            if f == nf && ps == dst {
                                if let Some(Value::Str(rs)) = self.reg_stack.get(fb + (sb)) {
                                    if crate::budget::append_string_checked(buf, rs.as_ref())
                                        .is_ok()
                                    {
                                        pc_u += 1;
                                        continue;
                                    }
                                }
                                fallback!();
                            }
                        }
                        if let (Some(Value::Str(ls)), Some(Value::Str(rs))) =
                            (self.reg_stack.get(fb + (sa)), self.reg_stack.get(fb + (sb)))
                        {
                            let (ls, rs) = (ls.clone(), rs.clone());
                            if self.pending_str.is_some() {
                                self.flush_pending_str();
                            }
                            let Ok(buf) =
                                crate::budget::concat_strings_checked(ls.as_ref(), rs.as_ref())
                            else {
                                fallback!();
                            };
                            self.pending_str = Some((nf, dst, buf));
                            pc_u += 1;
                            continue;
                        }
                    }
                    let slots = &mut self.reg_stack[fb..];
                    if dst >= slots.len() {
                        fallback!();
                    }
                    let res_val = match (slots.get(sa), slots.get(sb)) {
                        (Some(&Value::Int(a)), Some(&Value::Int(b))) => match bk.eval_i64(a, b) {
                            Some(v) => Value::Int(v),
                            None => fallback!(),
                        },
                        (Some(&Value::Float(a)), Some(&Value::Float(b))) => {
                            Value::Float(bk.eval_f64(a, b))
                        }
                        (Some(&Value::Int(a)), Some(&Value::Float(b))) => {
                            Value::Float(bk.eval_f64(a as f64, b))
                        }
                        (Some(&Value::Float(a)), Some(&Value::Int(b))) => {
                            Value::Float(bk.eval_f64(a, b as f64))
                        }
                        _ => fallback!(),
                    };
                    if self
                        .pending_str
                        .as_ref()
                        .is_some_and(|&(f, ps, _)| f == nf && ps == dst)
                    {
                        self.pending_str = None;
                    }
                    match res_val {
                        Value::Int(v) => set_int_slot!(&mut self.reg_stack[fb..], dst, v),
                        other => self.reg_stack[fb + dst] = other,
                    }
                    pc_u += 1;
                }
                DecodedOp::IncMulCmpJumpLocal => {
                    let slot = inst.a as usize;
                    let step = cur_dec.int_consts[inst.b as usize];
                    let lim_slot = inst.c as usize;
                    let is_jtrue = inst.aux != 0;
                    let pops = inst.ext as usize;
                    let slots = &mut self.reg_stack[fb..];
                    let slen = slots.len();
                    if slen < pops || slot >= slen - pops || lim_slot >= slen - pops {
                        fallback!();
                    }
                    let Some(&Value::Int(cur)) = slots.get(slot) else {
                        fallback!();
                    };
                    let Some(next_v) = cur.checked_add(step) else {
                        fallback!();
                    };
                    let lim = if lim_slot == slot {
                        next_v
                    } else {
                        let Some(&Value::Int(l)) = slots.get(lim_slot) else {
                            fallback!();
                        };
                        l
                    };
                    let Some(prod) = next_v.checked_mul(next_v) else {
                        fallback!();
                    };
                    set_int_slot!(slots, slot, next_v);
                    if pops > 0 {
                        self.reg_stack.truncate(fb + (slen - pops));
                    }
                    self.close_dropped_forin_gens(nf);
                    if (prod <= lim) == is_jtrue {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::IncCmpJumpLocal => {
                    let slot = inst.a as usize;
                    let step = cur_dec.int_consts[inst.b as usize];
                    let lim_is_const = (inst.aux & 1) != 0;
                    let is_jtrue = (inst.aux & 2) != 0;
                    let cmp = CmpKind::from_u8(inst.aux >> 2);
                    let pops = inst.ext as usize;
                    let slots = &mut self.reg_stack[fb..];
                    let slen = slots.len();
                    if slen < pops || slot >= slen - pops {
                        fallback!();
                    }
                    let Some(&Value::Int(cur)) = slots.get(slot) else {
                        fallback!();
                    };
                    let Some(next_v) = cur.checked_add(step) else {
                        fallback!();
                    };
                    let lim = if lim_is_const {
                        cur_dec.int_consts[inst.c as usize]
                    } else if inst.c as usize >= slen - pops {
                        fallback!();
                    } else if inst.c as usize == slot {
                        next_v
                    } else {
                        let Some(&Value::Int(l)) = slots.get(inst.c as usize) else {
                            fallback!();
                        };
                        l
                    };
                    set_int_slot!(slots, slot, next_v);
                    if pops > 0 {
                        self.reg_stack.truncate(fb + (slen - pops));
                    }
                    self.close_dropped_forin_gens(nf);
                    if cmp.eval_i64(next_v, lim) == is_jtrue {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::AddLocalIncCmpJump => {
                    let sum_slot = inst.a as usize;
                    let idx_slot = inst.b as usize;
                    let lim_is_const = (inst.aux & 1) != 0;
                    let is_jtrue = (inst.aux & 2) != 0;
                    let cmp = CmpKind::from_u8(inst.aux >> 2);
                    let slots = &mut self.reg_stack[fb..];
                    let (Some(&Value::Int(cur_s)), Some(&Value::Int(cur_i))) =
                        (slots.get(sum_slot), slots.get(idx_slot))
                    else {
                        fallback!();
                    };
                    let Some(next_s) = cur_s.checked_add(cur_i) else {
                        fallback!();
                    };
                    let Some(next_i) = cur_i.checked_add(1) else {
                        fallback!();
                    };
                    let lim = if lim_is_const {
                        cur_dec.int_consts[inst.c as usize]
                    } else {
                        let Some(&Value::Int(l)) = slots.get(inst.c as usize) else {
                            fallback!();
                        };
                        l
                    };
                    set_int_slot!(slots, sum_slot, next_s);
                    set_int_slot!(slots, idx_slot, next_i);
                    if cmp.eval_i64(next_i, lim) == is_jtrue {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::CmpJumpLocal2 => {
                    let is_jtrue = (inst.aux & 1) != 0;
                    let cmp = CmpKind::from_u8(inst.aux >> 1);
                    let slots = &self.reg_stack[fb..];
                    let (Some(&Value::Int(a)), Some(&Value::Int(b))) =
                        (slots.get(inst.a as usize), slots.get(inst.b as usize))
                    else {
                        fallback!();
                    };
                    if cmp.eval_i64(a, b) == is_jtrue {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::CmpJumpLocalConst => {
                    let is_jtrue = (inst.aux & 1) != 0;
                    let cmp = CmpKind::from_u8(inst.aux >> 1);
                    let b = cur_dec.int_consts[inst.b as usize];
                    let Some(&Value::Int(a)) = self.reg_stack.get(fb + (inst.a as usize)) else {
                        fallback!();
                    };
                    if cmp.eval_i64(a, b) == is_jtrue {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::MulCmpJumpLocal3 => {
                    let is_jtrue = inst.aux != 0;
                    let slots = &self.reg_stack[fb..];
                    let (Some(&Value::Int(a)), Some(&Value::Int(b)), Some(&Value::Int(c))) = (
                        slots.get(inst.a as usize),
                        slots.get(inst.b as usize),
                        slots.get(inst.c as usize),
                    ) else {
                        fallback!();
                    };
                    let Some(prod) = a.checked_mul(b) else {
                        fallback!();
                    };
                    if (prod <= c) == is_jtrue {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::ModEqZeroJump => {
                    let is_jtrue = (inst.aux & 1) != 0;
                    let is_ne = (inst.aux & 2) != 0;
                    let k = cur_dec.int_consts[inst.c as usize];
                    let a_slot = inst.a as usize;
                    let b_slot = inst.b as usize;
                    let target = inst.d as usize;

                    let batch_cfg = if a_slot != b_slot {
                        let cand = if target == pc_u + 2 {
                            Some((pc_u + 2, true))
                        } else if target != pc_u + 1 {
                            Some((pc_u + 1, false))
                        } else {
                            None
                        };
                        cand.and_then(|(inc_pc, jump_to_inc)| {
                            let inc_i = cur_dec.insts.get(inc_pc)?;
                            if inc_i.d as usize != pc_u
                                || inc_i.ext != 0
                                || inc_i.a as usize != b_slot
                            {
                                return None;
                            }
                            let slots = &self.reg_stack[fb..];
                            let step = cur_dec.int_consts[inc_i.b as usize];
                            if inc_i.op == DecodedOp::IncMulCmpJumpLocal {
                                let lim_slot = inc_i.c as usize;
                                if lim_slot == b_slot {
                                    return None;
                                }
                                let &Value::Int(lim) = slots.get(lim_slot)? else {
                                    return None;
                                };
                                Some((
                                    inc_pc,
                                    jump_to_inc,
                                    true,
                                    step,
                                    lim,
                                    inc_i.aux != 0,
                                    CmpKind::Lt,
                                ))
                            } else if inc_i.op == DecodedOp::IncCmpJumpLocal {
                                let lim_is_const = (inc_i.aux & 1) != 0;
                                let lim = if lim_is_const {
                                    cur_dec.int_consts[inc_i.c as usize]
                                } else {
                                    let lim_slot = inc_i.c as usize;
                                    if lim_slot == b_slot {
                                        return None;
                                    }
                                    let &Value::Int(l) = slots.get(lim_slot)? else {
                                        return None;
                                    };
                                    l
                                };
                                Some((
                                    inc_pc,
                                    jump_to_inc,
                                    false,
                                    step,
                                    lim,
                                    (inc_i.aux & 2) != 0,
                                    CmpKind::from_u8(inc_i.aux >> 2),
                                ))
                            } else {
                                None
                            }
                        })
                    } else {
                        None
                    };

                    if let Some((inc_pc, jump_to_inc, is_mul_inc, step, lim, inc_jtrue, inc_cmp)) =
                        batch_cfg
                    {
                        let slots = &mut self.reg_stack[fb..];
                        if let (Some(&Value::Int(a)), Some(&Value::Int(mut b))) =
                            (slots.get(a_slot), slots.get(b_slot))
                        {
                            let mut steps: u32 = 0;
                            enum ModBatchEnd {
                                Fallback,
                                Exit(usize),
                                StayAtStart,
                                YieldAt(usize),
                            }
                            let mut bend_opt: Option<ModBatchEnd> = None;
                            if a >= 0
                                && a <= u32::MAX as i64
                                && b > 0
                                && b <= u32::MAX as i64
                                && step > 0
                                && step <= u32::MAX as i64
                                && lim >= 0
                                && lim <= u32::MAX as i64
                                && k >= 0
                                && k <= u32::MAX as i64
                                && (!is_mul_inc || b <= 65535)
                            {
                                let a_u = a as u32;
                                let mut b_u = b as u32;
                                let step_u = step as u32;
                                let lim_u = lim as u32;
                                let k_u = k as u32;
                                let max_b: u64 = if is_mul_inc { 65535 } else { u32::MAX as u64 };
                                loop {
                                    let rem = a_u % b_u;
                                    let cond = if is_ne { rem != k_u } else { rem == k_u };
                                    let take_exit = if jump_to_inc {
                                        cond != is_jtrue
                                    } else {
                                        cond == is_jtrue
                                    };
                                    if take_exit {
                                        let exit_pc = if jump_to_inc { pc_u + 1 } else { target };
                                        if !jump_to_inc && exit_pc <= pc_u {
                                            steps += 1;
                                            if (*cancel_poll).saturating_add(steps) >= poll_limit {
                                                bend_opt = Some(ModBatchEnd::YieldAt(exit_pc));
                                                break;
                                            }
                                        }
                                        bend_opt = Some(ModBatchEnd::Exit(exit_pc));
                                        break;
                                    }
                                    let next_b64 = (b_u as u64) + (step_u as u64);
                                    if next_b64 > max_b {
                                        break;
                                    }
                                    b_u = next_b64 as u32;
                                    let cont_loop = if is_mul_inc {
                                        (b_u * b_u <= lim_u) == inc_jtrue
                                    } else {
                                        (match inc_cmp {
                                            CmpKind::Lt => b_u < lim_u,
                                            CmpKind::Le => b_u <= lim_u,
                                            CmpKind::Gt => b_u > lim_u,
                                            CmpKind::Ge => b_u >= lim_u,
                                            CmpKind::Eq => b_u == lim_u,
                                            CmpKind::Ne => b_u != lim_u,
                                        }) == inc_jtrue
                                    };
                                    if cont_loop {
                                        steps += 1;
                                        if (*cancel_poll).saturating_add(steps) >= poll_limit {
                                            bend_opt = Some(ModBatchEnd::YieldAt(pc_u));
                                            break;
                                        }
                                        if steps >= 128 {
                                            bend_opt = Some(ModBatchEnd::StayAtStart);
                                            break;
                                        }
                                    } else {
                                        bend_opt = Some(ModBatchEnd::Exit(inc_pc + 1));
                                        break;
                                    }
                                }
                                b = b_u as i64;
                            }
                            let bend = match bend_opt {
                                Some(end) => end,
                                None => loop {
                                    let Some(rem) = a.checked_rem(b) else {
                                        break ModBatchEnd::Fallback;
                                    };
                                    let cond = if is_ne { rem != k } else { rem == k };
                                    let take_exit = if jump_to_inc {
                                        cond != is_jtrue
                                    } else {
                                        cond == is_jtrue
                                    };
                                    if take_exit {
                                        let exit_pc = if jump_to_inc { pc_u + 1 } else { target };
                                        if !jump_to_inc && exit_pc <= pc_u {
                                            steps += 1;
                                            if (*cancel_poll).saturating_add(steps) >= poll_limit {
                                                break ModBatchEnd::YieldAt(exit_pc);
                                            }
                                        }
                                        break ModBatchEnd::Exit(exit_pc);
                                    }
                                    let Some(next_b) = b.checked_add(step) else {
                                        break ModBatchEnd::Exit(inc_pc);
                                    };
                                    let cont_loop = if is_mul_inc {
                                        let Some(prod) = next_b.checked_mul(next_b) else {
                                            break ModBatchEnd::Exit(inc_pc);
                                        };
                                        b = next_b;
                                        (prod <= lim) == inc_jtrue
                                    } else {
                                        b = next_b;
                                        inc_cmp.eval_i64(next_b, lim) == inc_jtrue
                                    };
                                    if cont_loop {
                                        steps += 1;
                                        if (*cancel_poll).saturating_add(steps) >= poll_limit {
                                            break ModBatchEnd::YieldAt(pc_u);
                                        }
                                        if steps >= 128 {
                                            break ModBatchEnd::StayAtStart;
                                        }
                                    } else {
                                        break ModBatchEnd::Exit(inc_pc + 1);
                                    }
                                },
                            };
                            set_int_slot!(slots, b_slot, b);
                            *cancel_poll = cancel_poll.saturating_add(steps);
                            match bend {
                                ModBatchEnd::Fallback => fallback!(),
                                ModBatchEnd::Exit(next_pc) => {
                                    pc_u = next_pc;
                                    continue;
                                }
                                ModBatchEnd::StayAtStart => continue,
                                ModBatchEnd::YieldAt(ypc) => {
                                    let next_ip = cur_dec.insts[ypc].orig_ip as usize;
                                    self.frames[nf].ip = next_ip;
                                    self.frames[nf].inst_ip = next_ip;
                                    self.frames[nf].ret_pc = u32::MAX;
                                    return None;
                                }
                            }
                        }
                    }

                    let slots = &self.reg_stack[fb..];
                    let (Some(&Value::Int(a)), Some(&Value::Int(b))) =
                        (slots.get(a_slot), slots.get(b_slot))
                    else {
                        fallback!();
                    };
                    let Some(rem) = a.checked_rem(b) else {
                        fallback!();
                    };
                    let cond = if is_ne { rem != k } else { rem == k };
                    if cond == is_jtrue {
                        jump_to!(target);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::IndexGetLocal2 => {
                    flush_if!(inst.a as usize);
                    flush_if!(inst.b as usize);
                    if !self.frames[nf].forin_gens.is_empty() {
                        let maybe_t = match (
                            self.reg_stack.get(fb + (inst.a as usize)),
                            self.reg_stack.get(fb + (inst.b as usize)),
                        ) {
                            (Some(Value::Tuple(t)), Some(&Value::Int(idx))) => {
                                Some((Arc::clone(t), idx))
                            }
                            _ => None,
                        };
                        if let Some((t, idx)) = maybe_t {
                            if let Some(item) =
                                Self::take_forin_gen_item(&mut self.frames[nf].forin_gens, &t, idx)
                            {
                                self.reg_stack.push(item);
                                pc_u += 1;
                                continue;
                            }
                        }
                    }
                    let slots = &mut self.reg_stack[fb..];
                    let val_opt = match (slots.get(inst.a as usize), slots.get(inst.b as usize)) {
                        (Some(Value::Map(m)), Some(Value::Str(k))) => {
                            crate::value::with_ref(m, |guard| guard.get_str(k.as_ref()).cloned())
                        }
                        (Some(Value::Map(m)), Some(&Value::Int(k))) => {
                            crate::value::with_ref(m, |guard| guard.get_int(k).cloned())
                        }
                        (Some(Value::List(d) | Value::VecDyn(d)), Some(&Value::Int(idx))) => {
                            crate::value::with_ref(d, |guard| {
                                let len = guard.len();
                                let res = if idx < 0 { len as i64 + idx } else { idx };
                                if res >= 0 && (res as usize) < len {
                                    guard.get(res as usize)
                                } else {
                                    None
                                }
                            })
                        }
                        (Some(Value::Tuple(t)), Some(&Value::Int(idx))) => {
                            crate::value::with_ref(t, |items| {
                                let len = items.len();
                                let res = if idx < 0 { len as i64 + idx } else { idx };
                                if res >= 0 && (res as usize) < len {
                                    Some(items[res as usize].clone())
                                } else {
                                    None
                                }
                            })
                        }
                        (Some(Value::Vector(v)), Some(&Value::Int(idx))) => {
                            crate::value::with_ref(v, |guard| {
                                let len = guard.data.len();
                                let res = if idx < 0 { len as i64 + idx } else { idx };
                                if res >= 0 && (res as usize) < len {
                                    Some(Value::Float(guard.data[res as usize]))
                                } else {
                                    None
                                }
                            })
                        }
                        (Some(Value::Str(s)), Some(&Value::Int(idx))) => {
                            s.index_char_str(idx).ok().map(Value::Str)
                        }
                        (Some(Value::Matrix(m)), Some(&Value::Int(idx))) if idx >= 0 => {
                            crate::value::with_ref(m, |guard| {
                                guard.data.get(idx as usize).copied().map(Value::Float)
                            })
                        }
                        _ => None,
                    };
                    let Some(v) = val_opt else {
                        fallback!();
                    };
                    self.reg_stack.push(v);
                    pc_u += 1;
                }
                DecodedOp::IndexGetLocalConst => {
                    let cont = inst.a as usize;
                    flush_if!(cont);
                    let val_opt = match inst.aux {
                        1 => {
                            let map_ref = match self.reg_stack.get(fb + (cont)) {
                                Some(Value::Map(m)) => Some(m),
                                _ => None,
                            };
                            if let Some(m) = map_ref {
                                let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
                                let orig_ip = inst.orig_ip as usize;
                                if self.map_cache.is_empty() {
                                    let cap = if self.is_child_vm {
                                        CHILD_INVOKE_CACHE_SLOTS
                                    } else {
                                        INVOKE_CACHE_SLOTS
                                    };
                                    self.map_cache = vec![None; cap];
                                }
                                let cache_idx = invoke_cache_index_masked(
                                    chunk_ptr,
                                    orig_ip,
                                    self.map_cache.len(),
                                );
                                let (ref ks, h) = cur_dec.str_keys[inst.c as usize];
                                let cache_snapshot =
                                    self.map_cache[cache_idx].as_ref().and_then(|c| {
                                        if c.chunk_ptr == chunk_ptr
                                            && c.ip == orig_ip
                                            && c.name.as_str() == ks.as_str()
                                        {
                                            Some((
                                                c.shape_id,
                                                c.map.as_ref().map(|mp| Arc::as_ptr(mp) as usize),
                                                c.generation,
                                                c.index,
                                            ))
                                        } else {
                                            None
                                        }
                                    });
                                let (val, fill_info) = crate::value::with_ref(m, |guard| {
                                    let sid = guard.shape_id();
                                    if let Some((csid, cmap_ptr, cgen, idx_opt)) = cache_snapshot {
                                        if sid != 0 && csid == sid {
                                            return (
                                                idx_opt
                                                    .and_then(|i| guard.get_value_at(i).cloned()),
                                                None,
                                            );
                                        }
                                        if sid == 0
                                            && csid == 0
                                            && cmap_ptr == Some(Arc::as_ptr(m) as usize)
                                            && cgen == guard.generation
                                        {
                                            if let Some(idx) = idx_opt {
                                                if let Some(v) = guard.get_value_at(idx) {
                                                    return (Some(v.clone()), None);
                                                }
                                            } else {
                                                return (None, None);
                                            }
                                        }
                                    }
                                    let found = guard.find_str_with_hash(ks.as_str(), h);
                                    let v = found.and_then(|i| guard.get_value_at(i).cloned());
                                    (v, Some((sid, guard.generation, found)))
                                });
                                if let Some((sid, gen, found)) = fill_info {
                                    let chunk_arc = Arc::clone(&self.frames[nf].func.chunk);
                                    self.map_cache[cache_idx] = Some(MapFieldCache {
                                        _chunk: chunk_arc,
                                        chunk_ptr,
                                        ip: orig_ip,
                                        shape_id: sid,
                                        map: if sid != 0 { None } else { Some(Arc::clone(m)) },
                                        name: crate::value::ThinArcStr::from(ks.as_str()),
                                        generation: gen,
                                        index: found,
                                    });
                                }
                                val
                            } else {
                                None
                            }
                        }
                        2 => {
                            let slots = &self.reg_stack[fb..];
                            match (
                                slots.get(cont),
                                self.frames[nf].func.chunk.constants.get(inst.b as usize),
                            ) {
                                (
                                    Some(Value::List(d) | Value::VecDyn(d)),
                                    Some(&Value::Int(idx)),
                                ) => crate::value::with_ref(d, |guard| {
                                    let len = guard.len();
                                    let res = if idx < 0 { len as i64 + idx } else { idx };
                                    if res >= 0 && (res as usize) < len {
                                        guard.get(res as usize)
                                    } else {
                                        None
                                    }
                                }),
                                (Some(Value::Tuple(t)), Some(&Value::Int(idx))) => {
                                    crate::value::with_ref(t, |items| {
                                        let len = items.len();
                                        let res = if idx < 0 { len as i64 + idx } else { idx };
                                        if res >= 0 && (res as usize) < len {
                                            Some(items[res as usize].clone())
                                        } else {
                                            None
                                        }
                                    })
                                }
                                (Some(Value::Vector(v)), Some(&Value::Int(idx))) => {
                                    crate::value::with_ref(v, |guard| {
                                        let len = guard.data.len();
                                        let res = if idx < 0 { len as i64 + idx } else { idx };
                                        if res >= 0 && (res as usize) < len {
                                            Some(Value::Float(guard.data[res as usize]))
                                        } else {
                                            None
                                        }
                                    })
                                }
                                (Some(Value::Str(s)), Some(&Value::Int(idx))) => {
                                    s.index_char_str(idx).ok().map(Value::Str)
                                }
                                (Some(Value::Matrix(m)), Some(&Value::Int(idx))) if idx >= 0 => {
                                    crate::value::with_ref(m, |guard| {
                                        guard.data.get(idx as usize).copied().map(Value::Float)
                                    })
                                }
                                (Some(Value::Map(m)), Some(&Value::Int(idx))) => {
                                    crate::value::with_ref(m, |guard| guard.get_int(idx).cloned())
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    let Some(v) = val_opt else {
                        fallback!();
                    };
                    self.reg_stack.push(v);
                    pc_u += 1;
                }
                DecodedOp::AddLocalMulIndex2 => {
                    let dst = inst.a as usize;
                    let la = inst.b as usize;
                    let lb = inst.c as usize;
                    let idx_s = inst.d as usize;
                    if dst >= (self.reg_stack.len() - fb) {
                        fallback!();
                    }

                    // Try inner-loop batching when followed directly by `IncCmpJumpLocal`
                    // targeting this instruction (`j += 1; while j < n`).
                    let batch_info = cur_dec.insts.get(pc_u + 1).and_then(|next_i| {
                        if next_i.op == DecodedOp::IncCmpJumpLocal
                            && next_i.d as usize == pc_u
                            && next_i.a as usize == idx_s
                            && (next_i.aux & 2) != 0
                            && CmpKind::from_u8(next_i.aux >> 2) == CmpKind::Lt
                            && cur_dec.int_consts[next_i.b as usize] == 1
                            && dst != idx_s
                            && la != idx_s
                            && lb != idx_s
                        {
                            let lim_is_const = (next_i.aux & 1) != 0;
                            let lim_val = if lim_is_const {
                                Some(cur_dec.int_consts[next_i.c as usize])
                            } else {
                                let ls = next_i.c as usize;
                                if ls == dst || ls == idx_s {
                                    None
                                } else if let Some(&Value::Int(l)) = self.reg_stack.get(fb + (ls)) {
                                    Some(l)
                                } else {
                                    None
                                }
                            };
                            lim_val.map(|l| (l, cur_dec.int_consts[next_i.b as usize]))
                        } else {
                            None
                        }
                    });

                    let slots = &mut self.reg_stack[fb..];
                    if let (
                        Some(&Value::Int(mut s_cur)),
                        Some(&Value::Int(mut j_cur)),
                        Some(Value::List(da) | Value::VecDyn(da)),
                        Some(Value::List(db) | Value::VecDyn(db)),
                    ) = (
                        slots.get(dst),
                        slots.get(idx_s),
                        slots.get(la),
                        slots.get(lb),
                    ) {
                        if j_cur >= 0 {
                            if Arc::ptr_eq(da, db) {
                                let mut ga = crate::value::lock_ref(da);
                                if let Some((lim, _)) = batch_info {
                                    let len = ga.len();
                                    if j_cur < lim && (lim as usize) <= len {
                                        let budget_left =
                                            poll_limit.saturating_sub(*cancel_poll).max(1) as i64;
                                        let end = lim.min(j_cur + budget_left);
                                        let orig_j = j_cur;
                                        if let Some(dense) = ga.ensure_dense_i64_slice() {
                                            for &x in &dense[orig_j as usize..end as usize] {
                                                let Some(p) = x.checked_mul(x) else { break };
                                                let Some(ns) = s_cur.checked_add(p) else {
                                                    break;
                                                };
                                                s_cur = ns;
                                                j_cur += 1;
                                            }
                                        } else if let Some(sa) = ga.as_any_slice() {
                                            while j_cur < end {
                                                if let Value::Int(x) = sa[j_cur as usize] {
                                                    let Some(p) = x.checked_mul(x) else { break };
                                                    let Some(ns) = s_cur.checked_add(p) else {
                                                        break;
                                                    };
                                                    s_cur = ns;
                                                    j_cur += 1;
                                                } else {
                                                    break;
                                                }
                                            }
                                        }
                                        let steps = j_cur - orig_j;
                                        if steps > 0 {
                                            drop(ga);
                                            set_int_slot!(slots, dst, s_cur);
                                            set_int_slot!(slots, idx_s, j_cur);
                                            *cancel_poll = cancel_poll.saturating_add(steps as u32);
                                            let next_pc = if j_cur < lim { pc_u } else { pc_u + 2 };
                                            if *cancel_poll >= poll_limit {
                                                let next_ip =
                                                    cur_dec.insts[next_pc].orig_ip as usize;
                                                self.frames[nf].ip = next_ip;
                                                self.frames[nf].inst_ip = next_ip;
                                                return None;
                                            }
                                            pc_u = next_pc;
                                            continue;
                                        }
                                    }
                                }
                                if (j_cur as usize) < ga.len() {
                                    if let Some(x) = ga.get_i64(j_cur as usize) {
                                        if let Some(p) =
                                            x.checked_mul(x).and_then(|p| s_cur.checked_add(p))
                                        {
                                            drop(ga);
                                            set_int_slot!(slots, dst, p);
                                            pc_u += 1;
                                            continue;
                                        }
                                    }
                                }
                            } else {
                                let mut ga = crate::value::lock_ref(da);
                                let mut gb = crate::value::lock_ref(db);
                                if let Some((lim, _)) = batch_info {
                                    let min_len = ga.len().min(gb.len());
                                    if j_cur < lim && (lim as usize) <= min_len {
                                        let budget_left =
                                            poll_limit.saturating_sub(*cancel_poll).max(1) as i64;
                                        let end = lim.min(j_cur + budget_left);
                                        let orig_j = j_cur;
                                        if let (Some(da_i), Some(db_i)) = (
                                            ga.ensure_dense_i64_slice(),
                                            gb.ensure_dense_i64_slice(),
                                        ) {
                                            for (&x, &y) in da_i[orig_j as usize..end as usize]
                                                .iter()
                                                .zip(&db_i[orig_j as usize..end as usize])
                                            {
                                                let Some(p) = x.checked_mul(y) else { break };
                                                let Some(ns) = s_cur.checked_add(p) else {
                                                    break;
                                                };
                                                s_cur = ns;
                                                j_cur += 1;
                                            }
                                        } else {
                                            while j_cur < end {
                                                if let (Some(x), Some(y)) = (
                                                    ga.get_i64(j_cur as usize),
                                                    gb.get_i64(j_cur as usize),
                                                ) {
                                                    let Some(p) = x.checked_mul(y) else { break };
                                                    let Some(ns) = s_cur.checked_add(p) else {
                                                        break;
                                                    };
                                                    s_cur = ns;
                                                    j_cur += 1;
                                                } else {
                                                    break;
                                                }
                                            }
                                        }
                                        let steps = j_cur - orig_j;
                                        if steps > 0 {
                                            drop(gb);
                                            drop(ga);
                                            set_int_slot!(slots, dst, s_cur);
                                            set_int_slot!(slots, idx_s, j_cur);
                                            *cancel_poll = cancel_poll.saturating_add(steps as u32);
                                            let next_pc = if j_cur < lim { pc_u } else { pc_u + 2 };
                                            if *cancel_poll >= poll_limit {
                                                let next_ip =
                                                    cur_dec.insts[next_pc].orig_ip as usize;
                                                self.frames[nf].ip = next_ip;
                                                self.frames[nf].inst_ip = next_ip;
                                                return None;
                                            }
                                            pc_u = next_pc;
                                            continue;
                                        }
                                    }
                                }
                                if (j_cur as usize) < ga.len() && (j_cur as usize) < gb.len() {
                                    if let (Some(x), Some(y)) =
                                        (ga.get_i64(j_cur as usize), gb.get_i64(j_cur as usize))
                                    {
                                        if let Some(p) =
                                            x.checked_mul(y).and_then(|p| s_cur.checked_add(p))
                                        {
                                            drop(gb);
                                            drop(ga);
                                            set_int_slot!(slots, dst, p);
                                            pc_u += 1;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    } else if let (
                        Some(&Value::Float(mut s_cur)),
                        Some(&Value::Int(mut j_cur)),
                        Some(Value::List(da) | Value::VecDyn(da)),
                        Some(Value::List(db) | Value::VecDyn(db)),
                    ) = (
                        slots.get(dst),
                        slots.get(idx_s),
                        slots.get(la),
                        slots.get(lb),
                    ) {
                        if j_cur >= 0 {
                            if let Some((lim, _)) = batch_info {
                                let budget_left =
                                    poll_limit.saturating_sub(*cancel_poll).max(1) as i64;
                                if Arc::ptr_eq(da, db) {
                                    let mut ga = crate::value::lock_ref(da);
                                    if j_cur < lim && (lim as usize) <= ga.len() {
                                        if let Some(dense) = ga.ensure_dense_f64_slice() {
                                            let end = lim.min(j_cur + budget_left);
                                            let orig_j = j_cur;
                                            for &x in &dense[orig_j as usize..end as usize] {
                                                s_cur += x * x;
                                            }
                                            j_cur = end;
                                            let steps = j_cur - orig_j;
                                            drop(ga);
                                            slots[dst] = Value::Float(s_cur);
                                            set_int_slot!(slots, idx_s, j_cur);
                                            *cancel_poll = cancel_poll.saturating_add(steps as u32);
                                            let next_pc = if j_cur < lim { pc_u } else { pc_u + 2 };
                                            if *cancel_poll >= poll_limit {
                                                let next_ip =
                                                    cur_dec.insts[next_pc].orig_ip as usize;
                                                self.frames[nf].ip = next_ip;
                                                self.frames[nf].inst_ip = next_ip;
                                                return None;
                                            }
                                            pc_u = next_pc;
                                            continue;
                                        }
                                    }
                                } else {
                                    let mut ga = crate::value::lock_ref(da);
                                    let mut gb = crate::value::lock_ref(db);
                                    let min_len = ga.len().min(gb.len());
                                    if j_cur < lim && (lim as usize) <= min_len {
                                        if let (Some(da_f), Some(db_f)) = (
                                            ga.ensure_dense_f64_slice(),
                                            gb.ensure_dense_f64_slice(),
                                        ) {
                                            let end = lim.min(j_cur + budget_left);
                                            let orig_j = j_cur;
                                            for (&x, &y) in da_f[orig_j as usize..end as usize]
                                                .iter()
                                                .zip(&db_f[orig_j as usize..end as usize])
                                            {
                                                s_cur += x * y;
                                            }
                                            j_cur = end;
                                            let steps = j_cur - orig_j;
                                            drop(gb);
                                            drop(ga);
                                            slots[dst] = Value::Float(s_cur);
                                            set_int_slot!(slots, idx_s, j_cur);
                                            *cancel_poll = cancel_poll.saturating_add(steps as u32);
                                            let next_pc = if j_cur < lim { pc_u } else { pc_u + 2 };
                                            if *cancel_poll >= poll_limit {
                                                let next_ip =
                                                    cur_dec.insts[next_pc].orig_ip as usize;
                                                self.frames[nf].ip = next_ip;
                                                self.frames[nf].inst_ip = next_ip;
                                                return None;
                                            }
                                            pc_u = next_pc;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    fallback!();
                }
                DecodedOp::AddLocalIndexGet2 => {
                    let dst = inst.a as usize;
                    let cont = inst.b as usize;
                    let key_s = inst.c as usize;
                    let slots = &mut self.reg_stack[fb..];
                    if dst >= slots.len() {
                        fallback!();
                    }
                    // Guarded dense `i64`/`f64` batched list-sum loop (`Phase 4`):
                    // `s = s + xs[i]; i += 1; while i < lim`.
                    if let Some(next_i) = cur_dec.insts.get(pc_u + 1) {
                        if next_i.op == DecodedOp::IncCmpJumpLocal
                            && next_i.d as usize == pc_u
                            && next_i.a as usize == key_s
                            && (next_i.aux & 2) != 0
                            && CmpKind::from_u8(next_i.aux >> 2) == CmpKind::Lt
                            && cur_dec.int_consts[next_i.b as usize] == 1
                            && dst != key_s
                            && cont != key_s
                        {
                            let lim_is_const = (next_i.aux & 1) != 0;
                            let lim_opt = if lim_is_const {
                                Some(cur_dec.int_consts[next_i.c as usize])
                            } else {
                                let ls = next_i.c as usize;
                                if ls == dst || ls == key_s {
                                    None
                                } else if let Some(&Value::Int(l)) = slots.get(ls) {
                                    Some(l)
                                } else {
                                    None
                                }
                            };
                            if let (
                                Some(lim),
                                Some(Value::List(d) | Value::VecDyn(d)),
                                Some(&Value::Int(mut j_cur)),
                            ) = (lim_opt, slots.get(cont), slots.get(key_s))
                            {
                                if j_cur >= 0 && j_cur < lim {
                                    let budget_left =
                                        poll_limit.saturating_sub(*cancel_poll).max(1) as i64;
                                    match slots.get(dst) {
                                        Some(&Value::Int(mut s_cur)) => {
                                            let mut g = crate::value::lock_ref(d);
                                            if (lim as usize) <= g.len() {
                                                if let Some(dense) = g.ensure_dense_i64_slice() {
                                                    let end = lim.min(j_cur + budget_left);
                                                    let orig_j = j_cur;
                                                    for &x in &dense[orig_j as usize..end as usize]
                                                    {
                                                        let Some(ns) = s_cur.checked_add(x) else {
                                                            break;
                                                        };
                                                        s_cur = ns;
                                                        j_cur += 1;
                                                    }
                                                    let steps = j_cur - orig_j;
                                                    if steps > 0 {
                                                        drop(g);
                                                        set_int_slot!(slots, dst, s_cur);
                                                        set_int_slot!(slots, key_s, j_cur);
                                                        *cancel_poll = cancel_poll
                                                            .saturating_add(steps as u32);
                                                        let next_pc = if j_cur < lim {
                                                            pc_u
                                                        } else {
                                                            pc_u + 2
                                                        };
                                                        if *cancel_poll >= poll_limit {
                                                            let next_ip = cur_dec.insts[next_pc]
                                                                .orig_ip
                                                                as usize;
                                                            self.frames[nf].ip = next_ip;
                                                            self.frames[nf].inst_ip = next_ip;
                                                            return None;
                                                        }
                                                        pc_u = next_pc;
                                                        continue;
                                                    }
                                                }
                                            }
                                        }
                                        Some(&Value::Float(mut s_cur)) => {
                                            let mut g = crate::value::lock_ref(d);
                                            if (lim as usize) <= g.len() {
                                                if let Some(dense) = g.ensure_dense_f64_slice() {
                                                    let end = lim.min(j_cur + budget_left);
                                                    let orig_j = j_cur;
                                                    for &x in &dense[orig_j as usize..end as usize]
                                                    {
                                                        s_cur += x;
                                                    }
                                                    j_cur = end;
                                                    let steps = j_cur - orig_j;
                                                    drop(g);
                                                    slots[dst] = Value::Float(s_cur);
                                                    set_int_slot!(slots, key_s, j_cur);
                                                    *cancel_poll =
                                                        cancel_poll.saturating_add(steps as u32);
                                                    let next_pc =
                                                        if j_cur < lim { pc_u } else { pc_u + 2 };
                                                    if *cancel_poll >= poll_limit {
                                                        let next_ip =
                                                            cur_dec.insts[next_pc].orig_ip as usize;
                                                        self.frames[nf].ip = next_ip;
                                                        self.frames[nf].inst_ip = next_ip;
                                                        return None;
                                                    }
                                                    pc_u = next_pc;
                                                    continue;
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    let Some(&Value::Int(acc)) = slots.get(dst) else {
                        fallback!();
                    };
                    let sum_opt = match (slots.get(cont), slots.get(key_s)) {
                        (Some(Value::Map(m)), Some(Value::Str(k))) => {
                            crate::value::with_ref(m, |guard| match guard.get_str(k.as_ref()) {
                                Some(Value::Int(v)) => acc.checked_add(*v),
                                _ => None,
                            })
                        }
                        (Some(Value::List(d) | Value::VecDyn(d)), Some(&Value::Int(idx))) => {
                            crate::value::with_ref(d, |guard| {
                                let len = guard.len();
                                let res = if idx < 0 { len as i64 + idx } else { idx };
                                if res >= 0 && (res as usize) < len {
                                    guard.get_i64(res as usize).and_then(|v| acc.checked_add(v))
                                } else {
                                    None
                                }
                            })
                        }
                        _ => None,
                    };
                    let Some(sum) = sum_opt else {
                        fallback!();
                    };
                    set_int_slot!(slots, dst, sum);
                    pc_u += 1;
                }
                DecodedOp::PrefixStrModSet => {
                    let dst = inst.a as usize;
                    let str_cidx = inst.b as usize;
                    let gidx = inst.c as usize;
                    let var_slot = inst.d as usize;
                    let div_ic = inst.ext as usize;
                    if let Some((next_pc, did_yield)) = self.try_batch_prefix_map_lookup(
                        &cur_dec,
                        nf,
                        pc_u,
                        [dst, str_cidx, gidx, var_slot, div_ic],
                        cancel_poll,
                        poll_limit,
                    ) {
                        if did_yield {
                            let next_ip = cur_dec.insts[next_pc].orig_ip as usize;
                            self.frames[nf].ip = next_ip;
                            self.frames[nf].inst_ip = next_ip;
                            self.frames[nf].ret_pc = u32::MAX;
                            return None;
                        }
                        pc_u = next_pc;
                        continue;
                    }
                    let div = cur_dec.int_consts[div_ic];
                    if (dst != u16::MAX as usize && dst >= (self.reg_stack.len() - fb))
                        || !self.is_canonical_string_global(nf, gidx)
                    {
                        fallback!();
                    }
                    let Some(&Value::Int(raw_i)) = self.reg_stack.get(fb + (var_slot)) else {
                        fallback!();
                    };
                    let Some(val) = raw_i.checked_rem(div) else {
                        fallback!();
                    };
                    let _ = self.ensure_prefix_str_cache();
                    let arc_s = match self.frames[nf].func.chunk.constants.get(str_cidx) {
                        Some(Value::Str(s)) => {
                            Self::eval_prefix_mod_str_cached(
                                &mut self.prefix_str_cache,
                                &mut self.scratch_str,
                                s,
                                val,
                            )
                            .0
                        }
                        _ => fallback!(),
                    };
                    if dst == u16::MAX as usize {
                        self.reg_stack.push(Value::Str(arc_s));
                    } else {
                        self.reg_stack[fb + dst] = Value::Str(arc_s);
                    }
                    pc_u += 1;
                }
                DecodedOp::EvalStrTemplate => {
                    let tpl_idx = inst.a as usize;
                    let dst = inst.b as usize;
                    if let Some((pf, ps, _)) = self.pending_str.as_ref() {
                        if *pf == nf
                            && (dst == *ps
                                || cur_dec.str_templates[tpl_idx].parts.iter().any(|p| {
                                    matches!(p, StrPartKind::Local(slot) if *slot as usize == *ps)
                                }))
                        {
                            self.flush_pending_str();
                        }
                    }
                    if dst != u16::MAX as usize && dst >= (self.reg_stack.len() - fb) {
                        fallback!();
                    }
                    let tpl_parts_len = cur_dec.str_templates[tpl_idx].parts.len();
                    if tpl_parts_len == 2 {
                        if let (
                            StrPartKind::Lit(str_cidx),
                            StrPartKind::StringGlobalLocalMod {
                                gidx,
                                slot: var_slot,
                                div_ic,
                            },
                        ) = (
                            cur_dec.str_templates[tpl_idx].parts[0].clone(),
                            cur_dec.str_templates[tpl_idx].parts[1].clone(),
                        ) {
                            if let Some((next_pc, did_yield)) = self.try_batch_prefix_map_lookup(
                                &cur_dec,
                                nf,
                                pc_u,
                                [
                                    dst,
                                    str_cidx as usize,
                                    gidx as usize,
                                    var_slot as usize,
                                    div_ic as usize,
                                ],
                                cancel_poll,
                                poll_limit,
                            ) {
                                if did_yield {
                                    let next_ip = cur_dec.insts[next_pc].orig_ip as usize;
                                    self.frames[nf].ip = next_ip;
                                    self.frames[nf].inst_ip = next_ip;
                                    self.frames[nf].ret_pc = u32::MAX;
                                    return None;
                                }
                                pc_u = next_pc;
                                continue;
                            }
                            if !self.is_canonical_string_global(nf, gidx as usize) {
                                fallback!();
                            }
                            let Some(&Value::Int(raw_i)) =
                                self.reg_stack.get(fb + (var_slot as usize))
                            else {
                                fallback!();
                            };
                            let div = cur_dec.int_consts[div_ic as usize];
                            let Some(val) = raw_i.checked_rem(div) else {
                                fallback!();
                            };
                            let _ = self.ensure_prefix_str_cache();
                            let arc_s =
                                match self.frames[nf].func.chunk.constants.get(str_cidx as usize) {
                                    Some(Value::Str(s)) => {
                                        Self::eval_prefix_mod_str_cached(
                                            &mut self.prefix_str_cache,
                                            &mut self.scratch_str,
                                            s,
                                            val,
                                        )
                                        .0
                                    }
                                    _ => fallback!(),
                                };
                            if dst == u16::MAX as usize {
                                self.reg_stack.push(Value::Str(arc_s));
                            } else {
                                self.reg_stack[fb + dst] = Value::Str(arc_s);
                            }
                            pc_u += 1;
                            continue;
                        }
                    }
                    // Verify globals first outside `scratch_str` borrow.
                    let mut ok = true;
                    for pi in 0..tpl_parts_len {
                        let gidx_opt = match cur_dec.str_templates[tpl_idx].parts[pi] {
                            StrPartKind::StringGlobalLocal { gidx, .. }
                            | StrPartKind::StringGlobalLocalMod { gidx, .. }
                            | StrPartKind::StringGlobalLocalMulMod { gidx, .. } => {
                                Some(gidx as usize)
                            }
                            _ => None,
                        };
                        if let Some(gidx) = gidx_opt {
                            if !self.is_canonical_string_global(nf, gidx) {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok {
                        fallback!();
                    }

                    let mut buf = std::mem::take(&mut self.scratch_str);
                    buf.clear();
                    let consts = &self.frames[nf].func.chunk.constants;
                    let slots = &self.reg_stack[fb..];
                    for part in &cur_dec.str_templates[tpl_idx].parts {
                        match *part {
                            StrPartKind::Lit(cidx) => {
                                let Some(Value::Str(s)) = consts.get(cidx as usize) else {
                                    ok = false;
                                    break;
                                };
                                buf.push_str(s);
                            }
                            StrPartKind::Local(slot) => {
                                let Some(Value::Str(s)) = slots.get(slot as usize) else {
                                    ok = false;
                                    break;
                                };
                                buf.push_str(s);
                            }
                            StrPartKind::StringGlobalLocal { slot, .. } => {
                                let Some(&Value::Int(i)) = slots.get(slot as usize) else {
                                    ok = false;
                                    break;
                                };
                                Self::push_i64_decimal_into(&mut buf, i);
                            }
                            StrPartKind::StringGlobalLocalMod { slot, div_ic, .. } => {
                                let Some(&Value::Int(i)) = slots.get(slot as usize) else {
                                    ok = false;
                                    break;
                                };
                                let d = cur_dec.int_consts[div_ic as usize];
                                let Some(r) = i.checked_rem(d) else {
                                    ok = false;
                                    break;
                                };
                                Self::push_i64_decimal_into(&mut buf, r);
                            }
                            StrPartKind::StringGlobalLocalMulMod {
                                slot,
                                mul_ic,
                                div_ic,
                                ..
                            } => {
                                let Some(&Value::Int(i)) = slots.get(slot as usize) else {
                                    ok = false;
                                    break;
                                };
                                let m = cur_dec.int_consts[mul_ic as usize];
                                let d = cur_dec.int_consts[div_ic as usize];
                                let Some(prod) = i.checked_mul(m) else {
                                    ok = false;
                                    break;
                                };
                                let Some(r) = prod.checked_rem(d) else {
                                    ok = false;
                                    break;
                                };
                                Self::push_i64_decimal_into(&mut buf, r);
                            }
                        }
                    }
                    if !ok {
                        self.scratch_str = buf;
                        fallback!();
                    }
                    let arc_s = crate::value::ThinArcStr::from(buf.as_str());
                    self.scratch_str = buf;
                    if dst == u16::MAX as usize {
                        self.reg_stack.push(Value::Str(arc_s));
                    } else {
                        self.reg_stack[fb + dst] = Value::Str(arc_s);
                    }
                    pc_u += 1;
                }
                DecodedOp::AddLocalLen => {
                    flush_if!(inst.b as usize);
                    let dst = inst.a as usize;
                    let obj = inst.b as usize;
                    let slots = &mut self.reg_stack[fb..];
                    if dst >= slots.len() {
                        fallback!();
                    }
                    let Some(&Value::Int(acc)) = slots.get(dst) else {
                        fallback!();
                    };
                    let len_opt = match slots.get(obj) {
                        Some(Value::Str(s)) => Some(if s.is_ascii() {
                            s.len()
                        } else {
                            s.chars().count()
                        } as i64),
                        Some(Value::List(d) | Value::VecDyn(d)) => {
                            Some(crate::value::with_ref(d, |g| g.len() as i64))
                        }
                        Some(Value::Map(m)) => crate::value::with_ref(m, |g| {
                            if !g.namespace {
                                Some(g.len() as i64)
                            } else {
                                None
                            }
                        }),
                        _ => None,
                    };
                    let Some(len_i) = len_opt else {
                        fallback!();
                    };
                    let Some(sum) = acc.checked_add(len_i) else {
                        fallback!();
                    };
                    set_int_slot!(slots, dst, sum);
                    pc_u += 1;
                }
                DecodedOp::InvokeLenLocal => {
                    flush_if!(inst.a as usize);
                    let slots = &mut self.reg_stack[fb..];
                    let len_opt = match slots.get(inst.a as usize) {
                        Some(Value::Str(s)) => Some(if s.is_ascii() {
                            s.len()
                        } else {
                            s.chars().count()
                        } as i64),
                        Some(Value::List(d) | Value::VecDyn(d)) => {
                            Some(crate::value::with_ref(d, |g| g.len() as i64))
                        }
                        Some(Value::Map(m)) => crate::value::with_ref(m, |g| {
                            if !g.namespace {
                                Some(g.len() as i64)
                            } else {
                                None
                            }
                        }),
                        _ => None,
                    };
                    let Some(len_i) = len_opt else {
                        fallback!();
                    };
                    self.reg_stack.push(Value::Int(len_i));
                    pc_u += 1;
                }
                DecodedOp::CallGlobal1 => {
                    let gidx = inst.a as usize;
                    let arg_slot = inst.b as usize;
                    flush_if!(arg_slot);
                    let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
                    let globals_ptr = Arc::as_ptr(&self.frames[nf].globals) as usize;
                    let cur_gen = VM_GLOBAL_GEN.load(std::sync::atomic::Ordering::Relaxed);
                    let cache_slot = self.ensure_global_cache_slot(chunk_ptr, gidx);
                    let cache_hit = match &self.global_cache[cache_slot] {
                        Some(c)
                            if c.globals_ptr == globals_ptr
                                && c.chunk_ptr == chunk_ptr
                                && c.const_idx == gidx as u16
                                && c.gen == cur_gen =>
                        {
                            Some(c)
                        }
                        _ => None,
                    };
                    if cache_hit.is_none() && self.resolve_global_fast(nf, gidx).is_none() {
                        fallback!();
                    }
                    let arg_val = match self.reg_stack.get(fb + (arg_slot)) {
                        Some(Value::Int(i)) => Value::Int(*i),
                        Some(Value::Bool(b)) => Value::Bool(*b),
                        Some(Value::Float(x)) => Value::Float(*x),
                        Some(Value::Null) => Value::Null,
                        Some(other) => other.clone(),
                        None => fallback!(),
                    };
                    let cached_entry = self.global_cache[cache_slot].as_ref().unwrap();
                    match &cached_entry.val {
                        Value::VFunc(fd)
                            if fd.arity == 1
                                && fd.min_arity == 1
                                && fd.own_upvalues == 0
                                && fd.upvalues.is_empty()
                                && self.depth < self.max_depth =>
                        {
                            *cancel_poll = cancel_poll.saturating_add(1);
                            if *cancel_poll >= poll_limit {
                                fallback!();
                            }
                            if let Some(callee_dec) = cached_entry.decoded.as_ref() {
                                let calls = callee_dec
                                    .feedback
                                    .bump_call_capped(self.jit_config.threshold_calls.max(1024));
                                let jit_candidate = !matches!(
                                    callee_dec.jit.get(),
                                    Some(jit::JitCacheSlot::Ineligible)
                                ) && !(self.jit_config.mode
                                    == jit::JitMode::Auto
                                    && callee_dec.jit.get().is_none()
                                    && callee_dec
                                        .jit_queued
                                        .load(std::sync::atomic::Ordering::Relaxed))
                                    && (callee_dec.jit.get().is_some()
                                        || self.jit_config.mode == jit::JitMode::Eager
                                        || self
                                            .should_tier_up_auto_fn(
                                                calls,
                                                jit::is_tiny_loop_free_leaf(callee_dec),
                                            )
                                            .0);
                                if self.jit_effectively_enabled()
                                    && jit_candidate
                                    && matches!(
                                        arg_val,
                                        Value::Int(_)
                                            | Value::Bool(_)
                                            | Value::Float(_)
                                            | Value::Null
                                    )
                                {
                                    let fd_c = fd.clone();
                                    let callee_dec_c = Arc::clone(callee_dec);
                                    let expected_globals =
                                        fd_c.globals.as_ref().unwrap_or(&self.globals).clone();
                                    if let Some(jit_out) = self.try_exec_jit_direct(
                                        &fd_c,
                                        &expected_globals,
                                        &callee_dec_c,
                                        std::slice::from_ref(&arg_val),
                                        self.depth + 1,
                                        cancel_poll,
                                        poll_limit,
                                    ) {
                                        match jit_out {
                                            Ok(ret_val) => {
                                                if let Value::Bool(b) = ret_val {
                                                    match cur_dec.insts.get(pc_u + 1) {
                                                        Some(next)
                                                            if next.op
                                                                == DecodedOp::JumpIfFalse =>
                                                        {
                                                            let next_pc = if b {
                                                                pc_u + 2
                                                            } else {
                                                                next.d as usize
                                                            };
                                                            jump_to!(next_pc);
                                                            continue;
                                                        }
                                                        Some(next)
                                                            if next.op == DecodedOp::JumpIfTrue =>
                                                        {
                                                            let next_pc = if b {
                                                                next.d as usize
                                                            } else {
                                                                pc_u + 2
                                                            };
                                                            jump_to!(next_pc);
                                                            continue;
                                                        }
                                                        _ => {}
                                                    }
                                                }
                                                self.reg_stack.push(ret_val);
                                                pc_u += 1;
                                                continue;
                                            }
                                            Err((deopt_ip, deopt_slots)) => {
                                                let ret_ip =
                                                    inst.orig_ip as usize + inst.ext as usize;
                                                let callee_base = self.reg_stack.len();
                                                self.frames[nf].slot_len = callee_base - fb;
                                                self.frames[nf].ip = ret_ip;
                                                self.frames[nf].inst_ip = inst.orig_ip as usize;
                                                self.frames[nf].ret_pc = (pc_u + 1) as u32;
                                                self.frames[nf].decoded = Some(cur_dec);
                                                let dlen = deopt_slots.len();
                                                self.reg_stack.extend(deopt_slots);
                                                self.depth += 1;
                                                self.frames.push(CallFrame {
                                                    func: fd_c,
                                                    globals: expected_globals,
                                                    label: FrameLabel::Fn,
                                                    ip: deopt_ip,
                                                    inst_ip: deopt_ip,
                                                    ret_pc: u32::MAX,
                                                    decoded: None,
                                                    slot_base: callee_base,
                                                    slot_len: dlen,
                                                    ret_stack_top: callee_base,
                                                    captured: Vec::new(),
                                                    own_cells: Vec::new(),
                                                    guards: Vec::new(),
                                                    ctor_result: None,
                                                    forin_gens: Vec::new(),
                                                });
                                                return None;
                                            }
                                        }
                                    }
                                }
                            }
                            let cached_entry = self.global_cache[cache_slot].as_ref().unwrap();
                            let Value::VFunc(fd) = &cached_entry.val else {
                                fallback!();
                            };
                            if let Some(callee_dec) =
                                cached_entry.decoded.as_ref().filter(|d| d.is_pure_leaf)
                            {
                                if matches!(
                                    arg_val,
                                    Value::Int(_) | Value::Bool(_) | Value::Float(_) | Value::Null
                                ) {
                                    let arg_copy = match arg_val {
                                        Value::Int(i) => Value::Int(i),
                                        Value::Bool(b) => Value::Bool(b),
                                        Value::Float(x) => Value::Float(x),
                                        Value::Null => Value::Null,
                                        _ => unreachable!(),
                                    };
                                    let mut local_poll = *cancel_poll;
                                    if let Some(ret_val) = Self::exec_pure_leaf_1(
                                        callee_dec,
                                        &fd.chunk.constants,
                                        arg_copy,
                                        &mut self.leaf_slots,
                                        &mut local_poll,
                                        poll_limit,
                                    ) {
                                        *cancel_poll = local_poll;
                                        if let Value::Bool(b) = ret_val {
                                            match cur_dec.insts.get(pc_u + 1) {
                                                Some(next) if next.op == DecodedOp::JumpIfFalse => {
                                                    let next_pc =
                                                        if b { pc_u + 2 } else { next.d as usize };
                                                    jump_to!(next_pc);
                                                    continue;
                                                }
                                                Some(next) if next.op == DecodedOp::JumpIfTrue => {
                                                    let next_pc =
                                                        if b { next.d as usize } else { pc_u + 2 };
                                                    jump_to!(next_pc);
                                                    continue;
                                                }
                                                _ => {}
                                            }
                                        }
                                        self.reg_stack.push(ret_val);
                                        pc_u += 1;
                                        continue;
                                    }
                                    // On poll limit or dynamic bailout, fall through to push a
                                    // real `CallFrame` so long pure-leaf loops make forward progress.
                                }
                            }
                            let ret_ip = inst.orig_ip as usize + inst.ext as usize;
                            let expected_globals = fd.globals.as_ref().unwrap_or(&self.globals);
                            let rec_hit = if self.frame_pool.last().is_some_and(|(rec, _)| {
                                Arc::ptr_eq(&rec.func, fd)
                                    && Arc::ptr_eq(&rec.globals, expected_globals)
                            }) {
                                self.frame_pool.pop()
                            } else {
                                None
                            };
                            if let Some((mut rec, rec_dec)) = rec_hit {
                                rec_dec
                                    .feedback
                                    .bump_call_capped(self.jit_config.threshold_calls.max(1024));
                                let callee_base = self.reg_stack.len();
                                self.frames[nf].slot_len = callee_base - fb;
                                self.frames[nf].ip = ret_ip;
                                self.frames[nf].inst_ip = inst.orig_ip as usize;
                                self.frames[nf].ret_pc = (pc_u + 1) as u32;
                                self.frames[nf].decoded = Some(cur_dec);
                                rec.slot_base = callee_base;
                                rec.slot_len = 1;
                                rec.ret_stack_top = callee_base;
                                self.reg_stack.push(arg_val);
                                self.depth += 1;
                                self.frames.push(rec);
                                nf = self.frames.len() - 1;
                                fb = callee_base;
                                cur_dec = rec_dec;
                                pc_u = 0;
                            } else {
                                let Some(callee_dec) = cached_entry.decoded.clone() else {
                                    fallback!();
                                };
                                callee_dec
                                    .feedback
                                    .bump_call_capped(self.jit_config.threshold_calls.max(1024));
                                let fd_c = fd.clone();
                                let frame_globals = expected_globals.clone();
                                self.frames[nf].ip = ret_ip;
                                self.frames[nf].inst_ip = inst.orig_ip as usize;
                                self.frames[nf].ret_pc = (pc_u + 1) as u32;
                                self.frames[nf].decoded = Some(cur_dec);
                                let callee_base = self.reg_stack.len();
                                self.frames[nf].slot_len = callee_base - fb;
                                self.reg_stack.push(arg_val);
                                self.depth += 1;
                                self.frames.push(CallFrame {
                                    func: fd_c,
                                    globals: frame_globals,
                                    label: FrameLabel::Fn,
                                    ip: 0,
                                    inst_ip: 0,
                                    ret_pc: u32::MAX,
                                    decoded: None,
                                    slot_base: callee_base,
                                    slot_len: 1,
                                    ret_stack_top: callee_base,
                                    captured: Vec::new(),
                                    own_cells: Vec::new(),
                                    guards: Vec::new(),
                                    ctor_result: None,
                                    forin_gens: Vec::new(),
                                });
                                nf = self.frames.len() - 1;
                                fb = callee_base;
                                cur_dec = callee_dec;
                                pc_u = 0;
                            }
                        }
                        Value::Native(n)
                            if std::ptr::fn_addr_eq(
                                n.func,
                                crate::stdlib::inline_string_impl(),
                            ) =>
                        {
                            let s: crate::value::ThinArcStr = match arg_val {
                                Value::Int(i) => crate::stdlib::int_to_string_value(i),
                                Value::Str(s) => s,
                                Value::VInstance(_) | Value::Map(_) => fallback!(),
                                other => crate::value::display_value(&other).into(),
                            };
                            self.reg_stack.push(Value::Str(s));
                            pc_u += 1;
                        }
                        Value::Native(n)
                            if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_len_impl()) =>
                        {
                            let Ok(len) = collections::len_of(&arg_val) else {
                                fallback!();
                            };
                            self.reg_stack.push(Value::Int(len as i64));
                            pc_u += 1;
                        }
                        Value::Native(n)
                            if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_ord_impl()) =>
                        {
                            let Value::Str(ref st) = arg_val else {
                                fallback!();
                            };
                            let s = st.as_str();
                            let bytes = s.as_bytes();
                            let cp = if bytes.len() == 1 && bytes[0] < 0x80 {
                                bytes[0] as i64
                            } else {
                                let mut chars = s.chars();
                                let Some(first) = chars.next() else {
                                    fallback!();
                                };
                                if chars.next().is_some() {
                                    fallback!();
                                }
                                first as i64
                            };
                            self.reg_stack.push(Value::Int(cp));
                            pc_u += 1;
                        }
                        _ => fallback!(),
                    }
                }
                DecodedOp::CallGlobalIndexGetLocal2 => {
                    let gidx = inst.a as usize;
                    let s_slot = inst.b as usize;
                    let i_slot = inst.c as usize;
                    flush_if!(s_slot);
                    flush_if!(i_slot);
                    let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
                    let globals_ptr = Arc::as_ptr(&self.frames[nf].globals) as usize;
                    let cur_gen = VM_GLOBAL_GEN.load(std::sync::atomic::Ordering::Relaxed);
                    let cache_slot = self.ensure_global_cache_slot(chunk_ptr, gidx);
                    let cache_hit = match &self.global_cache[cache_slot] {
                        Some(c)
                            if c.globals_ptr == globals_ptr
                                && c.chunk_ptr == chunk_ptr
                                && c.const_idx == gidx as u16
                                && c.gen == cur_gen =>
                        {
                            Some(c)
                        }
                        _ => None,
                    };
                    if cache_hit.is_none() && self.resolve_global_fast(nf, gidx).is_none() {
                        fallback!();
                    }
                    let is_ord = matches!(
                        &self.global_cache[cache_slot].as_ref().unwrap().val,
                        Value::Native(n)
                            if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_ord_impl())
                    );
                    if !is_ord {
                        fallback!();
                    }
                    let slots = &mut self.reg_stack[fb..];
                    let (Some(Value::Str(ref st)), Some(&Value::Int(idx))) =
                        (slots.get(s_slot), slots.get(i_slot))
                    else {
                        fallback!();
                    };
                    let Ok(cp) = st.char_code_at(idx) else {
                        fallback!();
                    };
                    self.reg_stack.push(Value::Int(cp));
                    pc_u += 1;
                }
                DecodedOp::CallGlobal1CmpConstJump => {
                    let gidx = inst.a as usize;
                    let arg_slot = inst.b as usize;
                    let is_jtrue = (inst.aux & 1) != 0;
                    let is_ne = (inst.aux & 2) != 0;
                    flush_if!(arg_slot);
                    let globals_ptr = Arc::as_ptr(&self.frames[nf].globals) as usize;
                    let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
                    let cur_gen = VM_GLOBAL_GEN.load(std::sync::atomic::Ordering::Relaxed);
                    let is_string_fn = if self.prefix_global_cache.0 == globals_ptr
                        && self.prefix_global_cache.1 == chunk_ptr
                        && self.prefix_global_cache.2 == gidx as u16
                        && self.prefix_global_cache.3 == cur_gen
                    {
                        self.prefix_global_cache.4
                    } else {
                        let cache_slot = self.ensure_global_cache_slot(chunk_ptr, gidx);
                        let cache_hit = match &self.global_cache[cache_slot] {
                            Some(c)
                                if c.globals_ptr == globals_ptr
                                    && c.chunk_ptr == chunk_ptr
                                    && c.const_idx == gidx as u16
                                    && c.gen == cur_gen =>
                            {
                                Some(c)
                            }
                            _ => None,
                        };
                        if cache_hit.is_none() && self.resolve_global_fast(nf, gidx).is_none() {
                            fallback!();
                        }
                        let ok = matches!(
                            &self.global_cache[cache_slot].as_ref().unwrap().val,
                            Value::Native(n)
                                if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl())
                        );
                        self.prefix_global_cache =
                            (globals_ptr, chunk_ptr, gidx as u16, cur_gen, ok);
                        ok
                    };
                    if !is_string_fn {
                        fallback!();
                    }
                    let eq_opt = match self.reg_stack.get(fb + (arg_slot)) {
                        Some(Value::Int(i)) => {
                            if inst.ext == u16::MAX - 1 {
                                Some(false)
                            } else {
                                Some(*i == cur_dec.int_consts[inst.ext as usize])
                            }
                        }
                        Some(Value::Str(s)) => {
                            if let Some(Value::Str(rhs)) =
                                self.frames[nf].func.chunk.constants.get(inst.c as usize)
                            {
                                Some(s == rhs)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    let Some(eq) = eq_opt else {
                        fallback!();
                    };
                    let cond = if is_ne { !eq } else { eq };
                    if cond == is_jtrue {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::AddLocalConstPush => {
                    let src = inst.a as usize;
                    let c = cur_dec.int_consts[inst.b as usize];
                    let slots = &mut self.reg_stack[fb..];
                    let Some(&Value::Int(a)) = slots.get(src) else {
                        fallback!();
                    };
                    let Some(sum) = a.checked_add(c) else {
                        fallback!();
                    };
                    self.reg_stack.push(Value::Int(sum));
                    pc_u += 1;
                }
                DecodedOp::SubLocalConstPush => {
                    let src = inst.a as usize;
                    let c = cur_dec.int_consts[inst.b as usize];
                    let slots = &mut self.reg_stack[fb..];
                    let Some(&Value::Int(a)) = slots.get(src) else {
                        fallback!();
                    };
                    let Some(diff) = a.checked_sub(c) else {
                        fallback!();
                    };
                    self.reg_stack.push(Value::Int(diff));
                    pc_u += 1;
                }
                DecodedOp::BinLocalConstPush => {
                    let src = inst.a as usize;
                    let c = cur_dec.int_consts[inst.b as usize];
                    let bk = BinKind::from_u8(inst.aux);
                    let slots = &mut self.reg_stack[fb..];
                    match slots.get(src) {
                        Some(&Value::Int(a)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_INT);
                            let Some(res) = bk.eval_i64(a, c) else {
                                fallback!();
                            };
                            self.reg_stack.push(Value::Int(res));
                            pc_u += 1;
                        }
                        Some(&Value::Float(a)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_FLOAT);
                            self.reg_stack.push(Value::Float(bk.eval_f64(a, c as f64)));
                            pc_u += 1;
                        }
                        _ => fallback!(),
                    }
                }
                DecodedOp::BinConstPush => {
                    let c = cur_dec.int_consts[inst.a as usize];
                    let bk = BinKind::from_u8(inst.aux);
                    let slots = &mut self.reg_stack[fb..];
                    match slots.last_mut() {
                        Some(Value::Int(a)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_INT);
                            let Some(res) = bk.eval_i64(*a, c) else {
                                fallback!();
                            };
                            *a = res;
                            pc_u += 1;
                        }
                        Some(Value::Float(a)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_FLOAT);
                            *a = bk.eval_f64(*a, c as f64);
                            pc_u += 1;
                        }
                        _ => fallback!(),
                    }
                }
                DecodedOp::ListPushLocal2 => {
                    let xs_slot = inst.a as usize;
                    let v_slot = inst.b as usize;
                    flush_if!(v_slot);
                    let slots = &self.reg_stack[fb..];
                    let (Some(Value::List(d) | Value::VecDyn(d)), Some(v_ref)) =
                        (slots.get(xs_slot), slots.get(v_slot))
                    else {
                        fallback!();
                    };
                    let v = match v_ref {
                        Value::Int(i) => Value::Int(*i),
                        Value::Float(x) => Value::Float(*x),
                        Value::Bool(b) => Value::Bool(*b),
                        Value::Null => Value::Null,
                        other => other.clone(),
                    };
                    let non_scalar = !crate::value::collections::seq::is_non_recursive_scalar(&v);
                    if non_scalar {
                        crate::value::collections::seq::track_if_untracked(&v);
                    }
                    let push_res = d.with_mut(|g| {
                        let nt = non_scalar && g.needs_track_for(&v);
                        g.try_push_item(v).map(|()| nt)
                    });
                    match push_res {
                        Ok(track_self) => {
                            if track_self {
                                crate::value::gc::track(d.clone());
                            }
                            pc_u += 1;
                        }
                        Err(_) => fallback!(),
                    }
                }
                DecodedOp::ListPushPop => {
                    let slots = &mut self.reg_stack[fb..];
                    let slen = slots.len();
                    if slen < 2 || !matches!(&slots[slen - 2], Value::List(_) | Value::VecDyn(_)) {
                        fallback!();
                    }
                    let v = self.reg_stack.pop().unwrap();
                    let xs = self.reg_stack.pop().unwrap();
                    let (Value::List(d) | Value::VecDyn(d)) = &xs else {
                        unreachable!();
                    };
                    let non_scalar = !crate::value::collections::seq::is_non_recursive_scalar(&v);
                    if non_scalar {
                        crate::value::collections::seq::track_if_untracked(&v);
                    }
                    let push_res = d.with_mut(|g| {
                        let nt = non_scalar && g.needs_track_for(&v);
                        g.try_push_item(v).map(|()| nt)
                    });
                    match push_res {
                        Ok(track_self) => {
                            if track_self {
                                crate::value::gc::track(d.clone());
                            }
                            pc_u += 1;
                        }
                        Err(msg) => {
                            self.flush_pending_str();
                            self.frames[nf].ip = inst.orig_ip as usize;
                            self.frames[nf].inst_ip = inst.orig_ip as usize;
                            self.fail(msg);
                            return None;
                        }
                    }
                }
                DecodedOp::ForEachNext => {
                    let items_slot = inst.a as usize;
                    let idx_slot = inst.b as usize;
                    let var_slot = inst.c as usize;
                    let slots = &self.reg_stack[fb..];
                    if var_slot >= slots.len() {
                        fallback!();
                    }
                    let (Some(Value::Tuple(t)), Some(&Value::Int(idx))) =
                        (slots.get(items_slot), slots.get(idx_slot))
                    else {
                        fallback!();
                    };
                    if idx < 0 {
                        fallback!();
                    }
                    if !self.frames[nf].forin_gens.is_empty() {
                        let ptr = Arc::as_ptr(t) as usize;
                        if let Some(gi) = self.frames[nf]
                            .forin_gens
                            .iter()
                            .rposition(|g| g.marker_ptr == ptr)
                        {
                            let pulled = if self.frames[nf].forin_gens[gi].done {
                                Ok(None)
                            } else if self.frames[nf].forin_gens[gi].fetched_idx == Some(idx) {
                                self.frames[nf].forin_gens[gi].fetched_idx = None;
                                Ok(Some(std::mem::replace(
                                    &mut self.frames[nf].forin_gens[gi].fetched_val,
                                    Value::Null,
                                )))
                            } else if self.frames[nf].forin_gens[gi].is_iterator {
                                self.frames[nf].inst_ip = inst.orig_ip as usize;
                                self.forin_pull_iterator(nf, gi)
                            } else {
                                let g = self.frames[nf].forin_gens[gi].gen.clone();
                                collections::gen_pull_next(&g).map_err(|msg| VmError {
                                    fatal: false,
                                    thrown: None,
                                    message: msg,
                                    span: self.cur_span(),
                                    trace: Vec::new(),
                                })
                            };
                            match pulled {
                                Ok(Some(elem)) => {
                                    if self
                                        .pending_str
                                        .as_ref()
                                        .is_some_and(|&(f, ps, _)| f == nf && ps == var_slot)
                                    {
                                        self.pending_str = None;
                                    }
                                    self.reg_stack[fb + var_slot] = elem;
                                    pc_u += 1;
                                    continue;
                                }
                                Ok(None) => {
                                    self.frames[nf].forin_gens[gi].done = true;
                                    jump_to!(inst.d as usize);
                                    continue;
                                }
                                Err(err) => {
                                    self.frames[nf].forin_gens[gi].done = true;
                                    self.frames[nf].inst_ip = inst.orig_ip as usize;
                                    self.error = Some(err);
                                    return None;
                                }
                            }
                        }
                    }
                    let elem_opt = crate::value::with_ref(t, |items| {
                        let u = idx as usize;
                        if u < items.len() {
                            Some(items[u].clone())
                        } else {
                            None
                        }
                    });
                    match elem_opt {
                        Some(elem) => {
                            if self
                                .pending_str
                                .as_ref()
                                .is_some_and(|&(f, ps, _)| f == nf && ps == var_slot)
                            {
                                self.pending_str = None;
                            }
                            self.reg_stack[fb + var_slot] = elem;
                            pc_u += 1;
                        }
                        None => {
                            jump_to!(inst.d as usize);
                        }
                    }
                }
                DecodedOp::Uncapture => {
                    // `run_decoded_loop` only executes while `frames[nf].captured.is_empty()`.
                    pc_u += 1;
                }
                DecodedOp::Len => {
                    if !self.frames[nf].forin_gens.is_empty() && (self.reg_stack.len() - fb) >= 2 {
                        let slen = self.reg_stack.len() - fb;
                        let maybe_pair = match (
                            self.reg_stack.get(fb + (slen - 2)),
                            self.reg_stack.get(fb + (slen - 1)),
                        ) {
                            (Some(&Value::Int(idx)), Some(Value::Tuple(t))) if idx >= 0 => {
                                let ptr = Arc::as_ptr(t) as usize;
                                self.frames[nf]
                                    .forin_gens
                                    .iter()
                                    .rposition(|g| g.marker_ptr == ptr)
                                    .map(|gi| (gi, idx))
                            }
                            _ => None,
                        };
                        if let Some((gi, idx)) = maybe_pair {
                            self.frames[nf].inst_ip = inst.orig_ip as usize;
                            match self.forin_gen_len_step(nf, gi, idx) {
                                Ok(n) => {
                                    *self.reg_stack.last_mut().unwrap() = Value::Int(n);
                                    pc_u += 1;
                                    continue;
                                }
                                Err(err) => {
                                    self.frames[nf].inst_ip = inst.orig_ip as usize;
                                    self.error = Some(err);
                                    return None;
                                }
                            }
                        }
                    }
                    let slots = &mut self.reg_stack[fb..];
                    let Some(top) = slots.last() else {
                        fallback!();
                    };
                    let len_opt = match top {
                        Value::Tuple(t) => Some(crate::value::with_ref(t, |v| v.len())),
                        Value::List(d) | Value::VecDyn(d) => {
                            Some(crate::value::with_ref(d, |g| g.len()))
                        }
                        Value::Map(m) => Some(crate::value::with_ref(m, |g| g.len())),
                        Value::Vector(v) => Some(crate::value::with_ref(v, |g| g.data.len())),
                        Value::Matrix(m) => Some(crate::value::with_ref(m, |g| g.rows * g.cols)),
                        Value::Bytes(b) => Some(crate::value::with_ref(b, |g| g.len())),
                        Value::Str(s) => Some(s.char_len()),
                        Value::ListView(v) => Some(v.len),
                        _ => None,
                    };
                    let Some(n) = len_opt else {
                        fallback!();
                    };
                    *slots.last_mut().unwrap() = Value::Int(n as i64);
                    pc_u += 1;
                }
                DecodedOp::GetGlobal => {
                    let gidx = inst.a as usize;
                    let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
                    let globals_ptr = Arc::as_ptr(&self.frames[nf].globals) as usize;
                    let cur_gen = VM_GLOBAL_GEN.load(std::sync::atomic::Ordering::Relaxed);
                    let cache_slot = self.ensure_global_cache_slot(chunk_ptr, gidx);
                    // PERF-JIT2: Tier-0 peek-fusion for unshadowed 2-arg bitwise ops
                    // (`GetGlobal bit_*; GetLocal v; IntConst|GetLocal|Const rhs; Call 2`)
                    // avoiding `Arc<NativeFn>` refcount churn and 4-op dispatch.
                    if self.opt_enabled && pc_u + 3 < cur_dec.insts.len() {
                        let i1 = cur_dec.insts[pc_u + 1];
                        let i2 = cur_dec.insts[pc_u + 2];
                        let i3 = cur_dec.insts[pc_u + 3];
                        if i1.op == DecodedOp::GetLocal && i3.op == DecodedOp::Call && i3.aux == 2 {
                            let bit_kind = match &self.global_cache[cache_slot] {
                                Some(c)
                                    if c.globals_ptr == globals_ptr
                                        && c.chunk_ptr == chunk_ptr
                                        && c.const_idx == gidx as u16
                                        && c.gen == cur_gen =>
                                {
                                    if let Value::Native(n) = &c.val {
                                        if std::ptr::fn_addr_eq(
                                            n.func,
                                            crate::stdlib::inline_bit_and_impl(),
                                        ) {
                                            Some(0u8)
                                        } else if std::ptr::fn_addr_eq(
                                            n.func,
                                            crate::stdlib::inline_bit_or_impl(),
                                        ) {
                                            Some(1u8)
                                        } else if std::ptr::fn_addr_eq(
                                            n.func,
                                            crate::stdlib::inline_bit_xor_impl(),
                                        ) {
                                            Some(2u8)
                                        } else if std::ptr::fn_addr_eq(
                                            n.func,
                                            crate::stdlib::inline_shl_impl(),
                                        ) {
                                            Some(3u8)
                                        } else if std::ptr::fn_addr_eq(
                                            n.func,
                                            crate::stdlib::inline_shr_impl(),
                                        ) {
                                            Some(4u8)
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    }
                                }
                                _ => None,
                            };
                            if let Some(kind) = bit_kind {
                                let s1 = i1.a as usize;
                                flush_if!(s1);
                                let rhs_opt = match i2.op {
                                    DecodedOp::IntConst => Some(cur_dec.int_consts[i2.a as usize]),
                                    DecodedOp::GetLocal => {
                                        let s2 = i2.a as usize;
                                        flush_if!(s2);
                                        match self.reg_stack.get(fb + (s2)) {
                                            Some(Value::Int(v)) => Some(*v),
                                            _ => None,
                                        }
                                    }
                                    DecodedOp::Const => {
                                        match self.frames[nf]
                                            .func
                                            .chunk
                                            .constants
                                            .get(i2.a as usize)
                                        {
                                            Some(Value::Int(v)) => Some(*v),
                                            _ => None,
                                        }
                                    }
                                    _ => None,
                                };
                                if let (Some(Value::Int(av)), Some(bv)) =
                                    (self.reg_stack.get(fb + (s1)), rhs_opt)
                                {
                                    let res = match kind {
                                        0 => Some(*av & bv),
                                        1 => Some(*av | bv),
                                        2 => Some(*av ^ bv),
                                        3 if (bv as u64) < 64 => Some(av.wrapping_shl(bv as u32)),
                                        4 if (bv as u64) < 64 => Some(av.wrapping_shr(bv as u32)),
                                        _ => None,
                                    };
                                    if let Some(v) = res {
                                        self.reg_stack.push(Value::Int(v));
                                        pc_u += 4;
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    let hit_val = match &self.global_cache[cache_slot] {
                        Some(c)
                            if c.globals_ptr == globals_ptr
                                && c.chunk_ptr == chunk_ptr
                                && c.const_idx == gidx as u16
                                && c.gen == cur_gen =>
                        {
                            Some(match &c.val {
                                Value::Int(i) => Value::Int(*i),
                                Value::Bool(b) => Value::Bool(*b),
                                Value::Float(x) => Value::Float(*x),
                                Value::Null => Value::Null,
                                other => other.clone(),
                            })
                        }
                        _ => None,
                    };
                    let val = match hit_val {
                        Some(v) => v,
                        None => match self.resolve_global_fast(nf, gidx) {
                            Some(v) => v,
                            None => fallback!(),
                        },
                    };
                    self.reg_stack.push(val);
                    pc_u += 1;
                }
                DecodedOp::Call => {
                    let argc = inst.aux as usize;
                    let slen = self.reg_stack.len() - fb;
                    if slen < argc + 1 {
                        fallback!();
                    }
                    let callee_pos = slen - 1 - argc;
                    match &self.reg_stack[fb..][callee_pos] {
                        Value::VFunc(fd)
                            if fd.arity == argc
                                && fd.min_arity == argc
                                && fd.own_upvalues == 0
                                && self.depth < self.max_depth =>
                        {
                            *cancel_poll = cancel_poll.saturating_add(1);
                            if *cancel_poll >= poll_limit {
                                fallback!();
                            }
                            let callee_dec = match fd
                                .chunk
                                .decoded
                                .get_or_init(|| decode::DecodedChunk::compile(&fd.chunk))
                            {
                                Some(d) => d,
                                None => fallback!(),
                            };
                            let calls = callee_dec
                                .feedback
                                .bump_call_capped(self.jit_config.threshold_calls.max(1024));
                            let jit_candidate = !matches!(
                                callee_dec.jit.get(),
                                Some(jit::JitCacheSlot::Ineligible)
                            ) && !(self.jit_config.mode == jit::JitMode::Auto
                                && callee_dec.jit.get().is_none()
                                && callee_dec
                                    .jit_queued
                                    .load(std::sync::atomic::Ordering::Relaxed))
                                && (callee_dec.jit.get().is_some()
                                    || self.jit_config.mode == jit::JitMode::Eager
                                    || self
                                        .should_tier_up_auto_fn(
                                            calls,
                                            jit::is_tiny_loop_free_leaf(callee_dec),
                                        )
                                        .0);
                            if (*cancel_poll & 63) == 0
                                && self.jit_config.mode == jit::JitMode::Auto
                                && !jit::is_llvm_loaded()
                            {
                                self.jit_work_units = self.jit_work_units.saturating_add(64);
                            }
                            if self.jit_effectively_enabled()
                                && jit_candidate
                                && fd.upvalues.is_empty()
                                && argc <= jit::MAX_JIT_ARITY
                            {
                                let args_slice = &self.reg_stack[fb..][callee_pos + 1..slen];
                                if args_slice.iter().all(|v| {
                                    matches!(
                                        v,
                                        Value::Int(_)
                                            | Value::Bool(_)
                                            | Value::Float(_)
                                            | Value::Null
                                    )
                                }) {
                                    let mut stack_args: [Value; jit::MAX_JIT_ARITY] =
                                        std::array::from_fn(|_| Value::Null);
                                    for (k, a) in args_slice.iter().enumerate() {
                                        stack_args[k] = match a {
                                            Value::Int(i) => Value::Int(*i),
                                            Value::Bool(b) => Value::Bool(*b),
                                            Value::Float(x) => Value::Float(*x),
                                            Value::Null => Value::Null,
                                            _ => a.clone(),
                                        };
                                    }
                                    let fd_c = Arc::clone(fd);
                                    let callee_dec_c = Arc::clone(callee_dec);
                                    let expected_globals =
                                        fd_c.globals.as_ref().unwrap_or(&self.globals).clone();
                                    if let Some(jit_out) = self.try_exec_jit_direct(
                                        &fd_c,
                                        &expected_globals,
                                        &callee_dec_c,
                                        &stack_args[..argc],
                                        self.depth + 1,
                                        cancel_poll,
                                        poll_limit,
                                    ) {
                                        match jit_out {
                                            Ok(ret_val) => {
                                                self.reg_stack.truncate(fb + (callee_pos));
                                                if let Value::Bool(b) = ret_val {
                                                    match cur_dec.insts.get(pc_u + 1) {
                                                        Some(next)
                                                            if next.op
                                                                == DecodedOp::JumpIfFalse =>
                                                        {
                                                            let next_pc = if b {
                                                                pc_u + 2
                                                            } else {
                                                                next.d as usize
                                                            };
                                                            jump_to!(next_pc);
                                                            continue;
                                                        }
                                                        Some(next)
                                                            if next.op == DecodedOp::JumpIfTrue =>
                                                        {
                                                            let next_pc = if b {
                                                                next.d as usize
                                                            } else {
                                                                pc_u + 2
                                                            };
                                                            jump_to!(next_pc);
                                                            continue;
                                                        }
                                                        _ => {}
                                                    }
                                                }
                                                self.reg_stack.push(ret_val);
                                                pc_u += 1;
                                                continue;
                                            }
                                            Err((deopt_ip, deopt_slots)) => {
                                                let ret_ip =
                                                    inst.orig_ip as usize + inst.ext as usize;
                                                self.reg_stack.truncate(fb + callee_pos);
                                                let callee_base = self.reg_stack.len();
                                                self.frames[nf].slot_len = callee_pos;
                                                self.frames[nf].ip = ret_ip;
                                                self.frames[nf].inst_ip = inst.orig_ip as usize;
                                                self.frames[nf].ret_pc = (pc_u + 1) as u32;
                                                self.frames[nf].decoded = Some(cur_dec);
                                                let dlen = deopt_slots.len();
                                                self.reg_stack.extend(deopt_slots);
                                                self.depth += 1;
                                                self.frames.push(CallFrame {
                                                    func: fd_c,
                                                    globals: expected_globals,
                                                    label: FrameLabel::Fn,
                                                    ip: deopt_ip,
                                                    inst_ip: deopt_ip,
                                                    ret_pc: u32::MAX,
                                                    decoded: None,
                                                    slot_base: callee_base,
                                                    slot_len: dlen,
                                                    ret_stack_top: callee_base,
                                                    captured: Vec::new(),
                                                    own_cells: Vec::new(),
                                                    guards: Vec::new(),
                                                    ctor_result: None,
                                                    forin_gens: Vec::new(),
                                                });
                                                return None;
                                            }
                                        }
                                    }
                                }
                            }
                            let Value::VFunc(fd) = &self.reg_stack[fb..][callee_pos] else {
                                fallback!();
                            };
                            let callee_dec =
                                fd.chunk.decoded.get().and_then(|d| d.as_ref()).unwrap();
                            if callee_dec.is_pure_leaf && fd.upvalues.is_empty() && argc <= 4 {
                                let args_slice = &self.reg_stack[fb..][callee_pos + 1..slen];
                                if args_slice.iter().all(|v| {
                                    matches!(
                                        v,
                                        Value::Int(_)
                                            | Value::Bool(_)
                                            | Value::Float(_)
                                            | Value::Null
                                    )
                                }) {
                                    let mut local_poll = *cancel_poll;
                                    if let Some(ret_val) = Self::exec_pure_leaf_slice(
                                        callee_dec,
                                        &fd.chunk.constants,
                                        args_slice,
                                        &mut self.leaf_slots,
                                        &mut local_poll,
                                        poll_limit,
                                    ) {
                                        *cancel_poll = local_poll;
                                        self.reg_stack.truncate(fb + (callee_pos));
                                        if let Value::Bool(b) = ret_val {
                                            match cur_dec.insts.get(pc_u + 1) {
                                                Some(next) if next.op == DecodedOp::JumpIfFalse => {
                                                    let next_pc =
                                                        if b { pc_u + 2 } else { next.d as usize };
                                                    jump_to!(next_pc);
                                                    continue;
                                                }
                                                Some(next) if next.op == DecodedOp::JumpIfTrue => {
                                                    let next_pc =
                                                        if b { next.d as usize } else { pc_u + 2 };
                                                    jump_to!(next_pc);
                                                    continue;
                                                }
                                                _ => {}
                                            }
                                        }
                                        self.reg_stack.push(ret_val);
                                        pc_u += 1;
                                        continue;
                                    }
                                    // On poll limit or dynamic bailout, fall through to push a
                                    // real `CallFrame` so long pure-leaf loops make forward progress.
                                }
                            }
                            let ret_ip = inst.orig_ip as usize + inst.ext as usize;
                            let expected_globals = fd.globals.as_ref().unwrap_or(&self.globals);
                            let rec_hit = if fd.upvalues.is_empty()
                                && self.frame_pool.last().is_some_and(|(rec, _)| {
                                    Arc::ptr_eq(&rec.func, fd)
                                        && Arc::ptr_eq(&rec.globals, expected_globals)
                                }) {
                                self.frame_pool.pop()
                            } else {
                                None
                            };
                            if let Some((mut rec, rec_dec)) = rec_hit {
                                let ret_top = fb + callee_pos;
                                let callee_base = ret_top + 1;
                                self.frames[nf].slot_len = callee_pos;
                                self.frames[nf].ip = ret_ip;
                                self.frames[nf].inst_ip = inst.orig_ip as usize;
                                self.frames[nf].ret_pc = (pc_u + 1) as u32;
                                self.frames[nf].decoded = Some(cur_dec);
                                rec.slot_base = callee_base;
                                rec.slot_len = argc;
                                rec.ret_stack_top = ret_top;
                                self.depth += 1;
                                self.frames.push(rec);
                                nf = self.frames.len() - 1;
                                fb = callee_base;
                                cur_dec = rec_dec;
                                pc_u = 0;
                            } else {
                                let callee_dec_c = Arc::clone(callee_dec);
                                let fd_c = Arc::clone(fd);
                                let frame_globals = Arc::clone(expected_globals);
                                let ret_top = fb + callee_pos;
                                let callee_base = ret_top + 1;
                                self.frames[nf].slot_len = callee_pos;
                                self.frames[nf].ip = ret_ip;
                                self.frames[nf].inst_ip = inst.orig_ip as usize;
                                self.frames[nf].ret_pc = (pc_u + 1) as u32;
                                self.frames[nf].decoded = Some(cur_dec);
                                self.depth += 1;
                                self.frames.push(CallFrame {
                                    func: fd_c,
                                    globals: frame_globals,
                                    label: FrameLabel::Fn,
                                    ip: 0,
                                    inst_ip: 0,
                                    ret_pc: u32::MAX,
                                    decoded: None,
                                    slot_base: callee_base,
                                    slot_len: argc,
                                    ret_stack_top: ret_top,
                                    captured: Vec::new(),
                                    own_cells: Vec::new(),
                                    guards: Vec::new(),
                                    ctor_result: None,
                                    forin_gens: Vec::new(),
                                });
                                nf = self.frames.len() - 1;
                                fb = callee_base;
                                cur_dec = callee_dec_c;
                                pc_u = 0;
                            }
                        }
                        Value::Native(n)
                            if argc == 1
                                && std::ptr::fn_addr_eq(
                                    n.func,
                                    crate::stdlib::inline_string_impl(),
                                ) =>
                        {
                            if matches!(
                                self.reg_stack[fb + slen - 1],
                                Value::VInstance(_) | Value::Map(_)
                            ) {
                                fallback!();
                            }
                            let arg_val = (self.reg_stack.len() > fb)
                                .then(|| self.reg_stack.pop().unwrap())
                                .unwrap();
                            (self.reg_stack.len() > fb).then(|| self.reg_stack.pop().unwrap());
                            let s: crate::value::ThinArcStr = match arg_val {
                                Value::Int(i) => crate::stdlib::int_to_string_value(i),
                                Value::Str(s) => s,
                                other => crate::value::display_value(&other).into(),
                            };
                            self.reg_stack.push(Value::Str(s));
                            pc_u += 1;
                        }
                        Value::Native(n)
                            if argc == 1
                                && std::ptr::fn_addr_eq(
                                    n.func,
                                    crate::stdlib::inline_len_impl(),
                                ) =>
                        {
                            let Ok(len) = collections::len_of(&self.reg_stack[fb..][slen - 1])
                            else {
                                fallback!();
                            };
                            self.reg_stack.truncate(fb + (callee_pos));
                            self.reg_stack.push(Value::Int(len as i64));
                            pc_u += 1;
                        }
                        Value::Native(n) if argc == 2 => {
                            let bit_kind = if std::ptr::fn_addr_eq(
                                n.func,
                                crate::stdlib::inline_bit_and_impl(),
                            ) {
                                Some(0u8)
                            } else if std::ptr::fn_addr_eq(
                                n.func,
                                crate::stdlib::inline_bit_or_impl(),
                            ) {
                                Some(1u8)
                            } else if std::ptr::fn_addr_eq(
                                n.func,
                                crate::stdlib::inline_bit_xor_impl(),
                            ) {
                                Some(2u8)
                            } else if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_shl_impl())
                            {
                                Some(3u8)
                            } else if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_shr_impl())
                            {
                                Some(4u8)
                            } else {
                                None
                            };
                            if let Some(kind) = bit_kind {
                                if let (Value::Int(av), Value::Int(bv)) = (
                                    &self.reg_stack[fb..][callee_pos + 1],
                                    &self.reg_stack[fb..][callee_pos + 2],
                                ) {
                                    let res = match kind {
                                        0 => Some(*av & *bv),
                                        1 => Some(*av | *bv),
                                        2 => Some(*av ^ *bv),
                                        3 if (*bv as u64) < 64 => Some(av.wrapping_shl(*bv as u32)),
                                        4 if (*bv as u64) < 64 => Some(av.wrapping_shr(*bv as u32)),
                                        _ => None,
                                    };
                                    if let Some(v) = res {
                                        self.reg_stack.truncate(fb + (callee_pos));
                                        self.reg_stack.push(Value::Int(v));
                                        pc_u += 1;
                                        continue;
                                    }
                                }
                            }
                            fallback!();
                        }
                        _ => fallback!(),
                    }
                }
                DecodedOp::IndexGet => {
                    if !self.frames[nf].forin_gens.is_empty() && (self.reg_stack.len() - fb) >= 2 {
                        let slen = self.reg_stack.len() - fb;
                        let maybe_t = match (
                            &self.reg_stack[fb..][slen - 2],
                            &self.reg_stack[fb..][slen - 1],
                        ) {
                            (Value::Tuple(t), Value::Int(idx)) => Some((Arc::clone(t), *idx)),
                            _ => None,
                        };
                        if let Some((t, idx)) = maybe_t {
                            if let Some(item) =
                                Self::take_forin_gen_item(&mut self.frames[nf].forin_gens, &t, idx)
                            {
                                self.reg_stack.truncate(fb + (slen - 2));
                                self.reg_stack.push(item);
                                pc_u += 1;
                                continue;
                            }
                        }
                    }
                    let slots = &mut self.reg_stack[fb..];
                    let slen = slots.len();
                    if slen < 2 {
                        fallback!();
                    }
                    let val_opt = match (&slots[slen - 2], &slots[slen - 1]) {
                        (Value::Map(m), Value::Str(k)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_STR);
                            crate::value::with_ref(m, |guard| guard.get_str(k.as_ref()).cloned())
                        }
                        (Value::Map(m), Value::Int(k)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_INT);
                            crate::value::with_ref(m, |guard| guard.get_int(*k).cloned())
                        }
                        (Value::List(d) | Value::VecDyn(d), Value::Int(idx)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_INT);
                            let idx = *idx;
                            crate::value::with_ref(d, |guard| {
                                let len = guard.len();
                                let res = if idx < 0 { len as i64 + idx } else { idx };
                                if res >= 0 && (res as usize) < len {
                                    guard.get(res as usize)
                                } else {
                                    None
                                }
                            })
                        }
                        (Value::Tuple(t), Value::Int(idx)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_OTHER);
                            let idx = *idx;
                            crate::value::with_ref(t, |items| {
                                let len = items.len();
                                let res = if idx < 0 { len as i64 + idx } else { idx };
                                if res >= 0 && (res as usize) < len {
                                    Some(items[res as usize].clone())
                                } else {
                                    None
                                }
                            })
                        }
                        (Value::Str(s), Value::Int(idx)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_STR);
                            s.index_char_str(*idx).ok().map(Value::Str)
                        }
                        (Value::Vector(v), Value::Int(idx)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_FLOAT);
                            let idx = *idx;
                            crate::value::with_ref(v, |guard| {
                                let len = guard.data.len();
                                let res = if idx < 0 { len as i64 + idx } else { idx };
                                if res >= 0 && (res as usize) < len {
                                    Some(Value::Float(guard.data[res as usize]))
                                } else {
                                    None
                                }
                            })
                        }
                        (Value::Matrix(m), Value::Int(idx)) if *idx >= 0 => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_FLOAT);
                            let u = *idx as usize;
                            crate::value::with_ref(m, |guard| {
                                guard.data.get(u).copied().map(Value::Float)
                            })
                        }
                        _ => None,
                    };
                    let Some(v) = val_opt else {
                        fallback!();
                    };
                    self.reg_stack.truncate(fb + (slen - 2));
                    self.reg_stack.push(v);
                    pc_u += 1;
                }
                DecodedOp::IndexSet | DecodedOp::IndexSetPop => {
                    let keep_val = inst.op == DecodedOp::IndexSet;
                    let slots = &mut self.reg_stack[fb..];
                    let slen = slots.len();
                    if slen < 3 {
                        fallback!();
                    }
                    let handled = matches!(
                        (&slots[slen - 3], &slots[slen - 2]),
                        (Value::Map(_), Value::Str(_) | Value::Int(_))
                            | (Value::List(_) | Value::VecDyn(_), Value::Int(_))
                            | (Value::Vector(_), Value::Int(_))
                            | (Value::Matrix(_), Value::Int(_))
                    );
                    if !handled {
                        fallback!();
                    }
                    // Check bounds/namespace before popping so a bailout leaves stack untouched for `fallback!()`.
                    let ok = match (&slots[slen - 3], &slots[slen - 2], &slots[slen - 1]) {
                        (Value::Map(m), Value::Str(k), v_ref) => {
                            vm_index_set_map_str(m, k.as_ref(), v_ref, keep_val)
                        }
                        (Value::Map(m), Value::Int(k), v_ref) => {
                            vm_index_set_map_int(m, *k, v_ref, keep_val)
                        }
                        (Value::List(d) | Value::VecDyn(d), Value::Int(idx), v_ref) => {
                            vm_index_set_vec(d, *idx, v_ref)
                        }
                        (Value::Vector(vec_ref), Value::Int(idx), v_ref) => {
                            let num = match v_ref {
                                Value::Float(f) => Some(*f),
                                Value::Int(n) => Some(*n as f64),
                                _ => None,
                            };
                            if let Some(fv) = num {
                                let idx = *idx;
                                vec_ref.with_mut(|g| {
                                    let Some(u) = vm_resolve_idx(g.data.len(), idx) else {
                                        return false;
                                    };
                                    g.data[u] = fv;
                                    true
                                })
                            } else {
                                false
                            }
                        }
                        (Value::Matrix(mat_ref), Value::Int(idx), v_ref) if *idx >= 0 => {
                            let num = match v_ref {
                                Value::Float(f) => Some(*f),
                                Value::Int(n) => Some(*n as f64),
                                _ => None,
                            };
                            if let Some(fv) = num {
                                let u = *idx as usize;
                                mat_ref.with_mut(|g| {
                                    if let Some(cell) = g.data.get_mut(u) {
                                        *cell = fv;
                                        true
                                    } else {
                                        false
                                    }
                                })
                            } else {
                                false
                            }
                        }
                        _ => false,
                    };
                    if !ok {
                        fallback!();
                    }
                    if keep_val {
                        let v = self.reg_stack.pop().unwrap();
                        self.reg_stack.truncate(fb + (slen - 3));
                        self.reg_stack.push(v);
                    } else {
                        self.reg_stack.truncate(fb + (slen - 3));
                    }
                    pc_u += 1;
                }
                DecodedOp::IndexSetLocal3 => {
                    let a_slot = inst.a as usize;
                    let i_slot = inst.b as usize;
                    let v_slot = inst.c as usize;
                    flush_if!(a_slot);
                    flush_if!(i_slot);
                    flush_if!(v_slot);
                    let slots = &self.reg_stack[fb..];
                    let ok = match (slots.get(a_slot), slots.get(i_slot), slots.get(v_slot)) {
                        (
                            Some(Value::List(d) | Value::VecDyn(d)),
                            Some(&Value::Int(idx)),
                            Some(v),
                        ) => vm_index_set_vec(d, idx, v),
                        (Some(Value::Map(m)), Some(Value::Str(k)), Some(v)) => {
                            vm_index_set_map_str(m, k.as_ref(), v, false)
                        }
                        (Some(Value::Map(m)), Some(&Value::Int(k)), Some(v)) => {
                            vm_index_set_map_int(m, k, v, false)
                        }
                        (Some(Value::Vector(vec_ref)), Some(&Value::Int(idx)), Some(v)) => {
                            let num = match v {
                                Value::Float(f) => Some(*f),
                                Value::Int(n) => Some(*n as f64),
                                _ => None,
                            };
                            if let Some(fv) = num {
                                vec_ref.with_mut(|g| {
                                    let Some(u) = vm_resolve_idx(g.data.len(), idx) else {
                                        return false;
                                    };
                                    g.data[u] = fv;
                                    true
                                })
                            } else {
                                false
                            }
                        }
                        (Some(Value::Matrix(mat_ref)), Some(&Value::Int(idx)), Some(v))
                            if idx >= 0 =>
                        {
                            let num = match v {
                                Value::Float(f) => Some(*f),
                                Value::Int(n) => Some(*n as f64),
                                _ => None,
                            };
                            if let Some(fv) = num {
                                mat_ref.with_mut(|g| {
                                    if let Some(cell) = g.data.get_mut(idx as usize) {
                                        *cell = fv;
                                        true
                                    } else {
                                        false
                                    }
                                })
                            } else {
                                false
                            }
                        }
                        _ => false,
                    };
                    if !ok {
                        fallback!();
                    }
                    pc_u += 1;
                }
                DecodedOp::IndexSetLocalPop => {
                    let a_slot = inst.a as usize;
                    let i_slot = inst.b as usize;
                    flush_if!(a_slot);
                    flush_if!(i_slot);
                    let slots = &mut self.reg_stack[fb..];
                    let ok = match (slots.get(a_slot), slots.get(i_slot), slots.last()) {
                        (
                            Some(Value::List(d) | Value::VecDyn(d)),
                            Some(&Value::Int(idx)),
                            Some(v),
                        ) => vm_index_set_vec(d, idx, v),
                        (Some(Value::Map(m)), Some(Value::Str(k)), Some(v)) => {
                            vm_index_set_map_str(m, k.as_ref(), v, false)
                        }
                        (Some(Value::Map(m)), Some(&Value::Int(k)), Some(v)) => {
                            vm_index_set_map_int(m, k, v, false)
                        }
                        (Some(Value::Vector(vec_ref)), Some(&Value::Int(idx)), Some(v)) => {
                            let num = match v {
                                Value::Float(f) => Some(*f),
                                Value::Int(n) => Some(*n as f64),
                                _ => None,
                            };
                            if let Some(fv) = num {
                                vec_ref.with_mut(|g| {
                                    let Some(u) = vm_resolve_idx(g.data.len(), idx) else {
                                        return false;
                                    };
                                    g.data[u] = fv;
                                    true
                                })
                            } else {
                                false
                            }
                        }
                        (Some(Value::Matrix(mat_ref)), Some(&Value::Int(idx)), Some(v))
                            if idx >= 0 =>
                        {
                            let num = match v {
                                Value::Float(f) => Some(*f),
                                Value::Int(n) => Some(*n as f64),
                                _ => None,
                            };
                            if let Some(fv) = num {
                                mat_ref.with_mut(|g| {
                                    if let Some(cell) = g.data.get_mut(idx as usize) {
                                        *cell = fv;
                                        true
                                    } else {
                                        false
                                    }
                                })
                            } else {
                                false
                            }
                        }
                        _ => false,
                    };
                    if !ok {
                        fallback!();
                    }
                    self.reg_stack.pop();
                    pc_u += 1;
                }
                DecodedOp::IndexSetLocalConst => {
                    let a_slot = inst.a as usize;
                    flush_if!(a_slot);
                    let slots = &mut self.reg_stack[fb..];
                    let ok = match (inst.aux, slots.get(a_slot), slots.last()) {
                        (1, Some(Value::Map(m)), Some(v)) => {
                            let (ref ks, _) = cur_dec.str_keys[inst.c as usize];
                            vm_index_set_map_str(m, ks.as_str(), v, false)
                        }
                        (2, Some(Value::List(d) | Value::VecDyn(d)), Some(v)) => {
                            let idx = cur_dec.int_consts[inst.c as usize];
                            vm_index_set_vec(d, idx, v)
                        }
                        (2, Some(Value::Map(m)), Some(v)) => {
                            let key_i = cur_dec.int_consts[inst.c as usize];
                            vm_index_set_map_int(m, key_i, v, false)
                        }
                        (2, Some(Value::Vector(vec_ref)), Some(v)) => {
                            let idx = cur_dec.int_consts[inst.c as usize];
                            let num = match v {
                                Value::Float(f) => Some(*f),
                                Value::Int(n) => Some(*n as f64),
                                _ => None,
                            };
                            if let Some(fv) = num {
                                vec_ref.with_mut(|g| {
                                    let Some(u) = vm_resolve_idx(g.data.len(), idx) else {
                                        return false;
                                    };
                                    g.data[u] = fv;
                                    true
                                })
                            } else {
                                false
                            }
                        }
                        (2, Some(Value::Matrix(mat_ref)), Some(v)) => {
                            let idx = cur_dec.int_consts[inst.c as usize];
                            let num = match v {
                                Value::Float(f) => Some(*f),
                                Value::Int(n) => Some(*n as f64),
                                _ => None,
                            };
                            if idx >= 0 {
                                if let Some(fv) = num {
                                    mat_ref.with_mut(|g| {
                                        if let Some(cell) = g.data.get_mut(idx as usize) {
                                            *cell = fv;
                                            true
                                        } else {
                                            false
                                        }
                                    })
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        }
                        _ => false,
                    };
                    if !ok {
                        fallback!();
                    }
                    self.reg_stack.pop();
                    pc_u += 1;
                }
                DecodedOp::IndexAugLocal => {
                    let op1 = decode::BinKind::from_u8(inst.aux & 7);
                    let mode = inst.aux >> 3;
                    let a_slot = inst.a as usize;
                    let i_slot = inst.b as usize;
                    flush_if!(a_slot);
                    flush_if!(i_slot);
                    if mode == 1 {
                        flush_if!(inst.c as usize);
                    } else if mode == 3 {
                        flush_if!((inst.c >> 8) as usize);
                        flush_if!((inst.c & 0xff) as usize);
                    }
                    let slots = &mut self.reg_stack[fb..];
                    enum AugRhs {
                        Int(i64),
                        Float(f64),
                    }
                    let rhs_opt = match mode {
                        0 => match slots.last() {
                            Some(&Value::Int(n)) => Some(AugRhs::Int(n)),
                            Some(&Value::Float(f)) => Some(AugRhs::Float(f)),
                            _ => None,
                        },
                        1 => match slots.get(inst.c as usize) {
                            Some(&Value::Int(n)) => Some(AugRhs::Int(n)),
                            Some(&Value::Float(f)) => Some(AugRhs::Float(f)),
                            _ => None,
                        },
                        2 => Some(AugRhs::Int(cur_dec.int_consts[inst.c as usize])),
                        3 => {
                            let op2 = decode::BinKind::from_u8(inst.ext as u8);
                            let j_slot = (inst.c >> 8) as usize;
                            let u_slot = (inst.c & 0xff) as usize;
                            match (slots.get(j_slot), slots.get(u_slot)) {
                                (Some(&Value::Int(jv)), Some(&Value::Int(uv))) => {
                                    op2.eval_i64(jv, uv).map(AugRhs::Int)
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    let Some(rhs) = rhs_opt else {
                        fallback!();
                    };
                    let ok = match (slots.get(a_slot), slots.get(i_slot), rhs) {
                        (
                            Some(Value::List(d) | Value::VecDyn(d)),
                            Some(&Value::Int(idx)),
                            AugRhs::Int(rv),
                        ) => d.with_mut(|g| {
                            let Some(u) = vm_resolve_idx(g.len(), idx) else {
                                return false;
                            };
                            g.aug_i64_at(u, rv, |cur, r| op1.eval_i64(cur, r))
                        }),
                        (
                            Some(Value::List(d) | Value::VecDyn(d)),
                            Some(&Value::Int(idx)),
                            AugRhs::Float(rf),
                        ) => d.with_mut(|g| {
                            let Some(u) = vm_resolve_idx(g.len(), idx) else {
                                return false;
                            };
                            g.aug_f64_at(u, rf, |cur, r| op1.eval_f64(cur, r))
                        }),
                        _ => false,
                    };
                    if !ok {
                        fallback!();
                    }
                    if mode == 0 {
                        self.reg_stack.pop();
                    }
                    pc_u += 1;
                }
                DecodedOp::Index2GetLocal3 => {
                    let a_slot = inst.a as usize;
                    let i_slot = inst.b as usize;
                    let k_slot = inst.c as usize;
                    flush_if!(a_slot);
                    flush_if!(i_slot);
                    flush_if!(k_slot);
                    let slots = &self.reg_stack[fb..];
                    let val_opt = match (slots.get(a_slot), slots.get(i_slot), slots.get(k_slot)) {
                        (
                            Some(Value::List(outer) | Value::VecDyn(outer)),
                            Some(&Value::Int(i_idx)),
                            Some(&Value::Int(k_idx)),
                        ) => vm_index2_get_vec(outer, i_idx, k_idx),
                        _ => None,
                    };
                    let Some(v) = val_opt else {
                        fallback!();
                    };
                    self.reg_stack.push(v);
                    pc_u += 1;
                }
                DecodedOp::AddLocalMulIndex2D => {
                    let a_slot = (inst.a >> 8) as usize;
                    let i_slot = (inst.a & 0xff) as usize;
                    let b_slot = (inst.b >> 8) as usize;
                    let j_slot = (inst.b & 0xff) as usize;
                    let s_slot = (inst.c >> 8) as usize;
                    let k_slot = (inst.c & 0xff) as usize;
                    let slots = &mut self.reg_stack[fb..];
                    let next_int = match (
                        slots.get(s_slot),
                        slots.get(a_slot),
                        slots.get(i_slot),
                        slots.get(k_slot),
                        slots.get(b_slot),
                        slots.get(j_slot),
                    ) {
                        (
                            Some(&Value::Int(acc)),
                            Some(Value::List(la) | Value::VecDyn(la)),
                            Some(&Value::Int(ii)),
                            Some(&Value::Int(kk)),
                            Some(Value::List(lb) | Value::VecDyn(lb)),
                            Some(&Value::Int(jj)),
                        ) => {
                            let va = crate::value::with_ref(la, |g| {
                                let ri = vm_resolve_idx(g.len(), ii)?;
                                let collections::VecStorage::Any(rows) = g.storage() else {
                                    return None;
                                };
                                match &rows[ri] {
                                    Value::List(row) | Value::VecDyn(row) => {
                                        if Arc::ptr_eq(la, row) {
                                            let rk = vm_resolve_idx(g.len(), kk)?;
                                            g.get_i64(rk)
                                        } else {
                                            crate::value::with_ref(row, |rg| {
                                                let rk = vm_resolve_idx(rg.len(), kk)?;
                                                rg.get_i64(rk)
                                            })
                                        }
                                    }
                                    _ => None,
                                }
                            });
                            let vb = if va.is_some() {
                                crate::value::with_ref(lb, |g| {
                                    let rk = vm_resolve_idx(g.len(), kk)?;
                                    let collections::VecStorage::Any(rows) = g.storage() else {
                                        return None;
                                    };
                                    match &rows[rk] {
                                        Value::List(row) | Value::VecDyn(row) => {
                                            if Arc::ptr_eq(lb, row) {
                                                let rj = vm_resolve_idx(g.len(), jj)?;
                                                g.get_i64(rj)
                                            } else {
                                                crate::value::with_ref(row, |rg| {
                                                    let rj = vm_resolve_idx(rg.len(), jj)?;
                                                    rg.get_i64(rj)
                                                })
                                            }
                                        }
                                        _ => None,
                                    }
                                })
                            } else {
                                None
                            };
                            match (va, vb) {
                                (Some(a_v), Some(b_v)) => {
                                    a_v.checked_mul(b_v).and_then(|p| acc.checked_add(p))
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    };
                    let Some(sum) = next_int else {
                        fallback!();
                    };
                    set_int_slot!(slots, s_slot, sum);
                    pc_u += 1;
                }
                DecodedOp::CmpEqStrIndexLocal => {
                    let s1_slot = (inst.a >> 8) as usize;
                    let i_slot = (inst.a & 0xff) as usize;
                    let s2_slot = (inst.b >> 8) as usize;
                    let j_slot = (inst.b & 0xff) as usize;
                    let off1 = ((inst.c >> 8) as u8 as i8) as i64;
                    let off2 = ((inst.c & 0xff) as u8 as i8) as i64;
                    let is_ne = (inst.aux & 1) != 0;
                    let has_jump = (inst.aux & 2) != 0;
                    let is_jtrue = (inst.aux & 4) != 0;
                    flush_if!(s1_slot);
                    flush_if!(s2_slot);
                    flush_if!(i_slot);
                    flush_if!(j_slot);
                    let slots = &mut self.reg_stack[fb..];
                    let cond_opt = match (
                        slots.get(s1_slot),
                        slots.get(i_slot),
                        slots.get(s2_slot),
                        slots.get(j_slot),
                    ) {
                        (
                            Some(Value::Str(s1)),
                            Some(&Value::Int(iv)),
                            Some(Value::Str(s2)),
                            Some(&Value::Int(jv)),
                        ) => {
                            if let (Some(idx1), Some(idx2)) =
                                (iv.checked_add(off1), jv.checked_add(off2))
                            {
                                match (s1.char_code_at(idx1), s2.char_code_at(idx2)) {
                                    (Ok(c1), Ok(c2)) => {
                                        Some(if is_ne { c1 != c2 } else { c1 == c2 })
                                    }
                                    _ => None,
                                }
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    let Some(cond) = cond_opt else {
                        fallback!();
                    };
                    if has_jump {
                        if cond == is_jtrue {
                            jump_to!(inst.d as usize);
                        } else {
                            pc_u += 1;
                        }
                    } else {
                        self.reg_stack.push(Value::Bool(cond));
                        pc_u += 1;
                    }
                }
                DecodedOp::ReturnFalse
                | DecodedOp::ReturnTrue
                | DecodedOp::ReturnLocal
                | DecodedOp::Return => {
                    if self
                        .handlers
                        .last()
                        .is_some_and(|h| h.frame_depth == self.frames.len())
                        || !self.frames[nf].guards.is_empty()
                        || self.frames[nf].ctor_result.is_some()
                        || !self.frames[nf].forin_gens.is_empty()
                    {
                        fallback!();
                    }
                    let ret_val = match inst.op {
                        DecodedOp::ReturnFalse => Value::Bool(false),
                        DecodedOp::ReturnTrue => Value::Bool(true),
                        DecodedOp::ReturnLocal => {
                            flush_if!(inst.a as usize);
                            let Some(v) = self.reg_stack.get(fb + (inst.a as usize)).cloned()
                            else {
                                fallback!();
                            };
                            v
                        }
                        _ => {
                            let Some(v) =
                                (self.reg_stack.len() > fb).then(|| self.reg_stack.pop().unwrap())
                            else {
                                fallback!();
                            };
                            v
                        }
                    };
                    if self.pending_str.as_ref().is_some_and(|&(f, _, _)| f == nf) {
                        self.pending_str = None;
                    }
                    if let Some(mut popped) = self.pop_frame() {
                        if popped.func.upvalues.is_empty()
                            && popped.func.own_upvalues == 0
                            && popped.captured.is_empty()
                            && popped.own_cells.is_empty()
                            && popped.guards.is_empty()
                            && popped.ctor_result.is_none()
                            && popped.forin_gens.is_empty()
                        {
                            popped.slot_base = 0;
                            popped.slot_len = 0;
                            popped.ret_stack_top = 0;
                            popped.ip = 0;
                            popped.inst_ip = 0;
                            popped.ret_pc = u32::MAX;
                            popped.decoded = None;
                            if self.frame_pool.len() < 64 {
                                self.frame_pool.push((popped, cur_dec));
                            }
                        }
                    }
                    self.depth = self.depth.saturating_sub(1);
                    if self.frames.len() == self.stop {
                        self.frame_pool.clear();
                        return Some(ret_val);
                    }
                    let caller_nf = self.frames.len() - 1;
                    self.reg_stack.push(ret_val);
                    if !self.frames[caller_nf].captured.is_empty() {
                        self.frames[caller_nf].ret_pc = u32::MAX;
                        return None;
                    }
                    let caller_ip = self.frames[caller_nf].ip;
                    let fast_ret_pc = self.frames[caller_nf].ret_pc;
                    self.frames[caller_nf].ret_pc = u32::MAX;
                    let caller_dec = match self.frames[caller_nf].decoded.take() {
                        Some(d) => d,
                        None => self.decoded_for_frame(caller_nf)?,
                    };
                    let ret_pc = if fast_ret_pc != u32::MAX
                        && caller_dec
                            .insts
                            .get(fast_ret_pc as usize)
                            .is_some_and(|i| i.orig_ip as usize == caller_ip)
                    {
                        fast_ret_pc
                    } else {
                        let pc = caller_dec
                            .ip_to_pc
                            .get(caller_ip)
                            .copied()
                            .unwrap_or(u32::MAX);
                        if pc == u32::MAX {
                            return None;
                        }
                        pc
                    };
                    nf = caller_nf;
                    fb = self.frames[nf].slot_base;
                    cur_dec = caller_dec;
                    pc_u = ret_pc as usize;
                }
                DecodedOp::GetLocal => {
                    flush_if!(inst.a as usize);
                    let Some(v) = self.reg_stack.get(fb + (inst.a as usize)).cloned() else {
                        fallback!();
                    };
                    self.reg_stack.push(v);
                    pc_u += 1;
                }
                DecodedOp::SetLocal => {
                    let dst = inst.a as usize;
                    if self
                        .pending_str
                        .as_ref()
                        .is_some_and(|&(f, ps, _)| f == nf && ps == dst)
                    {
                        self.pending_str = None;
                    }
                    let slots = &mut self.reg_stack[fb..];
                    let Some(v) = slots.last().cloned() else {
                        fallback!();
                    };
                    if dst >= slots.len() {
                        fallback!();
                    }
                    slots[dst] = v;
                    pc_u += 1;
                }
                DecodedOp::SetLocalPop => {
                    let dst = inst.a as usize;
                    if self
                        .pending_str
                        .as_ref()
                        .is_some_and(|&(f, ps, _)| f == nf && ps == dst)
                    {
                        self.pending_str = None;
                    }
                    let slots = &mut self.reg_stack[fb..];
                    if dst + 1 >= slots.len() {
                        fallback!();
                    }
                    let v = self.reg_stack.pop().unwrap();
                    self.reg_stack[fb + dst] = v;
                    pc_u += 1;
                }
                DecodedOp::Const => {
                    let v = self.const_at(nf, inst.a as usize);
                    self.reg_stack.push(v);
                    pc_u += 1;
                }
                DecodedOp::IntConst => {
                    let n = cur_dec.int_consts[inst.a as usize];
                    self.reg_stack.push(Value::Int(n));
                    pc_u += 1;
                }
                DecodedOp::ConstSetLocal => {
                    let dst = inst.a as usize;
                    if self
                        .pending_str
                        .as_ref()
                        .is_some_and(|&(f, ps, _)| f == nf && ps == dst)
                    {
                        self.pending_str = None;
                    }
                    if dst >= (self.reg_stack.len() - fb) {
                        fallback!();
                    }
                    let v = if inst.ext != u16::MAX {
                        Value::Int(cur_dec.int_consts[inst.ext as usize])
                    } else {
                        self.const_at(nf, inst.b as usize)
                    };
                    self.reg_stack[fb + dst] = v;
                    pc_u += 1;
                }
                DecodedOp::Jump | DecodedOp::Loop => {
                    jump_to!(inst.d as usize);
                }
                DecodedOp::JumpIfFalse => {
                    let Some(v) =
                        (self.reg_stack.len() > fb).then(|| self.reg_stack.pop().unwrap())
                    else {
                        fallback!();
                    };
                    if !truthy(&v) {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::JumpIfTrue => {
                    let Some(v) =
                        (self.reg_stack.len() > fb).then(|| self.reg_stack.pop().unwrap())
                    else {
                        fallback!();
                    };
                    if truthy(&v) {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::Add
                | DecodedOp::Sub
                | DecodedOp::Mul
                | DecodedOp::Div
                | DecodedOp::Mod => {
                    let slots = &mut self.reg_stack[fb..];
                    let len = slots.len();
                    if len < 2 {
                        fallback!();
                    }
                    let bk = match inst.op {
                        DecodedOp::Add => BinKind::Add,
                        DecodedOp::Sub => BinKind::Sub,
                        DecodedOp::Mul => BinKind::Mul,
                        DecodedOp::Div => BinKind::Div,
                        _ => BinKind::Mod,
                    };
                    match (&slots[len - 2], &slots[len - 1]) {
                        (Value::Int(a), Value::Int(b)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_INT);
                            let Some(res) = bk.eval_i64(*a, *b) else {
                                fallback!();
                            };
                            set_int_slot!(slots, len - 2, res);
                            self.reg_stack.pop();
                            pc_u += 1;
                        }
                        (Value::Float(a), Value::Float(b)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_FLOAT);
                            let res = bk.eval_f64(*a, *b);
                            slots[len - 2] = Value::Float(res);
                            self.reg_stack.pop();
                            pc_u += 1;
                        }
                        (Value::Int(a), Value::Float(b)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_FLOAT);
                            let res = bk.eval_f64(*a as f64, *b);
                            slots[len - 2] = Value::Float(res);
                            self.reg_stack.pop();
                            pc_u += 1;
                        }
                        (Value::Float(a), Value::Int(b)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_FLOAT);
                            let res = bk.eval_f64(*a, *b as f64);
                            slots[len - 2] = Value::Float(res);
                            self.reg_stack.pop();
                            pc_u += 1;
                        }
                        (Value::Str(a), Value::Str(b)) if bk == BinKind::Add => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_STR);
                            let Ok(joined) =
                                crate::budget::concat_strings_checked(a.as_ref(), b.as_ref())
                            else {
                                fallback!();
                            };
                            slots[len - 2] = Value::Str(joined.into());
                            self.reg_stack.pop();
                            pc_u += 1;
                        }
                        _ => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_OTHER);
                            fallback!();
                        }
                    }
                }
                DecodedOp::Equal
                | DecodedOp::NotEqual
                | DecodedOp::Less
                | DecodedOp::LessEq
                | DecodedOp::Greater
                | DecodedOp::GreaterEq => {
                    let slots = &mut self.reg_stack[fb..];
                    let len = slots.len();
                    if len < 2 {
                        fallback!();
                    }
                    let cmp = match inst.op {
                        DecodedOp::Equal => CmpKind::Eq,
                        DecodedOp::NotEqual => CmpKind::Ne,
                        DecodedOp::Less => CmpKind::Lt,
                        DecodedOp::LessEq => CmpKind::Le,
                        DecodedOp::Greater => CmpKind::Gt,
                        _ => CmpKind::Ge,
                    };
                    match (&slots[len - 2], &slots[len - 1]) {
                        (Value::Int(a), Value::Int(b)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_INT);
                            let cond = cmp.eval_i64(*a, *b);
                            slots[len - 2] = Value::Bool(cond);
                            self.reg_stack.pop();
                            pc_u += 1;
                        }
                        (Value::Float(a), Value::Float(b)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_FLOAT);
                            let cond = match cmp {
                                CmpKind::Eq => *a == *b,
                                CmpKind::Ne => *a != *b,
                                _ => match a.partial_cmp(b) {
                                    Some(o) => match cmp {
                                        CmpKind::Lt => o.is_lt(),
                                        CmpKind::Le => o.is_le(),
                                        CmpKind::Gt => o.is_gt(),
                                        _ => o.is_ge(),
                                    },
                                    None => false,
                                },
                            };
                            slots[len - 2] = Value::Bool(cond);
                            self.reg_stack.pop();
                            pc_u += 1;
                        }
                        (Value::Int(a), Value::Float(b)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_FLOAT);
                            // VM-05: exact mixed comparison (never round the
                            // integer through f64) and exact equality, matching
                            // values_equal and the generic path.
                            let cond = match cmp {
                                CmpKind::Eq => {
                                    crate::value::values_equal(&Value::Int(*a), &Value::Float(*b))
                                }
                                CmpKind::Ne => {
                                    !crate::value::values_equal(&Value::Int(*a), &Value::Float(*b))
                                }
                                _ => match crate::value::cmp_int_float(*a, *b) {
                                    Some(o) => match cmp {
                                        CmpKind::Lt => o.is_lt(),
                                        CmpKind::Le => o.is_le(),
                                        CmpKind::Gt => o.is_gt(),
                                        _ => o.is_ge(),
                                    },
                                    None => false,
                                },
                            };
                            slots[len - 2] = Value::Bool(cond);
                            self.reg_stack.pop();
                            pc_u += 1;
                        }
                        (Value::Float(a), Value::Int(b)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_FLOAT);
                            let cond = match cmp {
                                CmpKind::Eq => {
                                    crate::value::values_equal(&Value::Float(*a), &Value::Int(*b))
                                }
                                CmpKind::Ne => {
                                    !crate::value::values_equal(&Value::Float(*a), &Value::Int(*b))
                                }
                                _ => match crate::value::cmp_int_float(*b, *a).map(|o| o.reverse())
                                {
                                    Some(o) => match cmp {
                                        CmpKind::Lt => o.is_lt(),
                                        CmpKind::Le => o.is_le(),
                                        CmpKind::Gt => o.is_gt(),
                                        _ => o.is_ge(),
                                    },
                                    None => false,
                                },
                            };
                            slots[len - 2] = Value::Bool(cond);
                            self.reg_stack.pop();
                            pc_u += 1;
                        }
                        (Value::Str(a), Value::Str(b)) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_STR);
                            let cond = match cmp {
                                CmpKind::Eq => a == b,
                                CmpKind::Ne => a != b,
                                CmpKind::Lt => a.as_str() < b.as_str(),
                                CmpKind::Le => a.as_str() <= b.as_str(),
                                CmpKind::Gt => a.as_str() > b.as_str(),
                                CmpKind::Ge => a.as_str() >= b.as_str(),
                            };
                            slots[len - 2] = Value::Bool(cond);
                            self.reg_stack.pop();
                            pc_u += 1;
                        }
                        (Value::Bool(a), Value::Bool(b))
                            if matches!(cmp, CmpKind::Eq | CmpKind::Ne) =>
                        {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_BOOL);
                            let cond = if cmp == CmpKind::Eq { a == b } else { a != b };
                            slots[len - 2] = Value::Bool(cond);
                            self.reg_stack.pop();
                            pc_u += 1;
                        }
                        (Value::Null, Value::Null) if matches!(cmp, CmpKind::Eq | CmpKind::Ne) => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_OTHER);
                            slots[len - 2] = Value::Bool(cmp == CmpKind::Eq);
                            self.reg_stack.pop();
                            pc_u += 1;
                        }
                        (l, r)
                            if matches!(cmp, CmpKind::Eq | CmpKind::Ne)
                                && !matches!(
                                    l,
                                    Value::Map(_)
                                        | Value::Instance(_)
                                        | Value::VInstance(_)
                                        | Value::CInstance(_)
                                )
                                && !matches!(
                                    r,
                                    Value::Map(_)
                                        | Value::Instance(_)
                                        | Value::VInstance(_)
                                        | Value::CInstance(_)
                                ) =>
                        {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_OTHER);
                            let eq = values_equal(l, r);
                            let cond = if cmp == CmpKind::Eq { eq } else { !eq };
                            slots[len - 2] = Value::Bool(cond);
                            self.reg_stack.pop();
                            pc_u += 1;
                        }
                        _ => {
                            cur_dec.feedback.record_type(inst.c, decode::FB_TYPE_OTHER);
                            fallback!();
                        }
                    }
                }
                DecodedOp::True => {
                    self.reg_stack.push(Value::Bool(true));
                    pc_u += 1;
                }
                DecodedOp::False => {
                    self.reg_stack.push(Value::Bool(false));
                    pc_u += 1;
                }
                DecodedOp::Null => {
                    self.reg_stack.push(Value::Null);
                    pc_u += 1;
                }
                DecodedOp::Not => {
                    let Some(v) =
                        (self.reg_stack.len() > fb).then(|| self.reg_stack.pop().unwrap())
                    else {
                        fallback!();
                    };
                    self.reg_stack.push(Value::Bool(!truthy(&v)));
                    pc_u += 1;
                }
                DecodedOp::Neg => {
                    let slots = &mut self.reg_stack[fb..];
                    match slots.last_mut() {
                        Some(Value::Int(i)) => {
                            let Some(neg) = i.checked_neg() else {
                                fallback!();
                            };
                            *i = neg;
                            pc_u += 1;
                        }
                        Some(Value::Float(f)) => {
                            *f = -*f;
                            pc_u += 1;
                        }
                        _ => fallback!(),
                    }
                }
                DecodedOp::Dup => {
                    let slots = &mut self.reg_stack[fb..];
                    let Some(v) = slots.last().cloned() else {
                        fallback!();
                    };
                    self.reg_stack.push(v);
                    pc_u += 1;
                }
                DecodedOp::Dup2 => {
                    let slots = &mut self.reg_stack[fb..];
                    let slen = slots.len();
                    if slen < 2 {
                        fallback!();
                    }
                    let a = slots[slen - 2].clone();
                    let b = slots[slen - 1].clone();
                    self.reg_stack.push(a);
                    self.reg_stack.push(b);
                    pc_u += 1;
                }
                DecodedOp::Rotate => {
                    let depth = inst.aux as usize;
                    let slen = self.reg_stack.len() - fb;
                    if depth < 2 || slen < depth {
                        fallback!();
                    }
                    self.reg_stack[fb + slen - depth..fb + slen].rotate_left(1);
                    pc_u += 1;
                }
                DecodedOp::Pop => {
                    if (self.reg_stack.len() > fb)
                        .then(|| self.reg_stack.pop().unwrap())
                        .is_none()
                    {
                        fallback!();
                    }
                    self.close_dropped_forin_gens(nf);
                    pc_u += 1;
                }
                DecodedOp::NoneVal => {
                    self.reg_stack.push(Value::Option(None));
                    pc_u += 1;
                }
                DecodedOp::Truthy => {
                    let Some(v) =
                        (self.reg_stack.len() > fb).then(|| self.reg_stack.pop().unwrap())
                    else {
                        fallback!();
                    };
                    self.reg_stack.push(Value::Bool(truthy(&v)));
                    pc_u += 1;
                }
                DecodedOp::GetUpvalue => {
                    let idx = inst.a as usize;
                    let Some(cell) = self.frames[nf].func.upvalues.get(idx) else {
                        fallback!();
                    };
                    let val = crate::value::with_ref(cell, |v| v.clone());
                    self.reg_stack.push(val);
                    pc_u += 1;
                }
                DecodedOp::SetUpvalue => {
                    let idx = inst.a as usize;
                    let Some(val) = (self.reg_stack.len() > fb)
                        .then(|| self.reg_stack.last().unwrap())
                        .cloned()
                    else {
                        fallback!();
                    };
                    let Some(cell) = self.frames[nf].func.upvalues.get(idx) else {
                        fallback!();
                    };
                    UPVALUE_MUTATED.store(true, std::sync::atomic::Ordering::Relaxed);
                    cell.with_mut(|slot| *slot = val);
                    pc_u += 1;
                }
                DecodedOp::SetGlobal => {
                    let Some(Value::Str(name)) =
                        self.frames[nf].func.chunk.constants.get(inst.a as usize)
                    else {
                        fallback!();
                    };
                    let name = name.clone();
                    let Some(val) = (self.reg_stack.len() > fb)
                        .then(|| self.reg_stack.last().unwrap())
                        .cloned()
                    else {
                        fallback!();
                    };
                    if self.global_consts.lock().unwrap().contains(name.as_ref()) {
                        fallback!();
                    }
                    bump_global_gen();
                    let mut g = crate::value::lock_ref(&self.frames[nf].globals);
                    match g.get_mut(name.as_ref()) {
                        Some(slot) => *slot = val,
                        None => {
                            g.insert(name.to_string(), val);
                        }
                    }
                    pc_u += 1;
                }
                DecodedOp::FieldGetLocal => {
                    let obj_slot = inst.a as usize;
                    let name_idx = inst.b as usize;
                    let pic_idx = inst.c as usize;
                    flush_if!(obj_slot);
                    let val_opt = match self.reg_stack.get(fb + (obj_slot)) {
                        Some(Value::VInstance(inst_ref)) => inst_ref.with_ref(|ib| {
                            if let Some(pic) = cur_dec.feedback.field_pics.get(pic_idx) {
                                if let Some(slot) = pic.lookup(ib.class.id) {
                                    return Some(ib.slots[slot].clone());
                                }
                            }
                            let Value::Str(name) =
                                self.frames[nf].func.chunk.constants.get(name_idx)?
                            else {
                                return None;
                            };
                            let &slot = ib.class.slot_index.get(name.as_ref())?;
                            if let Some(pic) = cur_dec.feedback.field_pics.get(pic_idx) {
                                pic.record(ib.class.id, slot);
                            }
                            Some(ib.slots[slot].clone())
                        }),
                        Some(Value::Map(m)) => {
                            let Some(Value::Str(name)) =
                                self.frames[nf].func.chunk.constants.get(name_idx)
                            else {
                                fallback!();
                            };
                            let name_ref = name.as_ref();
                            m.with_ref(|g| g.get_str(name_ref).cloned())
                        }
                        _ => None,
                    };
                    let Some(val) = val_opt else {
                        fallback!();
                    };
                    self.reg_stack.push(val);
                    pc_u += 1;
                }
                DecodedOp::FieldGet | DecodedOp::FieldGetSoft => {
                    let soft = inst.op == DecodedOp::FieldGetSoft;
                    let name_idx = inst.a as usize;
                    let pic_idx = inst.b as usize;
                    let val_opt =
                        match (self.reg_stack.len() > fb).then(|| self.reg_stack.last().unwrap()) {
                            Some(Value::VInstance(inst_ref)) => inst_ref.with_ref(|ib| {
                                if let Some(pic) = cur_dec.feedback.field_pics.get(pic_idx) {
                                    if let Some(slot) = pic.lookup(ib.class.id) {
                                        return Some(ib.slots[slot].clone());
                                    }
                                }
                                let Value::Str(name) =
                                    self.frames[nf].func.chunk.constants.get(name_idx)?
                                else {
                                    return None;
                                };
                                let &slot = ib.class.slot_index.get(name.as_ref())?;
                                if let Some(pic) = cur_dec.feedback.field_pics.get(pic_idx) {
                                    pic.record(ib.class.id, slot);
                                }
                                Some(ib.slots[slot].clone())
                            }),
                            Some(Value::Map(m)) => {
                                let Some(Value::Str(name)) =
                                    self.frames[nf].func.chunk.constants.get(name_idx)
                                else {
                                    fallback!();
                                };
                                let name_ref = name.as_ref();
                                match m.with_ref(|g| g.get_str(name_ref).cloned()) {
                                    Some(v) => Some(v),
                                    None if soft => Some(Value::Null),
                                    None => None,
                                }
                            }
                            Some(Value::Null) if soft => Some(Value::Null),
                            _ => None,
                        };
                    let Some(val) = val_opt else {
                        fallback!();
                    };
                    *self.reg_stack.last_mut().unwrap() = val;
                    pc_u += 1;
                }
                DecodedOp::FieldSet | DecodedOp::FieldSetPop => {
                    let keep_val = inst.op == DecodedOp::FieldSet;
                    let name_idx = inst.a as usize;
                    let pic_idx = inst.b as usize;
                    let slots = &mut self.reg_stack[fb..];
                    let slen = slots.len();
                    if slen < 2 {
                        fallback!();
                    }
                    let slot_opt = match &self.reg_stack[fb..][slen - 2] {
                        Value::VInstance(inst_ref) => inst_ref.with_ref(|ib| {
                            if let Some(pic) = cur_dec.feedback.field_pics.get(pic_idx) {
                                if let Some(slot) = pic.lookup(ib.class.id) {
                                    return Some(slot);
                                }
                            }
                            let Value::Str(name) =
                                self.frames[nf].func.chunk.constants.get(name_idx)?
                            else {
                                return None;
                            };
                            let &slot = ib.class.slot_index.get(name.as_ref())?;
                            if let Some(pic) = cur_dec.feedback.field_pics.get(pic_idx) {
                                pic.record(ib.class.id, slot);
                            }
                            Some(slot)
                        }),
                        _ => None,
                    };
                    let Some(field_slot) = slot_opt else {
                        fallback!();
                    };
                    let val = (self.reg_stack.len() > fb)
                        .then(|| self.reg_stack.pop().unwrap())
                        .unwrap();
                    if !crate::value::collections::seq::is_non_recursive_scalar(&val) {
                        crate::value::collections::seq::track_if_untracked(&val);
                    }
                    if keep_val {
                        if let Value::VInstance(ref inst_ref) = self.reg_stack[fb + slen - 2] {
                            inst_ref.with_mut(|ib| {
                                ib.slots[field_slot] = val.clone();
                            });
                        }
                        self.reg_stack[fb + slen - 2] = val;
                    } else {
                        if let Value::VInstance(ref inst_ref) = self.reg_stack[fb + slen - 2] {
                            inst_ref.with_mut(|ib| {
                                ib.slots[field_slot] = val;
                            });
                        }
                        (self.reg_stack.len() > fb).then(|| self.reg_stack.pop().unwrap());
                    }
                    pc_u += 1;
                }
                DecodedOp::FieldSetLocalPop => {
                    let obj_slot = inst.a as usize;
                    let name_idx = inst.b as usize;
                    let pic_idx = inst.c as usize;
                    flush_if!(obj_slot);
                    let slen = self.reg_stack.len() - fb;
                    if slen == 0 || obj_slot >= slen - 1 {
                        fallback!();
                    }
                    let slot_opt = match &self.reg_stack[fb..][obj_slot] {
                        Value::VInstance(inst_ref) => inst_ref.with_ref(|ib| {
                            if let Some(pic) = cur_dec.feedback.field_pics.get(pic_idx) {
                                if let Some(slot) = pic.lookup(ib.class.id) {
                                    return Some(slot);
                                }
                            }
                            let Value::Str(name) =
                                self.frames[nf].func.chunk.constants.get(name_idx)?
                            else {
                                return None;
                            };
                            let &slot = ib.class.slot_index.get(name.as_ref())?;
                            if let Some(pic) = cur_dec.feedback.field_pics.get(pic_idx) {
                                pic.record(ib.class.id, slot);
                            }
                            Some(slot)
                        }),
                        _ => None,
                    };
                    let Some(field_slot) = slot_opt else {
                        fallback!();
                    };
                    let val = (self.reg_stack.len() > fb)
                        .then(|| self.reg_stack.pop().unwrap())
                        .unwrap();
                    if !crate::value::collections::seq::is_non_recursive_scalar(&val) {
                        crate::value::collections::seq::track_if_untracked(&val);
                    }
                    if let Value::VInstance(ref inst_ref) = self.reg_stack[fb + obj_slot] {
                        inst_ref.with_mut(|ib| {
                            ib.slots[field_slot] = val;
                        });
                    }
                    pc_u += 1;
                }
                DecodedOp::FieldAugLocalPop => {
                    let obj_slot = inst.a as usize;
                    let name_idx = inst.b as usize;
                    let pic_idx = inst.c as usize;
                    let bk = decode::BinKind::from_u8(inst.aux);
                    flush_if!(obj_slot);
                    let slen = self.reg_stack.len() - fb;
                    if slen == 0 || obj_slot >= slen - 1 {
                        fallback!();
                    }
                    let Value::Int(rhs) = self.reg_stack[fb + slen - 1] else {
                        fallback!();
                    };
                    let ok = match &self.reg_stack[fb..][obj_slot] {
                        Value::VInstance(inst_ref) => inst_ref.with_mut(|ib| {
                            let field_slot = if let Some(pic) =
                                cur_dec.feedback.field_pics.get(pic_idx)
                            {
                                if let Some(slot) = pic.lookup(ib.class.id) {
                                    slot
                                } else {
                                    let Some(Value::Str(name)) =
                                        self.frames[nf].func.chunk.constants.get(name_idx)
                                    else {
                                        return false;
                                    };
                                    let Some(&slot) = ib.class.slot_index.get(name.as_ref()) else {
                                        return false;
                                    };
                                    pic.record(ib.class.id, slot);
                                    slot
                                }
                            } else {
                                let Some(Value::Str(name)) =
                                    self.frames[nf].func.chunk.constants.get(name_idx)
                                else {
                                    return false;
                                };
                                let Some(&slot) = ib.class.slot_index.get(name.as_ref()) else {
                                    return false;
                                };
                                slot
                            };
                            let Value::Int(lhs) = ib.slots[field_slot] else {
                                return false;
                            };
                            let res = match bk {
                                decode::BinKind::Add => lhs.checked_add(rhs),
                                decode::BinKind::Sub => lhs.checked_sub(rhs),
                                decode::BinKind::Mul => lhs.checked_mul(rhs),
                                decode::BinKind::Div => {
                                    if rhs == 0 {
                                        None
                                    } else {
                                        lhs.checked_div(rhs)
                                    }
                                }
                                decode::BinKind::Mod => {
                                    if rhs == 0 {
                                        None
                                    } else {
                                        lhs.checked_rem(rhs)
                                    }
                                }
                            };
                            if let Some(v) = res {
                                ib.slots[field_slot] = Value::Int(v);
                                true
                            } else {
                                false
                            }
                        }),
                        _ => false,
                    };
                    if !ok {
                        fallback!();
                    }
                    (self.reg_stack.len() > fb).then(|| self.reg_stack.pop().unwrap());
                    pc_u += 1;
                }
                DecodedOp::InvokeLocal0 | DecodedOp::InvokeLocal1 => {
                    let is_arg1 = inst.op == DecodedOp::InvokeLocal1;
                    let obj_slot = inst.a as usize;
                    let name_idx = inst.b as usize;
                    let arg1_slot = inst.d as usize;
                    flush_if!(obj_slot);
                    if is_arg1 {
                        flush_if!(arg1_slot);
                        if arg1_slot >= (self.reg_stack.len() - fb) {
                            fallback!();
                        }
                    }
                    match self.reg_stack.get(fb + (obj_slot)) {
                        Some(Value::VInstance(inst_ref)) => {
                            let class_id = inst_ref.with_ref(|ib| ib.class.id);
                            let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
                            if self.invoke_pics.is_empty() {
                                let cap = if self.is_child_vm {
                                    CHILD_INVOKE_PIC_SLOTS
                                } else {
                                    INVOKE_PIC_SLOTS
                                };
                                self.invoke_pics = vec![InvokePicSlot::default(); cap];
                            }
                            let pic_slot_idx = ((chunk_ptr >> 4) ^ (inst.orig_ip as usize))
                                & (self.invoke_pics.len() - 1);
                            let pic_hit = {
                                let pslot = &self.invoke_pics[pic_slot_idx];
                                if pslot.chunk_ptr == chunk_ptr && pslot.orig_ip == inst.orig_ip {
                                    let mut found = None;
                                    for i in 0..pslot.len as usize {
                                        if let Some(ref e) = pslot.entries[i] {
                                            if e.class_id == class_id {
                                                found = Some(i);
                                                break;
                                            }
                                        }
                                    }
                                    found
                                } else {
                                    None
                                }
                            };
                            let entry_idx = match pic_hit {
                                Some(idx) => idx,
                                None => {
                                    let Some(Value::Str(name)) =
                                        self.frames[nf].func.chunk.constants.get(name_idx)
                                    else {
                                        fallback!();
                                    };
                                    let name = name.clone();
                                    let class = inst_ref.with_ref(|ib| ib.class.clone());
                                    let Some((_, fd)) = class.flat_methods.get(name.as_ref())
                                    else {
                                        fallback!();
                                    };
                                    let fd = fd.clone();
                                    let decoded = fd
                                        .chunk
                                        .decoded
                                        .get_or_init(|| decode::DecodedChunk::compile(&fd.chunk))
                                        .clone();
                                    let pslot = &mut self.invoke_pics[pic_slot_idx];
                                    if pslot.chunk_ptr != chunk_ptr || pslot.orig_ip != inst.orig_ip
                                    {
                                        pslot.chunk_ptr = chunk_ptr;
                                        pslot.orig_ip = inst.orig_ip;
                                        pslot.len = 0;
                                        pslot.entries = Default::default();
                                    }
                                    let pos = (pslot.len as usize).min(decode::PIC_MAX_ENTRIES - 1);
                                    pslot.entries[pos] = Some(InvokePicEntry {
                                        class_id,
                                        class,
                                        method_name: name,
                                        func: fd,
                                        decoded,
                                    });
                                    if (pslot.len as usize) < decode::PIC_MAX_ENTRIES {
                                        pslot.len += 1;
                                    }
                                    pos
                                }
                            };
                            let entry = self.invoke_pics[pic_slot_idx].entries[entry_idx]
                                .as_ref()
                                .unwrap();
                            let fd = &entry.func;
                            let expected_arity = if is_arg1 { 2 } else { 1 };
                            if fd.arity != expected_arity
                                || fd.min_arity != expected_arity
                                || fd.own_upvalues != 0
                                || self.depth >= self.max_depth
                            {
                                fallback!();
                            }
                            let Some(callee_dec) = entry.decoded.as_ref() else {
                                fallback!();
                            };
                            *cancel_poll = cancel_poll.saturating_add(1);
                            if *cancel_poll >= poll_limit {
                                fallback!();
                            }
                            callee_dec
                                .feedback
                                .bump_call_capped(self.jit_config.threshold_calls.max(1024));
                            let arg1_val = if is_arg1 {
                                Some(self.reg_stack[fb + arg1_slot].clone())
                            } else {
                                None
                            };
                            // General zero-frame leaf method path (`VM-3` + `PERF-JIT1`):
                            // works for 0- or 1-arg leaf methods without cloning `self` Arc.
                            if callee_dec.is_method_leaf && fd.upvalues.is_empty() {
                                let mut local_poll = *cancel_poll;
                                if let Some(ret_val) = Self::exec_leaf_method_n(
                                    callee_dec,
                                    &fd.chunk.constants,
                                    inst_ref,
                                    arg1_val.clone(),
                                    &mut self.leaf_slots,
                                    &mut local_poll,
                                    poll_limit,
                                ) {
                                    *cancel_poll = local_poll;
                                    self.reg_stack.push(ret_val);
                                    pc_u += 1;
                                    continue;
                                }
                                if local_poll >= poll_limit {
                                    *cancel_poll = poll_limit;
                                    fallback!();
                                }
                            }
                            let recv_val = Value::VInstance(inst_ref.clone());
                            let ret_ip = inst.orig_ip as usize + inst.ext as usize;
                            let expected_globals = fd.globals.as_ref().unwrap_or(&self.globals);
                            let rec_hit = if fd.upvalues.is_empty()
                                && self.frame_pool.last().is_some_and(|(rec, _)| {
                                    Arc::ptr_eq(&rec.func, fd)
                                        && Arc::ptr_eq(&rec.globals, expected_globals)
                                }) {
                                self.frame_pool.pop()
                            } else {
                                None
                            };
                            if let Some((mut rec, rec_dec)) = rec_hit {
                                let label_matches = matches!(
                                    &rec.label,
                                    FrameLabel::Method { class: c, .. } if c.id == entry.class_id
                                );
                                if !label_matches {
                                    rec.label = FrameLabel::Method {
                                        class: entry.class.clone(),
                                        method: entry.method_name.clone(),
                                    };
                                }
                                let callee_base = self.reg_stack.len();
                                self.frames[nf].slot_len = callee_base - fb;
                                self.reg_stack.push(recv_val);
                                let mut sl = 1;
                                if let Some(a1) = arg1_val {
                                    self.reg_stack.push(a1);
                                    sl = 2;
                                }
                                self.frames[nf].ip = ret_ip;
                                self.frames[nf].inst_ip = inst.orig_ip as usize;
                                self.frames[nf].ret_pc = (pc_u + 1) as u32;
                                self.frames[nf].decoded = Some(cur_dec);
                                rec.slot_base = callee_base;
                                rec.slot_len = sl;
                                rec.ret_stack_top = callee_base;
                                self.depth += 1;
                                self.frames.push(rec);
                                nf = self.frames.len() - 1;
                                fb = callee_base;
                                cur_dec = rec_dec;
                                pc_u = 0;
                            } else {
                                let callee_dec_c = Arc::clone(callee_dec);
                                let fd_c = Arc::clone(fd);
                                let frame_globals = Arc::clone(expected_globals);
                                let label = FrameLabel::Method {
                                    class: entry.class.clone(),
                                    method: entry.method_name.clone(),
                                };
                                let callee_base = self.reg_stack.len();
                                self.frames[nf].slot_len = callee_base - fb;
                                self.reg_stack.push(recv_val);
                                let mut sl = 1;
                                if let Some(a1) = arg1_val {
                                    self.reg_stack.push(a1);
                                    sl = 2;
                                }
                                self.frames[nf].ip = ret_ip;
                                self.frames[nf].inst_ip = inst.orig_ip as usize;
                                self.frames[nf].ret_pc = (pc_u + 1) as u32;
                                self.frames[nf].decoded = Some(cur_dec);
                                self.depth += 1;
                                self.frames.push(CallFrame {
                                    func: fd_c,
                                    globals: frame_globals,
                                    label,
                                    ip: 0,
                                    inst_ip: 0,
                                    ret_pc: u32::MAX,
                                    decoded: None,
                                    slot_base: callee_base,
                                    slot_len: sl,
                                    ret_stack_top: callee_base,
                                    captured: Vec::new(),
                                    own_cells: Vec::new(),
                                    guards: Vec::new(),
                                    ctor_result: None,
                                    forin_gens: Vec::new(),
                                });
                                nf = self.frames.len() - 1;
                                fb = callee_base;
                                cur_dec = callee_dec_c;
                                pc_u = 0;
                            }
                        }
                        Some(Value::List(d) | Value::VecDyn(d)) => {
                            let Some(Value::Str(name)) =
                                self.frames[nf].func.chunk.constants.get(name_idx)
                            else {
                                fallback!();
                            };
                            let mname = name.as_ref();
                            if !is_arg1 && mname == "len" {
                                let n = d.with_ref(|g| g.len() as i64);
                                self.reg_stack.push(Value::Int(n));
                                pc_u += 1;
                            } else if !is_arg1 && mname == "pop" {
                                let Some(v) = d.with_mut(|g| g.pop_item()) else {
                                    fallback!();
                                };
                                self.reg_stack.push(v);
                                pc_u += 1;
                            } else if is_arg1 && mname == "push" {
                                let d_arc = d.clone();
                                let val = self.reg_stack[fb + arg1_slot].clone();
                                let non_scalar =
                                    !crate::value::collections::seq::is_non_recursive_scalar(&val);
                                if non_scalar {
                                    crate::value::collections::seq::track_if_untracked(&val);
                                }
                                let mut need_track = false;
                                let push_res = d_arc.with_mut(|g| {
                                    let nt = non_scalar && g.needs_track_for(&val);
                                    g.try_push_item(val).map(|()| {
                                        if nt {
                                            need_track = true;
                                        }
                                    })
                                });
                                if let Err(msg) = push_res {
                                    self.frames[nf].ip = inst.orig_ip as usize;
                                    self.frames[nf].inst_ip = inst.orig_ip as usize;
                                    self.fail(msg);
                                    return None;
                                }
                                if need_track {
                                    crate::value::gc::track(d_arc);
                                }
                                self.reg_stack.push(Value::Null);
                                pc_u += 1;
                            } else {
                                fallback!();
                            }
                        }
                        Some(Value::Map(m)) => {
                            let Some(Value::Str(name)) =
                                self.frames[nf].func.chunk.constants.get(name_idx)
                            else {
                                fallback!();
                            };
                            let mname = name.as_ref();
                            if m.with_ref(|g| g.namespace || g.enum_variant) {
                                fallback!();
                            }
                            if !is_arg1 && mname == "len" {
                                let n = m.with_ref(|g| g.len() as i64);
                                self.reg_stack.push(Value::Int(n));
                                pc_u += 1;
                            } else if is_arg1 && mname == "get" {
                                let found = match &self.reg_stack[fb..][arg1_slot] {
                                    Value::Str(s) => m.with_ref(|g| g.get_str(s.as_ref()).cloned()),
                                    Value::Int(k) => m.with_ref(|g| g.get_int(*k).cloned()),
                                    other_k => {
                                        crate::value::as_map_key(other_k).ok().and_then(|mk| {
                                            m.with_ref(|g| {
                                                g.find(&mk).and_then(|i| g.get_value_at(i)).cloned()
                                            })
                                        })
                                    }
                                };
                                let Some(v) = found else {
                                    fallback!();
                                };
                                self.reg_stack.push(v);
                                pc_u += 1;
                            } else if is_arg1 && mname == "has" {
                                let has_opt = match &self.reg_stack[fb..][arg1_slot] {
                                    Value::Str(s) => {
                                        Some(m.with_ref(|g| g.find_str(s.as_ref()).is_some()))
                                    }
                                    Value::Int(k) => Some(m.with_ref(|g| g.find_int(*k).is_some())),
                                    other_k => crate::value::as_map_key(other_k)
                                        .ok()
                                        .map(|mk| m.with_ref(|g| g.find(&mk).is_some())),
                                };
                                let Some(b) = has_opt else {
                                    fallback!();
                                };
                                self.reg_stack.push(Value::Bool(b));
                                pc_u += 1;
                            } else {
                                fallback!();
                            }
                        }
                        _ => fallback!(),
                    }
                }
                DecodedOp::Invoke => {
                    let name_idx = inst.a as usize;
                    let argc = inst.aux as usize;
                    let slen = self.reg_stack.len() - fb;
                    if slen <= argc {
                        fallback!();
                    }
                    let recv_idx = slen - 1 - argc;
                    match &self.reg_stack[fb..][recv_idx] {
                        Value::VInstance(inst_ref) => {
                            let class_id = inst_ref.with_ref(|ib| ib.class.id);
                            let chunk_ptr = Arc::as_ptr(&self.frames[nf].func.chunk) as usize;
                            if self.invoke_pics.is_empty() {
                                let cap = if self.is_child_vm {
                                    CHILD_INVOKE_PIC_SLOTS
                                } else {
                                    INVOKE_PIC_SLOTS
                                };
                                self.invoke_pics = vec![InvokePicSlot::default(); cap];
                            }
                            let pic_slot_idx = ((chunk_ptr >> 4) ^ (inst.orig_ip as usize))
                                & (self.invoke_pics.len() - 1);
                            let pic_hit = {
                                let pslot = &self.invoke_pics[pic_slot_idx];
                                if pslot.chunk_ptr == chunk_ptr && pslot.orig_ip == inst.orig_ip {
                                    let mut found = None;
                                    for i in 0..pslot.len as usize {
                                        if let Some(ref e) = pslot.entries[i] {
                                            if e.class_id == class_id {
                                                found = Some(i);
                                                break;
                                            }
                                        }
                                    }
                                    found
                                } else {
                                    None
                                }
                            };
                            let entry_idx = match pic_hit {
                                Some(idx) => idx,
                                None => {
                                    let Some(Value::Str(name)) =
                                        self.frames[nf].func.chunk.constants.get(name_idx)
                                    else {
                                        fallback!();
                                    };
                                    let name = name.clone();
                                    let class = inst_ref.with_ref(|ib| ib.class.clone());
                                    let Some((_, fd)) = class.flat_methods.get(name.as_ref())
                                    else {
                                        fallback!();
                                    };
                                    let fd = fd.clone();
                                    let decoded = fd
                                        .chunk
                                        .decoded
                                        .get_or_init(|| decode::DecodedChunk::compile(&fd.chunk))
                                        .clone();
                                    let pslot = &mut self.invoke_pics[pic_slot_idx];
                                    if pslot.chunk_ptr != chunk_ptr || pslot.orig_ip != inst.orig_ip
                                    {
                                        pslot.chunk_ptr = chunk_ptr;
                                        pslot.orig_ip = inst.orig_ip;
                                        pslot.len = 0;
                                        pslot.entries = Default::default();
                                    }
                                    let pos = (pslot.len as usize).min(decode::PIC_MAX_ENTRIES - 1);
                                    pslot.entries[pos] = Some(InvokePicEntry {
                                        class_id,
                                        class,
                                        method_name: name,
                                        func: fd,
                                        decoded,
                                    });
                                    if (pslot.len as usize) < decode::PIC_MAX_ENTRIES {
                                        pslot.len += 1;
                                    }
                                    pos
                                }
                            };
                            let entry = self.invoke_pics[pic_slot_idx].entries[entry_idx]
                                .as_ref()
                                .unwrap();
                            let fd = &entry.func;
                            if fd.arity != argc + 1
                                || fd.min_arity != argc + 1
                                || fd.own_upvalues != 0
                                || self.depth >= self.max_depth
                            {
                                fallback!();
                            }
                            let Some(callee_dec) = entry.decoded.as_ref() else {
                                fallback!();
                            };
                            *cancel_poll = cancel_poll.saturating_add(1);
                            if *cancel_poll >= poll_limit {
                                fallback!();
                            }
                            callee_dec
                                .feedback
                                .bump_call_capped(self.jit_config.threshold_calls.max(1024));
                            let ret_ip = inst.orig_ip as usize + inst.ext as usize;
                            let expected_globals = fd.globals.as_ref().unwrap_or(&self.globals);
                            let rec_hit = if fd.upvalues.is_empty()
                                && self.frame_pool.last().is_some_and(|(rec, _)| {
                                    Arc::ptr_eq(&rec.func, fd)
                                        && Arc::ptr_eq(&rec.globals, expected_globals)
                                }) {
                                self.frame_pool.pop()
                            } else {
                                None
                            };
                            if let Some((mut rec, rec_dec)) = rec_hit {
                                let label_matches = matches!(
                                    &rec.label,
                                    FrameLabel::Method { class: c, .. } if c.id == entry.class_id
                                );
                                if !label_matches {
                                    rec.label = FrameLabel::Method {
                                        class: entry.class.clone(),
                                        method: entry.method_name.clone(),
                                    };
                                }
                                let callee_base = fb + recv_idx;
                                self.frames[nf].slot_len = recv_idx;
                                self.frames[nf].ip = ret_ip;
                                self.frames[nf].inst_ip = inst.orig_ip as usize;
                                self.frames[nf].ret_pc = (pc_u + 1) as u32;
                                self.frames[nf].decoded = Some(cur_dec);
                                rec.slot_base = callee_base;
                                rec.slot_len = argc + 1;
                                rec.ret_stack_top = callee_base;
                                self.depth += 1;
                                self.frames.push(rec);
                                nf = self.frames.len() - 1;
                                fb = callee_base;
                                cur_dec = rec_dec;
                                pc_u = 0;
                            } else {
                                let callee_dec_c = Arc::clone(callee_dec);
                                let fd_c = Arc::clone(fd);
                                let frame_globals = Arc::clone(expected_globals);
                                let label = FrameLabel::Method {
                                    class: entry.class.clone(),
                                    method: entry.method_name.clone(),
                                };
                                let callee_base = fb + recv_idx;
                                self.frames[nf].slot_len = recv_idx;
                                self.frames[nf].ip = ret_ip;
                                self.frames[nf].inst_ip = inst.orig_ip as usize;
                                self.frames[nf].ret_pc = (pc_u + 1) as u32;
                                self.frames[nf].decoded = Some(cur_dec);
                                self.depth += 1;
                                self.frames.push(CallFrame {
                                    func: fd_c,
                                    globals: frame_globals,
                                    label,
                                    ip: 0,
                                    inst_ip: 0,
                                    ret_pc: u32::MAX,
                                    decoded: None,
                                    slot_base: callee_base,
                                    slot_len: argc + 1,
                                    ret_stack_top: callee_base,
                                    captured: Vec::new(),
                                    own_cells: Vec::new(),
                                    guards: Vec::new(),
                                    ctor_result: None,
                                    forin_gens: Vec::new(),
                                });
                                nf = self.frames.len() - 1;
                                fb = callee_base;
                                cur_dec = callee_dec_c;
                                pc_u = 0;
                            }
                        }
                        Value::Map(m) => {
                            let Some(Value::Str(name)) =
                                self.frames[nf].func.chunk.constants.get(name_idx)
                            else {
                                fallback!();
                            };
                            let mname = name.as_ref();
                            let is_ns = m.with_ref(|g| g.namespace || g.enum_variant);
                            if is_ns {
                                fallback!();
                            }
                            if mname == "len" && argc == 0 {
                                let n = m.with_ref(|g| g.len() as i64);
                                self.reg_stack[fb + recv_idx] = Value::Int(n);
                                pc_u += 1;
                            } else if mname == "get" && argc == 1 {
                                let found = match &self.reg_stack[fb..][recv_idx + 1] {
                                    Value::Str(s) => m.with_ref(|g| g.get_str(s.as_ref()).cloned()),
                                    Value::Int(k) => m.with_ref(|g| g.get_int(*k).cloned()),
                                    other_k => {
                                        crate::value::as_map_key(other_k).ok().and_then(|mk| {
                                            m.with_ref(|g| {
                                                g.find(&mk).and_then(|i| g.get_value_at(i)).cloned()
                                            })
                                        })
                                    }
                                };
                                let Some(v) = found else {
                                    fallback!();
                                };
                                (self.reg_stack.len() > fb).then(|| self.reg_stack.pop().unwrap());
                                self.reg_stack[fb + recv_idx] = v;
                                pc_u += 1;
                            } else if mname == "has" && argc == 1 {
                                let has_opt = match &self.reg_stack[fb..][recv_idx + 1] {
                                    Value::Str(s) => {
                                        Some(m.with_ref(|g| g.find_str(s.as_ref()).is_some()))
                                    }
                                    Value::Int(k) => Some(m.with_ref(|g| g.find_int(*k).is_some())),
                                    other_k => crate::value::as_map_key(other_k)
                                        .ok()
                                        .map(|mk| m.with_ref(|g| g.find(&mk).is_some())),
                                };
                                let Some(b) = has_opt else {
                                    fallback!();
                                };
                                (self.reg_stack.len() > fb).then(|| self.reg_stack.pop().unwrap());
                                self.reg_stack[fb + recv_idx] = Value::Bool(b);
                                pc_u += 1;
                            } else if mname == "set" && argc == 2 {
                                let k_ref = &self.reg_stack[fb..][recv_idx + 1];
                                let fast_kind = match k_ref {
                                    Value::Str(_) | Value::Int(_) => true,
                                    other => crate::value::as_map_key(other).is_ok(),
                                };
                                if !fast_kind {
                                    fallback!();
                                }
                                let m_arc = m.clone();
                                let val = (self.reg_stack.len() > fb)
                                    .then(|| self.reg_stack.pop().unwrap())
                                    .unwrap();
                                let key_val = (self.reg_stack.len() > fb)
                                    .then(|| self.reg_stack.pop().unwrap())
                                    .unwrap();
                                let non_scalar =
                                    !crate::value::collections::seq::is_non_recursive_scalar(&val);
                                if non_scalar {
                                    crate::value::collections::seq::track_if_untracked(&val);
                                }
                                let mut need_track = false;
                                let set_res = m_arc.with_mut(|g| {
                                    let nt = g.needs_track_for(&val);
                                    let r = match &key_val {
                                        Value::Str(s) => g.try_set_str_fast(s.as_ref(), val),
                                        Value::Int(k) => g.try_set_int(*k, val),
                                        other => g.try_set_key(
                                            crate::value::as_map_key(other).unwrap(),
                                            val,
                                        ),
                                    };
                                    r.map(|()| {
                                        if nt {
                                            need_track = true;
                                        }
                                    })
                                });
                                if let Err(msg) = set_res {
                                    (self.reg_stack.len() > fb)
                                        .then(|| self.reg_stack.pop().unwrap());
                                    self.frames[nf].ip = inst.orig_ip as usize;
                                    self.frames[nf].inst_ip = inst.orig_ip as usize;
                                    self.fail(msg);
                                    return None;
                                }
                                if need_track {
                                    crate::value::gc::track(m_arc);
                                }
                                self.reg_stack[fb + recv_idx] = Value::Null;
                                pc_u += 1;
                            } else {
                                fallback!();
                            }
                        }
                        Value::List(d) | Value::VecDyn(d) => {
                            let Some(Value::Str(name)) =
                                self.frames[nf].func.chunk.constants.get(name_idx)
                            else {
                                fallback!();
                            };
                            let mname = name.as_ref();
                            if mname == "len" && argc == 0 {
                                let n = d.with_ref(|g| g.len() as i64);
                                self.reg_stack[fb + recv_idx] = Value::Int(n);
                                pc_u += 1;
                            } else if mname == "pop" && argc == 0 {
                                let popped = d.with_mut(|g| g.pop_item());
                                let Some(v) = popped else {
                                    fallback!();
                                };
                                self.reg_stack[fb + recv_idx] = v;
                                pc_u += 1;
                            } else if mname == "push" && argc == 1 {
                                let d_arc = d.clone();
                                let val = (self.reg_stack.len() > fb)
                                    .then(|| self.reg_stack.pop().unwrap())
                                    .unwrap();
                                let non_scalar =
                                    !crate::value::collections::seq::is_non_recursive_scalar(&val);
                                if non_scalar {
                                    crate::value::collections::seq::track_if_untracked(&val);
                                }
                                let mut need_track = false;
                                let push_res = d_arc.with_mut(|g| {
                                    let nt = non_scalar && g.needs_track_for(&val);
                                    g.try_push_item(val).map(|()| {
                                        if nt {
                                            need_track = true;
                                        }
                                    })
                                });
                                if let Err(msg) = push_res {
                                    (self.reg_stack.len() > fb)
                                        .then(|| self.reg_stack.pop().unwrap());
                                    self.frames[nf].ip = inst.orig_ip as usize;
                                    self.frames[nf].inst_ip = inst.orig_ip as usize;
                                    self.fail(msg);
                                    return None;
                                }
                                if need_track {
                                    crate::value::gc::track(d_arc);
                                }
                                self.reg_stack[fb + recv_idx] = Value::Null;
                                pc_u += 1;
                            } else {
                                fallback!();
                            }
                        }
                        Value::Str(s) => {
                            let Some(Value::Str(name)) =
                                self.frames[nf].func.chunk.constants.get(name_idx)
                            else {
                                fallback!();
                            };
                            if name.as_ref() == "len" && argc == 0 {
                                let n = s.char_len() as i64;
                                self.reg_stack[fb + recv_idx] = Value::Int(n);
                                pc_u += 1;
                            } else {
                                fallback!();
                            }
                        }
                        _ => fallback!(),
                    }
                }
                DecodedOp::Construct => {
                    let argc = inst.aux as usize;
                    let slen = self.reg_stack.len() - fb;
                    if slen < argc {
                        fallback!();
                    }
                    let Some(Value::Str(name)) =
                        self.frames[nf].func.chunk.constants.get(inst.a as usize)
                    else {
                        fallback!();
                    };
                    let name = name.clone();
                    let args: Vec<Value> = self.reg_stack.drain((fb + slen - argc)..).collect();
                    match collections::construct(name.as_ref(), args) {
                        Ok(v) => {
                            self.reg_stack.push(v);
                            pc_u += 1;
                        }
                        Err(msg) => {
                            self.frames[nf].ip = inst.orig_ip as usize;
                            self.frames[nf].inst_ip = inst.orig_ip as usize;
                            self.fail(msg);
                            return None;
                        }
                    }
                }
                DecodedOp::Closure => {
                    if self.pending_str.is_some() {
                        self.flush_pending_str();
                    }
                    let idx = inst.a as usize;
                    let fproto = self.func_proto_at(nf, idx);
                    let closure = self.make_closure(fproto, nf);
                    self.reg_stack.push(Value::VFunc(closure));
                    pc_u += 1;
                }
                DecodedOp::Fallback => {
                    fallback!();
                }
            }
        }
    }

    /// Execute a side-effect-free 1-arg decoded chunk directly on reusable
    /// `slots` without pushing or popping a `CallFrame`. Returns `None` on
    /// cancellation poll limit, dynamic type/edge bailouts, or runtime errors so
    /// the caller falls back cleanly to a full `CallFrame` invocation.
    fn exec_pure_leaf_1(
        dec: &decode::DecodedChunk,
        consts: &[Value],
        arg: Value,
        slots: &mut Vec<Value>,
        local_poll: &mut u32,
        poll_limit: u32,
    ) -> Option<Value> {
        Self::exec_pure_leaf_slice(dec, consts, &[arg], slots, local_poll, poll_limit)
    }

    /// Execute a side-effect-free `0..=4`-arg decoded chunk directly on reusable
    /// `slots` without pushing or popping a `CallFrame`.
    fn exec_pure_leaf_slice(
        dec: &decode::DecodedChunk,
        consts: &[Value],
        args: &[Value],
        slots: &mut Vec<Value>,
        local_poll: &mut u32,
        poll_limit: u32,
    ) -> Option<Value> {
        use decode::{BinKind, CmpKind, DecodedOp};

        slots.clear();
        for a in args {
            slots.push(match a {
                Value::Int(i) => Value::Int(*i),
                Value::Bool(b) => Value::Bool(*b),
                Value::Float(x) => Value::Float(*x),
                Value::Null => Value::Null,
                other => other.clone(),
            });
        }
        let insts = &dec.insts;
        let int_consts = &dec.int_consts;
        let mut pc_u = 0usize;

        macro_rules! set_int_slot {
            ($idx:expr, $val:expr) => {{
                let v = $val;
                if let Some(Value::Int(r)) = slots.get_mut($idx) {
                    *r = v;
                } else {
                    slots[$idx] = Value::Int(v);
                }
            }};
        }

        macro_rules! jump_to {
            ($target:expr) => {{
                let target = $target;
                if target <= pc_u {
                    *local_poll = local_poll.saturating_add(1);
                    if *local_poll >= poll_limit {
                        return None;
                    }
                }
                pc_u = target;
            }};
        }

        loop {
            let inst = *insts.get(pc_u)?;
            match inst.op {
                DecodedOp::ModEqZeroJump => {
                    let is_jtrue = (inst.aux & 1) != 0;
                    let is_ne = (inst.aux & 2) != 0;
                    let k = int_consts[inst.c as usize];
                    let a_slot = inst.a as usize;
                    let b_slot = inst.b as usize;
                    let target = inst.d as usize;

                    let batch_cfg = if a_slot != b_slot {
                        let cand = if target == pc_u + 2 {
                            Some((pc_u + 2, true))
                        } else if target != pc_u + 1 {
                            Some((pc_u + 1, false))
                        } else {
                            None
                        };
                        cand.and_then(|(inc_pc, jump_to_inc)| {
                            let inc_i = insts.get(inc_pc)?;
                            if inc_i.d as usize != pc_u
                                || inc_i.ext != 0
                                || inc_i.a as usize != b_slot
                            {
                                return None;
                            }
                            let step = int_consts[inc_i.b as usize];
                            if inc_i.op == DecodedOp::IncMulCmpJumpLocal {
                                let lim_slot = inc_i.c as usize;
                                if lim_slot == b_slot {
                                    return None;
                                }
                                let &Value::Int(lim) = slots.get(lim_slot)? else {
                                    return None;
                                };
                                Some((
                                    inc_pc,
                                    jump_to_inc,
                                    true,
                                    step,
                                    lim,
                                    inc_i.aux != 0,
                                    CmpKind::Lt,
                                ))
                            } else if inc_i.op == DecodedOp::IncCmpJumpLocal {
                                let lim_is_const = (inc_i.aux & 1) != 0;
                                let lim = if lim_is_const {
                                    int_consts[inc_i.c as usize]
                                } else {
                                    let lim_slot = inc_i.c as usize;
                                    if lim_slot == b_slot {
                                        return None;
                                    }
                                    let &Value::Int(l) = slots.get(lim_slot)? else {
                                        return None;
                                    };
                                    l
                                };
                                Some((
                                    inc_pc,
                                    jump_to_inc,
                                    false,
                                    step,
                                    lim,
                                    (inc_i.aux & 2) != 0,
                                    CmpKind::from_u8(inc_i.aux >> 2),
                                ))
                            } else {
                                None
                            }
                        })
                    } else {
                        None
                    };

                    if let Some((inc_pc, jump_to_inc, is_mul_inc, step, lim, inc_jtrue, inc_cmp)) =
                        batch_cfg
                    {
                        if let (Some(&Value::Int(a)), Some(&Value::Int(mut b))) =
                            (slots.get(a_slot), slots.get(b_slot))
                        {
                            let mut steps: u32 = 0;
                            enum LeafBatchEnd {
                                Fallback,
                                Exit(usize),
                                StayAtStart,
                            }
                            let mut bend_opt: Option<LeafBatchEnd> = None;
                            if a >= 0
                                && a <= u32::MAX as i64
                                && b > 0
                                && b <= u32::MAX as i64
                                && step > 0
                                && step <= u32::MAX as i64
                                && lim >= 0
                                && lim <= u32::MAX as i64
                                && k >= 0
                                && k <= u32::MAX as i64
                                && (!is_mul_inc || b <= 65535)
                            {
                                let a_u = a as u32;
                                let mut b_u = b as u32;
                                let step_u = step as u32;
                                let lim_u = lim as u32;
                                let k_u = k as u32;
                                let max_b: u64 = if is_mul_inc { 65535 } else { u32::MAX as u64 };
                                loop {
                                    let rem = a_u % b_u;
                                    let cond = if is_ne { rem != k_u } else { rem == k_u };
                                    let take_exit = if jump_to_inc {
                                        cond != is_jtrue
                                    } else {
                                        cond == is_jtrue
                                    };
                                    if take_exit {
                                        let exit_pc = if jump_to_inc { pc_u + 1 } else { target };
                                        if !jump_to_inc && exit_pc <= pc_u {
                                            steps += 1;
                                            if (*local_poll).saturating_add(steps) >= poll_limit {
                                                *local_poll = poll_limit;
                                                return None;
                                            }
                                        }
                                        bend_opt = Some(LeafBatchEnd::Exit(exit_pc));
                                        break;
                                    }
                                    let next_b64 = (b_u as u64) + (step_u as u64);
                                    if next_b64 > max_b {
                                        break;
                                    }
                                    b_u = next_b64 as u32;
                                    let cont_loop = if is_mul_inc {
                                        (b_u * b_u <= lim_u) == inc_jtrue
                                    } else {
                                        (match inc_cmp {
                                            CmpKind::Lt => b_u < lim_u,
                                            CmpKind::Le => b_u <= lim_u,
                                            CmpKind::Gt => b_u > lim_u,
                                            CmpKind::Ge => b_u >= lim_u,
                                            CmpKind::Eq => b_u == lim_u,
                                            CmpKind::Ne => b_u != lim_u,
                                        }) == inc_jtrue
                                    };
                                    if cont_loop {
                                        steps += 1;
                                        if (*local_poll).saturating_add(steps) >= poll_limit {
                                            *local_poll = poll_limit;
                                            return None;
                                        }
                                        if steps >= 128 {
                                            bend_opt = Some(LeafBatchEnd::StayAtStart);
                                            break;
                                        }
                                    } else {
                                        bend_opt = Some(LeafBatchEnd::Exit(inc_pc + 1));
                                        break;
                                    }
                                }
                                b = b_u as i64;
                            }
                            let bend = match bend_opt {
                                Some(end) => end,
                                None => loop {
                                    let Some(rem) = a.checked_rem(b) else {
                                        break LeafBatchEnd::Fallback;
                                    };
                                    let cond = if is_ne { rem != k } else { rem == k };
                                    let take_exit = if jump_to_inc {
                                        cond != is_jtrue
                                    } else {
                                        cond == is_jtrue
                                    };
                                    if take_exit {
                                        let exit_pc = if jump_to_inc { pc_u + 1 } else { target };
                                        if !jump_to_inc && exit_pc <= pc_u {
                                            steps += 1;
                                            if (*local_poll).saturating_add(steps) >= poll_limit {
                                                *local_poll = poll_limit;
                                                return None;
                                            }
                                        }
                                        break LeafBatchEnd::Exit(exit_pc);
                                    }
                                    let Some(next_b) = b.checked_add(step) else {
                                        break LeafBatchEnd::Exit(inc_pc);
                                    };
                                    let cont_loop = if is_mul_inc {
                                        let Some(prod) = next_b.checked_mul(next_b) else {
                                            break LeafBatchEnd::Exit(inc_pc);
                                        };
                                        b = next_b;
                                        (prod <= lim) == inc_jtrue
                                    } else {
                                        b = next_b;
                                        inc_cmp.eval_i64(next_b, lim) == inc_jtrue
                                    };
                                    if cont_loop {
                                        steps += 1;
                                        if (*local_poll).saturating_add(steps) >= poll_limit {
                                            *local_poll = poll_limit;
                                            return None;
                                        }
                                        if steps >= 128 {
                                            break LeafBatchEnd::StayAtStart;
                                        }
                                    } else {
                                        break LeafBatchEnd::Exit(inc_pc + 1);
                                    }
                                },
                            };
                            *local_poll = local_poll.saturating_add(steps);
                            match bend {
                                LeafBatchEnd::Fallback => return None,
                                LeafBatchEnd::Exit(next_pc) => {
                                    set_int_slot!(b_slot, b);
                                    pc_u = next_pc;
                                    continue;
                                }
                                LeafBatchEnd::StayAtStart => {
                                    set_int_slot!(b_slot, b);
                                    continue;
                                }
                            }
                        }
                    }

                    let (Some(&Value::Int(a)), Some(&Value::Int(b))) =
                        (slots.get(a_slot), slots.get(b_slot))
                    else {
                        return None;
                    };
                    let rem = a.checked_rem(b)?;
                    let cond = if is_ne { rem != k } else { rem == k };
                    if cond == is_jtrue {
                        jump_to!(target);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::AddLocalConst => {
                    let dst = inst.a as usize;
                    let src = inst.b as usize;
                    let c = int_consts[inst.c as usize];
                    if dst >= slots.len() {
                        return None;
                    }
                    let &Value::Int(a) = slots.get(src)? else {
                        return None;
                    };
                    let sum = a.checked_add(c)?;
                    set_int_slot!(dst, sum);
                    pc_u += 1;
                }
                DecodedOp::SubLocalConst => {
                    let dst = inst.a as usize;
                    let src = inst.b as usize;
                    let c = int_consts[inst.c as usize];
                    if dst >= slots.len() {
                        return None;
                    }
                    let &Value::Int(a) = slots.get(src)? else {
                        return None;
                    };
                    let diff = a.checked_sub(c)?;
                    set_int_slot!(dst, diff);
                    pc_u += 1;
                }
                DecodedOp::BinOpLocal2Set => {
                    let dst = inst.a as usize;
                    let sa = inst.b as usize;
                    let sb = inst.c as usize;
                    let bk = BinKind::from_u8(inst.aux);
                    if dst >= slots.len() {
                        return None;
                    }
                    let (Some(&Value::Int(a)), Some(&Value::Int(b))) =
                        (slots.get(sa), slots.get(sb))
                    else {
                        return None;
                    };
                    let v = bk.eval_i64(a, b)?;
                    set_int_slot!(dst, v);
                    pc_u += 1;
                }
                DecodedOp::IncMulCmpJumpLocal => {
                    let slot = inst.a as usize;
                    let step = int_consts[inst.b as usize];
                    let lim_slot = inst.c as usize;
                    let is_jtrue = inst.aux != 0;
                    let pops = inst.ext as usize;
                    let slen = slots.len();
                    if slen < pops || slot >= slen - pops || lim_slot >= slen - pops {
                        return None;
                    }
                    let &Value::Int(cur) = slots.get(slot)? else {
                        return None;
                    };
                    let next_v = cur.checked_add(step)?;
                    let lim = if lim_slot == slot {
                        next_v
                    } else {
                        let &Value::Int(l) = slots.get(lim_slot)? else {
                            return None;
                        };
                        l
                    };
                    let prod = next_v.checked_mul(next_v)?;
                    if pops > 0 {
                        slots.truncate(slen - pops);
                    }
                    set_int_slot!(slot, next_v);
                    if (prod <= lim) == is_jtrue {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::IncCmpJumpLocal => {
                    let slot = inst.a as usize;
                    let step = int_consts[inst.b as usize];
                    let lim_is_const = (inst.aux & 1) != 0;
                    let is_jtrue = (inst.aux & 2) != 0;
                    let cmp = CmpKind::from_u8(inst.aux >> 2);
                    let pops = inst.ext as usize;
                    let slen = slots.len();
                    if slen < pops || slot >= slen - pops {
                        return None;
                    }
                    let &Value::Int(cur) = slots.get(slot)? else {
                        return None;
                    };
                    let next_v = cur.checked_add(step)?;
                    let lim = if lim_is_const {
                        int_consts[inst.c as usize]
                    } else if inst.c as usize >= slen - pops {
                        return None;
                    } else if inst.c as usize == slot {
                        next_v
                    } else {
                        let &Value::Int(l) = slots.get(inst.c as usize)? else {
                            return None;
                        };
                        l
                    };
                    if pops > 0 {
                        slots.truncate(slen - pops);
                    }
                    set_int_slot!(slot, next_v);
                    if cmp.eval_i64(next_v, lim) == is_jtrue {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::AddLocalIncCmpJump => {
                    let sum_slot = inst.a as usize;
                    let idx_slot = inst.b as usize;
                    let lim_is_const = (inst.aux & 1) != 0;
                    let is_jtrue = (inst.aux & 2) != 0;
                    let cmp = CmpKind::from_u8(inst.aux >> 2);
                    let (Some(&Value::Int(cur_s)), Some(&Value::Int(cur_i))) =
                        (slots.get(sum_slot), slots.get(idx_slot))
                    else {
                        return None;
                    };
                    let next_s = cur_s.checked_add(cur_i)?;
                    let next_i = cur_i.checked_add(1)?;
                    let lim = if lim_is_const {
                        int_consts[inst.c as usize]
                    } else {
                        let &Value::Int(l) = slots.get(inst.c as usize)? else {
                            return None;
                        };
                        l
                    };
                    set_int_slot!(sum_slot, next_s);
                    set_int_slot!(idx_slot, next_i);
                    if cmp.eval_i64(next_i, lim) == is_jtrue {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::CmpJumpLocal2 => {
                    let is_jtrue = (inst.aux & 1) != 0;
                    let cmp = CmpKind::from_u8(inst.aux >> 1);
                    let (Some(&Value::Int(a)), Some(&Value::Int(b))) =
                        (slots.get(inst.a as usize), slots.get(inst.b as usize))
                    else {
                        return None;
                    };
                    if cmp.eval_i64(a, b) == is_jtrue {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::CmpJumpLocalConst => {
                    let is_jtrue = (inst.aux & 1) != 0;
                    let cmp = CmpKind::from_u8(inst.aux >> 1);
                    let b = int_consts[inst.b as usize];
                    let &Value::Int(a) = slots.get(inst.a as usize)? else {
                        return None;
                    };
                    if cmp.eval_i64(a, b) == is_jtrue {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::MulCmpJumpLocal3 => {
                    let is_jtrue = inst.aux != 0;
                    let (Some(&Value::Int(a)), Some(&Value::Int(b)), Some(&Value::Int(c))) = (
                        slots.get(inst.a as usize),
                        slots.get(inst.b as usize),
                        slots.get(inst.c as usize),
                    ) else {
                        return None;
                    };
                    let prod = a.checked_mul(b)?;
                    if (prod <= c) == is_jtrue {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::ReturnFalse => return Some(Value::Bool(false)),
                DecodedOp::ReturnTrue => return Some(Value::Bool(true)),
                DecodedOp::ReturnLocal => return slots.get(inst.a as usize).cloned(),
                DecodedOp::Return => return slots.pop(),
                DecodedOp::GetLocal => {
                    let v = slots.get(inst.a as usize)?.clone();
                    slots.push(v);
                    pc_u += 1;
                }
                DecodedOp::SetLocal => {
                    let dst = inst.a as usize;
                    let v = slots.last()?.clone();
                    if dst >= slots.len() {
                        return None;
                    }
                    slots[dst] = v;
                    pc_u += 1;
                }
                DecodedOp::SetLocalPop => {
                    let dst = inst.a as usize;
                    if dst + 1 >= slots.len() {
                        return None;
                    }
                    let v = slots.pop()?;
                    slots[dst] = v;
                    pc_u += 1;
                }
                DecodedOp::Const => {
                    let v = consts.get(inst.a as usize)?.clone();
                    slots.push(v);
                    pc_u += 1;
                }
                DecodedOp::IntConst => {
                    slots.push(Value::Int(int_consts[inst.a as usize]));
                    pc_u += 1;
                }
                DecodedOp::ConstSetLocal => {
                    let dst = inst.a as usize;
                    if dst >= slots.len() {
                        return None;
                    }
                    let v = if inst.ext != u16::MAX {
                        Value::Int(int_consts[inst.ext as usize])
                    } else {
                        consts.get(inst.b as usize)?.clone()
                    };
                    slots[dst] = v;
                    pc_u += 1;
                }
                DecodedOp::Jump | DecodedOp::Loop => {
                    jump_to!(inst.d as usize);
                }
                DecodedOp::JumpIfFalse => {
                    let Value::Bool(b) = slots.pop()? else {
                        return None;
                    };
                    if !b {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::JumpIfTrue => {
                    let Value::Bool(b) = slots.pop()? else {
                        return None;
                    };
                    if b {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::Add
                | DecodedOp::Sub
                | DecodedOp::Mul
                | DecodedOp::Div
                | DecodedOp::Mod => {
                    let len = slots.len();
                    if len < 2 {
                        return None;
                    }
                    let (Value::Int(a), Value::Int(b)) = (&slots[len - 2], &slots[len - 1]) else {
                        return None;
                    };
                    let bk = match inst.op {
                        DecodedOp::Add => BinKind::Add,
                        DecodedOp::Sub => BinKind::Sub,
                        DecodedOp::Mul => BinKind::Mul,
                        DecodedOp::Div => BinKind::Div,
                        _ => BinKind::Mod,
                    };
                    let res = bk.eval_i64(*a, *b)?;
                    slots.pop();
                    set_int_slot!(len - 2, res);
                    pc_u += 1;
                }
                DecodedOp::Equal
                | DecodedOp::NotEqual
                | DecodedOp::Less
                | DecodedOp::LessEq
                | DecodedOp::Greater
                | DecodedOp::GreaterEq => {
                    let len = slots.len();
                    if len < 2 {
                        return None;
                    }
                    let (Value::Int(a), Value::Int(b)) = (&slots[len - 2], &slots[len - 1]) else {
                        return None;
                    };
                    let cmp = match inst.op {
                        DecodedOp::Equal => CmpKind::Eq,
                        DecodedOp::NotEqual => CmpKind::Ne,
                        DecodedOp::Less => CmpKind::Lt,
                        DecodedOp::LessEq => CmpKind::Le,
                        DecodedOp::Greater => CmpKind::Gt,
                        _ => CmpKind::Ge,
                    };
                    let cond = cmp.eval_i64(*a, *b);
                    slots.pop();
                    slots[len - 2] = Value::Bool(cond);
                    pc_u += 1;
                }
                DecodedOp::AddLocalConstPush => {
                    let &Value::Int(a) = slots.get(inst.a as usize)? else {
                        return None;
                    };
                    let sum = a.checked_add(int_consts[inst.b as usize])?;
                    slots.push(Value::Int(sum));
                    pc_u += 1;
                }
                DecodedOp::SubLocalConstPush => {
                    let &Value::Int(a) = slots.get(inst.a as usize)? else {
                        return None;
                    };
                    let diff = a.checked_sub(int_consts[inst.b as usize])?;
                    slots.push(Value::Int(diff));
                    pc_u += 1;
                }
                DecodedOp::BinLocalConstPush => {
                    let bk = BinKind::from_u8(inst.aux);
                    let &Value::Int(a) = slots.get(inst.a as usize)? else {
                        return None;
                    };
                    let res = bk.eval_i64(a, int_consts[inst.b as usize])?;
                    slots.push(Value::Int(res));
                    pc_u += 1;
                }
                DecodedOp::BinConstPush => {
                    let bk = BinKind::from_u8(inst.aux);
                    let c = int_consts[inst.a as usize];
                    match slots.last_mut() {
                        Some(Value::Int(a)) => {
                            *a = bk.eval_i64(*a, c)?;
                            pc_u += 1;
                        }
                        Some(Value::Float(a)) => {
                            *a = bk.eval_f64(*a, c as f64);
                            pc_u += 1;
                        }
                        _ => return None,
                    }
                }
                DecodedOp::True => {
                    slots.push(Value::Bool(true));
                    pc_u += 1;
                }
                DecodedOp::False => {
                    slots.push(Value::Bool(false));
                    pc_u += 1;
                }
                DecodedOp::Null => {
                    slots.push(Value::Null);
                    pc_u += 1;
                }
                DecodedOp::Not => {
                    let v = slots.pop()?;
                    slots.push(Value::Bool(!truthy(&v)));
                    pc_u += 1;
                }
                DecodedOp::Neg => match slots.last_mut() {
                    Some(Value::Int(i)) => {
                        *i = i.checked_neg()?;
                        pc_u += 1;
                    }
                    Some(Value::Float(f)) => {
                        *f = -*f;
                        pc_u += 1;
                    }
                    _ => return None,
                },
                DecodedOp::Dup => {
                    let v = slots.last()?.clone();
                    slots.push(v);
                    pc_u += 1;
                }
                DecodedOp::Pop => {
                    slots.pop()?;
                    pc_u += 1;
                }
                _ => return None,
            }
        }
    }

    /// General zero-frame executor for any call-free 0-arg leaf method on a
    /// `VmInstanceData` (`VM-3`). Operates directly on `&Ref<VmInstanceData>`
    /// (slot 0) without cloning `self`'s `Arc` or pushing a `CallFrame`.
    /// Returns `None` on any dynamic bailout, error, or poll-limit hit so the
    /// caller falls back cleanly to a full `CallFrame` with exact traces.
    fn exec_leaf_method_n(
        dec: &decode::DecodedChunk,
        consts: &[Value],
        recv_inst: &crate::value::Ref<VmInstanceData>,
        arg1: Option<Value>,
        slots: &mut Vec<Value>,
        local_poll: &mut u32,
        poll_limit: u32,
    ) -> Option<Value> {
        use decode::{BinKind, CmpKind, DecodedOp};

        slots.clear();
        // Slot 0 represents `self` (`recv_inst`); avoid cloning `Arc` unless needed.
        slots.push(Value::Null);
        if let Some(a1) = arg1 {
            slots.push(a1);
        }
        let insts = &dec.insts;
        let int_consts = &dec.int_consts;
        let mut pc_u = 0usize;

        macro_rules! jump_to {
            ($target:expr) => {{
                let target = $target;
                if target <= pc_u {
                    *local_poll = local_poll.saturating_add(1);
                    if !crate::value::is_multithreaded() || dec.feedback.backedges() < 64 {
                        dec.feedback.add_backedges_capped(1, 250_000);
                    } else if (*local_poll & 63) == 0 {
                        dec.feedback.add_backedges_capped(64, 250_000);
                    }
                    if *local_poll >= poll_limit {
                        return None;
                    }
                }
                pc_u = target;
            }};
        }

        loop {
            let inst = *insts.get(pc_u)?;
            match inst.op {
                DecodedOp::FieldGetLocal => {
                    let obj_slot = inst.a as usize;
                    let name_idx = inst.b as usize;
                    let pic_idx = inst.c as usize;
                    let val = if obj_slot == 0 {
                        recv_inst.with_ref(|ib| {
                            if let Some(pic) = dec.feedback.field_pics.get(pic_idx) {
                                if let Some(slot) = pic.lookup(ib.class.id) {
                                    return Some(ib.slots[slot].clone());
                                }
                            }
                            let Value::Str(name) = consts.get(name_idx)? else {
                                return None;
                            };
                            let &slot = ib.class.slot_index.get(name.as_ref())?;
                            if let Some(pic) = dec.feedback.field_pics.get(pic_idx) {
                                pic.record(ib.class.id, slot);
                            }
                            Some(ib.slots[slot].clone())
                        })?
                    } else if let Some(Value::VInstance(inst_ref)) = slots.get(obj_slot) {
                        inst_ref.with_ref(|ib| {
                            if let Some(pic) = dec.feedback.field_pics.get(pic_idx) {
                                if let Some(slot) = pic.lookup(ib.class.id) {
                                    return Some(ib.slots[slot].clone());
                                }
                            }
                            let Value::Str(name) = consts.get(name_idx)? else {
                                return None;
                            };
                            let &slot = ib.class.slot_index.get(name.as_ref())?;
                            if let Some(pic) = dec.feedback.field_pics.get(pic_idx) {
                                pic.record(ib.class.id, slot);
                            }
                            Some(ib.slots[slot].clone())
                        })?
                    } else {
                        return None;
                    };
                    slots.push(val);
                    pc_u += 1;
                }
                DecodedOp::FieldSetLocalPop => {
                    let obj_slot = inst.a as usize;
                    let name_idx = inst.b as usize;
                    let pic_idx = inst.c as usize;
                    if slots.len() <= 1 || obj_slot >= slots.len() - 1 {
                        return None;
                    }
                    let field_slot = if obj_slot == 0 {
                        recv_inst.with_ref(|ib| {
                            if let Some(pic) = dec.feedback.field_pics.get(pic_idx) {
                                if let Some(slot) = pic.lookup(ib.class.id) {
                                    return Some(slot);
                                }
                            }
                            let Value::Str(name) = consts.get(name_idx)? else {
                                return None;
                            };
                            let &slot = ib.class.slot_index.get(name.as_ref())?;
                            if let Some(pic) = dec.feedback.field_pics.get(pic_idx) {
                                pic.record(ib.class.id, slot);
                            }
                            Some(slot)
                        })?
                    } else if let Some(Value::VInstance(inst_ref)) = slots.get(obj_slot) {
                        inst_ref.with_ref(|ib| {
                            if let Some(pic) = dec.feedback.field_pics.get(pic_idx) {
                                if let Some(slot) = pic.lookup(ib.class.id) {
                                    return Some(slot);
                                }
                            }
                            let Value::Str(name) = consts.get(name_idx)? else {
                                return None;
                            };
                            let &slot = ib.class.slot_index.get(name.as_ref())?;
                            if let Some(pic) = dec.feedback.field_pics.get(pic_idx) {
                                pic.record(ib.class.id, slot);
                            }
                            Some(slot)
                        })?
                    } else {
                        return None;
                    };
                    let val = slots.pop()?;
                    if !crate::value::collections::seq::is_non_recursive_scalar(&val) {
                        crate::value::collections::seq::track_if_untracked(&val);
                    }
                    if obj_slot == 0 {
                        recv_inst.with_mut(|ib| {
                            ib.slots[field_slot] = val;
                        });
                    } else if let Value::VInstance(ref inst_ref) = slots[obj_slot] {
                        inst_ref.with_mut(|ib| {
                            ib.slots[field_slot] = val;
                        });
                    }
                    pc_u += 1;
                }
                DecodedOp::FieldAugLocalPop => {
                    let obj_slot = inst.a as usize;
                    let name_idx = inst.b as usize;
                    let pic_idx = inst.c as usize;
                    let bk = BinKind::from_u8(inst.aux);
                    if slots.len() <= 1 || obj_slot >= slots.len() - 1 {
                        return None;
                    }
                    let Value::Int(rhs) = slots[slots.len() - 1] else {
                        return None;
                    };
                    let target_inst = if obj_slot == 0 {
                        recv_inst
                    } else if let Some(Value::VInstance(inst_ref)) = slots.get(obj_slot) {
                        inst_ref
                    } else {
                        return None;
                    };
                    let ok = target_inst.with_mut(|ib| {
                        let field_slot = if let Some(pic) = dec.feedback.field_pics.get(pic_idx) {
                            if let Some(slot) = pic.lookup(ib.class.id) {
                                slot
                            } else {
                                let Some(Value::Str(name)) = consts.get(name_idx) else {
                                    return false;
                                };
                                let Some(&slot) = ib.class.slot_index.get(name.as_ref()) else {
                                    return false;
                                };
                                pic.record(ib.class.id, slot);
                                slot
                            }
                        } else {
                            let Some(Value::Str(name)) = consts.get(name_idx) else {
                                return false;
                            };
                            let Some(&slot) = ib.class.slot_index.get(name.as_ref()) else {
                                return false;
                            };
                            slot
                        };
                        let Value::Int(lhs) = ib.slots[field_slot] else {
                            return false;
                        };
                        let res = match bk {
                            BinKind::Add => lhs.checked_add(rhs),
                            BinKind::Sub => lhs.checked_sub(rhs),
                            BinKind::Mul => lhs.checked_mul(rhs),
                            BinKind::Div => (rhs != 0).then(|| lhs.checked_div(rhs)).flatten(),
                            BinKind::Mod => (rhs != 0).then(|| lhs.checked_rem(rhs)).flatten(),
                        };
                        if let Some(v) = res {
                            ib.slots[field_slot] = Value::Int(v);
                            true
                        } else {
                            false
                        }
                    });
                    if !ok {
                        return None;
                    }
                    slots.pop();
                    pc_u += 1;
                }
                DecodedOp::BinConstPush => {
                    let bk = BinKind::from_u8(inst.aux);
                    let c = int_consts[inst.a as usize];
                    match slots.last_mut() {
                        Some(Value::Int(a)) => {
                            *a = bk.eval_i64(*a, c)?;
                            pc_u += 1;
                        }
                        Some(Value::Float(a)) => {
                            *a = bk.eval_f64(*a, c as f64);
                            pc_u += 1;
                        }
                        _ => return None,
                    }
                }
                DecodedOp::BinLocalConstPush => {
                    let bk = BinKind::from_u8(inst.aux);
                    let &Value::Int(a) = slots.get(inst.a as usize)? else {
                        return None;
                    };
                    let res = bk.eval_i64(a, int_consts[inst.b as usize])?;
                    slots.push(Value::Int(res));
                    pc_u += 1;
                }
                DecodedOp::AddLocalConstPush => {
                    let &Value::Int(a) = slots.get(inst.a as usize)? else {
                        return None;
                    };
                    slots.push(Value::Int(a.checked_add(int_consts[inst.b as usize])?));
                    pc_u += 1;
                }
                DecodedOp::SubLocalConstPush => {
                    let &Value::Int(a) = slots.get(inst.a as usize)? else {
                        return None;
                    };
                    slots.push(Value::Int(a.checked_sub(int_consts[inst.b as usize])?));
                    pc_u += 1;
                }
                DecodedOp::Add
                | DecodedOp::Sub
                | DecodedOp::Mul
                | DecodedOp::Div
                | DecodedOp::Mod => {
                    let len = slots.len();
                    if len < 2 {
                        return None;
                    }
                    let bk = match inst.op {
                        DecodedOp::Add => BinKind::Add,
                        DecodedOp::Sub => BinKind::Sub,
                        DecodedOp::Mul => BinKind::Mul,
                        DecodedOp::Div => BinKind::Div,
                        _ => BinKind::Mod,
                    };
                    match (&slots[len - 2], &slots[len - 1]) {
                        (Value::Int(a), Value::Int(b)) => {
                            let res = bk.eval_i64(*a, *b)?;
                            slots.pop();
                            slots[len - 2] = Value::Int(res);
                            pc_u += 1;
                        }
                        (Value::Float(a), Value::Float(b)) => {
                            let res = bk.eval_f64(*a, *b);
                            slots.pop();
                            slots[len - 2] = Value::Float(res);
                            pc_u += 1;
                        }
                        _ => return None,
                    }
                }
                DecodedOp::Equal
                | DecodedOp::NotEqual
                | DecodedOp::Less
                | DecodedOp::LessEq
                | DecodedOp::Greater
                | DecodedOp::GreaterEq => {
                    let len = slots.len();
                    if len < 2 {
                        return None;
                    }
                    let (Value::Int(a), Value::Int(b)) = (&slots[len - 2], &slots[len - 1]) else {
                        return None;
                    };
                    let cmp = match inst.op {
                        DecodedOp::Equal => CmpKind::Eq,
                        DecodedOp::NotEqual => CmpKind::Ne,
                        DecodedOp::Less => CmpKind::Lt,
                        DecodedOp::LessEq => CmpKind::Le,
                        DecodedOp::Greater => CmpKind::Gt,
                        _ => CmpKind::Ge,
                    };
                    let cond = cmp.eval_i64(*a, *b);
                    slots.pop();
                    slots[len - 2] = Value::Bool(cond);
                    pc_u += 1;
                }
                DecodedOp::GetLocal => {
                    let s = inst.a as usize;
                    let v = if s == 0 {
                        Value::VInstance(recv_inst.clone())
                    } else {
                        slots.get(s)?.clone()
                    };
                    slots.push(v);
                    pc_u += 1;
                }
                DecodedOp::SetLocal => {
                    let dst = inst.a as usize;
                    if dst == 0 || dst >= slots.len() {
                        return None;
                    }
                    let v = slots.last()?.clone();
                    slots[dst] = v;
                    pc_u += 1;
                }
                DecodedOp::SetLocalPop => {
                    let dst = inst.a as usize;
                    if dst == 0 || dst + 1 >= slots.len() {
                        return None;
                    }
                    let v = slots.pop()?;
                    slots[dst] = v;
                    pc_u += 1;
                }
                DecodedOp::IntConst => {
                    slots.push(Value::Int(int_consts[inst.a as usize]));
                    pc_u += 1;
                }
                DecodedOp::Const => {
                    slots.push(consts.get(inst.a as usize)?.clone());
                    pc_u += 1;
                }
                DecodedOp::True => {
                    slots.push(Value::Bool(true));
                    pc_u += 1;
                }
                DecodedOp::False => {
                    slots.push(Value::Bool(false));
                    pc_u += 1;
                }
                DecodedOp::Null => {
                    slots.push(Value::Null);
                    pc_u += 1;
                }
                DecodedOp::Not => {
                    let v = slots.pop()?;
                    slots.push(Value::Bool(!truthy(&v)));
                    pc_u += 1;
                }
                DecodedOp::Neg => match slots.last_mut() {
                    Some(Value::Int(i)) => {
                        *i = i.checked_neg()?;
                        pc_u += 1;
                    }
                    Some(Value::Float(f)) => {
                        *f = -*f;
                        pc_u += 1;
                    }
                    _ => return None,
                },
                DecodedOp::Jump | DecodedOp::Loop => {
                    jump_to!(inst.d as usize);
                }
                DecodedOp::JumpIfFalse => {
                    let v = slots.pop()?;
                    if !truthy(&v) {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::JumpIfTrue => {
                    let v = slots.pop()?;
                    if truthy(&v) {
                        jump_to!(inst.d as usize);
                    } else {
                        pc_u += 1;
                    }
                }
                DecodedOp::Return => return slots.pop(),
                DecodedOp::ReturnLocal => {
                    let s = inst.a as usize;
                    return if s == 0 {
                        Some(Value::VInstance(recv_inst.clone()))
                    } else {
                        slots.get(s).cloned()
                    };
                }
                DecodedOp::ReturnTrue => return Some(Value::Bool(true)),
                DecodedOp::ReturnFalse => return Some(Value::Bool(false)),
                DecodedOp::Pop => {
                    slots.pop()?;
                    pc_u += 1;
                }
                _ => return None,
            }
        }
    }
}

// --------------------------------------------------------- free functions

#[inline]
fn find_method_vclass(class: &Arc<VmClass>, name: &str) -> Option<Arc<VmFunc>> {
    class.flat_methods.get(name).map(|(_, fd)| fd.clone())
}

/// Convert a tree-walk `ClassData` to a `VmClass`. Used only for `Object`
/// (which has no methods), so method/ctor shells are intentionally empty.
fn tree_class_to_vclass(cd: &crate::value::ClassData) -> Arc<VmClass> {
    VmClass::build(
        cd.name.clone(),
        cd.parent.as_ref().map(|p| tree_class_to_vclass(p)),
        cd.fields.clone(),
        HashMap::new(),
        None,
    )
}

/// Binary operator semantics, identical to the tree-walk interpreter.
/// (Also used by the native backend's `spid3r_binop` trampoline.)
pub(crate) fn vm_eval_binary(op: BinOp, l: Value, r: Value) -> Result<Value, String> {
    use Value::*;
    match op {
        BinOp::Add => match (&l, &r) {
            (Int(a), Int(b)) => Ok(Int(crate::value::checked_int("+", *a, *b)?)),
            (Int(a), Float(b)) => Ok(Float(*a as f64 + b)),
            (Float(a), Int(b)) => Ok(Float(a + *b as f64)),
            (Float(a), Float(b)) => Ok(Float(a + b)),
            (Str(a), Str(b)) => Ok(Str(crate::budget::concat_strings_checked(a, b)?.into())),
            _ => Err(format!(
                "cannot add {} and {}",
                type_name(&l),
                type_name(&r)
            )),
        },
        BinOp::Sub => match (&l, &r) {
            (Int(a), Int(b)) => Ok(Int(crate::value::checked_int("-", *a, *b)?)),
            (Int(a), Float(b)) => Ok(Float(*a as f64 - b)),
            (Float(a), Int(b)) => Ok(Float(a - *b as f64)),
            (Float(a), Float(b)) => Ok(Float(a - b)),
            _ => Err(format!(
                "cannot subtract {} from {}",
                type_name(&r),
                type_name(&l)
            )),
        },
        BinOp::Mul => match (&l, &r) {
            (Int(a), Int(b)) => Ok(Int(crate::value::checked_int("*", *a, *b)?)),
            (Int(a), Float(b)) => Ok(Float(*a as f64 * b)),
            (Float(a), Int(b)) => Ok(Float(a * *b as f64)),
            (Float(a), Float(b)) => Ok(Float(a * b)),
            _ => Err(format!(
                "cannot multiply {} and {}",
                type_name(&l),
                type_name(&r)
            )),
        },
        BinOp::Div => match (&l, &r) {
            (Int(a), Int(b)) => Ok(Int(crate::value::checked_int_div(*a, *b)?)),
            (Int(a), Float(b)) => Ok(Float(*a as f64 / b)),
            (Float(a), Int(b)) => Ok(Float(a / *b as f64)),
            (Float(a), Float(b)) => Ok(Float(a / b)),
            _ => Err(format!(
                "cannot divide {} by {}",
                type_name(&l),
                type_name(&r)
            )),
        },
        BinOp::Mod => match (&l, &r) {
            (Int(a), Int(b)) => Ok(Int(crate::value::checked_int_mod(*a, *b)?)),
            (Int(a), Float(b)) => Ok(Float(*a as f64 % b)),
            (Float(a), Int(b)) => Ok(Float(a % *b as f64)),
            (Float(a), Float(b)) => Ok(Float(a % b)),
            _ => Err(format!(
                "cannot take {} mod {}",
                type_name(&l),
                type_name(&r)
            )),
        },
        BinOp::Eq => Ok(Bool(values_equal(&l, &r))),
        BinOp::Ne => Ok(Bool(!values_equal(&l, &r))),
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
                None => Err(format!(
                    "cannot compare {} and {}",
                    type_name(&l),
                    type_name(&r)
                )),
            }
        }
    }
}

/// Unary operator semantics, identical to the tree-walk interpreter.
/// (Also used by the native backend's `spid3r_unop` trampoline.)
pub(crate) fn vm_eval_unary(op: UnOp, v: Value) -> Result<Value, String> {
    match op {
        UnOp::Not => Ok(Value::Bool(!truthy(&v))),
        UnOp::Neg => match v {
            Value::Int(i) => Ok(Value::Int(crate::value::checked_neg(i)?)),
            Value::Float(f) => Ok(Value::Float(-f)),
            Value::Native(n) if n.name == "inf" || n.name == "nan" => Err(format!(
                "cannot negate builtin function '{}' (call it as -{}())",
                n.name, n.name
            )),
            other => Err(format!("cannot negate {}", type_name(&other))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p2_child_vm_lazy_compact_caches() {
        let parent = Vm::new(Arc::from("<test>"), Vec::new());
        assert!(parent.invoke_cache.is_empty());
        assert!(parent.invoke_pics.is_empty());
        assert!(parent.instance_field_cache.is_empty());
        assert!(parent.map_cache.is_empty());
        assert!(parent.global_cache.is_empty());
        assert!(parent.prefix_str_cache.is_empty());

        let mut child = Vm::with_shared(
            parent.globals.clone(),
            parent.global_consts.clone(),
            parent.consts.clone(),
            parent.sched.clone(),
            parent.modules.clone(),
            parent.embedded.clone(),
            parent.file.clone(),
            parent.module_dirs.clone(),
        );
        assert!(child.is_child_vm);
        assert!(child.invoke_cache.is_empty());
        assert!(child.invoke_pics.is_empty());
        assert!(child.instance_field_cache.is_empty());
        assert!(child.map_cache.is_empty());
        assert!(child.global_cache.is_empty());
        assert!(child.prefix_str_cache.is_empty());
        assert_eq!(child.reg_stack.capacity(), 0);
        assert_eq!(child.frame_pool.capacity(), 0);
        assert_eq!(child.leaf_slots.capacity(), 0);

        let _ = child.ensure_invoke_cache_slot(0x1000, 3);
        let _ = child.ensure_invoke_pic_slot(0x1000, 3);
        let _ = child.ensure_instance_field_cache_slot(0x1000, 3);
        let _ = child.ensure_map_cache_slot(0x1000, 3);
        let _ = child.ensure_global_cache_slot(0x1000, 3);
        let _ = child.ensure_prefix_str_cache();

        assert_eq!(child.invoke_cache.len(), CHILD_INVOKE_CACHE_SLOTS);
        assert_eq!(child.invoke_pics.len(), CHILD_INVOKE_PIC_SLOTS);
        assert_eq!(child.instance_field_cache.len(), CHILD_INVOKE_CACHE_SLOTS);
        assert_eq!(child.map_cache.len(), CHILD_INVOKE_CACHE_SLOTS);
        assert_eq!(child.global_cache.len(), CHILD_GLOBAL_CACHE_SLOTS);
        assert_eq!(child.prefix_str_cache.len(), CHILD_PREFIX_STR_CACHE_SLOTS);
    }
}
