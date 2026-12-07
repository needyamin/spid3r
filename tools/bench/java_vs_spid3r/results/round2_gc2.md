# Spid3r vs Java Docker Benchmark Report — `round2_gc2`

- **Timestamp (UTC):** `2026-12-06T19:33:23.700005+00:00`
- **Container Limits:** `--cpus=8` · `--memory=1g` · `duration=5s` · `warmup=1s`

## Footprint, Cold-Start & Image Size

| Stack | Image Size (MiB) | Post-Start Ready (ms) | Full Container Start (ms) | Idle RSS (MiB) | Peak Load RSS (MiB) | 300 Idle Probe p50 (ms) | Wake OK |
|---|---:|---:|---:|---:|---:|---:|:---:|
| **spid3r-aot** | 118.3 | 51.1 | 278.0 | 4.78 | 18.47 | 0.067 | True |
| **spid3r-vm** | 3419.6 | 2.1 | 213.4 | 10.12 | 25.44 | 0.073 | True |

## Throughput (req/s) Across All 9 Workloads

| Stack | plaintext KA c64 | plaintext KA c128 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 | NO-KA c64 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 1,181,080 | 1,278,496 | 4,190,232 | 1,122,698 | 1,084,293 | 944,519 | 516 | 65,387 | 158,294 |
| **spid3r-vm** | 1,029,420 | 1,080,959 | 1,772,271 | 998,332 | 863,068 | 513,644 | 3,069 | 68,107 | 158,375 |

## Tail Latency p99 (ms)

| Stack | plaintext KA c64 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 |
|---|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 0.155 | 0.495 | 0.155 | 0.165 | 0.185 | 157.500 | 5.655 |
| **spid3r-vm** | 0.175 | 1.425 | 0.175 | 0.215 | 0.405 | 22.500 | 5.835 |

## Spid3r AOT Linux Syscall Profile (`strace -f -c`)

### `ka_c32` (`44,645.2 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 47.62    6.974340          52    132122           sendto
 38.48    5.635839          42    132122           recvfrom
 13.32    1.950283          42     46432         1 epoll_wait
  0.56    0.081574          48      1697           mprotect
  0.01    0.001395          34        40         8 accept4
  0.01    0.000776          19        40           epoll_ctl
  0.00    0.000669          15        44           close
  0.00    0.000520          43        12           brk
  0.00    0.000215           4        52           mmap
  0.00    0.000186          62         3         1 futex
  0.00    0.000131           3        33        21 openat
  0.00    0.000100          11         9           munmap
  0.00    0.000093          13         7           clone
  0.00    0.000088           3        24           rt_sigprocmask
  0.00    0.000085           3        24           setsockopt
  0.00    0.000061           6         9         3 statx
```
### `json_c32` (`45,965.8 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 48.56    7.256760          52    137052           sendto
 39.19    5.856789          42    137052           recvfrom
 11.54    1.724298          43     39558         1 epoll_wait
  0.64    0.095833          44      2165           mprotect
  0.04    0.006145         153        40         8 accept4
  0.02    0.002270          56        40           epoll_ctl
  0.01    0.000843          64        13         5 futex
  0.00    0.000558          39        14           brk
  0.00    0.000086          12         7           clone
  0.00    0.000063           2        24           rt_sigprocmask
  0.00    0.000061           7         8           epoll_create1
  0.00    0.000052           2        24           setsockopt
  0.00    0.000040           0        52           mmap
  0.00    0.000032           4         8           rseq
  0.00    0.000027           3         7           prctl
  0.00    0.000024           3         8           ioctl
```
### `noka_c32` (`15,526.1 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 26.23    3.739952         117     31875         1 epoll_wait
 17.71    2.524760          38     64883     18518 accept4
 16.48    2.349401          50     46377           close
 15.31    2.183393          47     46357           sendto
 11.99    1.709887          36     46373           epoll_ctl
 11.73    1.671619          36     46365           recvfrom
  0.54    0.077173          39      1956           mprotect
  0.00    0.000461          35        13           brk
  0.00    0.000000           0        15           read
  0.00    0.000000           0         1           write
  0.00    0.000000           0         8           fstat
  0.00    0.000000           0         4           lseek
  0.00    0.000000           0        52           mmap
  0.00    0.000000           0         7           munmap
  0.00    0.000000           0         1           rt_sigaction
  0.00    0.000000           0        24           rt_sigprocmask
```
