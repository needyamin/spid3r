# Spid3r vs Java Docker Benchmark Report — `round6_final_7stack`

- **Timestamp (UTC):** `2026-12-06T22:16:54.222473+00:00`
- **Container Limits:** `--cpus=8` · `--memory=1g` · `duration=5s` · `warmup=1s`

## Footprint, Cold-Start & Image Size

| Stack | Image Size (MiB) | Post-Start Ready (ms) | Full Container Start (ms) | Idle RSS (MiB) | Peak Load RSS (MiB) | 300 Idle Probe p50 (ms) | Wake OK |
|---|---:|---:|---:|---:|---:|---:|:---:|
| **spid3r-aot** | 118.6 | 51.7 | 269.7 | 2.02 | 15.45 | 0.15 | True |
| **spid3r-vm** | 3420.7 | 23.1 | 249.2 | 10.12 | 25.29 | 0.2 | True |
| **netty** | 396.2 | 247.2 | 482.3 | 85.35 | 260.80 | 0.158 | True |
| **vertx** | 400.8 | 291.7 | 511.8 | 94.30 | 256.20 | 0.117 | True |
| **undertow** | 396.4 | 259.6 | 477.9 | 63.29 | 212.10 | 0.125 | True |
| **activej** | 392.9 | 230.1 | 472.1 | 53.49 | 189.90 | 0.134 | True |
| **springboot** | 423.2 | 1071.7 | 1305.1 | 163.20 | 518.20 | 0.225 | True |

## Throughput (req/s) Across All 9 Workloads

| Stack | plaintext KA c64 | plaintext KA c128 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 | NO-KA c64 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 1,135,437 | 1,286,146 | 4,117,175 | 1,119,121 | 1,018,989 | 941,406 | 8,842 | 65,460 | 155,876 |
| **spid3r-vm** | 1,029,555 | 1,073,472 | 1,748,578 | 997,417 | 876,839 | 612,831 | 3,463 | 70,184 | 160,689 |
| **netty** | 1,185,394 | 1,186,318 | 6,029,742 | 1,171,387 | 1,164,633 | 1,076,078 | 11,853 | 42,697 | 151,611 |
| **vertx** | 1,128,796 | 1,214,238 | 5,560,578 | 1,153,931 | 1,137,218 | 1,041,910 | 12,533 | 34,702 | 160,798 |
| **undertow** | 1,176,248 | 1,231,560 | 6,593,896 | 1,130,185 | 1,102,399 | 995,452 | 12,481 | 59,119 | 153,520 |
| **activej** | 1,207,961 | 1,256,369 | 9,074,488 | 1,155,447 | 1,159,997 | 1,095,968 | 12,542 | 40,542 | 156,209 |
| **springboot** | 371,017 | 365,144 | 485,867 | 316,881 | 275,037 | 254,440 | 9,538 | 52,962 | 126,113 |

## Tail Latency p99 (ms)

| Stack | plaintext KA c64 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 |
|---|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 0.165 | 0.635 | 0.165 | 0.175 | 0.185 | 12.500 | 5.775 |
| **spid3r-vm** | 0.185 | 1.465 | 0.185 | 0.225 | 0.275 | 27.500 | 5.375 |
| **netty** | 0.155 | 0.845 | 0.155 | 0.145 | 0.165 | 4.055 | 6.645 |
| **vertx** | 0.175 | 0.835 | 0.155 | 0.165 | 0.175 | 3.635 | 6.135 |
| **undertow** | 0.155 | 0.845 | 0.165 | 0.175 | 0.205 | 5.595 | 5.855 |
| **activej** | 0.145 | 0.675 | 0.155 | 0.155 | 0.165 | 4.915 | 6.135 |
| **springboot** | 0.925 | 38.500 | 1.035 | 1.095 | 1.175 | 50.500 | 5.175 |

## Spid3r AOT Linux Syscall Profile (`strace -f -c`)

### `ka_c32` (`49,701.2 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 48.86    7.613498          51    148073           sendto
 38.79    6.044565          40    148073           recvfrom
 11.80    1.837869          41     44007         1 epoll_wait
  0.49    0.076874          44      1713           mprotect
  0.02    0.002751          68        40         8 accept4
  0.01    0.001766          44        40           epoll_ctl
  0.01    0.000946          21        44           close
  0.00    0.000437          39        11           brk
  0.00    0.000360          51         7           clone
  0.00    0.000244          81         3         1 futex
  0.00    0.000194           8        24           setsockopt
  0.00    0.000183           3        52           mmap
  0.00    0.000175           7        24           rt_sigprocmask
  0.00    0.000102          12         8           epoll_create1
  0.00    0.000094          10         9           munmap
  0.00    0.000087          10         8           socket
```
### `json_c32` (`48,492.0 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 48.31    7.014474          49    141390           sendto
 38.69    5.618150          39    141390           recvfrom
 12.21    1.773069          42     42198         1 epoll_wait
  0.70    0.101922          47      2168           mprotect
  0.02    0.003073          76        40         8 accept4
  0.01    0.002090          52        40           epoll_ctl
  0.01    0.001583          35        44           close
  0.01    0.001462         104        14         5 futex
  0.00    0.000622          18        33        21 openat
  0.00    0.000525          10        52           mmap
  0.00    0.000504          36        14           brk
  0.00    0.000453          64         7           clone
  0.00    0.000267          11        24           setsockopt
  0.00    0.000176           7        24           rt_sigprocmask
  0.00    0.000161          20         8           socket
  0.00    0.000159          19         8           set_robust_list
```
### `noka_c32` (`15,303.6 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 24.46    3.649621         119     30617         1 epoll_wait
 18.05    2.694062          42     63520     17873 accept4
 16.78    2.504226          54     45659           close
 15.85    2.364896          51     45641           sendto
 12.22    1.824059          39     45655           epoll_ctl
 12.03    1.795489          39     45647           recvfrom
  0.59    0.087828          45      1950           mprotect
  0.00    0.000415          31        13           brk
  0.00    0.000382          47         8         3 futex
  0.00    0.000380           7        52           mmap
  0.00    0.000296           8        33        21 openat
  0.00    0.000146          20         7           clone
  0.00    0.000092           6        15           read
  0.00    0.000082           3        24           setsockopt
  0.00    0.000077           8         9         3 statx
  0.00    0.000064           2        24           rt_sigprocmask
```
