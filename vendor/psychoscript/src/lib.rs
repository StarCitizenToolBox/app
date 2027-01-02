//! PsychoScript: a confined, JavaScript-like language whose programs call the host's functions, embeddable in Rust.
//!
//! This crate is the Rust implementation of the language whose reference is the TypeScript package in `src/` of
//! this repository: [`Runtime`] is `Runtime.make`, [`HostFunction`] is `Host.fn`, [`DurableFunction`] is `Host.durableFn`,
//! [`Namespace`] is `Host.namespace`, [`Failure`] is `Host.fail` and `Host.missing`, and [`Program`] is
//! `runtime.program`. Host work is a [`Future`] instead of an Effect; [`Runtime::execute_async`]
//! runs on any executor, and [`Runtime::execute`] drives it on the calling thread.
//!
//! The public API below is shared with the benchmark and conformance harnesses, so change it only together with them.

#![deny(unsafe_code)]

/// Code only a build with the `labels` feature has (see `labels.rs`): a build without it never sees these tokens.
#[cfg(feature = "labels")]
macro_rules! if_labels {
    ($($t:tt)*) => { $($t)* };
}
#[cfg(not(feature = "labels"))]
macro_rules! if_labels {
    ($($t:tt)*) => {};
}

/// `lbl!(cond => { labeled } else { plain })`: the branch with the `labels` feature, only `plain` without it.
#[cfg(feature = "labels")]
macro_rules! lbl {
    ($c:expr => $l:block else $e:block) => {
        if $c $l else $e
    };
}
#[cfg(not(feature = "labels"))]
macro_rules! lbl {
    ($c:expr => $l:block else $e:block) => {
        $e
    };
}

mod accessors;
mod builtins;
mod bytecode;
mod classes;
mod collector;
#[cfg(feature = "compiler")]
mod compiler;
mod conversion;
mod convert;
mod cpu;
mod cross;
mod data;
mod diagnostic;
mod exec;
mod extension;
#[cfg(feature = "gc-stats")]
mod gc;
mod heap;
mod host;
mod host_function;
mod iteration;
#[cfg(feature = "labels")]
mod label_vm;
#[cfg(feature = "labels")]
mod labels;
mod live_session;
pub mod locale;
mod mem_stats;
mod module_bytes;
mod native;
#[cfg(feature = "compiler")]
mod nesting;
mod object;
mod offload;
mod ops;
mod program;
mod promise;
pub mod providers;
mod reach;
mod run;
mod runtime;
mod session;
mod shape;
mod snapshot;
mod stack;
mod streaming;
mod strings;
#[cfg(feature = "test262")]
#[doc(hidden)]
pub mod test262;
#[allow(unsafe_code)]
pub mod thread_clock;
mod time;
mod value;
mod vm;

pub use bytecode::DEFAULT_MAX_SOURCE_BYTES;
pub use convert::MAX_VALUE_DEPTH_LIMIT;
pub use data::Data;
pub use diagnostic::{Clock, Diagnostic, DiagnosticKind, Interrupted, LimitNames, Limits};
pub use exec::BoxFuture;
pub use extension::Extension;
#[cfg(feature = "gc-stats")]
#[doc(hidden)]
pub use gc::HeapStats;
pub use heap::{OBJECT_BYTES, STRING_BYTES};
pub use host_function::{
    Call, CallType, DurableCall, DurableFunction, Failure, HostError, HostFunction, HostResult,
    HostString, HostValue, Namespace, Resolved, Returned, SnapshotHooks, SuspendGuard, TypedArray,
    TypedKind,
};
#[cfg(feature = "labels")]
pub use host_function::{LabeledPart, LabeledValue};
#[cfg(feature = "labels")]
pub use labels::{
    Decision, DecisionKind, Derivation, DeriveHook, Derived, Label, LabelHook, Labels, Origin,
    Verdict,
};
pub use live_session::{LiveSession, Root};
pub use mem_stats::AllocatedBytes;
pub use module_bytes::DecodeError;
pub use ops::DEFAULT_MAX_ARRAY_LENGTH;
pub use program::{Program, RunOutcome, RunningCall, SuspendError, Suspended, Suspender};
pub use providers::{
    ClockProvider, DisabledClock, DisabledRandom, FixedClock, RandomProvider, SeededRandom,
    SystemClock,
};
pub use run::{Code, Compiled, CompiledModule};
pub use runtime::{
    CompileOptions, GlobalObject, Outcome, ProgramOptions, Run, Runtime, Translate,
    TranslateFunctions, TranslatePromises, UndeclaredAssignment,
};
pub use serde_json::Value as Json;
pub use session::{Args, HostCtx, Session, Val};
pub use snapshot::{Snapshot, SnapshotError, from_bytes, to_bytes};
pub use streaming::{HttpBody, StreamingResponse};
pub use value::TOKEN_MASK;
pub use vm::{DEFAULT_MAX_OBJECTS, DEFAULT_MAX_STRINGS, LIMIT_CEILING};

/// Releases thread-local scratch caches held by PsychoScript on the calling thread, including the
/// cached Oxc parser/analysis bump arena (up to 256 KiB, when built with the `compiler` feature)
/// and the JSON stringifier scratch buffer.
///
/// Subsequent compiles or stringifications transparently re-allocate on demand. Safe to call at
/// any time, including during thread teardown or on `wasm32`.
pub fn trim_thread_caches() {
    #[cfg(feature = "compiler")]
    compiler::trim_arena();
    convert::trim_scratch();
}

/// The names bound in every program before its host globals, the reference's `globalNames`.
pub fn global_names() -> &'static [&'static str] {
    host::GLOBAL_NAMES
}
