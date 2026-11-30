# Fresco rendering stack — architecture and rationale

Native Atrium applications can retain a physical description of a scene and let
Fresco produce its image. Engines that own their rendering algorithms can use
the jailed Atrium Vulkan ICD. Both paths can contribute surfaces to a desktop.

## Retained physical scenes

A native scene retains geometry in metres, surface materials, light sources and
a camera. Moving the camera reuses the geometry. A light carries emitted
radiance; a diffuse material carries a linear RGB reflectance in [0,1]. A camera
specifies its origin and image plane. Applications describe these properties.
Fresco chooses the integrator, sample sequence, acceleration data, scheduling
and image reconstruction. Each estimate belongs to a scene, camera and quality
configuration. On a change affecting incoming radiance, Fresco must discard or
revalidate accumulated samples before reusing them.

At the jail boundary, a native client sends a validated edit referencing
scene objects already held by Fresco. A camera or instance-transform edit can
reference the same mesh and material. The renderer owns the output image and
can keep its working buffers local. Delta size depends on the edit and on what
the receiving renderer has acknowledged. Initial scenes and new assets incur
their full transfer cost. Engines presenting an image can pass a capability
for that surface. Scene edits additionally convey the meaning of a change.

Fresco can offer frame generation to retained clients. Stable instance and
surface identity plus previous and current camera/object transforms give
screen-space motion for corresponding rigid surface points. Animated geometry
needs the two deformed positions or equivalent animation state. Reprojection
also requires visibility checks: newly exposed surfaces need fresh samples,
and moving lights or view-dependent reflections can change radiance with zero
surface motion. A generated frame must preserve the app's simulation and input
timeline. Motion vectors, history validation and synthesized presentation are
design work beyond the first path-tracing gate.

The initial renderer gate uses indexed triangles, two-sided diffuse surfaces,
a uniform environment light and a pinhole camera. Rays start at pixel centres.
At a hit, sample a cosine-weighted diffuse direction and multiply the path
throughput by reflectance. An escaping ray collects environment radiance.
Limit paths to two diffuse interactions; a further hit contributes zero.
Measure the full linear RGB image before display conversion. The independent
CPU integrator uses double precision and the same sample sequence. At 64
samples per pixel the per-channel absolute difference must be at most 0.016
and whole-image RGB RMSE at most 0.001. Exercise indirect light as well as a
light, material and camera edit. This gate targets the headless renderer.
The existing [Fenestra mesh experiment](fenestra.md#19c-retained-mesh-and-camera-experiment)
covers transport of indexed geometry and a solid-colour view. Physical materials
and lighting need their own negotiated wire representation before remote replay.

### Renderer boundary (proposed)

**Accepted name.** `fresco-3d` is the retained physical-scene subsystem of
Fresco and the name of its Rust crate. Its per-domain worker executable is
`fresco-3d-renderer`. The 2D renderer and compositor share only the viewport
contract with this subsystem.

Keep the 2D scene renderer responsible for its existing paths, glyphs, images
and window layout. Add one composition primitive: a private viewport surface.
The 2D tree supplies placement, clipping and stacking among its other nodes.
The existing compositor resolves the authorized surface, extent, colour space,
alpha convention and completion fence. A 2D application incurs no 3D worker
startup, GPU context or tracing reservation.

An app that requests a physical viewport receives an owner-bound Aqueduct
channel to an on-demand **3D renderer worker**. Portcullis and jaild launch the
worker in a distinct jail. Physical scene edits go straight to this channel.
Its interface owns meshes, materials, lighting, cameras and scene versions.
Its implementation owns sampling, acceleration structures, motion history and
image formation. The 2D renderer need not parse these types or link the path
tracer. A broker-issued opaque viewport capability links the two streams;
a 2D node that holds it can request composition but cannot map, export or
read pixels using it. For example, a CAD app can place normal 2D toolbars
above a 3D viewport and update the camera without republishing either tree.

Share the existing broker, device arbitration, fences, input routing and
compositor. A second compositor would duplicate window ownership and make
focus, stacking, and mixed 2D/3D frames harder to synchronize. The extra cost
of a separate 3D worker is a jail, a channel and a fenced surface handoff for
an active 3D domain. Record first-viewport startup, steady-state copied bytes
and edit-to-present latency independently. The initial delivery gate concerns
correctness and isolation; it sets no unmeasured latency target.

### Per-application renderer isolation and reserved memory

**Design target.** An application keeps its existing app jail. Fresco runs its
physical-scene renderer in a separate worker jail. The worker owns the app's
mutable scene, camera, materials, acceleration data, accumulation and motion
history. Windows belonging to the same authorized connection may share local
resources. Preserve the independent namespaces and worker jails of distinct
client/document trust domains, even under the same signed app. Open the worker
on the domain's first physical viewport. Another application always receives
a distinct worker and address space. The device broker owns GPU access, validates
submissions and assigns disjoint GPU mappings. The compositor imports only
completed output surfaces with read authority and an associated completion
fence. A worker can write its own next frame while the compositor reads the
last completed one. A resize or delayed render keeps that last frame visible.

**Existing boundary.** Production split Fresco starts a renderer per client
connection through Portcullis and jaild. One connection can own several windows,
and one app can open several connections. The signed worker runs as
`_fresco-render` with a required 512 MiB RSS ceiling. Shared UID does not
identify the originating application. Existing 2D scene edits already resolve
through the calling connection’s own window; the broker maps renderer-local
window handles to its global window table. Reuse that scoping for physical
nodes. Common entitlement accounting never grants access to a sibling
connection’s objects. The broker sizes and maps two shared
slots per window. Sizing a shared object leaves page residency to the kernel.
The separate F6 application GPU path caps aggregate broker staging at 1 GiB
and counts contexts per peer UID. These mechanisms bound demands. The headless
physical-scene test below exercises a single renderer in one host process.
See the [split renderer](fresco-f4-split.md), [F6 device channel](gpu-app-path-f6.md)
and [memory governor](atrium-memory-pressure.md).

**Ownership and admission.** Bind each renderer to an authenticated launch
identity for the application and persona, scoped to its desktop session. Obtain
that identity through the launch authority. Count all its connections, windows
and delegated document workers against the same grant. A renderer generation
scopes its resource handles. A broker must reject a handle from another owner
or a retired generation, including after reuse of a jail or window number.
Read-only shared assets can be deduplicated; mutable state and output storage
belong to their owner.

Before reporting a renderer ready, the broker must admit a declared minimum
working set for its chosen quality and dimensions. Keep separate figures for
the protected minimum, current backing and permitted maximum in each relevant
heap: CPU scene/history and scratch, shared output slots, and device buffers.
Charge a shared allocation once against physical capacity and record its
authorized mappings. Preserve headroom for the compositor and OS. Admission
must be atomic across applicable heaps and concurrent requests. Refuse or
negotiate a smaller configuration if the minima do not fit. Account for the
old and new surfaces together during resize. Above-minimum caches and sample
history may yield to pressure; protect admitted minima until release.

An admission ledger reserves **capacity**. To promise **resident backing**,
the allocating service must acquire and retain the required pages or
device-resident buffers before granting that promise. For RAM, use an
enforceable residency mechanism for the promised region; for device memory,
the driver must guarantee the specified heap and residency lifetime. On unified
memory account for shared physical pages only once. RSS ceilings, address
space mappings and allocation-size counters establish no residency guarantee.
Report which promise succeeded and clean up every partial allocation on failure.

On worker exit, application logout or forced restart, reject new work for the
old generation, retire or cancel outstanding GPU work, release compositor
imports and mappings, then return the actual backing and accounting grant.
Reuse requires proof that no old writer or device submission can still access
the storage. A restarted owner gets fresh or cleared backing and a new
generation. Reconstruct its retained scene from acknowledged state or request
a complete snapshot. Other apps keep their grants, history and last frames.

| Phase | Completion gate |
|---|---|
| 1. Two jailed renderers and capacity admission | On an Atrium guest launch two signed apps. Record app and renderer JIDs, launch identities, generations and grants. Give both the same local object IDs and different scenes. Move A's camera and check B's state and full framebuffer against its own reference. Reject a cross-owner output handle. With a deliberately small pool, fill A's share, deny an extra allocation or second connection seeking extra entitlement, and let B allocate within its existing guarantee and complete another frame. Record ledger balances and release to baseline. |
| 2. Back the guaranteed working set | Allocate supported RAM/device minima through their actual allocators. Inspect backing and the promised residency under pressure. Grow, resize and fault-inject an allocation failure while both clients render. A's burst must leave B's guaranteed allocation usable and the compositor progressing. Verify rollback in each heap. Report the evidence separately for RAM and each tested device heap. |
| 3. Revoke, restart and compose | Terminate A mid-frame with an outstanding GPU fence. Check that B continues rendering, A's last completed output remains safe until detached, stale capabilities cannot access new backing, and the old grant is reclaimed after the fence and mappings retire. Restart A and compare both full outputs with independent references. Repeat under the native R9700 driver before claiming device-enforced GPU isolation for physical scenes. |

### Engine extensions across the app and GPU jails

**Proposed production contract for retained 3D extensions.** The app-side engine adapter is ordinary code in the game or per-project editor jail. A renderer extension is immutable data: a manifest describing typed scene operations and their passes, plus SPIR-V modules. Its CPU-side host is the existing signed `fresco-3d-renderer` in a jail dedicated to that client/document trust domain. Its shader invocations execute in that owner's GPU context. Installing one copy of a bundle does not create a shared engine daemon. Clients belonging to different trust domains get separate workers, object namespaces, writable buffers, queues/contexts as provided by the backend, and temporal history.

| Boundary | Forward path | Return path |
|---|---|---|
| Launch and install | Portcullis requests the worker jail from jaild. Trusted bootstrap binds the owner, generation, budget, private scene endpoint and permitted immutable bundle revisions. The worker receives read-only access to those artifacts and a scoped Vulkan service endpoint. | Setup returns the granted capability set and limits. A game cannot select a sibling's worker by UID, pathname or a claimed app ID. Limen separately authorizes embedding into the parent window. |
| App adapter ↔ physical worker | On its private Aqueduct connection, the adapter negotiates an extension by identity, exact revision and operation schema. The worker returns connection-local bindings for supported operations. The app stages typed node SET/CLEAR edits and commits against an expected scene version. Bulk inputs require owner-authorized asset references. | The worker reports unsupported features or a bounded refusal, or acknowledges the newly published version and completion sequence. A camera move updates an existing camera binding. It sends neither shader code nor mesh data again. |
| Physical worker ↔ Vulkan | Platform-owned Rust code bounds and decodes each edit, resolves owner-local references, builds a candidate pass plan and binds resources allowed for each stage. It creates Vulkan pipelines from admitted modules, records dispatch/draw, barriers and copies, then submits through the Khronos loader and the Atrium ICD. SPIR-V entry points consume their bound parameters, buffers and images. | Completion or device loss flows back through the ICD. A fence is associated with this generation, scene version and output slot. A completed image can be handed to the compositor; a failed candidate leaves the last completed frame visible. |
| Vulkan executor ↔ device broker | On native RDNA4 the ICD uses Aqueduct GPU operations. A jailed executor translates work into the F6 protocol, and the device service checks the submission and constructs the hardware packets. Provision a distinct lower context for this owner/generation even where workers share a service UID. Only the device service owns the device FD. | The device completion or loss for that context returns to the executor and worker. The compositor receives a limited read/compose grant and completion fence. The game's scene channel receives status; the game needs separate authority for readback or general GPU work. |

**Package activation.** Built-in physical operations need no vendor bundle. For an installed engine bundle, pin the manifest, its module digests and dependency revisions for the lifetime of the worker generation. Treat signatures as provenance. Validate the bounded manifest and shader binaries in confinement, check stage interfaces against reflection, reject conflicting schemas and fail closed if a required validator or device capability is missing. The production path must resolve files from the verified immutable artifact. The existing proof-of-concept loader accepts directory paths and makes its external validator conditional on availability. Limit its use to trusted fixtures until these checks land. Device-specific compiled caches may reuse immutable artifacts when keyed by module, layout, specialization, backend and driver identity. Descriptors and mutable execution state stay owner-local. [Bundle loader](../../fresco-bundle/src/lib.rs) · [Vulkan pipeline construction](../../fresco-vulkan/src/pipeline.rs)

**Calling convention inside the worker.** The manifest maps an op schema to stage entry points, typed parameter/layout declarations, named resource slots with access direction, and maximum work and storage. For multipass effects it must also describe bounded pass dependencies, intermediate lifetimes and permitted previous-frame inputs. Order passes from that graph and reject unresolved dependencies, illegal aliasing or cycles within a frame. The worker chooses actual descriptors, dispatch extents within the admitted bounds, synchronization and allocation. The ordinary app-facing ABI exposes no Vulkan handles. Engine-specific CPU logic that generates edits stays with the engine in its own jail. Any future vendor-native CPU processor would require a separately confined worker and a bounded data interface before it could be supported. No native vendor library is loaded into the compositor, device broker or physical worker.

**Failure and revocation.** Charge staged edits, compilation, in-flight submissions, buffers and history to the original domain. Preserve transactional publication: success for the completed-frame contract requires matching device completion and successful output publication. A later asynchronous interface must distinguish acceptance from completion and display. On disconnect or loss invalidate all old bindings, stop admission, retire or cancel outstanding device use and compositor imports, then reclaim the backing. Reconnect negotiates a new generation and replays the scene. A shader validator or package signature cannot establish GPU isolation; the lower device mapping, broker-generated packets and scheduling/recovery are separate requirements. [F6 trust and completion model](gpu-app-path-f6.md) · [Native Vulkan executor](atrium-rdna4-vulkan-backend.md)

**Evidence and remaining gate.** The Hostkey desktop gate below proved the private app/worker channel and owned viewport with the scalar worker and a texture update. Host Vulkan replay and native F6 compute/draw gates verified separate pieces. The original §3.1 startup-loaded bundle and the [dynamic registration proposal](fresco-dynamic-bundles.md) describe different registration scopes; neither establishes this end-to-end physical-worker path.

1. Install a pinned two-pass fixture whose first pass writes an owner-local intermediate and whose second reads it. Two signed games select the same bundle and reuse the same local IDs with different input values. Record both worker JIDs, generations, bundle digests, negotiated backend and lower context identities.
2. Compare each displayed result to an independent reference. Change only A's parameter. Check its received edit, matching GPU fence and changed pixels, B's unchanged output, and zero shader/mesh retransmission on the warm edit. Repeat with a missing feature, wrong schema, foreign handle and over-budget request. Each refusal preserves the previous valid version.
3. Restart A with work in flight. Verify stale handles are refused, backend work and output grants retire before reuse, and B continues presenting. Run the complete chain on native hardware before claiming hardware isolation and a fenced zero-copy viewport for extensions. [Hardware acceptance plan](atrium-vulkan-delivery-plan.md)

#### Supported-host public two-pass bundle

The [retained colour package](../../bundles/retained-colour/manifest.json) describes a gain pass from scene to intermediate, followed by a channel permutation from intermediate to frame. The host build compiles both GLSL modules with glslang 16.3.0 and validates each with SPIRV-Tools for Vulkan 1.1. The F3X1 artifact holds the manifest and the two modules, each length-prefixed. The prototype admits exactly the reviewed shader byte sequences and pass interfaces. Other compiler output requires review of the resulting modules before admission.

With `vulkan-extension` enabled, the trusted host launcher supplies one artifact, its SHA-256 pin and the maximum physical-scene storage allocation on worker startup. After HELLO, private opcode 3 takes the 32-byte digest and little-endian u32 operation and schema. An exact match returns a 32-byte binding scoped to the owner token, generation and package. A SET for 0x6001 carries the binding and a finite f32 gain in [0,4]. Conflicting effect nodes fail the commit. The built-in path remains available when the app clears the effect. The completed GPU path runs the physical integrator and both admitted compute pipelines in one command buffer, with compute barriers between passes and a fence before host readback. The capture contains the resolved physical inputs, the graph with its effect binding, and the resulting linear image.

Run `sh scripts/fresco-extension-host-check.sh NEW_EVIDENCE_DIR` with the host Vulkan loader and ICD, glslangValidator and spirv-val on PATH. On macOS the gate accepts `FRESCO_VULKAN_LIB_DIR` for the loader directory. On the M4 Max the two workers each allocated 161,888 physical-scene buffer bytes under a 200,000-byte grant. Four completed frames (19,200 pixels) matched the independent two-region colour reference. A changed its gain with one 51-byte SET and zero mesh or shader bytes. B's image stayed identical. Wrong schema, missing grant, another worker's binding, wrong artifact pin and a one-byte storage grant were refused. A 70-triangle replacement exceeded the intersection-work limit and was refused before submission. A then committed its gain edit on the same connection. Receipts and the exact artifact are in `scratch/fresco-engine-extension-20261129/two-pass-final`.

This host gate uses trusted launch arguments, separate Vulkan devices in host processes, and fenced readback. The allocation number covers the physical-scene storage buffer, including its intermediate. The loader, pipelines, unrelated render targets and compositor allocations have separate costs. Signed package resolution, cross-jail bootstrap, native queue accounting, device-loss recovery and compositor import retirement have distinct acceptance gates.

#### Which games may activate an extension

**Distribution policy accepted 2026-11-29.** Keep the scenegraph format public. Choose one distribution mode for each renderer extension. A game declares which extension it needs; its declaration alone cannot authorize a vendor-restricted revision.

| Mode | What ships | Activation rule |
|---|---|---|
| Public | A built-in operation or an extension explicitly distributed for public use. | Any app with the relevant graphics grant may negotiate the supported operation. |
| Title-private (commercial default) | The extension is part of the game's signed Insula release. | The launch authority supplies the verified artifact from that title's installed tree only to its own worker. It is never globally registered by virtue of installation. |
| Shared, vendor-licensed | One independently signed, immutable renderer package, plus a vendor-signed grant for each authorized title. Use this mode only when the vendor permits shared distribution. | At launch Portcullis verifies the grant against the installed game's authenticated publisher ID and app ID, the extension identity and the permitted revision. It supplies the pinned artifact and binding to that launch's worker. |

For shared activation, bind the grant signer to the vendor responsible for the extension. Resolve the permitted revision to a verified digest before starting the worker. A grant for version A cannot silently activate an unlicensed update. Keep authorized revisions side by side when titles require them. Packaging metadata, a CAS digest, a copied grant or a client-supplied publisher string cannot independently give a worker access. Shared immutable bytes may deduplicate in Tessera. Scene objects, negotiated handles and writable GPU state remain scoped to the worker generation.

The unit of authority is the launched title. Scripts and mods inside its trust domain can exercise the interfaces the title exposes. This policy controls platform-mediated activation. Vendors and game publishers remain responsible for distribution rights under their agreements.

**Acceptance before shipping restricted activation.** Install two independently identified titles. Send identical extension requests from both. With a title-private package, only the bundled title succeeds. With a shared package and a grant for A, A succeeds and B is refused even after copying A's grant. Repeat with a different publisher claiming A's app ID, a mismatched revision and the wrong grant signer. Then give B its own valid grant and verify both workers render with the same installed artifact and disjoint state. A separate public extension must work for both under their ordinary graphics grants. The supported-host implementation and native evidence boundary are recorded below.

#### Signed commercial dispatch on the supported host

`sh scripts/fresco-commercial-host-check.sh NEW_EVIDENCE_DIR` installs clean, signed Insula fixtures through Opifex and passes each verified read-only descriptor over the worker's private bootstrap socket. The supervisor supplies the namespace, immutable digest and physical-storage grant. A worker with a declaration refuses startup on a mismatch. The public swizzle and the redistributable commercial preserve-channels implementation both claim operation 0x6001/schema 1. Discovery and dispatch are generation-local. No startup-wide last-loaded table participates.

On the M4 Max, four simultaneous workers ran the public, title-private and two independently vendor-granted shared titles. Each refused the competing digest and produced two independently checked 80×60 RGBA32F images. The second frame followed withdrawal of the shared title grant, refusal of a new admission, successful admission of the authorized sibling, uninstall of all four titles and collection of both on-disk objects. The eight GPU completions account for 38,400 checked pixels. The worker owns the descriptor through destruction of its renderer and outstanding Vulkan work. This backend waits for its fence before exporting pixels. The embedded viewport copies the completed texture. Native device-to-compositor imports need their own reference until release.

The guest acceptance supervisor resolves the attested title's lower mount and reserves physical storage per owner before sending the descriptor. The lower-mount checks below ran on FreeBSD. The R9700 public run below measured two live same-UID contexts and their resource charges. A signed commercial title on the device, a live compositor import and loss with work in flight still need end-to-end runs. A device-wide reset can interrupt both owners. The host profile admits three exact shader modules, one synchronous submission per worker and 200,000 bytes of physical-scene storage per admitted fixture. These limits cover the reviewed programs and their bounded dispatch. General third-party shaders, scheduling fairness, driver heaps and wider engine compatibility need separate evidence.

#### Device allocation and lower-mount checks

The physical extension worker creates one compute queue and one explicitly allocated Vulkan device-memory block for the integrator, intermediate and final plane. It selects a compute-capable Vulkan 1.1 device with no optional device features. The requested grant bounds the driver's aligned memory requirement before allocation, and each admitted context receives a monotonic `OwnerContextId` bound to `(owner_token, generation)` inside `DeviceBudgetLedger` (enforcing both per-owner grants and an aggregate ceiling). A bounded fence wait precedes storage reuse or readback. The context owns the verified package descriptor until the fence and device retire. On `ERROR_DEVICE_LOST`, the lost context's resources and budget charge retire cleanly so a replacement generation can recover; on any other failed terminal wait (such as `TIMEOUT`), the ledger quarantines only that `(owner_token, generation)`, preserves its resources and retains its charged bytes without poisoning live sibling owners. Vulkan driver-internal memory, scheduling and physical residency require device-level accounting, and a hardware device-wide reset can still interrupt sibling owners sharing the physical GPU.

On the host/simulator path (`cargo test` in `fresco-bundle`, `fresco-vulkan`, and `fresco-3d` including `--features vulkan-extension`), automated tests verify: (a) rejecting colliding public and restricted bundles claiming operation `0x6001`/schema `1` as well as duplicate op-IDs in `Bundle::load` and `load_bundle` (no global last-loaded winner), (b) rejecting restricted discovery/negotiation/submission on a public-only title without mutating committed scene state, (c) rejecting stale generation-1 handles and bindings after worker restart/generation roll without mutating scene state, and (d) two sibling owners sharing a `DeviceBudgetLedger` where owner A hits budget exhaustion, pending-fence `ERROR_DEVICE_LOST` recovery, and pending-fence `TIMEOUT` per-context quarantine while sibling B keeps its `OwnerContextId`, allocation, and exact pixel output intact. Physical R9700 runs remain required for native hardware budget refusal with a live sibling, hardware in-flight loss/reset, and live compositor-import release.

On an M4 Max, `scripts/fresco-device-owner-host-check.sh` admitted the 161,888-byte requirement exactly and refused 161,887 bytes. A real unsignalled submission from owner A was observed before retirement. The test submitted work to B, retired A, checked B’s 4,800 pixels against its previous frame and a reference, then checked a fresh device. The public worker gate also starts a replacement generation with the same owner token and rejects the old extension binding before accepting replay.

`scripts/fresco-renderer-mount-vm-check.sh` ran against a disposable arm64 FreeBSD 16.0-CURRENT guest, kernel `atrium-os-9f2eed03a36c`. A writable nullfs lower was refused. A read-only lower returned the signed artifact, an installed update invalidated admission from the stale mount, and a fresh lower resolved the new revision. The independently held original descriptor stayed readable after uninstall. The guest ran the Opifex resolver. The device-fence and pixel receipts are from the development host. The R9700 checkpoints below cover public F6 contexts and completed fences. External-memory compositor release remains open.

#### RDNA4 compiler check for the retained worker

The Vulkan 1.1 worker and the native compiler consume the same physical integrator module. The storage buffer starts with six 16-byte header rows, then reserves four rows for each of 128 triangles. The first image starts at byte 8,288. The host validates the triangle count, extent, samples and bounce limit before dispatch. Vulkan 1.0 headless devices use the same source compiled for their SPIR-V environment.

The native compiler produced 1,311 dwords for the integrator, 88 for the exposure pass, 77 for the public swizzle and 73 for the title-private/shared preserve pass. The three effect modules came from the signed-title fixture packages. Run `cargo test --release --locked --manifest-path atrium-rdna4-oracle/Cargo.toml --test jobs retained_physical_integrator_compiles_for_rdna4` to check the shipped integrator. On the M4 Max the five physical reference images covered 24,000 pixels with maximum absolute error below 0.0000006. The public and signed commercial gates also passed on the revised shader. Module digests, compiler output, image metrics and owner-fence receipts are in `scratch/fresco-engine-extension-20261129/rdna4-integrator`.

#### Native executor admission for the public two-pass fixture

The native executor recognizes the exact SPIR-V bytes of the integrator, exposure and two final colour programs. The public program swaps red and blue. The redistributable title-private and shared vendor fixture preserves channel order. Both final programs read one exposure pixel and write one output pixel at the same index. Opifex verifies the title dependency and the worker registers its pinned implementation. Checked Aqueduct uploads authenticate the supplied bytes and run the ordinary shader validator. The executor retains the original reviewed source for this profile and checks each pipeline's workgroup size and storage binding. The scalar constant-store profile continues to use its own address proof.

One retained command buffer binds a single owner-local storage window. It must run the three stages in order, with compute-read/write visibility between them and a final shader-write to host-read dependency. The executor reads the live 96-byte header through F6 while holding the same context lock used for buffer writes, resource deletion and submission. It checks width, height, samples, bounces, triangle count, intersection work, exact workgroup counts and space for both image planes before issuing work. Each validated frame runs the integrator, exposure and one admitted final program. All leave the header and geometry intact. F6 receives three dispatches with barriers and answers with the matching completion fence.

Run `sh scripts/fresco-native-executor-host-check.sh NEW_EVIDENCE_DIR` with glslangValidator, spirv-val and the Vulkan loader. On macOS set `FRESCO_VULKAN_LIB_DIR` to the loader directory. Set `GPUSIM_RDNA4_RUNNER` to the executable built by `cargo build --release -p gpusim-rdna4 --bin gpusim-rdna4-run` in the sibling gpusim checkout to replay the five public frames and eight signed-title frames as machine code.

The host ran two public workers and a replacement through the Vulkan loader, Atrium ICD and checked Aqueduct sessions. GIR interpreted the admitted stages, and the independent fixture oracle checked every final pixel. Replaying the resulting F6 command streams and RDNA4 binaries on gpusim `b035966` matched all 24,000 final and 24,000 intermediate pixels, the input prefix, allocation padding and all five completion words. A one-byte-short descriptor, excess intersection work, a missing dependency and a reordered pass were refused. Receipts are in `scratch/fresco-engine-extension-20261129/native-final`.

A disposable arm64 FreeBSD guest ran `tier3_rdna4::device::retained_reads_live_device_header_before_submit` from the `aqueduct-gpu-host` library tests. A test F6 peer observed reads of the selected slot at nonzero offset. An invalid header produced zero submissions. A corrected header yielded the expected records and fence 1. A reply for a different slot ended the context before another submit. The transcript is in `scratch/fresco-engine-extension-20261129/native-freebsd-f6/gate.log`.

The same native loader gate runs the Opifex signed-release fixture. Four concurrent workers render the public swizzle, two independently granted shared titles and a title-private preserve bundle. Each refuses the competing digest. After the first frame, Opifex withdraws one grant, denies a fresh admission for that title, permits its sibling and collects the uninstalled artifacts. All four active workers finish their second frame from their original pin at half the initial gain. Every second image must change. The signed-title oracle checks 38,400 final pixels. The simulator checks both image planes, scene buffers and fence words for all eight submissions. Receipts are in `scratch/fresco-engine-extension-20261129/native-commercial-final/signed`.

The native renderer's signed one-shot manifest requests `graphics = "vulkan-socket"`. Its only capability mount is the read-only Aqueduct broker directory. The ICD can connect to its own executor there. The executor separately holds `gpu.access` for F6. On a commissioned disposable guest, run `sh scripts/vaahana-amd64-dev/vulkan/stage-retained-worker.sh FRESCO_3D_RENDERER VERIFIED_NATIVE_VULKAN_KIT NEW_BUNDLE_TREE` with the extension-enabled worker. The stage includes the loader, ICD and discovery JSON inside the bundle and prints the launcher's dry run. Sign the staged tree with the enrolled fixture publisher using `opifex pack TREE --sign KEY`, install the signed renderer and executor trees with `(umask 022 && opifex install TREE)`, then check that their installed roots and `libexec` directories are root-owned and traversable by the respective worker UIDs. Keep the signing key and evidence directory private. Run `portcullis policy grant --system org.atrium.fresco.path-worker` on the disposable guest. The gate's worker rule allows `_frescod` to launch two instances as `_fresco-render`. Before sending START, reuse `fresco-3d-gate-host::bootstrap`: it attests the live jail and its root-owned scratch directory, then sets that overlay directory to mode 1777 so the worker can create its private evidence directory. The F6 authority kit built by `package-f6.sh` includes the updated launcher, the policy merge for the read-only Aqueduct mount, the manifest and the staging script. Verify its hashes before commissioning the guest.

The FreeBSD guest workload is the `fresco-3d-gate-host` binary built with `guest-gate`. Run it as the guest supervisor with `--native-public PUBLIC_F3X NEW_EVIDENCE_DIR --observe`. It accepts only the 4,201-byte public bundle with SHA-256 `20f115ece22c0e5c485b6e028e1ba74990d301719671067184f4b51411c33fa9`. This fixture passes an authenticated descriptor directly. The signed public/private/shared release test above exercises title admission.

The driver launches two signed workers as the same UID, attests their distinct jails and RSS rules, and verifies five complete 80×60 RGBA32F planes across three worker instances. A's camera move shifts the quad edge from column 40 to 60. B commits unchanged after A's post-fence disconnect. The replacement refuses A's old handle, negotiates a new binding and renders its initial scene. The receiver trace must show one 62-byte camera edit and a 42-byte commit on A and only the commit on B. The supported-host rehearsal passed on Apple M4 Max. The guest driver also requires the Atrium AMD ICD device identity. With `--observe`, collect live broker context, fence and per-owner allocation counters when `a-b-live`, `b-live` and `b-c-live` appear in the new evidence directory. Create the corresponding `a-b-observed`, `b-observed` and `b-c-observed` files within 150 seconds at each checkpoint. Capture a baseline before launch and final counters after exit. Raw requests, replies, images, worker device records, JIDs and teardown records stay in the evidence directory. In-flight loss and compositor-import release require separate observations.

On the rebooted CPU-only FreeBSD guest, the installed worker ran in JID 12 with real and effective UID 65011. The read-only Aqueduct mount exposed the broker's live socket inode 802566 inside and outside the jail. Both direct GPU device paths were absent. The operator retained the mount, broker and teardown receipts in the Vaahana Hostkey capture `retained-e2a23aa63/preflight-o551l5uo`. The [F6 broker diagnostics](gpu-app-path-f6.md#g2-the-broker-protocol-for-app-gpu-work-built-in-review-with-fresco) associate completed fences with a live GPU VM and its page-rounded session charge.

The first physical attempt booted the R9700 and attested both signed jails. Instance creation stopped before a GPU submission. A CPU-only follow-up read both Vulkan libraries under the renderer UID and received a permission denial reading the discovery JSON. Its trace found the expected discovery path. The staging script now explicitly creates each public ancestor of the ICD and broker paths with mode 0755 even under umask 077. The operator restored both PCI functions after the attempt. Captures are `retained-e2a23aa63/physical-m4umbypl` and `preflight-yxsuf598`.

#### R9700 public renderer and post-fence recovery

On 29 November 2026 the commissioned FreeBSD 16 amd64 guest ran the public F3X bundle through the released native ICD, jailed Aqueduct executors and the R9700. The fixture supervisor was `4371e92c0`, the signed render worker was `b56526ef8` and the GPU service, ICD and executor came from `e2a23aa63`. Two renderer jails shared effective UID 65011. A moved the quad edge from column 40 to 60 with one 62-byte camera edit and a 42-byte commit. After A disconnected at its second completed fence, B stayed in its original jail and produced an identical frame. Replacement C rejected A's previous handle and recreated A's first frame. Independent review decoded all three request/reply streams and compared all 24,000 RGBA32F pixels with the analytic reference and the corresponding M4 planes. All matched byte-for-byte.

| Checkpoint | Render JIDs | Kernel GPU VMs | Live buffer objects |
| --- | --- | ---: | ---: |
| Before launch | — | 0 | 0 |
| A and B | 11, 12 | 2 | 12 |
| B after A disconnected | 12 | 1 | 6 |
| B and C | 12, 15 | 2 | 12 |
| After teardown | — | 0 | 0 |

Each frame completed three dispatches and a fence. The kernel recorded five interrupt retirements, zero failed fences, VM faults or hangs. Each worker reported a 161,888-byte storage allocation under its 200,000-byte grant. This run recorded the kernel's live object counts. The operator restored the GPU and audio PCI drivers, verified the host lock, and removed the disposable disk. The evidence archive in Vaahana's `target/atrium-hostkey-amd64/retained-e2a23aa63/physical-djg1aot6` has SHA-256 `cd4cf152bfa2eef16b94ee0962dad5d708e756cbc3a39d72360e4dfb800d5f2d`.

A second run used the accounting-enabled service from `20a8962e7` and the same public artifact. The stock-device preflight exposed the guest's read-only shader cache at the path expected by that service before reboot. The service opened each F6 session with zero charged bytes. Each of the five completed fences recorded **180,224 bytes** for its session, including page-rounded buffers and code. The worker's scene allocation was 161,888 bytes. The fixed submission ring, fence page, staging and driver metadata are outside the F6 charge.

| Render worker | F6 context | VM fd in frescod | Completed fences |
| --- | ---: | ---: | --- |
| A | 1 | 42 | 1, 2 |
| B | 2 | 54 | 1, 2 |
| C, after A exited | 3 | 42 | 1 |

All three executor connections had peer UID 65015. `procstat -f` showed both VM descriptors in service PID 512 while A and B overlapped. B retained fd 54 and its charge across A's exit. C had a new context serial when the service reused fd 42. The five output planes again matched the oracle. Kernel VM/BO counts returned to 0/0, and the operator restored the PCI functions and released the reservation. The guest archive in Vaahana's `target/atrium-hostkey-amd64/retained-accounting-20a8962e7/physical-h86c44xp` has SHA-256 `26fa24884411e38816a4471e4e9dbb0509653bb7ef16f2631f3b780bf6b61033`.

Remaining device gates include native budget refusal with a live sibling, loss while a fence is pending and release of a live compositor import. The current embedded viewport copies pixels. The redistributable vendor-shared and title-private fixtures have supported-host and RDNA4 simulator receipts. The Godot producer ran on its supported development host. Native editor and wider engine claims retain their own gates. [Native executor and device gates](atrium-rdna4-vulkan-backend.md)

### Headless physical scene gate

The retained scene in `fresco-render-core::physical` uses the window protocol’s
indexed `MeshParams`. Its pinhole camera views a neutral floor and a coloured
panel lit by a uniform environment. Each quad consists of two triangles.
`HeadlessRenderer::trace_physical` dispatches a Vulkan compute shader with a
persistent storage buffer and reads back linear RGBA32F for verification. The
scalar f64 CPU oracle intersects planes and tests oriented edges. The shader
uses Möller–Trumbore intersections. Both consume the same deterministic random
variates. They share scene input, with independent intersection and transport
code.

With a compute-capable Vulkan device selected, run from the repository root:

```sh
cargo run --release --locked --manifest-path fresco-render-core/Cargo.toml \
    --example physical_scene -- scratch/fresco-physical-scene/results
```

The gate writes both linear readbacks, display previews and `metrics.txt`. It
checks each pixel of five 80×60 images at 64 samples per pixel: one and two
diffuse interactions, a panel-material edit, a camera move and light off.
Scene settings occupy 96 bytes in the mapped GPU buffer per render. The first
four triangles occupy 256 bytes. The panel edit rewrites two 16-byte albedos;
the camera and light edits write zero triangle bytes. These counts measure
host writes into the Vulkan scene buffer. The physical scene is supplied
in-process in this gate. The earlier 123-byte camera measurement is for the
Fenestra solid-mesh protocol and includes its window-stream framing.

On the Apple M4 Max using MoltenVK 1.4.1, all five images passed. The main
two-bounce frame's maximum absolute linear channel error was 5.52×10⁻⁷ and its
RGB RMSE was 3.59×10⁻⁷. Across all five frames the largest error was 5.95×10⁻⁷.
Turning off the environment produced zero radiance everywhere. Changing only
the panel material changed the measured indirect colour on 434 floor pixels.
At (38,35), 22 of 64 samples followed the floor → panel → environment path.
The measured extra RGB radiance of [0.166320, 0.026256, 0.010983] agrees with
the product of the two reflectances, environment radiance and path fraction
to six decimal places. The native Atrium R9700 ICD and cross-jail physical
scene transport each need separate acceptance.

### Camera delta and image acceptance (proposed)

The physical channel uses Aqueduct framing and the existing scene-node
set/clear vocabulary inside an owner-bound viewport. The initial transaction
supplies two indexed meshes, a surface binding for each mesh with its diffuse
linear RGB reflectance, one environment with linear RGB radiance, and one
pinhole camera with origin, lower-left corner and horizontal/vertical image
plane vectors. Give each a stable local node ID. A camera edit replaces only
the value of the existing camera node. A viewport is a leaf in the 2D tree;
its mesh and camera IDs have meaning only inside its owning 3D namespace.
Negotiate this capability before sending physical records. Unsupported peers
return an explicit unsupported result; remote Fenestra negotiation has a
separate gate.

Stage edits within a bounded transaction. At present/commit validate the
owner, expected scene version, node kinds, references, work limits, and the
complete reachable set before exposing a new version to the renderer.
Clearing a mesh with live bindings must fail unless the transaction also
removes or repoints them. Reusing an ID for another kind requires clearing its
old dependencies. Reject incomplete transactions and retain the last committed
image. A disconnect drops uncommitted edits. An ACK names the committed
version; its output fence identifies the completed frame. Reconnect to a new
generation requires a fresh scene snapshot. Return foreign or stale references
as unavailable without exposing another app’s object metadata.

1. Launch two separately signed apps on FreeBSD through Portcullis. Record
   their app and renderer JIDs, authenticated owner bindings and disjoint
   output grants from the trusted side. Give them overlapping local node IDs
   and visibly distinct content. Use the existing 80×60, 64-sample, two-bounce
   panel and floor fixture for A. Keep its original red material, geometry and
   lighting constant for **both** camera poses; the prior headless example's
   saved camera-moved image used a green panel, so recompute the CPU references.
2. After the initial scene is acknowledged, send only a replacement of A's
   camera and its commit for the moved pose. At the renderer endpoint, count
   bytes actually read from and written to the attributed app socket. Report
   setup, initial upload and camera-only edit separately. In each phase break
   out requests, commits, replies and any asynchronous events, by direction.
   Include each Aqueduct envelope's 10-byte header and encoded payload. Publish
   the update alone and the whole edit through acknowledgement. Identify any
   passed descriptors or out-of-band payload bytes separately. Verify there
   was no mesh, material, light, bulk payload or framebuffer on the edit path.
   Keep renderer-to-compositor traffic and GPU writes as separate measurements.
3. Obtain the completed linear RGBA image for each version from the trusted
   test harness without granting either app a readback capability to the
   other's window. The independent f64 tracer uses fixture geometry and the
   two prescribed poses. Check all 4,800 pixels per frame, opaque alpha and
   finite channels, using the existing max channel error 0.016 and RGB RMSE
   0.001. Require A's expected silhouette movement and stable background,
   B's unchanged scene and framebuffer, and zero geometry re-upload for A's
   camera edit. Verify a foreign or retired handle gives no state, pixels or
   mutation. Check ordinary 2D-only rendering starts no 3D worker.
4. Keep the receiver transcript, raw frames, CPU results, phase byte counts,
   JIDs, allocator counters, device/backend identity and cleanup evidence. A
   captured jailed update replayed on a host GPU verifies transport and replay
   separately. End-to-end acceptance requires the running jailed path to
   produce the measured frame from the accepted version.

### Two-app jail gate implementation

The `fresco-3d` gate supervisor provisions two private socketpairs and uses
Portcullis to launch two signed apps and two instances of the signed
`fresco-3d-renderer`. Each app receives only its connected endpoint.
The trusted supervisor uses a separate control descriptor to synchronize the
canary tests. The worker implements the physical channel using Aqueduct's
ten-byte envelopes, indexed meshes, surface bindings, a uniform environment
and a pinhole camera. Each successful commit renders in its worker before the
app can observe completion. Captures for the gate stay inside the worker jail
until the trusted supervisor exports them. Application replies carry a version
and completion sequence.

The first guest backend is a scalar f32 diffuse path tracer. Its triangle
intersection and integration are independent of the gate's f64 plane/edge
reference. The verifier selects the prescribed poses independently from the
worker and checks every pixel. It also reconciles received bytes with the
semantic record ledger. A supplemental Vulkan gate reads the worker's actual
committed snapshots, draws both camera poses and B's control frame, compares
them with the same references, and records geometry upload counts.

Build all four guest executables on the host using the matched FreeBSD sysroot.
The package script takes the release directory and a new archive path. Run the
guest script in a disposable commissioned desktop with Portcullis, jaild and
Opifex; the script prints its private evidence directory.

```sh
cargo build --release --locked --target x86_64-unknown-freebsd --manifest-path fresco-3d/Cargo.toml --features guest-gate --bins
sh scripts/vaahana-amd64-dev/package-physical-scene.sh "$release_dir" "$new_archive"
# Inside the guest after extracting the verified archive:
sh "$kit/physical-scene-gate.sh" "$kit"
# On a Vulkan-capable host, using the exported guest evidence:
cargo run --release --locked --manifest-path fresco-render-core/Cargo.toml \
    --example physical_jail_replay -- "$run/worker-a" "$run/worker-b" "$comparison" "$replay_output"
```

The grant for this gate is a reservation of logical retained-scene capacity,
with separate staging and committed budgets. The test supervisor binds its two
grants to the attested app instances and their JIDs. Enforcing a long-lived
entitlement across additional launches by the same app/persona belongs in the
production broker. The gate checks each jail’s RSS ceiling independently. Resident RAM, GPU memory guarantees and the general desktop viewport
attachment described above require their own integration gates.

#### Hostkey acceptance on 2026-11-29

Hostkey built source `137f829e4` against the commissioned guest's FreeBSD
16.0 amd64 sysroot. The stock Vaahana guest passed all 11 checks. A and B ran
as UID 1001 in distinct app jails (JIDs 11 and 12); their `_fresco-render`
workers ran as UID 65011 in JIDs 13 and 14. The kernel reported a 128 MiB
RSS ceiling on each jail. Each app had a 2,048-byte logical grant (1,024
committed and 1,024 staged) from a 4,096-byte test pool. Before launch the
guest observed Forum running with zero 3D workers.

| A's phase | Node records to worker | Other bytes to worker | Bytes back to app | Total across app socket |
|---|---:|---:|---:|---:|
| Negotiate viewport | 0 | 10 | 34 | 44 |
| Install and commit initial scene | 282 | 42 | 26 | 350 |
| Move camera and commit | 62 | 42 | 26 | **130** |

The 62-byte SET includes the 48-byte camera value, its node wrapper and
Aqueduct header. No mesh, light, material, output pixels or file descriptors
crossed this socket for the camera edit. The negative controls and supervisor
traffic are outside these three phases. Checking both raw byte streams against
the worker's per-record ledger reproduced the totals.

All six 80×60 linear RGBA frames agreed with the independent f64 reference.
For A's moved view, maximum absolute RGB error was 5.52×10⁻⁷ and RMSE
1.95×10⁻⁷. The silhouette changed at 803 pixels. B's retained graph and
resolved snapshot were byte-identical through the edit, as were all 76,800
framebuffer bytes. Both apps checked their private namespaces after the two
initial frames existed. A's use of B's viewport capability was refused.
A subsequent over-grant transaction preserved A's committed version, and B
then added a surface binding within its own grant. All four jails and mounts
were gone at teardown; the supervisor recorded zero scene bytes in use.

The two initial and two camera-control snapshots from those jails also passed
the Vulkan replay on an Apple M4 Max. Moving A's camera rewrote zero triangle
bytes; its GPU frame's maximum RGB error was 5.52×10⁻⁷ and RMSE 3.53×10⁻⁷.
The guest result above used the f32 worker backend. Native R9700 execution and
general desktop viewport attachment remain separate gates.

The exported guest archive SHA-256 is
`1e81dc9e6a9d9054cb569fafcecf6ab9da041684e3a2baba394acb0725adbc6b`.
Independent review verified the 56 guest receipt files against the archive,
decoded the bilateral byte streams and recomputed errors from the raw frames.
The operator retained the evidence in the Hostkey capture
`physical-scene/receipts/capture-3gxm7zc0` and the lifecycle log in
`physical-scene/session-yez5ggj3`.

#### Physical viewport in an app window

The app owns a normal Forum Document window and connects to Fresco from its
app jail using the signed `graphics = "fresco-socket"` capability. This
mounts the ordinary client socket directory and requests zero devfs actions,
which also permits a one-shot app instance to open its own window. Its
physical-scene worker receives a separate embed-only Fresco
connection. A trusted binder associates the worker's child surface with the
parent using their private embed tokens. Each pair belongs to a distinct
launch. A parent may place its toolbar alongside the viewport. It receives
the scene commit acknowledgement while the completed image travels directly
from the worker to its own 2D renderer.

For this desktop gate the worker converts its opaque, linear 80×60 frame to
RGBA8 sRGB. It publishes a texture on the first commit and updates its region
on subsequent commits. Each full update has 19,200 texel bytes on the display
connection. The app-to-worker camera delta and the Fenestra network stream
are separate measurements. The whole-desktop Fenestra session replays the
child's textured surface at the placement supplied by the compositor. The
physical scene and its path tracer stay in the guest.

Run two signed parents and their two scene workers on the commissioned
desktop. Record the trusted global parent and child IDs at each binding,
then expose both slots side by side. Keep the same Fenestra viewer connected
across the two captures. A remote click on A's camera button triggers one
camera edit. Each capture must show each 80×60 child at (16,40) within its
own parent, with matching Forum and Fenestra placement. Compare both crops
on the guest scanout and the viewer's 800×600 desktop. Require identical
local and remote RGB bytes in each crop and a match to the independent f64
scene reference after sRGB encoding (maximum one RGB code, RMSE ≤0.5 codes).
At least 500 displayed A pixels must change and every B pixel must remain
identical. Retain both full desktop PNGs, the scene traffic and denied
cross-owner requests alongside the identity, layout and cleanup records.

Build the four scene binaries above and the `opifex`, `portcullis` and
`portcullisd` binaries from the same checkout and 16.0 SDK. Pass the
Portcullis products directory as the third argument to
`package-physical-scene.sh`. On the disposable commissioned guest, install
the verified kit with `sh "$kit/viewport/install-portcullis.sh" install`,
then cleanly reboot. The helper adds the ordinary Fresco directory to
jaild's read-only mount allowlist and records the installed binary hashes.
Run `sh "$kit/physical-scene-gate.sh" "$kit" viewport`. The supervisor writes
its evidence directory to the console. Under its `run/` directory,
`viewport-ready` holds A and B at version 1. Use Forum to tile their windows,
then record the current geometry with `"$kit/bin/fresco-3d-gate-host"
--viewport-geometry`. Capture both desktops before creating `before-captured`.
After `input-ready`, send the click over the open viewer connection. Wait for
`viewport-updated`, capture both desktops again, then create `after-captured`
to allow the remaining denial and teardown checks. The held captures, viewer
reports and measured geometry are inputs to
`python3 scripts/vaahana-amd64-dev/verify-physical-viewport.py "$captures" "$comparison"`.

#### Hostkey desktop acceptance on 2026-11-29

The signed two-window fixture at `c3428ac52` passed 13/13 after the
commissioned FreeBSD 16.0 desktop passed 17/17. This first run used the
public account database in the compositor jail for service identity lookup.
Forum tiled the two 400×418 Documents. One authenticated TCP Fenestra viewer
sent a left click at desktop (156,131), which A received at window-local
(156,69). The desktop retained Forum's top bar and dock throughout.

A's 62-byte camera SET, 42-byte commit and 26-byte ACK were the only
physical-scene records in that edit. The worker published 19,200 texture
bytes (19,259 encoded display-connection bytes); A separately sent 393 bytes
on its window connection to repaint its controls. All four 80×60 crops
matched the f64 sRGB reference and guest scanout exactly. A changed at 2,629
displayed pixels. B stayed at version 1 with its entire parent raster and
viewport byte-identical. Forum alone repainted its two-pixel focus border.
The foreign attachment and foreign viewport requests were denied, all four
fixture jails and their surfaces were removed, and zero scene bytes remained
allocated. The independent review replayed all four crops and reconciled
102 exported files in `physical-viewport/receipts/session-u6405ldk`, archive
SHA-256 `1897bbe89fa53585600db6f265347d164f2b8aa218940d57d20798367fafd9b1`.

The second Hostkey run at `f3ccd20fc` used the trusted service launcher.
After a clean reboot its nine identity checks passed. Inside the running
Fresco jail, all four public and private account file paths were absent.
The launcher supplied the UIDs for Portcullis (0), Limen (65022) and
Fenestra (65057) from the guest host's accounts. Limen alone could bind a
viewport. The purpose checks also exercised an ordinary app user.

The desktop passed 17/17 and the signed viewport gate passed 13/13. One
authenticated Fenestra connection delivered 14 frames with zero decode
errors. The click in A again used 130 bytes through acknowledgement and
changed 2,629 displayed pixels. All four viewport crops exactly matched the
independent CPU reference and guest scanout. B's full parent and child rasters
stayed byte-identical through A's move. The 119-file guest archive for
`physical-viewport/receipts/session-3uszcq7m` has SHA-256
`6fa8fd4d6b89877332c41154fe36655bba7fbea5a821c7972396adfc124deeff`.

The following layered diagram and phased plan describe the original renderer
proposal. For the current native driver and application Vulkan capability gates,
see the [Vulkan delivery plan](atrium-vulkan-delivery-plan.md).

## 0. The layered model

```
   ┌────────────────────────────────────────────────────────┐
   │  App                                                   │
   │    emits scenegraph commands over Unix socket          │
   │    (rectangles, paths, textures, glyphs, transforms,   │
   │     plus high-level ops: GLOBAL_ILLUMINATION, etc.)    │
   └────────────────────────────────────────────────────────┘
                              │   ── Top contract: Atrium scenegraph protocol
                              │      Stable, ours, small (~50-200 ops).
                              ▼
   ┌────────────────────────────────────────────────────────┐
   │  fresco-server (host shim — thin)                      │
   │    • protocol I/O (sockets, framing)                   │
   │    • scene CAS state, delta-uploads to GPU buffer      │
   │    • text shaping (rustybuzz/swash), asset upload      │
   │    • input event handling                              │
   │    • registers loaded extensions; per frame dispatches │
   │      ONE compute pass + ONE render pass                │
   │    NO per-op host code in the per-frame critical path  │
   └────────────────────────────────────────────────────────┘
                              │   ── Per-frame host→GPU traffic:
                              │      ~tens of bytes (frame counter +
                              │      structural deltas). See §3.6.
                              ▼
   ┌────────────────────────────────────────────────────────┐
   │  Engine extensions (SPIR-V bundles, GPU-resident)      │
   │    ├─ atrium-core (built-in): rect, path, texture,     │
   │    │   glyph, transform                                │
   │    ├─ ueke      (loadable): UE op set                  │
   │    ├─ godot     (loadable): Godot op set               │
   │    └─ vendor    (loadable, signed): RT, neural, etc.   │
   │                                                        │
   │  Each extension ships:                                 │
   │    • compute-shader fragments (per-op processing       │
   │      during the per-frame traversal pass)              │
   │    • render pipelines (vertex+frag for the op's draws) │
   │    • manifest (op IDs, dependencies, GPU resources)    │
   │                                                        │
   │  The extensions ARE the GPU runtime; the host shim     │
   │  composes them into a per-frame compute kernel + a     │
   │  per-frame indirect-instanced render pass.             │
   └────────────────────────────────────────────────────────┘
                              │   ── Bottom contract: Vulkan + SPIR-V
                              │      Stable, theirs (Khronos), large.
                              ▼
   ┌────────────────────────────────────────────────────────┐
   │  Vulkan driver                                         │
   │    Atrium ICD and native AMD driver on RDNA4           │
   │    Host test examples: RADV on Linux, MoltenVK on Mac  │
   └────────────────────────────────────────────────────────┘
```

Two API contracts that face stakeholders:

- **Top contract (us → app developers): Atrium scenegraph protocol.**
  Small. Stable. Curated by us. Apps targeting Atrium write
  against this and only this.
- **Bottom contract (us → GPU vendors): Vulkan.**
  Large. Stable. Curated by Khronos. Vendors are already
  shipping Vulkan drivers; we don't ask them to do new work.

Two boundaries inside our own implementation:

- **Host↔GPU boundary**: ~tens of bytes per frame (frame counter +
  scene deltas). See §3.6 for the v1+v2 benchmarks that locked this
  shape.
- **Host shim ↔ extension bundle boundary**: SPIR-V + JSON
  manifest. No host-loadable code; no dlopen of arbitrary `.so`.
  See §3.1.

Everything between the two outward-facing contracts is
implementation. We can rewrite it freely without breaking either.

## 1. Why the top boundary is at the scene level

Apps emit scene structure ("a rectangle here, this text glyph there,
this transform"), not GPU commands ("bind this pipeline, set this
descriptor set, draw 6 vertices"). This is the original Fresco bet.

Direct consequences (mostly wins):

- **App developer surface is tiny.** Writing a Fresco app is closer
  to writing CSS than writing OpenGL. The whole atrium-edit-socket
  app is ~600 lines; the Vulkan equivalent would be 5-10k.
- **Composition is first-class.** The window manager doesn't stitch
  finished buffers from N processes; it operates on one
  scenegraph. Effects (drop shadow, blur, animation) are scenegraph
  ops, not "ask each app to render to a buffer then composite via
  Vulkan."
- **Network transparent by construction.** The protocol IS the
  API. Forwarding it over TCP gives you remote display with no
  X11-style "we kludged remoting in" architecture.
- **Security: apps never touch GPU memory.** No DMA-BUFs handed
  across process boundaries; no "compromised app reads another
  app's textures via dangling buffer handle." The compositor owns
  all GPU resources.
- **Verifiability.** Same scenegraph rendered offline in CI =
  pixel-identical to what the user sees. Golden-image tests work.
- **Backend-uniform.** Same client runs against tiny-skia (today's
  CPU rasterizer), against fresco-gpu-vulkan (planned), against a
  remote rasterizer. No app changes.

Direct consequences (real costs):

- **The renderer defines the physical scene vocabulary.** Engines needing
  custom shader pipelines can use the application Vulkan path (§4).
- **The server's render loop is a contention point.** Fifty
  animating apps → server is the bottleneck. Mitigated by per-app
  GPU contexts inside fresco-server, parallel scenegraph traversal,
  etc., but that's our problem to solve.

## 2. Why the bottom boundary is Vulkan

The natural temptation, having decided "apps see scenegraph," is to
push the abstraction all the way down: design our own device-
independent IR, ask vendors to implement backends for it. Don't do
that. **At the bottom we use Vulkan + SPIR-V, not a competing IR
of our own.**

A host Vulkan implementation lets us run Fresco independently of Atrium's
native driver. On AMD hardware in Atrium, the mediated ICD, compiler and
FreeBSD driver implement the supported Vulkan profile. The delivery plan
tracks individual capabilities through CPU and physical-device acceptance.

## 3. The middle layer: engine extensions

Between the two stable contracts lives the engine extension layer.
This is where the "do it for me" part of the high-level scenegraph
gets fleshed out.

For retained 3D, the [worker and GPU jail contract](#engine-extensions-across-the-app-and-gpu-jails) specifies where the bundle is activated and who owns each interface. The original startup composition model follows.

### 3.1 The shape of an extension

An engine extension is a **SPIR-V bundle** loaded into fresco-server
at startup. It is NOT a shared library. There is no host-loadable
code; there are no per-op host callbacks; nothing in the extension
runs on the CPU per frame.

A bundle is a directory (or a single archive) containing:

```
my-extension.spvbundle/
├── manifest.json            # op IDs, entrypoints, resources, deps
├── compute/                 # SPIR-V compute shaders (per-op processors)
│   ├── op_rectangle.spv
│   ├── op_path.spv
│   └── ...
└── pipelines/               # SPIR-V vert+frag pairs (per-op render pipelines)
    ├── pipe_rectangle.vert.spv
    ├── pipe_rectangle.frag.spv
    └── ...
```

The manifest declares what the extension provides:

```jsonc
{
  "name":    "atrium-core",
  "version": 1,
  "ops": [
    {
      "id":               "rect",
      "compute_entry":    "compute/op_rectangle.spv:main",
      "render_pipeline":  "pipelines/pipe_rectangle"
    },
    {
      "id":               "glyph",
      "compute_entry":    "compute/op_glyph.spv:main",
      "render_pipeline":  "pipelines/pipe_glyph",
      "host_pre":         "shape_text"   // optional; see §3.2
    }
  ],
  "depends_on":   [],
  "gpu_resources": { "max_textures": 1024 }
}
```

At server startup, fresco-server:

1. Reads each registered bundle's manifest.
2. Validates every `.spv` with `spirv-val` (Khronos's static
   validator). Any failure means the bundle is rejected; the
   server logs and continues without it.
3. Builds the dispatch table: per-op-ID → (compute entry, render
   pipeline). Emits a composed compute kernel that, per scene
   node, looks up the node's op-ID and dispatches the
   corresponding extension's compute fragment.
4. Ahead-of-time-compiles the render pipelines for the current
   Vulkan device (`vkCreateGraphicsPipelines`); caches the
   pipeline cache to disk for next start.

Per frame, fresco-server's only work is:

1. Apply incoming protocol commands to the GPU-resident scene
   buffer (delta upload).
2. Run any host-side preprocessors (text shaping etc. — see §3.2).
3. Dispatch the composed compute kernel ONCE.
4. Dispatch the indirect-instanced render pass ONCE.
5. Present.

**No per-op host callbacks. No dlopen. No host-side fanout.**

Bundles are written ONCE in SPIR-V (or in GLSL/HLSL/Slang compiled
to SPIR-V offline by their author). They run on every Vulkan driver
unchanged. **No per-vendor engine extensions.**

### 3.2 Where shaders live (and the rare host-preprocessor exception)

**Shaders ARE the extension.** Per §3.1, an extension is a SPIR-V
bundle containing compute fragments + render pipelines. There is
no other "extension code" — the extension's contribution to the
running system is exactly the shaders it ships and the manifest
declaring how to wire them in.

Total industry shader-writing burden goes from O(thousands of apps
each writing their own) to O(N engine extensions writing one canonical
implementation each). Order-of-magnitude reduction.

#### The host-preprocessor exception

A small number of ops cannot be expressed efficiently as GPU
compute and need to run on the host BEFORE the GPU sees them.
The canonical example is **text shaping** — branchy state
machines over variable-length input (rustybuzz/swash/HarfBuzz):
serial, allocator-heavy, Unicode-rule-laden. Compute shaders are
genuinely bad at this.

For such ops, the manifest declares an optional `host_pre` step.
fresco-server keeps a small registry of named host preprocessors
that it knows how to run:

| `host_pre` name | what it does |
|---|---|
| `shape_text` | rustybuzz/swash → glyph runs (positions + glyph IDs) |
| `decode_image` | PNG/JPEG → uploaded RGBA texture handle |
| `compile_path` | SVG path → tessellated triangle strip |
| ... | extension-author-curated additions, all built-in to fresco-server |

When a scenegraph command arrives for an op whose manifest
declares `host_pre`, the host shim runs the preprocessor, writes
the result into GPU-resident memory (a glyph atlas, a texture
slot, a tessellation buffer), and writes a *processed* node
record into the scene buffer. From the per-frame compute kernel's
point of view, the node is just data — same shape as any other op.

**Critical design rule: the host_pre registry is closed-set,
curated, and built into fresco-server.** Extensions cannot ship
arbitrary host code as a "preprocessor." The list above is the
list. New entries require a fresco-server change. This keeps the
"no dlopen of arbitrary code" invariant from §3.1.

In practice we expect ~5-10 preprocessors over the lifetime of
the project. Every one of them serves a structural CPU-friendly /
GPU-hostile workload (text shaping, Unicode normalization, image
decode) — not a creative outlet for extension authors.

### 3.3 Why this is not Mesa

The extension layer looks superficially like Mesa: there's source
(scenegraph ops), there's an intermediate form (the SPIR-V
extensions ship), there's Vulkan output. But:

- We do NOT publish an IR of our own. **SPIR-V is the IR**;
  Khronos owns it. We assemble pre-built SPIR-V modules into a
  per-frame composition; we do not transform them.
- We do NOT ask vendors to implement against our intermediate
  form. The vendor consumes plain SPIR-V via plain Vulkan;
  there's nothing Atrium-specific at the vendor boundary.
- We do NOT include a shader compiler. Extension authors compile
  their HLSL/GLSL/Slang to SPIR-V offline using existing tools
  (`glslang`, `dxc`, `slangc`); the bundle ships pre-compiled
  modules; Vulkan drivers translate SPIR-V→hardware.
- We do NOT load host code per frame. After the redesign in §3.1,
  there is no `.so` dlopen, no per-op host callback, no host-side
  fanout in the per-frame critical path. The per-frame work is
  one compute dispatch + one render pass, both built from
  extension-provided SPIR-V.

Compare Mesa, which DOES publish an IR (NIR), DOES expect vendor
backends to consume it, DOES include a full shader compiler stack
(GLSL/SPIR-V → NIR → vendor backend), AND DOES carry per-vendor
runtime code paths in userspace.

The Fresco extension layer owns orchestration. The device backend owns
shader compilation and submission; on native RDNA4 this is Atrium code.

### 3.4 Extensibility model

New rendering capabilities arrive as new SPIR-V bundles OR as new
ops within an existing bundle. The three categories below are
distinguished by **who writes them** — this is the central
question for what the Atrium project itself is on the hook to ship
versus what we depend on others for.

- **atrium-core** (built into fresco-server's binary distribution).
  **Atrium project writes this.** The canonical primitives every
  app needs: rect, path, texture, glyph, transform, basic 3D mesh
  draw. ~5-15 ops. Well-understood graphics, manageable scope,
  exhaustively tested. This is the bulk of what most apps actually
  use, and is what every Atrium installation has available
  unconditionally.

- **Engine compat bundles** (ueke, godot, others if/when they
  port). **Engine vendors write these.** Epic's UE, the Godot
  Foundation, etc. own their rendering algorithms (Lumen GI,
  Nanite, Godot's GI, etc.) — those are decades of investment we
  cannot replicate. A port has two parts. An engine-side adapter emits
  retained scene edits. Features that need the engine's rendering algorithms
  also require compatible cooked assets, persistent resources and pass
  scheduling in addition to shader modules. The [Godot and Unreal feasibility
  study](fresco-3d-engine-extensions.md) traces both integration points and
  sizes the first working scenes and reusable rigid-scene support.

- **Vendor / research bundles**. **GPU vendors or research groups
  write these.** Hardware-optimized variants (NVIDIA-supplied RTX
  path tracing, Apple Metal-FX equivalents, vendor neural
  denoisers) or novel techniques from research labs. Same bundle
  shape — SPIR-V + manifest. Trust model in §3.5.

The pattern is the standard host-platform shape:

| Atrium                | analogous to |
|---|---|
| atrium-core           | a browser's built-in CSS layout engine |
| engine compat bundles | JavaScript libraries (D3, Three.js) |
| vendor bundles        | DAW plugins (VST reverb / EQ from third parties) |

We are the host platform for graphics. Sophisticated rendering
algorithms live with the people who already build them.

#### What this means for early Atrium

With only atrium-core loaded (today, and for the near future), apps
have access to: rectangles, paths, textures, glyphs, transforms,
basic 3D mesh. Sufficient for desktops, GUIs, productivity apps,
terminals, editors, the entire Atrium-on-FreeBSD development
target. **Insufficient** for AAA games, sophisticated 3D scenes
with realistic lighting, GPU-accelerated visualization — until
someone writes/ports a bundle providing the relevant ops.

This is not a bug in the architecture; it's the correct division of
labor. We don't ship Lumen because we don't write Lumen. Epic does.
If/when Epic ports, those apps can use it. Until then, apps get
atrium-core or fall back gracefully via capability discovery
(below).

#### Op-ID vocabulary policy: closed registry

The scenegraph protocol's op-ID space is **a closed registry**, not
an open vocabulary. An op-ID can be used by apps only if **at least
one shipping bundle implements it** AND **the op-ID + parameter
schema have been added to the standardized registry** (owned by
the Atrium project, with engine-vendor input).

Two consequences:

1. Apps writing against the protocol have a clear answer to "what
   ops can I use?" — the registry. No ambiguity, no "this works on
   my system but breaks on yours because the bundle isn't there."
   (Capability discovery still applies for ops outside atrium-core
   — the registry tells you the op exists; capability discovery
   tells you whether THIS installation has a bundle for it.)
2. New ops require coordination: a bundle author can't just invent
   `vendorx.cool_new_thing` and expect apps to use it. The op gets
   reserved in the registry first (Atrium project + engine-vendor
   discussion); then bundles ship implementing it; then apps
   target it.

This is the standards-body work flagged earlier as a real cost —
it's the price for "apps know what they can rely on." Vendor-
specific extensions can use a `vendor.` prefix namespace
(`nvidia.path_traced_gi`) for opt-in use without going through
the standardized core.

#### How a bundle is composed into the per-frame pass

Each bundle and physical extension artifact carries an explicit scope (`Public`, `TitlePrivate`, or `VendorShared`) across registration, discovery, and dispatch:

- **2D compositor bundles (`fresco-bundle` / `fresco-vulkan`)**: `Bundle::load` rejects duplicate op-IDs inside a manifest, and `HeadlessRenderer::load_bundle` / `Renderer::load_bundle` reject any op-ID collision against already-registered ops fail-closed (no global "last bundle wins" overwrite), keeping previously registered pipelines intact.
- **Retained-3D physical workers (`fresco-bundle::physical::PhysicalOpTable`, `fresco-3d::OperationTable`)**: each worker derives its operation table exclusively from its own connection and generation's authorized artifact set (`(owner_token, generation)`). No startup-wide or global last-loaded table participates. Registering two artifacts that claim the same operation number (with the same or different schema or scope) fails closed as ambiguous without mutating existing registrations. Every negotiation binds `[digest: 32][operation: u32 LE][schema: u32 LE]` to `(owner_token, generation)`, and every submission (`OP_SCENE_NODE_SET` and `OP_SCENE_FRAME_END`) is validated against the active connection, generation, and negotiated binding; unauthorized or stale-generation submissions fail explicitly without mutating committed scene state.

Platform activation authorizes a vendor's named, signed implementation for a title's worker; this enforces title-scoped activation on the host and is distinct from preventing a party that already holds raw shader bytes from repackaging them under another publisher identity.

For 2D compositor passes, the per-frame compute kernel reads each scene node's op-ID, looks up the validated dispatch table, and invokes the corresponding extension's SPIR-V compute fragment for that node.

#### Capability discovery from the app side

Discovery is scoped to the caller's authorized table and reports each entry's scope (`Public`, `TitlePrivate`, `VendorShared`):

- For 2D compositor sessions: `Request::ListExtensions` returns only bundles visible to that connection with their scope and ops.
- For retained-3D workers: `OperationTable::discover` / `PhysicalOpTable::discover` exposes only artifacts authorized for that worker's `(owner_token, generation)` along with their scope, digest, operation ID, and schema. A title with only a public grant cannot discover, negotiate, or invoke a `TitlePrivate` or `VendorShared` artifact claiming the same operation number.

Apps adapt: use the high-quality op if available, fall back to a coarser one if not. (For example, if `ueke.global_illumination` is authorized and loaded, use it; otherwise emit `atrium-core.solid_color` for unshaded fallback.)

#### Distribution

For retained 3D, the [title activation policy](#which-games-may-activate-an-extension) governs which installed artifacts each worker can use.

Bundles are simple directory/archive trees. They can be:
- Built into a server image (atrium-core)
- Installed system-wide (`/usr/local/share/fresco/extensions/`)
- Per-user-installed (`~/.fresco/extensions/`) — only with the
  trust escalation in §3.5

We are explicitly NOT building a third-party extension marketplace.
Bundles ship with the engines that emit them, with vendor packages,
or as part of curated distributions.

### 3.5 Extension trust model

The redesign in §3.1 (extensions are SPIR-V bundles, not host
`.so` files) collapses what was previously a delicate trust
problem into a much smaller one. The risk surfaces are now:

| can a malicious bundle... | answer | why |
|---|---|---|
| ...execute arbitrary host code? | **No.** | No dlopen path. Bundles ship SPIR-V, not native binaries. |
| ...make syscalls? | **No.** | SPIR-V has no syscall vocabulary — no file I/O, no network, no fork/exec, no signal handling. The instruction set just doesn't contain those concepts. |
| ...corrupt fresco-server's heap or stack? | **No.** | SPIR-V runs in the GPU's memory space, not the host's. Out-of-bounds in compute touches GPU memory only. |
| ...corrupt other apps' GPU memory? | **Requires per-owner device contexts + buffer bounds.** | Descriptor binding and structural `spirv-val` alone are insufficient for production isolation. Retained-3D workers allocate one Vulkan 1.1 compute context per `(owner_token, generation)` (`OwnerContextId`) with no optional device features enabled, one explicitly bounded storage allocation checked against per-owner and aggregate `DeviceBudgetLedger` ceilings, and pre-dispatch validation of extent (`1..=1024`), triangle count (`<= 128`), samples (`1..=64`), bounces (`<= 2`), and intersection work (`<= 64,000,000`). Hardware GPU VM isolation (`F6`) separates physical address spaces across contexts. |
| ...cause GPU hangs (TDR / driver reset) or starve siblings? | **Bounded per context, but a device-wide reset can interrupt siblings.** | Structural `spirv-val` checks cannot rule out all long-running shaders. Each context enforces its own storage/work budget and bounded fence wait (`ERROR_DEVICE_LOST` retires the faulting context's charge for clean replacement-generation recovery; `TIMEOUT` quarantines only that `(owner_token, generation)` and retains its charge without poisoning sibling owners in the ledger). On physical GPUs, however, a hardware-level device-wide reset can still interrupt sibling owners sharing the same physical device; native preemption and scheduling fairness require hardware-level gates. |
| ...produce wrong output? | **Yes.** | A bundle with bad SPIR-V renders garbage. That's a quality issue, not a security issue. |

This is dramatically less dangerous than the previous host-`.so`
model, where a malicious extension could `system()`, mmap host
memory, fork another process, or read `/etc/shadow`.

#### What bundles do still need

1. **Validation at load time.** `spirv-val` runs on every `.spv`
   in the bundle before it's accepted. Bundles that fail
   validation are rejected loudly, not silently degraded.
2. **Resource accounting.** The manifest declares what GPU
   resources (texture slots, buffer counts) the extension needs;
   fresco-server reserves them at load time. A bundle that
   exceeds its declared budget at runtime is denied and the
   compute dispatch returns an error frame.
3. **Provenance trail.** Bundles record where they came from
   (built-in / signed-vendor / user-installed). On a render
   incident, fresco-server logs which bundles were active so
   blame is attributable.

#### Tiers (simplified)

Two tiers, not three. The previous tier-3 was deferred because
extension code in process was too dangerous to allow per-app
loading; with SPIR-V bundles, that constraint mostly evaporates.

1. **Built-in / signed.** atrium-core ships in the binary; vendor
   bundles ship signed against an admin-managed key set.
   `spirv-val` still runs at load. These are the bundles in
   serious deployments.
2. **User-installed (`~/.fresco/extensions/`).** Allowed by
   default. Risk is bounded to "renders garbage / triggers TDR
   for that user's session." spirv-val still runs. Suitable for
   experimenting with research extensions, custom artistic
   effects, etc. Can be globally disabled by a system policy
   (per the Portcullis-style policy file model) for tightly
   curated deployments.

The "extension marketplace" question is still out of scope — we
just don't preclude it the way the old trust model did.

### 3.6 Where scenegraph traversal runs

Engine extensions (§3.1–§3.5) describe how *individual ops* lower to
Vulkan. But before any op handler runs, fresco-server has to walk the
incoming scenegraph each frame: compose parent×child transforms,
evaluate animations parameterised by the current frame, cull against
clip rects, and decide which ops to dispatch. That traversal is its
own architectural decision.

**Decision: traversal runs on the GPU via per-frame compute
dispatch**, in a compute pass that reads a CAS-resident scene buffer
and writes per-batch instance buffers + counts consumed by the render
pass via indirect-instanced draws. The fresco-server core dispatches
one compute kernel + one render pass per frame; per-frame host→GPU
traffic is bounded by the frame counter and any structural deltas
(~tens of bytes for the common case of stable scene structure with
animation parameters). Engine extensions themselves keep their
host-side shape — they emit SPIR-V/Vulkan against composed parameters
supplied by the compute output. (Persistent megakernels — see below —
are explicitly deferred; "GPU traversal" here means per-frame compute
dispatch, not a long-running kernel.)

This decision is settled by two benchmarks:

- **bench-fresco-runtime v1** (NO-GO): per-leaf
  `MTLIndirectCommandBuffer render_command` encoding from a compute
  kernel loses ~3.2× to instanced batched draws. Settled question:
  **the render pass uses indirect-instanced draws**, not per-leaf
  ICB encoding.
- **bench-fresco-runtime v2** (GO): with the v1 verdict baked in
  (both paths share an indirect-instanced render pass), GPU-side
  traversal ties host-side 4-thread traversal on frame time and
  wins decisively on host CPU (52× lower worst-case, constant
  vs O(N×A×D) on host) and per-frame host→GPU bytes (240,000× at
  N=100k, 55,532× average across 216 cells). On Apple M4 Max /
  Metal 4.

The host-CPU and bus-traffic axes are not optional in a desktop OS
context: the host CPU also runs the compositor, app processes, input
handling, and the engine extensions themselves; freeing 2 ms/frame
of pure traversal cost at scale is the difference between
interactive and laggy under load.

#### Cross-platform note

The v2 measurements are Apple Silicon; the architectural decision
must hold on Vulkan-targeted discrete-GPU hosts too (per §2 the
bottom contract is Vulkan). Reasoning, not measurement:

- **Bus-traffic axis strengthens off Apple.** UMA makes H's
  multi-MB/frame instance upload a free memcpy. PCIe makes it a
  real cross-bus transfer in the critical path of every frame —
  either with sync-stall risk or double-buffered staging eating
  bandwidth otherwise available for asset streaming. The 240,000×
  ratio that read as "interesting" on UMA becomes
  **latency- and energy-load-bearing** on discrete: each frame's
  upload adds µs to the host→GPU critical path before any compute
  or render work can start, and PCIe transfers cost real package
  power at scale. (Bandwidth itself is not saturated — 4.8 MB/frame
  at 60 fps is ~0.9% of PCIe 4.0 x16 — the cost is per-transfer
  fixed overhead and energy, not throughput.)
- **Host-CPU axis is unchanged.** The host walks the scenegraph at
  the same speed regardless of GPU topology.
- **Frame-time axis depends on rasterizer-vs-compute throughput
  and driver overhead.** On a beefier discrete GPU, both paths
  shrink, but the host path now contains a real PCIe round-trip
  the GPU has to wait for. Likely tilts further toward the GPU
  path at large N, not less.
- **No exotic-extension dependency.** v2's pattern is "compute
  kernel writes instance buffer + count → render pass consumes via
  `vkCmdDrawIndexedIndirect` (or `vkCmdDrawIndexedIndirectCount`
  for the count-buffer variant)." Both are core Vulkan 1.0 / 1.2
  respectively, available on every conformant Vulkan
  implementation. We deliberately do NOT depend on the more
  experimental `VK_EXT_device_generated_commands` (GPU-encoded
  command buffers) — v1's NO-GO already established that
  per-leaf GPU command encoding is the wrong pattern. Driver-
  maturity risk for our pattern is therefore low; the compute +
  indirect-draw path is among the most exercised in any Vulkan
  driver.

We do not re-bench on Vulkan/discrete before locking the
architectural decision. We do plan to validate via a Vulkan port
of v2 ahead of any production Fresco runtime targeting non-Apple
hardware, so we have one real number for the most likely external
consumer (Linux + NVIDIA) before perf incidents make us re-derive
it under pressure. Realistic budget: **~1 week with an existing
Vulkan template (`vulkano` / `vulkan-rs` / a cribbed
`vulkan-tutorial` setup), 1–2 weeks from scratch** — Vulkan's
boilerplate (instance + device + swapchain + descriptor sets +
pipeline layout + MSL→SPIR-V cross-compile) is real work even
for a port of an already-designed benchmark.

#### Persistent megakernel (Path C) — explicitly deferred

A long-running compute kernel that polls for frame-ready signals
and never returns is the canonical "GPU runtime" shape. v2's per-
frame compute dispatch already wins the architectural axes; Path C
would shave at most tens of µs of dispatch overhead per frame, in
the regime where v2's per-frame G already runs sub-millisecond, and
zero help in the regime where both paths are rasterization-bound.

Path C is therefore **not on the critical path for the architectural
decision**. It is filed as:

1. A future optimization to revisit if a measured perf incident
   traces to dispatch overhead.
2. A future programming-model question to revisit if/when the
   engine wants to consume async scenegraph deltas without frame
   coupling — at which point persistence is the natural runtime
   shape, independent of frame-time numbers.

Until one of those signals arrives, the production fresco-server
core uses per-frame compute dispatch.

### 3.7 Wire format: aqueduct + the display dictionary

The scenegraph protocol does NOT define its own wire envelope.
It rides on **aqueduct** (see [`aqueduct.md`](aqueduct.md)),
the unified IPC substrate every Atrium service uses (clipboard,
notify, broker, audio control, ...). One envelope, one client
library, one debugger view, one CAS namespace across the OS.

Fresco's display protocol is the dictionary at `opcode_class = 1`
(`CLASS_DISPLAY` in `aqueduct/src/classes.rs`), implemented as a
companion crate `fresco-protocol`. The migration of Fresco from
its legacy 128-byte fixed-frame format to this envelope is the
deferred D1.7+ work that
[`aqueduct.md` §9.1](aqueduct.md#91-fresco-migration-deferred-d17-or-later)
specs out. Building fresco-protocol alongside the new
fresco-server (per §5 Phase 2) IS that migration.

#### What we get for free

- **CAS upload + dedup.** `aqueduct` (`opcode_class = 0`)
  defines `UPLOAD_BEGIN/DATA/FINISH/ACK` and `FETCH_REQUEST/BEGIN`.
  Every aqueduct speaker implements them. Hashes are SHA-256,
  shared with Tessera. We do NOT redefine these in the display
  dictionary.
- **fd-passing for shm.** aqueduct handles `SCM_RIGHTS`
  fd-passing for big payloads (decoded video frames, GPU
  textures). Capability is the fd. Already available; no
  display-specific work.
- **Capability boundary.** Portcullis nullfs-mounts
  `/atrium/sockets/fresco.sock` into jails that declare the
  `graphics = "fresco"` capability. Standard pattern; nothing
  Fresco-specific.
- **Tessera integration.** Hashes shared across CAS namespace
  means a texture rendered by Fresco AND copied to clipboard
  AND in a notification is one allocation.

#### What fresco-protocol defines

The display dictionary has two op categories — **control ops**
and **scene ops** — both addressed by the envelope's `op` field
(u16) within `opcode_class = 1`.

**Control ops** are handled by fresco-server's host shim directly.
They mutate host-side state (CAS table, slot table, scene buffer);
no SPIR-V dispatch involved. Examples (numbering mirrors the
legacy wire-format.md vocabulary, adapted to the envelope):

| op | name | purpose |
|---|---|---|
| `0x0020` | `OP_SLOT_SET`         | bind a CAS hash to a slot ID (per-client slot table) |
| `0x0021` | `OP_SLOT_CLEAR`       | release a slot |
| `0x0030` | `OP_SCENE_FRAME_BEGIN`| start composing a frame |
| `0x0031` | `OP_SCENE_FRAME_END`  | commit + present |
| `0x0040` | `OP_SCENE_NODE_SET`   | install/update a scene node (carries scene op-ID + params) |
| `0x0041` | `OP_SCENE_NODE_CLEAR` | remove a scene node |
| `0x0500` | `OP_WINDOW_CREATE`    | create a top-level window |
| `0x0504` | `OP_WINDOW_PRESENT`   | per-window frame end |

(Full set comes from translating `wire-format.md` §6.2 into
envelope payloads. Bytes per command shrink because the envelope
is variable-length; the legacy format was 128-byte fixed.)

**Scene ops** are the §3.4 closed registry — what bundles
implement. Scene op-IDs travel inside `OP_SCENE_NODE_SET`
payloads, not as envelope opcodes. The host shim's per-frame
compute kernel reads each scene node's op-ID and dispatches the
appropriate bundle's SPIR-V compute fragment.

```rust
// fresco-protocol/src/lib.rs (sketch)
pub mod control {
    pub const OP_SLOT_SET:          u16 = 0x0020;
    pub const OP_SCENE_FRAME_BEGIN: u16 = 0x0030;
    pub const OP_SCENE_NODE_SET:    u16 = 0x0040;
    // ...
}

pub mod scene_ops {
    /// op-IDs from the §3.4 closed registry. Carried as a u32
    /// inside SceneNodeSetPayload, NOT as envelope ops.
    pub const ATRIUM_CORE_RECT:    u32 = 0x1000;
    pub const ATRIUM_CORE_TEXTURE: u32 = 0x1001;
    pub const ATRIUM_CORE_PATH:    u32 = 0x1002;
    pub const ATRIUM_CORE_GLYPH:   u32 = 0x1003;
    // ... future engine bundles get their own op-ID ranges
    // pub const UEKE_LUMEN_GI:       u32 = 0x2000;
}

pub struct SceneNodeSetPayload {
    pub node_id: u32,
    pub op_id:   u32,        // from scene_ops above
    pub params:  Vec<u8>,    // op-specific schema (per-op modules)
}
```

#### Why this two-category split matters

- **Control ops never reach bundles.** They mutate fresco-server
  state (CAS table, slot table, scene buffer). A bundle CANNOT
  define new control ops — the privileged host-side state is not
  extensible from extension code. This is the same invariant that
  §3.1 enforces by making bundles SPIR-V-only.
- **Scene ops are bundle-defined.** New scene ops require an
  op-ID reservation in the §3.4 registry plus a bundle that
  implements them. The wire format itself doesn't change.
- **Atrium-RPC is unaware of the distinction.** From the
  envelope's view, both are just opcodes within `CLASS_DISPLAY`.
  The host shim's dispatcher routes control ops to its own
  handlers and scene ops to the bundle compute pass.

#### What about the legacy fresco-socket-rs and 128-byte format?

Both stay valid until their consumers migrate. The current
fresco-server, fresco-socket-rs, atrium-edit-socket, etc. continue
to use the 128-byte format documented in
[`wire-format.md`](wire-format.md). They are unaffected by
fresco-server-poc adopting the new envelope-based path. When the
new path supersedes the old one (post-POC, after a migration
window), `wire-format.md` gets a deprecation note. For now: two
specs coexist, each governing its own implementations.

### 3.8 Planned op families: window management, animation, accessibility

The wire protocol grows three additional op families beyond the scene-
graph primitives in §3.7. Each is **planned-but-deferred** — captured
here so the design space is consistent across phases, but not yet
implemented in the POC. All live in CLASS_DISPLAY (no new classes).

#### 3.8.1 Window management

The scene server already plays a window-manager role (placement, focus,
z-order, input routing). Apps express window lifecycle through the
toolkit (Pergola — see [`pergola.md`](pergola.md)), which emits these
ops via fresco-socket-rs underneath. App code never calls these
directly.

```
Control (client → server):
  WINDOW_CREATE         id, hints (size, decorations, modal, parent)
  WINDOW_DESTROY        id
  WINDOW_SET_TITLE      id, string
  WINDOW_SET_HINTS      id, hint-flags
  WINDOW_REQUEST_CLOSE  id

Events (server → client):
  WINDOW_RESIZED         id, width, height
  WINDOW_FOCUS_CHANGED   id, gained|lost
  WINDOW_CLOSE_REQUESTED id   (user clicked X)
  WINDOW_DPI_CHANGED     id, scale
```

This is what xdg-shell solves for Wayland; we get to solve it once
cleanly because we own the protocol. POC has stubs (`atrium-window-demo`);
finalize the op set in `fresco-protocol` during D2.

#### 3.8.2 Animation (declarative, server-driven)

Phase A (D2/D3): client-driven animation only — toolkit emits per-frame
state via `SCENE_NODE_SET`. App must be running 60+ Hz during the
animation; battery cost is real; smoothness suffers during app GC
pauses or other host-side work.

Phase B (D4+): declarative `ANIMATION_*` ops let fresco-server run an
interpolator on its own tick. App can be suspended; animations still
play to completion. Closes the iOS Render Server gap.

```
Control (client → server):
  ANIMATION_START   handle, target_node, property,
                    from, to, duration, curve, on_complete
  ANIMATION_CANCEL  handle

Events (server → client):
  ANIMATION_FINISHED handle
```

Pergola's animation API surface should be the same in both phases —
the app code never changes when we flip the implementation.

#### 3.8.3 Accessibility (CLASS_AX)

Architecturally first-class, not retrofitted. The scene server already
mirrors per-app retained-mode trees; the AX tree is the same shape with
different node payloads. Pergola owns both trees (scene + AX) and
mirrors them in lockstep.

Sibling dictionary to CLASS_DISPLAY:

```
AX_NODE_SET          node_id, role, label, value, state, parent, rect
AX_NODE_CLEAR        node_id
AX_TREE_FOCUS_CHANGE node_id
```

**Single semantic tree, three consumers:**

1. Screen readers / voice control / switch control (assistive tech)
2. UI testing / automation tools (the AX tree IS the test surface)
3. Scripting (drive the UI from outside the app)

Land in D5 alongside `pergola-ax`. Real differentiator vs. desktop
Linux's fragmented AT-SPI.

## 4. Engines and compute applications

An engine can bring its own renderer through the Khronos loader and Atrium’s
native Vulkan ICD. Its jailed worker submits validated work through the broker.
Fresco composes the presented image. This interface also serves compute clients.
A retained physical scene is the higher-level contract for applications that
delegate image formation to Fresco. Each contract has its own capability and
correctness gates.

## 5. Implementation plan

### Phase 1 (existing): tiny-skia CPU rasterizer
Already shipped. Gives us correctness and the protocol shape.
Useful indefinitely as the "no GPU available" fallback and for CI.

### Phase 2 (next): fresco-gpu-vulkan + extension composition machinery

Replace tiny-skia with the Vulkan-based runtime architecture
described in §3 + §3.6. This is the proof point that BOTH the
bottom contract (Vulkan) AND the redesigned middle layer
(SPIR-V bundles composed at startup, GPU traversal per frame)
close the loop. The composition machinery is part of Phase 2,
NOT deferred to Phase 3 — atrium-core is itself a SPIR-V bundle
under the new model, so we have to ship the loader to ship a
working renderer at all.

Scope:

1. **Vulkan core:** instance + device + queue setup (handle
   multiple GPUs reasonably), descriptor pool + pipeline cache,
   swapchain.
2. **Extension bundle loader (§3.1, §3.4):** read manifest.json,
   run `spirv-val` on each `.spv`, resolve op-ID → (compute
   entrypoint, render pipeline) dispatch table, AOT-compile
   pipelines, persist pipeline cache to disk.
3. **atrium-core bundle:** ship the canonical scene primitives
   (rect, path, texture, glyph, transform) as a SPIR-V bundle —
   this is the dogfood that validates the bundle format. Built
   into fresco-server's distribution; loaded the same way every
   other bundle is loaded.
4. **Per-frame composition (§3.6):** one compute dispatch reading
   the CAS-resident scene buffer, dispatching the appropriate
   bundle's compute fragment per node, writing per-bucket
   instance buffers + counts; one indirect-instanced render pass
   consuming via `vkCmdDrawIndexedIndirectCount`.
5. **Host preprocessors (§3.2):** start with `shape_text`
   (rustybuzz/swash) and `decode_image`. These are the ones
   atrium-core depends on. Add others only with concrete bundle
   demand.
6. **CPU traversal fallback** (selectable via
   `FRESCO_TRAVERSAL=cpu`): always compiled in. Used for runtime
   fallback when GPU compute regresses, for golden-image tests,
   for headless / no-GPU contexts (CI, remote rendering,
   bring-up on hardware without working Vulkan). Reuses Phase 1's
   tiny-skia path rather than introducing a third code path.
7. **Output to scanout:** initially via virtio-gpu in the VM;
   later via KMS-equivalent on real hardware.

Estimated effort:

- Vulkan core + bundle loader + atrium-core bundle + per-frame
  composition + scanout: **~5-6 weeks** for a working but
  unoptimized version on the FreeBSD VM. (Up from the prior
  3-4 week estimate because the bundle loader + composition
  machinery is real new work; previously this was implicitly
  deferred to "host code calls Vulkan per op," which the v2
  finding obsoleted.)
- Vulkan port of bench-fresco-runtime v2 to validate the v2
  verdict on Linux+NVIDIA before production traffic hits
  non-Apple hardware: **~1 week** with a template, 1-2 weeks
  from scratch (per §3.6 cross-platform note).

### Phase 3 (later): second non-core bundle (proof of composition)

Ship one bundle distinct from atrium-core — probably a 3D mesh-
rendering bundle with sanctioned PBR shaders — loaded at runtime
through the same machinery. The point of Phase 3 is **prove that
two bundles compose** (no op-ID collisions, dispatch table
correctly resolves, both bundles' compute fragments execute in
the same per-frame pass).

If Phase 2 already loads atrium-core through the bundle path,
Phase 3 is small — manifest + ~one weekend of shader work + a
few integration tests.

### Phase 4 (much later): real-hardware Vulkan + native GPU backends

Use vendor Vulkan drivers on real laptops/desktops. Native per-GPU
scenegraph rasterizers (bypassing Vulkan) become a performance
optimization for specific platforms, not a portability
requirement.

## 6. Implementation boundaries

The renderer consumes Vulkan. Atrium owns its native AMD driver and mediated
ICD; host Vulkan implementations such as RADV and MoltenVK are available for
development and comparison. The extension bundles in §3 are an option for
retained operations. An engine using the application Vulkan contract can supply
its own SPIR-V and pipelines within the capabilities the ICD implements.

Fresco's host process loads the curated CPU preprocessors described in §3.1.
Extensions ship SPIR-V and manifests and follow the trust policy in §3.5.
