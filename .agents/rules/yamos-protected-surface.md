---
description: Strict protection ledger for YamOS-critical Spid3r compiler, VM/JIT, SEC-B, and selfhost files and symbols. Never remove or break during Spid3r language work.
---

# YamOS Protected Surface in Spid3r (STRICT — NEVER REMOVE OR BREAK)

These files, symbols, Cargo features, and behaviors were introduced for the sibling **YamOS** operating system (`C:\Users\needyamin\OneDrive\Desktop\YamOS`, commit `3819ef846a9c25281c10495080299e8dd5774b8f` and YamOS Phase 2/3 integration). They are legitimate compiler-target, PAL, runtime-integrity, and zero-dep `jit-x86` capabilities under `AGENTS.md §0.4`.

**Never delete, revert, rename, strip, or break any item in this ledger while refactoring or optimizing Spid3r (`master_plan.html` Phases 0–6 or general language work).**

## 1. Protected Files, Features & Symbols

| File / Feature | Protected Symbols & Contract | Origin |
| --- | --- | --- |
| `Cargo.toml` | `jit-x86 = []` zero-dependency feature (must compile under `--no-default-features --features jit-x86` and `--no-default-features`) | YamOS P3 |
| `stdlib/yamos.matrix` | YamOS stdlib bindings (`import "yamos";`): `yamos_*`, `os_info_*`, `sched_*`, `YamGraph` channels, `yam_pal_keyring_verify`, `yam_pal_jit_cap`, `yamos_madvise`, `yamos_cgroup_*`, `yamos_mem_pressure_*`, `yamos_psi_*`, `yamos_gc_handle_pressure` | `3819ef84` + P3 + P5 |
| `src/native/rt.rs` | 2 MiB regional `SuperSlab` arena + `madvise(MADV_FREE/MADV_DONTNEED)`, `spid3r_on_memory_pressure`, `spid3r_set_os_pressure_hook`, `spid3r_gc_safepoint` pressure polling | YamOS P5 |
| `src/value/gc.rs` & `src/value/mod.rs` & `src/stdlib/{mod,net}.rs` | YamGC 3.0 512B `CARD_TABLE` (`card_write_barrier`), `satb_pre_write_barrier`, split micro-STW/concurrent/incremental `collect_full()`, off-heap Zero-GC `Value::IoBuf`/`Value::ArenaSlice`, `iobuf`, `arena_slice`, `gc_stats` | YamOS P5 |
| `src/native/ir.rs` | `--profile=kernel` zero-GC IR validation & lowering (`EmitProfile::Kernel`, POD structs, `mmio_*`, `port_*`, `rdmsr`/`wrmsr`, `cpu_pause`, `memory_barrier`) | `3819ef84` |
| `src/native/llvm.rs` | `x86_64-unknown-yamos` target triple + `EmitProfile::Kernel` (`RelocMode::Static`, `CodeModel::Kernel`, `-mmx,-sse,-sse2,-avx,-avx2,+soft-float`), plus `#[cfg(feature = "jit-x86")]` compatibility with `src/vm/jit.rs` | `3819ef84` + P3 |
| `src/native/link.rs` | `x86_64-unknown-yamos` `link_yamos`, `find_yamos_linker`, `verify_yamos_runtime_manifest` (`SPID3R_RUNTIME_REQUIRE_PIN=1` default for YamOS, exit `4` on tamper) | `3819ef84` + P3 |
| `selfhost/link.matrix` | YamOS cross-link target + `SEC-B` manifest enforcement | `3819ef84` + P3 |
| `src/semantic/mod.rs` | `validate_kernel_ast` (rejects `TAG_HEAP` / GC constructs under `--profile=kernel`) | `3819ef84` |
| `src/cli.rs` | `--profile <standard\|kernel>`, `--target x86_64-unknown-yamos`, `verify-runtime`, `trusted_runtime_pubkeys`, `verify_sec_b_manifest_info` | `3819ef84` + P3 |
| `src/lib.rs` | `YAMOS_RUNTIME_TRUST_PK_HEX`, `spid3r_set_keyring_verify_hook`, `verify_ed25519_with_os_hook`, `spid3r_cli_main` (C-ABI multicall entrypoint) | YamOS P3 |
| `src/stdlib/mod.rs` | `n_ed25519_verify` routing via `crate::verify_ed25519_with_os_hook` | YamOS P3 |
| `src/diagnostics/mod.rs` | `Phase::Corrupt` (`"corrupt"`, `"E1800"`, exit code `4`) | YamOS P3 |
| `src/lexer/mod.rs` | Line-1 `#!` shebang skipping when `interp_depth == 0` | YamOS P3 |
| `src/vm/jit_x86_64.rs` | Zero-dep strict `W^X` native x86-64 Tier-1 JIT + OSR backend (`RW -> RX` only, never `RWX`, `sysv64` ABI) | YamOS P3 |
| `src/vm/jit.rs` & `src/vm/mod.rs` | Public Tier-1 JIT interface (`JIT_STATUS_*`, `JIT_TAG_*`, `JitExecResult`, `compile_chunk`, `compile_osr_loop`, `enqueue_bg_chunk`, `enqueue_bg_osr`) & `#[cfg(feature = "jit-x86")]` dispatch + `--sandbox` fallback | YamOS P3 |
| `selfhost/vm_main.matrix` | Pure-Spid3r bytecode self-host compiler entry for YamOS Stage-3 offline determinism (`spid3r-self.matrixc`) | YamOS P3 |
| `stdlib/yamos.matrix` | Phase 7, 8 & 9 `yamos_yamring_*`, `yamos_sendfile`, `yamos_yfw_*`, `yamos_net_tcp_stat`, `yamos_cap_*`, `yamos_getuid`/`yamos_setuid`, `yamos_audit_*`, `yamos_unix_time`, `yamos_exec_as`, `yamos_crypto_*`/`yamos_x25519_*`/`yamos_chacha*`/`yamos_aes256_*`/`yamos_hmac_sha1`, `yamos_sqlite_*`, `yamos_tcp_*`/`yamos_fd_*`/`yamos_epoll_*`, `yamos_socketpair`/`yamos_send_fd`/`yamos_recv_fd*`, `yamos_shm_*`, `yamos_tls_*`, `yamos_acme_*`, `yamos_gzip_hex` PAL C-ABI bindings | YamOS P7/P8/P9 |
| `src/stdlib/net.rs` | Phase 7 `yamring_rt` (`SYS_YAMRING_SETUP=132`, `SYS_YAMRING_ENTER=133`, `SYS_SENDFILE=135`), `yamring_{open,submit_poll,submit_send_iobuf,submit_recv_iobuf,enter,drain_cqe,close}` natives & `n_tcp_send_file` zero-copy hook | YamOS P7 |
| `src/semantic/mod.rs`, `src/stdlib/mod.rs`, `src/embed.rs`, `selfhost/semantic.matrix` | Phase 7 `yamring_*` stdlib builtin registrations & capability allowlist | YamOS P7 |
| `tests/native/freestanding_cross.rs` | `yamos_p2_kernel_profile_and_target_tests` + sysroot cross tests | `3819ef84` |
| `tools/ci/check_unsafe_safety.py` | Includes `src/lib.rs` and `src/vm/jit_x86_64.rs` in `ALLOWED_UNSAFE_FILES` (16 allowlisted files total) | Sync Gate |

## 2. Mandatory Verification Before Completing Edits to Protected Files

1. `python tools/ci/check_unsafe_safety.py` (`PASS`, zero violations)
2. `cargo check --no-default-features --all-targets`
3. `cargo test --no-default-features --features jit-x86 --lib vm::jit_x86_64`
4. `cargo test --features native --test freestanding_cross`
5. `cargo test --features native --test ffi`

If any YamOS-required contract above appears to conflict with a Spid3r language change (e.g., `Tier-1 ORC LLJIT 2.0` vs `jit-x86`, or AOT linker refactoring in `link.rs`/`ir.rs`), keep both working cleanly side by side (e.g. via `#[cfg(...)]` or shared traits) rather than removing YamOS paths, or confirm with the owner first.
