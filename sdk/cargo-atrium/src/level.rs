//! A game's level (docs/spec/ludus.md §9.37): a project with a `level.toml`
//! beside its `atrium.toml` has it cooked into `assets/level/` by `run` and
//! `bundle`, where `ludus::play` finds it in the bundle. The cooker is a
//! program of its own, `ludus-cook`: this finds it, runs it into a folder
//! beside the last cooked level and puts the new one in its place only when
//! it is whole.

use std::fs::TryLockError;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The level a project's author writes.
pub const SOURCE: &str = "level.toml";
/// Where the cooked one goes, in the project and in the bundle.
pub const COOKED: &str = "assets/level";
/// The one being cooked and the one being replaced. Dot names: a bundle
/// carries no such file.
const COOKING: &str = "assets/.level.new";
const REPLACED: &str = "assets/.level.old";

/// The cooker: what `$LUDUS_COOK` names, else the one beside this program,
/// else the one on `path`.
fn cooker(named: Option<PathBuf>, beside: Option<&Path>, path: &str) -> Result<PathBuf, String> {
    if let Some(named) = named {
        return if named.is_file() { Ok(named) } else { Err(format!("LUDUS_COOK: {} is not a file", named.display())) };
    }
    beside.map(|dir| dir.join("ludus-cook")).filter(|p| p.is_file())
        .or_else(|| crate::cross::find_tool(&["ludus-cook"], path))
        .ok_or_else(|| format!("{SOURCE} needs ludus-cook, the level cooker: it comes with cargo-atrium; or build it from an \
                                Atrium checkout's ludus-cook/ and name it in LUDUS_COOK"))
}

/// Remove what a cook that was cut short left. Not followed if it is a link.
fn clear(dir: &Path) -> Result<(), String> {
    let gone = match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(dir),
        Ok(_) => std::fs::remove_file(dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    };
    gone.map_err(|e| format!("{}: {e}", dir.display()))
}

/// How long a cook waits for another to end.
const TURN: Duration = Duration::from_secs(60);

/// One cook at a time: an editor cooks while a run may too. The lock is on
/// the folder and goes with the handle that comes back.
fn turn(assets: &Path, wait: Duration) -> Result<std::fs::File, String> {
    let dir = std::fs::File::open(assets).map_err(|e| format!("{}: {e}", assets.display()))?;
    let until = Instant::now() + wait;
    loop {
        match dir.try_lock() {
            Ok(()) => return Ok(dir),
            Err(TryLockError::WouldBlock) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            Err(TryLockError::WouldBlock) => {
                return Err(format!("another cook has held {} for {} s: is one stuck?", assets.display(), wait.as_secs()));
            }
            Err(TryLockError::Error(e)) => return Err(format!("{}: {e}", assets.display())),
        }
    }
}

/// Cook the project's level with `cooker`. What the cooker said comes back;
/// when it refuses, the last cooked level stays as it was.
fn cook_with(proj: &Path, cooker: &Path) -> Result<String, String> {
    let assets = proj.join("assets");
    crate::icon::real_dir(&assets, true)?;
    let _turn = turn(&assets, TURN)?;
    let (cooked, cooking, replaced) = (proj.join(COOKED), proj.join(COOKING), proj.join(REPLACED));
    let cut_short = [&cooking, &replaced].iter().any(|dir| std::fs::symlink_metadata(dir).is_ok());
    clear(&cooking)?;
    let run = Command::new(cooker).arg(proj.join(SOURCE)).arg(&cooking).output()
        .map_err(|e| format!("{}: {e}", cooker.display()))?;
    if !run.status.success() {
        let _ = clear(&cooking);
        let said = String::from_utf8_lossy(&run.stderr);
        return Err(match said.trim() {
            "" => format!("{SOURCE} was not cooked: ludus-cook ended with {}", run.status),
            said => format!("{SOURCE} was not cooked: {said}"),
        });
    }
    if !cooking.join("scene.ludus").is_file() {
        return Err(format!("{} wrote no level", cooker.display()));
    }
    clear(&replaced)?;
    if std::fs::symlink_metadata(&cooked).is_ok() {
        std::fs::rename(&cooked, &replaced).map_err(|e| format!("{}: {e}", cooked.display()))?;
    }
    std::fs::rename(&cooking, &cooked).map_err(|e| format!("{}: {e}", cooked.display()))?;
    clear(&replaced)?;
    let said = String::from_utf8_lossy(&run.stdout);
    Ok(match cut_short {
        true => format!("an earlier cook of {SOURCE} was cut short; cooked it again\n{}", said.trim_end()),
        false => said.trim_end().to_string(),
    })
}

/// Cook the level of the project in `proj`, if it has one.
pub fn cook(proj: &Path) -> Result<Option<String>, String> {
    if !proj.join(SOURCE).is_file() {
        return Ok(None);
    }
    let exe = std::env::current_exe().ok();
    let cooker = cooker(
        std::env::var_os("LUDUS_COOK").map(PathBuf::from),
        exe.as_deref().and_then(Path::parent),
        &std::env::var("PATH").unwrap_or_default(),
    )?;
    cook_with(proj, &cooker).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("cargo-atrium-level-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A cooker that cooks a level to its own text, and refuses one that
    /// says "bad" after it has written a part.
    fn stand_in(d: &Path) -> PathBuf {
        let p = d.join("ludus-cook");
        std::fs::write(&p, "#!/bin/sh\nmkdir -p \"$2/assets\" && cp \"$1\" \"$2/assets/blob\"\n\
            if grep -q bad \"$1\"; then echo 'piece \"x\": no such node' >&2; exit 1; fi\n\
            cp \"$1\" \"$2/scene.ludus\"; echo cooked 1 models\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn a_cooked_level_replaces_the_last_and_a_refused_one_does_not() {
        let d = dir("cook");
        let cooker = stand_in(&d);
        let proj = d.join("game");
        std::fs::create_dir_all(proj.join("assets/.level.new/assets")).unwrap();
        std::fs::write(proj.join("assets/.level.new/assets/stale"), "x").unwrap();
        for (text, first) in [("one", "an earlier cook of level.toml was cut short; cooked it again"), ("two", "cooked 1 models")] {
            std::fs::write(proj.join(SOURCE), text).unwrap();
            assert_eq!(cook_with(&proj, &cooker).unwrap().lines().next(), Some(first));
            assert_eq!(std::fs::read_to_string(proj.join("assets/level/scene.ludus")).unwrap(), text);
        }
        std::fs::write(proj.join(SOURCE), "bad").unwrap();
        let said = cook_with(&proj, &cooker).unwrap_err();
        assert!(said.contains("no such node"), "{said}");
        assert_eq!(std::fs::read_to_string(proj.join("assets/level/scene.ludus")).unwrap(), "two");
        // Nothing half made is left, and a bundle takes the level's files.
        let left: Vec<_> = std::fs::read_dir(proj.join("assets")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["level"]);
        assert_eq!(crate::icon::asset_files(&proj).unwrap(), ["assets/level/assets/blob", "assets/level/scene.ludus"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn cooks_at_the_same_time_take_turns() {
        let d = dir("turns");
        let cooker = stand_in(&d);
        std::fs::write(d.join(SOURCE), "one").unwrap();
        std::thread::scope(|on| {
            let all: Vec<_> = (0..8).map(|_| on.spawn(|| cook_with(&d, &cooker))).collect();
            for one in all {
                // None found another's half-made level.
                assert_eq!(one.join().unwrap().as_deref(), Ok("cooked 1 models"));
            }
        });
        assert_eq!(std::fs::read_dir(d.join("assets")).unwrap().count(), 1);
        // One that never ends does not hold the next up for ever.
        let held = turn(&d.join("assets"), Duration::ZERO).unwrap();
        assert!(turn(&d.join("assets"), Duration::from_millis(120)).unwrap_err().contains("another cook"));
        drop(held);
        turn(&d.join("assets"), Duration::ZERO).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_link_for_assets_is_not_written_through() {
        let d = dir("link");
        let cooker = stand_in(&d);
        let (proj, other) = (d.join("game"), d.join("other"));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(proj.join(SOURCE), "one").unwrap();
        std::os::unix::fs::symlink(&other, proj.join("assets")).unwrap();
        assert!(cook_with(&proj, &cooker).unwrap_err().contains("is a link"));
        assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_cooker_is_the_named_one_then_the_one_beside_then_the_paths() {
        let d = dir("find");
        let (beside, on_path) = (d.join("beside"), d.join("path"));
        std::fs::create_dir_all(&beside).unwrap();
        std::fs::create_dir_all(&on_path).unwrap();
        let path = on_path.display().to_string();
        assert!(cooker(None, Some(&beside), &path).unwrap_err().contains("LUDUS_COOK"));
        let third = stand_in(&on_path);
        assert_eq!(cooker(None, Some(&beside), &path).unwrap(), third);
        let second = stand_in(&beside);
        assert_eq!(cooker(None, Some(&beside), &path).unwrap(), second);
        assert_eq!(cooker(Some(third.clone()), Some(&beside), "").unwrap(), third);
        assert!(cooker(Some(d.join("none")), Some(&beside), &path).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_project_without_a_level_cooks_nothing() {
        let d = dir("none");
        assert_eq!(cook(&d), Ok(None));
        assert!(!d.join("assets").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
