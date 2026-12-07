# Spid3r v1.6.0 Stdlib Production Suitability Scorecard

- **Generated (UTC):** `2026-12-07T19:22:20+00:00`
- **Docker Engine:** `29.8.2 (linux/x86_64)`
- **Overall Score:** **100.0 / 100** (Target: ≥ 95 / 100) — **PRODUCTION_READY**
- **Critical Failures:** **0**
- **Real-Server Lab Suites (`tree`, `vm`, `aot`):** **39 / 39 PASS**
- **Strict Cgroup & Live-Restart Stress:** **4 / 4 PASS** (0 OOMKills)

## 8-Dimension Suitability Rubric

| # | Dimension | Weight | Score | Checks | Status | Verified Evidence |
|---:|---|---:|---:|---:|---|---|
| 1 | **Real DB Wire Fidelity** | 20 | **20.0** | 13/13 | **PASS** | Postgres 16 (SCRAM+TLS+Extended Query+NUMERIC/BYTEA), MySQL 8.4 (caching_sha2_password TLS+Binary Prepared Stmts), MariaDB 11, SQLite WAL, DbPool + live restart recovery |
| 2 | **Web / Proxy / FastCGI** | 15 | **15.0** | 6/6 | **PASS** | Nginx 1.27 fastcgi_pass (GET + 128 KiB multi-chunk POST) + proxy_pass WebApp/middleware/session/multipart/static + Caddy 2 TLS 1.3 + WebSocket + UDS + UDP |
| 3 | **Mail & FTP Real Wire** | 10 | **10.0** | 6/6 | **PASS** | Mailpit plaintext + STARTTLS + UTF-8 + MIME attachment verified via REST API; vsftpd PASV + RFC 4217 FTPS (AUTH TLS/PROT P) + binary SHA-256 exact |
| 4 | **Filesystem, OS & Security** | 15 | **15.0** | 9/9 | **PASS** | Multi-proc flock(), write_file_atomic, basedir symlink jail, Linux SIGTERM/SIGINT, 500 spawns (0 zombies), SQLi/XXE/10K-depth/100:1 zip/ReDoS/traversal rejection |
| 5 | **Codecs, Crypto & TZ Interop** | 10 | **10.0** | 6/6 | **PASS** | Byte-exact interop vs Linux gzip, Python zlib/zipfile, live PHP 8.3 (bcrypt/hmac/pbkdf2/tz), OpenSSL 3.5 (argon2id/hmac), Linux /usr/share/zoneinfo DST |
| 6 | **Heavy Soak & Chaos Stability** | 15 | **15.0** | 10/10 | **PASS** | 240-req HTTP+Postgres+Session soak (0 errs, bounded FD/GC), 32-worker DbPool, 64 WS, 100K weak_map GC churn, Toxiproxy chaos, 64 MiB/128 MiB no-swap cgroups (0 OOMKills) |
| 7 | **Cross-Engine Parity** | 10 | **10.0** | 39/39 | **PASS** | 100% identical pass parity across tree, vm, and native AOT (39/39 checks across 13 suites) + wasm32-unknown-unknown build verified |
| 8 | **Developer Ergonomics (SPL)** | 5 | **5.0** | 3/3 | **PASS** | stdlib/errors, stdlib/fs, stdlib/db (DSN+DbPool), stdlib/iter (+4 SPL interfaces), weak_map, fixed_array, regex_split/regex_captures, immutable DateTime/Duration |

## Transparent Tradeoffs & Remaining Protocol Gaps

| Area | Current Scope / Gap | Production Mitigation |
|---|---|---|
| **HTTP/2 & HTTP/3 (QUIC)** | Out of core stdlib scope (HTTP/1.1 + FastCGI + Reverse Proxy) | Deploy behind Nginx 1.27 or Caddy 2 (verified in suites 04 & 05) which terminate HTTP/2/HTTP/3 TLS and speak HTTP/1.1 or FastCGI to Spid3r. |
| **gRPC / Async DB Pipelining** | Not built into core stdlib (sync-over-pool + raw protobuf wire provided) | Use `stdlib/db.matrix` `DbPool` over lightweight spawned tasks + `pb_encode`/`pb_decode` for schema-less wire framing. |
| **Client mTLS & Custom CA Pinning per Socket** | Uses OS trust store (`native-tls`, `SSL_CERT_FILE` / `ca_cert` in `http_fetch`) | Works with standard Linux/Windows/macOS CA bundles and container trust anchors; per-socket client certificates remain future work. |
| **MySQL `caching_sha2_password` without TLS** | Requires TLS (`ssl=require`/`prefer`) or cached fast-path (no RSA key exchange) | Intentional per `AGENTS.md §0.2 #5` (zero hand-rolled RSA / zero new Cargo deps); fails loudly with actionable guidance on `--no-default-features`. |
