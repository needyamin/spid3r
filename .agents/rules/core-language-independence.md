---
description: Permanent owner rule — keep Spid3r a clean, independent general-purpose programming language; strict 3-repo boundary between Spid3r, YamOS, and YSBASE.
---

# Spid3r Core Language Independence & 3-Repo Boundary (Permanent Rule)

**Spid3r** (`C:\Users\needyamin\OneDrive\Desktop\spid3r`) is an independent, general-purpose programming language (Python / Java / Go / PHP model). Do **not** couple Spid3r core to sibling projects (`YamOS` or `YSBASE`).

## 1. What Stays / Belongs in Spid3r Core vs What Does NOT

| Category | Stays / ALLOWED in Spid3r Core | FORBIDDEN in Spid3r Core (Lives Elsewhere) |
| :--- | :--- | :--- |
| **Language & Toolchain** | Lexer, parser, AST, checker, generics, lowering, bytecode VM, Tier-1 JITs (ORC v2 LLJIT & zero-dep `jit-x86`), LLVM AOT, `wasm32`, selfhost compiler (`selfhost/`), CLI/LSP/REPL/pkg manager. | OS kernels, bootloaders, container engines, remote admin daemons, embedded WASM plugin hosts (`wasmi`). |
| **Cross-Target Compiler** | `--target x86_64-unknown-yamos`, `--profile=kernel`, `SEC-B` Ed25519 runtime manifest verification, `spid3r_cli_main`, line-1 `#!`, `selfhost/vm_main.matrix`. | Adding new YamOS-only `yam_pal_*` C bindings, syscall shims, or OS-specific stdlib modules. |
| **General Stdlib (incl. Phases 0–4)** | Binary I/O (`Bytes`, `IoBuf`, `ArenaSlice`, `crc32c`), POSIX file I/O (`file_pread`/`pwrite`/`fdatasync`/`truncate`, `dir_fsync`), networking/TLS (`tls_accept_upgrade`, `tcp_read_into`/`write_from`, `poller_*`), concurrency (`spawn`, channels, mutex, `rwlock`, atomics), OS-vetted crypto (`aead_aes256_gcm_*`, `constant_time_eq`, SHA/HMAC/HKDF), serialization, SQLite/PostgreSQL/MySQL drivers. | Heavy domain libraries (ML, DataFrames, Redis/NoSQL, SSH, ORMs, game/AI/blockchain SDKs) and unvetted hand-rolled symmetric crypto. |
| **Database (`YSBASE`)** | Zero database engine code in Spid3r core. Only general-purpose stdlib primitives and standard client drivers. | B-trees, WAL, MVCC, buffer/page pools, SQL query planners/executors, Redis/RESP or `pgwire` server engines — 100% belong in `C:\Users\needyamin\OneDrive\Desktop\YSBASE`. |
| **YamOS PAL (`yamos.matrix`)** | Migrated out of `spid3r` core in v1.7.5 — now lives exclusively in `YamOS/stdlib/yamos.matrix`. Spid3r core ships `30` 100%-portable, precompiled embedded stdlib modules. | **FREEZE:** Do **not** re-add `yamos.matrix`, new YamOS-only `yam_pal_*` declarations, or OS-specific builtins to `spid3r/stdlib/` or `spid3r/src/stdlib/`. Put them in `YamOS` or an external `spider.toml` package. |

## 2. Mandatory Decision Rules

1. **Before adding anything to `spid3r`, apply the litmus test:** *"Would Python, Java, Go, or PHP put this in the core language/stdlib for all platforms?"* If **no**, do **not** add it to `spid3r`.
2. **Existing YamOS contracts remain protected:** Never break or delete existing `AGENTS.md §0.4` / `.agents/rules/yamos-protected-surface.md` symbols unless the owner explicitly approves a decoupling step (`yamos.matrix` migrated in v1.7.5).
3. **Never add `YSBASE` hacks to `spid3r`:** If `YSBASE` needs a custom protocol or storage optimization, implement it in `YSBASE` (or ask the owner if a genuinely general-purpose language feature is missing).
4. **When unsure, stop and ask the owner** before editing `spid3r` core.
