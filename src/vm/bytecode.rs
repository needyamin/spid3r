//! Bytecode for the Spid3r virtual machine.
//!
//! A `Chunk` is one compiled function body (or the top-level script). Each
//! `Chunk` owns its constant pool, a pool of nested compiled functions, and a
//! pool of class prototypes. Instruction operands are little-endian and sit
//! immediately after the one-byte opcode. `OpTry` carries two *relative*
//! `i16` offsets (to the catch block and to the finally block) so it can be
//! patched before the targets exist.

use std::sync::Arc;

use crate::ast::Vis;
use crate::diagnostics::{err, Phase, Span, SpidResult};
use crate::value::{Value, VmFunc};

/// One compiled function or script body.
#[derive(Clone, Debug)]
pub struct Chunk {
    pub code: Vec<u8>,
    pub constants: Vec<Value>,
    /// Nested function prototypes. Stored as `Arc` so creating a closure at
    /// run time is a cheap `Arc` clone instead of a deep copy of the whole
    /// bytecode (code, constants, and per-instruction spans).
    pub functions: Vec<std::sync::Arc<VmFuncProto>>,
    pub classes: Vec<VmClassProto>,
    /// `inst_offsets[i]` is the byte offset where instruction `i` starts;
    /// `inst_spans[i]` is its source span. Used to attribute runtime errors.
    pub inst_offsets: Vec<usize>,
    pub inst_spans: Vec<Span>,
    /// Span to use for the next emitted opcode.
    pub pending_span: Span,
    /// Modules embedded by the compiler so `exec` needs no source. Keyed by the
    /// import literal; flattened transitively so every dependency is present.
    pub modules: Vec<EmbeddedModule>,
    /// Lazy pre-decoded fixed-width instruction stream (`src/vm/decode.rs`).
    /// Never serialized; populated on first uninstrumented execution.
    pub decoded: std::sync::OnceLock<Option<Arc<super::decode::DecodedChunk>>>,
}

/// One local binding's lifetime, for the debugger.
///
/// `slot` indexes the frame's slot array; `from`/`to` are bytecode offsets
/// (half-open) during which the name is live. Deliberately **not** serialized:
/// a `.matrixc` artifact carries no source, so `spid3r debug` compiles from
/// source and only that path needs (or gets) these names.
#[derive(Clone, Debug)]
pub struct DebugLocal {
    pub name: String,
    pub slot: u8,
    pub from: usize,
    pub to: usize,
}

/// A compiled function as stored in a `Chunk`'s function pool.
#[derive(Clone, Debug)]
pub struct VmFuncProto {
    pub name: Option<String>,
    pub arity: usize,
    /// Smallest accepted argument count (trailing constant defaults).
    pub min_arity: usize,
    /// Baked constant defaults for the trailing `defaults.len()` parameters.
    pub defaults: Vec<Value>,
    pub is_async: bool,
    pub upvalues: Vec<u8>,
    /// How many upvalue cells this function allocates for its own captured locals.
    pub own_upvalues: u8,
    /// Shared: cloning a prototype (closure creation) is an `Arc` bump.
    pub chunk: std::sync::Arc<Chunk>,
    /// Debugger-only: local names and their live ranges. Empty after a
    /// `.matrixc` round trip.
    pub debug_locals: Vec<DebugLocal>,
}

/// A class as stored in a `Chunk`'s class pool. The runtime `VmClass` is built
/// from this when the `OpClass` executes, resolving the parent by name and
/// lifting method prototypes into `VmFunc` values.
#[derive(Clone, Debug)]
pub struct VmClassProto {
    pub name: String,
    pub parent: Option<String>,
    pub fields: Vec<(String, Vis)>,
    /// (method name, visibility, function-pool index, is_constructor)
    pub methods: Vec<(String, Vis, u16, bool)>,
}

/// Magic number at the start of every `.matrixc` file.
pub const FORMAT_MAGIC: &[u8; 6] = b"SPID3R";
/// On-disk bytecode format version. Bump when the layout changes incompatibly.
pub const FORMAT_VERSION: u16 = 2;
/// The checksummed container format (what `spid3r compile` writes): the same
/// magic, version 3, then a length-prefixed payload (a complete plain v1/v2
/// stream) followed by the SHA-256 of that payload. An integrity check, NOT an
/// authenticity control: it detects bit rot, corruption and lazy tampering,
/// but anyone can recompute the checksum, so a malicious distributor can ship
/// a modified file with a valid one. Signing the bytecode (Ed25519 over the
/// payload, `crate::pkg::ed25519`) is the future direction if distributed
/// bytecode ever needs authenticity.
pub const FORMAT_VERSION_CHECKSUM: u16 = 3;
// Format versions this reader accepts: v1 predates parameter defaults (a v1
// prototype has min_arity == arity and no defaults); v2 adds them. See
// docs/BYTECODE_STABILITY.md — the reader keeps accepting every version it
// knows, and rejects anything newer with a clean diagnostic.

/// A module compiled and embedded into a `.matrixc` file so that `exec` can run
/// the program without re-reading any `.matrix` source. `key` is the import
/// literal used to reference the module (`import "key"`); `public` is the set of
/// exported top-level names; `func` is the module's compiled script function.
#[derive(Clone)]
pub struct EmbeddedModule {
    pub key: String,
    pub public: Vec<String>,
    pub func: Arc<VmFunc>,
    /// Runtime-only flag (never serialized): `true` for precompiled `SP3B`
    /// stdlib modules so `vm::opt::optimize_script` skips re-optimizing them.
    pub preoptimized: bool,
}

impl std::fmt::Debug for EmbeddedModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddedModule")
            .field("key", &self.key)
            .field("public", &self.public)
            .field("func", &"<VmFunc>")
            .finish()
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpCode {
    Constant = 0,
    Null = 1,
    True = 2,
    False = 3,
    None = 4,
    Pop = 5,
    GetLocal = 6,
    SetLocal = 7,
    GetGlobal = 8,
    SetGlobal = 9,
    DefineGlobal = 10,
    GetUpvalue = 11,
    SetUpvalue = 12,
    Closure = 13,
    Add = 14,
    Sub = 15,
    Mul = 16,
    Div = 17,
    Mod = 18,
    Neg = 19,
    Not = 20,
    Equal = 21,
    NotEqual = 22,
    Less = 23,
    LessEq = 24,
    Greater = 25,
    GreaterEq = 26,
    Jump = 27,
    JumpIfFalse = 28,
    JumpIfTrue = 29,
    Loop = 30,
    Call = 31,
    Invoke = 32,
    IndexGet = 33,
    IndexSet = 34,
    FieldGet = 35,
    FieldSet = 36,
    Construct = 37,
    Return = 38,
    Try = 39,
    EndTry = 40,
    Throw = 41,
    Await = 42,
    Spawn = 43,
    Import = 44,
    Class = 45,
    /// Pop the top value and push `Bool(truthy(top))` (logical `&&`/`||`).
    Truthy = 46,
    /// Pop a collection/iterable and push a `tuple` of its materialized items
    /// (used by the `for-in` desugaring).
    ForEachInit = 47,
    /// Pop a value and push its length as an `int` (mirrors `len()`).
    Len = 48,
    /// Mark the top of the handler stack as being inside its `finally` block,
    /// so a throw from `finally` re-raises instead of re-running it.
    EnterFinally = 49,
    /// Duplicate the top stack value (`a` -> `a a`). Used by compound
    /// assignment to field/index targets so the object reference survives the
    /// `FieldGet`/`IndexGet` that would otherwise consume it.
    Dup = 50,
    /// Duplicate the top two stack values (`a b` -> `a b a b`). Same purpose
    /// for compound assignment on index targets (`obj[idx] += v`).
    Dup2 = 51,
    /// Bind a captured local to its cell at closure-creation time:
    /// operands are `(local_slot, own_upvalue_index)`. Copies the local's
    /// current stack value into the frame's own upvalue cell AND registers
    /// `captured[slot] = cell`, so every later `GetLocal`/`SetLocal` of that
    /// slot reads/writes the same cell the capturing closure shares. Without
    /// this, code emitted before the capture (e.g. a loop condition compiled
    /// with `GetLocal`) reads a stale slot forever while the body writes the
    /// cell - the two storage locations diverge.
    CaptureSync = 52,
    /// Release the captured-slot routing for one local (`slot` u8 operand):
    /// removes `slot` from the frame's `captured` map so the raw stack slot is
    /// the storage again. Emitted when a scope containing a captured local
    /// exits, and at the top of each `for x in …` iteration so every iteration
    /// re-captures a fresh cell (matching the tree interpreter's fresh
    /// binding per iteration). No-op when the slot is not currently captured.
    Uncapture = 53,
    ImportAs = 54,
    /// Define a global as a **constant** (operand: name index). Like
    /// `DefineGlobal`, but the name is recorded as immutable for the rest of
    /// the run, so a rebind is rejected and an importing module sees the
    /// export as a `public const`.
    DefineConst = 55,
    /// Call the **parent class's constructor** on the current instance
    /// (operands: parent class name constant index `u16`, argument count
    /// `u8`). The receiver is the executing frame's `self` (slot 0).
    SuperCtor = 56,
    /// Call the **parent class's method** on the current instance (operands:
    /// parent class name constant index `u16`, method name constant index
    /// `u16`, argument count `u8`). The receiver is the executing frame's
    /// `self` (slot 0).
    SuperMethod = 57,
    /// The null-safe field read `obj?.field` (F-4; operand: name index `u16`).
    /// Like `FieldGet`, except a null receiver and a missing map key push
    /// `null` instead of failing; instance/other failures match `FieldGet`.
    /// Additive opcode (docs/BYTECODE_STABILITY.md): no format-version bump.
    FieldGetSoft = 58,
    /// Rotate the top `n` stack values (operand: depth `u8`) so the value `n`
    /// positions down becomes the new top: `a b c d` with n=4 → `b c d a`.
    /// Emitted by assignment lowering so the RHS is *evaluated* before the
    /// target's object/index expressions (matching the tree interpreter) while
    /// `IndexSet`/`FieldSet` still receive `[.. target, value]` in their usual
    /// order. n < 2 or n deeper than the stack fails cleanly at run time.
    /// Additive opcode (docs/BYTECODE_STABILITY.md): no format-version bump.
    Rotate = 59,
    /// In-place compound assignment operators (`+=`, `-=`, `*=`, `/=`, `%=`):
    /// try `__iadd__`/`__isub__`/`__imul__`/`__idiv__`/`__imod__` on instances
    /// and maps before falling back to regular binary operator dispatch (`LB-32`).
    /// Additive opcodes: no format-version bump.
    IAdd = 60,
    ISub = 61,
    IMul = 62,
    IDiv = 63,
    IMod = 64,
}

impl OpCode {
    /// The mnemonic used by the disassembler and the `--prof` report.
    pub fn name(self) -> &'static str {
        match self {
            OpCode::Constant => "constant",
            OpCode::Null => "null",
            OpCode::True => "true",
            OpCode::False => "false",
            OpCode::None => "none",
            OpCode::Pop => "pop",
            OpCode::GetLocal => "get_local",
            OpCode::SetLocal => "set_local",
            OpCode::GetGlobal => "get_global",
            OpCode::SetGlobal => "set_global",
            OpCode::DefineGlobal => "define_global",
            OpCode::GetUpvalue => "get_upvalue",
            OpCode::SetUpvalue => "set_upvalue",
            OpCode::Closure => "closure",
            OpCode::Add => "add",
            OpCode::Sub => "sub",
            OpCode::Mul => "mul",
            OpCode::Div => "div",
            OpCode::Mod => "mod",
            OpCode::Neg => "neg",
            OpCode::Not => "not",
            OpCode::Equal => "equal",
            OpCode::NotEqual => "not_equal",
            OpCode::Less => "less",
            OpCode::LessEq => "less_eq",
            OpCode::Greater => "greater",
            OpCode::GreaterEq => "greater_eq",
            OpCode::Jump => "jump",
            OpCode::JumpIfFalse => "jump_if_false",
            OpCode::JumpIfTrue => "jump_if_true",
            OpCode::Loop => "loop",
            OpCode::Call => "call",
            OpCode::Invoke => "invoke",
            OpCode::IndexGet => "index_get",
            OpCode::IndexSet => "index_set",
            OpCode::FieldGet => "field_get",
            OpCode::FieldSet => "field_set",
            OpCode::FieldGetSoft => "field_get_soft",
            OpCode::Rotate => "rotate",
            OpCode::IAdd => "iadd",
            OpCode::ISub => "isub",
            OpCode::IMul => "imul",
            OpCode::IDiv => "idiv",
            OpCode::IMod => "imod",
            OpCode::Construct => "construct",
            OpCode::Return => "return",
            OpCode::Try => "try",
            OpCode::EndTry => "end_try",
            OpCode::Throw => "throw",
            OpCode::Await => "await",
            OpCode::Spawn => "spawn",
            OpCode::Import => "import",
            OpCode::Class => "class",
            OpCode::Truthy => "truthy",
            OpCode::ForEachInit => "for_each_init",
            OpCode::Len => "len",
            OpCode::EnterFinally => "enter_finally",
            OpCode::Dup => "dup",
            OpCode::Dup2 => "dup2",
            OpCode::CaptureSync => "capture_sync",
            OpCode::Uncapture => "uncapture",
            OpCode::ImportAs => "import_as",
            OpCode::DefineConst => "define_const",
            OpCode::SuperCtor => "super_ctor",
            OpCode::SuperMethod => "super_method",
        }
    }

    /// Safe decode of a raw byte into an `OpCode`.
    ///
    /// Returns `None` for any byte that is not a valid opcode, so callers can
    /// raise a clean "invalid opcode" error instead of invoking the undefined
    /// behaviour that an unchecked `mem::transmute` would produce on an invalid
    /// tag. The match mirrors the `#[repr(u8)]` discriminants in the enum.
    pub fn from_u8(b: u8) -> Option<OpCode> {
        match b {
            0 => Some(OpCode::Constant),
            1 => Some(OpCode::Null),
            2 => Some(OpCode::True),
            3 => Some(OpCode::False),
            4 => Some(OpCode::None),
            5 => Some(OpCode::Pop),
            6 => Some(OpCode::GetLocal),
            7 => Some(OpCode::SetLocal),
            8 => Some(OpCode::GetGlobal),
            9 => Some(OpCode::SetGlobal),
            10 => Some(OpCode::DefineGlobal),
            11 => Some(OpCode::GetUpvalue),
            12 => Some(OpCode::SetUpvalue),
            13 => Some(OpCode::Closure),
            14 => Some(OpCode::Add),
            15 => Some(OpCode::Sub),
            16 => Some(OpCode::Mul),
            17 => Some(OpCode::Div),
            18 => Some(OpCode::Mod),
            19 => Some(OpCode::Neg),
            20 => Some(OpCode::Not),
            21 => Some(OpCode::Equal),
            22 => Some(OpCode::NotEqual),
            23 => Some(OpCode::Less),
            24 => Some(OpCode::LessEq),
            25 => Some(OpCode::Greater),
            26 => Some(OpCode::GreaterEq),
            27 => Some(OpCode::Jump),
            28 => Some(OpCode::JumpIfFalse),
            29 => Some(OpCode::JumpIfTrue),
            30 => Some(OpCode::Loop),
            31 => Some(OpCode::Call),
            32 => Some(OpCode::Invoke),
            33 => Some(OpCode::IndexGet),
            34 => Some(OpCode::IndexSet),
            35 => Some(OpCode::FieldGet),
            36 => Some(OpCode::FieldSet),
            37 => Some(OpCode::Construct),
            38 => Some(OpCode::Return),
            39 => Some(OpCode::Try),
            40 => Some(OpCode::EndTry),
            41 => Some(OpCode::Throw),
            42 => Some(OpCode::Await),
            43 => Some(OpCode::Spawn),
            44 => Some(OpCode::Import),
            45 => Some(OpCode::Class),
            46 => Some(OpCode::Truthy),
            47 => Some(OpCode::ForEachInit),
            48 => Some(OpCode::Len),
            49 => Some(OpCode::EnterFinally),
            50 => Some(OpCode::Dup),
            51 => Some(OpCode::Dup2),
            52 => Some(OpCode::CaptureSync),
            53 => Some(OpCode::Uncapture),
            54 => Some(OpCode::ImportAs),
            55 => Some(OpCode::DefineConst),
            56 => Some(OpCode::SuperCtor),
            57 => Some(OpCode::SuperMethod),
            58 => Some(OpCode::FieldGetSoft),
            59 => Some(OpCode::Rotate),
            60 => Some(OpCode::IAdd),
            61 => Some(OpCode::ISub),
            62 => Some(OpCode::IMul),
            63 => Some(OpCode::IDiv),
            64 => Some(OpCode::IMod),
            _ => None,
        }
    }
}

impl Default for Chunk {
    fn default() -> Self {
        Self::new()
    }
}

impl Chunk {
    pub fn new() -> Self {
        Chunk {
            code: Vec::new(),
            constants: Vec::new(),
            functions: Vec::new(),
            classes: Vec::new(),
            inst_offsets: Vec::new(),
            inst_spans: Vec::new(),
            pending_span: Span::new(Arc::from("<spid3r>"), 0, 0, 0),
            modules: Vec::new(),
            decoded: std::sync::OnceLock::new(),
        }
    }

    pub fn set_span(&mut self, span: Span) {
        self.pending_span = span;
    }

    fn emit_opcode(&mut self, op: OpCode) {
        let off = self.code.len();
        self.inst_offsets.push(off);
        self.inst_spans.push(self.pending_span.clone());
        self.code.push(op as u8);
    }

    pub fn emit(&mut self, op: OpCode) {
        self.emit_opcode(op);
    }

    pub fn emit_u8(&mut self, op: OpCode, v: u8) {
        self.emit_opcode(op);
        self.code.push(v);
    }

    pub fn emit_u16(&mut self, op: OpCode, v: u16) {
        self.emit_opcode(op);
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    /// Emit one opcode followed by a `u16` operand and a `u8` operand. Used by
    /// `Construct` and `Invoke` (name/field constant index plus argument count).
    pub fn emit_u16_u8(&mut self, op: OpCode, a: u16, b: u8) {
        self.emit_opcode(op);
        self.code.extend_from_slice(&a.to_le_bytes());
        self.code.push(b);
    }

    /// Emit one opcode followed by two `u16` operands (e.g. `ImportAs`).
    pub fn emit_u16_u16(&mut self, op: OpCode, a: u16, b: u16) {
        self.emit_opcode(op);
        self.code.extend_from_slice(&a.to_le_bytes());
        self.code.extend_from_slice(&b.to_le_bytes());
    }

    /// Emit one opcode followed by two `u16` operands and one `u8` operand
    /// (used by `SuperMethod`).
    pub fn emit_u16_u16_u8(&mut self, op: OpCode, a: u16, b: u16, c: u8) {
        self.emit_opcode(op);
        self.code.extend_from_slice(&a.to_le_bytes());
        self.code.extend_from_slice(&b.to_le_bytes());
        self.code.push(c);
    }

    /// Emit one opcode followed by two `u8` operands (e.g. `CaptureSync`).
    pub fn emit_u8_u8(&mut self, op: OpCode, a: u8, b: u8) {
        self.emit_opcode(op);
        self.code.push(a);
        self.code.push(b);
    }

    pub fn emit_i16(&mut self, op: OpCode, v: i16) {
        self.emit_opcode(op);
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    pub fn emit_const(&mut self, v: Value) -> u16 {
        // Reuse identical constants so equality/identity stays stable.
        if let Some(i) = self.constants.iter().position(|c| const_eq(c, &v)) {
            return i as u16;
        }
        let idx = self.constants.len() as u16;
        self.constants.push(v);
        idx
    }

    pub fn emit_str_const(&mut self, s: &str) -> u16 {
        self.emit_const(Value::Str(s.into()))
    }

    pub fn add_function(&mut self, f: VmFuncProto) -> u16 {
        let idx = self.functions.len() as u16;
        self.functions.push(std::sync::Arc::new(f));
        idx
    }

    pub fn add_class(&mut self, c: VmClassProto) -> u16 {
        let idx = self.classes.len() as u16;
        self.classes.push(c);
        idx
    }

    /// Byte offset just past the last emitted byte; used as a patch target.
    pub fn here(&self) -> usize {
        self.code.len()
    }

    /// Patch a 2-byte little-endian operand at `pos` (the position of the first
    /// operand byte) with `val`.
    pub fn patch_u16(&mut self, pos: usize, val: u16) {
        let bytes = val.to_le_bytes();
        self.code[pos] = bytes[0];
        self.code[pos + 1] = bytes[1];
    }

    pub fn patch_i16(&mut self, pos: usize, val: i16) {
        let bytes = val.to_le_bytes();
        self.code[pos] = bytes[0];
        self.code[pos + 1] = bytes[1];
    }

    /// `OpTry`: `has_catch` flags whether a `catch` block exists; `catch_slot`
    /// is the local slot that receives the thrown value; `catch_off` and
    /// `finally_off` are relative `i16` offsets (from the byte after the
    /// operands) to the catch block and the finally block. When there is no
    /// catch, `catch_off == finally_off`.
    pub fn emit_try(&mut self, has_catch: bool, catch_slot: u8, catch_off: i16, finally_off: i16) {
        self.emit_opcode(OpCode::Try);
        self.code.push(has_catch as u8);
        self.code.push(catch_slot);
        self.code.extend_from_slice(&catch_off.to_le_bytes());
        self.code.extend_from_slice(&finally_off.to_le_bytes());
    }

    /// Span for the instruction containing byte offset `ip`.
    ///
    /// Defensive by construction: `inst_spans` is indexed through `get` and
    /// falls back to `pending_span`. A crafted `.matrixc` can carry an
    /// `inst_offsets` table longer than `inst_spans` (the deserializer reads the
    /// two counts independently), and the old blind `inst_spans[lo - 1]` index
    /// panicked the host on exactly that file (audit A-8).
    pub fn span_at(&self, ip: usize) -> Span {
        // `inst_offsets` is sorted; find the greatest start <= ip.
        let mut lo = 0usize;
        let mut hi = self.inst_offsets.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.inst_offsets[mid] <= ip {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == 0 {
            return self.pending_span.clone();
        }
        self.inst_spans
            .get(lo - 1)
            .cloned()
            .unwrap_or_else(|| self.pending_span.clone())
    }
}

fn const_eq(a: &Value, b: &Value) -> bool {
    use Value::*;
    match (a, b) {
        (Int(x), Int(y)) => x == y,
        (Float(x), Float(y)) => x == y,
        (Bool(x), Bool(y)) => x == y,
        (Str(x), Str(y)) => x == y,
        (Null, Null) => true,
        (Option(None), Option(None)) => true,
        _ => false,
    }
}

// ------------------------------------------------------------------- decode

/// Read one opcode starting at `ip`; returns the opcode and the offset of the
/// first operand byte.
pub fn read_op(code: &[u8], ip: usize) -> (OpCode, usize) {
    let byte = code[ip];
    match OpCode::from_u8(byte) {
        Some(op) => (op, ip + 1),
        // Malformed chunks shouldn't reach disassembly, but never invoke
        // undefined behaviour on a bad tag; treat as a no-op for best effort.
        None => (OpCode::Pop, ip + 1),
    }
}

pub fn read_u8(code: &[u8], ip: usize) -> (u8, usize) {
    (code[ip], ip + 1)
}

pub fn read_u16(code: &[u8], ip: usize) -> (u16, usize) {
    let v = u16::from_le_bytes([code[ip], code[ip + 1]]);
    (v, ip + 2)
}

pub fn read_i16(code: &[u8], ip: usize) -> (i16, usize) {
    let v = i16::from_le_bytes([code[ip], code[ip + 1]]);
    (v, ip + 2)
}

fn safe_read_u8(code: &[u8], ip: usize) -> Option<(u8, usize)> {
    code.get(ip).copied().map(|v| (v, ip + 1))
}

fn safe_read_u16(code: &[u8], ip: usize) -> Option<(u16, usize)> {
    let lo = *code.get(ip)?;
    let hi = *code.get(ip + 1)?;
    Some((u16::from_le_bytes([lo, hi]), ip + 2))
}

fn safe_read_i16(code: &[u8], ip: usize) -> Option<(i16, usize)> {
    let lo = *code.get(ip)?;
    let hi = *code.get(ip + 1)?;
    Some((i16::from_le_bytes([lo, hi]), ip + 2))
}

// ----------------------------------------------------------------- disasm

/// Human-readable disassembly, used by `compile --dump` and debugging.
/// Recurses into nested function and class prototypes.
pub fn disassemble(chunk: &Chunk, name: &str) -> String {
    let mut out = String::new();
    disassemble_into(chunk, name, &mut out, 0);
    out
}

fn disassemble_into(chunk: &Chunk, name: &str, out: &mut String, depth: usize) {
    let indent = "  ".repeat(depth);
    out.push_str(&format!(
        "{}== {} ({} bytes) ==\n",
        indent,
        name,
        chunk.code.len()
    ));
    let mut ip = 0usize;
    while ip < chunk.code.len() {
        let start = ip;
        let (op, mut o) = read_op(&chunk.code, ip);
        out.push_str(&format!("{}  {:04}: ", indent, start));
        let mut trunc = false;
        match op {
            OpCode::Constant => {
                if let Some((c, no)) = safe_read_u16(&chunk.code, o) {
                    o = no;
                    let rendered = match chunk.constants.get(c as usize) {
                        Some(v) => display_const(v),
                        None => format!("<oob #{}>", c),
                    };
                    out.push_str(&format!("CONSTANT {} ({})", c, rendered));
                } else {
                    trunc = true;
                }
            }
            OpCode::GetLocal | OpCode::SetLocal | OpCode::GetUpvalue | OpCode::SetUpvalue => {
                if let Some((s, no)) = safe_read_u8(&chunk.code, o) {
                    o = no;
                    out.push_str(&format!("{:?} slot {}", op, s));
                } else {
                    trunc = true;
                }
            }
            OpCode::CaptureSync => {
                if let Some((s, no)) = safe_read_u8(&chunk.code, o) {
                    if let Some((u, no2)) = safe_read_u8(&chunk.code, no) {
                        o = no2;
                        out.push_str(&format!("{:?} slot {} cell {}", op, s, u));
                    } else {
                        trunc = true;
                    }
                } else {
                    trunc = true;
                }
            }
            OpCode::Uncapture => {
                if let Some((s, no)) = safe_read_u8(&chunk.code, o) {
                    o = no;
                    out.push_str(&format!("{:?} slot {}", op, s));
                } else {
                    trunc = true;
                }
            }
            OpCode::Rotate => {
                if let Some((n, no)) = safe_read_u8(&chunk.code, o) {
                    o = no;
                    out.push_str(&format!("{:?} depth {}", op, n));
                } else {
                    trunc = true;
                }
            }
            OpCode::GetGlobal
            | OpCode::SetGlobal
            | OpCode::DefineGlobal
            | OpCode::Closure
            | OpCode::FieldGet
            | OpCode::FieldSet
            | OpCode::FieldGetSoft
            | OpCode::Import
            | OpCode::DefineConst
            | OpCode::Class => {
                if let Some((c, no)) = safe_read_u16(&chunk.code, o) {
                    o = no;
                    out.push_str(&format!("{:?} {}", op, c));
                } else {
                    trunc = true;
                }
            }
            OpCode::ImportAs => {
                if let Some((c1, no)) = safe_read_u16(&chunk.code, o) {
                    if let Some((c2, no2)) = safe_read_u16(&chunk.code, no) {
                        o = no2;
                        out.push_str(&format!("{:?} {} alias {}", op, c1, c2));
                    } else {
                        trunc = true;
                    }
                } else {
                    trunc = true;
                }
            }
            OpCode::SuperCtor => {
                if let Some((c, no)) = safe_read_u16(&chunk.code, o) {
                    if let Some((a, no2)) = safe_read_u8(&chunk.code, no) {
                        o = no2;
                        out.push_str(&format!("{:?} {} argc {}", op, c, a));
                    } else {
                        trunc = true;
                    }
                } else {
                    trunc = true;
                }
            }
            OpCode::SuperMethod => {
                if let Some((c1, no)) = safe_read_u16(&chunk.code, o) {
                    if let Some((c2, no2)) = safe_read_u16(&chunk.code, no) {
                        if let Some((a, no3)) = safe_read_u8(&chunk.code, no2) {
                            o = no3;
                            out.push_str(&format!("{:?} {} method {} argc {}", op, c1, c2, a));
                        } else {
                            trunc = true;
                        }
                    } else {
                        trunc = true;
                    }
                } else {
                    trunc = true;
                }
            }
            OpCode::Construct | OpCode::Invoke => {
                if let Some((c, no)) = safe_read_u16(&chunk.code, o) {
                    if let Some((a, no2)) = safe_read_u8(&chunk.code, no) {
                        o = no2;
                        out.push_str(&format!("{:?} {} argc {}", op, c, a));
                    } else {
                        trunc = true;
                    }
                } else {
                    trunc = true;
                }
            }
            OpCode::Jump | OpCode::JumpIfFalse | OpCode::JumpIfTrue | OpCode::Loop => {
                if let Some((j, no)) = safe_read_i16(&chunk.code, o) {
                    o = no;
                    out.push_str(&format!("{:?} {}", op, j));
                } else {
                    trunc = true;
                }
            }
            OpCode::Try => {
                if let Some((has_catch, no)) = safe_read_u8(&chunk.code, o) {
                    if let Some((catch_slot, no2)) = safe_read_u8(&chunk.code, no) {
                        if let Some((catch_off, no3)) = safe_read_i16(&chunk.code, no2) {
                            if let Some((finally_off, no4)) = safe_read_i16(&chunk.code, no3) {
                                o = no4;
                                out.push_str(&format!(
                                    "{:?} catch={} slot {} catch_off {} finally_off {}",
                                    op, has_catch, catch_slot, catch_off, finally_off
                                ));
                            } else {
                                trunc = true;
                            }
                        } else {
                            trunc = true;
                        }
                    } else {
                        trunc = true;
                    }
                } else {
                    trunc = true;
                }
            }
            OpCode::Call => {
                if let Some((a, no)) = safe_read_u8(&chunk.code, o) {
                    o = no;
                    out.push_str(&format!("{:?} argc {}", op, a));
                } else {
                    trunc = true;
                }
            }
            _ => out.push_str(&format!("{:?}", op)),
        }
        if trunc {
            out.push_str(&format!("{:?} <truncated>", op));
            out.push('\n');
            break;
        }
        out.push('\n');
        ip = o;
    }
    for (i, f) in chunk.functions.iter().enumerate() {
        let sub = format!("{} fn#{}", name, i);
        disassemble_into(&f.chunk, &sub, out, depth + 1);
    }
    for (i, c) in chunk.classes.iter().enumerate() {
        for (mname, _vis, fidx, is_ctor) in &c.methods {
            let tag = if *is_ctor { " (ctor)" } else { "" };
            let sub = format!("{} class#{}.{}{}", name, i, mname, tag);
            if let Some(proto) = chunk.functions.get(*fidx as usize) {
                disassemble_into(&proto.chunk, &sub, out, depth + 1);
            }
        }
    }
}

fn display_const(v: &Value) -> String {
    match v {
        Value::Str(s) => format!("\"{}\"", s),
        other => crate::value::display_value(other),
    }
}

// ----------------------------------------------------------------- serialize
//
// Compact little-endian binary format for a compiled script `VmFunc`. Used by
// `compile` to write a `.matrixc` file and by `exec` to load and run it on the
// VM. Only `Int`/`Float`/`Str` may appear as constants (the compiler never
// emits other values into the constant pool), so the value codec is tiny.

fn put_u8(b: &mut Vec<u8>, v: u8) {
    b.push(v);
}

fn put_u16(b: &mut Vec<u8>, v: u16) {
    b.extend_from_slice(&v.to_le_bytes());
}

fn put_usize(b: &mut Vec<u8>, v: usize) {
    b.extend_from_slice(&(v as u64).to_le_bytes());
}

fn put_bool(b: &mut Vec<u8>, v: bool) {
    b.push(if v { 1 } else { 0 });
}

fn put_str(b: &mut Vec<u8>, s: &str) {
    put_usize(b, s.len());
    b.extend_from_slice(s.as_bytes());
}

fn put_opt_str(b: &mut Vec<u8>, o: &Option<String>) {
    match o {
        Some(s) => {
            b.push(1);
            put_str(b, s);
        }
        None => b.push(0),
    }
}

fn put_vis(b: &mut Vec<u8>, v: Vis) {
    b.push(match v {
        Vis::Private => 0,
        Vis::Public => 1,
    });
}

fn put_span(b: &mut Vec<u8>, s: &Span) {
    put_str(b, &s.file);
    put_usize(b, s.line as usize);
    put_usize(b, s.col as usize);
    put_usize(b, s.len as usize);
}

fn put_value(b: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Int(i) => {
            b.push(0);
            b.extend_from_slice(&(*i as u64).to_le_bytes());
        }
        Value::Float(f) => {
            b.push(1);
            b.extend_from_slice(&f.to_bits().to_le_bytes());
        }
        Value::Str(s) => {
            b.push(2);
            put_str(b, s);
        }
        // A constant default parameter may be a bool or null
        // (`fn f(a, b = null)`), and an upvalue cell can hold either, so the
        // serializer has to carry them: it used to panic here, which made
        // `spid3r compile` crash on any module with such a default (e.g.
        // `stdlib/gen.matrix`'s `range_gen(a, b = null)`).
        Value::Bool(x) => {
            b.push(3);
            b.push(u8::from(*x));
        }
        Value::Null => {
            b.push(4);
        }
        other => panic!("bytecode: cannot serialize constant {:?}", other),
    }
}

fn put_chunk(b: &mut Vec<u8>, c: &Chunk) {
    put_usize(b, c.code.len());
    b.extend_from_slice(&c.code);
    put_usize(b, c.constants.len());
    for v in &c.constants {
        put_value(b, v);
    }
    put_usize(b, c.functions.len());
    for f in &c.functions {
        put_func_proto(b, f);
    }
    put_usize(b, c.classes.len());
    for cl in &c.classes {
        put_class_proto(b, cl);
    }
    put_usize(b, c.inst_offsets.len());
    for o in &c.inst_offsets {
        put_usize(b, *o);
    }
    put_usize(b, c.inst_spans.len());
    for s in &c.inst_spans {
        put_span(b, s);
    }
    put_span(b, &c.pending_span);
    put_usize(b, c.modules.len());
    for m in &c.modules {
        put_embedded(b, m);
    }
}

fn put_embedded(b: &mut Vec<u8>, m: &EmbeddedModule) {
    put_str(b, &m.key);
    put_usize(b, m.public.len());
    for n in &m.public {
        put_str(b, n);
    }
    put_vmfunc(b, &m.func);
}

/// Serialize a single `VmFunc` (used for the top-level script and for every
/// embedded module) into the buffer.
fn put_vmfunc(b: &mut Vec<u8>, func: &VmFunc) {
    put_opt_str(b, &func.name);
    put_usize(b, func.arity);
    put_bool(b, func.is_async);
    put_usize(b, func.upvalues.len());
    for cell in &func.upvalues {
        let v = cell.lock().unwrap().clone();
        put_value(b, &v);
    }
    put_u8(b, func.own_upvalues);
    // v2: trailing constant defaults — must mirror get_vmfunc exactly.
    let has_defaults = !func.defaults.is_empty();
    put_bool(b, has_defaults);
    if has_defaults {
        put_usize(b, func.min_arity);
        put_usize(b, func.defaults.len());
        for v in &func.defaults {
            put_value(b, v);
        }
    }
    put_chunk(b, &func.chunk);
}

fn put_func_proto(b: &mut Vec<u8>, f: &VmFuncProto) {
    put_opt_str(b, &f.name);
    put_usize(b, f.arity);
    put_bool(b, f.is_async);
    put_usize(b, f.upvalues.len());
    for u in &f.upvalues {
        b.push(*u);
    }
    put_u8(b, f.own_upvalues);
    // v2: trailing constant defaults — must mirror get_func_proto's position
    // (after own_upvalues, before the chunk).
    let has_defaults = !f.defaults.is_empty();
    put_bool(b, has_defaults);
    if has_defaults {
        put_usize(b, f.min_arity);
        put_usize(b, f.defaults.len());
        for v in &f.defaults {
            put_value(b, v);
        }
    }
    put_chunk(b, &f.chunk);
}

fn put_class_proto(b: &mut Vec<u8>, c: &VmClassProto) {
    put_str(b, &c.name);
    put_opt_str(b, &c.parent);
    put_usize(b, c.fields.len());
    for (n, v) in &c.fields {
        put_str(b, n);
        put_vis(b, *v);
    }
    put_usize(b, c.methods.len());
    for (n, v, idx, is_ctor) in &c.methods {
        put_str(b, n);
        put_vis(b, *v);
        put_u16(b, *idx);
        put_bool(b, *is_ctor);
    }
}

/// Serialize a top-level script function to a `.matrixc` byte buffer. The
/// buffer begins with the format magic and a version word so a corrupt or
/// non-Spid3r file is rejected cleanly by `deserialize_vmfunc` rather than
/// parsed as if it were valid bytecode.
/// Serialize a compiled function tree.
///
/// This recurses once per nested function. The compiler's own output is bounded
/// by the parser's nesting cap (64), and the reader refuses anything deeper than
/// [`MAX_DESERIALIZE_DEPTH`], so a tree deep enough to matter cannot be produced
/// from source. A Rust caller that hand-builds a *much* deeper tree (thousands
/// of levels) can still exhaust the stack here — the frame is small, but the
/// recursion is unbounded. `tests/artifact_hardening.rs` exercises 200 levels,
/// which is the deepest realistic case.
pub fn serialize_vmfunc(func: &VmFunc) -> Vec<u8> {
    // The payload is a complete plain stream (magic + version + structures),
    // so older readers can still load it if a distributor strips the
    // container — and the integrity layer needs no knowledge of the layout
    // it protects.
    let mut inner = Vec::new();
    inner.extend_from_slice(FORMAT_MAGIC);
    inner.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    put_vmfunc(&mut inner, func);
    let mut b = Vec::with_capacity(inner.len() + 16 + 32);
    b.extend_from_slice(FORMAT_MAGIC);
    b.extend_from_slice(&FORMAT_VERSION_CHECKSUM.to_le_bytes());
    b.extend_from_slice(&(inner.len() as u64).to_le_bytes());
    b.extend_from_slice(&inner);
    b.extend_from_slice(&crate::pkg::sha256_bytes(&inner));
    b
}

// ----------------------------------------------------------------- deserialize

/// Bounds-checked reader over a `.matrixc` byte buffer. Every read returns a
/// clean `Diagnostic` on truncation/out-of-range instead of indexing out of
/// bounds or panicking, so a corrupt or hand-edited file fails with
/// "invalid file format" rather than crashing the host.
struct Reader<'a> {
    b: &'a [u8],
    p: usize,
    /// The file's format version (set right after the header is decoded);
    /// prototype decoding is version-gated (v2 adds parameter defaults).
    version: u16,
    /// Nesting depth of `get_chunk` (functions, class methods, embedded
    /// modules). A crafted file can nest without bound, which would recurse
    /// until the host's stack overflowed (an uncatchable abort); the limit is
    /// far above anything the compiler can emit (parser depth is 96).
    depth: usize,
    /// Reused filename `Arc<str>` across consecutive `Span` records in a chunk,
    /// avoiding a fresh `String` + `Arc` allocation for every instruction span.
    last_span_file: Option<Arc<str>>,
}

/// Deepest function/module nesting accepted while deserializing a `.matrixc`.
/// Calibrated against the per-level stack frame of `get_chunk` (which grew
/// when v2 added parameter-default decoding) — the limit must always fire
/// before a hostile deep-nesting file overflows the host stack.
const MAX_DESERIALIZE_DEPTH: usize = 96;

impl<'a> Reader<'a> {
    fn new(b: &'a [u8]) -> Self {
        Reader {
            b,
            p: 0,
            depth: 0,
            version: FORMAT_VERSION,
            last_span_file: None,
        }
    }

    fn u8(&mut self) -> SpidResult<u8> {
        if self.p >= self.b.len() {
            return Err(err(
                Phase::Vm,
                "invalid file format: unexpected end of file",
            ));
        }
        let v = self.b[self.p];
        self.p += 1;
        Ok(v)
    }

    fn u16(&mut self) -> SpidResult<u16> {
        if self.p + 2 > self.b.len() {
            return Err(err(
                Phase::Vm,
                "invalid file format: unexpected end of file",
            ));
        }
        let v = u16::from_le_bytes([self.b[self.p], self.b[self.p + 1]]);
        self.p += 2;
        Ok(v)
    }

    fn usize(&mut self) -> SpidResult<usize> {
        if self.p + 8 > self.b.len() {
            return Err(err(
                Phase::Vm,
                "invalid file format: unexpected end of file",
            ));
        }
        let mut a = [0u8; 8];
        a.copy_from_slice(&self.b[self.p..self.p + 8]);
        self.p += 8;
        Ok(u64::from_le_bytes(a) as usize)
    }

    fn bool(&mut self) -> SpidResult<bool> {
        Ok(self.u8()? != 0)
    }

    fn str_bytes(&mut self) -> SpidResult<&'a [u8]> {
        let n = self.usize()?;
        // checked_add: a crafted length near usize::MAX would otherwise wrap
        // `self.p + n` past the bounds check and panic the host on the slice.
        match n.checked_add(self.p) {
            Some(end) if end <= self.b.len() => {
                let raw = &self.b[self.p..end];
                self.p = end;
                Ok(raw)
            }
            _ => Err(err(
                Phase::Vm,
                "invalid file format: string length exceeds file",
            )),
        }
    }

    fn str(&mut self) -> SpidResult<String> {
        let raw = self.str_bytes()?;
        Ok(String::from_utf8_lossy(raw).into_owned())
    }

    fn thin_str(&mut self) -> SpidResult<crate::value::ThinArcStr> {
        let raw = self.str_bytes()?;
        match std::str::from_utf8(raw) {
            Ok(s) => Ok(crate::value::ThinArcStr::from(s)),
            Err(_) => Ok(crate::value::ThinArcStr::from(
                String::from_utf8_lossy(raw).as_ref(),
            )),
        }
    }

    fn span_file(&mut self) -> SpidResult<Arc<str>> {
        let raw = self.str_bytes()?;
        if let Some(prev) = &self.last_span_file {
            if prev.as_bytes() == raw {
                return Ok(Arc::clone(prev));
            }
        }
        let arc: Arc<str> = match std::str::from_utf8(raw) {
            Ok(s) => Arc::from(s),
            Err(_) => Arc::from(String::from_utf8_lossy(raw).into_owned()),
        };
        self.last_span_file = Some(Arc::clone(&arc));
        Ok(arc)
    }

    fn opt_str(&mut self) -> SpidResult<Option<String>> {
        if self.u8()? == 1 {
            Ok(Some(self.str()?))
        } else {
            Ok(None)
        }
    }

    fn count(&mut self, min_bytes_per_item: usize) -> SpidResult<usize> {
        let n = self.usize()?;
        let rem = self.b.len().saturating_sub(self.p);
        let needed = n.saturating_mul(min_bytes_per_item.max(1));
        if needed > rem {
            return Err(err(
                Phase::Vm,
                "invalid file format: item count exceeds remaining file length",
            ));
        }
        Ok(n)
    }

    fn value(&mut self) -> SpidResult<Value> {
        let tag = self.u8()?;
        let mut a = [0u8; 8];
        match tag {
            0 => {
                if self.p + 8 > self.b.len() {
                    return Err(err(
                        Phase::Vm,
                        "invalid file format: unexpected end of file",
                    ));
                }
                a.copy_from_slice(&self.b[self.p..self.p + 8]);
                self.p += 8;
                Ok(Value::Int(u64::from_le_bytes(a) as i64))
            }
            1 => {
                if self.p + 8 > self.b.len() {
                    return Err(err(
                        Phase::Vm,
                        "invalid file format: unexpected end of file",
                    ));
                }
                a.copy_from_slice(&self.b[self.p..self.p + 8]);
                self.p += 8;
                Ok(Value::Float(f64::from_bits(u64::from_le_bytes(a))))
            }
            2 => Ok(Value::Str(self.thin_str()?)),
            3 => Ok(Value::Bool(self.u8()? != 0)),
            4 => Ok(Value::Null),
            _ => Err(err(
                Phase::Vm,
                format!("invalid file format: corrupt constant tag {}", tag),
            )),
        }
    }

    fn vis(&mut self) -> SpidResult<Vis> {
        match self.u8()? {
            0 => Ok(Vis::Private),
            1 => Ok(Vis::Public),
            other => Err(err(
                Phase::Vm,
                format!("invalid file format: bad visibility byte {}", other),
            )),
        }
    }

    fn span(&mut self) -> SpidResult<Span> {
        let file = self.span_file()?;
        let line = self.usize()? as u32;
        let col = self.usize()? as u32;
        let len = self.usize()? as u32;
        Ok(Span::new(file, line, col, len))
    }
}

fn get_chunk(r: &mut Reader) -> SpidResult<Chunk> {
    if r.depth >= MAX_DESERIALIZE_DEPTH {
        return Err(err(
            Phase::Vm,
            format!(
                "invalid file format: function/module nesting exceeds the depth limit ({})",
                MAX_DESERIALIZE_DEPTH
            ),
        ));
    }
    r.depth += 1;
    let out = get_chunk_body(r);
    r.depth -= 1;
    out
}

fn get_chunk_body(r: &mut Reader) -> SpidResult<Chunk> {
    let code_len = r.usize()?;
    if code_len > r.b.len().saturating_sub(r.p) {
        return Err(err(
            Phase::Vm,
            "invalid file format: code length exceeds file",
        ));
    }
    let mut code = vec![0u8; code_len];
    code.copy_from_slice(&r.b[r.p..r.p + code_len]);
    r.p += code_len;
    let n = r.count(9)?;
    let mut constants = Vec::with_capacity(n);
    for _ in 0..n {
        constants.push(r.value()?);
    }
    let n = r.count(1)?;
    let mut functions = Vec::with_capacity(n);
    for _ in 0..n {
        functions.push(std::sync::Arc::new(get_func_proto(r)?));
    }
    let n = r.count(1)?;
    let mut classes = Vec::with_capacity(n);
    for _ in 0..n {
        classes.push(get_class_proto(r)?);
    }
    let n = r.count(8)?;
    let mut inst_offsets = Vec::with_capacity(n);
    for _ in 0..n {
        inst_offsets.push(r.usize()?);
    }
    let n = r.count(32)?;
    let mut inst_spans = Vec::with_capacity(n);
    for _ in 0..n {
        inst_spans.push(r.span()?);
    }
    let pending_span = r.span()?;
    let n = r.count(1)?;
    let mut modules = Vec::with_capacity(n);
    for _ in 0..n {
        modules.push(get_embedded(r)?);
    }
    Ok(Chunk {
        code,
        constants,
        functions,
        classes,
        inst_offsets,
        inst_spans,
        pending_span,
        modules,
        decoded: std::sync::OnceLock::new(),
    })
}

fn get_func_proto(r: &mut Reader) -> SpidResult<VmFuncProto> {
    let name = r.opt_str()?;
    let arity = r.usize()?;
    let is_async = r.bool()?;
    let n = r.count(1)?;
    let mut upvalues = Vec::with_capacity(n);
    for _ in 0..n {
        upvalues.push(r.u8()?);
    }
    let own_upvalues = r.u8()?;
    // v2 carries trailing constant defaults; v1 artifacts predate them.
    let (min_arity, defaults) = if r.version >= 2 && r.bool()? {
        let min_arity = r.usize()?;
        let n = r.count(1)?;
        let mut defaults = Vec::with_capacity(n);
        for _ in 0..n {
            defaults.push(r.value()?);
        }
        (min_arity, defaults)
    } else {
        (arity, Vec::new())
    };
    let chunk = std::sync::Arc::new(get_chunk(r)?);
    Ok(VmFuncProto {
        name,
        arity,
        min_arity,
        defaults,
        is_async,
        upvalues,
        own_upvalues,
        chunk,
        // Not serialized: see `DebugLocal`.
        debug_locals: Vec::new(),
    })
}

fn get_class_proto(r: &mut Reader) -> SpidResult<VmClassProto> {
    let name = r.str()?;
    let parent = r.opt_str()?;
    let n = r.count(9)?;
    let mut fields = Vec::with_capacity(n);
    for _ in 0..n {
        let fn_ = r.str()?;
        let vis = r.vis()?;
        fields.push((fn_, vis));
    }
    let n = r.count(12)?;
    let mut methods = Vec::with_capacity(n);
    for _ in 0..n {
        let mn = r.str()?;
        let vis = r.vis()?;
        let idx = r.u16()?;
        let is_ctor = r.bool()?;
        methods.push((mn, vis, idx, is_ctor));
    }
    Ok(VmClassProto {
        name,
        parent,
        fields,
        methods,
    })
}

fn get_embedded(r: &mut Reader) -> SpidResult<EmbeddedModule> {
    let key = r.str()?;
    let n = r.count(8)?;
    let mut public = Vec::with_capacity(n);
    for _ in 0..n {
        public.push(r.str()?);
    }
    let func = get_vmfunc(r)?;
    Ok(EmbeddedModule {
        key,
        public,
        func: Arc::new(func),
        preoptimized: false,
    })
}

fn get_vmfunc(r: &mut Reader) -> SpidResult<VmFunc> {
    let name = r.opt_str()?;
    let arity = r.usize()?;
    let is_async = r.bool()?;
    let n = r.count(9)?;
    let mut upvalues = Vec::with_capacity(n);
    for _ in 0..n {
        let v = r.value()?;
        upvalues.push(crate::value::new_untracked_ref(v));
    }
    let own_upvalues = r.u8()?;
    // v2: trailing constant defaults (same layout as get_func_proto).
    let (min_arity, defaults) = if r.version >= 2 && r.bool()? {
        let min_arity = r.usize()?;
        let n = r.count(1)?;
        let mut defaults = Vec::with_capacity(n);
        for _ in 0..n {
            defaults.push(r.value()?);
        }
        (min_arity, defaults)
    } else {
        (arity, Vec::new())
    };
    let chunk = std::sync::Arc::new(get_chunk(r)?);
    Ok(VmFunc {
        globals: None,
        name,
        arity,
        min_arity,
        defaults,
        is_async,
        chunk,
        upvalues,
        own_upvalues,
        // A `.matrixc` artifact carries no source, so no names either.
        debug_locals: Vec::new(),
    })
}

/// Deserialize a `.matrixc` byte buffer back into a script `VmFunc`.
///
/// Rejects a file that is missing the magic number, has an unsupported version,
/// or is otherwise truncated/corrupt with a clean `Diagnostic` (never a panic).
pub fn deserialize_vmfunc(b: &[u8]) -> SpidResult<VmFunc> {
    if b.len() < 8 {
        return Err(err(
            Phase::Vm,
            "invalid file format: file too short to be a Spid3r bytecode file",
        ));
    }
    if &b[0..6] != FORMAT_MAGIC {
        return Err(err(
            Phase::Vm,
            "invalid file format: not a Spid3r bytecode file (missing magic number)",
        ));
    }
    let header_version = u16::from_le_bytes([b[6], b[7]]);
    // The checksummed container (`spid3r compile` writes this since v3):
    // verify the SHA-256 over the payload BEFORE any structure is decoded, so
    // a flipped opcode byte (QA flipped `Call argc 1` into `Call argc 241`
    // and the old reader ran it silently) is rejected up front. Legacy plain
    // files (versions 1..=2) keep the old path: structural validation only.
    if header_version == FORMAT_VERSION_CHECKSUM {
        return deserialize_checksummed(b);
    }
    let mut r = Reader::new(b);
    r.p = 6;
    let version = r.u16()?;
    // Accept every format version this reader knows (see FORMAT_VERSION);
    // anything older or newer is a clean rejection, never a misread.
    if version == 0 || version > FORMAT_VERSION {
        return Err(err(
            Phase::Vm,
            format!(
                "unsupported bytecode version {} (this reader supports plain 1..={} and the {} checksummed container)",
                version, FORMAT_VERSION, FORMAT_VERSION_CHECKSUM
            ),
        ));
    }
    r.version = version;
    let func = get_vmfunc(&mut r)?;
    // Trailing-byte rejection (audit A-8): a file whose declared structures do
    // not consume the whole buffer is malformed. Accepting it silently let an
    // attacker append data that a later reader might interpret differently.
    if r.p != b.len() {
        return Err(err(
            Phase::Vm,
            format!(
                "invalid file format: {} trailing byte(s) after the last structure",
                b.len() - r.p
            ),
        ));
    }
    Ok(func)
}

/// The v3 checksummed container: `MAGIC | u16 3 | u64 payload_len | payload |
/// sha256(payload)`. The payload is a complete plain stream, so it is handed
/// back to [`deserialize_vmfunc`] for full structural validation after the
/// checksum passes. An integrity check, not an authenticity control (see the
/// `FORMAT_VERSION_CHECKSUM` docs).
fn deserialize_checksummed(b: &[u8]) -> SpidResult<VmFunc> {
    const CHECKSUM_LEN: usize = 32;
    if b.len() < 16 + CHECKSUM_LEN {
        return Err(err(
            Phase::Vm,
            "invalid file format: unexpected end of file",
        ));
    }
    let n = u64::from_le_bytes(b[8..16].try_into().unwrap()) as usize;
    // checked_add: a crafted length near usize::MAX must not wrap past the
    // bounds check and panic the host.
    let payload_end = match n.checked_add(16).and_then(|e| e.checked_add(CHECKSUM_LEN)) {
        Some(end) => end,
        None => {
            return Err(err(
                Phase::Vm,
                "invalid file format: container length overflows the file",
            ))
        }
    };
    if payload_end != b.len() {
        return Err(err(
            Phase::Vm,
            format!(
                "invalid file format: container length mismatch (declared payload {} byte(s), file is {} byte(s))",
                n,
                b.len()
            ),
        ));
    }
    let payload = &b[16..16 + n];
    let checksum = &b[16 + n..];
    if crate::pkg::sha256_bytes(payload).as_slice() != checksum {
        return Err(err(
            Phase::Vm,
            "bytecode integrity check failed: checksum mismatch (the file is corrupt or was modified)",
        ));
    }
    deserialize_vmfunc(payload)
}

// ----------------------------------------------------------------- validate

/// Recursively validate a chunk (and every nested function / class-method chunk)
/// before it is executed by the VM. This is the safety net required by the
/// Spid3r spec: it rejects invalid opcodes, truncated instructions, out-of-range
/// constant/function/class references, and jump targets that do not land on an
/// instruction boundary — all with a clean `Diagnostic` rather than a panic or
/// undefined behaviour.
pub fn validate_chunk(chunk: &Chunk) -> SpidResult<()> {
    validate_chunk_inner(chunk, 0, "<script>")
}

/// A function prototype's `defaults` list must hold exactly one baked constant
/// for every parameter between `min_arity` and `arity` (VM-01). Without this
/// check a crafted v2/v3 artifact can claim `min_arity < arity` with too few
/// defaults; `call_vfunc_frame` then underflows `defaults.len() - missing` and
/// panics the host.
fn validate_proto_arity(
    arity: usize,
    min_arity: usize,
    defaults_len: usize,
    where_: &str,
) -> SpidResult<()> {
    if min_arity > arity {
        return Err(err(
            Phase::Vm,
            format!(
                "function prototype has min_arity {} greater than arity {} in {}",
                min_arity, arity, where_
            ),
        ));
    }
    let expected_defaults = arity - min_arity;
    if defaults_len != expected_defaults {
        return Err(err(
            Phase::Vm,
            format!(
                "function prototype declares {} default(s) but arity {} - min_arity {} requires {} in {}",
                defaults_len, arity, min_arity, expected_defaults, where_
            ),
        ));
    }
    Ok(())
}

/// `upvalues` is the number of upvalue cells the owning prototype declares:
/// `GetUpvalue`/`SetUpvalue` operands are indices into that list, so a
/// crafted artifact could otherwise read a cell that does not exist (the VM
/// yields `null` silently — a value the compiler never intended).
fn validate_chunk_inner(chunk: &Chunk, upvalues: usize, where_: &str) -> SpidResult<()> {
    let code = &chunk.code;
    let len = code.len();
    if len == 0 {
        return Err(err(
            Phase::Vm,
            format!(
                "empty code section in {} (a chunk must end with a return)",
                where_
            ),
        ));
    }
    // Instruction metadata must line up with the code: `span_at` maps an
    // offset through `inst_offsets` into `inst_spans`, and the deserializer
    // reads the two tables with independent counts. A crafted file could ship
    // more offsets than spans (host panic in `span_at`) or offsets past the
    // code (audit A-8).
    if chunk.inst_offsets.len() != chunk.inst_spans.len() {
        return Err(err(
            Phase::Vm,
            format!(
                "instruction tables disagree: {} offset(s) but {} span(s) in {}",
                chunk.inst_offsets.len(),
                chunk.inst_spans.len(),
                where_
            ),
        ));
    }
    if !chunk.inst_offsets.windows(2).all(|w| w[0] < w[1]) {
        return Err(err(
            Phase::Vm,
            format!(
                "instruction offsets are not strictly increasing in {}",
                where_
            ),
        ));
    }
    if let Some(&last) = chunk.inst_offsets.last() {
        if last >= len {
            return Err(err(
                Phase::Vm,
                format!(
                    "instruction offset {} is outside the code section ({} bytes) in {}",
                    last, len, where_
                ),
            ));
        }
    }

    let mut ip = 0usize;
    // Offsets at which a real instruction begins; jump targets must land here.
    let mut starts: Vec<usize> = Vec::new();
    // (jump_source_offset, target_offset) pairs to verify after the full scan.
    let mut jumps: Vec<(usize, i64)> = Vec::new();

    while ip < len {
        starts.push(ip);
        let byte = code[ip];
        let op = match OpCode::from_u8(byte) {
            Some(o) => o,
            None => {
                return Err(err(
                    Phase::Vm,
                    format!(
                        "invalid opcode 0x{:02x} at offset {} in {}",
                        byte, ip, where_
                    ),
                ))
            }
        };
        let oplen = operand_len(op);
        if ip + 1 + oplen > len {
            return Err(err(
                Phase::Vm,
                format!(
                    "truncated instruction {:?} at offset {} in {}",
                    op, ip, where_
                ),
            ));
        }
        match op {
            OpCode::Closure => {
                let idx = u16::from_le_bytes([code[ip + 1], code[ip + 2]]) as usize;
                check_pool("function", chunk.functions.len(), idx, where_)?;
            }
            OpCode::Class => {
                let idx = u16::from_le_bytes([code[ip + 1], code[ip + 2]]) as usize;
                check_pool("class", chunk.classes.len(), idx, where_)?;
            }
            OpCode::Constant
            | OpCode::GetGlobal
            | OpCode::SetGlobal
            | OpCode::DefineGlobal
            | OpCode::DefineConst
            | OpCode::FieldGet
            | OpCode::FieldSet
            | OpCode::FieldGetSoft
            | OpCode::Import => {
                let idx = u16::from_le_bytes([code[ip + 1], code[ip + 2]]) as usize;
                check_pool("constant", chunk.constants.len(), idx, where_)?;
                // Every one of these except `Constant` consumes the entry as
                // a *name*. The VM rejects a wrong kind at run time; rejecting
                // it here means a cached artifact is never executed at all
                // (defense in depth: type tags are checked before the code
                // runs, not while it runs).
                if op != OpCode::Constant
                    && !matches!(chunk.constants.get(idx), Some(Value::Str(_)))
                {
                    return Err(err(
                        Phase::Vm,
                        format!(
                            "{:?} name operand at index {} is not a string in {}",
                            op, idx, where_
                        ),
                    ));
                }
            }
            OpCode::GetUpvalue | OpCode::SetUpvalue => {
                let slot = code[ip + 1] as usize;
                if slot >= upvalues {
                    return Err(err(
                        Phase::Vm,
                        format!(
                            "{:?} upvalue index {} is out of range (the prototype declares {}) in {}",
                            op, slot, upvalues, where_
                        ),
                    ));
                }
            }
            OpCode::SuperCtor | OpCode::SuperMethod => {
                let pidx = u16::from_le_bytes([code[ip + 1], code[ip + 2]]) as usize;
                check_pool("constant", chunk.constants.len(), pidx, where_)?;
                if !matches!(chunk.constants.get(pidx), Some(Value::Str(_))) {
                    return Err(err(
                        Phase::Vm,
                        format!(
                            "{:?} parent-class operand at index {} is not a string in {}",
                            op, pidx, where_
                        ),
                    ));
                }
                if op == OpCode::SuperMethod {
                    let midx = u16::from_le_bytes([code[ip + 3], code[ip + 4]]) as usize;
                    check_pool("constant", chunk.constants.len(), midx, where_)?;
                    if !matches!(chunk.constants.get(midx), Some(Value::Str(_))) {
                        return Err(err(
                            Phase::Vm,
                            format!(
                                "SuperMethod name operand at index {} is not a string in {}",
                                midx, where_
                            ),
                        ));
                    }
                }
            }
            OpCode::ImportAs => {
                let p_idx = u16::from_le_bytes([code[ip + 1], code[ip + 2]]) as usize;
                let a_idx = u16::from_le_bytes([code[ip + 3], code[ip + 4]]) as usize;
                check_pool("constant", chunk.constants.len(), p_idx, where_)?;
                check_pool("constant", chunk.constants.len(), a_idx, where_)?;
                if !matches!(chunk.constants.get(p_idx), Some(Value::Str(_))) {
                    return Err(err(
                        Phase::Vm,
                        format!(
                            "ImportAs path operand at index {} is not a string in {}",
                            p_idx, where_
                        ),
                    ));
                }
                if !matches!(chunk.constants.get(a_idx), Some(Value::Str(_))) {
                    return Err(err(
                        Phase::Vm,
                        format!(
                            "ImportAs alias operand at index {} is not a string in {}",
                            a_idx, where_
                        ),
                    ));
                }
            }
            OpCode::Construct | OpCode::Invoke => {
                let idx = u16::from_le_bytes([code[ip + 1], code[ip + 2]]) as usize;
                check_pool("constant", chunk.constants.len(), idx, where_)?;
                if !matches!(chunk.constants.get(idx), Some(Value::Str(_))) {
                    return Err(err(
                        Phase::Vm,
                        format!(
                            "{:?} name operand at index {} is not a string in {}",
                            op, idx, where_
                        ),
                    ));
                }
            }
            OpCode::Jump | OpCode::JumpIfFalse | OpCode::JumpIfTrue | OpCode::Loop => {
                let off = i16::from_le_bytes([code[ip + 1], code[ip + 2]]);
                let target = ip as i64 + 3 + off as i64;
                jumps.push((ip, target));
            }
            OpCode::Try => {
                let catch_off = i16::from_le_bytes([code[ip + 3], code[ip + 4]]);
                let finally_off = i16::from_le_bytes([code[ip + 5], code[ip + 6]]);
                let operand_end = (ip + 7) as i64;
                jumps.push((ip, operand_end + catch_off as i64));
                jumps.push((ip, operand_end + finally_off as i64));
            }
            _ => {}
        }
        ip += 1 + oplen;
    }

    // Terminator rule (audit A-8): the VM advances `ip` past the last
    // instruction when control falls through, and `code[ip]` would then be out
    // of range. Every chunk the compiler emits ends with `Return`, so require
    // an instruction that cannot fall through. A `Jump` here is safe: its
    // target was just validated to be inside the code and on an instruction
    // boundary (a forward jump from the last instruction cannot be in range).
    if let Some(&last_start) = starts.last() {
        let op = OpCode::from_u8(code[last_start]).unwrap_or(OpCode::Return);
        if !matches!(op, OpCode::Return | OpCode::Throw | OpCode::Jump) {
            return Err(err(
                Phase::Vm,
                format!(
                    "chunk ends with a fall-through instruction {:?} at offset {} in {} \
                     (a chunk must end with return, throw, or jump)",
                    op, last_start, where_
                ),
            ));
        }
    }

    for (src, target) in jumps {
        // `starts` is sorted: binary search instead of `contains`, which made
        // validation quadratic (a 10 MB file with many jumps took ~10^13
        // comparisons — a CPU DoS at every `exec` entry; audit A-8).
        let in_range = target >= 0 && (target as usize) < len;
        let on_boundary = in_range && starts.binary_search(&(target as usize)).is_ok();
        if !on_boundary {
            return Err(err(
                Phase::Vm,
                format!(
                    "invalid jump target {} from offset {} in {}",
                    target, src, where_
                ),
            ));
        }
    }

    // Constants must be encodable by the `.matrixc` codec. Bool/Null have
    // dedicated opcodes and must never appear in the pool, so a pool entry of
    // another kind is a compiler bug — report it instead of panicking later in
    // `put_value`.
    for (i, c) in chunk.constants.iter().enumerate() {
        if !matches!(c, Value::Int(_) | Value::Float(_) | Value::Str(_)) {
            return Err(err(
                Phase::Vm,
                format!(
                    "constant #{} has a value that cannot be encoded ({}); \
                     bool/null use dedicated opcodes",
                    i,
                    crate::value::type_name(c)
                ),
            ));
        }
    }

    for f in &chunk.functions {
        validate_proto_arity(f.arity, f.min_arity, f.defaults.len(), "<fn>")?;
        validate_chunk_inner(&f.chunk, f.upvalues.len(), "<fn>")?;
    }
    for c in &chunk.classes {
        for (_m, _v, fidx, _c) in &c.methods {
            let idx = *fidx as usize;
            if idx >= chunk.functions.len() {
                return Err(err(
                    Phase::Vm,
                    format!(
                        "class method references invalid function index {} in {}",
                        idx, where_
                    ),
                ));
            }
            let proto = &chunk.functions[idx];
            validate_proto_arity(
                proto.arity,
                proto.min_arity,
                proto.defaults.len(),
                "<method>",
            )?;
            validate_chunk_inner(&proto.chunk, proto.upvalues.len(), "<method>")?;
        }
    }
    for m in &chunk.modules {
        validate_proto_arity(
            m.func.arity,
            m.func.min_arity,
            m.func.defaults.len(),
            &m.key,
        )?;
        validate_chunk_inner(&m.func.chunk, m.func.upvalues.len(), &m.key)?;
    }
    Ok(())
}

/// How many operand bytes follow a given opcode.
pub(crate) fn operand_len(op: OpCode) -> usize {
    match op {
        OpCode::GetLocal
        | OpCode::SetLocal
        | OpCode::GetUpvalue
        | OpCode::SetUpvalue
        | OpCode::Call => 1,
        OpCode::Constant
        | OpCode::GetGlobal
        | OpCode::SetGlobal
        | OpCode::DefineGlobal
        | OpCode::Closure
        | OpCode::FieldGet
        | OpCode::FieldSet
        | OpCode::FieldGetSoft
        | OpCode::Import
        | OpCode::DefineConst
        | OpCode::Class => 2,
        OpCode::Construct | OpCode::Invoke => 3,
        OpCode::SuperCtor => 3,
        OpCode::SuperMethod => 5,
        OpCode::ImportAs => 4,
        OpCode::CaptureSync => 2,
        OpCode::Uncapture => 1,
        OpCode::Rotate => 1,
        OpCode::Jump | OpCode::JumpIfFalse | OpCode::JumpIfTrue | OpCode::Loop => 2,
        OpCode::Try => 6,
        _ => 0,
    }
}

fn check_pool(kind: &str, pool_len: usize, idx: usize, where_: &str) -> SpidResult<()> {
    if idx >= pool_len {
        return Err(err(
            Phase::Vm,
            format!(
                "{} index {} out of range (pool size {}) in {}",
                kind, idx, pool_len, where_
            ),
        ));
    }
    Ok(())
}

// --------------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_u8_rejects_garbage_without_ub() {
        // Any byte outside the assigned range must decode to None (no
        // transmute / UB). 58 is `FieldGetSoft` (F-4, additive opcode); 59 is
        // `Rotate` (assignment RHS-first lowering, additive opcode); 60..=64 are
        // `IAdd..=IMod` (LB-32 compound assignment dunders, additive opcodes).
        for b in 65u16..=255 {
            assert!(OpCode::from_u8(b as u8).is_none(), "byte {} decoded", b);
        }
        // A handful of real opcodes round-trip.
        assert_eq!(OpCode::from_u8(0), Some(OpCode::Constant));
        assert_eq!(OpCode::from_u8(44), Some(OpCode::Import));
        assert_eq!(OpCode::from_u8(49), Some(OpCode::EnterFinally));
        assert_eq!(OpCode::from_u8(50), Some(OpCode::Dup));
        assert_eq!(OpCode::from_u8(51), Some(OpCode::Dup2));
        assert_eq!(OpCode::from_u8(52), Some(OpCode::CaptureSync));
        assert_eq!(OpCode::from_u8(53), Some(OpCode::Uncapture));
        assert_eq!(OpCode::from_u8(54), Some(OpCode::ImportAs));
        assert_eq!(OpCode::from_u8(55), Some(OpCode::DefineConst));
        assert_eq!(OpCode::from_u8(56), Some(OpCode::SuperCtor));
        assert_eq!(OpCode::from_u8(57), Some(OpCode::SuperMethod));
        assert_eq!(OpCode::from_u8(58), Some(OpCode::FieldGetSoft));
        assert_eq!(OpCode::from_u8(59), Some(OpCode::Rotate));
        assert_eq!(OpCode::from_u8(60), Some(OpCode::IAdd));
        assert_eq!(OpCode::from_u8(64), Some(OpCode::IMod));
    }

    #[test]
    fn validate_accepts_well_formed_chunk() {
        let mut c = Chunk::new();
        c.emit(OpCode::Null);
        c.emit(OpCode::Return);
        assert!(validate_chunk(&c).is_ok());
    }

    #[test]
    fn validate_rejects_inconsistent_proto_arity_and_defaults() {
        // VM-01: a crafted v2/v3 artifact claiming arity 2, min_arity 0 with
        // no defaults used to underflow `defaults.len() - missing` at call
        // time (host panic). The loader must reject it up front.
        let make_proto = |arity: usize, min_arity: usize, defaults: Vec<Value>| {
            std::sync::Arc::new(VmFuncProto {
                name: Some("f".to_string()),
                arity,
                min_arity,
                defaults,
                is_async: false,
                upvalues: Vec::new(),
                own_upvalues: 0,
                chunk: std::sync::Arc::new({
                    let mut fc = Chunk::new();
                    fc.emit(OpCode::Null);
                    fc.emit(OpCode::Return);
                    fc
                }),
                debug_locals: Vec::new(),
            })
        };

        let mut c = Chunk::new();
        c.emit(OpCode::Null);
        c.emit(OpCode::Return);
        c.functions.push(make_proto(2, 0, Vec::new()));
        let e = validate_chunk(&c).expect_err("arity/min_arity/defaults mismatch must be rejected");
        assert!(
            e.message.contains("default(s)"),
            "unexpected diagnostic: {}",
            e.message
        );

        let mut c = Chunk::new();
        c.emit(OpCode::Null);
        c.emit(OpCode::Return);
        c.functions.push(make_proto(1, 2, Vec::new()));
        let e = validate_chunk(&c).expect_err("min_arity > arity must be rejected");
        assert!(
            e.message.contains("min_arity"),
            "unexpected diagnostic: {}",
            e.message
        );

        // A consistent prototype is still accepted.
        let mut c = Chunk::new();
        c.emit(OpCode::Null);
        c.emit(OpCode::Return);
        c.functions.push(make_proto(2, 1, vec![Value::Int(0)]));
        assert!(validate_chunk(&c).is_ok());
    }

    #[test]
    fn validate_rejects_invalid_opcode() {
        let mut c = Chunk::new();
        c.code.push(0xFF); // not a valid opcode
        assert!(validate_chunk(&c).is_err());
    }

    #[test]
    fn validate_rejects_truncated_instruction() {
        let mut c = Chunk::new();
        // OpConstant (opcode 0) needs a 2-byte operand; provide only 1 byte.
        c.code.push(0);
        c.code.push(0x12);
        assert!(validate_chunk(&c).is_err());
    }

    #[test]
    fn validate_rejects_non_string_name_operand() {
        // A crafted artifact: `GetGlobal` whose "name" is a float constant.
        // The VM would reject it at run time; the loader must reject it
        // before any instruction executes (type tags at the cache boundary).
        let mut c = Chunk::new();
        c.constants.push(Value::Float(1.5));
        c.emit_u16(OpCode::GetGlobal, 0);
        c.emit(OpCode::Return);
        let e = validate_chunk(&c).expect_err("non-string global name must be rejected");
        assert!(
            e.message.contains("not a string"),
            "unexpected diagnostic: {}",
            e.message
        );
    }

    #[test]
    fn validate_rejects_non_string_field_name() {
        let mut c = Chunk::new();
        c.constants.push(Value::Int(7));
        c.emit(OpCode::Null);
        c.emit_u16(OpCode::FieldGet, 0);
        c.emit(OpCode::Return);
        assert!(validate_chunk(&c).is_err());
    }

    #[test]
    fn validate_rejects_out_of_range_upvalue_index() {
        // The top-level prototype declares no upvalues, so index 0 is already
        // out of range: the VM would silently read `null` for a cell that
        // does not exist.
        let mut c = Chunk::new();
        c.emit(OpCode::GetUpvalue);
        c.code.push(0);
        c.emit(OpCode::Return);
        let e = validate_chunk(&c).expect_err("out-of-range upvalue must be rejected");
        assert!(
            e.message.contains("upvalue index"),
            "unexpected diagnostic: {}",
            e.message
        );
    }

    #[test]
    fn validate_rejects_non_string_super_operands() {
        let mut c = Chunk::new();
        c.constants.push(Value::Int(1)); // parent class "name"
        c.emit_u16(OpCode::SuperCtor, 0);
        c.code.push(0); // argc
        c.emit(OpCode::Return);
        assert!(validate_chunk(&c).is_err());

        let mut c = Chunk::new();
        c.constants.push(Value::Str("Base".into()));
        c.constants.push(Value::Float(2.0)); // method "name"
        c.emit_u16(OpCode::SuperMethod, 0);
        c.code.extend_from_slice(&1u16.to_le_bytes());
        c.code.push(0);
        c.emit(OpCode::Return);
        assert!(validate_chunk(&c).is_err());
    }

    #[test]
    fn validate_accepts_super_with_string_operands() {
        let mut c = Chunk::new();
        c.constants.push(Value::Str("Base".into()));
        c.constants.push(Value::Str("speak".into()));
        c.emit_u16(OpCode::SuperMethod, 0);
        c.code.extend_from_slice(&1u16.to_le_bytes());
        c.code.push(0);
        c.emit(OpCode::Return);
        assert!(validate_chunk(&c).is_ok());
    }

    #[test]
    fn validate_rejects_out_of_range_constant() {
        let mut c = Chunk::new();
        // GetGlobal (8) with index 5, but the constant pool is empty.
        c.emit_u16(OpCode::GetGlobal, 5);
        assert!(validate_chunk(&c).is_err());
    }

    #[test]
    fn validate_rejects_off_boundary_jump() {
        let mut c = Chunk::new();
        // Jump (27) with a large offset that lands past the end of the code.
        c.emit_i16(OpCode::Jump, 100);
        assert!(validate_chunk(&c).is_err());
    }

    #[test]
    fn magic_and_version_are_correct() {
        assert_eq!(FORMAT_MAGIC, b"SPID3R");
        // A too-short buffer and a wrong magic are rejected by the deserializer.
        assert!(deserialize_vmfunc(b"short").is_err());
        assert!(deserialize_vmfunc(b"NOTSPID3R\x01\x00").is_err());
    }

    #[test]
    fn bool_and_null_defaults_round_trip() {
        // `fn f(a, b = null, c = true)` — a constant default that is a bool or
        // null used to panic in `put_value` ("cannot serialize constant
        // Value(null)"), so `spid3r compile` crashed on any module carrying
        // such a default (`stdlib/gen.matrix`'s `range_gen(a, b = null)` is
        // one, which is what the desktop showcase hit). Serialize a function
        // whose defaults cover every literal shape and read it back.
        let mut chunk = Chunk::new();
        chunk.emit(OpCode::Null);
        chunk.emit(OpCode::Return);
        let f = VmFunc {
            name: Some("pick".into()),
            arity: 3,
            min_arity: 1,
            defaults: vec![
                Value::Int(7),
                Value::Bool(true),
                Value::Null,
                Value::Bool(false),
            ],
            is_async: false,
            chunk: std::sync::Arc::new(chunk),
            upvalues: Vec::new(),
            own_upvalues: 0,
            globals: None,
            debug_locals: Vec::new(),
        };
        let bytes = serialize_vmfunc(&f);
        let back = deserialize_vmfunc(&bytes).expect("bool/null defaults must round-trip");
        assert_eq!(back.name.as_deref(), Some("pick"));
        assert_eq!(back.arity, 3);
        assert_eq!(back.min_arity, 1);
        assert_eq!(back.defaults.len(), 4, "every default must survive");
        assert!(matches!(back.defaults[0], Value::Int(7)));
        assert!(matches!(back.defaults[1], Value::Bool(true)));
        assert!(matches!(back.defaults[2], Value::Null));
        assert!(matches!(back.defaults[3], Value::Bool(false)));
    }

    #[test]
    fn disassemble_consumes_exact_operand_len_for_every_opcode() {
        for b in 0u8..=59 {
            let op = OpCode::from_u8(b).expect("valid opcode");
            let mut c = Chunk::new();
            if op == OpCode::Constant {
                c.constants.push(Value::Int(42));
            }
            c.code.push(b);
            c.code.extend(std::iter::repeat_n(0u8, operand_len(op)));
            c.code.push(OpCode::Return as u8);
            let out = disassemble(&c, "op_walk");
            let insn_lines: Vec<&str> = out.lines().filter(|l| l.starts_with("  0")).collect();
            assert_eq!(
                insn_lines.len(),
                2,
                "opcode {:?} (operand_len={}) desynchronized disassembly:\n{}",
                op,
                operand_len(op),
                out
            );
            assert!(
                insn_lines[1].contains("Return"),
                "opcode {:?} trailing op not Return:\n{}",
                op,
                out
            );
        }
    }
}
