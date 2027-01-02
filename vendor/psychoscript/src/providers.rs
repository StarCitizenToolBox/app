//! The host's clock and randomness, the reference host's time and random sources: a [`ClockProvider`] supplies the
//! wall-clock time and the local time zone that `Date` and `console.time` read, and a [`RandomProvider`] supplies
//! the bytes behind `Math.random`, `crypto.randomUUID` and `crypto.getRandomValues`.
//!
//! A runtime reads the host OS clock and the OS's random source ([`SystemClock`] and the default generator) unless
//! the host sets its own with [`Runtime::clock`](crate::Runtime::clock) and
//! [`Runtime::random`](crate::Runtime::random).

/// What supplies the current time and the local time zone: the reference host's clock.
///
/// The built-ins call it for `Date.now`, `new Date()`, `Date`'s local-time getters and constructors, and
/// `console.time`. It is the host's configuration, as its globals are: a run resumed from a saved state uses the
/// resuming runtime's provider, so a clock is never saved in a snapshot.
pub trait ClockProvider: Send + Sync {
    /// The current wall-clock time, in milliseconds since the Unix epoch.
    fn now_ms(&self) -> Result<f64, String>;

    /// The local time zone's offset from UTC at `utc_ms`, in milliseconds, east of UTC positive (for example
    /// `3_600_000.0` for UTC+1), and its designation such as `"UTC"` or `"PST"`.
    ///
    /// Must be deterministic for a given `utc_ms` (local-to-UTC conversion queries it twice). Non-finite offsets are
    /// treated as UTC (`0.0`) and finite offsets are clamped to `±64_800_000.0` ms (±18:00:00).
    ///
    /// The default is UTC, whatever the instant.
    fn utc_offset_ms(&self, _utc_ms: f64) -> (f64, String) {
        (0.0, "UTC".into())
    }
}

/// The host OS's clock, the default: the system time for `now_ms` and the host's time zone for `utc_offset_ms`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl ClockProvider for SystemClock {
    fn now_ms(&self) -> Result<f64, String> {
        Ok(crate::builtins::date::system_now_ms())
    }

    fn utc_offset_ms(&self, utc_ms: f64) -> (f64, String) {
        crate::builtins::date::system_utc_offset_ms(utc_ms)
    }
}

/// A clock that always reads the same instant and time zone, for a host that makes time deterministic.
#[derive(Clone, Debug)]
pub struct FixedClock {
    now_ms: f64,
    offset_ms: f64,
    designation: String,
}

impl FixedClock {
    /// The clock at `ms` milliseconds since the Unix epoch, in UTC.
    pub fn utc(ms: f64) -> Self {
        Self {
            now_ms: ms,
            offset_ms: 0.0,
            designation: "UTC".into(),
        }
    }

    /// The clock at `ms` milliseconds since the Unix epoch, in the zone `offset_ms` east of UTC and called
    /// `designation`.
    pub fn with_offset(ms: f64, offset_ms: f64, designation: impl Into<String>) -> Self {
        Self {
            now_ms: ms,
            offset_ms,
            designation: designation.into(),
        }
    }
}

impl ClockProvider for FixedClock {
    fn now_ms(&self) -> Result<f64, String> {
        Ok(self.now_ms)
    }

    fn utc_offset_ms(&self, _utc_ms: f64) -> (f64, String) {
        (self.offset_ms, self.designation.clone())
    }
}

/// A clock that refuses every read of the current time, for a host that makes wall-clock time an error the program
/// sees: `now_ms` fails with `message`, while `utc_offset_ms` stays UTC so deterministic dates (`new Date(0)`,
/// `Date.parse`) still work.
#[derive(Clone, Debug)]
pub struct DisabledClock {
    message: String,
}

impl DisabledClock {
    /// A clock whose reads of the current time fail with `message`.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl ClockProvider for DisabledClock {
    fn now_ms(&self) -> Result<f64, String> {
        Err(self.message.clone())
    }
}

/// What supplies random bytes: the reference host's random source, behind `Math.random`, `crypto.randomUUID` and
/// `crypto.getRandomValues`.
///
/// Like the clock, it is the host's configuration: a run resumed from a saved state uses the resuming runtime's
/// provider.
pub trait RandomProvider: Send + Sync {
    /// Fills `out` with random bytes.
    fn fill_bytes(&self, out: &mut [u8]) -> Result<(), String>;

    /// A random number from 0 (inclusive) to 1 (exclusive), as `Math.random` returns, from the same bytes
    /// `fill_bytes` gives: the high 53 bits of eight bytes interpreted as a little-endian `u64`.
    fn next_f64(&self) -> Result<f64, String> {
        let mut b = [0u8; 8];
        self.fill_bytes(&mut b)?;
        Ok(((u64::from_le_bytes(b) >> 11) as f64) * (1.0 / ((1u64 << 53) as f64)))
    }
}

/// Deterministic randomness from a seed, for a host that makes a run repeatable: SplitMix64, so the bytes depend only
/// on the seed. It is not `Clone`, so no copy can replay its bytes.
///
/// A `Runtime` shares its provider across all runs it starts (and across clones of that `Runtime`); create a fresh
/// `SeededRandom::new(seed)` per runtime when independent runs should replay the exact same stream.
#[derive(Debug)]
pub struct SeededRandom {
    state: std::sync::Mutex<u64>,
}

impl SeededRandom {
    /// A generator whose bytes depend only on `seed`.
    pub fn new(seed: u64) -> Self {
        Self {
            state: std::sync::Mutex::new(seed),
        }
    }
}

/// SplitMix64's step, one 64-bit output per state update.
fn next_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

impl RandomProvider for SeededRandom {
    fn fill_bytes(&self, out: &mut [u8]) -> Result<(), String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for chunk in out.chunks_mut(8) {
            let bytes = next_u64(&mut state).to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
        Ok(())
    }
}

/// A random source that refuses every call, for a host that makes randomness an error the program sees: a call
/// fails with `message`.
#[derive(Clone, Debug)]
pub struct DisabledRandom {
    message: String,
}

impl DisabledRandom {
    /// A source whose calls fail with `message`.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl RandomProvider for DisabledRandom {
    fn fill_bytes(&self, _: &mut [u8]) -> Result<(), String> {
        Err(self.message.clone())
    }

    fn next_f64(&self) -> Result<f64, String> {
        Err(self.message.clone())
    }
}
