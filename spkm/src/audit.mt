// audit.mt — integrity verification, policy audit and freeze/SBOM.

import "util" as util;
import "hash" as hash;
import "lockfile" as lockfile;
import "registry" as registry;

/// Re-hash every vendored package and compare against spider.lock.
/// Returns ok(map(ok, tampered: list, missing: list, checked: count)).
public fn verify(root: string) {
    let lock_res = lockfile.load(root);
    if lock_res.is_err() {
        return err("no lockfile: " + string(lock_res.unwrap_err()) + " — run `spkm install`");
    }
    let lock = lock_res.unwrap();
    let packages = lock["packages"];
    if len(packages) == 0 {
        return ok(map("ok", true, "tampered", list(), "missing", list(), "checked", 0, "details", list()));
    }
    let tampered = list();
    let missing = list();
    let details = list();
    let checked = 0;
    let i = 0;
    while i < len(packages) {
        let p = packages[i];
        let name = string(p["name"]);
        let expected = string(p["sha256"]);
        let vendor_dir = root + "/vendor/" + name;
        if not is_dir(vendor_dir) {
            missing.push(name);
            details.push(map("name", name, "status", "missing"));
            i += 1;
            continue;
        }
        // vendored layout is src/ stripped: hash the files directly
        let th = tree_hash_vendor(vendor_dir);
        if th.is_err() {
            missing.push(name);
            details.push(map("name", name, "status", "unreadable"));
            i += 1;
            continue;
        }
        let actual = string(th.unwrap()).lower();
        let exp = expected.lower();
        if len(exp) != 64 {
            tampered.push(name);
            details.push(map("name", name, "status", "missing-hash",
                "expected", exp, "actual", actual));
        } elif actual != exp {
            tampered.push(name);
            details.push(map("name", name, "status", "tampered",
                "expected", exp, "actual", actual));
        } else {
            details.push(map("name", name, "status", "ok"));
        }
        checked += 1;
        i += 1;
    }
    let all_ok = len(tampered) == 0 and len(missing) == 0;
    return ok(map(
        "ok", all_ok,
        "tampered", tampered,
        "missing", missing,
        "checked", checked,
        "details", details
    ));
}

// Vendored packages are stored with src/ stripped. The registry tree hash
// covers only vendored sources — dotfiles like .spid3r-manifest.toml are
// spkm bookkeeping and are excluded.
fn tree_hash_vendor(vendor_dir: string) {
    let wf = util.walk_files(vendor_dir);
    if wf.is_err() {
        return wf;
    }
    let rels = wf.unwrap();
    let files = list();
    let i = 0;
    while i < len(rels) {
        let rel = string(rels[i]);
        if basename(rel).starts_with(".") {
            i += 1;
            continue;
        }
        // direct concat: path_join on file-derived ropes trips a VM runtime
        // bug ("stale rope reference") — see README known-issues
        files.push(map("rel", rel, "abs", vendor_dir + "/" + rel));
        i += 1;
    }
    return hash.tree_hash(files);
}

/// Full audit: integrity + vendored-file policy scan + registry signature
/// status per package. JSON-friendly result.
public fn audit(client: map, root: string) {
    let v = verify(root);
    if v.is_err() {
        return v;
    }
    let report = v.unwrap();

    let lock_res = lockfile.load(root);
    let sig_rows = list();
    if lock_res.is_ok() {
        let packages = lock_res.unwrap()["packages"];
        let i = 0;
        while i < len(packages) {
            let p = packages[i];
            let name = string(p["name"]);
            let version = string(p["version"]);
            let row = map("name", name, "version", version, "integrity", "unknown", "signature", "unknown");
            let src = "";
            if p.has("source") {
                src = string(p["source"]);
            }
            if src.starts_with("path+") {
                row.set("signature", "local-path");
            } else {
                // signature status comes from the cached registry metadata
                let th = registry.tree_hash_value(client, name, version);
                if th.is_err() {
                    row.set("signature", string(th.unwrap_err()));
                } else {
                    row.set("signature", string(th.unwrap()["signature"]));
                }
            }
            let details = report["details"];
            let j = 0;
            while j < len(details) {
                let d = details[j];
                if string(d["name"]) == name {
                    row.set("integrity", string(d["status"]));
                }
                j += 1;
            }
            sig_rows.push(row);
            i += 1;
        }
    }

    // policy scan: no executable/web-asset files may exist in vendor/
    let violations_res = policy_scan(root + "/vendor");
    let violations = list();
    if violations_res.is_ok() {
        violations = violations_res.unwrap();
    }

    let ok_all = bool(report["ok"]) and len(violations) == 0;
    let i = 0;
    let sig_failures = 0;
    while i < len(sig_rows) {
        let sig = string(sig_rows[i]["signature"]);
        if sig.contains("FAILED") or sig == "malformed" {
            sig_failures += 1;
        }
        i += 1;
    }
    if sig_failures > 0 {
        ok_all = false;
    }

    return ok(map(
        "ok", ok_all,
        "integrity_ok", bool(report["ok"]),
        "checked", report["checked"],
        "tampered", report["tampered"],
        "missing", report["missing"],
        "details", report["details"],
        "packages", sig_rows,
        "policy_violations", violations
    ));
}

const FORBIDDEN_EXTS: string = "exe,dll,so,dylib,msi,bat,cmd,ps1,com,scr,vbs,jar,class,pyc,html,js,mjs,cjs,css,svg,wasm,php,key";

fn policy_scan(vendor: string) {
    let violations = list();
    if not is_dir(vendor) {
        return ok(violations);
    }
    let wf = util.walk_files(vendor);
    if wf.is_err() {
        return ok(violations);
    }
    let files = wf.unwrap();
    let i = 0;
    while i < len(files) {
        let rel = string(files[i]);
        let e = util.ext_of(rel);
        if len(e) > 0 {
            let parts = FORBIDDEN_EXTS.split(",");
            let j = 0;
            while j < len(parts) {
                if e == string(parts[j]) {
                    violations.push(rel + " (forbidden extension ." + e + ")");
                }
                j += 1;
            }
        }
        i += 1;
    }
    return ok(violations);
}

/// Pinned, machine-readable dependency spec (lockfile as JSON).
public fn freeze(root: string) {
    let lock_res = lockfile.load(root);
    if lock_res.is_err() {
        return lock_res;
    }
    let lock = lock_res.unwrap();
    let packages = lock["packages"];
    let out = list();
    let i = 0;
    while i < len(packages) {
        let p = packages[i];
        out.push(map(
            "name", string(p["name"]),
            "version", string(p["version"]),
            "sha256", string(p["sha256"]),
            "manifest-sha256", string(p["manifest_sha256"]),
            "files", int(p["files"])
        ));
        i += 1;
    }
    let m = map(
        "schema", "spkm-freeze/1",
        "root", map(
            "name", string(lock["root_name"]),
            "version", string(lock["root_version"])
        ),
        "generated_at", util.now_iso(),
        "packages", out
    );
    return ok(m);
}

/// CycloneDX-style JSON SBOM.
public fn sbom(root: string) {
    let f = freeze(root);
    if f.is_err() {
        return f;
    }
    let data = f.unwrap();
    let components = list();
    let pkgs = data["packages"];
    let i = 0;
    while i < len(pkgs) {
        let p = pkgs[i];
        components.push(map(
            "type", "library",
            "name", string(p["name"]),
            "version", string(p["version"]),
            "purl", "pkg:spid3r/" + string(p["name"]) + "@" + string(p["version"]),
            "hashes", list(map("alg", "SHA-256", "content", string(p["sha256"])))
        ));
        i += 1;
    }
    return ok(map(
        "bomFormat", "CycloneDX",
        "specVersion", "1.5",
        "serialNumber", "urn:uuid:spkm-" + util.now_iso(),
        "components", components,
        "metadata", map("tools", list(map("vendor", "spid3r", "name", "spkm", "version", util.SPKM_VERSION)))
    ));
}
