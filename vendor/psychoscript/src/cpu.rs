//! The run's clock under `Clock::ThreadCpu`: the CPU time of the threads while they run it, so a busy machine, which
//! leaves a thread waiting for a core, never counts against the program. Each stretch of the run on a thread (a poll,
//! a stretch on its worker) reads that thread's clock as it starts and ends; what the thread does in between, for
//! other tasks, is not the run's.
//!
//! Nor are synchronous host calls, left out by their wall-clock duration: between two readings of the clock, the
//! program used at least the CPU time less the host calls' wall time, as the host can have used no more than that.
//! This can only count too little (a host call that sleeps, or whose thread waits for a core, is left out in full),
//! and the program then counts nothing for that interval, but never less than nothing. So that what it misses stays
//! bounded, the thread's whole CPU time, host calls included, ends the run at `WAIT_BACKSTOP` times the budget.
//!
//! Waiting on host calls takes no CPU time, so waits count on the wall clock instead, against a backstop of
//! `WAIT_BACKSTOP` times the timeout: a wait that never ends still ends the run.

use std::time::Duration;

use crate::thread_clock::ThreadClock;
use crate::time::Instant;

/// `Limits::slice_ms`: the stretch in progress, or `wall: None` while the run waits on the host.
///
/// On the wall clock, `wall` is `Some(at)` where the stretch began, moved on by the host calls since, so its elapsed
/// time is the stretch's own. Under `Clock::ThreadCpu`, `wall` is `Some(at)` where it began until `from` is read, once
/// the stretch has run `SLICE_SLACK` of the slice: the run's CPU time without host calls and with them
/// (`CpuMeter::read`). The stretch is measured from there, against the slice and, with host calls, `WAIT_BACKSTOP`
/// times it; `wall` is then `Some(at)` for the earliest it could be over either, as a thread uses no more CPU time
/// than passes, and the clock isn't read before. While waiting on the host (`wall: None`), no stretch is in progress.
pub(crate) struct Slice {
    pub(crate) from: Option<(Duration, Duration)>,
    pub(crate) wall: Option<Instant>,
}

impl Slice {
    /// Resets the stretch state in place, reusing its allocation.
    #[inline]
    pub(crate) fn reset(&mut self, wall: Option<Instant>) {
        self.from = None;
        self.wall = wall;
    }
}

/// What a run spent besides its active time, saved with its state so that a resume goes on from it rather than from
/// nothing: under `Limits::slice_ms`, how far the stretch in progress is, on the run's clock and, under
/// `Clock::ThreadCpu`, with host calls (none while it hasn't been measured); and under `Clock::ThreadCpu`, the run's
/// CPU time with host calls and its waits, which the backstops bound.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Carried {
    pub(crate) stretch: Duration,
    pub(crate) stretch_total: Duration,
    pub(crate) total: Duration,
    pub(crate) waited: Duration,
}

/// The part of the slice a stretch runs before its CPU time is measured (so that the many short ones never read the
/// thread's clock); what it used meanwhile isn't counted, so a stretch may run up to that much past the slice.
pub(crate) const SLICE_SLACK: u32 = 16;

/// How many times the budget a run may spend waiting on host calls, on the wall clock, or use with its host calls, on
/// the thread's clock.
pub(crate) const WAIT_BACKSTOP: u32 = 10;

/// The stretch in progress: the calling thread's CPU time and the wall clock at its last reading. Every stretch
/// enters, folds and leaves on the same thread, so it reads the calling thread's clock directly without duplicating or
/// allocating a cross-thread `ThreadClock` handle.
struct Mark {
    cpu: Duration,
    wall: Instant,
    #[cfg(debug_assertions)]
    thread: std::thread::ThreadId,
}

pub(crate) struct CpuMeter {
    /// CPU time used before the stretch in progress, and before the run was resumed, without host calls.
    used: Duration,
    /// CPU time used, before the run was resumed too, with host calls.
    total: Duration,
    /// The stretch in progress, or `None` between stretches (or if reading the thread clock failed).
    mark: Option<Mark>,
    /// The wall-clock time of the host calls since the last reading.
    host: Duration,
    /// Wall-clock time spent waiting on host calls, before the run was resumed too.
    waited: Duration,
    /// When the wait in progress began.
    wait_since: Option<Instant>,
    /// When the timer last armed for a wait fires.
    pub(crate) armed: Option<Instant>,
}

impl CpuMeter {
    /// A meter for a run that hasn't started: no time used, and no stretch in progress.
    pub(crate) fn new() -> Self {
        CpuMeter {
            used: Duration::ZERO,
            total: Duration::ZERO,
            mark: None,
            host: Duration::ZERO,
            waited: Duration::ZERO,
            wait_since: None,
            armed: None,
        }
    }

    /// Resets the meter to a fresh unstarted state in place, reusing its allocation.
    #[inline]
    pub(crate) fn reset(&mut self) {
        *self = Self::new();
    }

    /// Whether a stretch is currently active (has read the calling thread's CPU clock baseline).
    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        self.mark.is_some()
    }

    /// Accumulated CPU time without host calls as of the last reading.
    #[inline]
    pub(crate) fn used(&self) -> Duration {
        self.used
    }

    /// Accumulated CPU time with host calls as of the last reading.
    #[inline]
    pub(crate) fn total(&self) -> Duration {
        self.total
    }

    /// The run starts, having used `used`, and spent what `carried` says, before it was resumed.
    pub(crate) fn start(&mut self, used: Duration, carried: &Carried) {
        self.used = used;
        self.total = carried.total;
        self.waited = carried.waited;
    }

    /// Like [`enter`](Self::enter), reusing an already-sampled wall-clock `now`.
    pub(crate) fn enter_at(&mut self, now: Instant) {
        if let Some(since) = self.wait_since.take() {
            self.waited += now.saturating_duration_since(since);
        }
        if self.mark.is_none() {
            self.host = Duration::ZERO;
            if let Some(cpu) = ThreadClock::current_now() {
                self.mark = Some(Mark {
                    cpu,
                    wall: now,
                    #[cfg(debug_assertions)]
                    thread: std::thread::current().id(),
                });
            }
        }
    }

    /// A stretch of the run starts on the calling thread; a wait in progress ends.
    pub(crate) fn enter(&mut self) {
        if let Some(since) = self.wait_since.take() {
            self.waited += since.elapsed();
        }
        if self.mark.is_none() {
            self.host = Duration::ZERO;
            if let Some(cpu) = ThreadClock::current_now() {
                self.mark = Some(Mark {
                    cpu,
                    wall: Instant::now(),
                    #[cfg(debug_assertions)]
                    thread: std::thread::current().id(),
                });
            }
        }
    }

    /// The stretch on the calling thread ends; `waiting` when the run now waits on host calls.
    pub(crate) fn leave(&mut self, waiting: bool) {
        self.fold();
        self.mark = None;
        if waiting {
            self.wait_since = Some(Instant::now());
        }
    }

    /// A synchronous host call took `wall` on the wall clock, which the run's CPU time leaves out.
    pub(crate) fn host(&mut self, wall: Duration) {
        self.host += wall;
    }

    /// Adds the CPU time the stretch in progress used since its last reading, less its host calls' wall time.
    fn fold(&mut self) {
        let Some(mark) = &mut self.mark else {
            return;
        };
        #[cfg(debug_assertions)]
        debug_assert_eq!(
            mark.thread,
            std::thread::current().id(),
            "CpuMeter::fold called from a different thread than CpuMeter::enter"
        );
        let Some(now) = ThreadClock::current_now() else {
            return;
        };
        let spent = now.saturating_sub(mark.cpu);
        self.used += spent.saturating_sub(self.host);
        self.total += spent;
        self.host = Duration::ZERO;
        mark.cpu = now;
        mark.wall = Instant::now();
    }

    /// The CPU time the run used, without host calls and with them.
    pub(crate) fn read(&mut self) -> (Duration, Duration) {
        self.fold();
        (self.used, self.total)
    }

    /// The CPU time the run used without host calls, with them, and the wall-clock time it spent waiting on them.
    pub(crate) fn totals(&mut self) -> (Duration, Duration, Duration) {
        self.fold();
        (self.used, self.total, self.waited)
    }

    /// Wall-clock time spent in a wait on the calling thread, which used no CPU time meanwhile.
    pub(crate) fn waited(&mut self, wait: Duration) {
        self.waited += wait;
    }

    /// How much longer the run may wait on host calls under a timeout of `limit`.
    pub(crate) fn wait_left(&self, limit: Duration) -> Duration {
        (limit * WAIT_BACKSTOP).saturating_sub(self.waited)
    }

    /// Whether the run is over a timeout of `limit`: its CPU time, its CPU time with host calls past the backstop, or
    /// its waits past the backstop. The thread's clock is read only once the wall-clock time since its last reading
    /// could have taken the run over, as a thread can use no more CPU time than passes.
    pub(crate) fn over(&mut self, limit: Duration) -> bool {
        if self.wait_left(limit).is_zero() {
            return true;
        }
        let backstop = limit * WAIT_BACKSTOP;
        if let Some(mark) = &self.mark {
            let passed = mark.wall.elapsed();
            if self.used + passed < limit && self.total + passed < backstop {
                return false;
            }
        }
        let (used, total) = self.read();
        used >= limit || total >= backstop
    }
}
