//! The `stdlib/*.matrix` sources and verified precompiled `.matrixc` bytecode
//! compiled into the binary.
//!
//! Two consumers:
//!
//! * a browser has no filesystem, so `import "json"` cannot be served from disk
//!   the way it is on desktop;
//! * a **single-file app** that ships `.matrix` source (`--embed app.matrix`)
//!   runs from a synthetic path with no `stdlib/` beside it, and the runtime
//!   `--bundle-runtime` extracts lives alone in the user cache. Without this
//!   table `import "semver"` failed with "module not found" on exactly the
//!   clean machine the single-file build exists for.
//!
//! A third case falls out of the second: the installer ships no `stdlib/`
//! either, so on an installed machine this table *is* the standard library.
//! All three backends (tree walker, VM, AOT) fall back to it, and all three
//! prefer a file when one exists, so a project-local `stdlib/` still wins.
//!
//! `build.rs` emits both per-module DEFLATE-compressed source and
//! SHA-256-verified precompiled bytecode (`SP3B`); each module payload is
//! inflated lazily on demand, so programs pay zero cost for unused stdlib
//! modules and never retain a monolithic decompressed buffer in memory.

include!(concat!(env!("OUT_DIR"), "/embedded_stdlib.rs"));

static UNPACKED_SRC: std::sync::OnceLock<Box<[std::sync::OnceLock<String>]>> =
    std::sync::OnceLock::new();

fn src_slots() -> &'static [std::sync::OnceLock<String>] {
    UNPACKED_SRC
        .get_or_init(|| {
            (0..EMBEDDED_STDLIB_INDEX.len())
                .map(|_| std::sync::OnceLock::new())
                .collect::<Vec<_>>()
                .into_boxed_slice()
        })
        .as_ref()
}

/// Source of the stdlib module called `name`, if one is embedded.
///
/// `name` is the import string, with or without the `.matrix` or `.mt` extension.
pub fn source(name: &str) -> Option<&'static str> {
    let trimmed = name.trim();
    let key = trimmed
        .strip_suffix(".matrix")
        .or_else(|| trimmed.strip_suffix(".mt"))
        .unwrap_or(trimmed);
    let (idx, &(_, start, end)) = EMBEDDED_STDLIB_INDEX
        .iter()
        .enumerate()
        .find(|(_, (module, _, _))| *module == key)?;
    let s = src_slots()[idx].get_or_init(|| {
        let bytes = crate::stdlib::compress::inflate_raw(&EMBEDDED_STDLIB_DEFLATE[start..end])
            .expect("embedded stdlib deflate payload is valid");
        String::from_utf8(bytes).expect("embedded stdlib payload is valid UTF-8")
    });
    Some(s.as_str())
}

/// Precompiled verified VM bytecode, public export list, and transitive stdlib
/// dependency keys for embedded stdlib module `name` (when fresh and SHA-256
/// matched at build time).
pub fn precompiled_module(name: &str) -> Option<(crate::value::VmFunc, Vec<String>, Vec<String>)> {
    if EMBEDDED_STDLIB_BC_INDEX.is_empty() {
        return None;
    }
    let trimmed = name.trim();
    let key = trimmed
        .strip_suffix(".matrix")
        .or_else(|| trimmed.strip_suffix(".mt"))
        .unwrap_or(trimmed);
    let &(_, start, end) = EMBEDDED_STDLIB_BC_INDEX
        .iter()
        .find(|(module, _, _)| *module == key)?;
    let comp = EMBEDDED_STDLIB_BC_DEFLATE.get(start..end)?;
    let inflated = crate::stdlib::compress::inflate_raw(comp).ok()?;
    let slice = inflated.as_slice();
    let mut pos = 0usize;
    if slice.len() < 4 {
        return None;
    }
    let pub_count = u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]) as usize;
    pos += 4;
    let mut public = Vec::with_capacity(pub_count);
    for _ in 0..pub_count {
        if pos + 2 > slice.len() {
            return None;
        }
        let plen = u16::from_le_bytes([slice[pos], slice[pos + 1]]) as usize;
        pos += 2;
        let pbytes = slice.get(pos..pos + plen)?;
        public.push(std::str::from_utf8(pbytes).ok()?.to_string());
        pos += plen;
    }
    if pos + 4 > slice.len() {
        return None;
    }
    let dep_count =
        u32::from_le_bytes([slice[pos], slice[pos + 1], slice[pos + 2], slice[pos + 3]]) as usize;
    pos += 4;
    let mut deps = Vec::with_capacity(dep_count);
    for _ in 0..dep_count {
        if pos + 2 > slice.len() {
            return None;
        }
        let dlen = u16::from_le_bytes([slice[pos], slice[pos + 1]]) as usize;
        pos += 2;
        let dbytes = slice.get(pos..pos + dlen)?;
        deps.push(std::str::from_utf8(dbytes).ok()?.to_string());
        pos += dlen;
    }
    if pos + 4 > slice.len() {
        return None;
    }
    let bc_len =
        u32::from_le_bytes([slice[pos], slice[pos + 1], slice[pos + 2], slice[pos + 3]]) as usize;
    pos += 4;
    let bc_bytes = slice.get(pos..pos + bc_len)?;
    if pos + bc_len != slice.len() {
        return None;
    }
    let func = crate::vm::bytecode::deserialize_vmfunc(bc_bytes).ok()?;
    Some((func, public, deps))
}

/// Number of embedded stdlib modules carrying verified precompiled bytecode.
pub fn precompiled_count() -> usize {
    EMBEDDED_STDLIB_BC_INDEX.len()
}

/// Every embedded module name, sorted (used by `spid3r --list-stdlib` in the
/// browser and by tests).
pub fn names() -> Vec<&'static str> {
    EMBEDDED_STDLIB_INDEX
        .iter()
        .map(|(name, _, _)| *name)
        .collect()
}

#[cfg(not(target_arch = "wasm32"))]
type PrecompiledBundleEntry = (String, [u8; 32], Vec<String>, Vec<String>, Vec<u8>);

/// Compile every embedded stdlib module into a deterministic `SP3B` bundle
/// pinned to each module's raw source SHA-256 and `FORMAT_VERSION_CHECKSUM`.
#[cfg(not(target_arch = "wasm32"))]
pub fn build_precompiled_bundle() -> Result<Vec<u8>, String> {
    let mut mod_names = names();
    mod_names.sort_unstable();
    let mut entries: Vec<PrecompiledBundleEntry> = Vec::new();

    for name in mod_names {
        let src = source(name).ok_or_else(|| format!("missing embedded source for {name}"))?;
        let hash = crate::pkg::sha256::sha256_bytes(src.as_bytes());
        let file = format!("{}{}.matrix", crate::modules::EMBEDDED_PREFIX, name);
        let file_arc: std::sync::Arc<str> = std::sync::Arc::from(file.as_str());
        let prog = crate::parser::parse_file(src, file_arc)
            .map_err(|d| format!("parse {name}: {}", d.message))?;
        // AOT-only modules with `extern fn` declarations (e.g. `yamos.matrix`)
        // cannot be compiled to bytecode VM chunks; retain their embedded source.
        if prog
            .stmts
            .iter()
            .any(|s| matches!(s, crate::ast::Stmt::Fn(f) if f.is_extern))
        {
            continue;
        }
        crate::semantic::check_file(&prog, false, &file)
            .map_err(|d| format!("check {name}: {}", d.message))?;
        let (mut func, public_set) = crate::vm::compile_program_from_source(&prog, &file, &[])
            .map_err(|d| format!("compile {name}: {}", d.message))?;
        let mut public: Vec<String> = public_set.into_iter().collect();
        public.sort();
        // Store transitive stdlib dependency keys separately instead of
        // duplicating their compiled bytecode inside every dependent module.
        let mut deps: Vec<String> = Vec::new();
        if let Some(chunk) = std::sync::Arc::get_mut(&mut func.chunk) {
            for m in chunk.modules.drain(..) {
                if !deps.contains(&m.key) {
                    deps.push(m.key);
                }
            }
        }
        deps.sort();
        let bc = crate::vm::bytecode::serialize_vmfunc(&func);
        // Verify round-trip before writing.
        let _ = crate::vm::bytecode::deserialize_vmfunc(&bc)
            .map_err(|d| format!("verify {name}: {}", d.message))?;
        entries.push((name.to_string(), hash, public, deps, bc));
    }

    let mut out = Vec::with_capacity(256 * 1024);
    out.extend_from_slice(b"SP3B");
    out.extend_from_slice(&(crate::vm::bytecode::FORMAT_VERSION_CHECKSUM as u32).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (name, hash, public, deps, bc) in entries {
        let name_b = name.as_bytes();
        out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        out.extend_from_slice(name_b);
        out.extend_from_slice(&hash);
        out.extend_from_slice(&(public.len() as u32).to_le_bytes());
        for p in &public {
            let pb = p.as_bytes();
            out.extend_from_slice(&(pb.len() as u16).to_le_bytes());
            out.extend_from_slice(pb);
        }
        out.extend_from_slice(&(deps.len() as u32).to_le_bytes());
        for d in &deps {
            let db = d.as_bytes();
            out.extend_from_slice(&(db.len() as u16).to_le_bytes());
            out.extend_from_slice(db);
        }
        out.extend_from_slice(&(bc.len() as u32).to_le_bytes());
        out.extend_from_slice(&bc);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn table_is_not_empty_and_lookup_works() {
        assert!(!super::names().is_empty());
        // Pick a module that exists in `stdlib/`; the table is generated from
        // that directory, so a rename here means the generator broke.
        let src = super::source("semver").expect("semver must be embedded");
        assert!(src.contains("public fn"));
        assert_eq!(
            super::source("semver.matrix").map(str::len),
            Some(src.len())
        );
        assert!(super::source("definitely-not-a-module").is_none());
    }

    /// Every entry must be resolvable by name and carry real source, and when
    /// running inside the source checkout it must match `stdlib/<name>.matrix`
    /// byte-for-byte after DEFLATE round-trip.
    #[test]
    fn every_entry_has_source() {
        let names = super::names();
        assert!(names.len() > 5, "only {} modules embedded", names.len());
        let has_disk_stdlib = std::path::Path::new("stdlib").is_dir();
        for name in names {
            let src = super::source(name).expect("lookup by own name");
            assert!(!src.trim().is_empty(), "{} is empty", name);
            if has_disk_stdlib {
                let disk_path = format!("stdlib/{}.matrix", name);
                if std::path::Path::new(&disk_path).is_file() {
                    let disk_src = std::fs::read_to_string(&disk_path).expect("read disk stdlib");
                    assert_eq!(src, disk_src, "embedded stdlib mismatch for {}", name);
                }
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    #[ignore]
    fn generate_precompiled_stdlib_bundle() {
        let bytes = super::build_precompiled_bundle().expect("build SP3B bundle");
        let dest = std::path::Path::new("stdlib/precompiled_stdlib.bin");
        std::fs::write(dest, &bytes).expect("write stdlib/precompiled_stdlib.bin");
        eprintln!("wrote {} ({} bytes)", dest.display(), bytes.len());
    }

    #[test]
    fn every_embedded_stdlib_has_valid_fresh_precompiled_bytecode() {
        let names = super::names();
        let bundle_exists = std::path::Path::new("stdlib/precompiled_stdlib.bin").is_file();
        if !bundle_exists {
            return;
        }
        let mut expected = 0usize;
        for name in &names {
            let src = super::source(name).expect("source exists");
            let prog = crate::parser::parse_file(src, std::sync::Arc::from(*name)).unwrap();
            let is_extern_only = prog
                .stmts
                .iter()
                .any(|s| matches!(s, crate::ast::Stmt::Fn(f) if f.is_extern));
            if is_extern_only {
                assert!(
                    super::precompiled_module(name).is_none(),
                    "AOT-only extern module {name} should not be in VM bytecode bundle"
                );
                continue;
            }
            expected += 1;
            let (func, _pub, deps) = super::precompiled_module(name)
                .unwrap_or_else(|| panic!("precompiled module missing/corrupt for {name}"));
            for dep in &deps {
                assert!(
                    dep.starts_with(crate::modules::EMBEDDED_PREFIX)
                        && !dep.contains(':')
                        && !dep.contains('\\'),
                    "precompiled module {name} has non-portable dep key: {dep}"
                );
            }
            assert!(
                !func.chunk.code.is_empty(),
                "precompiled chunk empty for {name}"
            );
        }
        assert_eq!(
            super::precompiled_count(),
            expected,
            "stale or incomplete stdlib/precompiled_stdlib.bin: got {} of {} VM-compatible modules",
            super::precompiled_count(),
            expected
        );
    }
}
