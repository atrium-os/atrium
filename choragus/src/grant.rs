//! The audio capability grant store (§9).
//!
//! Maps an app's identity (its manifest app-id) to the audio capabilities it
//! holds. In production this file is populated by **Portcullis** from each app's
//! manifest plus the user's approval at the grant surface; choragusd only *reads*
//! it and enforces. (Replacing the earlier global `{audio}` stub: grants are now
//! per-app and data-driven; the only remaining gap is that a real deployment
//! has Portcullis write this, gated by user consent.)
//!
//! Format — one app per line, `#` comments and blanks ignored:
//! ```text
//!   org.atrium.player     audio
//!   org.atrium.recorder   audio,audio_monitor
//!   org.atrium.meet       audio,microphone
//! ```

use crate::app::{CAP_AUDIO, CAP_CONTROL, CAP_DEVICE, CAP_MEDIA, CAP_MICROPHONE, CAP_MONITOR};
use std::collections::HashMap;

/// app-id → granted capability bits.
#[derive(Default)]
pub struct GrantStore {
    map: HashMap<String, u8>,
}

fn cap_bit(word: &str) -> Option<u8> {
    Some(match word.trim() {
        "audio" => CAP_AUDIO,
        "microphone" | "mic" => CAP_MICROPHONE,
        "audio_monitor" | "monitor" => CAP_MONITOR,
        "audio_control" | "audio-control" => CAP_CONTROL,
        "media_control" | "media-control" => CAP_MEDIA,
        "audio_device" | "audio-device" => CAP_DEVICE,
        "" => return Some(0),
        _ => return None,
    })
}

fn bits_of(c: &portcullis_toml::Capabilities) -> u8 {
    [
        (c.audio, CAP_AUDIO),
        (c.microphone, CAP_MICROPHONE),
        (c.audio_monitor, CAP_MONITOR),
        (c.audio_control, CAP_CONTROL),
        (c.media_control, CAP_MEDIA),
        (c.audio_device, CAP_DEVICE),
    ].into_iter().filter(|(on, _)| *on == Some(true)).fold(0, |bits, (_, bit)| bits | bit)
}

impl GrantStore {
    /// Parse the store from text (the file's contents).
    pub fn parse(text: &str) -> GrantStore {
        let mut map = HashMap::new();
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let mut it = line.split_whitespace();
            let Some(app) = it.next() else { continue };
            let mut bits = 0u8;
            if let Some(caps) = it.next() {
                for w in caps.split(',') {
                    bits |= cap_bit(w).unwrap_or(0);
                }
            }
            map.insert(app.to_string(), bits);
        }
        GrantStore { map }
    }

    pub fn load(path: &str) -> std::io::Result<GrantStore> {
        Ok(GrantStore::parse(&std::fs::read_to_string(path)?))
    }

    /// The capability bits granted to `app_id` (0 = nothing / unknown app).
    pub fn granted(&self, app_id: &str) -> u8 {
        self.map.get(app_id).copied().unwrap_or(0)
    }

    /// Build the store from a **real Portcullis** per-user policy — the grant
    /// portcullisd writes after the user approves a manifest. Each app's approved
    /// audio capabilities map to Choragus's bits, so what Choragus enforces IS
    /// the platform's grant (not a hand-written file). This is the integration
    /// that closes the grant fiction.
    pub fn from_portcullis(policy: &portcullis_policy::Policy) -> GrantStore {
        let mut map = HashMap::new();
        for (app_id, grant) in &policy.grants {
            map.insert(app_id.clone(), bits_of(&grant.capabilities));
        }
        GrantStore { map }
    }

    /// What the session component `app_id` has: its manifest's, in the
    /// system's own `dir`. One that can't be read has nothing, and says why.
    pub fn of_component(dir: &str, app_id: &str) -> u8 {
        if app_id.is_empty() || app_id.contains(['/', '\0']) || app_id.starts_with('.') {
            return 0;
        }
        let path = format!("{dir}/{app_id}/atrium.toml");
        match std::fs::read_to_string(&path).map_err(|e| e.to_string())
            .and_then(|t| portcullis_toml::Manifest::from_str(&t).map_err(|e| e.to_string())) {
            Ok(m) => bits_of(&m.capabilities),
            Err(e) => {
                eprintln!("choragusd: can't read {path} ({e}); {app_id} gets no sound");
                0
            }
        }
    }

    /// Load the Portcullis grant store for `user` from
    /// `<base>/<user>/policy.toml` (portcullisd's per-user layout). Unknown user
    /// or no file → an empty store (default-deny). A file that is there but
    /// can't be read or parsed denies too, and says why: a silent deny reads
    /// like "no grant" and hides a wrong mode or a broken file.
    pub fn load_portcullis(base: &str, user: &str) -> GrantStore {
        let path = format!("{base}/{user}/policy.toml");
        match portcullis_policy::Policy::load(std::path::Path::new(&path)) {
            Ok(p) => GrantStore::from_portcullis(&p),
            Err(e) => {
                eprintln!("choragusd: can't read {path} ({e}); that person's apps get no sound");
                GrantStore::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STORE: &str = "
        # demo grants
        org.atrium.player    audio
        org.atrium.recorder  audio,audio_monitor
        org.atrium.meet      audio,microphone
    ";

    #[test]
    fn parses_per_app_grants() {
        let g = GrantStore::parse(STORE);
        assert_eq!(g.granted("org.atrium.player"), CAP_AUDIO);
        assert_eq!(g.granted("org.atrium.recorder"), CAP_AUDIO | CAP_MONITOR);
        assert_eq!(g.granted("org.atrium.meet"), CAP_AUDIO | CAP_MICROPHONE);
    }

    #[test]
    fn a_policy_that_cant_be_read_denies() {
        let t = std::env::temp_dir().join(format!("choragus-grant-{}", std::process::id()));
        std::fs::create_dir_all(t.join("alice")).unwrap();
        std::fs::write(t.join("alice/policy.toml"), "this is [not toml").unwrap();
        let base = t.to_str().unwrap();
        assert_eq!(GrantStore::load_portcullis(base, "alice").granted("org.atrium.music"), 0);
        assert_eq!(GrantStore::load_portcullis(base, "nobody").granted("org.atrium.music"), 0);
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn a_session_component_has_what_its_manifest_says() {
        let t = std::env::temp_dir().join(format!("choragus-component-{}", std::process::id()));
        let shipped = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for id in ["forum-shelf", "forum-bar", "forum-dock"] {
            let d = t.join(format!("org.atrium.{id}"));
            std::fs::create_dir_all(&d).unwrap();
            std::fs::copy(shipped.join(id).join("atrium.toml"), d.join("atrium.toml")).unwrap();
        }
        let of = |id: &str| GrantStore::of_component(t.to_str().unwrap(), id);
        assert_eq!(of("org.atrium.forum-shelf"), CAP_AUDIO);
        assert_eq!(of("org.atrium.forum-bar") & (CAP_CONTROL | CAP_MEDIA), CAP_CONTROL | CAP_MEDIA);
        assert_eq!(of("org.atrium.forum-dock"), 0);
        for none in ["org.atrium.missing", "", "../org.atrium.forum-shelf", ".."] {
            assert_eq!(of(none), 0, "{none}");
        }
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn unknown_app_gets_nothing() {
        let g = GrantStore::parse(STORE);
        assert_eq!(g.granted("org.evil.spyware"), 0, "default-deny for unlisted apps");
    }

    #[test]
    fn comments_and_blanks_ignored() {
        let g = GrantStore::parse("# just a comment\n\n   \n");
        assert_eq!(g.granted("anything"), 0);
    }
}
