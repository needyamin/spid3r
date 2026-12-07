# Spid3r Stdlib Real-Server Docker Baseline Audit (Phase 0 — GR-1)

- **Generated (UTC):** `2026-12-07T17:05:31+00:00`
- **Docker Engine:** `29.8.2 (linux/x86_64)`
- **Engines Tested:** `tree, vm, aot`
- **Summary:** **18 / 18** passed, **0** failed

## Per-Suite Results

| Suite | Engine | Status | Exit | Wall (ms) | Peak RSS (KB) | Summary / Failure |
|---|---|---|---:|---:|---:|---|
| `01_db_postgres_baseline.matrix` | `tree` | **PASS** | 0 | 157.4 | 62316 | `OK 01_db_postgres_baseline` |
| `01_db_postgres_baseline.matrix` | `vm` | **PASS** | 0 | 162.7 | 63648 | `OK 01_db_postgres_baseline` |
| `01_db_postgres_baseline.matrix` | `aot` | **PASS** | 0 | 225.9 | 6448 | `OK 01_db_postgres_baseline` |
| `02_db_mysql_baseline.matrix` | `tree` | **PASS** | 0 | 187.2 | 68508 | `OK 02_db_mysql_baseline` |
| `02_db_mysql_baseline.matrix` | `vm` | **PASS** | 0 | 173.2 | 69412 | `OK 02_db_mysql_baseline` |
| `02_db_mysql_baseline.matrix` | `aot` | **PASS** | 0 | 227.1 | 12868 | `OK 02_db_mysql_baseline` |
| `03_db_sqlite_baseline.matrix` | `tree` | **PASS** | 0 | 168.3 | 63904 | `OK 03_db_sqlite_baseline` |
| `03_db_sqlite_baseline.matrix` | `vm` | **PASS** | 0 | 174.4 | 64496 | `OK 03_db_sqlite_baseline` |
| `03_db_sqlite_baseline.matrix` | `aot` | **PASS** | 0 | 217.9 | 7676 | `OK 03_db_sqlite_baseline` |
| `05_http_caddy_baseline.matrix` | `tree` | **PASS** | 0 | 405.9 | 69132 | `OK 05_http_caddy_baseline` |
| `05_http_caddy_baseline.matrix` | `vm` | **PASS** | 0 | 412.5 | 69552 | `OK 05_http_caddy_baseline` |
| `05_http_caddy_baseline.matrix` | `aot` | **PASS** | 0 | 473.5 | 13240 | `OK 05_http_caddy_baseline` |
| `06_smtp_mailpit_baseline.matrix` | `tree` | **PASS** | 0 | 212.4 | 70216 | `OK 06_smtp_mailpit_baseline` |
| `06_smtp_mailpit_baseline.matrix` | `vm` | **PASS** | 0 | 210.2 | 69476 | `OK 06_smtp_mailpit_baseline` |
| `06_smtp_mailpit_baseline.matrix` | `aot` | **PASS** | 0 | 330.2 | 14008 | `OK 06_smtp_mailpit_baseline` |
| `07_ftp_vsftpd_baseline.matrix` | `tree` | **PASS** | 0 | 252.0 | 72076 | `OK 07_ftp_vsftpd_baseline (plaintext + FTPS)` |
| `07_ftp_vsftpd_baseline.matrix` | `vm` | **PASS** | 0 | 256.3 | 71768 | `OK 07_ftp_vsftpd_baseline (plaintext + FTPS)` |
| `07_ftp_vsftpd_baseline.matrix` | `aot` | **PASS** | 0 | 373.0 | 14900 | `OK 07_ftp_vsftpd_baseline (plaintext + FTPS)` |
