<p align="center"><a href="https://github.com/needyamin/spid3r" target="_blank"><img src="https://github.com/user-attachments/assets/cc61998d-95f0-408f-942f-ec4b1256c4ac" width="800" alt="Spid3r Programming Language"></a></p>

<p align="center">
  <strong>A fast, expressive programming language with a clean, unified toolchain.</strong><br>
  One Frontend · Four Backends · Zero Core Dependencies
</p>

<p align="center">
  <a href="https://github.com/needyamin/spid3r/actions/workflows/ci.yml"><img src="https://github.com/needyamin/spid3r/actions/workflows/ci.yml/badge.svg" alt="CI Status"></a>
  <a href="https://github.com/needyamin/spid3r/releases"><img src="https://img.shields.io/badge/version-1.7.4-6f42c1" alt="Version"></a>
  <a href="#architecture"><img src="https://img.shields.io/badge/backends-4-3366cc" alt="Four Backends"></a>
  <a href="#install"><img src="https://img.shields.io/badge/core%20deps-0-brightgreen" alt="Zero Core Dependencies"></a>
  <a href="#highlights"><img src="https://img.shields.io/badge/stdlib-31%20modules%20%C2%B7%20320%20natives-brightgreen" alt="Standard Library"></a>
  <a href="LICENSE.md"><img src="https://img.shields.io/badge/license-GPL--3.0%20%2B%20exception-blue" alt="License"></a>
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#benchmarks">Benchmarks</a> ·
  <a href="#packages--tooling">Tooling</a> ·
  <a href="#ecosystem">Ecosystem</a> ·
  <a href="docs/html/doc.html">Docs</a> ·
  <a href="docs/html/playground.html">Playground</a>
</p>

---

## Highlights

| | Feature | What You Get |
| :---: | :--- | :--- |
| **1** | **One Frontend, Four Backends** | `tree` oracle · `vm` + Tier-1 LLVM 23 ORC v2 LLJIT · `native` AOT (`spid3r-self`) · `wasm32` |
| **2** | **Safe by Default** | Bounds-checked containers, checked `int64`, null-safety (`T?`, `?.`), exhaustive `match`, **YamGC 3.0** |
| **3** | **Expressive Syntax** | Main-less scripts, `html"..."` templates, generics, closures, `Iterator`, `defer`, `@derive` |
| **4** | **Batteries Included** | `31` embedded modules · `320` natives (HTTP/WS/TLS, SQLite/Postgres/MySQL, JSON/TOML/YAML/XML, regex, crypto) |
| **5** | **Zero Core Dependencies** | `--no-default-features` builds cleanly with zero external crates |
| **6** | **Self-Hosted & Verified** | Stage 1→2→3 bit-identical `spid3r-self` · `136`-program frozen corpus · `10/10` CI jobs · `8` fuzz targets |

---

## Install

```bash
# Linux / macOS (spid3r, spid3r-self, spkm, spkm-gui, spid3r-control)
curl -fsSL https://raw.githubusercontent.com/needyamin/spid3r/main/install.sh | sh

# From source (core interpreter & VM — zero external crates)
cargo install --path . --no-default-features
```

| Platform | Option |
| :--- | :--- |
| **Windows** | **[Microsoft Store](https://apps.microsoft.com/detail/9NPH5XX0F6KF?hl=en&gl=BD&ocid=pdpshare)** (`9NPH5XX0F6KF`) · [GitHub Releases](https://github.com/needyamin/spid3r/releases) |
| **Linux / macOS** | `install.sh` → `~/.spid3r/bin` |
| **Cargo Features** | `native` (LLVM 23 AOT & ORC JIT) · `gui` (WebView) · `tls` (native TLS) · `jit-x86` (strict `W^X` x86-64 JIT) |

---

## Quick Start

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
spid3r run hello.matrix           # bytecode VM + lazy Tier-1 ORC JIT
spid3r build hello.matrix         # standalone native binary (LLVM 23)
spid3r bundle --target wasm hello.matrix
```

---

## Architecture

<p align="center">
  <img src="docs/diagrams/pipeline.svg" alt="Spid3r pipeline: one front end, four backends" width="880">
</p>

| Backend | Command | Best For |
| :--- | :--- | :--- |
| **`tree`** | `spid3r run --engine tree` | Reference semantic oracle & debugging |
| **`vm`** | `spvm` / `yamcvm` | Fast startup, 65-opcode Tier-0 + lazy **Tier-1 LLVM 23 ORC v2 LLJIT** |
| **`native`** | `yamc` / `spid3r build` / `spid3r-self` | Standalone executables, `13`-group split staticlib, **YamGC 3.0** |
| **`wasm`** | `spid3r bundle --target wasm` | Offline browsers, Node.js, Deno & Workers (`web/spid3r.wasm`) |

<p align="center">
  <img src="docs/diagrams/targets.svg" alt="Five ways to ship a Spid3r program" width="880">
</p>

### Tiered VM & Lazy JIT

Cold code starts instantly on Tier-0 with zero LLVM load. Hot functions (`16,000` calls) and loops (`16,000` OSR back-edges) promote asynchronously to **Tier-1 LLVM 23 ORC v2 LLJIT** (`64 MiB` cap) and deoptimize cleanly back to Tier-0 on overflow, div0, guards, or `--sandbox`.

<p align="center">
  <img src="docs/diagrams/jit-architecture.svg" alt="Spid3r tiered VM execution: Tier-0 interpreter, lazy Tier-1 LLVM 23 ORC v2 LLJIT, Loop-OSR and exact deopt" width="880">
</p>

<details>
<summary><strong>Explore Deep-Dive Diagrams</strong> (Memory · Security · Self-Host · Trust Routes · CI/CD)</summary>

<br>

**YamGC 3.0 Memory Model** — 16B RC `Value` · 16-shard cycle GC (`34` `GcTrace` impls) · `2 MiB` `SuperSlab` + `madvise` hook
<p align="center"><img src="docs/diagrams/memory.svg" alt="YamGC 3.0 memory model" width="880"></p>

**Security & `spid3r.ini` Policy** — `49` keys / `13` sections (`21` Project · `13` TightenOnly · `15` HostOnly) · `-c` pin · `--no-project-ini`
<p align="center"><img src="docs/diagrams/security.svg" alt="Spid3r trust boundary and spid3r.ini policy" width="880"></p>

**Self-Hosting Bootstrap (`spid3r-self`)** — Stage 1→2→3 bit-identical · `152` C-ABI exports (`139` + `13` registrars) · `320` natives
<p align="center"><img src="docs/selfhost/diagrams/bootstrap-stages.svg" alt="Spid3r self-hosting bootstrap stages" width="880"></p>

**Trust Routes** — T0 stdlib (`31` modules / `320` natives) · T1 project · T2 packages · T5 AOT FFI
<p align="center"><img src="docs/diagrams/ecosystem.svg" alt="Four routes by which third-party code reaches a Spid3r program" width="880"></p>

**CI, Release & Fuzz Pipelines** — `10/10` CI jobs · multi-arch tarballs + NSIS/MSIX · `8` `cargo-fuzz` targets
<p align="center"><img src="docs/diagrams/workflows.svg" alt="Spid3r GitHub Actions workflows" width="880"></p>

</details>

---

## Benchmarks

<p align="center">
  <img src="docs/diagrams/benchmarks.svg" alt="Spid3r Head-to-Head Benchmarks" width="900">
</p>

<p align="center">
  <a href="docs/html/benchmark.html"><strong>Interactive Report</strong></a> ·
  <a href="benchmarks/README.md">Methodology</a> ·
  <a href="benchmarks/json/compute-latest.json">Compute JSON</a> ·
  <a href="benchmarks/json/jit-suite.json">JIT JSON</a> ·
  <a href="benchmarks/json/java-docker-latest.json">Docker HTTP JSON</a> ·
  <a href="benchmarks/json/stdlib-docker-latest.json">Full-Stack PG16 JSON</a>
</p>

```bash
python tools/bench/bench_report.py && python tools/bench/bench_report.py --verify-sync
```

---

## Packages & Tooling

<p align="center">
  <img src="docs/diagrams/packages.svg" alt="Spid3r package lifecycle" width="880">
</p>

<p align="center">
  <img width="880" alt="Spid3r Package Manager GUI" src="https://github.com/user-attachments/assets/bacb7f37-98aa-4a24-bac1-2428d1bcef0f">
</p>

```bash
spkm init my_app && cd my_app   # spider.toml + .vscode/extensions.json
spkm add nettools                # vendor/ + SHA-256 + Ed25519 lock
spkm verify && spkm audit        # integrity & advisory checks
spkm gui                         # visual package manager
```

| Tool | Purpose |
| :--- | :--- |
| **`spid3r`** / **`sp`** | Unified CLI (`-c/--config`, `--no-project-ini`, `run`, `check`, `compile`, `build`, `exec`, `disasm`, `test`, `bench`, `fmt`, `doc`, `lsp`, `repl`, `debug`, `gui`, `bundle`, `info`, `config`, `control`) |
| **`spkm`** / **`spkm-gui`** | Self-hosted zero-script package manager + desktop GUI ([registry](https://spid3r-spkg.github.io/)) |
| **`spkg`** | Built-in package manager (`init`, `add`, `install`, `list`, `show`, `outdated`, `audit`, `freeze --sbom`, `cache`, `tool`, `verify`, `publish`) |
| **`spid3r-control`** | Desktop Control Panel for `spid3r.ini` (auto-falls back to `spid3r control` CLI on headless Linux/BSD) |
| **`spid3r-gui`** | LLVM-free runner for standalone desktop bundles (`37` `gui_*` builtins) |
| **`yamc`** / **`spid3r-self`** | Native AOT compiler (`build`, `check`, `compile`, `verify-runtime`) |
| **`yamcvm`** / **`spvm`** | Bytecode compiler & VM (`compile`, `exec`, `run`, `disasm`, `repl`, `debug`) |

**Exit codes:** `0` ok · `1` error / broken config pin · `2` usage error · `4` tampered `.matrixc` / runtime staticlib.

---

## Ecosystem

| Project | Description | Links |
| :--- | :--- | :--- |
| **[ANSNEW IDE](https://github.com/needyamin/ansnew-ide)** | Full-featured IDE tailored for Spid3r & AppStudio | [Repo](https://github.com/needyamin/ansnew-ide) · [Docs](https://needyamin.github.io/ansnew-ide/docs/developer.html) |
| **[YConnect](https://github.com/needyamin/YConnect)** | Private LAN mesh for files, control & power (Windows + PWA, no cloud relay) | [Repo](https://github.com/needyamin/YConnect) · [Docs](https://needyamin.github.io/YConnect/docs/documents.html) |
| **[Spid3r Studio](https://github.com/needyamin/spid3r-studio)** | Cross-platform declarative UI app builder from a single `.mt` codebase | [Repo](https://github.com/needyamin/spid3r-studio) · [Docs](https://needyamin.github.io/spid3r-studio/docs/documentation.html) |
| **[YamOS](https://github.com/needyamin/YamOS)** | Original `x86_64` OS kernel supported by `x86_64-unknown-yamos`, `--profile=kernel` & `SEC-B` | [Repo](https://github.com/needyamin/YamOS) |

**Extensions & Embedding:** `ANSNEWTECH.spid3r-formatter` ([VS Code](https://marketplace.visualstudio.com/items?itemName=ANSNEWTECH.spid3r-formatter) · [Open VSX](https://open-vsx.org/vscode/item?itemName=ANSNEWTECH.spid3r-formatter)) · `spidr-<name>` CLI plugins ([docs/ECOSYSTEM.md](docs/ECOSYSTEM.md)) · Rust `spid3r_lang::embed::Engine` ([docs/EMBEDDING.md](docs/EMBEDDING.md)) · C FFI ([docs/FFI.md](docs/FFI.md)).

---

## Documentation

| Area | Links |
| :--- | :--- |
| **Interactive** | [Developer Docs](docs/html/doc.html) · [Playground (`wasm32`)](docs/html/playground.html) · [Benchmarks](docs/html/benchmark.html) · [Packages](docs/html/package.html) |
| **Language** | [Grammar](docs/GRAMMAR.md) · [Spec](docs/LANGUAGE_SPEC.md) · [Stdlib](docs/STANDARD_LIBRARY.md) · [Data Structures](docs/DATA_STRUCTURES.md) · [YamGC](docs/GC.md) |
| **Engines & ABI** | [Native AOT](docs/NATIVE.md) · [ORC JIT](docs/JIT.md) · [FFI](docs/FFI.md) · [Runtime ABI](docs/selfhost/RUNTIME_ABI.md) · [GUI](docs/GUI.md) · [Embed](docs/EMBEDDING.md) |
| **Self-Host & Security** | [Self-Host](docs/selfhost/README.md) · [ADRs](docs/selfhost/SELFHOST.md) · [Environment](docs/ENVIRONMENT.md) · [Security](SECURITY.md) |

---

## Security & License

- **Security:** See [SECURITY.md](SECURITY.md) for responsible disclosure, `--sandbox` policy boundaries, and runtime verification.
- **License:** **GPL-3.0-or-later** with the **Spid3r Runtime Library Exception** — see [LICENSE.md](LICENSE.md). Programs you compile/bundle may be distributed under **any license**.

---

## Acknowledgements

Thank you to the researchers and teams advancing **Agentic AI & LLMs**:

| Organization | Model | Version |
| :--- | :--- | :--- |
| Google | Gemini Flash / Neon / Argon / Carbon / Hydrogen | `3.8 Flash` · `4 Neon` · `4 Argon` · `4 Carbon` · `4 Hydrogen` |
| Z.ai | GLM Flash | `GLM-4.7-Flash` |
| DeepSeek | DeepSeek Flash | `DeepSeek-V4.1-Flash-1017` |
