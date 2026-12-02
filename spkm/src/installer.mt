// installer.mt — download, verify, vendor and lock.
//
// Install pipeline per package:
//   1. download tarball (cache-aware, signature-verified metadata + tarball_sha256)
//   2. read the archive with the fail-closed tar reader
//   3. recompute the registry tree hash in-memory over the unpacked src/ set
//      and require exact equality with the registry's 64-hex sha256.txt
//   4. extract into vendor/<name> atomically (tmp dir + rename)
//   5. record .spid3r-manifest.toml + lock entry
//
// Also supports local `{ path = "..." }` dependencies and `--frozen` installs
// that verify spider.lock hashes without modifying spider.lock.

import "util" as util;
import "tar" as tar;
import "hash" as hash;
import "manifest" as manifest;
import "lockfile" as lockfile;
import "registry" as registry;
import "semver" as semver;

/// Full install: resolution must already have run.
/// Returns ok(map(added, updated, unchanged, removed, packages: lock entries)).
public fn install(client: map, root: string, resolution: map) {
    return install_opts(client, root, resolution, false);
}

/// Frozen install: verifies spider.toml deps are satisfied by spider.lock,
/// installs exact locked versions, verifies locked sha256 hashes, and does
/// NOT modify spider.lock.
public fn install_frozen(client: map, root: string) {
    let m_res = manifest.load(root + "/spider.toml");
    if m_res.is_err() {
        return m_res;
    }
    let m = m_res.unwrap();
    let lock_res = lockfile.load(root);
    if lock_res.is_err() {
        return err("no lockfile for --frozen install: " + string(lock_res.unwrap_err()));
    }
    let lock = lock_res.unwrap();
    let lock_pkgs = lock["packages"];
    let locked_by_name = map();
    let i = 0;
    while i < len(lock_pkgs) {
        let lp = lock_pkgs[i];
        locked_by_name.set(string(lp["name"]), lp);
        i += 1;
    }
    // Check that every manifest dependency is locked and satisfies the manifest
    let deps = m["deps"];
    let j = 0;
    while j < len(deps) {
        let d = deps[j];
        let dname = string(d["name"]);
        let dreq = string(d["req"]);
        let dpath = "";
        if d.has("path") {
            dpath = util.clean_str(d["path"]);
        }
        if not locked_by_name.has(dname) {
            return err("spider.lock is out of date: missing dependency '" + dname + "' from spider.toml");
        }
        let lp = locked_by_name[dname];
        if len(dpath) == 0 and len(dreq) > 0 {
            if not semver.satisfies(string(lp["version"]), dreq) {
                return err("spider.lock is out of date: '" + dname + "' locked at "
                    + string(lp["version"]) + " does not satisfy '" + dreq + "'");
            }
        }
        j += 1;
    }
    let resolution = map(
        "packages", lock_pkgs,
        "edges", list(),
        "roots", deps,
        "seen_reqs", map()
    );
    return install_opts(client, root, resolution, true);
}

fn install_opts(client: map, root: string, resolution: map, frozen: bool) {
    let packages = resolution["packages"];
    let added = 0;
    let updated = 0;
    let unchanged = 0;

    // previous lock state for added/updated reporting
    let prev = map();
    if file_exists(root + "/" + lockfile.LOCK_FILE) {
        let prev_res = lockfile.load(root);
        if prev_res.is_ok() {
            let prev_pkgs = prev_res.unwrap()["packages"];
            let i = 0;
            while i < len(prev_pkgs) {
                prev.set(string(prev_pkgs[i]["name"]), string(prev_pkgs[i]["version"]));
                i += 1;
            }
        }
    }

    let entries = list();
    let i = 0;
    while i < len(packages) {
        let p = packages[i];
        let name = string(p["name"]);
        let version = string(p["version"]);
        let source = "";
        if p.has("source") {
            source = util.clean_str(p["source"]);
        }
        let dep_path = "";
        if p.has("path") {
            dep_path = util.clean_str(p["path"]);
        }
        if len(dep_path) == 0 and source.starts_with("path+") {
            dep_path = source.slice(5, len(source));
        }

        let locked_sha = "";
        if frozen and p.has("sha256") {
            locked_sha = util.clean_str(p["sha256"]).lower();
        }

        let actual_tree = "";
        let file_count = 0;
        let final_source = "registry+" + version;

        if len(dep_path) > 0 {
            // Local path dependency
            let res_local = install_local_path(root, name, dep_path);
            if res_local.is_err() {
                return res_local;
            }
            let loc = res_local.unwrap();
            actual_tree = string(loc["sha256"]);
            file_count = int(loc["files"]);
            final_source = "path+" + dep_path;
            if frozen and len(locked_sha) == 64 and actual_tree != locked_sha {
                return err("FROZEN HASH MISMATCH for local path dep '" + name + "' — expected "
                    + locked_sha + ", got " + actual_tree);
            }
        } else {
            let dl_res = registry.download_tarball(client, name, version);
            if dl_res.is_err() {
                return dl_res;
            }
            let dl = dl_res.unwrap();
            let tar_path = string(dl["path"]);
            let expected_tree = string(dl["tree_sha256"]).lower();
            if len(expected_tree) != 64 {
                return err("invalid registry tree hash for " + name + " " + version + " — refusing to install");
            }

            // fail-closed: read archive and recompute tree hash in-memory
            let entries_res = tar.read_tar(tar_path);
            if entries_res.is_err() {
                return err("integrity check failed for " + name + " " + version + ": " + string(entries_res.unwrap_err()));
            }
            let files = entries_res.unwrap();
            let tree_res = tree_hash_of_entries(files);
            if tree_res.is_err() {
                return tree_res;
            }
            actual_tree = string(tree_res.unwrap()).lower();
            if actual_tree != expected_tree {
                return err("TREE HASH MISMATCH for " + name + " " + version
                    + " — expected " + expected_tree + ", archive contains " + actual_tree
                    + " — refusing to install");
            }
            if frozen {
                if len(locked_sha) != 64 {
                    return err("spider.lock missing valid sha256 for " + name + " " + version);
                }
                if actual_tree != locked_sha {
                    return err("FROZEN LOCKFILE HASH MISMATCH for " + name + " " + version
                        + " — spider.lock expects " + locked_sha + ", got " + actual_tree);
                }
            }

            // atomic vendoring: extract to tmp, swap in, drop tmp remnants
            let vendor_dir = root + "/vendor/" + name;
            let tmp_dir = root + "/vendor/.spkm-tmp-" + name + "-" + string(now_ms());
            util.rmtree(tmp_dir);
            let extract_res = extract_entries(files, tmp_dir, true);
            if extract_res.is_err() {
                util.rmtree(tmp_dir);
                return extract_res;
            }
            file_count = int(extract_res.unwrap());
            // copy the manifest next to the vendored sources (reference layout)
            let mtext_res = registry.manifest_text(client, name, version);
            if mtext_res.is_ok() {
                util.write_text(tmp_dir + "/.spid3r-manifest.toml", string(mtext_res.unwrap()));
            }
            let sw = swap_vendor_dir(root, name, tmp_dir, vendor_dir);
            if sw.is_err() {
                return sw;
            }
        }

        if not prev.has(name) {
            added += 1;
        } elif string(prev[name]) != version {
            updated += 1;
        } else {
            unchanged += 1;
        }

        entries.push(map(
            "name", name,
            "version", version,
            "source", final_source,
            "files", file_count,
            "sha256", actual_tree,
            "manifest_sha256", ""
        ));
        i += 1;
    }

    // sync: drop vendored packages that are no longer part of the graph
    let stale = stale_vendor_dirs(root, packages);
    let s = 0;
    while s < len(stale) {
        util.rmtree(string(stale[s]));
        s += 1;
    }

    // persist the lockfile (unless --frozen)
    if not frozen {
        let m_res = manifest.load(root + "/spider.toml");
        let root_name = "";
        let root_version = "";
        if m_res.is_ok() {
            root_name = string(m_res.unwrap()["name"]);
            root_version = string(m_res.unwrap()["version"]);
        }
        let save_res = lockfile.save(root, root_name, root_version, entries);
        if save_res.is_err() {
            return save_res;
        }
    }

    return ok(map(
        "added", added,
        "updated", updated,
        "unchanged", unchanged,
        "removed", len(stale),
        "packages", entries
    ));
}

fn install_local_path(root: string, name: string, dep_path: string) {
    let abs_dir = dep_path;
    if not dep_path.starts_with("/") and not dep_path.contains(":") {
        abs_dir = path_join(root, dep_path);
    }
    let src_dir = abs_dir + "/src";
    if not is_dir(src_dir) {
        return err("local path dependency '" + name + "' has no src/ directory at " + abs_dir);
    }
    let wf = util.walk_files(src_dir);
    if wf.is_err() {
        return wf;
    }
    let rels = wf.unwrap();
    let files = list();
    let i = 0;
    while i < len(rels) {
        let rel = string(rels[i]);
        let b = read_bytes(src_dir + "/" + rel);
        if b.is_err() {
            return err("cannot read " + src_dir + "/" + rel);
        }
        files.push(map("name", "src/" + rel, "data", b.unwrap()));
        i += 1;
    }
    let th = tree_hash_of_entries(files);
    if th.is_err() {
        return th;
    }
    let vendor_dir = root + "/vendor/" + name;
    let tmp_dir = root + "/vendor/.spkm-tmp-" + name + "-" + string(now_ms());
    util.rmtree(tmp_dir);
    let ex = extract_entries(files, tmp_dir, true);
    if ex.is_err() {
        util.rmtree(tmp_dir);
        return ex;
    }
    let mtext = util.read_text(abs_dir + "/spider.toml");
    if mtext.is_ok() {
        util.write_text(tmp_dir + "/.spid3r-manifest.toml", string(mtext.unwrap()));
    }
    let sw = swap_vendor_dir(root, name, tmp_dir, vendor_dir);
    if sw.is_err() {
        return sw;
    }
    return ok(map("sha256", string(th.unwrap()).lower(), "files", int(ex.unwrap())));
}

fn swap_vendor_dir(root: string, name: string, tmp_dir: string, vendor_dir: string) {
    if is_dir(vendor_dir) {
        let old_dir = root + "/vendor/.spkm-old-" + name + "-" + string(now_ms());
        let renamed = rename(vendor_dir, old_dir);
        if renamed.is_err() {
            util.rmtree(old_dir);
            renamed = rename(vendor_dir, old_dir);
        }
        if renamed.is_ok() {
            util.rmtree(old_dir);
        } else {
            util.rmtree(vendor_dir);
        }
    }
    let swap = rename(tmp_dir, vendor_dir);
    if swap.is_err() {
        util.rmtree(tmp_dir);
        return err("cannot finalize vendor/" + name + ": " + string(swap.unwrap_err()));
    }
    return ok(true);
}

fn extract_entries(files: list, dest: string, strip_src: bool) {
    let made = util.mkdirs(dest);
    if made.is_err() {
        return made;
    }
    let count = 0;
    let i = 0;
    while i < len(files) {
        let e = files[i];
        let name = string(e["name"]);
        if strip_src and name.starts_with("src/") {
            name = name.slice(4, len(name));
        }
        if len(name) == 0 {
            i += 1;
            continue;
        }
        if strip_src and name == "spider.toml" {
            // vendoring stores the manifest as .spid3r-manifest.toml only —
            // mirrors the reference tool's vendor layout exactly
            i += 1;
            continue;
        }
        let target = dest + "/" + name;
        let md = util.mkdirs(dirname(target));
        if md.is_err() {
            return md;
        }
        let w = write_bytes(target, e["data"]);
        if w.is_err() {
            return err("cannot write " + target + ": " + string(w.unwrap_err()));
        }
        count += 1;
        i += 1;
    }
    return ok(count);
}

/// Compute the registry tree hash directly in memory over the archive's src/
/// entries — zero temp files written to disk.
fn tree_hash_of_entries(files: list) {
    let src_entries = list();
    let i = 0;
    while i < len(files) {
        let e = files[i];
        let name = string(e["name"]).replace("\\", "/");
        if name.starts_with("src/") {
            let rel = name.slice(4, len(name));
            if len(rel) > 0 {
                src_entries.push(map("rel", rel, "data", e["data"]));
            }
        }
        i += 1;
    }
    if len(src_entries) == 0 {
        return err("archive contains no src/ files");
    }
    return hash.tree_hash_entries(src_entries);
}

fn stale_vendor_dirs(root: string, packages: list) -> list {
    let keep = map();
    let i = 0;
    while i < len(packages) {
        keep.set(string(packages[i]["name"]), true);
        i += 1;
    }
    let vendor = root + "/vendor";
    let out = list();
    if not is_dir(vendor) {
        return out;
    }
    let entries_res = list_dir(vendor);
    if entries_res.is_err() {
        return out;
    }
    let entries = entries_res.unwrap();
    let j = 0;
    while j < len(entries) {
        let name = string(entries[j]);
        if name.starts_with(".spkm-") {
            util.rmtree(path_join(vendor, name));
            j += 1;
            continue;
        }
        let vdir = vendor + "/" + name;
        if is_dir(vdir) and not keep.has(name) {
            out.push(vdir);
        }
        j += 1;
    }
    return out;
}
