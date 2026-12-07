# Phase 5 Strict Cgroup & Live-Restart Stress Report

- **Generated (UTC):** `2026-12-07T19:19:17+00:00`
- **Summary:** **4 / 4** passed, **0** failed

| Check | Memory Cap | vCPUs | Swap Off | Status | Exit | OOMKilled | Wall (ms) | Peak RSS (KB) |
|---|---|---:|---|---|---:|---|---:|---:|
| `aot_soak_full_stack_64m` | `64m` | `2` | `True` | **PASS** | 0 | `False` | 1229.9 | 15536 |
| `aot_chaos_security_64m` | `64m` | `2` | `True` | **PASS** | 0 | `False` | 3691.7 | 25816 |
| `vm_soak_full_stack_128m` | `128m` | `4` | `True` | **PASS** | 0 | `False` | 1218.9 | 83684 |
| `postgres_live_restart_recovery` | `unbounded` | `default` | `False` | **PASS** | 0 | `False` | 4879.6 | - |
