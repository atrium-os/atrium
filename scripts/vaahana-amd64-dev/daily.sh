#!/bin/sh
# Commission the private development seat after installing the base payload.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
test "$(id -u)" = 0
test "$(sha256 -q /boot/kernel/kernel)" = 72f1d6a529502841d80998dbfda96ad994a3a6e03feeb9efff2d497c73576f7d
test -x /usr/local/sbin/atrium-dev-check
keyfile=$(realpath "${1:?pass the intended developer public key file}")
ssh-keygen -lf "$keyfile"
awk 'NR==1 && $1=="ssh-ed25519" && $2 ~ /^[A-Za-z0-9+\/=]+$/ {good=1} END {exit !(good && NR==1)}' "$keyfile" || { echo 'Expected one plain ssh-ed25519 public key'; exit 1; }
cd "$(dirname "$0")"
test -f bin/atrium-sheets
for b in bin/*; do
    deps=$(ldd "$b")
    case "$deps" in *"not found"*) echo "$deps" >&2; exit 1;; esac
done
# This guest has a private VMM user-mode network and the stock rc configuration.
rules=$(sysrc -n pf_rules)
case "$rules" in /etc/pf.conf) test ! -s /etc/pf.conf;; /usr/local/etc/atrium/pf.conf) cmp atrium.pf "$rules";; *) echo "Unexpected guest pf_rules: $rules"; exit 1;; esac
for item in pf if_epair; do
    if ! kldstat -q -n "$item.ko"; then kldload -n "$item"; fi
    sysrc -q kld_list+="$item"
done
ifconfig vtnet0 group atrium_egress
pfctl -nf atrium.pf
install -m 0644 atrium.pf /usr/local/etc/atrium/pf.conf
if [ -s /etc/start_if.vtnet0 ]; then
    grep -Fqx 'ifconfig vtnet0 group atrium_egress' /etc/start_if.vtnet0 || { echo 'Existing start_if.vtnet0 requires merge'; exit 1; }
else
    echo 'ifconfig vtnet0 group atrium_egress' > /etc/start_if.vtnet0
fi
sysrc -q pf_rules=/usr/local/etc/atrium/pf.conf pf_enable=YES gateway_enable=YES
if ! id atriumdev >/dev/null 2>&1; then pw useradd atriumdev -m -s /bin/sh -w no; fi
uid=$(id -u atriumdev)
test "$uid" -ge 1000 && test "$uid" -lt 50000 || exit 1
install -d -m 0755 /etc/ssh/atrium-development-keys
install -m 0644 "$keyfile" /etc/ssh/atrium-development-keys/atriumdev
ssh-keygen -A
sshd_options='-o AuthenticationMethods=publickey -o PermitRootLogin=no -o AllowUsers=atriumdev -o AuthorizedKeysFile=/etc/ssh/atrium-development-keys/%u'
# sshd_options contains only the literal options above.
/usr/sbin/sshd -t $sshd_options
sysrc -q sshd_enable=YES sshd_flags="$sshd_options"
for dir in clipboard monstrator; do install -d -m 0755 "/atrium/sockets/$dir"; done
build=$(mktemp -d /root/atrium-daily.XXXXXXXX)
signer=$build/developer.pem
(umask 077 && openssl ecparam -name prime256v1 -genkey -noout -out "$signer")
trap 'rm -f "$signer"' EXIT
openssl ec -in "$signer" -pubout -out /etc/atrium/publishers/vaahana-daily.pem
for name in paint sheets; do
    bundle=$build/$name
    install -d "$bundle/bin"
    install -m 0755 "bin/atrium-$name" "$bundle/bin/"
    install -m 0644 "$name.toml" "$bundle/atrium.toml"
    if [ "$name" = sheets ]; then install -m 0755 bin/officina-convert "$bundle/bin/"; fi
    opifex pack "$bundle" --sign "$signer"
    opifex install "$bundle"
done
sh scripts/fenestra-service.sh bin/fenestrad bin/fenestra-shell bin/fenestra-session vtnet0 10.0.2.0/24 10.0.2.15
sysrc -q atrium_fenestrad_grace=30
# This fixed development seat is served for exactly its configured SSH user.
# Ostiarius' active-session record remains under Ostiarius' ownership.
sed 's|--mint-sock /var/run/fenestra/mint.sock|--mint-sock /var/run/fenestra/mint.sock --seat /etc/atrium/vaahana-desktop-owner|' fenestrad/etc/rc.d/atrium_fenestrad >"$build/fenestrad.rc"
grep -q -- '--seat /etc/atrium/vaahana-desktop-owner' "$build/fenestrad.rc"
install -m 0555 "$build/fenestrad.rc" /usr/local/etc/rc.d/atrium_fenestrad
echo atriumdev >"$build/seat"
install -m 0644 "$build/seat" /etc/atrium/vaahana-desktop-owner
sh ./install-compositor.sh
ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub
echo 'Daily development seat installed. Cleanly reboot this clone with the two loopback TCP forwards.'
