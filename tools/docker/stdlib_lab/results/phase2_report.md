# Spid3r Stdlib Real-Server Docker Baseline Audit (Phase 0 — GR-1)

- **Generated (UTC):** `2026-12-07T17:36:55+00:00`
- **Docker Engine:** `29.8.2 (linux/x86_64)`
- **Engines Tested:** `tree, vm, aot`
- **Summary:** **21 / 21** passed, **0** failed

## Per-Suite Results

| Suite | Engine | Status | Exit | Wall (ms) | Peak RSS (KB) | Summary / Failure |
|---|---|---|---:|---:|---:|---|
| `01_db_postgres_baseline.matrix` | `tree` | **PASS** | 0 | 180.9 | 68880 | `OK 01_db_postgres_phase1` |
| `01_db_postgres_baseline.matrix` | `vm` | **PASS** | 0 | 183.6 | 70196 | `OK 01_db_postgres_phase1` |
| `01_db_postgres_baseline.matrix` | `aot` | **PASS** | 0 | 237.9 | 12592 | `OK 01_db_postgres_phase1` |
| `02_db_mysql_baseline.matrix` | `tree` | **PASS** | 0 | 178.7 | 68640 | `OK 02_db_mysql_phase1` |
| `02_db_mysql_baseline.matrix` | `vm` | **PASS** | 0 | 173.4 | 69956 | `OK 02_db_mysql_phase1` |
| `02_db_mysql_baseline.matrix` | `aot` | **PASS** | 0 | 244.9 | 13032 | `OK 02_db_mysql_phase1` |
| `03_db_sqlite_baseline.matrix` | `tree` | **PASS** | 0 | 259.2 | 86152 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `03_db_sqlite_baseline.matrix` | `vm` | **PASS** | 0 | 240.0 | 91132 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `03_db_sqlite_baseline.matrix` | `aot` | **PASS** | 0 | 297.3 | 32960 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `04_web_nginx_fcgi.matrix` | `tree` | **PASS** | 0 | 532.0 | 76824 | `OK 04_web_nginx_fcgi` |
| `04_web_nginx_fcgi.matrix` | `vm` | **PASS** | 0 | 559.4 | 75584 | `OK 04_web_nginx_fcgi` |
| `04_web_nginx_fcgi.matrix` | `aot` | **PASS** | 0 | 828.8 | 17260 | `OK 04_web_nginx_fcgi` |
| `05_http_caddy_baseline.matrix` | `tree` | **PASS** | 0 | 418.2 | 69016 | `OK 05_http_tls_ws_uds_udp` |
| `05_http_caddy_baseline.matrix` | `vm` | **PASS** | 0 | 434.5 | 70000 | `OK 05_http_tls_ws_uds_udp` |
| `05_http_caddy_baseline.matrix` | `aot` | **PASS** | 0 | 493.0 | 13760 | `OK 05_http_tls_ws_uds_udp` |
| `06_smtp_mailpit_baseline.matrix` | `tree` | **PASS** | 0 | 198.7 | 70908 | `OK 06_smtp_mailpit_phase2 (plaintext + STARTTLS + UTF-8 + MIME attachment)` |
| `06_smtp_mailpit_baseline.matrix` | `vm` | **PASS** | 0 | 195.0 | 69404 | `OK 06_smtp_mailpit_phase2 (plaintext + STARTTLS + UTF-8 + MIME attachment)` |
| `06_smtp_mailpit_baseline.matrix` | `aot` | **PASS** | 0 | 326.5 | 13956 | `OK 06_smtp_mailpit_phase2 (plaintext + STARTTLS + UTF-8 + MIME attachment)` |
| `07_ftp_vsftpd_baseline.matrix` | `tree` | **PASS** | 0 | 295.1 | 73188 | `OK 07_ftp_vsftpd_phase2 (PASV + FTPS + dir ops + 128 KiB binary SHA-256)` |
| `07_ftp_vsftpd_baseline.matrix` | `vm` | **PASS** | 0 | 274.1 | 72524 | `OK 07_ftp_vsftpd_phase2 (PASV + FTPS + dir ops + 128 KiB binary SHA-256)` |
| `07_ftp_vsftpd_baseline.matrix` | `aot` | **PASS** | 0 | 399.3 | 17396 | `OK 07_ftp_vsftpd_phase2 (PASV + FTPS + dir ops + 128 KiB binary SHA-256)` |
