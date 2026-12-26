# 🛡️ Security Policy

<div align="center">

**A Spid3r script is code, not data.**

By default, `.matrix` / `.mt` programs run with **full user process authority** (files, sockets, child processes, environment) — just like `sh` or `python`. Prefer isolation? Gate it deliberately.

</div>

![Trust boundary: no gate by default, opt-in capability gate via --sandbox, spid3r.ini, or Engine::deny](docs/diagrams/security.svg)


## 📬 Reporting a Vulnerability

> [!IMPORTANT]
> **Do not open a public GitHub issue.** Report vulnerabilities privately via:
>
> - **GitHub Security Advisories:** <https://github.com/needyamin/spid3r/security/advisories/new>
> - **Email:** `needyamin@gmail.com` (subject: `[SECURITY] Spid3r vulnerability report`)

Please include: `spid3r --version` · OS/architecture · a minimal reproducer · expected vs. actual behavior.

## 🎯 Scope & Threat Model

### In Scope

- **Memory safety:** Panics or UB in Stage 0 host, `spvm`, `tree`, **YamGC**, or `spid3r_lang` reachable from `.matrix`/`.mt`.
- **Capability / pin bypass:** Escaping `--sandbox`, `spid3r.ini`, or `Engine::deny` (including `spid3rinfo`, `config_set`, `chdir`, DB natives), or bypassing `SPID3R_INI` config pinning.
- **Hostile inputs & traversal:** Malformed v3 `.matrixc`, `--embed` trailers, JSON/TOML/YAML/XML/MsgPack/CBOR/Protobuf/regex/HTTP/WS/tar frames, or `bundle`/`pack`/`install`/`security.basedir` path traversal.
- **Crypto & supply chain:** Ed25519, bcrypt, PBKDF2, Argon2, SCRAM-SHA-256 / MySQL 8 auth, `SPID3R_REGISTRY_TOKEN` leaks, `spider.lock` / signed metadata bypasses, or `spid3r_lang` staticlib pinning (`exit 4`).
- **GUI host:** Breaking `spid3r://` origin pinning or escaping `spid3r-control` / `spkm-gui` IPC & URL allowlists.

### Out of Scope (By Design)

| Report | Documented Behavior |
| :--- | :--- |
| Script accessed files or network | Scripts run with user authority unless restricted by `--sandbox`, `spid3r.ini`, or `Engine::deny`. |
| AOT binary ignored `--sandbox` | Native AOT binaries (`spid3r build` / `yamc` / `spid3r-self`) and `extern fn` (T5 FFI) run with full user authority ([docs/FFI.md](docs/FFI.md)). |
| Infinite loop / CPU exhaustion | Bound untrusted scripts with `--budget N`, `memory.max_steps`, `runtime.wall_clock_limit_ms`, or OS cgroups/ulimits. |
| Session cookie readable / no CSRF middleware | Web sessions are HMAC-signed (not encrypted); use `SameSite` cookies + Origin/CSRF token checks. |

---

## 🔒 Hardening Controls

| Area | Controls |
| :--- | :--- |
| **Script Sandboxing** | `--sandbox` (and `--untrusted`, which also caps `--budget 10000000` and `--max-call-depth 256` on `run`/`exec` and disallows `--native`), `Engine::new().deny_all()`, and `spid3r.ini` `[security]` switches filter `tree`/`vm` capabilities (not an OS kernel sandbox) and block `spid3rinfo()`, `config_set()`, `config_reload()`, `chdir()`, and DB natives. Both `--sandbox` and `--untrusted` auto-apply a default `512 MiB` heap ceiling (`runtime.memory_limit_mb = 512`) whenever `runtime.memory_limit_mb` is unset (`0`), while normal CLI scripts remain unlimited. Under `--sandbox`, `.matrix`/`.mt` imports next to the script or on `SPID3R_PATH`/`vendor/` remain available while process CWD fallback and bare non-`.matrix` probes are disabled; set `security.deny_filesystem = true` to restrict imports strictly to embedded stdlib modules. Known toolchain flags passed after `<file>` without `--` are rejected (`exit 2`). |
| **Native Budget & Memory Ceilings** | `--budget N` / `memory.max_steps` charges work-proportional steps (**1 step per 4 KiB** of input/output) across heavy native builtins (`gzip_*`, `zlib_*`, `deflate`/`inflate`, `zip_*`, `json_parse`/`json_write`, `cbor_*`/`msgpack_*`/`pb_*`, `regex_*`, `sha256`/`sha512`/`hmac_sha256`/`pbkdf2_sha256`, `base64_*`/`hex_*`, `list.sort`/`sorted`, `vector.sort`/`argsort`, and large string/`bytes` allocations) and halts fatally with `execution budget exhausted` before large buffers execute (`V5`). Pair `--budget` with `runtime.wall_clock_limit_ms` for wall-clock defense-in-depth. `runtime.memory_limit_mb` tracks both tracked containers and instantaneous large string/buffer allocations (`>= 4 KiB`) across all worker threads with serialized in-flight reservation for large single allocations (`>= 64 KiB`, preventing concurrent spawn-storm TOCTOU overshoots), a 5 ms rescan cadence, and scheduler spawn-storm backpressure (soft watermark at 75% of cap, catchable OOM above 100% — `V6`/`V7`). Because OS process RSS includes allocator fragmentation, Rust/VM/thread stacks, and transient buffers, plan for **~2.2× RSS amplification** above `runtime.memory_limit_mb` (for example, set `runtime.memory_limit_mb = 256` inside a 512–600 MiB container cgroup). |
| **Centralized Policy (`spid3r.ini`)** | `49/49` keys across `13` sections (`security.*`, `memory.*`, `runtime.*`, `net.*`, `jit.*`) with a 4-layer model (`Defaults` → `Host spid3r.ini` → `Project-Root Overlay` → `SPID3R_*` Env). Project-root overlays (`spid3r config init --project`) auto-load **`21` Project-scoped** keys and enforce monotonic **`13` Tighten-Only** ceilings/restrictions while blocking **`15` Host-Only** keys (skipped under `--sandbox`/`--untrusted`/`--no-project-ini`). `security.basedir` denies dangling symlinks/junctions fail-closed, and `spid3r config validate` emits advisories for risky combinations and blocked host-only keys. Set `spid3r -c <path>` or `SPID3R_INI=/path/to/spid3r.ini` for full-authority fail-closed (`exit 1`) pinning. |
| **Nominal Enum Integrity** | Enum variants are sealed and immutable at runtime: plain map literals and `json_parse(...)` outputs carrying `"__tag"` cannot spoof enum parameters (rejected statically) or `match` variant arms (rejected at runtime across `tree`, `vm`, AOT, and `selfhost/`), and user code cannot call internal `__spid3r_*` runtime methods. |
| **Concurrency & HTTP Hardening** | Per-operation locking (`FastMutex` / `AtomicPtr`) prevents memory corruption/UB across OS threads; multi-step read-modify-write across `spawn` requires `atomic_int()`, `mutex()`, or `channel()` (`spid3r check` warns via `shared-mutable-capture`). Unjoined task throws are reported on stderr at exit, and `spid3r.deadlock_abort = true` aborts deadlocked main+worker `recv`/`join`/`mutex` waits within ~1.5 s — including when unrelated repeating timers (`every_ms`) are armed without unblocking any waiter (`V2`). `HttpServer` uses 1 OS FD per plain HTTP socket (deferring duplex `try_clone()` until WebSocket upgrade) and parks idle keep-alive/silent sockets on a single-thread `tcp_poll` multiplexer so hundreds of idle clients cannot exhaust `SPID3R_MAX_WORKERS = 256`; for internet-facing deployments, still front with a reverse proxy (Caddy/Nginx/Envoy) and set `app.opts["access_log"] = false` for high-throughput containers. All network builtins (`dns_lookup`, `tcp_*`, `udp_*`, `http_fetch`) enforce `Capability::Network` (`--sandbox` / `security.deny_network`), while `http_fetch` path options (`out_file`, `unix_socket`, `ca_cert`) enforce `security.basedir` via `fs_policy::guarded_net` (with `out_file` also enforcing `security.deny_filesystem` and Windows reserved DOS device rejection). |
| **Output Encoding & Log Injection** | `println`/`print`/`eprintln` are raw-passthrough by design (emitting bytes verbatim for CLI/TUI tools). Never log untrusted strings directly: sanitize with built-in `log_escape(s)` (escapes `\r`, `\n`, `\t`, ESC, C0/C1 controls, U+2028/U+2029, BiDi overrides) and/or `ansi_strip(s)` (strips CSI/OSC/ESC sequences). `spid3r check` also emits `unsanitized-log-output` (`E1400`) on structured log-style `println`/`eprintln` calls passing unescaped variables (`V4`). When exporting untrusted strings to spreadsheets via `write_csv(path, headers, rows, opts?)`, pass `{ "sanitize": true }` to neutralize leading formula triggers (`=`, `+`, `-`, `@`, `\t`, `\r`) with a leading `'` (`V11`). |
| **Filesystem Edge Cases (Windows & `fs_stat` / `fs_watch`)** | File natives (`write_file`, `write_file_atomic`, `write_bytes`, `read_file`, `read_bytes`, `file_open`, `fs_stat`, `fs_watch`, `rename`, `copy_file`, `write_csv`) enforce `security.basedir` (including dangling-symlink/junction fail-closed denial), `Capability::FileSystem` (`--sandbox` / `security.deny_filesystem`), and reject Windows reserved DOS device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, including extensions like `com1.txt`) with `err(...)` (`V10`). Native directory watching (`fs_watch`, `fs_watch_poll`, `fs_watch_close`, capped at `64` open watchers) keeps all OS backend FFI inside allowlisted `src/stdlib/file.rs` (zero new Cargo deps). On Windows NTFS, Alternate Data Streams (`file.txt:ads`) remain confined to `security.basedir` when enabled, are writable when filesystem access is allowed, and are not enumerated by `list_dir` or counted in `file_size` (`V12`). |
| **Database Wire TLS & Prepared Statements** | PostgreSQL (`pg_connect` with `sslmode=require`/`prefer` + `SCRAM-SHA-256` + Extended Query Protocol `pg_prepare`/`pg_exec_stmt`/`pg_close_stmt`) and MySQL 8.4 / MariaDB 11 (`mysql_connect` with `ssl=require`/`prefer` + `caching_sha2_password` over OS `native-tls` + binary prepared statements `COM_STMT_PREPARE`/`EXECUTE`) bind SQL parameters out-of-band on the wire, preventing SQL injection without string interpolation. `stdlib/db.matrix` (`DbPool`) rejects `db_open`/driver access under `--sandbox`/`deny_network`, supports idle-TTL verification + dead-connection auto-replacement, and never falls back to hand-rolled RSA (`AGENTS.md §0.2 #5`). |
| **Codec, Parser & Compression Bomb Guards** | `gunzip`, `unzlib`, `inflate`, and `zip_read` enforce both an absolute output cap and a **`100:1` decompression-ratio bomb guard** (failing cleanly with `err(...)` on zip/gzip bombs while allowing legitimate structured text). `stdlib/xml`, `stdlib/yaml`, and `stdlib/toml` enforce a **`MAX_DEPTH = 128`** nesting cap (preventing stack exhaustion on hostile deeply nested inputs), reject XML `<!DOCTYPE>`/`<!ENTITY>` XXE declarations, and `regex_*` runs a linear-time Thompson NFA / PikeVM engine immune to catastrophic ReDoS backtracking. |
| **Strict Boolean Casts** | `"false" as bool` / `bool(s)` parses strings strictly as case-insensitive `"true"` or `"false"` and throws on any other string (preventing non-empty-string truthiness auth bypasses; use `len(s) > 0` for non-empty checks — `V1`). |
| **Tier-1 ORC v2 LLJIT (`--jit`)** | Compiles only validated in-memory `DecodedChunk`s (no disk code cache), emits zero raw OS syscalls, preserves `overflow-checks = true` via LLVM overflow intrinsics, and deopts cleanly to Tier-0 at safepoints (`--budget`, `WallClock`, `MemLimit`, `--max-call-depth`). Auto-disabled under `--sandbox`, `--debug`, `--prof`, `--coverage`, `--no-opt`, `wasm32`, or absent `LLVM-C.dll` (`LoadLibraryW` delay-load guard). All `LLVMOrc*` FFI stays inside audited `src/native/llvm.rs` (`src/vm/jit.rs` has zero `unsafe`). |
| **Native AOT & FFI** | `dl_open`/`dl_sym`/`dl_call` require `--allow-dlopen` at build time; vendored `[ffi]` packages re-verify `spider.lock` hashes before linking (`--no-auto-ffi` to opt out). `spid3r_lang.lib` / `libspid3r_lang.a` is the internal AOT runtime staticlib (not a public C host-embedding SDK; host embedding uses Rust `spid3r_lang::embed::Engine` or the JS/WASM SDK — see [docs/EMBEDDING.md](docs/EMBEDDING.md)). |
| **Supply Chain & Integrity** | Compiler commands (`check`, `compile`, `build`, `fmt`, `doc`) make zero network calls. `spkg`/`spkm` run zero install scripts, automatically enforce `DEFAULT_OFFICIAL_TRUST_PK` Ed25519 signatures for the official registry (and flag custom/local registries with unset `packages.trust_pk` as medium severity in `spid3r audit`), lock `SPID3R_REGISTRY_TOKEN` to same-origin `https://`, and export CycloneDX 1.5 SBOMs. `spid3r verify-runtime` verifies `staticlib_sha256` manifests (`exit 4` on mismatch); set `SPID3R_VERIFY_ON_RUN=1` and `SPID3R_RUNTIME_REQUIRE_PIN=1` for strict fail-closed checks. |
| **GUI & Subprocesses** | Piped & PTY child processes (`proc_spawn`..`proc_close` + `proc_resize` in `src/stdlib/proc.rs`, `0` `unsafe`, capped at `256` open handles / `64 MiB` per stream; optional `pty: true` ConPTY / POSIX PTY backend confined inside already-allowlisted `src/stdlib/file.rs`, keeping the `14`-file `unsafe` allowlist unchanged) enforce `--sandbox`, `security.deny_process`, `security.disable_natives`, and `security.basedir` on `cwd` (returning `err(...)` on `wasm32`). `spid3r-control` and `spid3r-gui` pin navigation to `spid3r://` (`https://spid3r.app` on Windows) with per-app isolated persistent WebView profiles (WebView2 on Windows, `~/Library/Application Support/spid3r-apps/<id>` on macOS, `$XDG_DATA_HOME/spid3r-apps/<id>` on Linux) and sanitized app IDs. All 36 `gui_*` builtins flow through `gui_policy_defs()` (`SEC-F3`, `0` `unsafe` blocks in `src/gui/`): privileged OS controls (`gui_clipboard_read/write`, `gui_open_url`, `gui_file/save/folder/message_dialog`, `gui_notify`, `gui_icon`) are hard-denied under `--sandbox` / `security.deny_filesystem` / `security.deny_process`, `gui_open_url` enforces a strict `https://`/`http://`/`mailto:` scheme allowlist (blocking `file:`, `javascript:`, control chars, and shell metacharacters), dialog paths honor `security.basedir`, `gui_blob_put` enforces bounded in-memory caps (`64 MiB` per blob, `128 MiB` total, `256` live blobs) with CSPRNG tokens and `Cache-Control: no-store`, `spid3r://app/` HTTP `206 Partial Content` range reads use `File::seek` with strict canonical root confinement, and WebView media capture (`--media-capture`) defaults off and is forced off under `--sandbox`. `spid3r gui --dry-run` arms `--sandbox` for stdlib calls and executes GUI OS controls against pure in-memory mocks. Both `spawn_process` and `proc_spawn` apply `CREATE_NO_WINDOW` when `hidden: true` on Windows. |
| **TLS, CSPRNG & Memory** | Transport TLS uses OS-backed `native-tls` (`--features tls`) across HTTPS (`http_fetch`/`tls_listen`/`tls_connect`), PostgreSQL/MySQL wire TLS, SMTP `STARTTLS`, and RFC 4217 FTPS (`AUTH TLS`/`PROT P`) via `tls_upgrade`, and server-side `STARTTLS`/PostgreSQL `SSLRequest` upgrade via `tls_accept_upgrade` (`security.basedir`-guarded, fail-closed on unsupported `client_ca`/`require_client_cert` on host `native-tls 0.2`). `tls_connect`, `tls_upgrade`, and `http_fetch` support mTLS client certificates (`client_pkcs12` + `client_passphrase`, `security.basedir`-guarded), `min_protocol` (`"tls1.2"`/`"tls1.3"`), explicit opt-in `insecure_skip_verify: true` (default strictly `false`), and `tls_peer_cert` DER fingerprint inspection (`Capability::Network`). Symmetric AEAD (`aead_aes256_gcm_seal` / `aead_aes256_gcm_open`, `--features tls`) delegates strictly to OS-vetted libraries (Windows CNG `bcrypt.dll`, OpenSSL `libcrypto`, or Apple CommonCrypto) with zero hand-rolled symmetric primitives and zeroized temporary key/nonce buffers. NIST SHA-384, HMAC-SHA512, and RFC 5869 `hkdf_sha256` reuse the vetted SHA-2 core, `constant_time_eq` / `secure_compare` perform binary-safe constant-time comparison across `string`/`bytes`/`iobuf`/`arena_slice`, and `bytes.zeroize()` wipes buffers in place with a compiler fence. Use `random_bytes(n)` for secrets. `unsafe` is confined to **16** audited modules with `// SAFETY:` comments (`check_unsafe_safety.py`) and `overflow-checks = true` in release. |
| **Releases** | Verify `.sha256` checksums on tarballs, NSIS (`Spid3r-Setup-<ver>.exe`), and Microsoft Store MSIX (`9NPH5XX0F6KF`). |

---

## ⚠️ Known Gaps

Honest and tracked — nothing is hidden:

| Gap | Status |
| :--- | :--- |
| Pure-Rust hashing/KDF/Ed25519 await independent third-party crypto audit (`R12.1`); `jwt_verify` is `HS256` only | 🔶 Open (`R12.1`) |
| No per-host network allowlist; `security.basedir` path scoping has an inherent OS TOCTOU window (measured `966/6000` escapes under a tight junction-swap race — use OS-level container/chroot/AppContainer isolation for hostile multi-tenant FS confinement, `V15`) | 🔶 Open (by design) |
| Native LLVM AOT is less battle-tested on hostile untrusted source than `tree`/`vm`; `wry`/`tao` GUI is smoke-tested only | 🧪 Beta / Open |
| No built-in CSRF middleware in `stdlib/web.matrix`; web sessions are HMAC-signed, not encrypted | 🔶 Open / By design |
| Documented safety caps: depth `64` on display/eq/clone, decompression caps on `gunzip`/`zip_read`, `SPID3R_PAYLOAD_TRUST_PK` for strict `--embed` v2 verification, `SPID3R_INI`-only config pinning | 📄 Documented (2026-11 audit) |

---

## 📖 Deeper Reading

| Document | Scope |
| :--- | :--- |
| [docs/SECURITY.md](docs/SECURITY.md) | Trust model, capability matrix, concurrency, crypto, packaged apps |
| [docs/FFI.md](docs/FFI.md) | Native AOT (`T5`) trust model, POD structs, callbacks & `--allow-dlopen` |
| [docs/selfhost/RUNTIME_ABI.md](docs/selfhost/RUNTIME_ABI.md) | Versioned runtime staticlib manifest & SHA-256 `exit 4` contract |
| [docs/AUDIT_REPORT.md](docs/AUDIT_REPORT.md) · [docs/AUDIT_STATUS.md](docs/AUDIT_STATUS.md) | Audit findings, fixes, and open items |

---

<div align="center">
<sub>Found something? Report privately — we acknowledge in 7 days, fix criticals in 30.</sub>
</div>
