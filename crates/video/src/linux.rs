//! Plays with FFmpeg's decoder, on a thread of its own for as long as the film is there.

use crate::avcodec::{Decoder, Picture, Taken};
use crate::mp4::Sample;
use crate::sound::Voice;
use crate::{Event, Movie, Play, Source, Wrong};
use rune::native_surface::{ByteFrame, ColorInfo, Format, Matrix, PlaneRecycler, Transfer};
use rune::{El, NativeSurface, SurfaceFit};
use std::collections::VecDeque;
use std::io::SeekFrom;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Pictures decoded ahead, besides those the decoder holds.
const AHEAD: usize = 3;
/// A film that stands still this long gives its decoder back.
const REST: Duration = Duration::from_secs(5);
/// Seconds behind from which on pictures are left out that no other needs.
const BEHIND: f64 = 0.1;
/// And from which on it goes on from a later whole picture, or waits for the pictures.
const LATE: f64 = 0.7;
/// Pieces in a row without a picture. At the start some are normal.
const BROKEN: usize = 120;
/// What the sound needs to be looked after.
const TURN: Duration = Duration::from_millis(200);

/// A video on a page. Gone when it is dropped.
pub struct Film {
    shared: Arc<Shared>,
    surface: NativeSurface,
}

struct Shared {
    asked: Mutex<Asked>,
    news: Condvar,
    /// The second that is shown, as `f64`.
    now: AtomicU64,
}

struct Asked {
    play: Play,
    seek: Option<f64>,
    gone: bool,
}

pub(crate) fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn read(file: &mut dyn Source, sample: &Sample, into: &mut Vec<u8>) -> std::io::Result<()> {
    into.resize(sample.size as usize, 0);
    file.seek(SeekFrom::Start(sample.offset))?;
    file.read_exact(into)
}

impl Film {
    /// Looks at the file and shows its first picture, or plays at once.
    pub fn open(file: impl Source, play: Play, tell: impl Fn(Event) + Send + 'static) -> Self {
        let asked = Asked { play, seek: None, gone: false };
        let shared = Arc::new(Shared { asked: asked.into(), news: Condvar::new(), now: AtomicU64::new(0) });
        let surface = NativeSurface::new();
        let (own, screen) = (shared.clone(), surface.clone());
        let run = move || {
            if let Err(wrong) = Reel::open(Box::new(file), own, screen).and_then(|mut reel| reel.run(&tell)) {
                tell(Event::Failed(wrong));
            }
        };
        // Without a thread there is no picture; the page is told nothing worse.
        _ = std::thread::Builder::new().name("video".into()).spawn(run);
        Self { shared, surface }
    }

    pub fn set(&self, play: Play) {
        let mut asked = lock(&self.shared.asked);
        if asked.play != play {
            asked.play = play;
            self.shared.news.notify_one();
        }
    }

    /// To a second of it, playing or not.
    pub fn seek(&self, to: f64) {
        lock(&self.shared.asked).seek = Some(to);
        self.shared.news.notify_one();
    }

    /// The second it shows.
    pub fn now(&self) -> f64 {
        f64::from_bits(self.shared.now.load(Relaxed))
    }

    pub fn draw(&self, into: El, fit: SurfaceFit) -> El {
        into.native_surface(&self.surface, fit)
    }
}

impl Drop for Film {
    fn drop(&mut self) {
        lock(&self.shared.asked).gone = true;
        self.shared.news.notify_one();
    }
}

/// Buffers to write the next pictures to.
#[derive(Default)]
struct Pool(Mutex<Vec<[Vec<u8>; 2]>>);

impl PlaneRecycler for Pool {
    fn recycle(&self, planes: [Vec<u8>; 2]) {
        let mut pool = lock(&self.0);
        if pool.len() < 3 {
            pool.push(planes);
        }
    }
}

struct Reel {
    shared: Arc<Shared>,
    surface: NativeSurface,
    file: Box<dyn Source>,
    movie: Movie,
    /// None while it rests.
    decoder: Option<Decoder>,
    /// The sample the decoder gets next.
    next: usize,
    told_end: bool,
    /// The decoder has no more.
    ended: bool,
    /// Of the pictures up to then only the last one is of use.
    from: i64,
    ready: VecDeque<Picture>,
    clock: Clock,
    /// It stands at its end, where it was told to play to.
    over: bool,
    pool: Arc<Pool>,
    shown: u64,
    /// Pieces since the last picture.
    given: usize,
    piece: Vec<u8>,
    raw: Vec<u8>,
}

/// Where the film is.
#[derive(Default)]
struct Clock {
    at: f64,
    /// Since when it goes on from there. Not where there is a voice.
    since: Option<Instant>,
    voice: Option<Voice>,
    /// There is no sound card.
    silent: bool,
}

impl Clock {
    fn now(&mut self) -> f64 {
        if let Some(voice) = &self.voice {
            match voice.now() {
                Some(now) => self.at = now,
                None => (self.voice, self.since) = (None, Some(Instant::now())),
            }
        }
        self.at + self.since.map_or(0.0, |since| since.elapsed().as_secs_f64())
    }

    fn goes(&self) -> bool {
        self.since.is_some() || self.voice.is_some()
    }

    fn stop(&mut self) {
        *self = Self { at: self.now(), ..Self::default() };
    }
}

/// Times are whole numbers for the decoder.
fn micros(seconds: f64) -> i64 {
    (seconds * 1e6).round() as i64
}

impl Reel {
    fn open(mut file: Box<dyn Source>, shared: Arc<Shared>, surface: NativeSurface) -> Result<Self, Wrong> {
        let movie = Movie::read(&mut *file)?;
        Ok(Self {
            shared,
            surface,
            file,
            movie,
            decoder: None,
            next: 0,
            told_end: false,
            ended: false,
            from: 0,
            ready: VecDeque::new(),
            clock: Clock::default(),
            over: false,
            pool: Arc::default(),
            shown: 0,
            given: 0,
            piece: Vec::new(),
            raw: Vec::new(),
        })
    }

    fn run(&mut self, tell: &dyn Fn(Event)) -> Result<(), Wrong> {
        self.jump(0.0)?;
        self.show();
        tell(Event::Ready(self.movie.facts));
        while let Some((play, seek)) = self.asked() {
            if let Some(to) = seek {
                self.jump(to.clamp(0.0, self.movie.facts.seconds))?;
                self.show();
            } else if self.decoder.is_none() {
                self.jump(self.clock.at)?;
            }
            if !play.playing {
                continue;
            }
            self.go_on(play);
            self.fill()?;
            let now = self.clock.now();
            while self.ready.get(1).is_some_and(|next| next.at() <= micros(now)) {
                self.ready.pop_front();
            }
            if let Some(due) = self.ready.front().map(Picture::at).filter(|at| *at <= micros(now)) {
                self.show();
                self.keep_up(now - due as f64 / 1e6, now)?;
                continue;
            }
            let end = self.movie.facts.seconds;
            if self.ready.is_empty() && self.ended && now >= end {
                if play.looping {
                    self.jump(0.0)?;
                } else {
                    self.clock = Clock { at: end, ..Clock::default() };
                    self.over = true;
                    tell(Event::Ended);
                }
                continue;
            }
            let next = self.ready.front().map_or(end, |next| next.at() as f64 / 1e6);
            self.sleep(play, Duration::from_secs_f64((next - now).clamp(0.0, TURN.as_secs_f64())));
        }
        Ok(())
    }

    /// What it is to do, once there is something. `None` once it is gone.
    fn asked(&mut self) -> Option<(Play, Option<f64>)> {
        let shared = self.shared.clone();
        let idle = |asked: &Asked, over: bool| !asked.gone && asked.seek.is_none() && (!asked.play.playing || over);
        let mut again = false;
        loop {
            {
                let mut asked = lock(&shared.asked);
                if asked.gone {
                    return None;
                }
                if !idle(&asked, self.over) {
                    self.over = false;
                    // Who stops it at its end and plays it once more sees all of it.
                    let seek = asked.seek.take().or(again.then_some(0.0));
                    return Some((asked.play, seek));
                }
                if self.over && !asked.play.playing {
                    (self.over, again) = (false, true);
                }
            }
            self.clock.stop();
            let asked = lock(&shared.asked);
            if !idle(&asked, self.over) {
                continue;
            }
            if self.decoder.is_none() {
                drop(shared.news.wait(asked));
            } else {
                let waited = shared.news.wait_timeout(asked, REST).unwrap_or_else(PoisonError::into_inner);
                if waited.1.timed_out() {
                    drop(waited);
                    self.decoder = None;
                    self.ready.clear();
                    lock(&self.pool.0).clear();
                }
            }
        }
    }

    fn sleep(&self, play: Play, long: Duration) {
        let asked = lock(&self.shared.asked);
        if asked.play == play && asked.seek.is_none() && !asked.gone {
            drop(self.shared.news.wait_timeout(asked, long));
        }
    }

    /// Lets the clock go, or the sound that is the clock.
    fn go_on(&mut self, play: Play) {
        let now = self.clock.now();
        let sound = self.movie.sound.as_ref().filter(|_| play.level > 0.0);
        let Some(sound) = sound else {
            if self.clock.voice.is_some() || !self.clock.goes() {
                self.clock = Clock { at: now, since: Some(Instant::now()), ..Clock::default() };
            }
            self.clock.silent = false;
            return;
        };
        match &mut self.clock.voice {
            Some(voice) => {
                voice.set_level(play.level);
                voice.fill(sound, &mut *self.file, now);
            }
            None if !self.clock.silent => {
                let voice = Voice::start(sound, now, play.level).map(|mut voice| {
                    voice.fill(sound, &mut *self.file, now);
                    voice.play();
                    voice
                });
                // Without a sound card it isn't looked for again until it stands still.
                let silent = voice.is_none();
                self.clock = Clock { at: now, since: silent.then(Instant::now), voice, silent };
            }
            None => {}
        }
    }

    /// Goes to a second of it, and stands there.
    fn jump(&mut self, to: f64) -> Result<(), Wrong> {
        self.clock = Clock { at: to, ..Clock::default() };
        let keys = self.movie.pictures.iter().enumerate().filter(|(_, sample)| sample.key && sample.at <= to);
        let key = keys.max_by_key(|(number, _)| *number).map_or(0, |(number, _)| number);
        self.go_from(key, to)
    }

    fn go_from(&mut self, key: usize, to: f64) -> Result<(), Wrong> {
        match &mut self.decoder {
            Some(decoder) => decoder.flush(),
            None => self.decoder = Some(Decoder::open(self.movie.shape)?),
        }
        (self.next, self.from, self.given) = (key, micros(to), 0);
        (self.told_end, self.ended) = (false, false);
        self.ready.clear();
        self.fill()
    }

    /// What to do about being so many seconds behind.
    fn keep_up(&mut self, behind: f64, now: f64) -> Result<(), Wrong> {
        if let Some(decoder) = &mut self.decoder {
            decoder.hurry(behind > BEHIND);
        }
        if behind <= LATE {
            return Ok(());
        }
        let later = self.movie.pictures.iter().enumerate().skip(self.next);
        let key = later
            .filter(|(_, sample)| sample.key && sample.at <= now)
            .max_by_key(|(number, _)| *number)
            .map(|(number, _)| number);
        match key {
            Some(key) => self.go_from(key, now),
            None => self.jump(now - behind),
        }
    }

    /// Decodes until there are enough pictures, or no more.
    fn fill(&mut self) -> Result<(), Wrong> {
        while !self.ended && self.ready.len() < AHEAD {
            let Some(decoder) = &mut self.decoder else { return Ok(()) };
            match decoder.take()? {
                Taken::Picture(picture) => {
                    self.given = 0;
                    if picture.at() <= self.from {
                        self.ready.clear();
                    }
                    self.ready.push_back(picture);
                }
                Taken::End => self.ended = true,
                Taken::Nothing if self.told_end => self.ended = true,
                Taken::Nothing => {
                    let Some(sample) = self.movie.pictures.get(self.next) else {
                        self.told_end = true;
                        decoder.give(None);
                        continue;
                    };
                    self.next += 1;
                    self.given += 1;
                    if self.given > BROKEN {
                        return Err(Wrong::File("the video can't be decoded".into()));
                    }
                    read(&mut *self.file, sample, &mut self.raw).map_err(|error| Wrong::Read(error.to_string()))?;
                    self.movie.piece(&self.raw, sample.key, &mut self.piece);
                    if !self.piece.is_empty() {
                        decoder.give(Some((&self.piece, micros(sample.at))));
                    }
                    if lock(&self.shared.asked).gone {
                        return Ok(());
                    }
                }
            }
        }
        if self.ready.is_empty() && self.shown == 0 {
            return Err(Wrong::File("the video can't be decoded".into()));
        }
        Ok(())
    }

    /// The first of the pictures that are ready goes to the window.
    fn show(&mut self) {
        let Some(picture) = self.ready.pop_front() else { return };
        let mut planes = lock(&self.pool.0).pop().unwrap_or_default();
        picture.write(&mut planes);
        let shape = self.movie.shape;
        let format = if shape.full_range { Format::Nv12Full } else { Format::Nv12Video };
        let matrix = if shape.old_colors { Matrix::Bt601 } else { Matrix::Bt709 };
        let color = ColorInfo { matrix, transfer: Transfer::Bt709, ..ColorInfo::default() };
        let frame = ByteFrame::new(shape.width, shape.height, format, color, planes);
        self.shown += 1;
        // It says no only to a frame that isn't as it says.
        _ = self.surface.push_bytes_with_recycler(frame, self.shown, self.pool.clone());
        self.shared.now.store((picture.at().max(0) as f64 / 1e6).to_bits(), Relaxed);
    }
}
