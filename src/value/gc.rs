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

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::value::collections::{
    BagData, BinTreeData, BstData, DequeData, FixedArrayData, FxHashMap, FxHashSet, GraphData,
    HashTableData, HeapData, ListData, MapData, MatrixData, PrioQueueData, QueueData, RefBoxData,
    RingData, SetData, StackData, TrieData, VecData, VectorData, WeakMapData,
};
use crate::value::{CompiledInstanceData, FastMutex, InstanceData, Value, VmInstanceData};

/// Static-vtable-tagged weak cell handle (`P5-1`, YamGC 3.0): replaces
/// `Weak<dyn Any>` (16 B) + 3 function pointers (24 B) + `id: usize` (8 B)
/// with a 16-byte tagged `Weak` so [`Entry`] shrinks from 56 bytes to **24 bytes**
/// (-57% metadata per live tracked object).
#[doc(hidden)]
#[derive(Clone)]
pub enum GcWeak {
    // 28 mutable `Weak<FastMutex<T>>` cells:
    Vec(Weak<FastMutex<VecData>>),
    Stack(Weak<FastMutex<StackData>>),
    Queue(Weak<FastMutex<QueueData>>),
    Deque(Weak<FastMutex<DequeData>>),
    List(Weak<FastMutex<ListData>>),
    Set(Weak<FastMutex<SetData>>),
    Map(Weak<FastMutex<MapData>>),
    Tuple(Weak<FastMutex<crate::value::TupleData>>),
    BinTree(Weak<FastMutex<BinTreeData>>),
    Bst(Weak<FastMutex<BstData>>),
    Heap(Weak<FastMutex<HeapData>>),
    PrioQueue(Weak<FastMutex<PrioQueueData>>),
    Graph(Weak<FastMutex<GraphData>>),
    HashTable(Weak<FastMutex<HashTableData>>),
    Trie(Weak<FastMutex<TrieData>>),
    Matrix(Weak<FastMutex<MatrixData>>),
    Vector(Weak<FastMutex<VectorData>>),
    Bytes(Weak<FastMutex<Vec<u8>>>),
    Ring(Weak<FastMutex<RingData>>),
    Bag(Weak<FastMutex<BagData>>),
    RefBox(Weak<FastMutex<RefBoxData>>),
    WeakMap(Weak<FastMutex<WeakMapData>>),
    FixedArray(Weak<FastMutex<FixedArrayData>>),
    Instance(Weak<FastMutex<InstanceData>>),
    VmInstance(Weak<FastMutex<VmInstanceData>>),
    CompiledInstance(Weak<FastMutex<CompiledInstanceData>>),
    Environment(Weak<FastMutex<crate::environment::EnvironmentData>>),
    Cell(Weak<FastMutex<Value>>),
    // 6 immutable `Weak<T>` cells:
    VmFunc(Weak<crate::value::VmFunc>),
    VmClass(Weak<crate::value::VmClass>),
    Function(Weak<crate::value::FunctionData>),
    Class(Weak<crate::value::ClassData>),
    Option(Weak<crate::value::OptionData>),
    Result(Weak<crate::value::ResultData>),
}

macro_rules! for_each_gc_weak {
    ($self:expr, $var:ident => $mut_arm:expr, $imm_arm:expr) => {
        match $self {
            GcWeak::Vec($var) => $mut_arm,
            GcWeak::Stack($var) => $mut_arm,
            GcWeak::Queue($var) => $mut_arm,
            GcWeak::Deque($var) => $mut_arm,
            GcWeak::List($var) => $mut_arm,
            GcWeak::Set($var) => $mut_arm,
            GcWeak::Map($var) => $mut_arm,
            GcWeak::Tuple($var) => $mut_arm,
            GcWeak::BinTree($var) => $mut_arm,
            GcWeak::Bst($var) => $mut_arm,
            GcWeak::Heap($var) => $mut_arm,
            GcWeak::PrioQueue($var) => $mut_arm,
            GcWeak::Graph($var) => $mut_arm,
            GcWeak::HashTable($var) => $mut_arm,
            GcWeak::Trie($var) => $mut_arm,
            GcWeak::Matrix($var) => $mut_arm,
            GcWeak::Vector($var) => $mut_arm,
            GcWeak::Bytes($var) => $mut_arm,
            GcWeak::Ring($var) => $mut_arm,
            GcWeak::Bag($var) => $mut_arm,
            GcWeak::RefBox($var) => $mut_arm,
            GcWeak::WeakMap($var) => $mut_arm,
            GcWeak::FixedArray($var) => $mut_arm,
            GcWeak::Instance($var) => $mut_arm,
            GcWeak::VmInstance($var) => $mut_arm,
            GcWeak::CompiledInstance($var) => $mut_arm,
            GcWeak::Environment($var) => $mut_arm,
            GcWeak::Cell($var) => $mut_arm,
            GcWeak::VmFunc($var) => $imm_arm,
            GcWeak::VmClass($var) => $imm_arm,
            GcWeak::Function($var) => $imm_arm,
            GcWeak::Class($var) => $imm_arm,
            GcWeak::Option($var) => $imm_arm,
            GcWeak::Result($var) => $imm_arm,
        }
    };
}

impl GcWeak {
    #[inline]
    fn id(&self) -> usize {
        for_each_gc_weak!(self, w => w.as_ptr() as *const () as usize, w.as_ptr() as *const () as usize)
    }

    #[inline]
    fn strong_count(&self) -> usize {
        for_each_gc_weak!(self, w => w.strong_count(), w.strong_count())
    }

    fn trace(&self, f: &mut dyn FnMut(&Value), cells: &mut dyn FnMut(usize)) {
        for_each_gc_weak!(
            self,
            w => {
                if let Some(arc) = w.upgrade() {
                    if let Ok(g) = arc.lock() {
                        g.gc_trace(f);
                        g.gc_trace_cells(cells);
                    }
                }
            },
            {
                if let Some(arc) = w.upgrade() {
                    arc.gc_trace(f);
                    arc.gc_trace_cells(cells);
                }
            }
        );
    }

    fn clear(&self) {
        for_each_gc_weak!(
            self,
            w => {
                if let Some(arc) = w.upgrade() {
                    if let Ok(mut g) = arc.lock() {
                        g.gc_clear();
                    }
                }
            },
            {
                let _ = w;
            }
        );
    }

    /// Non-blocking approximate size walk for a tracked cell (`try_lock()` so
    /// `rescan_memory()` never blocks active worker threads, V6/V7).
    fn approx_bytes(&self) -> usize {
        for_each_gc_weak!(
            self,
            w => {
                if let Some(arc) = w.upgrade() {
                    if let Ok(g) = arc.try_lock() {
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
            },
            {
                if let Some(arc) = w.upgrade() {
                    let bytes = Cell::new(64usize.saturating_add(arc.gc_extra_bytes()));
                    arc.gc_trace(&mut |v: &Value| {
                        bytes.set(bytes.get().saturating_add(child_bytes(v)));
                    });
                    arc.gc_trace_cells(&mut |_: usize| {
                        bytes.set(bytes.get().saturating_add(8));
                    });
                    return bytes.get();
                }
                64
            }
        )
    }
}

struct Entry {
    weak: GcWeak,
    /// Generational age (`GC-02`): starts at 0 in `nursery`; promoted to
    /// `tenured` once `age >= PROMOTE_AGE`.
    age: u8,
}

/// Byte size of one YamGC 3.0 registry entry (`24` bytes on 64-bit, `12` bytes on wasm32).
pub const ENTRY_SIZE_BYTES: usize = std::mem::size_of::<Entry>();
const _: () = assert!(std::mem::size_of::<Entry>() <= 24);

/// Number of surviving minor collections before a nursery cell promotes to Gen-1 (`tenured`).
const PROMOTE_AGE: u8 = 2;

/// 16 cache-line-aligned registry shards (`GC-02`): eliminates global lock
/// contention when 8–32 worker threads flush their thread-local buffers.
const NUM_SHARDS: usize = 16;

struct ShardData {
    nursery: Vec<Entry>,
    tenured: Vec<Entry>,
    prune_at: usize,
    tenured_prune_at: usize,
}

impl ShardData {
    const fn new() -> Self {
        Self {
            nursery: Vec::new(),
            tenured: Vec::new(),
            prune_at: 512,
            tenured_prune_at: 4096,
        }
    }
}

#[repr(align(64))]
struct RegistryShard {
    inner: Mutex<ShardData>,
}

static SHARDS: [RegistryShard; NUM_SHARDS] = [const {
    RegistryShard {
        inner: Mutex::new(ShardData::new()),
    }
}; NUM_SHARDS];

/// Round-robin thread-to-shard assignment so up to 16 concurrent worker threads
/// flush to completely independent cache-line-padded shards with zero lock contention.
static NEXT_THREAD_SHARD: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn alloc_thread_shard() -> usize {
    NEXT_THREAD_SHARD.fetch_add(1, Ordering::Relaxed) & (NUM_SHARDS - 1)
}

const LOCAL_REGISTRY_CAP: usize = 8192;
/// Per-thread batch size when multithreaded (`R9-1`): avoids taking shard locks
/// and hammering `ALLOCS` on every container allocation across concurrent worker
/// threads, while keeping per-thread memory tight and pruning short-lived dead
/// entries locally before flushing.
const MT_LOCAL_REGISTRY_CAP: usize = 256;

struct LocalRegBuf {
    entries: Vec<Entry>,
    allocs: usize,
    shard: usize,
}

impl LocalRegBuf {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
            allocs: 0,
            shard: usize::MAX,
        }
    }

    #[inline]
    fn shard_idx(&mut self) -> usize {
        if self.shard == usize::MAX {
            self.shard = alloc_thread_shard();
        }
        self.shard
    }

    fn drain_live(&mut self) -> (Vec<Entry>, usize, usize) {
        let allocs = std::mem::take(&mut self.allocs);
        let shard = self.shard_idx();
        if self.entries.is_empty() {
            return (Vec::new(), allocs, shard);
        }
        self.entries.retain(|e| e.weak.strong_count() > 0);
        let drained = std::mem::take(&mut self.entries);
        (drained, allocs, shard)
    }
}

impl Drop for LocalRegBuf {
    fn drop(&mut self) {
        // Safe during thread exit / TLS teardown: accesses ONLY process-wide
        // statics (`SHARDS`, `ALLOCS`), never another `thread_local!`.
        let (drained, allocs, shard_idx) = self.drain_live();
        if allocs > 0 {
            ALLOCS.fetch_add(allocs, Ordering::AcqRel);
        }
        if !drained.is_empty() {
            let mut shard = SHARDS[shard_idx]
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            shard.nursery.extend(drained);
            prune_shard_locked(&mut shard);
        }
    }
}

thread_local! {
    /// Per-thread registration buffer (`RT-1` + `R9-1` + `GC-02`): avoids locking
    /// shared shards and contending on `ALLOCS` on every container allocation in
    /// both single-threaded and multithreaded execution.
    static LOCAL_REGISTRY: RefCell<LocalRegBuf> = const { RefCell::new(LocalRegBuf::new()) };
}

/// Flush any pending entries and allocation counts from this thread's
/// `LOCAL_REGISTRY` into its assigned registry shard, discarding entries whose
/// cells already died. Safe to call during TLS teardown (`try_with`).
pub fn flush_local_registry() {
    let Ok((drained, allocs, shard_idx)) = LOCAL_REGISTRY.try_with(|local| {
        if let Ok(mut buf) = local.try_borrow_mut() {
            buf.drain_live()
        } else {
            (Vec::new(), 0, 0)
        }
    }) else {
        return;
    };
    if allocs > 0 {
        ALLOCS.fetch_add(allocs, Ordering::AcqRel);
    }
    if drained.is_empty() {
        return;
    }
    let mut shard = SHARDS[shard_idx]
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    shard.nursery.extend(drained);
    prune_shard_locked(&mut shard);
}

/// Flush pending registrations and release the thread-local buffer's capacity
/// when a scheduler worker parks idle or retires (`P5-3`).
pub fn flush_and_shrink_local_registry() {
    flush_local_registry();
    let _ = LOCAL_REGISTRY.try_with(|local| {
        if let Ok(mut buf) = local.try_borrow_mut() {
            if buf.entries.is_empty() && buf.entries.capacity() > 0 {
                buf.entries.shrink_to_fit();
            }
        }
    });
}

#[inline]
fn prune_vec(v: &mut Vec<Entry>) {
    v.retain(|e| e.weak.strong_count() > 0);
    if v.capacity() > 2048 && v.capacity() > v.len().saturating_mul(4) {
        let target = v.len().saturating_mul(2).max(512);
        v.shrink_to(target);
    }
}

#[inline]
fn prune_shard_locked(shard: &mut ShardData) {
    if shard.nursery.len() > shard.prune_at {
        prune_vec(&mut shard.nursery);
        shard.prune_at = shard.nursery.len().saturating_mul(2).max(512);
    }
    if shard.tenured.len() > shard.tenured_prune_at {
        prune_vec(&mut shard.tenured);
        shard.tenured_prune_at = shard.tenured.len().saturating_mul(2).max(4096);
    }
}

/// Best-effort non-blocking prune of nursery dead weak handles across the 16
/// shards after thread-local sweeps release short-lived containers. Tenured
/// entries are read in O(1) without rescanning long-lived Gen-1 caches (`GC-02`).
/// Returns `(live_nursery, tenured_len)` summed across all shards acquired via `try_lock()`.
fn maybe_prune_dead_entries_gen() -> Option<(usize, usize)> {
    let mut nursery_live = 0usize;
    let mut tenured_live = 0usize;
    let mut locked_any = false;
    for s in &SHARDS {
        if let Ok(mut shard) = s.inner.try_lock() {
            locked_any = true;
            if shard.nursery.len() >= 256
                || (shard.nursery.capacity() > 2048
                    && shard.nursery.len() < shard.nursery.capacity() / 4)
            {
                prune_vec(&mut shard.nursery);
                shard.prune_at = shard.nursery.len().saturating_mul(2).max(512);
            }
            nursery_live = nursery_live.saturating_add(shard.nursery.len());
            tenured_live = tenured_live.saturating_add(shard.tenured.len());
        }
    }
    locked_any.then_some((nursery_live, tenured_live))
}

/// Best-effort non-blocking prune and capacity shrink of dead weak entries
/// across shards after thread-local sweeps release short-lived containers.
/// Returns `Some(live_len)` when at least one shard was pruned, `None` if all contended.
pub fn maybe_prune_dead_entries() -> Option<usize> {
    maybe_prune_dead_entries_gen().map(|(n, t)| n.saturating_add(t))
}

/// Prune dead weak entries and, if live (potentially cyclic) nursery or tenured
/// cells exceed their high-water thresholds, trigger a bounded cooperative STW
/// generational cycle sweep (`SRV-GC1` + `GC-02`).
pub fn maybe_collect_mt_highwater() {
    if !auto_enabled() {
        return;
    }
    flush_local_registry();
    if let Some((live_nursery, live_tenured)) = maybe_prune_dead_entries_gen() {
        let minor_due = live_nursery >= MT_MINOR_NEXT.load(Ordering::Acquire);
        let full_due = live_tenured >= TENURED_NEXT_GC.load(Ordering::Acquire)
            && PROMOTED_SINCE_FULL.load(Ordering::Acquire) >= 4096;
        if minor_due {
            if crate::sched::gc_quiescent() {
                collect_minor_or_escalate();
            } else {
                let _ = crate::sched::try_stw_collect(collect_minor_or_escalate);
            }
        } else if full_due {
            if crate::sched::gc_quiescent() {
                collect_full();
            } else {
                // P5-3: Run ONLY micro-STW snapshot handshake inside STW barrier (< 1 ms),
                // then execute concurrent SATB/CSR marking + incremental sweeping while
                // mutator worker threads continue running freely.
                if crate::sched::try_stw_collect(|| {
                    prepare_concurrent_full_snapshot();
                    0
                }) {
                    finish_concurrent_full_collection();
                }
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
            let shard_idx = buf.shard_idx();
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
            Some((batch, flush_allocs, shard_idx))
        } else {
            None
        }
    });
    match flushed {
        Ok(Some((batch, flush_allocs, shard_idx))) => {
            if flush_allocs > 0 {
                ALLOCS.fetch_add(flush_allocs, Ordering::AcqRel);
            }
            if let Some(batch) = batch {
                let mut shard = SHARDS[shard_idx]
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                shard.nursery.extend(batch);
                prune_shard_locked(&mut shard);
            }
        }
        _ => {
            // TLS already destroyed or re-entrantly borrowed: register directly.
            if let Some(e) = entry_opt {
                let id = e.weak.id();
                let shard_idx = ((id >> 4) ^ (id >> 12)) & (NUM_SHARDS - 1);
                let mut shard = SHARDS[shard_idx]
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                shard.nursery.push(e);
                prune_shard_locked(&mut shard);
            }
            ALLOCS.fetch_add(1, Ordering::AcqRel);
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
    #[doc(hidden)]
    fn gc_weak_mut(_weak: Weak<FastMutex<Self>>) -> GcWeak
    where
        Self: Sized,
    {
        unreachable!("gc_weak_mut not implemented for immutable GcTrace type")
    }
    #[doc(hidden)]
    fn gc_weak_immut(_weak: Weak<Self>) -> GcWeak
    where
        Self: Sized,
    {
        unreachable!("gc_weak_immut not implemented for mutable GcTrace type")
    }
}

impl GcTrace for VecData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        if let Some(items) = self.as_any_slice() {
            for v in items {
                f(v);
            }
        }
    }
    fn gc_clear(&mut self) {
        self.clear_items();
    }
    fn gc_extra_bytes(&self) -> usize {
        self.heap_bytes()
    }
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Vec(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Stack(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Queue(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Deque(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::List(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Set(weak)
    }
}

impl GcTrace for MapData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        // Keys are `MapKey` (scalars), never containers, so only values matter.
        for v in self.iter_values() {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.gc_clear_entries();
    }
    fn gc_extra_bytes(&self) -> usize {
        self.heap_bytes()
    }
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Map(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Tuple(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::BinTree(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Bst(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Heap(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::PrioQueue(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Graph(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::HashTable(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Trie(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Matrix(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Vector(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Bytes(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Ring(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Bag(weak)
    }
}

impl GcTrace for RefBoxData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        f(&self.value);
    }
    fn gc_clear(&mut self) {
        self.value = Value::Null;
    }
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::RefBox(weak)
    }
}

impl GcTrace for WeakMapData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for (_, w, v) in &self.entries {
            if w.strong_count() > 0 {
                f(v);
            }
        }
    }
    fn gc_clear(&mut self) {
        self.entries.clear();
    }
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::WeakMap(weak)
    }
}

impl GcTrace for FixedArrayData {
    fn gc_trace(&self, f: &mut dyn FnMut(&Value)) {
        for v in &self.items {
            f(v);
        }
    }
    fn gc_clear(&mut self) {
        self.items.clear();
    }
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::FixedArray(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::Instance(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::VmInstance(weak)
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
    fn gc_weak_mut(weak: Weak<FastMutex<Self>>) -> GcWeak {
        GcWeak::CompiledInstance(weak)
    }
}

/// Register a cell for cycle tracking and hand it back. Called at construction
/// sites (so the registry holds a *weak* handle; it never keeps a cell alive).
pub fn track<T: GcTrace + Send + 'static>(
    cell: Arc<crate::value::FastMutex<T>>,
) -> Arc<crate::value::FastMutex<T>> {
    let id = Arc::as_ptr(&cell) as *const () as usize;
    let weak = T::gc_weak_mut(Arc::downgrade(&cell));
    let entry = Entry { weak, age: 0 };
    // When `runtime.memory_limit_mb` is active and a newly created container
    // already holds a large payload (`>= 64 KiB`, e.g. `bytes(10_000_000)` or
    // `matrix(...)`), register it directly into a shared shard instead of
    // buffering in `LOCAL_REGISTRY`, and bump `PENDING_ALLOC_BYTES` so
    // `check_memory_cap` / `check_single_allocation` observe it immediately
    // across all worker threads (V6/V7).
    if crate::budget::active_mem_cap_mb() > 0 {
        let extra = cell.try_lock().map_or(0, |g| g.gc_extra_bytes());
        if extra >= 64 * 1024 {
            let shard_idx = ((id >> 4) ^ (id >> 12)) & (NUM_SHARDS - 1);
            {
                let mut shard = SHARDS[shard_idx]
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                shard.nursery.push(entry);
                prune_shard_locked(&mut shard);
            }
            ALLOCS.fetch_add(1, Ordering::AcqRel);
            PENDING_ALLOC_BYTES.fetch_add(extra, Ordering::Relaxed);
            release_large_reserve(extra);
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
    let entry = Entry {
        weak: T::gc_weak_immut(Arc::downgrade(&cell)),
        age: 0,
    };
    register_entry(entry);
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
        // Guaranteed-acyclic leaf types (`Trie`, `Matrix`, `Vector`, `Bytes`)
        // have out-degree 0 and can never participate in reference cycles (`GC-01`).
        Value::Trie(_) | Value::Matrix(_) | Value::Vector(_) | Value::Bytes(_) => {}
        Value::Ring(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::Bag(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::RefBox(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::WeakMap(a) => f(Arc::as_ptr(a) as *const () as usize),
        Value::FixedArray(a) => f(Arc::as_ptr(a) as *const () as usize),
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
    let mut seen = FxHashSet::default();
    let mut total = 0usize;
    for s in &SHARDS {
        let mut shard = s.inner.lock().unwrap_or_else(|e| e.into_inner());
        shard
            .tenured
            .retain(|e| e.weak.strong_count() > 0 && seen.insert(e.weak.id()));
        shard
            .nursery
            .retain(|e| e.weak.strong_count() > 0 && seen.insert(e.weak.id()));
        total = total
            .saturating_add(shard.tenured.len())
            .saturating_add(shard.nursery.len());
    }
    total
}

/// 512-byte Card-Table granularity (`CARD_SHIFT = 9`, `P5-2`) + SATB pre-write
/// barrier (`P5-3`) for YamGC 3.0. Completely lock-free on repeat stores to an
/// already-dirty 512-byte card and zero-cost when `SATB_ARMED == false`.
///
/// **Telemetry, not a safety barrier (`GC-01`).** The card table records which
/// 512-byte regions were mutated so `gc_stats()` and tests can report card
/// activity. `collect_minor()` does **not** scan dirty cards: it relies on the
/// `Arc` strong-count root arithmetic (`external(cell) = strong_count -
/// internal_edges`), so correctness does not depend on this table. Do not
/// remove the strong-count root calculation and assume card scanning covers it.
pub const CARD_SHIFT: usize = 9;
const CARD_TABLE_SLOTS: usize = 16_384;
const CARD_TABLE_MASK: usize = CARD_TABLE_SLOTS - 1;

static CARD_TABLE: [std::sync::atomic::AtomicU8; CARD_TABLE_SLOTS] =
    [const { std::sync::atomic::AtomicU8::new(0) }; CARD_TABLE_SLOTS];
static DIRTY_CARD_QUEUE: Mutex<Vec<usize>> = Mutex::new(Vec::new());
static DIRTY_CARD_COUNT: AtomicUsize = AtomicUsize::new(0);
static LAST_DIRTY_CARDS: AtomicUsize = AtomicUsize::new(0);
static TOTAL_CARD_MARKS: AtomicU64 = AtomicU64::new(0);

static SATB_ARMED: AtomicBool = AtomicBool::new(false);
static SATB_BUFFER: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Test-only: arm SATB with an empty buffer (`GC-02` / `GC-03` tests).
#[cfg(test)]
pub(crate) fn test_arm_satb() {
    let mut sb = SATB_BUFFER.lock().unwrap_or_else(|e| e.into_inner());
    sb.clear();
    SATB_ARMED.store(true, Ordering::Release);
}

/// Test-only: disarm SATB and return every recorded child cell id.
#[cfg(test)]
pub(crate) fn test_drain_satb() -> Vec<usize> {
    SATB_ARMED.store(false, Ordering::Release);
    let mut sb = SATB_BUFFER.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *sb)
}

/// Fast check returning `true` for scalars and Zero-GC off-heap handles (`IoBuf`,
/// `ArenaSlice`) that cannot form reference cycles inside YamGC (`P5-2`, `P5-4`).
#[inline(always)]
pub fn is_scalar_ref_free(v: &Value) -> bool {
    matches!(
        v,
        Value::Null
            | Value::Bool(_)
            | Value::Int(_)
            | Value::Float(_)
            | Value::Ptr(_)
            | Value::Str(_)
            | Value::IoBuf(_)
            | Value::ArenaSlice(_)
    )
}

/// 512-byte Card-Table write barrier (`P5-2`): call when writing `child` into
/// a container or instance at `container_addr`. Fast-exits in 1 comparison for
/// scalars/off-heap handles and performs zero atomic RMW on already-dirty cards.
///
/// This is a **diagnostic telemetry** hook (`GC-01`), not a correctness
/// barrier: minor collection never scans dirty cards (see `collect_minor`).
/// `DIRTY_CARD_QUEUE` is updated opportunistically under `try_lock()`, so a
/// contended store may be counted without being queued.
#[inline]
pub fn card_write_barrier(container_addr: usize, child: &Value) {
    if is_scalar_ref_free(child) {
        return;
    }
    let slot = (container_addr >> CARD_SHIFT) & CARD_TABLE_MASK;
    if CARD_TABLE[slot].load(Ordering::Relaxed) == 0
        && CARD_TABLE[slot].swap(1, Ordering::AcqRel) == 0
    {
        TOTAL_CARD_MARKS.fetch_add(1, Ordering::Relaxed);
        DIRTY_CARD_COUNT.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut q) = DIRTY_CARD_QUEUE.try_lock() {
            q.push(slot);
        }
    }
}

/// Snapshot-At-The-Beginning (SATB) pre-write barrier (`P5-3`): preserves
/// overwritten child cell references while concurrent CSR graph marking runs.
///
/// `GC-02`: records **every** child cell id of `old` — the fast inline array
/// covers the common 1–8 child case without allocating, and a `Vec` spill
/// holds any additional ids so large composites are never truncated.
#[inline]
pub fn satb_pre_write_barrier(old: &Value) {
    if !SATB_ARMED.load(Ordering::Acquire) || is_scalar_ref_free(old) {
        return;
    }
    let mut inline = [0usize; 8];
    let mut n = 0usize;
    let mut visited = 0usize;
    let mut overflow: Vec<usize> = Vec::new();
    for_each_cell_id(old, &mut |cid| {
        visited += 1;
        if n < inline.len() {
            inline[n] = cid;
            n += 1;
        } else {
            overflow.push(cid);
        }
    });
    debug_assert_eq!(
        visited,
        n + overflow.len(),
        "GC-02: SATB barrier dropped a child cell id"
    );
    if n > 0 || !overflow.is_empty() {
        let mut g = SATB_BUFFER.lock().unwrap_or_else(|e| e.into_inner());
        g.extend_from_slice(&inline[..n]);
        g.extend_from_slice(&overflow);
    }
}

/// Central child-slot **insert** barrier (`GC-03`): storing `new` into a fresh
/// or appended slot (no previous child is displaced). All container setters
/// must go through one of the three `*_child_barrier` helpers so a mutation
/// path cannot silently omit the card/SATB barriers.
#[inline]
pub fn insert_child_barrier(container_addr: usize, new: &Value) {
    debug_assert!(
        container_addr != 0 || is_scalar_ref_free(new),
        "GC-03: insert_child_barrier needs the container address for non-scalar children"
    );
    card_write_barrier(container_addr, new);
}

/// Central child-slot **replace** barrier (`GC-03`): `old` is overwritten by
/// `new`. Runs the SATB pre-write barrier on the displaced child and the card
/// table barrier for the stored child.
#[inline]
pub fn store_child_barrier(container_addr: usize, old: &Value, new: &Value) {
    debug_assert!(
        container_addr != 0 || is_scalar_ref_free(new),
        "GC-03: store_child_barrier needs the container address for non-scalar children"
    );
    satb_pre_write_barrier(old);
    card_write_barrier(container_addr, new);
}

/// Central child-slot **removal** barrier (`GC-03`): `old` is removed without a
/// replacement (pop / remove / truncate / clear of a single slot).
#[inline]
pub fn drop_child_barrier(old: &Value) {
    satb_pre_write_barrier(old);
}

/// Drain and reset all dirty 512-byte card-table entries (`O(dirty_cards)`) and
/// record the count in `LAST_DIRTY_CARDS` for `gc_stats()`.
///
/// Telemetry only (`GC-01`): the returned count is not used by `collect_minor`,
/// and when the queue lock is busy the whole table is cleared instead (which
/// only loses telemetry precision, never GC correctness).
pub fn drain_dirty_cards() -> usize {
    let mut n = DIRTY_CARD_COUNT.swap(0, Ordering::AcqRel);
    if let Ok(mut q) = DIRTY_CARD_QUEUE.try_lock() {
        for slot in q.drain(..) {
            CARD_TABLE[slot].store(0, Ordering::Release);
        }
    } else {
        for card in &CARD_TABLE {
            if card.load(Ordering::Relaxed) != 0 {
                card.store(0, Ordering::Release);
            }
        }
    }
    if n > CARD_TABLE_SLOTS {
        n = CARD_TABLE_SLOTS;
    }
    LAST_DIRTY_CARDS.store(n, Ordering::Relaxed);
    n
}

/// Snapshot of generational YamGC telemetry (for tests and diagnostics).
#[derive(Debug, Clone, Copy, Default)]
pub struct GcStats {
    pub minor_collections: usize,
    pub full_collections: usize,
    pub last_minor_us: u64,
    pub max_minor_us: u64,
    pub total_minor_us: u64,
    pub last_full_us: u64,
    pub max_full_us: u64,
    pub total_full_us: u64,
    pub last_stw_us: u64,
    pub max_stw_us: u64,
    pub nursery_cells: usize,
    pub tenured_cells: usize,
    pub tenured_next_gc: usize,
    pub tenured_pacing_x10: usize,
    pub dirty_cards: usize,
    pub total_card_marks: u64,
    pub concurrent_marks: usize,
    pub incremental_sweeps: usize,
}

static MINOR_COLLECTIONS: AtomicUsize = AtomicUsize::new(0);
static FULL_COLLECTIONS: AtomicUsize = AtomicUsize::new(0);
static LAST_MINOR_US: AtomicU64 = AtomicU64::new(0);
static MAX_MINOR_US: AtomicU64 = AtomicU64::new(0);
static TOTAL_MINOR_US: AtomicU64 = AtomicU64::new(0);
static LAST_FULL_US: AtomicU64 = AtomicU64::new(0);
static MAX_FULL_US: AtomicU64 = AtomicU64::new(0);
static TOTAL_FULL_US: AtomicU64 = AtomicU64::new(0);
static LAST_STW_US: AtomicU64 = AtomicU64::new(0);
static MAX_STW_US: AtomicU64 = AtomicU64::new(0);
static CONCURRENT_MARKS: AtomicUsize = AtomicUsize::new(0);
static INCREMENTAL_SWEEPS: AtomicUsize = AtomicUsize::new(0);

/// Read generational GC counters and pause timings (microseconds).
pub fn stats() -> GcStats {
    let mut nursery_cells = 0usize;
    let mut tenured_cells = 0usize;
    for s in &SHARDS {
        let shard = s.inner.lock().unwrap_or_else(|e| e.into_inner());
        nursery_cells = nursery_cells.saturating_add(shard.nursery.len());
        tenured_cells = tenured_cells.saturating_add(shard.tenured.len());
    }
    GcStats {
        minor_collections: MINOR_COLLECTIONS.load(Ordering::Relaxed),
        full_collections: FULL_COLLECTIONS.load(Ordering::Relaxed),
        last_minor_us: LAST_MINOR_US.load(Ordering::Relaxed),
        max_minor_us: MAX_MINOR_US.load(Ordering::Relaxed),
        total_minor_us: TOTAL_MINOR_US.load(Ordering::Relaxed),
        last_full_us: LAST_FULL_US.load(Ordering::Relaxed),
        max_full_us: MAX_FULL_US.load(Ordering::Relaxed),
        total_full_us: TOTAL_FULL_US.load(Ordering::Relaxed),
        last_stw_us: LAST_STW_US.load(Ordering::Relaxed),
        max_stw_us: MAX_STW_US.load(Ordering::Relaxed),
        nursery_cells,
        tenured_cells,
        tenured_next_gc: TENURED_NEXT_GC.load(Ordering::Acquire),
        tenured_pacing_x10: TENURED_PACING_X10.load(Ordering::Relaxed),
        dirty_cards: LAST_DIRTY_CARDS
            .load(Ordering::Relaxed)
            .max(DIRTY_CARD_COUNT.load(Ordering::Relaxed)),
        total_card_marks: TOTAL_CARD_MARKS.load(Ordering::Relaxed),
        concurrent_marks: CONCURRENT_MARKS.load(Ordering::Relaxed),
        incremental_sweeps: INCREMENTAL_SWEEPS.load(Ordering::Relaxed),
    }
}

/// Reset recorded pause high-water marks (used by unit/stress tests).
pub fn reset_pause_stats() {
    MINOR_COLLECTIONS.store(0, Ordering::Relaxed);
    FULL_COLLECTIONS.store(0, Ordering::Relaxed);
    LAST_MINOR_US.store(0, Ordering::Relaxed);
    MAX_MINOR_US.store(0, Ordering::Relaxed);
    TOTAL_MINOR_US.store(0, Ordering::Relaxed);
    LAST_FULL_US.store(0, Ordering::Relaxed);
    MAX_FULL_US.store(0, Ordering::Relaxed);
    TOTAL_FULL_US.store(0, Ordering::Relaxed);
    LAST_STW_US.store(0, Ordering::Relaxed);
    MAX_STW_US.store(0, Ordering::Relaxed);
    CONCURRENT_MARKS.store(0, Ordering::Relaxed);
    INCREMENTAL_SWEEPS.store(0, Ordering::Relaxed);
    LAST_DIRTY_CARDS.store(0, Ordering::Relaxed);
    TOTAL_CARD_MARKS.store(0, Ordering::Relaxed);
}

type SnapEntry = GcWeak;

/// Threshold above which read-only CSR edge extraction fans out across scoped
/// worker threads during multithreaded collections (`GC-02`, zero `unsafe`).
#[cfg(not(target_arch = "wasm32"))]
const PARALLEL_TRACE_MIN_CELLS: usize = 32_768;

/// Run external-reference mark-sweep over `snapshot`, returning the number of
/// closed-cycle cells cleared.
///
/// Soundness for both minor (`nursery`-only) and full (`nursery + tenured`)
/// snapshots: any cell outside `snapshot` (including every Tenured cell during a
/// minor collection) is NOT traced, so its strong reference into a cell `y` in
/// `snapshot` is NOT subtracted from `strong[y]`. Thus `strong[y] > internal[y]`
/// automatically holds for every Tenured→Nursery reference, pinning it as a root
/// with zero write-barrier overhead and zero risk of premature reclamation.
fn collect_snapshot(snapshot: Vec<SnapEntry>) -> usize {
    let n = snapshot.len();
    if n == 0 {
        return 0;
    }

    // Strong counts, read before any upgrade (so our own temporary refs are not
    // counted).
    let strong: Vec<usize> = snapshot.iter().map(GcWeak::strong_count).collect();

    let mut index: FxHashMap<usize, usize> =
        FxHashMap::with_capacity_and_hasher(n, Default::default());
    for (i, w) in snapshot.iter().enumerate() {
        index.insert(w.id(), i);
    }

    // Build flat CSR adjacency list (`MEM-1` + `GC-02`): parallelized across
    // scoped worker threads when `n >= PARALLEL_TRACE_MIN_CELLS` in multithreaded
    // mode (100% safe Rust; all Spid3r mutators are parked at the STW barrier).
    let mut internal = vec![0usize; n];
    let (edge_offsets, edge_targets) = build_csr_edges(&snapshot, &index, &mut internal);

    // Roots = cells held from outside the snapshot set (external > 0). Mark all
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
            snapshot[i].clear();
            freed += 1;
        }
    }
    drop(snapshot);
    freed
}

#[cfg(not(target_arch = "wasm32"))]
fn trace_chunk_csr(
    chunk: &[SnapEntry],
    index: &FxHashMap<usize, usize>,
) -> (Vec<usize>, Vec<usize>) {
    let mut local_offsets: Vec<usize> = Vec::with_capacity(chunk.len());
    let mut local_targets: Vec<usize> = Vec::with_capacity(chunk.len());
    let mut scratch_val_cids: Vec<usize> = Vec::with_capacity(16);
    let mut scratch_cell_cids: Vec<usize> = Vec::with_capacity(4);
    for snap in chunk {
        scratch_val_cids.clear();
        scratch_cell_cids.clear();
        snap.trace(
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
                local_targets.push(j);
            }
        }
        local_offsets.push(local_targets.len());
    }
    (local_offsets, local_targets)
}

fn build_csr_edges(
    snapshot: &[SnapEntry],
    index: &FxHashMap<usize, usize>,
    internal: &mut [usize],
) -> (Vec<usize>, Vec<usize>) {
    let n = snapshot.len();
    #[cfg(not(target_arch = "wasm32"))]
    if n >= PARALLEL_TRACE_MIN_CELLS && crate::value::is_multithreaded() {
        let workers = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(1)
            .clamp(1, 8);
        if workers > 1 {
            let chunk_len = n.div_ceil(workers);
            let chunks: Vec<&[SnapEntry]> = snapshot.chunks(chunk_len).collect();
            let results: Vec<(Vec<usize>, Vec<usize>)> = std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(chunks.len().saturating_sub(1));
                for &chunk in &chunks[1..] {
                    handles.push(s.spawn(move || trace_chunk_csr(chunk, index)));
                }
                let mut out = Vec::with_capacity(chunks.len());
                out.push(trace_chunk_csr(chunks[0], index));
                for h in handles {
                    out.push(h.join().unwrap_or_default());
                }
                out
            });
            let total_edges: usize = results.iter().map(|(_, t)| t.len()).sum();
            let mut edge_offsets = Vec::with_capacity(n + 1);
            let mut edge_targets = Vec::with_capacity(total_edges);
            edge_offsets.push(0);
            for (local_offsets, local_targets) in results {
                let base = edge_targets.len();
                for &j in &local_targets {
                    internal[j] += 1;
                }
                edge_targets.extend_from_slice(&local_targets);
                for off in local_offsets {
                    edge_offsets.push(base + off);
                }
            }
            return (edge_offsets, edge_targets);
        }
    }

    let mut edge_offsets: Vec<usize> = Vec::with_capacity(n + 1);
    let mut edge_targets: Vec<usize> = Vec::with_capacity(n);
    let mut scratch_val_cids: Vec<usize> = Vec::with_capacity(16);
    let mut scratch_cell_cids: Vec<usize> = Vec::with_capacity(4);
    edge_offsets.push(0);
    for snap in snapshot {
        scratch_val_cids.clear();
        scratch_cell_cids.clear();
        snap.trace(
            &mut |v: &Value| {
                for_each_cell_id(v, &mut |cid| scratch_val_cids.push(cid));
            },
            &mut |cid: usize| {
                scratch_cell_cids.push(cid);
            },
        );
        for &cid in scratch_val_cids.iter().chain(scratch_cell_cids.iter()) {
            if let Some(&j) = index.get(&cid) {
                internal[j] += 1;
                edge_targets.push(j);
            }
        }
        edge_offsets.push(edge_targets.len());
    }
    (edge_offsets, edge_targets)
}

/// Serializes concurrent `collect_minor()` / `collect_full()` passes so two
/// threads never overlap inside `collect_snapshot()` and pollute each other's
/// `Weak::strong_count()` root calculations via temporary `Weak::upgrade()`
/// handles.
static COLLECT_LOCK: Mutex<()> = Mutex::new(());

/// Run a **minor (Gen-0 nursery-only)** cycle collection (`GC-02`). Scans only
/// recently allocated nursery cells (`O(N_nursery)`), leaving tenured Gen-1
/// caches completely untouched while safely treating all Tenured→Nursery
/// references as conservative external roots. Surviving nursery cells age and
/// promote to `tenured` once `age >= PROMOTE_AGE`.
///
/// Correctness rests on the `Arc` strong-count root arithmetic, **not** on the
/// 512-byte card table: `drain_dirty_cards()` here only refreshes telemetry
/// (`GC-01`). A tenured container holding a nursery child keeps that child
/// alive through its strong count, so no card rescan is required.
pub fn collect_minor() -> usize {
    let _collect_guard = COLLECT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(not(target_arch = "wasm32"))]
    let t0 = std::time::Instant::now();

    flush_local_registry();
    ALLOCS.store(0, Ordering::Release);

    let mut snapshot: Vec<SnapEntry> = Vec::with_capacity(8192);
    let mut seen = FxHashSet::with_capacity_and_hasher(8192, Default::default());
    for s in &SHARDS {
        let mut shard = s.inner.lock().unwrap_or_else(|e| e.into_inner());
        shard
            .nursery
            .retain(|e| e.weak.strong_count() > 0 && seen.insert(e.weak.id()));
        snapshot.reserve(shard.nursery.len());
        for e in &shard.nursery {
            snapshot.push(e.weak.clone());
        }
    }

    if snapshot.is_empty() {
        let _ = drain_dirty_cards();
        MINOR_NEXT_GC.store(1024, Ordering::Release);
        MT_MINOR_NEXT.store(8_192, Ordering::Release);
        return 0;
    }

    let _dirty_cards = drain_dirty_cards();
    let freed = collect_snapshot(snapshot);

    // Prune dead nursery cells and promote aged survivors (`age >= PROMOTE_AGE`)
    // into Gen-1 `tenured`. `shard.nursery` was already deduplicated by `seen`
    // above while all mutators are parked at the STW barrier, so no second
    // `FxHashSet` allocation is needed here (`GC-02`).
    let mut nursery_surviving = 0usize;
    let mut promoted = 0usize;
    for s in &SHARDS {
        let mut shard = s.inner.lock().unwrap_or_else(|e| e.into_inner());
        let old_nursery = std::mem::take(&mut shard.nursery);
        let mut kept_nursery = Vec::with_capacity(old_nursery.len().min(2048));
        for mut e in old_nursery {
            if e.weak.strong_count() == 0 {
                continue;
            }
            e.age = e.age.saturating_add(1);
            if e.age >= PROMOTE_AGE {
                shard.tenured.push(e);
                promoted += 1;
            } else {
                kept_nursery.push(e);
            }
        }
        shard.nursery = kept_nursery;
        nursery_surviving = nursery_surviving.saturating_add(shard.nursery.len());
        shard.prune_at = shard.nursery.len().saturating_mul(2).max(512);
        shard.tenured_prune_at = shard.tenured.len().saturating_mul(2).max(4096);
    }

    PROMOTED_SINCE_FULL.fetch_add(promoted, Ordering::AcqRel);
    MINOR_NEXT_GC.store(
        nursery_surviving.saturating_mul(2).clamp(1024, 16_384),
        Ordering::Release,
    );
    MT_MINOR_NEXT.store(
        nursery_surviving.saturating_mul(2).clamp(4_096, 8_192),
        Ordering::Release,
    );

    MINOR_COLLECTIONS.fetch_add(1, Ordering::Relaxed);
    #[cfg(not(target_arch = "wasm32"))]
    {
        let us = t0.elapsed().as_micros().min(u64::MAX as u128) as u64;
        LAST_MINOR_US.store(us, Ordering::Relaxed);
        MAX_MINOR_US.fetch_max(us, Ordering::Relaxed);
        TOTAL_MINOR_US.fetch_add(us, Ordering::Relaxed);
    }

    if crate::budget::active_mem_cap_mb() > 0 {
        rescan_memory();
    } else {
        LAST_MEM_SCAN_MS.store(i64::MIN, Ordering::Relaxed);
    }
    freed
}

/// Run a minor collection and escalate to a full Gen-0+Gen-1 collection only if
/// promoted tenured cells have crossed the adaptive 2× tenured watermark.
fn collect_minor_or_escalate() -> usize {
    let freed = collect_minor();
    let promoted = PROMOTED_SINCE_FULL.load(Ordering::Acquire);
    if promoted >= 4096 {
        let mut tenured_total = 0usize;
        for s in &SHARDS {
            let shard = s.inner.lock().unwrap_or_else(|e| e.into_inner());
            tenured_total = tenured_total.saturating_add(shard.tenured.len());
        }
        if tenured_total >= TENURED_NEXT_GC.load(Ordering::Acquire) {
            return freed.saturating_add(collect_full());
        }
    }
    freed
}

#[inline]
const fn next_tenured_pacing_x10(
    cur_x10: usize,
    tenured_before: usize,
    tenured_surviving: usize,
    freed: usize,
) -> usize {
    if tenured_before >= 1024
        && freed == 0
        && tenured_surviving.saturating_mul(20) >= tenured_before.saturating_mul(19)
    {
        let next = cur_x10 + 10;
        if next > 40 {
            40
        } else {
            next
        }
    } else {
        20
    }
}

struct FullSnapshotHandshake {
    snapshot: Vec<SnapEntry>,
    strong: Vec<usize>,
    index: FxHashMap<usize, usize>,
    tenured_before: usize,
    #[cfg(not(target_arch = "wasm32"))]
    started_at: std::time::Instant,
}

static PENDING_CONCURRENT_SNAPSHOT: Mutex<Option<FullSnapshotHandshake>> = Mutex::new(None);
const INC_SWEEP_BATCH: usize = 256;

/// **Phase 1 of YamGC 3.0 Full Collection (`P5-3`)**: micro-STW snapshot handshake.
/// Flushes thread-local registries, arms the SATB pre-write barrier, snapshots
/// `strong_count` + weak handles, and records `LAST_STW_US` / `MAX_STW_US`.
fn capture_full_snapshot_handshake() -> Option<FullSnapshotHandshake> {
    #[cfg(not(target_arch = "wasm32"))]
    let started_at = std::time::Instant::now();
    #[cfg(not(target_arch = "wasm32"))]
    let stw_t0 = started_at;

    flush_local_registry();
    ALLOCS.store(0, Ordering::Release);
    PROMOTED_SINCE_FULL.store(0, Ordering::Release);

    {
        let mut sb = SATB_BUFFER.lock().unwrap_or_else(|e| e.into_inner());
        sb.clear();
    }
    SATB_ARMED.store(true, Ordering::Release);

    let mut snapshot: Vec<SnapEntry> = Vec::new();
    let mut seen = FxHashSet::default();
    let mut tenured_before = 0usize;
    for s in &SHARDS {
        let mut shard = s.inner.lock().unwrap_or_else(|e| e.into_inner());
        shard
            .tenured
            .retain(|e| e.weak.strong_count() > 0 && seen.insert(e.weak.id()));
        tenured_before = tenured_before.saturating_add(shard.tenured.len());
        shard
            .nursery
            .retain(|e| e.weak.strong_count() > 0 && seen.insert(e.weak.id()));
        snapshot.reserve(shard.tenured.len() + shard.nursery.len());
        for e in shard.tenured.iter().chain(shard.nursery.iter()) {
            snapshot.push(e.weak.clone());
        }
    }

    let n = snapshot.len();
    if n == 0 {
        SATB_ARMED.store(false, Ordering::Release);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let stw_us = stw_t0.elapsed().as_micros().min(u64::MAX as u128) as u64;
            LAST_STW_US.store(stw_us, Ordering::Relaxed);
            MAX_STW_US.fetch_max(stw_us, Ordering::Relaxed);
        }
        return None;
    }

    let strong: Vec<usize> = snapshot.iter().map(GcWeak::strong_count).collect();
    let mut index: FxHashMap<usize, usize> =
        FxHashMap::with_capacity_and_hasher(n, Default::default());
    for (i, w) in snapshot.iter().enumerate() {
        index.insert(w.id(), i);
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let stw_us = stw_t0.elapsed().as_micros().min(u64::MAX as u128) as u64;
        LAST_STW_US.store(stw_us, Ordering::Relaxed);
        MAX_STW_US.fetch_max(stw_us, Ordering::Relaxed);
    }

    Some(FullSnapshotHandshake {
        snapshot,
        strong,
        index,
        tenured_before,
        #[cfg(not(target_arch = "wasm32"))]
        started_at,
    })
}

fn prepare_concurrent_full_snapshot() {
    let snap = capture_full_snapshot_handshake();
    let mut guard = PENDING_CONCURRENT_SNAPSHOT
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = snap;
}

/// **Phase 2 + Phase 3 of YamGC 3.0 Full Collection (`P5-3`)**:
/// - Phase 2 runs concurrent multi-core CSR edge extraction + SATB pin merge + DFS marking.
/// - Phase 3 runs incremental paced sweeping in `INC_SWEEP_BATCH = 256`-cell batches.
fn run_concurrent_mark_and_incremental_sweep(hs: FullSnapshotHandshake) -> usize {
    let n = hs.snapshot.len();
    let mut internal = vec![0usize; n];
    let (edge_offsets, edge_targets) = build_csr_edges(&hs.snapshot, &hs.index, &mut internal);

    let mut marked = vec![false; n];
    let mut stack: Vec<usize> = Vec::with_capacity(n.min(4096));
    for i in 0..n {
        if hs.strong[i] > internal[i] {
            marked[i] = true;
            stack.push(i);
        }
    }

    // Drain SATB pre-write buffer captured while mutator threads ran concurrently
    // and mark those cells conservative roots before disarming SATB.
    {
        let mut sb = SATB_BUFFER.lock().unwrap_or_else(|e| e.into_inner());
        for cid in sb.drain(..) {
            if let Some(&idx) = hs.index.get(&cid) {
                if !marked[idx] {
                    marked[idx] = true;
                    stack.push(idx);
                }
            }
        }
    }
    SATB_ARMED.store(false, Ordering::Release);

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
    CONCURRENT_MARKS.fetch_add(1, Ordering::Relaxed);

    // Phase 3: incremental paced sweeping in bounded `INC_SWEEP_BATCH` chunks.
    let mut freed = 0usize;
    let mut idx = 0usize;
    while idx < n {
        let chunk_end = (idx + INC_SWEEP_BATCH).min(n);
        let mut cleared_in_batch = false;
        for (i, &is_marked) in marked.iter().enumerate().take(chunk_end).skip(idx) {
            if !is_marked {
                // Re-check strong_count so a concurrent mutator retaining a handle cannot race;
                // `cur_strong == 0` means clearing an earlier node in the same cycle already freed it.
                let cur_strong = hs.snapshot[i].strong_count();
                if cur_strong == 0 {
                    freed += 1;
                    cleared_in_batch = true;
                } else if cur_strong <= hs.strong[i] {
                    hs.snapshot[i].clear();
                    freed += 1;
                    cleared_in_batch = true;
                }
            }
        }
        if cleared_in_batch {
            INCREMENTAL_SWEEPS.fetch_add(1, Ordering::Relaxed);
        }
        idx = chunk_end;
        #[cfg(not(target_arch = "wasm32"))]
        if idx < n && crate::value::is_multithreaded() {
            std::thread::yield_now();
        }
    }
    drop(hs.snapshot);

    // Prune dead cells across both generations and promote aged nursery survivors.
    let mut nursery_surviving = 0usize;
    let mut tenured_surviving = 0usize;
    let mut seen_post = FxHashSet::default();
    for s in &SHARDS {
        let mut shard = s.inner.lock().unwrap_or_else(|e| e.into_inner());
        shard
            .tenured
            .retain(|e| e.weak.strong_count() > 0 && seen_post.insert(e.weak.id()));
        let old_nursery = std::mem::take(&mut shard.nursery);
        let mut kept_nursery = Vec::with_capacity(old_nursery.len());
        for mut e in old_nursery {
            if e.weak.strong_count() == 0 || !seen_post.insert(e.weak.id()) {
                continue;
            }
            e.age = e.age.saturating_add(1);
            if e.age >= PROMOTE_AGE {
                shard.tenured.push(e);
            } else {
                kept_nursery.push(e);
            }
        }
        shard.nursery = kept_nursery;
        if shard.tenured.capacity() > 4096
            && shard.tenured.capacity() > shard.tenured.len().saturating_mul(4)
        {
            let target = shard.tenured.len().saturating_mul(2).max(1024);
            shard.tenured.shrink_to(target);
        }
        nursery_surviving = nursery_surviving.saturating_add(shard.nursery.len());
        tenured_surviving = tenured_surviving.saturating_add(shard.tenured.len());
        shard.prune_at = shard.nursery.len().saturating_mul(2).max(512);
        shard.tenured_prune_at = shard.tenured.len().saturating_mul(2).max(4096);
    }
    let _ = drain_dirty_cards();

    let pacing_x10 = next_tenured_pacing_x10(
        TENURED_PACING_X10.load(Ordering::Relaxed),
        hs.tenured_before,
        tenured_surviving,
        freed,
    );
    TENURED_PACING_X10.store(pacing_x10, Ordering::Relaxed);

    MINOR_NEXT_GC.store(
        nursery_surviving.saturating_mul(2).clamp(1024, 16_384),
        Ordering::Release,
    );
    MT_MINOR_NEXT.store(
        nursery_surviving.saturating_mul(2).clamp(4_096, 8_192),
        Ordering::Release,
    );
    TENURED_NEXT_GC.store(
        (tenured_surviving.saturating_mul(pacing_x10) / 10).max(32_768),
        Ordering::Release,
    );

    FULL_COLLECTIONS.fetch_add(1, Ordering::Relaxed);
    #[cfg(not(target_arch = "wasm32"))]
    {
        let us = hs.started_at.elapsed().as_micros().min(u64::MAX as u128) as u64;
        LAST_FULL_US.store(us, Ordering::Relaxed);
        MAX_FULL_US.fetch_max(us, Ordering::Relaxed);
        TOTAL_FULL_US.fetch_add(us, Ordering::Relaxed);
    }

    if crate::budget::active_mem_cap_mb() > 0 {
        rescan_memory();
    } else {
        LAST_MEM_SCAN_MS.store(i64::MIN, Ordering::Relaxed);
    }
    freed
}

fn finish_concurrent_full_collection() -> usize {
    let hs_opt = {
        let mut guard = PENDING_CONCURRENT_SNAPSHOT
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.take()
    };
    let Some(hs) = hs_opt else {
        MINOR_NEXT_GC.store(1024, Ordering::Release);
        MT_MINOR_NEXT.store(16_384, Ordering::Release);
        TENURED_PACING_X10.store(20, Ordering::Relaxed);
        TENURED_NEXT_GC.store(32_768, Ordering::Release);
        return 0;
    };
    let _collect_guard = COLLECT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    run_concurrent_mark_and_incremental_sweep(hs)
}

/// Run a **full (Gen-0 nursery + Gen-1 tenured)** cycle collection (`P5-3`),
/// using Phase 1 micro-STW snapshot handshake -> Phase 2 SATB/CSR marking ->
/// Phase 3 incremental paced sweeping.
pub fn collect_full() -> usize {
    let _collect_guard = COLLECT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(hs) = capture_full_snapshot_handshake() else {
        MINOR_NEXT_GC.store(1024, Ordering::Release);
        MT_MINOR_NEXT.store(16_384, Ordering::Release);
        TENURED_PACING_X10.store(20, Ordering::Relaxed);
        TENURED_NEXT_GC.store(32_768, Ordering::Release);
        return 0;
    };
    run_concurrent_mark_and_incremental_sweep(hs)
}

/// Run one full collection pass; returns the number of cells swept. Safe to
/// call at any quiescent point (explicit `gc_collect()` always runs a full
/// Gen-0+Gen-1 sweep so cross-generation cycles are deterministically reclaimed).
pub fn collect() -> usize {
    collect_full()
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

/// Serialized in-flight reservation for large single allocations while
/// `runtime.memory_limit_mb > 0`, closing the concurrent TOCTOU window where
/// multiple worker threads pass `check_single_allocation` simultaneously before
/// committing to `LIVE_LARGE_BYTES` / `PENDING_ALLOC_BYTES` (V7).
static LARGE_RESERVE: Mutex<(usize, i64)> = Mutex::new((0, 0));

/// Minimum allocation size (64 KiB) that participates in serialized in-flight
/// reservation under an active `runtime.memory_limit_mb` cap.
const LARGE_RESERVE_THRESHOLD: usize = 64 * 1024;

#[inline]
fn release_large_reserve(bytes: usize) {
    if bytes >= LARGE_RESERVE_THRESHOLD && crate::budget::active_mem_cap_mb() > 0 {
        let mut g = LARGE_RESERVE.lock().unwrap_or_else(|e| e.into_inner());
        g.0 = g.0.saturating_sub(bytes);
    }
}

/// Record a newly allocated large heap object (`len >= LARGE_ALLOC_THRESHOLD`).
#[inline]
pub fn note_large_alloc(bytes: usize) {
    LIVE_LARGE_BYTES.fetch_add(bytes, Ordering::Relaxed);
    release_large_reserve(bytes);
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
        Value::Int(_) | Value::Float(_) | Value::Bool(_) | Value::Ptr(_) | Value::Null => 0,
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
    let mut seen = FxHashSet::default();
    for s in &SHARDS {
        let mut shard = s.inner.lock().unwrap_or_else(|e| e.into_inner());
        shard
            .tenured
            .retain(|e| e.weak.strong_count() > 0 && seen.insert(e.weak.id()));
        shard
            .nursery
            .retain(|e| e.weak.strong_count() > 0 && seen.insert(e.weak.id()));
        for e in shard.tenured.iter().chain(shard.nursery.iter()) {
            total = total.saturating_add(e.weak.approx_bytes());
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

/// Atomically check and reserve `bytes` against `cap_bytes` for
/// `budget::check_single_allocation`, preventing concurrent spawn-storm tasks
/// from racing past `runtime.memory_limit_mb` before their allocations commit
/// to `LIVE_LARGE_BYTES` or tracked containers (V7).
pub fn try_reserve_single_alloc(bytes: usize, cap_bytes: usize) -> bool {
    if bytes > cap_bytes {
        return false;
    }
    if bytes < LARGE_RESERVE_THRESHOLD {
        return live_memory_for_alloc(bytes, cap_bytes).saturating_add(bytes) <= cap_bytes;
    }
    let mut g = LARGE_RESERVE.lock().unwrap_or_else(|e| e.into_inner());
    let now = crate::sched::now_ms();
    if now.saturating_sub(g.1) >= MEM_RESCAN_INTERVAL_MS {
        g.0 = 0;
    }
    let live = live_memory_for_alloc(bytes.saturating_add(g.0), cap_bytes);
    if live.saturating_add(g.0).saturating_add(bytes) > cap_bytes {
        return false;
    }
    g.0 = g.0.saturating_add(bytes);
    g.1 = now;
    true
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

/// `ALLOCS` level at which the next automatic minor collection fires (`GC-02`).
/// Scaled to surviving nursery size (clamped to `1024..=16_384`), keeping young
/// cycle pauses `< 1–2 ms` even when `200K+` objects live in Gen-1 `tenured`.
///
/// **Ordering (`GC-04`).** The trigger counters (`ALLOCS`, `MINOR_NEXT_GC`,
/// `MT_MINOR_NEXT`, `TENURED_NEXT_GC`, `PROMOTED_SINCE_FULL`) are updated with
/// `AcqRel`/`Release` and read with `Acquire`, so a worker that observes a
/// threshold also observes the allocation/registry work published before it.
/// The trigger *decision* itself is single-owner: `maybe_collect` runs on the
/// mutator thread and either takes `COLLECT_LOCK` (quiescent path) or hands
/// off to `sched::try_stw_collect` (one winner per STW barrier), and all
/// threshold stores happen under `COLLECT_LOCK`. Concurrent increments are
/// never lost by a reset because the MT path subtracts only the count it
/// observed (`fetch_update`). A racing worker can at worst observe a stale
/// threshold and trigger a redundant collection or skip one cycle — pacing is
/// approximate by design and correctness rests on the `Arc` strong-count root
/// arithmetic, never on collection timing.
static MINOR_NEXT_GC: AtomicUsize = AtomicUsize::new(1024);

/// High-water nursery live-cell watermark for triggering a bounded cooperative
/// STW minor collection while multiple worker threads are busy (`SRV-GC1` + `GC-02`).
static MT_MINOR_NEXT: AtomicUsize = AtomicUsize::new(8_192);

/// Adaptive watermark for Gen-1 `tenured` cells before escalating to a full
/// Gen-0+Gen-1 collection (`GC-02` + `P5-3`).
static TENURED_NEXT_GC: AtomicUsize = AtomicUsize::new(32_768);

/// Tenured survival backoff multiplier in tenths (`20` = `2.0x` up to `40` = `4.0x`, `P5-3`).
static TENURED_PACING_X10: AtomicUsize = AtomicUsize::new(20);

/// Count of cells promoted from `nursery` to `tenured` since the last full GC.
static PROMOTED_SINCE_FULL: AtomicUsize = AtomicUsize::new(0);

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
    let allocs = ALLOCS.load(Ordering::Acquire);
    let thresh = gc_threshold();
    let due = if thresh > 0 {
        allocs >= thresh || allocs >= MINOR_NEXT_GC.load(Ordering::Acquire)
    } else {
        allocs >= MINOR_NEXT_GC.load(Ordering::Acquire)
    };
    if due && auto_enabled() {
        if crate::sched::gc_quiescent() {
            collect_minor_or_escalate();
        } else {
            // MEM-1 + SRV-GC1 + GC-02: flush this worker's batch into its own
            // cache-padded shard, prune dead acyclic weak handles, and reset
            // `ALLOCS` so acyclic MT traffic never re-enters on every statement.
            // Only if live (potentially cyclic) nursery or tenured cells cross
            // their watermarks do we trigger a cooperative STW generational sweep.
            // `GC-04`: subtract only the count this worker observed so concurrent
            // `fetch_add`s from other workers are preserved for the next window.
            flush_local_registry();
            if allocs > 0 {
                let _ = ALLOCS.try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                    Some(cur.saturating_sub(allocs))
                });
            }
            if let Some((live_nursery, live_tenured)) = maybe_prune_dead_entries_gen() {
                if live_nursery >= MT_MINOR_NEXT.load(Ordering::Acquire) {
                    let _ = crate::sched::try_stw_collect(collect_minor_or_escalate);
                } else if live_tenured >= TENURED_NEXT_GC.load(Ordering::Acquire)
                    && PROMOTED_SINCE_FULL.load(Ordering::Acquire) >= 4096
                {
                    let _ = crate::sched::try_stw_collect(collect_full);
                }
            }
        }
    }
}

/// Serializes multithreaded GC cycle tests so a sibling STW collection (or
/// `option_and_result_gc_cycles_and_shared_roots_are_sound`) does not sweep
/// cycles before a test asserts pre-collection liveness.
#[cfg(test)]
pub(crate) static GC_TEST_SERIAL: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::GC_TEST_SERIAL;
    use super::*;
    use crate::value::collections::seq::VecData;

    #[test]
    fn multithreaded_batched_cycles_are_collected_after_worker_flush() {
        let _serial = GC_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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
        let _serial = GC_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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

    #[test]
    fn gc01_acyclic_containers_skip_registry_until_promoted() {
        let _serial = GC_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        use crate::value::collections::seq::{make_list_ref, make_map_ref, make_set_ref, SetData};
        use crate::value::MapKey;

        // 1. Scalar-only list, map, and set start untracked (`gc_tracked == false`).
        let l = make_list_ref(vec![Value::Int(1), Value::Str("hello".into())]);
        assert!(!crate::value::lock_ref(&l).gc_tracked);
        let m = make_map_ref(vec![(MapKey::Str("k".into()), Value::Int(42))]);
        assert!(!crate::value::lock_ref(&m).gc_tracked);
        let s = make_set_ref(SetData::from_items_untracked(vec![
            Value::Int(1),
            Value::Str("a".into()),
        ]));
        assert!(!crate::value::lock_ref(&s).gc_tracked);

        // 2. Guaranteed-acyclic leaf types (`Bytes`, `Vector`, `Matrix`) skip registry
        // when `runtime.memory_limit_mb == 0` and reclaim immediately via Arc drop.
        let b = crate::value::new_acyclic_ref(vec![1u8, 2, 3, 4]);
        let bw = Arc::downgrade(&b);
        assert_eq!(bw.strong_count(), 1);
        drop(b);
        assert_eq!(bw.strong_count(), 0);

        // 3. Promoting a previously scalar-only list into a cycle makes it collectible.
        let a = make_list_ref(vec![Value::Int(7)]);
        let b = make_list_ref(vec![Value::Int(8)]);
        assert!(!crate::value::lock_ref(&a).gc_tracked);
        assert!(!crate::value::lock_ref(&b).gc_tracked);
        let wa = Arc::downgrade(&a);
        let wb = Arc::downgrade(&b);
        {
            let vb = Value::List(b.clone());
            let mut ga = crate::value::lock_ref(&a);
            if ga.needs_track_for(&vb) {
                drop(ga);
                track(a.clone());
                ga = crate::value::lock_ref(&a);
            }
            ga.push_item(vb);
        }
        {
            let va = Value::List(a.clone());
            let mut gb = crate::value::lock_ref(&b);
            if gb.needs_track_for(&va) {
                drop(gb);
                track(b.clone());
                gb = crate::value::lock_ref(&b);
            }
            gb.push_item(va);
        }
        drop(a);
        drop(b);
        assert!(wa.strong_count() > 0 && wb.strong_count() > 0);
        let _ = collect_full();
        assert_eq!(wa.strong_count(), 0);
        assert_eq!(wb.strong_count(), 0);
    }

    #[test]
    fn gc02_minor_preserves_tenured_to_nursery_and_reclaims_young_cycles() {
        let _serial = GC_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // Build a tenured cell by surviving `PROMOTE_AGE` minor collections.
        let tenured = crate::value::new_ref(VecData::from_items(Vec::new()));
        let _ = collect_minor();
        let _ = collect_minor();

        // Attach a freshly allocated nursery cell onto the tenured container.
        let young_kept = crate::value::new_ref(VecData::from_items(Vec::new()));
        let young_kept_w = Arc::downgrade(&young_kept);
        crate::value::lock_ref(&tenured).push_item(Value::List(young_kept.clone()));
        drop(young_kept);

        // Also allocate young closed cycles that should be swept by minor GC.
        let mut dead_weaks = Vec::new();
        for _ in 0..128 {
            let x = crate::value::new_ref(VecData::from_items(Vec::new()));
            let y = crate::value::new_ref(VecData::from_items(Vec::new()));
            crate::value::lock_ref(&x).push_item(Value::List(y.clone()));
            crate::value::lock_ref(&y).push_item(Value::List(x.clone()));
            dead_weaks.push(Arc::downgrade(&x));
            dead_weaks.push(Arc::downgrade(&y));
        }

        // Minor collection MUST reclaim young cycles AND preserve `young_kept`
        // referenced from `tenured` (conservative external-root invariant).
        let _ = collect_minor();
        assert!(
            dead_weaks.iter().all(|w| w.strong_count() == 0),
            "minor GC must reclaim closed nursery cycles"
        );
        assert_eq!(
            young_kept_w.strong_count(),
            1,
            "minor GC must NEVER prematurely free a nursery cell held by a tenured cell"
        );

        // Now turn `tenured <-> young_kept` into a dead cross-generation cycle and
        // verify `collect_full()` reclaims both cleanly.
        let tenured_w = Arc::downgrade(&tenured);
        if let Some(Value::List(yk)) = crate::value::lock_ref(&tenured).first() {
            crate::value::lock_ref(&yk).push_item(Value::List(tenured.clone()));
        }
        drop(tenured);
        assert!(tenured_w.strong_count() > 0 && young_kept_w.strong_count() > 0);
        let _ = collect_full();
        assert_eq!(
            tenured_w.strong_count(),
            0,
            "full GC must reclaim dead cross-generation tenured cell"
        );
        assert_eq!(
            young_kept_w.strong_count(),
            0,
            "full GC must reclaim dead cross-generation nursery cell"
        );
    }

    /// Phase 2 (`p2_5`) heavy Docker/release stress harness:
    /// Retains a `200K` tenured cache while 16 worker threads continuously churn
    /// `50K` 2-node cyclic pairs each (`1.6M` cyclic cells total). Verifies:
    /// - minor GC pauses stay bounded (<= 2.5 ms in `--release`),
    /// - zero premature reclamation of any tenured or Tenured->Nursery object,
    /// - full reclamation (`live_after == 0`) once roots drop.
    #[test]
    #[ignore]
    fn gc02_docker_16t_50k_plus_200k_tenured_stress() {
        crate::value::mark_multithreaded();
        // 1. Build 200K retained cache objects and promote them to Gen-1 tenured.
        let mut tenured_cache: Vec<crate::value::Ref<VecData>> = Vec::with_capacity(200_000);
        for i in 0..200_000usize {
            tenured_cache.push(crate::value::new_ref(VecData::from_items(vec![
                Value::Int(i as i64),
            ])));
        }
        let _ = collect_minor();
        let _ = collect_minor();
        let _ = collect_full();
        let st_pre = stats();
        assert!(
            st_pre.tenured_cells >= 200_000,
            "expected >= 200K tenured cells, got {}",
            st_pre.tenured_cells
        );

        // Attach 1,000 fresh nursery cells onto tenured cache slots to verify
        // Tenured->Nursery conservative root preservation under heavy MT churn.
        let mut young_pinned_weaks = Vec::with_capacity(1_000);
        for i in 0..1_000usize {
            let y =
                crate::value::new_ref(VecData::from_items(vec![Value::Int(999_000 + i as i64)]));
            young_pinned_weaks.push(Arc::downgrade(&y));
            crate::value::lock_ref(&tenured_cache[i * 100]).push_item(Value::List(y));
        }

        reset_pause_stats();
        let t0 = std::time::Instant::now();
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let mut handles = Vec::with_capacity(16);
        for tid in 0..16usize {
            let b = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let _active = crate::sched::enter_active();
                let mut sampled = Vec::with_capacity(200);
                b.wait();
                for i in 0..50_000usize {
                    let a = crate::value::new_ref(VecData::from_items(vec![Value::Int(
                        (tid * 100_000 + i) as i64,
                    )]));
                    let c =
                        crate::value::new_ref(VecData::from_items(vec![Value::List(a.clone())]));
                    crate::value::lock_ref(&a).push_item(Value::List(c.clone()));
                    if (i % 250) == 0 {
                        sampled.push(Arc::downgrade(&a));
                    }
                    if (i & 63) == 0 {
                        maybe_collect();
                    }
                }
                sampled
            }));
        }
        let mut sampled_weaks = Vec::new();
        for h in handles {
            sampled_weaks.extend(h.join().expect("worker must not panic"));
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let st_mid = stats();
        let live_mid = live_cells();

        // Verify ALL 200K tenured cache entries and ALL 1K Tenured->Nursery cells survived!
        for (i, cell) in tenured_cache.iter().enumerate() {
            let g = crate::value::lock_ref(cell);
            assert!(matches!(
                g.first(),
                Some(Value::Int(v)) if v == i as i64
            ));
        }
        assert!(
            young_pinned_weaks.iter().all(|w| w.strong_count() == 1),
            "every Tenured->Nursery pinned cell must survive 16T minor churn"
        );

        // Drop all 200K cache roots and run full collection -> live_after == 0.
        drop(tenured_cache);
        let t_full = std::time::Instant::now();
        let swept_final = collect_full();
        let full_ms = t_full.elapsed().as_secs_f64() * 1000.0;
        let live_after = live_cells();
        assert!(
            sampled_weaks.iter().all(|w| w.strong_count() == 0),
            "all 16T sampled cyclic cells must be reclaimed"
        );
        assert_eq!(live_after, 0, "live_after must be 0 once all roots drop");

        println!(
            "GC2_STRESS_RESULT: elapsed_ms={:.2} minor_cnt={} full_cnt={} max_minor_ms={:.3} last_minor_ms={:.3} final_full_ms={:.3} live_mid={} swept_final={} live_after={}",
            elapsed_ms,
            st_mid.minor_collections,
            st_mid.full_collections,
            st_mid.max_minor_us as f64 / 1000.0,
            st_mid.last_minor_us as f64 / 1000.0,
            full_ms,
            live_mid,
            swept_final,
            live_after
        );
        assert!(
            st_mid.minor_collections >= 10,
            "expected active minor GCs during 16T x 50K churn, got {}",
            st_mid.minor_collections
        );
        assert_eq!(
            st_mid.full_collections, 0,
            "steady-state young-cycle churn with 200K tenured cache must trigger 0 full GCs"
        );
        if !cfg!(debug_assertions) {
            assert!(
                st_mid.max_minor_us <= 2_500,
                "minor GC max pause {:.3} ms exceeded 2.5 ms target",
                st_mid.max_minor_us as f64 / 1000.0
            );
        }
    }

    #[test]
    fn p5_1_entry_size_is_24_bytes_and_traces_all_types() {
        let _serial = GC_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            std::mem::size_of::<Entry>() <= 24,
            "gc::Entry grew to {} bytes (must be <= 24)",
            std::mem::size_of::<Entry>()
        );
        assert!(
            std::mem::size_of::<SnapEntry>() <= 16,
            "gc::SnapEntry grew to {} bytes (must be <= 16)",
            std::mem::size_of::<SnapEntry>()
        );

        use crate::value::collections::seq::make_map_ref;
        use crate::value::MapKey;
        let _ = collect_full();
        let l = crate::value::new_ref(VecData::from_items(Vec::new()));
        let m = track(make_map_ref(Vec::new()));
        let rb = crate::value::new_ref(RefBoxData { value: Value::Null });
        let wl = Arc::downgrade(&l);
        let wm = Arc::downgrade(&m);
        let wrb = Arc::downgrade(&rb);

        crate::value::lock_ref(&l).push_item(Value::Map(m.clone()));
        crate::value::lock_ref(&m).set_key(MapKey::Str("box".into()), Value::RefBox(rb.clone()));
        crate::value::lock_ref(&rb).value = Value::some(Value::List(l.clone()));
        drop(l);
        drop(m);
        drop(rb);
        assert!(wl.strong_count() > 0 && wm.strong_count() > 0 && wrb.strong_count() > 0);
        let freed = collect_full();
        assert!(freed >= 3, "expected >= 3 freed cells, got {freed}");
        assert_eq!(wl.strong_count(), 0);
        assert_eq!(wm.strong_count(), 0);
        assert_eq!(wrb.strong_count(), 0);
    }

    #[test]
    fn p5_3_adaptive_tenured_pacing_backs_off_and_tightens() {
        let _serial = GC_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // Unit verification of exact survival-ratio pacing thresholds (`2.0x -> 3.0x -> 4.0x`,
        // tightening immediately to `2.0x` on freed cycles or <95% tenured survival).
        assert_eq!(next_tenured_pacing_x10(20, 2000, 1950, 0), 30);
        assert_eq!(next_tenured_pacing_x10(30, 2000, 1950, 0), 40);
        assert_eq!(next_tenured_pacing_x10(40, 2000, 1950, 0), 40);
        assert_eq!(next_tenured_pacing_x10(40, 2000, 1899, 0), 20);
        assert_eq!(next_tenured_pacing_x10(40, 2000, 2000, 1), 20);

        let _ = collect_full();
        TENURED_PACING_X10.store(20, Ordering::Relaxed);
        assert_eq!(stats().tenured_pacing_x10, 20);

        let mut kept = Vec::with_capacity(1_100);
        for i in 0..1_100usize {
            kept.push(crate::value::new_ref(VecData::from_items(vec![
                Value::Int(i as i64),
            ])));
        }
        let _ = collect_minor();
        let _ = collect_minor();
        // Run high-survival full GCs until pacing climbs to 40 (4.0x); allow several
        // passes in case sibling unit-test threads free unrelated cells concurrently.
        for _ in 0..16 {
            let _ = collect_full();
            if stats().tenured_pacing_x10 == 40 {
                break;
            }
        }
        let s_hi = stats();
        assert!(s_hi.tenured_cells >= 1_100);
        assert_eq!(s_hi.tenured_pacing_x10, 40);

        // Now build a tenured cycle and collect it -> pacing must reset immediately to 20.
        let a = crate::value::new_ref(VecData::from_items(Vec::new()));
        let b = crate::value::new_ref(VecData::from_items(Vec::new()));
        crate::value::lock_ref(&a).push_item(Value::List(b.clone()));
        crate::value::lock_ref(&b).push_item(Value::List(a.clone()));
        let wa = Arc::downgrade(&a);
        let wb = Arc::downgrade(&b);
        let _ = collect_minor();
        let _ = collect_minor();
        drop(a);
        drop(b);
        let freed = collect_full();
        assert!(freed >= 2 && wa.strong_count() == 0 && wb.strong_count() == 0);
        assert_eq!(stats().tenured_pacing_x10, 20);
        drop(kept);
        let _ = collect_full();
    }

    #[test]
    fn yamgc3_card_write_barrier_tracks_512b_cards_and_clears_on_minor() {
        let _serial = GC_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        reset_pause_stats();
        let parent = crate::value::new_ref(VecData::from_items(Vec::new()));
        let child = crate::value::new_ref(VecData::from_items(Vec::new()));
        let child_val = Value::List(child);
        // Scalar mutations must not dirty cards.
        crate::value::lock_ref(&parent).push_item(Value::Int(42));
        let base_marks = stats().total_card_marks;
        // Container mutation dirties its 512-byte card.
        crate::value::lock_ref(&parent).push_item(child_val.clone());
        crate::value::lock_ref(&parent).set_item(1, child_val);
        let after = stats();
        assert!(
            after.total_card_marks > base_marks,
            "expected card mark increment"
        );
        let _ = collect_minor();
        assert_eq!(DIRTY_CARD_COUNT.load(Ordering::Relaxed), 0);
        drop(parent);
        let _ = collect_full();
    }

    #[test]
    fn yamgc3_split_full_collection_micro_stw_satb_and_incremental_sweep() {
        let _serial = GC_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        reset_pause_stats();
        let mut nodes = Vec::new();
        for _ in 0..300 {
            let a = crate::value::new_ref(VecData::from_items(Vec::new()));
            let b = crate::value::new_ref(VecData::from_items(Vec::new()));
            crate::value::lock_ref(&a).push_item(Value::List(b.clone()));
            crate::value::lock_ref(&b).push_item(Value::List(a.clone()));
            nodes.push((a, b));
        }
        nodes.clear();
        let freed = collect_full();
        let st = stats();
        assert!(
            freed >= 600,
            "expected >= 600 cyclic cells swept, got {freed}"
        );
        assert!(
            st.concurrent_marks >= 1,
            "expected concurrent mark counter >= 1"
        );
        assert!(
            st.incremental_sweeps >= 2,
            "expected incremental paced sweep batches >= 2"
        );
        assert!(
            st.last_stw_us < 50_000,
            "unexpected micro-STW latency: {}us",
            st.last_stw_us
        );
    }

    #[test]
    fn yamgc3_iobuf_and_arena_slice_zero_gc_cells() {
        let _serial = GC_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        flush_local_registry();
        let (local_entries_before, local_allocs_before) = LOCAL_REGISTRY.with(|local| {
            let b = local.borrow();
            (b.entries.len(), b.allocs)
        });
        let mut bufs = Vec::new();
        let mut ptr_ids = FxHashSet::default();
        for _ in 0..16 {
            let ib = std::sync::Arc::new(crate::value::IoBufData::with_capacity(8192).unwrap());
            let sl = std::sync::Arc::new(crate::value::ArenaSliceData {
                buf: ib.clone(),
                offset: 0,
                len: 4096,
            });
            ptr_ids.insert(Arc::as_ptr(&ib) as *const () as usize);
            ptr_ids.insert(Arc::as_ptr(&sl) as *const () as usize);
            let v_ib = Value::IoBuf(ib);
            let v_sl = Value::ArenaSlice(sl);
            assert!(is_scalar_ref_free(&v_ib));
            assert!(is_scalar_ref_free(&v_sl));
            for_each_cell_id(&v_ib, &mut |_| panic!("IoBuf must trace 0 YamGC cells"));
            for_each_cell_id(&v_sl, &mut |_| {
                panic!("ArenaSlice must trace 0 YamGC cells")
            });
            bufs.push((v_ib, v_sl));
        }
        // Assert on this thread's TLS registry (no cross-thread race) AND check
        // that none of the off-heap pointers exist in any global shard.
        let (local_entries_after, local_allocs_after) = LOCAL_REGISTRY.with(|local| {
            let b = local.borrow();
            (b.entries.len(), b.allocs)
        });
        assert_eq!(
            (local_entries_after, local_allocs_after),
            (local_entries_before, local_allocs_before),
            "IoBuf/ArenaSlice must allocate 0 YamGC cells"
        );
        for s in &SHARDS {
            let shard = s.inner.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                !shard
                    .nursery
                    .iter()
                    .chain(shard.tenured.iter())
                    .any(|e| ptr_ids.contains(&e.weak.id())),
                "IoBuf/ArenaSlice pointer leaked into YamGC shard registry"
            );
        }
        drop(bufs);
    }

    fn gc_child(n: i64) -> Value {
        Value::List(crate::value::new_ref(VecData::from_items(vec![
            Value::Int(n),
        ])))
    }

    fn gc_list_id(v: &Value) -> usize {
        match v {
            Value::List(a) => Arc::as_ptr(a) as *const () as usize,
            other => panic!("expected a list child cell, got {:?}", other),
        }
    }

    /// GC-02: overwriting every slot of a large list must record every
    /// displaced child cell id — the SATB barrier never truncates its buffer.
    #[test]
    fn gc02_satb_barrier_records_all_overwritten_child_cells() {
        let _serial = GC_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let children: Vec<Value> = (0..32).map(gc_child).collect();
        let expected: Vec<usize> = children.iter().map(gc_list_id).collect();
        let parent = crate::value::new_ref(VecData::from_items(children.clone()));
        test_arm_satb();
        {
            let mut guard = crate::value::lock_ref(&parent);
            for i in 0..32 {
                guard.set_item(i, Value::Int(0));
            }
        }
        let recorded = test_drain_satb();
        for id in &expected {
            assert!(
                recorded.contains(id),
                "GC-02: displaced child cell id {id:#x} was truncated from the SATB buffer"
            );
        }
        let recorded_matches = recorded.iter().filter(|id| expected.contains(id)).count();
        assert_eq!(
            recorded_matches,
            expected.len(),
            "GC-02: every one of the 32 overwritten children must be recorded exactly once"
        );
        let _ = collect_minor();
        drop(parent);
        drop(children);
        let _ = collect_full();
    }

    /// GC-03: every container kind routes child-slot mutations through the
    /// central `*_child_barrier` helpers, records displaced tracked children
    /// while SATB is armed, and stays sound across a forced minor collection.
    #[test]
    fn gc03_mutating_every_container_kind_under_forced_minor_gc() {
        use crate::value::collections::{call_method, construct};

        let _serial = GC_TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let _ = collect_minor();

        let c0 = gc_child(0);
        let c1 = gc_child(1);
        let c2 = gc_child(2);
        let id0 = gc_list_id(&c0);
        let id1 = gc_list_id(&c1);

        let check_barrier =
            |kind: &str, container: &Value, op: &str, args: Vec<Value>, displaced_id: usize| {
                test_arm_satb();
                let res = call_method(container, op, args);
                let recorded = test_drain_satb();
                assert!(res.is_ok(), "GC-03: {kind}.{op} failed: {:?}", res.err());
                assert!(
                    recorded.contains(&displaced_id),
                    "GC-03: {kind}.{op} did not record the displaced child cell id"
                );
            };

        // Containers whose child slots are replaced/removed through the central helpers.
        let list = construct("list", vec![c0.clone(), c1.clone()]).unwrap();
        check_barrier("list", &list, "set", vec![Value::Int(0), c2.clone()], id0);

        let vec_dyn = construct("vec", vec![c0.clone(), c1.clone()]).unwrap();
        check_barrier("vec", &vec_dyn, "pop", vec![], id1);

        let map = construct("map", vec![]).unwrap();
        call_method(&map, "set", vec![Value::Str("k".into()), c0.clone()]).unwrap();
        check_barrier(
            "map",
            &map,
            "set",
            vec![Value::Str("k".into()), c2.clone()],
            id0,
        );
        call_method(&map, "set", vec![Value::Str("k".into()), c1.clone()]).unwrap();
        check_barrier("map", &map, "remove", vec![Value::Str("k".into())], id1);

        let set = construct("set", vec![c0.clone(), c1.clone()]).unwrap();
        check_barrier("set", &set, "remove", vec![c0.clone()], id0);

        let stack = construct("stack", vec![c0.clone(), c1.clone()]).unwrap();
        check_barrier("stack", &stack, "pop", vec![], id1);

        let queue = construct("queue", vec![c0.clone(), c1.clone()]).unwrap();
        check_barrier("queue", &queue, "pop", vec![], id0);

        let deque = construct("deque", vec![c0.clone(), c1.clone()]).unwrap();
        check_barrier("deque", &deque, "pop_front", vec![], id0);

        for kind in ["linked_list", "singly_linked_list", "doubly_linked_list"] {
            let l = construct(kind, vec![c0.clone(), c1.clone()]).unwrap();
            check_barrier(kind, &l, "pop_front", vec![], id0);
        }

        // Heap/priority_queue order values by number/string, so they cannot
        // hold tracked container children; mutate them with scalars.
        let heap = construct("heap", vec![Value::Str("min".into())]).unwrap();
        call_method(&heap, "push", vec![Value::Int(5)]).unwrap();
        call_method(&heap, "push", vec![Value::Int(2)]).unwrap();
        assert!(matches!(
            call_method(&heap, "pop", vec![]).unwrap(),
            Value::Int(2)
        ));

        let pq = construct("priority_queue", vec![Value::Str("min".into())]).unwrap();
        call_method(&pq, "push", vec![Value::Int(5), Value::Float(1.0)]).unwrap();
        call_method(&pq, "push", vec![Value::Int(2), Value::Float(2.0)]).unwrap();
        assert!(matches!(
            call_method(&pq, "pop", vec![]).unwrap(),
            Value::Int(5)
        ));

        let graph = construct("graph", vec![Value::Str("directed".into())]).unwrap();
        call_method(&graph, "add_node", vec![c0.clone()]).unwrap();
        check_barrier("graph", &graph, "remove_node", vec![c0.clone()], id0);

        let ht = construct("hash_table", vec![]).unwrap();
        call_method(&ht, "set", vec![Value::Str("k".into()), c0.clone()]).unwrap();
        check_barrier(
            "hash_table",
            &ht,
            "remove",
            vec![Value::Str("k".into())],
            id0,
        );

        let ring = construct("ring_buffer", vec![Value::Int(1)]).unwrap();
        call_method(&ring, "push", vec![c0.clone()]).unwrap();
        check_barrier("ring_buffer", &ring, "push", vec![c2.clone()], id0);

        let bag = construct("bag", vec![]).unwrap();
        call_method(&bag, "add", vec![c0.clone()]).unwrap();
        check_barrier("bag", &bag, "remove", vec![c0.clone()], id0);

        let r = construct("ref", vec![c0.clone()]).unwrap();
        check_barrier("ref", &r, "set", vec![c2.clone()], id0);

        let wm = construct("weak_map", vec![]).unwrap();
        call_method(&wm, "set", vec![c0.clone(), c1.clone()]).unwrap();
        check_barrier("weak_map", &wm, "set", vec![c0.clone(), c2.clone()], id1);

        let fa = construct("fixed_array", vec![Value::Int(2), c0.clone()]).unwrap();
        check_barrier(
            "fixed_array",
            &fa,
            "set",
            vec![Value::Int(0), c2.clone()],
            id0,
        );

        // Remaining container kinds with no replaceable tracked child slot
        // (trees compare scalars; tuple/trie/matrix/vector/bytes are immutable
        // or leaf): mutate them under the same forced minor collection.
        let bst = construct("bst", vec![]).unwrap();
        call_method(&bst, "insert", vec![Value::Int(2)]).unwrap();
        call_method(&bst, "insert", vec![Value::Int(1)]).unwrap();
        call_method(&bst, "remove", vec![Value::Int(1)]).unwrap();
        let tree = construct("binary_tree", vec![]).unwrap();
        call_method(&tree, "insert", vec![Value::Int(1)]).unwrap();
        call_method(&tree, "insert", vec![Value::Int(2)]).unwrap();
        let tuple = construct("tuple", vec![c0.clone(), c1.clone()]).unwrap();
        assert!(matches!(
            call_method(&tuple, "len", vec![]).unwrap(),
            Value::Int(2)
        ));

        // Forced minor GC + full GC must leave every container readable.
        let _ = collect_minor();
        assert!(matches!(
            call_method(&list, "len", vec![]).unwrap(),
            Value::Int(2)
        ));
        assert!(matches!(
            call_method(&set, "len", vec![]).unwrap(),
            Value::Int(1)
        ));
        let fa0 = call_method(&fa, "get", vec![Value::Int(0)]).unwrap();
        assert!(crate::value::values_equal(&fa0, &c2));
        let _ = collect_full();
        drop((
            list, vec_dyn, map, set, stack, queue, deque, heap, pq, graph, ht, ring, bag, r, wm,
            fa, bst, tree, tuple, c0, c1, c2,
        ));
        let _ = collect_full();
    }
}
