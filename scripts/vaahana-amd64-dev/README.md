# Vaahana amd64 development guest

The image is a private writable sparse clone of the Hostkey Atrium UFS disk. The stock checkpoint reached a root shell on COM1. The installed development seat adds real jailed apps, computes its desktop in Fresco and serves it with Fenestra. The operator who holds the Hostkey server lock handles staging, boot and shutdown.

## Build and package on the Mac

Start with the amd64 FreeBSD 16 sysroot for ABI 1600031 and the pinned Atrium toolchain. The build needs FreeBSD CRT, libc, libthr, libgcc_s, libm, libutil, libmd and libpam. A partial sysroot can use a matching additional library directory through `LINK_LIBDIR`. The pilot used the 16 sysroot with a supplemental amd64 FreeBSD 14 libmd.a and libpam.so.6 as link inputs. The installation checks shared-library resolution on the actual guest.

```sh
W=$(pwd)
kit=$W/scripts/vaahana-amd64-dev
out=$HOME/atrium-vm/vaahana-amd64-dev
LINK_LIBDIR="$out/lib" sh "$kit/build.sh" "$W/.bootstrap-state/sysroot-amd64-r9700" "$out"
p=$(mktemp -d "$out/payload.XXXXXXXX")
sh "$kit/package.sh" "$W" "$out/bin" "$p"
sh "$kit/package-daily.sh" "$W" "$out/bin" "$p"
sh "$kit/package-write.sh" "$W" "$out/bin" "$p"
```

The archives carry the source revision and individual ELF hashes. The bootable base is a 12 GiB GPT raw disk with an EFI system partition and `/dev/gpt/rootfs` on UFS. Stock base SHA-256 is `9306f0ead5f5a6c692ff11198d7297722a63f3abc6a40deca7dcfbfea13dd8ac`. Kernel `ATRIUM-VAAHANA` at FreeBSD source `456c30b0356c` has SHA-256 `72f1d6a529502841d80998dbfda96ad994a3a6e03feeb9efff2d497c73576f7d`. The verified stock clone had 7,530,816 KiB free. The working guest uses ordinary UFS development app directories with dedicated app UIDs.

## Commission a clone

Under the existing host lock, the operator creates a new sparse copy or reflink of the stock base, verifies that its inode differs, and uses it as the first writable virtio disk. The known boot is `vaahana x86-sys --firmware <CloudHvX64 firmware> --pci --mem 4G --smp 2 --net --disk <private-clone> --control <private-socket>`. Vaahana also takes each extra stage disk as `--disk <FAT-image>,ro`. The stock guest can mount the stage read-only at `/dev/vtbd1`. Bring the archives and one intended developer's Ed25519 public key into a root-only directory on the guest, verify the archive hashes against the host build, then extract there.

The base requires nullfs and unionfs. TMPFS, VIMAGE, RACCT, RCTL, NETLINK and crypto are built into this kernel. The daily Fenestra service additionally needs pf and if_epair. On a clone missing loadable modules, take the matching .ko files from this exact kernel's object tree. Install missing modules under `/boot/modules`. Use `kldstat -v` and the guest's module search path to identify what actually loaded.

```sh
cd /root
tar --no-xattrs -xzf atrium-amd64-dev.tar.gz
sh atrium-amd64/install.sh
```

Cleanly reboot the same clone. From the root shell on ttyu0, run `/usr/local/sbin/atrium-dev-check`. Its fifteen checks cover the booted kernel and storage, serial console, service sockets, five processes inside jails, and a rendered frame that changed from the compositor-only baseline. The daily upgrade adds two checks. One locates the compositor in its service jail and verifies its real and effective UID and GID are 65010. The other locates the running Forum bar in its named jail and verifies its UID has the session role for atriumdev in the broker’s registry. Boot evidence is under `/var/log/atrium`, `/var/log/portcullisd.log` and `/var/run/atrium/dev-desktop`.

The supplemental install provisions the persistent single-user seat `atriumdev`, allowed to mint Fenestra sessions for this development desktop, and enables public-key-only SSH for that account. The private signing key is generated on the clone and removed when commissioning exits. From the serial root shell:

```sh
cd /root
tar --no-xattrs -xzf atrium-amd64-daily.tar.gz
sh atrium-daily/daily.sh /root/developer.pub
tar --no-xattrs -xzf atrium-amd64-write.tar.gz
sh atrium-write/install-write.sh
```

Record the SSH host-key fingerprint printed on serial. Cleanly reboot the same persistent clone with both `--hostfwd 24222:22` and `--hostfwd 24300:24300` on the VMM command. Port numbers on Hostkey must be reserved by its operator. The VMM binds both forwards to Hostkey loopback. Guest rc starts jaild, its service supervisor, Portcullis, Fresco, the three Forum components and Fenestra. Fenestra creates the separate session jail upon SSH mint.

A pilot clone already commissioned with Daily 2 can upgrade its compositor independently. On the Mac, add `--compositor-only` as the fourth argument to `package-daily.sh`. Copy and verify `atrium-amd64-compositor.tar.gz` as above. In the guest, extract it under `/root`, run `sh /root/atrium-compositor/install-compositor.sh`, cleanly reboot and run `/usr/local/sbin/atrium-dev-check` on ttyu0. The package supplies the matched bootstrap, Portcullis daemon and Fresco executables and validates the new manifest and jaild policy before installation. The compositor runs in its service jail with a private tmpfs for the 800×600 frame. On this fixed development seat, rc runs a short-lived client under the reserved _ostiarius UID outside a service jail. The Ostiarius login service is disabled for autostart. The client asks Portcullis to launch the declared Forum bar for atriumdev. Before starting the dock, rc matches the returned PID to the kernel jail and the UID to the broker’s session registration. App grants and SSH keys carry over from Daily 2.

### Launcher-supplied Fresco identities on a commissioned guest

The service launcher looks up the configured accounts on the guest host
before entering the Fresco jail. The root and Limen identities are required.
Each present optional service gets its own numeric identity. Fenestra uses
the resolved `_fenestra` account on the daily seat. The first viewport
baseline at `c342` used a read-only public account database in the Fresco
jail. Preserve that kit and its evidence. The second run uses a fresh
disposable copy and removes that mount from Fresco. At that intermediate
pin Limen retained a separate read-only mount. The provider gate below
removes it from Limen as well.

On Hostkey, build the visible-scene and Portcullis kit in the next section
at the new pin. From that same checkout build `atrium-portcullisd-bootstrap`
with the same Portcullis release flags and build `frescod` with the accepted
RDNA4 release flags. Use the guest-derived FreeBSD 16.0 sysroot for all
products. Pass the three actual final release directories to the packager.

```sh
sh scripts/vaahana-amd64-dev/package-fresco-roles.sh \
    "$gate_release" "$portcullis_release" "$frescod_release" "$PWD/atrium-fresco-roles.tgz"
```

Verify the two new archive hashes against the Hostkey build receipts, then
extract both with `tar --no-same-owner --no-xattrs -xzf` in one fresh
root-only guest staging directory. Use the second pin's scene kit so its
own Portcullis receipt covers the exact installed daemon. Commission the
matched roles **before** commissioning the viewport. This final policy
includes both its exact peer keys and the ordinary read-only socket path.

```sh
roles=/root/PRIVATE_STAGING/atrium-fresco-roles
kit=/root/PRIVATE_STAGING/atrium-physical-scene
cmp "$roles/bin/portcullisd" "$kit/viewport/bin/portcullisd"
cmp "$roles/checkout-revision.txt" "$kit/checkout-revision.txt"
sh "$roles/install-fresco-roles.sh" install
sh "$kit/viewport/install-portcullis.sh" install
```

Cleanly reboot the disposable guest. Verify both receipts and the desktop
before the operator runs the paired viewer and existing live bind checks.

```sh
roles=/root/PRIVATE_STAGING/atrium-fresco-roles
kit=/root/PRIVATE_STAGING/atrium-physical-scene
sh "$roles/install-fresco-roles.sh" verify
sh "$kit/viewport/install-portcullis.sh" verify
/usr/local/sbin/atrium-dev-check
sh "$kit/physical-scene-gate.sh" "$kit" viewport
```

The role verifier retains the current process environment’s role keys,
current startup binder record, in-jail file absence checks, Limen hashes
and purpose-by-purpose socket results in the role kit’s private `state/`.
It removes an obsolete empty Fresco mountpoint only after the reboot and
the live mount check. Capture the operator’s working Limen bind and
wrong-role rejection, normal unprivileged Fenestra login, denial to an
unrelated UID, and before/after viewport crops with the same boot ID.

### Limen provider identity gate

On a fresh disposable clone, use the same matched build and commissioning
sequence, and build `limend` from the same pin. The fifth argument adds
the Limen upgrade and signed provider stimulus to the role kit.

```sh
cargo build --locked --release --manifest-path limen/Cargo.toml --target x86_64-unknown-freebsd --bin limend
sh scripts/vaahana-amd64-dev/package-fresco-roles.sh \
    "$gate_release" "$portcullis_release" "$frescod_release" "$PWD/atrium-limen-roles.tgz" "$limen_release"
```

Verify and extract the two archives as above, commission roles then viewport,
cleanly reboot, and run the role, desktop and same-viewer viewport checks.
After the viewport establishes its disposable signer, run the provider gate
on ttyu0.

```sh
sh "$roles/check-limen-roles.sh"
```

Keep the private directory printed as `LIMEN_PROVIDER_EVIDENCE`. The signed
parent uses its normal registered identity and the running Limen service
to attach a fixed-account provider and a per-instance provider. Each
receipt is matched by embed ID, UID, actual provider process and kernel
jail. A separate request from inside Limen’s jail exercises the no-parent
launcher, including a traced missing-account refusal. The runtime settings
probe verifies the denial to an ordinary parent. Positive settings-pane
authorization belongs to Curia. Record separately if a real Curia pane is
exercised on the commissioned seat. The gate restores its temporary worker
rules and parent grant; the signed test bundles and account belong to the
disposable disk.

## Socket-only graphics on the physical viewport test guest

On Hostkey, use the same pinned checkout, guest-derived FreeBSD 16.0 sysroot,
Linux cross-linker flags and `TESSERA_CORE_LIB` as the gate build. Package
the three Portcullis executables alongside the four scene binaries. The
two-argument packager still produces the headless kit.

```sh
target=x86_64-unknown-freebsd
cargo build --locked --release --manifest-path portcullis/Cargo.toml --target "$target" --bin opifex --bin portcullis --bin portcullisd
cargo build --locked --release --manifest-path fresco-3d/Cargo.toml --target "$target" --features guest-gate --bins
sh scripts/vaahana-amd64-dev/package-physical-scene.sh \
    "fresco-3d/target/$target/release" "$PWD/atrium-physical-viewport.tgz" \
    "portcullis/target/$target/release"
```

If the cross-build sets a final target directory, pass its actual release
directories. On the **disposable commissioned guest copy**, check the archive
SHA-256 against the Hostkey build, then extract with
`tar --no-same-owner --no-xattrs -xzf` into a private root-owned directory
under `/root` and run the following with its absolute path. Preserve that staging
directory across the reboot for the boot stamp and digests.

```sh
kit=/root/PRIVATE_STAGING/atrium-physical-scene
sh "$kit/viewport/install-portcullis.sh" install
```

After `VIEWPORT_PORTCULLIS_INSTALLED`, cleanly reboot the disposable guest.
The existing rc services start the installed daemon and load the amended jaild
policy. On ttyu0, verify the new boot, all three executable hashes, the root
daemon's kernel-reported executable path, and the two service sockets before
starting the viewer gate.

```sh
kit=/root/PRIVATE_STAGING/atrium-physical-scene
sh "$kit/viewport/install-portcullis.sh" verify
sh "$kit/physical-scene-gate.sh" "$kit" viewport
```

The installer adds the ordinary Fresco socket directory to the existing jaild
read-only mount allowlist. The signed manifest's `graphics="fresco-socket"`
grant uses that exact directory. The viewer gate checks the translated mounts,
reaches the ordinary client endpoint and probes for unintended authorities
inside both app jails.

## Reconnect, launch and edit

In the developer's SSH config, use the established Hostkey login as the jump host. The guest config entry can look like the following. Substitute the path of the private key matching the public key that was installed.

```sshconfig
Host atrium-hostkey-dev
    User atriumdev
    HostName 127.0.0.1
    Port 24222
    ProxyJump hostkey
    HostKeyAlias atrium-hostkey-private-dev
    IdentityFile ~/.ssh/atrium-development
    IdentitiesOnly yes
```

Verify the guest's host-key fingerprint against serial on the first connection. Open a tunnel to Hostkey's loopback Fenestra port and run the native viewer and SSH separately.

```sh
ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:24300:127.0.0.1:24300 hostkey
ssh atrium-hostkey-dev
# In the guest developer shell:
portcullis launch --no-prompt org.atrium.write
```

```sh
# In a Mac terminal in the checkout:
(cd fenestra-view && cargo build --locked --release)
fenestra-view/target/release/fenestra-view --transport tcp --connect 127.0.0.1:24300 \
    --ssh 'ssh -T atrium-hostkey-dev env PATH=/usr/local/bin:/usr/bin:/bin'
```

Write opens an untitled document. Click in its page and type. The acceptance script launches Write through Portcullis, identifies its document window by the PDF toolbar button, types one word before reconnect and a second word afterwards. It uses “amber maple” on a fresh page and selects two unused words if the page already contains text from an earlier run. It checks the changed window and reads the newly visible phrase from the desktop PNG using Pillow and Tesseract. Run it on a private test seat with a fresh document. The SSH and viewer examples above also work for manual editing.

Paint and Sheets remain available as `org.atrium.paint` and `org.atrium.sheets`. Sheets opens its launcher. Its New button requires a trusted OPEN gesture, and the current Fenestra implementation delivers remote clicks with an empty activation token.

```sh
evidence="$HOME/atrium-vm/evidence/vaahana-daily-$(date +%Y%m%d-%H%M%S)"
sh scripts/vaahana-amd64-dev/verify-daily.sh atrium-hostkey-dev "$evidence" \
    "$PWD/fenestra-view/target/release/fenestra-view"
python3 scripts/vaahana-amd64-dev/verify-menubar.py "$evidence"
```

The menubar check reads the “atrium” and “atelier” labels in Forum’s reserved strip in both captures. It checks the visible HH:MM clock and counts horizontal ink edges over the brand, workspace and controls. It saves the two crops and OCR transcripts alongside the original images. With Write still foreground, use the Network button’s center x coordinate from the 800×600 capture to check its popup. The verified layout places its center at x=510. This check opens the menu in two sessions, including after a transport reconnect. It verifies the menu belongs to the 800×38 bar and that its label is readable in each composed desktop.

```sh
network_x=510
sh scripts/vaahana-amd64-dev/verify-menu.sh atrium-hostkey-dev "$evidence-menu" \
    "$PWD/fenestra-view/target/release/fenestra-view" "$network_x"
```

The Vaahana operator can power off the guest cleanly over the serial root shell between reservations. Retain the private clone for day-to-day work and use a fresh copy of the immutable stock base to repeat commissioning.

## Check Vulkan compute

The Vulkan compute gate uses the same development seat. On the Mac, run
`sh "$kit/vulkan/package-f6.sh" "$out/bin" "$p"` after the Portcullis build.
Build the Khronos loader and the application and worker archives with
`sh "$kit/vulkan/build.sh" "$W/.bootstrap-state/sysroot-amd64-r9700" "$loader_tar" "$p"`,
where `loader_tar` names the upstream `vulkan-sdk-1.4.341.0` source archive.
On the commissioned clone, extract each archive into root-private staging.
Run `sh install-f6.sh` in the prerequisite package and reboot. The CPU
control uses `sh install.sh native && sh verify.sh control` in the final
Vulkan package. In the reserved physical interval with the matched GPU
modules loaded, run `sh verify.sh native` from that same directory.
Each verifier prints the directory containing its client and broker logs.
The native check requires both the application's readback and Fresco's
completed device fence.

### Running the released gate from ttyu0

The guest reference run passed all seven checks on ttyu0 with FreeBSD
`daemon -f` starting a detached session for each stage. Launching the
installer as a background job on the controlling serial terminal left
its `su` stopped. The final paired archive (SHA-256
`61479eeb7baaae74b13655284894cf3552770b6f1ed13dc0701fcc3412d613f1`)
uses that same login transition. Use the following in the guest's root
shell from the extracted `atrium-vulkan` directory.

```sh
pkg=$(pwd -P)
evidence=$(mktemp -d /root/vulkan-console.XXXXXXXX)
run_stage() {
    stage=$1
    shift
    stage_dir=$(mktemp -d "$evidence/$stage.XXXXXXXX") || return 1
    log=$stage_dir/output
    daemon -f /bin/sh -c '
        log=$1
        shift
        timeout --foreground -k 3 180 "$@" </dev/null >"$log" 2>&1
        printf "%s\n" "$?" >"$log.rc.tmp"
        mv "$log.rc.tmp" "$log.rc"
    ' sh "$log" "$@" || return 1
    timeout --foreground 195 sh -c 'until test -f "$1"; do sleep 1; done' sh "$log.rc" || return 1
    cat "$log"
    test "$(cat "$log.rc")" = 0
}
run_stage install sh "$pkg/install.sh" native && run_stage control sh "$pkg/verify.sh" control
```

The installer grants the signed app to `atriumdev`, and `verify.sh` launches
it under that account. The outer stages run as root. The CLI forwards
its file descriptors to the app, so the fresh gate log captures its
readback. In the authorized physical interval, with the F6 service
ready, use `run_stage native sh "$pkg/verify.sh" native`. After a reboot,
enter the package directory again and redefine the helper with a new
evidence directory. Source builds after the paired archive use
`chroot -u/-g/-G` to run the grant and launch without a login shell.
On the development guest that credential drop returned uid 1001 and
gid 1002 and the grant was acknowledged by Portcullis.

### Offscreen Vulkan triangle

On the Mac, `sh scripts/vaahana-amd64-dev/vulkan/triangle-reference.sh "$evidence"`
renders the triangle through the Khronos loader and Atrium's Tier-2 software
renderer. Its tightly packed 8×8 RGBA8 frame has eight red pixels, 56 blue
pixels, and SHA-256 `22ec51fda9d1fbea7289eaa612e9c3b7bdd0bc477cdeab016940c73a99e8df8e`.
The sample seeds its 256-byte destination before drawing. Each run prints
the mapped bytes and stores the extracted frame as `rgba8.raw`.

Pass `triangle` as the fourth argument to `vulkan/build.sh` to produce
the guest kit. The `atrium-vulkan-triangle.tgz` archive includes the signed-app installer, both
executors, updated compositor, and both Vulkan samples. Extract it into a
root-private directory on the commissioned guest. From its `atrium-vulkan`
directory, install the userspace bundles with `sh install.sh native`, then run
`sh service/install-frescod-completion.sh` and reboot cleanly. After reboot
run `sh service/install-frescod-completion.sh verify-boot`. Use the console
helper above to run `run_stage triangle-control sh "$pkg/verify.sh" control triangle`.
Save the guest evidence path printed by that run for the physical check.

During the reserved physical run, the operator attaches the matched driver,
saves the current value of `dev.atrium_gpu_amd.0.isolation.gfx_queues`, and
enables that setting for the draw. Run
`run_stage triangle-native sh "$pkg/verify.sh" native triangle "$control_evidence"`
before restoring the original setting and releasing the device. The gate
compares all 256 native bytes with both software runs and checks fresh
kernel messages for a physical GFX queue with submissions and a completed
fence. Keep the client, broker, readback, installed hashes and new kernel
messages from the evidence directory.

For the interpolated triangle, use build mode `vertex-color`. It adds
`loader_graphics_vertex_color` to the signed guest kit. After installing
the updated app bundles and rebooting with the updated service, run
`sh verify.sh control vertex-color` and then
`sh verify.sh native vertex-color "$control_evidence"` from that kit.
The verifier checks every channel against the expected barycentric colour
and compares the complete native frame to the saved guest CPU frame.
