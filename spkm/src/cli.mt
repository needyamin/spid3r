// cli.mt — spkm command line: dispatch, flags, help, exit codes.

import "util" as util;
import "manifest" as manifest;
import "lockfile" as lockfile;
import "registry" as registry;
import "resolver" as resolver;
import "installer" as installer;
import "project" as project;
import "compiler" as compiler;
import "audit" as audit;
import "catalog" as catalog;
import "graph" as graph;
import "doctor" as doctor;
import "cache" as cache;
import "tar" as tar;
import "hash" as hash;

const GLOBAL_FLAGS: string = "json,offline,verbose,no_color,frozen,sbom,bytecode,maximized,version,help";

// global command context (set from main)
let color_on = true;
let as_json = false;
let verbose = false;

fn is_bool_flag(name: string) -> bool {
    let parts = GLOBAL_FLAGS.split(",");
    let i = 0;
    while i < len(parts) {
        if string(parts[i]) == name {
            return true;
        }
        i += 1;
    }
    return false;
}

fn parse_args(raw: list) -> map {
    let pos = list();
    let opts = map();
    let after = list();
    let i = 0;
    let pass_through = false;
    while i < len(raw) {
        let a = string(raw[i]);
        if pass_through {
            after.push(a);
            i += 1;
            continue;
        }
        if a == "--" {
            pass_through = true;
            i += 1;
            continue;
        }
        if a.starts_with("--") {
            let body = a.slice(2, len(a));
            let key = body;
            let value = "";
            let eq = body.index_of("=");
            if eq > 0 {
                key = body.slice(0, eq);
                value = body.slice(eq + 1, len(body));
            }
            let norm = key.replace("-", "_");
            if is_bool_flag(norm) {
                if value == "false" or value == "0" {
                    opts.set(norm, false);
                } else {
                    opts.set(norm, true);
                }
            } else {
                if len(value) == 0 and i + 1 < len(raw) {
                    value = string(raw[i + 1]);
                    i += 1;
                }
                opts.set(norm, value);
            }
        } elif a.starts_with("-") and len(a) > 1 {
            let short = a.slice(1, len(a));
            if short == "V" {
                opts.set("version", true);
            } elif short == "h" {
                opts.set("help", true);
            } elif short == "o" {
                if i + 1 < len(raw) {
                    opts.set("o", string(raw[i + 1]));
                    i += 1;
                } else {
                    opts.set("o", "");
                }
            } else {
                opts.set(short, true);
            }
        } else {
            pos.push(a);
        }
        i += 1;
    }
    return map("pos", pos, "opts", opts, "after", after);
}

fn print_usage() {
    println("spkm v" + util.SPKM_VERSION + " — Spid3r Package Manager (self-hosted)");
    println("");
    println("USAGE:");
    println("  spkm <command> [args...] [--json] [--offline] [--registry URL]");
    println("");
    println("PROJECT:");
    println("  init [dir] [--name N]           Create a project (spider.toml, src/main.mt)");
    println("  add <pkg>[@req|==req] [--path P] Add dependencies, resolve, install, lock");
    println("  remove <pkg> ...                Remove dependencies and re-sync vendor/");
    println("  install [--frozen] [--offline]  Install from manifest (frozen: lock only)");
    println("  update [pkg ...]                Re-resolve to newest satisfying versions");
    println("  clean                           Remove vendor/ and the lockfile");
    println("");
    println("INSPECT:");
    println("  list [--json]                   Installed packages + integrity status");
    println("  tree                            ASCII dependency tree");
    println("  why <pkg>                       Why is this package in the graph");
    println("  show <pkg>                      Registry metadata + installed version");
    println("  search <query>                  Search the registry catalog");
    println("  outdated                        Locked vs latest versions");
    println("  freeze [--sbom] [--json]        Pinned spec / CycloneDX SBOM");
    println("  doctor                          Environment diagnostics");
    println("");
    println("INTEGRITY:");
    println("  verify                          Re-hash vendor/ against spider.lock");
    println("  audit [--json]                  verify + signatures + policy scan");
    println("");
    println("BUILD:");
    println("  gui [--maximized]               Open the GUI dashboard");
    println("  run [file] [-- <args...>]       Run the project entry (or file) via spid3r");
    println("  build [--bytecode]              Build the project entry");
    println("  test                            Run [scripts].test or tests/*.mt");
    println("  check                           Semantic check of the entry");
    println("  script <name>                   Run a [scripts] entry");
    println("  pack [-o FILE]                  Deterministic package.tar");
    println("");
    println("CACHE:");
    println("  cache [list|prune|dir]          Inspect / clear the global cache");
    println("");
    println("Global flags: --json, --offline, --registry URL, --no-color, -V/--version, -h/--help");
}

fn code_if(ok: bool) -> int {
    if ok {
        return 0;
    }
    return 1;
}

fn res_int(r) -> int {
    if r.is_ok() {
        return int(r.unwrap());
    }
    return 0;
}

fn res_str(r) -> string {
    if r.is_ok() {
        return string(r.unwrap());
    }
    return "";
}

fn fail(msg: string, code: int) -> int {
    println(util.paint_err(color_on, "error: " + msg));
    return code;
}

fn ok_line(msg: string) {
    println(util.paint_ok(color_on, msg));
}

fn dim_line(msg: string) {
    println(util.paint_dim(color_on, msg));
}

fn cmd_init(pos: list, opts: map) -> int {
    let dir = ".";
    if len(pos) > 1 {
        dir = string(pos[1]);
    }
    let name = util.o_str(opts, "name", "");
    if len(name) == 0 {
        name = basename(dir);
        if name == "." or len(name) == 0 {
            name = basename(util.cwd_str());
        }
        name = name.lower().replace(" ", "_");
        if not manifest.valid_pkg_name(name) {
            return fail("cannot derive a valid package name from '" + name + "' — pass --name", 2);
        }
    }
    let res = project.init(dir, name);
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    if as_json {
        println(json_write(res.unwrap()));
        return 0;
    }
    println("created " + dir + "/spider.toml");
    println("created " + dir + "/src/main.mt");
    println("created " + dir + "/.gitignore");
    dim_line("next: spkm add <package> …");
    return 0;
}

// Collect all locked package pins (direct + transitive) from spider.lock,
// optionally excluding a set of package names.
fn lock_pins(root: string, exclude: map) -> map {
    let pins = map();
    let lock_res = lockfile.load(root);
    if lock_res.is_ok() {
        let pkgs = lock_res.unwrap()["packages"];
        let i = 0;
        while i < len(pkgs) {
            let p = pkgs[i];
            let n = string(p["name"]);
            if not exclude.has(n) {
                pins.set(n, string(p["version"]));
            }
            i += 1;
        }
    }
    return pins;
}

// resolve + install helper shared by add/remove/install/update
fn resolve_and_install(client: map, root: string, pins: map) {
    let m = manifest.load(root + "/spider.toml");
    if m.is_err() {
        return m;
    }
    let manifest_data = m.unwrap();
    let res = resolver.resolve_in(client, root, manifest_data["deps"], pins);
    if res.is_err() {
        return res;
    }
    let resolution = res.unwrap();
    let inst = installer.install(client, root, resolution);
    if inst.is_err() {
        return inst;
    }
    return ok(map(
        "manifest", manifest_data,
        "resolution", resolution,
        "install", inst.unwrap()
    ));
}

fn print_install_summary(summary: map) {
    if as_json {
        println(json_write(summary));
        return;
    }
    let install = summary["install"];
    let added = int(install["added"]);
    let updated = int(install["updated"]);
    let unchanged = int(install["unchanged"]);
    let removed = int(install["removed"]);
    println("installed " + string(added + updated + unchanged) + " dependency(ies): "
        + string(added) + " added, " + string(updated) + " updated, "
        + string(unchanged) + " unchanged");
    let pkgs = install["packages"];
    let i = 0;
    while i < len(pkgs) {
        let p = pkgs[i];
        println("  " + util.paint_ok(color_on, "+") + " " + string(p["name"]) + " " + string(p["version"])
            + " (" + string(p["files"]) + " files)");
        i += 1;
    }
    if removed > 0 {
        println("  removed " + string(removed) + " stale vendor dir(s)");
    }
}

fn cmd_add(pos: list, opts: map) -> int {
    if len(pos) < 2 {
        return fail("usage: spkm add <pkg>[@req|==req] [--path DIR] ...", 2);
    }
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let root = string(proj.unwrap()["root"]);
    let client_res = registry.open(opts);
    if client_res.is_err() {
        return fail(string(client_res.unwrap_err()), 1);
    }
    let client = client_res.unwrap();
    let dep_path = util.o_str(opts, "path", "");
    if len(dep_path) > 0 and len(pos) > 2 {
        return fail("--path can only be used with a single package name", 2);
    }

    let specs = list();
    let i = 1;
    while i < len(pos) {
        specs.push(string(pos[i]));
        i += 1;
    }

    // resolve each spec to a concrete version for the manifest constraint
    let applied = list();
    let exclude = map();
    let s = 0;
    while s < len(specs) {
        let spec = specs[s];
        let parts = util.split_pkg_spec(spec);
        let name = string(parts["name"]);
        let req = string(parts["req"]);
        if not manifest.valid_pkg_name(name) {
            return fail("invalid package name: " + name, 2);
        }
        if len(dep_path) == 0 and len(req) == 0 {
            let pick = registry.pick_version(client, name, "*");
            if pick.is_err() {
                return fail(string(pick.unwrap_err()), 1);
            }
            req = "^" + string(pick.unwrap());
        }
        applied.push(map("name", name, "req", req, "path", dep_path));
        exclude.set(name, true);
        s += 1;
    }

    // edit the manifest (keep original for rollback if resolution/install fails)
    let text_res = util.read_text(root + "/spider.toml");
    if text_res.is_err() {
        return fail(string(text_res.unwrap_err()), 1);
    }
    let orig_text = string(text_res.unwrap());
    let text = orig_text;
    let a = 0;
    while a < len(applied) {
        let ap = applied[a];
        if len(string(ap["path"])) > 0 {
            text = manifest.set_path_dependency(text, string(ap["name"]), string(ap["path"]));
        } else {
            text = manifest.set_dependency(text, string(ap["name"]), string(ap["req"]));
        }
        a += 1;
    }
    let w = util.write_text(root + "/spider.toml", text);
    if w.is_err() {
        return fail(string(w.unwrap_err()), 1);
    }

    // preserve existing locked pins for unrelated dependencies
    let pins = lock_pins(root, exclude);
    let result = resolve_and_install(client, root, pins);
    if result.is_err() {
        // rollback spider.toml so failed add never leaves manifest dirty
        util.write_text(root + "/spider.toml", orig_text);
        return fail(string(result.unwrap_err()), 1);
    }
    if not as_json {
        let k = 0;
        while k < len(applied) {
            let ap = applied[k];
            if len(string(ap["path"])) > 0 {
                println("added " + string(ap["name"]) + " (path: " + string(ap["path"]) + ")");
            } else {
                println("added " + string(ap["name"]) + " " + string(ap["req"]));
            }
            k += 1;
        }
    }
    print_install_summary(result.unwrap());
    return 0;
}

fn cmd_remove(pos: list, opts: map) -> int {
    if len(pos) < 2 {
        return fail("usage: spkm remove <pkg> ...", 2);
    }
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let root = string(proj.unwrap()["root"]);
    let client_res = registry.open(opts);
    if client_res.is_err() {
        return fail(string(client_res.unwrap_err()), 1);
    }
    let text_res = util.read_text(root + "/spider.toml");
    if text_res.is_err() {
        return fail(string(text_res.unwrap_err()), 1);
    }
    let text = string(text_res.unwrap());
    let exclude = map();
    let i = 1;
    while i < len(pos) {
        let name = string(pos[i]);
        let next_text = manifest.remove_dependency(text, name);
        if next_text == text {
            if not as_json {
                println(util.paint_warn(color_on, "warning: '" + name + "' was not in spider.toml"));
            }
        } else {
            text = next_text;
            if not as_json {
                println("removed " + name);
            }
        }
        exclude.set(name, true);
        i += 1;
    }
    let w = util.write_text(root + "/spider.toml", text);
    if w.is_err() {
        return fail(string(w.unwrap_err()), 1);
    }
    let pins = lock_pins(root, exclude);
    let result = resolve_and_install(client_res.unwrap(), root, pins);
    if result.is_err() {
        return fail(string(result.unwrap_err()), 1);
    }
    print_install_summary(result.unwrap());
    return 0;
}

fn cmd_install(opts: map) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let root = string(proj.unwrap()["root"]);
    let client_res = registry.open(opts);
    if client_res.is_err() {
        return fail(string(client_res.unwrap_err()), 1);
    }
    let client = client_res.unwrap();

    if util.o_bool(opts, "frozen", false) {
        // lock-only install: verify manifest matches lockfile and locked hashes
        let inst = installer.install_frozen(client, root);
        if inst.is_err() {
            return fail(string(inst.unwrap_err()), 1);
        }
        let summary = map("install", inst.unwrap(), "frozen", true);
        print_install_summary(summary);
        if not as_json {
            dim_line("frozen install — versions and hashes verified against spider.lock");
        }
        return 0;
    }

    // normal install: respect all locked versions (direct + transitive)
    let pins = lock_pins(root, map());
    let result = resolve_and_install(client, root, pins);
    if result.is_err() {
        return fail(string(result.unwrap_err()), 1);
    }
    print_install_summary(result.unwrap());
    return 0;
}

fn cmd_update(pos: list, opts: map) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let root = string(proj.unwrap()["root"]);
    let client_res = registry.open(opts);
    if client_res.is_err() {
        return fail(string(client_res.unwrap_err()), 1);
    }
    // update = fresh resolve, optionally restricted to named packages by
    // pinning everything else to its locked version
    let pins = map();
    let restrict = len(pos) > 1;
    let lock_res = lockfile.load(root);
    if restrict and lock_res.is_ok() {
        let pkgs = lock_res.unwrap()["packages"];
        let i = 0;
        while i < len(pkgs) {
            let p = pkgs[i];
            let is_named = false;
            let k = 1;
            while k < len(pos) {
                if string(pos[k]) == string(p["name"]) {
                    is_named = true;
                }
                k += 1;
            }
            if not is_named {
                pins.set(string(p["name"]), string(p["version"]));
            }
            i += 1;
        }
    }
    let result = resolve_and_install(client_res.unwrap(), root, pins);
    if result.is_err() {
        return fail(string(result.unwrap_err()), 1);
    }
    print_install_summary(result.unwrap());
    return 0;
}

fn cmd_list(_opts: map) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let root = string(proj.unwrap()["root"]);
    let lock_res = lockfile.load(root);
    let packages = list();
    if lock_res.is_ok() {
        packages = lock_res.unwrap()["packages"];
    }
    let rows = list();
    let i = 0;
    while i < len(packages) {
        let p = packages[i];
        let vendor_dir = root + "/vendor/" + string(p["name"]);
        let status = "missing";
        if is_dir(vendor_dir) {
            status = "verified";
            let th = audit_tree(root, string(p["name"]), string(p["sha256"]));
            if not th {
                status = "TAMPERED";
            }
        }
        rows.push(map(
            "name", string(p["name"]),
            "version", string(p["version"]),
            "status", status,
            "source", string(p["source"])
        ));
        i += 1;
    }
    if as_json {
        println(json_write(map("packages", rows)));
        return 0;
    }
    println(util.pad_right("package", 24) + util.pad_right("version", 12) + util.pad_right("status", 12) + "source");
    let j = 0;
    while j < len(rows) {
        let r = rows[j];
        let status_line = string(r["status"]);
        if status_line == "verified" {
            status_line = util.paint_ok(color_on, status_line);
        }
        if status_line == "TAMPERED" {
            status_line = util.paint_err(color_on, status_line);
        }
        let pad_extra = 0;
        if len(status_line) != len(string(r["status"])) {
            pad_extra = 9;  // ANSI escape sequences do not occupy columns
        }
        println(util.pad_right(string(r["name"]), 24) + util.pad_right(string(r["version"]), 12)
            + util.pad_right(status_line, 12 + pad_extra) + string(r["source"]));
        j += 1;
    }
    if len(rows) == 0 {
        dim_line("no dependencies — try `spkm add <package>`");
    }
    return 0;
}

fn audit_tree(root: string, name: string, expected: string) -> bool {
    if len(expected) != 64 {
        return false;
    }
    let vendor_dir = root + "/vendor/" + name;
    let wf = util.walk_files(vendor_dir);
    if wf.is_err() {
        return false;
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
        files.push(map("rel", rel, "abs", vendor_dir + "/" + rel));
        i += 1;
    }
    let th = hash.tree_hash(files);
    if th.is_err() {
        return false;
    }
    return string(th.unwrap()).lower() == expected.lower();
}

fn cmd_tree(opts: map) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let root = string(proj.unwrap()["root"]);
    let m = proj.unwrap()["manifest"];
    let client_res = registry.open(opts);
    if client_res.is_err() {
        return fail(string(client_res.unwrap_err()), 1);
    }
    let pins = lock_pins(root, map());
    let res = resolver.resolve_in(client_res.unwrap(), root, m["deps"], pins);
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    let resolution = res.unwrap();
    let t = graph.tree(string(m["name"]), string(m["version"]), resolution);
    if as_json {
        println(json_write(map("tree", t)));
        return 0;
    }
    println(t);
    return 0;
}

fn cmd_why(pos: list, opts: map) -> int {
    if len(pos) < 2 {
        return fail("usage: spkm why <package>", 2);
    }
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let root = string(proj.unwrap()["root"]);
    let m = proj.unwrap()["manifest"];
    let client_res = registry.open(opts);
    if client_res.is_err() {
        return fail(string(client_res.unwrap_err()), 1);
    }
    let pins = lock_pins(root, map());
    let res = resolver.resolve_in(client_res.unwrap(), root, m["deps"], pins);
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    let chains = resolver.why(res.unwrap(), string(pos[1]));
    if as_json {
        println(json_write(map("package", string(pos[1]), "chains", chains)));
        return 0;
    }
    if len(chains) == 0 {
        println(string(pos[1]) + " is not in the dependency graph");
        return 1;
    }
    let i = 0;
    while i < len(chains) {
        println("  " + string(chains[i]));
        i += 1;
    }
    return 0;
}

fn warn_if_degraded(client: map) {
    if as_json or bool(client["offline"]) {
        return;
    }
    let st = util.o_str(client, "net_state", "online");
    if st == "rate_limited" {
        eprint("note: registry rate-limited (HTTP 429) — using cached index (pass --offline to silence)\n");
    } elif st == "offline" {
        eprint("note: registry unreachable — using cached index (pass --offline to silence)\n");
    } elif st == "mirror" {
        eprint("note: primary registry unavailable — using mirror " + util.o_str(client, "active_base", "") + "\n");
    }
}

fn cmd_show(pos: list, opts: map) -> int {
    if len(pos) < 2 {
        return fail("usage: spkm show <package>", 2);
    }
    let proj = project.load(util.cwd_str());
    let root = "";
    if proj.is_ok() {
        root = string(proj.unwrap()["root"]);
    }
    let client_res = registry.open(opts);
    if client_res.is_err() {
        return fail(string(client_res.unwrap_err()), 1);
    }
    let client = client_res.unwrap();
    let res = catalog.show(client, root, string(pos[1]));
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    warn_if_degraded(client);
    let info = res.unwrap();
    if as_json {
        println(json_write(info));
        return 0;
    }
    println("package:    " + string(info["name"]));
    if bool(info["found_in_catalog"]) {
        println("latest:     " + string(info["latest"]));
        println("license:    " + string(info["license"]));
        println("categories: " + string(info["categories"]));
        println("targets:    " + string(info["targets"]));
        println("summary:    " + string(info["description"]));
    }
    println("installed:  " + string(info["installed"]));
    let versions = info["versions"];
    let vs = "";
    let i = 0;
    while i < len(versions) {
        if len(vs) > 0 {
            vs = vs + ", ";
        }
        vs = vs + string(versions[i]);
        i += 1;
    }
    println("versions:   " + vs);
    return 0;
}

fn cmd_search(pos: list, opts: map) -> int {
    if len(pos) < 2 {
        return fail("usage: spkm search <query>", 2);
    }
    let client_res = registry.open(opts);
    if client_res.is_err() {
        return fail(string(client_res.unwrap_err()), 1);
    }
    let client = client_res.unwrap();
    let res = catalog.search(client, string(pos[1]));
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    warn_if_degraded(client);
    let results = res.unwrap();
    if as_json {
        println(json_write(results));
        return 0;
    }
    println(util.pad_right("package", 24) + util.pad_right("latest", 10) + "summary");
    let i = 0;
    while i < len(results) {
        let p = results[i];
        println(util.pad_right(string(p["name"]), 24) + util.pad_right(string(p["latest"]), 10)
            + string(p["description"]));
        i += 1;
    }
    println(util.paint_dim(color_on, string(len(results)) + " result(s)"));
    return 0;
}

fn cmd_outdated(opts: map) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let client_res = registry.open(opts);
    if client_res.is_err() {
        return fail(string(client_res.unwrap_err()), 1);
    }
    let res = catalog.outdated(client_res.unwrap(), string(proj.unwrap()["root"]));
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    let rows = res.unwrap();
    if as_json {
        println(json_write(rows));
        return 0;
    }
    println(util.pad_right("package", 24) + util.pad_right("locked", 10) + "latest");
    let stale = 0;
    let i = 0;
    while i < len(rows) {
        let r = rows[i];
        let mark = util.paint_ok(color_on, "up to date");
        if not bool(r["up_to_date"]) {
            stale += 1;
            mark = util.paint_warn(color_on, "update available");
        }
        println(util.pad_right(string(r["name"]), 24) + util.pad_right(string(r["locked"]), 10)
            + util.pad_right(string(r["latest"]), 10) + mark);
        i += 1;
    }
    if stale > 0 {
        dim_line(string(stale) + " package(s) can be updated — run `spkm update`");
    }
    return 0;
}

fn cmd_verify(_opts: map) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let res = audit.verify(string(proj.unwrap()["root"]));
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    let report = res.unwrap();
    if as_json {
        println(json_write(report));
        return code_if(bool(report["ok"]));
    }
    if bool(report["ok"]) {
        ok_line("ok: " + string(report["checked"]) + " vendored package(s) match spider.lock");
        return 0;
    }
    let missing = report["missing"];
    let tampered = report["tampered"];
    let i = 0;
    while i < len(missing) {
        println(util.paint_err(color_on, "missing: " + string(missing[i])));
        i += 1;
    }
    i = 0;
    while i < len(tampered) {
        println(util.paint_err(color_on, "TAMPERED: " + string(tampered[i])));
        i += 1;
    }
    return 1;
}

fn cmd_audit(opts: map) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let root = string(proj.unwrap()["root"]);
    let client_res = registry.open(opts);
    if client_res.is_err() {
        return fail(string(client_res.unwrap_err()), 1);
    }
    let res = audit.audit(client_res.unwrap(), root);
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    let report = res.unwrap();
    if as_json {
        println(json_write(report));
        return code_if(bool(report["ok"]));
    }
    let integrity_line = util.paint_err(color_on, "FAILED");
    if bool(report["integrity_ok"]) {
        integrity_line = util.paint_ok(color_on, "ok");
    }
    println("integrity: " + integrity_line);
    println("checked:   " + string(report["checked"]) + " package(s)");
    let pkgs = report["packages"];
    let i = 0;
    while i < len(pkgs) {
        let p = pkgs[i];
        println("  " + util.pad_right(string(p["name"]) + " " + string(p["version"]), 28)
            + "integrity=" + util.pad_right(string(p["integrity"]), 10)
            + "signature=" + string(p["signature"]));
        i += 1;
    }
    let violations = report["policy_violations"];
    if len(violations) > 0 {
        println(util.paint_err(color_on, "policy violations:"));
        i = 0;
        while i < len(violations) {
            println("  " + string(violations[i]));
            i += 1;
        }
    }
    if bool(report["ok"]) {
        ok_line("audit passed");
        return 0;
    }
    return fail("audit found problems", 1);
}

fn cmd_freeze(opts: map) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let res = err("unreachable");
    if util.o_bool(opts, "sbom", false) {
        res = audit.sbom(string(proj.unwrap()["root"]));
    } else {
        res = audit.freeze(string(proj.unwrap()["root"]));
    }
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    println(json_write(res.unwrap()));
    return 0;
}

fn cmd_pack(pos: list, opts: map) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let root = string(proj.unwrap()["root"]);
    let m = proj.unwrap()["manifest"];
    let out = util.o_str(opts, "o", util.o_str(opts, "output", string(m["name"]) + "-" + string(m["version"]) + ".tar"));
    if len(pos) > 1 {
        out = string(pos[1]);
    }

    // collect: spider.toml + src/** (the registry publish layout)
    let files = list();
    let st = read_bytes(root + "/spider.toml");
    if st.is_err() {
        return fail("cannot read spider.toml", 1);
    }
    files.push(map("name", "spider.toml", "bytes", st.unwrap()));
    let wf = util.walk_files(root + "/src");
    if wf.is_ok() {
        let rels = wf.unwrap();
        let i = 0;
        while i < len(rels) {
            let rel = "src/" + string(rels[i]);
            let content = read_bytes(path_join(root, "src", string(rels[i])));
            if content.is_err() {
                return fail("cannot read " + rel, 1);
            }
            files.push(map("name", rel, "bytes", content.unwrap()));
            i += 1;
        }
    }
    let res = tar.write_tar(files, out);
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    let size = file_size(out);
    let sha = hash.sha256_file(out);
    if as_json {
        println(json_write(map(
            "path", out,
            "entries", int(res.unwrap()["entries"]),
            "bytes", res_int(size),
            "sha256", res_str(sha)
        )));
        return 0;
    }
    println("packed " + string(res.unwrap()["entries"]) + " file(s) into " + out
        + " (" + util.human_size(res_int(size)) + ")");
    if sha.is_ok() {
        dim_line("sha256: " + string(sha.unwrap()));
    }
    dim_line("deterministic: same inputs produce identical bytes");
    return 0;
}

fn cmd_run(pos: list, _opts: map, after: list) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let root = string(proj.unwrap()["root"]);
    let target = "";
    if len(pos) > 1 {
        target = string(pos[1]);
    }
    let res = compiler.run(root, target, after);
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    return int(res.unwrap()["code"]);
}

fn cmd_test(_opts: map) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let res = compiler.test(string(proj.unwrap()["root"]));
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    let rep = res.unwrap();
    if as_json {
        println(json_write(rep));
        return code_if(bool(rep["ok"]));
    }
    let results = rep["results"];
    let i = 0;
    while i < len(results) {
        let r = results[i];
        let c = int(r["code"]);
        let mark = util.paint_ok(color_on, "PASS");
        if c != 0 {
            mark = util.paint_err(color_on, "FAIL");
        }
        println(mark + " " + string(r["file"]) + " (" + string(r["duration_ms"]) + " ms)");
        let out_text = util.clean_str(r["stdout"]);
        if len(out_text) > 0 and (c != 0 or verbose) {
            println(out_text);
        }
        let err_text = util.clean_str(r["stderr"]);
        if len(err_text) > 0 {
            println(err_text);
        }
        i += 1;
    }
    if bool(rep["ok"]) {
        ok_line("tests passed (" + string(rep["passed"]) + " passed, 0 failed)");
        return 0;
    }
    return fail("tests failed (" + string(rep["passed"]) + " passed, " + string(rep["failed"]) + " failed)", 1);
}

fn cmd_build(opts: map) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let mode = "native";
    if util.o_bool(opts, "bytecode", false) {
        mode = "bytecode";
    }
    let res = compiler.build(string(proj.unwrap()["root"]), mode);
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    let cap = res.unwrap();
    if as_json {
        println(json_write(cap));
        return code_if(int(cap["code"]) == 0);
    }
    let err_text = util.clean_str(cap["stderr"]);
    if len(err_text) > 0 {
        println(err_text);
    }
    let out_text = util.clean_str(cap["stdout"]);
    if len(out_text) > 0 {
        println(out_text);
    }
    if int(cap["code"]) == 0 {
        ok_line("built in " + string(cap["duration_ms"]) + " ms");
        return 0;
    }
    return fail("build failed (" + string(cap["command"]) + ")", 1);
}

fn cmd_check(_opts: map) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let res = compiler.check(string(proj.unwrap()["root"]));
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    let cap = res.unwrap();
    let out_text = util.clean_str(cap["stdout"]);
    if len(out_text) > 0 {
        println(out_text);
    }
    let err_text = util.clean_str(cap["stderr"]);
    if len(err_text) > 0 {
        println(err_text);
    }
    if int(cap["code"]) == 0 {
        ok_line("check ok");
        return 0;
    }
    return fail("check failed", 1);
}

fn cmd_script(pos: list, _opts: map) -> int {
    if len(pos) < 2 {
        return fail("usage: spkm script <name>", 2);
    }
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let res = project.run_script(string(proj.unwrap()["root"]), string(pos[1]));
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    let cap = res.unwrap();
    let out_text = util.clean_str(cap["stdout"]);
    if len(out_text) > 0 {
        println(out_text);
    }
    let err_text = util.clean_str(cap["stderr"]);
    if len(err_text) > 0 {
        println(err_text);
    }
    return code_if(int(cap["code"]) == 0);
}

fn cmd_cache(pos: list, _opts: map) -> int {
    let sub = "list";
    if len(pos) > 1 {
        sub = string(pos[1]).lower();
    }
    if sub == "dir" {
        println(cache.cache_root());
        return 0;
    }
    if sub == "prune" or sub == "clean" or sub == "clear" {
        let res = cache.clear();
        if res.is_err() {
            return fail(string(res.unwrap_err()), 1);
        }
        ok_line("cache cleared (" + string(res.unwrap()) + " file(s) removed)");
        return 0;
    }
    let res = cache.stats();
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    if as_json {
        println(json_write(res.unwrap()));
        return 0;
    }
    let s = res.unwrap();
    println("root:    " + string(s["root"]));
    println("files:   " + string(s["entries"]));
    println("size:    " + util.human_size(int(s["bytes"])));
    return 0;
}

fn cmd_doctor(opts: map) -> int {
    let client_res = registry.open(opts);
    if client_res.is_err() {
        return fail(string(client_res.unwrap_err()), 1);
    }
    let res = doctor.run_checks(client_res.unwrap());
    if res.is_err() {
        return fail(string(res.unwrap_err()), 1);
    }
    let report = res.unwrap();
    if as_json {
        println(json_write(report));
        return code_if(bool(report["ok"]));
    }
    let checks = report["checks"];
    let i = 0;
    while i < len(checks) {
        let c = checks[i];
        let mark = util.paint_err(color_on, "✗");
        if bool(c["ok"]) {
            mark = util.paint_ok(color_on, "✓");
        }
        println(mark + " " + util.pad_right(string(c["name"]), 14) + string(c["detail"]));
        i += 1;
    }
    return code_if(bool(report["ok"]));
}

/// Launch the GUI dashboard. Delegates to a sibling spkm-gui binary when
/// present (Windows/Linux/macOS); otherwise invokes spkm-gui.matrixc or gui.mt
/// via spid3r-control --gui or spid3r gui.
fn cmd_gui(opts: map) -> int {
    let self_path = exe_path().unwrap_or("");
    let base = "";
    if len(self_path) > 0 {
        base = dirname(self_path);
    }
    let extra = list();
    if util.o_bool(opts, "maximized", false) {
        extra.push("--maximized");
    }
    if len(base) > 0 {
        let gui_bins = list(base + "/spkm-gui.exe", base + "/spkm-gui");
        let bi = 0;
        while bi < len(gui_bins) {
            let gui_exe = string(gui_bins[bi]);
            if file_exists(gui_exe) {
                let res_exe = spawn_process(gui_exe, extra, map());
                if res_exe.is_ok() {
                    return int(res_exe.unwrap());
                }
            }
            bi += 1;
        }
    }
    let gui_file = "";
    if len(base) > 0 {
        let parent = dirname(base);
        if file_exists(base + "/spkm-gui.matrixc") {
            gui_file = base + "/spkm-gui.matrixc";
        } elif len(parent) > 0 and file_exists(parent + "/share/spid3r/spkm-gui.matrixc") {
            gui_file = parent + "/share/spid3r/spkm-gui.matrixc";
        } elif file_exists(base + "/gui.mt") {
            gui_file = base + "/gui.mt";
        }
    }
    if len(gui_file) == 0 and file_exists("spkm/src/gui.mt") {
        gui_file = "spkm/src/gui.mt";
    } elif len(gui_file) == 0 and file_exists("src/gui.mt") {
        gui_file = "src/gui.mt";
    }
    if len(gui_file) == 0 {
        return fail("spkm GUI payload not found next to the running program — reinstall Spid3r or run `spid3r gui spkm/src/gui.mt`", 1);
    }
    if len(base) > 0 {
        let ctrls = list(base + "/spid3r-control.exe", base + "/spid3r-control");
        let ci = 0;
        while ci < len(ctrls) {
            let cbin = string(ctrls[ci]);
            if file_exists(cbin) {
                let cargv = list("--gui", gui_file);
                let ei = 0;
                while ei < len(extra) {
                    cargv.push(string(extra[ei]));
                    ei += 1;
                }
                let cres = spawn_process(cbin, cargv, map());
                if cres.is_ok() {
                    return int(cres.unwrap());
                }
            }
            ci += 1;
        }
    }
    let argv = list("gui", gui_file);
    let ei2 = 0;
    while ei2 < len(extra) {
        argv.push(string(extra[ei2]));
        ei2 += 1;
    }
    let res = spawn_process("spid3r", argv, map());
    if res.is_err() {
        return fail("cannot launch the spid3r GUI runtime: " + string(res.unwrap_err()), 1);
    }
    return int(res.unwrap());
}

fn cmd_clean(_opts: map) -> int {
    let proj = project.load(util.cwd_str());
    if proj.is_err() {
        return fail(string(proj.unwrap_err()), 1);
    }
    let root = string(proj.unwrap()["root"]);
    let removed = 0;
    if is_dir(root + "/vendor") {
        util.rmtree(root + "/vendor");
        removed += 1;
    }
    if file_exists(root + "/spider.lock") {
        try {
            file_delete(root + "/spider.lock");
        } catch (_e) {}
        removed += 1;
    }
    ok_line("cleaned (removed " + string(removed) + " artifact(s))");
    return 0;
}

fn main() {
    let parsed = parse_args(args());
    let pos = parsed["pos"];
    let opts = parsed["opts"];
    let after = parsed["after"];
    color_on = not util.o_bool(opts, "no_color", false);
    if color_on {
        let nc = env("NO_COLOR");
        if nc.is_some() {
            color_on = false;
        }
    }
    as_json = util.o_bool(opts, "json", false);
    verbose = util.o_bool(opts, "verbose", false);

    if util.o_bool(opts, "help", false) {
        print_usage();
        return 0;
    }
    if util.o_bool(opts, "version", false) {
        println("spkm " + util.SPKM_VERSION);
        return 0;
    }

    if len(pos) == 0 {
        print_usage();
        return 0;
    }

    let sub = string(pos[0]).trim().lower();
    if sub == "help" {
        print_usage();
        return 0;
    }
    if sub == "version" {
        println("spkm " + util.SPKM_VERSION);
        return 0;
    }
    if sub == "init" {
        return cmd_init(pos, opts);
    }
    if sub == "add" {
        return cmd_add(pos, opts);
    }
    if sub == "remove" or sub == "rm" or sub == "uninstall" {
        return cmd_remove(pos, opts);
    }
    if sub == "install" {
        return cmd_install(opts);
    }
    if sub == "update" or sub == "upgrade" {
        return cmd_update(pos, opts);
    }
    if sub == "list" or sub == "ls" {
        return cmd_list(opts);
    }
    if sub == "tree" {
        return cmd_tree(opts);
    }
    if sub == "why" {
        return cmd_why(pos, opts);
    }
    if sub == "show" or sub == "info" {
        return cmd_show(pos, opts);
    }
    if sub == "search" {
        return cmd_search(pos, opts);
    }
    if sub == "outdated" {
        return cmd_outdated(opts);
    }
    if sub == "verify" {
        return cmd_verify(opts);
    }
    if sub == "audit" {
        return cmd_audit(opts);
    }
    if sub == "freeze" {
        return cmd_freeze(opts);
    }
    if sub == "pack" {
        return cmd_pack(pos, opts);
    }
    if sub == "gui" {
        return cmd_gui(opts);
    }
    if sub == "run" {
        return cmd_run(pos, opts, after);
    }
    if sub == "build" {
        return cmd_build(opts);
    }
    if sub == "test" {
        return cmd_test(opts);
    }
    if sub == "check" {
        return cmd_check(opts);
    }
    if sub == "script" {
        return cmd_script(pos, opts);
    }
    if sub == "cache" {
        return cmd_cache(pos, opts);
    }
    if sub == "doctor" {
        return cmd_doctor(opts);
    }
    if sub == "clean" {
        return cmd_clean(opts);
    }
    return fail("unknown command: " + sub + "  (try `spkm help`)", 2);
}
