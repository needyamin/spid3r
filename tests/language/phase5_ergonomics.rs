use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spid3r"))
}

fn temp_dir(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("spid3r_p5_{}_{}_{}", tag, std::process::id(), n));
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
fn p5_mainless_scripts_and_explicit_main() {
    // Pure top-level script without fn main() exits 0.
    let src_mainless = r#"
fn double(x) {
    return x * 2;
}
let n = 21;
println("ans=" + string(double(n)));
"#;
    assert_4way_eq("mainless_basic", src_mainless, "ans=42\n", 0);

    // Script WITH fn main() still runs top-level statements then main() and preserves return code.
    let src_with_main = r#"
println("top");
fn main() -> int {
    println("in_main");
    return 7;
}
"#;
    assert_4way_eq("with_main_rc", src_with_main, "top\nin_main\n", 7);

    // Imported library module executes top-level once and does not run its fn main().
    let dir = temp_dir("mainless_import");
    write_src(
        &dir,
        "helper.matrix",
        "public fn greet(x) { return \"hi \" + x; }\nfn main() { println(\"BAD_MAIN\"); }\n",
    );
    let main_file = write_src(
        &dir,
        "entry.matrix",
        "import \"helper\" as h;\nprintln(h.greet(\"spid3r\"));\n",
    );
    let fstr = main_file.to_str().unwrap();
    for eng in ["tree", "vm"] {
        let (c, o, e) = run_cmd(&["run", "--engine", eng, fstr]);
        assert_eq!(c, 0, "[{eng}] stderr={e}");
        assert_eq!(o, "hi spid3r\n");
    }
    let _ = std::fs::remove_dir_all(&dir);

    // `let main = 1;` still errors cleanly.
    let dir2 = temp_dir("main_not_fn");
    let bad = write_src(&dir2, "bad.matrix", "let main = 1;\n");
    for eng in ["tree", "vm"] {
        let (c, _, e) = run_cmd(&["run", "--engine", eng, bad.to_str().unwrap()]);
        assert_ne!(c, 0, "[{eng}] expected failure when main is not a fn");
        assert!(
            e.contains("main must be a function"),
            "[{eng}] unexpected stderr: {e}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir2);
}

#[test]
fn p5_mainless_uncaught_throw_exits_nonzero() {
    let dir = temp_dir("mainless_throw");
    let f = write_src(&dir, "boom.matrix", "throw \"kaboom\";\n");
    let fstr = f.to_str().unwrap();
    for eng in ["tree", "vm"] {
        let (c, _, e) = run_cmd(&["run", "--engine", eng, fstr]);
        assert_ne!(c, 0, "[{eng}] expected nonzero exit on throw");
        assert!(e.contains("kaboom"), "[{eng}] stderr={e}");
    }
    #[cfg(feature = "native")]
    {
        let exe = if cfg!(windows) {
            dir.join("boom.exe")
        } else {
            dir.join("boom")
        };
        let (bc, _, be) = run_cmd(&["build", fstr, "-o", exe.to_str().unwrap()]);
        assert_eq!(bc, 0, "build failed: {be}");
        let nout = Command::new(&exe).output().expect("run boom");
        assert!(!nout.status.success(), "native must exit nonzero on throw");
        let ne = String::from_utf8_lossy(&nout.stderr);
        assert!(ne.contains("kaboom"), "native stderr={ne}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p5_multiline_and_raw_dedented_strings() {
    let src = "fn main() -> int {\n".to_string()
        + "    let empty = \"\";\n"
        + "    let msg = \"\"\"\n"
        + "        line1\n"
        + "          line2\n"
        + "\n"
        + "        line4\n"
        + "    \"\"\";\n"
        + "    let name = \"Spid3r\";\n"
        + "    let interp = \"\"\"\n"
        + "        hello {name}\n"
        + "          sum={1 + 2}\n"
        + "    \"\"\";\n"
        + "    let raw = r\"\"\"\n"
        + "        path=C:\\tmp\\{name}\n"
        + "          tab\\tkept\n"
        + "    \"\"\";\n"
        + "    let q = \"\"\"say \"hi\"\"\"\";\n"
        + "    let single = \"\"\"inline\"\"\";\n"
        + "    println(\"EMPTY:\" + empty);\n"
        + "    println(\"MSG:\");\n"
        + "    println(msg);\n"
        + "    println(\"INTERP:\");\n"
        + "    println(interp);\n"
        + "    println(\"RAW:\");\n"
        + "    println(raw);\n"
        + "    println(\"Q:\" + q);\n"
        + "    println(\"S:\" + single);\n"
        + "    return 0;\n"
        + "}\n";
    let expected = concat!(
        "EMPTY:\n",
        "MSG:\n",
        "line1\n",
        "  line2\n",
        "\n",
        "line4\n",
        "INTERP:\n",
        "hello Spid3r\n",
        "  sum=3\n",
        "RAW:\n",
        "path=C:\\tmp\\{name}\n",
        "  tab\\tkept\n",
        "Q:say \"hi\"\n",
        "S:inline\n",
    );
    assert_4way_eq("multiline_dedent", &src, expected, 0);

    // Windows CRLF normalization in """...""" and r"""..."""
    let crlf_src = "let a = \"\"\"\r\n    x\r\n      y\r\n\"\"\";\r\n".to_string()
        + "let b = r\"\"\"\r\n    p\\q\r\n      r\\s\r\n\"\"\";\r\n"
        + "println(string(a.len()) + \":\" + string(b.len()));\r\n";
    // "x\n  y" => 5, "p\\q\n  r\\s" => 9
    assert_4way_eq("multiline_crlf", &crlf_src, "5:9\n", 0);

    // spid3r fmt idempotency on """...""" and r"""..."""
    let dir = temp_dir("multiline_fmt");
    let f = write_src(&dir, "fmt.matrix", &src);
    let fstr = f.to_str().unwrap();
    let (fc1, fo1, fe1) = run_cmd(&["fmt", fstr]);
    assert_eq!(fc1, 0, "fmt failed: {fo1}{fe1}");
    let after1 = std::fs::read_to_string(&f).unwrap();
    let (fc2, fo2, fe2) = run_cmd(&["fmt", "--check", fstr]);
    assert_eq!(fc2, 0, "fmt --check failed after fmt: {fo2}{fe2}");
    let (fc3, _, _) = run_cmd(&["fmt", fstr]);
    assert_eq!(fc3, 0);
    let after2 = std::fs::read_to_string(&f).unwrap();
    assert_eq!(after1, after2, "fmt must be idempotent");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p5_html_templates_xss_raw_control_and_nested() {
    let src = r#"
class Card {
    public let title: string;
    public fn new(title: string) {
        self.title = title;
    }
    public fn render(self, show_badge, items) {
        let html = "ok";
        let badge = html"<b>{html}</b>";
        return html"""
            <section data-k="v">
                <h1>{self.title}</h1>
                <style>body { color: red; }</style>
                {if show_badge}{!badge}{elif self.title == "alt"}<em>alt</em>{else}<span>none</span>{/if}
                <ul>{for it in items}<li>{it}</li>{/for}</ul>
            </section>
        """;
    }
}

let xss = "<script>alert(\"x'y&z\")</script>";
let safe = html"<p>{xss}</p>";
println(safe);

let raw = "<strong>trusted</strong>";
let num = 42;
println(html"<div>{!raw} | {xss} | {num} | {40 + 2} | {3.5} | {true}</div>");

let c = new Card("A&B <C>");
println(c.render(true, ["<1>", "2&3"]));
println(c.render(false, []));

let nested = html"""<div>{!html"<span>{xss}</span>"}</div>""";
println(nested);

let html = "identifier still works";
println(html);
"#;
    let expected = concat!(
        "<p>&lt;script&gt;alert(&quot;x&#39;y&amp;z&quot;)&lt;/script&gt;</p>\n",
        "<div><strong>trusted</strong> | &lt;script&gt;alert(&quot;x&#39;y&amp;z&quot;)&lt;/script&gt; | 42 | 42 | 3.5 | true</div>\n",
        "<section data-k=\"v\">\n",
        "    <h1>A&amp;B &lt;C&gt;</h1>\n",
        "    <style>body { color: red; }</style>\n",
        "    <b>ok</b>\n",
        "    <ul><li>&lt;1&gt;</li><li>2&amp;3</li></ul>\n",
        "</section>\n",
        "<section data-k=\"v\">\n",
        "    <h1>A&amp;B &lt;C&gt;</h1>\n",
        "    <style>body { color: red; }</style>\n",
        "    <span>none</span>\n",
        "    <ul></ul>\n",
        "</section>\n",
        "<div><span>&lt;script&gt;alert(&quot;x&#39;y&amp;z&quot;)&lt;/script&gt;</span></div>\n",
        "identifier still works\n",
    );
    assert_4way_eq("html_templates", src, expected, 0);

    // Malformed templates must fail cleanly at lex/parse time.
    let bad_cases = [
        (
            "stray_endif",
            "let s = html\"x{/if}\";\n",
            "unexpected {/if}",
        ),
        (
            "unclosed_if",
            "let s = html\"{if true}x\";\n",
            "unclosed {if}",
        ),
        (
            "unclosed_for",
            "let s = html\"{for x in [1]}{x}\";\n",
            "unclosed {for}",
        ),
        (
            "mismatch_nest",
            "let s = html\"{if true}{for x in [1]}{/if}{/for}\";\n",
            "unexpected {/if}",
        ),
        (
            "if_endfor_mismatch",
            "let s = html\"{if true}x{/for}\";\n",
            "unexpected {/for}",
        ),
        ("empty_raw", "let s = html\"{!}\";\n", "empty {!expr}"),
    ];
    for (tag, bad_src, needle) in bad_cases {
        let dir = temp_dir(tag);
        let f = write_src(&dir, "bad.matrix", bad_src);
        let (c, _, e) = run_cmd(&["check", f.to_str().unwrap()]);
        assert_ne!(c, 0, "[{tag}] expected check error");
        assert!(e.contains(needle), "[{tag}] expected '{needle}' in: {e}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
