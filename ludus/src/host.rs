//! Running a game on a development host.
//!
//! On Atrium a game does not start its worker: the system does, in its own
//! jail, and hands the game its end of the scene channel. On a build host
//! there is no system, so this stands in for it: it starts `ludus-worker`
//! as a child with the cooked assets, and returns the game's end.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use ludus_scene::Scene;

pub struct WorkerOptions<'a> {
    /// The `ludus-worker` binary.
    pub worker: &'a Path,
    /// The directory of its compiled shaders.
    pub shaders: &'a Path,
    /// The cooked assets, files named by hash.
    pub assets: &'a Path,
    pub width: u32,
    pub height: u32,
    /// How many bytes of scene the game may hold.
    pub scene_limit: usize,
    /// Where the worker writes its last frame when the game quits.
    pub dump_last: Option<PathBuf>,
}

/// Start a worker and connect to it.
pub fn spawn_worker(options: &WorkerOptions<'_>) -> io::Result<(Scene, Child)> {
    let mut token = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut token)?;
    let token: String = token.iter().map(|b| format!("{b:02x}")).collect();
    let (ours, theirs) = UnixStream::pair()?;
    let mut command = Command::new(options.worker);
    command
        .arg("--token")
        .arg(token)
        .args(["--generation", "1"])
        .arg("--scene-limit")
        .arg(options.scene_limit.to_string())
        .arg("--shaders")
        .arg(options.shaders)
        .arg("--assets")
        .arg(options.assets)
        .arg("--extent")
        .arg(format!("{}x{}", options.width, options.height));
    if let Some(path) = &options.dump_last {
        command.arg("--dump-last").arg(path);
    }
    let mut child = command.stdin(Stdio::from(std::os::fd::OwnedFd::from(theirs))).spawn()?;
    // Close the parent's copy of `theirs` held inside `command` before connecting so
    // an immediate worker exit delivers EOF instead of stalling for STALL (90s).
    drop(command);
    match Scene::connect(ours) {
        Ok(scene) => Ok((scene, child)),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(io::Error::other(format!("the worker did not answer: {e}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn early_worker_exit_fails_fast_without_stall() {
        let false_bin = if Path::new("/usr/bin/false").is_file() {
            Path::new("/usr/bin/false")
        } else {
            Path::new("/bin/false")
        };
        let opts = WorkerOptions {
            worker: false_bin,
            shaders: Path::new("/nonexistent/shaders"),
            assets: Path::new("/nonexistent/assets"),
            width: 64,
            height: 64,
            scene_limit: 1024 * 1024,
            dump_last: None,
        };
        let start = Instant::now();
        let res = spawn_worker(&opts);
        let elapsed = start.elapsed();
        assert!(res.is_err(), "early worker exit must return Err");
        assert!(
            elapsed < Duration::from_secs(10),
            "spawn_worker stalled on early worker exit: {elapsed:?}"
        );
    }
}

