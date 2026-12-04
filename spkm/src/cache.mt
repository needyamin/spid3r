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

public const DEFAULT_TTL_SECS: int = 300;
public const ICON_TTL_SECS: int = 86400;
public const MAX_ICON_BYTES: int = 65536;

// Tracks mutable index paths already refreshed in the current process so
// repeated lookups (e.g. during resolution) don't re-fetch the same index.
let session_refreshed: map = map();

fn unix_now_s() -> int {
    return int(unix_ms() / 1000);
}

fn rel_cache_path(base: string, rel_path: string) -> string {
    let clean = string(rel_path).replace("\\", "/");
    while clean.starts_with("/") {
        clean = clean.slice(1, len(clean));
    }
    return cache_root() + "/" + registry_dir_name(base) + "/" + clean;
}

fn meta_path_for(cache_path: string) -> string {
    return cache_path + ".meta";
}

fn read_meta(cache_path: string) -> map {
    let mp = meta_path_for(cache_path);
    if not file_exists(mp) {
        return map("etag", "", "last_modified", "", "fetched_at", 0);
    }
    let r = util.read_text(mp);
    if r.is_err() {
        return map("etag", "", "last_modified", "", "fetched_at", 0);
    }
    try {
        let parsed = json_parse(string(r.unwrap()));
        if parsed.is_ok() {
            let m = parsed.unwrap();
            if type_of(m) == "map" {
                return map(
                    "etag", util.o_str(m, "etag", ""),
                    "last_modified", util.o_str(m, "last_modified", ""),
                    "fetched_at", util.o_int(m, "fetched_at", 0)
                );
            }
        }
    } catch (_e) {}
    return map("etag", "", "last_modified", "", "fetched_at", 0);
}

fn write_meta(cache_path: string, etag: string, last_mod: string, fetched_at: int) {
    let mp = meta_path_for(cache_path);
    let payload = json_stringify(map(
        "etag", string(etag),
        "last_modified", string(last_mod),
        "fetched_at", fetched_at
    ));
    util.write_text(mp, payload);
}

fn cooldown_path(base: string) -> string {
    return cache_root() + "/" + registry_dir_name(base) + "/.cooldown";
}

/// Remaining seconds in a 429 rate-limit cooldown for `base` (0 if active).
public fn cooldown_remaining(base: string) -> int {
    let cp = cooldown_path(base);
    if not file_exists(cp) {
        return 0;
    }
    let r = util.read_text(cp);
    if r.is_err() {
        return 0;
    }
    let until_s = util.to_int_or(util.clean_str(r.unwrap()), 0);
    let rem = until_s - unix_now_s();
    if rem <= 0 {
        return 0;
    }
    return rem;
}

/// Record a rate-limit cooldown window for `base` (clamped to [15s, 600s]).
public fn record_cooldown(base: string, retry_after_s: int) {
    let secs = retry_after_s;
    if secs < 15 {
        secs = 15;
    }
    if secs > 600 {
        secs = 600;
    }
    let cp = cooldown_path(base);
    let md = util.mkdirs(dirname(cp));
    if md.is_ok() {
        util.write_text(cp, string(unix_now_s() + secs));
    }
}

/// Clear any active cooldown after a successful response from `base`.
public fn clear_cooldown(base: string) {
    let cp = cooldown_path(base);
    if file_exists(cp) {
        try {
            file_delete(cp);
        } catch (_e) {}
    }
}

/// Clear per-process session refresh tracking (used by explicit GUI Refresh).
public fn reset_session_refresh() {
    session_refreshed = map();
}

/// Read a cached text file strictly from disk (0 network I/O).
public fn read_cached_text(base: string, rel_path: string) {
    let cache_path = rel_cache_path(base, rel_path);
    if not file_exists(cache_path) {
        return err("not cached");
    }
    let r = util.read_text(cache_path);
    if r.is_err() {
        return r;
    }
    let meta = read_meta(cache_path);
    let age_s = 0;
    let fa = int(meta["fetched_at"]);
    if fa > 0 {
        age_s = unix_now_s() - fa;
        if age_s < 0 {
            age_s = 0;
        }
    }
    return ok(map(
        "text", string(r.unwrap()),
        "from_cache", true,
        "stale", false,
        "age_s", age_s,
        "path", cache_path
    ));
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
    let rem = cooldown_remaining(base);
    if rem > 0 {
        return err("rate_limited(retry_after=" + string(rem) + "): registry in cooldown (" + url + ")");
    }
    let res2 = net.get_text_from(url, net.origin_of(base));
    if res2.is_err() {
        let emsg = string(res2.unwrap_err());
        if net.classify_error(emsg) == "rate_limited" {
            record_cooldown(base, net.extract_retry_after(emsg));
        }
        return err("registry fetch failed: " + emsg);
    }
    clear_cooldown(base);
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
/// registry.toml) with TTL freshness, ETag / If-None-Match (304), 429 cooldown
/// circuit breaker, and graceful stale-cache fallback.
public fn fetch_text_fresh(base: string, rel_path: string, offline: bool) {
    return fetch_text_fresh_opts(base, rel_path, offline, false, DEFAULT_TTL_SECS);
}

public fn fetch_text_fresh_opts(base: string, rel_path: string, offline: bool, force_refresh: bool, ttl_secs: int) {
    let url = base + "/" + rel_path;
    let cache_path = rel_cache_path(base, rel_path);
    let session_key = base + "|" + rel_path;
    let has_cached = file_exists(cache_path);
    let meta = read_meta(cache_path);
    let now_s = unix_now_s();

    if offline {
        if has_cached {
            let res = util.read_text(cache_path);
            if res.is_ok() {
                return ok(map(
                    "text", string(res.unwrap()),
                    "from_cache", true,
                    "stale", false,
                    "mode", "offline",
                    "reason", "offline mode",
                    "path", cache_path
                ));
            }
        }
        return err("offline mode: not cached: " + url);
    }

    if not force_refresh and has_cached {
        let fa = int(meta["fetched_at"]);
        let fresh_by_ttl = fa > 0 and ttl_secs > 0 and (now_s - fa) < ttl_secs;
        if session_refreshed.has(session_key) or fresh_by_ttl {
            let res = util.read_text(cache_path);
            if res.is_ok() {
                return ok(map(
                    "text", string(res.unwrap()),
                    "from_cache", true,
                    "stale", false,
                    "mode", "fresh_cache",
                    "reason", "",
                    "path", cache_path
                ));
            }
        }
    }

    // Circuit breaker: skip hitting a rate-limited host while in cooldown
    let rem = cooldown_remaining(base);
    if rem > 0 {
        let cmsg = "rate_limited(retry_after=" + string(rem) + "): registry in cooldown (" + string(rem) + "s)";
        if has_cached {
            let cached = util.read_text(cache_path);
            if cached.is_ok() {
                return ok(map(
                    "text", string(cached.unwrap()),
                    "from_cache", true,
                    "stale", true,
                    "mode", "rate_limited",
                    "reason", cmsg,
                    "path", cache_path
                ));
            }
        }
        return err("registry fetch failed: " + cmsg);
    }

    // Conditional request headers when a cached body exists
    let req_hdrs = map();
    if has_cached {
        let et = string(meta["etag"]);
        let lm = string(meta["last_modified"]);
        if len(et) > 0 {
            req_hdrs.set("If-None-Match", et);
        }
        if len(lm) > 0 {
            req_hdrs.set("If-Modified-Since", lm);
        }
    }

    let res2 = net.get_conditional(url, net.origin_of(base), req_hdrs);
    if res2.is_ok() {
        let cap = res2.unwrap();
        clear_cooldown(base);
        session_refreshed.set(session_key, true);
        if bool(cap["not_modified"]) and has_cached {
            let cached = util.read_text(cache_path);
            if cached.is_ok() {
                let new_et = util.o_str(cap, "etag", string(meta["etag"]));
                let new_lm = util.o_str(cap, "last_modified", string(meta["last_modified"]));
                write_meta(cache_path, new_et, new_lm, unix_now_s());
                return ok(map(
                    "text", string(cached.unwrap()),
                    "from_cache", true,
                    "stale", false,
                    "mode", "revalidated",
                    "reason", "",
                    "path", cache_path
                ));
            }
        }
        let text = string(cap["body"]);
        let dir = dirname(cache_path);
        let md = util.mkdirs(dir);
        if md.is_ok() {
            util.write_text(cache_path, text);
            write_meta(
                cache_path,
                util.o_str(cap, "etag", ""),
                util.o_str(cap, "last_modified", ""),
                unix_now_s()
            );
        }
        return ok(map(
            "text", text,
            "from_cache", false,
            "stale", false,
            "mode", "online",
            "reason", "",
            "path", cache_path
        ));
    }

    let emsg = string(res2.unwrap_err());
    let kind = net.classify_error(emsg);
    if kind == "rate_limited" {
        record_cooldown(base, net.extract_retry_after(emsg));
    }
    // Network / rate-limit failure: gracefully serve verified disk cache if present
    if has_cached {
        let cached = util.read_text(cache_path);
        if cached.is_ok() {
            return ok(map(
                "text", string(cached.unwrap()),
                "from_cache", true,
                "stale", true,
                "mode", kind,
                "reason", emsg,
                "path", cache_path
            ));
        }
    }
    return err("registry fetch failed: " + emsg);
}

/// Validate a same-origin relative package icon path (no URLs, no traversal,
/// raster image extensions only).
public fn valid_icon_rel_path(rel: string) -> bool {
    let s = string(rel).trim();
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

/// Detect raster image MIME type strictly from file magic bytes (never trusts
/// file extensions or Content-Type headers). Returns "" for unknown/unsafe data.
public fn detect_raster_mime(data) -> string {
    let n = len(data);
    if n < 12 or n > MAX_ICON_BYTES {
        return "";
    }
    // PNG: 89 50 4E 47 0D 0A 1A 0A
    if int(data[0]) == 137 and int(data[1]) == 80 and int(data[2]) == 78 and int(data[3]) == 71 and int(data[4]) == 13 and int(data[5]) == 10 and int(data[6]) == 26 and int(data[7]) == 10 {
        return "image/png";
    }
    // JPEG: FF D8 FF
    if int(data[0]) == 255 and int(data[1]) == 216 and int(data[2]) == 255 {
        return "image/jpeg";
    }
    // GIF: 47 49 46 38 ("GIF8")
    if int(data[0]) == 71 and int(data[1]) == 73 and int(data[2]) == 70 and int(data[3]) == 56 {
        return "image/gif";
    }
    // WebP: RIFF....WEBP
    if int(data[0]) == 82 and int(data[1]) == 73 and int(data[2]) == 70 and int(data[3]) == 70 and int(data[8]) == 87 and int(data[9]) == 69 and int(data[10]) == 66 and int(data[11]) == 80 {
        return "image/webp";
    }
    return "";
}

fn bytes_to_data_uri(data) -> string {
    let mime = detect_raster_mime(data);
    if len(mime) == 0 {
        return "";
    }
    return "data:" + mime + ";base64," + base64_encode(data);
}

/// Read an already-cached package icon strictly from disk as a verified data URI.
public fn read_cached_icon_data_uri(base: string, icon_rel: string) -> string {
    if not valid_icon_rel_path(icon_rel) {
        return "";
    }
    let cache_path = rel_cache_path(base, icon_rel);
    if not file_exists(cache_path) {
        return "";
    }
    let rb = read_bytes(cache_path);
    if rb.is_err() {
        return "";
    }
    return bytes_to_data_uri(rb.unwrap());
}

/// Fetch & cache a same-origin registry package icon (`<pkg>/icon.<ext>`),
/// returning a magic-byte-verified `data:image/...;base64,...` URI or "" on miss/error.
public fn fetch_icon_data_uri(base: string, icon_rel: string, offline: bool) -> string {
    if not valid_icon_rel_path(icon_rel) {
        return "";
    }
    let cache_path = rel_cache_path(base, icon_rel);
    let has_cached = file_exists(cache_path);
    let meta = read_meta(cache_path);
    let now_s = unix_now_s();

    if has_cached {
        let fa = int(meta["fetched_at"]);
        if offline or (fa > 0 and (now_s - fa) < ICON_TTL_SECS) {
            let rb = read_bytes(cache_path);
            if rb.is_ok() {
                return bytes_to_data_uri(rb.unwrap());
            }
        }
    }
    if offline or cooldown_remaining(base) > 0 {
        if has_cached {
            let rb = read_bytes(cache_path);
            if rb.is_ok() {
                return bytes_to_data_uri(rb.unwrap());
            }
        }
        return "";
    }

    let req_hdrs = map();
    if has_cached {
        let et = string(meta["etag"]);
        if len(et) > 0 {
            req_hdrs.set("If-None-Match", et);
        }
    }
    let url = base + "/" + icon_rel;
    let res = net.get_conditional(url, net.origin_of(base), req_hdrs);
    if res.is_err() {
        let emsg = string(res.unwrap_err());
        if net.classify_error(emsg) == "rate_limited" {
            record_cooldown(base, net.extract_retry_after(emsg));
        }
        if has_cached {
            let rb = read_bytes(cache_path);
            if rb.is_ok() {
                return bytes_to_data_uri(rb.unwrap());
            }
        }
        return "";
    }
    let cap = res.unwrap();
    if bool(cap["not_modified"]) and has_cached {
        let rb = read_bytes(cache_path);
        if rb.is_ok() {
            write_meta(cache_path, util.o_str(cap, "etag", string(meta["etag"])), util.o_str(cap, "last_modified", string(meta["last_modified"])), unix_now_s());
            return bytes_to_data_uri(rb.unwrap());
        }
    }
    let data = cap["body_bytes"];
    let uri = bytes_to_data_uri(data);
    if len(uri) == 0 {
        return "";
    }
    let md = util.mkdirs(dirname(cache_path));
    if md.is_ok() {
        write_bytes(cache_path, data);
        write_meta(cache_path, util.o_str(cap, "etag", ""), util.o_str(cap, "last_modified", ""), unix_now_s());
    }
    return uri;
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
