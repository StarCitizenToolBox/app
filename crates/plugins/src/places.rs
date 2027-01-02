//! What the app tells plugins' modules about itself: where things are, and how
//! to reach the user.

use crate::module::HostError;
use crate::pictures::Raster;
use serde::Serialize;
use serde_json::Value as Json;
use std::any::Any;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Install {
    pub path: PathBuf,
    /// `LIVE`.
    pub channel: String,
}

pub type Pressed = Box<dyn Fn() + Send + Sync>;

/// Keys pressed together: `Ctrl+Alt+F8`.
#[derive(Clone, Debug, PartialEq)]
pub struct Chord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// `A`, `7`, `F8`.
    pub key: String,
}

pub enum Pick {
    File { title: String, extensions: Vec<String> },
    Folder { title: String },
    Save { title: String, name: String },
}

/// The app's side. Called from the plugins' threads; what shows something
/// returns at once, except for [`App::pick`], [`App::ask_pin`],
/// [`App::ask_server`] and [`App::ask_phone_actions`], which wait for the user.
pub trait App: Send + Sync {
    fn version(&self) -> String;
    /// The app's font, for the widths of texts.
    fn font(&self) -> &'static [u8] {
        &[]
    }
    /// A locale: `zh-CN`.
    fn language(&self) -> String;
    /// The chosen one first.
    fn installs(&self) -> Vec<Install>;
    /// Where the RSI Launcher wanted to install the game and there is no folder.
    fn missing_installs(&self) -> Vec<PathBuf> {
        Vec::new()
    }
    /// The RSI Launcher's data: `%APPDATA%/rsilauncher`.
    fn launcher_folder(&self) -> Option<PathBuf>;
    /// The game's cache of compiled shaders: `%LOCALAPPDATA%/Star Citizen`.
    fn shader_folder(&self) -> Option<PathBuf>;

    fn toast(&self, plugin: &str, message: &str, tone: &str);
    fn notify(&self, plugin: &str, title: &str, body: &str);
    fn copy(&self, text: &str);
    /// Returns once it is in the clipboard.
    fn copy_image(&self, image: &Raster) -> Result<(), HostError>;
    fn open_url(&self, url: &str);
    fn reveal(&self, path: PathBuf);
    /// `None` when the user decides against it.
    fn pick(&self, what: Pick) -> Option<PathBuf>;
    /// Plays a WAV or OGG file once, in place of the plugin's last one.
    fn play_sound(&self, _plugin: &str, _sound: &[u8], _volume: f32) -> Result<(), HostError> {
        Err(HostError::new(crate::module::ErrorKind::Unavailable, "there is no sound here"))
    }
    fn stop_sound(&self, _plugin: &str) {}
    /// Calls `pressed` each time these keys go down while the game is in front,
    /// until the returned value is dropped. The keys still reach the game.
    fn hotkey(&self, _plugin: &str, _keys: &Chord, _pressed: Pressed) -> Result<Box<dyn Any + Send>, HostError> {
        Err(HostError::new(crate::module::ErrorKind::Unavailable, "there are no hotkeys here"))
    }
    /// Asks whether the plugin may have a place in the navigation, puts it
    /// there on a yes, and waits for that.
    fn ask_pin(&self, _plugin: &str) -> bool {
        false
    }
    /// Asks whether the plugin may offer its page to phones in the local
    /// network, turns its server on when the user says so, and waits for that.
    fn ask_server(&self, _plugin: &str) {}
    /// Asks whether the plugin's paired devices may trigger actions in the game,
    /// unless they may, allows it when the user says so, and waits for that.
    fn ask_phone_actions(&self, _plugin: &str) {}
    /// Opens the dialog that lets a device in.
    fn show_pairing(&self, _plugin: &str) {}
    /// What a device reads before it is paired, in the app's language.
    fn pairing_texts(&self) -> crate::server::PairingTexts {
        crate::server::PairingTexts::default()
    }
}

/// The app's fixed operations that need administrator rights, by name. Who
/// implements it asks the system for them, one at a time.
pub trait Elevate: Send + Sync {
    /// Each with its meaning for the install dialog.
    fn operations(&self) -> Vec<(&'static str, crate::module::Text)>;
    fn run(&self, operation: &str, args: &Json) -> Result<Json, HostError>;
    /// Makes changes in the game's folder once more, after the system refused
    /// them with `refused`. `None`: more rights don't help, or there are none to
    /// be had; the first error stands.
    fn change_game_files(
        &self,
        _game: &Path,
        _changes: &[FileChange<'_>],
        _refused: std::io::ErrorKind,
    ) -> Option<Result<(), HostError>> {
        None
    }
    /// Lets the user change the game's folder from now on. `None` as above.
    fn open_game_folder(&self, _game: &Path) -> Option<Result<(), HostError>> {
        None
    }
}

/// A file below the game's folder, with `/`, and its new text or nothing to
/// remove it.
pub type FileChange<'a> = (&'a str, Option<&'a str>);

/// Until the app has any.
pub struct NoElevation;

impl Elevate for NoElevation {
    fn operations(&self) -> Vec<(&'static str, crate::module::Text)> {
        Vec::new()
    }

    fn run(&self, _operation: &str, _args: &Json) -> Result<Json, HostError> {
        let kind = crate::module::ErrorKind::Unavailable;
        Err(HostError::new(kind, "operations with administrator rights are not available here"))
    }
}

pub type SharedApp = Arc<dyn App>;
