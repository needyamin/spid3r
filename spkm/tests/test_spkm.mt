// tests/test_spkm.mt — self-test suite for spkm core modules.

import "src/semver" as semver;
import "src/manifest" as manifest;
import "src/lockfile" as lockfile;
import "src/net" as net;
import "src/hash" as hash;
import "src/tar" as tar;
import "src/graph" as graph;
import "src/util" as util;
import "src/cache" as cache;
import "src/registry" as registry;

let failures = 0;
let passed = 0;

fn check_eq(label: string, got, want) {
    if string(got) == string(want) {
        passed += 1;
    } else {
        failures += 1;
        println("FAIL [" + label + "]: got=" + string(got) + " want=" + string(want));
    }
}

fn check_true(label: string, cond: bool) {
    if cond {
        passed += 1;
    } else {
        failures += 1;
        println("FAIL [" + label + "]: expected true");
    }
}

fn test_semver() {
    // ^1.x.y
    check_true("caret 1.2.3 matches 1.9.0", semver.satisfies("1.9.0", "^1.2.3"));
    check_true("caret 1.2.3 rejects 2.0.0", not semver.satisfies("2.0.0", "^1.2.3"));
    check_true("caret 1.2.3 rejects 1.2.2", not semver.satisfies("1.2.2", "^1.2.3"));
    // ^0.x.y (minor-locked for 0.x!)
    check_true("caret 0.2.3 matches 0.2.9", semver.satisfies("0.2.9", "^0.2.3"));
    check_true("caret 0.2.3 rejects 0.3.0", not semver.satisfies("0.3.0", "^0.2.3"));
    check_true("caret 0.0.3 matches 0.0.3", semver.satisfies("0.0.3", "^0.0.3"));
    check_true("caret 0.0.3 rejects 0.0.4", not semver.satisfies("0.0.4", "^0.0.3"));
    // ~ tilde
    check_true("tilde 1.2.3 matches 1.2.8", semver.satisfies("1.2.8", "~1.2.3"));
    check_true("tilde 1.2.3 rejects 1.3.0", not semver.satisfies("1.3.0", "~1.2.3"));
    // comma AND ranges
    check_true("range matches 1.5.0", semver.satisfies("1.5.0", ">=1.0.0,<2.0.0"));
    check_true("range rejects 2.0.0", not semver.satisfies("2.0.0", ">=1.0.0,<2.0.0"));
    // malformed wildcard must not throw
    check_true("malformed wildcard returns false", not semver.satisfies("1.2.3", "1.bad.*"));
}

fn test_manifest() {
    let raw = "[package]\r\nname = \"demo\"\r\nversion = \"0.1.0\"\r\nentry = \"src/main.mt\"\r\n\r\n[dependencies]\r\n";
    let with_dep = manifest.set_dependency(raw, "nettools", "^0.1.2");
    let with_path = manifest.set_path_dependency(with_dep, "local_lib", "../local_lib");
    let parsed_res = manifest.parse_text(with_path, "spider.toml");
    check_true("manifest parses after CRLF edits", parsed_res.is_ok());
    if parsed_res.is_ok() {
        let deps = parsed_res.unwrap()["deps"];
        check_eq("deps count", len(deps), 2);
        // sorted by name: local_lib, nettools
        check_eq("dep 0 name", deps[0]["name"], "local_lib");
        check_eq("dep 0 path", deps[0]["path"], "../local_lib");
        check_eq("dep 1 name", deps[1]["name"], "nettools");
        check_eq("dep 1 req", deps[1]["req"], "^0.1.2");
    }
    let removed = manifest.remove_dependency(with_path, "nettools");
    let parsed2 = manifest.parse_text(removed, "spider.toml");
    check_true("manifest parses after remove", parsed2.is_ok());
    if parsed2.is_ok() {
        check_eq("deps count after remove", len(parsed2.unwrap()["deps"]), 1);
    }
}

fn test_lockfile() {
    let pkgs = list(
        map("name", "local_lib", "version", "0.1.0", "source", "path+../local_lib", "files", 2, "sha256", "a".repeat(64), "manifest_sha256", ""),
        map("name", "nettools", "version", "0.1.2", "source", "registry+0.1.2", "files", 6, "sha256", "b".repeat(64), "manifest_sha256", "")
    );
    let txt = lockfile.format("demo", "0.1.0", pkgs);
    let parsed = lockfile.parse(txt);
    check_true("lockfile roundtrip ok", parsed.is_ok());
    if parsed.is_ok() {
        let lp = parsed.unwrap()["packages"];
        check_eq("lockfile pkg count", len(lp), 2);
        check_eq("lockfile preserves path source", lp[0]["source"], "path+../local_lib");
        check_eq("lockfile preserves registry source", lp[1]["source"], "registry+0.1.2");
    }
}

fn test_net_validate() {
    check_true("public https allowed", net.validate_url("https://spid3r-spkg.github.io/packages/catalog.txt").is_ok());
    check_true("path with @ allowed", net.validate_url("https://example.com/@scope/pkg.tar").is_ok());
    check_true("authority credentials rejected", net.validate_url("https://user:pass@example.com/pkg.tar").is_err());
    check_true("localhost rejected by default", net.validate_url("http://127.0.0.1:8080/catalog.txt").is_err());
    check_true("IPv6 loopback rejected", net.validate_url("http://[::1]:8080/catalog.txt").is_err());
    check_true("configured local registry origin allowed",
        net.validate_url_with_origin("http://127.0.0.1:8080/packages/catalog.txt", "http://127.0.0.1:8080/").is_ok());
    check_true("other local port still rejected",
        net.validate_url_with_origin("http://127.0.0.1:9999/secret", "http://127.0.0.1:8080/").is_err());
}

fn test_tar_and_hash() {
    let long_rel = "src/" + "deep_nested_dir/".repeat(7) + "module.mt";
    let files = list(
        map("name", "spider.toml", "bytes", hash.latin1_to_bytes("[package]\nname = \"t\"\n")),
        map("name", "src/main.mt", "bytes", hash.latin1_to_bytes("fn main() { return 0; }\n")),
        map("name", long_rel, "bytes", hash.latin1_to_bytes("public const X = 1;\n"))
    );
    let tmp_tar = ".spkm-selftest-" + string(now_ms()) + ".tar";
    let w = tar.write_tar(files, tmp_tar);
    check_true("tar write with long ustar path ok", w.is_ok());
    let r = tar.read_tar(tmp_tar);
    check_true("tar read back ok", r.is_ok());
    if r.is_ok() {
        let entries = r.unwrap();
        check_eq("tar entry count", len(entries), 3);
        let src_only = list();
        let i = 0;
        while i < len(entries) {
            let n = string(entries[i]["name"]);
            if n.starts_with("src/") {
                src_only.push(map("rel", n.slice(4, len(n)), "data", entries[i]["data"]));
            }
            i += 1;
        }
        let th = hash.tree_hash_entries(src_only);
        check_true("in-memory tree_hash_entries ok", th.is_ok());
        if th.is_ok() {
            check_eq("tree hash length 64", len(string(th.unwrap())), 64);
        }
    }
    try {
        file_delete(tmp_tar);
    } catch (_e) {}
}

fn test_graph_transitive() {
    let res = map(
        "roots", list(map("name", "alpha", "req", "^1.0.0")),
        "edges", list(
            map("from", "(root)", "to", "alpha", "req", "^1.0.0", "version", "1.0.0"),
            map("from", "alpha 1.0.0", "to", "beta", "req", "^2.0.0", "version", "2.1.0"),
            map("from", "beta 2.1.0", "to", "gamma", "req", "^0.5.0", "version", "0.5.2")
        )
    );
    let rendered = graph.tree("app", "0.1.0", res);
    check_true("tree shows alpha", rendered.contains("alpha 1.0.0"));
    check_true("tree shows transitive beta", rendered.contains("beta 2.1.0"));
    check_true("tree shows transitive gamma", rendered.contains("gamma 0.5.2"));
}

fn test_icons_resilience_and_catalog() {
    // 1. Manifest icon validation: accepts local raster, rejects external URLs, traversal, SVG
    let m_ok = manifest.parse_text("[package]\nname = \"demo\"\nversion = \"0.1.0\"\nentry = \"src/main.mt\"\nicon = \"assets/icon.png\"\n", "spider.toml");
    check_true("manifest accepts local raster icon", m_ok.is_ok());
    if m_ok.is_ok() {
        check_eq("manifest icon field", m_ok.unwrap()["icon"], "assets/icon.png");
    }
    let m_url = manifest.parse_text("[package]\nname = \"demo\"\nversion = \"0.1.0\"\nentry = \"src/main.mt\"\nicon = \"https://evil.example/a.png\"\n", "spider.toml");
    check_true("manifest rejects external icon URL", m_url.is_err() and string(m_url.unwrap_err()).contains("icon"));
    let m_svg = manifest.parse_text("[package]\nname = \"demo\"\nversion = \"0.1.0\"\nentry = \"src/main.mt\"\nicon = \"assets/icon.svg\"\n", "spider.toml");
    check_true("manifest rejects SVG icon", m_svg.is_err() and string(m_svg.unwrap_err()).contains("icon"));
    let m_trav = manifest.parse_text("[package]\nname = \"demo\"\nversion = \"0.1.0\"\nentry = \"src/main.mt\"\nicon = \"../secret.png\"\n", "spider.toml");
    check_true("manifest rejects traversal icon path", m_trav.is_err() and string(m_trav.unwrap_err()).contains("icon"));

    // 2. Catalog 7-column backward compatibility & 8-column icon sanitization
    let cat_txt = "# name\tlatest\tversions\tdescription\tcategories\ttargets\tlicense\ticon\n"
        + "legacy_pkg\t1.0.0\t1.0.0\tOld 7-col\tutils\twindows\tMIT\n"
        + "icon_pkg\t0.2.0\t0.1.0,0.2.0\tHas icon\tgui\twindows\tMIT\ticon_pkg/icon.png\n"
        + "evil_pkg\t0.1.0\t0.1.0\tBad icon\tnet\tlinux\tMIT\thttps://evil.example/x.png\n";
    let entries = registry.parse_catalog_text(cat_txt);
    check_eq("catalog parsed 3 entries", len(entries), 3);
    check_eq("legacy 7-col icon empty", entries[0]["icon"], "");
    check_eq("8-col valid icon kept", entries[1]["icon"], "icon_pkg/icon.png");
    check_eq("8-col external URL stripped", entries[2]["icon"], "");

    // 3. Multi-mirror endpoint parsing & deduplication
    let eps = registry.parse_endpoints("https://primary.example/packages/ , https://mirror1.example/packages, https://primary.example/packages");
    check_eq("parse_endpoints deduplicates", len(eps), 2);
    check_eq("endpoint 0 normalized", eps[0], "https://primary.example/packages");
    check_eq("endpoint 1 normalized", eps[1], "https://mirror1.example/packages");

    // 4. Raster magic-byte detection & relative icon path checks
    let png_bytes = list(137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13);
    let jpg_bytes = list(255, 216, 255, 224, 0, 16, 74, 70, 73, 70, 0, 1);
    let webp_bytes = list(82, 73, 70, 70, 12, 0, 0, 0, 87, 69, 66, 80);
    let bad_bytes = list(60, 115, 118, 103, 62, 60, 47, 115, 118, 103, 62, 10);
    check_eq("detect PNG mime", cache.detect_raster_mime(png_bytes), "image/png");
    check_eq("detect JPEG mime", cache.detect_raster_mime(jpg_bytes), "image/jpeg");
    check_eq("detect WebP mime", cache.detect_raster_mime(webp_bytes), "image/webp");
    check_eq("reject SVG magic bytes", cache.detect_raster_mime(bad_bytes), "");
    check_true("valid icon rel path", cache.valid_icon_rel_path("demo/icon.png"));
    check_true("reject svg rel path", not cache.valid_icon_rel_path("demo/icon.svg"));
    check_true("reject url rel path", not cache.valid_icon_rel_path("https://a.test/icon.png"));

    // 5. Cooldown circuit breaker roundtrip
    let cd_id = "selftest_cd_" + string(now_ms());
    cache.clear_cooldown(cd_id);
    check_eq("cooldown initially 0", cache.cooldown_remaining(cd_id), 0);
    cache.record_cooldown(cd_id, 45);
    check_true("cooldown active after record", cache.cooldown_remaining(cd_id) > 0);
    cache.clear_cooldown(cd_id);
    check_eq("cooldown cleared", cache.cooldown_remaining(cd_id), 0);
    try {
        file_delete(cache.registry_dir(cd_id));
    } catch (_e) {}
}

fn main() {
    test_semver();
    test_manifest();
    test_lockfile();
    test_net_validate();
    test_tar_and_hash();
    test_graph_transitive();
    test_icons_resilience_and_catalog();
    println("spkm self-test: " + string(passed) + " passed, " + string(failures) + " failed");
    if failures > 0 {
        return 1;
    }
    return 0;
}
