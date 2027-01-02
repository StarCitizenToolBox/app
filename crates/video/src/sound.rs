//! A video's sound: decoded a little ahead, and the clock while it is heard.

use crate::mp4::Sound;
use crate::{Source, film};
use rune::{AudioOutput, AudioOutputSpec, AudioRenderInfo, SampleFormat};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// Frames in a piece of AAC.
const PIECE: usize = 1024;
/// Pieces decoded together.
const TOGETHER: usize = 16;
/// Seconds decoded ahead, and kept for a sound card that goes back.
const AHEAD: f64 = 0.7;
const BEHIND: f64 = 0.3;

/// The sound on its way to the sound card, from one place on. Who stops or
/// jumps drops it and makes another.
pub struct Voice {
    output: AudioOutput,
    shared: Arc<Shared>,
    rate: f64,
    channels: usize,
    /// The frame that is heard first.
    from: i64,
    next: usize,
}

struct Shared {
    /// As `f32`.
    level: AtomicU32,
    ready: Mutex<Ready>,
}

struct Ready {
    /// Which frame of the sound is the first here.
    first: i64,
    samples: VecDeque<f32>,
}

impl Voice {
    /// `None` without a sound card: the video goes on without.
    pub fn start(sound: &Sound, at: f64, level: f32) -> Option<Self> {
        let (rate, channels) = (f64::from(sound.rate), usize::from(sound.channels));
        let from = (at * rate) as i64;
        let first = (sound.start * rate) as i64;
        let next = (from - first).max(0) as usize / PIECE;
        let ready = Ready { first: first + (next * PIECE) as i64, samples: VecDeque::new() };
        let shared = Arc::new(Shared { level: level.to_bits().into(), ready: ready.into() });
        let of = shared.clone();
        let render = move |to: &mut [f32], info: AudioRenderInfo| {
            let level = f32::from_bits(of.level.load(Relaxed));
            let ready = film::lock(&of.ready);
            // What isn't decoded in time is silence: it stays with the pictures.
            let skip = (from + info.frame_index() as i64 - ready.first) * channels as i64;
            for (number, to) in to.iter_mut().enumerate() {
                let own = usize::try_from(skip + number as i64).ok().and_then(|at| ready.samples.get(at));
                *to = (own.copied().unwrap_or_default() * level).clamp(-1.0, 1.0);
            }
            to.len() / channels
        };
        let spec = AudioOutputSpec::new(SampleFormat::F32, sound.rate, sound.channels.into()).app_name("SCToolBox");
        let output = AudioOutput::open(spec.on_render(render)).ok()?;
        Some(Self { output, shared, rate, channels, from, next })
    }

    /// Once something is decoded.
    pub fn play(&self) {
        self.output.play();
    }

    pub fn set_level(&self, level: f32) {
        self.shared.level.store(level.to_bits(), Relaxed);
    }

    /// The second that is heard. `None` once the sound card is gone.
    pub fn now(&self) -> Option<f64> {
        let lost = |event: &rune::AudioEvent| matches!(event, rune::AudioEvent::DeviceLost(_));
        let heard = self.from + self.output.position().heard_frames() as i64;
        (!self.output.take_events().iter().any(lost)).then_some(heard as f64 / self.rate)
    }

    /// Decodes what is heard soon. What is broken is silent.
    pub fn fill(&mut self, sound: &Sound, file: &mut dyn Source, now: f64) {
        loop {
            {
                let mut ready = film::lock(&self.shared.ready);
                let old = ((now - BEHIND) * self.rate) as i64 - ready.first;
                let old = (old.max(0) as usize * self.channels).min(ready.samples.len());
                ready.samples.drain(..old);
                ready.first += (old / self.channels) as i64;
                let until = ready.first + (ready.samples.len() / self.channels) as i64;
                if until as f64 / self.rate > now + AHEAD || self.next >= sound.pieces.len() {
                    return;
                }
            }
            let to = (self.next + TOGETHER).min(sound.pieces.len());
            let samples = decode(sound, file, self.next..to);
            film::lock(&self.shared.ready).samples.extend(samples);
            self.next = to;
        }
    }
}

impl Drop for Voice {
    fn drop(&mut self) {
        self.output.pause();
        self.output.flush();
    }
}

/// Exactly as many frames as the pieces have.
fn decode(sound: &Sound, file: &mut dyn Source, pieces: std::ops::Range<usize>) -> Vec<f32> {
    // Each goes over into the next: the one before is decoded along.
    let before = pieces.start.saturating_sub(1);
    let (mut stream, mut bytes) = (Vec::new(), Vec::new());
    for piece in &sound.pieces[before..pieces.end] {
        if film::read(file, piece, &mut bytes).is_err() {
            break;
        }
        // An ADTS head: AAC-LC, no check sum, one piece.
        let size = bytes.len() + 7;
        stream.extend([
            0xff,
            0xf1,
            1 << 6 | sound.rate_code << 2,
            sound.channels << 6 | (size >> 11) as u8,
            (size >> 3) as u8,
            (size << 5) as u8 | 0x1f,
            0xfc,
        ]);
        stream.extend_from_slice(&bytes);
    }
    let channels = usize::from(sound.channels);
    let whole = (pieces.end - before) * PIECE * channels;
    let decoded = rune_audio::decode(&stream).ok();
    let mut samples =
        decoded.filter(|own| usize::from(own.channels()) == channels).map_or(Vec::new(), |own| own.samples);
    samples.resize(whole, 0.0);
    samples.split_off((pieces.start - before) * PIECE * channels)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::{Movie, tests};

    #[test]
    fn pieces_fit_together() {
        let mut file = tests::film("tone.mp4");
        let sound = Movie::read(&mut file).unwrap().sound.unwrap();
        let count = sound.pieces.len();
        let whole = super::decode(&sound, &mut file, 0..count);
        let parts: Vec<f32> = (0..count)
            .step_by(super::TOGETHER)
            .flat_map(|at| super::decode(&sound, &mut file, at..(at + super::TOGETHER).min(count)))
            .collect();
        assert_eq!(whole.len(), count * 1024 * usize::from(sound.channels));
        let off = whole.iter().zip(&parts).map(|(one, other)| (one - other).abs()).fold(0.0, f32::max);
        assert!(whole.len() == parts.len() && off < 1e-3, "{off}");
        assert!(whole.iter().any(|sample| sample.abs() > 0.05));
    }
}
