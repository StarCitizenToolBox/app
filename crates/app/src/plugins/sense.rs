//! Short sounds of plugins, and the keys they wait for while the game is in
//! front.

use crate::state::Handle;
use rune::{AudioClip, AudioClipPlayer};
use sctoolbox_plugins::places::{Chord, Pressed};
use sctoolbox_plugins::{ErrorKind, HostError};
use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// One sound for each plugin.
#[derive(Clone, Default)]
pub struct Sounds(Arc<Mutex<Voices>>);

#[derive(Default)]
struct Voices {
    last: u64,
    playing: HashMap<String, (u64, AudioClipPlayer)>,
}

impl Sounds {
    fn voices(&self) -> MutexGuard<'_, Voices> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn play(&self, plugin: &str, sound: &[u8], volume: f32) -> Result<(), HostError> {
        let sound = rune_audio::decode(sound).map_err(|error| HostError::invalid(error.to_string()))?;
        let samples = sound.samples.iter().map(|sample| sample * volume).collect();
        let clip = AudioClip::from_pcm_f32(sound.info.sample_rate, sound.info.channels, samples);
        let clip = clip.map_err(|error| HostError::invalid(error.to_string()))?;
        let length = clip.duration();
        let silent = |error: rune::AudioOutputError| HostError::new(ErrorKind::Unavailable, error.to_string());
        let player = AudioClipPlayer::open(clip).map_err(silent)?;
        player.play();
        let turn = {
            let mut voices = self.voices();
            voices.last += 1;
            let turn = voices.last;
            voices.playing.insert(plugin.into(), (turn, player));
            turn
        };
        // The sound card is given back when it is over.
        let (sounds, plugin) = (self.clone(), plugin.to_string());
        std::thread::spawn(move || {
            std::thread::sleep(length + Duration::from_secs(1));
            let mut voices = sounds.voices();
            if voices.playing.get(&plugin).is_some_and(|(last, _)| *last == turn) {
                voices.playing.remove(&plugin);
            }
        });
        Ok(())
    }

    pub fn stop(&self, plugin: &str) {
        let player = self.voices().playing.remove(plugin);
        if let Some((_, player)) = player {
            player.stop();
        }
    }
}

/// Windows: the game takes registered hotkeys for itself, see
/// [`sctoolbox_quick_input::game::watch`].
#[cfg(not(target_os = "linux"))]
pub fn hotkey(
    _app: Option<&Handle>,
    _plugin: &str,
    keys: &Chord,
    pressed: Pressed,
) -> Result<Box<dyn Any + Send>, HostError> {
    use sctoolbox_quick_input::game::{Keys, key_code, watch};
    let key = key_code(&keys.key).ok_or_else(|| HostError::invalid("there is no such key"))?;
    let keys = Keys { ctrl: keys.ctrl, alt: keys.alt, shift: keys.shift, key };
    let watch = watch(keys, pressed).ok_or_else(|| HostError::new(ErrorKind::Unavailable, "no hotkeys here"))?;
    Ok(Box::new(watch))
}

/// Linux: the desktop's shortcuts. On Wayland it may ask the user once.
#[cfg(target_os = "linux")]
pub fn hotkey(
    app: Option<&Handle>,
    plugin: &str,
    keys: &Chord,
    pressed: Pressed,
) -> Result<Box<dyn Any + Send>, HostError> {
    use sctoolbox_quick_input::game::Finder;
    struct Registered(rune::AppHandle<crate::state::Main>, Option<rune::ShortcutId>);
    impl Drop for Registered {
        fn drop(&mut self) {
            if let Some(Err(error)) = self.1.take().map(|id| self.0.unregister_shortcut(id)) {
                tracing::warn!("a plugin's hotkey stays: {error}");
            }
        }
    }
    let none = |error: String| HostError::new(ErrorKind::Unavailable, error);
    let app = app.and_then(Handle::app).ok_or_else(|| none("no hotkeys here".into()))?;
    let chord = keys.to_string();
    let shortcut = chord.parse::<rune::Shortcut>().map_err(|error| HostError::invalid(error.to_string()))?;
    let pressed = Arc::new(pressed);
    let heard = move |_: &mut crate::state::Main, _: &mut rune::Tx| {
        let pressed = pressed.clone();
        std::thread::spawn(move || {
            if Finder::default().find().is_some_and(|game| game.front) {
                pressed();
            }
        });
    };
    let id = format!("plugin.{plugin}.{}", chord.replace('+', "-"));
    let registered = app.register_shortcut_named(shortcut, id, format!("SCToolBox: {plugin}"), heard);
    let registered = registered.map_err(|error| none(format!("{chord}: {error}")))?;
    Ok(Box::new(Registered(app.clone(), Some(registered))))
}
