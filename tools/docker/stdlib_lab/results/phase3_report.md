# Spid3r Stdlib Real-Server Docker Baseline Audit (Phase 0 — GR-1)

- **Generated (UTC):** `2026-12-07T17:53:35+00:00`
- **Docker Engine:** `29.8.2 (linux/x86_64)`
- **Engines Tested:** `tree, vm, aot`
- **Summary:** **30 / 30** passed, **0** failed

## Per-Suite Results

| Suite | Engine | Status | Exit | Wall (ms) | Peak RSS (KB) | Summary / Failure |
|---|---|---|---:|---:|---:|---|
| `01_db_postgres_baseline.matrix` | `tree` | **PASS** | 0 | 175.8 | 68512 | `OK 01_db_postgres_phase1` |
| `01_db_postgres_baseline.matrix` | `vm` | **PASS** | 0 | 178.1 | 69500 | `OK 01_db_postgres_phase1` |
| `01_db_postgres_baseline.matrix` | `aot` | **PASS** | 0 | 228.3 | 12956 | `OK 01_db_postgres_phase1` |
| `02_db_mysql_baseline.matrix` | `tree` | **PASS** | 0 | 178.4 | 68204 | `OK 02_db_mysql_phase1` |
| `02_db_mysql_baseline.matrix` | `vm` | **PASS** | 0 | 171.3 | 69844 | `OK 02_db_mysql_phase1` |
| `02_db_mysql_baseline.matrix` | `aot` | **PASS** | 0 | 228.5 | 12636 | `OK 02_db_mysql_phase1` |
| `03_db_sqlite_baseline.matrix` | `tree` | **PASS** | 0 | 255.5 | 88780 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `03_db_sqlite_baseline.matrix` | `vm` | **PASS** | 0 | 238.0 | 90848 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `03_db_sqlite_baseline.matrix` | `aot` | **PASS** | 0 | 280.1 | 32700 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `04_web_nginx_fcgi.matrix` | `tree` | **PASS** | 0 | 471.4 | 75652 | `OK 04_web_nginx_fcgi` |
| `04_web_nginx_fcgi.matrix` | `vm` | **PASS** | 0 | 521.0 | 74272 | `OK 04_web_nginx_fcgi` |
| `04_web_nginx_fcgi.matrix` | `aot` | **PASS** | 0 | 657.5 | 17096 | `OK 04_web_nginx_fcgi` |
| `05_http_caddy_baseline.matrix` | `tree` | **PASS** | 0 | 426.6 | 69616 | `OK 05_http_tls_ws_uds_udp` |
| `05_http_caddy_baseline.matrix` | `vm` | **PASS** | 0 | 453.3 | 69724 | `OK 05_http_tls_ws_uds_udp` |
| `05_http_caddy_baseline.matrix` | `aot` | **PASS** | 0 | 495.7 | 13664 | `OK 05_http_tls_ws_uds_udp` |
| `06_smtp_mailpit_baseline.matrix` | `tree` | **PASS** | 0 | 188.1 | 70264 | `OK 06_smtp_mailpit_phase2 (plaintext + STARTTLS + UTF-8 + MIME attachment)` |
| `06_smtp_mailpit_baseline.matrix` | `vm` | **PASS** | 0 | 190.0 | 70424 | `OK 06_smtp_mailpit_phase2 (plaintext + STARTTLS + UTF-8 + MIME attachment)` |
| `06_smtp_mailpit_baseline.matrix` | `aot` | **PASS** | 0 | 274.4 | 13740 | `OK 06_smtp_mailpit_phase2 (plaintext + STARTTLS + UTF-8 + MIME attachment)` |
| `07_ftp_vsftpd_baseline.matrix` | `tree` | **PASS** | 0 | 293.2 | 72472 | `OK 07_ftp_vsftpd_phase2 (PASV + FTPS + dir ops + 128 KiB binary SHA-256)` |
| `07_ftp_vsftpd_baseline.matrix` | `vm` | **PASS** | 0 | 273.9 | 71668 | `OK 07_ftp_vsftpd_phase2 (PASV + FTPS + dir ops + 128 KiB binary SHA-256)` |
| `07_ftp_vsftpd_baseline.matrix` | `aot` | **PASS** | 0 | 337.0 | 17612 | `OK 07_ftp_vsftpd_phase2 (PASV + FTPS + dir ops + 128 KiB binary SHA-256)` |
| `08_fs_compress_codecs_regex.matrix` | `tree` | **PASS** | 0 | 409.9 | 68004 | `OK 08_fs_compress_codecs_regex` |
| `08_fs_compress_codecs_regex.matrix` | `vm` | **PASS** | 0 | 408.7 | 67140 | `OK 08_fs_compress_codecs_regex` |
| `08_fs_compress_codecs_regex.matrix` | `aot` | **PASS** | 0 | 620.0 | 62488 | `OK 08_fs_compress_codecs_regex` |
| `09_crypto_tz_unicode_math.matrix` | `tree` | **PASS** | 0 | 633.5 | 69064 | `OK 09_crypto_tz_unicode_math` |
| `09_crypto_tz_unicode_math.matrix` | `vm` | **PASS** | 0 | 752.0 | 67828 | `OK 09_crypto_tz_unicode_math` |
| `09_crypto_tz_unicode_math.matrix` | `aot` | **PASS** | 0 | 1054.7 | 11360 | `OK 09_crypto_tz_unicode_math` |
| `10_process_signals_eventloop.matrix` | `tree` | **PASS** | 0 | 560.3 | 63408 | `OK 10_process_signals_eventloop` |
| `10_process_signals_eventloop.matrix` | `vm` | **PASS** | 0 | 564.9 | 63848 | `OK 10_process_signals_eventloop` |
| `10_process_signals_eventloop.matrix` | `aot` | **PASS** | 0 | 643.1 | 63168 | `OK 10_process_signals_eventloop` |
