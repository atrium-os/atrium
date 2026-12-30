# `atrium-bevy-bench`

A cross-platform **Bevy 0.20** heavy 3D benchmark and playable vertical slice built to validate Atrium's graphics stack on real multi-layer overdraw, dense PBR materials, alpha-cutout foliage, translucency, dynamic clustered lighting, and external glTF stress scenes (such as Intel New Sponza or Lumberyard Bistro).

## Why Linux-first, dual-feature?

The entire scene builder, deterministic camera flythrough, animation logic, and timing reporter live on Bevy's renderer-agnostic `3d_api` layer:

| Feature | Renderer | Purpose |
|---|---|---|
| `--features desktop` *(default)* | Stock `bevy_render` (`wgpu` → Vulkan/Metal) | Run and visually inspect on Linux (RADV/Lavapipe) or macOS (Metal) first; serves as the native-OS reference baseline. |
| `--no-default-features --features atrium-native` | Clean-room `bevy-atrium` (`fresco-3d` → `ludus-render` → `atrium-gpu-native-executor`) | Renders the full Bevy 3D scene directly on Atrium's native retained graphics stack (zero `wgpu`, zero `winit`, zero Vulkan); cross-compiles cleanly to FreeBSD `x86_64` / `aarch64`. |
| `--no-default-features --features atrium-core` | Pure `bevy/3d_api` (ECS-only) | Minimal renderer-free ECS/scene harness. |

## Quick start (Linux / macOS / Atrium)

```sh
cd benchmarks/atrium-bevy-bench

# Interactive windowed run (medium stress preset, 1280x720)
cargo run --release -- --preset med --mode interactive

# Deterministic 300-frame flythrough benchmark at 1080p (high overdraw preset)
cargo run --release -- --preset high --extent 1920x1080 --frames 300 --warmup 30 --json /tmp/bench-high.json

# Headless offscreen benchmark (works with Lavapipe or RADV without X11/Wayland)
cargo run --release -- --preset med --headless --extent 640x360 --frames 60 --warmup 10

# Atrium clean-room native retained 3D stack (zero wgpu/Vulkan, readback-free during
# timed frames; final frame fetched once on demand for --dump-ppm)
cargo run --release --no-default-features --features atrium-native -- \
  --preset low --extent 320x180 --frames 10 --warmup 2 --json /tmp/atrium.json --dump-ppm /tmp/atrium.ppm

# Live Atrium desktop window via frescod double-buffered SHM
cargo run --release --no-default-features --features atrium-native -- \
  --preset med --extent 1280x720 --present --quality auto

# Load an external permissive glTF/GLB stress scene (e.g. Intel New Sponza or Bistro)
cargo run --release -- --gltf /path/to/NewSponza_Main_glTF_003.gltf --lights 32 --frames 300
```

> **Timing note (`atrium-native`):** `frame_us` excludes `--warmup` frames, whereas `cpu_parts_us` (`shadow`, `scene`, `copy`, `read`) and `gpu_parts_us` (`shadow`, `depth_prepass`, `scene_colour`, `show`) accumulate across all rendered frames from startup (including warmup).

## Presets

| Preset | Occluder layers | PBR materials | Alpha-cutout panels | Dynamic lights | Target depth complexity |
|---|---:|---:|---:|---:|---|
| `low` | 2 | 12 | 16 | 8 | ~1.5×–2× (baseline yard equivalent) |
| `med` | 4 | 24 | 48 | 24 | ~2.5×–4× (typical 3D game scene) |
| `high` | 6 | 40 | 96 | 48 | ~4×–6× (dense architectural / foliage overdraw) |
| `extreme` | 10 | 64 | 160 | 96 | ~6×–10× (visibility-buffer stress target) |

## Interactive controls (`--mode interactive`)

- `W` / `A` / `S` / `D` — move horizontally
- `Q` / `E` — move down / up
- `Shift` — sprint (3× speed)
- Hold right mouse button + drag — look around
- `Space` — toggle deterministic flythrough / free camera
- `Esc` — quit and print timing summary
