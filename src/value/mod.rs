//! The Spid3r value model. Reference types are `Arc<Mutex<_>>` so values can
//! cross task boundaries; assignment aliases, `clone()` deep-copies.

use std::any::Any;
#[cfg(not(target_arch = "wasm32"))]
use std::cell::Cell;
use std::cell::UnsafeCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::os::raw::c_void;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::AtomicU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LockResult, Mutex, MutexGuard, PoisonError, TryLockError, TryLockResult};

use crate::ast::{FnProto, Vis};
use crate::environment::Env;

pub mod collections;
pub mod gc;
use crate::value::gc::GcTrace;

const THIN_STR_ASCII_BIT: usize = 1usize << (usize::BITS - 1);
const THIN_STR_LEN_MASK: usize = !THIN_STR_ASCII_BIT;

#[repr(C)]
struct ThinStrHeader {
    strong: std::sync::atomic::AtomicUsize,
    len_and_flags: usize,
}

#[cfg(target_endian = "little")]
#[repr(C)]
#[derive(Copy, Clone)]
struct ThinStrHeapArm {
    ptr: std::ptr::NonNull<ThinStrHeader>,
    #[cfg(target_pointer_width = "32")]
    _pad: u32,
}

/// 8-byte union backing `ThinArcStr` on little-endian targets (`SH-1`):
/// - Heap arm (`len >= 8`): aligned `NonNull<ThinStrHeader>` (align >= 4 on `wasm32`,
///   >= 8 on 64-bit, so byte 0 LSB is always `0`).
/// - Inline SSO arm (`len <= 7`): `inline[0] = ((len as u8) << 1) | 1` (LSB == `1`),
///   `inline[1..1 + len]` holds UTF-8 bytes, trailing bytes are zeroed.
#[cfg(target_endian = "little")]
#[repr(C)]
union ThinStrRepr {
    heap: ThinStrHeapArm,
    inline: [u8; 8],
}

#[cfg(not(target_endian = "little"))]
static EMPTY_THIN_STR: ThinStrHeader = ThinStrHeader {
    strong: std::sync::atomic::AtomicUsize::new(usize::MAX / 2),
    len_and_flags: THIN_STR_ASCII_BIT,
};

/// Compact 8-byte immutable UTF-8 string with 7-byte inline SSO (`SH-1`).
/// Strings of 0..=7 UTF-8 bytes live inline with zero heap allocation and zero
/// atomic refcounting; strings >= 8 bytes store refcount + length + UTF-8 bytes
/// in a single heap allocation while keeping `Value` and `Option<Value>` 16 bytes.
pub struct ThinArcStr {
    #[cfg(target_endian = "little")]
    repr: ThinStrRepr,
    #[cfg(not(target_endian = "little"))]
    ptr: std::ptr::NonNull<ThinStrHeader>,
}

// SAFETY: Heap allocations mutate `ThinStrHeader.strong` only via atomic ops and
// keep their UTF-8 payload immutable for the allocation's lifetime; inline SSO
// bytes are plain `Copy` values with no interior mutability.
unsafe impl Send for ThinArcStr {}
// SAFETY: Same synchronization and immutability invariant as `Send`.
unsafe impl Sync for ThinArcStr {}

#[cfg(target_endian = "little")]
impl ThinArcStr {
    pub const MAX_INLINE_LEN: usize = 7;

    #[inline(always)]
    pub const fn empty() -> Self {
        Self {
            repr: ThinStrRepr {
                inline: [1, 0, 0, 0, 0, 0, 0, 0],
            },
        }
    }

    #[inline(always)]
    fn is_inline(&self) -> bool {
        // SAFETY: Both union arms initialize byte 0; aligned `ThinStrHeader` pointers
        // always have LSB == 0, while inline SSO sets LSB == 1.
        unsafe { (self.repr.inline[0] & 1) != 0 }
    }

    #[inline]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        match (self.is_inline(), other.is_inline()) {
            (true, true) => {
                // SAFETY: Both values are active in the `inline` arm with zeroed trailing bytes.
                unsafe { self.repr.inline == other.repr.inline }
            }
            (false, false) => {
                // SAFETY: Both values are active in the `heap` arm.
                unsafe { self.repr.heap.ptr == other.repr.heap.ptr }
            }
            _ => false,
        }
    }

    #[inline(always)]
    pub fn as_str(&self) -> &str {
        if self.is_inline() {
            // SAFETY: `is_inline()` guarantees `inline` arm is active with length 0..=7
            // and valid UTF-8 bytes stored at `inline[1..1 + len]`.
            unsafe {
                let len = (self.repr.inline[0] >> 1) as usize;
                std::str::from_utf8_unchecked(&self.repr.inline[1..1 + len])
            }
        } else {
            // SAFETY: Non-inline `heap.ptr` points to an initialized `ThinStrHeader`
            // with `strong >= 1` followed by `len` valid UTF-8 bytes.
            unsafe {
                let ptr = self.repr.heap.ptr;
                let hdr = ptr.as_ref();
                let len = hdr.len_and_flags & THIN_STR_LEN_MASK;
                let data = (ptr.as_ptr() as *const u8).add(std::mem::size_of::<ThinStrHeader>());
                std::str::from_utf8_unchecked(std::slice::from_raw_parts(data, len))
            }
        }
    }

    #[inline(always)]
    pub fn is_ascii_fast(&self) -> bool {
        if self.is_inline() {
            // SAFETY: `is_inline()` guarantees `inline` arm is active, `inline[0]` is
            // `((len << 1) | 1) <= 15` (MSB 0), and unused trailing bytes are zeroed.
            let word = u64::from_ne_bytes(unsafe { self.repr.inline });
            (word & 0x8080_8080_8080_8080) == 0
        } else {
            // SAFETY: Non-inline `heap.ptr` points to a live `ThinStrHeader`.
            let hdr = unsafe { self.repr.heap.ptr.as_ref() };
            (hdr.len_and_flags & THIN_STR_ASCII_BIT) != 0
        }
    }

    #[inline(always)]
    pub fn from_ascii_byte(b: u8) -> Self {
        debug_assert!(b < 0x80);
        Self {
            repr: ThinStrRepr {
                inline: [3, b, 0, 0, 0, 0, 0, 0],
            },
        }
    }

    #[inline(always)]
    pub fn from_char(c: char) -> Self {
        if c.is_ascii() {
            return Self::from_ascii_byte(c as u8);
        }
        let mut buf = [0u8; 8];
        let n = c.encode_utf8(&mut buf[1..5]).len();
        buf[0] = ((n as u8) << 1) | 1;
        Self {
            repr: ThinStrRepr { inline: buf },
        }
    }
}

#[cfg(not(target_endian = "little"))]
impl ThinArcStr {
    #[inline]
    pub fn empty() -> Self {
        Self {
            ptr: std::ptr::NonNull::from(&EMPTY_THIN_STR),
        }
    }

    #[inline(always)]
    fn is_empty_static(&self) -> bool {
        std::ptr::eq(self.ptr.as_ptr(), &EMPTY_THIN_STR)
    }

    #[inline]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        self.ptr == other.ptr
    }

    #[inline(always)]
    pub fn as_str(&self) -> &str {
        if self.is_empty_static() {
            return "";
        }
        // SAFETY: Non-empty `self.ptr` points to an initialized `ThinStrHeader`
        // with `strong >= 1` followed by `len` valid UTF-8 bytes.
        unsafe {
            let hdr = self.ptr.as_ref();
            let len = hdr.len_and_flags & THIN_STR_LEN_MASK;
            let data = (self.ptr.as_ptr() as *const u8).add(std::mem::size_of::<ThinStrHeader>());
            std::str::from_utf8_unchecked(std::slice::from_raw_parts(data, len))
        }
    }

    #[inline(always)]
    pub fn is_ascii_fast(&self) -> bool {
        // SAFETY: `self.ptr` always points to a live `ThinStrHeader` (`EMPTY_THIN_STR` or heap).
        let hdr = unsafe { self.ptr.as_ref() };
        (hdr.len_and_flags & THIN_STR_ASCII_BIT) != 0
    }

    #[inline(always)]
    pub fn from_ascii_byte(b: u8) -> Self {
        debug_assert!(b < 0x80);
        let arr = [b];
        // SAFETY: `b < 0x80` is a valid 1-byte UTF-8 string.
        Self::from(unsafe { std::str::from_utf8_unchecked(&arr) })
    }

    #[inline(always)]
    pub fn from_char(c: char) -> Self {
        let mut tmp = [0u8; 4];
        Self::from(c.encode_utf8(&mut tmp) as &str)
    }
}

impl ThinArcStr {
    #[inline(always)]
    pub fn char_len(&self) -> usize {
        if self.is_ascii_fast() {
            self.as_str().len()
        } else {
            self.as_str().chars().count()
        }
    }

    #[inline]
    pub fn char_at(&self, raw: i64) -> Result<char, String> {
        if self.is_ascii_fast() {
            let bytes = self.as_str().as_bytes();
            let len = bytes.len();
            let u = resolve_char_index(raw, len)?;
            return Ok(bytes[u] as char);
        }
        let s = self.as_str();
        if raw >= 0 {
            let target = raw as usize;
            if let Some(ch) = s.chars().nth(target) {
                return Ok(ch);
            }
            let len = s.chars().count();
            return Err(format!("index {} out of bounds for length {}", raw, len));
        }
        // Negative index: `raw == -1` is the last char. Walk from the end
        // (single reverse scan) instead of counting the length then walking
        // forward again; only the error path counts the total length.
        let back = raw.unsigned_abs();
        let nth_from_end = usize::try_from(back.saturating_sub(1)).ok();
        if let Some(k) = nth_from_end {
            if let Some(ch) = s.chars().rev().nth(k) {
                return Ok(ch);
            }
        }
        let len = s.chars().count();
        Err(format!("index {} out of bounds for length {}", raw, len))
    }

    #[inline]
    pub fn index_char_str(&self, raw: i64) -> Result<ThinArcStr, String> {
        if self.is_ascii_fast() {
            let bytes = self.as_str().as_bytes();
            let u = resolve_char_index(raw, bytes.len())?;
            return Ok(ThinArcStr::from_ascii_byte(bytes[u]));
        }
        self.char_at(raw).map(ThinArcStr::from_char)
    }

    #[inline]
    pub fn char_code_at(&self, raw: i64) -> Result<i64, String> {
        if self.is_ascii_fast() {
            let bytes = self.as_str().as_bytes();
            let u = resolve_char_index(raw, bytes.len())?;
            return Ok(bytes[u] as i64);
        }
        self.char_at(raw).map(|c| c as u32 as i64)
    }

    #[cfg(test)]
    #[inline]
    pub fn is_inline_sso(&self) -> bool {
        #[cfg(target_endian = "little")]
        {
            self.is_inline()
        }
        #[cfg(not(target_endian = "little"))]
        {
            self.as_bytes().is_empty()
        }
    }
}

#[inline(always)]
fn resolve_char_index(raw: i64, len: usize) -> Result<usize, String> {
    if raw >= 0 {
        let u = raw as usize;
        if u < len {
            return Ok(u);
        }
    } else {
        let abs = raw.unsigned_abs();
        if abs <= len as u64 {
            return Ok(len - abs as usize);
        }
    }
    Err(format!("index {} out of bounds for length {}", raw, len))
}

impl Default for ThinArcStr {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl Clone for ThinArcStr {
    #[inline]
    fn clone(&self) -> Self {
        #[cfg(target_endian = "little")]
        {
            if self.is_inline() {
                // SAFETY: `is_inline()` guarantees the `inline` arm is active.
                return Self {
                    repr: ThinStrRepr {
                        inline: unsafe { self.repr.inline },
                    },
                };
            }
            // SAFETY: Non-inline `heap.ptr` points to a live allocation whose `strong` >= 1.
            let heap = unsafe { self.repr.heap };
            // SAFETY: `heap.ptr` points to a live `ThinStrHeader`.
            let prev = unsafe { heap.ptr.as_ref().strong.fetch_add(1, Ordering::Relaxed) };
            if prev >= isize::MAX as usize {
                std::process::abort();
            }
            Self {
                repr: ThinStrRepr { heap },
            }
        }
        #[cfg(not(target_endian = "little"))]
        {
            if self.is_empty_static() {
                return Self { ptr: self.ptr };
            }
            // SAFETY: `self.ptr` points to a live allocation whose `strong` refcount >= 1.
            let prev = unsafe { self.ptr.as_ref().strong.fetch_add(1, Ordering::Relaxed) };
            if prev >= isize::MAX as usize {
                std::process::abort();
            }
            Self { ptr: self.ptr }
        }
    }
}

impl Drop for ThinArcStr {
    #[inline]
    fn drop(&mut self) {
        #[cfg(target_endian = "little")]
        {
            if self.is_inline() {
                return;
            }
            // SAFETY: Non-inline `heap.ptr` was allocated via `std::alloc::alloc` in `From<&str>`
            // with `strong >= 1`. Acquire fence synchronizes with prior `Release` drops.
            unsafe {
                let ptr = self.repr.heap.ptr;
                if ptr.as_ref().strong.fetch_sub(1, Ordering::Release) != 1 {
                    return;
                }
                std::sync::atomic::fence(Ordering::Acquire);
                let len = ptr.as_ref().len_and_flags & THIN_STR_LEN_MASK;
                let total = std::mem::size_of::<ThinStrHeader>() + len;
                let layout = std::alloc::Layout::from_size_align_unchecked(
                    total,
                    std::mem::align_of::<ThinStrHeader>(),
                );
                std::alloc::dealloc(ptr.as_ptr() as *mut u8, layout);
                if len >= crate::value::gc::LARGE_ALLOC_THRESHOLD {
                    crate::value::gc::note_large_free(total);
                }
            }
        }
        #[cfg(not(target_endian = "little"))]
        {
            if self.is_empty_static() {
                return;
            }
            // SAFETY: `self.ptr` was allocated via `std::alloc::alloc` in `From<&str>`
            // with `strong >= 1`. Acquire fence synchronizes with prior `Release` drops.
            unsafe {
                if self.ptr.as_ref().strong.fetch_sub(1, Ordering::Release) != 1 {
                    return;
                }
                std::sync::atomic::fence(Ordering::Acquire);
                let len = self.ptr.as_ref().len_and_flags & THIN_STR_LEN_MASK;
                let total = std::mem::size_of::<ThinStrHeader>() + len;
                let layout = std::alloc::Layout::from_size_align_unchecked(
                    total,
                    std::mem::align_of::<ThinStrHeader>(),
                );
                std::alloc::dealloc(self.ptr.as_ptr() as *mut u8, layout);
                if len >= crate::value::gc::LARGE_ALLOC_THRESHOLD {
                    crate::value::gc::note_large_free(total);
                }
            }
        }
    }
}

impl std::ops::Deref for ThinArcStr {
    type Target = str;

    #[inline(always)]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for ThinArcStr {
    #[inline(always)]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::borrow::Borrow<str> for ThinArcStr {
    #[inline(always)]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for ThinArcStr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        #[cfg(target_endian = "little")]
        {
            match (self.is_inline(), other.is_inline()) {
                (true, true) => {
                    // SAFETY: Both values are inline with zeroed unused trailing bytes.
                    unsafe { self.repr.inline == other.repr.inline }
                }
                (false, false) => {
                    // SAFETY: Both values are heap-allocated (`len >= 8`).
                    let same_ptr = unsafe { self.repr.heap.ptr == other.repr.heap.ptr };
                    same_ptr || self.as_str() == other.as_str()
                }
                // Inline strings have len <= 7 while heap strings always have len >= 8.
                _ => false,
            }
        }
        #[cfg(not(target_endian = "little"))]
        {
            self.ptr == other.ptr || self.as_str() == other.as_str()
        }
    }
}

impl Eq for ThinArcStr {}

impl PartialEq<str> for ThinArcStr {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for ThinArcStr {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for ThinArcStr {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialOrd for ThinArcStr {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ThinArcStr {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl std::hash::Hash for ThinArcStr {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl std::fmt::Display for ThinArcStr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.as_str(), f)
    }
}

impl std::fmt::Debug for ThinArcStr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl From<&str> for ThinArcStr {
    #[inline]
    fn from(s: &str) -> Self {
        let len = s.len();
        if len > THIN_STR_LEN_MASK {
            std::process::abort();
        }
        #[cfg(target_endian = "little")]
        if len <= Self::MAX_INLINE_LEN {
            let mut buf = [0u8; 8];
            buf[0] = ((len as u8) << 1) | 1;
            buf[1..1 + len].copy_from_slice(s.as_bytes());
            return Self {
                repr: ThinStrRepr { inline: buf },
            };
        }
        #[cfg(not(target_endian = "little"))]
        if len == 0 {
            return Self::empty();
        }
        let hdr_size = std::mem::size_of::<ThinStrHeader>();
        let total = hdr_size
            .checked_add(len)
            .unwrap_or_else(|| std::process::abort());
        let layout =
            std::alloc::Layout::from_size_align(total, std::mem::align_of::<ThinStrHeader>())
                .unwrap_or_else(|_| std::process::abort());
        // SAFETY: `total > 0` and alignment is a power of two (`align_of::<ThinStrHeader>()`).
        let raw = unsafe { std::alloc::alloc(layout) };
        if raw.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        if len >= crate::value::gc::LARGE_ALLOC_THRESHOLD {
            crate::value::gc::note_large_alloc(total);
        }
        let hdr = raw as *mut ThinStrHeader;
        let len_and_flags = len | if s.is_ascii() { THIN_STR_ASCII_BIT } else { 0 };
        // SAFETY: `raw` is non-null, properly aligned for `ThinStrHeader` (LSB == 0),
        // and sized for `ThinStrHeader` + `len` bytes.
        unsafe {
            hdr.write(ThinStrHeader {
                strong: std::sync::atomic::AtomicUsize::new(1),
                len_and_flags,
            });
            std::ptr::copy_nonoverlapping(s.as_ptr(), raw.add(hdr_size), len);
            #[cfg(target_endian = "little")]
            {
                Self {
                    repr: ThinStrRepr {
                        heap: ThinStrHeapArm {
                            ptr: std::ptr::NonNull::new_unchecked(hdr),
                            #[cfg(target_pointer_width = "32")]
                            _pad: 0,
                        },
                    },
                }
            }
            #[cfg(not(target_endian = "little"))]
            {
                Self {
                    ptr: std::ptr::NonNull::new_unchecked(hdr),
                }
            }
        }
    }
}

impl From<String> for ThinArcStr {
    #[inline]
    fn from(s: String) -> Self {
        Self::from(s.as_str())
    }
}

impl From<&String> for ThinArcStr {
    #[inline]
    fn from(s: &String) -> Self {
        Self::from(s.as_str())
    }
}

impl From<Arc<str>> for ThinArcStr {
    #[inline]
    fn from(s: Arc<str>) -> Self {
        Self::from(s.as_ref())
    }
}

impl From<&Arc<str>> for ThinArcStr {
    #[inline]
    fn from(s: &Arc<str>) -> Self {
        Self::from(s.as_ref())
    }
}

impl From<Box<str>> for ThinArcStr {
    #[inline]
    fn from(s: Box<str>) -> Self {
        Self::from(s.as_ref())
    }
}

impl From<std::borrow::Cow<'_, str>> for ThinArcStr {
    #[inline]
    fn from(s: std::borrow::Cow<'_, str>) -> Self {
        Self::from(s.as_ref())
    }
}

impl From<ThinArcStr> for Arc<str> {
    #[inline]
    fn from(s: ThinArcStr) -> Self {
        Arc::from(s.as_str())
    }
}

/// Process-unique monotonic thread tag for single-threaded `FastMutex` ownership.
/// Saturates at `u32::MAX` (never wraps), forcing any thread past `u32::MAX` onto `mt_lock`.
#[cfg(not(target_arch = "wasm32"))]
static NEXT_TID: AtomicU32 = AtomicU32::new(1);

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    static CUR_TID: Cell<u32> = const { Cell::new(0) };
}

#[cfg(not(target_arch = "wasm32"))]
#[inline(always)]
fn current_tid() -> u32 {
    match CUR_TID.try_with(|c| c.get()) {
        Ok(tid) if tid != 0 => tid,
        Ok(_) => assign_tid_slow(),
        // TLS already torn down during thread exit (`R9-9`): return sentinel so
        // `FastMutex` takes the safe `mt_lock` path instead of panicking.
        Err(_) => u32::MAX,
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cold]
#[inline(never)]
fn assign_tid_slow() -> u32 {
    let mut cur = NEXT_TID.load(Ordering::Relaxed);
    let assigned = loop {
        if cur == u32::MAX {
            break u32::MAX;
        }
        match NEXT_TID.compare_exchange_weak(cur, cur + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break cur,
            Err(next) => cur = next,
        }
    };
    let _ = CUR_TID.try_with(|c| c.set(assigned));
    assigned
}

#[cfg(target_arch = "wasm32")]
#[inline(always)]
const fn current_tid() -> u32 {
    1
}

struct StUnlock<'a>(&'a AtomicBool);

impl Drop for StUnlock<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Container lock that avoids OS/atomic read-modify-write synchronization while
/// `!is_multithreaded()` and accessed from the owning thread, falling back cleanly
/// to `std::sync::Mutex` across `spawn` / cross-thread access.
pub struct FastMutex<T> {
    mt_lock: Mutex<()>,
    owner_tid: u32,
    st_locked: AtomicBool,
    data: UnsafeCell<T>,
}

// SAFETY: Access to `data` is exclusively serialized either by the creating
// thread while `!is_multithreaded()` (guarded against reentrancy by `st_locked`),
// or by `mt_lock` after calling `mark_multithreaded()` and draining any active ST guard.
unsafe impl<T: Send> Send for FastMutex<T> {}
// SAFETY: Same synchronization invariant as `Send`.
unsafe impl<T: Send> Sync for FastMutex<T> {}

pub struct FastMutexGuard<'a, T> {
    cell: &'a FastMutex<T>,
    mt_guard: Option<MutexGuard<'a, ()>>,
}

impl<T> FastMutex<T> {
    #[inline]
    pub fn new(value: T) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        let owner_tid = if SINGLE_THREAD_PROCESS.load(Ordering::Relaxed) {
            0
        } else {
            current_tid()
        };
        #[cfg(target_arch = "wasm32")]
        let owner_tid = 0;
        Self {
            mt_lock: Mutex::new(()),
            owner_tid,
            st_locked: AtomicBool::new(false),
            data: UnsafeCell::new(value),
        }
    }

    /// Lock-free `&T` borrow when standalone single-thread AOT mode is active and
    /// `!st_locked`. Returns `None` otherwise so hot FFI trampolines can keep a
    /// zero-closure leaf fast path and outline the general lock path.
    #[inline(always)]
    pub fn try_borrow_single_thread(&self) -> Option<&T> {
        #[cfg(not(target_arch = "wasm32"))]
        if SINGLE_THREAD_PROCESS.load(Ordering::Relaxed) && !self.st_locked.load(Ordering::Relaxed)
        {
            // SAFETY: `SINGLE_THREAD_PROCESS` is only enabled by standalone AOT
            // `spid3r_rt_start*` before any thread exists and cleared by
            // `mark_multithreaded()` before spawning any thread; `!st_locked`
            // guarantees no active mutable borrow on this single thread.
            return Some(unsafe { &*self.data.get() });
        }
        #[cfg(target_arch = "wasm32")]
        if !self.st_locked.load(Ordering::Relaxed) {
            // SAFETY: wasm32 target is single-threaded and `!st_locked` guarantees
            // no overlapping mutable borrow.
            return Some(unsafe { &*self.data.get() });
        }
        None
    }

    /// Lock-free `&mut T` access for strictly non-reentrant leaf updates (such as
    /// overwriting a scalar field with a scalar value where no `Drop`, allocation,
    /// or Spid3r callback can occur) in standalone single-thread AOT mode (`AOT-1`).
    #[inline(always)]
    pub fn try_with_mut_nonreentrant_single_thread<R>(
        &self,
        f: impl FnOnce(&mut T) -> R,
    ) -> Option<R> {
        #[cfg(not(target_arch = "wasm32"))]
        if SINGLE_THREAD_PROCESS.load(Ordering::Relaxed) && !self.st_locked.load(Ordering::Relaxed)
        {
            // SAFETY: `SINGLE_THREAD_PROCESS` guarantees no other threads exist,
            // `!st_locked` guarantees no active borrow on this thread, and `f` is a
            // leaf non-reentrant closure that cannot invoke user code or drop containers.
            return Some(f(unsafe { &mut *self.data.get() }));
        }
        #[cfg(target_arch = "wasm32")]
        if !self.st_locked.load(Ordering::Relaxed) {
            // SAFETY: wasm32 is single-threaded, `!st_locked` guarantees no active
            // borrow, and `f` is non-reentrant.
            return Some(f(unsafe { &mut *self.data.get() }));
        }
        None
    }

    #[inline(always)]
    pub fn with_ref<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        #[cfg(not(target_arch = "wasm32"))]
        if SINGLE_THREAD_PROCESS.load(Ordering::Relaxed) && !self.st_locked.load(Ordering::Relaxed)
        {
            // SAFETY: `SINGLE_THREAD_PROCESS` is only enabled by standalone AOT
            // `spid3r_rt_start*` before any thread exists and cleared by
            // `mark_multithreaded()` before spawning any thread; `!st_locked`
            // guarantees no active mutable borrow on this single thread.
            return f(unsafe { &*self.data.get() });
        }
        #[cfg(target_arch = "wasm32")]
        if !self.st_locked.load(Ordering::Relaxed) {
            // SAFETY: wasm32 target is single-threaded and `!st_locked` guarantees
            // no overlapping mutable borrow.
            return f(unsafe { &*self.data.get() });
        }
        self.with_ref_slow(f)
    }

    #[cold]
    #[inline(never)]
    fn with_ref_slow<R>(&self, f: impl FnOnce(&T) -> R) -> R {
        if !is_multithreaded()
            && self.owner_tid == current_tid()
            && self.owner_tid != u32::MAX
            && !self.st_locked.load(Ordering::Relaxed)
        {
            self.st_locked.store(true, Ordering::Relaxed);
            let _unlock = StUnlock(&self.st_locked);
            // SAFETY: `!is_multithreaded()` and `owner_tid == current_tid()` guarantee
            // single-thread access, and `!st_locked` ensures no overlapping active borrow.
            return f(unsafe { &*self.data.get() });
        }
        let guard = self.lock_slow().unwrap_or_else(|e| e.into_inner());
        f(&*guard)
    }

    #[inline(always)]
    pub fn lock(&self) -> LockResult<FastMutexGuard<'_, T>> {
        #[cfg(not(target_arch = "wasm32"))]
        if SINGLE_THREAD_PROCESS.load(Ordering::Relaxed) && !self.st_locked.load(Ordering::Relaxed)
        {
            self.st_locked.store(true, Ordering::Relaxed);
            return Ok(FastMutexGuard {
                cell: self,
                mt_guard: None,
            });
        }
        if !is_multithreaded()
            && self.owner_tid == current_tid()
            && self.owner_tid != u32::MAX
            && !self.st_locked.load(Ordering::Relaxed)
        {
            self.st_locked.store(true, Ordering::Relaxed);
            return Ok(FastMutexGuard {
                cell: self,
                mt_guard: None,
            });
        }
        self.lock_slow()
    }

    /// Mutable borrow helper with zero-TLS single-thread fast path (`SH-4`),
    /// avoiding `FastMutexGuard` construction on non-reentrant leaf mutations.
    #[inline(always)]
    pub fn with_mut<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        #[cfg(not(target_arch = "wasm32"))]
        if SINGLE_THREAD_PROCESS.load(Ordering::Relaxed) && !self.st_locked.load(Ordering::Relaxed)
        {
            self.st_locked.store(true, Ordering::Relaxed);
            let _unlock = StUnlock(&self.st_locked);
            // SAFETY: `SINGLE_THREAD_PROCESS` guarantees no other threads exist and
            // `st_locked` guards against reentrant borrows on this thread.
            return f(unsafe { &mut *self.data.get() });
        }
        #[cfg(target_arch = "wasm32")]
        if !self.st_locked.load(Ordering::Relaxed) {
            self.st_locked.store(true, Ordering::Relaxed);
            let _unlock = StUnlock(&self.st_locked);
            // SAFETY: wasm32 is single-threaded and `st_locked` guards against reentrancy.
            return f(unsafe { &mut *self.data.get() });
        }
        let mut guard = self.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut *guard)
    }

    #[cold]
    #[inline(never)]
    fn lock_slow(&self) -> LockResult<FastMutexGuard<'_, T>> {
        if !is_multithreaded() && self.owner_tid != current_tid() {
            mark_multithreaded();
        }
        match self.mt_lock.lock() {
            Ok(g) => {
                while self.st_locked.load(Ordering::Acquire) {
                    std::hint::spin_loop();
                }
                Ok(FastMutexGuard {
                    cell: self,
                    mt_guard: Some(g),
                })
            }
            Err(poisoned) => {
                let g = poisoned.into_inner();
                while self.st_locked.load(Ordering::Acquire) {
                    std::hint::spin_loop();
                }
                Err(PoisonError::new(FastMutexGuard {
                    cell: self,
                    mt_guard: Some(g),
                }))
            }
        }
    }

    #[inline(always)]
    pub fn try_lock(&self) -> TryLockResult<FastMutexGuard<'_, T>> {
        #[cfg(not(target_arch = "wasm32"))]
        if SINGLE_THREAD_PROCESS.load(Ordering::Relaxed) {
            if self.st_locked.load(Ordering::Relaxed) {
                return Err(TryLockError::WouldBlock);
            }
            self.st_locked.store(true, Ordering::Relaxed);
            return Ok(FastMutexGuard {
                cell: self,
                mt_guard: None,
            });
        }
        if !is_multithreaded() && self.owner_tid == current_tid() && self.owner_tid != u32::MAX {
            if self.st_locked.load(Ordering::Relaxed) {
                return Err(TryLockError::WouldBlock);
            }
            self.st_locked.store(true, Ordering::Relaxed);
            return Ok(FastMutexGuard {
                cell: self,
                mt_guard: None,
            });
        }
        self.try_lock_slow()
    }

    #[cold]
    #[inline(never)]
    fn try_lock_slow(&self) -> TryLockResult<FastMutexGuard<'_, T>> {
        if !is_multithreaded() && self.owner_tid != current_tid() {
            mark_multithreaded();
        }
        match self.mt_lock.try_lock() {
            Ok(g) => {
                if self.st_locked.load(Ordering::Acquire) {
                    drop(g);
                    return Err(TryLockError::WouldBlock);
                }
                Ok(FastMutexGuard {
                    cell: self,
                    mt_guard: Some(g),
                })
            }
            Err(TryLockError::WouldBlock) => Err(TryLockError::WouldBlock),
            Err(TryLockError::Poisoned(poisoned)) => {
                let g = poisoned.into_inner();
                if self.st_locked.load(Ordering::Acquire) {
                    drop(g);
                    return Err(TryLockError::WouldBlock);
                }
                Err(TryLockError::Poisoned(PoisonError::new(FastMutexGuard {
                    cell: self,
                    mt_guard: Some(g),
                })))
            }
        }
    }

    pub fn into_inner(self) -> std::sync::LockResult<T> {
        Ok(self.data.into_inner())
    }

    pub fn get_mut(&mut self) -> std::sync::LockResult<&mut T> {
        Ok(self.data.get_mut())
    }

    #[inline]
    pub fn reset_owner_tid(&mut self) {
        self.owner_tid = current_tid();
        *self.st_locked.get_mut() = false;
    }
}

impl<T: Default> Default for FastMutex<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for FastMutex<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.try_lock() {
            Ok(g) => f.debug_struct("FastMutex").field("data", &*g).finish(),
            Err(_) => f
                .debug_struct("FastMutex")
                .field("data", &"<locked>")
                .finish(),
        }
    }
}

impl<T> std::ops::Deref for FastMutexGuard<'_, T> {
    type Target = T;
    #[inline(always)]
    fn deref(&self) -> &T {
        // SAFETY: Guard uniquely holds either ST lock or MT mutex after draining ST.
        unsafe { &*self.cell.data.get() }
    }
}

impl<T> std::ops::DerefMut for FastMutexGuard<'_, T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: Guard uniquely holds either ST lock or MT mutex after draining ST.
        unsafe { &mut *self.cell.data.get() }
    }
}

impl<T> Drop for FastMutexGuard<'_, T> {
    #[inline(always)]
    fn drop(&mut self) {
        if self.mt_guard.is_none() {
            self.cell.st_locked.store(false, Ordering::Release);
        }
    }
}

pub type Ref<T> = Arc<FastMutex<T>>;

/// Flipped permanently to `true` when the first background task is spawned
/// (`Scheduler::spawn_job` / `spid3r_spawn`). While `false`, the process is
/// single-threaded and `FastMutex` uses its lock-free thread-local fast path.
#[cfg(not(target_arch = "wasm32"))]
static MULTITHREADED_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set to `true` at AOT binary entry (`spid3r_rt_start*`) while no background
/// threads exist, and cleared permanently by `mark_multithreaded()` before any
/// thread is spawned. Enables lock-free leaf reads without `current_tid()` / `StUnlock`.
#[cfg(not(target_arch = "wasm32"))]
static SINGLE_THREAD_PROCESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Enable the standalone AOT single-thread fast path if no background threads exist.
#[cfg(not(target_arch = "wasm32"))]
#[inline]
pub fn enter_single_thread_process() {
    if !is_multithreaded() {
        SINGLE_THREAD_PROCESS.store(true, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(target_arch = "wasm32")]
#[inline]
pub fn enter_single_thread_process() {}

/// Returns `true` while standalone AOT single-thread mode is active.
#[cfg(not(target_arch = "wasm32"))]
#[inline(always)]
pub fn is_single_thread_process() -> bool {
    SINGLE_THREAD_PROCESS.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(target_arch = "wasm32")]
#[inline(always)]
pub const fn is_single_thread_process() -> bool {
    true
}

/// Permanently mark the process as multithreaded.
#[cfg(not(target_arch = "wasm32"))]
#[inline]
pub fn mark_multithreaded() {
    SINGLE_THREAD_PROCESS.store(false, std::sync::atomic::Ordering::Release);
    MULTITHREADED_ACTIVE.store(true, std::sync::atomic::Ordering::Release);
    crate::value::gc::flush_local_registry();
}

/// Permanently mark the process as multithreaded (no-op on single-threaded `wasm32`).
#[cfg(target_arch = "wasm32")]
#[inline]
pub fn mark_multithreaded() {}

/// Returns `true` once any background task has been spawned.
#[cfg(not(target_arch = "wasm32"))]
#[inline(always)]
pub fn is_multithreaded() -> bool {
    MULTITHREADED_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Returns `false` unconditionally on single-threaded `wasm32-unknown-unknown`
/// so LLVM constant-folds every multithreaded branch out (Track 6 WASM-1).
#[cfg(target_arch = "wasm32")]
#[inline]
pub const fn is_multithreaded() -> bool {
    false
}

/// Lock a `Ref<T>` (`Arc<FastMutex<T>>`), using the lock-free fast path while single-threaded.
#[inline(always)]
pub fn lock_ref<T>(r: &Ref<T>) -> FastMutexGuard<'_, T> {
    r.lock().unwrap_or_else(|e| e.into_inner())
}

/// Read a `Ref<T>` (`Arc<FastMutex<T>>`) in place without constructing a guard on the
/// single-threaded or uniquely-owned fast path (non-reentrant read-only callers only).
#[inline(always)]
pub fn with_ref<T, R>(r: &Ref<T>, f: impl FnOnce(&T) -> R) -> R {
    if Arc::strong_count(r) == 1 && Arc::weak_count(r) == 0 && !r.st_locked.load(Ordering::Relaxed)
    {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: `strong_count == 1 && weak_count == 0` paired with the Acquire
        // fence proves this thread holds the sole reference in the process (no
        // other `Arc` or upgradeable `Weak` exists), and `!st_locked` proves no
        // active `&mut` borrow on this thread.
        return f(unsafe { &*r.data.get() });
    }
    r.with_ref(f)
}

/// Mutate a `Ref<T>` (`Arc<FastMutex<T>>`) lock-free when uniquely owned
/// (`strong_count == 1 && weak_count == 0` and not reentrantly borrowed),
/// even in multithreaded servers (`COMP-02` escape analysis fast path).
/// Automatically falls back to `FastMutex::with_mut` if dynamically aliased
/// or tracked by the cycle GC (`weak_count > 0`).
#[inline(always)]
pub fn with_mut_exclusive<T, R>(r: &Ref<T>, f: impl FnOnce(&mut T) -> R) -> R {
    if Arc::strong_count(r) == 1 && Arc::weak_count(r) == 0 && !r.st_locked.load(Ordering::Relaxed)
    {
        std::sync::atomic::fence(Ordering::Acquire);
        r.st_locked.store(true, Ordering::Relaxed);
        let _unlock = StUnlock(&r.st_locked);
        // SAFETY: `strong_count == 1 && weak_count == 0` paired with the Acquire
        // fence proves this thread holds the sole reference in the process (no
        // other `Arc` or upgradeable `Weak` exists), and `st_locked` guards
        // against reentrant borrows on this thread.
        return f(unsafe { &mut *r.data.get() });
    }
    r.with_mut(f)
}

pub fn new_ref<T: gc::GcTrace + Send + 'static>(v: T) -> Ref<T> {
    gc::track(Arc::new(FastMutex::new(v)))
}

/// Allocate a cell for a guaranteed-acyclic leaf container (`Bytes`, numeric
/// `Vector`, numeric `Matrix`, `Trie`). Skips the cycle-GC registry entirely
/// unless `runtime.memory_limit_mb` is armed (in which case registry accounting
/// preserves strict heap-cap enforcement, V6/V7) (`GC-01`).
#[inline]
pub fn new_acyclic_ref<T: gc::GcTrace + Send + 'static>(v: T) -> Ref<T> {
    let cell = Arc::new(FastMutex::new(v));
    if crate::budget::active_mem_cap_mb() > 0 {
        gc::track(cell)
    } else {
        cell
    }
}

pub fn new_untracked_ref<T>(v: T) -> Ref<T> {
    Arc::new(FastMutex::new(v))
}

/// A captured variable for the bytecode VM: a heap cell shared by an open
/// closure and its defining frame.
pub type UpvalueCell = Arc<FastMutex<Value>>;

impl GcTrace for Value {
    /// A capture cell (`new_ref::<Value>`) holds exactly one value: emit it so
    /// the collector sees `upvalue cell -> captured value` edges. Without
    /// this, a cell holding a container pins it as an external root forever,
    /// and the `VmFunc -> cell -> VFunc(same VmFunc)` recursion cycle of a
    /// nested named function is invisible to the collector (the VM mirror of
    /// audit A-13).
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        f(self);
    }
    /// The sweep's cycle-breaker: emptying the cell drops the `VFunc` Arc
    /// inside it, which drops the closure, which drops its `upvalues` vec,
    /// which drops the remaining cells of the island.
    fn gc_clear(&mut self) {
        *self = Value::Null;
    }
    fn gc_weak_mut(weak: std::sync::Weak<FastMutex<Self>>) -> gc::GcWeak {
        gc::GcWeak::Cell(weak)
    }
}

/// A function compiled to bytecode. `upvalues` holds the upvalue *cells*
/// captured from the enclosing frame (read via `OpGetUpvalue`); `own_upvalues`
/// is how many upvalue cells this function must allocate for its *own* captured
/// locals when it is called. The chunk is shared by `Arc`: every closure
/// created from the same prototype reuses the same bytecode.
#[derive(Clone)]
pub struct VmFunc {
    pub name: Option<String>,
    pub arity: usize,
    /// Smallest accepted argument count (trailing constant defaults).
    pub min_arity: usize,
    /// Baked constant defaults for the trailing `defaults.len()` parameters.
    pub defaults: Vec<Value>,
    pub is_async: bool,
    pub chunk: std::sync::Arc<crate::vm::bytecode::Chunk>,
    pub upvalues: Vec<UpvalueCell>,
    pub own_upvalues: u8,
    /// The globals map this function was defined in. A module's functions
    /// resolve names against their own module scope, so two modules may
    /// export the same function name without one shadowing the other.
    /// `None` on prototypes built before the VM fills it in (the compiler's
    /// and the bytecode reader's paths); the VM then uses its current map.
    pub globals: Option<Ref<HashMap<String, Value>>>,
    /// Local names and live ranges, for the debugger. Empty for a function
    /// that came from a `.matrixc` artifact (the format carries no source).
    pub debug_locals: Vec<crate::vm::bytecode::DebugLocal>,
}

/// A class compiled to bytecode. Mirrors `ClassData` but methods are `VmFunc`.
pub struct VmClass {
    /// Monotonic unique class identity for ABA-free PIC matching (`VM-4`).
    pub id: u64,
    pub name: String,
    pub parent: Option<Arc<VmClass>>,
    pub fields: Vec<(String, Vis)>,
    /// Every instance lays its fields out as slots indexed by the flattened
    /// inheritance chain, parents first; a name shadowed by a subclass keeps
    /// its outermost slot, which is where the old per-instance map kept the
    /// value too (parents inserted first, overwritten in place by the child's
    /// insert). `slot_names[i]` names `slots[i]`; `slot_index` maps a field
    /// name to its slot. Derived once per class, so a field read is a map
    /// lookup plus a `Vec` index, and an instance costs one `Vec<Value>`
    /// instead of a `HashMap` with a freshly cloned `String` key per field.
    pub slot_names: Vec<String>,
    pub slot_index: std::collections::HashMap<String, usize>,
    pub methods: std::collections::HashMap<String, (Vis, Arc<VmFunc>)>,
    /// MRO-flattened method lookup table (child overrides parent) (`VM-4`).
    pub flat_methods: collections::FxHashMap<String, (Vis, Arc<VmFunc>)>,
    pub ctor: Option<Arc<VmFunc>>,
}

static NEXT_VM_CLASS_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl VmClass {
    /// The one way to build a `VmClass`: the slot tables must agree with
    /// `parent` and `fields`, so they are derived here instead of at each of
    /// the construction sites (`Object`, the bytecode reader, the tree-bridge).
    pub fn build(
        name: String,
        parent: Option<Arc<VmClass>>,
        fields: Vec<(String, Vis)>,
        methods: std::collections::HashMap<String, (Vis, Arc<VmFunc>)>,
        ctor: Option<Arc<VmFunc>>,
    ) -> Arc<VmClass> {
        let id = NEXT_VM_CLASS_ID.fetch_add(1, Ordering::Relaxed);
        let mut slot_names: Vec<String> = Vec::new();
        let mut slot_index: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        let mut flat_methods: collections::FxHashMap<String, (Vis, Arc<VmFunc>)> =
            Default::default();
        if let Some(p) = &parent {
            slot_names.extend(p.slot_names.iter().cloned());
            for (i, n) in slot_names.iter().enumerate() {
                slot_index.insert(n.clone(), i);
            }
            flat_methods.extend(
                p.flat_methods
                    .iter()
                    .map(|(k, (vis, f))| (k.clone(), (*vis, f.clone()))),
            );
        }
        for (n, _) in &fields {
            // A shadowed name keeps its outermost slot: the instance holds one
            // value per name, so re-declaring it must not mint a second slot
            // (nor, as the first draft did by overwriting through `insert`,
            // point the name past the end of `slot_names` — the unoptimized
            // VM caught that as an out-of-bounds `FieldSet`).
            if slot_index.contains_key(n) {
                continue;
            }
            slot_index.insert(n.clone(), slot_names.len());
            slot_names.push(n.clone());
        }
        for (mname, (vis, f)) in &methods {
            flat_methods.insert(mname.clone(), (*vis, f.clone()));
        }
        // A-13 (VM side): the class is a registry cell so its method cells are
        // traversable, mirroring `new_class` for the tree's `ClassData`.
        gc::track_immutable(Arc::new(VmClass {
            id,
            name,
            parent,
            fields,
            slot_names,
            slot_index,
            methods,
            flat_methods,
            ctor,
        }))
    }
}

/// An instance of a bytecode class. Mirrors `InstanceData` but the class is a
/// `VmClass`. Field layout comes from the class: `slots[i]` holds
/// `class.slot_names[i]`.
pub struct VmInstanceData {
    pub class: Arc<VmClass>,
    pub slots: Vec<Value>,
}

impl Drop for VmInstanceData {
    fn drop(&mut self) {
        // A-17: same iterative teardown as `InstanceData` — `class Node { next
        // }` chains recurse once per link if the slots are dropped in place.
        crate::value::collections::drop_iteratively(std::mem::take(&mut self.slots));
    }
}

impl GcTrace for VmFunc {
    /// The VM mirror of `FunctionData`'s A-13 treatment: a closure is a
    /// registry cell whose non-`Value` children are its upvalue cells (each a
    /// tracked `new_ref::<Value>` cell) and whose `Value` children are its
    /// baked defaults. A nested named function captures its own name through
    /// one of those cells, so the `VmFunc -> cell -> VFunc(same VmFunc)`
    /// recursion cycle is collectible only when BOTH endpoints are visible to
    /// the registry.
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in &self.defaults {
            f(v);
        }
    }
    fn gc_trace_cells(&self, f: &mut dyn FnMut(usize)) {
        for c in &self.upvalues {
            f(Arc::as_ptr(c) as *const () as usize);
        }
    }
    /// Empty on purpose (registered via `track_immutable`, which never
    /// clears): the cycle breaks from the capture-cell side, whose `gc_clear`
    /// drops the `VFunc` Arc holding this closure.
    fn gc_clear(&mut self) {}
    fn gc_weak_immut(weak: std::sync::Weak<Self>) -> gc::GcWeak {
        gc::GcWeak::VmFunc(weak)
    }
}

impl GcTrace for VmClass {
    /// The VM mirror of `ClassData`'s A-13 treatment: methods and the ctor are
    /// closure cells, the parent is a class cell.
    fn gc_trace(&self, _f: &mut dyn FnMut(&Value)) {}
    fn gc_trace_cells(&self, f: &mut dyn FnMut(usize)) {
        for (_, fd) in self.methods.values() {
            f(Arc::as_ptr(fd) as *const () as usize);
        }
        if let Some(c) = &self.ctor {
            f(Arc::as_ptr(c) as *const () as usize);
        }
        if let Some(p) = &self.parent {
            f(Arc::as_ptr(p) as *const () as usize);
        }
    }
    /// Empty on purpose: the class is reclaimed when its last reference
    /// outside the registry drops.
    fn gc_clear(&mut self) {}
    fn gc_weak_immut(weak: std::sync::Weak<Self>) -> gc::GcWeak {
        gc::GcWeak::VmClass(weak)
    }
}

/// Keys allowed by `map`, `set`, `bag`, `hash_table`, and graph node ids:
/// null, bool, int, string. Floats are rejected on purpose.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MapKey {
    Null,
    Bool(bool),
    Int(i64),
    Str(crate::value::collections::intern::KeyStr),
}

impl MapKey {
    pub fn display(&self) -> String {
        match self {
            MapKey::Null => "null".to_string(),
            MapKey::Bool(b) => b.to_string(),
            MapKey::Int(i) => i.to_string(),
            MapKey::Str(s) => s.as_str().to_string(),
        }
    }
}

#[inline]
pub fn as_map_key(v: &Value) -> Result<MapKey, String> {
    match v {
        Value::Null => Ok(MapKey::Null),
        Value::Bool(b) => Ok(MapKey::Bool(*b)),
        Value::Int(i) => Ok(MapKey::Int(*i)),
        Value::Str(s) => Ok(MapKey::Str(
            crate::value::collections::intern::KeyStr::from_thin_str_ref(s),
        )),
        other => Err(format!(
            "{} is not a valid key; keys must be null, bool, int, or string",
            type_name(other)
        )),
    }
}

#[inline]
pub fn key_to_value(k: &MapKey) -> Value {
    match k {
        MapKey::Null => Value::Null,
        MapKey::Bool(b) => Value::Bool(*b),
        MapKey::Int(i) => Value::Int(*i),
        MapKey::Str(s) => Value::Str(s.to_thin_arc_str()),
    }
}

/// A user-defined function: its AST prototype plus the environment it closed
/// over. Closures capture the defining scope, same as the reference runner.
pub struct FunctionData {
    pub proto: FnProto,
    pub env: Env,
}

impl GcTrace for FunctionData {
    /// A closure's only non-`Value` child is its captured environment
    /// (audit A-13): `env -> closure -> env` is the cycle being collected.
    /// `gc_trace`/`gc_clear` are empty on purpose: the prototype holds no
    /// values, and the cycle is broken from the environment's side (clearing
    /// its vars drops the last Arcs, which reclaims this cell naturally).
    fn gc_trace_cells(&self, f: &mut dyn FnMut(usize)) {
        f(Arc::as_ptr(&self.env) as *const () as usize);
    }
    fn gc_trace(&self, _f: &mut dyn FnMut(&Value)) {}
    fn gc_clear(&mut self) {}
    fn gc_weak_immut(weak: std::sync::Weak<Self>) -> gc::GcWeak {
        gc::GcWeak::Function(weak)
    }
}

/// Construct a **tracked** closure. The single sanctioned way to build a
/// `FunctionData`: an unregistered closure cell cannot be traversed, which
/// would turn the closure's environment into a phantom root (a leak) or, with
/// a partially-tracked graph, risk sweeping live memory.
pub fn new_function(proto: crate::ast::FnProto, env: Env) -> Arc<FunctionData> {
    gc::track_immutable(Arc::new(FunctionData { proto, env }))
}

/// Native (Rust) functions exposed to Spid3r.
pub struct NativeFn {
    pub name: &'static str,
    pub func: fn(&NativeCtx, Vec<Value>) -> Result<Value, String>,
}

pub struct NativeCtx {
    pub sched: Arc<crate::sched::Scheduler>,
}

/// A host-registered closure (embedding API): like [`NativeFn`], but carrying
/// Rust state, so a host application can expose its own functionality with
/// captured data. Registered through `spid3r_lang::embed::Engine::register`.
#[derive(Clone)]
pub struct NativeClosureData {
    pub name: String,
    pub func: Arc<NativeClosureFn>,
}

/// The closure signature behind [`NativeClosureData`] (factored out so host
/// APIs can name it without a clippy type-complexity complaint).
pub type NativeClosureFn = dyn Fn(&NativeCtx, Vec<Value>) -> Result<Value, String> + Send + Sync;

pub struct ClassData {
    /// Monotonic unique class identity for ABA-free field/method IC matching (`TR-1`).
    pub id: u64,
    pub name: String,
    pub parent: Option<Arc<ClassData>>,
    pub interfaces: Vec<String>,
    pub fields: Vec<(String, crate::ast::Vis)>,
    /// Flattened MRO field slot names (parents first, child shadowing keeps slot) (`TR-1`).
    pub slot_names: Vec<String>,
    /// Field name -> slot index into `InstanceData::slots` (`TR-1`).
    pub slot_index: collections::FxHashMap<String, usize>,
    pub methods: std::collections::HashMap<String, (crate::ast::Vis, Arc<FunctionData>)>,
    /// Flattened MRO method table (child overrides parent) for O(1) method lookup (`TR-1`).
    pub flat_methods: collections::FxHashMap<String, (crate::ast::Vis, Arc<FunctionData>)>,
    pub ctor: Option<Arc<FunctionData>>,
}

static NEXT_TREE_CLASS_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl GcTrace for ClassData {
    /// A class's methods and constructor are closure cells, and the parent is
    /// a class cell: an instance's class must stay traversable (audit A-13).
    fn gc_trace_cells(&self, f: &mut dyn FnMut(usize)) {
        for (_, fd) in self.methods.values() {
            f(Arc::as_ptr(fd) as *const () as usize);
        }
        if let Some(c) = &self.ctor {
            f(Arc::as_ptr(c) as *const () as usize);
        }
        if let Some(p) = &self.parent {
            f(Arc::as_ptr(p) as *const () as usize);
        }
    }
    fn gc_trace(&self, _f: &mut dyn FnMut(&Value)) {}
    /// Empty on purpose: the class is reclaimed when its last instance (or
    /// the scope that declared it) drops its Arc.
    fn gc_clear(&mut self) {}
    fn gc_weak_immut(weak: std::sync::Weak<Self>) -> gc::GcWeak {
        gc::GcWeak::Class(weak)
    }
}

/// Construct a **tracked** class (see [`new_function`] for why registration
/// is mandatory).
#[allow(clippy::too_many_arguments)]
pub fn new_class(
    name: String,
    parent: Option<Arc<ClassData>>,
    interfaces: Vec<String>,
    fields: Vec<(String, Vis)>,
    methods: std::collections::HashMap<String, (Vis, Arc<FunctionData>)>,
    ctor: Option<Arc<FunctionData>>,
) -> Arc<ClassData> {
    let id = NEXT_TREE_CLASS_ID.fetch_add(1, Ordering::Relaxed);
    let mut slot_names: Vec<String> = Vec::new();
    let mut slot_index: collections::FxHashMap<String, usize> = Default::default();
    let mut flat_methods: collections::FxHashMap<String, (Vis, Arc<FunctionData>)> =
        Default::default();
    if let Some(p) = &parent {
        slot_names.extend(p.slot_names.iter().cloned());
        slot_index.extend(p.slot_index.iter().map(|(k, &v)| (k.clone(), v)));
        flat_methods.extend(
            p.flat_methods
                .iter()
                .map(|(k, (vis, fd))| (k.clone(), (*vis, fd.clone()))),
        );
    }
    for (fname, _) in &fields {
        if !slot_index.contains_key(fname) {
            let idx = slot_names.len();
            slot_names.push(fname.clone());
            slot_index.insert(fname.clone(), idx);
        }
    }
    for (mname, (vis, fd)) in &methods {
        flat_methods.insert(mname.clone(), (*vis, fd.clone()));
    }
    gc::track_immutable(Arc::new(ClassData {
        id,
        name,
        parent,
        interfaces,
        fields,
        slot_names,
        slot_index,
        methods,
        flat_methods,
        ctor,
    }))
}

pub struct InstanceData {
    pub class: Arc<ClassData>,
    /// Slot-indexed field storage matching `class.slot_names` (`TR-1`).
    pub slots: Vec<Value>,
}

impl Drop for InstanceData {
    fn drop(&mut self) {
        // A-17: `class Node { next }` chains are the most idiomatic deep
        // structure in a dynamic language; drain slots iteratively
        // instead of recursing once per link.
        crate::value::collections::drop_iteratively(std::mem::take(&mut self.slots));
    }
}

/// A function compiled to native machine code by the LLVM backend.
///
/// `code` is the machine-code entry point (`extern "C"`), `env` points at the
/// captured-variable slots of a closure (null for a plain function). The raw
/// pointer is sound because the environment outlives every call: it is
/// heap-allocated when the closure is created and released with it.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct ValueV2 {
    pub tag: u64,
    pub payload: u64,
}

impl ValueV2 {
    pub const TAG_NULL: u64 = 0;
    pub const TAG_BOOL: u64 = 1;
    pub const TAG_INT: u64 = 2;
    pub const TAG_FLOAT: u64 = 3;
    pub const TAG_HEAP: u64 = 4;
    pub const TAG_ROPE: u64 = 5;
    /// Phase 2: rope known to contain strictly ASCII bytes (`char_len == byte_len`).
    pub const TAG_ROPE_ASCII: u64 = 6;
    /// Raw opaque C pointer handle (`extern fn -> ptr`, `ffi_callback`, `dl_open`/`dl_sym`).
    pub const TAG_PTR: u64 = 7;
    /// Low byte `16..=31` in `tag` encodes an inline UTF-8 Small String Optimization
    /// (SSO) slice of `0..=15` bytes packed into bytes `1..16` of `(tag, payload)`.
    pub const TAG_SSO_BASE: u64 = 16;

    pub const NULL: Self = Self {
        tag: Self::TAG_NULL,
        payload: 0,
    };

    #[inline]
    pub const fn from_bool(b: bool) -> Self {
        Self {
            tag: Self::TAG_BOOL,
            payload: b as u64,
        }
    }

    #[inline]
    pub const fn from_int(n: i64) -> Self {
        Self {
            tag: Self::TAG_INT,
            payload: n as u64,
        }
    }

    #[inline]
    pub fn from_float(f: f64) -> Self {
        Self {
            tag: Self::TAG_FLOAT,
            payload: f.to_bits(),
        }
    }

    #[inline]
    pub const fn from_ptr(addr: usize) -> Self {
        Self {
            tag: Self::TAG_PTR,
            payload: addr as u64,
        }
    }

    #[inline]
    pub fn from_heap_ptr(p: *mut Value) -> Self {
        Self {
            tag: Self::TAG_HEAP,
            payload: p as usize as u64,
        }
    }

    #[inline]
    pub const fn from_rope(epoch: u32, byte_len: u32) -> Self {
        Self {
            tag: Self::TAG_ROPE,
            payload: ((epoch as u64) << 32) | (byte_len as u64),
        }
    }

    #[inline]
    pub const fn from_rope_ascii(epoch: u32, byte_len: u32) -> Self {
        Self {
            tag: Self::TAG_ROPE_ASCII,
            payload: ((epoch as u64) << 32) | (byte_len as u64),
        }
    }

    #[inline]
    pub const fn is_rope(self) -> bool {
        self.tag == Self::TAG_ROPE || self.tag == Self::TAG_ROPE_ASCII
    }

    #[inline]
    pub const fn rope_epoch(self) -> u32 {
        (self.payload >> 32) as u32
    }

    #[inline]
    pub const fn rope_len(self) -> usize {
        (self.payload & 0xFFFF_FFFF) as usize
    }

    #[inline]
    pub const fn is_sso(self) -> bool {
        let lo = self.tag & 0xFF;
        lo >= Self::TAG_SSO_BASE && lo <= Self::TAG_SSO_BASE + 15
    }

    #[inline]
    pub const fn sso_len(self) -> usize {
        ((self.tag & 0xFF) - Self::TAG_SSO_BASE) as usize
    }

    /// Pack `bytes` (`<= 15` valid UTF-8 bytes) inline into a 16-byte `ValueV2`.
    #[inline]
    pub fn from_sso_bytes(bytes: &[u8]) -> Self {
        debug_assert!(bytes.len() <= 15);
        let len = bytes.len().min(15);
        let mut buf = [0u8; 16];
        buf[0] = (Self::TAG_SSO_BASE as u8) + (len as u8);
        buf[1..1 + len].copy_from_slice(&bytes[..len]);
        Self {
            tag: u64::from_le_bytes([
                buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
            ]),
            payload: u64::from_le_bytes([
                buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
            ]),
        }
    }

    /// Pack a short `&str` (`len <= 15`) inline into a 16-byte `ValueV2`.
    #[inline]
    pub fn from_sso_str(s: &str) -> Self {
        Self::from_sso_bytes(s.as_bytes())
    }

    /// Copy inline SSO bytes into `buf[1..1+len]` and return `len` without allocation.
    #[inline]
    pub fn write_sso_bytes(self, buf: &mut [u8; 16]) -> usize {
        let len = self.sso_len();
        buf[..8].copy_from_slice(&self.tag.to_le_bytes());
        buf[8..16].copy_from_slice(&self.payload.to_le_bytes());
        len
    }

    /// Borrow the inline SSO UTF-8 string (`0..=15` bytes) on the stack without allocation.
    #[inline]
    pub fn with_sso_str<R>(self, f: impl FnOnce(&str) -> R) -> Option<R> {
        if !self.is_sso() {
            return None;
        }
        let mut buf = [0u8; 16];
        let len = self.write_sso_bytes(&mut buf);
        std::str::from_utf8(&buf[1..1 + len]).ok().map(f)
    }

    /// Format `n` directly as an inline SSO decimal string (`<= 15` digits,
    /// covering most integers without heap allocation).
    #[inline]
    pub fn from_int_decimal(n: i64) -> Option<Self> {
        if (0..10).contains(&n) {
            let d0 = (b'0' + n as u8) as u64;
            return Some(Self {
                tag: (Self::TAG_SSO_BASE + 1) | (d0 << 8),
                payload: 0,
            });
        }
        if (10..100).contains(&n) {
            let d0 = (b'0' + (n / 10) as u8) as u64;
            let d1 = (b'0' + (n % 10) as u8) as u64;
            return Some(Self {
                tag: (Self::TAG_SSO_BASE + 2) | (d0 << 8) | (d1 << 16),
                payload: 0,
            });
        }
        let mut buf = [0u8; 24];
        let mut pos = buf.len();
        let neg = n < 0;
        let mut u = n.unsigned_abs();
        loop {
            pos -= 1;
            buf[pos] = b'0' + (u % 10) as u8;
            u /= 10;
            if u == 0 {
                break;
            }
        }
        if neg {
            pos -= 1;
            buf[pos] = b'-';
        }
        let slice = &buf[pos..];
        if slice.len() <= 15 {
            Some(Self::from_sso_bytes(slice))
        } else {
            None
        }
    }

    #[inline]
    pub const fn is_heap(self) -> bool {
        self.tag == Self::TAG_HEAP && self.payload != 0
    }

    #[inline]
    pub const fn as_heap_ptr(self) -> *mut Value {
        self.payload as usize as *mut Value
    }
}

#[derive(Clone)]
pub struct CompiledFn {
    pub name: Option<String>,
    pub arity: usize,
    /// Smallest accepted argument count (trailing constant defaults; the
    /// generated prologue fills omitted arguments itself, so dispatchers only
    /// range-check).
    pub min_arity: usize,
    pub code: unsafe extern "C" fn(*mut ValueV2, *mut c_void, usize, *const *const ValueV2),
    pub env: *mut c_void,
    /// Destructor for `env` installed by the native runtime (`BUG-003`), kept
    /// as a function pointer so `CompiledFn` compiles cleanly without the
    /// `native` feature (e.g. `wasm32` / `--no-default-features`).
    pub env_drop: Option<unsafe fn(*mut c_void)>,
}

impl Drop for CompiledFn {
    fn drop(&mut self) {
        if !self.env.is_null() {
            if let Some(drop_fn) = self.env_drop {
                // SAFETY: `env` was created by the native runtime alongside
                // `drop_fn`, and `CompiledFn` is held inside `Arc<CompiledFn>`
                // so `Drop` runs exactly once when the last clone drops.
                unsafe { drop_fn(self.env) };
            }
        }
    }
}

// SAFETY: `code` points at static machine code and is immutable. `env` is a
// heap block of refcounted `*mut UpvalueSlot` (`Arc<UpvalueSlot>`), and each
// slot synchronizes its inner `Value` with a `Mutex<Value>` (`rt::spid3r_cell_get`
// / `spid3r_cell_set`), so a torn `Value` cannot be observed and the block
// itself is never mutated after initialization. `CompiledFn` is always shared
// via `Arc<CompiledFn>`, so `drop_closure_env` releases each cell's `Arc` ref
// and frees the block exactly once when the last reference drops (`BUG-003`).
//
// What this does NOT give you is atomicity of a *read-modify-write*:
// `total = total + 1` on a captured variable is a load followed by a store, so
// two threads calling the same closure lose updates — exactly as they do on the
// tree and VM engines (measured: 28777 / 33678 / 23993 for 40000 increments,
// one per engine). That is a language-level contract, not a memory-safety
// problem: shared mutable state needs `mutex()`. See docs/SECURITY.md.
//
// An earlier version of this comment claimed the env was "only ever touched by
// the single thread that created the closure". That is false — a closure
// captured by `spawn` runs on a worker thread — and it was the wrong reason to
// believe the impl is sound. Audit F-08.
unsafe impl Send for CompiledFn {}
unsafe impl Sync for CompiledFn {}

/// A class compiled to native machine code (LLVM backend).
pub struct CompiledClass {
    pub name: String,
    pub parent: Option<Arc<CompiledClass>>,
    pub fields: Vec<(String, crate::ast::Vis)>,
    /// MRO-flattened field slot names (parents first; shadowed fields keep outermost slot).
    pub slot_names: Vec<String>,
    /// Field name -> slot index in `CompiledInstanceData::slots` (`AOT-1`).
    pub slot_index: crate::value::collections::FxHashMap<String, usize>,
    pub methods: std::collections::HashMap<String, (crate::ast::Vis, Arc<CompiledFn>)>,
    pub ctor: Option<Arc<CompiledFn>>,
    /// Stable runtime class ID minted at publication (`0` before publication).
    pub class_id: u64,
    /// MRO-flattened method slot table populated at publication.
    pub vtable: Vec<Arc<CompiledFn>>,
    /// Method name -> slot index in `vtable`.
    pub vtable_slots: crate::value::collections::FxHashMap<String, usize>,
}

/// An instance of a natively compiled class (`AOT-1`: slot-indexed `Vec<Value>`
/// with inline `class_id` to avoid chasing `Arc<CompiledClass>` on hot reads/writes).
pub struct CompiledInstanceData {
    pub class: Arc<CompiledClass>,
    pub class_id: u64,
    pub slots: Vec<Value>,
}

impl Drop for CompiledInstanceData {
    fn drop(&mut self) {
        // A-17: same iterative teardown as `VmInstanceData`.
        crate::value::collections::drop_iteratively(std::mem::take(&mut self.slots));
    }
}

/// Fixed-arity tuple payload with iterative `Drop` so deeply nested tuple
/// chains never overflow the host stack on teardown (audit A-6).
#[derive(Default)]
pub struct TupleData(pub Vec<Value>);

impl std::ops::Deref for TupleData {
    type Target = Vec<Value>;
    #[inline]
    fn deref(&self) -> &Vec<Value> {
        &self.0
    }
}

impl std::ops::DerefMut for TupleData {
    #[inline]
    fn deref_mut(&mut self) -> &mut Vec<Value> {
        &mut self.0
    }
}

impl Drop for TupleData {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            crate::value::collections::drop_iteratively(std::mem::take(&mut self.0));
        }
    }
}

/// Immutable `some(v)` payload backed by `Arc` with iterative `Drop` so
/// deeply nested `Option` chains clone in O(1) and tear down without recursing
/// on the host stack (audit A-6).
pub struct OptionData(pub Value);

impl std::ops::Deref for OptionData {
    type Target = Value;
    #[inline]
    fn deref(&self) -> &Value {
        &self.0
    }
}

impl AsRef<Value> for OptionData {
    #[inline]
    fn as_ref(&self) -> &Value {
        &self.0
    }
}

impl GcTrace for OptionData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        f(&self.0);
    }
    /// Immutable cell: cycles break from the mutable container holding this
    /// option, just like `FunctionData` / `ClassData`.
    fn gc_clear(&mut self) {}
    fn gc_weak_immut(weak: std::sync::Weak<Self>) -> gc::GcWeak {
        gc::GcWeak::Option(weak)
    }
}

impl Drop for OptionData {
    fn drop(&mut self) {
        if !is_scalar(&self.0) {
            let v = std::mem::replace(&mut self.0, Value::Null);
            crate::value::collections::drop_iteratively(vec![v]);
        }
    }
}

/// Immutable `ok(v)` / `err(v)` payload backed by `Arc` with iterative `Drop`
/// so deeply nested `Result` chains clone in O(1) and tear down without
/// recursing on the host stack (audit A-6).
pub struct ResultData(pub std::result::Result<Value, Value>);

impl std::ops::Deref for ResultData {
    type Target = std::result::Result<Value, Value>;
    #[inline]
    fn deref(&self) -> &std::result::Result<Value, Value> {
        &self.0
    }
}

impl AsRef<std::result::Result<Value, Value>> for ResultData {
    #[inline]
    fn as_ref(&self) -> &std::result::Result<Value, Value> {
        &self.0
    }
}

impl GcTrace for ResultData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        match &self.0 {
            Ok(v) | Err(v) => f(v),
        }
    }
    /// Immutable cell: cycles break from the mutable container holding this
    /// result, just like `FunctionData` / `ClassData`.
    fn gc_clear(&mut self) {}
    fn gc_weak_immut(weak: std::sync::Weak<Self>) -> gc::GcWeak {
        gc::GcWeak::Result(weak)
    }
}

impl Drop for ResultData {
    fn drop(&mut self) {
        let inner = match &mut self.0 {
            Ok(v) | Err(v) => v,
        };
        if !is_scalar(inner) {
            let v = std::mem::replace(inner, Value::Null);
            crate::value::collections::drop_iteratively(vec![v]);
        }
    }
}

/// Zero-copy strided view over a shared `VecData` backing buffer (`LB-33`).
///
/// Mutating an element through the view mutates the parent list in place;
/// creating a sub-view composes `offset` and `stride` flatly over the same
/// backing buffer without copying.
#[derive(Debug)]
pub struct ListViewData {
    pub data: Ref<crate::value::collections::VecData>,
    pub offset: usize,
    pub len: usize,
    pub stride: isize,
}

impl ListViewData {
    /// Construct a zero-copy view over `data` with `(offset[, len[, stride]])`.
    pub fn from_list(
        data: Ref<crate::value::collections::VecData>,
        offset: i64,
        len: Option<i64>,
        stride: i64,
    ) -> Result<Self, String> {
        if stride == 0 {
            return Err("view stride cannot be 0".to_string());
        }
        let backing_len = data.lock().unwrap().len();
        let norm_offset = if offset < 0 {
            backing_len as i64 + offset
        } else {
            offset
        };
        if norm_offset < 0 || (norm_offset as usize) > backing_len {
            return Err(format!(
                "view offset {} out of bounds for length {}",
                offset, backing_len
            ));
        }
        let off = norm_offset as usize;
        let step = isize::try_from(stride).map_err(|_| "view stride out of range".to_string())?;
        let view_len = match len {
            Some(l) => {
                if l < 0 {
                    return Err(format!("view length must be >= 0, got {}", l));
                }
                l as usize
            }
            None => {
                if step > 0 {
                    let rem = backing_len.saturating_sub(off);
                    rem.div_ceil(step as usize)
                } else if off >= backing_len {
                    0
                } else {
                    (off / step.unsigned_abs()) + 1
                }
            }
        };
        if view_len > 0 {
            if off >= backing_len {
                return Err(format!(
                    "view offset {} out of bounds for non-empty view on length {}",
                    offset, backing_len
                ));
            }
            let last_delta = (view_len as i128 - 1) * (stride as i128);
            let last_idx = (off as i128) + last_delta;
            if last_idx < 0 || last_idx >= backing_len as i128 {
                return Err(format!(
                    "view (offset={}, len={}, stride={}) exceeds backing list length {}",
                    off, view_len, stride, backing_len
                ));
            }
        }
        Ok(Self {
            data,
            offset: off,
            len: view_len,
            stride: step,
        })
    }

    /// Construct a flat zero-copy sub-view over an existing `ListViewData`.
    pub fn sub_view(&self, offset: i64, len: Option<i64>, stride: i64) -> Result<Self, String> {
        if stride == 0 {
            return Err("view stride cannot be 0".to_string());
        }
        let norm_offset = if offset < 0 {
            self.len as i64 + offset
        } else {
            offset
        };
        if norm_offset < 0 || (norm_offset as usize) > self.len {
            return Err(format!(
                "view offset {} out of bounds for view length {}",
                offset, self.len
            ));
        }
        let off = norm_offset as usize;
        let step = isize::try_from(stride).map_err(|_| "view stride out of range".to_string())?;
        let new_len = match len {
            Some(l) => {
                if l < 0 {
                    return Err(format!("view length must be >= 0, got {}", l));
                }
                l as usize
            }
            None => {
                if step > 0 {
                    let rem = self.len.saturating_sub(off);
                    rem.div_ceil(step as usize)
                } else if off >= self.len {
                    0
                } else {
                    (off / step.unsigned_abs()) + 1
                }
            }
        };
        if new_len > 0 {
            if off >= self.len {
                return Err(format!(
                    "view offset {} out of bounds for non-empty sub-view on length {}",
                    offset, self.len
                ));
            }
            let last_rel = (off as i128) + (new_len as i128 - 1) * (stride as i128);
            if last_rel < 0 || last_rel >= self.len as i128 {
                return Err(format!(
                    "sub-view (offset={}, len={}, stride={}) exceeds view length {}",
                    off, new_len, stride, self.len
                ));
            }
        }
        let composed_stride = self
            .stride
            .checked_mul(step)
            .ok_or_else(|| "view stride overflow".to_string())?;
        let composed_offset = if new_len == 0 {
            self.offset
        } else {
            let phys = (self.offset as i128) + (off as i128) * (self.stride as i128);
            if phys < 0 {
                return Err("view offset underflow".to_string());
            }
            phys as usize
        };
        Ok(Self {
            data: self.data.clone(),
            offset: composed_offset,
            len: new_len,
            stride: composed_stride,
        })
    }

    /// Resolve a logical view index `i` (supporting negative indices) into a
    /// verified physical index in the backing list.
    pub fn resolve_physical(&self, i: i64, backing_len: usize) -> Result<usize, String> {
        let logical = if i < 0 { self.len as i64 + i } else { i };
        if logical < 0 || (logical as usize) >= self.len {
            return Err(format!(
                "index {} out of bounds for view length {}",
                i, self.len
            ));
        }
        let phys = (self.offset as i128) + (logical as i128) * (self.stride as i128);
        if phys < 0 || phys >= backing_len as i128 {
            return Err(format!(
                "view index {} maps to physical index {} outside backing list length {}",
                i, phys, backing_len
            ));
        }
        Ok(phys as usize)
    }

    /// Snapshot the current elements visible through this view.
    pub fn snapshot(&self) -> Result<Vec<Value>, String> {
        let g = self.data.lock().unwrap();
        let backing_len = g.len();
        let mut out = Vec::with_capacity(self.len);
        for logical in 0..self.len {
            let phys = (self.offset as i128) + (logical as i128) * (self.stride as i128);
            if phys < 0 || phys >= backing_len as i128 {
                return Err(format!(
                    "view element {} maps to physical index {} outside backing list length {}",
                    logical, phys, backing_len
                ));
            }
            out.push(g.get(phys as usize).unwrap());
        }
        Ok(out)
    }
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
mod offheap_sys {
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

/// Page-aligned off-heap buffer storage outside YamGC's cycle registry (`P5-4`).
/// Large buffers (`>= 4 KiB` on Unix/YamOS) live directly in `mmap` slabs and
/// release physical pages via `madvise(MADV_FREE / MADV_DONTNEED)` on reset/drop
/// with `0` GC cell registrations.
pub struct OffHeapSlab {
    mmap_ptr: Option<std::ptr::NonNull<u8>>,
    mapped_len: usize,
    fallback: Vec<u8>,
}

// SAFETY: `OffHeapSlab` uniquely owns its `mmap` region and is synchronized via
// the enclosing `FastMutex` inside `IoBufData`.
unsafe impl Send for OffHeapSlab {}
// SAFETY: Shared access happens only through synchronized `&mut OffHeapSlab` or read guards.
unsafe impl Sync for OffHeapSlab {}

impl std::fmt::Debug for OffHeapSlab {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "OffHeapSlab(cap={}, mmap={})",
            self.capacity(),
            self.mmap_ptr.is_some()
        )
    }
}

impl OffHeapSlab {
    pub fn with_capacity(cap: usize) -> Result<Self, String> {
        #[cfg(all(unix, not(target_arch = "wasm32")))]
        {
            if cap >= 4096 {
                let mapped_len = cap
                    .checked_add(4095)
                    .map(|v| v & !4095)
                    .ok_or_else(|| "iobuf: capacity overflow".to_string())?;
                // SAFETY: anonymous private `mmap` of nonzero page-aligned size.
                let raw = unsafe {
                    offheap_sys::mmap(
                        std::ptr::null_mut(),
                        mapped_len,
                        offheap_sys::PROT_RW,
                        offheap_sys::MAP_PRIVATE_ANON,
                        -1,
                        0,
                    )
                };
                let addr = raw as usize;
                if addr != 0 && addr != offheap_sys::MAP_FAILED {
                    if let Some(nn) = std::ptr::NonNull::new(raw as *mut u8) {
                        return Ok(Self {
                            mmap_ptr: Some(nn),
                            mapped_len,
                            fallback: Vec::new(),
                        });
                    }
                }
            }
        }
        let mut fallback = Vec::new();
        fallback
            .try_reserve(cap)
            .map_err(|_| format!("iobuf: failed to allocate {} bytes", cap))?;
        fallback.resize(cap, 0);
        Ok(Self {
            mmap_ptr: None,
            mapped_len: cap,
            fallback,
        })
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        if self.mmap_ptr.is_some() {
            self.mapped_len
        } else {
            self.fallback.len()
        }
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        if let Some(nn) = self.mmap_ptr {
            // SAFETY: `nn` is valid for `self.mapped_len` bytes for `&self` lifetime.
            unsafe { std::slice::from_raw_parts(nn.as_ptr(), self.mapped_len) }
        } else {
            &self.fallback
        }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        if let Some(nn) = self.mmap_ptr {
            // SAFETY: `&mut self` grants exclusive access to `[nn, nn + mapped_len)`.
            unsafe { std::slice::from_raw_parts_mut(nn.as_ptr(), self.mapped_len) }
        } else {
            &mut self.fallback
        }
    }

    pub fn madvise_free(&mut self, dontneed: bool) {
        #[cfg(all(unix, not(target_arch = "wasm32")))]
        if let Some(nn) = self.mmap_ptr {
            let adv = if dontneed {
                offheap_sys::MADV_DONTNEED
            } else {
                offheap_sys::MADV_FREE
            };
            // SAFETY: `[nn, nn + mapped_len)` is a live page-aligned anonymous mapping.
            unsafe {
                let _ = offheap_sys::madvise(
                    nn.as_ptr() as *mut std::ffi::c_void,
                    self.mapped_len,
                    adv,
                );
            }
            return;
        }
        if dontneed {
            self.fallback.fill(0);
        }
    }
}

impl Drop for OffHeapSlab {
    fn drop(&mut self) {
        #[cfg(all(unix, not(target_arch = "wasm32")))]
        if let Some(nn) = self.mmap_ptr.take() {
            // SAFETY: `nn` was created by `mmap` with exact length `self.mapped_len`.
            unsafe {
                let _ = offheap_sys::munmap(nn.as_ptr() as *mut std::ffi::c_void, self.mapped_len);
            }
        }
    }
}

#[derive(Debug)]
pub struct IoBufInner {
    pub slab: OffHeapSlab,
    pub len: usize,
    pub cursor: usize,
}

/// Off-heap Zero-GC byte buffer (`Value::IoBuf`, `P5-4`). Never registered with YamGC.
#[derive(Debug)]
pub struct IoBufData {
    pub inner: FastMutex<IoBufInner>,
}

impl IoBufData {
    pub fn with_capacity(cap: usize) -> Result<Self, String> {
        let slab = OffHeapSlab::with_capacity(cap)?;
        Ok(Self {
            inner: FastMutex::new(IoBufInner {
                slab,
                len: 0,
                cursor: 0,
            }),
        })
    }
}

/// Request-scoped zero-GC slice / bump view backed by an off-heap `IoBufData` slab (`P5-4`).
#[derive(Debug)]
pub struct ArenaSliceData {
    pub buf: Arc<IoBufData>,
    pub offset: usize,
    pub len: usize,
}

#[derive(Clone)]
pub enum Value {
    Int(i64),
    Float(f64),
    Bool(bool),
    /// Opaque C pointer handle (`ptr`). Null handles normalize to `Value::Null`.
    Ptr(usize),
    /// Strings are `ThinArcStr` (8-byte refcounted pointer): cloning a
    /// `Value::Str` is an atomic refcount bump and keeps `Value` 16 bytes wide.
    Str(ThinArcStr),
    Null,

    List(Ref<crate::value::collections::VecData>),
    /// Zero-copy strided view into a `List` / `VecDyn` backing buffer (`LB-33`).
    ListView(Arc<ListViewData>),
    VecDyn(Ref<crate::value::collections::VecData>),
    Stack(Ref<crate::value::collections::StackData>),
    Queue(Ref<crate::value::collections::QueueData>),
    Deque(Ref<crate::value::collections::DequeData>),
    LinkedList(Ref<crate::value::collections::ListData>),
    SinglyList(Ref<crate::value::collections::ListData>),
    DoublyList(Ref<crate::value::collections::ListData>),
    Map(Ref<crate::value::collections::MapData>),
    Set(Ref<crate::value::collections::SetData>),
    Tuple(Ref<TupleData>),
    BinTree(Ref<crate::value::collections::BinTreeData>),
    Bst(Ref<crate::value::collections::BstData>),
    Heap(Ref<crate::value::collections::HeapData>),
    PrioQueue(Ref<crate::value::collections::PrioQueueData>),
    Graph(Ref<crate::value::collections::GraphData>),
    HashTable(Ref<crate::value::collections::HashTableData>),
    Trie(Ref<crate::value::collections::TrieData>),
    Matrix(Ref<crate::value::collections::MatrixData>),
    Vector(Ref<crate::value::collections::VectorData>),
    Bytes(Ref<Vec<u8>>),
    Ring(Ref<crate::value::collections::RingData>),
    Bag(Ref<crate::value::collections::BagData>),
    RefBox(Ref<crate::value::collections::RefBoxData>),
    WeakMap(Ref<crate::value::collections::WeakMapData>),
    FixedArray(Ref<crate::value::collections::FixedArrayData>),
    Option(Option<Arc<OptionData>>),
    Result(Arc<ResultData>),

    Function(Arc<FunctionData>),
    Native(Arc<NativeFn>),
    /// A host-registered closure with captured Rust state (embedding API).
    NativeClosure(Arc<NativeClosureData>),

    /// A function compiled to bytecode (the VM's closure representation).
    VFunc(Arc<VmFunc>),
    /// A class compiled to bytecode (the VM's class representation).
    VClass(Arc<VmClass>),

    Class(Arc<ClassData>),
    Instance(Ref<InstanceData>),
    /// An instance of a bytecode class.
    VInstance(Ref<VmInstanceData>),

    Task(Arc<crate::sched::TaskHandle>),
    Channel(Arc<crate::sched::ChannelData>),
    MutexVal(std::sync::Arc<crate::sched::MutexData>),
    RwLockVal(std::sync::Arc<crate::sched::RwLockData>),
    AtomicInt(std::sync::Arc<std::sync::atomic::AtomicI64>),
    /// A handle to an open SQLite database (`db_open`). Methods
    /// (`query`/`run`/`exec`/`close`) route through the shared dispatcher;
    /// the connection lives in `stdlib::db::DbData` and closes on drop.
    Database(std::sync::Arc<std::sync::Mutex<crate::stdlib::db::DbData>>),

    /// A type-erased weak reference (`weak(x)` / `deref(w)`): the manual
    /// escape hatch for reference cycles, which would otherwise leak (the
    /// value model is reference-counted; see ROADMAP "Known limitations").
    Weak(Ref<WeakCell>),
    /// A function compiled to native machine code (LLVM backend).
    Cfn(Arc<CompiledFn>),
    /// A class compiled to native machine code (LLVM backend).
    CClass(Arc<CompiledClass>),
    /// An instance of a natively compiled class.
    CInstance(Ref<CompiledInstanceData>),
    /// Off-heap Zero-GC I/O buffer (`mmap` + `MADV_FREE`), untracked by YamGC (`P5-4`).
    IoBuf(Arc<IoBufData>),
    /// Off-heap Zero-GC request-scoped arena slice, untracked by YamGC (`P5-4`).
    ArenaSlice(Arc<ArenaSliceData>),
}

// Compile-time layout invariants (`SH-1` / Spike S2): `ThinArcStr` stays 8 bytes
// and both `Value` and `Option<Value>` stay 16 bytes on x86_64 and wasm32.
const _: () = assert!(std::mem::size_of::<ThinArcStr>() == 8);
const _: () = assert!(std::mem::size_of::<Value>() == 16);
const _: () = assert!(std::mem::size_of::<Option<Value>>() == 16);

impl Value {
    #[inline]
    pub fn tuple(items: Vec<Value>) -> Self {
        let all_scalar = items
            .iter()
            .all(crate::value::collections::seq::is_non_recursive_scalar);
        if all_scalar && (items.len() < 256 || crate::budget::active_mem_cap_mb() == 0) {
            Value::Tuple(new_untracked_ref(TupleData(items)))
        } else {
            if !all_scalar {
                for v in &items {
                    crate::value::collections::seq::track_if_untracked(v);
                }
            }
            Value::Tuple(new_ref(TupleData(items)))
        }
    }

    #[inline]
    pub fn some(v: Value) -> Self {
        if is_scalar(&v) {
            Value::Option(Some(Arc::new(OptionData(v))))
        } else {
            crate::value::collections::seq::track_if_untracked(&v);
            Value::Option(Some(gc::track_immutable(Arc::new(OptionData(v)))))
        }
    }

    #[inline]
    pub fn ok(v: Value) -> Self {
        if is_scalar(&v) {
            Value::Result(Arc::new(ResultData(Ok(v))))
        } else {
            crate::value::collections::seq::track_if_untracked(&v);
            Value::Result(gc::track_immutable(Arc::new(ResultData(Ok(v)))))
        }
    }

    #[inline]
    pub fn err(v: Value) -> Self {
        if is_scalar(&v) {
            Value::Result(Arc::new(ResultData(Err(v))))
        } else {
            crate::value::collections::seq::track_if_untracked(&v);
            Value::Result(gc::track_immutable(Arc::new(ResultData(Err(v)))))
        }
    }
}

impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Value({})", display_value(self))
    }
}

/// Returns true if the value can be invoked like a function.
pub fn is_callable(v: &Value) -> bool {
    matches!(
        v,
        Value::Function(_)
            | Value::VFunc(_)
            | Value::Native(_)
            | Value::NativeClosure(_)
            | Value::Class(_)
            | Value::VClass(_)
            | Value::Cfn(_)
            | Value::CClass(_)
    )
}

/// Returns `true` only for known internal operator-hook dunder keys whose value
/// is callable (e.g. `__add__`..`__str__` attached by stdlib numeric maps).
/// Ordinary user map keys starting with `__` (such as `__secret`) return
/// `false` so they are never silently hidden by `display()` / `string()` (V8).
fn is_hidden_operator_hook(key: &str, v: &Value) -> bool {
    is_callable(v)
        && matches!(
            key,
            "__add__"
                | "__sub__"
                | "__mul__"
                | "__div__"
                | "__mod__"
                | "__neg__"
                | "__radd__"
                | "__rsub__"
                | "__rmul__"
                | "__rdiv__"
                | "__rmod__"
                | "__iadd__"
                | "__isub__"
                | "__imul__"
                | "__idiv__"
                | "__imod__"
                | "__eq__"
                | "__ne__"
                | "__lt__"
                | "__le__"
                | "__gt__"
                | "__ge__"
                | "__getitem__"
                | "__setitem__"
                | "__str__"
        )
}

/// Stable pointer identity for reference types (used by `==`).
pub fn ptr_id<T>(rc: &Arc<FastMutex<T>>) -> u64 {
    Arc::as_ptr(rc) as usize as u64
}

pub fn arc_id<T>(rc: &Arc<T>) -> u64 {
    Arc::as_ptr(rc) as usize as u64
}

// ------------------------------------------------------------------ weak refs

/// Which container kind a weak reference points at. Some collection types
/// share an inner representation (`List`/`VecDyn` are both `Ref<VecData>`),
/// so the kind is recorded when the weak is created and used to re-materialize
/// the strong value on `deref`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeakKind {
    List,
    VecDyn,
    Stack,
    Queue,
    Deque,
    LinkedList,
    SinglyList,
    DoublyList,
    Map,
    Set,
    Tuple,
    BinTree,
    Bst,
    Heap,
    PrioQueue,
    Graph,
    HashTable,
    Trie,
    Matrix,
    Vector,
    Bytes,
    Ring,
    Bag,
    RefBox,
    WeakMap,
    FixedArray,
    Instance,
    VInstance,
    CInstance,
}

/// The payload of a [`Value::Weak`]: a type-erased weak pointer plus its kind.
pub struct WeakCell {
    pub w: std::sync::Weak<dyn Any + Send + Sync>,
    pub kind: WeakKind,
}

/// Erase a reference-counted container into a `dyn Any` trait object.
fn erase<T: Any + Send>(r: &Arc<FastMutex<T>>) -> Arc<dyn Any + Send + Sync> {
    r.clone()
}

/// `weak(x)` — create a weak reference to a container (`x` must be a
/// reference-counted value: a collection, instance, or ref box). Scalars,
/// strings, and option/result values cannot be weak.
pub fn make_weak(v: &Value) -> Result<Value, String> {
    use WeakKind::*;
    let (kind, w) = match v {
        Value::List(r) | Value::VecDyn(r) => (
            if matches!(v, Value::List(_)) { List } else { VecDyn },
            Arc::downgrade(&erase(r)),
        ),
        Value::Stack(r) => (Stack, Arc::downgrade(&erase(r))),
        Value::Queue(r) => (Queue, Arc::downgrade(&erase(r))),
        Value::Deque(r) => (Deque, Arc::downgrade(&erase(r))),
        Value::LinkedList(r) | Value::SinglyList(r) | Value::DoublyList(r) => (
            match v {
                Value::LinkedList(_) => LinkedList,
                Value::SinglyList(_) => SinglyList,
                _ => DoublyList,
            },
            Arc::downgrade(&erase(r)),
        ),
        Value::Map(r) => (Map, Arc::downgrade(&erase(r))),
        Value::Set(r) => (Set, Arc::downgrade(&erase(r))),
        Value::Tuple(r) => (Tuple, Arc::downgrade(&erase(r))),
        Value::BinTree(r) => (BinTree, Arc::downgrade(&erase(r))),
        Value::Bst(r) => (Bst, Arc::downgrade(&erase(r))),
        Value::Heap(r) => (Heap, Arc::downgrade(&erase(r))),
        Value::PrioQueue(r) => (PrioQueue, Arc::downgrade(&erase(r))),
        Value::Graph(r) => (Graph, Arc::downgrade(&erase(r))),
        Value::HashTable(r) => (HashTable, Arc::downgrade(&erase(r))),
        Value::Trie(r) => (Trie, Arc::downgrade(&erase(r))),
        Value::Matrix(r) => (Matrix, Arc::downgrade(&erase(r))),
        Value::Vector(r) => (Vector, Arc::downgrade(&erase(r))),
        Value::Bytes(r) => (Bytes, Arc::downgrade(&erase(r))),
        Value::Ring(r) => (Ring, Arc::downgrade(&erase(r))),
        Value::Bag(r) => (Bag, Arc::downgrade(&erase(r))),
        Value::RefBox(r) => (RefBox, Arc::downgrade(&erase(r))),
        Value::WeakMap(r) => (WeakMap, Arc::downgrade(&erase(r))),
        Value::FixedArray(r) => (FixedArray, Arc::downgrade(&erase(r))),
        Value::Instance(r) => (Instance, Arc::downgrade(&erase(r))),
        Value::VInstance(r) => (VInstance, Arc::downgrade(&erase(r))),
        Value::CInstance(r) => (CInstance, Arc::downgrade(&erase(r))),
        other => {
            return Err(format!(
                "cannot make a weak reference to a {} (only collections, instances, and ref boxes can be weak)",
                type_name(other)
            ))
        }
    };
    Ok(Value::Weak(new_untracked_ref(WeakCell { w, kind })))
}

/// Extract `(identity_ptr, Weak)` for `weak_map` keys. Accepts any heap object,
/// class instance, or container; rejects scalars (`int`, `string`, `null`, etc.).
pub fn weak_key_of(v: &Value) -> Result<(usize, std::sync::Weak<dyn Any + Send + Sync>), String> {
    macro_rules! wk {
        ($r:expr) => {
            Ok((
                Arc::as_ptr($r) as *const () as usize,
                Arc::downgrade(&erase($r)),
            ))
        };
    }
    match v {
        Value::List(r) | Value::VecDyn(r) => wk!(r),
        Value::Stack(r) => wk!(r),
        Value::Queue(r) => wk!(r),
        Value::Deque(r) => wk!(r),
        Value::LinkedList(r) | Value::SinglyList(r) | Value::DoublyList(r) => wk!(r),
        Value::Map(r) => wk!(r),
        Value::Set(r) => wk!(r),
        Value::Tuple(r) => wk!(r),
        Value::BinTree(r) => wk!(r),
        Value::Bst(r) => wk!(r),
        Value::Heap(r) => wk!(r),
        Value::PrioQueue(r) => wk!(r),
        Value::Graph(r) => wk!(r),
        Value::HashTable(r) => wk!(r),
        Value::Trie(r) => wk!(r),
        Value::Matrix(r) => wk!(r),
        Value::Vector(r) => wk!(r),
        Value::Bytes(r) => wk!(r),
        Value::Ring(r) => wk!(r),
        Value::Bag(r) => wk!(r),
        Value::RefBox(r) => wk!(r),
        Value::WeakMap(r) => wk!(r),
        Value::FixedArray(r) => wk!(r),
        Value::Instance(r) => wk!(r),
        Value::VInstance(r) => wk!(r),
        Value::CInstance(r) => wk!(r),
        other => Err(format!(
            "weak_map key must be an object or container, found {}",
            type_name(other)
        )),
    }
}

/// `deref(w)` — the strong value the weak points at, or `None` when the
/// target is gone (the caller maps that to `null`).
pub fn weak_upgrade(v: &Value) -> Result<Option<Value>, String> {
    let cell = match v {
        Value::Weak(c) => c,
        other => {
            return Err(format!(
                "deref expects a weak reference, got a {}",
                type_name(other)
            ))
        }
    };
    let guard = cell.lock().unwrap();
    let Some(any) = guard.w.upgrade() else {
        return Ok(None);
    };
    use WeakKind::*;
    let strong = match guard.kind {
        List => Value::List(downcast_cell::<crate::value::collections::VecData>(&any)?),
        VecDyn => Value::VecDyn(downcast_cell::<crate::value::collections::VecData>(&any)?),
        Stack => Value::Stack(downcast_cell::<crate::value::collections::StackData>(&any)?),
        Queue => Value::Queue(downcast_cell::<crate::value::collections::QueueData>(&any)?),
        Deque => Value::Deque(downcast_cell::<crate::value::collections::DequeData>(&any)?),
        LinkedList => {
            Value::LinkedList(downcast_cell::<crate::value::collections::ListData>(&any)?)
        }
        SinglyList => {
            Value::SinglyList(downcast_cell::<crate::value::collections::ListData>(&any)?)
        }
        DoublyList => {
            Value::DoublyList(downcast_cell::<crate::value::collections::ListData>(&any)?)
        }
        Map => Value::Map(downcast_cell::<crate::value::collections::MapData>(&any)?),
        Set => Value::Set(downcast_cell::<crate::value::collections::SetData>(&any)?),
        Tuple => Value::Tuple(downcast_cell::<TupleData>(&any)?),
        BinTree => Value::BinTree(downcast_cell::<crate::value::collections::BinTreeData>(
            &any,
        )?),
        Bst => Value::Bst(downcast_cell::<crate::value::collections::BstData>(&any)?),
        Heap => Value::Heap(downcast_cell::<crate::value::collections::HeapData>(&any)?),
        PrioQueue => Value::PrioQueue(downcast_cell::<crate::value::collections::PrioQueueData>(
            &any,
        )?),
        Graph => Value::Graph(downcast_cell::<crate::value::collections::GraphData>(&any)?),
        HashTable => Value::HashTable(downcast_cell::<crate::value::collections::HashTableData>(
            &any,
        )?),
        Trie => Value::Trie(downcast_cell::<crate::value::collections::TrieData>(&any)?),
        Matrix => Value::Matrix(downcast_cell::<crate::value::collections::MatrixData>(
            &any,
        )?),
        Vector => Value::Vector(downcast_cell::<crate::value::collections::VectorData>(
            &any,
        )?),
        Bytes => Value::Bytes(downcast_cell::<Vec<u8>>(&any)?),
        Ring => Value::Ring(downcast_cell::<crate::value::collections::RingData>(&any)?),
        Bag => Value::Bag(downcast_cell::<crate::value::collections::BagData>(&any)?),
        RefBox => Value::RefBox(downcast_cell::<crate::value::collections::RefBoxData>(
            &any,
        )?),
        WeakMap => Value::WeakMap(downcast_cell::<crate::value::collections::WeakMapData>(
            &any,
        )?),
        FixedArray => Value::FixedArray(
            downcast_cell::<crate::value::collections::FixedArrayData>(&any)?,
        ),
        Instance => Value::Instance(downcast_cell::<InstanceData>(&any)?),
        VInstance => Value::VInstance(downcast_cell::<VmInstanceData>(&any)?),
        CInstance => Value::CInstance(downcast_cell::<CompiledInstanceData>(&any)?),
    };
    Ok(Some(strong))
}

/// True when the weak reference's target is still alive.
pub fn weak_alive(v: &Value) -> Result<bool, String> {
    let cell = match v {
        Value::Weak(c) => c,
        other => {
            return Err(format!(
                "deref expects a weak reference, got a {}",
                type_name(other)
            ))
        }
    };
    let guard = cell.lock().unwrap();
    Ok(guard.w.upgrade().is_some())
}

fn downcast_cell<T: Any + Send + Sync>(
    any: &Arc<dyn Any + Send + Sync>,
) -> Result<Arc<FastMutex<T>>, String> {
    match Arc::downcast(any.clone()) {
        Ok(arc) => Ok(arc),
        Err(_) => Err("weak reference target has an unexpected type (internal error)".to_string()),
    }
}

/// Stable identity of any reference-carrying value (`Some`), or `None` for
/// plain scalars. Used by `values_equal`'s self-comparison fast path.
macro_rules! ref_id_of {
    ($r:expr) => {
        Some(Arc::as_ptr($r) as *const u8 as *const () as u64)
    };
}

fn ref_id(v: &Value) -> Option<u64> {
    match v {
        Value::List(r) | Value::VecDyn(r) => ref_id_of!(r),
        Value::ListView(v) => Some(Arc::as_ptr(v) as usize as u64),
        Value::Stack(r) => ref_id_of!(r),
        Value::Queue(r) => ref_id_of!(r),
        Value::Deque(r) => ref_id_of!(r),
        Value::LinkedList(r) | Value::SinglyList(r) | Value::DoublyList(r) => ref_id_of!(r),
        Value::Map(r) => ref_id_of!(r),
        Value::Set(r) => ref_id_of!(r),
        Value::Tuple(r) => ref_id_of!(r),
        Value::BinTree(r) => ref_id_of!(r),
        Value::Bst(r) => ref_id_of!(r),
        Value::Heap(r) => ref_id_of!(r),
        Value::PrioQueue(r) => ref_id_of!(r),
        Value::Graph(r) => ref_id_of!(r),
        Value::HashTable(r) => ref_id_of!(r),
        Value::Trie(r) => ref_id_of!(r),
        Value::Matrix(r) => ref_id_of!(r),
        Value::Vector(r) => ref_id_of!(r),
        Value::Bytes(r) => ref_id_of!(r),
        Value::Ring(r) => ref_id_of!(r),
        Value::Bag(r) => ref_id_of!(r),
        Value::RefBox(r) => ref_id_of!(r),
        Value::WeakMap(r) => ref_id_of!(r),
        Value::FixedArray(r) => ref_id_of!(r),
        Value::Instance(r) => ref_id_of!(r),
        Value::VInstance(r) => ref_id_of!(r),
        Value::CInstance(r) => ref_id_of!(r),
        Value::MutexVal(r) => ref_id_of!(r),
        Value::RwLockVal(r) => ref_id_of!(r),
        Value::AtomicInt(r) => ref_id_of!(r),
        Value::Database(r) => ref_id_of!(r),
        Value::Function(f) => ref_id_of!(f),
        Value::Native(f) => ref_id_of!(f),
        Value::NativeClosure(f) => ref_id_of!(f),
        Value::VFunc(f) => ref_id_of!(f),
        Value::VClass(c) => ref_id_of!(c),
        Value::Class(c) => ref_id_of!(c),
        Value::Task(t) => ref_id_of!(t),
        Value::Channel(c) => ref_id_of!(c),
        Value::Cfn(f) => ref_id_of!(f),
        Value::CClass(c) => ref_id_of!(c),
        Value::Weak(c) => ref_id_of!(c),
        Value::IoBuf(r) => ref_id_of!(r),
        Value::ArenaSlice(r) => ref_id_of!(r),
        _ => None,
    }
}

pub fn hash_value(v: &Value) -> u64 {
    let mut h = DefaultHasher::new();
    match v {
        Value::Null => 0u8.hash(&mut h),
        Value::Bool(b) => {
            1u8.hash(&mut h);
            b.hash(&mut h);
        }
        Value::Int(i) => {
            2u8.hash(&mut h);
            i.hash(&mut h);
        }
        Value::Str(s) => {
            3u8.hash(&mut h);
            s.hash(&mut h);
        }
        Value::Float(f) => {
            4u8.hash(&mut h);
            f.to_bits().hash(&mut h);
        }
        Value::Ptr(addr) => {
            20u8.hash(&mut h);
            addr.hash(&mut h);
        }
        Value::List(d) => {
            5u8.hash(&mut h);
            ptr_id(d).hash(&mut h);
        }
        Value::VecDyn(d) => {
            6u8.hash(&mut h);
            ptr_id(d).hash(&mut h);
        }
        Value::Stack(d) => {
            7u8.hash(&mut h);
            ptr_id(d).hash(&mut h);
        }
        Value::Queue(d) => {
            8u8.hash(&mut h);
            ptr_id(d).hash(&mut h);
        }
        Value::Deque(d) => {
            9u8.hash(&mut h);
            ptr_id(d).hash(&mut h);
        }
        Value::Map(d) => {
            10u8.hash(&mut h);
            ptr_id(d).hash(&mut h);
        }
        Value::Set(d) => {
            11u8.hash(&mut h);
            ptr_id(d).hash(&mut h);
        }
        Value::Tuple(t) => {
            12u8.hash(&mut h);
            ptr_id(t).hash(&mut h);
        }
        Value::Instance(i) => {
            13u8.hash(&mut h);
            ptr_id(i).hash(&mut h);
        }
        Value::VInstance(i) => {
            15u8.hash(&mut h);
            ptr_id(i).hash(&mut h);
        }
        Value::Function(f) => {
            14u8.hash(&mut h);
            arc_id(f).hash(&mut h);
        }
        Value::VFunc(f) => {
            16u8.hash(&mut h);
            arc_id(f).hash(&mut h);
        }
        Value::VClass(c) => {
            17u8.hash(&mut h);
            arc_id(c).hash(&mut h);
        }
        Value::Vector(d) => {
            18u8.hash(&mut h);
            ptr_id(d).hash(&mut h);
        }
        Value::Bytes(d) => {
            19u8.hash(&mut h);
            ptr_id(d).hash(&mut h);
        }
        _ => {
            255u8.hash(&mut h);
        }
    }
    h.finish()
}

#[inline]
pub fn is_scalar(v: &Value) -> bool {
    matches!(
        v,
        Value::Null
            | Value::Bool(_)
            | Value::Int(_)
            | Value::Float(_)
            | Value::Ptr(_)
            | Value::Str(_)
    )
}

#[inline]
fn scalar_equal(a: &Value, b: &Value) -> Option<bool> {
    match (a, b) {
        (Value::Null, Value::Null) => Some(true),
        (Value::Bool(x), Value::Bool(y)) => Some(x == y),
        (Value::Int(x), Value::Int(y)) => Some(x == y),
        (Value::Float(x), Value::Float(y)) => Some(x == y),
        (Value::Int(x), Value::Float(y)) => Some(int_float_eq(*x, *y)),
        (Value::Float(x), Value::Int(y)) => Some(int_float_eq(*y, *x)),
        (Value::Ptr(x), Value::Ptr(y)) => Some(x == y),
        (Value::Ptr(0), Value::Null) | (Value::Null, Value::Ptr(0)) => Some(true),
        (Value::Str(x), Value::Str(y)) => Some(x == y),
        _ if is_scalar(a) || is_scalar(b) => Some(false),
        _ => None,
    }
}

/// SEC-V3 (audit fix): recursion-depth guard for the per-node recursive value
/// walks (`values_equal_inner`, `display_value_inner`, `deep_clone_inner`).
/// A script can build arbitrarily deep nested values with a plain loop
/// (`l = [l]` x 100000); bounding the walk depth at 64 keeps all three walks
/// safely inside a default 2 MB thread stack even in unoptimized debug builds
/// where `match Value` frames are large.
pub const MAX_VALUE_DEPTH: usize = 64;

thread_local! {
    static VALUE_RECURSION_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// RAII one-level-of-recursion token: `None` when the walk is already at
/// [`MAX_VALUE_DEPTH`] (caller falls back instead of recursing).
fn enter_value_recursion() -> Option<impl Drop> {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = VALUE_RECURSION_DEPTH.try_with(|d| {
                d.set(d.get().saturating_sub(1));
            });
        }
    }
    VALUE_RECURSION_DEPTH
        .try_with(|d| {
            if d.get() >= MAX_VALUE_DEPTH {
                None
            } else {
                d.set(d.get() + 1);
                Some(Guard)
            }
        })
        .ok()
        .flatten()
}

/// Deep structural equality. Primitives compare by value (int/float compare
/// numerically); collections compare element-wise; everything with identity
/// (functions, instances, tasks, channels, mutexes, classes) compares by
/// pointer.
pub fn values_equal(a: &Value, b: &Value) -> bool {
    if let Some(eq) = scalar_equal(a, b) {
        return eq;
    }
    let mut seen = collections::FxHashSet::default();
    values_equal_inner(a, b, &mut seen)
}

/// Is `a` the same slot value as `b`, decided **without locking any container**?
/// True when both are the same reference (same cell) or equal scalars.
///
/// The detached collection methods (audit A-7) resolve an index on a snapshot
/// taken with the receiver's mutex released, then commit under the lock. They
/// use this to confirm the slot still holds the snapshot's element: re-running
/// `values_equal` there could re-lock the receiver and hang.
pub fn same_slot(mut a: &Value, mut b: &Value) -> bool {
    loop {
        if let (Some(x), Some(y)) = (ref_id(a), ref_id(b)) {
            return x == y;
        }
        match (a, b) {
            (Value::Float(x), Value::Float(y)) if x.is_nan() && y.is_nan() => return true,
            (Value::Option(None), Value::Option(None)) => return true,
            (Value::Option(Some(x)), Value::Option(Some(y))) => {
                a = &x.0;
                b = &y.0;
            }
            (Value::Result(x), Value::Result(y)) => match (&x.0, &y.0) {
                (Ok(ax), Ok(bx)) | (Err(ax), Err(bx)) => {
                    a = ax;
                    b = bx;
                }
                _ => return false,
            },
            _ => return scalar_equal(a, b).unwrap_or(false),
        }
    }
}

/// Exact mixed Int/Float equality: a distinct mathematical value never compares
/// equal. The naive cast (`x as f64 == y`) loses precision for integers above
/// 2^53, making `9007199254740993 == 9007199254740992.0` true; this helper
/// compares exactly. NaN and non-integral floats are never equal to any int;
/// `inf`/`-inf` fail the range check (`fract()` of an infinity is NaN); floats
/// outside the i64 range (including ±2^63) are never equal to any int.
fn int_float_eq(x: i64, y: f64) -> bool {
    if y.is_nan() || y.fract() != 0.0 {
        return false;
    }
    // Exact i64 range: [-2^63, 2^63). Both bounds are exactly representable
    // in f64, so the comparison itself loses nothing.
    if !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&y) {
        return false;
    }
    x == (y as i64)
}

fn values_equal_inner(a: &Value, b: &Value, seen: &mut collections::FxHashSet<(u64, u64)>) -> bool {
    let _guard = match enter_value_recursion() {
        Some(g) => g,
        None => return false,
    };
    use Value::*;
    // Identity fast path: a reference value is equal to itself. Without this,
    // `xs == xs` locked the same non-reentrant Mutex twice and deadlocked.
    if let (Some(x), Some(y)) = (ref_id(a), ref_id(b)) {
        if x == y {
            return true;
        }
        let pair = if x <= y { (x, y) } else { (y, x) };
        if !seen.insert(pair) {
            return true;
        }
    }
    match (a, b) {
        (Null, Null) => true,
        (Bool(x), Bool(y)) => x == y,
        (Int(x), Int(y)) => x == y,
        (Float(x), Float(y)) => x == y,
        (Int(x), Float(y)) => int_float_eq(*x, *y),
        (Float(x), Int(y)) => int_float_eq(*y, *x),
        (Ptr(x), Ptr(y)) => x == y,
        (Ptr(0), Null) | (Null, Ptr(0)) => true,
        (Str(x), Str(y)) => x == y,
        (Option(x), Option(y)) => match (x, y) {
            (Some(x), Some(y)) => values_equal_inner(&x.0, &y.0, seen),
            (None, None) => true,
            _ => false,
        },
        (Result(x), Result(y)) => match (&x.0, &y.0) {
            (Ok(x), Ok(y)) => values_equal_inner(x, y, seen),
            (Err(x), Err(y)) => values_equal_inner(x, y, seen),
            _ => false,
        },
        (List(x), List(y))
        | (VecDyn(x), VecDyn(y))
        | (List(x), VecDyn(y))
        | (VecDyn(x), List(y)) => {
            let xi = {
                let gx = x.lock().unwrap();
                let gy = y.lock().unwrap();
                if let (Some(ax), Some(ay)) = (gx.as_i64_slice(), gy.as_i64_slice()) {
                    return ax == ay;
                }
                if let (Some(ax), Some(ay)) = (gx.as_f64_slice(), gy.as_f64_slice()) {
                    return ax == ay;
                }
                if gx.len() != gy.len() {
                    return false;
                }
                (gx.clone_items(), gy.clone_items())
            };
            let (xi, yi) = xi;
            xi.len() == yi.len()
                && xi
                    .iter()
                    .zip(yi.iter())
                    .all(|(a, b)| values_equal_inner(a, b, seen))
        }
        (ListView(x), ListView(y)) => {
            if x.len != y.len {
                return false;
            }
            let Ok(xi) = x.snapshot() else {
                return false;
            };
            let Ok(yi) = y.snapshot() else {
                return false;
            };
            xi.iter()
                .zip(yi.iter())
                .all(|(a, b)| values_equal_inner(a, b, seen))
        }
        (Stack(x), Stack(y)) => {
            let xi = x.lock().unwrap().items.clone();
            let yi = y.lock().unwrap().items.clone();
            xi.len() == yi.len()
                && xi
                    .iter()
                    .zip(yi.iter())
                    .all(|(a, b)| values_equal_inner(a, b, seen))
        }
        (Queue(x), Queue(y)) => {
            let xi = x.lock().unwrap().items.clone();
            let yi = y.lock().unwrap().items.clone();
            xi.len() == yi.len()
                && xi
                    .iter()
                    .zip(yi.iter())
                    .all(|(a, b)| values_equal_inner(a, b, seen))
        }
        (Deque(x), Deque(y)) => {
            let xi = x.lock().unwrap().items.clone();
            let yi = y.lock().unwrap().items.clone();
            xi.len() == yi.len()
                && xi
                    .iter()
                    .zip(yi.iter())
                    .all(|(a, b)| values_equal_inner(a, b, seen))
        }
        (Tuple(x), Tuple(y)) => {
            let xi = x.lock().unwrap().0.clone();
            let yi = y.lock().unwrap().0.clone();
            xi.len() == yi.len()
                && xi
                    .iter()
                    .zip(yi.iter())
                    .all(|(a, b)| values_equal_inner(a, b, seen))
        }
        (Map(x), Map(y)) => {
            let xe = x.lock().unwrap().clone_entries();
            let ye = y.lock().unwrap().clone_entries();
            if xe.len() != ye.len() {
                return false;
            }
            xe.iter().all(|(k, v)| {
                ye.iter()
                    .find(|(k2, _)| k2 == k)
                    .map(|(_, v2)| values_equal_inner(v, v2, seen))
                    .unwrap_or(false)
            })
        }
        (Set(x), Set(y)) => {
            let xi = x.lock().unwrap().items.clone();
            let yi = y.lock().unwrap().items.clone();
            xi.len() == yi.len()
                && xi
                    .iter()
                    .all(|v| yi.iter().any(|w| values_equal_inner(v, w, seen)))
        }
        (Vector(x), Vector(y)) => {
            let xi = x.lock().unwrap().data.clone();
            let yi = y.lock().unwrap().data.clone();
            xi == yi
        }
        (Bytes(x), Bytes(y)) => {
            let xi = x.lock().unwrap().clone();
            let yi = y.lock().unwrap().clone();
            xi == yi
        }
        (Matrix(x), Matrix(y)) => {
            let x = x.lock().unwrap();
            let y = y.lock().unwrap();
            x.rows == y.rows && x.cols == y.cols && x.data == y.data
        }
        (Instance(x), Instance(y)) => ptr_id(x) == ptr_id(y),
        (VInstance(x), VInstance(y)) => ptr_id(x) == ptr_id(y),
        (Function(x), Function(y)) => arc_id(x) == arc_id(y),
        (VFunc(x), VFunc(y)) => arc_id(x) == arc_id(y),
        (Class(x), Class(y)) => arc_id(x) == arc_id(y),
        (VClass(x), VClass(y)) => arc_id(x) == arc_id(y),
        (Task(x), Task(y)) => Arc::ptr_eq(x, y),
        (Channel(x), Channel(y)) => Arc::ptr_eq(x, y),
        (MutexVal(x), MutexVal(y)) => arc_id(x) == arc_id(y),
        (RwLockVal(x), RwLockVal(y)) => arc_id(x) == arc_id(y),
        (AtomicInt(x), AtomicInt(y)) => arc_id(x) == arc_id(y),
        (Database(x), Database(y)) => arc_id(x) == arc_id(y),
        (Cfn(x), Cfn(y)) => arc_id(x) == arc_id(y),
        (CClass(x), CClass(y)) => arc_id(x) == arc_id(y),
        (CInstance(x), CInstance(y)) => ptr_id(x) == ptr_id(y),
        _ => false,
    }
}

/// Truthiness: false, null, none, empty string, and numeric zero are false.
/// Everything else is true.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Int(i) => *i != 0,
        Value::Float(f) => *f != 0.0,
        Value::Ptr(addr) => *addr != 0,
        Value::Str(s) => !s.is_empty(),
        Value::Option(o) => o.is_some(),
        _ => true,
    }
}

pub fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Int(_) => "int",
        Value::Float(_) => "float",
        Value::Bool(_) => "bool",
        Value::Ptr(_) => "ptr",
        Value::Str(_) => "string",
        Value::Null => "null",
        Value::List(_) => "list",
        Value::ListView(_) => "list_view",
        Value::VecDyn(_) => "vec",
        Value::Stack(_) => "stack",
        Value::Queue(_) => "queue",
        Value::Deque(_) => "deque",
        Value::LinkedList(_) => "linked_list",
        Value::SinglyList(_) => "singly_linked_list",
        Value::DoublyList(_) => "doubly_linked_list",
        Value::Map(_) => "map",
        Value::Set(_) => "set",
        Value::Tuple(_) => "tuple",
        Value::BinTree(_) => "binary_tree",
        Value::Bst(_) => "bst",
        Value::Heap(_) => "heap",
        Value::PrioQueue(_) => "priority_queue",
        Value::Graph(_) => "graph",
        Value::HashTable(_) => "hash_table",
        Value::Trie(_) => "trie",
        Value::Matrix(_) => "matrix",
        Value::Vector(_) => "vector",
        Value::Bytes(_) => "bytes",
        Value::Ring(_) => "ring_buffer",
        Value::Bag(_) => "bag",
        Value::RefBox(_) => "ref",
        Value::WeakMap(_) => "weak_map",
        Value::FixedArray(_) => "fixed_array",
        Value::Option(_) => "option",
        Value::Result(_) => "result",
        Value::Function(_) => "function",
        Value::Native(_) => "function",
        Value::NativeClosure(_) => "function",
        Value::VFunc(_) => "function",
        Value::Class(_) => "class",
        Value::VClass(_) => "class",
        Value::Instance(_) => "instance",
        Value::VInstance(_) => "instance",
        Value::Task(_) => "task",
        Value::Channel(_) => "channel",
        Value::MutexVal(_) => "mutex",
        Value::RwLockVal(_) => "rwlock",
        Value::AtomicInt(_) => "atomic_int",
        Value::Database(_) => "database",
        Value::Cfn(_) => "function",
        Value::CClass(_) => "class",
        Value::CInstance(_) => "instance",
        Value::Weak(_) => "weak",
        Value::IoBuf(_) => "iobuf",
        Value::ArenaSlice(_) => "arena_slice",
    }
}

/// Whether the value has a length the `len(x)` builtin (or the `x.len()`
/// method) can report. Used only to decide whether the "no field" diagnostic
/// should point at the length helpers.
fn has_len(v: &Value) -> bool {
    matches!(
        v,
        Value::Str(_)
            | Value::List(_)
            | Value::ListView(_)
            | Value::VecDyn(_)
            | Value::Stack(_)
            | Value::Queue(_)
            | Value::Deque(_)
            | Value::LinkedList(_)
            | Value::SinglyList(_)
            | Value::DoublyList(_)
            | Value::Set(_)
            | Value::Tuple(_)
            | Value::BinTree(_)
            | Value::Bst(_)
            | Value::Heap(_)
            | Value::PrioQueue(_)
            | Value::HashTable(_)
            | Value::Trie(_)
            | Value::Matrix(_)
            | Value::Vector(_)
            | Value::Bytes(_)
            | Value::Channel(_)
            | Value::Ring(_)
            | Value::Bag(_)
            | Value::WeakMap(_)
            | Value::FixedArray(_)
            | Value::IoBuf(_)
            | Value::ArenaSlice(_)
    )
}

/// The diagnostic for a field read or write on a value that has no fields.
///
/// Shared by the tree engine and the VM so the wording can never diverge
/// between engines. Reading `xs.len` is the mistake newcomers make most
/// often — the length is the method `xs.len()` or the builtin `len(xs)` — so
/// container values get that pointer; every other value just names the field
/// that was not found.
pub fn no_field_error(value: &Value, field: &str) -> String {
    let t = type_name(value);
    if has_len(value) {
        format!(
            "{} has no field '{}' (use len(x) or x.len() for its length)",
            t, field
        )
    } else {
        format!("{} has no field '{}'", t, field)
    }
}

/// Checked integer arithmetic shared by every engine (the interpreter, the VM,
/// and the native backend's `spid3r_binop` all route through here). Integer
/// overflow is a runtime error, not a silent wrap: `9223372036854775807 + 1`
/// must not quietly become the smallest i64 (Python raises - Spid3r previously
/// corrupted the value, which the audit flagged).
pub fn checked_int(op: &'static str, a: i64, b: i64) -> Result<i64, String> {
    let r = match op {
        "+" => a.checked_add(b),
        "-" => a.checked_sub(b),
        "*" => a.checked_mul(b),
        _ => unreachable!("checked_int only covers +, -, *"),
    };
    r.ok_or_else(|| format!("integer overflow: {} {} {}", a, op, b))
}

/// Checked integer negation (`-i64::MIN` overflows).
pub fn checked_neg(a: i64) -> Result<i64, String> {
    a.checked_neg()
        .ok_or_else(|| format!("integer overflow: -{}", a))
}

/// Checked integer division shared by every engine (VM-06): `b == 0` is
/// "division by zero"; `i64::MIN / -1` is "integer overflow".
pub fn checked_int_div(a: i64, b: i64) -> Result<i64, String> {
    if b == 0 {
        return Err("division by zero".into());
    }
    a.checked_div(b)
        .ok_or_else(|| format!("integer overflow: {} / {}", a, b))
}

/// Checked integer remainder shared by every engine (VM-06/VM-07):
/// `b == 0` is "modulo by zero"; `i64::MIN % -1` is the one overflowing
/// remainder and now raises "integer overflow" like `/` does, instead of
/// silently wrapping to 0.
pub fn checked_int_mod(a: i64, b: i64) -> Result<i64, String> {
    if b == 0 {
        return Err("modulo by zero".into());
    }
    a.checked_rem(b)
        .ok_or_else(|| format!("integer overflow: {} % {}", a, b))
}

/// Exact ordering between an `i64` and an `f64` for relational operators
/// (VM-05/VM-06). Returns `None` when `y` is NaN (unordered, so every `<`,
/// `<=`, `>`, `>=` is false). Integral floats compare in i128 so values above
/// 2^53 never round onto the same f64; a fractional f64 has |y| < 2^52 and
/// compares sign-exactly via `x as f64`.
pub fn cmp_int_float(x: i64, y: f64) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering::*;
    if y.is_nan() {
        return None;
    }
    if !y.is_finite() {
        return Some(if y > 0.0 { Less } else { Greater });
    }
    if y >= 9_223_372_036_854_775_808.0 {
        return Some(Less); // y >= 2^63 > every i64
    }
    if y < -9_223_372_036_854_775_808.0 {
        return Some(Greater); // y < -2^63 <= every i64
    }
    let yi = y.trunc();
    if yi != y {
        return (x as f64).partial_cmp(&y);
    }
    Some((x as i128).cmp(&(yi as i128)))
}

/// Exact relational ordering for two numeric values (Int/Float in any mix).
/// Returns `None` for NaN or non-numeric operands.
pub fn cmp_numeric(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Int(x), Value::Float(y)) => cmp_int_float(*x, *y),
        (Value::Float(x), Value::Int(y)) => cmp_int_float(*y, *x).map(|o| o.reverse()),
        (Value::Float(x), Value::Float(y)) => x.partial_cmp(y),
        _ => None,
    }
}

/// Debug display used by `print`, error messages, and `string()`.
pub fn display_value(v: &Value) -> String {
    match v {
        Value::Str(s) => return s.to_string(),
        Value::Int(i) => return i.to_string(),
        Value::Bool(b) => return if *b { "true" } else { "false" }.to_string(),
        Value::Null => return "null".to_string(),
        Value::Ptr(addr) => return format!("ptr({:#x})", addr),
        Value::Float(f) => {
            return if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 {
                format!("{:.1}", f)
            } else {
                format!("{}", f)
            };
        }
        _ => {}
    }
    let mut seen = collections::FxHashSet::default();
    display_value_inner(v, &mut seen, 0)
}

/// Bounds applied when rendering fields inside a class instance (`string(obj)` /
/// `println(obj)`), preventing O(N) giant string materialization for data-holding
/// classes while keeping small instances unchanged across all three engines.
const INSTANCE_MAX_FIELDS: usize = 32;
const INSTANCE_MAX_ELEMS: usize = 16;
const INSTANCE_MAX_STR_CHARS: usize = 128;
const INSTANCE_MAX_DEPTH: usize = 4;

fn format_bounded_str(s: &str, inst_depth: usize) -> String {
    if inst_depth == 0 {
        return s.to_string();
    }
    let mut chars = s.chars();
    let mut prefix = String::new();
    for _ in 0..INSTANCE_MAX_STR_CHARS {
        match chars.next() {
            Some(c) => prefix.push(c),
            None => return s.to_string(),
        }
    }
    let remaining = chars.count();
    if remaining == 0 {
        return s.to_string();
    }
    let total = INSTANCE_MAX_STR_CHARS + remaining;
    format!("{}... ({} chars)", prefix, total)
}

/// `Class { a: 1, b: 2 }` with the fields in **declaration order**.
///
/// The tree and native instance field maps use the default, randomly seeded
/// hasher, so iterating one directly printed the fields in a different order
/// on every process — and differently on the tree engine and the VM. That
/// broke the three-engine contract for any program that prints an instance:
/// the same source could print `P {alpha: 1, beta: 2}` and
/// `P {beta: 2, alpha: 1}` on two runs of the same binary. Ordering by the
/// class's declaration list makes the output a function of the source instead
/// Render a class instance's fields in deterministic MRO order (`slots[i]` is
/// `class.slot_names[i]`, already parents-first and shadow-free), bounded by
/// `INSTANCE_MAX_DEPTH` and `INSTANCE_MAX_FIELDS` (LB-30).
fn format_instance_slots(
    cname: &str,
    names: &[String],
    slots: &[Value],
    seen: &mut collections::FxHashSet<u64>,
    inst_depth: usize,
) -> String {
    if inst_depth >= INSTANCE_MAX_DEPTH {
        return format!("<{} ...>", cname);
    }
    if slots.is_empty() {
        return format!("{} {{}}", cname);
    }
    let next_depth = inst_depth + 1;
    let total = slots.len();
    let shown = total.min(INSTANCE_MAX_FIELDS);
    let mut parts: Vec<String> = Vec::with_capacity(shown + usize::from(total > shown));
    for (idx, v) in slots.iter().take(shown).enumerate() {
        let name = names
            .get(idx)
            .map(|s| s.as_str())
            .unwrap_or("<unnamed slot>");
        parts.push(format!(
            "{}: {}",
            name,
            display_value_inner(v, seen, next_depth)
        ));
    }
    if total > shown {
        parts.push(format!("... {} more fields", total - shown));
    }
    format!("{} {{{}}}", cname, parts.join(", "))
}

fn display_value_inner(
    v: &Value,
    seen: &mut collections::FxHashSet<u64>,
    inst_depth: usize,
) -> String {
    let _guard = match enter_value_recursion() {
        Some(g) => g,
        None => return "…".to_string(),
    };
    if let Some(id) = ref_id(v) {
        if !seen.insert(id) {
            return match v {
                Value::List(_) | Value::VecDyn(_) => "[...]".to_string(),
                Value::Map(_) => "map{...}".to_string(),
                Value::Set(_) => "set{...}".to_string(),
                Value::Tuple(_) => "(...)".to_string(),
                _ => "...".to_string(),
            };
        }
    }
    let elem_cap = if inst_depth > 0 {
        Some(INSTANCE_MAX_ELEMS)
    } else {
        None
    };
    let out = match v {
        Value::Int(i) => i.to_string(),
        Value::Float(f) => {
            if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 {
                format!("{:.1}", f)
            } else {
                format!("{}", f)
            }
        }
        Value::Bool(b) => b.to_string(),
        Value::Str(s) => format_bounded_str(s.as_ref(), inst_depth),
        Value::Null => "null".to_string(),
        Value::Ptr(addr) => format!("ptr({:#x})", addr),
        Value::Weak(_) => "weak".to_string(),
        Value::List(d) | Value::VecDyn(d) => {
            let (items, omitted) = {
                let g = d.lock().unwrap();
                let len = g.len();
                match elem_cap {
                    Some(cap) if len > cap => (g.iter_values().take(cap).collect(), len - cap),
                    _ => (g.clone_items(), 0),
                }
            };
            let mut rendered: Vec<String> = items
                .iter()
                .map(|it| display_value_inner(it, seen, inst_depth))
                .collect();
            if omitted > 0 {
                rendered.push(format!("... {} more", omitted));
            }
            format!("[{}]", rendered.join(", "))
        }
        Value::Stack(d) => {
            let (raw, omitted) = {
                let g = d.lock().unwrap();
                let len = g.items.len();
                match elem_cap {
                    Some(cap) if len > cap => (g.items[len - cap..].to_vec(), len - cap),
                    _ => (g.items.clone(), 0),
                }
            };
            let mut items: Vec<String> = raw
                .iter()
                .rev()
                .map(|it| display_value_inner(it, seen, inst_depth))
                .collect();
            if omitted > 0 {
                items.push(format!("... {} more", omitted));
            }
            format!("stack({})", items.join(", "))
        }
        Value::Queue(d) => {
            let (items, omitted) = {
                let g = d.lock().unwrap();
                let len = g.items.len();
                match elem_cap {
                    Some(cap) if len > cap => {
                        (g.items.iter().take(cap).cloned().collect(), len - cap)
                    }
                    _ => (g.items.iter().cloned().collect::<Vec<_>>(), 0),
                }
            };
            let mut rendered: Vec<String> = items
                .iter()
                .map(|it| display_value_inner(it, seen, inst_depth))
                .collect();
            if omitted > 0 {
                rendered.push(format!("... {} more", omitted));
            }
            format!("queue({})", rendered.join(", "))
        }
        Value::Deque(d) => {
            let (items, omitted) = {
                let g = d.lock().unwrap();
                let len = g.items.len();
                match elem_cap {
                    Some(cap) if len > cap => {
                        (g.items.iter().take(cap).cloned().collect(), len - cap)
                    }
                    _ => (g.items.iter().cloned().collect::<Vec<_>>(), 0),
                }
            };
            let mut rendered: Vec<String> = items
                .iter()
                .map(|it| display_value_inner(it, seen, inst_depth))
                .collect();
            if omitted > 0 {
                rendered.push(format!("... {} more", omitted));
            }
            format!("deque({})", rendered.join(", "))
        }
        Value::LinkedList(d) | Value::SinglyList(d) | Value::DoublyList(d) => {
            let mut vals = Vec::new();
            let mut omitted = 0usize;
            let mut cur = d.lock().unwrap().head.clone();
            while let Some(n) = cur {
                let (val, next) = {
                    let node = n.lock().unwrap();
                    let next = node.next.clone();
                    let take = elem_cap.is_none_or(|cap| vals.len() < cap);
                    (if take { Some(node.value.clone()) } else { None }, next)
                };
                if let Some(v) = val {
                    vals.push(v);
                } else {
                    omitted += 1;
                }
                cur = next;
            }
            let mut out: Vec<String> = vals
                .iter()
                .map(|it| display_value_inner(it, seen, inst_depth))
                .collect();
            if omitted > 0 {
                out.push(format!("... {} more", omitted));
            }
            let kind = match v {
                Value::LinkedList(_) => "linked_list",
                Value::SinglyList(_) => "singly_linked_list",
                _ => "doubly_linked_list",
            };
            format!("{}[{}]", kind, out.join(", "))
        }
        Value::Map(d) => {
            let (display_override, visible, omitted) = {
                let g = d.lock().unwrap();
                let mut override_str = None;
                for (k, v) in g.iter_entries() {
                    if k.display() == "__display__" {
                        if let Value::Str(s) = v {
                            override_str = Some(s.to_string());
                            break;
                        }
                    }
                }
                if override_str.is_some() {
                    (override_str, Vec::new(), 0usize)
                } else {
                    let mut vis = Vec::new();
                    let mut om = 0usize;
                    for (k, v) in g.iter_entries() {
                        // V8: only hide known internal operator-hook callables
                        // (e.g. `__add__`..`__str__` on numeric stdlib maps);
                        // user data keys starting with `__` (such as `__secret`)
                        // must always remain visible in `display()` / `string()`.
                        if is_hidden_operator_hook(&k.display(), v) {
                            continue;
                        }
                        if elem_cap.is_none_or(|cap| vis.len() < cap) {
                            vis.push((k.to_owned_key(), v.clone()));
                        } else {
                            om += 1;
                        }
                    }
                    (None, vis, om)
                }
            };
            if let Some(s) = display_override {
                format_bounded_str(&s, inst_depth)
            } else {
                let mut parts: Vec<String> = visible
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{}: {}",
                            format_bounded_str(&k.display(), inst_depth),
                            display_value_inner(v, seen, inst_depth)
                        )
                    })
                    .collect();
                if omitted > 0 {
                    parts.push(format!("... {} more", omitted));
                }
                format!("map{{{}}}", parts.join(", "))
            }
        }
        Value::Set(d) => {
            let (items, omitted) = {
                let g = d.lock().unwrap();
                let len = g.items.len();
                match elem_cap {
                    Some(cap) if len > cap => (g.items[..cap].to_vec(), len - cap),
                    _ => (g.items.clone(), 0),
                }
            };
            let mut parts: Vec<String> = items
                .iter()
                .map(|it| display_value_inner(it, seen, inst_depth))
                .collect();
            if omitted > 0 {
                parts.push(format!("... {} more", omitted));
            }
            format!("set{{{}}}", parts.join(", "))
        }
        Value::Tuple(t) => {
            let (items, omitted) = {
                let g = t.lock().unwrap();
                let len = g.0.len();
                match elem_cap {
                    Some(cap) if len > cap => (g.0[..cap].to_vec(), len - cap),
                    _ => (g.0.clone(), 0),
                }
            };
            let mut parts: Vec<String> = items
                .iter()
                .map(|it| display_value_inner(it, seen, inst_depth))
                .collect();
            if omitted > 0 {
                parts.push(format!("... {} more", omitted));
            }
            format!("({})", parts.join(", "))
        }
        Value::BinTree(d) => {
            let all = d.lock().unwrap().inorder();
            let (slice, omitted) = match elem_cap {
                Some(cap) if all.len() > cap => (&all[..cap], all.len() - cap),
                _ => (all.as_slice(), 0),
            };
            let mut parts: Vec<String> = slice
                .iter()
                .map(|it| display_value_inner(it, seen, inst_depth))
                .collect();
            if omitted > 0 {
                parts.push(format!("... {} more", omitted));
            }
            format!("binary_tree[{}]", parts.join(", "))
        }
        Value::Bst(d) => {
            let all = d.lock().unwrap().inorder();
            let (slice, omitted) = match elem_cap {
                Some(cap) if all.len() > cap => (&all[..cap], all.len() - cap),
                _ => (all.as_slice(), 0),
            };
            let mut parts: Vec<String> = slice
                .iter()
                .map(|it| display_value_inner(it, seen, inst_depth))
                .collect();
            if omitted > 0 {
                parts.push(format!("... {} more", omitted));
            }
            format!("bst[{}]", parts.join(", "))
        }
        Value::Heap(d) => {
            let (items, omitted) = {
                let g = d.lock().unwrap();
                let len = g.items.len();
                match elem_cap {
                    Some(cap) if len > cap => (g.items[..cap].to_vec(), len - cap),
                    _ => (g.items.clone(), 0),
                }
            };
            let mut parts: Vec<String> = items
                .iter()
                .map(|it| display_value_inner(it, seen, inst_depth))
                .collect();
            if omitted > 0 {
                parts.push(format!("... {} more", omitted));
            }
            format!("heap[{}]", parts.join(", "))
        }
        Value::PrioQueue(d) => {
            let (pairs, omitted) = {
                let g = d.lock().unwrap();
                let len = g.items.len();
                let take = elem_cap.map_or(len, |cap| len.min(cap));
                let pairs: Vec<(Value, f64)> = g
                    .items
                    .iter()
                    .take(take)
                    .map(|it| (it.value.clone(), it.prio))
                    .collect();
                (pairs, len - take)
            };
            let mut parts: Vec<String> = pairs
                .iter()
                .map(|(val, prio)| {
                    format!(
                        "{}@{}",
                        display_value_inner(val, seen, inst_depth),
                        display_prio(*prio)
                    )
                })
                .collect();
            if omitted > 0 {
                parts.push(format!("... {} more", omitted));
            }
            format!("priority_queue({})", parts.join(", "))
        }
        Value::Graph(d) => {
            let d = d.lock().unwrap();
            format!(
                "graph({} nodes, {} edges, {})",
                d.nodes.len(),
                d.edge_count(),
                if d.directed { "directed" } else { "undirected" }
            )
        }
        Value::HashTable(d) => {
            let d = d.lock().unwrap();
            format!(
                "hash_table({} entries, {} buckets)",
                d.size,
                d.buckets.len()
            )
        }
        Value::Trie(d) => {
            let d = d.lock().unwrap();
            format!("trie({} words)", d.count)
        }
        Value::Matrix(d) => {
            let (rows_n, cols_n, shown_rows, shown_cols, sampled) = {
                let g = d.lock().unwrap();
                let sr = elem_cap.map_or(g.rows, |cap| g.rows.min(cap));
                let sc = elem_cap.map_or(g.cols, |cap| g.cols.min(cap));
                let mut buf = Vec::with_capacity(sr * sc);
                for r in 0..sr {
                    let base = r * g.cols;
                    buf.extend_from_slice(&g.data[base..base + sc]);
                }
                (g.rows, g.cols, sr, sc, buf)
            };
            let mut rows: Vec<String> = (0..shown_rows)
                .map(|r| {
                    let mut row: Vec<String> = (0..shown_cols)
                        .map(|c| {
                            display_value_inner(
                                &Value::Float(sampled[r * shown_cols + c]),
                                seen,
                                inst_depth,
                            )
                        })
                        .collect();
                    if cols_n > shown_cols {
                        row.push(format!("... {} more", cols_n - shown_cols));
                    }
                    format!("[{}]", row.join(", "))
                })
                .collect();
            if rows_n > shown_rows {
                rows.push(format!("... {} more rows", rows_n - shown_rows));
            }
            format!("matrix[{}]", rows.join(", "))
        }
        Value::Vector(d) => {
            let (data, omitted) = {
                let g = d.lock().unwrap();
                let len = g.data.len();
                match elem_cap {
                    Some(cap) if len > cap => (g.data[..cap].to_vec(), len - cap),
                    _ => (g.data.clone(), 0),
                }
            };
            let mut items: Vec<String> = data
                .iter()
                .map(|v| display_value_inner(&Value::Float(*v), seen, inst_depth))
                .collect();
            if omitted > 0 {
                items.push(format!("... {} more", omitted));
            }
            format!("vector[{}]", items.join(", "))
        }
        Value::Bytes(d) => {
            let len = d.lock().unwrap().len();
            format!("<bytes len={}>", len)
        }
        Value::IoBuf(d) => {
            let g = d.inner.lock().unwrap();
            format!("<iobuf len={} cap={}>", g.len, g.slab.capacity())
        }
        Value::ArenaSlice(d) => {
            format!("<arena_slice offset={} len={}>", d.offset, d.len)
        }
        Value::ListView(v) => match v.snapshot() {
            Ok(items) => {
                let (shown, omitted) = match elem_cap {
                    Some(cap) if items.len() > cap => (&items[..cap], items.len() - cap),
                    _ => (&items[..], 0),
                };
                let mut parts: Vec<String> = shown
                    .iter()
                    .map(|it| display_value_inner(it, seen, inst_depth))
                    .collect();
                if omitted > 0 {
                    parts.push(format!("... {} more", omitted));
                }
                format!("[{}]", parts.join(", "))
            }
            Err(_) => format!(
                "<list_view offset={} len={} stride={}>",
                v.offset, v.len, v.stride
            ),
        },
        Value::Ring(d) => {
            let (items, omitted) = {
                let g = d.lock().unwrap();
                let len = g.items.len();
                match elem_cap {
                    Some(cap) if len > cap => {
                        (g.items.iter().take(cap).cloned().collect(), len - cap)
                    }
                    _ => (g.items.iter().cloned().collect::<Vec<_>>(), 0),
                }
            };
            let mut parts: Vec<String> = items
                .iter()
                .map(|it| display_value_inner(it, seen, inst_depth))
                .collect();
            if omitted > 0 {
                parts.push(format!("... {} more", omitted));
            }
            format!("ring_buffer[{}]", parts.join(", "))
        }
        Value::WeakMap(d) => {
            let live = d.lock().unwrap().live_len();
            format!("weak_map(len={})", live)
        }
        Value::FixedArray(d) => {
            let (items, omitted) = {
                let g = d.lock().unwrap();
                let len = g.items.len();
                match elem_cap {
                    Some(cap) if len > cap => (g.items[..cap].to_vec(), len - cap),
                    _ => (g.items.clone(), 0),
                }
            };
            let mut parts: Vec<String> = items
                .iter()
                .map(|it| display_value_inner(it, seen, inst_depth))
                .collect();
            if omitted > 0 {
                parts.push(format!("... {} more", omitted));
            }
            format!("fixed_array[{}]", parts.join(", "))
        }
        Value::Bag(d) => {
            let (counts, omitted) = {
                let g = d.lock().unwrap();
                let len = g.counts.len();
                match elem_cap {
                    Some(cap) if len > cap => (g.counts[..cap].to_vec(), len - cap),
                    _ => (g.counts.clone(), 0),
                }
            };
            let mut parts: Vec<String> = counts
                .iter()
                .map(|(v, n)| format!("{}: {}", display_value_inner(v, seen, inst_depth), n))
                .collect();
            if omitted > 0 {
                parts.push(format!("... {} more", omitted));
            }
            format!("bag{{{}}}", parts.join(", "))
        }
        Value::RefBox(d) => {
            let inner = d.lock().unwrap().value.clone();
            format!("ref({})", display_value_inner(&inner, seen, inst_depth))
        }
        Value::Option(o) => match o {
            Some(v) => format!("some({})", display_value_inner(&v.0, seen, inst_depth)),
            None => "none".to_string(),
        },
        Value::Result(r) => match &r.0 {
            Ok(v) => format!("ok({})", display_value_inner(v, seen, inst_depth)),
            Err(v) => format!("err({})", display_value_inner(v, seen, inst_depth)),
        },
        Value::Function(f) => match &f.proto.name {
            Some(n) => format!("<fn {}>", n),
            None => "<fn>".to_string(),
        },
        Value::VFunc(f) => match &f.name {
            Some(n) => format!("<vfn {}>", n),
            None => "<vfn>".to_string(),
        },
        Value::Native(n) => format!("<native {}>", n.name),
        Value::NativeClosure(n) => format!("<native {}>", n.name),
        Value::Class(c) => format!("<class {}>", c.name),
        Value::VClass(c) => format!("<vclass {}>", c.name),
        Value::Instance(i) => {
            let (class, slots) = {
                let i = i.lock().unwrap();
                (i.class.clone(), i.slots.clone())
            };
            format_instance_slots(&class.name, &class.slot_names, &slots, seen, inst_depth)
        }
        Value::VInstance(i) => {
            let (class, slots) = {
                let i = i.lock().unwrap();
                (i.class.clone(), i.slots.clone())
            };
            format_instance_slots(&class.name, &class.slot_names, &slots, seen, inst_depth)
        }
        Value::Task(t) => format!("<task {}>", t.id),
        Value::Channel(_) => "<channel>".to_string(),
        Value::MutexVal(_) => "<mutex>".to_string(),
        Value::RwLockVal(_) => "<rwlock>".to_string(),
        Value::AtomicInt(a) => format!(
            "atomic_int({})",
            a.load(std::sync::atomic::Ordering::SeqCst)
        ),
        Value::Database(d) => {
            let path = d.lock().map(|g| g.path.clone()).unwrap_or_default();
            format!("<database {}>", path)
        }
        Value::Cfn(f) => match &f.name {
            Some(n) => format!("<fn {}>", n),
            None => "<fn>".to_string(),
        },
        Value::CClass(c) => format!("<class {}>", c.name),
        Value::CInstance(i) => {
            let (class, slots) = {
                let i = i.lock().unwrap();
                (i.class.clone(), i.slots.clone())
            };
            format_instance_slots(&class.name, &class.slot_names, &slots, seen, inst_depth)
        }
    };
    if let Some(id) = ref_id(v) {
        seen.remove(&id);
    }
    out
}

fn display_prio(p: f64) -> String {
    if p.fract() == 0.0 && p.abs() < 1e15 {
        format!("{:.1}", p)
    } else {
        format!("{}", p)
    }
}

/// Deep copy. Primitives copy; reference types are rebuilt so mutating the
/// clone never touches the original.
pub fn deep_clone(v: &Value) -> Value {
    let mut memo = collections::FxHashMap::default();
    deep_clone_inner(v, &mut memo)
}

/// Deep clone that preserves cycles (audit A-14).
///
/// `memo` maps the identity of a container to the **clone** standing in for it.
/// A back-reference therefore resolves to the new value, so the copy is a
/// cyclic copy rather than an alias of the original. The previous version kept
/// a `HashSet` of visited ids and returned `v.clone()` on a revisit, which meant
/// `a.push(a); b = a.clone()` left `b[0]` pointing at `a` — mutating through the
/// clone silently mutated the original.
///
/// Containers are registered *before* their children are cloned; that is what
/// lets a self-reference resolve to the half-built clone. It also means a value
/// reachable by two paths is shared in the copy rather than duplicated, which
/// is what `copy.deepcopy`-style semantics call for.
fn deep_clone_inner(v: &Value, memo: &mut collections::FxHashMap<u64, Value>) -> Value {
    let _guard = match enter_value_recursion() {
        Some(g) => g,
        None => return v.clone(),
    };
    use crate::value::collections as c;
    if let Some(id) = ref_id(v) {
        if let Some(done) = memo.get(&id) {
            return done.clone();
        }
    }
    // Publish `handle` as the clone of `v` before filling it in.
    macro_rules! register {
        ($handle:expr) => {
            if let Some(id) = ref_id(v) {
                memo.insert(id, $handle.clone());
            }
        };
    }
    match v {
        Value::Int(_)
        | Value::Float(_)
        | Value::Bool(_)
        | Value::Ptr(_)
        | Value::Str(_)
        | Value::Null => v.clone(),
        Value::Weak(_) => v.clone(),
        Value::List(d) => {
            if let Some(fast) = d.lock().unwrap().deep_clone_data() {
                let nd = new_ref(fast);
                register!(Value::List(nd.clone()));
                return Value::List(nd);
            }
            let items = d.lock().unwrap().clone_items();
            let nd = new_ref(c::VecData::default());
            register!(Value::List(nd.clone()));
            let items: Vec<Value> = items.iter().map(|it| deep_clone_inner(it, memo)).collect();
            nd.lock().unwrap().set_items(items);
            Value::List(nd)
        }
        Value::VecDyn(d) => {
            if let Some(fast) = d.lock().unwrap().deep_clone_data() {
                let nd = new_ref(fast);
                register!(Value::VecDyn(nd.clone()));
                return Value::VecDyn(nd);
            }
            let items = d.lock().unwrap().clone_items();
            let nd = new_ref(c::VecData::default());
            register!(Value::VecDyn(nd.clone()));
            let items: Vec<Value> = items.iter().map(|it| deep_clone_inner(it, memo)).collect();
            nd.lock().unwrap().set_items(items);
            Value::VecDyn(nd)
        }
        Value::Stack(d) => {
            let items = d.lock().unwrap().items.clone();
            let nd = new_ref(c::StackData::default());
            register!(Value::Stack(nd.clone()));
            let items: Vec<Value> = items.iter().map(|it| deep_clone_inner(it, memo)).collect();
            nd.lock().unwrap().items = items;
            Value::Stack(nd)
        }
        Value::Queue(d) => {
            let items: Vec<Value> = d.lock().unwrap().items.iter().cloned().collect();
            let nd = new_ref(c::QueueData::default());
            register!(Value::Queue(nd.clone()));
            let items: Vec<Value> = items.iter().map(|it| deep_clone_inner(it, memo)).collect();
            nd.lock().unwrap().items = items.into();
            Value::Queue(nd)
        }
        Value::Deque(d) => {
            let items: Vec<Value> = d.lock().unwrap().items.iter().cloned().collect();
            let nd = new_ref(c::DequeData::default());
            register!(Value::Deque(nd.clone()));
            let items: Vec<Value> = items.iter().map(|it| deep_clone_inner(it, memo)).collect();
            nd.lock().unwrap().items = items.into();
            Value::Deque(nd)
        }
        Value::LinkedList(_) | Value::SinglyList(_) | Value::DoublyList(_) => {
            let (head, kind) = match v {
                Value::LinkedList(d) => (d.lock().unwrap().head.clone(), 0),
                Value::SinglyList(d) => (d.lock().unwrap().head.clone(), 1),
                Value::DoublyList(d) => (d.lock().unwrap().head.clone(), 2),
                _ => unreachable!(),
            };
            let mut raw = Vec::new();
            let mut cur = head;
            while let Some(n) = cur {
                let (val, next) = {
                    let node = n.lock().unwrap();
                    (node.value.clone(), node.next.clone())
                };
                raw.push(val);
                cur = next;
            }
            let nd = new_ref(match kind {
                0 => c::ListData::linked(),
                1 => c::ListData::singly(),
                _ => c::ListData::doubly(),
            });
            let handle = match kind {
                0 => Value::LinkedList(nd.clone()),
                1 => Value::SinglyList(nd.clone()),
                _ => Value::DoublyList(nd.clone()),
            };
            register!(handle);
            let cloned: Vec<Value> = raw.iter().map(|it| deep_clone_inner(it, memo)).collect();
            {
                let mut w = nd.lock().unwrap();
                for it in cloned {
                    w.push_back(it);
                }
            }
            handle
        }
        Value::Map(d) => {
            let (entries, namespace, ns_name, frozen, enum_variant) = {
                let guard = d.lock().unwrap();
                (
                    guard.clone_entries(),
                    guard.namespace,
                    guard.namespace_name().map(str::to_string),
                    guard.cloned_frozen(),
                    guard.enum_variant,
                )
            };
            let nd = new_ref(c::MapData::default());
            register!(Value::Map(nd.clone()));
            let cloned: Vec<(c::MapKey, Value)> = entries
                .iter()
                .map(|(k, vv)| (k.clone(), deep_clone_inner(vv, memo)))
                .collect();
            // A cloned module namespace stays a namespace (read-only, with
            // the same frozen constants and alias name); a cloned enum variant
            // preserves its sealed variant identity.
            *nd.lock().unwrap() = if namespace {
                c::MapData::named_namespace(ns_name, cloned, frozen)
            } else {
                let mut m = c::MapData::from_entries(cloned);
                m.enum_variant = enum_variant;
                m
            };
            Value::Map(nd)
        }
        Value::Set(d) => {
            let items = d.lock().unwrap().items.clone();
            let nd = new_ref(c::SetData::default());
            register!(Value::Set(nd.clone()));
            let items: Vec<Value> = items.iter().map(|it| deep_clone_inner(it, memo)).collect();
            *nd.lock().unwrap() = c::SetData::from_items(items);
            Value::Set(nd)
        }
        Value::Tuple(t) => {
            let items = t.lock().unwrap().0.clone();
            let nd = new_ref(TupleData::default());
            register!(Value::Tuple(nd.clone()));
            let items: Vec<Value> = items.iter().map(|it| deep_clone_inner(it, memo)).collect();
            nd.lock().unwrap().0 = items;
            Value::Tuple(nd)
        }
        Value::Bst(d) => {
            let items = d.lock().unwrap().inorder();
            let nd = new_ref(c::BstData::new());
            register!(Value::Bst(nd.clone()));
            let cloned: Vec<Value> = items.iter().map(|it| deep_clone_inner(it, memo)).collect();
            {
                let mut w = nd.lock().unwrap();
                for it in cloned {
                    let _ = w.insert(it);
                }
            }
            Value::Bst(nd)
        }
        Value::BinTree(d) => {
            let items = d.lock().unwrap().level_order();
            let nd = new_ref(c::BinTreeData::new());
            register!(Value::BinTree(nd.clone()));
            let cloned: Vec<Value> = items.iter().map(|it| deep_clone_inner(it, memo)).collect();
            {
                let mut w = nd.lock().unwrap();
                for it in cloned {
                    let _ = w.insert(it);
                }
            }
            Value::BinTree(nd)
        }
        Value::Heap(d) => {
            let (items, min) = {
                let d = d.lock().unwrap();
                (d.items.clone(), d.min)
            };
            let nd = new_ref(c::HeapData {
                items: Vec::new(),
                min,
            });
            register!(Value::Heap(nd.clone()));
            let items: Vec<Value> = items.iter().map(|it| deep_clone_inner(it, memo)).collect();
            nd.lock().unwrap().items = items;
            Value::Heap(nd)
        }
        Value::PrioQueue(d) => {
            let (items, min) = {
                let d = d.lock().unwrap();
                (
                    d.items
                        .iter()
                        .map(|it| (it.value.clone(), it.prio))
                        .collect::<Vec<_>>(),
                    d.min,
                )
            };
            let nd = new_ref(c::PrioQueueData::new(min));
            register!(Value::PrioQueue(nd.clone()));
            let cloned: Vec<(Value, f64)> = items
                .iter()
                .map(|(val, prio)| (deep_clone_inner(val, memo), *prio))
                .collect();
            {
                let mut w = nd.lock().unwrap();
                for (val, prio) in cloned {
                    let _ = w.push(val, prio);
                }
            }
            Value::PrioQueue(nd)
        }
        Value::Graph(d) => {
            // Snapshot under the lock, then recurse with the lock released
            // (audit A-7): a node value can be the graph itself, and
            // `GraphData::deep_clone` would re-lock the same non-reentrant
            // mutex the caller holds.
            let (directed, nodes, adj) = {
                let g = d.lock().unwrap();
                (g.directed, g.nodes.clone(), g.adj.clone())
            };
            let nd = new_ref(c::GraphData {
                directed,
                nodes: Vec::new(),
                adj,
            });
            register!(Value::Graph(nd.clone()));
            let nodes: Vec<Value> = nodes.iter().map(|n| deep_clone_inner(n, memo)).collect();
            nd.lock().unwrap().nodes = nodes;
            Value::Graph(nd)
        }
        Value::HashTable(d) => {
            let (buckets, size) = {
                let d = d.lock().unwrap();
                (d.buckets.clone(), d.size)
            };
            let nd = new_ref(c::HashTableData {
                buckets: Vec::new(),
                size,
            });
            register!(Value::HashTable(nd.clone()));
            let cloned: Vec<Vec<(c::MapKey, Value)>> = buckets
                .iter()
                .map(|b| {
                    b.iter()
                        .map(|(k, vv)| (k.clone(), deep_clone_inner(vv, memo)))
                        .collect()
                })
                .collect();
            nd.lock().unwrap().buckets = cloned;
            Value::HashTable(nd)
        }
        Value::Trie(d) => {
            let words = d.lock().unwrap().all_words();
            let nd = new_acyclic_ref(c::TrieData::new());
            register!(Value::Trie(nd.clone()));
            {
                let mut w = nd.lock().unwrap();
                for wd in words {
                    let _ = w.insert(&wd);
                }
            }
            Value::Trie(nd)
        }
        Value::Matrix(d) => {
            let d = d.lock().unwrap();
            Value::Matrix(new_acyclic_ref(c::MatrixData {
                rows: d.rows,
                cols: d.cols,
                data: d.data.clone(),
            }))
        }
        Value::Vector(d) => {
            let d = d.lock().unwrap();
            Value::Vector(new_acyclic_ref(c::VectorData {
                data: d.data.clone(),
            }))
        }
        Value::Bytes(d) => {
            let data = d.lock().unwrap().clone();
            Value::Bytes(new_acyclic_ref(data))
        }
        Value::IoBuf(d) => {
            let g = d.inner.lock().unwrap();
            let cap = g.slab.capacity();
            let nb = IoBufData::with_capacity(cap).unwrap_or_else(|_| IoBufData {
                inner: FastMutex::new(IoBufInner {
                    slab: OffHeapSlab {
                        mmap_ptr: None,
                        mapped_len: 0,
                        fallback: Vec::new(),
                    },
                    len: 0,
                    cursor: 0,
                }),
            });
            {
                let mut ng = nb.inner.lock().unwrap();
                let copy_len = g.len.min(ng.slab.capacity());
                ng.slab.as_mut_slice()[..copy_len].copy_from_slice(&g.slab.as_slice()[..copy_len]);
                ng.len = copy_len;
                ng.cursor = g.cursor.min(copy_len);
            }
            Value::IoBuf(Arc::new(nb))
        }
        Value::ArenaSlice(d) => Value::ArenaSlice(d.clone()),
        Value::ListView(v) => {
            let items = v.snapshot().unwrap_or_default();
            let cloned: Vec<Value> = items.iter().map(|it| deep_clone_inner(it, memo)).collect();
            let len = cloned.len();
            let nd = new_ref(c::VecData::from_items(cloned));
            Value::ListView(Arc::new(ListViewData {
                data: nd,
                offset: 0,
                len,
                stride: 1,
            }))
        }
        Value::Ring(d) => {
            let (cap, items) = {
                let d = d.lock().unwrap();
                (d.cap, d.items.iter().cloned().collect::<Vec<_>>())
            };
            let nd = new_ref(c::RingData {
                cap,
                items: Default::default(),
            });
            register!(Value::Ring(nd.clone()));
            let items: Vec<Value> = items.iter().map(|it| deep_clone_inner(it, memo)).collect();
            nd.lock().unwrap().items = items.into();
            Value::Ring(nd)
        }
        Value::Bag(d) => {
            let counts = d.lock().unwrap().counts.clone();
            let nd = new_ref(c::BagData::default());
            register!(Value::Bag(nd.clone()));
            let counts: Vec<(Value, usize)> = counts
                .iter()
                .map(|(vv, n)| (deep_clone_inner(vv, memo), *n))
                .collect();
            nd.lock().unwrap().counts = counts;
            Value::Bag(nd)
        }
        Value::RefBox(d) => {
            let inner = d.lock().unwrap().value.clone();
            let nd = new_ref(c::RefBoxData { value: Value::Null });
            register!(Value::RefBox(nd.clone()));
            nd.lock().unwrap().value = deep_clone_inner(&inner, memo);
            Value::RefBox(nd)
        }
        Value::WeakMap(d) => {
            let entries = {
                let mut g = d.lock().unwrap();
                g.prune();
                g.entries.clone()
            };
            let nd = new_ref(c::WeakMapData::default());
            register!(Value::WeakMap(nd.clone()));
            let cloned = entries
                .into_iter()
                .map(|(id, w, val)| (id, w, deep_clone_inner(&val, memo)))
                .collect();
            nd.lock().unwrap().entries = cloned;
            Value::WeakMap(nd)
        }
        Value::FixedArray(d) => {
            let items = d.lock().unwrap().items.clone();
            let nd = new_ref(c::FixedArrayData { items: Vec::new() });
            register!(Value::FixedArray(nd.clone()));
            let cloned: Vec<Value> = items.iter().map(|it| deep_clone_inner(it, memo)).collect();
            nd.lock().unwrap().items = cloned;
            Value::FixedArray(nd)
        }
        Value::Instance(i) => {
            let (class, slots) = {
                let i = i.lock().unwrap();
                (i.class.clone(), i.slots.clone())
            };
            let nd = new_ref(InstanceData {
                class,
                slots: Vec::new(),
            });
            register!(Value::Instance(nd.clone()));
            let slots: Vec<Value> = slots.iter().map(|vv| deep_clone_inner(vv, memo)).collect();
            nd.lock().unwrap().slots = slots;
            Value::Instance(nd)
        }
        Value::VInstance(i) => {
            let (class, slots) = {
                let i = i.lock().unwrap();
                (i.class.clone(), i.slots.clone())
            };
            let nd = new_ref(VmInstanceData {
                class,
                slots: Vec::new(),
            });
            register!(Value::VInstance(nd.clone()));
            let slots: Vec<Value> = slots.iter().map(|v| deep_clone_inner(v, memo)).collect();
            nd.lock().unwrap().slots = slots;
            Value::VInstance(nd)
        }
        Value::CInstance(i) => {
            let (class, slots) = {
                let i = i.lock().unwrap();
                (i.class.clone(), i.slots.clone())
            };
            let nd = new_ref(CompiledInstanceData {
                class_id: class.class_id,
                class,
                slots: Vec::new(),
            });
            register!(Value::CInstance(nd.clone()));
            let slots: Vec<Value> = slots.iter().map(|vv| deep_clone_inner(vv, memo)).collect();
            nd.lock().unwrap().slots = slots;
            Value::CInstance(nd)
        }
        // identity types: the clone aliases, matching reference semantics
        Value::Function(_)
        | Value::Native(_)
        | Value::NativeClosure(_)
        | Value::VFunc(_)
        | Value::Class(_)
        | Value::VClass(_)
        | Value::Cfn(_)
        | Value::CClass(_)
        | Value::Task(_)
        | Value::Channel(_)
        | Value::MutexVal(_)
        | Value::RwLockVal(_)
        | Value::AtomicInt(_)
        | Value::Database(_) => v.clone(),
        Value::Option(o) => match o {
            Some(v) => Value::some(deep_clone_inner(&v.0, memo)),
            None => Value::Option(None),
        },
        Value::Result(r) => match &r.0 {
            Ok(v) => Value::ok(deep_clone_inner(v, memo)),
            Err(v) => Value::err(deep_clone_inner(v, memo)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_layout_is_16_bytes() {
        assert_eq!(std::mem::size_of::<ThinArcStr>(), 8);
        assert_eq!(std::mem::size_of::<Value>(), 16);
    }

    #[test]
    fn thin_arc_str_semantics_and_concurrency() {
        let e1 = ThinArcStr::from("");
        let e2 = ThinArcStr::empty();
        assert!(e1.is_empty());
        assert_eq!(e1.as_str(), "");
        assert!(e1.ptr_eq(&e2));
        assert_eq!(e1.clone(), e2);

        let u = ThinArcStr::from("hello 🌍 café");
        assert_eq!(u.as_str(), "hello 🌍 café");
        let u2 = u.clone();
        assert!(u.ptr_eq(&u2));
        assert_eq!(u, u2);
        assert_ne!(u, e1);

        let mut handles = Vec::new();
        for _ in 0..4 {
            let c = u.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..200 {
                    let c2 = c.clone();
                    assert_eq!(c2.as_str(), "hello 🌍 café");
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn fast_mutex_single_threaded_reentrancy_and_multithreaded_stress() {
        let cell = Arc::new(FastMutex::new(10i64));
        {
            let mut g = cell.lock().unwrap();
            *g += 5;
            assert!(matches!(cell.try_lock(), Err(TryLockError::WouldBlock)));
        }
        assert_eq!(*cell.lock().unwrap(), 15);

        let mut handles = Vec::new();
        for _ in 0..8 {
            let c = cell.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..500 {
                    let mut g = c.lock().unwrap();
                    *g += 1;
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert!(is_multithreaded());
        assert_eq!(*cell.lock().unwrap(), 15 + 8 * 500);
    }

    /// SEC-V3: deep nested values built at runtime must not abort a default
    /// 2 MB thread stack in display / equality / deep_clone or teardown.
    #[test]
    fn deep_value_walks_are_bounded_on_2mb_stack() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let deep = |n: usize| {
                    let mut v = Value::Int(1);
                    for _ in 0..n {
                        v = collections::make_list(vec![v]);
                    }
                    v
                };
                let a = deep(20_000);
                let s = display_value(&a);
                assert!(!s.is_empty());
                assert!(s.contains('…'), "expected elision marker in deep tail");

                let b = deep(20_000);
                let c = deep(20_000);
                assert!(!values_equal(&b, &c));

                let cloned = deep_clone(&b);
                let s2 = display_value(&cloned);
                assert!(!s2.is_empty());

                // Degenerate ascending BST spine: iterative walk, iterative
                // remove, and iterative Drop must stay safely within 2 MB.
                let mut bst = collections::BstData::new();
                for i in 0..10_000i64 {
                    bst.insert(Value::Int(i)).unwrap();
                }
                assert_eq!(bst.inorder().len(), 10_000);
                bst.remove(&Value::Int(9_999)).unwrap();
                bst.remove(&Value::Int(0)).unwrap();
                assert_eq!(bst.len, 9_998);
                drop(bst);

                // Long-key Trie: iterative all_words, iterative clear, and
                // iterative Drop must stay safely within 2 MB.
                let mut trie = collections::TrieData::new();
                let long_word = "a".repeat(20_000);
                trie.insert(&long_word).unwrap();
                let words = trie.all_words();
                assert_eq!(words.len(), 1);
                assert_eq!(words[0].len(), 20_000);
                trie.method("clear", &[]).unwrap();
                assert_eq!(trie.count, 0);
                trie.insert(&long_word).unwrap();
                drop(trie);

                // Nested LinkedList and alternating List -> BinTree -> List
                // chains must not mutually recurse on teardown.
                let mut ll_nested = Value::Int(1);
                for _ in 0..5_000 {
                    let mut ll = collections::ListData::linked();
                    ll.push_back(ll_nested);
                    ll_nested = Value::LinkedList(new_ref(ll));
                }
                drop(ll_nested);

                let mut bt_nested = Value::Int(1);
                for _ in 0..5_000 {
                    let mut bt = collections::BinTreeData::new();
                    bt.insert(bt_nested).unwrap();
                    bt_nested = collections::make_list(vec![Value::BinTree(new_ref(bt))]);
                }
                drop(bt_nested);

                // Audit A-6: 100k-deep Tuple, Option, Result (Ok/Err), and
                // mixed alternating chains must build, clone, walk, and tear
                // down safely within a 2 MB thread stack.
                let mut tup = Value::Int(1);
                for _ in 0..100_000 {
                    tup = Value::tuple(vec![tup]);
                }
                assert!(display_value(&tup).contains('…'));
                let tup_clone = deep_clone(&tup);
                assert!(!display_value(&tup_clone).is_empty());
                drop(tup_clone);
                drop(tup);

                let mut opt = Value::Int(1);
                for _ in 0..100_000 {
                    opt = Value::some(opt);
                }
                assert!(display_value(&opt).contains('…'));
                let opt_shallow = opt.clone();
                let opt_deep = deep_clone(&opt);
                assert!(!values_equal(&opt, &opt_deep));
                drop(opt_shallow);
                drop(opt_deep);
                drop(opt);

                let mut res = Value::Int(1);
                for i in 0..100_000 {
                    res = if i % 2 == 0 {
                        Value::ok(res)
                    } else {
                        Value::err(res)
                    };
                }
                assert!(display_value(&res).contains('…'));
                let res_deep = deep_clone(&res);
                assert!(!values_equal(&res, &res_deep));
                drop(res_deep);
                drop(res);

                let mut mixed = Value::Int(1);
                for i in 0..100_000 {
                    mixed = match i % 4 {
                        0 => Value::tuple(vec![mixed]),
                        1 => Value::some(mixed),
                        2 => Value::ok(mixed),
                        _ => collections::make_list(vec![mixed]),
                    };
                }
                assert!(display_value(&mixed).contains('…'));
                drop(mixed);

                // Deep Channel and MutexVal chains must also tear down
                // iteratively within a 2 MB thread stack.
                let mut ch_chain = Value::Int(1);
                for _ in 0..50_000 {
                    let ch = crate::sched::ChannelData::new();
                    ch.send(ch_chain);
                    ch_chain = Value::Channel(Arc::new(ch));
                }
                drop(ch_chain);

                let mut mu_chain = Value::Int(1);
                for _ in 0..50_000 {
                    mu_chain = Value::MutexVal(Arc::new(crate::sched::MutexData::new(mu_chain)));
                }
                drop(mu_chain);
            })
            .expect("spawn 2 MB test thread")
            .join()
            .expect("deep value walks must not overflow 2 MB stack");
    }

    /// Audit A-6 GC soundness: Arc-backed Option/Result cells shared across
    /// multiple containers must never over-count internal edges (never sweep a
    /// live root) and must still allow closed cycles through Option/Result to
    /// be reclaimed.
    #[test]
    fn option_and_result_gc_cycles_and_shared_roots_are_sound() {
        let _serial = gc::GC_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // 1. Live root reached through a shared Option cell must survive collect().
        let a = Value::List(new_ref(collections::VecData::from_items(vec![Value::Int(
            42,
        )])));
        let weak_a = match &a {
            Value::List(la) => Arc::downgrade(la),
            _ => unreachable!(),
        };
        let o = Value::some(a.clone());
        let b = collections::make_list(vec![o.clone()]);
        let c = collections::make_list(vec![o.clone()]);
        if let Value::List(ref la) = a {
            la.lock().unwrap().push_item(b.clone());
            la.lock().unwrap().push_item(c.clone());
        }
        drop(o);
        drop(b);
        drop(c);
        // `a` is still live on our stack; GC must NOT clear `a`.
        let _ = gc::collect();
        if let Value::List(ref la) = a {
            assert_eq!(la.lock().unwrap().len(), 3, "live root was swept!");
        }
        drop(a);
        // Now the whole cycle is unreachable; GC must reclaim it (verify the
        // exact target Arc via Weak so parallel test threads calling gc::collect
        // cannot steal the `swept` return count).
        let _ = gc::collect();
        assert!(
            weak_a.upgrade().is_none(),
            "expected cycle through Option to be swept"
        );

        // 2. Closed cycle through Result is also reclaimed (including lazy promotion).
        let weak_x;
        {
            let x = collections::make_list(vec![]);
            weak_x = match &x {
                Value::List(lx) => Arc::downgrade(lx),
                _ => unreachable!(),
            };
            let r = Value::ok(x.clone());
            if let Value::List(ref lx) = x {
                let need_track = {
                    let mut g = lx.lock().unwrap();
                    let nt = g.needs_track_for(&r);
                    g.push_item(r);
                    nt
                };
                if need_track {
                    gc::track(lx.clone());
                }
            }
        }
        let _ = gc::collect();
        assert!(
            weak_x.upgrade().is_none(),
            "expected cycle through Result to be swept"
        );
    }

    /// LB-30 regression: `display_value` keeps small instances unchanged while
    /// bounding huge nested lists, strings, and deep instance chains.
    #[test]
    fn lb30_instance_display_is_bounded_and_preserves_small_instances() {
        let small_cls = new_class(
            "Point".to_string(),
            None,
            Vec::new(),
            vec![
                ("x".to_string(), crate::ast::Vis::Public),
                ("y".to_string(), crate::ast::Vis::Public),
            ],
            std::collections::HashMap::new(),
            None,
        );
        let small = Value::Instance(Arc::new(FastMutex::new(InstanceData {
            class: small_cls,
            slots: vec![Value::Int(1), Value::Int(2)],
        })));
        assert_eq!(display_value(&small), "Point {x: 1, y: 2}");

        let big_cls = new_class(
            "Big".to_string(),
            None,
            Vec::new(),
            vec![
                ("data".to_string(), crate::ast::Vis::Public),
                ("note".to_string(), crate::ast::Vis::Public),
            ],
            std::collections::HashMap::new(),
            None,
        );
        let huge_list = collections::make_list((0..50_000).map(Value::Int).collect());
        let huge_str = Value::Str(ThinArcStr::from("a".repeat(500).as_str()));
        let big = Value::Instance(Arc::new(FastMutex::new(InstanceData {
            class: big_cls,
            slots: vec![huge_list, huge_str],
        })));
        let rendered = display_value(&big);
        assert!(
            rendered.len() < 1024,
            "instance display must stay bounded, got {} bytes",
            rendered.len()
        );
        assert!(rendered.contains("... 49984 more"), "got: {}", rendered);
        assert!(rendered.contains("... (500 chars)"), "got: {}", rendered);
    }

    #[test]
    fn p1_thin_arc_str_ascii_flag_and_from_char() {
        let ch_ascii = ThinArcStr::from_char('A');
        assert_eq!(ch_ascii.as_str(), "A");
        assert!(ch_ascii.is_ascii_fast());
        assert_eq!(ch_ascii.char_len(), 1);

        for (c, expected) in [('é', "é"), ('中', "中"), ('🦀', "🦀")] {
            let s = ThinArcStr::from_char(c);
            assert_eq!(s.as_str(), expected);
            assert!(!s.is_ascii_fast());
            assert_eq!(s.char_len(), 1);
        }

        let heap_ascii = ThinArcStr::from("abcdefghijkl");
        assert!(heap_ascii.is_ascii_fast());
        assert_eq!(heap_ascii.char_len(), 12);
        assert_eq!(heap_ascii.index_char_str(0).unwrap().as_str(), "a");
        assert_eq!(heap_ascii.index_char_str(-1).unwrap().as_str(), "l");
        assert_eq!(heap_ascii.char_code_at(2).unwrap(), b'c' as i64);
        assert!(heap_ascii.index_char_str(12).is_err());
        assert!(heap_ascii.index_char_str(-13).is_err());

        let heap_utf8 = ThinArcStr::from("hello_🦀_world");
        assert!(!heap_utf8.is_ascii_fast());
        assert_eq!(heap_utf8.char_len(), 13);
        assert_eq!(heap_utf8.index_char_str(6).unwrap().as_str(), "🦀");
        assert_eq!(heap_utf8.index_char_str(-1).unwrap().as_str(), "d");
        assert_eq!(heap_utf8.char_code_at(6).unwrap(), '🦀' as u32 as i64);
    }

    #[test]
    fn p3_1_zero_heap_alloc_str_indexing_and_char_ops() {
        let ascii = ThinArcStr::from("hello_world_long_string");
        for i in [0, 5, 11, -1, -5] {
            let ch = ascii.index_char_str(i).unwrap();
            assert_eq!(ch.char_len(), 1);
            assert!(ch.is_inline_sso(), "ASCII s[{i}] must be inline SSO");
        }
        let utf8 = ThinArcStr::from("a_é_中_🦀_z");
        for i in [0, 2, 4, 6, -1] {
            let ch = utf8.index_char_str(i).unwrap();
            assert_eq!(ch.char_len(), 1);
            assert!(ch.is_inline_sso(), "UTF-8 s[{i}] must be inline SSO");
        }
        let items = collections::iter_values(&Value::Str(utf8.clone())).unwrap();
        for item in items {
            if let Value::Str(s) = item {
                assert!(s.is_inline_sso(), "iter_values char must be inline SSO");
            } else {
                panic!("expected string char");
            }
        }
    }
}
