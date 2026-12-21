<p align="center"><a href="https://github.com/needyamin/spid3r" target="_blank"><img src="https://github.com/user-attachments/assets/cc61998d-95f0-408f-942f-ec4b1256c4ac" width="800" alt="Spid3r Programming Language"></a></p>

<p align="center">
  <strong>A general-purpose programming language with a joyful toolchain.</strong><br>
  One Frontend · Four Backends · Zero Core Runtime Dependencies
</p>

<p align="center">
  <a href="https://github.com/needyamin/spid3r/actions/workflows/ci.yml"><img src="https://github.com/needyamin/spid3r/actions/workflows/ci.yml/badge.svg" alt="CI Status"></a>
  <a href="https://github.com/needyamin/spid3r/releases"><img src="https://img.shields.io/badge/version-1.7.3-6f42c1" alt="Version"></a>
  <a href="#architecture--backends"><img src="https://img.shields.io/badge/backends-4-3366cc" alt="Four Backends"></a>
  <a href="#installation--quick-start"><img src="https://img.shields.io/badge/core%20deps-0-brightgreen" alt="Zero Core Dependencies"></a>
  <a href="#about-spid3r"><img src="https://img.shields.io/badge/stdlib-31%20modules%20%C2%B7%20320%20natives-brightgreen" alt="Standard Library"></a>
  <a href="LICENSE.md"><img src="https://img.shields.io/badge/license-GPL--3.0%20%2B%20runtime%20exception-blue" alt="License"></a>
</p>

<p align="center">
  <a href="#about-spid3r">About</a> ·
  <a href="#the-spid3r-ecosystem">Ecosystem</a> ·
  <a href="#installation--quick-start">Install</a> ·
  <a href="#architecture--backends">Architecture</a> ·
  <a href="#performance--benchmarks">Benchmarks</a> ·
  <a href="#learning-spid3r">Docs</a> ·
  <a href="docs/html/playground.html">Playground</a> ·
  <a href="https://spid3r-spkg.github.io/">Packages</a>
</p>

---

## About Spid3r

Spid3r (`.matrix` / `.mt`) is a general-purpose programming language with expressive syntax and a complete, cohesive developer toolchain. We believe software development should be productive, predictable, and joyful — without forcing you to choose between fast iteration, memory safety, and native performance. Spid3r solves that by pairing **one checked frontend** with **four differential-tested backends**:

- **[One Checked Frontend](#architecture--backends):** A unified `lexer → parser → semantic → lower` pipeline ensures identical language semantics whether running dynamically, JIT-compiled, natively ahead-of-time, or in the browser.
- **[Four Execution Backends](#architecture--backends):** Run instantly on the AST interpreter (`tree`), execute on the bytecode VM with lazy Tier-1 LLVM 23 ORC v2 LLJIT (`vm`), compile standalone executables with LLVM 23 AOT / YamGC 3.0 (`native` / `spid3r-self`), or deploy in browsers, Node.js, and Workers (`wasm32`).
- **Safe by Default:** Bounds-checked containers, checked `int64` overflow, null-safety (`T?`, `?.`), exhaustive `match`, cycle-collected reference counting (**YamGC 3.0**), and safe concurrency (`spawn`, `channel()`, `mutex()`, `atomic_int()`, and `shared-mutable-capture` lint).
- **Expressive Ergonomics:** Supports main-less scripts, dedented `"""..."""` / `r"""..."""` strings, auto-escaped `html"..."` templates (`{!raw}`, `{if}`, `{for}`), list/map destructuring & complete `match` patterns (`p1 | p2`, `lo..hi`, `name @ pat`), first-class `Range` slicing, user-defined `Iterator`, LIFO `defer`, labeled loops, `try` expressions, symbolic operators (`fn +`..`fn []=`), `type` aliases, and compile-time `@derive(Eq, Display, Json)`.
- **Batteries-Included Standard Library:** `31` embedded stdlib modules, `320` native built-in functions, and `22+` built-in containers covering HTTP/WebSocket/TLS, PostgreSQL 16 / MySQL 8.4 / MariaDB 11 / SQLite (`DbPool`), SMTP STARTTLS/FTPS, JSON/TOML/YAML/XML/CSV/MsgPack/CBOR/Protobuf, linear-time regex, standard cryptography hashes/Ed25519, BLAS vectors/matrices, native `fs_watch`, and `proc_spawn` (including PTY + `proc_resize`).
- **Zero Core Dependencies:** The core interpreter, bytecode VM, compiler frontend, and Rust embedding crate (`spid3r_lang::embed`) build cleanly with `--no-default-features` and nothing else.

---

## The Spid3r Ecosystem

Spid3r connects a growing first-party ecosystem of cohesive developer platforms, frameworks, and tools built around `.matrix` / `.mt`:

### Core Platforms & Frameworks

| Project | Role | Links |
| :--- | :--- | :--- |
| **[ANSNEW IDE](https://github.com/needyamin/ansnew-ide)** | An all-in-one VS Code-grade IDE tailored for the Spid3r Programming Language, AppStudio, and Spid3rWeb. | [Repository](https://github.com/needyamin/ansnew-ide) · [Developer Docs](https://needyamin.github.io/ansnew-ide/docs/developer.html) |
| **[Spid3rWeb](https://github.com/needyamin/spid3r_web)** | Lightweight, high-performance MVC web framework for Spid3r with zero external dependencies — featuring an `O(1)` router, onion middleware, built-in ORM, templating, migrations, JWT & session auth, caching, queues, DI, events, REST resources, testing, and CLI on Spid3r's interpreter and bytecode VM. | [Repository](https://github.com/needyamin/spid3r_web) · [Developer Docs](https://needyamin.github.io/spid3r_web/docs/developer-docs.html) |
| **[Spid3r Studio](https://github.com/needyamin/spid3r-studio)** | Cross-platform app development platform with a declarative UI framework, MVC architecture, and built-in tools to create, preview, and build apps for Web, Windows, macOS, Linux, Android, and iOS from a single `.mt` codebase. | [Repository](https://github.com/needyamin/spid3r-studio) · [Documentation](https://needyamin.github.io/spid3r-studio/docs/documentation.html) |
| **[YamOS](https://github.com/needyamin/YamOS)** | Original `x86_64` operating system kernel and server platform (not a Linux fork or Unix clone) spanning bootloader handoff to userland execution — supported directly by Spid3r's `x86_64-unknown-yamos` target, `--profile=kernel`, `stdlib/yamos.matrix`, `SEC-B` Ed25519 runtime pinning, `jit-x86`, and `selfhost` bootstrap. | [Repository](https://github.com/needyamin/YamOS) |

### First-Party Tooling & Registry

- **[Package Registry (`spkg`) & `spkm`](https://spid3r-spkg.github.io/):** Decentralized, zero-install-script package distribution powered by `spider.toml`, SHA-256 `spider.lock`, `vendor/`, and Ed25519 signatures.
- **Desktop Tooling:** **`spkm-gui`** (graphical package manager), **`spid3r-control`** (desktop configuration panel for `spid3r.ini` — `49` keys across `13` sections including `[jit]` — and capability switches), and **`spid3r-gui`** (LLVM-free desktop bundle runner).
- **Editor Extensions:** **`ANSNEWTECH.spid3r-formatter`** on the [VS Code Marketplace](https://marketplace.visualstudio.com/items?itemName=ANSNEWTECH.spid3r-formatter) and [Open VSX](https://open-vsx.org/vscode/item?itemName=ANSNEWTECH.spid3r-formatter) (auto-recommended via `.vscode/extensions.json`), backed by Spid3r's built-in LSP (`spid3r lsp`) and DAP (`spid3r debug --dap`).
- **Extensible Subcommands & Embedding:** Drop any `spidr-<name>` executable on `PATH` to extend `spid3r` ([docs/ECOSYSTEM.md](docs/ECOSYSTEM.md)), embed scripts cleanly in Rust via `spid3r_lang::embed::Engine` ([docs/EMBEDDING.md](docs/EMBEDDING.md)), or bind C libraries via `extern fn` ([docs/FFI.md](docs/FFI.md)).

---

## Learning Spid3r

Spid3r maintains comprehensive, verification-checked documentation covering the language, standard library, VM/JIT internals, self-hosting compiler, and package workflows:

| Topic | Resources |
| :--- | :--- |
| **Guides & Interactive Tools** | [Language Guide](docs/html/doc.html) · [Web Playground (`wasm32`)](docs/html/playground.html) · [Package Guide](docs/html/package.html) · [Interactive Benchmarks](docs/html/benchmark.html) |
| **Language & Runtime** | [Grammar](docs/GRAMMAR.md) · [Language Spec](docs/LANGUAGE_SPEC.md) · [Standard Library](docs/STANDARD_LIBRARY.md) · [Data Structures](docs/DATA_STRUCTURES.md) · [Garbage Collection](docs/GC.md) |
| **Compilers, JIT, GUI & Embed** | [Native AOT (`YamLLVM`)](docs/NATIVE.md) · [Tier-1 ORC JIT](docs/JIT.md) · [FFI (`extern fn`)](docs/FFI.md) · [Runtime ABI](docs/selfhost/RUNTIME_ABI.md) · [GUI](docs/GUI.md) · [Embedding](docs/EMBEDDING.md) |
| **Ecosystem, Self-Host & Security** | [Ecosystem Routes](docs/ECOSYSTEM.md) · [Self-Hosting (`spid3r-self`)](docs/selfhost/README.md) · [Self-Host ADRs](docs/selfhost/SELFHOST.md) · [Environment](docs/ENVIRONMENT.md) · [Security Policy](SECURITY.md) |

---

## Installation & Quick Start

```bash
# Linux / macOS (installs spid3r, spid3r-self, spkm, spkm-gui, spid3r-control)
curl -fsSL https://raw.githubusercontent.com/needyamin/spid3r/main/install.sh | sh

# From source (core interpreter & VM — zero external dependencies)
cargo install --path . --no-default-features
```

| Platform / Feature | Install Option |
| :--- | :--- |
| **Windows** | **[Microsoft Store](https://apps.microsoft.com/detail/9NPH5XX0F6KF?hl=en&gl=BD&ocid=pdpshare)** (`9NPH5XX0F6KF`) or [GitHub Releases](https://github.com/needyamin/spid3r/releases) (includes LLVM, `spkm-gui`, `spid3r-control`) |
| **Linux / macOS** | `install.sh` installs into `~/.spid3r/bin` with interactive `PATH` & Desktop shortcut prompts |
| **Optional Cargo Features** | `native` (LLVM 23.1+ AOT & Tier-1 ORC JIT), `gui` (OS WebView desktop host), `tls` (native TLS), `jit-x86` (zero-dep strict `W^X` x86-64 JIT) |

### Hello, Spid3r

Clean, expressive syntax with interfaces, classes, generics, lambdas, null-safety, generators, and structured error handling:

```php
interface Greetable {
    public fn greet(self) -> string { return "Hi, " + self.name; }
}

class User implements Greetable {
    public let name: string;
    fn new(name: string) { self.name = name; }
}

fn main() {
    let u = User("Ada");
    let doubled = [1, 2, 3].map(x => x * 2);
    println(u.greet() + " -> " + string(doubled));
    return 0;
}
```

```bash
spid3r run hello.matrix   # or: sp run hello.mt
spid3r build hello.matrix # compile native AOT executable (requires LLVM 23)
```

---

## Architecture & Backends

![Spid3r pipeline: one front end, four backends](docs/diagrams/pipeline.svg)

| Backend | Invocation / Target | Role & Highlights |
| :--- | :--- | :--- |
| **`tree`** | `spid3r run --engine tree` | Slot-indexed AST interpreter & differential semantic oracle (`docs/ENGINE_CONTRACT.md`). |
| **`vm`** | `spvm` / `yamcvm` | 65-opcode Tier-0 decoded VM (4-entry PICs, Shape-ID map field IC, primary homogeneous `VecStorage`, fused superinstructions, lazy compact child-VM caches) paired with lazy **Tier-1 LLVM 23 ORC v2 LLJIT**. |
| **`native`** | `yamc` / `spid3r build` / `spid3r-self` | LLVM 23 AOT compiler (slot-indexed instances, static devirt, unboxed lists, 2-D LICM/BCE + fused indexing, 13-group split-staticlib slim binaries) + **YamGC 3.0** generational adaptive MT GC. |
| **`wasm`** | `spid3r bundle --target wasm` (`wasm32`) | Zero-dependency **wasm-compiled Spid3r VM (`web/spid3r.wasm`)** + JS SDK (`web/spid3r.js`) for browsers, Node.js & edge Workers. |

### Tiered VM Execution (Tier-0 + Lazy Tier-1 ORC v2 LLJIT)

![Spid3r tiered VM execution: Tier-0 interpreter, lazy Tier-1 LLVM 23 ORC v2 LLJIT, Loop-OSR and exact deopt](docs/diagrams/jit-architecture.svg)

Scripts start immediately on the **Tier-0** decoded VM with zero LLVM startup delay. When hot functions or loops cross threshold under default `--jit=auto` (or immediately under `--jit=eager`) and pass zero-LLVM eligibility preflight, Spid3r compiles verified in-memory bytecode chunks asynchronously on a background thread via delay-loaded **LLVM 23 ORC v2 LLJIT** (`default<O1>`, `64 MiB` cache cap with LRU `LLVMOrcResourceTracker` eviction, checked integer overflow IR, guarded dense `VecStorage::Int/Float` & ASCII string Loop-OSR, and speculative monomorphic leaf inlining). Any overflow, division-by-zero, type-guard miss, or budget/timeout safepoint deoptimizes cleanly via `JitDeoptPoint` back to Tier-0 — automatically disabled under `--sandbox`, `--debug`, `--prof`, `--coverage`, `--no-opt`, or `wasm32`.

> **Self-Hosting Compiler:** Stage 1→2→3 self-hosted compiler (`spid3r-self` in [selfhost/](selfhost/)) drives `build`, `check`, `compile`, and artifact verification against the SHA-256-pinned `spid3r_lang` runtime (`147` C-ABI exports + `320` natives — [docs/selfhost/README.md](docs/selfhost/README.md)).

---

## Performance & Benchmarks

![Spid3r Head-to-Head Benchmarks](docs/diagrams/benchmarks.svg)

Measured datasets cover containerized HTTP + PostgreSQL 16 (`stdlib_lab` under `256m` / `2 vCPU` cgroups), containerized HTTP/1.1 vs JVM stacks, host compute kernels, and Tier-1 ORC v2 LLJIT OSR workloads.

> **Interactive Report:** [docs/html/benchmark.html](docs/html/benchmark.html) · **Methodology:** [benchmarks/README.md](benchmarks/README.md) · **Raw JSON:** [compute-latest.json](benchmarks/json/compute-latest.json), [kernel-baseline.json](benchmarks/json/kernel-baseline.json), [jit-suite.json](benchmarks/json/jit-suite.json), [java-docker-latest.json](benchmarks/json/java-docker-latest.json) & [stdlib-docker-latest.json](benchmarks/json/stdlib-docker-latest.json)

```bash
# Reproduce locally (host micro-suite + interactive HTML report, plus Docker suites)
python tools/bench/bench_report.py && python tools/bench/bench_report.py --verify-sync
python tools/docker/stdlib_lab/run_phase6_bench.py
```

---

## Packages & Tooling

<img width="1177" height="787" alt="Spid3r Package Manager GUI" src="https://github.com/user-attachments/assets/bacb7f37-98aa-4a24-bac1-2428d1bcef0f" />

```bash
spkm init my_app && cd my_app   # initializes spider.toml + .vscode/extensions.json
spkm add nettools                # installs to vendor/ & verifies SHA-256 + Ed25519
spkm verify && spkm audit        # checks vendor/ integrity & security advisories
spkm gui                         # launches Spid3r Package Manager GUI
```

| Binary | Role | Key Commands |
| :--- | :--- | :--- |
| **`spid3r`** / **`sp`** | Unified CLI | `run` (`--jit=off\|auto\|eager`, `--prof`, `--watch`), `check` (`--error-format=json`, `--watch`), `compile`, `build`, `exec`, `disasm`, `test` (`--jobs`, `--format json\|junit`), `bench`, `fmt`, `doc`, `lsp`, `repl`, `debug` (`--dap`), `init`, `gui`, `bundle`, `info`, `config`, `control` |
| **`spkm`** / **`spkm-gui`** | Self-hosted Package Manager | `init`, `add`, `install`, `update`, `remove`, `verify`, `audit`, `tree`, `doctor`, `publish`, `gui` |
| **`spkg`** | Built-in Package Manager | `init`, `add`, `remove`, `install`, `list`, `show`, `outdated`, `audit`, `freeze`, `tree`, `verify`, `search`, `publish`, `tool`, `dist` |
| **`spid3r-control`** | Desktop Control Panel | `spid3r-control`, `--gui <app.matrixc>`, `--compile <src> -o <out>`, `--version` |
| **`spid3r-gui`** | Standalone GUI Runner | LLVM-free in-process host for `spid3r bundle --target desktop --single-file` & installers |
| **`yamc`** / **`spid3r-self`** | Native AOT Compiler | `build`, `check`, `compile`, `verify-runtime` |
| **`yamcvm`** / **`spvm`** | Bytecode Compiler & VM | `compile`, `exec`, `run`, `disasm`, `repl`, `debug` |

**Exit codes:** `0` ok · `1` compile / runtime / config-pin error · `2` CLI usage error · `4` corrupt or unpinned `.matrixc` / runtime staticlib.

---

## Security Vulnerabilities

If you discover a security vulnerability in Spid3r, please review [SECURITY.md](SECURITY.md) for responsible disclosure instructions, threat boundaries, and runtime verification guarantees.

---

## License

Spid3r is open-sourced software licensed under **GPL-3.0-or-later** with the **Spid3r Runtime Library Exception** (GPLv3 Section 7) — see [LICENSE.md](LICENSE.md). Compiled `.matrixc` bytecode, native executables, and `bundle` outputs you build may be distributed under **any license of your choice**.

---

## Acknowledgements

### Powered by the Progress of Agentic AI

A heartfelt thank you to the researchers, engineers, developers, and organizations advancing **Agentic AI and Large Language Models (LLMs)**:

| Organization | AI Model | Model Version |
| :--- | :--- | :--- |
| Google | Gemini Flash | `Gemini 3.8 Flash` |
| Google | Gemini Neon | `Gemini 4 Neon` |
| Google | Gemini Argon | `Gemini 4 Argon` |
| Google | Gemini Carbon | `Gemini 4 Carbon` |
| Google | Gemini Hydrogen | `Gemini 4 Hydrogen` |
| Z.ai | GLM Flash | `GLM-4.7-Flash` |
| DeepSeek | DeepSeek Flash | `DeepSeek-V4.1-Flash-1017` |

We appreciate everyone making advanced AI, agentic workflows, intelligent reasoning, and AI-powered developer tooling more accessible.
