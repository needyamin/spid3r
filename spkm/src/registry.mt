// registry.mt — the spkg thin-index wire protocol client.
//
// Protocol (all paths relative to the registry base, default
// https://spid3r-spkg.github.io/packages):
//   catalog.txt                          TSV catalog (name latest versions desc cats targets license)
//   <name>/index.txt                     newline-separated versions
//   <name>/<version>/spider.toml         package manifest
//   <name>/<version>/release.toml        release metadata (tarball_url, sha…)
//   <name>/<version>/sha256.txt          tree hash of src/
//   <name>/<version>/package.tar         the package archive
//   *.sig                                Ed25519 hex signatures (64-byte)
//   registry.toml (one level up)         descriptor incl. public_key

import "util" as util;
import "semver" as semver;
import "net" as net;
import "cache" as cache;

public const DEFAULT_REGISTRY: string = "https://spid3r-spkg.github.io/packages";

/// Build the client config: map(base, trust_pk, offline, registry_toml_url).
public fn open(opts: map) {
    let base = util.o_str(opts, "registry", "");
    if len(base) == 0 {
        let env_reg = env("SPKM_REGISTRY");
        if env_reg.is_some() {
            base = util.clean_str(env_reg.unwrap());
        }
    }
    if len(base) == 0 {
        base = DEFAULT_REGISTRY;
    }
    base = string(base).trim();
    while base.ends_with("/") {
        base = base.slice(0, len(base) - 1);
    }

    let offline = util.o_bool(opts, "offline", false);
    let env_off = env("SPKM_OFFLINE");
    if env_off.is_some() {
        let v = util.clean_str(env_off.unwrap());
        if v == "1" or v.lower() == "true" {
            offline = true;
        }
    }

    let trust_pinned = false;
    let pin = env("SPKM_TRUST_PK");
    if pin.is_some() {
        let p = util.clean_str(pin.unwrap()).lower();
        if len(p) == 64 {
            trust_pinned = true;
        }
    }

    return ok(map(
        "base", base,
        "origin", net.origin_of(base),
        "offline", offline,
        "trust_pk", trust_pk(base, offline),
        "trust_pinned", trust_pinned,
        "verbose", util.o_bool(opts, "verbose", false)
    ));
}

/// The Ed25519 public key to verify registry signatures against:
/// SPKM_TRUST_PK (pinned, wins) > registry.toml public_key.
public fn trust_pk(base: string, offline: bool) -> string {
    let pin = env("SPKM_TRUST_PK");
    if pin.is_some() {
        let p = util.clean_str(pin.unwrap()).lower();
        if len(p) == 64 {
            return p;  // Ed25519 public key: 32 bytes = 64 hex chars
        }
    }
    // registry.toml lives at <base>/registry.toml
    let res = cache.fetch_text_fresh(base, "registry.toml", offline);
    if res.is_err() {
        return "";
    }
    let text = string(res.unwrap()["text"]);
    let pk = extract_toml_string(text, "public_key");
    if len(pk) == 64 {
        return pk.lower();
    }
    return "";
}

fn registry_rel(desc_url: string, base: string) -> string {
    // registry.toml is served under <root>/packages/registry.toml while the
    // cache keys are relative to <base>; derive the relative path.
    if desc_url.starts_with(base + "/") {
        return desc_url.slice(len(base) + 1, len(desc_url));
    }
    return "registry.toml";
}

/// Minimal TOML string field extractor (avoids a parser dependency here).
fn extract_toml_string(text: string, key: string) -> string {
    let lines = string(text).split("\n");
    let i = 0;
    while i < len(lines) {
        let line = string(lines[i]).trim();
        if line.starts_with(string(key) + " ") or line.starts_with(string(key) + "=") {
            let eq = line.index_of("=");
            if eq > 0 {
                let v = line.slice(eq + 1, len(line)).trim();
                if len(v) >= 2 and v.starts_with("\"") and v.ends_with("\"") {
                    return v.slice(1, len(v) - 1);
                }
                return v;
            }
        }
        i += 1;
    }
    return "";
}

// ---------------------------------------------------------------------------
// protocol operations
// ---------------------------------------------------------------------------

/// Read registry.toml descriptor (name, api_version, url, public_key).
public fn info(client: map) {
    let base = string(client["base"]);
    let offline = bool(client["offline"]);
    let res = cache.fetch_text_fresh(base, "registry.toml", offline);
    if res.is_err() {
        return ok(map(
            "name", "Spid3r Package Registry",
            "api_version", "1",
            "url", base,
            "public_key", string(client["trust_pk"])
        ));
    }
    let text = string(res.unwrap()["text"]);
    let name = extract_toml_string(text, "name");
    if len(name) == 0 {
        name = "Spid3r Package Registry";
    }
    return ok(map(
        "name", name,
        "api_version", extract_toml_string(text, "api_version"),
        "url", base,
        "public_key", extract_toml_string(text, "public_key").lower()
    ));
}

/// Fetch <name>/README.md from the registry (empty string if unavailable).
public fn readme(client: map, name: string) -> string {
    let res = cache.fetch_text_fresh(string(client["base"]), name + "/README.md", bool(client["offline"]));
    if res.is_err() {
        return "";
    }
    return string(res.unwrap()["text"]);
}

/// Fetch <name>/owners.toml from the registry (repository + raw text).
public fn owners(client: map, name: string) -> map {
    let res = cache.fetch_text_fresh(string(client["base"]), name + "/owners.toml", bool(client["offline"]));
    if res.is_err() {
        return map("repository", "", "found", false);
    }
    let text = string(res.unwrap()["text"]);
    return map(
        "repository", extract_toml_string(text, "repository"),
        "found", true
    );
}

/// Full catalog as a list of maps: name, latest, versions, description,
/// categories, targets, license.
public fn catalog(client: map) {
    let res = cache.fetch_text_fresh(string(client["base"]), "catalog.txt", bool(client["offline"]));
    if res.is_err() {
        return res;
    }
    let text = string(res.unwrap()["text"]);
    let out = list();
    let lines = text.replace("\r\n", "\n").split("\n");
    let i = 0;
    while i < len(lines) {
        let line = string(lines[i]).trim();
        if len(line) == 0 or line.starts_with("#") {
            i += 1;
            continue;
        }
        let cols = line.split("\t");
        if len(cols) < 7 {
            i += 1;
            continue;
        }
        let versions = list();
        let vs = string(cols[2]).split(",");
        let j = 0;
        while j < len(vs) {
            let v = util.clean_str(vs[j]);
            if len(v) > 0 {
                versions.push(v);
            }
            j += 1;
        }
        let categories = list();
        let cs = string(cols[4]).split(",");
        j = 0;
        while j < len(cs) {
            let c = util.clean_str(cs[j]);
            if len(c) > 0 {
                categories.push(c);
            }
            j += 1;
        }
        let targets = list();
        let ts = string(cols[5]).split(",");
        j = 0;
        while j < len(ts) {
            let t = util.clean_str(ts[j]);
            if len(t) > 0 {
                targets.push(t);
            }
            j += 1;
        }
        out.push(map(
            "name", util.clean_str(cols[0]),
            "latest", util.clean_str(cols[1]),
            "versions", versions,
            "description", util.clean_str(cols[3]),
            "categories", categories,
            "targets", targets,
            "license", util.clean_str(cols[6])
        ));
        i += 1;
    }
    out = util.sort_maps_by(out, "name");
    return ok(out);
}

/// Available versions of a package (sorted ascending).
public fn versions(client: map, name: string) {
    let res = cache.fetch_text_fresh(string(client["base"]), name + "/index.txt", bool(client["offline"]));
    if res.is_err() {
        return res;
    }
    let text = string(res.unwrap()["text"]);
    let out = list();
    let lines = text.replace("\r\n", "\n").split("\n");
    let i = 0;
    while i < len(lines) {
        let v = util.clean_str(lines[i]);
        if len(v) > 0 {
            out.push(v);
        }
        i += 1;
    }
    return ok(out);
}

/// Highest version satisfying req; err when none.
public fn pick_version(client: map, name: string, req: string) {
    let vs_res = versions(client, name);
    if vs_res.is_err() {
        return err("package '" + name + "' not found in registry (" + string(vs_res.unwrap_err()) + ")");
    }
    let vs = vs_res.unwrap();
    let best = "";
    let i = 0;
    while i < len(vs) {
        let v = string(vs[i]);
        if semver.satisfies(v, req) {
            if len(best) == 0 or semver.cmp_versions(v, best) > 0 {
                best = v;
            }
        }
        i += 1;
    }
    if len(best) == 0 {
        let all = "";
        i = 0;
        while i < len(vs) {
            if len(all) > 0 {
                all = all + ", ";
            }
            all = all + string(vs[i]);
            i += 1;
        }
        return err("no version of '" + name + "' satisfies '" + semver.describe_req(req)
            + "' (available: " + all + ")");
    }
    return ok(best);
}

/// The package manifest text for a specific version.
public fn manifest_text(client: map, name: string, version: string) {
    let res = cache.fetch_text(string(client["base"]),
        name + "/" + version + "/spider.toml", bool(client["offline"]));
    if res.is_err() {
        return err("cannot fetch manifest for " + name + " " + version + ": " + string(res.unwrap_err()));
    }
    return ok(string(res.unwrap()["text"]));
}

/// Release metadata map: tarball_url, tarball_sha256, source_repo, tag….
public fn release_info(client: map, name: string, version: string) {
    let rel = name + "/" + version;
    let res = cache.fetch_text(string(client["base"]), rel + "/release.toml", bool(client["offline"]));
    if res.is_err() {
        return err("cannot fetch release.toml for " + name + " " + version + ": " + string(res.unwrap_err()));
    }
    let text = string(res.unwrap()["text"]);
    let out = map(
        "tarball_url", extract_toml_string(text, "tarball_url"),
        "tarball_sha256", extract_toml_string(text, "tarball_sha256").lower(),
        "source_repo", extract_toml_string(text, "source_repo"),
        "source_tag", extract_toml_string(text, "source_tag"),
        "published_by", extract_toml_string(text, "published_by"),
        "published_at", extract_toml_string(text, "published_at")
    );
    // verify the release metadata signature when a trust key is available
    let pk = string(client["trust_pk"]);
    let pinned = false;
    if client.has("trust_pinned") {
        pinned = bool(client["trust_pinned"]);
    }
    if len(pk) > 0 {
        let sig_res = cache.fetch_text(string(client["base"]), rel + "/release.toml.sig", bool(client["offline"]));
        if sig_res.is_err() {
            if pinned {
                return err("pinned trust key requires signature for " + name + " " + version + " release.toml (missing)");
            }
            out.set("signature", "missing");
        } else {
            let sig = util.clean_str(sig_res.unwrap()["text"]).lower();
            if len(sig) == 128 {
                let ok_sig = ed25519_verify(pk, text, sig);
                if ok_sig {
                    out.set("signature", "valid");
                } else {
                    return err("signature verification FAILED for " + name + " " + version + " release.toml");
                }
            } else {
                if pinned {
                    return err("pinned trust key rejected malformed signature for " + name + " " + version + " release.toml");
                }
                out.set("signature", "malformed");
            }
        }
    } else {
        out.set("signature", "unsigned (no trust key)");
    }
    return ok(out);
}

/// The registry's tree hash for a version (sha256.txt), signature-verified
/// when the trust key is available.
public fn tree_hash_value(client: map, name: string, version: string) {
    let rel = name + "/" + version;
    let res = cache.fetch_text(string(client["base"]), rel + "/sha256.txt", bool(client["offline"]));
    if res.is_err() {
        return err("cannot fetch sha256.txt for " + name + " " + version + ": " + string(res.unwrap_err()));
    }
    // signatures are over the EXACT file bytes — never trim before verifying
    let raw = string(res.unwrap()["text"]);
    let value = util.clean_str(raw).lower();
    if len(value) != 64 {
        return err("invalid sha256.txt for " + name + " " + version + " (expected 64 hex chars)");
    }
    let pk = string(client["trust_pk"]);
    let pinned = false;
    if client.has("trust_pinned") {
        pinned = bool(client["trust_pinned"]);
    }
    let sig_status = "unsigned (no trust key)";
    if len(pk) > 0 {
        let sig_res = cache.fetch_text(string(client["base"]), rel + "/sha256.txt.sig", bool(client["offline"]));
        if sig_res.is_err() {
            if pinned {
                return err("pinned trust key requires signature for " + name + " " + version + " sha256.txt (missing)");
            }
            sig_status = "missing";
        } else {
            let sig = util.clean_str(sig_res.unwrap()["text"]).lower();
            if len(sig) == 128 {
                if ed25519_verify(pk, raw, sig) {
                    sig_status = "valid";
                } else {
                    return err("signature verification FAILED for " + name + " " + version + " sha256.txt");
                }
            } else {
                if pinned {
                    return err("pinned trust key rejected malformed signature for " + name + " " + version + " sha256.txt");
                }
                sig_status = "malformed";
            }
        }
    }
    return ok(map("tree_sha256", value, "signature", sig_status));
}

/// Download + verify the package tarball for a version.
/// Returns ok(map(path, from_cache, tree_sha256, signature)).
public fn download_tarball(client: map, name: string, version: string) {
    let rel_info = release_info(client, name, version);
    if rel_info.is_err() {
        return rel_info;
    }
    let release = rel_info.unwrap();
    let tree_res = tree_hash_value(client, name, version);
    if tree_res.is_err() {
        return tree_res;
    }
    let tree = tree_res.unwrap();
    let tree_sha = string(tree["tree_sha256"]);
    let expected_tar_sha = string(release["tarball_sha256"]).lower();

    // One canonical cache location: <version_dir>/pkg.tar
    let cached_path = cache.version_dir(string(client["base"]), name, version) + "/pkg.tar";
    if file_exists(cached_path) {
        let cache_valid = true;
        if len(expected_tar_sha) == 64 {
            let cb = read_bytes(cached_path);
            if cb.is_err() {
                cache_valid = false;
            } else {
                if sha256(cb.unwrap()).lower() != expected_tar_sha {
                    cache_valid = false;
                }
            }
        }
        if cache_valid {
            return ok(map(
                "path", cached_path,
                "from_cache", true,
                "tree_sha256", tree_sha,
                "signature", string(tree["signature"]),
                "release_signature", string(release["signature"])
            ));
        }
        // cached tarball corrupted or tampered — remove and re-fetch if online
        try {
            file_delete(cached_path);
        } catch (_e) {}
        if bool(client["offline"]) {
            return err("offline mode: cached tarball for " + name + " " + version + " failed SHA-256 verification");
        }
    }
    if bool(client["offline"]) {
        return err("offline mode: tarball for " + name + " " + version + " is not cached");
    }

    let origin = "";
    if client.has("origin") {
        origin = string(client["origin"]);
    }
    let data = bytes(list());
    let got = false;
    let rel = name + "/" + version + "/package.tar";
    let direct_res = net.get_bytes_from(string(client["base"]) + "/" + rel, origin);
    if direct_res.is_ok() {
        data = direct_res.unwrap();
        got = true;
    } else {
        let url = string(release["tarball_url"]);
        if len(url) == 0 {
            return err("no tarball available for " + name + " " + version + ": " + string(direct_res.unwrap_err()));
        }
        // external tarball_url always uses strict SSRF guard (no local bypass)
        let fallback_res = net.get_bytes(url);
        if fallback_res.is_err() {
            return err("tarball download failed for " + name + " " + version + ": " + string(fallback_res.unwrap_err()));
        }
        data = fallback_res.unwrap();
        got = true;
    }
    if not got {
        return err("tarball unavailable for " + name + " " + version);
    }
    if len(expected_tar_sha) == 64 {
        let actual_tar_sha = sha256(data).lower();
        if actual_tar_sha != expected_tar_sha {
            return err("TARBALL SHA-256 MISMATCH for " + name + " " + version
                + " — expected " + expected_tar_sha + ", got " + actual_tar_sha
                + " — refusing to accept");
        }
    }
    util.mkdirs(cache.version_dir(string(client["base"]), name, version));
    let w = write_bytes(cached_path, data);
    if w.is_err() {
        return err("cannot write tarball cache: " + string(w.unwrap_err()));
    }
    return ok(map(
        "path", cached_path,
        "from_cache", false,
        "tree_sha256", tree_sha,
        "signature", string(tree["signature"]),
        "release_signature", string(release["signature"])
    ));
}