//! The Level view (docs/spec/ludus.md §9.38, §9.39, §9.42): a game project's `level.toml`
//! as a list and as a picture. The workspace's own `cargo atrium level`
//! cooks it; a thread here takes the cooked level into a folder of
//! Artifex's own ([`ludus_edit::take`]) and has the system's scene worker
//! draw it in a slot of the window. Artifex reads the text of `level.toml`
//! and the cooked index, and never a model or a picture.
//!
//! The text is the truth of where things stand. A drag in the picture comes
//! back as a placing, the window changes those numbers in the open
//! `level.toml`, and the picture is arranged as the text then says; undoing
//! the change of the text arranges it back. What is given in the panel
//! ([`crate::properties`]) goes the same way.
//!
//! The thread holds a limend connection of its own, because the scene's
//! channel is spoken to with waits a window's loop can't have.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use limen::client::Parent;
use limen::proto::{EmbedId, ParentEvent, WindowToken};
use ludus::system;
use ludus::prelude::{Transform, Vec3};
use ludus_edit::{Ask, Bounds, Did, Editor, Eye, Folder, Tool, Which};
use ludus_level::{Level, Surfaces};
use pergola::slot::{SlotBinder, SlotKey};

use crate::properties::{Entry, Key, Row};

/// The file a project's first level is written in, and the folder of the
/// further ones, each in a file of its name.
pub const SOURCE: &str = "level.toml";
const FURTHER: &str = "levels";
/// Where the further ones are cooked, in the first's folder.
const MORE: &str = "more";
/// The most further ones, and the longest name of one, as `cargo atrium
/// level` takes them.
pub const MOST: usize = 31;
const LONGEST: usize = 32;
/// Where `cargo atrium level` puts it, in the project; and where it puts
/// the one it cooks of a text that is not saved.
const COOKED: [&str; 2] = ["assets", "level"];
const DRAFT: [&str; 2] = ["assets", ".level.draft"];
/// The most files and nodes that are offered to be placed.
const MAX_ART: usize = 4096;
/// The longest path of a file, and name of a node, as a level takes them.
const MAX_PATH: usize = 1024;
/// The slot the picture is shown in.
pub const SLOT: SlotKey = 0x6172_7466_6c65_766c;
/// Between two looks at what the person does over the picture.
const PACE: Duration = Duration::from_millis(12);
/// The picture is at most this large, in pixels.
const LARGEST: [f32; 2] = [1920.0, 1200.0];
/// Bytes of scene data the worker may be sent, as for a game.
const SCENE_LIMIT: usize = 64 << 20;

/// A piece or a light, as the list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thing {
    pub name: String,
    pub light: bool,
    /// The line of `level.toml` that names it, from nought.
    pub line: usize,
}

/// The picture.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Picture {
    #[default]
    None,
    Starting,
    Shown,
    Failed(String),
}

/// The Level view's project.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LevelView {
    pub project: String,
    /// The one of its levels on show: its name, or none for the first.
    pub at: String,
    /// The names of the further ones, in the order they are played.
    pub further: Vec<String>,
    pub things: Vec<Thing>,
    /// What is wrong with the level, in the cooker's words or the reader's.
    pub error: Option<String>,
    /// `level.toml` is open with changes that aren't saved.
    pub unsaved: bool,
    pub cooking: bool,
    /// The cook that runs is not of what is on show by now: another one
    /// follows it.
    pub again: bool,
    pub picture: Picture,
    /// What is chosen, by name; the last one leads.
    pub chosen: Vec<String>,
    /// What the handles in the picture do.
    pub tool: Tool,
    /// The project's game is running, and whether the picture shows it.
    pub game: Option<bool>,
    /// The list's first row.
    pub top: usize,
    /// What is said of the chosen thing, or of the level; and the first of
    /// it that is in view.
    pub panel: Vec<Entry>,
    pub panel_top: usize,
    /// The row being typed in, and what stands there so far.
    pub editing: Option<Key>,
    pub typed: String,
    /// A new level is being named, in the same field; and whether it is to
    /// begin as a copy of this one.
    pub naming: Option<bool>,
    /// The project's art, in place of the list, while something of it is
    /// being placed.
    pub art: Option<Art>,
}

/// What of the project's files a level can place.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Art {
    pub asking: bool,
    pub error: Option<String>,
    pub rows: Vec<Offer>,
    /// The first row in view.
    pub top: usize,
}

/// A glTF file, or a node in one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub file: String,
    pub node: Option<String>,
    /// How many it stands under, in the list.
    pub depth: usize,
    /// Why it can't be placed.
    pub problem: Option<String>,
}

/// The place an offer takes about its own origin, when that is known.
pub type Sizes = std::collections::HashMap<(String, Option<String>), Bounds>;

/// Rows a chosen thing is kept within, below the list's first.
const NEAR: usize = 5;

impl LevelView {
    /// The name of the thing chosen last, which leads the others.
    pub fn leads(&self) -> Option<&str> {
        self.chosen.last().map(String::as_str)
    }

    pub fn lead(&self) -> Option<&Thing> {
        let name = self.leads()?;
        self.things.iter().find(|t| t.name == name)
    }

    /// Choose these, and no others, and bring the last into the list's view.
    pub fn choose(&mut self, mut names: Vec<String>) {
        names.retain(|n| self.things.iter().any(|t| t.name == *n));
        if self.leads() != names.last().map(String::as_str) {
            self.panel_top = 0;
        }
        self.chosen = names;
        let at = self.leads().and_then(|n| self.things.iter().position(|t| t.name == n));
        if let Some(at) = at.filter(|at| *at < self.top || *at - self.top > NEAR) {
            self.top = at.saturating_sub(NEAR / 2);
        }
    }
}

impl LevelView {
    /// The panel's row for `key`.
    pub fn row(&self, key: &Key) -> Option<&Row> {
        self.panel.iter().filter_map(Entry::row).find(|row| row.key == *key)
    }
}

impl LevelView {
    /// The file it is written in, in the project.
    pub fn file(&self) -> String {
        file(&self.at)
    }

    /// The levels before and after it, by name.
    pub fn beside(&self) -> [Option<&str>; 2] {
        let all = || std::iter::once("").chain(self.further.iter().map(String::as_str));
        match all().position(|name| name == self.at) {
            Some(at) => [at.checked_sub(1).and_then(|at| all().nth(at)), all().nth(at + 1)],
            // Its file is gone.
            None => [Some(""), None],
        }
    }
}

/// The file the level `at` is written in, in its project.
pub fn file(at: &str) -> String {
    if at.is_empty() { SOURCE.into() } else { format!("{FURTHER}/{at}.toml") }
}

/// Can a further level be called this?
fn plain(name: &str) -> bool {
    (1..=LONGEST).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A name for a new level that is played after the `further` ones there are.
pub fn next_name(further: &[String]) -> String {
    // The number a name begins with, where it has one; the first level is 1.
    let number = |name: &String| name.split('-').next().and_then(|n| n.parse::<u32>().ok()).filter(|n| *n < 1000);
    let last = further.iter().filter_map(number).max().unwrap_or(1);
    format!("{}-new", last + 1)
}

/// Write a new level called `name`, of this `text`, into `project` in
/// `work`.
pub fn make(work: &Path, project: &str, name: &str, text: &str) -> Result<(), String> {
    if !plain(name) {
        return Err(format!("a level's name is 1 to {LONGEST} of a to z, 0 to 9 and -"));
    }
    let folder = folder(work, project)?.make(FURTHER)?;
    folder.write_new(&format!("{name}.toml"), text.as_bytes())
}

/// The further levels of the project in `dir`, in the order they are
/// played. What is wrong with one is for the cook to say.
pub fn further(dir: &Path) -> Vec<String> {
    let dir = dir.join(FURTHER);
    if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|entry| Some(entry.file_name().to_str()?.strip_suffix(".toml").filter(|name| plain(name))?.to_owned()))
        .collect();
    names.sort();
    names.truncate(MOST);
    names
}

/// Does the project in `dir` have a level?
pub fn has(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(SOURCE)).is_ok_and(|m| m.is_file())
}

pub fn cook_argv() -> Vec<String> {
    ["cargo", "atrium", "level", "--json"].iter().map(|a| a.to_string()).collect()
}

/// The same for a text that is not saved, which goes to its input.
pub fn draft_argv() -> Vec<String> {
    ["cargo", "atrium", "level", "--json", "--draft"].iter().map(|a| a.to_string()).collect()
}

pub fn art_argv() -> Vec<String> {
    ["cargo", "atrium", "level", "--json", "--art"].iter().map(|a| a.to_string()).collect()
}

/// `cargo atrium level --json --art`'s answer. It comes out of a workspace:
/// what a level could not name is left out, and so is what is too much.
pub fn read_art(buf: &[u8]) -> Result<(Vec<Offer>, Sizes), String> {
    let v = crate::assets::json(buf)?;
    let files = match (v.get("ok").and_then(|ok| ok.as_bool()), v.get("art").and_then(|art| art.as_array())) {
        (Some(true), Some(files)) => files,
        _ => return Err(crate::assets::error_of(&v).unwrap_or_else(|| "cargo atrium level gave no reason".into())),
    };
    let named = |v: &serde_json::Value, key: &str, longest: usize| {
        let name = v.get(key)?.as_str()?;
        ((1..=longest).contains(&name.len()) && !name.chars().any(char::is_control)).then(|| name.to_owned())
    };
    let corner = |v: &serde_json::Value, key: &str| -> Option<Vec3> {
        let all: Vec<f32> = v.get(key)?.as_array()?.iter().take(4).filter_map(|x| x.as_f64()).map(|x| x as f32).collect();
        <[f32; 3]>::try_from(all).ok().map(Vec3::from)
    };
    let size = |v: &serde_json::Value| Bounds::round([corner(v.get("size")?, "low")?, corner(v.get("size")?, "high")?]);
    let (mut rows, mut sizes) = (Vec::new(), Sizes::new());
    for one in files {
        let Some(file) = named(one, "file", MAX_PATH) else { continue };
        let mut offer = |node: Option<String>, depth: usize, of: &serde_json::Value, problem: Option<String>| {
            if rows.len() < MAX_ART {
                if let Some(size) = size(of) {
                    sizes.insert((file.clone(), node.clone()), size);
                }
                rows.push(Offer { file: file.clone(), node, depth, problem });
            }
        };
        let said = one.get("error").and_then(|e| e.as_str()).map(|e| e.chars().filter(|c| !c.is_control()).take(300).collect::<String>());
        offer(None, 0, one, said.or_else(|| size(one).is_none().then(|| "nothing in it can be seen".into())));
        for node in one.get("nodes").and_then(|nodes| nodes.as_array()).into_iter().flatten() {
            let Some(name) = named(node, "name", MAX_PATH) else { continue };
            let depth = node.get("depth").and_then(|d| d.as_u64()).map_or(0, |d| d.min(8) as usize);
            offer(Some(name), depth + 1, node, None);
        }
    }
    Ok((rows, sizes))
}

/// What a piece of `file`, or of `node` in it, is called at first.
pub fn called(file: &str, node: Option<&str>) -> String {
    let stem = file.rsplit('/').next().unwrap_or(file);
    let stem = stem.rsplit_once('.').map_or(stem, |(stem, _)| stem);
    let mut name: String = node.unwrap_or(stem).chars().filter(|c| !c.is_control()).collect();
    while name.len() > ludus_level::MAX_NAME {
        name.pop();
    }
    if name.trim().is_empty() { "piece".into() } else { name }
}

/// Where a new piece goes that is to be at `at`: there, or the first place
/// beside it where no piece is.
pub fn beside(level: &Level, at: [f32; 3], wide: f32) -> [f32; 3] {
    const CLOSE: f32 = 0.125;
    let step = if wide.is_finite() { (wide * 4.0).ceil().clamp(4.0, 400.0) / 4.0 } else { 1.0 };
    let taken = |at: [f32; 3]| level.pieces.iter().any(|p| level.placing(&p.name).is_some_and(|is| Vec3::from(is.at).distance(at.into()) < CLOSE));
    // Each piece takes one place at most.
    (0..=level.pieces.len()).map(|n| [at[0] + n as f32 * step, at[1], at[2]]).find(|at| !taken(*at)).unwrap_or(at)
}

/// A project's folder, `project` beneath the workspace's `work`.
fn folder(work: &Path, project: &str) -> Result<Folder, String> {
    Folder::open(work, project.split('/').filter(|name| !name.is_empty()))
}

/// The text of the level `at` of `project` in `work`, as it is saved.
pub fn saved(work: &Path, project: &str, at: &str) -> Result<String, String> {
    let limit = u64::try_from(ludus_level::MAX_BYTES).unwrap_or(u64::MAX);
    let folder = folder(work, project)?;
    let bytes = if at.is_empty() { folder.read(SOURCE, limit)? } else { folder.folder(FURTHER)?.read(&format!("{at}.toml"), limit)? };
    String::from_utf8(bytes).map_err(|_| format!("{} isn't UTF-8 text", file(at)))
}

/// The level the text of `at` says, and its things for the list.
pub fn read(at: &str, text: &str) -> Result<(Level, Vec<Thing>), String> {
    let level = Level::parse(text).map_err(|e| format!("{}: {e}", file(at)))?;
    let lines: std::collections::HashMap<String, usize> = ludus_level::lines(text).into_iter().collect();
    let line = |name: &str| lines.get(name).copied().unwrap_or(0);
    let thing = |name: &String, light| Thing { name: name.clone(), light, line: line(name) };
    let pieces = level.pieces.iter().map(|p| thing(&p.name, false));
    let things = pieces.chain(level.lights.iter().map(|l| thing(&l.name, true))).collect();
    Ok((level, things))
}

/// `cargo atrium level --json`'s answer: what the cooker said against it.
pub fn read_cook(buf: &[u8]) -> Result<(), String> {
    let v = crate::assets::json(buf)?;
    match v.get("ok").and_then(|ok| ok.as_bool()) {
        Some(true) => Ok(()),
        _ => Err(crate::assets::error_of(&v).unwrap_or_else(|| "cargo atrium level gave no reason".into())),
    }
}

/// A level of a project: its workspace's `work`, the project's folder
/// there, and the level's name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub work: PathBuf,
    pub folder: String,
    pub level: String,
}

/// What the window's side asks of the thread.
#[derive(Debug, PartialEq)]
pub enum Tell {
    /// Show the level cooked in this project, in place of any other. What
    /// is answered of it bears its `id`. `draft`: it is the one cooked of
    /// a text that is not saved.
    Show { id: u64, of: Project, draft: bool, level: Box<Level> },
    /// The slot's place in the window, in its surface pixels.
    Place(Option<[f32; 4]>),
    /// Choose these; the last one leads.
    Choose(Vec<String>),
    /// Look at the whole of what is chosen, or of the level.
    Frame,
    /// Back to the level's own view.
    Home,
    /// Take this tool.
    Take(Tool),
    /// Put everything where this level has it. It is of the text as it is
    /// now, which may be ahead of the one that was cooked.
    Arrange(Box<Level>),
    /// Show a running game's things where it has them, from the first on;
    /// `None` puts everything back where the level has it.
    Follow(Option<Vec<(Which, Transform)>>),
    /// Ask for something that depends on what is on show.
    Ask(Ask),
    /// Say where a new piece goes, of this file and node in it, which is
    /// this large about its own origin.
    Stand { file: String, node: Option<String>, size: Bounds },
    /// End the picture; the eye is kept for the next [`Tell::Show`].
    Close,
}

/// What the thread answers, and of which [`Tell::Show`]: a scene can take
/// long to open, and by then the window may have asked for another.
#[derive(Debug, PartialEq)]
pub struct Answer {
    pub id: u64,
    pub told: Told,
}

#[derive(Debug, PartialEq)]
pub enum Told {
    /// With what its cook tells of its pieces' materials.
    Shown(Surfaces),
    Failed(String),
    /// What the person did in the picture.
    Did(Did),
    /// The answer to [`Tell::Stand`].
    Stands { file: String, node: Option<String>, at: [f32; 3] },
}

/// The window's side of the thread.
pub struct Link {
    pub tell: Sender<Tell>,
    pub told: Receiver<Answer>,
}

impl Link {
    /// Start the thread for the window named by `window`; it keeps what it
    /// takes out of workspaces in `own`.
    pub fn start(window: WindowToken, own: PathBuf) -> std::io::Result<Self> {
        let (tell, tells) = channel();
        let (answer, told) = channel();
        std::thread::Builder::new().name("level".into()).spawn(move || run(window, &own, &tells, &answer))?;
        Ok(Link { tell, told })
    }
}

/// The window's slots: the picture's place goes to the thread, every other
/// slot is a plugin's.
pub struct Slots {
    pub plugins: Option<Box<dyn SlotBinder>>,
    pub level: Option<Sender<Tell>>,
}

impl SlotBinder for Slots {
    fn place(&mut self, window_id: u32, key: SlotKey, rect: Option<[f32; 4]>) {
        if key == SLOT {
            if let Some(level) = &self.level {
                let _ = level.send(Tell::Place(rect));
            }
        } else if let Some(p) = &mut self.plugins {
            p.place(window_id, key, rect);
        }
    }
}

/// The picture's size for a place this large: its pixels, or the same shape
/// within [`LARGEST`].
fn extent([_, _, w, h]: [f32; 4]) -> (u32, u32) {
    let k = (LARGEST[0] / w).min(LARGEST[1] / h).min(1.0);
    // A cast of a float saturates, and no side is less than one.
    ((w * k).round().max(1.0) as u32, (h * k).round().max(1.0) as u32)
}

/// A picture on show, and the connection it lasts as long as.
struct On {
    parent: Parent,
    embed: EmbedId,
    editor: Editor,
    surfaces: Surfaces,
}

impl On {
    fn open(window: WindowToken, own: &Path, of: &Project, draft: bool, level: &Level, rect: [f32; 4]) -> Result<Self, String> {
        let taken = {
            let mut cooked = folder(&of.work, &of.folder)?;
            for name in if draft { DRAFT } else { COOKED } {
                cooked = cooked.folder(name)?;
            }
            if !draft && !of.level.is_empty() {
                cooked = cooked.folder(MORE)?.folder(&of.level)?;
            }
            ludus_edit::take(&cooked, own)?
        };
        let mut parent = Parent::connect().map_err(|e| format!("limend: {e:?}"))?;
        let size = extent(rect);
        let ask = system::Ask { window, assets: Some(&taken.assets), extent: size, scene_limit: SCENE_LIMIT, under: false, z: 0 };
        let granted = system::scene(&mut parent, &ask).map_err(|e| format!("the scene didn't start: {e}"))?;
        let editor = Editor::open(granted.scene, &taken, level, size)?;
        Ok(On { parent, embed: granted.embed, editor, surfaces: taken.surfaces })
    }

    fn place(&mut self, rect: Option<[f32; 4]>) -> Result<(), String> {
        if let Some([_, _, w, h]) = rect {
            self.editor.shaped(w, h);
        }
        self.parent.place(self.embed, rect).map_err(|e| format!("limend: {e:?}"))
    }

    /// Hear the person and limend, and show what changed.
    fn step(&mut self) -> Result<Vec<Did>, String> {
        while let Some(event) = self.parent.poll(Duration::ZERO).map_err(|e| format!("limend: {e:?}"))? {
            match event {
                ParentEvent::ChildLost { embed } | ParentEvent::Detached { embed, .. } if embed == self.embed => {
                    return Err("the scene's worker stopped".into());
                }
                _ => {}
            }
        }
        let did = self.editor.hear()?;
        self.editor.show()?;
        Ok(did)
    }
}

/// The thread: until the window's side is gone.
fn run(window: WindowToken, own: &Path, tells: &Receiver<Tell>, answer: &Sender<Answer>) {
    let mut on: Option<On> = None;
    let mut wanted: Option<(u64, Project, bool, Box<Level>)> = None;
    // The last one asked for that was tried.
    let mut id = 0;
    let mut rect = None;
    let mut chosen: Vec<String> = Vec::new();
    let mut tool = Tool::default();
    let mut arranged: Option<Box<Level>> = None;
    // Whose level was seen last, and from where.
    let mut seen: Option<(Project, Option<Eye>)> = None;
    loop {
        let mut next = if on.is_some() {
            match tells.recv_timeout(PACE) {
                Ok(tell) => Some(tell),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match tells.recv() {
                Ok(tell) => Some(tell),
                Err(_) => return,
            }
        };
        let mut said = Ok(());
        let mut asked = Vec::new();
        while let Some(tell) = next {
            match tell {
                Tell::Show { id, of, draft, level } => {
                    wanted = Some((id, of, draft, level));
                    arranged = None;
                }
                Tell::Place(to) => {
                    rect = to;
                    if let Some(on) = &mut on {
                        said = said.and(on.place(to));
                    }
                }
                Tell::Choose(names) => {
                    if let Some(on) = &mut on {
                        said = said.and(on.editor.choose(names.iter().map(String::as_str)));
                    }
                    chosen = names;
                }
                Tell::Frame => {
                    if let Some(on) = &mut on {
                        on.editor.frame();
                    }
                }
                Tell::Home => {
                    if let Some(on) = &mut on {
                        on.editor.home();
                    }
                }
                Tell::Take(took) => {
                    if let Some(on) = &mut on {
                        said = said.and(on.editor.take_tool(took));
                    }
                    tool = took;
                }
                Tell::Arrange(level) => {
                    // One that is still to open is arranged once it has.
                    match &mut on {
                        Some(on) if wanted.is_none() => said = said.and(on.editor.arrange(&level)),
                        _ => arranged = Some(level),
                    }
                }
                Tell::Follow(told) => {
                    // Asked of the game again once a picture is on show.
                    if let Some(on) = &mut on {
                        said = said.and(on.editor.follow(told));
                    }
                }
                Tell::Ask(ask) => {
                    if let Some(on) = &mut on {
                        said = said.and_then(|()| on.editor.ask(ask)).map(|did| asked.extend(did));
                    }
                }
                Tell::Stand { file, node, size } => {
                    // Each is answered, with no picture too.
                    let did = match &mut on {
                        Some(on) => on.editor.stand_new(size),
                        None => Ok(Did::Not("the picture isn't there to say where it goes".into())),
                    };
                    match did {
                        Ok(Did::Piece(at)) => {
                            let _ = answer.send(Answer { id, told: Told::Stands { file, node, at } });
                        }
                        Ok(did) => asked.push(did),
                        Err(e) => said = said.and(Err(e)),
                    }
                }
                Tell::Close => {
                    wanted = None;
                    leave(&mut on, &mut seen);
                }
            }
            next = tells.try_recv().ok();
        }
        // A level waits until its place is known, for the picture's size.
        if let (Some(at), Some((new_id, of, draft, level))) = (rect, wanted.take_if(|_| rect.is_some())) {
            leave(&mut on, &mut seen);
            id = new_id;
            said = On::open(window, own, &of, draft, &level, at).and_then(|mut new| {
                let eye = seen.take().filter(|(last, _)| *last == of).and_then(|(_, eye)| eye);
                new.editor.see_from(eye);
                new.editor.take_tool(tool)?;
                new.editor.choose(chosen.iter().map(String::as_str))?;
                if let Some(level) = arranged.take() {
                    new.editor.arrange(&level)?;
                }
                new.place(Some(at))?;
                new.editor.settle()?;
                seen = Some((of, eye));
                let _ = answer.send(Answer { id, told: Told::Shown(std::mem::take(&mut new.surfaces)) });
                on = Some(new);
                Ok(())
            });
        }
        let did = match (said, &mut on) {
            (Err(e), _) => Err(e),
            (Ok(()), Some(on)) => on.step(),
            (Ok(()), None) => Ok(Vec::new()),
        };
        match did {
            Ok(did) => {
                for did in asked.into_iter().chain(did) {
                    match &did {
                        Did::Chose(names) => chosen.clone_from(names),
                        Did::Took(took) => tool = *took,
                        _ => (),
                    }
                    let _ = answer.send(Answer { id, told: Told::Did(did) });
                }
            }
            Err(e) => {
                leave(&mut on, &mut seen);
                let _ = answer.send(Answer { id, told: Told::Failed(e) });
            }
        }
    }
}

/// End the picture, keeping where it was seen from.
fn leave(on: &mut Option<On>, seen: &mut Option<(Project, Option<Eye>)>) {
    if let Some(on) = on.take() {
        if let Some((_, eye)) = seen {
            *eye = on.editor.seen_from();
        }
        // The worker ends with its channel, whether or not it answers.
        let _ = on.editor.quit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_level_is_listed_as_its_file_says_it() {
        let d = std::env::temp_dir().join(format!("artifex-level-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        assert!(!has(&d));
        std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/templates/game/level.toml"), d.join(SOURCE)).unwrap();
        assert!(has(&d));
        let (level, things) = saved(&d, "", "").and_then(|text| read("", &text)).unwrap();
        assert_eq!(things.len(), level.pieces.len() + level.lights.len());
        let text = std::fs::read_to_string(d.join(SOURCE)).unwrap();
        for t in &things {
            assert!(text.lines().nth(t.line).unwrap().contains(&format!("\"{}\"", t.name)), "{t:?}");
        }
        let ball = things.iter().find(|t| t.name == "ball").unwrap();
        assert!(!ball.light);
        std::fs::write(d.join(SOURCE), "format = 1\n[[light]]\nname = \"lamp\"\nat = [1, 2.5, -0.0001]\npower = [60, 60, 60]\nrange = 8\n[[piece]]\nname = \"all\"\nfile = \"a.glb\"\nturn = [0, 45, 0]\nscale = 2\n").unwrap();
        let (_, things) = saved(&d, "", "").and_then(|text| read("", &text)).unwrap();
        assert_eq!(things, [
            Thing { name: "all".into(), light: false, line: 7 },
            Thing { name: "lamp".into(), light: true, line: 2 },
        ]);
        std::fs::write(d.join(SOURCE), "format = 1\npieces = 3\n").unwrap();
        assert!(saved(&d, "", "").and_then(|text| read("", &text)).unwrap_err().starts_with("level.toml: "));
        std::fs::remove_file(d.join(SOURCE)).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", d.join(SOURCE)).unwrap();
        assert!(!has(&d) && saved(&d, "", "").and_then(|text| read("", &text)).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn further_levels_are_found_by_their_names_and_gone_through_in_order() {
        let d = std::env::temp_dir().join(format!("artifex-levels-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("levels/4-folder.toml")).unwrap();
        let bad = "format = 1\npieces = 3\n";
        for name in ["3-c.toml", "2-b.toml", "Not Plain.toml", "notes.md", ".toml"] {
            std::fs::write(d.join("levels").join(name), bad).unwrap();
        }
        std::os::unix::fs::symlink("2-b.toml", d.join("levels/5-link.toml")).unwrap();
        let mut v = LevelView { further: further(&d), ..Default::default() };
        assert_eq!((v.further.as_slice(), v.beside()), (&["2-b".to_owned(), "3-c".to_owned()][..], [None, Some("2-b")]));
        v.at = "2-b".into();
        assert_eq!((v.file().as_str(), v.beside()), ("levels/2-b.toml", [Some(""), Some("3-c")]));
        v.at = "3-c".into();
        assert_eq!(v.beside(), [Some("2-b"), None]);
        v.at = "gone".into();
        assert_eq!(v.beside(), [Some(""), None]);
        assert_eq!(saved(&d, "", "2-b").unwrap(), bad);
        assert!(read("2-b", bad).unwrap_err().starts_with("levels/2-b.toml: "));
        assert!(saved(&d, "", "5-link").is_err() && saved(&d, "", "gone").is_err());
        std::fs::remove_dir_all(d.join("levels")).unwrap();
        std::os::unix::fs::symlink("/etc", d.join("levels")).unwrap();
        assert!(further(&d).is_empty());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_new_level_is_a_new_file_and_nothing_is_written_over_or_through() {
        let d = std::env::temp_dir().join(format!("artifex-level-make-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("game")).unwrap();
        make(&d, "game", "2-b", "one").unwrap();
        assert!(make(&d, "game", "2-b", "two").is_err());
        let mode = |path: &str| std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(d.join(path)).unwrap().permissions()) & 0o777;
        assert_eq!((mode("game/levels"), mode("game/levels/2-b.toml")), (0o775, 0o664), "the workspace's own to change");
        assert_eq!(std::fs::read_to_string(d.join("game/levels/2-b.toml")).unwrap(), "one");
        let long = "x".repeat(LONGEST + 1);
        for name in ["", ".", "..", "a/b", "A", "a b", "a.toml", long.as_str()] {
            assert!(make(&d, "game", name, "x").is_err(), "{name}");
        }
        std::os::unix::fs::symlink(d.join("theirs"), d.join("game/levels/3-c.toml")).unwrap();
        assert!(make(&d, "game", "3-c", "x").is_err() && !d.join("theirs").exists());
        std::fs::create_dir_all(d.join("other")).unwrap();
        std::os::unix::fs::symlink(d.join("game/levels"), d.join("other/levels")).unwrap();
        assert!(make(&d, "other", "4-d", "x").is_err() && !d.join("game/levels/4-d.toml").exists());
        std::fs::remove_dir_all(&d).unwrap();
        let names = |all: &[&str]| next_name(&all.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        assert_eq!((names(&[]), names(&["2-marsh", "9-top", "end"]), names(&["99999999999-x"])), ("2-new".into(), "10-new".into(), "2-new".into()));
    }

    #[test]
    fn the_art_a_workspace_tells_of_is_bounded_and_a_piece_of_it_gets_a_plain_name_and_its_own_place() {
        let said = r#"{"ok":true,"art":[
            {"file":"art/a.glb","size":{"low":[0,0,0],"high":[1,2,3]},"nodes":[
                {"name":"box","depth":0,"size":{"low":[0,0,0],"high":[1,1,1]}},
                {"name":"lid","depth":99999,"size":{"low":[0,0],"high":[1,1,1]}},
                {"name":"b\u001b[1m","depth":0},{"name":7},{"name":""}]},
            {"file":"b.gltf","size":null,"nodes":[],"error":"no\nJSON"},
            {"file":"c.gltf","size":null,"nodes":[]},{"nodes":[]},7]}"#;
        let (rows, sizes) = read_art(said.replace('\n', " ").as_bytes()).unwrap();
        let row = |file: &str, node: Option<&str>, depth, problem: Option<&str>| Offer { file: file.into(), node: node.map(Into::into), depth, problem: problem.map(Into::into) };
        assert_eq!(rows, [
            row("art/a.glb", None, 0, None),
            row("art/a.glb", Some("box"), 1, None),
            row("art/a.glb", Some("lid"), 9, None),
            row("b.gltf", None, 0, Some("noJSON")),
            row("c.gltf", None, 0, Some("nothing in it can be seen")),
        ]);
        assert_eq!(sizes.len(), 2);
        assert_eq!(sizes[&("art/a.glb".to_owned(), None)].high, Vec3::new(1.0, 2.0, 3.0));
        let many: Vec<String> = (0..MAX_ART + 9).map(|n| format!("{{\"file\":\"{n}.glb\"}}")).collect();
        assert_eq!(read_art(format!("{{\"ok\":true,\"art\":[{}]}}", many.join(",")).as_bytes()).unwrap().0.len(), MAX_ART);
        assert_eq!(read_art(b"{\"ok\":false,\"error\":\"why\"}").unwrap_err(), "why");
        assert!(read_art(b"{\"ok\":true}").is_err() && read_art(b"error: no such command\n").is_err());

        assert_eq!((called("art/a.b.glb", None), called("a.glb", Some("lid"))), ("a.b".into(), "lid".into()));
        assert_eq!(called("a.glb", Some("\u{1}\u{2}")), "piece");
        let long = called("a.glb", Some(&"\u{e9}".repeat(50)));
        assert_eq!(long, "\u{e9}".repeat(ludus_level::MAX_NAME / 2));

        let level = Level::parse("format = 1\n[[piece]]\nname = \"a\"\nfile = \"a.glb\"\nat = [0, 0, 0]\n[[piece]]\nname = \"b\"\nfile = \"a.glb\"\nat = [1.75, 0, 0]\n").unwrap();
        assert_eq!(beside(&level, [0.0, 0.0, 1.0], 9.0), [0.0, 0.0, 1.0]);
        assert_eq!(beside(&level, [0.05, 0.0, 0.0], 1.7), [3.55, 0.0, 0.0]);
        assert_eq!(beside(&level, [0.0; 3], f32::NAN), [1.0, 0.0, 0.0]);
    }

    #[test]
    fn the_cooks_answer_is_its_last_line() {
        assert_eq!(read_cook(b"cooked it before\n{\"ok\":true,\"said\":\"cooked 5 models\"}\n"), Ok(()));
        assert_eq!(read_cook(b"{\"ok\":false,\"error\":\"piece x\"}\n"), Err("piece x".into()));
        assert!(read_cook(b"{}").is_err());
        assert!(read_cook(b"error: no such command: `atrium`\n").unwrap_err().contains("no such command"));
    }

    #[test]
    fn a_large_place_gets_a_picture_of_its_shape_and_none_is_empty() {
        assert_eq!(extent([5.0, 5.0, 800.0, 600.0]), (800, 600));
        assert_eq!(extent([0.0, 0.0, 3840.0, 1200.0]), (1920, 600));
        assert_eq!(extent([0.0, 0.0, 1000.0, 2400.0]), (500, 1200));
        assert_eq!(extent([0.0, 0.0, 9000.0, 0.5]), (1920, 1));
    }

    #[test]
    fn each_slot_goes_to_its_own() {
        struct Plugins(Sender<SlotKey>);
        impl SlotBinder for Plugins {
            fn place(&mut self, _: u32, key: SlotKey, _: Option<[f32; 4]>) {
                self.0.send(key).unwrap();
            }
        }
        let ((plugins, placed), (level, tells)) = (channel(), channel());
        let mut slots = Slots { plugins: Some(Box::new(Plugins(plugins))), level: Some(level) };
        slots.place(1, crate::plugins::PANEL_SLOT, None);
        slots.place(1, SLOT, Some([1.0, 2.0, 3.0, 4.0]));
        slots.place(1, SLOT, None);
        assert_eq!(placed.try_iter().collect::<Vec<_>>(), [crate::plugins::PANEL_SLOT]);
        assert_eq!(tells.try_iter().collect::<Vec<_>>(), [Tell::Place(Some([1.0, 2.0, 3.0, 4.0])), Tell::Place(None)]);
    }

    #[test]
    fn a_level_that_cannot_be_shown_says_so_once_its_place_is_known_and_the_thread_ends_with_the_window() {
        let d = std::env::temp_dir().join(format!("artifex-level-run-{}", std::process::id()));
        let ((tell, tells), (answer, told)) = (channel(), channel());
        let own = d.join("own");
        std::fs::create_dir_all(d.join("game/assets/level")).unwrap();
        let thread = std::thread::spawn(move || run([0; 16], &own, &tells, &answer));
        let level = Level::parse("format = 1").unwrap();
        tell.send(Tell::Show { id: 7, of: Project { work: d.clone(), folder: "game".into(), level: String::new() }, draft: false, level: Box::new(level) }).unwrap();
        assert!(told.recv_timeout(Duration::from_millis(100)).is_err(), "no place yet");
        tell.send(Tell::Place(Some([0.0, 0.0, 300.0, 200.0]))).unwrap();
        let said = told.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(&said, Answer { id: 7, told: Told::Failed(e) } if e.contains("scene.ludus")), "{said:?}");
        // Once: a level that failed isn't tried again by itself.
        tell.send(Tell::Place(None)).unwrap();
        tell.send(Tell::Place(Some([0.0, 0.0, 300.0, 200.0]))).unwrap();
        assert!(told.recv_timeout(Duration::from_millis(100)).is_err());
        drop(tell);
        thread.join().unwrap();
        std::fs::remove_dir_all(&d).unwrap();
    }
}
