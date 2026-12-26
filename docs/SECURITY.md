# Security model

This document states what Spid3r does and does not protect you from. It is
deliberately short and concrete: if a claim here is wrong, that is a bug worth
reporting.

## The trust model: scripts are code, not data

**A `.matrix` program runs with the full authority of the process that starts
it.** It can read and write files, start child processes, open sockets and read
environment variables — the same authority the launcher has. There is no
sandbox, no capability check and no permission prompt by default.

That is the right default for the common case (a program you wrote, run by you)
and the wrong one for the case that needs care: **running a script you did not
write**. If the script comes from a user, a plugin author or a network fetch,
treat it exactly as you would treat a native binary from the same source.

The comparison to make is not "like a config file" but "like `sh`".

## Embedding: `Engine::deny`

`spid3r_lang::embed` is the supported way to host Spid3r inside a Rust
application. Since 2026-10-28 it can remove the built-in natives a script needs
for five broad capabilities (`FileSystem`, `Process`, `Network`, `Environment`,
and `Gui` for host-level desktop actions — clipboard, URL handler, native
dialogs, notifications, and `gui_icon`; audit GUI-02):

```rust
use spid3r_lang::embed::{Capability, Engine};

// Everything: filesystem, processes, network, environment, host GUI actions.
let engine = Engine::new().deny_all();

// Or pick:
let engine = Engine::new()
    .deny(Capability::FileSystem)
    .deny(Capability::Process);
```

A denied native still exists as a name — calling it raises a **catchable**
`capability denied: '<name>' is not available to this script`, so a script can
degrade gracefully instead of crashing.

### What `deny` is not

It is a policy filter over the built-in natives, **not a sandbox**:

- A host function you registered yourself (`Engine::register`) keeps whatever
  authority you gave it. `deny` cannot take that back.
- Denying `FileSystem` does not stop a script from reaching the filesystem
  through *your* native, or through a `.matrix` module that wraps one.
- It is not a resource limit. A script that is allowed to loop can still loop;
  see "Denial of service" below.
- Module *loading* is not restricted: a script can `import "http"` even when
  `Network` is denied — every call in that module fails at the native boundary.
- Capability lists are exhaustive: every builtin native belongs to at most one
  of the capability lists, pinned by tests against the builtin registry
  (`src/embed.rs`, `Capability::natives()`). The five network natives the
  2026-11 audit found missing (`tcp_listen_opts`, `http_respond_json`,
  `__http_serve_reactor`, `__http_text`, `__http_json`) are now listed and
  denied with the rest of `Network`. `Capability::Gui` covers the 8 privileged
  OS desktop controls plus `gui_icon` and is validated against
  `GUI_NATIVE_NAMES` in `src/semantic/mod.rs`; under `--sandbox` /
  `security.deny_filesystem` / `security.deny_process` the same list is stubbed
  by `capability_stub` in `src/stdlib/mod.rs` and `gui_policy_defs` in
  `src/gui/mod.rs`. Window-control and `gui_blob_*` natives are in-process only
  and stay available under `--sandbox` so a sandboxed GUI can render.

If you need a real sandbox, run the script in a separate process with OS-level
isolation (containers, seccomp, job objects) and keep the host interface narrow.

## Configuration policy: `security.basedir`, `security.disable_natives`, `modules.disable`

`spid3r.ini` uses a 4-layer precedence chain (`Compiled Defaults` → `Host spid3r.ini` → `Project-Root spid3r.ini Overlay` → `SPID3R_*` Env) with a three-tier key authority model (`ProjectScope` in `src/config/schema.rs`): **`Project` (`21` keys)** safe runtime preferences auto-load from a project root (`spider.toml` workspace root or script directory, capped at `256 KiB`, symlink-confined, non-world-writable on Unix, skipped under `--sandbox`/`--untrusted`/`--no-project-ini`/`SPID3R_NO_PROJECT_INI=1`); **`TightenOnly` (`13` keys)** resource ceilings (`runtime.wall_clock_limit_ms`, `runtime.memory_limit_mb`, `memory.max_steps`, `memory.max_call_depth`, `memory.gc_threshold`, `memory.allocation_cap_mb`), `security.*`, and `modules.disable` may only tighten host policy monotonically; and **`HostOnly` (`15` keys)** (`spid3r.env`, `paths.*`, `cache.bytecode_dir`, `packages.*`, `logging.*`, `errors.log_file`, `modules.path`) are blocked with a warning in unpinned project overlays and honored only in the trusted host file or explicit `spid3r -c <path>` / `SPID3R_INI=<path>` pin. The `[security]` keys (`deny_filesystem`, `deny_process`, `deny_network`, `deny_environment`, `basedir`, `disable_natives`) and `modules.disable` are applied from the resolved config on first use; `config_set` from scripts rejects them as frozen, and also rejects resource-limit keys (`memory.allocation_cap_mb`, `memory.max_steps`, `memory.max_call_depth`, `runtime.wall_clock_limit_ms`, `runtime.memory_limit_mb`). `config_reload` re-reads the file and refreshes the live policy **tighten-only** (`reload_policy` in `src/stdlib/fs_policy.rs`): adding a `deny_*` flag, narrowing `security.basedir`, adding a `disable_natives` pattern or a `modules.disable` entry is accepted, while removing or widening any active restriction returns an error and leaves the stricter policy in force until the process restarts. After a successful reload, subsequent builtin-native name lookups re-check the live policy (`resolve_builtin_native` → `live_policy_override` in `src/stdlib/mod.rs`); a native function value the script already captured in a variable (`let f = read_file;`) keeps the authority it had when resolved, so a restart is required to revoke captured references. Under `--sandbox`, `security.deny_environment`, or `Engine::deny(Capability::Environment)`, introspection and runtime config mutation (`spid3rinfo`, `config_set`, `config_reload`) are denied so environment variables and host layout cannot be leaked or mutated. `--sandbox` also supplies a 30-second default wall-clock deadline when `runtime.wall_clock_limit_ms` is unset (`SANDBOX_DEFAULT_WALL_CLOCK_MS` in `src/cli.rs`). On Linux/BSDs without `DISPLAY` or `WAYLAND_DISPLAY`, GUI entrypoints (`spid3r control panel`, `spid3r-control`, `spid3r gui`) exit cleanly with code `1` and direct operators to headless CLI subcommands.

### `security.basedir` — per-path filesystem scope

When `security.basedir` is non-empty, every native that takes a
script-controlled path may only touch paths inside the listed directories
(`;` or `,` separated). An empty list (the default) is no restriction.
Covered natives: `read_file`, `write_file`, `write_file_atomic`,
`file_exists`, `file_delete`/`remove_file`, `rename`, `copy_file`,
`list_dir`, `is_dir`, `is_file`, `file_size`, `file_mtime`, `chdir`,
`dir_create`, `dir_remove`, `read_bytes`, `write_bytes`, `save_npy`,
`load_npy`, `read_csv`, `write_csv`, `file_open`, `db_open`,
`tcp_recv_to_file`, `tcp_send_file`, `tls_listen`, `uds_listen`,
`uds_connect` — the full set is pinned by an exhaustiveness test against
the `Capability::FileSystem` list (`src/stdlib/fs_policy.rs`). Process
natives are guarded too: `spawn_process`, `exec_capture` and `proc_spawn`
check their program path with the same allowlist (a bare command name
resolved through `PATH` is not path-checked), and `exec_shell` is refused
while basedir is active because an arbitrary shell command line cannot be
confined (`path outside basedir: exec_shell cannot be confined by
security.basedir`). The guard table is pinned by `the_guard_map_is_exhaustive`
in `src/stdlib/fs_policy.rs`, which covers the `Capability::FileSystem` and
`Capability::Process` surfaces (handle-only process natives excepted).
Denials are **catchable**: `path outside basedir: <path>`, raised before the
file system is touched.

How a path is judged (the guard in `src/stdlib/fs_policy.rs`):

1. Relative script paths resolve against the process cwd; relative basedir
   entries are resolved against the cwd when the policy is baked.
2. The path is canonicalized. For a target that does not exist yet (a
   write), the nearest existing ancestor is canonicalized and the missing
   components are re-appended — the comparison never depends on the file
   being there.
3. The match against a basedir entry is **component-wise**, not a raw string
   prefix: `C:\foo\bar` does not match `C:\foo\barbaz.txt`.
4. Comparison is case-insensitive on Windows.
5. Symlinks and junctions are resolved before comparing: a link inside the
   basedir that points outside is outside.
6. A path that cannot be resolved at all is **rejected** (deny by default);
   likewise a basedir entry that does not exist on disk matches nothing —
   entries are baked from existing directories only (the ancestor fallback
   applies to script targets, never to entries) — so a typo in the only
   entry denies everything rather than silently re-scoping the allowlist to
   a directory the script could create. `spid3r config validate` notes such
   entries.

**basedir alone is NOT a jail.** It confines only the guarded path-taking
natives listed above. A default run still has **Process capability**, and
once a permitted program starts it runs with the OS user's full file access
regardless of `basedir`. The program *path* of `spawn_process` /
`exec_capture` / `proc_spawn` is now checked against the basedir and
`exec_shell` is denied while basedir is active (the 2026-11 audit reproduced
`exec_capture` shelling out to `powershell` to read a file outside the
basedir; that specific path is now rejected, but any allowed
interpreter/binary is still a way out). For a meaningful confinement, deny
the process natives alongside `basedir`:

```ini
[security]
basedir = C:\data\spid3r
disable_natives = spawn_process, exec_capture, exec_shell, run_payload, run_payload_strict, proc_spawn
```

or run under `spid3r run --sandbox`, which denies filesystem, process,
network and environment natives outright and applies a 30-second default
wall-clock deadline. Treat basedir-only runs as filesystem-scoped, not
confined.

**Honest limits.** This is approximate path resolution, not a kernel
enforcement point:

- **TOCTOU is inherent (`FS-02`).** The check runs before the native opens
  the path; `check_path` canonicalizes and compares the path, then the
  native opens the *original* path by name — there is no
  `openat2(RESOLVE_BENEATH)` / handle `fstat` re-verification, and
  `file_open`/`fs_watch` follow the same check-then-open flow. A file
  swapped in (or a link/junction replaced) between the check and the
  open — by another process **or by one of the script's own spawned tasks**
  (`spawn` runs on OS threads, so the racer needs no second process) — is not
  covered. Under a tight Windows junction-swap race, escapes are empirically
  reproducible (measured `966/6000` iterations, `V15`). Only OS-level isolation
  (containers, chroot, AppContainer, or unprivileged OS users) closes this
  window.
- **Windows reserved device names & NTFS ADS (`V10`, `V12`).** File natives
  reject Windows reserved DOS device names (`CON`, `PRN`, `AUX`, `NUL`,
  `COM1`–`COM9`, `LPT1`–`LPT9`, including extensions such as `com1.txt`) with
  `err(...)`. On Windows NTFS, Alternate Data Streams (`file.txt:ads`) remain
  confined to `security.basedir` when configured, are writable whenever normal
  filesystem writes are allowed, and are invisible to `list_dir` and
  `file_size`.
- The check sees the path the script passed, canonicalized. A hard link
  that already points outside the basedir is indistinguishable from any
  other file at its location.
- The policy is per process. A native that takes a *non-path* handle (a TCP
  connection opened before the policy, or a host function registered via
  `Engine::register`) has whatever authority the host gave it — `basedir` is a
  filter over the built-in natives, exactly like `Engine::deny`.
- It is not a privilege boundary: the process can still touch anything the
  OS user can, through its own host code.

### `--sandbox` is a capability filter, not OS confinement (`FS-03`)

`--sandbox` installs denial stubs over the built-in native entry points
(including **every** `Capability::Process` native — `spawn_process`,
`exec_capture`, `exec_shell`, `proc_spawn`, `run_payload`,
`run_payload_strict` — pinned by
`sandbox_denies_every_process_capability_native` in `src/stdlib/mod.rs`).
It does **not** install an OS sandbox: there is no seccomp, AppContainer,
seccomp-bpf or macOS seatbelt profile, and no namespace/cgroup isolation.
Consequences:

- Any code that reaches the OS outside those stubs keeps the host process's
  full filesystem/network rights: `extern fn` / FFI libraries, SQLite's
  `dlopen` inside `db_open` (which is itself denied as `FileSystem` under
  `--sandbox`, but not under a basedir-only policy), host functions
  registered via `Engine::register`, and any child process that a
  non-sandboxed run is allowed to start.
- `security.basedir` confines only the guarded native arguments; it cannot
  restrict what an allowed child process, an FFI call or a loaded native
  library does internally.
- For untrusted code, run a separate process with OS-level isolation
  (container, AppContainer, seccomp, job object) and a narrow host
  interface; treat `--sandbox`/`basedir` as defense-in-depth filters.

### `.matrixc` bytecode is executable code, not passive data (`VM-02`)

Running a `.matrixc` artifact (`spid3r exec`, `spvm`, `spid3r run file.matrixc`)
executes attacker-authorable bytecode with the same capabilities as running
source: every builtin native, filesystem, network and process access, under
the invoking user's OS rights. The v3 container's SHA-256 checksum detects
corruption/tampering but anyone can recompute it, so it proves **integrity,
not authenticity** — it is not a signature and does not identify the builder.
`spid3r exec` / `spvm` therefore print a one-line stderr note whenever a
bytecode file is started without `--sandbox` or `--untrusted`. Run untrusted
artifacts with `--untrusted` (sandbox + step budget + call-depth limit) or
`--sandbox` (which also applies the 30-second default wall clock), and
remember that both are capability filters, not OS confinement (`FS-03`):
use an OS-level sandbox for hostile code. The same caveat applies to embedded
payloads launched by a packaged app (`spid3r build --bytecode`).

### `security.disable_natives` — per-native denial

Each named native is replaced by the same stub machinery the sandbox uses
and raises the catchable `disabled by configuration` error. Entries are
exact builtin names or trailing-`*` prefix patterns (`http_*`, `__http_*`,
or `*` for every builtin); an entry that matches no builtin is noted and
ignored by `config validate`. The key can only **narrow** capability: there
is no enable counterpart, `config_reload` can add patterns but cannot remove
one without a restart, and it composes with `--sandbox` — when both deny a
native, the call is denied either way, and a native disabled by
configuration stays disabled.

### `modules.disable` — no import of a disabled module

Importing a listed module fails on every engine with
`module disabled by configuration: '<name>'` — the gate lives in the one
shared resolver the checker, the tree interpreter, the bytecode compiler,
the VM's run-time fallback and the AOT flattener all call, so the module
cannot load at all (a step stricter than catchable: the import never runs).
The name comparison follows the platform's default file-name case rules: on
**Windows and macOS it is case-insensitive** (NTFS and the APFS default both
treat `import "MATHX"` and `import "mathx"` as the same file, so a
case-sensitive deny list would be a one-keystroke bypass — on macOS the
case-variant import genuinely resolves the stdlib module); on **Linux it is
case-sensitive** (ext4 cannot resolve the case variant either, so the import
fails at resolution). Both spellings of
a module (with and without the `.matrix` suffix the resolver treats as
equivalent) are matched. Note that this does not remove the natives a
script could call directly — pair it with `disable_natives` when the module
wraps a native.

## Concurrency rules

Spid3r has real threads: `spawn` runs tasks on an OS thread pool, and the HTTP
server serves each connection on its own task.

- **Shared mutable state must be guarded with `mutex()`.** This is a language
  rule, not a suggestion. Two tasks incrementing the same captured variable lose
  updates on every engine — the write is atomic, the read-modify-write is not:

  ```
  // lost updates under concurrency, on tree, vm and native alike
  let n = 0;
  let f = fn() { n = n + 1; return n; };
  ```

  The fix is the same as anywhere else: `let n = mutex(0);` and hold the lock
  across the whole read-modify-write.

- **Stdlib parsers are reentrant.** `xml_parse`, `yaml_parse` and `toml_parse`
  keep their cursor in a per-call object, so concurrent parses cannot corrupt
  each other (fixed 2026-10-28).

- **Closure environments are memory-safe to share.** Captured variables live in
  atomic cells, so a closure moved to another thread cannot be torn. The
  *logical* race above still applies.

## Untrusted input

The stdlib is written assuming its input is hostile:

| Surface | Bound |
|---|---|
| XML / YAML / TOML | Nesting depth capped; DTDs, anchors and tags rejected rather than half-parsed; malformed input is a catchable error |
| Regex | One quantifier ≤ `{1000}`; whole pattern ≤ 500 000 nodes, checked before allocation (`((a{1000}){1000}){1000}` is rejected in <1 ms) |
| `render_template` | Substituted values are never re-scanned, so user data cannot become template syntax; `{{ key }}` escapes HTML. `{{{ key }}}` does **not** — do not use the raw form with user data |
| `json_parse` | Depth-capped, iterative |
| `parse_query` / `parse_form` | No size limit of their own — cap the request body at the server |
| `http_serve_static` | Canonicalizes the root and the resolved target (`fs_stat(...)["canonical_path"]`) and rejects any target outside the root, so symlinks/junctions placed inside the web root cannot escape it (`FS-01`, `stdlib/http.matrix`) |
| `argon2` | Passes capped at 10,000, `memory_limit_mb` / `allocation_cap_mb` and allocation budget enforced before allocation, wall clock polled during hashing, conflicting `variant`/`mode` args rejected, block & password buffers zeroized on exit (`LIB-02`, `BUG-015`, `src/stdlib/argon2.rs`) |
| `scrypt` | `memory_limit_mb` / `allocation_cap_mb` and allocation budget enforced before allocation, `wall_clock_limit_ms` and `--budget` polled inside `romix`, secret buffers (`password`, `b`, `v`, `x`, `dk`) zeroized on exit (`BUG-014`, `src/stdlib/kdf.rs`) |
| `pbkdf2_sha256` | Accepts `string` or `bytes` passwords, polls `wall_clock_limit_ms` every 4,096 iterations, charges `--budget`, and zeroizes secret buffers (`BUG-015`, `src/stdlib/mod.rs`) |
| `bcrypt` | `bcrypt_verify` requires `$2[aby]$NN$` with exact 2 ASCII cost digits, no trailing `$` fields, and canonical zero trailing base64 bits; Blowfish state and password key are zeroized on exit (`BUG-013`, `src/stdlib/bcrypt.rs`) |

### Denial of service

- **Execution budget (bounded work).** `Engine::budget(steps)` (library) and
  `spid3r run --budget N` (CLI) cap the work one run may do. The tree engine
  charges one unit per statement and per loop iteration; the VM charges in
  batches at its instruction poll. Exhaustion raises the **fatal** error
  `execution budget exhausted`, which `try`/`catch` cannot intercept — a
  runaway script cannot swallow the stop and keep running. The allowance is
  per run and shared by the tasks the script spawns, and module
  initialization draws from it too. The native AOT backend does not enforce a
  budget (a counter in generated machine code is not free): run untrusted
  code on the tree or VM engine.
- **Soft heap and allocation caps (OS cap still advised).** `runtime.memory_limit_mb` sets a catchable script-value heap ceiling, `memory.allocation_cap_mb` (baked once at startup) caps a single allocation, and `runtime.wall_clock_limit_ms` sets a fatal wall-clock deadline. For a hard process-wide memory ceiling across third-party/FFI allocations, also cap the OS process (`cgroup`, job object, `ulimit`) or limit request sizes at the server. Under `--sandbox`, a 512 MiB default memory cap (`SANDBOX_DEFAULT_MEMORY_LIMIT_MB`) and a 30-second default wall-clock deadline (`SANDBOX_DEFAULT_WALL_CLOCK_MS`) apply when unset (`src/cli.rs`); use `--untrusted` for strict step-budget and call-depth caps.
- **YamGC card table is telemetry, not a safety barrier (`GC-01`).** `gc_stats()["dirty_cards"]` reports write-barrier activity for diagnostics only; `collect_minor()` never scans dirty cards. Minor-collection correctness rests on the `Arc` strong-count root arithmetic (`src/value/gc.rs`), so do not remove that calculation on the assumption that card scanning covers it.

For a server, use the HTTP layer's own limits (`max_body_bytes`,
`max_connections`, idle timeouts) and rate-limit at the edge.

## Cryptography

- `random_bytes(n)` reads the OS CSPRNG (`/dev/urandom`, `RtlGenRandom`), and
  `random_int(lo, hi)` draws from the same OS CSPRNG with unbiased rejection
  sampling; both return an error on a platform with no entropy source rather
  than falling back. Either is suitable for tokens, session ids, salts and
  nonces.
- `random_float` / `random_normal` are **not** cryptographic: a thread-local
  xorshift seeded from the clock. Fine for sampling and jitter, never for a
  token.
- `uuid_v4()` uses `random_bytes` and throws if entropy is unavailable (fixed
  2026-10-28). On `wasm32` there is no OS entropy yet, so `uuid_v4` throws there.
- `jwt_verify` compares signatures in constant time, enforces `exp`/`nbf`
  with a 60-second skew allowance, decodes segments with strict canonical
  base64url (padding, whitespace, non-URL-safe characters and non-canonical
  trailing bits are rejected), and rejects any `crit` header because no JWS
  extensions are supported (`MOD-07`). It verifies `HS256` only and requires a
  secret of at least 32 UTF-8 bytes (RFC 7518 §3.2); shorter secrets are
  refused by both `jwt_sign` and `jwt_verify`, and non-string tokens return
  `err(...)` from `jwt_verify` (`BUG-017`). It does not check `alg` against a
  policy, so do not feed it tokens from an issuer you do not control.
- Cookies default to `SameSite=Lax`; `Secure` is opt-in because a `Secure`
  cookie set over plain http is dropped by the browser (fixed 2026-10-28).

## Packaged applications (`build --embed` / `--bundle-runtime`)

A single-file app carries its program, assets and (optionally) the runtime
inside its own executable. That adds five surfaces worth naming.

- **The payload is obfuscated, not encrypted.** The XOR key ships in the
  binary, so "no readable source" means "not visible to `strings`". For
  `--embed app.matrix` the source *is* in the file; anyone who can run the app
  can recover it. `--bytecode` avoids shipping text and keeps application
  literals out of the native image, but the VM is open source — treat it as an
  anti-casual-reading measure, not secrecy.
- **The payload parser treats its input as hostile.** Entry lengths are
  attacker-controlled bytes appended to a file, so the reader uses checked
  arithmetic (a `u64::MAX` length is a clean error, not a panic), rejects
  absolute paths, `..` segments, backslashes and duplicate names, and never
  writes an entry to disk. `gui --payload` serves entries from memory over
  `spid3r://app/`; the `--html` page on disk is served with a canonicalised
  root check, so `../` and `%2e%2e/` cannot escape it.
- **`__spid3r_runtime/` is reserved.** `run_payload()` extracts and executes
  exactly `__spid3r_runtime/spid3r[.exe]`, whether or not `--bundle-runtime`
  was used, so `--embed` refuses any other entry under that prefix — otherwise
  a build could point the launcher at an arbitrary embedded executable.
- **A payload that cannot be parsed is a hard error, not a fallback.** If a
  launcher finds a payload and cannot read it — corrupted body, impossible
  lengths, unsafe entry names, a trailer that claims more bytes than the file
  holds — it logs the reason and refuses to start anything. It does *not* fall
  through to `%SPID3R_EXE%`, the per-user install or `PATH`, because that would
  let a damaged file redirect the app to a different binary. The fallback is
  kept for the one case it is meant for: an executable that carries no payload
  at all (a loose/dev build). See "Known gaps" for the case this does not
  cover.
- **The extracted runtime is verified with SHA-256 before it runs.**
  `--bundle-runtime` writes `spid3r.exe` to
  `%LOCALAPPDATA%\Spid3r\runtime\<sha256>\`, and an existing file is re-hashed
  (not merely size-checked) before use: a same-size impostor placed by another
  process running as the same user is replaced, not executed. The directory key
  and the check are both the SHA-256 of the runtime bytes; a non-cryptographic
  hash has no business doing integrity work even where forging one is
  impractical. The write is atomic (temporary file + rename), so concurrent
  launches cannot run a half-written executable.
  A copy that cannot be *read* (an antivirus scanner holding it) is unverifiable,
  which is not the same as wrong: it is left in place, never executed, and the
  runtime is unpacked into a fresh directory beside it — so a temporary lock
  neither destroys the cache nor gets an unverified binary run. This is cache
  integrity, not a privilege boundary: anything that can write to
  `%LOCALAPPDATA%` already runs as the user, and can also modify the app's own
  executable.

Packaged apps append failures to `%LOCALAPPDATA%\Spid3r\logs\spid3r.log`
(`SPID3R_LOG=0` disables, `SPID3R_LOG_FILE` relocates it). Messages are the
toolchain's own diagnostics; they can quote file paths and program output, so
treat the log as user data, not as something to attach to a public report
without reading it.

## The toolchain's own DLL loading

`spid3r build` calls into LLVM through a **delay-loaded** `LLVM-C.dll`, so the
DLL is resolved at the first AOT call rather than at startup. The Windows loader
searches the application directory and the *current directory* before `PATH`, so
without a mitigation a `LLVM-C.dll` dropped beside `spid3r.exe` — or into a
project directory a developer just cloned — would run its `DllMain` inside the
toolchain. That is the one confirmed code-execution vector in this pipeline, and
it affects the **developer's toolchain**, not packaged apps (an app runs bytecode
on the VM and never touches the AOT backend).

The mitigation is a preload, not a global search-order change: before the first
LLVM call, `cmd_build` locates the genuine DLL (explicit overrides → standard
LLVM install locations → `PATH` **excluding the current directory and the
executable's directory** → the executable's directory last) and loads that exact
path with `LoadLibraryExW(..., LOAD_WITH_ALTERED_SEARCH_PATH)`. The delay-load
helper's later `LoadLibrary("LLVM-C.dll")` then returns the already-loaded
module, so the planted copy is never reached. `SetDefaultDllDirectories` is
deliberately *not* used: `db_open` also accepts an explicit library override
(`paths.sqlite_path` / `SPID3R_SQLITE_PATH`), which a process-wide default
directory restriction would not cover and would break database support when the
library lives outside the standard directories.

### Git dependency fetching (`PKG-05` / `PKG-06`)

`spid3r install` vendors git dependencies by spawning the system `git`
executable (`src/pkg/git.rs`). The fetcher treats git as a **trusted host
tool** and hardens how it is located and invoked:

- **No `PATH` lookup (`PKG-05`).** `resolve_git` resolves git to an absolute
  system path (`%ProgramFiles%\Git\{cmd,bin}\git.exe` /
  `%ProgramFiles(x86)%\...` / `%SystemRoot%\System32\git.exe` on Windows;
  `/usr/bin/git`, `/usr/local/bin/git`, `/opt/homebrew/bin/git`,
  `/opt/local/bin/git`, `/bin/git` on Unix), accepts it only if it is a regular
  file and (on Unix) not world-writable, and never searches `PATH`. A
  project-local or PATH-injected `git` shim therefore cannot run during package
  installation. The documented override `SPID3R_GIT` must be an absolute path
  and is **trusted input** — anyone who can set it (or write the chosen system
  binary) already controls the process.
- **Hardened invocation (`PKG-06`).** Every git command runs with
  `-c core.symlinks=false -c core.fsmonitor=false -c core.hooksPath=<null
  device> -c core.attributesFile=<null device>` and
  `GIT_LFS_SKIP_SMUDGE=1`, plus `--no-recurse-submodules` on clone and a
  detached `reset --hard` + `clean -fdxq` before the commit is compared with
  `spider.lock`. Ambient/system attributes and hooks are ignored, and
  clean/smudge/LFS filters do not run during checkout.
- **Metadata rejection (`PKG-06`).** After checkout (and in
  `verify_offline_checkout`) a `.gitmodules` that declares a submodule (any
  non-blank, non-comment line) is rejected because submodules are never
  fetched, and a `.gitattributes` rule requesting a content filter (`filter=`)
  or `working-tree-encoding=` is rejected because such rules can invoke
  external git filters. Benign attributes (`binary`, `text`, `eol=`) and
  comment-only `.gitmodules` are accepted.

### SQLite library loading (`DB-02`)

`db_open` loads SQLite with the OS loader from a list of **absolute** paths:
the explicit override (`SPID3R_SQLITE_PATH` / `paths.sqlite_path`), the
running executable's directory (walking up to the filesystem root),
`%LOCALAPPDATA%\Programs\Spid3r` on Windows, then absolute system library
directories (`%SystemRoot%\System32`, `/usr/lib`, `/usr/lib64`, `/lib`,
`/usr/lib/<triple>`, `/usr/local/lib`, `/opt/homebrew/lib`, …). Bare library
names are never passed to the loader, so the current working directory and
relative `PATH`/`LD_LIBRARY_PATH` entries cannot supply the library.

The configured path is still **trusted input**: anyone who can write to the
override file or to a directory earlier in the search order can run code in the
process. As defence in depth, `load_sqlite` resolves
`sqlite3_libversion_number`/`sqlite3_libversion` and refuses a module that does
not report SQLite 3.x, and setting `SPID3R_SQLITE_SHA256` to the 64-character
hex SHA-256 of the library file pins the exact bytes: a candidate whose hash
does not match is skipped (and the mismatch is included in the error if nothing
loads). The hash is checked on the file before `dlopen`/`LoadLibraryW`, so it is
not a defence against a same-user attacker swapping the file between the check
and the load; the OS-level trust boundary is the file's directory permissions.

Residual, and a deployment decision rather than a code defect: running the
toolchain **elevated**, or building **untrusted pull requests in CI**, widens
this class of problem beyond what a per-user tool can defend against. Do neither,
or run those builds in a container with a fixed toolchain.

## Known gaps

These are known and not yet fixed. They are listed so nobody assumes otherwise:

- **No capability model below `Engine::deny`.** There is no per-host network
  allowlist and no memory ceiling. Per-path filesystem scope now exists via
  `security.basedir` (see above) — but it is approximate path resolution
  with an inherent TOCTOU window, not kernel enforcement.
- **The native (LLVM) backend is less exercised than the tree and VM engines.**
  Treat it as beta for hostile input.
- **The GUI/webview backend** (`spid3r gui`) exposes whatever the webview
  exposes; it has only been smoke-tested.
- **No CSRF middleware.** The web stack has no `mw_csrf`; add one, or use
  `SameSite` cookies plus an origin check.
- **`web.SessionStore` is client-side.** It signs the data; the client can
  read it. Do not put secrets in a session payload. The separate `session`
  module (`stdlib/session.matrix`) keeps data server-side behind an opaque
  HMAC'd ID, but its file-backed store assumes a single writer process (no
  cross-process lock).
- **In-tree crypto is hand-written and not externally audited (`PKG-07`,
  `R12.1`).** See "Hand-rolled cryptography" below for the exact primitives
  and the trust statement.
- **A hand-written launcher can still opt into the lenient fallback.** Stripping
  a whole payload trailer is indistinguishable from never having one, so
  `run_payload()` treats "no payload here" as the loose/dev case and falls back
  to `%SPID3R_EXE%` / the per-user install / `PATH`. The generated stub
  (`spid3r build --bytecode`) now calls **`run_payload_strict()`**, where a
  missing payload is fatal, which covers the documented single-file path. A
  launcher you write yourself and compile with `--embed` only keeps the lenient
  behaviour — call `run_payload_strict()` in that case if the build is meant to
  be self-contained. Corrupt-but-present payloads are rejected either way.

## Hand-rolled cryptography (R12.1 status)

Spid3r implements its core cryptographic primitives in-tree with zero external
crypto crates:

- `src/pkg/ed25519.rs` — Ed25519 signing and verification (`cswap`
  Montgomery-style ladder in `scalarmult`, branchless `Fe::sub`,
  fixed-iteration carry propagation in `sc_mul_wide`, zeroized secret buffers
  in `keypair_from_seed`/`sign`/`n_ed25519_sign` [`BUG-016`], canonical `S < L`
  malleability rejection, small-order public-key rejection, non-cofactored
  verification equation). Test coverage (`PKG-07`): RFC 8032 §7.1 TEST 1/2/3
  vectors, an independent-reference cross-check for a non-vector message,
  rejection of malleable `S` values and small-order/identity public keys,
  Wycheproof-style edge cases (`S == L`, `S == 0`, non-canonical `R`/`A`
  encodings, sign-bit flip, all-zero/all-0xFF signatures), corrupted-public-half
  signing, and message-length boundary round-trips (0/1/32/64/1024 bytes).
- `src/stdlib/argon2.rs` — Argon2d/i/id password hashing (memory cap & budget
  enforced, conflicting `variant`/`mode` rejected, blocks & password zeroized).
- `src/stdlib/bcrypt.rs` — bcrypt password hashing (strict 2-digit cost, no
  trailing `$` fields, canonical trailing base64 bits, Blowfish/key zeroized).

**Honest trust statement:** these primitives are verified by internal RFC test
vectors, Wycheproof-style edge cases and negative/malleability tests, but
**have not yet undergone an external third-party cryptographic audit and are
not formally proven side-channel hardened** (`R12.1` remains open pending an
external review report). `AGENTS.md` §0.2 rule 5 records the in-tree
Ed25519/Argon2id/bcrypt implementation as a documented exception to the
no-hand-rolled-crypto rule and forbids adding new primitives. Do not treat
them as side-channel-hardened for hostile local-timing adversaries until an
external audit closes `R12.1`.

**OS-vetted symmetric AEAD (NOT hand-rolled):** `aead_aes256_gcm_seal` and
`aead_aes256_gcm_open` (gated behind `--features tls` in
`src/stdlib/entropy.rs`) do **not** implement custom AES or GCM math. They
delegate directly to OS-vetted libraries — Windows CNG (`bcrypt.dll`), OpenSSL
`libcrypto` (`EVP_aes_256_gcm`), or macOS CommonCrypto
(`CCCryptorGCMOneshotEncrypt`/`Decrypt`) — zeroize temporary key/nonce/plaintext
buffers on drop or error, and fail closed without writing partial plaintext on
authentication-tag mismatch. Core `--no-default-features` builds link zero OS
crypto libraries.

## Reporting

Security issues should go to the maintainers privately rather than in a public
issue. Include the version (`spid3r version`), the platform, and the smallest
program that reproduces the problem.
