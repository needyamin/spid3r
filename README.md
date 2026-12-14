<div align="center">

**A general-purpose language with a joyful toolchain.**

⚡ One Frontend. Four Backends. Zero Runtime Dependencies.

[![Version](https://img.shields.io/badge/version-1.7.1-6f42c1)](https://github.com/needyamin/spid3r/releases)
[![Backends](https://img.shields.io/badge/backends-4-3366cc)](#%EF%B8%8F-architecture--backends)
[![Dependencies](https://img.shields.io/badge/core%20deps-0-brightgreen)](#-install)
[![Stdlib](https://img.shields.io/badge/stdlib-30%20modules%20·%20310%20natives-brightgreen)](#-quick-start--language)
[![License](https://img.shields.io/badge/license-GPL--3.0%20%2B%20runtime%20exception-blue)](LICENSE.md)

**[Install](#-install) · [Quick Start](#-quick-start--language) · [Benchmarks](#-performance--benchmarks) · [Architecture](#%EF%B8%8F-architecture--backends) · [Packages](#-packages-spkm--spkg--control-panel-gui) · [Toolchain](#%EF%B8%8F-toolchain-clis) · [Docs](#-documentation)**

<p>
  <a href="docs/html/doc.html">📚 Docs</a> ·
  <a href="docs/html/playground.html">💻 Playground</a> ·
  <a href="https://spid3r-spkg.github.io/">📦 Package Registry</a> ·
  <a href="docs/html/benchmark.html">📊 Benchmarks</a> ·
  <a href="https://github.com/needyamin/spid3r/releases">🚀 Releases</a> ·
  <a href="https://apps.microsoft.com/detail/9NPH5XX0F6KF?hl=en&gl=BD&ocid=pdpshare">🪟 Microsoft Store</a> ·
  <a href="https://marketplace.visualstudio.com/items?itemName=ANSNEWTECH.spid3r-formatter">🧩 VS Code</a>
</p>

<img width="800" alt="Spid3r Programming Language" src="https://github.com/user-attachments/assets/cc61998d-95f0-408f-942f-ec4b1256c4ac" />

</div>

---

Spid3r (`.matrix` / `.mt`) is a general-purpose programming language with **identical semantics across four execution backends** — AST interpreter, tiered bytecode VM, LLVM native AOT, and a WebAssembly (`wasm32`) runtime bundle. One language, checked once, runs everywhere from the terminal to the browser.

| | |
|---|---|
| **One frontend** | A single checked pipeline (`lexer → parser → semantic → lower`) feeds all four backends — differential-tested against each other. |
| **Four backends** | Interpret instantly, run on a tiered JIT VM, compile to native AOT, or bundle the wasm-compiled VM (`wasm32`) for browsers, Node.js, and Workers. |
| **Memory-corruption-safe** | Bounds-checked containers, checked `int64` overflow, null-safety (`T?`, `?.`), and cycle-collected RC — with `atomic_int()`, `mutex()`, and `channel()` (+ `shared-mutable-capture` lint) for safe concurrent shared state. |
| **Batteries included** | `30` stdlib modules · `310` native functions · `22+` built-in containers — HTTP/WS/TLS, SQLite/PostgreSQL 16/MySQL 8.4/MariaDB 11 (`DbPool`), SMTP STARTTLS/FTPS, JSON/TOML/YAML/XML/CSV/MsgPack/CBOR/Protobuf, linear-time regex, crypto, BLAS vectors & matrices, native `fs_watch` & `proc_spawn` (incl. PTY + `proc_resize`). |
| **Zero dependencies** | The core VM, interpreter, and Rust embedding crate (`spid3r_lang::embed`) build with `cargo` and nothing else. |

---

## 🚀 Install

```bash
# Linux / macOS (installs spid3r, spid3r-self, spkm, spkm-gui, spid3r-control)
curl -fsSL https://raw.githubusercontent.com/needyamin/spid3r/main/install.sh | sh

# From source (core VM & interpreter — zero external dependencies)
cargo install --path . --no-default-features
```

| Platform / Tool | How to Install |
| :--- | :--- |
| **Windows** | **[Microsoft Store](https://apps.microsoft.com/detail/9NPH5XX0F6KF?hl=en&gl=BD&ocid=pdpshare)** (`9NPH5XX0F6KF`) · [Releases](https://github.com/needyamin/spid3r/releases) (includes LLVM, `spkm-gui`, `spid3r-control`, and opt-in Desktop shortcut) |
| **Linux / macOS** | `install.sh` installs into `~/.spid3r/bin` with interactive `PATH` & Desktop shortcut prompts |
| **Native AOT / GUI** | Requires **LLVM 23.1+** (`native`) and OS WebView (`gui` — WebView2 / WebKit2GTK / WKWebView) |
| **Editor Support** | Install **`ANSNEWTECH.spid3r-formatter`** from the [VS Code Marketplace](https://marketplace.visualstudio.com/items?itemName=ANSNEWTECH.spid3r-formatter) or [Open VSX](https://open-vsx.org/vscode/item?itemName=ANSNEWTECH.spid3r-formatter) (auto-recommended via `.vscode/extensions.json`) |

---

## ⚡ Quick Start & the Language

Clean, expressive syntax — classes, interfaces, generics, lambdas, null-safety, and more:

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
```

**In the box:** null-safety (`T?`, `?.`), classes, interfaces, enums + exhaustive `match`, generics, `try`/`catch`, lazy `yield` / `for x in gen()` streams (+ `file_read_chunks`), and `spawn`/channels — with all `310` natives and `30` stdlib modules compiled in.

---

## 🏗️ Architecture & Backends

![Spid3r pipeline: one front end, four backends](docs/diagrams/pipeline.svg)

One checked front end powers four differential-tested backends:

| Backend | Binary / Target | Role |
| :--- | :--- | :--- |
| **`tree`** | `spid3r run --engine tree` | Slot-indexed AST interpreter (`fast.rs`) & differential semantic reference oracle |
| **`vm`** | `spvm` / `yamcvm` | 65-opcode Tier-0 decoded VM (4-entry PICs, Shape-ID map field IC, primary homogeneous `VecStorage`, fused index-set/aug-assign/2-D/string-char-cmp superinstructions, lazy compact child-VM caches, fused `ord(s[i])`) + lazy **Tier-1 LLVM 23 ORC v2 LLJIT** (`--jit=off\|auto\|eager`, zero-LLVM preflight, adaptive tiering, dense `VecStorage`/ASCII string Loop-OSR, `default<O1>` + LRU cache eviction) |
| **`native`** | `yamc` / `spid3r build` / `spid3r-self` | LLVM 23 AOT native compiler (slot-indexed instances, static devirt, unboxed lists, 2-D LICM/BCE + fused indexing, slice-specialized recursion, 13-group split-staticlib slim binaries) + **YamGC 3.0** (16B RC/7B SSO + O(1) ASCII flag, `VecStorage`, `MapShape`/56B `MapData`, 24B `GcWeak` generational adaptive MT GC, 256-bit zero-alloc `AOT_HEAP` slabs, idle TLS trimming, & `spid3rinfo()["Memory"]`) |
| **`wasm`** | `spid3r bundle --target wasm` (`wasm32`) | **Wasm-compiled Spid3r VM (`spid3r.wasm`, `wasm32`)** + JS SDK (`web/spid3r.js`) for browsers, Node.js & Workers |

### 🧠 Tiered VM Execution (Tier-0 + Lazy Tier-1 ORC v2 LLJIT)

![Spid3r tiered VM execution: Tier-0 interpreter, lazy Tier-1 LLVM 23 ORC v2 LLJIT, Loop-OSR and exact deopt](docs/diagrams/jit-architecture.svg)

Scripts start immediately on the **Tier-0** decoded VM with zero LLVM load overhead. When hot functions (`60,000` calls) or loops (`250,000` OSR back-edges) cross threshold and pass zero-LLVM eligibility preflight (keeping `<= 24`-inst loop-free pure leaves on Tier-0 standalone while still allowing inlining, plus adaptive cold-DLL gating before loading `LLVM-C.dll` and lower warm thresholds once loaded) under default `--jit=auto` (or immediately and synchronously with `--jit=eager`), Spid3r compiles verified in-memory chunks via delay-loaded **LLVM 23 ORC v2 LLJIT** (`--jit=auto` compiles asynchronously on a background thread so short Tier-0 runs incur zero compile stall; fast `default<O1>` pass pipeline, `64 MiB` cache cap with LRU `LLVMOrcResourceTracker` eviction, checked overflow IR, guarded dense `VecStorage::Int/Float` & ASCII string OSR lowering, and speculative monomorphic inlining for 0- and 1-arg leaf methods) and deoptimizes cleanly via `JitDeoptPoint` back to Tier-0 on overflow, guard misses, or resource limits — auto-disabled under `--sandbox`, `--debug`, `--prof`, `--coverage`, `--no-opt`, or `wasm32`.

> **📖 Deep dive:** [docs/JIT.md](docs/JIT.md) ·
> **Self-Hosting:** Stage 1→2→3 self-hosted compiler (`spid3r-self` in `selfhost/`) drives `build`, `compile`, `check`, `test`, `fmt`, and artifact verification against the SHA-256-pinned `spid3r_lang` runtime (`147` C-ABI exports: `134` trampolines + `13` split-staticlib registrars, `310` natives — [docs/selfhost/](docs/selfhost/README.md)).

---

## 📊 Performance & Benchmarks

![Spid3r v1.7.0 Head-to-Head Benchmarks: Containerized HTTP/1.1 vs Java 21, Full-Stack HTTP + PostgreSQL 16 vs Node.js/PHP/Python, Compute Micro-Suite, and Tier-1 ORC v2 LLJIT](docs/diagrams/benchmarks.svg)

> **Full Interactive Statistical Report (Charts, Tables & Comparator):** [docs/html/benchmark.html](docs/html/benchmark.html) · **Methodology:** [benchmarks/README.md](benchmarks/README.md) · **Raw JSON Datasets:** [compute-latest.json](benchmarks/json/compute-latest.json), [java-docker-latest.json](benchmarks/json/java-docker-latest.json) & [stdlib-docker-latest.json](benchmarks/json/stdlib-docker-latest.json)

```bash
# Reproduce locally (host micro-suite + interactive report, plus Docker suites)
python tools/bench/bench_report.py && python tools/bench/bench_report.py --verify-sync
python tools/docker/stdlib_lab/run_phase6_bench.py
```

---

## 📦 Packages (`spkm` / `spkg`) & Control Panel GUI

<img width="1177" height="787" alt="Spid3r Package Manager GUI" src="https://github.com/user-attachments/assets/bacb7f37-98aa-4220-b9ce-e7919102b29c" />

Both **`spkm`** (CLI + **`spkm-gui`** desktop manager) and **`spkg`** connect directly to **[spid3r-spkg.github.io](https://spid3r-spkg.github.io/)** using `spider.toml`, SHA-256 `spider.lock`, `vendor/`, and Ed25519 signatures — with **zero** install-time scripts.

```bash
spkm init my_app && cd my_app   # creates project + .vscode/extensions.json
spkm add nettools                # installs & verifies SHA-256 + Ed25519
spkm verify && spkm audit        # checks vendor/ integrity & advisories
spkm gui                         # launches Spid3r Package Manager GUI
```

- **`spkm-gui`:** Instant Global Workspace (`~/.spkm/global`), in-app Folder Browser, 0 ms cached offline startup (`ETag`/`304`, `HTTP 429` cooldown, mirror failover), optional in-repo developer package icons (`[package] icon`, `≤ 64 KiB` raster with default-icon fallback), background verification, clickable **Full Info** registry links, and automatic rollback.
- **`spid3r-control`:** Desktop Control Panel for `spid3r.ini` (`49/49` keys across `13` sections including `[jit]`), Safety capability switches, Language Workbench, and one-click **Package Manager** / **Spid3r Shell** launchers.

| Code Route | Trust & Integrity |
| :--- | :--- |
| **Embedded stdlib** | Immutable, compiled-in (`30` modules, `310` natives) |
| **Vendored packages** | Zero install scripts · SHA-256 `spider.lock` + Ed25519 (`verify` / `audit` / `--frozen`) |
| **Native FFI (`extern fn`)** | Trusted C ABI + pre-link `spider.lock` hash verification (AOT only) |

---

## 🛠️ Toolchain CLIs

All commands accept `.matrix` and `.mt` files (`run`, `exec`, and `gui` also run precompiled `.matrixc` directly):

| Binary | Role | Key Commands |
| :--- | :--- | :--- |
| **`spid3r`** / **`sp`** | Unified CLI | `run` (`--prof=flamegraph\|json`, `--watch`, transitive-import LRU `.matrixc` cache), `check` (`--error-format=json`, `--watch`, `unhoisted-loop-work` lint), `compile`, `build`, `exec`, `disasm`, `test` (`--jobs`, `--format json\|junit`, `--watch`), `bench`, `fmt`, `doc`, `lsp` (`signatureHelp`/`inlayHint`/`prepareRename`/FixIts/`workspace/symbol`), `repl`, `debug` (`--dap`, conditional breakpoints), `init` (`--template cli\|http-api\|gui-app\|lib`), `gui`, `bundle`, `info`, `config`, `control` |
| **`spkm`** / **`spkm-gui`** | Self-hosted Package Manager | `init`, `add`, `install`, `update`, `remove`, `verify`, `audit`, `tree`, `doctor`, `publish`, `gui` |
| **`spkg`** | In-process Package Manager | `init`, `add`, `remove`, `install`, `list`, `show`, `outdated`, `audit`, `freeze`, `tree`, `verify`, `search`, `publish`, `tool`, `dist` |
| **`spid3r-control`** | Desktop Control Panel | `spid3r-control`, `--gui <app.matrixc>`, `--compile <src> -o <out>`, `--version` |
| **`spid3r-gui`** | Standalone GUI Runner | LLVM-free in-process host for `spid3r bundle --target desktop --single-file` & native installers (`--format exe\|nsis\|msix\|app\|deb\|appdir`) |
| **`yamc`** / **`spid3r-self`** | Native AOT compiler | `build`, `check`, `compile`, `verify-runtime` |
| **`yamcvm`** / **`spvm`** | Bytecode compiler & VM | `compile`, `exec`, `run`, `disasm`, `repl`, `debug` |

**Exit codes:** `0` ok · `1` compile / runtime / config-pin error · `2` CLI usage error · `4` corrupt or unpinned `.matrixc` / runtime staticlib.

---

## 📚 Documentation

| Category | Links |
| :--- | :--- |
| **Start & Ecosystem** | [Language Guide](docs/html/doc.html) · [Package Registry](https://spid3r-spkg.github.io/) · [Package Guide](docs/html/package.html) · [Playground](docs/html/playground.html) · [Benchmarks](docs/html/benchmark.html) |
| **Language & Runtime** | [Grammar](docs/GRAMMAR.md) · [Standard Library](docs/STANDARD_LIBRARY.md) · [Data Structures](docs/DATA_STRUCTURES.md) · [Garbage Collection](docs/GC.md) |
| **Native, JIT, GUI & Embed** | [Native Backend](docs/NATIVE.md) · [Tier-1 JIT](docs/JIT.md) · [FFI](docs/FFI.md) · [Runtime ABI](docs/selfhost/RUNTIME_ABI.md) · [GUI](docs/GUI.md) · [Embedding](docs/EMBEDDING.md) |
| **Self-Host & Security** | [Self-Hosting](docs/selfhost/README.md) · [ADRs](docs/selfhost/SELFHOST.md) · [Environment](docs/ENVIRONMENT.md) · [Security Policy](SECURITY.md) |

---

## 📄 License

Licensed under **GPL-3.0-or-later** with the **Spid3r Runtime Library Exception** (GPLv3 Section 7) — see [LICENSE.md](LICENSE.md). Compiled `.matrixc` bytecode, native executables, and `bundle` outputs you build may be distributed under **any license of your choice**.

---

## 🙏 Special Thanks & Acknowledgements

### Powered by the Progress of Agentic AI

A heartfelt thank you to the researchers, engineers, developers, and organizations advancing **Agentic AI and Large Language Models (LLMs)**.

This project recognizes and appreciates the incredible work behind these AI models:

### 🤖 AI Models & Contributors

| Organization | AI Model | Model Version |
|---|---|---|
| Google | Gemini Flash | `Gemini 3.8 Flash` |
| Google | Gemini Neon | `Gemini 4 Neon` |
| Google | Gemini Argon | `Gemini 4 Argon` |
| Google | Gemini Carbon | `Gemini 4 Carbon` |
| Z.ai | GLM Flash | `GLM-4.7-Flash` |
| DeepSeek | DeepSeek Flash | `DeepSeek-V4.1-Flash-1017` |

### ❤️ Our Appreciation

We sincerely appreciate everyone making advanced AI, agentic workflows, intelligent reasoning, and AI-powered development more accessible.

**Thank you for pushing the boundaries of artificial intelligence and inspiring the next generation of software development.**

---
