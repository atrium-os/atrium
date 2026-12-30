//! The role catalogue (limen.md §2.0).

/// What frescod does with a slot (limen.md §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SlotKind {
    /// Pinned and clipped to the parent.
    Plain,
    /// As `Plain`, right below the parent: a scene asked for by
    /// `REQUEST_SCENE_UNDER`.
    Under,
    /// Pinned, plus the visibility record, `FILL` presses and the frame
    /// (arca-autofill.md §4).
    Credential,
    /// Live code in a page (navigator-ui.md §6.3): frescod's frame and
    /// origin tag, no input while anything overlaps it.
    Island,
    /// A system dialog over the parent (scrinium.md §4.4): frescod places
    /// it, `w` x `h`, centred near the parent's top whatever rect the
    /// parent asked for, dims the parent and keeps its input from it, and
    /// frames it with a tag the parent can't draw over.
    Sheet { w: u16, h: u16 },
    /// The document of Navigator’s registered Mail sign-in sheet.
    SignInPage,
    /// A Scrinium picker inside the trusted Arca provisioning sheet.
    SmimePicker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    /// A system service, by registry app id. Never chosen, never registered for.
    System(&'static str),
    /// A fixed system bundle launched afresh for each embed.
    Worker(&'static str),
    /// Apps whose manifest declares the role; the user's default.
    User,
    /// The app the person chose for this parent in the share sheet, just
    /// now (share-sheet.md §3): no default, nothing else.
    Chosen,
    /// The app the parent names, in its persona (`REQUEST_APP_SETTINGS`,
    /// curia.md §15): only Curia, and only an app whose installed manifest
    /// implements the role. Never from a plain `REQUEST`.
    Named,
    /// The app the parent names among those whose installed manifest
    /// implements the role for the parent's person: Artifex's plugins
    /// (dev-tools.md §3.8, D29), several at once. Only through
    /// `REQUEST_PLUGIN`.
    Plugin,
    /// One signed app, launched afresh for each embed by limend, as that
    /// app's own uid in the **parent's** person and persona
    /// (`ExecRoleProvider`, contacts.md §14). Never registered for: limend
    /// knows it by the channel it launched, never by uid, since that app's
    /// console runs code as the same uid.
    Pinned(&'static str),
}

#[derive(Debug, Clone, Copy)]
pub struct Role {
    pub name: &'static str,
    pub provider: Provider,
    pub slot: SlotKind,
    /// The parent may pass one descriptor with a message (limen.md §2.2):
    /// a read-only file or pipe, checked and narrowed by limend.
    pub takes_fd: bool,
    /// The child may pass one descriptor back with a message (`EMIT_FD`):
    /// a regular file, read-only or read-write, checked and narrowed by
    /// limend. The picker's picked file (limen.md §2.3); a doc-viewer's
    /// printed PDF.
    pub returns_fd: bool,
}

pub const ARCA: &str = "org.atrium.arca";
pub const VESTIBULUM: &str = "org.atrium.vestibulum";
/// The Navigator's engine jail host (legacy-web tier 4): a page's live
/// islands.
pub const NAVIGATOR_ENGINE: &str = "org.atrium.navigator.engine";
/// The Ludus scene worker (ludus.md §5): draws a game's 3D scene in a jail
/// of its own, from edits it takes on a private channel.
pub const LUDUS_WORKER: &str = "org.atrium.ludus.worker";
/// Scrinium, the file manager, which also serves the system picker
/// (scrinium.md §4): it holds the user's sticks and hands out one pick.
pub const SCRINIUM: &str = "org.atrium.scrinium";
/// The share sheet (share-sheet.md), running as `_share`: lists the
/// targets for an item and hands the person's choice to limend.
pub const SHARE: &str = "org.atrium.share";

/// How long the person's choice in the share sheet waits for the parent's
/// `share-target` request.
pub const CHOICE_MS: u64 = 30_000;
/// Curia, the Settings app: the only parent of an `app-settings` pane.
pub const CURIA: &str = "org.atrium.curia";
/// Prelum's print sheet (printing.md §5): prelum-sheet, as `_prelum-sheet`.
pub const PRELUM: &str = "org.atrium.prelum";
pub const CONTACTS: &str = "org.atrium.contacts";
/// The contact picker opens only on a press routed to the parent's window
/// this recently, and spends it (contacts.md §14).
pub const CONTACT_PRESS_MS: u32 = 2000;

pub const ROLES: &[Role] = &[
    #[cfg(feature = "legacy-smime-integration")]
    Role { name: "smime-legacy-read", provider: Provider::System(ARCA), slot: SlotKind::Sheet { w: 620, h: 350 }, takes_fd: false, returns_fd: false },
    Role { name: "smime-provision", provider: Provider::System(ARCA), slot: SlotKind::Sheet { w: 680, h: 520 }, takes_fd: false, returns_fd: false },
    Role { name: "credential", provider: Provider::System(ARCA), slot: SlotKind::Credential, takes_fd: false, returns_fd: false },
    Role { name: "sign-in", provider: Provider::System(VESTIBULUM), slot: SlotKind::Credential, takes_fd: false, returns_fd: false },
    // Returns a descriptor: a printed page's PDF (`Printed`).
    Role { name: "doc-viewer", provider: Provider::User, slot: SlotKind::Plain, takes_fd: true, returns_fd: true },
    Role { name: "picker", provider: Provider::System(SCRINIUM), slot: SlotKind::Sheet { w: 640, h: 440 }, takes_fd: true, returns_fd: true },
    Role { name: "share", provider: Provider::System(SHARE), slot: SlotKind::Sheet { w: 480, h: 400 }, takes_fd: false, returns_fd: false },
    Role { name: "share-target", provider: Provider::Chosen, slot: SlotKind::Sheet { w: 560, h: 440 }, takes_fd: true, returns_fd: false },
    Role { name: "media-player", provider: Provider::User, slot: SlotKind::Plain, takes_fd: true, returns_fd: false },
    Role { name: "pdf-viewer", provider: Provider::User, slot: SlotKind::Plain, takes_fd: true, returns_fd: false },
    Role { name: "pdf-sanitizer", provider: Provider::Worker("org.atrium.folium.sanitizer"), slot: SlotKind::Plain, takes_fd: true, returns_fd: true },
    Role { name: "payment", provider: Provider::User, slot: SlotKind::Credential, takes_fd: false, returns_fd: false },
    Role { name: "navigator-inbox-page", provider: Provider::Worker("org.atrium.navigator.inbox-page"), slot: SlotKind::Island, takes_fd: true, returns_fd: false },
    Role { name: "vpn-sign-in-page", provider: Provider::Worker("org.atrium.navigator.mail-page"), slot: SlotKind::Plain, takes_fd: true, returns_fd: false },
    Role { name: "mail-sign-in-page", provider: Provider::Worker("org.atrium.navigator.mail-page"), slot: SlotKind::SignInPage, takes_fd: true, returns_fd: false },
    Role { name: "mail-sign-in", provider: Provider::System("org.atrium.navigator"), slot: SlotKind::Sheet { w: 720, h: 540 }, takes_fd: false, returns_fd: false },
    Role { name: "web-island", provider: Provider::Worker(NAVIGATOR_ENGINE), slot: SlotKind::Island, takes_fd: false, returns_fd: false },
    // A game's 3D scene (ludus.md §9): the fixed worker, with a private
    // channel between it and the parent that limend makes and never reads.
    Role { name: "scene", provider: Provider::Worker(LUDUS_WORKER), slot: SlotKind::Plain, takes_fd: false, returns_fd: false },
    Role { name: "map", provider: Provider::User, slot: SlotKind::Plain, takes_fd: false, returns_fd: false },
    Role { name: "editor-extension", provider: Provider::Plugin, slot: SlotKind::Plain, takes_fd: false, returns_fd: false },
    // The PDF comes with Print; Save as PDF goes back read-only.
    // An app's own settings, inside Curia's Apps page (curia.md §15).
    Role { name: "app-settings", provider: Provider::Named, slot: SlotKind::Plain, takes_fd: false, returns_fd: false },
    // The person's contacts, drawn by Contacts for the parent's persona
    // (contacts.md §14): only what is picked or committed reaches the parent.
    Role { name: "contact-picker", provider: Provider::Pinned(CONTACTS), slot: SlotKind::Sheet { w: 560, h: 480 }, takes_fd: false, returns_fd: false },
    Role { name: "contact-field", provider: Provider::Pinned(CONTACTS), slot: SlotKind::Plain, takes_fd: false, returns_fd: false },
    Role { name: "print", provider: Provider::System(PRELUM), slot: SlotKind::Sheet { w: 760, h: 540 }, takes_fd: true, returns_fd: true },
];

/// Roles whose child is told the parent's persona (`ParentPersona`,
/// personas.md §4.1): the picker shows only that persona's folders.
pub const PERSONA_ROLES: &[&str] = &["picker"];

/// Roles whose children may play sound as their parent (lyra-v1.md §4):
/// limend asks choragusd for an attribution ticket for each embed.
pub const AUDIO_ROLES: &[&str] = &["media-player"];

/// Roles whose child may go picture-in-picture (atrium-player-pip-keys.md
/// §3): its window leaves the slot for Forum's `pip` layer.
pub const PIP_ROLES: &[&str] = &["media-player"];
/// A PiP request needs a press routed to the child's or the parent's
/// window within this long (§3.1 step 3).
pub const PIP_GESTURE_MS: u32 = 1000;
/// `SPEND_PRESS`: an island's parent acts for the island (a live page's
/// new window, navigator-islands.md I6.8) only on a press routed to the
/// island's window within this long, each press once.
pub const ISLAND_PRESS_MS: u32 = 2000;

pub fn role(name: &str) -> Option<&'static Role> {
    ROLES.iter().find(|r| r.name == name)
}

impl Role {
    /// The slot it gets, below the parent's window if `under`. The parent
    /// draws over what is below it, so nothing a person must be able to
    /// trust may be there: only a game's own scene goes under, and `None`
    /// is every other role's answer.
    pub fn slot_for(&self, under: bool) -> Option<SlotKind> {
        match (under, self.name) {
            (false, _) => Some(self.slot),
            (true, "scene") => Some(SlotKind::Under),
            (true, _) => None,
        }
    }
}

/// Limits (limen.md §7).
pub const MAX_EMBEDS_PER_PARENT: usize = 16;
/// Plugins listed to a parent (`LIST_PLUGINS`).
pub const MAX_PLUGINS: usize = 64;
/// A plugin's memory limit and CPU share (dev-tools.md §3.8): portcullisd
/// applies them, and refuses to start one where it can't.
pub const PLUGIN_MEMORY_MB: u64 = 256;
pub const PLUGIN_CPU_PCT: u32 = 50;
pub const MAX_MESSAGE: usize = 64 * 1024;
pub const MAX_MESSAGES_PER_SEC: u32 = 256;
/// A window opens print sheets freely this many times a minute, then one
/// each [`PRINT_SLOWED`] (printing.md §5.2).
pub const PRINT_FREE: usize = 3;
pub const PRINT_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
pub const PRINT_SLOWED: std::time::Duration = std::time::Duration::from_secs(2);
/// How long a child has between `Detaching` and the end of its jail.
pub const DETACH_GRACE_MS: u64 = 500;

#[cfg(test)]
mod tests {
    /// portcullisd knows the pinned roles by name (so implementing one
    /// never lets an app be started with its whole manifest); the two lists
    /// are one.
    #[test]
    fn portcullisd_knows_every_pinned_role() {
        let pinned: Vec<&str> = super::ROLES.iter().filter(|r| matches!(r.provider, super::Provider::Pinned(_))).map(|r| r.name).collect();
        assert_eq!(pinned, portcullis_ipc::PINNED_ROLES);
    }

    #[test]
    fn nothing_but_a_games_scene_goes_under_its_parent() {
        for role in super::ROLES {
            assert_eq!(role.slot_for(false), Some(role.slot));
            let scene = matches!(role.provider, super::Provider::Worker(super::LUDUS_WORKER));
            assert_eq!(role.slot_for(true), scene.then_some(super::SlotKind::Under), "{}", role.name);
        }
    }
}
