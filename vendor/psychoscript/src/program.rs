//! One run of a program, the counterpart of the reference's `runtime.program(...)`: nothing runs until it is driven,
//! and it is driven to its end, or to a suspend, on the calling thread or as a future.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use crate::exec;
use crate::offload;
use crate::run;
use crate::runtime::ProgramOptions;
use crate::snapshot::{self, Refusal, Snapshot};
use crate::time::Instant;
use crate::vm::Vm;
use crate::{Code, Interrupted, Outcome, Runtime};

enum State {
    Running(Box<Running>),
    /// Computing on the program's worker thread.
    Away,
    /// It ended before running: the program did not compile.
    Failed(Box<Outcome>),
    Done,
}

pub(crate) struct Running {
    pub vm: Vm,
    pub code: Arc<str>,
    /// The prototype of the program's body: `0` for a fresh run, past the boot modules' protos when the runtime
    /// has them.
    pub entry_proto: usize,
    /// Whether the program was compiled in erasable TypeScript mode.
    pub typescript: bool,
    started: bool,
    timer_armed: bool,
    /// Active time earlier runs of the same execution used, before a resume.
    pub active_before: Duration,
    /// What they spent besides, before a resume (see `cpu::Carried`).
    pub carried: crate::cpu::Carried,
    /// Back-edges until the next round trip, in the round-trip test mode.
    round_trip_every: u32,
    /// Round trips still to skip after one that saved a large state.
    skip: u32,
}

/// How a run ended: with its outcome, or suspended with its saved state.
#[derive(Clone, Debug)]
pub enum RunOutcome {
    Done(Outcome),
    Suspended(Suspended),
}

/// A suspended run: its state, which [`Runtime::resume`] continues, here or in another process built from the same
/// version.
#[derive(Clone, Debug)]
pub struct Suspended {
    pub state: Snapshot,
}

/// A call that keeps a run from suspending.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunningCall {
    /// The call's key, `<runId>:<callId>`.
    pub key: String,
    /// How the program names the function: `fetch`, `fs.readFile`, `api.issues.list`.
    pub path: String,
}

/// Why a suspend was refused: a host call that can't be detached is running, or the state can't be saved. The run
/// goes on untouched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuspendError {
    pub message: String,
    pub running: Vec<RunningCall>,
}

impl fmt::Display for SuspendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SuspendError {}

impl SuspendError {
    fn running(running: Vec<RunningCall>) -> Self {
        let paths: Vec<&str> = running.iter().map(|c| c.path.as_str()).collect();
        let verb = if paths.len() == 1 { "is" } else { "are" };
        Self {
            message: format!(
                "The run can't be suspended while {} {verb} running.",
                paths.join(", ")
            ),
            running,
        }
    }

    fn other(message: String) -> Self {
        Self {
            message,
            running: Vec::new(),
        }
    }
}

/// What a run shares with its suspenders: the pending request, the synchronous call in progress, and the answer.
#[derive(Default)]
pub struct Shared {
    pub(crate) requested: AtomicBool,
    /// Whether anyone can suspend the run, so synchronous calls only record themselves when it matters.
    watched: AtomicBool,
    inner: Mutex<Inner>,
    answered: Condvar,
}

#[derive(Default)]
struct Inner {
    /// `Some(max_bytes)` while a suspend waits for the run.
    request: Option<Option<usize>>,
    reply: Option<Result<RunOutcome, SuspendError>>,
    sync_call: Option<RunningCall>,
    waker: Option<Waker>,
    finished: Option<RunOutcome>,
}

// The outcomes kept here hold the host's metadata, which may nest at any depth: dropped without recursing.
impl Drop for Inner {
    fn drop(&mut self) {
        let reply = self.reply.take().and_then(Result::ok);
        for outcome in [self.finished.take(), reply].into_iter().flatten() {
            if let RunOutcome::Done(o) = outcome {
                o.metadata.discard();
            }
        }
    }
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_waker(&self, waker: &Waker) {
        if self.watched.load(Ordering::Relaxed) {
            self.lock().waker = Some(waker.clone());
        }
    }

    /// The pending request, if any: its byte limit.
    fn take_request(&self) -> Option<Option<usize>> {
        let mut inner = self.lock();
        let r = inner.request.take();
        if r.is_some() {
            self.requested.store(false, Ordering::Relaxed);
        }
        r
    }

    fn answer(&self, reply: Result<RunOutcome, SuspendError>) {
        self.lock().reply = Some(reply);
        self.answered.notify_all();
    }

    fn finish(&self, outcome: &RunOutcome) {
        let mut inner = self.lock();
        inner.finished = Some(outcome.clone());
        if inner.request.take().is_some() {
            inner.reply = Some(Ok(outcome.clone()));
        }
        self.requested.store(false, Ordering::Relaxed);
        drop(inner);
        self.answered.notify_all();
    }
}

impl crate::host::SuspendWatch for Shared {
    fn requested(&self) -> bool {
        self.requested.load(Ordering::Relaxed)
    }

    fn watched(&self) -> bool {
        self.watched.load(Ordering::Relaxed)
    }

    fn enter_sync(&self, key: String, path: String) {
        self.lock().sync_call = Some(RunningCall { key, path });
    }

    fn leave_sync(&self) {
        if self.watched.load(Ordering::Relaxed) {
            self.lock().sync_call = None;
        }
    }
}

/// Suspends a run from another thread, the counterpart of the reference's `program.suspend()`.
#[derive(Clone)]
pub struct Suspender(Arc<Shared>);

impl Suspender {
    /// Saves the run's state and stops it at its next step boundary; the run then returns the same
    /// [`RunOutcome::Suspended`]. It waits for the run to start and to reach that boundary. It fails with a
    /// [`SuspendError`], leaving the run running, while a host call that can't be suspended is in progress (a
    /// synchronous one, an async one that isn't idempotent, a durable one still in `start`, or one holding host
    /// functions), or when the state can't be saved or takes more than `max_bytes`. A run that already ended gives
    /// its outcome.
    pub fn suspend(&self, max_bytes: Option<usize>) -> Result<RunOutcome, SuspendError> {
        let shared = &self.0;
        let mut inner = shared.lock();
        if let Some(done) = &inner.finished {
            return Ok(done.clone());
        }
        if let Some(call) = &inner.sync_call {
            return Err(SuspendError::running(vec![call.clone()]));
        }
        inner.request = Some(max_bytes);
        inner.reply = None;
        shared.requested.store(true, Ordering::Relaxed);
        if let Some(w) = inner.waker.take() {
            w.wake();
        }
        loop {
            if let Some(reply) = inner.reply.take() {
                return reply;
            }
            if let Some(done) = &inner.finished {
                return Ok(done.clone());
            }
            if let Some(call) = &inner.sync_call {
                let call = call.clone();
                inner.request = None;
                shared.requested.store(false, Ordering::Relaxed);
                return Err(SuspendError::running(vec![call]));
            }
            inner = shared
                .answered
                .wait_timeout(inner, Duration::from_millis(5))
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
    }
}

/// A program ready to run once. Holds a clone of its [`Runtime`], so it is `'static`. Dropping it interrupts the run
/// and cancels every host call in flight.
pub struct Program {
    rt: Runtime,
    state: State,
    shared: Arc<Shared>,
    /// Driven as a future with offloading enabled, so a long stretch of compute moves to a worker thread instead of
    /// holding the executor's.
    offload: bool,
    worker: Option<offload::Worker>,
    /// The stretch of compute in progress continues on the worker.
    move_away: bool,
    /// A session's run, which stays when it stops, for the session's next call (`session.rs`).
    session: bool,
    /// True while driving `Session::start` / `LiveSession::start` top-level initialization, whose synthetic
    /// `Value::Undef` (`"null"`) outcome never returns a user JSON result and skips `Limits::max_result_bytes`.
    session_starting: bool,
}

impl Program {
    /// Compiles the program and sets up its globals; nothing runs yet.
    pub(crate) fn new(rt: &Runtime, code: Code<'_>, options: &ProgramOptions) -> Self {
        let started = run::start(rt, code, options);
        let state = match started {
            Ok(r) => State::Running(r),
            Err(outcome) => State::Failed(outcome),
        };
        Self::with(rt.clone(), state)
    }

    fn with(rt: Runtime, mut state: State) -> Self {
        let shared = Arc::<Shared>::default();
        if let State::Running(r) = &mut state {
            r.vm.host.shared = shared.clone();
        }
        Self {
            rt,
            state,
            shared,
            offload: false,
            worker: None,
            move_away: false,
            session: false,
            session_starting: false,
        }
    }

    /// A program continuing a suspended run's state, checked against this runtime.
    pub(crate) fn resume(rt: &Runtime, state: &Snapshot) -> Result<Self, snapshot::SnapshotError> {
        let running = restore(rt, state)?;
        if running.vm.session.is_some() {
            return Err(snapshot::SnapshotError::new(
                "This state is a session's: restore it with Runtime::restore_session.",
            ));
        }
        Ok(Self::with(rt.clone(), State::Running(running)))
    }

    /// A session's run of `code`, whose top level runs on the first [`Program::drive_session`].
    pub(crate) fn session(rt: &Runtime, code: Code<'_>, options: &ProgramOptions) -> Self {
        let mut program = Self::new(rt, code, options);
        program.session = true;
        if let State::Running(r) = &mut program.state {
            r.vm.session = Some(Box::default());
        }
        program
    }

    /// A single-thread live session's run of `code`, with `Vm::live` initialized before top-level
    /// execution so direct host functions called during startup can root values and register local
    /// closures immediately.
    pub(crate) fn live_session(rt: &Runtime, code: Code<'_>, options: &ProgramOptions) -> Self {
        let mut program = Self::session(rt, code, options);
        if let State::Running(r) = &mut program.state {
            r.vm.live = Some(Box::new(crate::live_session::LiveRoots::new()));
        }
        program
    }

    /// A session's run continuing from its saved state, checked against this runtime.
    pub(crate) fn restore_session(
        rt: &Runtime,
        state: &Snapshot,
    ) -> Result<Self, snapshot::SnapshotError> {
        let running = restore(rt, state)?;
        if running.vm.session.is_none() {
            return Err(snapshot::SnapshotError::new(
                "This state is a run's, not a session's: resume it with Runtime::resume.",
            ));
        }
        let mut program = Self::with(rt.clone(), State::Running(running));
        program.session = true;
        Ok(program)
    }

    /// A session's run, unless it failed to compile.
    pub(crate) fn session_vm(&mut self) -> Option<&mut Vm> {
        match &mut self.state {
            State::Running(r) => Some(&mut r.vm),
            _ => None,
        }
    }

    /// Shared reference to a session's VM, unless it failed to compile.
    pub(crate) fn session_vm_ref(&self) -> Option<&Vm> {
        match &self.state {
            State::Running(r) => Some(&r.vm),
            _ => None,
        }
    }

    /// Drives a session's run, as [`Program::run`] does, through its top level or a call `start` sets up, with the
    /// run's limits counting from now; it stays for the next call. Returns how the top level or the call ended.
    pub(crate) fn drive_session(&mut self, start: impl FnOnce(&mut Vm)) -> Outcome {
        let probe = 0u8;
        match &mut self.state {
            State::Failed(outcome) => return (**outcome).clone(),
            State::Running(r) => {
                r.started = false;
                r.timer_armed = false;
                r.active_before = Duration::ZERO;
                r.carried = Default::default();
                r.vm.start = Instant::now();
                r.vm.start_cpu_meter();
                r.vm.slice = None;
                // Each call gets the whole step budget, as it gets the whole timeout.
                r.vm.start_step_budget();
                r.vm.stack_base = &probe as *const u8 as usize;
                r.vm.stack_budget = run::RUN_STACK_BUDGET;
                if r.vm.fatal.is_none() {
                    start(&mut r.vm);
                }
            }
            State::Away | State::Done => unreachable!("a session's run stays"),
        }
        let ended = exec::block_on(std::future::poll_fn(|cx| self.advance(cx)));
        let State::Running(r) = &mut self.state else {
            unreachable!("a session's run stays")
        };
        // The top level ran: what runs next comes from the calls.
        r.mark_resumed();
        let outcome = match ended {
            Some(Ok(RunOutcome::Done(outcome))) => outcome,
            Some(_) => unreachable!("a session's run is neither suspended nor dropped"),
            None => {
                r.vm.fatal = Some((crate::DiagnosticKind::ExecutionFailure, CANNOT_WAIT.into()));
                run::outcome(&mut r.vm, &r.code)
            }
        };
        // The run now waits for its next call: where a run that waits collects.
        if r.vm.fatal.is_none() {
            r.vm.gc_idle();
        }
        outcome
    }

    /// Drives a session's synthetic startup (`Session::start` / `LiveSession::start`), skipping
    /// `Limits::max_result_bytes` on its synthetic `Value::Undef` (`"null"`) outcome while still enforcing it on
    /// subsequent calls and module evaluations.
    pub(crate) fn drive_session_start_guarded(&mut self) -> Outcome {
        self.session_starting = true;
        let outcome = self.drive_session_guarded(|_| {});
        self.session_starting = false;
        outcome
    }

    /// Drives a session's run, turning a panic in host or interpreter code into an `ExecutionFailure` that leaves the
    /// session failed: it can't go on in a torn state, and saving it is refused.
    pub(crate) fn drive_session_guarded(&mut self, start: impl FnOnce(&mut Vm)) -> Outcome {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.drive_session(start))) {
            Ok(outcome) => outcome,
            Err(_) => {
                const MESSAGE: &str = "The host panicked during a session call.";
                let metadata = match self.session_vm() {
                    Some(vm) => {
                        vm.fatal.get_or_insert_with(|| {
                            (crate::DiagnosticKind::ExecutionFailure, MESSAGE.into())
                        });
                        vm.host.run.metadata()
                    }
                    None => crate::Data::Null,
                };
                Outcome {
                    result: Err(crate::run::diagnostic(
                        crate::DiagnosticKind::ExecutionFailure,
                        MESSAGE.into(),
                    )),
                    warnings: Vec::new(),
                    logs: Vec::new(),
                    truncated: false,
                    metadata,
                }
            }
        }
    }

    /// The native stack this program's runtime gives compiling a module in place.
    pub(crate) fn compile_stack_bytes(&self) -> usize {
        self.rt.setup().compile_stack_bytes
    }

    /// A session's state between its calls, which [`Program::restore_session`] continues.
    pub(crate) fn save_session(&self) -> Result<Snapshot, SuspendError> {
        let State::Running(r) = &self.state else {
            return Err(SuspendError::other(
                "The session failed to compile, so it can't be saved.".into(),
            ));
        };
        if let Some((_, message)) = &r.vm.fatal {
            return Err(SuspendError::other(format!(
                "The session failed, so it can't be saved: {message}"
            )));
        }
        let capture = snapshot::Capture {
            code: &r.code,
            typescript: r.typescript,
            active: Duration::ZERO,
            carried: Default::default(),
        };
        check_suspend_blockers(&r.vm)?;
        snapshot::capture(&r.vm, &capture).map_err(|refusal| refused(&r.vm, refusal))
    }

    /// What suspends this run from another thread.
    pub fn suspender(&self) -> Suspender {
        self.shared.watched.store(true, Ordering::Relaxed);
        Suspender(self.shared.clone())
    }

    /// Runs the program to its end on the calling thread, blocking on asynchronous host work. A host call can
    /// interrupt the run instead ([`HostFunction`](crate::HostFunction)). A program suspended through a
    /// [`Suspender`] needs [`Program::run_resumable`], which returns its state; this one reports a failure.
    pub fn run(self) -> Result<Outcome, Interrupted> {
        self.run_resumable().map(done_or_suspended)
    }

    /// Runs the program as a future on any executor. Asynchronous host calls run on that executor; a timeout wakes
    /// the run from a shared timer thread. Dropping the future interrupts the run and every host call in flight. A
    /// stretch of compute longer than a millisecond continues on a worker thread, unless [`Runtime::offload`] is
    /// `false`, so the executor's thread is free meanwhile; every host function, namespace and accessor still runs on
    /// the executor.
    pub async fn run_async(self) -> Result<Outcome, Interrupted> {
        self.run_resumable_async().await.map(done_or_suspended)
    }

    /// Runs the program to its end or until a [`Suspender`] stops it, on the calling thread.
    pub fn run_resumable(mut self) -> Result<RunOutcome, Interrupted> {
        exec::block_on(std::future::poll_fn(|cx| self.advance(cx)))
            .unwrap_or_else(|| self.cannot_wait())
    }

    /// Ends a run waiting on the calling thread, which can't wait (wasm32), with an `ExecutionFailure`.
    fn cannot_wait(&mut self) -> Result<RunOutcome, Interrupted> {
        let State::Running(mut r) = std::mem::replace(&mut self.state, State::Done) else {
            unreachable!("only a running program waits")
        };
        crate::host::abandon_pending_block(&mut r.vm);
        r.vm.fatal = Some((crate::DiagnosticKind::ExecutionFailure, CANNOT_WAIT.into()));
        let outcome = RunOutcome::Done(run::finish(*r));
        self.shared.finish(&outcome);
        Ok(outcome)
    }

    /// [`Program::run_resumable`] as a future, which moves long stretches of compute as [`Program::run_async`] does
    /// unless [`Runtime::offload`] was set to `false`.
    pub async fn run_resumable_async(mut self) -> Result<RunOutcome, Interrupted> {
        self.offload = cfg!(target_arch = "wasm32") || self.rt.setup().offload;
        std::future::poll_fn(|cx| self.advance(cx)).await
    }

    fn advance(&mut self, cx: &mut Context<'_>) -> Poll<Result<RunOutcome, Interrupted>> {
        // Under `Clock::ThreadCpu`, a poll with the run at hand is a stretch of it on this thread (see `cpu.rs`).
        if let State::Running(r) = &mut self.state
            && let Some(c) = &mut r.vm.cpu
        {
            c.enter();
        }
        let poll = self.poll_run(cx);
        if let State::Running(r) = &mut self.state
            && let Some(c) = &mut r.vm.cpu
        {
            c.leave(poll.is_pending());
        }
        poll
    }

    fn poll_run(&mut self, cx: &mut Context<'_>) -> Poll<Result<RunOutcome, Interrupted>> {
        let probe = 0u8;
        if let State::Failed(_) = self.state {
            let State::Failed(outcome) = std::mem::replace(&mut self.state, State::Done) else {
                unreachable!()
            };
            let outcome = RunOutcome::Done(*outcome);
            self.shared.finish(&outcome);
            return Poll::Ready(Ok(outcome));
        }
        loop {
            // Back from a stretch of compute on the worker, or still away running its host code.
            let computed = matches!(self.state, State::Away);
            if computed {
                let Some(worker) = &mut self.worker else {
                    unreachable!("a run is only away on its worker")
                };
                match worker.poll(cx) {
                    Poll::Ready(mut r) => {
                        if let Some(c) = &mut r.vm.cpu {
                            c.enter();
                        }
                        self.state = State::Running(r);
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }
            let State::Running(r) = &mut self.state else {
                return Poll::Pending;
            };
            if !computed {
                // Between jobs no native frame of the run is on the stack, so it may continue from wherever it is polled.
                r.vm.stack_base = &probe as *const u8 as usize;
                r.vm.stack_budget = run::RUN_STACK_BUDGET;
                // Under `Clock::Wall` + `slice_ms`, time spent waiting on a cooperative `Returned::Block` future is
                // host wait time, not part of the compute slice.
                if let Some(pb) = r.vm.pending_block.as_deref_mut()
                    && r.vm.cpu.is_none()
                {
                    let elapsed = pb.wall_since.elapsed();
                    pb.wall_since = Instant::now();
                    if let Some(s) = r.vm.slice.as_deref_mut()
                        && let Some(w) = &mut s.wall
                    {
                        *w += elapsed;
                    }
                }
                if r.vm.check_time().is_err() {
                    crate::host::abandon_pending_block(&mut r.vm);
                    break;
                }
                let waiting_block =
                    r.vm.pending_block
                        .as_ref()
                        .is_some_and(|pb| pb.result.is_none());
                if self.offload && !waiting_block {
                    r.vm.host.offload().at = Some(Instant::now() + offload::OFFLOAD_AFTER);
                }
                if !r.started {
                    r.started = true;
                    r.vm.start = Instant::now()
                        .checked_sub(r.active_before)
                        .unwrap_or_else(Instant::now);
                    if let Some(c) = &mut r.vm.cpu {
                        c.start(r.active_before, &r.carried);
                        // A run a round trip swapped in mid-poll starts its stretch here.
                        c.enter();
                    }
                    r.vm.slice_start(&r.carried);
                    if round_trips(&self.shared, &r.vm) {
                        r.vm.start_roundtrip(r.round_trip_every);
                    }
                    snapshot::restart_calls(&mut r.vm);
                    if r.vm.frames.is_empty() && !r.resumed() {
                        r.vm.cooperative_block = true;
                        run::call_main(&mut r.vm, r.entry_proto);
                        r.vm.cooperative_block = false;
                    }
                }
                let span = r.vm.host_span();
                let ready = r.vm.host.tasks.poll_ready();
                r.vm.end_host_span(span);
                for (p, s) in ready {
                    r.vm.host.settled(p);
                    if let crate::host::Settlement::Interrupted = s {
                        crate::host::interrupt(&mut r.vm);
                    }
                    r.vm.inbox.push_back((p, s));
                }
                if r.vm.fatal.is_some() {
                    crate::host::abandon_pending_block(&mut r.vm);
                    break;
                }
                if r.vm
                    .pending_block
                    .as_ref()
                    .is_none_or(|pb| pb.result.is_some())
                {
                    let away = std::mem::take(&mut self.move_away);
                    if let Some(worker) = self.worker.as_ref().filter(|_| away) {
                        r.vm.host.offload().at = None;
                        let State::Running(mut r) = std::mem::replace(&mut self.state, State::Away)
                        else {
                            unreachable!()
                        };
                        if let Some(c) = &mut r.vm.cpu {
                            c.leave(false);
                        }
                        worker.compute(r);
                        continue;
                    }
                    r.vm.cooperative_block = true;
                    let _ = r.vm.continue_frames();
                    if !r.vm.suspended && r.vm.pending_block.is_none() {
                        let _ = r.vm.drive();
                    }
                    r.vm.cooperative_block = false;
                    if r.vm.pending_block.is_none() {
                        // The stop for the host is a safe point: a step that came due on the way finishes here.
                        if r.vm.gc_pending() && r.vm.fatal.is_none() {
                            r.vm.gc_point();
                        }
                        // And where a run that waits collects, in time it was not going to use.
                        if r.vm.fatal.is_none() && r.vm.outcome.is_none() && !r.vm.suspended {
                            r.vm.gc_idle();
                        }
                        if r.vm.heap_meter.is_some()
                            && r.vm.fatal.is_none()
                            && r.vm.outcome.is_none()
                        {
                            r.vm.heap_point(0);
                            if !r.vm.suspended {
                                r.vm.heap_wait();
                            }
                        }
                        #[cfg(feature = "gc-stats")]
                        r.vm.publish_stats();
                    }
                }
                if let Some(o) = &mut r.vm.host.offload {
                    o.at = None;
                }
            }
            // A synchronous `Returned::Block` future waiting cooperatively on the driving thread: poll it here without
            // checkpointing, round-tripping, or running microtasks until it resolves.
            if r.vm.pending_block.is_some() {
                r.vm.host.tasks.set_parent(Some(cx.waker()));
                let span = r.vm.host_span();
                let poll =
                    r.vm.pending_block
                        .as_deref_mut()
                        .expect("pending_block")
                        .work
                        .as_mut()
                        .poll(cx);
                r.vm.end_host_span(span);
                match poll {
                    Poll::Ready(res) => {
                        r.vm.suspended = false;
                        if let Some(pb) = r.vm.pending_block.as_deref_mut() {
                            pb.result = Some(res);
                        }
                        continue;
                    }
                    Poll::Pending => {
                        if let Some(pb) = r.vm.pending_block.as_deref_mut() {
                            pb.wall_since = Instant::now();
                        }
                        arm_timeout(r);
                        if r.vm.host.tasks.has_ready() {
                            continue;
                        }
                        return Poll::Pending;
                    }
                }
            }
            // The run stopped: the reference's driver starts the host calls queued so far, unless the heap is over its
            // limit.
            let over = matches!(
                r.vm.fatal,
                Some((crate::DiagnosticKind::MemoryLimitExceeded, _))
            );
            if !r.vm.host.queued.is_empty() && !over {
                crate::host::launch(&mut r.vm);
                if r.vm.outcome.is_none() && r.vm.fatal.is_none() && !r.vm.suspended {
                    continue;
                }
            }
            if r.vm.outcome.is_some() || r.vm.fatal.is_some() {
                break;
            }
            // A stop to move only: the stretch continues on the worker, and the next one starts here again. A suspend at
            // the same stop goes first.
            if r.vm.suspended
                && r.vm
                    .host
                    .offload
                    .as_mut()
                    .is_some_and(|o| std::mem::take(&mut o.due))
                && !self.shared.requested.load(Ordering::Relaxed)
            {
                r.vm.suspended = false;
                r.vm.suspend_wanted = false;
                // A browser has no threads to move to: the run yields to its executor instead, which polls it
                // again to continue, so a host on one thread can bound and interleave long stretches of compute.
                #[cfg(target_arch = "wasm32")]
                {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    if self.worker.is_none() {
                        self.worker = offload::Worker::spawn().ok();
                    }
                    self.move_away = self.worker.is_some();
                    self.offload = self.move_away;
                    continue;
                }
            }
            if r.vm.suspended {
                match self.checkpoint() {
                    Some(done) => return Poll::Ready(Ok(done)),
                    None => continue,
                }
            }
            let State::Running(r) = &mut self.state else {
                return Poll::Pending;
            };
            if r.vm.host.tasks.has_ready() {
                continue;
            }
            if round_trips(&self.shared, &r.vm) && !r.vm.host.calls.is_empty() {
                // A host stop: save and restore before waiting.
                r.vm.suspend_wanted = true;
                r.vm.suspended = true;
                if let Some(done) = self.checkpoint() {
                    return Poll::Ready(Ok(done));
                }
                let State::Running(r) = &mut self.state else {
                    return Poll::Pending;
                };
                r.vm.suspended = false;
                r.vm.suspend_wanted = false;
            }
            let State::Running(r) = &mut self.state else {
                return Poll::Pending;
            };
            r.vm.host.tasks.set_parent(Some(cx.waker()));
            self.shared.set_waker(cx.waker());
            if self.shared.requested.load(Ordering::Relaxed) {
                continue;
            }
            arm_timeout(r);
            // A task may have finished between the poll and handing over the waker.
            if r.vm.host.tasks.has_ready() {
                continue;
            }
            return Poll::Pending;
        }
        // A session's run stays for its next call; an interruption leaves it failed.
        if self.session {
            let State::Running(r) = &mut self.state else {
                unreachable!()
            };
            return Poll::Ready(Ok(RunOutcome::Done(run::outcome_for(
                &mut r.vm,
                &r.code,
                !self.session_starting,
            ))));
        }
        let State::Running(r) = std::mem::replace(&mut self.state, State::Done) else {
            unreachable!()
        };
        if r.vm.host.interrupted {
            drop(r);
            self.shared
                .finish(&RunOutcome::Done(run::failed_interrupted()));
            return Poll::Ready(Err(Interrupted));
        }
        let outcome = RunOutcome::Done(run::finish(*r));
        self.shared.finish(&outcome);
        Poll::Ready(Ok(outcome))
    }

    /// The run stopped at a safe point: answer a suspend, or make a round trip. Returns the outcome when the run is
    /// suspended for good; otherwise the run goes on.
    fn checkpoint(&mut self) -> Option<RunOutcome> {
        let State::Running(r) = &mut self.state else {
            return None;
        };
        r.vm.suspended = false;
        r.vm.suspend_wanted = false;
        // The reference hands queued calls to its driver at every stop, before anyone can suspend the run.
        crate::host::launch(&mut r.vm);
        let request = self.shared.take_request();
        if request.is_none() {
            if r.skip > 0 {
                r.skip -= 1;
                return None;
            }
            // Transparent round-trip mode skips points holding un-restorable live host calls,
            // active suspend guards, or streaming-response accessors (which become Lost on resume).
            if r.vm.host.calls.iter().any(|c| c.path.is_none()) || r.vm.host.has_roundtrip_blocker()
            {
                r.round_trip_every = r.round_trip_every.saturating_mul(2).min(ROUNDTRIP_MAX);
                return None;
            }
        }
        let (used, carried) = r.vm.budget_used();
        let active = used.max(r.active_before);
        let captured = snapshot::capture(
            &r.vm,
            &snapshot::Capture {
                code: &r.code,
                typescript: r.typescript,
                active,
                carried,
            },
        );
        match request {
            Some(max_bytes) => {
                let result = captured
                    .map_err(|refusal| refused(&r.vm, refusal))
                    .and_then(|state| {
                        // A live response body or an active guard the state still reaches would resume without it.
                        check_suspend_blockers(&r.vm)?;
                        let size = snapshot::to_bytes(&state).len();
                        match max_bytes {
                            Some(max) if size > max => Err(SuspendError::other(format!(
                                "The run's state takes {size} bytes, more than the {max}-byte limit, so it couldn't be suspended."
                            ))),
                            _ => Ok(state),
                        }
                    });
                match result {
                    Ok(state) => {
                        let outcome = RunOutcome::Suspended(Suspended { state });
                        self.detach();
                        self.shared.answer(Ok(outcome.clone()));
                        self.shared.finish(&outcome);
                        Some(outcome)
                    }
                    Err(e) => {
                        self.shared.answer(Err(e));
                        None
                    }
                }
            }
            None => {
                // The round-trip test mode: continue from the state, in a brand-new VM.
                let Ok(state) = captured else {
                    return None;
                };
                // Already checked before capture when `request.is_none()`.
                let bytes = snapshot::to_bytes(&state);
                // A large state skips the next round trips in proportion to its size, as the reference's round-trip
                // mode does (at a quarter of its rate, to keep more points): a deep or heavy run still round-trips
                // its large states without paying for it at every point.
                let saved = r.vm.heap.len().saturating_sub(r.vm.snapshot_base.heap);
                let skip = (saved / 800 + bytes.len() / 400_000) as u32;
                let state = snapshot::from_bytes(&bytes).ok()?;
                match restore(&self.rt, &state) {
                    Ok(mut fresh) => {
                        fresh.vm.host.shared = self.shared.clone();
                        // A round trip is not a pause: the run's clock keeps its start, which the header would
                        // round to whole milliseconds.
                        fresh.active_before = used;
                        // Twice as long each time, so a long loop takes a few round trips, not thousands.
                        fresh.round_trip_every =
                            r.round_trip_every.saturating_mul(2).min(ROUNDTRIP_MAX);
                        fresh.skip = skip;
                        self.detach();
                        self.state = State::Running(fresh);
                        None
                    }
                    Err(e) => {
                        let State::Running(r) = &mut self.state else {
                            return None;
                        };
                        r.vm.fatal = Some((
                            crate::DiagnosticKind::ExecutionFailure,
                            format!("Round trip failed: {}", e.message),
                        ));
                        None
                    }
                }
            }
        }
    }

    /// Detaches the run's calls before its state is dropped for a suspend: idempotent calls are interrupted, durable
    /// ones are left running, and each sees that the run is suspending.
    fn detach(&mut self) {
        let State::Running(r) = &mut self.state else {
            return;
        };
        r.vm.host.suspending.store(true, Ordering::Relaxed);
        for call in &r.vm.host.calls {
            call.detached.store(true, Ordering::Relaxed);
        }
        r.vm.host.calls.clear();
        r.vm.host.tasks.clear();
    }
}

/// Arms the shared timer thread for `r`'s `timeout_ms` while the run waits on the host.
fn arm_timeout(r: &mut Running) {
    if let Some(ms) = r.vm.limits.timeout_ms {
        match &mut r.vm.cpu {
            None if !r.timer_armed => {
                r.timer_armed = true;
                exec::wake_at(
                    r.vm.start + Duration::from_millis(ms),
                    &r.vm.host.tasks.parent_waker(),
                );
            }
            // Waits count on the wall clock: wake the run where this one would pass the backstop, unless a
            // timer armed for an earlier wait is still to fire, which wakes it sooner.
            Some(c) => {
                let now = Instant::now();
                if c.armed.is_none_or(|at| at <= now) {
                    let at = now + c.wait_left(Duration::from_millis(ms));
                    c.armed = Some(at);
                    exec::wake_at(at, &r.vm.host.tasks.parent_waker());
                }
            }
            None => {}
        }
    }
}

impl Drop for Program {
    /// A run away on its worker is asked to stop at its next safe point and comes back, so it ends here, where its
    /// host calls are cancelled.
    fn drop(&mut self) {
        if let State::Running(r) = &mut self.state {
            crate::host::abandon_pending_block(&mut r.vm);
        }
        let Some(mut worker) = self.worker.take() else {
            return;
        };
        if let State::Away = self.state {
            self.shared.requested.store(true, Ordering::Relaxed);
            drop(worker.reclaim());
        }
    }
}

const CANNOT_WAIT: &str = "The run waits for asynchronous host work, which a synchronous run can't wait for on \
                           wasm32: drive it as a future, with `execute_async` or `run_async`.";

/// Refuses a suspend (or a save) when the run still reaches a live response body or an active guard: the state
/// would resume without the data or the resource.
fn check_suspend_blockers(vm: &Vm) -> Result<(), SuspendError> {
    let blockers = crate::host::suspend_blockers(vm);
    if !blockers.responses.is_empty() {
        return Err(SuspendError::other(format!(
            "The run can't be suspended while it holds a response from {} whose body is still live.",
            blockers.responses.join(", ")
        )));
    }
    if !blockers.guards.is_empty() {
        return Err(SuspendError::other(format!(
            "The run can't be suspended while it holds an active resource: {}.",
            blockers.guards.join(", ")
        )));
    }
    Ok(())
}

/// Why the run's state couldn't be saved.
fn refused(vm: &Vm, refusal: Refusal) -> SuspendError {
    match refusal {
        Refusal::Running(calls) => SuspendError::running(
            calls
                .into_iter()
                .map(|(call, path)| RunningCall {
                    key: vm.host.key(call),
                    path,
                })
                .collect(),
        ),
        Refusal::Other(message) => {
            SuspendError::other(format!("The run's state couldn't be saved: {message}"))
        }
    }
}

fn done_or_suspended(o: RunOutcome) -> Outcome {
    match o {
        RunOutcome::Done(o) => o,
        RunOutcome::Suspended(_) => run::failed_suspended(),
    }
}

/// Rebuilds a suspended run in a fresh VM of this runtime.
#[cfg(all(test, feature = "compiler"))]
impl Program {
    /// Polls the run once on this thread; whether it is waiting rather than finished.
    pub(crate) fn poll_once(&mut self) -> bool {
        self.advance(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    }

    pub(crate) fn vm(&mut self) -> &mut Vm {
        match &mut self.state {
            State::Running(r) => &mut r.vm,
            _ => panic!("not running"),
        }
    }

    /// The run's state as a suspend would save it now.
    pub(crate) fn capture(&self) -> Snapshot {
        let State::Running(r) = &self.state else {
            panic!("not running");
        };
        let c = snapshot::Capture {
            code: &r.code,
            typescript: r.typescript,
            active: Duration::ZERO,
            carried: Default::default(),
        };
        snapshot::capture(&r.vm, &c).unwrap_or_else(|_| panic!("the state can't be saved"))
    }
}

fn restore(rt: &Runtime, state: &Snapshot) -> Result<Box<Running>, snapshot::SnapshotError> {
    let restored = snapshot::header(state)?;
    let (active, carried) = (restored.active, restored.carried);
    let mut started = run::start_for_resume(rt, restored)?;
    snapshot::restore(&mut started.running.vm, state, &started.bytecode)?;
    started.running.vm.rebudget();
    let mut r = started.running;
    r.active_before = active;
    r.carried = carried;
    // The program's body already started: what runs next comes from the saved frames and jobs.
    r.mark_resumed();
    Ok(r)
}

impl Running {
    pub fn new(vm: Vm, code: Arc<str>, typescript: bool) -> Self {
        Self::new_with_entry(vm, code, 0, typescript)
    }

    /// A run whose body is prototype `entry_proto` of the VM's tables.
    pub fn new_with_entry(vm: Vm, code: Arc<str>, entry_proto: usize, typescript: bool) -> Self {
        Self {
            vm,
            code,
            entry_proto,
            typescript,
            started: false,
            timer_armed: false,
            active_before: Duration::ZERO,
            carried: Default::default(),
            round_trip_every: ROUNDTRIP_TICKS,
            skip: 0,
        }
    }

    fn resumed(&self) -> bool {
        self.vm.resumed
    }

    fn mark_resumed(&mut self) {
        self.vm.resumed = true;
    }
}

/// Round-trip mode leaves alone a program that has a `Suspender` (its owner suspends it) and
/// non-snapshotable `LiveSession` runs.
fn round_trips(shared: &Shared, vm: &Vm) -> bool {
    roundtrip() && !shared.watched.load(Ordering::Relaxed) && vm.live.is_none()
}

/// Whether the round-trip test mode is on: every run is saved to bytes and restored into a brand-new VM at every
/// host stop and after 64 loop iterations, then 128, 256 and so on, proving its state is plain data. Internal; tests turn it on with
/// `PSYCHOSCRIPT_ROUNDTRIP=1`.
fn roundtrip() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PSYCHOSCRIPT_ROUNDTRIP").is_some_and(|v| v == "1"))
}

const ROUNDTRIP_TICKS: u32 = 64;
const ROUNDTRIP_MAX: u32 = 1 << 16;

// A run and its state are owned and may move to another thread between steps.
const _: () = {
    const fn send<T: Send>() {}
    const fn owned<T: Send + 'static>() {}
    send::<Running>();
    owned::<Program>();
};
