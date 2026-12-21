//! Zero-dependency native x86-64 Tier-1 JIT backend (`jit-x86`, strict `W^X`).
//!
//! Used on platforms without LLVM ORC v2 LLJIT (such as `x86_64-unknown-yamos`)
//! while preserving exact Tier-1 semantics:
//! - Strict `W^X` allocation: `mmap(PROT_READ | PROT_WRITE)` -> copy ->
//!   `mprotect(PROT_READ | PROT_EXEC)` (never `PROT_WRITE | PROT_EXEC`).
//!   If `mprotect(RX)` is denied (`-EPERM`, e.g. `--sandbox` / missing `YAM_PERM_EXEC`),
//!   compilation cleanly unmaps and returns `None` so execution falls back to Tier-0.
//! - Exact signed 64-bit overflow checks (`jo -> deopt`), div-by-zero and
//!   `i64::MIN / -1` guards, `--max-call-depth` checks, and `poll_counter` safepoints.

use std::collections::HashMap;
use std::sync::Arc;

use crate::value::Value;

use super::bytecode::Chunk;
use super::decode::{BinKind, CmpKind, DecodedChunk, DecodedOp};
use super::jit::{
    analyze_chunk, bitwise_kind_of_name, is_supported_op, stack_effect, CompiledJitFn,
    CompiledOsrLoop, JitCodeHandle, JitDeoptPoint, JitEntryGuard, JitExecResult, JIT_STATUS_DEOPT,
    JIT_STATUS_RETURN, JIT_TAG_BOOL, JIT_TAG_INT, MAX_JIT_ARITY, MAX_JIT_SLOTS,
};

const PAGE_SIZE: usize = 4096;

/// Always returns `true` on x86-64 builds with `jit-x86`; runtime W^X / capability
/// enforcement is checked dynamically per allocation in [`ExecBuffer::new`].
#[inline]
pub fn is_available() -> bool {
    cfg!(target_arch = "x86_64")
}

// ============================================================================
// Strict W^X Executable Code Buffer
// ============================================================================

#[cfg(unix)]
mod mem_wx {
    use std::ffi::c_void;

    const PROT_READ: i32 = 1;
    const PROT_WRITE: i32 = 2;
    const PROT_EXEC: i32 = 4;
    const MAP_PRIVATE: i32 = 0x02;
    const MAP_ANONYMOUS: i32 = 0x20;
    const MAP_FAILED: *mut c_void = !0usize as *mut c_void;

    unsafe extern "C" {
        fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            offset: i64,
        ) -> *mut c_void;
        fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
        fn munmap(addr: *mut c_void, len: usize) -> i32;
    }

    pub unsafe fn alloc_rx(code: &[u8]) -> Option<(*mut u8, usize)> {
        let len = code.len().max(1).div_ceil(super::PAGE_SIZE) * super::PAGE_SIZE;
        let ptr = mmap(
            std::ptr::null_mut(),
            len,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1,
            0,
        );
        if ptr.is_null() || ptr == MAP_FAILED {
            return None;
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), ptr as *mut u8, code.len());
        if mprotect(ptr, len, PROT_READ | PROT_EXEC) != 0 {
            let _ = munmap(ptr, len);
            return None;
        }
        Some((ptr as *mut u8, len))
    }

    pub unsafe fn free_rx(ptr: *mut u8, len: usize) {
        if !ptr.is_null() && len > 0 {
            let _ = munmap(ptr as *mut std::ffi::c_void, len);
        }
    }
}

#[cfg(windows)]
mod mem_wx {
    use std::ffi::c_void;

    const MEM_COMMIT: u32 = 0x1000;
    const MEM_RESERVE: u32 = 0x2000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_READWRITE: u32 = 0x04;
    const PAGE_EXECUTE_READ: u32 = 0x20;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(
            addr: *mut c_void,
            size: usize,
            alloc_type: u32,
            protect: u32,
        ) -> *mut c_void;
        fn VirtualProtect(addr: *mut c_void, size: usize, new_protect: u32, old: *mut u32) -> i32;
        fn VirtualFree(addr: *mut c_void, size: usize, free_type: u32) -> i32;
    }

    pub unsafe fn alloc_rx(code: &[u8]) -> Option<(*mut u8, usize)> {
        let len = code.len().max(1).div_ceil(super::PAGE_SIZE) * super::PAGE_SIZE;
        let ptr = VirtualAlloc(
            std::ptr::null_mut(),
            len,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        if ptr.is_null() {
            return None;
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), ptr as *mut u8, code.len());
        let mut old: u32 = 0;
        if VirtualProtect(ptr, len, PAGE_EXECUTE_READ, &mut old) == 0 {
            let _ = VirtualFree(ptr, 0, MEM_RELEASE);
            return None;
        }
        Some((ptr as *mut u8, len))
    }

    pub unsafe fn free_rx(ptr: *mut u8, _len: usize) {
        if !ptr.is_null() {
            let _ = VirtualFree(ptr as *mut c_void, 0, MEM_RELEASE);
        }
    }
}

#[derive(Debug)]
struct ExecBuffer {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: The JIT code buffer is immutable RX memory with no interior mutability.
unsafe impl Send for ExecBuffer {}
unsafe impl Sync for ExecBuffer {}

impl ExecBuffer {
    fn new(code: &[u8]) -> Option<Self> {
        // SAFETY: Allocates RW, copies `code`, then flips protection to RX (`W^X`).
        let (ptr, len) = unsafe { mem_wx::alloc_rx(code)? };
        Some(Self { ptr, len })
    }
}

impl Drop for ExecBuffer {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` came directly from `mem_wx::alloc_rx`.
        unsafe {
            mem_wx::free_rx(self.ptr, self.len);
        }
    }
}

#[derive(Debug)]
pub struct X86JitFn {
    buf: ExecBuffer,
    entry_offset: usize,
}

type X86EntryFn = unsafe extern "sysv64" fn(
    *const i64,         // rdi: in_tags
    *const i64,         // rsi: in_vals
    *mut i64,           // rdx: out_tags
    *mut i64,           // rcx: out_vals
    *mut u64,           // r8:  poll_ptr
    u64,                // r9:  poll_limit
    u64,                // [rbp+16]: depth
    u64,                // [rbp+24]: max_depth
    *mut JitExecResult, // [rbp+32]: out_res
);

impl JitCodeHandle for X86JitFn {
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
        let mut res = JitExecResult::default();
        // SAFETY: `self.buf.ptr + self.entry_offset` points to validated RX machine code
        // following the exact `X86EntryFn` sysv64 ABI, and `self.buf` keeps the page mapped.
        unsafe {
            let addr = self.buf.ptr.add(self.entry_offset);
            let func: X86EntryFn = std::mem::transmute(addr);
            func(
                in_tags.as_ptr(),
                in_vals.as_ptr(),
                out_tags.as_mut_ptr(),
                out_vals.as_mut_ptr(),
                poll_counter as *mut u64,
                poll_limit,
                depth,
                max_depth,
                &mut res as *mut JitExecResult,
            );
        }
        res
    }
}

// ============================================================================
// Minimal x86-64 Macro Assembler
// ============================================================================

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reg {
    Rax = 0,
    Rcx = 1,
    Rdx = 2,
    Rbx = 3,
    #[allow(dead_code)]
    Rsp = 4,
    Rbp = 5,
    Rsi = 6,
    Rdi = 7,
    R8 = 8,
    R9 = 9,
    R10 = 10,
    R11 = 11,
    R12 = 12,
    R13 = 13,
    R14 = 14,
    R15 = 15,
}

impl Reg {
    #[inline]
    fn lo(self) -> u8 {
        (self as u8) & 7
    }
    #[inline]
    fn hi(self) -> u8 {
        ((self as u8) >> 3) & 1
    }
}

#[repr(u8)]
#[derive(Clone, Copy)]
enum Cc {
    O = 0x00,
    E = 0x04,
    Ne = 0x05,
    Ae = 0x03,
    L = 0x0C,
    Ge = 0x0D,
    Le = 0x0E,
    G = 0x0F,
}

impl Cc {
    fn from_cmp(c: CmpKind) -> Self {
        match c {
            CmpKind::Lt => Cc::L,
            CmpKind::Le => Cc::Le,
            CmpKind::Gt => Cc::G,
            CmpKind::Ge => Cc::Ge,
            CmpKind::Eq => Cc::E,
            CmpKind::Ne => Cc::Ne,
        }
    }

    fn invert(self) -> Self {
        match self {
            Cc::O => Cc::O,
            Cc::E => Cc::Ne,
            Cc::Ne => Cc::E,
            Cc::Ae => Cc::L,
            Cc::L => Cc::Ge,
            Cc::Ge => Cc::L,
            Cc::Le => Cc::G,
            Cc::G => Cc::Le,
        }
    }
}

#[derive(Clone, Copy)]
struct Label(usize);

struct Asm {
    code: Vec<u8>,
    labels: Vec<Option<usize>>,
    fixups: Vec<(usize, Label)>,
}

impl Asm {
    fn new() -> Self {
        Self {
            code: Vec::with_capacity(1024),
            labels: Vec::new(),
            fixups: Vec::new(),
        }
    }

    fn new_label(&mut self) -> Label {
        let id = self.labels.len();
        self.labels.push(None);
        Label(id)
    }

    fn bind(&mut self, l: Label) {
        self.labels[l.0] = Some(self.code.len());
    }

    fn finalize(mut self) -> Option<Vec<u8>> {
        for (patch_off, lbl) in self.fixups {
            let target = self.labels[lbl.0]?;
            let rel = (target as i64) - ((patch_off + 4) as i64);
            let rel32 = i32::try_from(rel).ok()?;
            self.code[patch_off..patch_off + 4].copy_from_slice(&rel32.to_le_bytes());
        }
        Some(self.code)
    }

    #[inline]
    fn rex(&mut self, w: bool, r: u8, x: u8, b: u8) {
        let byte = 0x40 | ((w as u8) << 3) | ((r & 1) << 2) | ((x & 1) << 1) | (b & 1);
        self.code.push(byte);
    }

    #[inline]
    fn modrm_reg(&mut self, reg: Reg, rm: Reg) {
        self.code.push(0xC0 | (reg.lo() << 3) | rm.lo());
    }

    #[inline]
    fn emit_i32(&mut self, v: i32) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    #[inline]
    fn emit_u64(&mut self, v: u64) {
        self.code.extend_from_slice(&v.to_le_bytes());
    }

    fn push(&mut self, r: Reg) {
        if r.hi() != 0 {
            self.rex(false, 0, 0, 1);
        }
        self.code.push(0x50 + r.lo());
    }

    fn pop(&mut self, r: Reg) {
        if r.hi() != 0 {
            self.rex(false, 0, 0, 1);
        }
        self.code.push(0x58 + r.lo());
    }

    fn ret(&mut self) {
        self.code.push(0xC3);
    }

    fn mov_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, src.hi(), 0, dst.hi());
        self.code.push(0x89);
        self.modrm_reg(src, dst);
    }

    fn mov_ri64(&mut self, dst: Reg, imm: i64) {
        if let Ok(imm32) = i32::try_from(imm) {
            if imm >= 0 {
                if dst.hi() != 0 {
                    self.rex(false, 0, 0, 1);
                }
                self.code.push(0xB8 + dst.lo());
                self.emit_i32(imm32);
            } else {
                self.rex(true, 0, 0, dst.hi());
                self.code.push(0xC7);
                self.code.push(0xC0 | dst.lo());
                self.emit_i32(imm32);
            }
        } else {
            self.rex(true, 0, 0, dst.hi());
            self.code.push(0xB8 + dst.lo());
            self.emit_u64(imm as u64);
        }
    }

    /// `dst = *(i64*)(base + disp32)`. `base` must not be `Rsp`/`R12`.
    fn load_mem(&mut self, dst: Reg, base: Reg, disp: i32) {
        self.rex(true, dst.hi(), 0, base.hi());
        self.code.push(0x8B);
        self.code.push(0x80 | (dst.lo() << 3) | base.lo());
        self.emit_i32(disp);
    }

    /// `*(i64*)(base + disp32) = src`. `base` must not be `Rsp`/`R12`.
    fn store_mem(&mut self, base: Reg, disp: i32, src: Reg) {
        self.rex(true, src.hi(), 0, base.hi());
        self.code.push(0x89);
        self.code.push(0x80 | (src.lo() << 3) | base.lo());
        self.emit_i32(disp);
    }

    /// `*(i64*)(base + disp32) = sext32(imm)`.
    fn store_mem_imm32(&mut self, base: Reg, disp: i32, imm: i32) {
        self.rex(true, 0, 0, base.hi());
        self.code.push(0xC7);
        self.code.push(0x80 | base.lo());
        self.emit_i32(disp);
        self.emit_i32(imm);
    }

    #[allow(dead_code)]
    /// `dst = *(i64*)(base + idx * 8)`. `base` must not be `Rsp`/`R12`; `idx` must not be `Rsp`.
    fn load_scaled8(&mut self, dst: Reg, base: Reg, idx: Reg) {
        self.rex(true, dst.hi(), idx.hi(), base.hi());
        self.code.push(0x8B);
        if base.lo() == 5 {
            self.code.push(0x44 | (dst.lo() << 3));
            self.code.push(0xC0 | (idx.lo() << 3) | base.lo());
            self.code.push(0x00);
        } else {
            self.code.push(0x04 | (dst.lo() << 3));
            self.code.push(0xC0 | (idx.lo() << 3) | base.lo());
        }
    }

    #[allow(dead_code)]
    /// `*(i64*)(base + idx * 8) = src`.
    fn store_scaled8(&mut self, base: Reg, idx: Reg, src: Reg) {
        self.rex(true, src.hi(), idx.hi(), base.hi());
        self.code.push(0x89);
        if base.lo() == 5 {
            self.code.push(0x44 | (src.lo() << 3));
            self.code.push(0xC0 | (idx.lo() << 3) | base.lo());
            self.code.push(0x00);
        } else {
            self.code.push(0x04 | (src.lo() << 3));
            self.code.push(0xC0 | (idx.lo() << 3) | base.lo());
        }
    }

    fn lea_rsp(&mut self, dst: Reg, disp: i32) {
        self.rex(true, dst.hi(), 0, 0);
        self.code.push(0x8D);
        self.code.push(0x84 | (dst.lo() << 3));
        self.code.push(0x24);
        self.emit_i32(disp);
    }

    fn add_ri32(&mut self, dst: Reg, imm: i32) {
        self.rex(true, 0, 0, dst.hi());
        self.code.push(0x81);
        self.code.push(0xC0 | dst.lo());
        self.emit_i32(imm);
    }

    fn sub_ri32(&mut self, dst: Reg, imm: i32) {
        self.rex(true, 0, 0, dst.hi());
        self.code.push(0x81);
        self.code.push(0xE8 | dst.lo());
        self.emit_i32(imm);
    }

    fn add_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, src.hi(), 0, dst.hi());
        self.code.push(0x01);
        self.modrm_reg(src, dst);
    }

    fn sub_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, src.hi(), 0, dst.hi());
        self.code.push(0x29);
        self.modrm_reg(src, dst);
    }

    fn imul_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, dst.hi(), 0, src.hi());
        self.code.push(0x0F);
        self.code.push(0xAF);
        self.modrm_reg(dst, src);
    }

    fn cqo(&mut self) {
        self.rex(true, 0, 0, 0);
        self.code.push(0x99);
    }

    fn idiv_r(&mut self, divisor: Reg) {
        self.rex(true, 0, 0, divisor.hi());
        self.code.push(0xF7);
        self.code.push(0xF8 | divisor.lo());
    }

    fn neg_r(&mut self, r: Reg) {
        self.rex(true, 0, 0, r.hi());
        self.code.push(0xF7);
        self.code.push(0xD8 | r.lo());
    }

    fn and_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, src.hi(), 0, dst.hi());
        self.code.push(0x21);
        self.modrm_reg(src, dst);
    }

    fn or_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, src.hi(), 0, dst.hi());
        self.code.push(0x09);
        self.modrm_reg(src, dst);
    }

    fn xor_rr(&mut self, dst: Reg, src: Reg) {
        self.rex(true, src.hi(), 0, dst.hi());
        self.code.push(0x31);
        self.modrm_reg(src, dst);
    }

    fn shl_cl(&mut self, dst: Reg) {
        self.rex(true, 0, 0, dst.hi());
        self.code.push(0xD3);
        self.code.push(0xE0 | dst.lo());
    }

    fn sar_cl(&mut self, dst: Reg) {
        self.rex(true, 0, 0, dst.hi());
        self.code.push(0xD3);
        self.code.push(0xF8 | dst.lo());
    }

    fn cmp_rr(&mut self, a: Reg, b: Reg) {
        self.rex(true, b.hi(), 0, a.hi());
        self.code.push(0x39);
        self.modrm_reg(b, a);
    }

    fn cmp_ri32(&mut self, a: Reg, imm: i32) {
        self.rex(true, 0, 0, a.hi());
        self.code.push(0x81);
        self.code.push(0xF8 | a.lo());
        self.emit_i32(imm);
    }

    fn test_rr(&mut self, a: Reg, b: Reg) {
        self.rex(true, b.hi(), 0, a.hi());
        self.code.push(0x85);
        self.modrm_reg(b, a);
    }

    /// Writes 0 or 1 to zero-extended `dst` according to `cc`.
    fn setcc(&mut self, cc: Cc, dst: Reg) {
        if dst.hi() != 0 || dst as u8 >= 4 {
            self.rex(false, 0, 0, dst.hi());
        }
        self.code.push(0x0F);
        self.code.push(0x90 + cc as u8);
        self.code.push(0xC0 | dst.lo());
        // movzx dst, dst_lo (zero upper 56 bits)
        self.rex(true, dst.hi(), 0, dst.hi());
        self.code.push(0x0F);
        self.code.push(0xB6);
        self.modrm_reg(dst, dst);
    }

    fn jmp(&mut self, l: Label) {
        self.code.push(0xE9);
        let off = self.code.len();
        self.emit_i32(0);
        self.fixups.push((off, l));
    }

    fn jcc(&mut self, cc: Cc, l: Label) {
        self.code.push(0x0F);
        self.code.push(0x80 + cc as u8);
        let off = self.code.len();
        self.emit_i32(0);
        self.fixups.push((off, l));
    }

    fn call_label(&mut self, l: Label) {
        self.code.push(0xE8);
        let off = self.code.len();
        self.emit_i32(0);
        self.fixups.push((off, l));
    }
}

// ============================================================================
// Frame & Deopt ABI Context Layout
// ============================================================================
// Inside entry wrapper, `R15 == RBP`:
//   [r15 -  8] = out_tags:   *mut i64
//   [r15 - 16] = out_vals:   *mut i64
//   [r15 - 24] = poll_ptr:   *mut u64
//   [r15 - 32] = poll_limit: u64
//   [r15 - 40] = max_depth:  u64
//   [r15 - 48] = out_res:    *mut JitExecResult
// Inside `inner` (callee-saved slots ptr = `RBX`, context ptr = `R15`, `R14` = cur_depth):
//   [rbx + s*8] = slot s (`i64`)
//   `inner` return convention:
//     RDX = 0 => normal RETURN: RAX = ret_bits, RCX = ret_tag
//     RDX = 1 => DEOPT (innermost caller re-spills its own frame; entry receives
//                outermost spilled `out_tags`/`out_vals` + RAX = deopt_id)

const CTX_OUT_TAGS: i32 = -48;
const CTX_OUT_VALS: i32 = -56;
const CTX_POLL_PTR: i32 = -64;
const CTX_POLL_LIM: i32 = -72;
const CTX_MAX_DEPTH: i32 = -80;
const CTX_OUT_RES: i32 = -88;

#[inline]
fn slot_off(s: usize) -> i32 {
    (s as i32) * 8
}

struct DeoptSpec {
    label: Label,
    orig_ip: u32,
    live_slots: u16,
    restore_callee: Option<(u16, u16)>,
    target_pc: Option<u32>,
    write_mask: u64,
    spill_bool_mask: u64,
}

fn emit_poll_check(a: &mut Asm, poll_deopt: Label) {
    a.load_mem(Reg::R10, Reg::R15, CTX_POLL_PTR);
    // *poll_ptr += 1
    a.load_mem(Reg::R11, Reg::R10, 0);
    a.add_ri32(Reg::R11, 1);
    a.store_mem(Reg::R10, 0, Reg::R11);
    a.load_mem(Reg::R10, Reg::R15, CTX_POLL_LIM);
    a.cmp_rr(Reg::R11, Reg::R10);
    a.jcc(Cc::Ae, poll_deopt);
}

fn emit_bin_i64(a: &mut Asm, bk: BinKind, lhs: Reg, rhs: Reg, deopt_lbl: Label) {
    match bk {
        BinKind::Add => {
            a.add_rr(lhs, rhs);
            a.jcc(Cc::O, deopt_lbl);
        }
        BinKind::Sub => {
            a.sub_rr(lhs, rhs);
            a.jcc(Cc::O, deopt_lbl);
        }
        BinKind::Mul => {
            a.imul_rr(lhs, rhs);
            a.jcc(Cc::O, deopt_lbl);
        }
        BinKind::Div | BinKind::Mod => {
            // Check rhs == 0
            a.test_rr(rhs, rhs);
            a.jcc(Cc::E, deopt_lbl);
            // Check lhs == i64::MIN && rhs == -1 -> deopt (avoids #DE in both Div and Mod)
            let ok = a.new_label();
            a.cmp_ri32(rhs, -1);
            a.jcc(Cc::Ne, ok);
            a.mov_ri64(Reg::R11, i64::MIN);
            a.cmp_rr(lhs, Reg::R11);
            a.jcc(Cc::E, deopt_lbl);
            a.bind(ok);
            a.mov_rr(Reg::Rax, lhs);
            a.cqo();
            a.idiv_r(rhs);
            let out = if matches!(bk, BinKind::Div) {
                Reg::Rax
            } else {
                Reg::Rdx
            };
            if out != lhs {
                a.mov_rr(lhs, out);
            }
        }
    }
}

fn emit_cmp_jump(a: &mut Asm, cmp: CmpKind, is_jtrue: bool, lhs: Reg, rhs: Reg, target_lbl: Label) {
    a.cmp_rr(lhs, rhs);
    let mut cc = Cc::from_cmp(cmp);
    if !is_jtrue {
        cc = cc.invert();
    }
    a.jcc(cc, target_lbl);
}

fn emit_deopt_handlers(
    a: &mut Asm,
    deopt_specs: &[DeoptSpec],
    deopt_ret_lbl: Label,
    is_osr: bool,
    header_depth: usize,
) -> Vec<JitDeoptPoint> {
    let mut points = Vec::with_capacity(deopt_specs.len());
    for (id, spec) in deopt_specs.iter().enumerate() {
        a.bind(spec.label);
        a.load_mem(Reg::R10, Reg::R15, CTX_OUT_TAGS);
        a.load_mem(Reg::R11, Reg::R15, CTX_OUT_VALS);
        let live = spec.live_slots as usize;
        for s in 0..live {
            let need_write =
                !is_osr || s >= header_depth || (s < 64 && (spec.write_mask & (1u64 << s)) != 0);
            if !need_write {
                continue;
            }
            let tag = if s < 64 && (spec.spill_bool_mask & (1u64 << s)) != 0 {
                JIT_TAG_BOOL
            } else {
                JIT_TAG_INT
            };
            a.mov_ri64(Reg::Rax, tag);
            a.store_mem(Reg::R10, slot_off(s), Reg::Rax);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(s));
            a.store_mem(Reg::R11, slot_off(s), Reg::Rax);
        }
        a.mov_ri64(Reg::Rax, id as i64);
        a.jmp(deopt_ret_lbl);
        points.push(JitDeoptPoint {
            orig_ip: spec.orig_ip,
            live_slots: spec.live_slots,
            restore_callee: spec.restore_callee,
            target_pc: spec.target_pc,
        });
    }
    points
}

#[allow(dead_code)]
#[derive(Clone, Copy)]
struct CallSiteHint {
    is_self: bool,
    bitwise_kind: Option<u8>,
    argc: usize,
    gidx: u16,
    gg_pc: usize,
}

#[allow(clippy::too_many_arguments)]
fn emit_instruction(
    a: &mut Asm,
    chunk: &Chunk,
    dec: &DecodedChunk,
    pc: usize,
    depth: usize,
    is_header_pc: usize,
    pc_labels: &[Label],
    skip_getglobal: &[bool],
    call_hints: &[Option<CallSiteHint>],
    self_fast_lbl: Option<Label>,
    ret_lbl: Label,
    _deopt_lbl: Label,
    is_bool_stack: &mut Vec<bool>,
    deopt_specs: &mut Vec<DeoptSpec>,
    restore_callee_for_pc: Option<(u16, u16)>,
    end_pc_excl: Option<usize>,
    exit_deopts: &HashMap<usize, Label>,
) -> Option<()> {
    let inst = dec.insts[pc];
    let orig_ip = inst.orig_ip;

    let mut mk_deopt = |a: &mut Asm, live: usize, rc: Option<(u16, u16)>, mask: u64| -> Label {
        let lbl = a.new_label();
        deopt_specs.push(DeoptSpec {
            label: lbl,
            orig_ip,
            live_slots: live as u16,
            restore_callee: rc,
            target_pc: None,
            write_mask: u64::MAX,
            spill_bool_mask: mask,
        });
        lbl
    };

    let bool_mask_now = |bs: &[bool]| -> u64 {
        let mut m = 0u64;
        for (i, &b) in bs.iter().enumerate().take(64) {
            if b {
                m |= 1u64 << i;
            }
        }
        m
    };

    let jump_target_lbl = |t: usize| -> Label {
        if let Some(limit) = end_pc_excl {
            if t < is_header_pc || t >= limit {
                return exit_deopts[&t];
            }
        }
        pc_labels[t]
    };

    match inst.op {
        DecodedOp::IntConst => {
            let v = dec.int_consts[inst.a as usize];
            a.mov_ri64(Reg::Rax, v);
            a.store_mem(Reg::Rbx, slot_off(depth), Reg::Rax);
            is_bool_stack.push(false);
        }
        DecodedOp::Const => match chunk.constants.get(inst.a as usize) {
            Some(Value::Int(v)) => {
                a.mov_ri64(Reg::Rax, *v);
                a.store_mem(Reg::Rbx, slot_off(depth), Reg::Rax);
                is_bool_stack.push(false);
            }
            Some(Value::Bool(b)) => {
                a.mov_ri64(Reg::Rax, i64::from(*b));
                a.store_mem(Reg::Rbx, slot_off(depth), Reg::Rax);
                is_bool_stack.push(true);
            }
            _ => return None,
        },
        DecodedOp::True => {
            a.mov_ri64(Reg::Rax, 1);
            a.store_mem(Reg::Rbx, slot_off(depth), Reg::Rax);
            is_bool_stack.push(true);
        }
        DecodedOp::False => {
            a.mov_ri64(Reg::Rax, 0);
            a.store_mem(Reg::Rbx, slot_off(depth), Reg::Rax);
            is_bool_stack.push(true);
        }
        DecodedOp::Null => return None,
        DecodedOp::GetGlobal => {
            if !skip_getglobal[pc] {
                return None;
            }
            // Pushed logically as an elided callee slot (`0`).
            a.store_mem_imm32(Reg::Rbx, slot_off(depth), 0);
            is_bool_stack.push(false);
        }
        DecodedOp::GetLocal => {
            let src = inst.a as usize;
            if *is_bool_stack.get(src)? {
                return None;
            }
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(src));
            a.store_mem(Reg::Rbx, slot_off(depth), Reg::Rax);
            is_bool_stack.push(false);
        }
        DecodedOp::SetLocal => {
            let dst = inst.a as usize;
            if *is_bool_stack.last()? {
                return None;
            }
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(depth - 1));
            a.store_mem(Reg::Rbx, slot_off(dst), Reg::Rax);
        }
        DecodedOp::SetLocalPop => {
            let dst = inst.a as usize;
            if is_bool_stack.pop()? {
                return None;
            }
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(depth - 1));
            a.store_mem(Reg::Rbx, slot_off(dst), Reg::Rax);
        }
        DecodedOp::ConstSetLocal => {
            let dst = inst.a as usize;
            let val = if inst.ext != u16::MAX {
                dec.int_consts[inst.ext as usize]
            } else if let Some(Value::Int(v)) = chunk.constants.get(inst.b as usize) {
                *v
            } else {
                return None;
            };
            a.mov_ri64(Reg::Rax, val);
            a.store_mem(Reg::Rbx, slot_off(dst), Reg::Rax);
        }
        DecodedOp::AddLocalConst | DecodedOp::SubLocalConst => {
            let dst = inst.a as usize;
            let src = inst.b as usize;
            let c = dec.int_consts[inst.c as usize];
            let mask = bool_mask_now(is_bool_stack);
            let dl = mk_deopt(a, depth, restore_callee_for_pc, mask);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(src));
            a.mov_ri64(Reg::Rcx, c);
            let bk = if matches!(inst.op, DecodedOp::AddLocalConst) {
                BinKind::Add
            } else {
                BinKind::Sub
            };
            emit_bin_i64(a, bk, Reg::Rax, Reg::Rcx, dl);
            a.store_mem(Reg::Rbx, slot_off(dst), Reg::Rax);
        }
        DecodedOp::AddLocalConstPush | DecodedOp::SubLocalConstPush => {
            let src = inst.a as usize;
            let c = dec.int_consts[inst.b as usize];
            let mask = bool_mask_now(is_bool_stack);
            let dl = mk_deopt(a, depth, restore_callee_for_pc, mask);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(src));
            a.mov_ri64(Reg::Rcx, c);
            let bk = if matches!(inst.op, DecodedOp::AddLocalConstPush) {
                BinKind::Add
            } else {
                BinKind::Sub
            };
            emit_bin_i64(a, bk, Reg::Rax, Reg::Rcx, dl);
            a.store_mem(Reg::Rbx, slot_off(depth), Reg::Rax);
            is_bool_stack.push(false);
        }
        DecodedOp::BinLocalConstPush => {
            let src = inst.a as usize;
            let c = dec.int_consts[inst.b as usize];
            let bk = BinKind::from_u8(inst.aux);
            let mask = bool_mask_now(is_bool_stack);
            let dl = mk_deopt(a, depth, restore_callee_for_pc, mask);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(src));
            a.mov_ri64(Reg::Rcx, c);
            emit_bin_i64(a, bk, Reg::Rax, Reg::Rcx, dl);
            a.store_mem(Reg::Rbx, slot_off(depth), Reg::Rax);
            is_bool_stack.push(false);
        }
        DecodedOp::BinConstPush => {
            if *is_bool_stack.last()? {
                return None;
            }
            let c = dec.int_consts[inst.a as usize];
            let bk = BinKind::from_u8(inst.aux);
            let mask = bool_mask_now(is_bool_stack);
            let dl = mk_deopt(a, depth, restore_callee_for_pc, mask);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(depth - 1));
            a.mov_ri64(Reg::Rcx, c);
            emit_bin_i64(a, bk, Reg::Rax, Reg::Rcx, dl);
            a.store_mem(Reg::Rbx, slot_off(depth - 1), Reg::Rax);
        }
        DecodedOp::BinOpLocal2Set => {
            let dst = inst.a as usize;
            let sa = inst.b as usize;
            let sb = inst.c as usize;
            let bk = BinKind::from_u8(inst.aux);
            let mask = bool_mask_now(is_bool_stack);
            let dl = mk_deopt(a, depth, restore_callee_for_pc, mask);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(sa));
            a.load_mem(Reg::Rcx, Reg::Rbx, slot_off(sb));
            emit_bin_i64(a, bk, Reg::Rax, Reg::Rcx, dl);
            a.store_mem(Reg::Rbx, slot_off(dst), Reg::Rax);
        }
        DecodedOp::Dup => {
            let b = *is_bool_stack.last()?;
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(depth - 1));
            a.store_mem(Reg::Rbx, slot_off(depth), Reg::Rax);
            is_bool_stack.push(b);
        }
        DecodedOp::Dup2 => {
            let b0 = is_bool_stack[depth - 2];
            let b1 = is_bool_stack[depth - 1];
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(depth - 2));
            a.load_mem(Reg::Rcx, Reg::Rbx, slot_off(depth - 1));
            a.store_mem(Reg::Rbx, slot_off(depth), Reg::Rax);
            a.store_mem(Reg::Rbx, slot_off(depth + 1), Reg::Rcx);
            is_bool_stack.push(b0);
            is_bool_stack.push(b1);
        }
        DecodedOp::Pop => {
            is_bool_stack.pop()?;
        }
        DecodedOp::Neg => {
            if *is_bool_stack.last()? {
                return None;
            }
            let mask = bool_mask_now(is_bool_stack);
            let dl = mk_deopt(a, depth, restore_callee_for_pc, mask);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(depth - 1));
            a.neg_r(Reg::Rax);
            a.jcc(Cc::O, dl);
            a.store_mem(Reg::Rbx, slot_off(depth - 1), Reg::Rax);
        }
        DecodedOp::Not => {
            let _ = is_bool_stack.pop()?;
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(depth - 1));
            a.test_rr(Reg::Rax, Reg::Rax);
            a.setcc(Cc::E, Reg::Rax);
            a.store_mem(Reg::Rbx, slot_off(depth - 1), Reg::Rax);
            is_bool_stack.push(true);
        }
        DecodedOp::Truthy => {
            let _ = is_bool_stack.pop()?;
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(depth - 1));
            a.test_rr(Reg::Rax, Reg::Rax);
            a.setcc(Cc::Ne, Reg::Rax);
            a.store_mem(Reg::Rbx, slot_off(depth - 1), Reg::Rax);
            is_bool_stack.push(true);
        }
        DecodedOp::Add | DecodedOp::Sub | DecodedOp::Mul | DecodedOp::Div | DecodedOp::Mod => {
            let b_rhs = is_bool_stack.pop()?;
            let b_lhs = is_bool_stack.pop()?;
            if b_lhs || b_rhs {
                return None;
            }
            let bk = match inst.op {
                DecodedOp::Add => BinKind::Add,
                DecodedOp::Sub => BinKind::Sub,
                DecodedOp::Mul => BinKind::Mul,
                DecodedOp::Div => BinKind::Div,
                _ => BinKind::Mod,
            };
            let mask = bool_mask_now(is_bool_stack);
            let dl = mk_deopt(a, depth, restore_callee_for_pc, mask);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(depth - 2));
            a.load_mem(Reg::Rcx, Reg::Rbx, slot_off(depth - 1));
            emit_bin_i64(a, bk, Reg::Rax, Reg::Rcx, dl);
            a.store_mem(Reg::Rbx, slot_off(depth - 2), Reg::Rax);
            is_bool_stack.push(false);
        }
        DecodedOp::Equal
        | DecodedOp::NotEqual
        | DecodedOp::Less
        | DecodedOp::LessEq
        | DecodedOp::Greater
        | DecodedOp::GreaterEq => {
            let b_rhs = is_bool_stack.pop()?;
            let b_lhs = is_bool_stack.pop()?;
            if b_lhs != b_rhs {
                return None;
            }
            let cmp = match inst.op {
                DecodedOp::Equal => CmpKind::Eq,
                DecodedOp::NotEqual => CmpKind::Ne,
                DecodedOp::Less => CmpKind::Lt,
                DecodedOp::LessEq => CmpKind::Le,
                DecodedOp::Greater => CmpKind::Gt,
                _ => CmpKind::Ge,
            };
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(depth - 2));
            a.load_mem(Reg::Rcx, Reg::Rbx, slot_off(depth - 1));
            a.cmp_rr(Reg::Rax, Reg::Rcx);
            a.setcc(Cc::from_cmp(cmp), Reg::Rax);
            a.store_mem(Reg::Rbx, slot_off(depth - 2), Reg::Rax);
            is_bool_stack.push(true);
        }
        DecodedOp::Jump => {
            let target = inst.d as usize;
            if target <= pc {
                let mask = bool_mask_now(is_bool_stack);
                let pd = mk_deopt(a, depth, None, mask);
                emit_poll_check(a, pd);
            }
            a.jmp(jump_target_lbl(target));
        }
        DecodedOp::Loop => {
            let target = inst.d as usize;
            let mask = bool_mask_now(is_bool_stack);
            let pd = mk_deopt(a, depth, None, mask);
            emit_poll_check(a, pd);
            a.jmp(jump_target_lbl(target));
        }
        DecodedOp::JumpIfFalse | DecodedOp::JumpIfTrue => {
            is_bool_stack.pop()?;
            let target = inst.d as usize;
            let jtrue = matches!(inst.op, DecodedOp::JumpIfTrue);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(depth - 1));
            a.test_rr(Reg::Rax, Reg::Rax);
            let cc = if jtrue { Cc::Ne } else { Cc::E };
            if target <= pc {
                let fall = a.new_label();
                a.jcc(cc.invert(), fall);
                let mask = bool_mask_now(is_bool_stack);
                let pd = mk_deopt(a, depth - 1, None, mask);
                emit_poll_check(a, pd);
                a.jmp(jump_target_lbl(target));
                a.bind(fall);
            } else {
                a.jcc(cc, jump_target_lbl(target));
            }
        }
        DecodedOp::CmpJumpLocal2 => {
            let is_jtrue = (inst.aux & 1) != 0;
            let cmp = CmpKind::from_u8(inst.aux >> 1);
            let target = inst.d as usize;
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(inst.a as usize));
            a.load_mem(Reg::Rcx, Reg::Rbx, slot_off(inst.b as usize));
            if target <= pc {
                let fall = a.new_label();
                emit_cmp_jump(a, cmp, !is_jtrue, Reg::Rax, Reg::Rcx, fall);
                let mask = bool_mask_now(is_bool_stack);
                let pd = mk_deopt(a, depth, None, mask);
                emit_poll_check(a, pd);
                a.jmp(jump_target_lbl(target));
                a.bind(fall);
            } else {
                emit_cmp_jump(
                    a,
                    cmp,
                    is_jtrue,
                    Reg::Rax,
                    Reg::Rcx,
                    jump_target_lbl(target),
                );
            }
        }
        DecodedOp::CmpJumpLocalConst => {
            let is_jtrue = (inst.aux & 1) != 0;
            let cmp = CmpKind::from_u8(inst.aux >> 1);
            let b = dec.int_consts[inst.b as usize];
            let target = inst.d as usize;
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(inst.a as usize));
            a.mov_ri64(Reg::Rcx, b);
            if target <= pc {
                let fall = a.new_label();
                emit_cmp_jump(a, cmp, !is_jtrue, Reg::Rax, Reg::Rcx, fall);
                let mask = bool_mask_now(is_bool_stack);
                let pd = mk_deopt(a, depth, None, mask);
                emit_poll_check(a, pd);
                a.jmp(jump_target_lbl(target));
                a.bind(fall);
            } else {
                emit_cmp_jump(
                    a,
                    cmp,
                    is_jtrue,
                    Reg::Rax,
                    Reg::Rcx,
                    jump_target_lbl(target),
                );
            }
        }
        DecodedOp::IncCmpJumpLocal => {
            let slot = inst.a as usize;
            let step = dec.int_consts[inst.b as usize];
            let lim_is_const = (inst.aux & 1) != 0;
            let is_jtrue = (inst.aux & 2) != 0;
            let cmp = CmpKind::from_u8(inst.aux >> 2);
            let pops = inst.ext as usize;
            for _ in 0..pops {
                is_bool_stack.pop()?;
            }
            let next_depth = depth - pops;
            let mask = bool_mask_now(is_bool_stack);
            let dl = mk_deopt(a, depth, restore_callee_for_pc, mask);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(slot));
            a.mov_ri64(Reg::Rcx, step);
            emit_bin_i64(a, BinKind::Add, Reg::Rax, Reg::Rcx, dl);
            if lim_is_const {
                let lim = dec.int_consts[inst.c as usize];
                a.mov_ri64(Reg::Rcx, lim);
            } else if inst.c as usize == slot {
                a.mov_rr(Reg::Rcx, Reg::Rax);
            } else {
                a.load_mem(Reg::Rcx, Reg::Rbx, slot_off(inst.c as usize));
            }
            a.store_mem(Reg::Rbx, slot_off(slot), Reg::Rax);
            let target = inst.d as usize;
            if target <= pc {
                let fall = a.new_label();
                emit_cmp_jump(a, cmp, !is_jtrue, Reg::Rax, Reg::Rcx, fall);
                let pd = mk_deopt(a, next_depth, None, mask);
                emit_poll_check(a, pd);
                a.jmp(jump_target_lbl(target));
                a.bind(fall);
            } else {
                emit_cmp_jump(
                    a,
                    cmp,
                    is_jtrue,
                    Reg::Rax,
                    Reg::Rcx,
                    jump_target_lbl(target),
                );
            }
        }
        DecodedOp::AddLocalIncCmpJump => {
            let sum_slot = inst.a as usize;
            let idx_slot = inst.b as usize;
            let lim_is_const = (inst.aux & 1) != 0;
            let is_jtrue = (inst.aux & 2) != 0;
            let cmp = CmpKind::from_u8(inst.aux >> 2);
            let mask = bool_mask_now(is_bool_stack);
            let dl = mk_deopt(a, depth, restore_callee_for_pc, mask);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(sum_slot));
            a.load_mem(Reg::Rcx, Reg::Rbx, slot_off(idx_slot));
            a.mov_rr(Reg::R8, Reg::Rcx);
            a.add_rr(Reg::Rax, Reg::Rcx);
            a.jcc(Cc::O, dl);
            a.mov_ri64(Reg::R9, 1);
            a.add_rr(Reg::R8, Reg::R9);
            a.jcc(Cc::O, dl);
            if lim_is_const {
                a.mov_ri64(Reg::Rcx, dec.int_consts[inst.c as usize]);
            } else if inst.c as usize == sum_slot {
                a.mov_rr(Reg::Rcx, Reg::Rax);
            } else if inst.c as usize == idx_slot {
                a.mov_rr(Reg::Rcx, Reg::R8);
            } else {
                a.load_mem(Reg::Rcx, Reg::Rbx, slot_off(inst.c as usize));
            }
            a.store_mem(Reg::Rbx, slot_off(sum_slot), Reg::Rax);
            a.store_mem(Reg::Rbx, slot_off(idx_slot), Reg::R8);
            let target = inst.d as usize;
            if target <= pc {
                let fall = a.new_label();
                emit_cmp_jump(a, cmp, !is_jtrue, Reg::R8, Reg::Rcx, fall);
                let pd = mk_deopt(a, depth, None, mask);
                emit_poll_check(a, pd);
                a.jmp(jump_target_lbl(target));
                a.bind(fall);
            } else {
                emit_cmp_jump(a, cmp, is_jtrue, Reg::R8, Reg::Rcx, jump_target_lbl(target));
            }
        }
        DecodedOp::IncMulCmpJumpLocal => {
            let slot = inst.a as usize;
            let step = dec.int_consts[inst.b as usize];
            let lim_slot = inst.c as usize;
            let is_jtrue = inst.aux != 0;
            let pops = inst.ext as usize;
            for _ in 0..pops {
                is_bool_stack.pop()?;
            }
            let next_depth = depth - pops;
            let mask = bool_mask_now(is_bool_stack);
            let dl = mk_deopt(a, depth, restore_callee_for_pc, mask);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(slot));
            a.mov_ri64(Reg::Rcx, step);
            emit_bin_i64(a, BinKind::Add, Reg::Rax, Reg::Rcx, dl);
            a.mov_rr(Reg::R8, Reg::Rax);
            a.imul_rr(Reg::R8, Reg::R8);
            a.jcc(Cc::O, dl);
            if lim_slot == slot {
                a.mov_rr(Reg::Rcx, Reg::Rax);
            } else {
                a.load_mem(Reg::Rcx, Reg::Rbx, slot_off(lim_slot));
            }
            a.store_mem(Reg::Rbx, slot_off(slot), Reg::Rax);
            let target = inst.d as usize;
            if target <= pc {
                let fall = a.new_label();
                emit_cmp_jump(a, CmpKind::Le, !is_jtrue, Reg::R8, Reg::Rcx, fall);
                let pd = mk_deopt(a, next_depth, None, mask);
                emit_poll_check(a, pd);
                a.jmp(jump_target_lbl(target));
                a.bind(fall);
            } else {
                emit_cmp_jump(
                    a,
                    CmpKind::Le,
                    is_jtrue,
                    Reg::R8,
                    Reg::Rcx,
                    jump_target_lbl(target),
                );
            }
        }
        DecodedOp::MulCmpJumpLocal3 => {
            let is_jtrue = inst.aux != 0;
            let mask = bool_mask_now(is_bool_stack);
            let dl = mk_deopt(a, depth, restore_callee_for_pc, mask);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(inst.a as usize));
            a.load_mem(Reg::Rcx, Reg::Rbx, slot_off(inst.b as usize));
            a.imul_rr(Reg::Rax, Reg::Rcx);
            a.jcc(Cc::O, dl);
            a.load_mem(Reg::Rcx, Reg::Rbx, slot_off(inst.c as usize));
            let target = inst.d as usize;
            if target <= pc {
                let fall = a.new_label();
                emit_cmp_jump(a, CmpKind::Le, !is_jtrue, Reg::Rax, Reg::Rcx, fall);
                let pd = mk_deopt(a, depth, None, mask);
                emit_poll_check(a, pd);
                a.jmp(jump_target_lbl(target));
                a.bind(fall);
            } else {
                emit_cmp_jump(
                    a,
                    CmpKind::Le,
                    is_jtrue,
                    Reg::Rax,
                    Reg::Rcx,
                    jump_target_lbl(target),
                );
            }
        }
        DecodedOp::ModEqZeroJump => {
            let is_jtrue = (inst.aux & 1) != 0;
            let is_ne = (inst.aux & 2) != 0;
            let k = dec.int_consts[inst.c as usize];
            let mask = bool_mask_now(is_bool_stack);
            let dl = mk_deopt(a, depth, restore_callee_for_pc, mask);
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(inst.a as usize));
            a.load_mem(Reg::Rcx, Reg::Rbx, slot_off(inst.b as usize));
            emit_bin_i64(a, BinKind::Mod, Reg::Rax, Reg::Rcx, dl);
            a.mov_ri64(Reg::Rcx, k);
            let cmp = if is_ne { CmpKind::Ne } else { CmpKind::Eq };
            let target = inst.d as usize;
            if target <= pc {
                let fall = a.new_label();
                emit_cmp_jump(a, cmp, !is_jtrue, Reg::Rax, Reg::Rcx, fall);
                let pd = mk_deopt(a, depth, None, mask);
                emit_poll_check(a, pd);
                a.jmp(jump_target_lbl(target));
                a.bind(fall);
            } else {
                emit_cmp_jump(
                    a,
                    cmp,
                    is_jtrue,
                    Reg::Rax,
                    Reg::Rcx,
                    jump_target_lbl(target),
                );
            }
        }
        DecodedOp::Call => {
            let hint = call_hints[pc]?;
            let argc = hint.argc;
            if is_bool_stack.len() < argc + 1 {
                return None;
            }
            for _ in 0..argc {
                if is_bool_stack.pop()? {
                    return None;
                }
            }
            let _ = is_bool_stack.pop()?; // popped callee placeholder
            if let Some(kind) = hint.bitwise_kind {
                let lhs = Reg::Rax;
                let rhs = Reg::Rcx;
                a.load_mem(lhs, Reg::Rbx, slot_off(depth - 2));
                a.load_mem(rhs, Reg::Rbx, slot_off(depth - 1));
                match kind {
                    0 => a.and_rr(lhs, rhs),
                    1 => a.or_rr(lhs, rhs),
                    2 => a.xor_rr(lhs, rhs),
                    3 => {
                        a.shl_cl(lhs);
                    }
                    _ => {
                        a.sar_cl(lhs);
                    }
                }
                a.store_mem(Reg::Rbx, slot_off(depth - 2), lhs);
                is_bool_stack.push(false);
            } else if hint.is_self {
                let callee_slot = (depth - 1 - argc) as u16;
                let target_lbl = self_fast_lbl?;
                let arg_regs = [Reg::Rdi, Reg::Rsi, Reg::Rdx, Reg::Rcx, Reg::R8, Reg::R9];
                if argc > arg_regs.len() {
                    return None;
                }
                let mask = bool_mask_now(is_bool_stack);
                let dl = mk_deopt(a, depth, Some((callee_slot, hint.gidx)), mask);
                for (i, &r) in arg_regs.iter().enumerate().take(argc) {
                    a.load_mem(r, Reg::Rbx, slot_off(depth - argc + i));
                }
                // R13 holds current `depth` in self_fast; pass depth + 1 in R10? Actually pass via R14+1.
                // Check depth + 1 >= max_depth and poll_counter before call.
                a.mov_rr(Reg::R10, Reg::R14);
                a.add_ri32(Reg::R10, 1);
                a.load_mem(Reg::R11, Reg::R15, CTX_MAX_DEPTH);
                a.cmp_rr(Reg::R10, Reg::R11);
                a.jcc(Cc::Ae, dl);
                emit_poll_check(a, dl);
                // Pass new depth in R14 (caller saves R14 across self_fast? No, inner saves/restores R14!).
                a.push(Reg::R14);
                a.push(Reg::R14); // keep stack 16-byte aligned before call!
                a.mov_rr(Reg::R14, Reg::R10);
                a.call_label(target_lbl);
                a.pop(Reg::R14);
                a.pop(Reg::R14);
                // RDX != 0 -> child deopted! Re-spill our OWN frame for THIS Call site and unwind.
                a.test_rr(Reg::Rdx, Reg::Rdx);
                a.jcc(Cc::Ne, dl);
                a.store_mem(Reg::Rbx, slot_off(depth - 1 - argc), Reg::Rax);
                is_bool_stack.push(false);
            } else {
                return None;
            }
        }
        DecodedOp::CallGlobal1 => {
            let target_lbl = self_fast_lbl?;
            let mask = bool_mask_now(is_bool_stack);
            let dl = mk_deopt(a, depth, None, mask);
            let arg_slot = inst.b as usize;
            a.load_mem(Reg::Rdi, Reg::Rbx, slot_off(arg_slot));
            a.mov_rr(Reg::R10, Reg::R14);
            a.add_ri32(Reg::R10, 1);
            a.load_mem(Reg::R11, Reg::R15, CTX_MAX_DEPTH);
            a.cmp_rr(Reg::R10, Reg::R11);
            a.jcc(Cc::Ae, dl);
            emit_poll_check(a, dl);
            a.push(Reg::R14);
            a.push(Reg::R14);
            a.mov_rr(Reg::R14, Reg::R10);
            a.call_label(target_lbl);
            a.pop(Reg::R14);
            a.pop(Reg::R14);
            a.test_rr(Reg::Rdx, Reg::Rdx);
            a.jcc(Cc::Ne, dl);
            a.store_mem(Reg::Rbx, slot_off(depth), Reg::Rax);
            is_bool_stack.push(false);
        }
        DecodedOp::Return => {
            let is_b = is_bool_stack.pop()?;
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(depth - 1));
            a.mov_ri64(Reg::Rcx, if is_b { JIT_TAG_BOOL } else { JIT_TAG_INT });
            a.jmp(ret_lbl);
        }
        DecodedOp::ReturnLocal => {
            a.load_mem(Reg::Rax, Reg::Rbx, slot_off(inst.a as usize));
            a.mov_ri64(Reg::Rcx, JIT_TAG_INT);
            a.jmp(ret_lbl);
        }
        DecodedOp::ReturnTrue => {
            a.mov_ri64(Reg::Rax, 1);
            a.mov_ri64(Reg::Rcx, JIT_TAG_BOOL);
            a.jmp(ret_lbl);
        }
        DecodedOp::ReturnFalse => {
            a.mov_ri64(Reg::Rax, 0);
            a.mov_ri64(Reg::Rcx, JIT_TAG_BOOL);
            a.jmp(ret_lbl);
        }
        _ => return None,
    }
    let _ = hint_unused(call_hints);
    Some(())
}

#[inline]
fn hint_unused(_: &[Option<CallSiteHint>]) {}

// ============================================================================
// Function Compilation (`compile_chunk_x86`)
// ============================================================================

pub fn compile_chunk_x86(
    chunk: &Chunk,
    dec: &DecodedChunk,
    fn_name: Option<&str>,
    arity: usize,
) -> Option<Arc<CompiledJitFn>> {
    if arity > 6 || arity > MAX_JIT_ARITY {
        return None;
    }
    let analysis = analyze_chunk(chunk, dec, fn_name, arity)?;
    let n = dec.insts.len();
    let max_slots = analysis.max_slots.max(arity).max(1);
    if max_slots > MAX_JIT_SLOTS {
        return None;
    }

    // Map `GetGlobal` skips and `Call` hints matching `analyze_chunk`.
    let mut skip_getglobal = vec![false; n];
    let mut call_hints: Vec<Option<CallSiteHint>> = vec![None; n];
    let mut callee_pos_map: HashMap<usize, (u16, u16)> = HashMap::new();
    {
        let mut pc = 0usize;
        let mut is_target = vec![false; n];
        for ins in &dec.insts {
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
            ) {
                is_target[ins.d as usize] = true;
            }
        }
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
                    let cpos = callee_stack.len().checked_sub(1 + argc)?;
                    let (gg_pc, gidx, gname) = callee_stack[cpos].clone()?;
                    callee_stack.truncate(cpos);
                    callee_stack.push(None);
                    skip_getglobal[gg_pc] = true;
                    let is_self = fn_name.is_some_and(|nm| nm == gname.as_str()) && argc == arity;
                    let bitwise_kind = if !is_self && argc == 2 {
                        bitwise_kind_of_name(&gname)
                    } else {
                        None
                    };
                    call_hints[pc] = Some(CallSiteHint {
                        is_self,
                        bitwise_kind,
                        argc,
                        gidx,
                        gg_pc,
                    });
                    if is_self {
                        callee_pos_map.insert(pc, (cpos as u16, gidx));
                    }
                }
                DecodedOp::CallGlobal1 => {
                    let gname = match chunk.constants.get(inst.a as usize) {
                        Some(Value::Str(s)) => s.as_ref(),
                        _ => return None,
                    };
                    if fn_name.is_some_and(|nm| nm == gname) && arity == 1 {
                        call_hints[pc] = Some(CallSiteHint {
                            is_self: true,
                            bitwise_kind: None,
                            argc: 1,
                            gidx: inst.a,
                            gg_pc: pc,
                        });
                    }
                }
                _ => {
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

    let mut a = Asm::new();
    let entry_lbl = a.new_label();
    let self_fast_lbl = a.new_label();
    let entry_deopt_lbl = a.new_label();
    let generic_deopt_lbl = a.new_label();

    let mut pc_labels = Vec::with_capacity(n);
    for _ in 0..n {
        pc_labels.push(a.new_label());
    }

    // ---- Public `entry_fn` wrapper (`sysv64`) ----
    a.bind(entry_lbl);
    a.push(Reg::Rbp);
    a.mov_rr(Reg::Rbp, Reg::Rsp);
    a.push(Reg::Rbx);
    a.push(Reg::R12);
    a.push(Reg::R13);
    a.push(Reg::R14);
    a.push(Reg::R15);
    // Pushes = 5*8 = 40 bytes after RBP (RSP % 16 == 8). Context block = 56 bytes -> 96 bytes (aligned to 16).
    a.sub_ri32(Reg::Rsp, 56);
    a.mov_rr(Reg::R15, Reg::Rbp);
    // Save incoming C args into CTX block
    a.store_mem(Reg::R15, CTX_OUT_TAGS, Reg::Rdx);
    a.store_mem(Reg::R15, CTX_OUT_VALS, Reg::Rcx);
    a.store_mem(Reg::R15, CTX_POLL_PTR, Reg::R8);
    a.store_mem(Reg::R15, CTX_POLL_LIM, Reg::R9);
    a.load_mem(Reg::R10, Reg::Rbp, 24); // max_depth
    a.store_mem(Reg::R15, CTX_MAX_DEPTH, Reg::R10);
    a.load_mem(Reg::R10, Reg::Rbp, 32); // out_res
    a.store_mem(Reg::R15, CTX_OUT_RES, Reg::R10);

    // Verify in_tags[0..arity] are all JIT_TAG_INT
    for i in 0..arity {
        a.load_mem(Reg::R10, Reg::Rdi, slot_off(i));
        a.cmp_ri32(Reg::R10, JIT_TAG_INT as i32);
        a.jcc(Cc::Ne, entry_deopt_lbl);
    }
    // Load incoming `depth` into R14
    a.load_mem(Reg::R14, Reg::Rbp, 16);
    // Copy in_vals[0..arity] into SysV argument registers
    let arg_regs = [Reg::Rdi, Reg::Rsi, Reg::Rdx, Reg::Rcx, Reg::R8, Reg::R9];
    // Move rsi (in_vals ptr) to r10 first so loading Rsi doesn't clobber it!
    a.mov_rr(Reg::R10, Reg::Rsi);
    for (i, &r) in arg_regs.iter().enumerate().take(arity) {
        a.load_mem(r, Reg::R10, slot_off(i));
    }
    a.call_label(self_fast_lbl);

    let wrapper_done = a.new_label();
    let wrapper_deopt = a.new_label();
    a.test_rr(Reg::Rdx, Reg::Rdx);
    a.jcc(Cc::Ne, wrapper_deopt);

    // Normal RETURN: store out_res { status=0, ret_tag=rcx, ret_bits=rax, deopt_id=0 }
    a.load_mem(Reg::R10, Reg::R15, CTX_OUT_RES);
    a.store_mem_imm32(Reg::R10, 0, JIT_STATUS_RETURN as i32);
    a.store_mem(Reg::R10, 8, Reg::Rcx);
    a.store_mem(Reg::R10, 16, Reg::Rax);
    a.store_mem_imm32(Reg::R10, 24, 0);
    a.jmp(wrapper_done);

    // DEOPT from `self_fast` (out_tags/out_vals already filled by caller/leaf)
    a.bind(wrapper_deopt);
    a.load_mem(Reg::R10, Reg::R15, CTX_OUT_RES);
    a.store_mem_imm32(Reg::R10, 0, JIT_STATUS_DEOPT as i32);
    a.store_mem_imm32(Reg::R10, 8, 0);
    a.store_mem_imm32(Reg::R10, 16, 0);
    a.store_mem(Reg::R10, 24, Reg::Rax);
    a.jmp(wrapper_done);

    // Entry type guard failure: spill raw inputs directly and report deopt_id 0
    a.bind(entry_deopt_lbl);
    a.load_mem(Reg::R10, Reg::R15, CTX_OUT_TAGS);
    a.load_mem(Reg::R11, Reg::R15, CTX_OUT_VALS);
    for i in 0..arity {
        a.load_mem(Reg::Rax, Reg::Rdi, slot_off(i));
        a.store_mem(Reg::R10, slot_off(i), Reg::Rax);
        a.load_mem(Reg::Rax, Reg::Rsi, slot_off(i));
        a.store_mem(Reg::R11, slot_off(i), Reg::Rax);
    }
    a.load_mem(Reg::R10, Reg::R15, CTX_OUT_RES);
    a.store_mem_imm32(Reg::R10, 0, JIT_STATUS_DEOPT as i32);
    a.store_mem_imm32(Reg::R10, 8, 0);
    a.store_mem_imm32(Reg::R10, 16, 0);
    a.store_mem_imm32(Reg::R10, 24, 0);

    a.bind(wrapper_done);
    a.add_ri32(Reg::Rsp, 56);
    a.pop(Reg::R15);
    a.pop(Reg::R14);
    a.pop(Reg::R13);
    a.pop(Reg::R12);
    a.pop(Reg::Rbx);
    a.pop(Reg::Rbp);
    a.ret();

    // ---- Internal `self_fast` ----
    a.bind(self_fast_lbl);
    a.push(Reg::Rbx);
    let slots_bytes = (max_slots * 8).div_ceil(16) * 16;
    a.sub_ri32(Reg::Rsp, slots_bytes as i32);
    a.lea_rsp(Reg::Rbx, 0);
    for (i, &r) in arg_regs.iter().enumerate().take(arity) {
        a.store_mem(Reg::Rbx, slot_off(i), r);
    }

    let inner_ret_lbl = a.new_label();
    let inner_deopt_lbl = a.new_label();

    let mut deopt_specs = vec![DeoptSpec {
        label: a.new_label(),
        orig_ip: dec.insts[0].orig_ip,
        live_slots: arity as u16,
        restore_callee: None,
        target_pc: None,
        write_mask: u64::MAX,
        spill_bool_mask: 0,
    }];
    // Bind dummy label 0 cleanly so fixups never fail even though entry_deopt handles id 0 directly.
    let dummy_dp0 = deopt_specs[0].label;

    // Emit instructions in PC order using the boolean stack state propagated forward.
    let mut bool_states: Vec<Option<Vec<bool>>> = vec![None; n];
    bool_states[0] = Some(vec![false; arity]);
    // Pre-propagate `is_bool_stack` across reachable blocks so every block has exact stack metadata.
    let mut wl = vec![0usize];
    while let Some(pc) = wl.pop() {
        let mut st = bool_states[pc].clone()?;
        let ins = dec.insts[pc];
        match ins.op {
            DecodedOp::IntConst
            | DecodedOp::GetGlobal
            | DecodedOp::GetLocal
            | DecodedOp::AddLocalConstPush
            | DecodedOp::SubLocalConstPush
            | DecodedOp::BinLocalConstPush
            | DecodedOp::CallGlobal1
            | DecodedOp::CallGlobalIndexGetLocal2
            | DecodedOp::Index2GetLocal3 => st.push(false),
            DecodedOp::CmpEqStrIndexLocal => {
                if (ins.aux & 2) == 0 {
                    st.push(true);
                }
            }
            DecodedOp::IndexSetLocalPop | DecodedOp::IndexSetLocalConst => {
                st.pop()?;
            }
            DecodedOp::IndexAugLocal => {
                if (ins.aux >> 3) == 0 {
                    st.pop()?;
                }
            }
            DecodedOp::Const => {
                let is_b = matches!(chunk.constants.get(ins.a as usize), Some(Value::Bool(_)));
                st.push(is_b);
            }
            DecodedOp::True | DecodedOp::False => st.push(true),
            DecodedOp::Dup => st.push(*st.last()?),
            DecodedOp::Dup2 => {
                let a0 = st[st.len() - 2];
                let a1 = st[st.len() - 1];
                st.push(a0);
                st.push(a1);
            }
            DecodedOp::Pop
            | DecodedOp::SetLocalPop
            | DecodedOp::JumpIfFalse
            | DecodedOp::JumpIfTrue => {
                st.pop()?;
            }
            DecodedOp::Not | DecodedOp::Truthy => {
                st.pop()?;
                st.push(true);
            }
            DecodedOp::Add | DecodedOp::Sub | DecodedOp::Mul | DecodedOp::Div | DecodedOp::Mod => {
                st.pop()?;
                st.pop()?;
                st.push(false);
            }
            DecodedOp::Equal
            | DecodedOp::NotEqual
            | DecodedOp::Less
            | DecodedOp::LessEq
            | DecodedOp::Greater
            | DecodedOp::GreaterEq => {
                st.pop()?;
                st.pop()?;
                st.push(true);
            }
            DecodedOp::Call => {
                for _ in 0..(ins.aux as usize + 1) {
                    st.pop()?;
                }
                st.push(false);
            }
            DecodedOp::IncCmpJumpLocal | DecodedOp::IncMulCmpJumpLocal => {
                for _ in 0..(ins.ext as usize) {
                    st.pop()?;
                }
            }
            DecodedOp::Return
            | DecodedOp::ReturnLocal
            | DecodedOp::ReturnTrue
            | DecodedOp::ReturnFalse => {
                continue;
            }
            _ => {}
        }
        let succs: Vec<usize> = match ins.op {
            DecodedOp::Jump | DecodedOp::Loop => vec![ins.d as usize],
            DecodedOp::JumpIfFalse
            | DecodedOp::JumpIfTrue
            | DecodedOp::IncCmpJumpLocal
            | DecodedOp::AddLocalIncCmpJump
            | DecodedOp::IncMulCmpJumpLocal
            | DecodedOp::CmpJumpLocal2
            | DecodedOp::CmpJumpLocalConst
            | DecodedOp::MulCmpJumpLocal3
            | DecodedOp::ModEqZeroJump => {
                let mut v = vec![ins.d as usize];
                if pc + 1 < n {
                    v.push(pc + 1);
                }
                v
            }
            _ => {
                if pc + 1 < n {
                    vec![pc + 1]
                } else {
                    vec![]
                }
            }
        };
        for s in succs {
            if let Some(prev) = &bool_states[s] {
                if *prev != st {
                    return None;
                }
            } else {
                bool_states[s] = Some(st.clone());
                wl.push(s);
            }
        }
    }

    for pc in 0..n {
        a.bind(pc_labels[pc]);
        let Some(depth) = analysis.depths[pc] else {
            continue;
        };
        let mut bs = bool_states[pc].clone()?;
        let rc = callee_pos_map.get(&pc).copied();
        emit_instruction(
            &mut a,
            chunk,
            dec,
            pc,
            depth,
            0,
            &pc_labels,
            &skip_getglobal,
            &call_hints,
            Some(self_fast_lbl),
            inner_ret_lbl,
            generic_deopt_lbl,
            &mut bs,
            &mut deopt_specs,
            rc,
            None,
            &HashMap::new(),
        )?;
    }

    a.bind(generic_deopt_lbl);
    a.jmp(dummy_dp0);

    a.bind(inner_ret_lbl);
    a.mov_ri64(Reg::Rdx, 0);
    a.add_ri32(Reg::Rsp, slots_bytes as i32);
    a.pop(Reg::Rbx);
    a.ret();

    let deopt_points = emit_deopt_handlers(&mut a, &deopt_specs, inner_deopt_lbl, false, arity);
    a.bind(inner_deopt_lbl);
    a.mov_ri64(Reg::Rdx, 1);
    a.add_ri32(Reg::Rsp, slots_bytes as i32);
    a.pop(Reg::Rbx);
    a.ret();

    let code = a.finalize()?;
    let buf = ExecBuffer::new(&code)?;
    Some(Arc::new(CompiledJitFn {
        native: Arc::new(X86JitFn {
            buf,
            entry_offset: 0,
        }),
        arity,
        max_slots,
        deopt_points,
        guards: analysis.guards,
    }))
}

// ============================================================================
// Loop-OSR Compilation (`compile_osr_loop_x86`)
// ============================================================================

pub fn compile_osr_loop_x86(
    chunk: &Chunk,
    dec: &DecodedChunk,
    header_pc: usize,
    header_depth: usize,
) -> Option<Arc<CompiledOsrLoop>> {
    if header_depth > MAX_JIT_SLOTS || header_pc >= dec.insts.len() {
        return None;
    }
    let n = dec.insts.len();
    let mut loop_end_pc = None;
    for (pc, ins) in dec.insts.iter().enumerate().skip(header_pc) {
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
        ) && ins.d as usize == header_pc
        {
            loop_end_pc = Some(pc);
        }
    }
    let loop_end_pc = loop_end_pc?;
    let end_pc_excl = loop_end_pc + 1;
    if end_pc_excl - header_pc > 256 {
        return None;
    }

    // Reject calls/globals other than 2-arg bitwise builtins inside OSR loops, track slot accesses.
    let mut guards: Vec<JitEntryGuard> = Vec::new();
    let mut is_target = vec![false; n];
    for ins in &dec.insts[header_pc..end_pc_excl] {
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
        ) {
            let t = ins.d as usize;
            if t >= n {
                return None;
            }
            is_target[t] = true;
        }
    }

    let mut skip_getglobal = vec![false; n];
    let mut call_hints: Vec<Option<CallSiteHint>> = vec![None; n];
    {
        let mut callee_stack: Vec<Option<(usize, u16, String)>> = Vec::new();
        for (pc, ins) in dec
            .insts
            .iter()
            .enumerate()
            .take(end_pc_excl)
            .skip(header_pc)
        {
            if is_target[pc] {
                callee_stack.clear();
            }
            match ins.op {
                DecodedOp::GetGlobal => {
                    let Value::Str(s) = chunk.constants.get(ins.a as usize)? else {
                        return None;
                    };
                    callee_stack.push(Some((pc, ins.a, s.as_ref().to_string())));
                }
                DecodedOp::Call => {
                    let argc = ins.aux as usize;
                    if argc != 2 || callee_stack.len() < 3 {
                        return None;
                    }
                    let cpos = callee_stack.len() - 3;
                    let (gg_pc, gidx, gname) = callee_stack[cpos].clone()?;
                    let kind = bitwise_kind_of_name(&gname)?;
                    callee_stack.truncate(cpos);
                    callee_stack.push(None);
                    skip_getglobal[gg_pc] = true;
                    call_hints[pc] = Some(CallSiteHint {
                        is_self: false,
                        bitwise_kind: Some(kind),
                        argc: 2,
                        gidx,
                        gg_pc,
                    });
                    let g = JitEntryGuard::BitwiseGlobal { gidx, kind };
                    if !guards.iter().any(|x| matches!(x, JitEntryGuard::BitwiseGlobal { gidx: a, kind: k } if *a == gidx && *k == kind)) {
                        guards.push(g);
                    }
                }
                DecodedOp::CallGlobal1 | DecodedOp::CallGlobal1CmpConstJump => return None,
                _ => {
                    let (pop, push) = stack_effect(*ins);
                    if pop > callee_stack.len() {
                        callee_stack.clear();
                    } else {
                        callee_stack.truncate(callee_stack.len() - pop);
                    }
                    for _ in 0..push {
                        callee_stack.push(None);
                    }
                }
            }
        }
    }

    // Validate loop ops & compute stack depths and read/write masks across `[header_pc..end_pc_excl]`.
    let mut depths: Vec<Option<usize>> = vec![None; n];
    let mut bool_states: Vec<Option<Vec<bool>>> = vec![None; n];
    let mut worklist: Vec<usize> = vec![header_pc];
    depths[header_pc] = Some(header_depth);
    bool_states[header_pc] = Some(vec![false; header_depth]);
    let mut max_slots = header_depth;
    let mut read_mask = 0u64;
    let mut write_mask = 0u64;
    let mut exits: Vec<(usize, usize)> = Vec::new(); // (target_pc, depth)

    while let Some(pc) = worklist.pop() {
        let depth = depths[pc]?;
        let mut st = bool_states[pc].clone()?;
        let ins = dec.insts[pc];
        if !is_supported_op(chunk, ins) {
            return None;
        }
        // Returns inside loop aren't OSR-exits cleanly unless fallen back; reject Return inside OSR body.
        if matches!(
            ins.op,
            DecodedOp::Return
                | DecodedOp::ReturnLocal
                | DecodedOp::ReturnTrue
                | DecodedOp::ReturnFalse
        ) {
            return None;
        }
        // Track read/write local slots in `0..header_depth`
        let mark_r = |rm: &mut u64, s: u16| {
            if (s as usize) < header_depth && (s as usize) < 64 {
                *rm |= 1u64 << s;
            }
        };
        let mark_w = |wm: &mut u64, s: u16| {
            if (s as usize) < header_depth && (s as usize) < 64 {
                *wm |= 1u64 << s;
            }
        };
        match ins.op {
            DecodedOp::GetLocal
            | DecodedOp::AddLocalConstPush
            | DecodedOp::SubLocalConstPush
            | DecodedOp::BinLocalConstPush
            | DecodedOp::CmpJumpLocalConst => mark_r(&mut read_mask, ins.a),
            DecodedOp::SetLocal | DecodedOp::SetLocalPop | DecodedOp::ConstSetLocal => {
                mark_w(&mut write_mask, ins.a)
            }
            DecodedOp::AddLocalConst | DecodedOp::SubLocalConst => {
                mark_w(&mut write_mask, ins.a);
                mark_r(&mut read_mask, ins.b);
            }
            DecodedOp::BinOpLocal2Set => {
                mark_w(&mut write_mask, ins.a);
                mark_r(&mut read_mask, ins.b);
                mark_r(&mut read_mask, ins.c);
            }
            DecodedOp::CmpJumpLocal2 | DecodedOp::ModEqZeroJump => {
                mark_r(&mut read_mask, ins.a);
                mark_r(&mut read_mask, ins.b);
            }
            DecodedOp::MulCmpJumpLocal3 => {
                mark_r(&mut read_mask, ins.a);
                mark_r(&mut read_mask, ins.b);
                mark_r(&mut read_mask, ins.c);
            }
            DecodedOp::IncCmpJumpLocal => {
                mark_r(&mut read_mask, ins.a);
                mark_w(&mut write_mask, ins.a);
                if (ins.aux & 1) == 0 {
                    mark_r(&mut read_mask, ins.c);
                }
            }
            DecodedOp::AddLocalIncCmpJump => {
                mark_r(&mut read_mask, ins.a);
                mark_w(&mut write_mask, ins.a);
                mark_r(&mut read_mask, ins.b);
                mark_w(&mut write_mask, ins.b);
                if (ins.aux & 1) == 0 {
                    mark_r(&mut read_mask, ins.c);
                }
            }
            DecodedOp::IncMulCmpJumpLocal => {
                mark_r(&mut read_mask, ins.a);
                mark_w(&mut write_mask, ins.a);
                mark_r(&mut read_mask, ins.c);
            }
            _ => {}
        }

        let (pop, push) = stack_effect(ins);
        if depth < pop {
            return None;
        }
        let next_depth = depth - pop + push;
        if next_depth > MAX_JIT_SLOTS {
            return None;
        }
        max_slots = max_slots.max(next_depth);

        match ins.op {
            DecodedOp::IntConst
            | DecodedOp::GetGlobal
            | DecodedOp::GetLocal
            | DecodedOp::AddLocalConstPush
            | DecodedOp::SubLocalConstPush
            | DecodedOp::BinLocalConstPush => st.push(false),
            DecodedOp::Const => {
                let is_b = matches!(chunk.constants.get(ins.a as usize), Some(Value::Bool(_)));
                st.push(is_b);
            }
            DecodedOp::True | DecodedOp::False => st.push(true),
            DecodedOp::Dup => st.push(*st.last()?),
            DecodedOp::Dup2 => {
                let a0 = st[st.len() - 2];
                let a1 = st[st.len() - 1];
                st.push(a0);
                st.push(a1);
            }
            DecodedOp::Pop
            | DecodedOp::SetLocalPop
            | DecodedOp::JumpIfFalse
            | DecodedOp::JumpIfTrue => {
                st.pop()?;
            }
            DecodedOp::Not | DecodedOp::Truthy => {
                st.pop()?;
                st.push(true);
            }
            DecodedOp::Add | DecodedOp::Sub | DecodedOp::Mul | DecodedOp::Div | DecodedOp::Mod => {
                st.pop()?;
                st.pop()?;
                st.push(false);
            }
            DecodedOp::Equal
            | DecodedOp::NotEqual
            | DecodedOp::Less
            | DecodedOp::LessEq
            | DecodedOp::Greater
            | DecodedOp::GreaterEq => {
                st.pop()?;
                st.pop()?;
                st.push(true);
            }
            DecodedOp::Call => {
                for _ in 0..(ins.aux as usize + 1) {
                    st.pop()?;
                }
                st.push(false);
            }
            DecodedOp::IncCmpJumpLocal | DecodedOp::IncMulCmpJumpLocal => {
                for _ in 0..(ins.ext as usize) {
                    st.pop()?;
                }
            }
            _ => {}
        }

        let succs: Vec<usize> = match ins.op {
            DecodedOp::Jump | DecodedOp::Loop => vec![ins.d as usize],
            DecodedOp::JumpIfFalse
            | DecodedOp::JumpIfTrue
            | DecodedOp::IncCmpJumpLocal
            | DecodedOp::AddLocalIncCmpJump
            | DecodedOp::IncMulCmpJumpLocal
            | DecodedOp::CmpJumpLocal2
            | DecodedOp::CmpJumpLocalConst
            | DecodedOp::MulCmpJumpLocal3
            | DecodedOp::ModEqZeroJump => vec![ins.d as usize, pc + 1],
            _ => vec![pc + 1],
        };
        for target in succs {
            if target < header_pc || target >= end_pc_excl {
                if !exits
                    .iter()
                    .any(|&(epc, ed)| epc == target && ed == next_depth)
                {
                    if exits
                        .iter()
                        .any(|&(epc, ed)| epc == target && ed != next_depth)
                    {
                        return None;
                    }
                    exits.push((target, next_depth));
                }
            } else if let Some(prev) = depths[target] {
                if prev != next_depth || bool_states[target].as_ref() != Some(&st) {
                    return None;
                }
            } else {
                depths[target] = Some(next_depth);
                bool_states[target] = Some(st.clone());
                worklist.push(target);
            }
        }
    }

    if exits.is_empty() {
        return None;
    }

    let mut a = Asm::new();
    let entry_deopt_lbl = a.new_label();
    let generic_deopt_lbl = a.new_label();
    let deopt_ret_lbl = a.new_label();

    let mut pc_labels = Vec::with_capacity(n);
    for _ in 0..n {
        pc_labels.push(a.new_label());
    }

    a.push(Reg::Rbp);
    a.mov_rr(Reg::Rbp, Reg::Rsp);
    a.push(Reg::Rbx);
    a.push(Reg::R12);
    a.push(Reg::R13);
    a.push(Reg::R14);
    a.push(Reg::R15);
    // 5 pushes = 40 bytes after RBP -> RSP%16==8. 56 bytes ctx + rounded slots_bytes
    let slots_bytes = (max_slots * 8).div_ceil(16) * 16;
    a.sub_ri32(Reg::Rsp, 56 + slots_bytes as i32);
    a.mov_rr(Reg::R15, Reg::Rbp);
    a.lea_rsp(Reg::Rbx, 0);

    a.store_mem(Reg::R15, CTX_OUT_TAGS, Reg::Rdx);
    a.store_mem(Reg::R15, CTX_OUT_VALS, Reg::Rcx);
    a.store_mem(Reg::R15, CTX_POLL_PTR, Reg::R8);
    a.store_mem(Reg::R15, CTX_POLL_LIM, Reg::R9);
    a.load_mem(Reg::R10, Reg::Rbp, 24);
    a.store_mem(Reg::R15, CTX_MAX_DEPTH, Reg::R10);
    a.load_mem(Reg::R10, Reg::Rbp, 32);
    a.store_mem(Reg::R15, CTX_OUT_RES, Reg::R10);

    let active_mask = read_mask | write_mask;
    for s in 0..header_depth {
        if (active_mask & (1u64 << s)) != 0 {
            a.load_mem(Reg::R10, Reg::Rdi, slot_off(s));
            a.cmp_ri32(Reg::R10, JIT_TAG_INT as i32);
            a.jcc(Cc::Ne, entry_deopt_lbl);
            a.load_mem(Reg::R10, Reg::Rsi, slot_off(s));
            a.store_mem(Reg::Rbx, slot_off(s), Reg::R10);
        }
    }
    a.jmp(pc_labels[header_pc]);

    // Exit & deopt points
    let mut deopt_specs = vec![DeoptSpec {
        label: entry_deopt_lbl,
        orig_ip: dec.insts[header_pc].orig_ip,
        live_slots: header_depth as u16,
        restore_callee: None,
        target_pc: None,
        write_mask: 0, // no mutations before pre-header check fails!
        spill_bool_mask: 0,
    }];
    let mut exit_deopts: HashMap<usize, Label> = HashMap::new();
    for &(exit_pc, exit_depth) in &exits {
        let lbl = a.new_label();
        deopt_specs.push(DeoptSpec {
            label: lbl,
            orig_ip: dec.insts.get(exit_pc).map_or(0, |ins| ins.orig_ip),
            live_slots: exit_depth as u16,
            restore_callee: None,
            target_pc: Some(exit_pc as u32),
            write_mask,
            spill_bool_mask: 0,
        });
        exit_deopts.insert(exit_pc, lbl);
    }

    for pc in header_pc..end_pc_excl {
        a.bind(pc_labels[pc]);
        let Some(depth) = depths[pc] else {
            continue;
        };
        let mut bs = bool_states[pc].clone()?;
        emit_instruction(
            &mut a,
            chunk,
            dec,
            pc,
            depth,
            header_pc,
            &pc_labels,
            &skip_getglobal,
            &call_hints,
            None,
            deopt_ret_lbl,
            generic_deopt_lbl,
            &mut bs,
            &mut deopt_specs,
            None,
            Some(end_pc_excl),
            &exit_deopts,
        )?;
        // If fallthrough leaves `[header_pc..end_pc_excl]`, jump to its exit handler.
        let ins = dec.insts[pc];
        let falls_through = !matches!(ins.op, DecodedOp::Jump | DecodedOp::Loop);
        if falls_through && pc + 1 >= end_pc_excl {
            if let Some(&ex_lbl) = exit_deopts.get(&(pc + 1)) {
                a.jmp(ex_lbl);
            }
        }
    }

    a.bind(generic_deopt_lbl);
    a.jmp(entry_deopt_lbl);

    let deopt_points = emit_deopt_handlers(&mut a, &deopt_specs, deopt_ret_lbl, true, header_depth);
    a.bind(deopt_ret_lbl);
    a.load_mem(Reg::R10, Reg::R15, CTX_OUT_RES);
    a.store_mem_imm32(Reg::R10, 0, JIT_STATUS_DEOPT as i32);
    a.store_mem_imm32(Reg::R10, 8, 0);
    a.store_mem_imm32(Reg::R10, 16, 0);
    a.store_mem(Reg::R10, 24, Reg::Rax);
    a.add_ri32(Reg::Rsp, 56 + slots_bytes as i32);
    a.pop(Reg::R15);
    a.pop(Reg::R14);
    a.pop(Reg::R13);
    a.pop(Reg::R12);
    a.pop(Reg::Rbx);
    a.pop(Reg::Rbp);
    a.ret();

    let code = a.finalize()?;
    let buf = ExecBuffer::new(&code)?;
    Some(Arc::new(CompiledOsrLoop {
        native: Arc::new(X86JitFn {
            buf,
            entry_offset: 0,
        }),
        header_pc,
        header_depth,
        max_slots,
        read_mask,
        write_mask,
        hoisted_instance: None,
        hoisted_vecs: Vec::new(),
        hoisted_strs: Vec::new(),
        hoisted_map_keys: Vec::new(),
        hoisted_lens: Vec::new(),
        deopt_points,
        guards,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser;
    use crate::semantic;
    use crate::vm::jit::{JitConfig, JitMode};
    use crate::vm::Vm;

    fn run_with_mode(src: &str, mode: JitMode) -> Result<i32, crate::diagnostics::Diagnostic> {
        let prog = parser::parse_file(src, Arc::from("<jit_x86_test>")).unwrap();
        semantic::check_file(&prog, true, "<jit_x86_test>").unwrap();
        let mut vm = Vm::new(Arc::from("<jit_x86_test>"), Vec::new());
        vm.set_jit_config(JitConfig {
            mode,
            threshold_calls: 1,
            threshold_osr: 1,
            code_cache_mb: 16,
        });
        vm.run_chunk(&prog, true)
    }

    #[test]
    fn x86_jit_fib_and_osr_parity() {
        let fib_src = r#"
fn fib(n) {
    if n <= 1 { return n; }
    return fib(n - 1) + fib(n - 2);
}
fn main() {
    return fib(25);
}
"#;
        assert_eq!(run_with_mode(fib_src, JitMode::Off).unwrap(), 75025);
        assert_eq!(run_with_mode(fib_src, JitMode::Eager).unwrap(), 75025);
        assert_eq!(run_with_mode(fib_src, JitMode::Auto).unwrap(), 75025);

        let loop_src = r#"
fn sum_n(n) {
    let s = 0;
    let i = 1;
    while i <= n {
        s = s + i;
        i = i + 1;
    }
    return s;
}
fn main() {
    return sum_n(10000);
}
"#;
        let expected = 50_005_000;
        assert_eq!(run_with_mode(loop_src, JitMode::Off).unwrap(), expected);
        assert_eq!(run_with_mode(loop_src, JitMode::Eager).unwrap(), expected);
        assert_eq!(run_with_mode(loop_src, JitMode::Auto).unwrap(), expected);
    }

    #[test]
    fn x86_jit_overflow_and_div0_deopt_to_tier0() {
        let ov_src = r#"
fn add_two(a, b) {
    return a + b;
}
fn main() {
    let ok = add_two(10, 32);
    let _bad = add_two(9223372036854775807, 1);
    return ok;
}
"#;
        assert!(run_with_mode(ov_src, JitMode::Eager).is_err());

        let div_src = r#"
fn div_fn(a, b) {
    return a / b;
}
fn main() {
    let ok = div_fn(84, 2);
    try {
        let _x = div_fn(10, 0);
    } catch (_e) {
        return ok;
    }
    return -1;
}
"#;
        assert_eq!(run_with_mode(div_src, JitMode::Eager).unwrap(), 42);
    }
}
