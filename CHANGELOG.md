# Changelog

All notable user-visible and security-relevant changes to the Spid3r language toolchain are documented in this file.

## v1.7.5 (2026-12-26)

### Systems & Binary I/O, Concurrency, Vetted AEAD Crypto, Selfhost Parity & Core Independence
- **General-Purpose Systems & Binary I/O Stdlib (`src/stdlib/`, `src/value/`):**
  - Added positional/durable file I/O natives: `file_open`, `file_pread`, `file_pwrite`, `file_fdatasync`, `file_truncate`, `dir_fsync`, and `file_close`.
  - Added `crc32c`, `bytes` endian read/write helpers, and zero-GC off-heap `IoBuf` / `ArenaSlice` buffer APIs.
- **High-Concurrency I/O Multiplexing, Networking & Synchronization (`src/stdlib/eventloop.rs`, `src/stdlib/net.rs`, `src/sched/mod.rs`):**
  - Added cross-platform `poller_open`, `poller_add`, `poller_mod`, `poller_del`, `poller_wait`, and `poller_close` multiplexing primitives.
  - Added `tcp_read_into` / `tcp_write_from` buffer I/O and server TLS/mTLS upgrade (`tls_accept_upgrade`).
  - Added `rwlock` constructor/methods and extended `atomic_int` CAS/bitwise operations.
- **Vetted Crypto, Security & YamRing Extensions (`src/stdlib/`, `src/embed.rs`):**
  - Added OS-vetted `aead_aes256_gcm_seal` / `aead_aes256_gcm_open` (under `--features tls`) and binary-safe `constant_time_eq`.
  - Added `yamring_submit_pread_iobuf`, `yamring_submit_pwrite_iobuf`, and `yamring_submit_fsync` (`344` total built-in natives).
- **Selfhost Compiler Parity (`selfhost/`):**
  - Mirrored all new v1.7.5 builtins and intrinsics across `selfhost/{semantic,codegen,lower,vmc}.matrix` and synced `docs/selfhost/RUNTIME_ABI.md` and `docs/SECURITY.md`.
- **Core Language Independence & YamOS Decoupling:**
  - Migrated OS-specific `stdlib/yamos.matrix` out of Spid3r core into `YamOS/stdlib/yamos.matrix` (resolved automatically from `./stdlib/yamos.matrix` by Stage 0 and Stage 1). Spid3r core now ships `30` portable, precompiled embedded stdlib modules.
  - Added permanent boundary rules in `AGENTS.md` and `.agents/rules/core-language-independence.md`.
- **Bug Fixes (`BUG-001`..`BUG-004`) & Release Engineering:**
  - Removed the 255-element VM bytecode cap on list literals via chunked `Construct` + `Dup` + `Invoke("append", 1)` + `Pop` (mirrored in `selfhost/vmc.matrix`).
  - Fixed semantic typing of `bytes` indexing (`b[i]`) from `string` to `int` in both Stage 0 (`src/semantic/mod.rs`) and `selfhost/semantic.matrix`.
  - Surfaced PostgreSQL wire v3 `ErrorResponse` `SQLSTATE` (`C`) codes (and `V` severity fallback) in `src/stdlib/postgres.rs`.
  - Enabled zero-extra-FD full-duplex `tcp_read_into` / `tcp_write_from` (plus `tcp_write`, `tcp_write_bytes`, `tcp_shutdown`, `tcp_close`) on plain TCP and UDS sockets via `Arc<TcpStream>` + `write_lock`.
  - Raised the P-5 Windows installer size ceiling (`tools/release/release_selfhost.sh`) from `60 MB` to `64 MB` for the v1.7.5 stdlib natives.
  - Fixed VM `--coverage` (`BUG-001`) to merge line coverage across `spawn`ed tasks, event-loop callbacks, and dynamically imported modules (`src/vm/coverage.rs`, `src/vm/mod.rs`).
  - Enabled bit-reproducible AOT builds (`OBS-001`) with `-Brepro` (Windows MSVC/`lld-link`) and `-Wl,--build-id=sha1` (Linux) in both Stage 0 (`src/native/link.rs`) and Stage 1 (`selfhost/link.matrix`) linkers.
  - Fixed `db.db_connect()` (`BUG-005`) in `stdlib/db.matrix` (and regenerated `stdlib/precompiled_stdlib.bin`) to unwrap and propagate `Result` errors from `db_open` / `pg_connect` / `mysql_connect` instead of wrapping `err(...)` inside `ok(DbConn)`.
  - Fixed `json_parse()` (`BUG-004`) in `src/stdlib/mod.rs` to validate the opening `"` byte before advancing `self.pos`, preventing uncatchable UTF-8 char-boundary panics on malformed multi-byte object keys.
  - Fixed AOT per-module alias scoping (`BUG-002`) in both Stage 0 (`src/native/modules.rs`) and Stage 1 (`selfhost/flatten.matrix`) so different files importing different modules under the same alias never collide and a module imported under multiple aliases shares one instance.
  - Fixed task-owned `mutex`/`rwlock` guard lifetime (`OBS-003`) across `tree`, `vm`, and `native` AOT so explicit `lock()`/`read_lock()`/`write_lock()` remain held across block exits and helper function returns until explicit `unlock` or task exit/abort.
  - Fixed AOT upvalue cell & closure environment leaks (`BUG-003` / `OBS-004`) by switching `UpvalueSlot` to `Arc<UpvalueSlot>`, adding `spid3r_cell_release` (`157` C-ABI exports) and `CompiledFn::env_drop` across Stage 0 (`src/value/mod.rs`, `src/native/rt.rs`, `src/native/ir.rs`) and Stage 1 (`selfhost/codegen.matrix`).

## v1.7.4 (2026-12-25)

### Compiler, Lowering, Tier-1 Loop-OSR, Selfhost Parity & Crypto/KDF Hardening
- **Frontend, Lowering, AOT Precision & Selfhost Parity (`src/`, `selfhost/`):**
  - Exempted local, plain-imported, and selective-imported `extern fn` callees from argument-lowering spills and rejected non-void `extern fn` first-class value reads at check time; silenced false-positive unused-parameter warnings on `extern fn`.
  - Fixed `yield` inside `try`/`catch`/`finally`/`defer`/`match`/`if`, reversed `else if` lowered-condition evaluation, imported/aliased named arguments (`__sel_*` mirroring), labeled `break`/`continue` propagation in value expressions, non-scalar default parameters preserving explicit `null`, and consistent RHS-before-target assignment evaluation order.
  - Restricted AOT/selfhost `fcmp` fast paths to `(float, float)` for exact mixed `int`/`float` comparisons above 2^53; removed `Value::Set` from `spid3r_has` to match `tree`/`vm`; canonicalized `NaN` in `Set`.
  - Synced `fixed_array`, `weak_map`, and `atomic_int` constructors and added `pending_gt` / `parse_type_arg_list` / speculative `try_parse_call_type_args` in `selfhost/parser.matrix`.
- **VM Tier-1 `--jit=auto` Loop-OSR (`src/vm/`):**
  - Added `has_compiled_osr` fast-path gating, batched back-edge checks, fixed `osr_cap` (`threshold_osr.saturating_add(2_000_000)`), short-trip collection guard, and cumulative back-edge nested-loop promotion.
- **Cryptography, KDFs, JWT & Sandbox CLI (`src/stdlib/`, `src/pkg/ed25519.rs`, `stdlib/web.matrix`, `src/cli.rs`):**
  - Tightened `bcrypt_verify` (2-digit cost, no trailing `$` segments, canonical trailing base64 bits, Blowfish/key zeroization).
  - Enforced active memory/budget/wall-clock limits and buffer zeroization across `scrypt`, `argon2`, and `pbkdf2_sha256`; added `bytes` password support in `pbkdf2_sha256` and rejected conflicting `variant`/`mode` in `argon2`.
  - Hardened `ed25519` (`Fe::sub` branchless borrow, fixed-iteration `sc_mul_wide`, zeroized secret buffers; external `R12.1` audit remains open).
  - Measured `jwt_sign`/`jwt_verify` HS256 secret length in UTF-8 bytes and returned `err(...)` on non-string tokens in `jwt_verify`; regenerated `stdlib/precompiled_stdlib.bin`.
  - Documented `--sandbox` default 512 MiB memory cap and 30 s wall-clock deadline in CLI `--help`, `docs/SECURITY.md`, and `docs/html/doc.html`.

### Type System, Multi-File LSP, Tooling & Selfhost Improvements
- **Callable & Tuple Types, Opt-In Strict Mode (`src/ast/mod.rs`, `src/semantic/ty.rs`, `src/parser/mod.rs`, `src/semantic/mod.rs`, `src/cli.rs`, `src/native/link.rs`, `selfhost/`):**
  - Added first-class callable function type annotations `fn(T1, T2) -> R` and structural tuple type annotations `(T1, T2, ...)` with `LetTuple` arity/element checking and `tuple<T>` assignability compatibility.
  - Added opt-in `--strict-types` (`check`, `run`, `compile`, `build`) and top-level `@strict` directive requiring explicit non-`any` type annotations on public functions, classes (public fields & methods), `let`, and `const`; folded `strict_types` into `check` cache keys and skipped bytecode cache under `--strict-types`.
- **Developer Tooling & Registry Parity (`src/lsp/mod.rs`, `src/wasm.rs`, `src/pkg/ops.rs`, `src/cli.rs`, `src/semantic/mod.rs`):**
  - Wired `WorkspaceIndex` across `spid3r lsp` for cross-module `definition`, `references`, `prepareRename`, `rename`, and auto-`import` quickfix code actions.
  - Upgraded `wasm32` `spid3r_check_json` to `semantic::check_file_collect` emitting `diagnostics` and `warnings` arrays with spans, codes, help text, and structured `fix` FixIts.
  - Added `spid3r publish --dry-run` with manifest validation, public API signature diffing against the prior published version, and SemVer breaking-change warnings.
  - Extended `audit_native_registry_tests` to verify `selfhost/{semantic,vmc,lower}.matrix` constructors and runtime natives against Stage-0.
- **VM JIT Default Args, Stdlib Export Cache, Private Mangling & Selfhost Speed (`src/vm/mod.rs`, `src/modules/`, `src/native/`, `selfhost/`):**
  - Supported omitted trailing scalar default arguments in direct function-level Tier-1 JIT (`try_exec_jit_direct`).
  - Added process-wide `RwLock` export signature cache for embedded and shipped disk stdlib modules (with `(len, modified)` stamp invalidation for disk files).
  - Mangled private top-level declarations in plain-imported modules with unique `__priv_<counter>_` prefixes during AOT and selfhost flattening (stripping `__priv_` in `class_display_name`).
  - Added Structure-of-Arrays lexer (`lex_all_soa` / `new_state_soa`), leaf-class receiver devirtualization, GC-safe leaf frame elimination (`cg_finish_v2_frame_ex`), and direct calls for non-escaping zero-capture local closures in `selfhost/`.

## v1.7.3 (2026-12-17)

### Version Bump, Release Pipeline Portability & Security / YamOS Hardening
- **macOS Intel Release Portability (`.github/workflows/release.yml`, `build.rs`):**
  - Switched `x86_64-apple-darwin` release builds to prebuilt `conda-forge` `osx-64` LLVM `23.1.*` binaries via `micromamba` and embedded macOS `-Wl,-rpath` linker search paths in `build.rs`.
- **Security Audit & YamOS Phase 5/7/8 Enhancements (Working Tree Ready):**
  - Incorporates security/audit hardening across VM, GC, networking, serialization, filesystem confinement, and YamOS Phase 5/7/8 stdlib/runtime bindings (`stdlib/yamos.matrix`, `src/value/gc.rs`, `src/stdlib/net.rs`, `docs/SECURITY.md`, `docs/AUDIT_REPORT.md`).

## v1.7.2 (2026-12-15)

### YamGC 3.0, Tier-1 ORC JIT & Cross-Engine Optimizations, 29 Audit Fixes & Modernized Docs
- **Runtime, YamGC 3.0 & Tier-1 ORC v2 LLJIT (`src/vm/`, `src/native/`, `src/value/`, `src/interpreter/`, `src/config/schema.rs`):**
  - Landed Phases 0–6 performance and tiered JIT upgrades: `ThinArcStr` 8-byte SSO / 16-byte `Value` layout, YamGC 3.0 nursery/tenured tuning, Tier-1 LLVM 23 ORC v2 LLJIT with OSR loops, monomorphic leaf/field IC inlining, checked overflow intrinsics, and exact `JitDeoptPoint` side-table fallback (`--jit[=off|auto|eager]`, `[jit]` `spid3r.ini` keys).
- **29 Audited Compiler, Control Panel, CLI Help & Docs Fixes (`src/`, `selfhost/`, `docs/`, `examples/`, `tests/`):**
  - Fixed semantic/type-checker, selfhost oracle/lexer/parser, unified JSON diagnostic envelope (`{"ok":bool,"diagnostics":[...]}`), IEEE-754 NaN comparisons, parser diagnostics, `@decorator` formatting spacing, and `spid3r fmt` line-1 `#!` shebang preservation across Stage-0 and `selfhost/`.
  - Fixed `spid3r control` / `spid3r-control` INI comment/profile preservation, secret round-trip handling, error log tail/clear, audit logging, and Language Workbench argument/file handling.
  - Fixed `spid3r help <cmd>`, `tokens`/`parse`/`version --help`, CLI flag documentation drift, `examples/README.md` + selfhost mainless-library checks, playground lint noise, and synced documentation counts (`31` stdlib modules, `310` natives, `49` `spid3r.ini` keys across `13` sections).
- **Developer Guide & Benchmark Report Refresh (`README.md`, `docs/html/doc.html`, `docs/html/old/doc.html`, `docs/html/benchmark.html`):**
  - Replaced `docs/html/doc.html` with the modernized developer guide (moving the classic reference to `docs/html/old/doc.html`) and updated interactive benchmarks across Spid3r AOT/Selfhost/VM/Tree, Rust, Node.js, PHP, and Python.

## v1.7.1 (2026-12-09)

### Stdlib Expansion (`310` Natives), Native FFI / Self-Host Fixes, Interactive PTY, `fs_watch`, Binary Networking & Async GUI
- **Native FFI & Self-Host Fixes (`src/native/`, `src/semantic/mod.rs`, `src/vm/mod.rs`, `src/interpreter/mod.rs`, `selfhost/`):**
  - Preserved opaque `Value::Ptr` / `TAG_PTR` representation across `tree`, `vm`, `native`, and `selfhost/` (`spid3r_ptr_slot_set`, null checks `p == null`, strict non-integer pointer validation).
  - Fixed AOT `fn` scalar call fallbacks, `void` `extern fn` return checks, aliased `extern fn` linking (`link_name`), object link arguments on MSVC/GNU/Apple toolchains, and string hook dispatch across engines.
- **Interactive Subprocesses, PTY & Filesystem Watcher (`src/stdlib/proc.rs`, `src/stdlib/file.rs`):**
  - Added streaming subprocess handles (`proc_spawn`..`proc_close`) and cross-platform pseudo-terminal support (`pty: true`, `proc_resize`) backed by Windows ConPTY and POSIX PTY (`_NSGetEnviron()` on macOS).
  - Added native recursive filesystem watcher (`fs_watch`, `fs_watch_poll`, `fs_watch_close`, capped at `64` watches) using `ReadDirectoryChangesW` (Windows), `inotify` (Linux), and race-free `kqueue` (macOS/BSD) with ignore globbing and debouncing.
- **Binary Networking, DNS, UDS, HTTP Range & Vetted TLS / Hashing (`src/stdlib/net.rs`, `src/stdlib/kdf.rs`, `src/value/collections/misc.rs`, `stdlib/http.matrix`):**
  - Added `dns_lookup`, `tcp_read_bytes`/`tcp_write_bytes`, `tcp_shutdown`, `tcp_set_nodelay`, `udp_recv_bytes`, `udp_set_timeout`, HTTP Unix domain socket (`unix_socket`), `timeout_ms`, streaming `out_file`, and HTTP `206` / `416` `http_serve_static` range responses.
  - Audited TLS transport options (`min_protocol`, `client_pkcs12`, `tls_peer_cert`), added NIST SHA-384, HMAC-SHA512, RFC 5869 `hkdf_sha256`, and `bytes.zeroize()`.
- **Async GUI IPC, Generators, Scheduler & CI Parity (`src/gui/`, `src/sched/mod.rs`, `src/vm/`, `stdlib/gen.matrix`, `tests/`):**
  - Added bidirectional async GUI IPC (`gui_ipc_handle`), in-memory `gui_blob_put` bridge, `spid3r://app/` `206` range serving, and opt-in capture controls, plus generator/DX improvements and scheduler `live_tasks` race fix.
  - Fixed `--no-default-features` CI test gating across integration suites and macOS `kqueue` / `extern "C"` FFI portability.

## v1.7.0 (2026-12-08)

### Production Stdlib Hardening, Real-Server DB/TLS Interop, SPL Additions & Full-Stack Docker Verification
- **Real-Server Database Drivers & Connection Pooling (`src/stdlib/postgres.rs`, `src/stdlib/mysql.rs`, `stdlib/db.matrix`):**
  - **PostgreSQL 16:** Added `SSLRequest` TLS upgrade (`sslmode=require|prefer|disable` via OS `native-tls`), full Extended Query Protocol (`pg_prepare`, `pg_exec_stmt`, `pg_close_stmt` + `$1..$n` parameter binding), exact `NUMERIC` text preservation, `BYTEA` (`\x...`) binary decoding, and bounded `ErrorResponse` length validation during `SSLRequest`.
  - **MySQL 8.4 & MariaDB 11:** Added `caching_sha2_password` over OS `native-tls` (`ssl=require|prefer|disable`) and binary prepared statements (`COM_STMT_PREPARE`/`EXECUTE`/`CLOSE` with `?` placeholders).
  - **Unified `stdlib/db.matrix`:** Added PDO-style DSN parser (`db_connect`) and thread-safe `DbPool` (`db_pool`) with idle-TTL health verification (`health_check_idle_ms`), dead-connection eviction + 1-shot retry on DB restart/network partition, and `try/catch` slot-leak protection.
- **Networking, Explicit TLS Stream Upgrade & Wire Interop (`src/stdlib/net.rs`, `stdlib/{smtp,ftp,fastcgi}.matrix`):**
  - Added `tls_connect(host, port, opts?)` and `tls_upgrade(tcp_handle, server_name, opts?)` with bidirectional TLS shutdown.
  - Wired SMTP `STARTTLS` (`stdlib/smtp.matrix`, verified vs Mailpit), RFC 4217 FTPS `AUTH TLS` / `PROT P` (`stdlib/ftp.matrix`, verified vs vsftpd), and fixed FastCGI missing `\r\n\r\n` CGI header terminator for multi-chunk `POST` behind Nginx 1.27.
- **Filesystem, Codecs, Compression, Regex & Process Hardening (`src/stdlib/{compress,regex,mod,fs_policy}.rs`, `stdlib/{xml,yaml,toml}.matrix`):**
  - Added multi-entry ZIP support and **`100:1` decompression ratio bomb guards** across `gunzip`, `unzlib`, `inflate`, and `zip_read`.
  - Added **`MAX_DEPTH = 128`** recursion caps in `stdlib/xml`, `stdlib/yaml`, and `stdlib/toml`, plus XML `<!DOCTYPE>`/`<!ENTITY>` XXE rejection.
  - Added Linux detached child background zombie-reaping (`spawn_process(..., { detached: true })` verified across 500 spawns with 0 zombies).
  - Added `fs_stat(path)` with `security.basedir` confinement, `regex_split`, and linear-time PikeVM `regex_captures`.
- **PHP SPL-Inspired Stdlib Additions (`30` modules, `280` natives):**
  - Added `stdlib/errors.matrix` (`Error`, `IoError`, `NetError`, `DbError`, `ValueError`, `TimeoutError`, `ParseError`), `stdlib/fs.matrix` (`FileInfo`, `DirEntry`, `walk_dir`, `glob`), `stdlib/db.matrix` (`DbConn`, `DbPool`), `stdlib/iter.matrix` (`Iterator`, `Countable`, `Serializable`, `JsonSerializable` + lazy combinators), immutable `DateTime`/`Duration` in `stdlib/tz.matrix`, and native containers `weak_map()` and `fixed_array(n[, default])`.
- **Concurrency & VM Correctness Fixes (`src/sched/mod.rs`, `src/vm/mod.rs`, `src/stdlib/mod.rs`, `src/embed.rs`):**
  - Fixed false mutex self-deadlock across non-task OS worker threads (such as multi-worker `http_reactor` Linux `SO_REUSEPORT` epoll threads) by assigning unique odd `THREAD_OWNER_ID`s in `current_owner_id()`.
  - Fixed VM `DecodedOp::IndexSet` self-deadlock on self-referential container writes (`m["self"] = m`, `a[0] = a`) and isolated `embed::Engine::set_script_args` via thread-local `THREAD_SCRIPT_ARGS`.
- **Real-Server Docker Lab, Suitability Scorecard & Head-to-Head Full-Stack Benchmark (`tools/docker/stdlib_lab/`, `.github/workflows/ci.yml`, `benchmarks/json/stdlib-docker-latest.json`):**
  - **100.0 / 100 (`PRODUCTION_READY`, 0 critical failures)** across **39 / 39** real-server checks (`tree`, `vm`, `aot`) and **4 / 4** strict no-swap `64 MiB`/`128 MiB` cgroup & live Postgres restart recovery tests.
  - Full-stack Docker benchmark (`GET /item?name=precision-check` → Postgres 16 parameterized `SELECT` → JSON → `gzip`, `256m` no-swap / `2 vCPU`, 0 errors): **Spid3r AOT `12,508.4 req/s`** (`8.19 MiB` RSS, `3.02 ms` p99) and **Spid3r VM `12,163.5 req/s`** (`10.70 MiB` RSS) vs Node.js (`7,768.1 req/s`, `20.89 MiB`), PHP 8.3-FPM+Nginx (`6,616.1 req/s`, `29.25 MiB`), and Python Uvicorn (`3,980.3 req/s`, `58.81 MiB`).
  - Wired tiered `stdlib-docker-smoke` (`tree,vm` on PR/push) and `stdlib-docker-full-aot` (`tree,vm,aot` on nightly/`workflow_dispatch`) jobs in CI.

## v1.6.0 (2026-12-07)

### HTTP/1.1 Multi-Reactor, YamGC 2.0, Compiler/JIT, Standalone GUI Packagers & DX (`plan2.html` Phases 0–7)
- **Native Multi-Worker HTTP/1.1 Reactor & Java 21 Docker Parity (`src/stdlib/net.rs`, `src/native/{ir,rt}.rs`):**
  - Replaced legacy per-connection worker dispatch with a multi-worker non-blocking `epoll`/`poll`/`WSAPoll` HTTP/1.1 reactor featuring Linux `SO_REUSEPORT` sharding, HTTP pipelining (`opts["pipelining"]`), O(1) static + zero-alloc parameterized routing (`CompiledRouter`), tick-cached `Date:` headers, fused JSON writes (`http_respond_json`), per-worker TLS cache-line isolation, lock-free TLS slab stats, O(k) `AOT_HEAP` rewind, and generic-entry unboxed scalar fast-path dispatch (`OPT-1..OPT-5`).
  - Verified head-to-head in Docker against Java 21 (ActiveJ, Netty, Undertow, Vert.x, Spring Boot) across `--cpus=2/4/8` and `--memory=64m/256m/1g`: **`1,286,146 req/s`** `plaintext KA c128` (**#1 overall**), **`4,117,175 req/s`** `pipe16` (`p99 0.635 ms` **#1 overall**), **`15.45 MiB`** peak load RSS (`12.3×–33.6×` less than Java), **sole survivor at `64 MiB / 2 vCPU`** (`4.27 MiB` peak, `446K` plain / `382K` JSON req/s while 5/5 Java stacks OOMKilled `exit 137`), **`10,746,553`** soak requests with **`0` errors**, and clean bare `debian:trixie-slim` deployment (`0` LLVM/Z3/Rust/Clang libs). Published in `docs/html/benchmark.html` and `benchmarks/json/java-docker-latest.json`.
- **YamGC 2.0 (`src/value/gc.rs`, `src/sched/mod.rs`, `src/budget.rs`):**
  - Acyclic fast-skip (`OutDegree0` scalar containers skip cycle tracking), generational nursery + tenured sharded tracing, cooperative parallel STW tracing, work-stealing sharded scheduler queues (`GC-03`), AOT slab allocator, and serialized in-flight large-allocation reservation (`try_reserve_single_alloc`) closing concurrent spawn-storm TOCTOU overshoots under `runtime.memory_limit_mb`.
- **Compiler Speedups, Escape Analysis & Tier-1 JIT Expansion (`src/native/ir.rs`, `src/vm/jit.rs`):**
  - Fast AOT escape analysis, cached object/link paths, and expanded Tier-1 LLVM 23 ORC v2 LLJIT (multi-arg inlining, direct field IC, loop-invariant guards, Loop-OSR).
- **Standalone Single-Binary GUI Runner & Cross-Platform Native Packagers (`src/gui_main.rs`, `src/bundle.rs`, `src/bundle_fmt.rs`, `src/icon.rs`):**
  - Added LLVM-free `spid3r-gui` host, `spid3r bundle --target desktop --single-file` (PE GUI subsystem, zero console flash, zero `.matrix` source leak, Ed25519 signed payload), pure-Rust Windows PE icon/version patching + NSIS/MSIX, macOS `.app` + `Info.plist` + pure-Rust `.icns`, Linux pure-Rust `.deb` (verified with `dpkg-deb --info`/`-c`) + `AppDir`, Android `.matrixc` bytecode + WebView bridge, and `async invoke` RPC + desktop controls.
- **Developer Experience (`src/diagnostics/mod.rs`, `src/vm/prof_export.rs`, `src/vm/dap.rs`, `src/lsp/mod.rs`, `src/cli.rs`, `stdlib/http.matrix`):**
  - Rich `--error-format=json` labels + `FixIt` suggestions, `--prof=flamegraph|json` standalone interactive HTML/SVG flamegraphs & Chrome Trace JSON, `spid3r debug --dap` JSON-RPC Debug Adapter Protocol + conditional breakpoints, LSP `signatureHelp`/`inlayHint`/`prepareRename`/FixIt quick-fixes, `spid3r init --template <cli|http-api|gui-app|lib>`, `--watch` mode, parallel `spid3r test --jobs --format text|json|junit`, and `stdlib/http.matrix` helpers (`http_json_ok`, `http_json_error`, traversal-safe `http_serve_static` with SHA-256 `ETag`/`304`).

### Security, Concurrency, Compiler & Documentation Hardening Ledger (`plan1.html` Phases 0–7)

| ID | Category | Change | Repo Status | Install Status |
| :--- | :--- | :--- | :--- | :--- |
| `R9-1` | Concurrency / Perf | Per-thread `LocalRegBuf` GC batching (`src/value/gc.rs`), capped VM hotness counter writes (`src/vm/decode.rs`), and zero-alloc `fast.rs` `list.push` (`8`-task VM scaling `0.83× → 6.23×–6.64×`, 960M-push storm `>60 s → 4.36 s`) | Verified (`gc::tests`, soak) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `R9-2` / `R9-9` | Runtime Stability | `.try_with()` on all teardown-reachable TLS, pre-exit TLS cleanup guards, watchdog `JoinHandle` join on shutdown, panic payload extraction (`100/100` `selfhost fmt` & storm soaks) | Verified (`tls_teardown_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `V1` | Security / Semantics | Strict string-to-bool cast (`bool(s)` / `s as bool` parses only trimmed case-insensitive `"true"`/`"false"`, throws on other strings across all engines) | Verified (`plan1_p1_v1_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `V2` | Concurrency / Safety | `WAIT_WAKE_EPOCH` progress tracking + separated `io`/`timer` watcher counts so repeating `every_ms` timers cannot mask deadlocked `recv`/`join`/`mutex` waits | Verified (`plan1_p1_v2_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `V3` | Event Loop / Timers | Installed `eventloop::push_invoker` on all script-engine `spawn_job` sites and separated watched (`on_timer`) vs unwatched (`timer_check`) timers | Verified (`plan1_p1_v3_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `V4` | Security / Output | Added `log_escape(s)` and `ansi_strip(s)` core natives (`268 → 270`), `Lint::UnsanitizedLogOutput` (`E1400`), and `SECURITY.md` output-encoding guidance | Verified (`plan1_p1_v4_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `V5` | Resource Limits | Work-proportional `--budget` charging (**1 step / 4 KiB**) across compression/deflate/zip, JSON, CBOR/MsgPack/PB, regex, hashing/KDF/base64/hex, sort, and large string/`bytes` ops | Verified (`plan1_p2_v5_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `V6` / `V7` | Heap & Spawn Caps | Instantaneous `LIVE_LARGE_BYTES` on `ThinArcStr` (`>= 4 KiB`), `GcTrace::gc_extra_bytes`, 5 ms non-blocking multi-thread rescans, `Scheduler::enqueue` 75% memory watermark backpressure, and `512 MiB` default cap under `--sandbox`/`--untrusted` | Verified (`plan1_p2_v6_v7_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `V8` | Security / Display | Narrowed hidden `__`-key map display filter strictly to known callable operator hooks (`__add__`..`__str__`), keeping user `__`-prefixed data keys visible across all engines | Verified (`plan1_p2_v8_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `R9-3` | Concurrency DX | Added read-only `mutex.query(fn)` across `tree`/`vm`/`native` and `Lint::MutexWithTypeMismatch` (`E1401`) warning when `mutex.with()` overwrites with a mismatched type | Verified (`plan1_p2_r9_3_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `R9-8` | Self-Host Compiler | Streaming 64 KiB chunked `emit_tokens_json` in `selfhost/lexer_json.matrix` (`1M`-line file → 369 MB JSON streamed with exit 0, SHA-256 byte-identical to Rust oracle) | Verified (`plan1_p2_r9_8_*` + 1M-line check) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `V9` | Concurrency | Bounded `channel(n)` (`1 <= n <= 16,777,216`) with blocking backpressure on `send()`, `try_send()`, and `capacity()` | Verified (`plan1_p3_v9_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `V10` | Windows FS Safety | Rejected Windows reserved DOS device filenames (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`) across file and CSV natives | Verified (`plan1_p3_v10_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `V11` | Security / CSV | Added opt-in CSV formula-injection neutralization (`write_csv(..., { "sanitize": true })`) escaping leading `=`, `+`, `-`, `@`, `\t`, `\r` | Verified (`plan1_p3_v10_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `R9-5` / `R9-7` | Containers / GC | Capped `ring_buffer(cap)` at `16,777,216`; added `<= 5 ms` teardown yield window in `gc_collect()` | Verified (`plan1_p3_v10_*`, `stage2_concurrency`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `BUG-37` | Compiler (P1) | Eliminated $O(2^N)$ fluent-chain hang in `type_of`/`chk_type_of` via iterative $O(N)$ method-chain walk in Rust and `selfhost/semantic.matrix` | Verified (`plan1_p3_bug37_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `BUG-42` / `BUG-43` | Semantic Lints | Verified `self` unused-warning parity across Rust + selfhost; exempted library-module `public fn` exports from `Lint::BuiltinShadow` | Verified (`plan1_p3_bug42_bug43_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `LANG-F2` / `F3` | Language / Stdlib | Supported nested value-producing `if ... else ...` in `if`-expression/`match`-arm branches (Rust + `selfhost/`); added `str.byte_len()` | Verified (`plan1_p3_lang_f2_*`, `plan1_p3_v10_*`) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |
| `V12`–`V15`, `R9-4`/`6`, `LANG-F1`/`F4` | Docs & Contracts | Documented Windows NTFS ADS, raw-byte NFC/NFD map keys, static-only erased container annotations, honest `966/6000` TOCTOU race, slice bounds, YamGC v1.2 full tracing, `zip_create` contract, WebView2 local media pattern, truthiness/inheritance/snapshot contracts, and 16-point `install_parity_gate.py` + `fuzz_json`/`fuzz_regex` | Verified (`verify_doc_claims.js` 40/40, `install_parity_gate.py` 16/16) | Verified (`install_parity_gate.py` 16/16, Phase 7 G1–G12) |

## v1.5.6

### Cross-Engine Performance & Tier-1 LLVM 23 ORC v2 LLJIT (`--jit[=off|auto|eager]`)
- **Lazy Tier-1 LLVM 23 ORC v2 LLJIT & Loop-OSR (`src/vm/jit.rs`, `src/native/llvm.rs::orc`):**
  - Added an opt-in/auto-tiered LLVM 23 ORC v2 LLJIT backend for `spid3r run` and `spid3r exec` (`--jit[=off|auto|eager]` and `spid3r.ini` `[jit]` keys: `enabled = auto`, `threshold_calls = 60000`, `threshold_osr = 2000000`, `code_cache_mb = 64` — `49` keys across `13` sections) with **zero new Cargo dependencies** and **zero new `unsafe` files** (`check_unsafe_safety.py` remains at `14` allowlisted files).
  - Supports hot-function compilation, **Loop-OSR** inside arbitrary functions (including `main()` with outer non-scalar locals and continuous re-entry across safepoint slices), speculative monomorphic global function inlining (`CallGlobal1`), speculative monomorphic 0-arg leaf method inlining (`InvokeLocal0` with atomic commit on return and exact rollback on overflow), checked `i64` overflow intrinsics, exact `JitDeoptPoint` slot/IP recovery back to Tier-0, and automatic disablement under `--sandbox`, `--debug`, `--prof`, `--coverage`, `--no-opt`, `wasm32`, or absent `LLVM-C.dll` (via Windows `LoadLibraryW` delay-load guard).
  - Warm steady-state speedups (identical stdout across `tree`/`vm`/`vm-jit`): `fib(30)` **40×** (`240 → 6 ms`), `osr_bump(2M)` **21.3×** (`85 → 4 ms`), `osr_sum(20M)` **12.4×** (`136 → 11 ms`), `osr_eq(2M)` **7.83×** (`47 → 6 ms`), with **zero** CLI cold-start regression (`9.75 ms`).
- **Native AOT & Self-Hosted Compiler Breakthroughs:**
  - Slot-indexed `CompiledInstanceData` with inline `class_id`, shrink-wrapped `FieldSlotIc` + store-to-load forwarding, generalized `spid3r_method_slot` + static devirtualization, loop-capable zero-alloc `leaf_no_frame`, direct static `@__sp_static_globals` slots + leak-free `GlobalCell` (mirrored in `selfhost/codegen.matrix`), direct top-level function calls (`top_direct_fns`), pre-hashed AST map dot-access, unannotated `UList`/`.pop()`/`Value::Bytes` fast paths, and `selfhost/lexer.matrix` / `selfhost/lexer_json.matrix` speedups: `aot.methods` improved **12.4×** (`32.69 → 2.64 ms`), `selfhost.lex` improved **4.90×** (`784.39 → 160.00 ms`), and `selfhost.parse` (`1074.23 ms`) now runs faster than Stage-0 Rust (`1142.03 ms`).
- **Shared Runtime, Tree Oracle & Tier-0 Bytecode VM:**
  - 7-byte inline SSO union inside 8-byte `ThinArcStr` (`size_of::<Value>() == 16` and `size_of::<Option<Value>>() == 16` preserved on `x86_64` and `wasm32`), flat open-addressed `SetData` with zero-alloc `contains_str_bytes`, inline bitwise lowering across Tree/AOT/selfhost, and out-degree-0 scalar GC tracking skips.
  - Slot-indexed `InstanceData` + lock-free `FieldIc`/`MethodIcEntry`, zero-alloc non-escaping `InlineClosure` in `fast.rs`, and contiguous flat `RExpr` arena in the Tree oracle (`tree.closures` **15.6×**, `tree.methods` **3.22×**).
  - Consolidated Tier-0 decoded VM with 4-entry `FieldPic` & `InvokePicSlot`, `FeedbackVector` (`AtomicU32` hotness counters), general zero-frame `exec_leaf_method_0`, guarded dense `VecData::ensure_dense_i64_slice` / `ensure_dense_f64_slice` batched loops (`dense_dot_f64(2M)` = `2.0 ms`), and a fix for a pre-existing pure-leaf poll-limit livelock on >1,024-iteration leaf loops.

## v1.5.5

### Package Manager (`spkm` / `spkm-gui`), Control Panel & Developer Experience
- **Self-hosted Package Manager (`spkm` + `spkm-gui`) bundled across all installers:** Integrated `spkm` CLI and `spkm-gui` desktop GUI into Windows (NSIS & MSIX), macOS, and Linux releases, sharing `spider.toml`, `spider.lock`, `vendor/`, SHA-256, and Ed25519 signature verification with `spkg`.
- **Fluid Control Panel & Package Manager Redesign:** Added instant in-app **Folder Browser** modals to both `spid3r-control` and `spkm-gui`, moved registry catalog + vendor SHA-256 scans off the UI thread with 0 ms client-side search filtering, eliminated Windows console flashes (`CREATE_NO_WINDOW` / `hidden: true, detached: true`), and added clickable **Full Info** portal links (`https://spid3r-spkg.github.io/html/package.html?name=<pkg>&version=<ver>`) to the package inspector sidebar.
- **Control Panel CLI & Headless Linux Parity:** Added `spid3r-control --gui`, `--compile`, `--version`, and `--help`, a **Clear** action in the Logs viewer (`logs_clear`), safer `spkm-gui` project attachment (ignoring install-dir `spider.toml` and queuing clicks during scans), plus opt-in Desktop shortcut creation (Control Panel only) in `install.sh` and NSIS.
- **Performance, CLI `.matrixc` UX & Security Hardening:**
  - `spid3r run <file.matrixc>` now executes precompiled v3 `.matrixc` bytecode directly (honoring `--sandbox`/`--budget`/`--no-opt`/`--prof`/`--coverage`, rejecting `--engine tree`, exiting `4` on tamper), paired with cached span-file deserialization and standalone CLI single-thread `FastMutex` fast paths.
  - Expanded VM `DecodedOp` dispatch (`Call`, `GetGlobal`, `IndexGet`, `IndexSet`/`IndexSetPop`, `Rotate`, `ListPushLocal2`, `ListPushPop`, `ForEachNext`, `Uncapture`, `Len`, `Tuple`/`Matrix` indexing, `Float`/mixed arithmetic, `Dup`, etc.), added a 64-entry zero-upvalue `frame_pool`, multi-arity `exec_pure_leaf_slice`, and monomorphic map caching, and locked `REGION2_MAX_COUNT = 0` in `vm_integrity_guard` (legacy `VM-1` trial-division fingerprint permanently prohibited).
  - Universal rollback-safe `O(N)` linear string append (including multi-part `s = s + a + b + ...` chains) across `tree` (`FastSlots`), `vm` (`StrAppendLocalConst` / `BinOpLocal2Set` / `StrAppendMark`+`StrAppendStep`+`StrAppendFinish` with `pending_str_tx` rollback), and Native AOT (`spid3r_str_build` in-place tail append + 32-slot `AOT_ROPE` ring), plus fast-path capacity checks in `append_string_checked`.
  - Guarded unannotated `(int...) -> int|bool` specialization in both Stage-0 Rust and Stage-1/2 self-hosted (`spid3r-self`) Native AOT (with catchable 1-register recursion-depth guards and dynamic fallback for non-integer calls), lock-free `Vector`/`Matrix` hot indexing in `rt.rs`, and single-thread nested `List`/`Map` + fast scalar/float paths in `json_stringify`.
  - Hardened `security.basedir` to fail-closed on dangling symlinks/junctions and added a non-fatal `note[security]` advisory in `spid3r config validate` when `security.basedir` is set with `security.deny_process = false`.
- **WebAssembly Runtime Naming (`Spid3r WebAssembly (wasm32)`):** Surfaced `Spid3r WebAssembly (wasm32)` / `spid3r-wasm32` in `runtime_info()`, added `wasm32` / `spid3r-wasm` aliases to `BundleTarget::parse`, and preserved `wasm32-unknown-unknown` internally for Rust/Cargo compatibility.
- **Automatic Editor Formatter Recommendation:** Added `.vscode/extensions.json` (generated automatically by `spid3r init` and `spkm init`) recommending `ANSNEWTECH.spid3r-formatter` on VS Code Marketplace and Open VSX when opening `.matrix` / `.mt` workspaces.

### Security & Release Hygiene (Phase 4)
- **`packages.registry` frozen at startup (`N-5`):** `packages.registry` is now a `frozen`, startup-only `spid3r.ini` key and cannot be mutated via script `config_set()`.
- **Filesystem-denied import isolation (`N-6`):** Under `[security] deny_filesystem = true`, disk module resolution fails before reading or parsing any file (embedded stdlib modules remain accessible). Under `--sandbox`, lex/parse errors from imported disk modules redact the real path and offending token text.
- **Native AOT & runtime staticlib TLS (`LB-03`):** Release and PGO `spid3r_lang` staticlib builds now ship with `--features native,tls` enabled by default and link OS TLS libraries (`secur32`/`crypt32`/`ncrypt` on Windows, `Security`/`CoreFoundation` on macOS, `ssl`/`crypto` on Linux). The zero-dependency core remains buildable via `--no-default-features`.
- **Check-vs-VM local cap parity (`N-2`):** `spid3r check` now enforces the 255-local-per-function limit matching the VM compiler.
- **Linear diagnostic rendering (`N-3`):** `spid3r check` renders diagnostics using an in-memory line index and buffered stderr writer (eliminating $O(N^2)$ disk re-reads and line rescans on large single files).
- **Parser control-flow AST height tracking (`N-4`):** `expr_depth` now carries child max-depth accurately across `if`, `match`, `fn`, arrow closures, and blocks.
- **Release hygiene guards (`N-1`):** `tools/release/runtime_artifact.sh` records dynamic `language_version` and accurate `stdlib_natives` (`268`), and `tools/release/release_selfhost.sh` validates Stage-0 `--version` against `Cargo.toml` and refuses dirty git trees in CI or under `SPID3R_REQUIRE_CLEAN_RELEASE=1`.
- **Scheduler, module-load, and bcrypt hardening (`N-8`):** `Scheduler::enqueue` no longer pushes past `queue_cap` on wall-clock expiry; `claim_load` polls wall-clock deadlines; mutex/join condvar waits recover poisoned locks with `into_inner()`; `bcrypt_verify` surfaces wall-clock expiry immediately; `SPID3R_VERIFY_ON_RUN=1` strict vendor verification is documented in `SECURITY.md`.

### Language, Stdlib, Toolchain & Parity Fixes (Phases 1–3 & 5–9)
- **Runtime, VM & AOT parity:** Fixed long-rope slow-fallback handling, boolean coercion on `and`/`or`, IEEE-754 float `/ 0.0` & `% 0.0`, `gc` config/portability, `type_of` returning class names for instances, qualified `new mod.Class(...)`, AOT static import flattening + cache invalidation, and high-resolution clocks (`now_us`/`now_ns`).
- **Diagnostics, syntax & stdlib:** Added `..` range syntax (`range`), unary `~`, `exec_shell`, `json_stringify` (plus pretty-print / `allow_nan`), `join`, `format`, `to_fixed`, `to_sci`, IEEE-754 float bit casts (`float_bits`, `bits_float`, `float32_bits`, `bits_float32`), `round(x, digits)`, single-list `min`/`max`, `list.{sort_by_key,sorted_by_key,unique,isin,factorize}`, `bytes.{utf8,latin1,decode}` & `string.{utf8_bytes,latin1_bytes}`, `http_fetch` redirect following, `write_file*` `{eol, executable}` opts, `spawn_process` `{detached: true}`, and `stdlib/{toml,complex,mathx}` fixes.
- **CLI, GUI, packaging & module resolution:** Added `gui --payload --entry` and built-in HTML fallback, `build --staging` + unified `--embed` external-path rejection + strict `*.matrixc` validation + non-bundled `run_payload()` stub, package `assets/` support, `fmt --exclude` + `.gitignore` support, and `<pkg>/src/` + `studio.json` module resolution.
- **Operator overloading & zero-copy views (`LB-32`, `LB-33`):** Added `__iadd__`..`__imod__`, `__eq__`..`__ge__`, and `__getitem__`/`__setitem__` overloading across tree, VM, native AOT, and selfhost, plus zero-copy strided `list.view(...)` / `view_of(...)` (`list_view`).

## v1.5.1 – v1.5.4 (Security Hardening Behavioral Changes, `N-7`)

The following intentional security-hardening changes are user-visible when upgrading from `v1.5.0`:

- **Expression-chain and value-nesting caps:** Expression chains deeper than `512` levels return a parser diagnostic (`expression chain deeper than 512 levels`), and value display / structural equality / deep-clone walks cap recursion at depth `64` (eliding / returning `false` / sharing the shallow tail past depth `64`) instead of overflowing the host stack.
- **`bcrypt` cost ceiling and `$2x$` rejection:** `bcrypt_hash` and `bcrypt_verify` cap cost at `18` (previously `31`) and reject legacy `$2x$` hashes. Stored hashes with cost `> 18` or `$2x$` prefix fail verification after upgrade.
- **Wall-clock deadlines across blocking primitives:** `sleep_ms`, `mutex.lock`, `join`, and `recv` now surface the wall-clock timeout error promptly when `runtime.wall_clock_limit_ms` (or `--timeout-ms`) is armed.
- **SQLite `db` guard fail-closed rules:** Named-parameter `ATTACH` statements and bracket-quoted schema aliases fail closed in the database security guard by design.
- **Signed `--embed` v2 payloads (`SPID3R_PAYLOAD_TRUST_PK`):** Unsigned `--embed` v1 trailers continue to run only while `SPID3R_PAYLOAD_TRUST_PK` is unset; once `SPID3R_PAYLOAD_TRUST_PK` is configured, embedded launchers fail closed on unsigned or untrusted payloads.
