# Spid3r vs Java Docker Benchmark Report — `round3a_aot_raw_dispatch`

- **Timestamp (UTC):** `2026-12-06T21:40:29.318659+00:00`
- **Container Limits:** `--cpus=8` · `--memory=1g` · `duration=4s` · `warmup=1s`

## Footprint, Cold-Start & Image Size

| Stack | Image Size (MiB) | Post-Start Ready (ms) | Full Container Start (ms) | Idle RSS (MiB) | Peak Load RSS (MiB) | 300 Idle Probe p50 (ms) | Wake OK |
|---|---:|---:|---:|---:|---:|---:|:---:|
| **spid3r-aot** | 118.6 | 52.4 | 297.5 | 4.57 | 18.46 | 0.068 | True |

## Throughput (req/s) Across All 9 Workloads

| Stack | plaintext KA c64 | plaintext KA c128 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 | NO-KA c64 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 1,143,679 | 1,238,416 | 4,102,852 | 1,080,431 | 1,021,477 | 935,110 | 8,870 | 80,618 | 156,736 |

## Tail Latency p99 (ms)

| Stack | plaintext KA c64 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 |
|---|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 0.155 | 0.585 | 0.175 | 0.175 | 0.195 | 9.035 | 4.815 |
