//! Stage 7: lint warnings.
//!
//! Before this the checker could only fail a build — there was no way to say
//! "this is suspicious" without rejecting the program. Four lints now report
//! through the same `Diagnostic` machinery (snippet, `--json`, `--allow`):
//!
//! * `unused-variable`, `unused-parameter`, `unused-import`
//! * `unreachable-code`
//!
//! A warning never changes the exit code unless `--deny-warnings` is passed.

use std::path::PathBuf;
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_spid3r"))
}

fn write(tag: &str, body: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("spid3r_stage7");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join(format!("{}.matrix", tag));
    std::fs::write(&path, body).expect("write case");
    path
}

fn check(path: &PathBuf, extra: &[&str]) -> (i32, String, String) {
    let mut args = vec!["check"];
    args.extend_from_slice(extra);
    args.push(path.to_str().unwrap());
    let o = Command::new(bin()).args(&args).output().expect("spawn");
    let _ = std::fs::remove_file(path);
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).to_string(),
        String::from_utf8_lossy(&o.stderr).to_string(),
    )
}

#[test]
fn an_unused_local_is_reported_but_does_not_fail_the_check() {
    let path = write(
        "unused_var",
        "fn main() {\n    let spare = 5;\n    return 0;\n}\n",
    );
    let (code, _, err) = check(&path, &[]);
    assert_eq!(code, 0, "a warning must not fail the check: {}", err);
    assert!(
        err.contains("warning[semantic]: unused variable 'spare'"),
        "expected an unused-variable warning:\n{}",
        err
    );
    // It still shows the source line and a caret.
    assert!(
        err.contains("let spare = 5;") && err.contains('^'),
        "{}",
        err
    );
}

/// A name starting with `_` opts out — the convention for callback parameters
/// that must match a framework signature.
#[test]
fn an_underscore_name_is_not_reported() {
    let path = write(
        "underscore",
        "fn main() {\n    let _ignored = 5;\n    return 0;\n}\n",
    );
    let (code, _, err) = check(&path, &[]);
    assert_eq!(code, 0);
    assert!(
        !err.contains("warning"),
        "`_`-prefixed names must stay silent:\n{}",
        err
    );
}

/// A variable that is *called* counts as used. This was a false positive: the
/// checker looked a callee up without visiting it, so every closure held in a
/// variable and then invoked was reported as unused.
#[test]
fn calling_a_closure_counts_as_using_it() {
    let path = write(
        "called",
        "fn main() {\n    let adder = fn(x) {\n        return x + 1;\n    };\n    println(adder(5));\n    return 0;\n}\n",
    );
    let (code, _, err) = check(&path, &[]);
    assert_eq!(code, 0);
    assert!(
        !err.contains("unused variable"),
        "a called closure is used:\n{}",
        err
    );
}

#[test]
fn an_unused_parameter_is_reported() {
    let path = write(
        "unused_param",
        "fn f(used, ignored) {\n    return used;\n}\nfn main() {\n    println(f(1, 2));\n    return 0;\n}\n",
    );
    let (code, _, err) = check(&path, &[]);
    assert_eq!(code, 0);
    assert!(
        err.contains("unused parameter 'ignored'") && !err.contains("'used'"),
        "only the unused parameter should be named:\n{}",
        err
    );
}

#[test]
fn unreachable_code_is_reported_once() {
    let path = write(
        "unreachable",
        "fn main() {\n    return 0;\n    println(\"dead\");\n    println(\"also dead\");\n}\n",
    );
    let (code, _, err) = check(&path, &[]);
    assert_eq!(code, 0);
    assert!(
        err.contains("unreachable code"),
        "expected an unreachable-code warning:\n{}",
        err
    );
    assert_eq!(
        err.matches("unreachable code").count(),
        1,
        "only the first dead statement should be reported:\n{}",
        err
    );
}

#[test]
fn deny_warnings_turns_them_into_a_failure() {
    let path = write(
        "deny",
        "fn main() {\n    let spare = 5;\n    return 0;\n}\n",
    );
    let (code, _, err) = check(&path, &["--deny-warnings"]);
    assert_eq!(code, 1, "deny-warnings must fail the build");
    assert!(err.contains("warning[semantic]"), "{}", err);
    assert!(err.contains("treated as errors"), "{}", err);
}

#[test]
fn allow_silences_one_lint_without_silencing_the_rest() {
    let path = write(
        "allow",
        "fn f(ignored) {\n    return 0;\n}\nfn main() {\n    let spare = 5;\n    println(f(1));\n    return 0;\n}\n",
    );
    let (_, _, all) = check(&path, &[]);
    assert!(all.contains("unused parameter") && all.contains("unused variable"));

    // Re-create the file: `check` deletes it.
    let path = write(
        "allow",
        "fn f(ignored) {\n    return 0;\n}\nfn main() {\n    let spare = 5;\n    println(f(1));\n    return 0;\n}\n",
    );
    let (_, _, filtered) = check(&path, &["--allow", "unused-parameter"]);
    assert!(
        !filtered.contains("unused parameter") && filtered.contains("unused variable"),
        "--allow should drop only the named lint:\n{}",
        filtered
    );
}

/// Warnings are part of the JSON stream, tagged with severity and lint name.
#[test]
fn warnings_appear_in_json_with_their_lint() {
    let path = write(
        "json",
        "fn main() {\n    let spare = 5;\n    return 0;\n}\n",
    );
    let (code, out, err) = check(&path, &["--json"]);
    assert_eq!(code, 0);
    assert!(err.is_empty(), "json mode should not print the human form");
    let line = out
        .lines()
        .find(|l| l.contains("unused variable"))
        .expect("warning in json");
    assert!(line.contains("\"severity\":\"warning\""), "{}", line);
    assert!(line.contains("\"lint\":\"unused-variable\""), "{}", line);
}

/// A file that does not check produces no warnings: the error short-circuits.
#[test]
fn a_failing_file_reports_only_the_error() {
    let path = write(
        "error_only",
        "fn main() {\n    let spare = 5;\n    let bad: int = \"s\";\n    return 0;\n}\n",
    );
    let (code, _, err) = check(&path, &[]);
    assert_eq!(code, 1);
    assert!(err.contains("type mismatch"), "{}", err);
    assert!(
        !err.contains("warning"),
        "warnings must not be mixed into a failed check:\n{}",
        err
    );
}

/// An `abstract fn m(self);` declaration has no body, so binding `self` (and
/// the parameters) only produced an "unused variable 'self'" warning for a
/// method that could not possibly use it. Every abstract method in a program
/// warned, which trained people to ignore the lint.
#[test]
fn an_abstract_declaration_does_not_warn_about_self() {
    let path = write(
        "abstract_decl",
        "abstract class Shape {\n\
         public let id;\n\
         fn new(id) {\n\
         self.id = id;\n\
         }\n\
         abstract fn area(self);\n\
         public fn label(self) {\n\
         return \"shape:\" + self.id;\n\
         }\n\
         }\n\
         class Square extends Shape {\n\
         public let side;\n\
         fn new(id, side) {\n\
         super(id);\n\
         self.side = side;\n\
         }\n\
         public fn area(self) {\n\
         return self.side * self.side;\n\
         }\n\
         }\n\
         fn main() {\n\
         let s = new Square(\"a\", 3);\n\
         return s.label() == \"shape:a\" and s.area() == 9;\n\
         }\n",
    );
    let (code, _, err) = check(&path, &[]);
    assert_eq!(code, 0, "{}", err);
    assert!(
        !err.contains("unused"),
        "an abstract declaration must not be linted:\n{}",
        err
    );
}

/// Phase 4 / N25: `self` is mandatory syntax on every method signature, so
/// stateless concrete methods must not emit a false-positive `unused variable 'self'`
/// warning. Unused *regular* parameters on the same method still warn.
#[test]
fn a_concrete_method_that_ignores_self_does_not_warn() {
    let path = write(
        "concrete_self",
        "class A {\n\
         public fn hi(self) {\n\
         return 1;\n\
         }\n\
         }\n\
         fn main() {\n\
         return new A().hi();\n\
         }\n",
    );
    let (code, _, err) = check(&path, &["--deny-warnings"]);
    assert_eq!(code, 0, "unexpected warning for stateless method:\n{}", err);
    assert!(
        !err.contains("unused variable 'self'"),
        "self should not trigger unused-variable warning:\n{}",
        err
    );
}

/// Phase 2 / LB-38: `int_lit ^ int_lit` emits a semantic warning pointing to `pow()`,
/// while variable XOR (`a ^ b`) stays silent and `--allow bitwise-xor-literal` suppresses it.
#[test]
fn lb38_bitwise_xor_of_int_literals_warns() {
    let path = write(
        "lb38_xor_lit",
        "fn main() {\n    let v = 2 ^ 10;\n    println(v);\n    return 0;\n}\n",
    );
    let (code, _, err) = check(&path, &[]);
    assert_eq!(code, 0, "{}", err);
    assert!(
        err.contains("'^' is bitwise XOR; use pow() for exponentiation"),
        "expected LB-38 warning:\n{}",
        err
    );

    let path2 = write(
        "lb38_xor_allow",
        "fn main() {\n    let v = 2 ^ 10;\n    println(v);\n    return 0;\n}\n",
    );
    let (code2, _, err2) = check(&path2, &["--allow", "bitwise-xor-literal"]);
    assert_eq!(code2, 0, "{}", err2);
    assert!(
        !err2.contains("bitwise XOR"),
        "--allow bitwise-xor-literal should silence LB-38:\n{}",
        err2
    );

    let path3 = write(
        "lb38_xor_vars",
        "fn main() {\n    let a = 5;\n    let b = 3;\n    println(a ^ b);\n    return 0;\n}\n",
    );
    let (code3, _, err3) = check(&path3, &["--deny-warnings"]);
    assert_eq!(code3, 0, "variable XOR must not warn:\n{}", err3);
}

/// Phase 2 / LB-19: a module-level function with the same name as a builtin
/// emits `warning[semantic]: function '<name>' shadows builtin '<name>'`.
#[test]
fn lb19_module_function_shadowing_builtin_warns() {
    let path = write(
        "lb19_shadow",
        "fn sqrt(x) {\n    return x;\n}\nfn main() {\n    println(sqrt(4));\n    return 0;\n}\n",
    );
    let (code, _, err) = check(&path, &[]);
    assert_eq!(code, 0, "{}", err);
    assert!(
        err.contains("function 'sqrt' shadows builtin 'sqrt'"),
        "expected LB-19 warning:\n{}",
        err
    );

    let path2 = write(
        "lb19_shadow_allow",
        "fn sqrt(x) {\n    return x;\n}\nfn main() {\n    println(sqrt(4));\n    return 0;\n}\n",
    );
    let (code2, _, err2) = check(&path2, &["--allow", "builtin-shadow", "--deny-warnings"]);
    assert_eq!(code2, 0, "--allow builtin-shadow should pass:\n{}", err2);
}

/// Phase 2 / LB-41: consuming the result of `list.sort()` warns (and types as `null`,
/// catching `sorted[0]` at check time), while a bare `ys.sort();` statement stays silent.
#[test]
fn lb41_list_sort_result_warns_and_types_as_null() {
    let path_stmt = write(
        "lb41_stmt_ok",
        "fn main() {\n    let ys = [3, 1, 2];\n    ys.sort();\n    println(ys);\n    return 0;\n}\n",
    );
    let (code_ok, _, err_ok) = check(&path_stmt, &["--deny-warnings"]);
    assert_eq!(code_ok, 0, "bare ys.sort() must not warn:\n{}", err_ok);

    let path_val = write(
        "lb41_val_warn",
        "fn main() {\n    let ys = [3, 1, 2];\n    let s = ys.sort();\n    println(s);\n    return 0;\n}\n",
    );
    let (code_w, _, err_w) = check(&path_val, &[]);
    assert_eq!(code_w, 0, "{}", err_w);
    assert!(
        err_w.contains("the result of sort() is always null"),
        "expected LB-41 warning:\n{}",
        err_w
    );

    let path_idx = write(
        "lb41_idx_err",
        "fn main() {\n    let ys = [3, 1, 2];\n    let s = ys.sort();\n    println(s[0]);\n    return 0;\n}\n",
    );
    let (code_e, _, err_e) = check(&path_idx, &[]);
    assert_eq!(code_e, 1, "indexing result of sort() must fail check");
    assert!(
        err_e.contains("cannot index nullable type null"),
        "expected null index error:\n{}",
        err_e
    );
}

/// Phase 2 / LB-21: `spid3r check` rejects method calls on primitive scalars
/// (`float`, `int`, `bool`, `null`) with the same wording as the runtime.
#[test]
fn lb21_primitive_method_calls_rejected_at_check_time() {
    for (label, expr, want) in [
        (
            "float",
            "let f = 3.14159;\n    println(f.to_string());",
            "float values have no methods",
        ),
        (
            "int",
            "let n = 42;\n    println(n.abs());",
            "int values have no methods",
        ),
        (
            "bool",
            "let b = true;\n    println(b.to_string());",
            "bool values have no methods",
        ),
        (
            "null",
            "const z = null;\n    println(z.len());",
            "null values have no methods",
        ),
    ] {
        let src = format!("fn main() {{\n    {}\n    return 0;\n}}\n", expr);
        let path = write(&format!("lb21_{label}"), &src);
        let (code, _, err) = check(&path, &[]);
        assert_eq!(code, 1, "{label} method call must fail check:\n{err}");
        assert!(err.contains(want), "expected '{want}' for {label}:\n{err}");
    }
}

/// Phase 2 / LB-56: `type_of(x) == "list"` narrows `x` to `list` inside the branch,
/// diagnosing non-int subscripts like `res["count"]` while allowing integer subscripts.
#[test]
fn lb56_type_of_list_narrowing_diagnoses_string_subscript() {
    let bad = write(
        "lb56_bad",
        "fn probe(res) {\n    if type_of(res) == \"list\" {\n        return res[\"count\"];\n    }\n    return 0;\n}\nfn main() {\n    println(probe([1, 2]));\n    return 0;\n}\n",
    );
    let (code_b, _, err_b) = check(&bad, &[]);
    assert_eq!(
        code_b, 1,
        "string subscript on narrowed list must fail check"
    );
    assert!(
        err_b.contains("subscript of list must be an int"),
        "expected LB-56 diagnostic:\n{}",
        err_b
    );

    let good = write(
        "lb56_good",
        "fn probe(res) {\n    if type_of(res) == \"list\" {\n        return res[0];\n    }\n    return 0;\n}\nfn main() {\n    println(probe([1, 2]));\n    return 0;\n}\n",
    );
    let (code_g, _, err_g) = check(&good, &["--deny-warnings"]);
    assert_eq!(
        code_g, 0,
        "int subscript on narrowed list must pass:\n{}",
        err_g
    );
}

/// Phase 3 / LB-39 & LB-40: transitive base classes imported via selective
/// imports remain visible to the semantic checker, and `B()` / `new B()`
/// perform identical constructor and method checking.
#[test]
fn lb39_lb40_cross_module_inherited_members_and_ctor_parity() {
    let dir = std::env::temp_dir().join(format!("spid3r_p3_lb39_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    std::fs::write(
        dir.join("a.mt"),
        "public class A {\n    public let tag: string;\n    fn new() { self.tag = \"a\"; }\n    public fn kind(self) -> string { return self.tag; }\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("b.mt"),
        "import { A } from \"a\";\npublic class B extends A {\n    fn new() { super(); }\n}\n",
    )
    .unwrap();

    // Positive: both `new B().kind()` and `B().kind()` pass with --deny-warnings.
    let ok_path = dir.join("ok.mt");
    std::fs::write(
        &ok_path,
        "import { B } from \"b\";\nfn main() {\n    let x = new B();\n    let y = B();\n    println(x.kind());\n    println(y.kind());\n    println(x.tag);\n    println(y.tag);\n    return 0;\n}\n",
    )
    .unwrap();
    let (c_ok, _, e_ok) = check(&ok_path, &["--deny-warnings"]);
    assert_eq!(
        c_ok, 0,
        "LB-39/LB-40 inherited member access must pass:\n{e_ok}"
    );

    // Negative 1 (LB-40): `B().nonexistent()` must fail just like `new B().nonexistent()`.
    let bad_method = dir.join("bad_method.mt");
    std::fs::write(
        &bad_method,
        "import { B } from \"b\";\nfn main() {\n    let y = B();\n    println(y.nonexistent());\n    return 0;\n}\n",
    )
    .unwrap();
    let (c_bm, _, e_bm) = check(&bad_method, &[]);
    assert_eq!(c_bm, 1, "B().nonexistent() must fail check");
    assert!(
        e_bm.contains("class 'B' has no method 'nonexistent'"),
        "expected missing method error on B():\n{e_bm}"
    );

    // Negative 2 (LB-40): `B(1)` and `new B(1)` must both reject wrong constructor arity.
    for (name, call) in [("ctor_new", "new B(1)"), ("ctor_bare", "B(1)")] {
        let p = dir.join(format!("{name}.mt"));
        std::fs::write(
            &p,
            format!("import {{ B }} from \"b\";\nfn main() {{\n    let _x = {call};\n    return 0;\n}}\n"),
        )
        .unwrap();
        let (c, _, e) = check(&p, &[]);
        assert_eq!(c, 1, "{call} must reject wrong constructor arity");
        assert!(
            e.contains("expects 0 argument(s), got 1"),
            "expected arity error for {call}:\n{e}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 3 / LB-18: brace-imported classes and interfaces used via `new`,
/// `extends`, `implements`, or type annotations must not trigger `unused import`.
#[test]
fn lb18_brace_imported_class_used_via_new_or_type_not_flagged_unused() {
    let dir = std::env::temp_dir().join(format!("spid3r_p3_lb18_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    std::fs::write(
        dir.join("mod_cmd.mt"),
        "public interface Runner { fn run(self) -> int; }\npublic class FfmpegCmd {\n    fn new() {}\n    public fn run(self) -> int { return 0; }\n}\npublic class BaseJob {\n    fn new() {}\n}\n",
    )
    .unwrap();
    let main_path = dir.join("main.mt");
    std::fs::write(
        &main_path,
        "import { FfmpegCmd, BaseJob, Runner } from \"mod_cmd\";\nclass SubJob extends BaseJob implements Runner {\n    public let id: int;\n    fn new(id: int) { super(); self.id = id; }\n    public fn run(self) -> int { return self.id; }\n}\nfn take(c: FfmpegCmd) -> int { return c.run(); }\nfn main() {\n    let cmd = new FfmpegCmd();\n    let job = new SubJob(1);\n    println(take(cmd) + job.run());\n    return 0;\n}\n",
    )
    .unwrap();
    let (code, _, err) = check(&main_path, &["--deny-warnings"]);
    assert_eq!(
        code, 0,
        "LB-18 brace-imported classes/interfaces must not warn unused:\n{err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 3 / LB-24: `spid3r check` collects and prints all semantic errors in
/// one pass instead of stopping at the first error.
#[test]
fn lb24_check_reports_all_semantic_errors_in_one_pass() {
    let src = "fn main() {\n    let a = alpha(1);\n    let b = beta(2);\n    let c = gamma(3);\n    println(string(a) + string(b) + string(c));\n    return 0;\n}\n";
    let path = write("lb24_multi", src);
    let (code, _, err) = check(&path, &[]);
    assert_eq!(code, 1, "expected semantic check failure");
    for sym in ["alpha", "beta", "gamma"] {
        assert!(
            err.contains(&format!("unknown name '{sym}'")),
            "expected '{sym}' in multi-error stderr:\n{err}"
        );
    }

    let jpath = write("lb24_multi_json", src);
    let (jcode, jout, jerr) = check(&jpath, &["--json"]);
    assert_eq!(jcode, 1, "expected semantic check --json failure:\n{jerr}");
    let doc = jout.trim();
    assert!(
        doc.starts_with("{\"ok\":false,\"diagnostics\":["),
        "expected JSON envelope:\n{doc}"
    );
    let diag_count = doc.matches("\"phase\":\"semantic\"").count();
    assert!(
        diag_count >= 3,
        "expected >= 3 JSON diagnostics, got {diag_count}:\n{doc}"
    );
    assert!(jout.contains("alpha") && jout.contains("beta") && jout.contains("gamma"));
}

/// Phase 4 / N-2: `spid3r check` enforces the VM's 255-local limit per function
/// while allowing sibling blocks to reuse slots after closing.
#[test]
fn n2_check_enforces_255_locals_per_function_matching_vm() {
    let mut too_many = String::from("fn main() {\n");
    for i in 0..260 {
        too_many.push_str(&format!("    let v{i} = {i};\n"));
    }
    too_many.push_str("    println(v0);\n    return 0;\n}\n");
    let bad = write("n2_locals_260", &too_many);
    let (code, _, err) = check(&bad, &[]);
    assert_eq!(code, 1, "260 locals in one function must fail check");
    assert!(
        err.contains("too many locals in one function (max 255)"),
        "expected N-2 locals cap diagnostic:\n{err}"
    );

    // Sibling blocks release slots at `}`, so two sequential blocks of 150 locals
    // each peak at 150 (<= 255) and must pass both `check` and `vm`.
    let mut sibling = String::from("fn main() {\n    {\n");
    for i in 0..150 {
        sibling.push_str(&format!("        let _a{i} = {i};\n"));
    }
    sibling.push_str("    }\n    {\n");
    for i in 0..150 {
        sibling.push_str(&format!("        let _b{i} = {i};\n"));
    }
    sibling.push_str("    }\n    return 0;\n}\n");
    let ok = write("n2_locals_sibling_blocks", &sibling);
    let (ok_code, _, ok_err) = check(&ok, &["--deny-warnings"]);
    assert_eq!(
        ok_code, 0,
        "sibling blocks with 150 locals each must pass check:\n{ok_err}"
    );
}

#[test]
fn lb04_lb09_result_in_string_and_len_warnings() {
    let src = r#"fn main() {
    let p = cwd() + "/foo";
    let h = env("HOME") + "/x";
    let n = len(list_dir("."));
    println(p + h + string(n));
    return 0;
}
"#;
    let f = write("lb09_res_str", src);
    let (code, _, err) = check(&f, &["--deny-warnings"]);
    assert_ne!(
        code, 0,
        "expected result-in-string warnings to fail --deny-warnings"
    );
    assert!(
        err.contains("concatenating a result with a string"),
        "expected Result + string warning:\n{err}"
    );
    assert!(
        err.contains("concatenating an option with a string"),
        "expected Option + string warning:\n{err}"
    );
    assert!(
        err.contains("passing a result directly to len()"),
        "expected len(Result) warning:\n{err}"
    );

    // `--allow result-in-string` silences the lint cleanly.
    let f2 = write("lb09_res_str_allow", src);
    let (code2, _, err2) = check(&f2, &["--deny-warnings", "--allow", "result-in-string"]);
    assert_eq!(
        code2, 0,
        "expected --allow result-in-string to pass:\n{err2}"
    );
}

#[test]
fn lb50_unterminated_let_anchors_on_unterminated_statement() {
    let src = "fn main() {\n    let win = true;\n    let wrapper = if win { \"a.bat\" } else { \"a.sh\" }\n    let gm = { \"code\": 1 };\n    println(wrapper + string(gm[\"code\"]));\n    return 0;\n}\n";
    let f = write("lb50_unterminated_let", src);
    let (code, _, err) = check(&f, &[]);
    assert_ne!(code, 0, "unterminated let must fail parse");
    assert!(
        err.contains(":3:"),
        "LB-50: diagnostic must anchor on line 3 (unterminated let), not line 4:\n{err}"
    );
    assert!(
        err.contains("expected ';' to end this let"),
        "LB-50: expected clear unterminated-let message:\n{err}"
    );
}

#[test]
fn lb31_bitwise_not_tilde_has_no_xor_literal_warning() {
    let src =
        "fn main() {\n    let a = ~5;\n    let b = ~0;\n    println(a + b);\n    return 0;\n}\n";
    let f = write("lb31_tilde_no_warn", src);
    let (code, _, err) = check(&f, &["--deny-warnings"]);
    assert_eq!(
        code, 0,
        "LB-31: `~5` must not trigger bitwise-xor-literal warning:\n{err}"
    );
}

#[test]
fn p6_3_unhoisted_loop_work_lint_catches_invariant_rmw_and_str_len_with_no_false_positives() {
    // 1. Invariant a[idx] read-modify-write inside a loop fires unhoisted-loop-work.
    let rmw_src = r#"fn main() -> int {
    let a = [0, 0, 0];
    let idx = 1;
    let k = 0;
    while k < 10 {
        a[idx] = a[idx] + k;
        k += 1;
    }
    return a[idx];
}
"#;
    let rmw_f = write("p6_3_rmw", rmw_src);
    let (code, _, err) = check(&rmw_f, &["--deny-warnings"]);
    assert_ne!(code, 0, "expected unhoisted-loop-work on a[idx] RMW");
    assert!(
        err.contains("unhoisted loop indexing"),
        "expected unhoisted loop indexing warning:\n{err}"
    );
    let (jcode, jout, jerr) = check(&write("p6_3_rmw_json", rmw_src), &["--json"]);
    assert_eq!(jcode, 0, "json check err={jerr}");
    assert!(
        jout.contains("\"lint\":\"unhoisted-loop-work\"") && jout.contains("\"code\":\"E1402\""),
        "expected E1402 / unhoisted-loop-work in --json output:\n{jout}"
    );

    // 2. Repeated len(s) on invariant string in loop condition fires unhoisted-loop-work.
    let len_src = r#"fn scan(s: string) -> int {
    let i = 0;
    let c = 0;
    while i < len(s) {
        c += 1;
        i += 1;
    }
    return c;
}
fn main() -> int { return scan("abc"); }
"#;
    let len_f = write("p6_3_len", len_src);
    let (code2, _, err2) = check(&len_f, &["--deny-warnings"]);
    assert_ne!(code2, 0, "expected unhoisted-loop-work on len(s) in cond");
    assert!(
        err2.contains("repeated 'len(s)'"),
        "expected repeated len(s) warning:\n{err2}"
    );

    // 3. --allow unhoisted-loop-work silences both warnings cleanly.
    let (allow_code, _, allow_err) = check(
        &write("p6_3_rmw_allow", rmw_src),
        &["--deny-warnings", "--allow", "unhoisted-loop-work"],
    );
    assert_eq!(allow_code, 0, "allow failed:\n{allow_err}");

    // 4. Clean hoisted versions (variant index a[k] += 1 and `let n = len(s)`) produce ZERO warnings.
    let ok_src = r#"fn ok_loops(s: string) -> int {
    let a = [1, 2, 3, 4];
    let k = 0;
    while k < 4 {
        a[k] = a[k] + 1;
        k += 1;
    }
    let acc = a[0];
    let n = len(s);
    let i = 0;
    while i < n {
        acc += 1;
        i += 1;
    }
    return acc;
}
fn main() -> int { return ok_loops("abcd"); }
"#;
    let ok_f = write("p6_3_clean", ok_src);
    let (ok_code, _, ok_err) = check(&ok_f, &["--deny-warnings"]);
    assert_eq!(ok_code, 0, "clean hoisted loops must not warn:\n{ok_err}");
}
