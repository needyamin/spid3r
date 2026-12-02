// compiler.mt — toolchain invocation: run / build / test / check.

import "util" as util;
import "project" as project;

/// Run the project entry (or a given file) with the toolchain. Uses
/// spawn_process so the child owns the console (interactive programs work).
public fn run(root: string, target: string, extra_args: list) {
    let comp = project.find_compiler();
    if comp.is_err() {
        return comp;
    }
    let bin_path = string(comp.unwrap());
    let file = target;
    if len(file) == 0 {
        let m_res = project.load(root);
        if m_res.is_err() {
            return m_res;
        }
        file = string(m_res.unwrap()["manifest"]["entry"]);
        if not file.starts_with("/") and not file.contains(":") {
            file = path_join(root, file);
        }
    }
    if not file_exists(file) {
        return err("entry not found: " + file);
    }
    let argv = list("run", file);
    let i = 0;
    while i < len(extra_args) {
        argv.push(string(extra_args[i]));
        i += 1;
    }
    let res = spawn_process(bin_path, argv, map());
    if res.is_err() {
        return err("cannot launch " + bin_path + ": " + string(res.unwrap_err()));
    }
    return ok(map("code", int(res.unwrap()), "command", bin_path + " run " + file));
}

/// Build to bytecode/native. Uses exec_capture and shows the tail output.
public fn build(root: string, mode: string) {
    let comp = project.find_compiler();
    if comp.is_err() {
        return comp;
    }
    let bin_path = string(comp.unwrap());
    let m_res = project.load(root);
    if m_res.is_err() {
        return m_res;
    }
    let m = m_res.unwrap()["manifest"];
    let entry = string(m["entry"]);
    let full = entry;
    if not entry.starts_with("/") and not entry.contains(":") {
        full = path_join(root, entry);
    }
    if not file_exists(full) {
        return err("entry not found: " + entry);
    }
    util.mkdirs(path_join(root, "target"));
    let argv = list();
    if mode == "bytecode" {
        // yamcvm path via the umbrella binary when available
        argv.push("compile");
        argv.push(full);
    } else {
        argv.push("build");
        argv.push(full);
        argv.push("-o");
        argv.push(path_join(root, "target", string(m["name"])));
    }
    let t0 = now_ms();
    let res = exec_capture(bin_path, argv, null);
    let ms = now_ms() - t0;
    if res.is_err() {
        return err("build launch failed: " + string(res.unwrap_err()));
    }
    let cap = res.unwrap();
    return ok(map(
        "code", int(cap["code"]),
        "stdout", string(cap["stdout"]),
        "stderr", string(cap["stderr"]),
        "duration_ms", ms,
        "command", bin_path + " " + argv.join(" ")
    ));
}

/// `spid3r check` against the entry (semantic validation without running).
public fn check(root: string) {
    let comp = project.find_compiler();
    if comp.is_err() {
        return comp;
    }
    let bin_path = string(comp.unwrap());
    let m_res = project.load(root);
    if m_res.is_err() {
        return m_res;
    }
    let entry = string(m_res.unwrap()["manifest"]["entry"]);
    let full = entry;
    if not entry.starts_with("/") and not entry.contains(":") {
        full = path_join(root, entry);
    }
    if not file_exists(full) {
        return err("entry not found: " + entry);
    }
    let t0 = now_ms();
    let res = exec_capture(bin_path, list("check", full), null);
    let ms = now_ms() - t0;
    if res.is_err() {
        return err("check launch failed: " + string(res.unwrap_err()));
    }
    let cap = res.unwrap();
    return ok(map(
        "code", int(cap["code"]),
        "stdout", string(cap["stdout"]),
        "stderr", string(cap["stderr"]),
        "duration_ms", ms
    ));
}

/// Run project tests: uses `[scripts].test` if declared, otherwise runs every
/// `*.mt` file under `tests/`.
public fn test(root: string) {
    let comp = project.find_compiler();
    if comp.is_err() {
        return comp;
    }
    let bin_path = string(comp.unwrap());
    let m_res = project.load(root);
    if m_res.is_err() {
        return m_res;
    }
    let scripts = m_res.unwrap()["manifest"]["scripts"];
    if scripts.has("test") {
        let sres = project.run_script(root, "test");
        if sres.is_err() {
            return sres;
        }
        let cap = sres.unwrap();
        let passed = 0;
        let failed = 0;
        if int(cap["code"]) == 0 {
            passed = 1;
        } else {
            failed = 1;
        }
        return ok(map(
            "ok", failed == 0,
            "passed", passed,
            "failed", failed,
            "results", list(map(
                "file", string(scripts["test"]),
                "code", int(cap["code"]),
                "stdout", string(cap["stdout"]),
                "stderr", string(cap["stderr"]),
                "duration_ms", int(cap["duration_ms"])
            ))
        ));
    }

    let tests_dir = path_join(root, "tests");
    if not is_dir(tests_dir) {
        return err("no tests/ directory and no [scripts].test entry in spider.toml");
    }
    let wf = util.walk_files(tests_dir);
    if wf.is_err() {
        return wf;
    }
    let rels = wf.unwrap();
    let results = list();
    let passed = 0;
    let failed = 0;
    let i = 0;
    while i < len(rels) {
        let rel = string(rels[i]);
        if not rel.ends_with(".mt") {
            i += 1;
            continue;
        }
        let full = path_join(tests_dir, rel);
        let t0 = now_ms();
        let cap_res = exec_capture(bin_path, list("run", full), null);
        let ms = now_ms() - t0;
        if cap_res.is_err() {
            failed += 1;
            results.push(map("file", "tests/" + rel, "code", 1, "stdout", "", "stderr", string(cap_res.unwrap_err()), "duration_ms", ms));
        } else {
            let cap = cap_res.unwrap();
            let c = int(cap["code"]);
            if c == 0 {
                passed += 1;
            } else {
                failed += 1;
            }
            results.push(map("file", "tests/" + rel, "code", c, "stdout", string(cap["stdout"]), "stderr", string(cap["stderr"]), "duration_ms", ms));
        }
        i += 1;
    }
    if len(results) == 0 {
        return err("no *.mt test files found in tests/");
    }
    return ok(map("ok", failed == 0, "passed", passed, "failed", failed, "results", results));
}
