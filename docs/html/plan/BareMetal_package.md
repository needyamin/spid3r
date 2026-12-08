# `baremetal` (`spkg` Package) — Spid3r + ReturnInfinity/BareMetal Unikernel Plan

> **Scope Constitution (`AGENTS.md §0.2 #1`):** This package lives in a **separate repository** and is installed via `spkg install baremetal` / `spkm add baremetal`. **Zero OS/kernel/unikernel code belongs in Spid3r Core.** Spid3r Core already provides everything needed (`spid3r build --freestanding --entry <sym> --emit-obj --target x86_64-unknown-none` and `extern fn`).
> **Target Compatibility:** Spid3r `>= 1.7.0` (`native` LLVM 23 AOT backend) + [ReturnInfinity/BareMetal](https://github.com/ReturnInfinity/BareMetal) (`x86_64` exokernel / Pure64 loader).

---

## 1. Purpose & Realistic Scope

The `baremetal` `spkg` package lets minimal, scalar Spid3r AOT programs compile to freestanding `x86_64` object files (`app.o`), link against a tiny `no_std` C runtime shim (`baremetal_rt_shim.c`) + `libBareMetal`, and boot directly on **QEMU**, **Firecracker microVMs**, or bare `x86_64` hardware in milliseconds.

| Domain | What You **Can** Build (Freestanding Scalar Spid3r) | What Stays **Out of Scope** (Use Linux/Docker AOT) |
| :--- | :--- | :--- |
| **Network & Security** | Stateless L2/L3 packet filters, Virtio-Net frame scrubbers, minimal ARP/UDP/DNS responders, disposable honeypot microVMs | Full TCP/TLS servers, `HttpServer`, `ws_*`, `http_fetch`, `tls_*` |
| **Compute & HPC** | Zero-jitter multi-core SMP math, hashing, DSP, and checksum workers across BareMetal CPU cores | Heap-heavy `list`/`map`/`set` pipelines, `YamGC` object graphs |
| **Appliances** | Sub-1 MiB diagnostic/benchmark unikernels controlled by a Linux Spid3r host orchestrator | SQLite/Postgres/MySQL, GUI (`wry`/`tao`), full dynamic strings, `spawn` |

---

## 2. Verified Architecture (Zero Changes to Spid3r Core)

```text
  app.matrix (freestanding scalar Spid3r + `import "baremetal"`)
       │
       ▼  spid3r build app.matrix --freestanding --entry spid3r_main --emit-obj --release --target x86_64-unknown-none -o app.o
     app.o
       │
       ├──▶ + baremetal_rt_shim.o   (tiny C no_std shim: spid3r_rt_start_freestanding + ValueV2 scalar helpers)
       ├──▶ + libBareMetal.o        (ReturnInfinity/BareMetal kernel call table stubs)
       ├──▶ + crt0.o + app.ld       (BareMetal flat binary / ELF linker script)
       ▼
  ld.lld -T csrc/app.ld --oformat binary -o payload.app
       │
       ▼
  BareMetal OS Kernel + Pure64 Image  ──▶  Boot in QEMU / Firecracker MicroVM (< 1 MiB)
```

### Critical Technical Detail (`src/native/ir.rs` & `src/native/rt.rs`)

Verified directly in the Spid3r compiler source:
- When `spid3r build` runs with `--freestanding --entry spid3r_main` (`src/native/ir.rs:19233-19244`), LLVM emits `i32 spid3r_main()` which calls:
  `spid3r_rt_start_freestanding(entry_fn_ptr)`
- On hosted OS builds (Windows/Linux/macOS), `spid3r_rt_start_freestanding` comes from `spid3r_lang.lib` (`src/native/rt.rs:6776`), which depends on Rust `std`.
- On **BareMetal** (no OS `std`), the `baremetal` `spkg` package replaces `spid3r_lang.lib` with a ~150-line freestanding C file (`csrc/baremetal_rt_shim.c`) implementing:
  1. `int32_t spid3r_rt_start_freestanding(void (*entry)(ValueV2 *out))` — invokes `entry(&ret)` and returns `0` (or scalar `int` exit code).
  2. `struct ValueV2 { uint64_t tag; uint64_t payload; };` — scalar boxing/unboxing helpers (`spid3r_to_int`, `spid3r_to_ptr`, `spid3r_value_from_ptr`, etc.).
  3. Trap handlers (`spid3r_overflow`, `spid3r_div_zero`, `spid3r_unreachable`) — print an error banner via BareMetal serial output (`b_output`) and halt the core cleanly (`hlt`).
- **Link-time safety guarantee:** Because `spid3r_lang.lib` is **not** linked on BareMetal, if user code accidentally calls any heap/GC/string/stdlib feature (`list`, `map`, `spawn`, `println`), `ld.lld` rejects it loudly at link time as an undefined `spid3r_*` symbol!

### Freestanding Spid3r Language Subset Contract

- **Allowed:** `int` (`i64`), `float` (`f64`), `bool`, `ptr`, `usize`, `if`/`else`, `while`, `for i in a..b`, arithmetic & bitwise operators (`&`, `|`, `^`, `<<`, `>>`), pure user functions, `extern fn` (including varargs & 1–2 scalar-field POD structs), and static string literals passed directly to `extern fn(..., string)` wrappers.
- **Disallowed in BareMetal payloads:** `list`, `map`, `set`, `bytes` heap objects, string concatenation (`+`), closures capturing mutable state, `try`/`catch`/`throw`, `spawn`, `channel`, and hosted stdlib (`read_file`, `tcp_*`, `gui_*`).

---

## 3. Package Layout & `spider.toml` Manifest

Matches Spid3r's verified manifest schema in `src/pkg/manifest.rs` (`[package]`, `[ffi]`, `[bin]`):

```text
baremetal/
├── spider.toml                 # spkg manifest (v2 metadata + [ffi] + [bin] builder)
├── README.md
├── src/
│   ├── lib.matrix              # Console/serial, system config, timer & memory helpers
│   ├── net.matrix              # Raw Virtio-Net TX/RX + zero-copy packet peek/poke API
│   ├── smp.matrix              # Multi-core SMP dispatch & spinlock wrappers
│   ├── storage.matrix          # Block device NVS read/write wrappers
│   └── cli.matrix              # Optional `spid3r-bm` helper CLI (build/pack/qemu)
├── csrc/
│   ├── baremetal_rt_shim.c     # Minimal no_std ValueV2 + spid3r_rt_start_freestanding + traps
│   ├── libBareMetal.h          # Upstream ReturnInfinity BareMetal C header
│   ├── libBareMetal.c          # Upstream ReturnInfinity BareMetal syscall table wrappers
│   ├── crt0.S                  # x86_64 BareMetal entry trampoline calling spid3r_main
│   └── app.ld                  # Linker script placing .text/.rodata/.data/.bss at 0xFFFF800000000000 (or BareMetal app base)
├── scripts/
│   ├── build_unikernel.sh      # Compiles .matrix -> .o -> payload.app -> disk image
│   └── run_qemu.sh             # Headless QEMU runner (-nographic -serial stdio)
├── examples/
│   ├── hello_serial.matrix     # Minimal serial console & microsecond timer test
│   ├── packet_filter.matrix    # Stateless Virtio-Net Ethernet/IPv4/UDP inspector
│   └── smp_compute.matrix      # 4-core SMP prime/hash worker demo
└── tests/
    └── smoke_qemu.sh           # Automated QEMU boot & serial assertion harness
```

### `spider.toml`

```toml
[package]
name = "baremetal"
version = "0.1.0"
entry = "src/lib.matrix"
description = "Freestanding Spid3r bindings and unikernel toolchain for ReturnInfinity/BareMetal OS"
license = "MIT"
spid3r = ">=1.7.0"
categories = ["system", "network", "unikernel", "baremetal"]
targets = ["linux-x86_64", "windows-x86_64", "macos-x86_64"]

[bin]
spid3r-bm = "src/cli.matrix"

[ffi]
# Relative native artifacts validated by src/pkg/manifest.rs (`validate_native_rel_path`)
bundled = [
  "csrc/baremetal_rt_shim.c",
  "csrc/libBareMetal.c",
  "csrc/libBareMetal.h",
]
```

---

## 4. Spid3r FFI API Surface (`extern fn`)

All bindings strictly use Spid3r's 6 verified FFI types (`int`, `float`, `bool`, `string`, `ptr`, `usize` from `docs/FFI.md`).

### 4.1 Console, System & Memory (`src/lib.matrix`)

```spid3r
// Low-level BareMetal kernel API (csrc/libBareMetal.c)
extern fn b_output(str_ptr: ptr, len: usize) -> int;
extern fn b_input() -> int;
extern fn b_system_config(func: usize, var1: usize) -> usize;
extern fn b_system_misc(func: usize, var1: usize, var2: usize) -> usize;

// C shim helpers (csrc/baremetal_rt_shim.c)
extern fn bm_print(msg: string) -> int;
extern fn bm_print_int(val: int) -> int;
extern fn bm_halt() -> int;
extern fn bm_buf_static(slot: int) -> ptr;          // Pre-allocated 4 KiB / 64 KiB DMA-safe scratch buffers
extern fn bm_peek_u8(buf: ptr, off: usize) -> int;
extern fn bm_peek_u16_be(buf: ptr, off: usize) -> int;
extern fn bm_peek_u32_be(buf: ptr, off: usize) -> int;
extern fn bm_poke_u8(buf: ptr, off: usize, v: int) -> int;
extern fn bm_poke_u16_be(buf: ptr, off: usize, v: int) -> int;
extern fn bm_poke_u32_be(buf: ptr, off: usize, v: int) -> int;

public fn cpu_count() -> int {
    return b_system_config(1, 0); // BareMetal config: active core count
}

public fn time_us() -> int {
    return b_system_misc(0, 0, 0); // BareMetal misc: monotonic microseconds
}
```

### 4.2 Raw Virtio-Net Packet Processing (`src/net.matrix`)

```spid3r
extern fn b_net_tx(buf: ptr, len: usize, iface: usize) -> int;
extern fn b_net_rx(buf: ptr, iface: usize) -> usize;

// Example: inspect Ethernet + IPv4 header directly in freestanding Spid3r
public fn is_ipv4_udp(frame: ptr, len: int) -> bool {
    if len < 42 { return false; }
    let ethertype = bm_peek_u16_be(frame, 12);
    if ethertype != 0x0800 { return false; }
    let proto = bm_peek_u8(frame, 23);
    return proto == 17; // UDP
}
```

### 4.3 Multi-Core SMP & Storage (`src/smp.matrix`, `src/storage.matrix`)

- **SMP (`src/smp.matrix`):** `b_smp_set(fn_ptr: ptr, var: usize, core_id: usize)`, `b_smp_busy() -> int`, `b_smp_lock(lock_ptr: ptr)`, `b_smp_unlock(lock_ptr: ptr)` (pairs cleanly with Spid3r's `ffi_callback(...)` in AOT).
- **Storage (`src/storage.matrix`):** `b_nvs_read(buf: ptr, start: usize, num: usize, drive: usize) -> usize`, `b_nvs_write(buf: ptr, start: usize, num: usize, drive: usize) -> usize`.

---

## 5. Minimal `no_std` C Shim & Build Pipeline

### 5.1 `csrc/baremetal_rt_shim.c` (Skeleton)

```c
#include <stdint.h>
#include "libBareMetal.h"

typedef struct {
    uint64_t tag;
    uint64_t payload;
} ValueV2;

#define TAG_NULL  0ULL
#define TAG_BOOL  1ULL
#define TAG_INT   2ULL
#define TAG_PTR   6ULL

int32_t spid3r_rt_start_freestanding(void (*entry)(ValueV2 *out)) {
    ValueV2 ret = { TAG_NULL, 0 };
    entry(&ret);
    if (ret.tag == TAG_INT) {
        return (int32_t)(int64_t)ret.payload;
    }
    return 0;
}

int64_t bm_print(const char *msg) {
    uint64_t len = 0;
    while (msg && msg[len]) len++;
    b_output(msg, len);
    return (int64_t)len;
}

void spid3r_trap_halt(const char *reason) {
    bm_print("[spid3r-baremetal trap] ");
    bm_print(reason);
    bm_print("\n");
    for (;;) { __asm__ volatile("hlt"); }
}

// Add exact ValueV2 scalar helpers / overflow / div-zero symbols reported by `llvm-nm -u app.o`
```

### 5.2 Build & Link Sequence (`scripts/build_unikernel.sh`)

```bash
# 1. Emit freestanding x86_64 LLVM object from Spid3r AOT
spid3r build "$1" \
  --freestanding \
  --entry spid3r_main \
  --emit-obj \
  --release \
  --target x86_64-unknown-none \
  -o build/app.o

# 2. Audit undefined symbols (fails loudly if non-freestanding stdlib/heap code slipped in)
llvm-nm -u build/app.o

# 3. Compile freestanding C shim + BareMetal bindings (-mno-red-zone is mandatory!)
clang -ffreestanding -fno-stack-protector -mno-red-zone -O2 \
  -target x86_64-unknown-none -c csrc/baremetal_rt_shim.c -o build/shim.o
clang -ffreestanding -fno-stack-protector -mno-red-zone -O2 \
  -target x86_64-unknown-none -c csrc/libBareMetal.c -o build/libBareMetal.o
clang -target x86_64-unknown-none -c csrc/crt0.S -o build/crt0.o

# 4. Link flat BareMetal payload & pack disk/kernel image
ld.lld -T csrc/app.ld --oformat binary \
  build/crt0.o build/app.o build/shim.o build/libBareMetal.o \
  -o build/payload.app
```

---

## 6. Phased Implementation Plan (Phases B0 – B5)

- **Phase B0 — Upstream BareMetal + QEMU Smoke Baseline:**
  1. Clone `ReturnInfinity/BareMetal` + `Pure64` into local dev workspace (external to `spid3r` repo).
  2. Build stock BareMetal C example `.app` and verify headless boot in `qemu-system-x86_64 -nographic -serial stdio`.
- **Phase B1 — Freestanding Spid3r Object & `baremetal_rt_shim.c`:**
  1. Compile `examples/hello_serial.matrix` with `spid3r build --freestanding --entry spid3r_main --emit-obj --target x86_64-unknown-none`.
  2. Run `llvm-nm -u build/app.o` to capture the exact set of scalar `spid3r_*` runtime symbols emitted by `src/native/ir.rs`.
  3. Implement all required symbols in `csrc/baremetal_rt_shim.c`, link `payload.app`, and assert expected serial text in QEMU (`tests/smoke_qemu.sh`).
- **Phase B2 — Raw Virtio-Net Packet Filter (`src/net.matrix`):**
  1. Implement `bm_buf_static`, `bm_peek_u8/u16_be/u32_be`, `bm_poke_*`, and `b_net_rx`/`b_net_tx` bindings.
  2. Build `examples/packet_filter.matrix` (drop malformed frames / echo UDP payload) and verify under QEMU Virtio-Net (`-device virtio-net-pci`).
- **Phase B3 — Multi-Core SMP Compute (`src/smp.matrix`):**
  1. Bind `b_smp_set`, `b_smp_busy`, `b_smp_lock`, `b_smp_unlock` + `ffi_callback`.
  2. Run `examples/smp_compute.matrix` on `qemu-system-x86_64 -smp 4` and verify deterministic multi-core checksum output.
- **Phase B4 — Firecracker MicroVM & Spid3r Host Control Plane Integration:**
  1. Package a `< 1 MiB` BareMetal image booting under QEMU/Firecracker.
  2. Drive launch/stop/monitoring from a standard hosted Spid3r control-plane app (using `plan3.html` Phase 1 `proc_spawn` + Phase 2 `http_fetch` over Unix domain socket).
- **Phase B5 — `spkg` Verification & Publishing:**
  1. Verify `spider.toml` passes `spid3r pkg` / `spkg` manifest checks (`validate_ffi_lib_name`, `validate_native_rel_path`, `manifest.sha256`).
  2. Tag and publish `baremetal` to `spid3r-spkg.github.io` with Ed25519 signature verification.

---

## 7. Security, Trust & Pitfall Checklist

1. **Tier T5 Trust (`docs/FFI.md`):** `extern fn` links native machine code directly with zero sandbox; audit `csrc/baremetal_rt_shim.c` and `csrc/libBareMetal.c` carefully for bounds checks on `bm_peek_*`/`bm_poke_*` offsets against static buffer sizes.
2. **Mandatory x86-64 Flags:** Always compile freestanding C/ASM objects with `-ffreestanding -fno-stack-protector -mno-red-zone` (`red-zone` corruption causes silent bugs under BareMetal interrupts).
3. **Zero Core Bloat (`AGENTS.md §0.2 #1`):** Never copy BareMetal kernel files, linker scripts, or `csrc/` into the core `spid3r` repository. Keep everything cleanly inside this external `baremetal` `spkg` package.
4. **Link-Time Guardrail:** Keep `llvm-nm -u` in `scripts/build_unikernel.sh` so accidental use of `list`, `map`, `string +`, or `spawn` fails cleanly before booting QEMU.
