// cache.mt — content-addressed global cache for spkm.
//
// Layout: <cache>/<registry-hash>/<name>/<version>/pkg.tar
//                   …/<name>/<version>/release.toml (+ .sig)
//                   …/<name>/<version>/sha256.txt (+ .sig)
//                   …/<name>/index.txt (+ .sig)
//                   <cache>/catalog-<hash>.txt
//
// Default cache root: ~/.spkm/cache (override: SPKM_CACHE).

import "util" as util;
import "net" as net;

public fn cache_root() -> string {
    let override_env = env("SPKM_CACHE");
    if override_env.is_some() {
        let p = util.clean_str(override_env.unwrap());
        if len(p) > 0 {
            return p;
        }
    }
    let home = home_dir();
    if len(home) == 0 {
        return ".spkm-cache";
    }
    return home + "/.spkm/cache";
}

public fn home_dir() -> string {
    let up = env("USERPROFILE");
    if up.is_some() {
        let p = util.clean_str(up.unwrap());
        if len(p) > 0 {
            return p;
        }
    }
    let h = env("HOME");
    if h.is_some() {
        let p = util.clean_str(h.unwrap());
        if len(p) > 0 {
            return p;
        }
    }
    return "";
}

/// Stable 16-hex-char directory name for a registry base URL.
public fn registry_dir_name(base: string) -> string {
    let full = sha256(string(base));
    return full.slice(0, 16);
}

/// Directory for one package (per registry).
public fn pkg_dir(base: string, name: string) -> string {
    return cache_root() + "/" + registry_dir_name(base) + "/" + name;
}

public fn version_dir(base: string, name: string, version: string) -> string {
    return pkg_dir(base, name) + "/" + version;
}

/// Ensure the version directory exists.
public fn ensure_version_dir(base: string, name: string, version: string) {
    let dir = version_dir(base, name, version);
    let made = util.mkdirs(dir);
    if made.is_err() {
        return made;
    }
    return ok(dir);
}

// Tracks mutable index paths already refreshed in the current process so
// repeated lookups (e.g. during resolution) don't re-fetch the same index.
let session_refreshed: map = map();

fn rel_cache_path(base: string, rel_path: string) -> string {
    let clean = string(rel_path).replace("\\", "/");
    while clean.starts_with("/") {
        clean = clean.slice(1, len(clean));
    }
    return cache_root() + "/" + registry_dir_name(base) + "/" + clean;
}

/// Fetch an immutable registry text file (cache-first, e.g. versioned
/// spider.toml, release.toml, sha256.txt, .sig).
public fn fetch_text(base: string, rel_path: string, offline: bool) {
    let url = base + "/" + rel_path;
    let cache_path = rel_cache_path(base, rel_path);

    if file_exists(cache_path) {
        let res = util.read_text(cache_path);
        if res.is_ok() {
            return ok(map("text", string(res.unwrap()), "from_cache", true, "path", cache_path));
        }
    }
    if offline {
        return err("offline mode: not cached: " + url);
    }
    let res2 = net.get_text_from(url, net.origin_of(base));
    if res2.is_err() {
        return err("registry fetch failed: " + string(res2.unwrap_err()));
    }
    let text = string(res2.unwrap());
    let dir = dirname(cache_path);
    let md = util.mkdirs(dir);
    if md.is_err() {
        return ok(map("text", text, "from_cache", false, "path", ""));
    }
    util.write_text(cache_path, text);
    return ok(map("text", text, "from_cache", false, "path", cache_path));
}

/// Fetch a mutable registry index file (catalog.txt, <pkg>/index.txt,
/// registry.toml). When online, refreshes once per process and falls back to
/// cache on transient network failure; when offline, reads cache only.
public fn fetch_text_fresh(base: string, rel_path: string, offline: bool) {
    let url = base + "/" + rel_path;
    let cache_path = rel_cache_path(base, rel_path);
    let session_key = base + "|" + rel_path;

    if offline or session_refreshed.has(session_key) {
        if file_exists(cache_path) {
            let res = util.read_text(cache_path);
            if res.is_ok() {
                return ok(map("text", string(res.unwrap()), "from_cache", true, "path", cache_path));
            }
        }
        if offline {
            return err("offline mode: not cached: " + url);
        }
    }

    let res2 = net.get_text_from(url, net.origin_of(base));
    if res2.is_ok() {
        let text = string(res2.unwrap());
        let dir = dirname(cache_path);
        let md = util.mkdirs(dir);
        if md.is_ok() {
            util.write_text(cache_path, text);
        }
        session_refreshed.set(session_key, true);
        return ok(map("text", text, "from_cache", false, "path", cache_path));
    }
    // network failed: fall back to cached copy if available
    if file_exists(cache_path) {
        let cached = util.read_text(cache_path);
        if cached.is_ok() {
            return ok(map("text", string(cached.unwrap()), "from_cache", true, "path", cache_path));
        }
    }
    return err("registry fetch failed: " + string(res2.unwrap_err()));
}

/// Fetch binary content through the cache (tarballs).
public fn fetch_bytes(base: string, rel_path: string, offline: bool) {
    let url = base + "/" + rel_path;
    let cache_path = rel_cache_path(base, rel_path);

    if file_exists(cache_path) {
        let res = read_bytes(cache_path);
        if res.is_ok() {
            return ok(map("bytes", res.unwrap(), "from_cache", true, "path", cache_path));
        }
    }
    if offline {
        return err("offline mode: not cached: " + url);
    }
    let res2 = net.get_bytes_from(url, net.origin_of(base));
    if res2.is_err() {
        return err("registry fetch failed: " + string(res2.unwrap_err()));
    }
    let data = res2.unwrap();
    let dir = dirname(cache_path);
    let md = util.mkdirs(dir);
    if md.is_ok() {
        write_bytes(cache_path, data);
    }
    return ok(map("bytes", data, "from_cache", false, "path", cache_path));
}

/// Cache statistics for `spkm cache list`.
public fn stats() {
    let root = cache_root();
    if not is_dir(root) {
        return ok(map("exists", false, "entries", 0, "bytes", 0, "root", root));
    }
    let wf = util.walk_files(root);
    if wf.is_err() {
        return ok(map("exists", true, "entries", 0, "bytes", 0, "root", root));
    }
    let files = wf.unwrap();
    let total = 0;
    let i = 0;
    while i < len(files) {
        let sz = file_size(path_join(root, string(files[i])));
        if sz.is_ok() {
            total += int(sz.unwrap());
        }
        i += 1;
    }
    return ok(map("exists", true, "entries", len(files), "bytes", total, "root", root));
}

/// Empty the cache. Returns ok(entries_removed).
public fn clear() {
    let root = cache_root();
    let st = stats();
    let removed = 0;
    if st.is_ok() {
        removed = int(st.unwrap()["entries"]);
    }
    if is_dir(root) {
        util.rmtree(root);
    }
    return ok(removed);
}
