//! The VM's side of host work: the run's host globals (see [`crate::host_function`]) and modules, the host calls a run
//! has in flight and how they settle. Arguments cross out and results cross in as copies.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;

use rustc_hash::FxHashMap;

use crate::data::Kept;
use crate::exec::{BoxFuture, Tasks, block_on};
use crate::host_function::{
    Body, DurableCall, DurableFunction, HostError, HostFunction, HostResult, HostString, HostValue,
    Namespace, Resolved, Returned, SnapshotHooks,
};
use crate::object::*;
use crate::runtime::{Run, Translate, TranslateFunctions, TranslatePromises};
use crate::strings::Atom;
use crate::value::{Id, Slot, Value};
use crate::vm::{NativeFn, Res, Vm};
use crate::{Data, DiagnosticKind};

/// The names bound in every program before its host globals, as the reference's `globalNames` lists them.
pub const GLOBAL_NAMES: &[&str] = &[
    "require",
    "undefined",
    "NaN",
    "Infinity",
    "Object",
    "Function",
    "Array",
    "Math",
    "JSON",
    "console",
    "Promise",
    "Symbol",
    "Iterator",
    "Number",
    "BigInt",
    "String",
    "Boolean",
    "parseInt",
    "parseFloat",
    "isFinite",
    "isNaN",
    "Date",
    "RegExp",
    "Map",
    "Set",
    "WeakMap",
    "WeakSet",
    "URL",
    "URLSearchParams",
    "Headers",
    "ArrayBuffer",
    "DataView",
    "Uint8Array",
    "Buffer",
    // Rust only: the typed arrays besides Uint8Array.
    "Uint16Array",
    "Uint32Array",
    "Int32Array",
    "Float32Array",
    "Float64Array",
    "Int8Array",
    "Uint8ClampedArray",
    "Int16Array",
    "Float16Array",
    "BigInt64Array",
    "BigUint64Array",
    "TextEncoder",
    "TextDecoder",
    "encodeURI",
    "encodeURIComponent",
    "decodeURI",
    "decodeURIComponent",
    "atob",
    "btoa",
    "crypto",
    "structuredClone",
    "Error",
    "TypeError",
    "RangeError",
    "SyntaxError",
    "ReferenceError",
    "EvalError",
    "URIError",
    "AggregateError",
];

/// The hidden global the compiler loads modules through. Not an identifier, so programs cannot name it.
pub const IMPORT_GLOBAL: &str = "%import";

/// How a host call settles its promise.
pub enum Settlement {
    Undefined,
    Failure(Box<Failed>),
    /// A host call's value, or what it threw.
    Host(Box<Settled>),
    /// A value a snapshot couldn't keep (a live response, the reference's `Lost`): the call fails with this message
    /// once the run resumes, at the call's source offset.
    Lost(String, Option<crate::bytecode::CallSite>),
    /// The call interrupts the whole run.
    Interrupted,
}

/// A host call's outcome, with what converting it needs.
pub struct Settled {
    pub result: Held,
    /// Names the call in conversion errors.
    pub label: String,
    /// The global host function whose `snapshot` hooks save functions in the value, by label.
    pub owner: Option<String>,
    /// The source site of the call, where an error converting its value points.
    pub site: Option<crate::bytecode::CallSite>,
}

/// A host call's outcome, which the host makes and may nest at any depth: dropped without recursing, unless the program
/// took it (`true`), which leaves nothing deeper than `Limits::max_value_depth`.
pub struct Held(HostResult, bool);

impl std::ops::Deref for Held {
    type Target = HostResult;

    fn deref(&self) -> &HostResult {
        &self.0
    }
}

impl Drop for Held {
    #[inline]
    fn drop(&mut self) {
        if !self.1 {
            dispose(&mut self.0);
        }
    }
}

#[cold]
fn dispose(r: &mut HostResult) {
    let (Ok(v) | Err(v)) = r;
    std::mem::take(v).discard();
}

impl Settlement {
    pub(crate) fn host(
        result: HostResult,
        label: String,
        owner: Option<String>,
        site: Option<crate::bytecode::CallSite>,
    ) -> Self {
        Settlement::Host(Box::new(Settled {
            result: Held(result, false),
            label,
            owner,
            site,
        }))
    }
}

/// A host call's failure. Boxed, so the common successful settlement stays small.
pub struct Failed {
    kind: DiagnosticKind,
    message: HostString,
    suggestions: Vec<HostString>,
}

impl Failed {
    pub fn parts(&self) -> (&DiagnosticKind, &HostString, &[HostString]) {
        (&self.kind, &self.message, &self.suggestions)
    }

    pub fn from_parts(
        kind: DiagnosticKind,
        message: HostString,
        suggestions: Vec<HostString>,
    ) -> Box<Self> {
        Box::new(Failed {
            kind,
            message,
            suggestions,
        })
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Failed>()
            .saturating_add(self.message.heap_bytes())
            .saturating_add(crate::mem_stats::vec_bytes(&self.suggestions));
        for s in &self.suggestions {
            bytes = bytes.saturating_add(s.heap_bytes());
        }
        bytes
    }
}

/// What a program function made from the host calls: a host function, a durable one, or a
/// single-thread live-session closure.
#[derive(Clone)]
pub enum Callee {
    Fn(HostFunction),
    Durable(DurableFunction),
    /// A single-thread closure registered in a `LiveSession`'s thread-local store.
    Local {
        live_id: u64,
        slot: u32,
        generation: u32,
    },
    /// A reclaimed `FnEntry` slot awaiting reuse via `LiveRoots::fn_free`.
    Reclaimed,
}

impl Callee {
    /// Its own name, or `None` when it is to be named by where it is.
    fn name(&self) -> Option<&str> {
        match self {
            Callee::Fn(f) if f.own_name || !f.name.is_empty() => Some(f.name()),
            _ => None,
        }
    }

    fn length(&self) -> u8 {
        match self {
            Callee::Fn(f) => f.length,
            Callee::Durable(_) | Callee::Local { .. } | Callee::Reclaimed => 0,
        }
    }
}

/// A host function the program holds: what it calls, and where it is.
pub struct FnEntry {
    pub(crate) f: Callee,
    /// How the program names it in errors: `fetch`, `fs.readFile`, `api.issues.list`.
    pub(crate) label: String,
    /// Where it is among the run's host globals, so a resumed run can find it again; none inside a result.
    pub(crate) path: Option<Vec<HostString>>,
    /// The global host function whose `snapshot` hooks save the values this function returns, by label.
    pub(crate) owner: Option<String>,
    /// Whether it is among the globals, even where no path leads (inside an array): such a function never crosses
    /// back to the host as itself.
    pub(crate) installed: bool,
    /// Whether GC may reclaim this slot when its JS function object is swept (`HostCtx::local_fn`).
    pub(crate) reclaimable: bool,
}

/// A host call in flight, as a suspend sees it.
pub struct InFlight {
    pub promise: Id,
    pub call: u64,
    /// How the program names the function: `fetch`, `api.issues.list`.
    pub label: String,
    /// Where the function is among the globals, to find it again on resume.
    pub path: Option<Vec<HostString>>,
    /// The arguments as they crossed, for a call that starts again on resume.
    pub args: Vec<HostValue>,
    pub owner: Option<String>,
    pub site: Option<crate::bytecode::CallSite>,
    pub kind: CallKind,
    /// The tag's raw strings (`Call::raw_strings`), saved with a call that starts again on resume.
    pub raw: Option<Vec<HostString>>,
    /// Whether host functions crossed back among its arguments: a suspend is refused until it completes.
    pub holds_functions: bool,
    /// Set when a suspend detaches the call, so its durable work is not cancelled.
    pub detached: Arc<AtomicBool>,
}

pub enum CallKind {
    /// A suspend is refused while it runs.
    Blocking,
    /// Interrupted on suspend and run again on resume.
    Idempotent,
    /// A durable call: its data once `start` returned it (a suspend is refused before that), and what cancels it.
    Durable(Arc<Mutex<Option<Kept>>>, DurableFunction, DurableCall),
}

/// A host result whose functions its owner's `snapshot` hooks can bring back: the value as the host returned it,
/// and the range of `functions` made from it, in the order `from_host` visits them.
pub struct ResultRoot {
    pub owner: String,
    pub value: HostValue,
    pub functions: std::ops::Range<usize>,
}

// What it keeps is a host's result, which may nest at any depth past what the program took of it.
impl Drop for ResultRoot {
    fn drop(&mut self) {
        std::mem::take(&mut self.value).discard();
    }
}

/// A run's id, shared by its calls and made the first time it is read, when the host gave none.
pub(crate) type RunId = Arc<std::sync::OnceLock<String>>;

/// The key of a run's host call, `<runId>:<callId>`.
pub(crate) fn call_key(run_id: &RunId, call: u64) -> String {
    format!("{}:{}", run_id.get_or_init(random_run_id), call)
}

/// A random run id, as the reference uses a random UUID.
pub fn random_run_id() -> String {
    use std::sync::atomic::AtomicU64;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seed = crate::time::SystemTime::now()
        .duration_since(crate::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    let mix = |mut z: u64| {
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let (a, b) = (mix(seed), mix(seed.wrapping_add(0x9e37_79b9_7f4a_7c15)));
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        a >> 32,
        (a >> 16) & 0xffff,
        a & 0x0fff,
        ((b >> 48) & 0x3fff) | 0x8000,
        b & 0xffff_ffff_ffff
    )
}

/// What a run tells whoever may suspend it from another thread (its program's suspenders), and asks of them.
pub(crate) trait SuspendWatch: Send + Sync {
    /// Whether a suspend is waiting for the run to reach a step boundary.
    fn requested(&self) -> bool;
    /// Whether anyone can suspend the run, so synchronous calls only record themselves when it matters.
    fn watched(&self) -> bool;
    /// A synchronous host call starts, named by its key and label: a suspend is refused until it returns.
    fn enter_sync(&self, key: String, path: String);
    fn leave_sync(&self);
}

/// No one can suspend the run.
struct Unwatched;

impl SuspendWatch for Unwatched {
    fn requested(&self) -> bool {
        false
    }
    fn watched(&self) -> bool {
        false
    }
    fn enter_sync(&self, _: String, _: String) {}
    fn leave_sync(&self) {}
}

/// The host globals a run gets, made by the runtime's `globals(run)` when it starts or resumes.
pub type Globals = Arc<[(String, HostValue)]>;

/// The host state of one run.
pub struct RunHost {
    /// The run's host globals.
    pub(crate) globals: Globals,
    /// Module names that load a global, beyond its own name.
    pub(crate) modules: Arc<[(String, String)]>,
    pub(crate) translate: Translate,
    /// The run as its globals see it: its id and metadata.
    pub(crate) run: Run,
    pub(crate) next_call: u64,
    pub tasks: Tasks<'static, Settlement>,
    pub(crate) functions: Vec<FnEntry>,
    /// Host calls in flight.
    pub calls: Vec<InFlight>,
    /// Results whose functions survive a suspend through their owner's hooks.
    pub results: Vec<ResultRoot>,
    /// Calls a resumed run starts again when it begins.
    pub restarts: Vec<Restart>,
    /// Calls made since the last handover, which start at the next one (`launch`), as the reference queues them for
    /// its driver.
    pub(crate) queued: Vec<Queued>,
    /// Whoever may suspend the run: what they ask of it, and the synchronous call that refuses them meanwhile.
    pub shared: Arc<dyn SuspendWatch>,
    /// Set once the run is being suspended: an interruption then detaches a call instead of ending it.
    pub(crate) suspending: Arc<AtomicBool>,
    /// Suggestions attached to failure values, by error object.
    pub suggestions: FxHashMap<Id, Vec<HostString>>,
    pub(crate) promise_like: Option<Id>,
    /// Whether a call interrupted the run.
    pub interrupted: bool,
    /// Set when a host value copied in had an error, whose cause and fields the copy may leave out: the value may then
    /// nest past `Limits::max_value_depth`.
    pub(crate) partial: bool,
    /// Moving long stretches of compute to a worker thread, for a run driven as a future. Boxed: the VM's hot fields
    /// sit after this struct, and a few more bytes here measurably slow its dispatch loop.
    pub(crate) offload: Option<Box<crate::offload::Offload>>,
    /// Rejected promises nothing handled yet, with their reasons, for the run's warnings.
    pub unhandled: Vec<(Id, Value)>,
    pub(crate) modules_loaded: FxHashMap<String, Value>,
    pub(crate) namespaces: FxHashMap<String, Value>,
    /// The host namespaces among the globals, by the label of the global they are, with where they are.
    /// The host namespaces among the globals, by the atom of the label of the global they are, with where they are.
    pub(crate) host_namespaces: FxHashMap<Atom, (Namespace, Vec<HostString>)>,
    /// Counts the points where the reference hands queued calls to the host, for streaming responses.
    pub(crate) epoch: crate::streaming::Epoch,
    /// The VM's fuel counters, which it checks only when its step budget runs out.
    pub(crate) meter: Meter,
    /// The host's clock and random providers (`Runtime::clock`, `Runtime::random`), boxed so the default path
    /// keeps `RunHost` compact and allocates nothing. Not saved with the run.
    pub(crate) providers: Option<Box<HostProviders>>,
    /// What only an extension-made runtime has: its capability scopes and cached boot image. Boxed and `None` for a
    /// runtime without extensions, so a default run pays nothing for it.
    pub(crate) extra: Option<Box<HostExtra>>,
}

pub(crate) struct HostProviders {
    pub(crate) clock: Option<Arc<dyn crate::providers::ClockProvider>>,
    pub(crate) random: Option<Arc<dyn crate::providers::RandomProvider>>,
    /// The hook of `Runtime::labels`, which turns labels on.
    #[cfg(feature = "labels")]
    pub(crate) labels: Option<Arc<crate::labels::LabelHook>>,
    /// What `Runtime::derivations` picks, and its hook.
    #[cfg(feature = "labels")]
    pub(crate) derivations: Option<Arc<crate::labels::Derivations>>,
}

/// The extra state a runtime built from extensions hands every run: its capability scope digests and the boot image
/// its boot modules made, which a snapshot folds into `hosts_id` and a suspend needs to know about.
#[derive(Clone, Default)]
pub(crate) struct HostExtra {
    pub scope_ids: Arc<[String]>,
    pub boot: Option<Arc<crate::extension::BootImage>>,
}

/// A call in flight a resumed run starts again: its promise, id, label, path, arguments, owner, site, and how.
pub struct Restart {
    pub promise: Id,
    pub call: u64,
    pub label: String,
    pub path: Option<Vec<HostString>>,
    pub args: Vec<HostValue>,
    pub owner: Option<String>,
    pub site: Option<crate::bytecode::CallSite>,
    pub start: Start,
    /// The tag's raw strings (`Call::raw_strings`).
    pub raw: Option<Vec<HostString>>,
}

/// A call that starts at the next handover: an async or durable function's call, or the work a synchronous function
/// left pending.
pub(crate) enum Queued {
    Call(Id, Callee, Box<Restart>, bool),
    Work(Id, BoxFuture<'static, Settlement>, Box<InFlight>),
}

/// Starts the calls made since the last handover, in the order they were made: the reference hands its queued calls
/// to the driver at every stop.
pub fn launch(vm: &mut Vm) {
    if vm.host.queued.is_empty() {
        return;
    }
    let span = vm.host_span();
    launch_inner(vm);
    vm.end_host_span(span);
}

fn launch_inner(vm: &mut Vm) {
    for queued in std::mem::take(&mut vm.host.queued) {
        match queued {
            Queued::Call(p, f, r, holds) => spawn_call(vm, p, &f, *r, holds),
            Queued::Work(p, work, in_flight) => track(vm, p, work, || *in_flight),
        }
    }
}

/// The reference's fuel left (`handover`) and the steps left until the VM next checks the clock (`fuel`), as of when
/// the VM's step budget was last set to `start`.
pub(crate) struct Meter {
    pub start: i32,
    pub handover: i32,
    pub fuel: i32,
    /// Set by a built-in the reference writes in bytecode as it returns: see `Vm::bytecode_builtin`.
    pub bytecode: bool,
    /// Whether the native called last stands for a call of the reference's bytecode, which spends fifty on it: see
    /// `fuel::Conversions`.
    pub counted: bool,
    /// The steps spent against `Limits::max_steps` since the run, call or entry started: counted on the cold path
    /// (`Vm::budget_out`), so a run without the limit pays nothing for it.
    pub steps: u64,
}

impl RunHost {
    /// A point where the reference starts the calls queued so far: a new job, or a finished synchronous call.
    #[inline]
    pub fn next_epoch(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        self.epoch.store(self.epoch.load(Relaxed) + 1, Relaxed);
    }

    pub(crate) fn new(
        globals: Globals,
        modules: Arc<[(String, String)]>,
        translate: Translate,
        run: Run,
    ) -> Self {
        Self {
            globals,
            modules,
            translate,
            run,
            next_call: 0,
            tasks: Tasks::default(),
            functions: Vec::new(),
            calls: Vec::new(),
            results: Vec::new(),
            restarts: Vec::new(),
            queued: Vec::new(),
            shared: Arc::new(Unwatched),
            suspending: Arc::default(),
            suggestions: FxHashMap::default(),
            promise_like: None,
            interrupted: false,
            partial: false,
            unhandled: Vec::new(),
            offload: None,
            modules_loaded: FxHashMap::default(),
            namespaces: FxHashMap::default(),
            host_namespaces: FxHashMap::default(),
            epoch: Default::default(),
            meter: Meter {
                start: crate::vm::HANDOVER_FUEL,
                handover: crate::vm::HANDOVER_FUEL,
                fuel: crate::vm::FUEL,
                bytecode: false,
                counted: false,
                steps: 0,
            },
            providers: None,
            extra: None,
        }
    }

    pub(crate) fn set_providers(
        &mut self,
        clock: Option<Arc<dyn crate::providers::ClockProvider>>,
        random: Option<Arc<dyn crate::providers::RandomProvider>>,
    ) {
        self.providers = if clock.is_some() || random.is_some() {
            Some(Box::new(HostProviders {
                clock,
                random,
                #[cfg(feature = "labels")]
                labels: None,
                #[cfg(feature = "labels")]
                derivations: None,
            }))
        } else {
            None
        };
    }

    /// Turns labels on for the run with `hook` (`Runtime::labels`), and the derivations `Runtime::derivations` asks
    /// about; the VM made with this host takes them.
    #[cfg(feature = "labels")]
    pub(crate) fn set_labels(
        &mut self,
        hook: Option<Arc<crate::labels::LabelHook>>,
        derivations: Option<Arc<crate::labels::Derivations>>,
    ) {
        let Some(hook) = hook else { return };
        match &mut self.providers {
            Some(p) => {
                p.labels = Some(hook);
                p.derivations = derivations;
            }
            None => {
                self.providers = Some(Box::new(HostProviders {
                    clock: None,
                    random: None,
                    labels: Some(hook),
                    derivations,
                }))
            }
        }
    }

    /// The hook of `Runtime::labels`, when labels are on.
    #[cfg(feature = "labels")]
    pub(crate) fn label_hook(&self) -> Option<Arc<crate::labels::LabelHook>> {
        self.providers.as_deref().and_then(|p| p.labels.clone())
    }

    /// What `Runtime::derivations` set, when labels are on.
    #[cfg(feature = "labels")]
    pub(crate) fn derivations(&self) -> Option<Arc<crate::labels::Derivations>> {
        self.providers
            .as_deref()
            .and_then(|p| p.derivations.clone())
    }

    #[inline]
    pub(crate) fn clock(&self) -> Option<&dyn crate::providers::ClockProvider> {
        self.providers.as_deref().and_then(|p| p.clock.as_deref())
    }

    #[inline]
    pub(crate) fn random(&self) -> Option<&dyn crate::providers::RandomProvider> {
        self.providers.as_deref().and_then(|p| p.random.as_deref())
    }

    /// Sets what only an extension-made runtime has, or leaves none for a default run: nothing is boxed unless there
    /// is a scope or a boot image.
    pub(crate) fn set_extra(
        &mut self,
        scope_ids: Arc<[String]>,
        boot: Option<Arc<crate::extension::BootImage>>,
    ) {
        if scope_ids.is_empty() && boot.is_none() {
            return;
        }
        self.extra = Some(Box::new(HostExtra { scope_ids, boot }));
    }

    /// The capability scope digests folded into this run's snapshot `hosts_id`.
    pub(crate) fn scope_ids(&self) -> &[String] {
        self.extra.as_deref().map_or(&[], |extra| &extra.scope_ids)
    }

    /// The boot image this run started from, when its runtime has boot modules.
    pub(crate) fn boot(&self) -> Option<&Arc<crate::extension::BootImage>> {
        self.extra.as_deref().and_then(|extra| extra.boot.as_ref())
    }

    /// The digest of the boot image this run started from, for snapshot `hosts_id`.
    pub(crate) fn boot_digest(&self) -> Option<&str> {
        self.boot().map(|boot| boot.digest.as_str())
    }

    /// Whether transparent round-trip test mode should skip checkpointing right now: an active
    /// `SuspendGuard` or a `StreamingResponse` whose host accessors cannot survive a transparent
    /// round-trip.
    pub(crate) fn has_roundtrip_blocker(&self) -> bool {
        self.functions.iter().any(|entry| {
            matches!(
                &entry.f,
                Callee::Fn(hf) if hf.suspend_guard.as_ref().is_some_and(|g| g.is_active() || g.is_streaming())
            )
        })
    }

    /// A run with no host globals, for what the snapshot's tables need.
    pub(crate) fn bare() -> Self {
        Self::new(
            Arc::from([]),
            Arc::from([]),
            Translate::default(),
            Run::new(None, Data::Null),
        )
    }

    /// Whether host work is still in flight, so an idle program is waiting rather than stuck.
    pub fn waiting(&self) -> bool {
        !self.tasks.is_empty()
    }

    pub(crate) fn next_call(&mut self) -> u64 {
        let id = self.next_call;
        self.next_call += 1;
        id
    }

    /// The key of the call with this id.
    pub fn key(&self, call: u64) -> String {
        call_key(&self.run.id, call)
    }

    /// What a host function's call gets.
    pub(crate) fn call(
        &self,
        call: u64,
        site: Option<(u32, u32, std::sync::Arc<str>)>,
    ) -> crate::host_function::Call {
        crate::host_function::Call::new(self.run.id.clone(), call, self.suspending.clone(), site)
    }

    /// A synchronous host call starts: a suspend is refused until it returns (`SuspendWatch::enter_sync`).
    pub(crate) fn enter_sync(&self, call: u64, label: String) {
        if self.shared.watched() {
            self.shared.enter_sync(self.key(call), label);
        }
    }

    pub(crate) fn leave_sync(&self) {
        self.shared.leave_sync();
    }

    /// A call settled: it is no longer in flight.
    pub fn settled(&mut self, promise: Id) {
        if let Some(i) = self.calls.iter().position(|c| c.promise == promise) {
            self.calls.swap_remove(i);
        }
    }

    /// The run's offload state, made on first use.
    pub(crate) fn offload(&mut self) -> &mut crate::offload::Offload {
        self.offload.get_or_insert_default()
    }

    /// Stops durable work still running when the run ends or is interrupted for real; a suspend detaches it first.
    pub fn cancel_durable(&mut self) {
        for call in std::mem::take(&mut self.calls) {
            let CallKind::Durable(data, f, durable) = &call.kind else {
                continue;
            };
            if call.detached.load(Ordering::Relaxed) {
                continue;
            }
            let data = data.lock().unwrap_or_else(|e| e.into_inner()).take();
            // On wasm32, a cancel that can't finish on this thread is dropped: the thread can't wait for it.
            if let Some(data) = data {
                let _ = block_on((f.cancel)(data.into_inner(), durable.clone()));
            }
        }
    }

    /// The snapshot hooks of the global host function labelled `owner`.
    pub(crate) fn hooks(&self, owner: &str) -> Option<SnapshotHooks> {
        let mut found = None;
        for (name, value) in self.globals.iter() {
            labeled_functions(value, name, &mut |label, f| {
                if found.is_none() && label == owner {
                    found = f.snapshot.clone();
                }
            });
        }
        found
    }

    /// The function at `path` among the globals now, through objects and namespaces, as the reference's
    /// `hosts.resolve` finds it for a resumed call.
    pub(crate) fn resolve(&self, path: &[HostString]) -> Option<Callee> {
        let (first, rest) = path.split_first()?;
        let mut at = &self.globals.iter().find(|(name, _)| first == name)?.1;
        for (index, key) in rest.iter().enumerate() {
            match at {
                HostValue::Namespace(ns) => {
                    return match (ns.resolve)(&rest[index..]) {
                        Resolved::Function(f) => Some(Callee::Fn(f)),
                        Resolved::Durable(f) => Some(Callee::Durable(f)),
                        Resolved::Missing(_) => None,
                    };
                }
                HostValue::Object(fields) => at = &fields.iter().find(|(k, _)| k == key)?.1,
                HostValue::Function(HostFunction { properties, .. })
                | HostValue::Durable(DurableFunction { properties, .. }) => {
                    at = &properties.iter().find(|(k, _)| k == key)?.1
                }
                _ => return None,
            }
        }
        match at {
            HostValue::Function(f) => Some(Callee::Fn(f.clone())),
            HostValue::Durable(f) => Some(Callee::Durable(f.clone())),
            _ => None,
        }
    }
}

impl Drop for RunHost {
    fn drop(&mut self) {
        self.cancel_durable();
    }
}

/// Visits the functions of a global value with their labels, in the order `from_host` meets them, through plain
/// objects only: `fs.readFile`.
pub(crate) fn labeled_functions(
    v: &HostValue,
    label: &str,
    f: &mut dyn FnMut(&str, &HostFunction),
) {
    match v {
        HostValue::Function(hf) => {
            f(label, hf);
            for (k, item) in hf.properties.iter() {
                labeled_functions(item, &format!("{label}.{k}"), f);
            }
        }
        HostValue::Durable(d) => {
            for (k, item) in d.properties.iter() {
                labeled_functions(item, &format!("{label}.{k}"), f);
            }
        }
        HostValue::Object(fields) => {
            for (k, item) in fields {
                labeled_functions(item, &format!("{label}.{k}"), f);
            }
        }
        _ => {}
    }
}

// ---------- setup ----------

/// Defines the host globals the program refers to: `require`, the import hook, and the run's host globals. The rest
/// are made only if a module import asks for them, so a run pays only for the globals it uses.
pub fn install(vm: &mut Vm, referenced: &[Atom]) {
    for &a in referenced {
        let name = vm.atoms.text(a).to_owned();
        define_host_global(vm, &name);
    }
}

/// Defines one host global by name when it exists; returns `false` otherwise.
pub(crate) fn define_host_global_by_name(vm: &mut Vm, name: &str) -> bool {
    define_host_global(vm, name)
}

/// Defines one host global by name; false when there is none.
fn define_host_global(vm: &mut Vm, name: &str) -> bool {
    let v = match name {
        "require" if !has_host_global(vm, name) => {
            native(vm, "require", 1, require_native, Value::Undef)
        }
        IMPORT_GLOBAL => native(vm, "import", 2, import_native, Value::Undef),
        _ => {
            let globals = vm.host.globals.clone();
            let Some((_, value)) = globals.iter().find(|(n, _)| n == name) else {
                return false;
            };
            let place = Place {
                global: Some(vec![name.into()]),
                installed: true,
                within: None,
            };
            let v = from_host(vm, value, name, &place, 0).unwrap_or(Value::Undef);
            // The runtime keeps its globals, whole or not.
            vm.host.partial = false;
            v
        }
    };
    global(vm, name, v);
    true
}

/// Whether the run's host globals have one by this name, which wins over a built-in of the same name.
pub(crate) fn has_host_global(vm: &Vm, name: &str) -> bool {
    vm.host.globals.iter().any(|(n, _)| n == name)
}

fn global(vm: &mut Vm, name: &str, v: Value) {
    let a = vm.atoms.intern(name);
    vm.global_map.insert(a, v);
}

pub(crate) fn native(vm: &mut Vm, name: &str, length: u8, f: NativeFn, data: Value) -> Value {
    let name = vm.atoms.intern(name);
    let proto = vm.realm.function_proto;
    Value::Obj(vm.alloc(Obj::new(
        Some(proto),
        Kind::Native {
            f,
            data: Slot::pack(data),
            name,
            length,
            ctor: false,
            fast: FastMath::None,
        },
    )))
}

// ---------- host calls ----------

/// How a call's future begins: a new call, an idempotent call run again on resume, or a started durable call
/// reconnected to its work through its data.
pub enum Start {
    Call,
    Again,
    Wait(Kept),
}

/// A promise was rejected with nothing to handle it: a warning, unless something handles it before the run ends.
pub fn unhandled(vm: &mut Vm, p: Id, reason: Value) {
    if vm.fatal.is_none() {
        vm.host.unhandled.push((p, reason));
    }
}

/// A reaction was attached to a rejected promise, so its rejection is handled after all.
#[inline]
pub fn handled(vm: &mut Vm, p: Id) {
    if !vm.host.unhandled.is_empty() {
        vm.host.unhandled.retain(|(q, _)| *q != p);
    }
}

/// Stops the run at once: it ends interrupted, and calls still running are interrupted with it.
pub fn interrupt(vm: &mut Vm) {
    vm.host.interrupted = true;
    if vm.fatal.is_none() {
        vm.fatal = Some((
            DiagnosticKind::ExecutionFailure,
            crate::diagnostic::Interrupted.to_string(),
        ));
    }
}

/// Settles a host call's promise with what it ended with.
#[inline]
pub fn settle(vm: &mut Vm, p: Id, s: Settlement) {
    match s {
        Settlement::Interrupted => interrupt(vm),
        Settlement::Undefined => vm.fulfill(p, Value::Undef),
        Settlement::Failure(f) => {
            let e = failure_value(vm, f.kind, f.message, f.suggestions);
            vm.reject(p, e);
        }
        Settlement::Lost(message, site) => {
            let e = vm.type_error(&message);
            locate_settled(vm, &e, site, Some(p));
            vm.reject(p, e);
        }
        Settlement::Host(mut settled) => {
            let Settled {
                result,
                label,
                owner,
                site,
            } = &mut *settled;
            match &mut result.0 {
                Ok(v) => {
                    let v = result_from_host(vm, v, label, owner.as_deref());
                    match v {
                        Ok(v) => {
                            result.1 = true;
                            vm.fulfill(p, v)
                        }
                        Err(e) => {
                            // The reference converts the value at the call, so its errors point there.
                            locate_settled(vm, &e, *site, Some(p));
                            vm.reject(p, e)
                        }
                    }
                }
                Err(HostValue::Interrupt) => interrupt(vm),
                Err(thrown) => {
                    let e = thrown_value(vm, thrown, label, *site, Some(p));
                    vm.reject(p, e);
                }
            }
        }
    }
}

/// What a host function threw, as the program sees it: a failure keeps its kind and suggestions, and a
/// [`HostValue::Located`] is an error of its class located at `site`, the call's, with its own fields.
fn thrown_value(
    vm: &mut Vm,
    thrown: &HostValue,
    label: &str,
    site: Option<crate::bytecode::CallSite>,
    settled: Option<Id>,
) -> Value {
    let e = match thrown {
        HostValue::Located(he) => {
            let proto = error_proto(vm, he.name.as_str().unwrap_or_default());
            let e = vm.failure(
                proto,
                &he.message.to_run_text(),
                DiagnosticKind::ExecutionFailure,
            );
            if let Value::Obj(id) = e {
                error_fields(vm, id, he, label, 0);
            }
            locate_settled(vm, &e, site, settled);
            e
        }
        HostValue::Failure(f) => {
            let e = failure_value(
                vm,
                DiagnosticKind::named(&f.kind),
                f.message.clone(),
                f.suggestions.clone(),
            );
            // Made at the call: its `stack` is the program's there.
            if let (Value::Obj(id), Some(s)) = (e, site) {
                vm.host_failure_stack(id, s.offset(), s.source(), settled);
            }
            e
        }
        thrown => from_host(vm, thrown, label, &Place::default(), 0).unwrap_or_else(|e| e),
    };
    // The caller discards what was thrown, whole or not.
    vm.host.partial = false;
    e
}

/// Points an error the VM made, not yet located, at a host call's source site.
pub(crate) fn locate_at(vm: &mut Vm, e: &Value, site: Option<crate::bytecode::CallSite>) {
    locate_settled(vm, e, site, None);
}

/// `locate_at` for a call that settles `settled` while the program is elsewhere (see `Vm::stack_trace_at`).
fn locate_settled(
    vm: &mut Vm,
    e: &Value,
    site: Option<crate::bytecode::CallSite>,
    settled: Option<Id>,
) {
    if let Value::Obj(id) = e
        && let Kind::Error(Some(f)) = &mut vm.heap[*id as usize].kind
        && f.offset.is_none()
        && let Some(s) = site
    {
        f.offset = Some(s.offset());
        f.source = s.source();
        let id = *id;
        vm.locate_stack_settled(id, s.offset(), s.source(), settled);
    }
}

pub(crate) fn failure_value(
    vm: &mut Vm,
    kind: DiagnosticKind,
    message: HostString,
    suggestions: Vec<HostString>,
) -> Value {
    let proto = vm.realm.error_proto;
    let e = vm.failure(proto, &message.to_run_text(), kind);
    if let Value::Obj(id) = e {
        if let Kind::Error(Some(f)) = &mut vm.heap[id as usize].kind {
            f.host = true;
        }
        // A host's failure has no site of its own: its `stack` names where a handler catches it.
        vm.stack_at_handler(id);
    }
    if !suggestions.is_empty()
        && let Value::Obj(id) = e
    {
        vm.host.suggestions.insert(id, suggestions);
    }
    e
}

/// Calls the function a namespace path names, as the reference's `callNamespace`: `resolve` gives the function, or
/// the failure the call throws.
pub fn call_namespace(vm: &mut Vm, id: Id, args: &[Value], callee: Value) -> Res {
    let ns = vm.ns_path(id);
    let Some((namespace, _)) = vm.host.host_namespaces.get(&ns.root) else {
        let message = format!("The namespace {} is not available.", vm.atoms.text(ns.root));
        return Err(vm.type_error(&message));
    };
    let resolve = namespace.resolve.clone();
    let resolved = match home_of(vm) {
        None => resolve(&ns.keys),
        Some(home) => {
            let keys = ns.keys.clone();
            let Some(resolved) = home.run(move || resolve(&keys)) else {
                interrupt(vm);
                return Err(Value::Undef);
            };
            resolved
        }
    };
    let f = match resolved {
        Resolved::Missing(f) => {
            let e = failure_value(vm, DiagnosticKind::named(&f.kind), f.message, f.suggestions);
            if let (Value::Obj(id), Some(s)) = (e, vm.call_location()) {
                vm.host_failure_stack(id, s.offset(), s.source(), None);
            }
            return Err(e);
        }
        Resolved::Function(f) => Callee::Fn(f),
        Resolved::Durable(f) => Callee::Durable(f),
    };
    // Where the function is among the globals, which only a call that may start again on resume needs.
    let path = match &f {
        Callee::Fn(f) if !f.idempotent => None,
        _ => vm
            .host
            .host_namespaces
            .get(&ns.root)
            .map(|(_, global)| global.iter().chain(ns.keys.iter()).cloned().collect()),
    };
    let target = Target {
        label: vm.ns_label(&ns),
        path,
        owner: None,
    };
    call_host(vm, &f, Value::Undef, args, target, callee)
}

/// The raw strings of a tagged template's strings array in the first argument: one of the template objects the program
/// made (`Vm::template_object`, one per site), whose fixed `raw` holds them. A plain array with a `raw` is not one.
fn template_raw(vm: &mut Vm, args: &[Value]) -> Option<Vec<HostString>> {
    let Some(Value::Obj(id)) = args.first() else {
        return None;
    };
    if !vm.template_objs_ref().contains(&Some(*id)) {
        return None;
    }
    let key = vm.atoms.intern_static("raw");
    let props = &vm.heap[*id as usize].props;
    let Value::Obj(raw) = props.get(key, &vm.shapes)? else {
        return None;
    };
    let Kind::Array(items) = &vm.heap[raw as usize].kind else {
        return None;
    };
    items
        .iter()
        .map(|s| s.str_id().map(|id| HostString::from_run_text(vm.text(id))))
        .collect()
}

/// Where a host function is, and how its calls are named and saved: the reference's `HostTarget`.
struct Target {
    label: String,
    path: Option<Vec<HostString>>,
    owner: Option<String>,
}

/// A synchronous `Returned::Block` host call parked cooperatively on the driving thread.
pub(crate) struct PendingBlock {
    pub(crate) work: BoxFuture<'static, HostResult>,
    pub(crate) result: Option<HostResult>,
    call_id: u64,
    target: Target,
    thenable: bool,
    /// When the wait on the driving thread last resumed, to exclude it from `Clock::Wall` slices.
    pub(crate) wall_since: crate::time::Instant,
}

/// Calls a host function from the program, which reached it as `callee`. Its arguments cross to the host now. An
/// async or durable function's call starts at once and the program gets its promise; a failure crossing rejects it.
/// A synchronous one is called now: its value crosses back at once, and work it left pending is a promise. When the
/// runtime awaits promises in arguments and one hasn't fulfilled, the call waits for them first.
fn call_host(
    vm: &mut Vm,
    f: &Callee,
    this: Value,
    args: &[Value],
    target: Target,
    callee: Value,
) -> Res {
    if let Callee::Fn(f) = f
        && let Body::Direct(body) = &f.body
    {
        let label = vm.host.shared.watched().then_some(target.label);
        return crate::session::call_direct(vm, body.clone(), this, args, label);
    }
    let takes = matches!(f, Callee::Fn(f) if f.takes_functions);
    let raw = template_raw(vm, args);
    vm.lends.clear();
    let concurrent = match f {
        Callee::Durable(_) => true,
        Callee::Fn(f) => f.is_async(),
        Callee::Local { .. } | Callee::Reclaimed => false,
    };
    let mut back = false;
    // Program getters in the arguments run first, as program code, before anything else happens for the call: no
    // promise, no call id. The call is then made again with their values (`Vm::with_reads`).
    let crossed =
        match vm.with_reads(|vm| host_args(vm, args, &target.label, takes.then_some(&mut back))) {
            crate::accessors::WithReads::Done(r) => r,
            // An async call reads them in a frame that settles its promise, so a getter that throws rejects it.
            crate::accessors::WithReads::Prefetch(_)
                if concurrent && vm.reads.table.is_empty() && !reading_for_call(vm) =>
            {
                let p = vm.new_promise();
                let (u, z) = (Value::Undef, Value::Num(0.0));
                let mut slots = vec![
                    Value::Num(crate::promise::TRY as f64),
                    Value::Obj(p),
                    u,
                    z,
                    callee,
                    u,
                    Value::Num(args.len() as f64),
                ];
                slots.extend_from_slice(args);
                return vm.enter_native_with(
                    crate::native::NativeOp::Settle,
                    READ_FOR_CALL,
                    u,
                    u,
                    &slots,
                );
            }
            crate::accessors::WithReads::Prefetch(missing) => return Err(vm.prefetch(missing)),
        };
    // What the arguments can't cross fails at the call, as the reference locates it.
    let crossed = match crossed {
        Err(e) => {
            let site = vm.call_location();
            locate_at(vm, &e, site);
            Err(e)
        }
        ok => ok,
    };
    if concurrent {
        let site = vm.call_location();
        // The program runs on while the call works: it gets copies of the bytes of the typed arrays it was passed.
        copy_lends(vm);
        let host_args = match crossed {
            Ok(Args::Ready(host_args)) => host_args,
            Ok(Args::Wait(promises)) => {
                let p = vm.new_promise();
                crate::cross::wait_async(vm, promises, callee, args, p);
                return Ok(Value::Obj(p));
            }
            Err(e) if vm.fatal.is_none() => {
                let p = vm.new_promise();
                vm.reject(p, e);
                return Ok(Value::Obj(p));
            }
            Err(e) => return Err(e),
        };
        let p = vm.new_promise();
        let call = vm.host.next_call();
        let r = Restart {
            promise: p,
            call,
            label: target.label,
            path: target.path,
            args: host_args,
            owner: target.owner,
            site,
            start: Start::Call,
            raw,
        };
        vm.host
            .queued
            .push(Queued::Call(p, f.clone(), Box::new(r), back));
        return Ok(Value::Obj(p));
    }
    let Callee::Fn(f) = f else {
        unreachable!("durable functions are concurrent")
    };
    let host_args = match crossed {
        Ok(Args::Ready(host_args)) => host_args,
        Ok(Args::Wait(promises)) => {
            vm.lends.clear();
            return crate::cross::wait_sync(vm, promises, callee, args);
        }
        Err(e) => {
            vm.lends.clear();
            return Err(e);
        }
    };
    // The program waits for the call: it lends the call the bytes of the typed arrays it was passed, until it returns.
    lend(vm);
    let Body::Sync(body) = &f.body else {
        unreachable!("a synchronous function has a synchronous body")
    };
    let call_id = vm.host.next_call();
    vm.host.enter_sync(call_id, target.label.clone());
    let call_site = vm.call_location();
    let call = vm
        .host
        .call(call_id, vm.call_site_code(call_site))
        .with_raw(raw);
    // Host work, which neither the CPU time nor the stretch under `Limits::slice_ms` counts.
    let span = vm.host_span();
    let returned = match home_of(vm) {
        None => body(host_args, &call),
        Some(home) => {
            let body = body.clone();
            home.run(move || body(host_args, &call))
                .unwrap_or(Returned::Now(Err(HostValue::Interrupt)))
        }
    };
    let returned = match returned {
        // The run waits for the work: the reference's driver takes over, starting the calls queued so far.
        Returned::Block(work) => {
            return handle_block(vm, f.thenable, work, target, call_id, callee, span);
        }
        returned => returned,
    };
    vm.end_host_span(span);
    vm.host.leave_sync();
    if !vm.lends.is_empty() {
        take_back(vm);
    }
    let r = sync_result(vm, f.thenable, returned, target, call_id);
    vm.lends.clear();
    r
}

/// Cold path for a synchronous host call that returned `Returned::Block`: either yields cooperatively to
/// `Program::poll_run` at `run_depth == 1` on the driving thread, or blocks (cooperatively via `ToHome::Await`
/// when offloaded on a worker thread, inline otherwise).
#[cold]
#[inline(never)]
fn handle_block(
    vm: &mut Vm,
    thenable: bool,
    work: BoxFuture<'static, HostResult>,
    target: Target,
    call_id: u64,
    callee: Value,
    span: Option<crate::time::Instant>,
) -> Res {
    vm.host.next_epoch();
    launch_inner(vm);
    if home_of(vm).is_none() && vm.cooperative_block && vm.run_depth() == 1 {
        // End the host span for `body` + `launch_inner` before yielding; `Program::poll_run` excludes
        // the wait and each poll of `work` from CPU time and slices.
        vm.end_host_span(span);
        let sub = if matches!(callee, Value::Obj(id) if vm.is_namespace(id)) {
            2
        } else {
            1
        };
        if let Err(e) = vm.enter_native_with(
            crate::native::NativeOp::EntryPause,
            sub,
            Value::Undef,
            Value::Undef,
            &[],
        ) {
            drop(work);
            vm.host.leave_sync();
            take_back(vm);
            vm.lends.clear();
            return Err(e);
        }
        vm.pending_block = Some(Box::new(PendingBlock {
            work,
            result: None,
            call_id,
            target,
            thenable,
            wall_since: crate::time::Instant::now(),
        }));
        return Ok(Value::Undef);
    }
    let host_result = block(vm, work);
    vm.end_host_span(span);
    vm.host.leave_sync();
    take_back(vm);
    let r = sync_result(vm, thenable, Returned::Now(host_result), target, call_id);
    vm.lends.clear();
    r
}

/// Step function for `NativeOp::EntryPause` with `sub != 0`: pauses a resumable run at `run_depth == 1` so
/// `Program::poll_run` can poll `PendingBlock::work` cooperatively, then delivers its result or thrown error.
#[cold]
#[inline(never)]
pub(crate) fn block_step(vm: &mut Vm, sub: u16) -> Result<crate::native::Step, Value> {
    if vm.run_depth() == 1
        && vm.cooperative_block
        && vm
            .pending_block
            .as_ref()
            .is_some_and(|pb| pb.result.is_none())
    {
        if let Some(f) = vm.frames.last_mut() {
            f.pc = crate::native::START;
        }
        vm.suspended = true;
        return Err(Value::Uninit);
    }
    let Some(pb) = vm.pending_block.take() else {
        return Ok(crate::native::Step::Done(Value::Undef));
    };
    let host_result = match pb.result {
        Some(r) => r,
        None => {
            // Re-entrant Rust frame (`run_depth > 1`) or non-cooperative entry: block inline.
            let span = vm.host_span();
            let r = block(vm, pb.work);
            vm.end_host_span(span);
            r
        }
    };
    vm.host.leave_sync();
    take_back(vm);
    let r = sync_result(
        vm,
        pb.thenable,
        Returned::Now(host_result),
        pb.target,
        pb.call_id,
    );
    vm.lends.clear();
    if sub == 2 {
        vm.bytecode_builtin();
    }
    r.map(crate::native::Step::Done)
}

/// Cancels an in-progress cooperative `Returned::Block` wait (on timeout, fatal error, or `Program::drop`):
/// drops its future on the driving thread, clears the sync-call guard, and returns any lent typed-array bytes.
#[cold]
#[inline(never)]
pub(crate) fn abandon_pending_block(vm: &mut Vm) {
    if let Some(pb) = vm.pending_block.take() {
        vm.suspended = false;
        drop(pb);
        vm.host.leave_sync();
        take_back(vm);
        vm.lends.clear();
    }
}

/// What a synchronous call's result is to the program, once the bytes it was lent are back.
#[inline(always)]
fn sync_result(
    vm: &mut Vm,
    thenable: bool,
    returned: Returned,
    target: Target,
    call_id: u64,
) -> Res {
    match returned {
        Returned::Now(Err(HostValue::Interrupt)) | Returned::Block(_) => {
            interrupt(vm);
            Err(Value::Undef)
        }
        Returned::Now(Ok(mut v)) => {
            let site = vm.call_location();
            let v = result_from_host(vm, &mut v, &target.label, target.owner.as_deref())
                .inspect_err(|e| {
                    locate_at(vm, e, site);
                    std::mem::take(&mut v).discard();
                })?;
            Ok(if thenable { promise_like(vm, v) } else { v })
        }
        Returned::Now(Err(thrown)) => {
            let site = vm.call_location();
            let e = thrown_value(vm, &thrown, &target.label, site, None);
            thrown.discard();
            Err(e)
        }
        Returned::Pending(work) => {
            let site = vm.call_location();
            let p = vm.new_promise();
            let (label, owner) = (target.label.clone(), target.owner.clone());
            let future: BoxFuture<'_, Settlement> =
                Box::pin(async move { Settlement::host(work.await, label, owner, site) });
            let in_flight = InFlight {
                promise: p,
                call: call_id,
                label: target.label,
                path: None,
                args: Vec::new(),
                owner: None,
                site,
                kind: CallKind::Blocking,
                raw: None,
                holds_functions: false,
                detached: Arc::default(),
            };
            vm.host
                .queued
                .push(Queued::Work(p, future, Box::new(in_flight)));
            Ok(Value::Obj(p))
        }
    }
}

/// The handle on storage `store` that a call's arguments share, one per buffer however many views of it cross. It is
/// empty until the call is made (`lend`, `copy_lends`).
fn lend_handle(vm: &mut Vm, store: Id) -> crate::host_function::SharedBytes {
    if let Some((_, h)) = vm.lends.iter().find(|(s, _)| *s == store) {
        return h.clone();
    }
    let h = crate::host_function::SharedBytes::default();
    vm.lends.push((store, h.clone()));
    h
}

/// Fills the handles with copies of their buffers' bytes, for a call the program doesn't wait for.
fn copy_lends(vm: &mut Vm) {
    for (store, h) in std::mem::take(&mut vm.lends) {
        *h.lock() = crate::builtins::bytes::storage(vm, store).to_vec();
    }
}

/// Moves each buffer's bytes into its handle, for a call the program waits for: no copy is made.
fn lend(vm: &mut Vm) {
    for (store, h) in &vm.lends {
        if let Some(data) = vm.heap.bytes_of(*store) {
            *h.lock() = std::mem::take(data);
        }
    }
}

/// Moves the bytes a call was lent back into their buffers, whatever the host did with the handles.
fn take_back(vm: &mut Vm) {
    let lends = std::mem::take(&mut vm.lends);
    for (store, h) in &lends {
        let data = std::mem::take(&mut *h.lock());
        if let Some(slot) = vm.heap.bytes_of(*store) {
            *slot = data;
        }
    }
    vm.lends = lends;
}

/// Waits on the thread for work a synchronous call blocks on, while the run's other host calls keep running: what they
/// complete with waits in the inbox. The run's timeout stops the wait; the call then fails as the run times out. While
/// the run is on its worker, the wait and the other calls' polls happen where the run is driven.
fn block(vm: &mut Vm, work: BoxFuture<'static, HostResult>) -> HostResult {
    // Under `Clock::ThreadCpu`, the wait counts on the wall clock, against the backstop (see `cpu.rs`).
    let deadline = vm.limits.timeout_ms.map(|ms| match &vm.cpu {
        None => vm.start + std::time::Duration::from_millis(ms),
        Some(c) => crate::time::Instant::now() + c.wait_left(std::time::Duration::from_millis(ms)),
    });
    let began = crate::time::Instant::now();
    let (settled, done) = match home_of(vm) {
        None => wait(&mut vm.host.tasks, work, deadline),
        Some(home) => {
            let mut tasks = std::mem::take(&mut vm.host.tasks);
            let Some((tasks, settled, done)) = home.block_on(async move {
                let mut settled = Vec::new();
                let mut armed = false;
                let mut work = work;
                let done = std::future::poll_fn(|cx| {
                    tasks.set_parent(Some(cx.waker()));
                    settled.extend(tasks.poll_ready());
                    if let Poll::Ready(r) = work.as_mut().poll(cx) {
                        return Poll::Ready(Some(r));
                    }
                    match deadline {
                        Some(at) if crate::time::Instant::now() >= at => Poll::Ready(None),
                        Some(at) if !armed => {
                            armed = true;
                            crate::exec::wake_at(at, &tasks.parent_waker());
                            Poll::Pending
                        }
                        _ => Poll::Pending,
                    }
                })
                .await;
                tasks.set_parent(None);
                (tasks, settled, Some(done))
            }) else {
                return Err(HostValue::Interrupt);
            };
            vm.host.tasks = tasks;
            (settled, done)
        }
    };
    if let Some(c) = &mut vm.cpu {
        c.waited(began.elapsed());
    }
    for (p, s) in settled {
        vm.host.settled(p);
        vm.inbox.push_back((p, s));
    }
    match done {
        Some(Some(r)) => r,
        Some(None) => {
            let _ = vm.check_time();
            Err(HostValue::Undefined)
        }
        None => {
            vm.fatal = Some((
                DiagnosticKind::ExecutionFailure,
                "A synchronous host function waits for work that isn't ready, which a thread can't wait for on \
                 wasm32: return it as a promise instead (`Returned::Pending`), or make the function async."
                    .into(),
            ));
            Err(HostValue::Undefined)
        }
    }
}

/// Polls `work` to its end or the deadline, and the run's other host calls meanwhile: what they complete with, in
/// order, and the work's result, `Some(None)` past the deadline, `None` if the thread can't wait for it (wasm32).
fn wait(
    tasks: &mut crate::exec::Tasks<'static, Settlement>,
    mut work: BoxFuture<'static, HostResult>,
    deadline: Option<crate::time::Instant>,
) -> (Vec<(Id, Settlement)>, Option<Option<HostResult>>) {
    let mut settled = Vec::new();
    let mut armed = false;
    let done = block_on(std::future::poll_fn(|cx| {
        tasks.set_parent(Some(cx.waker()));
        settled.extend(tasks.poll_ready());
        if let Poll::Ready(r) = work.as_mut().poll(cx) {
            return Poll::Ready(Some(r));
        }
        match deadline {
            Some(at) if crate::time::Instant::now() >= at => Poll::Ready(None),
            Some(at) if !armed => {
                armed = true;
                crate::exec::wake_at(at, cx.waker());
                Poll::Pending
            }
            _ => Poll::Pending,
        }
    }));
    tasks.set_parent(None);
    (settled, done)
}

/// Where host code runs while the run computes on its worker thread; `None` while it runs where it is driven.
fn home_of(vm: &Vm) -> Option<crate::offload::Home> {
    crate::offload::home(&vm.host.offload).cloned()
}

/// Runs a future for a call, recorded as in flight while it runs.
fn track(
    vm: &mut Vm,
    p: Id,
    future: BoxFuture<'static, Settlement>,
    in_flight: impl FnOnce() -> InFlight,
) {
    match vm
        .host
        .tasks
        .spawn(p, future, crate::offload::home(&vm.host.offload))
    {
        Poll::Ready(s) => vm.inbox.push_back((p, s)),
        Poll::Pending => vm.host.calls.push(in_flight()),
    }
}

/// Starts an async or durable call whose promise is `p`, or starts one again on resume.
fn spawn_call(vm: &mut Vm, p: Id, f: &Callee, mut r: Restart, holds_functions: bool) {
    let call = vm
        .host
        .call(r.call, vm.call_site_code(r.site))
        .with_raw(r.raw.clone());
    let home = home_of(vm);
    let detached = Arc::new(AtomicBool::new(false));
    let (label, owner, site) = (r.label.clone(), r.owner.clone(), r.site);
    let (kind, future): (CallKind, BoxFuture<'static, Settlement>) = match f {
        Callee::Fn(f) => {
            let Body::Async(body) = &f.body else {
                unreachable!("only async functions are called concurrently")
            };
            // Only an idempotent call starts again on resume, with the same arguments.
            let (kind, args) = match f.idempotent {
                true => (CallKind::Idempotent, r.args.clone()),
                false => (CallKind::Blocking, std::mem::take(&mut r.args)),
            };
            let work = match &home {
                None => body(args, call),
                Some(home) => {
                    let body = body.clone();
                    home.run(move || body(args, call))
                        .unwrap_or_else(|| Box::pin(async { Err(HostValue::Interrupt) }))
                }
            };
            (
                kind,
                Box::pin(async move { Settlement::host(work.await, label, owner, site) }),
            )
        }
        Callee::Local { .. } | Callee::Reclaimed => {
            unreachable!("local/reclaimed functions are never spawned asynchronously")
        }
        Callee::Durable(d) => {
            let again = match std::mem::replace(&mut r.start, Start::Call) {
                Start::Wait(data) => Some(data),
                _ => None,
            };
            let data = Arc::new(Mutex::new(again.as_ref().map(|d| Kept(d.copy()))));
            let durable = DurableCall {
                call: call.clone(),
                args: r.args.clone(),
            };
            let (d2, phase, waiting) = (d.clone(), data.clone(), durable.clone());
            let started: BoxFuture<'static, Result<Data, HostValue>> = match again {
                Some(data) => Box::pin(async move { Ok(data.into_inner()) }),
                None => match &home {
                    None => (d.start)(r.args.clone(), call),
                    Some(home) => {
                        let (d, args) = (d.clone(), r.args.clone());
                        home.run(move || (d.start)(args, call))
                            .unwrap_or_else(|| Box::pin(async { Err(HostValue::Interrupt) }))
                    }
                },
            };
            let future: BoxFuture<'static, Settlement> = Box::pin(async move {
                let result = match started.await {
                    Ok(data) => {
                        *phase.lock().unwrap_or_else(|e| e.into_inner()) = Some(Kept(data.copy()));
                        let r = (d2.wait)(data, waiting).await;
                        // Finished: there is nothing left to cancel.
                        *phase.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        r
                    }
                    Err(e) => Err(e),
                };
                Settlement::host(result, label, owner, site)
            });
            (CallKind::Durable(data, d.clone(), durable), future)
        }
    };
    track(vm, p, future, || InFlight {
        promise: p,
        call: r.call,
        label: r.label,
        path: r.path,
        args: r.args,
        owner: r.owner,
        site: r.site,
        kind,
        raw: r.raw,
        holds_functions,
        detached,
    });
}

/// Starts a restored call in flight again: an idempotent one runs again with its key, a started durable one waits on
/// its data. A function no longer at its path fails the call.
pub fn restart(vm: &mut Vm, r: Restart) {
    let p = r.promise;
    let found = r.path.as_deref().and_then(|path| vm.host.resolve(path));
    match found {
        Some(f) => spawn_call(vm, p, &f, r, false),
        None => {
            let message = format!("{} is not available in this runtime.", r.label);
            vm.inbox.push_back((
                p,
                Settlement::Failure(Failed::from_parts(
                    DiagnosticKind::ExecutionFailure,
                    message.into(),
                    Vec::new(),
                )),
            ));
        }
    }
}

/// The prototype of a sync-thenable function's object results: an ordinary object whose `then`, `catch` and
/// `finally` act on a settled copy, so a result can be used directly, awaited, or chained, while data views see only
/// its own fields.
fn promise_like(vm: &mut Vm, v: Value) -> Value {
    if let Value::Obj(id) = v
        && matches!(vm.heap[id as usize].kind, Kind::Ordinary)
        && vm.heap[id as usize].proto() == Some(vm.realm.object_proto)
    {
        let proto = promise_like_proto(vm);
        vm.heap[id as usize].set_proto(Some(proto));
    }
    v
}

fn promise_like_proto(vm: &mut Vm) -> Id {
    if let Some(id) = vm.host.promise_like {
        return id;
    }
    let object_proto = vm.realm.object_proto;
    let id = vm.alloc(Obj::new(Some(object_proto), Kind::Ordinary));
    for (name, length) in [("then", 2u8), ("catch", 1), ("finally", 1)] {
        let key = vm.atoms.intern(name);
        let f = native(
            vm,
            name,
            length,
            promise_like_method,
            Value::Str(vm.atoms.atom_str(key)),
        );
        vm.define_hidden(id, key, f);
    }
    vm.host.promise_like = Some(id);
    id
}

fn promise_like_method(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let Value::Obj(source) = this else {
        return Err(vm.type_error("Method called on a non-object"));
    };
    let copy = vm.new_object();
    for (k, v) in vm.own_entries(source) {
        vm.define(copy, k, v);
    }
    let p = vm.new_promise();
    vm.fulfill(p, Value::Obj(copy));
    let Value::Str(name) = vm.native_data(callee) else {
        return Ok(Value::Undef);
    };
    // As the reference does, the promise's own `then`, `catch` or `finally` runs, whatever the program put on
    // `Promise.prototype`: it only registers its reactions.
    let derived = vm.new_promise();
    let (first, second) = (crate::builtins::arg(args, 0), crate::builtins::arg(args, 1));
    let reaction = match vm.text(name) {
        "then" => crate::vm::Reaction::Then {
            on_ful: Slot::pack(first),
            on_rej: Slot::pack(second),
            derived,
        },
        "catch" => crate::vm::Reaction::Then {
            on_ful: Slot::UNDEF,
            on_rej: Slot::pack(first),
            derived,
        },
        _ if vm.is_callable(&first) => crate::vm::Reaction::Finally {
            cleanup: Slot::pack(first),
            derived,
        },
        _ => crate::vm::Reaction::Resolve(derived),
    };
    vm.perform_then(p, reaction);
    Ok(Value::Obj(derived))
}

// ---------- crossing ----------

/// What a host call's arguments came to: copies ready for the host, or the promises among them that haven't
/// fulfilled, in the order they were met, which the call waits for before its arguments cross again.
pub enum Args {
    Ready(Vec<HostValue>),
    Wait(Vec<Value>),
}

/// Where a value crossing from the host is: among the run's host globals, at `global` (so a function there can be
/// found again on resume), or inside a value a host function with `snapshot` hooks returned (`within`).
#[derive(Clone, Default)]
struct Place {
    global: Option<Vec<HostString>>,
    /// Whether it is among the globals at all, even where no path of names leads: inside an array, a Map or a Set.
    installed: bool,
    within: Option<String>,
}

impl Place {
    fn child(&self, key: Option<&HostString>) -> Place {
        Place {
            global: match (&self.global, key) {
                (Some(path), Some(key)) => {
                    let mut path = path.clone();
                    path.push(key.clone());
                    Some(path)
                }
                _ => None,
            },
            installed: self.installed,
            within: self.within.clone(),
        }
    }
}

/// A host function's arguments as host values, as the reference's `toHost` copies them under the runtime's
/// translation (see `to_host`), or the promises among them to wait for first. With `back`, a function from a host
/// result crosses back as itself, and `back` says whether one did.
fn host_args(
    vm: &mut Vm,
    args: &[Value],
    label: &str,
    mut back: Option<&mut bool>,
) -> Result<Args, Value> {
    let mut waiting = Vec::new();
    let mut out = Vec::with_capacity(args.len());
    for (i, a) in args.iter().enumerate() {
        let mut seen = Vec::new();
        let mut cx = ToHost {
            callee: label,
            arg: i,
            seen: &mut seen,
            waiting: &mut waiting,
            back: back.as_deref_mut(),
            max: vm.value_depth(),
        };
        let v = to_host(vm, a, 0, &mut cx)?;
        out.push(v.unwrap_or(HostValue::Undefined));
    }
    if !waiting.is_empty() {
        return Ok(Args::Wait(waiting));
    }
    Ok(Args::Ready(out))
}

/// The `Settle` frame's sub-op for an async host call whose arguments' getters it reads before calling it again.
const READ_FOR_CALL: u16 = 1;

/// Whether the call is the one that frame makes, which reads its getters ahead as a sync call does.
fn reading_for_call(vm: &Vm) -> bool {
    matches!(
        vm.frames.last().map(|f| f.kind),
        Some(crate::vm::FrameKind::Native(
            crate::native::NativeOp::Settle,
            READ_FOR_CALL
        ))
    )
}

/// What a copy for the host carries along.
struct ToHost<'a> {
    /// Names the call in messages, with the argument's position: `Argument 1 to fetch`, made only when one needs it.
    callee: &'a str,
    arg: usize,
    seen: &'a mut Vec<Id>,
    waiting: &'a mut Vec<Value>,
    back: Option<&'a mut bool>,
    /// The run's value depth.
    max: usize,
}

impl ToHost<'_> {
    fn label(&self) -> String {
        format!("Argument {} to {}", self.arg + 1, self.callee)
    }
}

/// The host function behind a function the program got inside a host result, which crosses back as itself to a host
/// function that takes functions. The functions among the globals don't: what the host runs around their calls runs
/// only when the program calls them.
fn hosted(vm: &Vm, id: Id) -> Option<HostFunction> {
    let Kind::Native { f, data, .. } = &vm.heap[id as usize].kind else {
        return None;
    };
    if !data.is_num() || !std::ptr::fn_addr_eq(*f, host_native as crate::vm::NativeFn) {
        return None;
    }
    let entry = vm.host.functions.get(data.f() as usize)?;
    match &entry.f {
        Callee::Fn(f) if !entry.installed => Some(f.clone()),
        _ => None,
    }
}

/// What a suspend would lose: the streaming response calls whose body can still deliver data, and the active guards
/// of host functions the run still reaches, in the order a walk from its roots meets them.
#[derive(Default)]
pub(crate) struct SuspendBlockers {
    pub responses: Vec<String>,
    pub guards: Vec<String>,
}

/// The host functions the run still reaches that block a suspend: a streaming response's body, which would resume
/// without its data, or an active [`SuspendGuard`](crate::SuspendGuard), which would lose its resource.
pub(crate) fn suspend_blockers(vm: &Vm) -> SuspendBlockers {
    use crate::reach::Ref;
    // A run with no active guard anywhere pays nothing: no bitmaps, no walk of the heap.
    if !vm.host.functions.iter().any(|entry| {
        matches!(&entry.f, Callee::Fn(hf) if hf.suspend_guard.as_ref().is_some_and(|g| g.is_active()))
    }) {
        return SuspendBlockers::default();
    }
    let mut out = SuspendBlockers::default();
    let mut objects = vec![false; vm.heap.len()];
    let mut cells = vec![false; vm.cells.len()];
    let mut work: Vec<Id> = Vec::new();
    let mut see = |r: Ref, work: &mut Vec<Id>| match r {
        Ref::Obj(id) => {
            if let Some(seen) = objects.get_mut(id as usize)
                && !*seen
            {
                *seen = true;
                work.push(id);
            }
        }
        // A stack slot that only looks like a cell's index may name no cell.
        Ref::Cell(c) => {
            if let Some(seen) = cells.get_mut(c as usize)
                && !*seen
            {
                *seen = true;
                if let Value::Obj(id) = vm.cells[c as usize].get()
                    && let Some(seen) = objects.get_mut(id as usize)
                    && !*seen
                {
                    *seen = true;
                    work.push(id);
                }
            }
        }
        Ref::Str(_) | Ref::Atom(_) | Ref::Shape(_) => {}
    };
    crate::reach::roots(vm, &mut |r| see(r, &mut work));
    while let Some(id) = work.pop() {
        let o = &vm.heap[id as usize];
        if let Kind::Native { f, data, .. } = &o.kind
            && data.is_num()
            && std::ptr::fn_addr_eq(*f, host_native as crate::vm::NativeFn)
            && let Some(FnEntry {
                f: Callee::Fn(hf), ..
            }) = vm.host.functions.get(data.f() as usize)
            && let Some(guard) = &hf.suspend_guard
            && guard.is_active()
        {
            let target = if guard.is_streaming() {
                &mut out.responses
            } else {
                &mut out.guards
            };
            let reason = guard.reason();
            if !target.iter().any(|seen| seen == reason) {
                target.push(reason.to_owned());
            }
        }
        let mut found = Vec::new();
        crate::reach::head(o, &mut |r| found.push(r));
        crate::reach::bulk_of::<false>(o, &vm.shapes, 0, usize::MAX, &mut |r| found.push(r));
        for r in found {
            see(r, &mut work);
        }
    }
    out
}

/// How the reference describes a value that cannot be passed to the host.
pub(crate) fn describe(vm: &Vm, v: &Value) -> &'static str {
    match v {
        Value::Sym(_) => "a symbol",
        Value::Token(_) => "an object",
        Value::Obj(id) => match &vm.heap[*id as usize].kind {
            Kind::Closure(_) | Kind::Native { .. } | Kind::Bound(_) => "a function",
            Kind::Namespace(_) => "a namespace reference",
            Kind::Promise(_) => "an un-awaited Promise",
            Kind::Generator(_) | Kind::AsyncGenerator(_) => "a generator",
            Kind::ArrayIter { .. }
            | Kind::MapIter { .. }
            | Kind::StrIter { .. }
            | Kind::ListIter { .. }
            | Kind::ExoticIter { .. }
            | Kind::IterHelper(_)
            | Kind::AsyncFromSync { .. } => "an iterator",
            _ => "an object",
        },
        _ => "a value",
    }
}

/// A function's own name, as it was made.
pub(crate) fn function_name(vm: &Vm, v: &Value) -> String {
    match v {
        Value::Obj(id) => match &vm.heap[*id as usize].kind {
            Kind::Native { name, .. } => vm.atoms.text(*name).to_owned(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// A program value copied out for a host function, as the reference's `toHost` copies it under the runtime's
/// translation. A function that came from a host result crosses back as the host function when the call takes
/// functions (`back`). Otherwise a function fails the call, is left out under `functions: drop` (`None`: an
/// object's key is skipped, an array's item is `null`, a Map's or Set's is undefined), or is a
/// [`HostValue::FunctionMarker`] under `functions: mark`. A promise fails the call, or
/// under `promises: await` is its value once fulfilled; one that hasn't fulfilled goes in `waiting`, for the call to
/// wait for.
fn to_host(
    vm: &mut Vm,
    v: &Value,
    depth: usize,
    cx: &mut ToHost,
) -> Result<Option<HostValue>, Value> {
    // Written without `?`, whose temporaries each take a slot of this frame in a debug build.
    let (id, copy) = match visit(vm, v, depth, cx) {
        Ok(Visit::Open(id, copy)) => (id, copy),
        Ok(Visit::Done(out)) => return Ok(out),
        Ok(Visit::Await(id, result)) => return awaited_to_host(vm, id, result, depth, cx),
        Err(e) => return Err(e),
    };
    cx.seen.push(id);
    match copy(vm, id, depth, cx) {
        Ok(out) => {
            cx.seen.pop();
            Ok(Some(out))
        }
        Err(e) => Err(e),
    }
}

// `to_host`'s parts, apart so that the frame each level of a value takes stays small (see `tests/value_depth.rs`).

/// How `to_host` copies an object it opens.
type Copy = fn(&mut Vm, Id, usize, &mut ToHost) -> Result<HostValue, Value>;

/// What `to_host` does with a value: its copy, or the object it opens and how it copies it, or a fulfilled promise
/// whose value it copies.
enum Visit {
    Done(Option<HostValue>),
    Open(Id, Copy),
    Await(Id, Value),
}

/// A labeled value copied out: its value's copy with its labels. Apart, so the frames of an unlabeled value's levels
/// stay as they were.
#[cfg(feature = "labels")]
#[cold]
#[inline(never)]
fn labeled_to_host(vm: &mut Vm, id: Id, depth: usize, cx: &mut ToHost) -> Result<Visit, Value> {
    let (inner, set) = vm.lbl(id);
    let labels = vm.labels_of(set);
    let parts = vm.host_parts(&Value::Lbl(id));
    to_host(vm, &inner, depth, cx)
        .map(|out| Visit::Done(out.map(|v| v.labeled(labels).with_parts(parts))))
}

// Apart in a debug build, to keep the frames of a deep value small; inlined in a release build.
#[cfg_attr(debug_assertions, inline(never))]
fn visit(vm: &mut Vm, v: &Value, depth: usize, cx: &mut ToHost) -> Result<Visit, Value> {
    if depth > cx.max {
        let max = cx.max;
        return Err(cannot_cross(
            vm,
            cx,
            format_args!("exceeds the maximum value depth of {max}."),
        ));
    }
    let id = match v {
        Value::Undef | Value::Uninit => return Ok(Visit::Done(Some(HostValue::Undefined))),
        Value::Null => return Ok(Visit::Done(Some(HostValue::Null))),
        Value::Bool(b) => return Ok(Visit::Done(Some(HostValue::Bool(*b)))),
        Value::Num(n) => return Ok(Visit::Done(Some(HostValue::Number(*n)))),
        Value::Str(s) => {
            let s = HostString::from_run_text(vm.text(*s));
            return Ok(Visit::Done(Some(HostValue::String(s))));
        }
        Value::Sym(_) => {
            return Err(cannot_cross(
                vm,
                cx,
                format_args!("contains a symbol, which cannot be passed to the host."),
            ));
        }
        Value::Big(_) => {
            return Err(cannot_cross(
                vm,
                cx,
                format_args!("contains a bigint, which cannot be passed to the host."),
            ));
        }
        Value::Token(payload) => return Ok(Visit::Done(Some(HostValue::Token(*payload)))),
        #[cfg(feature = "labels")]
        Value::Lbl(id) => return labeled_to_host(vm, *id, depth, cx),
        Value::Obj(id) => *id,
    };
    if let Some(back) = cx.back.as_deref_mut()
        && let Some(f) = hosted(vm, id)
    {
        *back = true;
        return Ok(Visit::Done(Some(HostValue::Function(f))));
    }
    if vm.host.translate.functions != TranslateFunctions::Error
        && vm.heap[id as usize].is_callable()
    {
        return Ok(Visit::Done(match vm.host.translate.functions {
            TranslateFunctions::Mark => Some(HostValue::FunctionMarker),
            // A namespace path has no text of its own, so `Source` leaves it out as `Drop` does.
            TranslateFunctions::Source if !vm.is_namespace(id) => {
                let text = crate::builtins::object::function_text(vm, id);
                Some(HostValue::String(HostString::from_run_text(&text)))
            }
            _ => None,
        }));
    }
    if cx.seen.contains(&id) {
        return Err(cannot_cross(
            vm,
            cx,
            format_args!("contains a circular value."),
        ));
    }
    if vm.host.translate.promises == TranslatePromises::Await
        && let Kind::Promise(p) = &vm.heap[id as usize].kind
    {
        let PromiseState::Fulfilled(result) = p.reactions else {
            cx.waiting.push(*v);
            return Ok(Visit::Done(Some(HostValue::Undefined)));
        };
        return Ok(Visit::Await(id, result.get()));
    }
    if vm.heap[id as usize].is_callable() || crate::cross::opaque(&vm.heap[id as usize].kind) {
        let what = describe(vm, v);
        return Err(cannot_cross(
            vm,
            cx,
            format_args!("contains {what}, which cannot be passed to the host."),
        ));
    }
    let copy: Copy = match &vm.heap[id as usize].kind {
        Kind::Array(_) => array_to_host,
        Kind::Map(_) | Kind::Set(_) => collection_to_host,
        Kind::Error(_) => error_to_host,
        Kind::Date(_)
        | Kind::RegExp(_)
        | Kind::Url(_)
        | Kind::SearchParams(_)
        | Kind::Headers(_)
        | Kind::Bytes(_) => leaf_to_host,
        _ => fields_to_host,
    };
    Ok(Visit::Open(id, copy))
}

/// Why a value can't cross to the host: `Argument 1 to f` and what follows.
#[cold]
#[inline(never)]
fn cannot_cross(vm: &mut Vm, cx: &ToHost, what: std::fmt::Arguments) -> Value {
    let msg = format!("{} {what}", cx.label());
    vm.type_error(&msg)
}

/// A promise's value under `promises: await`, or the promise for the call to wait for.
#[inline(never)]
fn awaited_to_host(
    vm: &mut Vm,
    id: Id,
    result: Value,
    depth: usize,
    cx: &mut ToHost,
) -> Result<Option<HostValue>, Value> {
    cx.seen.push(id);
    let out = to_host(vm, &result, depth + 1, cx)?;
    cx.seen.pop();
    Ok(out)
}

// Without `?`, whose temporaries each take a slot of a debug build's frame, at every level of a value.
#[allow(clippy::question_mark)]
fn array_to_host(vm: &mut Vm, id: Id, depth: usize, cx: &mut ToHost) -> Result<HostValue, Value> {
    if vm.heap[id as usize].flags & SPARSE != 0
        && let Err(e) = vm.densify(id)
    {
        return Err(e);
    }
    let items = match &vm.heap[id as usize].kind {
        Kind::Array(items) => items.clone(),
        _ => Vec::new(),
    };
    let mut out = Vec::with_capacity(items.len());
    for &item in &items {
        if item.is_uninit() {
            out.push(None);
            continue;
        }
        match to_host(vm, &item.get(), depth + 1, cx) {
            Ok(item) => out.push(Some(item.unwrap_or(HostValue::Null))),
            Err(e) => return Err(e),
        }
    }
    Ok(HostValue::Array(out))
}

fn fields_to_host(vm: &mut Vm, id: Id, depth: usize, cx: &mut ToHost) -> Result<HostValue, Value> {
    let mut out = Vec::new();
    for (k, val) in vm.own_entries(id) {
        let key = HostString::from_run_text(vm.atoms.text(k));
        if key == "__proto__" || vm.setter_only(id, k) {
            continue;
        }
        match to_host(vm, &val, depth + 1, cx) {
            Ok(Some(item)) => out.push((key, item)),
            Ok(None) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(HostValue::Object(out))
}

/// A Map or a Set: a child left out is undefined there.
#[inline(never)]
fn collection_to_host(
    vm: &mut Vm,
    id: Id,
    depth: usize,
    cx: &mut ToHost,
) -> Result<HostValue, Value> {
    let (is_map, entries): (bool, Vec<(Value, Value)>) = match &vm.heap[id as usize].kind {
        Kind::Map(m) => (true, m.iter().collect()),
        Kind::Set(s) => (false, s.iter().map(|k| (k, Value::Undef)).collect()),
        _ => (false, Vec::new()),
    };
    let mut kept =
        |vm: &mut Vm, item: &Value| to_host(vm, item, depth + 1, cx).map(Option::unwrap_or_default);
    Ok(if is_map {
        let mut out = Vec::with_capacity(entries.len());
        for (k, val) in &entries {
            let k = kept(vm, k)?;
            out.push((k, kept(vm, val)?));
        }
        HostValue::Map(out)
    } else {
        let mut out = Vec::with_capacity(entries.len());
        for (k, _) in &entries {
            out.push(kept(vm, k)?);
        }
        HostValue::Set(out)
    })
}

#[inline(never)]
fn error_to_host(vm: &mut Vm, id: Id, depth: usize, cx: &mut ToHost) -> Result<HostValue, Value> {
    let (name, message, _set) = crate::convert::error_parts_labeled(vm, id);
    let name = crate::cross::host_error_name(vm, id, name);
    let mut error = HostError::named(
        HostString::from_run_text(&name),
        HostString::from_run_text(&message),
    );
    let cause_key = vm.names.cause;
    // A field that cannot cross is left behind, so the error itself always arrives.
    let left_behind = |vm: &mut Vm, item: &Value, cx: &mut ToHost| {
        let at = cx.seen.len();
        match to_host(vm, item, depth + 1, cx) {
            Ok(item) => Ok(item),
            Err(e) if vm.fatal.is_some() => Err(e),
            Err(_) => {
                cx.seen.truncate(at);
                Ok(None)
            }
        }
    };
    if vm.has_own(id, cause_key) && !vm.setter_only(id, cause_key) {
        let cause = vm.get_obj(id, cause_key);
        if let Some(c) = left_behind(vm, &cause, cx)? {
            error.cause = Some(Box::new(c));
        }
    }
    for (k, val) in vm.own_entries(id) {
        let key = HostString::from_run_text(vm.atoms.text(k));
        if key.as_str().is_some_and(crate::cross::uncrossed)
            || k == cause_key
            || vm.setter_only(id, k)
        {
            continue;
        }
        if let Some(item) = left_behind(vm, &val, cx)? {
            error.fields.push((key, item));
        }
    }
    let error = HostValue::Error(Box::new(error));
    // Made of labeled values, it reaches the host labeled.
    #[cfg(feature = "labels")]
    if _set != 0 {
        let labels = vm.labels_of(_set);
        return Ok(error.labeled(labels));
    }
    Ok(error)
}

/// A value that holds no others it copies.
#[inline(never)]
fn leaf_to_host(vm: &mut Vm, id: Id, _: usize, _: &mut ToHost) -> Result<HostValue, Value> {
    Ok(match &vm.heap[id as usize].kind {
        Kind::Date(t) => HostValue::Date(*t),
        Kind::RegExp(r) => HostValue::RegExp {
            source: HostString::from_run_text(r.source()),
            flags: r.flags().to_owned(),
        },
        Kind::Url(_) => HostValue::Url(crate::builtins::web::url_href(vm, id)),
        Kind::SearchParams(p) => HostValue::SearchParams(p.list.clone()),
        Kind::Headers(h) => HostValue::Headers(crate::builtins::web::header_entries(&h.list)),
        Kind::Bytes(b) if b.elem != crate::builtins::bytes::Elem::U8 => {
            let b = **b;
            HostValue::TypedArray(crate::TypedArray {
                kind: b.elem,
                buf: lend_handle(vm, b.store),
                start: b.start,
                len: b.len,
            })
        }
        Kind::Bytes(b) => {
            let data = b.to_vec(vm);
            if b.buffer {
                HostValue::Buffer(data)
            } else {
                HostValue::Bytes(data)
            }
        }
        _ => HostValue::Undefined,
    })
}

/// A host value copied in, from where it is (`place`).
fn from_host(
    vm: &mut Vm,
    v: &HostValue,
    label: &str,
    place: &Place,
    depth: usize,
) -> Result<Value, Value> {
    if depth > vm.value_depth() {
        return Err(cannot_hold(vm, label, "exceeds the maximum value depth of"));
    }
    // Apart, so that the frame each level of a value takes stays small (see `tests/value_depth.rs`).
    match v {
        HostValue::Array(items) => array_from_host(vm, items, label, place, depth),
        HostValue::Object(fields) => object_from_host(vm, fields, label, place, depth),
        HostValue::Map(_) | HostValue::Set(_) => collection_from_host(vm, v, label, place, depth),
        HostValue::Error(e) | HostValue::Located(e) => error_from_host(vm, e, label, depth),
        #[cfg(feature = "labels")]
        HostValue::Labeled(l) => labeled_from_host(vm, l.value(), l.labels(), label, place, depth),
        _ => leaf_from_host(vm, v, label, place, depth),
    }
}

/// A labeled host value: the value, labeled in the run. A run with labels off refuses it, so a host can't lose labels
/// it means the program to keep.
#[cfg(feature = "labels")]
#[cold]
#[inline(never)]
fn labeled_from_host(
    vm: &mut Vm,
    inner: &HostValue,
    labels: &crate::Labels,
    label: &str,
    place: &Place,
    depth: usize,
) -> Result<Value, Value> {
    if vm.labels_on() {
        let v = from_host(vm, inner, label, place, depth)?;
        let set = vm.intern_labels(labels);
        return Ok(vm.relabel(v, set));
    }
    let msg = format!(
        "{label} produced a labeled value, which a runtime without labels (Runtime::labels) cannot hold."
    );
    Err(vm.type_error(&msg))
}

/// `label exceeds the maximum value depth of N.`
#[cold]
#[inline(never)]
fn cannot_hold(vm: &mut Vm, label: &str, what: &str) -> Value {
    let msg = format!("{label} {what} {}.", vm.value_depth());
    vm.type_error(&msg)
}

// Without `?`, whose temporaries each take a slot of a debug build's frame, at every level of a value.
#[allow(clippy::question_mark)]
fn array_from_host(
    vm: &mut Vm,
    items: &[Option<HostValue>],
    label: &str,
    place: &Place,
    depth: usize,
) -> Result<Value, Value> {
    let max = vm.gc.max_array_len as usize;
    if items.len() > max {
        let msg = format!(
            "{label} produced an array of {} items; at most {max} can cross.",
            items.len()
        );
        return Err(vm.range_error(&msg));
    }
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let Some(item) = item else {
            out.push(Value::Uninit);
            continue;
        };
        match from_host(
            vm,
            item,
            &format!("{label}[{i}]"),
            &place.child(None),
            depth + 1,
        ) {
            Ok(v) => out.push(v),
            Err(e) => return Err(e),
        }
    }
    Ok(vm.new_array(out))
}

// Without `?`, whose temporaries each take a slot of a debug build's frame, at every level of a value.
#[allow(clippy::question_mark)]
fn object_from_host(
    vm: &mut Vm,
    fields: &[(HostString, HostValue)],
    label: &str,
    place: &Place,
    depth: usize,
) -> Result<Value, Value> {
    let id = vm.new_object();
    for (k, item) in fields {
        let path = format!("{label}.{}", k.to_string_lossy());
        match from_host(vm, item, &path, &place.child(Some(k)), depth + 1) {
            Ok(val) => {
                let key = vm.atoms.intern(&k.to_run_text());
                vm.define(id, key, val);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(Value::Obj(id))
}

#[inline(never)]
fn collection_from_host(
    vm: &mut Vm,
    v: &HostValue,
    label: &str,
    place: &Place,
    depth: usize,
) -> Result<Value, Value> {
    Ok(match v {
        HostValue::Map(entries) => {
            let proto = vm.realm.map_proto;
            let id = vm.alloc(Obj::new(Some(proto), Kind::Map(Box::default())));
            for (k, item) in entries {
                let k = from_host(vm, k, label, &place.child(None), depth + 1)?;
                let item = from_host(vm, item, label, &place.child(None), depth + 1)?;
                let mk = vm.map_key(&k);
                let entry_key = vm.map_entry_key(mk, k);
                if let Kind::Map(m) = &mut vm.heap[id as usize].kind {
                    m.set(mk, entry_key, item);
                }
            }
            Value::Obj(id)
        }
        HostValue::Set(items) => {
            let proto = vm.realm.set_proto;
            let id = vm.alloc(Obj::new(Some(proto), Kind::Set(Box::default())));
            for item in items {
                let k = from_host(vm, item, label, &place.child(None), depth + 1)?;
                let mk = vm.map_key(&k);
                let entry_key = vm.map_entry_key(mk, k);
                if let Kind::Set(s) = &mut vm.heap[id as usize].kind {
                    s.add(mk, entry_key);
                }
            }
            Value::Obj(id)
        }
        _ => Value::Undef,
    })
}

#[inline(never)]
/// The prototype of the standard error class `name`, or `Error`'s.
fn error_proto(vm: &mut Vm, name: &str) -> Id {
    match name {
        "TypeError" => vm.realm.type_error_proto,
        "RangeError" => vm.realm.range_error_proto,
        "SyntaxError" => vm.realm.syntax_error_proto,
        "ReferenceError" => vm.realm.reference_error_proto,
        "AggregateError" => vm.realm.aggregate_error_proto,
        name @ ("URIError" | "EvalError") => {
            crate::builtins::ensure_global(vm, name);
            let g = vm.atoms.intern(name);
            match vm.global_map.get(&g).copied() {
                Some(Value::Obj(c)) => {
                    let key = vm.names.prototype;
                    vm.get_obj(c, key).as_obj().unwrap_or(vm.realm.error_proto)
                }
                _ => vm.realm.error_proto,
            }
        }
        _ => vm.realm.error_proto,
    }
}

fn error_from_host(vm: &mut Vm, e: &HostError, label: &str, depth: usize) -> Result<Value, Value> {
    vm.host.partial = true;
    let next = |key: &str| format!("{label}.{key}");
    let proto = error_proto(vm, e.name.as_str().unwrap_or_default());
    let err = vm.make_error(proto, &e.message.to_run_text());
    if let Value::Obj(id) = err {
        if let Some(cause) = &e.cause
            && let Ok(c) = from_host(vm, cause, &next("cause"), &Place::default(), depth + 1)
        {
            let key = vm.names.cause;
            vm.define_hidden(id, key, c);
        }
        error_fields(vm, id, e, label, depth);
    }
    Ok(err)
}

/// Gives the error `id` the host error's own data, as fields.
fn error_fields(vm: &mut Vm, id: crate::value::Id, e: &HostError, label: &str, depth: usize) {
    let next = |key: &str| format!("{label}.{key}");
    for (k, item) in &e.fields {
        if matches!(
            k.as_str(),
            Some("stack" | "message" | "constructor" | "toString" | "__proto__")
        ) {
            continue;
        }
        if matches!(
            item,
            HostValue::Function(_) | HostValue::Durable(_) | HostValue::Namespace(_)
        ) {
            continue;
        }
        let shown = k.to_string_lossy();
        if let Ok(val) = from_host(vm, item, &next(&shown), &Place::default(), depth + 1) {
            let key = vm.atoms.intern(&k.to_run_text());
            vm.define(id, key, val);
        }
    }
}

// Apart in a debug build, to keep the frames of a deep value small; inlined in a release build.
#[cfg_attr(debug_assertions, inline(never))]
fn leaf_from_host(
    vm: &mut Vm,
    v: &HostValue,
    label: &str,
    place: &Place,
    depth: usize,
) -> Result<Value, Value> {
    Ok(match v {
        HostValue::Undefined | HostValue::Interrupt => Value::Undef,
        HostValue::Null => Value::Null,
        HostValue::Bool(b) => Value::Bool(*b),
        HostValue::Number(n) => Value::Num(*n),
        HostValue::Token(payload) => Value::Token(*payload & crate::value::TOKEN_MASK),
        HostValue::String(s) => vm.string_val(s.to_run_text()),
        HostValue::Function(f) => {
            // A global host function with `snapshot` hooks saves what it returns; a function inside such a value
            // saves with the same hooks.
            let owner = match (&place.global, &f.snapshot) {
                (Some(_), Some(_)) => Some(label.to_owned()),
                _ => place.within.clone(),
            };
            let made = wrap(vm, Callee::Fn(f.clone()), label, place, owner);
            own_properties(vm, made, &f.properties, label, place, depth)?
        }
        HostValue::Durable(f) => {
            let made = wrap(vm, Callee::Durable(f.clone()), label, place, None);
            own_properties(vm, made, &f.properties, label, place, depth)?
        }
        HostValue::FunctionMarker => {
            let msg = format!("{label} produced a function marker, which the program cannot hold.");
            return Err(vm.type_error(&msg));
        }
        HostValue::Namespace(ns) => match &place.global {
            Some(global) => {
                let name = vm.atoms.intern(label);
                vm.host
                    .host_namespaces
                    .insert(name, (ns.clone(), global.clone()));
                vm.ns_ref(NsPath {
                    parent: NsPath::ROOT,
                    name,
                })
            }
            None => {
                let msg = format!("{label} produced a namespace, which the program cannot hold.");
                return Err(vm.type_error(&msg));
            }
        },
        HostValue::Failure(f) => failure_value(
            vm,
            DiagnosticKind::named(&f.kind),
            f.message.clone(),
            f.suggestions.clone(),
        ),
        HostValue::Date(t) => {
            crate::builtins::date::new_date(vm, crate::builtins::date::time_clip(*t))
        }
        HostValue::RegExp { source, flags } => {
            crate::builtins::regexp::new_regexp(vm, &source.to_run_text(), flags)?
        }
        HostValue::Url(href) => match url::Url::parse(href) {
            Ok(u) => crate::builtins::web::new_url(vm, u),
            Err(_) => {
                let msg = format!("{label} produced an invalid URL '{href}'.");
                return Err(vm.type_error(&msg));
            }
        },
        HostValue::SearchParams(list) => crate::builtins::web::new_params(vm, list.clone()),
        HostValue::Headers(list) => {
            // As `new Headers(...)` leaves them: lowercase names and values without surrounding HTTP whitespace.
            let list = list
                .iter()
                .map(|(k, v)| {
                    let v = v.trim_matches(|c| matches!(c, '\t' | '\n' | '\r' | ' '));
                    (k.to_ascii_lowercase(), v.to_owned())
                })
                .collect();
            crate::builtins::web::new_headers(vm, list)
        }
        HostValue::Bytes(data) => crate::builtins::bytes::new_bytes(vm, data.clone(), false),
        HostValue::Buffer(data) => crate::builtins::bytes::new_bytes(vm, data.clone(), true),
        HostValue::TypedArray(t) => crate::builtins::typed::from_host(vm, t, label)?,
        HostValue::Response(response) => response_from_host(vm, response, label, place, depth)?,
        HostValue::Array(_)
        | HostValue::Object(_)
        | HostValue::Map(_)
        | HostValue::Set(_)
        | HostValue::Error(_)
        | HostValue::Located(_) => Value::Undef,
        #[cfg(feature = "labels")]
        HostValue::Labeled(_) => Value::Undef,
    })
}

/// A streaming response as the reference hands it over: its fields, a live `bodyUsed`, the reading methods, and a
/// `body` with a live `locked`, `cancel`, `getReader` and async iteration.
fn response_from_host(
    vm: &mut Vm,
    response: &crate::streaming::StreamingResponse,
    label: &str,
    place: &Place,
    depth: usize,
) -> Result<Value, Value> {
    let surface = crate::streaming::surface(response, &vm.host.epoch, label);
    let held = surface.held.clone();
    let proto = vm.realm.object_proto;
    let result = vm.alloc(Obj::new(Some(proto), Kind::Ordinary));
    let body = match surface.body {
        Some(b) => {
            let body = vm.alloc(Obj::new(Some(proto), Kind::Ordinary));
            live_accessor(
                vm,
                body,
                "locked",
                b.locked,
                &format!("{label}.body.locked"),
                place,
                &held,
            );
            let [tee, pipe_through, pipe_to] = b.unsupported;
            let methods = [
                (vm.atoms.intern_static("cancel"), b.cancel, "cancel"),
                (
                    vm.atoms.intern_static("getReader"),
                    get_reader(b.attach, label, place).holding(&held),
                    "getReader",
                ),
                (vm.atoms.intern_static(tee.0), tee.1, tee.0),
                (
                    vm.atoms.intern_static(pipe_through.0),
                    pipe_through.1,
                    pipe_through.0,
                ),
                (vm.atoms.intern_static(pipe_to.0), pipe_to.1, pipe_to.0),
                (
                    crate::object::SYM_ASYNC_ITERATOR,
                    b.iterate,
                    "[Symbol.asyncIterator]",
                ),
            ];
            for (key, f, name) in methods {
                let path = if name.starts_with('[') {
                    format!("{label}.body{name}")
                } else {
                    format!("{label}.body.{name}")
                };
                let f = response_fn(vm, f, &path, place);
                vm.define(body, key, f);
            }
            Value::Obj(body)
        }
        None => Value::Null,
    };
    let fields = [
        ("type", HostValue::from(response.response_type.as_str())),
        ("url", HostValue::from(response.url.as_str())),
        ("status", HostValue::Number(response.status as f64)),
        ("statusText", HostValue::from(response.status_text.as_str())),
        ("ok", HostValue::Bool(response.ok())),
        ("headers", HostValue::Headers(response.headers.clone())),
    ];
    for (key, v) in fields {
        let v = from_host(
            vm,
            &v,
            &format!("{label}.{key}"),
            &place.child(None),
            depth + 1,
        )?;
        let key = vm.atoms.intern(key);
        vm.define(result, key, v);
    }
    let key = vm.atoms.intern_static("redirected");
    vm.define(result, key, Value::Bool(response.redirected));
    let key = vm.atoms.intern_static("body");
    vm.define(result, key, body);
    live_accessor(
        vm,
        result,
        "bodyUsed",
        surface.body_used,
        &format!("{label}.bodyUsed"),
        place,
        &held,
    );
    for (key, f) in surface.methods {
        let f = response_fn(vm, f, &format!("{label}.{key}"), place);
        let key = vm.atoms.intern(key);
        vm.define(result, key, f);
    }
    Ok(Value::Obj(result))
}

/// A body's `getReader`, which the reference makes in the program rather than as a host function, so its reader can
/// hold `closed`, one promise for every read of it.
fn get_reader(
    attach: Arc<dyn Fn() -> Option<crate::streaming::Attached> + Send + Sync>,
    label: &str,
    place: &Place,
) -> HostFunction {
    let (label, place) = (format!("{label}.body.getReader()"), place.child(None));
    HostFunction::native_body("getReader", 0, move |vm, args| {
        if let Some(Value::Obj(o)) = args.first()
            && !vm.is_namespace(*o)
        {
            let mk = vm.atoms.intern_static("mode");
            if !matches!(vm.get(&Value::Obj(*o), mk)?, Value::Undef) {
                return Err(vm.type_error("Only the default stream reader is supported."));
            }
        }
        let attach = attach.clone();
        let attached = match crate::offload::home(&vm.host.offload) {
            Some(home) => home.run(move || attach()).flatten(),
            None => attach(),
        };
        let Some((reader, closed)) = attached else {
            return Err(vm.type_error("ReadableStream is locked."));
        };
        let made = from_host(vm, &reader, &label, &place, 0)?;
        if let Value::Obj(id) = made {
            let watch = wrap(
                vm,
                Callee::Fn(closed),
                &format!("{label}.closed"),
                &place,
                None,
            );
            let data = vm.new_array(vec![watch, Value::Undef]);
            let getter = native(vm, "get closed", 0, reader_closed, data);
            let k = vm.atoms.intern_static("closed");
            vm.define_accessor_half(id, k, false, getter, false);
        }
        Ok(made)
    })
}

/// `closed` of a host response's reader: the host's promise, asked for at the first read and the same from then on.
fn reader_closed(vm: &mut Vm, _this: Value, _args: &[Value], callee: Id) -> Res {
    let Value::Obj(data) = vm.native_data(callee) else {
        return Ok(Value::Undef);
    };
    let (watch, cached) = match &vm.heap[data as usize].kind {
        Kind::Array(items) if items.len() == 2 => (items[0].get(), items[1].get()),
        _ => return Ok(Value::Undef),
    };
    if let Value::Obj(_) = cached {
        return Ok(cached);
    }
    let Value::Obj(w) = watch else {
        return Ok(Value::Undef);
    };
    let got = host_native(vm, Value::Undef, &[], w)?;
    if let Value::Obj(p) = got
        && vm.is_promise(p)
        && let Kind::Array(items) = &mut vm.heap[data as usize].kind
    {
        items[1] = Slot::pack(got);
    }
    Ok(got)
}

/// A live response's state as a hidden accessor whose getter is a host function, the one kind of accessor made after
/// the built-ins: a run that suspends loses it, as every host function it holds.
fn live_accessor(
    vm: &mut Vm,
    id: Id,
    key: &'static str,
    g: crate::streaming::Getter,
    label: &str,
    place: &Place,
    held: &Option<crate::SuspendGuard>,
) {
    let name = format!("get {key}");
    let f = HostFunction::live_getter(&name, g).holding(held);
    let f = wrap(vm, Callee::Fn(f), label, &place.child(None), None);
    let k = vm.atoms.intern_static(key);
    vm.define_accessor_half(id, k, false, f, false);
}

/// A streaming response's method, which never saves with snapshot hooks: a live response can't be kept.
fn response_fn(vm: &mut Vm, f: HostFunction, label: &str, place: &Place) -> Value {
    wrap(vm, Callee::Fn(f), label, &place.child(None), None)
}

/// What the derivation hook gives in place of an operation's result (`Derived::Give`), copied in as a host call's
/// result is.
#[cfg(feature = "labels")]
pub(crate) fn given_from_host(vm: &mut Vm, mut v: HostValue) -> Result<Value, Value> {
    let out = result_from_host(vm, &mut v, "The derivation hook's value", None);
    v.discard();
    out
}

/// A host call's result copied in. When it is saved by an owner's `snapshot` hooks and holds functions, the value is
/// kept so a suspend can save them. What is left of a value it refuses may nest at any depth: the caller discards it.
fn result_from_host(
    vm: &mut Vm,
    v: &mut HostValue,
    label: &str,
    owner: Option<&str>,
) -> Result<Value, Value> {
    let start = vm.host.functions.len();
    let place = Place {
        global: None,
        installed: false,
        within: owner.map(str::to_owned),
    };
    let out = from_host(vm, v, label, &place, 0);
    // The buffers its typed arrays matched are done with.
    vm.lends.clear();
    let end = vm.host.functions.len();
    if let Some(owner) = owner
        && end > start
        && out.is_ok()
    {
        vm.host.results.push(ResultRoot {
            owner: owner.to_owned(),
            value: std::mem::take(v),
            functions: start..end,
        });
        vm.host.partial = false;
    } else if vm.host.partial {
        // An error copied without parts it couldn't take: it may nest at any depth. Copied in whole, it is no deeper
        // than `max_value_depth`, and drops as Rust drops it.
        vm.host.partial = false;
        std::mem::take(v).discard();
    }
    out
}

/// Natives the host makes, which a snapshot names like the built-ins'.
pub fn snapshot_natives() -> [(&'static str, NativeFn); 6] {
    [
        ("require_native", require_native),
        ("import_native", import_native),
        ("host_native", host_native),
        ("promise_like_method", promise_like_method),
        ("park", crate::cross::park),
        ("reader_closed", reader_closed),
    ]
}

/// A function the run lost on resume: calling it throws.
pub fn lost_function(name: &str) -> HostFunction {
    let shown = if name.is_empty() { "(anonymous)" } else { name };
    let message = format!(
        "The function {shown} came from the host and was lost when the run was suspended; get it again after resuming."
    );
    HostFunction::lost(name, message)
}

/// Gives the program function `made` a host function's own properties, crossed as a result's values are.
fn own_properties(
    vm: &mut Vm,
    made: Value,
    properties: &[(HostString, HostValue)],
    label: &str,
    place: &Place,
    depth: usize,
) -> Result<Value, Value> {
    let Value::Obj(id) = made else {
        return Ok(made);
    };
    for (k, item) in properties {
        let path = format!("{label}.{}", k.to_string_lossy());
        let val = from_host(vm, item, &path, &place.child(Some(k)), depth + 1)
            .inspect_err(|_| shed_properties(vm, id))?;
        let key = vm.atoms.intern(&k.to_run_text());
        vm.define(id, key, val);
    }
    Ok(made)
}

/// A function whose own properties the program refused keeps none: they may nest at any depth, and the value they came
/// in, which the caller discards, is left their only holder.
#[cold]
fn shed_properties(vm: &mut Vm, id: Id) {
    if let Value::Num(index) = vm.native_data(id) {
        match &mut vm.host.functions[index as usize].f {
            Callee::Fn(f) => f.properties = Arc::new([]),
            Callee::Durable(f) => f.properties = Arc::new([]),
            Callee::Local { .. } | Callee::Reclaimed => {}
        }
    }
}

/// A host function as a program function, at `label`. A host function made with no name is named by where it is.
/// A constructible one is called the same way by `new`.
fn wrap(vm: &mut Vm, f: Callee, label: &str, place: &Place, owner: Option<String>) -> Value {
    let constructible = matches!(&f, Callee::Fn(f) if f.constructible);
    let name = match f.name() {
        Some(name) => name.to_owned(),
        None => label[label.rfind('.').map_or(0, |i| i + 1)..].to_owned(),
    };
    let length = f.length();
    let index = vm.host.functions.len();
    vm.host.functions.push(FnEntry {
        f,
        label: label.to_owned(),
        path: place.global.clone(),
        owner,
        installed: place.installed,
        reclaimable: false,
    });
    let made = native(vm, &name, length, host_native, Value::Num(index as f64));
    if constructible
        && let Value::Obj(id) = made
        && let Kind::Native { ctor, .. } = &mut vm.heap[id as usize].kind
    {
        *ctor = true;
    }
    made
}

pub(crate) fn host_native(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let Value::Num(index) = vm.native_data(callee) else {
        return Ok(Value::Undef);
    };
    let Some(entry) = (index >= 0.0)
        .then(|| vm.host.functions.get(index as usize))
        .flatten()
    else {
        return Err(vm.type_error("Local host function has been reclaimed."));
    };
    match &entry.f {
        Callee::Local {
            live_id,
            slot,
            generation,
        } => {
            let (live_id, slot, generation) = (*live_id, *slot, *generation);
            let label = vm.host.shared.watched().then(|| entry.label.clone());
            return crate::live_session::call_local(
                vm, live_id, slot, generation, this, args, label,
            );
        }
        Callee::Reclaimed => {
            return Err(vm.type_error("Local host function has been reclaimed."));
        }
        Callee::Fn(f) => match &f.body {
            // A direct function is called in place: nothing about its call is recorded unless someone watches the run.
            Body::Direct(body) => {
                let body = body.clone();
                let label = vm.host.shared.watched().then(|| entry.label.clone());
                return crate::session::call_direct(vm, body, this, args, label);
            }
            Body::Lost(message) => {
                let message = message.clone();
                return Err(vm.type_error(&message));
            }
            Body::Native(n) => {
                let n = n.clone();
                return n(vm, args);
            }
            // A live response's state is read where the run is driven, with no host call.
            Body::Getter(g) => {
                let g = g.clone();
                return Ok(match crate::offload::home(&vm.host.offload) {
                    Some(home) => home.run(move || g()).unwrap_or(Value::Undef),
                    None => g(),
                });
            }
            Body::Sync(_) | Body::Async(_) => {}
        },
        Callee::Durable(_) => {}
    }
    let f = entry.f.clone();
    let target = Target {
        label: entry.label.clone(),
        path: entry.path.clone(),
        owner: entry.owner.clone(),
    };
    call_host(vm, &f, this, args, target, Value::Obj(callee))
}

// ---------- modules ----------

fn module_name(specifier: &str) -> &str {
    specifier.strip_prefix("node:").unwrap_or(specifier)
}

fn global_value(vm: &mut Vm, name: &str) -> Option<Value> {
    let a = vm.atoms.intern(name);
    if !vm.global_map.contains_key(&a)
        && (has_host_global(vm, name) || !crate::builtins::ensure_global(vm, name))
    {
        define_host_global(vm, name);
    }
    match vm.global_map.get(&a) {
        Some(Value::Undef) | None => None,
        Some(v) => Some(*v),
    }
}

/// A module, as `require` returns it and a default import binds it: a global, by its Node module name.
fn module(vm: &mut Vm, specifier: &str) -> Res {
    let name = module_name(specifier).to_owned();
    if let Some(v) = vm.host.modules_loaded.get(&name) {
        return Ok(*v);
    }
    // A module name the runtime maps to a global.
    let modules = vm.host.modules.clone();
    let named = modules
        .iter()
        .find(|(m, _)| *m == name)
        .map(|(_, global)| global.as_str());
    let found = match global_value(vm, &name) {
        Some(v) => Some(v),
        None => match named.and_then(|global| global_value(vm, global)) {
            Some(v) => Some(v),
            None => alias(vm, &name)?,
        },
    };
    let Some(found) = found else {
        let message = cannot_import(specifier);
        let proto = vm.realm.error_proto;
        // A failure, as the reference throws it at the import: the diagnostic says where.
        return Err(vm.failure(proto, &message, DiagnosticKind::ExecutionFailure));
    };
    vm.host.modules_loaded.insert(name, found);
    Ok(found)
}

/// The globals that provide Node's other names for them.
fn alias(vm: &mut Vm, name: &str) -> Result<Option<Value>, Value> {
    Ok(match name {
        "fs/promises" => match global_value(vm, "fs") {
            Some(fs @ Value::Obj(_)) => {
                let key = vm.atoms.intern("promises");
                match vm.get(&fs, key)? {
                    Value::Undef => None,
                    v => Some(v),
                }
            }
            _ => None,
        },
        "url" => pick(vm, &["URL", "URLSearchParams"]),
        "util" => pick(vm, &["TextEncoder", "TextDecoder"]),
        "buffer" => pick(vm, &["Buffer", "atob", "btoa"]),
        _ => None,
    })
}

/// Why `specifier` can't be loaded, split so the error names the kind of import that failed.
fn cannot_import(specifier: &str) -> String {
    if specifier.starts_with('.') || specifier.starts_with('/') || specifier.starts_with("file:") {
        return format!("Cannot import \"{specifier}\": local files can't be imported.");
    }
    if is_runtime_module(specifier) {
        return format!("Cannot import \"{specifier}\": this runtime doesn't provide it.");
    }
    format!("Cannot import \"{specifier}\": packages can't be installed here.")
}

/// Node's core modules, fixed so every host gives the same answer, as the reference fixes them.
const CORE_MODULES: &[&str] = &[
    "assert",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "domain",
    "events",
    "fs",
    "http",
    "http2",
    "https",
    "inspector",
    "module",
    "net",
    "os",
    "path",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "repl",
    "stream",
    "string_decoder",
    "sys",
    "timers",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
];

/// Whether a specifier names a module a runtime provides, as Node's and Bun's own modules are, rather than a package.
fn is_runtime_module(specifier: &str) -> bool {
    specifier.starts_with("node:")
        || specifier == "bun"
        || specifier.starts_with("bun:")
        || specifier
            .strip_prefix("std:")
            .is_some_and(|rest| !rest.is_empty())
        || CORE_MODULES.contains(&specifier.split('/').next().unwrap_or_default())
}

fn pick(vm: &mut Vm, names: &[&str]) -> Option<Value> {
    let found: Vec<(&str, Value)> = names
        .iter()
        .filter_map(|n| global_value(vm, n).map(|v| (*n, v)))
        .collect();
    if found.is_empty() {
        return None;
    }
    let id = vm.alloc(Obj::new(None, Kind::Ordinary));
    for (name, v) in found {
        let key = vm.atoms.intern(name);
        vm.define(id, key, v);
    }
    Some(Value::Obj(id))
}

/// What `import * as` and `import()` see: the module's own properties, and the module itself as `default`.
fn namespace(vm: &mut Vm, specifier: &str) -> Res {
    let module = module(vm, specifier)?;
    let name = module_name(specifier).to_owned();
    if let Some(v) = vm.host.namespaces.get(&name) {
        return Ok(*v);
    }
    let id = vm.alloc(Obj::new(None, Kind::Ordinary));
    if let Value::Obj(m) = module {
        for (k, v) in vm.own_entries(m) {
            vm.define(id, k, v);
        }
    }
    let key = vm.atoms.intern("default");
    vm.define(id, key, module);
    vm.host.namespaces.insert(name, Value::Obj(id));
    Ok(Value::Obj(id))
}

fn require_native(vm: &mut Vm, _this: Value, args: &[Value], _callee: Id) -> Res {
    let Some(Value::Str(s)) = args.first() else {
        return Err(vm.type_error("require expects a module name string."));
    };
    let specifier = crate::strings::host_text(vm.text(*s)).into_owned();
    module(vm, &specifier)
}

/// The compiler's import hook: `%import(specifier, kind, name)`. Kinds: 0 a default import, 1 a namespace, 2 a
/// named export, 3 a side-effect import, 4 `import()`.
fn import_native(vm: &mut Vm, _this: Value, args: &[Value], _callee: Id) -> Res {
    let specifier = match args.first() {
        Some(Value::Str(s)) => crate::strings::host_text(vm.text(*s)).into_owned(),
        Some(other) => {
            let other = *other;
            let s = vm.string_of(&other)?;
            crate::strings::host_text(vm.text(s)).into_owned()
        }
        None => String::new(),
    };
    let kind = match args.get(1) {
        Some(Value::Num(n)) => *n as u8,
        _ => 0,
    };
    match kind {
        0 => module(vm, &specifier),
        1 => namespace(vm, &specifier),
        2 => {
            let ns = namespace(vm, &specifier)?;
            let Some(Value::Str(name)) = args.get(2) else {
                return Ok(Value::Undef);
            };
            let name = vm.text(*name).to_owned();
            let key: Atom = vm.atoms.intern(&name);
            let ns_id = ns.as_obj().unwrap_or(0);
            if !vm.has_own(ns_id, key) {
                let msg = format!("\"{specifier}\" has no export named \"{name}\".");
                return Err(vm.syntax_error(&msg));
            }
            Ok(vm.get_obj(ns_id, key))
        }
        3 => module(vm, &specifier).map(|_| Value::Undef),
        _ => {
            let p = vm.new_promise();
            match namespace(vm, &specifier) {
                Ok(ns) => vm.fulfill(p, ns),
                // The rejection reports the `import()`, as the reference locates it.
                Err(e) => {
                    let site = vm.call_location();
                    locate_at(vm, &e, site);
                    vm.reject(p, e)
                }
            }
            Ok(Value::Obj(p))
        }
    }
}

/// The names directly under a namespace path, as the reference's `namespaceKeys` lists them, or what listing them
/// threw.
pub(crate) fn namespace_keys(vm: &mut Vm, id: Id) -> Result<Vec<HostString>, Value> {
    let ns = vm.ns_path(id);
    let Some((namespace, _)) = vm.host.host_namespaces.get(&ns.root).cloned() else {
        let message = format!("The namespace {} is not available.", vm.atoms.text(ns.root));
        return Err(vm.type_error(&message));
    };
    let listed = match home_of(vm) {
        None => (namespace.keys)(&ns.keys),
        Some(home) => {
            let keys = ns.keys.clone();
            let Some(listed) = home.run(move || (namespace.keys)(&keys)) else {
                interrupt(vm);
                return Err(Value::Undef);
            };
            listed
        }
    };
    listed.map_err(|thrown| {
        let label = vm.ns_label(&ns);
        let site = vm.call_location();
        let e = thrown_value(vm, &thrown, &label, site, None);
        thrown.discard();
        e
    })
}
