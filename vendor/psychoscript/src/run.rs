//! Compiling a program, setting up its heap, built-ins and host globals, and copying its outcome out.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use rustc_hash::FxHashSet;

use crate::bytecode::{FuncProto, ModuleSource, Op, PosTable, Program, ProtoMeta};
#[cfg(feature = "compiler")]
use crate::compiler;
use crate::convert;
use crate::host::{self, RunHost};
#[cfg(feature = "compiler")]
use crate::nesting;
use crate::object::{Closure, Kind, Obj};
use crate::program::Running;
use crate::runtime::{ProgramOptions, Run};
use crate::strings::{ModuleStrings, StrTable, Strings};
use crate::value::{Slot, Value};
use crate::vm::Vm;
use crate::{Data, Diagnostic, DiagnosticKind, HostString, Limits, Outcome, Runtime};

/// Internal error produced while compiling a program or module.
#[derive(Debug)]
pub(crate) struct CompileError {
    pub kind: DiagnosticKind,
    pub message: String,
    pub offset: Option<u32>,
}

/// Native stack that parsing and compiling may use per unit of [`nesting::bound`], measured with
/// `bench/examples/stack_probe.rs`, with headroom. The costliest form per unit is a chain of prefix operators: 819 B a
/// level in release builds and 12.9 KB in debug builds.
#[cfg(feature = "compiler")]
pub const COMPILE_STACK_PER_LEVEL: usize = if cfg!(debug_assertions) {
    16 << 10
} else {
    1 << 10
};
/// The native stack a run may use from where it is driven, wherever it runs: past it a call fails with a RangeError, so
/// where a program runs never changes what it can do. A run on the caller's thread assumes this much is free there.
pub const RUN_STACK_BUDGET: usize = 512 << 10;
/// Room on a thread beyond what its work is measured to need.
pub(crate) const THREAD_STACK_BASE: usize = 256 << 10;
/// The most levels, by [`nesting::bound`], a program is parsed with: a deeper one is refused unparsed. The parser
/// has no guard of its own and recurses once a level, so it takes stack, memory and time by a program's depth (1 MiB
/// of `{` took 961 MiB and 0.6 s in a release build), for a program the compiler then refuses past 2,000 levels.
/// The bound counts a level for each token of the longest item at each depth, so this is far above what a program
/// that compiles needs: of 35 minified bundles, up to 1.1 MB, the deepest was bounded at 591.
#[cfg(feature = "compiler")]
pub const MAX_COMPILE_LEVELS: usize = 1 << 16;

/// A program compiled once to run many times: its bytecode and the strings it interned, which every run starts from
/// a copy of, so a run of it is the same as a run of its source. Cheap to clone, and shared across threads.
#[derive(Clone)]
pub struct Compiled(Arc<CompiledProgram>);

pub(crate) struct CompiledProgram {
    pub(crate) code: Arc<str>,
    pub(crate) program: Program,
    pub(crate) atoms: Strings,
    pub(crate) typescript: bool,
    pub(crate) line_offset: u32,
}

impl Compiled {
    /// Returns a prebuilt no-op compiled program (`;`) without invoking the JavaScript compiler.
    ///
    /// Useful for starting a [`LiveSession`](crate::LiveSession) or [`Session`](crate::Session)
    /// that loads precompiled [`CompiledModule`] artifacts when built without the `compiler`
    /// feature.
    pub fn empty() -> Self {
        let mut atoms = Strings::fresh();
        let name = atoms.intern("");
        let proto = FuncProto {
            ic: crate::bytecode::Ic::default(),
            code: Arc::from([Op::Undef, Op::Return]),
            meta: Arc::new(ProtoMeta {
                pos: PosTable::from_dense(vec![0, 0]),
                captures: Box::new([]),
                callees: Box::new([]),
                sites: Box::new([]),
                text: None,
                ic_len: 0,
                length: 0,
                is_module_entry: false,
                implicit: false,
            }),
            name,
            nparams: 0,
            nlocals: 0,
            source_tag: crate::bytecode::PROGRAM_SOURCE_TAG,
            is_async: true,
            is_generator: false,
            is_arrow: false,
            is_program: true,
            class: 0,
            home: false,
            needs_extra: false,
        };
        Compiled(Arc::new(CompiledProgram {
            code: Arc::from(";"),
            program: Program {
                protos: vec![Arc::new(proto)],
                consts: Vec::new(),
                bigints: Vec::new(),
                globals: Vec::new(),
                templates: Vec::new(),
                names_constructor: false,
            },
            atoms,
            typescript: false,
            line_offset: 0,
        }))
    }

    /// The program's source.
    pub fn code(&self) -> &str {
        &self.0.code
    }

    /// Whether the program was compiled in erasable TypeScript mode.
    pub fn is_typescript(&self) -> bool {
        self.0.typescript
    }

    /// Number of wrapper lines prepended before the body, subtracted when reporting a position.
    pub fn line_offset(&self) -> u32 {
        self.0.line_offset
    }

    /// Approximate heap bytes retained by this compiled program (source text, bytecode
    /// prototypes, metadata, constants, and interned atoms), deduplicating shared `Arc`
    /// allocations against `seen_shared` using the same pointer keys as
    /// [`LiveSession::allocated_bytes_dedup`](crate::LiveSession::allocated_bytes_dedup) and
    /// [`Session::allocated_bytes_dedup`](crate::Session::allocated_bytes_dedup).
    ///
    /// Pass a fresh `seen_shared` set for each measurement pass and keep all measured values alive
    /// until the pass finishes so freed heap addresses are never reused mid-pass.
    pub fn retained_bytes_dedup(
        &self,
        seen_shared: &mut std::collections::HashSet<usize>,
    ) -> usize {
        crate::mem_stats::compiled_retained_bytes(&self.0, seen_shared)
    }
}

impl std::fmt::Debug for Compiled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Compiled")
            .field("bytes", &self.0.code.len())
            .finish()
    }
}

/// A program to run: its source, or the program [`Runtime::compile`] made of it.
#[derive(Clone, Copy, Debug)]
pub enum Code<'a> {
    Source(&'a str),
    Compiled(&'a Compiled),
}

impl<'a> From<&'a str> for Code<'a> {
    fn from(code: &'a str) -> Self {
        Code::Source(code)
    }
}

impl<'a> From<&'a String> for Code<'a> {
    fn from(code: &'a String) -> Self {
        Code::Source(code)
    }
}

impl<'a> From<&'a Compiled> for Code<'a> {
    fn from(code: &'a Compiled) -> Self {
        Code::Compiled(code)
    }
}

/// A synchronous named module compiled once to be merged and executed in any
/// [`Session`](crate::Session) or [`HostCtx`](crate::HostCtx) without re-parsing or re-compiling.
/// Cheap to clone, immutable, and `Send + Sync`.
#[derive(Clone)]
pub struct CompiledModule(Arc<CompiledModuleInner>);

pub(crate) struct CompiledModuleInner {
    pub(crate) source: Arc<ModuleSource>,
    pub(crate) program: Program,
    pub(crate) atoms: ModuleStrings,
}

impl CompiledModule {
    /// The module's name, shown in stack traces (e.g. `"helper.js"`).
    pub fn name(&self) -> &str {
        &self.0.source.name
    }

    /// The module's source text.
    pub fn code(&self) -> &str {
        &self.0.source.code
    }

    /// Whether the module was compiled in erasable TypeScript mode.
    pub fn is_typescript(&self) -> bool {
        self.0.source.typescript
    }

    /// Number of wrapper lines prepended before the body, subtracted when reporting a position.
    pub fn line_offset(&self) -> u32 {
        self.0.source.line_offset
    }

    /// Whether this module's JavaScript source text was stripped via [`CompiledModule::to_bytes_stripped`].
    pub fn is_source_stripped(&self) -> bool {
        self.0.source.source_stripped
    }

    pub(crate) fn source_arc(&self) -> Arc<ModuleSource> {
        self.0.source.clone()
    }

    pub(crate) fn parts(&self) -> (&Program, &ModuleStrings) {
        (&self.0.program, &self.0.atoms)
    }

    pub(crate) fn from_parts(
        source: Arc<ModuleSource>,
        program: Program,
        atoms: ModuleStrings,
    ) -> Self {
        Self(Arc::new(CompiledModuleInner {
            source,
            program,
            atoms,
        }))
    }

    /// Encodes this compiled module into a compact, version-checked binary representation that
    /// can be stored or embedded and restored with [`CompiledModule::from_bytes`] without
    /// re-parsing or re-compiling its JavaScript source.
    pub fn to_bytes(&self) -> Vec<u8> {
        crate::module_bytes::encode(self)
    }

    /// Like [`CompiledModule::to_bytes`], but omits the embedded JavaScript source text (serializing
    /// an empty source string and clearing per-function source spans) while keeping the module name,
    /// full `PosTable`, callee names, and bytecode intact.
    ///
    /// Restored via [`CompiledModule::from_bytes`], stripped modules execute identically and report
    /// module and function names in stack traces, while `Function.prototype.toString` falls back to
    /// the `[native code]` form and durable snapshot restore (which recompiles module source) is
    /// unavailable.
    pub fn to_bytes_stripped(&self) -> Vec<u8> {
        crate::module_bytes::encode_stripped(self)
    }

    /// Decodes a compiled module previously produced by [`CompiledModule::to_bytes`] in the same
    /// build of `psychoscript`.
    ///
    /// **Trust model:** serialized `.psbc` blobs are host-trusted precompiled artifacts (e.g.
    /// generated in `build.rs` or stored in a host-controlled cache). Decoding verifies a 64-bit
    /// payload checksum and structurally validates all tables, slots, spans, and jump targets so
    /// corrupted, truncated, or wrong-build bytes are rejected without panicking or
    /// over-allocating. However, *executing* forged `.psbc` bytes can panic the VM or bypass
    /// [`Limits::timeout_ms`](crate::Limits::timeout_ms), so untrusted input must always be
    /// compiled from source via [`Runtime::compile_module`](crate::Runtime::compile_module).
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, crate::DecodeError> {
        crate::module_bytes::decode(bytes)
    }

    /// Approximate heap bytes retained by this compiled module (module source, bytecode
    /// prototypes, metadata, constants, and delta string table), deduplicating shared `Arc`
    /// allocations against `seen_shared` using the same pointer keys as
    /// [`LiveSession::allocated_bytes_dedup`](crate::LiveSession::allocated_bytes_dedup) and
    /// [`Session::allocated_bytes_dedup`](crate::Session::allocated_bytes_dedup).
    ///
    /// Pass a fresh `seen_shared` set for each measurement pass and keep all measured values alive
    /// until the pass finishes so freed heap addresses are never reused mid-pass.
    pub fn retained_bytes_dedup(
        &self,
        seen_shared: &mut std::collections::HashSet<usize>,
    ) -> usize {
        crate::mem_stats::compiled_module_retained_bytes(&self.0, seen_shared)
    }
}

impl std::fmt::Debug for CompiledModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledModule")
            .field("name", &self.0.source.name)
            .field("bytes", &self.0.source.code.len())
            .finish()
    }
}

/// Parses and compiles a program, or the diagnostic a run of it would fail with before running anything, using at most
/// `stack_budget` bytes of native stack in place.
pub fn compile_program(
    code: &str,
    typescript: bool,
    line_offset: u32,
    max_source_bytes: usize,
    stack_budget: usize,
) -> Result<Compiled, Diagnostic> {
    let mut atoms = Strings::fresh();
    let program = compile_with_budget(
        code,
        typescript,
        &mut atoms,
        max_source_bytes,
        stack_budget,
        false,
    )
    .map_err(|e| compile_diagnostic(code, None, line_offset, e))?;
    Ok(Compiled(Arc::new(CompiledProgram {
        code: Arc::from(code),
        program,
        atoms,
        typescript,
        line_offset,
    })))
}

/// Parses and compiles a synchronous named module once, tagging it with `name` for per-module
/// `file:line:col` stack traces and `Function.prototype.toString`.
#[cfg(all(test, feature = "compiler"))]
pub fn compile_module(
    code: &str,
    name: &str,
    typescript: bool,
    line_offset: u32,
    max_source_bytes: usize,
) -> Result<CompiledModule, Diagnostic> {
    compile_module_in(
        code,
        name,
        typescript,
        line_offset,
        max_source_bytes,
        RUN_STACK_BUDGET,
    )
}

/// [`compile_module`] with the native stack it may use compiling in place before it moves to a helper thread.
pub(crate) fn compile_module_in(
    code: &str,
    name: &str,
    typescript: bool,
    line_offset: u32,
    max_source_bytes: usize,
    stack_budget: usize,
) -> Result<CompiledModule, Diagnostic> {
    compile_module_with_budget(
        code,
        name,
        typescript,
        line_offset,
        max_source_bytes,
        stack_budget,
    )
    .map_err(|e| compile_diagnostic(code, Some(name), line_offset, e))
}

/// [`compile_module_in`] with a panic in the compiler turned into a diagnostic instead of unwinding into the host.
pub(crate) fn compile_module_guarded(
    code: &str,
    name: &str,
    typescript: bool,
    line_offset: u32,
    max_source_bytes: usize,
    stack_budget: usize,
) -> Result<CompiledModule, Diagnostic> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        compile_module_in(
            code,
            name,
            typescript,
            line_offset,
            max_source_bytes,
            stack_budget,
        )
    }))
    .unwrap_or_else(|_| Err(internal_diagnostic()))
}

/// Compiles a synchronous named module using `budget` bytes of native stack before moving to a
/// helper thread.
pub(crate) fn compile_module_with_budget(
    code: &str,
    name: &str,
    typescript: bool,
    line_offset: u32,
    max_source_bytes: usize,
    budget: usize,
) -> Result<CompiledModule, CompileError> {
    let mut atoms = Strings::fresh();
    let program =
        compile_with_budget(code, typescript, &mut atoms, max_source_bytes, budget, true)?;
    let source = Arc::new(ModuleSource {
        name: Arc::from(name),
        code: Arc::from(code),
        typescript,
        line_offset,
        source_stripped: false,
    });
    let atoms = ModuleStrings::from_strings(&atoms);
    Ok(CompiledModule(Arc::new(CompiledModuleInner {
        source,
        program,
        atoms,
    })))
}

pub(crate) fn compile_module_program(
    code: &str,
    typescript: bool,
    atoms: &mut Strings,
    max_source_bytes: usize,
) -> Result<Program, CompileError> {
    compile_with_budget(
        code,
        typescript,
        atoms,
        max_source_bytes,
        RUN_STACK_BUDGET,
        true,
    )
}

fn compile_diagnostic(
    code: &str,
    name: Option<&str>,
    line_offset: u32,
    e: CompileError,
) -> Diagnostic {
    let location = e.offset.map(|o| line_col_with_offset(code, o, line_offset));
    let excerpt = match (&e.kind, e.offset) {
        (DiagnosticKind::ParseError, Some(o)) => code_frame(code, o, line_offset),
        _ => String::new(),
    };
    let message = format!(
        "{}{}{excerpt}",
        e.message,
        frame_line_for(name.unwrap_or("<program>"), location)
    );
    Diagnostic {
        kind: e.kind,
        message: message.into(),
        location,
        suggestions: Vec::new(),
    }
}

pub fn execute(rt: &Runtime, code: Code<'_>, options: &ProgramOptions) -> Outcome {
    let run = AssertUnwindSafe(|| settled(rt.program(code, options).run()));
    std::panic::catch_unwind(run).unwrap_or_else(|_| internal_error())
}

/// Compiles on the caller's thread when the program's syntax is shallow enough to compile within the run's stack
/// budget, whatever its length; a deeper one compiles on a thread with the stack its nesting needs. Running needs no
/// more native stack for deep syntax, so only compiling moves. On `wasm32`, where spawning a helper thread is
/// unsupported, programs exceeding `RUN_STACK_BUDGET` return an error instead of attempting to spawn or overflowing
/// the wasm stack.
/// Minimum free native stack required to compile inline when nested inside a running VM.
#[cfg(feature = "compiler")]
const COMPILE_NESTED_BASE: usize = 64 << 10;

pub fn compile(
    code: &str,
    typescript: bool,
    atoms: &mut Strings,
    max_source_bytes: usize,
) -> Result<Program, CompileError> {
    compile_with_budget(
        code,
        typescript,
        atoms,
        max_source_bytes,
        RUN_STACK_BUDGET,
        false,
    )
}

/// Runs `work` with enough native stack to parse and walk `code` under `budget`: inline when
/// [`nesting::bound`] fits within `budget`, else on a scoped helper thread sized to what the nesting
/// needs. Refuses inputs nested past [`MAX_COMPILE_LEVELS`] unparsed.
#[cfg(feature = "compiler")]
pub(crate) fn run_with_compile_stack<T: Send>(
    code: &str,
    typescript: bool,
    budget: usize,
    work: impl FnOnce() -> T + Send,
) -> Result<T, CompileError> {
    let headroom = if budget < RUN_STACK_BUDGET {
        COMPILE_NESTED_BASE
    } else {
        0
    };
    let inline_budget = budget.saturating_sub(headroom);
    // A program nests no deeper than it has bytes, so a short one needs no scan to know it fits.
    let fits = |levels: usize| levels.saturating_mul(COMPILE_STACK_PER_LEVEL) <= inline_budget;
    let need = match fits(code.len()) {
        true => 0,
        false => nesting::bound(code, typescript).saturating_mul(COMPILE_STACK_PER_LEVEL),
    };
    if budget >= headroom && need <= inline_budget {
        return Ok(work());
    }
    if need > MAX_COMPILE_LEVELS.saturating_mul(COMPILE_STACK_PER_LEVEL) {
        return Err(CompileError {
            kind: DiagnosticKind::ParseError,
            message: "SyntaxError: Program is nested too deeply to compile.".into(),
            offset: None,
        });
    }
    #[cfg(target_arch = "wasm32")]
    {
        Err(CompileError {
            kind: DiagnosticKind::ExecutionFailure,
            message: "The program is nested too deeply to compile: no thread with enough stack."
                .into(),
            offset: None,
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let stack_size = need.max(RUN_STACK_BUDGET).saturating_add(THREAD_STACK_BASE);
        std::thread::scope(|s| {
            std::thread::Builder::new()
                .stack_size(stack_size)
                .spawn_scoped(s, work)
                .map_err(|_| CompileError {
                    kind: DiagnosticKind::ExecutionFailure,
                    message:
                        "The program is nested too deeply to compile: no thread with enough stack."
                            .into(),
                    offset: None,
                })
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
        })
    }
}

#[cfg(feature = "compiler")]
fn compile_with_budget(
    code: &str,
    typescript: bool,
    atoms: &mut Strings,
    max_source_bytes: usize,
    budget: usize,
    sync_module: bool,
) -> Result<Program, CompileError> {
    if code.len() > max_source_bytes {
        return Err(CompileError {
            kind: DiagnosticKind::ParseError,
            message: format!("Program is larger than {max_source_bytes} bytes."),
            offset: None,
        });
    }
    let run_compile = |code: &str, atoms: &mut Strings| {
        if sync_module {
            compiler::compile_module(code, typescript, atoms)
        } else {
            compiler::compile(code, typescript, atoms)
        }
    };
    run_with_compile_stack(code, typescript, budget, || run_compile(code, atoms))?
}

#[cfg(not(feature = "compiler"))]
fn compile_with_budget(
    _code: &str,
    _typescript: bool,
    _atoms: &mut Strings,
    _max_source_bytes: usize,
    _budget: usize,
    _sync_module: bool,
) -> Result<Program, CompileError> {
    Err(CompileError {
        kind: DiagnosticKind::ParseError,
        message: "runtime JS compilation is disabled (compiled without `compiler` feature)".into(),
        offset: None,
    })
}

/// The outcome of a run, or for an interrupted one, an `ExecutionFailure` that says so.
fn settled(run: Result<Outcome, crate::Interrupted>) -> Outcome {
    run.unwrap_or_else(|i| failed(diagnostic(DiagnosticKind::ExecutionFailure, i.to_string())))
}

/// A defect in the interpreter, reported instead of unwinding into the host.
fn internal_error() -> Outcome {
    failed(internal_diagnostic())
}

/// The diagnostic a defect in the interpreter reports, instead of unwinding into the host.
pub(crate) fn internal_diagnostic() -> Diagnostic {
    Diagnostic {
        kind: DiagnosticKind::ExecutionFailure,
        message: "Internal interpreter error.".into(),
        location: None,
        suggestions: Vec::new(),
    }
}

pub(crate) fn failed(error: Diagnostic) -> Outcome {
    Outcome {
        result: Err(error),
        warnings: Vec::new(),
        logs: Vec::new(),
        truncated: false,
        metadata: Data::Null,
    }
}

/// Builds a run's VM from the runtime's boot image: the state its boot modules left, the program's own tables
/// appended after them. Returns its entry prototype's index and where its global slots start.
pub(crate) fn init_boot_vm(
    host: RunHost,
    limits: Limits,
    boot: &Arc<crate::extension::BootImage>,
    program: &crate::bytecode::Program,
    program_atoms: &Strings,
) -> Result<(Vm, usize, usize), &'static str> {
    let mut vm = Vm::from_boot(host, limits, boot);
    vm.start_cpu_meter();
    vm.ensure_program_atoms(program, program_atoms);
    // The boot image's own globals and the program's, each defined once: the boot image's atoms are this VM's.
    let mut seen: FxHashSet<String> = FxHashSet::default();
    for &a in &boot.global_names {
        let name = vm.atoms.text(a).to_owned();
        if seen.insert(name.clone()) {
            host::define_host_global_by_name(&mut vm, &name);
        }
    }
    for &a in &program.globals {
        let name = program_atoms.atom_text(a).to_owned();
        if seen.insert(name.clone()) {
            host::define_host_global_by_name(&mut vm, &name);
        }
    }
    vm.sync_boot_globals(boot.globals.len());
    let (entry_proto, global_base) = vm.append_program_after_boot(program, program_atoms)?;
    if_labels! {
        vm.classify_natives(None);
    }
    Ok((vm, entry_proto, global_base))
}

/// Compiles a program and sets up its run, or the outcome when it does not compile.
pub fn start(
    rt: &Runtime,
    code: Code<'_>,
    options: &ProgramOptions,
) -> Result<Box<Running>, Box<Outcome>> {
    let (code, mut program, atoms, typescript, line_offset) = match code {
        Code::Compiled(c) => (
            c.0.code.clone(),
            c.0.program.clone(),
            c.0.atoms.clone(),
            c.0.typescript,
            c.0.line_offset,
        ),
        Code::Source(code) => {
            let mut atoms = Strings::fresh();
            let budget = rt.setup().compile_stack_bytes;
            match compile_with_budget(
                code,
                options.typescript,
                &mut atoms,
                rt.setup().limits.source_limit(),
                budget,
                false,
            ) {
                Ok(p) => (Arc::from(code), p, atoms, options.typescript, 0),
                Err(e) => {
                    return Err(Box::new(failed(compile_diagnostic(code, None, 0, e))));
                }
            }
        }
    };
    let setup = rt.setup();
    let run = Run::new(options.run_id.clone(), Data::Null);
    let globals = setup.globals_for(&run);
    if let Some(boot) = setup.boot_image() {
        let boot = match boot {
            Ok(boot) => boot,
            Err(d) => return Err(Box::new(failed(d))),
        };
        let mut host = RunHost::new(globals, setup.modules.clone(), setup.translate, run);
        host.set_providers(setup.clock.clone(), setup.random.clone());
        #[cfg(feature = "labels")]
        host.set_labels(setup.labels.clone(), setup.derivations.clone());
        host.set_extra(setup.scope_ids.clone(), Some(boot.clone()));
        let (mut vm, entry_proto, global_base) =
            match init_boot_vm(host, setup.limits, &boot, &program, &atoms) {
                Ok(made) => made,
                Err(m) => {
                    return Err(Box::new(failed(diagnostic(
                        DiagnosticKind::ExecutionFailure,
                        m.into(),
                    ))));
                }
            };
        vm.snapshot_base = crate::snapshot::Base::of(&vm);
        vm.start_heap_meter(false, setup.measure_heap);
        for (k, v) in &options.bindings {
            // Host globals of the same name win, as in the reference.
            if k.as_str().is_some_and(|k| host::has_host_global(&vm, k)) {
                continue;
            }
            let val = convert::from_data(&mut vm, v);
            let a = vm.atoms.intern(&k.to_run_text());
            vm.global_map.insert(a, val);
        }
        vm.resolve_global_slots(global_base);
        vm.line_offset = line_offset;
        vm.code = code.clone();
        vm.program = setup.program_lines.map(|lines| program_range(&code, lines));
        vm.locale = setup.locale.clone();
        return Ok(Box::new(Running::new_with_entry(
            vm,
            code,
            entry_proto,
            typescript,
        )));
    }
    let mut host = RunHost::new(globals, setup.modules.clone(), setup.translate, run);
    host.set_providers(setup.clock.clone(), setup.random.clone());
    #[cfg(feature = "labels")]
    host.set_labels(setup.labels.clone(), setup.derivations.clone());
    host.set_extra(setup.scope_ids.clone(), None);
    let mut vm = Vm::new(host, setup.limits, atoms);
    vm.start_cpu_meter();
    vm.setup();
    crate::builtins::ensure_program(&mut vm, &program);
    host::install(&mut vm, &program.globals);
    if_labels! {
        vm.classify_natives(None);
    }
    vm.load_bigints(&mut program);
    vm.snapshot_base = crate::snapshot::Base::of(&vm);
    vm.start_heap_meter(false, setup.measure_heap);
    for (k, v) in &options.bindings {
        // Host globals of the same name win, as in the reference.
        if k.as_str().is_some_and(|k| host::has_host_global(&vm, k)) {
            continue;
        }
        let val = convert::from_data(&mut vm, v);
        let a = vm.atoms.intern(&k.to_run_text());
        vm.global_map.insert(a, val);
    }
    vm.line_offset = line_offset;
    vm.code = code.clone();
    vm.program = setup.program_lines.map(|lines| program_range(&code, lines));
    vm.locale = setup.locale.clone();
    vm.load(program);
    Ok(Box::new(Running::new(vm, code, typescript)))
}

/// A fresh run for a saved program: compiled and set up with the saved limits and no bindings, ready to be filled in.
pub struct Resumed {
    pub running: Box<Running>,
    pub bytecode: String,
}

pub fn start_for_resume(
    rt: &Runtime,
    restored: crate::snapshot::Restored,
) -> Result<Resumed, crate::snapshot::SnapshotError> {
    let typescript = restored.typescript;
    let line_offset = restored.line_offset;
    let code = restored.code;
    let mut atoms = Strings::fresh();
    // The run that saved the state accepted its source: it compiles again whatever its size.
    let budget = rt.setup().compile_stack_bytes;
    let mut program = compile_with_budget(&code, typescript, &mut atoms, code.len(), budget, false)
        .map_err(|_| {
            crate::snapshot::SnapshotError::new(
                "Source main does not compile in this build, so it can't resume.",
            )
        })?;
    let bytecode = crate::snapshot::bytecode_hash(&program);
    let setup = rt.setup();
    let boot = match setup.boot_image() {
        Some(Ok(boot)) => Some(boot),
        Some(Err(d)) => {
            return Err(crate::snapshot::SnapshotError::new(format!(
                "Boot module failed: {}",
                d.message
            )));
        }
        None => None,
    };
    let run = Run::new(restored.run_id, restored.metadata);
    let globals = setup.globals_for(&run);
    if crate::snapshot::hosts_id_with(
        &globals,
        &setup.scope_ids,
        boot.as_deref().map(|boot| boot.digest.as_str()),
    ) != restored.hosts
    {
        return Err(crate::snapshot::SnapshotError::new(
            "This state was saved by a runtime with other host globals; resume it with the same ones.",
        ));
    }
    if let Some(boot) = boot {
        let mut host = RunHost::new(globals, setup.modules.clone(), setup.translate, run);
        host.set_providers(setup.clock.clone(), setup.random.clone());
        #[cfg(feature = "labels")]
        host.set_labels(setup.labels.clone(), setup.derivations.clone());
        host.set_extra(setup.scope_ids.clone(), Some(boot.clone()));
        let (mut vm, entry_proto, _) = init_boot_vm(
            host,
            crate::Limits {
                names: setup.limits.names,
                ..restored.limits
            },
            &boot,
            &program,
            &atoms,
        )
        .map_err(crate::snapshot::SnapshotError::new)?;
        // A run with a step budget goes on from the steps it had taken, so a suspend doesn't hand it a fresh one.
        vm.host.meter.steps = restored.steps;
        vm.rebudget();
        vm.snapshot_base = crate::snapshot::Base::of(&vm);
        vm.start_heap_meter(true, setup.measure_heap);
        let code: Arc<str> = Arc::from(code);
        vm.line_offset = line_offset;
        vm.code = code.clone();
        vm.program = setup.program_lines.map(|lines| program_range(&code, lines));
        vm.locale = setup.locale.clone();
        return Ok(Resumed {
            running: Box::new(Running::new_with_entry(vm, code, entry_proto, typescript)),
            bytecode,
        });
    }
    let mut host = RunHost::new(globals, setup.modules.clone(), setup.translate, run);
    host.set_providers(setup.clock.clone(), setup.random.clone());
    #[cfg(feature = "labels")]
    host.set_labels(setup.labels.clone(), setup.derivations.clone());
    host.set_extra(setup.scope_ids.clone(), None);
    let mut vm = Vm::new(
        host,
        crate::Limits {
            names: setup.limits.names,
            ..restored.limits
        },
        atoms,
    );
    // A run with a step budget goes on from the steps it had taken, so a suspend doesn't hand it a fresh one.
    vm.host.meter.steps = restored.steps;
    vm.rebudget();
    vm.start_cpu_meter();
    vm.setup();
    crate::builtins::ensure_program(&mut vm, &program);
    host::install(&mut vm, &program.globals);
    if_labels! {
        vm.classify_natives(None);
    }
    vm.load_bigints(&mut program);
    vm.snapshot_base = crate::snapshot::Base::of(&vm);
    vm.start_heap_meter(true, setup.measure_heap);
    let code: Arc<str> = Arc::from(code);
    vm.line_offset = line_offset;
    vm.code = code.clone();
    vm.program = setup.program_lines.map(|lines| program_range(&code, lines));
    vm.locale = setup.locale.clone();
    vm.load(program);
    Ok(Resumed {
        running: Box::new(Running::new(vm, code, typescript)),
        bytecode,
    })
}

/// The outcome reported for an interrupted run, to a suspend that asks after it.
pub fn failed_interrupted() -> Outcome {
    failed(diagnostic(
        DiagnosticKind::ExecutionFailure,
        crate::Interrupted.to_string(),
    ))
}

/// What `Program::run` reports for a run a suspender stopped.
pub fn failed_suspended() -> Outcome {
    failed(diagnostic(
        DiagnosticKind::ExecutionFailure,
        "The run was suspended; run it with run_resumable to get its state.".into(),
    ))
}

/// Runs the program's body to its first suspension.
pub fn call_main(vm: &mut Vm, entry: usize) {
    let proto = vm.protos[entry].clone();
    let fp = vm.realm.function_proto;
    let main = Value::Obj(vm.alloc(Obj::new(
        Some(fp),
        Kind::Closure(Box::new(Closure {
            proto,
            upvals: vm.no_upvals.clone(),
            this: Slot::UNDEF,
            home: Slot::UNDEF,
            fields: Slot::UNDEF,
        })),
    )));
    vm.resumable_run = true;
    vm.start_handover_fuel();
    let r = vm.call(&main, Value::Undef, &[]);
    vm.resumable_run = false;
    if let Err(e) = r
        && vm.outcome.is_none()
    {
        vm.outcome = Some(Err(e));
    }
}

/// The outcome of a run that ended: host work it left running is interrupted, then the result is copied out.
pub fn finish(r: Running) -> Outcome {
    let Running { mut vm, code, .. } = r;
    vm.host.tasks.clear();
    outcome(&mut vm, &code)
}

/// The outcome of the run's program, or of a session's call, copied out of the VM: its result, warnings and logs.
pub fn outcome(vm: &mut Vm, code: &str) -> Outcome {
    outcome_for(vm, code, true)
}

/// Like [`outcome`], optionally skipping `Limits::max_result_bytes` (used for synthetic `Session::start` /
/// `LiveSession::start` initialization whose outcome is always `Value::Undef` / `"null"`).
pub(crate) fn outcome_for(vm: &mut Vm, code: &str, enforce_result_limit: bool) -> Outcome {
    if vm.outcome.is_some() {
        vm.heap_final();
    }
    let result = match (vm.fatal.clone(), vm.outcome.take()) {
        (Some((kind, message)), _) => Err(fatal_diagnostic(vm, code, kind, message)),
        (None, Some(Ok(v))) => match vm.result_data.take() {
            Some(d) => Ok(d),
            None => match convert::to_data(vm, &v) {
                Ok(d) => Ok(d),
                Err(e) => Err(diagnose(vm, &e, code)),
            },
        },
        (None, Some(Err(e))) => Err(diagnose_uncaught(vm, &e, code, "")),
        (None, None) => Err(diagnostic(
            DiagnosticKind::ExecutionFailure,
            "The program did not finish.".into(),
        )),
    };
    let result = match (vm.fatal.clone(), result) {
        (Some((kind, message)), Ok(_)) => Err(fatal_diagnostic(vm, code, kind, message)),
        (_, r) => r,
    };
    // A result that held labeled values crosses as data without them once the hook allows it (`label_vm.rs`).
    #[cfg(feature = "labels")]
    let result = match result {
        Ok(d) if vm.labels.is_some() => match vm.result_crossing() {
            Ok(()) => Ok(d),
            Err(e) => Err(diagnose(vm, &e, code)),
        },
        r => {
            vm.take_crossed();
            r
        }
    };
    let result = match (result, vm.limits.max_result_bytes) {
        (Ok(d), Some(limit)) if enforce_result_limit => {
            let bytes = d.to_json_string().len();
            if bytes > limit {
                let setting = vm
                    .limits
                    .names
                    .max_result_bytes()
                    .unwrap_or("Limits::max_result_bytes");
                Err(diagnostic(
                    DiagnosticKind::ResultLimitExceeded,
                    format!(
                        "The result is {bytes} bytes of JSON, over its limit of {limit} bytes; raise {setting}."
                    ),
                ))
            } else {
                Ok(d)
            }
        }
        (r, _) => r,
    };
    let warnings = if result.is_ok() {
        warnings(vm, code)
    } else {
        Vec::new()
    };
    // The hook ended the run (`Verdict::Abort`), here or before: that is its outcome, where the decision was.
    #[cfg(feature = "labels")]
    let (result, warnings) = match vm.take_label_abort() {
        Some(d) => (Err(d), Vec::new()),
        None => (result, warnings),
    };
    let (logged, dropped) = vm.take_logs();
    let logs = logged
        .iter()
        .map(|l| HostString::from_run_text(l))
        .collect();
    let metadata = vm.host.run.metadata();
    bound_output(
        Outcome {
            result,
            warnings,
            logs,
            truncated: false,
            metadata,
        },
        vm.limits.max_output_bytes,
        vm.limits.max_result_bytes.is_some(),
        dropped,
    )
}

/// Rejections nothing handled, in promise creation order, once completed host calls have settled their promises.
fn warnings(vm: &mut Vm, code: &str) -> Vec<Diagnostic> {
    while let Some((p, s)) = vm.inbox.pop_front() {
        if !matches!(s, host::Settlement::Interrupted) {
            host::settle(vm, p, s);
        }
    }
    let mut unhandled = std::mem::take(&mut vm.host.unhandled);
    unhandled.sort_by_key(|(p, _)| *p);
    unhandled
        .into_iter()
        .map(|(p, reason)| {
            // Where its reason was thrown, as the promise keeps it.
            vm.thrown = match &vm.heap[p as usize].kind {
                Kind::Promise(d) => d.thrown.as_ref().map(|t| Box::new((reason, (**t).clone()))),
                _ => None,
            };
            diagnose_uncaught(
                vm,
                &reason,
                code,
                "Unhandled rejection from an un-awaited promise: ",
            )
        })
        .collect()
}

/// The diagnostic for a value the run didn't catch, its message after `prefix`: with labels on, once the hook allows
/// what it is made from to reach the host (`Vm::diagnose_crossing`).
fn diagnose_uncaught(vm: &mut Vm, e: &Value, code: &str, prefix: &str) -> Diagnostic {
    #[cfg(feature = "labels")]
    if vm.labels.is_some() {
        return vm.diagnose_crossing(e, |vm, e| diagnose_with(vm, e, code, prefix));
    }
    diagnose_with(vm, e, code, prefix)
}

/// The JSON text a diagnostic crosses the reference's boundary as, for the output budget.
fn diagnostic_json(d: &Diagnostic) -> String {
    let mut fields = vec![
        (HostString::from("kind"), Data::String(d.kind.name().into())),
        (HostString::from("message"), Data::String(d.message.clone())),
    ];
    if let Some((line, column)) = d.location {
        fields.push((
            "location".into(),
            Data::from(serde_json::json!({ "line": line, "column": column })),
        ));
    }
    if !d.suggestions.is_empty() {
        fields.push((
            "suggestions".into(),
            Data::Array(d.suggestions.iter().cloned().map(Data::String).collect()),
        ));
    }
    Data::Object(fields).to_json_string()
}

/// The diagnostic for the run's fatal stop: a limit stop is located at the site it was raised at.
pub(crate) fn fatal_diagnostic(
    vm: &Vm,
    code: &str,
    kind: DiagnosticKind,
    message: String,
) -> Diagnostic {
    let mut d = diagnostic(kind, message);
    d.location = vm.fatal_site.map(|site| {
        let (src_code, line_offset) = if site.source() == 0 {
            (code, vm.line_offset)
        } else {
            let (_, src_code, line_offset) = vm.source_info(site.source());
            (src_code, line_offset)
        };
        line_col_with_offset(src_code, site.offset(), line_offset)
    });
    d
}

/// A diagnostic whose message is a run's text (see `strings`), which keeps unpaired surrogates.
pub(crate) fn diagnostic(kind: DiagnosticKind, message: String) -> Diagnostic {
    Diagnostic {
        kind,
        message: HostString::from_run_text(&message),
        location: None,
        suggestions: Vec::new(),
    }
}

/// The diagnostic for an uncaught value.
pub(crate) fn diagnose(vm: &mut Vm, e: &Value, code: &str) -> Diagnostic {
    diagnose_uncaught(vm, e, code, "")
}

/// The diagnostic for an uncaught value, as `diagnose` makes it but without asking about its labels.
#[cfg(feature = "labels")]
pub(crate) fn diagnose_plain(vm: &mut Vm, e: &Value, code: &str) -> Diagnostic {
    diagnose_with(vm, e, code, "")
}

/// The diagnostic for an uncaught value, its message after `prefix`.
fn diagnose_with(vm: &mut Vm, e: &Value, code: &str, prefix: &str) -> Diagnostic {
    let (kind, message, location, suggestions) = diagnose_text(vm, e, code);
    Diagnostic {
        kind,
        message: HostString::from_run_text(&format!("{prefix}{message}")),
        location,
        suggestions,
    }
}

/// An uncaught value's kind, message as a run's text, location and suggestions.
type Diagnosed = (DiagnosticKind, String, Option<(u32, u32)>, Vec<HostString>);

/// The reference's `normalizeError`: the message is what Node prints for an uncaught error, `name: message` and the
/// program's stack where it was thrown, or for a value that is not an Error, `Uncaught <value>` and the stack of the
/// throw. The location is the stack's innermost frame.
fn diagnose_text(vm: &mut Vm, e: &Value, code: &str) -> Diagnosed {
    // Where the run first saw it thrown, when it is the value the run last threw.
    let thrown = match vm.thrown.as_deref() {
        Some((v, t)) if crate::stack::same_value(v, e) => t.clone(),
        _ => crate::object::Thrown::default(),
    };
    if let Value::Obj(id) = e
        && let Kind::Error(failure) = &vm.heap[*id as usize].kind
    {
        let id = *id;
        if let Some(f) = failure.clone() {
            let (file, src_code, line_offset) = if f.source == 0 {
                ("<program>", code, vm.line_offset)
            } else {
                vm.source_info(f.source)
            };
            let location = f
                .offset
                .map(|o| line_col_with_offset(src_code, o, line_offset));
            let trace = f
                .trace
                .clone()
                .unwrap_or_else(|| frame_line_for(file, location));
            let message = match f.kind {
                // A host's failure reads as an Error of its message, whatever its kind.
                _ if f.host && f.message.is_empty() => format!("Error{trace}"),
                _ if f.host => format!("Error: {}{trace}", f.message),
                DiagnosticKind::ExecutionFailure
                | DiagnosticKind::InvalidDataValue
                | DiagnosticKind::UnsupportedSyntax => {
                    let (name, _) = convert::error_parts(vm, id);
                    format!("{name}: {}{trace}", f.message)
                }
                _ => f.message.clone(),
            };
            let suggestions = vm.host.suggestions.get(&id).cloned().unwrap_or_default();
            return (f.kind, message, location, suggestions);
        }
        let sk = vm.names.stack;
        // Read as display reads it: its header formatted if not yet, a program getter not run.
        let pending = vm.heap[id as usize]
            .props
            .prop(sk, &vm.shapes)
            .is_some_and(|p| p.flags & crate::object::PENDING_STACK != 0);
        let stack = match pending {
            true => vm.fix_stack(id, sk),
            false => vm.peek(id, sk),
        };
        // A labeled one shows as its text, its labels met (`Vm::diagnose_crossing`).
        #[cfg(feature = "labels")]
        let stack = {
            let (inner, set) = vm.unlabel(&stack);
            if vm.in_label_mode() {
                vm.label_seen(set);
            }
            inner
        };
        let text = match stack {
            Value::Str(s) if !vm.text(s).is_empty() => vm.text(s).to_owned(),
            _ => convert::error_to_string(vm, id),
        };
        // A `stack` the program replaced with text naming no frame still says where the error was thrown.
        return match first_frame(&text, vm.module_sources()) {
            Some(location) => (DiagnosticKind::ExecutionFailure, text, location, Vec::new()),
            None => {
                let (file, src_code, line_offset) = if thrown.source == 0 {
                    ("<program>", code, vm.line_offset)
                } else {
                    vm.source_info(thrown.source)
                };
                let location = thrown
                    .offset
                    .map(|o| line_col_with_offset(src_code, o, line_offset));
                let message = format!("{text}{}", frame_line_for(file, location));
                (
                    DiagnosticKind::ExecutionFailure,
                    message,
                    location,
                    Vec::new(),
                )
            }
        };
    }
    // As the reference does, a thrown value's internals never show through a failure.
    let text = if convert::holds_runtime_reference(vm, e) {
        "a non-data value".to_owned()
    } else {
        let text = convert::format_value(vm, e);
        // Past the string limit the reference's failure is the RangeError its formatting threw.
        if convert::text_too_long(&text) {
            return (
                DiagnosticKind::ExecutionFailure,
                "RangeError: Invalid string length".to_owned(),
                None,
                Vec::new(),
            );
        }
        text
    };
    let (file, src_code, line_offset) = if thrown.source == 0 {
        ("<program>", code, vm.line_offset)
    } else {
        vm.source_info(thrown.source)
    };
    let location = thrown
        .offset
        .map(|o| line_col_with_offset(src_code, o, line_offset));
    let trace = thrown
        .trace
        .unwrap_or_else(|| frame_line_for(file, location));
    (
        DiagnosticKind::ExecutionFailure,
        format!("Uncaught {text}{trace}"),
        location,
        Vec::new(),
    )
}

/// The `    at <file>:line:col` line a location stands for; none without one.
fn frame_line_for(file: &str, location: Option<(u32, u32)>) -> String {
    match location {
        Some((line, col)) => format!("\n    at {file}:{line}:{col}"),
        None => String::new(),
    }
}

/// The first `stack` line of `text` naming a program or loaded module place,
/// `    at [name (]<file>:line:col[)]`: `Some` with its line and column when it names a real one,
/// `Some(None)` when its numbers name none, `None` when there is no such line.
fn first_frame(text: &str, modules: &[Arc<ModuleSource>]) -> Option<Option<(u32, u32)>> {
    fn match_file<'a>(rest: &'a str, file: &str) -> Option<(&'a str, &'a str)> {
        let after = if let Some(after) = rest.strip_prefix(file) {
            after
        } else {
            let at = rest.rfind(file)?;
            if at == 0 || !rest[..at].ends_with(" (") {
                return None;
            }
            &rest[at + file.len()..]
        };
        after.strip_prefix(':')?.split_once(':')
    }
    text.split(['\n', '\r', '\u{2028}', '\u{2029}'])
        .find_map(|line| {
            let rest = line.strip_prefix("    at ")?;
            let rest = rest.strip_suffix(')').unwrap_or(rest);
            let (l, c) = match_file(rest, "<program>")
                .or_else(|| modules.iter().find_map(|m| match_file(rest, &m.name)))?;
            let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
            if !digits(l) || !digits(c) {
                return None;
            }
            Some(match (l.parse::<u32>(), c.parse::<u32>()) {
                (Ok(l), Ok(c)) if l >= 1 && c >= 1 => Some((l, c)),
                _ => None,
            })
        })
}

/// The byte offsets `[start, end)` of 1-based lines `first` to `last` (inclusive) of `code`.
fn program_range(code: &str, (first, last): (u32, u32)) -> (u32, u32) {
    let start_of = |line: u32| -> usize {
        if line <= 1 {
            return 0;
        }
        code.match_indices('\n')
            .nth(line as usize - 2)
            .map_or(code.len(), |(i, _)| i + 1)
    };
    (
        start_of(first) as u32,
        start_of(last.saturating_add(1)) as u32,
    )
}

/// 1-based line and column (in UTF-16 units) of a byte offset.
pub(crate) fn line_col(code: &str, offset: u32) -> (u32, u32) {
    let offset = (offset as usize).min(code.len());
    let before = code.get(..offset).unwrap_or(code);
    let line = before.matches('\n').count() as u32 + 1;
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col = before[line_start..].encode_utf16().count() as u32 + 1;
    (line, col)
}

/// The source around a parse error at byte `offset`, as Babel shows it: the line before, the error's line and a caret
/// under its column, numbered as `line_col_with_offset` numbers them. A long line shows the 120 UTF-16 units around the
/// column, and the line before only when it starts at its start.
fn code_frame(code: &str, offset: u32, line_offset: u32) -> String {
    const WIDTH: usize = 120;
    let (raw, col) = line_col(code, offset);
    let line = raw.saturating_sub(line_offset).max(1);
    let text_of = |n: u32| -> Vec<u16> {
        let text = code.split('\n').nth(n as usize - 1).unwrap_or("");
        text.strip_suffix('\r')
            .unwrap_or(text)
            .encode_utf16()
            .collect()
    };
    let text = text_of(raw);
    let column = col as usize - 1;
    let (start, end) = match text.len() > WIDTH {
        true => {
            let from = column.saturating_sub(WIDTH / 2).min(text.len() - WIDTH);
            let to = from + WIDTH;
            (
                from + usize::from(is_low_surrogate(text[from])),
                to - usize::from(is_high_surrogate(text[to - 1])),
            )
        }
        false => (0, text.len()),
    };
    let mut shown = Vec::with_capacity(end - start + 2);
    if start > 0 {
        shown.push(ELLIPSIS);
    }
    shown.extend_from_slice(&text[start..end]);
    if end < text.len() {
        shown.push(ELLIPSIS);
    }
    let caret = (column + usize::from(start > 0))
        .saturating_sub(start)
        .min(shown.len());
    let padding: String = shown[..caret]
        .iter()
        .map(|&u| if u == u16::from(b'\t') { '\t' } else { ' ' })
        .collect();
    let width = line.to_string().len();
    let previous = match line > 1 && start == 0 {
        true => {
            let mut before = text_of(raw - 1);
            if before.len() > WIDTH {
                before.truncate(WIDTH - usize::from(is_high_surrogate(before[WIDTH - 1])));
                before.push(ELLIPSIS);
            }
            format!(
                "  {:>width$} | {}\n",
                line - 1,
                String::from_utf16_lossy(&before)
            )
        }
        false => String::new(),
    };
    format!(
        "\n\n{previous}> {line:>width$} | {}\n  {:width$} | {padding}^",
        String::from_utf16_lossy(&shown),
        ""
    )
}

const ELLIPSIS: u16 = 0x2026;

fn is_high_surrogate(unit: u16) -> bool {
    (0xd800..=0xdbff).contains(&unit)
}

fn is_low_surrogate(unit: u16) -> bool {
    (0xdc00..=0xdfff).contains(&unit)
}

/// `line_col` with the wrapper lines a lowered source was prepended with removed from the line.
pub(crate) fn line_col_with_offset(code: &str, offset: u32, line_offset: u32) -> (u32, u32) {
    let (line, col) = line_col(code, offset);
    (line.saturating_sub(line_offset).max(1), col)
}

/// Keeps the result and logs within `max_output_bytes`, the way the reference does. `dropped` counts the log
/// lines the VM no longer kept once they passed the limit, so the report still names how many there were. With
/// `max_result_bytes` the result is held to that alone, whole or not at all, and the logs have `max_output_bytes`.
fn bound_output(
    mut outcome: Outcome,
    max: Option<usize>,
    separate_result: bool,
    dropped: usize,
) -> Outcome {
    let Some(max) = max else { return outcome };
    let mut value_bytes = 0;
    if !separate_result && let Ok(v) = &outcome.result {
        let text = v.to_json_string();
        value_bytes = text.len();
        if value_bytes > max {
            let mut cut = max;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            outcome.result = Ok(Data::String(HostString::from(format!(
                "{} [result truncated: {value_bytes} bytes exceeds the {max}-byte output limit; return a smaller value]",
                &text[..cut]
            ))));
            outcome.truncated = true;
        }
    }
    // Warnings have a budget of their own, so result data cannot starve them.
    let mut used = 0;
    let fit = outcome
        .warnings
        .iter()
        .take_while(|w| {
            used += diagnostic_json(w).len() + 1;
            used <= max
        })
        .count();
    if fit < outcome.warnings.len() {
        let omitted = outcome.warnings.len() - fit;
        outcome.warnings.truncate(fit);
        outcome.warnings.push(diagnostic(
            DiagnosticKind::Truncated,
            format!("{omitted} additional warnings omitted by the output limit."),
        ));
        outcome.truncated = true;
    }
    let budget = max.saturating_sub(value_bytes.min(max));
    let mut used = 0;
    let mut kept = 0;
    for line in &outcome.logs {
        // As UTF-8, an unpaired surrogate takes U+FFFD's three bytes.
        used += line.to_string_lossy().len() + 1;
        if used > budget {
            break;
        }
        kept += 1;
    }
    let total = outcome.logs.len() + dropped;
    if kept < total {
        outcome.logs.truncate(kept);
        outcome
            .logs
            .push(format!("[logs truncated: showing {kept} of {total} lines]").into());
        outcome.truncated = true;
    }
    outcome
}

// Compiled programs and modules are immutable and shared across threads.
const _: () = {
    const fn shared<T: Send + Sync>() {}
    shared::<Compiled>();
    shared::<CompiledModule>();
};
