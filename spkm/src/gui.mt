// gui.mt — spkm GUI: fluid, icon-first Spid3r Package Manager matching
// Spid3r Control Panel's visual language across every viewport size.
//
// Run:  spkm gui   |   spid3r-control --gui spkm-gui.matrixc   |   spid3r gui spkm/src/gui.mt
//
// Works immediately out of the box via ~/.spkm/global when opened outside a
// project folder, and lets users open or create any project folder anytime.

import "util" as util;
import "semver" as semver;
import "registry" as registry;
import "resolver" as resolver;
import "installer" as installer;
import "audit" as auditmod;
import "catalog" as catalogmod;
import "project" as projectmod;
import "hash" as hashmod;
import "lockfile" as lockfile;
import "manifest" as manifest;
import "graph" as graphmod;
import "doctor" as doctormod;
import "cache" as cachemod;

// ---------------------------------------------------------------------------
// state (main GUI thread only — workers communicate via g_results channel)
// ---------------------------------------------------------------------------
let g_root: string = "";
let g_proj: string = "";
let g_is_global: bool = false;
let g_client: map = map();
let g_client_open: bool = false;
let g_reg_name: string = "Spid3r Registry";
let g_trust_len: int = 0;

let g_catalog: list = list();
let g_catalog_loaded: bool = false;
let g_net_state: string = "connecting";  // connecting | cached | online | mirror | offline | rate_limited
let g_net_note: string = "";
let g_icon_cache: map = map();           // pkg_name -> verified data:image/...;base64,...
let g_query: string = "";
let g_filter: string = "all";          // all | installed | updates
let g_selected: string = "";
let g_detail: map = map();
let g_detail_cache: map = map();
let g_vendor_status: map = map();

let g_browse_open: bool = false;
let g_browse_dir: string = "";
let g_browse_dirs: list = list();
let g_browse_quick: list = list();
let g_browse_err: string = "";

let g_log: list = list();
let g_results: channel = channel();
let g_busy: bool = false;
let g_busy_label: string = "";
let g_pending_op: string = "";
let g_pending_arg: string = "";
let g_bar_mode: string = "";           // "" | "open" | "new"
let g_path_draft: string = "";
let g_log_h: int = 136;
let g_log_open: bool = true;
let g_side_w: int = 330;

// ---------------------------------------------------------------------------
// inline SVG icons (matching Control Panel)
// ---------------------------------------------------------------------------
const ICO_PKG: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><path d=\"M21 16V8a2 2 0 0 0-1-1.73l-7-4a2 2 0 0 0-2 0l-7 4A2 2 0 0 0 3 8v8a2 2 0 0 0 1 1.73l7 4a2 2 0 0 0 2 0l7-4A2 2 0 0 0 21 16z\"/><polyline points=\"3.27 6.96 12 12.01 20.73 6.96\"/><line x1=\"12\" y1=\"22.08\" x2=\"12\" y2=\"12\"/></svg>";
const ICO_GRID: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><rect x=\"3\" y=\"3\" width=\"7\" height=\"7\" rx=\"1.5\"/><rect x=\"14\" y=\"3\" width=\"7\" height=\"7\" rx=\"1.5\"/><rect x=\"14\" y=\"14\" width=\"7\" height=\"7\" rx=\"1.5\"/><rect x=\"3\" y=\"14\" width=\"7\" height=\"7\" rx=\"1.5\"/></svg>";
const ICO_CHECK: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><polyline points=\"20 6 9 17 4 12\"/></svg>";
const ICO_UP: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><polyline points=\"17 11 12 6 7 11\"/><line x1=\"12\" y1=\"6\" x2=\"12\" y2=\"18\"/></svg>";
const ICO_SHIELD: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><path d=\"M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z\"/></svg>";
const ICO_GLOBE: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><circle cx=\"12\" cy=\"12\" r=\"10\"/><line x1=\"2\" y1=\"12\" x2=\"22\" y2=\"12\"/><path d=\"M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z\"/></svg>";
const ICO_FOLDER: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><path d=\"M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z\"/></svg>";
const ICO_PLUS: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><line x1=\"12\" y1=\"5\" x2=\"12\" y2=\"19\"/><line x1=\"5\" y1=\"12\" x2=\"19\" y2=\"12\"/></svg>";
const ICO_REFRESH: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><polyline points=\"23 4 23 10 17 10\"/><path d=\"M20.49 15a9 9 0 1 1-2.12-9.36L23 10\"/></svg>";
const ICO_SHELL: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><polyline points=\"4 17 10 11 4 5\"/><line x1=\"12\" y1=\"19\" x2=\"20\" y2=\"19\"/></svg>";
const ICO_TRASH: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><polyline points=\"3 6 5 6 21 6\"/><path d=\"M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6\"/><path d=\"M10 11v6\"/><path d=\"M14 11v6\"/></svg>";
const ICO_DL: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><path d=\"M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4\"/><polyline points=\"7 10 12 15 17 10\"/><line x1=\"12\" y1=\"15\" x2=\"12\" y2=\"3\"/></svg>";
const ICO_SEARCH: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><circle cx=\"11\" cy=\"11\" r=\"8\"/><line x1=\"21\" y1=\"21\" x2=\"16.65\" y2=\"16.65\"/></svg>";
const ICO_PULSE: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><polyline points=\"22 12 18 12 15 21 9 3 6 12 2 12\"/></svg>";
const ICO_TREE: string = "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\"><circle cx=\"18\" cy=\"18\" r=\"3\"/><circle cx=\"6\" cy=\"6\" r=\"3\"/><path d=\"M6 21V9a9 9 0 0 0 9 9\"/></svg>";

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------
fn esc(s: string) -> string {
    let out = string(s);
    out = out.replace("&", "&amp;");
    out = out.replace("<", "&lt;");
    out = out.replace(">", "&gt;");
    out = out.replace("\"", "&quot;");
    out = out.replace("'", "&#39;");
    return out;
}

fn js_str(s: string) -> string {
    let t = string(s);
    t = t.replace("\\", "\\\\");
    t = t.replace("'", "\\'");
    t = t.replace("\n", "\\n");
    t = t.replace("\r", "");
    return t;
}

fn js_html(id: string, html: string) -> string {
    return "var _e=document.getElementById('" + string(id) + "');if(_e){_e.innerHTML='" + js_str(html) + "';}";
}

fn m_str(m: map, key: string, fallback: string) -> string {
    if m.has(key) {
        let v = util.clean_str(m[key]);
        if len(v) > 0 {
            return v;
        }
    }
    return fallback;
}

fn emit_cmd(op: string) -> string {
    return "window.spid3r.emit('cmd','" + js_str(op) + "')";
}

fn ibtn(ico: string, label: string, op: string, cls: string) -> string {
    let dis = "";
    if g_busy {
        dis = " disabled";
    }
    return "<button class=\"btn " + cls + "\"" + dis + " onclick=\"event.stopPropagation();" + emit_cmd(op) + "\">" + ico + "<span>" + esc(label) + "</span></button>";
}

fn ibtn_always(ico: string, label: string, op: string, cls: string) -> string {
    return "<button class=\"btn " + cls + "\" onclick=\"event.stopPropagation();" + emit_cmd(op) + "\">" + ico + "<span>" + esc(label) + "</span></button>";
}

fn btn(label: string, op: string, cls: string) -> string {
    return ibtn("", label, op, cls);
}

fn push_log(line: string) {
    g_log.push(string(line));
}

fn norm_slashes(p: string) -> string {
    return string(p).replace("\\", "/");
}

fn global_workspace_dir() -> string {
    let home = cachemod.home_dir();
    if len(home) == 0 {
        return norm_slashes(util.cwd_str()) + "/.spkm-global";
    }
    return norm_slashes(home) + "/.spkm/global";
}

fn ensure_global_workspace() -> string {
    let dir = global_workspace_dir();
    let mk = util.mkdirs(dir);
    if mk.is_err() {
        return "";
    }
    let toml_path = dir + "/spider.toml";
    if not file_exists(toml_path) {
        let content = "[package]\n"
            + "name = \"spid3r_global\"\n"
            + "version = \"0.1.0\"\n"
            + "entry = \"src/main.mt\"\n"
            + "description = \"Default global workspace for Spid3r Package Manager\"\n\n"
            + "[dependencies]\n";
        let w = util.write_text(toml_path, content);
        if w.is_err() {
            return "";
        }
        let src_dir = dir + "/src";
        util.mkdirs(src_dir);
        if not file_exists(src_dir + "/main.mt") {
            util.write_text(src_dir + "/main.mt", "fn main() -> int {\n    return 0;\n}\n");
        }
    }
    return dir;
}

fn norm_dir_path(p: string) -> string {
    let s = norm_slashes(util.clean_str(p));
    while len(s) > 1 and s.ends_with("/") {
        if len(s) == 3 and s.slice(1, 2) == ":" {
            break;
        }
        s = s.slice(0, len(s) - 1);
    }
    return s;
}

fn browse_parent(dir: string) -> string {
    let s = norm_dir_path(dir);
    if len(s) == 0 or s == "/" {
        return "";
    }
    if len(s) == 3 and s.slice(1, 3) == ":/" {
        return "";
    }
    if len(s) == 2 and s.slice(1, 2) == ":" {
        return "";
    }
    let idx = len(s) - 1;
    while idx >= 0 {
        if s.slice(idx, idx + 1) == "/" {
            if idx == 0 {
                return "/";
            }
            let par = s.slice(0, idx);
            if len(par) == 2 and par.slice(1, 2) == ":" {
                return par + "/";
            }
            return par;
        }
        idx -= 1;
    }
    return "";
}

fn push_quick_pin(pins: list, seen: map, label: string, path: string) {
    let p = norm_dir_path(path);
    if len(p) == 0 or not is_dir(p) {
        return;
    }
    let key = p.lower();
    if seen.has(key) {
        return;
    }
    seen.set(key, true);
    pins.push(map("label", label, "path", p));
}

fn browse_quick_pins() -> list {
    let pins = list();
    let seen = map();
    let home = norm_dir_path(cachemod.home_dir());
    if len(home) > 0 {
        push_quick_pin(pins, seen, "Home", home);
        if is_dir(home + "/OneDrive/Desktop") {
            push_quick_pin(pins, seen, "Desktop", home + "/OneDrive/Desktop");
        } else {
            push_quick_pin(pins, seen, "Desktop", home + "/Desktop");
        }
        if is_dir(home + "/OneDrive/Documents") {
            push_quick_pin(pins, seen, "Documents", home + "/OneDrive/Documents");
        } else {
            push_quick_pin(pins, seen, "Documents", home + "/Documents");
        }
    }
    push_quick_pin(pins, seen, "Global Workspace", global_workspace_dir());
    if len(g_root) > 0 {
        push_quick_pin(pins, seen, "Current Workspace", g_root);
    }
    let letters = list("C", "D", "E", "F", "G", "H", "I", "J", "K", "L", "M", "N", "O", "P", "Q", "R", "S", "T", "U", "V", "W", "X", "Y", "Z");
    let found_drive = false;
    let li = 0;
    while li < len(letters) {
        let drv = string(letters[li]) + ":/";
        if is_dir(drv) {
            push_quick_pin(pins, seen, "Drive (" + string(letters[li]) + ":)", drv);
            found_drive = true;
        }
        li += 1;
    }
    if not found_drive {
        push_quick_pin(pins, seen, "Root (/)", "/");
    }
    return pins;
}

fn browse_load(dir: string) {
    let target = norm_dir_path(dir);
    if len(target) == 0 or not is_dir(target) {
        target = norm_dir_path(g_root);
    }
    if len(target) == 0 or not is_dir(target) {
        target = norm_dir_path(util.cwd_str());
    }
    if len(target) == 0 or not is_dir(target) {
        target = norm_dir_path(cachemod.home_dir());
    }
    g_browse_dir = target;
    g_browse_err = "";
    g_browse_quick = browse_quick_pins();

    let dirs = list();
    let res = list_dir(target);
    if res.is_err() {
        g_browse_err = string(res.unwrap_err());
        g_browse_dirs = list();
        return;
    }
    let entries = res.unwrap();
    entries.sort();
    let base = target;
    if not base.ends_with("/") {
        base = base + "/";
    }
    let ei = 0;
    while ei < len(entries) and len(dirs) < 250 {
        let name = string(entries[ei]);
        let up = name.upper();
        if up != "$RECYCLE.BIN" and up != "SYSTEM VOLUME INFORMATION" {
            let full = base + name;
            if is_dir(full) {
                dirs.push(map(
                    "name", name,
                    "path", full,
                    "proj", file_exists(full + "/spider.toml")
                ));
            }
        }
        ei += 1;
    }
    g_browse_dirs = dirs;
}

fn lock_packages_for(root: string) -> list {
    if len(root) == 0 {
        return list();
    }
    let lock_res = lockfile.load(root);
    if lock_res.is_ok() {
        return lock_res.unwrap()["packages"];
    }
    return list();
}

fn lock_packages() -> list {
    return lock_packages_for(g_root);
}

fn check_vendor_in(root: string, p: map) -> string {
    let name = string(p["name"]);
    let vendor_dir = root + "/vendor/" + name;
    if not is_dir(vendor_dir) {
        return "missing";
    }
    let expected = string(p["sha256"]).lower();
    if len(expected) != 64 {
        return "tampered";
    }
    let wf = util.walk_files(vendor_dir);
    if wf.is_err() {
        return "tampered";
    }
    let files = list();
    let rels = wf.unwrap();
    let j = 0;
    while j < len(rels) {
        let rel = string(rels[j]);
        let skip = rel.starts_with(".");
        if not skip {
            skip = rel.contains("/.");
        }
        if not skip {
            files.push(map("rel", rel, "abs", vendor_dir + "/" + rel));
        }
        j += 1;
    }
    let th = hashmod.tree_hash(files);
    if th.is_err() {
        return "tampered";
    }
    if string(th.unwrap()).lower() != expected {
        return "tampered";
    }
    return "ok";
}

fn scan_vendor_statuses(root: string) -> map {
    let statuses = map();
    let pkgs = lock_packages_for(root);
    let i = 0;
    while i < len(pkgs) {
        let p = pkgs[i];
        statuses.set(string(p["name"]), check_vendor_in(root, p));
        i += 1;
    }
    return statuses;
}

fn cached_vendor_status(name: string) -> string {
    if g_vendor_status.has(name) {
        return string(g_vendor_status[name]);
    }
    if len(g_root) > 0 and not is_dir(g_root + "/vendor/" + name) {
        return "missing";
    }
    return "ok";
}

fn latest_of_in(catalog: list, name: string) -> string {
    let i = 0;
    while i < len(catalog) {
        if string(catalog[i]["name"]) == name {
            return string(catalog[i]["latest"]);
        }
        i += 1;
    }
    return "";
}

fn latest_of(name: string) -> string {
    return latest_of_in(g_catalog, name);
}

fn portal_pkg_url(name: string, ver: string) -> string {
    let origin = "https://spid3r-spkg.github.io";
    if g_client_open {
        let co = m_str(g_client, "origin", "");
        if co.starts_with("https://") or co.starts_with("http://127.0.0.1") or co.starts_with("http://localhost") {
            origin = co;
        }
    }
    while origin.ends_with("/") {
        origin = origin.slice(0, len(origin) - 1);
    }
    let url = origin + "/html/package.html?name=" + name;
    if len(ver) > 0 {
        url = url + "&version=" + ver;
    }
    return url;
}

fn open_external_url(url: string) {
    let bg = map("hidden", true, "detached", true);
    let r = spawn_process("rundll32", list("url.dll,FileProtocolHandler", url), bg);
    if r.is_err() {
        r = spawn_process("xdg-open", list(url), bg);
    }
    if r.is_err() {
        r = spawn_process("open", list(url), bg);
    }
    if r.is_err() {
        push_log("[err] could not open browser");
    }
}

fn build_rows() -> list {
    let rows = list();
    let seen = map();
    let pkgs = lock_packages();
    let i = 0;
    while i < len(pkgs) {
        let p = pkgs[i];
        let name = string(p["name"]);
        let ver = string(p["version"]);
        let latest = latest_of(name);
        let src = m_str(p, "source", "");
        let is_path = src.starts_with("path+");
        let has_update = false;
        if len(latest) > 0 and not is_path {
            if semver.cmp_versions(latest, ver) > 0 {
                has_update = true;
            }
        }
        rows.push(map(
            "name", name, "installed", ver, "latest", latest,
            "desc", "", "status", cached_vendor_status(name),
            "update", has_update, "local", is_path
        ));
        seen.set(name, true);
        i += 1;
    }
    let k = 0;
    while k < len(g_catalog) {
        let c = g_catalog[k];
        let cname = string(c["name"]);
        if not seen.has(cname) {
            rows.push(map(
                "name", cname, "installed", "", "latest", string(c["latest"]),
                "desc", string(c["description"]), "status", "",
                "update", false, "local", false
            ));
        } else {
            let r = 0;
            while r < len(rows) {
                if string(rows[r]["name"]) == cname {
                    rows[r].set("desc", string(c["description"]));
                }
                r += 1;
            }
        }
        k += 1;
    }
    return rows;
}

// ---------------------------------------------------------------------------
// CSS (exact sibling design system to Spid3r Control Panel)
// ---------------------------------------------------------------------------
fn get_css() -> string {
    let c = list();
    c.push("<style>");
    c.push(":root{--bg:#f6f8fa;--surface:#ffffff;--surface-2:#f0f4f8;--line:#d8dee4;--line-soft:#eaeef2;--ink:#1f2328;--muted:#57606a;--dim:#8c959f;");
    c.push("--accent:#1a7f4b;--accent-hover:#15693d;--accent-soft:#dafbe1;--accent-line:#aceebb;");
    c.push("--blue:#0969da;--blue-soft:#ddf4ff;--blue-line:#9cd1ff;");
    c.push("--warn:#9a6700;--warn-soft:#fff8c5;--warn-line:#d4a72c;");
    c.push("--bad:#cf222e;--bad-soft:#ffebe9;--bad-line:#ff8182;");
    c.push("--mono:'Cascadia Code',Consolas,ui-monospace,monospace;--sans:'Segoe UI',system-ui,-apple-system,sans-serif;--radius:10px;--shadow:0 1px 2px rgba(31,35,40,.05)}");
    c.push("*{box-sizing:border-box}html,body,#spid3r-root{height:100%;width:100%;margin:0;overflow:hidden}");
    c.push("body{font:13.5px/1.45 var(--sans);background:var(--bg);color:var(--ink)}");
    c.push("::-webkit-scrollbar{width:8px;height:8px}::-webkit-scrollbar-track{background:transparent}::-webkit-scrollbar-thumb{background:#cfd7df;border-radius:99px}::-webkit-scrollbar-thumb:hover{background:#aeb8c2}");
    c.push(".app{display:flex;height:100vh;width:100%;overflow:hidden}");
    c.push(".working{position:fixed;top:0;left:0;right:0;height:2.5px;z-index:30;background:linear-gradient(90deg,transparent,#1a7f4b,transparent);background-size:38% 100%;background-repeat:no-repeat;animation:slide 1s linear infinite}");
    c.push("@keyframes slide{from{background-position:-40% 0}to{background-position:140% 0}}");

    // Sidebar
    c.push("nav{width:clamp(196px,16vw,232px);min-width:190px;background:var(--surface);border-right:1px solid var(--line);display:flex;flex-direction:column;padding:14px 10px 12px;gap:3px;flex-shrink:0}");
    c.push(".brand{display:flex;align-items:center;gap:10px;padding:4px 10px 14px;margin-bottom:4px;border-bottom:1px solid var(--line-soft)}");
    c.push(".brand-mark{width:34px;height:34px;border-radius:9px;background:linear-gradient(135deg,#1a7f4b,#0f6d3d);color:#fff;display:flex;align-items:center;justify-content:center;flex-shrink:0;box-shadow:0 2px 6px rgba(26,127,75,.25)}");
    c.push(".brand-mark svg{width:19px;height:19px}");
    c.push(".brand-text strong{display:block;font:700 14.5px/1.1 var(--mono);color:var(--ink)}.brand-text small{display:block;color:var(--muted);font-size:11px;margin-top:2px}");
    c.push(".nav-sep{font:700 10px/1 var(--mono);text-transform:uppercase;letter-spacing:.08em;color:var(--dim);padding:10px 10px 4px}");
    c.push(".nav-btn{display:flex;align-items:center;gap:10px;width:100%;text-align:left;padding:8px 10px;border:1px solid transparent;border-radius:8px;background:none;cursor:pointer;font:600 13px/1.15 var(--sans);color:var(--muted);transition:background .12s,color .12s,border-color .12s}");
    c.push(".nav-btn svg{width:16px;height:16px;flex-shrink:0}.nav-btn:hover{background:var(--bg);color:var(--ink)}");
    c.push(".nav-btn.on{background:var(--accent-soft);border-color:var(--accent-line);color:var(--accent)}");
    c.push(".nav-badge{margin-left:auto;font:700 10.5px/1 var(--mono);padding:3px 7px;border-radius:99px;background:var(--surface-2);color:var(--muted);border:1px solid var(--line)}");
    c.push(".nav-badge.ok{background:var(--accent-soft);color:var(--accent);border-color:var(--accent-line)}");
    c.push(".nav-badge.warn{background:var(--warn-soft);color:var(--warn);border-color:var(--warn-line)}");
    c.push(".nav-ws{margin-top:8px;padding:10px;border-radius:8px;background:var(--bg);border:1px solid var(--line-soft);display:flex;flex-direction:column;gap:6px}");
    c.push(".nav-ws-top{display:flex;align-items:center;gap:7px;font:700 12px/1.2 var(--sans);color:var(--ink)}.nav-ws-top svg{width:15px;height:15px;color:var(--accent);flex-shrink:0}");
    c.push(".nav-ws-path{font:10.5px/1.3 var(--mono);color:var(--dim);overflow:hidden;text-overflow:ellipsis;white-space:nowrap}");
    c.push(".nav-ws-acts{display:flex;gap:5px;flex-wrap:wrap}");
    c.push(".nav-tools{margin-top:auto;padding-top:10px;border-top:1px solid var(--line-soft);display:flex;flex-direction:column;gap:6px}");
    c.push(".nav-tool{display:flex;align-items:center;gap:9px;width:100%;text-align:left;padding:8px 10px;border:1px solid var(--line);border-radius:8px;background:var(--bg);cursor:pointer;font:600 12.5px/1.15 var(--sans);color:var(--ink);transition:background .12s,border-color .12s,color .12s}");
    c.push(".nav-tool svg{width:15px;height:15px;flex-shrink:0;color:var(--accent)}.nav-tool:hover:not(:disabled){background:var(--accent-soft);border-color:var(--accent-line);color:var(--accent)}");
    c.push(".nav-tool.sh svg{color:var(--blue)}.nav-tool.sh:hover:not(:disabled){background:var(--blue-soft);border-color:var(--blue-line);color:var(--blue)}");
    c.push(".nav-tool:disabled{opacity:.55;cursor:not-allowed}");

    // Right Shell
    c.push(".shell{flex:1;display:flex;flex-direction:column;min-width:0;height:100%}");
    c.push(".topbar{height:50px;min-height:50px;background:var(--surface);border-bottom:1px solid var(--line);padding:0 clamp(12px,1.8vw,22px);display:flex;align-items:center;gap:10px;flex-shrink:0}");
    c.push(".top-ico{width:28px;height:28px;border-radius:7px;background:var(--accent-soft);color:var(--accent);display:flex;align-items:center;justify-content:center;flex-shrink:0}.top-ico svg{width:16px;height:16px}");
    c.push(".top-title{font:700 14.5px/1 var(--sans);white-space:nowrap}");
    c.push(".search-wrap{flex:1;max-width:460px;min-width:150px;display:flex;align-items:center;gap:6px;background:var(--bg);border:1px solid var(--line);border-radius:8px;padding:3px 4px 3px 9px}");
    c.push(".search-wrap:focus-within{border-color:var(--accent);background:#fff}.search-wrap svg{width:14px;height:14px;color:var(--dim);flex-shrink:0}");
    c.push(".search-wrap input{flex:1;border:0;background:transparent;outline:none;font:12px/1.4 var(--mono);color:var(--ink);min-width:60px}");
    c.push(".grow{flex:1;min-width:0}");

    // Slide-down workspace edit bar
    c.push(".ws-edit{display:flex;align-items:center;gap:8px;padding:8px clamp(12px,1.8vw,22px);background:var(--surface-2);border-bottom:1px solid var(--line);flex-wrap:wrap;flex-shrink:0}");
    c.push(".ws-edit input{flex:1;min-width:220px;padding:6px 10px;border:1px solid var(--line);border-radius:7px;background:#fff;font:12px/1.4 var(--mono);color:var(--ink);outline:none}");
    c.push(".ws-edit input:focus{border-color:var(--accent)}");

    // Buttons & tags
    c.push(".btn{display:inline-flex;align-items:center;gap:5px;background:var(--bg);border:1px solid var(--line);color:var(--ink);font:600 12px/1.2 var(--mono);padding:6px 10px;border-radius:7px;cursor:pointer;white-space:nowrap;transition:background .12s,border-color .12s,color .12s}");
    c.push(".btn svg{width:14px;height:14px;flex-shrink:0}.btn:hover:not(:disabled){background:var(--surface-2);border-color:#b6c2ce}.btn:disabled{opacity:.55;cursor:not-allowed}");
    c.push(".btn.go{background:var(--accent);border-color:var(--accent);color:#fff}.btn.go:hover:not(:disabled){background:var(--accent-hover);border-color:var(--accent-hover)}");
    c.push(".btn.soft-go{background:var(--accent-soft);border-color:var(--accent-line);color:var(--accent)}.btn.soft-go:hover:not(:disabled){background:#c7f5d2}");
    c.push(".btn.warn{background:var(--warn-soft);border-color:var(--warn-line);color:var(--warn)}.btn.warn:hover:not(:disabled){background:#fff0a8}");
    c.push(".btn.del{background:var(--bad-soft);border-color:var(--bad-line);color:var(--bad)}.btn.del:hover:not(:disabled){background:#ffd8d5}");
    c.push(".btn.sm{padding:4px 8px;font-size:11px;border-radius:6px}.btn.sm svg{width:12px;height:12px}");
    c.push(".tag{display:inline-flex;align-items:center;gap:5px;font:600 11px/1.2 var(--mono);padding:3px 8px;border-radius:99px;border:1px solid var(--line);background:var(--bg);color:var(--muted);white-space:nowrap}");
    c.push(".tag.ok{color:var(--accent);border-color:var(--accent-line);background:var(--accent-soft)}");
    c.push(".tag.bad{color:var(--bad);border-color:var(--bad-line);background:var(--bad-soft)}");
    c.push(".tag.up{color:var(--warn);border-color:var(--warn-line);background:var(--warn-soft)}");
    c.push(".tag.blue{color:var(--blue);border-color:var(--blue-line);background:var(--blue-soft)}");
    c.push(".dot{width:7px;height:7px;border-radius:50%;background:currentColor}");

    // KPI strip
    c.push(".kpi-strip{display:grid;grid-template-columns:repeat(auto-fit,minmax(160px,1fr));gap:10px;padding:12px clamp(12px,1.8vw,22px) 10px;flex-shrink:0}");
    c.push(".kpi{background:var(--surface);border:1px solid var(--line);border-radius:var(--radius);padding:10px 13px;box-shadow:var(--shadow);display:flex;align-items:center;gap:11px;min-width:0}");
    c.push(".kpi.click{cursor:pointer;transition:border-color .12s,transform .08s}.kpi.click:hover{border-color:var(--accent-line);transform:translateY(-1px)}");
    c.push(".kpi-ico{width:34px;height:34px;border-radius:8px;display:flex;align-items:center;justify-content:center;flex-shrink:0}.kpi-ico svg{width:17px;height:17px}");
    c.push(".kpi-ico.ok{background:var(--accent-soft);color:var(--accent);border:1px solid var(--accent-line)}");
    c.push(".kpi-ico.warn{background:var(--warn-soft);color:var(--warn);border:1px solid var(--warn-line)}");
    c.push(".kpi-ico.bad{background:var(--bad-soft);color:var(--bad);border:1px solid var(--bad-line)}");
    c.push(".kpi-ico.blue{background:var(--blue-soft);color:var(--blue);border:1px solid var(--blue-line)}");
    c.push(".kpi-l{font:700 10px/1 var(--mono);text-transform:uppercase;letter-spacing:.06em;color:var(--dim)}");
    c.push(".kpi-v{font:700 15px/1.2 var(--mono);color:var(--ink);margin-top:2px}.kpi-v.ok{color:var(--accent)}.kpi-v.warn{color:var(--warn)}.kpi-v.bad{color:var(--bad)}");

    // Main split (list + inspector)
    c.push(".main{display:flex;flex:1;min-height:0;padding:0 clamp(12px,1.8vw,22px) 10px;gap:0}");
    c.push(".list-card{flex:1;min-width:0;background:var(--surface);border:1px solid var(--line);border-radius:var(--radius);box-shadow:var(--shadow);overflow-y:auto;display:flex;flex-direction:column}");
    c.push(".pkg-row{display:flex;align-items:center;gap:12px;padding:11px 15px;border-bottom:1px solid var(--line-soft);cursor:pointer;transition:background .1s}");
    c.push(".pkg-row:last-child{border-bottom:0}.pkg-row:hover{background:#f7fafc}.pkg-row.sel{background:var(--blue-soft)}");
    c.push(".pkg-ico{width:36px;height:36px;border-radius:9px;display:flex;align-items:center;justify-content:center;flex-shrink:0;overflow:hidden;background:var(--bg);border:1px solid var(--line);color:var(--muted)}");
    c.push(".pkg-ico.inst{background:var(--accent-soft);border-color:var(--accent-line);color:var(--accent)}");
    c.push(".pkg-ico.upd{background:var(--warn-soft);border-color:var(--warn-line);color:var(--warn)}");
    c.push(".pkg-ico.bad{background:var(--bad-soft);border-color:var(--bad-line);color:var(--bad)}");
    c.push(".pkg-ico.has-img{padding:0;background:#fff}.pkg-ico img.pkg-img{width:100%;height:100%;object-fit:cover;display:block}");
    c.push(".pkg-ico svg{width:17px;height:17px}");
    c.push(".pkg-info{flex:1;min-width:0}.pkg-head{display:flex;align-items:center;gap:7px;flex-wrap:wrap}");
    c.push(".pkg-nm{font:700 13.5px/1.2 var(--mono);color:var(--ink)}.pkg-ver{font:600 11.5px/1.2 var(--mono);color:var(--blue)}");
    c.push(".pkg-ds{font-size:12px;color:var(--muted);margin-top:2px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}");
    c.push(".pkg-act{display:flex;align-items:center;gap:6px;flex-shrink:0}");

    // Resizable inspector
    c.push(".vsplit{width:10px;cursor:ew-resize;flex-shrink:0;display:flex;align-items:center;justify-content:center}");
    c.push(".vsplit::after{content:'';width:2px;height:36px;border-radius:2px;background:var(--line)}");
    c.push(".side{width:clamp(260px,var(--sw,330px),44vw);flex-shrink:0;background:var(--surface);border:1px solid var(--line);border-radius:var(--radius);box-shadow:var(--shadow);overflow-y:auto;padding:16px}");
    c.push(".side-hero{display:flex;align-items:center;gap:12px;margin-bottom:10px}");
    c.push(".side-emblem{width:44px;height:44px;border-radius:11px;overflow:hidden;background:linear-gradient(135deg,#dafbe1,#bfeecb);border:1px solid var(--accent-line);color:var(--accent);display:flex;align-items:center;justify-content:center;flex-shrink:0}.side-emblem.has-img{padding:0;background:#fff}.side-emblem img.pkg-img{width:100%;height:100%;object-fit:cover;display:block}.side-emblem svg{width:22px;height:22px}.ico-fb{width:100%;height:100%;display:none;align-items:center;justify-content:center}");
    c.push(".side h2{margin:0;font:700 16px/1.15 var(--mono);color:var(--ink)}.side p{color:var(--muted);font-size:12.5px;line-height:1.45;margin:6px 0 12px}");
    c.push(".kv{display:flex;justify-content:space-between;gap:10px;padding:6px 0;border-bottom:1px solid var(--line-soft);font:11.5px var(--mono)}");
    c.push(".kv span:first-child{color:var(--dim)}.kv span:last-child{text-align:right;word-break:break-all}");
    c.push(".lnk{color:var(--blue);cursor:pointer;text-decoration:underline}");
    c.push(".portal-box{display:flex;align-items:flex-start;gap:7px;background:var(--bg);border:1px solid var(--line);border-radius:7px;padding:7px 9px;transition:border-color .12s,background .12s}");
    c.push(".portal-box:hover{border-color:var(--blue-line);background:var(--blue-soft)}");
    c.push(".portal-box svg{width:14px;height:14px;color:var(--blue);flex-shrink:0;margin-top:2px}");
    c.push(".portal-url{color:var(--blue);font:11.5px/1.4 var(--mono);word-break:break-all;text-decoration:underline;cursor:pointer}");
    c.push(".lbl{font:700 10px var(--mono);color:var(--dim);text-transform:uppercase;letter-spacing:.08em;margin:13px 0 6px}");
    c.push(".code{background:var(--bg);border:1px solid var(--line);border-radius:7px;padding:7px 9px;font:11.5px var(--mono);color:var(--blue);word-break:break-all}");
    c.push(".chips{display:flex;flex-wrap:wrap;gap:6px}");
    c.push(".empty{flex:1;display:flex;flex-direction:column;align-items:center;justify-content:center;gap:8px;padding:36px 20px;text-align:center;color:var(--dim);font:12.5px var(--sans)}");
    c.push(".empty svg{width:34px;height:34px;opacity:.45}");

    // Bottom console & CLI
    c.push(".splitter{height:6px;cursor:ns-resize;flex-shrink:0}");
    c.push(".log{flex-shrink:0;background:var(--surface);border-top:1px solid var(--line);display:flex;flex-direction:column}");
    c.push(".log-h{display:flex;align-items:center;gap:10px;padding:5px clamp(12px,1.8vw,22px);background:var(--surface-2);border-bottom:1px solid var(--line-soft);font:700 10.5px var(--mono);color:var(--muted);text-transform:uppercase;letter-spacing:.06em}");
    c.push(".log-h .busy{color:var(--warn);text-transform:none;letter-spacing:0}");
    c.push(".log-h a{cursor:pointer;color:var(--muted);text-decoration:none}.log-h a:hover{color:var(--ink)}");
    c.push("#log{flex:1;overflow-y:auto;padding:7px clamp(12px,1.8vw,22px);font:11.5px/1.45 var(--mono);background:#fafbfc}");
    c.push(".l{white-space:pre-wrap;color:var(--muted)}.l.c{color:var(--blue)}.l.ok{color:var(--accent)}.l.err{color:var(--bad)}.l.w{color:var(--warn)}");
    c.push(".cli{display:flex;gap:8px;align-items:center;padding:6px clamp(12px,1.8vw,22px);border-top:1px solid var(--line-soft);background:var(--surface)}");
    c.push(".cli span{color:var(--accent);font:700 12px var(--mono)}.cli input{flex:1;background:none;border:none;outline:none;color:var(--ink);font:12px var(--mono)}");

    // Instant Folder Browser Modal
    c.push(".modal-bg{position:fixed;inset:0;background:rgba(31,35,40,.42);display:flex;align-items:center;justify-content:center;padding:18px;z-index:50;backdrop-filter:blur(2px)}");
    c.push(".modal-card{width:min(780px,94vw);height:min(540px,86vh);background:var(--surface);border:1px solid var(--line);border-radius:12px;box-shadow:0 18px 48px rgba(31,35,40,.22);display:flex;flex-direction:column;overflow:hidden}");
    c.push(".modal-head{display:flex;align-items:center;gap:10px;padding:11px 16px;border-bottom:1px solid var(--line);background:var(--bg)}");
    c.push(".modal-head svg{width:17px;height:17px;color:var(--accent);flex-shrink:0}.modal-head h3{margin:0;font:700 14px/1.2 var(--sans)}");
    c.push(".modal-pathbar{display:flex;align-items:center;gap:6px;padding:8px 14px;border-bottom:1px solid var(--line-soft);background:var(--surface)}");
    c.push(".modal-crumbs{flex:1;display:flex;align-items:center;gap:4px;overflow-x:auto;white-space:nowrap}");
    c.push(".crumb-btn{border:1px solid transparent;background:var(--bg);color:var(--ink);border-radius:6px;padding:3px 7px;font:600 11.5px/1.2 var(--mono);cursor:pointer}");
    c.push(".crumb-btn:hover{border-color:var(--accent-line);background:var(--accent-soft);color:var(--accent)}");
    c.push(".crumb-sep{color:var(--dim);font-size:11px}");
    c.push(".modal-body{flex:1;display:grid;grid-template-columns:176px 1fr;min-height:0}");
    c.push(".modal-quick{border-right:1px solid var(--line-soft);background:var(--bg);padding:10px 8px;overflow-y:auto;display:flex;flex-direction:column;gap:3px}");
    c.push(".q-btn{display:flex;align-items:center;gap:7px;width:100%;text-align:left;padding:7px 9px;border:1px solid transparent;border-radius:7px;background:transparent;color:var(--ink);font:600 12px/1.2 var(--sans);cursor:pointer;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}");
    c.push(".q-btn svg{width:14px;height:14px;color:var(--muted);flex-shrink:0}.q-btn:hover{background:var(--surface);border-color:var(--line)}");
    c.push(".q-btn.active{background:var(--accent-soft);border-color:var(--accent-line);color:var(--accent)}.q-btn.active svg{color:var(--accent)}");
    c.push(".modal-list{padding:8px 10px;overflow-y:auto;display:flex;flex-direction:column;gap:3px}");
    c.push(".dir-row{display:flex;align-items:center;gap:9px;padding:7px 10px;border-radius:7px;border:1px solid transparent;cursor:pointer;font:500 12.5px/1.25 var(--sans);color:var(--ink)}");
    c.push(".dir-row:hover{background:var(--bg);border-color:var(--line-soft)}.dir-row svg{width:16px;height:16px;color:var(--accent);flex-shrink:0}");
    c.push(".dir-row .dn{flex:1;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}");
    c.push(".modal-new{display:flex;align-items:center;gap:6px;padding:7px 14px;border-top:1px solid var(--line-soft);background:var(--surface)}");
    c.push(".modal-new input{flex:1;padding:5px 9px;border:1px solid var(--line);border-radius:6px;font:12px/1.35 var(--mono);outline:none;color:var(--ink)}.modal-new input:focus{border-color:var(--accent)}");
    c.push(".modal-foot{display:flex;align-items:center;gap:8px;padding:10px 16px;border-top:1px solid var(--line);background:var(--bg)}");
    c.push(".modal-cur{flex:1;font:11.5px/1.3 var(--mono);color:var(--muted);overflow:hidden;text-overflow:ellipsis;white-space:nowrap}");

    // Responsive collapse for narrower windows
    c.push("@media (max-width:860px){nav{width:64px;min-width:64px;padding:10px 6px}.brand{justify-content:center;padding:4px 0 12px}.brand-text,.nav-sep,.nav-badge,.nav-ws{display:none}.nav-btn,.nav-tool{justify-content:center;padding:9px 6px;font-size:0;gap:0}.side{width:250px}}");
    c.push("</style>");
    return c.join("");
}

// ---------------------------------------------------------------------------
// rendering
// ---------------------------------------------------------------------------
fn log_html() -> string {
    let out = list();
    let n = len(g_log);
    let start = 0;
    if n > 200 {
        start = n - 200;
    }
    let i = start;
    while i < n {
        let line = string(g_log[i]);
        let cls = "l";
        if line.starts_with("$ ") {
            cls = "l c";
        } elif line.starts_with("[ok]") {
            cls = "l ok";
        } elif line.starts_with("[err]") {
            cls = "l err";
        } elif line.starts_with("[warn]") {
            cls = "l w";
        }
        out.push("<div class=\"" + cls + "\">" + esc(line) + "</div>");
        i += 1;
    }
    return out.join("");
}

fn row_status_tag(r: map) -> string {
    if len(string(r["installed"])) == 0 {
        return "";
    }
    let st = string(r["status"]);
    if st == "tampered" {
        return "<span class=\"tag bad\">TAMPERED</span>";
    }
    if st == "missing" {
        return "<span class=\"tag up\">Missing</span>";
    }
    if bool(r["update"]) {
        return "<span class=\"tag up\">→ " + esc(string(r["latest"])) + "</span>";
    }
    if bool(r["local"]) {
        return "<span class=\"tag blue\">Local</span>";
    }
    return "<span class=\"tag ok\">Installed</span>";
}

fn row_action(r: map) -> string {
    let name = string(r["name"]);
    if len(string(r["installed"])) == 0 {
        return ibtn(ICO_DL, "Install", "add:" + name, "soft-go sm");
    }
    let parts = list();
    let st = string(r["status"]);
    if st == "missing" or st == "tampered" {
        parts.push(ibtn(ICO_REFRESH, "Repair", "install", "warn sm"));
    } elif bool(r["update"]) {
        parts.push(ibtn(ICO_UP, "Update", "update:" + name, "warn sm"));
    }
    parts.push(ibtn(ICO_TRASH, "Remove", "remove:" + name, "del sm"));
    return parts.join("");
}

/// Render a package icon box: uses the developer's cached raster icon if
/// available, otherwise falls back identically to the default ICO_PKG icon.
fn render_pkg_icon(name: string, icls: string) -> string {
    if g_icon_cache.has(name) {
        let uri = string(g_icon_cache[name]);
        if len(uri) > 0 {
            return "<div class=\"" + icls + " has-img\"><img class=\"pkg-img\" src=\"" + esc(uri) + "\" alt=\"\" onerror=\"this.style.display='none';this.nextElementSibling.style.display='flex';this.parentNode.classList.remove('has-img')\" /><span class=\"ico-fb\">" + ICO_PKG + "</span></div>";
        }
    }
    return "<div class=\"" + icls + "\">" + ICO_PKG + "</div>";
}

fn render_detail() -> string {
    if len(g_selected) == 0 {
        return "<div class=\"side\" style=\"display:flex\"><div class=\"empty\">" + ICO_PKG + "<div>Select a package</div></div></div>";
    }
    let d = g_detail;
    let out = list();
    out.push("<div class=\"side\">");
    out.push("<div class=\"side-hero\">" + render_pkg_icon(g_selected, "side-emblem") + "<div><h2>" + esc(g_selected) + "</h2>");
    let latest = m_str(d, "latest", "");
    let inst = m_str(d, "installed", "");
    if len(inst) > 0 {
        out.push("<span class=\"tag ok\">v" + esc(inst) + "</span>");
    } elif len(latest) > 0 {
        out.push("<span class=\"tag blue\">v" + esc(latest) + "</span>");
    }
    out.push("</div></div>");

    if not d.has("name") or string(d["name"]) != g_selected {
        out.push("<p>Loading…</p></div>");
        return out.join("");
    }
    let desc = m_str(d, "description", "");
    if len(desc) > 0 {
        out.push("<p>" + esc(desc) + "</p>");
    }
    let acts = list();
    if len(inst) == 0 {
        if len(latest) > 0 {
            acts.push(ibtn(ICO_DL, "Install " + latest, "add:" + g_selected, "go"));
        } else {
            acts.push(ibtn(ICO_DL, "Install", "add:" + g_selected, "go"));
        }
    } else {
        if len(latest) > 0 and semver.cmp_versions(latest, inst) > 0 {
            acts.push(ibtn(ICO_UP, "Update " + latest, "update:" + g_selected, "warn"));
        }
        acts.push(ibtn(ICO_REFRESH, "Reinstall", "add:" + g_selected + "==" + inst, ""));
        acts.push(ibtn(ICO_TRASH, "Remove", "remove:" + g_selected, "del"));
    }
    out.push("<div class=\"chips\">" + acts.join("") + "</div>");

    out.push("<div class=\"lbl\">Details</div>");
    if d.has("loading") and bool(d["loading"]) {
        out.push("<p style=\"font-size:12px;color:var(--dim)\">Fetching signature &amp; version history…</p>");
    }
    out.push("<div class=\"kv\"><span>Installed</span><span>" + esc(m_str(d, "installed", "—")) + "</span></div>");
    out.push("<div class=\"kv\"><span>Latest</span><span>" + esc(m_str(d, "latest", "—")) + "</span></div>");
    out.push("<div class=\"kv\"><span>License</span><span>" + esc(m_str(d, "license", "—")) + "</span></div>");
    out.push("<div class=\"kv\"><span>Targets</span><span>" + esc(m_str(d, "targets", "—")) + "</span></div>");
    out.push("<div class=\"kv\"><span>Author</span><span>" + esc(m_str(d, "published_by", "—")) + "</span></div>");
    out.push("<div class=\"kv\"><span>Signature</span><span>" + esc(m_str(d, "signature", "—")) + "</span></div>");
    let bins = m_str(d, "bins", "");
    if len(bins) > 0 {
        out.push("<div class=\"kv\"><span>Commands</span><span>" + esc(bins) + "</span></div>");
    }
    let repo = m_str(d, "repo", "");
    if len(repo) > 0 {
        out.push("<div class=\"kv\"><span>Source</span><span><a class=\"lnk\" onclick=\"" + emit_cmd("open-src") + "\">GitHub</a></span></div>");
    }

    let portal_ver = inst;
    if len(portal_ver) == 0 {
        portal_ver = latest;
    }
    let portal_url = portal_pkg_url(g_selected, portal_ver);
    out.push("<div class=\"lbl\">Full Info</div>");
    out.push("<div class=\"portal-box\">" + ICO_GLOBE + "<a class=\"portal-url\" title=\"Open full package page in browser\" onclick=\"" + emit_cmd("open-portal") + "\">" + esc(portal_url) + "</a></div>");

    out.push("<div class=\"lbl\">Import</div>");
    out.push("<div class=\"code\">import \"" + esc(g_selected) + "/lib\" as " + esc(g_selected.replace("-", "_")) + ";</div>");

    out.push("<div class=\"lbl\">Versions</div><div class=\"chips\">");
    if d.has("versions") {
        let vs = d["versions"];
        let i = len(vs) - 1;
        while i >= 0 {
            let v = string(vs[i]);
            let vcls = "sm";
            if v == inst {
                vcls = "soft-go sm";
            }
            out.push(btn(v, "add:" + g_selected + "==" + v, vcls));
            i -= 1;
        }
    }
    out.push("</div>");

    out.push("<div class=\"lbl\">SHA-256</div><div class=\"code\">" + esc(m_str(d, "tree_sha256", "—")) + "</div>");
    out.push("</div>");
    return out.join("");
}

fn nav_filter_btn(id: string, ico: string, label: string, count: int, badge_cls: string) -> string {
    let cls = "nav-btn";
    if g_filter == id {
        cls = "nav-btn on";
    }
    return "<button class=\"" + cls + "\" title=\"" + esc(label) + "\" onclick=\"" + emit_cmd("filter:" + id) + "\">"
        + ico + esc(label) + "<span class=\"nav-badge " + badge_cls + "\">" + string(count) + "</span></button>";
}

fn render_ws_edit_bar() -> string {
    if g_bar_mode != "open" and g_bar_mode != "new" {
        return "";
    }
    let ph = "Folder path with spider.toml…";
    let action_label = "Open";
    let submit_op = "open-path";
    if g_bar_mode == "new" {
        ph = "New project folder path…";
        action_label = "Create";
        submit_op = "new-path";
    }
    let out = list();
    out.push("<div class=\"ws-edit\">");
    out.push("<input id=\"wsinp\" value=\"" + esc(g_path_draft) + "\" placeholder=\"" + ph + "\" onkeydown=\"if(event.key==='Enter'){window.spid3r.emit('input-value',JSON.stringify({op:'" + submit_op + "',value:this.value}))}\" />");
    out.push(ibtn_always(ICO_FOLDER, "Browse", "browse-dir", "sm"));
    out.push("<button class=\"btn go sm\" onclick=\"var el=document.getElementById('wsinp');window.spid3r.emit('input-value',JSON.stringify({op:'" + submit_op + "',value:el?el.value:''}))\">" + action_label + "</button>");
    out.push(ibtn_always("", "Cancel", "cancel-bar", "sm"));
    out.push("</div>");
    return out.join("");
}

fn render_browse_modal() -> string {
    if not g_browse_open {
        return "";
    }
    let out = list();
    let title = "Choose Project Folder";
    if g_bar_mode == "new" {
        title = "Choose Folder for New Project";
    }
    out.push("<div class=\"modal-bg\" onclick=\"if(event.target===this){" + emit_cmd("browse-close") + "}\">");
    out.push("<div class=\"modal-card\">");
    out.push("<div class=\"modal-head\">" + ICO_FOLDER + "<h3>" + title + "</h3><div class=\"grow\"></div>" + ibtn_always("", "Close", "browse-close", "sm") + "</div>");

    // Pathbar with Up + clickable breadcrumbs
    let par = browse_parent(g_browse_dir);
    out.push("<div class=\"modal-pathbar\">");
    if len(par) > 0 {
        out.push("<button class=\"btn sm\" onclick=\"" + emit_cmd("browse-go:" + par) + "\">↑ Up</button>");
    } else {
        out.push("<button class=\"btn sm\" disabled>↑ Up</button>");
    }
    out.push("<div class=\"modal-crumbs\">");
    let parts = g_browse_dir.split("/");
    let acc = "";
    let is_win = len(g_browse_dir) >= 2 and g_browse_dir.slice(1, 2) == ":";
    if not is_win {
        out.push("<button class=\"crumb-btn\" onclick=\"" + emit_cmd("browse-go:/") + "\">/</button>");
        acc = "/";
    }
    let pi = 0;
    let first = true;
    while pi < len(parts) {
        let seg = string(parts[pi]);
        if len(seg) > 0 {
            if is_win and first {
                acc = seg + "/";
            } elif acc == "/" {
                acc = "/" + seg;
            } elif acc.ends_with("/") {
                acc = acc + seg;
            } else {
                acc = acc + "/" + seg;
            }
            if not first or not is_win {
                out.push("<span class=\"crumb-sep\">›</span>");
            }
            out.push("<button class=\"crumb-btn\" onclick=\"" + emit_cmd("browse-go:" + acc) + "\">" + esc(seg) + "</button>");
            first = false;
        }
        pi += 1;
    }
    out.push("</div></div>");

    // Body: Quick Access + Subfolders
    out.push("<div class=\"modal-body\">");
    out.push("<div class=\"modal-quick\">");
    let qi = 0;
    while qi < len(g_browse_quick) {
        let q = g_browse_quick[qi];
        let qp = string(q["path"]);
        let qcls = "q-btn";
        if qp.lower() == g_browse_dir.lower() {
            qcls = "q-btn active";
        }
        out.push("<button class=\"" + qcls + "\" title=\"" + esc(qp) + "\" onclick=\"" + emit_cmd("browse-go:" + qp) + "\">" + ICO_FOLDER + "<span>" + esc(string(q["label"])) + "</span></button>");
        qi += 1;
    }
    out.push("</div>");

    out.push("<div class=\"modal-list\">");
    if len(g_browse_err) > 0 {
        out.push("<div class=\"empty\"><div>" + esc(g_browse_err) + "</div></div>");
    } elif len(g_browse_dirs) == 0 {
        out.push("<div class=\"empty\">" + ICO_FOLDER + "<div>No subfolders here. Click <b>Select Folder</b> or create one below.</div></div>");
    } else {
        let di = 0;
        while di < len(g_browse_dirs) {
            let d = g_browse_dirs[di];
            let dpath = string(d["path"]);
            out.push("<div class=\"dir-row\" onclick=\"" + emit_cmd("browse-go:" + dpath) + "\">" + ICO_FOLDER + "<span class=\"dn\">" + esc(string(d["name"])) + "</span>");
            if bool(d["proj"]) {
                out.push("<span class=\"tag ok\">spider.toml</span>");
            }
            out.push("</div>");
            di += 1;
        }
    }
    out.push("</div></div>");

    // Inline New Folder row
    out.push("<div class=\"modal-new\">");
    out.push("<input id=\"mkfolder-inp\" placeholder=\"Create subfolder here…\" onkeydown=\"if(event.key==='Enter'){window.spid3r.emit('input-value',JSON.stringify({op:'browse-mkdir',value:this.value}))}\" />");
    out.push("<button class=\"btn sm\" onclick=\"var el=document.getElementById('mkfolder-inp');window.spid3r.emit('input-value',JSON.stringify({op:'browse-mkdir',value:el?el.value:''}))\">" + ICO_PLUS + "New Folder</button>");
    out.push("</div>");

    // Footer
    let cur_proj = file_exists(g_browse_dir + "/spider.toml");
    let sel_lbl = "Select Folder";
    if g_bar_mode == "open" and cur_proj {
        sel_lbl = "Open Project";
    }
    out.push("<div class=\"modal-foot\">");
    out.push("<span class=\"modal-cur\" title=\"" + esc(g_browse_dir) + "\">" + esc(g_browse_dir) + "</span>");
    if cur_proj {
        out.push("<span class=\"tag ok\">spider.toml</span>");
    }
    out.push(ibtn_always("", "Cancel", "browse-close", "sm"));
    out.push(ibtn_always(ICO_CHECK, sel_lbl, "browse-select", "go sm"));
    out.push("</div></div></div>");
    return out.join("");
}

fn refresh_browse_modal() {
    gui_eval(js_html("browse-overlay", render_browse_modal()));
}

fn shell_html() -> string {
    let rows = build_rows();
    let n_all = len(rows);
    let n_inst = 0;
    let n_upd = 0;
    let n_bad = 0;
    let i = 0;
    while i < n_all {
        let r = rows[i];
        if len(string(r["installed"])) > 0 {
            n_inst += 1;
            if bool(r["update"]) {
                n_upd += 1;
            }
            let st = string(r["status"]);
            if st == "tampered" or st == "missing" {
                n_bad += 1;
            }
        }
        i += 1;
    }

    let q = g_query.trim().lower();
    let body = list();
    let shown = 0;
    let j = 0;
    while j < n_all {
        let r = rows[j];
        let name = string(r["name"]);
        let installed = len(string(r["installed"])) > 0;
        let keep = true;
        if g_filter == "installed" and not installed {
            keep = false;
        }
        if g_filter == "updates" and not bool(r["update"]) {
            keep = false;
        }
        if keep and len(q) > 0 {
            if not name.lower().contains(q) and not string(r["desc"]).lower().contains(q) {
                keep = false;
            }
        }
        if keep {
            shown += 1;
            let rcls = "pkg-row";
            if name == g_selected {
                rcls = "pkg-row sel";
            }
            let icls = "pkg-ico";
            let st = string(r["status"]);
            if st == "tampered" or st == "missing" {
                icls = "pkg-ico bad";
            } elif bool(r["update"]) {
                icls = "pkg-ico upd";
            } elif installed {
                icls = "pkg-ico inst";
            }
            let ver = string(r["latest"]);
            if installed {
                ver = string(r["installed"]);
            }
            let desc = string(r["desc"]);
            body.push("<div class=\"" + rcls + "\" data-pkg=\"" + esc(name) + "\" data-name=\"" + esc(name.lower()) + "\" data-desc=\"" + esc(desc.lower()) + "\" onclick=\"" + emit_cmd("inspect:" + name) + "\">");
            body.push(render_pkg_icon(name, icls));
            body.push("<div class=\"pkg-info\"><div class=\"pkg-head\"><span class=\"pkg-nm\">" + esc(name) + "</span>");
            if len(ver) > 0 {
                body.push("<span class=\"pkg-ver\">v" + esc(ver) + "</span>");
            }
            body.push(row_status_tag(r) + "</div>");
            if len(desc) > 0 {
                body.push("<div class=\"pkg-ds\">" + esc(desc) + "</div>");
            }
            body.push("</div><div class=\"pkg-act\">" + row_action(r) + "</div></div>");
        }
        j += 1;
    }

    let out = list();
    out.push(get_css());
    if g_busy {
        out.push("<div class=\"working\"></div>");
    }
    out.push("<div class=\"app\">");

    // ---- Sidebar ----
    out.push("<nav>");
    out.push("<div class=\"brand\"><div class=\"brand-mark\">" + ICO_PKG + "</div><div class=\"brand-text\"><strong>spkm</strong><small>v" + esc(util.SPKM_VERSION) + " · Packages</small></div></div>");
    out.push("<div class=\"nav-sep\">Browse</div>");
    out.push(nav_filter_btn("all", ICO_GRID, "All Packages", n_all, ""));
    let inst_b = "";
    if n_inst > 0 {
        inst_b = "ok";
    }
    out.push(nav_filter_btn("installed", ICO_CHECK, "Installed", n_inst, inst_b));
    let upd_b = "";
    if n_upd > 0 {
        upd_b = "warn";
    }
    out.push(nav_filter_btn("updates", ICO_UP, "Updates", n_upd, upd_b));

    out.push("<div class=\"nav-sep\">Workspace</div>");
    let ws_name = "Global";
    if not g_is_global and len(g_proj) > 0 {
        ws_name = g_proj;
    }
    out.push("<div class=\"nav-ws\"><div class=\"nav-ws-top\">" + ICO_FOLDER + "<span>" + esc(ws_name) + "</span></div>");
    out.push("<div class=\"nav-ws-path\" title=\"" + esc(g_root) + "\">" + esc(g_root) + "</div>");
    out.push("<div class=\"nav-ws-acts\">");
    out.push(ibtn_always(ICO_FOLDER, "Open", "mode-open", "sm"));
    out.push(ibtn_always(ICO_PLUS, "New", "mode-new", "sm"));
    if not g_is_global {
        out.push(ibtn_always(ICO_GLOBE, "Global", "use-global", "sm"));
    }
    out.push("</div></div>");

    let dis = "";
    if g_busy {
        dis = " disabled";
    }
    out.push("<div class=\"nav-tools\"><div class=\"nav-sep\" style=\"padding-top:0\">Actions</div>");
    out.push("<button class=\"nav-tool\"" + dis + " title=\"Update all installed packages\" onclick=\"" + emit_cmd("update") + "\">" + ICO_UP + "Update All</button>");
    out.push("<button class=\"nav-tool\"" + dis + " title=\"Verify & audit packages\" onclick=\"" + emit_cmd("audit") + "\">" + ICO_SHIELD + "Audit</button>");
    out.push("<button class=\"nav-tool\"" + dis + " title=\"Run spkm doctor\" onclick=\"" + emit_cmd("doctor") + "\">" + ICO_PULSE + "Doctor</button>");
    out.push("<button class=\"nav-tool sh\" title=\"Open Spid3r Shell\" onclick=\"" + emit_cmd("open-shell") + "\">" + ICO_SHELL + "Spid3r Shell</button>");
    out.push("</div></nav>");

    // ---- Main Shell ----
    out.push("<div class=\"shell\">");

    // Topbar
    let top_title = "All Packages";
    let top_ico = ICO_GRID;
    if g_filter == "installed" {
        top_title = "Installed";
        top_ico = ICO_CHECK;
    } elif g_filter == "updates" {
        top_title = "Updates";
        top_ico = ICO_UP;
    }
    out.push("<header class=\"topbar\">");
    out.push("<div class=\"top-ico\">" + top_ico + "</div><span class=\"top-title\">" + top_title + "</span>");
    out.push("<div class=\"search-wrap\">" + ICO_SEARCH + "<input id=\"q\" value=\"" + esc(g_query) + "\" placeholder=\"Search or enter package name…\" oninput=\"if(window._spkmFilter)window._spkmFilter(this.value)\" onkeydown=\"if(event.key==='Enter'){window.spid3r.emit('input-value',JSON.stringify({op:'add-input',value:this.value}))}\" />");
    out.push("<button class=\"btn go sm\"" + dis + " onclick=\"var el=document.getElementById('q');window.spid3r.emit('input-value',JSON.stringify({op:'add-input',value:el?el.value:''}))\">" + ICO_PLUS + "Install</button></div>");
    out.push("<div class=\"grow\"></div>");
    out.push(ibtn(ICO_REFRESH, "Refresh", "sync", "sm"));
    if g_net_state == "rate_limited" {
        out.push("<span class=\"tag warn\" title=\"" + esc(g_net_note) + "\"><span class=\"dot\"></span>Rate-Limited · Cached</span>");
    } elif g_net_state == "offline" {
        let olbl = "Offline";
        if g_catalog_loaded and len(g_catalog) > 0 {
            olbl = "Offline · Cached";
        }
        out.push("<span class=\"tag warn\" title=\"" + esc(g_net_note) + "\"><span class=\"dot\"></span>" + olbl + "</span>");
    } elif g_net_state == "mirror" {
        out.push("<span class=\"tag blue\" title=\"" + esc(g_net_note) + "\"><span class=\"dot\"></span>Mirror</span>");
    } elif g_net_state == "cached" {
        out.push("<span class=\"tag blue\" title=\"Showing cached index while refreshing…\"><span class=\"dot\"></span>Cached</span>");
    }
    let sig = "Unverified";
    let sig_cls = "tag up";
    if g_trust_len == 64 {
        sig = "Signed";
        sig_cls = "tag ok";
    } elif not g_client_open {
        sig = "Offline";
        sig_cls = "tag up";
    }
    out.push("<span class=\"" + sig_cls + "\" title=\"" + esc(g_reg_name) + "\"><span class=\"dot\"></span>" + sig + "</span>");
    out.push("</header>");

    // Optional workspace editor bar
    out.push(render_ws_edit_bar());

    // Compact 4-KPI Strip
    let int_cls = "ok";
    let int_val = "Verified";
    if n_bad > 0 {
        int_cls = "bad";
        int_val = string(n_bad) + " Repair";
    } elif n_inst == 0 {
        int_cls = "blue";
        int_val = "Clean";
    }
    let upd_cls = "ok";
    if n_upd > 0 {
        upd_cls = "warn";
    }
    out.push("<div class=\"kpi-strip\">");
    out.push("<div class=\"kpi click\" onclick=\"" + emit_cmd("filter:installed") + "\"><div class=\"kpi-ico ok\">" + ICO_PKG + "</div><div><div class=\"kpi-l\">Installed</div><div class=\"kpi-v ok\">" + string(n_inst) + "</div></div></div>");
    out.push("<div class=\"kpi click\" onclick=\"" + emit_cmd("filter:updates") + "\"><div class=\"kpi-ico " + upd_cls + "\">" + ICO_UP + "</div><div><div class=\"kpi-l\">Updates</div><div class=\"kpi-v " + upd_cls + "\">" + string(n_upd) + "</div></div></div>");
    out.push("<div class=\"kpi click\" onclick=\"" + emit_cmd("verify") + "\"><div class=\"kpi-ico " + int_cls + "\">" + ICO_SHIELD + "</div><div><div class=\"kpi-l\">Integrity</div><div class=\"kpi-v " + int_cls + "\">" + int_val + "</div></div></div>");
    out.push("<div class=\"kpi click\" onclick=\"" + emit_cmd("filter:all") + "\"><div class=\"kpi-ico blue\">" + ICO_GLOBE + "</div><div><div class=\"kpi-l\">Registry</div><div class=\"kpi-v\">" + string(len(g_catalog)) + "</div></div></div>");
    out.push("</div>");

    // Fluid list + resizable inspector
    out.push("<div class=\"main\" style=\"--sw:" + string(g_side_w) + "px\"><div class=\"list-card\">");
    if not g_catalog_loaded and n_all == 0 {
        out.push("<div class=\"empty\">" + ICO_GLOBE + "<div>Loading registry…</div></div>");
    } elif shown == 0 {
        out.push("<div class=\"empty\">" + ICO_SEARCH + "<div>No matching packages</div></div>");
    } else {
        out.push(body.join(""));
        out.push("<div id=\"search-empty\" class=\"empty\" style=\"display:none\">" + ICO_SEARCH + "<div>No matching packages</div></div>");
    }
    out.push("</div><div id=\"vsplit\" class=\"vsplit\" title=\"Drag to resize\"></div><div id=\"side-wrap\" style=\"display:flex;flex-shrink:0\">" + render_detail() + "</div></div>");

    // Bottom console & CLI
    let busy = "";
    if g_busy {
        busy = "Working: " + g_busy_label + "…";
    }
    let log_style = "height:" + string(g_log_h) + "px";
    let toggle_lbl = "Hide";
    if not g_log_open {
        log_style = "height:auto";
        toggle_lbl = "Show";
    }
    out.push("<div id=\"splitter\" class=\"splitter\" title=\"Drag to resize\"></div>");
    out.push("<div class=\"log\" style=\"" + log_style + "\"><div class=\"log-h\"><span>Console</span><span id=\"busy\" class=\"busy\">" + esc(busy) + "</span><div class=\"grow\"></div>");
    out.push("<a onclick=\"" + emit_cmd("tree") + "\">Tree</a>");
    out.push("<a onclick=\"" + emit_cmd("verify") + "\">Check</a>");
    out.push("<a onclick=\"" + emit_cmd("clear-log") + "\">Clear</a>");
    out.push("<a onclick=\"" + emit_cmd("toggle-log") + "\">" + toggle_lbl + "</a></div>");
    if g_log_open {
        out.push("<div id=\"log\">" + log_html() + "</div>");
    }
    out.push("<div class=\"cli\"><span>$ spkm</span><input id=\"cliinp\" placeholder=\"install nettools · update · remove nettools · open <dir> · help\" onkeydown=\"if(event.key==='Enter'){var v=this.value;this.value='';window.spid3r.emit('cli-line',v)}\" /></div>");
    out.push("</div></div></div><div id=\"browse-overlay\">" + render_browse_modal() + "</div>");
    return out.join("");
}

fn scroll_log() {
    gui_eval("var el=document.getElementById('log');if(el){el.scrollTop=el.scrollHeight;}");
}

fn refresh_page() {
    gui_set_html(shell_html());
    gui_eval("if(window._spkmQuery){var q=document.getElementById('q');if(q&&!q.value){q.value=window._spkmQuery;}if(window._spkmFilter){window._spkmFilter(window._spkmQuery);}}");
    scroll_log();
}

fn refresh_detail_only() {
    gui_eval(js_html("side-wrap", render_detail())
        + "document.querySelectorAll('.pkg-row').forEach(function(r){r.classList.toggle('sel',r.getAttribute('data-pkg')==='" + js_str(g_selected) + "');});");
}

fn refresh_log() {
    gui_eval(js_html("log", log_html()));
    scroll_log();
}

// ---------------------------------------------------------------------------
// worker operations (return structured maps over g_results; thread-safe)
// ---------------------------------------------------------------------------
fn load_project() -> string {
    g_proj = "";
    if len(g_root) == 0 {
        return "no workspace selected";
    }
    let m = manifest.load(g_root + "/spider.toml");
    if m.is_ok() {
        g_proj = string(m.unwrap()["name"]);
        return "";
    }
    return string(m.unwrap_err());
}

fn is_toolchain_dir(dir: string) -> bool {
    let self_exe = exe_path().unwrap_or("");
    if len(self_exe) == 0 {
        return false;
    }
    let bin_dir = norm_dir_path(dirname(self_exe)).lower();
    let cand = norm_dir_path(dir).lower();
    return len(bin_dir) > 0 and cand == bin_dir;
}

fn pins_except(root: string, exclude: map) -> map {
    let pins = map();
    let pkgs = lock_packages_for(root);
    let i = 0;
    while i < len(pkgs) {
        let n = string(pkgs[i]["name"]);
        if not exclude.has(n) {
            pins.set(n, string(pkgs[i]["version"]));
        }
        i += 1;
    }
    return pins;
}

fn do_install_in(client: map, root: string, pins: map, label: string) -> map {
    let m = manifest.load(root + "/spider.toml");
    if m.is_err() {
        return map("op", label, "ok", false, "error", string(m.unwrap_err()));
    }
    let res = resolver.resolve_in(client, root, m.unwrap()["deps"], pins);
    if res.is_err() {
        return map("op", label, "ok", false, "error", string(res.unwrap_err()));
    }
    let inst = installer.install(client, root, res.unwrap());
    if inst.is_err() {
        return map("op", label, "ok", false, "error", string(inst.unwrap_err()));
    }
    let cap = inst.unwrap();
    return map(
        "op", label, "ok", true,
        "text", string(int(cap["added"])) + " added, " + string(int(cap["updated"])) + " updated, "
            + string(int(cap["unchanged"])) + " unchanged, " + string(int(cap["removed"])) + " removed"
    );
}

fn run_op(client: map, client_open: bool, root: string, catalog_snap: list, op: string, arg: string) -> map {
    if op == "scan-vendor" {
        return map("op", "scan-vendor", "ok", true, "silent", true, "vendor_status", scan_vendor_statuses(root));
    }

    let c = client;
    let opened_now = false;
    let trust_len = 0;
    let reg_name = "";

    if op == "boot" or not client_open {
        let ores = registry.open(map());
        if ores.is_err() {
            let vstat = scan_vendor_statuses(root);
            return map("op", "registry", "ok", false, "error", string(ores.unwrap_err()), "vendor_status", vstat);
        }
        c = ores.unwrap();
        opened_now = true;
        trust_len = len(string(c["trust_pk"]));
        let info = registry.info(c);
        if info.is_ok() {
            reg_name = string(info.unwrap()["name"]);
        }
    }

    if op == "boot" or op == "sync" {
        let vstat = scan_vendor_statuses(root);
        let force_ref = op == "sync";
        if force_ref {
            cachemod.reset_session_refresh();
        }
        let res = registry.catalog_with_meta(c, force_ref);
        if res.is_err() {
            let emsg = string(res.unwrap_err());
            let estate = util.o_str(c, "net_state", "offline");
            let out = map(
                "op", "registry", "ok", false, "error", emsg,
                "vendor_status", vstat,
                "net_state", estate,
                "net_note", emsg
            );
            if opened_now {
                out.set("client", c);
                out.set("trust_len", trust_len);
                out.set("reg_name", reg_name);
            }
            return out;
        }
        let meta = res.unwrap();
        let cat = meta["items"];
        let nstate = util.o_str(meta, "net_state", "online");
        let nnote = util.o_str(meta, "reason", "");
        if nstate == "mirror" {
            nnote = "Active mirror: " + util.o_str(meta, "active_base", "");
        }
        // Fetch/load verified same-origin icons for packages that declare one
        let icons = map();
        let ii = 0;
        while ii < len(cat) {
            let p = cat[ii];
            let icon_rel = util.o_str(p, "icon", "");
            if len(icon_rel) > 0 {
                let uri = registry.fetch_icon(c, icon_rel);
                if len(uri) > 0 {
                    icons.set(string(p["name"]), uri);
                }
            }
            ii += 1;
        }
        let status_txt = string(len(cat)) + " package(s) loaded";
        if util.o_bool(meta, "stale", false) {
            if nstate == "rate_limited" {
                status_txt = status_txt + " (rate-limited — showing cached catalog)";
            } else {
                status_txt = status_txt + " (offline — showing cached catalog)";
            }
        } elif nstate == "mirror" {
            status_txt = status_txt + " (via mirror " + util.o_str(meta, "active_base", "") + ")";
        }
        let out = map(
            "op", "registry", "ok", true,
            "text", status_txt,
            "catalog", cat,
            "icons", icons,
            "net_state", nstate,
            "net_note", nnote,
            "vendor_status", vstat
        );
        if opened_now {
            out.set("client", c);
            out.set("trust_len", trust_len);
            out.set("reg_name", reg_name);
        }
        return out;
    }

    let res = run_op_with_client(c, root, catalog_snap, op, arg);
    if opened_now {
        res.set("client", c);
        res.set("trust_len", trust_len);
        res.set("reg_name", reg_name);
    }
    if op == "add" or op == "remove" or op == "install" or op == "install-frozen" or op == "update" or op == "verify" or op == "audit" {
        res.set("vendor_status", scan_vendor_statuses(root));
    }
    return res;
}

fn run_op_with_client(client: map, root: string, catalog_snap: list, op: string, arg: string) -> map {
    if op == "inspect" {
        let name = string(arg).trim();
        let res = catalogmod.show(client, root, name);
        if res.is_err() {
            return map("op", "show", "ok", false, "error", string(res.unwrap_err()));
        }
        let info = res.unwrap();
        let ver = m_str(info, "latest", "");
        if len(ver) == 0 {
            let vs = info["versions"];
            if len(vs) > 0 {
                ver = string(vs[len(vs) - 1]);
            }
        }
        let rich = map(
            "name", name, "latest", ver,
            "installed", m_str(info, "installed", ""),
            "license", m_str(info, "license", ""),
            "description", m_str(info, "description", ""),
            "versions", info["versions"],
            "targets", info["targets"].join(", ")
        );
        if len(ver) > 0 {
            let rel = registry.release_info(client, name, ver);
            if rel.is_ok() {
                rich.set("published_by", m_str(rel.unwrap(), "published_by", ""));
                rich.set("signature", m_str(rel.unwrap(), "signature", ""));
                rich.set("repo", m_str(rel.unwrap(), "source_repo", ""));
            }
            let th = registry.tree_hash_value(client, name, ver);
            if th.is_ok() {
                rich.set("tree_sha256", m_str(th.unwrap(), "tree_sha256", ""));
            }
            let mt = registry.manifest_text(client, name, ver);
            if mt.is_ok() {
                let pm = manifest.parse_text(string(mt.unwrap()), name + " " + ver);
                if pm.is_ok() {
                    let bkeys = pm.unwrap()["bins"].keys();
                    bkeys.sort();
                    rich.set("bins", bkeys.join(", "));
                }
            }
        }
        return map("op", "show", "ok", true, "text", name + " " + ver, "selected", name, "detail", rich);
    }

    if op == "add" {
        let spec = string(arg).trim();
        let parts = util.split_pkg_spec(spec);
        let name = string(parts["name"]);
        let req = string(parts["req"]);
        if not manifest.valid_pkg_name(name) {
            return map("op", "add", "ok", false, "error", "invalid package name: '" + name + "'");
        }
        if len(req) == 0 {
            let pick = registry.pick_version(client, name, "*");
            if pick.is_err() {
                return map("op", "add", "ok", false, "error", string(pick.unwrap_err()));
            }
            req = "^" + string(pick.unwrap());
        }
        let text_res = util.read_text(root + "/spider.toml");
        if text_res.is_err() {
            return map("op", "add", "ok", false, "error", string(text_res.unwrap_err()));
        }
        let orig = string(text_res.unwrap());
        let w = util.write_text(root + "/spider.toml", manifest.set_dependency(orig, name, req));
        if w.is_err() {
            return map("op", "add", "ok", false, "error", string(w.unwrap_err()));
        }
        let m = manifest.load(root + "/spider.toml");
        if m.is_err() {
            util.write_text(root + "/spider.toml", orig);
            return map("op", "add", "ok", false, "error", string(m.unwrap_err()));
        }
        let ex = map();
        ex.set(name, true);
        let res = resolver.resolve_in(client, root, m.unwrap()["deps"], pins_except(root, ex));
        if res.is_err() {
            util.write_text(root + "/spider.toml", orig);
            return map("op", "add", "ok", false, "error", string(res.unwrap_err()));
        }
        let inst = installer.install(client, root, res.unwrap());
        if inst.is_err() {
            util.write_text(root + "/spider.toml", orig);
            return map("op", "add", "ok", false, "error", string(inst.unwrap_err()));
        }
        return map("op", "add", "ok", true, "text", name + " (" + req + ") installed");
    }

    if op == "remove" {
        let name = string(arg).trim();
        if len(name) == 0 {
            return map("op", "remove", "ok", false, "error", "specify a package name");
        }
        let text_res = util.read_text(root + "/spider.toml");
        if text_res.is_err() {
            return map("op", "remove", "ok", false, "error", string(text_res.unwrap_err()));
        }
        let orig = string(text_res.unwrap());
        let w = util.write_text(root + "/spider.toml", manifest.remove_dependency(orig, name));
        if w.is_err() {
            return map("op", "remove", "ok", false, "error", string(w.unwrap_err()));
        }
        let ex = map();
        ex.set(name, true);
        let out = do_install_in(client, root, pins_except(root, ex), "remove");
        if not bool(out["ok"]) {
            util.write_text(root + "/spider.toml", orig);
        }
        return out;
    }

    if op == "install" {
        return do_install_in(client, root, pins_except(root, map()), "install");
    }

    if op == "install-frozen" {
        let inst = installer.install_frozen(client, root);
        if inst.is_err() {
            return map("op", "install --frozen", "ok", false, "error", string(inst.unwrap_err()));
        }
        return map("op", "install --frozen", "ok", true, "text", "matches spider.lock");
    }

    if op == "update" {
        let target = string(arg).trim();
        let text_res = util.read_text(root + "/spider.toml");
        if text_res.is_err() {
            return map("op", "update", "ok", false, "error", string(text_res.unwrap_err()));
        }
        let orig = string(text_res.unwrap());
        let m_res = manifest.load(root + "/spider.toml");
        if m_res.is_err() {
            return map("op", "update", "ok", false, "error", string(m_res.unwrap_err()));
        }
        let deps = m_res.unwrap()["deps"];
        if len(deps) == 0 {
            return map("op", "update", "ok", true, "text", "no packages installed");
        }
        let updated_toml = orig;
        let di = 0;
        while di < len(deps) {
            let d = deps[di];
            let dn = string(d["name"]);
            let dp = m_str(d, "path", "");
            let dreq = m_str(d, "req", "");
            let want = false;
            if len(dp) == 0 {
                if len(target) == 0 or dn == target {
                    want = true;
                }
            }
            if want {
                let lat = latest_of_in(catalog_snap, dn);
                if len(lat) == 0 {
                    let pick = registry.pick_version(client, dn, "*");
                    if pick.is_ok() {
                        lat = string(pick.unwrap());
                    }
                }
                if len(lat) > 0 {
                    if len(dreq) == 0 or not semver.satisfies(lat, dreq) {
                        updated_toml = manifest.set_dependency(updated_toml, dn, "^" + lat);
                    }
                }
            }
            di += 1;
        }
        if updated_toml != orig {
            util.write_text(root + "/spider.toml", updated_toml);
        }
        let pins = map();
        if len(target) > 0 {
            let ex = map();
            ex.set(target, true);
            pins = pins_except(root, ex);
        }
        let out = do_install_in(client, root, pins, "update");
        if not bool(out["ok"]) and updated_toml != orig {
            util.write_text(root + "/spider.toml", orig);
        }
        return out;
    }

    if op == "verify" {
        let res = auditmod.verify(root);
        if res.is_err() {
            return map("op", "check", "ok", false, "error", string(res.unwrap_err()));
        }
        let rep = res.unwrap();
        if bool(rep["ok"]) {
            return map("op", "check", "ok", true, "text", string(rep["checked"]) + " package(s) verified");
        }
        return map("op", "check", "ok", false,
            "error", "tampered: " + rep["tampered"].join(", ") + "  missing: " + rep["missing"].join(", "));
    }

    if op == "audit" {
        let res = auditmod.audit(client, root);
        if res.is_err() {
            return map("op", "audit", "ok", false, "error", string(res.unwrap_err()));
        }
        let rep = res.unwrap();
        let logs = list();
        let pk = rep["packages"];
        let i = 0;
        while i < len(pk) {
            logs.push("  " + string(pk[i]["name"]) + " " + string(pk[i]["version"])
                + "  integrity=" + string(pk[i]["integrity"]) + "  sig=" + string(pk[i]["signature"]));
            i += 1;
        }
        let v = rep["policy_violations"];
        i = 0;
        while i < len(v) {
            logs.push("[err] policy: " + string(v[i]));
            i += 1;
        }
        if bool(rep["ok"]) {
            return map("op", "audit", "ok", true, "text", "passed (" + string(len(pk)) + ")", "logs", logs);
        }
        return map("op", "audit", "ok", false, "error", "issues found", "logs", logs);
    }

    if op == "tree" {
        let m_res = manifest.load(root + "/spider.toml");
        if m_res.is_err() {
            return map("op", "tree", "ok", false, "error", string(m_res.unwrap_err()));
        }
        let m = m_res.unwrap();
        let res = resolver.resolve_in(client, root, m["deps"], pins_except(root, map()));
        if res.is_err() {
            return map("op", "tree", "ok", false, "error", string(res.unwrap_err()));
        }
        let logs = list(graphmod.tree(string(m["name"]), string(m["version"]), res.unwrap()));
        return map("op", "tree", "ok", true, "text", "done", "logs", logs);
    }

    if op == "doctor" {
        let res = doctormod.run_checks(client);
        if res.is_err() {
            return map("op", "doctor", "ok", false, "error", string(res.unwrap_err()));
        }
        let checks = res.unwrap()["checks"];
        let logs = list();
        let i = 0;
        while i < len(checks) {
            let mark = "FAIL";
            if bool(checks[i]["ok"]) {
                mark = " ok ";
            }
            logs.push("  [" + mark + "] " + string(checks[i]["name"]) + " — " + string(checks[i]["detail"]));
            i += 1;
        }
        return map("op", "doctor", "ok", bool(res.unwrap()["ok"]), "text", "all checks passed", "error", "some checks failed", "logs", logs);
    }

    return map("op", op, "ok", false, "error", "unknown command: " + op);
}

fn needs_project(op: string) -> bool {
    if op == "boot" or op == "sync" or op == "inspect" or op == "doctor" or op == "scan-vendor" {
        return false;
    }
    return true;
}

fn build_preview_detail(name: string) -> map {
    let inst = "";
    let pk = lock_packages();
    let i = 0;
    while i < len(pk) {
        if string(pk[i]["name"]) == name {
            inst = string(pk[i]["version"]);
        }
        i += 1;
    }
    let lat = "";
    let desc = "";
    let j = 0;
    while j < len(g_catalog) {
        if string(g_catalog[j]["name"]) == name {
            lat = string(g_catalog[j]["latest"]);
            desc = string(g_catalog[j]["description"]);
        }
        j += 1;
    }
    return map(
        "name", name,
        "installed", inst,
        "latest", lat,
        "description", desc,
        "loading", true
    );
}

fn start_op(op: string, arg: string) {
    if g_busy {
        if g_busy_label == "inspect" or g_busy_label == "scan-vendor" or g_busy_label == "boot" {
            if op != "boot" and op != "scan-vendor" {
                g_pending_op = op;
                g_pending_arg = arg;
            }
            return;
        }
        push_log("[warn] busy (" + g_busy_label + ")");
        refresh_log();
        return;
    }
    if needs_project(op) and len(g_root) == 0 {
        let gw = ensure_global_workspace();
        if len(gw) > 0 {
            g_root = gw;
            g_is_global = true;
            load_project();
        } else {
            push_log("[err] workspace unavailable");
            refresh_log();
            return;
        }
    }
    if op == "sync" {
        g_detail_cache = map();
    }
    let shown = "$ spkm " + op;
    if len(string(arg).trim()) > 0 {
        shown = shown + " " + string(arg).trim();
    }
    if op != "boot" and op != "sync" and op != "inspect" and op != "scan-vendor" {
        push_log(shown);
        if not g_log_open {
            g_log_open = true;
        }
    }
    if op == "inspect" {
        let name = string(arg).trim();
        g_selected = name;
        if g_detail_cache.has(name) {
            let cached = g_detail_cache[name];
            let iv = "";
            let pk = lock_packages();
            let qi = 0;
            while qi < len(pk) {
                if string(pk[qi]["name"]) == name {
                    iv = string(pk[qi]["version"]);
                }
                qi += 1;
            }
            cached.set("installed", iv);
            g_detail = cached;
            refresh_detail_only();
            return;
        }
        g_detail = build_preview_detail(name);
    }
    g_busy = true;
    g_busy_label = op;
    if op == "inspect" {
        refresh_detail_only();
    } elif op != "scan-vendor" {
        refresh_page();
    }

    let client_snap = g_client;
    let client_open_snap = g_client_open;
    let root_snap = g_root;
    let cat_snap = g_catalog;
    let op_s = op;
    let arg_s = arg;
    spawn fn() {
        try {
            let res = run_op(client_snap, client_open_snap, root_snap, cat_snap, op_s, arg_s);
            g_results.send(res);
        } catch (e) {
            g_results.send(map("op", op_s, "ok", false, "error", string(e)));
        }
    };
    gui_eval("setTimeout(function(){ window.spid3r.emit('poll', ''); }, 30);");
}

// ---------------------------------------------------------------------------
// shell launcher (cross-platform, zero console flash)
// ---------------------------------------------------------------------------
fn open_spid3r_shell(dir: string) {
    let target = dir;
    if len(target) == 0 {
        target = util.cwd_str();
    }
    let self_exe = exe_path().unwrap_or("");
    let bin_dir = "";
    if len(self_exe) > 0 {
        bin_dir = dirname(self_exe);
    }
    let win_cmd = "title Spid3r Shell & spid3r version & echo Type spid3r --help or spkm --help";
    if len(bin_dir) > 0 {
        win_cmd = "set \"PATH=" + bin_dir + ";%PATH%\" & " + win_cmd;
    }
    let bg = map("hidden", true, "detached", true);
    let r = spawn_process("cmd", list("/c", "start", "Spid3r Shell", "/D", target, "cmd", "/k", win_cmd), bg);
    if r.is_err() {
        r = spawn_process("open", list("-a", "Terminal", target), bg);
    }
    if r.is_err() {
        let terms = list("x-terminal-emulator", "gnome-terminal", "konsole", "xfce4-terminal", "kitty", "alacritty", "xterm");
        let ti = 0;
        while ti < len(terms) {
            r = spawn_process(string(terms[ti]), list(), bg);
            if r.is_ok() {
                break;
            }
            ti += 1;
        }
    }
    if r.is_err() {
        push_log("[err] could not open shell: " + string(r.unwrap_err()));
    } else {
        push_log("[ok] opened shell in " + target);
    }
    refresh_log();
}

// ---------------------------------------------------------------------------
// events
// ---------------------------------------------------------------------------
fn on_side_w(payload: string) {
    let w = util.to_int_or(string(payload).trim(), g_side_w);
    if w >= 240 and w <= 620 {
        g_side_w = w;
    }
    return true;
}

fn on_log_h(payload: string) {
    let h = util.to_int_or(string(payload).trim(), g_log_h);
    if h >= 80 and h <= 600 {
        g_log_h = h;
    }
    return true;
}

fn on_ready(_payload: string) {
    gui_eval("(function(){var d=null;document.addEventListener('mousedown',function(e){if(e.target.id==='vsplit'){var s=document.querySelector('.side');if(s){d={x:e.clientX,w:s.offsetWidth};e.preventDefault();}}});document.addEventListener('mousemove',function(e){if(d){var w=Math.max(240,Math.min(620,d.w+(d.x-e.clientX)));document.querySelector('.main').style.setProperty('--sw',w+'px');}});document.addEventListener('mouseup',function(){if(d){var s=document.querySelector('.side');if(s)window.spid3r.emit('side-w',String(s.offsetWidth));d=null;}});})();");
    gui_eval("(function(){var d=null;document.addEventListener('mousedown',function(e){if(e.target.id==='splitter'){var l=document.querySelector('.log');if(l){d={y:e.clientY,h:l.offsetHeight};e.preventDefault();}}});document.addEventListener('mousemove',function(e){if(d){var h=Math.max(80,Math.min(window.innerHeight-280,d.h+(d.y-e.clientY)));document.querySelector('.log').style.height=h+'px';}});document.addEventListener('mouseup',function(){if(d){var l=document.querySelector('.log');if(l)window.spid3r.emit('log-h',String(l.offsetHeight));d=null;}});})();");
    gui_eval("window._spkmQuery='';window._spkmFilter=function(val){window._spkmQuery=val||'';var q=window._spkmQuery.trim().toLowerCase();var rows=document.querySelectorAll('.pkg-row');var shown=0;for(var i=0;i<rows.length;i++){var r=rows[i];var n=r.getAttribute('data-name')||'';var d=r.getAttribute('data-desc')||'';var ok=!q||n.indexOf(q)>=0||d.indexOf(q)>=0;r.style.display=ok?'':'none';if(ok)shown++;}var em=document.getElementById('search-empty');if(em){em.style.display=(rows.length>0&&shown===0)?'flex':'none';}};document.addEventListener('keydown',function(e){if(e.key==='Escape'&&document.querySelector('.modal-bg')){window.spid3r.emit('cmd','browse-close');}});");
    gui_eval("document.addEventListener('contextmenu',function(e){if(e.target.tagName!=='INPUT'&&e.target.tagName!=='TEXTAREA')e.preventDefault();});document.addEventListener('dragstart',function(e){e.preventDefault();});var st=document.createElement('style');st.textContent='body{-webkit-user-select:none;user-select:none}input,textarea,.code,.portal-url,.l{-webkit-user-select:text;user-select:text}';document.head.appendChild(st);");

    let loaded_ok = false;
    let proj = projectmod.find_root(util.cwd_str());
    if proj.is_ok() {
        let cand = norm_slashes(string(proj.unwrap()));
        if not is_toolchain_dir(cand) {
            g_root = cand;
            let perr = load_project();
            if len(perr) == 0 {
                g_is_global = g_root == global_workspace_dir();
                push_log("[ok] project " + g_proj + " (" + g_root + ")");
                loaded_ok = true;
            } else {
                push_log("[warn] skipped invalid spider.toml in " + cand + ": " + perr);
                g_root = "";
            }
        }
    }
    if not loaded_ok {
        let gw = ensure_global_workspace();
        if len(gw) > 0 {
            g_root = gw;
            g_is_global = true;
            load_project();
            push_log("[ok] ready (Global Workspace: " + g_root + ")");
        }
    }
    // Instant stale-while-revalidate startup: paint any cached catalog + icons
    // from disk in 0 ms before the background network sync finishes.
    let boot_raw = registry.DEFAULT_REGISTRY;
    let e_spkm = env("SPKM_REGISTRY");
    if e_spkm.is_some() and len(util.clean_str(e_spkm.unwrap())) > 0 {
        boot_raw = util.clean_str(e_spkm.unwrap());
    } else {
        let e_spid = env("SPID3R_REGISTRY");
        if e_spid.is_some() and len(util.clean_str(e_spid.unwrap())) > 0 {
            boot_raw = util.clean_str(e_spid.unwrap());
        }
    }
    let boot_eps = registry.parse_endpoints(boot_raw);
    let bi = 0;
    while bi < len(boot_eps) and not g_catalog_loaded {
        let bep = string(boot_eps[bi]);
        let cr = cachemod.read_cached_text(bep, "catalog.txt");
        if cr.is_ok() {
            let snap = registry.parse_catalog_text(string(cr.unwrap()["text"]));
            if len(snap) > 0 {
                g_catalog = snap;
                g_catalog_loaded = true;
                g_net_state = "cached";
                let ki = 0;
                while ki < len(snap) {
                    let irel = util.o_str(snap[ki], "icon", "");
                    if len(irel) > 0 {
                        let iuri = cachemod.read_cached_icon_data_uri(bep, irel);
                        if len(iuri) > 0 {
                            g_icon_cache.set(string(snap[ki]["name"]), iuri);
                        }
                    }
                    ki += 1;
                }
            }
        }
        bi += 1;
    }
    refresh_page();
    start_op("boot", "");
    return true;
}

fn on_cmd(payload: string) {
    let spec = string(payload);
    let op = spec;
    let arg = "";
    let colon = spec.index_of(":");
    if colon > 0 {
        op = spec.slice(0, colon);
        arg = spec.slice(colon + 1, len(spec));
    }
    if op == "filter" {
        g_filter = arg;
        refresh_page();
        return true;
    }
    if op == "clear-log" {
        g_log = list();
        refresh_log();
        return true;
    }
    if op == "toggle-log" {
        g_log_open = not g_log_open;
        refresh_page();
        return true;
    }
    if op == "mode-open" {
        g_bar_mode = "open";
        g_path_draft = g_root;
        refresh_page();
        gui_eval("var el=document.getElementById('wsinp');if(el){el.focus();el.select();}");
        return true;
    }
    if op == "mode-new" {
        g_bar_mode = "new";
        g_path_draft = norm_slashes(util.cwd_str()) + "/my_spid3r_app";
        refresh_page();
        gui_eval("var el=document.getElementById('wsinp');if(el){el.focus();el.select();}");
        return true;
    }
    if op == "cancel-bar" {
        g_bar_mode = "";
        refresh_page();
        return true;
    }
    if op == "browse-dir" {
        let start = g_path_draft;
        if len(start) == 0 or not is_dir(start) {
            start = g_root;
        }
        g_browse_open = true;
        browse_load(start);
        refresh_browse_modal();
        return true;
    }
    if op == "browse-go" {
        browse_load(arg);
        refresh_browse_modal();
        return true;
    }
    if op == "browse-close" {
        g_browse_open = false;
        refresh_browse_modal();
        return true;
    }
    if op == "browse-select" {
        g_browse_open = false;
        if len(g_browse_dir) > 0 {
            g_path_draft = g_browse_dir;
            if g_bar_mode == "open" and file_exists(g_browse_dir + "/spider.toml") {
                on_set_root(g_browse_dir);
                return true;
            }
            refresh_page();
            gui_eval("var el=document.getElementById('wsinp');if(el){el.focus();}");
        } else {
            refresh_browse_modal();
        }
        return true;
    }
    if op == "use-global" {
        let gw = ensure_global_workspace();
        if len(gw) > 0 {
            g_root = gw;
            g_is_global = true;
            g_bar_mode = "";
            g_vendor_status = map();
            load_project();
            g_selected = "";
            g_detail = map();
            push_log("[ok] Global Workspace (" + g_root + ")");
            refresh_page();
            if len(lock_packages()) > 0 and not g_busy {
                start_op("scan-vendor", "");
            }
        }
        return true;
    }
    if op == "open-shell" {
        open_spid3r_shell(g_root);
        return true;
    }
    if op == "open-portal" {
        if len(g_selected) == 0 {
            return true;
        }
        let pver = m_str(g_detail, "installed", "");
        if len(pver) == 0 {
            pver = m_str(g_detail, "latest", "");
        }
        let url = portal_pkg_url(g_selected, pver);
        if not url.starts_with("https://") and not url.starts_with("http://127.0.0.1") and not url.starts_with("http://localhost") {
            push_log("[err] refusing untrusted portal URL: " + url);
            refresh_log();
            return true;
        }
        open_external_url(url);
        refresh_log();
        return true;
    }
    if op == "open-src" {
        let url = m_str(g_detail, "repo", "");
        if not url.starts_with("https://github.com/") {
            push_log("[err] refusing non-GitHub URL: " + url);
            refresh_log();
            return true;
        }
        open_external_url(url);
        refresh_log();
        return true;
    }
    start_op(op, arg);
    return true;
}

fn on_init_root(payload: string) {
    let dir = norm_slashes(util.clean_str(payload));
    if len(dir) == 0 {
        push_log("[err] enter or browse a folder path first");
        refresh_log();
        return true;
    }
    let name = basename(dir).lower().replace(" ", "_");
    if not manifest.valid_pkg_name(name) {
        name = "spid3r_app";
    }
    let res = projectmod.init(dir, name);
    if res.is_err() {
        push_log("[err] " + string(res.unwrap_err()));
        refresh_log();
        return true;
    }
    g_root = dir;
    g_is_global = g_root == global_workspace_dir();
    g_bar_mode = "";
    g_vendor_status = map();
    load_project();
    g_selected = "";
    g_detail = map();
    push_log("[ok] created '" + name + "' in " + dir);
    refresh_page();
    return true;
}

fn on_search(payload: string) {
    g_query = string(payload);
    gui_set_html(shell_html());
    gui_eval("var q=document.getElementById('q');if(q){q.focus();var l=q.value.length;q.setSelectionRange(l,l);}");
    scroll_log();
    return true;
}

fn on_input_value(payload: string) {
    let parsed = map();
    try {
        parsed = json_parse(string(payload));
    } catch (_e) {
        return true;
    }
    let op = m_str(parsed, "op", "");
    let v = m_str(parsed, "value", "");
    if op == "add-input" {
        if len(v) == 0 {
            push_log("[warn] enter a package name first");
            refresh_log();
        } else {
            start_op("add", v);
        }
    } elif op == "open-path" {
        on_set_root(v);
    } elif op == "new-path" {
        on_init_root(v);
    } elif op == "browse-mkdir" {
        let clean_name = util.clean_str(v).replace("\\", "").replace("/", "");
        if len(clean_name) == 0 or clean_name == "." or clean_name == ".." {
            return true;
        }
        let base = g_browse_dir;
        if not base.ends_with("/") {
            base = base + "/";
        }
        let new_dir = base + clean_name;
        let mk = util.mkdirs(new_dir);
        if mk.is_err() {
            g_browse_err = "cannot create folder: " + string(mk.unwrap_err());
            refresh_browse_modal();
        } else {
            browse_load(new_dir);
            refresh_browse_modal();
        }
    }
    return true;
}

fn on_cli_line(payload: string) {
    let line = string(payload).trim();
    if len(line) == 0 {
        return true;
    }
    let words = line.split(" ");
    let cmd = string(words[0]).trim().lower();
    let rest = list();
    let i = 1;
    while i < len(words) {
        let w = string(words[i]).trim();
        if len(w) > 0 {
            rest.push(w);
        }
        i += 1;
    }
    let arg = rest.join(" ");
    if cmd == "spkm" and len(rest) > 0 {
        cmd = string(rest[0]).lower();
        let r2 = list();
        let k = 1;
        while k < len(rest) {
            r2.push(string(rest[k]));
            k += 1;
        }
        arg = r2.join(" ");
    }
    if cmd == "help" {
        push_log("$ help");
        push_log("install|add <pkg> · remove <pkg> · update [pkg] · check · audit · tree · doctor · refresh · open <dir> · init <dir> · global · shell · clear");
        refresh_log();
        return true;
    }
    if cmd == "shell" {
        on_cmd("open-shell");
        return true;
    }
    if cmd == "global" {
        on_cmd("use-global");
        return true;
    }
    if cmd == "refresh" or cmd == "sync" {
        start_op("sync", "");
        return true;
    }
    if cmd == "open" {
        on_set_root(arg);
        return true;
    }
    if cmd == "init" or cmd == "new" {
        if len(arg) == 0 {
            arg = util.cwd_str();
        }
        on_init_root(arg);
        return true;
    }
    if cmd == "clear" {
        g_log = list();
        refresh_log();
        return true;
    }
    if cmd == "search" {
        g_query = arg;
        refresh_page();
        return true;
    }
    if cmd == "show" or cmd == "info" {
        start_op("inspect", arg);
        return true;
    }
    if cmd == "rm" or cmd == "uninstall" {
        cmd = "remove";
    }
    if cmd == "check" {
        cmd = "verify";
    }
    if cmd == "install" {
        if arg == "--frozen" {
            start_op("install-frozen", "");
            return true;
        }
        if len(arg) > 0 {
            start_op("add", arg);
            return true;
        }
    }
    start_op(cmd, arg);
    return true;
}

fn on_poll(_payload: string) {
    let got = 0;
    let only_detail = true;
    while got < 64 {
        let r = g_results.try_recv();
        if not r.is_some() {
            break;
        }
        got += 1;
        let item = r.unwrap();
        let op = m_str(item, "op", "");
        if op != "show" {
            only_detail = false;
        }
        if item.has("client") {
            g_client = item["client"];
            g_client_open = true;
            g_trust_len = int(item["trust_len"]);
            let rn = m_str(item, "reg_name", "");
            if len(rn) > 0 {
                g_reg_name = rn;
            }
        }
        if item.has("vendor_status") {
            g_vendor_status = item["vendor_status"];
        }
        if item.has("logs") {
            let extra_logs = item["logs"];
            let li = 0;
            while li < len(extra_logs) {
                push_log(string(extra_logs[li]));
                li += 1;
            }
        }
        if item.has("catalog") {
            g_catalog = item["catalog"];
            g_catalog_loaded = true;
        }
        if item.has("icons") {
            let icm = item["icons"];
            let iks = icm.keys();
            let ii = 0;
            while ii < len(iks) {
                let ik = string(iks[ii]);
                let iv = string(icm[ik]);
                if len(iv) > 0 {
                    g_icon_cache.set(ik, iv);
                }
                ii += 1;
            }
        }
        if item.has("net_state") {
            g_net_state = m_str(item, "net_state", g_net_state);
        }
        if item.has("net_note") {
            g_net_note = m_str(item, "net_note", "");
        }
        if item.has("selected") {
            g_selected = string(item["selected"]);
        }
        if item.has("detail") {
            g_detail = item["detail"];
            if g_detail.has("name") {
                g_detail_cache.set(string(g_detail["name"]), g_detail);
            }
        }
        if not (item.has("silent") and bool(item["silent"])) {
            if bool(item["ok"]) {
                if op != "show" {
                    push_log("[ok] " + op + ": " + m_str(item, "text", "done"));
                }
            } else {
                push_log("[err] " + op + ": " + m_str(item, "error", "failed"));
            }
        }
    }
    if got > 0 {
        g_busy = false;
        g_busy_label = "";
        if g_detail.has("name") {
            let nm = string(g_detail["name"]);
            let iv = "";
            let pk = lock_packages();
            let q = 0;
            while q < len(pk) {
                if string(pk[q]["name"]) == nm {
                    iv = string(pk[q]["version"]);
                }
                q += 1;
            }
            g_detail.set("installed", iv);
        }
        if only_detail {
            refresh_detail_only();
        } else {
            refresh_page();
        }
        if len(g_pending_op) > 0 {
            let pop_op = g_pending_op;
            let pop_arg = g_pending_arg;
            g_pending_op = "";
            g_pending_arg = "";
            start_op(pop_op, pop_arg);
        }
    } elif g_busy {
        gui_eval("setTimeout(function(){ window.spid3r.emit('poll', ''); }, 30);");
    }
    return true;
}

fn on_set_root(payload: string) {
    let p = norm_slashes(util.clean_str(payload));
    if len(p) == 0 {
        push_log("[err] enter or browse a folder path first");
        refresh_log();
        return true;
    }
    if not file_exists(p + "/spider.toml") {
        let found = projectmod.find_root(p);
        if found.is_ok() {
            p = norm_slashes(string(found.unwrap()));
        } else {
            push_log("[err] no spider.toml in " + p + " — click 'New' to initialize it");
            refresh_log();
            return true;
        }
    }
    let mcheck = manifest.load(p + "/spider.toml");
    if mcheck.is_err() {
        push_log("[err] invalid spider.toml in " + p + ": " + string(mcheck.unwrap_err()));
        refresh_log();
        return true;
    }
    g_root = p;
    g_is_global = g_root == global_workspace_dir();
    g_bar_mode = "";
    g_vendor_status = map();
    load_project();
    g_selected = "";
    g_detail = map();
    push_log("[ok] opened " + g_proj + " (" + g_root + ")");
    refresh_page();
    if len(lock_packages()) > 0 and not g_busy {
        start_op("scan-vendor", "");
    }
    return true;
}

fn main() {
    gui_title("Spid3r Package Manager");
    gui_size(1160, 760);
    gui_min_size(760, 520);
    gui_theme("light");
    gui_bg_color("#f6f8fa");

    gui_on("ready", on_ready);
    gui_on("cmd", on_cmd);
    gui_on("search", on_search);
    gui_on("input-value", on_input_value);
    gui_on("cli-line", on_cli_line);
    gui_on("poll", on_poll);
    gui_on("set-root", on_set_root);
    gui_on("log-h", on_log_h);
    gui_on("side-w", on_side_w);
    gui_on("init-root", on_init_root);

    gui_set_html("<div style=\"background:#f6f8fa;color:#1a7f4b;font-family:Consolas,monospace;padding:24px\">Spid3r Package Manager — loading…</div>");
    return 0;
}
