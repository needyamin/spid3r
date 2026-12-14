//! LLVM target-initialization shims for the `native` feature.
//!
//! In LLVM >= 18 the `LLVM_Initialize*All` aggregates are `static inline`
//! functions in `llvm-c/Target.h`: they are never *exported* by the library,
//! which only exports the per-target initializers. inkwell's bindings still
//! declare the aggregates as extern symbols, so on a dynamically linked
//! Windows LLVM (`LLVM-C.dll`) they would be unresolved. We provide the
//! out-of-line definitions here — exactly what the header itself would have
//! emitted in a C consumer — for every target the official LLVM 18 releases
//! support. inkwell's `Target::initialize_all` / `initialize_native` then work
//! unchanged on every platform.

use inkwell::targets::{
    CodeModel, FileType, InitializationConfig, RelocMode, Target, TargetMachine,
};
use inkwell::OptimizationLevel;

#[cfg(windows)]
mod win_shims {
    unsafe extern "C" {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        fn LLVMInitializeX86TargetInfo();
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        fn LLVMInitializeX86Target();
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        fn LLVMInitializeX86TargetMC();
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        fn LLVMInitializeX86AsmPrinter();
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        fn LLVMInitializeX86AsmParser();
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        fn LLVMInitializeX86Disassembler();

        #[cfg(target_arch = "aarch64")]
        fn LLVMInitializeAArch64TargetInfo();
        #[cfg(target_arch = "aarch64")]
        fn LLVMInitializeAArch64Target();
        #[cfg(target_arch = "aarch64")]
        fn LLVMInitializeAArch64TargetMC();
        #[cfg(target_arch = "aarch64")]
        fn LLVMInitializeAArch64AsmPrinter();
        #[cfg(target_arch = "aarch64")]
        fn LLVMInitializeAArch64AsmParser();
        #[cfg(target_arch = "aarch64")]
        fn LLVMInitializeAArch64Disassembler();

        #[cfg(target_arch = "arm")]
        fn LLVMInitializeARMTargetInfo();
        #[cfg(target_arch = "arm")]
        fn LLVMInitializeARMTarget();
        #[cfg(target_arch = "arm")]
        fn LLVMInitializeARMTargetMC();
        #[cfg(target_arch = "arm")]
        fn LLVMInitializeARMAsmPrinter();
        #[cfg(target_arch = "arm")]
        fn LLVMInitializeARMAsmParser();
        #[cfg(target_arch = "arm")]
        fn LLVMInitializeARMDisassembler();

        #[cfg(target_arch = "riscv64")]
        fn LLVMInitializeRISCVTargetInfo();
        #[cfg(target_arch = "riscv64")]
        fn LLVMInitializeRISCVTarget();
        #[cfg(target_arch = "riscv64")]
        fn LLVMInitializeRISCVTargetMC();
        #[cfg(target_arch = "riscv64")]
        fn LLVMInitializeRISCVAsmPrinter();
        #[cfg(target_arch = "riscv64")]
        fn LLVMInitializeRISCVAsmParser();
        #[cfg(target_arch = "riscv64")]
        fn LLVMInitializeRISCVDisassembler();

        #[cfg(target_arch = "wasm32")]
        fn LLVMInitializeWebAssemblyTargetInfo();
        #[cfg(target_arch = "wasm32")]
        fn LLVMInitializeWebAssemblyTarget();
        #[cfg(target_arch = "wasm32")]
        fn LLVMInitializeWebAssemblyTargetMC();
        #[cfg(target_arch = "wasm32")]
        fn LLVMInitializeWebAssemblyAsmPrinter();
        #[cfg(target_arch = "wasm32")]
        fn LLVMInitializeWebAssemblyAsmParser();
        #[cfg(target_arch = "wasm32")]
        fn LLVMInitializeWebAssemblyDisassembler();
    }

    #[no_mangle]
    pub extern "C" fn LLVM_InitializeAllTargetInfos() {
        // SAFETY: LLVM target registration C-API call is guarded by std::sync::Once and takes no borrowed pointers.
        unsafe {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            LLVMInitializeX86TargetInfo();
            #[cfg(target_arch = "aarch64")]
            LLVMInitializeAArch64TargetInfo();
            #[cfg(target_arch = "arm")]
            LLVMInitializeARMTargetInfo();
            #[cfg(target_arch = "riscv64")]
            LLVMInitializeRISCVTargetInfo();
            #[cfg(target_arch = "wasm32")]
            LLVMInitializeWebAssemblyTargetInfo();
        }
    }

    #[no_mangle]
    pub extern "C" fn LLVM_InitializeAllTargets() {
        // SAFETY: LLVM target registration C-API call is guarded by std::sync::Once and takes no borrowed pointers.
        unsafe {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            LLVMInitializeX86Target();
            #[cfg(target_arch = "aarch64")]
            LLVMInitializeAArch64Target();
            #[cfg(target_arch = "arm")]
            LLVMInitializeARMTarget();
            #[cfg(target_arch = "riscv64")]
            LLVMInitializeRISCVTarget();
            #[cfg(target_arch = "wasm32")]
            LLVMInitializeWebAssemblyTarget();
        }
    }

    #[no_mangle]
    pub extern "C" fn LLVM_InitializeAllTargetMCs() {
        // SAFETY: LLVM target registration C-API call is guarded by std::sync::Once and takes no borrowed pointers.
        unsafe {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            LLVMInitializeX86TargetMC();
            #[cfg(target_arch = "aarch64")]
            LLVMInitializeAArch64TargetMC();
            #[cfg(target_arch = "arm")]
            LLVMInitializeARMTargetMC();
            #[cfg(target_arch = "riscv64")]
            LLVMInitializeRISCVTargetMC();
            #[cfg(target_arch = "wasm32")]
            LLVMInitializeWebAssemblyTargetMC();
        }
    }

    #[no_mangle]
    pub extern "C" fn LLVM_InitializeAllAsmPrinters() {
        // SAFETY: LLVM target registration C-API call is guarded by std::sync::Once and takes no borrowed pointers.
        unsafe {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            LLVMInitializeX86AsmPrinter();
            #[cfg(target_arch = "aarch64")]
            LLVMInitializeAArch64AsmPrinter();
            #[cfg(target_arch = "arm")]
            LLVMInitializeARMAsmPrinter();
            #[cfg(target_arch = "riscv64")]
            LLVMInitializeRISCVAsmPrinter();
            #[cfg(target_arch = "wasm32")]
            LLVMInitializeWebAssemblyAsmPrinter();
        }
    }

    #[no_mangle]
    pub extern "C" fn LLVM_InitializeAllAsmParsers() {
        // SAFETY: LLVM target registration C-API call is guarded by std::sync::Once and takes no borrowed pointers.
        unsafe {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            LLVMInitializeX86AsmParser();
            #[cfg(target_arch = "aarch64")]
            LLVMInitializeAArch64AsmParser();
            #[cfg(target_arch = "arm")]
            LLVMInitializeARMAsmParser();
            #[cfg(target_arch = "riscv64")]
            LLVMInitializeRISCVAsmParser();
            #[cfg(target_arch = "wasm32")]
            LLVMInitializeWebAssemblyAsmParser();
        }
    }

    #[no_mangle]
    pub extern "C" fn LLVM_InitializeAllDisassemblers() {
        // SAFETY: LLVM target registration C-API call is guarded by std::sync::Once and takes no borrowed pointers.
        unsafe {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            LLVMInitializeX86Disassembler();
            #[cfg(target_arch = "aarch64")]
            LLVMInitializeAArch64Disassembler();
            #[cfg(target_arch = "arm")]
            LLVMInitializeARMDisassembler();
            #[cfg(target_arch = "riscv64")]
            LLVMInitializeRISCVDisassembler();
            #[cfg(target_arch = "wasm32")]
            LLVMInitializeWebAssemblyDisassembler();
        }
    }

    /// `LLVMBool` is `i32` (0 = success).
    #[no_mangle]
    pub extern "C" fn LLVM_InitializeNativeTarget() -> i32 {
        // SAFETY: LLVM target registration C-API call is guarded by std::sync::Once and takes no borrowed pointers.
        unsafe {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            {
                LLVMInitializeX86TargetInfo();
                LLVMInitializeX86Target();
                LLVMInitializeX86TargetMC();
            }
            #[cfg(target_arch = "aarch64")]
            {
                LLVMInitializeAArch64TargetInfo();
                LLVMInitializeAArch64Target();
                LLVMInitializeAArch64TargetMC();
            }
            #[cfg(target_arch = "arm")]
            {
                LLVMInitializeARMTargetInfo();
                LLVMInitializeARMTarget();
                LLVMInitializeARMTargetMC();
            }
            #[cfg(target_arch = "riscv64")]
            {
                LLVMInitializeRISCVTargetInfo();
                LLVMInitializeRISCVTarget();
                LLVMInitializeRISCVTargetMC();
            }
        }
        0
    }

    #[no_mangle]
    pub extern "C" fn LLVM_InitializeNativeAsmPrinter() -> i32 {
        // SAFETY: LLVM target registration C-API call is guarded by std::sync::Once and takes no borrowed pointers.
        unsafe {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            LLVMInitializeX86AsmPrinter();
            #[cfg(target_arch = "aarch64")]
            LLVMInitializeAArch64AsmPrinter();
            #[cfg(target_arch = "arm")]
            LLVMInitializeARMAsmPrinter();
            #[cfg(target_arch = "riscv64")]
            LLVMInitializeRISCVAsmPrinter();
        }
        0
    }

    #[no_mangle]
    pub extern "C" fn LLVM_InitializeNativeAsmParser() -> i32 {
        // SAFETY: LLVM target registration C-API call is guarded by std::sync::Once and takes no borrowed pointers.
        unsafe {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            LLVMInitializeX86AsmParser();
            #[cfg(target_arch = "aarch64")]
            LLVMInitializeAArch64AsmParser();
            #[cfg(target_arch = "arm")]
            LLVMInitializeARMAsmParser();
            #[cfg(target_arch = "riscv64")]
            LLVMInitializeRISCVAsmParser();
        }
        0
    }

    #[no_mangle]
    pub extern "C" fn LLVM_InitializeNativeDisassembler() -> i32 {
        // SAFETY: LLVM target registration C-API call is guarded by std::sync::Once and takes no borrowed pointers.
        unsafe {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            LLVMInitializeX86Disassembler();
            #[cfg(target_arch = "aarch64")]
            LLVMInitializeAArch64Disassembler();
            #[cfg(target_arch = "arm")]
            LLVMInitializeARMDisassembler();
            #[cfg(target_arch = "riscv64")]
            LLVMInitializeRISCVDisassembler();
        }
        0
    }
}
/// CPU string for a target triple, used as the LLVM target-machine CPU.
pub fn cpu_for_triple(triple: &str) -> String {
    let arch = triple.split('-').next().unwrap_or("");
    match arch {
        "x86_64" => "x86-64".to_string(),
        "aarch64" => "generic".to_string(),
        "arm64" => "apple-a14".to_string(),
        "armv7" | "arm" => "generic".to_string(),
        "wasm32" | "wasm64" => "generic".to_string(),
        "riscv64" => "generic-rv64".to_string(),
        _ => "generic".to_string(),
    }
}

/// Object-emission profile for YamLLVM (`spid3r build --profile ...`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmitProfile {
    Standard,
    Kernel,
}

/// Map a high-level Spid3r target triple to the underlying LLVM target triple.
pub fn llvm_triple_for(triple: &str) -> &str {
    match triple {
        "x86_64-unknown-yamos" => "x86_64-unknown-elf",
        other => other,
    }
}

/// Emit a module to a native object file for the given triple.
pub fn emit_object(
    module: &inkwell::module::Module,
    triple: &str,
    opt: bool,
    out: &std::path::Path,
) -> Result<(), String> {
    emit_object_with_profile(module, triple, None, opt, EmitProfile::Standard, out)
}

/// Emit a module to a native object file for the given triple and optional
/// target CPU (`x86-64`, `x86-64-v2`, `x86-64-v3`, or `native`).
pub fn emit_object_with_cpu(
    module: &inkwell::module::Module,
    triple: &str,
    target_cpu: Option<&str>,
    opt: bool,
    out: &std::path::Path,
) -> Result<(), String> {
    emit_object_with_profile(module, triple, target_cpu, opt, EmitProfile::Standard, out)
}

/// Emit a module to a native object file with explicit target triple, CPU, optimization, and profile.
pub fn emit_object_with_profile(
    module: &inkwell::module::Module,
    triple: &str,
    target_cpu: Option<&str>,
    opt: bool,
    profile: EmitProfile,
    out: &std::path::Path,
) -> Result<(), String> {
    // Initialize the two AOT target architectures directly (matching the
    // `target-x86` + `target-aarch64` features in Cargo.toml) instead of
    // `Target::initialize_all`, which calls `llvm-sys`'s `LLVM_InitializeAll*`
    // C wrappers that fail to link on `x86_64-apple-darwin` under
    // `llvm23-1-no-llvm-linking`.
    let init_cfg = InitializationConfig {
        asm_parser: true,
        asm_printer: true,
        base: true,
        disassembler: false,
        info: true,
        machine_code: true,
    };
    Target::initialize_x86(&init_cfg);
    Target::initialize_aarch64(&init_cfg);
    let llvm_triple = llvm_triple_for(triple);
    let triple_val = inkwell::targets::TargetTriple::create(llvm_triple);
    let target = Target::from_triple(&triple_val)
        .map_err(|e| format!("unknown target '{triple}': {e:?}"))?;
    let level = if opt {
        OptimizationLevel::Aggressive
    } else {
        OptimizationLevel::None
    };
    let (cpu, features): (String, String) = if profile == EmitProfile::Kernel {
        (
            "x86-64".to_string(),
            "-mmx,-sse,-sse2,-sse3,-ssse3,-sse4.1,-sse4.2,-avx,-avx2,+soft-float".to_string(),
        )
    } else {
        match target_cpu {
            Some("native") => (
                TargetMachine::get_host_cpu_name().to_string(),
                TargetMachine::get_host_cpu_features().to_string(),
            ),
            Some(c) => (c.to_string(), String::new()),
            None => {
                #[allow(unused_mut)]
                let mut default_cpu = cpu_for_triple(triple);
                if opt
                    && std::env::var_os("SPID3R_PORTABLE_CPU").is_none()
                    && triple == crate::native::link::default_triple()
                {
                    #[cfg(target_arch = "x86_64")]
                    if std::arch::is_x86_feature_detected!("avx2")
                        && std::arch::is_x86_feature_detected!("bmi2")
                        && std::arch::is_x86_feature_detected!("fma")
                    {
                        default_cpu = "x86-64-v3".to_string();
                    }
                }
                (default_cpu, String::new())
            }
        }
    };
    let (reloc, code_model) = match profile {
        EmitProfile::Standard => (RelocMode::PIC, CodeModel::Default),
        EmitProfile::Kernel => (RelocMode::Static, CodeModel::Kernel),
    };
    let tm: TargetMachine = target
        .create_target_machine(&triple_val, &cpu, &features, level, reloc, code_model)
        .ok_or_else(|| format!("cannot create a target machine for '{triple}'"))?;
    module.set_triple(&triple_val);
    module.set_data_layout(&tm.get_target_data().get_data_layout());
    if opt {
        let opts = inkwell::passes::PassBuilderOptions::create();
        let allow_vec = profile == EmitProfile::Standard;
        opts.set_loop_vectorization(allow_vec);
        opts.set_loop_interleaving(allow_vec);
        opts.set_loop_slp_vectorization(allow_vec);
        opts.set_loop_unrolling(true);
        opts.set_merge_functions(profile == EmitProfile::Standard);
        let pipeline = if profile == EmitProfile::Kernel {
            "default<O2>"
        } else {
            "default<O3>"
        };
        let _ = module.run_passes(pipeline, &tm, opts);
    }
    tm.write_to_file(module, FileType::Object, out)
        .map_err(|e| format!("cannot emit '{triple}' object: {e:?}"))
}

/// Tier-1 LLVM 23 ORC v2 LLJIT FFI adapter (`Phase 3`).
///
/// All `LLVMOrc*` C-API bindings, the Windows `LoadLibraryW("LLVM-C.dll")`
/// delay-load guard, bounded `LLVMOrcResourceTracker` management, and the
/// single `unsafe` JIT call trampoline live here inside the audited
/// `src/native/llvm.rs` boundary (`AGENTS.md` §3). Callers (`src/vm/jit.rs`,
/// `src/vm/mod.rs`) use only safe Rust types.
pub mod orc {
    use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
    use std::ptr;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

    type Opaque = *mut c_void;
    type LLVMErrorRef = Opaque;
    type LLVMContextRef = Opaque;
    type LLVMModuleRef = Opaque;
    type LLVMBuilderRef = Opaque;
    type LLVMTypeRef = Opaque;
    type LLVMValueRef = Opaque;
    type LLVMBasicBlockRef = Opaque;
    type LLVMTargetRef = Opaque;
    type LLVMTargetMachineRef = Opaque;
    type LLVMPassBuilderOptionsRef = Opaque;
    type LLVMOrcLLJITBuilderRef = Opaque;
    type LLVMOrcLLJITRef = Opaque;
    type LLVMOrcJITDylibRef = Opaque;
    type LLVMOrcResourceTrackerRef = Opaque;
    type LLVMOrcThreadSafeContextRef = Opaque;
    type LLVMOrcThreadSafeModuleRef = Opaque;
    type LLVMOrcJITTargetMachineBuilderRef = Opaque;
    type LLVMOrcExecutorAddress = u64;

    pub use crate::vm::jit::{
        JitExecResult, JIT_STATUS_DEOPT, JIT_STATUS_RETURN, JIT_TAG_BOOL, JIT_TAG_FLOAT,
        JIT_TAG_INT, JIT_TAG_NULL,
    };

    /// Standard Tier-1 JIT entry signature:
    /// `(in_tags, in_vals, out_tags, out_vals, poll_ptr, poll_limit, depth, max_depth, out_res)`.
    type JitEntryFn = unsafe extern "C" fn(
        *const i64,
        *const i64,
        *mut i64,
        *mut i64,
        *mut u64,
        u64,
        u64,
        u64,
        *mut JitExecResult,
    );

    #[cfg(windows)]
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    }

    unsafe extern "C" {
        fn LLVMGetErrorMessage(err: LLVMErrorRef) -> *mut c_char;
        fn LLVMDisposeErrorMessage(msg: *mut c_char);

        fn LLVMOrcCreateLLJITBuilder() -> LLVMOrcLLJITBuilderRef;
        fn LLVMOrcCreateLLJIT(
            result: *mut LLVMOrcLLJITRef,
            builder: LLVMOrcLLJITBuilderRef,
        ) -> LLVMErrorRef;
        fn LLVMOrcLLJITGetMainJITDylib(j: LLVMOrcLLJITRef) -> LLVMOrcJITDylibRef;
        fn LLVMOrcJITDylibCreateResourceTracker(
            jd: LLVMOrcJITDylibRef,
        ) -> LLVMOrcResourceTrackerRef;
        fn LLVMOrcResourceTrackerRemove(rt: LLVMOrcResourceTrackerRef) -> LLVMErrorRef;
        fn LLVMOrcReleaseResourceTracker(rt: LLVMOrcResourceTrackerRef);
        fn LLVMOrcCreateNewThreadSafeContextFromLLVMContext(
            ctx: LLVMContextRef,
        ) -> LLVMOrcThreadSafeContextRef;
        fn LLVMOrcDisposeThreadSafeContext(ts_ctx: LLVMOrcThreadSafeContextRef);
        fn LLVMOrcCreateNewThreadSafeModule(
            m: LLVMModuleRef,
            ts_ctx: LLVMOrcThreadSafeContextRef,
        ) -> LLVMOrcThreadSafeModuleRef;
        fn LLVMOrcLLJITAddLLVMIRModuleWithRT(
            j: LLVMOrcLLJITRef,
            rt: LLVMOrcResourceTrackerRef,
            tsm: LLVMOrcThreadSafeModuleRef,
        ) -> LLVMErrorRef;
        fn LLVMOrcLLJITLookup(
            j: LLVMOrcLLJITRef,
            result: *mut LLVMOrcExecutorAddress,
            name: *const c_char,
        ) -> LLVMErrorRef;
        fn LLVMOrcJITTargetMachineBuilderDetectHost(
            result: *mut LLVMOrcJITTargetMachineBuilderRef,
        ) -> LLVMErrorRef;
        fn LLVMOrcLLJITBuilderSetJITTargetMachineBuilder(
            builder: LLVMOrcLLJITBuilderRef,
            jtmb: LLVMOrcJITTargetMachineBuilderRef,
        );

        fn LLVMContextCreate() -> LLVMContextRef;
        fn LLVMContextDispose(ctx: LLVMContextRef);
        fn LLVMModuleCreateWithNameInContext(
            module_id: *const c_char,
            ctx: LLVMContextRef,
        ) -> LLVMModuleRef;
        fn LLVMDisposeModule(m: LLVMModuleRef);
        fn LLVMCreateBuilderInContext(ctx: LLVMContextRef) -> LLVMBuilderRef;
        fn LLVMDisposeBuilder(builder: LLVMBuilderRef);

        fn LLVMVoidTypeInContext(ctx: LLVMContextRef) -> LLVMTypeRef;
        fn LLVMInt1TypeInContext(ctx: LLVMContextRef) -> LLVMTypeRef;
        fn LLVMInt8TypeInContext(ctx: LLVMContextRef) -> LLVMTypeRef;
        fn LLVMInt64TypeInContext(ctx: LLVMContextRef) -> LLVMTypeRef;
        fn LLVMDoubleTypeInContext(ctx: LLVMContextRef) -> LLVMTypeRef;
        fn LLVMPointerTypeInContext(ctx: LLVMContextRef, address_space: c_uint) -> LLVMTypeRef;
        fn LLVMStructTypeInContext(
            ctx: LLVMContextRef,
            element_types: *mut LLVMTypeRef,
            element_count: c_uint,
            packed: c_int,
        ) -> LLVMTypeRef;
        fn LLVMFunctionType(
            return_type: LLVMTypeRef,
            param_types: *mut LLVMTypeRef,
            param_count: c_uint,
            is_var_arg: c_int,
        ) -> LLVMTypeRef;

        fn LLVMAddFunction(
            m: LLVMModuleRef,
            name: *const c_char,
            fn_ty: LLVMTypeRef,
        ) -> LLVMValueRef;
        fn LLVMGetParam(fn_val: LLVMValueRef, index: c_uint) -> LLVMValueRef;
        fn LLVMAppendBasicBlockInContext(
            ctx: LLVMContextRef,
            fn_val: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMBasicBlockRef;
        fn LLVMPositionBuilderAtEnd(builder: LLVMBuilderRef, block: LLVMBasicBlockRef);
        fn LLVMGetInsertBlock(builder: LLVMBuilderRef) -> LLVMBasicBlockRef;
        fn LLVMGetBasicBlockTerminator(block: LLVMBasicBlockRef) -> LLVMValueRef;

        fn LLVMConstInt(int_ty: LLVMTypeRef, n: u64, sign_extend: c_int) -> LLVMValueRef;
        fn LLVMConstReal(real_ty: LLVMTypeRef, n: f64) -> LLVMValueRef;

        fn LLVMBuildAlloca(
            builder: LLVMBuilderRef,
            ty: LLVMTypeRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildLoad2(
            builder: LLVMBuilderRef,
            ty: LLVMTypeRef,
            pointer_val: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildStore(
            builder: LLVMBuilderRef,
            val: LLVMValueRef,
            ptr: LLVMValueRef,
        ) -> LLVMValueRef;
        fn LLVMBuildInBoundsGEP2(
            builder: LLVMBuilderRef,
            ty: LLVMTypeRef,
            pointer: LLVMValueRef,
            indices: *mut LLVMValueRef,
            num_indices: c_uint,
            name: *const c_char,
        ) -> LLVMValueRef;

        fn LLVMBuildAdd(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildSub(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildMul(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildSDiv(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildSRem(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildAnd(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildOr(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildXor(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildShl(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildAShr(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildLShr(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildIntToPtr(
            b: LLVMBuilderRef,
            val: LLVMValueRef,
            dest_ty: LLVMTypeRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildSelect(
            b: LLVMBuilderRef,
            if_val: LLVMValueRef,
            then_val: LLVMValueRef,
            else_val: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;

        fn LLVMBuildFAdd(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildFSub(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildFMul(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildFDiv(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildFRem(
            b: LLVMBuilderRef,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildFNeg(b: LLVMBuilderRef, v: LLVMValueRef, name: *const c_char) -> LLVMValueRef;
        fn LLVMBuildSIToFP(
            b: LLVMBuilderRef,
            val: LLVMValueRef,
            dest_ty: LLVMTypeRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildBitCast(
            b: LLVMBuilderRef,
            val: LLVMValueRef,
            dest_ty: LLVMTypeRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildZExt(
            b: LLVMBuilderRef,
            val: LLVMValueRef,
            dest_ty: LLVMTypeRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildICmp(
            b: LLVMBuilderRef,
            op: c_uint,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildFCmp(
            b: LLVMBuilderRef,
            op: c_uint,
            lhs: LLVMValueRef,
            rhs: LLVMValueRef,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildBr(b: LLVMBuilderRef, dest: LLVMBasicBlockRef) -> LLVMValueRef;
        fn LLVMBuildCondBr(
            b: LLVMBuilderRef,
            cond: LLVMValueRef,
            then_bb: LLVMBasicBlockRef,
            else_bb: LLVMBasicBlockRef,
        ) -> LLVMValueRef;
        fn LLVMBuildRetVoid(b: LLVMBuilderRef) -> LLVMValueRef;
        fn LLVMBuildRet(b: LLVMBuilderRef, v: LLVMValueRef) -> LLVMValueRef;
        fn LLVMBuildCall2(
            b: LLVMBuilderRef,
            fn_ty: LLVMTypeRef,
            callee: LLVMValueRef,
            args: *mut LLVMValueRef,
            num_args: c_uint,
            name: *const c_char,
        ) -> LLVMValueRef;
        fn LLVMBuildExtractValue(
            b: LLVMBuilderRef,
            agg_val: LLVMValueRef,
            index: c_uint,
            name: *const c_char,
        ) -> LLVMValueRef;

        fn LLVMVerifyModule(
            m: LLVMModuleRef,
            action: c_uint,
            out_message: *mut *mut c_char,
        ) -> c_int;
        fn LLVMArrayType2(element_type: LLVMTypeRef, element_count: u64) -> LLVMTypeRef;
        fn LLVMDisposeMessage(msg: *mut c_char);

        fn LLVMGetDefaultTargetTriple() -> *mut c_char;
        fn LLVMGetTargetFromTriple(
            triple: *const c_char,
            t: *mut LLVMTargetRef,
            err_msg: *mut *mut c_char,
        ) -> c_int;
        fn LLVMCreateTargetMachine(
            t: LLVMTargetRef,
            triple: *const c_char,
            cpu: *const c_char,
            features: *const c_char,
            level: c_uint,
            reloc: c_uint,
            code_model: c_uint,
        ) -> LLVMTargetMachineRef;
        fn LLVMCreatePassBuilderOptions() -> LLVMPassBuilderOptionsRef;
        fn LLVMDisposePassBuilderOptions(opts: LLVMPassBuilderOptionsRef);
        fn LLVMRunPasses(
            m: LLVMModuleRef,
            passes: *const c_char,
            tm: LLVMTargetMachineRef,
            opts: LLVMPassBuilderOptionsRef,
        ) -> LLVMErrorRef;
    }

    /// LLVM `LLVMIntPredicate` codes for `LLVMBuildICmp`.
    #[repr(u32)]
    #[derive(Clone, Copy, Debug)]
    pub enum ICmp {
        Eq = 32,
        Ne = 33,
        Ugt = 34,
        Uge = 35,
        Ult = 36,
        Ule = 37,
        Sgt = 38,
        Sge = 39,
        Slt = 40,
        Sle = 41,
    }

    /// LLVM `LLVMRealPredicate` codes for `LLVMBuildFCmp`.
    #[repr(u32)]
    #[derive(Clone, Copy, Debug)]
    pub enum FCmp {
        Oeq = 1,
        Ogt = 2,
        Oge = 3,
        Olt = 4,
        Ole = 5,
        One = 6,
        Ord = 7,
        Une = 14,
    }

    /// Safe opaque handle to an LLVM IR value inside an active `OrcIrBuilder`.
    #[derive(Clone, Copy, Debug)]
    pub struct IrVal(LLVMValueRef);

    /// Safe opaque handle to an LLVM IR type inside an active `OrcIrBuilder`.
    #[derive(Clone, Copy, Debug)]
    pub struct IrType(LLVMTypeRef);

    /// Safe opaque handle to an LLVM IR basic block inside an active `OrcIrBuilder`.
    #[derive(Clone, Copy, Debug)]
    pub struct IrBlock(LLVMBasicBlockRef);

    static LLVM_DLL_READY: OnceLock<Result<(), String>> = OnceLock::new();

    /// Probe whether `LLVM-C.dll` (Windows) / linked LLVM 23 shared library
    /// (Unix/macOS) is already loaded in this process without triggering `LoadLibraryW` (`P3-3`).
    pub fn is_llvm_loaded() -> bool {
        #[cfg(windows)]
        {
            LLVM_DLL_READY.get().is_some_and(|r| r.is_ok())
        }
        #[cfg(not(windows))]
        {
            ORC_SESSION.get().is_some_and(|r| r.is_ok())
        }
    }

    /// Probe whether `LLVM-C.dll` (Windows) / linked LLVM 23 shared library
    /// (Unix/macOS) is loadable in this process. Never called when `--jit=off`,
    /// preserving zero cold-start overhead.
    pub fn is_available() -> bool {
        ensure_llvm_loaded().is_ok()
    }

    fn ensure_llvm_loaded() -> Result<(), String> {
        LLVM_DLL_READY
            .get_or_init(|| {
                #[cfg(windows)]
                {
                    let dll: Vec<u16> = "LLVM-C.dll\0".encode_utf16().collect();
                    // SAFETY: `dll` is a NUL-terminated UTF-16 string; `GetModuleHandleW`
                    // and `LoadLibraryW` are standard Win32 dynamic loader APIs.
                    let handle = unsafe {
                        let existing = GetModuleHandleW(dll.as_ptr());
                        if !existing.is_null() {
                            existing
                        } else {
                            LoadLibraryW(dll.as_ptr())
                        }
                    };
                    if handle.is_null() {
                        return Err("LLVM-C.dll not found on PATH".to_string());
                    }
                    Ok(())
                }
                #[cfg(not(windows))]
                {
                    Ok(())
                }
            })
            .clone()
    }

    unsafe fn take_llvm_error(err: LLVMErrorRef) -> Option<String> {
        if err.is_null() {
            return None;
        }
        // SAFETY: Caller guarantees `err` is a non-null `LLVMErrorRef` owned by this call.
        unsafe {
            let ptr = LLVMGetErrorMessage(err);
            let msg = if ptr.is_null() {
                "unknown LLVM ORC error".to_string()
            } else {
                let s = CStr::from_ptr(ptr).to_string_lossy().into_owned();
                LLVMDisposeErrorMessage(ptr);
                s
            };
            Some(msg)
        }
    }

    struct OrcSession {
        lljit: LLVMOrcLLJITRef,
        main_jd: LLVMOrcJITDylibRef,
        tm: LLVMTargetMachineRef,
        used_bytes: usize,
        lru: Vec<Weak<OrcJitFn>>,
        evictions: u64,
    }

    // SAFETY: `OrcSession` is stored inside a process-wide `Mutex<OrcSession>` so
    // all ORC mutations and `TargetMachine` uses are strictly serialized.
    unsafe impl Send for OrcSession {}

    static ORC_SESSION: OnceLock<Result<Mutex<OrcSession>, String>> = OnceLock::new();
    static NEXT_SYMBOL_ID: AtomicU64 = AtomicU64::new(1);
    static LRU_CLOCK: AtomicU64 = AtomicU64::new(1);

    /// Return current ORC code cache `(used_bytes, eviction_count)` (`P3-5`).
    pub fn cache_stats() -> (usize, u64) {
        let Some(Ok(sess_lock)) = ORC_SESSION.get() else {
            return (0, 0);
        };
        match sess_lock.lock() {
            Ok(sess) => (sess.used_bytes, sess.evictions),
            Err(_) => (0, 0),
        }
    }

    fn get_session() -> Result<&'static Mutex<OrcSession>, String> {
        ensure_llvm_loaded()?;
        let res = ORC_SESSION.get_or_init(|| {
            // Initialize x86 and aarch64 targets directly (matching `emit_object_with_cpu`)
            // rather than `Target::initialize_native`, whose `LLVM_InitializeNative*`
            // C wrappers fail to link on `x86_64-apple-darwin` under `llvm23-1-no-llvm-linking`.
            let init_cfg = super::InitializationConfig {
                asm_parser: false,
                asm_printer: true,
                base: true,
                disassembler: false,
                info: true,
                machine_code: true,
            };
            super::Target::initialize_x86(&init_cfg);
            super::Target::initialize_aarch64(&init_cfg);

            // SAFETY: Native target is initialized and `LLVM-C.dll` is loaded;
            // all returned LLVM handles are checked for null/error before use.
            unsafe {
                let mut jtmb: LLVMOrcJITTargetMachineBuilderRef = ptr::null_mut();
                if let Some(e) =
                    take_llvm_error(LLVMOrcJITTargetMachineBuilderDetectHost(&mut jtmb))
                {
                    return Err(format!("ORC host detect failed: {e}"));
                }
                let builder = LLVMOrcCreateLLJITBuilder();
                if builder.is_null() {
                    return Err("LLVMOrcCreateLLJITBuilder returned null".to_string());
                }
                LLVMOrcLLJITBuilderSetJITTargetMachineBuilder(builder, jtmb);
                let mut lljit: LLVMOrcLLJITRef = ptr::null_mut();
                if let Some(e) = take_llvm_error(LLVMOrcCreateLLJIT(&mut lljit, builder)) {
                    return Err(format!("LLVMOrcCreateLLJIT failed: {e}"));
                }
                let main_jd = LLVMOrcLLJITGetMainJITDylib(lljit);
                if main_jd.is_null() {
                    return Err("LLVMOrcLLJITGetMainJITDylib returned null".to_string());
                }

                // Reusable host TargetMachine for the lightweight Tier-1 IR pass pipeline.
                let triple = LLVMGetDefaultTargetTriple();
                let mut target: LLVMTargetRef = ptr::null_mut();
                let mut err_msg: *mut c_char = ptr::null_mut();
                let rc = LLVMGetTargetFromTriple(triple, &mut target, &mut err_msg);
                if rc != 0 {
                    let msg = if !err_msg.is_null() {
                        let s = CStr::from_ptr(err_msg).to_string_lossy().into_owned();
                        LLVMDisposeMessage(err_msg);
                        s
                    } else {
                        "unknown target triple".to_string()
                    };
                    LLVMDisposeMessage(triple);
                    return Err(format!("LLVMGetTargetFromTriple failed: {msg}"));
                }
                let cpu = c"generic";
                let feats = c"";
                let tm = LLVMCreateTargetMachine(
                    target,
                    triple,
                    cpu.as_ptr(),
                    feats.as_ptr(),
                    2, // LLVMCodeGenLevelDefault
                    0, // LLVMRelocDefault
                    0, // LLVMCodeModelDefault
                );
                LLVMDisposeMessage(triple);
                if tm.is_null() {
                    return Err("LLVMCreateTargetMachine returned null".to_string());
                }
                Ok(Mutex::new(OrcSession {
                    lljit,
                    main_jd,
                    tm,
                    used_bytes: 0,
                    lru: Vec::new(),
                    evictions: 0,
                }))
            }
        });
        res.as_ref().map_err(|e| e.clone())
    }

    struct OrcCodeSlot {
        addr: LLVMOrcExecutorAddress,
        rt: LLVMOrcResourceTrackerRef,
        est_bytes: usize,
    }

    /// A live Tier-1 JIT-compiled native function backed by an ORC v2
    /// `ResourceTracker`. Dropping the last `Arc<OrcJitFn>` or evicting via
    /// LRU removes and releases its JITted code cleanly and returns its budget
    /// to `code_cache_mb` (`P3-5`).
    pub struct OrcJitFn {
        id: u64,
        slot: RwLock<Option<OrcCodeSlot>>,
        last_used: AtomicU64,
    }

    // SAFETY: Compiled machine code emitted by ORC v2 is read-only executable
    // memory while `slot` holds `Some`, and `RwLock`/`ORC_SESSION` synchronize eviction & teardown.
    unsafe impl Send for OrcJitFn {}
    // SAFETY: Concurrent callers acquire a shared `RwLock` read lock over `slot` and
    // execute immutable native code with disjoint stack buffers.
    unsafe impl Sync for OrcJitFn {}

    impl std::fmt::Debug for OrcJitFn {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let (addr, est_bytes) = self
                .slot
                .try_read()
                .ok()
                .and_then(|g| g.as_ref().map(|c| (c.addr, c.est_bytes)))
                .unwrap_or((0, 0));
            f.debug_struct("OrcJitFn")
                .field("id", &self.id)
                .field("addr", &format_args!("0x{:x}", addr))
                .field("est_bytes", &est_bytes)
                .finish()
        }
    }

    impl Drop for OrcJitFn {
        fn drop(&mut self) {
            let Some(code) = self.slot.get_mut().ok().and_then(|s| s.take()) else {
                return;
            };
            if code.rt.is_null() {
                return;
            }
            if let Ok(sess_lock) = get_session() {
                if let Ok(mut sess) = sess_lock.lock() {
                    // SAFETY: `code.rt` is owned exclusively by this `OrcJitFn` and
                    // was created on `sess.main_jd`; removing + releasing it frees the
                    // JITted machine code cleanly once the last `Arc<OrcJitFn>` drops.
                    unsafe {
                        let err = LLVMOrcResourceTrackerRemove(code.rt);
                        let _ = take_llvm_error(err);
                        LLVMOrcReleaseResourceTracker(code.rt);
                    }
                    sess.used_bytes = sess.used_bytes.saturating_sub(code.est_bytes);
                    crate::vm::jit::record_jit_cache_stats(sess.used_bytes, sess.evictions);
                }
            }
        }
    }

    impl OrcJitFn {
        /// Invoke the compiled Tier-1 function safely using caller-provided stack
        /// buffers for arguments, deopt slot spill, and poll/depth tracking.
        #[allow(clippy::too_many_arguments)]
        #[inline]
        pub fn call(
            &self,
            in_tags: &[i64],
            in_vals: &[i64],
            out_tags: &mut [i64],
            out_vals: &mut [i64],
            poll_counter: &mut u64,
            poll_limit: u64,
            depth: u64,
            max_depth: u64,
        ) -> JitExecResult {
            let Ok(guard) = self.slot.read() else {
                return JitExecResult {
                    status: JIT_STATUS_DEOPT,
                    deopt_id: u64::MAX,
                    ..JitExecResult::default()
                };
            };
            let Some(ref code) = *guard else {
                return JitExecResult {
                    status: JIT_STATUS_DEOPT,
                    deopt_id: u64::MAX,
                    ..JitExecResult::default()
                };
            };
            self.last_used
                .store(LRU_CLOCK.load(Ordering::Relaxed), Ordering::Relaxed);
            let mut res = JitExecResult::default();
            // SAFETY: `code.addr` was resolved from LLVM ORC v2 for a verified IR
            // function with the exact `JitEntryFn` C ABI signature; holding `guard`
            // keeps `code.rt` alive across this call, and all slice pointers are valid
            // for the exact slot counts encoded at compile time.
            unsafe {
                let func: JitEntryFn = std::mem::transmute(code.addr as usize);
                func(
                    in_tags.as_ptr(),
                    in_vals.as_ptr(),
                    out_tags.as_mut_ptr(),
                    out_vals.as_mut_ptr(),
                    poll_counter as *mut u64,
                    poll_limit,
                    depth,
                    max_depth,
                    &mut res as *mut JitExecResult,
                );
            }
            res
        }
    }

    /// Safe builder over an owned `LLVMContextRef` + `LLVMModuleRef` + `LLVMBuilderRef`.
    /// Consumed by [`compile_module`] which verifies, optimizes, and transfers
    /// ownership into ORC v2 LLJIT.
    pub struct OrcIrBuilder {
        ctx: LLVMContextRef,
        module: LLVMModuleRef,
        builder: LLVMBuilderRef,
        ty_void: LLVMTypeRef,
        ty_i1: LLVMTypeRef,
        ty_i8: LLVMTypeRef,
        ty_i64: LLVMTypeRef,
        ty_f64: LLVMTypeRef,
        ty_ptr: LLVMTypeRef,
        ty_i64_i1: LLVMTypeRef,
        sadd_ovf: Option<(LLVMTypeRef, LLVMValueRef)>,
        ssub_ovf: Option<(LLVMTypeRef, LLVMValueRef)>,
        smul_ovf: Option<(LLVMTypeRef, LLVMValueRef)>,
    }

    impl Drop for OrcIrBuilder {
        fn drop(&mut self) {
            // SAFETY: Disposes any LLVM handles not yet transferred to ORC v2 on error.
            unsafe {
                if !self.builder.is_null() {
                    LLVMDisposeBuilder(self.builder);
                    self.builder = ptr::null_mut();
                }
                if !self.module.is_null() {
                    LLVMDisposeModule(self.module);
                    self.module = ptr::null_mut();
                }
                if !self.ctx.is_null() {
                    LLVMContextDispose(self.ctx);
                    self.ctx = ptr::null_mut();
                }
            }
        }
    }

    impl OrcIrBuilder {
        fn new(module_name: &str) -> Result<Self, String> {
            ensure_llvm_loaded()?;
            let cname = CString::new(module_name).map_err(|_| "invalid module name".to_string())?;
            // SAFETY: `LLVM-C.dll` is loaded and `cname` is NUL-terminated.
            unsafe {
                let ctx = LLVMContextCreate();
                if ctx.is_null() {
                    return Err("LLVMContextCreate returned null".to_string());
                }
                let module = LLVMModuleCreateWithNameInContext(cname.as_ptr(), ctx);
                if module.is_null() {
                    LLVMContextDispose(ctx);
                    return Err("LLVMModuleCreateWithNameInContext returned null".to_string());
                }
                let builder = LLVMCreateBuilderInContext(ctx);
                if builder.is_null() {
                    LLVMDisposeModule(module);
                    LLVMContextDispose(ctx);
                    return Err("LLVMCreateBuilderInContext returned null".to_string());
                }
                let ty_void = LLVMVoidTypeInContext(ctx);
                let ty_i1 = LLVMInt1TypeInContext(ctx);
                let ty_i8 = LLVMInt8TypeInContext(ctx);
                let ty_i64 = LLVMInt64TypeInContext(ctx);
                let ty_f64 = LLVMDoubleTypeInContext(ctx);
                let ty_ptr = LLVMPointerTypeInContext(ctx, 0);
                let mut fields = [ty_i64, ty_i1];
                let ty_i64_i1 = LLVMStructTypeInContext(ctx, fields.as_mut_ptr(), 2, 0);
                Ok(Self {
                    ctx,
                    module,
                    builder,
                    ty_void,
                    ty_i1,
                    ty_i8,
                    ty_i64,
                    ty_f64,
                    ty_ptr,
                    ty_i64_i1,
                    sadd_ovf: None,
                    ssub_ovf: None,
                    smul_ovf: None,
                })
            }
        }

        pub fn ty_void(&self) -> IrType {
            IrType(self.ty_void)
        }
        pub fn ty_i1(&self) -> IrType {
            IrType(self.ty_i1)
        }
        pub fn ty_i64(&self) -> IrType {
            IrType(self.ty_i64)
        }
        pub fn ty_f64(&self) -> IrType {
            IrType(self.ty_f64)
        }
        pub fn ty_ptr(&self) -> IrType {
            IrType(self.ty_ptr)
        }

        pub fn fn_type(&self, ret: IrType, params: &[IrType]) -> IrType {
            let mut raw: Vec<LLVMTypeRef> = params.iter().map(|t| t.0).collect();
            // SAFETY: All `LLVMTypeRef`s belong to `self.ctx`.
            unsafe {
                IrType(LLVMFunctionType(
                    ret.0,
                    raw.as_mut_ptr(),
                    raw.len() as c_uint,
                    0,
                ))
            }
        }

        pub fn add_function(&self, name: &str, fn_ty: IrType) -> IrVal {
            let cname = CString::new(name).unwrap_or_else(|_| CString::new("jit_fn").unwrap());
            // SAFETY: `self.module` and `fn_ty` belong to `self.ctx`.
            unsafe { IrVal(LLVMAddFunction(self.module, cname.as_ptr(), fn_ty.0)) }
        }

        pub fn get_param(&self, func: IrVal, idx: u32) -> IrVal {
            // SAFETY: `func` is an `LLVMValueRef` function in `self.module`.
            unsafe { IrVal(LLVMGetParam(func.0, idx)) }
        }

        pub fn append_block(&self, func: IrVal, name: &str) -> IrBlock {
            let cname = CString::new(name).unwrap_or_else(|_| CString::new("bb").unwrap());
            // SAFETY: `func` belongs to `self.ctx`.
            unsafe {
                IrBlock(LLVMAppendBasicBlockInContext(
                    self.ctx,
                    func.0,
                    cname.as_ptr(),
                ))
            }
        }

        pub fn position_at_end(&self, bb: IrBlock) {
            // SAFETY: `bb` belongs to `self.ctx`.
            unsafe { LLVMPositionBuilderAtEnd(self.builder, bb.0) }
        }

        pub fn current_block(&self) -> IrBlock {
            // SAFETY: Queries the active insert block of `self.builder`.
            unsafe { IrBlock(LLVMGetInsertBlock(self.builder)) }
        }

        pub fn current_block_terminated(&self) -> bool {
            // SAFETY: Queries terminator of active insert block in `self.builder`.
            unsafe {
                let bb = LLVMGetInsertBlock(self.builder);
                !bb.is_null() && !LLVMGetBasicBlockTerminator(bb).is_null()
            }
        }

        pub fn const_i1(&self, v: bool) -> IrVal {
            // SAFETY: `self.ty_i1` belongs to `self.ctx`.
            unsafe { IrVal(LLVMConstInt(self.ty_i1, u64::from(v), 0)) }
        }

        pub fn const_i64(&self, v: i64) -> IrVal {
            // SAFETY: `self.ty_i64` belongs to `self.ctx`.
            unsafe { IrVal(LLVMConstInt(self.ty_i64, v as u64, 1)) }
        }

        pub fn const_f64(&self, v: f64) -> IrVal {
            // SAFETY: `self.ty_f64` belongs to `self.ctx`.
            unsafe { IrVal(LLVMConstReal(self.ty_f64, v)) }
        }

        pub fn alloca_i64(&self, name: &str) -> IrVal {
            let cname = CString::new(name).unwrap_or_else(|_| CString::new("s").unwrap());
            // SAFETY: Builder is positioned inside an active basic block.
            unsafe { IrVal(LLVMBuildAlloca(self.builder, self.ty_i64, cname.as_ptr())) }
        }

        pub fn alloca_i64_array(&self, count: u64, name: &str) -> IrVal {
            let cname = CString::new(name).unwrap_or_else(|_| CString::new("sa").unwrap());
            // SAFETY: `self.ty_i64` is a valid type in `self.ctx` and the builder
            // is positioned inside an active basic block.
            unsafe {
                let arr_ty = LLVMArrayType2(self.ty_i64, count);
                IrVal(LLVMBuildAlloca(self.builder, arr_ty, cname.as_ptr()))
            }
        }

        pub fn load_i64(&self, ptr: IrVal) -> IrVal {
            // SAFETY: `ptr` is an LLVM pointer value in `self.ctx`.
            unsafe {
                IrVal(LLVMBuildLoad2(
                    self.builder,
                    self.ty_i64,
                    ptr.0,
                    c"".as_ptr(),
                ))
            }
        }

        pub fn store(&self, val: IrVal, ptr: IrVal) {
            // SAFETY: `val` and `ptr` belong to `self.ctx`.
            unsafe {
                LLVMBuildStore(self.builder, val.0, ptr.0);
            }
        }

        pub fn gep_i64(&self, base_ptr: IrVal, idx: i64) -> IrVal {
            let mut idx_val = self.const_i64(idx).0;
            // SAFETY: `base_ptr` is an i64 pointer in `self.ctx`.
            unsafe {
                IrVal(LLVMBuildInBoundsGEP2(
                    self.builder,
                    self.ty_i64,
                    base_ptr.0,
                    &mut idx_val,
                    1,
                    c"".as_ptr(),
                ))
            }
        }
        pub fn gep_i64_dyn(&self, base_ptr: IrVal, idx: IrVal) -> IrVal {
            let mut idx_val = idx.0;
            // SAFETY: `base_ptr` is an i64 element pointer and `idx` is a bounds-checked i64 offset.
            unsafe {
                IrVal(LLVMBuildInBoundsGEP2(
                    self.builder,
                    self.ty_i64,
                    base_ptr.0,
                    &mut idx_val,
                    1,
                    c"".as_ptr(),
                ))
            }
        }
        pub fn gep_i8_dyn(&self, base_ptr: IrVal, idx: IrVal) -> IrVal {
            let mut idx_val = idx.0;
            // SAFETY: `base_ptr` is an i8 byte pointer and `idx` is a bounds-checked i64 offset.
            unsafe {
                IrVal(LLVMBuildInBoundsGEP2(
                    self.builder,
                    self.ty_i8,
                    base_ptr.0,
                    &mut idx_val,
                    1,
                    c"".as_ptr(),
                ))
            }
        }
        pub fn load_i8_zext_i64(&self, ptr: IrVal) -> IrVal {
            // SAFETY: `ptr` is a bounds-checked i8 pointer in `self.ctx`.
            unsafe {
                let b = LLVMBuildLoad2(self.builder, self.ty_i8, ptr.0, c"".as_ptr());
                IrVal(LLVMBuildZExt(self.builder, b, self.ty_i64, c"".as_ptr()))
            }
        }
        pub fn inttoptr(&self, val: IrVal) -> IrVal {
            // SAFETY: `val` is a host pointer encoded as i64 in `self.ctx`.
            unsafe {
                IrVal(LLVMBuildIntToPtr(
                    self.builder,
                    val.0,
                    self.ty_ptr,
                    c"".as_ptr(),
                ))
            }
        }
        pub fn lshr(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: Caller guards `0 <= b < 64` prior to `lshr`.
            unsafe { IrVal(LLVMBuildLShr(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn select(&self, cond: IrVal, t: IrVal, f: IrVal) -> IrVal {
            // SAFETY: `cond` is i1 and `t`/`f` have matching types in `self.ctx`.
            unsafe {
                IrVal(LLVMBuildSelect(
                    self.builder,
                    cond.0,
                    t.0,
                    f.0,
                    c"".as_ptr(),
                ))
            }
        }

        fn ensure_ovf_intrinsic(&mut self, which: u8) -> (LLVMTypeRef, LLVMValueRef) {
            let slot = match which {
                0 => &mut self.sadd_ovf,
                1 => &mut self.ssub_ovf,
                _ => &mut self.smul_ovf,
            };
            if let Some(pair) = *slot {
                return pair;
            }
            let name = match which {
                0 => c"llvm.sadd.with.overflow.i64",
                1 => c"llvm.ssub.with.overflow.i64",
                _ => c"llvm.smul.with.overflow.i64",
            };
            let mut params = [self.ty_i64, self.ty_i64];
            // SAFETY: Declares standard LLVM checked signed overflow intrinsic on `self.module`.
            let pair = unsafe {
                let fty = LLVMFunctionType(self.ty_i64_i1, params.as_mut_ptr(), 2, 0);
                let fval = LLVMAddFunction(self.module, name.as_ptr(), fty);
                (fty, fval)
            };
            *slot = Some(pair);
            pair
        }

        pub fn checked_sadd(&mut self, a: IrVal, b: IrVal) -> (IrVal, IrVal) {
            let (fty, fval) = self.ensure_ovf_intrinsic(0);
            let mut args = [a.0, b.0];
            // SAFETY: `args` match `(i64, i64) -> { i64, i1 }`.
            unsafe {
                let agg =
                    LLVMBuildCall2(self.builder, fty, fval, args.as_mut_ptr(), 2, c"".as_ptr());
                let res = LLVMBuildExtractValue(self.builder, agg, 0, c"".as_ptr());
                let ovf = LLVMBuildExtractValue(self.builder, agg, 1, c"".as_ptr());
                (IrVal(res), IrVal(ovf))
            }
        }

        pub fn checked_ssub(&mut self, a: IrVal, b: IrVal) -> (IrVal, IrVal) {
            let (fty, fval) = self.ensure_ovf_intrinsic(1);
            let mut args = [a.0, b.0];
            // SAFETY: `args` match `(i64, i64) -> { i64, i1 }`.
            unsafe {
                let agg =
                    LLVMBuildCall2(self.builder, fty, fval, args.as_mut_ptr(), 2, c"".as_ptr());
                let res = LLVMBuildExtractValue(self.builder, agg, 0, c"".as_ptr());
                let ovf = LLVMBuildExtractValue(self.builder, agg, 1, c"".as_ptr());
                (IrVal(res), IrVal(ovf))
            }
        }

        pub fn checked_smul(&mut self, a: IrVal, b: IrVal) -> (IrVal, IrVal) {
            let (fty, fval) = self.ensure_ovf_intrinsic(2);
            let mut args = [a.0, b.0];
            // SAFETY: `args` match `(i64, i64) -> { i64, i1 }`.
            unsafe {
                let agg =
                    LLVMBuildCall2(self.builder, fty, fval, args.as_mut_ptr(), 2, c"".as_ptr());
                let res = LLVMBuildExtractValue(self.builder, agg, 0, c"".as_ptr());
                let ovf = LLVMBuildExtractValue(self.builder, agg, 1, c"".as_ptr());
                (IrVal(res), IrVal(ovf))
            }
        }

        pub fn add(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: `a`, `b` are i64 values in `self.ctx`.
            unsafe { IrVal(LLVMBuildAdd(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn sub(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: `a`, `b` are i64 values in `self.ctx`.
            unsafe { IrVal(LLVMBuildSub(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn mul(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: `a`, `b` are i64 values in `self.ctx`.
            unsafe { IrVal(LLVMBuildMul(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn sdiv(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: Caller emits zero and `i64::MIN / -1` guards prior to `sdiv`.
            unsafe { IrVal(LLVMBuildSDiv(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn srem(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: Caller emits zero (and `i64::MIN % -1` -> 0) guards prior to `srem`.
            unsafe { IrVal(LLVMBuildSRem(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn bit_and(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: `a`, `b` are integer values in `self.ctx`.
            unsafe { IrVal(LLVMBuildAnd(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn bit_or(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: `a`, `b` are integer values in `self.ctx`.
            unsafe { IrVal(LLVMBuildOr(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn bit_xor(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: `a`, `b` are integer values in `self.ctx`.
            unsafe { IrVal(LLVMBuildXor(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn shl(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: Caller guards `0 <= b < 64` prior to `shl`.
            unsafe { IrVal(LLVMBuildShl(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn ashr(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: Caller guards `0 <= b < 64` prior to `ashr`.
            unsafe { IrVal(LLVMBuildAShr(self.builder, a.0, b.0, c"".as_ptr())) }
        }

        pub fn fadd(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: `a`, `b` are f64 values in `self.ctx`.
            unsafe { IrVal(LLVMBuildFAdd(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn fsub(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: `a`, `b` are f64 values in `self.ctx`.
            unsafe { IrVal(LLVMBuildFSub(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn fmul(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: `a`, `b` are f64 values in `self.ctx`.
            unsafe { IrVal(LLVMBuildFMul(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn fdiv(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: `a`, `b` are f64 values in `self.ctx`.
            unsafe { IrVal(LLVMBuildFDiv(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn frem(&self, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: `a`, `b` are f64 values in `self.ctx`.
            unsafe { IrVal(LLVMBuildFRem(self.builder, a.0, b.0, c"".as_ptr())) }
        }
        pub fn fneg(&self, a: IrVal) -> IrVal {
            // SAFETY: `a` is an f64 value in `self.ctx`.
            unsafe { IrVal(LLVMBuildFNeg(self.builder, a.0, c"".as_ptr())) }
        }
        pub fn sitofp(&self, a: IrVal) -> IrVal {
            // SAFETY: `a` is an i64 value in `self.ctx`.
            unsafe {
                IrVal(LLVMBuildSIToFP(
                    self.builder,
                    a.0,
                    self.ty_f64,
                    c"".as_ptr(),
                ))
            }
        }
        pub fn bitcast_f64_to_i64(&self, a: IrVal) -> IrVal {
            // SAFETY: `f64` and `i64` have identical 64-bit size.
            unsafe {
                IrVal(LLVMBuildBitCast(
                    self.builder,
                    a.0,
                    self.ty_i64,
                    c"".as_ptr(),
                ))
            }
        }
        pub fn bitcast_i64_to_f64(&self, a: IrVal) -> IrVal {
            // SAFETY: `i64` and `f64` have identical 64-bit size.
            unsafe {
                IrVal(LLVMBuildBitCast(
                    self.builder,
                    a.0,
                    self.ty_f64,
                    c"".as_ptr(),
                ))
            }
        }
        pub fn zext_i1_to_i64(&self, a: IrVal) -> IrVal {
            // SAFETY: `a` is an i1 value in `self.ctx`.
            unsafe { IrVal(LLVMBuildZExt(self.builder, a.0, self.ty_i64, c"".as_ptr())) }
        }

        pub fn icmp(&self, op: ICmp, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: `a`, `b` are matching integer values in `self.ctx`.
            unsafe {
                IrVal(LLVMBuildICmp(
                    self.builder,
                    op as c_uint,
                    a.0,
                    b.0,
                    c"".as_ptr(),
                ))
            }
        }
        pub fn fcmp(&self, op: FCmp, a: IrVal, b: IrVal) -> IrVal {
            // SAFETY: `a`, `b` are f64 values in `self.ctx`.
            unsafe {
                IrVal(LLVMBuildFCmp(
                    self.builder,
                    op as c_uint,
                    a.0,
                    b.0,
                    c"".as_ptr(),
                ))
            }
        }
        pub fn br(&self, dest: IrBlock) {
            // SAFETY: `dest` belongs to the active function.
            unsafe {
                LLVMBuildBr(self.builder, dest.0);
            }
        }
        pub fn cond_br(&self, cond: IrVal, then_bb: IrBlock, else_bb: IrBlock) {
            // SAFETY: `cond` is i1 and both blocks belong to the active function.
            unsafe {
                LLVMBuildCondBr(self.builder, cond.0, then_bb.0, else_bb.0);
            }
        }
        pub fn ret_void(&self) {
            // SAFETY: Active function returns void.
            unsafe {
                LLVMBuildRetVoid(self.builder);
            }
        }
        pub fn ret(&self, val: IrVal) {
            // SAFETY: `val` matches active function's return type.
            unsafe {
                LLVMBuildRet(self.builder, val.0);
            }
        }
        pub fn call(&self, fn_ty: IrType, callee: IrVal, args: &[IrVal]) -> IrVal {
            let mut raw: Vec<LLVMValueRef> = args.iter().map(|v| v.0).collect();
            // SAFETY: `callee` and `args` match `fn_ty` in `self.ctx`.
            unsafe {
                IrVal(LLVMBuildCall2(
                    self.builder,
                    fn_ty.0,
                    callee.0,
                    raw.as_mut_ptr(),
                    raw.len() as c_uint,
                    c"".as_ptr(),
                ))
            }
        }
    }

    /// Build, verify, optimize (`default<O1>`), and materialize one Tier-1 JIT
    /// function into LLVM 23 ORC v2 LLJIT, enforcing LRU eviction at `code_cache_mb`.
    pub fn compile_module(
        base_name: &str,
        est_bytes: usize,
        code_cache_mb: usize,
        build: impl FnOnce(&mut OrcIrBuilder, &str) -> Result<(), String>,
    ) -> Result<Arc<OrcJitFn>, String> {
        let cap_bytes = code_cache_mb.max(1).saturating_mul(1024 * 1024);
        compile_module_with_cap_bytes(base_name, est_bytes, cap_bytes, build)
    }

    /// Build, verify, optimize (`default<O1>`), and materialize one Tier-1 JIT
    /// function with an explicit byte cap for LRU `LLVMOrcResourceTracker` eviction (`P3-5`).
    pub fn compile_module_with_cap_bytes(
        base_name: &str,
        est_bytes: usize,
        cap_bytes: usize,
        build: impl FnOnce(&mut OrcIrBuilder, &str) -> Result<(), String>,
    ) -> Result<Arc<OrcJitFn>, String> {
        let sess_lock = get_session()?;
        let cap_bytes = cap_bytes.max(1);
        let id = NEXT_SYMBOL_ID.fetch_add(1, Ordering::Relaxed);
        let sym_name = format!("__spid3r_jit_{id}");
        let mod_name = format!("jit_{base_name}_{id}");

        let mut ir = OrcIrBuilder::new(&mod_name)?;
        build(&mut ir, &sym_name)?;

        // Verify the module before running passes or handing it to ORC.
        // SAFETY: `ir.module` is a valid module in `ir.ctx`; `LLVMReturnStatusAction = 2`.
        let verify_err = unsafe {
            let mut msg: *mut c_char = ptr::null_mut();
            let rc = LLVMVerifyModule(ir.module, 2, &mut msg);
            if rc != 0 {
                let s = if !msg.is_null() {
                    let text = CStr::from_ptr(msg).to_string_lossy().into_owned();
                    LLVMDisposeMessage(msg);
                    text
                } else {
                    "LLVMVerifyModule failed".to_string()
                };
                Some(s)
            } else {
                if !msg.is_null() {
                    LLVMDisposeMessage(msg);
                }
                None
            }
        };
        if let Some(msg) = verify_err {
            return Err(format!("JIT IR verify failed: {msg}"));
        }

        let mut sess = sess_lock
            .lock()
            .map_err(|_| "ORC session mutex poisoned".to_string())?;
        // Prune dropped entries and evict LRU idle modules until within `cap_bytes` (`P3-5`).
        sess.lru.retain(|w| w.strong_count() > 0);
        while sess.used_bytes.saturating_add(est_bytes) > cap_bytes {
            let mut victim_pos: Option<usize> = None;
            let mut oldest_ts = u64::MAX;
            for (idx, w) in sess.lru.iter().enumerate() {
                let Some(arc) = w.upgrade() else {
                    continue;
                };
                let ts = arc.last_used.load(Ordering::Relaxed);
                if ts <= oldest_ts && arc.slot.try_read().map(|g| g.is_some()).unwrap_or(false) {
                    oldest_ts = ts;
                    victim_pos = Some(idx);
                }
            }
            let Some(pos) = victim_pos else {
                break;
            };
            let weak = sess.lru.swap_remove(pos);
            let Some(victim_arc) = weak.upgrade() else {
                continue;
            };
            let Ok(mut write_guard) = victim_arc.slot.try_write() else {
                continue;
            };
            let Some(code) = write_guard.take() else {
                continue;
            };
            if !code.rt.is_null() {
                // SAFETY: `code.rt` belongs to `sess.main_jd` and `write_guard`
                // guarantees no concurrent `OrcJitFn::call` holds a read lock on it.
                unsafe {
                    let err = LLVMOrcResourceTrackerRemove(code.rt);
                    let _ = take_llvm_error(err);
                    LLVMOrcReleaseResourceTracker(code.rt);
                }
            }
            sess.used_bytes = sess.used_bytes.saturating_sub(code.est_bytes);
            sess.evictions += 1;
            crate::vm::jit::record_jit_cache_stats(sess.used_bytes, sess.evictions);
        }
        if sess.used_bytes.saturating_add(est_bytes) > cap_bytes {
            return Err("JIT code cache limit reached".to_string());
        }

        // Run fast `default<O1>` Tier-1 pass pipeline (`P3-5`).
        // SAFETY: `ir.module` is verified and `sess.tm` is valid under the session lock.
        let pass_err = unsafe {
            let opts = LLVMCreatePassBuilderOptions();
            let err = LLVMRunPasses(ir.module, c"default<O1>".as_ptr(), sess.tm, opts);
            LLVMDisposePassBuilderOptions(opts);
            take_llvm_error(err)
        };
        if let Some(e) = pass_err {
            return Err(format!("JIT pass pipeline failed: {e}"));
        }

        // Dispose builder before transferring (ctx, module) ownership into ORC TSM.
        // SAFETY: `ir.builder` is disposed, and ownership of `ir.ctx` and `ir.module`
        // moves into `LLVMOrcCreateNewThreadSafeModule` so `ir`'s Drop will not double-free.
        unsafe {
            LLVMDisposeBuilder(ir.builder);
            ir.builder = ptr::null_mut();
            let ctx = ir.ctx;
            let module = ir.module;
            ir.ctx = ptr::null_mut();
            ir.module = ptr::null_mut();

            let ts_ctx = LLVMOrcCreateNewThreadSafeContextFromLLVMContext(ctx);
            let tsm = LLVMOrcCreateNewThreadSafeModule(module, ts_ctx);
            LLVMOrcDisposeThreadSafeContext(ts_ctx);

            let rt = LLVMOrcJITDylibCreateResourceTracker(sess.main_jd);
            if rt.is_null() {
                return Err("LLVMOrcJITDylibCreateResourceTracker returned null".to_string());
            }
            if let Some(e) = take_llvm_error(LLVMOrcLLJITAddLLVMIRModuleWithRT(sess.lljit, rt, tsm))
            {
                LLVMOrcReleaseResourceTracker(rt);
                return Err(format!("LLVMOrcLLJITAddLLVMIRModuleWithRT failed: {e}"));
            }
            let csym = CString::new(sym_name.as_str()).unwrap();
            let mut addr: LLVMOrcExecutorAddress = 0;
            if let Some(e) =
                take_llvm_error(LLVMOrcLLJITLookup(sess.lljit, &mut addr, csym.as_ptr()))
            {
                let _ = take_llvm_error(LLVMOrcResourceTrackerRemove(rt));
                LLVMOrcReleaseResourceTracker(rt);
                return Err(format!("LLVMOrcLLJITLookup failed: {e}"));
            }
            if addr == 0 {
                let _ = take_llvm_error(LLVMOrcResourceTrackerRemove(rt));
                LLVMOrcReleaseResourceTracker(rt);
                return Err("LLVMOrcLLJITLookup returned zero address".to_string());
            }
            sess.used_bytes = sess.used_bytes.saturating_add(est_bytes);
            crate::vm::jit::record_jit_cache_stats(sess.used_bytes, sess.evictions);
            let clock = LRU_CLOCK.fetch_add(1, Ordering::Relaxed);
            let fn_arc = Arc::new(OrcJitFn {
                id,
                slot: RwLock::new(Some(OrcCodeSlot {
                    addr,
                    rt,
                    est_bytes,
                })),
                last_used: AtomicU64::new(clock),
            });
            sess.lru.push(Arc::downgrade(&fn_arc));
            Ok(fn_arc)
        }
    }
}

#[cfg(test)]
mod tests {
    use inkwell::attributes::Attribute;

    #[test]
    fn llvm23_attribute_kind_ids_are_nonzero() {
        for name in ["nounwind", "willreturn", "alwaysinline", "memory"] {
            let id = Attribute::get_named_enum_kind_id(name);
            assert_ne!(
                id, 0,
                "LLVM enum attribute kind id for '{name}' must be non-zero"
            );
        }
    }

    #[test]
    fn orc_lljit_compiles_executes_and_tears_down_cleanly() {
        if !super::orc::is_available() {
            return;
        }
        let jit = super::orc::compile_module("smoke", 4096, 64, |b, sym| {
            let ptr_ty = b.ty_ptr();
            let i64_ty = b.ty_i64();
            let fty = b.fn_type(
                b.ty_void(),
                &[
                    ptr_ty, ptr_ty, ptr_ty, ptr_ty, ptr_ty, i64_ty, i64_ty, i64_ty, ptr_ty,
                ],
            );
            let f = b.add_function(sym, fty);
            let entry = b.append_block(f, "entry");
            b.position_at_end(entry);
            let in_vals = b.get_param(f, 1);
            let out_res = b.get_param(f, 8);
            let x = b.load_i64(b.gep_i64(in_vals, 0));
            let (sum, _ovf) = b.checked_sadd(x, b.const_i64(41));
            b.store(
                b.const_i64(super::orc::JIT_STATUS_RETURN as i64),
                b.gep_i64(out_res, 0),
            );
            b.store(b.const_i64(super::orc::JIT_TAG_INT), b.gep_i64(out_res, 1));
            b.store(sum, b.gep_i64(out_res, 2));
            b.store(b.const_i64(0), b.gep_i64(out_res, 3));
            b.ret_void();
            Ok(())
        })
        .expect("ORC LLJIT smoke compile should succeed");

        let mut out_tags = [0i64; 4];
        let mut out_vals = [0i64; 4];
        let mut poll = 0u64;
        let res = jit.call(
            &[super::orc::JIT_TAG_INT],
            &[1],
            &mut out_tags,
            &mut out_vals,
            &mut poll,
            1000,
            0,
            1000,
        );
        assert_eq!(res.status, super::orc::JIT_STATUS_RETURN);
        assert_eq!(res.ret_tag, super::orc::JIT_TAG_INT);
        assert_eq!(res.ret_bits, 42);
    }

    #[test]
    fn orc_lljit_lru_eviction_reclaims_tracker_and_deopts_cleanly() {
        if !super::orc::is_available() {
            return;
        }
        let build_add = |add_k: i64| {
            move |b: &mut super::orc::OrcIrBuilder, sym: &str| {
                let ptr_ty = b.ty_ptr();
                let i64_ty = b.ty_i64();
                let fty = b.fn_type(
                    b.ty_void(),
                    &[
                        ptr_ty, ptr_ty, ptr_ty, ptr_ty, ptr_ty, i64_ty, i64_ty, i64_ty, ptr_ty,
                    ],
                );
                let f = b.add_function(sym, fty);
                let entry = b.append_block(f, "entry");
                b.position_at_end(entry);
                let in_vals = b.get_param(f, 1);
                let out_res = b.get_param(f, 8);
                let x = b.load_i64(b.gep_i64(in_vals, 0));
                let sum = b.add(x, b.const_i64(add_k));
                b.store(
                    b.const_i64(super::orc::JIT_STATUS_RETURN as i64),
                    b.gep_i64(out_res, 0),
                );
                b.store(b.const_i64(super::orc::JIT_TAG_INT), b.gep_i64(out_res, 1));
                b.store(sum, b.gep_i64(out_res, 2));
                b.store(b.const_i64(0), b.gep_i64(out_res, 3));
                b.ret_void();
                Ok(())
            }
        };

        let f1 = super::orc::compile_module_with_cap_bytes("lru1", 8192, 12288, build_add(10))
            .expect("first LRU module compiles");
        let (_, ev0) = super::orc::cache_stats();
        let f2 = super::orc::compile_module_with_cap_bytes("lru2", 8192, 12288, build_add(20))
            .expect("second LRU module evicts oldest and compiles");
        let (used_after, ev1) = super::orc::cache_stats();
        assert!(
            ev1 > ev0,
            "expected LRU eviction (before={ev0}, after={ev1})"
        );
        assert!(
            used_after >= 8192,
            "expected live byte tracking after eviction, got {used_after}"
        );

        let mut out_tags = [0i64; 4];
        let mut out_vals = [0i64; 4];
        let mut poll = 0u64;
        let r1 = f1.call(
            &[super::orc::JIT_TAG_INT],
            &[1],
            &mut out_tags,
            &mut out_vals,
            &mut poll,
            1000,
            0,
            1000,
        );
        assert_eq!(r1.status, super::orc::JIT_STATUS_DEOPT);
        assert_eq!(r1.deopt_id, u64::MAX);

        let r2 = f2.call(
            &[super::orc::JIT_TAG_INT],
            &[1],
            &mut out_tags,
            &mut out_vals,
            &mut poll,
            1000,
            0,
            1000,
        );
        assert_eq!(r2.status, super::orc::JIT_STATUS_RETURN);
        assert_eq!(r2.ret_bits, 21);
    }
}
