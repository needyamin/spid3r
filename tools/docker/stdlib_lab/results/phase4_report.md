# Spid3r Stdlib Real-Server Docker Baseline Audit (Phase 0 — GR-1)

- **Generated (UTC):** `2026-12-07T18:46:03+00:00`
- **Docker Engine:** `29.8.2 (linux/x86_64)`
- **Engines Tested:** `tree, vm, aot`
- **Summary:** **33 / 33** passed, **0** failed

## Per-Suite Results

| Suite | Engine | Status | Exit | Wall (ms) | Peak RSS (KB) | Summary / Failure |
|---|---|---|---:|---:|---:|---|
| `01_db_postgres_baseline.matrix` | `tree` | **PASS** | 0 | 181.1 | 69080 | `OK 01_db_postgres_phase1` |
| `01_db_postgres_baseline.matrix` | `vm` | **PASS** | 0 | 178.8 | 69076 | `OK 01_db_postgres_phase1` |
| `01_db_postgres_baseline.matrix` | `aot` | **PASS** | 0 | 241.9 | 13004 | `OK 01_db_postgres_phase1` |
| `02_db_mysql_baseline.matrix` | `tree` | **PASS** | 0 | 179.5 | 68036 | `OK 02_db_mysql_phase1` |
| `02_db_mysql_baseline.matrix` | `vm` | **PASS** | 0 | 180.1 | 69408 | `OK 02_db_mysql_phase1` |
| `02_db_mysql_baseline.matrix` | `aot` | **PASS** | 0 | 235.9 | 12840 | `OK 02_db_mysql_phase1` |
| `03_db_sqlite_baseline.matrix` | `tree` | **PASS** | 0 | 262.9 | 86628 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `03_db_sqlite_baseline.matrix` | `vm` | **PASS** | 0 | 240.3 | 90556 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `03_db_sqlite_baseline.matrix` | `aot` | **PASS** | 0 | 298.0 | 32704 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `04_web_nginx_fcgi.matrix` | `tree` | **PASS** | 0 | 524.7 | 75596 | `OK 04_web_nginx_fcgi` |
| `04_web_nginx_fcgi.matrix` | `vm` | **PASS** | 0 | 570.7 | 75348 | `OK 04_web_nginx_fcgi` |
| `04_web_nginx_fcgi.matrix` | `aot` | **PASS** | 0 | 806.4 | 17192 | `OK 04_web_nginx_fcgi` |
| `05_http_caddy_baseline.matrix` | `tree` | **PASS** | 0 | 427.1 | 69408 | `OK 05_http_tls_ws_uds_udp` |
| `05_http_caddy_baseline.matrix` | `vm` | **PASS** | 0 | 419.6 | 70600 | `OK 05_http_tls_ws_uds_udp` |
| `05_http_caddy_baseline.matrix` | `aot` | **PASS** | 0 | 494.8 | 13636 | `OK 05_http_tls_ws_uds_udp` |
| `06_smtp_mailpit_baseline.matrix` | `tree` | **PASS** | 0 | 202.0 | 70588 | `OK 06_smtp_mailpit_phase2 (plaintext + STARTTLS + UTF-8 + MIME attachment)` |
| `06_smtp_mailpit_baseline.matrix` | `vm` | **PASS** | 0 | 194.4 | 69592 | `OK 06_smtp_mailpit_phase2 (plaintext + STARTTLS + UTF-8 + MIME attachment)` |
| `06_smtp_mailpit_baseline.matrix` | `aot` | **PASS** | 0 | 326.8 | 13812 | `OK 06_smtp_mailpit_phase2 (plaintext + STARTTLS + UTF-8 + MIME attachment)` |
| `07_ftp_vsftpd_baseline.matrix` | `tree` | **PASS** | 0 | 293.8 | 72112 | `OK 07_ftp_vsftpd_phase2 (PASV + FTPS + dir ops + 128 KiB binary SHA-256)` |
| `07_ftp_vsftpd_baseline.matrix` | `vm` | **PASS** | 0 | 271.0 | 72100 | `OK 07_ftp_vsftpd_phase2 (PASV + FTPS + dir ops + 128 KiB binary SHA-256)` |
| `07_ftp_vsftpd_baseline.matrix` | `aot` | **PASS** | 0 | 400.2 | 17580 | `OK 07_ftp_vsftpd_phase2 (PASV + FTPS + dir ops + 128 KiB binary SHA-256)` |
| `08_fs_compress_codecs_regex.matrix` | `tree` | **PASS** | 0 | 439.8 | 67220 | `OK 08_fs_compress_codecs_regex` |
| `08_fs_compress_codecs_regex.matrix` | `vm` | **PASS** | 0 | 414.7 | 67032 | `OK 08_fs_compress_codecs_regex` |
| `08_fs_compress_codecs_regex.matrix` | `aot` | **PASS** | 0 | 604.0 | 62756 | `OK 08_fs_compress_codecs_regex` |
| `09_crypto_tz_unicode_math.matrix` | `tree` | **PASS** | 0 | 768.7 | 68032 | `OK 09_crypto_tz_unicode_math` |
| `09_crypto_tz_unicode_math.matrix` | `vm` | **PASS** | 0 | 702.8 | 68008 | `OK 09_crypto_tz_unicode_math` |
| `09_crypto_tz_unicode_math.matrix` | `aot` | **PASS** | 0 | 1106.1 | 11324 | `OK 09_crypto_tz_unicode_math` |
| `10_process_signals_eventloop.matrix` | `tree` | **PASS** | 0 | 562.3 | 62932 | `OK 10_process_signals_eventloop` |
| `10_process_signals_eventloop.matrix` | `vm` | **PASS** | 0 | 572.0 | 63272 | `OK 10_process_signals_eventloop` |
| `10_process_signals_eventloop.matrix` | `aot` | **PASS** | 0 | 649.9 | 62912 | `OK 10_process_signals_eventloop` |
| `11_spl_additions.matrix` | `tree` | **PASS** | 0 | 469.6 | 72852 | `OK 11_spl_additions` |
| `11_spl_additions.matrix` | `vm` | **PASS** | 0 | 386.2 | 73156 | `OK 11_spl_additions` |
| `11_spl_additions.matrix` | `aot` | **PASS** | 0 | 604.6 | 16232 | `OK 11_spl_additions` |
