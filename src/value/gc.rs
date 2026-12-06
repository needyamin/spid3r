//! Reference-cycle collection (see `docs/GC.md`).
//!
//! The language is reference-counted (`Arc<Mutex<_>>`), so acyclic garbage is
//! reclaimed eagerly, but a *cycle* never reaches ref-count 0 and leaks. This
//! module reclaims cycles with an **external-reference mark-sweep** that needs
//! no engine root enumeration:
//!
//! ```text
//! external(cell) = strong_count(cell) - internal_edges_into(cell)
//! roots          = cells with external > 0   (held from OUTSIDE the registry:
//!                  envs, Rust locals, globals, upvalue cells, task captures)
//! mark from roots via internal edges; sweep the unmarked (closed cycles).
//! ```
//!
//! Safety: any live `Value` held anywhere outside the tracked set is an external
//! strong reference, so its cell has `external > 0` and is never collected — a
//! transient Rust local during an in-progress expression included. An
//! UNDER-counting `gc_trace` only leaks (never frees live memory); only an
//! OVER-counting one could, so `gc_trace` counts each strong `Value` child once,
//! skips weak references, and skips container types it does not track.
//!
//! Auto-collection runs at statement boundaries by default, amortized so a
//! deep build pays O(N) total collection work instead of O(N²) (see
//! `maybe_collect`); `SPID3R_GC=0` disables it and `gc_collect()` can always
//! be called explicitly. Tracking covers every container and instance type
//! that can form reference cycles (20+ `*Data` types below) plus, since audit
//! A-13, environments and the tree's `FunctionData`/`ClassData` — and, since
//! 2026-11-14, the VM's closure model: `VmFunc`/`VmClass` cells and the
//! capture cells, without which a nested named function's
//! `VmFunc -> cell -> VFunc(same VmFunc)` recursion cycle leaked one island
//! per call (see the "VM mirror" note in GC.md).

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::value::collections::{
    BagData, BinTreeData, BstData, DequeData, FxHashMap, FxHashSet, GraphData, HashTableData,
    HeapData, ListData, MapData, MatrixData, PrioQueueData, QueueData, RefBoxData, RingData,
    SetData, StackData, TrieData, VecData, VectorData,
};
use crate::value::{CompiledInstanceData, InstanceData, Value, VmInstanceData};

type TraceFn = fn(&Arc<dyn Any + Send + Sync>, &mut dyn FnMut(&Value), &mut dyn FnMut(usize));
type ClearFn = fn(&Arc<dyn Any + Send + Sync>);
type ApproxBytesFn = fn(&Arc<dyn Any + Send + Sync>) -> usize;

struct Entry {
    /// Identity = the cell allocation's address (`Arc::as_ptr` of the cell).
    id: usize,
    weak: Weak<dyn Any + Send + Sync>,
    trace: TraceFn,
    clear: ClearFn,
    approx_bytes: ApproxBytesFn,
}

static REGISTRY: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

const LOCAL_REGISTRY_CAP: usize = 8192;
/// Per-thread batch size when multithreaded (`R9-1`): avoids taking global
/// `REGISTRY.lock()` and hammering `ALLOCS` on every container allocation
/// across concurrent worker threads, while keeping per-thread memory tight
/// and pruning short-lived dead entries locally before flushing.
const MT_LOCAL_REGISTRY_CAP: usize = 512;

struct LocalRegBuf {
    entries: Vec<Entry>,
    allocs: usize,
}

impl LocalRegBuf {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
            allocs: 0,
        }
    }

    fn drain_live(&mut self) -> (Vec<Entry>, usize) {
        let allocs = std::mem::take(&mut self.allocs);
        if self.entries.is_empty() {
            return (Vec::new(), allocs);
        }
        self.entries.retain(|e| e.weak.strong_count() > 0);
        let drained = std::mem::take(&mut self.entries);
        (drained, allocs)
    }
}

impl Drop for LocalRegBuf {
    fn drop(&mut self) {
        // Safe during thread exit / TLS teardown: accesses ONLY process-wide
        // statics (`REGISTRY`, `ALLOCS`), never another `thread_local!`.
        let (drained, allocs) = self.drain_live();
        if allocs > 0 {
            ALLOCS.fetch_add(allocs, Ordering::Relaxed);
        }
        if !drained.is_empty() {
            let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
            reg.extend(drained);
            prune_registry_locked(&mut reg);
        }
    }
}

thread_local! {
    /// Per-thread registration buffer (`RT-1` + `R9-1`): avoids locking global
    /// `REGISTRY` and contending on `ALLOCS` on every container allocation in
    /// both single-threaded and multithreaded execution.
    static LOCAL_REGISTRY: RefCell<LocalRegBuf> = const { RefCell::new(LocalRegBuf::new()) };
}

/// Flush any pending entries and allocation counts from this thread's
/// `LOCAL_REGISTRY` into the shared `REGISTRY` / `ALLOCS`, discarding entries
/// whose cells already died. Safe to call during TLS teardown (`try_with`).
pub fn flush_local_registry() {
    let Ok((drained, allocs)) = LOCAL_REGISTRY.try_with(|local| {
        if let Ok(mut buf) = local.try_borrow_mut() {
            buf.drain_live()
        } else {
            (Vec::new(), 0)
        }
    }) else {
        return;
    };
    if allocs > 0 {
        ALLOCS.fetch_add(allocs, Ordering::Relaxed);
    }
    if drained.is_empty() {
        return;
    }
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.extend(drained);
    prune_registry_locked(&mut reg);
}

#[inline]
fn prune_registry_locked(reg: &mut Vec<Entry>) {
    if reg.len() > PRUNE_AT.load(Ordering::Relaxed) {
        reg.retain(|e| e.weak.strong_count() > 0);
        if reg.capacity() > 16384 && reg.capacity() > reg.len().saturating_mul(4) {
            let target = reg.len().saturating_mul(2).max(8192);
            reg.shrink_to(target);
        }
        PRUNE_AT.store(reg.len().saturating_mul(2).max(8192), Ordering::Relaxed);
    }
}

/// Best-effort non-blocking prune and capacity shrink of dead weak entries
/// in `REGISTRY` after thread-local sweeps release short-lived containers.
/// Returns `Some(live_len)` when the lock was acquired, `None` if contended.
pub fn maybe_prune_dead_entries() -> Option<usize> {
    if let Ok(mut reg) = REGISTRY.try_lock() {
        if reg.len() >= 4096 || (reg.capacity() > 16384 && reg.len() < reg.capacity() / 4) {
            reg.retain(|e| e.weak.strong_count() > 0);
            if reg.capacity() > 16384 && reg.capacity() > reg.len().saturating_mul(4) {
                let target = reg.len().saturating_mul(2).max(8192);
                reg.shrink_to(target);
            }
            PRUNE_AT.store(reg.len().saturating_mul(2).max(8192), Ordering::Relaxed);
        }
        return Some(reg.len());
    }
    None
}

/// Prune dead weak entries and, if live (potentially cyclic) entries exceed
/// `MT_STW_NEXT`, trigger a bounded cooperative STW cycle sweep (`SRV-GC1`).
pub fn maybe_collect_mt_highwater() {
    if !auto_enabled() {
        return;
    }
    flush_local_registry();
    if let Some(live_len) = maybe_prune_dead_entries() {
        if live_len >= MT_STW_NEXT.load(Ordering::Relaxed) {
            if crate::sched::gc_quiescent() {
                collect();
            } else {
                let _ = crate::sched::try_stw_collect(collect);
            }
        }
    }
}

#[inline]
fn register_entry(entry: Entry) {
    let mt = crate::value::is_multithreaded();
    let cap = if mt {
        MT_LOCAL_REGISTRY_CAP
    } else {
        LOCAL_REGISTRY_CAP
    };
    let mut entry_opt = Some(entry);
    let flushed = LOCAL_REGISTRY.try_with(|local| {
        if let Ok(mut buf) = local.try_borrow_mut() {
            if buf.entries.capacity() == 0 {
                buf.entries.reserve(cap);
            }
            if let Some(e) = entry_opt.take() {
                buf.entries.push(e);
            }
            buf.allocs += 1;
            let mut flush_allocs = 0usize;
            if !mt {
                // Single-threaded mode: keep ALLOCS exact for tests/threshold checks
                // with zero cross-core contention.
                flush_allocs = std::mem::take(&mut buf.allocs);
            } else if buf.allocs >= MT_LOCAL_REGISTRY_CAP {
                flush_allocs = std::mem::take(&mut buf.allocs);
            }
            let batch = if buf.entries.len() >= cap {
                buf.entries.retain(|e| e.weak.strong_count() > 0);
                if buf.entries.len() >= cap * 3 / 4 {
                    Some(std::mem::take(&mut buf.entries))
                } else {
                    None
                }
            } else {
                None
            };
            Some((batch, flush_allocs))
        } else {
            None
        }
    });
    match flushed {
        Ok(Some((batch, flush_allocs))) => {
            if flush_allocs > 0 {
                ALLOCS.fetch_add(flush_allocs, Ordering::Relaxed);
            }
            if let Some(batch) = batch {
                let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                reg.extend(batch);
                prune_registry_locked(&mut reg);
            }
        }
        _ => {
            // TLS already destroyed or re-entrantly borrowed: register directly.
            if let Some(e) = entry_opt {
                let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                reg.push(e);
                prune_registry_locked(&mut reg);
            }
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// A container cell whose children can be enumerated (for marking) and cleared
/// (for sweeping). Implemented for all container and instance types.
pub trait GcTrace {
    /// Call `f` once per strong `Value` child. Must NEVER over-count (a missed
    /// child only leaks; a spurious one could free live memory).
    fn gc_trace(&self, f: &mut dyn FnMut(&Value));
    /// Call `f` once per strong child **cell** that is not reachable through a
    /// `Value` — a closure's captured environment, a class's method cells.
    /// Only cell identities (`Arc::as_ptr`) are reported; the collector maps
    /// them through the registry. A missed child only leaks; a spurious one
    /// could free live memory.
    fn gc_trace_cells(&self, f: &mut dyn FnMut(usize)) {
        let _ = f;
    }
    /// Empty the cell's contents so the cycle's internal strong refs are dropped.
    fn gc_clear(&mut self);
    /// Extra backing heap bytes owned directly by this cell (e.g. `Vec<u8>`,
    /// dense numeric buffers, vector/matrix payloads) beyond traced child
    /// `Value`s. Used by `runtime.memory_limit_mb` accounting (V6).
    fn gc_extra_bytes(&self) -> usize {
        0
    }
}

impl GcTrace for VecData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in self.as_slice() {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.clear_items();
    }
    fn gc_extra_bytes(&self) -> usize {
        self.heap_bytes()
    }
}

impl GcTrace for StackData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in &self.items {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.items.clear();
    }
}

impl GcTrace for QueueData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in &self.items {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.items.clear();
    }
}

impl GcTrace for DequeData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in &self.items {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.items.clear();
    }
}

impl GcTrace for ListData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        let mut cur = self.head.clone();
        while let Some(node) = cur {
            if let Ok(b) = node.lock() {
                f(&b.value);
                cur = b.next.clone();
            } else {
                break;
            }
        }
    }
    fn gc_clear(&mut self) {
        self.clear_nodes();
    }
}

impl GcTrace for SetData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in &self.items {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.items.clear();
    }
}

impl GcTrace for MapData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        // Keys are `MapKey` (scalars), never containers, so only values matter.
        for (_, v) in &self.entries {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        // `index` holds no Values; it is dropped with the map.
        self.entries.clear();
    }
    fn gc_extra_bytes(&self) -> usize {
        self.entries
            .capacity()
            .saturating_mul(std::mem::size_of::<(crate::value::MapKey, Value)>())
    }
}

impl GcTrace for crate::value::TupleData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in &self.0 {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        crate::value::collections::drop_iteratively(std::mem::take(&mut self.0));
    }
}

impl GcTrace for BinTreeData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        let mut queue = VecDeque::new();
        if let Some(r) = &self.root {
            queue.push_back(r.clone());
        }
        while let Some(node) = queue.pop_front() {
            if let Ok(b) = node.lock() {
                f(&b.value);
                if let Some(l) = &b.left {
                    queue.push_back(l.clone());
                }
                if let Some(r) = &b.right {
                    queue.push_back(r.clone());
                }
            }
        }
    }
    fn gc_clear(&mut self) {
        self.root = None;
        self.open.clear();
        self.len = 0;
    }
}

impl GcTrace for BstData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        let mut stack = Vec::new();
        if let Some(r) = &self.root {
            stack.push(r.clone());
        }
        while let Some(node) = stack.pop() {
            if let Ok(b) = node.lock() {
                f(&b.value);
                if let Some(l) = &b.left {
                    stack.push(l.clone());
                }
                if let Some(r) = &b.right {
                    stack.push(r.clone());
                }
            }
        }
    }
    fn gc_clear(&mut self) {
        self.root = None;
        self.len = 0;
    }
}

impl GcTrace for HeapData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in &self.items {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.items.clear();
    }
}

impl GcTrace for PrioQueueData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for it in &self.items {
            f(&it.value);
        }
    }
    fn gc_clear(&mut self) {
        self.items.clear();
    }
}

impl GcTrace for GraphData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in &self.nodes {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.nodes.clear();
        self.adj.clear();
    }
}

impl GcTrace for HashTableData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for b in &self.buckets {
            for (_, v) in b {
                f(v);
            }
        }
    }
    fn gc_clear(&mut self) {
        for b in &mut self.buckets {
            b.clear();
        }
        self.size = 0;
    }
}

impl GcTrace for TrieData {
    fn gc_trace(&self, _f: &mut dyn FnMut(&Value)) {}
    fn gc_clear(&mut self) {
        if let Ok(mut b) = self.root.lock() {
            b.children.clear();
            b.end = false;
        }
        self.count = 0;
    }
}

impl GcTrace for MatrixData {
    fn gc_trace(&self, _f: &mut dyn FnMut(&Value)) {}
    fn gc_clear(&mut self) {
        self.data.clear();
        self.rows = 0;
        self.cols = 0;
    }
    fn gc_extra_bytes(&self) -> usize {
        self.data
            .capacity()
            .saturating_mul(std::mem::size_of::<f64>())
    }
}

impl GcTrace for VectorData {
    fn gc_trace(&self, _f: &mut dyn FnMut(&Value)) {}
    fn gc_clear(&mut self) {
        self.data.clear();
    }
    fn gc_extra_bytes(&self) -> usize {
        self.data
            .capacity()
            .saturating_mul(std::mem::size_of::<f64>())
    }
}

impl GcTrace for Vec<u8> {
    fn gc_trace(&self, _f: &mut dyn FnMut(&Value)) {}
    fn gc_clear(&mut self) {
        self.clear();
    }
    fn gc_extra_bytes(&self) -> usize {
        self.capacity()
    }
}

impl GcTrace for RingData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in &self.items {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.items.clear();
    }
}

impl GcTrace for BagData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for (v, _) in &self.counts {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.counts.clear();
    }
}

impl GcTrace for RefBoxData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        f(&self.value);
    }
    fn gc_clear(&mut self) {
        self.value = Value::Null;
    }
}

impl GcTrace for InstanceData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in &self.slots {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.slots.clear();
    }
}

impl GcTrace for VmInstanceData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in &self.slots {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.slots.clear();
    }
}

impl GcTrace for CompiledInstanceData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in &self.slots {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.slots.clear();
    }
}

fn trace_erased<T: GcTrace + Send + 'static>(
    arc: &Arc<dyn Any + Send + Sync>,
    f: &mut dyn FnMut(&Value),
    cells: &mut dyn FnMut(usize),
) {
    if let Some(m) = arc.downcast_ref::<crate::value::FastMutex<T>>() {
        if let Ok(g) = m.lock() {
            g.gc_trace(f);
            g.gc_trace_cells(cells);
        }
    }
}

fn clear_erased<T: GcTrace + Send + 'static>(arc: &Arc<dyn Any + Send + Sync>) {
    if let Some(m) = arc.downcast_ref::<crate::value::FastMutex<T>>() {
        if let Ok(mut g) = m.lock() {
            g.gc_clear();
        }
    }
}

/// Non-blocking approximate size walk for a tracked cell: uses `try_lock()` so
/// `rescan_memory()` can run safely across active worker threads without ever
/// blocking or deadlocking on a container lock held by another task (V6/V7).
fn approx_bytes_erased<T: GcTrace + Send + 'static>(arc: &Arc<dyn Any + Send + Sync>) -> usize {
    if let Some(m) = arc.downcast_ref::<crate::value::FastMutex<T>>() {
        if let Ok(g) = m.try_lock() {
            let bytes = Cell::new(64usize.saturating_add(g.gc_extra_bytes()));
            g.gc_trace(&mut |v: &Value| {
                bytes.set(bytes.get().saturating_add(child_bytes(v)));
            });
            g.gc_trace_cells(&mut |_: usize| {
                bytes.set(bytes.get().saturating_add(8));
            });
            return bytes.get();
        }
    }
    64
}

/// Register a cell for cycle tracking and hand it back. Called at construction
/// sites (so the registry holds a *weak* handle; it never keeps a cell alive).
pub fn track<T: GcTrace + Send + 'static>(
    cell: Arc<crate::value::FastMutex<T>>,
) -> Arc<crate::value::FastMutex<T>> {
    let id = Arc::as_ptr(&cell) as *const () as usize;
    let weak: Weak<dyn Any + Send + Sync> =
        Arc::downgrade(&cell) as Weak<crate::value::FastMutex<T>>;
    let entry = Entry {
        id,
        weak,
        trace: trace_erased::<T>,
        clear: clear_erased::<T>,
        approx_bytes: approx_bytes_erased::<T>,
    };
    // When `runtime.memory_limit_mb` is active and a newly created container
    // already holds a large payload (`>= 64 KiB`, e.g. `bytes(10_000_000)` or
    // `matrix(...)`), register it directly into the shared `REGISTRY` instead
    // of buffering in `LOCAL_REGISTRY`, and bump `PENDING_ALLOC_BYTES` so
    // `check_memory_cap` / `check_single_allocation` observe it immediately
    // across all worker threads (V6/V7).
    if crate::budget::active_mem_cap_mb() > 0 {
        let extra = cell.try_lock().map_or(0, |g| g.gc_extra_bytes());
        if extra >= 64 * 1024 {
            {
                let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
                reg.push(entry);
                prune_registry_locked(&mut reg);
            }
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            PENDING_ALLOC_BYTES.fetch_add(extra, Ordering::Relaxed);
            return cell;
        }
    }
    register_entry(entry);
    cell
}

/// Register an **immutable** cell — one whose contents never change after
/// construction (`FunctionData`, `ClassData`). Such a cell needs no lock for
/// tracing (the collector runs only while this thread is the only *running*
/// one, and nobody else can be mutating an immutable cell), and its
/// `gc_clear` must be a no-op: reclamation happens through ordinary `Arc`
/// refcounts once the cycle's mutable cells are cleared. An immutable cell
/// that needed clearing could not use this path.
pub fn track_immutable<T: GcTrace + Send + Sync + 'static>(cell: Arc<T>) -> Arc<T> {
    fn trace_immutable<T: GcTrace + 'static>(
        arc: &Arc<dyn Any + Send + Sync>,
        f: &mut dyn FnMut(&Value),
        cells: &mut dyn FnMut(usize),
    ) {
        if let Some(c) = arc.downcast_ref::<T>() {
            c.gc_trace(f);
            c.gc_trace_cells(cells);
        }
    }
    fn approx_bytes_immutable<T: GcTrace + 'static>(arc: &Arc<dyn Any + Send + Sync>) -> usize {
        if let Some(c) = arc.downcast_ref::<T>() {
            let bytes = Cell::new(64usize.saturating_add(c.gc_extra_bytes()));
            c.gc_trace(&mut |v: &Value| {
                bytes.set(bytes.get().saturating_add(child_bytes(v)));
            });
            c.gc_trace_cells(&mut |_: usize| {
                bytes.set(bytes.get().saturating_add(8));
            });
            return bytes.get();
        }
        64
    }
    fn no_clear(_arc: &Arc<dyn Any + Send + Sync>) {}

    let id = Arc::as_ptr(&cell) as *const () as usize;
    let weak: Weak<dyn Any + Send + Sync> = Arc::downgrade(&cell) as Weak<T>;
    register_entry(Entry {
        id,
        weak,
        trace: trace_immutable::<T>,
        clear: no_clear,
        approx_bytes: approx_bytes_immutable::<T>,
    });
    cell
}

/// Visit the cell identity of `v` (peeling inline `Option`/`Result` boxes).
fn for_each_cell_id(v: &Value, f: &mut dyn FnMut(usize)) {
    match v {
        Value::List(a) | Value::VecDyn(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::ListView(v) => f(Arc::as_ptr(&v.data) as *const () as usize),
        Value::Stack(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Queue(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Deque(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::LinkedList(a) | Value::SinglyList(a) | Value::DoublyList(a) => {
            f(Arc::as_ptr(a) as *const () as usize)
        }
        Value::Map(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Set(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Tuple(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::BinTree(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Bst(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Heap(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::PrioQueue(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Graph(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::HashTable(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Trie(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Matrix(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Vector(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Bytes(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Ring(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Bag(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::RefBox(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Instance(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::VInstance(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::CInstance(a) => f(Arc::as_ptr(a) as *const () as usize),
        // Closure and class cells (audit A-13): an environment holds its
        // closures as `Value::Function`, so the `env -> closure` edge is only
        // visible when function values map to their registered cells. The
        // mirror `closure -> env` edge comes from `FunctionData::gc_trace_cells`.
        // `VFunc` / `VClass` are the bytecode VM's counterparts: a VM closure
        // is registered by `make_closure` (track_immutable) and its upvalue
        // cells are registered capture cells, so the
        // `VmFunc -> cell -> VFunc(same VmFunc)` recursion cycle of a nested
        // named function is fully visible and collectible.
        Value::Function(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Class(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::VFunc(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::VClass(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Option(Some(a)) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Result(a) => f(Arc::as_ptr(a) as *const () as usize),
        _ => {}
    }
}

/// Number of currently-live tracked cells (dead and duplicate entries pruned first).
/// Used by the `gc_live_cells()` diagnostic and tests.
pub fn live_cells() -> usize {
    flush_local_registry();
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let mut seen = FxHashSet::with_capacity_and_hasher(reg.len(), Default::default());
    reg.retain(|e| e.weak.strong_count() > 0 && seen.insert(e.id));
    reg.len()
}

/// Run one collection pass; returns the number of cells swept. Safe to call at
/// any single-threaded point.
pub fn collect() -> usize {
    flush_local_registry();
    ALLOCS.store(0, Ordering::Relaxed);
    // Snapshot live entries (weak handles only — never upgrade during counting).
    let snapshot: Vec<(usize, Weak<dyn Any + Send + Sync>, TraceFn, ClearFn)> = {
        let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = FxHashSet::with_capacity_and_hasher(reg.len(), Default::default());
        reg.retain(|e| e.weak.strong_count() > 0 && seen.insert(e.id));
        reg.iter()
            .map(|e| (e.id, e.weak.clone(), e.trace, e.clear))
            .collect()
    };
    let n = snapshot.len();
    if n == 0 {
        NEXT_GC.store(1024, Ordering::Relaxed);
        return 0;
    }

    // Strong counts, read before any upgrade (so our own temporary refs are not
    // counted).
    let strong: Vec<usize> = snapshot
        .iter()
        .map(|(_, w, _, _)| w.strong_count())
        .collect();

    let mut index: FxHashMap<usize, usize> =
        FxHashMap::with_capacity_and_hasher(n, Default::default());
    for (i, (id, _, _, _)) in snapshot.iter().enumerate() {
        index.insert(*id, i);
    }

    // Count internal edges and build a flat CSR adjacency list (`MEM-1`: avoids
    // 3×N per-cell heap Vec allocations during large-heap mark-sweep pauses).
    let mut internal = vec![0usize; n];
    let mut edge_offsets: Vec<usize> = Vec::with_capacity(n + 1);
    let mut edge_targets: Vec<usize> = Vec::with_capacity(n);
    let mut scratch_val_cids: Vec<usize> = Vec::with_capacity(16);
    let mut scratch_cell_cids: Vec<usize> = Vec::with_capacity(4);
    edge_offsets.push(0);
    for snap in &snapshot {
        if let Some(arc) = snap.1.upgrade() {
            scratch_val_cids.clear();
            scratch_cell_cids.clear();
            (snap.2)(
                &arc,
                &mut |v: &Value| {
                    for_each_cell_id(v, &mut |cid| scratch_val_cids.push(cid));
                },
                &mut |cid: usize| {
                    // Non-`Value` children (a closure's environment, a class's
                    // method cells) carry the same strong refs as `Value` ones.
                    scratch_cell_cids.push(cid);
                },
            );
            for &cid in scratch_val_cids.iter().chain(scratch_cell_cids.iter()) {
                if let Some(&j) = index.get(&cid) {
                    internal[j] += 1;
                    edge_targets.push(j);
                }
            }
        }
        edge_offsets.push(edge_targets.len());
    }

    // Roots = cells held from outside the tracked set (external > 0). Mark all
    // cells reachable from a root through internal edges.
    let mut marked = vec![false; n];
    let mut stack: Vec<usize> = Vec::with_capacity(n.min(4096));
    for i in 0..n {
        if strong[i] > internal[i] {
            marked[i] = true;
            stack.push(i);
        }
    }
    while let Some(i) = stack.pop() {
        let start = edge_offsets[i];
        let end = edge_offsets[i + 1];
        for &j in &edge_targets[start..end] {
            if !marked[j] {
                marked[j] = true;
                stack.push(j);
            }
        }
    }

    // Sweep: clear the contents of every unmarked cell (they are reachable only
    // from other unmarked cells — a closed, externally-unreferenced cycle).
    let mut freed = 0;
    for i in 0..n {
        if !marked[i] {
            if let Some(arc) = snapshot[i].1.upgrade() {
                (snapshot[i].3)(&arc);
                freed += 1;
            }
        }
    }
    drop(snapshot);

    // Prune the cells that just died.
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let mut seen = FxHashSet::with_capacity_and_hasher(reg.len(), Default::default());
    reg.retain(|e| e.weak.strong_count() > 0 && seen.insert(e.id));
    // Amortized re-arm (F-4): the next automatic collection waits until this
    // many more cells have been allocated, scaled to what survived this pass,
    // so collections double in interval on a growing heap (O(log N) of them
    // for a linear build) while churny garbage keeps the 1024 baseline.
    let surviving = n.saturating_sub(freed);
    NEXT_GC.store(surviving.max(1024), Ordering::Relaxed);
    MT_STW_NEXT.store(surviving.saturating_mul(2).max(32_768), Ordering::Relaxed);
    drop(reg);
    // Refresh the heap estimate immediately only when `runtime.memory_limit_mb`
    // is armed; otherwise mark stale so `collect()` avoids a second full pass
    // over every live cell (`MEM-1`).
    if crate::budget::active_mem_cap_mb() > 0 {
        rescan_memory();
    } else {
        LAST_MEM_SCAN_MS.store(i64::MIN, Ordering::Relaxed);
    }
    freed
}

// ------------------------------------------------------- heap accounting

/// Cached estimate of the total heap used by tracked script values, in
/// bytes. Every tracked cell contributes its own overhead plus the inline
/// sizes of its direct children; a child that is itself a tracked cell
/// contributes only a slot (its contents are counted once, at its own
/// entry). Free-standing values in untracked environments (plain `let`
/// scalars and strings that never live inside a tracked container) are not
/// visible to the registry and are therefore not counted — see docs/GC.md.
static MEM_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Threshold (4 KiB) above which `ThinArcStr` heap allocations are tracked
/// instantaneously in `LIVE_LARGE_BYTES` across all threads with zero overhead
/// for small strings (V6/V7).
pub const LARGE_ALLOC_THRESHOLD: usize = 4096;

/// Instantaneous live bytes across all threads for large heap strings
/// (`len >= LARGE_ALLOC_THRESHOLD`). Incremented on allocation and decremented
/// on final drop, so multi-task retained allocations and spawn storms cannot
/// slip between registry rescans (V6/V7).
static LIVE_LARGE_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Large tracked container bytes allocated since the last `rescan_memory()`.
static PENDING_ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Prevents concurrent threads from piling up inside `rescan_memory()`.
static RESCAN_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

/// Record a newly allocated large heap object (`len >= LARGE_ALLOC_THRESHOLD`).
#[inline]
pub fn note_large_alloc(bytes: usize) {
    LIVE_LARGE_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

/// Record the final deallocation of a large heap object tracked by `note_large_alloc`.
#[inline]
pub fn note_large_free(bytes: usize) {
    let mut cur = LIVE_LARGE_BYTES.load(Ordering::Relaxed);
    loop {
        let next = cur.saturating_sub(bytes);
        match LIVE_LARGE_BYTES.compare_exchange_weak(
            cur,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

/// Monotonic ms (sched::now_ms origin) of the last full rescan.
static LAST_MEM_SCAN_MS: AtomicI64 = AtomicI64::new(i64::MIN);

/// Minimum ms between full heap rescans (tightened from 25 ms to 5 ms in V6 so
/// rapid retained-allocation loops trip `runtime.memory_limit_mb` promptly
/// while keeping amortized statement-boundary cost O(1)).
const MEM_RESCAN_INTERVAL_MS: i64 = 5;

/// Approximate inline byte size of a value's *own* storage, not counting
/// separately-tracked cells it references. Small strings (`< 4 KiB`) count
/// their byte length here; large strings (`>= 4 KiB`) are already accounted
/// instantaneously in `LIVE_LARGE_BYTES` to avoid double counting.
fn child_bytes(v: &Value) -> usize {
    match v {
        Value::Str(s) => {
            let len = s.len();
            if len < LARGE_ALLOC_THRESHOLD {
                len + 24
            } else {
                8
            }
        }
        Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::Null => 0,
        // Tracked cells (including Arc-backed Option/Result): slot cost only;
        // contents are counted at their own registry entry without recursion.
        _ => 8,
    }
}

/// One full pass over the registry: prune dead handles, sum the approximate
/// size of every live cell (via non-blocking `try_lock()`), and cache the
/// result. Safe to run concurrently with active worker threads (V6/V7).
fn rescan_memory() {
    if RESCAN_IN_PROGRESS
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    struct RescanGuard;
    impl Drop for RescanGuard {
        fn drop(&mut self) {
            RESCAN_IN_PROGRESS.store(false, Ordering::Release);
        }
    }
    let _guard = RescanGuard;

    flush_local_registry();
    let now = crate::sched::now_ms();
    let mut total = 0usize;
    {
        let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        let mut seen = FxHashSet::with_capacity_and_hasher(reg.len(), Default::default());
        reg.retain(|e| e.weak.strong_count() > 0 && seen.insert(e.id));
        for e in reg.iter() {
            let Some(arc) = e.weak.upgrade() else {
                continue;
            };
            total = total.saturating_add((e.approx_bytes)(&arc));
        }
    }
    MEM_BYTES.store(total, Ordering::Relaxed);
    PENDING_ALLOC_BYTES.store(0, Ordering::Relaxed);
    LAST_MEM_SCAN_MS.store(now, Ordering::Relaxed);
}

/// Lock-free read of the current estimated tracked + large-string heap bytes.
///
/// Safe to call while holding any container `Mutex`.
#[inline]
pub fn cached_memory_usage_bytes() -> usize {
    MEM_BYTES
        .load(Ordering::Relaxed)
        .saturating_add(LIVE_LARGE_BYTES.load(Ordering::Relaxed))
        .saturating_add(PENDING_ALLOC_BYTES.load(Ordering::Relaxed))
}

/// Live-memory check used by `budget::check_single_allocation` before large
/// allocations. Refreshes the registry scan when pending container allocations
/// are large or when the cached estimate would trip `cap_bytes` (so recently
/// freed containers never cause false-positive OOMs while retained allocations
/// trip promptly across worker threads).
pub fn live_memory_for_alloc(requested_bytes: usize, cap_bytes: usize) -> usize {
    let est = cached_memory_usage_bytes();
    let pending = PENDING_ALLOC_BYTES.load(Ordering::Relaxed);
    let now = crate::sched::now_ms();
    let last = LAST_MEM_SCAN_MS.load(Ordering::Relaxed);
    let need_refresh = est.saturating_add(requested_bytes) > cap_bytes
        || pending >= 1024 * 1024
        || (requested_bytes >= 256 * 1024 && now.saturating_sub(last) >= MEM_RESCAN_INTERVAL_MS);
    if need_refresh {
        rescan_memory();
    }
    MEM_BYTES
        .load(Ordering::Relaxed)
        .saturating_add(LIVE_LARGE_BYTES.load(Ordering::Relaxed))
}

/// Total heap used by tracked script values and large strings, in bytes
/// (approximate). Recomputed at most once per [`MEM_RESCAN_INTERVAL_MS`] (or
/// immediately when pending large allocations accumulate), safely across both
/// single-threaded and multi-task runs (V6/V7).
pub fn memory_usage_bytes() -> usize {
    let now = crate::sched::now_ms();
    let last = LAST_MEM_SCAN_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= MEM_RESCAN_INTERVAL_MS
        || PENDING_ALLOC_BYTES.load(Ordering::Relaxed) >= 1024 * 1024
    {
        rescan_memory();
    }
    MEM_BYTES
        .load(Ordering::Relaxed)
        .saturating_add(LIVE_LARGE_BYTES.load(Ordering::Relaxed))
}

thread_local! {
    /// Per-thread monotonic ms when an OOM diagnostic was last raised at a
    /// statement boundary. Keeping grace thread-local prevents one worker's
    /// OOM from granting a process-wide free pass to concurrent spawn-storm
    /// tasks (V7).
    static TLS_LAST_OOM_MS: Cell<i64> = const { Cell::new(i64::MIN) };
}

/// After an OOM diagnostic is raised at a statement boundary, that thread's
/// statement-boundary check stays silent briefly so a `catch` handler can
/// drop the offending container (`l = null`). New large allocations in
/// `check_single_allocation` are never exempted.
const OOM_GRACE_MS: i64 = 50;

/// Mark that the current thread just raised or received a catchable OOM error
/// (from `check_single_allocation` or `TaskHandle::join`), giving its `catch`
/// block the brief per-thread statement-boundary grace window to release
/// retained references (V6/V7).
#[inline]
pub fn note_oom_on_current_thread() {
    let now = crate::sched::now_ms();
    let _ = TLS_LAST_OOM_MS.try_with(|c| c.set(now));
}

/// The catchable OOM diagnostic when the heap estimate exceeds `cap_mb`
/// (MiB), else `None`. The message is part of the engines' contract:
/// `out of memory: script exceeded memory_limit_mb (N)`.
pub fn check_memory_cap(cap_mb: i64) -> Option<String> {
    if cap_mb <= 0 {
        return None;
    }
    let now = crate::sched::now_ms();
    let in_grace = TLS_LAST_OOM_MS
        .try_with(|c| now.saturating_sub(c.get()) < OOM_GRACE_MS)
        .unwrap_or(false);
    if in_grace {
        // Grace window after a raised OOM on this thread: let the catch handler run.
        return None;
    }
    let cap_bytes = (cap_mb as usize).saturating_mul(1024 * 1024);
    // Fast path: if instantaneous large-string bytes alone already exceed the
    // cap, trip immediately without waiting for a registry rescan interval.
    let used = if LIVE_LARGE_BYTES.load(Ordering::Relaxed) > cap_bytes {
        LIVE_LARGE_BYTES.load(Ordering::Relaxed)
    } else {
        memory_usage_bytes()
    };
    if used > cap_bytes {
        let _ = TLS_LAST_OOM_MS.try_with(|c| c.set(now));
        Some(format!(
            "out of memory: script exceeded memory_limit_mb ({})",
            cap_mb
        ))
    } else {
        None
    }
}

static ALLOCS: AtomicUsize = AtomicUsize::new(0);

/// `ALLOCS` level at which the next automatic collection fires. Amortized
/// (F-4): 1024 at first, then raised to the surviving cell count of each
/// collection, so building a linear chain of N cells needs only O(log N)
/// collections and O(N) total re-scan work instead of O(N²) at a fixed
/// threshold.
static NEXT_GC: AtomicUsize = AtomicUsize::new(1024);

/// Registry watermark for the `track` safety valve: dead entries are pruned
/// only once the registry grows past this, and the watermark then doubles
/// (min 8192). Keeps `track` O(1) amortized instead of O(registry) per
/// allocation while the registry stays bounded at roughly twice the live set
/// plus the 8192 baseline (F-4).
static PRUNE_AT: AtomicUsize = AtomicUsize::new(8192);

/// High-water live-cell watermark for triggering a cooperative STW cycle-GC
/// barrier while multiple worker threads are busy (`SRV-GC1`). Acyclic
/// multithreaded traffic prunes down to a small live set and never crosses
/// this threshold (zero STW pauses), whereas continuous cyclic garbage trips
/// it and is reclaimed mid-load instead of growing unbounded until quiescence.
static MT_STW_NEXT: AtomicUsize = AtomicUsize::new(32_768);

/// Is automatic collection enabled? **On by default**; `SPID3R_GC=0`/`false`
/// or `spid3r.gc = false` in `spid3r.ini` disables it.
pub(crate) fn auto_enabled() -> bool {
    static E: OnceLock<bool> = OnceLock::new();
    *E.get_or_init(|| {
        if let Ok(v) = std::env::var("SPID3R_GC") {
            return crate::config::schema::parse_bool(&v);
        }
        crate::config::get("spid3r.gc")
            .map(|v| crate::config::schema::parse_bool(&v))
            .unwrap_or(true)
    })
}

/// Configured `memory.gc_threshold` from `spid3r.ini` (`0` = default amortized backoff).
pub(crate) fn gc_threshold() -> usize {
    static T: OnceLock<usize> = OnceLock::new();
    *T.get_or_init(|| {
        crate::config::get("memory.gc_threshold")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0)
    })
}

/// Called at interpreter/VM statement & safepoint boundaries. Collects once at
/// least `NEXT_GC` tracked cells have been allocated since the last collection
/// (or when `memory.gc_threshold > 0` and `ALLOCS >= gc_threshold()`). When
/// multiple worker threads are active, prunes dead weak handles first and
/// triggers a bounded cooperative STW sweep only if live (potentially cyclic)
/// cells exceed `MT_STW_NEXT` (`SRV-GC1`).
#[inline]
pub fn maybe_collect() {
    crate::sched::gc_safepoint_poll();
    let allocs = ALLOCS.load(Ordering::Relaxed);
    let thresh = gc_threshold();
    let due = if thresh > 0 {
        allocs >= thresh || allocs >= NEXT_GC.load(Ordering::Relaxed)
    } else {
        allocs >= NEXT_GC.load(Ordering::Relaxed)
    };
    if due && auto_enabled() {
        if crate::sched::gc_quiescent() {
            collect();
        } else {
            // MEM-1 + SRV-GC1: flush this worker's batch, prune dead acyclic
            // weak handles, and reset `ALLOCS` so acyclic MT traffic never
            // re-enters on every statement. Only if live (potentially cyclic)
            // cells cross `MT_STW_NEXT` do we trigger a cooperative STW sweep.
            flush_local_registry();
            ALLOCS.store(0, Ordering::Relaxed);
            if let Some(live_len) = maybe_prune_dead_entries() {
                if live_len >= MT_STW_NEXT.load(Ordering::Relaxed) {
                    let _ = crate::sched::try_stw_collect(collect);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::collections::seq::VecData;

    #[test]
    fn multithreaded_batched_cycles_are_collected_after_worker_flush() {
        crate::value::mark_multithreaded();
        let mut handles = Vec::new();
        for _ in 0..8 {
            handles.push(std::thread::spawn(|| {
                let mut weaks = Vec::new();
                for _ in 0..32 {
                    let a = crate::value::new_ref(VecData::from_items(Vec::new()));
                    let b = crate::value::new_ref(VecData::from_items(Vec::new()));
                    crate::value::lock_ref(&a).push_item(Value::List(b.clone()));
                    crate::value::lock_ref(&b).push_item(Value::List(a.clone()));
                    weaks.push(Arc::downgrade(&a));
                    weaks.push(Arc::downgrade(&b));
                }
                // Thread exits and `LocalRegBuf::drop` flushes surviving weak entries.
                weaks
            }));
        }
        let mut all_weaks = Vec::new();
        for h in handles {
            all_weaks.extend(h.join().expect("worker thread must not panic"));
        }
        // Every cyclic list is still alive before collection, then reclaimed by collect().
        assert!(all_weaks.iter().any(|w| w.strong_count() > 0));
        let _ = collect();
        assert!(
            all_weaks.iter().all(|w| w.strong_count() == 0),
            "every multithreaded batched cycle must be reclaimed by gc::collect()"
        );
    }

    #[test]
    fn multithreaded_continuous_cycles_trigger_cooperative_stw_gc() {
        crate::value::mark_multithreaded();
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let _active = crate::sched::enter_active();
                let mut sampled = Vec::with_capacity(1_000);
                b.wait();
                for i in 0..25_000usize {
                    let a = crate::value::new_ref(VecData::from_items(Vec::new()));
                    let b = crate::value::new_ref(VecData::from_items(Vec::new()));
                    crate::value::lock_ref(&a).push_item(Value::List(b.clone()));
                    crate::value::lock_ref(&b).push_item(Value::List(a.clone()));
                    if (i % 25) == 0 {
                        sampled.push(Arc::downgrade(&a));
                    }
                    if (i & 63) == 0 {
                        maybe_collect();
                    }
                }
                sampled
            }));
        }
        let mut all_weaks = Vec::new();
        for h in handles {
            all_weaks.extend(h.join().expect("worker thread must not panic"));
        }
        // Cooperative STW GC must complete without deadlock; under parallel
        // `cargo test --lib` another test thread may hold `ACTIVE`, so verify
        // full reclamation on explicit `collect()` (the strict mid-load bound
        // is also pinned in an isolated process by `gc_portability.rs`).
        let _ = collect();
        assert!(
            all_weaks.iter().all(|w| w.strong_count() == 0),
            "all multithreaded continuous cycles must be reclaimed cleanly"
        );
    }
}
