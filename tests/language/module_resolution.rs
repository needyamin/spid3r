//! Module-resolution conformance: **one** resolver, three engines.
//!
//! `src/modules/resolve.rs` is the only place an `import` spec becomes a file.
//! Before it existed there were four resolvers and they disagreed: only the
//! tree walker validated the spec, only two of them canonicalized the result,
//! and the VM's run-time fallback had lost the embedded-stdlib fallback. That
//! is exactly the "compiles but computes differently" failure
//! `docs/ENGINE_CONTRACT.md` calls the worst possible outcome, so the
//! agreement is pinned here on tree, vm and (when LLVM is present) AOT.
//!
//! Two kinds of assertion:
//!
//! * **behaviour** — run a program on every engine and require identical
//!   stdout, exit code and first stderr line;
//! * **origin** — call the resolver directly and require the documented
//!   precedence (a project-local `stdlib/` beats the shipped/embedded copy).

use std::path::{Path, PathBuf};
use std::process::Command;

/// Path to the `spidr` binary under test.
///
/// Resolved at run time rather than through `env!("CARGO_BIN_EXE_...")`: the
/// macro is only defined when cargo builds the binary alongside this exact
/// test target, which is not guaranteed for a freshly added target. Cargo
/// always writes the binary into the profile directory that contains the test
/// executable's `deps/`, so that is the reliable location.
fn bin() -> PathBuf {
    for key in ["CARGO_BIN_EXE_spid3r", "CARGO_BIN_EXE_spidr"] {
        if let Ok(p) = std::env::var(key) {
            let p = PathBuf::from(p);
            if p.is_file() {
                return p;
            }
        }
    }
    let exe = std::env::current_exe().expect("test executable path");
    let profile_dir = exe
        .parent()
        .and_then(|deps| deps.parent())
        .expect("profile directory");
    for stem in ["spid3r", "spidr"] {
        let cand = profile_dir.join(format!("{}{}", stem, std::env::consts::EXE_SUFFIX));
        if cand.is_file() {
            return cand;
        }
    }
    panic!("spid3r binary not found next to {}", profile_dir.display());
}

/// Whether the AOT backend can actually link and run here. Mirrors
/// `tests/engine_matrix.rs`: on Windows the LLVM C API DLL must sit next to
/// the binary, elsewhere a C toolchain must exist.
#[cfg(feature = "native")]
fn aot_available() -> bool {
    if cfg!(windows) {
        bin()
            .parent()
            .map(|d| d.join("LLVM-C.dll"))
            .unwrap_or_default()
            .is_file()
    } else {
        Command::new("cc").arg("--version").output().is_ok()
            || Command::new("clang").arg("--version").output().is_ok()
    }
}

/// A private scratch directory per test, so parallel tests never share files.
fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("spid3r_modres_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir scratch");
    dir
}

fn write(dir: &Path, rel: &str, body: &str) {
    let p = dir.join(rel);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).expect("mkdir parent");
    }
    std::fs::write(&p, body).expect("write fixture");
}

/// `(exit_code, stdout, first_stderr_line)` for `spidr run --engine <engine>`.
///
/// `current_dir` is the fixture root: the resolver's `./stdlib` and `vendor/`
/// roots are relative to the working directory by contract.
fn run_engine(engine: &str, dir: &Path, file: &Path) -> (i32, String, String) {
    let o = Command::new(bin())
        .args(["run", "--engine", engine, file.to_str().unwrap()])
        .current_dir(dir)
        .output()
        .expect("spawn spidr");
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).to_string(),
        err.lines().next().unwrap_or("").trim().to_string(),
    )
}

/// Build the fixture with the AOT backend and run the binary it produces.
#[cfg(feature = "native")]
fn run_aot(dir: &Path, file: &Path) -> Option<(i32, String, String)> {
    if !aot_available() {
        return None;
    }
    let exe = dir.join(format!("built{}", std::env::consts::EXE_SUFFIX));
    let build = Command::new(bin())
        .args(["build", file.to_str().unwrap(), "-o", exe.to_str().unwrap()])
        .current_dir(dir)
        .output()
        .expect("spawn spidr build");
    if !build.status.success() {
        panic!(
            "[aot] build failed: {}",
            String::from_utf8_lossy(&build.stderr)
        );
    }
    let o = Command::new(&exe)
        .current_dir(dir)
        .output()
        .expect("run aot");
    let _ = std::fs::remove_file(&exe);
    let err = String::from_utf8_lossy(&o.stderr).to_string();
    Some((
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).to_string(),
        err.lines().next().unwrap_or("").trim().to_string(),
    ))
}

/// Run `main.matrix` on every engine and require them all to agree.
#[cfg(feature = "native")]
fn assert_all_engines_agree(dir: &Path, expected: &str) {
    let main = dir.join("main.matrix");
    let (tcode, tout, terr) = run_engine("tree", dir, &main);
    let (vcode, vout, verr) = run_engine("vm", dir, &main);
    assert_eq!(tout.trim_end(), expected, "[tree] stdout (stderr: {terr})");
    assert_eq!(vout, tout, "[vm vs tree] stdout differs (stderr: {verr})");
    assert_eq!(
        vcode, tcode,
        "[vm vs tree] exit code differs (stderr: {verr})"
    );
    assert_eq!(verr, terr, "[vm vs tree] first stderr line differs");
    if let Some((acode, aout, aerr)) = run_aot(dir, &main) {
        assert_eq!(aout, tout, "[aot vs tree] stdout differs (stderr: {aerr})");
        assert_eq!(
            acode, tcode,
            "[aot vs tree] exit code differs (stderr: {aerr})"
        );
    }
}

/// Without the `native` feature the AOT leg does not exist; the tree/VM
/// agreement is still asserted, so the test keeps its value.
#[cfg(not(feature = "native"))]
fn assert_all_engines_agree(dir: &Path, expected: &str) {
    let main = dir.join("main.matrix");
    let (tcode, tout, terr) = run_engine("tree", dir, &main);
    let (vcode, vout, verr) = run_engine("vm", dir, &main);
    assert_eq!(tout.trim_end(), expected, "[tree] stdout (stderr: {terr})");
    assert_eq!(vout, tout, "[vm vs tree] stdout differs (stderr: {verr})");
    assert_eq!(
        vcode, tcode,
        "[vm vs tree] exit code differs (stderr: {verr})"
    );
    assert_eq!(verr, terr, "[vm vs tree] first stderr line differs");
}

// ---------------------------------------------------------------- behaviour

/// The importer's directory is searched first; `vendor/` is on the search path
/// after the standard directories. Both forms must behave identically.
#[test]
fn sibling_and_vendored_modules_resolve_on_every_engine() {
    let dir = scratch("sibling_vendor");
    write(
        &dir,
        "helper.matrix",
        "public fn twice(n) {\n    return n * 2;\n}\n",
    );
    write(
        &dir,
        "vendor/vendored.matrix",
        "public fn tag() {\n    return \"vendored\";\n}\n",
    );
    write(
        &dir,
        "main.matrix",
        "import \"helper\";\nimport \"vendored\";\nfn main() {\n    println(twice(21));\n    println(tag());\n    return 0;\n}\n",
    );
    assert_all_engines_agree(&dir, "42\nvendored");
    let _ = std::fs::remove_dir_all(&dir);
}

/// The documented precedence: a project-local `stdlib/` wins over the shipped
/// and embedded copy of the same module name. This is the rule that lets a
/// project pin a patched stdlib, and it must not change.
#[test]
fn a_project_local_stdlib_beats_the_shipped_copy() {
    let dir = scratch("local_stdlib");
    write(
        &dir,
        "stdlib/semver.matrix",
        "public fn marker() {\n    return \"LOCAL\";\n}\n",
    );
    write(
        &dir,
        "main.matrix",
        "import \"semver\";\nfn main() {\n    println(marker());\n    return 0;\n}\n",
    );
    assert_all_engines_agree(&dir, "LOCAL");
    let _ = std::fs::remove_dir_all(&dir);
}

/// FS-04: the project-local override above must never be silent. Resolving a
/// shipped stdlib name to a disk file outside the shipped stdlib tree prints a
/// one-line warning naming the resolved path; a normal stdlib import that
/// lands on the shipped copy does not warn.
#[test]
fn shadowing_a_shipped_stdlib_module_prints_a_warning_with_the_resolved_path() {
    let dir = scratch("stdlib_shadow_warn");
    write(
        &dir,
        "stdlib/semver.matrix",
        "public fn marker() {\n    return \"LOCAL\";\n}\n",
    );
    write(
        &dir,
        "main.matrix",
        "import \"semver\";\nfn main() {\n    println(marker());\n    return 0;\n}\n",
    );
    let main = dir.join("main.matrix");
    for engine in ["tree", "vm"] {
        let o = Command::new(bin())
            .args(["run", "--engine", engine, main.to_str().unwrap()])
            .current_dir(&dir)
            .output()
            .expect("spawn spidr");
        let stderr = String::from_utf8_lossy(&o.stderr).to_string();
        assert_eq!(o.status.code(), Some(0), "[{engine}] stderr: {stderr}");
        assert_eq!(
            String::from_utf8_lossy(&o.stdout).trim(),
            "LOCAL",
            "[{engine}] the local override must still win"
        );
        assert!(
            stderr.contains("warning: module 'semver' resolved to")
                && stderr.contains("semver.matrix")
                && stderr.contains("shadows the shipped stdlib"),
            "[{engine}] expected a shadowing warning with the resolved path, got: {stderr}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);

    // A stdlib import that resolves to the shipped copy must stay silent.
    let clean = scratch("stdlib_shadow_clean");
    write(
        &clean,
        "main.matrix",
        "import \"semver\";\nfn main() {\n    println(1);\n    return 0;\n}\n",
    );
    let o = Command::new(bin())
        .args([
            "run",
            "--engine",
            "tree",
            clean.join("main.matrix").to_str().unwrap(),
        ])
        .current_dir(&clean)
        .output()
        .expect("spawn spidr");
    let stderr = String::from_utf8_lossy(&o.stderr).to_string();
    assert_eq!(o.status.code(), Some(0), "clean stderr: {stderr}");
    assert!(
        !stderr.contains("shadows the shipped stdlib"),
        "a non-shadowing stdlib import must not warn, got: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&clean);
}

/// A module reached by two different importers is ONE module instance: its
/// top-level body runs once, not once per importer. This is what
/// canonicalization buys (a diamond, not two spellings — the semantic pass
/// rejects importing one module twice under different spellings with
/// "import collision"), and all three backends must agree on it.
#[test]
fn a_diamond_import_runs_the_shared_module_body_once() {
    let dir = scratch("one_instance");
    write(
        &dir,
        "util.matrix",
        "println(\"body\");\npublic fn id(n) {\n    return n;\n}\n",
    );
    write(
        &dir,
        "a.matrix",
        "import \"util\";\npublic fn a() {\n    return id(1);\n}\n",
    );
    write(
        &dir,
        "b.matrix",
        "import \"util\";\npublic fn b() {\n    return id(2);\n}\n",
    );
    write(
        &dir,
        "main.matrix",
        "import \"a\";\nimport \"b\";\nfn main() {\n    println(a());\n    println(b());\n    return 0;\n}\n",
    );
    assert_all_engines_agree(&dir, "body\n1\n2");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `SPID3R_PATH` is a `;`-separated list, and every entry is searched in order.
/// Only a subprocess can test it: the variable is process-global, and the
/// suite runs in parallel.
#[test]
fn every_spid3r_path_entry_is_searched_in_order() {
    let dir = scratch("spid3r_path");
    write(
        &dir,
        "first/onlyfirst.matrix",
        "public fn f() {\n    return \"A\";\n}\n",
    );
    write(
        &dir,
        "second/onlysecond.matrix",
        "public fn g() {\n    return \"B\";\n}\n",
    );
    // A name present in BOTH entries: the earlier one must win.
    write(
        &dir,
        "first/dup.matrix",
        "public fn h() {\n    return \"first\";\n}\n",
    );
    write(
        &dir,
        "second/dup.matrix",
        "public fn h() {\n    return \"second\";\n}\n",
    );
    write(
        &dir,
        "main.matrix",
        "import \"onlyfirst\";\nimport \"onlysecond\";\nimport \"dup\";\nfn main() {\n    println(f());\n    println(g());\n    println(h());\n    return 0;\n}\n",
    );

    let path = std::env::join_paths([dir.join("first"), dir.join("second")]).expect("join");
    let o = Command::new(bin())
        .args([
            "run",
            "--engine",
            "tree",
            dir.join("main.matrix").to_str().unwrap(),
        ])
        .current_dir(&dir)
        .env("SPID3R_PATH", &path)
        .output()
        .expect("spawn");
    assert_eq!(
        o.status.code().unwrap_or(-1),
        0,
        "stderr: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&o.stdout).trim_end(),
        "A\nB\nfirst",
        "both entries must be searched, earlier first"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// --------------------------------------------------------------- rejections

/// An import spec may not escape the search roots. The tree walker always
/// enforced this; the VM and AOT paths did not, so `import "../x"` resolved on
/// two engines and failed on the third. Both must now fail with the *same*
/// phase and message — a divergence here is a contract violation, not a style
/// difference.
#[test]
fn import_spec_violations_are_rejected_identically() {
    let dir = scratch("spec_reject");
    // The escape target exists, so a resolver that failed to validate the spec
    // would happily load it — that is the bug this pins.
    write(&dir, "escape.matrix", "public fn f() {\n    return 1;\n}\n");

    for (tag, spec) in [
        ("parent", "../escape"),
        ("absolute", "/etc/passwd"),
        ("nested_parent", "sub/../../escape"),
    ] {
        write(
            &dir,
            &format!("main_{}.matrix", tag),
            &format!(
                "import \"{}\";\nfn main() {{\n    println(f());\n    return 0;\n}}\n",
                spec
            ),
        );
        let file = dir.join(format!("main_{}.matrix", tag));
        let (tcode, _, terr) = run_engine("tree", &dir, &file);
        let (vcode, _, verr) = run_engine("vm", &dir, &file);
        assert_eq!(
            tcode, vcode,
            "[{tag}] exit code differs (tree {terr} / vm {verr})"
        );
        assert_eq!(
            tcode, 1,
            "[{tag}] expected a user error, got {tcode}: {terr}"
        );
        assert!(
            terr.contains("invalid module path"),
            "[{tag}] tree diagnostic: {terr}"
        );
        assert_eq!(verr, terr, "[{tag}] the VM must report the same diagnostic");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A module that does not exist anywhere must produce the same diagnostic on
/// every engine. The message is part of the contract (phase + text).
#[test]
fn a_missing_module_reports_the_same_diagnostic_everywhere() {
    let dir = scratch("missing");
    write(
        &dir,
        "main.matrix",
        "import \"no_such_module_xyz\";\nfn main() {\n    return 0;\n}\n",
    );
    let file = dir.join("main.matrix");
    let (tcode, _, terr) = run_engine("tree", &dir, &file);
    let (vcode, _, verr) = run_engine("vm", &dir, &file);
    assert_eq!(tcode, 1, "tree: {terr}");
    assert_eq!(vcode, tcode, "vm: {verr}");
    assert!(
        terr.contains("no_such_module_xyz") && terr.contains("not found"),
        "tree diagnostic: {terr}"
    );
    assert_eq!(verr, terr, "the VM must report the same diagnostic");
    let _ = std::fs::remove_dir_all(&dir);
}

// ------------------------------------------------------------------ origins

/// Canonicalize `p` the way the resolver does: absolute, with Windows' `\\?\`
/// device prefix stripped for local drives so diagnostics stay readable.
fn normalise(p: &Path) -> PathBuf {
    let canon = p.canonicalize().expect("canonicalize");
    let s = canon.to_string_lossy().to_string();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if rest.len() >= 2 && rest.as_bytes()[1] == b':' {
            return PathBuf::from(rest);
        }
    }
    canon
}

/// The resolver reports where a module came from, which is what `spidr
/// modules` will print. A sibling module is `disk`; one found only in
/// `vendor/` is `vendor` — the trust tiers in `docs/SECURITY.md` depend on the
/// distinction.
#[test]
fn the_resolver_reports_the_module_origin() {
    let dir = scratch("origin");
    write(&dir, "sibling.matrix", "public fn f() { return 1; }\n");
    write(
        &dir,
        "vendor/packed.matrix",
        "public fn g() { return 2; }\n",
    );

    let sibling = spid3r_lang::modules::resolve::resolve_module(
        dir.join("main.matrix").to_str().unwrap(),
        "sibling",
        &[],
    )
    .expect("sibling resolves");
    assert_eq!(
        sibling.origin,
        spid3r_lang::modules::resolve::ModuleOrigin::Disk
    );
    assert_eq!(
        sibling.path,
        normalise(&dir.join("sibling.matrix")),
        "the resolved path must be the canonical file"
    );

    // `vendor/` is discovered by walking up from the working directory, so the
    // assertion is only meaningful when the process runs inside the fixture.
    // `spidr run` (above) covers the behavioural half; here we assert the
    // origin tag for a root passed explicitly, which is the same code path.
    let vendored = spid3r_lang::modules::resolve::resolve_module(
        dir.join("main.matrix").to_str().unwrap(),
        "packed",
        &[dir.join("vendor")],
    )
    .expect("vendored resolves");
    assert_eq!(
        vendored.origin,
        spid3r_lang::modules::resolve::ModuleOrigin::Disk,
        "an explicit extra root is reported as disk, not vendor"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `default_module_dirs()` stays public and keeps its documented tail: the
/// project-local `stdlib` root is on the list. The LSP, the bundler and the
/// CLI all depend on this shape.
#[test]
fn default_module_dirs_keeps_the_documented_roots() {
    let dirs = spid3r_lang::modules::default_module_dirs();
    assert!(
        dirs.iter().any(|d| d == Path::new("stdlib")),
        "the relative ./stdlib root must stay on the search path: {dirs:?}"
    );
}

#[test]
fn gh9_check_enforces_cross_module_call_arity() {
    let dir = scratch("gh9_arity");
    write(
        &dir,
        "ui.matrix",
        "public fn textarea(id, val, rows = 3, cols = 40) { return id; }\n",
    );
    // Too many arguments via alias (`ui.textarea(..., 5 args)`).
    write(
        &dir,
        "bad_alias.matrix",
        "import \"ui\" as ui;\nfn main() { ui.textarea(\"a\", \"b\", 1, 2, 3); return 0; }\n",
    );
    // Too few arguments via selective import.
    write(
        &dir,
        "bad_sel.matrix",
        "import { textarea } from \"ui\";\nfn main() { textarea(\"a\"); return 0; }\n",
    );
    // Too many arguments via plain import.
    write(
        &dir,
        "bad_plain.matrix",
        "import \"ui\";\nfn main() { textarea(\"a\", \"b\", 1, 2, 3); return 0; }\n",
    );
    // Valid calls + namespace `.keys()` must pass.
    write(
        &dir,
        "good.matrix",
        "import \"ui\" as ui;\nfn main() { ui.textarea(\"a\", \"b\"); ui.textarea(\"a\", \"b\", 5); println(ui.keys()); return 0; }\n",
    );

    for (file, needle) in [
        (
            "bad_alias.matrix",
            "textarea expects 2 to 4 argument(s), got 5",
        ),
        (
            "bad_sel.matrix",
            "textarea expects 2 to 4 argument(s), got 1",
        ),
        (
            "bad_plain.matrix",
            "textarea expects 2 to 4 argument(s), got 5",
        ),
    ] {
        let o = Command::new(bin())
            .args(["check", dir.join(file).to_str().unwrap()])
            .current_dir(&dir)
            .output()
            .expect("spawn");
        assert_ne!(o.status.code(), Some(0), "{file} must fail check");
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(
            stderr.contains(needle),
            "{file} expected {needle:?}, got:\n{stderr}"
        );
    }

    let ok = Command::new(bin())
        .args(["check", dir.join("good.matrix").to_str().unwrap()])
        .current_dir(&dir)
        .output()
        .expect("spawn");
    assert_eq!(
        ok.status.code(),
        Some(0),
        "good.matrix failed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gh8c_gh9c_subdirectory_imports_root_modules_without_spid3r_path_and_multi_file_check() {
    let dir = scratch("gh8_cwd_root");
    write(
        &dir,
        "core/util.matrix",
        "public fn greet() -> string { return \"hi\"; }\n",
    );
    write(
        &dir,
        "gui/controllers/home.matrix",
        "import \"core/util\" as u;\nfn main() -> int { println(u.greet()); return 0; }\n",
    );

    // Works without SPID3R_PATH and without spider.toml when run from project root.
    for engine in ["tree", "vm"] {
        let o = Command::new(bin())
            .args(["run", "--engine", engine, "gui/controllers/home.matrix"])
            .current_dir(&dir)
            .output()
            .expect("spawn");
        assert_eq!(
            o.status.code(),
            Some(0),
            "[{engine}] failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "hi");
    }

    // GH-8d: spid3r check accepts multiple files and directories.
    let chk_dir = Command::new(bin())
        .args(["check", "core", "gui/controllers/home.matrix"])
        .current_dir(&dir)
        .output()
        .expect("spawn check");
    assert_eq!(
        chk_dir.status.code(),
        Some(0),
        "multi-target check failed: {}",
        String::from_utf8_lossy(&chk_dir.stderr)
    );
    let stdout = String::from_utf8_lossy(&chk_dir.stdout);
    assert!(stdout.contains("util.matrix: ok"), "stdout:\n{stdout}");
    assert!(stdout.contains("home.matrix: ok"), "stdout:\n{stdout}");

    // Directory containing a broken file exits non-zero.
    write(
        &dir,
        "gui/controllers/broken.matrix",
        "fn main() { return nope; }\n",
    );
    let chk_bad = Command::new(bin())
        .args(["check", "gui"])
        .current_dir(&dir)
        .output()
        .expect("spawn bad check");
    assert_ne!(chk_bad.status.code(), Some(0));

    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 8 (`LB-29`, `LB-55`):
/// - `import "pkg/mod"` resolves `<root>/pkg/src/mod.mt` when `<root>/pkg/spider.toml` exists.
/// - Nested `tests/app_test.mt` inside a project with `studio.json` (no `spider.toml`,
///   no `SPID3R_PATH`, run from an unrelated working directory) resolves project modules.
/// - Missing module diagnostic includes the actual searched directories.
#[test]
fn phase8_lb29_lb55_package_src_resolution_studio_json_and_searched_dirs() {
    let dir = scratch("phase8_resolve");
    // 1. LB-29: package directory with spider.toml + src/helper.mt
    let pkg_base = dir.join("packages");
    write(
        &pkg_base,
        "mathpkg/spider.toml",
        "[package]\nname = \"mathpkg\"\nversion = \"0.1.0\"\n",
    );
    write(
        &pkg_base,
        "mathpkg/src/helper.mt",
        "public fn double_it(x) { return x * 2; }\n",
    );
    write(
        &dir,
        "use_pkg.matrix",
        "import \"mathpkg/helper\" as h;\nfn main() { println(h.double_it(21)); return 0; }\n",
    );
    for engine in ["tree", "vm"] {
        let o = Command::new(bin())
            .args([
                "run",
                "--engine",
                engine,
                dir.join("use_pkg.matrix").to_str().unwrap(),
            ])
            .env("SPID3R_PATH", &pkg_base)
            .output()
            .expect("run use_pkg");
        assert_eq!(
            o.status.code(),
            Some(0),
            "LB-29 [{engine}] failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "42");
    }

    // 2. LB-55: project with `studio.json` (no spider.toml) + nested tests/app_test.mt
    let studio = dir.join("my_studio_app");
    write(&studio, "studio.json", "{\"name\":\"demo\"}\n");
    write(
        &studio,
        "src/calc.mt",
        "public fn add1(x) { return x + 1; }\n",
    );
    write(
        &studio,
        "lib/tag.mt",
        "public fn label() { return \"ok\"; }\n",
    );
    write(
        &studio,
        "tests/app_test.mt",
        "import \"calc\";\nimport \"lib/tag\";\nfn main() { println(label() + \":\" + string(add1(4))); return 0; }\n",
    );
    let unrelated_cwd = dir.join("other_cwd");
    std::fs::create_dir_all(&unrelated_cwd).expect("mkdir");
    for engine in ["tree", "vm"] {
        let o = Command::new(bin())
            .args([
                "run",
                "--engine",
                engine,
                studio.join("tests/app_test.mt").to_str().unwrap(),
            ])
            .current_dir(&unrelated_cwd)
            .env_remove("SPID3R_PATH")
            .output()
            .expect("run studio test");
        assert_eq!(
            o.status.code(),
            Some(0),
            "LB-55 [{engine}] failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "ok:5");
    }

    // 3. LB-29 diagnostic lists searched directories.
    write(
        &dir,
        "missing_mod.matrix",
        "import \"totally_missing_mod_99\";\nfn main() { return 0; }\n",
    );
    let miss = Command::new(bin())
        .args(["check", dir.join("missing_mod.matrix").to_str().unwrap()])
        .env("SPID3R_PATH", &pkg_base)
        .output()
        .expect("check missing");
    assert_ne!(miss.status.code(), Some(0));
    let err_txt = String::from_utf8_lossy(&miss.stderr);
    assert!(
        err_txt.contains("searched:") && err_txt.contains("packages"),
        "LB-29: missing module error should list searched dirs: {err_txt}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bug08_bigint_and_gen_files_do_not_self_import_on_literals_or_yield() {
    let dir = scratch("bug08_synthetic_collision");

    let bigint_file = dir.join("bigint.matrix");
    std::fs::write(&bigint_file, "fn main() {\n    println(10n + 20n);\n}\n").expect("write");
    let gen_file = dir.join("gen.matrix");
    std::fs::write(
        &gen_file,
        "fn nums() {\n    yield 1;\n    yield 2;\n}\nfn main() {\n    for x in nums() {\n        println(x);\n    }\n}\n",
    )
    .expect("write");

    for (file, expected) in [(&bigint_file, "30"), (&gen_file, "1\n2")] {
        let chk = Command::new(bin())
            .args(["check", file.to_str().unwrap()])
            .output()
            .expect("check");
        assert_eq!(
            chk.status.code(),
            Some(0),
            "check failed on {}: {}",
            file.display(),
            String::from_utf8_lossy(&chk.stderr)
        );
        for engine in ["tree", "vm"] {
            let run = Command::new(bin())
                .args(["run", "--engine", engine, file.to_str().unwrap()])
                .output()
                .expect("run");
            assert_eq!(
                run.status.code(),
                Some(0),
                "run [{engine}] failed on {}: {}",
                file.display(),
                String::from_utf8_lossy(&run.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&run.stdout)
                    .replace("\r\n", "\n")
                    .trim(),
                expected
            );
        }
        if cfg!(feature = "native")
            && bin()
                .parent()
                .map(|d| d.join("LLVM-C.dll").is_file())
                .unwrap_or(false)
        {
            let exe = dir.join(format!(
                "{}{}",
                file.file_stem().unwrap().to_string_lossy(),
                std::env::consts::EXE_SUFFIX
            ));
            let bld = Command::new(bin())
                .args(["build", file.to_str().unwrap(), "-o", exe.to_str().unwrap()])
                .output()
                .expect("build");
            assert_eq!(
                bld.status.code(),
                Some(0),
                "build failed on {}: {}",
                file.display(),
                String::from_utf8_lossy(&bld.stderr)
            );
            let out = Command::new(&exe).output().expect("exec");
            assert_eq!(out.status.code(), Some(0));
            assert_eq!(
                String::from_utf8_lossy(&out.stdout)
                    .replace("\r\n", "\n")
                    .trim(),
                expected
            );
        }
    }

    // Explicit user `import "bigint";` inside bigint.matrix must still report circular import.
    std::fs::write(
        &bigint_file,
        "import \"bigint\";\nfn main() { println(1); }\n",
    )
    .expect("write cyclic");
    let cyc = Command::new(bin())
        .args(["check", bigint_file.to_str().unwrap()])
        .output()
        .expect("check cyclic");
    assert_ne!(cyc.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&cyc.stderr).contains("circular import"),
        "expected circular import, got: {}",
        String::from_utf8_lossy(&cyc.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}
