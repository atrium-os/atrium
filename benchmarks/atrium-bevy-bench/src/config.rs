//! Bounded CLI configuration and scene stress presets for `atrium-bevy-bench`.

use std::path::PathBuf;

use bevy::prelude::Resource;

pub const MIN_EXTENT: u32 = 64;
pub const MAX_EXTENT: u32 = 4096;
pub const MAX_LIGHTS: u32 = 256;
pub const MAX_OCCLUDER_LAYERS: u32 = 16;
pub const MAX_FRAMES: u32 = 1_000_000;
pub const MAX_WARMUP: u32 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    Low,
    Med,
    High,
    Extreme,
}

impl Preset {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "low" => Ok(Self::Low),
            "med" | "medium" => Ok(Self::Med),
            "high" => Ok(Self::High),
            "extreme" => Ok(Self::Extreme),
            other => Err(format!(
                "invalid --preset {other:?}; expected low | med | high | extreme"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Med => "med",
            Self::High => "high",
            Self::Extreme => "extreme",
        }
    }

    pub fn default_occluder_layers(self) -> u32 {
        match self {
            Self::Low => 2,
            Self::Med => 4,
            Self::High => 6,
            Self::Extreme => 10,
        }
    }

    pub fn columns_per_ring(self) -> u32 {
        match self {
            Self::Low => 12,
            Self::Med => 20,
            Self::High => 28,
            Self::Extreme => 40,
        }
    }

    pub fn material_count(self) -> usize {
        match self {
            Self::Low => 12,
            Self::Med => 24,
            Self::High => 40,
            Self::Extreme => 64,
        }
    }

    pub fn cutout_panel_count(self) -> u32 {
        match self {
            Self::Low => 16,
            Self::Med => 48,
            Self::High => 96,
            Self::Extreme => 160,
        }
    }

    pub fn translucent_pane_count(self) -> u32 {
        match self {
            Self::Low => 8,
            Self::Med => 20,
            Self::High => 36,
            Self::Extreme => 64,
        }
    }

    pub fn default_lights(self) -> u32 {
        match self {
            Self::Low => 8,
            Self::Med => 24,
            Self::High => 48,
            Self::Extreme => 96,
        }
    }

    pub fn animated_statues(self) -> u32 {
        match self {
            Self::Low => 6,
            Self::Med => 16,
            Self::High => 32,
            Self::Extreme => 64,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraMode {
    Flythrough,
    Interactive,
}

impl CameraMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "flythrough" => Ok(Self::Flythrough),
            "interactive" => Ok(Self::Interactive),
            other => Err(format!(
                "invalid --mode {other:?}; expected flythrough | interactive"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flythrough => "flythrough",
            Self::Interactive => "interactive",
        }
    }
}

#[derive(Resource, Debug, Clone)]
pub struct BenchConfig {
    pub preset: Preset,
    pub mode: CameraMode,
    pub width: u32,
    pub height: u32,
    /// Measured frames to run before exiting cleanly (`0` = run until closed in windowed mode).
    pub frames: u32,
    pub warmup: u32,
    pub lights: u32,
    pub occluder_layers: u32,
    pub headless: bool,
    pub gltf_path: Option<PathBuf>,
    pub json_out: Option<PathBuf>,
    pub dump_ppm: Option<PathBuf>,
    pub shaders_dir: Option<PathBuf>,
    pub shadow_side: u32,
    pub quality_auto: bool,
    pub depth_prepass: bool,
    pub visbuf: bool,
    pub visbuf_explicit: bool,
    pub auto_batch: bool,
    pub present: bool,
    pub fresco_socket: Option<PathBuf>,
}

impl Default for BenchConfig {
    fn default() -> Self {
        let preset = Preset::Med;
        Self {
            preset,
            mode: CameraMode::Flythrough,
            width: 1280,
            height: 720,
            frames: 0,
            warmup: 30,
            lights: preset.default_lights(),
            occluder_layers: preset.default_occluder_layers(),
            headless: false,
            gltf_path: None,
            json_out: None,
            dump_ppm: None,
            shaders_dir: None,
            shadow_side: 512,
            quality_auto: false,
            depth_prepass: true,
            visbuf: false,
            visbuf_explicit: false,
            auto_batch: true,
            present: false,
            fresco_socket: None,
        }
    }
}

pub fn usage() -> &'static str {
    "atrium-bevy-bench [OPTIONS]\n\
     \n\
     Options:\n\
       --preset low|med|high|extreme   Scene complexity preset (default: med)\n\
       --mode flythrough|interactive   Camera mode (default: flythrough)\n\
       --extent <W>x<H>                Render resolution 64..=4096 (default: 1280x720)\n\
       --frames <N>                    Measured frames before exit (default: 0 windowed, 120 headless)\n\
       --warmup <N>                    Warmup frames excluded from stats (default: 30)\n\
       --lights <N>                    Override dynamic light count 0..=256\n\
       --occluder-layers <N>           Override concentric occluder rings 1..=16\n\
       --shadow-side <N>               Shadow map side 64..=8192 for atrium-native (default: 512)\n\
       --shaders <DIR>                 Ludus SPIR-V shader directory for atrium-native\n\
       --quality auto|fixed            Enable/disable §5 DRS in atrium-native (default: fixed)\n\
       --depth-prepass on|off          Enable/disable depth pre-pass in atrium-native (default: on)\n\
       --visbuf on|off                 Enable/disable Step 1.4 Visibility Buffer in atrium-native (default: off)\n\
       --auto-batch on|off             Enable/disable auto-instancing in atrium-native (default: on)\n\
       --present                       Present live frames to an Atrium frescod SHM window (atrium-native)\n\
       --fresco-socket <PATH>          Explicit frescod Unix socket path (implies --present)\n\
       --gltf <PATH>                   Optional external glTF/GLB stress scene\n\
       --headless                      Run without a display window (offscreen target / ECS)\n\
       --json <PATH>                   Write JSON benchmark summary to PATH\n\
       --dump-ppm <PATH>               Write final rendered RGB frame as PPM (atrium-native)\n\
       -h, --help                      Show this help text"
}

fn parse_extent(s: &str) -> Result<(u32, u32), String> {
    let Some((ws, hs)) = s.split_once('x') else {
        return Err(format!("invalid --extent {s:?}; expected <W>x<H>"));
    };
    if hs.contains('x') {
        return Err(format!("invalid --extent {s:?}; expected <W>x<H>"));
    }
    let w: u32 = ws
        .parse()
        .map_err(|_| format!("invalid width in --extent {s:?}"))?;
    let h: u32 = hs
        .parse()
        .map_err(|_| format!("invalid height in --extent {s:?}"))?;
    if !(MIN_EXTENT..=MAX_EXTENT).contains(&w) || !(MIN_EXTENT..=MAX_EXTENT).contains(&h) {
        return Err(format!(
            "--extent {w}x{h} out of range ({MIN_EXTENT}..={MAX_EXTENT})"
        ));
    }
    Ok((w, h))
}

fn parse_bounded_u32(flag: &str, raw: &str, min: u32, max: u32) -> Result<u32, String> {
    let val: u32 = raw
        .parse()
        .map_err(|_| format!("invalid integer for {flag}: {raw:?}"))?;
    if !(min..=max).contains(&val) {
        return Err(format!("{flag} {val} out of range ({min}..={max})"));
    }
    Ok(val)
}

pub enum ParseOutcome {
    Help,
    Config(BenchConfig),
}

pub fn parse_args<I, S>(iter: I) -> Result<ParseOutcome, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut cfg = BenchConfig::default();
    let mut lights_override: Option<u32> = None;
    let mut layers_override: Option<u32> = None;
    let mut frames_explicit = false;
    let mut args = iter.into_iter().map(Into::into);

    while let Some(arg) = args.next() {
        let mut next_val = |flag: &str| -> Result<String, String> {
            args.next()
                .ok_or_else(|| format!("missing argument for {flag}"))
        };
        match arg.as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--preset" => {
                cfg.preset = Preset::parse(&next_val("--preset")?)?;
            }
            "--mode" => {
                cfg.mode = CameraMode::parse(&next_val("--mode")?)?;
            }
            "--extent" => {
                let (w, h) = parse_extent(&next_val("--extent")?)?;
                cfg.width = w;
                cfg.height = h;
            }
            "--frames" => {
                cfg.frames = parse_bounded_u32("--frames", &next_val("--frames")?, 0, MAX_FRAMES)?;
                frames_explicit = true;
            }
            "--warmup" => {
                cfg.warmup = parse_bounded_u32("--warmup", &next_val("--warmup")?, 0, MAX_WARMUP)?;
            }
            "--lights" => {
                lights_override = Some(parse_bounded_u32(
                    "--lights",
                    &next_val("--lights")?,
                    0,
                    MAX_LIGHTS,
                )?);
            }
            "--occluder-layers" => {
                layers_override = Some(parse_bounded_u32(
                    "--occluder-layers",
                    &next_val("--occluder-layers")?,
                    1,
                    MAX_OCCLUDER_LAYERS,
                )?);
            }
            "--shadow-side" => {
                cfg.shadow_side =
                    parse_bounded_u32("--shadow-side", &next_val("--shadow-side")?, 64, 8192)?;
            }
            "--shaders" => {
                let p = PathBuf::from(next_val("--shaders")?);
                if p.as_os_str().is_empty() {
                    return Err("--shaders path must not be empty".into());
                }
                cfg.shaders_dir = Some(p);
            }
            "--quality" => {
                cfg.quality_auto = match next_val("--quality")?.as_str() {
                    "auto" => true,
                    "fixed" => false,
                    other => {
                        return Err(format!(
                            "invalid --quality {other:?}; expected auto | fixed"
                        ))
                    }
                };
            }
            "--depth-prepass" => {
                cfg.depth_prepass = match next_val("--depth-prepass")?.as_str() {
                    "on" | "1" | "true" => true,
                    "off" | "0" | "false" => false,
                    other => {
                        return Err(format!(
                            "invalid --depth-prepass {other:?}; expected on | off"
                        ))
                    }
                };
            }
            "--visbuf" => {
                cfg.visbuf = match next_val("--visbuf")?.as_str() {
                    "on" | "1" | "true" => true,
                    "off" | "0" | "false" => false,
                    other => {
                        return Err(format!("invalid --visbuf {other:?}; expected on | off"))
                    }
                };
                cfg.visbuf_explicit = true;
            }
            "--auto-batch" => {
                cfg.auto_batch = match next_val("--auto-batch")?.as_str() {
                    "on" | "1" | "true" => true,
                    "off" | "0" | "false" => false,
                    other => {
                        return Err(format!(
                            "invalid --auto-batch {other:?}; expected on | off"
                        ))
                    }
                };
            }
            "--present" => {
                cfg.present = true;
            }
            "--fresco-socket" => {
                let p = PathBuf::from(next_val("--fresco-socket")?);
                if p.as_os_str().is_empty() {
                    return Err("--fresco-socket path must not be empty".into());
                }
                cfg.present = true;
                cfg.fresco_socket = Some(p);
            }
            "--gltf" => {
                let p = PathBuf::from(next_val("--gltf")?);
                if p.as_os_str().is_empty() {
                    return Err("--gltf path must not be empty".into());
                }
                cfg.gltf_path = Some(p);
            }
            "--json" => {
                let p = PathBuf::from(next_val("--json")?);
                if p.as_os_str().is_empty() {
                    return Err("--json path must not be empty".into());
                }
                cfg.json_out = Some(p);
            }
            "--dump-ppm" => {
                let p = PathBuf::from(next_val("--dump-ppm")?);
                if p.as_os_str().is_empty() {
                    return Err("--dump-ppm path must not be empty".into());
                }
                cfg.dump_ppm = Some(p);
            }
            "--headless" => {
                cfg.headless = true;
            }
            other => {
                return Err(format!("unknown argument: {other:?} (try --help)"));
            }
        }
    }

    if cfg.headless && cfg.present {
        return Err("--headless and --present/--fresco-socket are mutually exclusive".into());
    }
    cfg.lights = lights_override.unwrap_or_else(|| cfg.preset.default_lights());
    cfg.occluder_layers = layers_override.unwrap_or_else(|| cfg.preset.default_occluder_layers());
    if cfg.headless && !frames_explicit {
        cfg.frames = 120;
    }
    if cfg.headless && cfg.frames == 0 {
        return Err("--headless requires --frames >= 1 so the run terminates cleanly".into());
    }
    Ok(ParseOutcome::Config(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_defaults_scale_monotonically() {
        let presets = [Preset::Low, Preset::Med, Preset::High, Preset::Extreme];
        for pair in presets.windows(2) {
            assert!(pair[0].default_occluder_layers() < pair[1].default_occluder_layers());
            assert!(pair[0].material_count() < pair[1].material_count());
            assert!(pair[0].cutout_panel_count() < pair[1].cutout_panel_count());
            assert!(pair[0].default_lights() < pair[1].default_lights());
            assert!(pair[0].animated_statues() < pair[1].animated_statues());
        }
    }

    #[test]
    fn parse_args_valid_and_overrides() {
        let ParseOutcome::Config(cfg) = parse_args([
            "--preset",
            "extreme",
            "--mode",
            "interactive",
            "--extent",
            "1920x1080",
            "--frames",
            "300",
            "--warmup",
            "15",
            "--lights",
            "64",
            "--occluder-layers",
            "8",
            "--shadow-side",
            "256",
            "--quality",
            "auto",
            "--depth-prepass",
            "off",
            "--dump-ppm",
            "/tmp/out.ppm",
            "--headless",
        ])
        .unwrap() else {
            panic!("expected Config");
        };
        assert_eq!(cfg.preset, Preset::Extreme);
        assert_eq!(cfg.mode, CameraMode::Interactive);
        assert_eq!((cfg.width, cfg.height), (1920, 1080));
        assert_eq!(cfg.frames, 300);
        assert_eq!(cfg.warmup, 15);
        assert_eq!(cfg.lights, 64);
        assert_eq!(cfg.occluder_layers, 8);
        assert_eq!(cfg.shadow_side, 256);
        assert!(cfg.quality_auto);
        assert!(!cfg.depth_prepass);
        assert!(!cfg.visbuf);
        assert!(cfg.auto_batch);
        assert!(!cfg.present);
        assert_eq!(cfg.dump_ppm, Some(PathBuf::from("/tmp/out.ppm")));
        assert!(cfg.headless);

        let ParseOutcome::Config(vb_on) = parse_args(["--visbuf", "on"]).unwrap() else {
            panic!("expected Config");
        };
        assert!(vb_on.visbuf);
        let ParseOutcome::Config(vb_off) =
            parse_args(["--visbuf", "on", "--visbuf", "off"]).unwrap()
        else {
            panic!("expected Config");
        };
        assert!(!vb_off.visbuf);

        let ParseOutcome::Config(ab_off) = parse_args(["--auto-batch", "off"]).unwrap() else {
            panic!("expected Config");
        };
        assert!(!ab_off.auto_batch);
        let ParseOutcome::Config(ab_on) =
            parse_args(["--auto-batch", "off", "--auto-batch", "on"]).unwrap()
        else {
            panic!("expected Config");
        };
        assert!(ab_on.auto_batch);

        let ParseOutcome::Config(pres) = parse_args([
            "--fresco-socket",
            "/tmp/frescod.sock",
            "--frames",
            "10",
        ])
        .unwrap() else {
            panic!("expected Config");
        };
        assert!(pres.present);
        assert_eq!(pres.fresco_socket, Some(PathBuf::from("/tmp/frescod.sock")));
    }

    #[test]
    fn parse_args_rejects_out_of_bounds_and_unknown_flags() {
        assert!(parse_args(["--extent", "32x32"]).is_err());
        assert!(parse_args(["--extent", "8192x1080"]).is_err());
        assert!(parse_args(["--extent", "1280x720x2"]).is_err());
        assert!(parse_args(["--lights", "999"]).is_err());
        assert!(parse_args(["--occluder-layers", "0"]).is_err());
        assert!(parse_args(["--shadow-side", "32"]).is_err());
        assert!(parse_args(["--quality", "bogus"]).is_err());
        assert!(parse_args(["--depth-prepass", "maybe"]).is_err());
        assert!(parse_args(["--visbuf", "maybe"]).is_err());
        assert!(parse_args(["--auto-batch", "maybe"]).is_err());
        assert!(parse_args(["--headless", "--present"]).is_err());
        assert!(parse_args(["--fresco-socket", ""]).is_err());
        assert!(parse_args(["--headless", "--frames", "0"]).is_err());
        assert!(parse_args(["--unknown-flag"]).is_err());
    }
}
