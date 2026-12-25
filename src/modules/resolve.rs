//! The **one** module resolver, shared by every backend.
//!
//! Before this file existed, four resolvers had drifted apart: the tree
//! interpreter's, the bytecode compiler's, the VM's run-time fallback, and the
//! AOT flattener's (plus the semantic pass's scan). They agreed on the happy
//! path and disagreed everywhere else — only some of them validated the
//! import spec with [`check_import_path`], only some canonicalized the result,
//! and one had lost the embedded-stdlib fallback entirely. That is precisely
//! the "compiles but computes differently" class of bug
//! `docs/ENGINE_CONTRACT.md` calls the worst possible failure.
//!
//! There is now exactly one search order, one validation rule, and one error
//! message. The order is documented and must not change (a project-local
//! `stdlib/` or `vendor/` copy overrides the built-in one):
//!
//! 1. the importing file's directory
//! 2. `SPID3R_PATH`
//! 3. `./stdlib`
//! 4. the `stdlib/` shipped beside (or above) the executable
//! 5. `vendor/` from the nearest enclosing package
//! 6. the embedded stdlib table (last resort — disk always wins)
//!
//! Each candidate is tried both as given and with a `.matrix` suffix.

use std::path::PathBuf;

use crate::diagnostics::{Diagnostic, Phase};

use super::{canonical_key, check_import_path, embedded_path, virtual_path};

/// Where a resolved module came from. Reported by `spidr modules` so the
/// precedence above is inspectable instead of guessable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModuleOrigin {
    /// A `.matrix` file found beside the importer or on the search path.
    Disk,
    /// A file under a `vendor/` directory populated by `spidr install`.
    /// Checksummed against `spider.lock`; `spidr verify` re-checks it.
    Vendor,
    /// The embedded stdlib table. The path is the synthetic
    /// `<stdlib>/name.matrix` marker, not a real file — read it through
    /// [`super::read_module_source`].
    Embedded,
    /// A module contributed by a plugin. No resolver produces this yet; it is
    /// part of the enum so `spidr modules` can report plugin-provided modules
    /// without a second, parallel enum when the plugin API lands.
    Plugin,
}

impl ModuleOrigin {
    /// The stable label used by `spidr modules` and by tests.
    pub fn as_str(self) -> &'static str {
        match self {
            ModuleOrigin::Disk => "disk",
            ModuleOrigin::Vendor => "vendor",
            ModuleOrigin::Embedded => "embedded",
            ModuleOrigin::Plugin => "plugin",
        }
    }
}

/// A module resolved to something a backend can read.
#[derive(Clone, Debug)]
pub struct ResolvedModule {
    /// For [`ModuleOrigin::Embedded`] this is a marker path, not a file.
    pub path: PathBuf,
    pub origin: ModuleOrigin,
}

impl ResolvedModule {
    /// Whether [`Self::path`] is the synthetic embedded marker.
    pub fn is_embedded(&self) -> bool {
        self.origin == ModuleOrigin::Embedded
    }
}

/// FS-04: the shipped stdlib directory discovered the same way
/// [`search_roots`] finds its T0 root (walking up from the executable).
fn shipped_stdlib_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let mut cur = exe.parent();
    while let Some(dir) = cur {
        let shipped = dir.join("stdlib");
        if shipped.is_dir() {
            return Some(shipped);
        }
        cur = dir.parent();
    }
    None
}

/// FS-04: true when `candidate` is a file inside the shipped stdlib tree, so
/// resolving it is not shadowing.
pub(super) fn is_shipped_stdlib_file(candidate: &std::path::Path) -> bool {
    let Some(shipped) = shipped_stdlib_dir() else {
        return false;
    };
    let (Ok(cand), Ok(root)) = (candidate.canonicalize(), shipped.canonicalize()) else {
        return false;
    };
    cand.starts_with(root)
}

/// FS-04: a disk module may still override a shipped stdlib name (projects can
/// pin a patched copy), but a project-local `stdlib/` or `SPID3R_PATH` entry
/// must not silently replace `http`/`json`/…: print the resolved path once per
/// path so the shadowing is visible on stderr.
fn warn_stdlib_shadow(spec: &str, resolved: &std::path::Path) {
    static WARNED: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    let key = format!("{}|{}", spec, resolved.display());
    let seen = WARNED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let mut guard = seen.lock().unwrap_or_else(|e| e.into_inner());
    if guard.insert(key) {
        eprintln!(
            "warning: module '{}' resolved to {} (shadows the shipped stdlib)",
            spec,
            resolved.display()
        );
    }
}

/// The default search roots, each tagged with the trust tier it implies.
///
/// `SPID3R_PATH` entries are split on `;` (and each part is additionally split
/// with the platform path separator) because the variable has always been
/// documented that way; a `;`-separated list is the portable spelling that
/// works identically on Windows and POSIX.
pub fn search_roots() -> Vec<(PathBuf, ModuleOrigin)> {
    let mut roots: Vec<(PathBuf, ModuleOrigin)> = Vec::new();
    if let Ok(path) = std::env::var("SPID3R_PATH") {
        for part in path.split(';') {
            for d in std::env::split_paths(part.trim()) {
                let s = d.to_string_lossy();
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    roots.push((PathBuf::from(trimmed), ModuleOrigin::Disk));
                }
            }
        }
    }
    if let Some(path) = crate::config::get("modules.path") {
        if !path.trim().is_empty() {
            for part in path.split(';') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                #[cfg(not(target_arch = "wasm32"))]
                for d in std::env::split_paths(part) {
                    let s = d.to_string_lossy();
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        let p = PathBuf::from(trimmed);
                        if !roots.iter().any(|(existing, _)| existing == &p) {
                            roots.push((p, ModuleOrigin::Disk));
                        }
                    }
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let p = PathBuf::from(part);
                    if !roots.iter().any(|(existing, _)| existing == &p) {
                        roots.push((p, ModuleOrigin::Disk));
                    }
                }
            }
        }
    }
    roots.push((PathBuf::from("stdlib"), ModuleOrigin::Disk));
    // The stdlib shipped beside the executable (installer / release tarball
    // layout) or in an ancestor directory (development layout, e.g.
    // target/release/../../stdlib), so `import "http"` — and the implicit
    // "bigint" module behind `123n` — works from any working directory.
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent();
        while let Some(dir) = cur {
            let shipped = dir.join("stdlib");
            if shipped.is_dir() {
                roots.push((shipped, ModuleOrigin::Disk));
                break;
            }
            cur = dir.parent();
        }
    }
    // Project dependencies vendored by `spid3r install`. Inside a workspace
    // member the shared `vendor/` lives at the workspace root, so walk up.
    if let Some(vendor) = super::find_vendor_dir() {
        roots.push((vendor, ModuleOrigin::Vendor));
    }
    roots
}

/// Walk up from `importer`'s parent directory looking for the nearest
/// enclosing project root (`spider.toml` or `studio.json`, `LB-55`).
fn find_enclosing_package_root(importer: &std::path::Path) -> Option<PathBuf> {
    let start = importer.parent()?;
    let abs = if start.is_absolute() {
        start.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        if start.as_os_str().is_empty() {
            cwd
        } else {
            cwd.join(start)
        }
    } else {
        start.to_path_buf()
    };
    let mut cur = Some(abs.as_path());
    while let Some(dir) = cur {
        if dir.join("spider.toml").is_file() || dir.join("studio.json").is_file() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

/// True when `import` was synthesized by the parser for a language literal or
/// construct (`10n` -> `import "bigint" as __bigint`, `yield` -> `import "gen" as __gen`).
pub fn is_synthetic_stdlib_import(spec: &str, alias: Option<&str>, span_file: &str) -> bool {
    (spec == "bigint" && (alias == Some("__bigint") || span_file == "<bigint-literal>"))
        || (spec == "gen" && (alias == Some("__gen") || span_file == "<yield>"))
}

/// Resolve a synthetic internal stdlib import (`bigint`, `gen`) directly against
/// the embedded stdlib table, bypassing user workspace filenames so a user file
/// named `bigint.matrix` or `gen.matrix` cannot trigger a false self-import.
pub fn resolve_synthetic_stdlib(spec: &str) -> Result<ResolvedModule, Diagnostic> {
    check_import_path(spec)?;
    if let Some(reason) = crate::stdlib::fs_policy::module_disabled(spec) {
        return Err(Diagnostic::new(Phase::Semantic, reason));
    }
    if let Some(path) = embedded_path(spec) {
        return Ok(ResolvedModule {
            path,
            origin: ModuleOrigin::Embedded,
        });
    }
    Err(Diagnostic::new(
        Phase::Semantic,
        format!(
            "internal error: synthetic stdlib module '{}' not embedded",
            spec
        ),
    ))
}

/// Resolve an `import` statement, routing compiler-synthesized `bigint` / `gen`
/// imports directly to embedded stdlib and everything else to [`resolve_module`].
pub fn resolve_import(
    importer: &str,
    spec: &str,
    alias: Option<&str>,
    span_file: &str,
    extra_dirs: &[PathBuf],
) -> Result<ResolvedModule, Diagnostic> {
    if is_synthetic_stdlib_import(spec, alias, span_file) {
        return resolve_synthetic_stdlib(spec);
    }
    resolve_module(importer, spec, extra_dirs)
}

/// Resolve an import spec to a module.
///
/// `importer` is the *file* containing the `import` (not a directory); its
/// parent is searched first. `extra_dirs` are host-supplied roots appended
/// after the defaults — the embedding API's `add_module_dir`, and the module's
/// own directory when a module imports further modules.
///
/// The spec is validated by [`check_import_path`] **before** any filesystem
/// access, so an absolute path, a drive/UNC prefix, or a `..` component is
/// rejected with a semantic diagnostic on every engine instead of silently
/// escaping the search roots on some of them.
pub fn resolve_module(
    importer: &str,
    spec: &str,
    extra_dirs: &[PathBuf],
) -> Result<ResolvedModule, Diagnostic> {
    check_import_path(spec)?;

    // `modules.disable`: a config-disabled module fails to resolve at all,
    // on every backend that consults this one resolver (the semantic
    // checker, the tree interpreter, the bytecode compiler, the VM's
    // run-time fallback, the AOT flattener). The name is compared as
    // written by the import, with the platform's default file-name case
    // rules (case-insensitive on Windows and macOS like NTFS and the APFS
    // default, case-sensitive on Linux — see `fs_policy::module_disabled`),
    // so every engine reports the same diagnostic for the same import.
    if let Some(reason) = crate::stdlib::fs_policy::module_disabled(spec) {
        return Err(Diagnostic::new(Phase::Semantic, reason));
    }

    // Embedded stdlib modules (`<stdlib>/name.matrix`) must resolve sibling
    // stdlib imports directly against the embedded table so `SP3B` bundles and
    // wasm32/bundled runtimes never record or follow host-specific disk paths.
    if importer.starts_with(super::EMBEDDED_PREFIX) {
        if let Some(path) = embedded_path(spec) {
            return Ok(ResolvedModule {
                path,
                origin: ModuleOrigin::Embedded,
            });
        }
    }

    let pol = crate::stdlib::fs_policy::policy();
    // N-6: under `security.deny_filesystem`, refuse disk module resolution
    // before reading or parsing any file; embedded/virtual stdlib modules
    // remain available without touching the filesystem.
    if pol.deny_filesystem {
        if let Some(path) = virtual_path(spec) {
            return Ok(ResolvedModule {
                path,
                origin: ModuleOrigin::Disk,
            });
        }
        if let Some(path) = embedded_path(spec) {
            return Ok(ResolvedModule {
                path,
                origin: ModuleOrigin::Embedded,
            });
        }
        return Err(Diagnostic::new(
            Phase::Semantic,
            format!(
                "import '{}' denied: filesystem access is disabled by policy",
                spec
            ),
        ));
    }
    let restricted_fs = crate::stdlib::sandbox_armed() || pol.deny_filesystem;
    let basedir_on = crate::stdlib::fs_policy::basedir_active(&pol);

    let mut roots: Vec<(PathBuf, ModuleOrigin)> = Vec::with_capacity(extra_dirs.len() + 8);
    let base = PathBuf::from(importer);
    if let Some(dir) = base.parent() {
        roots.push((dir.to_path_buf(), ModuleOrigin::Disk));
    }
    roots.extend(search_roots());
    roots.extend(extra_dirs.iter().cloned().map(|d| (d, ModuleOrigin::Disk)));
    // Enclosing project root (nearest ancestor containing `spider.toml` or
    // `studio.json`), plus its `src/` subdirectory when present (`LB-55`), so
    // files in `tests/` or nested subdirectories resolve project modules
    // without requiring `SPID3R_PATH=.`.
    if let Some(pkg_root) = find_enclosing_package_root(&base) {
        let pkg_src = pkg_root.join("src");
        if !roots.iter().any(|(existing, _)| existing == &pkg_root) {
            roots.push((pkg_root, ModuleOrigin::Disk));
        }
        if pkg_src.is_dir() && !roots.iter().any(|(existing, _)| existing == &pkg_src) {
            roots.push((pkg_src, ModuleOrigin::Disk));
        }
    }
    // Current working directory fallback so subdirectory modules (e.g.
    // `gui/controllers/*`) can import root-relative modules (`core/*`) without
    // requiring `SPID3R_PATH=.` even when no `spider.toml` is present.
    // Audit A-2: under `--sandbox` or `security.deny_filesystem`, do not widen
    // import resolution with the arbitrary process CWD.
    if !restricted_fs {
        if let Ok(cwd) = std::env::current_dir() {
            if !roots.iter().any(|(existing, _)| existing == &cwd) {
                roots.push((cwd, ModuleOrigin::Disk));
            }
        }
    }

    let allow_bare = !restricted_fs || spec.ends_with(".matrix") || spec.ends_with(".mt");
    for (dir, origin) in &roots {
        // As written first, then with `.matrix`, then `.mt`: `import "util"`,
        // `import "util.matrix"`, and `import "util.mt"` all work, and an
        // extensionless file named `util` wins over suffixed files beside it.
        // Under `--sandbox` / `deny_filesystem`, bare non-`.matrix`/`.mt` files
        // are skipped so `import "secret.txt"` cannot probe arbitrary disk files.
        let mut candidates = Vec::with_capacity(6);
        if allow_bare {
            candidates.push(dir.join(spec));
        }
        candidates.push(dir.join(format!("{}.matrix", spec)));
        candidates.push(dir.join(format!("{}.mt", spec)));

        // LB-29: package-style imports (`import "pkg/module"`) resolve against
        // `<dir>/<pkg>/src/<module>.{matrix,mt}` when `<dir>/<pkg>/spider.toml`
        // exists.
        if let Some((pkg, rest)) = spec.split_once('/') {
            if !pkg.is_empty() && pkg != "." && !rest.is_empty() {
                let pkg_dir = dir.join(pkg);
                if pkg_dir.join("spider.toml").is_file() {
                    let pkg_src = pkg_dir.join("src");
                    if allow_bare {
                        candidates.push(pkg_src.join(rest));
                    }
                    candidates.push(pkg_src.join(format!("{}.matrix", rest)));
                    candidates.push(pkg_src.join(format!("{}.mt", rest)));
                }
            }
        }

        for candidate in candidates {
            if candidate.is_file() {
                if basedir_on
                    && crate::stdlib::fs_policy::check_path(&candidate.to_string_lossy()).is_err()
                {
                    continue;
                }
                // Canonicalize so the module cache, cycle detection and the
                // VM's embedded table key on the real file rather than the
                // import spelling: `import "lib/util"` and
                // `import "./lib/util"` must be ONE module instance.
                let canonical = canonical_key(&candidate);
                // FS-04: a stdlib-named import that lands on a disk file
                // outside the shipped stdlib tree is an override (allowed,
                // pinned precedence) but must not be silent.
                if embedded_path(spec).is_some() && !is_shipped_stdlib_file(&candidate) {
                    warn_stdlib_shadow(spec, &canonical);
                }
                return Ok(ResolvedModule {
                    path: canonical,
                    origin: *origin,
                });
            }
        }
    }
    if let Some(path) = virtual_path(spec) {
        return Ok(ResolvedModule {
            path,
            origin: ModuleOrigin::Disk,
        });
    }
    if let Some(path) = embedded_path(spec) {
        return Ok(ResolvedModule {
            path,
            origin: ModuleOrigin::Embedded,
        });
    }
    // LB-29: report the actual searched directories so import failures are
    // directly diagnosable without guessing what SPID3R_PATH or roots were used.
    let searched: Vec<String> = roots
        .iter()
        .map(|(d, _)| {
            if d.as_os_str().is_empty() {
                ".".to_string()
            } else {
                d.display().to_string()
            }
        })
        .collect();
    let mut diag = Diagnostic::new(
        Phase::Semantic,
        format!(
            "module '{}' not found (searched: [{}]; also checked embedded stdlib and SPID3R_PATH)",
            spec,
            searched.join(", ")
        ),
    );
    let clean_spec = spec
        .trim()
        .strip_suffix(".matrix")
        .or_else(|| spec.trim().strip_suffix(".mt"))
        .unwrap_or(spec.trim());
    let stdlib_names = crate::stdlib_embed::names();
    if let Some(suggestion) = crate::diagnostics::suggest_best(clean_spec, stdlib_names) {
        diag = diag.with_help(format!("did you mean stdlib module '{}'?", suggestion));
    }
    Err(diag)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_absolute_and_parent_specs_before_touching_the_disk() {
        for spec in ["/etc/passwd", "C:/Windows/win.ini", "../escape", "a/../b"] {
            let e = resolve_module("main.matrix", spec, &[]).unwrap_err();
            assert_eq!(e.phase, Phase::Semantic, "spec {spec}");
            assert!(
                e.message.contains("invalid module path"),
                "spec {spec}: {}",
                e.message
            );
        }
    }

    #[test]
    fn rejects_specs_that_look_like_the_embedded_marker() {
        // `<stdlib>/name.matrix` is the synthetic path the embedded table is
        // keyed on. A spec must never be able to spell it, or a file read
        // could be confused with a compiled-in module.
        for spec in ["<stdlib>/semver", "<stdlib>/semver.matrix"] {
            let e = resolve_module("main.matrix", spec, &[]).unwrap_err();
            assert_eq!(e.phase, Phase::Semantic, "spec {spec}");
            assert!(
                e.message.contains("invalid module path"),
                "spec {spec}: {}",
                e.message
            );
        }
    }

    #[test]
    fn the_embedded_table_covers_the_shipped_stdlib() {
        // The fallback is real: `semver` is in the compiled-in table, so an
        // install with no `stdlib/` on disk can still resolve it. Whether
        // resolution actually lands on the table depends on the environment
        // (a shipped or project-local `stdlib/` is found first), which is the
        // precedence the next test pins.
        assert!(
            super::embedded_path("semver").is_some(),
            "semver must be in the embedded stdlib table"
        );
        let r = resolve_module("main.matrix", "semver", &[]).expect("semver resolves");
        assert!(
            matches!(r.origin, ModuleOrigin::Disk | ModuleOrigin::Embedded),
            "unexpected origin {:?}",
            r.origin
        );
    }

    #[test]
    fn the_importers_directory_wins_over_every_search_root() {
        // The first root is the importing file's own directory. A copy there
        // must shadow the same name on `extra_dirs` — and, on any normal
        // checkout, the shipped `stdlib/` behind it. The end-to-end version of
        // this rule (a project-local `stdlib/` beating the shipped copy) is in
        // `tests/module_resolution.rs`, where the working directory is the
        // fixture and the assertion does not depend on where `cargo test` runs.
        let dir = std::env::temp_dir().join(format!("spid3r_resolve_prec_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("stdlib")).expect("mkdir");
        let beside = dir.join("shadowed.matrix");
        std::fs::write(&beside, "public fn marker() { return 1; }\n").expect("write beside");
        std::fs::write(
            dir.join("stdlib").join("shadowed.matrix"),
            "public fn marker() { return 2; }\n",
        )
        .expect("write shadowed");

        let r = resolve_module(
            dir.join("main.matrix").to_str().unwrap(),
            "shadowed",
            &[dir.join("stdlib")],
        )
        .expect("resolve");
        assert_eq!(r.origin, ModuleOrigin::Disk);
        assert_eq!(
            r.path,
            canonical_key(&beside),
            "the importer's directory must be searched first"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_extensionless_file_wins_over_the_matrix_suffix() {
        // Each root is tried as written before the `.matrix` form, so a file
        // literally named `util` shadows `util.matrix` beside it. The order is
        // documented; this pins it so a future "tidy-up" cannot swap it.
        let dir = std::env::temp_dir().join(format!("spid3r_resolve_ext_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let bare = dir.join("util");
        let suffixed = dir.join("util.matrix");
        std::fs::write(&bare, "public fn f() { return 1; }\n").expect("write bare");
        std::fs::write(&suffixed, "public fn f() { return 2; }\n").expect("write suffixed");

        let r = resolve_module(
            dir.join("main.matrix").to_str().unwrap(),
            "util",
            std::slice::from_ref(&dir),
        )
        .expect("resolve");
        assert_eq!(r.path, canonical_key(&bare), "the bare file must win");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn origin_labels_are_stable() {
        // `spidr modules` prints these; they are part of the CLI contract.
        assert_eq!(ModuleOrigin::Disk.as_str(), "disk");
        assert_eq!(ModuleOrigin::Vendor.as_str(), "vendor");
        assert_eq!(ModuleOrigin::Embedded.as_str(), "embedded");
        assert_eq!(ModuleOrigin::Plugin.as_str(), "plugin");
    }

    #[test]
    fn missing_module_reports_the_search_contract() {
        let e = resolve_module("main.matrix", "definitely-not-a-module", &[]).unwrap_err();
        assert_eq!(e.phase, Phase::Semantic);
        assert!(e.message.contains("not found"), "{}", e.message);
    }

    #[test]
    fn synthetic_bigint_and_gen_ignore_same_named_user_files() {
        let dir = std::env::temp_dir().join(format!("spid3r_synth_imp_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let u_bigint = dir.join("bigint.matrix");
        let u_gen = dir.join("gen.matrix");
        std::fs::write(&u_bigint, "fn main() { println(10n + 20n); }\n").expect("write");
        std::fs::write(&u_gen, "fn g() { yield 1; }\nfn main() {}\n").expect("write");

        let r1 = resolve_import(
            u_bigint.to_str().unwrap(),
            "bigint",
            Some("__bigint"),
            "<bigint-literal>",
            &[],
        )
        .expect("synthetic bigint");
        assert_eq!(r1.origin, ModuleOrigin::Embedded);
        assert_eq!(r1.path, PathBuf::from("<stdlib>/bigint.matrix"));

        let r2 = resolve_import(
            u_gen.to_str().unwrap(),
            "gen",
            Some("__gen"),
            "<yield>",
            &[],
        )
        .expect("synthetic gen");
        assert_eq!(r2.origin, ModuleOrigin::Embedded);
        assert_eq!(r2.path, PathBuf::from("<stdlib>/gen.matrix"));

        let explicit = resolve_import(
            u_bigint.to_str().unwrap(),
            "bigint",
            None,
            u_bigint.to_str().unwrap(),
            &[],
        )
        .expect("explicit bigint");
        assert_eq!(explicit.origin, ModuleOrigin::Disk);
        assert_eq!(explicit.path, canonical_key(&u_bigint));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
