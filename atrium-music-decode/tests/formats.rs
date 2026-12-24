//! The three formats decode to the same sound: a 440 Hz sine, 0.25 s,
//! 44.1 kHz stereo, made by ffmpeg into tests/fixtures.

use atrium_music_decode::{Format, Song};

fn decode(name: &str) -> (Format, Vec<f32>) {
    let bytes = std::fs::read(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let mut s = Song::open(Box::new(std::io::Cursor::new(bytes))).unwrap();
    let mut out = Vec::new();
    let mut buf = vec![0f32; 4096];
    loop {
        match s.read(&mut buf).unwrap() {
            0 => return (s.format(), out),
            n => out.extend_from_slice(&buf[..n]),
        }
    }
}

/// How many times the left channel crosses zero going up.
fn rises(pcm: &[f32]) -> usize {
    pcm.chunks_exact(2).map(|f| f[0]).collect::<Vec<_>>().windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count()
}

#[test]
fn flac_mp3_and_wav_are_the_same_sine() {
    let (wf, wav) = decode("sine.wav");
    assert_eq!(wf, Format { rate: 44_100, channels: 2 });
    for name in ["sine.flac", "sine.mp3"] {
        let (f, pcm) = decode(name);
        assert_eq!(f, wf, "{name}");
        // The same length to within an MP3 frame, and 110 cycles to within one.
        assert!((pcm.len() as i64 - wav.len() as i64).abs() <= 2 * 1152 * 2, "{name}: {} vs {}", pcm.len(), wav.len());
        assert!((rises(&pcm) as i64 - rises(&wav) as i64).abs() <= 1, "{name}: {} vs {}", rises(&pcm), rises(&wav));
        let peak = pcm.iter().fold(0f32, |m, s| m.max(s.abs()));
        assert!(peak > 0.05 && peak <= 1.0, "{name}: peak {peak}");
    }
    // Ogg Vorbis at 44.1 kHz, Ogg Opus at 48 kHz (Opus's only rate out):
    // the same 110 cycles, and each its length exactly (the end granule).
    for (name, rate) in [("sine.ogg", 44_100u32), ("sine.opus", 48_000)] {
        let (f, pcm) = decode(name);
        assert_eq!(f, Format { rate, channels: 2 }, "{name}");
        assert_eq!(pcm.len() as u32, rate / 4 * 2, "{name}");
        assert!((rises(&pcm) as i64 - rises(&wav) as i64).abs() <= 1, "{name}: {} vs {}", rises(&pcm), rises(&wav));
    }
    // FLAC is lossless: sample for sample the WAV.
    assert_eq!(decode("sine.flac").1, wav);
}

#[test]
fn cut_and_scribbled_songs_are_errors_never_panics() {
    for name in ["sine.flac", "sine.mp3", "sine.wav", "sine.ogg", "sine.opus"] {
        let good = std::fs::read(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let step = (good.len() / 97).max(1);
        for i in (0..good.len()).step_by(step) {
            for cut in [true, false] {
                let v = if cut { good[..i].to_vec() } else { let mut v = good.clone(); v[i] ^= 0x5a; v };
                if let Ok(mut s) = Song::open(Box::new(std::io::Cursor::new(v))) {
                    let mut buf = vec![0f32; 4096];
                    while let Ok(1..) = s.read(&mut buf) {}
                }
            }
        }
    }
}

#[test]
fn lengths_without_decoding_agree_with_decoding() {
    for name in ["sine.wav", "sine.flac", "sine.mp3", "sine.ogg", "sine.opus"] {
        let bytes = std::fs::read(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let l = atrium_music_decode::length(Box::new(std::io::Cursor::new(bytes))).unwrap();
        let decoded = decode(name).1.len() as u64 / 2;
        assert_eq!(l.rate, if name == "sine.opus" { 48_000 } else { 44_100 }, "{name}");
        // MP3: the decoder drops the encoder's delay the headers still count.
        assert!(l.frames.abs_diff(decoded) <= 1152 * 2, "{name}: {} vs {decoded}", l.frames);
        if name != "sine.mp3" { assert_eq!(l.frames, decoded, "{name}"); }
    }
}
