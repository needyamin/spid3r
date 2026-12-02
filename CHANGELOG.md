# Changelog

All notable user-visible and security-relevant changes to the Spid3r language toolchain are documented in this file.

## v1.5.5

### Package Manager (`spkm` / `spkm-gui`), Control Panel & Developer Experience
- **Self-hosted Package Manager (`spkm` + `spkm-gui`) bundled across all installers:** Integrated `spkm` CLI and `spkm-gui` desktop GUI into Windows (NSIS & MSIX), macOS, and Linux releases, sharing `spider.toml`, `spider.lock`, `vendor/`, SHA-256, and Ed25519 signature verification with `spkg`.
- **Fluid Control Panel & Package Manager Redesign:** Added instant in-app **Folder Browser** modals to both `spid3r-control` and `spkm-gui`, moved registry catalog + vendor SHA-256 scans off the UI thread with 0 ms client-side search filtering, eliminated Windows console flashes (`CREATE_NO_WINDOW` / `hidden: true, detached: true`), and added clickable **Full Info** portal links (`https://spid3r-spkg.github.io/html/package.html?name=<pkg>&version=<ver>`) to the package inspector sidebar.
- **Control Panel CLI & Headless Linux Parity:** Added `spid3r-control --gui`, `--compile`, `--version`, and `--help`, a **Clear** action in the Logs viewer (`logs_clear`), safer `spkm-gui` project attachment (ignoring install-dir `spider.toml` and queuing clicks during scans), plus opt-in Desktop shortcut creation (Control Panel only) in `install.sh` and NSIS.
- **Performance, CLI `.matrixc` UX & Security Hardening:**
  - `spid3r run <file.matrixc>` now executes precompiled v3 `.matrixc` bytecode directly (honoring `--sandbox`/`--budget`/`--no-opt`/`--prof`/`--coverage`, rejecting `--engine tree`, exiting `4` on tamper), paired with cached span-file deserialization and standalone CLI single-thread `FastMutex` fast paths.
  - Expanded VM `DecodedOp` dispatch (`Call`, `GetGlobal`, `IndexGet`, `IndexSet`/`IndexSetPop`, `Rotate`, `ListPushLocal2`, `Dup`, etc.), added a 64-entry zero-upvalue `frame_pool`, multi-arity `exec_pure_leaf_slice`, and monomorphic map caching, and locked `REGION2_MAX_COUNT = 0` in `vm_integrity_guard` (legacy `VM-1` trial-division fingerprint permanently prohibited).
  - Universal `O(N)` linear string append across `tree` (`FastSlots`), `vm` (`StrAppendLocalConst` / `BinOpLocal2Set` / `StrAppendMark`+`StrAppendFinish` across calls), and Native AOT (`spid3r_str_build` in-place tail append), plus fast-path capacity checks in `append_string_checked`.
  - Guarded unannotated `(int...) -> int|bool` specialization in Native AOT (with catchable 1-register recursion-depth guards and dynamic fallback for non-integer calls), lock-free `Vector`/`Matrix` hot indexing in `rt.rs`, and single-thread nested `List`/`Map` fast paths in `json_stringify`.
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
