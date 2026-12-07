# Spid3r vs Java Docker Benchmark Report — `round3d_cacheline_isolation`

- **Timestamp (UTC):** `2026-12-06T22:01:23.081922+00:00`
- **Container Limits:** `--cpus=8` · `--memory=1g` · `duration=4s` · `warmup=1s`

## Footprint, Cold-Start & Image Size

| Stack | Image Size (MiB) | Post-Start Ready (ms) | Full Container Start (ms) | Idle RSS (MiB) | Peak Load RSS (MiB) | 300 Idle Probe p50 (ms) | Wake OK |
|---|---:|---:|---:|---:|---:|---:|:---:|
| **spid3r-aot** | 118.6 | 42.4 | 261.9 | 4.86 | 18.45 | 0.14 | True |
| **spid3r-vm** | 3420.7 | 1.5 | 218.9 | 10.59 | 25.57 | 0.079 | True |

## Throughput (req/s) Across All 9 Workloads

| Stack | plaintext KA c64 | plaintext KA c128 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 | NO-KA c64 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 1,204,273 | 1,263,400 | 4,133,042 | 1,111,950 | 1,018,254 | 939,323 | 8,912 | 78,995 | 158,302 |
| **spid3r-vm** | 1,014,178 | 1,082,734 | 1,759,637 | 981,249 | 861,234 | 605,511 | 3,440 | 85,352 | 154,031 |

## Tail Latency p99 (ms)

| Stack | plaintext KA c64 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 |
|---|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 0.145 | 0.515 | 0.165 | 0.175 | 0.195 | 9.605 | 5.025 |
| **spid3r-vm** | 0.185 | 1.875 | 0.185 | 0.225 | 0.295 | 28.500 | 4.875 |
