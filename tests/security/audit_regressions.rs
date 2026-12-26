//! Regression tests added by the 2026-10 audit.
//!
//! Each test pins behavior that was broken and is now fixed; every Spid3r
//! program runs on BOTH engines (tree reference + bytecode VM) and both must
//! produce identical stdout.
//!
//! Covered here:
//! * VM closure/upvalue fixes (per-activation cells, per-iteration loop-var
//!   capture, captured-slot cleanup, enclosing-upvalue index offset)
//! * `map[k] = v` index assignment (documented, previously unsupported)
//! * `read_file`/`write_file` returning `ok(...)`/`err(...)` (documented)
//! * `task.status()` / repeatable `task.join()` (documented) and thrown-value
//!   fidelity across the task boundary

use std::path::PathBuf;
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spid3r"))
}

/// Write `src` to a temp `.matrix` file and run it on `engine`.
fn run_src(engine: &str, name: &str, src: &str) -> Result<String, String> {
    let path = std::env::temp_dir().join(format!("spid3r_audit_{}.matrix", name));
    std::fs::write(&path, src).map_err(|e| format!("write {}: {}", path.display(), e))?;
    let o = Command::new(bin())
        .args(["run", "--engine", engine, path.to_str().unwrap()])
        .output()
        .map_err(|e| format!("spawn failed: {}", e))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).to_string())
    } else {
        Err(format!(
            "{} exit {}: {}",
            engine,
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stderr)
        ))
    }
}

/// Assert a program produces `expected` identically on tree and vm.
fn assert_both_engines(name: &str, src: &str, expected: &str) {
    let tree =
        run_src("tree", name, src).unwrap_or_else(|e| panic!("[{}] tree run failed:\n{}", name, e));
    let vm =
        run_src("vm", name, src).unwrap_or_else(|e| panic!("[{}] vm run failed:\n{}", name, e));
    assert_eq!(tree, expected, "[{}] tree output", name);
    assert_eq!(vm, expected, "[{}] vm output (diverged from tree)", name);
}

/// Assert a program produces `expected` identically on tree, vm, and compile+exec.
fn assert_three_engines(name: &str, src: &str, expected: &str) {
    let tree =
        run_src("tree", name, src).unwrap_or_else(|e| panic!("[{}] tree run failed:\n{}", name, e));
    let vm =
        run_src("vm", name, src).unwrap_or_else(|e| panic!("[{}] vm run failed:\n{}", name, e));
    assert_eq!(tree, expected, "[{}] tree output", name);
    assert_eq!(vm, expected, "[{}] vm output (diverged from tree)", name);

    let path = std::env::temp_dir().join(format!("spid3r_audit_{}.matrix", name));
    let tc = std::env::temp_dir().join(format!("spid3r_audit_{}.matrixc", name));
    let comp = Command::new(bin())
        .args([
            "compile",
            path.to_str().unwrap(),
            "-o",
            tc.to_str().unwrap(),
        ])
        .output()
        .expect("compile");
    assert!(
        comp.status.success(),
        "[{}] compile failed: {}",
        name,
        String::from_utf8_lossy(&comp.stderr)
    );
    let exec = Command::new(bin())
        .args(["exec", tc.to_str().unwrap()])
        .output()
        .expect("exec");
    assert!(
        exec.status.success(),
        "[{}] exec failed: {}",
        name,
        String::from_utf8_lossy(&exec.stderr)
    );
    let exec_out = String::from_utf8_lossy(&exec.stdout).to_string();
    assert_eq!(
        exec_out, expected,
        "[{}] exec output (diverged from tree/vm)",
        name
    );
}

// ------------------------------------------------------------- VM closures

#[test]
fn closure_cells_are_per_activation_not_per_function() {
    // Was: the second make_counter() call shared the first call's captured
    // cell, so `b()` continued `a`'s counter (3 then 4 instead of 3 then 1).
    assert_both_engines(
        "activation",
        r#"fn make_counter() {
    let c = 0;
    let inc = fn() { c = c + 1; return c; };
    return inc;
}
fn main() {
    let a = make_counter();
    let b = make_counter();
    a(); a();
    println(a());
    println(b());
    return 0;
}
"#,
        "3\n1\n",
    );
}

#[test]
fn forin_loop_var_is_captured_fresh_per_iteration() {
    // Was: all closures created in a for-in body shared one cell and saw the
    // final value (2, 2, 2) instead of each iteration's value.
    assert_both_engines(
        "forin_capture",
        r#"fn main() {
    let fns = list();
    for x in[0, 1, 2] {
        fns.push(fn() { return x; });
    }
    println(fns[0]());
    println(fns[1]());
    println(fns[2]());
    return 0;
}
"#,
        "0\n1\n2\n",
    );
}

#[test]
fn while_loop_captures_the_single_outer_binding() {
    // `i` lives in the enclosing scope: every closure observes the final
    // value. (Per-iteration capture would be wrong here.)
    assert_both_engines(
        "while_capture",
        r#"fn main() {
    let ws = list();
    let i = 0;
    while i < 3 {
        ws.push(fn() { return i; });
        i = i + 1;
    }
    println(ws[0]());
    println(ws[2]());
    return 0;
}
"#,
        "3\n3\n",
    );
}

#[test]
fn captured_slot_is_released_when_scope_ends() {
    // Was: captured-slot routing survived the loop, so later locals that
    // reused the slot index silently read/wrote the stale cell (up to
    // "int has no length" crashes in mixed programs).
    assert_both_engines(
        "slot_reuse",
        r#"fn main() {
    let acc = list();
    for i in[1, 2, 3] {
        acc.push(fn() { return i * i; });
    }
    let t = 0;
    acc.for_each(fn(g) { t = t + g(); });
    println(t);
    let fresh = 7;
    println(fresh);
    return 0;
}
"#,
        "14\n7\n",
    );
}

#[test]
fn enclosing_upvalue_indices_do_not_collide_with_own_captured_locals() {
    // Was: `resolve_upvalue` ignored `own_upvalues`, so a function that both
    // captured an enclosing variable and had a local captured by a nested
    // function aliased the two (r + g read r's cell twice: 2 instead of 6).
    assert_both_engines(
        "offset",
        r#"fn outer_fn() {
    let g = 5;
    let F = fn() {
        let r = 1;
        let child = fn() { return r; };
        return r + g;
    };
    return F();
}
fn main() {
    println(outer_fn());
    return 0;
}
"#,
        "6\n",
    );
}

#[test]
fn two_closures_over_one_binding_share_mutation() {
    assert_both_engines(
        "share",
        r#"fn main() {
    let x = 0;
    let inc = fn() { x = x + 1; return x; };
    let get = fn() { return x; };
    inc();
    println(get());
    println(x);
    return 0;
}
"#,
        "1\n1\n",
    );
}

// ------------------------------------------------- documented stdlib surface

#[test]
fn map_supports_index_assignment() {
    // Documented in docs/DATA_STRUCTURES.md; previously threw
    // "map does not support index assignment".
    assert_both_engines(
        "map_index_set",
        r#"fn main() {
    let m = map("a", 1, "b", 2);
    m["c"] = 3;
    println(m.len());
    println(m.get("c"));
    m["a"] = 10;
    println(m.get("a"));
    println(m.keys());
    return 0;
}
"#,
        "3\n3\n10\n[a, b, c]\n",
    );
}

#[test]
fn file_ops_return_results_not_thrown_errors() {
    // Documented contract: read_file/write_file return ok(...)/err(...).
    let dir = std::env::temp_dir().join("spid3r_audit_files");
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let file = dir.join("probe_result.txt");
    let path = file.to_str().unwrap().replace('\\', "/");
    let src = format!(
        r#"fn main() {{
    let w = write_file("{}", "hello");
    println(w.is_ok());
    let r = read_file("{}");
    println(r.unwrap());
    let bad = read_file("{}missing_zz.txt");
    println(bad.is_err());
    return 0;
}}
"#,
        path, path, path
    );
    assert_both_engines("file_results", &src, "true\nhello\ntrue\n");
}

#[test]
fn task_status_and_repeatable_join() {
    let src = r#"fn main() {
    let t = spawn fn() { return 41; };
    sleep_ms(50);
    println(t.status());
    println(t.join());
    println(t.join());
    return 0;
}
"#;
    assert_both_engines("task_join", src, "done\n41\n41\n");
}

#[test]
fn failed_task_join_surfaces_the_thrown_value() {
    let src = r#"fn main() {
    let tf = spawn fn() { throw "boom"; };
    sleep_ms(50);
    println(tf.status());
    try {
        tf.join();
        println("no error");
    } catch (e) {
        println("caught " + e);
    }
    return 0;
}
"#;
    assert_both_engines("task_throw", src, "failed\ncaught boom\n");
}

// ------------------------------------------------------ json / rng coverage

#[test]
fn json_roundtrips_floats_escapes_and_map_keys() {
    assert_both_engines(
        "json_roundtrip",
        r#"fn main() {
    println(json_write(json_parse("1e30")));
    println(json_write(json_parse("2.0")));
    println(json_parse("\"\\u00e9\"").len());
    println(json_parse("\"\\ud83d\\ude00\"").len());
    println(json_write(map("a\"b", 1)));
    try { json_parse("[\"a\", 100000"); } catch (e) { println("caught1"); }
    return 0;
}
"#,
        "1e30\n2.0\n1\n1\n{\"a\\\"b\":1}\ncaught1\n",
    );
}

#[test]
fn json_depth_is_capped_not_a_stack_overflow_or_hang() {
    let src = r#"fn main() {
    let s = "[".repeat(100000) + "]".repeat(100000);
    try {
        json_parse(s);
        println("no error");
    } catch (e) {
        println("caught");
    }
    return 0;
}
"#;
    assert_both_engines("json_depth", src, "caught\n");
}

#[test]
fn random_int_stays_in_range() {
    let src = r#"fn main() {
    let a = random_int(0, 1000000);
    let b = random_int(0, 1000000);
    println(a >= 0 and a <= 1000000 and b >= 0 and b <= 1000000);
    return 0;
}
"#;
    // Deterministic assertions only: bounds hold on both engines. (Cross-run
    // non-repetition is asserted by the shell-level audit, not here.)
    assert_both_engines("rng_bounds", src, "true\n");
}

#[test]
fn wide_random_range_does_not_overflow() {
    // (hi - lo + 1) used to overflow u64 and panic on wide ranges.
    assert_both_engines(
        "rng_wide",
        r#"fn main() {
    let v = random_int(-9223372036854775807, 9223372036854775807);
    println(v >= -9223372036854775807 and v <= 9223372036854775807);
    return 0;
}
"#,
        "true\n",
    );
}

#[test]
fn closure_upvalue_order_and_nested_captures() {
    // Regression for upvalue index collision when an enclosing function
    // captures an outer variable `a` before declaring its own captured local `b`,
    // plus branch-skipped first closure (`if false`) and 3-level nested closures.
    assert_both_engines(
        "upvalue_order_nested",
        r#"fn make_outer(a) {
    return fn(x) {
        let seen_a = a;
        let b = x + 10;
        if false {
            let dead = fn() { return b; };
        }
        let inner = fn(y) {
            b = b + y;
            return a + b + seen_a;
        };
        return inner(5) + b;
    };
}
fn main() {
    let f = make_outer(100);
    println(f(3));
    return 0;
}
"#,
        "236\n",
    );
}

#[test]
fn local_named_function_declarations_and_recursion() {
    assert_both_engines(
        "local_named_fn",
        r#"fn main() {
    fn fact(n) {
        if n <= 1 { return 1; }
        return n * fact(n - 1);
    }
    println(fact(5));
    return 0;
}
"#,
        "120\n",
    );
}

#[test]
fn cyclic_containers_display_equal_and_clone_without_deadlock() {
    // A-14: the clone is a *cyclic copy*, so `b` prints the same `[[...]]` as
    // `a`. It used to print `[[[...]]]` — one extra level — because `b[0]` was
    // the original `a` rather than `b`. Mutating through the clone must leave
    // the original alone.
    assert_both_engines(
        "cyclic_containers",
        r#"fn main() {
    let a = [];
    a.push(a);
    println(a);
    println(a == a);
    let b = a.clone();
    println(b);
    println(b[0] == b);
    b[0].push("x");
    println(a.len());
    println(b.len());
    return 0;
}
"#,
        "[[...]]\ntrue\n[[...]]\ntrue\n1\n2\n",
    );
}

#[test]
fn self_argument_collection_methods_do_not_deadlock() {
    assert_both_engines(
        "self_collection_ops",
        r#"fn main() {
    let xs = [1, 2];
    xs.append(xs);
    println(xs);

    let s = set(1, 2);
    println(s.union(s).len());
    println(s.intersection(s).len());
    println(s.difference(s).len());

    let m = matrix(2, 2, 0);
    m.set(0, 0, 1);
    m.set(0, 1, 2);
    m.set(1, 0, 3);
    m.set(1, 1, 4);
    println(m.add(m).get(0, 1));
    println(m.mul(m).get(0, 0));
    return 0;
}
"#,
        "[1, 2, 1, 2]\n2\n2\n0\n4.0\n7.0\n",
    );
}

#[test]
fn linked_list_pop_back_preserves_tail() {
    assert_both_engines(
        "linked_list_tail",
        r#"fn main() {
    let l = linked_list(10, 20, 30);
    println(l.pop_back());
    println(l.peek_back());
    l.push_back(40);
    println(l.to_list());
    return 0;
}
"#,
        "30\n20\n[10, 20, 40]\n",
    );
}

#[test]
fn bst_and_heap_validate_comparability_when_empty() {
    assert_both_engines(
        "bst_heap_comp",
        r#"fn main() {
    let t = bst();
    try {
        t.insert(map("a", 1));
        println("bst accepted map");
    } catch (e) {
        println("bst rejected map");
    }
    println(t.len());

    let h = heap("min");
    try {
        h.push(map("a", 1));
        println("heap accepted map");
    } catch (e) {
        println("heap rejected map");
    }
    println(h.len());
    return 0;
}
"#,
        "bst rejected map\n0\nheap rejected map\n0\n",
    );
}

#[test]
fn string_pad_negative_width_throws_error() {
    assert_both_engines(
        "pad_neg_width",
        r#"fn main() {
    try {
        println("abc".pad_left(-1, " "));
    } catch (e) {
        println("caught left");
    }
    try {
        println("abc".pad_right(-5, " "));
    } catch (e) {
        println("caught right");
    }
    return 0;
}
"#,
        "caught left\ncaught right\n",
    );
}

#[test]
fn instance_clone_deep_copies_fields_on_both_engines() {
    assert_both_engines(
        "instance_deep_clone",
        r#"class Bag {
    public let items;
    public fn new(items) {
        self.items = items;
    }
}
fn main() {
    let xs = [new Bag([1, 2])];
    let ys = xs.clone();
    ys[0].items.push(3);
    println(xs[0].items);
    println(ys[0].items);
    return 0;
}
"#,
        "[1, 2]\n[1, 2, 3]\n",
    );
}

#[test]
fn json_parse_deduplicates_keys_and_rejects_malformed_numbers() {
    assert_both_engines(
        "json_hardening",
        r#"fn main() {
    let m = json_parse("{\"a\": 1, \"a\": 2}");
    println(m.len());
    println(m["a"]);
    for bad in ["1e999", "1.", "1e", "1e+"] {
        try {
            json_parse(bad);
            println("accepted " + bad);
        } catch (e) {
            println("rejected " + bad);
        }
    }
    return 0;
}
"#,
        "1\n2\nrejected 1e999\nrejected 1.\nrejected 1e\nrejected 1e+\n",
    );
}

#[test]
fn constructor_arity_checked_when_no_new_or_inherited_new() {
    let bad_empty = r#"class Empty {}
fn main() {
    let e = new Empty(1);
    return 0;
}
"#;
    assert!(run_src("tree", "bad_empty_ctor", bad_empty).is_err());
    assert!(run_src("vm", "bad_empty_ctor", bad_empty).is_err());

    let bad_inh = r#"class Base {
    public let x;
    public fn new(x) { self.x = x; }
}
class Sub : Base {}
fn main() {
    let s = new Sub(1, 2);
    return 0;
}
"#;
    assert!(run_src("tree", "bad_inh_ctor", bad_inh).is_err());
    assert!(run_src("vm", "bad_inh_ctor", bad_inh).is_err());
}

#[test]
fn lexer_bom_crlf_comments_float_overflow_and_multiline_escape_span() {
    // UTF-8 BOM + CRLF comments work on both engines.
    let src = "\u{FEFF}// header comment\r\nfn main() {\r\n    println(\"ok\");\r\n    return 0;\r\n}\r\n";
    assert_both_engines("bom_crlf", src, "ok\n");

    // Overflowing float literal is rejected at lex time.
    let overflow_float = format!("fn main() {{ let x = {}.0; return 0; }}", "9".repeat(310));
    assert!(
        spid3r_lang::lexer::Lexer::new(&overflow_float, std::sync::Arc::from("<test>"))
            .tokenize()
            .is_err()
    );

    // Backslash followed by newline in string literal does not underflow column.
    let bs_newline = "fn main() { let s = \"\\\n\"; return 0; }";
    assert!(
        spid3r_lang::lexer::Lexer::new(bs_newline, std::sync::Arc::from("<test>"))
            .tokenize()
            .is_err()
    );

    // Unexpected multi-byte UTF-8 character reports the full character.
    let err = spid3r_lang::lexer::Lexer::new("€", std::sync::Arc::from("<test>"))
        .tokenize()
        .unwrap_err();
    assert!(err.message.contains("'€'"), "got: {}", err.message);
}

#[test]
fn parser_deep_nesting_returns_diagnostic_instead_of_stack_overflow() {
    let deep_parens = format!(
        "fn main() {{ let x = {}1{}; return 0; }}",
        "(".repeat(300),
        ")".repeat(300)
    );
    let err =
        spid3r_lang::parser::parse_file(&deep_parens, std::sync::Arc::from("<test>")).unwrap_err();
    assert!(
        err.message.contains("nesting deeper than"),
        "unexpected error: {}",
        err.message
    );
}

#[test]
fn bytecode_deserializer_rejects_truncated_constants_huge_counts_and_negative_jumps() {
    use spid3r_lang::value::{Value, VmFunc};
    use spid3r_lang::vm::bytecode::{
        deserialize_vmfunc, serialize_vmfunc, validate_chunk, Chunk, OpCode,
    };
    use std::sync::Arc;

    // 1. Huge constant count in header must fail immediately without OOM.
    let mut huge = Vec::new();
    huge.extend_from_slice(b"SPDR");
    huge.extend_from_slice(&3u32.to_le_bytes()); // version
    huge.push(0); // name = None
    huge.extend_from_slice(&0usize.to_le_bytes()); // arity = 0
    huge.push(0); // is_async = false
    huge.push(0); // own_upvalues = 0
    huge.extend_from_slice(&0usize.to_le_bytes()); // code_len = 0
    huge.extend_from_slice(&(u32::MAX as usize).to_le_bytes()); // huge constants count
    assert!(deserialize_vmfunc(&huge).is_err());

    // 2. Truncated Int/Float constant payload must return Err, not panic.
    let mut chunk = Chunk::new();
    let ci = chunk.emit_const(Value::Int(42));
    let cf = chunk.emit_const(Value::Float(3.5));
    chunk.emit_u16(OpCode::Constant, ci);
    chunk.emit(OpCode::Pop);
    chunk.emit_u16(OpCode::Constant, cf);
    chunk.emit(OpCode::Return);
    let func = VmFunc {
        globals: None,
        name: None,
        arity: 0,
        min_arity: 0,
        defaults: Vec::new(),
        is_async: false,
        chunk: Arc::new(chunk),
        upvalues: Vec::new(),
        own_upvalues: 0,
        debug_locals: Vec::new(),
    };
    let valid_bytes = serialize_vmfunc(&func);
    for cut in 0..valid_bytes.len() {
        assert!(deserialize_vmfunc(&valid_bytes[..cut]).is_err());
    }

    // 3. Negative jump target before IP 0 must be rejected by validate_chunk.
    let mut bad_jump = Chunk::new();
    bad_jump.emit_i16(OpCode::Jump, -10);
    bad_jump.emit(OpCode::Return);
    assert!(validate_chunk(&bad_jump).is_err());
}

#[test]
fn finally_runs_on_return_break_and_continue_and_now_is_typed_int() {
    assert_both_engines(
        "finally_early_exit",
        r#"fn test_ret() -> int {
    try {
        try {
            let local_in_try = 42;
            return local_in_try;
        } finally {
            println("inner finally");
        }
    } finally {
        println("outer finally");
    }
    return 0;
}

fn main() {
    let t: int = now();
    println(t >= 0);
    println(test_ret());

    for x in [1, 2, 3] {
        try {
            let tmp = x * 10;
            if x == 2 {
                continue;
            }
            if x == 3 {
                break;
            }
            println(tmp);
        } finally {
            println("loop finally " + string(x));
        }
    }
    return 0;
}
"#,
        "true\ninner finally\nouter finally\n42\n10\nloop finally 1\nloop finally 2\nloop finally 3\n",
    );
}

#[test]
fn vm_stack_trace_preserves_exact_line_numbers_across_calls_and_throws() {
    use spid3r_lang::parser;
    use spid3r_lang::semantic;
    use spid3r_lang::vm::bytecode::{deserialize_vmfunc, serialize_vmfunc};
    use spid3r_lang::vm::{compile_program, Vm};
    use std::sync::Arc;

    // Line 1: fn leaf(a, b) {
    // Line 2:     throw "leaf_err";
    // Line 3: }
    // Line 4: fn middle(x) {
    // Line 5:     return leaf(
    // Line 6:         x,
    // Line 7:         x + 1
    // Line 8:     );
    // Line 9: }
    // Line 10: fn main() {
    // Line 11:     middle(10);
    // Line 12:     return 0;
    // Line 13: }
    let src = "fn leaf(a, b) {\n    throw \"leaf_err\";\n}\nfn middle(x) {\n    return leaf(\n        x,\n        x + 1\n    );\n}\nfn main() {\n    middle(10);\n    return 0;\n}\n";

    let tree_err = run_src("tree", "trace_lines", src).unwrap_err();
    let vm_err = run_src("vm", "trace_lines", src).unwrap_err();

    for (engine, err) in [("tree", &tree_err), ("vm", &vm_err)] {
        assert!(
            err.contains(":2:"),
            "{} error should point to line 2 (throw statement):\n{}",
            engine,
            err
        );
        assert!(
            err.contains("at leaf (") && err.contains("at middle (") && err.contains("at main ("),
            "{} error should include leaf, middle, and main frames:\n{}",
            engine,
            err
        );
    }

    // Also verify after .matrixc round-trip serialization + deserialization.
    let prog = parser::parse_file(src, Arc::from("trace_lines.matrix")).expect("parse");
    semantic::check_file(&prog, true, "trace_lines.matrix").expect("check");
    let (func, _) = compile_program(&prog, "trace_lines.matrix", &[]).expect("compile");
    let bytes = serialize_vmfunc(&func);
    let roundtrip = deserialize_vmfunc(&bytes).expect("deserialize");
    let mut vm = Vm::new(Arc::from("trace_lines.matrix"), Vec::new());
    let diag = vm.run_compiled(Arc::new(roundtrip)).unwrap_err();
    assert_eq!(diag.span.as_ref().map(|s| s.line), Some(2));
    let frame_lines: Vec<(&str, u32)> = diag
        .trace
        .iter()
        .map(|f| (f.func.as_deref().unwrap_or("<script>"), f.span.line))
        .collect();
    assert_eq!(
        frame_lines,
        vec![("leaf", 2), ("middle", 5), ("main", 11)],
        "unexpected VM trace frame lines: {:?}",
        frame_lines
    );
}

#[test]
fn native_staticlib_discovery_supports_env_overrides_and_sysroot_layouts() {
    use spid3r_lang::native::{runtime_lib_name, staticlib_candidates};
    use std::path::Path;

    let name = runtime_lib_name();
    let rt_file = Path::new("/opt/spid3r/custom_rt.a");
    let lib_dir = Path::new("/opt/spid3r/lib");
    let matrix_dir = Path::new("/opt/matrix/rlib");
    let exe_path = Path::new("/usr/local/bin/spid3r");
    let cwd_path = Path::new("/workspace/project");

    let cands = staticlib_candidates(
        Some(rt_file),
        Some(lib_dir),
        Some(matrix_dir),
        Some(exe_path),
        Some(cwd_path),
    );

    assert_eq!(cands[0], rt_file);
    assert!(cands.contains(&lib_dir.join(name)));
    assert!(cands.contains(&matrix_dir.join(name)));
    assert!(cands.contains(&Path::new("/usr/local/lib").join(name)));
    assert!(cands.contains(&Path::new("/usr/local/lib/spid3r").join(name)));
    assert!(cands.contains(&cwd_path.join("target").join("release").join(name)));
    assert!(cands.contains(&cwd_path.join("target").join("debug").join(name)));
}

// ================================================================ 2026-10-19
// Regression tests for the second full audit: mutex cross-task deadlock,
// uncapped matrix allocation, VM compiler size limits, crafted `.matrixc`
// reader overflow, module path escapes, `http_fetch` URL control characters,
// and the debugger's BOM handling.

#[test]
fn mutex_contention_across_tasks_does_not_deadlock() {
    // Was: `lock()` parked on the internal condvar while holding the outer
    // `Arc<Mutex<MutexData>>` guard, so a second task could never reach
    // `unlock()` — the first contention hung both tasks (and the process).
    let src = r#"fn main() {
    let m = mutex(0);
    let t1 = spawn fn() {
        m.lock();
        sleep_ms(50);
        m.unlock();
        return 1;
    };
    let t2 = spawn fn() {
        m.lock();
        m.unlock();
        return 2;
    };
    println(t1.join());
    println(t2.join());
    return 0;
}
"#;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let out = run_src("tree", "mutex_contention", src);
        let _ = tx.send(out);
    });
    match rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(out) => assert_eq!(
            out.expect("mutex contention run failed"),
            "1\n2\n",
            "mutex contention result"
        ),
        Err(_) => panic!("mutex contention deadlocked again (no completion in 30s)"),
    }
}

#[test]
fn matrix_constructor_rejects_oversized_allocation() {
    // Was: `matrix(2000000000, 2000000000, 0)` aborted the host (capacity
    // overflow) and `matrix(9000000000, 9000000000, 0)` overflowed rows*cols.
    let src = r#"fn main() {
    let m = matrix(2000000000, 2000000000, 0);
    println(len(m));
    return 0;
}
"#;
    let tree = run_src("tree", "matrix_big_tree", src).unwrap_err();
    let vm = run_src("vm", "matrix_big_vm", src).unwrap_err();
    for (engine, err) in [("tree", tree), ("vm", vm)] {
        assert!(
            err.contains("max") && err.contains("cells"),
            "[{}] expected a clean matrix size error, got: {}",
            engine,
            err
        );
    }
    // A small matrix still works on both engines.
    assert_both_engines(
        "matrix_small",
        "fn main() {\n    let m = matrix(2, 3, 1.5);\n    println(m.rows());\n    println(m.cols());\n    return 0;\n}\n",
        "2\n3\n",
    );
}

#[test]
fn vm_rejects_more_than_255_call_arguments() {
    // Was: argc was emitted with `as u8`, silently truncating 300 -> 44 and
    // corrupting the VM stack (wrong results / bogus errors).
    let args = (1..=300)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let src = format!(
        "fn main() {{\n    let xs = list({});\n    println(len(xs));\n    return 0;\n}}\n",
        args
    );
    let tree = run_src("tree", "args300_tree", &src).expect("tree handles 300 args");
    assert_eq!(tree, "300\n");
    let vm = run_src("vm", "args300_vm", &src).unwrap_err();
    assert!(
        vm.contains("too many arguments"),
        "expected a clean argc diagnostic, got: {}",
        vm
    );
}

#[test]
fn vm_rejects_more_than_255_locals() {
    // Was: slot indices were `locals.len() as u8`, so local 299 silently
    // aliased slot 43 and read the wrong value. LB-09 promoted this to a
    // semantic check so both tree and vm reject >255 locals up front.
    let mut body = String::from("fn main() {\n");
    for i in 0..300 {
        body.push_str(&format!("    let v{} = {};\n", i, i));
    }
    body.push_str("    println(v299);\n    return 0;\n}\n");
    let tree = run_src("tree", "locals300_tree", &body).unwrap_err();
    assert!(
        tree.contains("too many locals"),
        "expected a clean locals diagnostic on tree, got: {}",
        tree
    );
    let vm = run_src("vm", "locals300_vm", &body).unwrap_err();
    assert!(
        vm.contains("too many locals"),
        "expected a clean locals diagnostic on vm, got: {}",
        vm
    );
}

#[test]
fn vm_rejects_oversized_function_bodies_instead_of_wrapping_jumps() {
    // Was: jump offsets were cast to i16, so a >32 KiB function produced a
    // mis-jumping chunk (and `compile` wrote the broken .matrixc).
    let mut body = String::from("fn main() {\n    let x = 0;\n    while x < 6000 {\n");
    for _ in 0..6000 {
        body.push_str("        x = x + 1;\n");
    }
    body.push_str("    }\n    println(x);\n    return 0;\n}\n");
    let tree = run_src("tree", "bigloop_tree", &body).expect("tree runs the big loop");
    assert_eq!(tree, "6000\n");
    let vm = run_src("vm", "bigloop_vm", &body).unwrap_err();
    assert!(
        vm.contains("function body too large"),
        "expected a clean size diagnostic, got: {}",
        vm
    );
    // `compile` must refuse to write the broken artifact.
    let src_path = std::env::temp_dir().join("spid3r_audit_bigloop_compile.matrix");
    std::fs::write(&src_path, &body).unwrap();
    let out = Command::new(bin())
        .args(["compile", src_path.to_str().unwrap(), "-o"])
        .arg(std::env::temp_dir().join("spid3r_audit_bigloop.matrixc"))
        .output()
        .expect("spawn compile");
    assert!(
        !out.status.success(),
        "compile should fail on oversized functions"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("function body too large"));
}

#[test]
fn crafted_matrixc_overflowing_string_length_is_rejected() {
    // Was: `self.p + n` wrapped for a crafted length near usize::MAX, past the
    // bounds check, and the host panicked on the slice (exit 101).
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"SPID3R");
    bytes.extend_from_slice(&1u16.to_le_bytes()); // format version
    bytes.push(1); // opt_str tag: Some
    bytes.extend_from_slice(&u64::MAX.to_le_bytes()); // string length
    let crafted_err = match spid3r_lang::vm::bytecode::deserialize_vmfunc(&bytes) {
        Err(e) => e,
        Ok(_) => panic!("crafted header must be rejected"),
    };
    assert!(
        format!("{}", crafted_err).contains("string length exceeds file"),
        "expected a clean format error, got: {}",
        crafted_err
    );
}

#[test]
fn import_rejects_escaping_paths() {
    // Imports must stay inside the documented search roots: no absolute
    // paths, drive letters, or `..` components.
    for (name, path) in [
        ("import_abs", "/etc/passwd"),
        ("import_parent", "../outside"),
        ("import_drive", "C:/Windows/win.ini"),
    ] {
        let src = format!("import \"{}\";\nfn main() {{ return 0; }}\n", path);
        for engine in ["tree", "vm"] {
            let err = run_src(engine, name, &src)
                .expect_err(&format!("[{}] import '{}' must be rejected", engine, path));
            assert!(
                err.contains("invalid module path"),
                "[{}] expected invalid-module-path, got: {}",
                engine,
                err
            );
        }
    }
}

#[test]
fn http_fetch_rejects_control_characters_in_url() {
    // A URL built from untrusted text could inject CRLF into the request line
    // or host header; the fetch must fail before any connection is attempted.
    let src = r#"fn main() {
    let r = http_fetch("GET", "http://example.invalid/\r\nx-injected: 1");
    if r.is_err() {
        println(r.unwrap_err());
    }
    return 0;
}
"#;
    let tree = run_src("tree", "fetch_ctl_tree", src).expect("tree runs");
    let vm = run_src("vm", "fetch_ctl_vm", src).expect("vm runs");
    assert!(tree.contains("control characters"), "tree: {}", tree);
    assert_eq!(tree, vm, "engines must agree on the fetch error");
}

#[test]
fn debugger_commands_file_strips_utf8_bom() {
    // Was: a BOM-prefixed commands file made the first command
    // "unknown command '<BOM>bt'".
    let dir = std::env::temp_dir();
    let prog = dir.join("spid3r_audit_dbg_bom.matrix");
    std::fs::write(
        &prog,
        "fn add(a, b) {\n    return a + b;\n}\nfn main() {\n    let x = add(2, 3);\n    println(x);\n    return 0;\n}\n",
    )
    .unwrap();
    let cmds = dir.join("spid3r_audit_dbg_bom_cmds.txt");
    std::fs::write(&cmds, "\u{feff}bt\nquit\n").unwrap();
    let out = Command::new(bin())
        .arg("debug")
        .arg(&prog)
        .args(["--break", "6", "--commands"])
        .arg(&cmds)
        .output()
        .expect("spawn debug");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        !stdout.contains("unknown command"),
        "BOM must be stripped from the first command; got:\n{}",
        stdout
    );
}

#[test]
fn vm_rejects_more_than_128_captured_variables() {
    // Was: `capture_local` let `own_upvalues` grow past the 7-bit descriptor
    // encoding, so capture #129 silently aliased capture #1's cell and the VM
    // computed wrong values (tree: 9385, vm: 10257 on the 129-capture probe).
    let mut body = String::from("fn main() {\n");
    for i in 1..=130 {
        body.push_str(&format!("    let v{} = {};\n", i, i));
    }
    let refs: Vec<String> = (1..=130).map(|i| format!("v{}", i)).collect();
    body.push_str(&format!(
        "    let f = fn() {{ return {}; }};\n",
        refs.join(" + ")
    ));
    body.push_str("    v1 = 1001;\n    println(f());\n    return 0;\n}\n");
    let tree = run_src("tree", "caps130_tree", &body).expect("tree handles 130 captures");
    assert_eq!(tree, "9515\n");
    let vm = run_src("vm", "caps130_vm", &body).unwrap_err();
    assert!(
        vm.contains("too many captured variables"),
        "expected a clean capture-limit diagnostic, got: {}",
        vm
    );
    // Boundary: exactly 128 captured locals must still work on both engines.
    let mut ok = String::from("fn main() {\n");
    for i in 1..=128 {
        ok.push_str(&format!("    let v{} = {};\n", i, i));
    }
    let ok_refs: Vec<String> = (1..=128).map(|i| format!("v{}", i)).collect();
    ok.push_str(&format!(
        "    let f = fn() {{ return {}; }};\n",
        ok_refs.join(" + ")
    ));
    ok.push_str("    v1 = 1001;\n    println(f());\n    return 0;\n}\n");
    let tree_ok = run_src("tree", "caps128_tree", &ok).expect("tree handles 128 captures");
    let vm_ok = run_src("vm", "caps128_vm", &ok).expect("vm handles 128 captures");
    assert_eq!(tree_ok, "9256\n");
    assert_eq!(vm_ok, "9256\n");
}

#[test]
fn vm_handles_more_than_255_element_list_literals() {
    // BUG-001: `Expr::List` previously rejected >255 elements in the VM
    // bytecode compiler even though tree and AOT accepted them. It now emits
    // chunked `Construct("list", <=255)` + `Dup` + `Invoke("append", 1)` + `Pop`.
    for count in [300usize, 600usize] {
        let items: Vec<String> = (1..=count).map(|i| i.to_string()).collect();
        let src = format!(
            "fn main() {{\n    let xs = [{}];\n    println(string(len(xs)) + \":\" + string(xs[0]) + \":\" + string(xs[254]) + \":\" + string(xs[255]) + \":\" + string(xs[{}]));\n    return 0;\n}}\n",
            items.join(", "),
            count - 1
        );
        let expected = format!("{}:1:255:256:{}\n", count, count);
        let tree = run_src("tree", &format!("list{}_tree", count), &src)
            .expect("tree handles >255 elements");
        let vm =
            run_src("vm", &format!("list{}_vm", count), &src).expect("vm handles >255 elements");
        assert_eq!(tree, expected);
        assert_eq!(vm, expected);
    }

    // Verify exact left-to-right evaluation order across chunk boundaries.
    let seq_items = vec!["next()"; 300];
    let order_src = format!(
        "let counter = 0;\nfn next() -> int {{\n    counter = counter + 1;\n    return counter;\n}}\nfn main() {{\n    let xs = [{}];\n    println(string(len(xs)) + \":\" + string(xs[0]) + \":\" + string(xs[254]) + \":\" + string(xs[255]) + \":\" + string(xs[299]) + \":\" + string(counter));\n    return 0;\n}}\n",
        seq_items.join(", ")
    );
    let tree_ord = run_src("tree", "list300_ord_tree", &order_src).expect("tree order");
    let vm_ord = run_src("vm", "list300_ord_vm", &order_src).expect("vm order");
    assert_eq!(tree_ord, "300:1:255:256:300:300\n");
    assert_eq!(vm_ord, "300:1:255:256:300:300\n");

    // Verify compile -> exec (.matrixc) roundtrip for >255 elements.
    let dir = std::env::temp_dir().join(format!("spid3r_bug001_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src_path = dir.join("big_list.matrix");
    let bc_path = dir.join("big_list.matrixc");
    std::fs::write(&src_path, &order_src).unwrap();
    let comp = Command::new(bin())
        .args([
            "compile",
            src_path.to_str().unwrap(),
            "-o",
            bc_path.to_str().unwrap(),
        ])
        .output()
        .expect("compile big_list");
    assert_eq!(
        comp.status.code(),
        Some(0),
        "compile failed: {}",
        String::from_utf8_lossy(&comp.stderr)
    );
    let exec = Command::new(bin())
        .args(["exec", bc_path.to_str().unwrap()])
        .output()
        .expect("exec big_list");
    assert_eq!(
        exec.status.code(),
        Some(0),
        "exec failed: {}",
        String::from_utf8_lossy(&exec.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&exec.stdout).replace("\r\n", "\n"),
        "300:1:255:256:300:300\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ===========================================================================
// 2026-10-20: standard-library expansion (math, crypto, exec_capture) and
// scientific-notation float literals. Every program below must produce the
// same stdout on the tree engine and on the bytecode VM.
// ===========================================================================

#[test]
fn scalar_math_builtins_match_on_both_engines() {
    // Rounding modes, sign, the exponential/log family, trigonometry and the
    // inverse trig family. Values are printed with the same float formatter
    // both engines use, so an engine that folded a constant differently (or
    // routed a builtin to a different implementation) would diverge here.
    assert_both_engines(
        "math_rounding",
        r#"fn main() {
    println(floor(3.7) + floor(-3.2) + floor(0.0));
    println(ceil(3.2) + ceil(-3.7));
    println(round(2.5) + round(-2.5) + round(0.4));
    println(trunc(-3.9) + trunc(3.9));
    println(sign(-4.0) + sign(0.0) + sign(9.0));
    println(sign(-0.0) < 0.0);
    return 0;
}
"#,
        "-1.0\n1.0\n0.0\n0.0\n0.0\nfalse\n",
    );
}
#[test]
fn math_log_and_trig_builtins_match_on_both_engines() {
    assert_both_engines(
        "math_log_trig",
        r#"fn main() {
    println(exp(0.0));
    println(ln(1.0));
    println(log10(1000.0));
    println(log2(8.0));
    println(sin(0.0) + cos(0.0) + tan(0.0));
    println(asin(1.0));
    println(acos(1.0));
    println(atan(1.0));
    println(atan2(1.0, 1.0));
    println(atan2(0.0, -1.0));
    println(hypot(3.0, 4.0));
    return 0;
}
"#,
        "1.0\n0.0\n3.0\n3.0\n1.0\n1.5707963267948966\n0.0\n0.7853981633974483\n0.7853981633974483\n3.141592653589793\n5.0\n",
    );
}

#[test]
fn math_predicate_and_extremes_match_on_both_engines() {
    // `nan()`, `inf()`, and the predicates: a builtin that turned a NaN into
    // an error (or silently normalized it) would break these lines.
    assert_both_engines(
        "math_pred",
        r#"fn main() {
    println(is_nan(nan()));
    println(is_nan(0.0));
    println(is_inf(inf()));
    println(is_inf(-1.0));
    println(is_nan(sqrt(-1.0)));
    println(is_inf(exp(1000.0)));
    println(sign(nan()) == sign(nan()));
    return 0;
}
"#,
        "true\nfalse\ntrue\nfalse\ntrue\ntrue\nfalse\n",
    );
}

#[test]
fn clamp_and_float_or_match_on_both_engines() {
    assert_both_engines(
        "math_clamp_float_or",
        r#"fn main() {
    println(clamp(15.0, 0.0, 10.0));
    println(clamp(-15.0, 0.0, 10.0));
    println(clamp(5.0, 0.0, 10.0));
    println(clamp(-15, 0, 10));
    println(float_or("abc", 1.5));
    println(float_or("2.25", 1.5));
    println(float_or("", 0.5));
    println(float_or(" 7 ", 1.0));
    println(float_or(3, 1.0));
    return 0;
}
"#,
        "10.0\n0.0\n5.0\n0.0\n1.5\n2.25\n0.5\n7.0\n3.0\n",
    );
}

#[test]
fn nan_and_inf_constants_are_finite_safe() {
    // A bare `nan()`/`inf()` literal must print and compare without the host
    // panicking on a non-finite float.
    assert_both_engines(
        "math_consts",
        r#"fn main() {
    println(is_nan(nan()));
    println(is_inf(inf()));
    println(inf() > 1e308);
    println(nan() == nan());
    return 0;
}
"#,
        "true\ntrue\ntrue\nfalse\n",
    );
}

#[test]
fn scalar_math_arity_and_type_errors_are_clean() {
    // Wrong arity / wrong type must be a catchable Spid3r error, never a host
    // panic (the VM decodes native calls through the same table).
    let bad_arity = "fn main() { floor(1.0, 2.0); return 0; }";
    let bad_type = "fn main() { floor(\"x\"); return 0; }";
    let clamp_range = "fn main() { clamp(1.0, 10.0, 0.0); return 0; }";
    for (name, src, needle) in [
        ("math_arity", bad_arity, "floor expects 1 argument"),
        ("math_type", bad_type, "floor expects a number"),
        ("clamp_range", clamp_range, "not below or equal"),
    ] {
        for engine in ["tree", "vm"] {
            // run_src reports a non-zero exit as Err, so the diagnostic is
            // expected here: misuse must fail cleanly, never panic the host.
            let err = run_src(engine, name, src).expect_err("argument misuse must fail");
            assert!(
                err.contains(needle),
                "[{} {}] expected {:?}, got: {}",
                engine,
                name,
                needle,
                err
            );
        }
    }
}

// ---------------------------------------------------------------- crypto

#[test]
fn sha256_and_hmac_sha256_match_reference_vectors() {
    // FIPS 180-4 / RFC 2104 test vectors, checked against an independent
    // implementation. `sha256`/`hmac_sha256` share the package layer's
    // FIPS 180-4 code, so a drift in either one shows up here.
    assert_both_engines(
        "sha256_vectors",
        r#"fn main() {
    println(sha256(""));
    println(sha256("abc"));
    println(sha256(string("a").repeat(1000)));
    println(hmac_sha256("key", "The quick brown fox jumps over the lazy dog"));
    // A key longer than the 64-byte block must be pre-hashed, not rejected.
    println(hmac_sha256(string("K").repeat(200), "msg"));
    println(hmac_sha256("", ""));
    return 0;
}
"#,
        concat!(
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\n",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\n",
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3\n",
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8\n",
            "9b10789f99ca41174b211d7ef1b98d78053cfda1ba9cd12c6e4e459ed03bbc13\n",
            "b613679a0814d9ec772f95d778c35fc5ff1697c493715653c6c712144292c5ad\n",
        ),
    );
}

#[test]
fn sha256_hex_digest_is_lowercase_and_fixed_width() {
    // The digest must be exactly 64 lowercase hex characters: uppercase or a
    // padded/short form would break a manifest hash.
    assert_both_engines(
        "sha256_shape",
        r#"fn main() {
    let d = sha256("hello");
    println(len(d));
    println(d == d.lower());
    println(d == string("hello"));
    println(len(hmac_sha256("k", "m")));
    return 0;
}
"#,
        "64\ntrue\nfalse\n64\n",
    );
}

// ---------------------------------------------------------- exec_capture

/// Escape a Rust string into a Spid3r string literal body. Only `\`, `"` and
/// the three named escapes are meaningful in Spid3r, so everything else is
/// passed through verbatim.
fn spid3r_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

#[test]
fn exec_capture_pipes_stdin_and_collects_stdout() {
    // The child is the interpreter under test running a script that echoes
    // its stdin, so the test needs no OS-specific helper binary: stdin is
    // written, stdout is captured, and the exit code is reported. Brackets
    // mark the exact captured text so a stray trailing newline is visible.
    let child_script = std::env::temp_dir().join("spid3r_audit_echo_stdin.matrix");
    std::fs::write(
        &child_script,
        "fn main() {\n    let s = read_line();\n    print(\"got:\" + string(s));\n    return 0;\n}\n",
    )
    .unwrap();
    let bin = spid3r_string(bin().to_str().unwrap());
    let script = spid3r_string(child_script.to_str().unwrap());
    let src = format!(
        r#"fn main() {{
    let child = "{bin}";
    let r = exec_capture(child, ["run", "{script}"], "hello from the parent");
    if not r.is_ok() {{ println("SPAWN " + r.unwrap_err()); return 1; }}
    let m = r.unwrap();
    println(m["code"]);
    println("[" + m["stdout"] + "]");
    println("(" + m["stderr"] + ")");
    let empty = exec_capture(child, ["run", "{script}"], null);
    if not empty.is_ok() {{ println("SPAWN2 " + empty.unwrap_err()); return 1; }}
    let m2 = empty.unwrap();
    println(m2["code"]);
    println("[" + m2["stdout"] + "]");
    return 0;
}}
"#
    );
    assert_both_engines(
        "exec_capture_stdin",
        &src,
        "0\n[got:hello from the parent]\n()\n0\n[got:null]\n",
    );
}

#[test]
fn exec_capture_reports_child_exit_code_and_stderr() {
    // A missing script is a usage error, not a spawn failure: the child runs,
    // exits 2, and writes its diagnostic to stderr (never stdout). Both fields
    // of the result map have to be wired correctly for this to hold.
    let missing = std::env::temp_dir().join("spid3r_audit_missing_script.matrix");
    let _ = std::fs::remove_file(&missing);
    let bin = spid3r_string(bin().to_str().unwrap());
    let target = spid3r_string(missing.to_str().unwrap());
    let src = format!(
        r#"fn main() {{
    let r = exec_capture("{bin}", ["run", "{target}"], null);
    if not r.is_ok() {{ println("SPAWN " + r.unwrap_err()); return 1; }}
    let m = r.unwrap();
    println(m["code"]);
    println("[" + m["stdout"] + "]");
    println(m["stderr"].contains("is not a file"));
    return 0;
}}
"#
    );
    assert_both_engines("exec_capture_stderr", &src, "2\n[]\ntrue\n");
}

#[test]
fn exec_capture_reports_a_failed_spawn_as_an_error() {
    // Documented contract: a process that cannot be spawned yields
    // `err(msg)`, not a thrown runtime error.
    assert_both_engines(
        "exec_capture_spawn_err",
        r#"fn main() {
    let r = exec_capture("definitely-not-a-real-spid3r-binary-xyz", [], null);
    if not r.is_err() { return 1; }
    let msg = r.unwrap_err();
    if not msg.contains("definitely-not-a-real-spid3r-binary-xyz") { return 1; }
    println("spawn failure yields err");
    return 0;
}
"#,
        "spawn failure yields err\n",
    );
}

#[test]
fn exec_capture_arity_and_type_errors_are_clean() {
    for (name, src, needle) in [
        (
            "exec_arity",
            "fn main() { exec_capture(\"x\", list()); return 0; }",
            "exec_capture expects 3 arguments",
        ),
        (
            "exec_cmd_type",
            "fn main() { exec_capture(1, list(), null); return 0; }",
            "exec_capture expects a string",
        ),
        (
            "exec_argv_type",
            "fn main() { exec_capture(\"x\", \"not-a-list\", null); return 0; }",
            "expects a list of arguments",
        ),
        (
            "exec_stdin_type",
            "fn main() { exec_capture(\"x\", list(), 5); return 0; }",
            "expects a string or null for stdin",
        ),
    ] {
        for engine in ["tree", "vm"] {
            // run_src reports a non-zero exit as Err, so the diagnostic is
            // expected here: misuse must fail cleanly, never panic the host.
            let err = run_src(engine, name, src).expect_err("argument misuse must fail");
            assert!(
                err.contains(needle),
                "[{} {}] expected {:?}, got: {}",
                engine,
                name,
                needle,
                err
            );
        }
    }
}

// ------------------------------------------------ scientific float literals

#[test]
fn scientific_notation_float_literals_lex_as_single_floats() {
    // `1.5e3`, `1e-5` and `2E+4` must each be ONE float token: if the lexer
    // split `1.5e3` into `1.5` followed by the ident `e3`, this program would
    // fail to parse instead of printing 1501.0.
    assert_both_engines(
        "sci_notation",
        r#"fn main() {
    println(1.5e3 + 1.0);
    println(1e-5 * 100000.0);
    println(2E+4 / 4.0);
    println(0.5e1 + 5e0 + 1.0E2);
    let a = 1.5e3;
    let b = 2E-1;
    println(a * b);
    return 0;
}
"#,
        "1501.0\n1.0\n5000.0\n110.0\n300.0\n",
    );
}

#[test]
fn scientific_notation_does_not_swallow_identifiers() {
    // The exponent marker must be followed by a digit, so `1emit` stays the
    // int `1` plus the identifier `emit`. Without that lookahead the lexer
    // would consume `1emit` and fail to make a float of it.
    let src = "fn emit() { return 7; }\nfn main() { println(1emit()); return 0; }";
    for engine in ["tree", "vm"] {
        let err = run_src(engine, "sci_ident", src).expect_err("no operator before the call");
        assert!(
            err.contains("expected"),
            "[{}] expected a parse error, got: {}",
            engine,
            err
        );
    }
}

#[test]
fn overflowing_scientific_float_literal_is_a_clean_lexer_error() {
    // `1e400` overflows f64. It must be a lexer diagnostic naming the literal,
    // never an infinity, a host panic, or a silently truncated value.
    for engine in ["tree", "vm"] {
        let err = run_src(
            engine,
            "sci_overflow",
            "fn main() { println(1e400); return 0; }",
        )
        .expect_err("an overflowing float literal must be rejected");
        assert!(
            err.contains("out of f64 range"),
            "[{}] expected an out-of-range diagnostic, got: {}",
            engine,
            err
        );
        assert!(
            err.contains("1e400"),
            "[{}] the diagnostic should name the offending literal, got: {}",
            engine,
            err
        );
    }
}

// -------------------------------------------------- matrix indexing docs

#[test]
fn matrix_indexing_is_flat_row_major_and_2d_uses_get_set() {
    // Pins the documented contract stated in docs/DATA_STRUCTURES.md and
    // README.md: `m[i]` is a FLAT row-major cell index answering a float, and
    // 2-D addressing goes through `get`/`set`.
    assert_both_engines(
        "matrix_indexing",
        r#"fn main() {
    let mx = matrix(2, 3, 0.0);
    mx[0] = 1.0;
    mx[1] = 2.0;
    mx[2] = 3.0;
    mx[3] = 4.0;
    println(mx[3]);
    println(mx.get(1, 0));
    println(mx.get(0, 0));
    mx.set(1, 2, 7.5);
    println(mx[5]);
    println(len(mx));
    println(mx.rows());
    println(mx.cols());
    println(mx.row(0));
    println(mx.col(0));
    println(mx.get(1, 0) == mx[1 * mx.cols() + 0]);
    return 0;
}
"#,
        "4.0\n4.0\n1.0\n7.5\n6\n2\n3\n[1.0, 2.0, 3.0]\n[1.0, 4.0]\ntrue\n",
    );
}

#[test]
fn matrix_flat_index_out_of_bounds_throws() {
    // The flat buffer has rows*cols cells, so index 6 on a 2x3 matrix is out
    // of range even though 6 is twice its column count.
    let src = r#"fn main() {
    let mx = matrix(2, 3, 0.0);
    println(mx[6]);
    return 0;
}
"#;
    for engine in ["tree", "vm"] {
        let err = run_src(engine, "matrix_oob", src).expect_err("index 6 is out of bounds");
        assert!(
            err.contains("out of bounds"),
            "[{}] expected an out-of-bounds error, got: {}",
            engine,
            err
        );
    }
}

// ===========================================================================
// 2026-10-20: comparator sorting & float-precision formatting round.
// Every program below must produce the same stdout on tree and on the VM.
// ===========================================================================

#[test]
fn sort_by_accepts_bool_and_numeric_comparators() {
    // `sort_by` sorts in place; `sorted_by` returns a new list and leaves the
    // receiver alone. Both accept a bool comparator (`true` means `a < b`)
    // and a 3-way numeric one.
    assert_both_engines(
        "sort_by_kinds",
        r#"fn main() {
    let xs = list(3, 1, 2, 1);
    xs.sort_by(fn(a, b) { return a < b; });
    println(xs);
    let ys = list(5, 1, 4, 2);
    ys.sorted_by(fn(a, b) { return b - a; });
    println(ys);
    let zs = ys.sorted_by(fn(a, b) { return a < b; });
    println(zs);
    let ws = list(3, 1, 2);
    println(ws.sorted_by(fn(a, b) { return float(b) - float(a); }));
    println(ws);
    let vs = list();
    vs.sort_by(fn(a, b) { return a < b; });
    println(vs);
    let one = list(7);
    one.sort_by(fn(a, b) { return a < b; });
    println(one);
    return 0;
}
"#,
        "[1, 1, 2, 3]\n[5, 1, 4, 2]\n[1, 2, 4, 5]\n[3, 2, 1]\n[3, 1, 2]\n[]\n[7]\n",
    );
}

#[test]
fn sort_by_on_lists_of_maps_sorts_by_field() {
    // The comparator sees whole elements, so a list of maps sorts by any
    // expression over them — including a compound (length, then value) key.
    assert_both_engines(
        "sort_by_maps",
        r#"fn main() {
    let people = list(
        map("name", "carol", "age", 30),
        map("name", "alice", "age", 25),
        map("name", "bob", "age", 35)
    );
    people.sort_by(fn(a, b) { return a["age"] < b["age"]; });
    println(people[0]["name"] + " " + people[1]["name"] + " " + people[2]["name"]);
    let words = list("pear", "fig", "banana", "fig");
    println(words.sorted_by(fn(a, b) { return len(a) < len(b) or (len(a) == len(b) and a < b); }));
    return 0;
}
"#,
        "alice carol bob\n[fig, fig, pear, banana]\n",
    );
}

#[test]
fn sort_by_is_stable_for_equal_elements() {
    // A bool comparator can only say "a is less than b", so a `false` alone
    // cannot distinguish "greater" from "equal". Was: reading `false` as
    // "greater" reversed every equal group (this printed dbca instead of
    // bdac, and reversed the whole list for an always-false comparator). The
    // implementation asks the mirrored question to recover equality, so the
    // input order survives inside an equal group.
    assert_both_engines(
        "sort_by_stable",
        r#"fn main() {
    let pairs = list(list(1, "a"), list(0, "b"), list(1, "c"), list(0, "d"));
    pairs.sort_by(fn(x, y) { return x[0] < y[0]; });
    let out = "";
    for p in pairs { out = out + p[1]; }
    println(out);

    let big = list();
    for i in list(1, 0, 1, 0, 1, 0, 0, 1) {
        big.push(list(i, string(i)));
    }
    big.sort_by(fn(x, y) { return x[0] < y[0]; });
    let seq = "";
    for p in big { seq = seq + p[1]; }
    println(seq);

    // Comparators that describe no order at all must not scramble the list.
    let same = list(1, 2, 3, 4, 5);
    same.sort_by(fn(a, b) { return false; });
    println(same);
    let same2 = list(1, 2, 3, 4, 5);
    same2.sort_by(fn(a, b) { return true; });
    println(same2);
    return 0;
}
"#,
        "bdac\n00001111\n[1, 2, 3, 4, 5]\n[1, 2, 3, 4, 5]\n",
    );
}

#[test]
fn argsort_returns_the_ascending_index_permutation() {
    // `argsort()[i]` is the ORIGINAL position of the element that belongs at
    // position i — a stable argsort of numbers and of strings, plus the natural
    // order `list.sort()` uses (so `xs.argsort()` agrees with `xs.sort()`).
    assert_both_engines(
        "argsort_basic",
        r#"fn main() {
    println(list(3, 1, 2).argsort());
    println(list(1, 0, 1, 0).argsort());
    println(list("pear", "fig", "banana").argsort());
    println(list().argsort());
    println(list(42).argsort());
    println(list(2.5, -1.0, 2.5, 0.0).argsort());
    // Cross-check against sort(): applying the permutation must equal sort().
    let xs = list(5, 2, 9, 2, 1);
    let perm = xs.argsort();
    let by_perm = list();
    for i in perm { by_perm.push(xs[i]); }
    let sorted = xs.clone();
    sorted.sort();
    println(by_perm == sorted);
    return 0;
}
"#,
        "[1, 2, 0]\n[1, 3, 0, 2]\n[2, 1, 0]\n[]\n[0]\n[1, 3, 0, 2]\ntrue\n",
    );
}

#[test]
fn sort_and_argsort_agree_with_natural_order() {
    // `sort`/`sorted` already existed; `argsort` must order the same way.
    assert_both_engines(
        "argsort_natural",
        r#"fn main() {
    let a = list(4, -2, 7, 0, 4);
    let b = a.clone();
    a.sort();
    let c = list();
    for i in b.argsort() { c.push(b[i]); }
    println(a == c);
    println(c);
    return 0;
}
"#,
        "true\n[-2, 0, 4, 4, 7]\n",
    );
}

#[test]
fn sort_by_propagates_a_comparator_throw() {
    // A comparator that throws must surface as a catchable error carrying the
    // THROWN value, and the list must be left untouched. This also covers the
    // VM bug where a throw inside any callback unwound past the `call_value_sync`
    // frame boundary and panicked the host on the next `Return` (Invariant #3:
    // user code must never panic the host).
    assert_both_engines(
        "sort_by_throw",
        r#"fn main() {
    let xs = list(3, 1, 2);
    try {
        xs.sort_by(fn(a, b) { if a == 1 { throw "comparator refused"; } return a < b; });
        println("NO ERROR");
    } catch (e) {
        println("caught: " + e);
    }
    println(xs);

    // The same path through the pre-existing higher-order methods.
    try {
        let r = list(1, 2).map(fn(x) { if x == 1 { throw "map boom"; } return x; });
        println(r);
    } catch (e) {
        println("caught: " + e);
    }
    return 0;
}
"#,
        "caught: comparator refused\n[3, 1, 2]\ncaught: map boom\n",
    );
}

#[test]
fn sort_by_rejects_a_comparator_with_a_bad_return_type() {
    // Only bool / int / float answers mean anything; a comparator returning a
    // string is a clean, catchable error (not a panic, and not silently
    // treated as "equal").
    assert_both_engines(
        "sort_by_badtype",
        r#"fn main() {
    let xs = list(3, 1, 2);
    try {
        xs.sort_by(fn(a, b) { return string(a); });
        println("NO ERROR");
    } catch (e) {
        println(e);
    }
    println(xs);
    // Arity: exactly one comparator argument.
    let ys = list(1, 2);
    try {
        ys.sort_by(fn(a, b) { return a < b; }, 1);
    } catch (e) {
        println(e);
    }
    try {
        ys.sorted_by();
    } catch (e) {
        println(e);
    }
    // Not a function at all.
    try {
        ys.sort_by(5);
    } catch (e) {
        println(e);
    }
    return 0;
}
"#,
        concat!(
            "sort_by: comparator must return a bool, int, or float, found string\n",
            "[3, 1, 2]\n",
            "sort_by expects 1 argument(s), got 2\n",
            "sorted_by expects 1 argument(s), got 0\n",
            "sort_by expects a function, found int\n",
        ),
    );
}

#[test]
fn sort_by_does_not_deadlock_on_a_self_referential_list() {
    // The list contains itself, and the comparator reaches back into it
    // (len / index / push all re-lock the same container). Invariant #3: no
    // collection mutex may be held across a callback, or this deadlocks.
    // Sorting a permutation of a snapshot keeps the lock out of the way.
    assert_both_engines(
        "sort_by_selfref",
        r#"fn main() {
    let xs = list(3, 1, 2);
    xs.push(xs);
    xs.sort_by(fn(a, b) {
        let av = a;
        let bv = b;
        if type_of(a) == "list" and len(a) > 0 { av = a[0]; }
        if type_of(b) == "list" and len(b) > 0 { bv = b[0]; }
        return av < bv;
    });
    println(len(xs));
    println(xs[0]);
    // The self-reference sorts last (its key is its own first cell, 3), and
    // the engines agree on the cycle-safe recursive display.
    println(xs);
    return 0;
}
"#,
        "4\n1\n[1, 2, 3, [...]]\n",
    );
}

#[test]
fn sort_by_survives_a_comparator_that_mutates_the_receiver() {
    // The comparator pops from the list it is sorting. No lock is held while
    // it runs, so the mutation completes without deadlocking; the write-back
    // happens only after the last comparator call, so the outcome is the
    // sorted snapshot either way — deterministic, never a panic.
    assert_both_engines(
        "sort_by_mutating",
        r#"fn main() {
    let ys = list(5, 4, 3, 2, 1);
    ys.sort_by(fn(a, b) { if len(ys) > 0 { ys.pop(); } return a < b; });
    println(len(ys));
    // `clear()` during the comparator is overwritten by the write-back: the
    // sorted snapshot is what the receiver ends up holding, so a comparator
    // that mutates the list cannot change the outcome.
    let zs = list(3, 1, 2);
    zs.sort_by(fn(a, b) { zs.clear(); return a < b; });
    println(len(zs));
    return 0;
}
"#,
        "5\n3\n",
    );
}

#[test]
fn string_format_precision_renders_fixed_decimals() {
    // `{:.N}` pins N fractional digits; `{}` behavior is unchanged.
    assert_both_engines(
        "fmt_precision",
        r#"fn main() {
    println("{:.2}".format(88.6875));
    println("{:.0}".format(2.5));
    println("{:.0}".format(3.5));
    println("{:.3}".format(1.0 / 3.0));
    println("{:.15}".format(1.0 / 3.0));
    println("{:.0}".format(5));
    println("{:.2}".format(-1.0));
    println("[{:.2}]".format(1.0));
    println("[{:.2}]".format(99.5));
    println("{:.1}".format(0.0));
    println("{:.6}".format(pow(2.0, 0.5)));
    // {} and {{ }} escapes keep their old meaning
    println("a={} b={}".format("x", 1));
    println("{} {} {}".format(1, 2.5, "s"));
    println("{{{}}}".format(7));
    println("no args".format());
    println("{}".format(list(1, 2)));
    println("{}{}{}".format(1, 2, 3));
    return 0;
}
"#,
        concat!(
            "88.69\n2\n4\n0.333\n0.333333333333333\n5\n-1.00\n[1.00]\n[99.50]\n0.0\n1.414214\n",
            "a=x b=1\n1 2.5 s\n{7}\nno args\n[1, 2]\n123\n",
        ),
    );
}

#[test]
fn string_format_rejects_bad_precision_specs() {
    for (name, src, needle) in [
        (
            "fmt_toobig",
            "fn main() { println(\"{:.16}\".format(1.0)); return 0; }",
            "above the maximum",
        ),
        (
            "fmt_nodigit",
            "fn main() { println(\"{:.}\".format(1.0)); return 0; }",
            "not a precision",
        ),
        (
            "fmt_alpha",
            "fn main() { println(\"{:.2a}\".format(1.0)); return 0; }",
            "not a precision",
        ),
        (
            "fmt_colon",
            "fn main() { println(\"{:}\".format(1.0)); return 0; }",
            "not a valid placeholder",
        ),
        (
            "fmt_baretype",
            "fn main() { println(\"{:.2}\".format(\"s\")); return 0; }",
            "expects a number, found string",
        ),
        (
            "fmt_listtype",
            "fn main() { println(\"{:.2}\".format(list())); return 0; }",
            "expects a number, found list",
        ),
        (
            "fmt_opttype",
            "fn main() { println(\"{:.2}\".format(none)); return 0; }",
            "expects a number, found option",
        ),
        (
            "fmt_fewargs",
            "fn main() { println(\"{:.2}\".format()); return 0; }",
            "more placeholders than arguments",
        ),
        (
            "fmt_manyargs",
            "fn main() { println(\"{}\".format(1, 2)); return 0; }",
            "more arguments than placeholders",
        ),
    ] {
        for engine in ["tree", "vm"] {
            let err = run_src(engine, name, src).expect_err("bad precision must be rejected");
            assert!(
                err.contains(needle),
                "[{} {}] expected {:?}, got: {}",
                engine,
                name,
                needle,
                err
            );
        }
    }
}

#[test]
fn throw_inside_any_callback_is_caught_not_a_panic() {
    // 2026-10-20: a `throw` inside a callback unwound past the
    // `call_value_sync` frame boundary on the VM, which popped the frame stack
    // below `stop` and then PANICKED the host on the next `Return`
    // (Invariant #3: user code must never panic the host). The naive case is
    // worth pinning separately from sort_by: it reproduces with `map` alone.
    for engine in ["tree", "vm"] {
        let src = r#"fn main() {
    try {
        let r = list(1, 2, 3).map(fn(x) {
            if x == 2 { throw "boom in map"; }
            return x * 2;
        });
        println(r);
    } catch (e) {
        println("caught: " + e);
    }
    // Nested: a second try after the failed callback still works.
    try {
        throw "outer";
    } catch (e2) {
        println("outer caught: " + e2);
    }
    return 0;
}
"#;
        let out = run_src(engine, "throw_in_map", src)
            .unwrap_or_else(|e| panic!("[{}] throw_in_map run failed:/n{}", engine, e));
        assert_eq!(
            out, "caught: boom in map\nouter caught: outer\n",
            "[{}] engine output",
            engine
        );
    }
}

// ------------------------------------------------------------- vector & matrix

#[test]
fn vector_differential_all_three_engines() {
    assert_three_engines(
        "vector_diff",
        r#"fn main() {
    let v = vector([1.0, 2.0, 3.0, 4.0]);
    println(v.len());
    println(v[0]);
    println(v[-1]);
    v[-1] = 10.0;
    println(v[3]);
    let s = 0.0;
    for x in v {
        s = s + x;
    }
    println(s);
    let sl = v.slice(1, 3);
    println(sl);
    let v2 = vector([2.0, 2.0, 2.0, 2.0]);
    println(v.add(v2));
    println(v.sub(v2));
    println(v.mul(2.0));
    println(v.div(2.0));
    println(v.sum());
    println(v.mean());
    println(v.min());
    println(v.max());
    println(v.argmin());
    println(v.argmax());
    println(v.dot(v2));
    let v3 = vector([3.0, 4.0]);
    println(v3.norm());
    println(v3.cumsum());
    println(v.diff());
    let u = vector([9.0, 3.0, 7.0, 1.0]);
    println(u.argsort());
    u.sort();
    println(u);
    return 0;
}
"#,
        "4\n1.0\n4.0\n10.0\n16.0\nvector[2.0, 3.0]\nvector[3.0, 4.0, 5.0, 12.0]\nvector[-1.0, 0.0, 1.0, 8.0]\nvector[2.0, 4.0, 6.0, 20.0]\nvector[0.5, 1.0, 1.5, 5.0]\n16.0\n4.0\n1.0\n10.0\n0\n3\n32.0\n5.0\nvector[3.0, 7.0]\nvector[1.0, 1.0, 7.0]\n[3, 1, 2, 0]\nvector[1.0, 3.0, 7.0, 9.0]\n",
    );
}

#[test]
fn matrix_algebra_differential_all_three_engines() {
    assert_three_engines(
        "matrix_diff",
        r#"fn main() {
    let m = matrix_from_list([[4.0, 7.0], [2.0, 6.0]]);
    println(m.rows());
    println(m.cols());
    println(m.transpose());
    println(m.scale(2.0));
    let m2 = matrix([[1.0, 1.0], [1.0, 1.0]]);
    println(m.sub(m2));
    println(m.hadamard(m2));
    println(m.trace());
    println(m.sum(null));
    println(m.sum(0));
    println(m.sum(1));
    println(m.mean(null));
    println(m.mean(0));
    println(m.mean(1));
    println(m.det());

    // Inverse check: m * inv(m) == I
    let inv = m.inverse();
    let ident = m.mul(inv);
    let ok_inv = (abs(ident.get(0, 0) - 1.0) < 1e-9) and
                 (abs(ident.get(0, 1)) < 1e-9) and
                 (abs(ident.get(1, 0)) < 1e-9) and
                 (abs(ident.get(1, 1) - 1.0) < 1e-9);
    println(ok_inv);

    // Solve check: m * x = b => x
    let b = vector([18.0, 14.0]);
    let x = m.solve(b);
    let ok_solve = (abs(x[0] - 1.0) < 1e-9) and (abs(x[1] - 2.0) < 1e-9);
    println(ok_solve);

    // Solve with matrix B:
    let bm = matrix([[18.0], [14.0]]);
    let xm = m.solve(bm);
    let ok_solve_m = (abs(xm.get(0, 0) - 1.0) < 1e-9) and (abs(xm.get(1, 0) - 2.0) < 1e-9);
    println(ok_solve_m);

    // Symmetric Eigenvalues:
    let s = matrix([[2.0, 1.0], [1.0, 2.0]]);
    let res = s.eigen_sym();
    let vals = res["values"];
    let vecs = res["vectors"];
    let ok_eig = (abs(vals[0] - 1.0) < 1e-9) and (abs(vals[1] - 3.0) < 1e-9);
    println(ok_eig);
    let vt = vecs.transpose();
    let v_ident = vt.mul(vecs);
    let ok_ortho = (abs(v_ident.get(0, 0) - 1.0) < 1e-9) and
                   (abs(v_ident.get(1, 1) - 1.0) < 1e-9) and
                   (abs(v_ident.get(0, 1)) < 1e-9) and
                   (abs(v_ident.get(1, 0)) < 1e-9);
    println(ok_ortho);

    return 0;
}
"#,
        "2\n2\nmatrix[[4.0, 2.0], [7.0, 6.0]]\nmatrix[[8.0, 14.0], [4.0, 12.0]]\nmatrix[[3.0, 6.0], [1.0, 5.0]]\nmatrix[[4.0, 7.0], [2.0, 6.0]]\n10.0\n19.0\nvector[6.0, 13.0]\nvector[11.0, 8.0]\n4.75\nvector[3.0, 6.5]\nvector[5.5, 4.0]\n10.0\ntrue\ntrue\ntrue\ntrue\ntrue\n",
    );
}

#[test]
fn matrix_singular_differential_catch() {
    assert_both_engines(
        "singular_catch",
        r#"fn main() {
    let m = matrix([[1.0, 2.0], [2.0, 4.0]]);
    try {
        let inv = m.inverse();
        println("fail: did not throw");
    } catch (e) {
        println("caught inv: " + e);
    }
    try {
        let x = m.solve(vector([1.0, 2.0]));
        println("fail: did not throw");
    } catch (e2) {
        println("caught solve: " + e2);
    }
    return 0;
}
"#,
        "caught inv: matrix is singular\ncaught solve: matrix is singular\n",
    );
}

#[test]
fn bytes_differential_all_three_engines() {
    assert_three_engines(
        "bytes_diff",
        r#"fn main() {
    let b = bytes("hello");
    println(b.len());
    println(b[0]);
    println(b[-1]);
    b[0] = 72;
    println(b.to_string().unwrap());
    let hex = b.to_hex();
    println(hex);
    let from_h = bytes().from_hex(hex);
    println(from_h == b);
    let b64 = b.to_base64();
    println(b64);
    let from_b = bytes().from_base64(b64);
    println(from_b == b);
    let sl = b.slice(1, 4);
    println(sl.to_string().unwrap());
    let list_b = b.to_list();
    println(list_b.len());
    return 0;
}
"#,
        "5\n104\n111\nHello\n48656c6c6f\ntrue\nSGVsbG8=\ntrue\nell\n5\n",
    );
}

#[test]
fn npy_roundtrip_differential_all_three_engines() {
    assert_three_engines(
        "npy_diff",
        r#"fn main() {
    let v = vector([10.5, 20.25, 30.125]);
    v.save_npy("target/difftest_vec.npy").unwrap();
    let v2 = load_npy("target/difftest_vec.npy").unwrap();
    println(v == v2);

    let m = matrix([[1.0, 2.5], [3.25, 4.125]]);
    m.save_npy("target/difftest_mat.npy").unwrap();
    let m2 = load_npy("target/difftest_mat.npy").unwrap();
    println(m == m2);

    return 0;
}
"#,
        "true\ntrue\n",
    );
}

#[test]
fn csv_differential_all_three_engines() {
    assert_three_engines(
        "csv_diff",
        r#"fn main() {
    let text = "name,age,active,score\n\"Doe, John\",35,true,98.5\nJane,28,false,NA\n";
    let res = parse_csv(text, null).unwrap();
    let h = res["headers"];
    let rows = res["rows"];
    println(h.len());
    println(rows.len());
    println(rows[0][0]);
    println(rows[0][1]);
    println(rows[0][2]);
    println(rows[0][3]);
    println(rows[1][2]);
    println(rows[1][3] == null);
    return 0;
}
"#,
        "4\n2\nDoe, John\n35\ntrue\n98.5\nfalse\ntrue\n",
    );
}

#[test]
fn regex_differential_all_three_engines() {
    assert_three_engines(
        "regex_diff",
        r#"fn main() {
    println(regex_match("\\d+", "abc123xyz"));
    println(regex_match("^\\d+$", "abc123xyz"));
    println(regex_match("^\\d+$", "987654"));

    let f = regex_find("[a-z]+", "123 orange 456");
    println(f.unwrap());

    let all = regex_find_all("\\d+", "a10 b20 c30");
    println(all.len());
    println(all[0]);
    println(all[1]);
    println(all[2]);

    let rep = regex_replace("\\d+", "num1_num2_num3", "X");
    println(rep);
    return 0;
}
"#,
        "true\nfalse\ntrue\norange\n3\n10\n20\n30\nnumX_numX_numX\n",
    );
}

#[test]
fn datetime_differential_all_three_engines() {
    assert_three_engines(
        "datetime_diff",
        r#"fn main() {
    let p = datetime_parts(0);
    println(p["year"]);
    println(p["month"]);
    println(p["day"]);
    println(p["hour"]);
    println(p["minute"]);
    println(p["second"]);
    println(p["weekday"]);

    let ts = datetime_from_parts(2026, 10, 20, 16, 45, 30);
    let p2 = datetime_parts(ts);
    println(p2["year"] == 2026 and p2["month"] == 10 and p2["day"] == 20);
    println(p2["hour"] == 16 and p2["minute"] == 45 and p2["second"] == 30);

    let fmt = format_datetime(0, "%Y-%m-%d %H:%M:%S");
    println(fmt);
    return 0;
}
"#,
        "1970\n1\n1\n0\n0\n0\n4\ntrue\ntrue\n1970-01-01 00:00:00\n",
    );
}

#[test]
fn callable_map_fields_differential_both_engines() {
    assert_both_engines(
        "callable_map_fields",
        r#"fn add(a, b) {
    return a + b;
}

fn main() {
    let m = map(
        "compute", add,
        "mul", fn(x, y) { return x * y; },
        "val", 42
    );
    println(m.compute(3, 4));
    println(m.mul(5, 6));
    println(m.val);
    try {
        m.val(1);
    } catch (e) {
        println("not callable caught");
    }
    try {
        m.nonexistent(1);
    } catch (e) {
        println("missing method caught");
    }
    return 0;
}
"#,
        "7\n30\n42\nnot callable caught\nmissing method caught\n",
    );
}

#[test]
fn csv_edge_cases_differential_both_engines() {
    assert_both_engines(
        "csv_edge_cases",
        r#"fn main() {
    let malformed = "name,age\n\"Alice,30\n";
    let r1 = parse_csv(malformed, null);
    println(r1.is_err());
    
    let text = "col1,col2,col3,col4\r\n10,NA,true,\r\n\r\n20,null,NULL,\r\n";
    let r2 = parse_csv(text, null).unwrap();
    let rows = r2["rows"];
    println(rows.len());
    println(rows[0][0]);
    println(rows[0][1] == null);
    println(rows[0][2]);
    println(rows[0][3] == null);
    println(rows[1][0]);
    println(rows[1][1] == null);
    println(rows[1][2] == null);
    println(rows[1][3] == null);
    return 0;
}
"#,
        "true\n2\n10\ntrue\ntrue\ntrue\n20\ntrue\ntrue\ntrue\n",
    );
}

#[test]
fn regex_invalid_patterns_differential_both_engines() {
    assert_both_engines(
        "regex_invalid_patterns",
        r#"fn main() {
    try {
        regex_match("[abc", "a");
        println("fail1");
    } catch (e) {
        println("caught unclosed bracket");
    }

    try {
        regex_find("(abc", "abc");
        println("fail2");
    } catch (e) {
        println("caught unclosed paren");
    }

    try {
        regex_find_all("+abc", "abc");
        println("fail3");
    } catch (e) {
        println("caught stray quantifier");
    }

    try {
        regex_replace("\\", "abc", "x");
        println("fail4");
    } catch (e) {
        println("caught trailing backslash");
    }
    return 0;
}
"#,
        "caught unclosed bracket\ncaught unclosed paren\ncaught stray quantifier\ncaught trailing backslash\n",
    );
}

#[test]
fn datetime_edge_cases_differential_both_engines() {
    assert_both_engines(
        "datetime_edge_cases",
        r#"fn main() {
    let p_neg = datetime_parts(-86400);
    println(p_neg["year"]);
    println(p_neg["month"]);
    println(p_neg["day"]);
    println(p_neg["hour"]);
    println(p_neg["minute"]);
    println(p_neg["second"]);
    println(p_neg["weekday"]);

    let ts_leap = datetime_from_parts(2024, 2, 29, 12, 0, 0);
    let p_leap = datetime_parts(ts_leap);
    println(p_leap["year"]);
    println(p_leap["month"]);
    println(p_leap["day"]);

    let ts_2000 = datetime_from_parts(2000, 2, 29, 0, 0, 0);
    let p_2000 = datetime_parts(ts_2000);
    println(p_2000["day"]);

    try {
        datetime_from_parts(2024, 13, 1, 0, 0, 0);
        println("fail month");
    } catch (e) {
        println("caught invalid month");
    }
    try {
        datetime_from_parts(2024, 1, 32, 0, 0, 0);
        println("fail day");
    } catch (e) {
        println("caught invalid day");
    }
    try {
        datetime_from_parts(2024, 1, 1, 24, 0, 0);
        println("fail hour");
    } catch (e) {
        println("caught invalid hour");
    }
    return 0;
}
"#,
        "1969\n12\n31\n0\n0\n0\n3\n2024\n2\n29\n29\ncaught invalid month\ncaught invalid day\ncaught invalid hour\n",
    );
}

#[test]
fn phase3_collections_and_linear_algebra_edge_cases() {
    assert_both_engines(
        "phase3_edge_cases",
        r#"fn main() {
    println("{:.2}".format(nan()));
    println("{:.2}".format(inf()));
    println("{:.2}".format(-inf()));
    println("{:.2}".format(-42.5));

    let v0 = vector([]);
    println(v0.sum());
    try { v0.mean(); println("fail mean"); } catch (e) { println("caught empty mean"); }
    try { v0.min(); println("fail min"); } catch (e) { println("caught empty min"); }
    try { v0.max(); println("fail max"); } catch (e) { println("caught empty max"); }
    try { v0.argmin(); println("fail argmin"); } catch (e) { println("caught empty argmin"); }
    try { v0.argmax(); println("fail argmax"); } catch (e) { println("caught empty argmax"); }

    let v1 = vector([1.0, 2.0]);
    let v2 = vector([1.0]);
    try { v1.add(v2); println("fail add"); } catch (e) { println("caught add mismatch"); }
    try { v1.dot(v2); println("fail dot"); } catch (e) { println("caught dot mismatch"); }
    try { v1.div(0.0); println("fail div"); } catch (e) { println("caught div zero"); }

    let rect = matrix([[1.0, 2.0, 3.0], [4.0, 5.0, 6.0]]);
    try { rect.inverse(); println("fail inv"); } catch (e) { println("caught non-square inv"); }
    try { rect.det(); println("fail det"); } catch (e) { println("caught non-square det"); }
    try { rect.trace(); println("fail trace"); } catch (e) { println("caught non-square trace"); }
    try { rect.eigen_sym(); println("fail eigen"); } catch (e) { println("caught non-square eigen"); }

    let a3 = matrix([[2.0, 1.0, -1.0], [-3.0, -1.0, 2.0], [-2.0, 1.0, 2.0]]);
    let b3 = vector([1.0, 1.0, 6.0]);
    let x3 = a3.solve(b3);
    println(abs(x3[0] - 1.0) < 1e-9);
    println(abs(x3[1] - 2.0) < 1e-9);
    println(abs(x3[2] - 3.0) < 1e-9);

    write_file("target/corrupt.npy", "not_a_valid_npy_file");
    let load_res = load_npy("target/corrupt.npy");
    println(load_res.is_err());

    return 0;
}
"#,
        concat!(
            "NaN\n",
            "inf\n",
            "-inf\n",
            "-42.50\n",
            "0.0\n",
            "caught empty mean\n",
            "caught empty min\n",
            "caught empty max\n",
            "caught empty argmin\n",
            "caught empty argmax\n",
            "caught add mismatch\n",
            "caught dot mismatch\n",
            "caught div zero\n",
            "caught non-square inv\n",
            "caught non-square det\n",
            "caught non-square trace\n",
            "caught non-square eigen\n",
            "true\n",
            "true\n",
            "true\n",
            "true\n",
        ),
    );
}

// ---------------------------------------------------------------------------
// 2026-10-21 — VM optimizer: static-condition `elif` chains were mis-folded.
//
// The branch fold turned `[False][JumpIfFalse -> A]` into `[Jump -> A]`, then a
// later pass removed the `[True][JumpIfFalse]` pair that lived at A (the elif
// condition) without noticing A had become a live jump target. The dead-code
// pass ignored the dangling target, marked the elif arm unreachable, deleted
// it, and the jump forward-filled onto the `else` arm. On the VM,
// `if (false) {X} elif (true) {Y} else {Z}` executed Z (or nothing without an
// else); the tree engine was correct.
// ---------------------------------------------------------------------------

#[test]
fn opt_static_elif_with_else_takes_elif_arm() {
    assert_both_engines(
        "opt_elif_else",
        r#"fn main() {
    if (false) { println("no"); } elif (true) { println("yes"); } else { println("else"); }
    return 0;
}
"#,
        "yes\n",
    );
}

#[test]
fn opt_static_elif_without_else_takes_elif_arm() {
    assert_both_engines(
        "opt_elif_noelse",
        r#"fn main() {
    if (false) { println("no"); } elif (true) { println("yes"); }
    println("after");
    return 0;
}
"#,
        "yes\nafter\n",
    );
}

#[test]
fn opt_folded_comparison_conditions_in_elif_chain() {
    assert_both_engines(
        "opt_elif_cmp",
        r#"fn main() {
    if (1 > 2) { println("a"); } elif (1 < 2) { println("b"); } else { println("c"); }
    if ("a" == "a") { println("A"); } elif (true) { println("B"); }
    if (false) { println("x"); } elif (2 + 2 == 4) { println("Y"); } elif (true) { println("t"); }
    return 0;
}
"#,
        "b\nA\nY\n",
    );
}

#[test]
fn opt_static_true_while_still_terminates() {
    // `while (true)` folds away its condition; the loop body stays reachable
    // through the loop back-edge and `break` still exits.
    assert_both_engines(
        "opt_while_true",
        r#"fn main() {
    let i = 0;
    while (true) { i += 1; if (i > 3) { break; } }
    println(i);
    return 0;
}
"#,
        "4\n",
    );
}

#[test]
fn opt_dynamic_if_chain_unaffected() {
    assert_both_engines(
        "opt_dyn_if",
        r#"fn main() {
    let n = 2;
    if (n == 1) { println("one"); } elif (n == 2) { println("two"); } else { println("other"); }
    println("done");
    return 0;
}
"#,
        "two\ndone\n",
    );
}

#[test]
fn eprint_reaches_stderr_not_stdout() {
    // `eprint(x)` is documented as "print to standard error", but the native
    // shared `emit_output` with `print`/`println`, so it landed on stdout and
    // polluted the captured output of anything that diffed streams. Run both
    // engines and assert the split: stdout must carry only `println`, stderr
    // only `eprint`.
    let src = r#"fn main() {
    println("out-line");
    eprint("err-line");
    return 0;
}
"#;
    for engine in ["tree", "vm"] {
        let path = std::env::temp_dir().join(format!("spid3r_audit_eprint_{}.matrix", engine));
        std::fs::write(&path, src).expect("write");
        let o = Command::new(bin())
            .args(["run", "--engine", engine, path.to_str().unwrap()])
            .output()
            .expect("spawn");
        let stdout = String::from_utf8_lossy(&o.stdout).to_string();
        let stderr = String::from_utf8_lossy(&o.stderr).to_string();
        assert_eq!(stdout, "out-line\n", "[{}] stdout", engine);
        assert_eq!(stderr, "err-line", "[{}] stderr", engine);
    }
}

// ===========================================================================
// 2026-10-25: Comprehensive Audit Regressions (SPID3R-2026-001 .. 013)
// ===========================================================================

#[test]
fn spid3r_2026_001_vm_getlocal_mul_constant_overflow_raises_clean_error() {
    assert_both_engines(
        "spid3r_2026_001_mul_overflow",
        r#"fn main() {
    let sentinel = "intact";
    try {
        let x = 9223372036854775807;
        let y = x * 2;
        println("ERROR: did not throw: " + string(y));
    } catch (e) {
        println("caught overflow: " + string(e.contains("integer overflow")));
    }
    println(sentinel);
    return 0;
}
"#,
        "caught overflow: true\nintact\n",
    );
}

#[test]
fn spid3r_2026_002_vm_pending_str_invalidation_and_finally_return() {
    assert_both_engines(
        "spid3r_2026_002_pending_str",
        r#"fn helper() {
    return "from_fn";
}

fn return_from_try_with_finally() {
    let s = "hello";
    try {
        s = s + "_world";
        return s;
    } finally {
        println("finally:" + s);
    }
}

fn main() {
    // Case 1: GetLocal + Constant + Add + SetLocal overwriting pending_str slot
    let s1 = "a";
    s1 = s1 + "b";
    s1 = "x" + "y";
    println(s1);

    // Case 2: GetLocal + GetLocal + Add + SetLocal overwriting pending_str slot
    let s2 = "a";
    let t = "x";
    s2 = s2 + "b";
    s2 = t + "y";
    println(s2);

    // Case 3: Call + SetLocal overwriting pending_str slot
    let s3 = "a";
    s3 = s3 + "b";
    s3 = helper();
    println(s3);

    // Case 4: Return inside try with finally must flush pending_str before finally
    let r = return_from_try_with_finally();
    println("ret:" + r);
    return 0;
}
"#,
        "xy\nxy\nfrom_fn\nfinally:hello_world\nret:hello_world\n",
    );
}

#[test]
fn spid3r_2026_003_named_args_on_enum_variants_inherited_ctors_and_super() {
    assert_both_engines(
        "spid3r_2026_003_named_args",
        r#"enum Shape {
    Point,
    Rect(w, h)
}

class Base {
    public let a;
    public let b;
    fn new(a, b = 10) {
        self.a = a;
        self.b = b;
    }
    public fn calc(self, x, scale = 2) {
        return (self.a + self.b + x) * scale;
    }
}

class Mid extends Base {
    public fn describe(self) {
        return self.a * 100 + self.b;
    }
}

class Leaf extends Mid {
    public let extra;
    fn new(p, q, extra = 5) {
        super(b: q, a: p);
        self.extra = extra;
    }
    public fn calc(self, x, scale = 2) {
        return super.calc(scale: scale, x: x) + self.extra;
    }
}

fn main() {
    let r = Rect(h: 25, w: 10);
    let area = match (r) {
        Rect(w, h) => w * h,
        _ => 0
    };
    println(area);

    // Mid inherits Base::new(a, b = 10) without defining its own new
    let m = new Mid(b: 7, a: 3);
    println(m.describe());

    let l = new Leaf(extra: 9, q: 4, p: 2);
    println(l.calc(10, 3));
    return 0;
}
"#,
        "250\n307\n57\n",
    );
}

#[test]
fn spid3r_2026_005_logical_and_or_coerce_to_bool() {
    assert_both_engines(
        "spid3r_2026_005_logical_bool",
        r#"fn main() {
    let a = 42 and 99;
    let b = 0 or "yes";
    let c = "truthy" and 0;
    println(type_of(a) + ":" + string(a));
    println(type_of(b) + ":" + string(b));
    println(type_of(c) + ":" + string(c));
    return 0;
}
"#,
        "bool:true\nbool:true\nbool:false\n",
    );
}

#[test]
fn spid3r_2026_008_serialize_vecdyn_and_u64_overflow_checks() {
    assert_both_engines(
        "spid3r_2026_008_serialize",
        r#"fn main() {
    let v = vec(10, 20, 30);
    let mp = msgpack_encode(v);
    println(msgpack_decode(mp).unwrap());

    let cb = cbor_encode(v);
    println(cbor_decode(cb).unwrap());

    let pb = pb_encode(map("1", vec(7, 8)));
    println(pb_decode(pb).unwrap()[1]);

    // msgpack uint64 > i64::MAX (0xcf followed by 0xffffffffffffffff)
    let bad_mp = bytes([207, 255, 255, 255, 255, 255, 255, 255, 255]);
    let r_mp = msgpack_decode(bad_mp);
    println("mp_overflow:" + string(r_mp.is_err() and r_mp.unwrap_err().contains("overflows")));

    // cbor major 0 uint64 > i64::MAX (0x1b followed by 0x8000000000000000)
    let bad_cb0 = bytes([27, 128, 0, 0, 0, 0, 0, 0, 0]);
    let r_cb0 = cbor_decode(bad_cb0);
    println("cb0_overflow:" + string(r_cb0.is_err() and r_cb0.unwrap_err().contains("overflows")));

    // cbor major 1 negative int < i64::MIN (0x3b followed by 0x8000000000000000)
    let bad_cb1 = bytes([59, 128, 0, 0, 0, 0, 0, 0, 0]);
    let r_cb1 = cbor_decode(bad_cb1);
    println("cb1_overflow:" + string(r_cb1.is_err() and r_cb1.unwrap_err().contains("overflows")));
    return 0;
}
"#,
        "[10, 20, 30]\n[10, 20, 30]\n[7, 8]\nmp_overflow:true\ncb0_overflow:true\ncb1_overflow:true\n",
    );
}

#[test]
fn spid3r_2026_009_abstract_fn_accepts_arrow_and_colon_return_type() {
    assert_both_engines(
        "spid3r_2026_009_abstract_arrow",
        r#"abstract class Describable {
    abstract fn label(self) -> string;
    abstract fn score(self): int;
}

class Item extends Describable {
    public fn label(self) -> string {
        return "widget";
    }
    public fn score(self) -> int {
        return 42;
    }
}

fn main() {
    let it = new Item();
    println(it.label() + ":" + string(it.score()));
    return 0;
}
"#,
        "widget:42\n",
    );
}

#[test]
fn spid3r_2026_010_keyword_interpolation_holes_in_strings() {
    assert_both_engines(
        "spid3r_2026_010_kw_interp",
        r#"class Counter {
    public let x;
    fn new(x) {
        self.x = x;
    }
    public fn show(self) {
        return "val={self.x}";
    }
}

fn main() {
    println("t={true} f={false} n={null}");
    let c = new Counter(99);
    println(c.show());
    println("literal={let}");
    return 0;
}
"#,
        "t=true f=false n=null\nval=99\nliteral={let}\n",
    );
}

#[test]
fn spid3r_2026_013_abs_int_min_raises_overflow_error() {
    assert_both_engines(
        "spid3r_2026_013_abs_min",
        r#"fn main() {
    println(abs(-42));
    println(abs(42));
    println(abs(-3.5));
    let min_i = -9223372036854775807 - 1;
    try {
        println(abs(min_i));
    } catch (e) {
        println("caught:" + string(e.contains("integer overflow")));
    }
    return 0;
}
"#,
        "42\n42\n3.5\ncaught:true\n",
    );
}

#[test]
fn spid3r_2026_018_vm_reraise_poisoning_finally_throw() {
    assert_both_engines(
        "spid3r_2026_018_finally_throw",
        r#"fn test_finally_throw() {
    try {
        try {
            // inner block
        } finally {
            throw "inner-finally-error";
        }
    } catch (e) {
        println("caught successfully: " + string(e));
    }
    println("after-outer-catch");
}
fn main() {
    test_finally_throw();
    return 0;
}
"#,
        "caught successfully: inner-finally-error\nafter-outer-catch\n",
    );
}

#[test]
fn spid3r_2026_019_modulo_and_dunder_completeness() {
    assert_both_engines(
        "spid3r_2026_019_dunders",
        r#"import "bigint" as bi;
import "decimal" as dec;
import "complex" as cx;
import "rational" as q;

class ModBox {
    public let val;
    fn new(val) {
        self.val = val;
    }
    public fn __mod__(self, other) {
        return self.val % other.val;
    }
}

fn main() {
    // Bigint modulo
    let a = 100n;
    let b = 7n;
    println(string(a % b));
    println(string(a % 7));

    // Decimal negation and reflected add/mul
    let d = dec.from_string("1.5");
    println(dec.to_string(-d));
    println(dec.to_string(2 + d));
    println(dec.to_string(3 * d));

    // Complex negation and reflected mul
    let z = cx.of(2.0, 3.0);
    println(cx.to_string(-z));
    println(cx.to_string(2.0 * z));
    println(cx.to_string(1.0 + z));

    // Rational negation and reflected ops
    let r = q.of(1, 4);
    println(q.to_string(-r));
    println(q.to_string(1 + r));
    println(q.to_string(2 * r));

    // Custom class __mod__
    let m1 = new ModBox(25);
    let m2 = new ModBox(7);
    println(string(m1 % m2));

    return 0;
}
"#,
        "2\n2\n-1.5\n3.5\n4.5\n-2.0-3.0i\n4.0+6.0i\n3.0+3.0i\n-1/4\n5/4\n1/2\n4\n",
    );
}

#[test]
fn spid3r_2026_020_division_overflow_min_int() {
    assert_both_engines(
        "spid3r_2026_020_div_overflow",
        r#"fn main() {
    let min_val = -9223372036854775807 - 1;
    try {
        let q = min_val / -1;
        println(string(q));
    } catch (e) {
        println("caught:" + string(e.contains("integer overflow")));
    }
    return 0;
}
"#,
        "caught:true\n",
    );
}

#[test]
fn spid3r_2026_021_string_interpolation_hole_quotes() {
    assert_both_engines(
        "spid3r_2026_021_hole_quotes",
        r#"fn main() {
    let name = "world";
    let s = "greeting: {"hello, " + name}";
    println(s);
    let ready = false;
    println("status: {not ready}");
    return 0;
}
"#,
        "greeting: hello, world\nstatus: true\n",
    );
}

#[test]
fn spid3r_2026_022_for_in_list_enumeration() {
    assert_both_engines(
        "spid3r_2026_022_for_in_list",
        r#"fn main() {
    let pair = [1, 0];
    for (k, v) in pair {
        println("k=" + string(k) + " v=" + string(v));
    }
    let words = ["apple", "banana"];
    for (i, word) in words {
        println("{i}:{word}");
    }
    let m = map();
    m["first"] = "hello";
    for (k, v) in m {
        println("map:{k}={v}");
    }
    return 0;
}
"#,
        "k=0 v=1\nk=1 v=0\n0:apple\n1:banana\nmap:first=hello\n",
    );
}

#[test]
fn spid3r_2026_023_int_float_nan_inf_overflow() {
    assert_both_engines(
        "spid3r_2026_023_int_nan_inf",
        r#"fn main() {
    println(int(42.9));
    println(int(-42.9));
    try {
        println(int(nan()));
    } catch (e) {
        println("nan_caught:" + string(e.contains("NaN")));
    }
    try {
        println(int(inf()));
    } catch (e) {
        println("inf_caught:" + string(e.contains("out of integer range")));
    }
    try {
        println(int(-inf()));
    } catch (e) {
        println("neginf_caught:" + string(e.contains("out of integer range")));
    }
    return 0;
}
"#,
        "42\n-42\nnan_caught:true\ninf_caught:true\nneginf_caught:true\n",
    );
}

#[test]
fn spid3r_2026_018_nested_catch_inside_finally_retains_reraise() {
    assert_both_engines(
        "spid3r_2026_018_nested_catch_in_finally",
        r#"fn helper_that_catches() {
    try {
        throw "inner_err";
    } catch (e) {
        println("helper caught: " + string(e));
    }
}

fn main() {
    try {
        try {
            throw "outer_err";
        } finally {
            helper_that_catches();
            try {
                throw "inner_inline";
            } catch (e) {
                println("inline caught: " + string(e));
            }
        }
    } catch (e2) {
        println("caught outer: " + string(e2));
    }
    return 0;
}
"#,
        "helper caught: inner_err\ninline caught: inner_inline\ncaught outer: outer_err\n",
    );
}

/// INT-02: mixed `int`/`float` arithmetic is unchecked IEEE-754 (Inf/NaN
/// propagate without a diagnostic and ordered NaN comparisons are false),
/// while integer arithmetic stays checked and `json_write` refuses
/// non-finite floats unless `allow_nan` is requested.
#[test]
fn int02_mixed_float_arithmetic_is_ieee754_and_json_rejects_non_finite() {
    assert_both_engines(
        "int02_ieee754_mixed",
        r#"fn main() {
    assert(is_inf(1 / 0.0) and (1 / 0.0) > 0.0, "int / 0.0 must be +inf");
    assert(is_inf(1.0 / 0) and (1.0 / 0) > 0.0, "1.0 / int 0 must be +inf");
    assert(is_inf(-1.0 / 0.0) and (-1.0 / 0.0) < 0.0, "-1.0 / 0.0 must be -inf");
    assert(is_nan(0.0 / 0.0), "0.0 / 0.0 must be NaN");
    assert(is_nan(0 / 0.0), "int 0 / 0.0 must be NaN");
    assert(is_nan(0.0 % 0.0), "0.0 % 0.0 must be NaN");
    assert(is_nan(1 % 0.0), "int % 0.0 must be NaN");
    assert(is_nan(inf() - inf()), "inf - inf must be NaN");
    assert(is_nan(0.0 * inf()), "0.0 * inf must be NaN");
    assert(is_nan(1.0 + nan()), "1.0 + nan must be NaN");
    assert_eq(nan() == nan(), false);
    assert_eq(nan() != nan(), true);
    assert_eq(nan() < 1.0, false);
    assert_eq(1.0 < nan(), false);
    assert_eq(nan() >= 1.0, false);
    let int_div = false;
    try { let _x = 1 / 0; } catch (e) { int_div = true; }
    assert(int_div, "integer division by zero must still throw");
    let json_err = "";
    try { json_write(map("v", nan())); } catch (e) { json_err = string(e); }
    assert(json_err.contains("non-finite"), "json err: " + json_err);
    assert_eq(json_write(map("v", inf()), map("allow_nan", true)), "{\"v\":null}");
    println("ok");
    return 0;
}
"#,
        "ok\n",
    );
}

/// LIB-06: `random_int` is backed by the OS CSPRNG and keeps its range
/// contract (single-value range, full i64 range, hi < lo throws, and repeated
/// draws do not repeat the same value).
#[test]
fn lib06_random_int_is_csprng_backed_and_keeps_range_contract() {
    assert_both_engines(
        "lib06_random_int",
        r#"fn main() {
    assert_eq(random_int(7, 7), 7);
    assert_eq(random_int(-3, -3), -3);
    let wide = random_int(-9223372036854775807, 9223372036854775807);
    assert(wide >= -9223372036854775807 and wide <= 9223372036854775807, "wide range");
    let first = random_int(0, 1000000000);
    let different = false;
    for i in 0..16 {
        if random_int(0, 1000000000) != first {
            different = true;
        }
    }
    assert(different, "random_int repeated one value 17 times");
    let caught = false;
    try { random_int(5, 1); } catch (e) { caught = true; }
    assert(caught, "hi < lo must throw");
    println("ok");
    return 0;
}
"#,
        "ok\n",
    );
}

/// LIB-07: reversed character-class ranges are compile errors and
/// `regex_captures` selects the same leftmost-longest match as `regex_find`.
#[test]
fn lib07_regex_rejects_reversed_ranges_and_captures_matches_find() {
    assert_both_engines(
        "lib07_regex",
        r#"fn main() {
    let caught = false;
    try { regex_match("[z-a]", "m"); } catch (e) {
        caught = string(e).contains("out of order");
    }
    assert(caught, "reversed range must throw");
    assert_eq(regex_find("a|ab", "ab").unwrap(), "ab");
    assert_eq(regex_captures("a|ab", "ab").unwrap()[0], "ab");
    let g = regex_captures("(a|ab)", "ab").unwrap();
    assert_eq(g[0], "ab");
    assert_eq(g[1], "ab");
    let end = regex_captures("$", "ab").unwrap();
    assert_eq(end[0], "");
    assert(regex_captures("^$", "x").is_none(), "no end anchor match mid-string");
    println("ok");
    return 0;
}
"#,
        "ok\n",
    );
}

/// FMT-05: multipart rejects CR/LF in header parameters, CSV rejects mid-field
/// quotes and preserves surrounding whitespace, `write_csv` rejects rows whose
/// width differs from the header, and malformed media headers fail cleanly.
#[test]
fn fmt05_multipart_csv_and_media_validate_edges() {
    assert_both_engines(
        "fmt05_edges",
        r#"import "multipart" as mp;

fn main() {
    // --- multipart: CR/LF in content_type / boundary / name is rejected
    let inj = list(map("name", "f", "content_type", "text/plain\r\nX-Injected: 1", "data", "x"));
    let ctype_rejected = false;
    try { mp.multipart_build("bnd", inj); } catch (e) {
        ctype_rejected = string(e).contains("content_type");
    }
    assert(ctype_rejected, "content_type CRLF must throw");

    let plain = list(map("name", "f", "data", "x"));
    let boundary_rejected = false;
    try { mp.multipart_build("bad\r\nbnd", plain); } catch (e) {
        boundary_rejected = string(e).contains("boundary");
    }
    assert(boundary_rejected, "boundary CRLF must throw");

    let name_inj = list(map("name", "a\r\nX: y", "data", "x"));
    let name_rejected = false;
    try { mp.multipart_build("bnd", name_inj); } catch (e) {
        name_rejected = string(e).contains("name");
    }
    assert(name_rejected, "name CRLF must throw");

    // Parser rejects a CR/LF boundary parameter too (symmetric with builder).
    let parsed = mp.multipart_parse("x", "multipart/form-data; boundary=a\r\nb");
    assert(parsed.is_err(), "parser must reject CR/LF boundary");

    // A normal build still round-trips.
    let good = mp.multipart_build("bnd", plain).unwrap();
    let back = mp.multipart_parse(good, "multipart/form-data; boundary=bnd").unwrap();
    assert_eq(back["parts"][0]["text"], "x");

    // --- CSV: mid-field quote is rejected; whitespace is preserved as a string
    let malformed = parse_csv("a,b\nx\"y,2\n", null);
    assert(malformed.is_err(), "mid-field quote must be rejected");
    let rows = parse_csv("a,b,c\n 42 ,7,true\n", null).unwrap()["rows"];
    assert_eq(type_of(rows[0][0]), "string");
    assert_eq(rows[0][0], " 42 ");
    assert_eq(rows[0][1], 7);
    assert_eq(rows[0][2], true);

    // --- write_csv rejects a row whose width differs from the header
    let width_rejected = false;
    try {
        write_csv("target/fmt05_width_mismatch.csv", ["a", "b"], [[1, 2, 3]]);
    } catch (e) {
        width_rejected = string(e).contains("header");
    }
    assert(width_rejected, "row width mismatch must throw");

    // --- media: malformed size fields fail cleanly (checked arithmetic)
    assert(is_failure(png_decode("not a png")), "bad png must fail");
    let hdr = bytes("").from_hex("524946460000000057415645");  // RIFF....WAVE
    let big = bytes("").from_hex("64617461ffffffff");           // "data" + size 0xffffffff
    assert(is_failure(wav_decode(bytes_concat([hdr, big]))), "overflowing wav chunk must fail");
    println("ok");
    return 0;
}
"#,
        "ok\n",
    );
}

/// MOD-03: `mw_recover` and `mw_access_log` escape every untrusted field
/// (method, path, remote, exception text) with `log_escape`, so a crafted
/// path cannot inject a raw newline or ANSI escape into the log stream.
#[test]
fn mod03_middleware_logs_escape_untrusted_fields() {
    let src = r#"import "middleware" as mw;

fn main() {
    let inner = fn(req) { return map("status", 200, "headers", map(), "body", "ok"); };
    let access = mw.mw_access_log(map());
    let req = map(
        "method", "GET",
        "path", "/x\nFORGED line",
        "remote", "1.2.3.4\u{1b}[31m",
        "headers", map()
    );
    let res = access(req, inner);
    assert_eq(res["status"], 200);

    let recover = mw.mw_recover(map());
    let boom = fn(req) { throw "boom\nFORGED err"; };
    let r2 = recover(map("method", "POST", "path", "/a\r\nFAKE", "headers", map()), boom);
    assert_eq(r2["status"], 500);
    println("ok");
    return 0;
}
"#;
    let path = std::env::temp_dir().join("spid3r_audit_mod03.matrix");
    std::fs::write(&path, src).unwrap();
    for engine in ["tree", "vm"] {
        let o = Command::new(bin())
            .args(["run", "--engine", engine, path.to_str().unwrap()])
            .output()
            .expect("spawn spid3r");
        assert!(
            o.status.success(),
            "[{engine}] failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&o.stdout), "ok\n");
        let stderr = String::from_utf8_lossy(&o.stderr);
        assert!(
            stderr.contains(r"[web] GET /x\nFORGED line -> 200"),
            "[{engine}] access log not escaped: {stderr}"
        );
        assert!(
            stderr.contains(r"1.2.3.4\x1b[31m"),
            "[{engine}] remote not escaped: {stderr}"
        );
        assert!(
            stderr.contains(r"[web] 500 POST /a\r\nFAKE: boom\nFORGED err"),
            "[{engine}] recover log not escaped: {stderr}"
        );
        // One physical line per log entry: the injected newlines must not
        // have produced extra `[web]` lines or raw control bytes.
        let web_lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("[web]")).collect();
        assert_eq!(
            web_lines.len(),
            2,
            "[{engine}] expected 2 log lines, got: {stderr}"
        );
        assert!(
            !stderr.contains('\x1b'),
            "[{engine}] raw ESC byte reached stderr: {stderr:?}"
        );
    }
    let _ = std::fs::remove_file(&path);
}

/// MOD-05 / MOD-06: `mw_etag` hashes raw bytes for binary bodies (two
/// same-size payloads get different tags), and `mw_body_limit` checks the
/// buffered body as well as `content-length` (chunked requests carry none).
#[test]
fn mod05_mod06_middleware_etag_bytes_and_body_limit_buffered() {
    let src = r#"import "middleware" as mw;

fn main() {
    let etag_mw = mw.mw_etag(map());
    let mk = fn(body) {
        return fn(req) {
            return map("status", 200, "headers", map(), "body", body);
        };
    };
    let get = map("method", "GET", "path", "/x", "headers", map());
    let ra = etag_mw(get, mk(bytes("AAAA")));
    let rb = etag_mw(get, mk(bytes("BBBB")));
    let ta = string(ra["headers"]["etag"]);
    let tb = string(rb["headers"]["etag"]);
    assert(len(ta) > 4, "etag header present");
    assert(ta != tb, "different bytes bodies of equal length must get different etags");

    // Conditional request with the matching tag still yields 304.
    let cond = etag_mw(
        map("method", "GET", "path", "/x", "headers", map("if-none-match", ta)),
        mk(bytes("AAAA"))
    );
    assert_eq(cond["status"], 304);

    // MOD-06: no content-length header (chunked), body buffered on request.
    let lim = mw.mw_body_limit(8);
    let inner = fn(req) {
        return map("status", 200, "headers", map(), "body", "ok");
    };
    let r1 = lim(map("method", "POST", "path", "/", "headers", map(), "body", "0123456789"), inner);
    assert_eq(r1["status"], 413);
    let r2 = lim(map("method", "POST", "path", "/", "headers", map(), "body_bytes", bytes("0123456789")), inner);
    assert_eq(r2["status"], 413);
    let r3 = lim(map("method", "POST", "path", "/", "headers", map("content-length", "100")), inner);
    assert_eq(r3["status"], 413);
    let r4 = lim(map("method", "POST", "path", "/", "headers", map(), "body", "12345"), inner);
    assert_eq(r4["status"], 200);
    let r5 = lim(map("method", "GET", "path", "/", "headers", map()), inner);
    assert_eq(r5["status"], 200);
    println("ok");
    return 0;
}
"#;
    assert_both_engines("mod05_mod06_mw", src, "ok\n");
}

/// MOD-07: JWT segments use strict base64url, `crit` is rejected, and HS256
/// secrets shorter than 32 bytes are refused by sign and verify.
#[test]
fn mod07_jwt_strict_base64url_crit_and_min_secret() {
    let src = r#"import "web";

fn b64url(s) {
    let b = bytes(s);
    return b.to_base64().replace("+", "-").replace("/", "_").replace("=", "");
}

fn sign_raw(header, payload, secret) {
    let h = b64url(header);
    let p = b64url(payload);
    let input = h + "." + p;
    let sig = bytes().from_hex(hmac_sha256(secret, input)).to_base64().replace("+", "-").replace("/", "_").replace("=", "");
    return input + "." + sig;
}

fn main() {
    let secret = "jwt-test-secret-key-0123456789abcdef";

    // Minimum secret length (RFC 7518: HS256 key >= 32 bytes).
    let short_threw = false;
    try {
        jwt_sign(map("sub", "u1"), "short-secret");
    } catch (e) {
        short_threw = string(e).contains("32");
    }
    assert(short_threw, "jwt_sign must reject a short secret");
    let good = jwt_sign(map("sub", "u1"), secret);
    assert(jwt_verify(good, secret).is_ok(), "valid token verifies");
    let short_v = jwt_verify(good, "short-secret");
    assert(short_v.is_err(), "jwt_verify must reject a short secret");
    assert(string(short_v.unwrap_err()).contains("32"), "short secret error names minimum");

    // crit header rejected even with a valid signature.
    let crit_tok = sign_raw("{\"alg\":\"HS256\",\"typ\":\"JWT\",\"crit\":[\"exp\"]}", "{\"sub\":\"u1\"}", secret);
    let crit_res = jwt_verify(crit_tok, secret);
    assert(crit_res.is_err(), "crit header must be rejected");
    assert(string(crit_res.unwrap_err()).contains("crit"), "crit error names crit");

    // Strict base64url: padding and non-URL-safe characters are rejected.
    let parts = good.split(".");
    let p_ok = parts[1];
    let s_ok = parts[2];
    let h_ok = b64url("{\"alg\":\"HS256\",\"typ\":\"JWT\"}");
    assert(jwt_verify(h_ok + "=." + p_ok + "." + s_ok, secret).is_err(), "padded header must be rejected");
    assert(jwt_verify("ab+c." + p_ok + "." + s_ok, secret).is_err(), "'+' must be rejected");
    assert(jwt_verify(h_ok + "." + p_ok + "." + s_ok + "==", secret).is_err(), "padded signature must be rejected");

    // Non-canonical trailing bits: the same bytes under a lenient decoder but
    // a second spelling; the strict decoder must refuse it even with a valid MAC.
    let alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let p_canon = b64url("{\"a\":1}");
    let rem = len(p_canon) % 4;
    assert(rem == 2 or rem == 3, "test payload has trailing bits");
    let last = p_canon.slice(len(p_canon) - 1, len(p_canon));
    let idx = alphabet.index_of(last);
    let p_nc = p_canon.slice(0, len(p_canon) - 1) + alphabet.slice(idx + 1, idx + 2);
    let input = h_ok + "." + p_nc;
    let sig_nc = bytes().from_hex(hmac_sha256(secret, input)).to_base64().replace("+", "-").replace("/", "_").replace("=", "");
    let nc_res = jwt_verify(input + "." + sig_nc, secret);
    assert(nc_res.is_err(), "non-canonical payload must be rejected");
    assert(string(nc_res.unwrap_err()).contains("base64url"), "error names base64url");

    // The canonical spelling still verifies.
    assert(jwt_verify(sign_raw("{\"alg\":\"HS256\",\"typ\":\"JWT\"}", "{\"a\":1}", secret), secret).is_ok(), "canonical token verifies");
    println("ok");
    return 0;
}
"#;
    assert_both_engines("mod07_jwt", src, "ok\n");
}

/// MOD-08: numeric character references use checked arithmetic (an overflowing
/// digit run fails instead of wrapping), and DOCTYPE rejection is explicit.
#[test]
fn mod08_xml_numeric_entity_overflow_fails() {
    let src = r#"import "xml";

fn main() {
    // Normal numeric references still decode.
    let d = xml_parse("<a t=\"&#65;&#x42;\">caf&#233;</a>");
    assert_eq(d["attrs"]["t"], "AB");
    assert_eq(d["text"], "caf" + chr(233));

    // A digit run that would overflow 64-bit int must fail, not wrap into a
    // small valid code point.
    let long_dec = "&#" + "9".repeat(40) + ";";
    let bad_dec = false;
    try { xml_parse("<a>" + long_dec + "</a>"); } catch (e) { bad_dec = true; }
    assert(bad_dec, "overflowing decimal reference must fail");

    let long_hex = "&#x" + "F".repeat(40) + ";";
    let bad_hex = false;
    try { xml_parse("<a>" + long_hex + "</a>"); } catch (e) { bad_hex = true; }
    assert(bad_hex, "overflowing hex reference must fail");

    // Out of range but no overflow (U+110000) still fails.
    let oob = false;
    try { xml_parse("<a>&#x110000;</a>"); } catch (e) { oob = true; }
    assert(oob, "out-of-range reference must fail");

    // DOCTYPE rejection is intentional and documented.
    let doctype = false;
    try { xml_parse("<!DOCTYPE a><a/>"); } catch (e) {
        doctype = string(e).contains("DTD");
    }
    assert(doctype, "DOCTYPE must be rejected with a clear message");
    println("ok");
    return 0;
}
"#;
    assert_both_engines("mod08_xml", src, "ok\n");
}

/// Phase 0 (P0-2): end-to-end regression & negative-control test covering all
/// five High findings from `bugs_01.html` (`SEC-01`, `VM-01`, `FS-01`,
/// `NET-01`, `PKG-01`) without silently skipping on Windows (uses a directory
/// junction where unprivileged file symlinks return WinError 1314).
#[test]
fn high5_bugs01_end_to_end_regression_guards() {
    use spid3r_lang::embed::{Capability, Engine};
    use spid3r_lang::native::payload::{append_signed, read_filtered_with_trust_pks};
    use spid3r_lang::vm::bytecode::{validate_chunk, Chunk, OpCode, VmFuncProto};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    // 1. SEC-01: all five previously-unlisted network natives are blocked under
    //    `Engine::deny(Capability::Network)`.
    let sec01_src = r#"
fn main() {
    let blocked = 0;
    try { tcp_listen_opts("127.0.0.1:0"); } catch e {
        assert(string(e).contains("denied"), "tcp_listen_opts: " + string(e));
        blocked = blocked + 1;
    }
    try { http_respond_json(0, 200, map()); } catch e {
        assert(string(e).contains("denied"), "http_respond_json: " + string(e));
        blocked = blocked + 1;
    }
    try { __http_serve_reactor(0, null); } catch e {
        assert(string(e).contains("denied"), "__http_serve_reactor: " + string(e));
        blocked = blocked + 1;
    }
    try { __http_text(200, "x"); } catch e {
        assert(string(e).contains("denied"), "__http_text: " + string(e));
        blocked = blocked + 1;
    }
    try { __http_json(200, map()); } catch e {
        assert(string(e).contains("denied"), "__http_json: " + string(e));
        blocked = blocked + 1;
    }
    assert_eq(blocked, 5, "all 5 SEC-01 natives must be denied");
    return blocked;
}
"#;
    let sec01_out = Engine::new()
        .deny(Capability::Network)
        .run("sec01.matrix", sec01_src)
        .expect("SEC-01 embed check");
    assert_eq!(sec01_out.exit_code, 5, "SEC-01 blocked count");

    // 2. VM-01: crafted function prototypes with inconsistent arity/min_arity/
    //    defaults must be rejected by `validate_chunk`.
    let make_proto = |arity: usize, min_arity: usize| {
        Arc::new(VmFuncProto {
            name: Some("crafted".to_string()),
            arity,
            min_arity,
            defaults: Vec::new(),
            is_async: false,
            upvalues: Vec::new(),
            own_upvalues: 0,
            chunk: Arc::new({
                let mut fc = Chunk::new();
                fc.emit(OpCode::Null);
                fc.emit(OpCode::Return);
                fc
            }),
            debug_locals: Vec::new(),
        })
    };
    let mut bad_defaults = Chunk::new();
    bad_defaults.emit(OpCode::Null);
    bad_defaults.emit(OpCode::Return);
    bad_defaults.functions.push(make_proto(2, 0));
    let err_def = validate_chunk(&bad_defaults).expect_err("VM-01 defaults mismatch");
    assert!(
        err_def.message.contains("default(s)"),
        "{}",
        err_def.message
    );

    let mut bad_min = Chunk::new();
    bad_min.emit(OpCode::Null);
    bad_min.emit(OpCode::Return);
    bad_min.functions.push(make_proto(1, 2));
    let err_min = validate_chunk(&bad_min).expect_err("VM-01 min_arity > arity");
    assert!(err_min.message.contains("min_arity"), "{}", err_min.message);

    // 3. FS-01: static HTTP serving allows files inside root (200) and rejects
    //    escapes via symlink (Unix) or directory junction (Windows) with 403.
    let base = std::env::temp_dir().join(format!("spid3r_high5_fs01_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let root = base.join("root");
    let outside = base.join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(root.join("index.html"), "<h1>ok</h1>").unwrap();
    std::fs::write(outside.join("secret.txt"), "top-secret").unwrap();
    let link = root.join("esc");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).expect("create symlink for FS-01");
    #[cfg(windows)]
    {
        let st = Command::new("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                link.to_str().unwrap(),
                outside.to_str().unwrap(),
            ])
            .status()
            .expect("spawn mklink /J for FS-01");
        assert!(st.success(), "mklink /J failed for FS-01: {st}");
    }
    let root_esc = root.to_string_lossy().replace('\\', "/");
    let fs01_src = format!(
        r#"import "http";
fn main() {{
    let ok_r = http_serve_static("{root_esc}", "/index.html");
    assert_eq(ok_r["status"], 200, "inside root must return 200");
    let esc_r = http_serve_static("{root_esc}", "/esc/secret.txt");
    assert_eq(esc_r["status"], 403, "escape outside root must return 403");
    println("fs01_ok");
    return 0;
}}
"#
    );
    assert_both_engines("high5_fs01", &fs01_src, "fs01_ok\n");
    let _ = std::fs::remove_dir_all(&base);

    // 4. NET-01: `http_fetch` streaming to `out_file` rejects responses above
    //    `max_download_bytes` (128) and succeeds when the cap allows it (8192).
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind NET-01 mock");
    let port = listener.local_addr().unwrap().port();
    let srv = std::thread::spawn(move || {
        let body = vec![b'A'; 4096];
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        for stream in listener.incoming().take(4) {
            let Ok(mut s) = stream else { continue };
            let mut req_buf = [0u8; 1024];
            let _ = s.read(&mut req_buf);
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(&body);
            let _ = s.flush();
        }
    });
    let net_dir = std::env::temp_dir().join(format!("spid3r_high5_net01_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&net_dir);
    std::fs::create_dir_all(&net_dir).unwrap();
    let capped_out = net_dir.join("capped.bin");
    let ok_out = net_dir.join("ok.bin");
    let capped_esc = capped_out.to_string_lossy().replace('\\', "/");
    let ok_esc = ok_out.to_string_lossy().replace('\\', "/");
    let net01_src = format!(
        r#"fn main() {{
    let bad = http_fetch("GET", "http://127.0.0.1:{port}/big", null, null, map("out_file", "{capped_esc}", "max_download_bytes", 128));
    assert(bad.is_err(), "oversized out_file download must fail");
    assert(string(bad.unwrap_err()).contains("limit"), "unexpected err: " + string(bad.unwrap_err()));
    let good = http_fetch("GET", "http://127.0.0.1:{port}/big", null, null, map("out_file", "{ok_esc}", "max_download_bytes", 8192));
    assert(good.is_ok(), "allowed out_file download must succeed");
    assert_eq(file_size("{ok_esc}").unwrap(), 4096);
    println("net01_ok");
    return 0;
}}
"#
    );
    assert_both_engines("high5_net01", &net01_src, "net01_ok\n");
    if capped_out.exists() {
        assert!(
            std::fs::metadata(&capped_out).unwrap().len() <= 128,
            "NET-01 wrote past cap"
        );
    }
    let _ = srv.join();
    let _ = std::fs::remove_dir_all(&net_dir);

    // 5. PKG-01: signed v2 payload rejects unpinned, untrusted, and tampered bytes.
    let pkg_dir = std::env::temp_dir().join(format!("spid3r_high5_pkg01_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&pkg_dir);
    std::fs::create_dir_all(&pkg_dir).unwrap();
    let exe = pkg_dir.join("app.exe");
    std::fs::write(&exe, [0x4du8, 0x5a, 0x90, 0x00]).unwrap();
    let entries = vec![(
        "main.matrix".to_string(),
        b"fn main() { return 0; }\n".to_vec(),
    )];
    let seed = [0x42u8; 32];
    let other_pk = [0x99u8; 32];
    let pk = append_signed(&exe, &entries, &seed).expect("append_signed");
    let err_unpinned =
        read_filtered_with_trust_pks(&exe, |_| true, &[]).expect_err("PKG-01 unpinned");
    assert!(err_unpinned.contains("no trust pin"), "{err_unpinned}");
    assert_eq!(
        read_filtered_with_trust_pks(&exe, |_| true, &[pk])
            .unwrap()
            .unwrap(),
        entries
    );
    let err_untrusted =
        read_filtered_with_trust_pks(&exe, |_| true, &[other_pk]).expect_err("PKG-01 wrong key");
    assert!(err_untrusted.contains("untrusted"), "{err_untrusted}");
    let mut raw = std::fs::read(&exe).unwrap();
    raw[5] ^= 0x01;
    std::fs::write(&exe, raw).unwrap();
    let err_tamper =
        read_filtered_with_trust_pks(&exe, |_| true, &[pk]).expect_err("PKG-01 tamper");
    assert!(
        err_tamper.contains("Ed25519 signature verification"),
        "{err_tamper}"
    );
    let _ = std::fs::remove_dir_all(&pkg_dir);
}
