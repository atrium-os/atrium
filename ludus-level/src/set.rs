//! One key of a level changed in its text, and nothing else of it.

use std::ops::Range;

use toml_edit::{ImDocument, Item, Table, TableLike};

use crate::whole::{block, lines_of};
use crate::{beside, refuse, Edit, Error, Level, Value};

/// What a key is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Of<'a> {
    /// The level's own, as `sky`.
    Level,
    View,
    Sun,
    Values,
    /// The piece or the light of that name.
    Named(&'a str),
}

/// A key, by the names that lead to it (`["materials", "red", "colour"]`),
/// and what it becomes; without a value it goes, and what holds without it
/// holds again.
pub type Change<'a> = (&'a [&'a str], Option<Value>);

/// What makes `changes` in a level's text, in the order of the text; empty
/// where the text says so already. The numbers of a list that stay are not
/// written again. The text that comes of it is read again: it is a level,
/// and it differs from the one before in those keys alone, or it is refused.
pub fn set(text: &str, of: Of<'_>, changes: &[Change<'_>]) -> Result<Vec<Edit>, Error> {
    Level::parse(text)?;
    let mut wanted = read(text)?;
    let mut new = text.to_owned();
    for (path, to) in changes {
        let said = to.as_ref().map(literal).transpose()?;
        new = one(&new, of, path, said.as_deref())?;
        let said = match said {
            Some(said) => read(&format!("x = {said}"))?.remove("x"),
            None => None,
        };
        if !expect(&mut wanted, of, path, said) {
            return refuse(format!("\"{}\" cannot be changed in this text", path.join(".")));
        }
    }
    Level::parse(&new)?;
    let mut after = read(&new)?;
    prune(&mut after);
    prune(&mut wanted);
    if after != wanted {
        return refuse("this text cannot be changed so without changing more");
    }
    Ok(difference(text, &new))
}

pub(crate) fn read(text: &str) -> Result<toml::Table, Error> {
    toml::from_str(text).map_err(|e| Error(e.to_string()))
}

/// What makes `text` into `new`: one replacement, from the first byte that
/// differs to the last.
pub(crate) fn difference(text: &str, new: &str) -> Vec<Edit> {
    let head = text.char_indices().zip(new.chars()).find(|((_, a), b)| a != b).map(|((at, _), _)| at);
    let head = head.unwrap_or_else(|| text.len().min(new.len()));
    let (old, now) = (text.get(head..).unwrap_or(""), new.get(head..).unwrap_or(""));
    let tail: usize = old.chars().rev().zip(now.chars().rev()).take_while(|(a, b)| a == b).map(|(a, _)| a.len_utf8()).sum();
    let edit = Edit { range: head..text.len() - tail, text: now.get(..now.len() - tail).unwrap_or("").to_owned() };
    if text == new { Vec::new() } else { vec![edit] }
}

/// A value as a person would write it.
pub(crate) fn literal(value: &Value) -> Result<String, Error> {
    let number = |x: f64| -> Result<String, Error> {
        if !x.is_finite() {
            return refuse("a number is finite");
        }
        // Not a negative nought; and nothing written as a whole number that
        // is past one's range.
        let x = x + 0.0;
        Ok(if x != 0.0 && !(1e-6..1e15).contains(&x.abs()) { format!("{x:e}") } else { x.to_string() })
    };
    Ok(match value {
        Value::Number(x) => number(*x)?,
        Value::Flag(x) => x.to_string(),
        Value::Text(x) => toml::Value::String(x.clone()).to_string(),
        Value::Numbers(all) => format!("[{}]", all.iter().map(|x| number(*x)).collect::<Result<Vec<_>, _>>()?.join(", ")),
    })
}

pub(crate) fn written(key: &str) -> String {
    let bare = !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if bare { key.to_owned() } else { toml::Value::String(key.to_owned()).to_string() }
}

/// The same number, however it is written; for all but the game's own
/// values, as near as a level tells two apart.
fn same(a: &toml::Value, b: &toml::Value, of: Of<'_>) -> bool {
    let number = |v: &toml::Value| v.as_float().or_else(|| v.as_integer().map(|x| x as f64));
    match (a, b) {
        (toml::Value::Array(a), toml::Value::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b, of)),
        _ => a == b || number(a).zip(number(b)).is_some_and(|(a, b)| a == b || (of != Of::Values && a as f32 == b as f32)),
    }
}

/// The change made in what the text means.
fn expect(level: &mut toml::Table, of: Of<'_>, path: &[&str], to: Option<toml::Value>) -> bool {
    let table = match of {
        Of::Level => Some(level),
        Of::View => level.get_mut("view").and_then(toml::Value::as_table_mut),
        Of::Sun => level.get_mut("sun").and_then(toml::Value::as_table_mut),
        Of::Values => level.get_mut("values").and_then(toml::Value::as_table_mut),
        // No two of a level's pieces and lights share a name.
        Of::Named(name) => level
            .iter_mut()
            .filter(|(kind, _)| matches!(kind.as_str(), "piece" | "light"))
            .filter_map(|(_, all)| all.as_array_mut())
            .flatten()
            .filter_map(toml::Value::as_table_mut)
            .find(|one| one.get("name").and_then(toml::Value::as_str) == Some(name)),
    };
    let (Some(mut table), Some((last, way))) = (table, path.split_last()) else { return false };
    for key in way {
        let next = table.entry(key.to_string()).or_insert_with(|| toml::Value::Table(toml::Table::new()));
        let Some(next) = next.as_table_mut() else { return false };
        table = next;
    }
    match (to, table.get_mut(*last)) {
        (None, _) => {
            table.remove(*last);
        }
        (Some(toml::Value::Array(new)), Some(toml::Value::Array(old))) if new.len() == old.len() => {
            for (old, new) in old.iter_mut().zip(new).filter(|(old, new)| !same(old, new, of)) {
                *old = new;
            }
        }
        (Some(new), Some(old)) => {
            if !same(old, &new, of) {
                *old = new;
            }
        }
        (Some(new), None) => {
            table.insert(last.to_string(), new);
        }
    }
    true
}

/// A table that holds nothing says nothing.
pub(crate) fn prune(table: &mut toml::Table) {
    table.retain(|_, value| match value {
        toml::Value::Table(inner) => {
            prune(inner);
            !inner.is_empty()
        }
        toml::Value::Array(all) => {
            all.iter_mut().filter_map(toml::Value::as_table_mut).for_each(prune);
            true
        }
        _ => true,
    });
}

/// `text` with the key at `path` as `said`, or without it.
pub(crate) fn one(text: &str, of: Of<'_>, path: &[&str], said: Option<&str>) -> Result<String, Error> {
    let odd = || Error(format!("\"{}\" cannot be changed in this text", path.join(".")));
    let doc = ImDocument::parse(text).map_err(|e| Error(e.to_string()))?;
    let root: &dyn TableLike = doc.as_table();
    let part = |key: &str| root.get(key).and_then(Item::as_table_like);
    let start = match of {
        Of::Level => Some(root),
        Of::View => part("view"),
        Of::Sun => part("sun"),
        Of::Values => part("values"),
        Of::Named(name) => named(root, name),
    };
    let Some(start) = start else { return refuse(format!("the level has no {of:?}")) };
    let Some((last, way)) = path.split_last() else { return Err(odd()) };

    // The table a new key would be written in, and the names from there: one
    // that exists by dotted keys alone is written by them again.
    let (mut home, mut from, mut at) = (start, 0, Some(start));
    for (i, key) in way.iter().enumerate() {
        let Some(next) = at.and_then(|at| at.get(key)) else {
            at = None;
            break;
        };
        let table = next.as_table_like().ok_or_else(odd)?;
        at = Some(table);
        let stands = match next {
            Item::Table(table) => !table.is_dotted() && !table.is_implicit(),
            _ => !table.is_dotted(),
        };
        if stands {
            (home, from) = (table, i + 1);
        }
    }
    let has = at.and_then(|at| at.get_key_value(last)).filter(|(_, item)| !item.is_none());

    let mut out = text.to_owned();
    match (has, said) {
        (Some((_, item)), Some(said)) => {
            let value = item.as_value().ok_or_else(odd)?;
            let read = |s: &str| toml::from_str::<toml::Table>(&format!("x = {s}")).ok()?.remove("x");
            let span = value.span().ok_or_else(odd)?;
            let was = read(text.get(span.clone()).ok_or_else(odd)?).ok_or_else(odd)?;
            let new = read(said).ok_or_else(odd)?;
            match (value.as_array(), &was, &new) {
                (Some(places), toml::Value::Array(was), toml::Value::Array(new))
                    if was.len() == new.len() && places.len() == was.len() =>
                {
                    // From the last, so that the places before stay true.
                    let all: Vec<_> = places.iter().zip(was.iter().zip(new)).collect();
                    for (place, (was, new)) in all.into_iter().rev() {
                        if !same(was, new, of) {
                            out.replace_range(inside(text, place.span()).ok_or_else(odd)?, &new_text(new));
                        }
                    }
                }
                _ if same(&was, &new, of) => {}
                _ => out.replace_range(inside(text, Some(span)).ok_or_else(odd)?, said),
            }
        }
        // One written by dotted keys goes key by key.
        (Some((_, item)), None) if item.as_table().is_some_and(Table::is_dotted) => {
            let keys: Vec<String> = item.as_table().into_iter().flat_map(Table::iter).map(|(key, _)| key.to_owned()).collect();
            for key in keys {
                let path: Vec<&str> = path.iter().copied().chain([key.as_str()]).collect();
                out = one(&out, of, &path, None)?;
            }
        }
        (Some((_, Item::Table(table))), None) => {
            let cut = lines_of(text, &block(table).ok_or_else(odd)?);
            out.replace_range(inside(text, Some(cut)).ok_or_else(odd)?, "");
        }
        (Some((key, item)), None) => {
            let start = key.span().ok_or_else(odd)?.start;
            let end = item.span().ok_or_else(odd)?.end;
            out.replace_range(inside(text, Some(around(text, start..end))).ok_or_else(odd)?, "");
        }
        (None, Some(said)) => {
            let keys = path.iter().skip(from).map(|key| written(key)).collect::<Vec<_>>().join(".");
            let values = home.get_values();
            let ends = values.iter().filter_map(|(_, value)| value.span()).max_by_key(|span| span.end);
            let edit = match ends {
                Some(span) => beside(text, span, &format!("\0{keys} = {said}")),
                // An empty table of one line; one of its own lines has none.
                None => {
                    let open = way.get(..from).and_then(<[_]>::split_last).and_then(|(key, above)| {
                        let at = above.iter().try_fold(start, |at, key| at.get(key)?.as_table_like())?;
                        at.get(key)?.as_inline_table()?.span()
                    });
                    let open = open.ok_or_else(odd)?;
                    Edit { range: open, text: format!("{{ {keys} = {said} }}") }
                }
            };
            out.replace_range(inside(text, Some(edit.range)).ok_or_else(odd)?, &edit.text);
        }
        (None, None) => {}
    }
    Ok(out)
}

/// The numbers of a list are whole or not, as they were read.
fn new_text(value: &toml::Value) -> String {
    match value {
        toml::Value::Float(x) => literal(&Value::Number(*x)).unwrap_or_else(|_| x.to_string()),
        other => other.to_string(),
    }
}

/// A place that can be cut out of `text`.
fn inside(text: &str, range: Option<Range<usize>>) -> Option<Range<usize>> {
    range.filter(|range| text.get(range.clone()).is_some())
}

fn named<'a>(root: &'a dyn TableLike, name: &str) -> Option<&'a dyn TableLike> {
    let is = |one: &&'a dyn TableLike| one.get("name").and_then(Item::as_str) == Some(name);
    ["piece", "light"].iter().find_map(|kind| match root.get(kind)? {
        Item::ArrayOfTables(all) => all.iter().map(|one| one as &dyn TableLike).find(is),
        Item::Value(toml_edit::Value::Array(all)) => {
            all.iter().filter_map(toml_edit::Value::as_inline_table).map(|one| one as &dyn TableLike).find(is)
        }
        _ => None,
    })
}

/// What goes with the key and value at `at`: its line, if it has one to
/// itself, or the comma that parts it from the next one or the one before.
fn around(text: &str, at: Range<usize>) -> Range<usize> {
    let (before, after) = (text.get(..at.start).unwrap_or(""), text.get(at.end..).unwrap_or(""));
    let line = before.rfind('\n').map_or(0, |n| n + 1);
    let lead = before.get(line..).unwrap_or("");
    // Before it, a dotted key's first names.
    let alone = !lead.contains(['{', ',', '=']);
    let rest = after.split_inclusive('\n').next().unwrap_or("");
    let bare = rest.trim_start();
    if alone && (bare.is_empty() || bare.starts_with('#')) {
        return line..at.end + rest.len();
    }
    let start = before.rfind(['{', ',']).map_or(at.start, |n| n + 1);
    let next = after.trim_start();
    if next.starts_with(',') {
        // The space after the comma goes, and that before the key stays.
        let lead = before.get(start..).unwrap_or("");
        let key = start + (lead.len() - lead.trim_start().len());
        let past = next.get(1..).unwrap_or("");
        return key..text.len() - past.trim_start().len();
    }
    match before.get(..start).and_then(|b| b.strip_suffix(',')) {
        Some(kept) => kept.len()..at.end,
        None => start..at.end,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edited;

    const TEXT: &str = r#"format = 1 # the first
sky = [0.1, 0.2, 0.3]
[view]
at = [0, 4, 11]
look_at = [0, 1, 0]
[[piece]]
name = "crate" # it
file = "yard.gltf"
node = "crate-a"
body = "dynamic"
shape = "box" # a box
materials.orange = { colour = [0.9, 0.5, 0.1], roughness = 0.4 }
[[piece]]
  name = "dotted"
  file = "yard.gltf"
  materials.red.roughness = 0.5 # half
  materials.red.metallic = 1
[[piece]]
name = "plain"
file = "yard.gltf"
[[piece]]
name = "headed"
file = "yard.gltf"
materials.empty = {}
[[light]]
name = "spot"
at = [0, 3, 0]
power = [300, # red
  200, 100]
range = 6
spot = { towards = [0, -1, 0], cone = [17, 28], shadow = true }
[values]
push = 12.5
night = false
title = "The yard"
start = [1, 2.5, 3]
"#;

    fn made(text: &str, of: Of<'_>, changes: &[Change<'_>]) -> String {
        let edits = set(text, of, changes).unwrap();
        let new = edited(text, &edits).unwrap();
        assert_eq!(set(&new, of, changes).unwrap(), [], "{new}");
        // Put back as an editor does it.
        if let [edit] = edits.as_slice() {
            let back = Edit { range: edit.range.start..edit.range.start + edit.text.len(), text: text[edit.range.clone()].into() };
            assert_eq!(edited(&new, &[back]).unwrap(), text);
        }
        new
    }

    #[test]
    fn a_change_of_a_key_is_that_key_in_the_text_and_no_more() {
        let n = |x: f64| Some(Value::Number(x));
        let ns = |x: &[f64]| Some(Value::Numbers(x.into()));
        let t = |x: &str| Some(Value::Text(x.into()));
        let piece = Of::Named("crate");
        let light = Of::Named("spot");
        for (of, path, to, was, is) in [
            (Of::Level, &["sky"] as &[&str], ns(&[0.1, 0.25, 0.3]), "sky = [0.1, 0.2, 0.3]", "sky = [0.1, 0.25, 0.3]"),
            (Of::View, &["field_of_view"], n(55.0), "look_at = [0, 1, 0]\n", "look_at = [0, 1, 0]\nfield_of_view = 55\n"),
            (Of::View, &["at"], ns(&[0.0, 4.0, 9.5]), "[0, 4, 11]", "[0, 4, 9.5]"),
            (piece, &["scale"], n(2.0), "roughness = 0.4 }\n", "roughness = 0.4 }\nscale = 2\n"),
            (piece, &["shape"], t("ball"), "\"box\" #", "\"ball\" #"),
            (piece, &["materials", "orange", "roughness"], n(0.75), "roughness = 0.4", "roughness = 0.75"),
            (piece, &["materials", "orange", "metallic"], n(1.0), "roughness = 0.4 }", "roughness = 0.4, metallic = 1 }"),
            (piece, &["materials", "orange", "colour"], None, "{ colour = [0.9, 0.5, 0.1], roughness", "{ roughness"),
            (piece, &["materials", "orange", "roughness"], None, ", roughness = 0.4 }", " }"),
            (piece, &["materials", "a b", "roughness"], n(0.0), "roughness = 0.4 }\n", "roughness = 0.4 }\nmaterials.\"a b\".roughness = 0\n"),
            (Of::Named("dotted"), &["materials", "red", "roughness"], None, "  materials.red.roughness = 0.5 # half\n", ""),
            (Of::Named("dotted"), &["materials", "red", "emissive"], ns(&[1.0, 0.0, 0.0]), "metallic = 1\n", "metallic = 1\n  materials.red.emissive = [1, 0, 0]\n"),
            (Of::Named("plain"), &["materials", "red", "colour"], ns(&[1e-9, 0.5, 1.0]), "name = \"plain\"\nfile = \"yard.gltf\"\n", "name = \"plain\"\nfile = \"yard.gltf\"\nmaterials.red.colour = [1e-9, 0.5, 1]\n"),
            (Of::Named("headed"), &["materials", "empty", "metallic"], n(0.5), "materials.empty = {}", "materials.empty = { metallic = 0.5 }"),
            (light, &["power"], ns(&[300.0, 200.0, 150.0]), "200, 100]", "200, 150]"),
            (light, &["spot", "shadow"], Some(Value::Flag(false)), "shadow = true", "shadow = false"),
            (light, &["spot", "shadow"], None, ", shadow = true }", " }"),
            (light, &["spot", "cone"], ns(&[10.0, 28.0]), "[17, 28]", "[10, 28]"),
            (Of::Values, &["push"], n(1e300), "push = 12.5", "push = 1e300"),
            (Of::Values, &["night"], Some(Value::Flag(true)), "night = false", "night = true"),
            (Of::Values, &["title"], t("Say \"a\" # b"), "\"The yard\"", "'Say \"a\" # b'"),
            (Of::Values, &["start"], ns(&[1.0, 2.0]), "[1, 2.5, 3]", "[1, 2]"),
        ] {
            assert_eq!(TEXT.matches(was).count(), 1, "{was}");
            assert_eq!(made(TEXT, of, &[(path, to)]), TEXT.replace(was, is), "{path:?}");
        }
        // Two that only make sense together are one change.
        let none = made(TEXT, piece, &[(&["body"], t("none")), (&["shape"], None)]);
        assert_eq!(none, TEXT.replace("body = \"dynamic\"\nshape = \"box\" # a box\n", "body = \"none\"\n"));
        let back = made(&none, piece, &[(&["body"], t("fixed")), (&["shape"], t("ball"))]);
        assert!(back.contains("body = \"fixed\"\nmaterials.orange") && back.contains("}\nshape = \"ball\"\n[[piece]]"), "{back}");
        // Said another way, it is said.
        assert_eq!(set(TEXT, Of::Values, &[(&["push"], n(12.5))]).unwrap(), []);
        assert_eq!(set(TEXT, Of::View, &[(&["at"], ns(&[0.0, 4.0, 11.0]))]).unwrap(), []);
        assert_eq!(set(TEXT, piece, &[(&["turn"], None)]).unwrap(), []);
        // A number that a level holds no nearer stays as it was written; the
        // game's own values are held as they are.
        let near = TEXT.replace("[17, 28]", "[17.000000001, 28]").replace("push = 12.5", "push = 12.500000001");
        assert_eq!(made(&near, light, &[(&["spot", "cone"], ns(&[17.0, 30.0]))]), near.replace("001, 28]", "001, 30]"));
        assert_eq!(made(&near, Of::Values, &[(&["push"], n(12.5))]), near.replace("12.500000001", "12.5"));
    }

    #[test]
    fn it_holds_for_other_ways_to_write_a_level() {
        let to = |x: f64| Some(Value::Number(x));
        let line = "format = 1\npiece = [ {name = 'a', file = \"f\"}, { file = \"f\", name = \"b\" , materials = { m = { metallic = 0 } } } ]\n";
        assert_eq!(
            made(line, Of::Named("a"), &[(&["scale"], to(2.0))]),
            line.replace("file = \"f\"}", "file = \"f\", scale = 2}")
        );
        let added = made(line, Of::Named("b"), &[(&["materials", "m", "roughness"], to(0.5))]);
        assert_eq!(added, line.replace("metallic = 0 }", "metallic = 0, roughness = 0.5 }"));
        let headed = "format = 1\r\n[[piece]]\r\nname = \"a\"\r\nfile = \"f\"\r\n[piece.materials.m]\r\nroughness = 1 # all\r\n[[piece]]\r\nname = \"b\"\r\nfile = \"f\"";
        let added = made(headed, Of::Named("a"), &[(&["materials", "m", "metallic"], to(0.5))]);
        assert_eq!(added, headed.replace("# all\r\n", "# all\r\nmetallic = 0.5\r\n"));
        assert_eq!(made(headed, Of::Named("a"), &[(&["materials", "m", "roughness"], None)]), headed.replace("roughness = 1 # all\r\n", ""));
        assert_eq!(made(headed, Of::Named("b"), &[(&["scale"], to(3.0))]), format!("{headed}\nscale = 3"));
    }

    #[test]
    fn a_key_taken_away_leaves_the_comments_and_the_lines_around_it() {
        let lines = "format = 1 # one\n# the sky\nsky = [0, 0, 1]\n\n# a crate\n[[piece]]\nname = \"a\" # its name\n\n# where from\nfile = \"f\" # the file\n\
            # how large\n\n  scale = 2\n\n# red, then\nmaterials.m = { colour = [1, 0, 0], roughness = 1 } # both\n# the last\nat = [0, 0, 1]";
        for (of, path, gone) in [
            (Of::Level, &["sky"] as &[&str], "sky = [0, 0, 1]\n"),
            (Of::Named("a"), &["scale"], "  scale = 2\n"),
            (Of::Named("a"), &["materials", "m", "colour"], "colour = [1, 0, 0], "),
            (Of::Named("a"), &["materials", "m", "roughness"], ", roughness = 1"),
            (Of::Named("a"), &["at"], "at = [0, 0, 1]"),
        ] {
            assert_eq!(lines.matches(gone).count(), 1, "{gone}");
            let left = lines.replace(gone, "");
            assert_eq!(made(lines, of, &[(path, None)]), left, "{path:?}");
            let crlf = |text: &str| text.replace('\n', "\r\n");
            assert_eq!(made(&crlf(lines), of, &[(path, None)]), crlf(&left), "{path:?}");
        }
    }

    #[test]
    fn what_makes_no_level_is_refused() {
        let to = |x: f64| Some(Value::Number(x));
        for (of, path, value) in [
            (Of::Named("crate"), &["materials", "orange", "roughness"] as &[&str], to(1.5)),
            (Of::Named("crate"), &["name"], Some(Value::Text("plain".into()))),
            (Of::Named("crate"), &["shape"], None),
            (Of::Named("crate"), &["colour"], to(1.0)),
            (Of::Named("crate"), &["file", "x"], to(1.0)),
            (Of::Named("crate"), &["scale"], to(f64::NAN)),
            (Of::Named("crate"), &["scale"], to(0.0)),
            (Of::Named("nobody"), &["scale"], to(1.0)),
            (Of::Sun, &["from"], Some(Value::Numbers(vec![0.0, 1.0, 0.0]))),
            (Of::Level, &["format"], to(2.0)),
            (Of::Level, &[], to(2.0)),
        ] {
            assert!(set(TEXT, of, &[(path, value)]).is_err(), "{path:?}");
        }
        assert!(set("format = 2", Of::Level, &[(&["sky"], None)]).is_err());
    }
}
