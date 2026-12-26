# Spid3r — Strict Agent Rules & Language Scope Constitution

Project: **Spid3r**, a general-purpose programming language (`.matrix` sources) with a Rust Stage-0 implementation (v1.7.5, LLVM 23.1.0 AOT backend) and a self-hosted compiler (`selfhost/`, `spid3r-self`).
Architecture decisions: `docs/selfhost/SELFHOST.md` (SH-1…SH-8). Removed non-language subsystems: `removed.txt`.

---

## 0. STRICT LANGUAGE SCOPE & ANTI-HALLUCINATION RULES (NON-NEGOTIABLE)

Spid3r follows the **core programming language model of PHP, Python, and Java**: a programming language provides a compiler/runtime, memory & type system, standard library, and developer tooling — **NOT** operating systems, container engines, remote admin servers, custom crypto stacks, or third-party-ecosystem frameworks.

### 0.1 What BELONGS in Spid3r Core (Allowed)

| Category | Allowed in Core (PHP / Python / Java standard) |
| :--- | :--- |
| **Language & Compilers** | Lexer, parser, AST, type checker/semantic pass, generics & monomorphization, lowering, bytecode compiler, VM (Tier-0 decoded interpreter + optional Tier-1 LLVM 23 ORC v2 LLJIT), tree-walk oracle, LLVM AOT backend, WebAssembly (`wasm32`) target, self-hosted compiler (`selfhost/`). |
| **Runtime & Memory** | Deterministic RC + cycle GC, concurrency (`spawn`, channels, mutex, `rwlock`, atomics), zero-GC `IoBuf`/`ArenaSlice`, C FFI (`extern fn`), structured errors (`try`/`catch`, `Result`, `Option`), local `spid3r.ini` configuration & capability filters (`--sandbox`, `Engine::deny`). |
| **Standard Library (`stdlib/`, `src/stdlib/`)** | Core data structures, math, strings, Unicode, datetime/IANA tz, regex, binary I/O (`crc32c`, endian reads/writes), filesystem/paths (incl. `file_pread`/`pwrite`/`fdatasync`/`truncate`, `dir_fsync`), OS/process/env, TCP/UDP/HTTP/WebSocket/TLS (incl. `tls_accept_upgrade`, `tcp_read_into`/`write_from`, `poller_*`), JSON/CSV/TOML/YAML/XML/MsgPack/CBOR/Protobuf/compression, SQLite/PostgreSQL/MySQL drivers, SMTP/FTP, testing (`assert`, `mock`, `testkit`), standard hashing (`sha256`, `sha512`, `hmac`, `hkdf`, `pbkdf2`, `argon2`, `bcrypt`, `ed25519`), binary-safe `constant_time_eq`, and OS-vetted `aead_aes256_gcm_{seal,open}` (`--features tls`). |
| **Developer Tooling** | CLI (`run`, `check`, `compile`, `build`, `exec`, `disasm`, `test`, `bench`, `fmt`, `doc`, `lsp`, `repl`, `debug`, `bundle`, `pack`, `unpack`), package manager (`init`, `install`, `add`, `remove`, `tree`, `verify`, `search`, `publish`), `spid3rinfo()`, local `spid3r control` / `spid3r-control` panel, and optional desktop `gui` (`wry`/`tao`). |

### 0.2 What is STRICTLY FORBIDDEN (NOT Part of a Programming Language)

**NEVER add, re-introduce, or propose adding any of the following into the Spid3r language repo** (neither PHP, Python, Java, nor Swift bundle these in their core language):

1. **NO OS Kernels or Bootloaders** (`kernel/`, `Spid3rOS`, bare-metal drivers/schedulers). *The compiler may emit freestanding objects (`--freestanding`), but an OS belongs in a separate repository.*
2. **NO OCI Container Engines or Orchestrators** (`src/oci/`, `src/container/`, Docker clones, Linux namespace/cgroup/overlayfs syscall shims).
3. **NO Remote Management Agents or Admin Daemons** (`src/agent/`, `spid3r agent`, `spid3r admin`, paired-device TCP servers, remote config-push protocols).
4. **NO Heavy Domain Libraries in Core `stdlib`** — NO Machine Learning (`ml`), NO DataFrames (`dataframe` / pandas clones), NO Redis/NoSQL drivers (`redis`), NO SSH/SFTP wrappers (`ssh`), NO ORMs, NO game engines, NO AI/blockchain SDKs. *Like `scikit-learn`, `pandas`, `redis-py`, `paramiko` (Python), `predis`/`Laravel` (PHP), or Maven libs (Java), these belong in **external packages** installed via `spid3r add` / `spider.toml`.*
5. **NO Unvetted Hand-Rolled Cryptography** (`src/crypto/`, custom ChaCha20, Poly1305, AES, TLS, PAKE, or key-exchange protocols). Use OS/vetted libraries (`native-tls`) for encrypted transport. *Documented exception (audit `DOC-01`/`PKG-07`, `docs/SECURITY.md` § "Hand-rolled cryptography"): the existing in-tree Ed25519 (`src/pkg/ed25519.rs`), Argon2id (`src/stdlib/argon2.rs`), bcrypt (`src/stdlib/bcrypt.rs`) and the standard hash/HMAC/KDF natives allowed in §0.1 are retained, verified against RFC vectors, and have **not** undergone an external third-party audit (`R12.1` open); do not add new hand-rolled primitives and do not treat these as side-channel-hardened.*
6. **NO Embedded WASM or Native Plugin Hosts** (`src/plugin/`, `wasmi` inside the CLI). External CLI tools use `spidr-<name>` on `PATH`; Rust hosts use `spid3r_lang::embed::Engine`; native libraries use `extern fn` (FFI).
7. **NO Unrequested Scope Creep** — Do not invent new CLI subcommands, Cargo features, `spid3r.ini` keys, or stdlib modules unless the owner explicitly asks for them **and** they pass the test: *"Does PHP, Python, or Java put this in the core language?"*
8. **NO New OS-Specific PAL Bindings or Database-Engine Internals (`YamOS` / `YSBASE` Boundary — Permanent Rule):** Freeze adding new YamOS-only `yam_pal_*` bindings or OS-specific builtins to `spid3r` core (existing `§0.4` contracts stay protected; `yamos.matrix` is migrated to `YamOS/stdlib/yamos.matrix` and all new YamOS PAL APIs belong in `YamOS` or an external package). NEVER add `YSBASE` / database-engine internals (B-trees, WAL, MVCC, page cache, SQL query engines, Redis/RESP or `pgwire` servers) to `spid3r`. See `.agents/rules/core-language-independence.md`.

### 0.3 Strict Anti-Hallucination Rules (Mandatory for Every AI Agent)

1. **Verify before claiming:** Never invent or assume file paths, function names, CLI flags, stdlib modules, config keys, or counts. Read the actual file or run the command first.
2. **Respect `removed.txt`:** Never cite, import, or recommend any removed subsystem (`kernel`, `oci`, `container`, `agent`, `admin`, `crypto`, `plugin`, `plugins-wasm`, `wasmi`, `redis`, `ml`, `dataframe`, `ssh`) as if it exists.
3. **Use real, current numbers (verify if changed):**
   - `30` embedded `.matrix` stdlib modules (`stdlib/`, all portable & precompiled)
   - `344` built-in native stdlib functions (`src/stdlib/`)
   - `49` `spid3r.ini` schema keys across `13` sections (`src/config/schema.rs`)
   - `4` optional Cargo features: `gui`, `native`, `tls`, `jit-x86` (zero external deps with `--no-default-features` or `--no-default-features --features jit-x86`)
   - `136` frozen selfhost corpus programs (`137` files in `selfhost/corpus/MANIFEST.sha256`)
4. **No fake passes, no silent stubs:** Never mark a task/test as passing without running it. Never write fake/stub implementations to satisfy a test. If something fails or is blocked, report it honestly (`FAIL` / `OPEN`) and stop.
5. **No unrequested architectural changes:** If a requested fix seems to require adding a forbidden component from §0.2, adding a new Cargo dependency, or changing the language grammar/ABI, **STOP and ask the owner first**.

### 0.4 Protected YamOS Compiler Target, VM/JIT & Selfhost Surface (NEVER REMOVE OR BREAK)

Spid3r provides official cross-compilation, runtime PAL hooks, `SEC-B` signing verification, and zero-dep `W^X` Tier-1 JIT support for the sibling **YamOS** repository (`C:\Users\needyamin\OneDrive\Desktop\YamOS`). These are **compiler target / toolchain / runtime features** permitted under §0.2 #1 (not an embedded OS kernel) and MUST NEVER be deleted, stripped, broken, or treated as out-of-scope during Spid3r language work (detailed file/symbol ledger in `.agents/rules/yamos-protected-surface.md`):

1. **YamOS Target Triple & Ring-0 `--profile=kernel` (`3819ef846a9c25281c10495080299e8dd5774b8f`):**
   - `x86_64-unknown-yamos` sysroot linker & object emission in `src/native/{llvm.rs,link.rs}`, `selfhost/link.matrix`, `src/cli.rs`, `src/semantic/mod.rs`, `src/native/ir.rs` (`EmitProfile::Kernel`, `--profile=kernel`, `validate_kernel_ast`, `build_kernel_module`, `-mno-red-zone -mcmodel=kernel -mno-sse`), tested by `tests/native/freestanding_cross.rs` (`yamos_p2_kernel_profile_and_target_tests`).
2. **YamOS Runtime/Security/DB APIs:** `yamos.matrix` migrated to `YamOS/stdlib/yamos.matrix` in v1.7.5 (resolved automatically from `./stdlib/yamos.matrix` by Stage 0 & Stage 1; full symbol ledger in `.agents/rules/yamos-protected-surface.md`). Protected inside `spid3r`: `spid3r_on_memory_pressure`/`spid3r_set_os_pressure_hook` (`src/native/rt.rs`), 2 MiB `SuperSlab` + 512B Card-Table/SATB `collect_full` (`src/value/gc.rs`), `IoBuf`/`ArenaSlice`/`gc_stats` (`src/value/mod.rs`, `src/stdlib/mod.rs`), and `yamring_rt` + `yamring_*` (`src/stdlib/net.rs`, `src/semantic/mod.rs`, `src/stdlib/mod.rs`, `src/embed.rs`, `src/stdlib/fs_policy.rs`, `selfhost/semantic.matrix`). **Freeze:** do not add new YamOS-only `yam_pal_*` bindings to `spid3r` core (`§0.2 #8`).
3. **Standalone OS CLI Entry & `#!` Shebang Lexing:** `spid3r_cli_main` (`src/lib.rs`) for multicall `/usr/bin/{spid3r,spvm}`, and line-1 `#!` skip in `src/lexer/mod.rs`.
4. **`SEC-B` Ed25519 + SHA-256 Runtime Pinning:** `YAMOS_RUNTIME_TRUST_PK_HEX`, `spid3r_set_keyring_verify_hook`, `verify_ed25519_with_os_hook` (`src/lib.rs`, wired into `src/stdlib/mod.rs`), `Phase::Corrupt` (`E1800`, exit `4`) in `src/diagnostics/mod.rs`, `verify_sec_b_manifest_info` (`src/cli.rs`), and `SPID3R_RUNTIME_REQUIRE_PIN=1` default for `x86_64-unknown-yamos` (`src/native/link.rs`, `selfhost/link.matrix`).
5. **Zero-Dep Strict `W^X` Tier-1 x86-64 JIT (`jit-x86`):** `jit-x86 = []` in `Cargo.toml`, `src/vm/jit_x86_64.rs`, and `#[cfg(feature = "jit-x86")]` integration in `src/vm/{jit.rs,mod.rs}` & `src/native/llvm.rs` (`RW -> mprotect(RX)` only; `--sandbox` falls back to Tier-0).
6. **Bytecode Self-Host Compiler Entry:** `selfhost/vm_main.matrix` (pure-Spid3r 9-module bytecode self-hosting compiler for YamOS Stage-3 fixed-point bootstrap).
7. **Mandatory Gate on Edits to These Files:** Whenever any change in `spid3r` touches one of the files above, run `python tools/ci/check_unsafe_safety.py`, `cargo check --no-default-features --all-targets`, `cargo test --no-default-features --features jit-x86 --lib vm::jit_x86_64`, `cargo test --features native --test freestanding_cross`, and `cargo test --features native --test ffi` before completing the task.
8. **YamOS 1.1 Phase 5 (YamTunnel) compiler contracts (NEVER REMOVE OR BREAK):** `src/lower/mod.rs` must never spill an `extern fn` callee into a temporary when a call argument needs lowering (the existing constructor exemption in the `Expr::Call` arm must be extended to externs; tracked in `bug.html` BUG-001 — YamOS `yamtunnel.matrix` currently hoists ternary arguments as a workaround). AOT `extern fn` marshalling and the `YamOS/stdlib/yamos.matrix` runtime APIs listed in `.agents/rules/yamos-protected-surface.md` §3 (WireGuard/Docker/PVE/YamFilter PAL bridges, TLS 1.3 client/server, audit, JSON) must keep linking `yamtunnel.elf` with `spid3r build --target x86_64-unknown-yamos --sysroot build/sysroot --release`. `make verify-tunnel` (51/51) is the YamOS-side regression gate.

---

## 1. Current State

- Core toolchain: Stage 0 (`src/`, Rust v1.7.5) + Stage 1/2/3 self-hosted compiler (`selfhost/`, `spid3r-self`, LLVM 23.1.0 AOT).
- Phases 0–9 + 10.2 + 11.1–11.9 closed; `10.1` release workflow awaits owner `workflow_dispatch`/tag.
- Post-Phase 11 work completed: generics (`DP-1`), WS/HTTP/tar fuzzing (`R12.2`), Tracks 1–6 speed parity, local `spid3r.ini` (`45/45` keys) + `spid3r-control.exe`, and removal of the 6 non-language subsystems listed in `removed.txt`.
- Stale ledger rows in `docs/selfhost/SELFHOST.md` are never deleted (append-only ledger; add a correction note instead).
- Never commit untracked build artifacts in `selfhost/` (`main_native.exe`, `llvm_min.exe`, `spid3r_main.o`).
- **No extra root HTML files:** Do not create unrequested root HTML trackers (such as `master_plan.html` or stale `plan.html` files). Keep persistent rules and YamOS compatibility contracts in `AGENTS.md` and `.agents/rules/`.

### 1.1 Retained Architecture Decisions (v1.7.3 Perf & Tiered JIT)

The 5-phase performance & tiered JIT roadmap shipped in `v1.7.3` (**preserve 100% of existing features, semantics, security boundaries, and compatibility**):

- **Zero new Cargo deps & zero new `unsafe` files:** Tier-1 **LLVM 23 ORC v2 LLJIT** uses ~25 thin `LLVMOrc*` bindings inside audited `src/native/llvm.rs`, preserving `--no-default-features` / `wasm32` builds and the 16-file `unsafe` allowlist.
- **CLI & `spid3r.ini` JIT controls:** `--jit[=off|auto|eager]` and `[jit]` keys (`enabled`, `threshold_calls`, `threshold_osr`, `code_cache_mb`) — always auto-disabled under `--sandbox`, `--debug`, `--prof`, `--coverage`, `--no-opt`, `wasm32`, or absent `LLVM-C.dll`.
- **Cross-engine invariants:** Native `BinOp::{BitAnd, BitOr, BitXor, Shl, Shr}` (`SH-2`/`SH-3` mirrored in `selfhost/`), `ThinArcStr` SSO, checked overflow intrinsics with exact `JitDeoptPoint` recovery to Tier-0 `Vm::run_decoded_loop`, and loop-OSR.

---

## 2. Ground Rules (Non-Negotiable, GR-1…GR-4)

1. **No fake implementations, no fake results.** Only claim a step is done when its real verification gate has run and passed on this repository.
2. **No speed claim without benchmark evidence.** Use `tools/bench/phase0_bench.py` (9 warmups / 21 repeats / 2 passes, MAD/median ≤ 5%, two-pass agreement ≤ 3%, startup-subtracted). Tiers: **A** no-regression floors (blocking), **B** measured targets (blocking), **C** stretch (advisory). Never promise numbers.
3. **Engine contract & tiered verification cadence.** The tree interpreter is the semantic oracle (`docs/ENGINE_CONTRACT.md`), and the full engine contract (`tools/ci/gate.sh`, `tools/ci/difftest.sh` ALL MATCH, `cargo fmt --check`, `cargo clippy --all-targets --features native -- -D warnings`, and selfhost Stage 1/2 parity) must hold before final sign-off / commit / release.
   - **Fast loop (automatic during active coding):** Run fast **targeted** checks only (`cargo fmt --check`, targeted `cargo test --features native --test <relevant>` / `--lib <filter>`, debug `cargo check`/`cargo build`, targeted YamOS checks in §0.4 #7 when those files change, doc claim checks, and targeted item repros on `tree`/`vm`/`native`).
   - **Heavy gates & `--release` rebuilds (STRICTLY ON-DEMAND — NEVER AUTO-RUN):** **NEVER** auto-execute heavy repo-wide CI gates (`tools/ci/gate.sh`, `tools/ci/difftest.sh`, full `cargo test`, Stage 1/2 `tools/selfhost/*_parity.sh`) or **`--release` binary rebuilds** (`cargo build --release` / updating `target/release`), whether mid-session or at the end of a coding session. Run them **ONLY** when the user/owner explicitly asks.
   - **Mandatory alert & honesty (GR-1):** When finishing a task, always report plainly which targeted checks ran and end with a clear **note/alert** stating that heavy repo-wide CI gates and/or `target/release` rebuilds (and `git commit`/`git push`) were **not** auto-executed, so the owner can request them if desired. Never claim an unrun gate passed.
4. **Frozen corpus (SH-4).** `selfhost/corpus/` (`136` programs, `137` files, pinned by `MANIFEST.sha256`) is what parity gates run against. Any change requires a ledger entry explaining why + `python tools/selfhost/corpus_manifest.py build && python tools/selfhost/corpus_manifest.py verify`.
5. **Parity is measured against Stage 0 (Rust `spid3r`)**, never from memory. Any lexer/parser/semantic/lower/vm-emission change must be mirrored in `selfhost/*.matrix` (SH-3).
6. **Teeth proof.** Every new parity harness or gate must be broken once, shown RED, restored, and recorded.
7. **Report honestly.** Record negative results, divergences, flakes, and open items plainly.
8. **Mandatory documentation sync (NON-NEGOTIABLE).** `docs/html/doc.html` is the primary official developer documentation. Whenever anything is newly implemented, modified, improved, or removed, ALWAYS update `docs/html/doc.html`, `README.md`, and `SECURITY.md` (when security-relevant) in the same task so documentation always reflects the actual implementation. Keep docs concise, clear, and verified with `node tools/docs/verify_doc_claims.js` and `node tools/docs/verify_dev_snippets.js`.
9. **Fix everything before switching tasks (NON-NEGOTIABLE).** Never switch to another task or advance to the next phase while anything in the current task or test suite is still failing. Diagnose and fix every failure until all checks pass 100%; do not leave broken items behind or brush failures aside to jump ahead. If an external blocker prevents passing, stop and report the exact blocker instead of moving on.

---

## 3. Security Invariants (GR-3, SEC-A…D)

- **Unsafe boundary:** Do not add new `unsafe` outside the 16 audited FFI/host-shim modules (`src/lib.rs` [YamOS keyring hook & `spid3r_cli_main`], `src/native/{ir,link,llvm,rt}.rs`, `src/repl/mod.rs`, `src/runtime_info/mod.rs`, `src/stdlib/{db,entropy,eventloop,file,net,shutdown}.rs`, `src/value/mod.rs`, `src/value/collections/seq.rs`, `src/vm/jit_x86_64.rs` [YamOS `jit-x86` `W^X` backend]), enforced by `tools/ci/check_unsafe_safety.py` in `tools/ci/gate.sh`. Every `unsafe` block requires a written `// SAFETY:` comment.
- **Trust model:** `ptr`/`usize` FFI (`extern fn`) is T5 trusted code. `--sandbox` and `spid3r.ini` `[security]` switches are application-level policy filters for script engines (`tree`/`vm`) only — AOT executables run with full user authority by design (`docs/FFI.md`). Never claim `--sandbox` is an OS kernel sandbox.
- **Tier-1 JIT safety boundary:** Tier-1 ORC v2 LLJIT compiles only verified in-memory `DecodedChunk`s (no unverified disk code cache), emits zero raw OS syscalls (routes privileged calls through the existing capability-filtered VM host bridge), preserves `overflow-checks = true` via LLVM overflow intrinsics, and deopts cleanly to Tier-0 `Vm::run_decoded_loop` at safepoints for `--budget`, `WallClock`, `MemLimit`, `--max-call-depth`, `--sandbox`, and `obs != 0` (debugger/profiler/coverage). All `LLVMOrc*` FFI stays inside audited `src/native/llvm.rs`.
- **Integrity:** `.matrixc` bytecode and `spid3r_lang` staticlibs verify SHA-256 digests (`exit 4` on tamper).
- **No network in compiler:** Compiler operations (`check`, `compile`, `build`, `fmt`, `doc`) perform zero network access.
- **Exit codes:** `0` ok · `1` compile/runtime/config-pin error · `2` usage/driver error (`error[usage]`: unknown command, invalid flags, or missing input file) · `4` corrupt/tampered `.matrixc` or runtime staticlib.

---

## 4. Architecture Cheat-Sheet

```text
Stage 0  spid3r (Rust, src/)             oracle + bootstrap + VM (Tier 0 + lazy Tier-1 ORC v2 LLJIT -> deopt) + tree/REPL/LSP/debug/GUI
Stage 1  spid3r-self   = selfhost/main.matrix built by Stage 0 AOT
Stage 2  spid3r-self-2 = Stage 1 compiling selfhost/main.matrix (bit-identical fixed point)
```

- Selfhost pipeline (`selfhost/main.matrix`): `parse → check → flatten → lower → codegen (LLVM-C) → verify → emit object → link.matrix`.
- Runtime staticlib: `spid3r_lang.lib` (`156` C-ABI exports + `344` stdlib natives; see `docs/selfhost/RUNTIME_ABI.md`).
- Retained in Rust (SH-2): Stage 0 oracle, runtime staticlib, VM, tree interpreter, LSP, GUI, `spid3r-control`, debugger, REPL, WASM target.

---

## 5. Environment (Windows, This Machine)

- **Shell:** PowerShell for general commands; `tools/*.sh` harnesses MUST run via **Git Bash** (`& "C:\Program Files\Git\bin\bash.exe" tools/<script>.sh < /dev/null`). Do not use WSL `bash`.
- **PowerShell 5 UTF-8 trap:** Never use `Get-Content`/`Set-Content` on `.matrix` or `.sh` files (adds BOM / corrupts UTF-8). Use file edit tools.
- **Toolchain:** MSVC BuildTools + Windows SDK + **LLVM-C at `C:/LLVM-23`**.
- **Cargo commands:**
  - `cargo build --features native`
  - `cargo test --features native`
  - `cargo check --no-default-features --all-targets`
  - `cargo fmt --check`
  - `cargo clippy --all-targets --features native -- -D warnings`
  - `node tools/docs/verify_doc_claims.js` and `node tools/docs/verify_dev_snippets.js`
- Never run two `cargo` builds with different feature sets concurrently.
- Known CI flake: `tests/net/phase2_net_limits.rs` (connection reset under parallel load) — isolate, re-run, record; do not "fix" unrelated code.

---

## 6. Writing Selfhost Spid3r (`selfhost/*.matrix`) — Known Traps

- `selfhost/` is one flat module root (`../` imports are rejected).
- All module-level functions flatten into one namespace — prefix private helpers (`chk_`, `cg_`, `fl_`, …) to prevent collisions.
- Keywords (`class`, `catch`, `finally`, …) cannot be identifiers.
- `&` precedence trap: parenthesize `(u & 128) == 0`.
- Strings are immutable and `s[i]` is `O(i)` — build strings via fragment lists + `.join("")`; scan `bytes` for `O(1)` indexing.
- Maps have no delete (rebuild instead). `spawn_process` has no capture (use `exec_capture`). `env()` returns `Option`; `list_dir`/`exe_path` return `Result`.
- NULL C pointers across FFI arrive as `null` (`p == null` is `true`), while non-null `ptr` values use a distinct opaque `Value::Ptr` / `TAG_PTR` tag (passing integers throws `expected pointer`). Use `spid3r_ptr_slot_set` for pointer arrays instead of `int` math.
- Runtime trampolines (`spid3r_*`) are referenced via `LLVMAddFunction`, never declared as `extern fn`.
- LLVM 23 C-API: `LLVMFunctionType` takes 4 args (no ctx), `LLVMArrayType2(elem, count)`, `LLVMPointerTypeInContext(ctx, addrspace)`.

---

## 7. Workflow & Git Rules

1. Read relevant source and docs before editing.
2. Mirror compiler/semantic changes in `selfhost/` (SH-3). During active coding, verify with fast targeted tests + `tree`/`vm`/`native` repros; **never** auto-run slow Stage 1/2 `tools/selfhost/*_parity.sh` scripts unless the owner explicitly asks.
3. **Never auto-execute** heavy repo-wide CI gates (`tools/ci/gate.sh`, `tools/ci/difftest.sh`, full `cargo test`, Stage 1/2 selfhost parity) or `--release` binary rebuilds (`cargo build --release` / `target/release`). Only run them when the owner explicitly asks; otherwise always include a clear note/alert listing what was not run (and whether `target/release` is out of date relative to debug builds).
4. **Never commit, push, force-push, or rewrite history without the owner explicitly asking.** Always ask before committing.
5. **Mimosa hook quirk (`.mimosa/`):** If `git commit` is blocked because a staged filename appears in the command text, stage by parent directory (`git add <dir>/`) and commit without naming the file.

---

## 8. Communication

- Keep responses concise and direct. Lead with results and verification evidence.
- Link referenced files with `file:///` Markdown links.
- When a scope, license, corpus, or target decision needs owner confirmation, stop and ask instead of guessing.
