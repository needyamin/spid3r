//! GC observability contract pin (F-3 regression test).
//!
//! `gc_live_cells()` and `gc_collect()`'s swept count are engine-internal
//! memory observability (the native backend is an arena — values live for the
//! process — so the same workload reports tree 380 / vm 159 / native 300462
//! cells by design). They are exempt from byte-parity via ENGINE_CONTRACT
//! exemption #4; what MUST be identical on every engine is the portable
//! subset:
//!
//!   - both builtins exist and return `int`,
//!   - `gc_collect()` completes safely (quiescent gate, no error),
//!   - live data (a kept cycle) always survives a collection.
//!
//! The probe below prints only those portable facts, so its stdout must be
//! byte-identical on tree, VM, and native — including the 20 000-cycle churn
//! that makes the raw counts diverge.

#![cfg(feature = "native")]

use std::path::PathBuf;
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spid3r"))
}

fn native_available() -> bool {
    if cfg!(windows) {
        bin()
            .parent()
            .map(|d| d.join("LLVM-C.dll"))
            .unwrap_or_default()
            .is_file()
    } else {
        Command::new("cc").arg("--version").output().is_ok()
            || Command::new("clang").arg("--version").output().is_ok()
    }
}

/// Run a command, returning (exit_code, stdout, stderr).
fn run(cmd: &mut Command) -> (i32, String, String) {
    let o = cmd.output().expect("spawn failed");
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).to_string(),
        String::from_utf8_lossy(&o.stderr).to_string(),
    )
}

/// Prints ONLY portable facts about the GC builtins. The raw cell counts are
/// deliberately never printed (they are engine-internal — F-3).
const PROBE: &str = r#"class Cycler {
    public let link;
    public let val;
    fn new(v) { self.val = v; self.link = null; }
}

fn main() {
    // a kept two-node cycle: must survive every collection on every engine
    let kept1 = Cycler(4242);
    let kept2 = Cycler(4243);
    kept1.link = kept2;
    kept2.link = kept1;

    // churn abandoned cycles: the cell counts diverge here by design
    let k = 0;
    while (k < 20000) {
        let x = Cycler(k);
        let y = Cycler(k + 1);
        x.link = y;
        y.link = x;
        k = k + 1;
    }

    let swept = gc_collect();
    let cells = gc_live_cells();

    println("swept type: {type_of(swept)}");
    println("swept non-negative: {string(swept >= 0)}");
    println("cells type: {type_of(cells)}");
    println("cells positive: {string(cells > 0)}");
    println("kept intact after collect: {string(kept1.link.val == 4243 and kept1.link.link.val == 4242)}");
    return 0;
}
"#;

const EXPECTED: &str = concat!(
    "swept type: int\n",
    "swept non-negative: true\n",
    "cells type: int\n",
    "cells positive: true\n",
    "kept intact after collect: true\n",
);

#[test]
fn gc_builtins_portable_facts_hold_on_all_engines() {
    let dir = std::env::temp_dir();
    let src_path = dir.join("spid3r_f3_gc_portability.matrix");
    std::fs::write(&src_path, PROBE).expect("write scratch probe");
    let src = src_path.to_str().unwrap().to_string();

    // tree engine
    let (code, tree, err) = run(Command::new(bin()).args(["run", "--engine", "tree", &src]));
    assert_eq!(code, 0, "tree exited {code}:\n{err}");
    assert_eq!(tree, EXPECTED, "tree portable facts drifted");

    // vm engine: byte-identical
    let (code, vm, err) = run(Command::new(bin()).args(["run", "--engine", "vm", &src]));
    assert_eq!(code, 0, "vm exited {code}:\n{err}");
    assert_eq!(vm, tree, "vm stdout differs from tree");

    // native engine: the F-3 pin. The raw numbers diverge by design (arena
    // model), but the portable facts must hold and the output must be
    // byte-identical.
    if !native_available() {
        eprintln!("skip native arm: LLVM-C.dll not found");
        return;
    }
    let exe = dir.join(if cfg!(windows) {
        "spid3r_f3_gc_portability.exe"
    } else {
        "spid3r_f3_gc_portability"
    });
    let exe_s = exe.to_str().unwrap().to_string();
    let (bcode, _, berr) = run(Command::new(bin()).args(["build", &src, "-o", &exe_s]));
    assert_eq!(bcode, 0, "native build failed:\n{berr}");
    let (code, native, err) = run(&mut Command::new(&exe));
    assert_eq!(code, 0, "native exited {code}:\n{err}");
    assert_eq!(native, tree, "native stdout differs from tree");
    let _ = std::fs::remove_file(&exe);
    let _ = std::fs::remove_file(&src_path);
}

/// Phase 1 / LB-01 regression: long ropes built across `str_build_slow_fallback`,
/// raw-function `finally` returns, callbacks, and recursive directory-like churn
/// must never abort with `stale rope reference` on debug or release AOT builds.
#[test]
fn lb01_long_ropes_survive_slow_fallback_finally_and_churn() {
    const SRC: &str = r#"class Tail {
    public let tag;
    fn new(t) { self.tag = t; }
    public fn __radd__(self, left) {
        return string(left) + "::" + self.tag;
    }
}

fn churn_ropes(n) {
    let i = 0;
    let last = "";
    while (i < n) {
        last = "churn_segment_longer_than_fifteen_" + string(i) + "_tail";
        i = i + 1;
    }
    return last.len();
}

fn raw_return_through_finally(root, name) {
    let p = root + "/vendor_long_segment/" + name;
    try {
        return p;
    } finally {
        p = "overwritten_in_finally_block_0123456789";
        let _ = churn_ropes(30);
    }
}

fn walk_sim(base, depth) {
    if (depth <= 0) {
        return base + "/leaf_file_entry_0123456789.matrix";
    }
    let sub = base + "/nested_dir_level_" + string(depth);
    let _ = churn_ropes(20);
    return walk_sim(sub, depth - 1);
}

fn main() {
    // 1. Slow fallback in spid3r_str_build with >8 long i64 ropes + __radd__
    let a = -9223372036854775807;
    let t = new Tail("end_marker");
    let s1 = string(a) + string(a + 1) + string(a + 2) + string(a + 3) +
             string(a + 4) + string(a + 5) + string(a + 6) + string(a + 7) +
             string(a + 8) + string(a + 9) + t;
    println("s1_len=" + string(s1.len()));

    // 2. Raw function returning a long rope through finally that overwrites local
    let r = raw_return_through_finally("C:/very/long/root/dir/path", "nettools");
    println("r=" + r);

    // 3. Long path rope held across print, recursive walk, callback, and loop
    let pkg = map("name", "spid3r_pkg_audit_long_name");
    let root = "C:/workspace/projects/spid3r/ecosystem/packages/root";
    let dir = root + "/vendor/" + string(pkg["name"]);
    println("dir_before=" + dir);
    let leaf = walk_sim(dir, 5);
    let nums = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    let mapped = nums.map(fn(x) {
        let _ = churn_ropes(12);
        return x * 2;
    });
    let total = 0;
    let k = 0;
    while (k < 25) {
        let joined = dir + "/entry_" + string(k) + ".matrix";
        total = total + joined.len();
        k = k + 1;
    }
    println("dir_after=" + dir);
    println("leaf_len=" + string(leaf.len()));
    println("mapped_len=" + string(mapped.len()));
    println("total=" + string(total));
    return 0;
}
"#;

    let dir = std::env::temp_dir();
    let src_path = dir.join("spid3r_lb01_rope_regression.matrix");
    std::fs::write(&src_path, SRC).expect("write lb01 probe");
    let src = src_path.to_str().unwrap().to_string();

    let (code, tree, err) = run(Command::new(bin()).args(["run", "--engine", "tree", &src]));
    assert_eq!(code, 0, "tree exited {code}:\n{err}");

    let (code, vm, err) = run(Command::new(bin()).args(["run", "--engine", "vm", &src]));
    assert_eq!(code, 0, "vm exited {code}:\n{err}");
    assert_eq!(vm, tree, "vm stdout differs from tree");

    if !native_available() {
        let _ = std::fs::remove_file(&src_path);
        return;
    }

    for (tag, extra) in [("debug", vec![]), ("release", vec!["--release"])] {
        let exe = dir.join(if cfg!(windows) {
            format!("spid3r_lb01_{tag}.exe")
        } else {
            format!("spid3r_lb01_{tag}")
        });
        let exe_s = exe.to_str().unwrap().to_string();
        let mut build_cmd = Command::new(bin());
        build_cmd
            .arg("build")
            .args(&extra)
            .args([&src, "-o", &exe_s]);
        let (bcode, _, berr) = run(&mut build_cmd);
        assert_eq!(bcode, 0, "native {tag} build failed:\n{berr}");

        let (code, native, err) = run(&mut Command::new(&exe));
        assert_eq!(code, 0, "native {tag} exited {code}:\n{err}");
        assert_eq!(native, tree, "native {tag} stdout differs from tree");
        let _ = std::fs::remove_file(&exe);
    }
    let _ = std::fs::remove_file(&src_path);
}

/// Phase 1 / LB-16 regression: an `spid3r.ini` with `[spid3r] gc = false`
/// placed beside an AOT executable (and `SPID3R_GC=0`/`false`) must disable
/// automatic AOT GC safepoint sweeps.
#[test]
fn lb16_aot_honors_spid3r_ini_gc_false() {
    if !native_available() {
        return;
    }
    const SRC: &str = r#"class Box {
    public let v;
    fn new(v) { self.v = v; }
}
fn main() {
    let k = 0;
    while (k < 2500) {
        let tmp = new Box(k);
        k = k + 1;
    }
    println(gc_live_cells());
    return 0;
}
"#;
    let unique = format!("spid3r_lb16_aot_gc_{}", std::process::id());
    let workdir = std::env::temp_dir().join(&unique);
    let _ = std::fs::remove_dir_all(&workdir);
    std::fs::create_dir_all(&workdir).expect("create lb16 workdir");

    let src_path = workdir.join("probe.matrix");
    std::fs::write(&src_path, SRC).expect("write lb16 probe");
    let exe_path = workdir.join(if cfg!(windows) { "probe.exe" } else { "probe" });
    let (bcode, _, berr) = run(Command::new(bin()).args([
        "build",
        src_path.to_str().unwrap(),
        "-o",
        exe_path.to_str().unwrap(),
    ]));
    assert_eq!(bcode, 0, "lb16 native build failed:\n{berr}");

    // 1. Default (`gc = true` in spid3r.ini beside the exe): safepoint sweeps keep live cells low.
    let ini_path = workdir.join("spid3r.ini");
    std::fs::write(&ini_path, "[spid3r]\ngc = true\n").expect("write gc=true ini");
    let (c_on, out_on, err_on) = run(Command::new(&exe_path)
        .env_remove("SPID3R_GC")
        .env_remove("SPID3R_INI"));
    assert_eq!(c_on, 0, "gc=true run failed:\n{err_on}");
    let cells_on: usize = out_on.trim().parse().expect("parse cells_on");

    // 2. `[spid3r] gc = false` in spid3r.ini beside the exe: safepoint does NOT sweep.
    std::fs::write(&ini_path, "[spid3r]\ngc = false\n").expect("write gc=false ini");
    let (c_off, out_off, err_off) = run(Command::new(&exe_path)
        .env_remove("SPID3R_GC")
        .env_remove("SPID3R_INI"));
    assert_eq!(c_off, 0, "gc=false run failed:\n{err_off}");
    let cells_off: usize = out_off.trim().parse().expect("parse cells_off");

    assert!(
        cells_on < 800,
        "expected AOT GC safepoints to sweep when gc=true, got {cells_on} live cells"
    );
    assert!(
        cells_off >= 2000,
        "expected spid3r.ini [spid3r] gc=false to disable AOT safepoint sweeps, got {cells_off} live cells"
    );

    // 3. `SPID3R_GC=false` env override also disables AOT safepoint sweeps even when ini has gc=true.
    std::fs::write(&ini_path, "[spid3r]\ngc = true\n").expect("restore gc=true ini");
    let (c_env, out_env, err_env) = run(Command::new(&exe_path)
        .env("SPID3R_GC", "false")
        .env_remove("SPID3R_INI"));
    assert_eq!(c_env, 0, "SPID3R_GC=false run failed:\n{err_env}");
    let cells_env: usize = out_env.trim().parse().expect("parse cells_env");
    assert!(
        cells_env >= 2000,
        "expected SPID3R_GC=false to disable AOT safepoint sweeps, got {cells_env} live cells"
    );

    let _ = std::fs::remove_dir_all(&workdir);
}

/// Phase 1 / LB-30 regression: `string(instance)` must stay bounded for classes
/// holding large collections/strings while rendering small instances identically
/// across tree, vm, and native.
#[test]
fn lb30_instance_string_is_bounded_on_all_engines() {
    const SRC: &str = r#"class Point {
    public let x;
    public let y;
    fn new(x, y) { self.x = x; self.y = y; }
}

class Big {
    public let data;
    public let note;
    public let meta;
    fn new() {
        let xs = [];
        let i = 0;
        while (i < 50000) {
            xs.push(i);
            i = i + 1;
        }
        self.data = xs;
        self.note = "x".repeat(300);
        let m = map();
        let j = 0;
        while (j < 25) {
            m["k" + string(j)] = j;
            j = j + 1;
        }
        self.meta = m;
    }
}

fn main() {
    let p = new Point(1, 2);
    println(string(p));
    let b = new Big();
    let s = string(b);
    println("bounded=" + string(s.len() < 1024));
    println(s);
    return 0;
}
"#;

    let dir = std::env::temp_dir();
    let src_path = dir.join("spid3r_lb30_instance_display.matrix");
    std::fs::write(&src_path, SRC).expect("write lb30 probe");
    let src = src_path.to_str().unwrap().to_string();

    let (code, tree, err) = run(Command::new(bin()).args(["run", "--engine", "tree", &src]));
    assert_eq!(code, 0, "tree exited {code}:\n{err}");
    assert!(
        tree.starts_with("Point {x: 1, y: 2}\nbounded=true\n"),
        "unexpected tree output:\n{tree}"
    );
    assert!(
        tree.contains("... 49984 more"),
        "missing list ellipsis:\n{tree}"
    );
    assert!(
        tree.contains("... (300 chars)"),
        "missing string ellipsis:\n{tree}"
    );
    assert!(tree.contains("... 9 more"), "missing map ellipsis:\n{tree}");

    let (code, vm, err) = run(Command::new(bin()).args(["run", "--engine", "vm", &src]));
    assert_eq!(code, 0, "vm exited {code}:\n{err}");
    assert_eq!(vm, tree, "vm stdout differs from tree");

    if native_available() {
        let exe = dir.join(if cfg!(windows) {
            "spid3r_lb30_instance_display.exe"
        } else {
            "spid3r_lb30_instance_display"
        });
        let exe_s = exe.to_str().unwrap().to_string();
        let (bcode, _, berr) = run(Command::new(bin()).args(["build", &src, "-o", &exe_s]));
        assert_eq!(bcode, 0, "lb30 native build failed:\n{berr}");
        let (code, native, err) = run(&mut Command::new(&exe));
        assert_eq!(code, 0, "lb30 native exited {code}:\n{err}");
        assert_eq!(native, tree, "native stdout differs from tree");
        let _ = std::fs::remove_file(&exe);
    }
    let _ = std::fs::remove_file(&src_path);
}

/// Phase 2 / LB-02 regression: `and`/`or` (and `&&`/`||`) must short-circuit
/// and always return `bool` (including when lowered with prelude expressions)
/// identically on tree, vm, and native (debug + release).
#[test]
fn lb02_logical_short_circuit_and_bool_coercion_match_all_engines() {
    const SRC: &str = r#"fn main() {
    let m = map("a", 1);
    let ok1 = m.has("b") and int(m["b"]) == 1;
    let ok2 = not m.has("b") or int(m["b"]) == 1;
    let n = null;
    let ok3 = n != null and n["x"];
    let ok4 = m.has("b") and ((m["b"] ?? 0) == 1);
    let ok5 = 0 and ((1 ?? 2) == 1);
    let ok6 = 5 or ((1 ?? 2) == 1);
    let ok7 = 1 and (m["a"] ?? 0);
    let xs = [10, 20];
    let i = 0;
    let sum = 0;
    while (i < xs.len() and xs[i] > 0) {
        sum = sum + xs[i];
        i = i + 1;
    }
    println(string(ok1) + "," + string(ok2) + "," + string(ok3) + "," + string(ok4));
    println(type_of(ok5) + ":" + string(ok5) + "," + type_of(ok6) + ":" + string(ok6) + "," + type_of(ok7) + ":" + string(ok7));
    println("sum=" + string(sum));
    return 0;
}
"#;
    let dir = std::env::temp_dir();
    let src_path = dir.join("spid3r_lb02_short_circuit.matrix");
    std::fs::write(&src_path, SRC).expect("write lb02 probe");
    let src = src_path.to_str().unwrap().to_string();

    let (code, tree, err) = run(Command::new(bin()).args(["run", "--engine", "tree", &src]));
    assert_eq!(code, 0, "tree exited {code}:\n{err}");
    assert_eq!(
        tree, "false,true,false,false\nbool:false,bool:true,bool:true\nsum=30\n",
        "unexpected tree output"
    );

    let (code, vm, err) = run(Command::new(bin()).args(["run", "--engine", "vm", &src]));
    assert_eq!(code, 0, "vm exited {code}:\n{err}");
    assert_eq!(vm, tree, "vm stdout differs from tree");

    if native_available() {
        for (tag, extra) in [("debug", vec![]), ("release", vec!["--release"])] {
            let exe = dir.join(if cfg!(windows) {
                format!("spid3r_lb02_{tag}.exe")
            } else {
                format!("spid3r_lb02_{tag}")
            });
            let exe_s = exe.to_str().unwrap().to_string();
            let mut b = Command::new(bin());
            b.arg("build").args(&extra).args([&src, "-o", &exe_s]);
            let (bcode, _, berr) = run(&mut b);
            assert_eq!(bcode, 0, "lb02 native {tag} build failed:\n{berr}");
            let (code, native, err) = run(&mut Command::new(&exe));
            assert_eq!(code, 0, "lb02 native {tag} exited {code}:\n{err}");
            assert_eq!(native, tree, "lb02 native {tag} differs from tree");
            let _ = std::fs::remove_file(&exe);
        }
    }
    let _ = std::fs::remove_file(&src_path);
}

/// Phase 2 / LB-20 regression: float `/` and `%` by zero follow IEEE-754
/// (`+inf`, `-inf`, `NaN`) while integer `/` and `%` by zero still trap,
/// identically on tree, vm, and native.
#[test]
fn lb20_float_div_mod_zero_follows_ieee754_on_all_engines() {
    const SRC: &str = r#"fn fdiv(a: float, b: float) -> float {
    return a / b;
}
fn main() {
    let pos = 1.0 / 0.0;
    let neg = -1.0 / 0.0;
    let z = 0.0 / 0.0;
    let rem = 1.0 % 0.0;
    let dyn_inf = fdiv(2.0, 0.0);
    let dyn_nan = fdiv(0.0, 0.0);
    let idiv_threw = false;
    try { let _ = 1 / 0; } catch (e) { idiv_threw = true; }
    let imod_threw = false;
    try { let _ = 1 % 0; } catch (e) { imod_threw = true; }
    println(string(is_inf(pos) and pos > 0.0));
    println(string(is_inf(neg) and neg < 0.0));
    println(string(is_nan(z)));
    println(string(is_nan(rem)));
    println(string(is_inf(dyn_inf) and dyn_inf > 0.0));
    println(string(is_nan(dyn_nan)));
    println(string(idiv_threw) + "," + string(imod_threw));
    return 0;
}
"#;
    let dir = std::env::temp_dir();
    let src_path = dir.join("spid3r_lb20_ieee_float.matrix");
    std::fs::write(&src_path, SRC).expect("write lb20 probe");
    let src = src_path.to_str().unwrap().to_string();

    let (code, tree, err) = run(Command::new(bin()).args(["run", "--engine", "tree", &src]));
    assert_eq!(code, 0, "tree exited {code}:\n{err}");
    assert_eq!(
        tree, "true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue,true\n",
        "unexpected tree output"
    );

    let (code, vm, err) = run(Command::new(bin()).args(["run", "--engine", "vm", &src]));
    assert_eq!(code, 0, "vm exited {code}:\n{err}");
    assert_eq!(vm, tree, "vm stdout differs from tree");

    if native_available() {
        let exe = dir.join(if cfg!(windows) {
            "spid3r_lb20_ieee_float.exe"
        } else {
            "spid3r_lb20_ieee_float"
        });
        let exe_s = exe.to_str().unwrap().to_string();
        let (bcode, _, berr) = run(Command::new(bin()).args(["build", &src, "-o", &exe_s]));
        assert_eq!(bcode, 0, "lb20 native build failed:\n{berr}");
        let (code, native, err) = run(&mut Command::new(&exe));
        assert_eq!(code, 0, "lb20 native exited {code}:\n{err}");
        assert_eq!(native, tree, "lb20 native differs from tree");
        let _ = std::fs::remove_file(&exe);
    }
    let _ = std::fs::remove_file(&src_path);
}

/// Phase 3 cross-engine parity (`tree` == `vm` == `native`):
/// - LB-39 & LB-40: cross-module selective inheritance (`new B().kind()` and `B().kind()`)
/// - LB-22: runtime class identity (`type_of(inst)` and `inst.class_name()`) + narrowing
/// - LB-23: `new module.Class(args)` qualified constructor syntax
/// - LB-42: `spid3rinfo()["Builtins"]` runtime builtin feature detection
#[test]
fn phase3_class_identity_qualified_new_and_builtins_parity() {
    let dir = std::env::temp_dir().join(format!("spid3r_phase3_rt_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create phase3 workdir");

    std::fs::write(
        dir.join("base_a.mt"),
        "public class BaseA {\n    public let label: string;\n    fn new(label) { self.label = label; }\n    public fn kind(self) -> string { return \"BaseA:\" + self.label; }\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("sub_b.mt"),
        "import { BaseA } from \"base_a\";\npublic class SubB extends BaseA {\n    fn new(label) { super(label); }\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("core_mod.mt"),
        "public class Widget {\n    public let value: int;\n    fn new(v) { self.value = v; }\n    public fn doubled(self) -> int { return self.value * 2; }\n}\n",
    )
    .unwrap();

    let main_path = dir.join("main.mt");
    std::fs::write(
        &main_path,
        r#"import { SubB } from "sub_b";
import "core_mod" as core;

class Point {
    public let x: int;
    public let y: int;
    fn new(x, y) { self.x = x; self.y = y; }
    public fn sum(self) -> int { return self.x + self.y; }
}

fn describe(v) {
    if type_of(v) == "Point" {
        return "pt:" + string(v.sum());
    }
    return "other:" + type_of(v);
}

fn main() {
    let b1 = new SubB("one");
    let b2 = SubB("two");
    let p = new Point(3, 4);
    let w = new core.Widget(21);
    let builtins = spid3rinfo()["Builtins"];
    println(b1.kind() + "|" + b2.kind());
    println(type_of(p) + "|" + p.class_name());
    println(type_of(b1) + "|" + b1.class_name());
    println(describe(p) + "|" + describe(w));
    println(string(w.doubled()) + "|" + type_of(w) + "|" + w.class_name());
    println(string(builtins.contains("sha256")) + "|" + string(builtins.contains("nonexistent_builtin_xyz")));
    return 0;
}
"#,
    )
    .unwrap();

    let src = main_path.to_str().unwrap().to_string();
    let want = "BaseA:one|BaseA:two\nPoint|Point\nSubB|SubB\npt:7|other:Widget\n42|Widget|Widget\ntrue|false\n";

    let (code, tree, err) = run(Command::new(bin()).args(["run", "--engine", "tree", &src]));
    assert_eq!(code, 0, "phase3 tree exited {code}:\n{err}");
    assert_eq!(tree, want, "phase3 tree stdout mismatch");

    let (code, vm, err) = run(Command::new(bin()).args(["run", "--engine", "vm", &src]));
    assert_eq!(code, 0, "phase3 vm exited {code}:\n{err}");
    assert_eq!(vm, tree, "phase3 vm stdout differs from tree");

    if native_available() {
        let exe = dir.join(if cfg!(windows) {
            "phase3_rt.exe"
        } else {
            "phase3_rt"
        });
        let exe_s = exe.to_str().unwrap().to_string();
        let (bcode, _, berr) = run(Command::new(bin()).args(["build", &src, "-o", &exe_s]));
        assert_eq!(bcode, 0, "phase3 native build failed:\n{berr}");
        let (code, native, err) = run(&mut Command::new(&exe));
        assert_eq!(code, 0, "phase3 native exited {code}:\n{err}");
        assert_eq!(native, tree, "phase3 native differs from tree");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 4 / LB-03: an AOT executable built against a TLS-enabled `spid3r_lang`
/// staticlib links cleanly (including `http_fetch` / OS TLS libs) and reports
/// `spid3rinfo()["Features"]["tls"] == "on"`.
#[test]
fn lb03_aot_binary_links_os_tls_and_reports_tls_feature() {
    if !native_available() || !cfg!(feature = "tls") {
        return;
    }
    let dir = std::env::temp_dir().join(format!("spid3r_p4_lb03_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create lb03 workdir");
    let src_path = dir.join("tls_probe.matrix");
    std::fs::write(
        &src_path,
        r#"fn main() {
    println(spid3rinfo()["Features"]["tls"]);
    // Reference http_fetch so the linker pulls in the TLS client symbol path.
    if false {
        let _ = http_fetch("https://127.0.0.1:1/");
    }
    return 0;
}
"#,
    )
    .unwrap();
    let exe = dir.join(if cfg!(windows) {
        "tls_probe.exe"
    } else {
        "tls_probe"
    });
    let (bcode, _, berr) = run(Command::new(bin()).args([
        "build",
        src_path.to_str().unwrap(),
        "-o",
        exe.to_str().unwrap(),
    ]));
    assert_eq!(bcode, 0, "LB-03 AOT build with TLS failed:\n{berr}");
    let (rcode, rout, rerr) = run(&mut Command::new(&exe));
    assert_eq!(rcode, 0, "LB-03 AOT binary failed:\n{rerr}");
    assert_eq!(
        rout.trim(),
        "enabled",
        "expected AOT binary to report tls=enabled"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 5 / LB-46: `spid3r run --engine native` flattens static imports and
/// invalidates the AOT cache when an imported module changes.
#[test]
fn lb46_run_engine_native_supports_imports_and_invalidates_cache() {
    if !native_available() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("spid3r_p5_lb46_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cache_dir = dir.join("aot_cache");
    std::fs::create_dir_all(&cache_dir).expect("create lb46 workdir");

    let helper = dir.join("helper_math.mt");
    std::fs::write(
        &helper,
        "public fn add_scaled(a: float, b: float) -> float {\n    return a + b * 2.0;\n}\n",
    )
    .unwrap();
    let main_path = dir.join("main.mt");
    std::fs::write(
        &main_path,
        "import { add_scaled } from \"helper_math\";\nfn main() {\n    println(add_scaled(10.0, 5.5));\n    return 0;\n}\n",
    )
    .unwrap();
    let main_s = main_path.to_str().unwrap().to_string();

    let (ct, tree, et) = run(Command::new(bin()).args(["run", "--engine", "tree", &main_s]));
    assert_eq!(ct, 0, "tree failed:\n{et}");
    let (cv, vm, ev) = run(Command::new(bin()).args(["run", "--engine", "vm", &main_s]));
    assert_eq!(cv, 0, "vm failed:\n{ev}");
    assert_eq!(vm, tree);

    let (cn, native, en) = run(Command::new(bin())
        .env("SPID3R_AOT_CACHE_DIR", &cache_dir)
        .args(["run", "--engine", "native", &main_s]));
    assert_eq!(cn, 0, "run --engine native with import failed:\n{en}");
    assert_eq!(native, tree, "native stdout differs from tree");

    // Mutate the imported module and verify AOT cache invalidates cleanly.
    std::fs::write(
        &helper,
        "public fn add_scaled(a: float, b: float) -> float {\n    return a + b * 4.0;\n}\n",
    )
    .unwrap();
    let (cn2, native2, en2) = run(Command::new(bin())
        .env("SPID3R_AOT_CACHE_DIR", &cache_dir)
        .args(["run", "--engine", "native", &main_s]));
    assert_eq!(cn2, 0, "native rebuild after import edit failed:\n{en2}");
    assert_eq!(
        native2.trim(),
        "32.0",
        "AOT cache failed to invalidate on import edit"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 5 / LB-34, LB-47, LB-43 & LB-48:
/// - Native numeric reduction & elementwise list kernels (`sum`, `mean`, `min`,
///   `max`, `vec_add`, `vec_sub`, `vec_mul`, `vec_div`, `dot`) and `matrix.matmul`
/// - Sub-millisecond monotonic clocks (`now_us()`, `now_ns()`)
/// - `--prof` reports optimizer summary (`LB-48`)
#[test]
fn lb34_lb47_lb43_lb48_kernels_clocks_and_prof_parity() {
    let dir = std::env::temp_dir().join(format!("spid3r_p5_kernels_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create phase5 workdir");

    let src_path = dir.join("kernels.matrix");
    std::fs::write(
        &src_path,
        r#"fn main() {
    let a = [1.0, 2.0, 3.0, 4.0];
    let b = [10.0, 20.0, 30.0, 40.0];
    let ints = [1, 2, 3, 4];
    println(string(ints.sum()) + "|" + string(a.sum()) + "|" + string(a.mean()));
    println(string(a.min()) + "|" + string(a.max()) + "|" + string(ints.min()) + "|" + string(ints.max()));
    println(string(a.vec_add(b).sum()) + "|" + string(b.vec_sub(a).sum()) + "|" + string(a.vec_mul(b).sum()));
    println(string(b.vec_div(a).sum()) + "|" + string(a.vec_add(a).sum()) + "|" + string(a.vec_mul(2.0).sum()));
    println(string(a.dot(b)));
    let m1 = matrix_from_list([[1.0, 2.0], [3.0, 4.0]]);
    let m2 = matrix_from_list([[5.0, 6.0], [7.0, 8.0]]);
    let m3 = m1.matmul(m2);
    println(string(m3.get(0, 0)) + "," + string(m3.get(1, 1)));

    let u0 = now_us();
    let n0 = now_ns();
    let acc = 0;
    let i = 0;
    while (i < 5000) {
        acc = acc + i;
        i = i + 1;
    }
    let u1 = now_us();
    let n1 = now_ns();
    println(string(acc > 0 and u1 >= u0 and n1 >= n0 and n1 > 0));
    return 0;
}
"#,
    )
    .unwrap();
    let src_s = src_path.to_str().unwrap().to_string();
    let want =
        "10|10.0|2.5\n1.0|4.0|1|4\n110.0|90.0|300.0\n40.0|20.0|20.0\n300.0\n19.0,50.0\ntrue\n";

    let (ct, tree, et) = run(Command::new(bin()).args(["run", "--engine", "tree", &src_s]));
    assert_eq!(ct, 0, "tree failed:\n{et}");
    assert_eq!(tree, want, "tree stdout mismatch");

    let (cv, vm, ev) = run(Command::new(bin()).args(["run", "--engine", "vm", &src_s]));
    assert_eq!(cv, 0, "vm failed:\n{ev}");
    assert_eq!(vm, tree, "vm differs from tree");

    // LB-48: --prof reports optimizer stats (and disabled note under --no-opt).
    let (cp, _, ep) = run(Command::new(bin()).args(["run", "--engine", "vm", "--prof", &src_s]));
    assert_eq!(cp, 0, "vm --prof failed:\n{ep}");
    assert!(
        ep.contains("optimizer:") && ep.contains("rotated_loops="),
        "expected LB-48 optimizer stats in --prof output:\n{ep}"
    );
    let (cp2, _, ep2) =
        run(Command::new(bin()).args(["run", "--engine", "vm", "--no-opt", "--prof", &src_s]));
    assert_eq!(cp2, 0, "vm --no-opt --prof failed:\n{ep2}");
    assert!(
        ep2.contains("optimizer: disabled (--no-opt)"),
        "expected --no-opt marker in --prof output:\n{ep2}"
    );

    if native_available() {
        let exe = dir.join(if cfg!(windows) {
            "kernels.exe"
        } else {
            "kernels"
        });
        let exe_s = exe.to_str().unwrap().to_string();
        let (cb, _, eb) = run(Command::new(bin()).args(["build", &src_s, "-o", &exe_s]));
        assert_eq!(cb, 0, "native build failed:\n{eb}");
        let (cn, native, en) = run(&mut Command::new(&exe));
        assert_eq!(cn, 0, "native run failed:\n{en}");
        assert_eq!(native, tree, "native differs from tree");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 6 runtime diagnostics & ergonomics parity across tree, vm, and native:
/// - LB-05: uniform `missing key 'k' on map` across index, field, and `.get()`
/// - LB-25: `module 'core' has no public function 'promote'`
/// - LB-26: option/result unknown-method errors list available methods
/// - LB-31: `mathx.INF`/`NAN`, helpful `-inf` error, unary `~` bitwise NOT,
///   and `<module init>` frame name on module-initializer throw.
#[test]
fn phase6_diagnostics_and_ergonomics_parity() {
    let dir = std::env::temp_dir().join(format!("spid3r_phase6_diag_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create phase6 workdir");

    std::fs::write(
        dir.join("core_p6.mt"),
        "public fn existing(x) { return x + 1; }\n",
    )
    .unwrap();

    let src = dir.join("main.mt");
    std::fs::write(
        &src,
        r#"import "core_p6" as core;
import "mathx";

fn main() {
    let m = { "a": 1 };
    try { let _ = m["strict_hashes"]; } catch (e) { println("idx:" + e); }
    try { let _ = m.strict_hashes; } catch (e) { println("dot:" + e); }
    try { let _ = m.get("strict_hashes"); } catch (e) { println("get:" + e); }
    try { core.promote(1, 2); } catch (e) { println("mod:" + e); }
    try { let _ = none().is_ok(); } catch (e) { println("opt:" + e); }
    try { let _ = ok(1).is_some(); } catch (e) { println("res:" + e); }
    try { let _ = -inf; } catch (e) { println("neg:" + e); }
    println("consts:" + string(is_inf(INF)) + "|" + string(is_nan(NAN)) + "|" + string(is_inf(-INF)));
    println("tilde:" + string(~0) + "|" + string(~(-1)) + "|" + string(~5) + "|" + string((~0x0f) & 0xff));
    println("modok:" + string(core.existing(41)));
    return 0;
}
"#,
    )
    .unwrap();
    let src_s = src.to_str().unwrap().to_string();

    let want = concat!(
        "idx:missing key 'strict_hashes' on map\n",
        "dot:missing key 'strict_hashes' on map\n",
        "get:missing key 'strict_hashes' on map\n",
        "mod:module 'core' has no public function 'promote'\n",
        "opt:option has no method 'is_ok' (available: is_some, is_none, unwrap, unwrap_or, unwrap_or_else, map, and_then, ok_or, flatten)\n",
        "res:result has no method 'is_some' (available: is_ok, is_err, unwrap, unwrap_err, unwrap_or, unwrap_or_else, map, map_err, and_then, flatten)\n",
        "neg:cannot negate builtin function 'inf' (call it as -inf())\n",
        "consts:true|true|true\n",
        "tilde:-1|0|-6|240\n",
        "modok:42\n",
    );

    let (ct, tree, et) = run(Command::new(bin()).args(["run", "--engine", "tree", &src_s]));
    assert_eq!(ct, 0, "tree failed:\n{et}");
    assert_eq!(tree, want, "tree stdout mismatch");

    let (cv, vm, ev) = run(Command::new(bin()).args(["run", "--engine", "vm", &src_s]));
    assert_eq!(cv, 0, "vm failed:\n{ev}");
    assert_eq!(vm, tree, "vm differs from tree");

    if native_available() {
        let exe = dir.join(if cfg!(windows) {
            "p6_diag.exe"
        } else {
            "p6_diag"
        });
        let exe_s = exe.to_str().unwrap().to_string();
        let (cb, _, eb) = run(Command::new(bin()).args(["build", &src_s, "-o", &exe_s]));
        assert_eq!(cb, 0, "native build failed:\n{eb}");
        let (cn, native, en) = run(&mut Command::new(&exe));
        assert_eq!(cn, 0, "native run failed:\n{en}");
        assert_eq!(native, tree, "native differs from tree");
    }

    // LB-31 sub-item 3: module-initializer throw reports `<module init>`, not `<script>`.
    std::fs::write(dir.join("bad_init.mt"), "public let boom = 1 / 0;\n").unwrap();
    let bad_main = dir.join("bad_main.mt");
    std::fs::write(&bad_main, "import \"bad_init\";\nfn main() { return 0; }\n").unwrap();
    let bad_s = bad_main.to_str().unwrap().to_string();
    for eng in ["tree", "vm"] {
        let (c, _, e) = run(Command::new(bin()).args(["run", "--engine", eng, &bad_s]));
        assert_ne!(c, 0, "{eng} must fail on module init throw");
        assert!(
            e.contains("<module init>"),
            "LB-31: {eng} module-init trace must report <module init>:\n{e}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 7 standard-library gaps & ergonomics parity across tree, vm, and native:
/// LB-06, LB-15, LB-27, LB-28, LB-35, LB-36, LB-37, LB-44, LB-45, LB-54, LB-57.
#[test]
fn phase7_stdlib_gaps_parity_across_engines() {
    let dir = std::env::temp_dir().join(format!("spid3r_phase7_std_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create phase7 workdir");

    let crlf_path = dir
        .join("out_crlf.bat")
        .to_string_lossy()
        .replace('\\', "/");
    let lf_path = dir.join("out_lf.sh").to_string_lossy().replace('\\', "/");

    let src = dir.join("p7.mt");
    std::fs::write(
        &src,
        format!(
            r##"import "complex" as cx;

fn main() {{
    // LB-06: bytes <-> string (UTF-8 and Latin-1)
    let raw_utf8 = "Héllo".utf8_bytes();
    let raw_l1 = "café".latin1_bytes();
    println("b:" + raw_utf8.utf8() + "|" + raw_l1.latin1() + "|" + raw_l1.decode("latin-1"));

    // LB-15: sort_by_key / sorted_by_key (field name and callback)
    let pkgs = [{{"name": "zlib", "n": 2}}, {{"name": "alpha", "n": 3}}, {{"name": "mid", "n": 1}}];
    let by_name = pkgs.sorted_by_key("name");
    let by_n = pkgs.clone();
    by_n.sort_by_key("n");
    let by_cb = pkgs.sorted_by_key(fn(x) {{ return -x["n"]; }});
    println("sort:" + by_name[0]["name"] + "," + by_name[2]["name"] + "|" + by_n[0]["name"] + "|" + by_cb[0]["name"]);

    // LB-27: json_stringify + pretty + allow_nan
    let obj = {{"a": 1, "b": [2, 3]}};
    let compact = json_stringify(obj);
    let pretty = json_stringify(obj, 2);
    let with_nan = json_stringify({{"v": nan()}}, {{"allow_nan": true}});
    println("json:" + compact + "|" + string(pretty.contains("\n  \"a\": 1")) + "|" + with_nan);

    // LB-28 & LB-45: min/max list form, round(x, digits), join, range, 0..5
    let rsum = 0;
    for i in 0..5 {{
        rsum += i;
    }}
    println("conv:" + string(min([3, 1, 2])) + "|" + string(max([3, 1, 2])) + "|" + string(round(2.567, 2)) + "|" + join(["a", "b", "c"], "-") + "|" + string(rsum) + "|" + string(len(range(1, 6, 2))));

    // LB-35: complex [re, im] pair helpers
    let cs = cx.cadd([1, 2], [3, 4]);
    let cm = cx.cmul([1, 2], [3, 4]);
    println("cx:" + string(cs[0]) + "," + string(cs[1]) + "|" + string(cm[0]) + "," + string(cm[1]) + "|" + string(cx.cabs([3, 4])));

    // LB-36: homogeneous string list ops (unique, isin, factorize)
    let labels = ["b", "a", "b", "c"];
    let uniq = labels.unique();
    let mask = labels.isin(["a", "c"]);
    let fac = labels.factorize();
    println("strlist:" + join(uniq, ",") + "|" + string(mask[0]) + "," + string(mask[1]) + "|" + join(fac["codes"], ","));

    // LB-37: IEEE-754 float <-> bits
    let b64 = float_bits(0.1);
    let rt64 = bits_float(b64);
    let neg0_diff = float_bits(-0.0) != float_bits(0.0);
    let rt32 = bits_float32(float32_bits(1.5));
    println("bits:" + string(rt64 == 0.1) + "|" + string(neg0_diff) + "|" + string(rt32 == 1.5));

    // LB-44: format, to_fixed, to_sci, {{:.Ne}} / {{:.Ng}}
    println("fmt:" + format("{{:.2}}|{{:.2e}}|{{:.3g}}", 0.1 + 0.2, 1e20, 1.0 / 3.0) + "|" + to_fixed(0.1 + 0.2, 2) + "|" + to_sci(1e20, 2));

    // LB-54: write_file / write_file_atomic with eol & executable opts
    write_file("{crlf_path}", "@echo off\necho hi\n", {{"eol": "crlf"}}).unwrap();
    let crlf_bytes = read_bytes("{crlf_path}").unwrap().utf8();
    write_file_atomic("{lf_path}", "#!/bin/sh\r\necho hi\r\n", {{"eol": "lf", "executable": true}}).unwrap();
    let lf_bytes = read_bytes("{lf_path}").unwrap().utf8();
    println("eol:" + string(crlf_bytes.contains("\r\n")) + "|" + string(not lf_bytes.contains("\r\n")));

    // LB-57: exec_shell
    let sh = exec_shell("echo hello_shell").unwrap();
    println("shell:" + string(sh["code"]) + "|" + sh["stdout"].trim());
    return 0;
}}
"##
        ),
    )
    .unwrap();
    let src_s = src.to_str().unwrap().to_string();

    let want = concat!(
        "b:Héllo|café|café\n",
        "sort:alpha,zlib|mid|alpha\n",
        "json:{\"a\":1,\"b\":[2,3]}|true|{\"v\":null}\n",
        "conv:1|3|2.57|a-b-c|10|3\n",
        "cx:4.0,6.0|-5.0,10.0|5.0\n",
        "strlist:b,a,c|false,true|0,1,0,2\n",
        "bits:true|true|true\n",
        "fmt:0.30|1.00e20|0.333|0.30|1.00e20\n",
        "eol:true|true\n",
        "shell:0|hello_shell\n",
    );

    let (ct, tree, et) = run(Command::new(bin()).args(["run", "--engine", "tree", &src_s]));
    assert_eq!(ct, 0, "tree failed:\n{et}");
    assert_eq!(tree, want, "tree stdout mismatch");

    let (cv, vm, ev) = run(Command::new(bin()).args(["run", "--engine", "vm", &src_s]));
    assert_eq!(cv, 0, "vm failed:\n{ev}");
    assert_eq!(vm, tree, "vm differs from tree");

    if native_available() {
        let exe = dir.join(if cfg!(windows) {
            "p7_std.exe"
        } else {
            "p7_std"
        });
        let exe_s = exe.to_str().unwrap().to_string();
        let (cb, _, eb) = run(Command::new(bin()).args(["build", &src_s, "-o", &exe_s]));
        assert_eq!(cb, 0, "native build failed:\n{eb}");
        let (cn, native, en) = run(&mut Command::new(&exe));
        assert_eq!(cn, 0, "native run failed:\n{en}");
        assert_eq!(native, tree, "native differs from tree");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// LB-08: `http_fetch` follows HTTP 302 redirects by default, supports
/// `{"follow_redirects": false}` opt-out, and gives a clear error when
/// `(url, ...)` is passed before the method.
#[test]
fn lb08_http_fetch_follows_redirects_and_supports_opt_out() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let srv = std::thread::spawn(move || {
        // Expect 3 connections: hop1 (/start -> 302), hop2 (/final -> 200), no-follow (/start -> 302).
        for _ in 0..3 {
            let Ok((mut s, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 1024];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            if req.starts_with("GET /start ") {
                let _ = s.write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else {
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\nredirected-ok",
                );
            }
        }
    });

    let dir = std::env::temp_dir().join(format!("spid3r_lb08_http_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("http_redir.mt");
    std::fs::write(
        &src,
        format!(
            r#"fn main() {{
    let r1 = http_fetch("GET", "http://{addr}/start").unwrap();
    let r2 = http_fetch("GET", "http://{addr}/start", null, null, {{"follow_redirects": false}}).unwrap();
    println(string(r1["status"]) + ":" + r1["body"]);
    println(string(r2["status"]) + ":" + r2["headers"]["location"]);
    try {{
        http_fetch("http://{addr}/start", null);
    }} catch (e) {{
        println("hint:" + string(e.contains("first argument is the HTTP method")));
    }}
    return 0;
}}
"#
        ),
    )
    .unwrap();
    let (code, out, err) =
        run(Command::new(bin()).args(["run", "--engine", "vm", src.to_str().unwrap()]));
    let _ = srv.join();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(code, 0, "lb08 vm failed:\n{err}");
    assert_eq!(out, "200:redirected-ok\n302:/final\nhint:true\n");
}

/// Phase 9 (`LB-32`): full operator overloading on classes (binary, reflected,
/// unary, comparison, in-place compound assignment `__iadd__`..`__imod__`, and
/// `__getitem__`/`__setitem__`) must behave identically across tree, VM, and AOT.
#[test]
fn phase9_lb32_operator_and_index_overloading_parity_across_engines() {
    let dir = std::env::temp_dir().join(format!("spid3r_p9_lb32_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("lb32.mt");
    std::fs::write(
        &src,
        r#"class Arr {
    public let data;
    public let inplace_hits;
    fn new(xs) {
        self.data = xs;
        self.inplace_hits = 0;
    }
    public fn __add__(self, other) {
        let out = [];
        for i in 0..self.data.len() {
            if type_of(other) == "Arr" {
                out.push(self.data[i] + other.data[i]);
            } else {
                out.push(self.data[i] + other);
            }
        }
        return Arr(out);
    }
    public fn __radd__(self, lhs) {
        return self.__add__(lhs);
    }
    public fn __mul__(self, k) {
        let out = [];
        for x in self.data { out.push(x * k); }
        return Arr(out);
    }
    public fn __rmul__(self, k) {
        return self.__mul__(k);
    }
    public fn __neg__(self) {
        let out = [];
        for x in self.data { out.push(-x); }
        return Arr(out);
    }
    public fn __iadd__(self, delta) {
        self.inplace_hits = self.inplace_hits + 1;
        for i in 0..self.data.len() {
            self.data[i] = self.data[i] + delta;
        }
        return self;
    }
    public fn __imul__(self, k) {
        self.inplace_hits = self.inplace_hits + 1;
        for i in 0..self.data.len() {
            self.data[i] = self.data[i] * k;
        }
        return self;
    }
    public fn __eq__(self, other) {
        if type_of(other) != "Arr" { return false; }
        return self.data == other.data;
    }
    public fn __lt__(self, other) {
        return self.data[0] < other.data[0];
    }
    public fn __le__(self, other) {
        return self.data[0] <= other.data[0];
    }
    public fn __getitem__(self, idx) {
        return self.data[idx];
    }
    public fn __setitem__(self, idx, val) {
        self.data[idx] = val;
    }
}

fn main() {
    let a = Arr([1, 2, 3]);
    let b = Arr([10, 20, 30]);
    let c = 2 * a + b;
    println("c=" + string(c.data));
    println("neg=" + string((-a).data));

    // In-place += and *= mutate `a` directly without replacing the reference.
    let alias = a;
    a += 5;
    a *= 2;
    println("a=" + string(a.data) + " alias=" + string(alias.data) + " hits=" + string(a.inplace_hits));

    // Comparison dunders (__eq__, auto-negated !=, __lt__, __le__, reflected >, >=).
    let d = Arr([12, 14, 16]);
    println("eq=" + string(a == d) + " ne=" + string(a != d) + " ne_b=" + string(a != b));
    println("lt=" + string(b < a) + " gt=" + string(a > b) + " le=" + string(a <= d) + " ge=" + string(a >= d));

    // Indexing dunders (__getitem__, __setitem__) + compound index update.
    println("get=" + string(a[1]));
    a[1] = 99;
    a[2] += 4;
    println("after_idx=" + string(a.data));
    return 0;
}
"#,
    )
    .unwrap();

    let expected = "\
c=[12, 24, 36]
neg=[-1, -2, -3]
a=[12, 14, 16] alias=[12, 14, 16] hits=2
eq=true ne=false ne_b=true
lt=true gt=true le=true ge=true
get=14
after_idx=[12, 99, 20]
";

    for engine in ["tree", "vm"] {
        let (code, out, err) =
            run(Command::new(bin()).args(["run", "--engine", engine, src.to_str().unwrap()]));
        assert_eq!(code, 0, "lb32 [{engine}] failed:\n{err}");
        assert_eq!(out, expected, "lb32 [{engine}] mismatch");
    }

    let exe = dir.join(if cfg!(windows) { "lb32.exe" } else { "lb32" });
    let (bc, _, berr) = run(Command::new(bin()).args([
        "build",
        src.to_str().unwrap(),
        "-o",
        exe.to_str().unwrap(),
    ]));
    assert_eq!(bc, 0, "lb32 AOT build failed:\n{berr}");
    let (ac, aout, aerr) = run(&mut Command::new(&exe));
    assert_eq!(ac, 0, "lb32 AOT run failed:\n{aerr}");
    assert_eq!(aout, expected, "lb32 AOT mismatch");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 9 (`LB-33`): zero-copy strided list views (`list.view(...)` and
/// `view_of(...)`) share parent storage across tree, VM, and native AOT.
#[test]
fn phase9_lb33_zero_copy_list_views_parity_across_engines() {
    let dir = std::env::temp_dir().join(format!("spid3r_p9_lb33_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("lb33.mt");
    std::fs::write(
        &src,
        r#"fn main() {
    let a = [0.0, 1.0, 2.0, 3.0, 4.0, 5.0];
    let v = a.view(1, 3);
    v[0] = 99.0;
    println("a=" + string(a));
    println("v=" + string(v) + " type=" + type_of(v) + " len=" + string(len(v)) + ":" + string(v.len()));

    // Sub-view via slice() still aliases original parent `a`.
    let sub = v.slice(1, 3);
    sub[1] = 77.0;
    println("after_sub=" + string(a) + " sub=" + string(sub) + " off=" + string(sub.offset()) + " str=" + string(sub.stride()));

    // Strided view via view_of() and reverse view (negative stride).
    let evens = view_of(a, 0, 3, 2);
    evens[1] = 42.0;
    let rev = view_of(a, 5, 3, -2);
    let rev_sum = 0.0;
    for x in rev {
        rev_sum += x;
    }
    println("evens=" + string(evens.to_list()) + " rev=" + string(rev) + " sum=" + string(rev_sum));

    // let-binding aliases; to_list() decouples into an independent copy.
    let alias_v = v;
    let copy_v = v.to_list();
    alias_v[2] = 55.0;
    copy_v[0] = -1.0;
    println("alias_seen=" + string(a[3]) + " copy_isolated=" + string(a[1]) + " copy0=" + string(copy_v[0]));
    return 0;
}
"#,
    )
    .unwrap();

    let expected = "\
a=[0.0, 99.0, 2.0, 3.0, 4.0, 5.0]
v=[99.0, 2.0, 3.0] type=list_view len=3:3
after_sub=[0.0, 99.0, 2.0, 77.0, 4.0, 5.0] sub=[2.0, 77.0] off=2 str=1
evens=[0.0, 42.0, 4.0] rev=[5.0, 77.0, 99.0] sum=181.0
alias_seen=55.0 copy_isolated=99.0 copy0=-1.0
";

    for engine in ["tree", "vm"] {
        let (code, out, err) =
            run(Command::new(bin()).args(["run", "--engine", engine, src.to_str().unwrap()]));
        assert_eq!(code, 0, "lb33 [{engine}] failed:\n{err}");
        assert_eq!(out, expected, "lb33 [{engine}] mismatch");
    }

    let exe = dir.join(if cfg!(windows) { "lb33.exe" } else { "lb33" });
    let (bc, _, berr) = run(Command::new(bin()).args([
        "build",
        src.to_str().unwrap(),
        "-o",
        exe.to_str().unwrap(),
    ]));
    assert_eq!(bc, 0, "lb33 AOT build failed:\n{berr}");
    let (ac, aout, aerr) = run(&mut Command::new(&exe));
    assert_eq!(ac, 0, "lb33 AOT run failed:\n{aerr}");
    assert_eq!(aout, expected, "lb33 AOT mismatch");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 6.6 (`SRV-AOT1`): early `return` or `throw` inside a `for-in` loop
/// must call `spid3r_forin_end` on every exit path (never leaking `ForInState`
/// or its cloned containers), and `HttpServer.dispatch` must not leak across
/// repeated dynamic route requests.
#[test]
fn phase66_srv_aot1_forin_early_return_and_throw_do_not_leak() {
    let dir = std::env::temp_dir().join(format!("spid3r_p66_aot1_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("forin_leak.mt");
    std::fs::write(
        &src,
        r#"import "http";

fn early_ret(routes) {
    for r in routes {
        return r["k"];
    }
    return 0;
}

fn early_throw(routes) {
    for r in routes {
        throw "boom";
    }
    return 0;
}

fn main() {
    let routes = [map("k", 1), map("k", 2)];
    let i = 0;
    while i < 5000 {
        let _x = early_ret(routes);
        try {
            let _y = early_throw(routes);
        } catch (e) {
            let _m = e;
        }
        i += 1;
    }
    let after_forin = gc_live_cells();

    let app = new HttpServer();
    app.get("/users/:id", fn(req) {
        return http_json(200, map("id", req["params"]["id"], "ok", true));
    });
    let j = 0;
    while j < 5000 {
        let req = map("method", "GET", "path", "/users/42", "headers", map(), "body", "", "body_bytes", bytes(0));
        let _res = app.dispatch(req);
        j += 1;
    }
    let after_http = gc_live_cells();
    println("forin=" + string(after_forin) + " http=" + string(after_http));
    if after_forin < 1000 and after_http < 1000 {
        println("OK");
    } else {
        println("LEAK");
    }
    return 0;
}
"#,
    )
    .unwrap();

    let exe = dir.join(if cfg!(windows) {
        "forin_leak.exe"
    } else {
        "forin_leak"
    });
    let (bc, _, berr) = run(Command::new(bin()).args([
        "build",
        src.to_str().unwrap(),
        "-o",
        exe.to_str().unwrap(),
    ]));
    assert_eq!(bc, 0, "srv_aot1 AOT build failed:\n{berr}");
    let (ac, aout, aerr) = run(&mut Command::new(&exe));
    assert_eq!(ac, 0, "srv_aot1 AOT run failed:\n{aerr}");
    assert!(
        aout.contains("OK"),
        "srv_aot1 AOT leaked ForInState/HTTP cells:\n{aout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 6.6 (`SRV-GC1`): continuous multi-threaded cyclic allocation must
/// trigger cooperative STW collection mid-load in an isolated process, keeping
/// `gc_live_cells()` bounded well below the 640,000 cells created.
#[test]
fn phase66_srv_gc1_multithreaded_continuous_cycles_bounded_mid_load() {
    let dir = std::env::temp_dir().join(format!("spid3r_p66_srv_gc1_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create srv_gc1 workdir");

    let src = dir.join("mt_cyc.matrix");
    std::fs::write(
        &src,
        r#"async fn recv(c) { return await c; }
fn worker(rounds: int) -> int {
    let i = 0;
    while i < rounds {
        let a = [i];
        let b = [a];
        a.push(b);
        i += 1;
    }
    return i;
}
fn main() {
    let ch = channel();
    let w = 0;
    while w < 8 {
        spawn fn() { ch.send(worker(40000)); };
        w += 1;
    }
    let k = 0;
    while k < 8 {
        recv(ch);
        k += 1;
    }
    let live_before = gc_live_cells();
    let swept = gc_collect();
    let live_after = gc_live_cells();
    println("before=" + string(live_before) + " swept=" + string(swept) + " after=" + string(live_after));
    if live_before < 350000 and live_after < 50 {
        println("OK");
    } else {
        println("UNBOUNDED");
    }
    return 0;
}
"#,
    )
    .unwrap();

    let (vc, vout, verr) =
        run(Command::new(bin()).args(["run", "--engine", "vm", src.to_str().unwrap()]));
    assert_eq!(vc, 0, "srv_gc1 VM run failed:\n{verr}");
    assert!(
        vout.contains("OK"),
        "srv_gc1 VM failed to bound MT cyclic cells mid-load:\n{vout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 5 (`P5-4`): `spid3rinfo()["Memory"]` exposes enterprise GC, AOT slab,
/// and JIT cache telemetry identically across `tree`, `vm`, and `aot`.
#[test]
fn p5_4_spid3rinfo_memory_telemetry_across_engines() {
    let dir = std::env::temp_dir().join(format!("spid3r_p5_4_mem_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create p5_4 workdir");

    let src = dir.join("mem_info.matrix");
    std::fs::write(
        &src,
        r#"fn main() {
    let _ = gc_collect();
    let info = spid3rinfo();
    let mem = info["Memory"];
    let aot_mem = info["AOT Memory"];
    let entry_b = int(mem["gc entry bytes"]);
    let live_slabs = int(mem["aot live slabs"]);
    let jit_b = int(mem["jit resident bytes"]);
    let ok = entry_b > 0 and entry_b <= 24
        and mem["gc tenured pacing"].contains(".")
        and live_slabs >= 0
        and jit_b >= 0
        and aot_mem["Live slabs"] == mem["aot live slabs"]
        and aot_mem["Heap sweeps"] == mem["aot sweeps"];
    println("entry=" + string(entry_b) + " pacing=" + mem["gc tenured pacing"] + " ok=" + string(ok));
    if ok {
        println("OK");
    } else {
        println("BAD");
    }
    return 0;
}
"#,
    )
    .unwrap();

    for engine in ["tree", "vm"] {
        let (code, out, err) =
            run(Command::new(bin()).args(["run", "--engine", engine, src.to_str().unwrap()]));
        assert_eq!(code, 0, "p5_4 {engine} run failed:\n{err}");
        assert!(out.contains("OK"), "p5_4 {engine} bad telemetry:\n{out}");
    }

    if native_available() {
        let exe = dir.join(if cfg!(windows) {
            "mem_info.exe"
        } else {
            "mem_info"
        });
        let (bc, _, berr) = run(Command::new(bin()).args([
            "build",
            src.to_str().unwrap(),
            "-o",
            exe.to_str().unwrap(),
        ]));
        assert_eq!(bc, 0, "p5_4 AOT build failed:\n{berr}");
        let (ac, aout, aerr) = run(&mut Command::new(&exe));
        assert_eq!(ac, 0, "p5_4 AOT run failed:\n{aerr}");
        assert!(aout.contains("OK"), "p5_4 AOT bad telemetry:\n{aout}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
