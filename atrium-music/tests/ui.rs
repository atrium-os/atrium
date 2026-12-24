//! The window's side, headless: the walk, tags answers, the three lists,
//! a click that plays from there, and Back.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use atrium_music::library::{walk, Tags};
use atrium_music::ui::{Action, Msg, MusicView, Out, Place, Run};

fn tags(title: &str, artist: &str, album: &str, track: u32, year: u32) -> Tags {
    Tags { title: Some(title.into()), artist: Some(artist.into()), album: Some(album.into()), track: Some(track), year: Some(year), millis: Some(185_000), ..Tags::default() }
}

#[test]
fn the_lists_follow_the_index_and_a_click_plays_from_there() {
    let music = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    for f in ["a/1.mp3", "a/2.flac", "b/x.ogg", "b/broken.mp3", "notes.txt"] {
        let p = music.path().join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, f).unwrap();
    }
    let view = MusicView::new((960.0, 640.0), Arc::new(AtomicBool::new(false)));
    let mut run = Run::new(view.clone(), true, Some(data.path().to_path_buf()));
    let root = std::fs::File::open(music.path()).unwrap();
    run.msg(Msg::Walked(walk(&root)));
    let answers = [
        ("a/1.mp3", Ok(tags("Second", "The Band", "First Album", 2, 2001))),
        ("a/2.flac", Ok(tags("First", "The Band", "First Album", 1, 2001))),
        ("b/x.ogg", Ok(tags("Alone", "Another", "Other", 1, 1999))),
        ("b/broken.mp3", Err("not a song this plays (FLAC, MP3, WAV)".to_string())),
    ];
    // One job at a time, in the walk's order; answer whichever is asked.
    for _ in 0..answers.len() {
        let asked: Vec<_> = run.outbox.drain(..).filter_map(|o| if let Out::Tags(f) = o { Some(f.path) } else { None }).collect();
        assert_eq!(asked.len(), 1, "{asked:?}");
        let (_, got) = answers.iter().find(|(p, _)| *p == asked[0]).unwrap().clone();
        run.msg(Msg::Tagged { path: asked[0].clone(), got });
    }
    assert!(run.outbox.is_empty());
    let shown = view.shown.get_cloned();
    let titles: Vec<&str> = shown.lines.iter().map(|l| l.title.as_str()).collect();
    assert_eq!(titles, ["Alone", "First", "Second"], "refused songs aren't listed");
    assert_eq!(shown.lines[1].right, "3:05");
    assert_eq!(shown.status, "3 songs");
    run.action(Action::Row(1));
    assert_eq!(run.outbox.pop(), Some(Out::Play { queue: vec!["b/x.ogg".into(), "a/2.flac".into(), "a/1.mp3".into()], at: 1 }));

    // Albums, then an album: its songs by track, and playing it is the album.
    run.action(Action::Tab(1));
    let albums: Vec<String> = view.shown.get_cloned().lines.iter().map(|l| l.title.clone()).collect();
    assert_eq!(albums, ["Other", "First Album"], "by artist, \"The\" ignored");
    run.action(Action::Row(1));
    assert_eq!(run.place, Place::Album("The Band".into(), "First Album".into()));
    assert_eq!(view.shown.get_cloned().lines.iter().map(|l| l.title.as_str()).collect::<Vec<_>>(), ["First", "Second"]);
    run.action(Action::Row(0));
    assert_eq!(run.outbox.pop(), Some(Out::Play { queue: vec!["a/2.flac".into(), "a/1.mp3".into()], at: 0 }));
    run.action(Action::Back);
    assert_eq!(run.place, Place::Albums);

    // Artists, an artist, an album from there, and Back to the artist.
    run.action(Action::Tab(2));
    assert_eq!(view.shown.get_cloned().lines.iter().map(|l| l.title.as_str()).collect::<Vec<_>>(), ["Another", "The Band"]);
    run.action(Action::Row(1));
    assert_eq!(run.place, Place::Artist("The Band".into()));
    run.action(Action::Row(0));
    run.action(Action::Back);
    assert_eq!(run.place, Place::Artist("The Band".into()));

    // What plays is in the status bar; the index was saved and loads again.
    run.now_playing(Some("a/2.flac".into()), true, None);
    assert_eq!(view.shown.get_cloned().status, "Playing: First \u{2014} The Band");
    assert!(view.shown.get_cloned().playing);
    let again = Run::new(MusicView::new((960.0, 640.0), Arc::new(AtomicBool::new(false))), true, Some(data.path().to_path_buf()));
    assert_eq!(again.index.songs.len(), 4);
}

#[test]
fn without_the_folder_it_says_where_to_allow_it() {
    let view = MusicView::new((960.0, 640.0), Arc::new(AtomicBool::new(false)));
    let _run = Run::new(view.clone(), false, None);
    assert!(view.shown.get_cloned().note.contains("Settings"));
}

#[test]
fn the_window_draws_the_rows_and_a_click_on_one_plays_it() {
    use pergola::event::Event;
    use pergola::geom::Point;
    use pergola::node::Node;
    let music = tempfile::tempdir().unwrap();
    for f in ["1.mp3", "2.mp3"] {
        std::fs::write(music.path().join(f), f).unwrap();
    }
    let dirty = Arc::new(AtomicBool::new(true));
    let view = MusicView::new((960.0, 640.0), dirty.clone());
    let mut app = pergola::App::new_with_flag(view.clone(), dirty);
    let mut run = Run::new(view.clone(), true, None);
    run.msg(Msg::Walked(walk(&std::fs::File::open(music.path()).unwrap())));
    for _ in 0..2 {
        let Some(Out::Tags(f)) = run.outbox.pop() else { panic!("no tags job") };
        let t = if f.path == "1.mp3" { "Apple" } else { "Banana" };
        run.msg(Msg::Tagged { path: f.path, got: Ok(tags(t, "Fruit", "Bowl", 1, 2020)) });
    }
    app.tick();
    let texts: Vec<String> = app.tree().iter().filter_map(|(_, n)| if let Node::Text { content, .. } = n { Some(content.clone()) } else { None }).collect();
    for want in ["Apple", "Banana", "Fruit \u{b7} Bowl", "3:05", "2 songs"] {
        assert!(texts.iter().any(|t| t == want), "{want} in {texts:?}");
    }
    let at = Point::new(300.0, atrium_chrome::HEADER_BAR_H + atrium_music::ui::ROW_H * 1.5);
    app.handle_event(Event::PointerDown { at });
    app.handle_event(Event::PointerUp { at });
    for a in view.take_actions() {
        run.action(a);
    }
    assert_eq!(run.outbox.pop(), Some(Out::Play { queue: vec!["1.mp3".into(), "2.mp3".into()], at: 1 }));
}

#[test]
fn transport_and_the_palette_with_no_songs_ask_for_nothing_to_play() {
    let music = tempfile::tempdir().unwrap();
    std::fs::write(music.path().join("bad.mp3"), "x").unwrap();
    for granted in [false, true] {
        let view = MusicView::new((960.0, 640.0), Arc::new(AtomicBool::new(false)));
        let mut run = Run::new(view.clone(), granted, None);
        if granted {
            // Every song refused: nothing is listed.
            run.msg(Msg::Walked(walk(&std::fs::File::open(music.path()).unwrap())));
            let Some(Out::Tags(f)) = run.outbox.pop() else { panic!("no tags job") };
            run.msg(Msg::Tagged { path: f.path, got: Err("not a song this plays".into()) });
        }
        run.outbox.clear();
        // Rows that aren't there, on every tab, and the palette's Playback
        // entries (the same Actions as the keys and the bar).
        for tab in 0..3 {
            run.action(Action::Tab(tab));
            for row in [0, 1, usize::MAX] {
                run.action(Action::Row(row));
            }
        }
        run.action(Action::Tab(0));
        for a in [Action::PlayPause, Action::Next, Action::Previous, Action::Back, Action::PlayPause] {
            run.action(a);
        }
        let out: Vec<Out> = run.outbox.drain(..).collect();
        assert!(!out.iter().any(|o| matches!(o, Out::Play { .. } | Out::Tags(_))), "{out:?}");
        assert_eq!(out, [Out::PlayPause, Out::Next, Out::Previous, Out::PlayPause]);
        assert_eq!(run.place, Place::Songs);
        run.now_playing(None, false, Some("A song didn't play: not a song".into()));
        assert!(!view.shown.get_cloned().playing);
    }
}
