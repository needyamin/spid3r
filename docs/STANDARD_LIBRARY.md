# Spid3r Standard Library

Global functions available in every program. These are ordinary global values
(not keywords), so a user declaration of the same name shadows the builtin.

## Error & Failure-Mode Convention

Standard library natives signal failure in one of three documented ways:

| Failure mode | Meaning | Builtins |
|---|---|---|
| **`result`** (`ok(v)` / `err(msg)`) | Expected operational, filesystem, process, network, database, or binary-decoding failure that callers handle explicitly (`.is_ok()`, `.unwrap()`, `.unwrap_or(...)`). | **Files & env:** `read_file`, `write_file`, `write_file_atomic`, `read_bytes`, `write_bytes`, `rename`, `copy_file`, `file_size`, `file_mtime`, `fs_stat`, `list_dir`, `file_delete`, `remove_file`, `dir_create`, `dir_remove`, `cwd`, `exe_path`, `chdir`, `env_set`, `file_open`..`file_close`, `fs_watch`..`fs_watch_close` · **Process & entropy:** `spawn_process`, `exec_capture`, `exec_shell`, `proc_spawn`..`proc_close`, `proc_resize`, `random_bytes` · **Codecs & compression:** `read_csv`, `parse_csv`, `deflate`, `inflate`, `gzip_compress`, `gunzip`, `zlib_compress`, `unzlib`, `zip_list`, `zip_read`, `msgpack_decode`, `cbor_decode`, `pb_decode`, `png_decode`, `wav_decode`, `tz_info`, `jwt_verify`, `bytes.to_string` · **Network & DB:** `tcp_*`, `udp_*`, `http_*`, `ws_*`, `db_*`, `smtp_*`, `ftp_*` |
| **`option`** (`some(v)` / `none`) | Lookup or non-blocking probe with a normal "absent" outcome (`.is_some()`, `.unwrap()`, `.unwrap_or(...)`). | `env`, `regex_find`, `channel.try_recv` |
| **`throws`** (catchable via `try`/`catch`) | Programmer error, invalid text/syntax/pattern/encoding, missing map key, arity/type mismatch, or security policy denial. | `json_parse`, `json_write`, `toml_parse`, `int`, `float`, `base64_decode`, `base64_url_decode`, `hex_decode`, `base32_decode`, `regex_match`, `regex_find` (bad pattern), `regex_replace` (bad pattern), `clamp`, `jwt_sign` (empty or shorter-than-32-byte secret), `assert`, `assert_eq`, `map.get` / `m["k"]` (missing key), wrong argument count/type |
| **`infallible`** | Always returns a plain value for valid argument types. | `bytes.to_hex`, `is_dir`, `is_file`, `file_exists`, `sha256`, `sha384`, `sha512`, `hmac_sha256`, `hmac_sha512`, `now`, `now_ms`, `now_us`, `now_ns`, `unix_time`, `unix_ms`, `path_join`, `basename`, `dirname`, `path_ext` |

`spid3r check` warns (`result-in-string`) when a `Result` or `Option` is concatenated directly with a `string` via `+` (e.g. `cwd() + "/foo"`, which would otherwise format `"ok(...)/foo"`) or passed directly to `len(...)`. `spid3r doc --json` also emits a `"failure_mode"` field on extracted `.matrix` functions and methods (`"result"`, `"option"`, `"throws"`, `"result|throws"`, `"option|throws"`, or `"infallible"`).

## Console & output

| Function | Description |
|---|---|
| `print(x)` | Print `x` with no trailing newline. |
| `println(x)` | Print `x` followed by a newline. |
| `eprint(x)` | Print `x` to standard error. |

## Input

| Function | Description |
|---|---|
| `read_line()` | Read one line from standard input (`null` at EOF). |

## Files & environment

Every function below that takes a script-controlled path honors
`security.basedir` when it is set (see `docs/SECURITY.md` for the exact
guarantees): a path outside the configured directories — including one that
reaches outside through a symlink or a junction, or that cannot be resolved
at all — is rejected up front with the catchable error
`path outside basedir: …`, before the file system is touched. The same
policy covers `db_open`, `tcp_recv_to_file` and `tcp_send_file`.

| Function | Description |
|---|---|
| `read_file(path)` | Read a text file; returns `Result` (`ok(text)` / `err(msg)`). |
| `write_file(path, text[, opts])` | Write a text file; returns `Result` (`ok(null)` / `err(msg)`). Optional 3rd `opts` map supports `"eol"` (`"crlf"`, `"lf"`, or `"native"`), `"executable"` (`bool`, sets execute bits on Unix), and `"append"` (`bool`). |
| `read_bytes(path)` | Read a binary file; returns `Result` (`ok(bytes)` / `err(msg)`). |
| `write_bytes(path, bytes)` | Write a `bytes` buffer to a file; returns `Result` (`ok(null)` / `err(msg)`). |
| `write_file_atomic(path, text[, opts])` | Durable save: write to a temp file in the same directory, then rename it over `path`. Accepts the same optional `opts` map (`"eol"`, `"executable"`) as `write_file`; returns `Result` (`ok(null)` / `err(msg)`). |
| `rename(from, to)` | Atomically rename/move a file or directory, replacing an existing target (POSIX `rename(2)` / Windows `MoveFileExW(REPLACE_EXISTING)`); returns `ok(null)` / `err(msg)`. |
| `copy_file(from, to)` | Copy a file, replacing an existing target; returns `ok(null)` / `err(msg)`. |
| `file_exists(path)` | `true` if the path exists (files and directories). |
| `is_dir(path)` | `true` when the path exists and is a directory (symlinks followed); every other outcome is `false` — never throws. |
| `is_file(path)` | `true` when the path exists and is a regular file (symlinks followed); same false-not-throw contract as `is_dir`. |
| `file_size(path)` | Size in bytes as `ok(int)`; `err(msg)` for a missing path or a directory. |
| `file_mtime(path)` | Last modification time as `ok(float)` Unix seconds (fractional where the platform provides it), pairing with `unix_time()`; `err(msg)` on a missing path. |
| `fs_stat(path)` | Rich filesystem metadata as `ok(map)` (`size`, `is_file`, `is_dir`, `is_symlink`, `readonly`, `mtime_ms`, `ctime_ms`, `atime_ms`, `mode`); enforces `security.basedir` and returns `err(msg)` on missing/denied paths. |
| `list_dir(path)` | Entry names of a directory as `ok(list)` — sorted lexicographically for deterministic output, excluding `.` and `..`. A missing path or a non-directory is `err(msg)`. |
| `file_delete(path)` / `remove_file(path)` | Delete a file; returns `ok(null)` / `err(msg)`. |
| `dir_create(path)` | Create a directory (including parent directories); returns `ok(null)` / `err(msg)`. |
| `dir_remove(path)` | Remove a directory; returns `ok(null)` / `err(msg)`. |
| `cwd()` | The process working directory as `ok(string)` / `err(msg)`. Process-global, shared with spawned tasks. |
| `exe_path()` | Absolute path of the running program as `ok(string)` / `err(msg)`. Use it (with `dirname`) to find files shipped beside the executable: the working directory is *not* the program's folder when it is started from a shortcut, a scheduled task, or a service. |
| `chdir(path)` | Change the process working directory; `ok(null)` / `err(msg)`. Process-global and not synchronized with concurrently running tasks — treat it as a startup-time call when embedding. |
| `env(name)` | Read an environment variable as an `option` (`some(value)` / `none`). |
| `env_set(name, value)` | Set an environment variable for `env()` and subsequently spawned processes; `ok(null)` / `err(msg)` for a name containing `=` or NUL. Process-global (deny the Environment capability to block it in embeds). |
| `args()` | The arguments passed to the program: everything after the script path on the `spid3r run` or `spid3r gui` command line. |

### Streaming File Handles

For large or binary files that should not be buffered whole, `src/stdlib/file.rs` provides 11 opaque `i64` handle natives (capped at 1,024 simultaneously open handles). Every function returns `ok(...)` / `err(msg)`, and `file_open` enforces `security.basedir` and rejects reserved Windows device names:

| Function | Description |
|---|---|
| `file_open(path[, mode])` | Open a file handle (`"r"`/`"rb"`, `"w"`/`"wb"`, `"a"`/`"ab"`, `"r+"`, `"w+"`, `"a+"`; default `"r"`); returns `ok(handle_id)`. |
| `file_read(id, max_bytes)` | Read up to `max_bytes` (cap 64 MiB); returns `ok(bytes)` (empty `bytes` at EOF). |
| `file_read_line(id)` | Read one LF/CRLF-trimmed line (cap 8 MiB); returns `ok(string)` or `ok(null)` at EOF. |
| `file_write(id, text_or_bytes)` | Write a `string` or `bytes` buffer; returns `ok(bytes_written)`. |
| `file_seek(id, pos[, whence])` | Seek within the file (`whence`: `"start"`/`0`, `"cur"`/`1`, `"end"`/`2`, default `"start"`); returns `ok(new_pos)`. |
| `file_tell(id)` | Current byte offset as `ok(pos)`. |
| `file_flush(id)` | Flush OS write buffers; returns `ok(true)`. |
| `file_fsync(id)` | Sync file data to disk; returns `ok(true)`. |
| `file_lock(id[, exclusive])` | Acquire an OS file lock (`exclusive` defaults to `true`; `LockFileEx` on Windows, `flock` on Unix); returns `ok(true)`. |
| `file_unlock(id)` | Release an OS file lock; returns `ok(true)`. |
| `file_close(id)` | Close an open file handle; returns `ok(true)`. |
| `fs_watch(path[, opts])` | Start a directory change watcher (`ReadDirectoryChangesW` on Windows, `inotify` on Linux, `kqueue` on macOS/BSD; `err(...)` on `wasm32`); options map `{recursive: bool = true, ignore: list<string> = [".git", "target", "node_modules"], debounce_ms: int = 0}`; max `64` open watchers; returns `ok(watch_id)`. Enforces `Capability::FileSystem`, `security.basedir`, and reserved DOS device rejection. |
| `fs_watch_poll(h[, timeout_ms])` | Block (YamGC-quiescent via `enter_blocked`) up to `timeout_ms` (`null`/omitted = wait until events or close; `0` = non-blocking) for normalized events `{kind, path, rel, old_path, ts_ms}` (`"create"`, `"modify"`, `"remove"`, `"rename"`); returns `ok(list)` (`ok([])` on timeout or close wake). |
| `fs_watch_close(h)` | Close watcher handle `h`, wake blocked pollers, cancel OS I/O cleanly, and join the watcher thread; returns `ok(true)`. |

Higher-level wrappers (`FileInfo`, `walk_dir`, `glob`, `temp_dir`, `temp_file`, streaming `FileLines` / `file_lines(path)` with deterministic error/close cleanup, and lazy `file_read_chunks(path, chunk_bytes = 65536)` generator streams) live in `import "fs";` (`stdlib/fs.matrix`).

### Lexical path helpers

Pure string functions — no filesystem access, no allocation of OS handles. Both
`/` and `\` count as separators on every platform, and results normalize to `/`
(Windows accepts `/` in its file APIs), so path code behaves identically across
OSes. `path_join` with a later absolute component resets the join
(`path_join("base", "/abs")` = `"/abs"`); `basename("/")` = `"/"`;
`dirname("/")` = `"/"`; `dirname("name")` = `"."`; a leading dot is part of the
name, not an extension (`path_ext(".gitignore")` = `""`).

| Function | Description |
|---|---|
| `path_join(a, b, ...)` | Join components with `/`; empty components are skipped. |
| `basename(path)` | Final component (`"/a/b/c"` → `"c"`, `"a/b/"` → `"b"`). |
| `dirname(path)` | Everything before the final component (`"/a/b/c"` → `"/a/b"`, `"c"` → `"."`). |
| `path_ext(path)` | Extension of the final component without the dot (`"a.tar.gz"` → `"gz"`); `""` when none. |

## Result & Option utilities

| Function | Description |
|---|---|
| `is_ok(val)` | Return `true` if `val` is an `ok(...)` Result, `false` otherwise. |
| `is_err(val)` | Return `true` if `val` is an `err(...)` Result, `false` otherwise. |
| `is_failure(val)` | `true` when an **option** is `none` or a **result** is `err` — one predicate for both. Throws for any other type. |
| `assert_eq(a, b[, message])` | Compare with the same equality `==` uses; returns `null` on success and throws `assertion failed: … != …` otherwise. The optional third argument is appended to the message. |
| `assert(cond[, message])` | Throw `assertion failed: …` (or `assertion failed`) when `cond` is falsy; `null` otherwise. With `modules.assert_active = false` both `assert` and `assert_eq` become no-ops returning `true` (the zend.assertions analog). |

## Time & system

| Function | Clock Type | Description |
|---|---|---|
| `now()` / `now_ms()` / `now_us()` / `now_ns()` / `elapsed_ms()` | Monotonic | Monotonic timestamp starting at 0 from the process's first monotonic call (`now()` / `now_ms()` / `elapsed_ms()` in milliseconds, `now_us()` in microseconds, `now_ns()` in nanoseconds). NOT a wall clock — a date built from `now()` is 1970; use `unix_time()` for the date. |
| `unix_time()` | Wall clock | Current Unix epoch timestamp in whole seconds (`int`). |
| `unix_ms()` | Wall clock | Current Unix epoch timestamp in milliseconds (`int`). |
| `sleep_ms(n)` | Timer | Sleep for `n` milliseconds (yields the task). |
| `spawn_process(cmd, args[, opts])` | Process | Run an external command (`argv` passed directly, no shell). By default waits for completion (synchronous) and returns `ok(exit_code)` / `err(msg)`. The optional `opts` map accepts `hidden` (bool, Windows `CREATE_NO_WINDOW`), `detached` (bool: when `true`, spawns without waiting and returns `ok(pid)` immediately), `cwd` (string), and `env` (map of strings). |
| `exec_capture(cmd, args, stdin_text)` | Process | Run a command directly (no shell — argv is passed verbatim to the OS; invoke executables or `.bat` scripts directly with separate `args` rather than passing a combined string to `cmd /c`). `stdin_text` is written to stdin (`null` closes stdin immediately). Returns `ok(map("code", exit_code, "stdout", stdout_str, "stderr", stderr_str))` or `err(msg)`. Each pipe is capped at 64 MiB. |
| `exec_shell(cmdline[, stdin_text])` | Process | Execute a shell command line (`cmd.exe /D /S /C` on Windows preserving quotes verbatim; `/bin/sh -c` on Unix). Returns the same `ok({"code", "stdout", "stderr"})` / `err(msg)` map as `exec_capture`. |
| `os_name()` / `os_arch()` / `os_hostname()` | OS Identity | Return host OS name (`"windows"`, `"linux"`, `"macos"`, `"wasm"`), architecture (`"x86_64"`, `"aarch64"`, etc.), and hostname (`string`; `""` on `wasm32`). |
| `os_pid()` / `os_cpu_count()` | OS Identity | Return current process ID (`int`) and logical CPU parallelism (`int >= 1`). |
| `proc_spawn(cmd, args[, opts])` | Piped/PTY Process | Start a long-lived child process with piped `stdin`/`stdout`/`stderr` or a pseudo-terminal (`pty: true` via Windows ConPTY or POSIX PTY) and dedicated background reader threads (capped at `256` open handles, `64 MiB` buffered per stream); returns `ok(proc_id)` / `err(msg)`. Optional `opts`: `cwd` (`security.basedir`-checked), `env` (map), `clear_env` (bool), `hidden` (bool, Windows `CREATE_NO_WINDOW`), `merge_stderr` (bool), `pty` (bool), `cols` (int `1..=65535`, default `80`), `rows` (int `1..=65535`, default `24`). Enforces `--sandbox` and `security.deny_process` (`err(...)` on `wasm32`). |
| `proc_write(h, str_or_bytes)` / `proc_close_stdin(h)` | Piped Process | Write string or `bytes` to child stdin (`ok(bytes_written)`), or close stdin (`ok(true)`) so the child observes EOF. |
| `proc_read(h, max_bytes[, timeout_ms])` / `proc_read_err(h, max_bytes[, timeout_ms])` | Piped Process | Read up to `max_bytes` from child `stdout` / `stderr` (`ok(bytes)` — empty `bytes` at EOF, `err(...timed out...)` on timeout). `proc_read_err` returns empty `bytes` immediately when `merge_stderr: true`. |
| `proc_read_line(h[, timeout_ms])` | Piped Process | Read one `\n` / `\r\n`-terminated line from child `stdout` without over-consuming bytes past `\n` (LSP/JSON-RPC safe); returns `ok(string)`, `ok(null)` at EOF, or `err(...timed out...)`. |
| `proc_try_wait(h)` / `proc_wait(h[, timeout_ms])` | Piped Process | Non-blocking (`ok(null)` while running, `ok(code)` when exited) or blocking wait (`ok(code)` / `err(...timed out...)`) yielding cleanly to YamGC while parked. |
| `proc_kill(h)` / `proc_pid(h)` / `proc_close(h)` | Piped/PTY Process | Terminate and reap child (`ok(true)`), read child OS PID (`ok(pid)`), or close streams/PTY/handle and reap if still alive (`ok(true)` — zero zombies). |
| `proc_resize(h, cols, rows)` | PTY Process | Live-resize a `pty: true` process terminal (`ResizePseudoConsole` on Windows, `ioctl(TIOCSWINSZ)` on Unix, `cols`/`rows` in `1..=65535`); returns `ok(true)` / `err(msg)` (`err(...)` for non-PTY handles or `wasm32`). |
| `yield()` | Scheduler | Cooperatively yield the current task to the scheduler. |
| `task_count()` | Number of live scheduler tasks. |
| `task.cancel()` (task method) | Request cancellation: the task stops at its next cancellation point (instruction boundary in the VM, statement boundary in the tree engine, loop poll every 2048 iterations in the native backend, or a channel wait) and its result becomes the error "task cancelled". Returns `true` when the request was accepted (the task was still running), `false` when it had already finished. `task.status()` reports `"cancelled"`. |

### Monotonic Timers & Kernel Event Loop

Monotonic timers (`src/stdlib/timer.rs`) and the kernel-backed I/O + timer event loop (`epoll` on Linux, `kqueue` on macOS, `WSAPoll` on Windows; `src/stdlib/eventloop.rs`):

| Function | Description |
|---|---|
| `after_ms(delay_ms)` | Schedule a one-shot monotonic timer; returns `timer_id`. |
| `every_ms(interval_ms)` | Schedule a repeating monotonic timer; returns `timer_id`. |
| `timer_cancel(id)` | Cancel a pending timer (`true` if it was active). |
| `timer_pending(id)` | Return `true` if timer `id` is still active. |
| `timer_check()` | Pop and return a `list` of expired unwatched timer IDs. |
| `on_readable(sock_id, cb)` | Register a readable callback `cb(sock_id)` on the event loop. |
| `on_writable(sock_id, cb)` | Register a writable callback `cb(sock_id)` on the event loop. |
| `on_timer(timer_id, cb)` | Bind timer `timer_id` to fire `cb(timer_id)` on the event loop. |
| `event_loop_unwatch(sock_id)` | Unregister socket watchers for `sock_id`. |
| `event_loop_run()` | Run the event loop until `event_loop_stop()` or no watchers remain. |
| `event_loop_stop()` | Signal `event_loop_run()` to stop cleanly. |

## Math & numbers

Every math builtin accepts an `int` or a `float` and answers with a `float`
(except the two boolean predicates). Values outside the domain of a function
produce the usual float result (`nan()`, `inf()`, or a negative argument to
`sqrt`/`ln`), never an error.

Float arithmetic itself (`+`, `-`, `*`, `/`, `%` with at least one `float`
operand) is unchecked IEEE-754: division or modulo by zero yields `inf()` /
`-inf()` / `nan()` instead of throwing, non-finite values propagate through
mixed `int`/`float` expressions, and `NaN` ordered comparisons return `false`
(`nan() != nan()` is `true`). Only integer arithmetic is checked (overflow and
division/modulo by zero throw). Use `is_nan(x)` / `is_inf(x)` to test results;
`json_write` refuses non-finite floats unless `opts["allow_nan"] = true` (see
`docs/GRAMMAR.md` → "Numeric edge cases").

| Function | Description |
|---|---|
| `abs(x)` | Absolute value. |
| `sqrt(x)` | Square root. |
| `pow(base, exp)` | Exponentiation. |
| `clamp(x, lo, hi)` | `x` limited to the closed range `[lo, hi]`; throws when `lo > hi` or a bound is not a number. |
| `floor(x)` / `ceil(x)` / `trunc(x)` / `round(x[, digits])` | Round toward −∞, toward +∞, toward zero, or half away from zero (`round` accepts optional `digits` in `-15..=15`). |
| `sign(x)` | `-1.0`, `0.0` or `1.0` (preserving the sign of zero); `nan()` for `nan()`. |
| `exp(x)` / `ln(x)` / `log10(x)` / `log2(x)` | Exponentials and logarithms. |
| `sin(x)` / `cos(x)` / `tan(x)` | Trigonometric functions, radians. |
| `asin(x)` / `acos(x)` / `atan(x)` / `atan2(y, x)` | Inverse trigonometric functions, radians. `atan2` takes the conventional `(y, x)` order and answers with the angle of the vector `(y, x)`. |
| `hypot(x, y)` | `sqrt(x² + y²)` without intermediate overflow or underflow. |
| `is_nan(x)` / `is_inf(x)` | `true` for a NaN / an infinite argument. |
| `float_or(text, default)` | Parse `text` as a float, falling back to `default` when it is not a number. A numeric argument passes through unchanged. |
| `nan()` / `inf()` | The float constants NaN and +∞. |
| `min(a, b, ...)` / `min(list)` / `max(a, b, ...)` / `max(list)` | Minimum / maximum over 2+ numbers or a single list/tuple of numbers or strings. |
| `float_bits(x)` / `bits_float(i)` | IEEE-754 binary64 float ↔ raw 64-bit integer bit pattern (`float32_bits` / `bits_float32` for binary32). |
| `range(end)` / `range(start, end[, step])` | Integer range list (also produced by `start..end` range syntax, e.g. `for i in 0..5`). |
| `view_of(list_or_view[, offset[, len[, stride]]])` | Zero-copy strided `list_view` sharing the parent list's backing storage (`a.view(...)` is equivalent; mutating `v[i]` mutates the parent in place). |
| `join(list[, sep])` | Join list elements into a string with separator `sep` (default `""`). |
| `format(fmt, ...)` / `to_fixed(x[, decimals])` / `to_sci(x[, decimals])` | Formatted text (`{}`, `{:.2}`, `{:.2f}`, `{:.2e}`, `{:.4g}`), fixed-point decimals, and scientific notation. |
| `random_int(lo, hi)` | Random integer in `[lo, hi]` drawn from the OS CSPRNG (`/dev/urandom`, `RtlGenRandom`) with unbiased rejection sampling; throws if the platform has no entropy source. Safe for tokens, session ids and nonces (same contract as PHP's `random_int`). |
| `random_float()` | Uniform float in `[0.0, 1.0)`. **Not cryptographic** — backed by the per-thread xorshift PRNG; use `random_bytes` / `random_int` for security-sensitive values. |
| `random_normal()` | One sample from the standard normal distribution (Box–Muller). **Not cryptographic** — same xorshift PRNG as `random_float`. |
| `bit_and(a, b)` / `bit_or(a, b)` / `bit_xor(a, b)` | Integer bitwise and/or/xor as a function (the `&`, `\|`, `^` operators are the same operation). |
| `shl(a, n)` / `shr(a, n)` | Left/right shift as a function (`<<`, `>>`). |
| `fft(reals)` / `ifft(spec)` | Forward/inverse discrete Fourier transform over a real list; returns a map whose `re` and `im` keys hold `vector`s of the same length. Inputs are zero-padded to the next power of two; the transform length is capped at 2^24 samples (16 MiB of input), larger inputs throw, and the two working `f64` vectors are charged against the active memory budget. |

Float literals may use scientific notation: `1.5e3`, `1e-5`, `2E+4` are all
single float tokens. A literal too large for `f64` is a clean lexer error
rather than an infinity or a panic.

## Crypto & Passwords

| Function | Description |
|---|---|
| `sha256(s)` | SHA-256 (FIPS 180-4) of the UTF-8 bytes of `s`, lowercase hex — the same implementation the package layer uses to verify dependencies. |
| `sha384(s)` | SHA-384 (FIPS 180-4) of `s` (string or `bytes`), returning 96 lowercase hex characters. |
| `sha512(s)` | SHA-512 (FIPS 180-4) of the UTF-8 bytes of `s`, lowercase hex. `s` may be a string or `bytes`. Also the hash Ed25519 is built on. |
| `ed25519_keypair(seed)` | RFC 8032 Ed25519 keypair from a 32-byte hex seed; with no argument the seed comes from the OS entropy source. Returns `{ "public": hex64, "secret": hex128 }` (`secret = seed \|\| public`). |
| `ed25519_sign(secret_hex, msg)` | RFC 8032 Ed25519 signature of `msg` (string or `bytes`) under a 64-byte hex secret key; returns 128 lowercase hex chars. |
| `ed25519_verify(public_hex, msg, sig_hex)` | `true` when a 128-hex-char signature verifies under a 64-hex-char public key. Malformed input is `false`, never an error. |

Ed25519 caveat: the implementation is **not constant-time** (scalar
multiplication is branch-uniform, but field arithmetic is not hardened); fine
for verifying third-party data, but do not use it for secret-key operations in
hostile environments. Verification is strict: it rejects non-canonical `S`
values (`S >= L`, closing the `S + L` malleability class) and small-order
public keys (order 1/2/4/8), which is stricter than RFC 8032.
| `hmac_sha256(key, msg)` | RFC 2104 HMAC-SHA256 of `msg` under `key`, lowercase hex, over the standard 64-byte block. |
| `hmac_sha512(key, msg)` | RFC 2104 HMAC-SHA512 of `msg` under `key` (string or `bytes`), lowercase hex, over the 128-byte block. |
| `pbkdf2_sha256(password, salt, iterations)` | PBKDF2-HMAC-SHA256 (RFC 8018), 32-byte key as lowercase hex. `salt` is a string or bytes; `iterations` clamped to 1..=10_000_000. The primitive for password storage: store `(salt, iterations, hash)`. |
| `hkdf_sha256(ikm, salt, info, len)` | RFC 5869 HKDF-SHA256 key derivation (`salt`/`info` accept `null`, `string`, or `bytes`; `len` in `1..=8160`); returns `ok(bytes)` / `err(msg)` and wipes temporary key buffers. |
| `bcrypt_hash(password, cost=10)` | OpenBSD bcrypt password hash string (`$2b$...`). Cost must be 4..=18. |
| `bcrypt_verify(password, hash)` | Constant-time verification of password against bcrypt hash (`bool`). |
| `argon2(password, salt, time_cost, mem_cost_kib, parallelism, variant, key_len)` | Argon2 password hashing (RFC 9106); `variant` is `"i"`, `"d"`, or `"id"` (the aliases `"argon2i"`/`"argon2d"`/`"argon2id"` are accepted too). Returns lowercase hex string. |
| `scrypt(password, salt, n, r, p, key_len)` | scrypt key derivation (RFC 7914). Returns lowercase hex string. `key_len` must be 1..=1,048,576 bytes (the same cap the library-level PBKDF2 helper enforces before allocating). |
| `secure_compare(a, b)` | Constant-time string / byte equality check to mitigate timing side-channels (`bool`). |

## Encodings & Codecs

| Function | Description |
|---|---|
| `base64_encode(data)` / `base64_decode(text)` | RFC 4648 standard alphabet (+/, padded). `data` is a string or bytes; `decode` returns `bytes`. |
| `base64_url_encode(data)` / `base64_url_decode(text)` | URL-safe alphabet (-_, unpadded) — the JWT form. |
| `hex_encode(data)` / `hex_decode(text)` | Lowercase hex (two digits per byte); `decode` returns `bytes` and rejects odd lengths / non-hex characters. |
| `base32_encode(data)` / `base32_decode(text)` | RFC 4648 standard alphabet (A-Z2-7, padded); `decode` returns `bytes`. |

## Conversions & Codepoints

| Function | Description |
|---|---|
| `int(x)` | Convert to integer. |
| `float(x)` | Convert to float. `inf`, `-inf` and `nan` are accepted and behave as IEEE-754 values (`nan != nan`); `json_write` refuses to serialise them (`json_write: float inf cannot be written as JSON (non-finite)`) rather than emitting invalid JSON. |
| `string(x)` | Convert to a string representation. |
| `bool(x)` | Convert to boolean (truthiness). |
| `ord(s)` | Unicode codepoint of the first character of string `s` (`int`). |
| `chr(n)` | String containing the Unicode character with codepoint `n`. |

## Serialization & Binary Formats

| Function | Description |
|---|---|
| `json_parse(text)` | Parse strict RFC 8259 JSON into Spid3r values (including `\uXXXX` escapes and UTF-16 surrogate pairs; raw unescaped control characters U+0000–U+001F are rejected); nesting is capped at 512 levels. |
| `json_write(value[, opts])` / `json_stringify(value[, opts])` | Serialize a value to a JSON string (preserving map insertion order; nesting capped at 512). Optional 2nd arg: indent `int` (`0..=16`), `bool` (`true` = 2-space pretty), or opts map (`{"indent": 2, "allow_nan": true}` where `allow_nan` emits `null` for NaN/±inf instead of throwing). |
| `msgpack_encode(val)` / `msgpack_decode(bytes)` | MessagePack binary serialization. `encode` returns `bytes`; `decode` returns `ok(val)` or `err(msg)`. Map keys must be `null`, `bool`, `int`, or `string` — other key types (float, bytes, list, map) are an explicit decode error rather than being collapsed to `null`. `uint64` values above `i64::MAX` are rejected; `int64` (`0xd3`) keeps signed two's-complement semantics. |
| `cbor_encode(val)` / `cbor_decode(bytes)` | RFC 8949 Concise Binary Object Representation. `encode` returns `bytes`; `decode` returns `ok(val)` or `err(msg)`. Rejects `undefined` (`0xf7`), tagged values (major type 6), indefinite lengths, and map keys other than `null`/`bool`/`int`/`string`. |
| `pb_encode(map)` / `pb_decode(bytes)` | Protocol Buffers wire-format encoding and decoding. `map` maps field numbers to values or lists. Decode rejects varints longer than 64 bits (including a 10th byte with payload bits above bit 0) and length prefixes that overflow `usize`; wire-type-0 values are interpreted as two's-complement `int64`, matching the encoder. |

## Compression & Archives

| Function | Description |
|---|---|
| `crc32(data)` | Compute CRC-32 checksum (IEEE 802.3 standard) of string or `bytes` (`int`). |
| `adler32(data)` | Compute Adler-32 checksum (RFC 1950) of string or `bytes` (`int`). |
| `deflate(bytes)` / `inflate(bytes)` | Raw DEFLATE (RFC 1951) streaming compression / decompression (`ok(bytes)`). |
| `gzip_compress(bytes)` / `gunzip(bytes)` | GZIP format (RFC 1952) with CRC-32 integrity checking (`ok(bytes)`). |
| `zlib_compress(bytes)` / `unzlib(bytes)` | ZLIB format (RFC 1950) with Adler-32 checksum (`ok(bytes)`). |
| `zip_create(list_of_file_maps)` | Create in-memory `.zip` archive buffer: returns raw **`bytes`** directly and **throws** on invalid input (`LANG-F1`), whereas `zip_read` and `zip_list` return `Result` (`ok(...)` / `err(msg)`). Each item is `map("name", "...", "data", bytes_or_str)`. |
| `zip_list(zip_bytes)` | List filenames inside zip archive: `ok(list_of_names)` or `err(msg)`. |
| `zip_read(zip_bytes)` | Extract files from archive into a map of `name -> bytes`: `ok(map)` or `err(msg)`. |

## Media & Document Formats

| Function | Description |
|---|---|
| `png_encode(width, height, channels, pixel_bytes)` | Encode raw uncompressed pixel data into standard PNG file bytes (supports 1, 3, or 4 channels). |
| `png_decode(png_bytes)` | Decode PNG bytes: returns `ok(map("width", w, "height", h, "channels", c, "data", bytes))` or `err(msg)`. |
| `wav_encode(sample_rate, channels, bits_per_sample, samples_bytes)` | Encode PCM audio into RIFF WAV file bytes (supports 8, 16, 24, 32-bit PCM). |
| `wav_decode(wav_bytes)` | Decode WAV bytes: returns `ok(map("sample_rate", sr, "channels", ch, "bits", b, "data", bytes))`. |
| `pdf_write(ops_list, width=595, height=842)` | Generate standard PDF 1.4 document `bytes` from PDF content stream operator strings. |
| `pdf_escape(text)` | Escape string for PDF string literals (escaping `\`, `(`, `)`). |

## Memory & Garbage Collection

| Function | Description |
|---|---|
| `gc_collect()` | Run one cycle-collection pass and return the number of cells swept (`int`). Engine-internal: tree/VM reclaim acyclic garbage eagerly and cycles at auto-collection points; native (arena model) reclaims nothing by construction and returns 0. Portable guarantee: safe on every engine, live data always survives. See `docs/GC.md`. |
| `gc_live_cells()` | Return the engine's tracked-cell count (`int`). Engine-internal: live-set size on tree/VM, roughly the all-time count on native. Exempt from byte-parity (ENGINE_CONTRACT exemption #4) — print only portable facts (types, positivity, survival), never raw counts. See `docs/GC.md`. |
| `weak(ref)` | Create a non-owning weak pointer to a `ref(v)` interior-mutable cell. |
| `deref(weak)` | Dereference a weak pointer: returns target `Value` or `null` if the reference target has been collected. |

## Process & entropy

| Function | Description |
|---|---|
| `random_bytes(n)` | `ok(bytes)` from the OS CSPRNG (`/dev/urandom`, `RtlGenRandom`). **Use this for tokens.** `random_int` is backed by the same OS CSPRNG; `random_float`/`random_normal` remain xorshift seeded from the clock — fine for sampling, unsuitable for anything an attacker can guess at. |
| `shutdown_requested()` | True once SIGINT (or SIGTERM on Unix) has been seen, or `request_shutdown()` was called. Installs the handler on first call; a second signal aborts the process. |
| `request_shutdown()` | Set the flag (an admin endpoint, a supervisor, a test). |
| `reset_shutdown()` | Clear the flag. |

## Runtime configuration & diagnostics

| Function | Description |
|---|---|
| `spid3rinfo()` | Map of runtime information (version, OS, config, modules, memory). Modes: `spid3rinfo("html")`, `spid3rinfo("json")`, `spid3rinfo("text")`, `spid3rinfo("map", no_redact)`. Sensitive values are redacted by default. |
| `config_get(key)` | Live `spid3r.ini` value as a string, or `null`. Sensitive-looking keys are redacted (a stable hash). |
| `config_set(key, value)` | Set a known key in the live configuration (validated). Note: `security.basedir`, `security.disable_natives` and `modules.disable` are enforced from a per-process snapshot, so changing them (or `config_reload()`) does not widen or re-narrow the running policy — the next process start applies the new values. |
| `config_reload()` | Re-read `spid3r.ini`; returns the path that was loaded (or empty). |

## Networking & HTTP

Built directly on `std::net` with zero third-party dependencies. Sockets are represented as integer handles.

| Function | Description |
|---|---|
| `tcp_listen(addr)` | Bind a TCP listener (`ok(listener_id)` / `err(msg)`). Use `"127.0.0.1:0"` to pick a free port. |
| `tcp_accept(listener_id)` | Accept an incoming connection (`ok(conn_id)` / `err(msg)`). Blocks until a client connects. |
| `tcp_accept_timeout(listener_id, timeout_ms)` | Bounded accept: `ok(conn_id)`, `null` when nothing connected before the deadline, or `err(msg)`. The listener is briefly non-blocking and restored afterwards. A server loop should use this rather than `tcp_accept`: a blocked `accept` cannot be interrupted reliably (closing the listener to wake it is best-effort, and failed on Windows), so polling gives shutdown a bound the loop owns. |
| `tcp_connect(addr[, timeout_ms])` | Connect to a remote TCP host (`ok(conn_id)` / `err(msg)`), with optional positive `timeout_ms` connect deadline (default 10s). |
| `tcp_read(conn_id, max_bytes)` | Read up to `max_bytes` (`ok(text)`). Returns `ok("")` on peer close. |
| `tcp_read_bytes(conn_id, max_bytes)` | Read up to `max_bytes` raw bytes without UTF-8 lossy replacement (`ok(bytes)`); empty `bytes()` on peer close. |
| `tcp_write(conn_id, text)` | Write UTF-8 string data (`ok(bytes_written)` / `err(msg)`). |
| `tcp_close(handle)` | Close a connection or listener; returns `true` if handle was open. |
| `tcp_shutdown(conn_id, how)` | Half-close `"read"`, `"write"`, or `"both"` direction (`ok(null)` / `err(msg)`). |
| `tcp_set_nodelay(conn_id, on)` | Enable/disable `TCP_NODELAY` (`ok(null)` / `err(msg)`). |
| `tcp_local_addr(handle)` | Bound local address string (`ok("127.0.0.1:port")`). |
| `tcp_peer_addr(conn_id)` | Peer remote address string (`ok("ip:port")`). |
| `tcp_set_timeout(conn_id, ms)` | Set socket read/write timeout in milliseconds (`0` disables). |
| `tcp_read_exact(conn_id, n)` | Block until `n` bytes arrive (or the peer closes); `ok(bytes)`. The primitive for length-prefixed framing (FastCGI records, binary protocols). |
| `tcp_write_bytes(conn_id, bytes)` | Write raw bytes; `ok(bytes_written)`. |
| `bytes_concat([b1, b2, ...])` | Join bytes/strings into one `bytes` value. `+` is not defined on bytes, and pushing ints one at a time is O(n) allocations. |
| `tcp_recv_to_file(conn_id, path)` | Stream the connection to a file until the peer closes; `ok(bytes_written)`. The bytes never pass through a Spid3r string, so a binary download is byte-exact (`tcp_read` is UTF-8 **lossy** and would replace `0x80`/`0xFF` with U+FFFD). A partial file is left on a read error, deliberately. |
| `tcp_send_file(conn_id, path)` | Stream a file to the connection; `ok(bytes_written)`. Leaves the handle open — the caller closes it (FIN is what an FTP data connection needs). |
| `tcp_poll([conn_ids], timeout_ms)` | Readiness wait: blocks until at least one listed connection is readable/writable or the timeout expires (`0` = do not wait); returns `ok(map("readable", [...], "writable", [...]))` with connection ids. Backed by the platform readiness call (`WSAPoll` on Windows, `poll(2)` on Unix) — the OS wakes the caller the moment a socket is ready, and nothing is read ahead. A probe-loop fallback covers a failed platform call. |
| `dns_lookup(host)` | Resolve hostname to deduplicated deterministic list of IP strings (`ok([ip, ...])` / `err(msg)`). Enforces `--sandbox` / `deny_network` (`err` on `wasm32`). |
| `udp_bind(addr)` | Bind a UDP socket (`port 0` = ephemeral); returns `ok(handle)`. |
| `udp_local_addr(handle)` | Local address string (`ok("ip:port")`). |
| `udp_send_to(handle, addr, data)` | Send one datagram (`string` UTF-8 bytes or raw `bytes`); `ok(bytes_written)`. |
| `udp_recv_from(handle, max)` | Block for one datagram; `ok([text, "sender-ip:port"])`. Invalid UTF-8 → U+FFFD. |
| `udp_recv_bytes(handle, max)` | Block for one raw datagram; `ok([bytes, "sender-ip:port"])` without UTF-8 replacement. |
| `udp_set_timeout(handle, ms)` | Set UDP socket read/write timeout in milliseconds (`0` disables); `ok(null)`. |
| `udp_join_multicast(handle, group, iface)` / `udp_leave_multicast(...)` | Join/leave an IPv4 multicast group (`iface` `"0.0.0.0"` = default route). |
| `udp_set_multicast_ttl(handle, ttl)` | Outgoing multicast hop count (0..=255). |
| `udp_set_broadcast(handle, on)` | Enable/disable broadcast sends. |
| `ws_connect(url[, opts])` | WebSocket client (RFC 6455): `ws://` handshake with accept-key verification; returns `ok(handle)`. Optional `opts` map takes the TLS client options (`ca_cert`, `ca_pem`, …) plus `"timeout_ms"` (positive int) bounding the TCP connect and the handshake read (default 10 s). (`wss://` needs the `tls` feature build — not available in the zero-dependency default.) |
| `ws_accept(conn_id[, timeout_ms])` | Server side: upgrade an accepted TCP connection; returns `ok(handle)`. The handshake read has a deadline: `timeout_ms` when given (`0` disables; negative throws), otherwise the connection's `tcp_set_timeout` value, otherwise `net.timeout_ms` (default 30 s). |
| `ws_send(handle, text)` | Send one text frame; `ok(bytes_written)`. Client→server frames are masked, server→client frames are unmasked (RFC 6455 §5.1). |
| `ws_send_bytes(handle, data)` | Send one BINARY frame (opcode 0x2); `data` is a bytes value or a string. Same masking rules as `ws_send`. |
| `ws_recv(handle)` | `ok(text)` (binary frames arrive as bytes), `ok(null)` at close; pings are auto-answered, fragments reassembled. |
| `ws_close(handle)` | Send a close frame and shut the socket. |
| `udp_close(handle)` | Close the socket; `true` if it was open. |
| `http_read_request(conn_id)` | Read and parse an HTTP 1.1 request (`ok(req)` map with method, path, query, headers, body). |
| `http_write_response(conn_id, status, headers, body[, keep_alive])` | Send an HTTP 1.1 response (`ok(bytes_sent)`). Starting a new response resets the connection's chunked-response state. |
| `http_write_response_chunk(conn_id, bytes, final)` | Emit one HTTP/1.1 chunked-transfer frame (`ok(bytes_written)` / `err(msg)`); `final = true` appends the terminating `0\r\n\r\n`. A chunk payload is capped at `net.max_body` (default 8 MiB), and any write after the terminating chunk on the same connection returns `err` until a new response is started with `http_write_response` / `http_respond_json`. |
| `http_fetch(method, url, headers?, body?, opts?)` | High-level HTTP client (`method` first, e.g. `"GET"`, then `url`). Returns `ok(res)` map with `status` (int), `headers` (map with lowercase keys), `body` (string), and `body_bytes` (bytes). Follows 301/302/303/307/308 redirects by default (up to 10 hops, stripping `Authorization`/`Cookie` cross-origin). Optional `opts` map accepts `"follow_redirects"` (bool), `"max_redirects"` (0..=20), `"ca_cert"`, `"ca_pem"`, `"client_pkcs12"`, `"client_passphrase"`, `"min_protocol"` (`"tls1.2"`/`"tls1.3"`), `"insecure_skip_verify"` (bool, default `false`), `"timeout_ms"` (int > 0 per-request deadline), `"unix_socket"` (HTTP over `UnixStream` on Unix), and `"out_file"` (stream response straight to disk via `fs_policy` + Windows reserved-device check, returning `bytes_written` and `out_file`). `https://` requires `--features tls`. |
| `tls_peer_cert(conn_id)` | Returns `ok(der_bytes | null)` (leaf peer certificate in DER format for SHA-256 fingerprint auditing) or `err(msg)` on TLS connections (`--features tls`). |
| `url_decode(s)` | Decode percent-encoded string (with form `+` as space). |
| `url_encode(s)` | Percent-encode string adhering to RFC 3986. |

## Introspection

| Function | Description |
|---|---|
| `len(x)` | Length of a collection or string. For `string`, `len(s)` counts **Unicode scalar values** (characters), not UTF-8 bytes — use `s.byte_len()` or `len(bytes(s))` for HTTP `Content-Length` and binary framing (`LANG-F3`). Note also that `string(b)` on `bytes` formats `"bytes(N)"`; use `b.to_string()` to decode UTF-8 bytes to text. |
| `type_of(x)` | The type name of a value (`int`, `list`, …). |

## Binary I/O & NumPy `.npy`

| Function | Description |
|---|---|
| `read_bytes(path)` | Read binary file into `ok(bytes)` / `err(msg)`. |
| `write_bytes(path, bytes)` | Write `bytes` buffer into binary file; returns `ok(null)` / `err(msg)`. |
| `save_npy(path, matrix_or_vector)` | Save a `matrix` (2D) or `vector` (1D) into NumPy `.npy` v1.0 little-endian format. |
| `load_npy(path)` | Load NumPy `.npy` file into `ok(vector)` (1D) or `ok(matrix)` (2D). |

## RFC-4180 CSV

| Function | Description |
|---|---|
| `parse_csv(text, opts?)` | Parse CSV string into `ok(map("headers", list, "rows", list_of_lists))`. Quoted fields, leading-zero identifiers (`"007"`), scientific-notation IDs (`"1e5"`), trailing-zero decimals (`"1.50"`), and `"-0"` are preserved as strings; unquoted lossless scalars infer `int`/`float`/`bool`/`null`. `opts` supports `"delimiter"`, `"has_header"`, and `"infer_types"` (set `false` to keep every cell as `string`). |
| `read_csv(path, opts?)` | Read and parse CSV file at `path`. |
| `write_csv(path, headers, rows, opts?)` | Write RFC-4180 formatted CSV data to `path`. Optional 4th argument `opts` map supports `"delimiter"` (1-char string, default `","`) and `"sanitize"` (`bool`, default `false`; when `true`, prefixes string cells starting with `=`, `+`, `-`, `@`, `\t`, or `\r` with `'` to neutralize spreadsheet formula injection — `V11`). |

## Regular Expressions (Thompson NFA)

Zero-dependency linear-time regex matching. Supports `.`, `*`, `+`, `?`, `{n}`, `{n,}`, `{n,m}`, `^`, `$`, character classes `[...]`/`[^...]`, `\d`, `\w`, `\s`, `\D`, `\W`, `\S`, alternation `|`, and grouping `()`.

**Matching semantics (POSIX leftmost-longest):** Because the engine is a linear-time Thompson NFA rather than a backtracking PCRE engine, alternation chooses the **leftmost-longest** match rather than PCRE's leftmost-first branch. For example, `regex_find("a|ab", "ab")` returns `some("ab")` (whereas PCRE, JavaScript, Python, and Go return `"a"`). `regex_match`, `regex_find`, `regex_find_all`, `regex_replace`, `regex_split` and `regex_captures` all use this same selection, so `regex_captures(...)[0]` always equals `regex_find(...)` for the same pattern and input. Zero-width matches at end-of-input are replaced by `regex_replace` (e.g., `regex_replace("$", "ab", "X")` yields `"abX"`). A reversed character-class range such as `[z-a]` is a compile error, not a silently swapped range.

Compile-time limits: a single quantifier may not exceed `{1000}`, and the parsed pattern may not exceed 500 000 nodes. Both abort the call with a catchable error (`try { … } catch e { … }`), never a silent blowup. Bounded repeats are unrolled at parse time, so nesting multiplies them — `((a{1000}){1000}){1000}` is 23 characters but would expand to ~1e9 nodes, and is rejected before it allocates. Treat a pattern as untrusted input.

| Function | Failure mode | Description |
|---|---|---|
| `regex_match(pattern, text)` | `throws` (invalid/oversized pattern) | Test if `pattern` matches `text`; returns `bool`. An invalid or oversized pattern aborts with a catchable error. |
| `regex_find(pattern, text)` | `option` / `throws` (bad pattern) | Find first match (leftmost-longest); returns `some(matched_str)` or `none`. |
| `regex_find_all(pattern, text)` | `throws` (bad pattern) | Find all non-overlapping matches; returns `list` of matching strings. |
| `regex_replace(pattern, text, repl)` | `throws` (bad pattern) | Replace all occurrences of `pattern` with `repl` (including trailing zero-width matches). |

## Date & Time (Howard Hinnant Civil Calendar)
Monotonic and epoch time conversion with high-precision civil calendar math.

| Function | Description |
|---|---|
| `unix_time()` | Current Unix epoch timestamp in whole seconds (`int`). In `spid3r.wasm`, reads the host-seeded clock (`spid3r_wasm_set_epoch_ms(Date.now())`, called automatically by `web/spid3r.js`; returns `0` if unseeded, never traps). |
| `now_ms()` | Monotonic millisecond clock (`int`) — for measuring elapsed time. |
| `unix_ms()` | Current Unix epoch timestamp in milliseconds (`int`). Safe on `spid3r.wasm` via host-seeded epoch clock. |
| `datetime_parts(epoch_sec)` | Decompose Unix timestamp into map (`year`, `month`, `day`, `hour`, `minute`, `second`, `weekday`). Supports negative and leap-year timestamps. Parts are localized by `runtime.timezone` (`spid3r.ini`); UTC by default. |
| `datetime_from_parts(y, m, d, h, min, s)` | Convert civil date-time components into epoch seconds (`int`). Civil parts are interpreted in `runtime.timezone` (`spid3r.ini`); UTC by default. |
| `format_datetime(epoch_sec, fmt_str)` | Strftime-style formatting in the default zone `runtime.timezone` (`spid3r.ini`); UTC by default. Specifiers: `%Y` `%m` `%d` `%e` `%H` `%I` `%M` `%S` `%p` `%a` `%A` `%b` `%B` `%j` `%w` `%u` `%z` (`+0600` for `Asia/Dhaka`, `+0000` in UTC) `%Z` (the zone abbreviation, e.g. `+06:00` for a fixed offset, `CET` for `Europe/Berlin`, `UTC` in UTC) `%F` `%T` `%%`. Pass an explicit zone to `tz_format()` to override per call. |

## Time Zones (IANA tzdata 2026e)

Backed by `src/stdlib/tzdata.bin`, generated by `tools/gen_tzdata.py`: 343 canonical zones plus 255 links,
transitions authoritative from 1900-01-01 to 2100-12-31, every zone verified against CPython's `zoneinfo`.
The blob is parsed once on first use; a program that never touches a zone pays nothing.

| Function | Description |
|---|---|
| `tz_names()` | Sorted list of every zone and link name (598). |
| `tz_info(zone, ts)` | `ok({zone, offset, abbr, isdst})` / `err("unknown time zone ...")`. `offset` is seconds east of Greenwich. |
| `tz_parts(zone, ts)` | `ok({year, month, day, hour, minute, second, weekday, offset, abbr, isdst})` — civil time in that zone. |
| `tz_from_parts(zone, y, mo, d, h, mi, s)` | Wall clock -> epoch seconds. A repeated hour resolves to the **earlier** instant; a nonexistent time (DST gap) moves forward past the gap. |
| `tz_format(zone, ts, fmt)` | `format_datetime` in a zone: `%z` is that zone's offset and `%Z` its abbreviation. |
| `tz_version()` | The tzdata release, e.g. `"2026e"`. |

## Unicode Normalization & Case Folding (UCD 15.1)

Tables generated by `tools/gen_unicode_tables.py` from CPython's `unicodedata`; the algorithm is UAX #15 in
`src/stdlib/unicode.rs` (recursive decomposition, canonical ordering, composition with the blocking rule,
algorithmic Hangul). Surrogates are not representable in Spid3r strings, so they are absent from the tables.

| Function | Description |
|---|---|
| `unicode_normalize(text, form)` | `form` is `"NFC"`, `"NFD"`, `"NFKC"` or `"NFKD"` (case-insensitive). Use this to canonicalize string keys before inserting into a `map` (map keys compare exact UTF-8 bytes, so NFC and NFD are distinct — `V13`). |
| `unicode_is_normalized(text, form)` | True when `text` is already in that form. |
| `unicode_casefold(text)` | Full case folding (UCD `CaseFolding.txt`, C+F): `"ß"` -> `"ss"`, `"İ"` -> `"i"` + U+0307. |
| `unicode_strip_marks(text)` | NFD with every combining mark removed — the search-folding primitive. |
| `unicode_combining_class(ch)` | Canonical combining class of one character (0 for starters). |
| `unicode_version()` | The UCD version the tables were built from, e.g. `"15.1.0"`. |

---

# First-Party Standard Library Modules (`./stdlib/`)

Spid3r includes 31 zero-dependency standard library modules located in `./stdlib/`. These modules are automatically searched by `modules::default_module_dirs()` and can be imported using flat (`import "name";`) or namespaced (`import "name" as alias;`) imports. Every module runs identically across both the tree-walk interpreter and the bytecode VM.

```matrix
import "web" as w;
import "stats" as st;
import "toml" as toml;
import "yaml" as yml;
```

---

## 1. `web.matrix` — Express Alternative

Built on core networking and crypto primitives (`tcp_listen`, `tcp_accept`, `http_read_request`, `http_write_response`, `url_decode`, `json_parse`, `json_write`, `hmac_sha256`, and `bytes`).

### WebApp Router

| Method | Signature | Description |
|---|---|---|
| `web_app()` | `() -> WebApp` | Create a new WebApp router instance. |
| `app.get(path, handler)` | `(string, fn(req) -> res) -> null` | Register a `GET` route. Supports `:param` wildcards (e.g., `/users/:id`) and `*` catch-all. |
| `app.post(path, handler)` | `(string, fn(req) -> res) -> null` | Register a `POST` route. |
| `app.put(path, handler)` | `(string, fn(req) -> res) -> null` | Register a `PUT` route. |
| `app.delete(path, handler)` | `(string, fn(req) -> res) -> null` | Register a `DELETE` route. |
| `app.use(middleware)` | `(fn(req) -> res?) -> null` | Register middleware. Returning a response halts further execution. |
| `app.handle(req)` | `(map) -> map` | Route a request dictionary and return a response dictionary. |
| `app.listen(addr)` | `(string) -> null` | Start an HTTP server listening on `addr` (e.g., `"127.0.0.1:8080"`). Dispatches incoming connections concurrently. |

### Helpers & Utilities

| Function | Signature | Description |
|---|---|---|
| `parse_query(qs)` | `(string) -> map` | Parse a URL query string (`name=Alice+Smith&role=admin`) into key-value pairs with automatic percent-decoding. |
| `parse_form(body)` | `(string) -> map` | Parse an `application/x-www-form-urlencoded` body string into a map. |
| `json_response(status, data)` | `(int, value) -> map` | Create an HTTP response map with `status`, JSON body, and `Content-Type: application/json`. |
| `html_response(status, html)` | `(int, string) -> map` | Create an HTTP response map with HTML body and `Content-Type: text/html; charset=utf-8`. |
| `text_response(status, text)` | `(int, string) -> map` | Create an HTTP response map with plain text body. |
| `redirect_response(url, status)` | `(string, int?) -> map` | Create a 302/301 redirect response with `Location` header. |
| `escape_html(s)` | `(string) -> string` | Escape HTML special characters (`&`, `<`, `>`, `"`, `'`). |
| `render_template(tpl, ctx)` | `(string, map) -> string` | Render a mustache-style `{{ key }}` HTML template with automatic HTML escaping. Each value is substituted exactly once and is never re-scanned, so template syntax inside a value stays literal text; `{{{ key }}}` interpolates without escaping. |
| `parse_cookies(req_or_hdr)` | `(map or string) -> map` | Parse HTTP `Cookie` header into key-value pairs. |
| `set_cookie(res, name, val, opts)` | `(map, string, val, map?) -> map` | Append `Set-Cookie` header with options (`path`, `max_age`, `same_site`, `http_only`, `secure`). |
| `jwt_sign(payload, secret)` | `(map, string) -> string` | Sign a JWT using HMAC-SHA256 and strict unpadded base64url. `secret` must be a string of at least 32 bytes (RFC 7518 §3.2 for HS256); shorter secrets throw. |
| `jwt_verify(token, secret)` | `(string, string) -> result` | Verify an HS256 JWT and return `ok(payload_map)` or `err(msg)`. Segments must be canonical unpadded base64url (padding, whitespace, non-URL-safe characters, and non-canonical trailing bits are rejected); a `crit` header is rejected (no extensions are supported, RFC 7515 §4.1.11); `secret` must be ≥ 32 bytes; `exp`/`nbf` use a 60 s skew allowance. |

---

## 2. `stats.matrix` — Statistics

Built on native `vector` reductions and mathematical kernels.

| Function | Signature | Description |
|---|---|---|
| `mean(x)` | `(vector or list) -> float` | Arithmetic mean. |
| `median(x)` | `(vector or list) -> float` | Median value. |
| `mode(x)` | `(vector or list) -> value` | Most frequent element. |
| `variance(x, ddof?)` | `(vector or list, int?) -> float` | Sample (ddof=1) or population (ddof=0) variance. |
| `std(x, ddof?)` | `(vector or list, int?) -> float` | Standard deviation. |
| `percentile(x, p)` | `(vector or list, float) -> float` | $p$-th percentile with linear interpolation. |
| `quantile(x, q)` | `(vector or list, float) -> float` | Quantile for $q \in [0.0, 1.0]$. |
| `iqr(x)` | `(vector or list) -> float` | Interquartile range ($Q_3 - Q_1$). |
| `covariance(x, y)` | `(vec, vec) -> float` | Sample covariance between two variables. |
| `pearson(x, y)` | `(vec, vec) -> float` | Pearson correlation coefficient $r \in [-1, 1]$. |
| `spearman(x, y)` | `(vec, vec) -> float` | Spearman rank correlation with tie handling. |
| `zscore(x)` | `(vector or list) -> vector` | Standardize data to zero mean and unit variance. |
| `normal_pdf(x, mu?, sigma?)` | `(float, float?, float?) -> float` | Gaussian probability density function. |
| `normal_cdf(x, mu?, sigma?)` | `(float, float?, float?) -> float` | Gaussian cumulative distribution function ($< 1.5 \times 10^{-7}$ error). |
| `t_test_ind(a, b)` | `(vec, vec) -> map` | Two-sample independent t-test (returns `statistic`, `df`, `pvalue`). |
| `chi_square(obs, exp?)` | `(vec, vec?) -> map` | Chi-square goodness-of-fit test. |
| `train_test_split(X, y, ratio?, seed?)` | `(any, any, float?, int?) -> map` | Random Fisher-Yates train/test split. |

---

## 3. `smtp.matrix` — Mail (RFC 5321 + RFC 5322)

An ESMTP client and a message builder. Transport is `tcp_*`; **there is no TLS stream native**, so this
client is cleartext-only and says so instead of downgrading silently.

| Function | Description |
|---|---|
| `smtp_connect(host, port, opts?)` | Connect, read the greeting, send `EHLO` (falling back to `HELO`). `ok(SmtpClient)` / `err(msg)`. opts: `timeout_ms` (30000), `helo` ("localhost"), `allow_plaintext_auth` (false), `tls` (false — **`true` always fails**, because STARTTLS cannot be negotiated). |
| `smtp_message(spec)` | Build `{headers, body, envelope_from, envelope_to}`. spec: `from`, `to`, `cc`, `bcc`, `reply_to`, `subject`, `text`, `html`, `attachments` (list of `{path}` / `{data}` / `{content}` + optional `name`, `content_type`), `headers`, `date`, `message_id`. Chooses `text/plain`, `multipart/alternative`, or `multipart/mixed`; encodes non-ASCII bodies as base64, subjects as RFC 2047 encoded words, non-ASCII filenames as RFC 2231; **rejects** header injection and malformed addresses rather than escaping them. Bcc appears in the envelope only. |
| `smtp_render(msg)` | The exact DATA payload (CRLF, no dot-stuffing — `send` does that). |
| `smtp_header(msg, name, value)` | Add or replace one header line. |
| `smtp_send(config, msg)` | Connect, optionally `AUTH PLAIN` (`user`/`password`), send, quit. `ok(receipt)` with `code`, `text`, `recipients`, `bytes`. |

`SmtpClient` methods: `hello(name)`, `capabilities()`, `supports(cap)`, `auth_plain(user, pass)`,
`auth_login(user, pass)`, `send(msg)`, `send_raw(from, rcpts, text)`, `noop()`, `reset()`, `verify(addr)`,
`quit()`, `close()`. Every method returns `ok`/`err` except the authentication ones, which throw with an
explanation when the channel is cleartext.

## 6. `ftp.matrix` — FTP (RFC 959 + EPSV/MLSD)

| Function | Description |
|---|---|
| `ftp_connect(host, port, opts?)` | Greeting, `FEAT`, login, `TYPE`. opts: `user` ("anonymous"), `password`, `timeout_ms`, `type` ("I"), `epsv` (true), `pasv_host`, `allow_plaintext_auth` (false). |
| `ftp_with(host, port, opts, fn(client) { ... })` | Connect, run the callback, quit (or close on error). |
| `retr(remote, local)` / `stor(local, remote)` | Binary transfers through `tcp_recv_to_file` / `tcp_send_file`; `ok(bytes)`. |
| `retr_text(remote)` / `stor_text(remote, text)` | Text transfers (UTF-8; use the binary pair for anything else). |
| `list(path?)` / `names(path?)` | `MLSD` when advertised, otherwise `LIST` (Unix and DOS shapes parsed); entries are `{name, type, size, mode, modified, raw}`. |
| `pwd()`, `cwd(p)`, `cdup()`, `mkd(p)`, `rmd(p)`, `dele(p)`, `rename(a, b)`, `size(p)`, `type(m)`, `noop()`, `quit()`, `close()` | Control-channel operations, each returning `ok(...)`/`err(msg)`. |

Non-anonymous logins require `allow_plaintext_auth: true`, and are refused outright when the server advertises
`AUTH TLS` (the upgrade cannot be taken).

---

## 5. `tz.matrix` — IANA time zones

| Function | Description |
|---|---|
| `tz_zones(prefix?)` | Every zone and link, optionally filtered by prefix (`"Asia/"`). |
| `tz_valid(zone)` | True when the zone or a link to it exists. |
| `tz_offset(zone, ts)` / `tz_abbr(zone, ts)` / `tz_is_dst(zone, ts)` | Offset in seconds, abbreviation, DST flag. |
| `tz_diff(a, b, ts)` | Offset difference between two zones at one instant. |
| `tz_parts_of(zone, ts)` | The civil-parts map (as `tz_parts`). |
| `tz_make(zone, y, mo, d, h, mi, s)` | Wall clock -> epoch seconds. |
| `tz_wall_in(from, to, y, mo, d, h, mi, s)` | Same instant, the other zone's civil parts. |
| `tz_iso(zone, ts)` | `"2025-10-21T00:40:00+02:00"`. |
| `tz_describe(zone, ts)` | `"Mon 2025-10-20 18:40:00 EDT -0400"`. |
| `tz_http_date(ts)` | RFC 7231 IMF-fixdate in GMT, for HTTP headers. |
| `tz_day_bounds(zone, ts)` | `{start, end, hours}` for the local day — 23, 24 or 25 hours. |
| `tz_add_days(zone, ts, n)` | Shift by whole days keeping the wall clock (DST-safe). |
| `tz_data_version()` | The tzdata release. |

## 9. `unicode.matrix` — normalization and comparison

| Function | Description |
|---|---|
| `unicode_nfc/nfd/nfkc/nfkd(text)` | The four normalization forms. |
| `unicode_is_nfc(text)` | Shorthand for `unicode_is_normalized(text, "NFC")`. |
| `unicode_equal(a, b)` | Canonical equivalence (`NFC(a) == NFC(b)`). |
| `unicode_caseless_equal(a, b)` | UAX #31 default caseless matching (fold, then compare). |
| `unicode_search_key(text)` | Case-folded, mark-stripped form for a forgiving search index. |
| `unicode_sort_key(text, level?)` | List of code points to sort on; `level` 1/2/3 (default 3). |
| `unicode_compare(a, b, level?)` | -1 / 0 / 1 at the given strength. |
| `unicode_compare_keys(ka, kb)` | Compare two precomputed sort keys. |
| `unicode_sort(strings, level?)` | New sorted list, stable at equal keys. |
| `unicode_cluster_len(text)` | Base characters plus mark runs (not UAX #29). |
| `unicode_truncate(text, n)` | Cut to `n` clusters without splitting a mark off its base. |
| `unicode_slug(text)` | ASCII slug: `"Crème Brûlée"` -> `"creme-brulee"`. |

**Not UCA/DUCET.** Within a strength, order is by code point, so `é` sorts after `z`; there is no per-locale
tailoring and no CLDR data (month/weekday names are English). That is stated, not approximated.

---

## 10. `multipart.matrix` — file uploads

| Function | Description |
|---|---|
| `multipart_parse(body_bytes, content_type)` | Native: `ok({boundary, parts})`; each part is `{name, filename, content_type, headers, data, size, text}`. |
| `multipart_build(boundary, parts)` | Native: encode parts back into a body (clients, tests). |
| `multipart_form(req)` | `ok({fields, files, parts, boundary})` from a request (reads `body_bytes`, not the lossy `body`). |
| `multipart_file(form, name)` / `multipart_field(form, name, dflt)` | Lookups. |
| `multipart_safe_name(filename)` | Basename only, control characters dropped, Windows-illegal characters replaced, `.`/`..` rejected. |
| `multipart_save(part, dir, opts?)` / `multipart_save_all(form, dir, opts?)` | Write to `dir`; a collision becomes `name-1.ext` unless `overwrite: true`. |

Requests now carry `body_bytes` alongside `body`: the string view is lossy UTF-8, so an uploaded PNG must be
read from the bytes.

## 11. `session.matrix` — server-side sessions

| Function | Description |
|---|---|
| `session_store(secret, opts?)` | `ok(SessionManager)`. opts: `cookie_name` ("sid"), `ttl` (86400), `idle` (1800), `dir`, `secure`, `same_site` ("Lax"). Secret must be ≥16 chars. |
| `store.middleware()` | `fn(req, next)`: loads or creates `req["session"]`, saves after the handler, sets the cookie for a new session. |
| `store.load(req)` / `store.start(req, data)` / `store.save(s)` | Explicit control. `start` always mints a new ID (fixation defence). |
| `store.destroy(req)` / `store.destroy_id(id)` | Revoke; `destroy` returns the clearing cookie. |
| `store.flash(s, key, v)` / `store.flash_take(s, key)` | One-shot data across a redirect. |
| `store.count()` / `store.prune()` | Live rows; drop expired ones. |

## 12. `middleware.matrix` — the middleware library

Every function returns `fn(req, next)`; register with `app.use_next(...)`. Order matters: recover first,
access-log last.

| Function | Description |
|---|---|
| `mw_recover(opts?)` | A throwing handler becomes a 500 (message logged, never sent). |
| `mw_request_id(opts?)` | `req["request_id"]` + `x-request-id` response header. |
| `mw_access_log(opts?)` | method, path, status, duration, bytes, remote. `skip` ignores prefixes like `/healthz`. |
| `mw_security_headers(opts?)` | nosniff, frame-options, referrer-policy, COOP, optional CSP/HSTS. |
| `mw_cors(opts?)` | Origin/methods/headers/credentials, and a real preflight answer (204). |
| `mw_gzip(opts?)` | gzip text-ish responses above `min_bytes` when the client accepts it; adds `Vary`. |
| `mw_etag(opts?)` | Weak ETag from the body hash (raw bytes for a `bytes` body, text for a string); `If-None-Match` becomes a 304. |
| `mw_body_limit(max_bytes)` | 413 before the handler runs; checks both `content-length` and the body actually buffered on the request (so chunked requests are limited too). |
| `mw_basic_auth(user, password)` | `secure_compare`, 401 with `WWW-Authenticate`. |
| `mw_rate_limit(opts?)` | Fixed-window per remote address; 429 with `Retry-After`. |
| `mw_chain([...])` | Compose several into one. |

## 13. `fastcgi.matrix` — the nginx/Apache front door

| Function | Description |
|---|---|
| `fastcgi_serve(addr, dispatch, opts?)` | Listen and serve FastCGI forever. |
| `fastcgi_serve_on(listener, dispatch, opts?)` | Same, on a listener you bound (port 0 in tests). |
| `fastcgi_connection(conn, dispatch, opts?)` | Handle one connection (keep-connection honoured). |

opts: `log` (true), `watch_signals` (true). The request map is the same one the HTTP server builds, so
`web_app().handle` plugs straight in.

## 14. `mock.matrix` — test doubles

| Function | Description |
|---|---|
| `stub(value)` / `stub_throws(msg)` | A callable that ignores its arguments (accepts 0–4) and returns `value`, or throws. |
| `mock0/mock1/mock2/mock3(impl)` | A recording double: returns `{call, log}`. Arity-specific because a closure sees only the parameters it declares. |
| `mock_list(impl)` | The variadic form: the callable takes the arguments as one list. |
| `mock_calls(m)` / `mock_count(m)` / `mock_args(m, i)` / `mock_last_args(m)` / `mock_result(m, i)` | The recording. |
| `mock_called_with(m, args)` / `mock_assert_called_with(m, args)` | Exact-argument matching. |
| `mock_assert_called_once(m)` / `mock_assert_not_called(m)` / `mock_assert_count(m, n)` | Call-count assertions. |
| `mock_reset(m)` | Clear the log, keep the implementation. |

## 15. `testkit.matrix` — fixtures and a test runner

| Function | Description |
|---|---|
| `test_suite(name)` | A suite: `case(name, fn(ctx))`, `skip(name, reason)`, `before_each(hook)`, `after_each(hook)`, `run()`, `done()`. |
| `tmpdir(tag)` / `with_tmpdir(tag, fn(dir))` | A unique temp directory (removed by the second, even on a throw). |
| `fixture_write(dir, name, text)` | Write a fixture file, return its path. |
| `temp_root()` | `TEMP`, `TMPDIR` or `TMP`. |

Each case gets a fresh `ctx` with `dir` (created before, deleted after), `name` and `suite`. A case that
throws is reported and the suite continues; `done()` returns the failure count, which `main` should return.

## 16. `assert.matrix` — assertion library

| Function | Description |
|---|---|
| `eq(actual, expected, label)` | Assert equality, reporting pretty diff on failure. |
| `ne(actual, unexpected, label)` | Assert inequality. |
| `is_true(cond, label)` | Assert condition is true. |
| `near(actual, expected, eps, label)` | Assert float closeness within epsilon. |
| `contains(haystack, needle, label)` | Assert string or list contains item. |
| `throws(f, label)` | Assert closure throws a catchable exception. |
| `does_not_throw(f, label)` | Assert closure executes without throwing. |
| `is_ok(result, label)` / `is_err(result, label)` | Assert Result variant. |
| `fail(label)` | Unconditionally fail assertion. |

## 17. `bigint.matrix` — arbitrary-precision integers

| Function | Description |
|---|---|
| `from_int(n)` / `from_string(s)` | Parse arbitrary-length integers. |
| `add(a, b)` / `sub(a, b)` / `mul(a, b)` / `divmod(a, b)` | Exact arithmetic operations. Supports operator overloads `+`, `-`, `*`, `/`. |
| `pow(a, exp)` | Modular or standard exponentiation. |
| `cmp(a, b)` | Three-way comparison (`-1`, `0`, `1`). |
| `to_string(a)` | Format BigInt as base-10 decimal string. |

## 18. `complex.matrix` — complex numbers

| Function | Description |
|---|---|
| `of(re, im=0)` | Construct complex number `re + im i`. Supports `+`, `-`, `*`, `/`. |
| `add(a, b)` / `sub(a, b)` / `mul(a, b)` / `div(a, b)` | Complex arithmetic. |
| `abs(z)` / `arg(z)` | Modulus and phase in radians. |
| `polar(z)` / `from_polar(r, theta)` | Polar representation conversion. |
| `conj(z)` | Complex conjugate. |
| `to_string(z)` | Formatted `"a+bi"` representation. |

## 19. `decimal.matrix` — exact fixed-point decimals

| Function | Description |
|---|---|
| `from_int(n)` / `from_string(s)` | Exact decimal representation `{units, scale}`. Supports `+`, `-`, `*`, `/`. |
| `add(a, b)` / `sub(a, b)` / `mul(a, b)` / `div(a, b, prec=6)` | Non-floating-point financial and ledger arithmetic. |
| `cmp(a, b)` | Comparison without precision loss. |
| `to_string(d)` | Decimal string representation. |

## 20. `rational.matrix` — exact fractions

| Function | Description |
|---|---|
| `of(num, den=1)` / `from_string(s)` | Construct reduced fraction `{num, den}` with positive denominator. Supports `+`, `-`, `*`, `/`. |
| `add(a, b)` / `sub(a, b)` / `mul(a, b)` / `div(a, b)` | Exact fraction arithmetic in lowest terms. |
| `to_string(q)` | `"num/den"` format. |
| `to_decimal(q, places=6)` | Rounded fixed-point decimal string. |

## 21. `mathx.matrix` — advanced numerical algorithms

| Function | Description |
|---|---|
| `anova_oneway(groups)` | One-way ANOVA returning `{f, df_between, df_within, p}`. |
| `mann_whitney(a, b)` | Mann-Whitney U test for independent samples. |
| `ks_test(a, b)` | Two-sample Kolmogorov-Smirnov goodness-of-fit test (`{d, p}`). |
| `convolve(a, b)` | Discrete linear convolution of numeric sequences. |
| `interp_linear(x, y, x0)` | 1-D piecewise linear interpolation. |
| `sparse_from_dense(matrix)` / `sparse_to_dense(s)` | Compressed sparse matrix conversions. |
| `sparse_mul_vector(s, vec)` | Fast matrix-vector sparse multiplication. |
| `random_exponential(rate)` / `random_poisson(lambda)` | Non-uniform random variate generators. |

## 22. `gen.matrix` — generators & lazy streams

| Function | Description |
|---|---|
| `gen(fn(emit))` | Create cooperative fiber generator stream. |
| `range_gen(start, stop?, step?)` | Lazy numeric sequence generator. |
| `next(g)` | Fetch next item from generator (`null` when exhausted). |
| `take(g, n)` | Take first `n` items into a list and stop generator. |
| `collect(g)` | Drain a generator into a `list` (also accepts a `list` directly, so `collect(take(...))` composes cleanly; throws a clear type error on other types). |
| `map(g, f)` / `filter(g, f)` | Lazy transformation and filtering pipelines. |
| `close(g)` | Terminate generator and reclaim background task. |

Generators created via `gen()`, `range_gen()`, `file_read_chunks()`, or functions using `yield` can be iterated directly with `for x in gen()` or `for (i, x) in gen()` across Tree, VM, AOT, WASM, and Selfhost; exiting early via `break`, `return`, or a thrown exception automatically closes the generator without leaking tasks (`DX-1`).

## 23. `toml.matrix` — TOML parser

| Function | Description |
|---|---|
| `toml_parse(text)` | Parse TOML 1.0 subset into nested Spid3r maps and lists. |
| `toml_get(map, dotted_key)` | Look up nested keys using dot notation (e.g. `"server.limits.max"`). |

## 24. `yaml.matrix` — YAML parser

| Function | Description |
|---|---|
| `yaml_parse(text)` | Parse YAML subset (mappings, sequences, nested structures, scalars). |

## 25. `xml.matrix` — XML parser & writer

| Function | Description |
|---|---|
| `xml_parse(text)` | Parse XML document into node tree `{name, attrs, children, text}`. Numeric character references use checked arithmetic (overflowing/out-of-range references fail). DTDs and internal entities are rejected intentionally (no entity expansion, so XXE/entity-expansion payloads cannot work). |
| `xml_attr(node, name)` | Get attribute value from node. |
| `xml_text(node)` | Extract trimmed decoded character text. |
| `xml_find(node, tag_name)` | Find direct child elements matching `tag_name`. |
| `xml_write(node)` | Serialize node tree back into XML string. |

## 26. `uuid.matrix` — UUID v4

| Function | Description |
|---|---|
| `uuid_v4()` | Generate an RFC 9562 UUID v4 string from the OS CSPRNG (`random_bytes`). Throws if the platform has no entropy source rather than falling back to a predictable generator. |

## 27. `semver.matrix` — SemVer 2.0.0

| Function | Description |
|---|---|
| `parse(v)` | Parse semantic version into map `{major, minor, patch, prerelease, build}`. |
| `compare(v1, v2)` | Three-way comparison following SemVer 2.0.0 precedence (-1, 0, 1). |
| `satisfies(v, range_str)` | Check if version satisfies range constraints (e.g. `">=1.0.0 <2.0.0"`). |

## 28. `event.matrix` — event loop

| Function | Description |
|---|---|
| `start()` | Initialize fresh single-threaded event loop. |
| `on_readable(loop, conn_id, callback)` | Register readiness callback on socket handle. |
| `remove(loop, conn_id)` | Unregister socket handle. |
| `run(loop, timeout_ms=250)` | Dispatch readable I/O events until stopped. |
| `stop(loop)` | Signal event loop to terminate. |

## 29. `http.matrix` — HTTP/1.1 server & client

```matrix
import "http" as http;
```

The lower-level counterpart to `web.matrix`: response builders and a routing
server with keep-alive, body limits and graceful shutdown, built on the
`tcp_*` primitives plus `http_read_request` / `http_write_response`.

| Function | Description |
|---|---|
| `http_response(status, headers, body)` | Build a response map (`status`, `headers`, `body`). |
| `http_text(status, body)` | `text/plain` response. |
| `http_html(status, body)` | `text/html` response. |
| `http_json(status, value)` | `application/json` response. |
| `http_redirect(location)` | `302` redirect. |
| `http_fetch(method, url, headers?, body?, opts?)` | HTTP client request; `ok(res)` with `status`, `headers`, `body`, `body_bytes` (and `opts`: `follow_redirects`, `max_redirects`, `ca_cert`, `ca_pem`, `timeout_ms`, `unix_socket`, `out_file`). |
| `http_serve_static(root_dir, req_path, req_headers?)` | Static file server with traversal protection, `Accept-Ranges: bytes`, RFC 9110 `Range: bytes=start-end` (`206 Partial Content` / `416 Range Not Satisfiable` via `file_seek`), `ETag` (`304 Not Modified`), and `Cache-Control`. Files above 1 MiB (and ranges above 1 MiB) are streamed from the file handle in bounded chunks with a weak size+mtime ETag; smaller responses carry a strong SHA-256 ETag and an inline body. |
| `http_body_json(req)` | Parse a request body as JSON. |
| `serve_listener(listener, dispatch, opts, max_connections)` | Accept loop with keep-alive, per-request body limit (`413` above `max_body_bytes`), error isolation (`500` instead of a dropped connection) and graceful drain. Returns the number of accepted connections. |

`HttpServer` (`http.HttpServer()`):

| Method | Description |
|---|---|
| `route(method, pattern, handler)` | Register a handler for a method (`"*"` for any). A `:name` segment is captured into `req["params"]["name"]`; a trailing `*` captures the rest as `req["params"]["*"]`. |
| `get/post/put/patch/delete(pattern, handler)` | Method shortcuts for `route`. |
| `before(handler)` | Middleware, run before routing in registration order; it may answer early. |
| `bind(addr)` / `listen(addr)` | Bind to `host:port` (and start listening). |
| `serve(max_connections)` | Run the accept loop. |
| `dispatch(req)` | Route one request map and return the response — the path a test uses. |
| `shutdown()` / `close()` | Stop accepting and drain, or close the listener. |

`serve_listener` options: `keep_alive`, `idle_timeout_ms`, `timeout_ms`,
`max_requests_per_conn`, `max_body_bytes`, `max_headers`, `drain_ms`,
`access_log`, `on_error`.

The limit options default to the `spid3r.ini` `[net]` keys, re-read per
accepted connection (so `config reload` applies to connections accepted
afterwards): `timeout_ms` <- `net.timeout_ms` (30000; the framing deadline,
`0` disables), `max_body_bytes` <- `net.max_body` (8 MiB; a declared
Content-Length above it is rejected with `413 Payload Too Large` —
`{"error":"payload too large","limit":N}`), `max_headers` <-
`net.max_headers` (64; more request headers are rejected with
`431 Request Header Fields Too Large` —
`{"error":"request header fields too large","limit":N}`), and
`idle_timeout_ms` <- `net.keepalive_ms` (5000; the idle window between
keep-alive requests, `0` closes after each response with
`Connection: close`). An explicit option entry beats the INI default.

## Native Database Drivers (Zero-Dependency)

In addition to SQLite (`db_open`), Spid3r includes native TCP/TLS database wire-protocol drivers and the unified PDO-style `stdlib/db.matrix` module (`db_connect(dsn, opts?)` + thread-safe `db_pool(dsn, opts?)` / `DbPool` with idle-TTL health verification and dead-connection auto-replacement):

### MySQL / MariaDB Protocol Client (`mysql_*`)
- `mysql_connect(addr, user, password, db[, opts]) -> ok(handle)` — supports `mysql_native_password`, MySQL 8.4 `caching_sha2_password` over OS `native-tls` (`ssl`/`sslmode: "require"|"prefer"|"disable"`; default `"require"` when a password is supplied, otherwise `"prefer"`), MariaDB 11, and `timeout_ms`. `opts` also accepts the shared TLS options `ca_cert`, `ca_pem`, `client_pkcs12`, `client_passphrase`, `min_protocol`, `insecure_skip_verify` and `tls_host` (SNI/hostname verification override).
- `mysql_query(handle, sql[, params]) -> ok([row_map, ...])` — when `params` is passed, uses MySQL binary prepared statements (`COM_STMT_PREPARE`/`COM_STMT_EXECUTE`/`COM_STMT_CLOSE`) with `?` placeholders.
- `mysql_exec(handle, sql[, params]) -> ok(affected_rows)` — parameterized DML/DDL execution.
- `mysql_close(handle) -> bool`

### PostgreSQL Protocol Client (`pg_*`)
- `pg_connect(addr, user, password, db[, opts]) -> ok(handle)` — supports `SCRAM-SHA-256`, `md5`, cleartext, `SSLRequest` TLS upgrade (`sslmode: "require"|"prefer"|"disable"`; default `"require"` when a password is supplied, otherwise `"prefer"`), and `timeout_ms`. `opts` also accepts the shared TLS options `ca_cert`, `ca_pem`, `client_pkcs12`, `client_passphrase`, `min_protocol`, `insecure_skip_verify` and `tls_host` (SNI/hostname verification override).
- `pg_query(handle, sql[, params]) -> ok([row_map, ...])` — supports Extended Query Protocol (`$1`, `$2`, …) with exact `NUMERIC` text preservation and `BYTEA` (`\x...`) binary decoding.
- `pg_exec(handle, sql[, params]) -> ok(affected_rows)`
- `pg_prepare(handle, name, sql) -> ok(null)`, `pg_exec_stmt(handle, name[, params]) -> ok([row_map, ...])`, `pg_close_stmt(handle, name) -> ok(null)` — reusable named server-side prepared statements.
- `pg_close(handle) -> bool`

## TLS Stream Upgrade, Regex Captures & SPL Modules (Phase 2–4 Additions)

- **Explicit TLS (`--features tls`):** `tls_connect(host, port[, opts])` opens a client TLS socket directly; `tls_upgrade(tcp_handle, server_name[, opts])` upgrades an existing TCP socket in-place (used by SMTP `STARTTLS`, FTPS `AUTH TLS` / `PROT P`, PostgreSQL `SSLRequest`, and MySQL SSL handshake).
- **Linear-time Regex:** In addition to `regex_match`, `regex_find`, `regex_find_all`, and `regex_replace`, Spid3r provides `regex_split(pattern, text[, limit])` and PikeVM `regex_captures(pattern, text)` (returning `some([full, group1, ...])` / `none`, immune to ReDoS).
- **Decompression Bomb Guards:** `gunzip`, `unzlib`, `inflate`, and `zip_read` enforce a **`100:1`** decompression ratio ceiling alongside absolute byte caps, rejecting zip/gzip bombs cleanly with `err(...)`.
- **Embedded `.matrix` SPL Modules (`30` total):** Added `stdlib/errors.matrix` (`Error`, `IoError`, `NetError`, `DbError`, `ValueError`, `TimeoutError`, `ParseError`), `stdlib/fs.matrix` (`FileInfo`, `DirEntry`, `walk_dir`, `glob`), `stdlib/db.matrix` (`DbConn`, `DbPool`, `db_connect`, `db_pool`), `stdlib/iter.matrix` (`Iterator`, `Countable`, `Serializable`, `JsonSerializable` + lazy combinators), and immutable `DateTime`/`Duration` in `stdlib/tz.matrix`.

## Coverage — `spid3r run --coverage`

`spid3r run --engine vm --coverage [--coverage-out lcov.info] prog.matrix` collects per-line hit counts in the
VM dispatch loop and prints a percentage table to **stderr** (stdout stays the program's own, so differential
tests are unaffected). `--coverage-out` writes standard LCOV. VM only: the tree engine has no instruction
stream to hook, and the flag says so instead of reporting a number for a different engine.

## Notes

- `print`/`println` use each value's `display` form; collections render like
  `list[1, 2, 3]`, `set{1, 2}`, `map{k: v}`, and user classes as their field map.
  (`string(list)` prints the bare `[1, 2]` form.)
- File and process operations that can fail return a `result` (`ok`/`err`)
  rather than throwing, so callers can handle failures with `is_ok`/`is_err` and
  `unwrap`. Argument/type errors still throw.

## SQLite database (`db_open`)

`db_open(path)` opens (or creates) a SQLite database by loading the real
SQLite C library at runtime — **zero crate dependencies**. The loader looks
for `sqlite3.dll` / `libsqlite3.so` / `libsqlite3.dylib` in this order: the
`paths.sqlite_path` ini key (or its `SPID3R_SQLITE_PATH` env alias, which
beats the INI), the running executable's directory (walking up to the
filesystem root), `%LOCALAPPDATA%\Programs\Spid3r` on Windows, then absolute
system library directories (`%SystemRoot%\System32`, `/usr/lib`, `/usr/lib64`,
`/lib`, `/usr/lib/<triple>`, `/usr/local/lib`, `/opt/homebrew/lib`, …). Bare
library names are never used, so the current working directory is not searched.
A failed load is a catchable error that names every location tried. The library
is loaded once per process, so a config reload cannot move it.

The library path is **trusted input** — whoever can write to the override file
or an earlier directory runs code in the process. As defence in depth the
loaded module must report SQLite 3.x via `sqlite3_libversion_number()`, and
setting the `SPID3R_SQLITE_SHA256` environment variable to the 64-character hex
SHA-256 of the library file pins the exact library (a candidate whose hash
differs is skipped; a malformed digest is reported in the load error). See
`docs/SECURITY.md` § "SQLite library loading".

Connections default to WAL journaling and `foreign_keys=ON`. All statements
are parameterized (`?` placeholders — injection-safe). Column types map
TEXT→string, INTEGER→int, REAL→float, BLOB→bytes, NULL→null; parameters
accept null/int/float/string/bytes.

| Method | Returns | Notes |
|---|---|---|
| `db.exec(sql)` | `{changes, last_id}` | Multi-statement DDL (`CREATE TABLE …`) |
| `db.run(sql, params?)` | `{changes, last_id}` | INSERT/UPDATE/DELETE |
| `db.query(sql, params?)` | list of row maps | SELECT; one map per row |
| `db.close()` | null | Use afterwards → `database is closed` error |

Not available on WebAssembly (no OS file system). On Windows, drop
`sqlite3.dll` next to the `spid3r` executable.

## WebApp framework extras

Built on `stdlib/web.matrix` (the `web_app()` router):

- **`app.static_files(dir, url_prefix)`** — serve files from `dir` under
  `url_prefix` with content-type detection (html/css/js/json/png/jpg/svg/
  ico/wasm/txt) and verbatim binary bodies. `..` traversal → 403; misses →
  404.
- **Cookies** — a handler's response map may carry a `cookies` map
  (`cookie(name, value, opts)` builds one; opts: `path`, `max_age`,
  `expires`, `http_only`, `secure`). Each entry becomes its own `Set-Cookie`
  header. `http_write_response` accepts a `bytes` body for binary responses.
- **Sessions** — `new SessionStore(secret, cookie_name?)`: stateless
  signed-cookie sessions. `secret` must be at least 32 bytes (HS256, RFC 7518).
  `store.start(data_map)` returns the Set-Cookie
  value (JWT, one day); `store.read(req)` returns the verified data map or
  `null` (absent/tampered/expired); `store.clear()` returns the logout
  cookie. The data is authenticated but not encrypted — the client can read
  it, never forge it.

## Container methods (the complete matrix)

Every container is constructed by its builtin (`list(…)`, `stack()`, `map(…)`,
…) and exposes the methods below. `len(x)` / `x.len()` work on all of them;
`clone()` is a deep copy everywhere it appears. Methods that mutate return
`null`; lookup misses throw (catchable) unless noted.

| Constructor | Methods |
|---|---|
| `list(…)`, `vec(…)` | `len is_empty clear capacity push pop peek get set insert remove_at remove index_of contains reverse sort slice join append clone sorted reversed` |
| `stack()` | LIFO: `push pop peek contains to_list` (+ `len is_empty clear clone`) |
| `queue()` | FIFO: `push` (back) `pop` (front) `peek contains to_list` (+ `len is_empty clear clone`) |
| `deque()` | double-ended: `push_front push_back pop_front pop_back peek_front peek_back contains to_list` (+ `len is_empty clear clone`) |
| `linked_list()`, `singly_linked_list()`, `doubly_linked_list()` | `push_back push_front pop_front pop_back peek_front peek_back get contains remove to_list` (+ `len is_empty clear clone`) |
| `map(…)` | insertion-ordered: `set get remove delete has items contains keys values` (+ `len is_empty clear clone`); `m[k] = v` is an alias for `set`. `string(m)` / `display()` renders all user keys verbatim — including `__`-prefixed data keys such as `"__secret"` — hiding only known callable operator hooks (`__add__`..`__str__`). String keys compare by raw UTF-8 bytes (`V13`; normalize with `unicode_normalize(k, "NFC")` for canonical lookup). Note on slicing (`R9-4`): `list.slice` / `string.slice` throw on out-of-bounds indices while `bytes.slice` / `vector.slice` clamp. On Windows, file natives reject reserved DOS device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, `V10`), and NTFS Alternate Data Streams (`file.txt:ads`) stay confined to `security.basedir` but are invisible to `list_dir`/`file_size` (`V12`). |
| `hash_table(…)` | `set get remove contains bucket_count load_factor keys` (+ `len is_empty clear clone`) |
| `set(…)` | `remove contains union difference to_list` (+ `len is_empty clear clone`; `add` via the shared host) |
| `bag(…)` | multiset: `remove count_of contains` (+ `len is_empty clear clone`) |
| `bst()` | ordered: `insert contains remove root inorder preorder postorder` (+ `len is_empty clear clone`) |
| `binary_tree()` | `insert root inorder preorder postorder level_order` (+ `len is_empty clear clone`) |
| `heap(direction)` | `direction` is `"min"` or `"max"`: `push pop peek is_min change_priority merge` (+ `len is_empty clear clone`) |
| `priority_queue()` | `push pop peek` (+ `len is_empty clear clone`) |
| `ring_buffer(n)` | bounded: `push peek pop is_full capacity contains` (+ `len is_empty clear clone`) |
| `trie()` | prefix tree: `insert contains starts_with with_prefix all_words` (+ `len is_empty clear clone`) |
| `graph(direction)` | `direction` is `"directed"` or `"undirected"`: `add_node has_node add_edge remove_node remove_edge neighbors path_exists find_path bfs dfs nodes n_nodes n_edges edge_count is_directed is_connected cycle has_cycle replace dijkstra` (+ `len is_empty clear clone`) |
| `vector(…)` | numeric: `get set push slice to_list add sub mul div sum mean variance std min max argmin argmax dot norm cumsum diff sort argsort save_npy` (+ `len is_empty clear`) |
| `matrix(rows, cols, fill)` | 2-D numeric: `get set row col to_list transpose scale trace sum mean solve inverse det eigen_sym save_npy` (+ `rows cols is_empty`) |
| `ref(v)` | interior mutable cell: `get set` (weak references via `weak`/`deref`) |
| `weak_map()` | GC-safe weak-key map keyed by object/container/instance identity: `set get has delete purge` (+ `len is_empty clear`) |
| `fixed_array(n[, default])` | O(1) fixed-length indexed array: `get set fill resize to_list contains` (+ `len is_empty clear clone`) |

Two conventions to know: **stack/queue both use `push`/`pop`** — a stack pops
from the top, a queue pops from the front; and `remove` on `list` removes *by
value* while `remove_at` removes *by index*. Method names may collide with
user names freely (`get`, `len`, `keys` are ordinary identifiers, not
keywords); module namespaces have their own precedence rule — an exported
name wins over a built-in method of the namespace map.

`list.join(sep)` / `vec.join(sep)` auto-stringify every element: each element
contributes its canonical display form — the exact text `print`, `string()`
and interpolation produce — so `[1, 2, 3].join(",")` is `"1,2,3"` and
`[1, true, null].join("|")` is `"1|true|null"`. All-string lists are
unchanged; the separator itself must still be a string (a non-string
separator is a catchable runtime error).

Classes and maps can define a `__str__(self) -> string` operator hook to customize
`string(x)`, `print(x)` / `println(x)` / `eprint(x)`, and `"{x}"` string
interpolation across all engines (returning a non-`string` raises a catchable
runtime error).

---

## 27. `db.matrix` — Unified Database DSN & Connection Pooling

High-level PDO-style database helpers wrapping native SQLite, PostgreSQL, and MySQL/MariaDB drivers (`parse_dsn`, `db_connect`, `db_pool`, `DbConn`, `DbPool`). Supports idle-TTL connection health checks and automatic reconnects.

---

## 28. `errors.matrix` — Typed Exception Hierarchy

Standard structured exception classes inheriting from `Spid3rError`: `RuntimeError`, `LogicError`, `InvalidArgumentError`, `IoError`, `NetError`, `DbError`, `TimeoutError`, `ParseError`, `AuthError`, and helper `is_error_kind(err_val, kind)`.

---

## 29. `fs.matrix` — Filesystem Directory Walkers & Streaming

High-level filesystem helpers on top of core OS file natives: `FileInfo`, `FileLines`, `file_info(path)`, `walk_dir(root, opts)`, `glob(pattern, root)`, `temp_dir()`, `temp_file(prefix, suffix)`, `file_lines(path)`, and `file_read_chunks(path, chunk_bytes)`.

---

## 30. `iter.matrix` — Functional Iterators & Core Interfaces

Lazy sequence pipelines and core interfaces (`Countable`, `Iterable`, `Closeable`, `Serializable`, `Iter`) providing `iter(src)`, `map`, `filter`, `flat_map`, `take`, `skip`, `chunk`, `zip`, `enumerate`, `fold`, `any`, `all`, and `collect`.

---

## 31. `yamos.matrix` — YamOS Target Platform Abstraction Bindings

Bindings for compiling Spid3r programs targeting `x86_64-unknown-yamos`: process/scheduling info (`yamos_getpid`, `sched_detected_cpus`), `YamGraph` IPC channels (`yamgraph_channel_create`, `yamgraph_channel_send`, `yamgraph_channel_recv`), Ring-0 I/O/IRQ (`driver_ioport_read`, `driver_ioport_write`, `driver_map_mmio`, `driver_irq_subscribe`), `SEC-B` keyring check (`yamos_keyring_verify`), and JIT capability checks (`yamos_jit_cap`).
