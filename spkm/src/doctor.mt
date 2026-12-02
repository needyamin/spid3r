// doctor.mt — environment diagnostics for spkm.

import "util" as util;
import "cache" as cache;
import "registry" as registry;
import "project" as project;

public fn run_checks(client: map) {
    let checks = list();

    // 1. spid3r toolchain
    let comp = project.find_compiler();
    if comp.is_ok() {
        let v = exec_capture(string(comp.unwrap()), list("--version"), null);
        let version_line = "";
        if v.is_ok() {
            let lines = string(v.unwrap()["stdout"]).trim().split("\n");
            let i = 0;
            while i < len(lines) {
                let line = string(lines[i]).trim();
                if line.contains("Version") or line.contains("version") {
                    version_line = line;
                    break;
                }
                i += 1;
            }
            if len(version_line) == 0 {
                version_line = string(v.unwrap()["stdout"]).trim().split("\n")[0];
            }
        }
        checks.push(map(
            "name", "toolchain",
            "ok", true,
            "detail", string(comp.unwrap()) + " — " + version_line
        ));
    } else {
        checks.push(map(
            "name", "toolchain",
            "ok", false,
            "detail", "spid3r/sp not found (set SPKM_SPID3R)"
        ));
    }

    // 2. registry reachability
    let vs = registry.versions(client, "nettools");
    if vs.is_ok() {
        checks.push(map(
            "name", "registry",
            "ok", true,
            "detail", string(client["base"]) + " reachable (" + string(len(vs.unwrap())) + " versions of nettools)"
        ));
    } else {
        checks.push(map(
            "name", "registry",
            "ok", false,
            "detail", string(vs.unwrap_err())
        ));
    }

    // 3. signature trust
    let pk = string(client["trust_pk"]);
    if len(pk) == 64 {
        checks.push(map(
            "name", "signatures",
            "ok", true,
            "detail", "trust key active: " + pk.slice(0, 16) + "…"
        ));
    } else {
        checks.push(map(
            "name", "signatures",
            "ok", false,
            "detail", "no trust key (registry.toml public_key unavailable) — installs proceed without signature verification"
        ));
    }

    // 4. cache health
    let st = cache.stats();
    if st.is_ok() {
        let s = st.unwrap();
        checks.push(map(
            "name", "cache",
            "ok", true,
            "detail", string(s["root"]) + " — " + string(s["entries"]) + " files, " + util.human_size(int(s["bytes"]))
        ));
    } else {
        checks.push(map(
            "name", "cache",
            "ok", false,
            "detail", string(st.unwrap_err())
        ));
    }

    // 5. write access to the working directory
    let probe = ".spkm-write-test-" + string(now_ms());
    let w = util.write_text(probe, "x");
    if w.is_ok() {
        checks.push(map("name", "write access", "ok", true, "detail", "writable"));
        try {
            file_delete(probe);
        } catch (_e) {}
    } else {
        checks.push(map("name", "write access", "ok", false, "detail", string(w.unwrap_err())));
    }

    let all_ok = true;
    let i = 0;
    while i < len(checks) {
        if not bool(checks[i]["ok"]) {
            all_ok = false;
        }
        i += 1;
    }
    return ok(map("ok", all_ok, "checks", checks));
}
