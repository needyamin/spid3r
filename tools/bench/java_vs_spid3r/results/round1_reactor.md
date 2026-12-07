# Spid3r vs Java Docker Benchmark Report — `round1_reactor`

- **Timestamp (UTC):** `2026-12-06T18:35:34.156866+00:00`
- **Container Limits:** `--cpus=8` · `--memory=1g` · `duration=4s` · `warmup=1s`

## Footprint, Cold-Start & Image Size

| Stack | Image Size (MiB) | Post-Start Ready (ms) | Full Container Start (ms) | Idle RSS (MiB) | Peak Load RSS (MiB) | 300 Idle Probe p50 (ms) | Wake OK |
|---|---:|---:|---:|---:|---:|---:|:---:|
| **spid3r-aot** | 118.2 | 49.6 | 267.7 | 2.40 | 10.69 | 0.102 | True |
| **spid3r-vm** | 3419.5 | 18.8 | 250.5 | 10.28 | 16.44 | 0.14 | True |

## Throughput (req/s) Across All 9 Workloads

| Stack | plaintext KA c64 | plaintext KA c128 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 | NO-KA c64 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 1,049,492 | 1,139,791 | 1,919,610 | 979,691 | 937,008 | 844,682 | 514 | 76,340 | 159,783 |
| **spid3r-vm** | 957,124 | 946,974 | 1,685,644 | 872,524 | 849,871 | 500,857 | 3,470 | 81,131 | 160,906 |

## Tail Latency p99 (ms)

| Stack | plaintext KA c64 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 |
|---|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 0.175 | 1.205 | 0.185 | 0.205 | 0.205 | 156.500 | 5.175 |
| **spid3r-vm** | 0.185 | 1.695 | 0.225 | 0.205 | 0.395 | 22.500 | 4.985 |

## Spid3r AOT Linux Syscall Profile (`strace -f -c`)

### `ka_c32` (`36,760.3 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 56.03    8.287455          38    217524    108732 recvfrom
 36.12    5.342059          49    108762           sendto
  7.74    1.144244          39     28633         1 epoll_wait
  0.06    0.008763          33       265           mprotect
  0.02    0.002335          32        72           epoll_ctl
  0.01    0.001586          36        44           close
  0.01    0.001018          25        40         8 accept4
  0.01    0.000769          16        48           setsockopt
  0.00    0.000321           6        52           mmap
  0.00    0.000246          35         7           clone
  0.00    0.000237           7        33        21 openat
  0.00    0.000143           5        24           rt_sigprocmask
  0.00    0.000132          66         2           futex
  0.00    0.000072           9         8           epoll_create1
  0.00    0.000065           7         9           munmap
  0.00    0.000060           7         8           socket
```
### `json_c32` (`35,823.8 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 54.49    7.965046          37    213054    106501 recvfrom
 35.51    5.191004          48    106527           sendto
  9.84    1.439100          39     36389         1 epoll_wait
  0.09    0.013020          46       279           mprotect
  0.02    0.002732          37        72           epoll_ctl
  0.02    0.002614          59        44           close
  0.01    0.001510          31        48           setsockopt
  0.01    0.001291          32        40         8 accept4
  0.00    0.000555          61         9         2 futex
  0.00    0.000421          60         7           clone
  0.00    0.000177           7        24           rt_sigprocmask
  0.00    0.000161           3        52           mmap
  0.00    0.000116          19         6           brk
  0.00    0.000095          11         8           socket
  0.00    0.000080          11         7           munmap
  0.00    0.000070           8         8           ioctl
```
### `noka_c32` (`12,599.5 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 20.80    2.754818         111     24786         1 epoll_wait
 17.71    2.346035          31     73836           epoll_ctl
 17.01    2.253181          30     73826     36884 recvfrom
 12.80    1.695417          33     50746     13832 accept4
 11.75    1.556466          42     36926           close
 11.26    1.491142          40     36912           sendto
  8.56    1.133881          30     36930           setsockopt
  0.10    0.013338          26       495           mprotect
  0.00    0.000414          51         8         2 futex
  0.00    0.000401          57         7           clone
  0.00    0.000257           4        52           mmap
  0.00    0.000182           7        24           rt_sigprocmask
  0.00    0.000123          15         8           socket
  0.00    0.000120          15         8           set_robust_list
  0.00    0.000105          11         9         3 statx
  0.00    0.000104          14         7           brk
```
