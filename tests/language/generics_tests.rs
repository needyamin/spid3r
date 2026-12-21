//! R10.2 & R10.3: Real generic syntax, constraints, explicit instantiation,
//! AOT monomorphization, and unboxed `list<int>` / `list<float>` parity across
//! tree, VM, and native AOT backends.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use spid3r_lang::{parser, semantic};

fn bin() -> PathBuf {
    for key in ["CARGO_BIN_EXE_spid3r", "CARGO_BIN_EXE_spidr"] {
        if let Ok(p) = std::env::var(key) {
            let p = PathBuf::from(p);
            if p.is_file() {
                return p;
            }
        }
    }
    let exe = std::env::current_exe().expect("test executable path");
    let profile_dir = exe
        .parent()
        .and_then(|deps| deps.parent())
        .expect("profile directory");
    for stem in ["spid3r", "spidr"] {
        let cand = profile_dir.join(format!("{}{}", stem, std::env::consts::EXE_SUFFIX));
        if cand.is_file() {
            return cand;
        }
    }
    panic!("spid3r binary not found next to {}", profile_dir.display());
}

fn assert_all_engines(name: &str, src: &str, expected: &str) {
    let dir = std::env::temp_dir().join(format!("spid3r_gen_{}_{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file = dir.join("app.matrix");
    std::fs::write(&file, src).expect("write");

    for engine in ["tree", "vm"] {
        let o = Command::new(bin())
            .args(["run", "--engine", engine, file.to_str().unwrap()])
            .output()
            .expect("spawn spid3r");
        assert_eq!(
            o.status.code(),
            Some(0),
            "[{engine}] stderr: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&o.stdout).replace("\r\n", "\n"),
            expected,
            "[{engine}] stdout mismatch"
        );
    }

    #[cfg(feature = "native")]
    {
        let exe_out = dir.join(format!("app{}", std::env::consts::EXE_SUFFIX));
        let b = Command::new(bin())
            .args([
                "build",
                file.to_str().unwrap(),
                "-o",
                exe_out.to_str().unwrap(),
            ])
            .output()
            .expect("build native");
        assert_eq!(
            b.status.code(),
            Some(0),
            "[native build] stderr: {}",
            String::from_utf8_lossy(&b.stderr)
        );
        let r = Command::new(&exe_out).output().expect("run native");
        assert_eq!(
            r.status.code(),
            Some(0),
            "[native run] stderr: {}",
            String::from_utf8_lossy(&r.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&r.stdout).replace("\r\n", "\n"),
            expected,
            "[native] stdout mismatch"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn generic_instantiation_multi_args_and_monomorphization_parity() {
    let src = r#"
interface Named {
    fn tag(self) -> string;
}

class Item implements Named {
    public let label: string;
    new(label: string) { self.label = label; }
    public fn tag(self) -> string { return self.label; }
}

class Box<T> {
    public let value;
    new(value) { self.value = value; }
    public fn get(self) { return self.value; }
}

fn identity<T>(x: T) -> T {
    return x;
}

fn add_num<T: Numeric>(a: T, b: T) -> T {
    return a + b;
}

fn cmp_eq<T: Comparable>(a: T, b: T) -> bool {
    return a == b;
}

fn show_tag<T: Named>(x: T) -> string {
    return x.tag();
}

fn nested_types(m: map<string, list<int>>, r: result<int, string>) -> int {
    let _ = r;
    return m["k"][0];
}

fn main() {
    let a: int = identity<int>(42);
    let b = add_num<int>(10, 32);
    let f = add_num<float>(1.5, 2.5);
    let eq = cmp_eq<string>("hi", "hi");
    let it = new Item("ok");
    let tg = show_tag<Item>(it);
    let bx = new Box<int>(99);
    let m: map<string, list<int>> = {"k": [7, 8]};
    let n = nested_types(m, ok(1));
    println(a);
    println(b);
    println(f);
    println(eq);
    println(tg);
    println(bx.get());
    println(n);
    return 0;
}
"#;
    assert_all_engines("mono", src, "42\n42\n4.0\ntrue\nok\n99\n7\n");
}

#[test]
fn unboxed_typed_lists_parity_and_bounds() {
    let src = r#"
fn sum_unboxed() -> int {
    let xs: list<int> = [1, 2, 3];
    xs.push(4);
    xs.push(5);
    xs[1] = xs[1] + 10;
    let last = xs.pop();
    let total = 0;
    let i = 0;
    while i < xs.len() {
        total = total + xs[i];
        i = i + 1;
    }
    return total + last;
}

fn sum_floats() -> float {
    let fs: list<float> = [];
    fs.push(1.5);
    fs.push(2.5);
    fs[0] = 3.5;
    return fs[0] + fs[1];
}

fn main() {
    println(sum_unboxed());
    println(sum_floats());
    return 0;
}
"#;
    assert_all_engines("unboxed_lists", src, "25\n6.0\n");
}

#[test]
fn generic_checker_rejects_mismatched_args_and_violated_bounds() {
    let bad_arg = r#"
fn identity<T>(x: T) -> T { return x; }
fn main() {
    let _ = identity<int>("not-an-int");
    return 0;
}
"#;
    let p1 = parser::parse_file(bad_arg, Arc::from("bad_arg.matrix")).expect("parse");
    let e1 = semantic::check_file(&p1, true, "bad_arg.matrix").expect_err("must reject");
    assert!(
        e1.message.contains("expects int, got string"),
        "{}",
        e1.message
    );

    let bad_bound = r#"
fn add_num<T: Numeric>(a: T, b: T) -> T { return a + b; }
fn main() {
    let _ = add_num<string>("a", "b");
    return 0;
}
"#;
    let p2 = parser::parse_file(bad_bound, Arc::from("bad_bound.matrix")).expect("parse");
    let e2 = semantic::check_file(&p2, true, "bad_bound.matrix").expect_err("must reject");
    assert!(
        e2.message.contains("does not satisfy constraint 'Numeric'"),
        "{}",
        e2.message
    );

    let bad_arity = r#"
fn identity<T>(x: T) -> T { return x; }
fn main() {
    let _ = identity<int, string>(1);
    return 0;
}
"#;
    let p3 = parser::parse_file(bad_arity, Arc::from("bad_arity.matrix")).expect("parse");
    let e3 = semantic::check_file(&p3, true, "bad_arity.matrix").expect_err("must reject");
    assert!(
        e3.message.contains("expects 1 type argument(s), got 2"),
        "{}",
        e3.message
    );
}

#[test]
fn unboxed_list_indexed_and_forin_accumulators_match_all_engines() {
    let src = r#"
fn accum_f64(n: int) -> float {
    let xs: list<float> = [];
    let i = 0;
    while i < n {
        xs.push(i * 1.5);
        i += 1;
    }
    let acc = 0.0;
    let j = 0;
    while j < n {
        acc = acc + xs[j];
        j += 1;
    }
    for x in xs {
        acc += x;
    }
    return acc;
}

fn accum_i64() -> int {
    let ys = [10, 20, 30, 40];
    let sum = 0;
    for v in ys {
        sum += v;
    }
    let min_i = -9223372036854775807 - 1;
    let min_rem = 0;
    try {
        min_rem = min_i % -1;
    } catch (_) {
        min_rem = 0;
    }
    return sum + min_rem;
}

fn main() {
    println(accum_f64(6));
    println(accum_i64());
    return 0;
}
"#;
    assert_all_engines("unboxed_accumulators", src, "45.0\n100\n");
}

#[cfg(feature = "native")]
#[test]
fn aot_div_mod_edge_traps_match_runtime_errors() {
    let dir = std::env::temp_dir().join(format!("spid3r_aot_traps_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");

    let cases = [
        (
            "div_zero",
            "fn main() { let a = 10; let b = 0; println(a / b); return 0; }\n",
            "division by zero",
        ),
        (
            "mod_zero",
            "fn main() { let a = 10; let b = 0; println(a % b); return 0; }\n",
            "modulo by zero",
        ),
        (
            "min_div_m1",
            "fn main() { let a = -9223372036854775807 - 1; let b = -1; println(a / b); return 0; }\n",
            "integer overflow: -9223372036854775808 / -1",
        ),
        (
            "min_mod_m1",
            "fn main() { let a = -9223372036854775807 - 1; let b = -1; println(a % b); return 0; }\n",
            "integer overflow: -9223372036854775808 % -1",
        ),
    ];

    for (name, src, needle) in cases {
        let file = dir.join(format!("{name}.matrix"));
        let exe = dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&file, src).expect("write");
        let b = Command::new(bin())
            .args([
                "build",
                "--release",
                file.to_str().unwrap(),
                "-o",
                exe.to_str().unwrap(),
            ])
            .output()
            .expect("build native");
        assert_eq!(
            b.status.code(),
            Some(0),
            "[{name}] build stderr: {}",
            String::from_utf8_lossy(&b.stderr)
        );
        let r = Command::new(&exe).output().expect("run trap exe");
        assert_eq!(r.status.code(), Some(1), "[{name}] expected exit 1");
        let err = String::from_utf8_lossy(&r.stderr);
        assert!(
            err.contains(needle),
            "[{name}] expected stderr containing '{needle}', got '{err}'"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(feature = "native")]
#[test]
fn aot_run_native_cache_sandbox_and_tamper() {
    let dir = std::env::temp_dir().join(format!("spid3r_aot_cache_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cache_dir = dir.join("cache");
    std::fs::create_dir_all(&cache_dir).expect("mkdir");
    let script = dir.join("hello.matrix");
    std::fs::write(&script, "fn main() { println(\"CACHE_OK\"); return 0; }\n").expect("write");

    let miss = Command::new(bin())
        .args(["run", "--native", script.to_str().unwrap()])
        .env("SPID3R_AOT_CACHE_DIR", &cache_dir)
        .output()
        .expect("run --native miss");
    assert_eq!(
        miss.status.code(),
        Some(0),
        "miss stderr: {}",
        String::from_utf8_lossy(&miss.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&miss.stdout).replace("\r\n", "\n"),
        "CACHE_OK\n"
    );

    let hit = Command::new(bin())
        .args(["run", "--native", script.to_str().unwrap()])
        .env("SPID3R_AOT_CACHE_DIR", &cache_dir)
        .output()
        .expect("run --native hit");
    assert_eq!(hit.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&hit.stdout).replace("\r\n", "\n"),
        "CACHE_OK\n"
    );

    let sbox = Command::new(bin())
        .args(["run", "--native", "--sandbox", script.to_str().unwrap()])
        .env("SPID3R_AOT_CACHE_DIR", &cache_dir)
        .output()
        .expect("run --native --sandbox");
    assert_eq!(sbox.status.code(), Some(2));

    let cached_exe = std::fs::read_dir(&cache_dir)
        .expect("read cache dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_none_or(|ext| ext != "sha256"))
        .expect("cached exe in dir");
    let mut bytes = std::fs::read(&cached_exe).expect("read cached exe");
    bytes.push(0);
    std::fs::write(&cached_exe, &bytes).expect("tamper cached exe");

    let tampered = Command::new(bin())
        .args(["run", "--native", script.to_str().unwrap()])
        .env("SPID3R_AOT_CACHE_DIR", &cache_dir)
        .output()
        .expect("run --native tampered");
    assert_eq!(tampered.status.code(), Some(4));
    assert!(
        tampered.stdout.is_empty(),
        "tampered binary must not execute"
    );
    assert!(
        String::from_utf8_lossy(&tampered.stderr).contains("failed SHA-256 verification"),
        "stderr: {}",
        String::from_utf8_lossy(&tampered.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn phase1_untyped_ulist_hoisting_and_ascii_str_indexing_parity() {
    let src = r#"
fn min3(a: int, b: int, c: int) -> int {
    let m = a;
    if b < m { m = b; }
    if c < m { m = c; }
    return m;
}

fn loops_pat(n: int, u_str: string) -> int {
    let u = int(u_str);
    let arr = list();
    let i = 0;
    while i < n {
        arr.push(0);
        i = i + 1;
    }
    let oi = 0;
    while oi < n {
        let acc = arr[oi];
        let j = 0;
        while j < 10 {
            acc = acc + (j % u);
            j = j + 1;
        }
        arr[oi] = acc + 7;
        oi = oi + 1;
    }
    return arr[n - 1] + len(arr);
}

fn lev_pat(s1: string, s2: string) -> int {
    let m = len(s1);
    let n = len(s2);
    let prev = list();
    let curr = list();
    let i = 0;
    while i <= m {
        prev.push(i);
        curr.push(0);
        i = i + 1;
    }
    let ii = 1;
    while ii <= n {
        curr[0] = ii;
        let j = 1;
        while j <= m {
            let cost = 1;
            if s1[j - 1] == s2[ii - 1] {
                cost = 0;
            }
            let del = prev[j] + 1;
            let ins = curr[j - 1] + 1;
            let sub = prev[j - 1] + cost;
            curr[j] = min3(del, ins, sub);
            j = j + 1;
        }
        let k = 0;
        while k <= m {
            prev[k] = curr[k];
            k = k + 1;
        }
        ii = ii + 1;
    }
    return prev[m];
}

fn mixed_and_escaping() -> string {
    let m = list();
    m.push(1);
    m.push("x");
    let alias_src = list();
    alias_src.push(10);
    let alias_dst = alias_src;
    alias_dst.push(20);
    let chained = list();
    chained.push(m[0]);
    let eq_neg = "";
    let s = "abcdefghi";
    let t = "abcxefghi";
    let idx = 0;
    while idx < len(s) {
        if s[idx] == t[idx] {
            eq_neg = eq_neg + s[idx];
        } else {
            eq_neg = eq_neg + "?";
        }
        idx = idx + 1;
    }
    let neg_c = s[-1];
    let lit_cmp = false;
    let ii = 0;
    while ii < 1 {
        if s[0] == "a" and "i" == s[-1] {
            lit_cmp = true;
        }
        ii = ii + 1;
    }
    return string(m[1]) + "," + string(len(alias_src)) + "," + string(chained[0]) + "," + eq_neg + "," + neg_c + "," + string(lit_cmp);
}

fn utf8_and_oob() -> string {
    let u = "café";
    let e = "🚀a";
    let i = 0;
    let out = "";
    while i < 1 {
        out = u[3] + "," + e[0] + "," + e[1] + "," + u[-1];
        i = i + 1;
    }
    let caught = false;
    try {
        let j = 0;
        while j < 1 {
            let _c = u[9];
            j = j + 1;
        }
    } catch (_) {
        caught = true;
    }
    let s1 = "ab";
    let s2 = "cd";
    let order = false;
    try {
        let k = 0;
        while k < 1 {
            if s1[9] == s2[9] {
                order = true;
            }
            k = k + 1;
        }
    } catch (err) {
        order = string(err).contains("out of bounds");
    }
    return out + "," + string(caught) + "," + string(order);
}

fn loop_local_cleanup() -> int {
    let total = 0;
    let i = 0;
    while i < 50 {
        let tmp = list();
        tmp.push(i);
        tmp.push(i + 1);
        total = total + tmp[0] + tmp[1];
        i = i + 1;
    }
    return total;
}

fn main() {
    println(loops_pat(20, "4"));
    println(lev_pat("kitten", "sitting"));
    println(lev_pat("abcdef123", "abcxyz123"));
    println(mixed_and_escaping());
    println(utf8_and_oob());
    println(loop_local_cleanup());
    return 0;
}
"#;
    assert_all_engines(
        "phase1_untyped_ulist_str",
        src,
        "40\n3\n3\nx,2,1,abc?efghi,i,true\né,🚀,a,é,true,true\n2500\n",
    );
}

#[test]
fn phase1_shadowed_len_and_int_not_misoptimized() {
    let src = r#"
fn len(x) {
    return "custom_len:" + string(x);
}

fn int(x) {
    return "custom_int:" + string(x);
}

fn main() {
    let a = len(7);
    let b = int(9);
    println(a);
    println(b);
    return 0;
}
"#;
    assert_all_engines(
        "phase1_shadowed_len_int",
        src,
        "custom_len:7\ncustom_int:9\n",
    );
}
