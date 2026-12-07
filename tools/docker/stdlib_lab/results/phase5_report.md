# Spid3r Stdlib Real-Server Docker Baseline Audit (Phase 0 — GR-1)

- **Generated (UTC):** `2026-12-07T19:18:57+00:00`
- **Docker Engine:** `29.8.2 (linux/x86_64)`
- **Engines Tested:** `tree, vm, aot`
- **Summary:** **39 / 39** passed, **0** failed

## Per-Suite Results

| Suite | Engine | Status | Exit | Wall (ms) | Peak RSS (KB) | Summary / Failure |
|---|---|---|---:|---:|---:|---|
| `01_db_postgres_baseline.matrix` | `tree` | **PASS** | 0 | 186.2 | 68688 | `OK 01_db_postgres_phase1` |
| `01_db_postgres_baseline.matrix` | `vm` | **PASS** | 0 | 179.9 | 69276 | `OK 01_db_postgres_phase1` |
| `01_db_postgres_baseline.matrix` | `aot` | **PASS** | 0 | 236.7 | 13120 | `OK 01_db_postgres_phase1` |
| `02_db_mysql_baseline.matrix` | `tree` | **PASS** | 0 | 170.1 | 68744 | `OK 02_db_mysql_phase1` |
| `02_db_mysql_baseline.matrix` | `vm` | **PASS** | 0 | 170.6 | 69428 | `OK 02_db_mysql_phase1` |
| `02_db_mysql_baseline.matrix` | `aot` | **PASS** | 0 | 225.9 | 13024 | `OK 02_db_mysql_phase1` |
| `03_db_sqlite_baseline.matrix` | `tree` | **PASS** | 0 | 282.7 | 87428 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `03_db_sqlite_baseline.matrix` | `vm` | **PASS** | 0 | 237.2 | 90776 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `03_db_sqlite_baseline.matrix` | `aot` | **PASS** | 0 | 294.0 | 32424 | `OK 03_db_sqlite_phase1 (WAL + 4MiB BLOB + 16 concurrent readers)` |
| `04_web_nginx_fcgi.matrix` | `tree` | **PASS** | 0 | 494.7 | 75572 | `OK 04_web_nginx_fcgi` |
| `04_web_nginx_fcgi.matrix` | `vm` | **PASS** | 0 | 504.4 | 74616 | `OK 04_web_nginx_fcgi` |
| `04_web_nginx_fcgi.matrix` | `aot` | **PASS** | 0 | 650.7 | 16952 | `OK 04_web_nginx_fcgi` |
| `05_http_caddy_baseline.matrix` | `tree` | **PASS** | 0 | 426.7 | 68992 | `OK 05_http_tls_ws_uds_udp` |
| `05_http_caddy_baseline.matrix` | `vm` | **PASS** | 0 | 422.2 | 70184 | `OK 05_http_tls_ws_uds_udp` |
| `05_http_caddy_baseline.matrix` | `aot` | **PASS** | 0 | 491.8 | 13776 | `OK 05_http_tls_ws_uds_udp` |
| `06_smtp_mailpit_baseline.matrix` | `tree` | **PASS** | 0 | 223.2 | 69856 | `OK 06_smtp_mailpit_phase2 (plaintext + STARTTLS + UTF-8 + MIME attachment)` |
| `06_smtp_mailpit_baseline.matrix` | `vm` | **PASS** | 0 | 205.6 | 69420 | `OK 06_smtp_mailpit_phase2 (plaintext + STARTTLS + UTF-8 + MIME attachment)` |
| `06_smtp_mailpit_baseline.matrix` | `aot` | **PASS** | 0 | 281.5 | 14248 | `OK 06_smtp_mailpit_phase2 (plaintext + STARTTLS + UTF-8 + MIME attachment)` |
| `07_ftp_vsftpd_baseline.matrix` | `tree` | **PASS** | 0 | 291.8 | 72744 | `OK 07_ftp_vsftpd_phase2 (PASV + FTPS + dir ops + 128 KiB binary SHA-256)` |
| `07_ftp_vsftpd_baseline.matrix` | `vm` | **PASS** | 0 | 275.8 | 71376 | `OK 07_ftp_vsftpd_phase2 (PASV + FTPS + dir ops + 128 KiB binary SHA-256)` |
| `07_ftp_vsftpd_baseline.matrix` | `aot` | **PASS** | 0 | 348.3 | 17584 | `OK 07_ftp_vsftpd_phase2 (PASV + FTPS + dir ops + 128 KiB binary SHA-256)` |
| `08_fs_compress_codecs_regex.matrix` | `tree` | **PASS** | 0 | 413.1 | 67260 | `OK 08_fs_compress_codecs_regex` |
| `08_fs_compress_codecs_regex.matrix` | `vm` | **PASS** | 0 | 423.4 | 67088 | `OK 08_fs_compress_codecs_regex` |
| `08_fs_compress_codecs_regex.matrix` | `aot` | **PASS** | 0 | 513.1 | 63132 | `OK 08_fs_compress_codecs_regex` |
| `09_crypto_tz_unicode_math.matrix` | `tree` | **PASS** | 0 | 680.8 | 67572 | `OK 09_crypto_tz_unicode_math` |
| `09_crypto_tz_unicode_math.matrix` | `vm` | **PASS** | 0 | 760.2 | 67912 | `OK 09_crypto_tz_unicode_math` |
| `09_crypto_tz_unicode_math.matrix` | `aot` | **PASS** | 0 | 902.3 | 11316 | `OK 09_crypto_tz_unicode_math` |
| `10_process_signals_eventloop.matrix` | `tree` | **PASS** | 0 | 554.5 | 63300 | `OK 10_process_signals_eventloop` |
| `10_process_signals_eventloop.matrix` | `vm` | **PASS** | 0 | 557.7 | 63324 | `OK 10_process_signals_eventloop` |
| `10_process_signals_eventloop.matrix` | `aot` | **PASS** | 0 | 655.7 | 63496 | `OK 10_process_signals_eventloop` |
| `11_spl_additions.matrix` | `tree` | **PASS** | 0 | 394.7 | 73628 | `OK 11_spl_additions` |
| `11_spl_additions.matrix` | `vm` | **PASS** | 0 | 384.5 | 72516 | `OK 11_spl_additions` |
| `11_spl_additions.matrix` | `aot` | **PASS** | 0 | 536.4 | 15856 | `OK 11_spl_additions` |
| `12_soak_full_stack.matrix` | `tree` | **PASS** | 0 | 1123.5 | 80912 | `OK 12_soak_full_stack` |
| `12_soak_full_stack.matrix` | `vm` | **PASS** | 0 | 1248.9 | 84400 | `OK 12_soak_full_stack` |
| `12_soak_full_stack.matrix` | `aot` | **PASS** | 0 | 1371.3 | 14820 | `OK 12_soak_full_stack` |
| `13_chaos_toxiproxy_security.matrix` | `tree` | **PASS** | 0 | 5546.8 | 78752 | `OK 13_chaos_toxiproxy_security` |
| `13_chaos_toxiproxy_security.matrix` | `vm` | **PASS** | 0 | 7372.6 | 79828 | `OK 13_chaos_toxiproxy_security` |
| `13_chaos_toxiproxy_security.matrix` | `aot` | **PASS** | 0 | 3757.2 | 26728 | `OK 13_chaos_toxiproxy_security` |
