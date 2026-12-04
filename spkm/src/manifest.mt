// manifest.mt — spider.toml parsing, validation and line-preserving
// dependency edits.

import "util" as util;
import "semver" as semver;
import "toml" as toml;

/// Load and validate a project manifest.
/// Returns ok(map(
///   name, version, entry, description, license, spid3r,
///   categories, targets, bins (map), scripts (map), deps (list of
///   map("name", n, "req", req)), raw_text, path ))
public fn load(path: string) {
    let text_res = util.read_text(path);
    if text_res.is_err() {
        return text_res;
    }
    return parse_text(string(text_res.unwrap()), path);
}

/// Parse manifest text (TOML) into the normalized manifest map.
public fn parse_text(text: string, path: string) {
    let data = map();
    try {
        data = toml.toml_parse(text);
    } catch (e) {
        return err("invalid TOML in " + path + ": " + string(e));
    }
    if not data.has("package") {
        return err(path + " is missing the [package] section");
    }
    let pkg = data["package"];
    let name = pkg_field(pkg, "name");
    if len(name) == 0 {
        return err("[package] is missing name");
    }
    if not valid_pkg_name(name) {
        return err("invalid package name '" + name + "' (lowercase letters, digits, '-', '_')");
    }
    let version = pkg_field(pkg, "version");
    if not semver.version_ok(version) {
        return err("[package] version '" + version + "' is not valid semver");
    }
    let entry = pkg_field(pkg, "entry");
    if len(entry) == 0 {
        return err("[package] is missing entry");
    }

    let deps = list();
    if data.has("dependencies") {
        let deps_map = data["dependencies"];
        let keys = deps_map.keys();
        let i = 0;
        while i < len(keys) {
            let k = string(keys[i]);
            let v = deps_map[k];
            let req = "";
            let dep_path = "";
            if type_of(v) == "string" {
                req = util.clean_str(v);
            } elif type_of(v) == "map" {
                if v.has("version") {
                    req = util.clean_str(v["version"]);
                }
                if v.has("path") {
                    dep_path = util.clean_str(v["path"]);
                }
            }
            deps.push(map("name", k, "req", req, "path", dep_path));
            i += 1;
        }
        deps = util.sort_maps_by(deps, "name");
    }

    let bins = map();
    if data.has("bin") {
        let b = data["bin"];
        let keys = b.keys();
        let i = 0;
        while i < len(keys) {
            bins.set(string(keys[i]), util.clean_str(b[keys[i]]));
            i += 1;
        }
    }

    let scripts = map();
    if data.has("scripts") {
        let s = data["scripts"];
        let keys = s.keys();
        let i = 0;
        while i < len(keys) {
            scripts.set(string(keys[i]), util.clean_str(s[keys[i]]));
            i += 1;
        }
    }

    let categories = list();
    if pkg.has("categories") {
        let xs = pkg["categories"];
        let i = 0;
        while i < len(xs) {
            categories.push(util.clean_str(xs[i]));
            i += 1;
        }
    }
    let targets = list();
    if pkg.has("targets") {
        let xs = pkg["targets"];
        let i = 0;
        while i < len(xs) {
            targets.push(util.clean_str(xs[i]));
            i += 1;
        }
    }

    let icon = pkg_field(pkg, "icon");
    if len(icon) > 0 {
        if not valid_icon_path(icon) {
            return err("[package] icon '" + icon + "' must be a relative raster image path (.png/.jpg/.jpeg/.webp/.gif) inside the package repo (external URLs and '..' are disallowed)");
        }
    }

    return ok(map(
        "path", path,
        "name", name,
        "version", version,
        "entry", entry,
        "description", pkg_field(pkg, "description"),
        "license", pkg_field(pkg, "license"),
        "spid3r", pkg_field(pkg, "spid3r"),
        "icon", icon,
        "categories", categories,
        "targets", targets,
        "bins", bins,
        "scripts", scripts,
        "deps", deps,
        "raw_text", text
    ));
}

fn pkg_field(pkg: map, key: string) -> string {
    if pkg.has(key) {
        return util.clean_str(pkg[key]);
    }
    return "";
}

public fn valid_icon_path(icon: string) -> bool {
    let s = string(icon).trim();
    if len(s) == 0 or len(s) > 160 {
        return false;
    }
    if s.contains("://") or s.contains("..") or s.contains("\\") or s.contains(":") {
        return false;
    }
    if s.starts_with("/") or s.starts_with(".") {
        return false;
    }
    let low = s.lower();
    return low.ends_with(".png") or low.ends_with(".jpg") or low.ends_with(".jpeg") or low.ends_with(".webp") or low.ends_with(".gif");
}

public fn valid_pkg_name(name: string) -> bool {
    let s = string(name);
    if len(s) == 0 or len(s) > 64 {
        return false;
    }
    let i = 0;
    while i < len(s) {
        let c = s.slice(i, i + 1);
        let ok_char = c >= "a" and c <= "z" or c >= "0" and c <= "9" or c == "-" or c == "_";
        if not ok_char {
            return false;
        }
        i += 1;
    }
    return true;
}

// ---------------------------------------------------------------------------
// line-preserving dependency editing
// ---------------------------------------------------------------------------

fn dep_entry_text(name: string, req: string) -> string {
    if len(string(req).trim()) == 0 {
        return name + " = \"*\"";
    }
    return name + " = { version = \"" + string(req) + "\" }";
}

fn dep_path_entry_text(name: string, dep_path: string) -> string {
    let p = string(dep_path).replace("\\", "/");
    return name + " = { path = \"" + p + "\" }";
}

/// Insert or update a dependency inside the [dependencies] table while
/// preserving the rest of the document verbatim.
public fn set_dependency(manifest_text: string, name: string, req: string) -> string {
    return set_dependency_line(manifest_text, name, dep_entry_text(name, req));
}

/// Insert or update a local path dependency inside [dependencies].
public fn set_path_dependency(manifest_text: string, name: string, dep_path: string) -> string {
    return set_dependency_line(manifest_text, name, dep_path_entry_text(name, dep_path));
}

fn set_dependency_line(manifest_text: string, name: string, entry: string) -> string {
    let normalized = string(manifest_text).replace("\r\n", "\n");
    let lines = normalized.split("\n");
    let out = list();
    let in_deps = false;
    let deps_header_at = -1;
    let dep_line_at = -1;
    let deps_end_at = -1;
    let i = 0;
    while i < len(lines) {
        let line = string(lines[i]);
        let t = line.trim();
        if t.starts_with("[") and t.ends_with("]") {
            if in_deps {
                deps_end_at = len(out);
            }
            in_deps = t == "[dependencies]";
            if in_deps {
                deps_header_at = len(out);
            }
        } elif in_deps and dep_line_at < 0 {
            let eq = t.index_of("=");
            if eq > 0 {
                let key = t.slice(0, eq).trim();
                if key == string(name) {
                    dep_line_at = len(out);
                }
            }
        }
        out.push(line);
        i += 1;
    }
    if in_deps and deps_end_at < 0 {
        deps_end_at = len(out);
    }

    if dep_line_at >= 0 {
        out[dep_line_at] = entry;
        return out.join("\n");
    }
    if deps_header_at >= 0 {
        // insert before trailing blank lines at the end of [dependencies]
        let at = deps_end_at;
        while at > deps_header_at + 1 and len(string(out[at - 1]).trim()) == 0 {
            at -= 1;
        }
        out.insert(at, entry);
        return out.join("\n");
    }
    // no [dependencies] section yet
    out.push("");
    out.push("[dependencies]");
    out.push(entry);
    return out.join("\n");
}

/// Remove a dependency line; leaves the rest of the document untouched.
public fn remove_dependency(manifest_text: string, name: string) -> string {
    let normalized = string(manifest_text).replace("\r\n", "\n");
    let lines = normalized.split("\n");
    let out = list();
    let in_deps = false;
    let i = 0;
    while i < len(lines) {
        let line = string(lines[i]);
        let t = line.trim();
        if t.starts_with("[") and t.ends_with("]") {
            in_deps = t == "[dependencies]";
            out.push(line);
            i += 1;
            continue;
        }
        if in_deps {
            let eq = t.index_of("=");
            if eq > 0 {
                let key = t.slice(0, eq).trim();
                if key == string(name) {
                    i += 1;
                    continue;
                }
            }
        }
        out.push(line);
        i += 1;
    }
    return out.join("\n");
}

/// Render the full dependency table for `spkm init` templates.
public fn init_manifest(name: string) -> string {
    let lines = list();
    lines.push("[package]");
    lines.push("name = \"" + name + "\"");
    lines.push("version = \"0.1.0\"");
    lines.push("entry = \"src/main.mt\"");
    lines.push("description = \"\"");
    lines.push("license = \"MIT\"");
    lines.push("");
    lines.push("[dependencies]");
    return lines.join("\n") + "\n";
}

public fn init_main(name: string) -> string {
    let lines = list();
    lines.push("// " + name + " — created by spkm init");
    lines.push("");
    lines.push("fn main() {");
    lines.push("    println(\"hello from " + name + "\");");
    lines.push("    return 0;");
    lines.push("}");
    return lines.join("\n") + "\n";
}
