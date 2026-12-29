# `atrium-bevy-bench`

A cross-platform **Bevy 0.20** heavy 3D benchmark and playable vertical slice built to validate Atrium's graphics stack on real multi-layer overdraw, dense PBR materials, alpha-cutout foliage, translucency, dynamic clustered lighting, and external glTF stress scenes (such as Intel New Sponza or Lumberyard Bistro).

## Why Linux-first, dual-feature?

The entire scene builder, deterministic camera flythrough, animation logic, and timing reporter live on Bevy's renderer-agnostic `3d_api` layer:

| Feature | Renderer | Purpose |
|---|---|---|
| `--features desktop` *(default)* | Stock `bevy_render` (`wgpu` → Vulkan/Metal) | Run and visually inspect on Linux (RADV/Lavapipe) or macOS (Metal) first; serves as the native-OS reference baseline. |
| `--no-default-features --features atrium-core` | Pure `bevy/3d_api` (zero `wgpu`, zero `winit`) | Cross-compiles cleanly to FreeBSD `x86_64` / `aarch64`; ready for the `bevy_atrium` (`fresco-3d` → `atrium-gpu-native-executor`) plugin. |

## Quick start (Linux / macOS)

```sh
cd benchmarks/atrium-bevy-bench

# Interactive windowed run (medium stress preset, 1280x720)
cargo run --release -- --preset med --mode interactive

# Deterministic 300-frame flythrough benchmark at 1080p (high overdraw preset)
cargo run --release -- --preset high --extent 1920x1080 --frames 300 --warmup 30 --json /tmp/bench-high.json

# Headless offscreen benchmark (works with Lavapipe or RADV without X11/Wayland)
cargo run --release -- --preset med --headless --extent 640x360 --frames 60 --warmup 10

# Load an external permissive glTF/GLB stress scene (e.g. Intel New Sponza or Bistro)
cargo run --release -- --gltf /path/to/NewSponza_Main_glTF_003.gltf --lights 32 --frames 300
```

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
