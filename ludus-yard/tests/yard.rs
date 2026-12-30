//! The whole road, with the real programs: the yard is written as glTF,
//! cooked, its authoring files deleted, and the game run from the cooked
//! bundle alone against a `ludus-worker` process.
//!
//! `scripts/ludus-m2-check.sh` builds the programs and names them:
//!   LUDUS_COOK, LUDUS_WORKER   the binaries
//!   LUDUS_SHADERS              ludus-render's compiled shaders
//!   LUDUS_YARD_FIXTURE         ludus-cook/fixtures/make-yard.py
//!   LUDUS_EVIDENCE             (optional) a directory to keep the last frames in

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use ludus::Index;

fn env(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set; run scripts/ludus-m2-check.sh")))
}

struct Dir(PathBuf);
impl Dir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("ludus-yard-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

/// Write the yard, cook it, and delete what it was cooked from.
fn bundle(dir: &Path) -> PathBuf {
    bundle_of(dir, "bundle", &[])
}

/// The same for the yard written with `options` (`--figure`), cooked into
/// `dir/name`.
fn bundle_of(dir: &Path, name: &str, options: &[&str]) -> PathBuf {
    let (source, cooked) = (dir.join("authoring"), dir.join(name));
    let written = Command::new("python3").arg(env("LUDUS_YARD_FIXTURE")).arg(&source).args(options).status().unwrap();
    assert!(written.success());
    let cook = Command::new(env("LUDUS_COOK")).arg(source.join("yard.gltf")).arg(&cooked).output().unwrap();
    assert!(cook.status.success(), "{}", String::from_utf8_lossy(&cook.stderr));
    assert!(!String::from_utf8_lossy(&cook.stdout).contains("left out"), "the yard cooks whole");
    std::fs::remove_dir_all(&source).unwrap();
    assert!(!source.exists());
    cooked
}

struct Played {
    at: BTreeMap<String, [f32; 3]>,
    counts: BTreeMap<String, u64>,
    /// The worker's last frame: width, height, linear RGBA.
    frame: (usize, usize, Vec<[f32; 4]>),
}

fn play(dir: &Path, bundle: &Path, tag: &str, input: &str) -> Played {
    play_with(dir, bundle, tag, input, &[])
}

fn play_with(dir: &Path, bundle: &Path, tag: &str, input: &str, more: &[&str]) -> Played {
    let (script, dump) = (dir.join(format!("{tag}.input")), dir.join(format!("{tag}.frame")));
    std::fs::write(&script, input).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ludus-yard"))
        .arg("--bundle").arg(bundle)
        .arg("--worker").arg(env("LUDUS_WORKER"))
        .arg("--shaders").arg(env("LUDUS_SHADERS"))
        .args(["--extent", "640x360"])
        .args(if more.contains(&"--frames") { &[][..] } else { &["--frames", "300"] })
        .arg("--input").arg(&script)
        .arg("--dump-last").arg(&dump)
        .args(more)
        .output()
        .unwrap();
    assert!(out.status.success(), "{tag}: {}", String::from_utf8_lossy(&out.stderr));
    let (mut at, mut counts) = (BTreeMap::new(), BTreeMap::new());
    for line in String::from_utf8(out.stdout).unwrap().lines() {
        let words: Vec<&str> = line.split(' ').collect();
        match words.as_slice() {
            ["view", x, y, z] => {
                at.insert("view".to_string(), [x.parse().unwrap(), y.parse().unwrap(), z.parse().unwrap()]);
            }
            ["at", name, x, y, z] => {
                at.insert(name.to_string(), [x.parse().unwrap(), y.parse().unwrap(), z.parse().unwrap()]);
            }
            [name, count] => {
                counts.insert(name.to_string(), count.parse().unwrap());
            }
            ["frame-us", frames, median, p95, p99, longest] => {
                for (name, value) in
                    [("timed", frames), ("median-us", median), ("p95-us", p95), ("p99-us", p99), ("longest-us", longest)]
                {
                    counts.insert(name.to_string(), value.parse().unwrap());
                }
            }
            [part @ ("draw-us" | "show-us"), frames, median, _, _, longest] => {
                let part = part.trim_end_matches("-us");
                for (name, value) in [("timed", frames), ("median-us", median), ("longest-us", longest)] {
                    counts.insert(format!("{part}-{name}"), value.parse().unwrap());
                }
            }
            other => panic!("unexpected line {other:?}"),
        }
    }
    let bytes = std::fs::read(&dump).unwrap();
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let (width, height) = (word(0) as usize, word(4) as usize);
    let pixels: Vec<[f32; 4]> = bytes[8..]
        .chunks_exact(16)
        .map(|p| std::array::from_fn(|c| f32::from_le_bytes(p[c * 4..c * 4 + 4].try_into().unwrap())))
        .collect();
    assert_eq!(pixels.len(), width * height);
    if let Some(keep) = std::env::var_os("LUDUS_EVIDENCE") {
        std::fs::copy(&dump, Path::new(&keep).join(format!("yard-{tag}.frame"))).unwrap();
    }
    Played { at, counts, frame: (width, height, pixels) }
}

/// The colour the yard's camera sees towards a point in the world: the
/// camera stands at (0, 4, 11), tipped down 0.3 radians, 0.7 radians tall.
fn seen(frame: &(usize, usize, Vec<[f32; 4]>), world: [f32; 3]) -> [f32; 4] {
    let (width, height, pixels) = frame;
    let v = [world[0], world[1] - 4.0, world[2] - 11.0];
    // Undo the camera's turn about x.
    let (sin, cos) = 0.3f32.sin_cos();
    let (y, z) = (v[1] * cos - v[2] * sin, v[1] * sin + v[2] * cos);
    let half = (0.7f32 / 2.0).tan();
    let (sx, sy) = (v[0] / -z / (half * 16.0 / 9.0), y / -z / half);
    assert!(sx.abs() < 1.0 && sy.abs() < 1.0, "{world:?} is out of view");
    let (px, py) = (((sx + 1.0) / 2.0 * *width as f32) as usize, ((1.0 - sy) / 2.0 * *height as f32) as usize);
    pixels[py * width + px]
}

fn red(colour: [f32; 4]) -> bool {
    colour[0] > 2.0 * colour[1] && colour[0] > 2.0 * colour[2]
}

#[test]
fn the_yard_runs_from_its_cooked_bundle_alone() {
    let dir = Dir::new("whole");
    let bundle = bundle(&dir.0);
    let index = Index::decode(&std::fs::read(bundle.join("scene.ludus")).unwrap()).unwrap();

    // What the worker must put on its device for this level, from the
    // cooked blobs' own headers: 20 bytes a vertex, 12 a triangle, 4 a texel.
    let blob = |hash: &[u8; 32]| {
        let name: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        std::fs::read(bundle.join("assets").join(name)).unwrap()
    };
    let word = |blob: &[u8], at: usize| u64::from(u32::from_le_bytes(blob[at..at + 4].try_into().unwrap()));
    let mut device = 0;
    for hash in &index.geometries {
        let blob = blob(hash);
        device += word(&blob, 12) * 32 + word(&blob, 16) * 12;
    }
    for hash in &index.textures {
        let blob = blob(hash);
        // Every material of the yard has a finish, and a finish's image
        // is held with its smaller levels: each half the one before,
        // down to one texel.
        let (mut w, mut h) = (word(&blob, 12), word(&blob, 16));
        loop {
            device += w * h * 4;
            if w <= 1 && h <= 1 {
                break;
            }
            (w, h) = ((w / 2).max(1), (h / 2).max(1));
        }
    }
    // A finish's numbers are sixty-four bytes, held once however many
    // materials have the same ones; which of its textures it names is
    // among them, since a stage reads no other.
    let named = |there: bool| if there { 1.0f32 } else { 0.0 };
    let mut numbers: Vec<[u32; 12]> = index
        .finishes
        .iter()
        .map(|f| {
            let base = index.materials.get(f.material as usize).is_some_and(|m| m.texture.is_some());
            [
                f.metallic,
                f.roughness,
                f.normal_scale,
                f.occlusion_strength,
                f.emissive[0],
                f.emissive[1],
                f.emissive[2],
                named(f.normal.is_some()),
                named(f.measures.is_some()),
                named(f.occlusion.is_some()),
                named(f.emissive_texture.is_some()),
                named(base),
            ]
            .map(f32::to_bits)
        })
        .collect();
    numbers.sort_unstable();
    numbers.dedup();
    assert!(!numbers.is_empty(), "the yard's materials have no finish");
    device += 64 * numbers.len() as u64;

    let still = play(&dir.0, &bundle, "still", "");
    let pushed = play(&dir.0, &bundle, "pushed", "60 press right\n150 release right\n");

    for (tag, run) in [("still", &still), ("pushed", &pushed)] {
        let count = |name: &str| *run.counts.get(name).unwrap_or_else(|| panic!("{tag}: no {name}"));
        // The level went to the device once, when it opened; three hundred
        // frames of movement added nothing.
        assert_eq!(count("device-bytes-at-open"), device, "{tag}");
        assert_eq!(count("device-bytes-at-end"), device, "{tag}");
        // The channel carried placements and commits and nothing else: 64
        // bytes a placement, 42 a commit, after the commit that opened; and
        // once, before the first step, the 10 that ask for the level shown.
        assert_eq!(count("move-bytes"), 64 * count("placements") + 42 * (count("commits") - 1) + 10, "{tag}");
        // Each material's finish is 44 bytes more than a plain material's.
        assert!(count("level-bytes") < 1280, "{tag}: eight models and their finishes are named in {} bytes", count("level-bytes"));
        // The last commit was drawn, and frames in which nothing moved
        // were not committed. A worker that falls behind may skip to the
        // newest version, but never more than one at a time.
        assert!(count("presented") <= count("commits"), "{tag}");
        assert!(count("presented") * 2 >= count("commits"), "{tag}");
        assert_eq!(count("shown"), count("commits"), "{tag}");
        // Every frame drawn before the game asked was timed, and the times
        // are in order.
        assert!(count("timed") > 0 && count("timed") <= count("presented"), "{tag}");
        assert!(count("median-us") > 0, "{tag}");
        assert!(count("median-us") <= count("p95-us") && count("p95-us") <= count("p99-us"), "{tag}");
        assert!(count("p99-us") <= count("longest-us"), "{tag}");
        // A frame's time is its drawing and its handing over, and no more.
        for part in ["draw", "show"] {
            assert_eq!(count(&format!("{part}-timed")), count("timed"), "{tag}");
            assert!(count(&format!("{part}-longest-us")) <= count("longest-us"), "{tag}");
        }
        assert!(count("draw-median-us") > 0, "{tag}");
        assert!(count("commits") > 60 && count("commits") < 300, "{tag}: {} commits", count("commits"));
        // Physics: everything dynamic came to rest on what is under it. The
        // ball's radius is 0.5; crate-a is 1 tall and crate-b 0.75.
        assert!((run.at["ball"][1] - 0.5).abs() < 0.01, "{tag}: ball at {:?}", run.at["ball"]);
        assert!((run.at["crate-a"][1] - 0.5).abs() < 0.01, "{tag}: crate-a at {:?}", run.at["crate-a"]);
        assert!((run.at["crate-b"][1] - 1.375).abs() < 0.01, "{tag}: crate-b at {:?}", run.at["crate-b"]);
        assert_eq!(run.at["post"], [-4.0, 1.5, -3.0], "{tag}");
        assert_eq!(run.at["ground"], [0.0, -0.5, 0.0], "{tag}");
    }

    // Input: untouched, the ball stays where it fell; held right for a
    // second and a half it rolls into the crates and shoves them.
    assert!(still.at["ball"][0].abs() < 0.01, "{:?}", still.at["ball"]);
    assert!((still.at["crate-a"][0] - 3.0).abs() < 0.02, "{:?}", still.at["crate-a"]);
    assert!(pushed.at["ball"][0] > 1.5, "{:?}", pushed.at["ball"]);
    assert!(pushed.at["crate-a"][0] > 3.05, "{:?}", pushed.at["crate-a"]);
    assert!(pushed.counts["placements"] > still.counts["placements"]);

    // And the picture shows it: the red ball is where the game says it is
    // in each run, and not where the other run has it.
    assert!(red(seen(&still.frame, still.at["ball"])), "{:?}", seen(&still.frame, still.at["ball"]));
    assert!(red(seen(&pushed.frame, pushed.at["ball"])), "{:?}", seen(&pushed.frame, pushed.at["ball"]));
    assert!(!red(seen(&pushed.frame, still.at["ball"])));
    assert!(!red(seen(&still.frame, pushed.at["ball"])));

    // A following camera goes with the ball: the same push leaves the ball
    // where it was left before, the camera behind and above it, and the
    // ball in the middle of the picture, where the fixed camera has ground.
    let followed =
        play_with(&dir.0, &bundle, "followed", "60 press right\n150 release right\n", &["--camera", "follow"]);
    assert_eq!(followed.at["ball"], pushed.at["ball"]);
    assert_eq!(pushed.at["view"], still.at["view"]);
    for (axis, offset) in [0.0, 3.5, 7.0].into_iter().enumerate() {
        let want = followed.at["ball"][axis] + offset;
        assert!((followed.at["view"][axis] - want).abs() < 0.001, "{:?}", followed.at["view"]);
    }
    let middle = |frame: &(usize, usize, Vec<[f32; 4]>)| frame.2[frame.1 / 2 * frame.0 + frame.0 / 2];
    assert!(red(middle(&followed.frame)), "{:?}", middle(&followed.frame));
    assert!(!red(middle(&pushed.frame)), "{:?}", middle(&pushed.frame));
    assert_eq!(followed.counts["shown"], followed.counts["commits"]);
}

#[test]
fn a_bundle_with_a_blob_missing_or_changed_does_not_open() {
    let dir = Dir::new("damaged");
    let bundle = bundle(&dir.0);
    let run = |bundle: &Path| {
        Command::new(env!("CARGO_BIN_EXE_ludus-yard"))
            .arg("--bundle").arg(bundle)
            .arg("--worker").arg(env("LUDUS_WORKER"))
            .arg("--shaders").arg(env("LUDUS_SHADERS"))
            .args(["--frames", "1", "--extent", "64x36"])
            .output()
            .unwrap()
    };
    assert!(run(&bundle).status.success(), "the bundle opens before it is damaged");

    let mut blobs: Vec<PathBuf> =
        std::fs::read_dir(bundle.join("assets")).unwrap().map(|e| e.unwrap().path()).collect();
    blobs.sort();
    let mut bytes = std::fs::read(&blobs[0]).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&blobs[0], &bytes).unwrap();
    let changed = run(&bundle);
    assert!(!changed.status.success(), "a blob that is not what its name says was accepted");
    assert!(String::from_utf8_lossy(&changed.stderr).contains("refused"), "{}", String::from_utf8_lossy(&changed.stderr));

    std::fs::remove_file(&blobs[0]).unwrap();
    let missing = run(&bundle);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("refused"), "{}", String::from_utf8_lossy(&missing.stderr));

    let mut index = std::fs::read(bundle.join("scene.ludus")).unwrap();
    index.push(0);
    std::fs::write(bundle.join("scene.ludus"), &index).unwrap();
    let padded = run(&bundle);
    assert!(String::from_utf8_lossy(&padded.stderr).contains("scene.ludus: index has bytes left over"));
}

/// The shape the system gives a game on Atrium, with this test standing in
/// for the system: it starts the worker, tells it whose it is and hands it
/// the title's assets as a descriptor; the game is given only its end of
/// the scene channel, and never names or starts a worker.
#[test]
fn a_game_handed_its_scene_channel_runs_against_a_supervised_worker() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;

    let dir = Dir::new("handed");
    let bundle = bundle(&dir.0);
    let (game_end, worker_end) = UnixStream::pair().unwrap();
    let (mut control, worker_control) = UnixStream::pair().unwrap();
    control.set_read_timeout(Some(std::time::Duration::from_secs(60))).unwrap();
    let mut worker = Command::new(env("LUDUS_WORKER"))
        .args(["--supervised", "stdout", "--extent", "320x180"])
        .arg("--shaders").arg(env("LUDUS_SHADERS"))
        .stdin(Stdio::from(OwnedFd::from(worker_end)))
        .stdout(Stdio::from(OwnedFd::from(worker_control)))
        .spawn()
        .unwrap();

    let mut line = |control: &mut UnixStream| {
        let mut out = Vec::new();
        let mut byte = [0u8; 1];
        while control.read_exact(&mut byte).is_ok() && byte[0] != b'\n' {
            out.push(byte[0]);
        }
        String::from_utf8(out).unwrap()
    };
    writeln!(control, "START {} 1 {} assets", "5a".repeat(16), 64 << 20).unwrap();
    assert_eq!(line(&mut control), "SEND_ASSETS");
    let assets = std::fs::File::open(bundle.join("assets")).unwrap();
    atrium_fdpass::send_fd(control.as_raw_fd(), assets.as_raw_fd()).unwrap();
    let ready = line(&mut control);
    assert!(ready.starts_with("READY ") && ready.len() > 6, "{ready}");

    // The game: no worker, no shaders, no assets path. An autoplay script in
    // its bundle, as a signed bundle would carry one.
    // It holds before its first frame until whoever launched it says go,
    // which is how a gate inspects a game's jail while the game is alive.
    std::fs::write(bundle.join("autoplay"), "0 hold\n60 press right\n150 release right\n300 end\n").unwrap();
    let (mut game_control, game_out) = UnixStream::pair().unwrap();
    game_control.set_read_timeout(Some(std::time::Duration::from_secs(120))).unwrap();
    let mut game = Command::new(env!("CARGO_BIN_EXE_ludus-yard"))
        .args(["--scene", "stdin", "--frames", "300"])
        .arg("--bundle").arg(&bundle)
        .arg("--input").arg(bundle.join("autoplay"))
        .stdin(Stdio::from(OwnedFd::from(game_end)))
        .stdout(Stdio::from(OwnedFd::from(game_out)))
        .spawn()
        .unwrap();
    assert_eq!(line(&mut game_control), "holding 0");
    game_control.write_all(b"GO\n").unwrap();
    let mut said = Vec::new();
    game_control.read_to_end(&mut said).unwrap();
    assert!(game.wait().unwrap().success());
    let report = BufReader::new(&said[..]).lines().map(Result::unwrap).collect::<Vec<_>>();
    let value = |name: &str| -> String {
        report.iter().find_map(|l| l.strip_prefix(&format!("{name} "))).unwrap_or_else(|| panic!("no {name}")).to_string()
    };
    assert!(value("at ball").starts_with("2.19"), "{}", value("at ball"));
    assert_eq!(value("shown"), value("commits"));
    assert_eq!(value("device-bytes-at-open"), value("device-bytes-at-end"));
    assert!(worker.wait().unwrap().success(), "the worker ends cleanly when its owner quits");

    // A worker told nothing, or told nonsense, never draws.
    for start in ["", "START nonsense 1 1 none\n", "HELLO\n"] {
        let (_game_end, worker_end) = UnixStream::pair().unwrap();
        let (mut control, worker_control) = UnixStream::pair().unwrap();
        let mut worker = Command::new(env("LUDUS_WORKER"))
            .args(["--supervised", "stdout"])
            .arg("--shaders").arg(env("LUDUS_SHADERS"))
            .stdin(Stdio::from(OwnedFd::from(worker_end)))
            .stdout(Stdio::from(OwnedFd::from(worker_control)))
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        control.write_all(start.as_bytes()).unwrap();
        control.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(!worker.wait().unwrap().success(), "{start:?}");
        let mut rest = String::new();
        let _ = control.read_to_string(&mut rest);
        assert!(!rest.contains("READY"), "{start:?}: {rest}");
    }
}

/// A play with saves kept in `saves`: what the game printed, by first word.
fn play_saving(bundle: &Path, saves: &Path, frames: &str, input: &Path) -> Vec<Vec<String>> {
    let out = Command::new(env!("CARGO_BIN_EXE_ludus-yard"))
        .arg("--bundle").arg(bundle)
        .arg("--worker").arg(env("LUDUS_WORKER"))
        .arg("--shaders").arg(env("LUDUS_SHADERS"))
        .args(["--frames", frames, "--extent", "320x180"])
        .arg("--input").arg(input)
        .arg("--saves").arg(saves)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().lines().map(|l| l.split(' ').map(str::to_owned).collect()).collect()
}

#[test]
fn the_next_play_starts_where_the_last_one_left_the_ball() {
    let dir = Dir::new("save");
    let cooked = bundle(&dir.0);
    let saves = dir.0.join("saves");
    let input = dir.0.join("push.input");
    std::fs::write(&input, "60 press right\n150 release right\n").unwrap();
    let line = |lines: &[Vec<String>], first: &str, second: &str| -> Option<[f32; 3]> {
        let l = lines.iter().find(|l| l[0] == first && l.get(1).map(String::as_str) == Some(second))?;
        Some([l[2].parse().unwrap(), l[3].parse().unwrap(), l[4].parse().unwrap()])
    };

    let first = play_saving(&cooked, &saves, "300", &input);
    assert!(first.iter().any(|l| l == &["save", "none"]), "the first play finds no save");
    assert!(line(&first, "restored", "ball").is_none());
    let ended = line(&first, "at", "ball").unwrap();
    assert!(ended[0] > 1.0, "the push moved the ball to x = {}", ended[0]);
    assert_eq!(line(&first, "saved", "ball"), Some(ended));

    // No frames: the second play only opens, restores and leaves, and the
    // ball is where the first left it, not where the level puts it.
    let second = play_saving(&cooked, &saves, "0", &input);
    assert_eq!(line(&second, "restored", "ball"), Some(ended));
    assert_eq!(line(&second, "at", "ball"), Some(ended));

    // A save that is not whole is said and not used.
    let path = saves.join("yard.save");
    let mut bytes = std::fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&path, &bytes).unwrap();
    let third = play_saving(&cooked, &saves, "0", &input);
    assert!(line(&third, "restored", "ball").is_none());
    assert!(line(&third, "at", "ball").unwrap()[0].abs() < 1e-3, "the level's own place");
}

#[test]
fn the_course_is_timed_to_its_goal_and_only_a_better_time_replaces_the_best() {
    let dir = Dir::new("course");
    let cooked = bundle(&dir.0);
    let saves = dir.0.join("saves");
    let (to_goal, away) = (dir.0.join("goal.input"), dir.0.join("away.input"));
    // The goal is down and to the left of where the ball lands, with a
    // wall across the straight line to it. The way round: left past the
    // wall's end, stopped by an equal push back, then down over the ramp.
    let straight = dir.0.join("straight.input");
    std::fs::write(&straight, "60 press left\n60 press down\n").unwrap();
    std::fs::write(
        &to_goal,
        "60 press left\n128 release left\n128 press right\n196 release right\n196 press down\n",
    )
    .unwrap();
    std::fs::write(&away, "60 press right\n150 release right\n").unwrap();
    let number = |lines: &[Vec<String>], name: &str| -> Option<u64> {
        lines.iter().find(|l| l[0] == name).map(|l| l[1].parse().unwrap())
    };
    let kept = || ludus::save::Saves::at(&saves).read("best").unwrap().map(|b| String::from_utf8(b).unwrap());
    // Each play starts from the level's own place for the ball.
    let afresh = || {
        let _ = std::fs::remove_file(saves.join("yard.save"));
    };

    // A play that goes elsewhere is not timed and keeps no best time.
    let missed = play_saving(&cooked, &saves, "300", &away);
    assert_eq!((number(&missed, "goal"), number(&missed, "goal-missed"), number(&missed, "best")), (None, Some(1), None));
    assert_eq!(kept(), None);

    // Nor does the straight line get there: the wall turns the ball away.
    afresh();
    let blocked = play_saving(&cooked, &saves, "400", &straight);
    assert_eq!((number(&blocked, "goal"), number(&blocked, "goal-missed")), (None, Some(1)));
    assert_eq!(kept(), None);

    afresh();
    let first = play_saving(&cooked, &saves, "400", &to_goal);
    let steps = number(&first, "goal").expect("the ball reached the goal");
    // Ten metres with a stop on the way: seconds, not a step or two, and
    // before the play ended.
    assert!(steps > 60 && steps < 340, "{steps} steps");
    assert_eq!(number(&first, "best"), Some(steps));
    assert_eq!(kept(), Some(format!("steps {steps}\n")));

    // The action button starts the course again: after a false start it
    // is pressed, and the same route, begun as long after the restart as
    // it was after the level opened, takes exactly as long. Held on, it
    // restarts once.
    let restarted = dir.0.join("restart.input");
    std::fs::write(
        &restarted,
        "60 press left\n100 release left\n150 press action\n170 release action\n\
         210 press left\n278 release left\n278 press right\n346 release right\n346 press down\n",
    )
    .unwrap();
    afresh();
    let again = play_saving(&cooked, &saves, "550", &restarted);
    assert_eq!(number(&again, "restarts"), Some(1));
    assert_eq!(number(&again, "goal"), Some(steps));
    assert_eq!(number(&first, "restarts"), None);

    // The same play again ties: the best stands. A better time on record
    // is not replaced by a worse play, and a worse one is.
    for (on_record, best) in [(steps, steps), (steps - 1, steps - 1), (steps + 500, steps)] {
        ludus::save::Saves::at(&saves).write("best", format!("steps {on_record}\n").as_bytes()).unwrap();
        afresh();
        let again = play_saving(&cooked, &saves, "400", &to_goal);
        assert_eq!(number(&again, "goal"), Some(steps), "the play is the same each time");
        assert_eq!(number(&again, "best"), Some(best));
        assert_eq!(kept(), Some(format!("steps {best}\n")));
    }
}

#[test]
fn the_ball_landing_is_heard_and_nothing_is_heard_before_it() {
    let dir = Dir::new("sound");
    let cooked = bundle(&dir.0);
    let (input, sound) = (dir.0.join("none.input"), dir.0.join("yard.f32"));
    std::fs::write(&input, "").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_ludus-yard"))
        .arg("--bundle").arg(&cooked)
        .arg("--worker").arg(env("LUDUS_WORKER"))
        .arg("--shaders").arg(env("LUDUS_SHADERS"))
        .args(["--frames", "120", "--extent", "320x180"])
        .arg("--input").arg(&input)
        .arg("--sound").arg(&sound)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let said = String::from_utf8(out.stdout).unwrap();
    let count = |name: &str| -> u64 {
        said.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(' ')?.parse().ok()).unwrap()
    };
    // 800 frames a step, sound or silence, for every step.
    assert_eq!(count("sound-frames"), 120 * 800);
    let knocks = count("knocks");
    assert!((1..=6).contains(&knocks), "the ball landed and bounced at most a few times: {knocks} knocks");
    let samples: Vec<f32> = std::fs::read(&sound)
        .unwrap()
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
        .collect();
    assert_eq!(samples.len(), 120 * 800);
    assert!(samples.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    // The first step that is not silent is the step the ball landed in:
    // after it had fallen for a while, and with silence all the way there.
    let first = samples.iter().position(|s| *s != 0.0).expect("a knock is in the sound") / 800;
    assert!((20..100).contains(&first), "the first sound is at step {first}");
    let energy: f32 = samples[first * 800..(first + 10) * 800].iter().map(|s| s * s).sum();
    assert!(energy > 1.0, "the knock is a sound, not a click: energy {energy}");
}

#[test]
fn a_pile_of_crates_falls_as_one_batch() {
    let dir = Dir::new("pile");
    let bundle = bundle(&dir.0);
    let plain = play(&dir.0, &bundle, "plain", "");
    let pile = play_with(&dir.0, &bundle, "pile", "", &["--crates", "200"]);
    let count = |name: &str| *pile.counts.get(name).unwrap_or_else(|| panic!("no {name}"));
    assert_eq!(count("crates"), 200);
    // Every crate fell, so every row was sent again at least once, and none
    // of that was a placement: the level's own models moved as they do
    // without the pile.
    assert!(count("rows") >= 200 * 10, "{} rows were sent", count("rows"));
    assert_eq!(count("placements"), plain.counts["placements"]);
    assert_eq!(pile.at["ball"], plain.at["ball"]);
    // What the device took after the level opened is rows and nothing
    // else: 52 bytes each, and at least the whole pile once.
    let rows = count("device-bytes-at-end") - count("device-bytes-at-open");
    assert!(rows >= 200 * 52 && rows % 52 == 0, "{rows} bytes went to the device after the level");
    assert_eq!(count("shown"), count("commits"));
    // The pile is in the picture.
    let differ = pile.frame.2.iter().zip(&plain.frame.2)
        .filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > 0.02))
        .count();
    assert!(differ > 400, "the pile changed {differ} pixels of the last frame");
}

#[test]
fn the_waver_sways_by_its_cooked_clip_and_costs_its_joints() {
    let dir = Dir::new("waver");
    let plain_bundle = bundle(&dir.0);
    let bundle = bundle_of(&dir.0, "figure", &["--figure"]);
    let plain = play(&dir.0, &plain_bundle, "plain", "");
    let swayed = play(&dir.0, &bundle, "swayed", "");
    let count = |name: &str| *swayed.counts.get(name).unwrap_or_else(|| panic!("no {name}"));
    assert_eq!(count("waver"), 1);
    assert!(!plain.counts.contains_key("waver") && !plain.counts.contains_key("joints"));
    // Three hundred steps of a clip that turns two of the three joints:
    // two joints a step, and no placement the plain yard does not send.
    assert_eq!(count("joints"), 600);
    assert_eq!(count("placements"), plain.counts["placements"]);
    assert_eq!(swayed.at["ball"], plain.at["ball"]);
    // Every step moved something, so every step was a version, and the
    // last one was shown.
    assert_eq!(count("commits"), 301);
    assert_eq!(count("shown"), count("commits"));
    // What the device took after the level opened is joints and nothing
    // else: 48 bytes each, the two that move.
    let joints = count("device-bytes-at-end") - count("device-bytes-at-open");
    assert!(joints >= 96 && joints % 96 == 0, "{joints} bytes went to the device after the level");
    // The waver is in the picture.
    let differ = swayed.frame.2.iter().zip(&plain.frame.2)
        .filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > 0.02))
        .count();
    assert!(differ > 150, "the waver changed {differ} pixels of the last frame");
    println!("the waver: {} joints sent, {joints} bytes to the device, {differ} pixels of the last frame", count("joints"));
}

#[test]
fn the_walker_stands_with_both_feet_on_the_ramp_and_falls_when_the_ball_comes() {
    let dir = Dir::new("walker");
    let plain_bundle = bundle(&dir.0);
    let bundle = bundle_of(&dir.0, "walker", &["--walker"]);
    let plain = play(&dir.0, &plain_bundle, "plain", "");
    let stood = play(&dir.0, &bundle, "stood", "");
    let near = |a: [f32; 3], b: [f32; 3], far: f32| a.iter().zip(&b).all(|(a, b)| (a - b).abs() < far);
    // The ramp's top goes through (0.1 + 0.1 / cos 0.2) at z = 2.5 and up
    // by tan 0.2 a metre; it faces (0, cos 0.2, -sin 0.2). The feet are
    // 0.2 m either way of its middle, each ankle 0.08 m off it.
    let (sin, cos) = 0.2f32.sin_cos();
    let top = |z: f32| 0.1 + 0.1 / cos + (z - 2.5) * sin / cos;
    let ankle = |z: f32| [-5.25, top(z) + 0.08 * cos, z - 0.08 * sin];
    let (left, right) = (stood.at["walker-ankle.l"], stood.at["walker-ankle.r"]);
    assert!(near(left, ankle(2.3), 1e-3), "{left:?} is not {:?}", ankle(2.3));
    assert!(near(right, ankle(2.7), 1e-3), "{right:?} is not {:?}", ankle(2.7));
    // The left leg, on the lower side, is straight as drawn; the right one
    // bends forward, and the hips are over the middle still.
    let (straight, bent) = (stood.at["walker-knee.l"], stood.at["walker-knee.r"]);
    assert!((straight[0] + 5.25).abs() < 2e-2 && bent[0] > -5.25 + 0.1, "{straight:?} {bent:?}");
    let hips = stood.at["walker-hips"];
    let over = (0.84f32 * 0.84 - (0.08 * sin) * (0.08 * sin)).sqrt();
    assert!(near(hips, [-5.25, ankle(2.3)[1] + over, 2.5], 1e-3), "{hips:?}");
    // Standing costs nothing: every joint was sent once, for the first
    // step, and none after.
    assert_eq!(stood.counts["joints"], 13);
    assert_eq!(stood.counts["placements"], plain.counts["placements"]);
    assert!(!stood.counts.contains_key("fallen"));
    let changed = |a: &Played, b: &Played| {
        a.frame.2.iter().zip(&b.frame.2).filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > 0.02)).count()
    };
    let shown = changed(&stood, &plain);
    assert!(shown > 300, "the walker changed {shown} pixels");

    // The ball rolled over the ramp on the course's own route fells it.
    let route = "60 press left\n128 release left\n128 press right\n196 release right\n196 press down\n";
    let fell = play_with(&dir.0, &bundle, "felled", route, &["--frames", "900"]);
    let step = fell.counts["fallen"];
    assert!(step > 196 && step < 400, "{step}");
    let joints: Vec<_> = fell.at.iter().filter(|(name, _)| name.starts_with("walker-")).collect();
    assert_eq!(joints.len(), 13);
    for (name, at) in &joints {
        assert!(at[1] > 0.0 && at[1] < 0.6, "{name} ends at {at:?}");
    }
    // Bones keep their lengths.
    let long = |a: &str, b: &str| {
        let (a, b) = (fell.at[a], fell.at[b]);
        a.iter().zip(&b).map(|(a, b)| (a - b) * (a - b)).sum::<f32>().sqrt()
    };
    for (a, b, want) in [("walker-hip.l", "walker-knee.l", 0.42), ("walker-knee.r", "walker-ankle.r", 0.42), ("walker-arm.l", "walker-elbow.l", 0.28)] {
        assert!((long(a, b) - want).abs() < 1e-3, "{a} to {b} is {}", long(a, b));
    }

    // The course started again finds it standing where it stood.
    let again = play_with(&dir.0, &bundle, "again", &format!("{route}500 release down\n500 press action\n520 release action\n"), &["--frames", "560"]);
    assert_eq!(again.counts["restarts"], 1);
    assert!(near(again.at["walker-ankle.l"], left, 1e-3) && near(again.at["walker-hips"], hips, 1e-3), "{:?}", again.at);
    println!(
        "the walker: feet at {left:?} and {right:?}, {shown} pixels; felled at step {step}, {} joints sent",
        fell.counts["joints"]
    );
}

#[test]
fn the_fountain_sprays_from_its_basin_and_costs_one_emitter_a_step() {
    let dir = Dir::new("fountain");
    let plain_bundle = bundle(&dir.0);
    let bundle = bundle_of(&dir.0, "fountain", &["--fountain"]);
    let plain = play(&dir.0, &plain_bundle, "plain", "");
    let sprayed = play(&dir.0, &bundle, "sprayed", "");
    let count = |name: &str| *sprayed.counts.get(name).unwrap_or_else(|| panic!("no {name}"));
    assert_eq!(count("fountain"), 1);
    assert!(!plain.counts.contains_key("fountain") && !plain.counts.contains_key("sprays"));
    // Three hundred steps: the emitter's numbers once a step, and no
    // placement the plain yard does not send.
    assert_eq!(count("sprays"), 300);
    assert_eq!(count("placements"), plain.counts["placements"]);
    assert_eq!(sprayed.at["ball"], plain.at["ball"]);
    // The level, the level with its fountain, and one a step.
    assert_eq!(count("commits"), 302);
    assert_eq!(count("shown"), count("commits"));
    // A step costs the channel the emitter's record and a commit: far
    // less than one particle row each for the 135 that are alive.
    let moved = (count("move-bytes") - plain.counts["move-bytes"]) / 300;
    assert!((60..400).contains(&moved), "a step of the fountain put {moved} bytes on the channel");
    // The basin and its water are in the picture.
    let differ = sprayed.frame.2.iter().zip(&plain.frame.2)
        .filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > 0.02))
        .count();
    assert!(differ > 150, "the fountain changed {differ} pixels of the last frame");
    println!("the fountain: {} emitters sent, {moved} bytes a step, {differ} pixels of the last frame", count("sprays"));
}

#[test]
fn the_lit_yard_has_its_lamp_its_spot_and_its_steel_orb_and_they_cost_no_step_a_byte() {
    let dir = Dir::new("lit");
    let plain_bundle = bundle(&dir.0);
    let bundle = bundle_of(&dir.0, "lit", &["--lit"]);
    let plain = play(&dir.0, &plain_bundle, "plain", "");
    let lit = play(&dir.0, &bundle, "lit", "");
    let count = |name: &str| *lit.counts.get(name).unwrap_or_else(|| panic!("no {name}"));
    assert_eq!((count("lights"), count("shadowed")), (2, 1));
    assert!(!plain.counts.contains_key("lights"));
    // Lights that stand still are sent once with the level: the ball
    // falls as it did and a step costs the channel what it cost.
    assert_eq!(lit.at["ball"], plain.at["ball"]);
    assert_eq!(count("placements"), plain.counts["placements"]);
    assert_eq!(count("move-bytes"), plain.counts["move-bytes"]);
    assert_eq!(count("shown"), count("commits"));
    // The lamp over the ramp, the spot's pool and the orb are in the picture.
    let differ = lit.frame.2.iter().zip(&plain.frame.2)
        .filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > 0.02))
        .count();
    assert!(differ > 2_000, "the lights and the orb changed {differ} pixels of the last frame");
    println!("the lit yard: {} lights, {} casting shadows, {differ} pixels of the last frame", count("lights"), count("shadowed"));
}

#[test]
fn the_toon_ball_is_drawn_by_the_yards_own_stage_and_costs_no_step_a_byte() {
    let dir = Dir::new("toon");
    let plain_bundle = bundle(&dir.0);
    let bundle = bundle_of(&dir.0, "toon", &["--toon"]);
    let plain = play(&dir.0, &plain_bundle, "plain", "");
    let toon = play(&dir.0, &bundle, "toon", "");
    let count = |name: &str| *toon.counts.get(name).unwrap_or_else(|| panic!("no {name}"));
    assert_eq!(count("looks"), 1);
    assert!(!plain.counts.contains_key("looks"));
    // The same play: the stage and its numbers went with the level, and
    // no step sends anything the plain yard does not.
    assert_eq!(toon.at["ball"], plain.at["ball"]);
    for same in ["placements", "commits", "shown", "move-bytes"] {
        assert_eq!(count(same), plain.counts[same], "{same}");
    }
    let more = count("level-bytes") - plain.counts["level-bytes"];
    assert!((1..400).contains(&more), "the look put {more} bytes on the channel");
    // The ball, and nothing but a ball's worth of the picture, differs.
    let differ = toon.frame.2.iter().zip(&plain.frame.2)
        .filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > 0.02))
        .count();
    let all = toon.frame.2.len();
    assert!(differ > 100 && differ < all / 20, "the stage changed {differ} of {all} pixels of the last frame");
    println!("the toon ball: {more} bytes with the level, {differ} of {all} pixels of the last frame");
}

#[test]
fn the_yard_written_as_a_level_plays_as_its_gltf_does_and_its_value_is_the_push() {
    let dir = Dir::new("level");
    let options = ["--fountain", "--toon", "--lit"];
    let gltf = bundle_of(&dir.0, "gltf", &options);
    let source = dir.0.join("source");
    assert!(Command::new("python3").arg(env("LUDUS_YARD_FIXTURE")).arg(&source).args(options).status().unwrap().success());
    let text = std::fs::read_to_string(env("LUDUS_YARD_FIXTURE").with_file_name("yard.toml")).unwrap();
    let level = |name: &str, push: &str| {
        assert_eq!(text.matches("\npush = 0.05\n").count(), 1);
        let written = source.join(format!("{name}.toml"));
        std::fs::write(&written, text.replace("\npush = 0.05\n", &format!("\npush = {push}\n"))).unwrap();
        let cooked = dir.0.join(name);
        let cook = Command::new(env("LUDUS_COOK")).arg(written).arg(&cooked).output().unwrap();
        assert!(cook.status.success(), "{}", String::from_utf8_lossy(&cook.stderr));
        cooked
    };
    let held = "60 press left\n75 release left\n";
    let from_gltf = play(&dir.0, &gltf, "gltf", held);
    let same = play(&dir.0, &level("same", "0.05"), "same", held);
    let harder = play(&dir.0, &level("harder", "0.1"), "harder", held);
    let wrong = level("wrong", "\"hard\"");

    // The same play: every body ends where it did, and the picture is the
    // same but for rounding in the placements.
    assert!(from_gltf.at["ball"][0] < -0.5, "the ball was pushed: {:?}", from_gltf.at["ball"]);
    for (name, at) in &from_gltf.at {
        let now = same.at[name];
        assert!(at.iter().zip(&now).all(|(a, b)| (a - b).abs() < 0.01), "{name}: {at:?} {now:?}");
    }
    let differ = same.frame.2.iter().zip(&from_gltf.frame.2)
        .filter(|(a, b)| (0..3).any(|c| (a[c] - b[c]).abs() > 0.02))
        .count();
    let all = same.frame.2.len();
    assert!(differ < all / 500, "{differ} of {all} pixels differ");
    println!("the yard as a level: {differ} of {all} pixels of the last frame differ from the glTF scene's");

    // The one number in the text is what the game pushes with.
    assert!(harder.at["ball"][0] < from_gltf.at["ball"][0] - 0.3, "{:?} {:?}", harder.at["ball"], from_gltf.at["ball"]);
    // And a value of another kind stops the game, which says why.
    let out = Command::new(env!("CARGO_BIN_EXE_ludus-yard"))
        .arg("--bundle").arg(&wrong)
        .arg("--worker").arg(env("LUDUS_WORKER"))
        .arg("--shaders").arg(env("LUDUS_SHADERS"))
        .args(["--frames", "3"])
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("the level's value \"push\" is text, not a number"), "{said}");
}
