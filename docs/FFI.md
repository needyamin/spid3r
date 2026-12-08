# Native FFI (`extern fn`)

Calling C from a Spidr program. **AOT only** — the tree interpreter and the
bytecode VM reject `extern fn` outright, because they link nothing.

```spid3r
extern fn c_add(a: int, b: int) -> int;
extern fn c_hello(name: string) -> string;

fn main() {
    println(c_add(20, 22));      // 42
    println(c_hello("Ada"));     // Hello, Ada!
    return 0;
}
```

```console
$ clang -c cmath.c -o cmath.o
$ spid3r build app.matrix -o app --link-lib cmath.o
$ ./app
42
Hello, Ada!
```

## The declaration

```spid3r
extern fn <c_symbol>(<name>: <type>, …) -> <type>;
```

The name is the **C symbol**, verbatim — no `_` prefixes, no mangling, no
aliasing. When a module declaring `extern fn` is imported with an alias
(`import "mod" as np;`) or selective import (`import { f } from "mod";`),
the `extern fn` keeps its exact unprefixed C symbol name, and any `public extern fn`
is exposed on the namespace via a thin wrapper. Duplicate identical `extern fn`
declarations across multiple imported modules are deduplicated during AOT
lowering.

A `void` `extern fn` (one with no `-> <type>` return annotation) cannot be
used in a value-producing expression (`let x = sp_set(...);` or `s + sp_set(...)`)
and is rejected at check time (`error[semantic]`); call void `extern fn`
functions as standalone statements. A `;` ends the declaration; there is no body. `extern` is not a
reserved word, so existing programs that use it as an identifier are unaffected.

## The six types

Only these cross the boundary:

| Spidr | C | Notes |
| --- | --- | --- |
| `int` | `int64_t` / `long long` | 64-bit; not `int` |
| `float` | `double` | a Spidr `int` argument is accepted and widened |
| `bool` | `bool` / `_Bool` (1 byte) | `0` is false, anything else is true |
| `string` | `const char*` | UTF-8, NUL-terminated |
| `ptr` | `void*` | an opaque handle — see below |
| `usize` | `size_t` | 64-bit, ABI-identical to `int` |

Anything else — a list, a map, a class, a closure — is refused **at build time**
with the type named. Structs, callbacks and GC values across the boundary are
deliberately out of scope: they need a calling convention and an ownership story
that v1 does not define.

A parameter with no type is also an error: C has no untyped parameters.

## Pointers and sizes (`ptr`, `usize`)

A `ptr` value is a distinct **opaque pointer handle** (`Value::Ptr` /
`ValueV2::TAG_PTR`, `type_of(p) == "ptr"`). Returning C `NULL` from an
`extern fn -> ptr` normalizes to `null` (`sp_null() == null` is `true`, and
`null` is falsy while non-null `ptr` is truthy), and passing `null` or a `ptr`
to a `ptr` parameter sends the raw `void*` (`NULL` or the stored address).
Nothing is copied or freed around a `ptr` argument (unlike `string`, which is
copied into a C buffer and released after the call); the raw pointer travels
through untouched, and a non-null `ptr` return value is boxed by
`spid3r_value_from_ptr` without dereferencing.

`usize` exists so declarations read honestly against C headers: it is the
64-bit `size_t`, ABI-identical to `int`, and the checker treats it as `int`.
The checker treats `ptr` as opaque (`any`), while `spid3r_to_ptr` accepts only
`ptr` handles and `null` — passing an integer (`12345`), string, or other
non-handle value to a `ptr` parameter throws `expected pointer` at the call,
matching `expected integer` / `expected string` and preventing raw integer
handle forgery.

## What the marshalling costs

Every call copies its string arguments into temporary C buffers and frees them
as soon as the call returns. A string **returned** from C is copied into a Spidr
string and the C buffer is *not* freed — the callee may have returned a literal
or a static buffer, and freeing it would be a double free.

That means: a C function must not retain a pointer to a string argument after it
returns. If it needs to keep the data, copy it on the C side.

## Linking

`--link-lib` is repeatable. A bare name becomes `-l<name>` on Unix and
`<name>.lib` under MSVC; a path (containing `/` or `\`, or ending case-insensitively
in `.a`, `.lib`, `.so`, `.dylib`, `.o`, or `.obj`) is passed to the linker as given.

```console
$ spid3r build app.matrix -o app --link-lib m          # -lm
$ spid3r build app.matrix -o app --link-lib ../lib/libfoo.a
```

A symbol nothing defines is a **link error**, so the build fails and no binary
is produced:

```console
$ spid3r build app.matrix -o app
error[usage]: linking failed (…/link.exe):
spid3r_app.o : error LNK2019: unresolved external symbol no_such_symbol …
```

That is the point of resolving at build time rather than at run time: a missing
symbol can never reach a user as a crash.

## On the script engines

```console
$ spid3r run app.matrix
error[usage]: extern fn 'c_add' needs a native executable: the tree interpreter
cannot call C. Build with `spid3r build`.
$ echo $?
2
```

The rejection happens **before any statement runs**, on both engines, and exits
`2` (usage). The alternative — defining a body-less function — would return
`null` and fail somewhere unrelated, which is the one outcome worse than an
error. `docs/ENGINE_CONTRACT.md` explicitly permits a backend to reject a
construct it cannot implement.

## Trust

FFI is **tier T5**: trusted code. A C function runs in the process with full
authority — it can read files, open sockets, corrupt memory. There is no sandbox
and there cannot be one; the library is native machine code. Treat a linked
library exactly as you would treat linking it into any other program. The
pointer boundary does not change this: a `ptr` handle carries the full authority
of the memory it points into, and no capability filter can revoke it after the
fact.

`--sandbox` (a policy filter over the built-in natives of the script engines,
docs/SECURITY.md) does not apply to an AOT binary: a compiled executable links
its C libraries directly and runs with the full authority of its user. Within
the interpreter and VM, `extern fn` — including the new `ptr`/`usize` forms —
is rejected outright with `error[usage]`, so the sandboxed engines never gain a
pointer path they cannot gate. Untrusted third-party code should run in a
separate OS-isolated process (containers, seccomp, job objects) or as a pure
`.matrix` script under `Engine::deny_all()` with a tight execution budget.

## Register-Class POD Structs & Varargs (R9.1)

- **Structs by value:** `class` declarations with no parent and `1` or `2` typed scalar fields (`int`, `float`, `bool`, `usize`, `ptr`) can cross `extern fn` parameters and return values by value (Win64 `i64` / `ptr`+`sret` and SysV `struct` ABI). Non-POD or larger classes are refused at build time.
- **Varargs:** `extern fn printf(fmt: string, ...) -> int;` accepts trailing variadic arguments (`int`, `float`, `string`, `ptr`; `bool` promoted to `int`).

## C Callbacks into Spid3r (R9.2)

- `ffi_callback(fn_val, "fn(int, int) -> int") -> ptr` emits an `extern "C"` thunk slot holding the Spid3r closure (`int`, `float`, `bool`, `string`, `ptr`, `usize`, `void`).
- **Lifetime & exceptions:** the callback closure slot lives for the process lifetime in AOT; if a callback executes `throw`, the thunk returns a zero/null sentinel to C and the enclosing `extern fn` call re-raises it through `try`/`catch`. Rejected on `tree` and `vm` with `error[usage]` (`exit 2`).

## Runtime Dynamic Loading (`--allow-dlopen`, DP-5)

- `dl_open(path)`, `dl_sym(lib, symbol)`, `dl_call(fn_ptr, sig, ...args)`, and `dl_close(lib)` are **disabled by default** and require passing `--allow-dlopen` to `spid3r build` (refused at build time otherwise, and rejected on `tree`/`vm`/`--sandbox`).

## Not implemented

| Feature | Why not |
| --- | --- |
| Non-POD / large structs (>2 scalar fields) | rejected at build time until full target layout tables are added |
| C++ symbols | name mangling is compiler-specific |
| Calling C from `spid3r run` | the tree/VM link nothing — by design |

## Files

| Path | What |
| --- | --- |
| `src/parser/mod.rs` | parses `extern fn …;` and trailing `...` varargs |
| `src/native/ir.rs` | `declare_externs`, `compile_extern_call`, POD structs, `ffi_callback`, `dl_call` |
| `src/native/rt.rs` | `spid3r_to_*`, `spid3r_struct_box`, `spid3r_dl_open`/`sym`/`close` |
| `src/native/link.rs` | `--link-lib`, `--allow-dlopen`, `--freestanding`, `--sysroot`, `--emit-obj` |
| `tests/ffi.rs` | round trip, POD structs, varargs, callbacks, `dlopen`, engine rejection |
