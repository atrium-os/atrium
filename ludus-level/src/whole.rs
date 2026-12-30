//! A whole table of a level put in its text or taken out of it: a piece, a
//! light, the sun, the first view; and a new value.

use std::collections::HashSet;
use std::ops::Range;

use toml_edit::{ImDocument, Item, Table, TableLike};

use crate::set::{difference, literal, one, prune, read, set, written, Of};
use crate::{array, edited, place, refuse, Edit, Error, Level, Placing, Value};

/// What a level can be given.
#[derive(Clone, Debug, PartialEq)]
pub enum New<'a> {
    /// A node of a glTF file of the project, or all of the file.
    Piece { name: &'a str, file: &'a str, node: Option<&'a str>, at: [f32; 3] },
    /// A lamp that shines every way, of a room's strength.
    Light { name: &'a str, at: [f32; 3] },
    /// The cone of the light of that name: it shines down.
    Spot(&'a str),
    Sun,
    View { at: [f32; 3], look_at: [f32; 3], field_of_view: f32 },
    /// Of the game's. One that is there already is no new one.
    Value(&'a str, Value),
}

/// A name no piece or light of `level` has: `like` itself, or `like` with
/// the next number after it.
pub fn free_name(level: &Level, like: &str) -> String {
    let names: HashSet<&str> = level.pieces.iter().map(|p| p.name.as_str()).chain(level.lights.iter().map(|l| l.name.as_str())).collect();
    if !names.contains(like) {
        return like.to_owned();
    }
    let stem = like.rsplit_once('-').filter(|(stem, n)| !stem.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    let mut stem = stem.map_or(like, |(stem, _)| stem);
    // The number has room in a name of the greatest length.
    while stem.len() > crate::MAX_NAME - 8 {
        let mut chars = stem.chars();
        chars.next_back();
        stem = chars.as_str();
    }
    // One more than there are names is enough to find one that is free.
    let most = names.len() + 2;
    (2..=most).map(|n| format!("{stem}-{n}")).find(|name| !names.contains(name.as_str())).unwrap_or_else(|| format!("{stem}-{}", most + 1))
}

/// What gives a level's text a second `name`, called `new`, which stands at
/// `to` and is the first in all else. It comes right after it. A comment
/// above the first speaks of the first, and is not said twice.
pub fn copy(text: &str, name: &str, new: &str, to: &Placing) -> Result<Vec<Edit>, Error> {
    let level = Level::parse(text)?;
    if level.placing(new).is_some() {
        return refuse(format!("another piece or light is named \"{new}\""));
    }
    let doc = ImDocument::parse(text).map_err(|e| Error(e.to_string()))?;
    let Some((kind, i, place_of)) = found(doc.as_table(), name) else { return refuse(format!("the level has no \"{name}\"")) };
    let odd = || Error(format!("\"{name}\" cannot be copied in this text"));
    let whole = place_of.whole().ok_or_else(odd)?;
    let said = place_of.name().ok_or_else(odd)?;
    let (before, after) = (text.get(whole.start..said.start), text.get(said.end..whole.end));
    let one = format!("{}{}{}", before.ok_or_else(odd)?, literal(&Value::Text(new.into()))?, after.ok_or_else(odd)?);
    let mut out = text.to_owned();
    match place_of {
        Found::Inline(..) => out.insert_str(whole.end, &format!(", {one}")),
        Found::Headed(_) => after_block(&mut out, text, &whole, &one),
    }
    let mut wanted = read(text)?;
    let all = wanted.get_mut(kind).and_then(toml::Value::as_array_mut).ok_or_else(odd)?;
    let mut second = all.get(i).ok_or_else(odd)?.clone();
    second.as_table_mut().ok_or_else(odd)?.insert("name".into(), toml::Value::String(new.into()));
    all.insert(i + 1, second);
    let out = held(&out, wanted, odd)?;
    let out = edited(&out, &place(&out, new, to)?)?;
    Ok(difference(text, &out))
}

/// What takes a whole table out of a level's text, with the comment right
/// above it, which speaks of it.
pub fn remove(text: &str, of: Of<'_>) -> Result<Vec<Edit>, Error> {
    Level::parse(text)?;
    let doc = ImDocument::parse(text).map_err(|e| Error(e.to_string()))?;
    let mut wanted = read(text)?;
    let mut out = text.to_owned();
    let odd = || Error(format!("{of:?} cannot be taken out of this text"));
    match of {
        Of::Named(name) => {
            let Some((kind, i, place_of)) = found(doc.as_table(), name) else { return refuse(format!("the level has no \"{name}\"")) };
            let whole = place_of.whole().ok_or_else(odd)?;
            let cut = match place_of {
                Found::Inline(..) => between(text, whole),
                Found::Headed(_) => lines_of(text, &whole),
            };
            if text.get(cut.clone()).is_none() {
                return Err(odd());
            }
            out.replace_range(cut, "");
            let all = wanted.get_mut(kind).and_then(toml::Value::as_array_mut).ok_or_else(odd)?;
            if i >= all.len() {
                return Err(odd());
            }
            all.remove(i);
        }
        Of::Sun | Of::View => {
            let key = if of == Of::Sun { "sun" } else { "view" };
            if wanted.remove(key).is_none() {
                return Ok(Vec::new());
            }
            out = one(text, Of::Level, &[key], None)?;
        }
        Of::Level | Of::Values => return Err(odd()),
    }
    held(&out, wanted, odd).map(|out| difference(text, &out))
}

/// What gives a level's text something new.
pub fn add(text: &str, new: &New<'_>) -> Result<Vec<Edit>, Error> {
    let level = Level::parse(text)?;
    let doc = ImDocument::parse(text).map_err(|e| Error(e.to_string()))?;
    let root = doc.as_table();
    let mut wanted = read(text)?;
    let odd = || Error("this text has no place for it".into());
    let end = eol(text);
    let row = |of: &[f32; 3]| literal(&Value::Numbers(of.iter().map(|x| short(*x)).collect()));
    let mut out = text.to_owned();
    match new {
        New::Piece { name, at, .. } | New::Light { name, at } => {
            if level.placing(name).is_some() {
                return refuse(format!("another piece or light is named \"{name}\""));
            }
            let text_of = |said: &str| literal(&Value::Text(said.into()));
            let mut keys = vec![("name", text_of(name)?)];
            let kind = if let New::Piece { file, node, .. } = new {
                keys.push(("file", text_of(file)?));
                if let Some(node) = node {
                    keys.push(("node", text_of(node)?));
                }
                keys.push(("at", row(at)?));
                "piece"
            } else {
                keys.extend([("at", row(at)?), ("power", "[300, 300, 300]".to_owned()), ("range", "10".to_owned())]);
                "light"
            };
            let keys: Vec<String> = keys.into_iter().map(|(key, value)| format!("{key} = {value}")).collect();
            let made = read(&keys.join("\n"))?;
            let last = |kind: &str| match root.get(kind)? {
                Item::ArrayOfTables(all) => all.iter().last().map(Found::Headed),
                Item::Value(toml_edit::Value::Array(all)) => {
                    let one = all.iter().filter_map(toml_edit::Value::as_inline_table).last()?;
                    Some(Found::Inline(one))
                }
                _ => None,
            };
            let block = || format!("[[{kind}]]{end}{}", keys.join(end));
            // After the last of its kind, or a first light after the pieces.
            match (last(kind), last("piece").filter(|_| kind == "light")) {
                (Some(Found::Inline(one)), _) => {
                    let at = one.span().ok_or_else(odd)?.end;
                    out.insert_str(at, &format!(", {{ {} }}", keys.join(", ")));
                }
                // `light = []`, which no header may follow.
                (None, _) if root.contains_key(kind) => return Err(odd()),
                (Some(near), _) | (None, Some(near @ Found::Headed(_))) => {
                    let whole = near.whole().ok_or_else(odd)?;
                    after_block(&mut out, text, &whole, &block());
                }
                _ => at_end(&mut out, &block()),
            }
            let all = wanted.entry(kind).or_insert_with(|| toml::Value::Array(Vec::new()));
            all.as_array_mut().ok_or_else(odd)?.push(toml::Value::Table(made));
        }
        New::Spot(name) => {
            let said = "{ towards = [0, -1, 0], cone = [20, 30] }";
            let Some(light) = level.lights.iter().find(|light| light.name == *name) else {
                return refuse(format!("the level has no light \"{name}\""));
            };
            if light.spot.is_some() {
                return Ok(Vec::new());
            }
            out = one(text, Of::Named(name), &["spot"], Some(said))?;
            let made = read(&format!("x = {said}"))?.remove("x").ok_or_else(odd)?;
            let all = wanted.get_mut("light").and_then(toml::Value::as_array_mut).ok_or_else(odd)?;
            let this = all.iter_mut().filter_map(toml::Value::as_table_mut).find(|one| one.get("name").and_then(toml::Value::as_str) == Some(name));
            this.ok_or_else(odd)?.insert("spot".into(), made);
        }
        New::Sun | New::View { .. } => {
            let (key, body) = match new {
                New::View { at, look_at, field_of_view } => {
                    let wide = literal(&Value::Number(short(*field_of_view)))?;
                    ("view", vec![format!("at = {}", row(at)?), format!("look_at = {}", row(look_at)?), format!("field_of_view = {wide}")])
                }
                _ => ("sun", vec!["from = [0.5, 1, 0.4]".to_owned(), "irradiance = [3, 3, 2.8]".to_owned()]),
            };
            if root.contains_key(key) {
                return refuse(format!("the level has a {key}"));
            }
            let block = format!("[{key}]{end}{}", body.join(end));
            // With the level's own, before the first of its things.
            let first = ["piece", "light"].iter().filter_map(|kind| root.get(kind)?.as_array_of_tables()?.get(0)?.span()).map(|span| span.start).min();
            match first.map(|start| lead(text, start)) {
                Some(at) => out.insert_str(at, &format!("{block}{end}{end}")),
                None => at_end(&mut out, &block),
            }
            wanted.insert(key.into(), toml::Value::Table(read(&body.join("\n"))?));
        }
        New::Value(name, value) => {
            if level.values.contains_key(*name) {
                return refuse(format!("the level has a value \"{name}\""));
            }
            let said = format!("{} = {}", written(name), literal(value)?);
            match root.get("values") {
                None => at_end(&mut out, &format!("[values]{end}{said}")),
                // Of a table without a line there is only its header.
                Some(Item::Table(table)) if table.is_empty() && !table.is_implicit() => {
                    let at = line_end(text, table.span().ok_or_else(odd)?.end);
                    let start = if text.get(..at).is_some_and(|before| before.ends_with('\n')) { "" } else { end };
                    out.insert_str(at, &format!("{start}{said}{end}"));
                }
                Some(_) => return set(text, Of::Values, &[(&[name], Some(value.clone()))]),
            }
            let all = wanted.entry("values").or_insert_with(|| toml::Value::Table(toml::Table::new()));
            all.as_table_mut().ok_or_else(odd)?.extend(read(&said)?);
        }
    }
    held(&out, wanted, odd).map(|out| difference(text, &out))
}

/// The edits of `text` that do `step` for each of `all` in turn, every one
/// on what the last left, as one change of it: all of them, or none and why.
pub fn each<T>(text: &str, all: impl IntoIterator<Item = T>, mut step: impl FnMut(&str, T) -> Result<Vec<Edit>, Error>) -> Result<Vec<Edit>, Error> {
    let mut out = text.to_owned();
    for one in all {
        out = edited(&out, &step(&out, one)?)?;
    }
    Ok(difference(text, &out))
}

/// The value a game's menu calls a level by, which each says for itself.
const TITLE: &str = "title";

/// The text of a new level of the game `like` is of: its sky, its sun and
/// its values, which the game's rules read, and nothing standing in it.
pub fn fresh(like: &Level) -> Result<String, Error> {
    let mut out = format!("format = {}\nsky = {}\n", like.format, array(like.sky));
    if let Some(sun) = &like.sun {
        out += &format!("\n[sun]\nfrom = {}\nirradiance = {}\n", array(sun.from), array(sun.irradiance));
    }
    let values = like.values.iter().filter(|(name, _)| *name != TITLE);
    for (i, (name, value)) in values.enumerate() {
        out += &format!("{}{} = {}\n", if i == 0 { "\n[values]\n" } else { "" }, written(name), literal(value)?);
    }
    Level::parse(&out)?;
    Ok(out)
}

/// `out`, if it is a level and says what is `wanted`.
fn held(out: &str, mut wanted: toml::Table, odd: impl Fn() -> Error) -> Result<String, Error> {
    Level::parse(out)?;
    let mut after = read(out)?;
    let empty = |table: &mut toml::Table| {
        prune(table);
        table.retain(|_, value| value.as_array().is_none_or(|all| !all.is_empty()));
    };
    empty(&mut after);
    empty(&mut wanted);
    if after == wanted { Ok(out.to_owned()) } else { Err(odd()) }
}

/// No more places than a person would write: a tenth of a millimetre.
fn short(x: f32) -> f64 {
    (f64::from(x) * 1e4).round() / 1e4
}

/// How a piece or a light stands in the text.
enum Found<'a> {
    Headed(&'a Table),
    Inline(&'a toml_edit::InlineTable),
}

impl Found<'_> {
    /// From its first byte to its last, with the tables beneath it.
    fn whole(&self) -> Option<Range<usize>> {
        match self {
            Found::Headed(table) => block(table),
            Found::Inline(table) => table.span(),
        }
    }
    fn name(&self) -> Option<Range<usize>> {
        let table: &dyn TableLike = match self {
            Found::Headed(table) => *table,
            Found::Inline(table) => *table,
        };
        table.get("name")?.as_value()?.span()
    }
}

/// The piece or light of that name: its kind, and which of that kind.
fn found<'a>(root: &'a Table, name: &str) -> Option<(&'static str, usize, Found<'a>)> {
    ["piece", "light"].into_iter().find_map(|kind| {
        let is = |one: &dyn TableLike| one.get("name").and_then(Item::as_str) == Some(name);
        match root.get(kind)? {
            Item::ArrayOfTables(all) => all.iter().enumerate().find(|(_, one)| is(*one)).map(|(i, one)| (kind, i, Found::Headed(one))),
            Item::Value(toml_edit::Value::Array(all)) => {
                let mut tables = all.iter().enumerate().filter_map(|(i, one)| Some((i, one.as_inline_table()?)));
                tables.find(|(_, one)| is(*one)).map(|(i, one)| (kind, i, Found::Inline(one)))
            }
            _ => None,
        }
    })
}

/// A table with a header, and those beneath it.
pub(crate) fn block(table: &Table) -> Option<Range<usize>> {
    let beneath = table.iter().filter_map(|(_, item)| item.as_table()).filter_map(block);
    table.span().into_iter().chain(beneath).reduce(|a, b| a.start.min(b.start)..a.end.max(b.end))
}

fn eol(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

/// The end of the line that `at` is in, past its line break.
fn line_end(text: &str, at: usize) -> usize {
    text.get(at..).and_then(|rest| rest.find('\n')).map_or(text.len(), |n| at + n + 1)
}

/// The start of the comment right above the line `at` is in, or of that
/// line.
fn lead(text: &str, at: usize) -> usize {
    let mut start = text.get(..at).and_then(|before| before.rfind('\n')).map_or(0, |n| n + 1);
    while let Some(line) = text.get(..start).and_then(|before| before.split_inclusive('\n').next_back()) {
        if !line.trim_start().starts_with('#') {
            break;
        }
        start -= line.len();
    }
    start
}

/// The lines of the block at `whole`, with its comment above, and the blank
/// ones that part it from the next.
pub(crate) fn lines_of(text: &str, whole: &Range<usize>) -> Range<usize> {
    let blank = |line: &&str| line.trim().is_empty();
    let sum = |lines: usize, len: usize| lines + len;
    let (mut start, mut end) = (lead(text, whole.start), line_end(text, whole.end));
    let after = text.get(end..).unwrap_or("");
    let gap = after.split_inclusive('\n').take_while(blank).map(str::len).fold(0, sum);
    if gap == after.len() {
        // The last one: what parted it from the one before goes instead.
        let before = text.get(..start).unwrap_or("");
        start -= before.split_inclusive('\n').rev().take_while(blank).map(str::len).fold(0, sum);
    }
    end += gap;
    start..end
}

/// An inline table in a list, with the comma that parts it from another.
fn between(text: &str, at: Range<usize>) -> Range<usize> {
    let (before, after) = (text.get(..at.start).unwrap_or(""), text.get(at.end..).unwrap_or(""));
    if let Some(rest) = after.trim_start().strip_prefix(',') {
        return at.start..text.len() - rest.trim_start().len();
    }
    match before.trim_end().strip_suffix(',') {
        Some(kept) => kept.trim_end().len()..at.end,
        None => at,
    }
}

/// Put `new`, a table with its header, after the block at `whole`, parted
/// from it as that is from the one before it.
fn after_block(out: &mut String, text: &str, whole: &Range<usize>, new: &str) {
    let end = eol(text);
    let above = text.get(..lead(text, whole.start)).unwrap_or("");
    let close = !above.is_empty() && above.split_inclusive('\n').next_back().is_some_and(|line| !line.trim().is_empty());
    let gap = if close { "" } else { end };
    let at = line_end(text, whole.end);
    if text.get(..at).is_some_and(|before| before.ends_with('\n')) {
        out.insert_str(at, &format!("{gap}{new}{end}"));
    } else {
        out.insert_str(at, &format!("{end}{gap}{new}"));
    }
}

fn at_end(out: &mut String, new: &str) {
    let end = eol(out);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(end);
    }
    let parted = out.split_inclusive('\n').next_back().is_none_or(|line| line.trim().is_empty());
    out.push_str(&format!("{}{new}{end}", if parted { "" } else { end }));
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEMPLATE: &str = include_str!("../../sdk/templates/game/level.toml");
    const YARD: &str = include_str!("../../ludus-cook/fixtures/yard.toml");
    const INLINE: &str = "format = 1\npiece = [ {name = 'a', file = \"f\"}, { file = \"f\", name = \"b\" } ]\nlight = [{ name = \"l\", at = [0, 1, 0], power = [1, 1, 1], range = 2 }]\n";
    /// Lines that end as on Windows, a table beneath a piece, a comment
    /// above one, no blank lines, and no line break at the end.
    const TABLES: &str = "format = 1\r\n[[piece]]\r\nname = \"a\" # its name\r\nfile = \"f\"\r\n[piece.materials.red]\r\ncolour = [1, 0, 0]\r\n# Of b.\r\n[[piece]]\r\nfile = \"f\"\r\nname = \"b\"\r\n[[light]]\r\nname = \"l\"\r\npower = [1,1,1]\r\nrange = 2\r\nat = [0, 0, 0]";

    fn names(level: &Level) -> Vec<&str> {
        level.pieces.iter().map(|p| p.name.as_str()).chain(level.lights.iter().map(|l| l.name.as_str())).collect()
    }
    fn at(x: f32) -> Placing {
        Placing { at: [x, 0.5, -1.0], turn: [0.0; 3], scale: [1.0; 3] }
    }

    #[test]
    fn a_copy_is_the_same_but_for_name_and_place_and_taken_out_again_leaves_every_byte() {
        for text in [TEMPLATE, YARD, INLINE, TABLES] {
            let level = Level::parse(text).unwrap();
            for name in names(&level) {
                let new = free_name(&level, name);
                let to = Placing { at: [1.25, 0.5, -1.0], ..level.placing(name).unwrap() };
                let out = edited(text, &copy(text, name, &new, &to).unwrap()).unwrap();
                let after = Level::parse(&out).unwrap();
                assert_eq!(after.placing(&new), Some(to), "{out}");
                let mut want = level.clone();
                if let Some(i) = want.pieces.iter().position(|p| p.name == name) {
                    let mut second = want.pieces[i].clone();
                    (second.name, second.at) = (new.clone(), to.at);
                    want.pieces.insert(i + 1, second);
                } else {
                    let i = want.lights.iter().position(|l| l.name == name).unwrap();
                    let mut second = want.lights[i].clone();
                    (second.name, second.at) = (new.clone(), to.at);
                    want.lights.insert(i + 1, second);
                }
                assert_eq!(after, want, "{out}");
                let back = edited(&out, &remove(&out, Of::Named(&new)).unwrap()).unwrap();
                // A line break the text's last line lacked is a text's own.
                assert_eq!(back.trim_end(), text.trim_end());
            }
        }
        let out = edited(TABLES, &copy(TABLES, "a", "c", &at(2.0)).unwrap()).unwrap();
        let second = "[[piece]]\r\nname = \"c\" # its name\r\nat = [2, 0.5, -1]\r\nfile = \"f\"\r\n[piece.materials.red]\r\ncolour = [1, 0, 0]\r\n# Of b.\r\n";
        assert!(out.contains(second), "{out}");
        let out = edited(TABLES, &copy(TABLES, "b", "c", &at(2.0)).unwrap()).unwrap();
        assert!(out.matches("# Of b.").count() == 1 && out.contains("# Of b.\r\n[[piece]]\r\nfile = \"f\"\r\nname = \"b\"\r\n"), "{out}");
    }

    #[test]
    fn what_is_removed_takes_its_own_comment_and_nothing_else() {
        for text in [TEMPLATE, YARD, INLINE, TABLES] {
            let level = Level::parse(text).unwrap();
            for name in names(&level) {
                let out = edited(text, &remove(text, Of::Named(name)).unwrap()).unwrap();
                let mut want = level.clone();
                want.pieces.retain(|p| p.name != name);
                want.lights.retain(|l| l.name != name);
                assert_eq!(Level::parse(&out).unwrap(), want, "{out}");
                assert!(!out.contains("\n\n\n") && !out.ends_with("\n\n"), "{out}");
            }
        }
        fn gone(text: &str, of: Of) -> String {
            edited(text, &remove(text, of).unwrap()).unwrap()
        }
        let yard = gone(YARD, Of::Named("crate-b"));
        assert!(!yard.contains("The same crate again") && yard.contains("# The post again"));
        assert_eq!(gone(TABLES, Of::Named("b")), TABLES.replace("# Of b.\r\n[[piece]]\r\nfile = \"f\"\r\nname = \"b\"\r\n", ""));
        assert!(gone(TEMPLATE, Of::Named("crate-c")).contains("# Numbers, texts"));
        for of in [Of::Sun, Of::View] {
            let out = gone(TEMPLATE, of);
            let level = Level::parse(&out).unwrap();
            assert_eq!((level.sun.is_none(), level.view.is_none()), (of == Of::Sun, of == Of::View));
            assert!(out.starts_with("# The level. ") && !out.contains("\n\n\n"), "{out}");
            assert_eq!(remove(&out, of).unwrap(), []);
        }
        // Everything, one after another, is still a level.
        let mut text = TEMPLATE.to_owned();
        while let Some(name) = names(&Level::parse(&text).unwrap()).first().map(|name| (*name).to_owned()) {
            text = gone(&text, Of::Named(&name));
        }
        assert!(text.contains("push = 0.05"), "{text}");
    }

    #[test]
    fn what_is_new_reads_as_it_was_meant() {
        let given = |text: &str, new: &New| edited(text, &add(text, new).unwrap()).unwrap();
        let lamp = New::Light { name: "new lamp", at: [0.1, 2.0, -3.00004] };
        for text in [TEMPLATE, YARD, INLINE, TABLES, "format = 1", "format = 1\n[values]\n"] {
            let level = Level::parse(text).unwrap();
            let out = given(text, &lamp);
            let after = Level::parse(&out).unwrap();
            assert_eq!(after.lights.last().map(|l| (l.name.as_str(), l.at, l.spot.is_some())), Some(("new lamp", [0.1, 2.0, -3.0], false)), "{out}");
            assert_eq!((&after.pieces, &after.values), (&level.pieces, &level.values));
            let spot = given(&out, &New::Spot("new lamp"));
            let cone = Level::parse(&spot).unwrap().lights.last().unwrap().spot.clone().unwrap();
            assert_eq!((cone.towards, cone.cone, cone.shadow), ([0.0, -1.0, 0.0], [20.0, 30.0], false));
            let bare = edited(&spot, &set(&spot, Of::Named("new lamp"), &[(&["spot"], None)]).unwrap()).unwrap();
            assert_eq!(bare.trim_end(), out.trim_end());

            for node in [Some("tall \"box\""), None] {
                let piece = New::Piece { name: "new crate", file: "art/more.glb", node, at: [0.25, 0.0, -3.00004] };
                let out = given(text, &piece);
                let after = Level::parse(&out).unwrap();
                let new = after.pieces.last().unwrap();
                assert_eq!((new.name.as_str(), new.file.as_str(), new.node.as_deref(), new.at), ("new crate", "art/more.glb", node, [0.25, 0.0, -3.0]), "{out}");
                assert_eq!((&after.pieces[..level.pieces.len()], &after.lights, &after.values), (&*level.pieces, &level.lights, &level.values));
                let gone = edited(&out, &remove(&out, Of::Named("new crate")).unwrap()).unwrap();
                assert_eq!(gone.trim_end(), text.trim_end());
            }

            let out = given(text, &New::Value("jump \"height\"", Value::Numbers(vec![1.0, 2.5])));
            assert_eq!(Level::parse(&out).unwrap().values.get("jump \"height\""), Some(&Value::Numbers(vec![1.0, 2.5])), "{out}");
        }
        for text in [TEMPLATE, TABLES, "format = 1"] {
            let mut bare = edited(text, &remove(text, Of::Sun).unwrap()).unwrap();
            bare = edited(&bare, &remove(&bare, Of::View).unwrap()).unwrap();
            let out = given(&bare, &New::Sun);
            let out = given(&out, &New::View { at: [0.0, 6.0, 12.0], look_at: [0.0, 0.5, 0.0], field_of_view: 40.0 });
            let level = Level::parse(&out).unwrap();
            assert_eq!(level.sun.unwrap().irradiance, [3.0, 3.0, 2.8]);
            assert_eq!(level.view.map(|v| (v.at, v.look_at, v.field_of_view)), Some(([0.0, 6.0, 12.0], [0.0, 0.5, 0.0], 40.0)));
            // Before the first piece, whose comment stays its own.
            assert!(out.find("[view]") < out.find("[[piece]]").or(Some(usize::MAX)), "{out}");
        }
        // A level with nothing in it begins as the one before does.
        for text in [TEMPLATE, YARD, INLINE, "format = 1\n[values]\ntitle = \"One\"\n\"jump height\" = [1, 2.5]\n"] {
            let level = Level::parse(text).unwrap();
            let new = Level::parse(&fresh(&level).unwrap()).unwrap();
            assert!(new.pieces.is_empty() && new.lights.is_empty() && new.view.is_none() && !new.values.contains_key("title"));
            assert_eq!((new.sky, &new.sun), (level.sky, &level.sun));
            assert!(level.values.iter().all(|(name, value)| name == "title" || new.values.get(name) == Some(value)), "{new:?}");
        }
        // A light that has a cone written by dotted keys or by a table.
        for spot in ["spot.towards = [0, -1, 0]\nspot.cone = [1, 2]\n", "[light.spot]\ntowards = [0, -1, 0]\ncone = [1, 2]\n"] {
            let bare = "format = 1\n[[light]]\nname = \"l\"\nat = [0, 0, 0]\npower = [1, 1, 1]\nrange = 2\n";
            let text = format!("{bare}{spot}");
            assert_eq!(edited(&text, &set(&text, Of::Named("l"), &[(&["spot"], None)]).unwrap()).unwrap(), bare);
        }
    }

    #[test]
    fn many_are_changed_as_one_and_all_or_none() {
        for text in [TEMPLATE, YARD, TABLES, INLINE] {
            let level = Level::parse(text).unwrap();
            let all = names(&level);
            let to = |i: usize| at(i as f32);
            let copied = each(text, all.iter().enumerate(), |text, (i, name)| copy(text, name, &format!("{name} too"), &to(i))).unwrap();
            assert_eq!(copied.len(), 1, "one step to undo");
            let out = edited(text, &copied).unwrap();
            let after = Level::parse(&out).unwrap();
            assert_eq!(names(&after).len(), 2 * all.len());
            assert!(all.iter().enumerate().all(|(i, name)| after.placing(&format!("{name} too")).unwrap().at == to(i).at));
            let back = each(&out, &all, |text, name| remove(text, Of::Named(&format!("{name} too")))).unwrap();
            assert_eq!(edited(&out, &back).unwrap().trim_end(), text.trim_end());
            // One that cannot be leaves them all.
            let bad = [all[0], "nobody"];
            assert!(each(text, bad, |text, name| remove(text, Of::Named(name))).is_err());
            // Placed all at once, each is where it is placed alone.
            let places: Vec<_> = all.iter().enumerate().map(|(i, name)| (*name, to(i))).collect();
            let together = edited(text, &crate::place_all(text, &places).unwrap()).unwrap();
            let one_by_one = each(text, &places, |text, (name, to)| place(text, name, to)).unwrap();
            assert_eq!(together, edited(text, &one_by_one).unwrap());
            assert!(crate::place_all(text, &[places[0], ("nobody", at(0.0))]).is_err());
            assert!(crate::place_all(text, &[places[0], (all[0], at(9.0))]).is_err(), "one thing is in one place");
        }
    }

    #[test]
    fn what_cannot_be_is_refused() {
        let why = |said: Result<Vec<Edit>, Error>| said.unwrap_err().to_string();
        assert!(why(copy(TEMPLATE, "ball", "crate-a", &at(0.0))).contains("is named \"crate-a\""));
        assert!(why(copy(TEMPLATE, "nobody", "x", &at(0.0))).contains("no \"nobody\""));
        assert!(why(copy(TEMPLATE, "ball", "", &at(0.0))).contains("a name is"));
        why(copy(TEMPLATE, "ball", "x", &at(f32::NAN)));
        assert!(why(remove(TEMPLATE, Of::Named("nobody"))).contains("no \"nobody\""));
        why(remove(TEMPLATE, Of::Values));
        assert!(why(add(TEMPLATE, &New::Sun)).contains("has a sun"));
        assert!(why(add(TEMPLATE, &New::Light { name: "ball", at: [0.0; 3] })).contains("is named \"ball\""));
        assert!(why(add(TEMPLATE, &New::Spot("ball"))).contains("no light"));
        assert!(why(add(TEMPLATE, &New::Value("push", Value::Flag(true)))).contains("a value \"push\""));
        why(add(TEMPLATE, &New::Value("push", Value::Number(f64::NAN))));
        // A piece whose table is split by another's is left as it is.
        let split = "format = 1\n[[piece]]\nname = \"a\"\nfile = \"f\"\n[sun]\nfrom = [0, 1, 0]\nirradiance = [1, 1, 1]\n[piece.materials.red]\nopacity = 0.5\n";
        Level::parse(split).unwrap();
        why(remove(split, Of::Named("a")));
        why(copy(split, "a", "b", &at(0.0)));
    }

    #[test]
    fn a_free_name_counts_on_and_always_fits() {
        let mut level = Level::parse(TEMPLATE).unwrap();
        assert_eq!((free_name(&level, "lamp"), free_name(&level, "ball"), free_name(&level, "crate-a")), ("lamp".into(), "ball-2".into(), "crate-a-2".into()));
        level.pieces[1].name = "ball-2".into();
        assert_eq!((free_name(&level, "ball-2"), free_name(&level, "ball")), ("ball-3".into(), "ball".into()));
        for long in ["\u{e9}".repeat(crate::MAX_NAME / 2), "x".repeat(crate::MAX_NAME)] {
            level.pieces[1].name = long.clone();
            let free = free_name(&level, &long);
            assert!(free.len() <= crate::MAX_NAME && free.ends_with("-2"), "{free}");
        }
    }
}
