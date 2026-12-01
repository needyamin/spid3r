//! `spid3r fmt` tests: formatting must preserve the token stream exactly and
//! must be idempotent, for every shipped example/benchmark and for hand-written
//! edge cases.

use std::path::PathBuf;
use std::sync::Arc;

use spid3r_lang::fmt::format_source;
use spid3r_lang::lexer::Lexer;

fn tokens_of(src: &str) -> Vec<spid3r_lang::lexer::token::TokenKind> {
    let file: Arc<str> = Arc::from("<fmt-test>");
    Lexer::new(src, file)
        .tokenize()
        .expect("lex")
        .iter()
        .map(|t| t.kind.clone())
        .collect()
}

fn check_roundtrip(name: &str, src: &str) {
    let file: Arc<str> = Arc::from("<fmt-test>");
    let formatted =
        format_source(src, &file).unwrap_or_else(|e| panic!("{}: fmt failed: {}", name, e.message));
    assert_eq!(
        tokens_of(src),
        tokens_of(&formatted),
        "{}: fmt changed the token stream\n--- formatted ---\n{}",
        name,
        formatted
    );
    let twice = format_source(&formatted, &file)
        .unwrap_or_else(|e| panic!("{}: second fmt failed: {}", name, e.message));
    assert_eq!(
        formatted, twice,
        "{}: fmt is not idempotent\n--- once ---\n{}\n--- twice ---\n{}",
        name, formatted, twice
    );
}

#[test]
fn formats_every_example_and_benchmark() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut files: Vec<PathBuf> = Vec::new();
    let bench_dir = if root.join("benchmarks/spid3r").is_dir() {
        "benchmarks/spid3r"
    } else {
        "benchmarks"
    };
    for dir in ["examples", bench_dir] {
        let d = root.join(dir);
        if !d.is_dir() {
            continue;
        }
        for e in std::fs::read_dir(&d).expect("read dir") {
            let p = e.expect("entry").path();
            if p.extension().map(|x| x == "matrix").unwrap_or(false) {
                files.push(p);
            }
        }
    }
    assert!(
        files.len() >= 20,
        "expected the shipped corpus, got {}",
        files.len()
    );
    for p in files {
        let src = std::fs::read_to_string(&p).expect("read");
        check_roundtrip(&p.to_string_lossy(), &src);
    }
}

#[test]
fn formats_a_messy_program_canonically() {
    let src = "fn main() {\nlet xs=list(1,2,3);\nif xs.len()>0 { println( xs ); }\n\
               let f=fn(x){return -x+1;};\ntry { throw \"e\"; } catch (e) { println(e); }\n\
               // kept comment\nreturn 0;\n}\n";
    let file: Arc<str> = Arc::from("<fmt-test>");
    let out = format_source(src, &file).expect("fmt");
    let expected = "\
fn main() {
    let xs = list(1, 2, 3);
    if xs.len() > 0 {
        println(xs);
    }
    let f = fn(x) {
        return -x + 1;
    };
    try {
        throw \"e\";
    } catch (e) {
        println(e);
    }
    // kept comment
    return 0;
}
";
    assert_eq!(out, expected);
}

#[test]
fn cli_fmt_check_exits_nonzero_on_unformatted_input() {
    use std::process::Command;
    let dir = std::env::temp_dir().join(format!("spid3r_fmt_check_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let messy = dir.join("messy.matrix");
    std::fs::write(&messy, "fn main() {\nlet x=1;\nprintln(x);\nreturn 0;\n}\n").expect("write");
    // --check reports and exits non-zero without touching the file.
    let out = Command::new(env!("CARGO_BIN_EXE_spid3r"))
        .args(["fmt", "--check", messy.to_str().unwrap()])
        .output()
        .expect("run fmt --check");
    assert!(
        !out.status.success(),
        "--check should fail on unformatted input"
    );
    assert_eq!(
        std::fs::read_to_string(&messy).unwrap(),
        "fn main() {\nlet x=1;\nprintln(x);\nreturn 0;\n}\n"
    );
    // Plain fmt rewrites; a second --check then passes.
    let out = Command::new(env!("CARGO_BIN_EXE_spid3r"))
        .args(["fmt", messy.to_str().unwrap()])
        .output()
        .expect("run fmt");
    assert!(out.status.success(), "fmt should succeed");
    let out = Command::new(env!("CARGO_BIN_EXE_spid3r"))
        .args(["fmt", "--check", messy.to_str().unwrap()])
        .output()
        .expect("run fmt --check");
    assert!(out.status.success(), "--check should pass after fmt");
    let formatted = std::fs::read_to_string(&messy).unwrap();
    assert!(
        formatted.contains("    let x = 1;"),
        "canonical form: {}",
        formatted
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn keywords_operators_and_for_headers_are_canonical() {
    let src = "fn main(){for let k=0;k<3;k=k+1{println(k*2);}}\n";
    let file: Arc<str> = Arc::from("<fmt-test>");
    let out = format_source(src, &file).expect("fmt");
    assert!(
        out.contains("for let k = 0; k < 3; k = k + 1 {"),
        "for header should be spaced: {}",
        out
    );
    assert!(
        out.contains("println(k * 2);"),
        "binary * should be spaced: {}",
        out
    );
    check_roundtrip("for-header", src);
}

#[test]
fn strings_and_float_literals_are_untouched() {
    let src = "fn main() {\n    let a = \"x\\n\\t\\\"y\\\"\";\n    let b = 7.0;\n    let c = 0.5;\n    println(a + string(b + c));\n    return 0;\n}\n";
    let file: Arc<str> = Arc::from("<fmt-test>");
    let out = format_source(src, &file).expect("fmt");
    assert!(
        out.contains("7.0"),
        "float literal must keep its form: {}",
        out
    );
    assert!(
        out.contains("0.5"),
        "float literal must keep its form: {}",
        out
    );
    assert!(
        out.contains("\\n\\t"),
        "string escapes must be preserved: {}",
        out
    );
    check_roundtrip("literals", src);
}

#[test]
fn scientific_notation_literals_survive_formatting() {
    // The formatter re-lexes to prove the round trip is byte-identical, so a
    // scientific-notation literal must lex to the same float before and after.
    let src = "fn main() {\n    let a = 1.5e3;\n    let b = 1e-5;\n    let c = 2E+4;\n    println(a + b + c);\n    return 0;\n}\n";
    let file: Arc<str> = Arc::from("<fmt-test>");
    let out = format_source(src, &file).expect("fmt");
    for lit in ["1.5e3", "1e-5", "2E+4"] {
        assert!(
            out.contains(lit),
            "exponent form must be preserved: {}",
            out
        );
    }
    check_roundtrip("scientific-notation", src);
}

#[test]
fn long_argument_lists_are_wrapped_one_per_line() {
    let src = "fn main() {\n    let config = map(\"name\", \"spid3r\", \"version\", \"0.1.0\", \"author\", \"someone\", \"license\", \"MIT\", \"extra\", 1);\n    return 0;\n}\n";
    let file: Arc<str> = Arc::from("<fmt-test>");
    let out = format_source(src, &file).expect("fmt");
    assert!(
        out.contains("map(\n        \"name\",\n        \"spid3r\","),
        "expected one argument per line:/n{}",
        out
    );
    assert!(
        out.contains("\n    );"),
        "closing paren on its own line:/n{}",
        out
    );
    check_roundtrip("wrapped-call", src);
}

#[test]
fn nested_long_calls_wrap_independently() {
    let src = "fn main() {\n    println(concat_all(\"aaaaaaaaaa\", \"bbbbbbbbbb\", \"cccccccccc\", \"dddddddddd\", \"eeeeeeeeee\", \"ffffffffff\"));\n    return 0;\n}\n";
    let file: Arc<str> = Arc::from("<fmt-test>");
    let out = format_source(src, &file).expect("fmt");
    // Inner call broken one-per-line, indented under `println(`.
    assert!(
        out.contains("            \"aaaaaaaaaa\",\n            \"bbbbbbbbbb\","),
        "inner call should be wrapped and indented:/n{}",
        out
    );
    check_roundtrip("nested-wrap", src);
}

#[test]
fn short_calls_stay_flat_even_on_long_lines() {
    // The line is over the width limit, but no group is substantial enough to
    // break, so the formatter leaves it alone rather than exploding one small
    // call across three lines.
    let src = "fn main() {\n    let result = compute(1111111, 2222222, 3333333) + compute(4444444, 5555555, 6666666) + compute(7, 8, 9);\n    return 0;\n}\n";
    let file: Arc<str> = Arc::from("<fmt-test>");
    let out = format_source(src, &file).expect("fmt");
    assert!(
        out.contains("compute(7, 8, 9);"),
        "short call must stay flat:/n{}",
        out
    );
    check_roundtrip("flat-long-line", src);
}

#[test]
fn closure_arguments_keep_the_call_compact() {
    // A block inside the arguments owns the indentation: the call stays on one
    // line up to the `{`, and closes on the body's `}` line (`}));`).
    let src = "fn main() {\n    println(xs.map(fn(x) {\n        return x * x;\n    }));\n    return 0;\n}\n";
    let file: Arc<str> = Arc::from("<fmt-test>");
    let out = format_source(src, &file).expect("fmt");
    assert!(
        out.contains("println(xs.map(fn(x) {"),
        "call should stay compact:/n{}",
        out
    );
    assert!(
        out.contains("    }));"),
        "closing should join the brace:/n{}",
        out
    );
    check_roundtrip("closure-arg", src);
}

#[test]
fn cli_fmt_check_accepts_crlf_line_endings() {
    use std::process::Command;
    let dir = std::env::temp_dir().join(format!("spid3r_fmt_crlf_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let crlf_file = dir.join("canonical_crlf.matrix");
    // Exact canonical formatting, but with Windows CRLF (\r\n) line endings as produced
    // by `git checkout` with `core.autocrlf=true` on Windows CI runners.
    let canonical_crlf = "// header comment\r\nfn main() {\r\n    let x = 1;\r\n    println(x);\r\n    return 0;\r\n}\r\n";
    std::fs::write(&crlf_file, canonical_crlf).expect("write");
    let out = Command::new(env!("CARGO_BIN_EXE_spid3r"))
        .args(["fmt", "--check", crlf_file.to_str().unwrap()])
        .output()
        .expect("run fmt --check on CRLF file");
    assert!(
        out.status.success(),
        "--check should succeed on canonically formatted CRLF files, stdout: {}, stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn namespaced_import_formatting_roundtrip() {
    let src = "import \"math/stats\" as stats;\nimport \"util\" as u;\nimport \"flat\";\n\nfn main() {\n    return stats.mean(u.data());\n}\n";
    check_roundtrip("namespaced-import", src);
}

/// Spacing around a leading sign and around an opening bracket is
/// position-dependent, and getting it wrong is silent: the token stream is
/// unchanged, so only the rendered text is wrong. Both cases below were
/// produced by the formatter before this test existed:
///
/// * `let a = -1;` came out as `let a =-1;` and `bump(c, -1)` as
///   `bump(c,-1)` — the sign rule treated every non-value as "tight", when
///   only an opening bracket should be.
/// * `let xs = [1, -2];` came out as `let xs =[1, -2];` and `for x in [1]`
///   as `for x in[1]` — the bracket rule was unconditionally tight, when a
///   bracket only hugs a value, a call or another bracket.
///
/// `catch (e)` / `fn(x)` / `f([1])` are pinned too, because the fix must not
/// turn every `(` into a spaced one.
#[test]
fn sign_and_bracket_spacing_is_position_dependent() {
    let src = "fn main() {\n\
        let a = -1;\n\
        let b = 2 + -3;\n\
        bump(a, -4);\n\
        f(-5);\n\
        let c = [1, -2];\n\
        let d = f([1]);\n\
        for x in [1, 2] { println(x); }\n\
        try { throw \"e\"; } catch (e) { println(e); }\n\
        let g = fn(x) { return x; };\n\
        return 0;\n\
    }\n";
    let file: Arc<str> = Arc::from("<fmt-test>");
    let out = format_source(src, &file).expect("fmt");
    for expected in [
        "let a = -1;",
        "let b = 2 + -3;",
        "bump(a, -4);",
        "f(-5);",
        "let c = [1, -2];",
        "let d = f([1]);",
        "for x in [1, 2] {",
        "} catch (e) {",
        "let g = fn(x) {",
    ] {
        assert!(
            out.contains(expected),
            "missing {:?} in:/n{}",
            expected,
            out
        );
    }
    for wrong in ["=-1", ",-4", "=[", "in[", "catch(", "fn ("] {
        assert!(!out.contains(wrong), "found {:?} in:/n{}", wrong, out);
    }
    check_roundtrip("sign-bracket-spacing", src);
}

/// A closure argument followed by more arguments must keep the comma on the
/// closing brace's line (`}, 2, 3)`), not orphan it at the start of the next.
#[test]
fn a_comma_after_a_closure_argument_stays_on_the_brace_line() {
    let src = "fn f(a, g, b) {\n    return 0;\n}\nfn main() {\n    let x = f(1, fn(y) {\n        return y;\n    }, 2, 3);\n    return 0;\n}\n";
    let file: Arc<str> = Arc::from("<fmt-test>");
    let out = format_source(src, &file).expect("fmt");
    assert!(
        out.contains("    }, 2, 3);"),
        "comma orphaned from the closing brace:/n{}",
        out
    );
    assert!(!out.contains("\n    , 2, 3);"), "orphaned comma:/n{}", out);
    check_roundtrip("closure-arg-comma", src);
}

#[test]
fn gh8a_bom_files_format_and_check_cleanly() {
    use std::process::Command;
    let dir = std::env::temp_dir().join(format!("spid3r_fmt_bom_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let bom_ok = dir.join("bom_ok.matrix");
    std::fs::write(&bom_ok, "\u{feff}fn main() {\n    return 0;\n}\n").expect("write");

    let chk = Command::new(env!("CARGO_BIN_EXE_spid3r"))
        .args(["fmt", "--check", bom_ok.to_str().unwrap()])
        .output()
        .expect("fmt --check");
    assert!(
        chk.status.success(),
        "canonically formatted BOM file must pass fmt --check: {}",
        String::from_utf8_lossy(&chk.stdout)
    );

    let bom_messy = dir.join("bom_messy.matrix");
    std::fs::write(&bom_messy, "\u{feff}fn main(){return 0;}\n").expect("write");
    let fmt_out = Command::new(env!("CARGO_BIN_EXE_spid3r"))
        .args(["fmt", bom_messy.to_str().unwrap()])
        .output()
        .expect("fmt");
    assert!(fmt_out.status.success());
    let chk2 = Command::new(env!("CARGO_BIN_EXE_spid3r"))
        .args(["fmt", "--check", bom_messy.to_str().unwrap()])
        .output()
        .expect("fmt --check 2");
    assert!(chk2.status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gh8b_multiline_map_literals_and_comments_converge_in_one_pass() {
    let cases = [
        (
            "map-in-call",
            "fn main() {\n    items.push(\n        {\n        \"a\": 1,\n        \"b\": 2,\n    }\n    );\n    return 0;\n}\n",
        ),
        (
            "map-in-list",
            "fn main() {\n    let xs = [\n        {\n            \"id\": \"x\",\n            \"ok\": true,\n        },\n        {\n            \"id\": \"y\",\n            \"ok\": false,\n        }\n    ];\n    return 0;\n}\n",
        ),
        (
            "transparent-trailing-comment",
            "fn main() {\n    f(1, fn(x) { // body\n        return x;\n    },\n    {\n        \"k\": 1,\n    });\n    return 0;\n}\n",
        ),
    ];
    for (name, src) in cases {
        check_roundtrip(name, src);
    }
}

#[test]
fn lb51_multiline_raw_string_keeps_semicolon_attached_and_formats_tilde() {
    let src = "fn main() {\n    let drawer_resize_js = r#\"\n(function(){ return 1; })();\n\"#;\n    let mask = (~0x0f) & 0xff;\n    println(drawer_resize_js);\n    println(mask);\n    return 0;\n}\n";
    let file: Arc<str> = Arc::from("<lb51>");
    let out = format_source(src, &file).expect("fmt lb51");
    assert!(
        out.contains("\"#;\n"),
        "LB-51: trailing `;` must stay attached to closing `\"#`:\n{out}"
    );
    assert!(
        !out.contains("\n;\n"),
        "LB-51: formatter must not emit a standalone bare `;`:\n{out}"
    );
    assert!(
        out.contains("(~0x0f) & 0xff"),
        "LB-31: unary `~` must stay tight to its operand:\n{out}"
    );
    assert_eq!(
        out, src,
        "LB-51 canonical source should already be formatted"
    );
    check_roundtrip("lb51-raw-string", src);
}

/// Phase 8 (`LB-52`): `spid3r fmt` supports repeatable `--exclude <glob>` and
/// honours `.gitignore` when scanning directories.
#[test]
fn phase8_lb52_fmt_exclude_and_gitignore() {
    use std::process::Command;
    let dir = std::env::temp_dir().join(format!("spid3r_fmt_lb52_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");

    std::fs::write(dir.join(".gitignore"), "ignored*.matrix\n").expect("write gitignore");
    std::fs::write(dir.join("clean.matrix"), "fn main() {\n    return 0;\n}\n")
        .expect("write clean");
    std::fs::write(dir.join("_dbg_scratch.matrix"), "fn main(){return 1;}\n").expect("write dbg");
    std::fs::write(dir.join("ignored_tmp.matrix"), "fn main(){return 2;}\n")
        .expect("write ignored");

    // With `--exclude "_dbg*"`, both `_dbg_scratch.matrix` (--exclude) and
    // `ignored_tmp.matrix` (.gitignore) are skipped -> `--check` exits 0!
    let ok = Command::new(env!("CARGO_BIN_EXE_spid3r"))
        .args([
            "fmt",
            "--check",
            "--exclude",
            "_dbg*",
            dir.to_str().unwrap(),
        ])
        .output()
        .expect("fmt --check --exclude");
    assert!(
        ok.status.success(),
        "LB-52: --exclude + .gitignore should pass:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );
    let ok_stdout = String::from_utf8_lossy(&ok.stdout);
    assert!(ok_stdout.contains("clean.matrix"), "stdout={ok_stdout}");
    assert!(
        !ok_stdout.contains("_dbg_scratch.matrix") && !ok_stdout.contains("ignored_tmp.matrix"),
        "excluded/ignored files must not be checked: {ok_stdout}"
    );

    // Without `--exclude`, `_dbg_scratch.matrix` fails `--check`, while
    // `ignored_tmp.matrix` is still ignored by `.gitignore`.
    let fail = Command::new(env!("CARGO_BIN_EXE_spid3r"))
        .args(["fmt", "--check", dir.to_str().unwrap()])
        .output()
        .expect("fmt --check");
    assert!(
        !fail.status.success(),
        "LB-52: unexcluded messy file must fail --check"
    );
    let fail_stdout = String::from_utf8_lossy(&fail.stdout);
    assert!(
        fail_stdout.contains("would reformat") && fail_stdout.contains("_dbg_scratch.matrix"),
        "stdout={fail_stdout}"
    );
    assert!(
        !fail_stdout.contains("ignored_tmp.matrix"),
        ".gitignore must still exclude ignored_tmp.matrix: {fail_stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
