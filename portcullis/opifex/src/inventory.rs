//! Publisher component claims. The signed content index binds each containing
//! file to its bytes, including a worker that statically links a component.
use crate::content::{self, Entry, Kind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;

pub const FILE: &str = "components.index";
const LIMIT: u64 = 256 * 1024;
const ROWS: usize = 4096;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Component {
    pub project: String,
    pub revision: String,
    pub patch: String,
    pub path: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Inventory {
    pub components: Vec<Component>,
    pub incomplete: Vec<String>,
}

fn read(path: &Path) -> Result<String, String> {
    let mut text = String::new();
    content::open_nofollow(path)?
        .take(LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if text.len() > LIMIT as usize || text.lines().take(ROWS + 2).count() > ROWS + 1 {
        return Err("component inventory exceeds its size or row limit".into());
    }
    Ok(text)
}

fn field(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && s.bytes().all(|b| b.is_ascii_graphic())
}

fn parse(text: &str, entries: &[Entry]) -> Result<Inventory, String> {
    let mut lines = text.lines();
    if lines.next() != Some("atrium-components-v1") {
        return Err("unknown component inventory format".into());
    }
    let files: BTreeMap<_, _> = entries
        .iter()
        .filter(|e| e.kind == Kind::File && e.path != FILE)
        .map(|e| (e.path.as_str(), e))
        .collect();
    let mut result = Inventory::default();
    let mut seen = BTreeSet::new();
    for line in lines {
        let fields: Vec<_> = line.splitn(6, '\t').collect();
        let path = fields
            .last()
            .and_then(|p| files.get(p))
            .ok_or("inventory reference is not an indexed regular file")?;
        if !seen.insert(line) {
            return Err("duplicate inventory row".into());
        }
        match fields.as_slice() {
            ["partial", _] => result.incomplete.push(path.path.clone()),
            ["component", project, revision, patch, _]
                if field(project)
                    && field(revision)
                    && project
                        .split_once(':')
                        .is_some_and(|(ns, id)| !ns.is_empty() && !id.is_empty())
                    && field(patch) =>
            {
                result.components.push(Component {
                    project: project.to_string(),
                    revision: revision.to_string(),
                    patch: patch.to_string(),
                    path: path.path.clone(),
                    sha256: content::hex(&path.sha),
                })
            }
            _ => return Err("invalid component inventory row".into()),
        }
    }
    Ok(result)
}

/// A build may supply component rows from its actual link inputs. An output
/// without build provenance is always identified as partial.
fn executable(tree: &Path, e: &Entry, entry: &str) -> Result<bool, String> {
    if e.path == entry || e.mode & 0o111 != 0 || e.path.contains(".so") {
        return Ok(true);
    }
    let mut magic = [0; 4];
    match content::open_nofollow(&tree.join(&e.path))?.read_exact(&mut magic) {
        Ok(()) => Ok(&magic == b"\x7fELF"),
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(format!("{}: {err}", e.path)),
    }
}

pub fn pack(
    tree: &Path,
    manifest: &portcullis_toml::Manifest,
    inputs: Option<&Path>,
    entries: &mut Vec<Entry>,
) -> Result<(), String> {
    let mut text = match inputs {
        Some(p) => read(p)?,
        None => "atrium-components-v1\n".into(),
    };
    let supplied = parse(&text, entries)?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    let known: BTreeSet<_> = supplied
        .components
        .iter()
        .map(|c| c.path.as_str())
        .chain(supplied.incomplete.iter().map(String::as_str))
        .collect();
    for e in entries
        .iter()
        .filter(|e| e.kind == Kind::File && e.path != FILE)
    {
        if known.contains(e.path.as_str()) {
            continue;
        }
        let entry = e.path == manifest.entry();
        if !executable(tree, e, manifest.entry())? {
            continue;
        }
        if entry {
            text.push_str(&format!(
                "component\tapp:{}\t{}\t-\t{}\n",
                manifest.app.id, manifest.app.version, e.path
            ));
        }
        text.push_str(&format!("partial\t{}\n", e.path));
        if text.len() > LIMIT as usize {
            return Err("component inventory too large".into());
        }
    }
    if text.lines().count() > ROWS + 1 {
        return Err("too many component rows".into());
    }
    parse(&text, entries)?;
    let path = tree.join(FILE);
    if let Some(i) = entries.iter().position(|e| e.path == FILE) {
        if entries[i].kind != Kind::File {
            return Err(format!("{FILE} must be a regular file"));
        }
        entries.remove(i);
        fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    let mut out = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
        .map_err(|e| e.to_string())?;
    out.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    use std::os::unix::fs::PermissionsExt;
    out.set_permissions(fs::Permissions::from_mode(0o444))
        .map_err(|e| e.to_string())?;
    let (sha, size) = content::hash_file(&path)?;
    entries.push(Entry {
        kind: Kind::File,
        mode: 0o444,
        sha,
        size,
        path: FILE.into(),
        target: String::new(),
    });
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(())
}

pub fn verified(tree: &Path, entries: &[Entry], entry: &str) -> Result<Option<Inventory>, String> {
    let Some(e) = entries.iter().find(|e| e.path == FILE) else {
        return Ok(None);
    };
    if e.kind != Kind::File || e.size > LIMIT {
        return Err("invalid component inventory file".into());
    }
    let text = read(&tree.join(FILE))?;
    if content::digest_text(&text) != format!("sha256:{}", content::hex(&e.sha)) {
        return Err("component inventory differs from signed index".into());
    }
    let mut inventory = parse(&text, entries)?;
    let covered: BTreeSet<_> = inventory
        .components
        .iter()
        .map(|c| c.path.as_str())
        .chain(inventory.incomplete.iter().map(String::as_str))
        .collect();
    let mut missing = Vec::new();
    for e in entries
        .iter()
        .filter(|e| e.kind == Kind::File && e.path != FILE)
    {
        if !covered.contains(e.path.as_str()) && executable(tree, e, entry)? {
            missing.push(e.path.clone());
        }
    }
    inventory.incomplete.extend(missing);
    Ok(Some(inventory))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Detail {
    Component(Component),
    Runtime(crate::shared_runtime::Receipt),
    Partial { path: String },
    Base { path: String, sha256: String },
}

pub fn page(
    rec: &crate::installed::Record,
    offset: usize,
    expected: &str,
) -> Result<crate::proto::Response, String> {
    let revision = crate::revision::key(rec)?;
    if (!expected.is_empty() || offset != 0) && revision != expected {
        return Err("installed revision changed".into());
    }
    let inventory = rec.inventory.as_ref();
    let components = inventory
        .into_iter()
        .flat_map(|i| i.components.iter().cloned().map(Detail::Component));
    let partial = inventory.into_iter().flat_map(|i| {
        i.incomplete
            .iter()
            .map(|p| Detail::Partial { path: p.clone() })
    });
    let base = rec.base.iter().map(|(p, h)| Detail::Base {
        path: p.clone(),
        sha256: h.clone(),
    });
    let mut rows = Vec::new();
    let mut remaining = crate::proto::MAX_LINE - 512;
    let mut next = None;
    for row in components.chain(partial).chain(base).chain(rec.runtimes.iter().cloned().map(Detail::Runtime)).skip(offset) {
        let len = serde_json::to_vec(&row).map_err(|e| e.to_string())?.len() + 1;
        if len > remaining {
            next = Some(offset + rows.len());
            break;
        }
        rows.push(row);
        remaining -= len;
    }
    Ok(crate::proto::Response::Components {
        revision,
        available: inventory.is_some(),
        rows,
        next,
    })
}
