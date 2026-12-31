//! A game's level (docs/spec/ludus.md §9.37): a project with a `level.toml`
//! beside its `atrium.toml` has it cooked into `assets/level/` by `run` and
//! `bundle`, where `ludus::play` finds it in the bundle. The cooker is a
//! program of its own, `ludus-cook`: this finds it, runs it into a folder
//! beside the last cooked level and puts the new one in its place only when
//! it is whole. Each further level, `levels/NAME.toml`, is cooked with it
//! into `assets/level/more/NAME/`; the game has them in the order of their
//! names, after the first.

use std::fs::TryLockError;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The level a project's author writes.
pub const SOURCE: &str = "level.toml";
/// Where the further ones are, each `NAME.toml`.
pub const FURTHER: &str = "levels";
/// The most further levels a project has, and the longest name of one.
const MOST: usize = 31;
const LONGEST: usize = 32;
/// Where the cooked ones are, in the folder of the first.
const MORE: &str = "more";
/// Where the cooked one goes, in the project and in the bundle.
pub const COOKED: &str = "assets/level";
/// The one being cooked and the one being replaced. Dot names: a bundle
/// carries no such file.
const COOKING: &str = "assets/.level.new";
const REPLACED: &str = "assets/.level.old";
/// Where an editor's own cook goes, of a text that is not saved: beside the
/// levels, which stay as they are.
pub const DRAFT: &str = "assets/.level.draft";
const DRAFT_TEXT: &str = "assets/.level.draft.toml";
/// The longest level, in bytes, as the cooker reads it.
const MAX_TEXT: u64 = 4 << 20;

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

/// The names of a project's further levels, in their order. A file there
/// that is no `.toml` is the author's own; one that is and could not be a
/// level is said and not left out.
pub fn further(proj: &Path) -> Result<Vec<String>, String> {
    let dir = proj.join(FURTHER);
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        _ => crate::icon::real_dir(&dir, false)?,
    }
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(|e| format!("{FURTHER}: {e}"))? {
        let entry = entry.map_err(|e| format!("{FURTHER}: {e}"))?;
        let file = entry.file_name();
        let shown = file.to_string_lossy();
        let Some(name) = shown.strip_suffix(".toml").filter(|name| !name.starts_with('.')) else { continue };
        let plain = (1..=LONGEST).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !plain {
            return Err(format!("{FURTHER}/{shown}: a level's name is 1 to {LONGEST} of a-z, 0-9 and -"));
        }
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            return Err(format!("{FURTHER}/{shown}: not a file"));
        }
        names.push(name.to_owned());
        if names.len() > MOST {
            return Err(format!("{FURTHER}: more than {MOST} levels"));
        }
    }
    names.sort();
    Ok(names)
}

/// Cook the level `source` of a project, which the author knows as `called`,
/// into `to`, which is not there yet. Every level names its files from the
/// project's folder.
fn cook_one(proj: &Path, cooker: &Path, source: &str, called: &str, to: &Path) -> Result<String, String> {
    let run = Command::new(cooker).arg(proj.join(source)).arg(to).arg("--beside").arg(proj).output()
        .map_err(|e| format!("{}: {e}", cooker.display()))?;
    if !run.status.success() {
        let said = String::from_utf8_lossy(&run.stderr);
        return Err(match said.trim() {
            "" => format!("{called} was not cooked: ludus-cook ended with {}", run.status),
            said => format!("{called} was not cooked: {said}"),
        });
    }
    if !to.join("scene.ludus").is_file() {
        return Err(format!("{} wrote no level", cooker.display()));
    }
    Ok(String::from_utf8_lossy(&run.stdout).trim_end().to_string())
}

/// Cook all of a project's levels into `cooking`.
fn cook_all(proj: &Path, cooker: &Path, cooking: &Path) -> Result<String, String> {
    let further = further(proj)?;
    let mut said = cook_one(proj, cooker, SOURCE, SOURCE, cooking)?;
    let more = cooking.join(MORE);
    if !further.is_empty() {
        std::fs::create_dir(&more).map_err(|e| format!("{}: {e}", more.display()))?;
    }
    for name in further {
        let source = format!("{FURTHER}/{name}.toml");
        let its = cook_one(proj, cooker, &source, &source, &more.join(&name))?;
        said.push_str(&format!("\n{source}: {its}"));
    }
    Ok(said)
}

/// Cook the project's levels with `cooker`. What the cooker said comes back;
/// when it refuses one, the last cooked levels stay as they were.
fn cook_with(proj: &Path, cooker: &Path) -> Result<String, String> {
    let assets = proj.join("assets");
    crate::icon::real_dir(&assets, true)?;
    let _turn = turn(&assets, TURN)?;
    let (cooked, cooking, replaced) = (proj.join(COOKED), proj.join(COOKING), proj.join(REPLACED));
    let cut_short = [&cooking, &replaced].iter().any(|dir| std::fs::symlink_metadata(dir).is_ok());
    clear(&cooking)?;
    let said = cook_all(proj, cooker, &cooking).inspect_err(|_| {
        let _ = clear(&cooking);
    })?;
    replace(&cooked, &cooking, &replaced)?;
    Ok(match cut_short {
        true => format!("an earlier cook of {SOURCE} was cut short; cooked it again\n{said}"),
        false => said,
    })
}

/// Put what is in `cooking` where `cooked` is, by way of `replaced`.
fn replace(cooked: &Path, cooking: &Path, replaced: &Path) -> Result<(), String> {
    clear(replaced)?;
    if std::fs::symlink_metadata(cooked).is_ok() {
        std::fs::rename(cooked, replaced).map_err(|e| format!("{}: {e}", cooked.display()))?;
    }
    std::fs::rename(cooking, cooked).map_err(|e| format!("{}: {e}", cooked.display()))?;
    clear(replaced)
}

/// Cook the level that `text` is into [`DRAFT`] with `cooker`, and nothing
/// else. When it is refused the last one there stays.
fn draft_with(proj: &Path, cooker: &Path, text: &str) -> Result<String, String> {
    let assets = proj.join("assets");
    crate::icon::real_dir(&assets, true)?;
    let _turn = turn(&assets, TURN)?;
    let (cooking, source) = (proj.join(COOKING), proj.join(DRAFT_TEXT));
    clear(&cooking)?;
    clear(&source)?;
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        std::fs::File::create_new(&source)?.write_all(text.as_bytes())
    };
    let said = write().map_err(|e| format!("{DRAFT_TEXT}: {e}")).and_then(|()| cook_one(proj, cooker, DRAFT_TEXT, "the level as it stands", &cooking));
    clear(&source)?;
    if said.is_err() {
        let _ = clear(&cooking);
    }
    let said = said?;
    replace(&proj.join(DRAFT), &cooking, &proj.join(REPLACED))?;
    Ok(said)
}

/// The cooker this program uses.
fn found() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().ok();
    cooker(
        std::env::var_os("LUDUS_COOK").map(PathBuf::from),
        exe.as_deref().and_then(Path::parent),
        &std::env::var("PATH").unwrap_or_default(),
    )
}

/// Cook the levels of the project in `proj`, if it has a first one.
pub fn cook(proj: &Path) -> Result<Option<String>, String> {
    if !proj.join(SOURCE).is_file() {
        return Ok(None);
    }
    cook_with(proj, &found()?).map(Some)
}

/// Cook one level of the project in `proj`, of the text `from` gives, which
/// need not be saved, into [`DRAFT`].
pub fn draft(proj: &Path, from: impl std::io::Read) -> Result<String, String> {
    use std::io::Read;
    let mut text = Vec::new();
    from.take(MAX_TEXT + 1).read_to_end(&mut text).map_err(|e| format!("the level's text: {e}"))?;
    if text.len() as u64 > MAX_TEXT {
        return Err("the level's text is too large".into());
    }
    let text = String::from_utf8(text).map_err(|_| "the level isn't UTF-8 text".to_string())?;
    draft_with(proj, &found()?, &text)
}

/// What the project in `proj` has to build a level from: its glTF files,
/// and what can be placed of each, in the cooker's own words.
pub fn art(proj: &Path) -> Result<serde_json::Value, String> {
    let cooker = found()?;
    let run = Command::new(&cooker).arg("--art").arg(proj).output().map_err(|e| format!("{}: {e}", cooker.display()))?;
    if !run.status.success() {
        return Err(String::from_utf8_lossy(&run.stderr).trim().to_owned());
    }
    serde_json::from_slice(&run.stdout).map_err(|e| format!("{}: {e}", cooker.display()))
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
    fn further_levels_are_cooked_with_the_first_all_or_none() {
        let d = dir("further");
        let cooker = stand_in(&d);
        std::fs::create_dir(d.join(FURTHER)).unwrap();
        std::fs::write(d.join(SOURCE), "one").unwrap();
        for (name, text) in [("3-c", "three"), ("2-b", "two")] {
            std::fs::write(d.join(format!("levels/{name}.toml")), text).unwrap();
        }
        std::fs::write(d.join("levels/notes.md"), "bad").unwrap();
        assert_eq!(cook_with(&d, &cooker).unwrap(), "cooked 1 models\nlevels/2-b.toml: cooked 1 models\nlevels/3-c.toml: cooked 1 models");
        let cooked = |name: &str| std::fs::read_to_string(d.join(COOKED).join(name).join("scene.ludus")).ok();
        let all = || ["", "more/2-b", "more/3-c"].map(cooked);
        let whole = ["one", "two", "three"].map(|text| Some(text.to_owned()));
        assert_eq!(all(), whole);
        // One that is refused leaves them all.
        std::fs::write(d.join(SOURCE), "new").unwrap();
        std::fs::write(d.join("levels/3-c.toml"), "bad").unwrap();
        let said = cook_with(&d, &cooker).unwrap_err();
        assert!(said.starts_with("levels/3-c.toml was not cooked: piece"), "{said}");
        assert_eq!(all(), whole);
        // One that is gone is gone from the game.
        std::fs::remove_file(d.join("levels/3-c.toml")).unwrap();
        cook_with(&d, &cooker).unwrap();
        assert_eq!(all(), [Some("new".to_owned()), Some("two".to_owned()), None]);
        // What could be no level, or is a link, is said.
        std::fs::write(d.join("levels/Bad name.toml"), "x").unwrap();
        assert!(cook_with(&d, &cooker).unwrap_err().contains("Bad name.toml: a level's name"));
        std::fs::remove_file(d.join("levels/Bad name.toml")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", d.join("levels/4-d.toml")).unwrap();
        assert!(cook_with(&d, &cooker).unwrap_err().contains("4-d.toml: not a file"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_text_that_is_not_saved_cooks_beside_the_levels_and_leaves_them() {
        let d = dir("draft");
        let cooker = stand_in(&d);
        std::fs::write(d.join(SOURCE), "saved").unwrap();
        cook_with(&d, &cooker).unwrap();
        for text in ["one", "two"] {
            assert_eq!(draft_with(&d, &cooker, text).unwrap(), "cooked 1 models");
            assert_eq!(std::fs::read_to_string(d.join(DRAFT).join("scene.ludus")).unwrap(), text);
        }
        // Refused, the last one stays; and what was in the way of its text
        // is not written through.
        std::fs::write(d.join("theirs"), "x").unwrap();
        std::os::unix::fs::symlink(d.join("theirs"), d.join(DRAFT_TEXT)).unwrap();
        let said = draft_with(&d, &cooker, "bad").unwrap_err();
        assert!(said.starts_with("the level as it stands was not cooked: piece"), "{said}");
        assert_eq!(std::fs::read_to_string(d.join(DRAFT).join("scene.ludus")).unwrap(), "two");
        assert_eq!(std::fs::read_to_string(d.join("theirs")).unwrap(), "x");
        assert_eq!(std::fs::read_to_string(d.join("assets/level/scene.ludus")).unwrap(), "saved");
        let mut left: Vec<_> = std::fs::read_dir(d.join("assets")).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, [".level.draft", "level"]);
        assert_eq!(crate::icon::asset_files(&d).unwrap(), ["assets/level/assets/blob", "assets/level/scene.ludus"], "a bundle has none of it");
        assert!(draft(&d, std::io::repeat(b'#')).unwrap_err().contains("too large"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_folder_two_make_at_once_is_there_for_both() {
        let d = dir("both");
        for n in 0..300 {
            let made = d.join(format!("assets-{n}"));
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|s| {
                for one in [(); 4].map(|()| s.spawn(|| { start.wait(); crate::icon::real_dir(&made, true) })) {
                    assert_eq!(one.join().unwrap(), Ok(()));
                }
            });
        }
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
