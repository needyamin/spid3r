use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spid3r"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("spid3r_p7_{}_{}_{}", tag, std::process::id(), n));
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
fn p7_labeled_loops_and_errors() {
    let src = r#"
fn main() -> int {
    let found = "";
    'outer: for i in 0..4 {
        for j in 0..4 {
            if (i == 1 and j == 2) {
                found = string(i) + ":" + string(j);
                break 'outer;
            }
        }
    }
    println("found=" + found);

    let pairs = [];
    outer: for let i = 0; i < 3; i += 1 {
        for let j = 0; j < 3; j += 1 {
            if (j == 1) {
                continue outer;
            }
            pairs.push(string(i) + "-" + string(j));
        }
    }
    println("pairs=" + pairs.join(","));

    let hit = 0;
    'top: for a in 0..3 {
        'mid: for b in 0..3 {
            let c = 0;
            while (c < 3) {
                c += 1;
                if (a == 1 and b == 1 and c == 2) {
                    hit = 100 * a + 10 * b + c;
                    break 'top;
                }
                if (b == 0 and c == 1) {
                    continue 'mid;
                }
            }
        }
    }
    println("hit=" + string(hit));

    let def_log = [];
    'dloop: for k in 0..3 {
        defer def_log.push("d" + string(k));
        for m in 0..2 {
            if (k == 1 and m == 1) {
                break 'dloop;
            }
        }
    }
    println("def=" + def_log.join(","));
    return 0;
}
"#;
    let expected = concat!(
        "found=1:2\n",
        "pairs=0-0,1-0,2-0\n",
        "hit=112\n",
        "def=d0,d1\n",
    );
    assert_4way_eq("labeled_loops", src, expected, 0);

    // Semantic errors: unknown, duplicate, cross-fn labels.
    let dir = temp_dir("label_errs");
    for (name, body, needle) in [
        (
            "unknown",
            "fn main() -> int { while true { break 'nope; } return 0; }",
            "unknown loop label",
        ),
        (
            "dup",
            "fn main() -> int { 'a: while false { 'a: while false {} } return 0; }",
            "duplicate loop label",
        ),
        (
            "cross_fn",
            "fn main() -> int { 'a: for i in 0..2 { let f = fn() { break 'a; }; f(); } return 0; }",
            "break",
        ),
    ] {
        let p = write_src(&dir, &format!("{name}.matrix"), body);
        let (c, _, e) = run_cmd(&["check", p.to_str().unwrap()]);
        assert_ne!(c, 0, "[{name}] expected error");
        assert!(
            e.to_lowercase().contains(needle),
            "[{name}] expected '{needle}' in stderr: {e}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p7_try_expressions() {
    let src = r#"
fn risky(x: int) -> int {
    if (x < 0) {
        throw "neg:" + string(x);
    }
    return x * 10;
}

fn main() -> int {
    let a = try risky(3) catch -1;
    let b = try risky(-2) catch -1;
    let c = try risky(-5) catch (e) "err=" + string(e);
    let d = try (try risky(-1) catch risky(-2)) catch 999;
    let e = try risky(-3) catch (40 + 2);
    try risky(-9) catch 0;
    let stmt_res = "";
    try {
        throw "stmt_ok";
    } catch (ex) {
        stmt_res = string(ex);
    }
    println("a=" + string(a) + " b=" + string(b));
    println("c=" + c);
    println("d=" + string(d) + " e=" + string(e));
    println("stmt=" + stmt_res);
    return 0;
}
"#;
    let expected = concat!(
        "a=30 b=-1\n",
        "c=err=neg:-5\n",
        "d=999 e=42\n",
        "stmt=stmt_ok\n",
    );
    assert_4way_eq("try_expr", src, expected, 0);
}

#[test]
fn p7_symbolic_operators_and_short_circuit_rejections() {
    let src = r#"
class Num {
    public let v: int;
    public fn new(v: int) {
        self.v = v;
    }
    public fn +(o) { return new Num(self.v + o.v); }
    public fn -(self, o) { return new Num(self.v - o.v); }
    public fn -() { return new Num(-self.v); }
    public fn *(o) { return new Num(self.v * o.v); }
    public fn /(o) { return new Num(self.v / o.v); }
    public fn %(o) { return new Num(self.v % o.v); }
    public fn ==(o) { return self.v == o.v; }
    public fn !=(o) { return self.v != o.v; }
    public fn <(o) { return self.v < o.v; }
    public fn <=(o) { return self.v <= o.v; }
    public fn >(o) { return self.v > o.v; }
    public fn >=(o) { return self.v >= o.v; }
}

class BoxArr {
    public let xs: list;
    public fn new(xs: list) { self.xs = xs; }
    public fn [](i) { return self.xs[i]; }
    public fn []=(i, val) { self.xs[i] = val; }
}

class BaseDunder {
    public let v: int;
    public fn new(v: int) { self.v = v; }
    public fn __add__(self, o) { return new BaseDunder(self.v + o.v + 1); }
}

class SubSym extends BaseDunder {
    public fn new(v: int) { super(v); }
    public fn *(o) { return new SubSym(self.v * o.v); }
}

fn main() -> int {
    let a = new Num(10);
    let b = new Num(3);
    println("add=" + string((a + b).v));
    println("sub=" + string((a - b).v));
    println("neg=" + string((-a).v));
    println("mul=" + string((a * b).v));
    println("div=" + string((a / b).v));
    println("mod=" + string((a % b).v));
    println("eq=" + string(a == new Num(10)) + "," + string(a == b));
    println("ne=" + string(a != b) + "," + string(a != new Num(10)));
    println("lt=" + string(b < a) + "," + string(a < b));
    println("le=" + string(a <= new Num(10)) + "," + string(a <= b));
    println("gt=" + string(a > b) + "," + string(b > a));
    println("ge=" + string(a >= new Num(10)) + "," + string(b >= a));

    let ba = new BoxArr([10, 20, 30]);
    ba[1] = 99;
    println("idx=" + string(ba[0]) + "," + string(ba[1]) + "," + string(ba[2]));

    let s1 = new SubSym(4);
    let s2 = new SubSym(5);
    println("interop=" + string((s1 + s2).v) + "," + string((s1 * s2).v));
    return 0;
}
"#;
    let expected = concat!(
        "add=13\n",
        "sub=7\n",
        "neg=-10\n",
        "mul=30\n",
        "div=3\n",
        "mod=1\n",
        "eq=true,false\n",
        "ne=true,false\n",
        "lt=true,false\n",
        "le=true,false\n",
        "gt=true,false\n",
        "ge=true,false\n",
        "idx=10,99,30\n",
        "interop=10,20\n",
    );
    assert_4way_eq("symbolic_ops", src, expected, 0);

    // Short-circuit operators must be rejected.
    let dir = temp_dir("bad_ops");
    for (name, op) in [
        ("and", "and"),
        ("or", "or"),
        ("ampamp", "&&"),
        ("pipepipe", "||"),
        ("coalesce", "??"),
        ("optdot", "?."),
    ] {
        let p = write_src(
            &dir,
            &format!("bad_{name}.matrix"),
            &format!("class X {{ public fn {op}(o) {{ return o; }} }}\nfn main() -> int {{ return 0; }}\n"),
        );
        let (c, _, e) = run_cmd(&["check", p.to_str().unwrap()]);
        assert_ne!(c, 0, "[{name}] expected short-circuit rejection");
        assert!(
            e.to_lowercase().contains("short-circuit"),
            "[{name}] stderr={e}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p7_type_aliases_and_derive() {
    let dir = temp_dir("aliases_derive");
    write_src(
        &dir,
        "types_mod.matrix",
        "public type Score = int;\npublic type Pair<T> = list<T>;\n",
    );
    let src = r#"
import "types_mod";

type OptStr = string?;
type NumOrStr = int | string;

@derive(Eq, Display, Json)
class BasePoint {
    public let x: int;
    public fn new(x: int) { self.x = x; }
}

@derive(Eq, Display, Json)
class Point3 extends BasePoint {
    public let y: int;
    public fn new(x: int, y: int) {
        super(x);
        self.y = y;
    }
}

@derive(Eq, Display, Json)
class Empty {}

@derive(Eq, Display, Json)
class CustomDisp {
    public let v: int;
    public fn new(v: int) { self.v = v; }
    public fn __str__(self) -> string { return "custom:" + string(self.v); }
}

@derive(Eq, Display, Json)
enum Msg {
    Ping,
    Data(code, text),
}

fn main() -> int {
    let s: Score = 42;
    let p: Pair<int> = [1, 2];
    let o: OptStr = null;
    let ns: NumOrStr = "hi";
    let type = 7;
    println("alias=" + string(s) + "," + string(p.len()) + "," + string(o) + "," + ns + "," + string(type));

    let a = new Point3(1, 2);
    let b = new Point3(1, 2);
    let c = new Point3(1, 9);
    println("eq=" + string(a == b) + "," + string(a != c) + "," + string(a == c));
    println("disp=" + string(a) + "," + a.to_string());
    println("json=" + a.to_json());

    let e1 = new Empty();
    let e2 = new Empty();
    println("empty=" + string(e1 == e2) + "," + string(e1));

    let cd = new CustomDisp(5);
    println("override=" + string(cd));

    let m1 = Ping();
    let m2 = Ping();
    let m3 = Data(200, "ok");
    let m4 = Data(200, "ok");
    let m5 = Data(404, "no");
    println("eeq=" + string(m1 == m2) + "," + string(m3 == m4) + "," + string(m3 != m5) + "," + string(m1 == m3));
    println("edisp=" + string(m1) + "," + m3.to_string());
    println("ejson=" + m1.to_json() + "|" + m3.to_json());
    return 0;
}
"#;
    let main_p = write_src(&dir, "main.matrix", src);
    let fstr = main_p.to_str().unwrap();
    let expected = concat!(
        "alias=42,2,null,hi,7\n",
        "eq=true,true,false\n",
        "disp=Point3(x=1, y=2),Point3(x=1, y=2)\n",
        "json={\"x\":1,\"y\":2}\n",
        "empty=true,Empty()\n",
        "override=custom:5\n",
        "eeq=true,true,true,false\n",
        "edisp=Ping,Data(200, ok)\n",
        "ejson={\"tag\":\"Ping\"}|{\"tag\":\"Data\",\"code\":200,\"text\":\"ok\"}\n",
    );
    for eng in ["tree", "vm"] {
        let (c, o, e) = run_cmd(&["run", "--engine", eng, fstr]);
        assert_eq!(c, 0, "[{eng}] rc={c} stderr={e}");
        assert_eq!(o, expected, "[{eng}] stdout mismatch");
    }
    let bc = dir.join("main.matrixc");
    let (cc, co, ce) = run_cmd(&["compile", fstr, "-o", bc.to_str().unwrap()]);
    assert_eq!(cc, 0, "compile failed: {co}{ce}");
    let (ec, eo, ee) = run_cmd(&["exec", bc.to_str().unwrap()]);
    assert_eq!(ec, 0, "exec rc={ec} stderr={ee}");
    assert_eq!(eo, expected, "exec stdout mismatch");
    #[cfg(feature = "native")]
    {
        let exe = if cfg!(windows) {
            dir.join("main.exe")
        } else {
            dir.join("main")
        };
        let (bc2, bo2, be2) = run_cmd(&["build", fstr, "-o", exe.to_str().unwrap()]);
        assert_eq!(bc2, 0, "build failed: {bo2}{be2}");
        let nout = Command::new(&exe).output().expect("run native");
        assert!(
            nout.status.success(),
            "native stderr={}",
            String::from_utf8_lossy(&nout.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&nout.stdout).replace("\r\n", "\n"),
            expected,
            "native stdout mismatch"
        );
    }

    // Cyclic type alias rejected.
    let cyc = write_src(
        &dir,
        "cyc.matrix",
        "type A = B;\ntype B = A;\nfn main() -> int { return 0; }\n",
    );
    let (rc1, _, e1) = run_cmd(&["check", cyc.to_str().unwrap()]);
    assert_ne!(rc1, 0, "expected cyclic alias error");
    assert!(e1.to_lowercase().contains("cyclic"), "stderr={e1}");

    // Unknown derive trait rejected.
    let unk = write_src(
        &dir,
        "unk.matrix",
        "@derive(Bogus)\nclass X {}\nfn main() -> int { return 0; }\n",
    );
    let (rc2, _, e2) = run_cmd(&["check", unk.to_str().unwrap()]);
    assert_ne!(rc2, 0, "expected unknown derive trait error");
    assert!(e2.to_lowercase().contains("bogus"), "stderr={e2}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p7_fmt_roundtrip_idempotent() {
    let dir = temp_dir("fmt");
    let src = r#"type Pair<T> = list<T>;

@derive(Eq, Display, Json)
class Vec2 {
    public let x: int;
    public let y: int;
    public fn new(x: int, y: int) {
        self.x = x;
        self.y = y;
    }
    public fn +(o) {
        return new Vec2(self.x + o.x, self.y + o.y);
    }
    public fn -() {
        return new Vec2(-self.x, -self.y);
    }
}

fn main() -> int {
    'outer: for i in 0..3 {
        for j in 0..3 {
            if (j == 2) {
                break 'outer;
            }
        }
    }
    let v = try new Vec2(1, 2) + new Vec2(3, 4) catch new Vec2(0, 0);
    println(string(v));
    return 0;
}
"#;
    let f = write_src(&dir, "fmt.matrix", src);
    let fstr = f.to_str().unwrap();
    let (c1, _, e1) = run_cmd(&["fmt", fstr]);
    assert_eq!(c1, 0, "fmt failed: {e1}");
    let (c2, _, e2) = run_cmd(&["fmt", "--check", fstr]);
    assert_eq!(c2, 0, "fmt --check not idempotent: {e2}");
    let _ = std::fs::remove_dir_all(&dir);
}
