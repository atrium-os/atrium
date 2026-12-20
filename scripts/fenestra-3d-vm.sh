#!/bin/sh
# Fenestra §19c VM gate (docs/spec/fenestra.md §19c): launch a jailed 3D
# producer app (jaild/portcullisd) connected to a remote fenestra-view over
# authenticated QUIC on a disposable FreeBSD 16 arm64 HVF Vaahana VM.
#
# Verifies:
#   1. Explicit capability negotiation: non-capable (--no-mesh) viewer gets
#      features 0x0 and stays cleanly on 2D with 0 errors and 0 mesh pixels;
#      capable viewer negotiates features 0x1.
#   2. Jailed confinement: producer app in portcullisd jail, renderer in
#      org.atrium.fresco.renderer jail as _fresco-render, fenestrad as
#      _fenestra, fenestra-session in jaild vnet jail (system-fenestra-60500).
#   3. Initial + moved 24,576-pixel (192x128) & SHA-256 matches against host
#      raster & independent analytic mask, and exact 123-byte camera updates.
#
# Usage:
#   sh scripts/fenestra-3d-vm.sh
#
# Environment overrides:
#   VM_SSH_PORT        default: 2253
#   FENESTRA_PORT      default: 24300
#   BASE_RAW           default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   SYSROOT            default: $HOME/atrium-vm/sysroot
#   VAAHANA_BIN        default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI       default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   VAAHANA_LOCK       default: /private/tmp/vaahana-mac-heavy.lock
#   FEN_REUSE_VM       set to 1 to skip booting a disposable VM and reuse VM_SSH_PORT
#   FEN_BASE_PROVISIONED set to 1 if BASE_RAW already has sshd + authorized_keys + kern.racct.enable=1
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
. "$ROOT/scripts/lib/vaahana-env.sh"

VM_SSH_PORT="${VM_SSH_PORT:-2253}"
PORT="${FENESTRA_PORT:-24300}"
ARCH=aarch64
TARGET=aarch64-unknown-freebsd
SYSROOT="${SYSROOT:-$HOME/atrium-vm/sysroot}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}"
VAAHANA_UEFI="${VAAHANA_UEFI:-$(vaahana_resolve_uefi vaahana-uefi.fd)}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
KEY="$HOME/.ssh/fresco_bsd_ed25519"
export VSSH_CONNECT_TIMEOUT=30

CROSS_RUSTFLAGS="-C link-arg=--sysroot=$SYSROOT -C link-arg=-L$SYSROOT/lib -C link-arg=-L$SYSROOT/usr/lib -C link-arg=--dynamic-linker=/libexec/ld-elf.so.1 -C link-arg=$SYSROOT/usr/lib/Scrt1.o -C link-arg=$SYSROOT/usr/lib/crti.o -C link-arg=$SYSROOT/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$SYSROOT/usr/lib/crtendS.o -C link-arg=$SYSROOT/usr/lib/crtn.o"
export CC_aarch64_unknown_freebsd=clang
export CFLAGS_aarch64_unknown_freebsd="--target=$TARGET --sysroot=$SYSROOT"
export AR_aarch64_unknown_freebsd="$(command -v llvm-ar || echo /opt/homebrew/opt/llvm/bin/llvm-ar)"

xb() {
    (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2) || {
        echo "ABORT: $1 did not cross-build" >&2
        exit 1
    }
}

build_all() {
    [ -f "$KEY" ] && [ -f "$KEY.pub" ] || { echo "ABORT: missing SSH key $KEY(.pub)" >&2; exit 1; }
    [ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] || {
        echo "ABORT: sysroot incomplete in $SYSROOT" >&2
        exit 1
    }
    echo "=== host cross-build ($TARGET)"
    xb frescod "--bin frescod --bin fresco-renderer"
    xb fenestrad ""
    xb fenestra-session "--bin fenestra-session"
    xb fresco-3d "--bin fenestra-3d-gate-app"
    xb portcullis "-p jaild -p portcullisd -p portcullis-cli -p opifex"
    (cd "$ROOT/fenestra-view" && cargo build -q --release --no-default-features) || {
        echo "ABORT: fenestra-view did not build" >&2
        exit 1
    }
}

# Build on host before acquiring the Vaahana heavy lock.
if [ "${_VAAHANA_LOCKED:-0}" != 1 ]; then
    build_all
fi

if [ "${FEN_REUSE_VM:-0}" != 1 ] && [ "${_VAAHANA_LOCKED:-0}" != 1 ]; then
    exec python3 - "$0" "$VAAHANA_LOCK" "$@" <<'PY'
import fcntl, os, sys
lock_fd = os.open(sys.argv[2], os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
os.set_inheritable(lock_fd, True)
os.environ["_VAAHANA_LOCKED"] = "1"
os.execvp("sh", ["sh", sys.argv[1], *sys.argv[3:]])
PY
fi

gate_begin fenestra-3d-vm 15

VIEW="$ROOT/fenestra-view/target/release/fenestra-view"
ok "cross-built guest binaries and host fenestra-view"

SSHOPT="-i $KEY -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o BatchMode=yes -o LogLevel=ERROR"
g() { ssh $SSHOPT -o ConnectTimeout=30 -o ServerAliveInterval=5 -o ServerAliveCountMax=4 -p "$VM_SSH_PORT" root@localhost "$@"; }
put() { scp $SSHOPT -P "$VM_SSH_PORT" -q "$1" "root@localhost:$2"; }
get() { scp $SSHOPT -P "$VM_SSH_PORT" -q "root@localhost:$1" "$2"; }

RUN_DIR=$(mkdir -p "$HOME/atrium-vm" && mktemp -d "$HOME/atrium-vm/w10-fenestra-3d.XXXXXX") || gate_abort "mktemp run dir"
chmod 700 "$RUN_DIR"
vmm_pid=
VP=
G=

cleanup() {
    rc=$?
    trap - EXIT
    [ -n "${VP:-}" ] && kill "$VP" 2>/dev/null || true
    if [ "${FEN_REUSE_VM:-0}" != 1 ] && [ -n "${vmm_pid:-}" ]; then
        if kill -0 "$vmm_pid" 2>/dev/null; then
            g "pkill -x fenestrad; pkill -x fenestra-session; pkill -x fenestra-3d-gate-app; pkill -x frescod; pkill -x portcullisd; pkill -x atrium-jaild; ${G:+rm -rf $G;} true" >/dev/null 2>&1 || true
            ssh $SSHOPT -o ConnectTimeout=10 -o ServerAliveInterval=3 -o ServerAliveCountMax=3 -p "$VM_SSH_PORT" root@localhost 'sync; shutdown -p now' >"$RUN_DIR/shutdown.log" 2>&1 || true
            elapsed=0
            while kill -0 "$vmm_pid" 2>/dev/null && [ "$elapsed" -lt 120 ]; do
                sleep 2
                elapsed=$((elapsed + 2))
            done
        fi
        if kill -0 "$vmm_pid" 2>/dev/null; then
            echo "ABORT: vaahana did not exit cleanly (pid $vmm_pid); disk kept in $RUN_DIR" >&2
            exit 1
        fi
        wait "$vmm_pid" >/dev/null 2>&1 || true
        rm -f "$RUN_DIR/vaahana.pid" "$RUN_DIR/ctl.sock"
        python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$RUN_DIR" vm.raw || rc=1
    fi
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

provision_firstboot_serial() {
    K=$(cut -d' ' -f1,2 "$KEY.pub")
    python3 - "$RUN_DIR/firstboot.log" "$K" "$VAAHANA_BIN" run \
        --kernel "$VAAHANA_UEFI" --smp 4 --mem 4G --disk "$RUN_DIR/vm.raw" <<'EOF'
import os, re, subprocess, sys, threading, time

log_path, pubkey = sys.argv[1], sys.argv[2]
cmd = sys.argv[3:]

class Reader:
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

    def wait_for(self, pat, timeout_s, start_pos=0):
        rx = re.compile(pat)
        deadline = time.monotonic() + timeout_s
        with self.cond:
            while True:
                m = rx.search(self.buf, start_pos)
                if m:
                    return m.end()
                if self.eof:
                    raise RuntimeError(f"vaahana EOF waiting for {pat!r}")
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise TimeoutError(f"serial timeout waiting for {pat!r}")
                self.cond.wait(timeout=min(rem, 1.0))

    def pos(self):
        with self.cond:
            return len(self.buf)

def send(proc, reader, line, marker, timeout_s=120):
    p0 = reader.pos()
    full = f"{line}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i+16])
        proc.stdin.flush()
        time.sleep(0.01)
    reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)

with open(log_path, "wb") as logf:
    proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    try:
        r = Reader(proc, logf)
        p = r.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        r.wait_for(rb"root@.*#", 60, start_pos=p)
        for idx, line in enumerate([
            "sysrc sshd_enable=YES",
            "mkdir -p /root/.ssh && chmod 700 /root/.ssh",
            f"printf '%s\\n' '{pubkey}' > /root/.ssh/authorized_keys && chmod 600 /root/.ssh/authorized_keys",
            "grep -q '^PermitRootLogin prohibit-password' /etc/ssh/sshd_config || printf '\\nPermitRootLogin prohibit-password\\nPubkeyAuthentication yes\\n' >> /etc/ssh/sshd_config",
            "grep -q '^kern.racct.enable' /boot/loader.conf || echo 'kern.racct.enable=1' >> /boot/loader.conf",
            "service sshd keygen",
        ]):
            send(proc, r, line, f"P{idx}", 120)
        proc.stdin.write(b"sync; shutdown -p now\r")
        proc.stdin.flush()
        rc = proc.wait(timeout=180)
        if rc != 0:
            raise RuntimeError(f"vaahana exited with {rc}")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
EOF
}

if [ "${FEN_REUSE_VM:-0}" != 1 ]; then
    echo "=== boot disposable arm64 HVF Vaahana VM (ssh $VM_SSH_PORT, quic $PORT)"
    [ -x "$VAAHANA_BIN" ] || gate_abort "missing VAAHANA_BIN: $VAAHANA_BIN"
    [ -f "$VAAHANA_UEFI" ] || gate_abort "missing VAAHANA_UEFI: $VAAHANA_UEFI"
    [ -f "$BASE_RAW" ] || gate_abort "missing BASE_RAW: $BASE_RAW"
    cp -c "$BASE_RAW" "$RUN_DIR/vm.raw" || gate_abort "cp -c $BASE_RAW"
    if [ "${FEN_BASE_PROVISIONED:-0}" != 1 ]; then
        provision_firstboot_serial || {
            tail -30 "$RUN_DIR/firstboot.log" 2>/dev/null || true
            gate_abort "firstboot serial provisioning failed"
        }
    fi
    "$VAAHANA_BIN" run \
        --kernel "$VAAHANA_UEFI" \
        --smp 4 --mem 4G \
        --disk "$RUN_DIR/vm.raw" \
        --hostfwd "$VM_SSH_PORT:22" \
        --hostfwd "udp:127.0.0.1:$PORT:$PORT" \
        --hostfwd "udp:127.0.0.1:$((PORT + 1)):$((PORT + 1))" \
        --hostfwd "tcp:127.0.0.1:$PORT:$PORT" \
        --hostfwd "tcp:127.0.0.1:$((PORT + 1)):$((PORT + 1))" \
        --control "$RUN_DIR/ctl.sock" \
        </dev/null >"$RUN_DIR/vaahana.log" 2>&1 &
    vmm_pid=$!
    printf '%s\n' "$vmm_pid" >"$RUN_DIR/vaahana.pid"
    w0=$(date +%s)
    until g true >/dev/null 2>&1; do
        kill -0 "$vmm_pid" 2>/dev/null || gate_abort "vaahana exited early: $(tail -20 "$RUN_DIR/vaahana.log")"
        [ $(($(date +%s) - w0)) -le 180 ] || gate_abort "ssh timeout on port $VM_SSH_PORT"
        sleep 2
    done
    ok "disposable FreeBSD 16 arm64 HVF VM booted and answered SSH on $VM_SSH_PORT"
else
    g true || gate_abort "reused VM on port $VM_SSH_PORT does not answer SSH"
    ok "reusing FreeBSD VM on SSH port $VM_SSH_PORT"
fi

echo "=== stage binaries, policies, and bundles"
D=/opt/fenestra-3d
T="$TARGET/release"
BINS="$ROOT/frescod/target/$T/frescod
      $ROOT/frescod/target/$T/fresco-renderer
      $ROOT/fenestrad/target/$T/fenestrad
      $ROOT/fenestrad/target/$T/fenestra-shell
      $ROOT/fenestra-session/target/$T/fenestra-session
      $ROOT/fresco-3d/target/$T/fenestra-3d-gate-app
      $ROOT/portcullis/target/$T/atrium-jaild
      $ROOT/portcullis/target/$T/portcullisd
      $ROOT/portcullis/target/$T/portcullis
      $ROOT/portcullis/target/$T/opifex"

g "pkill -x fenestrad; pkill -x fenestra-session; pkill -x fenestra-3d-gate-app; pkill -x frescod; pkill -x portcullisd; pkill -x atrium-jaild; sleep 1; rm -rf $D; mkdir -p $D; chmod 755 $D; true"
G=$(g "mktemp -d /tmp/fen3d.XXXXXX" | tr -d '\r')
case "$G" in /tmp/fen3d.*) ;; *) gate_abort "bad guest mktemp dir: $G" ;; esac
g "chmod 755 $G"
for b in $BINS; do
    put "$b" "$D/" || gate_abort "scp $(basename "$b")"
    want=$(shasum -a 256 "$b" | cut -d' ' -f1)
    got=$(g "sha256 -q $D/$(basename "$b")" | tr -d '\r')
    [ "$want" = "$got" ] || gate_abort "sha256 mismatch for $(basename "$b")"
done
put "$ROOT/scripts/fresco-renderer-bundle.sh" "$D/" || gate_abort "scp fresco-renderer-bundle.sh"
put "$ROOT/etc/jaild.policy.toml" "$D/" || gate_abort "scp jaild.policy.toml"
put "$ROOT/etc/atrium.devfs.rules" "$D/" || gate_abort "scp atrium.devfs.rules"
put "$ROOT/etc/atrium.pf" "$D/" || gate_abort "scp atrium.pf"

g "mkdir -p /usr/local/share/fonts/ibm-plex"
for f in "$ROOT"/fonts/ibm-plex/*.ttf "$ROOT"/fonts/phosphor/*.ttf; do
    g "test -f /usr/local/share/fonts/ibm-plex/$(basename "$f")" || put "$f" /usr/local/share/fonts/ibm-plex/
done

[ "$(g "sysctl -n kern.racct.enable" | tr -d '\r')" = 1 ] \
    || gate_abort "guest lacks kern.racct.enable=1"

g "set -e
    ensure_user() {
        id \"\$1\" >/dev/null 2>&1 || pw useradd \"\$1\" -u \"\$2\" -d /nonexistent -s /usr/sbin/nologin
        test \"\$(id -u \"\$1\")\" = \"\$2\"
    }
    ensure_user _jaild 65001
    ensure_user _portcullis 65002
    ensure_user _frescod 65010
    ensure_user _fresco-render 65011
    ensure_user _opifex 65041
    ensure_user _opifexsheet 65042
    ensure_user _fenestra 65057
    id fen3duser >/dev/null 2>&1 || pw useradd fen3duser -m -d /home/fen3duser -s /bin/sh
    install -d -o fen3duser -m 755 /home/fen3duser /var/db/atrium/fen3duser

    mkdir -p /etc/atrium /etc/atrium/publishers /usr/local/etc/atrium /usr/local/bin /var/run/atrium /var/db/atrium /var/lib/atrium/apps /var/lib/atrium/jails
    chmod 0755 $D/*
    install -m 0755 $D/atrium-jaild /usr/local/bin/atrium-jaild
    install -m 0755 $D/portcullisd /usr/local/bin/portcullisd
    install -m 0755 $D/portcullis /usr/local/bin/portcullis
    install -m 0755 $D/opifex /usr/local/bin/opifex
    install -m 0755 $D/fenestra-session /usr/local/bin/atrium-fenestra-session

    install -m 0644 $D/atrium.devfs.rules /usr/local/etc/atrium/devfs.rules
    sh -c '. /etc/rc.subr; load_rc_config devfs; devfs_rulesets=\"/etc/defaults/devfs.rules /etc/devfs.rules /usr/local/etc/atrium/devfs.rules\"; devfs_init_rulesets'
    for id in 20 21 22 33; do test -n \"\$(devfs rule -s \$id show)\"; done

    install -m 0644 $D/atrium.pf /usr/local/etc/atrium/pf.conf
    ifconfig vtnet0 group atrium_egress
    kldstat -q -m pf || kldload pf
    sysctl -q net.inet.ip.forwarding=1 >/dev/null
    pfctl -f /usr/local/etc/atrium/pf.conf && pfctl -e >/dev/null 2>&1 || pfctl -e >/dev/null 2>&1 || true

    install -m 0644 $D/jaild.policy.toml /etc/atrium/jaild.policy.toml
    grep -q '^allow_rctl' /etc/atrium/jaild.policy.toml || printf '\n[resource_control]\nallow_rctl = true\n' >> /etc/atrium/jaild.policy.toml
    printf 'schema_version = 1\nplain_app_data = true\n' > /etc/atrium/volumes.policy.toml
    chmod 0644 /etc/atrium/volumes.policy.toml

    rm -f /var/run/atrium/jaild.sock /atrium/sockets/portcullis/portcullis.sock /atrium/sockets/fresco/fresco.sock
    mkdir -p /atrium/sockets/portcullis /atrium/sockets/fresco
    chmod 0755 /atrium /atrium/sockets /atrium/sockets/portcullis /atrium/sockets/fresco

    daemon -f -o $G/jaild.log /usr/local/bin/atrium-jaild serve --policy /etc/atrium/jaild.policy.toml --socket /var/run/atrium/jaild.sock --state $G/jaild.state.toml </dev/null >/dev/null 2>&1
    i=0; while [ \$i -lt 30 ] && [ ! -S /var/run/atrium/jaild.sock ]; do sleep 1; i=\$((i+1)); done
    test -S /var/run/atrium/jaild.sock

    daemon -f -o $G/portcullisd.log /usr/local/bin/portcullisd --socket /atrium/sockets/portcullis/portcullis.sock </dev/null >/dev/null 2>&1
    i=0; while [ \$i -lt 30 ] && [ ! -S /atrium/sockets/portcullis/portcullis.sock ]; do sleep 1; i=\$((i+1)); done
    test -S /atrium/sockets/portcullis/portcullis.sock
    chmod 0666 /atrium/sockets/portcullis/portcullis.sock

    test -f /root/e2e-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/e2e-key.pem
    openssl ec -in /root/e2e-key.pem -pubout -out /root/e2e-pub.pem 2>/dev/null
    cp /root/e2e-pub.pem /etc/atrium/publishers/e2e.pem
    chmod 0644 /etc/atrium/publishers/e2e.pem

    cd /root && sh $D/fresco-renderer-bundle.sh $D/fresco-renderer /usr/local/share/fonts /root/e2e-key.pem /usr/local/bin/opifex

    /usr/local/bin/opifex uninstall org.example.fenestra3d >/dev/null 2>&1 || true
    B=$G/fen3d-app-bundle; rm -rf \$B && mkdir -p \$B/bin
    cp $D/fenestra-3d-gate-app \$B/bin/fenestra-3d-gate-app
    cat > \$B/atrium.toml <<'TOML'
[app]
id = \"org.example.fenestra3d\"
name = \"Fenestra 3D Gate\"
version = \"1.0.0\"
entry = \"bin/fenestra-3d-gate-app\"

[capabilities]
graphics = \"fresco\"
network = \"none\"

[supervision]
instances = \"single\"
TOML
    /usr/local/bin/opifex pack \$B --sign /root/e2e-key.pem
    /usr/local/bin/opifex install \$B
    su -m fen3duser -c '/usr/local/bin/portcullis policy grant org.example.fenestra3d'" \
    >"$RUN_DIR/bundle.log" 2>&1 || { tail -40 "$RUN_DIR/bundle.log"; gate_abort "bundle/jaild/portcullisd setup failed"; }
ok "staged binaries and installed signed renderer & 3D app bundles"

echo "=== start frescod (split) + jailed 3D producer app + jailed fenestrad"
g "chown _frescod $G /atrium/sockets/fresco
   cd $G && env FRESCOD_SPLIT=1 FRESCOD_FENESTRA_UIDS=65057 FRESCOD_RENDERER_BIN=$D/fresco-renderer \
       FRESCOD_HEADLESS_PNG=$G/screen FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock \
       FRESCOD_WM_SOCK=$G/wm.sock FRESCOD_FENESTRA_SOCK=$G/fenestra.sock \
       daemon -f -o $G/frescod.log -u _frescod $D/frescod </dev/null >/dev/null 2>&1"
i=0; while [ $i -lt 60 ] && ! g "test -S /atrium/sockets/fresco/fresco.sock && test -S $G/fenestra.sock"; do sleep 2; i=$((i+1)); done
g "test -S /atrium/sockets/fresco/fresco.sock && test -S $G/fenestra.sock" || { g "tail -30 $G/frescod.log"; gate_abort "frescod did not open sockets"; }
g "chmod 666 /atrium/sockets/fresco/fresco.sock"

g "cd $G && daemon -f -o $G/app.log su -m fen3duser -c '/usr/local/bin/portcullis launch --no-prompt org.example.fenestra3d' </dev/null >/dev/null 2>&1"
i=0; while [ $i -lt 60 ] && ! g "grep -q 'FENESTRA_3D_APP_READY' $G/app.log 2>/dev/null && test -s $G/screen.png"; do
    g "grep -q 'FENESTRA_3D_APP_READY' $G/app.log 2>/dev/null && test -s $G/screen.png" && break
    sleep 1
    i=$((i+1))
done
g "grep -q 'FENESTRA_3D_APP_READY' $G/app.log && test -s $G/screen.png" || {
    g "cat $G/app.log; tail -30 $G/portcullisd.log; tail -30 $G/jaild.log; tail -30 $G/frescod.log"
    gate_abort "jailed 3D app did not draw"
}

AJ=$(g "jls -n name jid | grep fenestra3d | tr '\n' ' '")
case "$AJ" in *fenestra3d*) ok "3D producer app runs in portcullisd jail ($AJ)" ;; *) bad "3D producer app not jailed: $AJ" ;; esac

RJ=$(g "ps -ax -o user= -o jid= -o comm= | awk '\$3 == \"fresco-renderer\"'")
check "fresco-renderer runs jailed as _fresco-render" yes "$(echo "$RJ" | awk 'NF { n++; if ($1 != "_fresco-render" || $2 == 0) bad = 1 } END { print (n > 0 && !bad) ? "yes" : "no" }')"

g "echo root >$G/seat && cd $G && daemon -f -o $G/fenestrad.log $D/fenestrad \
    --frescod $G/fenestra.sock --session /usr/local/bin/atrium-fenestra-session \
    --mint-sock $G/mint.sock --seat $G/seat \
    --jaild /var/run/atrium/jaild.sock --lan vtnet0 10.0.2.0/24 --public-ip 10.0.2.15 \
    --grace 3 --user _fenestra </dev/null >/dev/null 2>&1"
i=0; while [ $i -lt 30 ] && ! g "test -S $G/mint.sock"; do sleep 1; i=$((i+1)); done
g "test -S $G/mint.sock" || { g "cat $G/fenestrad.log"; gate_abort "fenestrad did not open mint.sock"; }

FU=$(g "ps -ax -o user= -o comm= | awk '\$2 ~ /^(atrium-)?fenestrad\$/ { print \$1 }' | sort | tr '\n' ' '")
check "fenestrad runs as _fenestra beside its root side for jaild" "_fenestra root " "$FU"

FEN_SSH="ssh $SSHOPT -n -o ConnectTimeout=30 -p $VM_SSH_PORT root@localhost env PATH=$D:/usr/local/bin:/bin:/usr/bin FENESTRA_MINT_SOCK=$G/mint.sock"
wait_jail_gone() {
    wi=0
    while [ $wi -lt 45 ] && g "jls -d -j system-fenestra-60500 jid >/dev/null 2>&1 || test -d /var/lib/atrium/jails/system-fenestra-60500"; do
        sleep 1
        wi=$((wi + 1))
    done
    sleep 2
}

cat >"$RUN_DIR/check_png.py" <<'PY'
import glob, struct, sys, zlib

def read_png(path):
    with open(path, "rb") as f:
        data = f.read()
    assert data[:8] == b"\x89PNG\r\n\x1a\n", f"bad png magic: {path}"
    pos = 8
    w = h = depth = ctype = None
    idat = bytearray()
    while pos + 8 <= len(data):
        ln, typ = struct.unpack(">I4s", data[pos:pos + 8])
        chunk = data[pos + 8:pos + 8 + ln]
        pos += 12 + ln
        if typ == b"IHDR":
            w, h, depth, ctype, comp, flt, inter = struct.unpack(">IIBBBBB", chunk)
            assert depth == 8 and comp == 0 and flt == 0 and inter == 0, f"unsupported png {depth}/{comp}/{flt}/{inter}"
        elif typ == b"IDAT":
            idat.extend(chunk)
        elif typ == b"IEND":
            break
    bpp = {2: 3, 6: 4}[ctype]
    raw = zlib.decompress(bytes(idat))
    stride = w * bpp
    assert len(raw) == h * (1 + stride), f"bad decompressed length {len(raw)} vs {h * (1 + stride)}"
    out = bytearray(w * h * 4)
    prev = bytes(stride)
    for y in range(h):
        f = raw[y * (1 + stride)]
        row = bytearray(raw[y * (1 + stride) + 1:(y + 1) * (1 + stride)])
        if f == 1:
            for i in range(bpp, stride):
                row[i] = (row[i] + row[i - bpp]) & 0xff
        elif f == 2:
            for i in range(stride):
                row[i] = (row[i] + prev[i]) & 0xff
        elif f == 3:
            for i in range(stride):
                a = row[i - bpp] if i >= bpp else 0
                row[i] = (row[i] + ((a + prev[i]) >> 1)) & 0xff
        elif f == 4:
            for i in range(stride):
                a = row[i - bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i - bpp] if i >= bpp else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                pr = a if (pa <= pb and pa <= pc) else (b if pb <= pc else c)
                row[i] = (row[i] + pr) & 0xff
        elif f != 0:
            raise ValueError(f"bad filter {f}")
        prev = bytes(row)
        dst = y * w * 4
        if bpp == 4:
            out[dst:dst + w * 4] = row
        else:
            for x in range(w):
                out[dst + x * 4:dst + x * 4 + 3] = row[x * 3:x * 3 + 3]
                out[dst + x * 4 + 3] = 255
    return w, h, bytes(out)

def px(buf, w, x, y):
    i = (y * w + x) * 4
    return (buf[i], buf[i + 1], buf[i + 2], buf[i + 3])

mode = sys.argv[1]
pngs = glob.glob(sys.argv[2] + "/window-*.png")
if mode == "transparent":
    if len(pngs) != 1:
        print(f"count={len(pngs)}")
    else:
        w, h, buf = read_png(pngs[0])
        nonzero = sum(1 for i in range(0, len(buf), 4) if buf[i:i + 4] != b"\x00\x00\x00\x00")
        print(w * h, nonzero)
elif mode == "pose":
    if len(pngs) != 1:
        print("missing_window_png"); sys.exit(0)
    vw, vh, vbuf = read_png(pngs[0])
    hw, hh, hbuf = read_png(sys.argv[3])
    moved = int(sys.argv[4])
    if (vw, vh) != (192, 128):
        print(f"bad_size_{(vw, vh)}"); sys.exit(0)
    left, notch, right = (24, 96, 132) if moved else (48, 112, 144)
    bg = px(hbuf, hw, 10, 50)
    matched = 0
    for py in range(128):
        edge = notch if py < 64 else right
        for pxx in range(192):
            inside = (left <= pxx < edge) and (48 <= py < 80)
            want = (255, 0, 0, 255) if inside else (0, 0, 0, 0)
            got = px(vbuf, vw, pxx, py)
            if got != want:
                print(f"analytic_mismatch_at_{pxx}_{py}_got_{got}_want_{want}"); sys.exit(0)
            if 4 <= pxx < 188 and 4 <= py < 124:
                want_host = (255, 0, 0, 255) if inside else bg
                hgot = px(hbuf, hw, 100 + pxx, 100 + py)
                if hgot != want_host:
                    print(f"host_mismatch_at_{pxx}_{py}_got_{hgot}_want_{want_host}"); sys.exit(0)
            matched += 1
    print(f"ok {matched}")
PY

echo "=== phase 1: non-capable (--no-mesh) viewer stays cleanly on 2D"
"$VIEW" --headless --no-mesh --ssh "$FEN_SSH" --out "$RUN_DIR/view-2d" --run-secs 10 --connect "127.0.0.1:$PORT" >"$RUN_DIR/view-2d.log" 2>&1
check "non-capable viewer negotiated features 0x0 with 0 errors" "0x0 0" \
    "$(awk '$1=="features"{print $2}' "$RUN_DIR/view-2d/viewer.txt") $(awk '$1=="errors"{print $2}' "$RUN_DIR/view-2d/viewer.txt")"
check "non-capable viewer drew 0 mesh pixels (all 24,576 pixels transparent)" "24576 0" \
    "$(python3 -I "$RUN_DIR/check_png.py" transparent "$RUN_DIR/view-2d")"
wait_jail_gone

echo "=== phase 2: capable viewer, initial pose"
"$VIEW" --headless --ssh "$FEN_SSH" --out "$RUN_DIR/view-init" --run-secs 14 --connect "127.0.0.1:$PORT" >"$RUN_DIR/view-init.log" 2>&1 &
VP=$!
sleep 9
JL=$(g "jls -j system-fenestra-60500 vnet 2>/dev/null; ps -J system-fenestra-60500 -o uid= -o comm= 2>/dev/null" | tr -s ' \n' ' ')
g "cp $G/screen.png $G/host-init.png"
wait "$VP"
VP=
get "$G/host-init.png" "$RUN_DIR/host-init.png"

case "$JL" in *new*60500\ atrium-fenestra*) ok "fenestra-session runs in its own jaild vnet jail (uid 60500)" ;; *) bad "session jail check failed: $JL" ;; esac

INIT_SHA="0a3425cd5d3efbe85528e4f19d4d23175914f4257c73b6c961b4bd56e8513077"
check "initial pose negotiated 0x1, 1 frame, 0 errors, exact SHA-256 and 898 scene bytes" \
    "0x1 1 0 898 192x128 $INIT_SHA" \
    "$(awk '$1=="features"{f=$2} $1=="frames"{fr=$2} $1=="errors"{e=$2} $1=="bytes"{b=$2} $1=="window"{d=$3; s=$4} END{print f, fr, e, b, d, s}' "$RUN_DIR/view-init/viewer.txt")"

check "initial pose matches 24,576 analytic mask pixels and host screen interior" "ok 24576" \
    "$(python3 -I "$RUN_DIR/check_png.py" pose "$RUN_DIR/view-init" "$RUN_DIR/host-init.png" 0)"
wait_jail_gone

echo "=== phase 3: capable viewer, remote arrow press -> 123-byte camera update & moved pose"
cat >"$RUN_DIR/input.txt" <<'EOF'
5 FOCUS
6 KEY 79 1
6.2 KEY 79 0
EOF
"$VIEW" --headless --input "$RUN_DIR/input.txt" --ssh "$FEN_SSH" --out "$RUN_DIR/view-moved" --run-secs 15 --connect "127.0.0.1:$PORT" >"$RUN_DIR/view-moved.log" 2>&1 &
VP=$!
sleep 11
g "cp $G/screen.png $G/host-moved.png"
wait "$VP"
VP=
get "$G/host-moved.png" "$RUN_DIR/host-moved.png"
g "cat $G/fenestrad.log" >"$RUN_DIR/fenestrad.log" 2>&1
g "cat $G/app.log" >"$RUN_DIR/app.log" 2>&1

MOVED_SHA="240e2bdb63535c2b2aa8619303a0d304b9fd19ed785a6670e0f934088f2490b2"
check "moved pose negotiated 0x1, 2 frames, 0 errors, exact SHA-256 and 1021 scene bytes (898+123)" \
    "0x1 2 0 1021 192x128 $MOVED_SHA" \
    "$(awk '$1=="features"{f=$2} $1=="frames"{fr=$2} $1=="errors"{e=$2} $1=="bytes"{b=$2} $1=="window"{d=$3; s=$4} END{print f, fr, e, b, d, s}' "$RUN_DIR/view-moved/viewer.txt")"

SESS_LINE=$(grep 'viewer 1 gone' "$RUN_DIR/fenestrad.log" | tail -1)
check "session sent 898 initial + 123-byte camera update (bytes 1021, wholes 1, inputs 3, dropped 0)" \
    "0x1 2 1 1021 3 0" \
    "$(echo "$SESS_LINE" | sed -n 's/.*features \([^ ]*\) frames \([0-9]*\) wholes \([0-9]*\) bytes \([0-9]*\) .* inputs \([0-9]*\) dropped \([0-9]*\).*/\1 \2 \3 \4 \5 \6/p')"

check "moved pose matches 24,576 analytic mask pixels and host screen interior" "ok 24576" \
    "$(python3 -I "$RUN_DIR/check_png.py" pose "$RUN_DIR/view-moved" "$RUN_DIR/host-moved.png" 1)"

wait_jail_gone
check "after grace, session jail system-fenestra-60500 is gone" gone \
    "$(g "jls -j system-fenestra-60500 jid >/dev/null 2>&1" && echo present || echo gone)"

g "pkill -x fenestrad; pkill -x fenestra-session; pkill -x fenestra-3d-gate-app; pkill -x frescod; pkill -x portcullisd; pkill -x atrium-jaild; rm -rf $G; true"
echo "  evidence in $RUN_DIR"
gate_end
