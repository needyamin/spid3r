# Spid3r vs Java Docker Benchmark Report — `round3e_lockfree_slab_and_rewind`

- **Timestamp (UTC):** `2026-12-06T22:05:48.144985+00:00`
- **Container Limits:** `--cpus=8` · `--memory=1g` · `duration=4s` · `warmup=1s`

## Footprint, Cold-Start & Image Size

| Stack | Image Size (MiB) | Post-Start Ready (ms) | Full Container Start (ms) | Idle RSS (MiB) | Peak Load RSS (MiB) | 300 Idle Probe p50 (ms) | Wake OK |
|---|---:|---:|---:|---:|---:|---:|:---:|
| **spid3r-aot** | 118.6 | 54.4 | 328.2 | 4.55 | 18.31 | 0.124 | True |

## Throughput (req/s) Across All 9 Workloads

| Stack | plaintext KA c64 | plaintext KA c128 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 | NO-KA c64 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 1,217,278 | 1,225,008 | 3,958,755 | 1,106,466 | 1,033,537 | 945,952 | 7,848 | 80,330 | 158,150 |

## Tail Latency p99 (ms)

| Stack | plaintext KA c64 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 |
|---|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 0.145 | 0.555 | 0.165 | 0.185 | 0.195 | 10.500 | 4.785 |

## Spid3r AOT Linux Syscall Profile (`strace -f -c`)

### `ka_c32` (`47,917.8 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 48.20    7.988641          56    142068           sendto
 37.88    6.279249          44    142068           recvfrom
 13.35    2.212945          44     50077         1 epoll_wait
  0.51    0.084788          49      1702           mprotect
  0.02    0.003842          96        40         8 accept4
  0.01    0.002421          60        40           epoll_ctl
  0.00    0.000638          14        44           close
  0.00    0.000397          33        12           brk
  0.00    0.000365         121         3         1 futex
  0.00    0.000364          52         7           clone
  0.00    0.000205           8        24           rt_sigprocmask
  0.00    0.000200           8        24           setsockopt
  0.00    0.000160           3        52           mmap
  0.00    0.000109          12         9           munmap
  0.00    0.000095          11         8           socket
  0.00    0.000079           9         8           epoll_create1
```
### `json_c32` (`48,562.7 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 48.18    6.685576          49    135521           sendto
 38.66    5.364389          39    135521           recvfrom
 12.46    1.728921          40     42515         1 epoll_wait
  0.65    0.090019          41      2169           mprotect
  0.01    0.001629          40        40         8 accept4
  0.01    0.001062          66        16         6 futex
  0.01    0.001045          26        40           epoll_ctl
  0.01    0.000837          19        44           close
  0.00    0.000455          65         7           clone
  0.00    0.000448          34        13           brk
  0.00    0.000266          11        24           rt_sigprocmask
  0.00    0.000263           5        52           mmap
  0.00    0.000234           9        24           setsockopt
  0.00    0.000137          17         8           epoll_create1
  0.00    0.000108          13         8           rseq
  0.00    0.000104           3        33        21 openat
```
### `noka_c32` (`15,383.9 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 27.44    3.830272         121     31434         1 epoll_wait
 17.40    2.428241          37     64230     18245 accept4
 16.19    2.259372          49     45997           close
 14.97    2.089367          45     45968           sendto
 11.77    1.642905          35     45993           epoll_ctl
 11.64    1.625165          35     45985           recvfrom
  0.58    0.080417          40      1988           mprotect
  0.00    0.000649          12        52           mmap
  0.00    0.000428          61         7           clone
  0.00    0.000381          29        13           brk
  0.00    0.000381          11        33        21 openat
  0.00    0.000292          48         6         3 futex
  0.00    0.000271          11        24           setsockopt
  0.00    0.000193           8        24           rt_sigprocmask
  0.00    0.000111          13         8           epoll_create1
  0.00    0.000105          11         9           munmap
```
