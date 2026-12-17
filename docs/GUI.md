# Spid3r GUI layer

`spid3r gui` runs a Spid3r program inside a desktop window with an embedded
webview — the program is the "app", the page is the UI. It lives behind the
`gui` Cargo feature (`wry` + `tao`), which is **on by default**; build with
`--no-default-features` for the zero-dependency core. See
[BUILDING.md](BUILDING.md).

```
cargo run -- gui app.matrix
```

## The model

1. **The program runs first.** `spid3r gui prog.matrix` parses and
   semantically checks the program, then runs it on the tree interpreter
   (the most feature-complete engine). `spid3r gui prog.matrix --engine vm`,
   or any `.matrixc` argument, runs it on the bytecode VM instead — same
   natives, same bridge, and the engine the shipped `.matrixc` payload uses.
   The program *builds the UI*: it
   registers handlers with `gui_on` and queues initial JavaScript with
   `gui_eval` / `gui_set_html`. Nothing touches the window yet.
2. **A window opens.** A `tao` window with a `wry` webview shows a page: the
   built-in default page, or your own with `--html page.html` (served over
   `spid3r://app/`, see below). Before any page script runs, the bridge script
   below is injected.
3. **`ready` fires.** When the page finishes loading (`PageLoadEvent::Finished`),
   the `ready` event is dispatched and every queued JavaScript command is
   evaluated in order. JavaScript queued during Phase 1 or by background `spawn`
   tasks is buffered until `PageLoadEvent::Finished` so it never races initial
   DOM construction.
4. **The page talks back.** JS calls either `window.spid3r.emit(event, payload)`
   (fire-and-forget event to `gui_on`) or `await window.spid3r.invoke(method, args)`
   (correlated bidirectional Promise RPC to `gui_ipc_handle`). The window's event
   loop decodes string payloads (including RFC 8259 UTF-16 surrogate pairs)
   directly and preserves non-string JSON values (objects, arrays, numbers,
   booleans, `null`) as JSON text strings for `gui_on` (parseable with
   `json_parse(payload)`) or decoded runtime values for `gui_ipc_handle`,
   dispatches each call to its registered handler on the OS main thread,
   resolves/rejects `invoke` Promises (returning `ok(v)` or a plain value
   resolves with JSON; `err(msg)` or throwing rejects), and evaluates any queued
   JavaScript.

On Windows WebView2, `spid3r://app/` is served over the `https` scheme
(`https://spid3r.app`) so `window.isSecureContext === true` and secure-context
APIs (`window.crypto.subtle`, `navigator.clipboard`) work out of the box.
Both `spid3r gui` and `spid3r-control` also load the executable's embedded PE
icon resource (`#1`) as the default window and taskbar icon unless overridden
with `--icon` or `gui_icon(path)`.

Because the interpreter runs before the window exists, `gui_*` calls made
during setup are queued and replayed at step 3.

## `--html` and the served root

`--html <path>` may be absolute or relative to the working directory. The page
and its assets are served over `spid3r://app/`, not `file://`, and the served
root depends on where the page is:

- a page **under** the working directory keeps the working directory as the
  root, so `../data.json` from `ui/index.html` resolves exactly as it did under
  `file://`;
- a page **outside** it — the usual case for an absolute path, or
  `--html ../site/page.html` — is served with its own directory as the root, so
  its sibling assets stay reachable.

Both roots are canonicalised before use, and the entry is *derived* from the
resolved path rather than copied from the command line. A relative `--html`
that climbed out of the working directory used to reach the server as a `..`
path segment, which the traversal check refused: the window came up blank with
no diagnostic, even though the file existed.

## The bridge script

Injected before any page script:

```js
window.spid3r = (function () {
  var nextId = 1;
  var pending = Object.create(null);
  function __reply(id, ok, payload) {
    var entry = pending[id];
    if (!entry) return;
    delete pending[id];
    if (ok) entry.resolve(payload);
    else entry.reject(new Error(typeof payload === 'string' ? payload : String(payload)));
  }
  return {
    emit: function (event, payload) {
      window.ipc.postMessage(JSON.stringify({ event: event, payload: payload }));
    },
    invoke: function (method, args) {
      return new Promise(function (resolve, reject) {
        var id = nextId++;
        pending[id] = { resolve: resolve, reject: reject };
        window.ipc.postMessage(JSON.stringify({
          id: id,
          invoke: String(method),
          args: args === undefined ? null : args
        }));
      });
    },
    __reply: __reply
  };
})();
```

The built-in page contains `<div id="spid3r-root">`, the element
`gui_set_html` replaces. A custom `--html` page should contain the same id.

## Language natives

| Native | Effect |
| --- | --- |
| `gui_eval(js)` | Evaluate `js` in the page, in order. |
| `gui_set_html(html)` | Set `#spid3r-root`'s content (JSON-quoted into the JS command). |
| `gui_on(event, handler)` | Call `handler(event, payload)` (or `handler(payload)` when `handler` takes 1 parameter) for every `event` the page emits. Re-registering replaces. Handlers taking 0 or >= 3 required parameters are rejected at registration. Parameters the handler does not read never trigger the unused-parameter lint; prefixing unused parameters with `_` also works. |
| `gui_emit(event, payload)` | Queue an event as if the page emitted it (program-driven UI updates; also how tests drive handlers). |
| `gui_ipc_handle(method, handler)` | Register a synchronous bidirectional RPC handler invoked from JS via `await window.spid3r.invoke(method, args)`. Accepts a 1-arg `(args)` or 2-arg `(method, args)` handler; returning `ok(v)` or a plain value resolves the JS Promise with JSON, while `err(msg)` or throwing rejects it. |
| `gui_ipc_handle_async(method, handler)` | Register a deferred async RPC handler `(req_id, args)` so background `spawn` tasks can settle `window.spid3r.invoke` later via `gui_ipc_reply(req_id, value)` or `gui_ipc_reject(req_id, msg)`. Throwing or returning `err(msg)` synchronously auto-rejects if still pending. |
| `gui_ipc_reply(req_id, value)` | Settle a pending `gui_ipc_handle_async` call (serializes plain values/unwraps `ok`/`err` to JSON and escapes `U+2028`/`U+2029`); returns `true` once and `false` if already settled or unknown. |
| `gui_ipc_reject(req_id, message)` | Reject a pending `gui_ipc_handle_async` call with `message`; returns `true` once and `false` if already settled or unknown. |
| `gui_send(event, value)` | Push a JSON-serialized structured value to page listeners subscribed via `window.spid3r.on(event, fn)` / `off(event[, fn])`. |
| `gui_blob_put(bytes_or_str[, mime])` | Store an in-memory binary/string payload (caps: 64 MiB single, 128 MiB total, 256 blobs) served on-demand over `spid3r://app/__ipc_blob/<token>` (and `https://spid3r.app/__ipc_blob/<token>` on Windows WebView2) with `Cache-Control: no-store` and `206` Range support; returns `ok(url_path)`. |
| `gui_blob_delete(url_path)` | Delete an in-memory blob created by `gui_blob_put`; returns `ok(true)` if removed or `ok(false)` if absent. |
| `gui_title(text)` | Window title (read when the window opens and applied live; default `spid3r gui`). |
| `gui_icon(path)` | Set the window & taskbar icon from a `.ico` or `.png` file (disk path or embedded `--payload` entry). |
| `gui_size(w, h)` | Set logical window size (default `920×640`). |
| `gui_min_size(w, h)` | Set minimum logical window size (default `320×200`). |
| `gui_maximize([bool])` | Maximize (default `true`) or unmaximize the window. |
| `gui_minimize([bool])` | Minimize (default `true`) or restore the window. |
| `gui_position(x, y)` | Move the window to logical screen coordinates `(x, y)`. |
| `gui_center()` | Center the window on its current/primary monitor. |
| `gui_always_on_top(bool)` | Keep the window above other windows. |
| `gui_fullscreen(bool)` | Enter or exit borderless fullscreen mode. |
| `gui_resizable(bool)` | Enable or disable user resizing. |
| `gui_decorations(bool)` | Show or hide native window decorations/titlebar. |
| `gui_theme(mode)` | Set native titlebar theme (`"light"`, `"dark"`, or `"system"`). |
| `gui_bg_color(hex)` | Set webview background color (`#RGB`, `#RRGGBB`, or `#RRGGBBAA`), eliminating white startup flash when called in Phase 1. |
| `gui_devtools(bool)` | Enable/open or close WebView DevTools (requires `--devtools` or `gui_devtools(true)` in release builds). |
| `gui_cancel_close()` | Cancel a pending window close from inside a `before_close` or `close` handler. |
| `gui_close()` | Programmatically close the GUI window. |
| `gui_clipboard_read()` | Read UTF-8 text from the OS clipboard (policy-gated). |
| `gui_clipboard_write(text)` | Write UTF-8 text to the OS clipboard (policy-gated). |
| `gui_open_url(url)` | Open an allowlisted external URL (`http://`, `https://`, `mailto:`) in the OS default handler (policy-gated). |
| `gui_file_dialog([opts])` | Native OS open-file dialog returning selected path or `null` (policy-gated). |
| `gui_save_dialog([opts])` | Native OS save-file dialog returning selected path or `null` (policy-gated). |
| `gui_folder_dialog([opts])` | Native OS directory picker returning selected path or `null` (policy-gated). |
| `gui_message_dialog(title, message[, level])` | Native OS alert/message dialog (policy-gated). |
| `gui_notify(title, body)` | Native desktop notification (policy-gated). |

The 8 OS desktop controls (`gui_clipboard_*`, `gui_open_url`, `gui_*_dialog`, `gui_notify`) are hard-denied under `--sandbox`, `security.deny_filesystem`, or `security.deny_process`, and are also covered by `Engine::deny(Capability::Gui)` for embedders. `gui_icon` (which reads a disk path) is guarded by `security.basedir` and denied under `--sandbox` / `security.deny_filesystem`. Window-control natives (`gui_title`, `gui_size`, `gui_position`, `gui_*`, …) and `gui_blob_put`/`gui_blob_delete` act only on the app's own window and in-memory blob table, so they stay available under `--sandbox` so a sandboxed GUI can still render; under `--sandbox` the GUI process is still blocked from OS clipboard, URL-launching, native dialogs, notifications, and disk icon reads (audit GUI-02).

CLI window options on `spid3r gui` (or `sp gui`): `--icon <path>`, `--width <px>`,
`--height <px>`, `--min-size <WxH>`, `--maximized`, `--fullscreen`,
`--theme <light|dark|system>`, `--bg-color <#hex>`, `--devtools`, `--clipboard` / `--no-clipboard`, `--media-capture` / `--no-media-capture` (camera/mic/display capture permission, default off and auto-denied under `--sandbox`), and `--zoom`. Both `spid3r://app/` disk assets (`File::seek`) and `/__ipc_blob/<token>` blobs honor RFC 9110 `Range: bytes=...` (`206 Partial Content` / `416`) so large local media seeks without loading whole files into RAM.

Window lifecycle events dispatched to `gui_on(...)` when registered:
`ready`, `before_close` / `close` (opt-in cancellation via `gui_cancel_close()`),
`resize` (`{"width":W,"height":H}`), `focus` (`{"focused":bool}`),
`theme_changed` (`{"theme":"dark"|"light"}`), and `file_drop` / `drop`
(`{"paths":[...],"x":X,"y":Y}`).

All GUI natives validate argument types and arities cleanly (wrong types and
arities are runtime errors, not panics). There is no DOM binding layer: the
program speaks JavaScript, exactly like a web app would.

## Dry-run mode

```
spid3r gui prog.matrix --dry-run
```

Replays the whole bridge **without opening a window**: handlers are
dispatched, a `ready` event is injected, and every queued JavaScript command
is printed as `js: …` instead of evaluated. This is what
`tests/gui_tests.rs` asserts against — a real window cannot be driven
headlessly — and it doubles as a debugging aid.

```
$ spid3r gui app.matrix --dry-run
js: document.getElementById('count').textContent = "clicks: 1";
js: document.getElementById('count').textContent = "clicks: 2";
js: document.getElementById('spid3r-root').innerHTML = "<button id="go" onclick="window.spid3r.emit('click','go')">click me</button> <span id="count"></span>";
js: document.getElementById('count').textContent = "clicks: 2";
```

## Where GUI programs live

GUI programs are kept **outside** the flat `examples/` set on purpose:
`spid3r test` and the differential suite run every flat `examples/*.matrix`
on all three engines (tree, VM, `exec`), and a GUI program cannot run without
a window.

## Threading, lifecycle, and safety

The webview IPC callback and background `spawn` tasks may run on different OS
threads than the UI loop, so the bridge is a `Mutex`-guarded process-global
whose pushes (`gui_eval`, `gui_emit`, `gui_title`) wake the window loop directly.
Every runtime value is `Arc`-based, so handler closures cross that boundary
safely. All handler invocation happens on the window's thread — no `unsafe`, no
data races. A handler that fails prints its diagnostic (with source file and
line) to stderr; the window stays up. Closing the window sets
`shutdown_requested()`, and calling `request_shutdown()` closes the window loop
and waits for background tasks to finish.

## Packaging a desktop app

### Recommended: single-file `spid3r-gui` bundler (`spid3r bundle`)

Spid3r ships a slim, LLVM-free **`spid3r-gui`** runner binary alongside the
toolchain (`Cargo.toml`, `src/gui_main.rs`). Using the bundler is the
recommended way to package desktop apps:

```bash
spid3r bundle app.matrix --target desktop --single-file
```

`spid3r bundle --target desktop --single-file` (as well as native OS installers
such as `--format exe|nsis|msix|app|dmg|deb|appdir|appimage`) compiles your
`.matrix` project and imports to bytecode-only `.matrixc`, embeds `app_meta.json`,
UI assets, and pure-Rust multi-size icons, patches Windows PE resources
(`RT_ICON`, `VS_VERSIONINFO`, PerMonitorV2 manifest), and appends an optionally
Ed25519-signed `SPID3R-PAYLOAD` trailer — booting **in-process** with zero
temp-disk extraction and zero child-process spawn.

### Lower-level alternative: `spid3r build` launcher + `--bundle-runtime`

`spid3r gui` opens the window, but the `spid3r` executable itself is a console
program: on Windows it brings up a terminal window and carries the default
toolchain icon. `spid3r build` closes that gap:

```bash
spid3r build app.matrix -o App.exe --release --icon app.ico --subsystem windows
```

| Flag | Effect |
| --- | --- |
| `--icon <path.ico>` | Embeds the icon as `RT_ICON` + `RT_GROUP_ICON`; every size in the file is kept. |
| `--subsystem windows` | PE subsystem `2` (GUI) instead of `3`, plus `-entry:mainCRTStartup`. Windows allocates no console. Windows-only; ignored by the ELF/Mach-O linkers. |
| `--allow-gui` | Build a program that uses GUI natives even though the AOT runtime does not link the bridge. |
| `--embed <path>` | Appends a file or directory inside the source tree to the executable so `gui --payload` can run it in place. Repeatable; relative paths resolve beside the source; paths outside the source directory are rejected (use `--staging`). |
| `--staging <path>` | Appends an external build/staging file or directory to the payload, re-rooting its contents into the payload root (repeatable). |
| `--bundle-runtime` | Also appends the running `spid3r` executable, so the app starts its own runtime copy on a machine with no Spid3r installed. Implies a payload. |
| `--product-name` / `--version` | `RT_VERSION` metadata (Properties → Details). |

Because the AOT runtime registers the standard library but not the GUI bridge,
`gui_on` and friends resolve to `null` in the native binary. The supported shape
is therefore a **launcher**: the executable does its startup work, then hands
the program to the installed `spid3r gui` runtime.

```matrix
fn launch() {
    // The working directory is NOT this program's folder when Windows starts
    // it from a shortcut, the Run dialog, a scheduled task, or Start-Process.
    let self_path = exe_path().unwrap_or("");
    if self_path != "" { chdir(dirname(self_path)); }

    spawn_process("spid3r", ["gui", "--payload", self_path],
                  map("hidden", true)).unwrap();
}
```

Two details decide whether the window ever appears:

- **Anchor the working directory.** A GUI-subsystem process that resolves
  `ui/index.html` against an inherited directory finds nothing and exits with no
  message — it has no console to print to. `exe_path()` + `chdir(dirname(...))`
  fixes it.
- **Hide the handoff.** Without `map("hidden", true)` the child inherits a
  console and flashes a terminal (`CREATE_NO_WINDOW` on Windows; ignored
  elsewhere).

### Putting the app inside the executable

The launcher needs `spid3r` installed (or on `PATH`), and the GUI engine is an
interpreter — it reads the program source at startup. Both are why a naive
`spid3r build` output cannot travel alone: move the exe and the source it was
compiled from is left behind.

`--embed` closes that gap by appending the source and assets to the executable:

```bash
spid3r build app.matrix -o App.exe --allow-gui --subsystem windows \
    --embed app.matrix --embed ui
```

Relative `--embed` paths resolve beside the source file, and the embedded names
keep that layout (`ui/index.html`, `ui/app.js`). `spid3r gui --payload App.exe`
then reads them out of the binary and serves `ui/` from memory over the
`spid3r://app/` protocol — no temp directory, no sidecar files. If the payload
embeds no `.html` page and `--html` is omitted, `gui --payload` falls back to
the built-in bridge page (so `gui_set_html(...)` apps work without a separate
HTML file). If multiple programs are embedded without a `main.matrixc` /
`main.matrix` entry, pass `--entry <name>` to select one explicitly.

The same flag also accepts a loose layout: with no payload present it falls back
to a `.matrix` and `ui/` beside the executable, so a build made without `--embed`
still runs while it is developed.

`--html <name>` selects a page by its **payload entry name** (`ui/index.html`).
A file on disk is *not* accepted here: the payload is the app, and a page picked
up from whatever directory the process happens to run in is not its UI. A name
that is not an entry is an error that lists the `.html` entries the payload does
have — it used to be used as the page anyway and answered 404 for every request.

Embedded contents are XOR-obfuscated, not encrypted — the key is in the binary,
so this defeats `strings` and a text editor, not a determined reader. Note that
string *literals* in the program are also compiled into the AOT image, so they
remain visible regardless of `--embed` (use `--bytecode`, below, to keep them
out).

A source payload keeps working on a machine with **no `stdlib/` directory**: the
`stdlib/*.matrix` sources are compiled into the toolchain, and module resolution
falls back to that table when the filesystem search fails (a project-local
`stdlib/` still wins). Without it, `import "semver"` in a packaged app failed
with `module 'semver' not found` on exactly the clean machine the single-file
build exists for.

`--payload` also runs the webview on an **in-memory profile**: no HTTP cache, no
code cache, no history. Without that, Chromium copies the served page and its
scripts into the user profile, putting the UI source back on disk and undoing
the point of packaging. Pass `--persist` to keep the profile on disk and restore
`localStorage` across restarts; programs that need durable state should use the
bridge instead.

The on-disk profile lives under `%LOCALAPPDATA%\Spid3r\WebView2` and is chosen
per app, not once for the whole machine:

| Run | Folder |
| --- | --- |
| packaged app, no `--persist` | `ephemeral\<pid>` — one folder per process |
| `--persist` | `persist\<app-id>` — one folder per app |

`<app-id>` is the first 16 hex characters of the SHA-256 of the app's canonical
path (the payload executable for `--payload`, else the program file), so the
same app keeps its storage across restarts while two apps never share one.
Sharing a single folder meant sharing an origin, which let app A read app B's
`localStorage` under `--persist`. Packaged apps also get a per-process folder
because WebView2 does not support several processes on one user-data folder:
launching the same app three to five times at once failed intermittently with
`HRESULT(0x80070057)`. Folders under `ephemeral\` are pruned at startup once
they are a day old. An explicitly set `WEBVIEW2_USER_DATA_FOLDER` is respected
and overrides all of this.

**Known limitation:** two *concurrent* instances of a `--persist` app still
share one folder, so they can still collide the same way. Durable state and
several simultaneous copies are contradictory demands on WebView2 — pick one.

A payload is data appended after the PE image, which the Windows loader ignores.
It is written after linking, so `--icon` and `--version` still work, but any
external tool that rewrites the executable (signing, for example) will drop it.

### Shipping the runtime too

`--embed` still assumes the target machine has Spid3r: the launcher has to start
`spid3r gui`. `--bundle-runtime` appends the running `spid3r` executable to the
payload as `__spid3r_runtime/spid3r.exe`, and `run_payload()` starts that copy
instead of an installed one. The whole app is one file:

```bash
spid3r build app.matrix -o App.exe --release --icon app.ico --subsystem windows --allow-gui --embed app.matrix --embed ui --bundle-runtime
```

The launcher then shrinks to one call, which also anchors the working directory
and hides the handoff:

```matrix
fn main() {
    // `run_payload_strict()` is what `--bytecode` generates: a missing payload
    // is fatal instead of falling back to an installed toolchain. Use
    // `run_payload()` when the app is allowed to rely on a global install.
    return run_payload_strict();
}
```

The exe grows by the size of `spid3r.exe` (~13 MB). The first launch extracts the
runtime to `%LOCALAPPDATA%\Spid3r\runtime\<content-hash>`; later launches reuse
it. The extraction is written to a temporary file and renamed into place, so two
launches at once cannot read or execute a half-written copy, and a cached file is
re-verified against its content hash before it is run (a same-size impostor is
replaced, not executed). Runtimes from earlier builds are pruned to the current
one plus the two most recent, so rebuilding does not accumulate a full copy per
build in the user profile. Set `paths.cache_dir` in `spid3r.ini` (or its env
aliases `SPID3R_CACHE_DIR` / `SPID3R_PATHS_CACHE_DIR`; env beats the INI) to
move the cache (used by the tests, and by locked-down machines where
`%LOCALAPPDATA%` is unavailable).

The target machine still needs the **WebView2 runtime** — present by default on
Windows 11, and on most Windows 10 machines through Edge. That is the only
external prerequisite; nothing from a Spid3r install and no Visual C++
Redistributable is required:

- **`LLVM-C.dll` is delay-loaded, not imported at startup** — in the toolchain
  (`build.rs`) *and* in every executable `spid3r build` produces
  (`src/native/link.rs`). Only `spid3r build` calls into LLVM; `gui` and `exec`
  never do. A built app used to import `LLVM-C.dll` when it was linked without
  `--release` (dead-stripping was what removed the import), so a debug build died
  with `0xC0000135 STATUS_DLL_NOT_FOUND` on any machine without LLVM.
- **The C runtime is static** (`.cargo/config.toml`, `+crt-static` on MSVC), so
  neither the toolchain nor a built app imports `VCRUNTIME140.dll` /
  `VCRUNTIME140_1.dll`. Both used to depend on the Visual C++ Redistributable,
  which is not part of a bare Windows install. `spid3r build` links the matching
  CRT flavour for the toolchain it was built from.

### Shipping bytecode instead of source

`--embed app.matrix` puts the **source text** in the payload. Anyone can read it
back out — the payload is obfuscated, not encrypted, and the key is in the
toolchain. If you would rather ship a compiled program, compile first and hand
the bytecode to `build`:

```bash
spid3r compile app.matrix -o app.matrixc
spid3r build app.matrix -o App.exe --release --icon app.ico --subsystem windows \
    --bytecode app.matrixc --embed ui --bundle-runtime
```

`--bytecode` does two things beyond embedding the file:

1. **The launcher is compiled from a three-line stub** (`fn main() { return
   run_payload_strict(); }`) instead of your program. Without this the whole
   application is AOT-compiled into the exe — every function body, every string
   literal, and a symbol name per function — even though a packaged run only
   ever executes `main` → `run_payload_strict`. The strict form is deliberate:
   `run_payload()` falls back to an installed `spid3r` when the executable
   carries no payload, so cutting the 24-byte trailer off a packaged app would
   redirect the launch to whatever `spid3r.exe` is on `PATH`. The strict form
   treats a missing payload as fatal ("payload is missing or truncated; rebuild
   it"), which is what a self-contained build should do.
2. **The payload carries `app.matrixc` and no `.matrix`.** `gui --payload`
   prefers a `.matrixc` entry and runs it on the VM.

`spid3r gui` grew a matching flag for development: `--engine vm` runs a
`.matrix` source through the VM, and a `.matrixc` argument runs on the VM
automatically. `--dry-run` works for both engines.

What this buys, honestly: `strings` on the exe shows no application logic, no
function names and no source structure; a reader would have to write a
decompiler for Spid3r bytecode, which does not exist. It is **not** secrecy —
the VM is open source, so a determined person can build one. It is the same
ceiling Java has: shipping bytecode beats shipping text, and nothing client-side
beats a determined reverse-engineer.

What a `.matrixc` payload does not change: the GUI still runs on the VM rather
than the tree interpreter, so anything relying on tree-only behaviour should be
checked with `--engine vm` before shipping.

## Limitations (v1)

- One window per process; the window is created only by `spid3r gui`.
- Windows needs the WebView2 runtime (ships with Windows 11 and Edge); macOS
  uses WKWebView, Linux WebKitGTK — provided by `wry`.
- GUI natives are not available to `spid3r run`, `spid3r exec`, or a plain
  `spid3r build` (the AOT backend does not link the GUI bridge). Running a GUI
  program with those commands fails with a clean diagnostic. `spid3r gui` is the
  only entry point that installs them, on either engine (`--engine tree` or
  `--engine vm`). `--allow-gui` overrides the check for `build`, but the natives
  then resolve to `null`, so that binary only works as the launcher described
  above.
- The window itself is not covered by automated tests — only the bridge
  (unit tests in `src/gui/bridge.rs`) and the end-to-end replay
  (`--dry-run`) are.
- **Local media playback under WebView2 (`LANG-F4`):** Desktop WebView2 apps
  are served from the virtual `https://spid3r.app` origin (`src/gui/window.rs`),
  which enforces cross-origin / private-network rules for large `<video>`,
  `<audio>`, and `<embed>` PDF assets. To stream local media files with byte
  range seeking, either convert small files to JS `Blob` URLs over the IPC
  bridge or serve them from a per-session tokenized `127.0.0.1` HTTP Range
  server sending `Cross-Origin-Resource-Policy: cross-origin` and
  `Access-Control-Allow-Private-Network: true` (plus `Access-Control-Allow-Origin: https://spid3r.app`).

## Control panel (spid3r-control)

`spid3r-control.exe` is the desktop panel over the same op layer as `spid3r control`. Tabs: Overview, **Language**, Safety, Configuration, and **Logs**.

- **Overview**: live `spid3r.ini` reload and schema validation.
- **Safety & Configuration**: manages all 49 schema keys across all 13 `spid3r.ini` sections with `live`/`startup` badges, per-key and bulk reset, and enforced capability switches (`security.deny_*`).
- **Language**: drives the toolchain by launching the real `spid3r` binary found beside the panel (or on PATH) as a child process, with a 120 s limit and 256 KiB output cap per stream. Interactive tools (`repl`, `debug`, `gui`) open in their own console/window; `lsp` remains stdio-only. The same ops are reachable from the CLI via `spid3r control --op lang_exec --params '{"cmd":"check","file":"a.matrix"}'`.

