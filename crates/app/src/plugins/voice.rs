//! A sound on its way to the sound card. There is one for as long as it plays;
//! who pauses drops it, and later makes another from where it was.

use rune::{AudioOutput, AudioOutputError, AudioOutputSpec, AudioOutputState, SampleFormat};
use sctoolbox_core::sound::Pcm;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering::Relaxed};
use std::time::Duration;

/// How often it is told where the sound is.
const TICK: Duration = Duration::from_millis(33);

/// Twice as loud and more is possible: many sounds of the game are quiet.
pub const LOUDEST: f32 = 3.0;

pub struct Voice {
    output: AudioOutput,
    shared: Arc<Shared>,
}

struct Shared {
    /// Where the output's first frame is in the sound: before its start, when
    /// there was silence until more was decoded.
    start: AtomicI64,
    /// As `f32`.
    level: AtomicU32,
    over: AtomicBool,
}

/// What `tell` hears.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Now {
    /// The frame that is heard.
    At(u64),
    /// It has played to its end.
    Ended,
    /// The sound card is gone.
    Lost,
}

type Open = fn(AudioOutputSpec) -> Result<AudioOutput, AudioOutputError>;

impl Voice {
    /// Plays from the frame `start` on, and waits where the sound isn't decoded
    /// yet. Opening a sound card takes a moment:
    /// not for the window's thread. `tell` is called on a thread of its own,
    /// with [`Now::Ended`] or [`Now::Lost`] at most once and last.
    pub fn play(
        sound: Arc<Pcm>,
        start: u64,
        level: f32,
        tell: impl Fn(Now) + Send + 'static,
    ) -> Result<Self, AudioOutputError> {
        Self::play_on(AudioOutput::open, sound, start, level, tell)
    }

    fn play_on(
        open: Open,
        sound: Arc<Pcm>,
        start: u64,
        level: f32,
        tell: impl Fn(Now) + Send + 'static,
    ) -> Result<Self, AudioOutputError> {
        let level = AtomicU32::new(level.to_bits());
        let shared = Arc::new(Shared { start: AtomicI64::new(start as i64), level, over: false.into() });
        let (of, pcm, heard) = (shared.clone(), sound.clone(), AtomicU32::new(0));
        let render = move |to: &mut [f32], info: rune::AudioRenderInfo| {
            let level = of.level.load(Relaxed);
            // From silence at the start: no click.
            let before = heard.swap(level, Relaxed);
            let at = of.start.load(Relaxed) + info.frame_index() as i64;
            let count = fill(&pcm, at.max(0) as u64, [f32::from_bits(before), f32::from_bits(level)], to);
            let (frames, wanted) = (pcm.frames() as i64, (to.len() / usize::from(pcm.channels)) as i64);
            let silent = (frames - at).min(wanted) - count as i64;
            if silent <= 0 {
                return count;
            }
            // It goes on from there.
            of.start.fetch_sub(silent, Relaxed);
            heard.store(0, Relaxed);
            count + silent as usize
        };
        let spec = AudioOutputSpec::new(SampleFormat::F32, sound.rate, sound.channels).app_name("SCToolBox");
        let output = open(spec.on_render(render))?;
        output.play();
        let voice = Self { output: output.clone(), shared: shared.clone() };
        std::thread::spawn(move || follow(&output, &shared, &sound, &tell));
        Ok(voice)
    }

    pub fn seek(&self, frame: u64) {
        self.shared.start.store(frame as i64, Relaxed);
        self.output.flush();
        // It may have been about to end.
        self.output.play();
    }

    /// From 0 to [`LOUDEST`].
    pub fn set_level(&self, level: f32) {
        self.shared.level.store(level.to_bits(), Relaxed);
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        self.shared.over.store(true, Relaxed);
        self.output.pause();
        self.output.flush();
    }
}

fn follow(output: &AudioOutput, shared: &Shared, sound: &Pcm, tell: &impl Fn(Now)) {
    loop {
        std::thread::sleep(TICK);
        let (start, frames) = (shared.start.load(Relaxed), sound.frames() as i64);
        let position = output.position();
        let state = output.state();
        // Who dropped it knows.
        if shared.over.load(Relaxed) {
            return;
        }
        let lost = |event: &rune::AudioEvent| matches!(event, rune::AudioEvent::DeviceLost(_));
        if output.take_events().iter().any(lost) {
            return tell(Now::Lost);
        }
        match state {
            AudioOutputState::Ended => return tell(Now::Ended),
            AudioOutputState::Playing if start + position.accepted_frames() as i64 >= frames => output.finish(),
            _ => {}
        }
        tell(Now::At((start + position.heard_frames() as i64).clamp(0, frames) as u64));
    }
}

/// Writes the sound from the frame `at` on, louder or quieter towards the
/// second level, and says how many frames there are yet.
fn fill(sound: &Pcm, at: u64, [from, to]: [f32; 2], into: &mut [f32]) -> usize {
    let channels = usize::from(sound.channels);
    // A few thousandths of a second.
    let way = (sound.rate as usize / 200).max(1);
    let (mut count, wanted) = (0, into.len() / channels);
    while let Some(samples) = sound.samples(at + count as u64).filter(|_| count < wanted) {
        let into = into[count * channels..].chunks_exact_mut(channels);
        for (to_frame, own) in into.zip(samples.chunks_exact(channels)) {
            let level = if count < way { from + (to - from) * count as f32 / way as f32 } else { to };
            for (to, sample) in to_frame.iter_mut().zip(own) {
                *to = (f32::from(*sample) / 32768.0 * level).clamp(-1.0, 1.0);
            }
            count += 1;
        }
    }
    count
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    fn sound(frames: usize) -> Arc<Pcm> {
        Arc::new(Pcm::new(8000, 2, &vec![8192; frames * 2]))
    }

    #[test]
    fn writes_what_is_left() {
        let sound = sound(100);
        let mut to = [9.0; 200];
        assert_eq!(fill(&sound, 90, [1.0, 1.0], &mut to), 10);
        assert!(to[..20].iter().all(|sample| *sample == 0.25) && to[20] == 9.0);
        assert_eq!(fill(&sound, 100, [1.0, 1.0], &mut to), 0);
        assert_eq!(fill(&sound, u64::MAX / 2, [1.0, 1.0], &mut to), 0);
        // Louder than loud is cut off, and it gets there step by step.
        assert_eq!(fill(&sound, 0, [0.0, 8.0], &mut to), 100);
        assert!(to[0] == 0.0 && to[10] < 1.0 && to[199] == 1.0);
    }

    #[test]
    fn tells_where_it_is_until_it_has_ended() {
        let (tx, rx) = channel();
        let tell = move |now| _ = tx.send(now);
        let _voice = Voice::play_on(AudioOutput::open_silent, sound(4000), 1000, 1.0, tell).unwrap();
        let heard: Vec<Now> = std::iter::from_fn(|| rx.recv_timeout(Duration::from_secs(5)).ok()).collect();
        let places: Vec<u64> =
            heard.iter().filter_map(|now| if let Now::At(at) = now { Some(*at) } else { None }).collect();
        assert!(
            places.len() > 3 && places.is_sorted() && places.iter().all(|at| (1000..=4000).contains(at)),
            "{heard:?}"
        );
        assert_eq!(heard.iter().filter(|now| **now == Now::Ended).count(), 1);
        assert_eq!(heard.last(), Some(&Now::Ended));
    }

    #[test]
    fn waits_for_what_is_not_decoded_yet() {
        // Only the head of a file: two channels, 8000 Hz, a minute.
        let head = [0x0002_ffff_u32, 8000, 0, 0, 0, 0, 480_000].map(u32::to_le_bytes).concat();
        let wem = [b"RIFF\0\0\0\0WAVEfmt \x42\0\0\0".as_slice(), &head, &[0; 38]].concat();
        let sound = Arc::new(Pcm::open(&wem).unwrap());
        let (tx, rx) = channel();
        let tell = move |now| _ = tx.send(now);
        let voice = Voice::play_on(AudioOutput::open_silent, sound, 0, 1.0, tell).unwrap();
        let heard = || -> Vec<Now> { (0..8).map(|_| rx.recv_timeout(Duration::from_secs(5)).unwrap()).collect() };
        assert!(heard().iter().all(|now| matches!(now, Now::At(0..1000))));
        voice.seek(400_000);
        assert!(heard()[3..].iter().all(|now| matches!(now, Now::At(398_000..401_000))));
    }

    #[test]
    fn goes_where_it_should_and_falls_silent_with_its_owner() {
        let (tx, rx) = channel();
        let tell = move |now| _ = tx.send(now);
        let voice = Voice::play_on(AudioOutput::open_silent, sound(80_000), 0, 1.0, tell).unwrap();
        voice.seek(40_000);
        let far = |now| matches!(now, Now::At(40_000..50_000));
        assert!(std::iter::from_fn(|| rx.recv_timeout(Duration::from_secs(5)).ok()).take(20).any(far));
        drop(voice);
        // The thread ends, and with it what it told to; it didn't say "ended".
        let last: Vec<Now> = std::iter::from_fn(|| rx.recv_timeout(Duration::from_secs(5)).ok()).collect();
        assert!(!last.contains(&Now::Ended) && rx.recv().is_err());
    }
}
