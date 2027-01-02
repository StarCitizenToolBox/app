//! Plays with Media Foundation, as rune does it: on the graphics card where that
//! can, with the sound. The file has been looked at before.

use crate::{Event, Movie, Play, Source, Wrong};
use rune::media::{ByteStream, MediaStream, Player, PlayerState};
use rune::{El, SurfaceFit};
use std::io::{Read, Seek, SeekFrom};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

/// A video on a page. Gone when it is dropped.
pub struct Film {
    shared: Arc<Shared>,
    news: Sender<()>,
}

struct Shared {
    player: OnceLock<Player>,
    asked: Mutex<Asked>,
}

struct Asked {
    play: Play,
    seek: Option<f64>,
    gone: bool,
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

struct File {
    length: u64,
    source: Mutex<Box<dyn Source>>,
}

impl ByteStream for File {
    fn len(&self) -> u64 {
        self.length
    }

    fn mime(&self) -> &str {
        "video/mp4"
    }

    fn ext(&self) -> &str {
        "mp4"
    }

    fn read_at(&self, offset: u64, into: &mut [u8]) -> std::io::Result<usize> {
        let mut source = lock(&self.source);
        source.seek(SeekFrom::Start(offset))?;
        source.read(into)
    }
}

impl Film {
    /// Looks at the file and shows its first picture, or plays at once.
    pub fn open(file: impl Source, play: Play, tell: impl Fn(Event) + Send + 'static) -> Self {
        let asked = Asked { play, seek: None, gone: false };
        let shared = Arc::new(Shared { player: OnceLock::new(), asked: asked.into() });
        let (news, changed) = channel();
        let (own, wake) = (shared.clone(), news.clone());
        let run = move || {
            let mut file: Box<dyn Source> = Box::new(file);
            let (facts, length) = match Movie::read(&mut *file).and_then(|movie| {
                let length = file.seek(SeekFrom::End(0)).map_err(|error| Wrong::Read(error.to_string()))?;
                Ok((movie.facts, length))
            }) {
                Ok(read) => read,
                Err(wrong) => return tell(Event::Failed(wrong)),
            };
            let stream: Arc<dyn ByteStream> = Arc::new(File { length, source: file.into() });
            let player = if facts.sound {
                Player::stream(MediaStream::new(stream))
            } else {
                Player::video_only(MediaStream::new(stream))
            };
            player.set_waker(Arc::new(move || _ = wake.send(())));
            {
                let asked = lock(&own.asked);
                if asked.gone {
                    return;
                }
                ask(&player, asked.play);
                if let Some(to) = asked.seek {
                    player.seek(to);
                }
                _ = own.player.set(player.clone());
            }
            player.preload();
            tell(Event::Ready(facts));
            let mut last = player.state();
            // Ends with the film, which has the other end.
            while changed.recv().is_ok() && !lock(&own.asked).gone {
                let state = player.state();
                if state == last {
                    continue;
                }
                match &state {
                    PlayerState::Ended => tell(Event::Ended),
                    PlayerState::Failed(why) => return tell(Event::Failed(wrong(why))),
                    _ => {}
                }
                last = state;
            }
        };
        _ = std::thread::Builder::new().name("video".into()).spawn(run);
        Self { shared, news }
    }

    pub fn set(&self, play: Play) {
        let mut asked = lock(&self.shared.asked);
        if asked.play == play {
            return;
        }
        asked.play = play;
        if let Some(player) = self.shared.player.get() {
            ask(player, play);
        }
    }

    /// To a second of it, playing or not.
    pub fn seek(&self, to: f64) {
        // Held while it is looked: the player is there as soon as this was read.
        let mut asked = lock(&self.shared.asked);
        match self.shared.player.get() {
            Some(player) => player.seek(to),
            None => asked.seek = Some(to),
        }
    }

    /// The second it shows.
    pub fn now(&self) -> f64 {
        self.shared.player.get().map_or(0.0, Player::time)
    }

    pub fn draw(&self, into: El, fit: SurfaceFit) -> El {
        match self.shared.player.get() {
            Some(player) => into.video(player, fit),
            None => into,
        }
    }
}

impl Drop for Film {
    fn drop(&mut self) {
        lock(&self.shared.asked).gone = true;
        if let Some(player) = self.shared.player.get() {
            player.pause();
        }
        _ = self.news.send(());
    }
}

fn ask(player: &Player, play: Play) {
    player.set_looping(play.looping);
    player.set_muted(play.level <= 0.0);
    player.set_volume(play.level);
    if play.playing { player.play() } else { player.pause() }
}

/// Without the Media Feature Pack a Windows N has no Media Foundation, or none
/// that knows H.264.
fn wrong(why: &str) -> Wrong {
    // What rune says then. The last one is of the container, and it is an MP4.
    const MISSING: [&str; 3] = ["isn't installed", "none installed", "can't read this format"];
    if MISSING.iter().any(|sign| why.contains(sign)) { Wrong::NoDecoder } else { Wrong::File(why.into()) }
}
