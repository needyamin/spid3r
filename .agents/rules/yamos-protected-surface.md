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
| `stdlib/yamos.matrix` | YamOS stdlib bindings (`import "yamos";`): `yamos_*`, `os_info_*`, `sched_*`, `YamGraph` channels, `yam_pal_keyring_verify`, `yam_pal_jit_cap` | `3819ef84` + P3 |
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
| `tests/native/freestanding_cross.rs` | `yamos_p2_kernel_profile_and_target_tests` + sysroot cross tests | `3819ef84` |
| `tools/ci/check_unsafe_safety.py` | Includes `src/lib.rs` and `src/vm/jit_x86_64.rs` in `ALLOWED_UNSAFE_FILES` (16 allowlisted files total) | Sync Gate |

## 2. Mandatory Verification Before Completing Edits to Protected Files

1. `python tools/ci/check_unsafe_safety.py` (`PASS`, zero violations)
2. `cargo check --no-default-features --all-targets`
3. `cargo test --no-default-features --features jit-x86 --lib vm::jit_x86_64`
4. `cargo test --features native --test freestanding_cross`
5. `cargo test --features native --test ffi`

If any YamOS-required contract above appears to conflict with a Spid3r language change (e.g., `Tier-1 ORC LLJIT 2.0` vs `jit-x86`, or AOT linker refactoring in `link.rs`/`ir.rs`), keep both working cleanly side by side (e.g. via `#[cfg(...)]` or shared traits) rather than removing YamOS paths, or confirm with the owner first.
