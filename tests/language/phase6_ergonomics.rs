use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spid3r"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("spid3r_p6_{}_{}_{}", tag, std::process::id(), n));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_src(dir: &Path, name: &str, src: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, src).unwrap();
    p
}

fn run_cmd(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(bin())
        .args(args)
        .output()
        .expect("spawn spid3r");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
        String::from_utf8_lossy(&out.stderr).replace("\r\n", "\n"),
    )
}

fn assert_4way_eq(tag: &str, src: &str, expected_stdout: &str, expected_code: i32) {
    let dir = temp_dir(tag);
    let file = write_src(&dir, "prog.matrix", src);
    let fstr = file.to_str().unwrap();

    // tree
    let (tc, to, te) = run_cmd(&["run", "--engine", "tree", fstr]);
    assert_eq!(tc, expected_code, "[{tag}] tree rc={tc} stderr={te}");
    assert_eq!(to, expected_stdout, "[{tag}] tree stdout mismatch");

    // vm
    let (vc, vo, ve) = run_cmd(&["run", "--engine", "vm", fstr]);
    assert_eq!(vc, expected_code, "[{tag}] vm rc={vc} stderr={ve}");
    assert_eq!(vo, expected_stdout, "[{tag}] vm stdout mismatch");

    // compile + exec
    let bc = dir.join("prog.matrixc");
    let bcstr = bc.to_str().unwrap();
    let (cc, co, ce) = run_cmd(&["compile", fstr, "-o", bcstr]);
    assert_eq!(cc, 0, "[{tag}] compile failed: {co}{ce}");
    let (ec, eo, ee) = run_cmd(&["exec", bcstr]);
    assert_eq!(ec, expected_code, "[{tag}] exec rc={ec} stderr={ee}");
    assert_eq!(eo, expected_stdout, "[{tag}] exec stdout mismatch");

    // native AOT
    #[cfg(feature = "native")]
    {
        let exe = if cfg!(windows) {
            dir.join("prog.exe")
        } else {
            dir.join("prog")
        };
        let exestr = exe.to_str().unwrap();
        let (bc2, bo2, be2) = run_cmd(&["build", fstr, "-o", exestr]);
        assert_eq!(bc2, 0, "[{tag}] build failed: {bo2}{be2}");
        let nout = Command::new(&exe).output().expect("run native exe");
        let nc = nout.status.code().unwrap_or(-1);
        let no = String::from_utf8_lossy(&nout.stdout).replace("\r\n", "\n");
        let ne = String::from_utf8_lossy(&nout.stderr).replace("\r\n", "\n");
        assert_eq!(nc, expected_code, "[{tag}] native rc={nc} stderr={ne}");
        assert_eq!(no, expected_stdout, "[{tag}] native stdout mismatch");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p6_destructuring_bindings_and_errors() {
    let src = r#"
fn main() -> int {
    let xs = [10, 20, 30, 40];
    let [head, ...tail] = xs;
    println("head=" + string(head) + " tail=" + string(tail));

    let [a, _, ...rest] = xs;
    println("a=" + string(a) + " rest=" + string(rest));

    let m = {"name": "Spid3r", "age": 3};
    let {name, age} = m;
    println("name=" + name + " age=" + string(age));

    let obj = {"user": {"id": 7, "tags": ["alpha", "beta", "gamma"]}};
    let {user: {id, tags: [first, ...others]}} = obj;
    println("id=" + string(id) + " first=" + first + " others=" + string(others));

    let msg = "";
    try {
        let [x, y] = [1];
        println(string(x) + string(y));
    } catch e {
        msg = "caught";
    }
    println("mismatch=" + msg);

    let msg2 = "";
    try {
        let {missing_key} = {"a": 1};
        println(string(missing_key));
    } catch e {
        msg2 = "caught";
    }
    println("missing=" + msg2);
    return 0;
}
"#;
    let expected = concat!(
        "head=10 tail=[20, 30, 40]\n",
        "a=10 rest=[30, 40]\n",
        "name=Spid3r age=3\n",
        "id=7 first=alpha others=[beta, gamma]\n",
        "mismatch=caught\n",
        "missing=caught\n",
    );
    assert_4way_eq("destructuring", src, expected, 0);
}

#[test]
fn p6_match_patterns_and_exhaustiveness() {
    let src = r#"
enum Color {
    Red,
    Green,
    Blue,
}

enum Res {
    Ok(val),
    Err(val),
}

fn classify_num(n: int) -> string {
    return match (n) {
        -5..0 => "neg",
        0 => "zero",
        1 | 2 | 3 => "small",
        k @ 4..10 => "mid:" + string(k),
        _ => "other",
    };
}

fn classify_color(c: Color) -> string {
    return match (c) {
        Red | Green => "rg",
        Blue => "b",
    };
}

fn unpack_res(r: Res) -> int {
    return match (r) {
        Ok(x) | Err(x) => x,
    };
}

fn describe_list(xs) -> string {
    return match (xs) {
        [] => "empty",
        [one] => "one:" + string(one),
        [h, ...t] => "h=" + string(h) + ",len=" + string(t.len()),
        _ => "notlist",
    };
}

fn describe_map(m) -> string {
    return match (m) {
        {"kind": "ok", val} => "ok:" + string(val),
        {kind: "err", code: c @ 400..500} => "client:" + string(c),
        _ => "other",
    };
}

fn describe_at_list(xs) -> string {
    return match (xs) {
        whole @ [h, ...t] => "n=" + string(whole.len()) + ",h=" + string(h) + ",t=" + string(t.len()),
        _ => "empty",
    };
}

fn main() -> int {
    println(classify_num(-3));
    println(classify_num(0));
    println(classify_num(2));
    println(classify_num(7));
    println(classify_num(10));
    println(classify_color(Red()));
    println(classify_color(Green()));
    println(classify_color(Blue()));
    println(string(unpack_res(Ok(11))) + "," + string(unpack_res(Err(22))));
    println(describe_list([]));
    println(describe_list([9]));
    println(describe_list([1, 2, 3, 4]));
    println(describe_map({"kind": "ok", "val": 42}));
    println(describe_map({"kind": "err", "code": 404}));
    println(describe_map({"kind": "err", "code": 500}));
    println(describe_at_list([5, 6, 7]));
    return 0;
}
"#;
    let expected = concat!(
        "neg\n",
        "zero\n",
        "small\n",
        "mid:7\n",
        "other\n",
        "rg\n",
        "rg\n",
        "b\n",
        "11,22\n",
        "empty\n",
        "one:9\n",
        "h=1,len=3\n",
        "ok:42\n",
        "client:404\n",
        "other\n",
        "n=3,h=5,t=2\n",
    );
    assert_4way_eq("match_patterns", src, expected, 0);

    // Exhaustiveness rejection for missing variant.
    let dir = temp_dir("match_non_exhaustive");
    let bad_exh = write_src(
        &dir,
        "bad_exh.matrix",
        r#"
enum Color { Red, Green, Blue }
fn f(c: Color) -> int {
    return match (c) {
        Red | Green => 1,
    };
}
fn main() -> int { return f(Red()); }
"#,
    );
    let (c, _, e) = run_cmd(&["check", bad_exh.to_str().unwrap()]);
    assert_ne!(c, 0, "expected non-exhaustive match error");
    assert!(e.contains("Blue"), "expected Blue in stderr: {e}");

    // Or-pattern mismatched binding sets rejected.
    let bad_or = write_src(
        &dir,
        "bad_or.matrix",
        r#"
enum Res { Ok(val), Err(val) }
fn f(r: Res) -> int {
    return match (r) {
        Ok(x) | Err(y) => x,
    };
}
fn main() -> int { return f(Ok(1)); }
"#,
    );
    let (c2, _, e2) = run_cmd(&["check", bad_or.to_str().unwrap()]);
    assert_ne!(c2, 0, "expected or-pattern binding mismatch error");
    assert!(
        e2.to_lowercase().contains("bind")
            || e2.to_lowercase().contains("or-pattern")
            || e2.contains("same"),
        "unexpected stderr for mismatched or-pattern: {e2}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p6_ranges_and_slice_subscripts() {
    let src = r#"
fn main() -> int {
    let xs = [10, 20, 30, 40, 50];
    println("l1=" + string(xs[1..4]));
    println("l2=" + string(xs[..3]));
    println("l3=" + string(xs[2..]));
    println("l4=" + string(xs[..]));
    println("l5=" + string(xs[-3..-1]));
    println("l6=" + string(xs[-2..]));
    println("l7=" + string(xs[..-1]));
    println("l8=" + string(xs[-99..99]));
    println("l9=" + string(xs[4..2]));

    let s = "abcdef";
    println("s1=" + s[1..4] + " s2=" + s[..2] + " s3=" + s[4..] + " s4=" + s[..]);
    println("s5=" + s[-3..-1] + " s6=" + s[4..1] + " s7=" + s[-99..99]);

    let u = "héllo";
    println("u1=" + u[1..4] + " u2=" + u[-2..]);

    let b = bytes("abcdef");
    println("b1=" + b[1..4].to_string().unwrap() + " b2=" + b[-2..].to_string().unwrap() + " b3=" + b[4..2].to_string().unwrap());

    let r = 0..5;
    let sum = 0;
    for i in r { sum += i; }
    for j in r { sum += j; }
    println("rsum=" + string(sum));

    let strict_err = "";
    try {
        let _bad = xs.slice(4, 2);
        strict_err = "none";
    } catch e {
        strict_err = "err";
    }
    println("strict=" + strict_err);
    return 0;
}
"#;
    let expected = concat!(
        "l1=[20, 30, 40]\n",
        "l2=[10, 20, 30]\n",
        "l3=[30, 40, 50]\n",
        "l4=[10, 20, 30, 40, 50]\n",
        "l5=[30, 40]\n",
        "l6=[40, 50]\n",
        "l7=[10, 20, 30, 40]\n",
        "l8=[10, 20, 30, 40, 50]\n",
        "l9=[]\n",
        "s1=bcd s2=ab s3=ef s4=abcdef\n",
        "s5=de s6= s7=abcdef\n",
        "u1=éll u2=lo\n",
        "b1=bcd b2=ef b3=\n",
        "rsum=20\n",
        "strict=err\n",
    );
    assert_4way_eq("ranges_slices", src, expected, 0);
}

#[test]
fn p6_user_iterator_protocol_and_stdlib_iter() {
    let src = r#"
import "iter" as it;

class Counter implements Iterator {
    public let cur: int;
    public let limit: int;

    public fn new(limit: int) {
        self.cur = 0;
        self.limit = limit;
    }

    public fn next(self) -> option {
        if self.cur >= self.limit {
            return none;
        }
        let v = self.cur;
        self.cur += 1;
        return some(v);
    }
}

class Fib implements Iterator {
    public let a: int;
    public let b: int;

    public fn new() {
        self.a = 0;
        self.b = 1;
    }

    public fn next(self) -> option {
        let v = self.a;
        let nxt = self.a + self.b;
        self.a = self.b;
        self.b = nxt;
        return some(v);
    }
}

class Boom implements Iterator {
    public let step: int;
    public fn new() { self.step = 0; }
    public fn next(self) -> option {
        self.step += 1;
        if self.step == 2 {
            throw "iter_boom";
        }
        return some(self.step);
    }
}

class BadIter {
    public fn new() {}
    public fn next(self) -> int {
        return 42;
    }
}

fn main() -> int {
    let out = [];
    for x in new Counter(4) {
        out.push(x);
    }
    println("cnt=" + string(out));

    let fibs = [];
    for f in new Fib() {
        if f > 21 {
            break;
        }
        fibs.push(f);
    }
    println("fib=" + string(fibs));

    let b_seen = [];
    let b_err = "";
    try {
        for v in new Boom() {
            b_seen.push(v);
        }
    } catch e {
        b_err = "caught";
    }
    println("boom=" + string(b_seen) + "," + b_err);

    let bad_err = "";
    try {
        for v in new BadIter() {
            println(string(v));
        }
    } catch e {
        bad_err = "caught";
    }
    println("bad=" + bad_err);

    let comb = it.iter(new Counter(10))
        .filter(fn(x) { return x % 2 == 0; })
        .map(fn(x) { return x * 10; })
        .take(3)
        .collect();
    println("comb=" + string(comb));
    return 0;
}
"#;
    let expected = concat!(
        "cnt=[0, 1, 2, 3]\n",
        "fib=[0, 1, 1, 2, 3, 5, 8, 13, 21]\n",
        "boom=[1],caught\n",
        "bad=caught\n",
        "comb=[0, 20, 40]\n",
    );
    assert_4way_eq("iterator_protocol", src, expected, 0);

    // Missing next() rejected by `implements Iterator`.
    let dir = temp_dir("iter_missing_next");
    let bad = write_src(
        &dir,
        "bad.matrix",
        "class Empty implements Iterator { public fn new() {} }\nfn main() -> int { return 0; }\n",
    );
    let (c, _, e) = run_cmd(&["check", bad.to_str().unwrap()]);
    assert_ne!(c, 0, "expected implements Iterator error");
    assert!(e.contains("next"), "expected missing next in stderr: {e}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p6_defer_scope_exit_and_contextual_ident() {
    let src = r#"
let log = [];

fn record(s: string) {
    log.push(s);
}

fn on_normal() {
    defer record("d1");
    defer record("d2");
    record("body");
}

fn on_return() -> int {
    defer record("r1");
    record("rbody");
    defer record("r2");
    return 42;
}

fn on_loop() {
    for i in 0..4 {
        defer record("loop:" + string(i));
        if i == 1 {
            continue;
        }
        if i == 3 {
            break;
        }
        record("iter:" + string(i));
    }
}

fn on_throw() {
    try {
        defer record("t1");
        defer {
            record("t2a");
            record("t2b");
        }
        throw "boom";
    } catch e {
        record("caught");
    }
}

fn on_nested_if(flag: bool) {
    defer record("outer");
    if flag {
        defer record("inner");
        record("then");
    }
    record("after");
}

fn defer_as_ident() -> int {
    let defer = 10;
    return defer + 5;
}

fn main() -> int {
    on_normal();
    let r = on_return();
    on_loop();
    on_throw();
    on_nested_if(true);
    println("r=" + string(r));
    println("ident=" + string(defer_as_ident()));
    println(log.join(","));
    return 0;
}
"#;
    let expected = concat!(
        "r=42\n",
        "ident=15\n",
        "body,d2,d1,rbody,r2,r1,iter:0,loop:0,loop:1,iter:2,loop:2,loop:3,t2a,t2b,t1,caught,then,inner,after,outer\n",
    );
    assert_4way_eq("defer", src, expected, 0);

    // Control-flow directly inside defer is rejected.
    let dir = temp_dir("defer_bad_cf");
    for (name, body) in [
        ("ret", "fn f() { defer return; }"),
        ("brk", "fn f() { while true { defer break; break; } }"),
        ("cnt", "fn f() { while true { defer continue; break; } }"),
    ] {
        let p = write_src(
            &dir,
            &format!("{name}.matrix"),
            &format!("{body}\nfn main() -> int {{ return 0; }}\n"),
        );
        let (c, _, e) = run_cmd(&["check", p.to_str().unwrap()]);
        assert_ne!(
            c, 0,
            "[{name}] expected semantic error for control flow inside defer"
        );
        assert!(e.to_lowercase().contains("defer"), "[{name}] stderr={e}");
    }

    // return inside a closure inside defer IS allowed.
    let ok = write_src(
        &dir,
        "ok_closure.matrix",
        "fn main() -> int { defer { let g = fn() { return 1; }; let _ = g(); } return 0; }\n",
    );
    let (oc, _, oe) = run_cmd(&["check", ok.to_str().unwrap()]);
    assert_eq!(oc, 0, "expected closure return inside defer to pass: {oe}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p6_fmt_roundtrip_idempotent() {
    let dir = temp_dir("fmt");
    let src = r#"enum Color {
    Red,
    Green,
    Blue,
}

fn demo(xs, m, c: Color) -> int {
    let [h, ...t] = xs;
    let {a, b} = m;
    defer {
        println(string(h));
    }
    let s = xs[1..3];
    let p = xs[..2];
    let q = xs[1..];
    let r = xs[..];
    return match (c) {
        Red | Green => s.len() + p.len() + q.len() + r.len() + t.len() + a + b,
        Blue => 0,
    };
}

fn main() -> int {
    return demo([1, 2, 3, 4], {"a": 1, "b": 2}, Red());
}
"#;
    let file = write_src(&dir, "fmt.matrix", src);
    let fstr = file.to_str().unwrap();
    let (c1, _, e1) = run_cmd(&["fmt", fstr]);
    assert_eq!(c1, 0, "fmt failed: {e1}");
    let (c2, _, e2) = run_cmd(&["fmt", "--check", fstr]);
    assert_eq!(c2, 0, "fmt --check not idempotent: {e2}");
    let _ = std::fs::remove_dir_all(&dir);
}
