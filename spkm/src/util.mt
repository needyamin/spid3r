// util.mt — shared helpers for spkm: output, colors, fs, strings.

public const SPKM_VERSION: string = "0.2.0";
public const USER_AGENT: string = "spkm/0.2.0 (+https://github.com/spid3r-spkg)";

// ---------------------------------------------------------------------------
// output helpers
// ---------------------------------------------------------------------------

// ANSI color helper. Colors can be disabled with NO_COLOR / --no-color by
// passing use_color=false; helpers below assume the caller decides.
public fn paint(use_color: bool, code: string, text: string) -> string {
    if not use_color {
        return text;
    }
    return "\u{1b}[" + code + "m" + text + "\u{1b}[0m";
}

public fn paint_ok(use_color: bool, text: string) -> string {
    return paint(use_color, "32", text);
}

public fn paint_err(use_color: bool, text: string) -> string {
    return paint(use_color, "31", text);
}

public fn paint_warn(use_color: bool, text: string) -> string {
    return paint(use_color, "33", text);
}

public fn paint_dim(use_color: bool, text: string) -> string {
    return paint(use_color, "90", text);
}

public fn paint_bold(use_color: bool, text: string) -> string {
    return paint(use_color, "1", text);
}

public fn paint_cyan(use_color: bool, text: string) -> string {
    return paint(use_color, "36", text);
}

fn color_enabled(flags: map) -> bool {
    // NOTE: do not write `flags.has(k) and flags[k]` — the AOT backend does
    // not short-circuit and/or, so the second operand must be guarded
    if has_key(flags, "no_color") {
        if bool(flags["no_color"]) {
            return false;
        }
    }
    let nc = env("NO_COLOR");
    if nc.is_some() {
        return false;
    }
    return true;
}

// ---------------------------------------------------------------------------
// option helpers (opts maps come from the CLI parser)
// ---------------------------------------------------------------------------

public fn has_key(opts: map, key: string) -> bool {
    if not opts.has(key) {
        return false;
    }
    return opts[key] != null;
}

public fn o_str(opts: map, key: string, fallback: string) -> string {
    if has_key(opts, key) {
        let s = string(opts[key]).trim();
        if len(s) > 0 {
            return s;
        }
    }
    return fallback;
}

public fn o_bool(opts: map, key: string, fallback: bool) -> bool {
    if has_key(opts, key) {
        return bool(opts[key]);
    }
    return fallback;
}

public fn o_int(opts: map, key: string, fallback: int) -> int {
    if has_key(opts, key) {
        try {
            return int(opts[key]);
        } catch (_e) {
            return fallback;
        }
    }
    return fallback;
}

public fn o_list(opts: map, key: string) -> list {
    let out = list();
    if has_key(opts, key) {
        let xs = opts[key];
        let i = 0;
        while i < len(xs) {
            out.push(string(xs[i]));
            i += 1;
        }
    }
    return out;
}

// ---------------------------------------------------------------------------
// value conversion
// ---------------------------------------------------------------------------

public fn to_int_or(s: string, fallback: int) -> int {
    try {
        return int(s);
    } catch (_e) {
        return fallback;
    }
}

public fn to_f64_or(s: string, fallback: float) -> float {
    try {
        return float(s);
    } catch (_e) {
        return fallback;
    }
}

/// Trimmed string view of any value ("null" becomes "").
public fn clean_str(v) -> string {
    if v == null {
        return "";
    }
    return string(v).trim();
}

/// Lowercased extension without the dot.
public fn ext_of(p: string) -> string {
    return path_ext(p).lower();
}

/// Path without its extension.
public fn strip_ext(p: string) -> string {
    let base = basename(p);
    let dir = dirname(p);
    let i = len(base) - 1;
    while i >= 0 {
        if base.slice(i, i + 1) == "." {
            if len(dir) > 0 and dir != "." {
                return path_join(dir, base.slice(0, i));
            }
            return base.slice(0, i);
        }
        i -= 1;
    }
    return p;
}

// ---------------------------------------------------------------------------
// fs helpers
// ---------------------------------------------------------------------------

/// Create a directory tree (mkdir -p). Returns ok(true) or err.
public fn mkdirs(path: string) {
    if len(string(path).trim()) == 0 {
        return err("mkdirs: empty path");
    }
    if is_dir(path) {
        return ok(true);
    }
    if file_exists(path) {
        return err("mkdirs: path exists and is a file: " + path);
    }
    let parts = string(path).replace("\\", "/").split("/");
    let cur = "";
    let i = 0;
    while i < len(parts) {
        let part = string(parts[i]);
        if len(part) == 0 {
            if i == 0 {
                cur = "/";
            }
            i += 1;
            continue;
        }
        if len(cur) == 0 {
            cur = part;
        } elif cur == "/" {
            cur = "/" + part;
        } else {
            cur = cur + "/" + part;
        }
        if not is_dir(cur) {
            let made = dir_create(cur);
            if made.is_err() {
                // tolerate races / already-created parents
                if not is_dir(cur) {
                    return err("mkdirs: cannot create " + cur + ": " + string(made.unwrap_err()));
                }
            }
        }
        i += 1;
    }
    return ok(true);
}

/// Remove a directory tree (best effort).
public fn rmtree(path: string) -> bool {
    if not is_dir(path) {
        return false;
    }
    let entries_res = list_dir(path);
    if entries_res.is_ok() {
        let entries = entries_res.unwrap();
        let i = 0;
        while i < len(entries) {
            let full = path_join(path, string(entries[i]));
            if is_dir(full) {
                rmtree(full);
            } elif file_exists(full) {
                try {
                    file_delete(full);
                } catch (_e) {}
            }
            i += 1;
        }
    }
    let removed = dir_remove(path);
    return removed.is_ok();
}

/// Current working directory as a plain string.
public fn cwd_str() -> string {
    let c = cwd();
    if c.is_ok() {
        return string(c.unwrap());
    }
    return ".";
}

/// Read a file as text; err carries a friendly message.
public fn read_text(path: string) {
    if not file_exists(path) {
        return err("file not found: " + path);
    }
    let res = read_file(path);
    if res.is_err() {
        return err("cannot read " + path + ": " + string(res.unwrap_err()));
    }
    return ok(string(res.unwrap()));
}

/// Write a file as text.
public fn write_text(path: string, text: string) {
    let res = write_file(path, text);
    if res.is_err() {
        return err("cannot write " + path + ": " + string(res.unwrap_err()));
    }
    return ok(true);
}

/// List files under a directory recursively (relative paths, "/" separators).
///
/// Implementation note: entry names are composed fresh (never sliced out of
/// longer strings). Storing slice views of per-iteration ropes trips a
/// "stale rope reference" bug in the spid3r_lang GC used by the VM and AOT
/// backends — see README known-issues.
public fn walk_files(root: string) {
    let out = list();
    if not is_dir(root) {
        return err("not a directory: " + root);
    }
    let dirs = list(root);          // absolute dirs to scan
    let prefixes = list("");        // matching relative prefixes
    while len(dirs) > 0 {
        let dir = string(dirs.pop());
        let prefix = string(prefixes.pop());
        let entries_res = list_dir(dir);
        if entries_res.is_err() {
            continue;
        }
        let entries = entries_res.unwrap();
        let i = 0;
        while i < len(entries) {
            let name = string(entries[i]);
            let child_rel = name;
            if len(prefix) > 0 {
                child_rel = prefix + "/" + name;
            }
            let child = root + "/" + child_rel;
            if is_dir(child) {
                dirs.push(child);
                prefixes.push(child_rel);
            } elif file_exists(child) {
                out.push(child_rel);
            }
            i += 1;
        }
    }
    out.sort();
    return ok(out);
}

// ---------------------------------------------------------------------------
// string helpers
// ---------------------------------------------------------------------------

public fn pad_right(s: string, width: int) -> string {
    let t = string(s);
    if len(t) >= width {
        return t;
    }
    return t + " ".repeat(width - len(t));
}

public fn pad_left_str(s: string, width: int) -> string {
    let t = string(s);
    if len(t) >= width {
        return t;
    }
    return " ".repeat(width - len(t)) + t;
}

/// Human-readable byte size ("1.2 MB").
public fn human_size(n: int) -> string {
    if n < 1024 {
        return string(n) + " B";
    }
    let kb = float(n) / 1024.0;
    if kb < 1024.0 {
        return trim_num(kb) + " KB";
    }
    let mb = kb / 1024.0;
    if mb < 1024.0 {
        return trim_num(mb) + " MB";
    }
    return trim_num(mb / 1024.0) + " GB";
}

fn trim_num(v: float) -> string {
    let whole = int(v);
    let frac = int(round((v - float(whole)) * 10.0));
    if frac == 0 {
        return string(whole);
    }
    return string(whole) + "." + string(frac);
}

public fn now_iso() -> string {
    return format_datetime(unix_time(), "%Y-%m-%dT%H:%M:%SZ");
}

/// Split "name@version" / "name==version" / "name" into parts.
public fn split_pkg_spec(spec: string) -> map {
    let s = string(spec).trim();
    let eq = s.index_of("==");
    let at = s.index_of("@");
    let cut = -1;
    let sep_len = 0;
    if eq > 0 {
        cut = eq;
        sep_len = 2;
    } elif at > 0 {
        cut = at;
        sep_len = 1;
    }
    if cut > 0 {
        return map(
            "name", s.slice(0, cut).trim(),
            "req", s.slice(cut + sep_len, len(s)).trim()
        );
    }
    return map("name", s, "req", "");
}

/// Convert a list of strings to a sorted, deduplicated list.
public fn sorted_unique(xs: list) -> list {
    let seen = map();
    let out = list();
    let i = 0;
    while i < len(xs) {
        let s = string(xs[i]);
        if not seen.has(s) {
            seen.set(s, true);
            out.push(s);
        }
        i += 1;
    }
    out.sort();
    return out;
}

/// Sort a list of maps by a string key (stable, new list).
public fn sort_maps_by(maps: list, key: string) -> list {
    return maps.sorted_by(fn(a, b) {
        let an = clean_str(a[key]);
        let bn = clean_str(b[key]);
        if an < bn {
            return -1;
        }
        if an > bn {
            return 1;
        }
        return 0;
    });
}
