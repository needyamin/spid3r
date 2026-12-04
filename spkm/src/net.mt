// net.mt — guarded HTTP layer for spkm.
//
// Every outbound request passes validate_url(): only http/https, and
// localhost / loopback / private / reserved hosts are refused (SSRF hardening).

import "util" as util;

/// Validate a fetch URL. Returns ok(normalized_url) or err.
public fn validate_url(url: string) {
    return validate_url_with_origin(url, "");
}

/// Validate a fetch URL, optionally permitting the explicitly configured
/// registry origin (e.g. a local development registry) while still blocking
/// SSRF to any other private/loopback host.
public fn validate_url_with_origin(url: string, allowed_origin: string) {
    let u = string(url).trim();
    if len(u) == 0 {
        return err("empty URL");
    }
    // scheme
    let scheme_end = u.index_of("://");
    if scheme_end <= 0 {
        return err("URL missing scheme: " + u);
    }
    let scheme = u.slice(0, scheme_end).lower();
    if scheme != "http" and scheme != "https" {
        return err("URL scheme must be http or https: " + u);
    }
    let rest = u.slice(scheme_end + 3, len(u));
    // extract authority: everything before first '/', '?' or '#'
    let auth_end = len(rest);
    let slash = rest.index_of("/");
    if slash >= 0 and slash < auth_end {
        auth_end = slash;
    }
    let qmark = rest.index_of("?");
    if qmark >= 0 and qmark < auth_end {
        auth_end = qmark;
    }
    let hash_i = rest.index_of("#");
    if hash_i >= 0 and hash_i < auth_end {
        auth_end = hash_i;
    }
    let host_part = rest.slice(0, auth_end);
    if len(host_part) == 0 {
        return err("URL missing host: " + u);
    }
    // credentials in authority are a credential-leak + parsing hazard
    if host_part.index_of("@") >= 0 {
        return err("URL contains credentials — refused: " + u);
    }
    // strip port (handling IPv6 literals like [::1]:8080)
    let host = host_part;
    if host_part.starts_with("[") {
        let rb = host_part.index_of("]");
        if rb < 0 {
            return err("URL has malformed IPv6 host: " + u);
        }
        host = host_part.slice(0, rb + 1);
        if rb + 1 < len(host_part) {
            if host_part.slice(rb + 1, rb + 2) != ":" {
                return err("URL has invalid IPv6 port separator: " + u);
            }
            let port_txt = host_part.slice(rb + 2, len(host_part));
            let port = util.to_int_or(port_txt, -1);
            if port < 1 or port > 65535 {
                return err("URL has invalid port: " + u);
            }
        }
    } else {
        let colon = host_part.index_of(":");
        if colon > 0 {
            host = host_part.slice(0, colon);
            let port_txt = host_part.slice(colon + 1, len(host_part));
            let port = util.to_int_or(port_txt, -1);
            if port < 1 or port > 65535 {
                return err("URL has invalid port: " + u);
            }
        }
    }
    host = host.lower();
    if len(string(allowed_origin)) > 0 {
        if origin_of(u).lower() == string(allowed_origin).lower() {
            return ok(u);
        }
    }
    if not host_allowed(host) {
        return err("URL host is not allowed (private/localhost/reserved): " + u);
    }
    return ok(u);
}

fn host_allowed(host: string) -> bool {
    let h = string(host).trim().lower();
    if len(h) == 0 {
        return false;
    }
    // localhost variants
    if h == "localhost" or h.ends_with(".localhost") or h == "local" or h.ends_with(".local") or h == "internal" or h.ends_with(".internal") {
        return false;
    }
    // metadata / cloud endpoints by name
    if h == "metadata.google.internal" or h == "instance-data" {
        return false;
    }
    // IPv6 literal
    if h.starts_with("[") and h.ends_with("]") {
        let v6 = h.slice(1, len(h) - 1).lower();
        if v6 == "::" or v6 == "::1" {
            return false;
        }
        if v6.starts_with("fc") or v6.starts_with("fd") {
            return false;  // unique local
        }
        if v6.starts_with("fe80") {
            return false;  // link-local
        }
        if v6.starts_with("::ffff:") {
            // IPv4-mapped — recheck as IPv4
            return ipv4_allowed(v6.slice(7, len(v6)));
        }
        return true;
    }
    // IPv4 dotted quad?
    let quads = h.split(".");
    if len(quads) == 4 {
        let all_numeric = true;
        let i = 0;
        while i < 4 {
            let q = util.to_int_or(string(quads[i]).trim(), -1);
            if q < 0 or q > 255 {
                all_numeric = false;
            }
            i += 1;
        }
        if all_numeric {
            return ipv4_allowed(h);
        }
    }
    // hostname shape check
    let i = 0;
    while i < len(h) {
        let c = h.slice(i, i + 1);
        let okc = c >= "a" and c <= "z" or c >= "0" and c <= "9" or c == "." or c == "-" or c == "_";
        if not okc {
            return false;
        }
        i += 1;
    }
    return true;
}

fn ipv4_allowed(h: string) -> bool {
    let quads = h.split(".");
    if len(quads) != 4 {
        return false;
    }
    let a = util.to_int_or(string(quads[0]), -1);
    let b = util.to_int_or(string(quads[1]), -1);
    if a < 0 {
        return false;
    }
    if a == 0 or a == 127 or a == 10 {
        return false;              // loopback / this-network / private
    }
    if a == 169 and b == 254 {
        return false;              // link-local
    }
    if a == 172 and b >= 16 and b <= 31 {
        return false;              // private
    }
    if a == 192 and b == 168 {
        return false;              // private
    }
    if a == 100 and b >= 64 and b <= 127 {
        return false;              // CGNAT
    }
    if a == 198 and (b == 18 or b == 19) {
        return false;              // benchmarking
    }
    if a == 192 and b == 0 and util.to_int_or(string(quads[2]), -1) == 0 {
        return false;              // ietf assignment
    }
    if a == 192 and b == 0 and util.to_int_or(string(quads[2]), -1) == 2 {
        return false;              // test-net
    }
    if a == 198 and b == 51 and util.to_int_or(string(quads[2]), -1) == 100 {
        return false;              // test-net-2
    }
    if a == 203 and b == 0 and util.to_int_or(string(quads[2]), -1) == 113 {
        return false;              // test-net-3
    }
    if a >= 224 {
        return false;              // multicast / reserved
    }
    return true;
}

/// TLS capability probe: the zero-dependency runtime core (AOT builds and
/// --bundle-runtime bundles) ships without a TLS stack; only the installed
/// toolchain (spid3r run/gui) has https. Checking up front gives callers a
/// clear, actionable error instead of a failed fetch deep in a command.
public fn tls_available() -> bool {
    let info = spid3rinfo();
    if not info.has("Features") {
        return true;  // unknown — let the fetch decide
    }
    let feats = info["Features"];
    if not feats.has("tls") {
        return true;
    }
    return string(feats["tls"]).lower() == "enabled";
}

/// Case-insensitive header lookup on a response header map.
fn header_get(hdrs: map, want_lower: string) -> string {
    if hdrs.has(want_lower) {
        return util.clean_str(hdrs[want_lower]);
    }
    let ks = hdrs.keys();
    let i = 0;
    while i < len(ks) {
        let k = string(ks[i]);
        if k.lower() == want_lower {
            return util.clean_str(hdrs[k]);
        }
        i += 1;
    }
    return "";
}

/// Parse HTTP Retry-After seconds (integer form); falls back to 60s.
public fn parse_retry_after(raw: string) -> int {
    let s = string(raw).trim();
    if len(s) == 0 {
        return 60;
    }
    let n = util.to_int_or(s, -1);
    if n >= 0 {
        if n > 600 {
            return 600;
        }
        return n;
    }
    return 60;
}

/// Classify a net.mt error string into "rate_limited", "offline", or "http_error".
public fn classify_error(msg: string) -> string {
    let s = string(msg).lower();
    if s.contains("rate_limited") or s.contains("http 429") {
        return "rate_limited";
    }
    if s.contains("offline:") or s.contains("fetch failed") or s.contains("connect") or s.contains("dns") or s.contains("timed out") or s.contains("timeout") {
        return "offline";
    }
    return "http_error";
}

/// Extract retry_after seconds embedded in a "rate_limited(retry_after=N): ..." error.
public fn extract_retry_after(msg: string) -> int {
    let s = string(msg);
    let idx = s.index_of("retry_after=");
    if idx < 0 {
        return 60;
    }
    let rest = s.slice(idx + 12, len(s));
    let end = rest.index_of(")");
    if end <= 0 {
        return 60;
    }
    return parse_retry_after(rest.slice(0, end));
}

/// GET a URL, returning map(status, body, body_bytes, url, etag, last_modified, not_modified).
/// Follows up to 5 redirects (validating each hop), honors 304 Not Modified,
/// retries transient 5xx/network failures with exponential backoff, and honors
/// HTTP 429 Retry-After (short delays retried; long delays return rate_limited
/// immediately for mirror/cache failover).
public fn get(url: string) {
    return get_conditional(url, "", map());
}

public fn get_with_origin(url: string, allowed_origin: string) {
    return get_conditional(url, allowed_origin, map());
}

public fn get_conditional(url: string, allowed_origin: string, req_headers: map) {
    let v = validate_url_with_origin(url, allowed_origin);
    if v.is_err() {
        return v;
    }
    let u = string(v.unwrap()).lower();
    if u.starts_with("https://") and not tls_available() {
        return err("this build has no TLS stack (zero-dependency core): https fetches need the installed spid3r toolchain (`spid3r run`), or a toolchain rebuilt with --features tls");
    }
    let current = string(v.unwrap());
    let initial_origin = origin_of(current).lower();
    let hops = 0;
    let attempt = 0;
    let last_err = "";
    let fetch_opts = map("follow_redirects", false);
    while attempt < 3 {
        let send_hdrs = map("User-Agent", util.USER_AGENT);
        if req_headers != null and origin_of(current).lower() == initial_origin {
            let rks = req_headers.keys();
            let hi = 0;
            while hi < len(rks) {
                let hk = string(rks[hi]);
                let hv = util.clean_str(req_headers[hk]);
                if len(hv) > 0 {
                    send_hdrs.set(hk, hv);
                }
                hi += 1;
            }
        }
        let res = http_fetch("GET", current, send_hdrs, null, fetch_opts);
        if res.is_ok() {
            let cap = res.unwrap();
            let status = int(cap["status"]);
            let resp_hdrs = map();
            if cap.has("headers") {
                if cap["headers"] != null {
                    resp_hdrs = cap["headers"];
                }
            }
            if status == 301 or status == 302 or status == 303 or status == 307 or status == 308 {
                let loc = header_get(resp_hdrs, "location");
                if len(loc) == 0 {
                    return err("HTTP " + string(status) + " without location for " + current);
                }
                if not loc.contains("://") {
                    let base_orig = origin_of(current);
                    if loc.starts_with("/") and base_orig.ends_with("/") {
                        loc = base_orig.slice(0, len(base_orig) - 1) + loc;
                    } else {
                        loc = base_orig + loc;
                    }
                }
                let guard = validate_url_with_origin(loc, allowed_origin);
                if guard.is_err() {
                    return err("redirect target refused: " + string(guard.unwrap_err()));
                }
                current = string(guard.unwrap());
                hops += 1;
                if hops > 5 {
                    return err("too many redirects for " + string(url));
                }
                attempt = 0;
                continue;
            }
            let etag = header_get(resp_hdrs, "etag");
            let last_mod = header_get(resp_hdrs, "last-modified");
            if status == 304 {
                return ok(map(
                    "status", 304,
                    "not_modified", true,
                    "etag", etag,
                    "last_modified", last_mod,
                    "headers", resp_hdrs,
                    "url", current
                ));
            }
            if status >= 200 and status < 300 {
                return ok(map(
                    "status", status,
                    "not_modified", false,
                    "body", string(cap["body"]),
                    "body_bytes", cap["body_bytes"],
                    "etag", etag,
                    "last_modified", last_mod,
                    "headers", resp_hdrs,
                    "url", current
                ));
            }
            if status == 429 {
                let ra = parse_retry_after(header_get(resp_hdrs, "retry-after"));
                if ra <= 8 and attempt < 2 {
                    let wait_ms = ra * 1000;
                    if wait_ms < 250 {
                        wait_ms = 250 * (attempt + 1);
                    }
                    sleep_ms(wait_ms);
                    attempt += 1;
                    continue;
                }
                return err("rate_limited(retry_after=" + string(ra) + "): HTTP 429 for " + current);
            }
            if (status == 502 or status == 503 or status == 504 or status >= 500) and attempt < 2 {
                let wait_ms = 250;
                if attempt == 1 {
                    wait_ms = 750;
                }
                sleep_ms(wait_ms);
                attempt += 1;
                continue;
            }
            return err("http_error(" + string(status) + "): HTTP " + string(status) + " for " + current);
        }
        last_err = string(res.unwrap_err());
        if attempt < 2 {
            let wait_ms = 250;
            if attempt == 1 {
                wait_ms = 750;
            }
            sleep_ms(wait_ms);
        }
        attempt += 1;
    }
    return err("offline: fetch failed after retries: " + last_err + " (" + string(url) + ")");
}

public fn origin_of(url: string) -> string {
    let u = string(url);
    let scheme_end = u.index_of("://");
    if scheme_end < 0 {
        return u;
    }
    let rest = u.slice(scheme_end + 3, len(u));
    let slash = rest.index_of("/");
    if slash < 0 {
        return u + "/";
    }
    return u.slice(0, scheme_end + 3 + slash + 1);
}

/// GET text with a friendly error wrapper.
public fn get_text(url: string) {
    return get_text_from(url, "");
}

public fn get_text_from(url: string, allowed_origin: string) {
    let res = get_with_origin(url, allowed_origin);
    if res.is_err() {
        return res;
    }
    return ok(string(res.unwrap()["body"]));
}

/// GET bytes.
public fn get_bytes(url: string) {
    return get_bytes_from(url, "");
}

public fn get_bytes_from(url: string, allowed_origin: string) {
    let res = get_with_origin(url, allowed_origin);
    if res.is_err() {
        return res;
    }
    return ok(res.unwrap()["body_bytes"]);
}
