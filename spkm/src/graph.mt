// graph.mt — dependency tree rendering (ASCII, cycle-safe).

import "lockfile" as lockfile;

/// ASCII dependency tree from the resolution edges.
/// root_deps: list of map("name", n, "req", r); resolution carries edges.
public fn tree(root_name: string, root_version: string, resolution: map) -> string {
    let edges = resolution["edges"];

    // children[from_pkg_name] = list of map(name, version, req); also a flat
    // name -> version map so labels always carry the resolved version
    let children = map();
    let seen_edge = map();
    let versions = map();
    let i = 0;
    while i < len(edges) {
        let e = edges[i];
        let raw_from = string(e["from"]);
        // resolver stores requirer as "<name> <version>" or "(root)";
        // normalize to bare package name so lookups match child["name"].
        let from_name = raw_from;
        let sp = raw_from.index_of(" ");
        if sp > 0 {
            from_name = raw_from.slice(0, sp);
        }
        let to_name = string(e["to"]);
        let edge_key = from_name + "->" + to_name;
        if not seen_edge.has(edge_key) {
            seen_edge.set(edge_key, true);
            if not children.has(from_name) {
                children.set(from_name, list());
            }
            children[from_name].push(map(
                "name", to_name,
                "version", string(e["version"]),
                "req", string(e["req"])
            ));
        }
        versions.set(to_name, string(e["version"]));
        i += 1;
    }

    let lines = list();
    lines.push(string(root_name) + " " + string(root_version));
    let seen = map();
    let roots = resolution["roots"];
    let r = 0;
    while r < len(roots) {
        let dep = roots[r];
        let last_root = r == len(roots) - 1;
        let branch = "└─ ";
        if not last_root {
            branch = "├─ ";
        }
        render_node(lines, children, versions, string(dep["name"]), "", branch, seen);
        r += 1;
    }
    return lines.join("\n");
}

// prefix:  the horizontal guide characters already printed to the left
// branch:  the connector to draw for THIS node
fn render_node(lines: list, children: map, versions: map, name: string, prefix: string, branch: string, seen: map) {
    let label = string(name);
    if versions.has(name) {
        label = label + " " + string(versions[name]);
    }
    let child_list = list();
    if children.has(name) {
        child_list = children[name];
    }
    lines.push(prefix + branch + label);
    if seen.has(name) {
        lines.push(prefix + child_guide(branch) + "└─ (already shown)");
        return;
    }
    seen.set(name, true);
    let next_prefix = prefix + child_guide(branch);
    let i = 0;
    while i < len(child_list) {
        let child = child_list[i];
        let last = i == len(child_list) - 1;
        let child_branch = "└─ ";
        if not last {
            child_branch = "├─ ";
        }
        render_node(lines, children, versions, string(child["name"]), next_prefix, child_branch, seen);
        i += 1;
    }
    return true;
}

fn child_guide(branch: string) -> string {
    if branch == "└─ " {
        return "   ";
    }
    return "│  ";
}
