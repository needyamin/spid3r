# Spid3r vs Java Docker Benchmark Report — `round3c_call_and_hdr_fast`

- **Timestamp (UTC):** `2026-12-06T21:56:34.026419+00:00`
- **Container Limits:** `--cpus=8` · `--memory=1g` · `duration=4s` · `warmup=1s`

## Footprint, Cold-Start & Image Size

| Stack | Image Size (MiB) | Post-Start Ready (ms) | Full Container Start (ms) | Idle RSS (MiB) | Peak Load RSS (MiB) | 300 Idle Probe p50 (ms) | Wake OK |
|---|---:|---:|---:|---:|---:|---:|:---:|
| **spid3r-aot** | 118.6 | 59.3 | 280.8 | 5.00 | 18.18 | 0.117 | True |
| **spid3r-vm** | 3420.7 | 1.6 | 224.8 | 10.17 | 25.41 | 0.104 | True |

## Throughput (req/s) Across All 9 Workloads

| Stack | plaintext KA c64 | plaintext KA c128 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 | NO-KA c64 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 1,162,180 | 1,255,088 | 4,190,873 | 1,097,543 | 1,035,992 | 928,632 | 8,821 | 78,800 | 154,072 |
| **spid3r-vm** | 1,000,612 | 1,059,364 | 1,667,158 | 950,909 | 880,995 | 514,871 | 3,435 | 85,127 | 159,778 |

## Tail Latency p99 (ms)

| Stack | plaintext KA c64 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 |
|---|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 0.165 | 0.505 | 0.165 | 0.175 | 0.195 | 12.500 | 5.095 |
| **spid3r-vm** | 0.185 | 1.715 | 0.215 | 0.195 | 0.355 | 27.500 | 4.645 |
