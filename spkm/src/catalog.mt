// catalog.mt — registry-facing queries: search, show, outdated.

import "util" as util;
import "lockfile" as lockfile;
import "registry" as registry;
import "semver" as semver;

/// Search the catalog by name/description/category; scored results.
public fn search(client: map, query: string) {
    let cat_res = registry.catalog(client);
    if cat_res.is_err() {
        return cat_res;
    }
    let cat = cat_res.unwrap();
    let q = string(query).trim().lower();
    let scored = list();
    let i = 0;
    while i < len(cat) {
        let p = cat[i];
        let score = 0;
        if len(q) == 0 {
            score = 1;
        } else {
            let name = string(p["name"]).lower();
            let desc = string(p["description"]).lower();
            if name == q {
                score += 100;
            }
            if name.contains(q) {
                score += 50;
            }
            if name.starts_with(q) {
                score += 30;
            }
            if desc.contains(q) {
                score += 10;
            }
            let cats = p["categories"];
            let j = 0;
            while j < len(cats) {
                if string(cats[j]).lower() == q {
                    score += 20;
                }
                j += 1;
            }
        }
        if score > 0 {
            scored.push(map("pkg", p, "score", score));
        }
        i += 1;
    }
    // sort by score descending (stable bubble — catalogs are small)
    let n = len(scored);
    let a = 0;
    while a < n - 1 {
        let b = 0;
        while b < n - 1 - a {
            if int(scored[b]["score"]) < int(scored[b + 1]["score"]) {
                let tmp = scored[b];
                scored[b] = scored[b + 1];
                scored[b + 1] = tmp;
            }
            b += 1;
        }
        a += 1;
    }
    let out = list();
    let k = 0;
    while k < len(scored) {
        out.push(scored[k]["pkg"]);
        k += 1;
    }
    return ok(out);
}

fn fld(info: map, key: string) -> string {
    if info.has(key) {
        return util.clean_str(info[key]);
    }
    return "";
}

fn lst(info: map, key: string) -> list {
    let out = list();
    if info.has(key) {
        let xs = info[key];
        let i = 0;
        while i < len(xs) {
            out.push(util.clean_str(xs[i]));
            i += 1;
        }
    }
    return out;
}

/// Registry metadata + vendored status for one package.
public fn show(client: map, root: string, name: string) {
    let cat_res = registry.catalog(client);
    let info = map();
    if cat_res.is_ok() {
        let cat = cat_res.unwrap();
        let i = 0;
        while i < len(cat) {
            if string(cat[i]["name"]) == string(name) {
                info = cat[i];
            }
            i += 1;
        }
    }
    let vs_res = registry.versions(client, name);
    let versions = list();
    if vs_res.is_ok() {
        versions = vs_res.unwrap();
    }

    let installed = "";
    if len(string(root)) > 0 {
        let lock_res = lockfile.load(root);
        if lock_res.is_ok() {
            let pkgs = lock_res.unwrap()["packages"];
            let i = 0;
            while i < len(pkgs) {
                if string(pkgs[i]["name"]) == string(name) {
                    installed = string(pkgs[i]["version"]);
                }
                i += 1;
            }
        }
    }

    return ok(map(
        "name", string(name),
        "found_in_catalog", info.has("name"),
        "latest", fld(info, "latest"),
        "description", fld(info, "description"),
        "license", fld(info, "license"),
        "icon", fld(info, "icon"),
        "categories", lst(info, "categories"),
        "targets", lst(info, "targets"),
        "versions", versions,
        "installed", installed
    ));
}

/// Locked vs latest: list of map(name, locked, latest, up_to_date).
public fn outdated(client: map, root: string) {
    let lock_res = lockfile.load(root);
    if lock_res.is_err() {
        return err("no lockfile: " + string(lock_res.unwrap_err()));
    }
    let packages = lock_res.unwrap()["packages"];
    let out = list();
    let i = 0;
    while i < len(packages) {
        let p = packages[i];
        let name = string(p["name"]);
        let locked = string(p["version"]);
        let pick_res = registry.pick_version(client, name, "*");
        let latest = "";
        if pick_res.is_ok() {
            latest = string(pick_res.unwrap());
        }
        out.push(map(
            "name", name,
            "locked", locked,
            "latest", latest,
            "up_to_date", latest == locked or len(latest) == 0
        ));
        i += 1;
    }
    out = util.sort_maps_by(out, "name");
    return ok(out);
}
