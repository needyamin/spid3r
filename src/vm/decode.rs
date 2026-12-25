//! Pre-decoded fixed-width instruction stream and general superinstructions
//! for the Spid3r VM (`run_loop`).
//!
//! Bytecode chunks remain compact byte streams on disk (`.matrixc` format v1..v3)
//! and `OpCode` discriminants stay unchanged so `--prof`, `--coverage`, debugger
//! stepping, `--no-opt`, and `selfhost/vmc.matrix` parity are untouched. On first
//! execution of an uninstrumented chunk, `DecodedChunk::compile` translates the
//! validated instruction stream once into 16-byte fixed-width `DecodedInst`
//! records with direct `pc` jump targets and general multi-opcode fusions.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

use crate::value::Value;

use super::bytecode::{operand_len, Chunk, OpCode};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CmpKind {
    Lt = 0,
    Le = 1,
    Gt = 2,
    Ge = 3,
    Eq = 4,
    Ne = 5,
}

impl CmpKind {
    #[inline]
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => CmpKind::Lt,
            1 => CmpKind::Le,
            2 => CmpKind::Gt,
            3 => CmpKind::Ge,
            4 => CmpKind::Eq,
            _ => CmpKind::Ne,
        }
    }

    #[inline(always)]
    pub fn eval_i64(self, a: i64, b: i64) -> bool {
        match self {
            CmpKind::Lt => a < b,
            CmpKind::Le => a <= b,
            CmpKind::Gt => a > b,
            CmpKind::Ge => a >= b,
            CmpKind::Eq => a == b,
            CmpKind::Ne => a != b,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinKind {
    Add = 0,
    Sub = 1,
    Mul = 2,
    Div = 3,
    Mod = 4,
}

impl BinKind {
    #[inline]
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => BinKind::Add,
            1 => BinKind::Sub,
            2 => BinKind::Mul,
            3 => BinKind::Div,
            _ => BinKind::Mod,
        }
    }

    #[inline(always)]
    pub fn eval_i64(self, a: i64, b: i64) -> Option<i64> {
        match self {
            BinKind::Add => a.checked_add(b),
            BinKind::Sub => a.checked_sub(b),
            BinKind::Mul => a.checked_mul(b),
            BinKind::Div => {
                if b != 0 {
                    a.checked_div(b)
                } else {
                    None
                }
            }
            BinKind::Mod => {
                if b != 0 {
                    a.checked_rem(b)
                } else {
                    None
                }
            }
        }
    }

    #[inline(always)]
    pub fn eval_f64(self, a: f64, b: f64) -> f64 {
        match self {
            BinKind::Add => a + b,
            BinKind::Sub => a - b,
            BinKind::Mul => a * b,
            BinKind::Div => a / b,
            BinKind::Mod => a % b,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodedOp {
    /// `GetLocal s; Const str_cidx; Add|IAdd; SetLocal s; Pop` (`a = s`, `b = str_cidx`).
    StrAppendLocalConst,
    /// Start `s = s + <expr> [+ <expr>...]` without materializing `pending_str` (`a = s`).
    StrAppendMark,
    /// Intermediate `+` in `s = s + <expr1> + <expr2> ...` (`a = s`).
    StrAppendStep,
    /// Finish `s = s + <expr> [+ <expr>...]` (`Add|IAdd; SetLocal s; Pop`; `a = s`).
    StrAppendFinish,
    /// `GetLocal src; Const int_c; Add; SetLocal dst; Pop`
    /// `a = dst`, `b = src`, `c = ic_idx`.
    AddLocalConst,
    /// `GetLocal src; Const int_c; Sub; SetLocal dst; Pop`
    /// `a = dst`, `b = src`, `c = ic_idx`.
    SubLocalConst,
    /// `GetLocal slot; Const step; Add; SetLocal slot; Pop; [0..=4 Pop]; GetLocal slot; (GetLocal | Const) lim; Cmp; JumpIf* target`
    /// `a = slot`, `b = step_ic`, `c = lim_slot_or_ic`, `d = target_pc`,
    /// `aux = (lim_is_const: bit0) | (is_jtrue: bit1) | ((cmp as u8) << 2)`, `ext = pops`.
    IncCmpJumpLocal,
    /// Fused `s = s + i; i += 1; i <cmp> lim -> JumpIf*` self-loop (`p7_6`):
    /// `a = s`, `b = i`, `c = lim_slot_or_ic`, `d = self_pc`,
    /// `aux = (lim_is_const: bit0) | (is_jtrue: bit1) | ((cmp as u8) << 2)`.
    AddLocalIncCmpJump,
    /// `GetLocal slot; Const step; Add; SetLocal slot; Pop; [0..=4 Pop]; GetLocal slot; GetLocal slot; Mul; GetLocal lim; LessEq; JumpIf* target`
    /// `a = slot`, `b = step_ic`, `c = lim_slot`, `d = target_pc`,
    /// `aux = is_jtrue as u8`, `ext = pops`.
    IncMulCmpJumpLocal,
    /// `GetLocal a; GetLocal b; Cmp; JumpIf* target`
    /// `a = slot_a`, `b = slot_b`, `d = target_pc`,
    /// `aux = (is_jtrue: bit0) | ((cmp as u8) << 1)`.
    CmpJumpLocal2,
    /// `GetLocal a; Const int_c; Cmp; JumpIf* target`
    /// `a = slot_a`, `b = ic_idx`, `d = target_pc`,
    /// `aux = (is_jtrue: bit0) | ((cmp as u8) << 1)`.
    CmpJumpLocalConst,
    /// `GetLocal a; GetLocal b; Mul; GetLocal c; LessEq; JumpIf* target`
    /// `a = slot_a`, `b = slot_b`, `c = slot_c`, `d = target_pc`, `aux = is_jtrue as u8`.
    MulCmpJumpLocal3,
    /// `GetLocal a; GetLocal b; Mod; Const int_k; Equal|NotEqual; JumpIf* target`
    /// `a = slot_a`, `b = slot_b`, `c = ic_idx`, `d = target_pc`, `aux = (is_jtrue: bit0) | (is_ne: bit1)`.
    ModEqZeroJump,
    /// `GetLocal container; GetLocal idx; IndexGet`
    /// `a = container_slot`, `b = idx_slot`.
    IndexGetLocal2,
    /// `GetLocal container; Constant cidx; IndexGet`
    /// `a = container_slot`, `b = cidx`, `c = str_key_idx` (if `aux == 1`), `aux = 1 (str) | 2 (int)`.
    IndexGetLocalConst,
    /// `GetLocal dst; GetLocal la; GetLocal idx; IndexGet; GetLocal lb; GetLocal idx; IndexGet; Mul; Add; SetLocal dst; Pop`
    /// `a = dst`, `b = list_a`, `c = list_b`, `d = idx`.
    AddLocalMulIndex2,
    /// `GetLocal dst; GetLocal container; GetLocal key; IndexGet; Add; SetLocal dst; Pop`
    /// `a = dst`, `b = container`, `c = key`.
    AddLocalIndexGet2,
    /// `GetLocal b; GetLocal c; BinKind; SetLocal dst; Pop`
    /// `a = dst`, `b = slot_b`, `c = slot_c`, `aux = BinKind as u8`.
    BinOpLocal2Set,
    /// `Const str; GetGlobal g; GetLocal var; Const int_m; Mod; Call 1; Add; SetLocal dst; Pop`
    /// `a = dst`, `b = str_cidx`, `c = gidx`, `d = var_slot`, `ext = div_ic_idx`.
    PrefixStrModSet,
    /// Compiled multi-part string template (`a = tpl_idx`, `b = dst_slot` or `u16::MAX` to push).
    EvalStrTemplate,
    /// `GetGlobal gidx; GetLocal arg; Call 1` (`a = gidx`, `b = arg_slot`, `ext = byte_len`).
    CallGlobal1,
    /// `GetGlobal gidx; GetLocal s; GetLocal i; IndexGet; Call 1` (`a = gidx`, `b = s_slot`, `c = i_slot`, `ext = byte_len`).
    CallGlobalIndexGetLocal2,
    /// `GetGlobal gidx; GetLocal arg; Call 1; Constant rhs; Equal|NotEqual; JumpIfFalse|JumpIfTrue target`
    /// (`a = gidx`, `b = arg_slot`, `c = rhs_cidx`, `d = target_pc`,
    /// `aux = (is_jtrue: bit0) | (is_ne: bit1)`,
    /// `ext = parsed_i64_ic_idx | (u16::MAX - 1 for non-canonical Str)`).
    CallGlobal1CmpConstJump,
    /// `GetLocal slot; Const int_c; Add` (leaves result on stack; `a = slot`, `b = ic_idx`).
    AddLocalConstPush,
    /// `GetLocal slot; Const int_c; Sub` (leaves result on stack; `a = slot`, `b = ic_idx`).
    SubLocalConstPush,
    /// `GetLocal slot; Const int_c; Mul|Div|Mod` (leaves result on stack; `a = slot`, `b = ic_idx`, `c = type_fb`, `aux = BinKind`).
    BinLocalConstPush,
    /// `Const int_c; Add|Sub|Mul|Div|Mod` on top of stack (`a = ic_idx`, `c = type_fb`, `aux = BinKind`).
    BinConstPush,
    /// `GetLocal xs; GetLocal v; Invoke "push" 1; Pop` (`a = xs_slot`, `b = v_slot`).
    ListPushLocal2,
    /// `Invoke "push" 1; Pop` on stack `[xs, v] -> []`.
    ListPushPop,
    /// `Uncapture var; GetLocal idx; GetLocal items; Len; Less; JumpIfFalse end; GetLocal items; GetLocal idx; IndexGet; SetLocal var; Pop`
    /// `a = items_slot`, `b = idx_slot`, `c = var_slot`, `d = end_pc`.
    ForEachNext,
    /// `Uncapture slot` (no-op inside `run_decoded_loop` where `captured.is_empty()`).
    Uncapture,
    /// Stack `Len` (`obj -> Int(len)`).
    Len,
    /// `GetGlobal gidx` (`a = gidx`).
    GetGlobal,
    /// `Call argc` (`aux = argc`, `ext = byte_len`).
    Call,
    /// Stack-based `IndexGet` (`obj, idx -> val`).
    IndexGet,
    /// Stack-based `IndexSet` (`obj, idx, val -> val`).
    IndexSet,
    /// `IndexSet; Pop` (`obj, idx, val -> ()`).
    IndexSetPop,
    /// `GetLocal v; GetLocal a; GetLocal i; Rotate 3; IndexSet; Pop` (`a = a_slot`, `b = i_slot`, `c = v_slot`).
    IndexSetLocal3,
    /// `<val on stack>; GetLocal a; GetLocal i; Rotate 3; IndexSet; Pop` (`a = a_slot`, `b = i_slot`).
    IndexSetLocalPop,
    /// `<val on stack>; GetLocal a; Constant cidx; Rotate 3; IndexSet; Pop` (`a = a_slot`, `b = cidx`, `c = str_key_idx|ic_idx`, `aux = 1|2`).
    IndexSetLocalConst,
    /// In-place `a[i] = a[i] op rhs` (`aux = (op as u8) | (mode << 3)` where mode: 0=stack compound, 1=local rhs, 2=int const rhs, 3=bin(j op2 u); `a = a_slot`, `b = i_slot`).
    IndexAugLocal,
    /// `GetLocal a; GetLocal i; IndexGet; GetLocal k; IndexGet` (`a = a_slot`, `b = i_slot`, `c = k_slot`).
    Index2GetLocal3,
    /// `GetLocal s; GetLocal a; GetLocal i; IndexGet; GetLocal k; IndexGet; GetLocal b; GetLocal k; IndexGet; GetLocal j; IndexGet; Mul; Add; SetLocal s; Pop`.
    AddLocalMulIndex2D,
    /// `s1[i (+ off1)] ==/!= s2[j (+ off2)]` (+ optional `JumpIf*` when `(aux & 2) != 0`).
    CmpEqStrIndexLocal,
    /// `GetLocal obj; Invoke "len" 0` (`a = obj_slot`).
    InvokeLenLocal,
    /// `GetLocal dst; GetLocal obj; Invoke "len" 0; Add; SetLocal dst; Pop` (`a = dst`, `b = obj`).
    AddLocalLen,
    /// `False; Return`
    ReturnFalse,
    /// `True; Return`
    ReturnTrue,
    /// `GetLocal slot; Return` (`a = slot`)
    ReturnLocal,
    /// `Return`
    Return,
    /// `GetLocal slot` (`a = slot`)
    GetLocal,
    /// `SetLocal slot` (`a = slot`)
    SetLocal,
    /// `SetLocal slot; Pop` (`a = slot`)
    SetLocalPop,
    /// `Constant cidx` (`a = cidx`)
    Const,
    /// `Constant int_c` (`a = ic_idx`)
    IntConst,
    /// `Constant cidx; SetLocal slot; Pop` (`a = slot`, `b = cidx`, `ext = ic_idx_or_u16_max`)
    ConstSetLocal,
    /// `Jump target_pc` (`d = target_pc`)
    Jump,
    /// `JumpIfFalse target_pc` (`d = target_pc`)
    JumpIfFalse,
    /// `JumpIfTrue target_pc` (`d = target_pc`)
    JumpIfTrue,
    /// `Loop target_pc` (`d = target_pc`)
    Loop,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Equal,
    NotEqual,
    Less,
    LessEq,
    Greater,
    GreaterEq,
    True,
    False,
    Null,
    Not,
    Neg,
    Dup,
    /// `Dup2` (`a b -> a b a b`).
    Dup2,
    Rotate,
    Pop,
    /// `None` (pushes `Value::Option(None)`).
    NoneVal,
    /// `Truthy` (pops top, pushes `Value::Bool(truthy(top))`).
    Truthy,
    /// `GetLocal obj_slot; FieldGet name_cidx` (`a = obj_slot`, `b = name_cidx`, `c = field_pic_idx`).
    FieldGetLocal,
    /// `FieldGet name_cidx` (`a = name_cidx`, `b = field_pic_idx`).
    FieldGet,
    /// `FieldGetSoft name_cidx` (`a = name_cidx`, `b = field_pic_idx`).
    FieldGetSoft,
    /// `FieldSet name_cidx` (`a = name_cidx`, `b = field_pic_idx`).
    FieldSet,
    /// `FieldSet name_cidx; Pop` (`a = name_cidx`, `b = field_pic_idx`).
    FieldSetPop,
    /// `GetLocal obj_slot; Rotate 2; FieldSet name_cidx; Pop` (`a = obj_slot`, `b = name_cidx`, `c = field_pic_idx`).
    FieldSetLocalPop,
    /// `GetLocal obj_slot; Dup; FieldGet name_cidx; Rotate 3; IAdd|ISub|IMul|IDiv|IMod; FieldSet name_cidx; Pop`
    /// (`a = obj_slot`, `b = name_cidx`, `c = field_pic_idx`, `aux = BinKind as u8`).
    FieldAugLocalPop,
    /// `GetLocal obj_slot; Invoke name_cidx 0` (`a = obj_slot`, `b = name_cidx`, `c = invoke_site_idx`, `ext = byte_len`).
    InvokeLocal0,
    /// `GetLocal obj_slot; GetLocal arg1_slot; Invoke name_cidx 1`
    /// (`a = obj_slot`, `b = name_cidx`, `c = invoke_site_idx`, `d = arg1_slot`, `ext = byte_len`).
    InvokeLocal1,
    /// `Invoke name_cidx argc` (`a = name_cidx`, `b = invoke_site_idx`, `aux = argc`, `ext = byte_len`).
    Invoke,
    /// `GetUpvalue idx` (`a = upval_idx`).
    GetUpvalue,
    /// `SetUpvalue idx` (`a = upval_idx`).
    SetUpvalue,
    /// `SetGlobal gidx` (`a = gidx`).
    SetGlobal,
    /// `Construct name_cidx argc` (`a = name_cidx`, `aux = argc`).
    Construct,
    /// `Closure fproto_idx` (`a = idx`, `ext = byte_len`) (`p7_6`).
    Closure,
    /// Delegate this original bytecode instruction at `orig_ip` to `run_loop`.
    Fallback,
}

#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub struct DecodedInst {
    pub orig_ip: u32,
    pub op: DecodedOp,
    pub aux: u8,
    pub a: u16,
    pub b: u16,
    pub c: u16,
    pub d: u16,
    pub ext: u16,
}

#[derive(Clone, Debug)]
pub enum StrPartKind {
    Lit(u16),
    Local(u16),
    StringGlobalLocal {
        gidx: u16,
        slot: u16,
    },
    StringGlobalLocalMod {
        gidx: u16,
        slot: u16,
        div_ic: u16,
    },
    StringGlobalLocalMulMod {
        gidx: u16,
        slot: u16,
        mul_ic: u16,
        div_ic: u16,
    },
}

#[derive(Clone, Debug)]
pub struct StrTemplate {
    pub parts: Vec<StrPartKind>,
}

/// Observed operand/result type bits stored in `FeedbackVector::type_feedback` (`VM-4`).
/// Consumed by Phase 3/4 Tier-1 ORC v2 LLJIT to specialize hot numeric/string paths.
pub const FB_TYPE_INT: u8 = 1 << 0;
pub const FB_TYPE_FLOAT: u8 = 1 << 1;
pub const FB_TYPE_STR: u8 = 1 << 2;
pub const FB_TYPE_BOOL: u8 = 1 << 3;
pub const FB_TYPE_OTHER: u8 = 1 << 4;

/// Maximum polymorphic inline cache degree before megamorphic fallback (`VM-4`).
pub const PIC_MAX_ENTRIES: usize = 4;

/// Lock-free, ABA-free 4-entry Polymorphic Inline Cache for `VmInstanceData`
/// field slots (`VM-4`). `class_ids[i] == 0` means empty; `u64::MAX` means
/// a writer is currently publishing `slots[i]`.
pub struct FieldPic {
    class_ids: [AtomicU64; PIC_MAX_ENTRIES],
    slots: [AtomicU32; PIC_MAX_ENTRIES],
}

impl FieldPic {
    #[inline]
    pub fn new() -> Self {
        Self {
            class_ids: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
            slots: [
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
            ],
        }
    }

    #[inline(always)]
    pub fn lookup(&self, class_id: u64) -> Option<usize> {
        for i in 0..PIC_MAX_ENTRIES {
            let cid = self.class_ids[i].load(Ordering::Acquire);
            if cid == class_id {
                return Some(self.slots[i].load(Ordering::Relaxed) as usize);
            }
            if cid == 0 {
                return None;
            }
        }
        None
    }

    #[inline]
    pub fn record(&self, class_id: u64, slot: usize) {
        if class_id == 0 || class_id == u64::MAX || slot > u32::MAX as usize {
            return;
        }
        for i in 0..PIC_MAX_ENTRIES {
            let cid = self.class_ids[i].load(Ordering::Acquire);
            if cid == class_id {
                return;
            }
            if cid == 0
                && self.class_ids[i]
                    .compare_exchange(0, u64::MAX, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            {
                self.slots[i].store(slot as u32, Ordering::Relaxed);
                self.class_ids[i].store(class_id, Ordering::Release);
                return;
            }
        }
    }
}

impl Default for FieldPic {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for FieldPic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FieldPic").finish()
    }
}

/// Per-`DecodedChunk` feedback vector & 16-bit saturating hotness counters
/// (`VM-4` / `VM-5`), ready to drive Phase 3/4 Tier-1 ORC v2 LLJIT triggers
/// and speculative specializations without locks or GC cycles.
pub struct FeedbackVector {
    /// Saturating 32-bit invocation counter (`VM-5` / `Phase 4`).
    pub call_count: AtomicU32,
    /// Saturating 32-bit loop back-edge counter (`VM-5` / `Phase 4`).
    pub loop_backedges: AtomicU32,
    /// Lock-free 4-entry polymorphic field slot caches indexed by instruction operand.
    pub field_pics: Vec<FieldPic>,
    /// Per-site observed operand type bitmasks (`FB_TYPE_*`).
    pub type_feedback: Vec<AtomicU8>,
    /// Number of `DecodedOp::Invoke` sites in this chunk.
    pub invoke_sites: u16,
}

impl FeedbackVector {
    #[inline]
    pub fn new(field_pic_count: usize, type_fb_count: usize, invoke_sites: u16) -> Self {
        let mut field_pics = Vec::with_capacity(field_pic_count);
        for _ in 0..field_pic_count {
            field_pics.push(FieldPic::new());
        }
        let mut type_feedback = Vec::with_capacity(type_fb_count);
        for _ in 0..type_fb_count {
            type_feedback.push(AtomicU8::new(0));
        }
        Self {
            call_count: AtomicU32::new(0),
            loop_backedges: AtomicU32::new(0),
            field_pics,
            type_feedback,
            invoke_sites,
        }
    }

    /// Cheap saturating increment of function call count (no RMW bus lock).
    #[inline(always)]
    pub fn bump_call(&self) -> u32 {
        self.bump_call_capped(u32::MAX)
    }

    /// Saturating call-count increment that becomes a pure read-only load once
    /// `cap` is reached, preventing cross-core MESI cache-line ping-pong on
    /// hot shared functions (`R9-1`).
    #[inline(always)]
    pub fn bump_call_capped(&self, cap: u32) -> u32 {
        let cur = self.call_count.load(Ordering::Relaxed);
        if cur < cap {
            let next = cur.saturating_add(1).min(cap);
            self.call_count.store(next, Ordering::Relaxed);
            next
        } else {
            cur
        }
    }

    /// Cheap saturating increment of loop back-edge count (no RMW bus lock).
    #[inline(always)]
    pub fn bump_backedge(&self) -> u32 {
        self.add_backedges_capped(1, u32::MAX)
    }

    /// Batched saturating loop back-edge increment that becomes a pure
    /// read-only load once `cap` is reached, eliminating cross-core MESI
    /// cache-line contention in parallel loops (`R9-1`).
    #[inline(always)]
    pub fn add_backedges_capped(&self, delta: u32, cap: u32) -> u32 {
        let cur = self.loop_backedges.load(Ordering::Relaxed);
        if cur < cap {
            let next = cur.saturating_add(delta).min(cap);
            self.loop_backedges.store(next, Ordering::Relaxed);
            next
        } else {
            cur
        }
    }

    /// Record an observed operand type bit (`FB_TYPE_*`) at `slot` with a
    /// predicted-not-taken store guard once warmed up.
    #[inline(always)]
    pub fn record_type(&self, slot: u16, bit: u8) {
        if slot == u16::MAX {
            return;
        }
        if let Some(cell) = self.type_feedback.get(slot as usize) {
            let cur = cell.load(Ordering::Relaxed);
            if (cur & bit) == 0 {
                cell.store(cur | bit, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub fn calls(&self) -> u32 {
        self.call_count.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn backedges(&self) -> u32 {
        self.loop_backedges.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn type_mask(&self, slot: u16) -> u8 {
        self.type_feedback
            .get(slot as usize)
            .map_or(0, |c| c.load(Ordering::Relaxed))
    }
}

impl std::fmt::Debug for FeedbackVector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeedbackVector")
            .field("calls", &self.calls())
            .field("backedges", &self.backedges())
            .field("field_pics", &self.field_pics.len())
            .field("type_feedback", &self.type_feedback.len())
            .field("invoke_sites", &self.invoke_sites)
            .finish()
    }
}

#[derive(Debug)]
pub struct DecodedChunk {
    pub insts: Vec<DecodedInst>,
    pub ip_to_pc: Vec<u32>,
    pub int_consts: Vec<i64>,
    pub str_templates: Vec<StrTemplate>,
    pub str_keys: Vec<(crate::value::collections::KeyStr, u64)>,
    pub is_pure_leaf: bool,
    /// True when the chunk is a call-free leaf method touching only locals,
    /// constants, arithmetic/comparisons, branches, and instance fields (`VM-3`).
    pub is_method_leaf: bool,
    pub feedback: FeedbackVector,
    /// Lazily-populated Tier-1 LLVM ORC v2 LLJIT compiled entry (`Phase 3`).
    pub jit: std::sync::OnceLock<super::jit::JitCacheSlot>,
    /// Ensures `JitMode::Auto` enqueues at most one background compile per chunk (`p7_5`).
    pub jit_queued: AtomicBool,
    /// Set once any `OsrCacheSlot::Compiled(_)` is installed in `osr_entries` (`BUG-007`).
    pub has_compiled_osr: AtomicBool,
    /// Lazily-populated Tier-1 Loop-OSR entries keyed by loop header decoded `pc` (`Phase 4`).
    pub osr_entries: Vec<(
        u32,
        AtomicBool,
        std::sync::OnceLock<super::jit::OsrCacheSlot>,
    )>,
}

impl DecodedChunk {
    /// Look up the lazy OSR cache slot for a decoded loop header `pc`.
    #[inline]
    pub fn osr_slot(
        &self,
        header_pc: usize,
    ) -> Option<&std::sync::OnceLock<super::jit::OsrCacheSlot>> {
        let h = header_pc as u32;
        for (pc, _, slot) in &self.osr_entries {
            if *pc == h {
                return Some(slot);
            }
        }
        None
    }

    /// Look up the queued flag and lazy OSR cache slot for a decoded loop header `pc` (`p7_5`).
    #[inline]
    pub fn osr_entry(
        &self,
        header_pc: usize,
    ) -> Option<(&AtomicBool, &std::sync::OnceLock<super::jit::OsrCacheSlot>)> {
        let h = header_pc as u32;
        for (pc, queued, slot) in &self.osr_entries {
            if *pc == h {
                return Some((queued, slot));
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
struct RawIns {
    op: OpCode,
    off: usize,
    len: usize,
    a_u16: u16,
    a_i16: i16,
    a_u8: u8,
    b_u8: u8,
}

impl RawIns {
    #[inline]
    fn jump_target(self) -> Option<usize> {
        match self.op {
            OpCode::Jump | OpCode::JumpIfFalse | OpCode::JumpIfTrue | OpCode::Loop => {
                let t = self.off as i64 + 3 + self.a_i16 as i64;
                (t >= 0).then_some(t as usize)
            }
            _ => None,
        }
    }
}

#[inline]
fn read_u16_le(code: &[u8], pos: usize) -> u16 {
    u16::from_le_bytes([code[pos], code[pos + 1]])
}

#[inline]
fn read_i16_le(code: &[u8], pos: usize) -> i16 {
    i16::from_le_bytes([code[pos], code[pos + 1]])
}

#[inline]
fn cmp_of(op: OpCode) -> Option<CmpKind> {
    Some(match op {
        OpCode::Less => CmpKind::Lt,
        OpCode::LessEq => CmpKind::Le,
        OpCode::Greater => CmpKind::Gt,
        OpCode::GreaterEq => CmpKind::Ge,
        OpCode::Equal => CmpKind::Eq,
        OpCode::NotEqual => CmpKind::Ne,
        _ => return None,
    })
}

#[inline]
fn bin_of(op: OpCode) -> Option<BinKind> {
    Some(match op {
        OpCode::Add | OpCode::IAdd => BinKind::Add,
        OpCode::Sub | OpCode::ISub => BinKind::Sub,
        OpCode::Mul | OpCode::IMul => BinKind::Mul,
        OpCode::Div | OpCode::IDiv => BinKind::Div,
        OpCode::Mod | OpCode::IMod => BinKind::Mod,
        _ => return None,
    })
}

#[inline]
fn is_len_const(chunk: &Chunk, cidx: u16) -> bool {
    matches!(
        chunk.constants.get(cidx as usize),
        Some(Value::Str(s)) if s.as_ref() == "len"
    )
}

#[inline]
fn no_internal_targets(raw: &[RawIns], count: usize, targets: &HashSet<usize>) -> bool {
    raw.iter()
        .take(count)
        .skip(1)
        .all(|ins| !targets.contains(&ins.off))
}

impl DecodedChunk {
    /// Decode and fuse a `Chunk`'s validated bytecode once into fixed-width
    /// superinstructions with resolved `pc` jump targets. Returns `None` if
    /// the chunk is malformed, uses non-mappable jump targets, or exceeds `u16`
    /// instruction indexing.
    pub fn compile(chunk: &Chunk) -> Option<Arc<DecodedChunk>> {
        let code = &chunk.code;
        if code.is_empty() {
            return None;
        }
        let mut raw = Vec::with_capacity(code.len() / 2);
        let mut targets: HashSet<usize> = HashSet::new();
        let mut off = 0usize;
        while off < code.len() {
            let op = OpCode::from_u8(code[off])?;
            let oplen = operand_len(op);
            let next = off.checked_add(1 + oplen)?;
            if next > code.len() {
                return None;
            }
            let a_u16 = if oplen >= 2 {
                read_u16_le(code, off + 1)
            } else {
                0
            };
            let a_i16 = if oplen >= 2 {
                read_i16_le(code, off + 1)
            } else {
                0
            };
            let a_u8 = if oplen >= 1 { code[off + 1] } else { 0 };
            let b_u8 = if matches!(op, OpCode::Invoke | OpCode::Construct) && oplen >= 3 {
                code[off + 3]
            } else {
                0
            };
            let r = RawIns {
                op,
                off,
                len: 1 + oplen,
                a_u16,
                a_i16,
                a_u8,
                b_u8,
            };
            if let Some(t) = r.jump_target() {
                if t >= code.len() {
                    return None;
                }
                targets.insert(t);
            }
            if op == OpCode::Try {
                let catch_t = off as i64 + 7 + read_i16_le(code, off + 3) as i64;
                let finally_t = off as i64 + 7 + read_i16_le(code, off + 5) as i64;
                if catch_t < 0 || finally_t < 0 {
                    return None;
                }
                let (cu, fu) = (catch_t as usize, finally_t as usize);
                if cu >= code.len() || fu >= code.len() {
                    return None;
                }
                targets.insert(cu);
                targets.insert(fu);
            }
            raw.push(r);
            off = next;
        }

        let mut int_consts = Vec::new();
        let mut const_to_ic: Vec<Option<u16>> = vec![None; chunk.constants.len()];
        for (i, c) in chunk.constants.iter().enumerate() {
            if let Value::Int(n) = c {
                let ic = u16::try_from(int_consts.len()).ok()?;
                int_consts.push(*n);
                const_to_ic[i] = Some(ic);
            }
        }
        let get_ic =
            |cidx: u16| -> Option<u16> { const_to_ic.get(cidx as usize).copied().flatten() };

        let mut insts = Vec::with_capacity(raw.len());
        let mut ip_to_pc = vec![u32::MAX; code.len()];
        let mut pending_jumps: Vec<(usize, usize)> = Vec::new();
        let mut str_templates: Vec<StrTemplate> = Vec::new();
        let mut str_keys: Vec<(crate::value::collections::KeyStr, u64)> = Vec::new();
        let mut str_append_steps: HashMap<usize, u16> = HashMap::new();
        let mut str_append_finishes: HashMap<usize, u16> = HashMap::new();
        let mut field_pic_count: usize = 0;
        let mut type_fb_count: usize = 0;
        let mut invoke_sites: u16 = 0;

        let mut alloc_field_pic = || -> u16 {
            if field_pic_count < u16::MAX as usize {
                let id = field_pic_count as u16;
                field_pic_count += 1;
                id
            } else {
                u16::MAX
            }
        };
        let mut alloc_type_fb = || -> u16 {
            if type_fb_count < u16::MAX as usize {
                let id = type_fb_count as u16;
                type_fb_count += 1;
                id
            } else {
                u16::MAX
            }
        };
        let mut alloc_invoke_site = || -> u16 {
            if invoke_sites < u16::MAX {
                let id = invoke_sites;
                invoke_sites += 1;
                id
            } else {
                u16::MAX
            }
        };

        let mut k = 0usize;
        while k < raw.len() {
            let pc = u16::try_from(insts.len()).ok()? as usize;
            let orig_ip = raw[k].off as u32;
            ip_to_pc[raw[k].off] = pc as u32;

            // 0a. Intermediate `+` step for an earlier `StrAppendMark`.
            if let Some(&slot) = str_append_steps.get(&k) {
                if matches!(raw[k].op, OpCode::Add | OpCode::IAdd) {
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::StrAppendStep,
                        aux: 0,
                        a: slot,
                        b: 0,
                        c: 0,
                        d: 0,
                        ext: 0,
                    });
                    k += 1;
                    continue;
                }
            }

            // 0b. Finish marker for an earlier `StrAppendMark` (`Add|IAdd; SetLocal s; Pop`).
            if let Some(&slot) = str_append_finishes.get(&k) {
                if k + 2 < raw.len()
                    && matches!(raw[k].op, OpCode::Add | OpCode::IAdd)
                    && raw[k + 1].op == OpCode::SetLocal
                    && raw[k + 1].a_u8 as u16 == slot
                    && raw[k + 2].op == OpCode::Pop
                {
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::StrAppendFinish,
                        aux: 0,
                        a: slot,
                        b: 0,
                        c: 0,
                        d: 0,
                        ext: 0,
                    });
                    k += 3;
                    continue;
                }
            }

            // 0b. AddLocalMulIndex2D (15 instructions):
            //     GetLocal s; GetLocal a; GetLocal i; IndexGet; GetLocal k; IndexGet;
            //     GetLocal b; GetLocal k2; IndexGet; GetLocal j; IndexGet; Mul; Add; SetLocal s2; Pop
            if k + 14 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::GetLocal
                && raw[k + 3].op == OpCode::IndexGet
                && raw[k + 4].op == OpCode::GetLocal
                && raw[k + 5].op == OpCode::IndexGet
                && raw[k + 6].op == OpCode::GetLocal
                && raw[k + 7].op == OpCode::GetLocal
                && raw[k + 8].op == OpCode::IndexGet
                && raw[k + 9].op == OpCode::GetLocal
                && raw[k + 10].op == OpCode::IndexGet
                && matches!(raw[k + 11].op, OpCode::Mul | OpCode::IMul)
                && matches!(raw[k + 12].op, OpCode::Add | OpCode::IAdd)
                && raw[k + 13].op == OpCode::SetLocal
                && raw[k + 14].op == OpCode::Pop
                && raw[k].a_u8 == raw[k + 13].a_u8
                && raw[k + 4].a_u8 == raw[k + 7].a_u8
                && no_internal_targets(&raw[k..], 15, &targets)
            {
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::AddLocalMulIndex2D,
                    aux: 0,
                    a: ((raw[k + 1].a_u8 as u16) << 8) | (raw[k + 2].a_u8 as u16),
                    b: ((raw[k + 6].a_u8 as u16) << 8) | (raw[k + 9].a_u8 as u16),
                    c: ((raw[k].a_u8 as u16) << 8) | (raw[k + 4].a_u8 as u16),
                    d: 0,
                    ext: 0,
                });
                k += 15;
                continue;
            }

            // 1. AddLocalMulIndex2 (11 instructions):
            //    GetLocal dst; GetLocal la; GetLocal idx; IndexGet; GetLocal lb; GetLocal idx2; IndexGet; Mul; Add; SetLocal dst2; Pop
            if k + 10 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::GetLocal
                && raw[k + 3].op == OpCode::IndexGet
                && raw[k + 4].op == OpCode::GetLocal
                && raw[k + 5].op == OpCode::GetLocal
                && raw[k + 6].op == OpCode::IndexGet
                && raw[k + 7].op == OpCode::Mul
                && matches!(raw[k + 8].op, OpCode::Add | OpCode::IAdd)
                && raw[k + 9].op == OpCode::SetLocal
                && raw[k + 10].op == OpCode::Pop
                && raw[k].a_u8 == raw[k + 9].a_u8
                && raw[k + 2].a_u8 == raw[k + 5].a_u8
                && no_internal_targets(&raw[k..], 11, &targets)
            {
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::AddLocalMulIndex2,
                    aux: 0,
                    a: raw[k].a_u8 as u16,
                    b: raw[k + 1].a_u8 as u16,
                    c: raw[k + 4].a_u8 as u16,
                    d: raw[k + 2].a_u8 as u16,
                    ext: 0,
                });
                k += 11;
                continue;
            }

            // 1b. ForEachNext (11 instructions):
            //     Uncapture var; GetLocal idx; GetLocal items; Len; Less; JumpIfFalse end;
            //     GetLocal items; GetLocal idx; IndexGet; SetLocal var; Pop
            if k + 10 < raw.len()
                && raw[k].op == OpCode::Uncapture
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::GetLocal
                && raw[k + 3].op == OpCode::Len
                && raw[k + 4].op == OpCode::Less
                && raw[k + 5].op == OpCode::JumpIfFalse
                && raw[k + 6].op == OpCode::GetLocal
                && raw[k + 7].op == OpCode::GetLocal
                && raw[k + 8].op == OpCode::IndexGet
                && raw[k + 9].op == OpCode::SetLocal
                && raw[k + 10].op == OpCode::Pop
                && raw[k + 1].a_u8 == raw[k + 7].a_u8
                && raw[k + 2].a_u8 == raw[k + 6].a_u8
                && raw[k].a_u8 == raw[k + 9].a_u8
                && no_internal_targets(&raw[k..], 11, &targets)
            {
                if let Some(target_off) = raw[k + 5].jump_target() {
                    pending_jumps.push((pc, target_off));
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::ForEachNext,
                        aux: 0,
                        a: raw[k + 2].a_u8 as u16,
                        b: raw[k + 1].a_u8 as u16,
                        c: raw[k].a_u8 as u16,
                        d: 0,
                        ext: 0,
                    });
                    k += 11;
                    continue;
                }
            }

            // 2. IncMulCmpJumpLocal / IncCmpJumpLocal (tolerating 0..=4 trailing block Pops):
            //    GetLocal i; Const step; Add; SetLocal i; Pop; [0..=4 Pop]; ...
            if k + 4 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::Constant
                && matches!(raw[k + 2].op, OpCode::Add | OpCode::IAdd)
                && raw[k + 3].op == OpCode::SetLocal
                && raw[k + 4].op == OpCode::Pop
                && raw[k].a_u8 == raw[k + 3].a_u8
            {
                if let Some(step_ic) = get_ic(raw[k + 1].a_u16) {
                    let slot = raw[k].a_u8;
                    let mut pops = 0usize;
                    while pops < 4
                        && k + 5 + pops < raw.len()
                        && raw[k + 5 + pops].op == OpCode::Pop
                    {
                        pops += 1;
                    }
                    let p = k + 5 + pops;
                    // 2a. IncMulCmpJumpLocal:
                    //     GetLocal i; GetLocal i; Mul; GetLocal lim; LessEq; JumpIf* target
                    if p + 5 < raw.len()
                        && raw[p].op == OpCode::GetLocal
                        && raw[p].a_u8 == slot
                        && raw[p + 1].op == OpCode::GetLocal
                        && raw[p + 1].a_u8 == slot
                        && raw[p + 2].op == OpCode::Mul
                        && raw[p + 3].op == OpCode::GetLocal
                        && raw[p + 4].op == OpCode::LessEq
                        && no_internal_targets(&raw[k..], 5 + pops + 6, &targets)
                    {
                        if let Some(target_off) = raw[p + 5].jump_target() {
                            let is_jtrue = raw[p + 5].op == OpCode::JumpIfTrue;
                            if is_jtrue || raw[p + 5].op == OpCode::JumpIfFalse {
                                pending_jumps.push((pc, target_off));
                                insts.push(DecodedInst {
                                    orig_ip,
                                    op: DecodedOp::IncMulCmpJumpLocal,
                                    aux: is_jtrue as u8,
                                    a: slot as u16,
                                    b: step_ic,
                                    c: raw[p + 3].a_u8 as u16,
                                    d: 0,
                                    ext: pops as u16,
                                });
                                k += 5 + pops + 6;
                                continue;
                            }
                        }
                    }
                    // 2b. IncCmpJumpLocal:
                    //     GetLocal i; (GetLocal | Const) lim; Cmp; JumpIf* target
                    if p + 3 < raw.len()
                        && raw[p].op == OpCode::GetLocal
                        && raw[p].a_u8 == slot
                        && no_internal_targets(&raw[k..], 5 + pops + 4, &targets)
                    {
                        if let (Some(cmp), Some(target_off)) =
                            (cmp_of(raw[p + 2].op), raw[p + 3].jump_target())
                        {
                            let is_jtrue = raw[p + 3].op == OpCode::JumpIfTrue;
                            if is_jtrue || raw[p + 3].op == OpCode::JumpIfFalse {
                                let lim_opt = match raw[p + 1].op {
                                    OpCode::GetLocal => Some((false, raw[p + 1].a_u8 as u16)),
                                    OpCode::Constant => {
                                        get_ic(raw[p + 1].a_u16).map(|ic| (true, ic))
                                    }
                                    _ => None,
                                };
                                if let Some((lim_is_const, lim_val)) = lim_opt {
                                    let flags = (lim_is_const as u8)
                                        | ((is_jtrue as u8) << 1)
                                        | ((cmp as u8) << 2);
                                    let fused_sum = if pops == 0
                                        && !targets.contains(&(orig_ip as usize))
                                        && int_consts.get(step_ic as usize) == Some(&1)
                                    {
                                        insts.last().and_then(|prev| {
                                            if prev.op == DecodedOp::BinOpLocal2Set
                                                && prev.aux == BinKind::Add as u8
                                                && prev.orig_ip as usize == target_off
                                            {
                                                let sum_slot = prev.a;
                                                let other = if prev.b == sum_slot {
                                                    prev.c
                                                } else if prev.c == sum_slot {
                                                    prev.b
                                                } else {
                                                    return None;
                                                };
                                                if other == slot as u16
                                                    && sum_slot != slot as u16
                                                    && (lim_is_const
                                                        || (lim_val != sum_slot
                                                            && lim_val != slot as u16))
                                                {
                                                    Some(sum_slot)
                                                } else {
                                                    None
                                                }
                                            } else {
                                                None
                                            }
                                        })
                                    } else {
                                        None
                                    };
                                    if let Some(sum_slot) = fused_sum {
                                        let prev_pc = insts.len() - 1;
                                        let prev_orig_ip = insts[prev_pc].orig_ip;
                                        ip_to_pc[orig_ip as usize] = u32::MAX;
                                        insts[prev_pc] = DecodedInst {
                                            orig_ip: prev_orig_ip,
                                            op: DecodedOp::AddLocalIncCmpJump,
                                            aux: flags,
                                            a: sum_slot,
                                            b: slot as u16,
                                            c: lim_val,
                                            d: 0,
                                            ext: 0,
                                        };
                                        pending_jumps.push((prev_pc, target_off));
                                    } else {
                                        pending_jumps.push((pc, target_off));
                                        insts.push(DecodedInst {
                                            orig_ip,
                                            op: DecodedOp::IncCmpJumpLocal,
                                            aux: flags,
                                            a: slot as u16,
                                            b: step_ic,
                                            c: lim_val,
                                            d: 0,
                                            ext: pops as u16,
                                        });
                                    }
                                    k += 5 + pops + 4;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }

            // 3. PrefixStrModSet (7 or 9 instructions):
            //    Const str; GetGlobal g; GetLocal var; Const int_m; Mod; Call 1; Add [; SetLocal dst; Pop]
            if k + 6 < raw.len()
                && raw[k].op == OpCode::Constant
                && matches!(
                    chunk.constants.get(raw[k].a_u16 as usize),
                    Some(Value::Str(_))
                )
                && raw[k + 1].op == OpCode::GetGlobal
                && raw[k + 2].op == OpCode::GetLocal
                && raw[k + 3].op == OpCode::Constant
                && raw[k + 4].op == OpCode::Mod
                && raw[k + 5].op == OpCode::Call
                && raw[k + 5].a_u8 == 1
                && raw[k + 6].op == OpCode::Add
                && no_internal_targets(&raw[k..], 7, &targets)
            {
                if let Some(div_ic) = get_ic(raw[k + 3].a_u16) {
                    let (dst, consumed) = if k + 8 < raw.len()
                        && raw[k + 7].op == OpCode::SetLocal
                        && raw[k + 8].op == OpCode::Pop
                        && !targets.contains(&raw[k + 7].off)
                        && !targets.contains(&raw[k + 8].off)
                    {
                        (raw[k + 7].a_u8 as u16, 9)
                    } else {
                        (u16::MAX, 7)
                    };
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::PrefixStrModSet,
                        aux: 0,
                        a: dst,
                        b: raw[k].a_u16,
                        c: raw[k + 1].a_u16,
                        d: raw[k + 2].a_u8 as u16,
                        ext: div_ic,
                    });
                    k += consumed;
                    continue;
                }
            }

            // 4. General multi-part string template expression (concatenated with `+`):
            if let Some((tpl, consumed, dst_opt)) =
                match_str_template(&raw[k..], chunk, &get_ic, &targets)
            {
                if let Ok(tpl_idx) = u16::try_from(str_templates.len()) {
                    str_templates.push(tpl);
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::EvalStrTemplate,
                        aux: 0,
                        a: tpl_idx,
                        b: dst_opt.unwrap_or(u16::MAX),
                        c: 0,
                        d: 0,
                        ext: 0,
                    });
                    k += consumed;
                    continue;
                }
            }

            // 5. AddLocalIndexGet2 (7 instructions):
            //    GetLocal dst; GetLocal container; GetLocal key; IndexGet; Add; SetLocal dst; Pop
            if k + 6 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::GetLocal
                && raw[k + 3].op == OpCode::IndexGet
                && matches!(raw[k + 4].op, OpCode::Add | OpCode::IAdd)
                && raw[k + 5].op == OpCode::SetLocal
                && raw[k + 6].op == OpCode::Pop
                && raw[k].a_u8 == raw[k + 5].a_u8
                && no_internal_targets(&raw[k..], 7, &targets)
            {
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::AddLocalIndexGet2,
                    aux: 0,
                    a: raw[k].a_u8 as u16,
                    b: raw[k + 1].a_u8 as u16,
                    c: raw[k + 2].a_u8 as u16,
                    d: 0,
                    ext: 0,
                });
                k += 7;
                continue;
            }

            // 6. AddLocalLen (6 instructions):
            //    GetLocal dst; GetLocal obj; Invoke "len" 0; Add; SetLocal dst; Pop
            if k + 5 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::Invoke
                && raw[k + 2].b_u8 == 0
                && is_len_const(chunk, raw[k + 2].a_u16)
                && matches!(raw[k + 3].op, OpCode::Add | OpCode::IAdd)
                && raw[k + 4].op == OpCode::SetLocal
                && raw[k + 5].op == OpCode::Pop
                && raw[k].a_u8 == raw[k + 4].a_u8
                && no_internal_targets(&raw[k..], 6, &targets)
            {
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::AddLocalLen,
                    aux: 0,
                    a: raw[k].a_u8 as u16,
                    b: raw[k + 1].a_u8 as u16,
                    c: 0,
                    d: 0,
                    ext: 0,
                });
                k += 6;
                continue;
            }

            // 7. MulCmpJumpLocal3 (6 instructions):
            //    GetLocal a; GetLocal b; Mul; GetLocal c; LessEq; JumpIf* target
            if k + 5 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::Mul
                && raw[k + 3].op == OpCode::GetLocal
                && raw[k + 4].op == OpCode::LessEq
                && no_internal_targets(&raw[k..], 6, &targets)
            {
                if let Some(target_off) = raw[k + 5].jump_target() {
                    let is_jtrue = raw[k + 5].op == OpCode::JumpIfTrue;
                    if is_jtrue || raw[k + 5].op == OpCode::JumpIfFalse {
                        pending_jumps.push((pc, target_off));
                        insts.push(DecodedInst {
                            orig_ip,
                            op: DecodedOp::MulCmpJumpLocal3,
                            aux: is_jtrue as u8,
                            a: raw[k].a_u8 as u16,
                            b: raw[k + 1].a_u8 as u16,
                            c: raw[k + 3].a_u8 as u16,
                            d: 0,
                            ext: 0,
                        });
                        k += 6;
                        continue;
                    }
                }
            }

            // 8. ModEqZeroJump (6 instructions):
            //    GetLocal a; GetLocal b; Mod; Const int_k; Equal|NotEqual; JumpIf* target
            if k + 5 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::Mod
                && raw[k + 3].op == OpCode::Constant
                && (raw[k + 4].op == OpCode::Equal || raw[k + 4].op == OpCode::NotEqual)
                && no_internal_targets(&raw[k..], 6, &targets)
            {
                if let (Some(k_ic), Some(target_off)) =
                    (get_ic(raw[k + 3].a_u16), raw[k + 5].jump_target())
                {
                    let is_jtrue = raw[k + 5].op == OpCode::JumpIfTrue;
                    if is_jtrue || raw[k + 5].op == OpCode::JumpIfFalse {
                        let is_ne = raw[k + 4].op == OpCode::NotEqual;
                        pending_jumps.push((pc, target_off));
                        insts.push(DecodedInst {
                            orig_ip,
                            op: DecodedOp::ModEqZeroJump,
                            aux: (is_jtrue as u8) | ((is_ne as u8) << 1),
                            a: raw[k].a_u8 as u16,
                            b: raw[k + 1].a_u8 as u16,
                            c: k_ic,
                            d: 0,
                            ext: 0,
                        });
                        k += 6;
                        continue;
                    }
                }
            }

            // 9. AddLocalConst / SubLocalConst / BinOpLocal2Set (5 instructions)
            if k + 4 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 3].op == OpCode::SetLocal
                && raw[k + 4].op == OpCode::Pop
                && no_internal_targets(&raw[k..], 5, &targets)
            {
                if raw[k + 1].op == OpCode::Constant
                    && matches!(
                        raw[k + 2].op,
                        OpCode::Add | OpCode::IAdd | OpCode::Sub | OpCode::ISub
                    )
                {
                    if let Some(c_ic) = get_ic(raw[k + 1].a_u16) {
                        insts.push(DecodedInst {
                            orig_ip,
                            op: if matches!(raw[k + 2].op, OpCode::Add | OpCode::IAdd) {
                                DecodedOp::AddLocalConst
                            } else {
                                DecodedOp::SubLocalConst
                            },
                            aux: 0,
                            a: raw[k + 3].a_u8 as u16,
                            b: raw[k].a_u8 as u16,
                            c: c_ic,
                            d: 0,
                            ext: 0,
                        });
                        k += 5;
                        continue;
                    } else if matches!(raw[k + 2].op, OpCode::Add | OpCode::IAdd)
                        && raw[k].a_u8 == raw[k + 3].a_u8
                        && matches!(
                            chunk.constants.get(raw[k + 1].a_u16 as usize),
                            Some(Value::Str(_))
                        )
                    {
                        insts.push(DecodedInst {
                            orig_ip,
                            op: DecodedOp::StrAppendLocalConst,
                            aux: 0,
                            a: raw[k].a_u8 as u16,
                            b: raw[k + 1].a_u16,
                            c: 0,
                            d: 0,
                            ext: 0,
                        });
                        k += 5;
                        continue;
                    }
                } else if raw[k + 1].op == OpCode::GetLocal {
                    if let Some(bk) = bin_of(raw[k + 2].op) {
                        insts.push(DecodedInst {
                            orig_ip,
                            op: DecodedOp::BinOpLocal2Set,
                            aux: bk as u8,
                            a: raw[k + 3].a_u8 as u16,
                            b: raw[k].a_u8 as u16,
                            c: raw[k + 1].a_u8 as u16,
                            d: 0,
                            ext: 0,
                        });
                        k += 5;
                        continue;
                    }
                }
            }

            // 10. CmpJumpLocal2 / CmpJumpLocalConst (4 instructions)
            if k + 3 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && no_internal_targets(&raw[k..], 4, &targets)
            {
                if let (Some(cmp), Some(target_off)) =
                    (cmp_of(raw[k + 2].op), raw[k + 3].jump_target())
                {
                    let is_jtrue = raw[k + 3].op == OpCode::JumpIfTrue;
                    if is_jtrue || raw[k + 3].op == OpCode::JumpIfFalse {
                        let flags = (is_jtrue as u8) | ((cmp as u8) << 1);
                        if raw[k + 1].op == OpCode::GetLocal {
                            pending_jumps.push((pc, target_off));
                            insts.push(DecodedInst {
                                orig_ip,
                                op: DecodedOp::CmpJumpLocal2,
                                aux: flags,
                                a: raw[k].a_u8 as u16,
                                b: raw[k + 1].a_u8 as u16,
                                c: 0,
                                d: 0,
                                ext: 0,
                            });
                            k += 4;
                            continue;
                        } else if raw[k + 1].op == OpCode::Constant {
                            if let Some(c_ic) = get_ic(raw[k + 1].a_u16) {
                                pending_jumps.push((pc, target_off));
                                insts.push(DecodedInst {
                                    orig_ip,
                                    op: DecodedOp::CmpJumpLocalConst,
                                    aux: flags,
                                    a: raw[k].a_u8 as u16,
                                    b: c_ic,
                                    c: 0,
                                    d: 0,
                                    ext: 0,
                                });
                                k += 4;
                                continue;
                            }
                        }
                    }
                }
            }

            // 11. ListPushLocal2 (4 instructions): GetLocal xs; GetLocal v; Invoke "push" 1; Pop
            if k + 3 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::Invoke
                && raw[k + 2].b_u8 == 1
                && raw[k + 3].op == OpCode::Pop
                && matches!(
                    chunk.constants.get(raw[k + 2].a_u16 as usize),
                    Some(Value::Str(s)) if s.as_ref() == "push"
                )
                && no_internal_targets(&raw[k..], 4, &targets)
            {
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::ListPushLocal2,
                    aux: 0,
                    a: raw[k].a_u8 as u16,
                    b: raw[k + 1].a_u8 as u16,
                    c: 0,
                    d: 0,
                    ext: 0,
                });
                k += 4;
                continue;
            }

            // 11a. CallGlobal1CmpConstJump (6 instructions):
            //      GetGlobal g; GetLocal arg; Call 1; Constant str_c; Equal|NotEqual; JumpIfFalse|JumpIfTrue target
            if k + 5 < raw.len()
                && raw[k].op == OpCode::GetGlobal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::Call
                && raw[k + 2].a_u8 == 1
                && raw[k + 3].op == OpCode::Constant
                && matches!(raw[k + 4].op, OpCode::Equal | OpCode::NotEqual)
                && matches!(raw[k + 5].op, OpCode::JumpIfFalse | OpCode::JumpIfTrue)
                && no_internal_targets(&raw[k..], 6, &targets)
            {
                if let Some(Value::Str(rhs_s)) = chunk.constants.get(raw[k + 3].a_u16 as usize) {
                    if let Some(target_off) = raw[k + 5].jump_target() {
                        let parsed_ext = match rhs_s.as_ref().parse::<i64>() {
                            Ok(n) if n.to_string() == rhs_s.as_ref() => {
                                if let Some(pos) = int_consts.iter().position(|&v| v == n) {
                                    if pos < (u16::MAX as usize - 1) {
                                        pos as u16
                                    } else {
                                        u16::MAX
                                    }
                                } else if int_consts.len() < (u16::MAX as usize - 1) {
                                    let idx = int_consts.len() as u16;
                                    int_consts.push(n);
                                    idx
                                } else {
                                    u16::MAX
                                }
                            }
                            _ => u16::MAX - 1,
                        };
                        if parsed_ext != u16::MAX {
                            let is_jtrue = raw[k + 5].op == OpCode::JumpIfTrue;
                            let is_ne = raw[k + 4].op == OpCode::NotEqual;
                            pending_jumps.push((pc, target_off));
                            insts.push(DecodedInst {
                                orig_ip,
                                op: DecodedOp::CallGlobal1CmpConstJump,
                                aux: (is_jtrue as u8) | ((is_ne as u8) << 1),
                                a: raw[k].a_u16,
                                b: raw[k + 1].a_u8 as u16,
                                c: raw[k + 3].a_u16,
                                d: 0,
                                ext: parsed_ext,
                            });
                            k += 6;
                            continue;
                        }
                    }
                }
            }

            // 11a1. FieldAugLocalPop (7 instructions):
            //   GetLocal obj; Dup; FieldGet name; Rotate 3; IAdd|ISub|IMul|IDiv|IMod; FieldSet name; Pop
            if k + 6 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::Dup
                && raw[k + 2].op == OpCode::FieldGet
                && raw[k + 3].op == OpCode::Rotate
                && raw[k + 3].a_u8 == 3
                && raw[k + 5].op == OpCode::FieldSet
                && raw[k + 5].a_u16 == raw[k + 2].a_u16
                && raw[k + 6].op == OpCode::Pop
                && no_internal_targets(&raw[k..], 7, &targets)
            {
                if let Some(bk) = bin_of(raw[k + 4].op) {
                    let pic_idx = alloc_field_pic();
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::FieldAugLocalPop,
                        aux: bk as u8,
                        a: raw[k].a_u8 as u16,
                        b: raw[k + 2].a_u16,
                        c: pic_idx,
                        d: 0,
                        ext: 0,
                    });
                    k += 7;
                    continue;
                }
            }

            // 11a2. FieldSetLocalPop (4 instructions): GetLocal obj; Rotate 2; FieldSet name; Pop
            if k + 3 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::Rotate
                && raw[k + 1].a_u8 == 2
                && raw[k + 2].op == OpCode::FieldSet
                && raw[k + 3].op == OpCode::Pop
                && no_internal_targets(&raw[k..], 4, &targets)
            {
                let pic_idx = alloc_field_pic();
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::FieldSetLocalPop,
                    aux: 0,
                    a: raw[k].a_u8 as u16,
                    b: raw[k + 2].a_u16,
                    c: pic_idx,
                    d: 0,
                    ext: 0,
                });
                k += 4;
                continue;
            }

            // 11b0. CallGlobalIndexGetLocal2 (5 instructions):
            //   GetGlobal g; GetLocal s; GetLocal i; IndexGet; Call 1
            if k + 4 < raw.len()
                && raw[k].op == OpCode::GetGlobal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::GetLocal
                && raw[k + 3].op == OpCode::IndexGet
                && raw[k + 4].op == OpCode::Call
                && raw[k + 4].a_u8 == 1
                && no_internal_targets(&raw[k..], 5, &targets)
            {
                let byte_len = (raw[k].len
                    + raw[k + 1].len
                    + raw[k + 2].len
                    + raw[k + 3].len
                    + raw[k + 4].len) as u16;
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::CallGlobalIndexGetLocal2,
                    aux: 0,
                    a: raw[k].a_u16,
                    b: raw[k + 1].a_u8 as u16,
                    c: raw[k + 2].a_u8 as u16,
                    d: 0,
                    ext: byte_len,
                });
                k += 5;
                continue;
            }

            // 11b. CallGlobal1 (3 instructions): GetGlobal g; GetLocal arg; Call 1
            if k + 2 < raw.len()
                && raw[k].op == OpCode::GetGlobal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::Call
                && raw[k + 2].a_u8 == 1
                && no_internal_targets(&raw[k..], 3, &targets)
            {
                let byte_len = (raw[k].len + raw[k + 1].len + raw[k + 2].len) as u16;
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::CallGlobal1,
                    aux: 0,
                    a: raw[k].a_u16,
                    b: raw[k + 1].a_u8 as u16,
                    c: 0,
                    d: 0,
                    ext: byte_len,
                });
                k += 3;
                continue;
            }

            // 11c. InvokeLocal1 (3 instructions): GetLocal obj; GetLocal arg1; Invoke name 1
            if k + 2 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::Invoke
                && raw[k + 2].b_u8 == 1
                && no_internal_targets(&raw[k..], 3, &targets)
            {
                let site_idx = alloc_invoke_site();
                let byte_len = (raw[k].len + raw[k + 1].len + raw[k + 2].len) as u16;
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::InvokeLocal1,
                    aux: 1,
                    a: raw[k].a_u8 as u16,
                    b: raw[k + 2].a_u16,
                    c: site_idx,
                    d: raw[k + 1].a_u8 as u16,
                    ext: byte_len,
                });
                k += 3;
                continue;
            }

            // 11c. AddLocalConstPush / SubLocalConstPush / BinLocalConstPush (3 instructions):
            //      GetLocal s; Const ic; Add|Sub|Mul|Div|Mod
            if k + 2 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::Constant
                && matches!(
                    raw[k + 2].op,
                    OpCode::Add | OpCode::Sub | OpCode::Mul | OpCode::Div | OpCode::Mod
                )
                && no_internal_targets(&raw[k..], 3, &targets)
            {
                if let Some(ic) = get_ic(raw[k + 1].a_u16) {
                    let (op, aux, fb) = match raw[k + 2].op {
                        OpCode::Add => (DecodedOp::AddLocalConstPush, 0, 0),
                        OpCode::Sub => (DecodedOp::SubLocalConstPush, 0, 0),
                        OpCode::Mul => (
                            DecodedOp::BinLocalConstPush,
                            BinKind::Mul as u8,
                            alloc_type_fb(),
                        ),
                        OpCode::Div => (
                            DecodedOp::BinLocalConstPush,
                            BinKind::Div as u8,
                            alloc_type_fb(),
                        ),
                        _ => (
                            DecodedOp::BinLocalConstPush,
                            BinKind::Mod as u8,
                            alloc_type_fb(),
                        ),
                    };
                    insts.push(DecodedInst {
                        orig_ip,
                        op,
                        aux,
                        a: raw[k].a_u8 as u16,
                        b: ic,
                        c: fb,
                        d: 0,
                        ext: 0,
                    });
                    k += 3;
                    continue;
                }
            }

            // 11d. IndexAugLocal (8 / 10 / 12 instructions): in-place a[i] = a[i] op rhs
            if k + 11 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::IndexGet
                && raw[k + 3].op == OpCode::GetLocal
                && raw[k + 4].op == OpCode::GetLocal
                && raw[k + 7].op == OpCode::GetLocal
                && raw[k + 8].op == OpCode::GetLocal
                && raw[k + 9].op == OpCode::Rotate
                && raw[k + 9].a_u8 == 3
                && raw[k + 10].op == OpCode::IndexSet
                && raw[k + 11].op == OpCode::Pop
                && raw[k].a_u8 == raw[k + 7].a_u8
                && raw[k + 1].a_u8 == raw[k + 8].a_u8
                && no_internal_targets(&raw[k..], 12, &targets)
            {
                if let (Some(bk2), Some(bk1)) = (bin_of(raw[k + 5].op), bin_of(raw[k + 6].op)) {
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::IndexAugLocal,
                        aux: (bk1 as u8) | (3 << 3),
                        a: raw[k].a_u8 as u16,
                        b: raw[k + 1].a_u8 as u16,
                        c: ((raw[k + 3].a_u8 as u16) << 8) | (raw[k + 4].a_u8 as u16),
                        d: 0,
                        ext: bk2 as u16,
                    });
                    k += 12;
                    continue;
                }
            }
            if k + 9 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::IndexGet
                && raw[k + 5].op == OpCode::GetLocal
                && raw[k + 6].op == OpCode::GetLocal
                && raw[k + 7].op == OpCode::Rotate
                && raw[k + 7].a_u8 == 3
                && raw[k + 8].op == OpCode::IndexSet
                && raw[k + 9].op == OpCode::Pop
                && raw[k].a_u8 == raw[k + 5].a_u8
                && raw[k + 1].a_u8 == raw[k + 6].a_u8
                && no_internal_targets(&raw[k..], 10, &targets)
            {
                if let Some(bk1) = bin_of(raw[k + 4].op) {
                    if raw[k + 3].op == OpCode::GetLocal {
                        insts.push(DecodedInst {
                            orig_ip,
                            op: DecodedOp::IndexAugLocal,
                            aux: (bk1 as u8) | (1 << 3),
                            a: raw[k].a_u8 as u16,
                            b: raw[k + 1].a_u8 as u16,
                            c: raw[k + 3].a_u8 as u16,
                            d: 0,
                            ext: 0,
                        });
                        k += 10;
                        continue;
                    } else if raw[k + 3].op == OpCode::Constant {
                        if let Some(ic) = get_ic(raw[k + 3].a_u16) {
                            insts.push(DecodedInst {
                                orig_ip,
                                op: DecodedOp::IndexAugLocal,
                                aux: (bk1 as u8) | (2 << 3),
                                a: raw[k].a_u8 as u16,
                                b: raw[k + 1].a_u8 as u16,
                                c: ic,
                                d: 0,
                                ext: 0,
                            });
                            k += 10;
                            continue;
                        }
                    }
                }
            }
            if k + 7 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::Dup2
                && raw[k + 3].op == OpCode::IndexGet
                && raw[k + 4].op == OpCode::Rotate
                && raw[k + 4].a_u8 == 4
                && raw[k + 6].op == OpCode::IndexSet
                && raw[k + 7].op == OpCode::Pop
                && no_internal_targets(&raw[k..], 8, &targets)
            {
                if let Some(bk1) = bin_of(raw[k + 5].op) {
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::IndexAugLocal,
                        aux: bk1 as u8,
                        a: raw[k].a_u8 as u16,
                        b: raw[k + 1].a_u8 as u16,
                        c: 0,
                        d: 0,
                        ext: 0,
                    });
                    k += 8;
                    continue;
                }
            }

            // 11e. CmpEqStrIndexLocal (7..12 instructions):
            //      s1[i (+ off1)] ==/!= s2[j (+ off2)] [; JumpIf*]
            if let Some((s1, i_slot, off1, c1)) = match_str_index_arg(&raw[k..], chunk) {
                if let Some((s2, j_slot, off2, c2)) = match_str_index_arg(&raw[k + c1..], chunk) {
                    let cmp_idx = k + c1 + c2;
                    if cmp_idx < raw.len()
                        && matches!(raw[cmp_idx].op, OpCode::Equal | OpCode::NotEqual)
                    {
                        let is_ne = raw[cmp_idx].op == OpCode::NotEqual;
                        let jmp_idx = cmp_idx + 1;
                        let jump_match = if jmp_idx < raw.len()
                            && no_internal_targets(&raw[k..], c1 + c2 + 2, &targets)
                        {
                            match raw[jmp_idx].op {
                                OpCode::JumpIfFalse => {
                                    raw[jmp_idx].jump_target().map(|t| (false, t))
                                }
                                OpCode::JumpIfTrue => raw[jmp_idx].jump_target().map(|t| (true, t)),
                                _ => None,
                            }
                        } else {
                            None
                        };
                        if let Some((is_jtrue, target_off)) = jump_match {
                            pending_jumps.push((pc, target_off));
                            insts.push(DecodedInst {
                                orig_ip,
                                op: DecodedOp::CmpEqStrIndexLocal,
                                aux: (is_ne as u8) | 2 | ((is_jtrue as u8) << 2),
                                a: ((s1 as u16) << 8) | (i_slot as u16),
                                b: ((s2 as u16) << 8) | (j_slot as u16),
                                c: (((off1 as u8) as u16) << 8) | ((off2 as u8) as u16),
                                d: 0,
                                ext: 0,
                            });
                            k += c1 + c2 + 2;
                            continue;
                        } else if no_internal_targets(&raw[k..], c1 + c2 + 1, &targets) {
                            insts.push(DecodedInst {
                                orig_ip,
                                op: DecodedOp::CmpEqStrIndexLocal,
                                aux: is_ne as u8,
                                a: ((s1 as u16) << 8) | (i_slot as u16),
                                b: ((s2 as u16) << 8) | (j_slot as u16),
                                c: (((off1 as u8) as u16) << 8) | ((off2 as u8) as u16),
                                d: u16::MAX,
                                ext: 0,
                            });
                            k += c1 + c2 + 1;
                            continue;
                        }
                    }
                }
            }

            // 11f. IndexSetLocal3 (6 instructions):
            //      GetLocal v; GetLocal a; GetLocal i; Rotate 3; IndexSet; Pop
            if k + 5 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::GetLocal
                && raw[k + 3].op == OpCode::Rotate
                && raw[k + 3].a_u8 == 3
                && raw[k + 4].op == OpCode::IndexSet
                && raw[k + 5].op == OpCode::Pop
                && no_internal_targets(&raw[k..], 6, &targets)
            {
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::IndexSetLocal3,
                    aux: 0,
                    a: raw[k + 1].a_u8 as u16,
                    b: raw[k + 2].a_u8 as u16,
                    c: raw[k].a_u8 as u16,
                    d: 0,
                    ext: 0,
                });
                k += 6;
                continue;
            }

            // 11g. Index2GetLocal3 (5 instructions):
            //      GetLocal a; GetLocal i; IndexGet; GetLocal k; IndexGet
            if k + 4 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::IndexGet
                && raw[k + 3].op == OpCode::GetLocal
                && raw[k + 4].op == OpCode::IndexGet
                && no_internal_targets(&raw[k..], 5, &targets)
            {
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::Index2GetLocal3,
                    aux: 0,
                    a: raw[k].a_u8 as u16,
                    b: raw[k + 1].a_u8 as u16,
                    c: raw[k + 3].a_u8 as u16,
                    d: 0,
                    ext: 0,
                });
                k += 5;
                continue;
            }

            // 11h. IndexSetLocalPop (5 instructions):
            //      GetLocal a; GetLocal i; Rotate 3; IndexSet; Pop
            if k + 4 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::Rotate
                && raw[k + 2].a_u8 == 3
                && raw[k + 3].op == OpCode::IndexSet
                && raw[k + 4].op == OpCode::Pop
                && no_internal_targets(&raw[k..], 5, &targets)
            {
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::IndexSetLocalPop,
                    aux: 0,
                    a: raw[k].a_u8 as u16,
                    b: raw[k + 1].a_u8 as u16,
                    c: 0,
                    d: 0,
                    ext: 0,
                });
                k += 5;
                continue;
            }

            // 11i. IndexSetLocalConst (5 instructions):
            //      GetLocal a; Constant cidx; Rotate 3; IndexSet; Pop
            if k + 4 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::Constant
                && raw[k + 2].op == OpCode::Rotate
                && raw[k + 2].a_u8 == 3
                && raw[k + 3].op == OpCode::IndexSet
                && raw[k + 4].op == OpCode::Pop
                && no_internal_targets(&raw[k..], 5, &targets)
            {
                let cidx = raw[k + 1].a_u16;
                match chunk.constants.get(cidx as usize) {
                    Some(Value::Str(s)) => {
                        if let Ok(key_idx) = u16::try_from(str_keys.len()) {
                            let h = crate::value::collections::fx_hash_str(s.as_ref());
                            let ks = crate::value::collections::intern_key_with_hash(s.as_ref(), h);
                            str_keys.push((ks, h));
                            insts.push(DecodedInst {
                                orig_ip,
                                op: DecodedOp::IndexSetLocalConst,
                                aux: 1,
                                a: raw[k].a_u8 as u16,
                                b: cidx,
                                c: key_idx,
                                d: 0,
                                ext: 0,
                            });
                            k += 5;
                            continue;
                        }
                    }
                    Some(Value::Int(_)) => {
                        if let Some(ic) = get_ic(cidx) {
                            insts.push(DecodedInst {
                                orig_ip,
                                op: DecodedOp::IndexSetLocalConst,
                                aux: 2,
                                a: raw[k].a_u8 as u16,
                                b: cidx,
                                c: ic,
                                d: 0,
                                ext: 0,
                            });
                            k += 5;
                            continue;
                        }
                    }
                    _ => {}
                }
            }

            // 12. IndexGetLocal2 (3 instructions): GetLocal container; GetLocal idx; IndexGet
            if k + 2 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::GetLocal
                && raw[k + 2].op == OpCode::IndexGet
                && no_internal_targets(&raw[k..], 3, &targets)
            {
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::IndexGetLocal2,
                    aux: 0,
                    a: raw[k].a_u8 as u16,
                    b: raw[k + 1].a_u8 as u16,
                    c: 0,
                    d: 0,
                    ext: 0,
                });
                k += 3;
                continue;
            }

            // 12b. IndexGetLocalConst (3 instructions): GetLocal container; Constant cidx; IndexGet
            if k + 2 < raw.len()
                && raw[k].op == OpCode::GetLocal
                && raw[k + 1].op == OpCode::Constant
                && raw[k + 2].op == OpCode::IndexGet
                && no_internal_targets(&raw[k..], 3, &targets)
            {
                let cidx = raw[k + 1].a_u16;
                match chunk.constants.get(cidx as usize) {
                    Some(Value::Str(s)) => {
                        if let Ok(key_idx) = u16::try_from(str_keys.len()) {
                            let h = crate::value::collections::fx_hash_str(s.as_ref());
                            let ks = crate::value::collections::intern_key_with_hash(s.as_ref(), h);
                            str_keys.push((ks, h));
                            insts.push(DecodedInst {
                                orig_ip,
                                op: DecodedOp::IndexGetLocalConst,
                                aux: 1,
                                a: raw[k].a_u8 as u16,
                                b: cidx,
                                c: key_idx,
                                d: 0,
                                ext: 0,
                            });
                            k += 3;
                            continue;
                        }
                    }
                    Some(Value::Int(_)) => {
                        insts.push(DecodedInst {
                            orig_ip,
                            op: DecodedOp::IndexGetLocalConst,
                            aux: 2,
                            a: raw[k].a_u8 as u16,
                            b: cidx,
                            c: 0,
                            d: 0,
                            ext: 0,
                        });
                        k += 3;
                        continue;
                    }
                    _ => {}
                }
            }

            // 13. ConstSetLocal (3 instructions): Constant c; SetLocal dst; Pop
            if k + 2 < raw.len()
                && raw[k].op == OpCode::Constant
                && raw[k + 1].op == OpCode::SetLocal
                && raw[k + 2].op == OpCode::Pop
                && no_internal_targets(&raw[k..], 3, &targets)
            {
                insts.push(DecodedInst {
                    orig_ip,
                    op: DecodedOp::ConstSetLocal,
                    aux: 0,
                    a: raw[k + 1].a_u8 as u16,
                    b: raw[k].a_u16,
                    c: 0,
                    d: 0,
                    ext: get_ic(raw[k].a_u16).unwrap_or(u16::MAX),
                });
                k += 3;
                continue;
            }

            // 14. 2-instruction pairs: InvokeLenLocal, ReturnFalse/True/Local, SetLocalPop
            if k + 1 < raw.len() && no_internal_targets(&raw[k..], 2, &targets) {
                if raw[k].op == OpCode::GetLocal
                    && raw[k + 1].op == OpCode::Invoke
                    && raw[k + 1].b_u8 == 0
                    && is_len_const(chunk, raw[k + 1].a_u16)
                {
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::InvokeLenLocal,
                        aux: 0,
                        a: raw[k].a_u8 as u16,
                        b: 0,
                        c: 0,
                        d: 0,
                        ext: 0,
                    });
                    k += 2;
                    continue;
                }
                if raw[k].op == OpCode::GetLocal
                    && raw[k + 1].op == OpCode::Invoke
                    && raw[k + 1].b_u8 == 0
                {
                    let site_idx = alloc_invoke_site();
                    let byte_len = (raw[k].len + raw[k + 1].len) as u16;
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::InvokeLocal0,
                        aux: 0,
                        a: raw[k].a_u8 as u16,
                        b: raw[k + 1].a_u16,
                        c: site_idx,
                        d: 0,
                        ext: byte_len,
                    });
                    k += 2;
                    continue;
                }
                if raw[k].op == OpCode::Constant
                    && matches!(
                        raw[k + 1].op,
                        OpCode::Add | OpCode::Sub | OpCode::Mul | OpCode::Div | OpCode::Mod
                    )
                {
                    if let Some(ic) = get_ic(raw[k].a_u16) {
                        if let Some(bk) = bin_of(raw[k + 1].op) {
                            let fb = alloc_type_fb();
                            insts.push(DecodedInst {
                                orig_ip,
                                op: DecodedOp::BinConstPush,
                                aux: bk as u8,
                                a: ic,
                                b: 0,
                                c: fb,
                                d: 0,
                                ext: 0,
                            });
                            k += 2;
                            continue;
                        }
                    }
                }
                if raw[k].op == OpCode::False && raw[k + 1].op == OpCode::Return {
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::ReturnFalse,
                        aux: 0,
                        a: 0,
                        b: 0,
                        c: 0,
                        d: 0,
                        ext: 0,
                    });
                    k += 2;
                    continue;
                }
                if raw[k].op == OpCode::True && raw[k + 1].op == OpCode::Return {
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::ReturnTrue,
                        aux: 0,
                        a: 0,
                        b: 0,
                        c: 0,
                        d: 0,
                        ext: 0,
                    });
                    k += 2;
                    continue;
                }
                if raw[k].op == OpCode::GetLocal && raw[k + 1].op == OpCode::Return {
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::ReturnLocal,
                        aux: 0,
                        a: raw[k].a_u8 as u16,
                        b: 0,
                        c: 0,
                        d: 0,
                        ext: 0,
                    });
                    k += 2;
                    continue;
                }
                if raw[k].op == OpCode::SetLocal && raw[k + 1].op == OpCode::Pop {
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::SetLocalPop,
                        aux: 0,
                        a: raw[k].a_u8 as u16,
                        b: 0,
                        c: 0,
                        d: 0,
                        ext: 0,
                    });
                    k += 2;
                    continue;
                }
                if raw[k].op == OpCode::IndexSet && raw[k + 1].op == OpCode::Pop {
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::IndexSetPop,
                        aux: 0,
                        a: 0,
                        b: 0,
                        c: 0,
                        d: 0,
                        ext: 0,
                    });
                    k += 2;
                    continue;
                }
                if raw[k].op == OpCode::Invoke
                    && raw[k].b_u8 == 1
                    && raw[k + 1].op == OpCode::Pop
                    && matches!(
                        chunk.constants.get(raw[k].a_u16 as usize),
                        Some(Value::Str(s)) if s.as_ref() == "push"
                    )
                {
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::ListPushPop,
                        aux: 0,
                        a: 0,
                        b: 0,
                        c: 0,
                        d: 0,
                        ext: 0,
                    });
                    k += 2;
                    continue;
                }
                if raw[k].op == OpCode::GetLocal && raw[k + 1].op == OpCode::FieldGet {
                    let pic_idx = alloc_field_pic();
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::FieldGetLocal,
                        aux: 0,
                        a: raw[k].a_u8 as u16,
                        b: raw[k + 1].a_u16,
                        c: pic_idx,
                        d: 0,
                        ext: 0,
                    });
                    k += 2;
                    continue;
                }
                if raw[k].op == OpCode::FieldSet && raw[k + 1].op == OpCode::Pop {
                    let pic_idx = alloc_field_pic();
                    insts.push(DecodedInst {
                        orig_ip,
                        op: DecodedOp::FieldSetPop,
                        aux: 0,
                        a: raw[k].a_u16,
                        b: pic_idx,
                        c: 0,
                        d: 0,
                        ext: 0,
                    });
                    k += 2;
                    continue;
                }
            }

            // 14b. General `s = s + <e1> [+ <e2> ...]` append mark:
            //      `GetLocal s; <rhs1>; Add|IAdd; [<rhs2>; Add|IAdd; ...] SetLocal s; Pop`
            if raw[k].op == OpCode::GetLocal {
                let s_slot = raw[k].a_u8;
                let mut depth: i32 = 0;
                let mut steps: Vec<usize> = Vec::new();
                let mut found_end: Option<usize> = None;
                let max_j = (raw.len().saturating_sub(k + 3)).min(48);
                for j in 1..=max_j {
                    let cur = &raw[k + j];
                    if targets.contains(&cur.off) {
                        break;
                    }
                    if depth == 1 && matches!(cur.op, OpCode::Add | OpCode::IAdd) {
                        if k + j + 2 < raw.len()
                            && !targets.contains(&raw[k + j + 1].off)
                            && !targets.contains(&raw[k + j + 2].off)
                            && raw[k + j + 1].op == OpCode::SetLocal
                            && raw[k + j + 1].a_u8 == s_slot
                            && raw[k + j + 2].op == OpCode::Pop
                        {
                            found_end = Some(k + j);
                            break;
                        }
                        steps.push(k + j);
                        depth = 0;
                        continue;
                    }
                    let delta = match cur.op {
                        OpCode::GetLocal if cur.a_u8 != s_slot => 1,
                        OpCode::GetGlobal
                        | OpCode::Constant
                        | OpCode::True
                        | OpCode::False
                        | OpCode::Null => 1,
                        OpCode::Neg | OpCode::Not | OpCode::FieldGet if depth >= 1 => 0,
                        OpCode::Add
                        | OpCode::IAdd
                        | OpCode::Sub
                        | OpCode::Mul
                        | OpCode::Div
                        | OpCode::Mod
                        | OpCode::IndexGet
                            if depth >= 2 =>
                        {
                            -1
                        }
                        OpCode::Call if depth > cur.a_u8 as i32 => -(cur.a_u8 as i32),
                        OpCode::Invoke if depth > cur.b_u8 as i32 => -(cur.b_u8 as i32),
                        _ => break,
                    };
                    depth += delta;
                    if depth <= 0 {
                        break;
                    }
                }
                if let Some(end_k) = found_end {
                    let conflict = str_append_finishes.contains_key(&end_k)
                        || str_append_steps.contains_key(&end_k)
                        || steps.iter().any(|sk| {
                            str_append_steps.contains_key(sk)
                                || str_append_finishes.contains_key(sk)
                        });
                    if !conflict {
                        str_append_finishes.insert(end_k, s_slot as u16);
                        // Ensure no multi-instruction rule in `k+1..end_k` fuses across `end_k` or any `step_k`.
                        targets.insert(raw[end_k].off);
                        for step_k in steps {
                            str_append_steps.insert(step_k, s_slot as u16);
                            targets.insert(raw[step_k].off);
                        }
                        insts.push(DecodedInst {
                            orig_ip,
                            op: DecodedOp::StrAppendMark,
                            aux: 0,
                            a: s_slot as u16,
                            b: 0,
                            c: 0,
                            d: 0,
                            ext: 0,
                        });
                        k += 1;
                        continue;
                    }
                }
            }

            // 15. Single instruction mappings
            let single = match raw[k].op {
                OpCode::GetLocal => DecodedInst {
                    orig_ip,
                    op: DecodedOp::GetLocal,
                    aux: 0,
                    a: raw[k].a_u8 as u16,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::SetLocal => DecodedInst {
                    orig_ip,
                    op: DecodedOp::SetLocal,
                    aux: 0,
                    a: raw[k].a_u8 as u16,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Constant => {
                    if let Some(ic) = get_ic(raw[k].a_u16) {
                        DecodedInst {
                            orig_ip,
                            op: DecodedOp::IntConst,
                            aux: 0,
                            a: ic,
                            b: raw[k].a_u16,
                            c: 0,
                            d: 0,
                            ext: 0,
                        }
                    } else {
                        DecodedInst {
                            orig_ip,
                            op: DecodedOp::Const,
                            aux: 0,
                            a: raw[k].a_u16,
                            b: 0,
                            c: 0,
                            d: 0,
                            ext: 0,
                        }
                    }
                }
                OpCode::Jump | OpCode::JumpIfFalse | OpCode::JumpIfTrue | OpCode::Loop => {
                    let target_off = raw[k].jump_target()?;
                    pending_jumps.push((pc, target_off));
                    let op = match raw[k].op {
                        OpCode::Jump => DecodedOp::Jump,
                        OpCode::JumpIfFalse => DecodedOp::JumpIfFalse,
                        OpCode::JumpIfTrue => DecodedOp::JumpIfTrue,
                        _ => DecodedOp::Loop,
                    };
                    DecodedInst {
                        orig_ip,
                        op,
                        aux: 0,
                        a: 0,
                        b: 0,
                        c: 0,
                        d: 0,
                        ext: 0,
                    }
                }
                OpCode::Add => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Add,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: alloc_type_fb(),
                    d: 0,
                    ext: 0,
                },
                OpCode::Sub => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Sub,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: alloc_type_fb(),
                    d: 0,
                    ext: 0,
                },
                OpCode::Mul => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Mul,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: alloc_type_fb(),
                    d: 0,
                    ext: 0,
                },
                OpCode::Div => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Div,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: alloc_type_fb(),
                    d: 0,
                    ext: 0,
                },
                OpCode::Mod => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Mod,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: alloc_type_fb(),
                    d: 0,
                    ext: 0,
                },
                OpCode::Equal => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Equal,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: alloc_type_fb(),
                    d: 0,
                    ext: 0,
                },
                OpCode::NotEqual => DecodedInst {
                    orig_ip,
                    op: DecodedOp::NotEqual,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: alloc_type_fb(),
                    d: 0,
                    ext: 0,
                },
                OpCode::Less => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Less,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: alloc_type_fb(),
                    d: 0,
                    ext: 0,
                },
                OpCode::LessEq => DecodedInst {
                    orig_ip,
                    op: DecodedOp::LessEq,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: alloc_type_fb(),
                    d: 0,
                    ext: 0,
                },
                OpCode::Greater => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Greater,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: alloc_type_fb(),
                    d: 0,
                    ext: 0,
                },
                OpCode::GreaterEq => DecodedInst {
                    orig_ip,
                    op: DecodedOp::GreaterEq,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: alloc_type_fb(),
                    d: 0,
                    ext: 0,
                },
                OpCode::Pop => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Pop,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Return => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Return,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::GetGlobal => DecodedInst {
                    orig_ip,
                    op: DecodedOp::GetGlobal,
                    aux: 0,
                    a: raw[k].a_u16,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::SetGlobal => DecodedInst {
                    orig_ip,
                    op: DecodedOp::SetGlobal,
                    aux: 0,
                    a: raw[k].a_u16,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::GetUpvalue => DecodedInst {
                    orig_ip,
                    op: DecodedOp::GetUpvalue,
                    aux: 0,
                    a: raw[k].a_u8 as u16,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::SetUpvalue => DecodedInst {
                    orig_ip,
                    op: DecodedOp::SetUpvalue,
                    aux: 0,
                    a: raw[k].a_u8 as u16,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Call => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Call,
                    aux: raw[k].a_u8,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: raw[k].len as u16,
                },
                OpCode::Invoke => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Invoke,
                    aux: raw[k].b_u8,
                    a: raw[k].a_u16,
                    b: alloc_invoke_site(),
                    c: 0,
                    d: 0,
                    ext: raw[k].len as u16,
                },
                OpCode::FieldGet => DecodedInst {
                    orig_ip,
                    op: DecodedOp::FieldGet,
                    aux: 0,
                    a: raw[k].a_u16,
                    b: alloc_field_pic(),
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::FieldGetSoft => DecodedInst {
                    orig_ip,
                    op: DecodedOp::FieldGetSoft,
                    aux: 0,
                    a: raw[k].a_u16,
                    b: alloc_field_pic(),
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::FieldSet => DecodedInst {
                    orig_ip,
                    op: DecodedOp::FieldSet,
                    aux: 0,
                    a: raw[k].a_u16,
                    b: alloc_field_pic(),
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Construct => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Construct,
                    aux: raw[k].b_u8,
                    a: raw[k].a_u16,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Closure => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Closure,
                    aux: 0,
                    a: raw[k].a_u16,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: raw[k].len as u16,
                },
                OpCode::IndexGet => DecodedInst {
                    orig_ip,
                    op: DecodedOp::IndexGet,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: alloc_type_fb(),
                    d: 0,
                    ext: 0,
                },
                OpCode::IndexSet => DecodedInst {
                    orig_ip,
                    op: DecodedOp::IndexSet,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::True => DecodedInst {
                    orig_ip,
                    op: DecodedOp::True,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::False => DecodedInst {
                    orig_ip,
                    op: DecodedOp::False,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Null => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Null,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::None => DecodedInst {
                    orig_ip,
                    op: DecodedOp::NoneVal,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Truthy => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Truthy,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Not => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Not,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Neg => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Neg,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Dup => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Dup,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Dup2 => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Dup2,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Rotate => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Rotate,
                    aux: raw[k].a_u8,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Uncapture => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Uncapture,
                    aux: 0,
                    a: raw[k].a_u8 as u16,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                OpCode::Len => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Len,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
                _ => DecodedInst {
                    orig_ip,
                    op: DecodedOp::Fallback,
                    aux: 0,
                    a: 0,
                    b: 0,
                    c: 0,
                    d: 0,
                    ext: 0,
                },
            };
            insts.push(single);
            k += 1;
        }

        // Resolve all jump targets to decoded `pc` indices.
        for (pc, target_off) in pending_jumps {
            let mapped = *ip_to_pc.get(target_off)?;
            if mapped == u32::MAX || mapped as usize >= insts.len() {
                return None;
            }
            insts[pc].d = mapped as u16;
        }

        // Record orig_ip -> pc for return sites of any Fallback Call/Invoke too
        // (all single ops and CallGlobal1 next instructions were already mapped).
        let _ = HashMap::<usize, usize>::new;

        let is_pure_leaf = !insts.is_empty()
            && insts.iter().all(|ins| {
                matches!(
                    ins.op,
                    DecodedOp::AddLocalConst
                        | DecodedOp::SubLocalConst
                        | DecodedOp::AddLocalConstPush
                        | DecodedOp::SubLocalConstPush
                        | DecodedOp::BinLocalConstPush
                        | DecodedOp::BinConstPush
                        | DecodedOp::IncCmpJumpLocal
                        | DecodedOp::AddLocalIncCmpJump
                        | DecodedOp::IncMulCmpJumpLocal
                        | DecodedOp::CmpJumpLocal2
                        | DecodedOp::CmpJumpLocalConst
                        | DecodedOp::MulCmpJumpLocal3
                        | DecodedOp::ModEqZeroJump
                        | DecodedOp::BinOpLocal2Set
                        | DecodedOp::ReturnFalse
                        | DecodedOp::ReturnTrue
                        | DecodedOp::ReturnLocal
                        | DecodedOp::Return
                        | DecodedOp::GetLocal
                        | DecodedOp::SetLocal
                        | DecodedOp::SetLocalPop
                        | DecodedOp::Const
                        | DecodedOp::IntConst
                        | DecodedOp::ConstSetLocal
                        | DecodedOp::Jump
                        | DecodedOp::JumpIfFalse
                        | DecodedOp::JumpIfTrue
                        | DecodedOp::Loop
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
                        | DecodedOp::True
                        | DecodedOp::False
                        | DecodedOp::Null
                        | DecodedOp::Not
                        | DecodedOp::Neg
                        | DecodedOp::Dup
                        | DecodedOp::Pop
                )
            });

        let is_method_leaf = !insts.is_empty()
            && !is_pure_leaf
            && insts.iter().all(|ins| {
                matches!(
                    ins.op,
                    DecodedOp::AddLocalConst
                        | DecodedOp::SubLocalConst
                        | DecodedOp::AddLocalConstPush
                        | DecodedOp::SubLocalConstPush
                        | DecodedOp::BinLocalConstPush
                        | DecodedOp::BinConstPush
                        | DecodedOp::IncCmpJumpLocal
                        | DecodedOp::AddLocalIncCmpJump
                        | DecodedOp::IncMulCmpJumpLocal
                        | DecodedOp::CmpJumpLocal2
                        | DecodedOp::CmpJumpLocalConst
                        | DecodedOp::MulCmpJumpLocal3
                        | DecodedOp::ModEqZeroJump
                        | DecodedOp::BinOpLocal2Set
                        | DecodedOp::FieldGetLocal
                        | DecodedOp::FieldGet
                        | DecodedOp::FieldSet
                        | DecodedOp::FieldSetPop
                        | DecodedOp::FieldSetLocalPop
                        | DecodedOp::FieldAugLocalPop
                        | DecodedOp::ReturnFalse
                        | DecodedOp::ReturnTrue
                        | DecodedOp::ReturnLocal
                        | DecodedOp::Return
                        | DecodedOp::GetLocal
                        | DecodedOp::SetLocal
                        | DecodedOp::SetLocalPop
                        | DecodedOp::Const
                        | DecodedOp::IntConst
                        | DecodedOp::ConstSetLocal
                        | DecodedOp::Jump
                        | DecodedOp::JumpIfFalse
                        | DecodedOp::JumpIfTrue
                        | DecodedOp::Loop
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
                        | DecodedOp::True
                        | DecodedOp::False
                        | DecodedOp::Null
                        | DecodedOp::Not
                        | DecodedOp::Neg
                        | DecodedOp::Dup
                        | DecodedOp::Rotate
                        | DecodedOp::Pop
                )
            });

        let mut osr_headers: Vec<u32> = Vec::new();
        for (pc, ins) in insts.iter().enumerate() {
            if matches!(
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
            ) || (ins.op == DecodedOp::CmpEqStrIndexLocal && (ins.aux & 2) != 0)
            {
                let t = ins.d as usize;
                if t <= pc && !osr_headers.contains(&(t as u32)) && osr_headers.len() < 16 {
                    osr_headers.push(t as u32);
                }
            }
        }
        osr_headers.sort_unstable();
        let osr_entries = osr_headers
            .into_iter()
            .map(|h| (h, AtomicBool::new(false), std::sync::OnceLock::new()))
            .collect();

        Some(Arc::new(DecodedChunk {
            insts,
            ip_to_pc,
            int_consts,
            str_templates,
            str_keys,
            is_pure_leaf,
            is_method_leaf,
            feedback: FeedbackVector::new(field_pic_count, type_fb_count, invoke_sites),
            jit: std::sync::OnceLock::new(),
            jit_queued: AtomicBool::new(false),
            has_compiled_osr: AtomicBool::new(false),
            osr_entries,
        }))
    }
}

fn match_str_index_arg(raw: &[RawIns], chunk: &Chunk) -> Option<(u8, u8, i8, usize)> {
    if raw.len() >= 5
        && raw[0].op == OpCode::GetLocal
        && raw[1].op == OpCode::GetLocal
        && raw[2].op == OpCode::Constant
        && matches!(
            raw[3].op,
            OpCode::Add | OpCode::IAdd | OpCode::Sub | OpCode::ISub
        )
        && raw[4].op == OpCode::IndexGet
    {
        if let Some(Value::Int(n)) = chunk.constants.get(raw[2].a_u16 as usize) {
            let signed = if matches!(raw[3].op, OpCode::Add | OpCode::IAdd) {
                *n
            } else {
                n.checked_neg()?
            };
            let off = i8::try_from(signed).ok()?;
            return Some((raw[0].a_u8, raw[1].a_u8, off, 5));
        }
    }
    if raw.len() >= 3
        && raw[0].op == OpCode::GetLocal
        && raw[1].op == OpCode::GetLocal
        && raw[2].op == OpCode::IndexGet
    {
        return Some((raw[0].a_u8, raw[1].a_u8, 0, 3));
    }
    None
}

fn match_str_template(
    raw: &[RawIns],
    chunk: &Chunk,
    get_ic: &dyn Fn(u16) -> Option<u16>,
    targets: &HashSet<usize>,
) -> Option<(StrTemplate, usize, Option<u16>)> {
    if raw.len() < 4 || raw[0].op != OpCode::Constant {
        return None;
    }
    if !matches!(
        chunk.constants.get(raw[0].a_u16 as usize),
        Some(Value::Str(_))
    ) {
        return None;
    }
    let mut parts = vec![StrPartKind::Lit(raw[0].a_u16)];
    let mut pos = 1usize;

    while pos + 1 < raw.len() {
        // Parse `[part_ops..., Add]` without crossing any jump target.
        let part_res: Option<(StrPartKind, usize)> = if raw[pos].op == OpCode::Constant
            && matches!(
                chunk.constants.get(raw[pos].a_u16 as usize),
                Some(Value::Str(_))
            )
            && raw[pos + 1].op == OpCode::Add
        {
            Some((StrPartKind::Lit(raw[pos].a_u16), pos + 2))
        } else if raw[pos].op == OpCode::GetLocal && raw[pos + 1].op == OpCode::Add {
            Some((StrPartKind::Local(raw[pos].a_u8 as u16), pos + 2))
        } else if pos + 3 < raw.len()
            && raw[pos].op == OpCode::GetGlobal
            && raw[pos + 1].op == OpCode::GetLocal
            && raw[pos + 2].op == OpCode::Call
            && raw[pos + 2].a_u8 == 1
            && raw[pos + 3].op == OpCode::Add
        {
            Some((
                StrPartKind::StringGlobalLocal {
                    gidx: raw[pos].a_u16,
                    slot: raw[pos + 1].a_u8 as u16,
                },
                pos + 4,
            ))
        } else if pos + 5 < raw.len()
            && raw[pos].op == OpCode::GetGlobal
            && raw[pos + 1].op == OpCode::GetLocal
            && raw[pos + 2].op == OpCode::Constant
            && raw[pos + 3].op == OpCode::Mod
            && raw[pos + 4].op == OpCode::Call
            && raw[pos + 4].a_u8 == 1
            && raw[pos + 5].op == OpCode::Add
        {
            get_ic(raw[pos + 2].a_u16).map(|div_ic| {
                (
                    StrPartKind::StringGlobalLocalMod {
                        gidx: raw[pos].a_u16,
                        slot: raw[pos + 1].a_u8 as u16,
                        div_ic,
                    },
                    pos + 6,
                )
            })
        } else if pos + 7 < raw.len()
            && raw[pos].op == OpCode::GetGlobal
            && raw[pos + 1].op == OpCode::GetLocal
            && raw[pos + 2].op == OpCode::Constant
            && raw[pos + 3].op == OpCode::Mul
            && raw[pos + 4].op == OpCode::Constant
            && raw[pos + 5].op == OpCode::Mod
            && raw[pos + 6].op == OpCode::Call
            && raw[pos + 6].a_u8 == 1
            && raw[pos + 7].op == OpCode::Add
        {
            match (get_ic(raw[pos + 2].a_u16), get_ic(raw[pos + 4].a_u16)) {
                (Some(mul_ic), Some(div_ic)) => Some((
                    StrPartKind::StringGlobalLocalMulMod {
                        gidx: raw[pos].a_u16,
                        slot: raw[pos + 1].a_u8 as u16,
                        mul_ic,
                        div_ic,
                    },
                    pos + 8,
                )),
                _ => None,
            }
        } else {
            None
        };

        let Some((part, next_pos)) = part_res else {
            break;
        };
        if !no_internal_targets(&raw[pos..], next_pos - pos, targets) {
            break;
        }
        // Also ensure `pos` itself (inside the whole template) is not a target.
        if targets.contains(&raw[pos].off) {
            break;
        }
        parts.push(part);
        pos = next_pos;
    }

    if parts.len() < 3 {
        return None;
    }

    // Consume optional `SetLocal dst; Pop` when untargeted.
    let mut dst_opt = None;
    if pos + 1 < raw.len()
        && !targets.contains(&raw[pos].off)
        && !targets.contains(&raw[pos + 1].off)
        && raw[pos].op == OpCode::SetLocal
        && raw[pos + 1].op == OpCode::Pop
    {
        dst_opt = Some(raw[pos].a_u8 as u16);
        pos += 2;
    }

    Some((StrTemplate { parts }, pos, dst_opt))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::parser;
    use crate::semantic;
    use crate::vm::compiler::{compile_program, compile_program_unoptimized};
    use crate::vm::Vm;

    #[test]
    fn decoded_chunk_preserves_jump_targets_and_fuses_loops() {
        let src = r#"
fn main() {
    let s = 0;
    let i = 0;
    while i < 10 {
        s = s + i;
        i += 1;
    }
    return s;
}
"#;
        let prog = parser::parse_file(src, Arc::from("t.matrix")).unwrap();
        semantic::check_file(&prog, true, "t.matrix").unwrap();
        let (func, _) = compile_program(&prog, "t.matrix", &[]).unwrap();
        let main_fn = func
            .chunk
            .functions
            .iter()
            .find(|f| f.name.as_deref() == Some("main"))
            .expect("main proto");
        let dec = DecodedChunk::compile(&main_fn.chunk).expect("decode succeeds");
        assert!(
            dec.insts.iter().any(|i| matches!(
                i.op,
                DecodedOp::IncCmpJumpLocal
                    | DecodedOp::AddLocalIncCmpJump
                    | DecodedOp::BinOpLocal2Set
            )),
            "expected loop superinstructions in {:?}",
            dec.insts.iter().map(|i| i.op).collect::<Vec<_>>()
        );
        for inst in &dec.insts {
            if matches!(
                inst.op,
                DecodedOp::IncCmpJumpLocal
                    | DecodedOp::AddLocalIncCmpJump
                    | DecodedOp::CmpJumpLocal2
                    | DecodedOp::CmpJumpLocalConst
                    | DecodedOp::MulCmpJumpLocal3
                    | DecodedOp::ModEqZeroJump
                    | DecodedOp::Jump
                    | DecodedOp::JumpIfFalse
                    | DecodedOp::JumpIfTrue
                    | DecodedOp::Loop
            ) {
                assert!((inst.d as usize) < dec.insts.len());
            }
        }
    }

    #[test]
    fn decoded_vm_matches_no_opt_on_overflow_div0_and_aliasing() {
        let src = r#"
fn is_prime(n) {
    if n < 2 { return false; }
    let d = 2;
    while d * d <= n {
        if n % d == 0 { return false; }
        d += 1;
    }
    return true;
}

fn dot_self(a) {
    let s = 0;
    let j = 0;
    let n = a.len();
    while j < n {
        s = s + a[j] * a[j];
        j += 1;
    }
    return s;
}

fn main() {
    let primes = 0;
    let k = 2;
    while k < 30 {
        if is_prime(k) { primes += 1; }
        k += 1;
    }
    let xs = [1, 2, 3, 4];
    let ds = dot_self(xs);
    let errs = 0;
    try {
        let x = 9223372036854775807;
        let y = x + 1;
        println(y);
    } catch (e) {
        errs += 1;
    }
    try {
        let a = 10;
        let b = 0;
        println(a / b);
    } catch (e) {
        errs += 1;
    }
    try {
        let arr = [1, 2];
        let z = 0;
        let idx = 5;
        z = z + arr[idx] * arr[idx];
        println(z);
    } catch (e) {
        errs += 1;
    }
    println(primes, ds, errs);
    return primes + ds + errs;
}
"#;
        let prog = parser::parse_file(src, Arc::from("parity.matrix")).unwrap();
        semantic::check_file(&prog, true, "parity.matrix").unwrap();
        let (opt_f, _) = compile_program(&prog, "parity.matrix", &[]).unwrap();
        let (raw_f, _) = compile_program_unoptimized(&prog, "parity.matrix", &[]).unwrap();
        let mut vm_opt = Vm::new(Arc::from("parity.matrix"), Vec::new());
        let mut vm_noopt = Vm::new(Arc::from("parity.matrix"), Vec::new());
        vm_noopt.set_opt_enabled(false);
        let r_opt = vm_opt.run_compiled(Arc::new(opt_f)).unwrap();
        let r_noopt = vm_noopt.run_compiled(Arc::new(raw_f)).unwrap();
        assert_eq!(r_opt, r_noopt);
        assert_eq!(r_opt, 10 + 30 + 3);
    }

    #[test]
    fn pure_leaf_classification_and_vm_edge_parity() {
        let src = r#"
fn is_prime_pure(n: int) -> bool {
    if n < 2 { return false; }
    let d = 2;
    while d * d <= n {
        if n % d == 0 { return false; }
        d += 1;
    }
    return true;
}

fn noisy_helper(x: int) -> int {
    if is_prime_pure(x) { return 1; }
    return 0;
}

fn check_div_zero(x: int) -> int {
    return 10 / x;
}

fn main() {
    let acc = 0;
    let i = -3;
    while i < 40 {
        if is_prime_pure(i) { acc += i; }
        i += 1;
    }
    let errs = 0;
    try {
        println(check_div_zero(0));
    } catch (e) {
        errs += 1;
    }
    return acc + noisy_helper(7) * 100 + errs;
}
"#;
        let prog = parser::parse_file(src, Arc::from("leaf.matrix")).unwrap();
        semantic::check_file(&prog, true, "leaf.matrix").unwrap();
        let (opt_f, _) = compile_program(&prog, "leaf.matrix", &[]).unwrap();
        let (raw_f, _) = compile_program_unoptimized(&prog, "leaf.matrix", &[]).unwrap();

        let pure_fn = opt_f
            .chunk
            .functions
            .iter()
            .find(|f| f.name.as_deref() == Some("is_prime_pure"))
            .unwrap();
        let div_fn = opt_f
            .chunk
            .functions
            .iter()
            .find(|f| f.name.as_deref() == Some("check_div_zero"))
            .unwrap();
        let noisy_fn = opt_f
            .chunk
            .functions
            .iter()
            .find(|f| f.name.as_deref() == Some("noisy_helper"))
            .unwrap();
        assert!(DecodedChunk::compile(&pure_fn.chunk).unwrap().is_pure_leaf);
        assert!(DecodedChunk::compile(&div_fn.chunk).unwrap().is_pure_leaf);
        assert!(!DecodedChunk::compile(&noisy_fn.chunk).unwrap().is_pure_leaf);

        let mut vm_opt = Vm::new(Arc::from("leaf.matrix"), Vec::new());
        let mut vm_noopt = Vm::new(Arc::from("leaf.matrix"), Vec::new());
        vm_noopt.set_opt_enabled(false);
        let r_opt = vm_opt.run_compiled(Arc::new(opt_f)).unwrap();
        let r_noopt = vm_noopt.run_compiled(Arc::new(raw_f)).unwrap();
        assert_eq!(r_opt, r_noopt);
        assert_eq!(r_opt, 197 + 100 + 1);
    }

    #[test]
    fn field_pic_and_feedback_vector_counters() {
        let pic = FieldPic::new();
        assert_eq!(pic.lookup(10), None);
        pic.record(10, 0);
        pic.record(20, 3);
        pic.record(30, 1);
        pic.record(40, 2);
        // Duplicate and 5th-class (megamorphic) inserts must not corrupt slots 0..4.
        pic.record(20, 99);
        pic.record(50, 7);
        assert_eq!(pic.lookup(10), Some(0));
        assert_eq!(pic.lookup(20), Some(3));
        assert_eq!(pic.lookup(30), Some(1));
        assert_eq!(pic.lookup(40), Some(2));
        assert_eq!(pic.lookup(50), None);

        let fb = FeedbackVector::new(1, 2, 1);
        assert_eq!(fb.calls(), 0);
        assert_eq!(fb.backedges(), 0);
        assert_eq!(fb.bump_call(), 1);
        assert_eq!(fb.bump_backedge(), 1);
        fb.call_count.store(u32::MAX, Ordering::Relaxed);
        assert_eq!(fb.bump_call(), u32::MAX);
        fb.loop_backedges.store(u32::MAX, Ordering::Relaxed);
        assert_eq!(fb.bump_backedge(), u32::MAX);
        fb.record_type(0, FB_TYPE_INT);
        fb.record_type(0, FB_TYPE_STR);
        assert_eq!(fb.type_mask(0), FB_TYPE_INT | FB_TYPE_STR);
        assert_eq!(fb.type_mask(1), 0);
    }

    #[test]
    fn phase2_polymorphic_methods_closures_equality_parity_and_feedback() {
        let src = r#"
class A {
    public let v;
    fn new(x) { self.v = x; }
    public fn step(self, d) { self.v = self.v + d; return self.v; }
}
class B {
    public let pad;
    public let v;
    fn new(x) { self.pad = 0; self.v = x; }
    public fn step(self, d) { self.v = self.v + d * 2; return self.v; }
}
class C {
    public let a;
    public let b;
    public let v;
    fn new(x) { self.a = 0; self.b = 0; self.v = x; }
    public fn step(self, d) { self.v = self.v + d * 3; return self.v; }
}
class D {
    public let v;
    fn new(x) { self.v = x; }
    public fn step(self, d) { self.v = self.v + d * 4; return self.v; }
}
class E {
    public let v;
    fn new(x) { self.v = x; }
    public fn step(self, d) { self.v = self.v + d * 5; return self.v; }
}

fn call_poly(objs) {
    let total = 0;
    let i = 0;
    while i < objs.len() {
        let o = objs[i];
        total = total + o.step(2) + o.v;
        i += 1;
    }
    return total;
}

fn main() {
    let objs = [new A(1), new B(1), new C(1), new D(1), new E(1)];
    let s1 = call_poly(objs);
    let s2 = call_poly(objs);
    let hits = 0;
    let i = 0;
    while i < 50 {
        if string(i) == "42" { hits += 1; }
        let f = fn(x) { return x + i; };
        if f(1) == i + 1 { hits += 1; }
        i += 1;
    }
    let k = 10;
    let esc = fn(x) { k = k + x; return k; };
    let e1 = esc(5);
    let e2 = esc(7);
    return s1 + s2 + hits + e1 + e2;
}
"#;
        let prog = parser::parse_file(src, Arc::from("p2_parity.matrix")).unwrap();
        semantic::check_file(&prog, true, "p2_parity.matrix").unwrap();

        let tree_res = crate::interpreter::Interp::new(Arc::from("p2_parity.matrix"), Vec::new())
            .run_program(&prog)
            .unwrap();
        let (opt_f, _) = compile_program(&prog, "p2_parity.matrix", &[]).unwrap();
        let (raw_f, _) = compile_program_unoptimized(&prog, "p2_parity.matrix", &[]).unwrap();
        let opt_arc = Arc::new(opt_f);

        let mut vm_opt = Vm::new(Arc::from("p2_parity.matrix"), Vec::new());
        let mut vm_noopt = Vm::new(Arc::from("p2_parity.matrix"), Vec::new());
        vm_noopt.set_opt_enabled(false);
        let r_opt = vm_opt.run_compiled(opt_arc.clone()).unwrap();
        let r_noopt = vm_noopt.run_compiled(Arc::new(raw_f)).unwrap();
        assert_eq!(r_opt, r_noopt);
        assert_eq!(r_opt, tree_res);

        // Verify hotness counters, field PICs, and type feedback were recorded on `call_poly`.
        let poly_fn = opt_arc
            .chunk
            .functions
            .iter()
            .find(|f| f.name.as_deref() == Some("call_poly"))
            .unwrap();
        let dec = poly_fn.chunk.decoded.get().unwrap().as_ref().unwrap();
        assert!(dec.feedback.calls() >= 2, "expected call_poly calls >= 2");
        assert!(
            dec.feedback.backedges() >= 10,
            "expected call_poly backedges >= 10, got {}",
            dec.feedback.backedges()
        );
        assert!(
            !dec.feedback.field_pics.is_empty(),
            "expected field PICs in call_poly"
        );
        let saw_int = (0..dec.feedback.type_feedback.len())
            .any(|i| (dec.feedback.type_mask(i as u16) & FB_TYPE_INT) != 0);
        assert!(saw_int, "expected FB_TYPE_INT feedback in call_poly");
    }
}
