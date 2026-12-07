# Spid3r AOT Sustained Soak, Chaos & Bare `debian:trixie-slim` Audit — `round6_soak_chaos`

- **Timestamp (UTC):** `2026-12-06T22:23:47.760630+00:00`
- **Total Soak Requests Executed:** **10,746,553** (`0` errors)
- **RSS Trajectory (MiB):** start `4.07` → after KA `/json` `13.46` → after KA `/echo-json` `14.48` → after NO-KA `15.63` → end `18.28`
- **`gc_live_cells()` Trajectory:** start `11` → after KA `/json` `19` → after KA `/echo-json` `19` → after NO-KA `20` → end `20`

## Sustained Load Soaks

| Workload | Requests | Throughput (req/s) | p50 (ms) | p95 (ms) | p99 (ms) | Errors |
|---|---:|---:|---:|---:|---:|---:|
| KA `/json` (6s, c64) | 6,574,998 | 1,095,830.8 | 0.055 | 0.125 | 0.175 | 0 |
| KA `/echo-json` POST (4s, c64) | 3,697,160 | 924,285.6 | 0.055 | 0.145 | 0.205 | 0 |
| NO-KA `/plaintext` (3s, c64) | 474,395 | 158,125.7 | 0.325 | 0.475 | 0.705 | 0 |

## Chaos Resilience & Bare `debian:trixie-slim` Audit

- **200 Abrupt `SO_LINGER=0` RST Disconnects:** `200/200` handled cleanly (`0` crashes)
- **50 Concurrent Slowloris Partial Headers:** active `/health` `p50 = 0.329 ms`, `max = 4.798 ms`
- **420 Concurrent Idle Keep-Alive Sockets + Active `/json` Load:** `p50 = 0.332 ms`, `max = 0.474 ms`, wake probe `20/20` OK
- **Multithreaded Cyclic JSON + `/compute` Storm (8 threads × 150):** `0` errors
- **Bare `debian:trixie-slim` `ldd` Audit:** `8` system libs, `0` forbidden LLVM/Z3/Rust/Clang/stdc++ libs (`clean=True`)

