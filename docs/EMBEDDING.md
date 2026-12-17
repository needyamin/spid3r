# Embedding Spid3r (Rust `spid3r_lang::embed`, JS/WASM SDK & C Interop Notes)

Spid3r provides two supported host-embedding surfaces and one internal AOT compiler staticlib:

| Surface | Target Host | Entry Point | Notes |
|---|---|---|---|
| **Rust Embedding API (v0)** | Rust apps | `spid3r_lang::embed::Engine` | Zero external Cargo deps (`--no-default-features`); semver-tracked builder API with `register`, `set_global`, `deny`/`deny_all`, and `budget`. |
| **JavaScript / WASM SDK** | Browsers, Node.js, Deno, Workers | `web/spid3r.js` + `web/spid3r.wasm` | Wasm-compiled Spid3r VM (`wasm32`) exposing `Spid3r.init` / `initSync`, `eval`, `check`, `format`, `registerModule`, and `evalSession`. |
| **AOT Runtime Staticlib** | Internal (`spid3r build` / `yamc` / `spid3r-self`) | `spid3r_lang.lib` / `libspid3r_lang.a` | **Internal AOT runtime** (`135` `extern "C"` exports, SHA-256 pinned via `runtime-manifest.json`; see [docs/selfhost/RUNTIME_ABI.md](selfhost/RUNTIME_ABI.md)). **Not** a public C embedding SDK (no public `spid3r.h` header). |

---

## 1. Embedding in Rust Applications (`spid3r_lang::embed`, API v0)

Spid3r's core is a zero-dependency Rust library. `spid3r_lang::embed` is the
supported surface for hosting it as a scripting layer in Rust. The API
is semver-tracked from this document forward; breaking changes to
`spid3r_lang::embed` will bump the crate minor version.

> **Trust model.** An embedded script runs with the authority of the process
> that hosts it — files, processes, sockets, environment. That is the same
> default contract the Lua C API has, which is exactly why the case that needs
> isolation needs an explicit decision. `Engine::deny(...)` removes the built-in
> natives for the four broad capabilities; it is a policy filter, not a sandbox.
> Read `docs/SECURITY.md` before running a script you did not write.

## The whole host-side integration (~20 lines)

```rust
use spid3r_lang::embed::{conv, Engine};

let engine = Engine::new()
    .register("shout", |args| {
        let s = conv::as_str(args.first().unwrap_or(&spid3r_lang::Value::Null)).unwrap_or("");
        Ok(conv::from_string(s.to_uppercase()))
    })
    .set_global("version", conv::from_string("1.0"));

let out = engine
    .run("demo", r#"fn main() { println(shout("hi") + " " + version); return 0; }"#)
    .expect("script failed");
assert_eq!(out.exit_code, 0);
assert_eq!(out.output, "HI 1.0\n");
```

## API reference

### `Engine` (builder; cheap to clone)

| Method | Effect |
|---|---|
| `Engine::new()` | Standard module search path (`modules::default_module_dirs()`) |
| `.register(name, f)` | Host function callable from Spid3r. `f: Fn(&[Value]) -> Result<Value, String>`; `Err` becomes a catchable runtime error. State: capture `Arc<...>` clones (see below). Overrides same-named stdlib natives and prior registrations |
| `.set_global(name, value)` | Global binding visible to the script. Dynamic (`Any`): callable/readable, unchecked. Shadowable by script `let` (overwrites the host binding) |
| `.add_module_dir(dir)` | Extra import search root, appended after the defaults |
| `.deny(capability)` | Replace the built-in natives of a `Capability` (`FileSystem`, `Process`, `Network`, `Environment`, `Gui` for host-level desktop actions) with stubs that raise a catchable `capability denied` error. A policy filter, not a sandbox — see `docs/SECURITY.md` |
| `.deny_all()` | Shorthand for all five capabilities |
| `.budget(steps)` | Cap the work one run may do. After roughly `steps` units (statements in the tree engine) the run fails with the **fatal** error `execution budget exhausted`, which the script's `try`/`catch` cannot intercept. Per run, shared with spawned tasks; `None` (default) is unlimited. See `docs/SECURITY.md` |
| `.set_script_args(vec)` | `args()` for the script. **Process-global** (shared with the CLI); set once per process |
| `.run(name, src)` | Parse → check → execute on a dedicated big-stack thread → `Result<RunResult, ScriptError>`. `RunResult { exit_code, output }`: `main`'s return value and the captured `print`/`println`/`eprint` text of the main thread |

`ScriptError { diagnostic, output }` — the phase diagnostic plus whatever was
printed before the failure (empty for lex/parse/check failures).

### `conv` — value conversions

| Rust → Spid3r | Spid3r → Rust |
|---|---|
| `from_i64`, `from_f64`, `from_bool` | `as_i64` (`int`), `as_f64` (`float`, `int` widens), `as_bool` |
| `from_string(impl Into<Arc<str>>)` | `as_str(&str)` |
| `from_list(Vec<Value>)` | `as_list(&[Value])` (snapshot) |
| — | `display(&Value)` (what `println` would print) |

Every accessor returns `Option`; nothing guesses.

## Semantics and limits (v0)

* **Engine**: the tree-walk interpreter (the reference engine) executes
  embedded scripts; the bytecode VM stays a toolchain/CLI concern for now.
  Each run executes on a dedicated 512 MiB-stack worker, and the program runs
  on that thread (`run_program_inline`), so thread-local output capture sees it.
* **Host names are dynamic (`Any`)**: the checker (via
  `semantic::check_file_with`) knows they exist — callable, assignable — but
  their types are unchecked, matching the stdlib natives' treatment. The
  gradual-typing contract is unchanged for annotated code.
* **Host functions are `Fn`**: for mutable state use interior mutability
  (`Arc<AtomicI64>`, `Arc<Mutex<_>>`). They work as collection callbacks too
  (`xs.map(host_fn)` — accepted by the same callback host as user functions).
* **Output capture is per-thread** (thread-local buffer): main-thread
  `print`/`println`/`eprint` are captured; output from spawned tasks still
  goes to the process stdout. Concurrent engines are isolated from each other.
* **Script args are process-global** (matching the CLI). Concurrent engines
  that set different args race; set once per process.
* **Module resolution**: the script's `name` is its virtual file path (its
  parent directory is searched first), then the standard path, then
  `add_module_dir` roots (searched by `semantic::public_names_of_in` at check
  time and by the loader at run time — one shared search order).

## 2. Embedding in JavaScript / WebAssembly (`web/spid3r.js` + `web/spid3r.wasm`)

`spid3r bundle --target wasm` (and the repository's `web/` artifacts) ship the **wasm-compiled Spid3r VM** (`spid3r.wasm`, `wasm32-unknown-unknown`, zero WASI/JS host imports) paired with `web/spid3r.js`:

```js
const fs = require("fs");
const Spid3r = require("./web/spid3r.js");

const rt = Spid3r.initSync(fs.readFileSync("./web/spid3r.wasm"));
rt.registerModule("helper", 'public fn double(x) { return x * 2; }');

const res = rt.eval('import "helper"; fn main() { println(double(21)); return 0; }', "vm");
// => { ok: true, exit_code: 0, stdout: "42\n" }
```

Available `Spid3rRuntime` methods:
- `eval(source, engine = "vm")` — run `.matrix` source on `"vm"` or `"tree"`, returning `{ ok, exit_code, stdout, error?, line?, col? }`.
- `check(source)` — lex, parse, and semantic-check without executing.
- `format(source)` — run canonical formatter.
- `registerModule(name, source)` / `clearModules()` — manage in-memory `import "<name>"` virtual modules.
- `evalSession(source, engine = "vm")` / `resetSession()` — stateful multi-turn evaluation.
- `version()` — runtime and language version metadata.

---

## 3. C / C++ Host Integration & `spid3r_lang.lib` Clarification

Installed distributions ship `spid3r_lang.lib` (Windows MSVC) or `libspid3r_lang.a` (Linux/macOS) alongside `runtime-manifest.json`. That archive exports `135` `extern "C"` symbols (`124` runtime trampolines + `11` split-staticlib registrars) specifically for **LLVM AOT binaries produced by `spid3r build`, `yamc`, and `spid3r-self`** (see [docs/selfhost/RUNTIME_ABI.md](selfhost/RUNTIME_ABI.md)). It is **not** a stable public C embedding API and does not ship a public `spid3r.h` header.

For C or C++ applications, use one of three supported patterns:
1. **Thin Rust C-ABI wrapper (recommended for in-process embedding):** Create a small Rust `staticlib`/`cdylib` crate depending on `spid3r_lang` (`--no-default-features`) that owns an `embed::Engine`, exposes only your domain-specific `extern "C"` entry points, and generates a matching header (e.g. with `cbindgen`).
2. **Call C libraries from Spid3r AOT (`extern fn`):** Compile your application entry point with `spid3r build --link-lib <yourlib>` and call C functions directly via Spid3r's C FFI ([docs/FFI.md](FFI.md)).
3. **Subprocess CLI integration:** Invoke `spid3r run --sandbox` / `spid3r run --untrusted` / `spid3r check --json` as an isolated child process.

---

## Verification & Follow-Ups

* `tests/embed_tests.rs` — 10 integration tests (exit codes, capture, host
  callbacks incl. collection callbacks, stdlib override, shadowing, module
  resolution from host dirs, deep-data runs on the worker, capture isolation
  between concurrent engines, phase-tagged errors, conversions round-trip).
* `src/embed.rs` `#[cfg(test)]` — 9 unit tests (stateful closure counters,
  catchable host errors, `type_of` parity, partial output on failure).

Known follow-ups: a compiled-bytecode (VM) path for `embed::Engine`, per-run
script args (removing the process-global static), and native closures in the
AOT runtime's install path.
