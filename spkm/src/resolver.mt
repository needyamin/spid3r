// resolver.mt — dependency resolution for spkm.
//
// Strategy: highest-satisfying-version with constraint intersection and
// bounded re-resolution for diamond dependencies, plus local path deps.
// Every constraint is checked against the chosen version set so true
// conflicts are reported with the full requirer chain.

import "semver" as semver;
import "manifest" as manifest;
import "registry" as registry;
import "util" as util;

/// Resolve the dependency graph (backward-compatible entry point).
public fn resolve(client: map, root_deps: list, pins: map) {
    return resolve_in(client, "", root_deps, pins);
}

/// Resolve the dependency graph with an optional project root (for local
/// `{ path = "..." }` dependencies).
/// root_deps: list of map("name", n, "req", r[, "path", p]) from manifest.
/// pins: map(name -> version) — locked versions to respect when satisfying.
/// Returns ok(map(
///   packages: sorted list of map(name, version, source, path),
///   edges:    list of map(from, to, req, version),
///   roots:    the root requirement list,
///   seen_reqs: map(name -> list of constraint descriptions)
/// ))
public fn resolve_in(client: map, project_root: string, root_deps: list, pins: map) {
    // Forced pins discovered when intersecting diamond constraints
    let forced = map();
    let restart = 0;
    while restart < 32 {
        let attempt = resolve_pass(client, project_root, root_deps, pins, forced);
        if attempt.is_err() {
            return attempt;
        }
        let res = attempt.unwrap();
        if bool(res["retry"]) {
            let pkg_name = string(res["retry_pkg"]);
            let pkg_ver = string(res["retry_ver"]);
            forced.set(pkg_name, pkg_ver);
            restart += 1;
            continue;
        }
        return ok(res["result"]);
    }
    return err("dependency resolution did not converge after 32 constraint passes");
}

fn resolve_pass(client: map, project_root: string, root_deps: list, pins: map, forced: map) {
    let chosen = map();       // name -> version
    let chosen_path = map();  // name -> local path (if path dep)
    let constraints = map();  // name -> list of raw req strings
    let edges = list();
    let seen_reqs = map();    // name -> list of "requirer: req" strings

    // queue of map(name, req, path, base_dir, requirer)
    let queue = list();
    let i = 0;
    while i < len(root_deps) {
        let d = root_deps[i];
        let dp = "";
        if d.has("path") {
            dp = util.clean_str(d["path"]);
        }
        queue.push(map(
            "name", string(d["name"]),
            "req", string(d["req"]),
            "path", dp,
            "base_dir", project_root,
            "requirer", "(root)"
        ));
        i += 1;
    }

    let qi = 0;
    let guard = 0;
    while qi < len(queue) {
        guard += 1;
        if guard > 10000 {
            return err("dependency resolution exceeded safe iteration limit");
        }
        let item = queue[qi];
        qi += 1;
        let name = string(item["name"]);
        let req = string(item["req"]);
        let dep_path = string(item["path"]);
        let base_dir = string(item["base_dir"]);
        let requirer = string(item["requirer"]);

        // validate the name early
        if not manifest.valid_pkg_name(name) {
            return err("invalid dependency name: '" + name + "' (from " + requirer + ")");
        }

        // record the requirement for diagnostics and intersection
        if not seen_reqs.has(name) {
            seen_reqs.set(name, list());
        }
        if not constraints.has(name) {
            constraints.set(name, list());
        }
        if len(dep_path) > 0 {
            seen_reqs[name].push(requirer + " requires path '" + dep_path + "'");
        } else {
            seen_reqs[name].push(requirer + " requires '" + semver.describe_req(req) + "'");
            if len(req.trim()) > 0 {
                constraints[name].push(req.trim());
            }
        }

        // Handle local path dependency
        if len(dep_path) > 0 {
            let abs_dir = dep_path;
            if len(base_dir) > 0 and not dep_path.starts_with("/") and not dep_path.contains(":") {
                abs_dir = path_join(base_dir, dep_path);
            }
            let pm_res = manifest.load(abs_dir + "/spider.toml");
            if pm_res.is_err() {
                return err("cannot load path dependency '" + name + "' at " + abs_dir + ": " + string(pm_res.unwrap_err()));
            }
            let pm = pm_res.unwrap();
            let pver = string(pm["version"]);
            if chosen.has(name) {
                edges.push(map("from", requirer, "to", name, "req", "path:" + dep_path, "version", string(chosen[name])));
                continue;
            }
            chosen.set(name, pver);
            chosen_path.set(name, dep_path);
            edges.push(map("from", requirer, "to", name, "req", "path:" + dep_path, "version", pver));
            let sub_deps = pm["deps"];
            let j = 0;
            while j < len(sub_deps) {
                let sd = sub_deps[j];
                let sdp = "";
                if sd.has("path") {
                    sdp = util.clean_str(sd["path"]);
                }
                queue.push(map(
                    "name", string(sd["name"]),
                    "req", string(sd["req"]),
                    "path", sdp,
                    "base_dir", abs_dir,
                    "requirer", name + " " + pver
                ));
                j += 1;
            }
            continue;
        }

        if chosen.has(name) {
            let have = string(chosen[name]);
            if semver.satisfies(have, req) {
                edges.push(map("from", requirer, "to", name, "req", semver.describe_req(req), "version", have));
                continue;
            }
            // Attempt diamond constraint intersection before failing
            if not chosen_path.has(name) {
                let combined = constraints[name].join(",");
                let alt_res = registry.pick_version(client, name, combined);
                if alt_res.is_ok() {
                    let alt = string(alt_res.unwrap());
                    if alt != have {
                        return ok(map("retry", true, "retry_pkg", name, "retry_ver", alt));
                    }
                }
            }
            // True conflict: show every party
            let all = seen_reqs[name];
            let detail = all.join("; ");
            return err("version conflict on '" + name + "': chosen " + have
                + " does not satisfy '" + semver.describe_req(req) + "' from " + requirer
                + " — constraints: " + detail);
        }

        let version = "";
        if forced.has(name) {
            let fv = string(forced[name]);
            if semver.satisfies(fv, req) {
                version = fv;
            }
        }
        if len(version) == 0 and pins.has(name) {
            let pinned = string(pins[name]);
            if semver.satisfies(pinned, req) {
                version = pinned;
            }
        }
        if len(version) == 0 {
            let pick_res = registry.pick_version(client, name, req);
            if pick_res.is_err() {
                return pick_res;
            }
            version = string(pick_res.unwrap());
        }
        chosen.set(name, version);
        edges.push(map("from", requirer, "to", name, "req", semver.describe_req(req), "version", version));

        // enqueue the chosen version's own dependencies
        let mtext_res = registry.manifest_text(client, name, version);
        if mtext_res.is_err() {
            return mtext_res;
        }
        let mres = manifest.parse_text(string(mtext_res.unwrap()), name + " " + version);
        if mres.is_err() {
            return err("invalid manifest for " + name + " " + version + ": " + string(mres.unwrap_err()));
        }
        let dep_manifest = mres.unwrap();
        let sub_deps = dep_manifest["deps"];
        let j = 0;
        while j < len(sub_deps) {
            let sd = sub_deps[j];
            queue.push(map(
                "name", string(sd["name"]),
                "req", string(sd["req"]),
                "path", "",
                "base_dir", "",
                "requirer", name + " " + version
            ));
            j += 1;
        }
    }

    // chosen -> sorted package list
    let names = chosen.keys();
    names.sort();
    let packages = list();
    let k = 0;
    while k < len(names) {
        let n = string(names[k]);
        let ver = string(chosen[n]);
        let ppath = "";
        let src = "registry+" + ver;
        if chosen_path.has(n) {
            ppath = string(chosen_path[n]);
            src = "path+" + ppath;
        }
        packages.push(map("name", n, "version", ver, "source", src, "path", ppath));
        k += 1;
    }

    return ok(map(
        "retry", false,
        "result", map(
            "packages", packages,
            "edges", edges,
            "roots", root_deps,
            "seen_reqs", seen_reqs
        )
    ));
}

/// Why is a package in the graph? Returns the requirement chains.
public fn why(resolution: map, name: string) -> list {
    let out = list();
    let edges = resolution["edges"];
    let i = 0;
    while i < len(edges) {
        let e = edges[i];
        if string(e["to"]) == string(name) {
            out.push(string(e["from"]) + " -> " + string(e["to"])
                + " (" + string(e["req"]) + ", resolved " + string(e["version"]) + ")");
        }
        i += 1;
    }
    return out;
}
