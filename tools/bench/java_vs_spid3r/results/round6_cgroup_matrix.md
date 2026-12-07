# Spid3r vs Java Microservice Cgroup Matrix — `round6_cgroup_matrix`

- **Timestamp (UTC):** `2026-12-06T22:21:31.974960+00:00`
- **Swap Disabled:** `--memory-swap == --memory` (strict production OOM enforcement)

## Tier `64m_2cpu` (`--cpus=2`, `--memory=64m`, swap disabled)

| Stack | Status | Ready (ms) | Idle RSS (MiB) | Peak RSS (MiB) | Plaintext KA c64 (req/s) | p99 (ms) | JSON KA c64 (req/s) | p99 (ms) |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | `OK` | 6855.0 | 1.37 | 4.27 | 446,386 | 0.315 | 382,134 | 0.375 |
| **spid3r-vm** | `OK` | 6635.9 | 5.98 | 6.79 | 382,438 | 0.355 | 340,679 | 0.385 |
| **activej** | `OOMKilled_under_load (exit 137)` | 6718.0 | 40.22 | 56.68 | 471,374 | 0.535 | — | — |
| **netty** | `OOMKilled_under_load (exit 137)` | 6633.9 | 42.63 | 42.63 | — | — | — | — |
| **undertow** | `OOMKilled_under_load (exit 137)` | 6675.2 | 50.30 | 50.30 | — | — | — | — |
| **vertx** | `OOMKilled_under_load (exit 137)` | 6686.4 | 49.03 | 49.03 | — | — | — | — |
| **springboot** | `OOMKilled (exit 137)` | 6487.4 | 0.00 | 0.00 | — | — | — | — |

## Tier `256m_4cpu` (`--cpus=4`, `--memory=256m`, swap disabled)

| Stack | Status | Ready (ms) | Idle RSS (MiB) | Peak RSS (MiB) | Plaintext KA c64 (req/s) | p99 (ms) | JSON KA c64 (req/s) | p99 (ms) |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | `OK` | 6740.2 | 1.55 | 6.64 | 867,299 | 0.175 | 746,094 | 0.235 |
| **spid3r-vm** | `OK` | 6586.2 | 6.52 | 7.63 | 676,385 | 0.225 | 626,539 | 0.235 |
| **activej** | `OK` | 6705.3 | 44.12 | 85.66 | 958,208 | 0.175 | 866,294 | 0.195 |
| **netty** | `OK` | 6660.0 | 46.95 | 118.10 | 909,671 | 0.185 | 838,148 | 0.245 |
| **undertow** | `OK` | 6917.2 | 54.33 | 95.30 | 896,466 | 0.175 | 805,556 | 0.235 |
| **vertx** | `OK` | 6670.7 | 53.88 | 126.60 | 902,060 | 0.165 | 828,812 | 0.195 |
| **springboot** | `OK` | 6438.2 | 112.40 | 245.50 | — | — | — | — |

