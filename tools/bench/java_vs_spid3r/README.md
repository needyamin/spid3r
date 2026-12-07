# Spid3r vs Java Containerized HTTP & Compute Benchmark Suite

Automated, reproducible Docker benchmark suite comparing **Spid3r (AOT & VM-JIT)** against **Java 21 LTS (Netty, Vert.x, Undertow, ActiveJ, Spring Boot)** under identical container cgroups (`--cpus`, `--memory`), identical HTTP/1.1 wire contracts, and zero synthetic JSON cheating.

## Standardized 7-Endpoint Contract

1. `GET /plaintext` — `200 OK`, `text/plain; charset=utf-8`, body `"Hello, World!"` (tested with KA `c=64`, KA `c=128`, Pipelined depth `16`, and NO-KA `c=32`/`c=64`)
2. `GET /json` — dynamic per-request object/map JSON serialization (`{"message":"Hello, World!","server":"<name>","ok":true,"status":200}`)
3. `GET /users/:id?fields=id,name,role` — path parameter + query string parsing + dynamic JSON
4. `POST /echo-json` — JSON request body parsing + validation + JSON response
5. `GET /compute?n=28` — recursive `fib(28)` CPU compute + JSON response (`317811`)
6. `GET /health` — probed 20× while `300` simultaneous idle TCP sockets are held open (plus wake-up test)
7. Deployment audit — Spid3r AOT runs in bare `debian:trixie-slim` with `0` LLVM/Rust/Clang runtime dependencies

## Running the Full Suite

```bash
python tools/bench/java_vs_spid3r/run_suite.py --cpus 8 --memory 1g --duration 5 --round round0_baseline
```

To force a fresh Linux Cargo build after changing `src/`:

```bash
python tools/bench/java_vs_spid3r/run_suite.py --rebuild-rust --cpus 8 --memory 1g --duration 5 --round round1_reactor
```

Results are written to `tools/bench/java_vs_spid3r/results/<round>.{json,csv,md}`.
