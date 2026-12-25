use spid3r_lang::wasm::{
    spid3r_check_json, spid3r_clear_modules_json, spid3r_eval_json, spid3r_format_json,
    spid3r_register_module_json, spid3r_session_eval_json, spid3r_session_reset_json,
    spid3r_version_json,
};

#[test]
fn test_wasm_version() {
    let json = spid3r_version_json();
    assert!(json.contains("\"version\""));
    assert!(json.contains("\"language_version\""));
}

#[test]
fn test_wasm_check_valid() {
    let code = "let x = 42; println(x);";
    let res = spid3r_check_json(code);
    assert_eq!(res, "{\"ok\":true,\"diagnostics\":[],\"warnings\":[]}");
}

#[test]
fn test_wasm_check_syntax_error() {
    let code = "let x = ;";
    let res = spid3r_check_json(code);
    assert!(res.contains("\"ok\":false"));
    assert!(res.contains("\"phase\":\"Parser\""));
}

#[test]
fn test_wasm_eval_tree_and_vm() {
    let code = r#"
        let greeting = "Hello from WebAssembly!";
        println(greeting);
        let sum = 10 + 20;
        println(sum);
    "#;

    let res_tree = spid3r_eval_json(code, "tree");
    assert!(res_tree.contains("\"ok\":true"));
    assert!(res_tree.contains("Hello from WebAssembly!"));
    assert!(res_tree.contains("30"));

    let res_vm = spid3r_eval_json(code, "vm");
    assert!(res_vm.contains("\"ok\":true"));
    assert!(res_vm.contains("Hello from WebAssembly!"));
    assert!(res_vm.contains("30"));
}

#[test]
fn test_wasm_eval_runtime_error() {
    let code = "throw \"Browser explosion\";";
    let res = spid3r_eval_json(code, "tree");
    assert!(res.contains("\"ok\":false"));
    assert!(res.contains("Browser explosion"));
}

#[test]
fn test_wasm_format() {
    let unformatted = "let   a=1+2;\nprintln(  a  );";
    let res = spid3r_format_json(unformatted);
    assert!(res.contains("\"ok\":true"));
    assert!(res.contains("let a = 1 + 2"));
}

#[test]
fn test_wasm_eval_fn_main_in_string_or_comment() {
    // SPID3R-2026-011: A top-level script mentioning "fn main" inside a string
    // literal or comment must still synthesize an empty `fn main() {}` and run.
    let code = r#"
        // Example showing how fn main() works:
        println("You can define fn main() or write top-level code!");
    "#;
    for engine in ["tree", "vm"] {
        let res = spid3r_eval_json(code, engine);
        assert!(res.contains("\"ok\":true"), "[{}] got: {}", engine, res);
        assert!(
            res.contains("You can define fn main() or write top-level code!"),
            "[{}] got: {}",
            engine,
            res
        );
    }
}

#[test]
fn test_wasm_virtual_modules_and_persistent_session() {
    assert_eq!(spid3r_clear_modules_json(), "{\"ok\":true}");
    let reg = spid3r_register_module_json(
        "kit/greeter",
        "public fn hello(who) { return \"hi \" + who; }\n",
    );
    assert_eq!(reg, "{\"ok\":true}");

    let prog = "import \"kit/greeter\" as g;\nprintln(g.hello(\"wasm\"));\n";
    for engine in ["tree", "vm"] {
        let res = spid3r_eval_json(prog, engine);
        assert!(res.contains("\"ok\":true"), "[{engine}] {res}");
        assert!(res.contains("hi wasm"), "[{engine}] {res}");
    }

    for engine in ["tree", "vm"] {
        assert_eq!(spid3r_session_reset_json(), "{\"ok\":true}");
        let r1 = spid3r_session_eval_json(
            "let counter = 10;\nfn bump(n) { counter += n; return counter; }\n",
            engine,
        );
        assert!(r1.contains("\"ok\":true"), "[{engine}] r1: {r1}");
        let r2 = spid3r_session_eval_json(
            "import \"kit/greeter\" as g;\nprintln(g.hello(\"sess\") + \":\" + string(bump(5)));\n",
            engine,
        );
        assert!(r2.contains("\"ok\":true"), "[{engine}] r2: {r2}");
        assert!(r2.contains("hi sess:15"), "[{engine}] r2: {r2}");
        let r3 = spid3r_session_eval_json("println(counter);\n", engine);
        assert!(r3.contains("15"), "[{engine}] r3: {r3}");
    }
    assert_eq!(spid3r_session_reset_json(), "{\"ok\":true}");
    assert_eq!(spid3r_clear_modules_json(), "{\"ok\":true}");
}

/// Phase 5 (`p5_4`): Differential corpus parity across WASM `tree` and `vm`
/// engines + eval latency budget verification.
#[test]
fn plan1_p5_wasm_corpus_differential_vs_tree_and_vm() {
    let cases: &[(&str, &str, &str)] = &[
        ("arith", "println(1 + 2 * 3 - 4);", "3"),
        ("bitwise", "println((0xFF & 0x0F) | (1 << 4));", "31"),
        (
            "closure",
            "fn mk(a) { return fn(b) { return a + b; }; } let f = mk(10); println(f(32));",
            "42",
        ),
        (
            "class_inherit",
            "class A { public fn v(self) -> int { return 5; } }\nclass B extends A { public fn v(self) -> int { return super.v() + 7; } }\nprintln(B().v());",
            "12",
        ),
        (
            "enum_match",
            "enum Shape { Circle(r), Square(s) }\nlet x = Shape.Square(6);\nlet area = match (x) { Shape.Circle(r) => r * r, Shape.Square(s) => s * s };\nprintln(area);",
            "36",
        ),
        (
            "try_catch",
            "let r = \"\"; try { throw \"err1\"; } catch e { r = string(e); } println(r);",
            "err1",
        ),
        (
            "collections",
            "let xs = [3, 1, 2]; xs.sort(); let m = map(\"__k\", 1, \"a\", 2); println(string(xs) + \"|\" + string(m));",
            "[1, 2, 3]|map{__k: 1, a: 2}",
        ),
        (
            "json_roundtrip",
            "let v = json_parse(\"{\\\"x\\\":[1,2,3]}\"); println(json_write(v));",
            "{\\\"x\\\":[1,2,3]}",
        ),
        (
            "regex",
            "println(string(regex_match(\"^[a-z]+[0-9]+$\", \"abc123\")));",
            "true",
        ),
        (
            "nested_if",
            "let v = if true { if false { \"a\" } else { \"b\" } } else { \"c\" }; println(v);",
            "b",
        ),
        (
            "strict_bool",
            "let bad = false; try { let _ = bool(\"nope\"); } catch e { bad = true; } println(string(bool(\"false\")) + \"|\" + string(bad));",
            "false|true",
        ),
        (
            "log_escape",
            "println(log_escape(ansi_strip(\"hi\\n\\u{1b}[31mred\\u{1b}[0m\")));",
            "hi\\\\nred",
        ),
        (
            "byte_len",
            "println(string(len(\"hi🚀\")) + \"|\" + string(\"hi🚀\".byte_len()));",
            "3|6",
        ),
    ];

    let t0 = std::time::Instant::now();
    for (name, src, expected) in cases {
        let rt = spid3r_eval_json(src, "tree");
        let rv = spid3r_eval_json(src, "vm");
        assert!(rt.contains("\"ok\":true"), "[{name}/tree] {rt}");
        assert!(rv.contains("\"ok\":true"), "[{name}/vm] {rv}");
        assert!(
            rt.contains(expected),
            "[{name}/tree] expected {expected} in {rt}"
        );
        assert!(
            rv.contains(expected),
            "[{name}/vm] expected {expected} in {rv}"
        );
    }
    let elapsed = t0.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "WASM 13-program differential batch exceeded latency budget: {:?}",
        elapsed
    );
}

/// Phase 5 (`p5_4`): Hostile WASM script inputs fail closed cleanly without panicking.
#[test]
fn plan1_p5_hostile_wasm_inputs_fail_closed() {
    let hostile: &[(&str, &str)] = &[
        (
            "deep_nesting",
            &format!("let x = {}1{};", "(".repeat(128), ")".repeat(128)),
        ),
        ("ring_cap", "let _ = ring_buffer(9223372036854775807);"),
        ("bytes_cap", "let _ = bytes(999999999);"),
        ("bad_bool", "let _ = bool(\"admin\");"),
        ("parse_err", "fn ((( { }"),
    ];
    for (name, src) in hostile {
        for engine in ["tree", "vm"] {
            let res = spid3r_eval_json(src, engine);
            assert!(
                res.contains("\"ok\":false"),
                "[{name}/{engine}] hostile input must fail cleanly, got: {res}"
            );
        }
    }
}
