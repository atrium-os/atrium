//! Who a picture of the screen may go to (screenshot.md §3.2,
//! `DeliverPicture`). Only forum-wm sends them, after the person pressed
//! Take; portcullisd checks the route here and the descriptor itself, then
//! puts it on that app's document channel as [`MIME`].

use portcullis_peer::AppRegistry;

/// The type a picture arrives as. No app declares it and Atrium opens
/// nothing else as it: it reaches an app only by this path.
pub const MIME: &str = "image/x-atrium-bgra";
/// forum-wm's session component id: the one sender.
pub const FORUM_WM: &str = "org.atrium.forum-wm";
/// Where a Print Screen picture goes.
pub const SCREENSHOT: &str = "org.atrium.screenshot";
/// The most pixels in one picture (as frescod's bound).
pub const MAX_PIXELS: u64 = 1 << 25;

/// Who a picture goes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub owner: String,
    pub app: String,
    pub persona: Option<String>,
}

/// The route for a picture from `caller` to app `app` in `persona` (`None`:
/// Personal): the instance with uid `instance`, which must still be that
/// app in that persona, or with `None` the person's Screenshot in that
/// persona (started if it isn't running; a delivery queued for an app
/// that went away starts a new instance of it the same way).
/// `declares(app)` says whether the app's installed manifest asks for
/// `screen-capture`: an app's answer to its own ask needs it. The person's
/// own pictures go to Screenshot, which holds no such grant (it would also
/// let it ask); `system(app)` says whether the installer put that very
/// manifest there (a system grant whose hash matches it), since its id
/// alone is no proof.
pub fn route(registry: &AppRegistry, caller: u32, instance: Option<u32>, app: &str, persona: Option<&str>, declares: &dyn Fn(&str) -> bool, system: &dyn Fn(&str) -> bool) -> Result<Route, String> {
    if !registry.is_session(caller) || registry.resolve(caller).map(|(_, a)| a) != Some(FORUM_WM) {
        return Err(format!("cap.picture.denied: only {FORUM_WM} hands over pictures of the screen"));
    }
    let Some((owner, _)) = registry.resolve(caller) else {
        return Err("forum-wm is not in the launch registry".into());
    };
    if persona.is_some_and(|p| !portcullis_peer::valid_persona(p)) {
        return Err("not a persona's name".into());
    }
    match instance {
        None if app != SCREENSHOT => return Err(format!("only {SCREENSHOT} takes the person's own pictures")),
        None => {}
        Some(uid) => {
            let Some((o, a)) = registry.resolve(uid) else {
                return Err(format!("uid {uid} is not a running app"));
            };
            if o != owner {
                return Err(format!("uid {uid} runs for someone else"));
            }
            if registry.is_session(uid) {
                return Err(format!("{a} is part of the session, not an app"));
            }
            if a != app || registry.persona(uid).flatten() != persona {
                return Err(format!("uid {uid} is no longer {app} in that persona"));
            }
        }
    }
    let (app, persona) = (app.to_string(), persona.map(String::from));
    if instance.is_some() && !declares(&app) {
        return Err(format!("{app} doesn't ask for pictures of the screen"));
    }
    if instance.is_none() && !system(&app) {
        return Err(format!("{app} wasn't installed with the system"));
    }
    Ok(Route { owner: owner.to_string(), app, persona })
}

/// The type line for a `width` x `height` picture, or why not.
pub fn mime(width: u32, height: u32) -> Result<String, String> {
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(format!("a {width} x {height} picture"));
    }
    Ok(format!("{MIME}; width={width}; height={height}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reg() -> AppRegistry {
        AppRegistry::parse(
            "50001 alice org.atrium.forum-wm session\n\
             50002 alice org.example.mail persona=work\n\
             50003 bob org.example.mail\n\
             50004 alice org.atrium.forum-bar session\n\
             50005 alice org.example.paint\n\
             50006 alice org.atrium.forum-wm\n",
        )
    }

    #[test]
    fn only_forum_wm_hands_pictures_to_its_person_s_apps() {
        let r = reg();
        let yes = |_: &str| true;
        let mail = "org.example.mail";
        assert_eq!(
            route(&r, 50001, Some(50002), mail, Some("work"), &yes, &yes),
            Ok(Route { owner: "alice".into(), app: mail.into(), persona: Some("work".into()) })
        );
        assert!(route(&r, 50001, Some(50002), mail, None, &yes, &yes).is_err(), "the uid is Work's, not Personal's");
        assert!(route(&r, 50001, Some(50002), "org.example.paint", Some("work"), &yes, &yes).is_err(), "the uid is another app now");
        assert_eq!(route(&r, 50001, None, SCREENSHOT, Some("work"), &yes, &yes).map(|r| r.persona), Ok(Some("work".into())), "Screenshot in the screen's persona");
        assert!(route(&r, 50001, None, mail, None, &yes, &yes).is_err(), "only Screenshot without an instance");
        assert!(route(&r, 50001, None, SCREENSHOT, Some("../x"), &yes, &yes).is_err());
        assert!(route(&r, 50004, Some(50002), mail, Some("work"), &yes, &yes).is_err(), "the bar is not forum-wm");
        assert!(route(&r, 50006, Some(50002), mail, Some("work"), &yes, &yes).is_err(), "an app installed under forum-wm's id is not it");
        assert!(route(&r, 50002, Some(50005), "org.example.paint", None, &yes, &yes).is_err(), "an app can't send one");
        assert!(route(&r, 50001, Some(50003), mail, None, &yes, &yes).is_err(), "never another person's app");
        assert!(route(&r, 50001, Some(50004), "org.atrium.forum-bar", None, &yes, &yes).is_err(), "not to a session part");
        assert!(route(&r, 50001, Some(59999), mail, None, &yes, &yes).is_err(), "not to no one");
        assert!(route(&r, 50001, Some(50005), "org.example.paint", None, &|a| a != "org.example.paint", &yes).is_err(), "only an app that asks for them");
        assert!(route(&r, 50001, None, SCREENSHOT, None, &|_| false, &yes).is_ok(), "Screenshot holds no grant to ask");
        assert!(route(&r, 50001, None, SCREENSHOT, None, &yes, &|_| false).is_err(), "a Screenshot the installer didn't put there gets nothing");
    }

    #[test]
    fn the_type_carries_bounded_sizes_and_nothing_else_opens_it() {
        assert_eq!(mime(1280, 800).as_deref(), Ok("image/x-atrium-bgra; width=1280; height=800"));
        assert!(mime(0, 10).is_err() && mime(1 << 13, (1 << 12) + 1).is_err());
        assert!(atrium_types::by_mime(MIME).is_none(), "no opener knows the type");
    }
}
