# Phase 6 Head-to-Head Full-Stack Docker Benchmark (HTTP + Postgres 16 + JSON + Gzip)

- **Generated (UTC):** `2026-12-14T03:20:23+00:00`
- **Workload:** `GET /item?name=precision-check (HTTP -> Postgres 16 parameterized SELECT -> JSON -> gzip)`
- **Cgroup Cap (identical for every runtime):** `256m` RAM (swap disabled) / `2` vCPU
- **Protocol:** 3s warmup + 5 x 5s timed passes (`16` concurrent keep-alive connections via `spid3r-bench-loadgen:latest`)

| Runtime | Median req/s | p50 (ms) | p95 (ms) | p99 (ms) | Peak RSS (MiB) | Cold Start (ms) | MAD/Med (%) | 2-Pass Diff (%) | Errors |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | **13050.4** | 1.25 | 2.40 | 2.94 | **6.7** | 6.0 | 0.61% | 0.50% | 0 |
| **spid3r-vm** | **12306.2** | 1.21 | 2.46 | 2.79 | **8.6** | 6.0 | 0.18% | 0.39% | 0 |
| **nodejs** | **7857.3** | 2.00 | 2.73 | 3.31 | **20.1** | 9.4 | 2.24% | 5.84% | 0 |
| **php-8.3-fpm** | **6284.0** | 0.68 | 1.46 | 71.50 | **29.3** | 5.9 | 0.99% | 1.03% | 0 |
| **python-uvicorn** | **3934.7** | 4.37 | 5.33 | 6.03 | **58.6** | 6.8 | 2.85% | 9.34% | 0 |
