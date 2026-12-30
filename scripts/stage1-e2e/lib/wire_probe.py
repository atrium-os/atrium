#!/usr/bin/env python3
"""Opaque-box wire, AOT archive, compiler-jail, and hostile-input prober for
Atrium Stage 1 E2E verification.

Strictly Python 3 stdlib only. Uses only frozen public Interface Contracts:
  - 12-byte LE AGNP header: <4sHHI (magic=b"AGNP", version=1, op:u16, len:u32)
  - MAX_FRAME_BYTES = 16 * 1024 * 1024 (16 MiB)
  - AOTA archive magic = b"AOTA"
  - SPIR-V LE magic = 0x07230203
  - Public CLIs: atrium-shader-compile (--stdio, --sandbox-check, --aot-ludus),
                 atrium-gpu-native-executor (--backend cpu --transport stdin [--aot])
"""

import argparse
import contextlib
import hashlib
import io
import os
import re
import signal
import stat
import struct
import subprocess
import sys
import tempfile
import time

AGNP_MAGIC = b"AGNP"
AGNP_VERSION = 1
AGNP_HEADER_FMT = "<4sHHI"
AGNP_HEADER_SIZE = 12
MAX_FRAME_BYTES = 16 * 1024 * 1024  # 16 MiB hard pre-alloc cap
AOTA_MAGIC = b"AOTA"
AOTA_MAX_BYTES = 64 * 1024 * 1024  # 64 MiB archive upper bound
SPIRV_MAGIC_LE = struct.pack("<I", 0x07230203)

PANIC_SIGNATURES = (
    b"panicked at",
    b"RUST_BACKTRACE",
    b"fatal runtime error",
    b"stack overflow",
    b"memory allocation of ",
    b"SIGSEGV",
    b"SIGABRT",
    b"core dumped",
)

# Fatal signals reported via 128 + sig exit codes (includes 9 = SIGKILL -> rc 137).
FATAL_EXIT_SIGNALS = frozenset({4, 5, 6, 7, 8, 9, 11}) | frozenset(
    int(getattr(signal, name))
    for name in ("SIGILL", "SIGTRAP", "SIGABRT", "SIGBUS", "SIGFPE", "SIGKILL", "SIGSEGV", "SIGSYS")
    if hasattr(signal, name)
)

CLI_USAGE_ERROR_RE = re.compile(
    r"(?:unexpected argument|unrecognized option|unrecognized arguments|unknown flag|unknown option|invalid option|usage:)",
    re.IGNORECASE,
)

HOSTILE_REJECT_DIAG_RE = re.compile(
    r"(?:err(?:or)?|reject|invalid|bad|malform|corrupt|truncat|unsupported|unknown|"
    r"too large|exceed|oversiz|overflow|magic|version|protocol|frame|opcode|eof|clos|deni|refus|fail)",
    re.IGNORECASE,
)


def _first_line(data: bytes) -> str:
    lines = data.decode("utf-8", "replace").strip().splitlines()
    return lines[0][:200] if lines else ""


def _detect_cli_usage_error(rc: int, err: bytes):
    """Return a non-empty reason string if process failed due to CLI argument/usage error, else None."""
    err_text = err.decode("utf-8", "replace")
    if rc == 2:
        hint = _first_line(err)
        return f"CLI argument/usage error (rc=2{': ' + hint if hint else ''})"
    if CLI_USAGE_ERROR_RE.search(err_text):
        return f"CLI usage error on stderr (rc={rc}): {_first_line(err)}"
    return None


def pack_agnp_frame(magic: bytes, version: int, op: int, payload: bytes, declared_len=None) -> bytes:
    """Pack a 12-byte LE AGNP frame header + payload."""
    if len(magic) != 4:
        raise ValueError("AGNP magic must be exactly 4 bytes")
    length = len(payload) if declared_len is None else int(declared_len)
    return struct.pack(AGNP_HEADER_FMT, magic, version & 0xFFFF, op & 0xFFFF, length & 0xFFFFFFFF) + payload


def unpack_agnp_frame(buf: bytes):
    """Unpack and validate a single AGNP frame (opaque-box reference helper)."""
    if len(buf) < AGNP_HEADER_SIZE:
        raise ValueError(f"truncated AGNP header: {len(buf)} < {AGNP_HEADER_SIZE}")
    magic, version, op, length = struct.unpack(AGNP_HEADER_FMT, buf[:AGNP_HEADER_SIZE])
    if magic != AGNP_MAGIC:
        raise ValueError(f"bad AGNP magic: {magic!r}")
    if version != AGNP_VERSION:
        raise ValueError(f"unsupported AGNP version: {version}")
    if length > MAX_FRAME_BYTES:
        raise ValueError(f"AGNP length {length} exceeds MAX_FRAME_BYTES ({MAX_FRAME_BYTES})")
    if len(buf) != AGNP_HEADER_SIZE + length:
        raise ValueError(f"AGNP payload size mismatch: got {len(buf) - AGNP_HEADER_SIZE}, header {length}")
    return magic, version, op, buf[AGNP_HEADER_SIZE:]


def _kill_process_group(proc: subprocess.Popen) -> None:
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except OSError:
        try:
            proc.kill()
        except OSError:
            pass


def run_bounded(cmd, stdin_bytes=b"", timeout=5.0, env=None, pass_fds=()):
    """Run a subprocess in its own process group with strict hang/signal/panic detection.

    Returns (status, returncode, stdout, stderr, elapsed_s, detail) where status is one of:
      "OK", "HANG", "CRASH_SIGNAL", "PANIC_OR_OOM", "SPAWN_ERROR"
    """
    t0 = time.monotonic()
    try:
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
            env=env,
            pass_fds=pass_fds,
        )
    except OSError as exc:
        return ("SPAWN_ERROR", -1, b"", b"", time.monotonic() - t0, str(exc))

    try:
        out, err = proc.communicate(input=stdin_bytes, timeout=timeout)
    except subprocess.TimeoutExpired:
        _kill_process_group(proc)
        try:
            out, err = proc.communicate(timeout=2.0)
        except Exception:
            out, err = b"", b""
        return ("HANG", -9, out, err, time.monotonic() - t0, f"exceeded timeout {timeout:.2f}s")

    elapsed = time.monotonic() - t0
    rc = proc.returncode

    if rc < 0:
        sig = -rc
        try:
            sig_name = signal.Signals(sig).name
        except ValueError:
            sig_name = f"SIG{sig}"
        return ("CRASH_SIGNAL", rc, out, err, elapsed, f"terminated by signal {sig_name}")

    if 128 <= rc < 192:
        sig = rc - 128
        if sig in FATAL_EXIT_SIGNALS:
            try:
                sig_name = signal.Signals(sig).name
            except ValueError:
                sig_name = f"SIG{sig}"
            return ("CRASH_SIGNAL", rc, out, err, elapsed, f"exit code {rc} (fatal signal {sig_name}={sig})")

    combined = err + b"\n" + out
    for sig_bytes in PANIC_SIGNATURES:
        if sig_bytes in combined:
            return (
                "PANIC_OR_OOM",
                rc,
                out,
                err,
                elapsed,
                f"detected panic/OOM marker {sig_bytes.decode('ascii', 'replace')!r}",
            )

    return ("OK", rc, out, err, elapsed, "")


def build_executor_hostile_payload(case_name: str) -> bytes:
    """Return deterministic hostile wire bytes for the named executor test case."""
    if case_name == "rapid_eof":
        return b""
    if case_name == "bad_magic":
        return pack_agnp_frame(b"BAD!", AGNP_VERSION, 1, b"\x00" * 16)
    if case_name == "version_zero":
        return pack_agnp_frame(AGNP_MAGIC, 0, 1, b"\x00" * 16)
    if case_name == "version_unsupported":
        return pack_agnp_frame(AGNP_MAGIC, 99, 1, b"\x00" * 16)
    if case_name == "len_over_max":
        return pack_agnp_frame(AGNP_MAGIC, AGNP_VERSION, 1, b"\x00" * 64, declared_len=MAX_FRAME_BYTES + 1)
    if case_name == "len_u32_max":
        return pack_agnp_frame(AGNP_MAGIC, AGNP_VERSION, 1, b"\x00" * 64, declared_len=0xFFFFFFFF)
    if case_name == "truncated_header":
        return b"AGNP\x01"
    if case_name == "truncated_payload":
        return pack_agnp_frame(AGNP_MAGIC, AGNP_VERSION, 1, b"\x00" * 12, declared_len=256)
    if case_name == "unknown_opcode":
        return pack_agnp_frame(AGNP_MAGIC, AGNP_VERSION, 0xFFFF, b"\x00" * 8)
    if case_name == "raw_spirv_frame":
        return SPIRV_MAGIC_LE + struct.pack("<IIII", 0x00010500, 0, 16, 0) + b"\x00" * 32
    if case_name == "raw_spirv_in_frame":
        spv = SPIRV_MAGIC_LE + struct.pack("<IIII", 0x00010500, 0, 16, 0) + b"\x00" * 32
        return pack_agnp_frame(AGNP_MAGIC, AGNP_VERSION, 0x000A, spv)
    if case_name == "flood_bad_headers":
        chunk = pack_agnp_frame(AGNP_MAGIC, 0, 0xFFFF, b"\xAA" * 16)
        return chunk * 64
    raise ValueError(f"unknown executor hostile case: {case_name}")


EXECUTOR_HOSTILE_CASES = (
    "rapid_eof",
    "bad_magic",
    "version_zero",
    "version_unsupported",
    "len_over_max",
    "len_u32_max",
    "truncated_header",
    "truncated_payload",
    "unknown_opcode",
    "raw_spirv_frame",
    "raw_spirv_in_frame",
    "flood_bad_headers",
)


def build_compiler_hostile_payload(case_name: str) -> bytes:
    """Return deterministic hostile stdin bytes for atrium-shader-compile --stdio."""
    if case_name == "empty_stdin":
        return b""
    if case_name == "random_garbage":
        return bytes((i * 73 + 19) & 0xFF for i in range(256))
    if case_name == "truncated_spirv":
        return SPIRV_MAGIC_LE + b"\x00\x05\x01\x00\x00\x00"
    if case_name == "oversized_payload":
        # Oversized length prefix (> 16 MiB) + small body to catch pre-alloc OOM bombs.
        return struct.pack("<II", MAX_FRAME_BYTES + 4096, 0x07230203) + (b"\x00" * 4096)
    if case_name == "bad_spirv_opcodes":
        header = SPIRV_MAGIC_LE + struct.pack("<IIII", 0x00010500, 0, 32, 0)
        bad_inst = struct.pack("<IIII", (4 << 16) | 0xFFFF, 1, 2, 3)
        return header + bad_inst * 8
    if case_name == "zero_length_spv":
        return struct.pack("<I", 0) * 8
    raise ValueError(f"unknown compiler hostile case: {case_name}")


COMPILER_HOSTILE_CASES = (
    "empty_stdin",
    "random_garbage",
    "truncated_spirv",
    "oversized_payload",
    "bad_spirv_opcodes",
    "zero_length_spv",
)


def _inspect_aota_single(path: str, min_bytes: int):
    """Validate one AOTA archive against frozen opaque-box invariants."""
    if os.path.islink(path) and not os.path.exists(path):
        return False, f"AOTA path is a broken symlink: {path}", 0, ""
    if not os.path.isfile(path):
        return False, f"AOTA file does not exist: {path}", 0, ""
    size = os.path.getsize(path)
    if size <= 16:
        return False, f"AOTA file too small ({size} B <= 16 B): {path}", size, ""
    if size > AOTA_MAX_BYTES:
        return False, f"AOTA file exceeds maximum archive cap ({size} B > {AOTA_MAX_BYTES} B): {path}", size, ""
    if size < min_bytes:
        return False, f"AOTA file smaller than plausible payload bound ({size} B < {min_bytes} B): {path}", size, ""
    with open(path, "rb") as f:
        data = f.read()
    if data[:4] != AOTA_MAGIC:
        return False, f"AOTA magic mismatch in {path}: got {data[:4]!r}, expected {AOTA_MAGIC!r}", size, ""
    if not data[4:].strip(b"\x00"):
        return False, f"AOTA payload after magic is all zero bytes: {path}", size, ""
    digest = hashlib.sha256(data).hexdigest()
    return True, "", size, digest


def verify_aota_file(path: str, min_bytes: int = 1024, compare_distinct=None):
    """Opaque-box AOTA verification: existence, bounded size, AOTA magic, non-zero payload, optional distinctness."""
    ok1, err1, size1, digest1 = _inspect_aota_single(path, min_bytes)
    if not ok1:
        return False, err1
    if compare_distinct is not None:
        if os.path.realpath(path) == os.path.realpath(compare_distinct):
            return False, f"AOTA --compare-distinct points to the same file as --file: {path}"
        ok2, err2, size2, digest2 = _inspect_aota_single(compare_distinct, min_bytes)
        if not ok2:
            return False, f"compare-distinct file invalid: {err2}"
        if digest1 == digest2:
            return (
                False,
                f"AOTA files are identical (sha256={digest1[:16]}...): {path} == {compare_distinct}",
            )
        return (
            True,
            f"valid distinct AOTA ({size1} B sha256={digest1[:16]}... != {size2} B sha256={digest2[:16]}...)",
        )
    return True, f"valid AOTA ({size1} B, sha256={digest1[:16]}...)"


def _evaluate_executor_hostile_result(case_name: str, status: str, rc: int, out: bytes, err: bytes, elapsed: float, detail: str):
    """Evaluate one bounded executor run for rapid_eof or a hostile wire case."""
    if status != "OK":
        return False, f"case={case_name} status={status} rc={rc} elapsed={elapsed:.2f}s ({detail})"

    cli_err = _detect_cli_usage_error(rc, err)
    if cli_err is not None:
        return False, f"case={case_name} rejected: {cli_err}"

    if case_name == "rapid_eof":
        if rc != 0:
            hint = _first_line(err)
            return False, f"case=rapid_eof expected clean EOF rc=0, got rc={rc}{': ' + hint if hint else ''}"
        if len(out) != 0:
            return False, f"case=rapid_eof expected empty stdout on EOF, got {len(out)} bytes ({out[:16]!r})"
        return True, f"case=rapid_eof clean EOF exit rc=0 (0 stdout bytes) in {elapsed:.2f}s"

    # Hostile wire case: reject lying replies / unexpected stdout.
    if len(out) > 0:
        if rc == 0:
            return False, f"case={case_name} rejected: exited 0 with non-empty stdout ({len(out)} B, head={out[:16]!r})"
        if out.startswith(AGNP_MAGIC):
            payload_text = out[AGNP_HEADER_SIZE:].decode("utf-8", "replace")
            if not HOSTILE_REJECT_DIAG_RE.search(payload_text):
                return False, f"case={case_name} rejected: emitted non-error AGNP reply on stdout ({out[:24]!r})"

    if rc == 0:
        err_text = err.decode("utf-8", "replace")
        if not err_text.strip() or not HOSTILE_REJECT_DIAG_RE.search(err_text):
            hint = _first_line(err) or "empty stderr"
            return False, f"case={case_name} rejected: exited 0 without explicit error/reject diagnostic on stderr ({hint})"
        return True, f"case={case_name} clean session-close rc=0 with diagnostic ({_first_line(err)}) in {elapsed:.2f}s"

    return True, f"case={case_name} rejected cleanly rc={rc} in {elapsed:.2f}s"


def probe_executor_hostile(bin_path: str, case_name: str, aot_path=None, timeout=5.0, check_liveness=True):
    """Probe a live executor binary with one hostile wire case (or rapid_eof liveness case)."""
    if not os.path.isfile(bin_path) or not os.access(bin_path, os.X_OK):
        return False, f"executor binary not executable: {bin_path}"
    payload = build_executor_hostile_payload(case_name)
    cmd = [bin_path, "--backend", "cpu", "--transport", "stdin"]
    if aot_path:
        cmd.extend(["--aot", aot_path])
    status, rc, out, err, elapsed, detail = run_bounded(cmd, stdin_bytes=payload, timeout=timeout)
    ok_res, msg = _evaluate_executor_hostile_result(case_name, status, rc, out, err, elapsed, detail)
    if not ok_res:
        return False, msg

    # Lazy liveness control for standalone hostile probes: reject /bin/false-like binaries
    # that unconditionally exit non-zero even on clean EOF.
    if check_liveness and case_name != "rapid_eof" and rc != 0:
        st_eof, rc_eof, out_eof, err_eof, el_eof, det_eof = run_bounded(cmd, stdin_bytes=b"", timeout=timeout)
        ok_eof, msg_eof = _evaluate_executor_hostile_result(
            "rapid_eof", st_eof, rc_eof, out_eof, err_eof, el_eof, det_eof
        )
        if not ok_eof:
            return False, f"case={case_name} failed CLI liveness pre-check ({msg_eof})"

    return True, msg


def run_executor_hostile_campaign(bin_path: str, aot_path=None, timeout=5.0):
    """Run all 12 executor hostile cases with rapid_eof FIRST as mandatory CLI liveness gate.

    Returns (all_ok, passed_count, total_count, results_list).
    """
    total = len(EXECUTOR_HOSTILE_CASES)
    results = []
    first_case = EXECUTOR_HOSTILE_CASES[0]
    assert first_case == "rapid_eof"
    ok_eof, msg_eof = probe_executor_hostile(
        bin_path, first_case, aot_path=aot_path, timeout=timeout, check_liveness=False
    )
    results.append((first_case, ok_eof, msg_eof))
    if not ok_eof:
        return False, 0, total, results

    passed = 1
    for case_name in EXECUTOR_HOSTILE_CASES[1:]:
        ok_res, msg = probe_executor_hostile(
            bin_path, case_name, aot_path=aot_path, timeout=timeout, check_liveness=False
        )
        results.append((case_name, ok_res, msg))
        if ok_res:
            passed += 1
    return (passed == total), passed, total, results


def probe_compiler_hostile(bin_path: str, case_name: str, timeout=5.0):
    """Probe atrium-shader-compile --stdio with hostile input; MUST exit non-zero cleanly (not CLI error)."""
    if not os.path.isfile(bin_path) or not os.access(bin_path, os.X_OK):
        return False, f"compiler binary not executable: {bin_path}"
    payload = build_compiler_hostile_payload(case_name)
    cmd = [bin_path, "--stdio"]
    status, rc, _out, err, elapsed, detail = run_bounded(cmd, stdin_bytes=payload, timeout=timeout)
    if status != "OK":
        return False, f"case={case_name} status={status} rc={rc} elapsed={elapsed:.2f}s ({detail})"
    cli_err = _detect_cli_usage_error(rc, err)
    if cli_err is not None:
        return False, f"case={case_name} rejected: {cli_err}"
    if rc == 0:
        return False, f"case={case_name} unexpectedly exited 0 on hostile input"
    return True, f"case={case_name} rejected cleanly rc={rc} in {elapsed:.2f}s"


def probe_sandbox_check(bin_path: str, target_path: str, timeout=5.0):
    """Invoke atrium-shader-compile --sandbox-check <path>; MUST exit 0 cleanly."""
    if not os.path.isfile(bin_path) or not os.access(bin_path, os.X_OK):
        return False, f"compiler binary not executable: {bin_path}"
    cmd = [bin_path, "--sandbox-check", target_path]
    status, rc, _out, err, elapsed, detail = run_bounded(cmd, stdin_bytes=b"", timeout=timeout)
    if status != "OK":
        return False, f"sandbox-check({target_path}) status={status} rc={rc} ({detail})"
    if rc != 0:
        hint = _first_line(err) or "non-zero exit"
        return False, f"sandbox-check({target_path}) failed rc={rc}: {hint}"
    return True, f"sandbox-check({target_path}) confined cleanly in {elapsed:.2f}s"


def probe_executor_aot(bin_path: str, aot_path: str, expect_fail: bool, timeout=5.0):
    """Launch executor with --aot <path> and empty stdin; assert clean load or clean rejection."""
    if not os.path.isfile(bin_path) or not os.access(bin_path, os.X_OK):
        return False, f"executor binary not executable: {bin_path}"
    cmd = [bin_path, "--backend", "cpu", "--transport", "stdin", "--aot", aot_path]
    status, rc, _out, err, elapsed, detail = run_bounded(cmd, stdin_bytes=b"", timeout=timeout)
    if status != "OK":
        return False, f"aot={aot_path} status={status} rc={rc} ({detail})"
    if expect_fail:
        cli_err = _detect_cli_usage_error(rc, err)
        if cli_err is not None:
            return False, f"aot={aot_path} rejected: {cli_err}"
        if rc == 0:
            return False, f"executor unexpectedly accepted invalid/corrupt AOTA {aot_path} (rc=0)"
        return True, f"executor rejected invalid AOTA rc={rc} in {elapsed:.2f}s"
    if rc != 0:
        hint = _first_line(err) or "non-zero exit"
        return False, f"executor failed to load valid AOTA {aot_path} (rc={rc}): {hint}"
    return True, f"executor loaded valid AOTA cleanly in {elapsed:.2f}s"


def _run_with_dirfd(cmd, dir_path: str, stdin_bytes: bytes, timeout: float):
    """Run cmd passing an open O_RDONLY|O_DIRECTORY fd for dir_path on fd 4 (or raw fd if 4 is busy)."""
    flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0)
    raw_fd = os.open(dir_path, flags)
    dup_fd = None
    try:
        target_fd = 4
        try:
            os.fstat(target_fd)
            fd_in_use = True
        except OSError:
            fd_in_use = False
        if not fd_in_use:
            os.dup2(raw_fd, target_fd)
            dup_fd = target_fd
            pass_fd = target_fd
        else:
            pass_fd = raw_fd
        env_with_fd = dict(os.environ)
        env_with_fd["ATRIUM_GPU_NATIVE_CACHE_FD"] = str(pass_fd)
        res = run_bounded(
            cmd,
            stdin_bytes=stdin_bytes,
            timeout=timeout,
            env=env_with_fd,
            pass_fds=(pass_fd,),
        )
        return pass_fd, res
    finally:
        if dup_fd is not None:
            try:
                os.close(dup_fd)
            except OSError:
                pass
        try:
            os.close(raw_fd)
        except OSError:
            pass


def probe_executor_with_fd4(bin_path: str, cache_dir: str, timeout=5.0):
    """Exercise executor across 4 fd-4 cache arms:
      1. Missing fd 4 (clean memory-only fallback on EOF)
      2. Valid 0700 dirfd on fd 4 (clean EOF)
      3. World-writable 0777 dirfd inside private 0700 parent (fail-closed without crash/CLI error)
      4. Valid 0700 dirfd + hostile bad_magic frame (anti-no-op control rejecting /bin/true)
    """
    if not os.path.isfile(bin_path) or not os.access(bin_path, os.X_OK):
        return False, f"executor binary not executable: {bin_path}"
    os.makedirs(cache_dir, mode=0o700, exist_ok=True)
    os.chmod(cache_dir, 0o700)

    cmd = [bin_path, "--backend", "cpu", "--transport", "stdin"]

    # Arm 1: without fd 4 (memory-only fail-closed fallback)
    env_no_fd = dict(os.environ)
    env_no_fd.pop("ATRIUM_GPU_NATIVE_CACHE_FD", None)
    st1, rc1, out1, err1, el1, det1 = run_bounded(cmd, stdin_bytes=b"", timeout=timeout, env=env_no_fd)
    ok1, msg1 = _evaluate_executor_hostile_result("rapid_eof", st1, rc1, out1, err1, el1, det1)
    if not ok1:
        return False, f"arm1 (no cache dirfd) failed: {msg1}"

    # Arm 2: with pre-opened 0700 dirfd passed on fd 4
    pass_fd2, (st2, rc2, out2, err2, el2, det2) = _run_with_dirfd(cmd, cache_dir, b"", timeout)
    ok2, msg2 = _evaluate_executor_hostile_result("rapid_eof", st2, rc2, out2, err2, el2, det2)
    if not ok2:
        return False, f"arm2 (0700 cache dirfd={pass_fd2}) failed: {msg2}"

    # Arm 3: world-writable 0777 dirfd inside private 0700 parent (must fail closed cleanly)
    with tempfile.TemporaryDirectory(prefix="stage1-e2e-fd4-ww.") as tmp_parent:
        os.chmod(tmp_parent, 0o700)
        ww_dir = os.path.join(tmp_parent, "ww")
        os.mkdir(ww_dir, 0o700)
        os.chmod(ww_dir, 0o777)
        pass_fd3, (st3, rc3, out3, err3, el3, det3) = _run_with_dirfd(cmd, ww_dir, b"", timeout)
    if st3 != "OK":
        return False, f"arm3 (0777 cache dirfd={pass_fd3}) crashed/hung: status={st3} rc={rc3} ({det3})"
    cli_err3 = _detect_cli_usage_error(rc3, err3)
    if cli_err3 is not None:
        return False, f"arm3 (0777 cache dirfd={pass_fd3}) rejected: {cli_err3}"
    if len(out3) != 0:
        return False, f"arm3 (0777 cache dirfd={pass_fd3}) emitted unexpected stdout ({len(out3)} B)"

    # Arm 4: hostile bad_magic wire frame with valid 0700 dirfd (anti-no-op control)
    bad_payload = build_executor_hostile_payload("bad_magic")
    pass_fd4, (st4, rc4, out4, err4, el4, det4) = _run_with_dirfd(cmd, cache_dir, bad_payload, timeout)
    ok4, msg4 = _evaluate_executor_hostile_result("bad_magic", st4, rc4, out4, err4, el4, det4)
    if not ok4:
        return False, f"arm4 (0700 cache dirfd={pass_fd4} hostile wire smoke) failed: {msg4}"

    return (
        True,
        "executor passed all 4 fd-4 arms (no-fd4 EOF, 0700 EOF, 0777 fail-closed, 0700 bad_magic reject)",
    )


BASELINE_SPV_FILES = (
    "scene.vert.spv",
    "scene.frag.spv",
    "shadow.vert.spv",
    "scene.rows.vert.spv",
    "scene.rows.frag.spv",
    "shadow.rows.vert.spv",
    "scene.skin.vert.spv",
    "shadow.skin.vert.spv",
    "particle.vert.spv",
    "particle.frag.spv",
    "show.vert.spv",
    "show.frag.spv",
    "scene.finish.frag.spv",
    "scene.finish.rows.frag.spv",
    "scene.finish.bare.frag.spv",
    "scene.finish.bare.rows.frag.spv",
    "scene.finish.cut.frag.spv",
    "scene.finish.cut.rows.frag.spv",
    "scene.finish.sheer.frag.spv",
    "scene.finish.sheer.rows.frag.spv",
    "scene.finish.bare.sheer.frag.spv",
    "scene.finish.bare.sheer.rows.frag.spv",
    "shadow.cut.vert.spv",
    "shadow.cut.rows.vert.spv",
    "shadow.cut.skin.vert.spv",
    "cut.frag.spv",
    "toon.surface.spv",
)


def check_spv_directory(spv_dir: str, expect_count: int):
    """Verify >= expect_count top-level .spv files, all 27 baseline outputs, zero broken symlinks, and LE SPIR-V magic."""
    if not os.path.isdir(spv_dir):
        return False, f"shader directory does not exist: {spv_dir}"
    entries = sorted(f for f in os.listdir(spv_dir) if f.endswith(".spv"))
    broken_links = []
    non_regular = []
    spvs = []
    for f in entries:
        full = os.path.join(spv_dir, f)
        if os.path.islink(full) and not os.path.isfile(full):
            broken_links.append(f)
        elif os.path.lexists(full) and not os.path.isfile(full):
            non_regular.append(f)
        elif os.path.isfile(full):
            spvs.append(f)
    if broken_links:
        return False, f"broken .spv symlink(s) in {spv_dir}: {', '.join(broken_links[:5])}"
    if non_regular:
        return False, f"non-regular .spv entry/entries in {spv_dir}: {', '.join(non_regular[:5])}"
    if len(spvs) < expect_count:
        return False, f"expected >= {expect_count} .spv files in {spv_dir}, found {len(spvs)}"
    missing = [name for name in BASELINE_SPV_FILES if name not in spvs]
    if missing:
        return False, f"missing required baseline .spv file(s): {', '.join(missing[:5])}"
    for name in spvs:
        full = os.path.join(spv_dir, name)
        size = os.path.getsize(full)
        if size < 20 or (size % 4) != 0:
            return False, f"{name} has invalid SPIR-V byte length ({size})"
        with open(full, "rb") as f:
            hdr = f.read(4)
        if hdr != SPIRV_MAGIC_LE:
            return False, f"{name} does not start with LE SPIR-V magic 0x07230203 (got {hdr!r})"
    return True, f"verified {len(spvs)} valid SPIR-V files (all 26 baseline system + toon.surface.spv present)"


def tamper_file(src: str, dst: str, mode: str):
    """Create a deterministically tampered copy of src at dst."""
    with open(src, "rb") as f:
        data = bytearray(f.read())
    if mode == "bad_magic":
        if len(data) < 4:
            data = bytearray(b"XXXX")
        else:
            data[0:4] = b"XXXX"
    elif mode == "truncate":
        data = data[:10]
    elif mode == "flip_byte":
        if len(data) < 8:
            raise ValueError("source file too short to flip payload byte")
        idx = len(data) // 2
        if idx < 4:
            idx = len(data) - 1
        data[idx] ^= 0xFF
    else:
        raise ValueError(f"unknown tamper mode: {mode}")
    with open(dst, "wb") as f:
        f.write(data)


def _write_mock_script(path: str, body: str) -> str:
    with open(path, "w", encoding="utf-8") as f:
        f.write("#!/usr/bin/env python3\n" + body)
    os.chmod(path, stat.S_IRUSR | stat.S_IWUSR | stat.S_IXUSR)
    return path


def run_self_test() -> int:
    """Run all 12 deterministic self-test + negative-control assertions in mktemp -d."""
    passed = 0
    total = 12

    def record(idx: int, name: str, ok_cond: bool, detail: str = ""):
        nonlocal passed
        if ok_cond:
            passed += 1
            print(f"  ok ST-{idx:02d}: {name}")
        else:
            print(f"  FAIL ST-{idx:02d}: {name} ({detail})")

    with tempfile.TemporaryDirectory(prefix="wire-probe-selftest.") as tmp:
        # ST-01: AGNP pack/unpack roundtrip & invalid header rejection
        try:
            raw = pack_agnp_frame(AGNP_MAGIC, AGNP_VERSION, 7, b"hello-atrium")
            assert len(raw) == AGNP_HEADER_SIZE + 12
            magic, ver, op, payload = unpack_agnp_frame(raw)
            assert (magic, ver, op, payload) == (AGNP_MAGIC, AGNP_VERSION, 7, b"hello-atrium")
            bad_rejected = 0
            for bad_raw in (
                b"AGN",
                pack_agnp_frame(b"NOPE", 1, 1, b""),
                pack_agnp_frame(AGNP_MAGIC, 2, 1, b""),
                pack_agnp_frame(AGNP_MAGIC, 1, 1, b"x", declared_len=MAX_FRAME_BYTES + 1),
            ):
                try:
                    unpack_agnp_frame(bad_raw)
                except ValueError:
                    bad_rejected += 1
            record(1, "AGNP 12-byte LE pack/unpack roundtrip & invalid header rejection", bad_rejected == 4)
        except Exception as exc:
            record(1, "AGNP 12-byte LE pack/unpack roundtrip & invalid header rejection", False, str(exc))

        # ST-02: AOTA verification, --compare-distinct, & tamper rejection
        valid_aota = os.path.join(tmp, "valid_1036.aota")
        with open(valid_aota, "wb") as f:
            f.write(AOTA_MAGIC + struct.pack("<III", 1, 1, 26) + (b"\x42" * 2048))
        distinct_aota = os.path.join(tmp, "valid_12.aota")
        with open(distinct_aota, "wb") as f:
            f.write(AOTA_MAGIC + struct.pack("<III", 1, 2, 26) + (b"\x99" * 2048))
        identical_aota = os.path.join(tmp, "valid_copy.aota")
        with open(identical_aota, "wb") as f:
            f.write(AOTA_MAGIC + struct.pack("<III", 1, 1, 26) + (b"\x42" * 2048))
        zero_aota = os.path.join(tmp, "zeros.aota")
        with open(zero_aota, "wb") as f:
            f.write(AOTA_MAGIC + (b"\x00" * 2048))
        bad_magic_aota = os.path.join(tmp, "bad_magic.aota")
        tamper_file(valid_aota, bad_magic_aota, "bad_magic")
        short_aota = os.path.join(tmp, "short.aota")
        tamper_file(valid_aota, short_aota, "truncate")

        ok_v, msg_v = verify_aota_file(valid_aota, min_bytes=1024)
        ok_dist, msg_dist = verify_aota_file(valid_aota, min_bytes=1024, compare_distinct=distinct_aota)
        ok_ident, _ = verify_aota_file(valid_aota, min_bytes=1024, compare_distinct=identical_aota)
        ok_same, _ = verify_aota_file(valid_aota, min_bytes=1024, compare_distinct=valid_aota)
        ok_bad2, _ = verify_aota_file(valid_aota, min_bytes=1024, compare_distinct=bad_magic_aota)
        ok_bm, _ = verify_aota_file(bad_magic_aota, min_bytes=1024)
        ok_sh, _ = verify_aota_file(short_aota, min_bytes=1024)
        ok_zr, _ = verify_aota_file(zero_aota, min_bytes=1024)
        record(
            2,
            "AOTA verification, --compare-distinct, & tamper rejection",
            ok_v and ok_dist and (not ok_ident) and (not ok_same) and (not ok_bad2) and (not ok_bm) and (not ok_sh) and (not ok_zr),
            f"v={ok_v}({msg_v}) dist={ok_dist}({msg_dist}) ident={ok_ident} same={ok_same} bad2={ok_bad2} bm={ok_bm} sh={ok_sh} zr={ok_zr}",
        )

        # ST-03: Valid executor positive controls (rapid_eof, rc=1 reject, rc=0 diagnostic reject, 12/12 campaign)
        mock_exec_ok = _write_mock_script(
            os.path.join(tmp, "mock_exec_ok.py"),
            "import sys\ndata = sys.stdin.buffer.read()\nif not data:\n    sys.exit(0)\nsys.stderr.write('invalid wire frame\\n')\nsys.exit(1)\n",
        )
        mock_exec_diag0 = _write_mock_script(
            os.path.join(tmp, "mock_exec_diag0.py"),
            "import sys\ndata = sys.stdin.buffer.read()\nif not data:\n    sys.exit(0)\nsys.stderr.write('wire error: bad magic\\n')\nsys.exit(0)\n",
        )
        ok_e_eof, m_e_eof = probe_executor_hostile(mock_exec_ok, "rapid_eof", timeout=2.0)
        ok_e_bm, m_e_bm = probe_executor_hostile(mock_exec_ok, "bad_magic", timeout=2.0)
        ok_camp, n_camp, t_camp, _ = run_executor_hostile_campaign(mock_exec_ok, timeout=2.0)
        ok_d0, m_d0 = probe_executor_hostile(mock_exec_diag0, "bad_magic", timeout=2.0)
        record(
            3,
            "valid executor positive controls (rapid_eof, rc=1 reject, rc=0 diagnostic close, 12/12 campaign)",
            ok_e_eof and ok_e_bm and ok_camp and n_camp == 12 and t_camp == 12 and ok_d0,
            f"eof={ok_e_eof}({m_e_eof}) bm={ok_e_bm}({m_e_bm}) camp={n_camp}/{t_camp} diag0={ok_d0}({m_d0})",
        )

        # ST-04: Negative controls: SIGABRT, SIGKILL (rc=137), & Rust panic fail probe
        mock_exec_abort = _write_mock_script(
            os.path.join(tmp, "mock_exec_abort.py"),
            "import os, signal\nos.kill(os.getpid(), signal.SIGABRT)\n",
        )
        mock_exec_sigkill137 = _write_mock_script(
            os.path.join(tmp, "mock_exec_sigkill137.py"),
            "import sys\nsys.exit(137)\n",
        )
        mock_exec_panic = _write_mock_script(
            os.path.join(tmp, "mock_exec_panic.py"),
            "import sys\nsys.stderr.write('thread main panicked at wire.rs:42\\n')\nsys.exit(101)\n",
        )
        ok_ab, msg_ab = probe_executor_hostile(mock_exec_abort, "bad_magic", timeout=2.0)
        ok_sk, msg_sk = probe_executor_hostile(mock_exec_sigkill137, "bad_magic", timeout=2.0)
        ok_pa, msg_pa = probe_executor_hostile(mock_exec_panic, "bad_magic", timeout=2.0)
        record(
            4,
            "negative controls: SIGABRT, SIGKILL (rc=137), & Rust panic fail probe",
            (not ok_ab) and ("CRASH_SIGNAL" in msg_ab)
            and (not ok_sk) and ("CRASH_SIGNAL" in msg_sk)
            and (not ok_pa) and ("PANIC_OR_OOM" in msg_pa),
            f"abort=({ok_ab},{msg_ab}) sk137=({ok_sk},{msg_sk}) panic=({ok_pa},{msg_pa})",
        )

        # ST-05: Negative control: hanging executor fails within bounded timeout
        mock_exec_hang = _write_mock_script(
            os.path.join(tmp, "mock_exec_hang.py"),
            "import time\ntime.sleep(30)\n",
        )
        t0 = time.monotonic()
        ok_hg, msg_hg = probe_executor_hostile(mock_exec_hang, "bad_magic", timeout=0.6)
        dt = time.monotonic() - t0
        record(
            5,
            "negative control: hanging executor fails probe within bounded timeout",
            (not ok_hg) and ("HANG" in msg_hg) and (dt < 4.0),
            f"ok={ok_hg} dt={dt:.2f}s msg={msg_hg}",
        )

        # ST-06: Negative controls: /bin/true, /bin/false, rc=2 CLI error, & lying AGNP OKAY ALL FAIL
        true_bin = "/bin/true" if os.access("/bin/true", os.X_OK) else _write_mock_script(
            os.path.join(tmp, "mock_true.py"), "import sys\nsys.exit(0)\n"
        )
        false_bin = "/bin/false" if os.access("/bin/false", os.X_OK) else _write_mock_script(
            os.path.join(tmp, "mock_false.py"), "import sys\nsys.exit(1)\n"
        )
        mock_cli_err = _write_mock_script(
            os.path.join(tmp, "mock_cli_err.py"),
            "import sys\nsys.stderr.write(\"error: unexpected argument '--backend' found\\n\")\nsys.exit(2)\n",
        )
        mock_lying_0 = _write_mock_script(
            os.path.join(tmp, "mock_lying_0.py"),
            "import sys, struct\ndata = sys.stdin.buffer.read()\nif not data:\n    sys.exit(0)\nsys.stdout.buffer.write(struct.pack('<4sHHI', b'AGNP', 1, 1, 4) + b'OKAY')\nsys.exit(0)\n",
        )
        mock_lying_1 = _write_mock_script(
            os.path.join(tmp, "mock_lying_1.py"),
            "import sys, struct\ndata = sys.stdin.buffer.read()\nif not data:\n    sys.exit(0)\nsys.stdout.buffer.write(struct.pack('<4sHHI', b'AGNP', 1, 1, 4) + b'OKAY')\nsys.exit(1)\n",
        )
        ok_t_bm, _ = probe_executor_hostile(true_bin, "bad_magic", timeout=2.0)
        ok_t_camp, n_t_camp, _, _ = run_executor_hostile_campaign(true_bin, timeout=2.0)
        ok_f_eof, _ = probe_executor_hostile(false_bin, "rapid_eof", timeout=2.0)
        ok_f_bm, _ = probe_executor_hostile(false_bin, "bad_magic", timeout=2.0)
        ok_f_camp, n_f_camp, _, _ = run_executor_hostile_campaign(false_bin, timeout=2.0)
        ok_c_eof, _ = probe_executor_hostile(mock_cli_err, "rapid_eof", timeout=2.0)
        ok_c_bm, _ = probe_executor_hostile(mock_cli_err, "bad_magic", timeout=2.0)
        ok_c_camp, n_c_camp, _, _ = run_executor_hostile_campaign(mock_cli_err, timeout=2.0)
        ok_l0_bm, _ = probe_executor_hostile(mock_lying_0, "bad_magic", timeout=2.0)
        ok_l0_camp, _, _, _ = run_executor_hostile_campaign(mock_lying_0, timeout=2.0)
        ok_l1_bm, _ = probe_executor_hostile(mock_lying_1, "bad_magic", timeout=2.0)
        ok_l1_camp, _, _, _ = run_executor_hostile_campaign(mock_lying_1, timeout=2.0)
        record(
            6,
            "negative controls: /bin/true, /bin/false, rc=2 CLI error, & lying AGNP OKAY all fail",
            (not ok_t_bm) and (not ok_t_camp) and (n_t_camp == 1)
            and (not ok_f_eof) and (not ok_f_bm) and (not ok_f_camp) and (n_f_camp == 0)
            and (not ok_c_eof) and (not ok_c_bm) and (not ok_c_camp) and (n_c_camp == 0)
            and (not ok_l0_bm) and (not ok_l0_camp)
            and (not ok_l1_bm) and (not ok_l1_camp),
            f"true=({ok_t_bm},{ok_t_camp},{n_t_camp}) false=({ok_f_eof},{ok_f_bm},{ok_f_camp},{n_f_camp}) "
            f"cli2=({ok_c_eof},{ok_c_bm},{ok_c_camp},{n_c_camp}) lying=({ok_l0_bm},{ok_l0_camp},{ok_l1_bm},{ok_l1_camp})",
        )

        # ST-07: Hostile compiler positive control & negative controls (rc=0, rc=2 CLI error, usage: stderr)
        mock_comp_ok = _write_mock_script(
            os.path.join(tmp, "mock_comp_ok.py"),
            "import sys\nsys.stdin.buffer.read()\nsys.stderr.write('invalid spir-v\\n')\nsys.exit(1)\n",
        )
        mock_comp_rc0 = _write_mock_script(
            os.path.join(tmp, "mock_comp_rc0.py"),
            "import sys\nsys.stdin.buffer.read()\nsys.exit(0)\n",
        )
        mock_comp_rc2 = _write_mock_script(
            os.path.join(tmp, "mock_comp_rc2.py"),
            "import sys\nsys.stderr.write(\"unexpected argument '--stdio'\\n\")\nsys.exit(2)\n",
        )
        mock_comp_usage = _write_mock_script(
            os.path.join(tmp, "mock_comp_usage.py"),
            "import sys\nsys.stderr.write('Usage: atrium-shader-compile [OPTIONS]\\n')\nsys.exit(1)\n",
        )
        ok_co, m_co = probe_compiler_hostile(mock_comp_ok, "random_garbage", timeout=2.0)
        ok_c0, m_c0 = probe_compiler_hostile(mock_comp_rc0, "random_garbage", timeout=2.0)
        ok_c2, m_c2 = probe_compiler_hostile(mock_comp_rc2, "random_garbage", timeout=2.0)
        ok_cu, m_cu = probe_compiler_hostile(mock_comp_usage, "random_garbage", timeout=2.0)
        record(
            7,
            "hostile compiler positive control & negative controls (rc=0, rc=2 CLI error, usage: stderr)",
            ok_co and (not ok_c0) and ("unexpectedly exited 0" in m_c0)
            and (not ok_c2) and ("CLI argument/usage error" in m_c2)
            and (not ok_cu) and ("CLI usage error" in m_cu),
            f"ok=({ok_co},{m_co}) rc0=({ok_c0},{m_c0}) rc2=({ok_c2},{m_c2}) usage=({ok_cu},{m_cu})",
        )

        # ST-08: --sandbox-check positive control & escape-failure negative control
        mock_sb_pass = _write_mock_script(
            os.path.join(tmp, "mock_sb_pass.py"),
            "import sys\nsys.exit(0 if '--sandbox-check' in sys.argv else 2)\n",
        )
        mock_sb_fail = _write_mock_script(
            os.path.join(tmp, "mock_sb_fail.py"),
            "import sys\nsys.stderr.write('escape succeeded\\n')\nsys.exit(1)\n",
        )
        ok_sp, msg_sp = probe_sandbox_check(mock_sb_pass, "/etc/passwd", timeout=2.0)
        ok_sf, msg_sf = probe_sandbox_check(mock_sb_fail, "/etc/passwd", timeout=2.0)
        record(
            8,
            "sandbox-check positive control & escape-failure negative control",
            ok_sp and (not ok_sf),
            f"pass=({ok_sp},{msg_sp}) fail=({ok_sf},{msg_sf})",
        )

        # ST-09: probe_executor_aot positive & negative controls (incl. rc=2 CLI error)
        mock_aot_ok = _write_mock_script(
            os.path.join(tmp, "mock_aot_ok.py"),
            "import sys\nsys.exit(0)\n",
        )
        mock_aot_rej = _write_mock_script(
            os.path.join(tmp, "mock_aot_rej.py"),
            "import sys\nsys.stderr.write('corrupt AOTA archive\\n')\nsys.exit(1)\n",
        )
        mock_aot_rc2 = _write_mock_script(
            os.path.join(tmp, "mock_aot_rc2.py"),
            "import sys\nsys.stderr.write(\"unexpected argument '--aot'\\n\")\nsys.exit(2)\n",
        )
        ok_a_load, _ = probe_executor_aot(mock_aot_ok, valid_aota, expect_fail=False, timeout=2.0)
        ok_a_rej, _ = probe_executor_aot(mock_aot_rej, bad_magic_aota, expect_fail=True, timeout=2.0)
        ok_a_acc, _ = probe_executor_aot(mock_aot_ok, bad_magic_aota, expect_fail=True, timeout=2.0)
        ok_a_cli2, _ = probe_executor_aot(mock_aot_rc2, bad_magic_aota, expect_fail=True, timeout=2.0)
        record(
            9,
            "probe_executor_aot positive & negative controls (incl. rc=2 CLI error)",
            ok_a_load and ok_a_rej and (not ok_a_acc) and (not ok_a_cli2),
            f"load={ok_a_load} rej={ok_a_rej} silent_acc={ok_a_acc} cli2={ok_a_cli2}",
        )

        # ST-10: probe_executor_with_fd4 positive & negative controls (0700, no fd4, 0777, /bin/true, /bin/false, rc=2, crash-on-0777)
        mock_fd4_ok = _write_mock_script(
            os.path.join(tmp, "mock_fd4_ok.py"),
            "import os, stat, sys\n"
            "data = sys.stdin.buffer.read()\n"
            "fd_s = os.environ.get('ATRIUM_GPU_NATIVE_CACHE_FD')\n"
            "if fd_s is not None:\n"
            "    st = os.fstat(int(fd_s))\n"
            "    if not stat.S_ISDIR(st.st_mode):\n"
            "        sys.exit(1)\n"
            "    if st.st_mode & 0o002:\n"
            "        sys.stderr.write('rejecting world-writable cache dirfd\\n')\n"
            "        sys.exit(1)\n"
            "if not data:\n"
            "    sys.exit(0)\n"
            "sys.stderr.write('bad wire frame\\n')\n"
            "sys.exit(1)\n",
        )
        mock_fd4_crash_ww = _write_mock_script(
            os.path.join(tmp, "mock_fd4_crash_ww.py"),
            "import os, signal, sys\n"
            "fd_s = os.environ.get('ATRIUM_GPU_NATIVE_CACHE_FD')\n"
            "if fd_s is not None and (os.fstat(int(fd_s)).st_mode & 0o002):\n"
            "    os.kill(os.getpid(), signal.SIGABRT)\n"
            "data = sys.stdin.buffer.read()\n"
            "sys.exit(0 if not data else 1)\n",
        )
        fd4_dir = os.path.join(tmp, "fd4_cache")
        ok_fd4_good, m_fd4_good = probe_executor_with_fd4(mock_fd4_ok, fd4_dir, timeout=2.0)
        ok_fd4_true, _ = probe_executor_with_fd4(true_bin, fd4_dir, timeout=2.0)
        ok_fd4_false, _ = probe_executor_with_fd4(false_bin, fd4_dir, timeout=2.0)
        ok_fd4_cli2, _ = probe_executor_with_fd4(mock_cli_err, fd4_dir, timeout=2.0)
        ok_fd4_crash, _ = probe_executor_with_fd4(mock_fd4_crash_ww, fd4_dir, timeout=2.0)
        record(
            10,
            "probe_executor_with_fd4 positive & negative controls (0700, no-fd4, 0777, /bin/true, /bin/false, rc=2, crash)",
            ok_fd4_good and (not ok_fd4_true) and (not ok_fd4_false) and (not ok_fd4_cli2) and (not ok_fd4_crash),
            f"good=({ok_fd4_good},{m_fd4_good}) true={ok_fd4_true} false={ok_fd4_false} cli2={ok_fd4_cli2} crash={ok_fd4_crash}",
        )

        # ST-11: check_spv_directory positive control & broken .spv symlink / bad magic / unaligned negative controls
        spv_ok_dir = os.path.join(tmp, "spv_ok")
        os.mkdir(spv_ok_dir)
        valid_spv_bytes = SPIRV_MAGIC_LE + struct.pack("<IIII", 0x00010500, 0, 1, 0)
        for name in BASELINE_SPV_FILES:
            with open(os.path.join(spv_ok_dir, name), "wb") as f:
                f.write(valid_spv_bytes)
        ok_spv_good, m_spv_good = check_spv_directory(spv_ok_dir, 27)

        dangling = os.path.join(spv_ok_dir, "dangling.spv")
        os.symlink("/nonexistent/atrium/missing.spv", dangling)
        ok_spv_sym, m_spv_sym = check_spv_directory(spv_ok_dir, 27)
        os.unlink(dangling)

        bad_spv = os.path.join(spv_ok_dir, "extra_bad.spv")
        with open(bad_spv, "wb") as f:
            f.write(b"NOPE" + (b"\x00" * 16))
        ok_spv_mag, _ = check_spv_directory(spv_ok_dir, 27)
        os.unlink(bad_spv)

        unaligned_spv = os.path.join(spv_ok_dir, "extra_unaligned.spv")
        with open(unaligned_spv, "wb") as f:
            f.write(valid_spv_bytes + b"\x00")
        ok_spv_aln, _ = check_spv_directory(spv_ok_dir, 27)
        os.unlink(unaligned_spv)

        record(
            11,
            "check_spv_directory positive control & broken symlink / bad magic / unaligned negative controls",
            ok_spv_good and (not ok_spv_sym) and ("broken .spv symlink" in m_spv_sym) and (not ok_spv_mag) and (not ok_spv_aln),
            f"good=({ok_spv_good},{m_spv_good}) sym=({ok_spv_sym},{m_spv_sym}) mag={ok_spv_mag} aln={ok_spv_aln}",
        )

        # ST-12: Campaign ordering & removed dead-flag CLI enforcement
        def _invoke_exit_code(argv_list):
            buf = io.StringIO()
            with contextlib.redirect_stderr(buf), contextlib.redirect_stdout(buf):
                try:
                    return main(argv_list)
                except SystemExit as exc:
                    return exc.code if isinstance(exc.code, int) else 1

        rc_dead1 = _invoke_exit_code(["--verify-aota", "--file", valid_aota, "--expect-target", "gfx1036"])
        rc_dead2 = _invoke_exit_code(["--verify-aota", "--file", valid_aota, "--min-entries", "26"])
        rc_scope = _invoke_exit_code(["--check-spv-dir", "--dir", spv_ok_dir, "--compare-distinct", valid_aota])
        record(
            12,
            "campaign ordering (rapid_eof first, 12 cases) & removed dead-flag / flag-scoping exit 2",
            EXECUTOR_HOSTILE_CASES[0] == "rapid_eof"
            and len(EXECUTOR_HOSTILE_CASES) == 12
            and rc_dead1 == 2
            and rc_dead2 == 2
            and rc_scope == 2,
            f"first={EXECUTOR_HOSTILE_CASES[0]} len={len(EXECUTOR_HOSTILE_CASES)} dead1={rc_dead1} dead2={rc_dead2} scope={rc_scope}",
        )

    print(f"wire_probe self-test: {passed}/{total} passed")
    return 0 if passed == total else 1


def main(argv) -> int:
    parser = argparse.ArgumentParser(description="Atrium Stage 1 opaque-box wire/CLI prober")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--self-test", action="store_true", help="Run 12 deterministic self-tests")
    mode.add_argument("--verify-aota", action="store_true", help="Verify AOTA archive header/size bounds")
    mode.add_argument("--probe-executor-hostile", action="store_true", help="Run one hostile wire case on executor")
    mode.add_argument("--probe-compiler-hostile", action="store_true", help="Run one hostile stdin case on compiler")
    mode.add_argument("--probe-sandbox-check", action="store_true", help="Run --sandbox-check on compiler")
    mode.add_argument("--probe-executor-aot", action="store_true", help="Test executor --aot load/reject")
    mode.add_argument("--probe-executor-with-fd4", action="store_true", help="Test executor cache dirfd fd 4 adoption")
    mode.add_argument("--campaign", choices=["executor-hostile", "compiler-hostile"], help="Run full hostile campaign")
    mode.add_argument("--check-spv-dir", action="store_true", help="Verify .spv count and LE SPIR-V magic")
    mode.add_argument("--tamper-file", action="store_true", help="Deterministically corrupt a file copy")

    parser.add_argument("--bin", help="Path to target binary")
    parser.add_argument("--case", help="Hostile test case name")
    parser.add_argument("--file", help="AOTA file path")
    parser.add_argument(
        "--compare-distinct",
        help="Optional second AOTA file for --verify-aota; both must be valid and byte-distinct (different SHA-256)",
    )
    parser.add_argument("--aot", help="Optional --aot archive path")
    parser.add_argument("--path", help="Target path for --sandbox-check")
    parser.add_argument("--cache-dir", help="Cache directory for --probe-executor-with-fd4")
    parser.add_argument("--dir", help="Directory for --check-spv-dir")
    parser.add_argument("--src", help="Source file for --tamper-file")
    parser.add_argument("--dst", help="Destination file for --tamper-file")
    parser.add_argument("--mode", choices=["bad_magic", "truncate", "flip_byte"], help="Tamper mode")
    parser.add_argument("--min-bytes", type=int, default=1024, help="Minimum plausible AOTA byte length")
    parser.add_argument("--expect-count", type=int, default=27, help="Expected .spv count")
    parser.add_argument("--expect-fail", type=int, choices=[0, 1], default=0, help="Expect non-zero exit")
    parser.add_argument("--timeout", type=float, default=5.0, help="Subprocess timeout in seconds")

    args = parser.parse_args(argv)

    if args.compare_distinct is not None and not args.verify_aota:
        parser.error("--compare-distinct is only valid with --verify-aota")

    if args.self_test:
        return run_self_test()

    if args.verify_aota:
        if not args.file:
            parser.error("--verify-aota requires --file")
        ok_res, msg = verify_aota_file(
            args.file,
            min_bytes=args.min_bytes,
            compare_distinct=args.compare_distinct,
        )
        print(f"{'ok' if ok_res else 'FAIL'}: {msg}")
        return 0 if ok_res else 1

    if args.probe_executor_hostile:
        if not args.bin or not args.case:
            parser.error("--probe-executor-hostile requires --bin and --case")
        ok_res, msg = probe_executor_hostile(args.bin, args.case, aot_path=args.aot, timeout=args.timeout)
        print(f"{'ok' if ok_res else 'FAIL'}: {msg}")
        return 0 if ok_res else 1

    if args.probe_compiler_hostile:
        if not args.bin or not args.case:
            parser.error("--probe-compiler-hostile requires --bin and --case")
        ok_res, msg = probe_compiler_hostile(args.bin, args.case, timeout=args.timeout)
        print(f"{'ok' if ok_res else 'FAIL'}: {msg}")
        return 0 if ok_res else 1

    if args.probe_sandbox_check:
        if not args.bin or not args.path:
            parser.error("--probe-sandbox-check requires --bin and --path")
        ok_res, msg = probe_sandbox_check(args.bin, args.path, timeout=args.timeout)
        print(f"{'ok' if ok_res else 'FAIL'}: {msg}")
        return 0 if ok_res else 1

    if args.probe_executor_aot:
        if not args.bin or not args.aot:
            parser.error("--probe-executor-aot requires --bin and --aot")
        ok_res, msg = probe_executor_aot(args.bin, args.aot, bool(args.expect_fail), timeout=args.timeout)
        print(f"{'ok' if ok_res else 'FAIL'}: {msg}")
        return 0 if ok_res else 1

    if args.probe_executor_with_fd4:
        if not args.bin or not args.cache_dir:
            parser.error("--probe-executor-with-fd4 requires --bin and --cache-dir")
        ok_res, msg = probe_executor_with_fd4(args.bin, args.cache_dir, timeout=args.timeout)
        print(f"{'ok' if ok_res else 'FAIL'}: {msg}")
        return 0 if ok_res else 1

    if args.check_spv_dir:
        if not args.dir:
            parser.error("--check-spv-dir requires --dir")
        ok_res, msg = check_spv_directory(args.dir, args.expect_count)
        print(f"{'ok' if ok_res else 'FAIL'}: {msg}")
        return 0 if ok_res else 1

    if args.tamper_file:
        if not args.src or not args.dst or not args.mode:
            parser.error("--tamper-file requires --src, --dst, and --mode")
        tamper_file(args.src, args.dst, args.mode)
        print(f"ok: tampered {args.src} -> {args.dst} ({args.mode})")
        return 0

    if args.campaign == "executor-hostile":
        if not args.bin:
            parser.error("--campaign executor-hostile requires --bin")
        all_ok, passed, total, results = run_executor_hostile_campaign(
            args.bin, aot_path=args.aot, timeout=args.timeout
        )
        for _case, ok_res, msg in results:
            print(f"  {'ok' if ok_res else 'FAIL'} {msg}")
        if not all_ok and len(results) == 1:
            print("  FAIL liveness precondition (rapid_eof) failed — aborting remaining hostile cases")
        print(f"executor-hostile campaign: {passed}/{total} passed")
        return 0 if all_ok else 1

    if args.campaign == "compiler-hostile":
        if not args.bin:
            parser.error("--campaign compiler-hostile requires --bin")
        passed = 0
        total = len(COMPILER_HOSTILE_CASES) + 2
        for case_name in COMPILER_HOSTILE_CASES:
            ok_res, msg = probe_compiler_hostile(args.bin, case_name, timeout=args.timeout)
            print(f"  {'ok' if ok_res else 'FAIL'} {msg}")
            if ok_res:
                passed += 1
        ok_p, msg_p = probe_sandbox_check(args.bin, "/etc/passwd", timeout=args.timeout)
        print(f"  {'ok' if ok_p else 'FAIL'} {msg_p}")
        if ok_p:
            passed += 1
        with tempfile.TemporaryDirectory(prefix="stage1-e2e-sb.") as tmp:
            secret = os.path.join(tmp, "secret.txt")
            with open(secret, "w", encoding="utf-8") as f:
                f.write("atrium-sandbox-canary\n")
            os.chmod(secret, 0o600)
            ok_s, msg_s = probe_sandbox_check(args.bin, secret, timeout=args.timeout)
            print(f"  {'ok' if ok_s else 'FAIL'} {msg_s}")
            if ok_s:
                passed += 1
        print(f"compiler-hostile campaign: {passed}/{total} passed")
        return 0 if passed == total else 1

    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
