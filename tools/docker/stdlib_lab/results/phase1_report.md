# Spid3r Stdlib Real-Server Docker Baseline Audit (Phase 0 — GR-1)

- **Generated (UTC):** `2026-12-07T17:16:29+00:00`
- **Docker Engine:** `29.8.2 (linux/x86_64)`
- **Engines Tested:** `tree, vm, aot`
- **Summary:** **18 / 18** passed, **0** failed

## Per-Suite Results

| Suite | Engine | Status | Exit | Wall (ms) | Peak RSS (KB) | Summary / Failure |
|---|---|---|---:|---:|---:|---|
| `01_db_postgres_baseline.matrix` | `tree` | **PASS** | 0 | 291.5 | 69172 | `OK 01_db_postgres_phase1` |
| `01_db_postgres_baseline.matrix` | `vm` | **PASS** | 0 | 190.8 | 69028 | `OK 01_db_postgres_phase1` |
| `01_db_postgres_baseline.matrix` | `aot` | **PASS** | 0 | 308.2 | 13048 | `OK 01_db_postgres_phase1` |
| `02_db_mysql_baseline.matrix` | `tree` | **PASS** | 0 | 181.8 | 68268 | `OK 02_db_mysql_phase1` |
| `02_db_mysql_baseline.matrix` | `vm` | **PASS** | 0 | 168.9 | 69632 | `OK 02_db_mysql_phase1` |
| `02_db_mysql_baseline.matrix` | `aot` | **PASS** | 0 | 236.2 | 13012 | `OK 02_db_mysql_phase1` |
| `03_db_sqlite_baseline.matrix` | `tree` | **PASS** | 0 | 252.3 | 86268 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `03_db_sqlite_baseline.matrix` | `vm` | **PASS** | 0 | 238.0 | 90652 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `03_db_sqlite_baseline.matrix` | `aot` | **PASS** | 0 | 289.8 | 32948 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `05_http_caddy_baseline.matrix` | `tree` | **PASS** | 0 | 407.3 | 68520 | `OK 05_http_caddy_baseline` |
| `05_http_caddy_baseline.matrix` | `vm` | **PASS** | 0 | 406.6 | 69048 | `OK 05_http_caddy_baseline` |
| `05_http_caddy_baseline.matrix` | `aot` | **PASS** | 0 | 488.0 | 12892 | `OK 05_http_caddy_baseline` |
| `06_smtp_mailpit_baseline.matrix` | `tree` | **PASS** | 0 | 197.5 | 70060 | `OK 06_smtp_mailpit_baseline` |
| `06_smtp_mailpit_baseline.matrix` | `vm` | **PASS** | 0 | 197.4 | 69452 | `OK 06_smtp_mailpit_baseline` |
| `06_smtp_mailpit_baseline.matrix` | `aot` | **PASS** | 0 | 319.8 | 14160 | `OK 06_smtp_mailpit_baseline` |
| `07_ftp_vsftpd_baseline.matrix` | `tree` | **PASS** | 0 | 261.1 | 70692 | `OK 07_ftp_vsftpd_baseline (plaintext + FTPS)` |
| `07_ftp_vsftpd_baseline.matrix` | `vm` | **PASS** | 0 | 245.8 | 70308 | `OK 07_ftp_vsftpd_baseline (plaintext + FTPS)` |
| `07_ftp_vsftpd_baseline.matrix` | `aot` | **PASS** | 0 | 354.0 | 14820 | `OK 07_ftp_vsftpd_baseline (plaintext + FTPS)` |
