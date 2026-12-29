//! Runtime for AOT-compiled Spid3r binaries (the LLVM backend's `native` half).
//!
//! Generated machine code never touches Rust types directly: it calls the
//! `extern "C"` trampolines below with *opaque* `*mut Value` handles. This
//! module owns
//!
//! - the global-variable table (natives + user globals + classes),
//! - value construction and operators (delegating to the exact same
//!   `vm_eval_binary`/`vm_eval_unary`/`values_equal`/`truthy` code the VM uses,
//!   so semantics stay bit-identical),
//! - calls: natively compiled functions (`Value::Cfn`), builtin collection
//!   constructors, native stdlib functions, and natively compiled classes,
//! - collections/methods/indexing/for-in, delegating to
//!   `value::collections::*` like the VM does,
//! - process startup (`spid3r_rt_start`) which installs the stdlib, runs the
//!   generated `spid3r_entry`, then calls `main`.
//!
//! Memory strategy: values are heap boxes that live for the whole process
//! (documented in docs/NATIVE.md). Pointers are immutable handles; mutation
//! always happens through interior mutability (`Arc<Mutex<_>>`), so aliasing
//! is harmless. Closures capture variables as `UpvalueCell`s — the exact
//! mechanism the bytecode VM uses.

// The trampolines below are an FFI boundary, not a general-purpose API: their
// raw-pointer arguments come from LLVM-generated machine code (or from this
// crate's own tests), never from arbitrary Rust callers, and every
// dereference is defensively validated where a check is possible (`deref` and
// `cstr` null-check and abort cleanly instead of faulting). That is why they
// are safe functions rather than `unsafe` ones — marking the ABI `unsafe`
// would ripple through every generated call site for no mechanical benefit.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::io::Write;
use std::os::raw::{c_char, c_void};
use std::sync::{Mutex, OnceLock};

use crate::ast::{BinOp, UnOp};
use crate::sched::Scheduler;
use crate::value::collections;
use crate::value::{new_ref, CompiledFn, CompiledInstanceData, NativeCtx, Value, ValueV2};
use crate::vm::{vm_eval_binary, vm_eval_unary};

// ----------------------------------------------------------------------------
// global variable table (natives + user globals + classes)
// ----------------------------------------------------------------------------

struct GlobalCell {
    val: crate::value::FastMutex<Value>,
    /// Pinned `*mut Value` for immutable callable/class globals (`Cfn`/`Native`/`CClass`)
    /// so hot calls avoid both cloning and heap allocation (`AOT-4`).
    pinned: std::sync::atomic::AtomicPtr<Value>,
    /// Single-thread cached heap `Box<Value>` for mutable non-scalar globals (`Bytes`,
    /// `List`, `Map`, `Str`, `Set`, etc.) so reads avoid per-read `AOT_HEAP` box
    /// allocations; overwritten boxes are retired into `AOT_HEAP` for GC reclamation.
    st_box: std::sync::atomic::AtomicPtr<Value>,
}

// SAFETY: `val` is synchronized by `FastMutex`, `pinned` points to a leaked
// immutable `Box<Value>` accessed via `Acquire`/`Release` atomics, and `st_box`
// is only read lock-free while `is_single_thread_process()` is true.
unsafe impl Sync for GlobalCell {}

impl GlobalCell {
    fn make_pinned(v: &Value) -> *mut Value {
        if matches!(v, Value::Cfn(_) | Value::Native(_) | Value::CClass(_)) {
            Box::into_raw(Box::new(v.clone()))
        } else {
            std::ptr::null_mut()
        }
    }

    fn make_st_box(v: &Value) -> *mut Value {
        if !crate::value::is_single_thread_process() {
            return std::ptr::null_mut();
        }
        match v {
            Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_) => std::ptr::null_mut(),
            Value::Str(s) if s.len() <= 15 => std::ptr::null_mut(),
            Value::Cfn(_) | Value::Native(_) | Value::CClass(_) => std::ptr::null_mut(),
            _ => Box::into_raw(Box::new(v.clone())),
        }
    }

    fn new_static(v: Value) -> &'static GlobalCell {
        let pinned = Self::make_pinned(&v);
        let st_box = Self::make_st_box(&v);
        Box::leak(Box::new(GlobalCell {
            val: crate::value::FastMutex::new(v),
            pinned: std::sync::atomic::AtomicPtr::new(pinned),
            st_box: std::sync::atomic::AtomicPtr::new(st_box),
        }))
    }

    #[inline(always)]
    fn read_v2(&self) -> ValueV2 {
        let pin = self.pinned.load(std::sync::atomic::Ordering::Acquire);
        if !pin.is_null() {
            return ValueV2::from_heap_ptr(pin);
        }
        if crate::value::is_single_thread_process() {
            let sb = self.st_box.load(std::sync::atomic::Ordering::Relaxed);
            if !sb.is_null() {
                return ValueV2::from_heap_ptr(sb);
            }
        }
        if let Some(v) = self.val.try_borrow_single_thread() {
            return value_ref_to_v2(v);
        }
        let g = self.val.lock().unwrap();
        value_ref_to_v2(&g)
    }

    #[inline]
    fn clone_value(&self) -> Value {
        if let Some(v) = self.val.try_borrow_single_thread() {
            return v.clone();
        }
        self.val.lock().unwrap().clone()
    }

    #[inline]
    fn set(&self, v: Value) {
        let new_pin = Self::make_pinned(&v);
        let new_st_box = Self::make_st_box(&v);
        self.val.with_mut(|slot| {
            *slot = v;
        });
        self.pinned
            .store(new_pin, std::sync::atomic::Ordering::Release);
        let old_st = self
            .st_box
            .swap(new_st_box, std::sync::atomic::Ordering::AcqRel);
        if !old_st.is_null() && crate::value::is_single_thread_process() {
            AOT_HEAP.with(|h| h.borrow_mut().retired_boxes.push(old_st));
        }
    }
}

fn globals() -> &'static Mutex<crate::value::collections::FxHashMap<String, &'static GlobalCell>> {
    static G: OnceLock<Mutex<crate::value::collections::FxHashMap<String, &'static GlobalCell>>> =
        OnceLock::new();
    G.get_or_init(|| Mutex::new(crate::value::collections::FxHashMap::default()))
}

/// Runtime error: print like the VM and exit with a non-zero status.
/// (`*mut Value` cannot express `Result`, so runtime failures abort.)
fn abort(msg: &str) -> ! {
    let _ = std::io::stdout().flush();
    eprintln!("error[runtime]: {}", msg);
    std::process::exit(70);
}

/// Read a 16-byte `ValueV2` from a caller stack or pinned slot. Aborts cleanly on null.
#[inline(always)]
fn read_v2(p: *const ValueV2) -> ValueV2 {
    if p.is_null() {
        abort("native runtime: null value pointer");
    }
    // SAFETY: `p` points to a valid 16-byte `ValueV2` slot (caller stack or pinned global).
    unsafe { *p }
}

/// Write a 16-byte `ValueV2` into the caller-allocated `out` slot.
#[inline(always)]
fn write_out(out: *mut ValueV2, v: ValueV2) {
    if !out.is_null() {
        // SAFETY: `out` is a caller-allocated 16-byte `ValueV2` stack slot.
        unsafe { out.write(v) };
    }
}

/// Convert a `ValueV2` into an owned Rust `Value` (cloning heap objects).
#[inline]
fn v2_to_value(v: ValueV2) -> Value {
    match v.tag {
        ValueV2::TAG_NULL => Value::Null,
        ValueV2::TAG_BOOL => Value::Bool(v.payload != 0),
        ValueV2::TAG_INT => Value::Int(v.payload as i64),
        ValueV2::TAG_FLOAT => Value::Float(f64::from_bits(v.payload)),
        ValueV2::TAG_PTR => Value::Ptr(v.payload as usize),
        ValueV2::TAG_HEAP => {
            let ptr = v.as_heap_ptr();
            if ptr.is_null() {
                abort("native runtime: null heap value pointer");
            }
            // SAFETY: `ptr` is a live `AOT_HEAP` or pinned `Box<Value>`.
            unsafe { (*ptr).clone() }
        }
        ValueV2::TAG_ROPE | ValueV2::TAG_ROPE_ASCII => {
            with_rope_str(v, |s| Value::Str(crate::value::ThinArcStr::from(s)))
                .unwrap_or_else(|| abort("native runtime: stale rope reference"))
        }
        _ if v.is_sso() => v
            .with_sso_str(|s| Value::Str(crate::value::ThinArcStr::from(s)))
            .unwrap_or_else(|| abort("native runtime: invalid SSO UTF-8")),
        other => abort(&format!("native runtime: invalid ValueV2 tag {}", other)),
    }
}

/// Convert a `*const ValueV2` into an owned Rust `Value`.
#[inline]
fn to_owned_v2(p: *const ValueV2) -> Value {
    v2_to_value(read_v2(p))
}

/// Borrow the underlying `&Value` when `v` is a `TAG_HEAP` value.
#[inline]
fn deref_heap<'a>(v: ValueV2) -> Option<&'a Value> {
    if v.tag == ValueV2::TAG_HEAP {
        let ptr = v.as_heap_ptr();
        if ptr.is_null() {
            abort("native runtime: null heap value pointer");
        }
        // SAFETY: `ptr` is a live `AOT_HEAP` or pinned `Box<Value>`.
        Some(unsafe { &*ptr })
    } else {
        None
    }
}

/// Heap collection threshold (number of live thread-local `TAG_HEAP` boxes
/// before `spid3r_gc_safepoint` sweeps unreachable objects).
pub const ARENA_SLAB_LEN: usize = 4096;

/// Per-call and process-wide allocation accounting (R4.0 / DP-1 Value v2).
/// Under `ValueV2`, `slabs_allocated` is always 0 (no leaked slabs) and
/// `*_call_allocs` counts `TAG_HEAP` `Box<Value>` allocations (0 for pure scalars).
#[derive(Debug, Clone, Copy, Default)]
pub struct SlabAllocStats {
    pub slabs_allocated: u64,
    pub current_call_allocs: u64,
    pub last_call_allocs: u64,
    pub max_call_allocs: u64,
    pub completed_call_allocs: u64,
}

static SLAB_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static LAST_CALL_SLAB_ALLOCS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static MAX_CALL_SLAB_ALLOCS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static COMPLETED_CALL_SLAB_ALLOCS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Snapshot of thread-local `AOT_HEAP` slab allocator state (`P5-2` / `P5-4`).
#[derive(Debug, Clone, Copy, Default)]
pub struct AotHeapStats {
    pub live_slabs: usize,
    pub pooled_slabs: usize,
    pub live_slots: usize,
    pub sweeps: u64,
}

static AOT_SWEEPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Return current thread-local `AOT_HEAP` slab counts, live slot count, and global sweeps.
pub fn aot_heap_stats() -> AotHeapStats {
    let sweeps = AOT_SWEEPS.load(std::sync::atomic::Ordering::Relaxed);
    AOT_HEAP
        .try_with(|h| {
            h.try_borrow().map_or(
                AotHeapStats {
                    sweeps,
                    ..AotHeapStats::default()
                },
                |st| {
                    let mut live_slabs = 0usize;
                    let mut pooled_slabs = 0usize;
                    for s in &st.slabs {
                        if s.live_count > 0 {
                            live_slabs += 1;
                        } else {
                            pooled_slabs += 1;
                        }
                    }
                    AotHeapStats {
                        live_slabs,
                        pooled_slabs,
                        live_slots: st.live_total,
                        sweeps,
                    }
                },
            )
        })
        .unwrap_or(AotHeapStats {
            sweeps,
            ..AotHeapStats::default()
        })
}

/// Number of `Value` slots per 4 KiB sub-slab (`256 * 16B = 4096B`, `GC-03` / `P5-2`).
const HEAP_SLAB_SLOTS: usize = 256;
const SUB_SLAB_BYTES: usize = HEAP_SLAB_SLOTS * std::mem::size_of::<Value>();
/// 2 MiB regional super-slab (`512` x 4 KiB sub-slabs = `2 MiB`, `P5-2`).
const SUB_SLABS_PER_SUPER: usize = 512;
const SUPER_SLAB_BYTES: usize = SUB_SLAB_BYTES * SUB_SLABS_PER_SUPER;

#[cfg(all(unix, not(target_arch = "wasm32")))]
mod rt_os_vm {
    use std::ffi::c_void;
    extern "C" {
        pub fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: i32,
            flags: i32,
            fd: i32,
            offset: i64,
        ) -> *mut c_void;
        pub fn munmap(addr: *mut c_void, len: usize) -> i32;
        pub fn madvise(addr: *mut c_void, len: usize, advice: i32) -> i32;
    }
    pub const PROT_RW: i32 = 0x1 | 0x2;
    pub const MAP_PRIVATE_ANON: i32 = 0x02 | 0x20;
    pub const MADV_DONTNEED: i32 = 4;
    #[cfg(target_os = "linux")]
    pub const MADV_FREE: i32 = 8;
    #[cfg(not(target_os = "linux"))]
    pub const MADV_FREE: i32 = 4;
    pub const MAP_FAILED: usize = usize::MAX;
}

enum SuperBacking {
    #[cfg(all(unix, not(target_arch = "wasm32")))]
    Mmap(*mut u8),
    Boxed(Box<[std::mem::MaybeUninit<Value>]>),
}

struct SuperSlab {
    id: usize,
    base: *mut u8,
    backing: SuperBacking,
    /// 512-bit sub-slab allocation bitmap (`1` = 4 KiB sub-slab active).
    used: [u64; 8],
    used_count: u16,
}

impl SuperSlab {
    fn new(id: usize) -> Self {
        #[cfg(all(unix, not(target_arch = "wasm32")))]
        {
            // SAFETY: anonymous private `mmap` of exact 2 MiB regional SuperSlab size.
            let raw = unsafe {
                rt_os_vm::mmap(
                    std::ptr::null_mut(),
                    SUPER_SLAB_BYTES,
                    rt_os_vm::PROT_RW,
                    rt_os_vm::MAP_PRIVATE_ANON,
                    -1,
                    0,
                )
            };
            let addr = raw as usize;
            if addr != 0 && addr != rt_os_vm::MAP_FAILED {
                let base = raw as *mut u8;
                return Self {
                    id,
                    base,
                    backing: SuperBacking::Mmap(base),
                    used: [0; 8],
                    used_count: 0,
                };
            }
        }
        let len = HEAP_SLAB_SLOTS * SUB_SLABS_PER_SUPER;
        let mut v = Vec::with_capacity(len);
        v.resize_with(len, std::mem::MaybeUninit::uninit);
        let mut backing = v.into_boxed_slice();
        let base = backing.as_mut_ptr() as *mut u8;
        Self {
            id,
            base,
            backing: SuperBacking::Boxed(backing),
            used: [0; 8],
            used_count: 0,
        }
    }

    #[inline]
    fn alloc_sub_slab(&mut self) -> Option<(u16, *mut std::mem::MaybeUninit<Value>)> {
        if (self.used_count as usize) >= SUB_SLABS_PER_SUPER {
            return None;
        }
        for w in 0..8 {
            let word = self.used[w];
            if word != u64::MAX {
                let b = (!word).trailing_zeros() as usize;
                let idx = (w << 6) | b;
                self.used[w] = word | (1u64 << b);
                self.used_count += 1;
                // SAFETY: `idx < 512` keeps `idx * SUB_SLAB_BYTES` strictly within this
                // 2 MiB `SuperSlab` allocation.
                let sub_ptr = unsafe {
                    self.base.add(idx * SUB_SLAB_BYTES) as *mut std::mem::MaybeUninit<Value>
                };
                return Some((idx as u16, sub_ptr));
            }
        }
        None
    }

    #[inline]
    fn free_sub_slab(&mut self, sub_idx: u16, dontneed: bool) {
        let idx = sub_idx as usize;
        if idx >= SUB_SLABS_PER_SUPER {
            return;
        }
        let w = idx >> 6;
        let bit = 1u64 << (idx & 63);
        if (self.used[w] & bit) != 0 {
            self.used[w] &= !bit;
            self.used_count = self.used_count.saturating_sub(1);
            #[cfg(all(unix, not(target_arch = "wasm32")))]
            if let SuperBacking::Mmap(_) = self.backing {
                // SAFETY: `idx * SUB_SLAB_BYTES` points to a 4 KiB page inside this
                // 2 MiB anonymous `mmap` region with zero remaining live values.
                unsafe {
                    let page_ptr = self.base.add(idx * SUB_SLAB_BYTES) as *mut std::ffi::c_void;
                    let adv = if dontneed {
                        rt_os_vm::MADV_DONTNEED
                    } else {
                        rt_os_vm::MADV_FREE
                    };
                    let _ = rt_os_vm::madvise(page_ptr, SUB_SLAB_BYTES, adv);
                }
            }
            #[cfg(not(all(unix, not(target_arch = "wasm32"))))]
            let _ = dontneed;
        }
    }
}

impl Drop for SuperSlab {
    fn drop(&mut self) {
        #[cfg(all(unix, not(target_arch = "wasm32")))]
        if let SuperBacking::Mmap(ptr) = self.backing {
            // SAFETY: `ptr` was allocated by `mmap` with exact size `SUPER_SLAB_BYTES`.
            unsafe {
                let _ = rt_os_vm::munmap(ptr as *mut std::ffi::c_void, SUPER_SLAB_BYTES);
            }
        }
    }
}

struct SuperSlabPool {
    supers: Vec<SuperSlab>,
    next_id: usize,
}

impl SuperSlabPool {
    const fn new() -> Self {
        Self {
            supers: Vec::new(),
            next_id: 1,
        }
    }

    fn alloc_sub_slab(&mut self) -> (usize, u16, *mut std::mem::MaybeUninit<Value>) {
        for sup in &mut self.supers {
            if let Some((sub_idx, ptr)) = sup.alloc_sub_slab() {
                return (sup.id, sub_idx, ptr);
            }
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let mut sup = SuperSlab::new(id);
        let (sub_idx, ptr) = sup
            .alloc_sub_slab()
            .expect("fresh SuperSlab has free sub-slabs");
        self.supers.push(sup);
        (id, sub_idx, ptr)
    }

    fn release_sub_slab(
        &mut self,
        super_id: usize,
        sub_idx: u16,
        dontneed: bool,
        trim_empty: bool,
    ) {
        if let Some(pos) = self.supers.iter().position(|s| s.id == super_id) {
            self.supers[pos].free_sub_slab(sub_idx, dontneed);
            if trim_empty && self.supers[pos].used_count == 0 && self.supers.len() > 1 {
                self.supers.swap_remove(pos);
            }
        }
    }
}

struct HeapSlab {
    /// Contiguous 4 KiB block of 256 `Value` slots carved out of a 2 MiB `SuperSlab`.
    slots: *mut std::mem::MaybeUninit<Value>,
    super_id: usize,
    sub_idx: u16,
    /// Inclusive start virtual address of `slots`.
    start: usize,
    /// Exclusive end virtual address of `slots`.
    end: usize,
    /// 256-bit slot occupancy bitset (`1` = initialized live `Value`, `P5-2`).
    occ: [u64; 4],
    /// 256-bit GC mark bitset populated during zero-alloc `sweep_aot_heap_now()`.
    mark: [u64; 4],
    /// Number of occupied live slots in `occ` (`0..=256`).
    live_count: u16,
}

impl HeapSlab {
    #[inline]
    fn new_from_pool(pool: &mut SuperSlabPool) -> Self {
        let (super_id, sub_idx, slots) = pool.alloc_sub_slab();
        let start = slots as usize;
        let end = start + SUB_SLAB_BYTES;
        Self {
            slots,
            super_id,
            sub_idx,
            start,
            end,
            occ: [0; 4],
            mark: [0; 4],
            live_count: 0,
        }
    }

    #[inline]
    fn slot_ptr(&mut self, idx: usize) -> *mut Value {
        debug_assert!(idx < HEAP_SLAB_SLOTS);
        // SAFETY: `idx < HEAP_SLAB_SLOTS`, keeping pointer inside this 4 KiB sub-slab.
        unsafe { self.slots.add(idx) as *mut Value }
    }
}

struct AotHeapState {
    /// Address-sorted thread-local 4 KiB contiguous `Value` sub-slabs (`GC-03`, `P5-2`).
    slabs: Vec<HeapSlab>,
    /// Owning 2 MiB regional SuperSlabs backing `slabs`.
    super_pool: SuperSlabPool,
    /// Total currently live slab-backed slots across `slabs`.
    live_total: usize,
    /// Allocation scan cursor into `slabs` for O(1) free-bit probing.
    alloc_hint: usize,
    /// Individually boxed `GlobalCell::st_box` pointers retired on global
    /// reassignment in single-thread mode (freed via `Box::from_raw` on sweep).
    retired_boxes: Vec<*mut Value>,
}

impl AotHeapState {
    const fn new() -> Self {
        Self {
            slabs: Vec::new(),
            super_pool: SuperSlabPool::new(),
            live_total: 0,
            alloc_hint: 0,
            retired_boxes: Vec::new(),
        }
    }

    #[inline]
    fn alloc_slot(&mut self, v: Value) -> *mut Value {
        let n = self.slabs.len();
        if n > 0 {
            let start = self.alloc_hint % n;
            for step in 0..n {
                let i = (start + step) % n;
                if (self.slabs[i].live_count as usize) < HEAP_SLAB_SLOTS {
                    let slab = &mut self.slabs[i];
                    for w in 0..4 {
                        let word = slab.occ[w];
                        if word != u64::MAX {
                            let b = (!word).trailing_zeros() as usize;
                            let idx = (w << 6) | b;
                            slab.occ[w] = word | (1u64 << b);
                            slab.live_count += 1;
                            self.live_total += 1;
                            self.alloc_hint = i;
                            let ptr = slab.slot_ptr(idx);
                            // SAFETY: bit `(w, b)` was clear in `slab.occ`, so slot `idx`
                            // is uninitialized, uniquely owned, and properly aligned for `Value`.
                            unsafe { std::ptr::write(ptr, v) };
                            return ptr;
                        }
                    }
                }
            }
        }
        let mut slab = HeapSlab::new_from_pool(&mut self.super_pool);
        slab.occ[0] = 1;
        slab.live_count = 1;
        let ptr = slab.slot_ptr(0);
        // SAFETY: slot `0` in this freshly allocated `HeapSlab` is uninitialized
        // and `ptr` is uniquely owned and properly aligned for `Value`.
        unsafe { std::ptr::write(ptr, v) };
        let pos = self.slabs.partition_point(|s| s.start < slab.start);
        self.slabs.insert(pos, slab);
        self.live_total += 1;
        self.alloc_hint = pos;
        ptr
    }

    #[inline]
    fn mark_ptr(&mut self, addr: usize) -> bool {
        let idx = self.slabs.partition_point(|s| s.end <= addr);
        if idx >= self.slabs.len() {
            return false;
        }
        let slab = &mut self.slabs[idx];
        if addr < slab.start || addr >= slab.end {
            return false;
        }
        let off = addr - slab.start;
        let stride = std::mem::size_of::<Value>();
        if !off.is_multiple_of(stride) {
            return false;
        }
        let slot_idx = off / stride;
        let word = slot_idx >> 6;
        let bit = 1u64 << (slot_idx & 63);
        if (slab.occ[word] & bit) == 0 {
            return false;
        }
        slab.mark[word] |= bit;
        true
    }

    fn sweep_marked(&mut self) {
        for slab in &mut self.slabs {
            if slab.live_count == 0 {
                slab.mark = [0; 4];
                continue;
            }
            for w in 0..4 {
                let mut dead = slab.occ[w] & !slab.mark[w];
                slab.occ[w] &= slab.mark[w];
                slab.mark[w] = 0;
                while dead != 0 {
                    let b = dead.trailing_zeros() as usize;
                    dead &= dead - 1;
                    let idx = (w << 6) | b;
                    let ptr = slab.slot_ptr(idx);
                    // SAFETY: bit `idx` was set in `slab.occ[w]` and unmarked in
                    // `slab.mark[w]`, so `ptr` holds an initialized `Value`
                    // with zero active roots; moving it out clears `occ` for reuse.
                    let old = unsafe { std::ptr::read(ptr) };
                    collections::recycle_or_drop(old);
                    slab.live_count -= 1;
                    self.live_total -= 1;
                }
            }
        }
    }

    fn drain_all_live(&mut self) {
        for slab in &mut self.slabs {
            if slab.live_count == 0 {
                continue;
            }
            for w in 0..4 {
                let mut occ = slab.occ[w];
                slab.occ[w] = 0;
                slab.mark[w] = 0;
                while occ != 0 {
                    let b = occ.trailing_zeros() as usize;
                    occ &= occ - 1;
                    let idx = (w << 6) | b;
                    let ptr = slab.slot_ptr(idx);
                    // SAFETY: bit `idx` was set in `slab.occ[w]`, and caller guarantees
                    // zero active frame or static roots hold references into this slab.
                    unsafe { std::ptr::drop_in_place(ptr) };
                }
            }
            slab.live_count = 0;
        }
        self.live_total = 0;
        self.alloc_hint = 0;
    }

    /// Reclaim empty excess sub-slabs back to their 2 MiB `SuperSlab` (issuing
    /// `MADV_FREE` lazily, or `MADV_DONTNEED` + 2 MiB `munmap` under pressure).
    fn trim_empty_slabs_with_mode(&mut self, keep_empty: usize, dontneed: bool) {
        let mut empty_kept = 0usize;
        let mut released: Vec<(usize, u16)> = Vec::new();
        self.slabs.retain(|s| {
            if s.live_count > 0 {
                true
            } else if empty_kept < keep_empty {
                empty_kept += 1;
                true
            } else {
                released.push((s.super_id, s.sub_idx));
                false
            }
        });
        for (super_id, sub_idx) in released {
            self.super_pool
                .release_sub_slab(super_id, sub_idx, dontneed, keep_empty == 0);
        }
        if keep_empty == 0 && self.slabs.is_empty() {
            self.super_pool.supers.clear();
        }
        if self.slabs.is_empty() {
            self.alloc_hint = 0;
        } else if self.alloc_hint >= self.slabs.len() {
            self.alloc_hint = self.slabs.len() - 1;
        }
    }

    fn trim_empty_slabs(&mut self, keep_empty: usize) {
        self.trim_empty_slabs_with_mode(keep_empty, false);
    }
}

impl Drop for AotHeapState {
    fn drop(&mut self) {
        self.drain_all_live();
        for ptr in self.retired_boxes.drain(..) {
            // SAFETY: every pointer in `self.retired_boxes` was allocated via
            // `Box::into_raw` in `GlobalCell::make_st_box`.
            unsafe {
                drop(Box::from_raw(ptr));
            }
        }
        self.slabs.clear();
        self.super_pool.supers.clear();
    }
}

const ROPE_RING_LEN: usize = 32;

struct RopeSlot {
    epoch: u32,
    buf: String,
    ascii: bool,
}

impl RopeSlot {
    const fn new() -> Self {
        Self {
            epoch: 0,
            buf: String::new(),
            ascii: false,
        }
    }
}

struct AotStrRope {
    slots: [RopeSlot; ROPE_RING_LEN],
    active: usize,
    next_epoch: u32,
    history: crate::value::collections::FxHashMap<u32, std::sync::Arc<str>>,
}

impl AotStrRope {
    fn new() -> Self {
        Self {
            slots: [const { RopeSlot::new() }; ROPE_RING_LEN],
            active: 0,
            next_epoch: 0,
            history: crate::value::collections::FxHashMap::default(),
        }
    }

    #[inline]
    fn lookup_slice(&self, ep: u32, len: usize) -> Option<&str> {
        for slot in &self.slots {
            if slot.epoch == ep {
                return slot.buf.get(..len);
            }
        }
        self.history.get(&ep).and_then(|s| s.get(..len))
    }
}

thread_local! {
    static CALL_SLAB_ALLOCS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Thread-local slab stats flushed into globals on sweep in multithreaded
    /// mode to eliminate cross-core L3 cache-line contention on every call exit (`OPT-5`).
    static TL_LAST_SLAB_ALLOCS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static TL_MAX_SLAB_ALLOCS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static TL_COMPLETED_SLAB_ALLOCS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Sparse `(depth, prev_allocs)` stack pushed only when `prev_allocs != 0` (`AOT-3`).
    static CALL_ALLOC_STACK: std::cell::RefCell<Vec<(usize, u64)>> = const { std::cell::RefCell::new(Vec::new()) };
    static CALL_ALLOC_STACK_LEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// All reclaimable heap `Box<Value>` pointers allocated on this thread plus
    /// recycled dead boxes (`free`) reused in LIFO order by `alloc_heap_v2`.
    static AOT_HEAP: RefCell<AotHeapState> = const { RefCell::new(AotHeapState::new()) };
    /// Thread-local 8-slot ring buffer + overflow history for `ValueV2::TAG_ROPE` /
    /// `ValueV2::TAG_ROPE_ASCII`: reuses ring buffers in-place with zero heap
    /// allocation when overwritten epochs are no longer rooted in `ROOT_FRAMES`.
    static AOT_ROPE: RefCell<AotStrRope> = RefCell::new(AotStrRope::new());
    /// Active compiled function frame root arrays: `(base_ptr, num_slots)`.
    static ROOT_FRAMES: RefCell<Vec<(*const ValueV2, usize)>> = const { RefCell::new(Vec::new()) };
    /// Permanent static module-global `ValueV2` root arrays registered by `entry` (`AOT-4`).
    static STATIC_ROOTS: RefCell<Vec<(*const ValueV2, usize)>> = const { RefCell::new(Vec::new()) };
    /// Pinned static string literal cache keyed by `(ptr_addr, byte_len)`.
    static STATIC_STR_CACHE: RefCell<crate::value::collections::FxHashMap<(usize, usize), *mut Value>> =
        RefCell::new(crate::value::collections::FxHashMap::default());
    /// Tracks recently allocated heap container count so `json_parse` reclaims dead
    /// trees into thread-local container pools before pool starvation occurs.
    static CONTAINER_ALLOC_PRESSURE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Throttle global `REGISTRY.try_lock()` pruning across concurrent AOT sweeps (`PERF-MT1`).
    static MT_PRUNE_TICK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Thread-local cached `NativeCtx` (`PERF-MT1`): eliminates global `SCHED.lock()`
    /// mutex serialization and `Arc<Scheduler>` refcount cache-line bouncing across
    /// concurrent AOT worker threads calling stdlib natives.
    static TLS_NATIVE_CTX: RefCell<Option<NativeCtx>> = const { RefCell::new(None) };
}

/// Borrow a thread-local `NativeCtx` without locking global `SCHED` or cloning
/// `Arc<Scheduler>` per call (`PERF-MT1`). Re-entrant safe via shared `RefCell::borrow`.
#[inline]
fn with_native_ctx<R>(f: impl FnOnce(&NativeCtx) -> R) -> R {
    let mut f = Some(f);
    if let Ok(Some(val)) = TLS_NATIVE_CTX.try_with(|cell| {
        let needs_init = match cell.try_borrow() {
            Ok(b) => match b.as_ref() {
                Some(ctx) => ctx.sched.is_stopped(),
                None => true,
            },
            Err(_) => return None,
        };
        if needs_init {
            if let Ok(mut b) = cell.try_borrow_mut() {
                *b = Some(NativeCtx {
                    sched: Scheduler::shared(),
                });
            } else {
                return None;
            }
        }
        let b = cell.borrow();
        let ctx = b.as_ref().unwrap();
        Some((f.take().unwrap())(ctx))
    }) {
        return val;
    }
    let ctx = NativeCtx {
        sched: Scheduler::shared(),
    };
    (f.take().unwrap())(&ctx)
}

/// Snapshot of allocation accounting counters (current thread + process-wide).
pub fn slab_alloc_stats() -> SlabAllocStats {
    SlabAllocStats {
        slabs_allocated: SLAB_COUNT.load(std::sync::atomic::Ordering::Relaxed),
        current_call_allocs: CALL_SLAB_ALLOCS.with(|c| c.get()),
        last_call_allocs: LAST_CALL_SLAB_ALLOCS.load(std::sync::atomic::Ordering::Relaxed),
        max_call_allocs: MAX_CALL_SLAB_ALLOCS.load(std::sync::atomic::Ordering::Relaxed),
        completed_call_allocs: COMPLETED_CALL_SLAB_ALLOCS
            .load(std::sync::atomic::Ordering::Relaxed),
    }
}

#[inline]
fn is_rope_epoch_rooted(ep: u32) -> bool {
    let in_frames = ROOT_FRAMES.with(|rf| {
        let frames = rf.borrow();
        if frames.is_empty() {
            // Direct Rust unit tests/callbacks without frame registration archive safely.
            return true;
        }
        for &(base, len) in frames.iter() {
            if base.is_null() || len == 0 {
                continue;
            }
            // SAFETY: registered frame roots point to live stack `[len x ValueV2]`.
            let slice = unsafe { std::slice::from_raw_parts(base, len) };
            for v in slice {
                if v.is_rope() && v.rope_epoch() == ep {
                    return true;
                }
            }
        }
        false
    });
    if in_frames {
        return true;
    }
    STATIC_ROOTS.with(|sr| {
        for &(base, len) in sr.borrow().iter() {
            if base.is_null() || len == 0 {
                continue;
            }
            // SAFETY: static module global arrays live for `'static` program lifetime.
            let slice = unsafe { std::slice::from_raw_parts(base, len) };
            for v in slice {
                if v.is_rope() && v.rope_epoch() == ep {
                    return true;
                }
            }
        }
        false
    })
}

fn alloc_rope_into(reserve: usize, ascii: bool, fill: impl FnOnce(&mut String)) -> ValueV2 {
    AOT_ROPE.with(|cell| {
        let mut rope = cell.borrow_mut();
        let idx = rope.active;
        rope.active = (idx + 1) % ROPE_RING_LEN;
        if rope.slots[idx].epoch != 0 && !rope.slots[idx].buf.is_empty() {
            let old_ep = rope.slots[idx].epoch;
            if is_rope_epoch_rooted(old_ep) {
                let old_buf = std::mem::take(&mut rope.slots[idx].buf);
                rope.history
                    .insert(old_ep, std::sync::Arc::<str>::from(old_buf));
            } else {
                rope.slots[idx].buf.clear();
            }
        }
        loop {
            rope.next_epoch = rope.next_epoch.wrapping_add(1);
            let cand = rope.next_epoch;
            if cand != 0
                && !rope.slots.iter().any(|s| s.epoch == cand)
                && !rope.history.contains_key(&cand)
            {
                rope.slots[idx].epoch = cand;
                break;
            }
        }
        let slot = &mut rope.slots[idx];
        if slot.buf.capacity() < reserve {
            let need = reserve.saturating_sub(slot.buf.len());
            slot.buf.reserve(need);
        }
        fill(&mut slot.buf);
        let ep = slot.epoch;
        slot.ascii = ascii;
        let byte_len = slot.buf.len() as u32;
        if ascii {
            ValueV2::from_rope_ascii(ep, byte_len)
        } else {
            ValueV2::from_rope(ep, byte_len)
        }
    })
}

#[inline]
fn alloc_rope_from_str(s: &str, ascii: bool) -> ValueV2 {
    if s.len() <= 15 {
        return ValueV2::from_sso_str(s);
    }
    if s.len() > u32::MAX as usize {
        return alloc_heap_v2(Value::Str(crate::value::ThinArcStr::from(s)));
    }
    alloc_rope_into(s.len(), ascii, |buf| buf.push_str(s))
}

fn alloc_rope_try_write_bytes(
    fill: impl FnOnce(&mut Vec<u8>) -> Result<(), String>,
) -> Result<Option<ValueV2>, String> {
    AOT_ROPE.with(|cell| {
        let Ok(mut rope) = cell.try_borrow_mut() else {
            return Ok(None);
        };
        let idx = rope.active;
        rope.active = (idx + 1) % ROPE_RING_LEN;
        if rope.slots[idx].epoch != 0 && !rope.slots[idx].buf.is_empty() {
            let old_ep = rope.slots[idx].epoch;
            if is_rope_epoch_rooted(old_ep) {
                let old_buf = std::mem::take(&mut rope.slots[idx].buf);
                rope.history
                    .insert(old_ep, std::sync::Arc::<str>::from(old_buf));
            } else {
                rope.slots[idx].buf.clear();
            }
        }
        rope.slots[idx].epoch = 0;

        let mut bytes = std::mem::take(&mut rope.slots[idx].buf).into_bytes();
        bytes.clear();
        if let Err(e) = fill(&mut bytes) {
            bytes.clear();
            rope.slots[idx].buf = String::from_utf8(bytes).unwrap_or_default();
            return Err(e);
        }
        if bytes.len() <= 15 {
            let v = ValueV2::from_sso_bytes(&bytes);
            bytes.clear();
            rope.slots[idx].buf = String::from_utf8(bytes).unwrap_or_default();
            return Ok(Some(v));
        }
        let ascii = bytes.is_ascii();
        let s = if ascii {
            // SAFETY: `bytes.is_ascii()` verified every byte is `< 0x80`, which is valid UTF-8.
            unsafe { String::from_utf8_unchecked(bytes) }
        } else {
            match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(e) => {
                    let mut recycled = e.into_bytes();
                    recycled.clear();
                    rope.slots[idx].buf = String::from_utf8(recycled).unwrap_or_default();
                    return Err("json_write: invalid UTF-8 output".to_string());
                }
            }
        };
        if s.len() > u32::MAX as usize {
            let heap = alloc_heap_v2(Value::Str(crate::value::ThinArcStr::from(s.as_str())));
            drop(s);
            return Ok(Some(heap));
        }
        let ep = loop {
            rope.next_epoch = rope.next_epoch.wrapping_add(1);
            let cand = rope.next_epoch;
            if cand != 0
                && !rope.slots.iter().any(|s| s.epoch == cand)
                && !rope.history.contains_key(&cand)
            {
                break cand;
            }
        };
        let byte_len = s.len() as u32;
        rope.slots[idx].epoch = ep;
        rope.slots[idx].buf = s;
        rope.slots[idx].ascii = ascii;
        Ok(Some(if ascii {
            ValueV2::from_rope_ascii(ep, byte_len)
        } else {
            ValueV2::from_rope(ep, byte_len)
        }))
    })
}

#[inline]
fn with_rope_str<R>(v: ValueV2, f: impl FnOnce(&str) -> R) -> Option<R> {
    if !v.is_rope() {
        return None;
    }
    let ep = v.rope_epoch();
    let len = v.rope_len();
    AOT_ROPE.with(|cell| {
        let rope = cell.borrow();
        rope.lookup_slice(ep, len).map(f)
    })
}

#[inline]
fn with_str_v2<R>(v: ValueV2, f: impl FnOnce(&str) -> R) -> Option<R> {
    if v.is_sso() {
        #[cfg(target_endian = "little")]
        {
            let len = v.sso_len();
            // SAFETY: `v` is a `#[repr(C)]` `ValueV2 { u64, u64 }` (16 bytes). On
            // little-endian targets, bytes `1..1 + len` (`len <= 15`) hold valid
            // UTF-8 written exclusively by `ValueV2` SSO constructors.
            // SAFETY: AOT runtime trampoline arguments and pointers satisfy the compiled calling-convention invariants.
            let s = unsafe {
                let slice =
                    std::slice::from_raw_parts((&v as *const ValueV2 as *const u8).add(1), len);
                std::str::from_utf8_unchecked(slice)
            };
            return Some(f(s));
        }
        #[cfg(not(target_endian = "little"))]
        {
            return v.with_sso_str(f);
        }
    }
    if v.is_rope() {
        return with_rope_str(v, f);
    }
    if let Some(Value::Str(s)) = deref_heap(v) {
        return Some(f(s.as_ref()));
    }
    None
}

/// Allocate a reclaimable `TAG_HEAP` `Value` slot from this thread's 4 KiB
/// `AOT_HEAP` slab arena (`GC-03`), reusing swept slots in O(1) LIFO order
/// before bumping a new slab slot.
#[inline]
fn alloc_heap_v2(v: Value) -> ValueV2 {
    CALL_SLAB_ALLOCS.with(|c| c.set(c.get() + 1));
    let ptr = AOT_HEAP.with(|h| h.borrow_mut().alloc_slot(v));
    ValueV2::from_heap_ptr(ptr)
}

#[cold]
#[inline(never)]
fn value_ref_to_v2_slow(v: &Value) -> ValueV2 {
    match v {
        Value::Str(s) if s.len() <= 15 => ValueV2::from_sso_str(s.as_ref()),
        other => alloc_heap_v2(other.clone()),
    }
}

/// Convert a `&Value` reference into `ValueV2`: scalars stay inline without
/// TLS/heap allocation or SEH frames on leaf fast paths.
#[inline(always)]
fn value_ref_to_v2(v: &Value) -> ValueV2 {
    match v {
        Value::Null => ValueV2::NULL,
        Value::Bool(b) => ValueV2::from_bool(*b),
        Value::Int(n) => ValueV2::from_int(*n),
        Value::Float(f) => ValueV2::from_float(*f),
        Value::Ptr(addr) => {
            if *addr == 0 {
                ValueV2::NULL
            } else {
                ValueV2::from_ptr(*addr)
            }
        }
        other => value_ref_to_v2_slow(other),
    }
}

/// Convert a Rust `Value` to `ValueV2`: scalars and short strings are inline
/// (zero allocation), larger objects allocate a reclaimable `AOT_HEAP` box.
#[inline]
fn from_value_v2(v: Value) -> ValueV2 {
    match v {
        Value::Null => ValueV2::NULL,
        Value::Bool(b) => ValueV2::from_bool(b),
        Value::Int(n) => ValueV2::from_int(n),
        Value::Float(f) => ValueV2::from_float(f),
        Value::Ptr(addr) => {
            if addr == 0 {
                ValueV2::NULL
            } else {
                ValueV2::from_ptr(addr)
            }
        }
        Value::Str(s) if s.len() <= 15 => ValueV2::from_sso_str(s.as_ref()),
        other => alloc_heap_v2(other),
    }
}

/// Convert a Rust `Value` to a pinned `ValueV2` (never swept by `AOT_HEAP`),
/// used for global cache slots.
#[inline]
fn alloc_pinned_v2(v: Value) -> ValueV2 {
    match v {
        Value::Null => ValueV2::NULL,
        Value::Bool(b) => ValueV2::from_bool(b),
        Value::Int(n) => ValueV2::from_int(n),
        Value::Float(f) => ValueV2::from_float(f),
        Value::Ptr(addr) => {
            if addr == 0 {
                ValueV2::NULL
            } else {
                ValueV2::from_ptr(addr)
            }
        }
        other => ValueV2::from_heap_ptr(Box::into_raw(Box::new(other))),
    }
}

/// Register a compiled function's stack-allocated `[len x ValueV2]` frame
/// slots as precise GC roots for the duration of the call (DP-1 / RT-2).
///
/// Always pushes an entry (even when `len == 0`) so every paired
/// `spid3r_frame_enter` / `spid3r_frame_exit` stays strictly balanced and can
/// never pop a caller's frame prematurely.
#[no_mangle]
pub extern "C" fn spid3r_frame_enter(slots: *const ValueV2, len: usize) {
    ROOT_FRAMES.with(|rf| rf.borrow_mut().push((slots, len)));
}

/// Register a permanent static `[len x ValueV2]` module-global root array (`AOT-4`).
#[no_mangle]
pub extern "C" fn spid3r_root_static(slots: *const ValueV2, len: usize) {
    if !slots.is_null() && len > 0 {
        STATIC_ROOTS.with(|sr| sr.borrow_mut().push((slots, len)));
    }
}

#[inline]
fn record_call_slab_allocs(used: u64) {
    if crate::value::is_multithreaded() {
        TL_LAST_SLAB_ALLOCS.with(|c| c.set(used));
        if used != 0 {
            TL_MAX_SLAB_ALLOCS.with(|c| {
                if used > c.get() {
                    c.set(used);
                }
            });
            TL_COMPLETED_SLAB_ALLOCS.with(|c| c.set(c.get().saturating_add(used)));
        }
    } else if used != 0 {
        LAST_CALL_SLAB_ALLOCS.store(used, std::sync::atomic::Ordering::Relaxed);
        MAX_CALL_SLAB_ALLOCS.fetch_max(used, std::sync::atomic::Ordering::Relaxed);
        COMPLETED_CALL_SLAB_ALLOCS.fetch_add(used, std::sync::atomic::Ordering::Relaxed);
    } else if LAST_CALL_SLAB_ALLOCS.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        LAST_CALL_SLAB_ALLOCS.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

#[inline]
fn flush_tl_slab_stats() {
    let completed = TL_COMPLETED_SLAB_ALLOCS.with(|c| c.replace(0));
    if completed != 0 {
        COMPLETED_CALL_SLAB_ALLOCS.fetch_add(completed, std::sync::atomic::Ordering::Relaxed);
    }
    let max_v = TL_MAX_SLAB_ALLOCS.with(|c| c.replace(0));
    if max_v != 0 {
        MAX_CALL_SLAB_ALLOCS.fetch_max(max_v, std::sync::atomic::Ordering::Relaxed);
    }
    let last_v = TL_LAST_SLAB_ALLOCS.with(|c| c.get());
    if last_v != 0 {
        LAST_CALL_SLAB_ALLOCS.store(last_v, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Unregister the current compiled function's frame roots on return/unwind.
#[no_mangle]
pub extern "C" fn spid3r_frame_exit() {
    ROOT_FRAMES.with(|rf| {
        rf.borrow_mut().pop();
    });
    let used = CALL_SLAB_ALLOCS.with(|c| c.get());
    if used != 0 {
        record_call_slab_allocs(used);
        CALL_SLAB_ALLOCS.with(|c| c.set(0));
    }
}

/// RAII guard for Rust-to-compiled root frames so `ROOT_FRAMES` stays strictly
/// balanced across normal returns, early error returns, and unwinding.
struct FrameRootGuard;

impl FrameRootGuard {
    #[inline]
    fn new(slots: *const ValueV2, len: usize) -> Self {
        spid3r_frame_enter(slots, len);
        Self
    }
}

impl Drop for FrameRootGuard {
    #[inline]
    fn drop(&mut self) {
        spid3r_frame_exit();
    }
}

/// Sweep unreachable `AOT_HEAP` slab allocations and stale `AOT_ROPE`
/// history epochs using zero-alloc per-slab 256-bit mark bitsets (`P5-2`),
/// returning reclaimed containers to thread-local pools.
fn sweep_aot_heap_now() {
    AOT_SWEEPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    flush_tl_slab_stats();
    let has_rope_history = AOT_ROPE.with(|r| !r.borrow().history.is_empty());
    let mut live_epochs = crate::value::collections::FxHashSet::default();
    let keep_slabs = if crate::value::is_multithreaded() {
        // PERF-MT1 + GC-03: retain 4 warm 4 KiB slabs (1024 slots = 16 KiB) per
        // worker thread so tight allocation loops recycle entirely inside TLS
        // without hitting the global allocator (`spid3r_spawn` trims to 2 slabs
        // when each task finishes).
        4
    } else {
        16
    };
    AOT_HEAP.with(|h| {
        let mut st = h.borrow_mut();
        let retired_len = st.retired_boxes.len();
        let mut retired_inline = [false; 64];
        let mut retired_overflow = if retired_len > 64 {
            vec![false; retired_len]
        } else {
            Vec::new()
        };
        let mut mark_slice = |slice: &[ValueV2]| {
            for v in slice {
                if v.is_heap() {
                    let ptr = v.as_heap_ptr();
                    let addr = ptr as usize;
                    if !st.mark_ptr(addr) && retired_len > 0 {
                        if let Some(pos) = st.retired_boxes.iter().position(|&rp| rp == ptr) {
                            if retired_len > 64 {
                                retired_overflow[pos] = true;
                            } else {
                                retired_inline[pos] = true;
                            }
                        }
                    }
                } else if has_rope_history && v.is_rope() {
                    live_epochs.insert(v.rope_epoch());
                }
            }
        };
        ROOT_FRAMES.with(|rf| {
            for &(base, len) in rf.borrow().iter() {
                if base.is_null() || len == 0 {
                    continue;
                }
                // SAFETY: each active frame registered its stack-allocated
                // `[len x ValueV2]` array on entry and pops it before returning.
                let slice = unsafe { std::slice::from_raw_parts(base, len) };
                mark_slice(slice);
            }
        });
        STATIC_ROOTS.with(|sr| {
            for &(base, len) in sr.borrow().iter() {
                if base.is_null() || len == 0 {
                    continue;
                }
                // SAFETY: static module global arrays live for `'static` program lifetime.
                let slice = unsafe { std::slice::from_raw_parts(base, len) };
                mark_slice(slice);
            }
        });
        st.sweep_marked();
        for ri in (0..retired_len).rev() {
            let kept = if retired_len > 64 {
                retired_overflow[ri]
            } else {
                retired_inline[ri]
            };
            if !kept {
                let ptr = st.retired_boxes.swap_remove(ri);
                // SAFETY: `ptr` was allocated via `Box::into_raw` in `GlobalCell::make_st_box`
                // and is unreachable from all frame/static roots.
                let old = unsafe { *Box::from_raw(ptr) };
                collections::recycle_or_drop(old);
            }
        }
        st.trim_empty_slabs(keep_slabs);
    });
    CONTAINER_ALLOC_PRESSURE.with(|c| c.set(0));
    if has_rope_history {
        AOT_ROPE.with(|r| {
            let mut rope = r.borrow_mut();
            rope.history.retain(|ep, _| live_epochs.contains(ep));
            if rope.history.capacity() > 256 && rope.history.len() < rope.history.capacity() / 4 {
                let target = rope.history.len().saturating_mul(2).max(64);
                rope.history.shrink_to(target);
            }
        });
    }
    if crate::value::is_multithreaded() {
        let tick = MT_PRUNE_TICK.with(|c| {
            let next = c.get().wrapping_add(1);
            c.set(next);
            next
        });
        if (tick & 15) == 0 {
            crate::value::gc::maybe_collect_mt_highwater();
        }
    }
}

/// Trim idle worker thread-local AOT slabs, rope history, and cached `NativeCtx`
/// handle so parked server workers release memory promptly (`P5-3`).
pub(crate) fn trim_worker_aot_tls() {
    let has_frame_roots = ROOT_FRAMES
        .try_with(|rf| rf.try_borrow().map_or(true, |b| !b.is_empty()))
        .unwrap_or(true);
    let has_static_roots = STATIC_ROOTS
        .try_with(|sr| sr.try_borrow().map_or(true, |b| !b.is_empty()))
        .unwrap_or(true);
    if !has_frame_roots && !has_static_roots {
        let _ = AOT_HEAP.try_with(|h| {
            if let Ok(mut st) = h.try_borrow_mut() {
                for slab in &mut st.slabs {
                    slab.mark = [0; 4];
                }
                st.sweep_marked();
                st.trim_empty_slabs(0);
            }
        });
        let _ = AOT_ROPE.try_with(|r| {
            if let Ok(mut rope) = r.try_borrow_mut() {
                rope.history.clear();
                rope.history.shrink_to_fit();
            }
        });
    } else {
        let _ = AOT_HEAP.try_with(|h| {
            if let Ok(mut st) = h.try_borrow_mut() {
                st.trim_empty_slabs(0);
            }
        });
    }
    let _ = TLS_NATIVE_CTX.try_with(|cell| {
        if let Ok(mut ctx) = cell.try_borrow_mut() {
            *ctx = None;
        }
    });
}

/// Loop-backedge / statement GC safepoint (DP-1 / RT-2). Sweeps unreachable
/// `AOT_HEAP` `Box<Value>` allocations and stale `AOT_ROPE` history epochs
/// when live heap objects, container pressure, or rope history reach threshold.
///
/// Honors `spid3r.gc = false` (from `spid3r.ini` or `SPID3R_GC=0`/`false`) and
/// `memory.gc_threshold` so AOT builds match the interpreter/VM GC switches.
static OS_PRESSURE_LEVEL_FN: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static OS_PRESSURE_SEQ_FN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static LAST_OS_PRESSURE_SEQ: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// Register OS memory-pressure polling callbacks (used by YamOS PAL `P5-5`).
#[no_mangle]
pub extern "C" fn spid3r_set_os_pressure_hook(
    level_fn: Option<extern "C" fn() -> i64>,
    seq_fn: Option<extern "C" fn() -> i64>,
) {
    OS_PRESSURE_LEVEL_FN.store(
        level_fn.map_or(0, |f| f as usize),
        std::sync::atomic::Ordering::Release,
    );
    OS_PRESSURE_SEQ_FN.store(
        seq_fn.map_or(0, |f| f as usize),
        std::sync::atomic::Ordering::Release,
    );
}

/// Cooperative OS memory pressure handler (`P5-5`): triggered by `YAM_NODE_MEMORY`
/// pressure signaling (`level >= 1`). Sweeps AOT heap, returns empty 4 KiB
/// sub-slabs via `MADV_DONTNEED`, unmaps empty 2 MiB SuperSlabs, and runs full YamGC.
#[no_mangle]
pub extern "C" fn spid3r_on_memory_pressure(level: i64) -> i64 {
    sweep_aot_heap_now();
    let keep = if level >= 2 { 0 } else { 1 };
    let dontneed = level >= 1;
    let _ = AOT_HEAP.try_with(|h| {
        if let Ok(mut st) = h.try_borrow_mut() {
            st.trim_empty_slabs_with_mode(keep, dontneed);
        }
    });
    let freed = crate::value::gc::collect_full();
    freed as i64
}

#[no_mangle]
pub extern "C" fn spid3r_gc_safepoint() {
    if !crate::value::gc::auto_enabled() {
        return;
    }
    let level_fn_addr = OS_PRESSURE_LEVEL_FN.load(std::sync::atomic::Ordering::Acquire);
    let seq_fn_addr = OS_PRESSURE_SEQ_FN.load(std::sync::atomic::Ordering::Acquire);
    if level_fn_addr != 0 && seq_fn_addr != 0 {
        // SAFETY: addresses stored by `spid3r_set_os_pressure_hook` are valid `extern "C" fn() -> i64`.
        let seq: i64 = unsafe {
            let f: extern "C" fn() -> i64 = std::mem::transmute(seq_fn_addr);
            f()
        };
        let prev = LAST_OS_PRESSURE_SEQ.load(std::sync::atomic::Ordering::Relaxed);
        if seq > prev {
            LAST_OS_PRESSURE_SEQ.store(seq, std::sync::atomic::Ordering::Relaxed);
            // SAFETY: `level_fn_addr` is a valid `extern "C" fn() -> i64` registered alongside `seq_fn_addr`.
            let lvl: i64 = unsafe {
                let f: extern "C" fn() -> i64 = std::mem::transmute(level_fn_addr);
                f()
            };
            if lvl > 0 {
                let _ = spid3r_on_memory_pressure(lvl);
            }
        }
    }
    if ROOT_FRAMES.with(|rf| rf.borrow().is_empty()) {
        return;
    }
    let cfg_thresh = crate::value::gc::gc_threshold();
    let heap_limit = if cfg_thresh > 0 { cfg_thresh } else { 512 };
    let heap_due = AOT_HEAP.with(|h| h.borrow().live_total >= heap_limit)
        || CONTAINER_ALLOC_PRESSURE.with(|c| c.get() >= 2048);
    let has_rope_history = AOT_ROPE.with(|r| !r.borrow().history.is_empty());
    let rope_due = has_rope_history && AOT_ROPE.with(|r| r.borrow().history.len() >= 1024);
    if !heap_due && !rope_due {
        return;
    }
    sweep_aot_heap_now();
}

// ----------------------------------------------------------------------------
// exception handling — try / catch / finally / throw
//
// The native backend implements exceptions with a thread-local "pending throw"
// flag and *compiled* control flow, not native unwinding: `setjmp`/`longjmp`
// are not exposed by libc on Windows, and Rust panics cannot reliably unwind
// through LLVM-generated frames. Instead, an operation that would throw records
// the value in `THROWN` and returns a placeholder handle; the generated code
// checks `spid3r_threw` right after each such operation and, when a throw is
// pending, branches to the enclosing `try`'s handler (or, with no handler in
// the current function, returns so the throw propagates up to one). The
// handler consumes the value, runs `catch`/`finally`, and re-throws if the
// exception is still pending — mirroring the tree/VM semantics exactly, while
// staying entirely within the compiled frame.
// ----------------------------------------------------------------------------

thread_local! {
    /// The value of the most recent, not-yet-taken Spid3r `throw`.
    static THROWN: RefCell<Option<Value>> = const { RefCell::new(None) };
    /// Lock-free 1-byte shadow flag mirroring `THROWN.is_some()` for O(1) `spid3r_threw()`.
    static THROWN_FLAG: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    /// True when the pending throw came from [`rt_throw`] — a runtime *error*
    /// ("division by zero", an out-of-bounds index, …) rather than a user
    /// `throw`. The tree/VM top-level handlers render these differently
    /// (`error[runtime]: <message>` for errors vs `error[runtime]: uncaught
    /// throw (thrown: <value>)` for user throws), so the uncaught path needs
    /// the distinction. Cleared whenever the pending throw is replaced by a
    /// user throw or consumed by a handler.
    static RUNTIME_ERROR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Raise a thrown value (inline `throw` / rethrow): record it in `THROWN`. The
/// surrounding generated code's post-operation `spid3r_threw` guard then routes
/// control to the enclosing handler.
#[no_mangle]
pub extern "C" fn spid3r_throw(v: *const ValueV2) {
    RUNTIME_ERROR.with(|f| f.set(false));
    let val = if v.is_null() {
        Value::Null
    } else {
        to_owned_v2(v)
    };
    THROWN.with(|t| *t.borrow_mut() = Some(val));
    THROWN_FLAG.with(|f| f.set(1));
}

/// Cancellation check for generated code: returns 1 and raises "task
/// cancelled" when the running task was cancelled, 0 otherwise. Loop bodies
/// call it periodically, so a cancelled native task stops at the next poll
/// instead of running to completion.
#[no_mangle]
pub extern "C" fn spid3r_cancel_check() -> u8 {
    crate::sched::gc_safepoint_poll();
    spid3r_gc_safepoint();
    if crate::sched::current_task_cancelled() {
        rt_throw_v2("task cancelled");
        1
    } else {
        0
    }
}

/// Raise the standard F-9 call depth overflow error from inline AOT depth guards.
#[cold]
#[no_mangle]
pub extern "C" fn spid3r_throw_stack_overflow() {
    rt_throw_v2("stack overflow: call depth limit reached");
}

/// Non-zero when a `throw` is pending. Generated code calls this after every
/// operation that may throw and branches to its handler when it returns non-zero.
#[no_mangle]
pub extern "C" fn spid3r_threw() -> u8 {
    THROWN_FLAG.with(|f| f.get())
}

/// Take the pending thrown value (clearing it) and write it into `out`.
#[no_mangle]
pub extern "C" fn spid3r_take_thrown(out: *mut ValueV2) {
    RUNTIME_ERROR.with(|f| f.set(false));
    THROWN_FLAG.with(|f| f.set(0));
    let v = THROWN
        .with(|t| t.borrow_mut().take())
        .map(from_value_v2)
        .unwrap_or(ValueV2::NULL);
    write_out(out, v);
}

/// Take the pending thrown Rust `Value` directly (internal Rust helper).
fn take_thrown_value() -> Option<Value> {
    RUNTIME_ERROR.with(|f| f.set(false));
    THROWN_FLAG.with(|f| f.set(0));
    THROWN.with(|t| t.borrow_mut().take())
}

/// Report an uncaught throw: print the pending exception and exit with the
/// "user-program error" status (1), matching the tree/VM top-level message.
#[no_mangle]
pub extern "C" fn spid3r_uncaught() -> ! {
    let _ = std::io::stdout().flush();
    let is_runtime_error = RUNTIME_ERROR.with(|f| f.get());
    let shown = THROWN.with(|t| match t.borrow().as_ref() {
        Some(v) => crate::value::display_value(v),
        None => "unknown".to_string(),
    });
    if is_runtime_error {
        eprintln!("error[runtime]: {}", shown);
    } else {
        eprintln!("error[runtime]: uncaught throw (thrown: {})", shown);
    }
    std::process::exit(1);
}

/// Record a runtime error message as a thrown value and return `ValueV2::NULL`.
fn rt_throw_v2(msg: &str) -> ValueV2 {
    RUNTIME_ERROR.with(|f| f.set(true));
    THROWN.with(|t| *t.borrow_mut() = Some(Value::Str(msg.into())));
    THROWN_FLAG.with(|f| f.set(1));
    ValueV2::NULL
}

/// Raise a thrown user value (not just its display string) as the pending
/// exception, so an enclosing `try` rebinds the original value (audit A-9).
fn rt_throw_value_v2(v: Value) -> ValueV2 {
    RUNTIME_ERROR.with(|f| f.set(false));
    THROWN.with(|t| *t.borrow_mut() = Some(v));
    THROWN_FLAG.with(|f| f.set(1));
    ValueV2::NULL
}

/// Run `f` at an `extern "C"` boundary (audit A-12).
///
/// A Rust panic inside the native runtime is an internal bug, and unwinding into
/// generated machine code is undefined; a non-unwinding ABI aborts instead, which
/// loses the script-level diagnostic. Catching the panic here reports it through
/// the runtime's normal error channel: `on_panic` turns it into a pending throw
/// (so the generated `spid3r_threw` guard unwinds the script and the program
/// exits 1 with a message), or supplies a safe sentinel for setup calls.
fn ffi_guard<T>(what: &str, on_panic: impl FnOnce(String) -> T, f: impl FnOnce() -> T) -> T {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            eprintln!(
                "spid3r: internal error in the native runtime ({}): {}",
                what, detail
            );
            on_panic(detail)
        }
    }
}

/// `ffi_guard` for a call that writes a `ValueV2` into `out`: a panic becomes
/// a pending throw, so the script fails cleanly instead of aborting.
fn ffi_v2(out: *mut ValueV2, what: &str, f: impl FnOnce() -> ValueV2) {
    let v = ffi_guard(
        what,
        |detail| rt_throw_v2(&format!("internal error in the native runtime: {}", detail)),
        f,
    );
    write_out(out, v);
}

/// Borrow a C string from generated code without allocating when valid UTF-8.
#[inline]
fn cstr_ref<'a>(p: *const c_char) -> std::borrow::Cow<'a, str> {
    // SAFETY: generated code passes NUL-terminated string constants; null aborts cleanly.
    unsafe {
        if p.is_null() {
            abort("native runtime: null string pointer");
        }
        CStr::from_ptr(p).to_string_lossy()
    }
}

/// Copy a C string from generated code.
fn cstr(p: *const c_char) -> String {
    cstr_ref(p).into_owned()
}

// ----------------------------------------------------------------------------
// stdlib installation
// ----------------------------------------------------------------------------

type FullStdlibResolver = fn(&str) -> Option<std::sync::Arc<crate::value::NativeFn>>;
type JsonWriteHook = fn(&Value) -> Result<crate::value::ThinArcStr, String>;
type JsonWriteBytesHook = fn(&Value, &mut Vec<u8>) -> Result<(), String>;
type JsonParseHook = fn(&str) -> Result<Value, String>;
type HttpTextStrHook = fn(i64, &str) -> Value;
type HttpTextHook = fn(i64, Value) -> Value;
type HttpJsonHook = fn(i64, &Value) -> Result<Value, String>;

static FULL_STDLIB_RESOLVER: OnceLock<FullStdlibResolver> = OnceLock::new();
static JSON_WRITE_HOOK: OnceLock<JsonWriteHook> = OnceLock::new();
static JSON_WRITE_BYTES_HOOK: OnceLock<JsonWriteBytesHook> = OnceLock::new();
static JSON_PARSE_HOOK: OnceLock<JsonParseHook> = OnceLock::new();
static HTTP_TEXT_STR_HOOK: OnceLock<HttpTextStrHook> = OnceLock::new();
static HTTP_TEXT_HOOK: OnceLock<HttpTextHook> = OnceLock::new();
static HTTP_JSON_HOOK: OnceLock<HttpJsonHook> = OnceLock::new();
static RT_CORE_INIT: OnceLock<()> = OnceLock::new();

/// Direct stack-rooted invocation of a 1-argument AOT `CompiledFn` (`NET-02`):
/// avoids heap `Vec` allocation and `CallbackInvoker` cloning on the HTTP reactor
/// hot path while preserving exact AOT rooting and exception propagation.
pub(crate) fn aot_invoke_cfn_1arg(
    cfn: &crate::value::CompiledFn,
    arg: &Value,
) -> Result<Value, String> {
    if cfn.min_arity > 1 || cfn.arity < 1 {
        let want = if cfn.min_arity == cfn.arity {
            format!("{} argument(s)", cfn.arity)
        } else {
            format!("{} to {} argument(s)", cfn.min_arity, cfn.arity)
        };
        return Err(format!("handler expects {}, got 1", want));
    }
    if !enter_call() {
        return Err("stack overflow: call depth limit reached".to_string());
    }
    let live_mark = AOT_HEAP.with(|h| h.borrow().live_total);
    let mut frame_vals = [ValueV2::NULL; 2];
    let base = frame_vals.as_mut_ptr();
    let _frame = FrameRootGuard::new(base, 2);
    // SAFETY: `arg` lives on this stack frame for the entire duration of `(cfn.code)`
    // and AOT runtime trampolines treat `TAG_HEAP` `*mut Value` pointers as immutable
    // handles (cloning via `v2_to_value` whenever storing into globals/containers/captures).
    let arg_v2 = match arg {
        Value::Null => ValueV2::NULL,
        Value::Bool(b) => ValueV2::from_bool(*b),
        Value::Int(i) => ValueV2::from_int(*i),
        Value::Float(f) => ValueV2::from_float(*f),
        _ => ValueV2::from_heap_ptr(arg as *const Value as *mut Value),
    };
    // SAFETY: `base` points to 2 initialized `ValueV2` slots in `frame_vals`.
    unsafe {
        *base = arg_v2;
    }
    let arg_ptr: *const ValueV2 = base as *const ValueV2;
    let mut out = ValueV2::NULL;
    // SAFETY: `cfn.code`, `cfn.env`, `&mut out`, and `&arg_ptr` satisfy the AOT ABI for 1 arg.
    unsafe { (cfn.code)(&mut out, cfn.env, 1, &arg_ptr) };
    leave_call();
    // SAFETY: `base.add(1)` is the dedicated rooted output slot in `frame_vals`.
    unsafe {
        *base.add(1) = out;
    }
    let outcome = if spid3r_threw() != 0 {
        match take_thrown_value() {
            None => Err("handler threw".to_string()),
            Some(v) => Err(crate::value::display_value(&v)),
        }
    } else {
        Ok(v2_to_value(out))
    };
    drop(_frame);
    // OPT-5: When returning to a top-level host callback with zero pre-existing
    // live slots (`live_mark == 0`, `ROOT_FRAMES` empty, `STATIC_ROOTS` empty),
    // immediately drain all `AOT_HEAP` temporaries allocated during this call in
    // O(k), returning `TL_RESP_POOL` `Arc::strong_count` to `1` immediately.
    let can_rewind = live_mark == 0
        && ROOT_FRAMES.with(|rf| rf.borrow().is_empty())
        && STATIC_ROOTS.with(|sr| sr.borrow().is_empty());
    if can_rewind {
        AOT_HEAP.with(|h| {
            h.borrow_mut().drain_all_live();
        });
    }
    outcome
}

/// Sweep thread-local `AOT_HEAP` / `AOT_ROPE` temporaries after an HTTP reactor
/// batch completes so long-lived reactor workers keep peak RSS flat (`NET-02`).
pub(crate) fn aot_reactor_sweep() {
    sweep_aot_heap_now();
}

/// Sweep unrooted thread-local `AOT_HEAP` slots before an explicit `gc_collect()`
/// when running inside an AOT compiled frame (`ROOT_FRAMES` non-empty) so dropped
/// bindings (`x = null; gc_collect();`) reclaim immediately (`GC-03`).
pub(crate) fn aot_sweep_if_rooted() {
    let has_frames = ROOT_FRAMES
        .try_with(|rf| !rf.borrow().is_empty())
        .unwrap_or(false);
    if has_frames {
        sweep_aot_heap_now();
    }
}

fn install_aot_eventloop_invoker() {
    crate::stdlib::eventloop::set_aot_invoker(std::sync::Arc::new(|cb, args| {
        let argc = args.len();
        if argc <= 6 {
            let n = argc + 2;
            let mut frame_vals = [ValueV2::NULL; 8];
            let base = frame_vals.as_mut_ptr();
            let _frame = FrameRootGuard::new(base, n);
            // SAFETY: `n <= 8` is strictly within `frame_vals`.
            unsafe {
                *base = from_value_v2(cb);
                for (i, a) in args.into_iter().enumerate() {
                    *base.add(1 + i) = from_value_v2(a);
                }
            }
            let mut arg_ptrs: [*const ValueV2; 6] = [std::ptr::null(); 6];
            for (i, slot) in arg_ptrs.iter_mut().enumerate().take(argc) {
                // SAFETY: `1 + i < n` is strictly within `frame_vals`.
                *slot = unsafe { base.add(1 + i) as *const ValueV2 };
            }
            let res = spid3r_call_inner_dispatch(base as *const ValueV2, argc, arg_ptrs.as_ptr());
            // SAFETY: `n - 1 < 8` is the dedicated rooted out slot in `frame_vals`.
            unsafe {
                *base.add(n - 1) = res;
            }
            let outcome = if spid3r_threw() != 0 {
                match take_thrown_value() {
                    None => Err("event loop callback threw".to_string()),
                    Some(v) => Err(crate::value::display_value(&v)),
                }
            } else {
                Ok(v2_to_value(res))
            };
            drop(_frame);
            return outcome;
        }
        let n = argc + 2;
        let mut frame_vals = vec![ValueV2::NULL; n];
        let base = frame_vals.as_mut_ptr();
        let _frame = FrameRootGuard::new(base, n);
        // SAFETY: `base` points to `n == args.len() + 2` initialized `ValueV2` slots in `frame_vals`.
        unsafe {
            *base = from_value_v2(cb);
            for (i, a) in args.into_iter().enumerate() {
                *base.add(1 + i) = from_value_v2(a);
            }
        }
        let arg_ptrs: Vec<*const ValueV2> = (1..n - 1)
            .map(|i| {
                // SAFETY: `i < n - 1` is strictly within `frame_vals`.
                unsafe { base.add(i) as *const ValueV2 }
            })
            .collect();
        let res =
            spid3r_call_inner_dispatch(base as *const ValueV2, arg_ptrs.len(), arg_ptrs.as_ptr());
        // SAFETY: `n - 1` is the dedicated rooted out slot in `frame_vals`.
        unsafe {
            *base.add(n - 1) = res;
        }
        let outcome = if spid3r_threw() != 0 {
            match take_thrown_value() {
                None => Err("event loop callback threw".to_string()),
                Some(v) => Err(crate::value::display_value(&v)),
            }
        } else {
            Ok(v2_to_value(res))
        };
        drop(_frame);
        drop(frame_vals);
        outcome
    }));
}

fn builtin_object_class() -> &'static std::sync::Arc<crate::value::CompiledClass> {
    static OBJ: OnceLock<std::sync::Arc<crate::value::CompiledClass>> = OnceLock::new();
    OBJ.get_or_init(|| {
        std::sync::Arc::new(crate::value::CompiledClass {
            name: "Object".to_string(),
            parent: None,
            fields: Vec::new(),
            slot_names: Vec::new(),
            slot_index: crate::value::collections::FxHashMap::default(),
            methods: HashMap::new(),
            ctor: None,
            class_id: 0,
            vtable: Vec::new(),
            vtable_slots: crate::value::collections::FxHashMap::default(),
        })
    })
}

fn rt_init_core() {
    let _ = RT_CORE_INIT.set(());
}

type LazyDefsFn = fn() -> Vec<crate::stdlib::NativeDef>;
type LazyGuardFn = fn(&str) -> Option<crate::vm::NativeImpl>;

struct LazyStdlibGroup {
    defs_fn: LazyDefsFn,
    guard_lookup: Option<LazyGuardFn>,
    resolved: Option<Vec<crate::stdlib::NativeDef>>,
}

static LAZY_STDLIB_GROUPS: Mutex<Vec<LazyStdlibGroup>> = Mutex::new(Vec::new());

fn register_lazy_group(defs_fn: LazyDefsFn, guard_lookup: Option<LazyGuardFn>) {
    let mut groups = LAZY_STDLIB_GROUPS.lock().unwrap();
    let key = defs_fn as usize;
    if groups.iter().any(|g| (g.defs_fn as usize) == key) {
        return;
    }
    groups.push(LazyStdlibGroup {
        defs_fn,
        guard_lookup,
        resolved: None,
    });
}

fn resolve_lazy_stdlib_native(name: &str) -> Option<std::sync::Arc<crate::value::NativeFn>> {
    if let Some(f) = FULL_STDLIB_RESOLVER.get() {
        if let Some(n) = f(name) {
            return Some(n);
        }
    }
    let mut groups = LAZY_STDLIB_GROUPS.lock().unwrap();
    for g in groups.iter_mut() {
        let defs = g.resolved.get_or_insert_with(|| {
            let raw = (g.defs_fn)();
            match g.guard_lookup {
                Some(lookup) => crate::stdlib::policy_checked_defs_with_guard(raw, lookup),
                None => crate::stdlib::policy_checked_defs(raw),
            }
        });
        for &(n, func) in defs.iter() {
            if n == name {
                return Some(std::sync::Arc::new(crate::value::NativeFn {
                    name: n,
                    func,
                }));
            }
        }
    }
    None
}

/// Install the full native stdlib + `Object` into the global table. Called by
/// legacy/selfhost `spid3r_rt_start`; slim builds use `spid3r_rt_start_slim` plus
/// targeted `spid3r_reg_<group>` calls so unused subsystems can be dead-stripped.
pub fn rt_init() {
    rt_init_core();
    let _ = FULL_STDLIB_RESOLVER.set(crate::stdlib::resolve_builtin_native);
    let _ = JSON_WRITE_HOOK.set(crate::stdlib::json_write_arc);
    let _ = JSON_WRITE_BYTES_HOOK.set(crate::stdlib::json_write_into_bytes);
    let _ = JSON_PARSE_HOOK.set(crate::stdlib::json_parse_text);
    let _ = HTTP_TEXT_STR_HOOK.set(crate::stdlib::net::fast_http_text_str);
    let _ = HTTP_TEXT_HOOK.set(crate::stdlib::net::fast_http_text);
    let _ = HTTP_JSON_HOOK.set(crate::stdlib::net::fast_http_json);
    install_aot_eventloop_invoker();
}

#[no_mangle]
pub extern "C" fn spid3r_reg_io() {
    register_lazy_group(crate::stdlib::io_defs, None);
}

#[no_mangle]
pub extern "C" fn spid3r_reg_math() {
    register_lazy_group(crate::stdlib::math_defs, None);
}

#[no_mangle]
pub extern "C" fn spid3r_reg_core() {
    register_lazy_group(crate::stdlib::core_defs, None);
}

#[no_mangle]
pub extern "C" fn spid3r_reg_json() {
    let _ = JSON_WRITE_HOOK.set(crate::stdlib::json_write_arc);
    let _ = JSON_WRITE_BYTES_HOOK.set(crate::stdlib::json_write_into_bytes);
    let _ = JSON_PARSE_HOOK.set(crate::stdlib::json_parse_text);
    register_lazy_group(crate::stdlib::json_defs, None);
}

#[no_mangle]
pub extern "C" fn spid3r_reg_fs() {
    register_lazy_group(
        crate::stdlib::fs_defs,
        Some(crate::stdlib::fs_policy::guarded_fs),
    );
}

#[no_mangle]
pub extern "C" fn spid3r_reg_net() {
    let _ = HTTP_TEXT_STR_HOOK.set(crate::stdlib::net::fast_http_text_str);
    let _ = HTTP_TEXT_HOOK.set(crate::stdlib::net::fast_http_text);
    let _ = HTTP_JSON_HOOK.set(crate::stdlib::net::fast_http_json);
    install_aot_eventloop_invoker();
    register_lazy_group(
        crate::stdlib::net_defs,
        Some(crate::stdlib::fs_policy::guarded_net),
    );
}

#[no_mangle]
pub extern "C" fn spid3r_reg_db() {
    register_lazy_group(
        crate::stdlib::db_defs,
        Some(crate::stdlib::fs_policy::guarded_db),
    );
}

#[no_mangle]
pub extern "C" fn spid3r_reg_media() {
    register_lazy_group(crate::stdlib::media_defs, None);
}

#[no_mangle]
pub extern "C" fn spid3r_reg_tz() {
    register_lazy_group(crate::stdlib::tz_defs, None);
}

#[no_mangle]
pub extern "C" fn spid3r_reg_unicode() {
    register_lazy_group(crate::stdlib::unicode_defs, None);
}

#[no_mangle]
pub extern "C" fn spid3r_reg_crypto() {
    register_lazy_group(crate::stdlib::crypto_defs, None);
}

#[no_mangle]
pub extern "C" fn spid3r_reg_data() {
    register_lazy_group(
        crate::stdlib::data_defs,
        Some(crate::stdlib::fs_policy::guarded_data),
    );
}

#[no_mangle]
pub extern "C" fn spid3r_reg_info() {
    register_lazy_group(crate::stdlib::info_defs, None);
}

// ----------------------------------------------------------------------------
// extern "C" trampolines — value construction
// ----------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn spid3r_value_int(out: *mut ValueV2, v: i64) {
    write_out(out, ValueV2::from_int(v));
}

#[no_mangle]
pub extern "C" fn spid3r_value_float(out: *mut ValueV2, v: f64) {
    write_out(out, ValueV2::from_float(v));
}

#[no_mangle]
pub extern "C" fn spid3r_value_bool(out: *mut ValueV2, v: u8) {
    write_out(out, ValueV2::from_bool(v != 0));
}

#[no_mangle]
pub extern "C" fn spid3r_value_null(out: *mut ValueV2) {
    write_out(out, ValueV2::NULL);
}

#[no_mangle]
pub extern "C" fn spid3r_i64_add(a: i64, b: i64) -> i64 {
    match a.checked_add(b) {
        Some(v) => v,
        None => {
            rt_throw_v2(&format!("integer overflow: {} + {}", a, b));
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn spid3r_i64_sub(a: i64, b: i64) -> i64 {
    match a.checked_sub(b) {
        Some(v) => v,
        None => {
            rt_throw_v2(&format!("integer overflow: {} - {}", a, b));
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn spid3r_i64_mul(a: i64, b: i64) -> i64 {
    match a.checked_mul(b) {
        Some(v) => v,
        None => {
            rt_throw_v2(&format!("integer overflow: {} * {}", a, b));
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn spid3r_i64_div(a: i64, b: i64) -> i64 {
    if b == 0 {
        rt_throw_v2("division by zero");
        return 0;
    }
    match a.checked_div(b) {
        Some(v) => v,
        None => {
            rt_throw_v2(&format!("integer overflow: {} / {}", a, b));
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn spid3r_i64_mod(a: i64, b: i64) -> i64 {
    if b == 0 {
        rt_throw_v2("modulo by zero");
        return 0;
    }
    match a.checked_rem(b) {
        Some(v) => v,
        None => {
            rt_throw_v2(&format!("integer overflow: {} % {}", a, b));
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn spid3r_i64_neg(a: i64) -> i64 {
    match a.checked_neg() {
        Some(v) => v,
        None => {
            rt_throw_v2(&format!("integer overflow: -{}", a));
            0
        }
    }
}

#[no_mangle]
pub extern "C" fn spid3r_to_i64(v: *const ValueV2) -> i64 {
    let val = read_v2(v);
    if val.tag == ValueV2::TAG_INT {
        val.payload as i64
    } else {
        rt_throw_v2("expected integer");
        0
    }
}

/// 1 when the value is an `Int`, 0 otherwise. Never throws.
#[no_mangle]
pub extern "C" fn spid3r_is_int(v: *const ValueV2) -> i8 {
    (read_v2(v).tag == ValueV2::TAG_INT) as i8
}

/// Raw i64 payload of an `Int` value. Call only after `spid3r_is_int`
/// returned 1; any other value yields 0 rather than reading garbage.
#[no_mangle]
pub extern "C" fn spid3r_int_of(v: *const ValueV2) -> i64 {
    let val = read_v2(v);
    if val.tag == ValueV2::TAG_INT {
        val.payload as i64
    } else {
        0
    }
}

#[no_mangle]
pub extern "C" fn spid3r_to_f64(v: *const ValueV2) -> f64 {
    let val = read_v2(v);
    match val.tag {
        ValueV2::TAG_FLOAT => f64::from_bits(val.payload),
        ValueV2::TAG_INT => (val.payload as i64) as f64,
        _ => {
            rt_throw_v2("expected number");
            0.0
        }
    }
}

#[no_mangle]
pub extern "C" fn spid3r_cstr(v: *const ValueV2) -> *mut c_char {
    let val = read_v2(v);
    if val.tag == ValueV2::TAG_NULL {
        return match std::ffi::CString::new("") {
            Ok(c) => c.into_raw(),
            Err(_) => std::ptr::null_mut(),
        };
    }
    if let Some(res) = with_str_v2(val, |text| std::ffi::CString::new(text)) {
        return match res {
            Ok(c) => c.into_raw(),
            Err(_) => {
                rt_throw_v2("string contains a NUL byte");
                std::ptr::null_mut()
            }
        };
    }
    rt_throw_v2("expected string");
    std::ptr::null_mut()
}

#[no_mangle]
pub extern "C" fn spid3r_value_from_cstr(out: *mut ValueV2, p: *const c_char) {
    if p.is_null() {
        write_out(out, ValueV2::NULL);
        return;
    }
    // SAFETY: caller passes a NUL-terminated C string from `extern fn`.
    let text = unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy();
    let v = if text.len() <= 15 {
        ValueV2::from_sso_str(text.as_ref())
    } else {
        alloc_heap_v2(Value::Str(text.into_owned().into()))
    };
    write_out(out, v);
}

/// Build a string from raw bytes (LLVM globals hold the literal bytes).
/// Short literals (`<= 15` bytes) pack inline into `ValueV2` SSO with zero
/// heap or cache lookup; longer literals stay pinned in `STATIC_STR_CACHE`.
#[no_mangle]
pub extern "C" fn spid3r_value_str(out: *mut ValueV2, ptr: *const u8, len: usize) {
    if ptr.is_null() {
        write_out(out, ValueV2::NULL);
        return;
    }
    if len <= 15 {
        // SAFETY: `ptr` points to a compiler-emitted static byte slice of `len` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
        if let Ok(valid) = std::str::from_utf8(bytes) {
            write_out(out, ValueV2::from_sso_str(valid));
            return;
        }
        let lossy = String::from_utf8_lossy(bytes);
        if lossy.len() <= 15 {
            write_out(out, ValueV2::from_sso_str(lossy.as_ref()));
            return;
        }
        let p = Box::into_raw(Box::new(Value::Str(lossy.into_owned().into())));
        write_out(out, ValueV2::from_heap_ptr(p));
        return;
    }
    let key = (ptr as usize, len);
    let cached = STATIC_STR_CACHE.with(|c| c.borrow().get(&key).copied());
    if let Some(p) = cached {
        write_out(out, ValueV2::from_heap_ptr(p));
        return;
    }
    // SAFETY: `ptr` points to a compiler-emitted static byte slice of `len` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    let s: crate::value::ThinArcStr = match std::str::from_utf8(bytes) {
        Ok(valid) => crate::value::ThinArcStr::from(valid),
        Err(_) => String::from_utf8_lossy(bytes).into(),
    };
    let p = Box::into_raw(Box::new(Value::Str(s)));
    STATIC_STR_CACHE.with(|c| {
        c.borrow_mut().insert(key, p);
    });
    write_out(out, ValueV2::from_heap_ptr(p));
}

#[no_mangle]
pub extern "C" fn spid3r_value_from_ptr(out: *mut ValueV2, p: *mut c_void) {
    if p.is_null() {
        write_out(out, ValueV2::NULL);
    } else {
        write_out(out, ValueV2::from_ptr(p as usize));
    }
}

#[no_mangle]
pub extern "C" fn spid3r_to_ptr(v: *const ValueV2) -> *mut c_void {
    let val = read_v2(v);
    match val.tag {
        ValueV2::TAG_PTR => val.payload as usize as *mut c_void,
        ValueV2::TAG_NULL => std::ptr::null_mut(),
        _ => {
            rt_throw_v2("expected pointer");
            std::ptr::null_mut()
        }
    }
}

/// Store a pointer element at `buf[idx]`, used by the selfhost LLVM codegen
/// to build C pointer arrays without converting `ptr` handles to integers.
#[no_mangle]
pub extern "C" fn spid3r_ptr_slot_set(buf: *mut *mut c_void, idx: i64, val: *mut c_void) {
    if buf.is_null() || idx < 0 {
        rt_throw_v2("spid3r_ptr_slot_set: invalid buffer or negative index");
        return;
    }
    // SAFETY: Caller passes a valid heap-allocated pointer array with at least `idx + 1` pointer slots.
    unsafe {
        *buf.add(idx as usize) = val;
    }
}

// ----------------------------------------------------------------------------
// extern "C" trampolines — operators
// ----------------------------------------------------------------------------

/// BinOp discriminant, matching `ast::BinOp` declaration order.
pub fn binop_from_u8(op: u8) -> Option<BinOp> {
    Some(match op {
        0 => BinOp::Add,
        1 => BinOp::Sub,
        2 => BinOp::Mul,
        3 => BinOp::Div,
        4 => BinOp::Mod,
        5 => BinOp::Eq,
        6 => BinOp::Ne,
        7 => BinOp::Lt,
        8 => BinOp::Le,
        9 => BinOp::Gt,
        10 => BinOp::Ge,
        _ => return None,
    })
}

pub fn unop_from_u8(op: u8) -> Option<UnOp> {
    Some(match op {
        0 => UnOp::Not,
        1 => UnOp::Neg,
        _ => return None,
    })
}

/// Decode `spid3r_binop` op code (`0..=10` regular ops, `11..=15` in-place
/// compound assignments `+=`..`%=` trying `__iadd__`..`__imod__` first).
fn binop_and_inplace_from_u8(op: u8) -> Option<(BinOp, Option<&'static str>)> {
    Some(match op {
        0 => (BinOp::Add, None),
        1 => (BinOp::Sub, None),
        2 => (BinOp::Mul, None),
        3 => (BinOp::Div, None),
        4 => (BinOp::Mod, None),
        5 => (BinOp::Eq, None),
        6 => (BinOp::Ne, None),
        7 => (BinOp::Lt, None),
        8 => (BinOp::Le, None),
        9 => (BinOp::Gt, None),
        10 => (BinOp::Ge, None),
        11 => (BinOp::Add, Some("__iadd__")),
        12 => (BinOp::Sub, Some("__isub__")),
        13 => (BinOp::Mul, Some("__imul__")),
        14 => (BinOp::Div, Some("__idiv__")),
        15 => (BinOp::Mod, Some("__imod__")),
        _ => return None,
    })
}

/// The dunder pair a binary operator overloads — the same set the tree
/// interpreter (`operator_call`) and the VM (`try_operator`) dispatch (`LB-32`).
fn overload_dunders(op: BinOp) -> Option<(&'static str, &'static str)> {
    Some(match op {
        BinOp::Add => ("__add__", "__radd__"),
        BinOp::Sub => ("__sub__", "__rsub__"),
        BinOp::Mul => ("__mul__", "__rmul__"),
        BinOp::Div => ("__div__", "__rdiv__"),
        BinOp::Mod => ("__mod__", "__rmod__"),
        BinOp::Eq => ("__eq__", "__eq__"),
        BinOp::Ne => ("__ne__", "__ne__"),
        BinOp::Lt => ("__lt__", "__gt__"),
        BinOp::Le => ("__le__", "__ge__"),
        BinOp::Gt => ("__gt__", "__lt__"),
        BinOp::Ge => ("__ge__", "__le__"),
    })
}

/// Invoke a callable value natively (the map-dunder route of operator
/// overloading). Arity checking, `Native`/`NativeClosure` dispatch and
/// construction all go through the shared `spid3r_call_inner`, so the
/// semantics — including the arity diagnostic — match a direct call.
fn native_call_value(f: Value, args: Vec<Value>) -> Result<Value, String> {
    let n = args.len() + 2;
    let mut frame_vals = vec![ValueV2::NULL; n];
    let base = frame_vals.as_mut_ptr();
    let _frame = FrameRootGuard::new(base, n);
    // SAFETY: `base` points to `n == args.len() + 2` initialized `ValueV2` slots in `frame_vals`.
    unsafe {
        *base = from_value_v2(f);
        for (i, a) in args.into_iter().enumerate() {
            *base.add(1 + i) = from_value_v2(a);
        }
    }
    let argv: Vec<*const ValueV2> = (1..n - 1)
        .map(|i| {
            // SAFETY: `i < n - 1` is strictly within `frame_vals`.
            unsafe { base.add(i) as *const ValueV2 }
        })
        .collect();
    let r = spid3r_call_inner(base as *const ValueV2, argv.len(), argv.as_ptr());
    // SAFETY: `n - 1` is the dedicated rooted out slot in `frame_vals`.
    unsafe {
        *base.add(n - 1) = r;
    }
    let val = v2_to_value(r);
    drop(_frame);
    drop(frame_vals);
    Ok(val)
}

fn call_cfn_method(cfn: &CompiledFn, method: &str, args: &[Value]) -> Result<Value, String> {
    let argc = args.len();
    if argc < cfn.min_arity || argc > cfn.arity {
        return Err(format!(
            "{} expects {} argument(s), got {}",
            method, cfn.arity, argc
        ));
    }
    if !enter_call() {
        return Err("stack overflow: call depth limit reached".to_string());
    }
    let n = argc + 1;
    let mut frame_vals = vec![ValueV2::NULL; n];
    let base = frame_vals.as_mut_ptr();
    let _frame = FrameRootGuard::new(base, n);
    // SAFETY: `base` points to `n == argc + 1` initialized `ValueV2` slots in `frame_vals`.
    unsafe {
        for (i, a) in args.iter().enumerate() {
            *base.add(i) = from_value_v2(a.clone());
        }
    }
    let argv: Vec<*const ValueV2> = (0..argc)
        .map(|i| {
            // SAFETY: `i < argc < n` is strictly within `frame_vals`.
            unsafe { base.add(i) as *const ValueV2 }
        })
        .collect();
    // SAFETY: `argc < n` is the dedicated rooted out slot, and `cfn.code` matches the AOT ABI.
    unsafe {
        let out_ptr = base.add(argc);
        (cfn.code)(out_ptr, cfn.env, argc, argv.as_ptr());
    }
    leave_call();
    // SAFETY: `argc < n` is valid and initialized by `cfn.code`.
    let out = unsafe { *base.add(argc) };
    let val = v2_to_value(out);
    drop(_frame);
    drop(frame_vals);
    Ok(val)
}

/// Operator overloading in compiled code — the native half of the VM's
/// `OpCode::Add` dispatch (`try_operator`): a map carries the dunder as a
/// value, a compiled class instance carries it as a method resolved through
/// the class chain. `None` means "no overload": the caller falls back to the
/// shared `vm_eval_binary`/`vm_eval_unary` and reports its usual type error,
/// exactly like the tree and VM engines.
fn native_try_operator(l: &Value, r: &Value, method: &str) -> Option<Result<Value, String>> {
    match l {
        Value::Map(_) => {
            let f = collections::index_get(l, &Value::Str(method.into())).ok()?;
            // Same callable filter as the engines: a non-callable dunder is
            // "no overload", not an error.
            if !matches!(
                f,
                Value::Cfn(_) | Value::Native(_) | Value::NativeClosure(_) | Value::CClass(_)
            ) {
                return None;
            }
            Some(native_call_value(f, vec![l.clone(), r.clone()]))
        }
        Value::CInstance(inst) => {
            let class = inst.lock().unwrap().class.clone();
            let (_, cfn) = find_method_cclass(&class, method)?;
            Some(call_cfn_method(&cfn, method, &[l.clone(), r.clone()]))
        }
        _ => None,
    }
}

/// Unary counterpart (`__neg__`): the receiver alone, no right-hand operand.
fn native_try_unary_operator(v: &Value, method: &str) -> Option<Result<Value, String>> {
    match v {
        Value::Map(_) => {
            let f = collections::index_get(v, &Value::Str(method.into())).ok()?;
            if !matches!(
                f,
                Value::Cfn(_) | Value::Native(_) | Value::NativeClosure(_) | Value::CClass(_)
            ) {
                return None;
            }
            Some(native_call_value(f, vec![v.clone()]))
        }
        Value::CInstance(inst) => {
            let class = inst.lock().unwrap().class.clone();
            let (_, cfn) = find_method_cclass(&class, method)?;
            Some(call_cfn_method(&cfn, method, std::slice::from_ref(v)))
        }
        _ => None,
    }
}

/// Ternary counterpart (`__setitem__`) for compiled class instances (`LB-32`).
fn native_try_ternary_operator(
    obj: &Value,
    a: &Value,
    b: &Value,
    method: &str,
) -> Option<Result<Value, String>> {
    match obj {
        Value::CInstance(inst) => {
            let class = inst.lock().unwrap().class.clone();
            let (_, cfn) = find_method_cclass(&class, method)?;
            Some(call_cfn_method(
                &cfn,
                method,
                &[obj.clone(), a.clone(), b.clone()],
            ))
        }
        _ => None,
    }
}

enum NativeStringify {
    Str(crate::value::ThinArcStr),
    ThrownAlready,
    Err(String),
}

fn native_stringify_value(v: &Value) -> NativeStringify {
    match v {
        Value::Int(i) => NativeStringify::Str(crate::stdlib::int_to_string_value(*i)),
        Value::Str(s) => NativeStringify::Str(s.clone()),
        Value::CInstance(_) | Value::Map(_) => match native_try_unary_operator(v, "__str__") {
            Some(Ok(val)) => {
                if spid3r_threw() != 0 {
                    NativeStringify::ThrownAlready
                } else {
                    match val {
                        Value::Str(s) => NativeStringify::Str(s),
                        other => NativeStringify::Err(format!(
                            "__str__ must return a string, got {}",
                            crate::value::type_name(&other)
                        )),
                    }
                }
            }
            Some(Err(msg)) => {
                if spid3r_threw() != 0 {
                    NativeStringify::ThrownAlready
                } else {
                    NativeStringify::Err(msg)
                }
            }
            None => NativeStringify::Str(crate::value::display_value(v).into()),
        },
        other => NativeStringify::Str(crate::value::display_value(other).into()),
    }
}

#[inline]
fn is_str_v2(v: ValueV2) -> bool {
    v.is_sso() || v.is_rope() || matches!(deref_heap(v), Some(Value::Str(_)))
}

fn concat_str_v2(lv: ValueV2, rv: ValueV2) -> Option<ValueV2> {
    if lv.is_sso() && rv.is_sso() {
        let llen = lv.sso_len();
        let rlen = rv.sso_len();
        let total = llen + rlen;
        if total <= 7 {
            let l_bytes = lv.tag >> 8;
            let r_bytes = rv.tag >> 8;
            let new_tag =
                (ValueV2::TAG_SSO_BASE + total as u64) | ((l_bytes | (r_bytes << (llen * 8))) << 8);
            return Some(ValueV2 {
                tag: new_tag,
                payload: 0,
            });
        }
        if total <= 15 {
            let mut lbuf = [0u8; 16];
            let mut rbuf = [0u8; 16];
            lv.write_sso_bytes(&mut lbuf);
            rv.write_sso_bytes(&mut rbuf);
            let mut combined = [0u8; 15];
            combined[..llen].copy_from_slice(&lbuf[1..1 + llen]);
            combined[llen..total].copy_from_slice(&rbuf[1..1 + rlen]);
            return Some(ValueV2::from_sso_bytes(&combined[..total]));
        }
    }
    if !(is_str_v2(lv) && is_str_v2(rv)) {
        return None;
    }

    let mut l_sso_buf = [0u8; 16];
    let mut r_sso_buf = [0u8; 16];
    let l_sso_slice: Option<&str> = if lv.is_sso() {
        let llen = lv.write_sso_bytes(&mut l_sso_buf);
        std::str::from_utf8(&l_sso_buf[1..1 + llen]).ok()
    } else {
        None
    };
    let r_sso_slice: Option<&str> = if rv.is_sso() {
        let rlen = rv.write_sso_bytes(&mut r_sso_buf);
        std::str::from_utf8(&r_sso_buf[1..1 + rlen]).ok()
    } else {
        None
    };
    let l_heap: Option<&str> = match deref_heap(lv) {
        Some(Value::Str(s)) => Some(s.as_ref()),
        _ => None,
    };
    let r_heap: Option<&str> = match deref_heap(rv) {
        Some(Value::Str(s)) => Some(s.as_ref()),
        _ => None,
    };

    let direct_total: Option<Option<ValueV2>> = AOT_ROPE.with(|cell| {
        let mut rope = cell.borrow_mut();
        let l_len = if let Some(s) = l_sso_slice.or(l_heap) {
            s.len()
        } else {
            lv.rope_len()
        };
        let r_len = if let Some(s) = r_sso_slice.or(r_heap) {
            s.len()
        } else {
            rv.rope_len()
        };
        let total = l_len + r_len;

        if total <= 15 {
            let mut combined = [0u8; 15];
            let l_src: &str = match l_sso_slice.or(l_heap) {
                Some(s) => s,
                None => match rope.lookup_slice(lv.rope_epoch(), l_len) {
                    Some(s) => s,
                    None => return None,
                },
            };
            combined[..l_len].copy_from_slice(l_src.as_bytes());
            let r_src: &str = match r_sso_slice.or(r_heap) {
                Some(s) => s,
                None => match rope.lookup_slice(rv.rope_epoch(), r_len) {
                    Some(s) => s,
                    None => return None,
                },
            };
            combined[l_len..total].copy_from_slice(r_src.as_bytes());
            return Some(Some(ValueV2::from_sso_bytes(&combined[..total])));
        }

        // O(1) amortized tail append on a matching ring slot buffer.
        if lv.is_rope() && total <= u32::MAX as usize {
            let lep = lv.rope_epoch();
            if let Some(i) = rope
                .slots
                .iter()
                .position(|s| s.epoch == lep && s.buf.len() == l_len)
            {
                let r_owned: Option<String> = if r_sso_slice.is_some() || r_heap.is_some() {
                    None
                } else {
                    match rope.lookup_slice(rv.rope_epoch(), r_len) {
                        Some(s) if rv.is_rope() && rv.rope_epoch() == lep => Some(s.to_owned()),
                        Some(_) => None,
                        None => return None,
                    }
                };
                if let Some(rs) = r_sso_slice.or(r_heap).or(r_owned.as_deref()) {
                    let r_ascii = rs.is_ascii();
                    rope.slots[i].buf.push_str(rs);
                    rope.slots[i].ascii &= r_ascii;
                } else {
                    let rep = rv.rope_epoch();
                    let r_idx = rope.slots.iter().position(|s| s.epoch == rep);
                    if let Some(j) = r_idx {
                        let (src, dst) = if j < i {
                            let (lo, hi) = rope.slots.split_at_mut(i);
                            (&lo[j], &mut hi[0])
                        } else {
                            let (lo, hi) = rope.slots.split_at_mut(j);
                            (&hi[0], &mut lo[i])
                        };
                        let rs = src.buf.get(..r_len)?;
                        let r_ascii = rs.is_ascii();
                        dst.buf.push_str(rs);
                        dst.ascii &= r_ascii;
                    } else {
                        let arc = rope.history.get(&rep).cloned()?;
                        let rs = arc.get(..r_len)?;
                        let r_ascii = rs.is_ascii();
                        rope.slots[i].buf.push_str(rs);
                        rope.slots[i].ascii &= r_ascii;
                    }
                }
                let new_len = rope.slots[i].buf.len() as u32;
                let ascii = rope.slots[i].ascii;
                return Some(Some(if ascii {
                    ValueV2::from_rope_ascii(lep, new_len)
                } else {
                    ValueV2::from_rope(lep, new_len)
                }));
            }
        }

        if total > u32::MAX as usize {
            let mut s = String::with_capacity(total);
            let l_src = match l_sso_slice.or(l_heap) {
                Some(ls) => ls,
                None => match rope.lookup_slice(lv.rope_epoch(), l_len) {
                    Some(ls) => ls,
                    None => return None,
                },
            };
            s.push_str(l_src);
            let r_src = match r_sso_slice.or(r_heap) {
                Some(rs) => rs,
                None => match rope.lookup_slice(rv.rope_epoch(), r_len) {
                    Some(rs) => rs,
                    None => return None,
                },
            };
            s.push_str(r_src);
            return Some(Some(alloc_heap_v2(Value::Str(s.into()))));
        }

        if total <= 256 {
            let mut buf = [0u8; 256];
            let l_src = match l_sso_slice.or(l_heap) {
                Some(ls) => ls,
                None => match rope.lookup_slice(lv.rope_epoch(), l_len) {
                    Some(ls) => ls,
                    None => return None,
                },
            };
            buf[..l_len].copy_from_slice(l_src.as_bytes());
            let r_src = match r_sso_slice.or(r_heap) {
                Some(rs) => rs,
                None => match rope.lookup_slice(rv.rope_epoch(), r_len) {
                    Some(rs) => rs,
                    None => return None,
                },
            };
            buf[l_len..total].copy_from_slice(r_src.as_bytes());
            let all_ascii = l_src.is_ascii() && r_src.is_ascii();
            drop(rope);
            // SAFETY: `l_src` and `r_src` are valid UTF-8.
            let combined = unsafe { std::str::from_utf8_unchecked(&buf[..total]) };
            return Some(Some(alloc_rope_from_str(combined, all_ascii)));
        }

        let mut next_buf = String::with_capacity(total);
        let l_src = match l_sso_slice.or(l_heap) {
            Some(ls) => ls,
            None => match rope.lookup_slice(lv.rope_epoch(), l_len) {
                Some(ls) => ls,
                None => return None,
            },
        };
        next_buf.push_str(l_src);
        let r_src = match r_sso_slice.or(r_heap) {
            Some(rs) => rs,
            None => match rope.lookup_slice(rv.rope_epoch(), r_len) {
                Some(rs) => rs,
                None => return None,
            },
        };
        next_buf.push_str(r_src);
        let all_ascii = next_buf.is_ascii();
        drop(rope);
        Some(Some(alloc_rope_into(next_buf.len(), all_ascii, |b| {
            b.push_str(&next_buf)
        })))
    });
    direct_total.flatten()
}

/// Check active `runtime.memory_limit_mb` in AOT throwing trampolines (`MEM-1`).
/// Zero-cost single relaxed atomic load when unlimited (`cap == 0`).
#[inline(always)]
fn check_aot_mem_cap() -> Option<String> {
    let cap = crate::budget::active_mem_cap_mb();
    if cap == 0 {
        None
    } else {
        crate::value::gc::check_memory_cap(cap)
    }
}

#[no_mangle]
pub extern "C" fn spid3r_binop(out: *mut ValueV2, l: *const ValueV2, r: *const ValueV2, op: i64) {
    let (op, inplace_dunder) = match binop_and_inplace_from_u8(op as u8) {
        Some(o) => o,
        None => abort("native runtime: unknown binop"),
    };
    let lv = read_v2(l);
    let rv = read_v2(r);
    if lv.tag == ValueV2::TAG_INT && rv.tag == ValueV2::TAG_INT {
        let a = lv.payload as i64;
        let b = rv.payload as i64;
        let res = match op {
            BinOp::Add => match a.checked_add(b) {
                Some(v) => ValueV2::from_int(v),
                None => rt_throw_v2(&format!("integer overflow: {} + {}", a, b)),
            },
            BinOp::Sub => match a.checked_sub(b) {
                Some(v) => ValueV2::from_int(v),
                None => rt_throw_v2(&format!("integer overflow: {} - {}", a, b)),
            },
            BinOp::Mul => match a.checked_mul(b) {
                Some(v) => ValueV2::from_int(v),
                None => rt_throw_v2(&format!("integer overflow: {} * {}", a, b)),
            },
            BinOp::Div => {
                if b == 0 {
                    rt_throw_v2("division by zero")
                } else {
                    match a.checked_div(b) {
                        Some(v) => ValueV2::from_int(v),
                        None => rt_throw_v2(&format!("integer overflow: {} / {}", a, b)),
                    }
                }
            }
            BinOp::Mod => {
                if b == 0 {
                    rt_throw_v2("modulo by zero")
                } else {
                    match a.checked_rem(b) {
                        Some(v) => ValueV2::from_int(v),
                        None => rt_throw_v2(&format!("integer overflow: {} % {}", a, b)),
                    }
                }
            }
            BinOp::Eq => ValueV2::from_bool(a == b),
            BinOp::Ne => ValueV2::from_bool(a != b),
            BinOp::Lt => ValueV2::from_bool(a < b),
            BinOp::Le => ValueV2::from_bool(a <= b),
            BinOp::Gt => ValueV2::from_bool(a > b),
            BinOp::Ge => ValueV2::from_bool(a >= b),
        };
        write_out(out, res);
        return;
    }
    if lv.tag == ValueV2::TAG_FLOAT && rv.tag == ValueV2::TAG_FLOAT {
        let a = f64::from_bits(lv.payload);
        let b = f64::from_bits(rv.payload);
        let res = match op {
            BinOp::Add => ValueV2::from_float(a + b),
            BinOp::Sub => ValueV2::from_float(a - b),
            BinOp::Mul => ValueV2::from_float(a * b),
            BinOp::Div => ValueV2::from_float(a / b),
            BinOp::Mod => ValueV2::from_float(a % b),
            BinOp::Eq => ValueV2::from_bool(a == b),
            BinOp::Ne => ValueV2::from_bool(a != b),
            BinOp::Lt => ValueV2::from_bool(a < b),
            BinOp::Le => ValueV2::from_bool(a <= b),
            BinOp::Gt => ValueV2::from_bool(a > b),
            BinOp::Ge => ValueV2::from_bool(a >= b),
        };
        write_out(out, res);
        return;
    }
    if let Some(msg) = check_aot_mem_cap() {
        write_out(out, rt_throw_v2(&msg));
        return;
    }
    if op == BinOp::Add {
        if let Some(res) = concat_str_v2(lv, rv) {
            write_out(out, res);
            return;
        }
    } else if (op == BinOp::Eq || op == BinOp::Ne) && lv.is_sso() && rv.is_sso() {
        let eq = lv.tag == rv.tag && lv.payload == rv.payload;
        write_out(
            out,
            ValueV2::from_bool(if op == BinOp::Eq { eq } else { !eq }),
        );
        return;
    }
    let l = v2_to_value(lv);
    let r = v2_to_value(rv);
    if let Some(idunder) = inplace_dunder {
        if let Some(res) = native_try_operator(&l, &r, idunder) {
            let v = match res {
                Ok(v) => from_value_v2(v),
                Err(msg) => rt_throw_v2(&msg),
            };
            write_out(out, v);
            return;
        }
    }
    if let Some((fwd, rev)) = overload_dunders(op) {
        let over = native_try_operator(&l, &r, fwd).or_else(|| native_try_operator(&r, &l, rev));
        if let Some(res) = over {
            let v = match res {
                Ok(v) => from_value_v2(v),
                Err(msg) => rt_throw_v2(&msg),
            };
            write_out(out, v);
            return;
        }
        if op == BinOp::Ne {
            if let Some(res) = native_try_operator(&l, &r, "__eq__")
                .or_else(|| native_try_operator(&r, &l, "__eq__"))
            {
                let v = match res {
                    Ok(val) => ValueV2::from_bool(!crate::value::truthy(&val)),
                    Err(msg) => rt_throw_v2(&msg),
                };
                write_out(out, v);
                return;
            }
        }
    }
    let v = match vm_eval_binary(op, l, r) {
        Ok(v) => from_value_v2(v),
        Err(msg) => rt_throw_v2(&msg),
    };
    write_out(out, v);
}

#[no_mangle]
pub extern "C" fn spid3r_unop(out: *mut ValueV2, v: *const ValueV2, op: i64) {
    let op = match unop_from_u8(op as u8) {
        Some(o) => o,
        None => abort("native runtime: unknown unop"),
    };
    let vv = read_v2(v);
    if op == UnOp::Not {
        write_out(out, ValueV2::from_bool(!v2_truthy(vv)));
        return;
    }
    if op == UnOp::Neg {
        if vv.tag == ValueV2::TAG_INT {
            let a = vv.payload as i64;
            let res = match a.checked_neg() {
                Some(n) => ValueV2::from_int(n),
                None => rt_throw_v2(&format!("integer overflow: -{}", a)),
            };
            write_out(out, res);
            return;
        }
        if vv.tag == ValueV2::TAG_FLOAT {
            write_out(out, ValueV2::from_float(-f64::from_bits(vv.payload)));
            return;
        }
    }
    let val = v2_to_value(vv);
    if op == UnOp::Neg {
        if let Some(res) = native_try_unary_operator(&val, "__neg__") {
            let r = match res {
                Ok(v) => from_value_v2(v),
                Err(msg) => rt_throw_v2(&msg),
            };
            write_out(out, r);
            return;
        }
    }
    let r = match vm_eval_unary(op, val) {
        Ok(v) => from_value_v2(v),
        Err(msg) => rt_throw_v2(&msg),
    };
    write_out(out, r);
}

#[inline]
fn v2_truthy(v: ValueV2) -> bool {
    match v.tag {
        ValueV2::TAG_NULL => false,
        ValueV2::TAG_BOOL => v.payload != 0,
        ValueV2::TAG_INT => v.payload != 0,
        ValueV2::TAG_FLOAT => f64::from_bits(v.payload) != 0.0,
        ValueV2::TAG_PTR => v.payload != 0,
        ValueV2::TAG_ROPE | ValueV2::TAG_ROPE_ASCII => v.rope_len() != 0,
        _ if v.is_sso() => v.sso_len() != 0,
        ValueV2::TAG_HEAP => match deref_heap(v) {
            Some(val) => crate::value::truthy(val),
            None => false,
        },
        _ => false,
    }
}

#[no_mangle]
pub extern "C" fn spid3r_truthy(v: *const ValueV2) -> u8 {
    v2_truthy(read_v2(v)) as u8
}

#[no_mangle]
pub extern "C" fn spid3r_eq(l: *const ValueV2, r: *const ValueV2) -> u8 {
    let lv = read_v2(l);
    let rv = read_v2(r);
    if lv.tag == ValueV2::TAG_INT && rv.tag == ValueV2::TAG_INT {
        return (lv.payload == rv.payload) as u8;
    }
    if lv.tag == ValueV2::TAG_PTR && rv.tag == ValueV2::TAG_PTR {
        return (lv.payload == rv.payload) as u8;
    }
    if lv.tag == ValueV2::TAG_PTR && rv.tag == ValueV2::TAG_NULL {
        return (lv.payload == 0) as u8;
    }
    if lv.tag == ValueV2::TAG_NULL && rv.tag == ValueV2::TAG_PTR {
        return (rv.payload == 0) as u8;
    }
    if lv.tag == ValueV2::TAG_NULL && rv.tag == ValueV2::TAG_NULL {
        return 1;
    }
    if lv.tag == ValueV2::TAG_BOOL && rv.tag == ValueV2::TAG_BOOL {
        return ((lv.payload != 0) == (rv.payload != 0)) as u8;
    }
    if lv.is_sso() && rv.is_sso() {
        return (lv.tag == rv.tag && lv.payload == rv.payload) as u8;
    }
    if let Some(res) = with_str_v2(lv, |ls| with_str_v2(rv, |rs| ls == rs)) {
        return res.unwrap_or(false) as u8;
    }
    crate::value::values_equal(&v2_to_value(lv), &v2_to_value(rv)) as u8
}

/// Display a value the way `print` does. Returns a malloc'd C string that the
/// caller frees with `spid3r_cstr_free`.
#[no_mangle]
pub extern "C" fn spid3r_display(v: *const ValueV2) -> *mut c_char {
    let vv = read_v2(v);
    let s = match vv.tag {
        ValueV2::TAG_NULL => "null".to_string(),
        ValueV2::TAG_BOOL => if vv.payload != 0 { "true" } else { "false" }.to_string(),
        ValueV2::TAG_INT => (vv.payload as i64).to_string(),
        ValueV2::TAG_FLOAT => {
            crate::value::display_value(&Value::Float(f64::from_bits(vv.payload)))
        }
        ValueV2::TAG_PTR => format!("ptr({:#x})", vv.payload),
        ValueV2::TAG_ROPE | ValueV2::TAG_ROPE_ASCII => {
            with_rope_str(vv, |text| text.to_string()).unwrap_or_else(|| "null".to_string())
        }
        _ if vv.is_sso() => vv
            .with_sso_str(|text| text.to_string())
            .unwrap_or_else(|| "null".to_string()),
        ValueV2::TAG_HEAP => match deref_heap(vv) {
            Some(val @ (Value::CInstance(_) | Value::Map(_))) => {
                match native_stringify_value(val) {
                    NativeStringify::Str(s) => s.to_string(),
                    NativeStringify::ThrownAlready | NativeStringify::Err(_) => {
                        crate::value::display_value(val)
                    }
                }
            }
            Some(val) => crate::value::display_value(val),
            None => "null".to_string(),
        },
        _ => "null".to_string(),
    };
    match CString::new(s) {
        Ok(c) => c.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn spid3r_cstr_free(p: *mut c_char) {
    if !p.is_null() {
        // SAFETY: p was allocated by CString::into_raw and ownership is returned exactly once on drop.
        unsafe { drop(CString::from_raw(p)) };
    }
}

// ----------------------------------------------------------------------------
// extern "C" trampolines — globals
// ----------------------------------------------------------------------------

#[repr(C)]
pub struct GlobalCacheSlot {
    pub gen: std::sync::atomic::AtomicU64,
    pub val: std::sync::atomic::AtomicPtr<Value>,
}

fn lookup_or_materialize_global_cell(key: &str) -> Option<&'static GlobalCell> {
    if let Some(&cell) = globals().lock().unwrap().get(key) {
        return Some(cell);
    }
    let lazy_val = if key == "none" {
        Some(Value::Option(None))
    } else if key == "Object" {
        Some(Value::CClass(builtin_object_class().clone()))
    } else {
        resolve_lazy_stdlib_native(key).map(Value::Native)
    }?;
    let mut g = globals().lock().unwrap();
    let cell = *g
        .entry(key.to_string())
        .or_insert_with(|| GlobalCell::new_static(lazy_val));
    Some(cell)
}

fn fetch_global_value_str(key: &str) -> Option<Value> {
    lookup_or_materialize_global_cell(key).map(|cell| cell.clone_value())
}

fn fetch_global_value(name: *const c_char) -> Value {
    let key = cstr_ref(name);
    fetch_global_value_str(key.as_ref()).unwrap_or(Value::Null)
}

#[no_mangle]
pub extern "C" fn spid3r_global_get(out: *mut ValueV2, name: *const c_char) {
    let key = cstr_ref(name);
    let v = match lookup_or_materialize_global_cell(key.as_ref()) {
        Some(cell) => cell.read_v2(),
        None => ValueV2::NULL,
    };
    write_out(out, v);
}

/// Per-global direct cell cached lookup (`AOT-4`). Resolves the permanent
/// `&'static GlobalCell` once per site; subsequent reads hit with zero global
/// `Mutex`, zero `HashMap`, zero `GLOBAL_GEN` thrash, and zero `Box::into_raw` leaks.
#[no_mangle]
pub extern "C" fn spid3r_global_cached(
    out: *mut ValueV2,
    name: *const c_char,
    slot: *mut GlobalCacheSlot,
) {
    use std::sync::atomic::Ordering;
    // SAFETY: `slot` is a compiler-emitted static `GlobalCacheSlot`.
    let s = unsafe { &*slot };
    let cell_ptr = s.val.load(Ordering::Acquire) as *const GlobalCell;
    if !cell_ptr.is_null() {
        // SAFETY: `cell_ptr` is a `'static` `GlobalCell` stored by `spid3r_global_cached` / `spid3r_global_set_cached`.
        write_out(out, unsafe { (&*cell_ptr).read_v2() });
        return;
    }
    let key = cstr_ref(name);
    if let Some(cell) = lookup_or_materialize_global_cell(key.as_ref()) {
        s.val
            .store(cell as *const GlobalCell as *mut Value, Ordering::Release);
        write_out(out, cell.read_v2());
        return;
    }
    write_out(out, ValueV2::NULL);
}

/// Per-global direct cell cached write (`AOT-4`): updates the permanent
/// `GlobalCell` in place with zero global `Mutex`, zero `HashMap`, and zero leaks.
#[no_mangle]
pub extern "C" fn spid3r_global_set_cached(
    name: *const c_char,
    slot: *mut GlobalCacheSlot,
    v: *const ValueV2,
) {
    use std::sync::atomic::Ordering;
    let val = to_owned_v2(v);
    // SAFETY: `slot` is a compiler-emitted static `GlobalCacheSlot`.
    let s = unsafe { &*slot };
    let cell_ptr = s.val.load(Ordering::Acquire) as *const GlobalCell;
    if !cell_ptr.is_null() {
        // SAFETY: `cell_ptr` is a `'static` `GlobalCell`.
        unsafe { (&*cell_ptr).set(val) };
        return;
    }
    let key = cstr_ref(name);
    let cell = {
        let mut g = globals().lock().unwrap();
        if let Some(&existing) = g.get(key.as_ref()) {
            existing.set(val);
            existing
        } else {
            let c = GlobalCell::new_static(val);
            g.insert(key.into_owned(), c);
            c
        }
    };
    s.val
        .store(cell as *const GlobalCell as *mut Value, Ordering::Release);
}

#[no_mangle]
pub extern "C" fn spid3r_global_set(name: *const c_char, v: *const ValueV2) {
    let key = cstr_ref(name);
    let val = to_owned_v2(v);
    let mut g = globals().lock().unwrap();
    if let Some(&cell) = g.get(key.as_ref()) {
        cell.set(val);
    } else {
        g.insert(key.into_owned(), GlobalCell::new_static(val));
    }
}

/// Define a global if it does not exist yet (used for top-level `let`).
#[no_mangle]
pub extern "C" fn spid3r_global_def(name: *const c_char, v: *const ValueV2) {
    let key = cstr_ref(name);
    let val = to_owned_v2(v);
    let mut g = globals().lock().unwrap();
    if !g.contains_key(key.as_ref()) {
        g.insert(key.into_owned(), GlobalCell::new_static(val));
    }
}

#[no_mangle]
pub extern "C" fn spid3r_global_exists(name: *const c_char) -> u8 {
    ffi_guard(
        "global_exists",
        |_| 0,
        || {
            let key = cstr_ref(name);
            fetch_global_value_str(key.as_ref()).is_some() as u8
        },
    )
}

// ----------------------------------------------------------------------------
// extern "C" trampolines — calls
// ----------------------------------------------------------------------------

unsafe fn args_vec(argc: usize, argv: *const *const ValueV2) -> Vec<Value> {
    let mut v = Vec::with_capacity(argc);
    for i in 0..argc {
        let p = *argv.add(i);
        v.push(to_owned_v2(p));
    }
    v
}

#[inline(never)]
fn try_fast_native_call_1(
    out: *mut ValueV2,
    n: &crate::value::NativeFn,
    arg0_ptr: *const ValueV2,
) -> bool {
    if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl()) {
        let arg0 = read_v2(arg0_ptr);
        if arg0.tag == ValueV2::TAG_INT {
            let n_i64 = arg0.payload as i64;
            let v = ValueV2::from_int_decimal(n_i64).unwrap_or_else(|| {
                alloc_heap_v2(Value::Str(crate::stdlib::int_to_string_value(n_i64)))
            });
            write_out(out, cancel_guard(v));
            return true;
        }
        if let Some(val @ (Value::CInstance(_) | Value::Map(_))) = deref_heap(arg0) {
            let rv = match native_stringify_value(val) {
                NativeStringify::Str(s) => from_value_v2(Value::Str(s)),
                NativeStringify::ThrownAlready => ValueV2::NULL,
                NativeStringify::Err(msg) => rt_throw_v2(&msg),
            };
            write_out(out, cancel_guard(rv));
            return true;
        }
    } else if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_len_impl()) {
        let arg0 = read_v2(arg0_ptr);
        if let Some(len) = with_str_v2(arg0, |s| {
            if s.is_ascii() {
                s.len()
            } else {
                s.chars().count()
            }
        }) {
            write_out(out, cancel_guard(ValueV2::from_int(len as i64)));
            return true;
        }
        if let Some(val) = deref_heap(arg0) {
            let res = match collections::len_of(val) {
                Ok(n) => ValueV2::from_int(n as i64),
                Err(msg) => rt_throw_v2(&msg),
            };
            write_out(out, cancel_guard(res));
            return true;
        }
    } else if n.name == "json_write" {
        if let Some(write_bytes_fn) = JSON_WRITE_BYTES_HOOK.get() {
            let arg0 = read_v2(arg0_ptr);
            let owned;
            let val_ref = if let Some(v) = deref_heap(arg0) {
                v
            } else {
                owned = v2_to_value(arg0);
                &owned
            };
            match alloc_rope_try_write_bytes(|buf| write_bytes_fn(val_ref, buf)) {
                Ok(Some(v)) => {
                    write_out(out, cancel_guard(v));
                    return true;
                }
                Ok(None) => {}
                Err(msg) => {
                    let res = rt_throw_v2(&msg);
                    write_out(out, cancel_guard(res));
                    return true;
                }
            }
        }
        if let Some(write_fn) = JSON_WRITE_HOOK.get() {
            let arg0 = read_v2(arg0_ptr);
            let owned;
            let val_ref = if let Some(v) = deref_heap(arg0) {
                v
            } else {
                owned = v2_to_value(arg0);
                &owned
            };
            let res = match write_fn(val_ref) {
                Ok(arc) => from_value_v2(Value::Str(arc)),
                Err(msg) => rt_throw_v2(&msg),
            };
            write_out(out, cancel_guard(res));
            return true;
        }
    } else if n.name == "json_parse" {
        if let Some(parse_fn) = JSON_PARSE_HOOK.get() {
            if crate::value::gc::auto_enabled()
                && CONTAINER_ALLOC_PRESSURE.with(|c| c.get() >= 2000)
                && ROOT_FRAMES.with(|rf| !rf.borrow().is_empty())
            {
                sweep_aot_heap_now();
            }
            let arg0 = read_v2(arg0_ptr);
            if let Some(parsed) = with_str_v2(arg0, *parse_fn) {
                let res = match parsed {
                    Ok(v) => {
                        let count = match &v {
                            Value::List(d) | Value::VecDyn(d) => {
                                crate::value::with_ref(d, |g| g.len().saturating_add(1))
                            }
                            Value::Map(_) => 1,
                            _ => 0,
                        };
                        if count > 0 {
                            CONTAINER_ALLOC_PRESSURE.with(|c| c.set(c.get().saturating_add(count)));
                        }
                        from_value_v2(v)
                    }
                    Err(msg) => rt_throw_v2(&msg),
                };
                write_out(out, cancel_guard(res));
                return true;
            }
        }
    }
    false
}

#[inline(never)]
fn try_fast_native_call_2(
    out: *mut ValueV2,
    n: &crate::value::NativeFn,
    arg0_ptr: *const ValueV2,
    arg1_ptr: *const ValueV2,
) -> bool {
    if n.name == "__http_text" {
        if let (Some(str_fn), Some(val_fn)) = (HTTP_TEXT_STR_HOOK.get(), HTTP_TEXT_HOOK.get()) {
            let arg0 = read_v2(arg0_ptr);
            if arg0.tag == ValueV2::TAG_INT {
                let status = arg0.payload as i64;
                let arg1 = read_v2(arg1_ptr);
                let resp = if let Some(r) = with_str_v2(arg1, |s| str_fn(status, s)) {
                    r
                } else {
                    val_fn(status, v2_to_value(arg1))
                };
                write_out(out, cancel_guard(from_value_v2(resp)));
                return true;
            }
        }
    } else if n.name == "__http_json" {
        if let Some(json_fn) = HTTP_JSON_HOOK.get() {
            let arg0 = read_v2(arg0_ptr);
            if arg0.tag == ValueV2::TAG_INT {
                let status = arg0.payload as i64;
                let arg1 = read_v2(arg1_ptr);
                let owned;
                let val_ref = if let Some(v) = deref_heap(arg1) {
                    v
                } else {
                    owned = v2_to_value(arg1);
                    &owned
                };
                let res = match json_fn(status, val_ref) {
                    Ok(resp) => from_value_v2(resp),
                    Err(msg) => rt_throw_v2(&msg),
                };
                write_out(out, cancel_guard(res));
                return true;
            }
        }
    }
    false
}

#[inline(never)]
fn try_fast_map_call(out: *mut ValueV2, argc: usize, argv: *const *const ValueV2) -> bool {
    if !argc.is_multiple_of(2) {
        return false;
    }
    let pairs = argc / 2;
    let mut entries: Vec<(crate::value::MapKey, Value)> = Vec::with_capacity(pairs);
    for i in 0..pairs {
        // SAFETY: `i * 2 + 1 < argc` and `argv` is a valid non-null array of `argc` `ValueV2` pointers.
        let (kp, vp) = unsafe { (*argv.add(i * 2), *argv.add(i * 2 + 1)) };
        let kv = read_v2(kp);
        let mk = if let Some(ks) = with_str_v2(kv, collections::intern_key) {
            crate::value::MapKey::Str(ks)
        } else {
            let owned_k = v2_to_value(kv);
            let Ok(mk) = crate::value::as_map_key(&owned_k) else {
                return false;
            };
            mk
        };
        let val = v2_to_value(read_v2(vp));
        if let Some((_, existing)) = entries.iter_mut().find(|(ek, _)| ek == &mk) {
            *existing = val;
        } else {
            entries.push((mk, val));
        }
    }
    let map_val = Value::Map(collections::seq::make_map_ref(entries));
    write_out(out, cancel_guard(from_value_v2(map_val)));
    true
}

/// Call any callable value: compiled function, native stdlib function, or
/// compiled class (construct an instance and run its constructor).
#[no_mangle]
pub extern "C" fn spid3r_call(
    out: *mut ValueV2,
    f: *const ValueV2,
    argc: usize,
    argv: *const *const ValueV2,
) {
    let fv = read_v2(f);
    if let Some(fval) = deref_heap(fv) {
        match fval {
            Value::Cfn(c) => {
                if argc < c.min_arity || argc > c.arity {
                    write_out(out, throw_cfn_arity_mismatch(c, argc));
                    return;
                }
                if !enter_call() {
                    write_out(out, rt_throw_v2("stack overflow: call depth limit reached"));
                    return;
                }
                // Keep `c` (and its refcounted `env`) alive across the call in
                // case an inner `AOT_HEAP` sweep reclaims the caller's closure
                // slot while `c.code` is still executing (`BUG-003`).
                let c = std::sync::Arc::clone(c);
                let mut res = ValueV2::NULL;
                // SAFETY: `c.code` is a compiled Spid3r function pointer with matching ABI.
                unsafe { (c.code)(&mut res, c.env, argc, argv) };
                leave_call();
                write_out(out, cancel_guard(res));
                return;
            }
            Value::Native(n) if !argv.is_null() => {
                if argc == 1 {
                    // SAFETY: `argc == 1 && !argv.is_null()` guarantees `*argv` is readable.
                    let arg0_ptr = unsafe { *argv };
                    if !arg0_ptr.is_null() && try_fast_native_call_1(out, n, arg0_ptr) {
                        return;
                    }
                } else if argc == 2 {
                    // SAFETY: `argc == 2 && !argv.is_null()` guarantees `argv[0..2]` are readable.
                    let (p0, p1) = unsafe { (*argv, *argv.add(1)) };
                    if !p0.is_null() && !p1.is_null() && try_fast_native_call_2(out, n, p0, p1) {
                        return;
                    }
                } else if n.name == "map" && try_fast_map_call(out, argc, argv) {
                    return;
                }
            }
            _ => {}
        }
    }
    ffi_v2(out, "call", || spid3r_call_inner(f, argc, argv));
}

fn cancel_guard(r: ValueV2) -> ValueV2 {
    if THROWN_FLAG.with(|f| f.get()) == 0 && crate::sched::current_task_cancelled() {
        return rt_throw_v2("task cancelled");
    }
    r
}

fn spid3r_call_inner(f: *const ValueV2, argc: usize, argv: *const *const ValueV2) -> ValueV2 {
    cancel_guard(spid3r_call_inner_dispatch(f, argc, argv))
}

#[cold]
#[inline(never)]
fn throw_cfn_arity_mismatch(c: &CompiledFn, argc: usize) -> ValueV2 {
    rt_throw_v2(&format!(
        "{} expects {} argument(s), got {}",
        c.name.as_deref().unwrap_or("<fn>"),
        c.arity,
        argc
    ))
}

#[inline(never)]
fn spid3r_call_non_cfn(fv: ValueV2, argc: usize, argv: *const *const ValueV2) -> ValueV2 {
    let Some(f_val) = deref_heap(fv) else {
        let owned = v2_to_value(fv);
        return rt_throw_v2(&format!(
            "{} is not callable",
            crate::value::type_name(&owned)
        ));
    };
    match f_val {
        Value::Native(n) => {
            if std::ptr::fn_addr_eq(n.func, crate::stdlib::inline_string_impl()) && argc == 1 {
                // SAFETY: `argc == 1` guarantees `argv` has at least 1 valid pointer.
                let arg0 = read_v2(unsafe { *argv });
                if arg0.tag == ValueV2::TAG_INT {
                    return alloc_heap_v2(Value::Str(crate::stdlib::int_to_string_value(
                        arg0.payload as i64,
                    )));
                }
                if let Some(val @ (Value::CInstance(_) | Value::Map(_))) = deref_heap(arg0) {
                    return match native_stringify_value(val) {
                        NativeStringify::Str(s) => from_value_v2(Value::Str(s)),
                        NativeStringify::ThrownAlready => ValueV2::NULL,
                        NativeStringify::Err(msg) => rt_throw_v2(&msg),
                    };
                }
            }
            let func = n.func;
            // SAFETY: AOT codegen passes a valid argv array of length argc containing initialized ValueV2 pointers.
            let mut args = unsafe { args_vec(argc, argv) };
            if crate::stdlib::is_print_native(func)
                && args
                    .iter()
                    .any(|a| matches!(a, Value::CInstance(_) | Value::Map(_)))
            {
                for a in &mut args {
                    if matches!(a, Value::CInstance(_) | Value::Map(_)) {
                        match native_stringify_value(a) {
                            NativeStringify::Str(s) => *a = Value::Str(s),
                            NativeStringify::ThrownAlready => return ValueV2::NULL,
                            NativeStringify::Err(msg) => return rt_throw_v2(&msg),
                        }
                    }
                }
            }
            let res = with_native_ctx(|ctx| func(ctx, args));
            match res {
                Ok(v) => from_value_v2(v),
                Err(msg) => rt_throw_v2(&msg),
            }
        }
        Value::NativeClosure(n) => {
            let func = n.func.clone();
            // SAFETY: AOT codegen passes a valid argv array of length argc containing initialized ValueV2 pointers.
            let args = unsafe { args_vec(argc, argv) };
            let res = with_native_ctx(|ctx| func(ctx, args));
            match res {
                Ok(v) => from_value_v2(v),
                Err(msg) => rt_throw_v2(&msg),
            }
        }
        // SAFETY: AOT codegen passes a valid argv array of length argc containing initialized ValueV2 pointers.
        Value::CClass(c) => construct_cinstance(c.clone(), unsafe { args_vec(argc, argv) }),
        other => rt_throw_v2(&format!(
            "{} is not callable",
            crate::value::type_name(other)
        )),
    }
}

fn spid3r_call_inner_dispatch(
    f: *const ValueV2,
    argc: usize,
    argv: *const *const ValueV2,
) -> ValueV2 {
    let fv = read_v2(f);
    if let Some(Value::Cfn(c)) = deref_heap(fv) {
        if argc < c.min_arity || argc > c.arity {
            return throw_cfn_arity_mismatch(c, argc);
        }
        if !enter_call() {
            return rt_throw_v2("stack overflow: call depth limit reached");
        }
        // Keep `c` (and its refcounted `env`) alive across the call (`BUG-003`).
        let c = std::sync::Arc::clone(c);
        let mut out = ValueV2::NULL;
        // SAFETY: `c.code` is a compiled Spid3r function pointer with matching ABI.
        unsafe { (c.code)(&mut out, c.env, argc, argv) };
        leave_call();
        return out;
    }
    spid3r_call_non_cfn(fv, argc, argv)
}

/// Arity check shared by calls of compiled functions (methods/constructors).
/// Returns the catchable error message on a mismatch (`None` = ok) instead of
/// aborting — a wrong-arity callback is a script-level runtime error on the
/// tree/VM engines, so native must not kill the process (F-9).
pub fn check_arity(name: &str, arity: usize, got: usize) -> Option<String> {
    if arity != got {
        return Some(format!(
            "{} expects {} argument(s), got {}",
            name,
            arity.saturating_sub(1),
            got
        ));
    }
    None
}

// ----------------------------------------------------------------------------
// call-depth guard (mirrors MAX_CALL_DEPTH in the VM and tree interpreter)
// ----------------------------------------------------------------------------

thread_local! {
    static CALL_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Enter a compiled call. Returns `false` (recording nothing) when the depth
/// limit is hit: the caller must NOT enter generated code in that case and
/// instead raises the same catchable diagnostic the VM/tree interpreters
/// produce (F-9) — a native stack overflow would otherwise kill the process
/// silently, and `abort` made the error uncatchable by `try`/`catch`.
fn enter_call() -> bool {
    let depth = CALL_DEPTH.with(|d| {
        let n = d.get() + 1;
        if n > crate::vm::MAX_CALL_DEPTH {
            return 0;
        }
        d.set(n);
        n
    });
    if depth == 0 {
        return false;
    }
    let prev = CALL_SLAB_ALLOCS.with(|c| {
        let p = c.get();
        if p != 0 {
            c.set(0);
        }
        p
    });
    if prev != 0 {
        CALL_ALLOC_STACK.with(|s| s.borrow_mut().push((depth, prev)));
        CALL_ALLOC_STACK_LEN.with(|l| l.set(l.get() + 1));
    }
    true
}

fn leave_call() {
    let leaving_depth = CALL_DEPTH.with(|d| {
        let cur = d.get();
        d.set(cur.saturating_sub(1));
        cur
    });
    let used = CALL_SLAB_ALLOCS.with(|c| {
        let u = c.get();
        let prev = if CALL_ALLOC_STACK_LEN.with(|l| l.get()) != 0 {
            CALL_ALLOC_STACK.with(|s| {
                let mut v = s.borrow_mut();
                if v.last().is_some_and(|&(d, _)| d == leaving_depth) {
                    CALL_ALLOC_STACK_LEN.with(|l| l.set(l.get().saturating_sub(1)));
                    v.pop().map(|(_, p)| p).unwrap_or(0)
                } else {
                    0
                }
            })
        } else {
            0
        };
        if u != prev {
            c.set(prev);
        }
        u
    });
    record_call_slab_allocs(used);
}

/// Build a `Value::Cfn` for a compiled function (called from closures).
#[no_mangle]
pub extern "C" fn spid3r_make_fn(
    out: *mut ValueV2,
    name: *const c_char,
    arity: usize,
    min_arity: usize,
    code: *const c_void,
    env: *mut c_void,
) {
    ffi_v2(out, "make_fn", || {
        make_fn_inner(name, arity, min_arity, code, env)
    });
}

fn make_fn_inner(
    name: *const c_char,
    arity: usize,
    min_arity: usize,
    code: *const c_void,
    env: *mut c_void,
) -> ValueV2 {
    let code: unsafe extern "C" fn(*mut ValueV2, *mut c_void, usize, *const *const ValueV2) =
        // SAFETY: code is an AOT-compiled Spid3r function pointer matching the Spid3r C-ABI trampoline signature.
        unsafe { std::mem::transmute(code) };
    let name = if name.is_null() {
        None
    } else {
        let s = cstr(name);
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    };
    alloc_heap_v2(Value::Cfn(std::sync::Arc::new(CompiledFn {
        name,
        arity,
        min_arity,
        code,
        env,
        env_drop: if env.is_null() {
            None
        } else {
            Some(drop_closure_env)
        },
    })))
}

// ----------------------------------------------------------------------------
// extern "C" trampolines — builtin constructors, methods, indexing, fields
// ----------------------------------------------------------------------------

/// Direct list literal constructor (`[a, b, ...]`) without `"list"` string dispatch
/// or intermediate `cstr` heap allocation. Uses untracked `Arc` when all elements are
/// non-recursive scalars (matching `collections::construct("list", ...)`).
#[no_mangle]
pub extern "C" fn spid3r_list_new(out: *mut ValueV2, argc: usize, argv: *const *const ValueV2) {
    let (arc, mut items) = crate::value::collections::seq::checkout_pooled_list();
    if items.capacity() < argc {
        items.reserve(argc - items.len());
    }
    let mut all_scalar = true;
    for i in 0..argc {
        // SAFETY: AOT codegen passes `argc` initialized `*const ValueV2` argument pointers.
        let p = unsafe { *argv.add(i) };
        let v = to_owned_v2(p);
        if all_scalar && !crate::value::collections::seq::is_non_recursive_scalar(&v) {
            all_scalar = false;
        }
        items.push(v);
    }
    let list = if all_scalar && (items.len() < 256 || crate::budget::active_mem_cap_mb() == 0) {
        crate::value::collections::seq::commit_pooled_list(arc, items)
    } else {
        crate::value::collections::seq::push_pooled_list(arc);
        if !all_scalar {
            for v in &items {
                crate::value::collections::seq::track_if_untracked(v);
            }
        }
        Value::List(crate::value::new_ref(
            crate::value::collections::VecData::from_items(items),
        ))
    };
    write_out(out, alloc_heap_v2(list));
}

/// Direct `.has(key)` fast path for `Map` avoiding `args_vec` allocation
/// and generic method name dispatch (`SH-3` / `AOT-7`).
/// `Set` uses `.contains(x)`, matching `tree`, `vm`, and `spid3r-self` (`BUG-018`).
#[no_mangle]
pub extern "C" fn spid3r_has(out: *mut ValueV2, obj: *const ValueV2, key: *const ValueV2) {
    let ov = read_v2(obj);
    let kv = read_v2(key);
    if let Some(Value::Map(m)) = deref_heap(ov) {
        if kv.is_sso() {
            #[cfg(target_endian = "little")]
            let (raw, h) = {
                let sso_len = kv.sso_len();
                // SAFETY: little-endian `ValueV2` SSO stores `sso_len <= 15` UTF-8 bytes at offset 1.
                let raw = unsafe {
                    std::slice::from_raw_parts((&kv as *const ValueV2 as *const u8).add(1), sso_len)
                };
                (raw, collections::fx_hash_sso_tag_le(kv.tag, raw))
            };
            #[cfg(not(target_endian = "little"))]
            let mut sso_buf = [0u8; 16];
            #[cfg(not(target_endian = "little"))]
            let (raw, h) = {
                let sso_len = kv.write_sso_bytes(&mut sso_buf);
                let raw = &sso_buf[1..1 + sso_len];
                (raw, collections::fx_hash_bytes(raw))
            };
            let found = if let Some(guard) = m.try_borrow_single_thread() {
                guard.get_str_bytes_with_hash(raw, h).is_some()
            } else {
                crate::value::with_ref(m, |guard| guard.get_str_bytes_with_hash(raw, h).is_some())
            };
            write_out(out, ValueV2::from_bool(found));
            return;
        }
        if let Some(Value::Str(ks)) = deref_heap(kv) {
            let raw = ks.as_bytes();
            let h = collections::fx_hash_bytes(raw);
            let found = if let Some(guard) = m.try_borrow_single_thread() {
                guard.get_str_bytes_with_hash(raw, h).is_some()
            } else {
                crate::value::with_ref(m, |guard| guard.get_str_bytes_with_hash(raw, h).is_some())
            };
            write_out(out, ValueV2::from_bool(found));
            return;
        }
        if kv.tag == ValueV2::TAG_INT {
            let mk = crate::value::collections::MapKey::Int(kv.payload as i64);
            let found = if let Some(guard) = m.try_borrow_single_thread() {
                guard.find(&mk).is_some()
            } else {
                crate::value::with_ref(m, |guard| guard.find(&mk).is_some())
            };
            write_out(out, ValueV2::from_bool(found));
            return;
        }
    }
    let arg_ptrs = [key];
    spid3r_method(out, obj, c"has".as_ptr(), 1, arg_ptrs.as_ptr());
}

#[inline(always)]
fn iobuf_check_read_span(off: i64, width: usize, len: usize, who: &str) -> Result<usize, String> {
    if off < 0 {
        return Err(format!("{}: negative offset {}", who, off));
    }
    let start = off as usize;
    match start.checked_add(width) {
        Some(end) if end <= len => Ok(start),
        _ => Err(format!(
            "{}: offset {} + {} out of bounds for length {}",
            who, start, width, len
        )),
    }
}

#[inline(always)]
fn iobuf_check_write_span(off: i64, width: usize, cap: usize, who: &str) -> Result<usize, String> {
    if off < 0 {
        return Err(format!("{}: negative offset {}", who, off));
    }
    let start = off as usize;
    match start.checked_add(width) {
        Some(end) if end <= cap => Ok(start),
        _ => Err(format!(
            "{}: offset {} + {} out of capacity {}",
            who, start, width, cap
        )),
    }
}

/// Fast unboxed AOT `buf.read_i64_le(off)` for `IoBuf`, `ArenaSlice`, and `Bytes`.
/// Falls back to `spid3r_method` for any other receiver type.
#[no_mangle]
pub extern "C" fn spid3r_iobuf_read_i64_le(obj: *const ValueV2, off: i64) -> i64 {
    let ov = read_v2(obj);
    if let Some(v) = deref_heap(ov) {
        match v {
            Value::IoBuf(d) => {
                let g = d.inner.lock().unwrap();
                return match iobuf_check_read_span(off, 8, g.len, "iobuf.read_i64_le") {
                    Ok(s) => i64::from_le_bytes(g.slab.as_slice()[s..s + 8].try_into().unwrap()),
                    Err(e) => {
                        let _ = rt_throw_v2(&e);
                        0
                    }
                };
            }
            Value::ArenaSlice(sl) => {
                let g = sl.buf.inner.lock().unwrap();
                return match iobuf_check_read_span(off, 8, sl.len, "arena_slice.read_i64_le") {
                    Ok(s) => {
                        let p = sl.offset + s;
                        i64::from_le_bytes(g.slab.as_slice()[p..p + 8].try_into().unwrap())
                    }
                    Err(e) => {
                        let _ = rt_throw_v2(&e);
                        0
                    }
                };
            }
            Value::Bytes(b) => {
                let g = b.lock().unwrap();
                return match iobuf_check_read_span(off, 8, g.len(), "bytes.read_i64_le") {
                    Ok(s) => i64::from_le_bytes(g[s..s + 8].try_into().unwrap()),
                    Err(e) => {
                        let _ = rt_throw_v2(&e);
                        0
                    }
                };
            }
            _ => {}
        }
    }
    let off_v = ValueV2::from_int(off);
    let args: [*const ValueV2; 1] = [&off_v];
    let mut out = ValueV2::NULL;
    spid3r_method(&mut out, obj, c"read_i64_le".as_ptr(), 1, args.as_ptr());
    if spid3r_threw() != 0 {
        return 0;
    }
    spid3r_to_i64(&out)
}

/// Fast unboxed AOT `buf.read_u32_le(off)` for `IoBuf`, `ArenaSlice`, and `Bytes`.
#[no_mangle]
pub extern "C" fn spid3r_iobuf_read_u32_le(obj: *const ValueV2, off: i64) -> i64 {
    let ov = read_v2(obj);
    if let Some(v) = deref_heap(ov) {
        match v {
            Value::IoBuf(d) => {
                let g = d.inner.lock().unwrap();
                return match iobuf_check_read_span(off, 4, g.len, "iobuf.read_u32_le") {
                    Ok(s) => {
                        u32::from_le_bytes(g.slab.as_slice()[s..s + 4].try_into().unwrap()) as i64
                    }
                    Err(e) => {
                        let _ = rt_throw_v2(&e);
                        0
                    }
                };
            }
            Value::ArenaSlice(sl) => {
                let g = sl.buf.inner.lock().unwrap();
                return match iobuf_check_read_span(off, 4, sl.len, "arena_slice.read_u32_le") {
                    Ok(s) => {
                        let p = sl.offset + s;
                        u32::from_le_bytes(g.slab.as_slice()[p..p + 4].try_into().unwrap()) as i64
                    }
                    Err(e) => {
                        let _ = rt_throw_v2(&e);
                        0
                    }
                };
            }
            Value::Bytes(b) => {
                let g = b.lock().unwrap();
                return match iobuf_check_read_span(off, 4, g.len(), "bytes.read_u32_le") {
                    Ok(s) => u32::from_le_bytes(g[s..s + 4].try_into().unwrap()) as i64,
                    Err(e) => {
                        let _ = rt_throw_v2(&e);
                        0
                    }
                };
            }
            _ => {}
        }
    }
    let off_v = ValueV2::from_int(off);
    let args: [*const ValueV2; 1] = [&off_v];
    let mut out = ValueV2::NULL;
    spid3r_method(&mut out, obj, c"read_u32_le".as_ptr(), 1, args.as_ptr());
    if spid3r_threw() != 0 {
        return 0;
    }
    spid3r_to_i64(&out)
}

/// Fast unboxed AOT `buf.write_i64_le(off, val)` for `IoBuf`, `ArenaSlice`, and `Bytes`.
/// Returns `0` on success, `1` if an exception was thrown.
#[no_mangle]
pub extern "C" fn spid3r_iobuf_write_i64_le(obj: *const ValueV2, off: i64, val: i64) -> i8 {
    let ov = read_v2(obj);
    if let Some(v) = deref_heap(ov) {
        match v {
            Value::IoBuf(d) => {
                let mut g = d.inner.lock().unwrap();
                let cap = g.slab.capacity();
                return match iobuf_check_write_span(off, 8, cap, "iobuf.write_i64_le") {
                    Ok(s) => {
                        g.slab.as_mut_slice()[s..s + 8].copy_from_slice(&val.to_le_bytes());
                        if s + 8 > g.len {
                            g.len = s + 8;
                        }
                        0
                    }
                    Err(e) => {
                        let _ = rt_throw_v2(&e);
                        1
                    }
                };
            }
            Value::ArenaSlice(sl) => {
                let mut g = sl.buf.inner.lock().unwrap();
                return match iobuf_check_write_span(off, 8, sl.len, "arena_slice.write_i64_le") {
                    Ok(s) => {
                        let p = sl.offset + s;
                        if p + 8 > g.slab.capacity() {
                            let _ = rt_throw_v2("arena_slice.write_i64_le: backing overflow");
                            return 1;
                        }
                        g.slab.as_mut_slice()[p..p + 8].copy_from_slice(&val.to_le_bytes());
                        0
                    }
                    Err(e) => {
                        let _ = rt_throw_v2(&e);
                        1
                    }
                };
            }
            Value::Bytes(b) => {
                let mut g = b.lock().unwrap();
                return match iobuf_check_write_span(off, 8, g.len(), "bytes.write_i64_le") {
                    Ok(s) => {
                        g[s..s + 8].copy_from_slice(&val.to_le_bytes());
                        0
                    }
                    Err(e) => {
                        let _ = rt_throw_v2(&e);
                        1
                    }
                };
            }
            _ => {}
        }
    }
    let off_v = ValueV2::from_int(off);
    let val_v = ValueV2::from_int(val);
    let args: [*const ValueV2; 2] = [&off_v, &val_v];
    let mut out = ValueV2::NULL;
    spid3r_method(&mut out, obj, c"write_i64_le".as_ptr(), 2, args.as_ptr());
    spid3r_threw() as i8
}

/// Fast unboxed AOT `buf.write_u32_le(off, val)` for `IoBuf`, `ArenaSlice`, and `Bytes`.
/// Returns `0` on success, `1` if an exception was thrown.
#[no_mangle]
pub extern "C" fn spid3r_iobuf_write_u32_le(obj: *const ValueV2, off: i64, val: i64) -> i8 {
    let ov = read_v2(obj);
    if let Some(v) = deref_heap(ov) {
        match v {
            Value::IoBuf(d) => {
                if !(0..=u32::MAX as i64).contains(&val) {
                    let _ = rt_throw_v2(&format!("u32 value out of range: {}", val));
                    return 1;
                }
                let mut g = d.inner.lock().unwrap();
                let cap = g.slab.capacity();
                return match iobuf_check_write_span(off, 4, cap, "iobuf.write_u32_le") {
                    Ok(s) => {
                        g.slab.as_mut_slice()[s..s + 4]
                            .copy_from_slice(&(val as u32).to_le_bytes());
                        if s + 4 > g.len {
                            g.len = s + 4;
                        }
                        0
                    }
                    Err(e) => {
                        let _ = rt_throw_v2(&e);
                        1
                    }
                };
            }
            Value::ArenaSlice(sl) => {
                if !(0..=u32::MAX as i64).contains(&val) {
                    let _ = rt_throw_v2(&format!("u32 value out of range: {}", val));
                    return 1;
                }
                let mut g = sl.buf.inner.lock().unwrap();
                return match iobuf_check_write_span(off, 4, sl.len, "arena_slice.write_u32_le") {
                    Ok(s) => {
                        let p = sl.offset + s;
                        if p + 4 > g.slab.capacity() {
                            let _ = rt_throw_v2("arena_slice.write_u32_le: backing overflow");
                            return 1;
                        }
                        g.slab.as_mut_slice()[p..p + 4]
                            .copy_from_slice(&(val as u32).to_le_bytes());
                        0
                    }
                    Err(e) => {
                        let _ = rt_throw_v2(&e);
                        1
                    }
                };
            }
            Value::Bytes(b) => {
                if !(0..=u32::MAX as i64).contains(&val) {
                    let _ = rt_throw_v2(&format!("u32 value out of range: {}", val));
                    return 1;
                }
                let mut g = b.lock().unwrap();
                return match iobuf_check_write_span(off, 4, g.len(), "bytes.write_u32_le") {
                    Ok(s) => {
                        g[s..s + 4].copy_from_slice(&(val as u32).to_le_bytes());
                        0
                    }
                    Err(e) => {
                        let _ = rt_throw_v2(&e);
                        1
                    }
                };
            }
            _ => {}
        }
    }
    let off_v = ValueV2::from_int(off);
    let val_v = ValueV2::from_int(val);
    let args: [*const ValueV2; 2] = [&off_v, &val_v];
    let mut out = ValueV2::NULL;
    spid3r_method(&mut out, obj, c"write_u32_le".as_ptr(), 2, args.as_ptr());
    spid3r_threw() as i8
}

/// Fused `bytes.slice(start, end).to_string().unwrap()` fast path avoiding
/// intermediate `Bytes` and `Result` heap allocations (`AOT-6`).
/// Returns `0` on success, `1` if an exception was thrown.
#[no_mangle]
pub extern "C" fn spid3r_bytes_slice_str_unwrap(
    out: *mut ValueV2,
    obj: *const ValueV2,
    start: *const ValueV2,
    end: *const ValueV2,
) -> i8 {
    let ov = read_v2(obj);
    let sv = read_v2(start);
    let ev = read_v2(end);
    if sv.tag == ValueV2::TAG_INT && ev.tag == ValueV2::TAG_INT {
        if let Some(Value::Bytes(b)) = deref_heap(ov) {
            let s_raw = sv.payload as i64;
            let e_raw = ev.payload as i64;
            let fast = if let Some(guard) = b.try_borrow_single_thread() {
                let len = guard.len() as i64;
                let s_idx = if s_raw < 0 {
                    (len + s_raw).max(0)
                } else {
                    s_raw.min(len)
                } as usize;
                let e_idx = if e_raw < 0 {
                    (len + e_raw).max(0)
                } else {
                    e_raw.min(len)
                } as usize;
                let sub = if s_idx >= e_idx {
                    &[][..]
                } else {
                    &guard[s_idx..e_idx]
                };
                std::str::from_utf8(sub)
                    .ok()
                    .map(|st| alloc_rope_from_str(st, st.is_ascii()))
            } else {
                crate::value::with_ref(b, |guard| {
                    let len = guard.len() as i64;
                    let s_idx = if s_raw < 0 {
                        (len + s_raw).max(0)
                    } else {
                        s_raw.min(len)
                    } as usize;
                    let e_idx = if e_raw < 0 {
                        (len + e_raw).max(0)
                    } else {
                        e_raw.min(len)
                    } as usize;
                    let sub = if s_idx >= e_idx {
                        &[][..]
                    } else {
                        &guard[s_idx..e_idx]
                    };
                    std::str::from_utf8(sub)
                        .ok()
                        .map(|st| alloc_rope_from_str(st, st.is_ascii()))
                })
            };
            if let Some(res) = fast {
                write_out(out, res);
                return 0;
            }
        }
    }
    // Exact semantic fallback for non-Bytes receivers, non-int indices, or invalid UTF-8.
    let mut rooted = [ValueV2::NULL; 2];
    let base = rooted.as_mut_ptr();
    let _frame = FrameRootGuard::new(base, 2);
    let slice_args = [start, end];
    spid3r_method(base, obj, c"slice".as_ptr(), 2, slice_args.as_ptr());
    if spid3r_threw() != 0 {
        write_out(out, ValueV2::NULL);
        return 1;
    }
    let empty_args: [*const ValueV2; 0] = [];
    // SAFETY: `base` and `base.add(1)` are initialized slots in `rooted`.
    unsafe {
        spid3r_method(
            base.add(1),
            base as *const ValueV2,
            c"to_string".as_ptr(),
            0,
            empty_args.as_ptr(),
        );
    }
    if spid3r_threw() != 0 {
        write_out(out, ValueV2::NULL);
        return 1;
    }
    // SAFETY: `base.add(1)` holds the rooted `to_string()` return value.
    unsafe {
        spid3r_method(
            out,
            base.add(1) as *const ValueV2,
            c"unwrap".as_ptr(),
            0,
            empty_args.as_ptr(),
        );
    }
    spid3r_threw() as i8
}

/// `list(...)`, `map(...)`, `stack(...)` ... via the shared collections layer.
#[no_mangle]
pub extern "C" fn spid3r_construct(
    out: *mut ValueV2,
    name: *const c_char,
    argc: usize,
    argv: *const *const ValueV2,
) {
    let name = cstr(name);
    // SAFETY: AOT codegen passes a valid argv array of length argc containing initialized ValueV2 pointers.
    let args = unsafe { args_vec(argc, argv) };
    let v = match collections::construct(&name, args) {
        Ok(v) => from_value_v2(v),
        Err(msg) => rt_throw_v2(&msg),
    };
    write_out(out, v);
}

/// `obj.method(args)` — class methods for compiled instances, everything else
/// delegates to the shared collections layer (strings, lists, maps, ...).
#[no_mangle]
pub extern "C" fn spid3r_method(
    out: *mut ValueV2,
    obj: *const ValueV2,
    name: *const c_char,
    argc: usize,
    argv: *const *const ValueV2,
) {
    ffi_v2(out, "method", || {
        cancel_guard(spid3r_method_inner(obj, name, argc, argv))
    });
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn invoke_cfn_raw(
    obj: *const ValueV2,
    code: unsafe extern "C" fn(*mut ValueV2, *mut c_void, usize, *const *const ValueV2),
    env: *mut c_void,
    arity: usize,
    min_arity: usize,
    name: *const c_char,
    argc: usize,
    argv: *const *const ValueV2,
) -> ValueV2 {
    if argc + 1 < min_arity || argc + 1 > arity {
        let name_s = cstr_ref(name);
        let want = if min_arity == arity {
            format!("{} argument(s)", arity - 1)
        } else {
            format!("{} to {} argument(s)", min_arity - 1, arity - 1)
        };
        return rt_throw_v2(&format!("method {} expects {}, got {}", name_s, want, argc));
    }
    if !enter_call() {
        return rt_throw_v2("stack overflow: call depth limit reached");
    }
    let mut out = ValueV2::NULL;
    // Stack buffer avoids heap Vec allocation on the 99.9% hot path (`AOT-3`).
    if argc < 16 {
        let mut stack_args: [*const ValueV2; 16] = [std::ptr::null(); 16];
        stack_args[0] = obj;
        for i in 0..argc {
            // SAFETY: index `i < argc` is strictly within the caller-supplied FFI argv slice.
            stack_args[1 + i] = unsafe { *argv.add(i) };
        }
        // SAFETY: compiled function pointer, closure env, out-slot, and stack argv slice satisfy the AOT ABI.
        unsafe { (code)(&mut out, env, argc + 1, stack_args.as_ptr()) };
    } else {
        let mut call_args: Vec<*const ValueV2> = Vec::with_capacity(argc + 1);
        call_args.push(obj);
        for i in 0..argc {
            // SAFETY: index `i < argc` is strictly within the caller-supplied FFI argv slice.
            let p = unsafe { *argv.add(i) };
            call_args.push(p);
        }
        // SAFETY: compiled function pointer, closure env, out-slot, and argv slice satisfy the AOT ABI.
        unsafe { (code)(&mut out, env, argc + 1, call_args.as_ptr()) };
    }
    leave_call();
    out
}

fn invoke_cfn(
    obj: *const ValueV2,
    cfn: &CompiledFn,
    name: &str,
    argc: usize,
    argv: *const *const ValueV2,
) -> ValueV2 {
    if argc + 1 < cfn.min_arity || argc + 1 > cfn.arity {
        let want = if cfn.min_arity == cfn.arity {
            format!("{} argument(s)", cfn.arity - 1)
        } else {
            format!("{} to {} argument(s)", cfn.min_arity - 1, cfn.arity - 1)
        };
        return rt_throw_v2(&format!("method {} expects {}, got {}", name, want, argc));
    }
    if !enter_call() {
        return rt_throw_v2("stack overflow: call depth limit reached");
    }
    let mut out = ValueV2::NULL;
    if argc < 16 {
        let mut stack_args: [*const ValueV2; 16] = [std::ptr::null(); 16];
        stack_args[0] = obj;
        for i in 0..argc {
            // SAFETY: index `i < argc` is strictly within the caller-supplied FFI argv slice.
            stack_args[1 + i] = unsafe { *argv.add(i) };
        }
        // SAFETY: compiled function pointer, closure env, out-slot, and stack argv slice satisfy the AOT ABI.
        unsafe { (cfn.code)(&mut out, cfn.env, argc + 1, stack_args.as_ptr()) };
    } else {
        let mut call_args: Vec<*const ValueV2> = Vec::with_capacity(argc + 1);
        call_args.push(obj);
        for i in 0..argc {
            // SAFETY: index `i < argc` is strictly within the caller-supplied FFI argv slice.
            let p = unsafe { *argv.add(i) };
            call_args.push(p);
        }
        // SAFETY: compiled function pointer, closure env, out-slot, and argv slice satisfy the AOT ABI.
        unsafe { (cfn.code)(&mut out, cfn.env, argc + 1, call_args.as_ptr()) };
    }
    leave_call();
    out
}

/// Slot-based devirtualized method dispatch (`self.m(...)` / typed receivers, `AOT-2`).
/// Falls back to `spid3r_method_inner` when `slot < 0` or the receiver's runtime class
/// ID differs from `expected_class_id` (e.g. a subclass instance).
#[no_mangle]
pub extern "C" fn spid3r_method_slot(
    out: *mut ValueV2,
    obj: *const ValueV2,
    expected_class_id: u64,
    slot: i64,
    name: *const c_char,
    argc: usize,
    argv: *const *const ValueV2,
) {
    ffi_v2(out, "method_slot", || {
        cancel_guard({
            if slot >= 0 && expected_class_id != 0 {
                if let Some(Value::CInstance(inst)) = deref_heap(read_v2(obj)) {
                    let hit = if let Some(g) = inst.try_borrow_single_thread() {
                        if g.class.class_id == expected_class_id {
                            g.class
                                .vtable
                                .get(slot as usize)
                                .map(|c| (c.code, c.env, c.arity, c.min_arity))
                        } else {
                            None
                        }
                    } else {
                        let g = inst.lock().unwrap();
                        if g.class.class_id == expected_class_id {
                            g.class
                                .vtable
                                .get(slot as usize)
                                .map(|c| (c.code, c.env, c.arity, c.min_arity))
                        } else {
                            None
                        }
                    };
                    if let Some((code, env, arity, min_arity)) = hit {
                        return invoke_cfn_raw(obj, code, env, arity, min_arity, name, argc, argv);
                    }
                }
            }
            spid3r_method_inner(obj, name, argc, argv)
        })
    });
}

fn spid3r_method_inner(
    obj: *const ValueV2,
    name: *const c_char,
    argc: usize,
    argv: *const *const ValueV2,
) -> ValueV2 {
    let ov = read_v2(obj);
    let name_ref = cstr_ref(name);
    if let Some(object) = deref_heap(ov) {
        if let Value::CInstance(inst) = object {
            // Fast single-thread O(1) lookup via MRO-flattened `vtable_slots` without Arc::clone (`AOT-2`).
            if let Some(g) = inst.try_borrow_single_thread() {
                if let Some(&slot) = g.class.vtable_slots.get(name_ref.as_ref()) {
                    let cfn = &g.class.vtable[slot];
                    let (code, env, arity, min_arity) =
                        (cfn.code, cfn.env, cfn.arity, cfn.min_arity);
                    return invoke_cfn_raw(obj, code, env, arity, min_arity, name, argc, argv);
                }
            }
        }
        let maybe_class = match object {
            Value::CInstance(inst) => Some(inst.lock().unwrap().class.clone()),
            Value::CClass(c) => Some(c.clone()),
            _ => None,
        };
        if let Some(class) = maybe_class {
            if let Some(&slot) = class.vtable_slots.get(name_ref.as_ref()) {
                let cfn = &class.vtable[slot];
                return invoke_cfn(obj, cfn, name_ref.as_ref(), argc, argv);
            }
            if let Some((_, cfn)) = find_method_cclass(&class, name_ref.as_ref()) {
                return invoke_cfn(obj, &cfn, name_ref.as_ref(), argc, argv);
            }
            // LB-22: built-in runtime class identity method when not overridden.
            if name_ref.as_ref() == "class_name" {
                if argc != 0 {
                    return rt_throw_v2(&format!(
                        "method class_name expects 0 argument(s), got {}",
                        argc
                    ));
                }
                return from_value_v2(Value::Str(class.name.as_str().into()));
            }
            return rt_throw_v2(&format!(
                "class {} has no method '{}'",
                class.name, name_ref
            ));
        }
        // SAFETY: AOT codegen passes a valid argv array of length argc containing initialized ValueV2 pointers.
        let args = unsafe { args_vec(argc, argv) };
        // Track explicit mutex/rwlock guards per AOT task so locks held across
        // helper functions stay locked until explicit unlock or task exit (`OBS-003`).
        if let Some(res) = aot_try_lock_method(object, name_ref.as_ref(), &args) {
            return match res {
                Ok(v) => from_value_v2(v),
                Err(msg) => match crate::sched::take_error_thrown() {
                    Some(v) => rt_throw_value_v2(v),
                    None => rt_throw_v2(&msg),
                },
            };
        }
        return match collections::call_method_host(
            &mut NativeCallbackHost,
            object,
            name_ref.as_ref(),
            args,
        ) {
            Ok(v) => from_value_v2(v),
            Err(msg) => match crate::sched::take_error_thrown() {
                Some(v) => rt_throw_value_v2(v),
                None => rt_throw_v2(&msg),
            },
        };
    }
    if ov.is_sso() || ov.is_rope() {
        // SAFETY: AOT codegen passes a valid argv array of length argc containing initialized ValueV2 pointers.
        let args = unsafe { args_vec(argc, argv) };
        if let Some(res) = with_str_v2(ov, |s| {
            collections::string_method(s, name_ref.as_ref(), &args)
        }) {
            return match res {
                Ok(v) => from_value_v2(v),
                Err(msg) => match crate::sched::take_error_thrown() {
                    Some(v) => rt_throw_value_v2(v),
                    None => rt_throw_v2(&msg),
                },
            };
        }
    }
    let owned_obj = v2_to_value(ov);
    // SAFETY: AOT codegen passes a valid argv array of length argc containing initialized ValueV2 pointers.
    let args = unsafe { args_vec(argc, argv) };
    match collections::call_method_host(
        &mut NativeCallbackHost,
        &owned_obj,
        name_ref.as_ref(),
        args,
    ) {
        Ok(v) => from_value_v2(v),
        Err(msg) => match crate::sched::take_error_thrown() {
            Some(v) => rt_throw_value_v2(v),
            None => rt_throw_v2(&msg),
        },
    }
}

#[no_mangle]
pub extern "C" fn spid3r_super_call(
    out: *mut ValueV2,
    recv: *const ValueV2,
    parent_name: *const c_char,
    method_name: *const c_char,
    argc: usize,
    argv: *const *const ValueV2,
) {
    ffi_v2(out, "super", || {
        spid3r_super_call_inner(recv, parent_name, method_name, argc, argv)
    });
}

fn spid3r_super_call_inner(
    recv: *const ValueV2,
    parent_name: *const c_char,
    method_name: *const c_char,
    argc: usize,
    argv: *const *const ValueV2,
) -> ValueV2 {
    let object = to_owned_v2(recv);
    match object {
        Value::CInstance(_) => {}
        _ => {
            return rt_throw_v2("super is only available inside a class method");
        }
    }
    let parent = cstr(parent_name);
    if parent.is_empty() {
        return rt_throw_v2("super is not available: this class has no parent class");
    }
    let class = {
        let g = globals().lock().unwrap();
        match g.get(&parent).map(|cell| cell.clone_value()) {
            Some(Value::CClass(c)) => c,
            Some(_) => return rt_throw_v2(&format!("'{}' is not a class", parent)),
            None => return rt_throw_v2(&format!("unknown class '{}'", parent)),
        }
    };
    // SAFETY: AOT codegen passes a valid argv array of length argc containing initialized ValueV2 pointers.
    let args = unsafe { args_vec(argc, argv) };
    if method_name.is_null() {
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
            None => {
                return rt_throw_v2(&format!("class '{}' has no constructor", class.name));
            }
        };
        if argc + 1 < ctor.min_arity || argc + 1 > ctor.arity {
            let want = if ctor.min_arity == ctor.arity {
                format!("{} argument(s)", ctor.arity.saturating_sub(1))
            } else {
                format!(
                    "{} to {} argument(s)",
                    ctor.min_arity.saturating_sub(1),
                    ctor.arity.saturating_sub(1)
                )
            };
            return rt_throw_v2(&format!(
                "constructor {}::new expects {}, got {}",
                ctor_class_name, want, argc
            ));
        }
        if !enter_call() {
            return rt_throw_v2("stack overflow: call depth limit reached");
        }
        let n = argc + 2;
        let mut frame_vals = vec![ValueV2::NULL; n];
        let base = frame_vals.as_mut_ptr();
        let _frame = FrameRootGuard::new(base, n);
        // SAFETY: `base` points to `n == argc + 2` initialized `ValueV2` slots in `frame_vals`.
        unsafe {
            *base = from_value_v2(object.clone());
            for (i, a) in args.iter().enumerate() {
                *base.add(1 + i) = from_value_v2(a.clone());
            }
        }
        let call_args: Vec<*const ValueV2> = (0..argc + 1)
            .map(|i| {
                // SAFETY: `i < argc + 1 < n` is strictly within `frame_vals`.
                unsafe { base.add(i) as *const ValueV2 }
            })
            .collect();
        let env = ctor.env;
        let code = ctor.code;
        // SAFETY: compiled function pointer, closure env, rooted out-slot (`argc + 1`), and argv slice satisfy the AOT calling convention.
        unsafe { (code)(base.add(argc + 1), env, argc + 1, call_args.as_ptr()) };
        leave_call();
        drop(_frame);
        drop(frame_vals);
        return ValueV2::NULL;
    }
    let m = cstr(method_name);
    let (_, f) = match find_method_cclass(&class, &m) {
        Some(x) => x,
        None => {
            return rt_throw_v2(&format!("class {} has no method '{}'", class.name, m));
        }
    };
    if argc + 1 < f.min_arity || argc + 1 > f.arity {
        let want = if f.min_arity == f.arity {
            format!("{} argument(s)", f.arity.saturating_sub(1))
        } else {
            format!(
                "{} to {} argument(s)",
                f.min_arity.saturating_sub(1),
                f.arity.saturating_sub(1)
            )
        };
        return rt_throw_v2(&format!("method {} expects {}, got {}", m, want, argc));
    }
    if !enter_call() {
        return rt_throw_v2("stack overflow: call depth limit reached");
    }
    let n = argc + 2;
    let mut frame_vals = vec![ValueV2::NULL; n];
    let base = frame_vals.as_mut_ptr();
    let _frame = FrameRootGuard::new(base, n);
    // SAFETY: `base` points to `n == argc + 2` initialized `ValueV2` slots in `frame_vals`.
    unsafe {
        *base = from_value_v2(object.clone());
        for (i, a) in args.iter().enumerate() {
            *base.add(1 + i) = from_value_v2(a.clone());
        }
    }
    let call_args: Vec<*const ValueV2> = (0..argc + 1)
        .map(|i| {
            // SAFETY: `i < argc + 1 < n` is strictly within `frame_vals`.
            unsafe { base.add(i) as *const ValueV2 }
        })
        .collect();
    let env = f.env;
    let code = f.code;
    // SAFETY: compiled function pointer, closure env, rooted out-slot (`argc + 1`), and argv slice satisfy the AOT calling convention.
    unsafe { (code)(base.add(argc + 1), env, argc + 1, call_args.as_ptr()) };
    leave_call();
    // SAFETY: `argc + 1 < n` is valid and initialized by `code`.
    let out = unsafe { *base.add(argc + 1) };
    drop(_frame);
    drop(frame_vals);
    out
}

struct NativeCallbackHost;

impl collections::CallbackHost for NativeCallbackHost {
    fn call_callback(&mut self, f: &Value, args: Vec<Value>) -> Result<Value, String> {
        match f {
            Value::Cfn(cfn) => {
                if args.len() < cfn.min_arity || args.len() > cfn.arity {
                    let want = if cfn.min_arity == cfn.arity {
                        format!("{} argument(s)", cfn.arity)
                    } else {
                        format!("{} to {} argument(s)", cfn.min_arity, cfn.arity)
                    };
                    return Err(format!(
                        "{} expects {}, got {}",
                        cfn.name.as_deref().unwrap_or("fn"),
                        want,
                        args.len()
                    ));
                }
                let code = cfn.code;
                let env = cfn.env;
                if !enter_call() {
                    return Err("stack overflow: call depth limit reached".to_string());
                }
                let argc = args.len();
                let n = argc + 1;
                let mut frame_vals = vec![ValueV2::NULL; n];
                let base = frame_vals.as_mut_ptr();
                let _frame = FrameRootGuard::new(base, n);
                // SAFETY: `base` points to `n == argc + 1` initialized `ValueV2` slots in `frame_vals`.
                unsafe {
                    for (i, a) in args.iter().enumerate() {
                        *base.add(i) = from_value_v2(a.clone());
                    }
                }
                let argv: Vec<*const ValueV2> = (0..argc)
                    .map(|i| {
                        // SAFETY: `i < argc < n` is strictly within `frame_vals`.
                        unsafe { base.add(i) as *const ValueV2 }
                    })
                    .collect();
                // SAFETY: compiled function pointer, closure env, rooted out-slot (`argc`), and argv slice satisfy the AOT calling convention.
                unsafe { (code)(base.add(argc), env, argc, argv.as_ptr()) };
                leave_call();
                let res = if spid3r_threw() != 0 {
                    let msg = THROWN.with(|t| match t.borrow().as_ref() {
                        Some(v) => crate::value::display_value(v),
                        None => "throw in callback".to_string(),
                    });
                    Err(msg)
                } else {
                    // SAFETY: `argc < n` is valid and initialized by `code`.
                    let out = unsafe { *base.add(argc) };
                    Ok(v2_to_value(out))
                };
                drop(_frame);
                drop(frame_vals);
                res
            }
            Value::Native(n) => with_native_ctx(|ctx| (n.func)(ctx, args)),
            Value::NativeClosure(n) => with_native_ctx(|ctx| (n.func)(ctx, args)),
            Value::CClass(c) => {
                let r = construct_cinstance(c.clone(), args);
                if spid3r_threw() != 0 {
                    let msg = THROWN.with(|t| match t.borrow().as_ref() {
                        Some(v) => crate::value::display_value(v),
                        None => "throw in constructor".to_string(),
                    });
                    return Err(msg);
                }
                Ok(v2_to_value(r))
            }
            other => Err(format!(
                "{} is not callable in the native backend (interpreted closures \
                 from the tree engine cannot run in compiled code)",
                crate::value::type_name(other)
            )),
        }
    }
}

fn find_method_cclass(
    class: &std::sync::Arc<crate::value::CompiledClass>,
    name: &str,
) -> Option<(crate::ast::Vis, std::sync::Arc<CompiledFn>)> {
    let mut cur = Some(class.clone());
    while let Some(c) = cur {
        if let Some((vis, f)) = c.methods.get(name) {
            return Some((*vis, f.clone()));
        }
        cur = c.parent.clone();
    }
    None
}

#[cold]
#[inline(never)]
fn throw_missing_key_bytes(raw: &[u8]) -> i8 {
    let k = std::str::from_utf8(raw).unwrap_or("");
    rt_throw_v2(&collections::missing_map_key_str(k));
    1
}

#[cold]
#[inline(never)]
fn throw_missing_key_str(key: &str) -> i8 {
    rt_throw_v2(&collections::missing_map_key_str(key));
    1
}

#[cold]
#[inline(never)]
fn throw_missing_key_int(n: i64) -> i8 {
    rt_throw_v2(&collections::missing_map_key_int(n));
    1
}

#[cold]
#[inline(never)]
fn throw_index_oob(i: i64, len: usize) -> i8 {
    rt_throw_v2(&format!("index {} out of bounds for length {}", i, len));
    1
}

#[cold]
#[inline(never)]
fn index_get_slow(out: *mut ValueV2, ov: ValueV2, iv: ValueV2) -> i8 {
    if let Some(object) = deref_heap(ov) {
        if let Value::Bytes(b) = object {
            if iv.tag == ValueV2::TAG_INT {
                if let Some(byte) = crate::value::with_ref(b, |guard| {
                    let len = guard.len();
                    let i = iv.payload as i64;
                    let resolved = if i < 0 { len as i64 + i } else { i };
                    if resolved >= 0 && (resolved as usize) < len {
                        Some(guard[resolved as usize])
                    } else {
                        None
                    }
                }) {
                    write_out(out, ValueV2::from_int(byte as i64));
                    return 0;
                }
            }
        }
        if matches!(object, Value::CInstance(_)) {
            let obj_val = object.clone();
            let idx_val = v2_to_value(iv);
            if let Some(res) = native_try_operator(&obj_val, &idx_val, "__getitem__") {
                return match res {
                    Ok(v) => {
                        write_out(out, from_value_v2(v));
                        0
                    }
                    Err(msg) => {
                        rt_throw_v2(&msg);
                        1
                    }
                };
            }
        }
        return match collections::index_get(object, &v2_to_value(iv)) {
            Ok(v) => {
                write_out(out, from_value_v2(v));
                0
            }
            Err(msg) => {
                rt_throw_v2(&msg);
                1
            }
        };
    }
    match collections::index_get(&v2_to_value(ov), &v2_to_value(iv)) {
        Ok(v) => {
            write_out(out, from_value_v2(v));
            0
        }
        Err(msg) => {
            rt_throw_v2(&msg);
            1
        }
    }
}

#[cold]
#[inline(never)]
fn index_get_non_hot(out: *mut ValueV2, ov: ValueV2, iv: ValueV2) -> i8 {
    if let Some(object) = deref_heap(ov) {
        match object {
            Value::Map(m) if iv.tag == ValueV2::TAG_INT => {
                let n = iv.payload as i64;
                return crate::value::with_ref(m, |guard| {
                    match guard.find(&crate::value::MapKey::Int(n)) {
                        Some(i) => {
                            write_out(out, value_ref_to_v2(guard.get_value_at(i).unwrap()));
                            0
                        }
                        None => throw_missing_key_int(n),
                    }
                });
            }
            Value::Map(m) => {
                if let Some(rc) = with_str_v2(iv, |k| {
                    crate::value::with_ref(m, |guard| match guard.get_str(k) {
                        Some(v) => {
                            write_out(out, value_ref_to_v2(v));
                            0
                        }
                        None => throw_missing_key_str(k),
                    })
                }) {
                    return rc;
                }
            }
            _ => {}
        }
    }
    index_get_slow(out, ov, iv)
}

#[cold]
#[inline(never)]
fn index_get_map_sso_locked(
    out: *mut ValueV2,
    m: &crate::value::Ref<crate::value::collections::MapData>,
    raw: &[u8],
    h: u64,
) -> i8 {
    crate::value::with_ref(m, |guard| match guard.get_str_bytes_with_hash(raw, h) {
        Some(v) => {
            write_out(out, value_ref_to_v2(v));
            0
        }
        None => throw_missing_key_bytes(raw),
    })
}

#[inline(always)]
fn vec_elem_to_v2(guard: &collections::VecData, resolved: usize) -> ValueV2 {
    match guard.storage() {
        collections::VecStorage::Int(v) => ValueV2::from_int(v[resolved]),
        collections::VecStorage::Float(v) => ValueV2::from_float(v[resolved]),
        collections::VecStorage::Any(v) => value_ref_to_v2(&v[resolved]),
        collections::VecStorage::Empty => unreachable!(),
    }
}

#[cold]
#[inline(never)]
fn index_get_list_locked(
    out: *mut ValueV2,
    d: &crate::value::Ref<crate::value::collections::VecData>,
    i: i64,
) -> i8 {
    crate::value::with_ref(d, |guard| {
        let len = guard.len();
        let resolved = if i < 0 { len as i64 + i } else { i };
        if resolved >= 0 && (resolved as usize) < len {
            write_out(out, vec_elem_to_v2(guard, resolved as usize));
            0
        } else {
            throw_index_oob(i, len)
        }
    })
}

#[inline(always)]
fn index_get_hot(out: *mut ValueV2, obj: *const ValueV2, idx: *const ValueV2) -> i8 {
    let ov = read_v2(obj);
    let iv = read_v2(idx);
    if let Some(object) = deref_heap(ov) {
        match object {
            Value::Map(m) if iv.is_sso() => {
                #[cfg(target_endian = "little")]
                let (raw, h) = {
                    let sso_len = iv.sso_len();
                    // SAFETY: `iv` is a local `#[repr(C)]` `ValueV2 { u64, u64 }`.
                    // On little-endian targets, bytes `1..1 + sso_len` (`<= 15`)
                    // hold valid UTF-8 written exclusively by `ValueV2` SSO constructors.
                    // SAFETY: AOT runtime trampoline arguments and pointers satisfy the compiled calling-convention invariants.
                    let raw = unsafe {
                        std::slice::from_raw_parts(
                            (&iv as *const ValueV2 as *const u8).add(1),
                            sso_len,
                        )
                    };
                    let h = collections::fx_hash_sso_tag_le(iv.tag, raw);
                    (raw, h)
                };
                #[cfg(not(target_endian = "little"))]
                let mut sso_buf = [0u8; 16];
                #[cfg(not(target_endian = "little"))]
                let (raw, h) = {
                    let sso_len = iv.write_sso_bytes(&mut sso_buf);
                    let raw = &sso_buf[1..1 + sso_len];
                    (raw, collections::fx_hash_bytes(raw))
                };
                if let Some(guard) = m.try_borrow_single_thread() {
                    return match guard.get_str_bytes_with_hash(raw, h) {
                        Some(v) => {
                            write_out(out, value_ref_to_v2(v));
                            0
                        }
                        None => throw_missing_key_bytes(raw),
                    };
                }
                return index_get_map_sso_locked(out, m, raw, h);
            }
            Value::Bytes(b) if iv.tag == ValueV2::TAG_INT => {
                let i = iv.payload as i64;
                if let Some(guard) = b.try_borrow_single_thread() {
                    let len = guard.len();
                    let resolved = if i < 0 { len as i64 + i } else { i };
                    return if resolved >= 0 && (resolved as usize) < len {
                        write_out(out, ValueV2::from_int(guard[resolved as usize] as i64));
                        0
                    } else {
                        throw_index_oob(i, len)
                    };
                }
            }
            Value::List(d) | Value::VecDyn(d) if iv.tag == ValueV2::TAG_INT => {
                let i = iv.payload as i64;
                if let Some(guard) = d.try_borrow_single_thread() {
                    let len = guard.len();
                    let resolved = if i < 0 { len as i64 + i } else { i };
                    return if resolved >= 0 && (resolved as usize) < len {
                        write_out(out, vec_elem_to_v2(guard, resolved as usize));
                        0
                    } else {
                        throw_index_oob(i, len)
                    };
                }
                return index_get_list_locked(out, d, i);
            }
            Value::Vector(v) if iv.tag == ValueV2::TAG_INT => {
                let i = iv.payload as i64;
                if let Some(guard) = v.try_borrow_single_thread() {
                    let len = guard.data.len();
                    let resolved = if i >= 0 {
                        let u = i as usize;
                        if u < len {
                            Some(u)
                        } else {
                            None
                        }
                    } else {
                        let neg = i.unsigned_abs() as usize;
                        if neg > 0 && neg <= len {
                            Some(len - neg)
                        } else {
                            None
                        }
                    };
                    return match resolved {
                        Some(u) => {
                            write_out(out, ValueV2::from_float(guard.data[u]));
                            0
                        }
                        None => throw_index_oob(i, len),
                    };
                }
            }
            Value::Matrix(m) if iv.tag == ValueV2::TAG_INT => {
                let i = iv.payload as i64;
                if i >= 0 {
                    if let Some(guard) = m.try_borrow_single_thread() {
                        if let Some(&val) = guard.data.get(i as usize) {
                            write_out(out, ValueV2::from_float(val));
                            return 0;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    index_get_non_hot(out, ov, iv)
}

#[cold]
#[inline(never)]
fn index_get_reuse_fallback(out: *mut ValueV2, obj: *const ValueV2, idx: *const ValueV2) -> i8 {
    index_get_hot(out, obj, idx)
}

#[no_mangle]
pub extern "C" fn spid3r_index_get(out: *mut ValueV2, obj: *const ValueV2, idx: *const ValueV2) {
    let _ = index_get_hot(out, obj, idx);
}

#[cold]
#[inline(never)]
fn index_get_i64_slow(out: *mut ValueV2, obj: *const ValueV2, idx: i64) -> i8 {
    let iv = ValueV2::from_int(idx);
    index_get_hot(out, obj, &iv)
}

/// Direct unboxed-`i64` index lookup returning throw flag (`0` ok, `1` threw),
/// avoiding stack `ValueV2` boxing on integer-indexed `List`/`Bytes`/`Vector`/`Str`.
#[no_mangle]
pub extern "C" fn spid3r_index_get_i64_chk(out: *mut ValueV2, obj: *const ValueV2, idx: i64) -> i8 {
    let ov = read_v2(obj);
    if ov.is_sso() {
        #[cfg(target_endian = "little")]
        {
            if ((ov.tag | ov.payload) & 0x8080_8080_8080_8080) == 0 {
                let len = ov.sso_len();
                let resolved = if idx < 0 { len as i64 + idx } else { idx };
                return if resolved >= 0 && (resolved as usize) < len {
                    let mut buf = [0u8; 16];
                    let _ = ov.write_sso_bytes(&mut buf);
                    let b = buf[1 + resolved as usize];
                    write_out(
                        out,
                        ValueV2 {
                            tag: (ValueV2::TAG_SSO_BASE + 1) | ((b as u64) << 8),
                            payload: 0,
                        },
                    );
                    0
                } else {
                    throw_index_oob(idx, len)
                };
            }
        }
        return index_get_i64_slow(out, obj, idx);
    }
    if let Some(object) = deref_heap(ov) {
        match object {
            Value::List(d) | Value::VecDyn(d) => {
                if let Some(guard) = d.try_borrow_single_thread() {
                    let len = guard.len();
                    let resolved = if idx < 0 { len as i64 + idx } else { idx };
                    return if resolved >= 0 && (resolved as usize) < len {
                        write_out(out, vec_elem_to_v2(guard, resolved as usize));
                        0
                    } else {
                        throw_index_oob(idx, len)
                    };
                }
            }
            Value::Bytes(b) => {
                if let Some(guard) = b.try_borrow_single_thread() {
                    let len = guard.len();
                    let resolved = if idx < 0 { len as i64 + idx } else { idx };
                    return if resolved >= 0 && (resolved as usize) < len {
                        write_out(out, ValueV2::from_int(guard[resolved as usize] as i64));
                        0
                    } else {
                        throw_index_oob(idx, len)
                    };
                }
            }
            Value::Str(s) => {
                if s.is_ascii_fast() {
                    let bytes = s.as_str().as_bytes();
                    let len = bytes.len();
                    let resolved = if idx < 0 { len as i64 + idx } else { idx };
                    return if resolved >= 0 && (resolved as usize) < len {
                        let b = bytes[resolved as usize];
                        write_out(
                            out,
                            ValueV2 {
                                tag: (ValueV2::TAG_SSO_BASE + 1) | ((b as u64) << 8),
                                payload: 0,
                            },
                        );
                        0
                    } else {
                        throw_index_oob(idx, len)
                    };
                }
                return match s.char_at(idx) {
                    Ok(ch) => {
                        let mut ch_buf = [0u8; 4];
                        let ch_bytes = ch.encode_utf8(&mut ch_buf).as_bytes();
                        write_out(out, ValueV2::from_sso_bytes(ch_bytes));
                        0
                    }
                    Err(msg) => {
                        rt_throw_v2(&msg);
                        1
                    }
                };
            }
            _ => {}
        }
    }
    index_get_i64_slow(out, obj, idx)
}

#[cold]
#[inline(never)]
fn index2_get_i64_slow(out: *mut ValueV2, obj: *const ValueV2, i: i64, k: i64) -> i8 {
    let mut mid = ValueV2::NULL;
    if spid3r_index_get_i64_chk(&mut mid, obj, i) != 0 {
        return 1;
    }
    spid3r_index_get_i64_chk(out, &mid, k)
}

/// Fused 2-D integer index read (`a[i][k]`) avoiding any intermediate
/// `ValueV2` box or `Arc` clone on `AOT_HEAP` (`P4-1`).
#[no_mangle]
pub extern "C" fn spid3r_index2_get_i64_chk(
    out: *mut ValueV2,
    obj: *const ValueV2,
    i: i64,
    k: i64,
) -> i8 {
    let ov = read_v2(obj);
    if let Some(Value::List(outer) | Value::VecDyn(outer)) = deref_heap(ov) {
        if let Some(outer_guard) = outer.try_borrow_single_thread() {
            let olen = outer_guard.len();
            let ri = if i < 0 { olen as i64 + i } else { i };
            if ri < 0 || (ri as usize) >= olen {
                return throw_index_oob(i, olen);
            }
            if let collections::VecStorage::Any(rows) = outer_guard.storage() {
                match &rows[ri as usize] {
                    Value::List(inner) | Value::VecDyn(inner) => {
                        if std::sync::Arc::ptr_eq(outer, inner) {
                            let rk = if k < 0 { olen as i64 + k } else { k };
                            return if rk >= 0 && (rk as usize) < olen {
                                write_out(out, vec_elem_to_v2(outer_guard, rk as usize));
                                0
                            } else {
                                throw_index_oob(k, olen)
                            };
                        } else if let Some(inner_guard) = inner.try_borrow_single_thread() {
                            let ilen = inner_guard.len();
                            let rk = if k < 0 { ilen as i64 + k } else { k };
                            return if rk >= 0 && (rk as usize) < ilen {
                                write_out(out, vec_elem_to_v2(inner_guard, rk as usize));
                                0
                            } else {
                                throw_index_oob(k, ilen)
                            };
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    index2_get_i64_slow(out, obj, i, k)
}

/// Phase 2: index lookup returning the throw flag (`0` ok, `1` threw) so
/// generated code avoids a separate `spid3r_threw()` FFI call.
#[no_mangle]
pub extern "C" fn spid3r_index_get_chk(
    out: *mut ValueV2,
    obj: *const ValueV2,
    idx: *const ValueV2,
) -> i8 {
    index_get_hot(out, obj, idx)
}

/// Phase 4b: allocate one frame-rooted reusable heap holder box before a loop
/// for non-escaping loop-local container indexing.
#[no_mangle]
pub extern "C" fn spid3r_reuse_box_new(out: *mut ValueV2) {
    write_out(out, alloc_heap_v2(Value::Null));
}

#[inline(always)]
fn index_get_reuse_guard(
    out: *mut ValueV2,
    holder_ptr: *mut Value,
    guard: &crate::value::collections::VecData,
    i: i64,
    old_to_drop: &mut Option<Value>,
) -> i8 {
    let len = guard.len();
    let resolved = if i < 0 { len as i64 + i } else { i };
    if resolved < 0 || (resolved as usize) >= len {
        return throw_index_oob(i, len);
    }
    let idx_u = resolved as usize;
    let items = match guard.storage() {
        collections::VecStorage::Int(v) => {
            write_out(out, ValueV2::from_int(v[idx_u]));
            return 0;
        }
        collections::VecStorage::Float(v) => {
            write_out(out, ValueV2::from_float(v[idx_u]));
            return 0;
        }
        collections::VecStorage::Any(v) => v.as_slice(),
        collections::VecStorage::Empty => unreachable!(),
    };
    let item = &items[idx_u];
    let inline = match item {
        Value::Null => Some(ValueV2::NULL),
        Value::Bool(b) => Some(ValueV2::from_bool(*b)),
        Value::Int(n) => Some(ValueV2::from_int(*n)),
        Value::Float(f) => Some(ValueV2::from_float(*f)),
        Value::Str(s) if s.len() <= 15 => Some(ValueV2::from_sso_str(s.as_ref())),
        _ => None,
    };
    if let Some(v2) = inline {
        write_out(out, v2);
        return 0;
    }
    if !holder_ptr.is_null() {
        let cloned = item.clone();
        // SAFETY: `box_holder` was allocated by `spid3r_reuse_box_new`
        // on this thread and remains frame-rooted for the loop lifetime;
        // the compiler proved this binding never escapes the iteration.
        // SAFETY: AOT runtime trampoline arguments and pointers satisfy the compiled calling-convention invariants.
        *old_to_drop = Some(unsafe { std::mem::replace(&mut *holder_ptr, cloned) });
        write_out(out, ValueV2::from_heap_ptr(holder_ptr));
        return 0;
    }
    write_out(out, value_ref_to_v2(item));
    0
}

#[cold]
#[inline(never)]
fn index_get_reuse_locked(
    out: *mut ValueV2,
    holder_ptr: *mut Value,
    d: &crate::value::Ref<crate::value::collections::VecData>,
    i: i64,
) -> i8 {
    let mut old_to_drop: Option<Value> = None;
    let rc = crate::value::with_ref(d, |guard| {
        index_get_reuse_guard(out, holder_ptr, guard, i, &mut old_to_drop)
    });
    drop(old_to_drop);
    rc
}

/// Phase 4b: list/index lookup that overwrites a non-escaping loop-local holder
/// box in place on heap elements (`0` ok, `1` threw), avoiding per-iteration
/// `AOT_HEAP` growth and GC sweeps.
#[no_mangle]
pub extern "C" fn spid3r_index_get_reuse_chk(
    out: *mut ValueV2,
    box_holder: *const ValueV2,
    obj: *const ValueV2,
    idx: *const ValueV2,
) -> i8 {
    let ov = read_v2(obj);
    let iv = read_v2(idx);
    if iv.tag == ValueV2::TAG_INT {
        if let Some(Value::List(d) | Value::VecDyn(d)) = deref_heap(ov) {
            let bh = read_v2(box_holder);
            let holder_ptr = if bh.tag == ValueV2::TAG_HEAP {
                bh.as_heap_ptr()
            } else {
                std::ptr::null_mut()
            };
            let i = iv.payload as i64;
            let mut old_to_drop: Option<Value> = None;
            let fast_rc = d
                .try_borrow_single_thread()
                .map(|guard| index_get_reuse_guard(out, holder_ptr, guard, i, &mut old_to_drop));
            if let Some(rc) = fast_rc {
                drop(old_to_drop);
                return rc;
            }
            return index_get_reuse_locked(out, holder_ptr, d, i);
        }
    }
    index_get_reuse_fallback(out, obj, idx)
}

/// Borrowed read-only list element lookup for compiler-proven non-escaping
/// loop-local bindings over unmutated containers (`0` ok, `1` threw), avoiding
/// `Arc::clone`, `Arc::drop`, and `AOT_HEAP` box churn.
#[no_mangle]
pub extern "C" fn spid3r_index_get_borrow_chk(
    out: *mut ValueV2,
    box_holder: *const ValueV2,
    obj: *const ValueV2,
    idx: *const ValueV2,
) -> i8 {
    if crate::value::is_single_thread_process() {
        let ov = read_v2(obj);
        let iv = read_v2(idx);
        if iv.tag == ValueV2::TAG_INT {
            if let Some(Value::List(d) | Value::VecDyn(d)) = deref_heap(ov) {
                if let Some(guard) = d.try_borrow_single_thread() {
                    let len = guard.len();
                    let i = iv.payload as i64;
                    let resolved = if i < 0 { len as i64 + i } else { i };
                    if resolved < 0 || (resolved as usize) >= len {
                        return throw_index_oob(i, len);
                    }
                    let idx_u = resolved as usize;
                    let v2 = match guard.storage() {
                        collections::VecStorage::Int(v) => ValueV2::from_int(v[idx_u]),
                        collections::VecStorage::Float(v) => ValueV2::from_float(v[idx_u]),
                        collections::VecStorage::Any(items) => match &items[idx_u] {
                            Value::Null => ValueV2::NULL,
                            Value::Bool(b) => ValueV2::from_bool(*b),
                            Value::Int(n) => ValueV2::from_int(*n),
                            Value::Float(f) => ValueV2::from_float(*f),
                            Value::Str(s) if s.len() <= 15 => ValueV2::from_sso_str(s.as_ref()),
                            other => ValueV2::from_heap_ptr((other as *const Value) as *mut Value),
                        },
                        collections::VecStorage::Empty => unreachable!(),
                    };
                    write_out(out, v2);
                    return 0;
                }
            }
        }
    }
    spid3r_index_get_reuse_chk(out, box_holder, obj, idx)
}

/// Return the non-negative length of built-in containers/strings or `-1` for any
/// other receiver (such as custom class instances with a user-defined `.len()`).
#[no_mangle]
pub extern "C" fn spid3r_fast_len_i64(obj: *const ValueV2) -> i64 {
    if obj.is_null() {
        return -1;
    }
    let ov = read_v2(obj);
    if ov.is_sso() {
        return ov
            .with_sso_str(|s| {
                if s.is_ascii() {
                    s.len() as i64
                } else {
                    s.chars().count() as i64
                }
            })
            .unwrap_or(-1);
    }
    if ov.is_rope() {
        return with_rope_str(ov, |s| {
            if s.is_ascii() {
                s.len() as i64
            } else {
                s.chars().count() as i64
            }
        })
        .unwrap_or(-1);
    }
    if let Some(object) = deref_heap(ov) {
        match object {
            Value::List(d) | Value::VecDyn(d) => {
                if let Some(g) = d.try_borrow_single_thread() {
                    return g.len() as i64;
                }
                return crate::value::with_ref(d, |g| g.len() as i64);
            }
            Value::Str(s) => {
                return if s.is_ascii() {
                    s.len() as i64
                } else {
                    s.chars().count() as i64
                };
            }
            Value::Map(m) => {
                let n_opt = if let Some(guard) = m.try_borrow_single_thread() {
                    if !guard.namespace {
                        Some(guard.len() as i64)
                    } else {
                        None
                    }
                } else {
                    crate::value::with_ref(m, |guard| {
                        if !guard.namespace {
                            Some(guard.len() as i64)
                        } else {
                            None
                        }
                    })
                };
                if let Some(n) = n_opt {
                    return n;
                }
            }
            Value::Bytes(b) => {
                if let Some(g) = b.try_borrow_single_thread() {
                    return g.len() as i64;
                }
                return crate::value::with_ref(b, |g| g.len() as i64);
            }
            Value::ListView(v) => {
                return v.len as i64;
            }
            _ => {}
        }
    }
    -1
}

#[no_mangle]
pub extern "C" fn spid3r_list_len(out: *mut ValueV2, obj: *const ValueV2) {
    let ov = read_v2(obj);
    if ov.is_sso() {
        let n = ov
            .with_sso_str(|s| {
                if s.is_ascii() {
                    s.len()
                } else {
                    s.chars().count()
                }
            })
            .unwrap_or(0);
        write_out(out, ValueV2::from_int(n as i64));
        return;
    }
    if ov.is_rope() {
        if let Some(n) = with_rope_str(ov, |s| {
            if s.is_ascii() {
                s.len()
            } else {
                s.chars().count()
            }
        }) {
            write_out(out, ValueV2::from_int(n as i64));
            return;
        }
    }
    if let Some(object) = deref_heap(ov) {
        match object {
            Value::List(d) | Value::VecDyn(d) => {
                let n = if let Some(g) = d.try_borrow_single_thread() {
                    g.len() as i64
                } else {
                    crate::value::with_ref(d, |g| g.len() as i64)
                };
                write_out(out, ValueV2::from_int(n));
                return;
            }
            Value::Str(s) => {
                let n = if s.is_ascii() {
                    s.len()
                } else {
                    s.chars().count()
                };
                write_out(out, ValueV2::from_int(n as i64));
                return;
            }
            Value::Map(m) => {
                let n_opt = if let Some(guard) = m.try_borrow_single_thread() {
                    if !guard.namespace {
                        Some(guard.len() as i64)
                    } else {
                        None
                    }
                } else {
                    crate::value::with_ref(m, |guard| {
                        if !guard.namespace {
                            Some(guard.len() as i64)
                        } else {
                            None
                        }
                    })
                };
                if let Some(n) = n_opt {
                    write_out(out, ValueV2::from_int(n));
                    return;
                }
            }
            Value::Bytes(b) => {
                let n = if let Some(g) = b.try_borrow_single_thread() {
                    g.len() as i64
                } else {
                    crate::value::with_ref(b, |g| g.len() as i64)
                };
                write_out(out, ValueV2::from_int(n));
                return;
            }
            _ => {}
        }
    }
    ffi_v2(out, "list_len", || {
        cancel_guard(spid3r_method_inner(
            obj,
            c"len".as_ptr(),
            0,
            std::ptr::null(),
        ))
    });
}

/// Fused `dst.push([a, b, ...])` pushing a fresh list literal directly into `dst`
/// without allocating an intermediate `AOT_HEAP` `Box<Value>` or `Arc::clone`.
#[no_mangle]
pub extern "C" fn spid3r_list_push_new_list(
    out: *mut ValueV2,
    obj: *const ValueV2,
    argc: usize,
    argv: *const *const ValueV2,
) {
    let mut items = Vec::with_capacity(argc);
    let mut all_scalar = true;
    for i in 0..argc {
        // SAFETY: AOT codegen passes `argc` initialized `*const ValueV2` argument pointers.
        let p = unsafe { *argv.add(i) };
        let v = to_owned_v2(p);
        if all_scalar && !crate::value::collections::seq::is_non_recursive_scalar(&v) {
            all_scalar = false;
        }
        items.push(v);
    }
    let inner = if all_scalar {
        Value::List(crate::value::new_untracked_ref(
            crate::value::collections::VecData::from_items_untracked(items),
        ))
    } else {
        Value::List(crate::value::new_ref(
            crate::value::collections::VecData::from_items(items),
        ))
    };
    if let Some(Value::List(d) | Value::VecDyn(d)) = deref_heap(read_v2(obj)) {
        if !all_scalar {
            collections::seq::track_if_untracked(&inner);
        }
        let track_self = {
            let mut g = crate::value::lock_ref(d);
            let nt = g.needs_track_for(&inner);
            g.push_item(inner);
            nt
        };
        if track_self {
            crate::value::gc::track(d.clone());
        }
        write_out(out, ValueV2::NULL);
        return;
    }
    let val_v2 = alloc_heap_v2(inner);
    spid3r_list_push(out, obj, &val_v2);
}

/// COMP-02 escape-analysis fast path for `xs.push(v)` on a statically proven
/// function-local, non-escaping list. Mutates via `with_mut_exclusive` (zero
/// `Mutex::lock()` even in multithreaded servers) and skips `gc::track` since a
/// non-escaping local container cannot participate in a surviving reference cycle
/// (keeping `weak_count == 0` for subsequent lock-free ops).
#[no_mangle]
pub extern "C" fn spid3r_list_push_local(
    out: *mut ValueV2,
    obj: *const ValueV2,
    val: *const ValueV2,
) {
    if let Some(Value::List(d) | Value::VecDyn(d)) = deref_heap(read_v2(obj)) {
        let cap_mb = crate::budget::active_mem_cap_mb();
        let owned = to_owned_v2(val);
        let mut need_track = false;
        crate::value::with_mut_exclusive(d, |g| {
            if cap_mb > 0 && !g.gc_tracked && g.len() >= 256 {
                g.gc_tracked = true;
                need_track = true;
            }
            g.push_item(owned);
        });
        if need_track {
            crate::value::gc::track(d.clone());
        }
        if cap_mb > 0 {
            if let Some(msg) = crate::value::gc::check_memory_cap(cap_mb) {
                write_out(out, rt_throw_v2(&msg));
                return;
            }
        }
        write_out(out, ValueV2::NULL);
        return;
    }
    spid3r_list_push(out, obj, val);
}

#[no_mangle]
pub extern "C" fn spid3r_list_push(out: *mut ValueV2, obj: *const ValueV2, val: *const ValueV2) {
    if let Some(Value::List(d) | Value::VecDyn(d)) = deref_heap(read_v2(obj)) {
        let cap_mb = crate::budget::active_mem_cap_mb();
        let owned = to_owned_v2(val);
        let non_scalar = !collections::seq::is_non_recursive_scalar(&owned);
        if non_scalar {
            collections::seq::track_if_untracked(&owned);
        }
        let track_self = {
            let mut g = crate::value::lock_ref(d);
            let nt = if !g.gc_tracked && (non_scalar || (cap_mb > 0 && g.len() >= 256)) {
                g.gc_tracked = true;
                true
            } else {
                false
            };
            g.push_item(owned);
            nt
        };
        if track_self {
            crate::value::gc::track(d.clone());
        }
        if cap_mb > 0 {
            if let Some(msg) = crate::value::gc::check_memory_cap(cap_mb) {
                write_out(out, rt_throw_v2(&msg));
                return;
            }
        }
        write_out(out, ValueV2::NULL);
        return;
    }
    ffi_v2(out, "list_push", || {
        let argv = [val];
        cancel_guard(spid3r_method_inner(obj, c"push".as_ptr(), 1, argv.as_ptr()))
    });
}

/// Phase 2: format `i64` in decimal into a stack buffer with no heap allocation.
#[inline]
fn format_i64_stack(n: i64, buf: &mut [u8; 24]) -> &[u8] {
    let mut mag = n.unsigned_abs();
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (mag % 10) as u8;
        mag /= 10;
        if mag == 0 {
            break;
        }
    }
    if n < 0 {
        pos -= 1;
        buf[pos] = b'-';
    }
    &buf[pos..]
}

/// Phase 2: convert an `i64` directly into an inline SSO or `TAG_ROPE_ASCII`
/// string without heap/Arc/call overhead.
#[no_mangle]
pub extern "C" fn spid3r_str_from_i64(out: *mut ValueV2, val: i64) {
    if let Some(v) = ValueV2::from_int_decimal(val) {
        write_out(out, v);
        return;
    }
    let mut buf = [0u8; 24];
    let slice = format_i64_stack(val, &mut buf);
    // SAFETY: `format_i64_stack` emits only ASCII digits and `-`.
    let text = unsafe { std::str::from_utf8_unchecked(slice) };
    write_out(out, alloc_rope_from_str(text, true));
}

/// Phase 2: build `<literal><i64>` directly into SSO or an `AOT_ROPE` ring slot.
#[no_mangle]
pub extern "C" fn spid3r_str_lit_i64(
    out: *mut ValueV2,
    lit_ptr: *const u8,
    lit_len: usize,
    val: i64,
) {
    // SAFETY: `lit_ptr` points to a compiler-emitted static valid UTF-8 literal.
    let lit = if lit_len == 0 || lit_ptr.is_null() {
        &[][..]
    } else {
        // SAFETY: AOT runtime trampoline arguments and pointers satisfy the compiled calling-convention invariants.
        unsafe { std::slice::from_raw_parts(lit_ptr, lit_len) }
    };
    if lit_len <= 13 && (0..100).contains(&val) {
        let mut raw = [0u8; 16];
        let n = val as u8;
        if n < 10 {
            let total = lit_len + 1;
            raw[0] = (ValueV2::TAG_SSO_BASE as u8) + (total as u8);
            raw[1..1 + lit_len].copy_from_slice(lit);
            raw[1 + lit_len] = b'0' + n;
        } else {
            let total = lit_len + 2;
            raw[0] = (ValueV2::TAG_SSO_BASE as u8) + (total as u8);
            raw[1..1 + lit_len].copy_from_slice(lit);
            raw[1 + lit_len] = b'0' + (n / 10);
            raw[2 + lit_len] = b'0' + (n % 10);
        }
        write_out(
            out,
            ValueV2 {
                tag: u64::from_le_bytes([
                    raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                ]),
                payload: u64::from_le_bytes([
                    raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
                ]),
            },
        );
        return;
    }
    let mut num_buf = [0u8; 24];
    let digits = format_i64_stack(val, &mut num_buf);
    let total = lit.len() + digits.len();
    if total <= 15 {
        let mut combined = [0u8; 15];
        combined[..lit.len()].copy_from_slice(lit);
        combined[lit.len()..total].copy_from_slice(digits);
        write_out(out, ValueV2::from_sso_bytes(&combined[..total]));
        return;
    }
    // SAFETY: byte slice originates from a verified UTF-8 literal or ASCII decimal formatter buffer.
    let lit_str = unsafe { std::str::from_utf8_unchecked(lit) };
    let digits_str = unsafe { std::str::from_utf8_unchecked(digits) };
    let ascii = lit_str.is_ascii();
    if total > u32::MAX as usize {
        let mut s = String::with_capacity(total);
        s.push_str(lit_str);
        s.push_str(digits_str);
        write_out(out, alloc_heap_v2(Value::Str(s.into())));
        return;
    }
    let v = alloc_rope_into(total, ascii, |buf| {
        buf.push_str(lit_str);
        buf.push_str(digits_str);
    });
    write_out(out, v);
}

/// Phase 2: descriptor element passed by generated code to [`spid3r_str_build`].
/// `kind == 0`: static UTF-8 `(ptr, len)`;
/// `kind == 1`: raw `i64` value `(val, 0)`;
/// `kind == 2`: `*const ValueV2` handle `(ptr, 0)` (must be string);
/// `kind == 3`: `*const ValueV2` handle `(ptr, 0)` converted via `string(v)` inline.
#[repr(C)]
pub struct StrPart {
    pub kind: u64,
    pub a: u64,
    pub b: u64,
}

#[cold]
#[inline(never)]
fn str_build_slow_fallback(out: *mut ValueV2, parts: &[StrPart]) {
    if parts.is_empty() {
        write_out(out, ValueV2::from_sso_bytes(b""));
        return;
    }
    // Root `acc` (slot 0), `next` (slot 1), and every converted part (slots 2..)
    // in `ROOT_FRAMES` before allocating any ropes or invoking `spid3r_binop`
    // (which may allocate >8 ropes, invoke `__add__`/`__radd__`, or trigger GC).
    let n = parts.len() + 2;
    let mut rooted = vec![ValueV2::NULL; n];
    let base = rooted.as_mut_ptr();
    let _frame = FrameRootGuard::new(base, n);
    for (i, p) in parts.iter().enumerate() {
        // SAFETY: `2 + i < n` points to a dedicated rooted `ValueV2` slot in `rooted`.
        let slot = unsafe { base.add(2 + i) };
        match p.kind {
            0 => spid3r_value_str(slot, p.a as usize as *const u8, p.b as usize),
            1 => spid3r_str_from_i64(slot, p.a as i64),
            3 => {
                let v = read_v2(p.a as usize as *const ValueV2);
                if v.tag == ValueV2::TAG_INT {
                    spid3r_str_from_i64(slot, v.payload as i64);
                } else {
                    let s = match native_stringify_value(&v2_to_value(v)) {
                        NativeStringify::Str(s) => s,
                        NativeStringify::ThrownAlready => {
                            write_out(out, ValueV2::NULL);
                            drop(_frame);
                            drop(rooted);
                            return;
                        }
                        NativeStringify::Err(msg) => {
                            write_out(out, rt_throw_v2(&msg));
                            drop(_frame);
                            drop(rooted);
                            return;
                        }
                    };
                    write_out(slot, from_value_v2(Value::Str(s)));
                }
            }
            _ => {
                let v = read_v2(p.a as usize as *const ValueV2);
                // SAFETY: `slot` is an initialized element of `rooted`.
                unsafe {
                    *slot = v;
                }
            }
        }
    }
    // SAFETY: `n >= 3`, so slots `0`, `1`, and `2..n` are valid in `rooted`.
    unsafe {
        *base = *base.add(2);
    }
    let add_op = binop_code_add();
    for i in 1..parts.len() {
        // SAFETY: slots `0` (`acc`), `1` (`next`), and `2 + i` (`item`) are disjoint rooted slots in `rooted`.
        unsafe {
            spid3r_binop(
                base.add(1),
                base as *const ValueV2,
                base.add(2 + i) as *const ValueV2,
                add_op,
            );
            if spid3r_threw() != 0 {
                write_out(out, *base.add(1));
                drop(_frame);
                drop(rooted);
                return;
            }
            *base = *base.add(1);
        }
    }
    // SAFETY: slot `0` holds the final accumulated `ValueV2`.
    let final_val = unsafe { *base };
    write_out(out, final_val);
    drop(_frame);
    drop(rooted);
}

#[inline]
const fn binop_code_add() -> i64 {
    // Matches `BinOp::Add => 0` in `binop_from_u8`.
    0
}

/// Phase 2: concatenate N heterogeneous string/int parts directly into an SSO or
/// ring `AOT_ROPE` value, falling back to left-to-right `spid3r_binop` if any
/// `ValueV2` part is non-string (preserving `__radd__` and type-error semantics).
#[no_mangle]
pub extern "C" fn spid3r_str_build(out: *mut ValueV2, parts: *const StrPart, count: usize) {
    if count == 0 {
        write_out(out, ValueV2::from_sso_bytes(b""));
        return;
    }
    if parts.is_null() {
        abort("native runtime: null StrPart array");
    }
    // SAFETY: caller passes `count` initialized `StrPart` descriptors on stack.
    let slice = unsafe { std::slice::from_raw_parts(parts, count) };

    // Fast path: O(1) amortized in-place tail append when `slice[0]` is a
    // ValueV2 rope already sitting at the end of an active `AOT_ROPE` slot
    // (e.g. `s = s + "a"`, `s = s + tag(i)`, `s = s + string(i)` in loops).
    if count >= 2 && slice[0].kind == 2 {
        let v0 = read_v2(slice[0].a as usize as *const ValueV2);
        if v0.is_rope() {
            let lep = v0.rope_epoch();
            let l_len = v0.rope_len();
            let in_place = AOT_ROPE.with(|cell| {
                let mut rope = cell.borrow_mut();
                let slot_idx = rope
                    .slots
                    .iter()
                    .position(|s| s.epoch == lep && s.buf.len() == l_len)?;
                let orig_len = rope.slots[slot_idx].buf.len();
                let orig_ascii = rope.slots[slot_idx].ascii;
                let mut ok = true;
                for p in &slice[1..] {
                    match p.kind {
                        0 => {
                            let ptr = p.a as usize as *const u8;
                            let len = p.b as usize;
                            if len > 0 && !ptr.is_null() {
                                if rope.slots[slot_idx].buf.len().saturating_add(len)
                                    > u32::MAX as usize
                                {
                                    ok = false;
                                    break;
                                }
                                // SAFETY: compiler-emitted static valid UTF-8 literal.
                                let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
                                // SAFETY: compiler-emitted literals are valid UTF-8.
                                let s = unsafe { std::str::from_utf8_unchecked(bytes) };
                                let is_asc = s.is_ascii();
                                rope.slots[slot_idx].buf.push_str(s);
                                rope.slots[slot_idx].ascii &= is_asc;
                            }
                        }
                        1 => {
                            let mut nbuf = [0u8; 24];
                            let digits = format_i64_stack(p.a as i64, &mut nbuf);
                            if rope.slots[slot_idx].buf.len().saturating_add(digits.len())
                                > u32::MAX as usize
                            {
                                ok = false;
                                break;
                            }
                            // SAFETY: digits are pure ASCII.
                            let s = unsafe { std::str::from_utf8_unchecked(digits) };
                            rope.slots[slot_idx].buf.push_str(s);
                        }
                        3 => {
                            let v = read_v2(p.a as usize as *const ValueV2);
                            if v.tag == ValueV2::TAG_INT {
                                let mut nbuf = [0u8; 24];
                                let digits = format_i64_stack(v.payload as i64, &mut nbuf);
                                if rope.slots[slot_idx].buf.len().saturating_add(digits.len())
                                    > u32::MAX as usize
                                {
                                    ok = false;
                                    break;
                                }
                                // SAFETY: digits are pure ASCII.
                                let s = unsafe { std::str::from_utf8_unchecked(digits) };
                                rope.slots[slot_idx].buf.push_str(s);
                            } else if v.tag == ValueV2::TAG_BOOL {
                                let s = if v.payload != 0 { "true" } else { "false" };
                                rope.slots[slot_idx].buf.push_str(s);
                            } else if v.tag == ValueV2::TAG_NULL {
                                rope.slots[slot_idx].buf.push_str("null");
                            } else if matches!(
                                deref_heap(v),
                                Some(Value::CInstance(_) | Value::Map(_))
                            ) {
                                // `__str__` may allocate or throw; bail before mutating
                                // `AOT_ROPE` so the outer builder handles it outside RefCell borrow.
                                ok = false;
                                break;
                            } else {
                                let s = crate::value::display_value(&v2_to_value(v));
                                if rope.slots[slot_idx].buf.len().saturating_add(s.len())
                                    > u32::MAX as usize
                                {
                                    ok = false;
                                    break;
                                }
                                rope.slots[slot_idx].ascii &= s.is_ascii();
                                rope.slots[slot_idx].buf.push_str(&s);
                            }
                        }
                        _ => {
                            let v = read_v2(p.a as usize as *const ValueV2);
                            if v.is_sso() {
                                let mut sso_buf = [0u8; 16];
                                let rlen = v.write_sso_bytes(&mut sso_buf);
                                if rope.slots[slot_idx].buf.len().saturating_add(rlen)
                                    > u32::MAX as usize
                                {
                                    ok = false;
                                    break;
                                }
                                match std::str::from_utf8(&sso_buf[1..1 + rlen]) {
                                    Ok(s) => {
                                        let is_asc = s.is_ascii();
                                        rope.slots[slot_idx].buf.push_str(s);
                                        rope.slots[slot_idx].ascii &= is_asc;
                                    }
                                    Err(_) => {
                                        ok = false;
                                        break;
                                    }
                                }
                            } else if let Some(Value::Str(s)) = deref_heap(v) {
                                if rope.slots[slot_idx].buf.len().saturating_add(s.len())
                                    > u32::MAX as usize
                                {
                                    ok = false;
                                    break;
                                }
                                let is_asc = s.is_ascii();
                                rope.slots[slot_idx].buf.push_str(s.as_ref());
                                rope.slots[slot_idx].ascii &= is_asc;
                            } else if v.is_rope() {
                                let rep = v.rope_epoch();
                                let rlen = v.rope_len();
                                if rope.slots[slot_idx].buf.len().saturating_add(rlen)
                                    > u32::MAX as usize
                                {
                                    ok = false;
                                    break;
                                }
                                if rep == lep {
                                    let copied =
                                        rope.slots[slot_idx].buf.get(..rlen).map(|s| s.to_owned());
                                    if let Some(cs) = copied {
                                        let is_asc =
                                            v.tag == ValueV2::TAG_ROPE_ASCII || cs.is_ascii();
                                        rope.slots[slot_idx].buf.push_str(&cs);
                                        rope.slots[slot_idx].ascii &= is_asc;
                                    } else {
                                        ok = false;
                                        break;
                                    }
                                } else if let Some(j) =
                                    rope.slots.iter().position(|s| s.epoch == rep)
                                {
                                    let (src, dst) = if j < slot_idx {
                                        let (lo, hi) = rope.slots.split_at_mut(slot_idx);
                                        (&lo[j], &mut hi[0])
                                    } else {
                                        let (lo, hi) = rope.slots.split_at_mut(j);
                                        (&hi[0], &mut lo[slot_idx])
                                    };
                                    if let Some(rs) = src.buf.get(..rlen) {
                                        let is_asc =
                                            v.tag == ValueV2::TAG_ROPE_ASCII || rs.is_ascii();
                                        dst.buf.push_str(rs);
                                        dst.ascii &= is_asc;
                                    } else {
                                        ok = false;
                                        break;
                                    }
                                } else if let Some(arc) = rope.history.get(&rep).cloned() {
                                    if let Some(rs) = arc.get(..rlen) {
                                        let is_asc =
                                            v.tag == ValueV2::TAG_ROPE_ASCII || rs.is_ascii();
                                        rope.slots[slot_idx].buf.push_str(rs);
                                        rope.slots[slot_idx].ascii &= is_asc;
                                    } else {
                                        ok = false;
                                        break;
                                    }
                                } else {
                                    ok = false;
                                    break;
                                }
                            } else {
                                ok = false;
                                break;
                            }
                        }
                    }
                }
                if !ok {
                    rope.slots[slot_idx].buf.truncate(orig_len);
                    rope.slots[slot_idx].ascii = orig_ascii;
                    return None;
                }
                let new_len = rope.slots[slot_idx].buf.len() as u32;
                let ascii = rope.slots[slot_idx].ascii;
                Some(if ascii {
                    ValueV2::from_rope_ascii(lep, new_len)
                } else {
                    ValueV2::from_rope(lep, new_len)
                })
            });
            if let Some(res) = in_place {
                write_out(out, res);
                return;
            }
        }
    }

    if slice.iter().any(|p| {
        p.kind != 0
            && p.kind != 1
            && p.kind != 3
            && !is_str_v2(read_v2(p.a as usize as *const ValueV2))
    }) {
        str_build_slow_fallback(out, slice);
        return;
    }

    let mut est_len: usize = 0;
    for p in slice {
        match p.kind {
            0 => est_len = est_len.saturating_add(p.b as usize),
            1 => est_len = est_len.saturating_add(20),
            3 => {
                let v = read_v2(p.a as usize as *const ValueV2);
                if v.is_sso() {
                    est_len = est_len.saturating_add(v.sso_len());
                } else if v.is_rope() {
                    est_len = est_len.saturating_add(v.rope_len());
                } else if let Some(Value::Str(s)) = deref_heap(v) {
                    est_len = est_len.saturating_add(s.len());
                } else {
                    est_len = est_len.saturating_add(16);
                }
            }
            _ => {
                let v = read_v2(p.a as usize as *const ValueV2);
                if v.is_sso() {
                    est_len = est_len.saturating_add(v.sso_len());
                } else if v.is_rope() {
                    est_len = est_len.saturating_add(v.rope_len());
                } else if let Some(Value::Str(s)) = deref_heap(v) {
                    est_len = est_len.saturating_add(s.len());
                }
            }
        }
    }

    let mut stack_buf = [0u8; 256];
    let mut stack_len = 0usize;
    let mut overflow: Option<String> = if est_len > stack_buf.len() {
        Some(String::with_capacity(est_len))
    } else {
        None
    };
    let mut all_ascii = true;

    for p in slice {
        match p.kind {
            0 => {
                let ptr = p.a as usize as *const u8;
                let len = p.b as usize;
                let bytes = if len == 0 || ptr.is_null() {
                    &[][..]
                } else {
                    // SAFETY: compiler-emitted static valid UTF-8 literal.
                    unsafe { std::slice::from_raw_parts(ptr, len) }
                };
                // SAFETY: compiler-emitted literals are valid UTF-8.
                let s = unsafe { std::str::from_utf8_unchecked(bytes) };
                all_ascii &= s.is_ascii();
                if let Some(ref mut ob) = overflow {
                    ob.push_str(s);
                } else if stack_len + bytes.len() <= stack_buf.len() {
                    stack_buf[stack_len..stack_len + bytes.len()].copy_from_slice(bytes);
                    stack_len += bytes.len();
                } else {
                    let mut ob = String::with_capacity(stack_len + bytes.len() + 64);
                    // SAFETY: accumulated prefix consists solely of valid UTF-8 parts.
                    ob.push_str(unsafe { std::str::from_utf8_unchecked(&stack_buf[..stack_len]) });
                    ob.push_str(s);
                    overflow = Some(ob);
                }
            }
            1 => {
                let mut nbuf = [0u8; 24];
                let digits = format_i64_stack(p.a as i64, &mut nbuf);
                if let Some(ref mut ob) = overflow {
                    // SAFETY: digits are pure ASCII.
                    ob.push_str(unsafe { std::str::from_utf8_unchecked(digits) });
                } else if stack_len + digits.len() <= stack_buf.len() {
                    stack_buf[stack_len..stack_len + digits.len()].copy_from_slice(digits);
                    stack_len += digits.len();
                } else {
                    let mut ob = String::with_capacity(stack_len + digits.len() + 64);
                    // SAFETY: byte slice originates from a verified UTF-8 literal or ASCII decimal formatter buffer.
                    ob.push_str(unsafe { std::str::from_utf8_unchecked(&stack_buf[..stack_len]) });
                    ob.push_str(unsafe { std::str::from_utf8_unchecked(digits) });
                    overflow = Some(ob);
                }
            }
            3 => {
                let v = read_v2(p.a as usize as *const ValueV2);
                let mut push_s = |s: &str, is_asc: bool| {
                    all_ascii &= is_asc;
                    let bytes = s.as_bytes();
                    if let Some(ref mut ob) = overflow {
                        ob.push_str(s);
                    } else if stack_len + bytes.len() <= stack_buf.len() {
                        stack_buf[stack_len..stack_len + bytes.len()].copy_from_slice(bytes);
                        stack_len += bytes.len();
                    } else {
                        let mut ob = String::with_capacity(stack_len + bytes.len() + 64);
                        // SAFETY: accumulated prefix consists solely of valid UTF-8 parts.
                        ob.push_str(unsafe {
                            std::str::from_utf8_unchecked(&stack_buf[..stack_len])
                        });
                        ob.push_str(s);
                        overflow = Some(ob);
                    }
                };
                if v.tag == ValueV2::TAG_INT {
                    let mut nbuf = [0u8; 24];
                    let digits = format_i64_stack(v.payload as i64, &mut nbuf);
                    // SAFETY: digits are pure ASCII.
                    push_s(unsafe { std::str::from_utf8_unchecked(digits) }, true);
                } else if v.tag == ValueV2::TAG_BOOL {
                    push_s(if v.payload != 0 { "true" } else { "false" }, true);
                } else if v.tag == ValueV2::TAG_NULL {
                    push_s("null", true);
                } else if with_str_v2(v, |s| {
                    push_s(s, v.tag == ValueV2::TAG_ROPE_ASCII || s.is_ascii());
                })
                .is_none()
                {
                    let s = match native_stringify_value(&v2_to_value(v)) {
                        NativeStringify::Str(s) => s,
                        NativeStringify::ThrownAlready => {
                            write_out(out, ValueV2::NULL);
                            return;
                        }
                        NativeStringify::Err(msg) => {
                            write_out(out, rt_throw_v2(&msg));
                            return;
                        }
                    };
                    push_s(s.as_ref(), s.is_ascii());
                }
            }
            _ => {
                let v = read_v2(p.a as usize as *const ValueV2);
                let ok = with_str_v2(v, |s| {
                    all_ascii &= v.tag == ValueV2::TAG_ROPE_ASCII || s.is_ascii();
                    let bytes = s.as_bytes();
                    if let Some(ref mut ob) = overflow {
                        ob.push_str(s);
                    } else if stack_len + bytes.len() <= stack_buf.len() {
                        stack_buf[stack_len..stack_len + bytes.len()].copy_from_slice(bytes);
                        stack_len += bytes.len();
                    } else {
                        let mut ob = String::with_capacity(stack_len + bytes.len() + 64);
                        // SAFETY: byte slice originates from a verified UTF-8 literal or ASCII decimal formatter buffer.
                        ob.push_str(unsafe {
                            std::str::from_utf8_unchecked(&stack_buf[..stack_len])
                        });
                        ob.push_str(s);
                        overflow = Some(ob);
                    }
                });
                if ok.is_none() {
                    str_build_slow_fallback(out, slice);
                    return;
                }
            }
        }
    }

    if let Some(ob) = overflow {
        write_out(out, alloc_rope_from_str(&ob, all_ascii));
    } else {
        // SAFETY: every appended chunk was valid UTF-8.
        let s = unsafe { std::str::from_utf8_unchecked(&stack_buf[..stack_len]) };
        write_out(out, alloc_rope_from_str(s, all_ascii));
    }
}

#[cold]
#[inline(never)]
fn map_get_str_slow(out: *mut ValueV2, ov: ValueV2, key: &str) -> i8 {
    let idx_val = Value::Str(crate::value::ThinArcStr::from(key));
    match collections::index_get(&v2_to_value(ov), &idx_val) {
        Ok(v) => {
            write_out(out, from_value_v2(v));
            0
        }
        Err(msg) => {
            rt_throw_v2(&msg);
            1
        }
    }
}

#[cold]
#[inline(never)]
fn map_get_str_h_slow(out: *mut ValueV2, ov: ValueV2, key_ptr: *const u8, key_len: usize) -> i8 {
    let key = if key_len == 0 {
        ""
    } else {
        // SAFETY: `key_ptr` points to a compiler-emitted static valid UTF-8
        // string literal of `key_len` bytes (non-null when `key_len > 0`).
        unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(key_ptr, key_len)) }
    };
    map_get_str_slow(out, ov, key)
}

#[inline]
fn map_get_str_inner(
    out: *mut ValueV2,
    obj: *const ValueV2,
    key_ptr: *const u8,
    key_len: usize,
) -> i8 {
    let ov = read_v2(obj);
    // SAFETY: `key_ptr` points to a compiler-emitted static valid UTF-8 string
    // literal of `key_len` bytes (non-null when `key_len > 0`).
    let key = if key_len == 0 {
        ""
    } else {
        // SAFETY: byte slice originates from a verified UTF-8 literal or ASCII decimal formatter buffer.
        unsafe { std::str::from_utf8_unchecked(std::slice::from_raw_parts(key_ptr, key_len)) }
    };
    if let Some(Value::Map(m)) = deref_heap(ov) {
        let h = collections::fx_hash_str(key);
        return crate::value::with_ref(m, |guard| match guard.get_str_with_hash(key, h) {
            Some(v) => {
                write_out(out, value_ref_to_v2(v));
                0
            }
            None => throw_missing_key_str(key),
        });
    }
    map_get_str_slow(out, ov, key)
}

#[no_mangle]
pub extern "C" fn spid3r_map_get_str(
    out: *mut ValueV2,
    obj: *const ValueV2,
    key_ptr: *const u8,
    key_len: usize,
) {
    let _ = map_get_str_inner(out, obj, key_ptr, key_len);
}

#[cold]
#[inline(never)]
fn map_get_str_h_locked(
    out: *mut ValueV2,
    m: &crate::value::Ref<crate::value::collections::MapData>,
    key_bytes: &[u8],
    hash: u64,
) -> i8 {
    crate::value::with_ref(m, |guard| {
        match guard.get_str_bytes_with_hash(key_bytes, hash) {
            Some(v) => {
                write_out(out, value_ref_to_v2(v));
                0
            }
            None => throw_missing_key_bytes(key_bytes),
        }
    })
}

#[no_mangle]
pub extern "C" fn spid3r_map_get_str_h(
    out: *mut ValueV2,
    obj: *const ValueV2,
    key_ptr: *const u8,
    key_len: usize,
    hash: u64,
) -> i8 {
    let ov = read_v2(obj);
    if let Some(Value::Map(m)) = deref_heap(ov) {
        let key_bytes = if key_len == 0 {
            &[][..]
        } else {
            // SAFETY: `key_ptr` points to a compiler-emitted static valid UTF-8
            // string literal of `key_len` bytes (non-null when `key_len > 0`).
            unsafe { std::slice::from_raw_parts(key_ptr, key_len) }
        };
        if let Some(guard) = m.try_borrow_single_thread() {
            return match guard.get_str_bytes_with_hash(key_bytes, hash) {
                Some(v) => {
                    write_out(out, value_ref_to_v2(v));
                    0
                }
                None => throw_missing_key_bytes(key_bytes),
            };
        }
        return map_get_str_h_locked(out, m, key_bytes, hash);
    }
    map_get_str_h_slow(out, ov, key_ptr, key_len)
}

#[no_mangle]
pub extern "C" fn spid3r_index_set(obj: *const ValueV2, idx: *const ValueV2, v: *const ValueV2) {
    let ov = read_v2(obj);
    let iv = read_v2(idx);
    let vv = read_v2(v);
    if let Some(object) = deref_heap(ov) {
        if iv.tag == ValueV2::TAG_INT {
            let i = iv.payload as i64;
            match object {
                Value::Vector(vec_ref)
                    if vv.tag == ValueV2::TAG_FLOAT || vv.tag == ValueV2::TAG_INT =>
                {
                    let n = if vv.tag == ValueV2::TAG_FLOAT {
                        f64::from_bits(vv.payload)
                    } else {
                        (vv.payload as i64) as f64
                    };
                    let mut guard = vec_ref.lock().unwrap();
                    let len = guard.data.len();
                    let resolved = if i >= 0 {
                        let u = i as usize;
                        if u < len {
                            Some(u)
                        } else {
                            None
                        }
                    } else {
                        let neg = i.unsigned_abs() as usize;
                        if neg > 0 && neg <= len {
                            Some(len - neg)
                        } else {
                            None
                        }
                    };
                    if let Some(u) = resolved {
                        guard.data[u] = n;
                        return;
                    }
                }
                Value::Matrix(m)
                    if i >= 0 && (vv.tag == ValueV2::TAG_FLOAT || vv.tag == ValueV2::TAG_INT) =>
                {
                    let n = if vv.tag == ValueV2::TAG_FLOAT {
                        f64::from_bits(vv.payload)
                    } else {
                        (vv.payload as i64) as f64
                    };
                    let mut guard = m.lock().unwrap();
                    if let Some(slot) = guard.data.get_mut(i as usize) {
                        *slot = n;
                        return;
                    }
                }
                Value::List(d) | Value::VecDyn(d)
                    if matches!(
                        vv.tag,
                        ValueV2::TAG_NULL
                            | ValueV2::TAG_BOOL
                            | ValueV2::TAG_INT
                            | ValueV2::TAG_FLOAT
                    ) =>
                {
                    let scalar = match vv.tag {
                        ValueV2::TAG_NULL => Value::Null,
                        ValueV2::TAG_BOOL => Value::Bool(vv.payload != 0),
                        ValueV2::TAG_INT => Value::Int(vv.payload as i64),
                        _ => Value::Float(f64::from_bits(vv.payload)),
                    };
                    let mut guard = d.lock().unwrap();
                    let len = guard.len();
                    let resolved = if i >= 0 {
                        let u = i as usize;
                        if u < len {
                            Some(u)
                        } else {
                            None
                        }
                    } else {
                        let neg = i.unsigned_abs() as usize;
                        if neg > 0 && neg <= len {
                            Some(len - neg)
                        } else {
                            None
                        }
                    };
                    if let Some(u) = resolved {
                        guard.set_item(u, scalar);
                        return;
                    }
                }
                _ => {}
            }
        }
    }
    let val = to_owned_v2(v);
    let idx_val = v2_to_value(iv);
    let res = if let Some(object) = deref_heap(ov) {
        if matches!(object, Value::CInstance(_)) {
            let obj_val = object.clone();
            if let Some(over) = native_try_ternary_operator(&obj_val, &idx_val, &val, "__setitem__")
            {
                over.map(|_| ())
            } else {
                collections::index_set(&obj_val, &idx_val, val)
            }
        } else {
            collections::index_set(object, &idx_val, val)
        }
    } else {
        collections::index_set(&v2_to_value(ov), &idx_val, val)
    };
    if let Err(msg) = res {
        rt_throw_v2(&msg);
    }
}

#[no_mangle]
pub extern "C" fn spid3r_field_get(out: *mut ValueV2, obj: *const ValueV2, name: *const c_char) {
    let ov = read_v2(obj);
    let name = cstr_ref(name);
    let v = if let Some(object) = deref_heap(ov) {
        match object {
            Value::CInstance(inst) => {
                if let Some(g) = inst.try_borrow_single_thread() {
                    match g
                        .class
                        .slot_index
                        .get(name.as_ref())
                        .copied()
                        .and_then(|i| g.slots.get(i))
                    {
                        Some(v) => value_ref_to_v2(v),
                        None => rt_throw_v2(&format!(
                            "instance of {} has no field '{}'",
                            g.class.name, name
                        )),
                    }
                } else {
                    let g = inst.lock().unwrap();
                    match g
                        .class
                        .slot_index
                        .get(name.as_ref())
                        .copied()
                        .and_then(|i| g.slots.get(i))
                    {
                        Some(v) => value_ref_to_v2(v),
                        None => rt_throw_v2(&format!(
                            "instance of {} has no field '{}'",
                            g.class.name, name
                        )),
                    }
                }
            }
            Value::VInstance(inst) => {
                let inst = inst.lock().unwrap();
                match inst
                    .class
                    .slot_index
                    .get(name.as_ref())
                    .copied()
                    .and_then(|i| inst.slots.get(i))
                {
                    Some(v) => value_ref_to_v2(v),
                    None => rt_throw_v2(&format!(
                        "instance of {} has no field '{}'",
                        inst.class.name, name
                    )),
                }
            }
            Value::Map(m) => {
                if let Some(g) = m.try_borrow_single_thread() {
                    match g.get_str(name.as_ref()) {
                        Some(v) => value_ref_to_v2(v),
                        None => rt_throw_v2(&collections::missing_map_key_str(name.as_ref())),
                    }
                } else {
                    let guard = crate::value::lock_ref(m);
                    match guard.get_str(name.as_ref()) {
                        Some(v) => value_ref_to_v2(v),
                        None => rt_throw_v2(&collections::missing_map_key_str(name.as_ref())),
                    }
                }
            }
            other => rt_throw_v2(&crate::value::no_field_error(other, name.as_ref())),
        }
    } else {
        let owned = v2_to_value(ov);
        rt_throw_v2(&crate::value::no_field_error(&owned, name.as_ref()))
    };
    write_out(out, v);
}

/// 3-word inline cache descriptor for known-class field slot reads/writes (`AOT-1`).
/// Passing `&mut FieldSlotIc` keeps `spid3r_field_ic_get`/`spid3r_field_ic_set` within
/// 3 integer register args on Windows x64 and eliminates per-site lazy-init branches in IR.
#[repr(C)]
pub struct FieldSlotIc {
    pub cid_ptr: *const u64,
    pub slot: i64,
    pub name: *const c_char,
}

#[cold]
#[inline(never)]
fn field_ic_get_slow(out: *mut ValueV2, obj: *const ValueV2, ic: *mut FieldSlotIc) -> i8 {
    // SAFETY: `ic` is a compiler-emitted static `FieldSlotIc` with valid `cid_ptr` and NUL-terminated `name`.
    let (cid, slot, name) = unsafe {
        let ic_ref = &mut *ic;
        let cid = if ic_ref.cid_ptr.is_null() {
            0
        } else {
            *ic_ref.cid_ptr
        };
        if ic_ref.slot == -2 && cid != 0 {
            ic_ref.slot = spid3r_class_field_slot_of(cid, ic_ref.name);
        }
        (cid, ic_ref.slot, ic_ref.name)
    };
    if slot >= 0 && cid != 0 {
        if let Some(Value::CInstance(inst)) = deref_heap(read_v2(obj)) {
            let g = inst.lock().unwrap();
            if g.class_id == cid {
                if let Some(v) = g.slots.get(slot as usize) {
                    write_out(out, value_ref_to_v2(v));
                    return 0;
                }
            }
        }
    }
    spid3r_field_get(out, obj, name);
    spid3r_threw() as i8
}

/// 3-register shrink-wrapped inline-cached slot field read (`AOT-1`).
#[no_mangle]
pub extern "C" fn spid3r_field_ic_get(
    out: *mut ValueV2,
    obj: *const ValueV2,
    ic: *mut FieldSlotIc,
) -> i8 {
    // SAFETY: `ic` is a compiler-emitted static `FieldSlotIc`.
    let slot = unsafe { (*ic).slot };
    if slot >= 0 {
        if let Some(Value::CInstance(inst)) = deref_heap(read_v2(obj)) {
            if let Some(g) = inst.try_borrow_single_thread() {
                // SAFETY: `cid_ptr` points to the compiler-emitted static class-id global.
                let cid = unsafe { *(*ic).cid_ptr };
                if g.class_id == cid {
                    if let Some(v) = g.slots.get(slot as usize) {
                        write_out(out, value_ref_to_v2(v));
                        return 0;
                    }
                }
            }
        }
    }
    field_ic_get_slow(out, obj, ic)
}

#[cold]
#[inline(never)]
fn field_ic_set_slow(obj: *const ValueV2, ic: *mut FieldSlotIc, v: *const ValueV2) -> i8 {
    // SAFETY: `ic` is a compiler-emitted static `FieldSlotIc` with valid `cid_ptr` and NUL-terminated `name`.
    let (cid, slot, name) = unsafe {
        let ic_ref = &mut *ic;
        let cid = if ic_ref.cid_ptr.is_null() {
            0
        } else {
            *ic_ref.cid_ptr
        };
        if ic_ref.slot == -2 && cid != 0 {
            ic_ref.slot = spid3r_class_field_slot_of(cid, ic_ref.name);
        }
        (cid, ic_ref.slot, ic_ref.name)
    };
    if slot >= 0 && cid != 0 {
        if let Some(Value::CInstance(inst)) = deref_heap(read_v2(obj)) {
            let val = to_owned_v2(v);
            let mut handled = false;
            inst.with_mut(|g| {
                if g.class_id == cid {
                    if let Some(cell) = g.slots.get_mut(slot as usize) {
                        *cell = val;
                        handled = true;
                    }
                }
            });
            if handled {
                return 0;
            }
        }
    }
    spid3r_field_set(obj, name, v);
    spid3r_threw() as i8
}

/// 3-register shrink-wrapped inline-cached slot field write (`AOT-1`).
#[no_mangle]
pub extern "C" fn spid3r_field_ic_set(
    obj: *const ValueV2,
    ic: *mut FieldSlotIc,
    v: *const ValueV2,
) -> i8 {
    // SAFETY: `ic` is a compiler-emitted static `FieldSlotIc`.
    let slot = unsafe { (*ic).slot };
    if slot >= 0 {
        if let Some(Value::CInstance(inst)) = deref_heap(read_v2(obj)) {
            let nv = read_v2(v);
            let sv = match nv.tag {
                ValueV2::TAG_INT => Some(Value::Int(nv.payload as i64)),
                ValueV2::TAG_FLOAT => Some(Value::Float(f64::from_bits(nv.payload))),
                ValueV2::TAG_BOOL => Some(Value::Bool(nv.payload != 0)),
                ValueV2::TAG_NULL => Some(Value::Null),
                _ => None,
            };
            if let Some(sv) = sv {
                // SAFETY: `cid_ptr` points to the compiler-emitted static class-id global.
                let cid = unsafe { *(*ic).cid_ptr };
                let ok = inst.try_with_mut_nonreentrant_single_thread(|g| {
                    if g.class_id == cid {
                        if let Some(cell) = g.slots.get_mut(slot as usize) {
                            if matches!(
                                cell,
                                Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::Null
                            ) {
                                *cell = sv;
                                return true;
                            }
                        }
                    }
                    false
                });
                if ok == Some(true) {
                    return 0;
                }
            }
        }
    }
    field_ic_set_slow(obj, ic, v)
}

#[cold]
#[inline(never)]
fn field_ic_binop_slow(
    out: *mut ValueV2,
    obj: *const ValueV2,
    ic: *mut FieldSlotIc,
    rhs: *const ValueV2,
    op_code: i64,
) -> i8 {
    let mut rooted = [ValueV2::NULL; 2];
    let base = rooted.as_mut_ptr();
    let _frame = FrameRootGuard::new(base, 2);
    if spid3r_field_ic_get(base, obj, ic) != 0 {
        write_out(out, ValueV2::NULL);
        return 1;
    }
    // SAFETY: `base` and `base.add(1)` are valid rooted slots in `rooted`.
    unsafe {
        spid3r_binop(base.add(1), base as *const ValueV2, rhs, op_code);
    }
    if spid3r_threw() != 0 {
        write_out(out, ValueV2::NULL);
        return 1;
    }
    // SAFETY: `base.add(1)` holds the rooted result of `spid3r_binop`.
    let res_ptr = unsafe { base.add(1) as *const ValueV2 };
    if spid3r_field_ic_set(obj, ic, res_ptr) != 0 {
        write_out(out, ValueV2::NULL);
        return 1;
    }
    write_out(out, read_v2(res_ptr));
    0
}

/// Single-lookup compound integer update (`obj.f += rhs`, `obj.f = obj.f + rhs`)
/// on known-class compiled instances (`AOT-1`). Preserves checked `i64` overflow
/// and falls back to exact `get + binop + set` semantics for non-ints/overloads.
#[no_mangle]
pub extern "C" fn spid3r_field_ic_binop(
    out: *mut ValueV2,
    obj: *const ValueV2,
    ic: *mut FieldSlotIc,
    rhs: *const ValueV2,
    op_code: i64,
) -> i8 {
    // SAFETY: `ic` is a compiler-emitted static `FieldSlotIc`.
    let slot = unsafe { (*ic).slot };
    if slot >= 0 {
        let rv = read_v2(rhs);
        if rv.tag == ValueV2::TAG_INT {
            if let Some(Value::CInstance(inst)) = deref_heap(read_v2(obj)) {
                // SAFETY: `cid_ptr` points to the compiler-emitted static class-id global.
                let cid = unsafe { *(*ic).cid_ptr };
                let r = rv.payload as i64;
                let res = inst.try_with_mut_nonreentrant_single_thread(|g| {
                    if g.class_id == cid {
                        if let Some(Value::Int(cur)) = g.slots.get_mut(slot as usize) {
                            let next = match op_code {
                                0 => cur.checked_add(r),
                                1 => cur.checked_sub(r),
                                2 => cur.checked_mul(r),
                                _ => None,
                            };
                            if let Some(n) = next {
                                *cur = n;
                                return Some(n);
                            }
                        }
                    }
                    None
                });
                if let Some(Some(n)) = res {
                    if !out.is_null() {
                        write_out(out, ValueV2::from_int(n));
                    }
                    return 0;
                }
            }
        }
    }
    if out.is_null() {
        let mut tmp = ValueV2 {
            tag: ValueV2::TAG_NULL,
            payload: 0,
        };
        field_ic_binop_slow(&mut tmp, obj, ic, rhs, op_code)
    } else {
        field_ic_binop_slow(out, obj, ic, rhs, op_code)
    }
}

/// Direct slot-indexed field read for compiled instances (`AOT-1`).
/// Returns `0` on success, `1` if an exception was thrown (avoiding a separate
/// `spid3r_threw()` FFI call on the hot path).
#[no_mangle]
pub extern "C" fn spid3r_field_get_slot(
    out: *mut ValueV2,
    obj: *const ValueV2,
    expected_class_id: u64,
    slot: i64,
    name: *const c_char,
) -> i8 {
    if slot >= 0 && expected_class_id != 0 {
        if let Some(Value::CInstance(inst)) = deref_heap(read_v2(obj)) {
            if let Some(g) = inst.try_borrow_single_thread() {
                if g.class.class_id == expected_class_id {
                    if let Some(v) = g.slots.get(slot as usize) {
                        write_out(out, value_ref_to_v2(v));
                        return 0;
                    }
                }
            } else {
                let hit = crate::value::with_ref(inst, |g| {
                    if g.class.class_id == expected_class_id {
                        g.slots.get(slot as usize).map(value_ref_to_v2)
                    } else {
                        None
                    }
                });
                if let Some(v) = hit {
                    write_out(out, v);
                    return 0;
                }
            }
        }
    }
    spid3r_field_get(out, obj, name);
    spid3r_threw() as i8
}

#[no_mangle]
pub extern "C" fn spid3r_field_set(obj: *const ValueV2, name: *const c_char, v: *const ValueV2) {
    let ov = read_v2(obj);
    let name = cstr_ref(name);
    let val = to_owned_v2(v);
    if let Some(Value::CInstance(inst)) = deref_heap(ov) {
        inst.with_mut(|g| {
            if let Some(&slot) = g.class.slot_index.get(name.as_ref()) {
                if let Some(cell) = g.slots.get_mut(slot) {
                    *cell = val;
                    return;
                }
            }
            rt_throw_v2(&format!(
                "instance of {} has no field '{}'",
                g.class.name, name
            ));
        });
        return;
    }
    let owned = v2_to_value(ov);
    rt_throw_v2(&crate::value::no_field_error(&owned, name.as_ref()));
}

/// Direct slot-indexed field write for compiled instances (`AOT-1`).
/// Returns `0` on success, `1` if an exception was thrown.
#[no_mangle]
pub extern "C" fn spid3r_field_set_slot(
    obj: *const ValueV2,
    expected_class_id: u64,
    slot: i64,
    name: *const c_char,
    v: *const ValueV2,
) -> i8 {
    if slot >= 0 && expected_class_id != 0 {
        if let Some(Value::CInstance(inst)) = deref_heap(read_v2(obj)) {
            let nv = read_v2(v);
            let scalar_val = match nv.tag {
                ValueV2::TAG_INT => Some(Value::Int(nv.payload as i64)),
                ValueV2::TAG_FLOAT => Some(Value::Float(f64::from_bits(nv.payload))),
                ValueV2::TAG_BOOL => Some(Value::Bool(nv.payload != 0)),
                ValueV2::TAG_NULL => Some(Value::Null),
                _ => None,
            };
            if let Some(sv) = scalar_val {
                let fast_done = inst.try_with_mut_nonreentrant_single_thread(|g| {
                    if g.class.class_id == expected_class_id {
                        if let Some(cell) = g.slots.get_mut(slot as usize) {
                            if matches!(
                                cell,
                                Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::Null
                            ) {
                                *cell = sv;
                                return true;
                            }
                        }
                    }
                    false
                });
                if fast_done == Some(true) {
                    return 0;
                }
            }
            let val = v2_to_value(nv);
            let mut handled = false;
            crate::value::with_mut_exclusive(inst, |g| {
                if g.class.class_id == expected_class_id {
                    if let Some(cell) = g.slots.get_mut(slot as usize) {
                        *cell = val;
                        handled = true;
                    }
                }
            });
            if handled {
                return 0;
            }
        }
    }
    spid3r_field_set(obj, name, v);
    spid3r_threw() as i8
}

/// Pre-hashed dot-field read (`AOT-5`): hits `Value::Map` with compile-time
/// `fx_hash_str(name)` and zero lock/hashing, falling back to `spid3r_field_get`
/// for instances or errors.
#[no_mangle]
pub extern "C" fn spid3r_field_get_h(
    out: *mut ValueV2,
    obj: *const ValueV2,
    key_ptr: *const u8,
    key_len: usize,
    hash: u64,
) {
    let ov = read_v2(obj);
    if let Some(Value::Map(m)) = deref_heap(ov) {
        let key_bytes = if key_len == 0 {
            &[][..]
        } else {
            // SAFETY: `key_ptr` is a compiler-emitted NUL-terminated static UTF-8 literal of `key_len` bytes.
            unsafe { std::slice::from_raw_parts(key_ptr, key_len) }
        };
        if let Some(guard) = m.try_borrow_single_thread() {
            match guard.get_str_bytes_with_hash(key_bytes, hash) {
                Some(v) => write_out(out, value_ref_to_v2(v)),
                None => {
                    let _ = throw_missing_key_bytes(key_bytes);
                    write_out(out, ValueV2::NULL);
                }
            }
            return;
        }
        let v = crate::value::with_ref(m, |guard| {
            match guard.get_str_bytes_with_hash(key_bytes, hash) {
                Some(v) => value_ref_to_v2(v),
                None => {
                    let _ = throw_missing_key_bytes(key_bytes);
                    ValueV2::NULL
                }
            }
        });
        write_out(out, v);
        return;
    }
    spid3r_field_get(out, obj, key_ptr as *const c_char);
}

/// Direct `.pop()` trampoline for boxed lists (`AOT-6`), falling back to
/// `spid3r_method` for stacks/queues/deques/classes.
#[no_mangle]
pub extern "C" fn spid3r_list_pop(out: *mut ValueV2, obj: *const ValueV2) {
    let ov = read_v2(obj);
    if let Some(Value::List(d) | Value::VecDyn(d)) = deref_heap(ov) {
        let popped = d.with_mut(|v| v.pop_item());
        match popped {
            Some(v) => write_out(out, from_value_v2(v)),
            None => write_out(out, rt_throw_v2("pop on an empty list")),
        }
        return;
    }
    spid3r_method(out, obj, c"pop".as_ptr(), 0, std::ptr::null());
}

/// COMP-02 escape-analysis fast path for `m.set(k, v)` on a statically proven
/// function-local, non-escaping map or list. Mutates via `with_mut_exclusive`
/// (zero `Mutex::lock()` even in multithreaded servers) and skips `gc::track`
/// unless `runtime.memory_limit_mb` is armed (keeping `weak_count == 0`).
#[no_mangle]
pub extern "C" fn spid3r_map_set_local(
    out: *mut ValueV2,
    obj: *const ValueV2,
    key: *const ValueV2,
    val: *const ValueV2,
) {
    let ov = read_v2(obj);
    if let Some(Value::Map(m)) = deref_heap(ov) {
        let kv = read_v2(key);
        let mut owned_v_opt = Some(to_owned_v2(val));
        let cap_mb = crate::budget::active_mem_cap_mb();
        let mut need_track = false;
        let res = if kv.tag == ValueV2::TAG_INT {
            let k_int = kv.payload as i64;
            let owned_v = owned_v_opt.take().unwrap();
            crate::value::with_mut_exclusive(m, |g| {
                if g.namespace || g.enum_variant {
                    if let Some(e) =
                        g.mutation_error(Some(&crate::value::MapKey::Int(k_int)), "assign")
                    {
                        return Err(e);
                    }
                }
                let r = g.try_set_int(k_int, owned_v);
                if r.is_ok() && cap_mb > 0 && !g.gc_tracked && g.len() >= 256 {
                    g.gc_tracked = true;
                    need_track = true;
                }
                r
            })
        } else if let Some(r_str) = with_str_v2(kv, |s| {
            let owned_v = owned_v_opt.take().unwrap();
            crate::value::with_mut_exclusive(m, |g| {
                if g.namespace || g.enum_variant {
                    if let Some(e) =
                        g.mutation_error(Some(&crate::value::MapKey::Str(s.into())), "assign")
                    {
                        return Err(e);
                    }
                }
                let r = g.try_set_str_fast(s, owned_v);
                if r.is_ok() && cap_mb > 0 && !g.gc_tracked && g.len() >= 256 {
                    g.gc_tracked = true;
                    need_track = true;
                }
                r
            })
        }) {
            r_str
        } else {
            let mk_res = if kv.tag == ValueV2::TAG_BOOL {
                Ok(crate::value::MapKey::Bool(kv.payload != 0))
            } else {
                let owned_k = v2_to_value(kv);
                crate::value::as_map_key(&owned_k)
            };
            match mk_res {
                Ok(k) => {
                    let owned_v = owned_v_opt.take().unwrap();
                    crate::value::with_mut_exclusive(m, |g| {
                        if let Some(e) = g.mutation_error(Some(&k), "assign") {
                            return Err(e);
                        }
                        let r = g.try_set_key(k, owned_v);
                        if r.is_ok() && cap_mb > 0 && !g.gc_tracked && g.len() >= 256 {
                            g.gc_tracked = true;
                            need_track = true;
                        }
                        r
                    })
                }
                Err(e) => Err(e),
            }
        };
        if need_track {
            crate::value::gc::track(m.clone());
        }
        match res {
            Ok(()) => {
                if let Some(msg) = check_aot_mem_cap() {
                    write_out(out, rt_throw_v2(&msg));
                } else {
                    write_out(out, ValueV2::NULL);
                }
            }
            Err(msg) => write_out(out, rt_throw_v2(&msg)),
        }
        return;
    }
    spid3r_map_set(out, obj, key, val);
}

/// Direct `m.set(k, v)` trampoline for maps (`AOT-7`), avoiding `Vec<Value>`
/// boxing and generic `spid3r_method` dispatch.
#[no_mangle]
pub extern "C" fn spid3r_map_set(
    out: *mut ValueV2,
    obj: *const ValueV2,
    key: *const ValueV2,
    val: *const ValueV2,
) {
    let ov = read_v2(obj);
    if let Some(Value::List(l) | Value::VecDyn(l)) = deref_heap(ov) {
        let kv = read_v2(key);
        if kv.tag == ValueV2::TAG_INT {
            let idx = kv.payload as i64;
            if idx < 0 {
                write_out(
                    out,
                    rt_throw_v2(&format!(
                        "list.set expects a non-negative integer, got {}",
                        idx
                    )),
                );
                return;
            }
            let owned_v = to_owned_v2(val);
            let non_scalar = !collections::seq::is_non_recursive_scalar(&owned_v);
            if non_scalar {
                collections::seq::track_if_untracked(&owned_v);
            }
            let mut need_track = false;
            let res = l.with_mut(|g| {
                let u = idx as usize;
                if u < g.len() {
                    if non_scalar && !g.gc_tracked {
                        g.gc_tracked = true;
                        need_track = true;
                    }
                    g.set_item(u, owned_v);
                    Ok(())
                } else {
                    Err(format!("index {} out of bounds for length {}", u, g.len()))
                }
            });
            if need_track {
                crate::value::gc::track(l.clone());
            }
            match res {
                Ok(()) => write_out(out, ValueV2::NULL),
                Err(msg) => write_out(out, rt_throw_v2(&msg)),
            }
            return;
        }
    }
    if let Some(Value::Map(m)) = deref_heap(ov) {
        let kv = read_v2(key);
        let owned_v = to_owned_v2(val);
        let non_scalar = !collections::seq::is_non_recursive_scalar(&owned_v);
        if non_scalar {
            collections::seq::track_if_untracked(&owned_v);
        }
        let mut owned_v_opt = Some(owned_v);
        let mut need_track = false;
        let res = if kv.tag == ValueV2::TAG_INT {
            let k_int = kv.payload as i64;
            let owned_v = owned_v_opt.take().unwrap();
            m.with_mut(|g| {
                if g.namespace || g.enum_variant {
                    if let Some(e) =
                        g.mutation_error(Some(&crate::value::MapKey::Int(k_int)), "assign")
                    {
                        return Err(e);
                    }
                }
                let r = g.try_set_int(k_int, owned_v);
                if r.is_ok()
                    && !g.gc_tracked
                    && (non_scalar || (g.len() >= 256 && crate::budget::active_mem_cap_mb() > 0))
                {
                    g.gc_tracked = true;
                    need_track = true;
                }
                r
            })
        } else if let Some(r_str) = with_str_v2(kv, |s| {
            let owned_v = owned_v_opt.take().unwrap();
            m.with_mut(|g| {
                if g.namespace || g.enum_variant {
                    if let Some(e) =
                        g.mutation_error(Some(&crate::value::MapKey::Str(s.into())), "assign")
                    {
                        return Err(e);
                    }
                }
                let r = g.try_set_str_fast(s, owned_v);
                if r.is_ok()
                    && !g.gc_tracked
                    && (non_scalar || (g.len() >= 256 && crate::budget::active_mem_cap_mb() > 0))
                {
                    g.gc_tracked = true;
                    need_track = true;
                }
                r
            })
        }) {
            r_str
        } else {
            let mk_res = if kv.tag == ValueV2::TAG_BOOL {
                Ok(crate::value::MapKey::Bool(kv.payload != 0))
            } else {
                let owned_k = v2_to_value(kv);
                crate::value::as_map_key(&owned_k)
            };
            match mk_res {
                Ok(k) => {
                    let owned_v = owned_v_opt.take().unwrap();
                    m.with_mut(|g| {
                        if let Some(e) = g.mutation_error(Some(&k), "assign") {
                            return Err(e);
                        }
                        let r = g.try_set_key(k, owned_v);
                        if r.is_ok()
                            && !g.gc_tracked
                            && (non_scalar
                                || (g.len() >= 256 && crate::budget::active_mem_cap_mb() > 0))
                        {
                            g.gc_tracked = true;
                            need_track = true;
                        }
                        r
                    })
                }
                Err(e) => Err(e),
            }
        };
        if need_track {
            crate::value::gc::track(m.clone());
        }
        match res {
            Ok(()) => {
                if let Some(msg) = check_aot_mem_cap() {
                    write_out(out, rt_throw_v2(&msg));
                } else {
                    write_out(out, ValueV2::NULL);
                }
            }
            Err(msg) => write_out(out, rt_throw_v2(&msg)),
        }
        return;
    }
    let args = [key, val];
    spid3r_method(out, obj, c"set".as_ptr(), 2, args.as_ptr());
}

/// Direct `m.get(k)` trampoline for maps (`AOT-7`), probing string keys directly
/// via `with_str_v2` without allocating a `String` or `Vec<Value>`.
#[no_mangle]
pub extern "C" fn spid3r_map_get(out: *mut ValueV2, obj: *const ValueV2, key: *const ValueV2) {
    let ov = read_v2(obj);
    if let Some(Value::List(l) | Value::VecDyn(l)) = deref_heap(ov) {
        let kv = read_v2(key);
        if kv.tag == ValueV2::TAG_INT {
            let idx = kv.payload as i64;
            if idx < 0 {
                write_out(
                    out,
                    rt_throw_v2(&format!(
                        "list.get expects a non-negative integer, got {}",
                        idx
                    )),
                );
                return;
            }
            let u = idx as usize;
            let res: Result<ValueV2, String> = if let Some(g) = l.try_borrow_single_thread() {
                let len = g.len();
                if u < len {
                    Ok(vec_elem_to_v2(g, u))
                } else {
                    Err(format!("index {} out of bounds for length {}", u, len))
                }
            } else {
                crate::value::with_ref(l, |g| {
                    let len = g.len();
                    if u < len {
                        Ok(vec_elem_to_v2(g, u))
                    } else {
                        Err(format!("index {} out of bounds for length {}", u, len))
                    }
                })
            };
            match res {
                Ok(v) => write_out(out, v),
                Err(msg) => write_out(out, rt_throw_v2(&msg)),
            }
            return;
        }
    }
    if let Some(Value::Map(m)) = deref_heap(ov) {
        let kv = read_v2(key);
        if let Some(res) = with_str_v2(kv, |s| {
            if let Some(g) = m.try_borrow_single_thread() {
                match g.get_str(s) {
                    Some(v) => Ok(value_ref_to_v2(v)),
                    None => Err(collections::missing_map_key_str(s)),
                }
            } else {
                crate::value::with_ref(m, |g| match g.get_str(s) {
                    Some(v) => Ok(value_ref_to_v2(v)),
                    None => Err(collections::missing_map_key_str(s)),
                })
            }
        }) {
            match res {
                Ok(v) => write_out(out, v),
                Err(msg) => write_out(out, rt_throw_v2(&msg)),
            }
            return;
        }
        if kv.tag == ValueV2::TAG_INT {
            let k_int = kv.payload as i64;
            let res = if let Some(g) = m.try_borrow_single_thread() {
                match g.get_int(k_int) {
                    Some(v) => Ok(value_ref_to_v2(v)),
                    None => Err(collections::missing_map_key_key(
                        &crate::value::MapKey::Int(k_int),
                    )),
                }
            } else {
                crate::value::with_ref(m, |g| match g.get_int(k_int) {
                    Some(v) => Ok(value_ref_to_v2(v)),
                    None => Err(collections::missing_map_key_key(
                        &crate::value::MapKey::Int(k_int),
                    )),
                })
            };
            match res {
                Ok(v) => write_out(out, v),
                Err(msg) => write_out(out, rt_throw_v2(&msg)),
            }
            return;
        }
        let mk_res = if kv.tag == ValueV2::TAG_BOOL {
            Ok(crate::value::MapKey::Bool(kv.payload != 0))
        } else {
            let owned_k = v2_to_value(kv);
            crate::value::as_map_key(&owned_k)
        };
        let res = match mk_res {
            Ok(k) => {
                if let Some(g) = m.try_borrow_single_thread() {
                    match g.find(&k) {
                        Some(i) => Ok(value_ref_to_v2(g.get_value_at(i).unwrap())),
                        None => Err(collections::missing_map_key_key(&k)),
                    }
                } else {
                    crate::value::with_ref(m, |g| match g.find(&k) {
                        Some(i) => Ok(value_ref_to_v2(g.get_value_at(i).unwrap())),
                        None => Err(collections::missing_map_key_key(&k)),
                    })
                }
            }
            Err(e) => Err(e),
        };
        match res {
            Ok(v) => write_out(out, v),
            Err(msg) => write_out(out, rt_throw_v2(&msg)),
        }
        return;
    }
    let args = [key];
    spid3r_method(out, obj, c"get".as_ptr(), 1, args.as_ptr());
}

#[no_mangle]
pub extern "C" fn spid3r_field_get_soft(
    out: *mut ValueV2,
    obj: *const ValueV2,
    name: *const c_char,
) {
    let ov = read_v2(obj);
    if ov.tag == ValueV2::TAG_NULL {
        write_out(out, ValueV2::NULL);
        return;
    }
    if let Some(Value::Map(m)) = deref_heap(ov) {
        let name_s = cstr_ref(name);
        let v = m.with_ref(|guard| match guard.get_str(name_s.as_ref()) {
            Some(v) => value_ref_to_v2(v),
            None => ValueV2::NULL,
        });
        write_out(out, v);
        return;
    }
    spid3r_field_get(out, obj, name);
}

#[no_mangle]
pub extern "C" fn spid3r_len(v: *const ValueV2) -> i64 {
    let vv = read_v2(v);
    if let Some(n) = with_str_v2(vv, |s| {
        if s.is_ascii() {
            s.len()
        } else {
            s.chars().count()
        }
    }) {
        return n as i64;
    }
    let res = if let Some(val) = deref_heap(vv) {
        collections::len_of(val)
    } else {
        collections::len_of(&v2_to_value(vv))
    };
    match res {
        Ok(n) => n as i64,
        Err(msg) => {
            rt_throw_v2(&msg);
            0
        }
    }
}

enum ForInState {
    Slice { items: Vec<Value>, next: usize },
    Generator { map: Value, done: bool },
    Iterator { obj: Value, done: bool },
}

#[no_mangle]
pub extern "C" fn spid3r_forin_start(obj: *const ValueV2) -> *mut c_void {
    let ov = read_v2(obj);
    let owned;
    let val = if let Some(v) = deref_heap(ov) {
        v
    } else {
        owned = v2_to_value(ov);
        &owned
    };
    if collections::is_generator_map(val) {
        return Box::into_raw(Box::new(ForInState::Generator {
            map: val.clone(),
            done: false,
        })) as *mut c_void;
    }
    if let Value::CInstance(inst) = val {
        if inst.lock().unwrap().class.vtable_slots.contains_key("next") {
            return Box::into_raw(Box::new(ForInState::Iterator {
                obj: val.clone(),
                done: false,
            })) as *mut c_void;
        }
    }
    match collections::iter_values(val) {
        Ok(items) => Box::into_raw(Box::new(ForInState::Slice { items, next: 0 })) as *mut c_void,
        Err(msg) => {
            rt_throw_v2(&msg);
            std::ptr::null_mut()
        }
    }
}

/// Write the next element into `out` and return `1`, or return `0` when exhausted.
#[no_mangle]
pub extern "C" fn spid3r_forin_next(out: *mut ValueV2, iter: *mut c_void) -> u8 {
    if iter.is_null() {
        return 0;
    }
    // SAFETY: iter is a live Box<ForInState> pointer created by spid3r_forin_start and freed once in spid3r_forin_end.
    let st = unsafe { &mut *(iter as *mut ForInState) };
    match st {
        ForInState::Slice { items, next } => {
            if *next >= items.len() {
                return 0;
            }
            let v = items[*next].clone();
            *next += 1;
            write_out(out, from_value_v2(v));
            1
        }
        ForInState::Generator { map, done } => {
            if *done {
                return 0;
            }
            match collections::gen_pull_next(map) {
                Ok(Some(v)) => {
                    write_out(out, from_value_v2(v));
                    1
                }
                Ok(None) => {
                    *done = true;
                    0
                }
                Err(msg) => {
                    *done = true;
                    rt_throw_v2(&msg);
                    0
                }
            }
        }
        ForInState::Iterator { obj, done } => {
            if *done {
                return 0;
            }
            let obj_v2 = from_value_v2(obj.clone());
            let res_v2 = spid3r_method_inner(&obj_v2, c"next".as_ptr(), 0, std::ptr::null());
            if spid3r_threw() != 0 {
                *done = true;
                return 0;
            }
            let res = v2_to_value(res_v2);
            match res {
                Value::Option(Some(opt)) => {
                    write_out(out, from_value_v2(opt.0.clone()));
                    1
                }
                Value::Option(None) => {
                    *done = true;
                    0
                }
                other => {
                    *done = true;
                    rt_throw_v2(&format!(
                        "Iterator.next() must return option (some(v) or none), found {}",
                        crate::value::type_name(&other)
                    ));
                    0
                }
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn spid3r_forin_end(iter: *mut c_void) {
    if !iter.is_null() {
        // SAFETY: iter is a live Box<ForInState> pointer created by spid3r_forin_start and freed once in spid3r_forin_end.
        let boxed = unsafe { Box::from_raw(iter as *mut ForInState) };
        if let ForInState::Generator { map, done: false } = *boxed {
            let _ = collections::gen_close(&map);
        }
    }
}

/// A heap slot holding a `Mutex<Value>`; captured variables live in one of
/// these behind an `Arc<UpvalueSlot>` so closures share the exact same cell
/// safely across threads and release it as soon as both the owning frame and
/// every capturing closure drop (`BUG-003` / `OBS-004`).
pub struct UpvalueSlot {
    pub value: Mutex<Value>,
}

/// Allocate a refcounted `UpvalueSlot` with strong count 1 (owned by the frame
/// slot or by the caller of `spid3r_cell_new`).
#[no_mangle]
pub extern "C" fn spid3r_cell_new(initial: *const ValueV2) -> *mut UpvalueSlot {
    let v = if initial.is_null() {
        Value::Null
    } else {
        to_owned_v2(initial)
    };
    std::sync::Arc::into_raw(std::sync::Arc::new(UpvalueSlot {
        value: Mutex::new(v),
    })) as *mut UpvalueSlot
}

/// Decrement the refcount of a `spid3r_cell_new` cell, dropping it when the
/// last frame or closure reference is released (`BUG-003` / `OBS-004`).
#[no_mangle]
pub extern "C" fn spid3r_cell_release(cell: *mut UpvalueSlot) {
    if !cell.is_null() {
        // SAFETY: `cell` originated from `Arc::into_raw` in `spid3r_cell_new`
        // (or `Arc::increment_strong_count` in `spid3r_env_set_slot`) and each
        // release balances one ownership edge.
        unsafe {
            let _ = std::sync::Arc::from_raw(cell);
        }
    }
}

#[no_mangle]
pub extern "C" fn spid3r_cell_get(out: *mut ValueV2, cell: *mut UpvalueSlot) {
    if cell.is_null() {
        abort("native runtime: null upvalue cell");
    }
    // SAFETY: `cell` is a live `Arc<UpvalueSlot>` held by the active frame or closure env.
    let v = unsafe { (*cell).value.lock().unwrap().clone() };
    write_out(out, from_value_v2(v));
}

#[no_mangle]
pub extern "C" fn spid3r_cell_set(cell: *mut UpvalueSlot, v: *const ValueV2) {
    if cell.is_null() {
        abort("native runtime: null upvalue cell");
    }
    let val = to_owned_v2(v);
    // SAFETY: `cell` is a live `Arc<UpvalueSlot>` held by the active frame or closure env.
    unsafe {
        *(*cell).value.lock().unwrap() = val;
    }
}

/// Allocate the captured-variable array of a closure environment.
///
/// Layout (private to this module): slot 0 holds the element count as a raw
/// integer, followed by `count` cell pointers. The header lets `spid3r_env_slot`
/// bounds-check an index instead of trusting generated code (audit A-12), and
/// lets `drop_closure_env` release every cell's `Arc` ref and free the slice
/// when the owning `CompiledFn` drops (`BUG-003`).
#[no_mangle]
pub extern "C" fn spid3r_env_alloc(count: usize) -> *mut c_void {
    let mut boxed = vec![std::ptr::null_mut::<UpvalueSlot>(); count + 1].into_boxed_slice();
    boxed[0] = count as *mut UpvalueSlot;
    Box::into_raw(boxed) as *mut c_void
}

/// Release every `Arc<UpvalueSlot>` stored in a closure environment and free
/// the environment slice itself. Called from `CompiledFn::drop` (`BUG-003`).
unsafe fn drop_closure_env(env: *mut c_void) {
    if env.is_null() {
        return;
    }
    let arr = env as *mut *mut UpvalueSlot;
    let count = *arr as usize;
    for i in 0..count {
        let cell = *arr.add(i + 1);
        if !cell.is_null() {
            let _ = std::sync::Arc::from_raw(cell);
        }
    }
    let _ = Box::from_raw(std::ptr::slice_from_raw_parts_mut(arr, count + 1));
}

/// Number of slots in an environment array (the header written by
/// `spid3r_env_alloc`).
unsafe fn env_len(env: *mut c_void) -> usize {
    let arr = env as *const *mut UpvalueSlot;
    *arr as usize
}

#[no_mangle]
pub extern "C" fn spid3r_env_slot(env: *mut c_void, index: usize) -> *mut UpvalueSlot {
    if env.is_null() {
        abort("native runtime: null closure environment");
    }
    // SAFETY: env is a valid closure environment header allocated by spid3r_env_alloc; index is bounds-checked before deref.
    unsafe {
        if index >= env_len(env) {
            abort("native runtime: closure environment index out of range");
        }
        let arr = env as *mut *mut UpvalueSlot;
        *arr.add(index + 1)
    }
}

/// Write a cell pointer into an environment slot (closure capture), retaining
/// an `Arc` strong reference owned by the environment (`BUG-003`).
#[no_mangle]
pub extern "C" fn spid3r_env_set_slot(env: *mut c_void, index: usize, cell: *mut UpvalueSlot) {
    if env.is_null() {
        abort("native runtime: null closure environment");
    }
    if cell.is_null() {
        abort("native runtime: captured a null upvalue cell");
    }
    // SAFETY: env is a valid closure environment header allocated by spid3r_env_alloc;
    // index is bounds-checked before deref, and `cell` is a live `Arc<UpvalueSlot>`.
    unsafe {
        if index >= env_len(env) {
            abort("native runtime: closure environment index out of range");
        }
        let arr = env as *mut *mut UpvalueSlot;
        let slot = arr.add(index + 1);
        let old = *slot;
        std::sync::Arc::increment_strong_count(cell);
        *slot = cell;
        if !old.is_null() {
            let _ = std::sync::Arc::from_raw(old);
        }
    }
}

thread_local! {
    /// Task-owned explicit mutex/rwlock guards for AOT tasks (`OBS-003`).
    static AOT_TASK_GUARDS: RefCell<Vec<crate::sched::MutexGuardToken>> =
        const { RefCell::new(Vec::new()) };
}

fn aot_release_task_guards() {
    let _ = AOT_TASK_GUARDS.try_with(|g| {
        if let Ok(mut guards) = g.try_borrow_mut() {
            guards.clear();
        }
    });
}

fn aot_try_lock_method(obj: &Value, name: &str, args: &[Value]) -> Option<Result<Value, String>> {
    match obj {
        Value::MutexVal(m) => match name {
            "lock" => {
                if !args.is_empty() {
                    return Some(Err("lock takes no arguments".to_string()));
                }
                match m.lock() {
                    Ok(v) => {
                        AOT_TASK_GUARDS.with(|g| {
                            g.borrow_mut()
                                .push(crate::sched::MutexGuardToken::new(m.clone()));
                        });
                        Some(Ok(v))
                    }
                    Err(e) => Some(Err(e)),
                }
            }
            "unlock" => {
                if !args.is_empty() {
                    return Some(Err("unlock takes no arguments".to_string()));
                }
                m.unlock();
                AOT_TASK_GUARDS.with(|g| {
                    let mut guards = g.borrow_mut();
                    let mut i = guards.len();
                    while i > 0 {
                        i -= 1;
                        if guards[i]
                            .mutex()
                            .is_some_and(|held| std::sync::Arc::ptr_eq(held, m))
                        {
                            guards[i].disarm();
                            guards.swap_remove(i);
                        }
                    }
                });
                Some(Ok(Value::Null))
            }
            _ => None,
        },
        Value::RwLockVal(rw) => match name {
            "read_lock" => {
                if !args.is_empty() {
                    return Some(Err("read_lock takes no arguments".to_string()));
                }
                match rw.read_lock() {
                    Ok(v) => {
                        AOT_TASK_GUARDS.with(|g| {
                            g.borrow_mut()
                                .push(crate::sched::MutexGuardToken::new_rw_read(rw.clone()));
                        });
                        Some(Ok(v))
                    }
                    Err(e) => Some(Err(e)),
                }
            }
            "try_read_lock" => {
                if !args.is_empty() {
                    return Some(Err("try_read_lock takes no arguments".to_string()));
                }
                let ok = rw.try_read_lock();
                if ok {
                    AOT_TASK_GUARDS.with(|g| {
                        g.borrow_mut()
                            .push(crate::sched::MutexGuardToken::new_rw_read(rw.clone()));
                    });
                }
                Some(Ok(Value::Bool(ok)))
            }
            "read_unlock" => {
                if !args.is_empty() {
                    return Some(Err("read_unlock takes no arguments".to_string()));
                }
                match rw.read_unlock() {
                    Ok(()) => {
                        AOT_TASK_GUARDS.with(|g| {
                            let mut guards = g.borrow_mut();
                            for i in (0..guards.len()).rev() {
                                if guards[i]
                                    .rw_read()
                                    .is_some_and(|held| std::sync::Arc::ptr_eq(held, rw))
                                {
                                    guards[i].disarm();
                                    guards.swap_remove(i);
                                    break;
                                }
                            }
                        });
                        Some(Ok(Value::Null))
                    }
                    Err(e) => Some(Err(e)),
                }
            }
            "write_lock" => {
                if !args.is_empty() {
                    return Some(Err("write_lock takes no arguments".to_string()));
                }
                match rw.write_lock() {
                    Ok(v) => {
                        AOT_TASK_GUARDS.with(|g| {
                            g.borrow_mut()
                                .push(crate::sched::MutexGuardToken::new_rw_write(rw.clone()));
                        });
                        Some(Ok(v))
                    }
                    Err(e) => Some(Err(e)),
                }
            }
            "try_write_lock" => {
                if !args.is_empty() {
                    return Some(Err("try_write_lock takes no arguments".to_string()));
                }
                let ok = rw.try_write_lock();
                if ok {
                    AOT_TASK_GUARDS.with(|g| {
                        g.borrow_mut()
                            .push(crate::sched::MutexGuardToken::new_rw_write(rw.clone()));
                    });
                }
                Some(Ok(Value::Bool(ok)))
            }
            "write_unlock" => {
                if !args.is_empty() {
                    return Some(Err("write_unlock takes no arguments".to_string()));
                }
                match rw.write_unlock() {
                    Ok(()) => {
                        AOT_TASK_GUARDS.with(|g| {
                            let mut guards = g.borrow_mut();
                            for i in (0..guards.len()).rev() {
                                if guards[i]
                                    .rw_write()
                                    .is_some_and(|held| std::sync::Arc::ptr_eq(held, rw))
                                {
                                    guards[i].disarm();
                                    guards.swap_remove(i);
                                    break;
                                }
                            }
                        });
                        Some(Ok(Value::Null))
                    }
                    Err(e) => Some(Err(e)),
                }
            }
            _ => None,
        },
        _ => None,
    }
}

// ----------------------------------------------------------------------------
// extern "C" trampolines — class registration (called by generated startup)
// ----------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn spid3r_class_register(
    out: *mut ValueV2,
    name: *const c_char,
    parent_name: *const c_char,
) {
    let name = cstr(name);
    let parent = if parent_name.is_null() {
        None
    } else {
        let pname = cstr(parent_name);
        match fetch_global_value_str(&pname) {
            Some(Value::CClass(c)) => Some(c),
            _ => abort(&format!("unknown class '{}'", pname)),
        }
    };
    let (slot_names, slot_index) = match &parent {
        Some(p) => (p.slot_names.clone(), p.slot_index.clone()),
        None => (Vec::new(), crate::value::collections::FxHashMap::default()),
    };
    let class = std::sync::Arc::new(crate::value::CompiledClass {
        name,
        parent,
        fields: Vec::new(),
        slot_names,
        slot_index,
        methods: HashMap::new(),
        ctor: None,
        class_id: 0,
        vtable: Vec::new(),
        vtable_slots: crate::value::collections::FxHashMap::default(),
    });
    // Classes live for process lifetime; allocate pinned so they are never swept.
    write_out(out, alloc_pinned_v2(Value::CClass(class)));
}

static NEXT_CLASS_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn class_tables() -> &'static Mutex<
    crate::value::collections::FxHashMap<u64, std::sync::Arc<crate::value::CompiledClass>>,
> {
    static TABLES: std::sync::OnceLock<
        Mutex<
            crate::value::collections::FxHashMap<u64, std::sync::Arc<crate::value::CompiledClass>>,
        >,
    > = std::sync::OnceLock::new();
    TABLES.get_or_init(|| Mutex::new(crate::value::collections::FxHashMap::default()))
}

#[no_mangle]
pub extern "C" fn spid3r_class_publish(class: *const ValueV2) -> u64 {
    let id = NEXT_CLASS_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    {
        let c = class_mut(class);
        let mut vtable: Vec<std::sync::Arc<CompiledFn>> = Vec::new();
        let mut slots: crate::value::collections::FxHashMap<String, usize> =
            crate::value::collections::FxHashMap::default();
        let mut chain: Vec<&crate::value::CompiledClass> = Vec::new();
        let mut cur = c.parent.as_deref();
        while let Some(p) = cur {
            chain.push(p);
            cur = p.parent.as_deref();
        }
        for anc in chain.into_iter().rev() {
            let mut names: Vec<&String> = anc.methods.keys().collect();
            names.sort();
            for name in names {
                let cfn = anc.methods[name].1.clone();
                if let Some(&slot) = slots.get(name) {
                    vtable[slot] = cfn;
                } else {
                    let slot = vtable.len();
                    slots.insert(name.clone(), slot);
                    vtable.push(cfn);
                }
            }
        }
        let mut own_names: Vec<String> = c.methods.keys().cloned().collect();
        own_names.sort();
        for name in own_names {
            let cfn = c.methods[&name].1.clone();
            if let Some(&slot) = slots.get(&name) {
                vtable[slot] = cfn;
            } else {
                let slot = vtable.len();
                slots.insert(name, slot);
                vtable.push(cfn);
            }
        }
        c.class_id = id;
        c.vtable = vtable;
        c.vtable_slots = slots;
    }
    if let Some(Value::CClass(arc)) = deref_heap(read_v2(class)) {
        class_tables().lock().unwrap().insert(id, arc.clone());
    }
    id
}

#[no_mangle]
pub extern "C" fn spid3r_class_slot_of(class_id: u64, name: *const c_char) -> i64 {
    if class_id == 0 {
        return -1;
    }
    let name = cstr_ref(name);
    let g = class_tables().lock().unwrap();
    g.get(&class_id)
        .and_then(|c| c.vtable_slots.get(name.as_ref()).copied())
        .map(|s| s as i64)
        .unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn spid3r_class_field_slot_of(class_id: u64, name: *const c_char) -> i64 {
    if class_id == 0 {
        return -1;
    }
    let name = cstr_ref(name);
    let g = class_tables().lock().unwrap();
    g.get(&class_id)
        .and_then(|c| c.slot_index.get(name.as_ref()).copied())
        .map(|s| s as i64)
        .unwrap_or(-1)
}

fn class_mut<'a>(class: *const ValueV2) -> &'a mut crate::value::CompiledClass {
    let cv = read_v2(class);
    if !cv.is_heap() {
        abort("native runtime: class registration with a non-class value");
    }
    // SAFETY: cv is a valid heap ValueV2 pointer owned by the runtime with exclusive access during class mutation.
    let class_val: &mut Value = unsafe { &mut *cv.as_heap_ptr() };
    if let Value::CClass(c) = class_val {
        match std::sync::Arc::get_mut(c) {
            Some(c) => c,
            None => abort("native runtime: class registration raced another reference"),
        }
    } else {
        abort("native runtime: class registration with a non-class value")
    }
}

#[no_mangle]
pub extern "C" fn spid3r_class_add_field(class: *const ValueV2, name: *const c_char, vis: u8) {
    let name = cstr(name);
    let vis = if vis == 0 {
        crate::ast::Vis::Private
    } else {
        crate::ast::Vis::Public
    };
    let c = class_mut(class);
    if !c.slot_index.contains_key(&name) {
        let idx = c.slot_names.len();
        c.slot_index.insert(name.clone(), idx);
        c.slot_names.push(name.clone());
    }
    c.fields.push((name, vis));
}

#[no_mangle]
pub extern "C" fn spid3r_class_add_method(
    class: *const ValueV2,
    name: *const c_char,
    arity: usize,
    min_arity: usize,
    code: *const c_void,
) {
    let name = cstr(name);
    let code: unsafe extern "C" fn(*mut ValueV2, *mut c_void, usize, *const *const ValueV2) =
        // SAFETY: code is an AOT-compiled Spid3r function pointer matching the Spid3r C-ABI trampoline signature.
        unsafe { std::mem::transmute(code) };
    let f = std::sync::Arc::new(CompiledFn {
        name: Some(name.clone()),
        arity,
        min_arity,
        code,
        env: std::ptr::null_mut(),
        env_drop: None,
    });
    class_mut(class)
        .methods
        .insert(name, (crate::ast::Vis::Public, f));
}

#[no_mangle]
pub extern "C" fn spid3r_class_set_ctor(
    class: *const ValueV2,
    arity: usize,
    min_arity: usize,
    code: *const c_void,
) {
    let code: unsafe extern "C" fn(*mut ValueV2, *mut c_void, usize, *const *const ValueV2) =
        // SAFETY: code is an AOT-compiled Spid3r function pointer matching the Spid3r C-ABI trampoline signature.
        unsafe { std::mem::transmute(code) };
    let c = class_mut(class);
    let f = std::sync::Arc::new(CompiledFn {
        name: Some(format!("{}.new", c.name)),
        arity,
        min_arity,
        code,
        env: std::ptr::null_mut(),
        env_drop: None,
    });
    c.ctor = Some(f);
}

pub fn construct_cinstance(
    class: std::sync::Arc<crate::value::CompiledClass>,
    args: Vec<Value>,
) -> ValueV2 {
    let slots = vec![Value::Null; class.slot_names.len()];
    let instance = new_ref(CompiledInstanceData {
        class_id: class.class_id,
        class: class.clone(),
        slots,
    });
    let obj = Value::CInstance(instance);
    let obj_v2 = alloc_heap_v2(obj);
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
    if let Some(ctor) = ctor {
        if args.len() + 1 < ctor.min_arity || args.len() + 1 > ctor.arity {
            let want = if ctor.min_arity == ctor.arity {
                format!("{} argument(s)", ctor.arity - 1)
            } else {
                format!("{} to {} argument(s)", ctor.min_arity - 1, ctor.arity - 1)
            };
            return rt_throw_v2(&format!(
                "new {} expects {}, got {}",
                class.name,
                want,
                args.len()
            ));
        }
        if !enter_call() {
            return rt_throw_v2("stack overflow: call depth limit reached");
        }
        let n = args.len() + 2;
        let mut frame_vals = vec![ValueV2::NULL; n];
        let base = frame_vals.as_mut_ptr();
        let _frame = FrameRootGuard::new(base, n);
        // SAFETY: `base` points to `n == args.len() + 2` initialized `ValueV2` slots in `frame_vals`.
        unsafe {
            *base = obj_v2;
            for (i, a) in args.iter().enumerate() {
                *base.add(1 + i) = from_value_v2(a.clone());
            }
        }
        let call_args: Vec<*const ValueV2> = (0..args.len() + 1)
            .map(|i| {
                // SAFETY: `i < args.len() + 1 < n` is strictly within `frame_vals`.
                unsafe { base.add(i) as *const ValueV2 }
            })
            .collect();
        // SAFETY: compiled function pointer, closure env, rooted out-slot (`args.len() + 1`), and argv slice satisfy the AOT calling convention.
        unsafe {
            (ctor.code)(
                base.add(args.len() + 1),
                ctor.env,
                args.len() + 1,
                call_args.as_ptr(),
            );
        }
        leave_call();
        drop(_frame);
        drop(frame_vals);
    }
    obj_v2
}

fn join_display(args: &[Value]) -> String {
    args.iter()
        .map(crate::value::display_value)
        .collect::<Vec<_>>()
        .join(" ")
}

#[no_mangle]
pub extern "C" fn spid3r_print(argc: usize, argv: *const *const ValueV2) {
    if argc == 1 {
        // SAFETY: `argc == 1` guarantees `argv` holds at least one valid `*const ValueV2`.
        let v = read_v2(unsafe { *argv });
        if let Some(Value::Str(s)) = deref_heap(v) {
            let _ = std::io::stdout().lock().write_all(s.as_bytes());
            return;
        }
        if v.is_rope()
            && with_rope_str(v, |s| {
                let _ = std::io::stdout().lock().write_all(s.as_bytes());
            })
            .is_some()
        {
            return;
        }
        if v.is_sso() {
            let mut buf = [0u8; 16];
            let len = v.write_sso_bytes(&mut buf);
            let _ = std::io::stdout().lock().write_all(&buf[1..1 + len]);
            return;
        }
    }
    // SAFETY: AOT codegen passes a valid argv array of length argc containing initialized ValueV2 pointers.
    let args = unsafe { args_vec(argc, argv) };
    print!("{}", join_display(&args));
}

#[no_mangle]
pub extern "C" fn spid3r_println(argc: usize, argv: *const *const ValueV2) {
    // SAFETY: AOT codegen passes a valid argv array of length argc containing initialized ValueV2 pointers.
    let args = unsafe { args_vec(argc, argv) };
    println!("{}", join_display(&args));
}

#[no_mangle]
pub extern "C" fn spid3r_eprintln(argc: usize, argv: *const *const ValueV2) {
    // SAFETY: AOT codegen passes a valid argv array of length argc containing initialized ValueV2 pointers.
    let args = unsafe { args_vec(argc, argv) };
    eprintln!("{}", join_display(&args));
}

#[no_mangle]
pub extern "C" fn spid3r_rt_start(entry: extern "C" fn(*mut ValueV2)) -> i32 {
    crate::value::enter_single_thread_process();
    rt_init();
    crate::stdlib::set_script_args(std::env::args().skip(1).collect());
    ffi_guard("rt_start", |_| 70, || run_program(entry))
}

#[no_mangle]
pub extern "C" fn spid3r_rt_start_slim(entry: extern "C" fn(*mut ValueV2)) -> i32 {
    crate::value::enter_single_thread_process();
    rt_init_core();
    crate::stdlib::enable_lazy_env_script_args();
    ffi_guard("rt_start_slim", |_| 70, || run_program(entry))
}

#[no_mangle]
pub extern "C" fn spid3r_rt_start_freestanding(entry: extern "C" fn(*mut ValueV2)) -> i32 {
    crate::value::enter_single_thread_process();
    register_lazy_group(crate::stdlib::freestanding_defs, None);
    ffi_guard("rt_start_freestanding", |_| 70, || run_program(entry))
}

fn run_program(entry: extern "C" fn(*mut ValueV2)) -> i32 {
    let cfg = crate::config::snapshot();
    let (_wall, mem_limit) = crate::budget::run_limits(&cfg);
    let _limit_guard = crate::budget::ActiveLimitGuard::enter(None, None, mem_limit.as_ref());
    let _active = crate::sched::enter_active();
    let mut entry_out = ValueV2::NULL;
    entry(&mut entry_out);
    if spid3r_threw() != 0 {
        spid3r_uncaught();
    }
    let main = {
        let g = globals().lock().unwrap();
        g.get("main").map(|cell| cell.clone_value())
    };
    let code = match main {
        Some(Value::Cfn(f)) => {
            let argv: [*const ValueV2; 0] = [];
            let mut ret = ValueV2::NULL;
            // SAFETY: compiled function pointer, closure env, out-slot, and argv slice satisfy the AOT calling convention.
            unsafe { (f.code)(&mut ret, f.env, 0, argv.as_ptr()) };
            if spid3r_threw() != 0 {
                spid3r_uncaught();
            }
            if ret.tag == ValueV2::TAG_INT {
                (ret.payload as i64) as i32
            } else {
                0
            }
        }
        Some(other) => {
            eprintln!(
                "error[semantic]: main must be a function: fn main() {{ ... }} (found {})",
                crate::value::type_name(&other)
            );
            1
        }
        None => 0,
    };
    // Release any mutex/rwlock forgotten by `main` before waiting on spawned
    // tasks (`OBS-003`).
    aot_release_task_guards();
    crate::sched::finish_aot_at_exit();
    let _ = std::io::stdout().flush();
    code
}

#[no_mangle]
pub extern "C" fn spid3r_spawn(out: *mut ValueV2, f: *const ValueV2) {
    crate::value::mark_multithreaded();
    let v = match to_owned_v2(f) {
        Value::Cfn(c) => {
            let sched = Scheduler::shared();
            let handle = sched.spawn_job(Box::new(move || {
                let cfn = c;
                let argv: [*const ValueV2; 0] = [];
                let mut r = ValueV2::NULL;
                let r_ptr: *mut ValueV2 = &mut r;
                let outcome = {
                    let _frame = FrameRootGuard::new(r_ptr, 1);
                    // SAFETY: compiled function pointer, closure env, rooted out-slot, and argv slice satisfy the AOT calling convention.
                    unsafe { (cfn.code)(r_ptr, cfn.env, 0usize, argv.as_ptr()) };
                    if spid3r_threw() != 0 {
                        match take_thrown_value() {
                            None => crate::sched::TaskOutcome {
                                result: Err("task threw".to_string()),
                                thrown: None,
                            },
                            Some(v) => crate::sched::TaskOutcome {
                                thrown: Some(v.clone()),
                                result: Err(crate::value::display_value(&v)),
                            },
                        }
                    } else {
                        // SAFETY: `r_ptr` points to the live stack slot `r` written by `cfn.code`.
                        let rv = unsafe { *r_ptr };
                        crate::sched::TaskOutcome {
                            result: Ok(v2_to_value(rv)),
                            thrown: None,
                        }
                    }
                };
                // Drop closure `cfn` so its captured `UpvalueSlot` refs release
                // immediately on task exit (`BUG-003`), then release any mutex/
                // rwlock forgotten by this task (`OBS-003`) before `join()` wakes.
                drop(cfn);
                aot_release_task_guards();
                // Reclaim thread-local AOT_HEAP / AOT_ROPE objects from the
                // completed task now that its return/thrown value is owned and
                // ROOT_FRAMES is empty on this worker thread.
                sweep_aot_heap_now();
                AOT_HEAP.with(|h| {
                    h.borrow_mut().trim_empty_slabs(2);
                });
                outcome
            }));
            alloc_heap_v2(Value::Task(handle))
        }
        other => rt_throw_v2(&format!(
            "spawn expects a function, found {}",
            crate::value::type_name(&other)
        )),
    };
    write_out(out, v);
}

#[no_mangle]
pub extern "C" fn spid3r_await(out: *mut ValueV2, v: *const ValueV2) {
    let res = match to_owned_v2(v) {
        Value::Task(t) => match t.join() {
            Ok(val) => from_value_v2(val),
            Err(msg) => match t.thrown_value() {
                Some(v) => rt_throw_value_v2(v),
                None => rt_throw_v2(&format!("task failed: {}", msg)),
            },
        },
        Value::Channel(c) => from_value_v2(c.recv()),
        other => rt_throw_v2(&format!(
            "await expects a task or a channel, found {}",
            crate::value::type_name(&other)
        )),
    };
    write_out(out, res);
}

#[no_mangle]
pub extern "C" fn spid3r_abort(msg: *const c_char) -> ! {
    let msg = cstr(msg);
    abort(&msg)
}

#[no_mangle]
pub extern "C" fn spid3r_runtime_version() -> *mut c_char {
    match CString::new(crate::VERSION) {
        Ok(c) => c.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn spid3r_struct_box(
    out: *mut ValueV2,
    class_name: *const c_char,
    count: usize,
    field_names: *const *const c_char,
    field_vals: *const *const ValueV2,
) {
    let cname = cstr(class_name);
    let cls_val = fetch_global_value_str(&cname);
    let Some(cls_val) = cls_val else {
        write_out(
            out,
            rt_throw_v2(&format!("unknown struct/class '{}'", cname)),
        );
        return;
    };
    let mut pairs = Vec::with_capacity(count);
    for i in 0..count {
        // SAFETY: index i is strictly less than the caller-supplied count for the valid FFI pointer array.
        let (fname_ptr, val_ptr) = unsafe { (*field_names.add(i), *field_vals.add(i)) };
        let fname = cstr(fname_ptr);
        let val = to_owned_v2(val_ptr);
        pairs.push((fname, val));
    }
    let res = match cls_val {
        Value::VClass(cls) => {
            let mut slots = vec![Value::Null; cls.slot_names.len()];
            for (fname, val) in pairs {
                if let Some(&idx) = cls.slot_index.get(&fname) {
                    if let Some(slot) = slots.get_mut(idx) {
                        *slot = val;
                    }
                }
            }
            alloc_heap_v2(Value::VInstance(new_ref(crate::value::VmInstanceData {
                class: cls,
                slots,
            })))
        }
        Value::CClass(cls) => {
            let mut slots = vec![Value::Null; cls.slot_names.len()];
            for (fname, val) in pairs {
                if let Some(&idx) = cls.slot_index.get(&fname) {
                    if let Some(slot) = slots.get_mut(idx) {
                        *slot = val;
                    }
                }
            }
            alloc_heap_v2(Value::CInstance(new_ref(CompiledInstanceData {
                class_id: cls.class_id,
                class: cls,
                slots,
            })))
        }
        other => rt_throw_v2(&format!(
            "'{}' is not a class/struct, found {}",
            cname,
            crate::value::type_name(&other)
        )),
    };
    write_out(out, res);
}

#[cfg_attr(not(any(windows, unix)), allow(unused_variables))]
#[no_mangle]
pub extern "C" fn spid3r_dl_open(out: *mut ValueV2, path: *const ValueV2) {
    ffi_v2(out, "dl_open", || {
        let pv = read_v2(path);
        let s = match with_str_v2(pv, |s| s.to_string()) {
            Some(s) => s,
            None => {
                let owned = v2_to_value(pv);
                return rt_throw_v2(&format!(
                    "dl_open expects a string path, found {}",
                    crate::value::type_name(&owned)
                ));
            }
        };
        let Ok(cs) = CString::new(s.as_str()) else {
            return rt_throw_v2("dl_open: path contains interior NUL byte");
        };
        #[cfg(windows)]
        let handle = {
            extern "system" {
                fn LoadLibraryA(lp_lib_file_name: *const c_char) -> *mut c_void;
            }
            // SAFETY: dynamic library handle and NUL-terminated CString symbol/path pointer are valid for the FFI call.
            unsafe { LoadLibraryA(cs.as_ptr()) }
        };
        #[cfg(unix)]
        let handle = {
            extern "C" {
                fn dlopen(filename: *const c_char, flag: i32) -> *mut c_void;
            }
            const RTLD_LAZY: i32 = 1;
            // SAFETY: dynamic library handle and NUL-terminated CString symbol/path pointer are valid for the FFI call.
            unsafe { dlopen(cs.as_ptr(), RTLD_LAZY) }
        };
        #[cfg(not(any(windows, unix)))]
        let handle: *mut c_void = std::ptr::null_mut();

        if handle.is_null() {
            return rt_throw_v2(&format!("dl_open: failed to load '{}'", s));
        }
        ValueV2::from_ptr(handle as usize)
    });
}

#[cfg_attr(not(any(windows, unix)), allow(unused_variables))]
#[no_mangle]
pub extern "C" fn spid3r_dl_sym(
    out: *mut ValueV2,
    handle_val: *const ValueV2,
    sym: *const ValueV2,
) {
    ffi_v2(out, "dl_sym", || {
        let hv = read_v2(handle_val);
        let h = if hv.tag == ValueV2::TAG_PTR && hv.payload != 0 {
            hv.payload as usize as *mut c_void
        } else {
            return rt_throw_v2("dl_sym: expected a valid library handle");
        };
        let sv = read_v2(sym);
        let s = match with_str_v2(sv, |s| s.to_string()) {
            Some(s) => s,
            None => {
                let owned = v2_to_value(sv);
                return rt_throw_v2(&format!(
                    "dl_sym expects a string symbol name, found {}",
                    crate::value::type_name(&owned)
                ));
            }
        };
        let Ok(cs) = CString::new(s.as_str()) else {
            return rt_throw_v2("dl_sym: symbol name contains interior NUL byte");
        };
        #[cfg(windows)]
        let addr = {
            extern "system" {
                fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *mut c_void;
            }
            // SAFETY: dynamic library handle and NUL-terminated CString symbol/path pointer are valid for the FFI call.
            unsafe { GetProcAddress(h, cs.as_ptr() as *const u8) }
        };
        #[cfg(unix)]
        let addr = {
            extern "C" {
                fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
            }
            // SAFETY: dynamic library handle and NUL-terminated CString symbol/path pointer are valid for the FFI call.
            unsafe { dlsym(h, cs.as_ptr()) }
        };
        #[cfg(not(any(windows, unix)))]
        let addr: *mut c_void = std::ptr::null_mut();

        if addr.is_null() {
            return rt_throw_v2(&format!("dl_sym: symbol '{}' not found", s));
        }
        ValueV2::from_ptr(addr as usize)
    });
}

#[cfg_attr(not(any(windows, unix)), allow(unused_variables))]
#[no_mangle]
pub extern "C" fn spid3r_dl_close(out: *mut ValueV2, handle_val: *const ValueV2) {
    ffi_v2(out, "dl_close", || {
        let hv = read_v2(handle_val);
        let h = if hv.tag == ValueV2::TAG_PTR && hv.payload != 0 {
            hv.payload as usize as *mut c_void
        } else {
            return rt_throw_v2("dl_close: expected a valid library handle");
        };
        #[cfg(windows)]
        let ok = {
            extern "system" {
                fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
            }
            // SAFETY: dynamic library handle and NUL-terminated CString symbol/path pointer are valid for the FFI call.
            unsafe { FreeLibrary(h) != 0 }
        };
        #[cfg(unix)]
        let ok = {
            extern "C" {
                fn dlclose(handle: *mut c_void) -> i32;
            }
            // SAFETY: dynamic library handle and NUL-terminated CString symbol/path pointer are valid for the FFI call.
            unsafe { dlclose(h) == 0 }
        };
        #[cfg(not(any(windows, unix)))]
        let ok = false;

        ValueV2::from_bool(ok)
    });
}

// ----------------------------------------------------------------------------
// unit tests
// ----------------------------------------------------------------------------

#[inline]
fn resolve_ulist_index(len: usize, idx: i64) -> Result<usize, String> {
    let i = if idx < 0 {
        (len as i128) + (idx as i128)
    } else {
        idx as i128
    };
    if i < 0 || i >= (len as i128) {
        Err(format!("index {} out of bounds for length {}", idx, len))
    } else {
        Ok(i as usize)
    }
}

/// C-ABI header layout shared with AOT inline `UList` indexing: field 0 is
/// the data pointer and field 1 is the current element count.
#[repr(C)]
struct RawUList<T> {
    data: *mut T,
    len: i64,
    vec: Vec<T>,
}

impl<T> RawUList<T> {
    fn new_ptr() -> *mut c_void {
        let mut vec = Vec::<T>::new();
        let data = vec.as_mut_ptr();
        Box::into_raw(Box::new(RawUList { data, len: 0, vec })) as *mut c_void
    }

    fn sync(&mut self) {
        self.data = self.vec.as_mut_ptr();
        self.len = self.vec.len() as i64;
    }
}

/// R10.3: allocate an unboxed `list<int>` backing buffer (`RawUList<i64>`).
#[no_mangle]
pub extern "C" fn spid3r_ulist_i64_new() -> *mut c_void {
    RawUList::<i64>::new_ptr()
}

/// R10.3: push an unboxed `i64` onto a `RawUList<i64>` handle.
#[no_mangle]
pub extern "C" fn spid3r_ulist_i64_push(p: *mut c_void, val: i64) {
    // SAFETY: `p` was allocated by `spid3r_ulist_i64_new` and is only accessed on the owning thread.
    let u = unsafe { &mut *(p as *mut RawUList<i64>) };
    u.vec.push(val);
    u.sync();
}

/// R10.3: read an unboxed `i64` element from a `RawUList<i64>` handle.
#[no_mangle]
pub extern "C" fn spid3r_ulist_i64_get(p: *mut c_void, idx: i64) -> i64 {
    // SAFETY: `p` was allocated by `spid3r_ulist_i64_new`.
    let u = unsafe { &*(p as *const RawUList<i64>) };
    match resolve_ulist_index(u.vec.len(), idx) {
        Ok(i) => u.vec[i],
        Err(msg) => {
            rt_throw_v2(&msg);
            0
        }
    }
}

/// R10.3: write an unboxed `i64` element into a `RawUList<i64>` handle.
#[no_mangle]
pub extern "C" fn spid3r_ulist_i64_set(p: *mut c_void, idx: i64, val: i64) {
    // SAFETY: `p` was allocated by `spid3r_ulist_i64_new`.
    let u = unsafe { &mut *(p as *mut RawUList<i64>) };
    match resolve_ulist_index(u.vec.len(), idx) {
        Ok(i) => u.vec[i] = val,
        Err(msg) => {
            rt_throw_v2(&msg);
        }
    }
}

/// R10.3: length of an unboxed `RawUList<i64>` handle.
#[no_mangle]
pub extern "C" fn spid3r_ulist_i64_len(p: *mut c_void) -> i64 {
    // SAFETY: `p` was allocated by `spid3r_ulist_i64_new`.
    let u = unsafe { &*(p as *const RawUList<i64>) };
    u.vec.len() as i64
}

/// R10.3: pop the last element from an unboxed `RawUList<i64>` handle.
#[no_mangle]
pub extern "C" fn spid3r_ulist_i64_pop(p: *mut c_void) -> i64 {
    // SAFETY: `p` was allocated by `spid3r_ulist_i64_new`.
    let u = unsafe { &mut *(p as *mut RawUList<i64>) };
    let out = u.vec.pop();
    u.sync();
    match out {
        Some(x) => x,
        None => {
            rt_throw_v2("pop from empty list");
            0
        }
    }
}

/// R10.3: allocate an unboxed `list<float>` backing buffer (`RawUList<f64>`).
#[no_mangle]
pub extern "C" fn spid3r_ulist_f64_new() -> *mut c_void {
    RawUList::<f64>::new_ptr()
}

/// R10.3: push an unboxed `f64` onto a `RawUList<f64>` handle.
#[no_mangle]
pub extern "C" fn spid3r_ulist_f64_push(p: *mut c_void, val: f64) {
    // SAFETY: `p` was allocated by `spid3r_ulist_f64_new`.
    let u = unsafe { &mut *(p as *mut RawUList<f64>) };
    u.vec.push(val);
    u.sync();
}

/// R10.3: read an unboxed `f64` element from a `RawUList<f64>` handle.
#[no_mangle]
pub extern "C" fn spid3r_ulist_f64_get(p: *mut c_void, idx: i64) -> f64 {
    // SAFETY: `p` was allocated by `spid3r_ulist_f64_new`.
    let u = unsafe { &*(p as *const RawUList<f64>) };
    match resolve_ulist_index(u.vec.len(), idx) {
        Ok(i) => u.vec[i],
        Err(msg) => {
            rt_throw_v2(&msg);
            0.0
        }
    }
}

/// R10.3: write an unboxed `f64` element into a `RawUList<f64>` handle.
#[no_mangle]
pub extern "C" fn spid3r_ulist_f64_set(p: *mut c_void, idx: i64, val: f64) {
    // SAFETY: `p` was allocated by `spid3r_ulist_f64_new`.
    let u = unsafe { &mut *(p as *mut RawUList<f64>) };
    match resolve_ulist_index(u.vec.len(), idx) {
        Ok(i) => u.vec[i] = val,
        Err(msg) => {
            rt_throw_v2(&msg);
        }
    }
}

/// R10.3: length of an unboxed `RawUList<f64>` handle.
#[no_mangle]
pub extern "C" fn spid3r_ulist_f64_len(p: *mut c_void) -> i64 {
    // SAFETY: `p` was allocated by `spid3r_ulist_f64_new`.
    let u = unsafe { &*(p as *const RawUList<f64>) };
    u.vec.len() as i64
}

/// R10.3: pop the last element from an unboxed `RawUList<f64>` handle.
#[no_mangle]
pub extern "C" fn spid3r_ulist_f64_pop(p: *mut c_void) -> f64 {
    // SAFETY: `p` was allocated by `spid3r_ulist_f64_new`.
    let u = unsafe { &mut *(p as *mut RawUList<f64>) };
    let out = u.vec.pop();
    u.sync();
    match out {
        Some(x) => x,
        None => {
            rt_throw_v2("pop from empty list");
            0.0
        }
    }
}

/// Free a non-escaping `RawUList<i64>` allocated by `spid3r_ulist_i64_new`.
/// Passing null is a safe no-op.
#[no_mangle]
pub extern "C" fn spid3r_ulist_i64_free(p: *mut c_void) {
    if !p.is_null() {
        // SAFETY: `p` was allocated by `spid3r_ulist_i64_new` and is owned by the calling frame.
        unsafe {
            drop(Box::from_raw(p as *mut RawUList<i64>));
        }
    }
}

/// Free a non-escaping `RawUList<f64>` allocated by `spid3r_ulist_f64_new`.
/// Passing null is a safe no-op.
#[no_mangle]
pub extern "C" fn spid3r_ulist_f64_free(p: *mut c_void) {
    if !p.is_null() {
        // SAFETY: `p` was allocated by `spid3r_ulist_f64_new` and is owned by the calling frame.
        unsafe {
            drop(Box::from_raw(p as *mut RawUList<f64>));
        }
    }
}

/// Borrowed contiguous ASCII byte slice view into an immutable SSO or heap
/// `ThinArcStr` for loop-hoisted O(1) AOT string indexing.
#[repr(C)]
pub struct StrView {
    pub ptr: *const u8,
    pub len: i64,
}

/// Populate `out` with an ASCII byte slice view of `obj` if it is an inline
/// ASCII SSO string or an ASCII `Value::Str(ThinArcStr)`. Returns `1` on hit;
/// on miss (non-ASCII, rope, non-string) writes `{ null, 0 }` and returns `0`
/// so unsigned `ULT(idx, len)` always takes the exact generic fallback.
#[no_mangle]
pub extern "C" fn spid3r_str_ascii_view(obj: *const ValueV2, out: *mut StrView) -> i8 {
    if out.is_null() {
        return 0;
    }
    let miss = StrView {
        ptr: std::ptr::null(),
        len: 0,
    };
    if obj.is_null() {
        // SAFETY: caller provides a valid stack-allocated `StrView` destination.
        unsafe {
            out.write(miss);
        }
        return 0;
    }
    let ov = read_v2(obj);
    #[cfg(target_endian = "little")]
    if ov.is_sso() && ((ov.tag | ov.payload) & 0x8080_8080_8080_8080) == 0 {
        let len = ov.sso_len() as i64;
        // SAFETY: `obj` is a stationary, non-reassigned `VarLoc::Local` stack slot
        // holding an inline little-endian SSO `ValueV2` whose UTF-8 bytes start at offset 1.
        let ptr = unsafe { (obj as *const u8).add(1) };
        // SAFETY: caller provides a valid stack-allocated `StrView` destination.
        unsafe {
            out.write(StrView { ptr, len });
        }
        return 1;
    }
    if let Some(Value::Str(s)) = deref_heap(ov) {
        if s.is_ascii_fast() {
            let bytes = s.as_str().as_bytes();
            if let Ok(len) = i64::try_from(bytes.len()) {
                // SAFETY: caller provides a valid stack-allocated `StrView` destination;
                // `obj` is rooted in `ROOT_FRAMES` and `ThinArcStr` bytes are immutable.
                unsafe {
                    out.write(StrView {
                        ptr: bytes.as_ptr(),
                        len,
                    });
                }
                return 1;
            }
        }
    }
    // SAFETY: caller provides a valid stack-allocated `StrView` destination.
    unsafe {
        out.write(miss);
    }
    0
}

/// Phase 1: borrowed contiguous slice view into a homogeneous `list<int>` or
/// `list<float>` for loop-hoisted AOT indexing.
#[repr(C)]
pub struct ListView {
    pub ptr: *const c_void,
    pub len: i64,
    pub gen: u64,
}

fn write_list_view<T>(
    obj: *const ValueV2,
    out: *mut ListView,
    ensure: impl FnOnce(&mut collections::VecData) -> Option<(*const T, usize, u64)>,
) -> i8 {
    if out.is_null() || obj.is_null() || crate::value::is_multithreaded() {
        return 0;
    }
    let ov = read_v2(obj);
    if let Some(Value::List(d) | Value::VecDyn(d)) = deref_heap(ov) {
        let mut guard = crate::value::lock_ref(d);
        if let Some((ptr, len, gen)) = ensure(&mut guard) {
            if let Ok(len_i64) = i64::try_from(len) {
                // SAFETY: caller provides a valid stack-allocated `ListView` destination.
                unsafe {
                    out.write(ListView {
                        ptr: ptr as *const c_void,
                        len: len_i64,
                        gen,
                    });
                }
                return 1;
            }
        }
    }
    0
}

/// Phase 1: obtain a contiguous `i64` slice view for a homogeneous integer list
/// (`1`), or a contiguous `u8` byte slice view for `Value::Bytes` (`2`).
/// Returns `0` when fallback to generic indexing is required.
#[no_mangle]
pub extern "C" fn spid3r_list_view_i64(obj: *const ValueV2, out: *mut ListView) -> i8 {
    if !out.is_null() && !obj.is_null() && !crate::value::is_multithreaded() {
        let ov = read_v2(obj);
        if let Some(Value::Bytes(b)) = deref_heap(ov) {
            let view = if let Some(guard) = b.try_borrow_single_thread() {
                i64::try_from(guard.len()).ok().map(|len_i64| ListView {
                    ptr: guard.as_ptr() as *const c_void,
                    len: len_i64,
                    gen: 1,
                })
            } else {
                crate::value::with_ref(b, |guard| {
                    i64::try_from(guard.len()).ok().map(|len_i64| ListView {
                        ptr: guard.as_ptr() as *const c_void,
                        len: len_i64,
                        gen: 1,
                    })
                })
            };
            if let Some(lv) = view {
                // SAFETY: caller provides a valid stack-allocated `ListView` destination.
                unsafe {
                    out.write(lv);
                }
                return 2;
            }
        }
    }
    write_list_view(obj, out, collections::VecData::ensure_dense_i64)
}

/// Phase 1: obtain a contiguous `f64` slice view for a homogeneous float list.
/// Returns `1` on success and `0` when fallback to generic indexing is required.
#[no_mangle]
pub extern "C" fn spid3r_list_view_f64(obj: *const ValueV2, out: *mut ListView) -> i8 {
    write_list_view(obj, out, collections::VecData::ensure_dense_f64)
}

fn write_list2_row_view<T>(
    obj: *const ValueV2,
    row_idx: i64,
    out: *mut ListView,
    ensure: impl FnOnce(&mut collections::VecData) -> Option<(*const T, usize, u64)>,
) -> i8 {
    if out.is_null() || obj.is_null() || crate::value::is_multithreaded() {
        return 0;
    }
    let ov = read_v2(obj);
    let Some(Value::List(outer) | Value::VecDyn(outer)) = deref_heap(ov) else {
        return 0;
    };
    let outer_guard = crate::value::lock_ref(outer);
    let olen = outer_guard.len();
    let ri = if row_idx < 0 {
        olen as i64 + row_idx
    } else {
        row_idx
    };
    if ri < 0 || (ri as usize) >= olen {
        return 0;
    }
    let collections::VecStorage::Any(rows) = outer_guard.storage() else {
        return 0;
    };
    let inner_arc = match &rows[ri as usize] {
        Value::List(d) | Value::VecDyn(d) if !std::sync::Arc::ptr_eq(outer, d) => d.clone(),
        _ => return 0,
    };
    drop(outer_guard);
    let mut inner_guard = crate::value::lock_ref(&inner_arc);
    if let Some((ptr, len, gen)) = ensure(&mut inner_guard) {
        if let Ok(len_i64) = i64::try_from(len) {
            // SAFETY: caller provides a valid stack-allocated `ListView` destination.
            unsafe {
                out.write(ListView {
                    ptr: ptr as *const c_void,
                    len: len_i64,
                    gen,
                });
            }
            return 1;
        }
    }
    0
}

/// Phase 4 (`P4-2`): obtain a contiguous `i64` slice view for `obj[row_idx]`.
#[no_mangle]
pub extern "C" fn spid3r_list2_row_view_i64(
    obj: *const ValueV2,
    row_idx: i64,
    out: *mut ListView,
) -> i8 {
    write_list2_row_view(obj, row_idx, out, collections::VecData::ensure_dense_i64)
}

/// Phase 4 (`P4-2`): obtain a contiguous `f64` slice view for `obj[row_idx]`.
#[no_mangle]
pub extern "C" fn spid3r_list2_row_view_f64(
    obj: *const ValueV2,
    row_idx: i64,
    out: *mut ListView,
) -> i8 {
    write_list2_row_view(obj, row_idx, out, collections::VecData::ensure_dense_f64)
}

/// Phase 4 (`P4-2`): gather contiguous column elements `obj[start_row + r][col_idx]`
/// (`0 <= r < count`) into `dst` so inner loops read a dense stack slice.
#[no_mangle]
pub extern "C" fn spid3r_list2_col_gather_i64(
    obj: *const ValueV2,
    col_idx: i64,
    start_row: i64,
    count: i64,
    dst: *mut i64,
) -> i8 {
    if obj.is_null()
        || dst.is_null()
        || start_row < 0
        || count < 0
        || crate::value::is_multithreaded()
    {
        return 0;
    }
    let start_u = start_row as usize;
    let count_u = count as usize;
    let Some(end_u) = start_u.checked_add(count_u) else {
        return 0;
    };
    let ov = read_v2(obj);
    let Some(Value::List(outer) | Value::VecDyn(outer)) = deref_heap(ov) else {
        return 0;
    };
    let outer_guard = crate::value::lock_ref(outer);
    if end_u > outer_guard.len() {
        return 0;
    }
    let collections::VecStorage::Any(rows) = outer_guard.storage() else {
        return 0;
    };
    for (r, row_val) in rows[start_u..end_u].iter().enumerate() {
        let (Value::List(inner) | Value::VecDyn(inner)) = row_val else {
            return 0;
        };
        if std::sync::Arc::ptr_eq(outer, inner) {
            return 0;
        }
        let Some(inner_guard) = inner.try_borrow_single_thread() else {
            return 0;
        };
        let collections::VecStorage::Int(v) = inner_guard.storage() else {
            return 0;
        };
        let rc = if col_idx < 0 {
            v.len() as i64 + col_idx
        } else {
            col_idx
        };
        if rc < 0 || (rc as usize) >= v.len() {
            return 0;
        }
        // SAFETY: `dst` points to a caller buffer with space for `count` `i64` elements (`r < count`).
        unsafe {
            *dst.add(r) = v[rc as usize];
        }
    }
    1
}

/// Phase 4 (`P4-2`): gather contiguous float column elements `obj[start_row + r][col_idx]`.
#[no_mangle]
pub extern "C" fn spid3r_list2_col_gather_f64(
    obj: *const ValueV2,
    col_idx: i64,
    start_row: i64,
    count: i64,
    dst: *mut f64,
) -> i8 {
    if obj.is_null()
        || dst.is_null()
        || start_row < 0
        || count < 0
        || crate::value::is_multithreaded()
    {
        return 0;
    }
    let start_u = start_row as usize;
    let count_u = count as usize;
    let Some(end_u) = start_u.checked_add(count_u) else {
        return 0;
    };
    let ov = read_v2(obj);
    let Some(Value::List(outer) | Value::VecDyn(outer)) = deref_heap(ov) else {
        return 0;
    };
    let outer_guard = crate::value::lock_ref(outer);
    if end_u > outer_guard.len() {
        return 0;
    }
    let collections::VecStorage::Any(rows) = outer_guard.storage() else {
        return 0;
    };
    for (r, row_val) in rows[start_u..end_u].iter().enumerate() {
        let (Value::List(inner) | Value::VecDyn(inner)) = row_val else {
            return 0;
        };
        if std::sync::Arc::ptr_eq(outer, inner) {
            return 0;
        }
        let Some(inner_guard) = inner.try_borrow_single_thread() else {
            return 0;
        };
        let val = match inner_guard.storage() {
            collections::VecStorage::Float(v) => {
                let rc = if col_idx < 0 {
                    v.len() as i64 + col_idx
                } else {
                    col_idx
                };
                if rc < 0 || (rc as usize) >= v.len() {
                    return 0;
                }
                v[rc as usize]
            }
            collections::VecStorage::Int(v) => {
                let rc = if col_idx < 0 {
                    v.len() as i64 + col_idx
                } else {
                    col_idx
                };
                if rc < 0 || (rc as usize) >= v.len() {
                    return 0;
                }
                v[rc as usize] as f64
            }
            _ => return 0,
        };
        // SAFETY: `dst` points to a caller buffer with space for `count` `f64` elements (`r < count`).
        unsafe {
            *dst.add(r) = val;
        }
    }
    1
}

/// Phase 4 (`P4-3`): obtain a mutable contiguous `i64` slice view into a homogeneous
/// integer list, bumping `data_gen` so cached dense views stay coherent.
#[no_mangle]
pub extern "C" fn spid3r_list_view_mut_i64(obj: *const ValueV2, out: *mut ListView) -> i8 {
    if out.is_null() || obj.is_null() || crate::value::is_multithreaded() {
        return 0;
    }
    let ov = read_v2(obj);
    if let Some(Value::List(d) | Value::VecDyn(d)) = deref_heap(ov) {
        let mut guard = crate::value::lock_ref(d);
        let raw = match guard.storage_mut() {
            collections::VecStorage::Int(v) => i64::try_from(v.len())
                .ok()
                .map(|len_i64| (v.as_mut_ptr() as *const c_void, len_i64)),
            _ => None,
        };
        if let Some((ptr, len_i64)) = raw {
            guard.bump_data();
            let gen = guard.generation();
            // SAFETY: caller provides a valid stack-allocated `ListView` destination.
            unsafe {
                out.write(ListView {
                    ptr,
                    len: len_i64,
                    gen,
                });
            }
            return 1;
        }
    }
    0
}

/// Phase 4 (`P4-3`): obtain a mutable contiguous `f64` slice view into a homogeneous
/// float list, bumping `data_gen`.
#[no_mangle]
pub extern "C" fn spid3r_list_view_mut_f64(obj: *const ValueV2, out: *mut ListView) -> i8 {
    if out.is_null() || obj.is_null() || crate::value::is_multithreaded() {
        return 0;
    }
    let ov = read_v2(obj);
    if let Some(Value::List(d) | Value::VecDyn(d)) = deref_heap(ov) {
        let mut guard = crate::value::lock_ref(d);
        let raw = match guard.storage_mut() {
            collections::VecStorage::Float(v) => i64::try_from(v.len())
                .ok()
                .map(|len_i64| (v.as_mut_ptr() as *const c_void, len_i64)),
            _ => None,
        };
        if let Some((ptr, len_i64)) = raw {
            guard.bump_data();
            let gen = guard.generation();
            // SAFETY: caller provides a valid stack-allocated `ListView` destination.
            unsafe {
                out.write(ListView {
                    ptr,
                    len: len_i64,
                    gen,
                });
            }
            return 1;
        }
    }
    0
}

/// Borrowed dense view into an all-SSO-keyed, all-int-valued `MapData` for
/// hoisted AOT lookup loops.
#[repr(C)]
pub struct MapViewSsoI64 {
    pub slots: *const collections::DenseSsoI64Slot,
    pub mask: u64,
}

/// Populate `out` with an open-addressed SSO+i64 view of `obj` if every entry
/// has a `<= 15`-byte string key and `Value::Int` value. Returns `1` on success
/// or `0` to fall back to the generic loop.
#[no_mangle]
pub extern "C" fn spid3r_map_view_sso_i64(obj: *const ValueV2, out: *mut MapViewSsoI64) -> i8 {
    if out.is_null() || obj.is_null() || crate::value::is_multithreaded() {
        return 0;
    }
    let ov = read_v2(obj);
    if let Some(Value::Map(m)) = deref_heap(ov) {
        let mut guard = crate::value::lock_ref(m);
        if let Some((slots, mask)) = guard.ensure_dense_sso_i64() {
            // SAFETY: caller provides a valid stack-allocated `MapViewSsoI64` destination.
            unsafe {
                out.write(MapViewSsoI64 {
                    slots,
                    mask: mask as u64,
                });
            }
            return 1;
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(v: ValueV2) -> Value {
        v2_to_value(v)
    }

    #[test]
    fn value_makers_roundtrip() {
        let mut out = ValueV2::NULL;
        spid3r_value_int(&mut out, 42);
        assert!(matches!(owned(out), Value::Int(42)));
        spid3r_value_bool(&mut out, 1);
        assert!(matches!(owned(out), Value::Bool(true)));
        spid3r_value_bool(&mut out, 0);
        assert!(matches!(owned(out), Value::Bool(false)));
        spid3r_value_null(&mut out);
        assert!(matches!(owned(out), Value::Null));
        spid3r_value_float(&mut out, 2.5);
        if let Value::Float(f) = owned(out) {
            assert!((f - 2.5).abs() < f64::EPSILON);
        } else {
            panic!("expected a float");
        }
    }

    #[test]
    fn str_is_nul_terminated_safe() {
        let s = CString::new("héllo").unwrap();
        let mut v = ValueV2::NULL;
        spid3r_value_str(&mut v, s.as_ptr() as *const u8, "héllo".len());
        match owned(v) {
            Value::Str(t) => assert_eq!(&*t, "héllo"),
            other => panic!("expected a string, got {:?}", other),
        }
    }

    #[test]
    fn binop_uses_vm_semantics() {
        let a = ValueV2::from_int(7);
        let b = ValueV2::from_int(3);
        let (mut sum, mut quo, mut lt) = (ValueV2::NULL, ValueV2::NULL, ValueV2::NULL);
        spid3r_binop(&mut sum, &a, &b, 0); // Add
        spid3r_binop(&mut quo, &a, &b, 3); // Div
        spid3r_binop(&mut lt, &a, &b, 7); // Lt
        assert!(matches!(owned(sum), Value::Int(10)));
        assert!(matches!(owned(quo), Value::Int(2))); // int division like the VM
        assert!(matches!(owned(lt), Value::Bool(false))); // 7 < 3 is false
    }

    #[test]
    fn binop_string_concat() {
        let (mut a, mut b, mut r) = (ValueV2::NULL, ValueV2::NULL, ValueV2::NULL);
        spid3r_value_str(&mut a, c"ab".as_ptr() as *const u8, 2);
        spid3r_value_str(&mut b, c"cd".as_ptr() as *const u8, 2);
        spid3r_binop(&mut r, &a, &b, 0);
        match owned(r) {
            Value::Str(s) => assert_eq!(&*s, "abcd"),
            other => panic!("expected a string, got {:?}", other),
        }
    }

    #[test]
    fn truthy_matches_vm_rules() {
        let z = ValueV2::from_int(0);
        let one = ValueV2::from_int(1);
        let n = ValueV2::NULL;
        let t = ValueV2::from_bool(true);
        assert_eq!(spid3r_truthy(&z), 0);
        assert_eq!(spid3r_truthy(&one), 1);
        assert_eq!(spid3r_truthy(&n), 0);
        assert_eq!(spid3r_truthy(&t), 1);
    }

    #[test]
    fn globals_set_get_def_exists() {
        rt_init();
        let name = CString::new("__rt_test_g").unwrap();
        let v = ValueV2::from_int(9);
        spid3r_global_set(name.as_ptr(), &v);
        let mut got = ValueV2::NULL;
        spid3r_global_get(&mut got, name.as_ptr());
        assert!(matches!(owned(got), Value::Int(9)));
        assert_ne!(spid3r_global_exists(name.as_ptr()), 0);
        let other = CString::new("__rt_test_absent").unwrap();
        assert_eq!(spid3r_global_exists(other.as_ptr()), 0);
    }

    #[test]
    fn forin_iterates_a_list() {
        let v1 = ValueV2::from_int(1);
        let v2 = ValueV2::from_int(2);
        let v3 = ValueV2::from_int(3);
        let items: [*const ValueV2; 3] = [&v1, &v2, &v3];
        let mut list = ValueV2::NULL;
        spid3r_construct(
            &mut list,
            CString::new("list").unwrap().as_ptr(),
            3,
            items.as_ptr(),
        );
        let it = spid3r_forin_start(&list);
        let mut seen = Vec::new();
        loop {
            let mut next = ValueV2::NULL;
            if spid3r_forin_next(&mut next, it) == 0 {
                break;
            }
            match owned(next) {
                Value::Int(i) => seen.push(i),
                other => panic!("unexpected element {:?}", other),
            }
        }
        spid3r_forin_end(it);
        assert_eq!(seen, vec![1, 2, 3]);
    }

    #[test]
    fn cells_share_mutation() {
        let v1 = ValueV2::from_int(1);
        let v2 = ValueV2::from_int(2);
        let cell = spid3r_cell_new(&v1);
        spid3r_cell_set(cell, &v2);
        let mut out = ValueV2::NULL;
        spid3r_cell_get(&mut out, cell);
        assert!(matches!(owned(out), Value::Int(2)));
        spid3r_cell_release(cell);
    }

    #[test]
    fn closure_env_releases_upvalue_cells_on_drop() {
        let cell = spid3r_cell_new(&ValueV2::from_int(7));
        // SAFETY: `cell` is a live `Arc<UpvalueSlot>` created by `spid3r_cell_new`.
        let weak = unsafe {
            let arc = std::sync::Arc::from_raw(cell);
            let w = std::sync::Arc::downgrade(&arc);
            let _ = std::sync::Arc::into_raw(arc);
            w
        };
        let env = spid3r_env_alloc(1);
        spid3r_env_set_slot(env, 0, cell);
        // Frame releases its ref; closure env still keeps the cell alive.
        spid3r_cell_release(cell);
        assert_eq!(weak.strong_count(), 1);
        unsafe extern "C" fn dummy(
            _out: *mut ValueV2,
            _env: *mut c_void,
            _argc: usize,
            _argv: *const *const ValueV2,
        ) {
        }
        let _cfn = make_fn_inner(c"dummy".as_ptr(), 0, 0, dummy as *const c_void, env);
        // Unrooted `Value::Cfn` slab slot is reclaimed by `sweep_aot_heap_now`,
        // dropping `CompiledFn` -> `drop_closure_env` -> `Arc<UpvalueSlot>`.
        assert_eq!(weak.strong_count(), 1);
        sweep_aot_heap_now();
        assert_eq!(weak.strong_count(), 0);
    }

    #[test]
    fn method_dispatch_on_list_len() {
        let name = CString::new("len").unwrap();
        let v1 = ValueV2::from_int(1);
        let v2 = ValueV2::from_int(2);
        let items: [*const ValueV2; 2] = [&v1, &v2];
        let mut list = ValueV2::NULL;
        spid3r_construct(
            &mut list,
            CString::new("list").unwrap().as_ptr(),
            2,
            items.as_ptr(),
        );
        let mut r = ValueV2::NULL;
        spid3r_method(&mut r, &list, name.as_ptr(), 0, std::ptr::null());
        assert!(matches!(owned(r), Value::Int(2)));
    }

    #[test]
    fn class_registration_and_construction() {
        // SAFETY: AOT runtime trampoline arguments and pointers satisfy the compiled calling-convention invariants.
        unsafe {
            rt_init();
            let mut cls = ValueV2::NULL;
            spid3r_class_register(
                &mut cls,
                CString::new("__RtPoint").unwrap().as_ptr(),
                std::ptr::null(),
            );
            spid3r_class_add_field(&cls, CString::new("x").unwrap().as_ptr(), 1);
            set_probe_ctor(&cls);
            spid3r_global_set(CString::new("__RtPoint").unwrap().as_ptr(), &cls);

            let arg = ValueV2::from_int(77);
            let inst = construct_cinstance(
                match &owned(cls) {
                    Value::CClass(c) => c.clone(),
                    other => panic!("expected a class, got {:?}", other),
                },
                vec![owned(arg)],
            );
            let mut x = ValueV2::NULL;
            spid3r_field_get(&mut x, &inst, CString::new("x").unwrap().as_ptr());
            assert!(matches!(owned(x), Value::Int(77)));
        }
    }

    #[test]
    fn gc_safepoint_sweeps_unreachable_and_preserves_roots() {
        let mut frame = [ValueV2::NULL; 2];
        spid3r_frame_enter(frame.as_ptr(), frame.len());
        // Root one string in frame[0], then allocate 5000 unrooted strings.
        frame[0] = alloc_heap_v2(Value::Str("kept".into()));
        for i in 0..5000 {
            let _ = alloc_heap_v2(Value::Str(format!("tmp-{}", i).into()));
        }
        spid3r_gc_safepoint();
        let remaining = AOT_HEAP.with(|h| h.borrow().live_total);
        assert_eq!(remaining, 1, "only the rooted heap object should survive");
        match owned(frame[0]) {
            Value::Str(s) => assert_eq!(&*s, "kept"),
            other => panic!("expected kept string, got {:?}", other),
        }
        spid3r_frame_exit();
    }

    #[test]
    fn phase2_str_trampolines_ring_and_prehashed_map_get() {
        let mut frame = [ValueV2::NULL; 16];
        spid3r_frame_enter(frame.as_ptr(), frame.len());

        // Short i64 hits inline SSO; big i64 hits TAG_ROPE_ASCII.
        spid3r_str_from_i64(&mut frame[0], 42);
        assert!(frame[0].is_sso());
        assert_eq!(crate::value::display_value(&owned(frame[0])), "42");

        spid3r_str_from_i64(&mut frame[1], i64::MIN);
        assert_eq!(frame[1].tag, ValueV2::TAG_ROPE_ASCII);
        assert_eq!(
            crate::value::display_value(&owned(frame[1])),
            i64::MIN.to_string()
        );

        let lit = b"user:";
        spid3r_str_lit_i64(&mut frame[2], lit.as_ptr(), lit.len(), 123);
        assert!(frame[2].is_sso());
        assert_eq!(crate::value::display_value(&owned(frame[2])), "user:123");

        // > 8 live ropes in ROOT_FRAMES archive evicted epochs cleanly to history.
        let long_lit = b"prefix_longer_than_fifteen:";
        for (i, slot) in frame[3..15].iter_mut().enumerate() {
            spid3r_str_lit_i64(slot, long_lit.as_ptr(), long_lit.len(), i as i64);
            assert_eq!(slot.tag, ValueV2::TAG_ROPE_ASCII);
        }
        for (i, slot) in frame[3..15].iter().enumerate() {
            assert_eq!(
                crate::value::display_value(&owned(*slot)),
                format!("prefix_longer_than_fifteen:{}", i)
            );
        }

        // spid3r_str_build with non-ASCII keeps TAG_ROPE (not TAG_ROPE_ASCII) and preserves UTF-8.
        let p0 = "café:".as_bytes();
        let p1 = b"|suffix_exceeding_sso";
        let parts = [
            StrPart {
                kind: 0,
                a: p0.as_ptr() as usize as u64,
                b: p0.len() as u64,
            },
            StrPart {
                kind: 1,
                a: 77,
                b: 0,
            },
            StrPart {
                kind: 0,
                a: p1.as_ptr() as usize as u64,
                b: p1.len() as u64,
            },
        ];
        spid3r_str_build(&mut frame[15], parts.as_ptr(), parts.len());
        assert_eq!(frame[15].tag, ValueV2::TAG_ROPE);
        assert_eq!(
            crate::value::display_value(&owned(frame[15])),
            "café:77|suffix_exceeding_sso"
        );

        spid3r_frame_exit();

        // Pre-hashed map lookup agrees with direct key lookup.
        let mut mk = ValueV2::NULL;
        let mut mv = ValueV2::NULL;
        spid3r_value_str(&mut mk, b"price".as_ptr(), 5);
        spid3r_value_int(&mut mv, 999);
        let pairs: [*const ValueV2; 2] = [&mk, &mv];
        let mut m = ValueV2::NULL;
        spid3r_construct(
            &mut m,
            CString::new("map").unwrap().as_ptr(),
            2,
            pairs.as_ptr(),
        );
        let mut got = ValueV2::NULL;
        let h = crate::value::collections::fx_hash_str("price");
        assert_eq!(
            spid3r_map_get_str_h(&mut got, &m, b"price".as_ptr(), 5, h),
            0
        );
        assert!(matches!(owned(got), Value::Int(999)));
    }

    /// LB-01 regression: an empty `spid3r_frame_enter(null, 0)` / `spid3r_frame_exit()`
    /// pair must stay strictly balanced and never pop the caller's live frame roots.
    #[test]
    fn lb01_empty_frame_enter_exit_preserves_caller_roots() {
        let mut frame = [ValueV2::NULL; 2];
        let _outer = FrameRootGuard::new(frame.as_ptr(), frame.len());
        let long_lit = b"C:/very/long/root/dir/vendor/pkg_name_12345";
        spid3r_value_str(&mut frame[0], long_lit.as_ptr(), long_lit.len());
        frame[1] = alloc_heap_v2(Value::Str("kept_heap".into()));

        // Simulate a 0-argument callback enter/exit pair.
        spid3r_frame_enter(std::ptr::null(), 0);
        spid3r_frame_exit();

        // Churn > ROPE_RING_LEN ropes and trigger a safepoint sweep; caller roots must survive.
        let mut scratch = ValueV2::NULL;
        for i in 0..(ROPE_RING_LEN as i64 * 4) {
            let s = b"churn_rope_longer_than_fifteen:";
            spid3r_str_lit_i64(&mut scratch, s.as_ptr(), s.len(), i);
        }
        for i in 0..512 {
            let _ = alloc_heap_v2(Value::Str(format!("unrooted-{}", i).into()));
        }
        sweep_aot_heap_now();

        assert_eq!(
            crate::value::display_value(&owned(frame[0])),
            "C:/very/long/root/dir/vendor/pkg_name_12345"
        );
        assert_eq!(crate::value::display_value(&owned(frame[1])), "kept_heap");
    }

    /// LB-01 regression: `str_build_slow_fallback` must root every intermediate
    /// rope/value so >8 long `i64` ropes + non-string operands never trigger a
    /// stale rope reference.
    #[test]
    fn lb01_str_build_slow_fallback_roots_all_parts() {
        let mut frame = [ValueV2::NULL; 2];
        let _outer = FrameRootGuard::new(frame.as_ptr(), frame.len());
        let non_str = ValueV2::from_int(7);
        let mut parts = Vec::new();
        for i in 0..12i64 {
            parts.push(StrPart {
                kind: 1,
                a: (i64::MIN + i + 1) as u64,
                b: 0,
            });
        }
        // Trigger slow fallback with a non-string part at the end (string + int throws
        // cleanly instead of aborting on a stale rope reference).
        parts.push(StrPart {
            kind: 2,
            a: (&non_str as *const ValueV2) as usize as u64,
            b: 0,
        });
        spid3r_str_build(&mut frame[0], parts.as_ptr(), parts.len());
        assert_ne!(
            spid3r_threw(),
            0,
            "string + int in slow fallback should raise a catchable type error, not abort"
        );
        let _ = take_thrown_value();
    }

    unsafe fn set_probe_ctor(cls: *const ValueV2) {
        extern "C" fn ctor(
            out: *mut ValueV2,
            _env: *mut c_void,
            argc: usize,
            argv: *const *const ValueV2,
        ) {
            assert_eq!(argc, 2);
            // SAFETY: index i is strictly less than the caller-supplied count for the valid FFI pointer array.
            unsafe {
                let recv = *argv;
                let arg = *argv.add(1);
                let field = CString::new("x").unwrap();
                spid3r_field_set(recv, field.as_ptr(), arg);
                spid3r_value_null(out);
            }
        }
        let code: extern "C" fn(*mut ValueV2, *mut c_void, usize, *const *const ValueV2) = ctor;
        spid3r_class_set_ctor(cls, 2, 2, code as *const c_void);
    }

    #[test]
    fn gc03_aot_heap_slab_recycles_and_trims_empty_slabs() {
        let mut frame = [ValueV2::NULL; 1];
        spid3r_frame_enter(frame.as_mut_ptr(), frame.len());
        frame[0] = alloc_heap_v2(Value::Str(crate::value::ThinArcStr::from(
            "rooted_long_slab_string",
        )));
        // Burst > 20 slabs worth of unrooted heap values (5120 > 20 * 256).
        for i in 0..5120 {
            let _ = alloc_heap_v2(Value::Str(crate::value::ThinArcStr::from(format!(
                "burst_temp_string_value_{}",
                i
            ))));
        }
        let slabs_before = AOT_HEAP.with(|h| h.borrow().slabs.len());
        assert!(
            slabs_before >= 20,
            "expected >= 20 slabs, got {slabs_before}"
        );

        sweep_aot_heap_now();
        let (live_after, slabs_after) = AOT_HEAP.with(|h| {
            let st = h.borrow();
            (st.live_total, st.slabs.len())
        });
        assert_eq!(live_after, 1, "only the rooted slot must remain live");
        assert!(
            slabs_after <= 17,
            "excess empty slabs must be trimmed after sweep, got {slabs_after}"
        );
        assert_eq!(
            crate::value::display_value(&owned(frame[0])),
            "rooted_long_slab_string"
        );

        // Next allocations reuse free-list slots without allocating new slabs.
        for i in 0..200 {
            let _ = alloc_heap_v2(Value::Str(crate::value::ThinArcStr::from(format!(
                "reused_slot_string_{}",
                i
            ))));
        }
        let slabs_reused = AOT_HEAP.with(|h| h.borrow().slabs.len());
        assert_eq!(
            slabs_reused, slabs_after,
            "free-list reuse must avoid allocating fresh slabs"
        );

        spid3r_frame_exit();
        sweep_aot_heap_now();
        let live_final = AOT_HEAP.with(|h| h.borrow().live_total);
        assert_eq!(live_final, 0, "all slots must be swept once frame exits");
    }

    #[test]
    fn p5_2_bitset_sweep_handles_over_64_roots_without_hashset() {
        let mut frame = [ValueV2::NULL; 128];
        spid3r_frame_enter(frame.as_ptr(), frame.len());
        for (i, slot) in frame.iter_mut().enumerate() {
            *slot = alloc_heap_v2(Value::Str(crate::value::ThinArcStr::from(format!(
                "rooted_over_64_{i}"
            ))));
        }
        // Burst 1024 unrooted values across multiple slabs.
        for i in 0..1024usize {
            let _ = alloc_heap_v2(Value::Str(crate::value::ThinArcStr::from(format!(
                "unrooted_temp_{i}"
            ))));
        }
        sweep_aot_heap_now();
        let st = aot_heap_stats();
        assert_eq!(st.live_slots, 128);
        assert!(st.sweeps >= 1);
        for (i, &val) in frame.iter().enumerate() {
            assert_eq!(
                crate::value::display_value(&owned(val)),
                format!("rooted_over_64_{i}")
            );
        }
        spid3r_frame_exit();
        sweep_aot_heap_now();
        assert_eq!(aot_heap_stats().live_slots, 0);
    }
}
