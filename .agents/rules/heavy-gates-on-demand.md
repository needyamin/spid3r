---
description: Permanent owner rule — NEVER auto-execute heavy repo-wide CI gates or --release binary rebuilds; run them ONLY when explicitly requested, otherwise emit a clear note/alert.
---

# Heavy Gates & Release Rebuilds — Strictly On-Demand (Permanent Owner Rule)

## 1. Never Auto-Execute (Owner Opt-In Only)

Do **NOT** run any of the following automatically — neither mid-session nor at the end of a coding session. Run them **ONLY** when the owner explicitly asks:

- **Heavy repo-wide CI gates:** `tools/ci/gate.sh`, `tools/ci/difftest.sh`, full workspace/suite `cargo test`, Stage 1/2 `tools/selfhost/*_parity.sh`.
- **Release rebuilds:** `cargo build --release` / rebuilding `target/release/*`.
- **Git mutations:** `git commit`, `git push`, `git tag`, history rewrites.

## 2. Allowed Automatically (Fast Targeted Verification Only)

During normal coding and verification, run only fast, targeted checks relevant to the edited surface:

- `cargo fmt --check`
- Targeted `cargo test --features native --lib <filter>` / `--test <relevant>`
- Debug `cargo check` / `cargo build`
- `python tools/ci/check_unsafe_safety.py`
- `node tools/docs/verify_doc_claims.js` and `node tools/docs/verify_dev_snippets.js`
- Targeted `tree`/`vm`/`native` repros
- Targeted YamOS checks in `AGENTS.md §0.4 #7` when YamOS-protected files are edited

## 3. Required End-of-Task Note / Alert

Whenever a task finishes without running heavy gates or rebuilding `target/release`, always display a concise note/alert stating:

- Which heavy repo-wide CI gates were deferred / not run
- Whether `target/release` binaries were not rebuilt since the latest edits (out of date relative to debug builds)
- That nothing was committed or pushed

Wait for the owner to ask before running any of them. Never claim an unrun gate passed.
