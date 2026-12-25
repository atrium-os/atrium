# How this run was set up (iGPU guest on girivs-ubuntu)

Copies of the two host scripts are beside this file (`igpu-guest.sh`,
`deploy.sh`); the guest script is `ludus.sh`; the libvulkan stand-in is
`vkshim.c`.

## 1. Guest: image, kernel, module, vfio

- Base image: `~/atrium-vm-amd64/vm.raw` on girivs-ubuntu, a stock
  FreeBSD 16.0-CURRENT amd64 install (ssh key `~/.ssh/fresco_bsd_ed25519`),
  no jail stack. Each run clones it (`cp --reflink=auto --sparse=always`)
  to `~/atrium-vm-amd64/igpu-<UTC>/guest.raw` and deletes the clone at
  `down`.
- Vaahana: `~/vaahana/target/release/vaahana x86-sys --accel kvm
  --firmware ~/vaahana/guest/uefi/vaahana-uefi-x86.fd --pci --smp 4
  --mem 8G --disk guest.raw --net --hostfwd 2230:22 --vfio 0000:7c:00.0`,
  run as user (the user owns `/dev/vfio/32` by a udev rule, memlock is
  unlimited). The iGPU is bound to vfio-pci on the host at boot.
- Kernel: our `ATRIUM-NODEBUG` (freebsd-src branch `atrium-os`, built in
  `~/obj-amd64`), copied to `/boot/atrium/kernel` and booted once with
  `nextboot -k atrium` (`deploy.sh`). Firmware: the Raphael images in
  `/boot/firmware/amdgpu/` (`~/atrium-vm-amd64/igpu-tools/fw/*.bin`).
- Module: `atrium_gpu_amd_rdna2.ko` (from `sh scripts/gpu-kmod-rust.sh
  build`, `atrium-gpu-amd/out/amd64-ATRIUM-NODEBUG/`), in `/boot/atrium/`.
  It is not loaded at boot. `ludus.sh` sets the tunables, loads it and
  steals vgapci0 from the stock driver:

      kenv hw.atrium_rdna2.psp=4; kenv hw.atrium_rdna2.gmc=1
      kenv hw.atrium_rdna2.gfx=1; kenv hw.atrium_rdna2.client=1
      kldload /boot/atrium/atrium_gpu_amd_rdna2.ko
      devctl set driver -f vgapci0 atrium_gpu_amd_rdna2

  and at the end detaches (`devctl set driver -f atrium_gpu_amd_rdna20
  vgapci`) and unloads. `client=1` makes the client node; `gfx=1` offers
  the graphics queue.

So a `ludus-igpu` stage needs the jail stack on top of this kernel and
module, or this kernel and module on its own image. The stock kernel
will not do: the module is built against `ATRIUM-NODEBUG`.

## 2. Executor

    AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined ATRIUM_RDNA4_DISABLE_ISA_CACHE=1 RUST_LOG=info \
      /boot/atrium/bin/aqueduct-gpu-host --backend rdna4-direct --transport broker \
      --socket /tmp/rdna4-broker.sock

as root, unjailed. The backend name is `rdna4-direct`; it picks gfx1036
from the device. The device is the rdna2 client node `/dev/atrium-gpu0`.
The broker first tries `GpuCtl::open` (`/dev/atrium-gpu0ctl`) and
`client_open` to mint a per-client fd, which it hands the worker as
`ATRIUM_GPU_DEVICE_FD` with `ATRIUM_GPU_CAPSICUM=1`. The rdna2 module has
no ctl node yet, so that fails ("GpuCtl client_open(uid=0) failed (No
such file or directory)") and the worker opens `/dev/atrium-gpu0` itself
before entering Capsicum. A jail of org.atrium.aqueduct.gpu therefore
needs `/dev/atrium-gpu0` in its devfs ruleset (read-write) until rdna2
grows the ctl node and the broker can pass the fd instead.
`ATRIUM_RDNA4_DISABLE_ISA_CACHE=1` only avoids a cache directory; it is
not needed for correctness.

Ludus ran unjailed against that socket:

    LD_LIBRARY_PATH=/root/ludus/kit ATRIUM_VK_ICD_SOCKET=/tmp/rdna4-broker.sock \
    LUDUS_VK_DEVICE=atrium-vk-icd ./ludus-yard --bundle bundle --worker ./ludus-worker \
      --shaders shaders --frames 300 --extent 640x360 --input pushed.input --dump-last pushed.frame

One graphics queue: two clients that draw at once get `EBUSY`. A new
owner waits up to 3 s for the last one to exit.

## 3. libvulkan stand-in

`vkshim.c` here, built on the host with

    clang --target=x86_64-unknown-freebsd16.0 --sysroot=$HOME/atrium-vm-amd64/sysroot \
      -fuse-ld=lld -shared -fPIC -O2 -Wl,-soname,libvulkan.so.1 -o libvulkan.so.1 vkshim.c

and put next to `libatrium_vk_icd.so` (found by `LD_LIBRARY_PATH`). It
only forwards `vkGetInstanceProcAddr` to the ICD. With the pkg loader in
Ludus's worker bundle it is not needed: point `VK_ICD_FILENAMES` at an
`icd.json` naming `libatrium_vk_icd.so`. The ICD was built from
`atrium-vk-icd` with `--lib --target x86_64-unknown-freebsd`, without
`Scrt1.o` in the link line (it is a shared object).
