//! Curia Game Mode settings guest probe (`curia::game_mode`).
//!
//! Saves real `/var/db/atrium/<owner>/game-mode.toml` and synchronizes
//! `forum.toml` (`game_mode_auto_detect`, `game_mode_hud`, `[game_mode_apps]`),
//! preserving pre-existing `spaces`, `names`, and `[assign]` keys.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use curia::game_mode::{
    load_state_from, save_state_to, AppGameModePolicy, GameModePage, NotificationRule,
};

fn build_baseline_page(perf_hud: bool) -> GameModePage {
    let mut page = GameModePage::new();
    page.auto_activate = true;
    page.background_io_shaping = true;
    page.background_net_shaping = true;
    page.performance_hud = perf_hud;

    page.sync_apps(&[
        ("org.atrium.game".into(), "Atrium Game".into()),
        ("org.atrium.voice".into(), "Voice".into()),
        ("org.atrium.chat".into(), "Chat".into()),
        ("org.atrium.navigator".into(), "Navigator".into()),
    ]);

    page.confirm_hint_consent("org.atrium.game", "Atrium Game");
    page.set_app_policy("org.atrium.game", "Atrium Game", AppGameModePolicy::Always);
    page.toggle_keep_responsive("org.atrium.voice", "Voice");

    if let Some(r) = page
        .notification_rules
        .iter_mut()
        .find(|r| r.app_id == "org.atrium.chat")
    {
        r.allowed = true;
        r.chime_only = true;
    } else {
        page.notification_rules.push(NotificationRule {
            app_id: "org.atrium.chat".into(),
            label: "Chat".into(),
            is_system_default: false,
            allowed: true,
            chime_only: true,
        });
    }
    if let Some(r) = page
        .notification_rules
        .iter_mut()
        .find(|r| r.app_id == "org.atrium.navigator")
    {
        r.allowed = false;
        r.chime_only = false;
    }
    page
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    let mut mode = "--init";
    let mut hud_flag = true;
    let mut state_path: Option<PathBuf> = None;
    let mut forum_path: Option<PathBuf> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--init" => {
                mode = "--init";
                i += 1;
            }
            "--set-hud" => {
                mode = "--set-hud";
                let Some(v) = args.get(i + 1) else {
                    eprintln!("--set-hud requires true|false");
                    return ExitCode::from(2);
                };
                hud_flag = match v.as_str() {
                    "true" | "1" => true,
                    "false" | "0" => false,
                    other => {
                        eprintln!("invalid --set-hud value: {other}");
                        return ExitCode::from(2);
                    }
                };
                i += 2;
            }
            "--state" => {
                let Some(p) = args.get(i + 1) else {
                    eprintln!("--state requires a path");
                    return ExitCode::from(2);
                };
                state_path = Some(PathBuf::from(p));
                i += 2;
            }
            "--forum" => {
                let Some(p) = args.get(i + 1) else {
                    eprintln!("--forum requires a path");
                    return ExitCode::from(2);
                };
                forum_path = Some(PathBuf::from(p));
                i += 2;
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let state = state_path.unwrap_or_else(curia::game_mode::state_path);
    let forum = forum_path.unwrap_or_else(curia::game_mode::forum_config_path);

    let page = match mode {
        "--init" => build_baseline_page(true),
        "--set-hud" => {
            let mut p = match load_state_from(&state) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("curia load_state_from {}: {e}", state.display());
                    return ExitCode::from(1);
                }
            };
            p.performance_hud = hud_flag;
            p
        }
        _ => unreachable!(),
    };

    if let Err(e) = save_state_to(&page, &state, Some(&forum)) {
        eprintln!("curia save_state_to failed: {e}");
        return ExitCode::from(1);
    }

    let reloaded = match load_state_from(&state) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("curia load_state_from verify failed: {e}");
            return ExitCode::from(1);
        }
    };
    let forum_text = match fs::read_to_string(&forum) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("curia read forum.toml verify failed: {e}");
            return ExitCode::from(1);
        }
    };

    let has_voice_kr = reloaded
        .apps
        .get("org.atrium.voice")
        .is_some_and(|a| a.keep_responsive);
    let has_calls_visual = reloaded
        .notification_rules
        .iter()
        .any(|r| r.app_id == "org.atrium.calls" && r.allowed && !r.chime_only);
    let has_chat_chime = reloaded
        .notification_rules
        .iter()
        .any(|r| r.app_id == "org.atrium.chat" && r.allowed && r.chime_only);
    let has_auto = forum_text.contains("game_mode_auto_detect = true");
    let expected_hud = format!("game_mode_hud = {}", page.performance_hud);
    let has_hud = forum_text.contains(&expected_hud);

    if !has_voice_kr || !has_calls_visual || !has_chat_chime || !has_auto || !has_hud {
        eprintln!(
            "curia verification mismatch: voice_kr={has_voice_kr} calls={has_calls_visual} chat_chime={has_chat_chime} auto={has_auto} hud={has_hud}"
        );
        return ExitCode::from(1);
    }

    println!(
        "CURIA_OK state={} forum={} hud={} auto_activate={} voice_keep_responsive={}",
        state.display(),
        forum.display(),
        reloaded.performance_hud,
        reloaded.auto_activate,
        has_voice_kr
    );
    ExitCode::SUCCESS
}
