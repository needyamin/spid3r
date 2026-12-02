// project.mt — spkm project detection, creation and state.

import "util" as util;
import "manifest" as manifest;
import "lockfile" as lockfile;

/// Walk up from `start` until a spider.toml is found. Returns ok(root_dir).
public fn find_root(start: string) {
    let dir = string(start);
    if len(dir) == 0 {
        dir = util.cwd_str();
    }
    let hops = 0;
    while hops < 32 {
        if file_exists(dir + "/spider.toml") {
            return ok(dir);
        }
        let parent = dirname(dir);
        if len(parent) == 0 or parent == dir or parent == "." {
            break;
        }
        dir = parent;
        hops += 1;
    }
    return err("no spider.toml found in " + string(start) + " or any parent — run `spkm init` or cd into a project");
}

/// A loaded project: root, manifest map, lock (or empty).
public fn load(start: string) {
    let root_res = find_root(start);
    if root_res.is_err() {
        return root_res;
    }
    let root = string(root_res.unwrap());
    let m = manifest.load(root + "/spider.toml");
    if m.is_err() {
        return err("cannot load manifest: " + string(m.unwrap_err()));
    }
    let lock = map("root_name", "", "root_version", "", "packages", list());
    if file_exists(root + "/" + lockfile.LOCK_FILE) {
        let lres = lockfile.load(root);
        if lres.is_ok() {
            lock = lres.unwrap();
        }
    }
    return ok(map(
        "root", root,
        "manifest", m.unwrap(),
        "lock", lock
    ));
}

/// Create a new project (like the reference tool's init).
public fn init(dir: string, name: string) {
    let made = util.mkdirs(dir);
    if made.is_err() {
        return made;
    }
    let created = list();
    let files = map(
        "spider.toml", manifest.init_manifest(name),
        "src/main.mt", manifest.init_main(name),
        ".gitignore", "vendor/\ntarget/\n*.matrixc\n",
        ".vscode/extensions.json", "{\n  \"recommendations\": [\n    \"ANSNEWTECH.spid3r-formatter\"\n  ]\n}\n"
    );
    let keys = files.keys();
    let i = 0;
    while i < len(keys) {
        let rel = string(keys[i]);
        let path = path_join(dir, rel);
        if file_exists(path) {
            i += 1;
            continue;
        }
        let md = util.mkdirs(dirname(path));
        if md.is_err() {
            return md;
        }
        let w = util.write_text(path, string(files[rel]));
        if w.is_err() {
            return w;
        }
        created.push(rel);
        i += 1;
    }
    return ok(map("dir", dir, "created", created));
}

/// Execute a [scripts] entry by name (explicit user invocation only —
/// spkm never runs project code automatically).
public fn run_script(root: string, script_name: string) {
    let m_res = manifest.load(root + "/spider.toml");
    if m_res.is_err() {
        return m_res;
    }
    let m = m_res.unwrap();
    let scripts = m["scripts"];
    if not scripts.has(script_name) {
        return err("no script '" + script_name + "' in [scripts] (available: "
            + util.sorted_unique(scripts.keys()).join(", ") + ")");
    }
    let cmd_text = string(scripts[script_name]);
    // scripts are spid3r entry files: run via the toolchain
    let comp_res = find_compiler();
    if comp_res.is_err() {
        return comp_res;
    }
    let bin_path = string(comp_res.unwrap());
    let target = path_join(root, cmd_text);
    if not file_exists(target) {
        return err("script target not found: " + cmd_text);
    }
    let t0 = now_ms();
    let res = exec_capture(bin_path, list("run", target), null);
    let ms = now_ms() - t0;
    if res.is_err() {
        return err("script execution failed: " + string(res.unwrap_err()));
    }
    let cap = res.unwrap();
    return ok(map(
        "code", int(cap["code"]),
        "stdout", string(cap["stdout"]),
        "stderr", string(cap["stderr"]),
        "duration_ms", ms,
        "command", bin_path + " run " + cmd_text
    ));
}

/// Locate the spid3r compiler: SPKM_SPID3R env > sibling beside spkm > "spid3r" > "sp".
public fn find_compiler() {
    let env_path = env("SPKM_SPID3R");
    if env_path.is_some() {
        let p = util.clean_str(env_path.unwrap());
        if len(p) > 0 and file_exists(p) {
            return ok(p);
        }
    }
    let self_path = exe_path().unwrap_or("");
    if len(self_path) > 0 {
        let dir = dirname(self_path);
        if len(dir) > 0 {
            let sibs = list(dir + "/spid3r.exe", dir + "/spid3r", dir + "/sp.exe", dir + "/sp");
            let si = 0;
            while si < len(sibs) {
                let cand = string(sibs[si]);
                if file_exists(cand) {
                    return ok(cand);
                }
                si += 1;
            }
        }
    }
    let res = exec_capture("spid3r", list("--version"), null);
    if res.is_ok() {
        if int(res.unwrap()["code"]) == 0 {
            return ok("spid3r");
        }
    }
    let res2 = exec_capture("sp", list("--version"), null);
    if res2.is_ok() {
        if int(res2.unwrap()["code"]) == 0 {
            return ok("sp");
        }
    }
    return err("no spid3r compiler found (set SPKM_SPID3R or add `spid3r` to PATH)");
}
