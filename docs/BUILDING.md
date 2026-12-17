# Building Spid3r from source

Spid3r is a single Rust crate whose **core has no third-party
dependencies**. Two features add heavyweight dependencies, and both are on by
default:

| Feature | Adds | Requires |
| --- | --- | --- |
| *(core, `--no-default-features`)* | — | Rust toolchain only |
| `gui` *(default)* | embedded webview GUI (`spid3r gui`) via tao + wry | system webview runtime (see below) |
| `native` *(default)* | LLVM AOT backend (`spid3r build`) via inkwell 0.11 | LLVM 23.1+ |
| `tls` *(default)* | `https://` in `http_fetch` via native-tls | OS certificate store (schannel / OpenSSL / Security.framework) |

Without LLVM installed, build with `--no-default-features --features gui`.

Everything below assumes the repository root as the working directory.

## Prerequisites

- **Rust** — **1.99.1**, pinned in `rust-toolchain.toml` (rustup installs it
  automatically on the first `cargo` invocation in this directory). The version
  is pinned because CI lints with `-D warnings`: a new stable can deprecate an
  API and turn the whole matrix red overnight (Rust 1.99 renamed
  `AtomicUsize::fetch_update` to `try_update`, which is exactly what happened).
  To upgrade: bump `rust-toolchain.toml` **and** the `toolchain:` inputs in
  `.github/workflows/ci.yml`, then run the gates. Edition 2021; `rust-version`
  in `Cargo.toml` records the MSRV.
- **A C toolchain / linker** — only needed for the `native` feature:
  - Windows: MSVC (`link.exe`) from Visual Studio Build Tools **and** the
    Windows 10/11 SDK.
  - macOS: Xcode command line tools (`clang`).
  - Linux: `cc` / `clang` plus `libc` dev files.
- **LLVM 23.1+** — only needed for the `native` feature.
- **A system webview runtime** — only needed for the `gui` feature:
  - Windows: the evergreen **WebView2 Runtime** (preinstalled on Windows 11 and
    on patched Windows 10; otherwise install from Microsoft).
  - macOS: the system **WKWebView** — always present.
  - Linux: **WebKit2GTK** (`libwebkit2gtk-4.1-dev` on Debian/Ubuntu) plus
    `libgtk-3-dev`, `libxdo-dev` (for `xdotool`-style synthetic input) and
    `libssl-dev`.

## Installing LLVM 23.1+

**Windows** — run the official `LLVM-23.1.0-win64.msi` installer from the
LLVM GitHub releases, or unzip the `clang+llvm-23.1.0-x86_64-pc-windows-msvc`
release archive to `C:\LLVM-23` (both layouts are probed automatically); for
a custom location set `SPID3R_LLVM_LIB_DIR` (see below).

**macOS** — `brew install llvm@23`.

**Linux (Debian/Ubuntu)** — `sudo apt install llvm-23 libllvm23 llvm-23-dev`
(from [apt.llvm.org](https://apt.llvm.org) on distros whose release archive
predates LLVM 23; distros shipping `llvm-23` expose `llvm-config-23`, which
`build.rs` probes alongside plain `llvm-config`).

If LLVM is missing, the build still **succeeds** with a
`cargo:warning=LLVM 23 not found ...` and `spid3r build` later fails with a
usage error pointing at this document — the rest of the toolchain
(`run`, `check`, `compile`, `exec`, `repl`, `test`) works fine.

## Build

```
# default: core toolchain + embedded webview GUI + LLVM native backend
# (on Windows this also writes Spid3r-Setup-<version>.exe; see "Windows installer")
cargo build --release

# without LLVM: core toolchain + GUI
cargo build --release --no-default-features --features gui

# zero-dependency core toolchain only (tree interpreter + bytecode VM)
cargo build --release --no-default-features

# run without installing
cargo run --release -- build examples/hello.matrix -o hello
./hello
```

The `spid3r` and short-alias `sp` binaries — plus the zero-overhead additive
component CLIs (`yamc` AOT compiler / **YamLLVM**, `yamcvm` bytecode compiler,
`spvm` virtual machine / **`spvm_rt`**, `spkg` package manager, `spid3r-control`
desktop panel, and `spid3r-gui` LLVM-free standalone GUI runner) — are built
into `target/release/` (`.exe` on Windows). On Linux, `build.rs` and
`selfhost/link.matrix` set `-Wl,-rpath,$ORIGIN:$ORIGIN/../lib` and release
tarballs bundle `libLLVM.so.23.1` under `lib/` (plus 0-byte `sp`, `yamc`,
`yamcvm`, `spvm`, `spkg` -> `spid3r` symlinks) so installed toolchain binaries
run on clean Linux hosts with no system `libllvm23`. Standalone user AOT
executables built by `spid3r build` / `spid3r-self build` on Linux try linking
without `libLLVM` first (with `-Wl,--as-needed --gc-sections` and a type-erased
JIT handle in `libspid3r_lang.a`), so user AOT apps link only base OS libraries
(`libc`, `libm`, `libgcc_s`, plus `libssl`/`libcrypto` when TLS is enabled) and
deploy directly into bare slim containers such as `debian:trixie-slim` with no
LLVM installed (~2 MiB idle RSS); binaries that explicitly call LLVM-C via
`extern fn` (like `spid3r-self`) fall back to linking `libLLVM` automatically.
On Windows, the NSIS installer
packs `sp.exe`, `yamc.exe`, `yamcvm.exe`, `spvm.exe`, and `spkg.exe` using
solid LZMA deduplication over `spid3r.exe` (multicall `argv[0]` dispatch).

> **Build all targets, not just `--bin spid3r`.** `spid3r build` links apps
> against `target/release/spid3r_lang.lib`, the crate's `staticlib` artifact.
> `cargo build --release --bin spid3r` only produces the rlib the binary needs,
> so the `.lib` can lag behind the source and an app built right after picks up
> stale runtime code. `cargo build --release` (what the release instructions and
> CI use) refreshes both.

### Windows: the binaries carry no runtime prerequisites

`.cargo/config.toml` builds the MSVC target with `+crt-static`, and `build.rs`
delay-loads `LLVM-C.dll`. The result:

- `spid3r.exe` imports only system DLLs (`kernel32`, `user32`, `ws2_32`, …) —
  no `VCRUNTIME140.dll`, so no Visual C++ Redistributable is required, and no
  `LLVM-C.dll` at startup (it is resolved on the first AOT call, i.e. inside
  `spid3r build`).
- An executable produced by `spid3r build` has the same property. The link step
  picks the CRT flavour matching the toolchain (`libcmt`/`libvcruntime` when the
  toolchain is static, `msvcrt`/`vcruntime` otherwise) and passes
  `/DELAYLOAD:LLVM-C.dll` too, so a non-`--release` build no longer imports
  `LLVM-C.dll` and dies with `0xC0000135` on a machine without LLVM.

If you override `RUSTFLAGS` for a release build, keep `-C target-feature=+crt-static`
on Windows or the toolchain and its apps regain the redistributable dependency.
`tests/single_file_app.rs` asserts the import table of a built app, so a
regression here fails CI rather than a user's first launch.

## `compile` vs `build`

Two different outputs — do not confuse them:

- `spid3r compile <file.matrix> -o out` serializes **bytecode** (header
  `SPID3R…`, run with `spid3r exec out`). The output is always a `.matrixc`
  artifact: an `-o` path **without an extension** gains the canonical
  `.matrixc` extension (`-o out` writes `out.matrixc`), and the resolved
  path is what gets printed. An explicit extension is used verbatim.
- `spid3r build <file.matrix> -o out.exe` compiles to a **native
  machine-code executable** via the LLVM backend (requires LLVM — above).
- `spid3r exec <file.matrixc>` runs bytecode on the VM.

### Desktop executables: icon, no terminal

```bash
spid3r build app.matrix -o app.exe --icon app.ico --subsystem windows
```

- `--icon <path>` embeds an `.ico` (compiled with the Windows SDK `rc.exe`). A
  missing or empty icon file is a build error; if `rc.exe` rejects the resource,
  the build fails instead of quietly producing an icon-less executable.
  Without `--icon` the icon shipped beside `spid3r.exe` is embedded, so a build
  started from any directory still gets one; `SPID3R_ICON` overrides that
  default.
- `--subsystem windows` marks the PE as a GUI binary, so Windows starts it
  **without** a terminal window. The default stays `console`. The entry point
  remains `main`: the linker is told `-entry:mainCRTStartup`, so the CRT startup
  still calls `main` and exits with its return value.
- `--subsystem` is Windows-only; on other targets the flag is accepted and has
  no effect.
- `-o app` (no extension) writes `app.exe` on Windows, matching
  `spid3r compile -o`.
- `--target` accepts the **host** triple only. The link step uses the host's
  linker and runtime library, so a foreign triple used to compile successfully
  and then fail in the linker with a message that named neither cause.

A GUI program still cannot be *compiled* by the AOT backend, because the
WebView bridge lives in the toolchain, not in the runtime staticlib. The
supported shape is a **launcher**: a program that hands off to `spid3r gui`.
Write one call and let the runtime do the rest:

```matrix
fn main() {
    return run_payload();
}
```

```bash
spid3r build launcher.matrix -o app.exe --icon app.ico --subsystem windows
```

`run_payload()` is a native, so this launcher needs no `--allow-gui` and no
GUI imports: it finds a runtime (payload first, then `%SPID3R_EXE%`, the normal
install, `PATH`), extracts the embedded copy when there is one, anchors the
working directory to the executable's folder, and starts
`spid3r gui --payload <self>` hidden. Use `--bytecode` to have `build` generate
exactly this stub for you.

If you write the handoff by hand instead, `--allow-gui` is required because the
launcher then mentions GUI natives. Without it, `build` refuses
(`error[build] … does not link the WebView bridge`) rather than producing a
binary whose GUI calls are silently null. With it, the build warns and the
natives resolve to `null` at runtime — which is exactly what
`type_of(gui_title) == "function"` is for.
- Hand-rolled handoffs must start the runtime with
  `spawn_process("spid3r", ["gui", "--payload", self_path], map("hidden", true))`
  so the child console never appears. Without `hidden`, a GUI-subsystem parent
  still causes Windows to allocate a console window for the console-subsystem
  child. `run_payload()` already does this, along with the `chdir` that relative
  data paths depend on.

To ship as **one file**, add `--embed`, `--bundle-runtime`, and — if you would
rather not ship source — `--bytecode`:

```bash
spid3r compile app.matrix -o app.matrixc

spid3r build app.matrix -o app.exe --icon app.ico --subsystem windows \
    --bytecode app.matrixc --embed ui --bundle-runtime
```

The program and assets are appended after the PE image (obfuscated, not
encrypted) and read back into memory at startup, so no folder travels with the
exe. `--bundle-runtime` adds the running `spid3r.exe` to the same payload, so the
target machine needs no Spid3r install — `run_payload()` extracts it to
`%LOCALAPPDATA%\Spid3r\runtime\<content-hash>\` on first launch (atomic write,
re-verified by content hash on every launch, old copies pruned). See
`docs/GUI.md` → "Shipping the runtime too".

`build` validates the payload **before** compiling and linking, so a mistake does
not leave a half-finished executable behind:

| Rejected | Why |
| --- | --- |
| `--embed` specs that expand to the same entry name | the payload is a flat map; which copy wins would be arbitrary |
| `--bundle-runtime` with no `.matrix`/`.matrixc` entry | the extracted runtime would report "no program" at launch, where a GUI-subsystem exe cannot show it |
| `--bytecode` that is not a valid `.matrixc` | the failure would otherwise happen at first launch on the user's machine |
| `--icon` that is missing/empty, or rejected by `rc.exe` | an icon-less binary was previously produced without a word |

Without `--bytecode`, the payload carries the `.matrix` **source**, which anyone
can read back out (the obfuscation is not encryption). `--bytecode` ships the
compiled program instead and compiles the launcher from a three-line stub, so no
application code, symbol names or string literals reach the native image. A
source payload still resolves `import "semver"` on a machine with no `stdlib/`
directory: the stdlib sources are compiled into the toolchain and used as the
last-resort resolution step.

Failures in a packaged app are invisible on a GUI-subsystem exe (no console), so
the launcher and the `spid3r gui` runtime it starts append them to
`%LOCALAPPDATA%\Spid3r\logs\spid3r.log` (1 MiB, rotated to `.log.1`;
`SPID3R_LOG=0` disables, `SPID3R_LOG_FILE` overrides the path).

### Module resolution

Every backend resolves `import "name"` through **one** implementation,
`src/modules/resolve.rs`. The tree interpreter, the bytecode compiler, the VM's
run-time fallback and the AOT flattener all call it, so they cannot disagree
about which file an import names. The order is fixed and documented:

| # | Root | Trust tier |
| --- | --- | --- |
| 1 | the importing file's directory | project source (T1) |
| 2 | `SPID3R_PATH` (split on `;`) | T1 |
| 3 | `./stdlib` (relative to the working directory) | project-local override (T1) |
| 4 | `stdlib/` beside the executable, or in an ancestor of it | shipped stdlib (T0) |
| 5 | `vendor/` from the nearest enclosing package | vendored, checksummed (T2) |
| 6 | the embedded stdlib table compiled into the binary | T0 |

Each candidate is tried both as written and with a `.matrix` suffix. Disk always
wins over the embedded table, which is what lets a project pin a patched
`stdlib/semver.matrix`; the embedded table is the last resort that makes a
single-file app work on a machine with no `stdlib/` at all.

Because a disk copy of a shipped stdlib name wins, the resolver prints a
one-line stderr warning the first time such an override is resolved:
`warning: module '<name>' resolved to <path> (shadows the shipped stdlib)`.
Imports that resolve to the shipped `stdlib/` itself or to the embedded table
stay silent, so a project-local `stdlib/` or `SPID3R_PATH` entry cannot
silently replace `http`/`web`/`json` without the operator seeing which path
won.

The resolved path is canonicalized, so two spellings of the same file
(`import "lib/util"` and `import "./lib/util"`) are one module instance whose
top-level body runs once — including in a diamond, where two importers both
depend on it.

An import spec may not escape these roots: an absolute path, a drive/UNC
prefix, angle brackets, or a `..` component is rejected with
`error[semantic]: invalid module path …` on **every** backend. (Only the tree
walker enforced this before the resolver was unified, so `import "../x"` used
to load on two engines and fail on the third.) `tests/module_resolution.rs` and
a row in `tests/engine_matrix.rs` pin both the precedence and the rejection.

**Known limitation:** the check is lexical, on the spec. It stops `..` and
absolute paths, but not a symlink or NTFS junction *inside* a searched
directory that points outside it — `import "ext/secret"` follows a junction
named `ext` the same way a normal file read would. This is not a privilege
crossing (anything that can plant the junction can already write the module
file next to it), and closing it would mean re-validating every canonical path
against its root, which rejects legitimate layouts such as a symlinked project
directory. It is documented rather than fixed.

The AOT flattener and the VM's run-time fallback receive the *resolved* path,
not the source literal. An operand that is already an absolute, existing file
is therefore used as-is instead of being re-validated as a spec — otherwise an
older `.matrixc` whose embedded table lacks an import would be rejected by its
own resolved path. See `Vm::resolve_module_path` in `src/vm/mod.rs`.

### Native backend limits

`spid3r build` flattens `import` (including `import "x" as alias;`) before codegen, so a
program the checker accepts compiles unless it hits a construct the backend cannot
lower — and then it fails with a clean `error[usage]`/`error[build]` naming the
construct (exit code 2) rather than mis-compiling.

Two limits were previously listed here and are no longer accurate: **aliased
imports** now work (covered by `tests/f2_cli_outputs.rs`), and a **class declared
inside a function** is rejected by the parser for every engine, so it never reaches
the backend. If you find a construct the tree/VM run but `build` refuses, that is a
backend gap worth reporting — the front end is shared, so it should compile.

The default `gui` feature pulls in `tao` (window) and `wry` (webview), so
first-time compilation takes noticeably longer than the core toolchain; use
`--no-default-features` to skip those crates.

### Windows installer

On Windows, `cargo build --release` also writes `dist/Spid3r-Setup-<version>.exe`
(version from `Cargo.toml`). A build script runs before
its own crate is compiled, so `build.rs` first builds release binaries
(`spid3r.exe` and, when `gui` is enabled, `calculator.exe`) into `target/installer/`,
then runs NSIS on `packaging/nsis/spid3r.nsi`.

> **The installer is a build-script side effect, not a Cargo output.** `build.rs`
> runs once and Cargo then caches it, so a later `cargo build --release` finishes
> instantly (`Finished in 0.2s`) and does **not** recreate an installer that was
> skipped or since deleted. A plain release build says nothing about the
> installer either way, so a quiet build is not evidence that the file exists —
> check for it. To force the step to run again:
>
> ```bash
> # bash / Git Bash
> SPID3R_PACKAGE=1 cargo build --release
> # PowerShell
> $env:SPID3R_PACKAGE=1; cargo build --release
> # or invalidate the script directly
> touch build.rs && cargo build --release
> ```
>
> Setting `SPID3R_PACKAGE=1` works because `build.rs` declares
> `cargo:rerun-if-env-changed` for it, so the changed value invalidates the cache.
> It is also the only thing that makes the build report the result:
> `installer written: <path> — WebView2 bootstrapper …`. The message is gated on
> an explicit request because Cargo replays a build script's `cargo:warning=`
> output from cache, so an unconditional one reappears on every later no-op build
> and reads as if the installer had just been rebuilt.
>
> Every skip path still reports: missing NSIS, missing `LLVM-C.dll`/`LLVM-C.lib`
> under `native`, and a failed nested build.

- NSIS 3.x is found in `packaging/nsis/nsis/nsis-3.10/` (the portable zip) or
  on `PATH`; when it is missing, the step is skipped with a `cargo:warning`.
- The installer packs the toolchain and nothing else: `spid3r.exe`,
  `spid3r.ico` and — with `gui` — the standalone native `calculator.exe`; under
  `native` it adds `LLVM-C.dll`, `LLVM-C.lib` and the `spid3r_lang.lib` runtime
  staticlib. Documentation, examples, benchmarks and the `stdlib/` sources are
  **not** installed; they live in the repository and at the docs URL the finish
  page links to. The stdlib needs no payload because it is compiled into
  `spid3r.exe` (`src/stdlib_embed.rs`) and every backend falls back to it, so
  shipping a second writable copy only added 29 files that outranked the
  built-in ones. An install made by an earlier version still has that folder, so
  the installer deletes `$INSTDIR\stdlib` on the way in — otherwise an in-place
  upgrade would keep resolving imports from the old, editable copy.
- Optional **Add Spid3r to PATH** checkbox (`SecPath`, checked by default on both
  the Welcome and Components pages — uncheck in the GUI or pass `/NOPATH` /
  `SPID3R_NO_PATH=1` for silent opt-out; long >1,024-char user `PATH` values are
  updated without truncation).
- Clean upgrade and uninstall handling: terminates running Spid3r processes
  before replacing or deleting binaries, switches working directory out of
  `$INSTDIR` to `%TEMP%`, purges legacy folders, and uses atomic `.old` rename +
  `/REBOOTOK` fallback for stubborn locked files.
- Creates a dedicated **Spid3r** Start Menu group with shortcuts for the Command
  Shell (with `$INSTDIR` prepended to `PATH` for that shell even if global `PATH`
  was skipped), the Spid3r Control Panel, the Desktop Calculator, and the Uninstaller,
  plus an optional Desktop Shortcuts component.
- Registers `.matrix` file associations with Windows Explorer context menu actions
  ("Run with Spid3r", "Check Syntax", and "Run with GUI").
- Bundles the SHA-256-verified `spid3r-formatter.vsix` extension (`packaging/vscode/`)
  as an optional **IDE formatter extension** component (`SecEditorExt`): extracts
  an offline copy to `$INSTDIR\editor\spid3r-formatter.vsix` and runs
  `--install-extension ... --force` for any `code`, `cursor`, `windsurf`, or `codium`
  CLI found on `PATH` (skip CLI invocation with `/NOEDITOR` or `SPID3R_NO_EDITOR_EXT=1`;
  fail-closed in `build.rs` if the `.sha256` pin mismatches).
- With `native`, it also ships `LLVM-C.dll` (loaded by `spid3r.exe`),
  `LLVM-C.lib`, and the `spid3r_lang.lib` runtime staticlib, which `spid3r build`
  links into every program. Users still need MSVC Build Tools with the
  Windows SDK to link; the programs they build have no LLVM dependency.
- Set `SPID3R_NO_INSTALLER=1` to skip the installer step.

### Microsoft Store MSIX package (`packaging/msix/`)

`tools/release_selfhost.sh` and `.github/workflows/release.yml` also build an unsigned
Microsoft Store package `Spid3r-<version>-x64.msix` (+ `.sha256`) using Windows SDK
`makeappx.exe` and `packaging/msix/AppxManifest.xml.in` (Identity `ANSNEWTECH.Spid3r`,
Publisher `CN=087A9974-75CB-44FC-B893-8D3999E5E5E5`, Store ID `9NPH5XX0F6KF`).
Pass `--skip-msix` to `tools/release_selfhost.sh build` to skip `.msix` creation locally.

#### WebView2 bootstrapper (opt-in, verified)

The installer can bundle Microsoft's evergreen WebView2 bootstrapper so a machine
without the runtime can install it. That download is **opt-in**: a plain
`cargo build --release` performs no network access.

```bash
# 1. Fetch and bundle it (needs the hash of the file you verified).
SPID3R_FETCH_WEBVIEW2=1 cargo build --release

# 2. If Microsoft rotated the bootstrapper, pin the new hash explicitly.
SPID3R_FETCH_WEBVIEW2=1 SPID3R_WEBVIEW2_SHA256=<64-hex> cargo build --release
```

The file is downloaded to `packaging/nsis/redist/*.part`, verified against the
pinned SHA-256 (`build_support/webview2.rs`) **and** a minimum size, and only then
renamed into place. A partial or tampered download is deleted and the installer is
built without the bootstrapper (`!ifdef WEBVIEW2_SETUP` in `spid3r.nsi`) — it is
never bundled unverified.

GUI programs can be run headlessly with `spid3r gui --dry-run <file>`, which
replays the whole native↔JS bridge (script flushes and event dispatch) without
opening a window — useful for CI and for verifying handler wiring. See
[GUI.md](GUI.md).

### Linux and macOS installer

`install.sh` is the Unix counterpart of the Windows installer and follows the
same rule: **the toolchain, and nothing else.**

```bash
curl -fsSL https://raw.githubusercontent.com/needyamin/spid3r/main/install.sh | sh
sh install.sh --version 1.0.0 --dir /usr/local/bin --no-modify-path
sh install.sh --source --core        # build from source instead of downloading
```

- The release asset is `spid3r-<target>.tar.gz` for
  `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
  `x86_64-apple-darwin` and `aarch64-apple-darwin`. It carries the `spid3r`
  binary only — no `stdlib/`, no `docs/`, no `examples/`, no `benchmarks/`.
  The installer moves `spid3r` out of the extracted tree and discards the rest,
  so a tarball that still contains a `stdlib/` folder cannot install one.
- The default target is `~/.spid3r/bin` (`--dir` or `SPID3R_INSTALL_DIR` to
  override); that directory is appended to `~/.bashrc`, `~/.zshrc` and
  `~/.profile` unless `--no-modify-path` is passed.
- No standard library is installed as files. It is compiled into the binary, so
  `import "json"` works with nothing else on disk. Versions of `install.sh` up to
  1.0.0 copied 29 `.matrix` modules into `~/.spid3r/stdlib` **and**
  `~/.spid3r/bin/stdlib`; both are searched before the built-in copy, so an
  edited module silently changed every program on the machine. The installer now
  deletes either directory, and only when it actually contains `.matrix` files
  (so a `stdlib` that belongs to something else, e.g. `/usr/local/stdlib` when
  installing into `/usr/local/bin`, is left alone).
- The installer no longer fetches `https://github.com/<repo>/archive/...` to
  obtain the stdlib: an install is a single download of the release tarball.
- `--source` compiles with `cargo install --no-default-features` (plus
  `native`/`gui` when LLVM 23 / WebKit2GTK 4.1 are detected) and installs the
  same self-contained binary.
- By default `install.sh` also verifies `spid3r-formatter.vsix` against its
  `.sha256` pin, saves an offline copy under `~/.spid3r/share/spid3r/`, and
  installs it for any `code`, `cursor`, `windsurf`, or `codium` CLI found on
  `PATH` (skipped when running as root; pass `--no-editor-ext` or set
  `SPID3R_NO_EDITOR_EXT=1` to opt out).

### Environment variables

| Variable | Meaning |
| --- | --- |
| `SPID3R_NO_INSTALLER` | Any value skips the Windows installer step of `cargo build --release`. |
| `SPID3R_LLVM_LIB_DIR` | Directory containing `LLVM-C.lib` (Windows) or `libLLVM-23.so` / `libLLVM.dylib` (Unix). Checked first by both `build.rs` and the linker stage. |
| `SPID3R_LLVM_BIN_DIR` | Windows: directory containing `LLVM-C.dll` (default: `C:\LLVM-23\bin`, then `C:\Program Files\LLVM\bin`). `build.rs` copies it next to the built binaries (and into `deps/` for test executables) so `cargo run` / `cargo test` work without modifying PATH. |
| `LLVM_SYS_231_PREFIX` | The llvm-sys convention prefix; `<prefix>/lib` is searched as a fallback when the variables above are unset. |

Set them when LLVM lives somewhere non-standard, e.g.:

```
SPID3R_LLVM_LIB_DIR=/opt/llvm-23/lib SPID3R_LLVM_BIN_DIR=/opt/llvm-23/bin \
  cargo build --release --features native
```

## How the LLVM link works

`inkwell`/`llvm-sys` are built with `no-llvm-linking` because llvm-sys has no
`llvm-config` story on the stock Windows installer and no dynamic-linking
support there. Instead, `build.rs` links the LLVM C API itself:

- **Windows**: locates `LLVM-C.lib` (import library for `LLVM-C.dll`) via
  `SPID3R_LLVM_LIB_DIR` → `LLVM_SYS_231_PREFIX\lib` →
  `C:\LLVM-23\lib` → `C:\Program Files\LLVM\lib`.
- **Linux/macOS**: runs `llvm-config --libdir` (Debian emits `-lLLVM-23`,
  Homebrew `-lLLVM`), with Homebrew prefix fallbacks.

When *linking a compiled program*, `link.rs` additionally needs a system
linker — MSVC `link.exe` plus the CRT/SDK import libraries on Windows,
`clang`/`cc` elsewhere — and the runtime staticlib produced by the crate's
`[lib] crate-type = ["rlib", "staticlib", "cdylib"]` (`libspid3r_lang.a` /
`spid3r_lang.lib`, found next to the `spid3r` binary or under
`target/{release,debug}/`). See
[NATIVE.md](NATIVE.md) for what the linker passes and why (notably
`-opt:ref`, which dead-strips the inkwell bindings so the shipped executable
has **no** `LLVM-C.dll` dependency — verified by running built binaries from
an isolated directory).

## The stage-0 oracle dumps (`tokens`, `parse`)

Two small subcommands exist purely as **bootstrap tooling** for the self-hosting
program (`docs/selfhost/SELFHOST.md` SH-5): they dump the stage-0 front end's internal
state as deterministic JSON so the Spid3r-written lexer and parser
(`selfhost/`) can be diffed against the Rust oracle, corpus-wide. They never
run the semantic checker or any engine, never change user-visible behavior,
and follow the standard 0/1/2/4 exit codes (0 ok; 1 lex/parse diagnostic;
2 usage).

```console
$ spid3r tokens app.matrix --json           # {"file":…,"count":N,"tokens":[…]}
$ spid3r parse app.matrix --dump-ast-json   # {"file":…,"stmts":[…]}
```

Both are pure functions of the source text — two runs on the same input are
byte-identical (a Phase-0 gate ran them twice over the whole runnable-example
corpus and diffed). Token payloads are the lexer's model values (a `Str`
carries the decoded string, a `Float` its f64); every AST node is
`{"node":"<Variant>",…fields in declaration order…,"span":{"line","col","len"}}`
with `file` named once at the top level. The AST JSON shape is the Phase-2
parity contract: the Spid3r-written parser must reproduce it byte-for-byte on
the frozen corpus. Implementation: `src/oracle.rs`.

## Building the self-hosted compiler

The self-hosting program ([docs/selfhost/SELFHOST.md](selfhost/SELFHOST.md)) builds a Spid3r-written
compiler from the sources in `selfhost/`. Stage 0 — the Rust compiler —
is what compiles it; nothing else is required beyond the usual build:

```console
$ cargo build --release --no-default-features
$ target/release/spid3r build selfhost/main.matrix -o selfhost/main_native.exe
built selfhost/main_native.exe (x86_64-pc-windows-msvc 64 bit, debug)
```

The resulting binary speaks the same mode vocabulary plus one extra mode:

```console
$ selfhost/main_native.exe tokens app.matrix            # token-stream JSON
$ selfhost/main_native.exe check app.matrix             # semantic verdict
$ selfhost/main_native.exe compile app.matrix out.matrixc
$ selfhost/main_native.exe native app.matrix app.exe    # LLVM-C AOT build
```

`native` is the Phase-5/6 pipeline: parse → check → lower → flatten the
imports into one program → LLVM-C codegen → verify → object → the system
linker (the same MSVC argument set `spid3r build` uses). The object name
follows the oracle's `spid3r_<stem>.o` shape next to the output. Every
gate the Rust backend passes is re-run against this binary by
`tools/selfhost_native_parity.sh` (build both pipelines for every
frozen-corpus program — positives, negative-runtime, and the link-time
negative — and require identical stdout/stderr/exit codes) and the five
front-end parity harnesses (`tools/selfhost_{lex,parse,semantic,lower,
compile}_parity.sh`). The runtime staticlib must be discoverable:
`SPID3R_RUNTIME_LIB`, the toolchain directory, or `target/{debug,release}/`
work, exactly like `spid3r build` itself.

## Building the VS Code extension

The language server is part of the compiler, so building the compiler is all the
server needs:

```
cargo build --no-default-features
```

The editor client lives in `packaging/vscode/` and has **no dependencies and no
build step** — `package.json` plus one `extension.js`. Package it into a `.vsix`
with the official packager:

```
cd packaging/vscode
npx --yes @vscode/vsce package      # writes spid3r-0.1.0.vsix
code --install-extension spid3r-0.1.0.vsix
```

`npx` fetches `@vscode/vsce` on demand, so nothing has to be installed
permanently and no `npm install` is required in that directory. To develop
against it, open `packaging/vscode` in VS Code and press `F5` to launch an
Extension Development Host.

If `spid3r` is not on your `PATH`, set `spid3r.serverPath` to its absolute path
in VS Code settings. Set `spid3r.trace.server` to `messages` or `verbose` to
log the JSON-RPC traffic to the *Spid3r Language Server* output channel — that
channel is also where any server startup failure is reported. See
[LSP.md](LSP.md) for the protocol surface.

## Tests and verification

```
cargo test                       # full suite: core, GUI bridge + dry-run, native runtime + differential
cargo test --no-default-features # core engines only
cargo run -- test                # tree == vm == exec over every examples/*.matrix
bash tools/native_diff.sh examples/*.matrix   # tree vs native differential
```

Feature configurations are tested **sequentially**, never concurrently: they all
write to the same `target/debug/spid3r`, and a concurrent build with a different
feature set silently overwrites the binary another test run is using.

`tools/native_diff.sh` wraps every step in a timeout and prints `HANG <name>`
if one ever stalls, so a wedged build or binary can never silently eat the
whole run; tune with `VM_TIMEOUT` / `BUILD_TIMEOUT` / `RUN_TIMEOUT`.

Code quality gate (project convention):
`cargo clippy --all-targets -- -D warnings` — keep `src/` at **0** warnings
(warnings as well as errors; plain clippy lets lints like `map_identity` slip
through as warnings). `bash tools/gate.sh` runs this for every feature
configuration plus a release build.

## Troubleshooting

| Symptom | Cause / fix |
| --- | --- |
| `cargo:warning=LLVM 23 not found for the native backend` | Install LLVM 23.1+ or set `SPID3R_LLVM_LIB_DIR`. Harmless if you don't need `spid3r build`. |
| `no MSVC linker (link.exe) found` (on `spid3r build`) | Install Visual Studio Build Tools, or run from a Developer prompt (`VCINSTALLDIR` is honored). |
| `no Windows SDK found` | Install the Windows 10/11 SDK component. |
| `cannot find the Spid3r runtime library` | Build the toolchain first: `cargo build --features native` produces the staticlib that program links use. |
| `linking failed` with `LNK2019` on `LLVM*` symbols | The final link needs `LLVM-C.lib` on the libpath; a non-default LLVM location needs `SPID3R_LLVM_LIB_DIR` set for the linker stage too. |
| `cannot locate the LLVM shared library (libLLVM-23.so / libLLVM.dylib)` on `spid3r build` | Every link attempt failed because no `-lLLVM*` spelling resolved. Set `SPID3R_LLVM_LIB_DIR` to the directory `llvm-config-23 --libdir` reports (the linker's own line is printed under the message). If instead a single `cannot find -lLLVM` appears without this message, that is a genuine link error being reported verbatim — read the rest of the output, not the LLVM line. |
| A compiled program dies with no output (exit `3221225782` / `0xC06D007F`) | A stale `LLVM-C.dll` shadowed the current one: the delay-loaded import resolved through `PATH` to an older LLVM that lacks the new C API entry points. `spid3r build` preloads the DLL it was built against, so seeing this means the preload's candidates all missed — set `SPID3R_LLVM_BIN_DIR` to the `bin` directory of the LLVM the toolchain was built with, or remove the stale copy from `PATH`. |
| `error deleting lock file ... (os error 5)` during builds | A OneDrive-over-Windows incremental-build quirk, not a code issue; vanishes after `cargo clean`. |
| `spid3r build` says the backend is not enabled | The binary was built with `--no-default-features` (and without `native`); rebuild with the defaults. |
| `spid3r gui` says the GUI is not enabled | The binary was built with `--no-default-features`; rebuild without it (or add `--features gui`). |
| `spid3r gui` builds but no window appears / a create-error is printed | The system webview runtime is missing or too old: WebView2 on Windows, WebKit2GTK on Linux (`libwebkit2gtk-4.1-dev`). `--dry-run` still works without it. |

## Updating the developer guide (`docs/html/doc.html`)

`doc.html` is hand-written single-page HTML. There is no generator and no build
step — you edit the file, then verify it:

```bash
node tools/verify_dev_snippets.js
```

That script evaluates every `<div class="w3-code-body">` snippet on the wasm
runtime (`check`, then `eval` on both the tree and VM engines), checks every
internal `#anchor` against the ids present in the page, and checks the
playground's base64 URL round-trip. It exits non-zero on any drift, and CI runs
it — a stale sample fails the build instead of shipping.

Two rules when editing:

- **Snippets must be valid on both engines.** GUI and other host-dependent
  natives cannot run under wasm, so keep them out of `w3-code-body`; a plain
  styled `<div>` is fine for shell commands and illustrative fragments.
- **Keep statements on their own lines.** Hand-wrapped code can swallow a `//`
  marker and split an expression across lines. Three samples in the guide were
  broken exactly that way (a wrapped comment turned `let account = null;` into
  prose, and a wrapped `let result = ...` lost its `let`) until the verifier
  started reporting which snippet failed.

## Rebuilding the playground runtime (`web/spid3r.wasm`)

`docs/html/playground.html` does not compile anything itself — it loads the
**committed** `web/spid3r.wasm` (and the base64 copy in
`web/spid3r_wasm_data.js` for `file://` use). Those are build artifacts checked
into the repository, so **any change to the language, the `stdlib/*.matrix`
modules, or the wasm entry point must be followed by a rebuild**:

```bash
cargo build --target wasm32-unknown-unknown --release --lib --no-default-features
cp target/wasm32-unknown-unknown/release/spid3r_lang.wasm web/spid3r.wasm
node tools/gen_wasm_data.js            # regenerates web/spid3r_wasm_data.js

node tools/test_wasm_embedded.js       # committed set is self-consistent
node tools/test_playground_presets.js  # all presets, both engines
```

CI guards this in two ways — it replays every playground preset against the
committed module *and* against a fresh build, and it asserts that regenerating
the base64 file changes nothing. What it cannot see is a deployment set that is
merely **one commit old but still behaviourally correct**: it runs fine, so both
checks pass, and the playground silently serves an older compiler. That is why
the rebuild is a manual step in this list rather than something CI can catch —
when in doubt, rebuild and re-run the two scripts above.

### wasm platform constraints

`wasm32-unknown-unknown` has no OS process, no wall clock, and no filesystem:
`std::env::temp_dir()`, `std::process::id()`, `std::env::vars()`, and
`std::time::SystemTime::now()` / `Instant::now()` abort the module. Anything
reachable from the playground — notably `spid3rinfo()`, `unix_time()`,
`unix_ms()`, and `now_ms()` — guards those calls with
`cfg!(target_arch = "wasm32")`. For wall-clock epoch time, `spid3r.wasm`
exports `spid3r_wasm_set_epoch_ms(ms: f64)` (called automatically with
`Date.now()` by `web/spid3r.js` before evaluation; returns `0` cleanly if
unseeded and never traps). See `src/stdlib/datetime.rs`, `logging::path()`,
and `stdlib::runtime_cache_root()` for the established pattern.
`tools/verify_dev_snippets.js` runs the developer-guide samples against the
wasm build and is the regression gate for these paths.
