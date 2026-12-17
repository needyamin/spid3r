# Spid3r Grammar

EBNF for the parser. One `program` is one `.matrix` file. This grammar was frozen
before the parser was written (Phase 0); a reviewer can implement the parser from
this document without guessing.

```
program        = { import } { declaration } ;

import         = "import" string [ "as" ident ] ";"
               | "import" "{" ident [ "as" ident ] { "," ident [ "as" ident ] } "}"
                 "from" string ";" ;

declaration    = { decorator } ( fnDecl | classDecl | enumDecl | interfaceDecl | statement ) ;

decorator      = "@" ident [ "(" [ args ] ")" ] ;

fnDecl         = [ visibility ] [ "async" ] "fn" ident "(" [ params ] ")"
                 [ "->" type ] block ;

classDecl      = [ visibility ] [ "abstract" ] "class" ident [ "extends" ident ]
                 [ "implements" ident { "," ident } ] "{" { member } "}" ;

enumDecl       = [ visibility ] "enum" ident "{" [ enumVariant { "," enumVariant } ] "}" ;
enumVariant    = ident [ "(" [ ident { "," ident } ] ")" ] ;

member         = fieldDecl | methodDecl ;

fieldDecl      = [ visibility ] "let" ident [ ":" type ] ";" ;

methodDecl     = [ visibility ] [ "abstract" ] [ "async" ] "fn" ident "(" [ params ] ")"
                 [ "->" type ] ( block | ";" ) ;

interfaceDecl  = "interface" ident "{" { ifaceMethod } "}" ;

ifaceMethod    = "fn" ident "(" [ params ] ")" [ "->" type ] ";" ;

params         = param { "," param } ;
param          = "self" | ident [ ":" type ] [ "=" literal ] ;
(* defaults are trailing-only (parser-enforced) and must be constant literals;
   omitted trailing arguments are filled from them at the callee *)

type           = singleType { "|" singleType } ;   (* union, e.g. int | string *)
singleType     = ( ident | "null" ) [ "<" type ">" ] [ "?" ] ;   (* "?" = nullable *)

statement      = letStmt | constStmt | ifStmt | whileStmt | forStmt
               | returnStmt | breakStmt | continueStmt | yieldStmt | block | spawnStmt
               | tryStmt | throwStmt | exprStmt ;

yieldStmt      = "yield" [ expr ] ";" ;

letStmt        = "let" ident [ ":" type ] [ "=" expr ] ";" ;
constStmt      = "const" ident [ ":" type ] "=" expr ";" ;

ifStmt         = "if" expr block { "elif" expr block } [ "else" block ] ;
whileStmt      = "while" expr block ;

forStmt        = "for" ident "in" expr block
               | "for" "let" ident "=" expr ";" expr ";" expr block ;

returnStmt     = "return" [ expr ] ";" ;
breakStmt      = "break" ";" ;
continueStmt   = "continue" ";" ;

spawnStmt      = "spawn" fnLit ";" ;            (* the operand must be a fn literal;
                                                  a `spawn` expression is also
                                                  accepted in unary position *)

tryStmt        = "try" block [ "catch" ( "(" ident ")" | ident ) block ] [ "finally" block ] ;
                                                (* at least one of catch/finally
                                                  is required *)
throwStmt      = "throw" expr ";" ;

block          = "{" { statement } "}" ;
exprStmt       = expr ";" ;
```

## Expressions

Pratt parser. Precedence, tightest first:

1. calls, indexing, field access, method calls (postfix)
2. unary `not`, unary `-`
3. `as` casts (`x as int`, `x as float`, `x as string`, `x as bool` — binds tighter than `*`, Rust-style; `string as bool` / `bool(string)` strictly accepts trimmed case-insensitive `"true"` or `"false"` and errors on any other string, unlike `if` truthiness)
4. `*` `/` `%`
5. `+` `-`
6. comparisons `==` `!=` `<` `<=` `>` `>=`
7. `and`
8. `or`
9. assignment (right associative, lowest)

```
expr           = assignment ;

assignment     = target assignOp expr
               | "await" expr
               | coalesceExpr ;

target         = ident
               | postfix "[" expr "]"            (* index assignment *)
               | postfix "." ident ;             (* field assignment, e.g. self.id *)

assignOp       = "=" | "+=" | "-=" | "*=" | "/=" | "%=" ;

coalesceExpr   = orExpr { "??" orExpr } ;
orExpr         = andExpr { "or" andExpr } ;
andExpr        = bitorExpr { "and" bitorExpr } ;
bitorExpr      = bitxorExpr { "|" bitxorExpr } ;
bitxorExpr     = bitandExpr { "^" bitandExpr } ;
bitandExpr     = cmpExpr { "&" cmpExpr } ;
cmpExpr        = shiftExpr { cmpOp shiftExpr } ;
cmpOp          = "==" | "!=" | "<" | "<=" | ">" | ">=" ;
shiftExpr      = addExpr { ("<<" | ">>") addExpr } ;
addExpr        = mulExpr { ("+" | "-") mulExpr } ;
mulExpr        = asExpr { ("*" | "/" | "%") asExpr } ;
asExpr         = unary { "as" castType } ;   (* desugars to int()/float()/
                                                  string()/bool() *)
castType       = "int" | "float" | "string" | "bool" ;

unary          = "not" unary | "-" unary | postfix ;

postfix        = primary { call | index | field | method | optField | "?" } ;
call           = "(" [ args ] ")" ;
index          = "[" expr "]" ;
field          = "." ident ;
method         = "." ident "(" [ args ] ")" ;
optField       = "?" "." ident ;          (* null-safe field read *)
propagate      = expr "?" ;               (* return the failure, else unwrap *)
args           = arg { "," arg } ;
arg            = expr | namedArg ;
namedArg       = ident ":" expr ;   (* reordered to positional form by lower *)

primary        = intLit | bigintLit | floatLit | stringLit | "true" | "false" | "null"
               | ident | listLit | tupleLit | fnLit | "new" ident "(" [ args ] ")"
               | "super" | ifExpr | matchExpr | parenExpr ;

(* `(e)` parenthesizes; `(a, b, c)` is a tuple literal, `(e,)` a one-element
   tuple and `()` the empty tuple — all desugared to the `tuple(...)` builtin *)
parenExpr      = "(" expr ")" ;
tupleLit       = "(" [ [ expr ] "," [ args ] ] ")" ;

(* `if` in value position; a branch's last expression may omit its `;`.
   The condition is a plain `expr` — parentheses are optional. `elif` and
   `else if` chains are both accepted, and map literals (`{ "k": v }` or
   sole-value `{}`) inside branches are disambiguated from blocks. *)
ifExpr         = "if" expr valueBlock { ( "elif" | "else" "if" ) expr valueBlock } [ "else" valueBlock ] ;

(* `match` is an expression; in statement position its trailing `;` is optional *)
matchExpr      = "match" "(" expr ")" "{" arm { [ "," ] arm } "}" ;
arm            = pattern [ "if" expr ] "=>" ( valueBlock | expr ) ;
pattern        = "_" | ident | literal
               | { ident "." } ident [ "(" [ pattern { "," pattern } ] ")" ] ;

listLit        = "[" [ args ] "]" ;
fnLit          = [ "async" ] "fn" "(" [ params ] ")" block ;
```

`await` binds at unary strength: `await t` parses, `await t.field` parses as
`await (t.field)`. A statement that is only an `await` still needs its `;`.

## Notes that the parser enforces

- `else` always belongs to the nearest unfinished `if` (no dangling-else
  ambiguity: `else` may only directly follow an if-block or an elif-block).
  `else if (c) { … }` is accepted as a synonym for `elif (c) { … }` and the two
  may be mixed in one chain.
- The `[]` operator accepts a negative index on a list, tuple or string: `-1` is
  the last element and `-len` the first. Method arguments (`remove`, `insert`,
  `slice`) take non-negative indices only.
- A `let` inside a C-style `for` header consumes no trailing `;` beyond the one
  written in the header.
- The parenthesized `for` form accepts one or two variables:
  `for (k, v) in map` and `for (x) in list` are both `for-in`; the bare
  `for x in list` is unchanged.
- Method names may be any identifier, including the shared verbs `len`, `push`,
  and `get`; those are not keywords, so `item.get(0)` and `map.get("k")` both
  parse.
- Index assignment targets `list`, `vec`, `matrix`, `hash_table`, and `map`
  (`m[k] = v` is an alias for `m.set(k, v)`). The semantic pass rejects it on
  every other type.
- A float literal may carry an exponent: `1.5e3`, `1e-5` and `2E+4` all lex
  as one float token. The `e`/`E` must be followed (after an optional `+` or
  `-`) by at least one digit, so `1e` is the int `1` followed by the
  identifier `e`, and `1elif` is `1` then `elif`. A float literal too large
  for an `f64` is a lexer error, never an infinity or a panic.
- Integer literals may carry a radix prefix: `0x`/`0X` (hex), `0o`/`0O`
  (octal), `0b`/`0B` (binary), each followed by at least one digit of that
  radix. Underscores may separate digits in any digit run — decimal, radix,
  fraction, or exponent (`1_000`, `0xDEAD_BEEF`, `1_0.5_0`) — and must sit
  between two digits. A prefix without a digit is not a radix literal:
  `0x` lexes as the decimal `0` followed by the identifier `x`, matching the
  `1elif` rule above.
- String literal escapes are `\n`, `\r`, `\t`, `\\`, `\"`, and the Unicode
  escapes `\u{XXXXXX}` / `\uXXXX`. The braced form takes 1–6 hex digits and
  names any Unicode scalar value (`"\u{1F600}"` is 😀, `"\u{7e}"` is `~`);
  surrogates and values above `U+10FFFF` are lexer errors. The four-digit
  form follows JSON: exactly 4 hex digits, and a high surrogate must be
  followed by a `\uXXXX` low surrogate — the pair combines into one astral
  character (`"\uD83D\uDE00"` is also 😀). A lone or mismatched surrogate is
  a lexer error. This closes the asymmetry with the JSON layer, whose reader
  has always accepted `\uXXXX`; identifiers are ASCII
  (`[A-Za-z_][A-Za-z0-9_]*`).
- A string literal may contain interpolation holes: `{name}` or `{obj.field}`
  with **no whitespace** inside the braces. `"hi {name}"` desugars at parse time
  to `"hi " + string(name)`, so a hole is an ordinary expression to the checker
  (an unknown name is reported as `unknown name 'x'`). Anything else starting
  with `{` is literal text — `"{ x }"`, `"{{ user }}"`, `"{}"` and `"{0}"` all
  stay as written, which keeps the stdlib template syntax working. There is no
  `{{` escape: a hole is recognised only when `{` is followed immediately by an
  identifier.
- `??` binds looser than `or` and tighter than assignment; `?.` is postfix.
  `??` is **null**-coalescing: the right side is evaluated
  only when the left side is `null`. `none` is an option value, not null, so
  `none ?? fallback` yields `none`; use `.unwrap_or(fallback)` for options.
  Both, and the value-position `if`, are rewritten by `crate::lower` into a
  temporary plus statements before any backend sees them, so they cost no engine
  support. A `while` condition that needs such a temporary keeps its
  once-per-iteration semantics (it becomes `while (true) { <prelude>; if (not c)
  { break } … }`).
- A branch block of a value-position `if` may omit the `;` after its final
  expression, because that expression is the branch's value. Everywhere else an
  expression statement still needs its `;`.
- `let (a, b) = expr;` destructures a list/tuple; it lowers to one `let` per
  name sharing a temporary, so the value is evaluated once. `for (k, v) in m`
  walks a map's entries and lowers to a key loop with a lookup in the body.
- `spawn` takes any expression that evaluates to a function (`spawn work`,
  `spawn closure_var`), not just a `fn` literal.
- `enum Name { A, B(x), C(x, y) }` declares a sum type. Each variant becomes a
  constructor function (`A()`, `B(1)`) returning a map with a `__tag` key, and
  `Name` itself is bound as a `const` namespace map exposing unit variants as
  values (`Name.A`) and payload variants as constructors (`Name.B(1)`). Both
  `Name` and its variant constructors inherit the enum's `public` visibility
  across `import`. A `match` compiles to a chain of guarded `if`s and accepts
  both qualified (`Name.A`, `Name.B(x)`) and unqualified (`A`, `A()`, `B(x)`)
  variant patterns: arms are tried in order and a failed guard falls through to
  the next arm. A match that names variants of one enum and has no `_`/binding
  arm must cover every variant (a semantic error otherwise); otherwise an
  unmatched value throws at run time.
- Expression/statement nesting is capped at 64 levels; deeper input is a parser
  diagnostic, never a stack overflow.
- Bitwise `& | ^ << >>` follow C precedence and are desugared to the natives
  `bit_and`, `bit_or`, `bit_xor`, `shl`, `shr`, so they are not separate opcodes.
  They require `int` operands; a shift amount outside `0..=63` is an error.
- A `public`/`private` prefix is accepted before any top-level declaration
  (`fn`, `class`, `interface`, `let`, `const`); class bodies additionally accept
  a constructor shorthand `new(params) { ... }` and a C-style `for let` header
  may omit the initializer or carry a type annotation.
- Inside a class body, a member without an explicit `public`/`private` prefix
  is **private** — including a method that overrides a public parent method.
  Write `public` on every member meant to be called from outside.
- `super` is valid only inside a class method or constructor:
  `super(args)` runs the parent class's constructor on the current instance,
  `super.name(args)` calls the parent class's implementation of `name` with
  the current instance as the receiver. The lookup starts at the parent of
  the class where the method is written, so a subclass that does not override
  a method still reaches the grandparent implementation. `super` used anywhere
  else is a semantic error, as is calling a method the parent does not have
  or passing the wrong number of arguments. The AOT backend does not support
  `super` yet (`--engine vm` runs it).
- `self` may appear only as a parameter name and inside method bodies.
- **Gradual / erased container type annotations (`V14`):** Parameterized container annotations such as `list<int>`, `map<string, int>`, or `option<string>` are checked **statically** by the semantic pass (`spid3r check`) and erased at runtime (collections remain dynamically typed at runtime, and unannotated callers or dynamic `any` values are not runtime-checked on container mutation). Validate untrusted dynamic payloads explicitly before inserting if runtime enforcement is required.

## Numeric edge cases

All three engines (tree interpreter, bytecode VM, and LLVM AOT) enforce the same
deterministic arithmetic rules:

- **Integer arithmetic is checked:** Signed 64-bit integer arithmetic (`+`, `-`, `*`, `/`, `%`, unary `-`, `abs`) is checked and throws a catchable runtime error on overflow (no silent two's-complement wraparound), including `i64::MIN / -1` and `i64::MIN % -1`. Integer division and modulo by zero (`1 / 0`, `1 % 0`) throw a catchable `"division by zero"` runtime error.
- **Float arithmetic is unchecked IEEE-754, including mixed `int`/`float`:** As soon as either operand is a `float`, the `int` operand is widened to `f64` and the operation is an ordinary IEEE-754 `f64` operation with no runtime error or warning. `1.0 / 0.0` is `inf()`, `-1.0 / 0.0` is `-inf()`, `0.0 / 0.0` and `1.0 % 0.0` are `nan()`, and `inf() - inf()` / `0.0 * inf()` propagate `nan()` through later arithmetic and comparisons. This is intentional (float is IEEE-754 `f64`): test results with `is_nan(x)` / `is_inf(x)` (or `x != x` for NaN) when non-finite values are unacceptable. Conversion back to integer (`int(nan())`, `int(inf())`) still throws.
- **NaN comparisons and sorting:** Following IEEE-754, `nan() == nan()` is `false`, `nan() != nan()` is `true`, and ordered comparisons (`<`, `<=`, `>`, `>=`) involving `nan()` return `false` (they do not throw). Natural `list.sort()` / `sorted()` / `argsort()` place `NaN` deterministically last without panicking.
- **Non-finite floats and serialisation:** `json_write` / `json_stringify` reject non-finite floats by default with a catchable `json_write: float <v> cannot be written as JSON (non-finite)` error rather than emitting invalid JSON; pass `opts["allow_nan"] = true` to serialise `NaN`/`±inf` as `null`. `string(nan())` prints `NaN` and `string(inf())` prints `inf`. Integer-to-float conversion and float literals never produce a non-finite value silently: an out-of-range float literal is a lexer error.
- **Bitwise shift range:** `<<` and `>>` require integer operands and a shift amount in `0..=63`; negative shifts or shifts `>= 64` throw a catchable runtime error.
