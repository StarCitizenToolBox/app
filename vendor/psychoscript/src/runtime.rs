//! The runtime a host makes, the counterpart of the reference's `Runtime.make`: the host globals every run gets, its
//! modules, limits and translation, and the outcome of a run.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::data::Kept;
use crate::host::RunId;
use crate::{
    Code, Compiled, CompiledModule, Data, Diagnostic, HostString, HostValue, Interrupted, Json,
    Limits, Program, Snapshot, SnapshotError, from_bytes,
};

/// How a run ended: its value or failure, with what it logged and its metadata.
#[derive(Debug)]
pub struct Outcome {
    /// `Ok(value)`: the program's value as JSON data, `undefined` as `null`. Its strings keep unpaired surrogates;
    /// [`Outcome::json`] gives it as a `serde_json::Value`.
    pub result: Result<Data, Diagnostic>,
    /// Non-fatal diagnostics.
    pub warnings: Vec<Diagnostic>,
    /// What the program logged, a line each, with unpaired surrogates kept; [`Outcome::log_lines`] gives `String`s.
    pub logs: Vec<HostString>,
    /// Whether `max_output_bytes` cut the retained result or logs.
    pub truncated: bool,
    /// The run's metadata as its host functions left it (see [`Run::set_metadata`]); `null` when none was set.
    pub metadata: Data,
}

// The metadata is the host's, and may nest at any depth: copied without recursing.
impl Clone for Outcome {
    fn clone(&self) -> Self {
        Outcome {
            result: self.result.clone(),
            warnings: self.warnings.clone(),
            logs: self.logs.clone(),
            truncated: self.truncated,
            metadata: self.metadata.copy(),
        }
    }
}

impl Outcome {
    /// The result with its value as a `serde_json::Value`, U+FFFD for each unpaired surrogate.
    pub fn json(&self) -> Result<Json, Diagnostic> {
        self.result
            .as_ref()
            .map(Data::to_json)
            .map_err(Clone::clone)
    }

    /// The logs as `String`s, U+FFFD for each unpaired surrogate.
    pub fn log_lines(&self) -> Vec<String> {
        self.logs
            .iter()
            .map(|l| l.to_string_lossy().into_owned())
            .collect()
    }
}

const UNMEASURED: u64 = u64::MAX;

/// The run a runtime's globals are made for, the reference's `Run`: its id, and metadata its host functions may keep
/// across a suspend. A clone is the same run.
#[derive(Clone)]
pub struct Run {
    pub(crate) id: RunId,
    metadata: Arc<Mutex<Kept>>,
    heap_bytes: Arc<AtomicU64>,
    #[cfg(feature = "gc-stats")]
    stats: Arc<Mutex<crate::HeapStats>>,
}

impl Run {
    pub(crate) fn new(id: Option<String>, metadata: Data) -> Self {
        Self {
            id: Arc::new(id.map(std::sync::OnceLock::from).unwrap_or_default()),
            metadata: Arc::new(Mutex::new(Kept(metadata))),
            heap_bytes: Arc::new(AtomicU64::new(UNMEASURED)),
            #[cfg(feature = "gc-stats")]
            stats: Arc::default(),
        }
    }

    /// The last measured reachable bytes of the run's heap, in the size model of
    /// [`Limits::max_heap_bytes`](crate::Limits::max_heap_bytes): updated whenever the heap meter measures (under the
    /// limit at allocation milestones, as the body returns, and when the run ends; with
    /// [`Runtime::measure_heap`](crate::Runtime::measure_heap) at waits for the host). `None` before the first
    /// measurement, or when the run has neither.
    pub fn heap_bytes(&self) -> Option<u64> {
        match self.heap_bytes.load(Ordering::Relaxed) {
            UNMEASURED => None,
            bytes => Some(bytes),
        }
    }

    pub(crate) fn set_heap_bytes(&self, bytes: u64) {
        self.heap_bytes
            .store(bytes.min(UNMEASURED - 1), Ordering::Relaxed);
    }

    /// The run's heap as of its last stop for the host (`gc-stats` builds only).
    #[cfg(feature = "gc-stats")]
    #[doc(hidden)]
    pub fn heap_stats(&self) -> crate::HeapStats {
        self.stats().clone()
    }

    #[cfg(feature = "gc-stats")]
    pub(crate) fn stats(&self) -> std::sync::MutexGuard<'_, crate::HeapStats> {
        self.stats.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The run's id, the first part of its calls' keys: the one [`ProgramOptions::run_id`] gave, or a random UUID.
    pub fn id(&self) -> &str {
        self.id.get_or_init(crate::host::random_run_id)
    }

    /// The run's metadata: JSON data its host functions keep, which a saved run keeps in its state and the outcome
    /// reports. `null` until set.
    pub fn metadata(&self) -> Data {
        self.lock().copy()
    }

    pub fn set_metadata(&self, metadata: impl Into<Data>) {
        *self.lock() = Kept(metadata.into());
    }

    /// Changes the metadata in place.
    pub fn update_metadata<T>(&self, f: impl FnOnce(&mut Data) -> T) -> T {
        f(&mut self.lock())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.metadata.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl std::fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run")
            .field("id", &self.id.get())
            .field("metadata", &**self.lock())
            .finish()
    }
}

/// How a host call's arguments carry program values the host can't hold, the reference's `Translate`. Every host
/// function in the runtime gets its arguments this way; the run's result only takes [`TranslateFunctions::Mark`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Translate {
    pub functions: TranslateFunctions,
    pub promises: TranslatePromises,
}

/// A program function inside an argument.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TranslateFunctions {
    /// Fails the call.
    #[default]
    Error,
    /// Leaves it out, as `JSON.stringify` does: an object's key is left out, an array's item is `null`, and an
    /// argument is `undefined`.
    Drop,
    /// Puts [`HostValue::FunctionMarker`](crate::HostValue::FunctionMarker) in its place, and
    /// [`Data::FunctionMarker`] in the run's result where a function would vanish too.
    Mark,
    /// Puts the text `fn.toString()` gives in its place, as a string. A host namespace's function is left out, and
    /// the run's result leaves functions out.
    Source,
}

/// A program promise inside an argument.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TranslatePromises {
    /// Fails the call.
    #[default]
    Error,
    /// Makes the call wait for it to settle and use its value. A rejection fails the call with its reason.
    Await,
}

/// Options for compiling source code with [`Runtime::compile_with`] or [`Runtime::compile_module_with`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompileOptions {
    pub(crate) typescript: bool,
    pub(crate) line_offset: u32,
}

impl CompileOptions {
    /// Default compile options (plain JavaScript).
    pub const fn new() -> Self {
        Self {
            typescript: false,
            line_offset: 0,
        }
    }

    /// Enables or disables erasable TypeScript mode (default `false`).
    pub const fn typescript(mut self, enabled: bool) -> Self {
        self.typescript = enabled;
        self
    }

    /// Whether erasable TypeScript mode is enabled.
    pub const fn is_typescript(&self) -> bool {
        self.typescript
    }

    /// Number of wrapper lines prepended before the body, so diagnostics report the body's own line numbers.
    pub const fn line_offset(mut self, lines: u32) -> Self {
        self.line_offset = lines;
        self
    }

    /// The line offset applied to diagnostics of this source.
    pub const fn get_line_offset(&self) -> u32 {
        self.line_offset
    }
}

/// Options for one program: [`Runtime::program`], [`Runtime::execute_with`], the reference's `ProgramOptions`.
#[derive(Clone, Debug, Default)]
pub struct ProgramOptions {
    pub(crate) bindings: Vec<(HostString, Data)>,
    pub(crate) run_id: Option<String>,
    pub(crate) typescript: bool,
}

impl ProgramOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enables or disables erasable TypeScript mode (default `false`).
    pub fn typescript(mut self, enabled: bool) -> Self {
        self.typescript = enabled;
        self
    }

    /// Read-only JSON values bound in the program's outer scope, shadowable by top-level declarations. A host
    /// global of the same name wins.
    /// They take a `serde_json::Map`, or names and [`Data`] when a string must keep an unpaired surrogate.
    pub fn bindings<K: Into<HostString>, V: Into<Data>>(
        mut self,
        bindings: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        self.bindings = bindings
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect();
        self
    }

    /// Names this run's host calls (`<run_id>:<callId>`); a random UUID by default.
    pub fn run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }
}

/// The reference's `globalObject` option: an ordinary object bound to `name`, whose own data properties names no scope
/// declares fall back to. Not supported by this engine yet: [`Runtime::global_object`] refuses it.
#[derive(Clone, Debug)]
pub struct GlobalObject {
    /// The name it is bound to, such as `"globalThis"`.
    pub name: String,
    /// What it holds when it is made.
    pub properties: Vec<(HostString, Data)>,
    /// What assigning a name nothing declares, and the global object doesn't have, does.
    pub undeclared_assignment: UndeclaredAssignment,
}

impl GlobalObject {
    /// A global object bound to `name`, empty, refusing undeclared assignments.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            properties: Vec::new(),
            undeclared_assignment: UndeclaredAssignment::default(),
        }
    }
}

/// The reference's `globalObject.undeclaredAssignment`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UndeclaredAssignment {
    /// Fails with `Unknown identifier`, as without a global object.
    #[default]
    Throw,
    /// Adds the name to the global object.
    Create,
}

type GlobalsFn = dyn Fn(&Run) -> Vec<(String, HostValue)> + Send + Sync;

/// Where a runtime's globals come from, one entry per registration, in the order they were added.
#[derive(Clone)]
enum GlobalsSource {
    Direct(Arc<GlobalsFn>),
    Extension(Arc<dyn crate::Extension>),
}

/// Where a runtime's module aliases come from, one entry per registration, in the order they were added.
#[derive(Clone)]
enum ModuleSource {
    Direct(Vec<(String, String)>),
    Extension(Vec<(String, String)>),
}

/// The boot image a runtime's boot modules made, once something needs it.
type BootCacheCell = std::sync::OnceLock<Result<Arc<crate::extension::BootImage>, Diagnostic>>;
type BootCache = Arc<BootCacheCell>;

/// What a runtime shares with every run it starts.
#[derive(Clone)]
pub(crate) struct Setup {
    globals_sources: Vec<GlobalsSource>,
    module_sources: Vec<ModuleSource>,
    pub modules: Arc<[(String, String)]>,
    pub boot_modules: Vec<CompiledModule>,
    boot_cache: BootCache,
    pub scope_ids: Arc<[String]>,
    pub limits: Limits,
    pub translate: Translate,
    pub program_lines: Option<(u32, u32)>,
    pub locale: Option<Arc<dyn crate::locale::LocaleProvider>>,
    pub clock: Option<Arc<dyn crate::providers::ClockProvider>>,
    pub random: Option<Arc<dyn crate::providers::RandomProvider>>,
    /// The hook of `Runtime::labels`, which turns labels on.
    #[cfg(feature = "labels")]
    pub labels: Option<Arc<crate::labels::LabelHook>>,
    /// What `Runtime::derivations` picks, and its hook.
    #[cfg(feature = "labels")]
    pub derivations: Option<Arc<crate::labels::Derivations>>,
    pub measure_heap: bool,
    pub offload: bool,
    /// Native stack given to compiling a program or module in place; below the run budget, deeper programs move to a
    /// helper thread with the stack they need.
    pub compile_stack_bytes: usize,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            globals_sources: Vec::new(),
            module_sources: Vec::new(),
            modules: Arc::from([]),
            boot_modules: Vec::new(),
            boot_cache: Arc::new(std::sync::OnceLock::new()),
            scope_ids: Arc::from([]),
            limits: Limits::default(),
            translate: Translate::default(),
            program_lines: None,
            locale: None,
            clock: None,
            random: None,
            #[cfg(feature = "labels")]
            labels: None,
            #[cfg(feature = "labels")]
            derivations: None,
            measure_heap: false,
            offload: true,
            compile_stack_bytes: crate::run::RUN_STACK_BUDGET,
        }
    }
}

impl Setup {
    /// The host globals for a run, made when it starts or resumes, in registration order: a later source's entry
    /// with the same name wins.
    pub(crate) fn globals_for(&self, run: &Run) -> crate::host::Globals {
        match self.globals_sources.as_slice() {
            [] => std::sync::Arc::from([]),
            // The fast path a runtime without extensions has always taken.
            [GlobalsSource::Direct(globals)] => globals(run).into(),
            [GlobalsSource::Extension(ext)] => ext.globals(run).into(),
            sources => {
                let mut out: Vec<(String, HostValue)> = Vec::new();
                for source in sources {
                    let made = match source {
                        GlobalsSource::Direct(globals) => globals(run),
                        GlobalsSource::Extension(ext) => ext.globals(run),
                    };
                    for (k, v) in made {
                        match out.iter_mut().find(|(name, _)| *name == k) {
                            Some(entry) => {
                                let old = std::mem::replace(&mut entry.1, v);
                                old.discard();
                            }
                            None => out.push((k, v)),
                        }
                    }
                }
                out.into()
            }
        }
    }

    /// Merges the module alias sources in registration order: a later entry with the same specifier overwrites the
    /// earlier one's target.
    fn rebuild_modules(&mut self) {
        let mut merged: Vec<(String, String)> = Vec::new();
        for source in &self.module_sources {
            let entries = match source {
                ModuleSource::Direct(entries) | ModuleSource::Extension(entries) => entries,
            };
            for (k, v) in entries {
                match merged.iter_mut().find(|(name, _)| name == k) {
                    Some(entry) => entry.1 = v.clone(),
                    None => merged.push((k.clone(), v.clone())),
                }
            }
        }
        self.modules = merged.into();
    }

    /// The state the boot modules left, made once and cached; none without boot modules.
    pub(crate) fn boot_image(
        &self,
    ) -> Option<Result<Arc<crate::extension::BootImage>, Diagnostic>> {
        if self.boot_modules.is_empty() {
            return None;
        }
        Some(
            self.boot_cache
                .get_or_init(|| crate::extension::BootImage::build(&self.boot_modules))
                .clone(),
        )
    }

    pub(crate) fn boot_cache_addr(&self) -> usize {
        Arc::as_ptr(&self.boot_cache) as usize
    }

    pub(crate) fn boot_cache_entry(
        &self,
    ) -> Option<&Result<Arc<crate::extension::BootImage>, Diagnostic>> {
        self.boot_cache.get()
    }

    pub(crate) fn boot_cache_slot_bytes() -> usize {
        std::mem::size_of::<BootCacheCell>()
    }

    pub(crate) fn config_table_bytes(
        &self,
        seen_shared: &mut std::collections::HashSet<usize>,
    ) -> usize {
        let mut bytes = crate::mem_stats::vec_bytes(&self.globals_sources)
            .saturating_add(crate::mem_stats::vec_bytes(&self.module_sources));
        for source in &self.globals_sources {
            match source {
                GlobalsSource::Direct(f) => {
                    let addr = Arc::as_ptr(f).cast::<()>() as usize;
                    if seen_shared.insert(addr) {
                        bytes = bytes
                            .saturating_add(crate::mem_stats::arc_overhead())
                            .saturating_add(std::mem::size_of_val(&**f));
                    }
                }
                GlobalsSource::Extension(ext) => {
                    let addr = Arc::as_ptr(ext).cast::<()>() as usize;
                    if seen_shared.insert(addr) {
                        bytes = bytes
                            .saturating_add(crate::mem_stats::arc_overhead())
                            .saturating_add(std::mem::size_of_val(&**ext));
                    }
                }
            }
        }
        for source in &self.module_sources {
            let entries = match source {
                ModuleSource::Direct(entries) | ModuleSource::Extension(entries) => entries,
            };
            bytes = bytes.saturating_add(crate::mem_stats::vec_bytes(entries));
            for (k, v) in entries {
                bytes = bytes
                    .saturating_add(k.capacity())
                    .saturating_add(v.capacity());
            }
        }
        if let Some(locale) = &self.locale {
            let addr = Arc::as_ptr(locale).cast::<()>() as usize;
            if seen_shared.insert(addr) {
                bytes = bytes
                    .saturating_add(crate::mem_stats::arc_overhead())
                    .saturating_add(std::mem::size_of_val(&**locale));
            }
        }
        if let Some(clock) = &self.clock {
            let addr = Arc::as_ptr(clock).cast::<()>() as usize;
            if seen_shared.insert(addr) {
                bytes = bytes
                    .saturating_add(crate::mem_stats::arc_overhead())
                    .saturating_add(std::mem::size_of_val(&**clock));
            }
        }
        if let Some(random) = &self.random {
            let addr = Arc::as_ptr(random).cast::<()>() as usize;
            if seen_shared.insert(addr) {
                bytes = bytes
                    .saturating_add(crate::mem_stats::arc_overhead())
                    .saturating_add(std::mem::size_of_val(&**random));
            }
        }
        bytes
    }
}

/// A reusable confined runtime over host globals: each run of a program is independent. Cheap to clone, and shared
/// across threads.
#[derive(Clone, Default)]
pub struct Runtime {
    setup: Arc<Setup>,
}

impl Runtime {
    /// A runtime with no host globals, no limits, and the default translation; the reference's `Runtime.make()`.
    pub fn make() -> Self {
        Self::default()
    }

    /// The globals a program reaches, made for each run when it starts and again when it resumes, so they can keep
    /// the run's own state in its metadata: [`HostFunction`](crate::HostFunction)s,
    /// [`DurableFunction`](crate::DurableFunction)s, [`Namespace`](crate::Namespace)s, and plain values of them. A
    /// host global wins over a built-in of the same name.
    pub fn globals<F, I, K, V>(mut self, globals: F) -> Self
    where
        F: Fn(&Run) -> I + Send + Sync + 'static,
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<HostValue>,
    {
        // A later `.globals` replaces an earlier one, while extensions keep their place in the order.
        let setup = Arc::make_mut(&mut self.setup);
        setup
            .globals_sources
            .retain(|source| !matches!(source, GlobalsSource::Direct(_)));
        setup
            .globals_sources
            .push(GlobalsSource::Direct(Arc::new(move |run| {
                globals(run)
                    .into_iter()
                    .map(|(k, v)| (k.into(), v.into()))
                    .collect()
            })));
        self
    }

    /// Module names that load a global, beyond its own name: `("bun", "Bun")` makes `import "bun"` load `Bun`.
    /// A later `modules` replaces an earlier one; an extension's aliases compose with it.
    pub fn modules<K: Into<String>, V: Into<String>>(
        mut self,
        modules: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        let setup = Arc::make_mut(&mut self.setup);
        setup
            .module_sources
            .retain(|source| !matches!(source, ModuleSource::Direct(_)));
        setup.module_sources.push(ModuleSource::Direct(
            modules
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        ));
        setup.rebuild_modules();
        self
    }

    /// Adds an [`Extension`](crate::Extension): host globals, module aliases, boot modules and a capability scope,
    /// in addition to what this runtime already has. Extensions compose in the order they are added.
    pub fn extension(mut self, ext: impl crate::Extension + 'static) -> Self {
        let mods = ext.modules();
        let boots = ext.boot_modules();
        let scope = ext.scope_id();
        let setup = Arc::make_mut(&mut self.setup);
        setup
            .globals_sources
            .push(GlobalsSource::Extension(Arc::new(ext)));
        if !mods.is_empty() {
            setup.module_sources.push(ModuleSource::Extension(mods));
            setup.rebuild_modules();
        }
        if !boots.is_empty() {
            setup.boot_modules.extend(boots);
            setup.boot_cache = Arc::new(std::sync::OnceLock::new());
        }
        if let Some(scope) = scope {
            let mut ids = setup.scope_ids.to_vec();
            ids.push(scope);
            setup.scope_ids = ids.into();
        }
        self
    }

    /// Runs `modules` synchronously once per runtime, before any program, and caches the state they leave for every
    /// run to start from.
    pub fn boot_modules(mut self, modules: impl IntoIterator<Item = CompiledModule>) -> Self {
        let setup = Arc::make_mut(&mut self.setup);
        let before = setup.boot_modules.len();
        setup.boot_modules.extend(modules);
        if setup.boot_modules.len() != before {
            setup.boot_cache = Arc::new(std::sync::OnceLock::new());
        }
        self
    }

    /// Folds a canonical capability scope digest into snapshot `hosts_id`, so a state saved by a runtime with this
    /// scope resumes only under the same one.
    pub fn scope_id(mut self, scope: impl Into<String>) -> Self {
        let setup = Arc::make_mut(&mut self.setup);
        let mut ids = setup.scope_ids.to_vec();
        ids.push(scope.into());
        setup.scope_ids = ids.into();
        self
    }

    /// Budgets enforced on each run. Time counts active time only, across every resume of a run.
    ///
    /// # Panics
    ///
    /// When `timeout_ms`, `max_result_bytes`, `max_heap_bytes`, `max_source_bytes` or `max_steps` is `Some(0)`, or
    /// `max_value_depth` is `Some(0)` or more than [`MAX_VALUE_DEPTH_LIMIT`](crate::MAX_VALUE_DEPTH_LIMIT), or
    /// `max_objects`, `max_strings` or `max_array_length` is `Some(0)` or more than
    /// [`LIMIT_CEILING`](crate::LIMIT_CEILING), which the reference refuses with a `RangeError`.
    pub fn limits(mut self, limits: Limits) -> Self {
        if let Err(message) = limits.validate() {
            panic!("{message}");
        }
        Arc::make_mut(&mut self.setup).limits = limits;
        self
    }

    /// How host calls' arguments carry functions and promises; see [`Translate`].
    pub fn translate(mut self, translate: Translate) -> Self {
        Arc::make_mut(&mut self.setup).translate = translate;
        self
    }

    /// The reference's `globalObject` option, which only the TypeScript engine supports so far.
    ///
    /// # Panics
    ///
    /// Always: `globalObject isn't supported by the Rust engine yet.`
    pub fn global_object(self, global: GlobalObject) -> Self {
        let _ = global;
        panic!("globalObject isn't supported by the Rust engine yet.");
    }

    /// The lines of the source that are the program's own, `first` to `last` (1-based, inclusive); the rest is the
    /// host's code around it (a prelude, an entry call). An error raised in the host's code, or by a host function
    /// called from it, is located at the nearest frame of the program on the stack (for an asynchronous host function,
    /// as the call was made), when there is one; so is [`Call::location`](crate::Call::location). Without it every
    /// line is the program's.
    pub fn program_lines(mut self, first: u32, last: u32) -> Self {
        Arc::make_mut(&mut self.setup).program_lines = Some((first, last));
        self
    }

    /// Whether a run driven as a future ([`Runtime::execute_async`], [`Program::run_async`],
    /// [`Program::run_resumable_async`]) moves stretches of compute past 1 ms to a worker thread (`true` by default;
    /// on wasm32, which yields to its executor instead, either way). Set to `false` to keep the run on the thread that
    /// polls it, so its CPU time counts on that thread and no worker thread is started.
    /// With `false`, a stretch of compute holds the polling thread until the next host wait or [`Limits::slice_ms`].
    pub fn offload(mut self, offload: bool) -> Self {
        Arc::make_mut(&mut self.setup).offload = offload;
        self
    }

    /// Measures each run's reachable heap at its waits for the host, once it has allocated a sixteenth of what it last
    /// reached, so [`Run::heap_bytes`] stays current for an idle run without
    /// [`Limits::max_heap_bytes`](crate::Limits::max_heap_bytes). Off by default; a limit's own measurements are the
    /// same either way.
    pub fn measure_heap(mut self, on: bool) -> Self {
        Arc::make_mut(&mut self.setup).measure_heap = on;
        self
    }

    /// The native stack a run compiling a program or module in place may use, in bytes; 512 KiB by default. A program
    /// nested too deeply for it compiles on a helper thread with the stack its nesting needs, which the thread the
    /// host drives the run on may not have; on wasm32, where no helper thread can be spawned, such a program fails with
    /// an `ExecutionFailure` instead. Raise it for a host thread with more stack (or a wasm32 stack that can take more), and
    /// lower it for a thread with less, so its compiles move to a helper thread.
    pub fn compile_stack_bytes(mut self, bytes: usize) -> Self {
        Arc::make_mut(&mut self.setup).compile_stack_bytes = bytes;
        self
    }

    /// What formats dates and numbers and compares strings for the locale-sensitive built-ins, instead of the default
    /// ([`IcuLocale`](crate::locale::IcuLocale) with the `locale` feature, else
    /// [`FallbackLocale`](crate::locale::FallbackLocale)); see [`LocaleProvider`](crate::locale::LocaleProvider).
    pub fn locale(mut self, provider: impl crate::locale::LocaleProvider + 'static) -> Self {
        Arc::make_mut(&mut self.setup).locale = Some(Arc::new(provider));
        self
    }

    /// What supplies the current wall-clock time and local time zone for `Date` (and `console.time`), instead of
    /// the host OS clock; see [`ClockProvider`](crate::providers::ClockProvider). With the default ICU locale
    /// provider, `Date.prototype.toLocale*String` also uses the clock's offset when no `timeZone` option is given
    /// (a custom [`Runtime::locale`] provider controls `toLocale*String` itself). Not saved in snapshots: a resumed
    /// run uses the resuming runtime's clock.
    pub fn clock(mut self, provider: impl crate::providers::ClockProvider + 'static) -> Self {
        Arc::make_mut(&mut self.setup).clock = Some(Arc::new(provider));
        self
    }

    /// What supplies randomness for `Math.random`, `crypto.randomUUID` and `crypto.getRandomValues`, instead of
    /// the default generator; see [`RandomProvider`](crate::providers::RandomProvider). Shared across runs started
    /// from this runtime (and its clones), and not saved in snapshots: a resumed run uses the resuming runtime's
    /// provider.
    pub fn random(mut self, provider: impl crate::providers::RandomProvider + 'static) -> Self {
        Arc::make_mut(&mut self.setup).random = Some(Arc::new(provider));
        self
    }

    /// Turns on value labels (Rust only, the `labels` feature, see `rust/LABELS.md`): a host function's result may
    /// carry labels ([`HostValue::Labeled`]), what the program computes from a labeled value carries its labels, a host
    /// function gets its arguments with theirs, and `hook` answers each control-flow decision a labeled value would
    /// make: a [`Verdict`](crate::Verdict) lets it go on (or ends the run), a [`Failure`](crate::Failure) is thrown
    /// there, located, as a host function's would be.
    /// Off by default: a run makes no labeled value, and a host value with labels fails its crossing. On, a run that
    /// never holds a labeled value runs its built-ins as with labels off.
    #[cfg(feature = "labels")]
    pub fn labels(
        mut self,
        hook: impl Fn(&crate::Decision<'_>) -> Result<crate::Verdict, crate::Failure>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Arc::make_mut(&mut self.setup).labels = Some(Arc::new(hook));
        self
    }

    /// With labels on ([`Runtime::labels`]), asks `hook` about each value an operation derives from labeled ones when
    /// one of them carries a label `pick` picks (see `rust/LABELS.md`, "Derivations"): an operator's result, a
    /// built-in's, a member of a labeled string. The [`Derivation`](crate::Derivation) names the operation and gives
    /// what it took and gave; the hook lets the result carry the labels, gives another value in its place, ends the
    /// run, or fails there with a [`Failure`](crate::Failure) the program can catch. `pick` is asked once for each set
    /// of labels a run makes; a value without a picked label never asks.
    #[cfg(feature = "labels")]
    pub fn derivations(
        mut self,
        pick: impl Fn(&crate::Label) -> bool + Send + Sync + 'static,
        hook: impl Fn(&crate::Derivation<'_>) -> Result<crate::Derived, crate::Failure>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        Arc::make_mut(&mut self.setup).derivations = Some(Arc::new(crate::labels::Derivations {
            pick: Box::new(pick),
            hook: Box::new(hook),
        }));
        self
    }

    /// Parses, compiles and runs `code` on the calling thread, blocking on asynchronous host work. An interrupted
    /// run ends with an `ExecutionFailure` saying so; [`Program::run`] tells the two apart.
    pub fn execute<'c>(&self, code: impl Into<Code<'c>>) -> Outcome {
        crate::run::execute(self, code.into(), &ProgramOptions::default())
    }

    /// [`Runtime::execute`] with [`ProgramOptions`]: bindings, a run id.
    pub fn execute_with<'c>(&self, code: impl Into<Code<'c>>, options: &ProgramOptions) -> Outcome {
        crate::run::execute(self, code.into(), options)
    }

    /// Runs `code` as a future on any executor. Dropping it interrupts the run and every host call in flight; a host
    /// call can interrupt it too, and then it ends with [`Interrupted`].
    pub async fn execute_async<'c>(
        &self,
        code: impl Into<Code<'c>>,
        options: &ProgramOptions,
    ) -> Result<Outcome, Interrupted> {
        self.program(code, options).run_async().await
    }

    /// A program, from its source or [compiled](Runtime::compile), ready to run once; nothing runs until
    /// [`Program::run`] or [`Program::run_async`]. Holds a clone of this runtime, so it is `'static`.
    pub fn program<'c>(&self, code: impl Into<Code<'c>>, options: &ProgramOptions) -> Program {
        Program::new(self, code.into(), options)
    }

    /// Runs `code`'s top level, as a run of it would, and keeps the run as a [`Session`](crate::Session) to call the
    /// functions in what the top level returns (an object of them), which stays in the run instead of crossing back:
    /// the session, and how its top level ended (its logs; `null` for its value). A session whose top level failed
    /// fails every call the same way.
    pub fn session<'c>(
        &self,
        code: impl Into<Code<'c>>,
        options: &ProgramOptions,
    ) -> (crate::Session, Outcome) {
        crate::Session::start(self, code.into(), options)
    }

    /// Runs `code`'s top level synchronously on the calling thread and keeps the VM alive as a
    /// single-thread, non-snapshotable [`LiveSession`](crate::LiveSession). Returns `Err` if
    /// compilation or top-level execution fails.
    pub fn live_session<'c>(
        &self,
        code: impl Into<Code<'c>>,
        options: &ProgramOptions,
    ) -> Result<crate::LiveSession, Diagnostic> {
        crate::LiveSession::start(self, code.into(), options)
    }

    /// A session continuing from the state [`Session::save`](crate::Session::save) gave, here or in another process
    /// built from the same version; checked as [`Runtime::resume`] checks a suspended run's.
    pub fn restore_session(&self, state: &Snapshot) -> Result<crate::Session, SnapshotError> {
        crate::Session::restore(self, state)
    }

    /// Parses and compiles a program once, for [`Runtime::program`] and the `execute` methods to run many times
    /// without doing it again; or the diagnostic a run of it would fail with first (an empty program, a syntax
    /// error). Unsupported syntax still fails where it runs, as from source. A compiled program runs in any runtime.
    pub fn compile(&self, code: &str) -> Result<Compiled, Diagnostic> {
        self.compile_with(code, &CompileOptions::default())
    }

    /// [`Runtime::compile`] with [`CompileOptions`]: erasable TypeScript mode.
    pub fn compile_with(
        &self,
        code: &str,
        options: &CompileOptions,
    ) -> Result<Compiled, Diagnostic> {
        std::panic::catch_unwind(AssertUnwindSafe(|| {
            crate::run::compile_program(
                code,
                options.typescript,
                options.line_offset,
                self.setup.limits.source_limit(),
                self.setup.compile_stack_bytes,
            )
        }))
        .unwrap_or_else(|_| Err(crate::run::internal_diagnostic()))
    }

    /// Parses and compiles a synchronous named module once into an immutable, `Send + Sync`
    /// [`CompiledModule`] ready to be executed in any [`Session`](crate::Session) via
    /// [`Session::eval_compiled`](crate::Session::eval_compiled) or
    /// [`HostCtx::eval_compiled`](crate::HostCtx::eval_compiled). Respects
    /// [`Limits::max_source_bytes`](crate::Limits::max_source_bytes).
    pub fn compile_module(&self, source: &str, name: &str) -> Result<CompiledModule, Diagnostic> {
        self.compile_module_with(source, name, &CompileOptions::default())
    }

    /// [`Runtime::compile_module`] with [`CompileOptions`]: erasable TypeScript mode.
    pub fn compile_module_with(
        &self,
        source: &str,
        name: &str,
        options: &CompileOptions,
    ) -> Result<CompiledModule, Diagnostic> {
        crate::run::compile_module_guarded(
            source,
            name,
            options.typescript,
            options.line_offset,
            self.setup.limits.source_limit(),
            self.setup.compile_stack_bytes,
        )
    }

    /// Runs `work` under this runtime's compile stack budget and nesting guard, moving to a sized
    /// helper thread when `code`'s nesting exceeds `compile_stack_bytes` and refusing inputs nested
    /// past `MAX_COMPILE_LEVELS` unparsed. Shared with `psychoscript-std`'s module lowering.
    #[cfg(feature = "compiler")]
    #[doc(hidden)]
    pub fn with_compile_stack<T: Send>(
        &self,
        code: &str,
        typescript: bool,
        work: impl FnOnce() -> T + Send,
    ) -> Result<T, Diagnostic> {
        crate::run::run_with_compile_stack(code, typescript, self.setup.compile_stack_bytes, work)
            .map_err(|error| Diagnostic {
                kind: error.kind,
                message: error.message.into(),
                location: None,
                suggestions: Vec::new(),
            })
    }

    /// A program continuing a suspended run, from its state. It keeps the limits it was saved with, and its globals
    /// are made again for the run with its saved id and metadata. Fails with a [`SnapshotError`] when the state was
    /// saved by another build, with other host globals, from a source that no longer compiles the same, or is
    /// malformed or changed since it was saved.
    pub fn resume(&self, state: &Snapshot) -> Result<Program, SnapshotError> {
        Program::resume(self, state)
    }

    /// [`Runtime::resume`] from [`to_bytes`](crate::to_bytes).
    pub fn resume_bytes(&self, bytes: &[u8]) -> Result<Program, SnapshotError> {
        let state = from_bytes(bytes)?;
        Program::resume(self, &state)
    }

    /// Approximate heap bytes retained by this runtime's shared setup, boot modules, and cached
    /// boot image (when already initialized), deduplicating shared `Arc` allocations (`Setup`,
    /// `BootImage`, `FuncProto`, `ProtoMeta`, `ModuleSource`, `Arc<str>`, module aliases, and
    /// scope IDs) against `seen_shared` using the same pointer keys as
    /// [`LiveSession::allocated_bytes_dedup`](crate::LiveSession::allocated_bytes_dedup) and
    /// [`Session::allocated_bytes_dedup`](crate::Session::allocated_bytes_dedup).
    ///
    /// Pass a fresh `seen_shared` set for each measurement pass and keep all measured values alive
    /// until the pass finishes so freed heap addresses are never reused mid-pass.
    ///
    /// Read-only: never builds or initializes an uninitialized boot image cache.
    pub fn retained_bytes_dedup(
        &self,
        seen_shared: &mut std::collections::HashSet<usize>,
    ) -> usize {
        crate::mem_stats::runtime_retained_bytes(&self.setup, seen_shared)
    }

    pub(crate) fn setup(&self) -> &Setup {
        &self.setup
    }
}

// A runtime is shared across threads and cheap to clone.
const _: () = {
    const fn shared<T: Clone + Send + Sync + 'static>() {}
    shared::<Runtime>()
};
