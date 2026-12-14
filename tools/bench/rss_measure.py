#!/usr/bin/env python3
"""Cross-platform subprocess wall-time + exact Peak RSS measurement helper.

Stdlib only. Fixed argv lists, no shell, no interpolation.

Windows:
  Queries K32GetProcessMemoryInfo (kernel32, Win7+) with psapi fallback
  on Popen._handle right after communicate(), before the handle closes,
  recording PROCESS_MEMORY_COUNTERS.PeakWorkingSetSize in bytes.

POSIX (Linux / macOS):
  Uses os.wait4(pid, 0) while draining stdout/stderr via reader threads so
  ru_maxrss is collected cleanly per child process (KiB on Linux, bytes on macOS).
"""

from __future__ import annotations

import ctypes
import os
import platform
import subprocess
import threading
import time
from pathlib import Path

_IS_WINDOWS = platform.system() == "Windows"
_IS_DARWIN = platform.system() == "Darwin"

_WIN_MEM_FN = None
_WIN_INIT_DONE = False


class _ProcessMemoryCounters(ctypes.Structure):
    _fields_ = [
        ("cb", ctypes.c_uint32),
        ("PageFaultCount", ctypes.c_uint32),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
    ]


def _get_win_mem_fn():
    global _WIN_MEM_FN, _WIN_INIT_DONE
    if _WIN_INIT_DONE:
        return _WIN_MEM_FN
    _WIN_INIT_DONE = True
    if not _IS_WINDOWS:
        return None
    for dll_name, fn_name in (
        ("kernel32", "K32GetProcessMemoryInfo"),
        ("psapi", "GetProcessMemoryInfo"),
    ):
        try:
            dll = ctypes.WinDLL(dll_name)
            fn = getattr(dll, fn_name)
            fn.argtypes = [
                ctypes.c_void_p,
                ctypes.POINTER(_ProcessMemoryCounters),
                ctypes.c_uint32,
            ]
            fn.restype = ctypes.c_int
            _WIN_MEM_FN = fn
            return _WIN_MEM_FN
        except (OSError, AttributeError):
            continue
    return None


def _windows_peak_rss_bytes(proc: subprocess.Popen) -> tuple[int | None, str | None]:
    fn = _get_win_mem_fn()
    if fn is None:
        return None, None
    handle = getattr(proc, "_handle", None)
    if handle is None:
        return None, None
    try:
        h_val = int(handle)
    except (TypeError, ValueError):
        return None, None
    counters = _ProcessMemoryCounters()
    counters.cb = ctypes.sizeof(_ProcessMemoryCounters)
    if fn(ctypes.c_void_p(h_val), ctypes.byref(counters), counters.cb):
        return int(counters.PeakWorkingSetSize), "windows.GetProcessMemoryInfo.PeakWorkingSetSize"
    return None, None


def _posix_run_wait4(
    argv: list[str], cwd: Path | str | None, timeout: float | None
) -> tuple[int, str, str, int | None, str | None]:
    proc = subprocess.Popen(
        argv,
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        stdin=subprocess.DEVNULL,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    out_chunks: list[str] = []
    err_chunks: list[str] = []

    def _drain(stream, bucket: list[str]) -> None:
        try:
            bucket.append(stream.read())
        finally:
            stream.close()

    t_out = threading.Thread(target=_drain, args=(proc.stdout, out_chunks), daemon=True)
    t_err = threading.Thread(target=_drain, args=(proc.stderr, err_chunks), daemon=True)
    t_out.start()
    t_err.start()

    deadline = (time.monotonic() + timeout) if timeout is not None else None
    pid = proc.pid
    status = None
    rusage = None
    try:
        if deadline is None:
            _, status, rusage = os.wait4(pid, 0)
        else:
            while True:
                wpid, st, ru = os.wait4(pid, os.WNOHANG)
                if wpid != 0:
                    status, rusage = st, ru
                    break
                if time.monotonic() >= deadline:
                    raise subprocess.TimeoutExpired(argv, timeout)
                time.sleep(0.001)
    except subprocess.TimeoutExpired:
        proc.kill()
        try:
            os.wait4(pid, 0)
        except OSError:
            pass
        t_out.join(timeout=2.0)
        t_err.join(timeout=2.0)
        raise

    proc.returncode = os.waitstatus_to_exitcode(status)
    t_out.join(timeout=5.0)
    t_err.join(timeout=5.0)

    peak_bytes: int | None = None
    method: str | None = None
    if rusage is not None and getattr(rusage, "ru_maxrss", 0) > 0:
        raw = int(rusage.ru_maxrss)
        peak_bytes = raw if _IS_DARWIN else raw * 1024
        method = "posix.wait4.ru_maxrss"
    return proc.returncode, "".join(out_chunks), "".join(err_chunks), peak_bytes, method


def run_subprocess_measured(
    cmd: list,
    cwd: Path | str | None = None,
    timeout: float | None = None,
    pre_timed_fn=None,
) -> dict:
    """Spawn a fresh subprocess and return timing + stdout/stderr + Peak RSS."""
    argv = [str(c) for c in cmd]
    t0 = time.perf_counter_ns()
    if pre_timed_fn is not None:
        pre_timed_fn()

    if _IS_WINDOWS:
        proc = subprocess.Popen(
            argv,
            cwd=cwd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            stdin=subprocess.DEVNULL,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        try:
            stdout, stderr = proc.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.communicate()
            raise
        wall_ms = (time.perf_counter_ns() - t0) / 1e6
        peak_bytes, rss_method = _windows_peak_rss_bytes(proc)
        rc = proc.returncode
    else:
        rc, stdout, stderr, peak_bytes, rss_method = _posix_run_wait4(argv, cwd, timeout)
        wall_ms = (time.perf_counter_ns() - t0) / 1e6

    peak_mib = round(peak_bytes / (1024.0 * 1024.0), 3) if peak_bytes is not None else None
    return {
        "wall_ms": wall_ms,
        "rc": rc,
        "stdout": stdout,
        "stderr": stderr,
        "peak_rss_bytes": peak_bytes,
        "peak_rss_mib": peak_mib,
        "rss_method": rss_method,
    }
