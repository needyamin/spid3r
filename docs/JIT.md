# Spid3r Tiered VM & Lazy Tier-1 JIT (`LLVM 23 ORC v2 LLJIT`)

Spid3r's bytecode VM (`spvm`) combines a fast-starting **Tier-0 pre-decoded interpreter** (`Vm::run_decoded_loop`) with a lazy **Tier-1 LLVM 23 ORC v2 LLJIT** compiler (`src/vm/jit.rs` + `src/native/llvm.rs::orc`). Scripts start immediately on Tier-0 with zero LLVM load overhead (`~7.5 ms` CLI cold start) and transparently tier up hot functions and hot loops (**Loop-OSR**) into native machine code while preserving exact semantic parity (`tree == vm == vm-jit == aot`).

![Spid3r Tiered VM Execution: Tier-0 Interpreter, Lazy Tier-1 LLVM 23 ORC v2 LLJIT, Loop-OSR and Exact Deopt](diagrams/jit-architecture.svg)

---

## 1. Quick Start & CLI Flags

Tier-1 ORC v2 LLJIT is enabled in **`auto`** mode by default when built with `--features native` and `LLVM-C` is present at runtime:

```bash
# Default (--jit=auto): Tier-0 start; tiers up hot functions (60,000 calls) & loops (250,000 back-edges)
spid3r run app.matrix

# Explicit eager tier-up: compiles eligible chunks/loops immediately on entry
spid3r run --jit=eager benchmarks/spid3r/jit/loop_osr.matrix

# Disable Tier-1 JIT (pure Tier-0 pre-decoded interpreter)
spid3r run --jit=off app.matrix

# Precompiled v3 .matrixc bytecode also supports --jit
spid3r exec --jit=auto app.matrixc
```

| Flag | Mode | Behavior |
| :--- | :--- | :--- |
| `--jit=auto` / `--jit` | Default | Starts on Tier-0 (zero LLVM load); promotes chunks at `threshold_calls` (`60,000`) or loops at `threshold_osr` (`250,000`). |
| `--jit=eager` | Eager | Compiles eligible chunks and OSR loops immediately (useful for long-running compute scripts or differential testing). |
| `--jit=off` | Off | Never loads `LLVM-C` or compiles native code; runs strictly on Tier-0 `Vm::run_decoded_loop`. |

---

## 2. Configuration (`spid3r.ini` `[jit]`)

Four keys in `src/config/schema.rs` (part of Spid3r's `49` keys across `13` sections) control Tier-1 behavior locally and via `spid3r-control`:

```ini
[jit]
enabled = "auto"          ; off | auto | eager
threshold_calls = 60000   ; function call count before Tier-1 compilation in auto mode
threshold_osr = 250000    ; loop back-edge count before Tier-1 Loop-OSR compilation in auto mode
code_cache_mb = 64        ; maximum resident Tier-1 machine code cache size in MiB
```

CLI flags (`--jit[=off|auto|eager]`) override `spid3r.ini` for the current invocation.

---

## 3. Architecture & Zero-Dependency Design

Tier-1 JIT adds **zero new Cargo dependencies** and **zero new `unsafe` files**:

| Component | File | Role |
| :--- | :--- | :--- |
| **Pre-decoder & PICs** | `src/vm/decode.rs` | Lazily decodes verified 65-opcode `Chunk`s (`OnceLock`) into 16-byte `DecodedInst` streams with `FeedbackVector` hotness counters (`call_count`, `loop_backedges`), 4-entry `FieldPic` / `InvokePic` caches (`PIC_MAX_ENTRIES = 4`), and per-chunk `jit` / `osr_entries` `OnceLock` slots. |
| **Tier-0 Canonical Loop** | `src/vm/mod.rs` | Executes `Vm::run_decoded_loop` with fused superinstructions, frame pooling, dense `i64`/`f64` `VecData` views, and leaf fast paths. |
| **Tier-1 Lowering (0 `unsafe`)** | `src/vm/jit.rs` | Safe Rust bytecode-to-IR lowering (`compile_chunk`, `compile_osr_loop`, `JitDeoptPoint`, `OsrHoistedField`, `MAX_JIT_SLOTS = 48`, `MAX_JIT_ARITY = 8`). |
| **ORC v2 C-API Bridge** | `src/native/llvm.rs::orc` | 21 thin `LLVMOrc*` C-API bindings inside the existing 14-file `unsafe` allowlist, RAII `LLVMOrcResourceTracker` cleanup, and Windows `LoadLibraryW("LLVM-C.dll")` delay-load guard (`is_available()`). |

---

## 4. What Tier-1 Compiles

### Hot Functions (`JIT-1`)
- **Checked integer arithmetic:** `Add`, `Sub`, `Mul` lower through LLVM's `llvm.sadd/ssub/smul.with.overflow.i64` intrinsics so signed 64-bit overflow traps with the exact same diagnostic as Tier-0/Tree.
- **Safe division & modulo:** explicit `div == 0` and `i64::MIN / -1` guards deopt to Tier-0 for exact error spans.
- **Native bitwise & float ops:** inline `&`, `|`, `^`, `<<`, `>>` and `f64` arithmetic/comparisons.
- **Fast equality idioms:** `string(int_val) == "const"` lowers directly via `IntToStrEqConst`.
- **Self-recursion & pure global calls:** self-recursive functions (`fib`, numeric recurrences) emit direct native LLVM calls with recursion depth checks; pure global helpers (`CallGlobal1`) inline via LLVM `cgscc(inline)`.

### Loop-OSR & Speculative Inlining (`JIT-2`)
- **On-Stack Replacement (Loop-OSR):** enters native code directly at hot loop headers — including top-level loops inside `main()` — and re-enters native OSR continuously across safepoint checks.
- **Speculative 0-arg leaf method inlining (`InvokeLocal0`):** when `FeedbackVector` observes a monomorphic receiver `ClassId` for a leaf method (such as `c.bump()`), Tier-1 guards the receiver `ClassId`, hoists the instance field (`OsrHoistedField` / `OsrHoistedInstance`) into a native register across loop iterations, and commits the updated slot atomically on normal exit or deopt.

---

## 5. Exact Deoptimization (`JitDeoptPoint`)

Tier-1 never alters language semantics. Every overflow check, division guard, type/ClassId guard, or safepoint poll references a `JitDeoptPoint` recording the exact bytecode `orig_ip`, live tagged slots, and any hoisted field writebacks.

On any bailout:
1. Native code writes live tagged registers and hoisted instance fields back into the deopt frame buffer and returns a `JitExecResult` deopt code.
2. The VM restores the exact Tier-0 frame state `(orig_ip, slots)` and resumes seamlessly in `Vm::run_decoded_loop`.

Deopt triggers include:
- Signed `i64` overflow, division/modulo by zero, or `i64::MIN / -1`
- Runtime type or `ClassId` guard miss
- `--budget <N>` instruction budget exhaustion
- `WallClock` timeout (`runtime.wall_clock_limit_ms`) or `MemLimit` (`runtime.memory_limit_mb`)
- `--max-call-depth <N>` recursion cap

---

## 6. Security & Auto-Disable Boundary

Tier-1 ORC v2 LLJIT enforces the same security boundaries as Tier-0 (`AGENTS.md` §3):

- **Auto-disabled whenever instrumentation or sandboxing is active:**
  - `--sandbox` or `spid3r.ini` `[security]` restriction
  - `--debug`, `--prof`, `--coverage`, or `--no-opt`
  - `wasm32` (`Spid3r WebAssembly`) or `--no-default-features` builds
  - Absent `LLVM-C.dll` / `libLLVM` at runtime (falls back silently to Tier-0)
- **In-memory verified chunks only:** Tier-1 only compiles already-verified in-memory `DecodedChunk`s (no unverified on-disk JIT code cache).
- **Zero raw OS syscalls:** generated native code never emits direct OS syscalls; any privileged operation routes back through the capability-filtered VM host bridge.
- **Bounded memory:** resident JIT code respects `jit.code_cache_mb` (default `64 MiB`), and dropped chunks free native allocations via RAII `LLVMOrcResourceTracker` (`LLVMOrcResourceTrackerRemove`).

---

## 7. Measured `v1.5.6` Benchmarks (`benchmarks/json/jit-suite.json`)

Measured on Windows 11 (`Intel(R) Core(TM) Ultra 7 265K`, 20 threads), `spid3r 1.5.6`, best of 5 fresh OS processes per workload, startup-subtracted (`spid3r` cold start `7.50 ms`, empty AOT binary `5.16 ms`), with identical verified checksums across every engine:

| Workload | Tier-0 (`--jit=off`) | Tier-1 Auto (`--jit=auto`) | Tier-1 Eager (`--jit=eager`) | YamLLVM AOT | Auto vs Tier-0 | Eager vs Tier-0 |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| **10M Bitwise Mix** (`jit/bitwise_mix.matrix`) | `3291.1 ms` | `703.0 ms` | **`42.3 ms`** | `112.9 ms` | **4.68×** | **77.81×** |
| **20M-iter Loop-OSR** (`jit/loop_osr.matrix`) | `365.0 ms` | `69.2 ms` | **`30.3 ms`** | `12.1 ms` | **5.27×** | **12.06×** |
| **Recursive `fib(30)`** (`jit/recursion.matrix`) | `228.5 ms` | `30.7 ms` | **`22.1 ms`** | `10.5 ms` | **7.45×** | **10.32×** |
| **3M Leaf Methods** (`jit/method_inline.matrix`) | `128.8 ms` | `104.2 ms` | **`15.8 ms`** | `27.0 ms` | **1.24×** | **8.17×** |
| **250K Hot Helper Calls** (`jit/hot_calls.matrix`) | `19.7 ms` | `31.3 ms` | `20.2 ms` | `1.35 ms` | 0.63× | 0.98× |
| **2M Arith Loop** (`arith.matrix`) | `16.3 ms` | `20.2 ms` | `15.4 ms` | `0.98 ms` | 0.81× | 1.06× |
| **Prime Counting `<50K`** (`compute/prime.matrix`) | `5.99 ms` | `7.25 ms` | `21.5 ms` | `2.22 ms` | 0.83× | 0.28× |

### Interpreting Compile Amortization
- Each benchmark spawns a **fresh OS process**, so `--jit=auto` and `--jit=eager` timings include one-time `LLVM-C` loading + ORC JIT compilation (~10–20 ms).
- Short `< 20 ms` scripts (`prime`, `list`, `methods`, `hot_calls`) finish on Tier-0 before JIT compilation pays back in a single process — which is why `--jit=auto` sets balanced thresholds (`60,000` calls / `250,000` OSR back-edges) so short scripts stay fast with zero LLVM startup overhead while multi-million-iteration loops promote early.
- On sustained numeric loops, bitwise kernels, recursion, and monomorphic leaf-method loops, Tier-1 delivers **4.7×–77.8×** speedups over Tier-0 and matches or exceeds AOT on tight register-hoisted loops.

### Reproduce Locally

```bash
cargo build --release --features native
python tools/bench/bench_report.py
python tools/bench/bench_report.py --verify-sync
```

See also: [Native AOT Backend (NATIVE.md)](NATIVE.md) · [Bytecode Format (BYTECODE.md)](BYTECODE.md) · [Engine Contract (ENGINE_CONTRACT.md)](ENGINE_CONTRACT.md) · [Interactive Benchmark Report](html/benchmark.html).
