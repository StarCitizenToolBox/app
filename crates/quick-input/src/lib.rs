//! Quick input for the game's chat, which takes no input method: a hotkey opens
//! a small field over the game, where the system's input method works. Enter
//! hands the text out as [`Event::Submit`]; the answer, [`send`], goes back to
//! the game and pastes what came of it with Ctrl+V.
//!
//! While running, a low-level keyboard hook looks for the hotkey. Nothing is
//! put into the game's process, and the clipboard gets back what it had.
//!
//! Only on Windows. Ported from the Flutter app (`rust/src/ime_hotkey` in the branch `legacy`), whose
//! timing and clipboard handling were proven in the game: change them with
//! care. `examples/try.rs` has all of it without the app and the game.

#[cfg(windows)]
mod clipboard;
#[cfg(windows)]
mod elevation;
pub mod game;
#[cfg_attr(not(windows), allow(dead_code))]
mod keys;
#[cfg(windows)]
mod popup;

use anyhow::Result;
pub use keys::Hotkey;

/// Whether this system has it.
pub const AVAILABLE: bool = cfg!(windows);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub hotkey: Hotkey,
    /// Only reacts while `StarCitizen.exe` has the window in front.
    pub game_only: bool,
    /// Presses Enter to open the chat before pasting.
    pub open_chat: bool,
    /// Presses Enter after pasting, which sends the line.
    pub send: bool,
    /// Presses Enter once more after sending, so that the chat stays open.
    pub reopen_chat: bool,
    /// Where the popup was left, in pixels of the screen; `None` is at the
    /// bottom left of the game's monitor.
    pub position: Option<(i32, i32)>,
    /// Under the field while nothing happens.
    pub hint: String,
    /// Under the field while the text is worked on.
    pub sending: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Enter was pressed in the popup. To be answered with [`send`] or
    /// [`show_message`] and the same `id`.
    Submit { id: u64, text: String },
    /// The text was pasted into the game.
    Sent,
    /// It was not. The popup is open again with the text; a message for this
    /// `id` can follow.
    SendFailed { id: u64, reason: Failure },
    /// The player dragged the popup to another place.
    Moved { x: i32, y: i32 },
    /// What came of [`capture`]; `None` after Escape.
    Captured(Option<Hotkey>),
    /// What was pressed can't be a hotkey; waiting goes on.
    CaptureRejected,
    /// Whether the game in front runs as administrator and we don't: then
    /// Windows keeps our hotkey and our keys from it. Told when it changes.
    GameElevated(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The window the popup was opened over is gone.
    TargetGone,
    /// Windows did not let it come to the front again.
    FocusFailed,
    /// Another window came to the front before the text was pasted.
    FocusLost,
    /// The text could not be put on the clipboard.
    ClipboardFailed,
}

/// Starts the hook and the popup, with a new configuration if they run
/// already. `events` is called on their thread and must not wait. Returns once
/// they work or failed, which is not for a window's thread.
pub fn start(config: Config, events: impl Fn(Event) + Send + Sync + 'static) -> Result<()> {
    #[cfg(windows)]
    return popup::start(config, events);
    #[cfg(not(windows))]
    {
        drop((config, events));
        anyhow::bail!("quick input is only for Windows")
    }
}

/// Changes what runs: everything but `events`.
pub fn configure(config: Config) {
    #[cfg(windows)]
    popup::configure(config);
    #[cfg(not(windows))]
    drop(config);
}

/// Takes the hook away and closes the popup. Waits for its thread.
pub fn stop() {
    #[cfg(windows)]
    popup::stop();
}

/// As [`stop`], for the end of the program: gives back at once what a paste
/// borrowed of the clipboard, and waits for that.
pub fn quit() {
    #[cfg(windows)]
    popup::quit();
}

/// Pastes `text` into the window the popup was opened over. Ignored when the
/// [`Event::Submit`] with this `id` was given up meanwhile.
pub fn send(id: u64, text: String) {
    #[cfg(windows)]
    popup::send(id, text);
    #[cfg(not(windows))]
    drop((id, text));
}

/// Shows `message` under the field, for the submit `id` as in [`send`]. While
/// `busy` the field can't be changed; otherwise the player goes on.
pub fn show_message(id: u64, message: String, is_error: bool, busy: bool) {
    #[cfg(windows)]
    popup::show_message(id, message, is_error, busy);
    #[cfg(not(windows))]
    drop((id, message, is_error, busy));
}

/// The next keys pressed anywhere are reported as [`Event::Captured`] and go
/// nowhere else. Escape gives up. Only while it runs.
pub fn capture() {
    #[cfg(windows)]
    popup::capture(true);
}

pub fn cancel_capture() {
    #[cfg(windows)]
    popup::capture(false);
}
