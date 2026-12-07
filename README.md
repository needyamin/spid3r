<div align="center">

**A general-purpose language with a joyful toolchain.**

⚡ One Frontend. Four Backends. Zero Runtime Dependencies.

[![Version](https://img.shields.io/badge/version-1.6.0-6f42c1)](https://github.com/needyamin/spid3r/releases)
[![Backends](https://img.shields.io/badge/backends-4-3366cc)](#%EF%B8%8F-architecture--backends)
[![Dependencies](https://img.shields.io/badge/core%20deps-0-brightgreen)](#-install)
[![Stdlib](https://img.shields.io/badge/stdlib-26%20modules%20·%20270%20natives-brightgreen)](#-quick-start--language)
[![License](https://img.shields.io/badge/license-GPL--3.0%20%2B%20runtime%20exception-blue)](LICENSE.md)

**[Install](#-install) · [Quick Start](#-quick-start--language) · [Benchmarks](#-performance--benchmarks) · [Architecture](#%EF%B8%8F-architecture--backends) · [Packages](#-packages-spkm--spkg--control-panel-gui) · [Toolchain](#%EF%B8%8F-toolchain-clis) · [Docs](#-documentation)**

<p>
  <a href="docs/html/doc.html">📚 Docs</a> ·
  <a href="docs/html/playground.html">💻 Playground</a> ·
  <a href="https://spid3r-spkg.github.io/">📦 Package Registry</a> ·
  <a href="benchmark.html">📊 Benchmarks</a> ·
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
| **Batteries included** | `26` stdlib modules · `270` native functions · `20+` built-in containers — HTTP/WS/TLS, SQLite/PostgreSQL/MySQL, JSON/TOML/YAML/XML/CSV/MsgPack/CBOR/Protobuf, regex, crypto, BLAS vectors & matrices. |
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

**In the box:** null-safety (`T?`, `?.`), classes, interfaces, enums + exhaustive `match`, generics, `try`/`catch`, and `spawn`/channels — with all `270` natives compiled in.

---

## 🏗️ Architecture & Backends

![Spid3r pipeline: one front end, four backends](docs/diagrams/pipeline.svg)

One checked front end powers four differential-tested backends:

| Backend | Binary / Target | Role |
| :--- | :--- | :--- |
| **`tree`** | `spid3r run --engine tree` | Slot-indexed AST interpreter (`fast.rs`) & differential semantic reference oracle |
| **`vm`** | `spvm` / `yamcvm` | 65-opcode Tier-0 decoded VM (4-entry PICs, dense `i64`/`f64` views) + lazy **Tier-1 LLVM 23 ORC v2 LLJIT** (`--jit=off\|auto\|eager`, Loop-OSR) |
| **`native`** | `yamc` / `spid3r build` / `spid3r-self` | LLVM 23 AOT native compiler (slot-indexed instances, static devirt, unboxed lists, slim LLVM-free Linux binaries) + **YamGC** (16B RC/7B SSO + cooperative STW MT 32-type cycle GC) |
| **`wasm`** | `spid3r bundle --target wasm` (`wasm32`) | **Wasm-compiled Spid3r VM (`spid3r.wasm`, `wasm32`)** + JS SDK (`web/spid3r.js`) for browsers, Node.js & Workers |

### 🧠 Tiered VM Execution (Tier-0 + Lazy Tier-1 ORC v2 LLJIT)

![Spid3r tiered VM execution: Tier-0 interpreter, lazy Tier-1 LLVM 23 ORC v2 LLJIT, Loop-OSR and exact deopt](docs/diagrams/jit-architecture.svg)

Scripts start immediately on the **Tier-0** decoded VM with zero LLVM load overhead. When hot functions (`60,000` calls) or loops (`250,000` OSR back-edges) cross threshold under default `--jit=auto` (or immediately with `--jit=eager`), Spid3r compiles verified in-memory chunks via delay-loaded **LLVM 23 ORC v2 LLJIT** (`64 MiB` cache cap, checked overflow IR, speculative monomorphic inlining for 0- and 1-arg leaf methods) and deoptimizes cleanly via `JitDeoptPoint` back to Tier-0 on overflow, guard misses, or resource limits — auto-disabled under `--sandbox`, `--debug`, `--prof`, `--coverage`, `--no-opt`, or `wasm32`.

> **📖 Deep dive:** [docs/JIT.md](docs/JIT.md) ·
> **Self-Hosting:** Stage 1→2→3 self-hosted compiler (`spid3r-self` in `selfhost/`) drives `build`, `compile`, `check`, `test`, `fmt`, and artifact verification against the SHA-256-pinned `spid3r_lang` runtime (`135` C-ABI exports, `270` natives — [docs/selfhost/](docs/selfhost/README.md)).

---

## 📊 Performance & Benchmarks

> **Interactive Dashboard:** [benchmark.html](benchmark.html) · **Full Checksum-Verified Report:** [docs/html/benchmark.html](docs/html/benchmark.html) · **Raw Datasets:** [tools/bench/java_vs_spid3r/results/](tools/bench/java_vs_spid3r/results/round6_final_7stack.md) & [benchmarks/json/](benchmarks/json/compute-latest.json)

### Containerized HTTP/1.1 vs Java 21 (`--cpus=8 --memory=1g`, Docker Linux)

Measured in isolated Linux Docker containers with a native C `epoll` load generator (`5s` sustained / `1s` warmup per workload, bare `debian:trixie-slim` with **0 LLVM/Rust/Clang runtime libs** for `spid3r-aot`):

| Stack | Image | Ready | Peak RSS | `plaintext` KA c128 | `pipe16` c64 (`p99`) | `json` KA c64 | `NO-KA` c32 / c64 |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **Spid3r AOT** | **118.6 MiB** | **51.7 ms** | **15.45 MiB** | **1,286,146 req/s (#1)** | 4,117,175 (**0.635 ms #1**) | 1,119,121 | 65,460 / 155,876 |
| **Spid3r VM** | 3420.7 MiB* | **23.1 ms** | **25.29 MiB** | 1,073,472 req/s | 1,748,578 (1.465 ms) | 997,417 | **70,184** / 160,689 |
| Java ActiveJ (21) | 392.9 MiB | 230.1 ms | 189.90 MiB | 1,256,369 req/s | 9,074,488 (0.675 ms) | 1,155,447 | 40,542 / 156,209 |
| Java Undertow (21) | 396.4 MiB | 259.6 ms | 212.10 MiB | 1,231,560 req/s | 6,593,896 (0.845 ms) | 1,130,185 | 59,119 / 153,520 |
| Java Vert.x (21) | 400.8 MiB | 291.7 ms | 256.20 MiB | 1,214,238 req/s | 5,560,578 (0.835 ms) | 1,153,931 | 34,702 / 160,798 |
| Java Netty (21) | 396.2 MiB | 247.2 ms | 260.80 MiB | 1,186,318 req/s | 6,029,742 (0.845 ms) | 1,171,387 | 42,697 / 151,611 |
| Java Spring Boot (21) | 423.2 MiB | 1,071.7 ms | 518.20 MiB | 365,144 req/s | 485,867 (38.500 ms) | 316,881 | 52,962 / 126,113 |

<sub>*`spid3r-vm` runs inside the full dev toolchain container; production slim deployments use `spid3r-aot` (`118.6 MiB`). Honest tradeoff: on depth-16 pipelining (`pipe16`), Java frameworks serving static `ByteBuf` objects remain faster in raw req/s (`5.56M–9.07M` vs Spid3r's `4.12M`, which builds dynamically-typed `req`/`resp` maps across the Rust↔LLVM ABI; 1 timer-cutoff error occurred on the 5s `pipe16` run out of ~20.6M requests, `0` errors across all other workloads).</sub>

### Cloud Microservice Density (`64 MiB / 2 vCPU`, Swap Disabled) & 10.75M Soak

| Metric | Spid3r AOT | Spid3r VM | Java 21 (ActiveJ / Netty / Undertow / Vert.x / Spring Boot) |
| :--- | :--- | :--- | :--- |
| **`64 MiB / 2 vCPU` Cgroup** | **OK · `4.27 MiB` peak · `446K` plain / `382K` JSON req/s** | **OK · `6.79 MiB` peak · `382K` / `341K` req/s** | **5 / 5 `OOMKilled (exit 137)`** |
| **`256 MiB / 4 vCPU` Cgroup** | **OK · `6.64 MiB` peak · `867K` / `746K` req/s** | **OK · `7.63 MiB` peak · `676K` / `627K` req/s** | ActiveJ/Netty/Undertow/Vert.x `85.7–126.6 MiB`; Spring Boot GC-thrashed (`245.5 MiB`) |
| **10.75M Sustained Soak & Chaos** | **`10,746,553` reqs · `0` errors · `gc_live` flat (`11→20`) · `200` RSTs + `50` slowloris + `420` idle KA survived** | Verified via VM/AOT differential tests | — |

### Cross-Language Compute & Cold Start (Intel Core Ultra 7 265K)

| Workload | Spid3r AOT | Spid3r VM | Node.js (V8) | PHP | Python | Rust (`-O`) |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: |
| **CLI / Empty Startup** | **5.22 ms** | **7.43 ms** | 28.41 ms | 21.69 ms | 15.34 ms | — |
| **Prime Counting (`<50K`)** | **1.74 ms** (`1.06×` vs V8) | 6.10 ms | 1.84 ms | — | — | 1.36 ms |
| **Map 100K Insert/Lookup** | **0.61 ms** (`2.86×` vs V8) | 10.75 ms | 1.74 ms | — | — | — |
| **JSON Encode / Decode** | **21.06 ms** | 138.80 ms | 18.03 ms | — | — | — |
| **2M Arithmetic Loop** | **0.98 ms** | 20.15 ms | 13.36 ms | 17.44 ms | 39.12 ms | — |

```bash
# Reproduce the Docker vs Java 21 suite and host compute suite locally
python tools/bench/java_vs_spid3r/run_suite.py --round round6_final_7stack --duration 5
python tools/bench/java_vs_spid3r/run_cgroup_matrix.py --round round6_cgroup_matrix
python tools/bench/java_vs_spid3r/run_soak_chaos.py --round round6_soak_chaos
./target/release/spid3r bench --gate --compare --runs 5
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
| **Embedded stdlib** | Immutable, compiled-in (`26` modules, `270` natives) |
| **Vendored packages** | Zero install scripts · SHA-256 `spider.lock` + Ed25519 (`verify` / `audit` / `--frozen`) |
| **Native FFI (`extern fn`)** | Trusted C ABI + pre-link `spider.lock` hash verification (AOT only) |

---

## 🛠️ Toolchain CLIs

All commands accept `.matrix` and `.mt` files (`run`, `exec`, and `gui` also run precompiled `.matrixc` directly):

| Binary | Role | Key Commands |
| :--- | :--- | :--- |
| **`spid3r`** / **`sp`** | Unified CLI | `run` (`--prof=flamegraph\|json`, `--watch`), `check` (`--error-format=json`, `--watch`), `compile`, `build`, `exec`, `disasm`, `test` (`--jobs`, `--format json\|junit`, `--watch`), `bench`, `fmt`, `doc`, `lsp` (`signatureHelp`/`inlayHint`/`prepareRename`/FixIts), `repl`, `debug` (`--dap`, conditional breakpoints), `init` (`--template cli\|http-api\|gui-app\|lib`), `gui`, `bundle`, `info`, `config`, `control` |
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
| **Start & Ecosystem** | [Language Guide](docs/html/doc.html) · [Package Registry](https://spid3r-spkg.github.io/) · [Package Guide](docs/html/package.html) · [Playground](docs/html/playground.html) · [Benchmarks](benchmark.html) ([Full Report](docs/html/benchmark.html)) |
| **Language & Runtime** | [Grammar](docs/GRAMMAR.md) · [Standard Library](docs/STANDARD_LIBRARY.md) · [Data Structures](docs/DATA_STRUCTURES.md) · [Garbage Collection](docs/GC.md) |
| **Native, JIT, GUI & Embed** | [Native Backend](docs/NATIVE.md) · [Tier-1 JIT](docs/JIT.md) · [FFI](docs/FFI.md) · [Runtime ABI](docs/selfhost/RUNTIME_ABI.md) · [GUI](docs/GUI.md) · [Embedding](docs/EMBEDDING.md) |
| **Self-Host & Security** | [Self-Hosting](docs/selfhost/README.md) · [ADRs](docs/selfhost/SELFHOST.md) · [Environment](docs/ENVIRONMENT.md) · [Security Policy](SECURITY.md) |

---

## 📄 License

Licensed under **GPL-3.0-or-later** with the **Spid3r Runtime Library Exception** (GPLv3 Section 7) — see [LICENSE.md](LICENSE.md). Compiled `.matrixc` bytecode, native executables, and `bundle` outputs you build may be distributed under **any license of your choice**.

---

<div align="center">
<sub>One frontend · Four backends · Checked once, runs everywhere</sub>
</div>
