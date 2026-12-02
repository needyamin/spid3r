// gui-launcher.mt — cross-platform thin AOT launcher for spkm-gui.
//
// Preserves the caller's working directory (so opening spkm-gui from a project
// folder or from the Spid3r Control Panel opens that project directly) and
// delegates the WebView window to the sibling `spid3r-control --gui` (which
// carries the GUI stack on Windows, macOS, and desktop Linux without forcing
// GTK/WebKit onto headless `spid3r` CLI builds) or falls back to `spid3r gui`.

fn first_existing(paths: list) -> string {
    let i = 0;
    while i < len(paths) {
        let p = string(paths[i]);
        if len(p) > 0 and file_exists(p) {
            return p;
        }
        i += 1;
    }
    return "";
}

fn find_gui_target(base: string) -> string {
    let cands = list();
    if len(base) > 0 {
        let parent = dirname(base);
        cands.push(base + "/spkm-gui.matrixc");
        if len(parent) > 0 and parent != base {
            cands.push(parent + "/share/spid3r/spkm-gui.matrixc");
        }
        cands.push(base + "/share/spid3r/spkm-gui.matrixc");
        cands.push(base + "/gui.mt");
    }
    cands.push("spkm/src/gui.mt");
    cands.push("src/gui.mt");
    return first_existing(cands);
}

fn find_gui_html(base: string) -> string {
    let cands = list();
    if len(base) > 0 {
        let parent = dirname(base);
        cands.push(base + "/spkm-gui.html");
        if len(parent) > 0 and parent != base {
            cands.push(parent + "/share/spid3r/spkm-gui.html");
        }
    }
    return first_existing(cands);
}

fn launch_host(bin: string, prefix: list, target: string, html_path: string, extra: list) {
    let argv = list();
    let i = 0;
    while i < len(prefix) {
        argv.push(string(prefix[i]));
        i += 1;
    }
    argv.push(target);
    if len(html_path) > 0 {
        argv.push("--html");
        argv.push(html_path);
    }
    let j = 0;
    while j < len(extra) {
        argv.push(string(extra[j]));
        j += 1;
    }
    return spawn_process(bin, argv, map("hidden", true, "detached", true));
}

fn main() {
    let self_path = exe_path().unwrap_or("");
    let base = "";
    if len(self_path) > 0 {
        base = dirname(self_path);
    }
    let target = find_gui_target(base);
    if len(target) == 0 {
        eprint("spkm-gui: could not locate spkm-gui.matrixc next to the Spid3r installation.\n");
        return 1;
    }
    let html_path = find_gui_html(base);
    let extra = args();

    // 1. Prefer sibling spid3r-control (carries GUI subsystem on Windows, macOS,
    //    and desktop Linux with zero console flash on Windows).
    if len(base) > 0 {
        let ctrl = first_existing(list(base + "/spid3r-control.exe", base + "/spid3r-control"));
        if len(ctrl) > 0 {
            let r = launch_host(ctrl, list("--gui"), target, html_path, extra);
            if r.is_ok() {
                return 0;
            }
        }
        // 2. Fallback: sibling spid3r CLI (when built with --features gui).
        let sp = first_existing(list(base + "/spid3r.exe", base + "/spid3r"));
        if len(sp) > 0 {
            let r = launch_host(sp, list("gui"), target, html_path, extra);
            if r.is_ok() {
                return 0;
            }
        }
    }

    // 3. Fallback: PATH lookup.
    let r_ctrl = launch_host("spid3r-control", list("--gui"), target, html_path, extra);
    if r_ctrl.is_ok() {
        return 0;
    }
    let r_sp = launch_host("spid3r", list("gui"), target, html_path, extra);
    if r_sp.is_ok() {
        return 0;
    }
    eprint("spkm-gui requires spid3r-control or spid3r (with GUI support) installed beside it or on PATH.\n");
    return 1;
}
