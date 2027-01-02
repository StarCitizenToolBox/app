//! What sticks and pads do, in the game's tokens. Keyboard and mouse come
//! from the window's own events.

#[cfg(target_os = "linux")]
mod linux;
#[cfg_attr(not(windows), allow(dead_code))]
mod logic;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as system;
#[cfg(windows)]
use windows as system;

use anyhow::Result;
use sctoolbox_core::keybinding::ConnectedDevice;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Motion {
    /// A button, or a hat to a direction.
    Press,
    Release,
    /// An axis has another value.
    Turn {
        /// -1 to 1. Sticks as their driver has them; on pads up is positive.
        value: f32,
        /// It just went past half the way from where it rested.
        far: bool,
    },
    /// The device was unplugged; the event has no input.
    Gone,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub device: ConnectedDevice,
    /// The token's body: `button3`, `hat1_up`, `thumblx`.
    pub input: String,
    pub motion: Motion,
}

/// The sticks and pads of this computer, or a script's.
pub trait Hardware: Send + Sync {
    fn connected(&self) -> Result<Vec<ConnectedDevice>>;

    /// Calls `listener` from another thread until the capture is dropped.
    fn listen(&self, listener: Listener) -> Result<Capture>;

    /// Star Citizen writes its profile when it exits.
    fn game_is_running(&self) -> bool;
}

pub type Listener = Box<dyn Fn(Event) + Send + Sync>;

/// Listening ends when this goes.
pub struct Capture(Arc<Listening>);

impl Drop for Capture {
    fn drop(&mut self) {
        self.0.stopped.store(true, Ordering::Relaxed);
    }
}

/// What the backends' threads share.
pub struct Listening {
    stopped: AtomicBool,
    listener: Listener,
}

impl Listening {
    /// For backends: what they get to work with and what the caller keeps.
    pub fn start(listener: Listener) -> (Arc<Self>, Capture) {
        let listening = Arc::new(Self { stopped: AtomicBool::new(false), listener });
        (listening.clone(), Capture(listening))
    }

    pub fn goes_on(&self) -> bool {
        !self.stopped.load(Ordering::Relaxed)
    }

    pub fn emit(&self, device: &ConnectedDevice, input: impl Into<String>, motion: Motion) {
        if self.goes_on() {
            (self.listener)(Event { device: device.clone(), input: input.into(), motion });
        }
    }

    /// Until `time` is over or nobody listens any more.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn sleep(&self, time: Duration) {
        let end = Instant::now() + time;
        while self.goes_on()
            && let Some(left) = end.checked_duration_since(Instant::now())
        {
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
    }
}

/// This computer's devices.
pub struct System;

#[cfg(any(windows, target_os = "linux"))]
impl Hardware for System {
    fn connected(&self) -> Result<Vec<ConnectedDevice>> {
        system::connected()
    }

    fn listen(&self, listener: Listener) -> Result<Capture> {
        let (listening, capture) = Listening::start(listener);
        system::listen(listening)?;
        Ok(capture)
    }

    fn game_is_running(&self) -> bool {
        system::is_running("StarCitizen.exe")
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
impl Hardware for System {
    fn connected(&self) -> Result<Vec<ConnectedDevice>> {
        Ok(Vec::new())
    }

    fn listen(&self, _: Listener) -> Result<Capture> {
        anyhow::bail!("sticks and pads can't be read on this system")
    }

    fn game_is_running(&self) -> bool {
        false
    }
}
