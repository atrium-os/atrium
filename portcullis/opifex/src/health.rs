//! Curia's person-scoped view of installed apps and verified advisories.
use crate::{
    advisory, catalogs, daemon::Daemon, installed::Record, proto::Response, revision,
    updates::Action,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AppStatus {
    pub id: String,
    pub version: String,
    pub publisher: String,
    pub source: String,
    pub last_check: u64,
    pub catalog_check: u64,
    pub notes: Vec<String>,
    pub update: Option<String>,
    pub attention: bool,
    pub rollback_warning: bool,
}

struct Feed {
    tag: String,
    state: advisory::Status,
}

struct Freshness {
    catalog: u64,
    advisories: u64,
    reason: Option<&'static str>,
}

fn findings<'a>(feeds: &'a [Feed], rec: &Record) -> Vec<&'a advisory::Notice> {
    let backports: std::collections::BTreeSet<_> = feeds
        .iter()
        .flat_map(|f| {
            f.state
                .snapshot
                .notices
                .iter()
                .filter(|s| {
                    !s.body.withdrawn
                        && s.body.owns_build(rec, &f.tag)
                        && s.body.fixed.contains(&rec.manifest_sha256)
                })
                .filter_map(|s| {
                    s.body
                        .addresses
                        .as_ref()
                        .map(|(issuer, id)| (issuer, id, &s.body.component))
                })
        })
        .collect();
    feeds
        .iter()
        .flat_map(|f| {
            f.state
                .snapshot
                .notices
                .iter()
                .filter(|s| s.body.matches(rec, &f.tag))
                .map(|s| &s.body)
        })
        .filter(|n| {
            n.component.starts_with("base:") || n.matches_runtime(rec)
                || !backports.contains(&(&n.issuer, &n.id, &n.component))
        })
        .collect()
}

impl Daemon {
    fn health_feeds(&self, uid: u32) -> Result<(Vec<Feed>, BTreeMap<String, Freshness>), String> {
        let cats = catalogs::all(&self.state);
        let mut feeds = Vec::new();
        let mut freshness = BTreeMap::new();
        let now = crate::daemon::now();
        for c in cats.iter().filter(|c| c.visible_to(uid)) {
            let local = c.client.local()?;
            let tag = c.tag(&local);
            let state = advisory::saved(&c.client.dir)?;
            let head = fs::read_to_string(c.client.dir.join(opifex_catalog::HEAD))
                .ok()
                .and_then(|s| opifex_catalog::Head::parse(&s).ok());
            let reason = if state.catalog_error {
                Some("Last catalog check failed")
            } else if state.catalog_success == 0 {
                Some("Catalog has never been checked")
            } else if head.is_none_or(|h| h.expires <= now)
                || !c.client.root().is_ok_and(|r| r.expires > now)
            {
                Some("Catalog metadata expired or unavailable")
            } else if !state.error.is_empty() {
                Some("Last security check failed")
            } else if state.snapshot.expires <= now {
                Some("Security information expired")
            } else {
                None
            };
            freshness.insert(
                tag.clone(),
                Freshness {
                    catalog: state.catalog_success,
                    advisories: state.last_success,
                    reason,
                },
            );
            feeds.push(Feed { tag, state });
        }
        Ok((feeds, freshness))
    }

    pub(crate) fn rollback_risks(&self, rec: &Record) -> Result<Vec<String>, String> {
        let (feeds, _) = self.health_feeds(0)?;
        Ok(findings(&feeds, rec)
            .into_iter()
            .map(|n| format!("{} ({})", n.id, n.component))
            .collect())
    }

    pub fn app_health(&self, uid: u32, after: &str) -> Result<Response, String> {
        let (feeds, freshness) = self.health_feeds(uid)?;
        let mut apps = self.visible_apps(uid)?;
        let pending: BTreeMap<_, _> = self
            .updates_for(&apps, &catalogs::all(&self.state), self.person_for(uid)?)?
            .into_iter()
            .map(|p| (p.id.clone(), p))
            .collect();
        let mounts = portcullis_mounts::sys::mounts();
        apps.sort_by(|a, b| a.id.cmp(&b.id));
        let mut rows = Vec::new();
        for rec in apps
            .iter()
            .filter(|r| r.kind == "app" && r.id.as_str() > after)
        {
            let mut row = AppStatus {
                id: rec.id.clone(),
                version: rec.version.clone(),
                source: rec.source.clone(),
                publisher: rec.publisher.clone(),
                ..Default::default()
            };
            match freshness.get(&rec.source) {
                Some(info) => {
                    row.last_check = info.advisories;
                    row.catalog_check = info.catalog;
                    if let Some(reason) = info.reason {
                        row.notes
                            .push(format!("Information out of date · {reason}"));
                    }
                }
                None if rec.source == "side-load" => row.notes.push("Manual updates".into()),
                None => row.notes.push("Update source removed".into()),
            }
            if freshness.values().any(|f| f.reason.is_some()) {
                row.notes.push("Advisory coverage incomplete".into());
            }
            match &rec.inventory {
                None => row.notes.push("Component information unavailable".into()),
                Some(i) if !i.incomplete.is_empty() => {
                    row.notes.push("Partial component information".into())
                }
                _ => (),
            }
            let current = findings(&feeds, rec);
            let tree = self.root.join("apps").join(&rec.id);
            let mut unknown = mounts.is_none();
            let mut reopen = false;
            let revision = revision::key(rec)?;
            for mount in mounts
                .iter()
                .flatten()
                .filter(|m| m.kind == Path::new("nullfs") && m.from == tree)
            {
                let mounted = portcullis_mounts::mounted_revision(mount);
                if mounted.as_ref() == Some(&revision) {
                    continue;
                }
                let held = mounted.and_then(|k| revision::lookup(&self.state, &k).ok());
                match held {
                    Some(held) if held.id == rec.id => {
                        reopen |= findings(&feeds, &held).iter().any(|n| !current.contains(n));
                    }
                    _ => unknown = true,
                }
            }
            if reopen {
                row.notes
                    .push("Reopen to finish the security update".into());
            }
            if unknown {
                row.notes.push("Running revision unknown".into());
            }
            let known_current = row.notes.is_empty() && current.is_empty();
            let previous = crate::app::state(&self.root).join("prev").join(&rec.id);
            if let Some(prev) = revision::at(&previous, &self.state)? {
                row.rollback_warning = !findings(&feeds, &prev).is_empty();
                if row.rollback_warning {
                    row.notes
                        .push("Rolling back would restore an affected component".into());
                }
            }
            // Only promise a fix when the publisher attested this exact offered build.
            let runtime = if pending.get(&rec.id).is_some_and(|p| p.action != Action::Refused) && !rec.runtimes.is_empty() {
                self.runtime_only(&rec.id,uid)?
            } else { None };
            let candidate = pending
                .get(&rec.id)
                .filter(|p| p.action != Action::Refused && runtime.is_none())
                .and_then(|_| self.find(&rec.id, uid).ok())
                .map(|(_, _, r)| {
                    let mut offered = rec.clone();
                    offered.manifest_sha256 = opifex_catalog::hex(
                        &<sha2::Sha256 as sha2::Digest>::digest(r.manifest.as_bytes()),
                    );
                    offered
                });
            for n in current.iter().take(16) {
                let next = if n.component.starts_with("base:") {
                    "Requires a base update"
                } else if runtime.as_ref().is_some_and(|u| u.updates_affected_runtime(n)) {
                    "Shared runtime update available"
                } else if candidate
                    .as_ref()
                    .is_some_and(|r| !findings(&feeds, r).contains(n))
                {
                    "Publisher fix available"
                } else {
                    "Waiting for the publisher"
                };
                row.notes
                    .push(format!("{} · {} · {next}", n.id, n.component));
            }
            if current.len() > 16 {
                row.notes
                    .push(format!("{} additional findings", current.len() - 16));
            }
            if let Some(p) = pending.get(&rec.id) {
                if p.action == Action::Refused {
                    row.notes.push(p.why.clone());
                } else {
                    row.update = Some(p.to.clone());
                }
            }
            row.attention = reopen || !current.is_empty() || row.update.is_some();
            if known_current && !pending.contains_key(&rec.id) {
                row.notes.push("Updated".into());
            }
            rows.push(row);
            if rows.len() == 16 {
                break;
            }
        }
        Ok(Response::AppUpdates { rows })
    }
}
