---
description: Strict protection ledger for YamOS-critical Spid3r compiler, VM/JIT, SEC-B, and selfhost files and symbols. Never remove or break during Spid3r language work.
---

# YamOS Protected Surface in Spid3r (STRICT — NEVER REMOVE OR BREAK)

These files, symbols, Cargo features, and behaviors were introduced for the sibling **YamOS** operating system (`C:\Users\needyamin\OneDrive\Desktop\YamOS`, commit `3819ef846a9c25281c10495080299e8dd5774b8f` and YamOS Phase 2/3 integration). They are legitimate compiler-target, PAL, runtime-integrity, and zero-dep `jit-x86` capabilities under `AGENTS.md §0.4`.

**Never delete, revert, rename, strip, or break any item in this ledger while refactoring or optimizing Spid3r (general language work or refactoring).**

## 1. Protected Files, Features & Symbols

| File / Feature | Protected Symbols & Contract | Origin |
| --- | --- | --- |
| `Cargo.toml` | `jit-x86 = []` zero-dependency feature (must compile under `--no-default-features --features jit-x86` and `--no-default-features`) | YamOS P3 |
| `YamOS/stdlib/yamos.matrix` *(migrated)* | Migrated out of `spid3r` core in v1.7.5 (now lives exclusively in `YamOS/stdlib/yamos.matrix` and resolves automatically via `./stdlib/yamos.matrix`). Original contract: `yamos_*`, `os_info_*`, `sched_*`, `YamGraph` channels, `yam_pal_keyring_verify`, `yam_pal_jit_cap`, `yamos_madvise`, `yamos_cgroup_*`, `yamos_mem_pressure_*`, `yamos_psi_*`, `yamos_gc_handle_pressure` | `3819ef84` + P3 + P5 + `v1.7.5` |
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
| `YamOS/stdlib/yamos.matrix` *(migrated)* | Phase 7, 8, 9 & YSBASE P5 `yamos_yamring_*` (incl. `submit_{pread,pwrite,fsync}`), `yamos_sendfile`, `yamos_yfw_*`, `yamos_net_tcp_stat`, `yamos_cap_*`, `yamos_getuid`/`yamos_setuid`, `yamos_audit_*`, `yamos_unix_time`, `yamos_exec_as`, `yamos_crypto_*`/`yamos_crypto_random_bin`/`yamos_x25519_*`/`yamos_chacha*`/`yamos_aes256_*`/`yamos_aes256_gcm_{seal,open}_bin`/`yamos_hmac_sha1`, `yamos_pread_bin`/`yamos_pwrite_bin`/`yamos_ftruncate`/`yamos_fdatasync`, `yamos_sqlite_*`, `yamos_tcp_*`/`yamos_fd_*`/`yamos_epoll_*`, `yamos_socketpair`/`yamos_send_fd`/`yamos_recv_fd*`, `yamos_shm_*` (incl. `{read,write}_bin`), `yamos_tls_*` (incl. `{read,write}_bin`, `srv_set_client_ca`, `srv_init_mtls`, `peer_cert_sha256`, `peer_subject`), `yamos_tpm_{pcr_read,pcr_read_hex,seal,unseal}`, `yamos_acme_*`, `yamos_gzip_hex` PAL C-ABI bindings | YamOS P7/P8/P9 + YSBASE P5 + `v1.7.5` |
| `src/stdlib/net.rs` | Phase 7/YSBASE P5 `yamring_rt` (`SYS_YAMRING_SETUP=132`, `SYS_YAMRING_ENTER=133`, `SYS_SENDFILE=135`, `OP_READ=4`, `OP_WRITE=5`, `OP_FSYNC=10`, `SQE_OFFSET=1<<2`), `yamring_{open,submit_poll,submit_send_iobuf,submit_recv_iobuf,submit_pread_iobuf,submit_pwrite_iobuf,submit_fsync,enter,drain_cqe,close}` natives & `n_tcp_send_file` zero-copy hook | YamOS P7 + YSBASE P5 |
| `src/semantic/mod.rs`, `src/stdlib/mod.rs`, `src/embed.rs`, `src/stdlib/fs_policy.rs`, `selfhost/semantic.matrix` | Phase 7/YSBASE P5 `yamring_*` stdlib builtin registrations & capability allowlist | YamOS P7 + YSBASE P5 |
| `tests/native/freestanding_cross.rs` | `yamos_p2_kernel_profile_and_target_tests` + sysroot cross tests | `3819ef84` |
| `tools/ci/check_unsafe_safety.py` | Includes `src/lib.rs` and `src/vm/jit_x86_64.rs` in `ALLOWED_UNSAFE_FILES` (16 allowlisted files total) | Sync Gate |

## 2. Mandatory Verification Before Completing Edits to Protected Files

1. `python tools/ci/check_unsafe_safety.py` (`PASS`, zero violations)
2. `cargo check --no-default-features --all-targets`
3. `cargo test --no-default-features --features jit-x86 --lib vm::jit_x86_64`
4. `cargo test --features native --test freestanding_cross`
5. `cargo test --features native --test ffi`

If any YamOS-required contract above appears to conflict with a Spid3r language change (e.g., `Tier-1 ORC LLJIT 2.0` vs `jit-x86`, or AOT linker refactoring in `link.rs`/`ir.rs`), keep both working cleanly side by side (e.g. via `#[cfg(...)]` or shared traits) rather than removing YamOS paths, or confirm with the owner first.

## 3. YamOS Phase 5 (YamTunnel) Compiler Contracts — NEVER REMOVE OR BREAK

Recorded 2026-12-25 when YamOS 1.1 Phase 5 (`yamtunnel.matrix`, `docker_mockd.c`, PAL `yam_pal_p11.c`) landed. No Spid3r source file was modified in this sync; this section pins the Spid3r-side contracts the Phase 5 gate (`make verify-tunnel`, 51/51 PASS) depends on.

| Contract | Protected Behavior | Origin |
| --- | --- | --- |
| `src/lower/mod.rs` — `Lower::expr` / `Expr::Call` / `Lower::seq` | **NEVER spill an `extern fn` callee into a temporary when lowering call arguments** (e.g. an `if`/`??`/`match`/named argument). Builtin constructors are already exempt; `extern fn` names must be exempt too, otherwise AOT turns the callee into `null` and the program dies with `error[runtime]: null is not callable` (tracked as `bug.html` BUG-001). YamOS `yamtunnel.matrix` currently hoists ternary arguments as a workaround. | YamOS P5 |
| `extern fn` C-ABI marshalling (AOT) | Must keep supporting the Phase 5 PAL signatures used by `src/os/apps/yamtunnel.matrix`: `yam_pal_wg_config`, `yam_pal_wg_add_peer`, `yam_pal_wg_del_peer`, `yam_pal_wg_disable`, `yam_pal_wg_handshake`, `yam_pal_wg_peer_status`, `yam_pal_wg_pubkey_hex`, `yam_pal_wg_stats_json`, `yam_pal_wg_selftest`, `yam_pal_wg_loopback_test`, `yam_pal_docker_policy_check`, `yam_pal_docker_policy_reason`, `yam_pal_docker_socket_valid`, `yam_pal_pve_policy_check`, `yam_pal_pve_policy_reason`, `yam_pal_pve_endpoint_valid`, `yam_pal_p11_sha256_hex`, `yam_pal_yfw_add_rule_full`, `yam_pal_yfw_del_rule`, `yam_pal_yfw_test_packet`, `yam_pal_tunnel_unix_request`, `yam_pal_tunnel_pinned_https`, `yam_pal_p10_chmod`, `yam_pal_p10_file_mode`, `yam_pal_p10_unlink` (int/string/bool/uint32 scalars, `const char *` returns). | YamOS P5 |
| `YamOS/stdlib/yamos.matrix` runtime APIs *(migrated)* | `yamos_audit_log`, `yamos_audit_flush`, `yamos_unix_time`, `yamos_crypto_random_hex`, `yamos_aes256_gcm_enc`, `yamos_aes256_gcm_dec`, `yamos_hmac_sha1`, `yamos_sleep_ms`, `yamos_fd_write_str`, `yamos_fd_read_str`, `yamos_fd_close`, `yamos_tcp_connect`, `yamos_tcp_listen`, `yamos_tcp_accept`, `yamos_tls_srv_init`, `yamos_tls_accept`, `yamos_tls_handshake_step`, `yamos_tls_version`, `yamos_tls_read_str`, `yamos_tls_write_str`, `yamos_tls_close`, `yamos_tls_cli_connect`, `json_parse`, `json_stringify`, `write_file`, `read_file`, `dir_create`, `args` — plus `hex_encode`/`hex_decode`/`chr`/`ord` builtins. | YamOS P5 |
| `x86_64-unknown-yamos` TLS app link | `spid3r build <app>.matrix --target x86_64-unknown-yamos --sysroot build/sysroot --release -o <app>.elf` must keep linking the 5 MB Ring-3 ELF with `libspid3r_lang.a` + `libyam_pal.a` + `crt0.o` (no extra flags). | YamOS P5 |

Open compiler item: `bug.html` BUG-001 (extern callee spill). Fixing it must keep the existing constructor exemption and add a regression test; no YamOS workaround removal is required for the gate to stay green.

> **Rule (no extra HTML trackers):** Keep all YamOS compatibility contracts in this file and `AGENTS.md §0.4` only — do **not** create `master_plan.html` or extra root HTML tracker files.
