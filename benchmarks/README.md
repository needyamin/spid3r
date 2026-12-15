# Spid3r Benchmarks

Reproducible, checksum-verified benchmark suite comparing **Spid3r AOT (YamLLVM)**, **Self-Host AOT (`spid3r-self`)**, **Spid3r VM (`spvm` + Tier-1 LLVM 23 ORC v2 LLJIT / Tier-0 `--jit=off`)**, and the **AST Tree Oracle** against **Java 21** (ActiveJ, Netty, Undertow, Vert.x, Spring Boot), **Node.js (V8)**, **PHP**, **Python**, and **Rust**.

All structured JSON datasets, frozen baselines, footprint budgets, and SHA-256 provenance manifests are consolidated in [`benchmarks/json/`](json/), and rendered into the interactive visual report at [`docs/html/benchmark.html`](../docs/html/benchmark.html).

## Directory Layout

```text
benchmarks/
├── run.py                       # Unified benchmark runner + report generator (forwards to tools/bench/bench_report.py)
├── data/                        # Shared inputs for Cross-Language workloads (input.txt [88w], lev20.txt [20w])
├── spid3r/                      # Spid3r (.matrix) workloads
│   ├── languages/               # Controlled Cross-Language Suite (hello-world, fibonacci, loops, levenshtein, lev_variants)
│   ├── arith.matrix             # 2M-iteration integer loop (gated)
│   ├── closures.matrix          # 20K closure allocations & calls (gated)
│   ├── json.matrix              # 2K JSON write/parse round-trips (gated)
│   ├── list.matrix              # 100K list push/pop churn (gated)
│   ├── map.matrix               # 20K map insert/lookup churn (gated)
│   ├── methods.matrix           # 200K object method calls (gated)
│   ├── strings.matrix           # 30K string concatenations (gated)
│   ├── tasks.matrix             # 2K spawn/channel round-trips (gated)
│   ├── set.matrix               # Set add/contains churn (gated)
│   ├── equality.matrix          # Scalar equality churn (gated)
│   ├── stress_suite.matrix      # Mixed correctness suite (ungated)
│   ├── jit/                     # Tier-0 vs Tier-1 LLVM 23 ORC v2 LLJIT & Loop-OSR workloads
│   ├── kernels/                 # Checksum-pinned 5-mode regression kernels (matmul, loops_unhoisted, levenshtein, quicksort)
│   └── compute/                 # Checksum-pinned Phase 0 compute workloads + calibration
├── python/                      # Python 3 reference suite (languages.py, micro-suite & compute/)
├── php/                         # PHP 8 reference suite (languages.php, micro-suite & compute/)
├── nodejs/                      # Node.js (V8) reference suite (languages.js, micro-suite & compute/)
├── rust/                        # Rust (-O3 / LTO) reference crate (Cargo.toml, src/main.rs & compute/prime.rs)
├── selfhost/                    # Frozen compiler-throughput corpus inputs & MANIFEST.sha256
└── json/                        # All JSON datasets, baselines, budgets & SHA-256 manifests
    ├── micro-suite.json         # Latest multi-runtime micro-suite (Spid3r AOT/Self-Host/VM/Tree, Rust, Node, PHP, Python)
    ├── languages-suite.json     # Interleaved Cross-Language Suite (hello-world, fibonacci, loops, levenshtein)
    ├── jit-suite.json           # Latest Tier-0 vs Tier-1 ORC v2 LLJIT (--jit=auto/eager) vs AOT
    ├── compute-baseline.json    # Frozen Phase 11 P-1 3-way compute baseline (VM, AOT, Node, Rust)
    ├── compute-latest.json      # Latest Phase 0 compute snapshot (median, +/-MAD%, 2-pass agreement)
    ├── kernel-baseline.json     # 5-mode (tree, vm_off, vm_auto, vm_eager, aot) + Peak RSS kernel baseline
    ├── selfhost-baseline.json   # Frozen Phase 11 P-2 Stage-0 vs Stage-1 compiler throughput baseline
    ├── selfhost-latest.json     # Latest Stage-0 vs Stage-1 self-host compiler snapshot
    ├── footprint-budgets.json   # Cold start, peak working set, commit & release binary size budgets
    ├── java-docker-latest.json  # Consolidated Spid3r vs Java 21 Docker 7-stack, cgroup & 10.75M soak data
    ├── stdlib-docker-latest.json # Consolidated Real-Server Stdlib Lab & Full-Stack PostgreSQL 16 Docker data
    ├── compute-manifest.json    # SHA-256 workload provenance & integrity manifest
    └── SOURCES.sha256           # sha256sum ledger for compute-manifest.json
```

Containerized HTTP/1.1, microservice cgroup (`64 MiB` / `256 MiB`, swap disabled), and `10.75M`-request soak harnesses live in [`tools/bench/java_vs_spid3r/`](../tools/bench/java_vs_spid3r/) with raw per-round artifacts in [`tools/bench/java_vs_spid3r/results/`](../tools/bench/java_vs_spid3r/results/). Cross-platform Peak RSS capture, interleaved cross-language runner, and 5-mode kernel regression harnesses live in [`tools/bench/rss_measure.py`](../tools/bench/rss_measure.py), [`tools/bench/languages_bench.py`](../tools/bench/languages_bench.py), and [`tools/bench/kernel_bench.py`](../tools/bench/kernel_bench.py).

## Quick Commands

```bash
# 1. Measure ALL ecosystems (Spid3r AOT, Self-Host AOT, Spid3r VM/Tree, Rust, Node.js, PHP, Python + JIT + Languages) and auto-update docs/html/benchmark.html
python benchmarks/run.py
# Or include Phase 0 selfhost-latest.json & compute-latest.json refresh:
python benchmarks/run.py --all
# Fast smoke run (reduced rounds + lev20):
python benchmarks/run.py --quick

# 2. Re-render docs/html/benchmark.html from existing benchmarks/json/*.json without re-measuring
python tools/bench/bench_report.py --render

# 3. Verify report figures & rectangular table sync against JSON datasets
python tools/bench/bench_report.py --verify-sync

# 4. Run only the interleaved Cross-Language Suite (writes benchmarks/json/languages-suite.json)
python tools/bench/languages_bench.py [--quick]

# 5. In-tree differential + perf gate (tree == vm stdout)
spid3r bench --gate --compare --runs 5

# 6. Phase 0 integrity, fixture conformance, sensitivity & statistical compute protocol
python tools/bench/phase0_manifest.py --verify
python tools/bench/phase0_fixtures.py --verify
python tools/bench/phase0_selftest.py
python tools/bench/phase0_bench.py --verify
python tools/bench/phase0_bench.py --verify-selfhost
python tools/bench/phase0_bench.py --measure --advisory --out benchmarks/json/compute-latest.json
python tools/bench/phase0_bench.py --selfhost-bench --advisory --out benchmarks/json/selfhost-latest.json

# 7. Regression kernels (5 modes: tree, vm_off, vm_auto, vm_eager, aot + Peak RSS)
python tools/bench/kernel_bench.py --verify --bin target/release/spid3r
python tools/bench/kernel_bench.py --measure --bin target/release/spid3r --out benchmarks/json/kernel-baseline.json

# 8. Containerized Spid3r vs Java 21 HTTP/1.1, Cgroup & 10.75M Soak Suite (requires Docker)
python tools/bench/java_vs_spid3r/run_suite.py --round round6_final_7stack --duration 5
python tools/bench/java_vs_spid3r/run_cgroup_matrix.py --round round6_cgroup_matrix
python tools/bench/java_vs_spid3r/run_soak_chaos.py --round round6_soak_chaos
```

## Statistical & Measurement Discipline

- **Fresh-process & interleaved isolation:** Micro-suite and Phase 0 spawn fresh OS processes to eliminate cross-workload JIT/cache bleed; the Cross-Language Suite interleaves all runtimes per round after a discarded warmup pass to neutralize thermal/OS drift and records both external wall clock and in-process `WORK_NS=` timing (`startup = wall - work`).
- **Robust statistics (Phase 0):** `9` warmups + `21` measured repeats across `2` independent passes, reporting **median** and **MAD** (Median Absolute Deviation) with `MAD/median <= 5%` and two-pass agreement `<= 3%`, plus calibrated `internal hr` fallback when external spawn jitter dominates sub-2 ms runs.
- **Checksum-first acceptance:** Every workload prints a deterministic output or pinned `RESULT` checksum verified before a sample is accepted; `spid3r bench --compare` enforces byte-identical stdout across `spvm` and the `tree` oracle.
- **Strict container cgroups:** Docker benchmarks pin `--cpus` and `--memory == --memory-swap` (swap disabled) against a single native C `epoll` load generator (`bench_http.c`) and archive raw JSON/CSV/Markdown evidence.

## External Suite & JIT Mode Separation Standard

- **Explicit `--jit=` flags:** `spid3r run` defaults to `--jit=auto`. External harnesses and in-repo suites MUST explicitly pass `--jit=off` for `spid3r-vm` (pure Tier-0 bytecode interpreter), `--jit=auto` for adaptive Tier-1 compilation, and `--jit=eager` for eager Tier-1 compilation so Tier-0 RSS (`~11-12 MiB`) and JIT load/compile trade-offs are never conflated.
- **Tier-0 startup calibration:** When computing startup-adjusted times for `vm_off`, `vm_auto`, and `vm_eager`, always calibrate `phase0_calibration.matrix` with `--jit=off` so `LLVM-C.dll` load and JIT compile costs stay attributed to the measured workload rather than being subtracted out.
- **Exact Peak RSS capture:** [`tools/bench/rss_measure.py`](../tools/bench/rss_measure.py) records exact per-process Peak RSS alongside wall time via Windows `GetProcessMemoryInfo` (`PeakWorkingSetSize`) on the live `Popen` handle and POSIX `os.wait4` (`ru_maxrss`).
