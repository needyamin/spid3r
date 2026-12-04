fn main() -> std::process::ExitCode {
    // Standalone CLI starts strictly single-threaded; every thread-spawning
    // path (`sched`, `stdlib`, `control`, `eventloop`) calls
    // `mark_multithreaded()` before spawning, letting single-threaded `run`
    // and `exec` scripts reuse the zero-lock `FastMutex` fast path.
    spid3r_lang::value::enter_single_thread_process();
    // `env::args()` panics on an argument that is not valid UTF-8 (on Unix a
    // filename may be arbitrary bytes). `args_os` lets us replace the invalid
    // ones lossily and still run, instead of aborting before any code runs.
    let args: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let code = spid3r_lang::cli::run(args);
    let _ = std::io::Write::flush(&mut std::io::stdout());
    let _ = std::io::Write::flush(&mut std::io::stderr());
    // Return ExitCode instead of calling std::process::exit: on Windows with
    // +crt-static, process::exit invokes ExitProcess directly without running
    // CRT atexit hooks, which leaves LLVM PGO .profraw dumps at 0 bytes.
    if code == 0 {
        std::process::ExitCode::SUCCESS
    } else if (1..=255).contains(&code) {
        std::process::ExitCode::from(code as u8)
    } else {
        std::process::ExitCode::from(1)
    }
}
