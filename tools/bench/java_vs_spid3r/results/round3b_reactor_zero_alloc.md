# Spid3r vs Java Docker Benchmark Report — `round3b_reactor_zero_alloc`

- **Timestamp (UTC):** `2026-12-06T21:48:39.101822+00:00`
- **Container Limits:** `--cpus=8` · `--memory=1g` · `duration=4s` · `warmup=1s`

## Footprint, Cold-Start & Image Size

| Stack | Image Size (MiB) | Post-Start Ready (ms) | Full Container Start (ms) | Idle RSS (MiB) | Peak Load RSS (MiB) | 300 Idle Probe p50 (ms) | Wake OK |
|---|---:|---:|---:|---:|---:|---:|:---:|
| **spid3r-aot** | 118.6 | 72.2 | 303.1 | 5.10 | 18.23 | 0.095 | True |
| **spid3r-vm** | 3420.7 | 1.7 | 235.9 | 10.15 | 25.25 | 0.13 | True |

## Throughput (req/s) Across All 9 Workloads

| Stack | plaintext KA c64 | plaintext KA c128 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 | NO-KA c64 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 1,195,983 | 1,225,510 | 4,140,184 | 1,105,667 | 1,019,358 | 941,968 | 9,074 | 81,710 | 157,633 |
| **spid3r-vm** | 1,004,949 | 1,038,801 | 1,713,023 | 937,396 | 892,598 | 504,379 | 3,308 | 83,307 | 157,570 |

## Tail Latency p99 (ms)

| Stack | plaintext KA c64 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 |
|---|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 0.155 | 0.505 | 0.165 | 0.175 | 0.185 | 15.500 | 4.805 |
| **spid3r-vm** | 0.185 | 1.585 | 0.215 | 0.205 | 0.435 | 28.500 | 4.895 |

## Spid3r AOT Linux Syscall Profile (`strace -f -c`)

### `ka_c32` (`45,608.1 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 37.77    4.517644          34    130520           sendto
 31.31    3.744725          28    130520           recvfrom
 30.50    3.648254         105     34625         1 epoll_wait
  0.36    0.043406          29      1488           mprotect
  0.04    0.004200         107        39         7 accept4
  0.02    0.002350          58        40           epoll_ctl
  0.00    0.000298          27        11           brk
  0.00    0.000201          67         3         2 futex
  0.00    0.000000           0        15           read
  0.00    0.000000           0         1           write
  0.00    0.000000           0        44           close
  0.00    0.000000           0         8           fstat
  0.00    0.000000           0         4           lseek
  0.00    0.000000           0        52           mmap
  0.00    0.000000           0         9           munmap
  0.00    0.000000           0         1           rt_sigaction
```
### `json_c32` (`47,891.8 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 47.73    6.806910          51    131493           sendto
 38.23    5.453037          41    131493           recvfrom
 13.40    1.910610          44     43420         1 epoll_wait
  0.60    0.085684          39      2161           mprotect
  0.01    0.001744          43        40         8 accept4
  0.01    0.001419          35        40           epoll_ctl
  0.00    0.000676          15        44           close
  0.00    0.000433          54         8         4 futex
  0.00    0.000363          51         7           clone
  0.00    0.000289          20        14           brk
  0.00    0.000199           8        24           setsockopt
  0.00    0.000191           7        24           rt_sigprocmask
  0.00    0.000148           2        52           mmap
  0.00    0.000114          14         8           epoll_create1
  0.00    0.000111          12         9           munmap
  0.00    0.000096          12         8           rseq
```
### `noka_c32` (`15,024.9 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 24.35    3.186419         108     29427         1 epoll_wait
 18.04    2.360981          38     61816     17150 accept4
 16.84    2.203448          49     44678           close
 15.56    2.035356          45     44656           sendto
 12.38    1.619839          36     44674           epoll_ctl
 12.23    1.599681          35     44666           recvfrom
  0.58    0.075951          38      1970           mprotect
  0.00    0.000498           9        52           mmap
  0.00    0.000394          11        33        21 openat
  0.00    0.000353          50         7           clone
  0.00    0.000332          25        13           brk
  0.00    0.000228           9        24           setsockopt
  0.00    0.000175           7        24           rt_sigprocmask
  0.00    0.000126          42         3         2 futex
  0.00    0.000110          12         9           munmap
  0.00    0.000101          12         8           epoll_create1
```
