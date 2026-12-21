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
import json
import os
import platform
import shutil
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


def pin_process_affinity(core: int | None) -> dict:
    """Best-effort CPU core affinity pinning (inherited by child processes)."""
    if core is None:
        return {"pinned": False, "core": None, "method": None}
    info: dict = {"pinned": False, "core": int(core), "method": None}
    try:
        if hasattr(os, "sched_setaffinity"):
            os.sched_setaffinity(0, {int(core)})
            info.update(
                pinned=True,
                method="os.sched_setaffinity",
                cpuset=sorted(os.sched_getaffinity(0)),
            )
        elif _IS_WINDOWS:
            k = ctypes.windll.kernel32
            k.GetCurrentProcess.restype = ctypes.c_void_p
            k.SetProcessAffinityMask.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
            k.SetProcessAffinityMask.restype = ctypes.c_int
            handle = k.GetCurrentProcess()
            if k.SetProcessAffinityMask(handle, 1 << int(core)):
                info.update(pinned=True, method="SetProcessAffinityMask")
            else:
                info["error"] = f"SetProcessAffinityMask returned 0 for core {core}"
        else:
            info["error"] = "no affinity API available on this platform"
    except (OSError, ValueError) as exc:
        info["error"] = str(exc)
    return info


def resolve_php_cli(enable_jit: bool = True) -> tuple[list[str], dict]:
    """Return (cmd_prefix, info_dict) for PHP CLI with OPcache + JIT enabled when available."""
    php_exe = shutil.which("php")
    if not php_exe:
        return [], {"available": False}

    probe_code = (
        "echo json_encode(["
        "'version'=>PHP_VERSION,"
        "'opcache'=>function_exists('opcache_get_status') ? opcache_get_status(false) : null"
        "]);"
    )

    def _probe(prefix: list[str]) -> dict | None:
        try:
            p = subprocess.run(
                prefix + ["-r", probe_code],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=10,
            )
        except (OSError, subprocess.TimeoutExpired):
            return None
        if p.returncode != 0:
            return None
        text = p.stdout.strip()
        if not text:
            return None
        # Ignore leading warnings only when a JSON object is present.
        idx = text.find("{")
        if idx < 0:
            return None
        try:
            return json.loads(text[idx:])
        except json.JSONDecodeError:
            return None

    base_info = _probe([php_exe]) or {}
    version = base_info.get("version")

    if enable_jit:
        candidates: list[list[str]] = []
        jit_flags = [
            "-d", "opcache.enable_cli=1",
            "-d", "opcache.jit=1255",
            "-d", "opcache.jit_buffer_size=64M",
        ]
        if _IS_WINDOWS:
            ext_dir = Path(php_exe).resolve().parent / "ext"
            if (ext_dir / "php_opcache.dll").is_file():
                candidates.append(
                    [php_exe, "-d", f"extension_dir={ext_dir}", "-d", "zend_extension=opcache"]
                    + jit_flags
                )
        candidates.append([php_exe] + jit_flags)
        candidates.append([php_exe, "-d", "zend_extension=opcache"] + jit_flags)

        for cand in candidates:
            st = _probe(cand)
            if not st:
                continue
            opc = st.get("opcache")
            if isinstance(opc, dict) and opc.get("opcache_enabled"):
                jit = opc.get("jit") if isinstance(opc.get("jit"), dict) else {}
                return cand, {
                    "available": True,
                    "version": st.get("version") or version,
                    "flags": cand[1:],
                    "opcache_enabled": True,
                    "jit_enabled": bool(jit.get("enabled") and jit.get("on")),
                    "jit_mode": 1255,
                    "jit_buffer_bytes": jit.get("buffer_size"),
                }

    opc = base_info.get("opcache") if isinstance(base_info.get("opcache"), dict) else {}
    jit = opc.get("jit") if isinstance(opc.get("jit"), dict) else {}
    return [php_exe], {
        "available": True,
        "version": version,
        "flags": [],
        "opcache_enabled": bool(opc.get("opcache_enabled", False)),
        "jit_enabled": bool(jit.get("enabled") and jit.get("on")),
        "jit_mode": None,
        "jit_buffer_bytes": jit.get("buffer_size"),
    }
