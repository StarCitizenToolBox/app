//! The few things SCToolBox does with administrator rights.
//!
//! The app runs without them. For an [`Operation`] it starts its own executable
//! once more through the UAC prompt; that process does one batch and ends.
//!
//! What the elevated side assumes: whoever asks is not trusted. Any program of
//! the same user can start it with a request of its own (and a UAC prompt the
//! user may accept), so there are only the operations of the closed list, and
//! each is checked again there, on open handles instead of names.
//!
//! - The request goes through a named pipe and never through a file. The pipe
//!   has an unguessable name, exactly one instance and an access list; the app
//!   checks that the process on the other end is the one it started, the helper
//!   that the one it serves runs the same executable.
//! - Folders are opened and held, links below the game's folder refused, files
//!   replaced instead of written through (a hard link may lead elsewhere).
//! - Programs run only with the signature of their maker.
//!
//! The elevated process may belong to another account (a standard user with an
//! administrator's password, Windows 11's administrator protection). It never
//! touches `HKEY_CURRENT_USER`, `AppData` or other places of "the user".

mod error;
mod files;
mod game;
pub mod hosts;
mod operation;
#[cfg(windows)]
mod windows;
#[cfg_attr(not(windows), allow(dead_code))]
mod wire;

pub use error::{Error, Failure};
pub use files::{Route, rights_may_help, write_game_files};
pub use operation::{Done, FileChange, Invalid, MAX_TEXT, Operation};

use std::time::Duration;

/// Runs operations as administrator. [`Elevator`], or something else in tests.
pub trait Run {
    /// In order, with one prompt; stops at the first that fails. Takes as long
    /// as the user needs for the prompt: not for the UI thread.
    fn run(&self, operations: &[Operation]) -> Result<Vec<Done>, Error>;
}

#[derive(Debug, Clone)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Elevator {
    owner: isize,
    alias: Option<String>,
    timeout: Duration,
    allowed: Option<fn()>,
}

impl Default for Elevator {
    fn default() -> Self {
        Self { owner: 0, alias: None, timeout: Duration::from_secs(5 * 60), allowed: None }
    }
}

impl Elevator {
    /// The window (`HWND`) the prompt belongs to. Without one it may open
    /// behind others, as a blinking button in the taskbar.
    pub fn owner(mut self, window: isize) -> Self {
        self.owner = window;
        self
    }

    /// The package's execution alias, such as `SCToolBox.exe`. Used in the
    /// Store edition when it is there: a process started through it keeps the
    /// package's identity.
    pub fn execution_alias(mut self, name: impl Into<String>) -> Self {
        self.alias = Some(name.into());
        self
    }

    /// Done once the user said yes, before the operations.
    pub fn when_allowed(mut self, first: fn()) -> Self {
        self.allowed = Some(first);
        self
    }

    /// How long the operations may take once the prompt is answered.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl Run for Elevator {
    fn run(&self, operations: &[Operation]) -> Result<Vec<Done>, Error> {
        if !available() {
            return Err(Error::Unavailable);
        }
        operation::validate_all(operations).map_err(Error::Invalid)?;
        if operations.is_empty() {
            return Ok(Vec::new());
        }
        #[cfg(windows)]
        return windows::run(self, operations);
        #[cfg(not(windows))]
        Err(Error::Unavailable)
    }
}

/// Starts a program as administrator, after the user's yes, and doesn't wait for
/// it: the installer of a new version. Not for the UI thread either.
#[cfg_attr(not(windows), allow(unused_variables))]
pub fn start_program(program: &std::path::Path, arguments: &str, owner: isize) -> Result<(), Error> {
    #[cfg(windows)]
    return windows::open(program, arguments, owner);
    #[cfg(not(windows))]
    Err(Error::Unavailable)
}

/// Whether this system has elevation at all.
pub const fn available() -> bool {
    cfg!(windows)
}

/// Whether this process has administrator rights already.
pub fn is_elevated() -> bool {
    #[cfg(windows)]
    return windows::is_elevated();
    #[cfg(not(windows))]
    false
}

/// The name of the package the program is installed as, as from the Store.
pub fn package_family() -> Option<String> {
    #[cfg(windows)]
    return windows::package_family();
    #[cfg(not(windows))]
    None
}

/// The first thing in `main`, before windows, logs or settings: the exit code
/// when this process was started as the helper, `None` when it is the app.
///
/// ```no_run
/// if let Some(code) = sctoolbox_elevate::helper_main() {
///     std::process::exit(code);
/// }
/// ```
pub fn helper_main() -> Option<i32> {
    #[cfg(windows)]
    return windows::helper_main();
    #[cfg(not(windows))]
    None
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn elevation_is_unavailable_here() {
        let operation = Operation::SetNvmeSectorSize { enabled: true };
        assert!(matches!(Elevator::default().run(&[operation]), Err(Error::Unavailable)));
        assert!(!available() && !is_elevated());
        assert_eq!(helper_main(), None);
    }
}
