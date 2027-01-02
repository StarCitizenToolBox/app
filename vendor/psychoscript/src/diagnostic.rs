//! What a run ends with besides its value: diagnostics and their kinds, the limits it runs under, and its
//! interruption.

use std::fmt;

/// What the embedder calls the settings behind [`Limits`]: a limit stop's message names the setting that raises it.
/// `None` (the default, or an empty/whitespace-only string) names the `Limits` field (`Limits::max_objects`,
/// `Limits::max_result_bytes`), and `MemoryLimitExceeded` then names none. Host configuration, like
/// [`Runtime::locale`](crate::Runtime::locale): never saved with a run, so a resumed run or restored session takes the
/// names of the runtime that resumes it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LimitNames {
    /// The setting [`Limits::max_objects`] comes from, as in `"raise max_objects"`.
    pub max_objects: Option<&'static str>,
    /// The setting [`Limits::max_strings`] comes from.
    pub max_strings: Option<&'static str>,
    /// The setting [`Limits::max_heap_bytes`] comes from.
    pub max_heap_bytes: Option<&'static str>,
    /// The setting [`Limits::max_result_bytes`] comes from.
    pub max_result_bytes: Option<&'static str>,
}

impl LimitNames {
    pub(crate) fn max_objects(self) -> Option<&'static str> {
        self.max_objects.filter(|s| !s.trim().is_empty())
    }

    pub(crate) fn max_strings(self) -> Option<&'static str> {
        self.max_strings.filter(|s| !s.trim().is_empty())
    }

    pub(crate) fn max_heap_bytes(self) -> Option<&'static str> {
        self.max_heap_bytes.filter(|s| !s.trim().is_empty())
    }

    pub(crate) fn max_result_bytes(self) -> Option<&'static str> {
        self.max_result_bytes.filter(|s| !s.trim().is_empty())
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Limits {
    pub timeout_ms: Option<u64>,
    pub max_output_bytes: Option<usize>,
    /// The most bytes of JSON the run's result may be, on its own: a result over it fails the run with
    /// [`DiagnosticKind::ResultLimitExceeded`], and `max_output_bytes` then bounds the logs alone. `None` (the default)
    /// is the reference's behaviour: the result shares `max_output_bytes` with the logs and a result over it is cut into
    /// a string. Rust-only, as `max_source_bytes` is.
    pub max_result_bytes: Option<usize>,
    /// The most bytes the run's heap may hold: everything it can still reach, in the size model the reference
    /// shares (see `heap.rs`), not the process's memory. A run over it stops with `MemoryLimitExceeded`.
    pub max_heap_bytes: Option<u64>,
    /// The deepest nesting a value may have where it crosses between the program and the host: the result, a host
    /// call's arguments and what it returns. `JSON.stringify` copies to the same depth. `None` is 256, the most it may be:
    /// [`MAX_VALUE_DEPTH_LIMIT`](crate::MAX_VALUE_DEPTH_LIMIT), as the copies recurse on the native stack once a
    /// level. A value nested deeper fails with a `TypeError` (a `RangeError` for the result and `JSON.stringify`).
    pub max_value_depth: Option<usize>,
    /// The most bytes of source code [`Runtime::compile`](crate::Runtime::compile) and
    /// [`Runtime::execute`](crate::Runtime::execute) accept; `None` (the default) is
    /// [`DEFAULT_MAX_SOURCE_BYTES`](crate::DEFAULT_MAX_SOURCE_BYTES) (256 KiB). What compiling costs grows with it:
    /// a source nested past `MAX_COMPILE_LEVELS` is refused before it is parsed, which for 1 MiB of `[` takes 16 ms
    /// and 48 MiB in a release build.
    pub max_source_bytes: Option<usize>,
    /// What `timeout_ms` and `slice_ms` count; [`Clock::Wall`] by default.
    pub clock: Clock,
    /// The longest a run may compute without awaiting the host: from its start, or from when a host call it awaited
    /// delivers its outcome, to the next. Promise jobs don't end it, nor does a suspend and resume, and synchronous host
    /// calls in between don't count. A run past it stops with [`DiagnosticKind::SliceExceeded`]. Under
    /// [`Clock::ThreadCpu`] a stretch's CPU time is measured once it has run a sixteenth of the slice, so it may run up
    /// to that much past it, and its host calls are left out as for the timeout: with them, it may use ten times the
    /// slice. `None` (the default) is no limit.
    pub slice_ms: Option<u64>,
    /// The most steps a run may take: one for each loop back-edge, function call and job, plus what a built-in's call
    /// spends. A run past it stops with [`DiagnosticKind::StepExceeded`], where it is, rather than waiting for the
    /// clock: an embedder can then bound a run by its work rather than by the machine it runs on. Counted from the
    /// start of a run, of a session's call, or of a live session's entry, and kept across a suspend and resume.
    /// `None` (the default) is no limit, and leaves the interpreter's loop with no extra work at all.
    pub max_steps: Option<u64>,
    /// The most objects the run may hold live at once (arrays, functions, closures' environments and the like); freed
    /// slots are reused first. A run past it stops with [`DiagnosticKind::ObjectLimitExceeded`]. `None` (the default)
    /// is [`DEFAULT_MAX_OBJECTS`](crate::DEFAULT_MAX_OBJECTS) (2,000,000); at most
    /// [`LIMIT_CEILING`](crate::LIMIT_CEILING). Independent of `max_heap_bytes`, which bounds their size.
    pub max_objects: Option<usize>,
    /// The most strings the run may hold live at once; freed slots are reused first. A run past it stops with
    /// [`DiagnosticKind::StringLimitExceeded`]. `None` (the default) is
    /// [`DEFAULT_MAX_STRINGS`](crate::DEFAULT_MAX_STRINGS) (4,000,000); at most [`LIMIT_CEILING`](crate::LIMIT_CEILING).
    pub max_strings: Option<usize>,
    /// The longest array a built-in or an index may make or grow, and (times 8 bytes) the largest `ArrayBuffer`.
    /// Going past it throws a `RangeError` the program may catch, as in the reference. `None` (the default) is
    /// [`DEFAULT_MAX_ARRAY_LENGTH`](crate::DEFAULT_MAX_ARRAY_LENGTH) (10,000,000); at most
    /// [`LIMIT_CEILING`](crate::LIMIT_CEILING).
    pub max_array_length: Option<usize>,
    /// What the embedder calls these settings, for the remedy a limit stop's message names; see [`LimitNames`].
    pub names: LimitNames,
    /// Once this is true, a run that computes stops as if it were over `timeout_ms`, whether it has one or not: for
    /// another thread to end it. Not in upstream: see `README.md`.
    pub stop: Option<&'static std::sync::atomic::AtomicBool>,
}

impl Limits {
    pub(crate) fn source_limit(&self) -> usize {
        self.max_source_bytes
            .unwrap_or(crate::DEFAULT_MAX_SOURCE_BYTES)
    }

    /// The limits the reference refuses with a `RangeError`, as a message: [`Runtime::limits`](crate::Runtime::limits)
    /// panics with it, and a per-call limit set on a live session is refused with it instead.
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.timeout_ms == Some(0) {
            return Err("timeoutMs must be a safe integer greater than or equal to 1.".into());
        }
        if self.max_heap_bytes == Some(0) {
            return Err("maxHeapBytes must be a safe integer greater than or equal to 1.".into());
        }
        if !self
            .max_value_depth
            .is_none_or(|d| (1..=crate::MAX_VALUE_DEPTH_LIMIT).contains(&d))
        {
            return Err(format!(
                "maxValueDepth must be an integer from 1 to {}.",
                crate::MAX_VALUE_DEPTH_LIMIT
            ));
        }
        if self.max_source_bytes == Some(0) {
            return Err("max_source_bytes must be at least 1.".into());
        }
        if self.max_steps == Some(0) {
            return Err("max_steps must be at least 1.".into());
        }
        if self.max_result_bytes == Some(0) {
            return Err("max_result_bytes must be at least 1.".into());
        }
        for (name, set) in [
            ("max_objects", self.max_objects),
            ("max_strings", self.max_strings),
            ("max_array_length", self.max_array_length),
        ] {
            if set.is_some_and(|n| n == 0 || n > crate::LIMIT_CEILING) {
                return Err(format!(
                    "{name} must be from 1 to {}.",
                    crate::LIMIT_CEILING
                ));
            }
        }
        Ok(())
    }
}

/// What a run's `timeout_ms` and `slice_ms` count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Clock {
    /// Wall-clock time while the run is active, across resumes.
    #[default]
    Wall,
    /// The CPU time of the threads while they run the program, across resumes: a loaded machine, which keeps a thread
    /// waiting for a core, never times a program out. Host work isn't counted. Synchronous host calls are left out by
    /// their wall-clock duration, which can only count too little: one that sleeps or waits for a core is left out in
    /// full, and can take the program's CPU time around it along. So the CPU time with host calls may reach ten times
    /// the timeout. Waiting on host calls uses no CPU time, so waits count on the wall clock, up to ten times the
    /// timeout. Either also ends the run. Where a platform has no thread CPU clock (wasm), it is the wall clock.
    ThreadCpu,
}

/// A diagnostic's kind: the language's own, or one a host function's failure names ([`Failure`](crate::Failure)),
/// the reference's `DiagnosticKind` string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiagnosticKind {
    ParseError,
    UnsupportedSyntax,
    InvalidDataValue,
    TimeoutExceeded,
    /// The run computed longer than `slice_ms` without awaiting the host.
    SliceExceeded,
    /// The run's reachable heap went over `max_heap_bytes`.
    MemoryLimitExceeded,
    /// The run took more steps than `max_steps`.
    StepExceeded,
    /// The run's result is more JSON than `max_result_bytes`.
    ResultLimitExceeded,
    /// The run held `max_objects` live objects and needed another.
    ObjectLimitExceeded,
    /// The run held `max_strings` live strings and needed another.
    StringLimitExceeded,
    ExecutionFailure,
    /// Warning only: additional warnings were omitted by `max_output_bytes`.
    Truncated,
    /// A kind a host failure names.
    Host(Box<str>),
}

impl DiagnosticKind {
    /// The reference's name for the kind, such as `"ExecutionFailure"`.
    pub fn name(&self) -> &str {
        match self {
            DiagnosticKind::ParseError => "ParseError",
            DiagnosticKind::UnsupportedSyntax => "UnsupportedSyntax",
            DiagnosticKind::InvalidDataValue => "InvalidDataValue",
            DiagnosticKind::TimeoutExceeded => "TimeoutExceeded",
            DiagnosticKind::SliceExceeded => "SliceExceeded",
            DiagnosticKind::MemoryLimitExceeded => "MemoryLimitExceeded",
            DiagnosticKind::StepExceeded => "StepExceeded",
            DiagnosticKind::ResultLimitExceeded => "ResultLimitExceeded",
            DiagnosticKind::ObjectLimitExceeded => "ObjectLimitExceeded",
            DiagnosticKind::StringLimitExceeded => "StringLimitExceeded",
            DiagnosticKind::ExecutionFailure => "ExecutionFailure",
            DiagnosticKind::Truncated => "Truncated",
            DiagnosticKind::Host(name) => name,
        }
    }

    /// The kind a name gives: the language's own kind by that name, or a host kind.
    pub fn named(name: &str) -> Self {
        match name {
            "ParseError" => DiagnosticKind::ParseError,
            "UnsupportedSyntax" => DiagnosticKind::UnsupportedSyntax,
            "InvalidDataValue" => DiagnosticKind::InvalidDataValue,
            "TimeoutExceeded" => DiagnosticKind::TimeoutExceeded,
            "SliceExceeded" => DiagnosticKind::SliceExceeded,
            "MemoryLimitExceeded" => DiagnosticKind::MemoryLimitExceeded,
            "StepExceeded" => DiagnosticKind::StepExceeded,
            "ResultLimitExceeded" => DiagnosticKind::ResultLimitExceeded,
            "ObjectLimitExceeded" => DiagnosticKind::ObjectLimitExceeded,
            "StringLimitExceeded" => DiagnosticKind::StringLimitExceeded,
            "ExecutionFailure" => DiagnosticKind::ExecutionFailure,
            "Truncated" => DiagnosticKind::Truncated,
            other => DiagnosticKind::Host(other.into()),
        }
    }
}

impl fmt::Display for DiagnosticKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A program's failure or warning. Its message and suggestions keep the program's text exactly, unpaired surrogates
/// included ([`HostString`](crate::HostString)); [`Diagnostic::message_lossy`] gives a Rust `String`.
#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub kind: DiagnosticKind,
    pub message: crate::HostString,
    /// 1-based line and column in the program source, when known.
    pub location: Option<(u32, u32)>,
    /// What the model could do about it, as a host failure gives them.
    pub suggestions: Vec<crate::HostString>,
}

impl Diagnostic {
    /// The message as a Rust `String`, with U+FFFD for each unpaired surrogate.
    pub fn message_lossy(&self) -> String {
        self.message.to_string_lossy().into_owned()
    }

    /// The suggestions as Rust `String`s, with U+FFFD for each unpaired surrogate.
    pub fn suggestions_lossy(&self) -> Vec<String> {
        self.suggestions
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect()
    }
}

/// A run that was interrupted, by a host call, instead of ending with an outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interrupted;

impl fmt::Display for Interrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The run was interrupted.")
    }
}

impl std::error::Error for Interrupted {}
