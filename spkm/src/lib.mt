// lib.mt — embedding facade for spkm.
//
// Lets other Spid3r programs drive the package manager programmatically:
//
//   import "spkm/lib" as spkm;
//   let client = spkm.open_client(map());
//   let res = spkm.resolve_and_install(client, root, map());

import "util" as util;
import "semver" as semver;
import "manifest" as manifest;
import "lockfile" as lockfile;
import "registry" as registry;
import "resolver" as resolver;
import "installer" as installer;
import "audit" as auditmod;
import "catalog" as catalogmod;
import "cache" as cachemod;
import "tar" as tarmod;
import "hash" as hashmod;
import "project" as projectmod;
import "compiler" as compilermod;
import "graph" as graphmod;
import "doctor" as doctormod;
import "net" as netmod;

public const VERSION: string = util.SPKM_VERSION;

// engine access
public fn open_client(opts: map) {
    return registry.open(opts);
}

public fn resolve(client: map, root_deps: list, pins: map) {
    return resolver.resolve(client, root_deps, pins);
}

public fn resolve_and_install(client: map, root: string, pins: map) {
    let m = manifest.load(root + "/spider.toml");
    if m.is_err() {
        return m;
    }
    let manifest_data = m.unwrap();
    let res = resolver.resolve_in(client, root, manifest_data["deps"], pins);
    if res.is_err() {
        return res;
    }
    let inst = installer.install(client, root, res.unwrap());
    if inst.is_err() {
        return inst;
    }
    return ok(map("manifest", manifest_data, "resolution", res.unwrap(), "install", inst.unwrap()));
}

public fn verify(root: string) {
    return auditmod.verify(root);
}

public fn audit(client: map, root: string) {
    return auditmod.audit(client, root);
}

public fn freeze(root: string) {
    return auditmod.freeze(root);
}

public fn sbom(root: string) {
    return auditmod.sbom(root);
}

public fn search(client: map, query: string) {
    return catalogmod.search(client, query);
}

public fn show(client: map, root: string, name: string) {
    return catalogmod.show(client, root, name);
}

public fn outdated(client: map, root: string) {
    return catalogmod.outdated(client, root);
}

public fn pack(root: string, out_path: string) {
    let files = list();
    let st = read_bytes(root + "/spider.toml");
    if st.is_err() {
        return err("cannot read spider.toml");
    }
    files.push(map("name", "spider.toml", "bytes", st.unwrap()));
    let wf = util.walk_files(root + "/src");
    if wf.is_ok() {
        let rels = wf.unwrap();
        let i = 0;
        while i < len(rels) {
            let content = read_bytes(path_join(root, "src", string(rels[i])));
            if content.is_err() {
                return content;
            }
            files.push(map("name", "src/" + string(rels[i]), "bytes", content.unwrap()));
            i += 1;
        }
    }
    return tarmod.write_tar(files, out_path);
}

public fn doctor(client: map) {
    return doctormod.run_checks(client);
}

public fn find_project(start: string) {
    return projectmod.find_root(start);
}

public fn find_compiler() {
    return projectmod.find_compiler();
}

public fn check_toolchain(root: string) {
    return compilermod.check(root);
}

public fn tree_render(root_name: string, root_version: string, resolution: map) -> string {
    return graphmod.tree(root_name, root_version, resolution);
}

// lower-level modules for advanced embedders
public fn versions_of(client: map, name: string) {
    return registry.versions(client, name);
}

public fn pick_version(client: map, name: string, req: string) {
    return registry.pick_version(client, name, req);
}

public fn cache_stats() {
    return cachemod.stats();
}

public fn cache_clear() {
    return cachemod.clear();
}

public fn sha256_file(path: string) {
    return hashmod.sha256_file(path);
}

public fn validate_url(url: string) {
    return netmod.validate_url(url);
}

// version helpers re-exported for consumers
public fn version_satisfies(v: string, req: string) -> bool {
    return semver.satisfies(v, req);
}

public fn compare_versions(a: string, b: string) -> int {
    return semver.cmp_versions(a, b);
}

public fn load_manifest(path: string) {
    return manifest.load(path);
}

public fn load_lockfile(root: string) {
    return lockfile.load(root);
}
