//! Default apps per link scheme (opening-links.md §4.4): the person's own
//! choices over the system's, in `/var/db/atrium/<user>/links.toml` next
//! to `opens.toml`. Installing an app changes nothing here; only
//! Monstrator's sheet and Curia change it, each on a press, through
//! portcullisd.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The system's first choices.
pub fn system_default(scheme: &str) -> Option<&'static str> {
    atrium_links::WEB.contains(&scheme).then_some(crate::opens::NAVIGATOR)
}

/// Schemes in Atrium's own app namespace (`org.atrium.passwords`) belong
/// to that one app: only the app whose id is the scheme, installed by the
/// system, takes them, so no other app is ever offered for them (a look-
/// alike "Passwords" can't be picked; passwords.md §12.3).
pub const RESERVED_PREFIX: &str = "org.atrium.";

/// Whether `app_id` (installed by the system or not) may take links of
/// `scheme`, beyond declaring it.
pub fn may_take_scheme(scheme: &str, app_id: &str, by_system: bool) -> bool {
    if scheme.get(..RESERVED_PREFIX.len()).is_some_and(|p| p.eq_ignore_ascii_case(RESERVED_PREFIX)) {
        return by_system && app_id == scheme;
    }
    true
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkDefaults {
    /// Scheme -> app id: what the person chose.
    #[serde(default)]
    pub chosen: BTreeMap<String, String>,
}

impl LinkDefaults {
    pub fn user_path(user: &str) -> PathBuf {
        PathBuf::from("/var/db/atrium").join(user).join("links.toml")
    }

    /// Missing file: no choices yet.
    pub fn load(path: &Path) -> io::Result<Self> {
        match fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, toml::to_string_pretty(self).map_err(io::Error::other)?)?;
        fs::rename(&tmp, path)
    }

    /// The app that takes `scheme`: the person's choice, else the system's,
    /// as long as it is installed and still declares it (`declares`).
    /// `None`: ask.
    pub fn app_for(&self, scheme: &str, declares: impl Fn(&str) -> bool) -> Option<String> {
        resolve_link_app(
            self.chosen.get(scheme).map(String::as_str),
            system_default(scheme),
            atrium_links::declarable(scheme).is_ok(),
            declares,
        )
    }

    /// Choose `app` for `scheme`; the caller checks the app declares it.
    pub fn choose(&mut self, scheme: &str, app: &str) -> Result<(), String> {
        atrium_links::declarable(scheme)?;
        self.chosen.insert(scheme.to_string(), app.to_string());
        Ok(())
    }
}

/// Pure link-default resolution without map lookup.
pub fn resolve_link_app(
    chosen: Option<&str>,
    system: Option<&str>,
    declarable_ok: bool,
    declares: impl Fn(&str) -> bool,
) -> Option<String> {
    if !declarable_ok {
        return None;
    }
    chosen
        .into_iter()
        .chain(system)
        .find(|a| declares(a))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    #[test]
    fn atrium_schemes_belong_to_their_system_app() {
        use super::may_take_scheme;
        assert!(may_take_scheme("org.atrium.passwords", "org.atrium.passwords", true));
        assert!(!may_take_scheme("org.atrium.passwords", "org.atrium.passwords", false), "not installed by the system");
        assert!(!may_take_scheme("org.atrium.passwords", "org.evil.passwords", true), "a second declarer");
        assert!(!may_take_scheme("ORG.ATRIUM.passwords", "org.evil.passwords", true));
        assert!(!may_take_scheme("org.atrium.passwordsx", "org.atrium.passwords", true));
        assert!(may_take_scheme("mailto", "org.example.mail", false));
    }

    use super::*;
    use crate::opens::NAVIGATOR;

    #[test]
    fn the_persons_choice_then_the_systems_then_ask() {
        let mut d = LinkDefaults::default();
        assert_eq!(d.app_for("https", |a| a == NAVIGATOR).as_deref(), Some(NAVIGATOR));
        assert_eq!(d.app_for("mailto", |_| true), None, "no system mail app: ask");
        d.choose("mailto", "org.example.mail").unwrap();
        assert_eq!(d.app_for("mailto", |a| a == "org.example.mail").as_deref(), Some("org.example.mail"));
        assert_eq!(d.app_for("mailto", |_| false), None, "removed: ask again");
        assert!(d.choose("javascript", "org.example.mail").is_err());
        assert!(d.choose("atrium-app", "org.example.mail").is_err());
        let p = std::env::temp_dir().join(format!("links-{}/links.toml", std::process::id()));
        d.save(&p).unwrap();
        assert_eq!(LinkDefaults::load(&p).unwrap(), d);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn app_for_refuses_never_taken_and_atrium_app_even_if_in_chosen() {
        let mut d = LinkDefaults::default();
        d.chosen.insert("javascript".into(), "org.evil.app".into());
        d.chosen.insert("file".into(), "org.evil.app".into());
        d.chosen.insert("atrium-app".into(), "org.evil.app".into());
        assert_eq!(d.app_for("javascript", |_| true), None);
        assert_eq!(d.app_for("file", |_| true), None);
        assert_eq!(d.app_for("atrium-app", |_| true), None);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(16)]
    fn verify_links_app_for_fail_closed() {
        let has_chosen: bool = kani::any();
        let has_system: bool = kani::any();
        let declarable_ok: bool = kani::any();
        let declares_chosen: bool = kani::any();
        let declares_sys: bool = kani::any();

        let chosen = if has_chosen { Some("org.user.app") } else { None };
        let system = if has_system { Some("org.sys.app") } else { None };
        let res = resolve_link_app(chosen, system, declarable_ok, |a| {
            if a == "org.user.app" { declares_chosen } else { declares_sys }
        });

        if !declarable_ok {
            assert!(res.is_none());
        } else if has_chosen && declares_chosen {
            assert_eq!(res.as_deref(), Some("org.user.app"));
        } else if has_system && declares_sys {
            assert_eq!(res.as_deref(), Some("org.sys.app"));
        } else {
            assert!(res.is_none());
        }
    }
}
