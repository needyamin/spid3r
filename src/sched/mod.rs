//! The task scheduler. Tasks run on a pool of OS threads (default size:
//! available parallelism) over one shared ready queue. There is no global
//! interpreter lock: two CPU-bound tasks run on two OS threads at once.
//!
//! Concurrency contract:
//! - `recv` on a channel with no future sender blocks the calling task
//!   forever (it parks on a condvar, so it does not spin). While tasks are
//!   parked the pool grows on demand, so blocked tasks never starve queued
//!   work. The pool is capped by `SPID3R_MAX_WORKERS` (default 256); a stall
//!   at that ceiling is reported on stderr by a watchdog instead of hanging
//!   silently (see `watchdog_loop`).
//! - **deadlock detection**: a wait that only another task can end
//!   (`recv`/`mutex.lock`/`join`) registers as an *untimed park*. When no task
//!   is running, queued, or able to run and a thread is parked that way, the
//!   watchdog aborts with a diagnostic instead of hanging forever
//!   (`SPID3R_DEADLOCK_ABORT=0` downgrades to a warning). Socket waits and
//!   `sleep_ms` are timed parks and never trigger it.
//! - a `mutex` is **not reentrant**: a task locking one it already holds gets
//!   a catchable `mutex: deadlock` error rather than parking forever.
//! - the ready queue is **bounded** (`SPID3R_QUEUE_CAP`, default 65536 jobs).
//!   `spawn` applies backpressure: it grows the pool first and then parks the
//!   producer until a worker takes a job, so a spawn storm cannot exhaust
//!   memory.
//! - `await` on a task joins it. Idle workers above the base pool retire
//!   after `RETIRE_AFTER`.
//! - program exit waits up to `DEFAULT_DRAIN_MS` (`SPID3R_TASK_DRAIN_MS`) for
//!   tasks that `main` left running, so their output is not lost to process
//!   teardown; tasks still running after the deadline are reported and the
//!   process exits anyway.
//! - [`Scheduler::shutdown`] stops and joins the worker threads. The CLI calls
//!   it once, after the last program, so process teardown is deterministic;
//!   the singleton restarts if something spawns afterwards (REPL/embed).
//! - a task that fails while holding a mutex releases it when its scope ends
//!   (locks are scope-based, like `finally`).
//!
//! GC safety: [`active_threads`] counts threads that are *executing* Spid3r
//! code, excluding those parked in a known blocking wait (`recv`, `join`,
//! `mutex.lock`, `sleep_ms`). The collector runs only when the caller is the
//! only active thread, which is the real precondition for a race-free
//! mark-sweep (see `gc::maybe_collect`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
#[cfg(not(target_arch = "wasm32"))]
use std::thread;
#[cfg(not(target_arch = "wasm32"))]
use std::thread::JoinHandle;

use crate::value::Value;

/// What a spawned job produces: the task's result plus, when the task failed
/// by throwing a user value, the original thrown value — the joining engine
/// rethrows it structurally so `catch` rebinds the value itself, not its
/// display string (audit A-9).
pub struct TaskOutcome {
    pub result: Result<Value, String>,
    pub thrown: Option<Value>,
}

// ------------------------------------------------------- active-thread accounting

/// Threads currently executing Spid3r code, i.e. not parked in a blocking wait
/// this module knows about. Used by the GC gate: a mark-sweep is race-free
/// exactly when no other thread can be mutating values, which is the case when
/// the caller is the only *active* thread — parked threads hold their values on
/// their own stacks (external references), so those values stay roots.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Cooperative STW cycle-GC coordination (`SRV-GC1`): when cyclic garbage
/// crosses the multi-threaded high-water threshold while `ACTIVE > 1`, one
/// thread sets `GC_STOP_REQUESTED`, waits briefly for other active Spid3r
/// threads to reach their next safepoint (or blocking wait), runs `gc::collect`,
/// and wakes all parked threads. Fast path is 1 relaxed atomic load (`false`).
#[cfg(not(target_arch = "wasm32"))]
static GC_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(not(target_arch = "wasm32"))]
fn gc_barrier() -> &'static (Mutex<bool>, Condvar) {
    static BARRIER: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();
    BARRIER.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

#[cfg(not(target_arch = "wasm32"))]
#[inline]
fn notify_gc_barrier() {
    let (mu, cv) = gc_barrier();
    let _g = mu.lock().unwrap_or_else(|e| e.into_inner());
    cv.notify_all();
}

#[cfg(not(target_arch = "wasm32"))]
#[cold]
#[inline(never)]
fn wait_gc_resume_cold() {
    let (mu, cv) = gc_barrier();
    let mut g = mu.lock().unwrap_or_else(|e| e.into_inner());
    while GC_STOP_REQUESTED.load(Ordering::SeqCst) {
        g = cv.wait(g).unwrap_or_else(|e| e.into_inner());
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cold]
#[inline(never)]
fn gc_safepoint_park_cold() {
    // Flush thread-local GC registrations before parking so the coordinator
    // sees every live weak handle from this worker.
    crate::value::gc::flush_local_registry();
    let _blocked = enter_blocked();
    notify_gc_barrier();
    wait_gc_resume_cold();
    // Note: `_blocked` drops after `GC_STOP_REQUESTED` becomes `false` (or if
    // another STW immediately began, `BlockedGuard::drop` handles it safely).
}

/// Low-overhead safepoint poll called from VM / Tree / AOT periodic safepoints
/// (`SRV-GC1`). Fast path is a single relaxed atomic load.
#[inline(always)]
pub fn gc_safepoint_poll() {
    #[cfg(not(target_arch = "wasm32"))]
    if GC_STOP_REQUESTED.load(Ordering::Relaxed) {
        gc_safepoint_park_cold();
    }
}

/// Request a bounded cooperative STW barrier so `collect_fn` can run safely
/// while multiple worker threads are busy (`SRV-GC1`). Returns `true` if
/// `collect_fn` ran, `false` if another thread was already collecting or a
/// worker did not reach a safepoint within the bounded wait window (deadlock-free).
pub fn try_stw_collect(collect_fn: impl FnOnce() -> usize) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        if gc_quiescent() {
            let _ = collect_fn();
            true
        } else {
            false
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if GC_STOP_REQUESTED
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            // Another thread won the coordinator race: park cooperatively.
            gc_safepoint_park_cold();
            return false;
        }
        struct StwReleaseGuard;
        impl Drop for StwReleaseGuard {
            fn drop(&mut self) {
                let (mu, cv) = gc_barrier();
                let mut g = mu.lock().unwrap_or_else(|e| e.into_inner());
                *g = false;
                GC_STOP_REQUESTED.store(false, Ordering::SeqCst);
                cv.notify_all();
            }
        }
        let _release = StwReleaseGuard;
        {
            let (mu, _) = gc_barrier();
            let mut g = mu.lock().unwrap_or_else(|e| e.into_inner());
            *g = true;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(25);
        loop {
            if ACTIVE.load(Ordering::SeqCst) <= 1 {
                break;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let wait = (deadline - now).min(std::time::Duration::from_millis(2));
            let (mu, cv) = gc_barrier();
            let g = mu.lock().unwrap_or_else(|e| e.into_inner());
            if ACTIVE.load(Ordering::SeqCst) <= 1 {
                break;
            }
            let _ = cv.wait_timeout(g, wait).unwrap_or_else(|e| e.into_inner());
        }
        let _ = collect_fn();
        true
    }
}

/// Marks the current thread as executing Spid3r code until dropped.
pub struct ActiveGuard(());

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
        #[cfg(not(target_arch = "wasm32"))]
        if GC_STOP_REQUESTED.load(Ordering::SeqCst) {
            notify_gc_barrier();
        }
    }
}

/// Declare that the current thread starts executing Spid3r code.
pub fn enter_active() -> ActiveGuard {
    #[cfg(not(target_arch = "wasm32"))]
    if GC_STOP_REQUESTED.load(Ordering::SeqCst) {
        wait_gc_resume_cold();
    }
    ACTIVE.fetch_add(1, Ordering::SeqCst);
    #[cfg(not(target_arch = "wasm32"))]
    if GC_STOP_REQUESTED.load(Ordering::SeqCst) {
        gc_safepoint_park_cold();
    }
    ActiveGuard(())
}

/// Marks the current thread as parked in a blocking wait until dropped.
pub struct BlockedGuard {
    counted: bool,
}

impl Drop for BlockedGuard {
    fn drop(&mut self) {
        if self.counted {
            #[cfg(not(target_arch = "wasm32"))]
            if GC_STOP_REQUESTED.load(Ordering::SeqCst) {
                wait_gc_resume_cold();
            }
            ACTIVE.fetch_add(1, Ordering::SeqCst);
            #[cfg(not(target_arch = "wasm32"))]
            if GC_STOP_REQUESTED.load(Ordering::SeqCst) {
                gc_safepoint_park_cold();
            }
        }
    }
}

/// Threads parked in a wait that **only another task can end** — `recv`,
/// `mutex.lock`, `join`. Unlike `sleep_ms` or a socket read, nothing external
/// (a timer, the network) will ever wake these: progress requires another
/// Spid3r task to act. The deadlock watchdog (see `watchdog_loop`) reads this
/// counter; a park that is merely slow (sleep, I/O) must not touch it.
static UNTIMED_PARKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// RAII marker for one untimed park; the count is held for the whole wait so
/// the 50 ms wake-ups inside `recv` do not open a sampling gap.
pub struct UntimedPark {
    /// When `Some(pool)`, this park belongs to a worker in that pool and
    /// accounts against `pool.worker_untimed` (so isolated test pools stay
    /// isolated from the shared pool's watchdog while still detecting
    /// worker+main deadlocks like `spawn(ch.recv) + t.join()`, `R4`).
    /// When `None`, this park belongs to a non-worker thread (main/embedder)
    /// and accounts against `UNTIMED_PARKED`.
    #[cfg(not(target_arch = "wasm32"))]
    pool: Option<Arc<SchedInner>>,
    #[cfg(target_arch = "wasm32")]
    counted: bool,
}

impl Drop for UntimedPark {
    fn drop(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            match &self.pool {
                Some(pool) => {
                    pool.worker_untimed.fetch_sub(1, Ordering::SeqCst);
                }
                None => {
                    UNTIMED_PARKED.fetch_sub(1, Ordering::SeqCst);
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            if self.counted {
                UNTIMED_PARKED.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
    /// The scheduler pool owning this worker thread (set by [`worker_loop`]).
    static CURRENT_POOL: std::cell::RefCell<Option<Arc<SchedInner>>> =
        const { std::cell::RefCell::new(None) };
    /// Assigned local work-queue shard (`0..WORK_QUEUE_SHARDS`) for this worker (`GC-03`).
    static CURRENT_WORKER_SLOT: std::cell::Cell<usize> =
        const { std::cell::Cell::new(usize::MAX) };
}

/// Declare that the current thread is about to park in a wait only another
/// task can end. Drop the guard when the wait is over.
///
/// Worker parks are tracked per-pool (`pool.worker_untimed`), while caller/main
/// parks are tracked in `UNTIMED_PARKED`. Keeping worker parks scoped to their
/// own pool preserves isolation between independent pools while letting the
/// watchdog detect deadlocks where every live worker in the pool AND the main
/// caller are simultaneously blocked in untimed waits (`R4`).
pub fn enter_untimed_park() -> UntimedPark {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let pool = CURRENT_POOL.try_with(|c| c.borrow().clone()).ok().flatten();
        match &pool {
            Some(p) => {
                p.worker_untimed.fetch_add(1, Ordering::SeqCst);
            }
            None => {
                UNTIMED_PARKED.fetch_add(1, Ordering::SeqCst);
            }
        }
        UntimedPark { pool }
    }
    #[cfg(target_arch = "wasm32")]
    {
        UNTIMED_PARKED.fetch_add(1, Ordering::SeqCst);
        UntimedPark { counted: true }
    }
}

/// Threads (other than scheduler workers) currently parked in an untimed wait.
pub fn untimed_parked() -> usize {
    UNTIMED_PARKED.load(Ordering::SeqCst)
}

/// Monotonic progress counter bumped whenever an event that can unblock an
/// untimed waiter occurs (`channel.send`/`close`, `mutex.unlock`, or a joined
/// task completing). Used by `watchdog_loop` so armed repeating timers that
/// never wake blocked waiters cannot silence deadlock detection (`V2`).
static WAIT_WAKE_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[inline]
pub(crate) fn note_wait_progress() {
    WAIT_WAKE_EPOCH.fetch_add(1, Ordering::Relaxed);
}

static NEXT_THREAD_OWNER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

thread_local! {
    /// Unique non-task owner identity for this OS thread (always odd, so it can
    /// never collide with an aligned `Arc<TaskState>` pointer whose LSB is 0).
    /// This ensures raw OS worker threads (such as `http_reactor` epoll workers
    /// or host embedder threads that do not install `CURRENT_TASK`) get distinct
    /// mutex owner identities while still catching true same-thread self-deadlocks.
    static THREAD_OWNER_ID: usize =
        (NEXT_THREAD_OWNER.fetch_add(1, Ordering::Relaxed) << 1) | 1;
}

/// Identity of the execution context that is running on this thread: the
/// spawned task's state pointer, or a unique per-OS-thread sentinel when no
/// `sched` task is installed. Used by `MutexData` to detect a task/thread
/// re-locking a mutex it already holds.
pub(crate) fn current_owner_id() -> usize {
    CURRENT_TASK
        .try_with(|c| match c.borrow().as_ref() {
            Some(state) => Arc::as_ptr(state) as usize,
            None => THREAD_OWNER_ID.try_with(|id| *id).unwrap_or(usize::MAX),
        })
        .unwrap_or(usize::MAX)
}

/// Declare that the current thread is about to park in a blocking wait
/// (`recv`/`join`/`mutex.lock`/`sleep`). While parked it cannot mutate values,
/// so it must not hold the collector back. The matching [`BlockedGuard`]
/// re-counts the thread when the wait returns. A no-op on a thread that never
/// entered through an engine entry point (never underflows).
pub fn enter_blocked() -> BlockedGuard {
    // A compare-exchange loop rather than `fetch_update`/`try_update`: the
    // latter was renamed in Rust 1.99 (deprecated old name), and this crate
    // must build without deprecation warnings on both sides of that change.
    let mut current = ACTIVE.load(Ordering::SeqCst);
    loop {
        let Some(next) = current.checked_sub(1) else {
            return BlockedGuard { counted: false };
        };
        match ACTIVE.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => {
                #[cfg(not(target_arch = "wasm32"))]
                if GC_STOP_REQUESTED.load(Ordering::SeqCst) {
                    notify_gc_barrier();
                }
                return BlockedGuard { counted: true };
            }
            Err(observed) => current = observed,
        }
    }
}

/// Number of threads currently executing Spid3r code (see [`ACTIVE`]).
pub fn active_threads() -> usize {
    ACTIVE.load(Ordering::SeqCst)
}

/// Is a mark-sweep safe right now? True when this thread is the only one
/// executing Spid3r code, so no other thread can be allocating, cloning, or
/// moving a tracked value while the collector reads strong counts.
pub fn gc_quiescent() -> bool {
    active_threads() == 1
}

thread_local! {
    /// The cancellation state of the task running on this thread, if any.
    /// The engines poll `current_task_cancelled()` at their cancellation
    /// points; the main task has none (it is not cancellable).
    static CURRENT_TASK: std::cell::RefCell<Option<Arc<TaskState>>> =
        const { std::cell::RefCell::new(None) };
    /// The user-thrown value behind the most recent String error on this
    /// thread. Set at seams that only carry `String` errors (callback hosts,
    /// `task.join()`), consumed by the engine's method-call seam so `catch`
    /// rebinds the original value (audit A-9).
    static LAST_ERROR_THROWN: std::cell::Cell<Option<Value>> =
        const { std::cell::Cell::new(None) };
}

/// Install the cancellation state for the task running on this thread.
pub(crate) fn set_current_task(state: Option<Arc<TaskState>>) {
    let _ = CURRENT_TASK.try_with(|c| *c.borrow_mut() = state);
}

/// Has the task running on this thread been cancelled? False for the main
/// task and for any thread that is not running a spawned task.
pub fn current_task_cancelled() -> bool {
    CURRENT_TASK
        .try_with(|c| {
            c.borrow()
                .as_ref()
                .map(|s| s.cancelled.load(std::sync::atomic::Ordering::SeqCst))
                .unwrap_or(false)
        })
        .unwrap_or(false)
}

/// True when executing inside a worker job launched by `spawn`.
pub fn in_spawned_task() -> bool {
    CURRENT_TASK
        .try_with(|c| c.borrow().is_some())
        .unwrap_or(false)
}

/// Stash the thrown value behind the String error the current operation is
/// about to return (no-op when the error is not a user throw).
pub fn stash_error_thrown(v: Option<Value>) {
    if let Some(v) = v {
        let _ = LAST_ERROR_THROWN.try_with(|c| c.set(Some(v)));
    }
}

/// Take the stashed thrown value, if any, at the engine's error seam.
pub fn take_error_thrown() -> Option<Value> {
    LAST_ERROR_THROWN.try_with(|c| c.take()).ok().flatten()
}

/// Drop any stashed thrown value. Called when method dispatch starts, so a
/// value stashed by an operation whose `String` error was handled elsewhere
/// (and therefore never consumed by an engine seam) cannot attach itself to an
/// unrelated later error on the same thread.
pub fn clear_error_thrown() {
    let _ = LAST_ERROR_THROWN.try_with(|c| c.set(None));
}

fn format_panic_payload(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        format!("task panicked: {}", s)
    } else if let Some(s) = payload.downcast_ref::<String>() {
        format!("task panicked: {}", s)
    } else {
        "task panicked".to_string()
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn current_tid_u64() -> u64 {
    static NEXT_TID: AtomicU64 = AtomicU64::new(1);
    thread_local! {
        static TID: u64 = NEXT_TID.fetch_add(1, Ordering::Relaxed);
    }
    TID.with(|t| *t)
}

#[cfg(target_arch = "wasm32")]
fn current_tid_u64() -> u64 {
    1
}

const SPSC_RING_MAX_CAP: usize = 65_536;
const SPSC_SPIN_ITERS: usize = 64;

enum ChannelBuf {
    Unbounded(VecDeque<Value>),
    Bounded {
        ring: Vec<Option<Value>>,
        head: usize,
        tail: usize,
        len: usize,
    },
}

impl ChannelBuf {
    fn new(cap: Option<usize>) -> Self {
        match cap {
            Some(n) if n > 0 && n <= SPSC_RING_MAX_CAP => ChannelBuf::Bounded {
                ring: (0..n).map(|_| None).collect(),
                head: 0,
                tail: 0,
                len: 0,
            },
            _ => ChannelBuf::Unbounded(VecDeque::new()),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            ChannelBuf::Unbounded(q) => q.len(),
            ChannelBuf::Bounded { len, .. } => *len,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    fn push_back(&mut self, v: Value) {
        match self {
            ChannelBuf::Unbounded(q) => q.push_back(v),
            ChannelBuf::Bounded {
                ring, tail, len, ..
            } => {
                debug_assert!(*len < ring.len());
                ring[*tail] = Some(v);
                *tail = (*tail + 1) % ring.len();
                *len += 1;
            }
        }
    }

    #[inline]
    fn pop_front(&mut self) -> Option<Value> {
        match self {
            ChannelBuf::Unbounded(q) => q.pop_front(),
            ChannelBuf::Bounded {
                ring, head, len, ..
            } => {
                if *len == 0 {
                    return None;
                }
                let v = ring[*head].take();
                *head = (*head + 1) % ring.len();
                *len -= 1;
                v
            }
        }
    }

    fn take_all(&mut self) -> Vec<Value> {
        match self {
            ChannelBuf::Unbounded(q) => std::mem::take(q).into_iter().collect(),
            ChannelBuf::Bounded {
                ring,
                head,
                tail,
                len,
            } => {
                let mut out = Vec::with_capacity(*len);
                while *len > 0 {
                    if let Some(v) = ring[*head].take() {
                        out.push(v);
                    }
                    *head = (*head + 1) % ring.len();
                    *len -= 1;
                }
                *head = 0;
                *tail = 0;
                out
            }
        }
    }
}

struct ChannelState {
    buf: ChannelBuf,
    closed: bool,
    recv_waiters: usize,
    space_waiters: usize,
}

/// Message queue between tasks. `cap == None` is unbounded (`channel()` /
/// `channel(0)`); `cap == Some(n)` is bounded to `n` buffered items (`channel(n)`,
/// V9), applying backpressure on `send()` when full. Bounded channels up to
/// `65_536` items use a pre-allocated ring buffer with a lock-free SPSC spin
/// fast path that automatically degrades to MPSC mutex+condvar when a second
/// producer or consumer thread touches the channel.
pub struct ChannelData {
    state: Mutex<ChannelState>,
    cv: Condvar,
    space_cv: Condvar,
    cap: Option<usize>,
    len_atomic: AtomicUsize,
    closed_atomic: AtomicBool,
    recv_waiters_atomic: AtomicUsize,
    space_waiters_atomic: AtomicUsize,
    producer_tid: AtomicU64,
    consumer_tid: AtomicU64,
    spsc_mode: AtomicBool,
}

impl ChannelData {
    pub fn new() -> Self {
        Self::with_capacity(None)
    }

    pub fn with_capacity(cap: Option<usize>) -> Self {
        let cap = cap.filter(|&n| n > 0);
        let is_spsc_eligible = matches!(cap, Some(n) if n <= SPSC_RING_MAX_CAP);
        ChannelData {
            state: Mutex::new(ChannelState {
                buf: ChannelBuf::new(cap),
                closed: false,
                recv_waiters: 0,
                space_waiters: 0,
            }),
            cv: Condvar::new(),
            space_cv: Condvar::new(),
            cap,
            len_atomic: AtomicUsize::new(0),
            closed_atomic: AtomicBool::new(false),
            recv_waiters_atomic: AtomicUsize::new(0),
            space_waiters_atomic: AtomicUsize::new(0),
            producer_tid: AtomicU64::new(0),
            consumer_tid: AtomicU64::new(0),
            spsc_mode: AtomicBool::new(is_spsc_eligible),
        }
    }

    #[inline]
    fn record_spsc_role(&self, slot: &AtomicU64) -> bool {
        if !self.spsc_mode.load(Ordering::Relaxed) {
            return false;
        }
        let tid = current_tid_u64();
        let cur = slot.load(Ordering::Relaxed);
        if cur == tid {
            return true;
        }
        if cur == 0 {
            match slot.compare_exchange(0, tid, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return true,
                Err(existing) if existing == tid => return true,
                Err(_) => {}
            }
        }
        // Second distinct thread observed on this endpoint: degrade to MPSC.
        self.spsc_mode.store(false, Ordering::Release);
        false
    }

    /// Configured buffer capacity (`0` means unbounded).
    pub fn capacity(&self) -> usize {
        self.cap.unwrap_or(0)
    }

    pub fn send(&self, v: Value) {
        let _ = self.send_checked(v);
    }

    pub fn send_checked(&self, v: Value) -> Result<(), String> {
        let spsc = self.record_spsc_role(&self.producer_tid);
        if spsc {
            if let Some(cap) = self.cap {
                if self.len_atomic.load(Ordering::Acquire) >= cap
                    && !self.closed_atomic.load(Ordering::Acquire)
                {
                    for _ in 0..SPSC_SPIN_ITERS {
                        std::hint::spin_loop();
                        if self.len_atomic.load(Ordering::Acquire) < cap
                            || self.closed_atomic.load(Ordering::Acquire)
                        {
                            break;
                        }
                    }
                }
            }
        }
        let mut st = self.state.lock().unwrap();
        if st.closed {
            return Err("channel.send: cannot send on a closed channel".to_string());
        }
        if let Some(cap) = self.cap {
            if st.buf.len() >= cap && !st.closed {
                ensure_deadlock_watchdog();
                let _untimed = enter_untimed_park();
                st.space_waiters += 1;
                self.space_waiters_atomic
                    .store(st.space_waiters, Ordering::Release);
                while st.buf.len() >= cap && !st.closed {
                    if current_task_cancelled() {
                        st.space_waiters = st.space_waiters.saturating_sub(1);
                        self.space_waiters_atomic
                            .store(st.space_waiters, Ordering::Release);
                        return Err("task cancelled".to_string());
                    }
                    if let Some(msg) = crate::budget::active_wall_message() {
                        st.space_waiters = st.space_waiters.saturating_sub(1);
                        self.space_waiters_atomic
                            .store(st.space_waiters, Ordering::Release);
                        return Err(msg);
                    }
                    let _blocked = enter_blocked();
                    let (guard, _timeout) = self
                        .space_cv
                        .wait_timeout(st, std::time::Duration::from_millis(50))
                        .unwrap();
                    st = guard;
                }
                st.space_waiters = st.space_waiters.saturating_sub(1);
                self.space_waiters_atomic
                    .store(st.space_waiters, Ordering::Release);
            }
            if let Some(msg) = crate::budget::active_wall_message() {
                let wake = st.space_waiters > 0;
                drop(st);
                if wake {
                    self.space_cv.notify_one();
                }
                return Err(msg);
            }
            if st.closed {
                return Err("channel.send: cannot send on a closed channel".to_string());
            }
        }
        st.buf.push_back(v);
        let new_len = st.buf.len();
        self.len_atomic.store(new_len, Ordering::Release);
        let wake = st.recv_waiters > 0;
        if wake {
            note_wait_progress();
        }
        drop(st);
        if wake {
            self.cv.notify_one();
        }
        Ok(())
    }

    /// Non-blocking send (V9): returns `Ok(true)` if enqueued, `Ok(false)` if
    /// the channel is bounded and currently full, or `Err(...)` if closed.
    pub fn try_send(&self, v: Value) -> Result<bool, String> {
        let _ = self.record_spsc_role(&self.producer_tid);
        let mut st = self.state.lock().unwrap();
        if st.closed {
            return Err("channel.try_send: cannot send on a closed channel".to_string());
        }
        if let Some(cap) = self.cap {
            if st.buf.len() >= cap {
                return Ok(false);
            }
        }
        st.buf.push_back(v);
        self.len_atomic.store(st.buf.len(), Ordering::Release);
        let wake = st.recv_waiters > 0;
        if wake {
            note_wait_progress();
        }
        drop(st);
        if wake {
            self.cv.notify_one();
        }
        Ok(true)
    }

    /// Close the channel: future `send()` calls fail and all parked `recv()`
    /// and `send()` waiters wake immediately (returning `null` once buffered
    /// items drain).
    pub fn close(&self) {
        let mut st = self.state.lock().unwrap();
        st.closed = true;
        self.closed_atomic.store(true, Ordering::Release);
        note_wait_progress();
        let wake_r = st.recv_waiters > 0;
        let wake_s = st.space_waiters > 0;
        drop(st);
        if wake_r {
            self.cv.notify_all();
        }
        if wake_s {
            self.space_cv.notify_all();
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed_atomic.load(Ordering::Acquire)
    }

    /// Blocks until a message arrives. Parks the worker; it does not spin.
    /// While parked the thread is reported as blocked, so a concurrent
    /// `gc_collect()` on another thread is allowed (it cannot be mutating).
    pub fn recv(&self) -> Value {
        self.recv_checked().unwrap_or(Value::Null)
    }

    /// Receive a value, but give up when the running task is cancelled or the
    /// channel is closed and drained.
    /// The wait is time-sliced so a cancelled task wakes up promptly even
    /// while it is parked on an empty channel.
    pub fn recv_checked(&self) -> Result<Value, String> {
        let spsc = self.record_spsc_role(&self.consumer_tid);
        if spsc
            && self.len_atomic.load(Ordering::Acquire) == 0
            && !self.closed_atomic.load(Ordering::Acquire)
        {
            for _ in 0..SPSC_SPIN_ITERS {
                std::hint::spin_loop();
                if self.len_atomic.load(Ordering::Acquire) > 0
                    || self.closed_atomic.load(Ordering::Acquire)
                {
                    break;
                }
            }
        }
        let mut st = self.state.lock().unwrap();
        if st.buf.is_empty() && !st.closed {
            // Nothing can ever arrive without another task to send it, so the
            // wait is untimed: register it and make sure the deadlock
            // watchdog is running (a program that never spawns still has one).
            ensure_deadlock_watchdog();
            let _untimed = enter_untimed_park();
            st.recv_waiters += 1;
            self.recv_waiters_atomic
                .store(st.recv_waiters, Ordering::Release);
            while st.buf.is_empty() && !st.closed {
                if current_task_cancelled() {
                    st.recv_waiters = st.recv_waiters.saturating_sub(1);
                    self.recv_waiters_atomic
                        .store(st.recv_waiters, Ordering::Release);
                    return Err("task cancelled".to_string());
                }
                // SEC-V2: enforce armed wall-clock deadlines while parked.
                if let Some(msg) = crate::budget::active_wall_message() {
                    st.recv_waiters = st.recv_waiters.saturating_sub(1);
                    self.recv_waiters_atomic
                        .store(st.recv_waiters, Ordering::Release);
                    return Err(msg);
                }
                let _blocked = enter_blocked();
                let (guard, _timeout) = self
                    .cv
                    .wait_timeout(st, std::time::Duration::from_millis(50))
                    .unwrap();
                st = guard;
            }
            st.recv_waiters = st.recv_waiters.saturating_sub(1);
            self.recv_waiters_atomic
                .store(st.recv_waiters, Ordering::Release);
        }
        // SEC-V2: close the exit race where a sender wakes the channel right as
        // (or after) the wall-clock deadline expires — fail without consuming
        // the queued item, passing any wakeup along.
        if let Some(msg) = crate::budget::active_wall_message() {
            let wake = st.recv_waiters > 0;
            drop(st);
            if wake {
                self.cv.notify_one();
            }
            return Err(msg);
        }
        match st.buf.pop_front() {
            Some(v) => {
                self.len_atomic.store(st.buf.len(), Ordering::Release);
                if self.cap.is_some() {
                    let wake = st.space_waiters > 0;
                    if wake {
                        note_wait_progress();
                    }
                    drop(st);
                    if wake {
                        self.space_cv.notify_one();
                    }
                }
                Ok(v)
            }
            None => Ok(Value::Null),
        }
    }

    pub fn try_recv(&self) -> Option<Value> {
        let _ = self.record_spsc_role(&self.consumer_tid);
        let mut st = self.state.lock().unwrap();
        let v = st.buf.pop_front();
        if v.is_some() {
            self.len_atomic.store(st.buf.len(), Ordering::Release);
            if self.cap.is_some() {
                let wake = st.space_waiters > 0;
                if wake {
                    note_wait_progress();
                }
                drop(st);
                if wake {
                    self.space_cv.notify_one();
                }
            }
        }
        v
    }

    pub fn len(&self) -> usize {
        self.len_atomic.load(Ordering::Acquire)
    }

    pub fn is_empty(&self) -> bool {
        self.len_atomic.load(Ordering::Acquire) == 0
    }

    /// Drain all queued values without recursing (used by iterative teardown).
    pub(crate) fn take_all(&self) -> Vec<Value> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let out = st.buf.take_all();
        self.len_atomic.store(0, Ordering::Release);
        out
    }
}

impl Drop for ChannelData {
    fn drop(&mut self) {
        let items: Vec<Value> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let out = st.buf.take_all();
            self.len_atomic.store(0, Ordering::Release);
            out
        };
        if !items.is_empty() {
            crate::value::collections::drop_iteratively(items);
        }
    }
}

impl Default for ChannelData {
    fn default() -> Self {
        Self::new()
    }
}

/// Mutual exclusion around a value. `lock` returns the inner value; the lock
/// is released when the interpreter unlocks the guard at the end of the scope.
/// `MutexData` is shared as `Arc<MutexData>` (no outer wrapper mutex): `lock`
/// parks on the internal condvar while holding no other guard, so concurrent
/// `lock`/`unlock` from several tasks can never deadlock on dispatch.
///
/// The lock is **not reentrant**: a task that locks a mutex it already holds
/// can never be released by anyone else, so `lock` detects that case from the
/// recorded owner and returns a catchable error instead of parking forever
/// (which used to hang the whole program with no diagnostic).
pub struct MutexData {
    state: Mutex<LockState>,
    cv: Condvar,
    value: Mutex<Value>,
}

/// Lock flag plus the identity of the holding execution context
/// (`current_owner_id`: the task's state pointer, or the main-program
/// sentinel). One mutex keeps the flag and the owner consistent.
struct LockState {
    locked: bool,
    owner: Option<usize>,
}

/// Message for a task re-locking a mutex it already holds.
pub const SELF_DEADLOCK_MSG: &str =
    "mutex: deadlock - this task already holds the lock (mutexes are not reentrant)";

impl MutexData {
    pub fn new(v: Value) -> Self {
        MutexData {
            state: Mutex::new(LockState {
                locked: false,
                owner: None,
            }),
            cv: Condvar::new(),
            value: Mutex::new(v),
        }
    }

    /// Takes the lock and returns the inner value (aliased, since collections
    /// are reference types). The wait is reported as blocked, so it does not
    /// hold a concurrent `gc_collect()` back.
    ///
    /// # Errors
    /// The calling context already holds this mutex — a guaranteed self
    /// deadlock, reported instead of parked on.
    pub fn lock(&self) -> Result<Value, String> {
        let me = current_owner_id();
        let mut state = self.state.lock().unwrap();
        if state.locked && state.owner == Some(me) {
            return Err(SELF_DEADLOCK_MSG.to_string());
        }
        if state.locked {
            ensure_deadlock_watchdog();
            let _untimed = enter_untimed_park();
            // SEC-V2: time-slice while a wall-clock deadline is armed so a
            // parked `mu.lock()` cannot outwait the deadline.
            let mut sliced = false;
            while state.locked {
                if !sliced && !crate::budget::active_wall_armed() {
                    let _blocked = enter_blocked();
                    state = self.cv.wait(state).unwrap_or_else(|e| e.into_inner());
                } else {
                    sliced = true;
                    if let Some(msg) = crate::budget::active_wall_message() {
                        return Err(msg);
                    }
                    let _blocked = enter_blocked();
                    let (guard, _timeout) = self
                        .cv
                        .wait_timeout(state, std::time::Duration::from_millis(50))
                        .unwrap_or_else(|e| e.into_inner());
                    state = guard;
                }
            }
        }
        // SEC-V2: close the exit race where the holder dies at the wall-clock
        // deadline and releases the mutex, waking this waiter right after
        // expiry. Check before setting `state.locked = true` so the lock is
        // never leaked, and pass the wakeup along to any other waiter.
        if let Some(msg) = crate::budget::active_wall_message() {
            drop(state);
            self.cv.notify_one();
            return Err(msg);
        }
        state.locked = true;
        state.owner = Some(me);
        drop(state);
        Ok(self.value.lock().unwrap().clone())
    }

    pub fn unlock(&self) {
        let mut state = self.state.lock().unwrap();
        state.locked = false;
        state.owner = None;
        drop(state);
        note_wait_progress();
        self.cv.notify_one();
    }

    /// Replace the value stored inside this mutex.
    ///
    /// If the calling context already holds the lock, the value is updated in
    /// place without relocking. Otherwise the mutex is acquired for the write
    /// and released immediately after, making scalar mutation (`m.set(v)`)
    /// atomic and deadlock-free.
    pub fn set(&self, v: Value) -> Result<(), String> {
        let me = current_owner_id();
        let already_owner = {
            let state = self.state.lock().unwrap();
            state.locked && state.owner == Some(me)
        };
        if already_owner {
            *self.value.lock().unwrap() = v;
            return Ok(());
        }
        let _ = self.lock()?;
        *self.value.lock().unwrap() = v;
        self.unlock();
        Ok(())
    }

    /// Overwrite the inner value while the caller already holds the lock.
    pub fn set_locked(&self, v: Value) {
        *self.value.lock().unwrap() = v;
    }

    /// Extract the inner value without recursing (used by iterative teardown).
    pub(crate) fn take_value(&self) -> Value {
        let mut g = self.value.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *g, Value::Null)
    }
}

impl Drop for MutexData {
    fn drop(&mut self) {
        let v = self.take_value();
        if !crate::value::is_scalar(&v) {
            crate::value::collections::drop_iteratively(vec![v]);
        }
    }
}

/// A held user mutex or rwlock that unlocks when dropped — including during a
/// panic unwind. The engines record one of these per lock acquisition; without
/// it, a panic unwinding through the engine leaves the lock flagged as held
/// forever, deadlocking every later waiter in a long-lived embedding host.
enum GuardKind {
    Mutex(Arc<MutexData>),
    RwRead(Arc<RwLockData>, usize),
    RwWrite(Arc<RwLockData>, usize),
}

pub struct MutexGuardToken {
    kind: Option<GuardKind>,
}

impl MutexGuardToken {
    pub fn new(m: Arc<MutexData>) -> Self {
        MutexGuardToken {
            kind: Some(GuardKind::Mutex(m)),
        }
    }

    pub fn new_rw_read(rw: Arc<RwLockData>) -> Self {
        MutexGuardToken {
            kind: Some(GuardKind::RwRead(rw, current_owner_id())),
        }
    }

    pub fn new_rw_write(rw: Arc<RwLockData>) -> Self {
        MutexGuardToken {
            kind: Some(GuardKind::RwWrite(rw, current_owner_id())),
        }
    }

    /// The held mutex, if the token is still armed.
    pub fn mutex(&self) -> Option<&Arc<MutexData>> {
        match &self.kind {
            Some(GuardKind::Mutex(m)) => Some(m),
            _ => None,
        }
    }

    /// The held rwlock read guard, if still armed.
    pub fn rw_read(&self) -> Option<&Arc<RwLockData>> {
        match &self.kind {
            Some(GuardKind::RwRead(rw, _)) => Some(rw),
            _ => None,
        }
    }

    /// The held rwlock write guard, if still armed.
    pub fn rw_write(&self) -> Option<&Arc<RwLockData>> {
        match &self.kind {
            Some(GuardKind::RwWrite(rw, _)) => Some(rw),
            _ => None,
        }
    }

    /// Mark the token as released: the lock was unlocked explicitly, so the
    /// token must not unlock it again on drop (a second unlock could free a
    /// lock another task legitimately holds).
    pub fn disarm(&mut self) {
        self.kind = None;
    }
}

impl Drop for MutexGuardToken {
    fn drop(&mut self) {
        match self.kind.take() {
            Some(GuardKind::Mutex(m)) => m.unlock(),
            Some(GuardKind::RwRead(rw, owner)) => {
                let _ = rw.read_unlock_for(owner);
            }
            Some(GuardKind::RwWrite(rw, owner)) => {
                let _ = rw.write_unlock_for(owner);
            }
            None => {}
        }
    }
}

/// Shared reader/writer lock (`rwlock()`). Allows arbitrary concurrent readers
/// with strictly exclusive writers and writer-fair scheduling so heavy read
/// traffic cannot starve writers. Non-reentrant write locks and read-to-write
/// upgrades on the same task fail with a catchable deadlock error.
pub struct RwLockData {
    state: Mutex<RwState>,
    cv: Condvar,
    value: std::sync::RwLock<Value>,
}

struct RwState {
    readers: usize,
    writer: bool,
    waiting_writers: usize,
    writer_owner: Option<usize>,
    reader_owners: std::collections::HashMap<usize, usize>,
}

pub const RWLOCK_WRITE_SELF_DEADLOCK_MSG: &str =
    "rwlock: deadlock - this task already holds the write lock";
pub const RWLOCK_UPGRADE_DEADLOCK_MSG: &str =
    "rwlock: deadlock - cannot upgrade read lock to write lock on the same task";

impl RwLockData {
    pub fn new(v: Value) -> Self {
        RwLockData {
            state: Mutex::new(RwState {
                readers: 0,
                writer: false,
                waiting_writers: 0,
                writer_owner: None,
                reader_owners: std::collections::HashMap::new(),
            }),
            cv: Condvar::new(),
            value: std::sync::RwLock::new(v),
        }
    }

    pub fn read_lock(&self) -> Result<Value, String> {
        let me = current_owner_id();
        let mut state = self.state.lock().unwrap();
        if state.writer && state.writer_owner == Some(me) {
            return Err(RWLOCK_WRITE_SELF_DEADLOCK_MSG.to_string());
        }
        let need_wait = |st: &RwState| {
            st.writer
                || (st.waiting_writers > 0 && st.reader_owners.get(&me).copied().unwrap_or(0) == 0)
        };
        if need_wait(&state) {
            ensure_deadlock_watchdog();
            let _untimed = enter_untimed_park();
            let mut sliced = false;
            while need_wait(&state) {
                if !sliced && !crate::budget::active_wall_armed() {
                    let _blocked = enter_blocked();
                    state = self.cv.wait(state).unwrap_or_else(|e| e.into_inner());
                } else {
                    sliced = true;
                    if let Some(msg) = crate::budget::active_wall_message() {
                        return Err(msg);
                    }
                    let _blocked = enter_blocked();
                    let (guard, _timeout) = self
                        .cv
                        .wait_timeout(state, std::time::Duration::from_millis(50))
                        .unwrap_or_else(|e| e.into_inner());
                    state = guard;
                }
            }
        }
        if let Some(msg) = crate::budget::active_wall_message() {
            drop(state);
            self.cv.notify_all();
            return Err(msg);
        }
        state.readers += 1;
        *state.reader_owners.entry(me).or_insert(0) += 1;
        drop(state);
        Ok(self.value.read().unwrap().clone())
    }

    pub fn try_read_lock(&self) -> bool {
        let me = current_owner_id();
        let mut state = self.state.lock().unwrap();
        if state.writer
            || (state.waiting_writers > 0
                && state.reader_owners.get(&me).copied().unwrap_or(0) == 0)
        {
            return false;
        }
        state.readers += 1;
        *state.reader_owners.entry(me).or_insert(0) += 1;
        true
    }

    pub fn read_unlock(&self) -> Result<(), String> {
        self.read_unlock_for(current_owner_id())
    }

    pub fn read_unlock_for(&self, owner: usize) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        let cnt = match state.reader_owners.get_mut(&owner) {
            Some(c) if *c > 0 => c,
            _ => {
                return Err("rwlock: read_unlock called without holding read lock".to_string());
            }
        };
        *cnt -= 1;
        if *cnt == 0 {
            state.reader_owners.remove(&owner);
        }
        state.readers -= 1;
        let wake = state.readers == 0;
        drop(state);
        note_wait_progress();
        if wake {
            self.cv.notify_all();
        }
        Ok(())
    }

    pub fn write_lock(&self) -> Result<Value, String> {
        let me = current_owner_id();
        let mut state = self.state.lock().unwrap();
        if state.writer && state.writer_owner == Some(me) {
            return Err(RWLOCK_WRITE_SELF_DEADLOCK_MSG.to_string());
        }
        if state.reader_owners.get(&me).copied().unwrap_or(0) > 0 {
            return Err(RWLOCK_UPGRADE_DEADLOCK_MSG.to_string());
        }
        if state.writer || state.readers > 0 {
            state.waiting_writers += 1;
            ensure_deadlock_watchdog();
            let _untimed = enter_untimed_park();
            let mut sliced = false;
            while state.writer || state.readers > 0 {
                if !sliced && !crate::budget::active_wall_armed() {
                    let _blocked = enter_blocked();
                    state = self.cv.wait(state).unwrap_or_else(|e| e.into_inner());
                } else {
                    sliced = true;
                    if let Some(msg) = crate::budget::active_wall_message() {
                        state.waiting_writers = state.waiting_writers.saturating_sub(1);
                        drop(state);
                        self.cv.notify_all();
                        return Err(msg);
                    }
                    let _blocked = enter_blocked();
                    let (guard, _timeout) = self
                        .cv
                        .wait_timeout(state, std::time::Duration::from_millis(50))
                        .unwrap_or_else(|e| e.into_inner());
                    state = guard;
                }
            }
            state.waiting_writers = state.waiting_writers.saturating_sub(1);
        }
        if let Some(msg) = crate::budget::active_wall_message() {
            drop(state);
            self.cv.notify_all();
            return Err(msg);
        }
        state.writer = true;
        state.writer_owner = Some(me);
        drop(state);
        Ok(self.value.read().unwrap().clone())
    }

    pub fn try_write_lock(&self) -> bool {
        let me = current_owner_id();
        let mut state = self.state.lock().unwrap();
        if state.writer || state.readers > 0 {
            return false;
        }
        state.writer = true;
        state.writer_owner = Some(me);
        true
    }

    pub fn write_unlock(&self) -> Result<(), String> {
        self.write_unlock_for(current_owner_id())
    }

    pub fn write_unlock_for(&self, owner: usize) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if !state.writer || state.writer_owner != Some(owner) {
            return Err("rwlock: write_unlock called without holding write lock".to_string());
        }
        state.writer = false;
        state.writer_owner = None;
        drop(state);
        note_wait_progress();
        self.cv.notify_all();
        Ok(())
    }

    pub fn get(&self) -> Result<Value, String> {
        let me = current_owner_id();
        let already_held = {
            let state = self.state.lock().unwrap();
            (state.writer && state.writer_owner == Some(me))
                || state.reader_owners.get(&me).copied().unwrap_or(0) > 0
        };
        if already_held {
            return Ok(self.value.read().unwrap().clone());
        }
        let v = self.read_lock()?;
        let _ = self.read_unlock();
        Ok(v)
    }

    pub fn set(&self, v: Value) -> Result<(), String> {
        let me = current_owner_id();
        let already_writer = {
            let state = self.state.lock().unwrap();
            state.writer && state.writer_owner == Some(me)
        };
        if already_writer {
            *self.value.write().unwrap() = v;
            return Ok(());
        }
        let _ = self.write_lock()?;
        *self.value.write().unwrap() = v;
        let _ = self.write_unlock();
        Ok(())
    }

    pub(crate) fn take_value(&self) -> Value {
        let mut g = self.value.write().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *g, Value::Null)
    }
}

impl Drop for RwLockData {
    fn drop(&mut self) {
        let v = self.take_value();
        if !crate::value::is_scalar(&v) {
            crate::value::collections::drop_iteratively(vec![v]);
        }
    }
}

/// A running or finished spawned task.
pub struct TaskHandle {
    pub id: usize,
    state: Arc<TaskState>,
}

pub(crate) struct TaskState {
    result: Mutex<Option<TaskOutcome>>,
    cv: Condvar,
    /// Set by `task_cancel`; the running task observes it at its next
    /// cancellation point (instruction/statement boundary in the tree and VM
    /// engines, runtime-call boundary in the native one).
    cancelled: std::sync::atomic::AtomicBool,
    /// Set by `TaskHandle::join()` so program exit knows whether an error from
    /// this task was already observed by the caller (`N4`).
    joined: std::sync::atomic::AtomicBool,
    /// Number of callers currently parked in `join()` waiting on `cv` (`p7_7`).
    join_waiters: AtomicUsize,
}

impl TaskHandle {
    pub fn is_done(&self) -> bool {
        self.state.result.lock().unwrap().is_some()
    }

    /// Request cancellation. The task stops at its next cancellation point
    /// and its result becomes an error ("task cancelled"); joining a
    /// cancelled task returns that error rather than a value. Cancelling a
    /// finished task is a no-op.
    pub fn cancel(&self) -> bool {
        if self.is_done() {
            return false;
        }
        self.state
            .cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // Wake a joiner so it does not wait for the task to notice.
        self.state.cv.notify_all();
        true
    }

    /// Was this task cancelled?
    pub fn is_cancelled(&self) -> bool {
        self.state
            .cancelled
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Task state for `task.status()`: `"running"`, `"done"`, or `"failed"`.
    /// Peeks at the result without consuming it.
    pub fn status(&self) -> &'static str {
        if self.is_cancelled() {
            return "cancelled";
        }
        match self.state.result.lock().unwrap().as_ref() {
            None => "running",
            Some(o) => match &o.result {
                Ok(_) => "done",
                Err(_) => "failed",
            },
        }
    }

    /// Blocks until the task finishes and returns its result. Repeatable:
    /// the result is cloned rather than taken, so joining twice returns the
    /// same value instead of blocking forever on the emptied slot. The wait is
    /// reported as blocked (see [`enter_blocked`]).
    pub fn join(&self) -> Result<Value, String> {
        self.state
            .joined
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut r = self.state.result.lock().unwrap();
        if r.is_none() {
            struct WaiterDec<'a>(&'a AtomicUsize);
            impl Drop for WaiterDec<'_> {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::Release);
                }
            }
            // The joined task is the only thing that can end this wait, so it
            // counts as an untimed park for the deadlock watchdog.
            let _untimed = enter_untimed_park();
            self.state.join_waiters.fetch_add(1, Ordering::AcqRel);
            let _waiter_guard = WaiterDec(&self.state.join_waiters);
            // SEC-V2: time-slice when a wall-clock deadline is armed so
            // `t.join()` on a wedged task cannot outwait the deadline.
            let mut sliced = false;
            while r.is_none() {
                if !sliced && !crate::budget::active_wall_armed() {
                    let _blocked = enter_blocked();
                    r = self.state.cv.wait(r).unwrap_or_else(|e| e.into_inner());
                } else {
                    sliced = true;
                    if let Some(msg) = crate::budget::active_wall_message() {
                        return Err(msg);
                    }
                    let _blocked = enter_blocked();
                    let (guard, _timeout) = self
                        .state
                        .cv
                        .wait_timeout(r, std::time::Duration::from_millis(50))
                        .unwrap_or_else(|e| e.into_inner());
                    r = guard;
                }
            }
        }
        // SEC-V2: close the exit race where the joined task finishes right as
        // (or after) the wall-clock deadline expires.
        if let Some(msg) = crate::budget::active_wall_message() {
            return Err(msg);
        }
        let out = r.as_ref().unwrap().result.clone();
        if let Err(ref msg) = out {
            if msg.contains("memory_limit_mb") {
                crate::value::gc::note_oom_on_current_thread();
            }
        }
        out
    }

    /// The user value the task threw, when it failed by throwing. `join`
    /// surfaces only the error string; this restores the structured payload
    /// for `catch` on the joining side (audit A-9).
    pub fn thrown_value(&self) -> Option<Value> {
        self.state
            .result
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|o| o.thrown.clone())
    }
}

type Job = Box<dyn FnOnce() -> TaskOutcome + Send + 'static>;

/// Account a finished task and wake a thread waiting in [`Scheduler::drain`].
/// `saturating_sub` keeps a double decrement (which would wrap `usize` and
/// turn into a huge bogus live count) from corrupting the accounting.
fn task_finished(inner: &Arc<SchedInner>) {
    let mut cur = inner.live.load(Ordering::Acquire);
    let _prev = loop {
        let next = cur.saturating_sub(1);
        match inner
            .live
            .compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::Acquire)
        {
            Ok(_) => break cur,
            Err(actual) => cur = actual,
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    if _prev <= 1 && inner.drain_waiters.load(Ordering::SeqCst) > 0 {
        let _g = inner.drain_lock.lock().unwrap_or_else(|e| e.into_inner());
        inner.idle.notify_all();
    }
}

/// Number of cache-line-aligned local LIFO worker queues with cross-worker FIFO
/// stealing (`GC-03`), eliminating single-queue lock contention across 8–32 workers.
#[cfg(not(target_arch = "wasm32"))]
const WORK_QUEUE_SHARDS: usize = 16;

#[cfg(not(target_arch = "wasm32"))]
#[repr(align(64))]
struct LocalWorkQueue {
    deque: Mutex<VecDeque<Job>>,
    len: AtomicUsize,
}

#[cfg(not(target_arch = "wasm32"))]
impl LocalWorkQueue {
    const fn new() -> Self {
        Self {
            deque: Mutex::new(VecDeque::new()),
            len: AtomicUsize::new(0),
        }
    }
}

struct SchedInner {
    /// Per-worker local LIFO queues (`GC-03`): workers push/pop their own slot
    /// from the back and steal oldest work from peers' fronts.
    #[cfg(not(target_arch = "wasm32"))]
    local_queues: [LocalWorkQueue; WORK_QUEUE_SHARDS],
    /// Global overflow queue + mutex pairing `cv` / `space_cv`.
    #[cfg(not(target_arch = "wasm32"))]
    queue: Mutex<VecDeque<Job>>,
    /// Exact reserved + queued job count across `queue` and `local_queues`
    /// (enforces `queue_cap` backpressure atomically).
    #[cfg(not(target_arch = "wasm32"))]
    queued_total: AtomicUsize,
    /// Exact count of ready jobs already pushed into `queue` or `local_queues`
    /// (`SeqCst` Dekker pair with `idle_waiters` for zero lost wakeups).
    #[cfg(not(target_arch = "wasm32"))]
    ready_total: AtomicUsize,
    /// Workers currently parked in `cv.wait_timeout`.
    #[cfg(not(target_arch = "wasm32"))]
    idle_waiters: AtomicUsize,
    /// Producers currently parked in `space_cv.wait*`.
    #[cfg(not(target_arch = "wasm32"))]
    space_waiters: AtomicUsize,
    /// Round-robin assignment of worker threads to local queue shards.
    #[cfg(not(target_arch = "wasm32"))]
    next_worker_slot: AtomicUsize,
    /// Round-robin shard selection for external (non-worker) producers.
    #[cfg(not(target_arch = "wasm32"))]
    next_push_slot: AtomicUsize,
    /// Signalled when a job is queued.
    #[cfg(not(target_arch = "wasm32"))]
    cv: Condvar,
    /// Signalled when a worker takes a job, waking a producer parked on a full
    /// queue (bounded-queue backpressure).
    #[cfg(not(target_arch = "wasm32"))]
    space_cv: Condvar,
    /// Maximum queued jobs; producers park when it is reached.
    #[cfg(not(target_arch = "wasm32"))]
    queue_cap: usize,
    /// Worker accounting for grow-on-demand scheduling (audit A-3): `alive`
    /// worker threads exist; `busy_count` tracks active jobs atomically
    /// (`GC-03`) without taking `workers` twice per job.
    #[cfg(not(target_arch = "wasm32"))]
    workers: Mutex<Workers>,
    #[cfg(not(target_arch = "wasm32"))]
    busy_count: AtomicUsize,
    /// Base pool size (available parallelism); workers above it retire.
    #[cfg(not(target_arch = "wasm32"))]
    base: usize,
    /// Ceiling for grow-on-demand workers (`SPID3R_MAX_WORKERS`, default 256).
    #[cfg(not(target_arch = "wasm32"))]
    max_workers: usize,
    /// Join handles of every worker thread started, so `shutdown` can join
    /// them (finished ones are pruned as new workers start).
    #[cfg(not(target_arch = "wasm32"))]
    handles: Mutex<Vec<JoinHandle<()>>>,
    /// Join handle of the stall/deadlock watchdog thread so `shutdown` joins
    /// it deterministically before process teardown (`R9-9`).
    #[cfg(not(target_arch = "wasm32"))]
    watchdog_handle: Mutex<Option<JoinHandle<()>>>,
    /// Set by `shutdown`: workers stop taking jobs and exit.
    stopping: AtomicBool,
    #[cfg(not(target_arch = "wasm32"))]
    workers_started: AtomicBool,
    #[cfg(not(target_arch = "wasm32"))]
    watchdog_started: AtomicBool,
    #[cfg(not(target_arch = "wasm32"))]
    start_lock: Mutex<()>,
    /// Watchdog ticker: signalled by `shutdown` to end the watchdog promptly.
    #[cfg(not(target_arch = "wasm32"))]
    watch: Mutex<()>,
    #[cfg(not(target_arch = "wasm32"))]
    watch_cv: Condvar,
    next_id: AtomicUsize,
    live: AtomicUsize,
    #[cfg(not(target_arch = "wasm32"))]
    drain_waiters: AtomicUsize,
    #[cfg(not(target_arch = "wasm32"))]
    drain_lock: Mutex<()>,
    /// Workers in this pool currently parked in untimed waits (`recv`/`mutex.lock`/`join`).
    #[cfg(not(target_arch = "wasm32"))]
    worker_untimed: AtomicUsize,
    /// Tasks that completed with `Err` before being joined; drained at exit so
    /// unjoined throwing tasks are reported on stderr instead of silently lost (`N4`).
    failed_tasks: Mutex<Vec<(usize, Arc<TaskState>)>>,
    /// Signalled whenever `live` reaches zero, so program exit can wait for
    /// outstanding tasks without polling (audit A-3: join on exit).
    #[cfg(not(target_arch = "wasm32"))]
    idle: Condvar,
}

#[cfg(not(target_arch = "wasm32"))]
struct Workers {
    alive: usize,
}

/// Default ceiling for grow-on-demand workers. Beyond this many concurrently
/// blocked tasks the pool cannot add threads (see `watchdog_loop` for the
/// stall report); `SPID3R_MAX_WORKERS` overrides it.
#[cfg(not(target_arch = "wasm32"))]
const DEFAULT_MAX_WORKERS: usize = 256;

/// Default bound on queued jobs. A spawn storm parks the producer instead of
/// growing memory without limit; `SPID3R_QUEUE_CAP` overrides it.
#[cfg(not(target_arch = "wasm32"))]
const DEFAULT_QUEUE_CAP: usize = 65536;

/// How long an idle worker trims its thread-local container, GC, and AOT slab
/// pools before waiting the remainder of `RETIRE_AFTER` (`P5-3`).
#[cfg(not(target_arch = "wasm32"))]
const IDLE_TRIM_AFTER: std::time::Duration = std::time::Duration::from_secs(2);

/// How long an idle worker above the base pool waits before retiring.
#[cfg(not(target_arch = "wasm32"))]
const RETIRE_AFTER: std::time::Duration = std::time::Duration::from_secs(10);

/// Watchdog sampling period (`500 ms`) and consecutive sample counts:
/// - `WATCHDOG_DEADLOCK_TICKS` (3 ticks = ~1.5 s) aborts deadlocks promptly (< 2 s, `R4`)
/// - `WATCHDOG_STALL_TICKS` (6 ticks = ~3 s) reports worker-ceiling saturation.
#[cfg(not(target_arch = "wasm32"))]
const WATCHDOG_TICK: std::time::Duration = std::time::Duration::from_millis(500);
#[cfg(not(target_arch = "wasm32"))]
const WATCHDOG_DEADLOCK_TICKS: u32 = 3;
#[cfg(not(target_arch = "wasm32"))]
const WATCHDOG_STALL_TICKS: u32 = 6;

/// Start the process-wide pool's deadlock watchdog the first time a task
/// parks in a wait only another task can end. A program that never spawns
/// has no pool of its own, so without this its single `recv`-with-no-sender
/// would hang with no watchdog to notice.
#[cfg(not(target_arch = "wasm32"))]
fn ensure_deadlock_watchdog() {
    Scheduler::shared().ensure_watchdog();
}

#[cfg(target_arch = "wasm32")]
fn ensure_deadlock_watchdog() {}

/// Outcome of [`Scheduler::enqueue`] (N-8 wall-clock expiry / V7 memory cap).
#[cfg(not(target_arch = "wasm32"))]
enum EnqueueStatus {
    Queued,
    WallExpired,
    MemLimitExceeded(i64),
}

/// Worker pool. One instance is shared by the whole process (see
/// [`Scheduler::shared`]); tests can build an isolated one.
pub struct Scheduler {
    inner: Arc<SchedInner>,
}

static SCHED: OnceLock<Mutex<Option<Arc<Scheduler>>>> = OnceLock::new();

/// Stack size for each worker thread: large enough that a task running
/// deep Spid3r recursion is stopped by the interpreter's call-depth guard
/// rather than by the OS stack.
#[cfg(not(target_arch = "wasm32"))]
const WORKER_STACK_BYTES: usize = 32 * 1024 * 1024;

static SCHED_EXIT_HOOK: OnceLock<fn()> = OnceLock::new();

fn run_shared_sched_exit() {
    let _ = join_tasks_at_exit();
    shutdown();
}

/// Drain and shut down the shared scheduler only if [`Scheduler::shared`] was
/// ever initialized in this process. Allows AOT binaries that never reference
/// `spawn` to dead-strip the scheduler pool and config INI loader.
pub fn finish_aot_at_exit() {
    if let Some(f) = SCHED_EXIT_HOOK.get() {
        f();
    }
}

impl Scheduler {
    /// The process-wide pool, started on first use. After
    /// [`Scheduler::shutdown`] the singleton is restarted on the next call, so
    /// a REPL or embedding host can keep spawning tasks after a clean stop.
    pub fn shared() -> Arc<Scheduler> {
        let _ = SCHED_EXIT_HOOK.set(run_shared_sched_exit);
        let slot = SCHED.get_or_init(|| Mutex::new(None));
        let mut guard = slot.lock().unwrap();
        if let Some(sched) = guard.as_ref() {
            if !sched.is_stopped() {
                return sched.clone();
            }
        }
        let sched = Scheduler::start();
        *guard = Some(sched.clone());
        sched
    }

    /// The running process-wide pool, if one exists and has not been shut
    /// down. Unlike [`Scheduler::shared`] this never starts a pool — used by
    /// the exit path, which must not spin threads up just to stop them.
    pub fn current() -> Option<Arc<Scheduler>> {
        let slot = SCHED.get()?;
        let guard = slot.lock().unwrap();
        guard.as_ref().filter(|sched| !sched.is_stopped()).cloned()
    }

    fn start() -> Arc<Scheduler> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let max_workers = env_or_cfg_usize(
                "SPID3R_MAX_WORKERS",
                "spid3r.max_workers",
                DEFAULT_MAX_WORKERS,
            )
            .max(1);
            let queue_cap =
                env_or_cfg_usize("SPID3R_QUEUE_CAP", "spid3r.queue_cap", DEFAULT_QUEUE_CAP).max(1);
            let base = thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
                .min(max_workers);
            Scheduler::build(base, queue_cap, max_workers, false)
        }
        #[cfg(target_arch = "wasm32")]
        {
            Scheduler::build()
        }
    }

    /// Build an isolated pool (not the process-wide singleton) with an explicit
    /// worker count and queue bound. Primarily for tests that need
    /// deterministic accounting; production code uses [`Scheduler::shared`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn isolated(workers: usize, queue_cap: usize) -> Arc<Scheduler> {
        let workers = workers.max(1);
        Scheduler::build(workers, queue_cap.max(1), workers, true)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn build(base: usize, queue_cap: usize, max_workers: usize, eager: bool) -> Arc<Scheduler> {
        let inner = Arc::new(SchedInner {
            local_queues: [const { LocalWorkQueue::new() }; WORK_QUEUE_SHARDS],
            queue: Mutex::new(VecDeque::new()),
            queued_total: AtomicUsize::new(0),
            ready_total: AtomicUsize::new(0),
            idle_waiters: AtomicUsize::new(0),
            space_waiters: AtomicUsize::new(0),
            next_worker_slot: AtomicUsize::new(0),
            next_push_slot: AtomicUsize::new(0),
            cv: Condvar::new(),
            space_cv: Condvar::new(),
            queue_cap,
            workers: Mutex::new(Workers { alive: 0 }),
            busy_count: AtomicUsize::new(0),
            base,
            max_workers,
            handles: Mutex::new(Vec::new()),
            watchdog_handle: Mutex::new(None),
            stopping: AtomicBool::new(false),
            workers_started: AtomicBool::new(false),
            watchdog_started: AtomicBool::new(false),
            start_lock: Mutex::new(()),
            watch: Mutex::new(()),
            watch_cv: Condvar::new(),
            next_id: AtomicUsize::new(1),
            live: AtomicUsize::new(0),
            drain_waiters: AtomicUsize::new(0),
            drain_lock: Mutex::new(()),
            worker_untimed: AtomicUsize::new(0),
            failed_tasks: Mutex::new(Vec::new()),
            idle: Condvar::new(),
        });
        let sched = Arc::new(Scheduler { inner });
        if eager {
            sched.ensure_started();
        }
        sched
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn ensure_watchdog(&self) {
        if self.inner.watchdog_started.load(Ordering::Acquire) {
            return;
        }
        let _guard = self.inner.start_lock.lock().unwrap();
        if self.inner.stopping.load(Ordering::SeqCst)
            || self.inner.watchdog_started.load(Ordering::Relaxed)
        {
            return;
        }
        Scheduler::spawn_watchdog(&self.inner);
        self.inner.watchdog_started.store(true, Ordering::Release);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn ensure_started(&self) {
        if self.inner.workers_started.load(Ordering::Acquire) {
            return;
        }
        let _guard = self.inner.start_lock.lock().unwrap();
        if self.inner.stopping.load(Ordering::SeqCst)
            || self.inner.workers_started.load(Ordering::Relaxed)
        {
            return;
        }
        for _ in 0..self.inner.base {
            Scheduler::spawn_worker(&self.inner, self.inner.base);
        }
        if !self.inner.watchdog_started.load(Ordering::Relaxed) {
            Scheduler::spawn_watchdog(&self.inner);
            self.inner.watchdog_started.store(true, Ordering::Release);
        }
        self.inner.workers_started.store(true, Ordering::Release);
    }

    #[cfg(target_arch = "wasm32")]
    fn build() -> Arc<Scheduler> {
        Arc::new(Scheduler {
            inner: Arc::new(SchedInner {
                stopping: AtomicBool::new(false),
                next_id: AtomicUsize::new(1),
                live: AtomicUsize::new(0),
                failed_tasks: Mutex::new(Vec::new()),
            }),
        })
    }

    /// Start one worker thread and account it in `workers.alive`. The cap is
    /// enforced under the accounting lock so concurrent spawns (several tasks
    /// spawning at once, each computing the same "missing" count from a stale
    /// snapshot) cannot overshoot the ceiling.
    #[cfg(not(target_arch = "wasm32"))]
    fn spawn_worker(inner: &Arc<SchedInner>, base: usize) {
        {
            let mut w = inner.workers.lock().unwrap();
            if w.alive >= inner.max_workers {
                return;
            }
            w.alive += 1;
        }
        crate::value::mark_multithreaded();
        let loop_inner = inner.clone();
        let spawned = thread::Builder::new()
            .name("spid3r-worker".to_string())
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || worker_loop(loop_inner, base));
        match spawned {
            Ok(handle) => {
                let mut handles = inner.handles.lock().unwrap();
                // Prune handles of workers that already retired, so a long
                // run with growth/retire churn does not accumulate them.
                if handles.len() > 64 {
                    handles.retain(|h| !h.is_finished());
                }
                handles.push(handle);
            }
            Err(_) => {
                // The thread could not be created: undo the reservation so the
                // accounting stays exact (and the next spawn can retry).
                inner.workers.lock().unwrap().alive -= 1;
            }
        }
    }

    /// Start the stall watchdog (audit A-3): at the worker ceiling, a queued
    /// job whose workers are all blocked can never run. Rather than hang
    /// silently, report it once with an actionable message.
    #[cfg(not(target_arch = "wasm32"))]
    fn spawn_watchdog(inner: &Arc<SchedInner>) {
        crate::value::mark_multithreaded();
        let loop_inner = inner.clone();
        if let Ok(h) = thread::Builder::new()
            .name("spid3r-watchdog".to_string())
            .stack_size(256 * 1024)
            .spawn(move || watchdog_loop(loop_inner))
        {
            *inner.watchdog_handle.lock().unwrap() = Some(h);
        }
    }

    pub fn pool_size(&self) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        {
            thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        }
        #[cfg(target_arch = "wasm32")]
        {
            1
        }
    }

    /// Queue a job. Returns the task handle; the caller can `join` it.
    pub fn spawn_job(&self, job: Job) -> Arc<TaskHandle> {
        crate::value::mark_multithreaded();
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(TaskState {
            result: Mutex::new(None),
            cv: Condvar::new(),
            cancelled: std::sync::atomic::AtomicBool::new(false),
            joined: std::sync::atomic::AtomicBool::new(false),
            join_waiters: AtomicUsize::new(0),
        });
        let handle = Arc::new(TaskHandle {
            id,
            state: state.clone(),
        });
        self.inner.live.fetch_add(1, Ordering::SeqCst);

        #[cfg(target_arch = "wasm32")]
        {
            set_current_task(Some(state.clone()));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            set_current_task(None);
            let stored: TaskOutcome = match result {
                Ok(r) => r,
                Err(p) => TaskOutcome {
                    result: Err(format_panic_payload(p)),
                    thrown: None,
                },
            };
            let is_err = stored.result.is_err();
            {
                let mut r = state.result.lock().unwrap();
                *r = Some(stored);
            }
            if is_err && !state.joined.load(Ordering::SeqCst) {
                let mut ft = self.inner.failed_tasks.lock().unwrap();
                if ft.len() < 1024 {
                    ft.push((id, state.clone()));
                }
            }
            task_finished(&self.inner);
            handle
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            // A stopped pool has no workers: queueing would leave `join()`
            // waiting forever. Degrade to running the job on this thread —
            // never lose the work, never hang the caller.
            if self.inner.stopping.load(Ordering::SeqCst) {
                set_current_task(Some(state.clone()));
                let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                set_current_task(None);
                clear_error_thrown();
                crate::value::gc::flush_local_registry();
                let stored: TaskOutcome = match out {
                    Ok(o) => o,
                    Err(p) => TaskOutcome {
                        result: Err(format_panic_payload(p)),
                        thrown: None,
                    },
                };
                let is_err = stored.result.is_err();
                {
                    let mut r = state.result.lock().unwrap();
                    *r = Some(stored);
                    if state.joined.load(Ordering::SeqCst) {
                        note_wait_progress();
                    }
                    state.cv.notify_all();
                }
                if is_err && !state.joined.load(Ordering::SeqCst) {
                    let mut ft = self.inner.failed_tasks.lock().unwrap();
                    if ft.len() < 1024 {
                        ft.push((id, state.clone()));
                    }
                }
                task_finished(&self.inner);
                return handle;
            }
            self.ensure_started();
            let inner = self.inner.clone();
            let wrapped: Job = Box::new(move || {
                // Count this thread as executing Spid3r code while the job
                // runs, so a concurrent `gc_collect()` on another thread sees
                // it and refuses (see `gc_quiescent`).
                let active = enter_active();
                set_current_task(Some(state.clone()));
                let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                set_current_task(None);
                clear_error_thrown();
                // Flush thread-local GC registrations BEFORE releasing `active`
                // so `gc_quiescent()` cannot become true while surviving cells
                // from this task are still buffered locally (`R9-1`).
                crate::value::gc::flush_local_registry();
                drop(active);
                let stored: TaskOutcome = match out {
                    Ok(o) => o,
                    Err(p) => TaskOutcome {
                        result: Err(format_panic_payload(p)),
                        thrown: None,
                    },
                };
                let is_err = stored.result.is_err();
                {
                    let mut r = state.result.lock().unwrap();
                    *r = Some(stored);
                    if is_err && !state.joined.load(Ordering::SeqCst) {
                        let mut ft = inner.failed_tasks.lock().unwrap();
                        if ft.len() < 1024 {
                            ft.push((id, state.clone()));
                        }
                    }
                    // Decrement `live` BEFORE releasing `state.result` and waking
                    // `join()` so joining every task followed immediately by
                    // `shutdown()` always observes `live_tasks() == 0`, while
                    // `drain()` sees both `failed_tasks` and `result` published.
                    task_finished(&inner);
                    if state.joined.load(Ordering::SeqCst) {
                        note_wait_progress();
                    }
                    let wake = state.join_waiters.load(Ordering::Acquire) > 0;
                    drop(r);
                    if wake {
                        state.cv.notify_all();
                    }
                }
                TaskOutcome {
                    result: Ok(Value::Null),
                    thrown: None,
                }
            });
            let cancel_state = handle.state.clone();
            match self.enqueue(wrapped) {
                EnqueueStatus::Queued => {
                    self.grow_for_queue();
                }
                EnqueueStatus::WallExpired => {
                    // N-8: wall-clock expired while queue was at capacity; fail the
                    // unqueued task cleanly without exceeding `queue_cap`.
                    let msg = crate::budget::active_wall_message()
                        .unwrap_or_else(|| "wall-clock limit exceeded".to_string());
                    {
                        let mut r = cancel_state
                            .result
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        *r = Some(TaskOutcome {
                            result: Err(msg),
                            thrown: None,
                        });
                        cancel_state.cv.notify_all();
                    }
                    task_finished(&self.inner);
                }
                EnqueueStatus::MemLimitExceeded(cap_mb) => {
                    // V7: spawn-storm exceeded `runtime.memory_limit_mb` while
                    // backpressured; fail the unqueued task cleanly with the
                    // catchable OOM diagnostic instead of growing memory unboundedly.
                    let msg = format!(
                        "out of memory: script exceeded memory_limit_mb ({})",
                        cap_mb
                    );
                    {
                        let mut r = cancel_state
                            .result
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        *r = Some(TaskOutcome {
                            result: Err(msg),
                            thrown: None,
                        });
                        cancel_state.cv.notify_all();
                    }
                    task_finished(&self.inner);
                }
            }
            handle
        }
    }

    /// Queue a job, applying backpressure when the queue is at its bound
    /// (audit A-3) OR when live heap approaches `runtime.memory_limit_mb`
    /// (V7: spawn-storm memory backpressure).
    ///
    /// When `runtime.memory_limit_mb` is active:
    /// - Effective queue depth is bounded proportionally to the memory cap so a
    ///   spawn storm cannot park thousands of closures in RAM ahead of workers.
    /// - Above the 75% soft watermark, the producer parks briefly so in-flight
    ///   workers can finish and release temporary allocations before admitting
    ///   more tasks.
    /// - If live memory still exceeds 100% of `cap_bytes` after backpressure,
    ///   returns `EnqueueStatus::MemLimitExceeded(cap_mb)` so the task fails
    ///   cleanly with the catchable OOM diagnostic.
    #[cfg(not(target_arch = "wasm32"))]
    fn enqueue(&self, job: Job) -> EnqueueStatus {
        let mut job = Some(job);
        let mem_cap_mb = crate::budget::active_mem_cap_mb();
        let mem_cap_bytes =
            (mem_cap_mb > 0).then(|| (mem_cap_mb as usize).saturating_mul(1024 * 1024));
        let effective_queue_cap = match mem_cap_mb {
            mb if mb > 0 => self
                .inner
                .queue_cap
                .min((mb as usize).saturating_mul(2).max(16)),
            _ => self.inner.queue_cap,
        };

        // Fast path (`GC-03`): reserve capacity atomically and push to the
        // worker's own LIFO shard (or round-robin shard for external callers)
        // without contending on the single global queue mutex.
        let try_fast_push = |job_slot: &mut Option<Job>| -> bool {
            let mut cur = self.inner.queued_total.load(Ordering::Acquire);
            loop {
                if cur >= effective_queue_cap {
                    return false;
                }
                match self.inner.queued_total.compare_exchange_weak(
                    cur,
                    cur + 1,
                    Ordering::SeqCst,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
            let target_slot = CURRENT_POOL
                .try_with(|p| {
                    let same = p
                        .borrow()
                        .as_ref()
                        .is_some_and(|arc| Arc::ptr_eq(arc, &self.inner));
                    if same {
                        let s = CURRENT_WORKER_SLOT.with(|c| c.get());
                        (s < WORK_QUEUE_SHARDS).then_some(s)
                    } else {
                        None
                    }
                })
                .ok()
                .flatten()
                .unwrap_or_else(|| {
                    self.inner.next_push_slot.fetch_add(1, Ordering::Relaxed)
                        & (WORK_QUEUE_SHARDS - 1)
                });
            let shard = &self.inner.local_queues[target_slot];
            {
                let mut dq = shard.deque.lock().unwrap_or_else(|e| e.into_inner());
                dq.push_back(job_slot.take().expect("job"));
                shard.len.fetch_add(1, Ordering::Release);
            }
            // Dekker SeqCst pair with `idle_waiters`: guarantees zero lost wakeups.
            self.inner.ready_total.fetch_add(1, Ordering::SeqCst);
            if self.inner.idle_waiters.load(Ordering::SeqCst) > 0 {
                let _g = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
                self.inner.cv.notify_one();
            }
            true
        };

        // V7: check memory watermark before fast-path enqueue when a heap cap is armed.
        if let Some(cap_bytes) = mem_cap_bytes {
            let soft_watermark = cap_bytes.saturating_mul(3) / 4;
            let live = crate::value::gc::cached_memory_usage_bytes();
            if live < soft_watermark && try_fast_push(&mut job) {
                return EnqueueStatus::Queued;
            }
        } else if try_fast_push(&mut job) {
            return EnqueueStatus::Queued;
        }

        self.grow_for_queue();
        struct SpaceWaitGuard<'a>(&'a AtomicUsize);
        impl Drop for SpaceWaitGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let mut q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
        self.inner.space_waiters.fetch_add(1, Ordering::SeqCst);
        let _space_guard = SpaceWaitGuard(&self.inner.space_waiters);
        let mut sliced = false;
        let mut mem_wait_rounds = 0u32;
        loop {
            if crate::budget::active_wall_exceeded() {
                return EnqueueStatus::WallExpired;
            }
            let mem_pressure = if let Some(cap_bytes) = mem_cap_bytes {
                let soft_watermark = cap_bytes.saturating_mul(3) / 4;
                let est = crate::value::gc::cached_memory_usage_bytes();
                if est >= soft_watermark {
                    // Drop queue lock briefly while rescanning memory so workers
                    // can keep draining tasks and releasing buffers.
                    drop(q);
                    let live = crate::value::gc::live_memory_for_alloc(0, cap_bytes);
                    q = self.inner.queue.lock().unwrap_or_else(|e| e.into_inner());
                    if live > cap_bytes
                        && (self.inner.queued_total.load(Ordering::SeqCst) == 0
                            || mem_wait_rounds >= 10)
                    {
                        return EnqueueStatus::MemLimitExceeded(mem_cap_mb);
                    }
                    live >= soft_watermark && mem_wait_rounds < 10
                } else {
                    false
                }
            } else {
                false
            };

            let cur_q = self.inner.queued_total.load(Ordering::SeqCst);
            if cur_q < effective_queue_cap
                && !mem_pressure
                && self
                    .inner
                    .queued_total
                    .compare_exchange(cur_q, cur_q + 1, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
            {
                break;
            }

            if mem_pressure {
                mem_wait_rounds += 1;
                let (guard, _timeout) = self
                    .inner
                    .space_cv
                    .wait_timeout(q, std::time::Duration::from_millis(15))
                    .unwrap_or_else(|e| e.into_inner());
                q = guard;
            } else if !sliced && !crate::budget::active_wall_armed() {
                // Re-check once after registering `space_waiters` to close lost-wakeup window.
                if self.inner.queued_total.load(Ordering::SeqCst) < effective_queue_cap {
                    continue;
                }
                q = self
                    .inner
                    .space_cv
                    .wait(q)
                    .unwrap_or_else(|e| e.into_inner());
            } else {
                sliced = true;
                if crate::budget::active_wall_exceeded() {
                    // Wall-clock already expired; do not push past `queue_cap` (N-8).
                    return EnqueueStatus::WallExpired;
                }
                let (guard, _timeout) = self
                    .inner
                    .space_cv
                    .wait_timeout(q, std::time::Duration::from_millis(50))
                    .unwrap_or_else(|e| e.into_inner());
                q = guard;
            }
        }
        q.push_back(job.take().expect("job"));
        self.inner.ready_total.fetch_add(1, Ordering::SeqCst);
        drop(q);
        self.inner.cv.notify_one();
        EnqueueStatus::Queued
    }

    /// Grow the pool so every outstanding job has a worker (audit A-3). A
    /// worker inside a job may block for an unbounded time
    /// (recv/join/mutex/sleep), so a queued job can starve behind blocked ones.
    /// The invariant that guarantees progress is `alive >= busy + queued`,
    /// because every queued job might block once it starts. Adding one worker
    /// per spawn is not enough: with 20 workers all blocked and 7 jobs queued,
    /// that extra worker just picks up another blocking job and leaves the last
    /// one queued forever.
    ///
    /// Lock order is `queue` before `workers` (see SchedInner), so the queue
    /// length is read first and its lock released.
    #[cfg(not(target_arch = "wasm32"))]
    fn grow_for_queue(&self) {
        let queued = self.inner.queued_total.load(Ordering::Acquire);
        if queued == 0 {
            return;
        }
        let busy = self.inner.busy_count.load(Ordering::Acquire);
        let alive = self.inner.workers.lock().unwrap().alive;
        let available = alive.saturating_sub(busy);
        if queued > available {
            let needed = busy.saturating_add(queued);
            let missing = needed.saturating_sub(alive);
            let room = self.inner.max_workers.saturating_sub(alive);
            for _ in 0..missing.min(room) {
                Scheduler::spawn_worker(&self.inner, self.inner.base);
            }
        }
    }

    pub fn live_tasks(&self) -> usize {
        self.inner.live.load(Ordering::SeqCst)
    }

    /// Jobs waiting in the ready queue (diagnostic; used by tests).
    pub fn queued_jobs(&self) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.inner.queued_total.load(Ordering::SeqCst)
        }
        #[cfg(target_arch = "wasm32")]
        {
            0
        }
    }

    /// Worker threads currently alive (diagnostic; used by tests).
    pub fn worker_count(&self) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.inner.workers.lock().unwrap().alive
        }
        #[cfg(target_arch = "wasm32")]
        {
            1
        }
    }

    /// Configured ceiling for grow-on-demand workers.
    pub fn max_workers(&self) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.inner.max_workers
        }
        #[cfg(target_arch = "wasm32")]
        {
            1
        }
    }

    /// Configured bound on queued jobs.
    pub fn queue_cap(&self) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.inner.queue_cap
        }
        #[cfg(target_arch = "wasm32")]
        {
            0
        }
    }

    /// Has [`Scheduler::shutdown`] run on this pool?
    pub fn is_stopped(&self) -> bool {
        self.inner.stopping.load(Ordering::SeqCst)
    }

    /// Wait until no spawned task is running, or until `timeout` elapses.
    /// Returns the number of tasks still running when the wait ended (0 on a
    /// clean drain). Parks on a condvar, so it does not spin.
    ///
    /// Used at program exit (audit A-3): a program whose `main` returns while
    /// tasks are still running used to lose their output to process teardown.
    pub fn drain(&self, timeout: std::time::Duration) -> usize {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = timeout;
            self.live_tasks()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.inner.live.load(Ordering::SeqCst) == 0 {
                return 0;
            }
            struct DrainDec<'a>(&'a AtomicUsize);
            impl Drop for DrainDec<'_> {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            self.inner.drain_waiters.fetch_add(1, Ordering::SeqCst);
            let _waiter_guard = DrainDec(&self.inner.drain_waiters);
            let deadline = std::time::Instant::now() + timeout;
            let mut g = self
                .inner
                .drain_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            loop {
                let n = self.inner.live.load(Ordering::SeqCst);
                if n == 0 {
                    return 0;
                }
                let now = std::time::Instant::now();
                if now >= deadline {
                    return n;
                }
                g = self
                    .inner
                    .idle
                    .wait_timeout(g, deadline - now)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        }
    }

    /// Stop the pool and join its worker threads (audit A-3: deterministic
    /// process teardown — no thread is killed mid-write at exit).
    ///
    /// Idempotent. Returns `true` when every worker was joined, `false` when
    /// tasks were still running (a stuck task's thread cannot be joined without
    /// blocking forever, so it is left to the OS as the process exits). The
    /// caller must drain first — the CLI calls `join_tasks_at_exit` and then
    /// this. After a shutdown, [`Scheduler::shared`] starts a fresh pool.
    pub fn shutdown(&self) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            self.inner.stopping.store(true, Ordering::SeqCst);
            true
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let already = self.inner.stopping.swap(true, Ordering::SeqCst);
            // Wake producers, idle workers, drainers and the watchdog.
            self.inner.cv.notify_all();
            self.inner.space_cv.notify_all();
            {
                let _tick = self.inner.watch.lock().unwrap();
                self.inner.watch_cv.notify_all();
            }
            // Synchronize with any concurrent `ensure_started` / `ensure_watchdog`
            // so newly started workers are registered and woken before joining.
            drop(self.inner.start_lock.lock().unwrap());
            drop(self.inner.queue.lock().unwrap());
            self.inner.cv.notify_all();
            {
                let _tick = self.inner.watch.lock().unwrap();
                self.inner.watch_cv.notify_all();
            }
            // Never join a worker that is still inside a job: it may be parked
            // in recv/join/mutex forever, and joining would hang the exit path.
            // (Checked on every call, including a repeat after a failed one.)
            if self.live_tasks() > 0 {
                return false;
            }
            if already {
                return true;
            }
            let handles: Vec<JoinHandle<()>> = {
                let mut h = self.inner.handles.lock().unwrap();
                std::mem::take(&mut *h)
            };
            for h in handles {
                let _ = h.join();
            }
            let wh = self.inner.watchdog_handle.lock().unwrap().take();
            if let Some(h) = wh {
                let _ = h.join();
            }
            true
        }
    }
}

/// How long program exit waits for outstanding tasks by default. A program
/// whose tasks are blocked forever still terminates (with a warning) instead
/// of hanging the host; `SPID3R_TASK_DRAIN_MS` overrides it (`0` disables the
/// wait and restores the old, output-losing teardown).
pub const DEFAULT_DRAIN_MS: u64 = 2000;

/// Configured drain deadline in milliseconds (`SPID3R_TASK_DRAIN_MS`, else
/// `spid3r.task_drain_ms` from `spid3r.ini`, else [`DEFAULT_DRAIN_MS`]).
fn drain_ms() -> u64 {
    std::env::var("SPID3R_TASK_DRAIN_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .or_else(|| {
            crate::config::get("spid3r.task_drain_ms").and_then(|v| v.trim().parse::<u64>().ok())
        })
        .unwrap_or(DEFAULT_DRAIN_MS)
}

/// Wait for outstanding tasks at program exit; returns the number still
/// running after the deadline (0 when everything finished). Never starts a
/// pool: if nothing ever spawned, there is nothing to wait for.
pub fn drain_at_exit() -> usize {
    let Some(sched) = Scheduler::current() else {
        return 0;
    };
    let ms = drain_ms();
    if ms == 0 {
        sched.live_tasks()
    } else {
        sched.drain(std::time::Duration::from_millis(ms))
    }
}

/// Stop the process-wide pool and join its workers. Called once by the CLI
/// after the last program run, so teardown is deterministic (no worker is
/// killed while writing output). Safe to call when no pool was ever started.
pub fn shutdown() {
    if let Some(sched) = Scheduler::current() {
        sched.shutdown();
    }
}

/// Program-exit hook shared by both engines: drain outstanding tasks and, when
/// some are still running after the deadline, say so on stderr instead of
/// silently discarding their work.
pub fn join_tasks_at_exit() -> usize {
    let Some(sched) = Scheduler::current() else {
        return 0;
    };
    let ms = drain_ms();
    let left = if ms == 0 {
        sched.live_tasks()
    } else {
        sched.drain(std::time::Duration::from_millis(ms))
    };
    if left > 0 {
        eprintln!(
            "spid3r: warning: {} task(s) still running after main returned \
             (waited {} ms; set SPID3R_TASK_DRAIN_MS to change)",
            left, ms
        );
    }
    // N4: surface errors from unjoined tasks that threw/failed instead of
    // silently swallowing them at program exit.
    let failed = {
        let mut ft = sched
            .inner
            .failed_tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *ft)
    };
    let mut reported = false;
    for (id, st) in failed {
        if st.joined.load(Ordering::SeqCst) || st.cancelled.load(Ordering::SeqCst) {
            continue;
        }
        let msg = {
            let r = st.result.lock().unwrap_or_else(|e| e.into_inner());
            r.as_ref().and_then(|o| o.result.as_ref().err().cloned())
        };
        if let Some(msg) = msg {
            eprintln!("spid3r: unhandled error in unjoined task #{}: {}", id, msg);
            reported = true;
        }
    }
    if reported {
        let _ = std::io::Write::flush(&mut std::io::stderr());
    }
    left
}

/// Pop one ready job for worker `my_slot`: checks local LIFO queue first, then
/// steals FIFO from peer shards (`GC-03`), then falls back to the global queue.
#[cfg(not(target_arch = "wasm32"))]
#[inline]
fn try_pop_local_or_steal(
    inner: &SchedInner,
    my_slot: usize,
    steal_cursor: &mut usize,
) -> Option<Job> {
    // 1. Own local LIFO shard (cache-hot child tasks).
    let own = &inner.local_queues[my_slot];
    if own.len.load(Ordering::Acquire) > 0 {
        let mut dq = own.deque.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(j) = dq.pop_back() {
            own.len.fetch_sub(1, Ordering::Release);
            return Some(j);
        }
    }
    // 2. Non-blocking cross-worker FIFO steal across the other shards.
    let start = *steal_cursor;
    for step in 1..WORK_QUEUE_SHARDS {
        let idx = (my_slot + start + step) & (WORK_QUEUE_SHARDS - 1);
        let victim = &inner.local_queues[idx];
        if victim.len.load(Ordering::Acquire) > 0 {
            if let Ok(mut dq) = victim.deque.try_lock() {
                if let Some(j) = dq.pop_front() {
                    victim.len.fetch_sub(1, Ordering::Release);
                    *steal_cursor = step;
                    return Some(j);
                }
            }
        }
    }
    None
}

#[cfg(not(target_arch = "wasm32"))]
fn try_steal_blocking(inner: &SchedInner, my_slot: usize) -> Option<Job> {
    for step in 0..WORK_QUEUE_SHARDS {
        let idx = (my_slot + step) & (WORK_QUEUE_SHARDS - 1);
        let victim = &inner.local_queues[idx];
        if victim.len.load(Ordering::Acquire) > 0 {
            let mut dq = victim.deque.lock().unwrap_or_else(|e| e.into_inner());
            let popped = if step == 0 {
                dq.pop_back()
            } else {
                dq.pop_front()
            };
            if let Some(j) = popped {
                victim.len.fetch_sub(1, Ordering::Release);
                return Some(j);
            }
        }
    }
    None
}

#[cfg(not(target_arch = "wasm32"))]
#[inline]
fn on_job_dequeued(inner: &SchedInner) {
    inner.ready_total.fetch_sub(1, Ordering::SeqCst);
    inner.queued_total.fetch_sub(1, Ordering::SeqCst);
    if inner.space_waiters.load(Ordering::SeqCst) > 0 {
        let _g = inner.queue.lock().unwrap_or_else(|e| e.into_inner());
        inner.space_cv.notify_one();
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[inline]
fn trim_worker_tls_pools() {
    crate::value::collections::seq::clear_thread_local_pools();
    crate::value::gc::flush_and_shrink_local_registry();
    crate::native::rt::trim_worker_aot_tls();
    crate::stdlib::trim_json_scratch_buf();
    crate::stdlib::csv::trim_csv_scratch_buf();
    crate::stdlib::net::trim_net_scratch_bufs();
}

/// Worker body (audit A-3 + `GC-03`): take jobs from local LIFO shard / steal
/// FIFO from peers / global queue; trim worker TLS pools after `IDLE_TRIM_AFTER`
/// and when all queues stay empty past `RETIRE_AFTER` and the pool is above its
/// base size, retire so bursts of blocked tasks grow the pool and idle growth
/// shrinks back.
/// Returns when [`Scheduler::shutdown`] sets the stopping flag.
#[cfg(not(target_arch = "wasm32"))]
fn worker_loop(inner: Arc<SchedInner>, base: usize) {
    let my_slot = inner.next_worker_slot.fetch_add(1, Ordering::Relaxed) & (WORK_QUEUE_SHARDS - 1);
    let mut steal_cursor = 0usize;
    let mut trimmed_while_idle = false;
    // Bind this thread to its owning pool so `enter_untimed_park` tracks
    // worker parks per-pool (`R4`) without leaking across isolated pools.
    struct PoolGuard;
    impl Drop for PoolGuard {
        fn drop(&mut self) {
            let _ = CURRENT_POOL.try_with(|c| *c.borrow_mut() = None);
            let _ = CURRENT_WORKER_SLOT.try_with(|c| c.set(usize::MAX));
            clear_error_thrown();
            trim_worker_tls_pools();
        }
    }
    let _ = CURRENT_POOL.try_with(|c| *c.borrow_mut() = Some(inner.clone()));
    let _ = CURRENT_WORKER_SLOT.try_with(|c| c.set(my_slot));
    let _pool_guard = PoolGuard;
    loop {
        if inner.stopping.load(Ordering::SeqCst) {
            inner.workers.lock().unwrap().alive -= 1;
            return;
        }
        let job = if let Some(j) = try_pop_local_or_steal(&inner, my_slot, &mut steal_cursor) {
            on_job_dequeued(&inner);
            Some(j)
        } else {
            let mut q = inner.queue.lock().unwrap();
            loop {
                if inner.stopping.load(Ordering::SeqCst) {
                    inner.workers.lock().unwrap().alive -= 1;
                    return;
                }
                if let Some(j) = q.pop_front() {
                    inner.ready_total.fetch_sub(1, Ordering::SeqCst);
                    inner.queued_total.fetch_sub(1, Ordering::SeqCst);
                    inner.space_cv.notify_one();
                    break Some(j);
                }
                if inner.ready_total.load(Ordering::SeqCst) > 0 {
                    drop(q);
                    if let Some(j) = try_steal_blocking(&inner, my_slot) {
                        on_job_dequeued(&inner);
                        break Some(j);
                    }
                    q = inner.queue.lock().unwrap();
                    continue;
                }
                inner.idle_waiters.fetch_add(1, Ordering::SeqCst);
                // Re-check after advertising `idle_waiters` (Dekker SeqCst pair).
                if inner.stopping.load(Ordering::SeqCst)
                    || inner.ready_total.load(Ordering::SeqCst) > 0
                    || !q.is_empty()
                {
                    inner.idle_waiters.fetch_sub(1, Ordering::SeqCst);
                    continue;
                }
                let wait_dur = if trimmed_while_idle {
                    RETIRE_AFTER.saturating_sub(IDLE_TRIM_AFTER)
                } else {
                    IDLE_TRIM_AFTER
                };
                let (guard, timeout) = inner.cv.wait_timeout(q, wait_dur).unwrap();
                inner.idle_waiters.fetch_sub(1, Ordering::SeqCst);
                q = guard;
                if timeout.timed_out()
                    && q.is_empty()
                    && inner.ready_total.load(Ordering::SeqCst) == 0
                {
                    if inner.stopping.load(Ordering::SeqCst) {
                        inner.workers.lock().unwrap().alive -= 1;
                        return;
                    }
                    if !trimmed_while_idle {
                        // Drop the queue mutex before flushing/trimming worker TLS pools.
                        drop(q);
                        trim_worker_tls_pools();
                        trimmed_while_idle = true;
                        q = inner.queue.lock().unwrap();
                        continue;
                    }
                    let mut w = inner.workers.lock().unwrap();
                    if w.alive > base {
                        w.alive -= 1;
                        break None;
                    }
                }
            }
        };
        match job {
            Some(job) => {
                trimmed_while_idle = false;
                inner.busy_count.fetch_add(1, Ordering::SeqCst);
                let _ = job();
                inner.busy_count.fetch_sub(1, Ordering::SeqCst);
            }
            None => return,
        }
    }
}

/// Stall watchdog (audit A-3). At the worker ceiling, a queued job whose
/// workers are all parked (recv/join/mutex/sleep) can never run: without this
/// report the program would hang with no diagnostic. Samples once per second
/// and reports a stall after `WATCHDOG_STALL_TICKS` consecutive samples where
/// work is queued, every worker is busy, and the pool is at its ceiling.
///
/// It is also the **deadlock detector**: when nothing is queued, no worker is
/// inside a job, no task is live, and some thread is parked in a wait only
/// another task could end (recv/mutex/join — see [`untimed_parked`]), no
/// future event can unblock it. After the same sustained window the process
/// aborts with a diagnostic instead of hanging silently (the same policy as
/// Go's "all goroutines are asleep" fatal error). `SPID3R_DEADLOCK_ABORT=0`
/// downgrades the abort to a warning for embedding hosts that prefer to
/// supervise the wait themselves. Socket waits (`tcp_accept`, `tcp_read`) and
/// `sleep_ms` never register as untimed parks, so an idle server or a long
/// sleep is not mistaken for a deadlock.
#[cfg(not(target_arch = "wasm32"))]
fn watchdog_loop(inner: Arc<SchedInner>) {
    let mut stalled: u32 = 0;
    let mut deadlocked: u32 = 0;
    let mut deadlock_warned = false;
    let mut last_wake_epoch = WAIT_WAKE_EPOCH.load(Ordering::Relaxed);
    loop {
        {
            let tick = inner.watch.lock().unwrap();
            if inner.stopping.load(Ordering::SeqCst) {
                return;
            }
            let (tick, _) = inner
                .watch_cv
                .wait_timeout(tick, WATCHDOG_TICK)
                .unwrap_or_else(|e| e.into_inner());
            drop(tick);
        }
        if inner.stopping.load(Ordering::SeqCst) {
            return;
        }
        let queued = inner.queued_total.load(Ordering::SeqCst);
        let busy = inner.busy_count.load(Ordering::SeqCst);
        let alive = inner.workers.lock().unwrap().alive;
        let at_ceiling = alive >= inner.max_workers;
        if queued > 0 && alive > 0 && busy >= alive && at_ceiling {
            stalled += 1;
            if stalled == WATCHDOG_STALL_TICKS {
                eprintln!(
                    "spid3r: warning: {} task(s) queued but all {} workers are blocked; \
                     queued work cannot run. Join or release the blocked tasks, or raise \
                     SPID3R_MAX_WORKERS (currently {}).",
                    queued, alive, inner.max_workers
                );
            }
        } else {
            stalled = 0;
        }
        // Deadlock (`R4` + `V2`):
        //   - No external socket/I/O watchers (`!io_watchers`): an idle server
        //     waiting for network clients is never deadlocked.
        //   - At least one main/caller thread is parked in an untimed wait
        //     (`recv`/`mutex.lock`/`join`, `untimed > 0`).
        //   - Every non-event-loop/non-timer worker is also parked in an untimed
        //     wait (`non_timer_busy == w_untimed && non_timer_live == w_untimed`).
        //   - If repeating timers (`timer_watchers`) are armed, check `WAIT_WAKE_EPOCH`:
        //     a timer that never sends to a channel, unlocks a mutex, or completes
        //     a joined task makes zero wait-unblocking progress and must NOT
        //     silence the deadlock watchdog (`V2`).
        let untimed = untimed_parked();
        let live = inner.live.load(Ordering::SeqCst);
        let w_untimed = inner.worker_untimed.load(Ordering::SeqCst);
        let io_watchers = crate::stdlib::eventloop::has_io_watchers();
        let timer_watchers = crate::stdlib::eventloop::has_timer_watchers();
        let el_workers = crate::stdlib::eventloop::spawned_loop_runners();
        let timer_cbs = crate::stdlib::eventloop::active_timer_callbacks();
        let non_timer_busy = busy.saturating_sub(el_workers + timer_cbs);
        let non_timer_live = live.saturating_sub(el_workers + timer_cbs);
        let cur_wake_epoch = WAIT_WAKE_EPOCH.load(Ordering::Relaxed);
        let progress_made = cur_wake_epoch != last_wake_epoch;
        if progress_made {
            last_wake_epoch = cur_wake_epoch;
        }
        let workers_stuck = if timer_watchers {
            non_timer_busy == w_untimed && non_timer_live == w_untimed
        } else {
            busy == w_untimed && live == w_untimed
        };
        if queued == 0 && !io_watchers && untimed > 0 && workers_stuck && !progress_made {
            deadlocked += 1;
            if deadlocked == WATCHDOG_DEADLOCK_TICKS {
                let msg = if timer_watchers {
                    format!(
                        "spid3r: fatal: deadlock - {} caller thread(s) and {} worker task(s) \
                         blocked in a channel/mutex/join wait and armed timer(s) made no \
                         wait-unblocking progress; nothing can ever wake them",
                        untimed, w_untimed
                    )
                } else {
                    format!(
                        "spid3r: fatal: deadlock - {} caller thread(s) and {} worker task(s) \
                         blocked in a channel/mutex/join wait and no task, timer, or I/O watcher \
                         can run; nothing can ever wake them",
                        untimed, w_untimed
                    )
                };
                let _ = std::io::Write::flush(&mut std::io::stdout());
                if deadlock_abort_enabled() {
                    eprintln!("{}", msg);
                    let _ = std::io::Write::flush(&mut std::io::stderr());
                    std::process::exit(1);
                }
                if !deadlock_warned {
                    eprintln!("{} (SPID3R_DEADLOCK_ABORT=0: continuing to wait)", msg);
                    let _ = std::io::Write::flush(&mut std::io::stderr());
                    deadlock_warned = true;
                }
                deadlocked = 0;
            }
        } else {
            deadlocked = 0;
        }
    }
}

/// Should a detected deadlock abort the process? Default yes; an embedding
/// host that supervises its own waits sets `SPID3R_DEADLOCK_ABORT=0` or
/// `spid3r.deadlock_abort = false` in `spid3r.ini`.
#[cfg(not(target_arch = "wasm32"))]
fn deadlock_abort_enabled() -> bool {
    if let Ok(v) = std::env::var("SPID3R_DEADLOCK_ABORT") {
        return !v.is_empty() && v != "0";
    }
    crate::config::get("spid3r.deadlock_abort")
        .map(|v| crate::config::schema::parse_bool(&v))
        .unwrap_or(true)
}

/// Read a positive `usize` from the environment, else `spid3r.ini`, else `default`.
#[cfg(not(target_arch = "wasm32"))]
fn env_or_cfg_usize(env_key: &str, cfg_key: &str, default: usize) -> usize {
    std::env::var(env_key)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .or_else(|| {
            crate::config::get(cfg_key)
                .and_then(|v| v.trim().parse::<usize>().ok())
                .filter(|n| *n > 0)
        })
        .unwrap_or(default)
}

/// Sleep for `ms` milliseconds. A Spid3r-level call, not a shell command.
///
/// SEC-V2: when a wall-clock deadline is armed, the sleep is time-sliced
/// (50 ms) and returns the formatted wall-clock error on expiry; without an
/// armed deadline it performs a single sleep as before. Uses `checked_add` so
/// extreme `ms` values (e.g. `i64::MAX`) cannot panic on `Instant` overflow.
pub fn sleep_ms(ms: i64) -> Result<(), String> {
    if ms > 0 {
        #[cfg(not(target_arch = "wasm32"))]
        {
            // A sleeping thread cannot mutate values, so it must not hold a
            // concurrent `gc_collect()` back (see `gc_quiescent`).
            let _blocked = enter_blocked();
            if !crate::budget::active_wall_armed() {
                thread::sleep(std::time::Duration::from_millis(ms as u64));
            } else {
                let deadline = std::time::Instant::now()
                    .checked_add(std::time::Duration::from_millis(ms as u64));
                loop {
                    if let Some(msg) = crate::budget::active_wall_message() {
                        return Err(msg);
                    }
                    let slice = match deadline {
                        Some(dl) => {
                            let now = std::time::Instant::now();
                            if now >= dl {
                                break;
                            }
                            (dl - now).min(std::time::Duration::from_millis(50))
                        }
                        None => std::time::Duration::from_millis(50),
                    };
                    thread::sleep(slice);
                }
            }
        }
    }
    Ok(())
}

/// Monotonic millisecond clock — milliseconds since an arbitrary fixed point
/// early in this process's life. The documented contract (docs/STANDARD_LIBRARY.md:
/// "monotonic millisecond clock, for measuring elapsed time") and every caller
/// want elapsed time that cannot jump: a wall clock steps under NTP, and a
/// fresh CI runner stepping forward mid-test broke `elapsed < N` assertions
/// (observed on macOS arm64). For epoch time use `unix_ms()` / `unix_time()`.
///
/// This is the ONE process-wide monotonic origin: `now()`, `now_ms()`, and
/// `elapsed_ms()` all read it, so any two of them are directly comparable
/// (`now_ms() - now() == 0` at the same instant). Before the unification each
/// builtin initialised its own start instant, which made `now()` disagree with
/// `now_ms()` by however long had elapsed between their first calls.
#[cfg(not(target_arch = "wasm32"))]
fn monotonic_elapsed() -> std::time::Duration {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    start.elapsed()
}

pub fn now_ms() -> i64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        monotonic_elapsed().as_millis() as i64
    }
    #[cfg(target_arch = "wasm32")]
    {
        // No `Instant` in the browser sandbox: a monotonic call counter keeps
        // the value non-decreasing, starting at 0 like the native origin.
        static START_COUNTER: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
        START_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }
}

/// Monotonic microsecond clock sharing the same process-wide origin as `now_ms()` (LB-43).
pub fn now_us() -> i64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        monotonic_elapsed().as_micros().min(i64::MAX as u128) as i64
    }
    #[cfg(target_arch = "wasm32")]
    {
        now_ms().saturating_mul(1_000)
    }
}

/// Monotonic nanosecond clock sharing the same process-wide origin as `now_ms()` (LB-43).
pub fn now_ns() -> i64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        monotonic_elapsed().as_nanos().min(i64::MAX as u128) as i64
    }
    #[cfg(target_arch = "wasm32")]
    {
        now_ms().saturating_mul(1_000_000)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod wall_race_tests {
    use super::*;

    #[test]
    fn waits_fail_after_wall_expiry_without_leaking_lock_or_consuming_channel() {
        // Serialize with `budget::tests` because `WallClock::new` /
        // `ActiveLimitGuard` share the process-global active-wall slot.
        let _serial = crate::budget::tests::LIMIT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Snapshot the prior global limit slot BEFORE `WallClock::new(1)`
        // mutates it so no expired deadline leaks to sibling unit tests.
        let _restore = crate::budget::ActiveLimitGuard::clear_for_test();
        let wc = crate::budget::WallClock::new(1);
        let _guard = crate::budget::ActiveLimitGuard::enter(None, Some(&wc), None);
        thread::sleep(std::time::Duration::from_millis(15));
        assert!(wc.exceeded());

        // 1. MutexData::lock must return wall-clock Err without acquiring/leaking the lock.
        let mu = MutexData::new(Value::Int(7));
        let err = mu.lock().unwrap_err();
        assert!(err.contains("wall-clock limit exceeded"), "{err}");
        // Disarm the wall clock explicitly; locking now must succeed
        // immediately (proving the lock was not leaked).
        {
            let _unarmed = crate::budget::ActiveLimitGuard::clear_for_test();
            assert_eq!(
                match mu.lock().unwrap() {
                    Value::Int(n) => n,
                    _ => -1,
                },
                7
            );
            mu.unlock();
        }

        // 2. ChannelData::recv_checked must return wall-clock Err without popping the item.
        let ch = ChannelData::new();
        ch.send(Value::Int(99));
        let err = ch.recv_checked().unwrap_err();
        assert!(err.contains("wall-clock limit exceeded"), "{err}");
        assert_eq!(
            ch.len(),
            1,
            "expired recv_checked must not drop queued item"
        );

        // 3. TaskHandle::join must return wall-clock Err even if task already completed.
        let state = Arc::new(TaskState {
            result: Mutex::new(Some(TaskOutcome {
                result: Ok(Value::Int(123)),
                thrown: None,
            })),
            cv: Condvar::new(),
            cancelled: AtomicBool::new(false),
            joined: AtomicBool::new(false),
            join_waiters: AtomicUsize::new(0),
        });
        let handle = TaskHandle { id: 1, state };
        let err = handle.join().unwrap_err();
        assert!(err.contains("wall-clock limit exceeded"), "{err}");
        drop(_guard);
    }

    #[test]
    fn mutex_distinct_os_threads_without_task_do_not_false_self_deadlock() {
        let _serial = crate::budget::tests::LIMIT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = crate::budget::ActiveLimitGuard::clear_for_test();
        let mu = Arc::new(MutexData::new(Value::Int(0)));

        // Same thread without CURRENT_TASK must still detect true self-deadlock.
        let _ = mu.lock().unwrap();
        let self_err = mu.lock().unwrap_err();
        assert!(
            self_err.contains("mutex: deadlock"),
            "expected self-deadlock on same thread, got: {self_err}"
        );
        mu.unlock();

        // Concurrent raw OS threads (like http_reactor workers) must contend cleanly
        // without falsely tripping self-deadlock.
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let m = Arc::clone(&mu);
                thread::spawn(move || {
                    for _ in 0..250 {
                        let v = m.lock().expect("distinct OS thread must not self-deadlock");
                        let n = match v {
                            Value::Int(i) => i,
                            _ => panic!("expected int"),
                        };
                        m.set_locked(Value::Int(n + 1));
                        m.unlock();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let final_v = mu.lock().unwrap();
        mu.unlock();
        assert_eq!(
            match final_v {
                Value::Int(i) => i,
                _ => -1,
            },
            1000
        );
    }

    #[test]
    fn p4_4_bounded_spsc_ring_wraparound_and_mpsc_fallback() {
        let _serial = crate::budget::tests::LIMIT_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = crate::budget::ActiveLimitGuard::clear_for_test();
        // 1. Bounded SPSC ring correctness & wraparound.
        let ch = Arc::new(ChannelData::with_capacity(Some(8)));
        assert!(ch.spsc_mode.load(Ordering::Relaxed));
        let prod_ch = Arc::clone(&ch);
        let prod = thread::spawn(move || {
            for i in 0..20_000i64 {
                prod_ch.send_checked(Value::Int(i)).unwrap();
            }
        });
        let mut sum = 0i64;
        for i in 0..20_000i64 {
            match ch.recv_checked().unwrap() {
                Value::Int(v) => {
                    assert_eq!(v, i);
                    sum += v;
                }
                _ => panic!("expected int"),
            }
        }
        prod.join().unwrap();
        assert_eq!(sum, (19_999i64 * 20_000) / 2);
        assert!(ch.spsc_mode.load(Ordering::Relaxed));
        assert!(ch.is_empty());

        // 2. Second producer automatically degrades to MPSC fallback.
        let mpsc_ch = Arc::new(ChannelData::with_capacity(Some(16)));
        let producers: Vec<_> = (0..4)
            .map(|p| {
                let c = Arc::clone(&mpsc_ch);
                thread::spawn(move || {
                    for i in 0..500i64 {
                        c.send_checked(Value::Int(p * 1000 + i)).unwrap();
                    }
                })
            })
            .collect();
        let mut got = 0usize;
        while got < 2000 {
            if let Value::Int(_) = mpsc_ch.recv_checked().unwrap() {
                got += 1;
            }
        }
        for p in producers {
            p.join().unwrap();
        }
        assert!(!mpsc_ch.spsc_mode.load(Ordering::Relaxed));
        assert_eq!(mpsc_ch.len(), 0);

        // 3. Close wakes senders/receivers and try_send respects backpressure.
        let small = Arc::new(ChannelData::with_capacity(Some(2)));
        assert!(small.try_send(Value::Int(1)).unwrap());
        assert!(small.try_send(Value::Int(2)).unwrap());
        assert!(!small.try_send(Value::Int(3)).unwrap());
        let s2 = Arc::clone(&small);
        let waiter = thread::spawn(move || s2.send_checked(Value::Int(4)));
        thread::sleep(std::time::Duration::from_millis(10));
        small.close();
        assert!(waiter.join().unwrap().is_err());
        assert!(small.is_closed());
        assert!(matches!(small.recv_checked().unwrap(), Value::Int(1)));
        assert!(matches!(small.recv_checked().unwrap(), Value::Int(2)));
        assert!(matches!(small.recv_checked().unwrap(), Value::Null));
    }

    #[test]
    fn p4_4_watchdog_shutdown_is_prompt() {
        let sched = Scheduler::start();
        sched.ensure_watchdog();
        let t0 = std::time::Instant::now();
        assert!(sched.shutdown());
        let elapsed = t0.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "watchdog shutdown took {:?} (expected < 200ms)",
            elapsed
        );
    }
}
