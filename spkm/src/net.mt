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

/// GET a URL, returning map(status, body, body_bytes, url).
/// Follows up to 5 redirects (validating each hop), retries transient
/// failures. Fail-closed on guards.
public fn get(url: string) {
    return get_with_origin(url, "");
}

public fn get_with_origin(url: string, allowed_origin: string) {
    let v = validate_url_with_origin(url, allowed_origin);
    if v.is_err() {
        return v;
    }
    let u = string(v.unwrap()).lower();
    if u.starts_with("https://") and not tls_available() {
        return err("this build has no TLS stack (zero-dependency core): https fetches need the installed spid3r toolchain (`spid3r run`), or a toolchain rebuilt with --features tls");
    }
    let current = string(v.unwrap());
    let hops = 0;
    let attempt = 0;
    let last_err = "";
    while attempt < 3 {
        let res = http_fetch("GET", current);
        if res.is_ok() {
            let cap = res.unwrap();
            let status = int(cap["status"]);
            if status == 301 or status == 302 or status == 303 or status == 307 or status == 308 {
                if cap.has("headers") {
                    let hdrs = cap["headers"];
                    if hdrs.has("location") {
                        let loc = util.clean_str(hdrs["location"]);
                        if len(loc) == 0 {
                            return err("redirect without location for " + current);
                        }
                        // resolve relative locations against the current URL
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
                }
                return err("HTTP " + string(status) + " without location for " + current);
            }
            if status >= 200 and status < 300 {
                return ok(map(
                    "status", status,
                    "body", string(cap["body"]),
                    "body_bytes", cap["body_bytes"],
                    "url", current
                ));
            }
            if status >= 500 and attempt < 2 {
                attempt += 1;
                continue;
            }
            return err("HTTP " + string(status) + " for " + current);
        }
        last_err = string(res.unwrap_err());
        attempt += 1;
    }
    return err("fetch failed after retries: " + last_err + " (" + string(url) + ")");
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
