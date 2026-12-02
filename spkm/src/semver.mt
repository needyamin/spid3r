// semver.mt — Semantic Versioning for spkm.
//
// Versions: MAJOR.MINOR.PATCH (pre-release tolerated on parse, sorted after
// the release). Constraints: "^1.2" (same major, >= minor), ">=1.2.3",
// "=1.2.3" / "1.2.3" (exact), "1.*" / "1.2.*" wildcards, and comma-joined
// AND-ranges like ">=1.0,<2.0".

// ---------------------------------------------------------------------------
// version parsing
// ---------------------------------------------------------------------------

/// Parse "1.2.3-beta.2" into map(major, minor, patch, pre, ok).
public fn parse_version(v: string) -> map {
    let s = string(v).trim();
    let out = map("major", 0, "minor", 0, "patch", 0, "pre", "", "ok", false);
    if len(s) == 0 {
        return out;
    }
    if s.starts_with("v") or s.starts_with("V") {
        s = s.slice(1, len(s));
    }
    // split off pre-release / build metadata
    let core = s;
    let pre = "";
    let dash = s.index_of("-");
    if dash > 0 {
        core = s.slice(0, dash);
        let rest = s.slice(dash + 1, len(s));
        let plus = rest.index_of("+");
        if plus >= 0 {
            rest = rest.slice(0, plus);
        }
        pre = rest;
    } else {
        let plus = s.index_of("+");
        if plus > 0 {
            core = s.slice(0, plus);
        }
    }
    let parts = core.split(".");
    if len(parts) < 1 or len(parts) > 3 {
        return out;
    }
    let nums = list();
    let i = 0;
    while i < len(parts) {
        let p = string(parts[i]).trim();
        if len(p) == 0 {
            return out;
        }
        let digits_only = true;
        let j = 0;
        while j < len(p) {
            let c = p.slice(j, j + 1);
            if c < "0" or c > "9" {
                digits_only = false;
            }
            j += 1;
        }
        if not digits_only {
            return out;
        }
        try {
            nums.push(int(p));
        } catch (_e) {
            return out;
        }
        i += 1;
    }
    while len(nums) < 3 {
        nums.push(0);
    }
    out.set("major", nums[0]);
    out.set("minor", nums[1]);
    out.set("patch", nums[2]);
    out.set("pre", pre);
    out.set("ok", true);
    return out;
}

public fn version_ok(v: string) -> bool {
    return bool(parse_version(v)["ok"]);
}

/// "1.2.3" formatting from a parsed map (pre-release appended if present).
public fn fmt_version(m: map) -> string {
    let s = string(m["major"]) + "." + string(m["minor"]) + "." + string(m["patch"]);
    let pre = string(m["pre"]);
    if len(pre) > 0 {
        s = s + "-" + pre;
    }
    return s;
}

// ---------------------------------------------------------------------------
// comparison
// ---------------------------------------------------------------------------

/// -1 / 0 / 1 comparing two version strings.
public fn cmp_versions(a: string, b: string) -> int {
    let ma = parse_version(a);
    let mb = parse_version(b);
    if not bool(ma["ok"]) or not bool(mb["ok"]) {
        // fall back to plain string ordering for malformed input
        if string(a) < string(b) {
            return -1;
        }
        if string(a) > string(b) {
            return 1;
        }
        return 0;
    }
    let va = list(ma["major"], ma["minor"], ma["patch"]);
    let vb = list(mb["major"], mb["minor"], mb["patch"]);
    let i = 0;
    while i < 3 {
        let x = int(va[i]);
        let y = int(vb[i]);
        if x < y {
            return -1;
        }
        if x > y {
            return 1;
        }
        i += 1;
    }
    // release > pre-release; otherwise compare pre identifiers loosely
    let pa = string(ma["pre"]);
    let pb = string(mb["pre"]);
    if len(pa) == 0 and len(pb) > 0 {
        return 1;
    }
    if len(pa) > 0 and len(pb) == 0 {
        return -1;
    }
    if pa < pb {
        return -1;
    }
    if pa > pb {
        return 1;
    }
    return 0;
}

public fn max_version(versions: list) -> string {
    let best = "";
    let i = 0;
    while i < len(versions) {
        let v = string(versions[i]);
        if len(best) == 0 or cmp_versions(v, best) > 0 {
            best = v;
        }
        i += 1;
    }
    return best;
}

// ---------------------------------------------------------------------------
// constraint satisfaction
// ---------------------------------------------------------------------------

fn satisfies_simple(v: string, spec: string) -> bool {
    let s = string(spec).trim();
    let mv = parse_version(v);
    if not bool(mv["ok"]) {
        return false;
    }
    if len(s) == 0 or s == "*" or s == "latest" {
        return true;
    }
    if s.starts_with("^") {
        // SemVer caret:
        //   ^1.2.3 -> >=1.2.3, <2.0.0
        //   ^0.2.3 -> >=0.2.3, <0.3.0
        //   ^0.0.3 -> >=0.0.3, <0.0.4
        let rest = s.slice(1, len(s));
        let base = parse_version(rest);
        if not bool(base["ok"]) {
            return false;
        }
        if cmp_versions(v, rest) < 0 {
            return false;
        }
        let bmaj = int(base["major"]);
        let bmin = int(base["minor"]);
        let bpat = int(base["patch"]);
        if bmaj > 0 {
            return int(mv["major"]) == bmaj;
        }
        if bmin > 0 {
            return int(mv["major"]) == 0 and int(mv["minor"]) == bmin;
        }
        return int(mv["major"]) == 0 and int(mv["minor"]) == 0 and int(mv["patch"]) == bpat;
    }
    if s.starts_with("~") {
        // SemVer tilde: ~1.2.3 -> >=1.2.3, <1.3.0; ~1 -> >=1.0.0, <2.0.0
        let rest = s.slice(1, len(s));
        let base = parse_version(rest);
        if not bool(base["ok"]) {
            return false;
        }
        if cmp_versions(v, rest) < 0 {
            return false;
        }
        let dot_parts = rest.split(".");
        if len(dot_parts) <= 1 {
            return int(mv["major"]) == int(base["major"]);
        }
        return int(mv["major"]) == int(base["major"]) and int(mv["minor"]) == int(base["minor"]);
    }
    if s.starts_with(">=") {
        return cmp_versions(v, s.slice(2, len(s))) >= 0;
    }
    if s.starts_with("<=") {
        return cmp_versions(v, s.slice(2, len(s))) <= 0;
    }
    if s.starts_with(">") {
        return cmp_versions(v, s.slice(1, len(s))) > 0;
    }
    if s.starts_with("<") {
        return cmp_versions(v, s.slice(1, len(s))) < 0;
    }
    if s.starts_with("==") {
        return cmp_versions(v, s.slice(2, len(s))) == 0;
    }
    if s.starts_with("=") {
        return cmp_versions(v, s.slice(1, len(s))) == 0;
    }
    if s.contains("*") {
        // wildcard: "1.*" / "1.2.*"
        let parts = s.split(".");
        let mp = list(mv["major"], mv["minor"], mv["patch"]);
        let i = 0;
        while i < len(parts) {
            let p = string(parts[i]).trim();
            if p == "*" or len(p) == 0 {
                return true;
            }
            if i >= 3 {
                return true;
            }
            let want = -1;
            try {
                want = int(p);
            } catch (_e) {
                return false;
            }
            if want != int(mp[i]) {
                return false;
            }
            i += 1;
        }
        return true;
    }
    // bare version = exact
    return cmp_versions(v, s) == 0;
}

/// Does version `v` satisfy constraint `req`? Comma parts are ANDed.
public fn satisfies(v: string, req: string) -> bool {
    let s = string(req).trim();
    if len(s) == 0 or s == "*" or s == "latest" {
        return true;
    }
    let parts = s.split(",");
    let i = 0;
    while i < len(parts) {
        if not satisfies_simple(v, string(parts[i]).trim()) {
            return false;
        }
        i += 1;
    }
    return true;
}

/// Describe a constraint in human terms (for error messages).
public fn describe_req(req: string) -> string {
    let s = string(req).trim();
    if len(s) == 0 {
        return "any version";
    }
    return s;
}
