# Phase 6 Head-to-Head Full-Stack Docker Benchmark (HTTP + Postgres 16 + JSON + Gzip)

- **Generated (UTC):** `2026-12-07T19:42:22+00:00`
- **Workload:** `GET /item?name=precision-check (HTTP -> Postgres 16 parameterized SELECT -> JSON -> gzip)`
- **Cgroup Cap (identical for every runtime):** `256m` RAM (swap disabled) / `2` vCPU
- **Protocol:** 3s warmup + 5 x 5s timed passes (`16` concurrent keep-alive connections via `spid3r-bench-loadgen:latest`)

| Runtime | Median req/s | p50 (ms) | p95 (ms) | p99 (ms) | Peak RSS (MiB) | Cold Start (ms) | MAD/Med (%) | 2-Pass Diff (%) | Errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | **12508.4** | 1.17 | 2.37 | 3.02 | **8.2** | 6.2 | 1.51% | 0.85% | 0 |
| **spid3r-vm** | **12163.5** | 1.41 | 2.79 | 3.50 | **10.7** | 5.8 | 0.51% | 1.04% | 0 |
| **nodejs** | **7768.1** | 2.02 | 2.79 | 3.40 | **20.9** | 8.7 | 1.00% | 0.25% | 0 |
| **php-8.3-fpm** | **6616.1** | 0.66 | 1.72 | 70.50 | **29.2** | 6.2 | 1.06% | 0.64% | 0 |
| **python-uvicorn** | **3980.3** | 4.08 | 4.99 | 5.76 | **58.8** | 7.1 | 0.22% | 0.09% | 0 |
