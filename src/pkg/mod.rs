//! `spkg` / `spid3r` project, manifest, lockfile, tar, crypto, and
//! host-portable registry package subsystem.
//!
//! Organized into clean single-responsibility submodules:
//! - [`sha256`], [`sha512`], [`ed25519`], [`hash`]: zero-dependency crypto + symlink-safe streaming tree hashes
//! - [`semver`], [`manifest`], [`lockfile`]: SemVer constraints, `spider.toml` v1/v2, escaped `spider.lock`
//! - [`tar`], [`git`], [`vendor`]: bounded ustar archives, hardened Git transport, atomic vendoring
//! - [`registry`], [`resolver`], [`ops`]: host-portable mirrors/migrations, 2-phase graph solver, CLI ops

use std::path::Path;

// `sha256.rs` stays at this exact path because `build.rs` #[path]-includes it.
#[path = "sha256.rs"]
pub mod sha256;
pub use sha256::{hex_decode, hex_encode, sha256_bytes, sha256_hex, Sha256Hasher};

mod sha512;
pub use sha512::{sha384_bytes, sha384_hex, sha512_bytes, sha512_hex};

pub mod audit;
pub mod ed25519;
pub use ed25519::{keypair_from_seed, sign as ed25519_sign, verify as ed25519_verify};

pub mod ffi_link;
pub mod git;
pub mod hash;
pub mod lockfile;
pub mod manifest;
pub mod ops;
pub mod registry;
pub mod resolver;
pub mod semver;
pub mod tar;
pub mod tool;
pub mod vendor;

pub use git::validate_git_url;
pub use hash::{content_hash, manifest_and_tree_digest, tree_hash};
pub use manifest::{
    parse_manifest, toml_escape_string, valid_pkg_name, DepSource, Dependency, FfiConfig, Manifest,
    PackageInfo,
};
pub use resolver::{
    install, install_opts, install_with, latest_registry_version, latest_registry_version_opts,
    InstallOptions, InstallReport,
};
pub use semver::{Constraint, Version};
pub use tar::{pack, pack_entries, pack_for_target, pack_workspace, read_tar, unpack, write_tar};

/// Supported project scaffold templates for `spid3r init --template <name>`.
pub const INIT_TEMPLATES: &[&str] = &["cli", "http-api", "gui-app", "lib"];

/// Create `spider.toml`, `src/main.matrix`, `.gitignore`, and
/// `.vscode/extensions.json` (recommending `ANSNEWTECH.spid3r-formatter`) in
/// `dir` (never overwriting existing files). Uses the default `"cli"` template.
pub fn init(dir: &Path, name: &str) -> Result<Vec<String>, String> {
    init_with_template(dir, name, "cli")
}

/// Scaffold a project in `dir` from one of [`INIT_TEMPLATES`] (`cli`,
/// `http-api`, `gui-app`, `lib`). Never overwrites existing files.
pub fn init_with_template(dir: &Path, name: &str, template: &str) -> Result<Vec<String>, String> {
    if !INIT_TEMPLATES.contains(&template) {
        return Err(format!(
            "unknown template '{}' (expected one of: {})",
            template,
            INIT_TEMPLATES.join(", ")
        ));
    }
    let mut created = Vec::new();
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {}", dir.display(), e))?;

    let mut write_if_missing = |rel: &str, content: &str| -> Result<(), String> {
        let target = dir.join(rel);
        if target.exists() {
            return Ok(());
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {}", parent.display(), e))?;
        }
        std::fs::write(&target, content)
            .map_err(|e| format!("cannot write {}: {}", target.display(), e))?;
        created.push(rel.to_string());
        Ok(())
    };

    let escaped_name = toml_escape_string(name);
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "app" } else { slug };

    match template {
        "cli" => {
            let manifest = format!(
                "[package]\nname = \"{}\"\nversion = \"0.1.0\"\nentry = \"src/main.matrix\"\n\n[dependencies]\n",
                escaped_name
            );
            write_if_missing("spider.toml", &manifest)?;
            write_if_missing(
                "src/main.matrix",
                "// CLI entry point\nfn main() -> int {\n    let argv = args();\n    if len(argv) > 0 {\n        println(\"hello, \" + argv[0]);\n    } else {\n        println(\"hello from Spid3r\");\n    }\n    return 0;\n}\n",
            )?;
        }
        "http-api" => {
            let manifest = format!(
                "[package]\nname = \"{}\"\nversion = \"0.1.0\"\nentry = \"src/main.matrix\"\n\n[dependencies]\n",
                escaped_name
            );
            write_if_missing("spider.toml", &manifest)?;
            let api_src = format!(
                "import \"http\";\n\nfn main() -> int {{\n    let app = new HttpServer();\n    app.get(\"/health\", fn(_req) {{\n        return http_json_ok(map(\"status\", \"ok\", \"service\", \"{}\"));\n    }});\n    app.get(\"/hello/:name\", fn(req) {{\n        let who = req[\"params\"][\"name\"];\n        return http_json_ok(map(\"message\", \"Hello, \" + who + \"!\"));\n    }});\n    println(\"listening on http://127.0.0.1:8080\");\n    app.listen(\"127.0.0.1:8080\");\n    return 0;\n}}\n",
                escaped_name
            );
            write_if_missing("src/main.matrix", &api_src)?;
            write_if_missing(
                "tests/api.matrix",
                "import \"http\";\n\nfn main() -> int {\n    let ok_res = http_json_ok(map(\"status\", \"ok\"));\n    assert_eq(ok_res[\"status\"], 200);\n    let err_res = http_json_error(404, \"not found\");\n    assert_eq(err_res[\"status\"], 404);\n    return 0;\n}\n",
            )?;
        }
        "gui-app" => {
            let manifest = format!(
                "[package]\nname = \"{}\"\nversion = \"0.1.0\"\nentry = \"src/main.matrix\"\n\n[app]\nproduct_name = \"{}\"\nidentifier = \"com.example.{}\"\nhtml = \"ui/index.html\"\nwidth = 960\nheight = 640\ntheme = \"dark\"\n\n[dependencies]\n",
                escaped_name, escaped_name, slug
            );
            write_if_missing("spider.toml", &manifest)?;
            let gui_src = format!(
                "fn main() -> int {{\n    gui_title(\"{}\");\n    gui_ipc_handle(\"ping\", fn(payload) {{\n        return map(\"ok\", true, \"echo\", payload);\n    }});\n    println(\"GUI app ready — run with `spid3r run src/main.matrix` or bundle with `spid3r build --app`\");\n    return 0;\n}}\n",
                escaped_name
            );
            write_if_missing("src/main.matrix", &gui_src)?;
            let html = format!(
                "<!doctype html>\n<html lang=\"en\">\n<head>\n  <meta charset=\"utf-8\">\n  <title>{}</title>\n  <style>\n    body {{ font-family: system-ui, sans-serif; background: #0d1117; color: #e6edf3; padding: 2rem; }}\n    button {{ background: #238636; color: #fff; border: 0; border-radius: 6px; padding: 8px 16px; cursor: pointer; }}\n  </style>\n</head>\n<body>\n  <h1>{}</h1>\n  <button id=\"ping\">Ping Spid3r</button>\n  <pre id=\"out\"></pre>\n  <script>\n    document.getElementById('ping').onclick = async () => {{\n      const res = await window.spid3r.invoke('ping', {{ ts: Date.now() }});\n      document.getElementById('out').textContent = JSON.stringify(res, null, 2);\n    }};\n  </script>\n</body>\n</html>\n",
                escaped_name, escaped_name
            );
            write_if_missing("ui/index.html", &html)?;
        }
        "lib" => {
            let manifest = format!(
                "[package]\nname = \"{}\"\nversion = \"0.1.0\"\nentry = \"src/lib.matrix\"\n\n[dependencies]\n",
                escaped_name
            );
            write_if_missing("spider.toml", &manifest)?;
            write_if_missing(
                "src/lib.matrix",
                "/// Return a friendly greeting.\npublic fn greet(name: string) -> string {\n    return \"hello, \" + name + \"!\";\n}\n",
            )?;
            write_if_missing(
                "tests/lib_test.matrix",
                "import \"lib\";\n\nfn main() -> int {\n    assert_eq(greet(\"Spid3r\"), \"hello, Spid3r!\");\n    return 0;\n}\n",
            )?;
        }
        _ => unreachable!(),
    }

    let gitignore = dir.join(".gitignore");
    let wanted = "vendor/\ntarget/\n.spid3r/\ndist/\n";
    if !gitignore.exists() {
        std::fs::write(&gitignore, wanted)
            .map_err(|e| format!("cannot write {}: {}", gitignore.display(), e))?;
        created.push(".gitignore".to_string());
    } else {
        let text = std::fs::read_to_string(&gitignore)
            .map_err(|e| format!("cannot read {}: {}", gitignore.display(), e))?;
        let missing: Vec<&str> = wanted
            .lines()
            .filter(|l| !text.lines().any(|x| x.trim() == *l))
            .collect();
        if !missing.is_empty() {
            let mut text = text;
            if !text.ends_with('\n') && !text.is_empty() {
                text.push('\n');
            }
            for l in missing {
                text.push_str(l);
                text.push('\n');
            }
            std::fs::write(&gitignore, text)
                .map_err(|e| format!("cannot write {}: {}", gitignore.display(), e))?;
        }
    }
    let vscode_dir = dir.join(".vscode");
    let vscode_ext = vscode_dir.join("extensions.json");
    if !vscode_ext.exists() {
        std::fs::create_dir_all(&vscode_dir)
            .map_err(|e| format!("cannot create {}: {}", vscode_dir.display(), e))?;
        std::fs::write(
            &vscode_ext,
            "{\n  \"recommendations\": [\n    \"ANSNEWTECH.spid3r-formatter\"\n  ]\n}\n",
        )
        .map_err(|e| format!("cannot write {}: {}", vscode_ext.display(), e))?;
        created.push(".vscode/extensions.json".to_string());
    }
    Ok(created)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn sha256_bytes_matches_the_hex_form() {
        let digest = sha256_bytes(b"abc");
        assert_eq!(digest.len(), 32);
        assert_eq!(
            hex_encode(&digest),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_encode(&sha256_bytes(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let exactly_63 = [b'a'; 63];
        let exactly_64 = [b'a'; 64];
        assert_eq!(
            hex_encode(&sha256_bytes(&exactly_63)),
            "7d3e74a05d7db15bce4ad9ec0658ea98e3f06eeecf16b4c6fff2da457ddc2f34"
        );
        assert_eq!(
            hex_encode(&sha256_bytes(&exactly_64)),
            "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"
        );
    }

    #[test]
    fn hex_encode_is_lowercase_and_fixed_width() {
        assert_eq!(hex_encode(&[0x00, 0x0f, 0xff]), "000fff");
        assert_eq!(hex_encode(&[]), "");
    }

    #[test]
    fn parses_a_manifest() {
        let m = parse_manifest(
            "[package]\nname = \"app\"\nversion = \"1.2.3\"\nentry = \"src/main.matrix\"\n\n[dependencies]\nmathlib = { path = \"../mathlib\" }\nutil = \"../util\"  # trailing comment\n",
        )
        .expect("parse");
        assert_eq!(m.name(), "app");
        assert_eq!(m.version(), "1.2.3");
        assert_eq!(m.entry(), "src/main.matrix");
        assert_eq!(
            m.deps,
            vec![
                Dependency {
                    name: "mathlib".to_string(),
                    source: DepSource::Path("../mathlib".to_string()),
                    version: None,
                },
                Dependency {
                    name: "util".to_string(),
                    source: DepSource::Path("../util".to_string()),
                    version: None,
                },
            ]
        );
    }

    #[test]
    fn rejects_bad_manifests() {
        assert!(parse_manifest("[package]\nname = \"x\"\n").is_ok());
        assert!(
            parse_manifest("[package]\nversion = \"1\"\n").is_err(),
            "name required"
        );
        assert!(parse_manifest("[dependencies]\nlib = 1\n").is_err());
        assert!(parse_manifest("[other]\nname = \"x\"\n").is_err());
    }

    #[test]
    fn comment_hash_inside_a_string_is_not_a_comment() {
        let m = parse_manifest("[package]\nname = \"a#b\"\n").expect("parse");
        assert_eq!(m.name(), "a#b");
    }

    #[test]
    fn version_only_dependency_is_a_registry_dep() {
        let m = parse_manifest(
            "[package]\nname = \"app\"\n\n[dependencies]\nmathlib = { version = \"^1.2\" }\n\
             internal = { version = \"1.0\", registry = \"internal\" }\n",
        )
        .expect("parse");
        assert_eq!(
            m.deps[0].source,
            DepSource::Registry {
                version: "^1.2".to_string(),
                registry: None
            }
        );
        assert_eq!(
            m.deps[1].source,
            DepSource::Registry {
                version: "1.0".to_string(),
                registry: Some("internal".to_string())
            }
        );
    }

    #[test]
    fn dependency_table_needs_a_source() {
        assert!(parse_manifest("[package]\nname = \"x\"\n\n[dependencies]\nlib = { }\n").is_err());
    }
}
