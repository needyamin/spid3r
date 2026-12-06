# Spid3r Concurrency & Scheduler Model

> **Status:** Production runtime specification verified against [`src/sched/mod.rs`](../src/sched/mod.rs), [`src/stdlib/eventloop.rs`](../src/stdlib/eventloop.rs), [`src/stdlib/net.rs`](../src/stdlib/net.rs), and [`stdlib/http.matrix`](../stdlib/http.matrix).

---

## 1. Execution Model Overview

Spid3r provides **true multi-core OS-thread task parallelism with no Global Interpreter Lock (GIL)** on native targets (`tree`, `vm`, and LLVM `native` AOT), falling back cleanly to inline synchronous execution on single-threaded `wasm32`:

- Two CPU-bound spawned tasks execute simultaneously across distinct OS threads (`spid3r-worker`, `WORKER_STACK_BYTES = 32 MiB`).
- Spawning the first task calls `value::mark_multithreaded()`, permanently transitioning container locking (`FastMutex`) from its lock-free single-threaded fast path into full OS/atomic synchronization before the task executes.

---

## 2. Work-Pool Architecture & Backpressure (`src/sched/mod.rs`)

### 2.1 Pool Sizing & Dynamic Growth
- **Base Pool Size:** `thread::available_parallelism()` (clamped to `[1, max_workers]`).
- **Dynamic Growth on Blocking Waits:** To prevent thread-starvation deadlocks when tasks park in `recv()`, `mutex.lock()`, or `.join()`, enqueueing checks the invariant `alive >= busy + queued`. If queued tasks exceed available idle workers, new workers spawn up to `SPID3R_MAX_WORKERS` (default `DEFAULT_MAX_WORKERS = 256`, configurable via env or `spid3r.max_workers` in `spid3r.ini`).
- **Worker Retirement:** Idle workers above the base parallelism count automatically retire after `RETIRE_AFTER = 10 s`, reclaiming stack/thread resources after burst concurrency subsides.

### 2.2 Bounded Queue & Backpressure
- The shared ready queue is strictly bounded by `SPID3R_QUEUE_CAP` (default `DEFAULT_QUEUE_CAP = 65536`, configurable via env or `spid3r.queue_cap`).
- When the queue reaches capacity, `Scheduler::enqueue` grows the worker pool toward `max_workers` first and then parks producers on `space_cv` until workers pop queued jobs—preventing spawn storms from exhausting process memory.

---

## 3. Synchronization & Communication Primitives

| Primitive | Creation | Semantics & Safety Invariants |
| :--- | :--- | :--- |
| **Tasks (`spawn` / `.join()` / `await`)** | `spawn fn() { ... };` | Runs closure on OS thread pool; returns `TaskHandle` (`status()`, `is_done()`, `cancel()`, `is_cancelled()`, `join()`). `join()` is repeatable (clones stored `TaskOutcome`) and rethrows the original `Value` payload if the task threw (`TaskOutcome::thrown`). |
| **Channels (`channel(cap?)`)** | `channel()` / `channel(n)` | Thread-safe FIFO (`Mutex<ChannelState>` + dual `Condvar`s). `channel()` or `channel(0)` is unbounded; `channel(n)` (`1 <= n <= 16,777,216`) is **bounded** and parks `send(v)` when full until a receiver drains an item (`V9`). `.try_send(v)` returns `true` if queued, `false` if bounded and full, or throws if closed; `.capacity()` returns `n` (`0` when unbounded). `.recv()` parks cleanly (`wait_timeout` in 50 ms cancellation/wall-clock slices) without busy-spinning and wakes immediately on cancellation or `.close()` (returning `null` once buffered items drain); `.send(v)` errors on a closed channel; `.try_recv()`, `.close()`, `.is_closed()`, `.len()`, `.is_empty()`. |
| **Mutexes (`mutex(v)`)** | `mutex(initial)` | Wraps a value in mutual exclusion. Exposes `lock()`, `unlock()`, `set(v)` / `store(v)` (updates scalar or reference state in place if held, or atomically locks/writes/unlocks), **`query(fn(v) { ... })`** (read-only: locks, invokes callback with the current value, returns the callback's result **without** overwriting the mutex contents, and releases even on throw), and **`with(fn(v) { ... })`** (read-modify-write: locks, invokes callback, **replaces** the mutex's stored value with the callback's return value, and releases even on throw). **Warning:** `with()` always overwrites the mutex value with its callback's return value — e.g. `m.with(fn(xs) { return xs.len(); })` replaces a `list` with an `int`! Use `m.query(fn(xs) { return xs.len(); })` for read-only inspection (`spid3r check` warns via `mutex-with-type-mismatch` / `E1401` when a `with()` callback returns a visibly different type). **Non-reentrant:** re-locking a mutex already owned by `current_owner_id()` immediately returns the catchable error `"mutex: deadlock - this task already holds the lock (mutexes are not reentrant)"` rather than self-deadlocking. Held locks track via `MutexGuardToken` and release deterministically when the scope ends, throws, or unwinds. |
| **Atomics (`atomic_int`)** | `atomic_int(init)` | Lock-free `Arc<AtomicI64>` counter for low-overhead atomic integer updates across tasks. |

### 3.1 Shared Mutable State Rule
Lexical closure captures and mutable containers are cell/mutex-synchronized per operation (`AtomicPtr<Value>` / `FastMutex`), guaranteeing **memory safety** (no torn pointers, data corruption, or use-after-free). However, multi-step read-modify-write sequences (`total = total + 1`, `m["n"] = m["n"] + 1`, `xs.push(...)`) are **not atomic** at language level and will race across concurrent tasks unless synchronized with `atomic_int()`, `mutex()`, or `channel()` ([SECURITY.md](SECURITY.md)). `spid3r check` emits the `shared-mutable-capture` lint warning whenever a `spawn` closure directly mutates an unsynchronized captured variable (suppressible with `--allow shared-mutable-capture`).

---

## 4. Deadlock Watchdog & Clean Exit Drain

### 4.1 Untimed vs Timed Parks & Deadlock Detection
The scheduler distinguishes two classes of waiting:
- **Untimed Parks (`enter_untimed_park`):** Waits that **only another Spid3r task can satisfy** (`channel.recv`, `mutex.lock`, `task.join`).
- **Timed / External Parks:** Waits woken by OS timers or external I/O (`sleep_ms`, `tcp_accept*`, `tcp_read`, `tcp_poll`, `event_loop_run`). These **never** increment `UNTIMED_PARKED`, so idle servers never trigger false-positive deadlock aborts.

`watchdog_loop` samples every `WATCHDOG_TICK = 500 ms`:
1. **Worker Ceiling Stall Warning:** After `WATCHDOG_STALL_TICKS = 6` consecutive ticks (`~3 s`) with `queued > 0`, `busy >= alive`, and `alive >= max_workers`, logs an actionable stderr diagnostic naming the queue depth and `SPID3R_MAX_WORKERS`.
2. **Fatal Deadlock Detection:** After `WATCHDOG_DEADLOCK_TICKS = 3` consecutive ticks (`~1.5 s`) with `queued == 0`, no active socket/I/O watchers (`on_readable`/`on_writable`), `untimed > 0` (main/caller thread blocked in `recv`/`mutex.lock`/`join`), every non-timer worker also blocked in an untimed wait, and no wait-unblocking progress (`channel.send`/`close`, `mutex.unlock`, or joined task completion), flushes stdout/stderr and exits with status `1` and diagnostic `"spid3r: fatal: deadlock - ..."`. Armed repeating timers (`every_ms`) that never wake any blocked waiter do **not** silence deadlock detection (`V2`), while legitimate socket servers and timer-driven producers continue running undisturbed. Setting `SPID3R_DEADLOCK_ABORT=0` (or `spid3r.deadlock_abort = false`) downgrades this abort to a one-time warning for custom embedding hosts.

### 4.2 Program Exit Task Drain & Unjoined Task Errors
When `main` returns while background tasks are still running, `join_tasks_at_exit()` waits on `sched.idle` condvar up to `DEFAULT_DRAIN_MS = 2000 ms` (overridable via `SPID3R_TASK_DRAIN_MS` or `spid3r.task_drain_ms`). Remaining unfinished tasks after the deadline emit a warning, any unjoined non-cancelled task that threw or errored is reported on stderr (`spid3r: unhandled error in unjoined task #N: ...`), and `Scheduler::shutdown()` cleanly joins finished worker threads without deadlocking teardown on permanently blocked threads. Note for `stdlib/gen.matrix`: each generator runs in a spawned task; `take()` and `collect()` close their generator (and composed `map`/`filter` pipelines propagate `close()` upstream), whereas a manually iterated generator abandoned early without calling `close(g)` stays parked until process exit and triggers this drain warning.

---

## 5. GC Quiescence & Cooperative STW Protocol (`enter_active` / `enter_blocked`)

Because Spid3r's cycle collector reads `Arc` strong counts without halting OS threads via platform signals:
- Every active engine/task frame holds an `ActiveGuard` (`enter_active()`, incrementing `ACTIVE`).
- Every blocking wait (`recv`, `join`, `mutex.lock`, `sleep_ms`, socket poll/read/accept) drops `ACTIVE` via `BlockedGuard` (`enter_blocked()`), leaving any held `Value`s protected on that thread's stack as external references.
- Routine single-threaded sweeps run immediately when `gc_quiescent()` holds (`ACTIVE == 1`).
- Under sustained multi-threaded cyclic allocation (`ACTIVE > 1`), once live tracked cells cross the high-water watermark (`MT_STW_NEXT`, starting at `32,768` with amortized `2×` backoff), one thread invokes `sched::try_stw_collect` (`GC_STOP_REQUESTED` atomic flag, 25 ms bounded wait). Active threads park cooperatively at their next relaxed-atomic `gc_safepoint_poll()` check, the coordinator sweeps cycles, and all parked threads resume. Acyclic multi-threaded workloads prune dead registry entries without triggering STW pauses.

---

## 6. Event Loop & Concurrent HTTP Server Architecture

- **Kernel Event Loop (`src/stdlib/eventloop.rs`) & Timer Park Semantics (`V3`):** A dedicated OS thread monitors readiness sets (`epoll` on Linux, `kqueue` on macOS, `WSAPoll` on Windows; 2 ms probe fallback on `wasm32`) and dispatches ready socket/timer callbacks onto `Scheduler` with level-triggered disarm-while-dispatching semantics, parking callers under `enter_blocked()`. Every spawned task automatically inherits an active event-loop callback invoker (`on_timer`, `on_readable`, `on_writable`), and timers registered with `on_timer()` are tracked separately from manual `timer_check()` polls so concurrent tasks never steal each other's timer callbacks. Use `sleep_ms(n)` to sleep the calling task directly without entering the event loop, or `after_ms(n)` + `on_timer(...)` + `event_loop_run()` for event-driven timer dispatch.
- **TCP / HTTP Readiness, 1 FD/Socket & Buffer Recycling (`src/stdlib/net.rs`):**
  - Plain TCP/HTTP connections allocate **1 OS file descriptor per socket** (`Conn.writer` is a lazy `OnceLock` that calls `try_clone()` only when a socket upgrades via `ws_accept` / `ws_connect`).
  - `tcp_accept_timeout` and `tcp_poll` use `WSAPoll` / `poll(2)` under `enter_blocked()` to yield CPU and GC quiescence cleanly while waiting for client traffic.
  - Per-connection 4 KiB read/write `BufGuard` buffers recycle across HTTP/1.1 keep-alive requests (capped at a 64 KiB shrink watermark), combined with SWAR `\r\n\r\n` header framing and cached `ThinArcStr` HTTP method/version tokens to keep heap churn bounded under sustained keep-alive load.
- **Multi-Worker `HttpServer` & Idle-Socket Multiplexing (`stdlib/http.matrix`):**
  - `HttpServer.serve(-1)` spawns a configurable accept/worker pool via `opts["workers"]` (default **`4`** for unbounded non-TLS listeners, clamped to `[1, 16]`), with `O(1)` static route table dispatch (`static_routes` / `static_paths`), zero-clone indexed dynamic route/middleware loops, bounded idle/request timeouts, and graceful `drain_ms` shutdown.
  - A single background `tcp_poll` idle multiplexer parks quiet keep-alive and silent/Slowloris sockets (after a short 40 ms fast-handoff window so active pipelined/keep-alive traffic stays on-thread at full speed), releasing OS worker threads back to `Scheduler` so hundreds of idle connections cannot exhaust `SPID3R_MAX_WORKERS = 256`.
