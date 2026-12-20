#!/usr/bin/env python3
"""Run Vinculum B5 jailed audio + two-radio Rootcanal handoff gates in a
disposable FreeBSD 16 arm64 HVF Vaahana VM.
"""
import fcntl
import json
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts/lib"))
from vaahana_env import resolve_vaahana_bin, resolve_vaahana_uefi

HOME = Path.home()
VAAHANA = resolve_vaahana_bin(ROOT)
UEFI = resolve_vaahana_uefi(
    "vaahana-uefi.fd",
    atrium_root=ROOT,
    env_vars=("VAAHANA_UEFI", "VAAHANA_UEFI_ARM64"),
    vaahana_bin=VAAHANA,
)
BASE_RAW = Path(os.environ.get("BASE_RAW", HOME / "atrium-vm/vaahana-arm64/base.raw"))
LOCK_PATH = Path(os.environ.get("VAAHANA_LOCK", "/private/tmp/vaahana-mac-heavy.lock"))
SSH_KEY = HOME / ".ssh/fresco_bsd_ed25519"
SSH_PORT = int(os.environ.get("VM_SSH_PORT", "2252"))
VENV = Path(os.environ.get("VINCULUM_VENV", HOME / ".cache/vinculum-venv"))


def pick_rootcanal_port(start):
    for port in range(start, start + 200, 10):
        sockets = []
        ok = True
        for p in (port - 1, port, port + 1, port + 2):
            s = socket.socket()
            try:
                s.bind(("127.0.0.1", p))
                sockets.append(s)
            except OSError:
                ok = False
                break
        for s in sockets:
            s.close()
        if ok:
            return port
    raise RuntimeError(f"no free 4-port rootcanal block near {start}")


def find_ffmpeg():
    if "FFMPEG" in os.environ:
        return os.environ["FFMPEG"]
    py = VENV / "bin/python"
    out = subprocess.check_output(
        [str(py), "-c", "import imageio_ffmpeg; print(imageio_ffmpeg.get_ffmpeg_exe())"],
        text=True,
    ).strip()
    if out and Path(out).is_file():
        return out
    return "ffmpeg"


def load_test_exe(json_path, target_name, kind_want):
    for line in Path(json_path).read_text().splitlines():
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if msg.get("reason") != "compiler-artifact":
            continue
        tgt = msg.get("target", {})
        kinds = tgt.get("kind", [])
        if tgt.get("name") == target_name and msg.get("profile", {}).get("test") and kind_want in kinds:
            exe = msg.get("executable")
            if exe:
                return Path(exe)
    raise RuntimeError(f"missing test executable ({target_name}, {kind_want}) in {json_path}")


class SerialReader:
    def __init__(self, proc, logf):
        self.proc = proc
        self.logf = logf
        self.buf = bytearray()
        self.cond = threading.Condition()
        self.eof = False
        threading.Thread(target=self._run, daemon=True).start()

    def _run(self):
        fd = self.proc.stdout.fileno()
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                with self.cond:
                    self.eof = True
                    self.cond.notify_all()
                return
            self.logf.write(chunk)
            self.logf.flush()
            with self.cond:
                self.buf.extend(chunk)
                self.cond.notify_all()

    def wait_for(self, pattern, timeout_s, start_pos=0):
        rx = re.compile(pattern)
        deadline = time.monotonic() + timeout_s
        with self.cond:
            while True:
                m = rx.search(self.buf, start_pos)
                if m:
                    return m.end()
                if self.eof:
                    raise RuntimeError(f"vaahana EOF waiting for {pattern!r}")
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise TimeoutError(f"serial timeout waiting for {pattern!r}")
                self.cond.wait(timeout=min(rem, 1.0))

    def pos(self):
        with self.cond:
            return len(self.buf)


def send_serial(proc, reader, line, marker, timeout_s=120):
    p0 = reader.pos()
    full = f"{line}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i + 16])
        proc.stdin.flush()
        time.sleep(0.01)
    reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)


def provision_serial(vm_raw, log_path):
    pubkey = SSH_KEY.with_suffix(".pub").read_text().strip()
    cmd = [str(VAAHANA), "run", "--kernel", str(UEFI), "--smp", "4", "--mem", "4G", "--disk", str(vm_raw)]
    with open(log_path, "wb") as logf:
        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        try:
            r = SerialReader(proc, logf)
            p = r.wait_for(rb"login:", 600)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            r.wait_for(rb"root@.*#", 60, start_pos=p)
            cmds = [
                "sysrc sshd_enable=YES",
                "mkdir -p /root/.ssh && chmod 700 /root/.ssh",
                f"printf '%s\\n' '{pubkey}' > /root/.ssh/authorized_keys && chmod 600 /root/.ssh/authorized_keys",
                "grep -q '^PermitRootLogin prohibit-password' /etc/ssh/sshd_config || printf '\\nPermitRootLogin prohibit-password\\nPubkeyAuthentication yes\\n' >> /etc/ssh/sshd_config",
                "grep -q '^kern.racct.enable' /boot/loader.conf || echo 'kern.racct.enable=1' >> /boot/loader.conf",
                "service sshd keygen",
            ]
            for idx, line in enumerate(cmds):
                send_serial(proc, r, line, f"P{idx}", 120)
            proc.stdin.write(b"sync; shutdown -p now\r")
            proc.stdin.flush()
            rc = proc.wait(timeout=180)
            if rc != 0:
                raise RuntimeError(f"serial provision vaahana exited with {rc}")
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()


def ssh_cmd(ssh_wrap, cmd, check=True, timeout=120):
    res = subprocess.run([str(ssh_wrap), cmd], check=False, text=True, capture_output=True, timeout=timeout)
    if check and res.returncode != 0:
        if res.stdout:
            print(f"[ssh stdout]\n{res.stdout}", flush=True)
        if res.stderr:
            print(f"[ssh stderr]\n{res.stderr}", file=sys.stderr, flush=True)
        raise subprocess.CalledProcessError(res.returncode, res.args, res.stdout, res.stderr)
    return res


def scp_files(files, remote_dir):
    cmd = [
        "scp",
        "-i", str(SSH_KEY),
        "-o", "StrictHostKeyChecking=no",
        "-o", "UserKnownHostsFile=/dev/null",
        "-o", "LogLevel=ERROR",
        "-P", str(SSH_PORT),
        *[str(f) for f in files],
        f"root@localhost:{remote_dir}/",
    ]
    subprocess.run(cmd, check=True)


def scp_file(src, remote_file):
    cmd = [
        "scp",
        "-i", str(SSH_KEY),
        "-o", "StrictHostKeyChecking=no",
        "-o", "UserKnownHostsFile=/dev/null",
        "-o", "LogLevel=ERROR",
        "-P", str(SSH_PORT),
        str(src),
        f"root@localhost:{remote_file}",
    ]
    subprocess.run(cmd, check=True)


def build_and_stage_tests(stage_dir):
    v_dir = ROOT / "vinculum"
    vaa_dir = ROOT / "vinculum-atrium-audio"
    ch_dir = ROOT / "choragus"
    v_json = stage_dir / "vinculum-tests.json"
    va_json = stage_dir / "vinculum-audio-tests.json"
    vaa_json = stage_dir / "vinculum-atrium-audio-tests.json"
    ch_json = stage_dir / "choragus-tests.json"

    with open(v_json, "w") as f:
        subprocess.run(
            ["cargo", "test", "--offline", "--locked", "--no-run", "--target", "aarch64-unknown-freebsd",
             "-p", "vinculum-hci", "--test", "controller_listener",
             "-p", "vinculumd", "--features", "atrium", "--bin", "vinculumd",
             "--message-format=json-render-diagnostics"],
            cwd=v_dir, stdout=f, check=True,
        )
    with open(va_json, "w") as f:
        subprocess.run(
            ["cargo", "test", "--offline", "--locked", "--no-run", "--target", "aarch64-unknown-freebsd",
             "-p", "vinculum-audio", "--message-format=json-render-diagnostics"],
            cwd=v_dir, stdout=f, check=True,
        )
    with open(vaa_json, "w") as f:
        subprocess.run(
            ["cargo", "test", "--offline", "--locked", "--no-run", "--target", "aarch64-unknown-freebsd",
             "--message-format=json-render-diagnostics"],
            cwd=vaa_dir, stdout=f, check=True,
        )
    with open(ch_json, "w") as f:
        subprocess.run(
            ["cargo", "test", "--offline", "--locked", "--no-run", "--target", "aarch64-unknown-freebsd",
             "--test", "e2e", "--message-format=json-render-diagnostics"],
            cwd=ch_dir, stdout=f, check=True,
        )

    mapping = {
        "controller_listener_test": load_test_exe(v_json, "controller_listener", "test"),
        "vinculumd_test": load_test_exe(v_json, "vinculumd", "bin"),
        "vinculum_audio_test": load_test_exe(va_json, "vinculum_audio", "lib"),
        "vinculum_atrium_audio_lib_test": load_test_exe(vaa_json, "vinculum_atrium_audio", "lib"),
        "vinculum_atrium_audio_bin_test": load_test_exe(vaa_json, "vinculum-audio", "bin"),
        "choragus_e2e_test": load_test_exe(ch_json, "e2e", "test"),
    }
    strip = Path("/opt/homebrew/opt/llvm/bin/llvm-strip")
    staged = {}
    for name, src in mapping.items():
        dst = stage_dir / name
        shutil.copy2(src, dst)
        if strip.is_file():
            subprocess.run([str(strip), "--strip-debug", str(dst)], check=True)
        staged[name] = dst
    v_dbg_hci = v_dir / "target/aarch64-unknown-freebsd/debug/vinculum-hci"
    hci_dbg = stage_dir / "vinculum-hci-dbg"
    shutil.copy2(v_dbg_hci, hci_dbg)
    if strip.is_file():
        subprocess.run([str(strip), "--strip-debug", str(hci_dbg)], check=True)
    staged["vinculum-hci-dbg"] = hci_dbg
    return staged


def stop_proc(proc):
    if proc.poll() is not None:
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.wait()


def start_rootcanal(port, log_path):
    py = VENV / "bin/python"
    logf = open(log_path, "wb")
    proc = subprocess.Popen(
        [
            str(py), "-m", "rootcanal",
            "--hci_port", str(port),
            "--link_port", str(port + 1),
            "--link_ble_port", str(port + 2),
            "--test_port", str(port - 1),
        ],
        stdout=logf,
        stderr=subprocess.STDOUT,
        start_new_session=True,
    )
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.5):
                return proc, logf
        except OSError:
            if proc.poll() is not None:
                raise RuntimeError(f"rootcanal exited early ({log_path})")
            time.sleep(0.1)
    stop_proc(proc)
    raise TimeoutError(f"rootcanal port {port} did not open")


def start_ssh_tunnel(forwards, log_path):
    cmd = [
        "ssh", "-N", "-T",
        "-i", str(SSH_KEY),
        "-o", "StrictHostKeyChecking=no",
        "-o", "UserKnownHostsFile=/dev/null",
        "-o", "LogLevel=ERROR",
        "-o", "ExitOnForwardFailure=yes",
        "-p", str(SSH_PORT),
    ]
    for gport, hport in forwards:
        cmd.extend(["-R", f"127.0.0.1:{gport}:127.0.0.1:{hport}"])
    cmd.append("root@localhost")
    logf = open(log_path, "wb")
    proc = subprocess.Popen(cmd, stdout=logf, stderr=subprocess.STDOUT, start_new_session=True)
    time.sleep(1.0)
    if proc.poll() is not None:
        raise RuntimeError(f"ssh -R tunnel exited ({log_path})")
    return proc, logf


def main():
    assert VAAHANA.is_file(), f"missing {VAAHANA}"
    assert UEFI.is_file(), f"missing {UEFI}"
    assert BASE_RAW.is_file(), f"missing {BASE_RAW}"
    assert SSH_KEY.is_file(), f"missing {SSH_KEY}"
    ffmpeg = find_ffmpeg()

    run_dir = Path(tempfile.mkdtemp(prefix="w10-vinculum-b5-", dir=HOME / "atrium-vm"))
    evidence = Path(tempfile.mkdtemp(prefix="w10-vinculum-b5-evidence-", dir=HOME / "atrium-vm"))
    vm_raw = run_dir / "vm.raw"
    ctl_sock = run_dir / "ctl.sock"
    ssh_wrap = evidence / "vssh"
    ssh_wrap.write_text(
        f"#!/bin/sh\nexec ssh -i {SSH_KEY} -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null "
        f"-o LogLevel=ERROR -o ConnectTimeout=30 -o ServerAliveInterval=3 -o ServerAliveCountMax=2 "
        f"-p {SSH_PORT} root@localhost \"$@\"\n"
    )
    ssh_wrap.chmod(0o755)

    v_rel = ROOT / "vinculum/target/aarch64-unknown-freebsd/release"
    v_dbg = ROOT / "vinculum/target/aarch64-unknown-freebsd/debug"
    vaa_rel = ROOT / "vinculum-atrium-audio/target/aarch64-unknown-freebsd/release"
    lyra_rel = ROOT / "lyra/target/aarch64-unknown-freebsd/release"
    ch_rel = ROOT / "choragus/target/aarch64-unknown-freebsd/release"
    pc_rel = ROOT / "portcullis/target/aarch64-unknown-freebsd/release"

    stage_dir = evidence / "staged-tests"
    stage_dir.mkdir(parents=True, exist_ok=True)
    staged_tests = build_and_stage_tests(stage_dir)

    lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
    fcntl.flock(lock_fd, fcntl.LOCK_EX)
    vm_proc = None
    aux_procs = []
    aux_logs = []
    try:
        subprocess.run(["cp", "-c", str(BASE_RAW), str(vm_raw)], check=True)
        print(f"=== Provisioning disposable VM in {run_dir} (SSH port {SSH_PORT}) ===", flush=True)
        provision_serial(vm_raw, evidence / "firstboot.log")

        vm_log = open(evidence / "vaahana.log", "wb")
        aux_logs.append(vm_log)
        vm_proc = subprocess.Popen(
            [
                str(VAAHANA), "run",
                "--kernel", str(UEFI),
                "--smp", "4",
                "--mem", "4G",
                "--disk", str(vm_raw),
                "--hostfwd", f"{SSH_PORT}:22",
                "--control", str(ctl_sock),
            ],
            stdin=subprocess.DEVNULL,
            stdout=vm_log,
            stderr=subprocess.STDOUT,
        )
        deadline = time.monotonic() + 180
        while time.monotonic() < deadline:
            if vm_proc.poll() is not None:
                raise RuntimeError("vaahana exited during boot")
            if ssh_cmd(ssh_wrap, "true", check=False).returncode == 0:
                break
            time.sleep(2)
        else:
            raise TimeoutError("SSH did not come up")

        print("=== Installing jaild/bootstrap/devfs rulesets on guest ===", flush=True)
        ssh_cmd(ssh_wrap, "mkdir -p /usr/local/bin /usr/local/etc/atrium /etc/atrium /var/log/atrium /root/b5-check /root/two-radio-check")
        scp_files([pc_rel / "atrium-jaild", pc_rel / "atrium-portcullisd-bootstrap"], "/usr/local/bin")
        scp_files([ROOT / "etc/atrium.devfs.rules"], "/usr/local/etc/atrium")
        ssh_cmd(ssh_wrap, (
            "mv /usr/local/etc/atrium/atrium.devfs.rules /usr/local/etc/atrium/devfs.rules && "
            "chmod 644 /usr/local/etc/atrium/devfs.rules && "
            "chmod 755 /usr/local/bin/atrium-jaild /usr/local/bin/atrium-portcullisd-bootstrap && "
            "sysrc -q devfs_rulesets='/etc/defaults/devfs.rules /etc/devfs.rules /usr/local/etc/atrium/devfs.rules' >/dev/null && "
            "sysrc -q devfs_load_rulesets=NO >/dev/null && "
            "sh -c '. /etc/rc.subr; load_rc_config devfs; devfs_init_rulesets' && "
            "for id in 20 21 22 24 25 33; do [ -n \"$(devfs rule -s $id show)\" ] || exit 1; done"
        ))

        print("=== Phase A: B5 jailed audio gate (vinculum-a2dp-jailed-check.sh) ===", flush=True)
        scp_files([
            v_rel / "vinculumd",
            v_rel / "vinculum-hci",
            v_rel / "vinculum-ctl",
            vaa_rel / "vinculum-audio",
            lyra_rel / "lyrad",
            lyra_rel / "lyra-play",
            ch_rel / "choragusd",
            ROOT / "lyra/etc/services.d/35-atrium-lyrad.toml",
            ROOT / "choragus/etc/services.d/36-atrium-choragusd.toml",
            ROOT / "vinculum/etc/services.d/46-atrium-vinculumd.toml",
            ROOT / "vinculum/etc/services.d/47-atrium-vinculum-audio.toml",
            ROOT / "etc/jaild.policy.toml",
            ROOT / "vinculum/harness/b5_guest.sh",
        ], "/root/b5-check")

        rc_b5_port = pick_rootcanal_port(16410)
        rc_b5, rc_b5_log = start_rootcanal(rc_b5_port, evidence / "rootcanal-b5.log")
        aux_procs.append(rc_b5)
        aux_logs.append(rc_b5_log)
        tun_b5, tun_b5_log = start_ssh_tunnel([(16410, rc_b5_port)], evidence / "tunnel-b5.log")
        aux_procs.append(tun_b5)
        aux_logs.append(tun_b5_log)

        ssh_cmd(ssh_wrap, "cd /root/b5-check && B5_HCI_PORT=16410 sh b5_guest.sh")
        env_a = os.environ.copy()
        env_a.update({
            "B5_SSH": str(ssh_wrap),
            "B5_HCI": f"tcp-client:127.0.0.1:{rc_b5_port}",
            "B5_RESULTS": str(evidence / "b5-results"),
            "FFMPEG": ffmpeg,
            "VINCULUM_VENV": str(VENV),
        })
        subprocess.run(["sh", str(ROOT / "scripts/vinculum-a2dp-jailed-check.sh")], env=env_a, check=True, timeout=300)
        print("Phase A PASSED.", flush=True)

        # Collect Phase A guest logs before cleaning up for Phase B.
        for glog in ("/var/log/atrium/atrium-vinculum-audio.log", "/var/log/atrium/atrium-choragusd.log", "/var/log/atrium/atrium-vinculumd.log", "/root/b5-check/hci.log", "/root/b5-check/services.log"):
            res = ssh_cmd(ssh_wrap, f"cat {glog} 2>/dev/null || true", check=False)
            (evidence / f"phaseA-{Path(glog).name}").write_text(res.stdout)

        # Clean teardown of Phase A jails and processes.
        stop_proc(tun_b5)
        stop_proc(rc_b5)
        ssh_cmd(ssh_wrap, (
            "pkill -f atrium-portcullisd-bootstrap || true; "
            "pkill -f atrium-jaild || true; "
            "pkill -f vinculum-hci || true; "
            "sleep 1; "
            "for j in $(jls -q name 2>/dev/null); do jail -r \"$j\" 2>/dev/null || true; done; "
            "for m in $(mount -p | awk '$2 ~ /^\\/var\\/lib\\/atrium\\// {print $2}' | sort -r); do umount -f \"$m\" 2>/dev/null || true; done; "
            "rm -rf /atrium /var/db/vinculum /var/db/choragus /var/db/atrium/b5player /var/lib/atrium /var/run/atrium /var/log/atrium /root/b5-check"
        ))

        print("=== Phase B: Two-radio Rootcanal handoff + FreeBSD host-parity test suites ===", flush=True)
        scp_files([
            v_rel / "vinculumd",
            v_rel / "vinculum-hci",
            v_rel / "vinculum-ctl",
            v_rel / "examples/inherited_driver",
            ROOT / "vinculum/etc/services.d/46-atrium-vinculumd.toml",
            ROOT / "etc/jaild.policy.toml",
            ROOT / "vinculum/harness/two_radio_guest.sh",
        ], "/root/two-radio-check")
        # Stage cross-built FreeBSD test binaries and match CARGO_BIN_EXE_vinculum-hci.
        ssh_cmd(ssh_wrap, f"mkdir -p {v_dbg}")
        scp_file(staged_tests["vinculum-hci-dbg"], f"{v_dbg}/vinculum-hci")
        ssh_cmd(ssh_wrap, f"chmod 755 {v_dbg}/vinculum-hci")
        for dst_name in (
            "controller_listener_test",
            "vinculumd_test",
            "vinculum_audio_test",
            "vinculum_atrium_audio_lib_test",
            "vinculum_atrium_audio_bin_test",
            "choragus_e2e_test",
        ):
            scp_file(staged_tests[dst_name], f"/root/two-radio-check/{dst_name}")
            ssh_cmd(ssh_wrap, f"chmod 755 /root/two-radio-check/{dst_name}")

        rc_alpha_port = pick_rootcanal_port(16420)
        rc_alpha, rc_alpha_log = start_rootcanal(rc_alpha_port, evidence / "rootcanal-alpha.log")
        aux_procs.append(rc_alpha)
        aux_logs.append(rc_alpha_log)
        rc_beta_port = pick_rootcanal_port(rc_alpha_port + 10)
        rc_beta, rc_beta_log = start_rootcanal(rc_beta_port, evidence / "rootcanal-beta.log")
        aux_procs.append(rc_beta)
        aux_logs.append(rc_beta_log)
        tun_two, tun_two_log = start_ssh_tunnel(
            [(16420, rc_alpha_port), (16440, rc_beta_port)],
            evidence / "tunnel-two-radio.log",
        )
        aux_procs.append(tun_two)
        aux_logs.append(tun_two_log)

        ssh_cmd(ssh_wrap, "cd /root/two-radio-check && B5_HCI_PORT_ALPHA=16420 B5_HCI_PORT_BETA=16440 sh two_radio_guest.sh")
        env_b = os.environ.copy()
        env_b.update({
            "B5_SSH": str(ssh_wrap),
            "B5_HCI_ALPHA": f"tcp-client:127.0.0.1:{rc_alpha_port}",
            "B5_HCI_BETA": f"tcp-client:127.0.0.1:{rc_beta_port}",
            "B5_GUEST_PORT_ALPHA": "16420",
            "B5_GUEST_PORT_BETA": "16440",
            "B5_RESULTS": str(evidence / "two-radio-results"),
            "VINCULUM_VENV": str(VENV),
        })
        subprocess.run(["sh", str(ROOT / "scripts/vinculum-two-radio-jailed-check.sh")], env=env_b, check=True, timeout=300)
        print("Phase B two-radio gate PASSED.", flush=True)

        print("=== Phase C: Additional cross-built FreeBSD test suites ===", flush=True)
        for name in ("vinculum_audio_test", "vinculum_atrium_audio_lib_test", "vinculum_atrium_audio_bin_test", "choragus_e2e_test"):
            out = ssh_cmd(ssh_wrap, f"/root/two-radio-check/{name} --test-threads=1")
            (evidence / f"{name}.log").write_text(out.stdout + out.stderr)
            print(f"  {name}: ok", flush=True)

        print(f"=== Shutting down disposable VM cleanly ===", flush=True)
        ssh_cmd(ssh_wrap, "sync; shutdown -p now", check=False)
        rc = vm_proc.wait(timeout=120)
        if rc != 0:
            raise RuntimeError(f"vaahana exited with {rc} on poweroff")
        print(f"ALL GATES PASSED. Evidence in {evidence}", flush=True)
    finally:
        for p in aux_procs:
            stop_proc(p)
        for f in aux_logs:
            f.close()
        if vm_proc is not None and vm_proc.poll() is None:
            vm_proc.kill()
            vm_proc.wait()
        if ctl_sock.exists():
            ctl_sock.unlink()
        subprocess.run(
            ["python3", str(ROOT / "scripts/disposable-vm-cleanup.py"), str(run_dir), "vm.raw"],
            check=True,
        )
        if not list(run_dir.iterdir()):
            run_dir.rmdir()
        fcntl.flock(lock_fd, fcntl.LOCK_UN)
        os.close(lock_fd)


if __name__ == "__main__":
    main()
