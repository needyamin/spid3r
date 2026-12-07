# Spid3r vs Java Docker Benchmark Report — `round1b_reactor`

- **Timestamp (UTC):** `2026-12-06T18:47:02.512040+00:00`
- **Container Limits:** `--cpus=8` · `--memory=1g` · `duration=4s` · `warmup=1s`

## Footprint, Cold-Start & Image Size

| Stack | Image Size (MiB) | Post-Start Ready (ms) | Full Container Start (ms) | Idle RSS (MiB) | Peak Load RSS (MiB) | 300 Idle Probe p50 (ms) | Wake OK |
|---|---:|---:|---:|---:|---:|---:|:---:|
| **spid3r-aot** | 118.3 | 49.0 | 285.8 | 5.10 | 10.88 | 0.057 | True |
| **spid3r-vm** | 3419.5 | 17.5 | 237.4 | 10.71 | 16.50 | 0.071 | True |

## Throughput (req/s) Across All 9 Workloads

| Stack | plaintext KA c64 | plaintext KA c128 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 | NO-KA c64 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 1,200,964 | 1,253,836 | 4,006,358 | 1,125,512 | 1,023,236 | 939,582 | 503 | 84,512 | 157,232 |
| **spid3r-vm** | 1,002,781 | 1,044,808 | 1,702,221 | 950,087 | 890,162 | 515,576 | 3,447 | 85,596 | 161,172 |

## Tail Latency p99 (ms)

| Stack | plaintext KA c64 | plaintext pipe16 c64 | json KA c64 | users/:id c64 | echo-json POST c64 | compute fib(28) c32 | NO-KA c32 |
|---|---:|---:|---:|---:|---:|---:|---:|
| **spid3r-aot** | 0.155 | 0.555 | 0.165 | 0.175 | 0.185 | 280.500 | 4.805 |
| **spid3r-vm** | 0.185 | 1.685 | 0.195 | 0.195 | 0.365 | 23.500 | 4.915 |

## Spid3r AOT Linux Syscall Profile (`strace -f -c`)

### `ka_c32` (`35,092.0 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 37.78    3.701636          34    105839           sendto
 31.81    3.117356          29    105839           recvfrom
 30.28    2.966968         113     26209         1 epoll_wait
  0.08    0.007665          33       228           mprotect
  0.02    0.001554          39        39         7 accept4
  0.01    0.001195          29        40           epoll_ctl
  0.01    0.000532          12        44           close
  0.00    0.000393          56         7           clone
  0.00    0.000295          98         3         2 futex
  0.00    0.000209           4        52           mmap
  0.00    0.000193           8        24           setsockopt
  0.00    0.000166           6        24           rt_sigprocmask
  0.00    0.000126           3        33        21 openat
  0.00    0.000087          10         8           socket
  0.00    0.000075          10         7           munmap
  0.00    0.000073          10         7           prctl
```
### `json_c32` (`47,095.5 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 48.14    7.005942          50    138389           sendto
 39.23    5.709229          41    138389           recvfrom
 12.54    1.824725          40     45315         1 epoll_wait
  0.08    0.011295          46       243           mprotect
  0.01    0.000878          19        44           close
  0.00    0.000565          62         9         2 futex
  0.00    0.000082          16         5           brk
  0.00    0.000000           0        15           read
  0.00    0.000000           0         1           write
  0.00    0.000000           0         8           fstat
  0.00    0.000000           0         4           lseek
  0.00    0.000000           0        52           mmap
  0.00    0.000000           0         9           munmap
  0.00    0.000000           0         1           rt_sigaction
  0.00    0.000000           0        24           rt_sigprocmask
  0.00    0.000000           0         8           ioctl
```
### `noka_c32` (`16,104.6 req/s` under strace)
```text
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ------------------
 25.65    3.753890         117     31851         1 epoll_wait
 17.89    2.617867          39     65458     18402 accept4
 16.70    2.444936          51     47068           close
 15.47    2.264241          48     47038           sendto
 12.07    1.766689          37     47056           recvfrom
 12.05    1.764332          37     47064           epoll_ctl
  0.15    0.022065          44       495           mprotect
  0.00    0.000547          10        52           mmap
  0.00    0.000378          54         7           clone
  0.00    0.000242           7        33        21 openat
  0.00    0.000204          68         3         2 futex
  0.00    0.000198           8        24           setsockopt
  0.00    0.000166           6        24           rt_sigprocmask
  0.00    0.000161          17         9           munmap
  0.00    0.000141          23         6           brk
  0.00    0.000109          13         8           socket
```
