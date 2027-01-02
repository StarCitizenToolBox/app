//! Videos: MP4 with H.264 and, if there is sound, AAC.
//!
//! The program has no decoder for the pictures. It uses the system's: Media
//! Foundation on Windows, and FFmpeg's libavcodec on Linux, loaded when the
//! first video opens. A file comes from strangers, so [`Movie::read`] looks at it
//! before a decoder does, and only takes what both of them play.

mod h264;
mod mp4;

#[cfg(target_os = "linux")]
mod avcodec;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod film;
#[cfg(windows)]
#[path = "windows.rs"]
mod film;
#[cfg(target_os = "linux")]
mod sound;

pub use film::Film;
pub use mp4::{Facts, Movie};

use std::io::{Read, Seek};

/// Where a video is read from. Away from the window's thread.
pub trait Source: Read + Seek + Send + 'static {}
impl<T: Read + Seek + Send + 'static> Source for T {}

/// Why there is nothing to see.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wrong {
    /// The system has nothing that decodes H.264.
    NoDecoder,
    /// Not a file we play: what is wrong with it, in English.
    File(String),
    Read(String),
}

impl std::fmt::Display for Wrong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoDecoder => f.write_str("this system has no H.264 decoder"),
            Self::File(what) | Self::Read(what) => f.write_str(what),
        }
    }
}

impl std::error::Error for Wrong {}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Play {
    pub playing: bool,
    pub looping: bool,
    /// From 0 to 1. At 0 no sound card is opened.
    pub level: f32,
}

/// What a film says, on a thread of its own.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Its first picture is there.
    Ready(Facts),
    /// It played to its end, and stands there. Not when it starts anew by itself.
    Ended,
    /// The last thing it says.
    Failed(Wrong),
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    pub fn film(name: &str) -> Cursor<Vec<u8>> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("samples").join(name);
        Cursor::new(std::fs::read(path).unwrap())
    }

    fn wrong(name: &str) -> String {
        match Movie::read(&mut film(name)) {
            Ok(_) => panic!("{name} is taken"),
            Err(wrong) => wrong.to_string(),
        }
    }

    #[test]
    fn tells_what_a_file_has() {
        let movie = Movie::read(&mut film("tone.mp4")).unwrap();
        let Facts { width, height, seconds, sound } = movie.facts;
        assert!((width, height, sound) == (160, 90, true) && (seconds - 2.0).abs() < 0.01, "{:?}", movie.facts);
        let shown: Vec<f64> = movie.pictures.iter().map(|picture| picture.at).collect();
        assert!(shown.len() == 60 && shown[0].abs() < 0.001 && !shown.is_sorted());
        assert_eq!(movie.pictures.iter().filter(|picture| picture.key).count(), 4);
        // Its index is at the end.
        assert!(!Movie::read(&mut film("late-index.mp4")).unwrap().facts.sound);
    }

    #[test]
    fn says_what_it_does_not_play() {
        for (name, what) in [
            ("444.mp4", "profile 244"),
            ("fragmented.mp4", "fragmented"),
            ("mpeg4.mp4", "not H.264"),
            ("large.mp4", "level 5.0"),
            ("fast.mp4", "120 pictures a second"),
            ("sound-only.mp4", "no video"),
        ] {
            let told = wrong(name);
            assert!(told.contains(what), "{name}: {told}");
        }
        for bytes in [&b""[..], b"GIF89a", b"\0\0\0\x08ftyp", &[0; 64], &[255; 64]] {
            assert!(matches!(Movie::read(&mut Cursor::new(bytes)), Err(Wrong::File(_))), "{bytes:?}");
        }
    }

    /// Nothing in an index makes it crash, wait or take a lot of memory.
    #[test]
    fn a_broken_index_is_only_an_error() {
        let whole = film("tone.mp4").into_inner();
        let index = whole.windows(4).position(|kind| kind == b"mdat").unwrap();
        for length in 0..index {
            assert!(Movie::read(&mut Cursor::new(&whole[..length])).is_err());
        }
        for at in 0..index {
            for value in [0, 1, 0x7f, 0xff] {
                let mut bytes = whole.clone();
                bytes[at] = value;
                _ = Movie::read(&mut Cursor::new(bytes));
            }
        }
    }

    /// With the system's decoder, which Windows may lack.
    #[cfg(target_os = "linux")]
    mod playing {
        use super::*;
        use std::sync::mpsc::{Receiver, channel};
        use std::time::Duration;

        fn open(file: impl Source, play: Play) -> (Film, Receiver<Event>) {
            let (tell, heard) = channel();
            (Film::open(file, play, move |event| _ = tell.send(event)), heard)
        }

        fn next(heard: &Receiver<Event>) -> Option<Event> {
            heard.recv_timeout(Duration::from_secs(10)).ok()
        }

        const STILL: Play = Play { playing: false, looping: false, level: 0.0 };

        #[test]
        fn plays_to_its_end_and_anew() {
            let (film, heard) = open(film("late-index.mp4"), STILL);
            match next(&heard) {
                Some(Event::Ready(_)) => {}
                // As the plugin is told.
                event => return assert_eq!(event, Some(Event::Failed(Wrong::NoDecoder))),
            }
            assert_eq!(film.now(), 0.0);
            film.seek(0.25);
            std::thread::sleep(Duration::from_millis(200));
            assert!((0.2..=0.25).contains(&film.now()), "{}", film.now());
            for _ in 0..2 {
                film.set(Play { playing: true, ..STILL });
                assert_eq!(next(&heard), Some(Event::Ended));
                assert!(film.now() > 0.4);
                film.set(STILL);
                std::thread::sleep(Duration::from_millis(50));
            }
            film.set(Play { playing: true, looping: true, ..STILL });
            assert_eq!(heard.recv_timeout(Duration::from_secs(1)), Err(std::sync::mpsc::RecvTimeoutError::Timeout));
            drop(film);
            // Its thread is over, and with it the one who tells.
            assert_eq!(
                heard.recv_timeout(Duration::from_secs(5)),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
            );
        }

        /// Whatever the pictures' bytes are: it ends, one way or the other.
        #[test]
        fn broken_pictures_do_no_harm() {
            let whole = film("late-index.mp4").into_inner();
            let pictures = whole.windows(4).position(|kind| kind == b"mdat").unwrap() + 4;
            for step in [7, 31, 211] {
                let mut bytes = whole.clone();
                let end = whole.windows(4).position(|kind| kind == b"moov").unwrap() - 4;
                for at in (pictures..end).step_by(step) {
                    bytes[at] ^= 0x5a;
                }
                let (_film, heard) = open(Cursor::new(bytes), Play { playing: true, ..STILL });
                let last = std::iter::from_fn(|| next(&heard)).find(|event| !matches!(event, Event::Ready(_)));
                assert!(matches!(last, Some(Event::Ended | Event::Failed(_))), "{last:?}");
            }
        }
    }
}
