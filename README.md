<div align="center">

**A general-purpose language with a joyful toolchain.**

⚡ One Frontend. Four Backends. Zero Runtime Dependencies.

[![Version](https://img.shields.io/badge/version-1.7.0-6f42c1)](https://github.com/needyamin/spid3r/releases)
[![Backends](https://img.shields.io/badge/backends-4-3366cc)](#%EF%B8%8F-architecture--backends)
[![Dependencies](https://img.shields.io/badge/core%20deps-0-brightgreen)](#-install)
[![Stdlib](https://img.shields.io/badge/stdlib-30%20modules%20·%20280%20natives-brightgreen)](#-quick-start--language)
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
| **Batteries included** | `30` stdlib modules · `280` native functions · `22+` built-in containers — HTTP/WS/TLS, SQLite/PostgreSQL 16/MySQL 8.4/MariaDB 11 (`DbPool`), SMTP STARTTLS/FTPS, JSON/TOML/YAML/XML/CSV/MsgPack/CBOR/Protobuf, linear-time regex, crypto, BLAS vectors & matrices. |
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

**In the box:** null-safety (`T?`, `?.`), classes, interfaces, enums + exhaustive `match`, generics, `try`/`catch`, and `spawn`/channels — with all `280` natives and `30` stdlib modules compiled in.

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
> **Self-Hosting:** Stage 1→2→3 self-hosted compiler (`spid3r-self` in `selfhost/`) drives `build`, `compile`, `check`, `test`, `fmt`, and artifact verification against the SHA-256-pinned `spid3r_lang` runtime (`135` C-ABI exports, `280` natives — [docs/selfhost/](docs/selfhost/README.md)).

---

## 📊 Performance & Benchmarks

> **Full Interactive Statistical Report (Graphs & Head-to-Head Comparator):** [docs/html/benchmark.html](docs/html/benchmark.html) · **Benchmark Suite & Methodology:** [benchmarks/README.md](benchmarks/README.md) · **Raw JSON Datasets:** [benchmarks/json/](benchmarks/json/compute-latest.json), [java-docker-latest.json](benchmarks/json/java-docker-latest.json) & [stdlib-docker-latest.json](benchmarks/json/stdlib-docker-latest.json)

### 1. Head-to-Head: Containerized HTTP/1.1 vs Java 21 (Linux Docker)

Measured in isolated Linux Docker containers (`--cpus=8 --memory=1g`, 5s sustained / 1s warmup, native C `epoll` load generator; bare `debian:trixie-slim` with **0 LLVM/Rust/Clang runtime libs** for `spid3r-aot`):

| Stack | `plaintext` KA c128 | `json` KA c64 | `NO-KA` c32 | Peak RSS (1 GiB) | Ready | `64 MiB / 2 vCPU` Pod |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- |
| **Spid3r AOT** | **1,286,146 req/s (#1)** | 1,119,121 req/s | 65,460 req/s | **15.45 MiB** (`12–34×` less) | **51.7 ms** | **OK · `4.27 MiB` · `446K` req/s** |
| **Spid3r VM** | 1,073,472 req/s | 997,417 req/s | **70,184 req/s (#1)** | **25.29 MiB** | **23.1 ms** | **OK · `6.79 MiB` · `382K` req/s** |
| Java ActiveJ (21) | 1,256,369 req/s | 1,155,447 req/s | 40,542 req/s | 189.90 MiB | 230.1 ms | `OOMKilled (exit 137)` |
| Java Undertow (21) | 1,231,560 req/s | 1,130,185 req/s | 59,119 req/s | 212.10 MiB | 259.6 ms | `OOMKilled (exit 137)` |
| Java Vert.x (21) | 1,214,238 req/s | 1,153,931 req/s | 34,702 req/s | 256.20 MiB | 291.7 ms | `OOMKilled (exit 137)` |
| Java Netty (21) | 1,186,318 req/s | 1,171,387 req/s | 42,697 req/s | 260.80 MiB | 247.2 ms | `OOMKilled (exit 137)` |
| Java Spring Boot (21) | 365,144 req/s | 316,881 req/s | 52,962 req/s | 518.20 MiB | 1,071.7 ms | `OOMKilled (exit 137)` |

<sub>**Soak & Chaos:** `10,746,553` sustained requests with **`0` errors**, flat YamGC (`gc_live 11→20`), and `200` abrupt RSTs + `50` slowloris + `420` idle keep-alives survived. **Honest tradeoff:** on depth-16 pipelining (`pipe16`), Java static `ByteBuf` stacks lead in raw throughput (`5.56M–9.07M` vs Spid3r AOT's `4.12M req/s`), while Spid3r AOT holds **#1** `pipe16` tail latency (`p99 = 0.635 ms`).</sub>

### 1b. Head-to-Head: Full-Stack HTTP + PostgreSQL 16 + JSON + Gzip (Linux Docker)

Identical REST endpoint (`GET /item?name=precision-check` → parameterized Postgres 16 `SELECT` → JSON serialize → `gzip`) under identical cgroup caps (`--memory=256m --memory-swap=256m --cpus=2`, 3s warmup + 5 × 5s timed passes, 16 concurrent keep-alive connections; [`stdlib-docker-latest.json`](benchmarks/json/stdlib-docker-latest.json)):

| Runtime | Median req/s | p50 (ms) | p99 (ms) | Peak RSS | Cold Start | MAD / 2-Pass Diff | Errors |
| :--- | ---: | ---: | ---: | ---: | ---: | :--- | ---: |
| **Spid3r AOT** | **12,508.4 req/s (#1)** | **1.17** | **3.02** | **8.19 MiB** | 6.2 ms | `1.51%` / `0.85%` | **0** |
| **Spid3r VM (+JIT)** | **12,163.5 req/s (#2)** | 1.41 | 3.50 | **10.70 MiB** | **5.8 ms** | `0.51%` / `1.04%` | **0** |
| Node.js (`pg.Pool`) | 7,768.1 req/s | 2.02 | 3.40 | 20.89 MiB | 8.7 ms | `1.00%` / `0.25%` | 0 |
| PHP 8.3-FPM + Nginx | 6,616.1 req/s | 0.66 | 70.50 | 29.25 MiB | 6.2 ms | `1.06%` / `0.64%` | 0 |
| Python Uvicorn | 3,980.3 req/s | 4.08 | 5.76 | 58.81 MiB | 7.1 ms | `0.22%` / `0.09%` | 0 |

<sub>**Real-Server Stdlib Lab Suitability:** **100.0 / 100 (`PRODUCTION_READY`, 0 critical failures)** across **39 / 39** checks (`tree`, `vm`, `aot` against live Postgres 16, MySQL 8.4, MariaDB 11, Nginx 1.27 + FastCGI, Caddy 2 TLS 1.3, Mailpit STARTTLS, vsftpd FTPS, and Toxiproxy chaos) plus **4 / 4** strict no-swap `64 MiB`/`128 MiB` cgroup & live Postgres restart recovery tests.</sub>

### 2. Head-to-Head: Cross-Language Compute, Micro-Suite & Startup (`v1.6.0`, Lower Is Faster)

Checksum-verified, startup-subtracted compute times on Intel Core Ultra 7 265K ([`compute-latest.json`](benchmarks/json/compute-latest.json) & [`micro-suite.json`](benchmarks/json/micro-suite.json)):

| Workload | Spid3r AOT | Spid3r VM | Node.js (V8) | PHP 8.3 | Python 3.15 | Rust (`-O`) | AOT vs Node (V8) |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | :--- |
| **CLI / Empty Startup** | **6.08 ms** | **5.43 ms** | 29.01 ms | 22.63 ms | 16.09 ms | — | **`4.8×` faster** |
| **Prime Counting (`<50K`)** | **1.62 ms** | 5.59 ms | 1.76 ms | — | — | 1.35 ms | **`1.08×` faster** |
| **Map 100K Insert/Lookup** | **0.09 ms** | 0.96 ms | 1.57 ms | — | — | — | **sub-ms vs `1.57 ms`** |
| **JSON Encode / Decode** | 22.20 ms | 40.17 ms | **17.88 ms** | — | — | — | `1.24×` slower |
| **2M Arithmetic Loop** | **1.36 ms** | 20.92 ms | 11.71 ms | 17.86 ms | 39.46 ms | — | **`8.6×` faster** |
| **200K Method Dispatch** | **2.55 ms** | 11.20 ms | 3.68 ms | 8.66 ms | 6.03 ms | — | **`1.4×` faster** |
| **30K String Building** | **0.62 ms** | 1.92 ms | 5.25 ms | 3.96 ms | 2.46 ms | — | **`8.5×` faster** |
| **40K Closures** | **0.53 ms** | 4.31 ms | 4.62 ms | 2.74 ms | 2.95 ms | — | **`8.7×` faster** |

### 3. Head-to-Head: Tier-0 VM vs Tier-1 ORC v2 LLJIT vs YamLLVM AOT (`v1.6.0`)

| Workload (`benchmarks/spid3r/jit/`) | Tier-0 (`--jit=off`) | Tier-1 Auto | Tier-1 Eager | YamLLVM AOT | Eager JIT / AOT Gain |
| :--- | ---: | ---: | ---: | ---: | :--- |
| **20M-iter Loop-OSR** | 369.7 ms | 69.4 ms | **30.6 ms** | **12.1 ms** | **`12.1×` JIT / `30.5×` AOT** |
| **10M Bitwise Mix** | 2,221.1 ms | 480.4 ms | **43.1 ms** | **26.0 ms** | **`51.6×` JIT / `85.3×` AOT** |
| **Recursive `fib(30)`** | 240.5 ms | 31.9 ms | **23.2 ms** | **2.45 ms** | **`10.3×` JIT / `98.0×` AOT** |
| **3M Leaf Methods** | 130.3 ms | 105.0 ms | **17.1 ms** | 27.9 ms | **`7.6×` JIT / `4.7×` AOT** |

```bash
# Reproduce locally (host micro-suite + interactive report, plus Docker vs Java 21)
python tools/bench/bench_report.py && python tools/bench/bench_report.py --verify-sync
python tools/bench/java_vs_spid3r/run_suite.py --round round6_final_7stack --duration 5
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
| **Embedded stdlib** | Immutable, compiled-in (`30` modules, `280` natives) |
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
| **Start & Ecosystem** | [Language Guide](docs/html/doc.html) · [Package Registry](https://spid3r-spkg.github.io/) · [Package Guide](docs/html/package.html) · [Playground](docs/html/playground.html) · [Benchmarks](docs/html/benchmark.html) |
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
