//! Tier-1 LLVM 23 ORC v2 LLJIT bytecode lowering and exact deoptimization (`Phase 3`).
//!
//! Safety boundary (`AGENTS.md` §3):
//! - This module contains **ZERO `unsafe` code** — all `LLVMOrc*` FFI and native
//!   call trampolines live inside audited `src/native/llvm.rs::orc`.
//! - Compiles only validated in-memory `DecodedChunk`s (no disk code cache).
//! - Preserves `overflow-checks = true` via `llvm.sadd/ssub/smul.with.overflow.i64`,
//!   exact div-by-zero / `i64::MIN / -1` guards, loop back-edge and recursive
//!   call safepoints (`--budget`, `WallClock`, `MemLimit`, cancellation, GC),
//!   and `--max-call-depth`.
//! - Any guard miss or edge case spills the exact live slots at that bytecode IP
//!   via `JitDeoptPoint` and resumes `Vm::run_decoded_loop` / `run_loop` at `orig_ip`.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Arc;

static JIT_RESIDENT_BYTES: AtomicUsize = AtomicUsize::new(0);
static JIT_EVICTIONS: AtomicU64 = AtomicU64::new(0);

/// Record current Tier-1 ORC code cache usage and cumulative LRU evictions (`P5-4`).
#[cfg(feature = "native")]
#[inline]
pub(crate) fn record_jit_cache_stats(resident_bytes: usize, evictions: u64) {
    JIT_RESIDENT_BYTES.store(resident_bytes, AtomicOrdering::Relaxed);
    JIT_EVICTIONS.store(evictions, AtomicOrdering::Relaxed);
}

/// Read `(resident_bytes, evictions)` for the Tier-1 ORC code cache (`P5-4`).
#[inline]
pub fn jit_cache_stats() -> (usize, u64) {
    (
        JIT_RESIDENT_BYTES.load(AtomicOrdering::Relaxed),
        JIT_EVICTIONS.load(AtomicOrdering::Relaxed),
    )
}

#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
use crate::value::Value;

use super::bytecode::Chunk;
#[cfg(feature = "native")]
use super::decode::BinKind;
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
use super::decode::CmpKind;
use super::decode::DecodedChunk;
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
use super::decode::DecodedOp;

/// Execution status returned by a Tier-1 JIT-compiled function.
pub const JIT_STATUS_RETURN: u64 = 0;
pub const JIT_STATUS_DEOPT: u64 = 1;

/// Tagged scalar encoding across the Tier-1 JIT ABI boundary.
pub const JIT_TAG_NULL: i64 = 0;
pub const JIT_TAG_BOOL: i64 = 1;
pub const JIT_TAG_INT: i64 = 2;
pub const JIT_TAG_FLOAT: i64 = 3;
/// Inline `<= 7`-byte ASCII SSO string (ORC Tier-1 only):
/// `bits` stores little-endian `[len, b0, b1, ..., b6]`, matching
/// `ValueV2::TAG_SSO_BASE` when adding `16` (`payload = 0`).
pub const JIT_TAG_SSO_STR: i64 = 4;

/// Fixed-layout result written by every Tier-1 JIT entry function.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct JitExecResult {
    pub status: u64,
    pub ret_tag: i64,
    pub ret_bits: i64,
    pub deopt_id: u64,
}

/// Maximum local + operand stack slots supported by Tier-1 scalar lowering.
pub const MAX_JIT_SLOTS: usize = 48;
/// Maximum parameter count supported by Tier-1 scalar lowering.
pub const MAX_JIT_ARITY: usize = 8;

/// Tier-1 JIT execution policy (`--jit[=off|auto|eager]` / `spid3r.ini` `jit.enabled`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum JitMode {
    #[default]
    Off,
    Auto,
    Eager,
}

impl JitMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "false" | "0" => Some(JitMode::Off),
            "auto" | "on" | "true" | "1" => Some(JitMode::Auto),
            "eager" => Some(JitMode::Eager),
            _ => None,
        }
    }
}

/// Default hot-function call threshold before Tier-1 JIT compiles in `JitMode::Auto`.
pub const DEFAULT_THRESHOLD_CALLS: u32 = 16_000;
/// Default hot-loop back-edge threshold before Tier-1 Loop-OSR compiles in `JitMode::Auto`.
pub const DEFAULT_THRESHOLD_OSR: u32 = 16_000;
/// Warm (LLVM already loaded) hot-function threshold in `JitMode::Auto`.
pub const WARM_THRESHOLD_CALLS: u32 = 2_048;
/// Warm (LLVM already loaded) hot-loop OSR threshold in `JitMode::Auto`.
pub const WARM_THRESHOLD_OSR: u32 = 8_192;
/// Warm threshold for tiny loop-free pure leaves once LLVM is already loaded.
pub const WARM_TINY_LEAF_CALLS: u32 = 4_096;

/// Runtime Tier-1 JIT settings resolved from `spid3r.ini` and CLI flags.
#[derive(Clone, Copy, Debug)]
pub struct JitConfig {
    pub mode: JitMode,
    pub threshold_calls: u32,
    pub threshold_osr: u32,
    pub code_cache_mb: usize,
}

impl Default for JitConfig {
    fn default() -> Self {
        Self {
            mode: JitMode::Auto,
            threshold_calls: DEFAULT_THRESHOLD_CALLS,
            threshold_osr: DEFAULT_THRESHOLD_OSR,
            code_cache_mb: 64,
        }
    }
}

impl JitConfig {
    pub fn from_snapshot(cfg: &crate::config::Config) -> Self {
        let mode = cfg
            .get("jit.enabled")
            .and_then(JitMode::parse)
            .unwrap_or(JitMode::Auto);
        let threshold_calls = cfg
            .get("jit.threshold_calls")
            .and_then(|s| s.trim().parse::<u32>().ok())
            .map(|n| n.max(1))
            .unwrap_or(DEFAULT_THRESHOLD_CALLS);
        let threshold_osr = cfg
            .get("jit.threshold_osr")
            .and_then(|s| s.trim().parse::<u32>().ok())
            .map(|n| n.max(1))
            .unwrap_or(DEFAULT_THRESHOLD_OSR);
        let code_cache_mb = cfg
            .get("jit.code_cache_mb")
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map(|n| n.clamp(1, 1024))
            .unwrap_or(64);
        Self {
            mode,
            threshold_calls,
            threshold_osr,
            code_cache_mb,
        }
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.mode != JitMode::Off
    }
}

/// Exact deoptimization metadata for one bailout or OSR-exit site inside Tier-1 native code.
#[derive(Clone, Copy, Debug)]
pub struct JitDeoptPoint {
    /// Original bytecode IP (`DecodedInst::orig_ip`) where Tier-0 resumes.
    pub orig_ip: u32,
    /// Number of live slots (`0..live_slots`) spilled to `out_tags`/`out_vals`.
    pub live_slots: u16,
    /// If a `GetGlobal` callee push was elided for a paired `Call`, restore
    /// `slots[slot_idx] = resolve_global(gidx)` before resuming Tier-0 at `orig_ip`.
    pub restore_callee: Option<(u16, u16)>,
    /// When `Some(pc)`, this is a normal Loop-OSR exit jumping directly to decoded
    /// instruction `pc` inside `Vm::run_decoded_loop` without leaving the fast loop.
    pub target_pc: Option<u32>,
}

/// Precondition verified in `Vm` before entering a compiled Tier-1 function or OSR loop.
#[derive(Clone, Copy, Debug)]
pub enum JitEntryGuard {
    /// Constant `gidx` must still resolve to this exact `VmFunc` (self-recursion).
    SelfGlobal { gidx: u16 },
    /// Constant `gidx` must still resolve to canonical builtin `string`.
    CanonicalStringGlobal { gidx: u16 },
    /// Constant `gidx` must still resolve to canonical builtin `len`.
    CanonicalLenGlobal { gidx: u16 },
    /// Constant `gidx` must still resolve to one of the 5 bitwise builtins (`0..=4`).
    BitwiseGlobal { gidx: u16, kind: u8 },
    /// Constant `gidx` must still resolve to this exact `VmFunc` pointer (inlined global call).
    GlobalVFunc { gidx: u16, func_ptr: usize },
}

/// Mapping from an instance field slot to a hoisted scalar slot inside an OSR loop.
#[derive(Clone, Copy, Debug)]
pub struct OsrHoistedField {
    pub field_idx: u16,
    pub jit_slot: u16,
}

/// Monomorphic `VInstance` receiver whose scalar fields are hoisted across an OSR loop
/// for speculative leaf method inlining (`InvokeLocal0`).
#[derive(Clone, Debug)]
pub struct OsrHoistedInstance {
    pub local_slot: u16,
    pub class_id: u64,
    pub fields: Vec<OsrHoistedField>,
}

/// Hoisted dense `VecStorage::Int/Float` local descriptor for Tier-1 Loop-OSR (`P3-4`).
#[derive(Clone, Copy, Debug)]
pub struct OsrHoistedVec {
    pub local_slot: u16,
    pub jit_slot: u16,
    pub writable: bool,
}

/// Hoisted ASCII `Value::Str` local descriptor for Tier-1 Loop-OSR (`P3-4`).
#[derive(Clone, Copy, Debug)]
pub struct OsrHoistedStr {
    pub local_slot: u16,
    pub jit_slot: u16,
}

/// Hoisted constant string-keyed `map["k"]` lookup guarded by `MapData.generation`.
#[derive(Debug)]
pub struct OsrHoistedMapKey {
    pub local_slot: u16,
    pub str_key_idx: u16,
    pub jit_slot: u16,
    pub cached_map_ptr: AtomicUsize,
    pub cached_gen: AtomicU64,
    pub cached_idx: std::sync::atomic::AtomicU32,
}

/// Hoisted loop-invariant container/string `len()` slot for Tier-1 Loop-OSR.
#[derive(Clone, Copy, Debug)]
pub struct OsrHoistedLen {
    pub local_slot: u16,
    pub jit_slot: u16,
}

/// Tier-up cost-model decision for one Loop-OSR candidate under `JitMode::Auto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsrTierDecision {
    /// Known remaining work is below compile amortization cost; stay in Tier-0.
    Skip,
    /// Trip count could not be estimated statically; defer to time/work-units fallback.
    Unknown,
    /// Worth compiling asynchronously on the background JIT worker.
    CompileBg,
    /// Remaining work is huge (>= 3x compile cost); compile synchronously now to avoid
    /// burning Tier-0 cycles or fighting for CPU on single-core affinity.
    CompileSync,
}

/// Type-erased native JIT handle (`SRV-LINK1`): breaks the static `Drop` edge
/// from `Value::VFunc` -> `DecodedChunk` -> `OrcJitFn` -> `LLVMOrc*`, so
/// standalone Linux AOT executables never pull `libLLVM.so.*` into `DT_NEEDED`
/// when `Vm` / Tier-1 JIT code is dead-stripped by `--gc-sections`.
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
pub trait JitCodeHandle: std::fmt::Debug + Send + Sync {
    #[allow(clippy::too_many_arguments)]
    fn call(
        &self,
        in_tags: &[i64],
        in_vals: &[i64],
        out_tags: &mut [i64],
        out_vals: &mut [i64],
        poll_counter: &mut u64,
        poll_limit: u64,
        depth: u64,
        max_depth: u64,
    ) -> JitExecResult;
}

#[cfg(feature = "native")]
impl JitCodeHandle for crate::native::llvm::orc::OrcJitFn {
    #[inline]
    fn call(
        &self,
        in_tags: &[i64],
        in_vals: &[i64],
        out_tags: &mut [i64],
        out_vals: &mut [i64],
        poll_counter: &mut u64,
        poll_limit: u64,
        depth: u64,
        max_depth: u64,
    ) -> JitExecResult {
        crate::native::llvm::orc::OrcJitFn::call(
            self,
            in_tags,
            in_vals,
            out_tags,
            out_vals,
            poll_counter,
            poll_limit,
            depth,
            max_depth,
        )
    }
}

/// Compiled Tier-1 Loop-OSR native entry + deopt/exit side-table (`Phase 4`).
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
#[derive(Debug)]
pub struct CompiledOsrLoop {
    pub native: Arc<dyn JitCodeHandle>,
    pub header_pc: usize,
    pub header_depth: usize,
    pub max_slots: usize,
    pub read_mask: u64,
    pub write_mask: u64,
    pub hoisted_instance: Option<OsrHoistedInstance>,
    pub hoisted_vecs: Vec<OsrHoistedVec>,
    pub hoisted_strs: Vec<OsrHoistedStr>,
    pub hoisted_map_keys: Vec<OsrHoistedMapKey>,
    pub hoisted_lens: Vec<OsrHoistedLen>,
    pub deopt_points: Vec<JitDeoptPoint>,
    pub guards: Vec<JitEntryGuard>,
}

#[cfg(not(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64"))))]
#[derive(Debug)]
pub struct CompiledOsrLoop {
    pub header_pc: usize,
    pub header_depth: usize,
    pub max_slots: usize,
    pub read_mask: u64,
    pub write_mask: u64,
    pub hoisted_instance: Option<OsrHoistedInstance>,
    pub hoisted_vecs: Vec<OsrHoistedVec>,
    pub hoisted_strs: Vec<OsrHoistedStr>,
    pub hoisted_map_keys: Vec<OsrHoistedMapKey>,
    pub hoisted_lens: Vec<OsrHoistedLen>,
    pub deopt_points: Vec<JitDeoptPoint>,
    pub guards: Vec<JitEntryGuard>,
}

/// Cached Loop-OSR compilation status attached to `DecodedChunk::osr_entries`.
#[derive(Debug)]
pub enum OsrCacheSlot {
    Compiled(Arc<CompiledOsrLoop>),
    Ineligible,
}

/// Compiled Tier-1 native entry + deopt side-table cached on `DecodedChunk`.
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
#[derive(Debug)]
pub struct CompiledJitFn {
    pub native: Arc<dyn JitCodeHandle>,
    pub arity: usize,
    pub max_slots: usize,
    pub deopt_points: Vec<JitDeoptPoint>,
    pub guards: Vec<JitEntryGuard>,
}

#[cfg(not(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64"))))]
#[derive(Debug)]
pub struct CompiledJitFn {
    pub arity: usize,
    pub max_slots: usize,
    pub deopt_points: Vec<JitDeoptPoint>,
    pub guards: Vec<JitEntryGuard>,
}

/// Cached compilation status attached to `DecodedChunk`.
#[derive(Debug)]
pub enum JitCacheSlot {
    Compiled(Arc<CompiledJitFn>),
    Ineligible,
}

#[cfg(test)]
thread_local! {
    static INJECT_ADD_FAULT_FOR_TEETH_PROOF: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Test-only GR-4 teeth-proof fault injector (thread-local so parallel tests never
/// race): makes Tier-1 `Add` add `+1` so differential parity harnesses can be proven
/// RED and then restored GREEN.
#[cfg(test)]
pub fn set_teeth_proof_fault(enabled: bool) {
    INJECT_ADD_FAULT_FOR_TEETH_PROOF.with(|c| c.set(enabled));
}

#[cfg(all(test, feature = "native"))]
#[inline]
fn teeth_fault_active() -> bool {
    INJECT_ADD_FAULT_FOR_TEETH_PROOF.with(|c| c.get())
}

#[cfg(all(not(test), feature = "native"))]
#[inline]
const fn teeth_fault_active() -> bool {
    false
}

/// Encode a scalar `Value` into `(tag, bits)` for the Tier-1 JIT ABI.
/// Returns `None` for non-scalar values (strings, lists, objects, etc.).
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
#[inline]
pub fn encode_scalar(v: &Value) -> Option<(i64, i64)> {
    match v {
        Value::Null => Some((JIT_TAG_NULL, 0)),
        Value::Bool(b) => Some((JIT_TAG_BOOL, i64::from(*b))),
        Value::Int(i) => Some((JIT_TAG_INT, *i)),
        Value::Float(f) => Some((JIT_TAG_FLOAT, f.to_bits() as i64)),
        _ => None,
    }
}

/// Pack a `<= 7`-byte ASCII string into the inline `JIT_TAG_SSO_STR` bit layout.
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
#[inline]
pub fn encode_sso_str_bits(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() > 7 || !bytes.is_ascii() {
        return None;
    }
    let mut buf = [0u8; 8];
    buf[0] = bytes.len() as u8;
    buf[1..1 + bytes.len()].copy_from_slice(bytes);
    Some(i64::from_le_bytes(buf))
}

/// Encode a scalar or `<= 7`-byte ASCII SSO string for ORC Tier-1 OSR entry.
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
#[inline]
pub fn encode_scalar_or_sso(v: &Value) -> Option<(i64, i64)> {
    match v {
        Value::Str(s) if s.is_ascii_fast() && s.len() <= 7 => {
            encode_sso_str_bits(s.as_str()).map(|bits| (JIT_TAG_SSO_STR, bits))
        }
        _ => encode_scalar(v),
    }
}

/// Decode a `(tag, bits)` pair produced by Tier-1 JIT back into a `Value`.
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
#[inline]
pub fn decode_scalar(tag: i64, bits: i64) -> Value {
    match tag {
        JIT_TAG_BOOL => Value::Bool(bits != 0),
        JIT_TAG_INT => Value::Int(bits),
        JIT_TAG_FLOAT => Value::Float(f64::from_bits(bits as u64)),
        JIT_TAG_SSO_STR => {
            let buf = bits.to_le_bytes();
            let len = (buf[0] as usize).min(7);
            if len == 0 {
                Value::Str(crate::value::ThinArcStr::empty())
            } else if len == 1 {
                Value::Str(crate::value::ThinArcStr::from_char(buf[1] as char))
            } else if let Ok(s) = std::str::from_utf8(&buf[1..1 + len]) {
                Value::Str(crate::value::ThinArcStr::from(s))
            } else {
                Value::Null
            }
        }
        _ => Value::Null,
    }
}

/// Maximum decoded instructions in a loop-free pure leaf before Tier-0 standalone
/// promotion becomes eligible under `JitMode::Auto` (`P3-2`).
pub const TINY_LEAF_MAX_INSTS: usize = 24;

/// Whether `LLVM-C.dll` / native JIT backend is already initialized in-process without
/// triggering a cold `LoadLibraryW` (`P3-3`).
#[inline]
pub fn is_llvm_loaded() -> bool {
    #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
    {
        crate::native::llvm::orc::is_llvm_loaded()
    }
    #[cfg(all(not(feature = "native"), feature = "jit-x86", target_arch = "x86_64"))]
    {
        true
    }
    #[cfg(not(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    )))]
    {
        false
    }
}

/// True when a chunk is a small, loop-free pure scalar leaf better served by Tier-0
/// `exec_pure_leaf_slice` (~10-15 ns) than standalone Tier-1 JIT entrypoints (`P3-2`).
#[inline]
pub fn is_tiny_loop_free_leaf(dec: &DecodedChunk) -> bool {
    dec.is_pure_leaf && dec.osr_entries.is_empty() && dec.insts.len() <= TINY_LEAF_MAX_INSTS
}

/// Zero-LLVM static preflight for function-level Tier-1 JIT eligibility (`P3-1`/`P3-2`).
pub fn is_chunk_eligible(
    _chunk: &Chunk,
    _dec: &DecodedChunk,
    _fn_name: Option<&str>,
    _arity: usize,
    _mode: JitMode,
) -> bool {
    #[cfg(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    ))]
    {
        if _mode == JitMode::Auto && is_tiny_loop_free_leaf(_dec) && !is_llvm_loaded() {
            return false;
        }
        analyze_chunk(_chunk, _dec, _fn_name, _arity).is_some()
    }
    #[cfg(not(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    )))]
    {
        false
    }
}

/// Evaluate whether a hot Loop-OSR candidate is worth compiling under `JitMode::Auto`
/// by estimating remaining iterations from live frame slots and comparing against
/// cold/warm LLVM compile cost.
#[cfg(any(
    all(feature = "native", not(target_arch = "wasm32")),
    all(feature = "jit-x86", target_arch = "x86_64")
))]
pub fn evaluate_osr_cost_model(
    _chunk: &Chunk,
    dec: &DecodedChunk,
    header_pc: usize,
    slots: &[Value],
    llvm_loaded: bool,
) -> OsrTierDecision {
    if header_pc >= dec.insts.len() {
        return OsrTierDecision::Skip;
    }
    let mut loop_end_pc = None;
    for (pc, ins) in dec.insts.iter().enumerate().skip(header_pc) {
        let is_cmp_jump_str = ins.op == DecodedOp::CmpEqStrIndexLocal && (ins.aux & 2) != 0;
        if (is_cmp_jump_str
            || matches!(
                ins.op,
                DecodedOp::Jump
                    | DecodedOp::JumpIfFalse
                    | DecodedOp::JumpIfTrue
                    | DecodedOp::Loop
                    | DecodedOp::IncCmpJumpLocal
                    | DecodedOp::AddLocalIncCmpJump
                    | DecodedOp::IncMulCmpJumpLocal
                    | DecodedOp::CmpJumpLocal2
                    | DecodedOp::CmpJumpLocalConst
                    | DecodedOp::MulCmpJumpLocal3
                    | DecodedOp::ModEqZeroJump
                    | DecodedOp::CallGlobal1CmpConstJump
            ))
            && ins.d as usize == header_pc
        {
            loop_end_pc = Some(pc);
        }
    }
    let Some(end_pc) = loop_end_pc else {
        return OsrTierDecision::Skip;
    };
    let body_len = end_pc + 1 - header_pc;
    let mut iter_cost_ns: u64 = 0;
    let mut touches_collections_or_fields = false;
    for ins in &dec.insts[header_pc..=end_pc] {
        if matches!(
            ins.op,
            DecodedOp::IndexGet
                | DecodedOp::IndexGetLocal2
                | DecodedOp::IndexGetLocalConst
                | DecodedOp::IndexSetLocal3
                | DecodedOp::IndexSetLocalPop
                | DecodedOp::IndexSetLocalConst
                | DecodedOp::IndexAugLocal
                | DecodedOp::AddLocalIndexGet2
                | DecodedOp::AddLocalMulIndex2
                | DecodedOp::FieldGetLocal
                | DecodedOp::FieldSetLocalPop
                | DecodedOp::FieldAugLocalPop
                | DecodedOp::CmpEqStrIndexLocal
        ) {
            touches_collections_or_fields = true;
        }
        iter_cost_ns = iter_cost_ns.saturating_add(match ins.op {
            DecodedOp::AddLocalIncCmpJump => 5,
            DecodedOp::InvokeLocal0
            | DecodedOp::InvokeLocal1
            | DecodedOp::Invoke
            | DecodedOp::Call
            | DecodedOp::CallGlobal1
            | DecodedOp::CallGlobal1CmpConstJump => 42,
            DecodedOp::IndexGet
            | DecodedOp::IndexGetLocal2
            | DecodedOp::IndexGetLocalConst
            | DecodedOp::IndexSetLocal3
            | DecodedOp::IndexSetLocalPop
            | DecodedOp::IndexSetLocalConst
            | DecodedOp::IndexAugLocal
            | DecodedOp::AddLocalIndexGet2
            | DecodedOp::AddLocalMulIndex2
            | DecodedOp::FieldGetLocal
            | DecodedOp::FieldSetLocalPop
            | DecodedOp::FieldAugLocalPop
            | DecodedOp::CmpEqStrIndexLocal
            | DecodedOp::Len
            | DecodedOp::InvokeLenLocal
            | DecodedOp::AddLocalLen => 18,
            DecodedOp::GetGlobal => 12,
            _ => 5,
        });
    }
    iter_cost_ns = iter_cost_ns.max(5);

    let int_at = |s: usize| -> Option<i64> {
        match slots.get(s) {
            Some(Value::Int(i)) => Some(*i),
            _ => None,
        }
    };
    let end_ins = dec.insts[end_pc];
    let remaining_iters: Option<u64> = match end_ins.op {
        DecodedOp::AddLocalIncCmpJump => {
            let lim_is_const = (end_ins.aux & 1) != 0;
            let cmp = CmpKind::from_u8(end_ins.aux >> 2);
            let cur_i = int_at(end_ins.b as usize);
            let lim = if lim_is_const {
                dec.int_consts.get(end_ins.c as usize).copied()
            } else {
                int_at(end_ins.c as usize)
            };
            match (cur_i, lim, cmp) {
                (Some(ci), Some(l), CmpKind::Lt | CmpKind::Le) => {
                    Some((l.saturating_sub(ci)).max(0) as u64)
                }
                _ => None,
            }
        }
        DecodedOp::IncCmpJumpLocal => {
            let lim_is_const = (end_ins.aux & 1) != 0;
            let cmp = CmpKind::from_u8(end_ins.aux >> 2);
            let step = dec.int_consts.get(end_ins.b as usize).copied().unwrap_or(0);
            let cur_i = int_at(end_ins.a as usize);
            let lim = if lim_is_const {
                dec.int_consts.get(end_ins.c as usize).copied()
            } else {
                int_at(end_ins.c as usize)
            };
            match (cur_i, lim) {
                (Some(ci), Some(l)) if step > 0 && matches!(cmp, CmpKind::Lt | CmpKind::Le) => {
                    Some(((l.saturating_sub(ci)).max(0) as u64) / (step as u64))
                }
                (Some(ci), Some(l)) if step < 0 && matches!(cmp, CmpKind::Gt | CmpKind::Ge) => {
                    Some(((ci.saturating_sub(l)).max(0) as u64) / step.unsigned_abs())
                }
                _ => None,
            }
        }
        DecodedOp::IncMulCmpJumpLocal => {
            match (int_at(end_ins.a as usize), int_at(end_ins.c as usize)) {
                (Some(cur_d), Some(lim)) if lim >= 0 => {
                    let isqrt = (lim as f64).sqrt() as i64;
                    Some((isqrt.saturating_sub(cur_d)).max(0) as u64)
                }
                _ => None,
            }
        }
        DecodedOp::CmpJumpLocal2 => {
            let cmp = CmpKind::from_u8(end_ins.aux >> 1);
            match (int_at(end_ins.a as usize), int_at(end_ins.b as usize), cmp) {
                (Some(a), Some(b), CmpKind::Lt | CmpKind::Le | CmpKind::Gt | CmpKind::Ge) => {
                    Some(b.abs_diff(a))
                }
                _ => None,
            }
        }
        DecodedOp::CmpJumpLocalConst => {
            let cmp = CmpKind::from_u8(end_ins.aux >> 1);
            match (
                int_at(end_ins.a as usize),
                dec.int_consts.get(end_ins.b as usize).copied(),
                cmp,
            ) {
                (Some(a), Some(b), CmpKind::Lt | CmpKind::Le | CmpKind::Gt | CmpKind::Ge) => {
                    Some(b.abs_diff(a))
                }
                _ => None,
            }
        }
        _ => {
            // Check loop header comparison when the back-edge is unconditional Jump/Loop.
            let hdr_ins = dec.insts[header_pc];
            match hdr_ins.op {
                DecodedOp::CmpJumpLocal2 => {
                    let cmp = CmpKind::from_u8(hdr_ins.aux >> 1);
                    match (int_at(hdr_ins.a as usize), int_at(hdr_ins.b as usize), cmp) {
                        (
                            Some(a),
                            Some(b),
                            CmpKind::Lt | CmpKind::Le | CmpKind::Gt | CmpKind::Ge,
                        ) => Some(b.abs_diff(a)),
                        _ => None,
                    }
                }
                DecodedOp::CmpJumpLocalConst => {
                    let cmp = CmpKind::from_u8(hdr_ins.aux >> 1);
                    match (
                        int_at(hdr_ins.a as usize),
                        dec.int_consts.get(hdr_ins.b as usize).copied(),
                        cmp,
                    ) {
                        (
                            Some(a),
                            Some(b),
                            CmpKind::Lt | CmpKind::Le | CmpKind::Gt | CmpKind::Ge,
                        ) => Some(b.abs_diff(a)),
                        _ => None,
                    }
                }
                _ => None,
            }
        }
    };

    let compile_cost_ns: u64 = if llvm_loaded {
        2_000_000u64.saturating_add((body_len as u64).saturating_mul(80_000))
    } else {
        30_000_000u64.saturating_add((body_len as u64).saturating_mul(150_000))
    };

    if let Some(rem) = remaining_iters {
        // BUG-007: skip tiny collection/field trips where lock/marshal overhead
        // outweighs Tier-1 execution (e.g. `levenshtein.matrix` short strings).
        if rem < 32 && touches_collections_or_fields {
            return OsrTierDecision::Skip;
        }
        // BUG-007: promote hot nested inner loops whose single trip is too short
        // to amortize LLVM cold-load cost on its own, using cumulative back-edges.
        let backedges = dec.feedback.backedges();
        if rem >= 64 && backedges >= 131_072 {
            return if backedges >= 524_288 && rem >= 256 {
                OsrTierDecision::CompileSync
            } else {
                OsrTierDecision::CompileBg
            };
        }
        let est_rem_ns = rem.saturating_mul(iter_cost_ns);
        if est_rem_ns < compile_cost_ns {
            OsrTierDecision::Skip
        } else if est_rem_ns >= compile_cost_ns.saturating_mul(3) {
            OsrTierDecision::CompileSync
        } else {
            OsrTierDecision::CompileBg
        }
    } else if llvm_loaded {
        OsrTierDecision::CompileBg
    } else {
        OsrTierDecision::Unknown
    }
}

/// Zero-LLVM static preflight for Tier-1 Loop-OSR eligibility at `header_pc` (`P3-1`).
pub fn is_osr_eligible(
    _chunk: &Chunk,
    _dec: &DecodedChunk,
    _header_pc: usize,
    _header_depth: usize,
) -> bool {
    #[cfg(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    ))]
    {
        if _header_depth > MAX_JIT_SLOTS || _header_pc >= _dec.insts.len() {
            return false;
        }
        let mut loop_end_pc = None;
        for (pc, ins) in _dec.insts.iter().enumerate().skip(_header_pc) {
            let is_cmp_jump_str = ins.op == DecodedOp::CmpEqStrIndexLocal && (ins.aux & 2) != 0;
            if (is_cmp_jump_str
                || matches!(
                    ins.op,
                    DecodedOp::Jump
                        | DecodedOp::JumpIfFalse
                        | DecodedOp::JumpIfTrue
                        | DecodedOp::Loop
                        | DecodedOp::IncCmpJumpLocal
                        | DecodedOp::AddLocalIncCmpJump
                        | DecodedOp::IncMulCmpJumpLocal
                        | DecodedOp::CmpJumpLocal2
                        | DecodedOp::CmpJumpLocalConst
                        | DecodedOp::MulCmpJumpLocal3
                        | DecodedOp::ModEqZeroJump
                        | DecodedOp::CallGlobal1CmpConstJump
                ))
                && ins.d as usize == _header_pc
            {
                loop_end_pc = Some(pc);
            }
        }
        let Some(end_pc) = loop_end_pc else {
            return false;
        };
        let end_pc_excl = end_pc + 1;
        if end_pc_excl - _header_pc > 256 {
            return false;
        }
        for ins in &_dec.insts[_header_pc..end_pc_excl] {
            if matches!(
                ins.op,
                DecodedOp::Return
                    | DecodedOp::ReturnLocal
                    | DecodedOp::ReturnTrue
                    | DecodedOp::ReturnFalse
            ) {
                return false;
            }
            let supported = is_supported_op(_chunk, *ins)
                || matches!(
                    ins.op,
                    DecodedOp::FieldGetLocal
                        | DecodedOp::FieldSetLocalPop
                        | DecodedOp::FieldAugLocalPop
                        | DecodedOp::Invoke
                        | DecodedOp::InvokeLocal0
                        | DecodedOp::InvokeLocal1
                        | DecodedOp::IndexGet
                        | DecodedOp::IndexGetLocal2
                        | DecodedOp::IndexGetLocalConst
                        | DecodedOp::IndexSetLocal3
                        | DecodedOp::IndexSetLocalPop
                        | DecodedOp::IndexAugLocal
                        | DecodedOp::AddLocalIndexGet2
                        | DecodedOp::AddLocalMulIndex2
                        | DecodedOp::InvokeLenLocal
                        | DecodedOp::AddLocalLen
                        | DecodedOp::Len
                        | DecodedOp::CmpEqStrIndexLocal
                )
                || (ins.op == DecodedOp::IndexSetLocalConst && ins.aux == 2)
                || (matches!(ins.op, DecodedOp::Const | DecodedOp::ConstSetLocal)
                    && matches!(
                        _chunk.constants.get(if ins.op == DecodedOp::Const {
                            ins.a as usize
                        } else {
                            ins.b as usize
                        }),
                        Some(Value::Str(s)) if s.is_ascii_fast() && s.len() <= 7
                    ));
            if !supported {
                return false;
            }
        }
        true
    }
    #[cfg(not(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    )))]
    {
        false
    }
}

/// Whether Tier-1 ORC v2 LLJIT or `jit-x86` is available on this build and host.
#[inline]
pub fn is_available() -> bool {
    #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
    {
        crate::native::llvm::orc::is_available()
    }
    #[cfg(all(not(feature = "native"), feature = "jit-x86", target_arch = "x86_64"))]
    {
        super::jit_x86_64::is_available()
    }
    #[cfg(not(any(
        all(feature = "native", not(target_arch = "wasm32")),
        all(feature = "jit-x86", target_arch = "x86_64")
    )))]
    {
        false
    }
}

/// Recognized 2-arg bitwise native call inside a decoded chunk.
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub(super) struct BitwiseCallSite {
    pub kind: u8,
    pub gidx: u16,
}

/// Pre-pass static stack-depth & eligibility analysis for one `DecodedChunk`.
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
#[allow(dead_code)]
pub(super) struct Analysis {
    pub depths: Vec<Option<usize>>,
    pub max_slots: usize,
    pub guards: Vec<JitEntryGuard>,
    /// Maps `pc` of a `GetGlobal` that feeds a recognized 2-arg bitwise `Call`
    /// or self-recursive `Call` so we can lower them without heap globals.
    pub self_call_pcs: Vec<(usize, u8, u16)>,
    pub bitwise_call_pcs: Vec<(usize, BitwiseCallSite)>,
}

#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
pub(super) fn bitwise_kind_of_name(name: &str) -> Option<u8> {
    match name {
        "bit_and" => Some(0),
        "bit_or" => Some(1),
        "bit_xor" => Some(2),
        "shl" => Some(3),
        "shr" => Some(4),
        _ => None,
    }
}

/// Maximum decoded instructions in a single function eligible for Tier-1 JIT
/// compilation (`J2/J5`: raised from 512 to 2048 so medium hot functions promote
/// while keeping ORC compile time bounded).
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
const MAX_JIT_INSTS: usize = 2048;

#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
fn jit_trace_enabled() -> bool {
    if std::env::var_os("SPID3R_JIT_TRACE").is_some_and(|v| !v.is_empty() && v != "0") {
        return true;
    }
    crate::config::snapshot().bool_of("debug.enabled")
}

#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
fn jit_trace(msg: impl std::fmt::Display) {
    if jit_trace_enabled() {
        let line = format!("[jit] {}", msg);
        crate::logging::record("jit", &line);
        eprintln!("{}", line);
    }
}

#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
pub(super) fn analyze_chunk(
    chunk: &Chunk,
    dec: &DecodedChunk,
    fn_name: Option<&str>,
    arity: usize,
) -> Option<Analysis> {
    if arity > MAX_JIT_ARITY || dec.insts.is_empty() || dec.insts.len() > MAX_JIT_INSTS {
        if dec.insts.len() > MAX_JIT_INSTS {
            jit_trace(format_args!(
                "skip fn '{}': {} insts exceeds MAX_JIT_INSTS ({})",
                fn_name.unwrap_or("<anon>"),
                dec.insts.len(),
                MAX_JIT_INSTS
            ));
        }
        return None;
    }

    let n = dec.insts.len();
    // Identify jump targets so pattern matching never spans a jump target.
    let mut is_target = vec![false; n];
    for inst in &dec.insts {
        if matches!(
            inst.op,
            DecodedOp::Jump
                | DecodedOp::JumpIfFalse
                | DecodedOp::JumpIfTrue
                | DecodedOp::Loop
                | DecodedOp::IncCmpJumpLocal
                | DecodedOp::AddLocalIncCmpJump
                | DecodedOp::IncMulCmpJumpLocal
                | DecodedOp::CmpJumpLocal2
                | DecodedOp::CmpJumpLocalConst
                | DecodedOp::MulCmpJumpLocal3
                | DecodedOp::ModEqZeroJump
                | DecodedOp::CallGlobal1CmpConstJump
        ) {
            let t = inst.d as usize;
            if t >= n {
                return None;
            }
            is_target[t] = true;
        }
    }

    // Track `GetGlobal` instructions that are immediately followed by args + `Call`
    // for self-recursion (`fn_name(a, ...)`) or 2-arg bitwise builtins.
    let mut guards: Vec<JitEntryGuard> = Vec::new();
    let mut push_guard = |g: JitEntryGuard| {
        let exists = guards.iter().any(|x| match (x, g) {
            (JitEntryGuard::SelfGlobal { gidx: a }, JitEntryGuard::SelfGlobal { gidx: b }) => {
                *a == b
            }
            (
                JitEntryGuard::CanonicalStringGlobal { gidx: a },
                JitEntryGuard::CanonicalStringGlobal { gidx: b },
            ) => *a == b,
            (
                JitEntryGuard::BitwiseGlobal { gidx: a, kind: ka },
                JitEntryGuard::BitwiseGlobal { gidx: b, kind: kb },
            ) => *a == b && *ka == kb,
            _ => false,
        });
        if !exists {
            guards.push(g);
        }
    };

    let mut self_call_pcs: Vec<(usize, u8, u16)> = Vec::new();
    let mut bitwise_call_pcs: Vec<(usize, BitwiseCallSite)> = Vec::new();
    let mut skip_getglobal_pcs: Vec<usize> = Vec::new();

    // First pass: verify every opcode is supported and record guard requirements.
    // Also detect `[GetGlobal gidx] ... [Call argc]` when `GetGlobal` pushes a
    // self-recursive or bitwise callee cleanly (no internal targets across simple arg evals).
    let mut depths: Vec<Option<usize>> = vec![None; n];
    let mut worklist: Vec<(usize, usize)> = vec![(0, arity)];
    let mut max_slots = arity;

    // Also track which stack slot (if any) holds an unresolved global callee from `GetGlobal`
    // for the straight-line call patterns `GetGlobal; <arg0>; [<arg1>;] Call`.
    // Keep a simple per-pc `GetGlobal -> Call` map resolved via abstract stack simulation.
    let mut pending_globals: Vec<Option<(usize, u16, String)>> = vec![None; MAX_JIT_SLOTS];
    let _ = &mut pending_globals;

    // Pre-scan simple `GetGlobal g` -> `Call argc` patterns in basic blocks.
    // We simulate a tiny value-source stack per straight-line run to pair `GetGlobal` with `Call`.
    {
        let mut pc = 0usize;
        let mut callee_stack: Vec<Option<(usize, u16, String)>> = Vec::new();
        while pc < n {
            if is_target[pc] {
                callee_stack.clear();
            }
            let inst = dec.insts[pc];
            match inst.op {
                DecodedOp::GetGlobal => {
                    let gname = match chunk.constants.get(inst.a as usize) {
                        Some(Value::Str(s)) => s.as_ref().to_string(),
                        _ => return None,
                    };
                    callee_stack.push(Some((pc, inst.a, gname)));
                }
                DecodedOp::Call => {
                    let argc = inst.aux as usize;
                    if callee_stack.len() < argc + 1 {
                        return None;
                    }
                    let callee_pos = callee_stack.len() - 1 - argc;
                    let entry = callee_stack[callee_pos].clone()?;
                    callee_stack.truncate(callee_pos);
                    callee_stack.push(None);
                    let (gg_pc, gidx, gname) = entry;
                    if fn_name.is_some_and(|n| n == gname.as_str()) && argc == arity {
                        skip_getglobal_pcs.push(gg_pc);
                        self_call_pcs.push((pc, inst.aux, gidx));
                        push_guard(JitEntryGuard::SelfGlobal { gidx });
                    } else if argc == 2 {
                        let kind = bitwise_kind_of_name(&gname)?;
                        skip_getglobal_pcs.push(gg_pc);
                        bitwise_call_pcs.push((pc, BitwiseCallSite { kind, gidx }));
                        push_guard(JitEntryGuard::BitwiseGlobal { gidx, kind });
                    } else {
                        return None;
                    }
                }
                DecodedOp::CallGlobal1 => {
                    let gname = match chunk.constants.get(inst.a as usize) {
                        Some(Value::Str(s)) => s.as_ref(),
                        _ => return None,
                    };
                    if fn_name.is_some_and(|n| n == gname) && arity == 1 {
                        push_guard(JitEntryGuard::SelfGlobal { gidx: inst.a });
                        callee_stack.push(None);
                    } else {
                        return None;
                    }
                }
                DecodedOp::CallGlobal1CmpConstJump => {
                    push_guard(JitEntryGuard::CanonicalStringGlobal { gidx: inst.a });
                }
                _ => {
                    // Maintain approximate stack delta for straight-line callee pairing.
                    let (pop, push) = stack_effect(inst);
                    if pop > callee_stack.len() {
                        callee_stack.clear();
                    } else {
                        callee_stack.truncate(callee_stack.len() - pop);
                    }
                    for _ in 0..push {
                        callee_stack.push(None);
                    }
                    if matches!(
                        inst.op,
                        DecodedOp::Jump
                            | DecodedOp::Loop
                            | DecodedOp::Return
                            | DecodedOp::ReturnLocal
                            | DecodedOp::ReturnTrue
                            | DecodedOp::ReturnFalse
                    ) {
                        callee_stack.clear();
                    }
                }
            }
            pc += 1;
        }
    }

    // Verify every `GetGlobal` in the chunk was paired with a recognized `Call`.
    for (pc, inst) in dec.insts.iter().enumerate() {
        if inst.op == DecodedOp::GetGlobal && !skip_getglobal_pcs.contains(&pc) {
            return None;
        }
    }

    // Worklist DFS to validate every reachable instruction and compute exact stack depths.
    while let Some((pc, depth)) = worklist.pop() {
        if pc >= n || depth > MAX_JIT_SLOTS {
            return None;
        }
        if let Some(prev) = depths[pc] {
            if prev != depth {
                return None;
            }
            continue;
        }
        depths[pc] = Some(depth);
        if depth > max_slots {
            max_slots = depth;
        }
        let inst = dec.insts[pc];
        if !is_supported_op(chunk, inst) {
            return None;
        }
        // Validate local slot indices against current stack depth.
        match inst.op {
            DecodedOp::GetLocal
            | DecodedOp::StrAppendMark
            | DecodedOp::SetLocal
            | DecodedOp::SetLocalPop
            | DecodedOp::ConstSetLocal
            | DecodedOp::ReturnLocal
            | DecodedOp::AddLocalConstPush
            | DecodedOp::SubLocalConstPush
            | DecodedOp::BinLocalConstPush
            | DecodedOp::CmpJumpLocalConst => {
                if (inst.a as usize) >= depth {
                    return None;
                }
            }
            DecodedOp::StrAppendStep | DecodedOp::StrAppendFinish => {
                if depth < 2 || (inst.a as usize) >= depth - 2 {
                    return None;
                }
            }
            DecodedOp::AddLocalConst | DecodedOp::SubLocalConst => {
                if (inst.a as usize) >= depth || (inst.b as usize) >= depth {
                    return None;
                }
            }
            DecodedOp::BinOpLocal2Set => {
                if (inst.a as usize) >= depth
                    || (inst.b as usize) >= depth
                    || (inst.c as usize) >= depth
                {
                    return None;
                }
            }
            DecodedOp::CmpJumpLocal2 | DecodedOp::ModEqZeroJump => {
                if (inst.a as usize) >= depth || (inst.b as usize) >= depth {
                    return None;
                }
            }
            DecodedOp::MulCmpJumpLocal3 => {
                if (inst.a as usize) >= depth
                    || (inst.b as usize) >= depth
                    || (inst.c as usize) >= depth
                {
                    return None;
                }
            }
            DecodedOp::IncCmpJumpLocal => {
                let lim_is_const = (inst.aux & 1) != 0;
                if (inst.a as usize) >= depth {
                    return None;
                }
                if !lim_is_const && (inst.c as usize) >= depth {
                    return None;
                }
            }
            DecodedOp::AddLocalIncCmpJump => {
                let lim_is_const = (inst.aux & 1) != 0;
                if (inst.a as usize) >= depth || (inst.b as usize) >= depth {
                    return None;
                }
                if !lim_is_const && (inst.c as usize) >= depth {
                    return None;
                }
            }
            DecodedOp::IncMulCmpJumpLocal => {
                if (inst.a as usize) >= depth || (inst.c as usize) >= depth {
                    return None;
                }
            }
            DecodedOp::CallGlobal1 | DecodedOp::CallGlobal1CmpConstJump
                if (inst.b as usize) >= depth =>
            {
                return None;
            }
            _ => {}
        }

        let (pop, push) = stack_effect(inst);
        if depth < pop {
            return None;
        }
        let next_depth = depth - pop + push;
        if next_depth > MAX_JIT_SLOTS {
            return None;
        }
        if next_depth > max_slots {
            max_slots = next_depth;
        }

        match inst.op {
            DecodedOp::Return
            | DecodedOp::ReturnLocal
            | DecodedOp::ReturnTrue
            | DecodedOp::ReturnFalse => {}
            DecodedOp::Jump | DecodedOp::Loop => {
                worklist.push((inst.d as usize, next_depth));
            }
            DecodedOp::JumpIfFalse
            | DecodedOp::JumpIfTrue
            | DecodedOp::IncCmpJumpLocal
            | DecodedOp::AddLocalIncCmpJump
            | DecodedOp::IncMulCmpJumpLocal
            | DecodedOp::CmpJumpLocal2
            | DecodedOp::CmpJumpLocalConst
            | DecodedOp::MulCmpJumpLocal3
            | DecodedOp::ModEqZeroJump
            | DecodedOp::CallGlobal1CmpConstJump => {
                worklist.push((inst.d as usize, next_depth));
                if pc + 1 < n {
                    worklist.push((pc + 1, next_depth));
                }
            }
            _ => {
                if pc + 1 < n {
                    worklist.push((pc + 1, next_depth));
                }
            }
        }
    }

    Some(Analysis {
        depths,
        max_slots: max_slots.max(arity),
        guards,
        self_call_pcs,
        bitwise_call_pcs,
    })
}

#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
pub(super) fn is_supported_op(chunk: &Chunk, inst: super::decode::DecodedInst) -> bool {
    match inst.op {
        DecodedOp::IntConst
        | DecodedOp::True
        | DecodedOp::False
        | DecodedOp::Null
        | DecodedOp::GetLocal
        | DecodedOp::StrAppendMark
        | DecodedOp::StrAppendStep
        | DecodedOp::StrAppendFinish
        | DecodedOp::SetLocal
        | DecodedOp::SetLocalPop
        | DecodedOp::AddLocalConst
        | DecodedOp::SubLocalConst
        | DecodedOp::AddLocalConstPush
        | DecodedOp::SubLocalConstPush
        | DecodedOp::BinLocalConstPush
        | DecodedOp::BinConstPush
        | DecodedOp::BinOpLocal2Set
        | DecodedOp::IncCmpJumpLocal
        | DecodedOp::AddLocalIncCmpJump
        | DecodedOp::IncMulCmpJumpLocal
        | DecodedOp::CmpJumpLocal2
        | DecodedOp::CmpJumpLocalConst
        | DecodedOp::MulCmpJumpLocal3
        | DecodedOp::ModEqZeroJump
        | DecodedOp::Add
        | DecodedOp::Sub
        | DecodedOp::Mul
        | DecodedOp::Div
        | DecodedOp::Mod
        | DecodedOp::Equal
        | DecodedOp::NotEqual
        | DecodedOp::Less
        | DecodedOp::LessEq
        | DecodedOp::Greater
        | DecodedOp::GreaterEq
        | DecodedOp::Not
        | DecodedOp::Neg
        | DecodedOp::Truthy
        | DecodedOp::Dup
        | DecodedOp::Dup2
        | DecodedOp::Pop
        | DecodedOp::Jump
        | DecodedOp::JumpIfFalse
        | DecodedOp::JumpIfTrue
        | DecodedOp::Loop
        | DecodedOp::Return
        | DecodedOp::ReturnLocal
        | DecodedOp::ReturnTrue
        | DecodedOp::ReturnFalse
        | DecodedOp::GetGlobal
        | DecodedOp::Call
        | DecodedOp::CallGlobal1
        | DecodedOp::CallGlobal1CmpConstJump => true,
        DecodedOp::Const => matches!(
            chunk.constants.get(inst.a as usize),
            Some(Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::Null)
        ),
        DecodedOp::ConstSetLocal => {
            inst.ext != u16::MAX
                || matches!(
                    chunk.constants.get(inst.b as usize),
                    Some(Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::Null)
                )
        }
        _ => false,
    }
}

#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
pub(super) fn stack_effect(inst: super::decode::DecodedInst) -> (usize, usize) {
    match inst.op {
        DecodedOp::IntConst
        | DecodedOp::Const
        | DecodedOp::True
        | DecodedOp::False
        | DecodedOp::Null
        | DecodedOp::GetLocal
        | DecodedOp::StrAppendMark
        | DecodedOp::GetGlobal
        | DecodedOp::Dup
        | DecodedOp::AddLocalConstPush
        | DecodedOp::SubLocalConstPush
        | DecodedOp::BinLocalConstPush
        | DecodedOp::CallGlobal1
        | DecodedOp::CallGlobalIndexGetLocal2
        | DecodedOp::IndexGetLocal2
        | DecodedOp::IndexGetLocalConst
        | DecodedOp::InvokeLenLocal
        | DecodedOp::Index2GetLocal3 => (0, 1),
        DecodedOp::IndexGet => (2, 1),
        DecodedOp::Len => (1, 1),
        DecodedOp::AddLocalIndexGet2 | DecodedOp::AddLocalMulIndex2 | DecodedOp::AddLocalLen => {
            (0, 0)
        }
        DecodedOp::CmpEqStrIndexLocal => {
            if (inst.aux & 2) != 0 {
                (0, 0)
            } else {
                (0, 1)
            }
        }
        DecodedOp::IndexSetLocalPop | DecodedOp::IndexSetLocalConst => (1, 0),
        DecodedOp::IndexAugLocal => {
            if (inst.aux >> 3) == 0 {
                (1, 0)
            } else {
                (0, 0)
            }
        }
        DecodedOp::Dup2 => (0, 2),
        DecodedOp::Pop
        | DecodedOp::SetLocalPop
        | DecodedOp::JumpIfFalse
        | DecodedOp::JumpIfTrue
        | DecodedOp::Return => (1, 0),
        DecodedOp::StrAppendFinish => (2, 0),
        DecodedOp::Add
        | DecodedOp::StrAppendStep
        | DecodedOp::Sub
        | DecodedOp::Mul
        | DecodedOp::Div
        | DecodedOp::Mod
        | DecodedOp::Equal
        | DecodedOp::NotEqual
        | DecodedOp::Less
        | DecodedOp::LessEq
        | DecodedOp::Greater
        | DecodedOp::GreaterEq => (2, 1),
        DecodedOp::Call => (inst.aux as usize + 1, 1),
        DecodedOp::IncCmpJumpLocal | DecodedOp::IncMulCmpJumpLocal => (inst.ext as usize, 0),
        DecodedOp::SetLocal
        | DecodedOp::ConstSetLocal
        | DecodedOp::AddLocalConst
        | DecodedOp::SubLocalConst
        | DecodedOp::BinConstPush
        | DecodedOp::BinOpLocal2Set
        | DecodedOp::CmpJumpLocal2
        | DecodedOp::AddLocalIncCmpJump
        | DecodedOp::CmpJumpLocalConst
        | DecodedOp::MulCmpJumpLocal3
        | DecodedOp::ModEqZeroJump
        | DecodedOp::CallGlobal1CmpConstJump
        | DecodedOp::IndexSetLocal3
        | DecodedOp::AddLocalMulIndex2D
        | DecodedOp::Not
        | DecodedOp::Neg
        | DecodedOp::Truthy
        | DecodedOp::Jump
        | DecodedOp::Loop
        | DecodedOp::ReturnLocal
        | DecodedOp::ReturnTrue
        | DecodedOp::ReturnFalse => (0, 0),
        _ => (0, 0),
    }
}

/// Compile a validated `DecodedChunk` to native machine code via LLVM 23 ORC v2 LLJIT.
/// Returns `None` if the chunk is outside the Tier-1 scalar subset or LLVM ORC is unavailable.
#[cfg(not(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64"))))]
pub fn compile_chunk(
    _chunk: &Chunk,
    _dec: &DecodedChunk,
    _fn_name: Option<&str>,
    _arity: usize,
    _code_cache_mb: usize,
) -> Option<Arc<CompiledJitFn>> {
    None
}

#[cfg(all(not(feature = "native"), feature = "jit-x86", target_arch = "x86_64"))]
pub fn compile_chunk(
    chunk: &Chunk,
    dec: &DecodedChunk,
    fn_name: Option<&str>,
    arity: usize,
    _code_cache_mb: usize,
) -> Option<Arc<CompiledJitFn>> {
    super::jit_x86_64::compile_chunk_x86(chunk, dec, fn_name, arity)
}

#[cfg(feature = "native")]
#[allow(clippy::large_enum_variant)]
enum IrInitMode<'a> {
    FuncEntry {
        arity: usize,
    },
    OsrLoop {
        header_pc: usize,
        header_depth: usize,
        active_mask: u64,
        /// COMP-02: bitmask of loop-invariant locals proven `int` once in the
        /// OSR pre-header (`entry_bb`) so per-iteration `guard_int` checks on
        /// them are eliminated.
        hoisted_int_mask: u64,
        hoisted_fields: &'a [OsrHoistedField],
        /// Direct `FieldGetLocal`/`FieldSetLocalPop`/`FieldAugLocalPop` sites
        /// inside the OSR loop mapped to `(pc, hoisted_jit_slot)`.
        direct_field_slots: &'a [(usize, u16)],
        /// `GetLocal` PCs skipped because they load the hoisted `VInstance`
        /// receiver for an inlined multi-arg `Invoke` site.
        skip_getlocal_pcs: &'a [usize],
        /// Precomputed rewind target `(orig_ip, live_slots)` for deopts inside
        /// pure pre-computed `IndexGet` spans (`P3-4`).
        rewind_deopts: &'a [(usize, u32, usize)],
        /// Hoisted dense `VecStorage::Int/Float` slots (`P3-4`).
        hoisted_vecs: &'a [OsrHoistedVec],
        /// Direct container ops mapped to `(pc, vec_jit_slot, gl_pc)` (`P3-4`).
        vec_op_slots: &'a [(usize, u16, usize)],
        /// Hoisted ASCII `Value::Str` slots (`P3-4`).
        hoisted_strs: &'a [OsrHoistedStr],
        /// `CmpEqStrIndexLocal` sites mapped to `(pc, s1_jit_slot, s2_jit_slot)` (`P3-4`).
        str_cmp_slots: &'a [(usize, u16, u16)],
        /// Hoisted constant string-keyed `map["k"]` slots (`Phase 2`).
        hoisted_map_keys: &'a [OsrHoistedMapKey],
        /// `IndexGetLocalConst(aux == 1)` mapped to `(pc, map_key_jit_slot)` (`Phase 2`).
        map_key_op_slots: &'a [(usize, u16)],
        /// Hoisted loop-invariant container/string `len()` slots (`Phase 2`).
        hoisted_lens: &'a [OsrHoistedLen],
        /// `InvokeLenLocal`/`AddLocalLen`/`Len`/canonical `len` `CallGlobal1` mapped to `(pc, len_jit_slot)`.
        len_op_slots: &'a [(usize, u16)],
        /// `AddLocalIndexGet2` mapped to `(pc, cont_jit_slot)`.
        add_idx_op_slots: &'a [(usize, u16)],
        /// `AddLocalMulIndex2` mapped to `(pc, la_jit_slot, lb_jit_slot)`.
        add_mul_idx_op_slots: &'a [(usize, u16, u16)],
        /// Active skipped-`GetGlobal` callee restore map `(pc, callee_pos, gidx)`
        /// so any deopt while evaluating arguments restores the callee slot.
        callee_restores: &'a [(usize, u16, u16)],
        exits: &'a [(usize, usize)],
    },
}

#[cfg(feature = "native")]
#[derive(Clone, Copy)]
struct InlinedGlobalIr {
    pc: usize,
    argc: u8,
    gidx: u16,
    fty: crate::native::llvm::orc::IrType,
    callee_fn: crate::native::llvm::orc::IrVal,
}

#[cfg(feature = "native")]
#[derive(Clone, Copy)]
enum InlinedMethodArgs {
    None,
    Local1(u16),
    Stack {
        receiver_pos: usize,
        argc: u8,
        rewind_orig_ip: u32,
    },
}

#[cfg(feature = "native")]
struct InlinedMethodPlan {
    pc: usize,
    method: OsrFnSnapshot,
    method_dec: Arc<DecodedChunk>,
    depths: Vec<Option<usize>>,
    max_slots: usize,
    /// How caller arguments reach the inlined method (`InvokeLocal0`,
    /// `InvokeLocal1`, or multi-arg `Invoke` with `0..=4` stack args).
    args: InlinedMethodArgs,
    /// `(method_name_cidx, outer_hoisted_jit_slot)`
    field_map: Vec<(u16, u16)>,
}

/// Immutable, lock-free function metadata snapshot for Tier-1 OSR lowering (`p7_5`).
/// Carries no `VmFunc`/`FastMutex` handles so background compilation stays isolated.
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
#[derive(Clone)]
pub struct OsrFnSnapshot {
    pub func_ptr: usize,
    pub arity: usize,
    pub min_arity: usize,
    pub own_upvalues: u8,
    pub has_upvalues: bool,
    pub chunk: Arc<Chunk>,
}

#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
impl OsrFnSnapshot {
    #[inline]
    pub fn from_vm_func(f: &crate::value::VmFunc, ptr: usize) -> Self {
        Self {
            func_ptr: ptr,
            arity: f.arity,
            min_arity: f.min_arity,
            own_upvalues: f.own_upvalues,
            has_upvalues: !f.upvalues.is_empty(),
            chunk: Arc::clone(&f.chunk),
        }
    }
}

/// Cached monomorphic invoke target `(class_id, fn_snapshot, field_map)`.
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
pub type OsrInvokeTarget = (
    u64,
    OsrFnSnapshot,
    Arc<std::collections::HashMap<String, usize>>,
);

/// Map of `(local_slot, method_const_idx)` to resolved `OsrInvokeTarget`.
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
pub type OsrInvokesMap = crate::value::collections::FxHashMap<(u16, u16), OsrInvokeTarget>;

/// Snapshot of resolved globals, receiver method targets, and field slots for async background OSR (`p7_5`).
#[cfg(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64")))]
#[derive(Clone)]
pub struct BgOsrSnapshot {
    pub globals: crate::value::collections::FxHashMap<u16, OsrFnSnapshot>,
    pub invokes: OsrInvokesMap,
    pub fields: crate::value::collections::FxHashMap<(u16, u16), (u64, u16)>,
}

#[cfg(feature = "native")]
#[allow(clippy::too_many_arguments)]
fn emit_ir_body(
    b: &mut crate::native::llvm::orc::OrcIrBuilder,
    fty: crate::native::llvm::orc::IrType,
    func: crate::native::llvm::orc::IrVal,
    chunk: &Chunk,
    dec: &DecodedChunk,
    depths: &[Option<usize>],
    self_call_pcs: &[(usize, u8, u16)],
    bitwise_call_pcs: &[(usize, BitwiseCallSite)],
    start_pc: usize,
    end_pc_excl: usize,
    max_slots: usize,
    init_mode: IrInitMode<'_>,
    inlined_globals: &[InlinedGlobalIr],
    inlined_methods: &[InlinedMethodPlan],
    deopt_points: &mut Vec<JitDeoptPoint>,
) -> bool {
    use crate::native::llvm::orc::{
        FCmp, ICmp, IrBlock, IrVal, OrcIrBuilder, JIT_STATUS_DEOPT, JIT_STATUS_RETURN,
        JIT_TAG_BOOL, JIT_TAG_FLOAT, JIT_TAG_INT, JIT_TAG_NULL,
    };

    let n = dec.insts.len();
    let entry_bb = b.append_block(func, "entry");

    // Pre-create one basic block per reachable `pc` in `[start_pc .. end_pc_excl)`.
    let mut pc_blocks: Vec<Option<IrBlock>> = vec![None; n];
    for pc in start_pc..end_pc_excl {
        if depths[pc].is_some() {
            pc_blocks[pc] = Some(b.append_block(func, &format!("pc_{pc}")));
        }
    }

    b.position_at_end(entry_bb);
    let in_tags = b.get_param(func, 0);
    let in_vals = b.get_param(func, 1);
    let out_tags = b.get_param(func, 2);
    let out_vals = b.get_param(func, 3);
    let poll_ptr = b.get_param(func, 4);
    let poll_limit = b.get_param(func, 5);
    let depth_arg = b.get_param(func, 6);
    let max_depth_arg = b.get_param(func, 7);
    let out_res = b.get_param(func, 8);

    // Allocate SSA-promotable slot pairs (`tag[s]`, `val[s]`) in entry block.
    let mut slot_tags: Vec<IrVal> = Vec::with_capacity(max_slots);
    let mut slot_vals: Vec<IrVal> = Vec::with_capacity(max_slots);
    let hoisted_slots: &[OsrHoistedField] = match init_mode {
        IrInitMode::FuncEntry { .. } => &[],
        IrInitMode::OsrLoop { hoisted_fields, .. } => hoisted_fields,
    };
    for s in 0..max_slots {
        let ta = b.alloca_i64(&format!("t{s}"));
        let va = b.alloca_i64(&format!("v{s}"));
        let load_from_in = match init_mode {
            IrInitMode::FuncEntry { arity } => s < arity,
            IrInitMode::OsrLoop {
                header_depth,
                active_mask,
                hoisted_fields,
                hoisted_vecs,
                hoisted_strs,
                hoisted_map_keys,
                hoisted_lens,
                ..
            } => {
                (s < header_depth && ((active_mask & (1u64 << s)) != 0))
                    || hoisted_fields.iter().any(|f| f.jit_slot as usize == s)
                    || hoisted_vecs.iter().any(|v| v.jit_slot as usize == s)
                    || hoisted_strs.iter().any(|st| st.jit_slot as usize == s)
                    || hoisted_map_keys.iter().any(|mk| mk.jit_slot as usize == s)
                    || hoisted_lens.iter().any(|hl| hl.jit_slot as usize == s)
            }
        };
        if load_from_in {
            let it = b.load_i64(b.gep_i64(in_tags, s as i64));
            let iv = b.load_i64(b.gep_i64(in_vals, s as i64));
            b.store(it, ta);
            b.store(iv, va);
        } else {
            b.store(b.const_i64(JIT_TAG_NULL), ta);
            b.store(b.const_i64(0), va);
        }
        slot_tags.push(ta);
        slot_vals.push(va);
    }

    // Pre-allocate scratch slots for helper IR & inlined leaf methods ONCE in `entry_bb`.
    let scratch_tr = b.alloca_i64("sc_tr");
    let scratch_lf = b.alloca_i64("sc_lf");
    let scratch_rf = b.alloca_i64("sc_rf");
    let scratch_call_t = b.alloca_i64_array(4, "sc_ct");
    let scratch_call_v = b.alloca_i64_array(4, "sc_cv");
    let max_inl_m_slots = inlined_methods
        .iter()
        .map(|m| m.max_slots)
        .max()
        .unwrap_or(0);
    let mut m_slot_tags: Vec<IrVal> = Vec::with_capacity(max_inl_m_slots);
    let mut m_slot_vals: Vec<IrVal> = Vec::with_capacity(max_inl_m_slots);
    for s in 0..max_inl_m_slots {
        m_slot_tags.push(b.alloca_i64(&format!("mt{s}")));
        m_slot_vals.push(b.alloca_i64(&format!("mv{s}")));
    }
    let mut tmp_f_tags: Vec<IrVal> = Vec::with_capacity(hoisted_slots.len());
    let mut tmp_f_vals: Vec<IrVal> = Vec::with_capacity(hoisted_slots.len());
    for (k, _) in hoisted_slots.iter().enumerate() {
        tmp_f_tags.push(b.alloca_i64(&format!("ft{k}")));
        tmp_f_vals.push(b.alloca_i64(&format!("fv{k}")));
    }

    let arity_opt = match init_mode {
        IrInitMode::FuncEntry { arity } => Some(arity),
        IrInitMode::OsrLoop { .. } => None,
    };
    let has_self_calls = !self_call_pcs.is_empty()
        || (arity_opt == Some(1)
            && dec.insts[start_pc..end_pc_excl]
                .iter()
                .enumerate()
                .any(|(i, ins)| {
                    ins.op == DecodedOp::CallGlobal1
                        && !inlined_globals.iter().any(|g| g.pc == start_pc + i)
                }));

    let (
        hoisted_int_mask,
        direct_field_slots,
        skip_getlocal_pcs,
        rewind_deopts,
        vec_op_slots,
        str_cmp_slots,
        map_key_op_slots,
        len_op_slots,
        add_idx_op_slots,
        add_mul_idx_op_slots,
        callee_restores,
    ) = match init_mode {
        IrInitMode::FuncEntry { .. } => (
            0u64,
            &[][..],
            &[][..],
            &[][..],
            &[][..],
            &[][..],
            &[][..],
            &[][..],
            &[][..],
            &[][..],
            &[][..],
        ),
        IrInitMode::OsrLoop {
            hoisted_int_mask,
            direct_field_slots,
            skip_getlocal_pcs,
            rewind_deopts,
            vec_op_slots,
            str_cmp_slots,
            map_key_op_slots,
            len_op_slots,
            add_idx_op_slots,
            add_mul_idx_op_slots,
            callee_restores,
            ..
        } => (
            hoisted_int_mask,
            direct_field_slots,
            skip_getlocal_pcs,
            rewind_deopts,
            vec_op_slots,
            str_cmp_slots,
            map_key_op_slots,
            len_op_slots,
            add_idx_op_slots,
            add_mul_idx_op_slots,
            callee_restores,
        ),
    };

    let entry_target = match init_mode {
        IrInitMode::FuncEntry { .. } => pc_blocks[0].unwrap(),
        IrInitMode::OsrLoop { header_pc, .. } => pc_blocks[header_pc].unwrap(),
    };

    // Helper closure: emit spill-and-return-deopt block (shared by abnormal deopts & OSR exits).
    let mut make_spill_bb = |b: &OrcIrBuilder,
                             orig_ip: u32,
                             live_slots: usize,
                             restore_callee: Option<(u16, u16)>,
                             target_pc: Option<u32>|
     -> IrBlock {
        let saved_bb = b.current_block();
        let deopt_id = deopt_points.len() as u64;
        deopt_points.push(JitDeoptPoint {
            orig_ip,
            live_slots: live_slots as u16,
            restore_callee,
            target_pc,
        });
        let label = if target_pc.is_some() {
            format!("osr_exit_{deopt_id}")
        } else {
            format!("deopt_{deopt_id}")
        };
        let dbb = b.append_block(func, &label);
        b.position_at_end(dbb);
        for s in 0..live_slots {
            let t = b.load_i64(slot_tags[s]);
            let v = b.load_i64(slot_vals[s]);
            b.store(t, b.gep_i64(out_tags, s as i64));
            b.store(v, b.gep_i64(out_vals, s as i64));
        }
        for hf in hoisted_slots {
            let s = hf.jit_slot as usize;
            let t = b.load_i64(slot_tags[s]);
            let v = b.load_i64(slot_vals[s]);
            b.store(t, b.gep_i64(out_tags, s as i64));
            b.store(v, b.gep_i64(out_vals, s as i64));
        }
        b.store(b.const_i64(JIT_STATUS_DEOPT as i64), b.gep_i64(out_res, 0));
        b.store(b.const_i64(JIT_TAG_NULL), b.gep_i64(out_res, 1));
        b.store(b.const_i64(0), b.gep_i64(out_res, 2));
        b.store(b.const_i64(deopt_id as i64), b.gep_i64(out_res, 3));
        b.ret_void();
        b.position_at_end(saved_bb);
        dbb
    };

    // COMP-02: Hoist loop-invariant `int` tag checks into the OSR pre-header (`entry_bb`)
    // once before entering the loop so hot iterations execute zero redundant tag checks.
    if let IrInitMode::OsrLoop {
        header_pc,
        header_depth,
        hoisted_int_mask,
        ..
    } = init_mode
    {
        if hoisted_int_mask != 0 {
            let pre_deopt =
                make_spill_bb(b, dec.insts[header_pc].orig_ip, header_depth, None, None);
            for (s, &tag_slot) in slot_tags.iter().enumerate().take(header_depth.min(64)) {
                if (hoisted_int_mask & (1u64 << s)) != 0 {
                    let ok = b.icmp(ICmp::Eq, b.load_i64(tag_slot), b.const_i64(JIT_TAG_INT));
                    let next_chk = b.append_block(func, &format!("pre_gi_{s}"));
                    b.cond_br(ok, next_chk, pre_deopt);
                    b.position_at_end(next_chk);
                }
            }
        }
    }
    b.br(entry_target);

    // For OSR loops, pre-create one normal-exit spill block per out-of-loop target `exit_pc`
    // and place it directly into `pc_blocks[exit_pc]` so all conditional/unconditional jumps
    // work identically without special cases.
    if let IrInitMode::OsrLoop { exits, .. } = init_mode {
        b.position_at_end(entry_target);
        for &(exit_pc, exit_depth) in exits {
            if exit_pc < n && pc_blocks[exit_pc].is_none() {
                let ebb = make_spill_bb(
                    b,
                    dec.insts[exit_pc].orig_ip,
                    exit_depth,
                    None,
                    Some(exit_pc as u32),
                );
                pc_blocks[exit_pc] = Some(ebb);
            }
        }
    }

    let pc_deopt_target = |pc: usize, orig_ip: u32, live_slots: usize| -> (u32, usize) {
        if let Some(&(_, rw_ip, rw_depth)) = rewind_deopts.iter().find(|&&(p, _, _)| p == pc) {
            (rw_ip, rw_depth)
        } else {
            (orig_ip, live_slots)
        }
    };
    let mut make_deopt_bb =
        |b: &OrcIrBuilder,
         orig_ip: u32,
         live_slots: usize,
         restore_callee: Option<(u16, u16)>|
         -> IrBlock { make_spill_bb(b, orig_ip, live_slots, restore_callee, None) };

    // Helper: emit bounds check & negative index adjustment `(idx, len) -> unsigned_idx` (`P3-4`).
    let emit_resolve_bounds =
        |b: &OrcIrBuilder, idx_val: IrVal, len_val: IrVal, deopt_bb: IrBlock| -> IrVal {
            let is_neg = b.icmp(ICmp::Slt, idx_val, b.const_i64(0));
            let adj = b.add(idx_val, len_val);
            let resolved = b.select(is_neg, adj, idx_val);
            let oob = b.icmp(ICmp::Uge, resolved, len_val);
            let ok_bb = b.append_block(func, "idx_ok");
            b.cond_br(oob, deopt_bb, ok_bb);
            b.position_at_end(ok_bb);
            resolved
        };
    // Helper: decode hoisted indexable container metadata `(ptr, len_or_mask, kind)` from entry slot.
    // `kind`: 0 = `VecInt`, 1 = `VecFloat`, 2 = `AsciiStr`, 3 = `MapData DenseSsoI64Slot`.
    let load_hoisted_vec_meta = |b: &OrcIrBuilder, vec_js: usize| -> (IrVal, IrVal, IrVal) {
        let meta = b.load_i64(slot_tags[vec_js]);
        let ptr_i = b.load_i64(slot_vals[vec_js]);
        let base_ptr = b.inttoptr(ptr_i);
        let len_or_mask = b.lshr(meta, b.const_i64(2));
        let kind = b.bit_and(meta, b.const_i64(3));
        (base_ptr, len_or_mask, kind)
    };
    // Helper: bounded linear probe in `DenseSsoI64Slot` table for a `JIT_TAG_SSO_STR` key.
    let emit_map_dense_get_i64 = |b: &OrcIrBuilder,
                                  base_ptr: IrVal,
                                  mask: IrVal,
                                  key_tag: IrVal,
                                  key_val: IrVal,
                                  deopt_bb: IrBlock|
     -> IrVal {
        let is_sso = b.icmp(ICmp::Eq, key_tag, b.const_i64(JIT_TAG_SSO_STR));
        let start_bb = b.append_block(func, "mget_s");
        b.cond_br(is_sso, start_bb, deopt_bb);
        b.position_at_end(start_bb);
        let v2_tag = b.add(key_val, b.const_i64(16));
        let h = b.mul(v2_tag, b.const_i64(0x517c_c1b7_2722_0a95u64 as i64));
        let init_pos = b.bit_and(b.bit_xor(b.lshr(h, b.const_i64(32)), h), mask);
        let pos_a = scratch_lf;
        let cnt_a = scratch_rf;
        b.store(init_pos, pos_a);
        b.store(b.const_i64(0), cnt_a);
        let loop_bb = b.append_block(func, "mget_lp");
        let chk_hit_bb = b.append_block(func, "mget_ch");
        let next_bb = b.append_block(func, "mget_nx");
        let hit_bb = b.append_block(func, "mget_ok");
        b.br(loop_bb);

        b.position_at_end(loop_bb);
        let pos = b.load_i64(pos_a);
        let slot_off = b.mul(pos, b.const_i64(3));
        let sptr = b.gep_i64_dyn(base_ptr, slot_off);
        let stag = b.load_i64(sptr);
        let empty = b.icmp(ICmp::Eq, stag, b.const_i64(0));
        b.cond_br(empty, deopt_bb, chk_hit_bb);

        b.position_at_end(chk_hit_bb);
        let spay = b.load_i64(b.gep_i64(sptr, 1));
        let is_match = b.bit_and(
            b.icmp(ICmp::Eq, stag, v2_tag),
            b.icmp(ICmp::Eq, spay, b.const_i64(0)),
        );
        b.cond_br(is_match, hit_bb, next_bb);

        b.position_at_end(next_bb);
        let cnt = b.add(b.load_i64(cnt_a), b.const_i64(1));
        b.store(cnt, cnt_a);
        let too_many = b.icmp(ICmp::Uge, cnt, b.const_i64(16));
        let npos = b.bit_and(b.add(pos, b.const_i64(1)), mask);
        b.store(npos, pos_a);
        b.cond_br(too_many, deopt_bb, loop_bb);

        b.position_at_end(hit_bb);
        b.load_i64(b.gep_i64(sptr, 2))
    };
    let emit_f64_binop = |b: &OrcIrBuilder, bk: BinKind, a: IrVal, rhs: IrVal| -> IrVal {
        match bk {
            BinKind::Add => b.fadd(a, rhs),
            BinKind::Sub => b.fsub(a, rhs),
            BinKind::Mul => b.fmul(a, rhs),
            BinKind::Div => b.fdiv(a, rhs),
            BinKind::Mod => b.frem(a, rhs),
        }
    };

    // Helper: emit checked int binop `(a, b) -> res` branching to `deopt_bb` on overflow/div0.
    let emit_i64_binop =
        |b: &mut OrcIrBuilder, bk: BinKind, a: IrVal, rhs: IrVal, deopt_bb: IrBlock| -> IrVal {
            match bk {
                BinKind::Add => {
                    let (mut res, ovf) = b.checked_sadd(a, rhs);
                    if teeth_fault_active() {
                        // Deliberate GR-4 teeth-proof fault (test-only).
                        res = b.add(res, b.const_i64(1));
                    }
                    let cont = b.append_block(func, "add_ok");
                    b.cond_br(ovf, deopt_bb, cont);
                    b.position_at_end(cont);
                    res
                }
                BinKind::Sub => {
                    let (res, ovf) = b.checked_ssub(a, rhs);
                    let cont = b.append_block(func, "sub_ok");
                    b.cond_br(ovf, deopt_bb, cont);
                    b.position_at_end(cont);
                    res
                }
                BinKind::Mul => {
                    let (res, ovf) = b.checked_smul(a, rhs);
                    let cont = b.append_block(func, "mul_ok");
                    b.cond_br(ovf, deopt_bb, cont);
                    b.position_at_end(cont);
                    res
                }
                BinKind::Div => {
                    let is_zero = b.icmp(ICmp::Eq, rhs, b.const_i64(0));
                    let is_min = b.icmp(ICmp::Eq, a, b.const_i64(i64::MIN));
                    let is_neg1 = b.icmp(ICmp::Eq, rhs, b.const_i64(-1));
                    let is_ovf = b.bit_and(is_min, is_neg1);
                    let bad = b.bit_or(is_zero, is_ovf);
                    let cont = b.append_block(func, "div_ok");
                    b.cond_br(bad, deopt_bb, cont);
                    b.position_at_end(cont);
                    b.sdiv(a, rhs)
                }
                BinKind::Mod => {
                    // VM-07: `b == 0` is "modulo by zero" and
                    // `i64::MIN % -1` overflows exactly like `/`; both deopt to
                    // the interpreter/VM slow path which raises the error, so
                    // the hardware `srem` is never executed on those inputs.
                    let is_zero = b.icmp(ICmp::Eq, rhs, b.const_i64(0));
                    let is_min = b.icmp(ICmp::Eq, a, b.const_i64(i64::MIN));
                    let is_neg1 = b.icmp(ICmp::Eq, rhs, b.const_i64(-1));
                    let is_ovf = b.bit_and(is_min, is_neg1);
                    let bad = b.bit_or(is_zero, is_ovf);
                    let cont = b.append_block(func, "mod_ok");
                    b.cond_br(bad, deopt_bb, cont);
                    b.position_at_end(cont);
                    b.srem(a, rhs)
                }
            }
        };

    let emit_i64_cmp = |b: &OrcIrBuilder, cmp: CmpKind, a: IrVal, rhs: IrVal| -> IrVal {
        let pred = match cmp {
            CmpKind::Lt => ICmp::Slt,
            CmpKind::Le => ICmp::Sle,
            CmpKind::Gt => ICmp::Sgt,
            CmpKind::Ge => ICmp::Sge,
            CmpKind::Eq => ICmp::Eq,
            CmpKind::Ne => ICmp::Ne,
        };
        b.icmp(pred, a, rhs)
    };

    let emit_truthy = |b: &OrcIrBuilder, tag: IrVal, val: IrVal| -> IrVal {
        let is_null = b.icmp(ICmp::Eq, tag, b.const_i64(JIT_TAG_NULL));
        let is_float = b.icmp(ICmp::Eq, tag, b.const_i64(JIT_TAG_FLOAT));
        let is_sso = b.icmp(ICmp::Eq, tag, b.const_i64(JIT_TAG_SSO_STR));
        let res_a = scratch_tr;
        let bb_nonnull = b.append_block(func, "tr_nn");
        let bb_float = b.append_block(func, "tr_f");
        let bb_nonflt = b.append_block(func, "tr_nf");
        let bb_sso = b.append_block(func, "tr_s");
        let bb_int = b.append_block(func, "tr_i");
        let bb_done = b.append_block(func, "tr_done");
        b.store(b.const_i64(0), res_a);
        b.cond_br(is_null, bb_done, bb_nonnull);
        b.position_at_end(bb_nonnull);
        b.cond_br(is_float, bb_float, bb_nonflt);
        b.position_at_end(bb_float);
        let fv = b.bitcast_i64_to_f64(val);
        let f_nz = b.fcmp(FCmp::One, fv, b.const_f64(0.0));
        b.store(b.zext_i1_to_i64(f_nz), res_a);
        b.br(bb_done);
        b.position_at_end(bb_nonflt);
        b.cond_br(is_sso, bb_sso, bb_int);
        b.position_at_end(bb_sso);
        let s_nz = b.icmp(ICmp::Ne, b.bit_and(val, b.const_i64(0xff)), b.const_i64(0));
        b.store(b.zext_i1_to_i64(s_nz), res_a);
        b.br(bb_done);
        b.position_at_end(bb_int);
        let i_nz = b.icmp(ICmp::Ne, val, b.const_i64(0));
        b.store(b.zext_i1_to_i64(i_nz), res_a);
        b.br(bb_done);
        b.position_at_end(bb_done);
        b.icmp(ICmp::Ne, b.load_i64(res_a), b.const_i64(0))
    };

    type MakeDeoptFn<'a> =
        &'a mut dyn FnMut(&OrcIrBuilder, u32, usize, Option<(u16, u16)>) -> IrBlock;

    // Jump to `target_pc`; emit a back-edge poll check for in-region backward jumps.
    let emit_jump = |b: &mut OrcIrBuilder,
                     cur_pc: usize,
                     target_pc: usize,
                     target_depth: usize,
                     make_deopt: MakeDeoptFn<'_>| {
        let target_bb = pc_blocks[target_pc].unwrap();
        if target_pc >= start_pc && target_pc <= cur_pc {
            let p = b.load_i64(poll_ptr);
            let p1 = b.add(p, b.const_i64(1));
            b.store(p1, poll_ptr);
            let hit = b.icmp(ICmp::Uge, p1, poll_limit);
            let target_orig_ip = dec.insts[target_pc].orig_ip;
            let deopt_bb = make_deopt(b, target_orig_ip, target_depth, None);
            b.cond_br(hit, deopt_bb, target_bb);
        } else {
            b.br(target_bb);
        }
    };

    let guard_int = |b: &OrcIrBuilder, tag: IrVal, deopt_bb: IrBlock| {
        let ok = b.icmp(ICmp::Eq, tag, b.const_i64(JIT_TAG_INT));
        let cont = b.append_block(func, "gi_ok");
        b.cond_br(ok, cont, deopt_bb);
        b.position_at_end(cont);
    };
    let guard_local_int = |b: &OrcIrBuilder, s: usize, deopt_bb: IrBlock| {
        if s < 64 && ((hoisted_int_mask & (1u64 << s)) != 0) {
            return;
        }
        guard_int(b, b.load_i64(slot_tags[s]), deopt_bb);
    };
    let pc_restore = |pc: usize| -> Option<(u16, u16)> {
        callee_restores
            .iter()
            .find(|&&(p, _, _)| p == pc)
            .map(|&(_, pos, gidx)| (pos, gidx))
    };

    let self_helper_fn = if has_self_calls && arity_opt == Some(1) {
        Some((fty, func))
    } else {
        None
    };

    let mut build_ok = true;

    for pc in start_pc..end_pc_excl {
        let Some(depth) = depths[pc] else {
            continue;
        };
        let bb = pc_blocks[pc].unwrap();
        b.position_at_end(bb);
        let inst = dec.insts[pc];
        let orig_ip = inst.orig_ip;
        let next_pc = pc + 1;

        let (deopt_orig_ip, deopt_depth) = pc_deopt_target(pc, orig_ip, depth);
        let mut make_pc_deopt = |b: &OrcIrBuilder, rc: Option<(u16, u16)>| -> IrBlock {
            make_deopt_bb(b, deopt_orig_ip, deopt_depth, rc)
        };
        let _ = &mut make_pc_deopt;

        match inst.op {
            DecodedOp::GetGlobal => {
                // Paired with a recognized `Call` (self-recursive or bitwise): push Null placeholder.
                b.store(b.const_i64(JIT_TAG_NULL), slot_tags[depth]);
                b.store(b.const_i64(0), slot_vals[depth]);
            }
            DecodedOp::IntConst => {
                let c = dec.int_consts[inst.a as usize];
                b.store(b.const_i64(JIT_TAG_INT), slot_tags[depth]);
                b.store(b.const_i64(c), slot_vals[depth]);
            }
            DecodedOp::Const => {
                let (tag, bits) = match chunk.constants.get(inst.a as usize) {
                    Some(v) => encode_scalar_or_sso(v).unwrap_or((JIT_TAG_NULL, 0)),
                    None => {
                        build_ok = false;
                        break;
                    }
                };
                b.store(b.const_i64(tag), slot_tags[depth]);
                b.store(b.const_i64(bits), slot_vals[depth]);
            }
            DecodedOp::True => {
                b.store(b.const_i64(JIT_TAG_BOOL), slot_tags[depth]);
                b.store(b.const_i64(1), slot_vals[depth]);
            }
            DecodedOp::False => {
                b.store(b.const_i64(JIT_TAG_BOOL), slot_tags[depth]);
                b.store(b.const_i64(0), slot_vals[depth]);
            }
            DecodedOp::Null => {
                b.store(b.const_i64(JIT_TAG_NULL), slot_tags[depth]);
                b.store(b.const_i64(0), slot_vals[depth]);
            }
            DecodedOp::GetLocal | DecodedOp::StrAppendMark => {
                if inst.op == DecodedOp::GetLocal && skip_getlocal_pcs.contains(&pc) {
                    // Hoisted `VInstance` receiver load for an inlined `Invoke` site.
                    b.store(b.const_i64(JIT_TAG_NULL), slot_tags[depth]);
                    b.store(b.const_i64(0), slot_vals[depth]);
                } else {
                    let s = inst.a as usize;
                    let t = b.load_i64(slot_tags[s]);
                    let v = b.load_i64(slot_vals[s]);
                    b.store(t, slot_tags[depth]);
                    b.store(v, slot_vals[depth]);
                }
            }
            DecodedOp::SetLocal => {
                let dst = inst.a as usize;
                let t = b.load_i64(slot_tags[depth - 1]);
                let v = b.load_i64(slot_vals[depth - 1]);
                b.store(t, slot_tags[dst]);
                b.store(v, slot_vals[dst]);
            }
            DecodedOp::SetLocalPop => {
                let dst = inst.a as usize;
                let t = b.load_i64(slot_tags[depth - 1]);
                let v = b.load_i64(slot_vals[depth - 1]);
                b.store(t, slot_tags[dst]);
                b.store(v, slot_vals[dst]);
            }
            DecodedOp::ConstSetLocal => {
                let dst = inst.a as usize;
                let (tag, bits) = if inst.ext != u16::MAX {
                    (JIT_TAG_INT, dec.int_consts[inst.ext as usize])
                } else {
                    match chunk.constants.get(inst.b as usize) {
                        Some(v) => encode_scalar_or_sso(v).unwrap_or((JIT_TAG_NULL, 0)),
                        None => {
                            build_ok = false;
                            break;
                        }
                    }
                };
                b.store(b.const_i64(tag), slot_tags[dst]);
                b.store(b.const_i64(bits), slot_vals[dst]);
            }
            DecodedOp::Dup => {
                let t = b.load_i64(slot_tags[depth - 1]);
                let v = b.load_i64(slot_vals[depth - 1]);
                b.store(t, slot_tags[depth]);
                b.store(v, slot_vals[depth]);
            }
            DecodedOp::Dup2 => {
                let t0 = b.load_i64(slot_tags[depth - 2]);
                let v0 = b.load_i64(slot_vals[depth - 2]);
                let t1 = b.load_i64(slot_tags[depth - 1]);
                let v1 = b.load_i64(slot_vals[depth - 1]);
                b.store(t0, slot_tags[depth]);
                b.store(v0, slot_vals[depth]);
                b.store(t1, slot_tags[depth + 1]);
                b.store(v1, slot_vals[depth + 1]);
            }
            DecodedOp::Pop => {}
            DecodedOp::AddLocalConst | DecodedOp::SubLocalConst => {
                let dst = inst.a as usize;
                let src = inst.b as usize;
                let c = dec.int_consts[inst.c as usize];
                let bk = if inst.op == DecodedOp::AddLocalConst {
                    BinKind::Add
                } else {
                    BinKind::Sub
                };
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let st = b.load_i64(slot_tags[src]);
                guard_int(b, st, deopt_bb);
                let sv = b.load_i64(slot_vals[src]);
                let res = emit_i64_binop(b, bk, sv, b.const_i64(c), deopt_bb);
                b.store(b.const_i64(JIT_TAG_INT), slot_tags[dst]);
                b.store(res, slot_vals[dst]);
            }
            DecodedOp::AddLocalConstPush
            | DecodedOp::SubLocalConstPush
            | DecodedOp::BinLocalConstPush => {
                let src = inst.a as usize;
                let c = dec.int_consts[inst.b as usize];
                let bk = match inst.op {
                    DecodedOp::AddLocalConstPush => BinKind::Add,
                    DecodedOp::SubLocalConstPush => BinKind::Sub,
                    _ => BinKind::from_u8(inst.aux),
                };
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let st = b.load_i64(slot_tags[src]);
                guard_int(b, st, deopt_bb);
                let sv = b.load_i64(slot_vals[src]);
                let res = emit_i64_binop(b, bk, sv, b.const_i64(c), deopt_bb);
                b.store(b.const_i64(JIT_TAG_INT), slot_tags[depth]);
                b.store(res, slot_vals[depth]);
            }
            DecodedOp::BinConstPush => {
                let c = dec.int_consts[inst.a as usize];
                let bk = BinKind::from_u8(inst.aux);
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let st = b.load_i64(slot_tags[depth - 1]);
                guard_int(b, st, deopt_bb);
                let sv = b.load_i64(slot_vals[depth - 1]);
                let res = emit_i64_binop(b, bk, sv, b.const_i64(c), deopt_bb);
                b.store(res, slot_vals[depth - 1]);
            }
            DecodedOp::BinOpLocal2Set => {
                let dst = inst.a as usize;
                let sb = inst.b as usize;
                let sc = inst.c as usize;
                let bk = BinKind::from_u8(inst.aux);
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let tb = b.load_i64(slot_tags[sb]);
                let tc = b.load_i64(slot_tags[sc]);
                let both_int = b.bit_and(
                    b.icmp(ICmp::Eq, tb, b.const_i64(JIT_TAG_INT)),
                    b.icmp(ICmp::Eq, tc, b.const_i64(JIT_TAG_INT)),
                );
                let int_bb = b.append_block(func, "bl2_i");
                b.cond_br(both_int, int_bb, deopt_bb);
                b.position_at_end(int_bb);
                let vb = b.load_i64(slot_vals[sb]);
                let vc = b.load_i64(slot_vals[sc]);
                let res = emit_i64_binop(b, bk, vb, vc, deopt_bb);
                b.store(b.const_i64(JIT_TAG_INT), slot_tags[dst]);
                b.store(res, slot_vals[dst]);
            }
            DecodedOp::Add
            | DecodedOp::StrAppendStep
            | DecodedOp::StrAppendFinish
            | DecodedOp::Sub
            | DecodedOp::Mul
            | DecodedOp::Div
            | DecodedOp::Mod => {
                let bk = match inst.op {
                    DecodedOp::Add | DecodedOp::StrAppendStep | DecodedOp::StrAppendFinish => {
                        BinKind::Add
                    }
                    DecodedOp::Sub => BinKind::Sub,
                    DecodedOp::Mul => BinKind::Mul,
                    DecodedOp::Div => BinKind::Div,
                    _ => BinKind::Mod,
                };
                let dst_slot = if inst.op == DecodedOp::StrAppendFinish {
                    inst.a as usize
                } else {
                    depth - 2
                };
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let lt = b.load_i64(slot_tags[depth - 2]);
                let rt = b.load_i64(slot_tags[depth - 1]);
                let lv = b.load_i64(slot_vals[depth - 2]);
                let rv = b.load_i64(slot_vals[depth - 1]);
                let l_int = b.icmp(ICmp::Eq, lt, b.const_i64(JIT_TAG_INT));
                let r_int = b.icmp(ICmp::Eq, rt, b.const_i64(JIT_TAG_INT));
                let both_int = b.bit_and(l_int, r_int);
                let int_bb = b.append_block(func, "bin_i");
                let flt_chk = b.append_block(func, "bin_fc");
                let merge_bb = b.append_block(func, "bin_m");
                b.cond_br(both_int, int_bb, flt_chk);

                b.position_at_end(int_bb);
                let ires = emit_i64_binop(b, bk, lv, rv, deopt_bb);
                b.store(b.const_i64(JIT_TAG_INT), slot_tags[dst_slot]);
                b.store(ires, slot_vals[dst_slot]);
                b.br(merge_bb);

                b.position_at_end(flt_chk);
                let l_flt = b.icmp(ICmp::Eq, lt, b.const_i64(JIT_TAG_FLOAT));
                let r_flt = b.icmp(ICmp::Eq, rt, b.const_i64(JIT_TAG_FLOAT));
                let l_num = b.bit_or(l_int, l_flt);
                let r_num = b.bit_or(r_int, r_flt);
                let both_num = b.bit_and(l_num, r_num);
                let flt_bb = b.append_block(func, "bin_f");
                b.cond_br(both_num, flt_bb, deopt_bb);

                b.position_at_end(flt_bb);
                let lf_a = scratch_lf;
                let rf_a = scratch_rf;
                let lf_from_i = b.append_block(func, "lfi");
                let lf_from_f = b.append_block(func, "lff");
                let lf_done = b.append_block(func, "lfd");
                b.cond_br(l_int, lf_from_i, lf_from_f);
                b.position_at_end(lf_from_i);
                b.store(b.bitcast_f64_to_i64(b.sitofp(lv)), lf_a);
                b.br(lf_done);
                b.position_at_end(lf_from_f);
                b.store(lv, lf_a);
                b.br(lf_done);
                b.position_at_end(lf_done);

                let rf_from_i = b.append_block(func, "rfi");
                let rf_from_f = b.append_block(func, "rff");
                let rf_done = b.append_block(func, "rfd");
                b.cond_br(r_int, rf_from_i, rf_from_f);
                b.position_at_end(rf_from_i);
                b.store(b.bitcast_f64_to_i64(b.sitofp(rv)), rf_a);
                b.br(rf_done);
                b.position_at_end(rf_from_f);
                b.store(rv, rf_a);
                b.br(rf_done);
                b.position_at_end(rf_done);

                let lf = b.bitcast_i64_to_f64(b.load_i64(lf_a));
                let rf = b.bitcast_i64_to_f64(b.load_i64(rf_a));
                let fres = match bk {
                    BinKind::Add => b.fadd(lf, rf),
                    BinKind::Sub => b.fsub(lf, rf),
                    BinKind::Mul => b.fmul(lf, rf),
                    BinKind::Div => b.fdiv(lf, rf),
                    BinKind::Mod => b.frem(lf, rf),
                };
                b.store(b.const_i64(JIT_TAG_FLOAT), slot_tags[dst_slot]);
                b.store(b.bitcast_f64_to_i64(fres), slot_vals[dst_slot]);
                b.br(merge_bb);

                b.position_at_end(merge_bb);
            }
            DecodedOp::Equal
            | DecodedOp::NotEqual
            | DecodedOp::Less
            | DecodedOp::LessEq
            | DecodedOp::Greater
            | DecodedOp::GreaterEq => {
                let cmp = match inst.op {
                    DecodedOp::Equal => CmpKind::Eq,
                    DecodedOp::NotEqual => CmpKind::Ne,
                    DecodedOp::Less => CmpKind::Lt,
                    DecodedOp::LessEq => CmpKind::Le,
                    DecodedOp::Greater => CmpKind::Gt,
                    _ => CmpKind::Ge,
                };
                let deopt_bb = make_deopt_bb(b, orig_ip, depth, None);
                b.position_at_end(bb);
                let lt = b.load_i64(slot_tags[depth - 2]);
                let rt = b.load_i64(slot_tags[depth - 1]);
                let lv = b.load_i64(slot_vals[depth - 2]);
                let rv = b.load_i64(slot_vals[depth - 1]);
                let l_int = b.icmp(ICmp::Eq, lt, b.const_i64(JIT_TAG_INT));
                let r_int = b.icmp(ICmp::Eq, rt, b.const_i64(JIT_TAG_INT));
                let both_int = b.bit_and(l_int, r_int);
                let int_bb = b.append_block(func, "cmp_i");
                let flt_chk = b.append_block(func, "cmp_fc");
                let merge_bb = b.append_block(func, "cmp_m");
                b.cond_br(both_int, int_bb, flt_chk);

                b.position_at_end(int_bb);
                let ic = emit_i64_cmp(b, cmp, lv, rv);
                b.store(b.const_i64(JIT_TAG_BOOL), slot_tags[depth - 2]);
                b.store(b.zext_i1_to_i64(ic), slot_vals[depth - 2]);
                b.br(merge_bb);

                b.position_at_end(flt_chk);
                let both_flt = b.bit_and(
                    b.icmp(ICmp::Eq, lt, b.const_i64(JIT_TAG_FLOAT)),
                    b.icmp(ICmp::Eq, rt, b.const_i64(JIT_TAG_FLOAT)),
                );
                let flt_bb = b.append_block(func, "cmp_f");
                let eq_other = b.append_block(func, "cmp_o");
                b.cond_br(both_flt, flt_bb, eq_other);

                b.position_at_end(flt_bb);
                let lf = b.bitcast_i64_to_f64(lv);
                let rf = b.bitcast_i64_to_f64(rv);
                let fc = match cmp {
                    CmpKind::Eq => b.fcmp(FCmp::Oeq, lf, rf),
                    CmpKind::Ne => b.fcmp(FCmp::Une, lf, rf),
                    CmpKind::Lt => b.fcmp(FCmp::Olt, lf, rf),
                    CmpKind::Le => b.fcmp(FCmp::Ole, lf, rf),
                    CmpKind::Gt => b.fcmp(FCmp::Ogt, lf, rf),
                    CmpKind::Ge => b.fcmp(FCmp::Oge, lf, rf),
                };
                b.store(b.const_i64(JIT_TAG_BOOL), slot_tags[depth - 2]);
                b.store(b.zext_i1_to_i64(fc), slot_vals[depth - 2]);
                b.br(merge_bb);

                b.position_at_end(eq_other);
                if matches!(cmp, CmpKind::Eq | CmpKind::Ne) {
                    let both_bool = b.bit_and(
                        b.icmp(ICmp::Eq, lt, b.const_i64(JIT_TAG_BOOL)),
                        b.icmp(ICmp::Eq, rt, b.const_i64(JIT_TAG_BOOL)),
                    );
                    let bool_bb = b.append_block(func, "cmp_b");
                    let sso_chk = b.append_block(func, "cmp_sc");
                    b.cond_br(both_bool, bool_bb, sso_chk);
                    b.position_at_end(bool_bb);
                    let bc = emit_i64_cmp(b, cmp, lv, rv);
                    b.store(b.const_i64(JIT_TAG_BOOL), slot_tags[depth - 2]);
                    b.store(b.zext_i1_to_i64(bc), slot_vals[depth - 2]);
                    b.br(merge_bb);

                    b.position_at_end(sso_chk);
                    let l_sso = b.icmp(ICmp::Eq, lt, b.const_i64(JIT_TAG_SSO_STR));
                    let r_sso = b.icmp(ICmp::Eq, rt, b.const_i64(JIT_TAG_SSO_STR));
                    let both_sso = b.bit_and(l_sso, r_sso);
                    let sso_bb = b.append_block(func, "cmp_ss");
                    b.cond_br(both_sso, sso_bb, deopt_bb);
                    b.position_at_end(sso_bb);
                    let sc = emit_i64_cmp(b, cmp, lv, rv);
                    b.store(b.const_i64(JIT_TAG_BOOL), slot_tags[depth - 2]);
                    b.store(b.zext_i1_to_i64(sc), slot_vals[depth - 2]);
                    b.br(merge_bb);
                } else {
                    b.br(deopt_bb);
                }

                b.position_at_end(merge_bb);
            }
            DecodedOp::Neg => {
                let deopt_bb = make_deopt_bb(b, orig_ip, depth, None);
                b.position_at_end(bb);
                let t = b.load_i64(slot_tags[depth - 1]);
                let v = b.load_i64(slot_vals[depth - 1]);
                let is_int = b.icmp(ICmp::Eq, t, b.const_i64(JIT_TAG_INT));
                let is_flt = b.icmp(ICmp::Eq, t, b.const_i64(JIT_TAG_FLOAT));
                let int_bb = b.append_block(func, "neg_i");
                let flt_chk = b.append_block(func, "neg_fc");
                let flt_bb = b.append_block(func, "neg_f");
                let merge_bb = b.append_block(func, "neg_m");
                b.cond_br(is_int, int_bb, flt_chk);

                b.position_at_end(int_bb);
                let (res, ovf) = b.checked_ssub(b.const_i64(0), v);
                let ok_bb = b.append_block(func, "neg_ok");
                b.cond_br(ovf, deopt_bb, ok_bb);
                b.position_at_end(ok_bb);
                b.store(res, slot_vals[depth - 1]);
                b.br(merge_bb);

                b.position_at_end(flt_chk);
                b.cond_br(is_flt, flt_bb, deopt_bb);
                b.position_at_end(flt_bb);
                let fv = b.bitcast_i64_to_f64(v);
                b.store(b.bitcast_f64_to_i64(b.fneg(fv)), slot_vals[depth - 1]);
                b.br(merge_bb);

                b.position_at_end(merge_bb);
            }
            DecodedOp::Not | DecodedOp::Truthy => {
                let t = b.load_i64(slot_tags[depth - 1]);
                let v = b.load_i64(slot_vals[depth - 1]);
                let tr = emit_truthy(b, t, v);
                let res = if inst.op == DecodedOp::Not {
                    b.icmp(ICmp::Eq, tr, b.const_i1(false))
                } else {
                    tr
                };
                b.store(b.const_i64(JIT_TAG_BOOL), slot_tags[depth - 1]);
                b.store(b.zext_i1_to_i64(res), slot_vals[depth - 1]);
            }
            DecodedOp::Jump | DecodedOp::Loop => {
                emit_jump(b, pc, inst.d as usize, depth, &mut make_deopt_bb);
            }
            DecodedOp::JumpIfFalse | DecodedOp::JumpIfTrue => {
                let t = b.load_i64(slot_tags[depth - 1]);
                let v = b.load_i64(slot_vals[depth - 1]);
                let tr = emit_truthy(b, t, v);
                let take = if inst.op == DecodedOp::JumpIfTrue {
                    tr
                } else {
                    b.icmp(ICmp::Eq, tr, b.const_i1(false))
                };
                let taken_bb = b.append_block(func, "jt");
                let fall_bb = pc_blocks[next_pc].unwrap();
                b.cond_br(take, taken_bb, fall_bb);
                b.position_at_end(taken_bb);
                emit_jump(b, pc, inst.d as usize, depth - 1, &mut make_deopt_bb);
            }
            DecodedOp::CmpJumpLocal2 => {
                let sa = inst.a as usize;
                let sb = inst.b as usize;
                let is_jtrue = (inst.aux & 1) != 0;
                let cmp = CmpKind::from_u8(inst.aux >> 1);
                let deopt_bb = make_deopt_bb(b, orig_ip, depth, None);
                b.position_at_end(bb);
                let ta = b.load_i64(slot_tags[sa]);
                let tb = b.load_i64(slot_tags[sb]);
                let both_int = b.bit_and(
                    b.icmp(ICmp::Eq, ta, b.const_i64(JIT_TAG_INT)),
                    b.icmp(ICmp::Eq, tb, b.const_i64(JIT_TAG_INT)),
                );
                let ok_bb = b.append_block(func, "cj2_ok");
                b.cond_br(both_int, ok_bb, deopt_bb);
                b.position_at_end(ok_bb);
                let c = emit_i64_cmp(b, cmp, b.load_i64(slot_vals[sa]), b.load_i64(slot_vals[sb]));
                let take = if is_jtrue {
                    c
                } else {
                    b.icmp(ICmp::Eq, c, b.const_i1(false))
                };
                let taken_bb = b.append_block(func, "cj2_t");
                b.cond_br(take, taken_bb, pc_blocks[next_pc].unwrap());
                b.position_at_end(taken_bb);
                emit_jump(b, pc, inst.d as usize, depth, &mut make_deopt_bb);
            }
            DecodedOp::CmpJumpLocalConst => {
                let sa = inst.a as usize;
                let k = dec.int_consts[inst.b as usize];
                let is_jtrue = (inst.aux & 1) != 0;
                let cmp = CmpKind::from_u8(inst.aux >> 1);
                let deopt_bb = make_deopt_bb(b, orig_ip, depth, None);
                b.position_at_end(bb);
                guard_int(b, b.load_i64(slot_tags[sa]), deopt_bb);
                let c = emit_i64_cmp(b, cmp, b.load_i64(slot_vals[sa]), b.const_i64(k));
                let take = if is_jtrue {
                    c
                } else {
                    b.icmp(ICmp::Eq, c, b.const_i1(false))
                };
                let taken_bb = b.append_block(func, "cjc_t");
                b.cond_br(take, taken_bb, pc_blocks[next_pc].unwrap());
                b.position_at_end(taken_bb);
                emit_jump(b, pc, inst.d as usize, depth, &mut make_deopt_bb);
            }
            DecodedOp::IncCmpJumpLocal => {
                let slot = inst.a as usize;
                let step = dec.int_consts[inst.b as usize];
                let lim_is_const = (inst.aux & 1) != 0;
                let is_jtrue = (inst.aux & 2) != 0;
                let cmp = CmpKind::from_u8(inst.aux >> 2);
                let pops = inst.ext as usize;
                let deopt_bb = make_deopt_bb(b, orig_ip, depth, pc_restore(pc));
                b.position_at_end(bb);
                guard_local_int(b, slot, deopt_bb);
                let lim_val = if lim_is_const {
                    b.const_i64(dec.int_consts[inst.c as usize])
                } else {
                    let lc = inst.c as usize;
                    guard_local_int(b, lc, deopt_bb);
                    b.load_i64(slot_vals[lc])
                };
                let cur = b.load_i64(slot_vals[slot]);
                let next_v = emit_i64_binop(b, BinKind::Add, cur, b.const_i64(step), deopt_bb);
                b.store(next_v, slot_vals[slot]);
                let c = emit_i64_cmp(b, cmp, next_v, lim_val);
                let take = if is_jtrue {
                    c
                } else {
                    b.icmp(ICmp::Eq, c, b.const_i1(false))
                };
                let taken_bb = b.append_block(func, "icj_t");
                b.cond_br(take, taken_bb, pc_blocks[next_pc].unwrap());
                b.position_at_end(taken_bb);
                emit_jump(b, pc, inst.d as usize, depth - pops, &mut make_deopt_bb);
            }
            DecodedOp::AddLocalIncCmpJump => {
                let sum_s = inst.a as usize;
                let idx_s = inst.b as usize;
                let lim_is_const = (inst.aux & 1) != 0;
                let is_jtrue = (inst.aux & 2) != 0;
                let cmp = CmpKind::from_u8(inst.aux >> 2);
                let deopt_bb = make_deopt_bb(b, orig_ip, depth, pc_restore(pc));
                b.position_at_end(bb);
                guard_local_int(b, sum_s, deopt_bb);
                guard_local_int(b, idx_s, deopt_bb);
                let lim_val = if lim_is_const {
                    b.const_i64(dec.int_consts[inst.c as usize])
                } else {
                    let lc = inst.c as usize;
                    guard_local_int(b, lc, deopt_bb);
                    b.load_i64(slot_vals[lc])
                };
                let cur_s = b.load_i64(slot_vals[sum_s]);
                let cur_i = b.load_i64(slot_vals[idx_s]);
                let next_s = emit_i64_binop(b, BinKind::Add, cur_s, cur_i, deopt_bb);
                let next_i = emit_i64_binop(b, BinKind::Add, cur_i, b.const_i64(1), deopt_bb);
                b.store(next_s, slot_vals[sum_s]);
                b.store(next_i, slot_vals[idx_s]);
                let c = emit_i64_cmp(b, cmp, next_i, lim_val);
                let take = if is_jtrue {
                    c
                } else {
                    b.icmp(ICmp::Eq, c, b.const_i1(false))
                };
                let taken_bb = b.append_block(func, "aicj_t");
                b.cond_br(take, taken_bb, pc_blocks[next_pc].unwrap());
                b.position_at_end(taken_bb);
                emit_jump(b, pc, inst.d as usize, depth, &mut make_deopt_bb);
            }
            DecodedOp::IncMulCmpJumpLocal => {
                let slot = inst.a as usize;
                let step = dec.int_consts[inst.b as usize];
                let lim_slot = inst.c as usize;
                let is_jtrue = (inst.aux & 1) != 0;
                let pops = inst.ext as usize;
                let deopt_bb = make_deopt_bb(b, orig_ip, depth, pc_restore(pc));
                b.position_at_end(bb);
                guard_local_int(b, slot, deopt_bb);
                guard_local_int(b, lim_slot, deopt_bb);
                let cur = b.load_i64(slot_vals[slot]);
                let next_v = emit_i64_binop(b, BinKind::Add, cur, b.const_i64(step), deopt_bb);
                let prod = emit_i64_binop(b, BinKind::Mul, next_v, next_v, deopt_bb);
                // Only store `next_v` AFTER `next_v * next_v` is verified not to overflow,
                // so a deopt at `orig_ip` never sees a partially mutated `slot`!
                b.store(next_v, slot_vals[slot]);
                let lim = b.load_i64(slot_vals[lim_slot]);
                let c = b.icmp(ICmp::Sle, prod, lim);
                let take = if is_jtrue {
                    c
                } else {
                    b.icmp(ICmp::Eq, c, b.const_i1(false))
                };
                let taken_bb = b.append_block(func, "imj_t");
                b.cond_br(take, taken_bb, pc_blocks[next_pc].unwrap());
                b.position_at_end(taken_bb);
                emit_jump(b, pc, inst.d as usize, depth - pops, &mut make_deopt_bb);
            }
            DecodedOp::MulCmpJumpLocal3 => {
                let sa = inst.a as usize;
                let sb = inst.b as usize;
                let sc = inst.c as usize;
                let is_jtrue = (inst.aux & 1) != 0;
                let deopt_bb = make_deopt_bb(b, orig_ip, depth, pc_restore(pc));
                b.position_at_end(bb);
                guard_local_int(b, sa, deopt_bb);
                guard_local_int(b, sb, deopt_bb);
                guard_local_int(b, sc, deopt_bb);
                let prod = emit_i64_binop(
                    b,
                    BinKind::Mul,
                    b.load_i64(slot_vals[sa]),
                    b.load_i64(slot_vals[sb]),
                    deopt_bb,
                );
                let c = b.icmp(ICmp::Sle, prod, b.load_i64(slot_vals[sc]));
                let take = if is_jtrue {
                    c
                } else {
                    b.icmp(ICmp::Eq, c, b.const_i1(false))
                };
                let taken_bb = b.append_block(func, "mc3_t");
                b.cond_br(take, taken_bb, pc_blocks[next_pc].unwrap());
                b.position_at_end(taken_bb);
                emit_jump(b, pc, inst.d as usize, depth, &mut make_deopt_bb);
            }
            DecodedOp::ModEqZeroJump => {
                let sa = inst.a as usize;
                let sb = inst.b as usize;
                let k = dec.int_consts[inst.c as usize];
                let is_jtrue = (inst.aux & 1) != 0;
                let is_ne = (inst.aux & 2) != 0;
                let deopt_bb = make_deopt_bb(b, orig_ip, depth, pc_restore(pc));
                b.position_at_end(bb);
                guard_local_int(b, sa, deopt_bb);
                guard_local_int(b, sb, deopt_bb);
                let rem = emit_i64_binop(
                    b,
                    BinKind::Mod,
                    b.load_i64(slot_vals[sa]),
                    b.load_i64(slot_vals[sb]),
                    deopt_bb,
                );
                let eq = if is_ne {
                    b.icmp(ICmp::Ne, rem, b.const_i64(k))
                } else {
                    b.icmp(ICmp::Eq, rem, b.const_i64(k))
                };
                let take = if is_jtrue {
                    eq
                } else {
                    b.icmp(ICmp::Eq, eq, b.const_i1(false))
                };
                let taken_bb = b.append_block(func, "mez_t");
                b.cond_br(take, taken_bb, pc_blocks[next_pc].unwrap());
                b.position_at_end(taken_bb);
                emit_jump(b, pc, inst.d as usize, depth, &mut make_deopt_bb);
            }
            DecodedOp::CallGlobal1CmpConstJump => {
                // Canonical `string(arg_slot) == "42"` guarded at JIT entry by `CanonicalStringGlobal`.
                let arg_slot = inst.b as usize;
                let is_jtrue = (inst.aux & 1) != 0;
                let is_ne = (inst.aux & 2) != 0;
                let deopt_bb = make_deopt_bb(b, orig_ip, depth, None);
                b.position_at_end(bb);
                guard_int(b, b.load_i64(slot_tags[arg_slot]), deopt_bb);
                let eq = if inst.ext == u16::MAX - 1 {
                    b.const_i1(false)
                } else {
                    let target_i = dec.int_consts[inst.ext as usize];
                    b.icmp(
                        ICmp::Eq,
                        b.load_i64(slot_vals[arg_slot]),
                        b.const_i64(target_i),
                    )
                };
                let cond = if is_ne {
                    b.icmp(ICmp::Eq, eq, b.const_i1(false))
                } else {
                    eq
                };
                let take = if is_jtrue {
                    cond
                } else {
                    b.icmp(ICmp::Eq, cond, b.const_i1(false))
                };
                let taken_bb = b.append_block(func, "cg1c_t");
                b.cond_br(take, taken_bb, pc_blocks[next_pc].unwrap());
                b.position_at_end(taken_bb);
                emit_jump(b, pc, inst.d as usize, depth, &mut make_deopt_bb);
            }
            DecodedOp::CallGlobal1 => {
                if let Some(&(_, len_js)) = len_op_slots.iter().find(|&&(p, _)| p == pc) {
                    let len_v = b.load_i64(slot_vals[len_js as usize]);
                    b.store(b.const_i64(JIT_TAG_INT), slot_tags[depth]);
                    b.store(len_v, slot_vals[depth]);
                } else {
                    // Inlined monomorphic global 1-arg call (e.g. `is_prime(i)`) or self-recursion (`fib(n)`).
                    let arg_slot = inst.b as usize;
                    let deopt_bb = make_deopt_bb(b, orig_ip, depth, pc_restore(pc));
                    b.position_at_end(bb);
                    let target_callee = inlined_globals
                        .iter()
                        .find(|g| g.pc == pc)
                        .map(|g| (g.fty, g.callee_fn))
                        .or(self_helper_fn);
                    let Some((h_ty, h_fn)) = target_callee else {
                        b.br(deopt_bb);
                        continue;
                    };
                    let next_depth = b.add(depth_arg, b.const_i64(1));
                    let depth_ovf = b.icmp(ICmp::Uge, next_depth, max_depth_arg);
                    let p = b.load_i64(poll_ptr);
                    let p1 = b.add(p, b.const_i64(1));
                    b.store(p1, poll_ptr);
                    let poll_hit = b.icmp(ICmp::Uge, p1, poll_limit);
                    let bail = b.bit_or(depth_ovf, poll_hit);
                    let call_bb = b.append_block(func, "cg1_go");
                    b.cond_br(bail, deopt_bb, call_bb);
                    b.position_at_end(call_bb);
                    let at = scratch_call_t;
                    let av = scratch_call_v;
                    b.store(b.load_i64(slot_tags[arg_slot]), at);
                    b.store(b.load_i64(slot_vals[arg_slot]), av);
                    let _ = b.call(
                        h_ty,
                        h_fn,
                        &[
                            at,
                            av,
                            out_tags,
                            out_vals,
                            poll_ptr,
                            poll_limit,
                            next_depth,
                            max_depth_arg,
                            out_res,
                        ],
                    );
                    let st = b.load_i64(b.gep_i64(out_res, 0));
                    let ok = b.icmp(ICmp::Eq, st, b.const_i64(JIT_STATUS_RETURN as i64));
                    let ret_ok = b.append_block(func, "cg1_ok");
                    b.cond_br(ok, ret_ok, deopt_bb);
                    b.position_at_end(ret_ok);
                    let rt = b.load_i64(b.gep_i64(out_res, 1));
                    let rv = b.load_i64(b.gep_i64(out_res, 2));
                    b.store(rt, slot_tags[depth]);
                    b.store(rv, slot_vals[depth]);
                }
            }
            DecodedOp::Call => {
                let argc = inst.aux as usize;
                let callee_pos = depth - 1 - argc;
                if let Some(&(_, bw)) = bitwise_call_pcs.iter().find(|&&(p, _)| p == pc) {
                    let deopt_bb =
                        make_deopt_bb(b, orig_ip, depth, Some((callee_pos as u16, bw.gidx)));
                    let t0 = b.load_i64(slot_tags[callee_pos + 1]);
                    let t1 = b.load_i64(slot_tags[callee_pos + 2]);
                    let both_int = b.bit_and(
                        b.icmp(ICmp::Eq, t0, b.const_i64(JIT_TAG_INT)),
                        b.icmp(ICmp::Eq, t1, b.const_i64(JIT_TAG_INT)),
                    );
                    let ok_bb = b.append_block(func, "bw_ok");
                    b.cond_br(both_int, ok_bb, deopt_bb);
                    b.position_at_end(ok_bb);
                    let a = b.load_i64(slot_vals[callee_pos + 1]);
                    let rhs = b.load_i64(slot_vals[callee_pos + 2]);
                    let res = match bw.kind {
                        0 => b.bit_and(a, rhs),
                        1 => b.bit_or(a, rhs),
                        2 => b.bit_xor(a, rhs),
                        3 | 4 => {
                            let in_range = b.icmp(ICmp::Ult, rhs, b.const_i64(64));
                            let sh_ok = b.append_block(func, "sh_ok");
                            b.cond_br(in_range, sh_ok, deopt_bb);
                            b.position_at_end(sh_ok);
                            if bw.kind == 3 {
                                b.shl(a, rhs)
                            } else {
                                b.ashr(a, rhs)
                            }
                        }
                        _ => unreachable!(),
                    };
                    b.store(b.const_i64(JIT_TAG_INT), slot_tags[callee_pos]);
                    b.store(res, slot_vals[callee_pos]);
                } else if let Some(&(_, _, gidx)) = self_call_pcs.iter().find(|&&(p, _, _)| p == pc)
                {
                    let deopt_bb =
                        make_deopt_bb(b, orig_ip, depth, Some((callee_pos as u16, gidx)));
                    let Some((h_ty, h_fn)) = self_helper_fn.filter(|_| argc == 1) else {
                        b.br(deopt_bb);
                        continue;
                    };
                    let next_depth = b.add(depth_arg, b.const_i64(1));
                    let depth_ovf = b.icmp(ICmp::Uge, next_depth, max_depth_arg);
                    let p = b.load_i64(poll_ptr);
                    let p1 = b.add(p, b.const_i64(1));
                    b.store(p1, poll_ptr);
                    let poll_hit = b.icmp(ICmp::Uge, p1, poll_limit);
                    let bail = b.bit_or(depth_ovf, poll_hit);
                    let call_bb = b.append_block(func, "sc_go");
                    b.cond_br(bail, deopt_bb, call_bb);
                    b.position_at_end(call_bb);
                    let at = scratch_call_t;
                    let av = scratch_call_v;
                    b.store(b.load_i64(slot_tags[callee_pos + 1]), at);
                    b.store(b.load_i64(slot_vals[callee_pos + 1]), av);
                    let _ = b.call(
                        h_ty,
                        h_fn,
                        &[
                            at,
                            av,
                            out_tags,
                            out_vals,
                            poll_ptr,
                            poll_limit,
                            next_depth,
                            max_depth_arg,
                            out_res,
                        ],
                    );
                    let st = b.load_i64(b.gep_i64(out_res, 0));
                    let ok = b.icmp(ICmp::Eq, st, b.const_i64(JIT_STATUS_RETURN as i64));
                    let ret_ok = b.append_block(func, "sc_ok");
                    b.cond_br(ok, ret_ok, deopt_bb);
                    b.position_at_end(ret_ok);
                    let rt = b.load_i64(b.gep_i64(out_res, 1));
                    let rv = b.load_i64(b.gep_i64(out_res, 2));
                    b.store(rt, slot_tags[callee_pos]);
                    b.store(rv, slot_vals[callee_pos]);
                } else if let Some(ig) = inlined_globals.iter().find(|g| g.pc == pc) {
                    // COMP-02: Inlined 1..=4 arg monomorphic global leaf function call.
                    let deopt_bb =
                        make_deopt_bb(b, orig_ip, depth, Some((callee_pos as u16, ig.gidx)));
                    b.position_at_end(bb);
                    let next_depth = b.add(depth_arg, b.const_i64(1));
                    let depth_ovf = b.icmp(ICmp::Uge, next_depth, max_depth_arg);
                    let p = b.load_i64(poll_ptr);
                    let p1 = b.add(p, b.const_i64(1));
                    b.store(p1, poll_ptr);
                    let poll_hit = b.icmp(ICmp::Uge, p1, poll_limit);
                    let bail = b.bit_or(depth_ovf, poll_hit);
                    let call_bb = b.append_block(func, "cgk_go");
                    b.cond_br(bail, deopt_bb, call_bb);
                    b.position_at_end(call_bb);
                    for a_idx in 0..(ig.argc as usize) {
                        let st_slot = callee_pos + 1 + a_idx;
                        b.store(
                            b.load_i64(slot_tags[st_slot]),
                            b.gep_i64(scratch_call_t, a_idx as i64),
                        );
                        b.store(
                            b.load_i64(slot_vals[st_slot]),
                            b.gep_i64(scratch_call_v, a_idx as i64),
                        );
                    }
                    let _ = b.call(
                        ig.fty,
                        ig.callee_fn,
                        &[
                            scratch_call_t,
                            scratch_call_v,
                            out_tags,
                            out_vals,
                            poll_ptr,
                            poll_limit,
                            next_depth,
                            max_depth_arg,
                            out_res,
                        ],
                    );
                    let st = b.load_i64(b.gep_i64(out_res, 0));
                    let ok = b.icmp(ICmp::Eq, st, b.const_i64(JIT_STATUS_RETURN as i64));
                    let ret_ok = b.append_block(func, "cgk_ok");
                    b.cond_br(ok, ret_ok, deopt_bb);
                    b.position_at_end(ret_ok);
                    let rt = b.load_i64(b.gep_i64(out_res, 1));
                    let rv = b.load_i64(b.gep_i64(out_res, 2));
                    b.store(rt, slot_tags[callee_pos]);
                    b.store(rv, slot_vals[callee_pos]);
                } else {
                    let deopt_bb = make_deopt_bb(b, orig_ip, depth, None);
                    b.br(deopt_bb);
                    continue;
                }
            }
            DecodedOp::FieldGetLocal => {
                // COMP-02: Direct monomorphic VInstance field slot IC load inside OSR loop.
                if let Some(&(_, js)) = direct_field_slots.iter().find(|&&(p, _)| p == pc) {
                    let hs = js as usize;
                    b.store(b.load_i64(slot_tags[hs]), slot_tags[depth]);
                    b.store(b.load_i64(slot_vals[hs]), slot_vals[depth]);
                } else {
                    let deopt_bb = make_deopt_bb(b, orig_ip, depth, pc_restore(pc));
                    b.br(deopt_bb);
                    continue;
                }
            }
            DecodedOp::FieldSetLocalPop => {
                // COMP-02: Direct monomorphic VInstance field slot IC store inside OSR loop.
                if let Some(&(_, js)) = direct_field_slots.iter().find(|&&(p, _)| p == pc) {
                    let hs = js as usize;
                    b.store(b.load_i64(slot_tags[depth - 1]), slot_tags[hs]);
                    b.store(b.load_i64(slot_vals[depth - 1]), slot_vals[hs]);
                } else {
                    let deopt_bb = make_deopt_bb(b, orig_ip, depth, pc_restore(pc));
                    b.br(deopt_bb);
                    continue;
                }
            }
            DecodedOp::FieldAugLocalPop => {
                // COMP-02: Direct monomorphic VInstance field slot IC aug-assign inside OSR loop.
                let deopt_bb = make_deopt_bb(b, orig_ip, depth, pc_restore(pc));
                b.position_at_end(bb);
                if let Some(&(_, js)) = direct_field_slots.iter().find(|&&(p, _)| p == pc) {
                    let hs = js as usize;
                    let bk = BinKind::from_u8(inst.aux);
                    guard_int(b, b.load_i64(slot_tags[hs]), deopt_bb);
                    guard_int(b, b.load_i64(slot_tags[depth - 1]), deopt_bb);
                    let lv = b.load_i64(slot_vals[hs]);
                    let rv = b.load_i64(slot_vals[depth - 1]);
                    let res = emit_i64_binop(b, bk, lv, rv, deopt_bb);
                    b.store(b.const_i64(JIT_TAG_INT), slot_tags[hs]);
                    b.store(res, slot_vals[hs]);
                } else {
                    b.br(deopt_bb);
                    continue;
                }
            }
            DecodedOp::InvokeLocal0 | DecodedOp::InvokeLocal1 | DecodedOp::Invoke => {
                // Speculative monomorphic 0..=4-arg leaf method inlining (`Phase 4` + `PERF-JIT1` + `COMP-02`).
                let Some(plan) = inlined_methods.iter().find(|m| m.pc == pc) else {
                    let deopt_bb = make_deopt_bb(b, orig_ip, depth, pc_restore(pc));
                    b.position_at_end(bb);
                    b.br(deopt_bb);
                    continue;
                };
                let (deopt_orig_ip, deopt_depth, ret_dst_slot) = match plan.args {
                    InlinedMethodArgs::None | InlinedMethodArgs::Local1(_) => {
                        (orig_ip, depth, depth)
                    }
                    InlinedMethodArgs::Stack {
                        receiver_pos,
                        rewind_orig_ip,
                        ..
                    } => (rewind_orig_ip, receiver_pos, receiver_pos),
                };
                let deopt_bb = make_deopt_bb(b, deopt_orig_ip, deopt_depth, None);
                b.position_at_end(bb);
                // Copy hoisted fields into transactionally isolated temps; commit ONLY on Return.
                for (k, hf) in hoisted_slots.iter().enumerate() {
                    let hs = hf.jit_slot as usize;
                    b.store(b.load_i64(slot_tags[hs]), tmp_f_tags[k]);
                    b.store(b.load_i64(slot_vals[hs]), tmp_f_vals[k]);
                }
                match plan.args {
                    InlinedMethodArgs::None => {}
                    InlinedMethodArgs::Local1(arg1) => {
                        let a1 = arg1 as usize;
                        b.store(b.load_i64(slot_tags[a1]), m_slot_tags[1]);
                        b.store(b.load_i64(slot_vals[a1]), m_slot_vals[1]);
                    }
                    InlinedMethodArgs::Stack {
                        receiver_pos, argc, ..
                    } => {
                        for k in 0..(argc as usize) {
                            let src_s = receiver_pos + 1 + k;
                            b.store(b.load_i64(slot_tags[src_s]), m_slot_tags[1 + k]);
                            b.store(b.load_i64(slot_vals[src_s]), m_slot_vals[1 + k]);
                        }
                    }
                }
                let m_len = plan.method_dec.insts.len();
                let m_done_bb = b.append_block(func, &format!("im_done_{pc}"));
                let mut m_blocks: Vec<Option<IrBlock>> = vec![None; m_len];
                for (mpc, slot) in m_blocks.iter_mut().enumerate().take(m_len) {
                    if plan.depths[mpc].is_some() {
                        *slot = Some(b.append_block(func, &format!("im_{pc}_{mpc}")));
                    }
                }
                b.br(m_blocks[0].unwrap());
                let find_tmp_field = |name_cidx: u16| -> Option<usize> {
                    let jit_slot = plan
                        .field_map
                        .iter()
                        .find(|&&(nc, _)| nc == name_cidx)
                        .map(|&(_, js)| js)?;
                    hoisted_slots.iter().position(|hf| hf.jit_slot == jit_slot)
                };
                let emit_m_commit_ret = |b: &OrcIrBuilder, rt: IrVal, rv: IrVal| {
                    for (k, hf) in hoisted_slots.iter().enumerate() {
                        let hs = hf.jit_slot as usize;
                        b.store(b.load_i64(tmp_f_tags[k]), slot_tags[hs]);
                        b.store(b.load_i64(tmp_f_vals[k]), slot_vals[hs]);
                    }
                    b.store(rt, slot_tags[ret_dst_slot]);
                    b.store(rv, slot_vals[ret_dst_slot]);
                    b.br(m_done_bb);
                };
                let mut m_ok = true;
                for mpc in 0..m_len {
                    let Some(md) = plan.depths[mpc] else {
                        continue;
                    };
                    let mbb = m_blocks[mpc].unwrap();
                    b.position_at_end(mbb);
                    let min = plan.method_dec.insts[mpc];
                    let m_next = mpc + 1;
                    match min.op {
                        DecodedOp::FieldGetLocal if min.a == 0 => {
                            let Some(k) = find_tmp_field(min.b) else {
                                m_ok = false;
                                break;
                            };
                            b.store(b.load_i64(tmp_f_tags[k]), m_slot_tags[md]);
                            b.store(b.load_i64(tmp_f_vals[k]), m_slot_vals[md]);
                        }
                        DecodedOp::FieldSetLocalPop if min.a == 0 => {
                            let Some(k) = find_tmp_field(min.b) else {
                                m_ok = false;
                                break;
                            };
                            b.store(b.load_i64(m_slot_tags[md - 1]), tmp_f_tags[k]);
                            b.store(b.load_i64(m_slot_vals[md - 1]), tmp_f_vals[k]);
                        }
                        DecodedOp::FieldAugLocalPop if min.a == 0 => {
                            let Some(k) = find_tmp_field(min.b) else {
                                m_ok = false;
                                break;
                            };
                            let bk = BinKind::from_u8(min.aux);
                            guard_int(b, b.load_i64(tmp_f_tags[k]), deopt_bb);
                            guard_int(b, b.load_i64(m_slot_tags[md - 1]), deopt_bb);
                            let lv = b.load_i64(tmp_f_vals[k]);
                            let rv = b.load_i64(m_slot_vals[md - 1]);
                            let res = emit_i64_binop(b, bk, lv, rv, deopt_bb);
                            b.store(b.const_i64(JIT_TAG_INT), tmp_f_tags[k]);
                            b.store(res, tmp_f_vals[k]);
                        }
                        DecodedOp::IntConst => {
                            let c = plan.method_dec.int_consts[min.a as usize];
                            b.store(b.const_i64(JIT_TAG_INT), m_slot_tags[md]);
                            b.store(b.const_i64(c), m_slot_vals[md]);
                        }
                        DecodedOp::Const => {
                            let Some(v) = plan.method.chunk.constants.get(min.a as usize) else {
                                m_ok = false;
                                break;
                            };
                            let (t, bits) = encode_scalar(v).unwrap_or((JIT_TAG_NULL, 0));
                            b.store(b.const_i64(t), m_slot_tags[md]);
                            b.store(b.const_i64(bits), m_slot_vals[md]);
                        }
                        DecodedOp::True => {
                            b.store(b.const_i64(JIT_TAG_BOOL), m_slot_tags[md]);
                            b.store(b.const_i64(1), m_slot_vals[md]);
                        }
                        DecodedOp::False => {
                            b.store(b.const_i64(JIT_TAG_BOOL), m_slot_tags[md]);
                            b.store(b.const_i64(0), m_slot_vals[md]);
                        }
                        DecodedOp::Null => {
                            b.store(b.const_i64(JIT_TAG_NULL), m_slot_tags[md]);
                            b.store(b.const_i64(0), m_slot_vals[md]);
                        }
                        DecodedOp::GetLocal => {
                            let s = min.a as usize;
                            b.store(b.load_i64(m_slot_tags[s]), m_slot_tags[md]);
                            b.store(b.load_i64(m_slot_vals[s]), m_slot_vals[md]);
                        }
                        DecodedOp::SetLocal | DecodedOp::SetLocalPop => {
                            let dst = min.a as usize;
                            b.store(b.load_i64(m_slot_tags[md - 1]), m_slot_tags[dst]);
                            b.store(b.load_i64(m_slot_vals[md - 1]), m_slot_vals[dst]);
                        }
                        DecodedOp::ConstSetLocal => {
                            let dst = min.a as usize;
                            let (t, bits) = if min.ext != u16::MAX {
                                (JIT_TAG_INT, plan.method_dec.int_consts[min.ext as usize])
                            } else {
                                let Some(v) = plan.method.chunk.constants.get(min.b as usize)
                                else {
                                    m_ok = false;
                                    break;
                                };
                                encode_scalar(v).unwrap_or((JIT_TAG_NULL, 0))
                            };
                            b.store(b.const_i64(t), m_slot_tags[dst]);
                            b.store(b.const_i64(bits), m_slot_vals[dst]);
                        }
                        DecodedOp::Dup => {
                            b.store(b.load_i64(m_slot_tags[md - 1]), m_slot_tags[md]);
                            b.store(b.load_i64(m_slot_vals[md - 1]), m_slot_vals[md]);
                        }
                        DecodedOp::Pop => {}
                        DecodedOp::BinConstPush => {
                            let c = plan.method_dec.int_consts[min.a as usize];
                            let bk = BinKind::from_u8(min.aux);
                            guard_int(b, b.load_i64(m_slot_tags[md - 1]), deopt_bb);
                            let sv = b.load_i64(m_slot_vals[md - 1]);
                            let res = emit_i64_binop(b, bk, sv, b.const_i64(c), deopt_bb);
                            b.store(res, m_slot_vals[md - 1]);
                        }
                        DecodedOp::Add
                        | DecodedOp::Sub
                        | DecodedOp::Mul
                        | DecodedOp::Div
                        | DecodedOp::Mod => {
                            let bk = match min.op {
                                DecodedOp::Add => BinKind::Add,
                                DecodedOp::Sub => BinKind::Sub,
                                DecodedOp::Mul => BinKind::Mul,
                                DecodedOp::Div => BinKind::Div,
                                _ => BinKind::Mod,
                            };
                            let lt = b.load_i64(m_slot_tags[md - 2]);
                            let rt = b.load_i64(m_slot_tags[md - 1]);
                            let both_int = b.bit_and(
                                b.icmp(ICmp::Eq, lt, b.const_i64(JIT_TAG_INT)),
                                b.icmp(ICmp::Eq, rt, b.const_i64(JIT_TAG_INT)),
                            );
                            let ibb = b.append_block(func, "im_bi");
                            b.cond_br(both_int, ibb, deopt_bb);
                            b.position_at_end(ibb);
                            let lv = b.load_i64(m_slot_vals[md - 2]);
                            let rv = b.load_i64(m_slot_vals[md - 1]);
                            let ires = emit_i64_binop(b, bk, lv, rv, deopt_bb);
                            b.store(b.const_i64(JIT_TAG_INT), m_slot_tags[md - 2]);
                            b.store(ires, m_slot_vals[md - 2]);
                        }
                        DecodedOp::AddLocalConst | DecodedOp::SubLocalConst => {
                            let dst = min.a as usize;
                            let src = min.b as usize;
                            let c = plan.method_dec.int_consts[min.c as usize];
                            let bk = if min.op == DecodedOp::AddLocalConst {
                                BinKind::Add
                            } else {
                                BinKind::Sub
                            };
                            guard_int(b, b.load_i64(m_slot_tags[src]), deopt_bb);
                            let res = emit_i64_binop(
                                b,
                                bk,
                                b.load_i64(m_slot_vals[src]),
                                b.const_i64(c),
                                deopt_bb,
                            );
                            b.store(b.const_i64(JIT_TAG_INT), m_slot_tags[dst]);
                            b.store(res, m_slot_vals[dst]);
                        }
                        DecodedOp::AddLocalConstPush
                        | DecodedOp::SubLocalConstPush
                        | DecodedOp::BinLocalConstPush => {
                            let src = min.a as usize;
                            let c = plan.method_dec.int_consts[min.b as usize];
                            let bk = match min.op {
                                DecodedOp::AddLocalConstPush => BinKind::Add,
                                DecodedOp::SubLocalConstPush => BinKind::Sub,
                                _ => BinKind::from_u8(min.aux),
                            };
                            guard_int(b, b.load_i64(m_slot_tags[src]), deopt_bb);
                            let res = emit_i64_binop(
                                b,
                                bk,
                                b.load_i64(m_slot_vals[src]),
                                b.const_i64(c),
                                deopt_bb,
                            );
                            b.store(b.const_i64(JIT_TAG_INT), m_slot_tags[md]);
                            b.store(res, m_slot_vals[md]);
                        }
                        DecodedOp::Equal
                        | DecodedOp::NotEqual
                        | DecodedOp::Less
                        | DecodedOp::LessEq
                        | DecodedOp::Greater
                        | DecodedOp::GreaterEq => {
                            let cmp = match min.op {
                                DecodedOp::Equal => CmpKind::Eq,
                                DecodedOp::NotEqual => CmpKind::Ne,
                                DecodedOp::Less => CmpKind::Lt,
                                DecodedOp::LessEq => CmpKind::Le,
                                DecodedOp::Greater => CmpKind::Gt,
                                _ => CmpKind::Ge,
                            };
                            let lt = b.load_i64(m_slot_tags[md - 2]);
                            let rt = b.load_i64(m_slot_tags[md - 1]);
                            let both_int = b.bit_and(
                                b.icmp(ICmp::Eq, lt, b.const_i64(JIT_TAG_INT)),
                                b.icmp(ICmp::Eq, rt, b.const_i64(JIT_TAG_INT)),
                            );
                            let ibb = b.append_block(func, "im_ci");
                            b.cond_br(both_int, ibb, deopt_bb);
                            b.position_at_end(ibb);
                            let c = emit_i64_cmp(
                                b,
                                cmp,
                                b.load_i64(m_slot_vals[md - 2]),
                                b.load_i64(m_slot_vals[md - 1]),
                            );
                            b.store(b.const_i64(JIT_TAG_BOOL), m_slot_tags[md - 2]);
                            b.store(b.zext_i1_to_i64(c), m_slot_vals[md - 2]);
                        }
                        DecodedOp::Jump => {
                            b.br(m_blocks[min.d as usize].unwrap());
                        }
                        DecodedOp::JumpIfFalse | DecodedOp::JumpIfTrue => {
                            let tr = emit_truthy(
                                b,
                                b.load_i64(m_slot_tags[md - 1]),
                                b.load_i64(m_slot_vals[md - 1]),
                            );
                            let take = if min.op == DecodedOp::JumpIfTrue {
                                tr
                            } else {
                                b.icmp(ICmp::Eq, tr, b.const_i1(false))
                            };
                            b.cond_br(
                                take,
                                m_blocks[min.d as usize].unwrap(),
                                m_blocks[m_next].unwrap(),
                            );
                        }
                        DecodedOp::Return => {
                            let rt = b.load_i64(m_slot_tags[md - 1]);
                            let rv = b.load_i64(m_slot_vals[md - 1]);
                            emit_m_commit_ret(b, rt, rv);
                        }
                        DecodedOp::ReturnLocal => {
                            let s = min.a as usize;
                            let rt = b.load_i64(m_slot_tags[s]);
                            let rv = b.load_i64(m_slot_vals[s]);
                            emit_m_commit_ret(b, rt, rv);
                        }
                        DecodedOp::ReturnTrue => {
                            emit_m_commit_ret(b, b.const_i64(JIT_TAG_BOOL), b.const_i64(1));
                        }
                        DecodedOp::ReturnFalse => {
                            emit_m_commit_ret(b, b.const_i64(JIT_TAG_BOOL), b.const_i64(0));
                        }
                        _ => {
                            m_ok = false;
                            break;
                        }
                    }
                    if !b.current_block_terminated() {
                        if m_next < m_len {
                            if let Some(nbb) = m_blocks[m_next] {
                                b.br(nbb);
                            } else {
                                b.br(deopt_bb);
                            }
                        } else {
                            emit_m_commit_ret(b, b.const_i64(JIT_TAG_NULL), b.const_i64(0));
                        }
                    }
                }
                if !m_ok {
                    build_ok = false;
                    break;
                }
                b.position_at_end(m_done_bb);
            }
            DecodedOp::IndexGetLocal2 => {
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let Some(&(_, vec_js, _)) = vec_op_slots.iter().find(|&&(p, _, _)| p == pc) else {
                    b.br(deopt_bb);
                    continue;
                };
                let idx_slot = inst.b as usize;
                let (base_ptr, len_or_mask, kind) = load_hoisted_vec_meta(b, vec_js as usize);
                let is_map = b.icmp(ICmp::Eq, kind, b.const_i64(3));
                let map_bb = b.append_block(func, "ig2_map");
                let seq_bb = b.append_block(func, "ig2_seq");
                let done_bb = b.append_block(func, "ig2_done");
                b.cond_br(is_map, map_bb, seq_bb);

                b.position_at_end(map_bb);
                let kt = b.load_i64(slot_tags[idx_slot]);
                let kv = b.load_i64(slot_vals[idx_slot]);
                let mv = emit_map_dense_get_i64(b, base_ptr, len_or_mask, kt, kv, deopt_bb);
                b.store(b.const_i64(JIT_TAG_INT), slot_tags[depth]);
                b.store(mv, slot_vals[depth]);
                b.br(done_bb);

                b.position_at_end(seq_bb);
                guard_local_int(b, idx_slot, deopt_bb);
                let u =
                    emit_resolve_bounds(b, b.load_i64(slot_vals[idx_slot]), len_or_mask, deopt_bb);
                let is_str = b.icmp(ICmp::Eq, kind, b.const_i64(2));
                let str_bb = b.append_block(func, "ig2_str");
                let vec_bb = b.append_block(func, "ig2_vec");
                b.cond_br(is_str, str_bb, vec_bb);

                b.position_at_end(str_bb);
                let ch = b.load_i8_zext_i64(b.gep_i8_dyn(base_ptr, u));
                let sso = b.bit_or(b.const_i64(1), b.shl(ch, b.const_i64(8)));
                b.store(b.const_i64(JIT_TAG_SSO_STR), slot_tags[depth]);
                b.store(sso, slot_vals[depth]);
                b.br(done_bb);

                b.position_at_end(vec_bb);
                let is_f64 = b.icmp(ICmp::Eq, kind, b.const_i64(1));
                let bits = b.load_i64(b.gep_i64_dyn(base_ptr, u));
                let tag = b.select(is_f64, b.const_i64(JIT_TAG_FLOAT), b.const_i64(JIT_TAG_INT));
                b.store(tag, slot_tags[depth]);
                b.store(bits, slot_vals[depth]);
                b.br(done_bb);

                b.position_at_end(done_bb);
            }
            DecodedOp::IndexGetLocalConst => {
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                if inst.aux == 1 {
                    let Some(&(_, mk_js)) = map_key_op_slots.iter().find(|&&(p, _)| p == pc) else {
                        b.br(deopt_bb);
                        continue;
                    };
                    let mt = b.load_i64(slot_tags[mk_js as usize]);
                    let mv = b.load_i64(slot_vals[mk_js as usize]);
                    b.store(mt, slot_tags[depth]);
                    b.store(mv, slot_vals[depth]);
                } else {
                    let Some(&(_, vec_js, _)) = vec_op_slots.iter().find(|&&(p, _, _)| p == pc)
                    else {
                        b.br(deopt_bb);
                        continue;
                    };
                    let Some(Value::Int(raw_i)) = chunk.constants.get(inst.b as usize) else {
                        b.br(deopt_bb);
                        continue;
                    };
                    let (base_ptr, len, kind) = load_hoisted_vec_meta(b, vec_js as usize);
                    let is_map = b.icmp(ICmp::Eq, kind, b.const_i64(3));
                    let seq_bb = b.append_block(func, "igc_seq");
                    b.cond_br(is_map, deopt_bb, seq_bb);
                    b.position_at_end(seq_bb);
                    let u = emit_resolve_bounds(b, b.const_i64(*raw_i), len, deopt_bb);
                    let is_str = b.icmp(ICmp::Eq, kind, b.const_i64(2));
                    let str_bb = b.append_block(func, "igc_str");
                    let vec_bb = b.append_block(func, "igc_vec");
                    let done_bb = b.append_block(func, "igc_done");
                    b.cond_br(is_str, str_bb, vec_bb);

                    b.position_at_end(str_bb);
                    let ch = b.load_i8_zext_i64(b.gep_i8_dyn(base_ptr, u));
                    let sso = b.bit_or(b.const_i64(1), b.shl(ch, b.const_i64(8)));
                    b.store(b.const_i64(JIT_TAG_SSO_STR), slot_tags[depth]);
                    b.store(sso, slot_vals[depth]);
                    b.br(done_bb);

                    b.position_at_end(vec_bb);
                    let is_f64 = b.icmp(ICmp::Eq, kind, b.const_i64(1));
                    let bits = b.load_i64(b.gep_i64_dyn(base_ptr, u));
                    let tag =
                        b.select(is_f64, b.const_i64(JIT_TAG_FLOAT), b.const_i64(JIT_TAG_INT));
                    b.store(tag, slot_tags[depth]);
                    b.store(bits, slot_vals[depth]);
                    b.br(done_bb);

                    b.position_at_end(done_bb);
                }
            }
            DecodedOp::IndexGet => {
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let Some(&(_, vec_js, _)) = vec_op_slots.iter().find(|&&(p, _, _)| p == pc) else {
                    b.br(deopt_bb);
                    continue;
                };
                let (base_ptr, len_or_mask, kind) = load_hoisted_vec_meta(b, vec_js as usize);
                let is_map = b.icmp(ICmp::Eq, kind, b.const_i64(3));
                let map_bb = b.append_block(func, "ig_map");
                let seq_bb = b.append_block(func, "ig_seq");
                let done_bb = b.append_block(func, "ig_done");
                b.cond_br(is_map, map_bb, seq_bb);

                b.position_at_end(map_bb);
                let kt = b.load_i64(slot_tags[depth - 1]);
                let kv = b.load_i64(slot_vals[depth - 1]);
                let mv = emit_map_dense_get_i64(b, base_ptr, len_or_mask, kt, kv, deopt_bb);
                b.store(b.const_i64(JIT_TAG_INT), slot_tags[depth - 2]);
                b.store(mv, slot_vals[depth - 2]);
                b.br(done_bb);

                b.position_at_end(seq_bb);
                guard_int(b, b.load_i64(slot_tags[depth - 1]), deopt_bb);
                let u =
                    emit_resolve_bounds(b, b.load_i64(slot_vals[depth - 1]), len_or_mask, deopt_bb);
                let is_str = b.icmp(ICmp::Eq, kind, b.const_i64(2));
                let str_bb = b.append_block(func, "ig_str");
                let vec_bb = b.append_block(func, "ig_vec");
                b.cond_br(is_str, str_bb, vec_bb);

                b.position_at_end(str_bb);
                let ch = b.load_i8_zext_i64(b.gep_i8_dyn(base_ptr, u));
                let sso = b.bit_or(b.const_i64(1), b.shl(ch, b.const_i64(8)));
                b.store(b.const_i64(JIT_TAG_SSO_STR), slot_tags[depth - 2]);
                b.store(sso, slot_vals[depth - 2]);
                b.br(done_bb);

                b.position_at_end(vec_bb);
                let is_f64 = b.icmp(ICmp::Eq, kind, b.const_i64(1));
                let bits = b.load_i64(b.gep_i64_dyn(base_ptr, u));
                let tag = b.select(is_f64, b.const_i64(JIT_TAG_FLOAT), b.const_i64(JIT_TAG_INT));
                b.store(tag, slot_tags[depth - 2]);
                b.store(bits, slot_vals[depth - 2]);
                b.br(done_bb);

                b.position_at_end(done_bb);
            }
            DecodedOp::AddLocalIndexGet2 => {
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let Some(&(_, cont_js)) = add_idx_op_slots.iter().find(|&&(p, _)| p == pc) else {
                    b.br(deopt_bb);
                    continue;
                };
                let dst_slot = inst.a as usize;
                let key_slot = inst.c as usize;
                let (base_ptr, len_or_mask, kind) = load_hoisted_vec_meta(b, cont_js as usize);
                let is_map = b.icmp(ICmp::Eq, kind, b.const_i64(3));
                let is_str = b.icmp(ICmp::Eq, kind, b.const_i64(2));
                let map_bb = b.append_block(func, "aig_map");
                let chk_seq_bb = b.append_block(func, "aig_cs");
                let vec_bb = b.append_block(func, "aig_vec");
                let int_bb = b.append_block(func, "aig_i");
                let flt_bb = b.append_block(func, "aig_f");
                let done_bb = b.append_block(func, "aig_done");
                b.cond_br(is_map, map_bb, chk_seq_bb);

                b.position_at_end(map_bb);
                guard_local_int(b, dst_slot, deopt_bb);
                let kt = b.load_i64(slot_tags[key_slot]);
                let kv = b.load_i64(slot_vals[key_slot]);
                let mv = emit_map_dense_get_i64(b, base_ptr, len_or_mask, kt, kv, deopt_bb);
                let cur_d = b.load_i64(slot_vals[dst_slot]);
                let next_d = emit_i64_binop(b, BinKind::Add, cur_d, mv, deopt_bb);
                b.store(next_d, slot_vals[dst_slot]);
                b.br(done_bb);

                b.position_at_end(chk_seq_bb);
                b.cond_br(is_str, deopt_bb, vec_bb);

                b.position_at_end(vec_bb);
                guard_local_int(b, key_slot, deopt_bb);
                let u =
                    emit_resolve_bounds(b, b.load_i64(slot_vals[key_slot]), len_or_mask, deopt_bb);
                let is_f64 = b.icmp(ICmp::Eq, kind, b.const_i64(1));
                let eptr = b.gep_i64_dyn(base_ptr, u);
                b.cond_br(is_f64, flt_bb, int_bb);

                b.position_at_end(int_bb);
                guard_local_int(b, dst_slot, deopt_bb);
                let cur_i = b.load_i64(slot_vals[dst_slot]);
                let elem_i = b.load_i64(eptr);
                let next_i = emit_i64_binop(b, BinKind::Add, cur_i, elem_i, deopt_bb);
                b.store(next_i, slot_vals[dst_slot]);
                b.br(done_bb);

                b.position_at_end(flt_bb);
                let dst_is_f = b.icmp(
                    ICmp::Eq,
                    b.load_i64(slot_tags[dst_slot]),
                    b.const_i64(JIT_TAG_FLOAT),
                );
                let fok = b.append_block(func, "aig_fok");
                b.cond_br(dst_is_f, fok, deopt_bb);
                b.position_at_end(fok);
                let cur_f = b.bitcast_i64_to_f64(b.load_i64(slot_vals[dst_slot]));
                let elem_f = b.bitcast_i64_to_f64(b.load_i64(eptr));
                b.store(
                    b.bitcast_f64_to_i64(b.fadd(cur_f, elem_f)),
                    slot_vals[dst_slot],
                );
                b.br(done_bb);

                b.position_at_end(done_bb);
            }
            DecodedOp::AddLocalMulIndex2 => {
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let Some(&(_, la_js, lb_js)) =
                    add_mul_idx_op_slots.iter().find(|&&(p, _, _)| p == pc)
                else {
                    b.br(deopt_bb);
                    continue;
                };
                let dst_slot = inst.a as usize;
                let idx_slot = inst.d as usize;
                guard_local_int(b, idx_slot, deopt_bb);
                let idx_v = b.load_i64(slot_vals[idx_slot]);
                let (pa, la_len, ka) = load_hoisted_vec_meta(b, la_js as usize);
                let (pb, lb_len, kb) = load_hoisted_vec_meta(b, lb_js as usize);
                let same_kind = b.icmp(ICmp::Eq, ka, kb);
                let is_vec = b.icmp(ICmp::Ult, ka, b.const_i64(2));
                let ok_bb = b.append_block(func, "ami_ok");
                b.cond_br(b.bit_and(same_kind, is_vec), ok_bb, deopt_bb);
                b.position_at_end(ok_bb);
                let ua = emit_resolve_bounds(b, idx_v, la_len, deopt_bb);
                let ub = emit_resolve_bounds(b, idx_v, lb_len, deopt_bb);
                let ea = b.gep_i64_dyn(pa, ua);
                let eb = b.gep_i64_dyn(pb, ub);
                let is_f64 = b.icmp(ICmp::Eq, ka, b.const_i64(1));
                let int_bb = b.append_block(func, "ami_i");
                let flt_bb = b.append_block(func, "ami_f");
                let done_bb = b.append_block(func, "ami_done");
                b.cond_br(is_f64, flt_bb, int_bb);

                b.position_at_end(int_bb);
                guard_local_int(b, dst_slot, deopt_bb);
                let prod_i =
                    emit_i64_binop(b, BinKind::Mul, b.load_i64(ea), b.load_i64(eb), deopt_bb);
                let sum_i = emit_i64_binop(
                    b,
                    BinKind::Add,
                    b.load_i64(slot_vals[dst_slot]),
                    prod_i,
                    deopt_bb,
                );
                b.store(sum_i, slot_vals[dst_slot]);
                b.br(done_bb);

                b.position_at_end(flt_bb);
                let dst_is_f = b.icmp(
                    ICmp::Eq,
                    b.load_i64(slot_tags[dst_slot]),
                    b.const_i64(JIT_TAG_FLOAT),
                );
                let fok = b.append_block(func, "ami_fok");
                b.cond_br(dst_is_f, fok, deopt_bb);
                b.position_at_end(fok);
                let fa = b.bitcast_i64_to_f64(b.load_i64(ea));
                let fb = b.bitcast_i64_to_f64(b.load_i64(eb));
                let cur_f = b.bitcast_i64_to_f64(b.load_i64(slot_vals[dst_slot]));
                b.store(
                    b.bitcast_f64_to_i64(b.fadd(cur_f, b.fmul(fa, fb))),
                    slot_vals[dst_slot],
                );
                b.br(done_bb);

                b.position_at_end(done_bb);
            }
            DecodedOp::InvokeLenLocal => {
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let Some(&(_, len_js)) = len_op_slots.iter().find(|&&(p, _)| p == pc) else {
                    b.br(deopt_bb);
                    continue;
                };
                let len_v = b.load_i64(slot_vals[len_js as usize]);
                b.store(b.const_i64(JIT_TAG_INT), slot_tags[depth]);
                b.store(len_v, slot_vals[depth]);
            }
            DecodedOp::Len => {
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let Some(&(_, len_js)) = len_op_slots.iter().find(|&&(p, _)| p == pc) else {
                    b.br(deopt_bb);
                    continue;
                };
                let len_v = b.load_i64(slot_vals[len_js as usize]);
                b.store(b.const_i64(JIT_TAG_INT), slot_tags[depth - 1]);
                b.store(len_v, slot_vals[depth - 1]);
            }
            DecodedOp::AddLocalLen => {
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let Some(&(_, len_js)) = len_op_slots.iter().find(|&&(p, _)| p == pc) else {
                    b.br(deopt_bb);
                    continue;
                };
                let dst_slot = inst.a as usize;
                guard_local_int(b, dst_slot, deopt_bb);
                let cur_i = b.load_i64(slot_vals[dst_slot]);
                let len_v = b.load_i64(slot_vals[len_js as usize]);
                let next_i = emit_i64_binop(b, BinKind::Add, cur_i, len_v, deopt_bb);
                b.store(next_i, slot_vals[dst_slot]);
            }
            DecodedOp::IndexSetLocal3
            | DecodedOp::IndexSetLocalPop
            | DecodedOp::IndexSetLocalConst => {
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let Some(&(_, vec_js, _)) = vec_op_slots.iter().find(|&&(p, _, _)| p == pc) else {
                    b.br(deopt_bb);
                    continue;
                };
                let (idx_val, val_slot) = match inst.op {
                    DecodedOp::IndexSetLocal3 => {
                        let i_s = inst.b as usize;
                        guard_local_int(b, i_s, deopt_bb);
                        (b.load_i64(slot_vals[i_s]), inst.c as usize)
                    }
                    DecodedOp::IndexSetLocalPop => {
                        let i_s = inst.b as usize;
                        guard_local_int(b, i_s, deopt_bb);
                        (b.load_i64(slot_vals[i_s]), depth - 1)
                    }
                    _ => (b.const_i64(dec.int_consts[inst.c as usize]), depth - 1),
                };
                let (base_ptr, len, kind) = load_hoisted_vec_meta(b, vec_js as usize);
                let is_vec = b.icmp(ICmp::Ult, kind, b.const_i64(2));
                let vec_bb = b.append_block(func, "vset_v");
                b.cond_br(is_vec, vec_bb, deopt_bb);
                b.position_at_end(vec_bb);
                let is_f64 = b.icmp(ICmp::Eq, kind, b.const_i64(1));
                let u = emit_resolve_bounds(b, idx_val, len, deopt_bb);
                let vt = b.load_i64(slot_tags[val_slot]);
                let expected_tag =
                    b.select(is_f64, b.const_i64(JIT_TAG_FLOAT), b.const_i64(JIT_TAG_INT));
                let tag_ok = b.icmp(ICmp::Eq, vt, expected_tag);
                let store_bb = b.append_block(func, "vset_ok");
                b.cond_br(tag_ok, store_bb, deopt_bb);
                b.position_at_end(store_bb);
                let vv = b.load_i64(slot_vals[val_slot]);
                b.store(vv, b.gep_i64_dyn(base_ptr, u));
            }
            DecodedOp::IndexAugLocal => {
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let Some(&(_, vec_js, _)) = vec_op_slots.iter().find(|&&(p, _, _)| p == pc) else {
                    b.br(deopt_bb);
                    continue;
                };
                let op1 = BinKind::from_u8(inst.aux & 7);
                let mode = inst.aux >> 3;
                let i_slot = inst.b as usize;
                guard_local_int(b, i_slot, deopt_bb);
                let (base_ptr, len, kind) = load_hoisted_vec_meta(b, vec_js as usize);
                let is_vec = b.icmp(ICmp::Ult, kind, b.const_i64(2));
                let vec_bb = b.append_block(func, "vaug_v");
                b.cond_br(is_vec, vec_bb, deopt_bb);
                b.position_at_end(vec_bb);
                let is_f64 = b.icmp(ICmp::Eq, kind, b.const_i64(1));
                let u = emit_resolve_bounds(b, b.load_i64(slot_vals[i_slot]), len, deopt_bb);

                let (rhs_t, rhs_v) = match mode {
                    0 => (
                        b.load_i64(slot_tags[depth - 1]),
                        b.load_i64(slot_vals[depth - 1]),
                    ),
                    1 => {
                        let rs = inst.c as usize;
                        (b.load_i64(slot_tags[rs]), b.load_i64(slot_vals[rs]))
                    }
                    2 => (
                        b.const_i64(JIT_TAG_INT),
                        b.const_i64(dec.int_consts[inst.c as usize]),
                    ),
                    3 => {
                        let op2 = BinKind::from_u8(inst.ext as u8);
                        let j_slot = (inst.c >> 8) as usize;
                        let u_slot = (inst.c & 0xff) as usize;
                        guard_local_int(b, j_slot, deopt_bb);
                        guard_local_int(b, u_slot, deopt_bb);
                        let iv = emit_i64_binop(
                            b,
                            op2,
                            b.load_i64(slot_vals[j_slot]),
                            b.load_i64(slot_vals[u_slot]),
                            deopt_bb,
                        );
                        (b.const_i64(JIT_TAG_INT), iv)
                    }
                    _ => {
                        b.br(deopt_bb);
                        continue;
                    }
                };
                let eptr = b.gep_i64_dyn(base_ptr, u);
                let int_bb = b.append_block(func, "vaug_i");
                let flt_bb = b.append_block(func, "vaug_f");
                let done_bb = b.append_block(func, "vaug_done");
                b.cond_br(is_f64, flt_bb, int_bb);

                b.position_at_end(int_bb);
                guard_int(b, rhs_t, deopt_bb);
                let cur_i = b.load_i64(eptr);
                let next_i = emit_i64_binop(b, op1, cur_i, rhs_v, deopt_bb);
                b.store(next_i, eptr);
                b.br(done_bb);

                b.position_at_end(flt_bb);
                let r_is_f = b.icmp(ICmp::Eq, rhs_t, b.const_i64(JIT_TAG_FLOAT));
                let f_ok_bb = b.append_block(func, "vaug_fok");
                b.cond_br(r_is_f, f_ok_bb, deopt_bb);
                b.position_at_end(f_ok_bb);
                let cur_f = b.bitcast_i64_to_f64(b.load_i64(eptr));
                let rhs_f = b.bitcast_i64_to_f64(rhs_v);
                let next_f = emit_f64_binop(b, op1, cur_f, rhs_f);
                b.store(b.bitcast_f64_to_i64(next_f), eptr);
                b.br(done_bb);

                b.position_at_end(done_bb);
            }
            DecodedOp::CmpEqStrIndexLocal => {
                let deopt_bb = make_pc_deopt(b, pc_restore(pc));
                b.position_at_end(bb);
                let Some(&(_, s1_js, s2_js)) = str_cmp_slots.iter().find(|&&(p, _, _)| p == pc)
                else {
                    b.br(deopt_bb);
                    continue;
                };
                let i_slot = (inst.a & 0xff) as usize;
                let j_slot = (inst.b & 0xff) as usize;
                let off1 = ((inst.c >> 8) as u8 as i8) as i64;
                let off2 = ((inst.c & 0xff) as u8 as i8) as i64;
                let is_ne = (inst.aux & 1) != 0;
                let has_jump = (inst.aux & 2) != 0;
                let is_jtrue = (inst.aux & 4) != 0;

                guard_local_int(b, i_slot, deopt_bb);
                guard_local_int(b, j_slot, deopt_bb);
                let idx1 = if off1 == 0 {
                    b.load_i64(slot_vals[i_slot])
                } else {
                    let (v, ovf) = b.checked_sadd(b.load_i64(slot_vals[i_slot]), b.const_i64(off1));
                    let ok = b.append_block(func, "scmp_o1");
                    b.cond_br(ovf, deopt_bb, ok);
                    b.position_at_end(ok);
                    v
                };
                let idx2 = if off2 == 0 {
                    b.load_i64(slot_vals[j_slot])
                } else {
                    let (v, ovf) = b.checked_sadd(b.load_i64(slot_vals[j_slot]), b.const_i64(off2));
                    let ok = b.append_block(func, "scmp_o2");
                    b.cond_br(ovf, deopt_bb, ok);
                    b.position_at_end(ok);
                    v
                };
                let len1 = b.load_i64(slot_tags[s1_js as usize]);
                let ptr1 = b.inttoptr(b.load_i64(slot_vals[s1_js as usize]));
                let len2 = b.load_i64(slot_tags[s2_js as usize]);
                let ptr2 = b.inttoptr(b.load_i64(slot_vals[s2_js as usize]));
                let u1 = emit_resolve_bounds(b, idx1, len1, deopt_bb);
                let u2 = emit_resolve_bounds(b, idx2, len2, deopt_bb);
                let ch1 = b.load_i8_zext_i64(b.gep_i8_dyn(ptr1, u1));
                let ch2 = b.load_i8_zext_i64(b.gep_i8_dyn(ptr2, u2));
                let cond = if is_ne {
                    b.icmp(ICmp::Ne, ch1, ch2)
                } else {
                    b.icmp(ICmp::Eq, ch1, ch2)
                };
                if has_jump {
                    let take = if is_jtrue {
                        cond
                    } else {
                        b.icmp(ICmp::Eq, cond, b.const_i1(false))
                    };
                    let taken_bb = b.append_block(func, "scmp_t");
                    b.cond_br(take, taken_bb, pc_blocks[next_pc].unwrap());
                    b.position_at_end(taken_bb);
                    emit_jump(b, pc, inst.d as usize, depth, &mut make_deopt_bb);
                } else {
                    b.store(b.const_i64(JIT_TAG_BOOL), slot_tags[depth]);
                    b.store(b.zext_i1_to_i64(cond), slot_vals[depth]);
                }
            }
            DecodedOp::Return => {
                let rt = b.load_i64(slot_tags[depth - 1]);
                let rv = b.load_i64(slot_vals[depth - 1]);
                b.store(b.const_i64(JIT_STATUS_RETURN as i64), b.gep_i64(out_res, 0));
                b.store(rt, b.gep_i64(out_res, 1));
                b.store(rv, b.gep_i64(out_res, 2));
                b.store(b.const_i64(0), b.gep_i64(out_res, 3));
                b.ret_void();
            }
            DecodedOp::ReturnLocal => {
                let s = inst.a as usize;
                let rt = b.load_i64(slot_tags[s]);
                let rv = b.load_i64(slot_vals[s]);
                b.store(b.const_i64(JIT_STATUS_RETURN as i64), b.gep_i64(out_res, 0));
                b.store(rt, b.gep_i64(out_res, 1));
                b.store(rv, b.gep_i64(out_res, 2));
                b.store(b.const_i64(0), b.gep_i64(out_res, 3));
                b.ret_void();
            }
            DecodedOp::ReturnTrue => {
                b.store(b.const_i64(JIT_STATUS_RETURN as i64), b.gep_i64(out_res, 0));
                b.store(b.const_i64(JIT_TAG_BOOL), b.gep_i64(out_res, 1));
                b.store(b.const_i64(1), b.gep_i64(out_res, 2));
                b.store(b.const_i64(0), b.gep_i64(out_res, 3));
                b.ret_void();
            }
            DecodedOp::ReturnFalse => {
                b.store(b.const_i64(JIT_STATUS_RETURN as i64), b.gep_i64(out_res, 0));
                b.store(b.const_i64(JIT_TAG_BOOL), b.gep_i64(out_res, 1));
                b.store(b.const_i64(0), b.gep_i64(out_res, 2));
                b.store(b.const_i64(0), b.gep_i64(out_res, 3));
                b.ret_void();
            }
            _ => {
                build_ok = false;
                break;
            }
        }

        if !b.current_block_terminated() {
            if next_pc < n {
                if let Some(nbb) = pc_blocks[next_pc] {
                    b.br(nbb);
                } else {
                    let dbb = make_deopt_bb(b, orig_ip, depth, None);
                    b.position_at_end(bb);
                    b.br(dbb);
                }
            } else {
                b.store(b.const_i64(JIT_STATUS_RETURN as i64), b.gep_i64(out_res, 0));
                b.store(b.const_i64(JIT_TAG_NULL), b.gep_i64(out_res, 1));
                b.store(b.const_i64(0), b.gep_i64(out_res, 2));
                b.store(b.const_i64(0), b.gep_i64(out_res, 3));
                b.ret_void();
            }
        }
    }

    build_ok
}

#[cfg(feature = "native")]
pub fn compile_chunk(
    chunk: &Chunk,
    dec: &DecodedChunk,
    fn_name: Option<&str>,
    arity: usize,
    code_cache_mb: usize,
) -> Option<Arc<CompiledJitFn>> {
    compile_chunk_inner(chunk, dec, fn_name, arity, code_cache_mb, false)
}

#[cfg(feature = "native")]
fn compile_chunk_inner(
    chunk: &Chunk,
    dec: &DecodedChunk,
    fn_name: Option<&str>,
    arity: usize,
    code_cache_mb: usize,
    from_bg: bool,
) -> Option<Arc<CompiledJitFn>> {
    use crate::native::llvm::orc;

    let analysis = analyze_chunk(chunk, dec, fn_name, arity)?;
    if !orc::is_available() {
        return None;
    }
    let n = dec.insts.len();
    let max_slots = analysis.max_slots;
    let est_bytes = (n * 64).max(4096);
    let base_name = fn_name.unwrap_or("anon");

    let mut deopt_points: Vec<JitDeoptPoint> = Vec::new();

    // Release active GC participation during LLVM ORC IR/machine-code compile on
    // the executing VM/worker thread (pure Rust/LLVM work with zero Value/Arc mutation)
    // so compiling never delays cooperative STW cycle collection on sibling workers.
    let _gc_blocked = if from_bg {
        None
    } else {
        Some(crate::sched::enter_blocked())
    };
    let native = match orc::compile_module(base_name, est_bytes, code_cache_mb, |b, sym| {
        let ptr_ty = b.ty_ptr();
        let i64_ty = b.ty_i64();
        let fty = b.fn_type(
            b.ty_void(),
            &[
                ptr_ty, ptr_ty, ptr_ty, ptr_ty, ptr_ty, i64_ty, i64_ty, i64_ty, ptr_ty,
            ],
        );
        let func = b.add_function(sym, fty);
        let ok = emit_ir_body(
            b,
            fty,
            func,
            chunk,
            dec,
            &analysis.depths,
            &analysis.self_call_pcs,
            &analysis.bitwise_call_pcs,
            0,
            n,
            max_slots,
            IrInitMode::FuncEntry { arity },
            &[],
            &[],
            &mut deopt_points,
        );
        if !ok {
            return Err("unsupported opcode encountered during JIT lowering".to_string());
        }
        Ok(())
    }) {
        Ok(native) => {
            jit_trace(format_args!(
                "compiled fn '{}' ({} insts, {} deopt points)",
                base_name,
                n,
                deopt_points.len()
            ));
            native
        }
        Err(e) => {
            jit_trace(format_args!("fallback fn '{}': {}", base_name, e));
            return None;
        }
    };

    Some(Arc::new(CompiledJitFn {
        native,
        arity,
        max_slots,
        deopt_points,
        guards: analysis.guards,
    }))
}

#[cfg(feature = "native")]
type LeafMethodAnalysis = (Vec<Option<usize>>, usize, Vec<(u16, u16)>);

/// Analyze a 0-arg leaf method on `self` (slot 0) for speculative inlining inside an OSR loop.
#[cfg(feature = "native")]
fn analyze_leaf_method(
    method_chunk: &Chunk,
    method_dec: &DecodedChunk,
    entry_arity: usize,
    field_resolver: &dyn Fn(&str) -> Option<u16>,
) -> Option<LeafMethodAnalysis> {
    let m_len = method_dec.insts.len();
    if m_len == 0 || m_len > 32 || !method_dec.is_method_leaf {
        return None;
    }
    let mut depths: Vec<Option<usize>> = vec![None; m_len];
    let mut worklist: Vec<(usize, usize)> = vec![(0, entry_arity)]; // slot 0 = self, 1.. = args
    let mut max_slots = entry_arity;
    let mut field_cidx_to_idx: Vec<(u16, u16)> = Vec::new();

    while let Some((pc, depth)) = worklist.pop() {
        if pc >= m_len || depth > 16 {
            return None;
        }
        if let Some(prev) = depths[pc] {
            if prev != depth {
                return None;
            }
            continue;
        }
        depths[pc] = Some(depth);
        if depth > max_slots {
            max_slots = depth;
        }
        let ins = method_dec.insts[pc];
        match ins.op {
            DecodedOp::FieldGetLocal if ins.a == 0 => {
                let name = match method_chunk.constants.get(ins.b as usize) {
                    Some(Value::Str(s)) => s.as_ref(),
                    _ => return None,
                };
                let fidx = field_resolver(name)?;
                if !field_cidx_to_idx.iter().any(|&(nc, _)| nc == ins.b) {
                    field_cidx_to_idx.push((ins.b, fidx));
                }
            }
            DecodedOp::FieldSetLocalPop | DecodedOp::FieldAugLocalPop if ins.a == 0 => {
                if depth <= entry_arity {
                    return None;
                }
                let name = match method_chunk.constants.get(ins.b as usize) {
                    Some(Value::Str(s)) => s.as_ref(),
                    _ => return None,
                };
                let fidx = field_resolver(name)?;
                if !field_cidx_to_idx.iter().any(|&(nc, _)| nc == ins.b) {
                    field_cidx_to_idx.push((ins.b, fidx));
                }
            }
            DecodedOp::IntConst
            | DecodedOp::True
            | DecodedOp::False
            | DecodedOp::Null
            | DecodedOp::Dup
            | DecodedOp::Pop
            | DecodedOp::BinConstPush
            | DecodedOp::Add
            | DecodedOp::Sub
            | DecodedOp::Mul
            | DecodedOp::Div
            | DecodedOp::Mod
            | DecodedOp::Equal
            | DecodedOp::NotEqual
            | DecodedOp::Less
            | DecodedOp::LessEq
            | DecodedOp::Greater
            | DecodedOp::GreaterEq
            | DecodedOp::Return
            | DecodedOp::ReturnTrue
            | DecodedOp::ReturnFalse => {}
            DecodedOp::Const => {
                if !matches!(
                    method_chunk.constants.get(ins.a as usize),
                    Some(Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::Null)
                ) {
                    return None;
                }
            }
            DecodedOp::GetLocal
            | DecodedOp::SetLocal
            | DecodedOp::SetLocalPop
            | DecodedOp::ReturnLocal
            | DecodedOp::AddLocalConstPush
            | DecodedOp::SubLocalConstPush
            | DecodedOp::BinLocalConstPush => {
                if ins.a == 0 || (ins.a as usize) >= depth {
                    return None;
                }
            }
            DecodedOp::ConstSetLocal => {
                if ins.a == 0 || (ins.a as usize) >= depth {
                    return None;
                }
                if ins.ext == u16::MAX
                    && !matches!(
                        method_chunk.constants.get(ins.b as usize),
                        Some(Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::Null)
                    )
                {
                    return None;
                }
            }
            DecodedOp::AddLocalConst | DecodedOp::SubLocalConst => {
                if ins.a == 0
                    || ins.b == 0
                    || (ins.a as usize) >= depth
                    || (ins.b as usize) >= depth
                {
                    return None;
                }
            }
            DecodedOp::Jump | DecodedOp::JumpIfFalse | DecodedOp::JumpIfTrue => {
                // Acyclic only for inlined 0-arg leaf methods.
                if (ins.d as usize) <= pc || (ins.d as usize) >= m_len {
                    return None;
                }
            }
            _ => return None,
        }

        let (pop, push) = match ins.op {
            DecodedOp::FieldGetLocal => (0, 1),
            DecodedOp::FieldSetLocalPop | DecodedOp::FieldAugLocalPop => (1, 0),
            _ => stack_effect(ins),
        };
        if depth < pop {
            return None;
        }
        let next_d = depth - pop + push;
        if next_d > 16 {
            return None;
        }
        if next_d > max_slots {
            max_slots = next_d;
        }
        match ins.op {
            DecodedOp::Return
            | DecodedOp::ReturnLocal
            | DecodedOp::ReturnTrue
            | DecodedOp::ReturnFalse => {}
            DecodedOp::Jump => worklist.push((ins.d as usize, next_d)),
            DecodedOp::JumpIfFalse | DecodedOp::JumpIfTrue => {
                worklist.push((ins.d as usize, next_d));
                if pc + 1 < m_len {
                    worklist.push((pc + 1, next_d));
                }
            }
            _ => {
                if pc + 1 < m_len {
                    worklist.push((pc + 1, next_d));
                }
            }
        }
    }
    if field_cidx_to_idx.is_empty() || field_cidx_to_idx.len() > 8 {
        return None;
    }
    Some((depths, max_slots, field_cidx_to_idx))
}

/// Compile a hot loop region (`header_pc ..= loop_end_pc`) for Tier-1 Loop-OSR (`Phase 4` + `COMP-02`),
/// with speculative monomorphic inlining of pure 1..=4-arg global functions, 0..=4-arg leaf methods,
/// direct monomorphic `VInstance` field slot IC ops, and loop-invariant `int` guard hoisting.
#[cfg(not(any(feature = "native", all(feature = "jit-x86", target_arch = "x86_64"))))]
#[allow(clippy::too_many_arguments)]
pub fn compile_osr_loop<FG, FI, FF>(
    _chunk: &Chunk,
    _dec: &DecodedChunk,
    _header_pc: usize,
    _header_depth: usize,
    _code_cache_mb: usize,
    _lookup_global: FG,
    _lookup_invoke0: FI,
    _lookup_field: FF,
) -> Option<Arc<CompiledOsrLoop>>
where
    FG: Fn(u16) -> Option<Arc<crate::value::VmFunc>>,
    FI: Fn(u16, u16) -> Option<(u64, Arc<crate::value::VmFunc>, Arc<crate::value::VmClass>)>,
    FF: Fn(u16, u16) -> Option<(u64, u16)>,
{
    None
}

#[cfg(all(not(feature = "native"), feature = "jit-x86", target_arch = "x86_64"))]
#[allow(clippy::too_many_arguments)]
pub fn compile_osr_loop<FG, FI, FF>(
    chunk: &Chunk,
    dec: &DecodedChunk,
    header_pc: usize,
    header_depth: usize,
    _code_cache_mb: usize,
    _lookup_global: FG,
    _lookup_invoke0: FI,
    _lookup_field: FF,
) -> Option<Arc<CompiledOsrLoop>>
where
    FG: Fn(u16) -> Option<Arc<crate::value::VmFunc>>,
    FI: Fn(u16, u16) -> Option<(u64, Arc<crate::value::VmFunc>, Arc<crate::value::VmClass>)>,
    FF: Fn(u16, u16) -> Option<(u64, u16)>,
{
    super::jit_x86_64::compile_osr_loop_x86(chunk, dec, header_pc, header_depth)
}

#[cfg(feature = "native")]
#[allow(clippy::too_many_arguments)]
pub fn compile_osr_loop<FG, FI, FF>(
    chunk: &Chunk,
    dec: &DecodedChunk,
    header_pc: usize,
    header_depth: usize,
    code_cache_mb: usize,
    lookup_global: FG,
    lookup_invoke0: FI,
    lookup_field: FF,
) -> Option<Arc<CompiledOsrLoop>>
where
    FG: Fn(u16) -> Option<Arc<crate::value::VmFunc>>,
    FI: Fn(u16, u16) -> Option<(u64, Arc<crate::value::VmFunc>, Arc<crate::value::VmClass>)>,
    FF: Fn(u16, u16) -> Option<(u64, u16)>,
{
    compile_osr_loop_inner(
        chunk,
        dec,
        header_pc,
        header_depth,
        code_cache_mb,
        false,
        |gidx| {
            lookup_global(gidx).map(|f| OsrFnSnapshot::from_vm_func(&f, Arc::as_ptr(&f) as usize))
        },
        |slot, cidx| {
            lookup_invoke0(slot, cidx).map(|(cid, f, cls)| {
                (
                    cid,
                    OsrFnSnapshot::from_vm_func(&f, Arc::as_ptr(&f) as usize),
                    Arc::new(cls.slot_index.clone()),
                )
            })
        },
        lookup_field,
    )
}

#[cfg(feature = "native")]
#[allow(clippy::too_many_arguments)]
fn compile_osr_loop_inner<FG, FI, FF>(
    chunk: &Chunk,
    dec: &DecodedChunk,
    header_pc: usize,
    header_depth: usize,
    code_cache_mb: usize,
    from_bg: bool,
    lookup_global: FG,
    lookup_invoke0: FI,
    lookup_field: FF,
) -> Option<Arc<CompiledOsrLoop>>
where
    FG: Fn(u16) -> Option<OsrFnSnapshot>,
    FI: Fn(
        u16,
        u16,
    ) -> Option<(
        u64,
        OsrFnSnapshot,
        Arc<std::collections::HashMap<String, usize>>,
    )>,
    FF: Fn(u16, u16) -> Option<(u64, u16)>,
{
    use crate::native::llvm::orc;

    if header_depth > MAX_JIT_SLOTS || header_pc >= dec.insts.len() {
        return None;
    }
    let n = dec.insts.len();

    // Find the farthest backward jump targeting `header_pc`.
    let mut loop_end_pc = None;
    for (pc, ins) in dec.insts.iter().enumerate().skip(header_pc) {
        let is_str_cmp_j = ins.op == DecodedOp::CmpEqStrIndexLocal && (ins.aux & 2) != 0;
        if (is_str_cmp_j
            || matches!(
                ins.op,
                DecodedOp::Jump
                    | DecodedOp::JumpIfFalse
                    | DecodedOp::JumpIfTrue
                    | DecodedOp::Loop
                    | DecodedOp::IncCmpJumpLocal
                    | DecodedOp::AddLocalIncCmpJump
                    | DecodedOp::IncMulCmpJumpLocal
                    | DecodedOp::CmpJumpLocal2
                    | DecodedOp::CmpJumpLocalConst
                    | DecodedOp::MulCmpJumpLocal3
                    | DecodedOp::ModEqZeroJump
                    | DecodedOp::CallGlobal1CmpConstJump
            ))
            && ins.d as usize == header_pc
        {
            loop_end_pc = Some(pc);
        }
    }
    let loop_end_pc = loop_end_pc?;
    let end_pc_excl = loop_end_pc + 1;
    if end_pc_excl - header_pc > 256 {
        return None;
    }

    let mut guards: Vec<JitEntryGuard> = Vec::new();
    let mut push_guard = |g: JitEntryGuard| {
        let exists = guards.iter().any(|x| match (x, g) {
            (JitEntryGuard::SelfGlobal { gidx: a }, JitEntryGuard::SelfGlobal { gidx: b }) => {
                *a == b
            }
            (
                JitEntryGuard::CanonicalStringGlobal { gidx: a },
                JitEntryGuard::CanonicalStringGlobal { gidx: b },
            ) => *a == b,
            (
                JitEntryGuard::BitwiseGlobal { gidx: a, kind: ka },
                JitEntryGuard::BitwiseGlobal { gidx: b, kind: kb },
            ) => *a == b && *ka == kb,
            (
                JitEntryGuard::GlobalVFunc {
                    gidx: a,
                    func_ptr: pa,
                },
                JitEntryGuard::GlobalVFunc {
                    gidx: b,
                    func_ptr: pb,
                },
            ) => *a == b && *pa == pb,
            _ => false,
        });
        if !exists {
            guards.push(g);
        }
    };

    // Pre-scan `GetGlobal` -> bitwise 2-arg `Call` within the loop region.
    let mut is_target = vec![false; n];
    for ins in &dec.insts[header_pc..end_pc_excl] {
        let is_str_cmp_j = ins.op == DecodedOp::CmpEqStrIndexLocal && (ins.aux & 2) != 0;
        if is_str_cmp_j
            || matches!(
                ins.op,
                DecodedOp::Jump
                    | DecodedOp::JumpIfFalse
                    | DecodedOp::JumpIfTrue
                    | DecodedOp::Loop
                    | DecodedOp::IncCmpJumpLocal
                    | DecodedOp::AddLocalIncCmpJump
                    | DecodedOp::IncMulCmpJumpLocal
                    | DecodedOp::CmpJumpLocal2
                    | DecodedOp::CmpJumpLocalConst
                    | DecodedOp::MulCmpJumpLocal3
                    | DecodedOp::ModEqZeroJump
                    | DecodedOp::CallGlobal1CmpConstJump
            )
        {
            let t = ins.d as usize;
            if t >= n {
                return None;
            }
            is_target[t] = true;
        }
    }
    struct InlGlobalInfo {
        pc: usize,
        argc: u8,
        gidx: u16,
        func: OsrFnSnapshot,
        dec: Arc<DecodedChunk>,
        analysis: Analysis,
    }
    let mut inl_globals: Vec<InlGlobalInfo> = Vec::new();
    let mut bitwise_call_pcs: Vec<(usize, BitwiseCallSite)> = Vec::new();
    let mut skip_getglobal_pcs: Vec<usize> = Vec::new();
    let mut skip_getlocal_pcs: Vec<usize> = Vec::new();
    let mut pre_callee_spans: Vec<(usize, usize, u16)> = Vec::new(); // (gg_pc, call_pc, gidx)
    let mut pre_invoke_sites: Vec<(usize, usize, u16, u8)> = Vec::new(); // (gl_pc, inv_pc, obj_slot, argc)
    let mut pre_index_gets: Vec<(usize, usize, u16)> = Vec::new(); // (gl_pc, ig_pc, vec_slot)
    let mut pre_lens: Vec<(usize, usize, u16)> = Vec::new(); // (gl_pc, len_pc, obj_slot)
    {
        #[derive(Clone)]
        enum StackHint {
            None,
            Global(usize, u16, String),
            Local(usize, u16),
        }
        let mut callee_stack: Vec<StackHint> = Vec::new();
        for (pc, &target_here) in is_target
            .iter()
            .enumerate()
            .take(end_pc_excl)
            .skip(header_pc)
        {
            if target_here {
                callee_stack.clear();
            }
            let ins = dec.insts[pc];
            match ins.op {
                DecodedOp::GetGlobal => {
                    let gname = match chunk.constants.get(ins.a as usize) {
                        Some(Value::Str(s)) => s.as_ref().to_string(),
                        _ => return None,
                    };
                    callee_stack.push(StackHint::Global(pc, ins.a, gname));
                }
                DecodedOp::GetLocal => {
                    if (ins.a as usize) < header_depth {
                        callee_stack.push(StackHint::Local(pc, ins.a));
                    } else {
                        callee_stack.push(StackHint::None);
                    }
                }
                DecodedOp::Call => {
                    let argc = ins.aux as usize;
                    if !(1..=4).contains(&argc) || callee_stack.len() < argc + 1 {
                        return None;
                    }
                    let callee_pos = callee_stack.len() - 1 - argc;
                    let StackHint::Global(gg_pc, gidx, gname) = callee_stack[callee_pos].clone()
                    else {
                        return None;
                    };
                    callee_stack.truncate(callee_pos);
                    callee_stack.push(StackHint::None);
                    if argc == 2 {
                        if let Some(kind) = bitwise_kind_of_name(&gname) {
                            skip_getglobal_pcs.push(gg_pc);
                            bitwise_call_pcs.push((pc, BitwiseCallSite { kind, gidx }));
                            pre_callee_spans.push((gg_pc, pc, gidx));
                            push_guard(JitEntryGuard::BitwiseGlobal { gidx, kind });
                            continue;
                        }
                    }
                    // COMP-02: speculative monomorphic 1..=4 arg global leaf function inlining.
                    // JIT-01: allow functions with parameter defaults to inline
                    // when this call site supplies every argument (argc ==
                    // arity); calls that omit arguments still fall back to the
                    // interpreter so defaults are filled there.
                    let callee = lookup_global(gidx)?;
                    if callee.arity != argc
                        || callee.min_arity > argc
                        || callee.own_upvalues != 0
                        || callee.has_upvalues
                    {
                        return None;
                    }
                    let callee_dec = callee
                        .chunk
                        .decoded
                        .get_or_init(|| super::decode::DecodedChunk::compile(&callee.chunk))
                        .as_ref()?
                        .clone();
                    if callee_dec.insts.len() > 64 {
                        return None;
                    }
                    let ca = analyze_chunk(&callee.chunk, &callee_dec, None, argc)?;
                    if !ca.self_call_pcs.is_empty()
                        || !ca.bitwise_call_pcs.is_empty()
                        || !ca.guards.is_empty()
                    {
                        return None;
                    }
                    skip_getglobal_pcs.push(gg_pc);
                    pre_callee_spans.push((gg_pc, pc, gidx));
                    push_guard(JitEntryGuard::GlobalVFunc {
                        gidx,
                        func_ptr: callee.func_ptr,
                    });
                    inl_globals.push(InlGlobalInfo {
                        pc,
                        argc: argc as u8,
                        gidx,
                        func: callee,
                        dec: callee_dec,
                        analysis: ca,
                    });
                }
                DecodedOp::Invoke => {
                    let argc = ins.aux as usize;
                    if argc > 4 || callee_stack.len() < argc + 1 {
                        return None;
                    }
                    let recv_pos = callee_stack.len() - 1 - argc;
                    let StackHint::Local(gl_pc, obj_slot) = callee_stack[recv_pos] else {
                        return None;
                    };
                    let args_pure = ((gl_pc + 1)..pc).all(|k| {
                        !is_target[k]
                            && matches!(
                                dec.insts[k].op,
                                DecodedOp::GetLocal
                                    | DecodedOp::IntConst
                                    | DecodedOp::Const
                                    | DecodedOp::True
                                    | DecodedOp::False
                                    | DecodedOp::Null
                                    | DecodedOp::Dup
                            )
                    });
                    if !args_pure {
                        return None;
                    }
                    callee_stack.truncate(recv_pos);
                    callee_stack.push(StackHint::None);
                    skip_getlocal_pcs.push(gl_pc);
                    pre_invoke_sites.push((gl_pc, pc, obj_slot, argc as u8));
                }
                DecodedOp::Len => {
                    let Some(StackHint::Local(gl_pc, obj_slot)) = callee_stack.pop() else {
                        return None;
                    };
                    callee_stack.push(StackHint::None);
                    skip_getlocal_pcs.push(gl_pc);
                    pre_lens.push((gl_pc, pc, obj_slot));
                }
                DecodedOp::CallGlobal1
                | DecodedOp::InvokeLocal0
                | DecodedOp::InvokeLocal1
                | DecodedOp::FieldGetLocal
                | DecodedOp::IndexGetLocal2
                | DecodedOp::IndexGetLocalConst
                | DecodedOp::InvokeLenLocal => {
                    callee_stack.push(StackHint::None);
                }
                DecodedOp::AddLocalIndexGet2
                | DecodedOp::AddLocalMulIndex2
                | DecodedOp::AddLocalLen => {}
                DecodedOp::IndexGet => {
                    if callee_stack.len() < 2 {
                        return None;
                    }
                    let obj_pos = callee_stack.len() - 2;
                    let StackHint::Local(gl_pc, vec_slot) = callee_stack[obj_pos] else {
                        return None;
                    };
                    let idx_pure = ((gl_pc + 1)..pc).all(|k| {
                        !is_target[k]
                            && matches!(
                                dec.insts[k].op,
                                DecodedOp::GetLocal
                                    | DecodedOp::IntConst
                                    | DecodedOp::Const
                                    | DecodedOp::Add
                                    | DecodedOp::Sub
                                    | DecodedOp::Mul
                                    | DecodedOp::Div
                                    | DecodedOp::Mod
                                    | DecodedOp::AddLocalConstPush
                                    | DecodedOp::SubLocalConstPush
                                    | DecodedOp::BinLocalConstPush
                                    | DecodedOp::BinConstPush
                                    | DecodedOp::InvokeLenLocal
                                    | DecodedOp::Len
                                    | DecodedOp::Neg
                                    | DecodedOp::Dup
                            )
                    });
                    if !idx_pure {
                        return None;
                    }
                    callee_stack.truncate(obj_pos);
                    callee_stack.push(StackHint::None);
                    skip_getlocal_pcs.push(gl_pc);
                    pre_index_gets.push((gl_pc, pc, vec_slot));
                }
                DecodedOp::FieldSetLocalPop
                | DecodedOp::FieldAugLocalPop
                | DecodedOp::IndexSetLocalPop
                | DecodedOp::IndexSetLocalConst => {
                    let _ = callee_stack.pop();
                }
                DecodedOp::IndexAugLocal => {
                    if (ins.aux >> 3) == 0 {
                        let _ = callee_stack.pop();
                    }
                }
                DecodedOp::IndexSetLocal3 => {}
                DecodedOp::CmpEqStrIndexLocal => {
                    if (ins.aux & 2) == 0 {
                        callee_stack.push(StackHint::None);
                    }
                }
                DecodedOp::CallGlobal1CmpConstJump => {
                    push_guard(JitEntryGuard::CanonicalStringGlobal { gidx: ins.a });
                }
                _ => {
                    let (pop, push) = stack_effect(ins);
                    if pop > callee_stack.len() {
                        callee_stack.clear();
                    } else {
                        callee_stack.truncate(callee_stack.len() - pop);
                    }
                    for _ in 0..push {
                        callee_stack.push(StackHint::None);
                    }
                }
            }
        }
    }

    // Worklist DFS over `[header_pc .. end_pc_excl)`.
    let mut depths: Vec<Option<usize>> = vec![None; n];
    let mut worklist: Vec<(usize, usize)> = vec![(header_pc, header_depth)];
    let mut exits: Vec<(usize, usize)> = Vec::new();
    let mut max_slots = header_depth;
    let mut read_mask = 0u64;
    let mut write_mask = 0u64;
    let mut int_req_mask = 0u64;

    struct PendingMethod {
        pc: usize,
        obj_slot: u16,
        args: InlinedMethodArgs,
        class_id: u64,
        method: OsrFnSnapshot,
        method_dec: Arc<DecodedChunk>,
        depths: Vec<Option<usize>>,
        max_slots: usize,
        field_cidx_to_idx: Vec<(u16, u16)>,
    }
    let mut pending_methods: Vec<PendingMethod> = Vec::new();
    let mut pending_direct_fields: Vec<(usize, u16, u64, u16)> = Vec::new();
    let mut vec_slots: Vec<(u16, bool)> = Vec::new(); // (local_slot, writable)
    let mut vec_op_slots_raw: Vec<(usize, u16, usize)> = Vec::new(); // (pc, vec_local_slot, gl_pc)
    let mut str_slots: Vec<u16> = Vec::new();
    let mut str_cmp_slots_raw: Vec<(usize, u16, u16)> = Vec::new(); // (pc, s1_slot, s2_slot)
    let mut map_key_reqs: Vec<(u16, u16)> = Vec::new(); // (local_slot, str_key_idx)
    let mut map_key_op_raw: Vec<(usize, u16, u16)> = Vec::new(); // (pc, local_slot, str_key_idx)
    let mut len_slots: Vec<u16> = Vec::new();
    let mut len_op_raw: Vec<(usize, u16, usize)> = Vec::new(); // (pc, local_slot, gl_pc)
    let mut add_idx_op_raw: Vec<(usize, u16)> = Vec::new(); // (pc, cont_slot)
    let mut add_mul_idx_op_raw: Vec<(usize, u16, u16)> = Vec::new(); // (pc, la_slot, lb_slot)
    let mut record_vec = |slot: u16, writable: bool| -> bool {
        if (slot as usize) >= header_depth {
            return false;
        }
        if let Some(entry) = vec_slots.iter_mut().find(|(s, _)| *s == slot) {
            entry.1 |= writable;
        } else {
            vec_slots.push((slot, writable));
        }
        true
    };
    let mut record_len = |slot: u16| -> bool {
        if (slot as usize) >= header_depth {
            return false;
        }
        if !len_slots.contains(&slot) {
            len_slots.push(slot);
        }
        true
    };
    let mut record_map_key = |slot: u16, key_idx: u16| -> bool {
        if (slot as usize) >= header_depth || (key_idx as usize) >= dec.str_keys.len() {
            return false;
        }
        if !map_key_reqs.contains(&(slot, key_idx)) {
            map_key_reqs.push((slot, key_idx));
        }
        true
    };
    let mut record_str = |slot: u16| -> bool {
        if (slot as usize) >= header_depth {
            return false;
        }
        if !str_slots.contains(&slot) {
            str_slots.push(slot);
        }
        true
    };

    let mark_r = |s: usize, rm: &mut u64| {
        if s < header_depth && s < 64 {
            *rm |= 1u64 << s;
        }
    };
    let mark_w = |s: usize, wm: &mut u64| {
        if s < header_depth && s < 64 {
            *wm |= 1u64 << s;
        }
    };
    let mark_int_req = |s: usize, im: &mut u64| {
        if s < header_depth && s < 64 {
            *im |= 1u64 << s;
        }
    };

    while let Some((pc, depth)) = worklist.pop() {
        if pc >= n || depth > MAX_JIT_SLOTS {
            return None;
        }
        if pc < header_pc || pc >= end_pc_excl {
            if let Some(&(_, prev_d)) = exits.iter().find(|&&(ep, _)| ep == pc) {
                if prev_d != depth {
                    return None;
                }
            } else {
                exits.push((pc, depth));
            }
            continue;
        }
        if let Some(prev) = depths[pc] {
            if prev != depth {
                return None;
            }
            continue;
        }
        depths[pc] = Some(depth);
        if depth > max_slots {
            max_slots = depth;
        }
        let ins = dec.insts[pc];
        if ins.op == DecodedOp::GetGlobal && !skip_getglobal_pcs.contains(&pc) {
            return None;
        }
        if matches!(
            ins.op,
            DecodedOp::Return
                | DecodedOp::ReturnLocal
                | DecodedOp::ReturnTrue
                | DecodedOp::ReturnFalse
        ) {
            return None;
        }

        match ins.op {
            DecodedOp::CallGlobal1 => {
                if matches!(chunk.constants.get(ins.a as usize), Some(Value::Str(s)) if s.as_ref() == "len")
                {
                    if !record_len(ins.b) {
                        return None;
                    }
                    push_guard(JitEntryGuard::CanonicalLenGlobal { gidx: ins.a });
                    if !len_op_raw.iter().any(|&(p, _, _)| p == pc) {
                        len_op_raw.push((pc, ins.b, usize::MAX));
                    }
                } else {
                    if (ins.b as usize) >= depth {
                        return None;
                    }
                    mark_r(ins.b as usize, &mut read_mask);
                    if !inl_globals.iter().any(|g| g.pc == pc) {
                        let callee = lookup_global(ins.a)?;
                        if callee.arity != 1
                            || callee.min_arity > 1
                            || callee.own_upvalues != 0
                            || callee.has_upvalues
                        {
                            return None;
                        }
                        let callee_dec = callee
                            .chunk
                            .decoded
                            .get_or_init(|| super::decode::DecodedChunk::compile(&callee.chunk))
                            .as_ref()?
                            .clone();
                        if callee_dec.insts.len() > 64 {
                            return None;
                        }
                        let ca = analyze_chunk(&callee.chunk, &callee_dec, None, 1)?;
                        if !ca.self_call_pcs.is_empty() || !ca.bitwise_call_pcs.is_empty() {
                            return None;
                        }
                        // Callee must not require extra global guards resolved in a different chunk.
                        if !ca.guards.is_empty() {
                            return None;
                        }
                        push_guard(JitEntryGuard::GlobalVFunc {
                            gidx: ins.a,
                            func_ptr: callee.func_ptr,
                        });
                        inl_globals.push(InlGlobalInfo {
                            pc,
                            argc: 1,
                            gidx: ins.a,
                            func: callee,
                            dec: callee_dec,
                            analysis: ca,
                        });
                    }
                }
            }
            DecodedOp::FieldGetLocal
            | DecodedOp::FieldSetLocalPop
            | DecodedOp::FieldAugLocalPop => {
                if (ins.a as usize) >= header_depth {
                    return None;
                }
                if !pending_direct_fields.iter().any(|&(p, _, _, _)| p == pc) {
                    let (class_id, fidx) = lookup_field(ins.a, ins.b)?;
                    pending_direct_fields.push((pc, ins.a, class_id, fidx));
                }
            }
            DecodedOp::Invoke => {
                let &(gl_pc, _, obj_slot, argc) =
                    pre_invoke_sites.iter().find(|&&(_, p, _, _)| p == pc)?;
                if !pending_methods.iter().any(|m| m.pc == pc) {
                    let expected_arity = (argc as usize) + 1;
                    let (class_id, method, slot_index) = lookup_invoke0(obj_slot, ins.a)?;
                    if method.arity != expected_arity
                        || method.min_arity > expected_arity
                        || method.own_upvalues != 0
                        || method.has_upvalues
                    {
                        return None;
                    }
                    let method_dec = method
                        .chunk
                        .decoded
                        .get_or_init(|| super::decode::DecodedChunk::compile(&method.chunk))
                        .as_ref()?
                        .clone();
                    let (md, m_max, f_map) = analyze_leaf_method(
                        &method.chunk,
                        &method_dec,
                        expected_arity,
                        &|fname| slot_index.get(fname).map(|&idx| idx as u16),
                    )?;
                    let receiver_pos = depth.checked_sub(expected_arity)?;
                    pending_methods.push(PendingMethod {
                        pc,
                        obj_slot,
                        args: InlinedMethodArgs::Stack {
                            receiver_pos,
                            argc,
                            rewind_orig_ip: dec.insts[gl_pc].orig_ip,
                        },
                        class_id,
                        method,
                        method_dec,
                        depths: md,
                        max_slots: m_max,
                        field_cidx_to_idx: f_map,
                    });
                }
            }
            DecodedOp::InvokeLocal0 | DecodedOp::InvokeLocal1 => {
                if (ins.a as usize) >= header_depth {
                    return None;
                }
                let is_arg1 = ins.op == DecodedOp::InvokeLocal1;
                let expected_arity = if is_arg1 { 2 } else { 1 };
                if is_arg1 {
                    if (ins.d as usize) >= depth {
                        return None;
                    }
                    mark_r(ins.d as usize, &mut read_mask);
                }
                if !pending_methods.iter().any(|m| m.pc == pc) {
                    let (class_id, method, slot_index) = lookup_invoke0(ins.a, ins.b)?;
                    if method.arity != expected_arity
                        || method.min_arity > expected_arity
                        || method.own_upvalues != 0
                        || method.has_upvalues
                    {
                        return None;
                    }
                    let method_dec = method
                        .chunk
                        .decoded
                        .get_or_init(|| super::decode::DecodedChunk::compile(&method.chunk))
                        .as_ref()?
                        .clone();
                    let (md, m_max, f_map) = analyze_leaf_method(
                        &method.chunk,
                        &method_dec,
                        expected_arity,
                        &|fname| slot_index.get(fname).map(|&idx| idx as u16),
                    )?;
                    pending_methods.push(PendingMethod {
                        pc,
                        obj_slot: ins.a,
                        args: if is_arg1 {
                            InlinedMethodArgs::Local1(ins.d)
                        } else {
                            InlinedMethodArgs::None
                        },
                        class_id,
                        method,
                        method_dec,
                        depths: md,
                        max_slots: m_max,
                        field_cidx_to_idx: f_map,
                    });
                }
            }
            DecodedOp::IndexGetLocal2 => {
                if !record_vec(ins.a, false) || (ins.b as usize) >= depth {
                    return None;
                }
                mark_r(ins.b as usize, &mut read_mask);
                if !vec_op_slots_raw.iter().any(|&(p, _, _)| p == pc) {
                    vec_op_slots_raw.push((pc, ins.a, usize::MAX));
                }
            }
            DecodedOp::IndexGetLocalConst => {
                if ins.aux == 1 {
                    if !record_map_key(ins.a, ins.c) {
                        return None;
                    }
                    if !map_key_op_raw.iter().any(|&(p, _, _)| p == pc) {
                        map_key_op_raw.push((pc, ins.a, ins.c));
                    }
                } else if ins.aux == 2 && record_vec(ins.a, false) {
                    if !vec_op_slots_raw.iter().any(|&(p, _, _)| p == pc) {
                        vec_op_slots_raw.push((pc, ins.a, usize::MAX));
                    }
                } else {
                    return None;
                }
            }
            DecodedOp::AddLocalIndexGet2 => {
                if (ins.a as usize) >= depth
                    || (ins.c as usize) >= depth
                    || !record_vec(ins.b, false)
                {
                    return None;
                }
                mark_r(ins.a as usize, &mut read_mask);
                mark_w(ins.a as usize, &mut write_mask);
                mark_r(ins.c as usize, &mut read_mask);
                if !add_idx_op_raw.iter().any(|&(p, _)| p == pc) {
                    add_idx_op_raw.push((pc, ins.b));
                }
            }
            DecodedOp::AddLocalMulIndex2 => {
                if (ins.a as usize) >= depth
                    || (ins.d as usize) >= depth
                    || !record_vec(ins.b, false)
                    || !record_vec(ins.c, false)
                {
                    return None;
                }
                mark_r(ins.a as usize, &mut read_mask);
                mark_w(ins.a as usize, &mut write_mask);
                mark_r(ins.d as usize, &mut read_mask);
                if !add_mul_idx_op_raw.iter().any(|&(p, _, _)| p == pc) {
                    add_mul_idx_op_raw.push((pc, ins.b, ins.c));
                }
            }
            DecodedOp::InvokeLenLocal => {
                if !record_len(ins.a) {
                    return None;
                }
                if !len_op_raw.iter().any(|&(p, _, _)| p == pc) {
                    len_op_raw.push((pc, ins.a, usize::MAX));
                }
            }
            DecodedOp::AddLocalLen => {
                if (ins.a as usize) >= depth || !record_len(ins.b) {
                    return None;
                }
                mark_r(ins.a as usize, &mut read_mask);
                mark_w(ins.a as usize, &mut write_mask);
                if !len_op_raw.iter().any(|&(p, _, _)| p == pc) {
                    len_op_raw.push((pc, ins.b, usize::MAX));
                }
            }
            DecodedOp::Len => {
                let &(gl_pc, _, obj_slot) = pre_lens.iter().find(|&&(_, p, _)| p == pc)?;
                if !record_len(obj_slot) {
                    return None;
                }
                if !len_op_raw.iter().any(|&(p, _, _)| p == pc) {
                    len_op_raw.push((pc, obj_slot, gl_pc));
                }
            }
            DecodedOp::IndexGet => {
                let &(gl_pc, _, vec_slot) = pre_index_gets.iter().find(|&&(_, p, _)| p == pc)?;
                if !record_vec(vec_slot, false) {
                    return None;
                }
                if !vec_op_slots_raw.iter().any(|&(p, _, _)| p == pc) {
                    vec_op_slots_raw.push((pc, vec_slot, gl_pc));
                }
            }
            DecodedOp::IndexSetLocal3 => {
                if !record_vec(ins.a, true)
                    || (ins.b as usize) >= depth
                    || (ins.c as usize) >= depth
                {
                    return None;
                }
                mark_r(ins.b as usize, &mut read_mask);
                mark_r(ins.c as usize, &mut read_mask);
                if !vec_op_slots_raw.iter().any(|&(p, _, _)| p == pc) {
                    vec_op_slots_raw.push((pc, ins.a, usize::MAX));
                }
            }
            DecodedOp::IndexSetLocalPop => {
                if !record_vec(ins.a, true) || (ins.b as usize) >= depth {
                    return None;
                }
                mark_r(ins.b as usize, &mut read_mask);
                if !vec_op_slots_raw.iter().any(|&(p, _, _)| p == pc) {
                    vec_op_slots_raw.push((pc, ins.a, usize::MAX));
                }
            }
            DecodedOp::IndexSetLocalConst => {
                if ins.aux != 2 || !record_vec(ins.a, true) {
                    return None;
                }
                if !vec_op_slots_raw.iter().any(|&(p, _, _)| p == pc) {
                    vec_op_slots_raw.push((pc, ins.a, usize::MAX));
                }
            }
            DecodedOp::IndexAugLocal => {
                let mode = ins.aux >> 3;
                if mode > 3 || !record_vec(ins.a, true) || (ins.b as usize) >= depth {
                    return None;
                }
                mark_r(ins.b as usize, &mut read_mask);
                match mode {
                    1 => {
                        if (ins.c as usize) >= depth {
                            return None;
                        }
                        mark_r(ins.c as usize, &mut read_mask);
                    }
                    3 => {
                        let js = (ins.c >> 8) as usize;
                        let us = (ins.c & 0xff) as usize;
                        if js >= depth || us >= depth {
                            return None;
                        }
                        mark_r(js, &mut read_mask);
                        mark_r(us, &mut read_mask);
                    }
                    _ => {}
                }
                if !vec_op_slots_raw.iter().any(|&(p, _, _)| p == pc) {
                    vec_op_slots_raw.push((pc, ins.a, usize::MAX));
                }
            }
            DecodedOp::CmpEqStrIndexLocal => {
                let s1_slot = ins.a >> 8;
                let i_slot = (ins.a & 0xff) as usize;
                let s2_slot = ins.b >> 8;
                let j_slot = (ins.b & 0xff) as usize;
                if !record_str(s1_slot)
                    || !record_str(s2_slot)
                    || i_slot >= depth
                    || j_slot >= depth
                {
                    return None;
                }
                mark_r(i_slot, &mut read_mask);
                mark_r(j_slot, &mut read_mask);
                if !str_cmp_slots_raw.iter().any(|&(p, _, _)| p == pc) {
                    str_cmp_slots_raw.push((pc, s1_slot, s2_slot));
                }
            }
            _ => {
                let is_sso_const = matches!(ins.op, DecodedOp::Const | DecodedOp::ConstSetLocal)
                    && matches!(
                        chunk.constants.get(if ins.op == DecodedOp::Const {
                            ins.a as usize
                        } else {
                            ins.b as usize
                        }),
                        Some(Value::Str(s)) if s.is_ascii_fast() && s.len() <= 7
                    );
                if !is_sso_const && !is_supported_op(chunk, ins) {
                    return None;
                }
            }
        }

        // Validate & record scalar slot reads/writes.
        match ins.op {
            DecodedOp::GetLocal => {
                if !skip_getlocal_pcs.contains(&pc) {
                    if (ins.a as usize) >= depth {
                        return None;
                    }
                    mark_r(ins.a as usize, &mut read_mask);
                }
            }
            DecodedOp::StrAppendMark
            | DecodedOp::AddLocalConstPush
            | DecodedOp::SubLocalConstPush
            | DecodedOp::BinLocalConstPush
            | DecodedOp::CmpJumpLocalConst => {
                if (ins.a as usize) >= depth {
                    return None;
                }
                mark_r(ins.a as usize, &mut read_mask);
            }
            DecodedOp::SetLocal | DecodedOp::SetLocalPop | DecodedOp::ConstSetLocal => {
                if (ins.a as usize) >= depth {
                    return None;
                }
                mark_w(ins.a as usize, &mut write_mask);
            }
            DecodedOp::StrAppendStep => {
                if depth < 2 || (ins.a as usize) >= depth - 2 {
                    return None;
                }
            }
            DecodedOp::StrAppendFinish => {
                if depth < 2 || (ins.a as usize) >= depth - 2 {
                    return None;
                }
                mark_w(ins.a as usize, &mut write_mask);
            }
            DecodedOp::AddLocalConst | DecodedOp::SubLocalConst => {
                if (ins.a as usize) >= depth || (ins.b as usize) >= depth {
                    return None;
                }
                mark_r(ins.b as usize, &mut read_mask);
                mark_w(ins.a as usize, &mut write_mask);
            }
            DecodedOp::BinOpLocal2Set => {
                if (ins.a as usize) >= depth
                    || (ins.b as usize) >= depth
                    || (ins.c as usize) >= depth
                {
                    return None;
                }
                mark_r(ins.b as usize, &mut read_mask);
                mark_r(ins.c as usize, &mut read_mask);
                mark_w(ins.a as usize, &mut write_mask);
            }
            DecodedOp::CmpJumpLocal2 | DecodedOp::ModEqZeroJump => {
                if (ins.a as usize) >= depth || (ins.b as usize) >= depth {
                    return None;
                }
                mark_r(ins.a as usize, &mut read_mask);
                mark_r(ins.b as usize, &mut read_mask);
                if ins.op == DecodedOp::ModEqZeroJump {
                    mark_int_req(ins.a as usize, &mut int_req_mask);
                    mark_int_req(ins.b as usize, &mut int_req_mask);
                }
            }
            DecodedOp::MulCmpJumpLocal3 => {
                if (ins.a as usize) >= depth
                    || (ins.b as usize) >= depth
                    || (ins.c as usize) >= depth
                {
                    return None;
                }
                mark_r(ins.a as usize, &mut read_mask);
                mark_r(ins.b as usize, &mut read_mask);
                mark_r(ins.c as usize, &mut read_mask);
                mark_int_req(ins.a as usize, &mut int_req_mask);
                mark_int_req(ins.b as usize, &mut int_req_mask);
                mark_int_req(ins.c as usize, &mut int_req_mask);
            }
            DecodedOp::IncCmpJumpLocal => {
                let lim_is_const = (ins.aux & 1) != 0;
                if (ins.a as usize) >= depth {
                    return None;
                }
                mark_r(ins.a as usize, &mut read_mask);
                mark_w(ins.a as usize, &mut write_mask);
                if !lim_is_const {
                    if (ins.c as usize) >= depth {
                        return None;
                    }
                    mark_r(ins.c as usize, &mut read_mask);
                    mark_int_req(ins.c as usize, &mut int_req_mask);
                }
            }
            DecodedOp::AddLocalIncCmpJump => {
                let lim_is_const = (ins.aux & 1) != 0;
                if (ins.a as usize) >= depth || (ins.b as usize) >= depth {
                    return None;
                }
                mark_r(ins.a as usize, &mut read_mask);
                mark_w(ins.a as usize, &mut write_mask);
                mark_r(ins.b as usize, &mut read_mask);
                mark_w(ins.b as usize, &mut write_mask);
                if !lim_is_const {
                    if (ins.c as usize) >= depth {
                        return None;
                    }
                    mark_r(ins.c as usize, &mut read_mask);
                    mark_int_req(ins.c as usize, &mut int_req_mask);
                }
            }
            DecodedOp::IncMulCmpJumpLocal => {
                if (ins.a as usize) >= depth || (ins.c as usize) >= depth {
                    return None;
                }
                mark_r(ins.a as usize, &mut read_mask);
                mark_w(ins.a as usize, &mut write_mask);
                mark_r(ins.c as usize, &mut read_mask);
                mark_int_req(ins.c as usize, &mut int_req_mask);
            }
            DecodedOp::CallGlobal1CmpConstJump => {
                if (ins.b as usize) >= depth {
                    return None;
                }
                mark_r(ins.b as usize, &mut read_mask);
            }
            _ => {}
        }

        let (pop, push) = match ins.op {
            DecodedOp::InvokeLocal0 | DecodedOp::InvokeLocal1 | DecodedOp::FieldGetLocal => (0, 1),
            DecodedOp::FieldSetLocalPop | DecodedOp::FieldAugLocalPop => (1, 0),
            DecodedOp::Invoke => (ins.aux as usize + 1, 1),
            _ => stack_effect(ins),
        };
        if depth < pop {
            return None;
        }
        // If an instruction pops a slot below `header_depth`, bail out (keeps OSR frame intact).
        if depth - pop < header_depth {
            return None;
        }
        let next_depth = depth - pop + push;
        if next_depth > MAX_JIT_SLOTS {
            return None;
        }
        if next_depth > max_slots {
            max_slots = next_depth;
        }

        match ins.op {
            DecodedOp::Jump | DecodedOp::Loop => {
                worklist.push((ins.d as usize, next_depth));
            }
            DecodedOp::JumpIfFalse
            | DecodedOp::JumpIfTrue
            | DecodedOp::IncCmpJumpLocal
            | DecodedOp::AddLocalIncCmpJump
            | DecodedOp::IncMulCmpJumpLocal
            | DecodedOp::CmpJumpLocal2
            | DecodedOp::CmpJumpLocalConst
            | DecodedOp::MulCmpJumpLocal3
            | DecodedOp::ModEqZeroJump
            | DecodedOp::CallGlobal1CmpConstJump => {
                worklist.push((ins.d as usize, next_depth));
                if pc + 1 < n {
                    worklist.push((pc + 1, next_depth));
                }
            }
            DecodedOp::CmpEqStrIndexLocal if (ins.aux & 2) != 0 => {
                worklist.push((ins.d as usize, next_depth));
                if pc + 1 < n {
                    worklist.push((pc + 1, next_depth));
                }
            }
            _ => {
                if pc + 1 < n {
                    worklist.push((pc + 1, next_depth));
                }
            }
        }
    }

    if exits.is_empty() {
        return None;
    }

    // Finalize hoisted instance (at most 1 non-aliased receiver per OSR loop,
    // shared across both direct field IC ops and inlined leaf method calls).
    let mut hoisted_instance: Option<OsrHoistedInstance> = None;
    let mut inlined_methods: Vec<InlinedMethodPlan> = Vec::new();
    let mut direct_field_slots: Vec<(usize, u16)> = Vec::new();
    let mut total_max_slots = max_slots;
    if !pending_methods.is_empty() || !pending_direct_fields.is_empty() {
        let (obj_slot, class_id) = if let Some(pm) = pending_methods.first() {
            (pm.obj_slot, pm.class_id)
        } else {
            let &(_, os, cid, _) = pending_direct_fields.first().unwrap();
            (os, cid)
        };
        if ((read_mask | write_mask) & (1u64 << obj_slot)) != 0 {
            return None;
        }
        if pending_methods
            .iter()
            .any(|m| m.obj_slot != obj_slot || m.class_id != class_id)
            || pending_direct_fields
                .iter()
                .any(|&(_, os, cid, _)| os != obj_slot || cid != class_id)
        {
            return None;
        }
        let mut fields: Vec<OsrHoistedField> = Vec::new();
        let mut alloc_field_slot = |fidx: u16| -> Option<u16> {
            if let Some(existing) = fields.iter().find(|f| f.field_idx == fidx) {
                return Some(existing.jit_slot);
            }
            let js = total_max_slots;
            if js >= MAX_JIT_SLOTS {
                return None;
            }
            total_max_slots += 1;
            fields.push(OsrHoistedField {
                field_idx: fidx,
                jit_slot: js as u16,
            });
            Some(js as u16)
        };
        for &(pc, _, _, fidx) in &pending_direct_fields {
            let js = alloc_field_slot(fidx)?;
            direct_field_slots.push((pc, js));
        }
        for pm in pending_methods {
            let mut fmap: Vec<(u16, u16)> = Vec::new();
            for (nc, fidx) in pm.field_cidx_to_idx {
                let jit_slot = alloc_field_slot(fidx)?;
                fmap.push((nc, jit_slot));
            }
            inlined_methods.push(InlinedMethodPlan {
                pc: pm.pc,
                method: pm.method,
                method_dec: pm.method_dec,
                depths: pm.depths,
                max_slots: pm.max_slots,
                args: pm.args,
                field_map: fmap,
            });
        }
        hoisted_instance = Some(OsrHoistedInstance {
            local_slot: obj_slot,
            class_id,
            fields,
        });
    }

    // Finalize hoisted containers (`Vec`, `Str`, `Map` keys, `len()`, `P3-4` / Phase 2).
    let mut hoisted_vecs: Vec<OsrHoistedVec> = Vec::with_capacity(vec_slots.len());
    let mut hoisted_strs: Vec<OsrHoistedStr> = Vec::with_capacity(str_slots.len());
    let mut hoisted_map_keys: Vec<OsrHoistedMapKey> = Vec::with_capacity(map_key_reqs.len());
    let mut hoisted_lens: Vec<OsrHoistedLen> = Vec::with_capacity(len_slots.len());
    let mut vec_op_slots: Vec<(usize, u16, usize)> = Vec::with_capacity(vec_op_slots_raw.len());
    let mut str_cmp_slots: Vec<(usize, u16, u16)> = Vec::with_capacity(str_cmp_slots_raw.len());
    let mut map_key_op_slots: Vec<(usize, u16)> = Vec::with_capacity(map_key_op_raw.len());
    let mut len_op_slots: Vec<(usize, u16)> = Vec::with_capacity(len_op_raw.len());
    let mut add_idx_op_slots: Vec<(usize, u16)> = Vec::with_capacity(add_idx_op_raw.len());
    let mut add_mul_idx_op_slots: Vec<(usize, u16, u16)> =
        Vec::with_capacity(add_mul_idx_op_raw.len());
    for &(slot, writable) in &vec_slots {
        if ((read_mask | write_mask) & (1u64 << slot)) != 0
            || hoisted_instance
                .as_ref()
                .is_some_and(|h| h.local_slot == slot)
            || str_slots.contains(&slot)
            || (writable && map_key_reqs.iter().any(|&(s, _)| s == slot))
            || total_max_slots >= MAX_JIT_SLOTS
        {
            return None;
        }
        hoisted_vecs.push(OsrHoistedVec {
            local_slot: slot,
            jit_slot: total_max_slots as u16,
            writable,
        });
        total_max_slots += 1;
    }
    for &slot in &str_slots {
        if ((read_mask | write_mask) & (1u64 << slot)) != 0
            || hoisted_instance
                .as_ref()
                .is_some_and(|h| h.local_slot == slot)
            || total_max_slots >= MAX_JIT_SLOTS
        {
            return None;
        }
        hoisted_strs.push(OsrHoistedStr {
            local_slot: slot,
            jit_slot: total_max_slots as u16,
        });
        total_max_slots += 1;
    }
    for &(slot, key_idx) in &map_key_reqs {
        if ((read_mask | write_mask) & (1u64 << slot)) != 0
            || hoisted_instance
                .as_ref()
                .is_some_and(|h| h.local_slot == slot)
            || total_max_slots >= MAX_JIT_SLOTS
        {
            return None;
        }
        hoisted_map_keys.push(OsrHoistedMapKey {
            local_slot: slot,
            str_key_idx: key_idx,
            jit_slot: total_max_slots as u16,
            cached_map_ptr: AtomicUsize::new(0),
            cached_gen: AtomicU64::new(u64::MAX),
            cached_idx: std::sync::atomic::AtomicU32::new(0),
        });
        total_max_slots += 1;
    }
    for &slot in &len_slots {
        if ((read_mask | write_mask) & (1u64 << slot)) != 0
            || hoisted_instance
                .as_ref()
                .is_some_and(|h| h.local_slot == slot)
            || total_max_slots >= MAX_JIT_SLOTS
        {
            return None;
        }
        hoisted_lens.push(OsrHoistedLen {
            local_slot: slot,
            jit_slot: total_max_slots as u16,
        });
        total_max_slots += 1;
    }
    for (pc, slot, gl_pc) in vec_op_slots_raw {
        let js = hoisted_vecs
            .iter()
            .find(|v| v.local_slot == slot)
            .map(|v| v.jit_slot)?;
        vec_op_slots.push((pc, js, gl_pc));
    }
    for (pc, s1, s2) in str_cmp_slots_raw {
        let js1 = hoisted_strs
            .iter()
            .find(|s| s.local_slot == s1)
            .map(|s| s.jit_slot)?;
        let js2 = hoisted_strs
            .iter()
            .find(|s| s.local_slot == s2)
            .map(|s| s.jit_slot)?;
        str_cmp_slots.push((pc, js1, js2));
    }
    for (pc, slot, key_idx) in map_key_op_raw {
        let js = hoisted_map_keys
            .iter()
            .find(|m| m.local_slot == slot && m.str_key_idx == key_idx)
            .map(|m| m.jit_slot)?;
        map_key_op_slots.push((pc, js));
    }
    for (pc, slot, _gl_pc) in len_op_raw {
        let js = hoisted_lens
            .iter()
            .find(|l| l.local_slot == slot)
            .map(|l| l.jit_slot)?;
        len_op_slots.push((pc, js));
    }
    for (pc, cont_slot) in add_idx_op_raw {
        let js = hoisted_vecs
            .iter()
            .find(|v| v.local_slot == cont_slot)
            .map(|v| v.jit_slot)?;
        add_idx_op_slots.push((pc, js));
    }
    for (pc, la_slot, lb_slot) in add_mul_idx_op_raw {
        let ja = hoisted_vecs
            .iter()
            .find(|v| v.local_slot == la_slot)
            .map(|v| v.jit_slot)?;
        let jb = hoisted_vecs
            .iter()
            .find(|v| v.local_slot == lb_slot)
            .map(|v| v.jit_slot)?;
        add_mul_idx_op_slots.push((pc, ja, jb));
    }

    // Check `orc::is_available()` only after full static eligibility & slot checks (`P3-1`).
    if !orc::is_available() {
        return None;
    }

    // Build per-PC rewind table for deopts inside skipped-`GetLocal` `IndexGet` / `Len` spans (`P3-4`).
    let mut rewind_deopts: Vec<(usize, u32, usize)> = Vec::new();
    for &(gl_pc, ig_pc, _) in pre_index_gets.iter().chain(pre_lens.iter()) {
        if let Some(gl_depth) = depths[gl_pc] {
            let gl_orig_ip = dec.insts[gl_pc].orig_ip;
            for k in (gl_pc + 1)..=ig_pc {
                rewind_deopts.push((k, gl_orig_ip, gl_depth));
            }
        }
    }

    // Build per-PC callee-restore table for any deopt inside a skipped-`GetGlobal` span.
    let mut callee_restores: Vec<(usize, u16, u16)> = Vec::new();
    for &(gg_pc, call_pc, gidx) in &pre_callee_spans {
        if let Some(callee_pos) = depths[gg_pc] {
            for k in (gg_pc + 1)..=call_pc {
                callee_restores.push((k, callee_pos as u16, gidx));
            }
        }
    }
    let hoisted_int_mask = (read_mask & !write_mask) & int_req_mask;

    let est_bytes = ((end_pc_excl - header_pc) * 64 + inl_globals.len() * 2048).max(4096);
    let active_mask = read_mask | write_mask;
    let hoisted_fields_ref: Vec<OsrHoistedField> = hoisted_instance
        .as_ref()
        .map(|h| h.fields.clone())
        .unwrap_or_default();
    let mut deopt_points: Vec<JitDeoptPoint> = Vec::new();

    let _gc_blocked = if from_bg {
        None
    } else {
        Some(crate::sched::enter_blocked())
    };
    let native = match orc::compile_module("osr", est_bytes, code_cache_mb, |b, sym| {
        let ptr_ty = b.ty_ptr();
        let i64_ty = b.ty_i64();
        let fty = b.fn_type(
            b.ty_void(),
            &[
                ptr_ty, ptr_ty, ptr_ty, ptr_ty, ptr_ty, i64_ty, i64_ty, i64_ty, ptr_ty,
            ],
        );

        // Emit unique inlined global 1..=4 arg callees into this same module so LLVM's
        // `cgscc(inline)` inlines them directly into the OSR loop body.
        let mut emitted_by_ptr: Vec<(usize, orc::IrVal)> = Vec::new();
        let mut inlined_global_ir: Vec<InlinedGlobalIr> = Vec::new();
        for (idx, ig) in inl_globals.iter().enumerate() {
            let fptr = ig.func.func_ptr;
            let callee_fn =
                if let Some(&(_, existing)) = emitted_by_ptr.iter().find(|&&(p, _)| p == fptr) {
                    existing
                } else {
                    let hfn = b.add_function(&format!("{sym}_inl_{idx}"), fty);
                    let mut dummy_deopts = Vec::new();
                    let h_ok = emit_ir_body(
                        b,
                        fty,
                        hfn,
                        &ig.func.chunk,
                        &ig.dec,
                        &ig.analysis.depths,
                        &ig.analysis.self_call_pcs,
                        &ig.analysis.bitwise_call_pcs,
                        0,
                        ig.dec.insts.len(),
                        ig.analysis.max_slots,
                        IrInitMode::FuncEntry {
                            arity: ig.argc as usize,
                        },
                        &[],
                        &[],
                        &mut dummy_deopts,
                    );
                    if !h_ok {
                        return Err("failed lowering inlined global callee".to_string());
                    }
                    emitted_by_ptr.push((fptr, hfn));
                    hfn
                };
            inlined_global_ir.push(InlinedGlobalIr {
                pc: ig.pc,
                argc: ig.argc,
                gidx: ig.gidx,
                fty,
                callee_fn,
            });
        }

        let func = b.add_function(sym, fty);
        let ok = emit_ir_body(
            b,
            fty,
            func,
            chunk,
            dec,
            &depths,
            &[],
            &bitwise_call_pcs,
            header_pc,
            end_pc_excl,
            total_max_slots,
            IrInitMode::OsrLoop {
                header_pc,
                header_depth,
                active_mask,
                hoisted_int_mask,
                hoisted_fields: &hoisted_fields_ref,
                direct_field_slots: &direct_field_slots,
                skip_getlocal_pcs: &skip_getlocal_pcs,
                rewind_deopts: &rewind_deopts,
                hoisted_vecs: &hoisted_vecs,
                vec_op_slots: &vec_op_slots,
                hoisted_strs: &hoisted_strs,
                str_cmp_slots: &str_cmp_slots,
                hoisted_map_keys: &hoisted_map_keys,
                map_key_op_slots: &map_key_op_slots,
                hoisted_lens: &hoisted_lens,
                len_op_slots: &len_op_slots,
                add_idx_op_slots: &add_idx_op_slots,
                add_mul_idx_op_slots: &add_mul_idx_op_slots,
                callee_restores: &callee_restores,
                exits: &exits,
            },
            &inlined_global_ir,
            &inlined_methods,
            &mut deopt_points,
        );
        if !ok {
            return Err("unsupported opcode encountered during OSR lowering".to_string());
        }
        Ok(())
    }) {
        Ok(native) => {
            jit_trace(format_args!(
                "compiled OSR loop @pc={} ({} insts, {} deopt points)",
                header_pc,
                end_pc_excl - header_pc,
                deopt_points.len()
            ));
            native
        }
        Err(e) => {
            jit_trace(format_args!("fallback OSR loop @pc={}: {}", header_pc, e));
            return None;
        }
    };

    Some(Arc::new(CompiledOsrLoop {
        native,
        header_pc,
        header_depth,
        max_slots: total_max_slots,
        read_mask,
        write_mask,
        hoisted_instance,
        hoisted_vecs,
        hoisted_strs,
        hoisted_map_keys,
        hoisted_lens,
        deopt_points,
        guards,
    }))
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
enum BgJitJob {
    Chunk {
        chunk: Arc<Chunk>,
        dec: Arc<DecodedChunk>,
        fn_name: Option<String>,
        arity: usize,
        code_cache_mb: usize,
    },
    Osr {
        chunk: Arc<Chunk>,
        dec: Arc<DecodedChunk>,
        header_pc: usize,
        header_depth: usize,
        code_cache_mb: usize,
        snap: BgOsrSnapshot,
    },
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
fn bg_jit_sender() -> Option<&'static std::sync::mpsc::SyncSender<BgJitJob>> {
    static TX: std::sync::OnceLock<std::sync::mpsc::SyncSender<BgJitJob>> =
        std::sync::OnceLock::new();
    Some(TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<BgJitJob>(64);
        let _ = std::thread::Builder::new()
            .name("spid3r-jit-bg".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    if !crate::native::llvm::orc::is_available() {
                        continue;
                    }
                    match job {
                        BgJitJob::Chunk {
                            chunk,
                            dec,
                            fn_name,
                            arity,
                            code_cache_mb,
                        } => {
                            if dec.jit.get().is_some() {
                                continue;
                            }
                            let slot = match compile_chunk_inner(
                                &chunk,
                                &dec,
                                fn_name.as_deref(),
                                arity,
                                code_cache_mb,
                                true,
                            ) {
                                Some(compiled) => JitCacheSlot::Compiled(compiled),
                                None => JitCacheSlot::Ineligible,
                            };
                            let _ = dec.jit.set(slot);
                        }
                        BgJitJob::Osr {
                            chunk,
                            dec,
                            header_pc,
                            header_depth,
                            code_cache_mb,
                            snap,
                        } => {
                            let Some(osr_cell) = dec.osr_slot(header_pc) else {
                                continue;
                            };
                            if osr_cell.get().is_some() {
                                continue;
                            }
                            let slot = match compile_osr_loop_inner(
                                &chunk,
                                &dec,
                                header_pc,
                                header_depth,
                                code_cache_mb,
                                true,
                                |gidx| snap.globals.get(&gidx).cloned(),
                                |obj_slot, name_cidx| {
                                    snap.invokes.get(&(obj_slot, name_cidx)).cloned()
                                },
                                |obj_slot, name_cidx| {
                                    snap.fields.get(&(obj_slot, name_cidx)).copied()
                                },
                            ) {
                                Some(compiled) => OsrCacheSlot::Compiled(compiled),
                                None => OsrCacheSlot::Ineligible,
                            };
                            let is_compiled = matches!(slot, OsrCacheSlot::Compiled(_));
                            let _ = osr_cell.set(slot);
                            if is_compiled {
                                dec.has_compiled_osr
                                    .store(true, std::sync::atomic::Ordering::Release);
                            }
                        }
                    }
                }
            });
        tx
    }))
}

#[cfg(all(not(feature = "native"), feature = "jit-x86", target_arch = "x86_64"))]
pub fn enqueue_bg_chunk(
    chunk: Arc<Chunk>,
    dec: Arc<DecodedChunk>,
    fn_name: Option<String>,
    arity: usize,
    _code_cache_mb: usize,
) {
    if dec.jit.get().is_some() {
        return;
    }
    let slot = match super::jit_x86_64::compile_chunk_x86(&chunk, &dec, fn_name.as_deref(), arity) {
        Some(compiled) => JitCacheSlot::Compiled(compiled),
        None => JitCacheSlot::Ineligible,
    };
    let _ = dec.jit.set(slot);
}

#[cfg(all(not(feature = "native"), feature = "jit-x86", target_arch = "x86_64"))]
pub fn enqueue_bg_osr(
    chunk: Arc<Chunk>,
    dec: Arc<DecodedChunk>,
    header_pc: usize,
    header_depth: usize,
    _code_cache_mb: usize,
    _snap: BgOsrSnapshot,
) {
    let Some(osr_cell) = dec.osr_slot(header_pc) else {
        return;
    };
    if osr_cell.get().is_some() {
        return;
    }
    let slot = match super::jit_x86_64::compile_osr_loop_x86(&chunk, &dec, header_pc, header_depth)
    {
        Some(compiled) => OsrCacheSlot::Compiled(compiled),
        None => OsrCacheSlot::Ineligible,
    };
    let is_compiled = matches!(slot, OsrCacheSlot::Compiled(_));
    let _ = osr_cell.set(slot);
    if is_compiled {
        dec.has_compiled_osr
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

/// Non-blocking enqueue for `JitMode::Auto` function compilation (`p7_5`).
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub fn enqueue_bg_chunk(
    chunk: Arc<Chunk>,
    dec: Arc<DecodedChunk>,
    fn_name: Option<String>,
    arity: usize,
    code_cache_mb: usize,
) {
    if let Some(tx) = bg_jit_sender() {
        let _ = tx.try_send(BgJitJob::Chunk {
            chunk,
            dec,
            fn_name,
            arity,
            code_cache_mb,
        });
    }
}

/// Non-blocking enqueue for `JitMode::Auto` Loop-OSR compilation (`p7_5`).
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub fn enqueue_bg_osr(
    chunk: Arc<Chunk>,
    dec: Arc<DecodedChunk>,
    header_pc: usize,
    header_depth: usize,
    code_cache_mb: usize,
    snap: BgOsrSnapshot,
) {
    if let Some(tx) = bg_jit_sender() {
        let _ = tx.try_send(BgJitJob::Osr {
            chunk,
            dec,
            header_pc,
            header_depth,
            code_cache_mb,
            snap,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser;
    use crate::semantic;
    use crate::vm::{compile_program, Vm};
    use std::sync::Arc;

    fn run_all_modes(src: &str, name: &str) -> (i32, i32, i32, i32, Arc<crate::value::VmFunc>) {
        let prog = parser::parse_file(src, Arc::from(name)).unwrap();
        semantic::check_file(&prog, true, name).unwrap();
        let tree_res = crate::interpreter::Interp::new(Arc::from(name), Vec::new())
            .run_program(&prog)
            .unwrap();

        let (f_off, _) = compile_program(&prog, name, &[]).unwrap();
        let mut vm_off = Vm::new(Arc::from(name), Vec::new());
        vm_off.set_jit_config(JitConfig {
            mode: JitMode::Off,
            ..JitConfig::default()
        });
        let r_off = vm_off.run_compiled(Arc::new(f_off)).unwrap();

        let (f_auto, _) = compile_program(&prog, name, &[]).unwrap();
        let mut vm_auto = Vm::new(Arc::from(name), Vec::new());
        vm_auto.set_jit_config(JitConfig {
            mode: JitMode::Auto,
            threshold_calls: 20,
            threshold_osr: 1000,
            code_cache_mb: 64,
        });
        let r_auto = vm_auto.run_compiled(Arc::new(f_auto)).unwrap();

        let (f_eager, _) = compile_program(&prog, name, &[]).unwrap();
        let eager_arc = Arc::new(f_eager);
        let mut vm_eager = Vm::new(Arc::from(name), Vec::new());
        vm_eager.set_jit_config(JitConfig {
            mode: JitMode::Eager,
            threshold_calls: 1,
            threshold_osr: 1000,
            code_cache_mb: 64,
        });
        let r_eager = vm_eager.run_compiled(eager_arc.clone()).unwrap();

        (tree_res, r_off, r_auto, r_eager, eager_arc)
    }

    #[test]
    fn tier1_jit_parity_loops_recursion_bitwise_floats_and_string_cmp() {
        let src = r#"
fn fib(n: int) -> int {
    if n <= 1 { return n; }
    return fib(n - 1) + fib(n - 2);
}

fn is_prime(n: int) -> bool {
    if n < 2 { return false; }
    let d = 2;
    while d * d <= n {
        if n % d == 0 { return false; }
        d += 1;
    }
    return true;
}

fn bit_mix(x: int) -> int {
    let a = bit_xor(x, 12345);
    let b = bit_and(a, 65535);
    let c = bit_or(b, 7);
    let d = shl(c, 2);
    return shr(d, 1);
}

fn flt_acc(n: int) -> int {
    let s = 0.0;
    let i = 1;
    while i <= n {
        s = s + (i * 0.5);
        i += 1;
    }
    if s > 25.0 { return 1; }
    return 0;
}

fn eq_loop(n: int) -> int {
    let hits = 0;
    let r = 0;
    while r < n {
        let a = r % 97;
        let b = (r * 3) % 97;
        if a == b { hits += 1; }
        if string(a) == "42" { hits += 1; }
        r += 1;
    }
    return hits;
}

fn main() {
    let f = fib(16);
    let primes = 0;
    let k = 2;
    while k < 150 {
        if is_prime(k) { primes += 1; }
        k += 1;
    }
    let bm = bit_mix(42) % 1000;
    let fl = flt_acc(20);
    let eq = eq_loop(500);
    return f + primes + bm + fl + eq;
}
"#;
        let (tree_r, off_r, auto_r, eager_r, eager_arc) = run_all_modes(src, "jit_parity.matrix");
        assert_eq!(tree_r, off_r);
        assert_eq!(tree_r, auto_r);
        assert_eq!(tree_r, eager_r);

        if is_available() {
            for fname in ["fib", "is_prime", "bit_mix", "flt_acc", "eq_loop"] {
                let f = eager_arc
                    .chunk
                    .functions
                    .iter()
                    .find(|f| f.name.as_deref() == Some(fname))
                    .unwrap();
                let dec = f.chunk.decoded.get().unwrap().as_ref().unwrap();
                assert!(
                    matches!(dec.jit.get(), Some(JitCacheSlot::Compiled(_))),
                    "expected `{fname}` to compile via Tier-1 ORC v2 LLJIT"
                );
            }
        }
    }

    #[test]
    fn tier1_jit_exact_deopt_overflow_div0_budget_depth_and_guard() {
        let src = r#"
fn add_vals(a: int, b: int) -> int {
    return a + b;
}

fn div_vals(a: int, b: int) -> int {
    return a / b;
}

fn mod_vals(a: int, b: int) -> int {
    return a % b;
}

fn deep_rec(n: int) -> int {
    if n <= 0 { return 0; }
    return 1 + deep_rec(n - 1);
}

fn main() {
    let errs = 0;
    try {
        let x = add_vals(9223372036854775807, 1);
        println(x);
    } catch (e) {
        errs += 1;
    }
    try {
        let y = div_vals(10, 0);
        println(y);
    } catch (e) {
        errs += 1;
    }
    try {
        let z = div_vals(-9223372036854775807 - 1, -1);
        println(z);
    } catch (e) {
        errs += 1;
    }
    let m0 = 0;
    try {
        m0 = mod_vals(-9223372036854775807 - 1, -1);
        println(m0);
    } catch (e) {
        errs += 1;
    }
    try {
        let r = deep_rec(200);
        println(r);
    } catch (e) {
        errs += 1;
    }
    return errs * 10 + m0;
}
"#;
        let prog = parser::parse_file(src, Arc::from("jit_deopt.matrix")).unwrap();
        semantic::check_file(&prog, true, "jit_deopt.matrix").unwrap();

        let mut tree = crate::interpreter::Interp::new(Arc::from("jit_deopt.matrix"), Vec::new());
        tree.set_max_call_depth(32);
        let tree_res = tree.run_program(&prog).unwrap();

        let (f_eager, _) = compile_program(&prog, "jit_deopt.matrix", &[]).unwrap();
        let mut vm = Vm::new(Arc::from("jit_deopt.matrix"), Vec::new());
        vm.set_max_call_depth(32);
        vm.set_jit_config(JitConfig {
            mode: JitMode::Eager,
            threshold_calls: 1,
            threshold_osr: 1000,
            code_cache_mb: 64,
        });
        let jit_res = vm.run_compiled(Arc::new(f_eager)).unwrap();
        // VM-07: `i64::MIN % -1` now raises the same overflow error as
        // `i64::MIN / -1`, so all five guarded calls throw (errs == 5).
        assert_eq!(tree_res, 50);
        assert_eq!(jit_res, tree_res);

        // Verify `--budget` aborts a tight JITted loop cleanly via back-edge safepoint deopt.
        let loop_src = r#"
fn spin(n: int) -> int {
    let i = 0;
    let s = 0;
    while i < n {
        s = s + i;
        i += 1;
    }
    return s;
}
fn main() {
    return spin(5000000);
}
"#;
        let lprog = parser::parse_file(loop_src, Arc::from("jit_budget.matrix")).unwrap();
        semantic::check_file(&lprog, true, "jit_budget.matrix").unwrap();
        let (lf, _) = compile_program(&lprog, "jit_budget.matrix", &[]).unwrap();
        let _serial = crate::budget::tests::LIMIT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = crate::budget::ActiveLimitGuard::clear_for_test();
        let mut bvm = Vm::new(Arc::from("jit_budget.matrix"), Vec::new());
        bvm.set_budget(Some(crate::budget::Budget::new(2000)));
        bvm.set_jit_config(JitConfig {
            mode: JitMode::Eager,
            threshold_calls: 1,
            threshold_osr: 1000,
            code_cache_mb: 64,
        });
        let err = bvm.run_compiled(Arc::new(lf)).unwrap_err();
        drop(bvm);
        drop(_restore);
        drop(_serial);
        assert!(
            err.message.contains("budget"),
            "expected budget exhaustion under JIT, got: {}",
            err.message
        );
    }

    #[test]
    fn tier1_jit_respects_no_opt_and_prof_disable() {
        let src = r#"
fn add1(x: int) -> int { return x + 1; }
fn main() { return add1(41); }
"#;
        let prog = parser::parse_file(src, Arc::from("jit_disable.matrix")).unwrap();
        semantic::check_file(&prog, true, "jit_disable.matrix").unwrap();

        let (f1, _) = compile_program(&prog, "jit_disable.matrix", &[]).unwrap();
        let f1_arc = Arc::new(f1);
        let mut vm_noopt = Vm::new(Arc::from("jit_disable.matrix"), Vec::new());
        vm_noopt.set_opt_enabled(false);
        vm_noopt.set_jit_config(JitConfig {
            mode: JitMode::Eager,
            ..JitConfig::default()
        });
        assert_eq!(vm_noopt.run_compiled(f1_arc.clone()).unwrap(), 42);
        let add1 = f1_arc
            .chunk
            .functions
            .iter()
            .find(|f| f.name.as_deref() == Some("add1"))
            .unwrap();
        assert!(add1
            .chunk
            .decoded
            .get()
            .and_then(|o| o.as_ref())
            .and_then(|d| d.jit.get())
            .is_none());

        let (f2, _) = compile_program(&prog, "jit_disable.matrix", &[]).unwrap();
        let f2_arc = Arc::new(f2);
        let mut vm_prof = Vm::new(Arc::from("jit_disable.matrix"), Vec::new());
        vm_prof.enable_profiling();
        vm_prof.set_jit_config(JitConfig {
            mode: JitMode::Eager,
            ..JitConfig::default()
        });
        assert_eq!(vm_prof.run_compiled(f2_arc.clone()).unwrap(), 42);
        let add1_p = f2_arc
            .chunk
            .functions
            .iter()
            .find(|f| f.name.as_deref() == Some("add1"))
            .unwrap();
        assert!(add1_p
            .chunk
            .decoded
            .get()
            .and_then(|o| o.as_ref())
            .and_then(|d| d.jit.get())
            .is_none());
    }

    #[test]
    fn tier1_jit_gr4_teeth_proof_fault_injection() {
        if !is_available() {
            return;
        }
        let src = r#"
fn sum_pair(a: int, b: int) -> int {
    return a + b;
}
fn main() {
    return sum_pair(20, 22);
}
"#;
        let prog = parser::parse_file(src, Arc::from("teeth.matrix")).unwrap();
        semantic::check_file(&prog, true, "teeth.matrix").unwrap();
        let tree_res = crate::interpreter::Interp::new(Arc::from("teeth.matrix"), Vec::new())
            .run_program(&prog)
            .unwrap();

        let run_eager = || {
            let (f, _) = compile_program(&prog, "teeth.matrix", &[]).unwrap();
            let mut vm = Vm::new(Arc::from("teeth.matrix"), Vec::new());
            vm.set_jit_config(JitConfig {
                mode: JitMode::Eager,
                threshold_calls: 1,
                threshold_osr: 1000,
                code_cache_mb: 64,
            });
            vm.run_compiled(Arc::new(f)).unwrap()
        };

        // 1. Clean baseline: GREEN (`tree == vm-jit == 42`).
        set_teeth_proof_fault(false);
        assert_eq!(run_eager(), tree_res);

        // 2. Deliberate fault injected: RED (`tree (42) != vm-jit (43)`).
        set_teeth_proof_fault(true);
        let faulty = run_eager();
        set_teeth_proof_fault(false);
        assert_ne!(
            faulty, tree_res,
            "GR-4 teeth proof failed: differential check must catch injected JIT fault"
        );
        assert_eq!(faulty, 43);

        // 3. Restored: GREEN again (`tree == vm-jit == 42`).
        assert_eq!(run_eager(), tree_res);
    }

    #[test]
    fn pure_leaf_long_loop_no_livelock_and_jit_parity() {
        // Exercises a pure-leaf 1-arg function exceeding `CANCEL_POLL_INTERVAL` (1024)
        // iterations so both Tier-0 (`--jit=off`) and Tier-1 (`--jit=auto|eager`) prove
        // forward progress and exact parity.
        let src = r#"
fn sum_to(n: int) -> int {
    let s = 0;
    let i = 0;
    while i < n {
        s = s + i;
        i = i + 1;
    }
    return s;
}
fn main() {
    return sum_to(5000) % 100000;
}
"#;
        let (tree_r, off_r, auto_r, eager_r, _) = run_all_modes(src, "pure_leaf_long.matrix");
        assert_eq!(tree_r, 97500);
        assert_eq!(tree_r, off_r);
        assert_eq!(tree_r, auto_r);
        assert_eq!(tree_r, eager_r);
    }

    #[test]
    fn tier1_osr_loops_inlined_globals_methods_and_exact_deopt() {
        // 1. OSR inside `main()` with outer non-scalar locals (`t0`, string) + inlined
        //    monomorphic global `is_prime(i)` + inlined monomorphic leaf method `c.bump()`
        //    + `% 97` / `string(a) == "42"` + dense numeric list dot/sum loops.
        let src = r#"
class Counter {
    public let n;
    fn new() {
        self.n = 0;
    }
    public fn bump(self) -> int {
        self.n = self.n + 1;
        return self.n;
    }
}

fn is_prime(n: int) -> bool {
    if n < 2 { return false; }
    let d = 2;
    while d * d <= n {
        if n % d == 0 { return false; }
        d += 1;
    }
    return true;
}

fn main() {
    let label = "outer_non_scalar";
    // Loop 1: scalar arithmetic OSR inside `main()`
    let s = 0;
    let i = 0;
    while i < 3000 {
        s = s + i;
        i = i + 1;
    }

    // Loop 2: `main()` OSR with speculative monomorphic global inlining (`is_prime`)
    let primes = 0;
    let p = 2;
    while p < 2500 {
        if is_prime(p) { primes += 1; }
        p += 1;
    }

    // Loop 3: `main()` OSR with speculative monomorphic leaf method inlining (`c.bump()`)
    let c = new Counter();
    let last = 0;
    let m = 0;
    while m < 2500 {
        last = c.bump();
        m = m + 1;
    }

    // Loop 4: `main()` OSR with `% 97` and `string(a) == "42"`
    let hits = 0;
    let r = 0;
    while r < 2500 {
        let a = r % 97;
        let b = (r * 3) % 97;
        if a == b { hits += 1; }
        if string(a) == "42" { hits += 1; }
        r += 1;
    }

    // Loop 5: dense `i64` & `f64` list sum + dot product + mutation invalidation
    let xs = list();
    let ys = list();
    let fs = list();
    let k = 0;
    while k < 200 {
        xs.push(k + 1);
        ys.push(2);
        fs.push(0.5);
        k += 1;
    }
    let dot_i = 0;
    let sum_i = 0;
    let j = 0;
    while j < 200 {
        dot_i = dot_i + xs[j] * ys[j];
        j += 1;
    }
    j = 0;
    while j < 200 {
        sum_i = sum_i + xs[j];
        j += 1;
    }
    let dot_f = 0.0;
    let sum_f = 0.0;
    j = 0;
    while j < 200 {
        dot_f = dot_f + fs[j] * fs[j];
        j += 1;
    }
    j = 0;
    while j < 200 {
        sum_f = sum_f + fs[j];
        j += 1;
    }
    // Mutate list to verify dense view invalidation stays exact:
    xs[0] = 100;
    let sum_after = 0;
    j = 0;
    while j < 200 {
        sum_after = sum_after + xs[j];
        j += 1;
    }

    let fl_ok = 0;
    if dot_f == 50.0 && sum_f == 100.0 && label.len() == 16 && c.n == 2500 {
        fl_ok = 1;
    }
    return (s % 10000) + primes + last + hits + (dot_i % 1000) + (sum_after - sum_i) + fl_ok;
}
"#;
        let (tree_r, off_r, auto_r, eager_r, eager_arc) = run_all_modes(src, "phase4_osr.matrix");
        assert_eq!(tree_r, off_r);
        assert_eq!(tree_r, auto_r);
        assert_eq!(tree_r, eager_r);

        if is_available() {
            let main_fn = eager_arc
                .chunk
                .functions
                .iter()
                .find(|f| f.name.as_deref() == Some("main"))
                .unwrap();
            let main_dec = main_fn.chunk.decoded.get().unwrap().as_ref().unwrap();
            let compiled_osr_count = main_dec
                .osr_entries
                .iter()
                .filter(|(_, _, cell)| matches!(cell.get(), Some(OsrCacheSlot::Compiled(_))))
                .count();
            assert!(
                compiled_osr_count >= 4,
                "expected at least 4 OSR loops compiled in main(), got {compiled_osr_count}"
            );
        }

        // 2. Verify atomic rollback on overflow inside inlined `c.bump()` during OSR.
        let ovf_src = r#"
class MaxCounter {
    public let n;
    fn new() { self.n = 9223372036854775805; }
    public fn bump(self) -> int {
        self.n = self.n + 1;
        return self.n;
    }
}
fn main() {
    let c = new MaxCounter();
    let i = 0;
    let caught = 0;
    try {
        while i < 10 {
            let v = c.bump();
            i += 1;
        }
    } catch (e) {
        caught = 1;
    }
    // Must overflow on 3rd bump (at MAX -> MAX+1), leaving `c.n == i64::MAX` and `i == 2`.
    if caught == 1 && i == 2 && c.n == 9223372036854775807 {
        return 77;
    }
    return 0;
}
"#;
        let (tr2, off2, auto2, eag2, _) = run_all_modes(ovf_src, "phase4_osr_ovf.matrix");
        assert_eq!(tr2, 77);
        assert_eq!(tr2, off2);
        assert_eq!(tr2, auto2);
        assert_eq!(tr2, eag2);

        // 3. PERF-JIT1: 1-arg leaf method with compound field assign (`self.total += ...`)
        // compiles into OSR native code and rolls back cleanly on overflow.
        let arg1_src = r#"
class Acc {
    public let total: int;
    fn new() { self.total = 0; }
    public fn step(self, x: int) {
        self.total += (x * 3 + 1) % 97;
    }
}
fn main() {
    let a = new Acc();
    let i = 0;
    while i < 2000 {
        a.step(i);
        i += 1;
    }
    return a.total % 10000;
}
"#;
        let (tr3, off3, auto3, eag3, _prog3) = run_all_modes(arg1_src, "perf_jit1_arg1.matrix");
        assert_eq!(tr3, off3);
        assert_eq!(tr3, auto3);
        assert_eq!(tr3, eag3);
        #[cfg(feature = "native")]
        if is_available() {
            let main_fn = _prog3
                .chunk
                .functions
                .iter()
                .find(|f| f.name.as_deref() == Some("main"))
                .unwrap();
            let main_dec = main_fn.chunk.decoded.get().unwrap().as_ref().unwrap();
            let compiled_osr = main_dec
                .osr_entries
                .iter()
                .filter(|(_, _, cell)| matches!(cell.get(), Some(OsrCacheSlot::Compiled(_))))
                .count();
            assert!(
                compiled_osr >= 1,
                "expected InvokeLocal1+FieldAugLocalPop loop to OSR-compile, got {compiled_osr}"
            );
        }

        let arg1_ovf = r#"
class AccMax {
    public let total: int;
    fn new() { self.total = 9223372036854775800; }
    public fn step(self, x: int) {
        self.total += x;
    }
}
fn main() {
    let a = new AccMax();
    let i = 1;
    let caught = 0;
    try {
        while i < 10 {
            a.step(i);
            i += 1;
        }
    } catch (e) {
        caught = 1;
    }
    // 1+2+3=6 -> MAX-1, then +4 overflows at i=4 leaving total==MAX-1.
    if caught == 1 && i == 4 && a.total == 9223372036854775806 {
        return 88;
    }
    return 0;
}
"#;
        let (tr4, off4, auto4, eag4, _) = run_all_modes(arg1_ovf, "perf_jit1_arg1_ovf.matrix");
        assert_eq!(tr4, 88);
        assert_eq!(tr4, off4);
        assert_eq!(tr4, auto4);
        assert_eq!(tr4, eag4);
    }

    #[test]
    fn comp02_tier1_jit_osr_multi_arg_inline_direct_field_ic_and_invariant_guards() {
        // 1. 2-, 3-, and 4-arg monomorphic global leaf function inlining +
        //    2- and 3-arg VInstance leaf method inlining inside hot OSR loops.
        let src_multi = r#"
fn mix3(a: int, b: int, c: int) -> int {
    return (a * 3 + b * 5 - c) % 997;
}
fn mix4(a: int, b: int, c: int, d: int) -> int {
    return (a + b * 2 + c * 3 + d * 4) % 991;
}
class Meter {
    public let sum: int;
    public let count: int;
    fn new() {
        self.sum = 0;
        self.count = 0;
    }
    public fn add3(self, a: int, b: int, c: int) -> int {
        self.sum += a + b + c;
        self.count += 1;
        return self.sum;
    }
}
fn main() {
    let m = new Meter();
    let n = 1500;
    let step = 3;
    let acc = 0;
    let i = 0;
    while i < n {
        let g = mix3(i, step, 7);
        let h = mix4(i, g, step, 11);
        acc = (acc + g + h) % 100000;
        i += 1;
    }
    let j = 0;
    while j < n {
        let _ = m.add3(j, step, 2);
        j += 1;
    }
    return (acc + m.sum + m.count) % 100000;
}
"#;
        let (tr, off, auto, eag, eag_arc) = run_all_modes(src_multi, "comp02_jit_multi.matrix");
        assert_eq!(tr, off);
        assert_eq!(tr, auto);
        assert_eq!(tr, eag);
        if is_available() {
            let main_fn = eag_arc
                .chunk
                .functions
                .iter()
                .find(|f| f.name.as_deref() == Some("main"))
                .unwrap();
            let main_dec = main_fn.chunk.decoded.get().unwrap().as_ref().unwrap();
            let compiled_osr = main_dec
                .osr_entries
                .iter()
                .filter(|(_, _, cell)| matches!(cell.get(), Some(OsrCacheSlot::Compiled(_))))
                .count();
            assert!(
                compiled_osr >= 2,
                "expected both multi-arg global and multi-arg method OSR loops to compile, got {compiled_osr}"
            );
        }

        // 2. Direct monomorphic VInstance field IC (`FieldGetLocal`/`FieldSetLocalPop`/`FieldAugLocalPop`)
        //    inside an OSR loop + polymorphic class-change fallback.
        let src_field = r#"
class BoxA {
    public let x: int;
    public let y: int;
    fn new(v: int) { self.x = v; self.y = 1; }
}
class BoxB {
    public let y: int;
    public let x: int;
    fn new(v: int) { self.y = 2; self.x = v; }
}
fn drive(obj, lim: int) -> int {
    let i = 0;
    while i < lim {
        obj.x += 2;
        obj.y = obj.y + (obj.x % 5);
        i += 1;
    }
    return (obj.x + obj.y) % 100000;
}
fn main() {
    let a = new BoxA(10);
    let b = new BoxB(20);
    let r1 = drive(a, 1500);
    let r2 = drive(b, 1500);
    return (r1 + r2) % 100000;
}
"#;
        let (tr2, off2, auto2, eag2, eag2_arc) =
            run_all_modes(src_field, "comp02_jit_field_ic.matrix");
        assert_eq!(tr2, off2);
        assert_eq!(tr2, auto2);
        assert_eq!(tr2, eag2);
        if is_available() {
            let drive_fn = eag2_arc
                .chunk
                .functions
                .iter()
                .find(|f| f.name.as_deref() == Some("drive"))
                .unwrap();
            let drive_dec = drive_fn.chunk.decoded.get().unwrap().as_ref().unwrap();
            let compiled_osr = drive_dec
                .osr_entries
                .iter()
                .filter(|(_, _, cell)| matches!(cell.get(), Some(OsrCacheSlot::Compiled(_))))
                .count();
            assert!(
                compiled_osr >= 1,
                "expected direct field IC loop in `drive` to OSR-compile, got {compiled_osr}"
            );
        }

        // 3. Exact deopt on overflow inside multi-arg inlined method & direct field aug-assign.
        let src_deopt = r#"
class Cap {
    public let v: int;
    fn new() { self.v = 9223372036854775800; }
    public fn bump2(self, a: int, b: int) -> int {
        self.v += a + b;
        return self.v;
    }
}
fn main() {
    let c = new Cap();
    let i = 0;
    let caught = 0;
    try {
        while i < 10 {
            let _ = c.bump2(2, 3);
            i += 1;
        }
    } catch (e) {
        caught = 1;
    }
    if caught == 1 && i == 1 && c.v == 9223372036854775805 {
        return 77;
    }
    return 0;
}
"#;
        let (tr3, off3, auto3, eag3, _) = run_all_modes(src_deopt, "comp02_jit_deopt.matrix");
        assert_eq!(tr3, 77);
        assert_eq!(tr3, off3);
        assert_eq!(tr3, auto3);
        assert_eq!(tr3, eag3);

        // 4. Regression: OSR deopt inside a multi-arg global call (e.g. overflow in callee
        //    or poll-limit safepoint) must restore `dp.restore_callee` cleanly in `try_run_osr_loop`.
        let src_callee_deopt = r#"
fn add3_ovf(a: int, b: int, c: int) -> int {
    return a + b + c;
}
fn main() {
    let i = 0;
    let caught = 0;
    let base = 9223372036854775800;
    try {
        while i < 1500 {
            let x = if (i == 1200) { base } else { 1 };
            let _ = add3_ovf(x, 5, 5);
            i += 1;
        }
    } catch (e) {
        caught = 1;
    }
    if caught == 1 && i == 1200 {
        return 66;
    }
    return 0;
}
"#;
        let (tr4, off4, auto4, eag4, _) =
            run_all_modes(src_callee_deopt, "comp02_jit_callee_deopt.matrix");
        assert_eq!(tr4, 66);
        assert_eq!(tr4, off4);
        assert_eq!(tr4, auto4);
        assert_eq!(tr4, eag4);
    }

    #[test]
    fn p3_1_ineligible_preflight_caches_ineligible_without_loading_llvm() {
        let src = r#"
fn main() -> int {
    let n = 8;
    let a = list();
    let b = list();
    let i = 0;
    while i < n {
        let ra = list();
        let rb = list();
        let j = 0;
        while j < n {
            ra.push((i + j) % 5 + 1);
            rb.push((i * 2 + j) % 4 + 1);
            j = j + 1;
        }
        a.push(ra);
        b.push(rb);
        i = i + 1;
    }
    let total = 0;
    i = 0;
    while i < n {
        let j = 0;
        while j < n {
            let s = 0;
            let k = 0;
            while k < n {
                s = s + a[i][k] * b[k][j];
                k = k + 1;
            }
            total = total + s;
            j = j + 1;
        }
        i = i + 1;
    }
    return total;
}
"#;
        let prog = parser::parse_file(src, Arc::from("p3_1_preflight.matrix")).unwrap();
        semantic::check_file(&prog, true, "p3_1_preflight.matrix").unwrap();
        let tree_res =
            crate::interpreter::Interp::new(Arc::from("p3_1_preflight.matrix"), Vec::new())
                .run_program(&prog)
                .unwrap();
        let (f, _) = compile_program(&prog, "p3_1_preflight.matrix", &[]).unwrap();
        let f_arc = Arc::new(f);

        let mut vm_auto = Vm::new(Arc::from("p3_1_preflight.matrix"), Vec::new());
        vm_auto.set_jit_config(JitConfig {
            mode: JitMode::Auto,
            threshold_calls: 1,
            threshold_osr: 1,
            code_cache_mb: 64,
        });
        assert_eq!(vm_auto.run_compiled(f_arc.clone()).unwrap(), tree_res);

        let main_fn = f_arc
            .chunk
            .functions
            .iter()
            .find(|f| f.name.as_deref() == Some("main"))
            .unwrap();
        let main_dec = main_fn.chunk.decoded.get().unwrap().as_ref().unwrap();
        assert!(
            !main_dec.osr_entries.is_empty(),
            "expected OSR loop entries in matmul-like main"
        );
        let mut ineligible_cached = 0usize;
        for &(hpc, _, ref cell) in &main_dec.osr_entries {
            assert!(
                !is_osr_eligible(&main_fn.chunk, main_dec, hpc as usize, 10),
                "2-D matrix loop @pc={hpc} must fail static OSR preflight"
            );
            assert!(
                !matches!(cell.get(), Some(OsrCacheSlot::Compiled(_))),
                "2-D matrix loop @pc={hpc} must never compile in Tier-1"
            );
            if matches!(cell.get(), Some(OsrCacheSlot::Ineligible)) {
                ineligible_cached += 1;
            }
        }
        #[cfg(any(
            all(feature = "native", not(target_arch = "wasm32")),
            all(feature = "jit-x86", target_arch = "x86_64")
        ))]
        assert!(
            ineligible_cached >= 1,
            "expected hot 2-D inner loop to cache OsrCacheSlot::Ineligible"
        );
        #[cfg(not(any(
            all(feature = "native", not(target_arch = "wasm32")),
            all(feature = "jit-x86", target_arch = "x86_64")
        )))]
        let _ = ineligible_cached;
    }

    #[test]
    fn p3_2_tiny_leaf_cost_guard_blocks_auto_allows_eager_and_osr_inlining() {
        let src = r#"
fn min3(a: int, b: int, c: int) -> int {
    let m = a;
    if b < m { m = b; }
    if c < m { m = c; }
    return m;
}
fn lcg_next(x: int) -> int {
    return (x * 48271) % 2147483647;
}
fn run_loop(n: int) -> int {
    let i = 0;
    let acc = 0;
    let seed = 12345;
    while i < n {
        seed = lcg_next(seed);
        acc = acc + min3(seed % 7, i % 5, 3);
        i = i + 1;
    }
    return acc;
}
fn main() -> int {
    let i = 0;
    let standalone = 0;
    while i < 40 {
        standalone = standalone + lcg_next(i + 1) + min3(i, 10, 5);
        i = i + 1;
    }
    return run_loop(50) + standalone % 1000;
}
"#;
        let prog = parser::parse_file(src, Arc::from("p3_2_leaf.matrix")).unwrap();
        semantic::check_file(&prog, true, "p3_2_leaf.matrix").unwrap();
        let tree_res = crate::interpreter::Interp::new(Arc::from("p3_2_leaf.matrix"), Vec::new())
            .run_program(&prog)
            .unwrap();

        let (f_auto, _) = compile_program(&prog, "p3_2_leaf.matrix", &[]).unwrap();
        let f_auto_arc = Arc::new(f_auto);
        let mut vm_auto = Vm::new(Arc::from("p3_2_leaf.matrix"), Vec::new());
        vm_auto.set_jit_config(JitConfig {
            mode: JitMode::Auto,
            threshold_calls: 5,
            threshold_osr: 10,
            code_cache_mb: 64,
        });
        let auto_res = vm_auto.run_compiled(f_auto_arc.clone()).unwrap();
        assert_eq!(auto_res, tree_res);

        for name in ["min3", "lcg_next"] {
            let f_fn = f_auto_arc
                .chunk
                .functions
                .iter()
                .find(|f| f.name.as_deref() == Some(name))
                .unwrap();
            let f_dec = f_fn
                .chunk
                .decoded
                .get_or_init(|| super::super::decode::DecodedChunk::compile(&f_fn.chunk))
                .as_ref()
                .unwrap();
            assert!(is_tiny_loop_free_leaf(f_dec), "{name} should be tiny leaf");
            if !is_llvm_loaded() {
                assert!(
                    !is_chunk_eligible(&f_fn.chunk, f_dec, Some(name), f_fn.arity, JitMode::Auto),
                    "{name} must not promote standalone under cold JitMode::Auto"
                );
            }
            #[cfg(any(
                all(feature = "native", not(target_arch = "wasm32")),
                all(feature = "jit-x86", target_arch = "x86_64")
            ))]
            assert!(
                is_chunk_eligible(&f_fn.chunk, f_dec, Some(name), f_fn.arity, JitMode::Eager),
                "{name} remains eligible under explicit JitMode::Eager"
            );
            assert!(
                !matches!(f_dec.jit.get(), Some(JitCacheSlot::Compiled(_))),
                "{name} must not have compiled standalone entry under Auto with only 40 calls"
            );
        }

        #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
        if is_available() {
            let (f_eager, _) = compile_program(&prog, "p3_2_leaf.matrix", &[]).unwrap();
            let f_eager_arc = Arc::new(f_eager);
            let mut vm_eager = Vm::new(Arc::from("p3_2_leaf.matrix"), Vec::new());
            vm_eager.set_jit_config(JitConfig {
                mode: JitMode::Eager,
                threshold_calls: 1,
                threshold_osr: 10,
                code_cache_mb: 64,
            });
            assert_eq!(
                vm_eager.run_compiled(f_eager_arc.clone()).unwrap(),
                tree_res
            );
            let loop_fn = f_eager_arc
                .chunk
                .functions
                .iter()
                .find(|f| f.name.as_deref() == Some("run_loop"))
                .unwrap();
            let loop_dec = loop_fn.chunk.decoded.get().unwrap().as_ref().unwrap();
            let compiled_osr = loop_dec
                .osr_entries
                .iter()
                .filter(|(_, _, cell)| matches!(cell.get(), Some(OsrCacheSlot::Compiled(_))))
                .count();
            assert!(
                compiled_osr >= 1,
                "tiny leaf helpers should still inline into compiled OSR loop, got {compiled_osr}"
            );
        }
    }

    #[test]
    fn p3_3_adaptive_tiering_policy_cold_vs_warm() {
        let mut vm = Vm::new(Arc::from("p3_3_policy.matrix"), Vec::new());
        // Low custom test thresholds promote immediately.
        assert!(vm.should_tier_up_auto(20, 20, WARM_THRESHOLD_CALLS, DEFAULT_THRESHOLD_CALLS));
        assert!(vm.should_tier_up_auto(1_000, 1_000, WARM_THRESHOLD_OSR, DEFAULT_THRESHOLD_OSR));
        if is_llvm_loaded() {
            assert!(vm.should_tier_up_auto(
                WARM_THRESHOLD_CALLS,
                DEFAULT_THRESHOLD_CALLS,
                WARM_THRESHOLD_CALLS,
                DEFAULT_THRESHOLD_CALLS
            ));
            assert!(!vm.should_tier_up_auto(
                WARM_THRESHOLD_CALLS - 1,
                DEFAULT_THRESHOLD_CALLS,
                WARM_THRESHOLD_CALLS,
                DEFAULT_THRESHOLD_CALLS
            ));
            assert!(vm.should_tier_up_auto(
                WARM_THRESHOLD_OSR,
                DEFAULT_THRESHOLD_OSR,
                WARM_THRESHOLD_OSR,
                DEFAULT_THRESHOLD_OSR
            ));
            assert!(!vm.should_tier_up_auto(
                WARM_THRESHOLD_OSR - 1,
                DEFAULT_THRESHOLD_OSR,
                WARM_THRESHOLD_OSR,
                DEFAULT_THRESHOLD_OSR
            ));
            // Warm tiny leaf promotes at WARM_TINY_LEAF_CALLS without waiting for DEFAULT_THRESHOLD_CALLS.
            assert!(!vm.should_tier_up_auto_fn(WARM_TINY_LEAF_CALLS - 1, true).0);
            assert!(vm.should_tier_up_auto_fn(WARM_TINY_LEAF_CALLS, true).0);
        } else {
            vm.jit_work_units = 100;
            assert!(!vm.should_tier_up_auto(
                DEFAULT_THRESHOLD_CALLS,
                DEFAULT_THRESHOLD_CALLS,
                WARM_THRESHOLD_CALLS,
                DEFAULT_THRESHOLD_CALLS
            ));
            assert!(!vm.should_tier_up_auto_fn(WARM_TINY_LEAF_CALLS, true).0);
            vm.jit_work_units = 800_000;
            assert!(vm.should_tier_up_auto(
                DEFAULT_THRESHOLD_CALLS,
                DEFAULT_THRESHOLD_CALLS,
                WARM_THRESHOLD_CALLS,
                DEFAULT_THRESHOLD_CALLS
            ));
            assert!(vm.should_tier_up_auto(
                DEFAULT_THRESHOLD_OSR,
                DEFAULT_THRESHOLD_OSR,
                WARM_THRESHOLD_OSR,
                DEFAULT_THRESHOLD_OSR
            ));
        }

        // Verify cost model distinguishes short loops from long loops when cold.
        #[cfg(any(
            all(feature = "native", not(target_arch = "wasm32")),
            all(feature = "jit-x86", target_arch = "x86_64")
        ))]
        {
            let short_src = "fn main() -> int { let n = 2000000; let s = 0; let i = 0; while i < n { s = s + i; i = i + 1; } return s; }";
            let sp = parser::parse_file(short_src, Arc::from("p2_cm_short.matrix")).unwrap();
            semantic::check_file(&sp, true, "p2_cm_short.matrix").unwrap();
            let (sf, _) = compile_program(&sp, "p2_cm_short.matrix", &[]).unwrap();
            let sm = sf
                .chunk
                .functions
                .iter()
                .find(|f| f.name.as_deref() == Some("main"))
                .unwrap();
            let sdec = super::super::decode::DecodedChunk::compile(&sm.chunk).unwrap();
            let shdr = sdec.osr_entries[0].0 as usize;
            let s_slots = vec![
                Value::Int(2_000_000),
                Value::Int(120_000_000),
                Value::Int(16_000),
            ];
            assert_eq!(
                evaluate_osr_cost_model(&sm.chunk, &sdec, shdr, &s_slots, false),
                OsrTierDecision::Skip
            );
            let l_slots = vec![Value::Int(200_000_000), Value::Int(0), Value::Int(16_000)];
            assert_eq!(
                evaluate_osr_cost_model(&sm.chunk, &sdec, shdr, &l_slots, false),
                OsrTierDecision::CompileSync
            );
        }
    }

    #[test]
    fn p2_inline_collections_len_sso_str_and_map_gen_guard_parity_and_teeth() {
        let src = r#"
fn sum_and_dot(xs, ys) -> int {
    let s = 0;
    let d = 0;
    let i = 0;
    let n = xs.len();
    while i < n {
        s = s + xs[i];
        d = d + xs[i] * ys[i];
        i = i + 1;
    }
    return s + d + len(xs);
}
fn sso_str_and_utf8(s: string) -> int {
    let hits = 0;
    let i = 0;
    while i < s.len() {
        let ch = s[i];
        if ch == "a" {
            hits = hits + 1;
        }
        i = i + 1;
    }
    let last_ok = 0;
    let j = 0;
    while j < 40 {
        if s[-1] == "a" {
            last_ok = last_ok + 1;
        }
        j = j + 1;
    }
    return hits * 100 + last_ok;
}
fn map_const_and_dyn(m, keys: string) -> int {
    let acc = 0;
    let i = 0;
    while i < 60 {
        let k = keys[i % keys.len()];
        acc = acc + m["a"] + m[k];
        i = i + 1;
    }
    return acc + m.len();
}
fn map_missing_deopt() -> int {
    let m = { "a": 5 };
    let acc = 0;
    try {
        let i = 0;
        while i < 40 {
            if i == 25 {
                acc = acc + m["z"];
            } else {
                acc = acc + m["a"];
            }
            i = i + 1;
        }
    } catch (e) {
        acc = acc + 777;
    }
    return acc;
}
fn len_inside_loop(xs, s: string, m) -> int {
    let acc = 0;
    let i = 0;
    while i < 60 {
        acc = acc + xs.len();
        acc = acc + len(xs);
        acc = acc + s.len();
        acc = acc + m.len();
        i = i + 1;
    }
    return acc;
}
fn main() -> int {
    let xs = [1, 2, 3, 4, 5, 6];
    let ys = [2, 3, 4, 5, 6, 7];
    let r1 = sum_and_dot(xs, ys);
    let r2 = sso_str_and_utf8("abaca");
    let r3 = sso_str_and_utf8("a🦀a");
    let m = { "a": 10, "b": 20, "c": 30 };
    let r4 = map_const_and_dyn(m, "abc");
    m["a"] = 100;
    let r5 = map_const_and_dyn(m, "abc");
    let r6 = map_missing_deopt();
    let r7 = len_inside_loop(xs, "hello", m);
    return r1 + r2 + r3 + r4 + r5 + r6 + r7;
}
"#;
        let (tr, off, auto, eag, _eag_arc) = run_all_modes(src, "p2_inline_all.matrix");
        assert_eq!(tr, off);
        assert_eq!(tr, auto);
        assert_eq!(tr, eag);

        #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
        if is_available() {
            for fname in [
                "sum_and_dot",
                "sso_str_and_utf8",
                "map_const_and_dyn",
                "len_inside_loop",
            ] {
                let func = _eag_arc
                    .chunk
                    .functions
                    .iter()
                    .find(|f| f.name.as_deref() == Some(fname))
                    .unwrap();
                let dec = func.chunk.decoded.get().unwrap().as_ref().unwrap();
                let compiled_osr = dec
                    .osr_entries
                    .iter()
                    .filter(|(_, _, cell)| matches!(cell.get(), Some(OsrCacheSlot::Compiled(_))))
                    .count();
                assert!(
                    compiled_osr >= 1,
                    "expected {fname} to OSR-compile under Tier-1 inline container JIT, got {compiled_osr}"
                );
            }

            // GR-4 teeth proof on inline `AddLocalLen` / `AddLocalIndexGet2` OSR loop.
            let t_src = r#"
fn main() -> int {
    let m = { "a": 3 };
    let acc = 0;
    let i = 0;
    while i < 1000 {
        acc = acc + m["a"];
        i = i + 1;
    }
    return acc;
}
"#;
            let tp = parser::parse_file(t_src, Arc::from("p2_teeth.matrix")).unwrap();
            semantic::check_file(&tp, true, "p2_teeth.matrix").unwrap();
            let ttree = crate::interpreter::Interp::new(Arc::from("p2_teeth.matrix"), Vec::new())
                .run_program(&tp)
                .unwrap();
            assert_eq!(ttree, 3000);
            let run_t_eager = || {
                let (f, _) = compile_program(&tp, "p2_teeth.matrix", &[]).unwrap();
                let mut vm = Vm::new(Arc::from("p2_teeth.matrix"), Vec::new());
                vm.set_jit_config(JitConfig {
                    mode: JitMode::Eager,
                    threshold_calls: 1,
                    threshold_osr: 100,
                    code_cache_mb: 64,
                });
                vm.run_compiled(Arc::new(f)).unwrap()
            };
            set_teeth_proof_fault(false);
            assert_eq!(run_t_eager(), ttree);
            set_teeth_proof_fault(true);
            let bad = run_t_eager();
            set_teeth_proof_fault(false);
            assert_ne!(
                bad, ttree,
                "GR-4 teeth proof must diverge when fault injected"
            );
            assert_eq!(run_t_eager(), ttree);
        }
    }

    #[test]
    fn p3_4_tier1_dense_vec_and_str_osr_parity_and_teeth_proof() {
        let src = r#"
fn min3(a: int, b: int, c: int) -> int {
    let m = a;
    if b < m { m = b; }
    if c < m { m = c; }
    return m;
}
fn dense_int_aug_and_alias() -> int {
    let a = [0, 0, 0, 0, 0, 0, 0, 0];
    let b = a;
    let u = 5;
    let i = 0;
    while i < 8 {
        let j = 0;
        while j < 200 {
            a[i] = a[i] + (j % u);
            j = j + 1;
        }
        b[-1] = b[-1] + 1;
        i = i + 1;
    }
    return a[0] + a[3] + a[-1];
}
fn dense_float_loop() -> int {
    let fa = [1.0, 2.0, 3.0, 4.0];
    let i = 0;
    while i < 100 {
        let k = i % 4;
        fa[k] += 0.5;
        i = i + 1;
    }
    if fa[0] == 13.5 && fa[3] == 16.5 {
        return 100;
    }
    return 0;
}
fn ascii_and_utf8_str_loop(s1: string, s2: string) -> int {
    let prev = [0, 1, 2, 3, 4, 5, 6];
    let curr = [0, 0, 0, 0, 0, 0, 0];
    let m = s1.len();
    let n = s2.len();
    let i = 1;
    while i <= m {
        curr[0] = i;
        let j = 1;
        while j <= n {
            let cost = 1;
            if s1[i - 1] == s2[j - 1] {
                cost = 0;
            }
            curr[j] = min3(prev[j] + 1, curr[j - 1] + 1, prev[j - 1] + cost);
            j = j + 1;
        }
        let k = 0;
        while k <= n {
            prev[k] = curr[k];
            k = k + 1;
        }
        i = i + 1;
    }
    return prev[n];
}
fn deopt_edge_cases() -> int {
    let arr = [10, 20, 30];
    let idx = 0;
    let sum = 0;
    try {
        while idx < 5 {
            sum = sum + arr[idx];
            idx = idx + 1;
        }
    } catch (e) {
        sum = sum + 1000;
    }
    let w = [1, 2, 3];
    let k = 0;
    while k < 3 {
        if k == 2 {
            w[k] = 2.5;
        } else {
            w[k] = w[k] + 5;
        }
        k = k + 1;
    }
    if w[2] == 2.5 {
        sum = sum + 7;
    }
    return sum + w[0];
}
fn main() -> int {
    let r1 = dense_int_aug_and_alias();
    let r2 = dense_float_loop();
    let r3 = ascii_and_utf8_str_loop("kitten", "sittin");
    let r4 = ascii_and_utf8_str_loop("a🦀cdex", "a🦀ydex");
    let r5 = deopt_edge_cases();
    return r1 + r2 + r3 * 10 + r4 * 100 + r5;
}
"#;
        let (tr, off, auto, eag, _eag_arc) = run_all_modes(src, "p3_4_dense_osr.matrix");
        assert_eq!(tr, off);
        assert_eq!(tr, auto);
        assert_eq!(tr, eag);

        #[cfg(all(feature = "native", not(target_arch = "wasm32")))]
        if is_available() {
            for fname in [
                "dense_int_aug_and_alias",
                "dense_float_loop",
                "ascii_and_utf8_str_loop",
            ] {
                let func = _eag_arc
                    .chunk
                    .functions
                    .iter()
                    .find(|f| f.name.as_deref() == Some(fname))
                    .unwrap();
                let dec = func.chunk.decoded.get().unwrap().as_ref().unwrap();
                let compiled_osr = dec
                    .osr_entries
                    .iter()
                    .filter(|(_, _, cell)| matches!(cell.get(), Some(OsrCacheSlot::Compiled(_))))
                    .count();
                assert!(
                    compiled_osr >= 1,
                    "expected {fname} to OSR-compile under Tier-1 container JIT, got {compiled_osr}"
                );
            }

            // GR-4 teeth proof on dense `IndexAugLocal` OSR loop.
            let aug_src = r#"
fn main() -> int {
    let a = [0, 0];
    let i = 0;
    while i < 2000 {
        a[0] = a[0] + 1;
        i = i + 1;
    }
    return a[0];
}
"#;
            let aprog = parser::parse_file(aug_src, Arc::from("p3_4_teeth.matrix")).unwrap();
            semantic::check_file(&aprog, true, "p3_4_teeth.matrix").unwrap();
            let atree = crate::interpreter::Interp::new(Arc::from("p3_4_teeth.matrix"), Vec::new())
                .run_program(&aprog)
                .unwrap();
            assert_eq!(atree, 2000);
            let run_aug_eager = || {
                let (f, _) = compile_program(&aprog, "p3_4_teeth.matrix", &[]).unwrap();
                let mut vm = Vm::new(Arc::from("p3_4_teeth.matrix"), Vec::new());
                vm.set_jit_config(JitConfig {
                    mode: JitMode::Eager,
                    threshold_calls: 1,
                    threshold_osr: 100,
                    code_cache_mb: 64,
                });
                vm.run_compiled(Arc::new(f)).unwrap()
            };
            set_teeth_proof_fault(false);
            assert_eq!(run_aug_eager(), atree);
            set_teeth_proof_fault(true);
            let faulty = run_aug_eager();
            set_teeth_proof_fault(false);
            assert_ne!(
                faulty, atree,
                "GR-4 teeth proof failed: faulty dense IndexAugLocal JIT must diverge from tree oracle"
            );
            assert_eq!(run_aug_eager(), atree);
        }
    }

    /// JIT-02: cross-tier differential test over arithmetic edge cases. The
    /// interpreter, VM (JIT off), VM (auto JIT) and Tier-1 eager JIT must agree
    /// on overflow, division/modulo by zero, `i64::MIN / -1`, `i64::MIN % -1`,
    /// negation overflow, and mixed int/float comparisons.
    #[test]
    fn jit02_arithmetic_edge_case_corpus_matches_all_tiers() {
        let src = r#"
fn add_i(a: int, b: int) -> int { return a + b; }
fn sub_i(a: int, b: int) -> int { return a - b; }
fn mul_i(a: int, b: int) -> int { return a * b; }
fn div_i(a: int, b: int) -> int { return a / b; }
fn mod_i(a: int, b: int) -> int { return a % b; }
fn neg_i(a: int) -> int { return -a; }

fn main() {
    let acc = 0;
    let min = -9223372036854775807 - 1;
    let max = 9223372036854775807;
    try { acc = acc + add_i(max, 1); } catch (e) { acc = acc + 1; }
    try { acc = acc + sub_i(min, 1); } catch (e) { acc = acc + 2; }
    try { acc = acc + mul_i(min, -1); } catch (e) { acc = acc + 4; }
    try { acc = acc + div_i(min, -1); } catch (e) { acc = acc + 8; }
    try { acc = acc + mod_i(min, -1); } catch (e) { acc = acc + 16; }
    try { acc = acc + div_i(7, 0); } catch (e) { acc = acc + 32; }
    try { acc = acc + mod_i(7, 0); } catch (e) { acc = acc + 64; }
    try { acc = acc + neg_i(min); } catch (e) { acc = acc + 128; }
    acc = acc + add_i(1, 2) + div_i(-7, 2) + mod_i(-7, 2) + div_i(7, -2) + mod_i(7, -2);
    let f = 3.5;
    let i = 3;
    if i < f { acc += 1000; }
    if f > i { acc += 2000; }
    if i == f { acc += 4000; }
    if float(i) == 3.0 { acc += 8000; }
    if i <= 3.0 { acc += 16000; }
    if 4 >= f { acc += 32000; }
    let n = nan();
    if n == n { acc += 1; } else { acc += 2; }
    if n < 1.0 { acc += 4; } else { acc += 8; }
    println(acc);
    return acc;
}
"#;
        let (tree_r, off_r, auto_r, eager_r, _) = run_all_modes(src, "jit02_arith_edges.matrix");
        assert_eq!(off_r, tree_r, "VM (JIT off) diverged from tree oracle");
        assert_eq!(auto_r, tree_r, "VM (auto JIT) diverged from tree oracle");
        assert_eq!(
            eager_r, tree_r,
            "Tier-1 eager JIT diverged from tree oracle"
        );
    }

    #[test]
    fn p1_t4_tier1_jit_handles_trailing_scalar_default_params() {
        let src = r#"
fn add_scaled(a: int, b: int = 10, scale: int = 2) -> int {
    return (a + b) * scale;
}
fn add_with_list(a: int, xs = [1, 2]) -> int {
    return a + xs.len();
}
fn main() -> int {
    let total = 0;
    for i in 0..40 {
        total += add_scaled(i);
        total += add_scaled(i, 5);
        total += add_scaled(i, 5, 3);
        total += add_with_list(i);
    }
    return total;
}
"#;
        let (tree_r, off_r, auto_r, eager_r, _) = run_all_modes(src, "p1_t4_defaults.matrix");
        assert_eq!(off_r, tree_r, "VM (JIT off) diverged from tree oracle");
        assert_eq!(auto_r, tree_r, "VM (auto JIT) diverged from tree oracle");
        assert_eq!(
            eager_r, tree_r,
            "Tier-1 eager JIT diverged from tree oracle on default parameters"
        );
    }
}
