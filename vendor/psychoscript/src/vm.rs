//! The stack machine: frames, calls, exceptions, suspension and the run loop.

use crate::time::Instant;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use rustc_hash::FxHashMap;

use crate::accessors::Read;
use crate::bytecode::{
    Arith, Capture, DELEGATE_ASYNC, DELEGATE_NO_ARG, FuncProto, Op, Program, TemplateSite,
};
use crate::conversion::code;
use crate::object::*;
use crate::strings::{StrId, Strings};
use crate::value::{Id, Slot, Value};
use crate::{DiagnosticKind, Limits};

pub type Res = Result<Value, Value>;

pub use crate::collector::Heap;

pub type NativeFn = fn(&mut Vm, Value, &[Value], Id) -> Res;

pub const MAX_DEPTH: usize = 10_000;
/// Maximum retired [`Frame`] boxes retained in `Vm::spare_frames` for fast call reuse.
pub(crate) const MAX_SPARE_FRAMES: usize = 256;
/// [`Limits::max_objects`](crate::Limits::max_objects)'s default.
pub const DEFAULT_MAX_OBJECTS: usize = 2_000_000;
/// [`Limits::max_strings`](crate::Limits::max_strings)'s default.
pub const DEFAULT_MAX_STRINGS: usize = 4_000_000;
/// The most [`Limits::max_objects`](crate::Limits::max_objects), [`Limits::max_strings`](crate::Limits::max_strings) and
/// [`Limits::max_array_length`](crate::Limits::max_array_length) may be: objects and strings are named by `u32` ids,
/// with `u32::MAX` reserved for sentinel values (`NO_PROTO`, `NO_ATOM`, `NO_GROW`, `NO_WTF`) and headroom for
/// intra-fuel-batch allocations before a fatal stop takes effect.
pub const LIMIT_CEILING: usize = u32::MAX as usize - 65_536;
pub(crate) const MAX_NATIVE_DEPTH: usize = 400;
pub(crate) const FUEL: i32 = 20_000;
/// The reference's fuel: it starts the host calls a program queued whenever this runs out, so streaming responses
/// count it the same way. A loop back-edge, a function call or a job costs one, a call of a native function fifty.
pub(crate) const HANDOVER_FUEL: i32 = 10_000;
pub(crate) const NATIVE_FUEL: i32 = 50;
/// Tag bit in `FuncProto::ic` words indicating the cached slot index targets the receiver's
/// immediate prototype rather than the receiver's own properties.
const PROTO_HINT_BIT: u32 = 0x8000_0000;
const HINT_MASK: u32 = 0x7fff_ffff;

enum ElemOffRead {
    Value(Value),
    Getter(Value, Value),
    Conv {
        code: u8,
        o: Value,
        k: Value,
        off: u32,
    },
}

enum ElemOffPrep {
    Ready(Value, Value),
    Conv { o: Value, k: Value, off: u32 },
}

enum ElemOffWrite {
    Done,
    Setter(Value, Value, Value),
    Conv {
        o: Value,
        k: Value,
        v: Value,
        off: u32,
    },
}

#[derive(Clone, Copy)]
pub struct Handler {
    pub(crate) pc: u32,
    pub(crate) sp: u32,
}

#[derive(Clone, Copy, PartialEq)]
pub enum FrameKind {
    Normal,
    Async(u32),
    Generator(Id, Resume),
    /// A built-in that calls back into the program (see `native.rs`), by its step function, and for a family's op
    /// (`NativeOp::Arrays`, ...) which of the family's steps.
    Native(crate::native::NativeOp, u16),
}

/// How a generator resumed from bytecode hands its yields and its completion back to the frame below it. A
/// generator resumed from native code (`is_base`) returns an `Exit` from `run` instead.
#[derive(Clone, Copy, PartialEq)]
pub enum Resume {
    /// To the iteration instruction the resumer stopped at: `IterNext` or `IterStep`.
    Iter,
    /// To a `DelegateCall`: the value, skipping the `DelegateResult` after it unless done.
    Delegate,
    /// Appends each yielded value to this array and keeps running, for spread and rest elements.
    Collect(Id),
    /// As an iterator result object, for a direct `next()` call.
    Result,
    /// To the native frame that resumed it (see `native.rs`): a yielded value as a call's result, the completion as
    /// `Input::Finished`.
    Native,
}

pub struct Frame {
    pub func: Arc<FuncProto>,
    pub pc: usize,
    pub base: usize,
    pub upvals: Arc<[u32]>,
    /// Where this frame's exception handlers start in `Vm::handlers`.
    pub hbase: u32,
    /// Arguments beyond the declared parameters, kept for rest parameters and `arguments`.
    pub extra: Box<[Value]>,
    pub argc: u32,
    pub kind: FrameKind,
    pub is_base: bool,
    /// Where a generator's frame last yielded, or `NO_YIELD` before its first `yield`.
    pub yield_pc: u32,
    /// The frames that count toward the call-stack limit up to this one, itself included: see `program_depth`. Set
    /// when the frame is pushed (`push_frame`).
    pub depth: u32,
}

pub const NO_YIELD: u32 = u32::MAX;

/// A `SavedFrame::splits` entry first: the parked frames start with an async generator's, run on its own stack.
const GENERATOR_FIRST: u32 = u32::MAX;

/// Generator request kinds, as `DelegateCall` and async generator queues number them.
pub const REQ_NEXT: u8 = 0;
pub const REQ_THROW: u8 = 1;
pub const REQ_RETURN: u8 = 2;

/// A suspended frame and its stack segment. The box is kept while the frame runs, so suspending again allocates
/// nothing.
pub struct SavedFrame {
    pub frame: Option<Box<Frame>>,
    pub stack: Vec<Slot>,
    pub handlers: Vec<Handler>,
    pub started: bool,
    /// The frames above `frame` that wait with it, a host call's wait parked them (see `Vm::park_frames`): their `base`
    /// and `hbase` are relative to `frame`'s.
    // Boxed as the job stack holds them, so parking and restoring move the boxes instead of copying frames.
    #[allow(clippy::vec_box)]
    pub above: Vec<Box<Frame>>,
    /// For each generator frame among `above` (by its index there), where in `stack` that generator's own stack
    /// starts: a running generator runs on its own stack, so the frames a wait parked across one are kept as one
    /// segment and split again when they are restored (see `park_frames`).
    pub splits: Vec<(u32, u32)>,
}

/// How `run` left its base frame. The value is packed: returning a two-word `Value` through memory stalls the
/// reload on store forwarding, measurably on short callbacks.
pub enum Exit {
    Return(Slot),
    Yield(Slot),
    /// A suspend stopped the run at a loop back-edge; its frames stay on the job stack, so it can be saved there and
    /// continued later.
    Suspend,
}

pub struct Coroutine {
    pub saved: Option<Box<SavedFrame>>,
    pub promise: Option<Id>,
}

pub enum Reaction {
    Then {
        on_ful: Slot,
        on_rej: Slot,
        derived: Id,
    },
    Await(u32),
    /// Settle the target the same way, if it is still pending.
    Resolve(Id),
    Comb {
        comb: Id,
        index: u32,
    },
    Finally {
        cleanup: Slot,
        derived: Id,
    },
    Restore {
        derived: Id,
        value: Slot,
        ok: bool,
    },
    Program,
    /// Resume the crossing to the host (`cross`) that awaited.
    Cross(Id),
    /// Resume the async generator suspended at an `await`.
    AwaitGen(Id),
    /// Answer an async generator's `return` request with how its value settled.
    GenReturn(Id),
    /// An async-from-sync step: answer `made` with an iterator result of the value; on a rejection, close `close`.
    FromSync {
        made: Id,
        done: bool,
        close: Option<Id>,
    },
    /// Settle the target the same way, if it is still pending, the value or reason with the labels of `set`: a
    /// labeled promise or thenable's (`Vm::resolve_labeled`).
    #[cfg(feature = "labels")]
    Relabel {
        target: Id,
        set: u32,
    },
}

const _: () = assert!(std::mem::size_of::<Reaction>() <= 24);

pub enum Job {
    /// A reaction to a settled promise, with where a rejection's reason was thrown.
    Reaction {
        reaction: Reaction,
        value: Slot,
        thrown: Option<Box<crate::object::Thrown>>,
        ok: bool,
    },
    Thenable {
        promise: Id,
        thenable: Slot,
        then: Slot,
    },
}

const _: () = assert!(std::mem::size_of::<Job>() <= 48);

#[derive(Clone)]
pub struct Names {
    pub length: Atom,
    pub name: Atom,
    pub prototype: Atom,
    pub constructor: Atom,
    pub message: Atom,
    pub next: Atom,
    pub done: Atom,
    pub value: Atom,
    pub then: Atom,
    pub to_string: Atom,
    pub value_of: Atom,
    pub to_json: Atom,
    pub size: Atom,
    pub return_: Atom,
    pub cause: Atom,
    pub stack: Atom,
    pub status: Atom,
    pub reason: Atom,
    pub errors: Atom,
    pub byte_length: Atom,
    pub byte_offset: Atom,
    pub buffer: Atom,
}

#[derive(Clone, Default)]
pub struct Realm {
    pub object_proto: Id,
    pub function_proto: Id,
    pub array_proto: Id,
    pub string_proto: Id,
    pub number_proto: Id,
    pub boolean_proto: Id,
    pub symbol_proto: Id,
    pub error_proto: Id,
    pub type_error_proto: Id,
    pub range_error_proto: Id,
    pub syntax_error_proto: Id,
    pub reference_error_proto: Id,
    pub aggregate_error_proto: Id,
    pub promise_proto: Id,
    pub promise_then: Id,
    pub map_proto: Id,
    pub set_proto: Id,
    pub generator_proto: Id,
    /// Every arguments object's own `[Symbol.iterator]` (the reference's prelude `argumentsValues`).
    pub arguments_values: Id,
    pub async_generator_proto: Id,
    /// What generator, async and async generator functions inherit from, below `Function.prototype`.
    pub generator_function_proto: Id,
    pub async_function_proto: Id,
    pub async_generator_function_proto: Id,
    pub async_from_sync_proto: Id,
    /// The built-in `next` of generators, which calls from bytecode resume without a nested run.
    pub generator_next: Id,
    pub iter_proto: Id,
    pub std: crate::builtins::StdProtos,
}

pub struct Vm {
    pub heap: Heap,
    pub cells: Vec<Slot>,
    pub atoms: Strings,
    pub stack: Vec<Slot>,
    /// Boxed, so suspending and resuming a generator moves a pointer rather than the frame; measured faster for
    /// calls too, since pushing a recycled frame copies one word.
    #[allow(clippy::vec_box)]
    pub frames: Vec<Box<Frame>>,
    #[allow(clippy::vec_box)]
    pub(crate) spare_frames: Vec<Box<Frame>>,
    /// The exception handlers of all frames, innermost last.
    pub(crate) handlers: Vec<Handler>,
    pub realm: Realm,
    pub names: Names,
    pub globals: Vec<Value>,
    pub global_names: Vec<Atom>,
    pub global_map: FxHashMap<Atom, Value>,
    pub consts: Vec<Slot>,
    pub(crate) templates: Vec<TemplateSite>,
    /// Each tagged template site's strings array, once made.
    pub(crate) template_objs: Vec<Option<Id>>,
    pub protos: Vec<Arc<FuncProto>>,
    pub jobs: VecDeque<Job>,
    pub inbox: VecDeque<(Id, crate::host::Settlement)>,
    pub coroutines: Vec<Coroutine>,
    /// Coroutines whose async function finished, for the next calls to reuse: nothing refers to them any more, and
    /// kept they would keep their promises reachable for the rest of the run.
    pub(crate) free_coroutines: Vec<u32>,
    pub logs: Vec<String>,
    pub host: crate::host::RunHost,
    /// Boxed: it sits among the fields the dispatch loop never reads, and a larger one moved `stack` out of the
    /// range of arm64's paired loads (see `layout::stack_is_near`).
    pub limits: Box<Limits>,
    pub start: Instant,
    /// Steps left before `budget_out`: the nearer of the reference's fuel and this VM's own check of the clock and of
    /// suspend requests, both kept in `host.meter`.
    budget: i32,
    pub fatal: Option<(DiagnosticKind, String)>,
    /// Where an object or string limit stop in `fatal` happened: the innermost program frame's site when it was raised.
    /// (The reference has neither limit; its memory limit stop, which Rust matches, has no location.)
    pub(crate) fatal_site: Option<crate::bytecode::CallSite>,
    pub outcome: Option<Result<Value, Value>>,
    /// The program's result once it has crossed to the host.
    pub result_data: Option<crate::Data>,
    /// A host call waiting for promises in its arguments parks its frames (see `park_frames`) with this coroutine.
    pub(crate) park: bool,
    /// Set when an inline dispatch-loop op triggers `object_limit`/`string_limit` before flushing `frames[fi].pc`:
    /// `handle_throw` refreshes `fatal_site` once `throw!` has flushed `pc`.
    pub(crate) fatal_site_stale: bool,
    pub(crate) park_coroutine: u32,
    pub(crate) native_depth: usize,
    /// Address near the bottom of the native stack this run started on, and how much of it calls may use.
    pub stack_base: usize,
    pub stack_budget: usize,
    pub(crate) arg_pool: Vec<Vec<Value>>,
    /// The parts of a `Concat` instruction, kept between them so joining allocates no list.
    pub(crate) concat_parts: Vec<StrId>,
    pub char_strs: std::borrow::Cow<'static, [StrId]>,
    pub rng: u64,
    /// A suspend (or a round trip) asks the run to stop at its next safe point.
    pub suspend_wanted: bool,
    /// The value being thrown, and where the run first saw it thrown (see `Thrown`).
    pub thrown: Option<Box<(Value, crate::object::Thrown)>>,
    /// The run stopped for a suspend: at a job boundary, or with frames on the job stack.
    pub suspended: bool,
    /// For the round-trip test mode: back-edges between checkpoints, 0 when off.
    pub roundtrip_every: u32,
    run_depth: u32,
    /// Set by a driver entry point before it runs bytecode that may stop at a back-edge and continue from its
    /// frames later: the program's body, a resumed `await`.
    pub resumable_run: bool,
    /// What a fresh runtime makes before the program runs, which a snapshot saves only the changes to.
    pub snapshot_base: crate::snapshot::Base,
    /// Restored from a snapshot: the program's body already started.
    pub resumed: bool,
    /// The native `JSON.stringify` walk running now, which stamps the objects it visits (`Obj::visit`), or 0. One
    /// nested in it keeps a set instead.
    pub(crate) json_walk: u32,
    pub(crate) json_walks: u32,
    /// The code of every native frame (see `native.rs`).
    pub(crate) native_proto: Arc<FuncProto>,
    pub(crate) no_upvals: Arc<[u32]>,
    /// Set by a built-in that pushed a native frame instead of returning its result (`enter_native`).
    pub(crate) entered: bool,
    /// The array-iteration protector: true until a program changes `Array.prototype[Symbol.iterator]` or the built-in
    /// iterators' `next` (see `Vm::guard`). Saved with the run.
    pub(crate) arrays_walked: bool,
    /// The program's source, which `stack` lines locate sites in.
    pub(crate) code: std::sync::Arc<str>,
    /// The byte offsets `[start, end)` of the program's own lines (`Runtime::program_lines`), the rest being the host's.
    pub(crate) program: Option<(u32, u32)>,
    /// The host's locale provider (`Runtime::locale`), not saved with the run.
    pub(crate) locale: Option<std::sync::Arc<dyn crate::locale::LocaleProvider>>,
    /// Set while a built-in called from bytecode or a convert frame's rerun runs: a conversion that calls the
    /// program is then restarted instead of made inline (see `conversion.rs`).
    pub(crate) convert_ok: bool,
    /// The conversion a restartable run asked for.
    pub(crate) convert_req: Option<crate::conversion::Request>,
    /// The answers a rerun takes in order, and what the meter was when it started.
    pub(crate) replay: VecDeque<Value>,
    pub(crate) replay_meter: Option<crate::conversion::Meter>,
    /// Program getters built-ins read ahead (see `accessors.rs`).
    pub(crate) reads: crate::accessors::Reads,
    /// Set while an instruction reads a property: a program getter it meets is handed back (`getter_hit`) instead of
    /// read, for the instruction to call.
    pub(crate) op_access: bool,
    pub(crate) getter_hit: Option<Value>,
    /// The program setter a write met (`Vm::set_obj`), for the instruction to call.
    pub(crate) setter_hit: Option<Value>,
    /// The `next` an iterator opened from native code was read as, for its record (see `Vm::record_next_of`).
    pub(crate) opened_next: Option<(Id, Value)>,
    /// Set while `new` pushes a class constructor's frame, the one call a class constructor accepts.
    pub(crate) constructing: bool,
    /// A read reached `Function.prototype`'s restricted `caller` or `arguments` (see `accessor_error`).
    pub(crate) restricted_hit: bool,
    /// The new target of a built-in constructor `super(...)` calls: its instance's prototype is the target's.
    pub(crate) new_target: Option<Id>,
    pub(crate) gc: crate::collector::Gc,
    /// Each live BigInt's object, by value (see `builtins/bigint.rs`).
    pub(crate) bigints: crate::builtins::bigint::Interned,
    /// `limits.max_heap_bytes` and its pacing, once the run is set up (see `heap.rs`).
    pub(crate) heap_meter: Option<Box<crate::heap::HeapMeter>>,
    /// With a heap limit, the built-ins a lazy group made after the run started, which count as the runtime's own.
    pub(crate) lazy_builtins: Vec<Id>,
    /// The handles on typed array buffers among the arguments being crossed, one per buffer: a synchronous call lends
    /// them their bytes for its duration, any other call gets copies (see `call_host`). While a call's result crosses
    /// back, the ones it lent, so a handle it returns is the same buffer again. Last, away from the hot fields.
    pub(crate) lends: Vec<(Id, crate::host_function::SharedBytes)>,
    /// Under `Clock::ThreadCpu`, the run's clock, from its start (see `cpu.rs`).
    pub(crate) cpu: Option<Box<crate::cpu::CpuMeter>>,
    /// With `Limits::slice_ms`, the stretch in progress, from the run's start.
    pub(crate) slice: Option<Box<crate::cpu::Slice>>,
    /// What `console.count`, `group` and `time` remember, once one is called. Saved with the run.
    pub(crate) console: Option<Box<crate::builtins::object::ConsoleState>>,
    /// A session's state (`session.rs`): what its top level returned, which its calls call. Saved with the run.
    pub(crate) session: Option<Box<crate::session::SessionState>>,
    /// Dynamically loaded code chunks (`Array.fromAsync` and named modules), in load order. Saved with the run.
    pub(crate) loaded_code: Option<Box<LoadedCodeState>>,
    /// Single-thread live-session state (`live_session.rs`): pinned roots, live session id, and
    /// reclaimed host-function slots. `None` for normal runs and durable `Session`s.
    pub(crate) live: Option<Box<crate::live_session::LiveRoots>>,
    /// ABA-safe monotonic object identities (`HostCtx::object_id`), allocated lazily on first use.
    pub(crate) object_ids: std::cell::RefCell<Option<Box<crate::live_session::ObjIds>>>,
    /// Globals explicitly resolved or written via `HostCtx::get_global` / `set_global`, so a
    /// later `load_module` does not clobber them with a runtime host global.
    pub(crate) resolved_globals: Option<Box<rustc_hash::FxHashSet<Atom>>>,
    /// Bounded per-VM cache of compiled regular expressions (boxed at the tail so `Vm::stack`
    /// stays within `layout::stack_is_near`). Cleared on full GC / `trim_idle()`.
    pub(crate) regexp_cache: Option<Box<crate::builtins::regexp::RegExpCache>>,
    /// A synchronous `Returned::Block` host call waiting cooperatively on the driving thread (`host.rs`).
    pub(crate) pending_block: Option<Box<crate::host::PendingBlock>>,
    /// Whether a `Returned::Block` at `run_depth == 1` may unwind to `Program::poll_run` to wait cooperatively.
    pub(crate) cooperative_block: bool,
    /// The bytes `logs` keeps, as `bound_output` counts a line: its UTF-8 bytes as the host sees them, plus one.
    /// Derived from `logs`, not saved with the run (`recount_logs`).
    pub(crate) log_bytes: u64,
    /// The `console` lines past `max_output_bytes` that `logs` no longer keeps, for the final truncation report.
    /// Derived from `logs`, not saved with the run.
    pub(crate) log_dropped: usize,
    /// Wrapper lines a lowered program (or loaded source) was prepended with, subtracted when reporting a position.
    pub(crate) line_offset: u32,
    /// Immutable `BootImage` prefix lengths in `protos` and `consts`, skipped by `reach::roots_but`
    /// because all boot atoms, strings, and heap objects live in the permanent boot prefix.
    pub(crate) boot_protos_len: u32,
    pub(crate) boot_consts_len: u32,
    /// Per-VM hidden-class (`Shape`) table for `Props::Shaped*` objects and O(1) slot-index ICs.
    pub(crate) shapes: crate::shape::ShapeTable,
    /// With labels on (`Runtime::labels`), their state (see `label_vm.rs`); `None` otherwise. Last, with the cold
    /// fields.
    #[cfg(feature = "labels")]
    pub(crate) labels: Option<Box<crate::label_vm::LabelState>>,
}

/// Distinct named module sources and exact load order of dynamically appended bytecode chunks.
#[derive(Default)]
pub(crate) struct LoadedCodeState {
    /// Distinct module sources loaded into this VM; `source_id = index + 1` (`0` is `Vm::code`).
    pub sources: Vec<Arc<crate::bytecode::ModuleSource>>,
    /// Load order of appended bytecode chunks (`None` = `Array.fromAsync`, `Some(i)` = `sources[i]`).
    pub loads: Vec<Option<u32>>,
}

impl Vm {
    /// Returns a detailed breakdown of approximate heap and VM-table bytes allocated by this VM.
    pub(crate) fn allocated_bytes(&self) -> crate::mem_stats::AllocatedBytes {
        let mut seen = std::collections::HashSet::new();
        self.allocated_bytes_dedup(&mut seen)
    }

    /// Returns a detailed breakdown of approximate heap and VM-table bytes allocated by this VM,
    /// deduplicating shared `Arc` allocations against `seen_shared`.
    pub(crate) fn allocated_bytes_dedup(
        &self,
        seen_shared: &mut std::collections::HashSet<usize>,
    ) -> crate::mem_stats::AllocatedBytes {
        crate::mem_stats::measure_allocated(self, seen_shared)
    }

    /// A VM with the fresh runtime's built-ins in it. One whose strings start as the image's (`Strings::fresh`, which
    /// every compile starts from) copies the image, made once for the process; any other is set up from scratch by
    /// `setup`, as the image itself is.
    pub fn new(host: crate::host::RunHost, limits: Limits, atoms: Strings) -> Self {
        let image = crate::builtins::image();
        if !image.seeds(&atoms) {
            return Self::new_scratch(host, limits, atoms);
        }
        let mut vm = Self::bare(
            host,
            limits,
            image.heap.clone_base(),
            atoms,
            image.names.clone(),
            std::borrow::Cow::Borrowed(image.char_strs.as_slice()),
        );
        vm.realm = image.realm.clone();
        vm.global_map = image.global_map.clone();
        vm
    }

    /// A VM with no built-ins yet, its names interned here.
    pub(crate) fn new_scratch(host: crate::host::RunHost, limits: Limits, atoms: Strings) -> Self {
        let mut atoms = atoms;
        let names = Names {
            length: atoms.intern_static("length"),
            name: atoms.intern_static("name"),
            prototype: atoms.intern_static("prototype"),
            constructor: atoms.intern_static("constructor"),
            message: atoms.intern_static("message"),
            next: atoms.intern_static("next"),
            done: atoms.intern_static("done"),
            value: atoms.intern_static("value"),
            then: atoms.intern_static("then"),
            to_string: atoms.intern_static("toString"),
            value_of: atoms.intern_static("valueOf"),
            to_json: atoms.intern_static("toJSON"),
            size: atoms.intern_static("size"),
            return_: atoms.intern_static("return"),
            cause: atoms.intern_static("cause"),
            stack: atoms.intern_static("stack"),
            status: atoms.intern_static("status"),
            reason: atoms.intern_static("reason"),
            errors: atoms.intern_static("errors"),
            byte_length: atoms.intern_static("byteLength"),
            byte_offset: atoms.intern_static("byteOffset"),
            buffer: atoms.intern_static("buffer"),
        };
        // Static text, as the built-in names are: a copy of the image's strings then allocates none of them.
        const ASCII: &str = "\0\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~\x7f";
        let char_strs: Vec<StrId> = (0..128)
            .map(|c| atoms.alloc_static(&ASCII[c..c + 1]))
            .collect();
        // Room for what a fresh runtime makes (about 290 objects) and a small program's own.
        Self::bare(
            host,
            limits,
            Heap::with_capacity(320),
            atoms,
            names,
            std::borrow::Cow::Owned(char_strs),
        )
    }

    /// A VM that starts from a runtime's cached boot image: the state its boot modules left, ready for a program.
    pub(crate) fn from_boot(
        host: crate::host::RunHost,
        limits: Limits,
        boot: &crate::extension::BootImage,
    ) -> Vm {
        let mut vm = Self::bare(
            host,
            limits,
            crate::collector::Heap::from_boot(&boot.heap_objs, boot.heap_weak),
            Strings::from_base(boot.atoms.clone()),
            boot.names.clone(),
            boot.char_strs.clone(),
        );
        vm.cells = boot.cells.clone();
        vm.realm = boot.realm.clone();
        vm.global_map = boot.global_map.clone();
        vm.protos = boot.protos.clone();
        vm.consts = boot.consts.clone();
        vm.boot_protos_len = boot.protos.len() as u32;
        vm.boot_consts_len = boot.consts.len() as u32;
        vm.templates = boot.templates.clone();
        vm.template_objs = boot.template_objs.clone();
        vm.globals = boot.globals.clone();
        vm.global_names = boot.global_names.clone();
        vm.bigints = boot.bigints.clone();
        vm.arrays_walked = boot.arrays_walked;
        if !boot.loaded_sources.is_empty() {
            vm.loaded_code = Some(Box::new(LoadedCodeState {
                sources: boot.loaded_sources.clone(),
                loads: Vec::new(),
            }));
        }
        vm
    }

    fn bare(
        host: crate::host::RunHost,
        limits: Limits,
        heap: Heap,
        atoms: Strings,
        names: Names,
        char_strs: std::borrow::Cow<'static, [StrId]>,
    ) -> Self {
        let seed = crate::time::SystemTime::now()
            .duration_since(crate::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e3779b97f4a7c15);
        #[cfg(feature = "labels")]
        let labels = host
            .label_hook()
            .map(|hook| Box::new(crate::label_vm::LabelState::new(hook, host.derivations())));
        Vm {
            heap,
            cells: Vec::new(),
            atoms,
            stack: Vec::with_capacity(128),
            frames: Vec::with_capacity(64),
            spare_frames: Vec::new(),
            handlers: Vec::new(),
            realm: Realm::default(),
            names,
            globals: Vec::new(),
            global_names: Vec::new(),
            global_map: FxHashMap::default(),
            consts: Vec::new(),
            templates: Vec::new(),
            template_objs: Vec::new(),
            protos: Vec::new(),
            jobs: VecDeque::new(),
            inbox: VecDeque::new(),
            coroutines: Vec::new(),
            free_coroutines: Vec::new(),
            logs: Vec::new(),
            host,
            limits: Box::new(limits),
            start: Instant::now(),
            budget: HANDOVER_FUEL,
            fatal: None,
            fatal_site: None,
            outcome: None,
            result_data: None,
            park: false,
            fatal_site_stale: false,
            park_coroutine: 0,
            native_depth: 0,
            json_walk: 0,
            json_walks: 0,
            stack_base: 0,
            stack_budget: usize::MAX,
            arg_pool: Vec::new(),
            concat_parts: Vec::new(),
            char_strs,
            rng: seed | 1,
            suspend_wanted: false,
            thrown: None,
            suspended: false,
            roundtrip_every: 0,
            run_depth: 0,
            resumable_run: false,
            snapshot_base: crate::snapshot::Base::default(),
            resumed: false,
            native_proto: crate::native::shared_proto(),
            no_upvals: crate::native::empty_upvals(),
            entered: false,
            arrays_walked: true,
            code: crate::native::empty_code(),
            program: None,
            locale: None,
            convert_ok: false,
            convert_req: None,
            replay: VecDeque::new(),
            replay_meter: None,
            reads: Default::default(),
            op_access: false,
            getter_hit: None,
            setter_hit: None,
            opened_next: None,
            constructing: false,
            restricted_hit: false,
            new_target: None,
            gc: {
                let mut gc = crate::collector::Gc::new();
                gc.apply_caps(&limits);
                gc
            },
            bigints: Default::default(),
            heap_meter: None,
            lazy_builtins: Vec::new(),
            lends: Vec::new(),
            cpu: None,
            slice: None,
            console: None,
            session: None,
            loaded_code: None,
            live: None,
            object_ids: std::cell::RefCell::new(None),
            resolved_globals: None,
            regexp_cache: None,
            pending_block: None,
            cooperative_block: false,
            log_bytes: 0,
            log_dropped: 0,
            line_offset: 0,
            boot_protos_len: 0,
            boot_consts_len: 0,
            shapes: crate::shape::ShapeTable::default(),
            #[cfg(feature = "labels")]
            labels,
        }
    }

    /// Reclaims hidden-class shapes unreachable from any live heap object, pruning dead transition
    /// edges and freeing dead shape allocations so long-lived sessions do not stay cap-saturated.
    pub(crate) fn reclaim_dead_shapes(&mut self) {
        if self.shapes.is_empty() || self.heap.marking {
            return;
        }
        let mut live = vec![false; self.shapes.slot_count()];
        for o in self.heap.owned_objs() {
            if let Some(mut sid) = o.props.shape_id() {
                while !sid.is_empty() {
                    let idx = sid.0 as usize - 1;
                    if live[idx] {
                        break;
                    }
                    live[idx] = true;
                    sid = self.shapes.parent_of(sid);
                }
            }
        }
        let gc_cycles = self.gc_cycles();
        self.shapes.sweep_dead(&live, gc_cycles);
    }

    #[inline]
    pub(crate) fn run_depth(&self) -> u32 {
        self.run_depth
    }

    /// Makes a program's BigInt constants. A run makes them before its snapshot base, so they are part of the fresh
    /// run; `load` makes any left.
    pub fn load_bigints(&mut self, program: &mut Program) {
        for (i, n) in std::mem::take(&mut program.bigints) {
            program.consts[i as usize] = Slot::pack(self.big_val(n));
        }
    }

    pub fn load(&mut self, mut program: Program) {
        self.load_bigints(&mut program);
        crate::builtins::ensure_program(self, &program);
        self.template_objs = vec![None; program.templates.len()];
        self.templates = program.templates;
        self.consts = program.consts;
        self.protos = program.protos;
        self.boot_protos_len = 0;
        self.boot_consts_len = 0;
        self.globals = program
            .globals
            .iter()
            .map(|a| self.global_map.get(a).cloned().unwrap_or(Value::Uninit))
            .collect();
        self.global_names = program.globals;
        let (gp, next) = (self.realm.generator_proto, self.names.next);
        if let Value::Obj(f) = self.get_obj(gp, next) {
            self.realm.generator_next = f;
        }
    }

    /// Installs the lazy built-ins and host globals a program refers to, before its slots are appended to a boot
    /// image's tables: what `load_module` does for a module, for a program starting from a boot image.
    pub(crate) fn ensure_program_atoms(
        &mut self,
        program: &crate::bytecode::Program,
        program_atoms: &impl crate::strings::StrTable,
    ) {
        self.preserving_global_map(|vm| {
            if program.names_constructor {
                crate::builtins::ensure(vm, crate::builtins::LAZY_COLLECTIONS);
                crate::builtins::ensure(vm, crate::builtins::LAZY_SYMBOLS);
                crate::builtins::ensure(vm, crate::builtins::LAZY_FROM_ASYNC);
            }
            for &a in &program.globals {
                crate::builtins::ensure_global(vm, program_atoms.atom_text(a));
            }
        });
    }

    /// Appends a program's tables to a boot image's, as `load_module` appends a module's. Returns its entry
    /// prototype's index and where its global slots start. BigInt constants are made here, before the snapshot base.
    pub(crate) fn append_program_after_boot(
        &mut self,
        program: &crate::bytecode::Program,
        program_atoms: &impl crate::strings::StrTable,
    ) -> Result<(usize, usize), &'static str> {
        let Some(bases) = self.check_module_capacity(program) else {
            return Err("Program exceeds VM table capacity after boot modules.");
        };
        let mut pending_bigints = Vec::new();
        if !self.append_rebased_module(
            program,
            program_atoms,
            0,
            bases,
            false,
            &mut pending_bigints,
        ) {
            return Err("Program bytecode rebasing overflowed after boot modules.");
        }
        for (const_idx, n) in pending_bigints {
            self.consts[const_idx] = Slot::pack(self.big_val(n));
        }
        self.atoms.seal_arena();
        let (gp, next) = (self.realm.generator_proto, self.names.next);
        if let Value::Obj(f) = self.get_obj(gp, next) {
            self.realm.generator_next = f;
        }
        Ok((bases.0 as usize, bases.2 as usize))
    }

    /// Points the boot image's first `count` global slots at what their names hold now that the runtime's host
    /// globals are installed: one the boot modules left unset, or one a host global overrides.
    pub(crate) fn sync_boot_globals(&mut self, count: usize) {
        for i in 0..count.min(self.globals.len()) {
            let a = self.global_names[i];
            let stale = matches!(self.globals[i], Value::Uninit)
                || crate::host::has_host_global(self, self.atoms.text(a));
            if stale && let Some(&v) = self.global_map.get(&a) {
                self.globals[i] = v;
            }
        }
    }

    /// Resolves the global slots from `from` on: the appended program's own, after its bindings and host globals.
    pub(crate) fn resolve_global_slots(&mut self, from: usize) {
        for i in from..self.globals.len() {
            let a = self.global_names[i];
            self.globals[i] = self.global_map.get(&a).copied().unwrap_or(Value::Uninit);
        }
    }

    /// Source name, text and line offset for `source` (`0` = `Vm::code`, `1..` = loaded module).
    #[inline]
    pub(crate) fn source_info(&self, source: u32) -> (&str, &str, u32) {
        if source == 0 {
            return ("<program>", &self.code, self.line_offset);
        }
        match self
            .loaded_code
            .as_deref()
            .and_then(|m| m.sources.get(source as usize - 1))
        {
            Some(src) => (&src.name, &src.code, src.line_offset),
            None => ("<program>", &self.code, self.line_offset),
        }
    }

    /// Source text for `source` (`0` = `Vm::code`, `1..` = loaded module).
    #[inline]
    pub(crate) fn source_code(&self, source: u32) -> &str {
        self.source_info(source).1
    }

    /// Cloned `Arc<str>` of source text and line offset for a `CallSite`.
    #[inline(always)]
    pub(crate) fn call_site_code(
        &self,
        site: Option<crate::bytecode::CallSite>,
    ) -> Option<(u32, u32, Arc<str>)> {
        let s = site?;
        let (code, line_offset) = if s.is_program() {
            (self.code.clone(), self.line_offset)
        } else {
            self.module_source_code_arc(s.source())
        };
        Some((s.offset(), line_offset, code))
    }

    #[cold]
    #[inline(never)]
    fn module_source_code_arc(&self, source: u32) -> (Arc<str>, u32) {
        match self
            .loaded_code
            .as_deref()
            .and_then(|m| m.sources.get(source as usize - 1))
        {
            Some(src) => (src.code.clone(), src.line_offset),
            None => (self.code.clone(), self.line_offset),
        }
    }

    /// Distinct named module sources loaded into this VM (empty for single-file runs).
    #[inline]
    pub(crate) fn module_sources(&self) -> &[Arc<crate::bytecode::ModuleSource>] {
        match self.loaded_code.as_deref() {
            Some(m) => &m.sources,
            None => &[],
        }
    }

    /// Records that `Array.fromAsync`'s prelude bytecode was appended to this VM's tables.
    pub(crate) fn record_from_async(&mut self) {
        self.loaded_code.get_or_insert_default().loads.push(None);
    }

    /// Native stack bytes still available within `stack_budget` from `stack_base`.
    pub(crate) fn stack_remaining(&self) -> usize {
        if self.stack_base == 0 || self.stack_budget == usize::MAX {
            return crate::run::RUN_STACK_BUDGET;
        }
        let probe = 0u8;
        let used = self.stack_base.abs_diff(&probe as *const u8 as usize);
        self.stack_budget.saturating_sub(used)
    }

    /// Merges a precompiled module into this live VM without re-parsing or re-compiling,
    /// remapping its interned atoms/strings and exhaustively rebasing all bytecode table indices.
    /// Returns the index of the module's entry prototype in `self.protos`.
    pub(crate) fn load_module(
        &mut self,
        module: &crate::run::CompiledModule,
    ) -> Result<usize, Value> {
        if self.fatal.is_some() {
            return Err(Value::Undef);
        }
        let (program, module_atoms) = module.parts();

        // Step 1: Install any missing lazy built-ins and host globals using borrowed `&str` names
        // BEFORE populating any local unrooted atom cache, while preserving pre-existing
        // `self.global_map` entries (e.g. custom `console`, `Map`, `require`).
        let ctor_bits = crate::builtins::LAZY_COLLECTIONS
            | crate::builtins::LAZY_SYMBOLS
            | crate::builtins::LAZY_FROM_ASYNC;
        let need_lazy = (program.names_constructor
            && self.realm.std.loaded & ctor_bits != ctor_bits)
            || program
                .globals
                .iter()
                .any(|&a| crate::builtins::has_unloaded_global(self, module_atoms.text(a)));
        let has_host_globals = !self.host.globals.is_empty();

        if need_lazy {
            let saved_globals: Vec<(Atom, Value)> =
                self.global_map.iter().map(|(&k, &v)| (k, v)).collect();
            let saved_keys: rustc_hash::FxHashSet<Atom> =
                saved_globals.iter().map(|&(k, _)| k).collect();

            for &a in &program.globals {
                crate::builtins::ensure_global(self, module_atoms.text(a));
            }
            if program.names_constructor {
                crate::builtins::ensure(self, crate::builtins::LAZY_COLLECTIONS);
                crate::builtins::ensure(self, crate::builtins::LAZY_SYMBOLS);
                crate::builtins::ensure(self, crate::builtins::LAZY_FROM_ASYNC);
            }
            for &(k, v) in &saved_globals {
                self.gc_shade_atom(k);
                if self.heap.marking {
                    self.gc_shade_value(v);
                }
                self.global_map.insert(k, v);
            }
            for &a in &program.globals {
                let name = module_atoms.text(a);
                let existing = self.atoms.lookup(name);
                let unmapped = existing.is_none_or(|k| !saved_keys.contains(&k));
                let first_host_override = has_host_globals
                    && crate::host::has_host_global(self, name)
                    && existing.is_none_or(|k| !self.is_global_resolved(k));
                if unmapped || first_host_override {
                    crate::host::define_host_global_by_name(self, name);
                }
            }
        } else {
            // Fast path: every lazy built-in needed by this module is already loaded, so
            // `self.global_map` needs no snapshot/restore and we avoid cloning `global_map` /
            // `global_names`.
            for &a in &program.globals {
                let name = module_atoms.text(a);
                let existing = self.atoms.lookup(name);
                let unmapped = existing.is_none_or(|k| !self.global_map.contains_key(&k));
                let first_host_override = has_host_globals
                    && crate::host::has_host_global(self, name)
                    && existing.is_none_or(|k| !self.is_global_resolved(k));
                if unmapped || first_host_override {
                    crate::host::define_host_global_by_name(self, name);
                }
            }
        }
        if self.fatal.is_some() {
            return Err(Value::Undef);
        }

        // Step 2: Check u32 table capacities AFTER lazy built-in setup (which can append protos such
        // as `Array.fromAsync`) and BEFORE mutating VM bytecode tables.
        let Some((proto_base, const_base, global_base, template_base)) =
            self.check_module_capacity(program)
        else {
            return Err(self.range_error("Module exceeds VM bytecode table capacity."));
        };
        if self.atoms.bufs_len() >= self.gc.max_strings as usize {
            self.string_limit();
            return Err(Value::Undef);
        }

        // Register module source and load order now that table capacities are verified.
        let source_arc = module.source_arc();
        let source_id = {
            let state = self.loaded_code.get_or_insert_default();
            let idx = if let Some(i) = state
                .sources
                .iter()
                .position(|s| Arc::ptr_eq(s, &source_arc))
            {
                i as u32
            } else {
                let i = state.sources.len() as u32;
                state.sources.push(source_arc);
                i
            };
            state.loads.push(Some(idx));
            idx + 1
        };

        // Step 3: Intern atoms, constants, templates, and rebased protos. No `gc_point` runs below,
        // and every newly allocated value/atom is shaded and appended to GC-traced VM tables.
        let mut bigints = Vec::new();
        if !self.append_rebased_module(
            program,
            module_atoms,
            source_id,
            (proto_base, const_base, global_base, template_base),
            true,
            &mut bigints,
        ) {
            return Err(self.range_error("Module exceeds VM bytecode table capacity."));
        }
        for (const_idx, n) in bigints {
            let bv = self.big_val(n);
            if self.heap.marking {
                self.gc_shade_value(bv);
            }
            self.consts[const_idx] = Slot::pack(bv);
        }
        if self.fatal.is_some() {
            return Err(Value::Undef);
        }
        Ok(proto_base as usize)
    }

    /// Replays a compiled module into this VM during snapshot restore, without touching `self.heap`
    /// or `self.global_map`. BigInt constants are deferred to `pending_bigints` so they materialize
    /// after `self.heap` and `self.bigints` are restored.
    pub(crate) fn restore_module(
        &mut self,
        source_id: u32,
        program: &crate::bytecode::Program,
        module_atoms: &Strings,
        pending_bigints: &mut Vec<(usize, num_bigint::BigInt)>,
    ) -> Result<(), &'static str> {
        let Some(bases) = self.check_module_capacity(program) else {
            return Err("a restored module exceeds VM bytecode table capacity.");
        };
        if !self.append_rebased_module(
            program,
            module_atoms,
            source_id,
            bases,
            false,
            pending_bigints,
        ) {
            return Err("a restored module exceeds VM bytecode table capacity.");
        }
        Ok(())
    }

    fn check_module_capacity(
        &self,
        program: &crate::bytecode::Program,
    ) -> Option<(u32, u32, u32, u32)> {
        let proto_base = u32::try_from(self.protos.len()).ok()?;
        let const_base = u32::try_from(self.consts.len()).ok()?;
        let global_base = u32::try_from(self.globals.len()).ok()?;
        let template_base = u32::try_from(self.templates.len()).ok()?;
        u32::try_from(program.protos.len())
            .ok()?
            .checked_add(proto_base)?;
        u32::try_from(program.consts.len())
            .ok()?
            .checked_add(const_base)?;
        u32::try_from(program.globals.len())
            .ok()?
            .checked_add(global_base)?;
        u32::try_from(program.templates.len())
            .ok()?
            .checked_add(template_base)?;
        Some((proto_base, const_base, global_base, template_base))
    }

    fn append_rebased_module(
        &mut self,
        program: &crate::bytecode::Program,
        module_atoms: &impl crate::strings::StrTable,
        source_id: u32,
        (proto_base, const_base, global_base, template_base): (u32, u32, u32, u32),
        live: bool,
        pending_bigints: &mut Vec<(usize, num_bigint::BigInt)>,
    ) -> bool {
        let builtins = crate::builtins::image();
        let shared_base_atoms = if builtins.seeds(&self.atoms) && module_atoms.has_builtins_prefix()
        {
            builtins.atoms.atom_str.len() as Atom
        } else {
            crate::strings::SYM_LAST + 1
        };
        let mut atom_cache: FxHashMap<Atom, Atom> = FxHashMap::default();
        let mut remap_atom = |vm: &mut Vm, a: Atom| -> Atom {
            if a < shared_base_atoms {
                return a;
            }
            if let Some(&mapped) = atom_cache.get(&a) {
                return mapped;
            }
            if live && vm.atoms.bufs_len() >= vm.gc.max_strings as usize {
                vm.string_limit();
            }
            let mapped = vm.atoms.intern(module_atoms.atom_text(a));
            if live {
                vm.gc_shade_atom(mapped);
            }
            atom_cache.insert(a, mapped);
            mapped
        };

        // Append remapped constants; defer BigInt constants to caller (live materializes immediately,
        // restore materializes after heap + BigInt intern table are restored).
        self.consts.reserve(program.consts.len());
        for &v in &program.consts {
            let mapped = if let Some(s) = v.str_id() {
                let sv = self.string_of_str(module_atoms.get_str(s));
                if live && self.heap.marking {
                    self.gc_shade_value(sv);
                }
                Slot::pack(sv)
            } else {
                v
            };
            self.consts.push(mapped);
        }
        for (i, n) in &program.bigints {
            pending_bigints.push(((const_base + *i) as usize, n.clone()));
        }

        // Append remapped tagged template sites.
        self.templates.reserve(program.templates.len());
        self.template_objs.reserve(program.templates.len());
        for site in &program.templates {
            let cooked = site
                .cooked
                .iter()
                .map(|opt| {
                    opt.map(|v| match v {
                        Value::Str(s) => {
                            let sv = self.string_of_str(module_atoms.get_str(s));
                            if live && self.heap.marking {
                                self.gc_shade_value(sv);
                            }
                            sv
                        }
                        other => other,
                    })
                })
                .collect();
            let raw = site
                .raw
                .iter()
                .map(|&v| match v {
                    Value::Str(s) => {
                        let sv = self.string_of_str(module_atoms.get_str(s));
                        if live && self.heap.marking {
                            self.gc_shade_value(sv);
                        }
                        sv
                    }
                    other => other,
                })
                .collect();
            self.templates
                .push(crate::bytecode::TemplateSite { cooked, raw });
            self.template_objs.push(None);
        }

        // Append remapped global slots.
        self.global_names.reserve(program.globals.len());
        self.globals.reserve(program.globals.len());
        for &a in &program.globals {
            let mapped = remap_atom(self, a);
            let v = if live {
                let v = self
                    .global_map
                    .get(&mapped)
                    .copied()
                    .unwrap_or(Value::Uninit);
                if self.heap.marking {
                    self.gc_shade_value(v);
                }
                self.gc_shade_atom(mapped);
                v
            } else {
                Value::Uninit
            };
            self.global_names.push(mapped);
            self.globals.push(v);
        }

        let source_tag = std::num::NonZeroU32::new(source_id.saturating_add(1))
            .unwrap_or(crate::bytecode::PROGRAM_SOURCE_TAG);
        // Clone and rebase every FuncProto with exhaustive checked opcode rebasing, sharing
        // `proto.code` copy-on-write via `Arc<[Op]>` whenever no instruction changes.
        self.protos.reserve(program.protos.len());
        for proto in &program.protos {
            let name = remap_atom(self, proto.name);
            let mut owned_code: Option<Vec<Op>> = None;
            for (idx, &orig) in proto.code.iter().enumerate() {
                let mut rebased = orig;
                if !crate::bytecode::rebase_op(
                    &mut rebased,
                    proto_base,
                    const_base,
                    global_base,
                    template_base,
                    &mut |a| remap_atom(self, a),
                ) {
                    return false;
                }
                if let Some(buf) = owned_code.as_mut() {
                    buf.push(rebased);
                } else if rebased != orig {
                    let mut buf = Vec::with_capacity(proto.code.len());
                    buf.extend_from_slice(&proto.code[..idx]);
                    buf.push(rebased);
                    owned_code = Some(buf);
                }
            }
            let code = match owned_code {
                Some(buf) => Arc::from(buf),
                None => Arc::clone(&proto.code),
            };
            self.protos.push(Arc::new(FuncProto {
                ic: crate::bytecode::Ic::default(),
                code,
                meta: Arc::clone(&proto.meta),
                name,
                nparams: proto.nparams,
                nlocals: proto.nlocals,
                source_tag,
                is_async: proto.is_async,
                is_generator: proto.is_generator,
                is_arrow: proto.is_arrow,
                is_program: proto.is_program,
                class: proto.class,
                home: proto.home,
                needs_extra: proto.needs_extra,
            }));
        }
        true
    }

    // ---------- allocation ----------

    #[inline]
    pub fn alloc(&mut self, obj: Obj) -> Id {
        if self.heap.len() >= self.gc.obj_limit
            && let Some(id) = self.gc_alloc()
        {
            self.heap.put(id as usize, obj);
            return id;
        }
        self.heap.push(obj);
        (self.heap.len() - 1) as Id
    }

    #[cold]
    #[inline(never)]
    fn fatal_inline_id(&mut self) -> Id {
        self.fatal_site_stale = true;
        Id::MAX
    }

    /// `alloc` for inline dispatch-loop instructions whose `pc` has not been flushed: returns `Id::MAX` (never a valid
    /// object id, as `LIMIT_CEILING < Id::MAX`) only when this allocation itself transitions `self.fatal` from `None`
    /// to `Some`, so the caller unwinds through `throw!` and records the exact instruction site without clobbering an
    /// earlier flushed site.
    #[inline]
    fn alloc_checked(&mut self, obj: Obj) -> Id {
        if self.heap.len() >= self.gc.obj_limit {
            let was_fatal = self.fatal.is_some();
            if let Some(id) = self.gc_alloc() {
                self.heap.put(id as usize, obj);
                return id;
            }
            if !was_fatal && self.fatal.is_some() {
                return self.fatal_inline_id();
            }
        }
        self.heap.push(obj);
        (self.heap.len() - 1) as Id
    }

    #[inline(always)]
    fn new_cell(&mut self) -> u64 {
        if self.cells.len() >= self.gc.cell_limit {
            return self.gc_new_cell();
        }
        if self.cells.len() == self.cells.capacity() {
            crate::collector::grow_arena(&mut self.cells);
        }
        self.cells.push(Slot::UNINIT);
        self.cells.len() as u64 - 1
    }

    /// Asks the run to stop at its next safe point.
    #[inline(always)]
    fn want_suspend(&mut self) {
        self.suspend_wanted = true;
        self.gc.disown_suspend();
    }

    /// A string past [`Limits::max_strings`](crate::Limits::max_strings) slots: the limit's error, unless freed slots
    /// leave room for it.
    #[cold]
    #[inline(never)]
    pub(crate) fn strings_full(&mut self) {
        if self.atoms.at_limit(self.gc.max_strings as usize) {
            self.string_limit();
        }
    }

    /// `strings_full` returning `Err` when this call itself raises `StringLimitExceeded`, so an inline op's `tri!`
    /// flushes `frames[fi].pc` and records the exact site.
    #[cold]
    #[inline(never)]
    pub(crate) fn strings_full_err(&mut self) -> Result<(), Value> {
        if self.atoms.at_limit(self.gc.max_strings as usize) {
            let was_fatal = self.fatal.is_some();
            self.string_limit();
            if !was_fatal && self.fatal.is_some() {
                self.fatal_site_stale = true;
                return Err(Value::Undef);
            }
        }
        Ok(())
    }

    /// A run that can allocate no more is stopped here: it ends at its next fuel check.
    #[cold]
    pub fn out_of_memory(&mut self) {
        if self.fatal.is_none() {
            self.fatal = Some((
                DiagnosticKind::ExecutionFailure,
                "Execution exceeded its memory limit.".into(),
            ));
            self.stop_soon();
        }
    }

    /// A run whose live objects, freed slots reused first, reach [`Limits::max_objects`](crate::Limits::max_objects)
    /// is stopped here with [`DiagnosticKind::ObjectLimitExceeded`]: it ends at its next fuel check.
    #[cold]
    pub(crate) fn object_limit(&mut self) {
        if self.fatal.is_none() {
            let (limit, live) = (self.gc.max_objects, self.heap.len() - self.gc.free_len());
            let setting = self
                .limits
                .names
                .max_objects()
                .unwrap_or("Limits::max_objects");
            self.fatal = Some((
                DiagnosticKind::ObjectLimitExceeded,
                format!(
                    "Execution reached its live object limit of {limit} ({live} live objects); raise {setting}."
                ),
            ));
            self.fatal_site = self.call_location();
            self.stop_soon();
        }
    }

    /// A run whose live strings, freed slots reused first, reach [`Limits::max_strings`](crate::Limits::max_strings)
    /// is stopped here with [`DiagnosticKind::StringLimitExceeded`]: it ends at its next fuel check.
    #[cold]
    pub(crate) fn string_limit(&mut self) {
        if self.fatal.is_none() {
            let (limit, live) = (self.gc.max_strings, self.atoms.live_len());
            let setting = self
                .limits
                .names
                .max_strings()
                .unwrap_or("Limits::max_strings");
            self.fatal = Some((
                DiagnosticKind::StringLimitExceeded,
                format!(
                    "Execution reached its live string limit of {limit} ({live} live strings); raise {setting}."
                ),
            ));
            self.fatal_site = self.call_location();
            self.stop_soon();
        }
    }

    /// Makes the next step check the clock, where a fatal error ends the run.
    pub(crate) fn stop_soon(&mut self) {
        self.settle_budget();
        self.host.meter.fuel = 1;
        self.rebudget();
    }

    // Kept out of the dispatch loop, which would otherwise inline it with `alloc`.
    #[inline(never)]
    pub fn new_object(&mut self) -> Id {
        let proto = self.realm.object_proto;
        self.alloc(Obj::new(Some(proto), Kind::Ordinary))
    }

    // Kept out of the dispatch loop, signaling a freshly raised `object_limit` via `Id::MAX`.
    #[inline(never)]
    fn new_object_op(&mut self) -> Id {
        let proto = self.realm.object_proto;
        self.alloc_checked(Obj::new(Some(proto), Kind::Ordinary))
    }

    /// Creates a new ordinary object with its initial `contained` flag set.
    #[inline(never)]
    pub(crate) fn new_object_contained(&mut self, contained: bool) -> Id {
        let proto = self.realm.object_proto;
        self.alloc(Obj::new_contained(Some(proto), Kind::Ordinary, contained))
    }

    #[inline(always)]
    fn new_array_slots_inner(&mut self, items: Vec<Slot>, contained: bool) -> Value {
        if let Some(m) = self.heap_meter.as_deref_mut() {
            m.debt += crate::heap::ELEMENT_BYTES * items.len() as u64;
        }
        let proto = self.realm.array_proto;
        Value::Obj(self.alloc(Obj::new_contained(
            Some(proto),
            Kind::Array(items),
            contained,
        )))
    }

    // Kept out of the dispatch loop, which would otherwise inline it with `alloc`.
    #[inline(never)]
    pub fn new_array(&mut self, items: Vec<Value>) -> Value {
        if !items.is_empty() {
            self.heap.mark_contained_slice(&items);
        }
        let mut slots = Vec::with_capacity(items.len());
        slots.extend(items.into_iter().map(Slot::pack));
        self.new_array_slots_inner(slots, false)
    }

    /// Creates a new array whose object elements are already marked `contained`.
    #[inline(never)]
    pub(crate) fn new_array_marked(&mut self, items: Vec<Value>) -> Value {
        let mut slots = Vec::with_capacity(items.len());
        slots.extend(items.into_iter().map(Slot::pack));
        self.new_array_slots_inner(slots, false)
    }

    /// Creates a new array directly from packed `Slot`s whose object elements are already marked `contained`.
    #[inline(never)]
    pub(crate) fn new_array_marked_slots(&mut self, items: Vec<Slot>) -> Value {
        self.new_array_slots_inner(items, false)
    }

    /// Creates a new array directly from packed `Slot`s whose object elements are already marked
    /// `contained`, with its own `contained` flag set.
    #[inline(never)]
    pub(crate) fn new_array_marked_contained_slots(
        &mut self,
        items: Vec<Slot>,
        contained: bool,
    ) -> Value {
        self.new_array_slots_inner(items, contained)
    }

    /// Builds a new array directly from the top `n` stack slots, marking any objects contained in one pass.
    #[inline(never)]
    fn new_array_from_stack(&mut self, n: usize) -> Id {
        let start = self.stack.len() - n;
        let Vm { stack, heap, .. } = self;
        let mut items = Vec::with_capacity(n);
        items.extend_from_slice(&stack[start..]);
        stack.truncate(start);
        for &s in &items {
            if let Some(id) = s.obj() {
                heap.mark_contained_id(id);
            }
        }
        // A labeled value it holds is stored as `Heap::mark_contained` stores one.
        #[cfg(feature = "labels")]
        if self.labels_live() {
            self.heap.mark_contained_slots(&items);
        }
        if let Some(m) = self.heap_meter.as_deref_mut() {
            m.debt += crate::heap::ELEMENT_BYTES * items.len() as u64;
        }
        let proto = self.realm.array_proto;
        self.alloc_checked(Obj::new_contained(Some(proto), Kind::Array(items), false))
    }

    pub fn char_str(&mut self, c: u16) -> Value {
        match self.char_strs.get(c as usize) {
            Some(s) => Value::Str(*s),
            None => self.string_val(crate::strings::from_units(&[c])),
        }
    }

    /// The concatenation of strings, appending in place to the first one's buffer when it can.
    // Kept out of the dispatch loop, which would otherwise inline it with `alloc`.
    #[inline(never)]
    pub fn concat_strs(&mut self, parts: &[StrId]) -> Value {
        if self.atoms.bufs_len() >= self.gc.max_strings as usize {
            self.strings_full();
        }
        if self.heap_meter.is_some() {
            self.charge_concat(parts);
        }
        Value::Str(self.atoms.concat(parts))
    }

    /// `concat_strs` returning `Value::Uninit` when this call itself raises `StringLimitExceeded`.
    #[inline(never)]
    pub(crate) fn concat_strs_checked(&mut self, parts: &[StrId]) -> Value {
        if self.atoms.bufs_len() >= self.gc.max_strings as usize && self.strings_full_err().is_err()
        {
            return Value::Uninit;
        }
        if self.heap_meter.is_some() {
            self.charge_concat(parts);
        }
        Value::Str(self.atoms.concat(parts))
    }

    /// Charges the heap meter with what a concatenation copies: every part into a new buffer, or the parts after the
    /// first when it appends to the first one's buffer in place.
    #[cold]
    fn charge_concat(&mut self, parts: &[StrId]) {
        let total: usize = parts.iter().map(|p| self.atoms.byte_len(*p)).sum();
        let kept = match parts.first() {
            Some(&f) if self.atoms.appends_in_place(f) => self.atoms.byte_len(f),
            _ => 0,
        };
        self.charge_heap(2 * (total - kept) as u64);
    }

    #[inline]
    pub fn str_val(&mut self, s: &str) -> Value {
        self.string_val(s.to_owned())
    }

    #[inline]
    pub fn string_val(&mut self, s: String) -> Value {
        if self.atoms.bufs_len() >= self.gc.max_strings as usize {
            self.strings_full();
        }
        if let Some(m) = self.heap_meter.as_deref_mut() {
            m.debt += 2 * s.len() as u64;
        }
        Value::Str(self.atoms.alloc(s))
    }

    /// `string_val` of borrowed text (`Strings::alloc_str`).
    pub fn string_of_str(&mut self, s: &str) -> Value {
        if self.atoms.bufs_len() >= self.gc.max_strings as usize {
            self.strings_full();
        }
        if let Some(m) = self.heap_meter.as_deref_mut() {
            m.debt += 2 * s.len() as u64;
        }
        Value::Str(self.atoms.alloc_inline_str(s))
    }

    /// The interned string for a fixed text, without allocating a new one each time.
    pub fn static_str(&mut self, s: &str) -> Value {
        let a = self.atoms.intern(s);
        Value::Str(self.atoms.atom_str(a))
    }

    pub fn strict_eq(&self, a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Num(x), Value::Num(y)) => x == y,
            (Value::Str(x), Value::Str(y)) => x == y || self.atoms.get(*x) == self.atoms.get(*y),
            (Value::Obj(x), Value::Obj(y)) => x == y,
            // The interner gives each BigInt value one object.
            (Value::Big(x), Value::Big(y)) => x == y,
            (Value::Bool(x), Value::Bool(y)) => x == y,
            (Value::Undef, Value::Undef) | (Value::Null, Value::Null) => true,
            (Value::Sym(x), Value::Sym(y)) => x == y,
            (Value::Token(x), Value::Token(y)) => x == y,
            // Labeled values compare by their values; a built-in running in label mode carries their labels.
            #[cfg(feature = "labels")]
            (Value::Lbl(_), _) | (_, Value::Lbl(_)) => self.compare_labeled(a, b, 0),
            _ => false,
        }
    }

    #[inline(never)]
    fn str_eq(&self, a: StrId, b: StrId) -> bool {
        self.atoms.get(a) == self.atoms.get(b)
    }

    #[inline(never)]
    fn array_append_slot(&mut self, id: Id, i: usize, vs: Slot) -> bool {
        if i >= self.gc.max_array_len as usize || self.accessors_on_chain(id) {
            return false;
        }
        if let Kind::Array(items) = &mut self.heap[id as usize].kind {
            items.push(vs);
        }
        true
    }

    /// SameValue (`Object.is`).
    pub fn same_value(&self, a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Num(x), Value::Num(y)) => {
                (x.is_nan() && y.is_nan())
                    || (x == y && x.is_sign_negative() == y.is_sign_negative())
            }
            #[cfg(feature = "labels")]
            (Value::Lbl(_), _) | (_, Value::Lbl(_)) => self.compare_labeled(a, b, 1),
            _ => self.strict_eq(a, b),
        }
    }

    pub fn same_value_zero(&self, a: &Value, b: &Value) -> bool {
        match (a, b) {
            (Value::Num(x), Value::Num(y)) => x == y || (x.is_nan() && y.is_nan()),
            #[cfg(feature = "labels")]
            (Value::Lbl(_), _) | (_, Value::Lbl(_)) => self.compare_labeled(a, b, 2),
            _ => self.strict_eq(a, b),
        }
    }

    #[inline]
    pub fn text(&self, id: StrId) -> &str {
        self.atoms.get(id)
    }

    #[inline]
    pub fn atom_val(&self, a: Atom) -> Value {
        Value::Str(self.atoms.atom_str(a))
    }

    pub fn make_error(&mut self, proto: Id, msg: &str) -> Value {
        let id = self.alloc(Obj::new(Some(proto), Kind::Error(None)));
        let m = self.names.message;
        let text = self.str_val(msg);
        self.heap[id as usize]
            .props
            .push_new(m, text, HIDDEN, &mut self.shapes);
        self.add_stack(id, String::new());
        Value::Obj(id)
    }

    /// An interpreter failure: a program error that also remembers its diagnostic.
    pub fn failure(&mut self, proto: Id, msg: &str, kind: DiagnosticKind) -> Value {
        let e = self.make_error(proto, msg);
        if let Value::Obj(id) = e {
            self.heap[id as usize].kind = Kind::Error(Some(Box::new(Failure {
                kind,
                message: msg.to_owned(),
                offset: None,
                source: 0,
                site: Default::default(),
                host: false,
                trace: None,
            })));
        }
        e
    }

    /// A host's failure that program code receives, in a handler or as a promise's rejection, becomes the program's
    /// own error, as the reference makes its `HostFailure` a program value there: thrown again, it fails as an
    /// ordinary error does, its kind and suggestions left behind.
    pub(crate) fn receive_host_failure(&mut self, e: &Value) {
        if let Value::Obj(id) = *e
            && let Kind::Error(Some(f)) = &self.heap[id as usize].kind
            && f.host
        {
            self.heap[id as usize].kind = Kind::Error(None);
            self.host.suggestions.remove(&id);
        }
    }

    /// Whether `f` is one of a promise's resolving functions, which pass a value on rather than receive it.
    pub(crate) fn is_resolver(&self, f: &Value) -> bool {
        matches!(f, Value::Obj(id) if matches!(
            &self.heap[*id as usize].kind,
            Kind::Native { data, .. }
                if data
                    .obj()
                    .is_some_and(|state| matches!(self.heap[state as usize].kind, Kind::Resolvers { .. }))
        ))
    }

    pub fn error(&mut self, msg: &str) -> Value {
        let p = self.realm.error_proto;
        self.failure(p, msg, DiagnosticKind::ExecutionFailure)
    }

    pub fn type_error(&mut self, msg: &str) -> Value {
        let p = self.realm.type_error_proto;
        self.failure(p, msg, DiagnosticKind::ExecutionFailure)
    }

    /// A `TypeError` that reports an invalid data value.
    pub fn invalid_data(&mut self, msg: &str) -> Value {
        let p = self.realm.type_error_proto;
        self.failure(p, msg, DiagnosticKind::InvalidDataValue)
    }

    pub fn range_error(&mut self, msg: &str) -> Value {
        let p = self.realm.range_error_proto;
        self.failure(p, msg, DiagnosticKind::ExecutionFailure)
    }

    pub fn reference_error(&mut self, msg: &str) -> Value {
        let p = self.realm.reference_error_proto;
        self.failure(p, msg, DiagnosticKind::ExecutionFailure)
    }

    pub fn syntax_error(&mut self, msg: &str) -> Value {
        let p = self.realm.syntax_error_proto;
        self.failure(p, msg, DiagnosticKind::ExecutionFailure)
    }

    /// The `SyntaxError` that syntax the language does not support throws when it runs, named by its ESTree node type.
    #[cold]
    fn unsupported_syntax(&mut self, kind: &str) -> Value {
        let p = self.realm.syntax_error_proto;
        let help = crate::bytecode::SUPPORTED_SYNTAX;
        // The reference's messages for the features that have one, and a message of its own after `!`.
        let msg = match kind {
            "PrivateIdentifier" => {
                "Private class members (#name) are not supported. Use a regular property instead."
                    .to_owned()
            }
            "StaticBlock" => {
                "Class static blocks are not supported. Assign static fields instead.".to_owned()
            }
            "MetaProperty" => "new.target is not supported.".to_owned(),
            "Super" => "'super' is only supported in class methods.".to_owned(),
            k if k.starts_with('!') => k[1..].to_owned(),
            _ => format!("Syntax '{kind}' is not supported. {help}"),
        };
        let e = self.failure(p, &msg, DiagnosticKind::UnsupportedSyntax);
        if let Value::Obj(id) = e {
            self.host.suggestions.insert(id, vec![help.into()]);
        }
        e
    }

    // ---------- fuel and limits ----------

    /// A back-edge, a function call or a job.
    #[inline]
    fn tick(&mut self) -> Result<(), Value> {
        self.budget -= 1;
        if self.budget <= 0 {
            return self.budget_out(true);
        }
        Ok(())
    }

    /// The reference's fuel alone, spent where the clock is not checked: a native call costs this VM's own count
    /// nothing.
    #[inline]
    fn spend(&mut self, n: i32) {
        self.budget -= n;
        self.host.meter.fuel += n;
        if self.budget <= 0 {
            let _ = self.budget_out(false);
        }
    }

    #[cold]
    fn budget_out(&mut self, check: bool) -> Result<(), Value> {
        let spent = self.host.meter.start - self.budget;
        self.settle_budget();
        // A replay's fuel is given back when it ends (see `conversion.rs`): its steps are not the run's, and it starts
        // nothing meanwhile.
        let replaying = self.replay_meter.is_some();
        if !replaying
            && let Some(cap) = self.limits.max_steps
            && self.host.meter.steps > cap
        {
            self.step_exceeded(cap);
            return Err(Value::Undef);
        }
        if self.host.meter.handover <= 0 {
            self.host.meter.handover = HANDOVER_FUEL;
            if !replaying {
                self.handover();
            }
        }
        if self.atoms.gc.wanted {
            self.gc_poll();
        }
        if self.heap_meter.is_some() && !replaying {
            self.heap_point(spent.max(0) as u64);
        }
        let mut r = Ok(());
        if check && !replaying && self.host.meter.fuel <= 0 {
            self.host.meter.fuel = FUEL;
            self.checkpoint();
            r = self.check_time();
        }
        self.rebudget();
        r
    }

    /// The step budget and the meter, as a replay saves them.
    pub(crate) fn meter_state(&self) -> crate::conversion::Meter {
        let m = &self.host.meter;
        [self.budget, m.start, m.handover, m.fuel]
    }

    pub(crate) fn set_meter_state(&mut self, s: crate::conversion::Meter) {
        self.budget = s[0];
        self.host.meter.start = s[1];
        self.host.meter.handover = s[2];
        self.host.meter.fuel = s[3];
    }

    /// Charges what was spent since the budget was set to both counters.
    #[inline(never)]
    pub(crate) fn settle_budget(&mut self) {
        let used = self.host.meter.start - self.budget;
        self.host.meter.handover -= used;
        self.host.meter.fuel -= used;
        if self.replay_meter.is_none() && self.limits.max_steps.is_some() {
            self.host.meter.steps = self.host.meter.steps.saturating_add(used.max(0) as u64);
        }
        self.host.meter.start = self.budget;
    }

    /// Starts a call's step budget from now: the steps spent before it are forgotten, and its first check lands on the
    /// cap rather than wherever the last call's budget was left.
    pub(crate) fn start_step_budget(&mut self) {
        if self.limits.max_steps.is_none() {
            return;
        }
        self.settle_budget();
        self.host.meter.steps = 0;
        self.rebudget();
    }

    #[cold]
    #[inline(never)]
    fn step_exceeded(&mut self, cap: u64) {
        self.fatal.get_or_insert_with(|| {
            (
                DiagnosticKind::StepExceeded,
                format!("The program ran more than {cap} steps."),
            )
        });
    }

    /// Steps spent since the run, call or entry started, including the current unsettled batch.
    pub(crate) fn steps_used(&self) -> u64 {
        let pending = (self.host.meter.start - self.budget).max(0) as u64;
        self.host.meter.steps.saturating_add(pending)
    }

    pub(crate) fn rebudget(&mut self) {
        let mut b = self.host.meter.handover.min(self.host.meter.fuel).max(1);
        // With a step budget, stop at the cap rather than the fuel's next check: `budget_out` then accounts exactly
        // the steps left. A run without one takes the same path it always did.
        if let Some(cap) = self.limits.max_steps {
            let left = cap.saturating_sub(self.host.meter.steps);
            b = b.min(i32::try_from(left).unwrap_or(i32::MAX).max(1));
        }
        self.budget = b;
        self.host.meter.start = b;
    }

    /// A native call from bytecode costs fifty, unless the built-in is one the reference writes in its bytecode
    /// prelude, which spent that bytecode's fuel itself (see `builtins/fuel.rs`).
    #[inline]
    fn native_spent(&mut self) {
        if !std::mem::take(&mut self.host.meter.bytecode) {
            self.spend(NATIVE_FUEL);
        }
    }

    /// A back-edge of a built-in's loop, which the reference's bytecode runs: it counts for this VM's own checks
    /// too, as a back-edge of the program's does.
    #[inline]
    pub(crate) fn fuel_step(&mut self) {
        self.budget -= 1;
        if self.budget <= 0 {
            let _ = self.budget_out(false);
        }
    }

    /// Fuel a built-in spends where the reference's bytecode for it would: see `builtins/fuel.rs`.
    #[inline]
    pub(crate) fn fuel(&mut self, n: i32) {
        self.spend(n);
    }

    /// Settles pending budget and accounts `extra` bulk steps against `Limits::max_steps`.
    #[inline(never)]
    fn settle_budget_plus(&mut self, extra: u64) {
        self.settle_budget();
        if self.replay_meter.is_none()
            && let Some(cap) = self.limits.max_steps
        {
            let steps = self.host.meter.steps.saturating_add(extra);
            self.host.meter.steps = steps;
            if steps > cap {
                self.step_exceeded(cap);
                self.host.meter.fuel = 1;
            }
        }
    }

    /// `n` back-edges at once, as one at a time would spend them, where no program code runs between them.
    pub(crate) fn fuel_steps(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        let n = n as u64;
        self.settle_budget_plus(n);
        let left = self.host.meter.handover as u64;
        if n < left {
            self.host.meter.handover = (left - n) as i32;
        } else {
            let past = ((n - left) % HANDOVER_FUEL as u64) as i32;
            self.host.meter.handover = HANDOVER_FUEL - past;
            self.handover();
        }
        self.rebudget();
    }

    /// Ends a built-in the reference writes in bytecode: its call costs no native call's fifty.
    #[inline]
    pub(crate) fn bytecode_builtin(&mut self) {
        self.host.meter.bytecode = true;
    }

    /// Calls `f` as the reference's bytecode calls a callback: a native costs fifty, unless it is itself written in
    /// bytecode there.
    #[inline(always)]
    pub(crate) fn call_counted(&mut self, f: &Value, this: Value, args: &[Value]) -> Res {
        if let Value::Obj(id) = *f
            && !matches!(self.heap[id as usize].kind, Kind::Closure(_))
        {
            return self.call_counted_other(f, this, args);
        }
        self.call(f, this, args)
    }

    /// `call_counted` of anything but a closure, which costs its frame's unit itself.
    #[inline(never)]
    fn call_counted_other(&mut self, f: &Value, this: Value, args: &[Value]) -> Res {
        if let Value::Obj(id) = *f {
            match &self.heap[id as usize].kind {
                Kind::Native { f, .. } => {
                    let f = *f;
                    if self.native_depth >= MAX_NATIVE_DEPTH {
                        return Err(self.range_error("Maximum call stack size exceeded"));
                    }
                    self.native_depth += 1;
                    self.host.meter.counted = true;
                    self.reads.fault = None;
                    let r = f(self, this, args, id);
                    let r = self.checked_native(r);
                    if self.entered {
                        let r = self.drive_entered(true);
                        self.native_depth -= 1;
                        return r;
                    }
                    self.native_depth -= 1;
                    let r = r?;
                    self.native_spent();
                    return Ok(r);
                }
                Kind::Bound(b) => {
                    let (target, bthis, bargs) = (b.0, b.1, b.2.clone());
                    let mut all = bargs;
                    all.extend_from_slice(args);
                    return self.call_counted(&target, bthis, &all);
                }
                _ => {}
            }
        }
        self.call(f, this, args)
    }

    /// What opening `v` costs the reference: nothing for a value it walks itself, else the call of its
    /// `Symbol.iterator` method. `yield*` always calls it.
    pub(crate) fn open_fuel(&mut self, v: &Value, ctx: u8) -> i32 {
        let Value::Obj(id) = v else { return 0 };
        let walked = self.walks(v);
        if walked && ctx != crate::bytecode::ITER_DELEGATE {
            return 0;
        }
        // A program getter's method is not known until it runs; it is the program's own.
        let method = self.peek(*id, SYM_ITERATOR);
        if self.is_closure(&method) || self.has_program_getter(*id, SYM_ITERATOR) {
            0
        } else {
            NATIVE_FUEL
        }
    }

    /// GetIterator for an iterator record, at what opening `v` costs: the iterator and the `next` the record keeps.
    #[inline(never)]
    pub(crate) fn open_record(&mut self, v: &Value, ctx: u8) -> Result<(Value, Value), Value> {
        if_labels! {
            if let Value::Lbl(_) = v {
                return self.open_labeled(v, ctx);
            }
        }
        let it = self.get_iterator_in(v, ctx)?;
        let cost = self.open_fuel(v, ctx);
        self.spend(cost);
        let next = self.record_next_of(v, &it)?;
        Ok((it, next))
    }

    /// Starts a native `JSON.stringify` walk that stamps the objects it visits, unless one runs already: its stamp.
    pub(crate) fn start_json_walk(&mut self) -> Option<u32> {
        if self.json_walk != 0 {
            return None;
        }
        if self.json_walks == u32::MAX {
            self.json_walks = 0;
            self.heap.clear_visits();
        }
        self.json_walks += 1;
        self.json_walk = self.json_walks;
        Some(self.json_walk)
    }

    /// Whether the reference iterates `v` itself, with no call of its `Symbol.iterator` method: a string, a
    /// collection or a built-in iterator.
    pub(crate) fn walks(&self, v: &Value) -> bool {
        match v {
            Value::Str(_) => true,
            // An array and the iterators over one, while nothing could make the iterator protocol answer otherwise.
            Value::Obj(id) if matches!(self.heap[*id as usize].kind, Kind::Array(_)) => {
                self.array_walked(*id)
            }
            Value::Obj(id)
                if matches!(
                    self.heap[*id as usize].kind,
                    Kind::Arguments(_)
                        | Kind::Bytes(_)
                        | Kind::ArrayIter { .. }
                        | Kind::ListIter { .. }
                ) =>
            {
                self.arrays_walked
            }
            Value::Obj(id) => matches!(
                self.heap[*id as usize].kind,
                Kind::Map(_)
                    | Kind::Set(_)
                    | Kind::SearchParams(_)
                    | Kind::Headers(_)
                    | Kind::MapIter { .. }
                    | Kind::StrIter { .. }
                    | Kind::ExoticIter { .. }
            ),
            _ => false,
        }
    }

    /// The `next` an iterator record over `it`, opened from `source`, keeps (see `record_next`). The reference
    /// steps a built-in iterator itself only when it opens the iterable directly; one that a `Symbol.iterator` method
    /// returned has its `next` read and called each step, as bytecode calls it.
    /// `record_next_of` once the caller read the iterator's `next` as `read`: a getter is not called again.
    pub(crate) fn record_next_read(&mut self, source: &Value, it: &Value, read: Value) -> Res {
        let reads = match it {
            Value::Obj(id) => match self.heap[*id as usize].kind {
                Kind::ArrayIter { .. }
                | Kind::MapIter { .. }
                | Kind::StrIter { .. }
                | Kind::ExoticIter { .. } => !self.walks(source),
                // The arguments object's values, which the reference's own `argumentsValues` generator steps.
                Kind::ListIter { .. } | Kind::Generator(_) | Kind::AsyncFromSync { .. } => false,
                _ => true,
            },
            _ => false,
        };
        if reads {
            Ok(read)
        } else {
            self.record_next_of(source, it)
        }
    }

    pub(crate) fn record_next_of(&mut self, source: &Value, it: &Value) -> Res {
        if let (Some((opened, next)), Value::Obj(id)) = (self.opened_next.take(), it)
            && opened == *id
        {
            return self.record_next_read(source, it, next);
        }
        if let Value::Obj(id) = it
            && matches!(
                self.heap[*id as usize].kind,
                Kind::ArrayIter { .. }
                    | Kind::MapIter { .. }
                    | Kind::StrIter { .. }
                    | Kind::ExoticIter { .. }
            )
            && !self.walks(source)
        {
            let nk = self.names.next;
            return self.get_calling_value(it, nk);
        }
        self.record_next(it)
    }

    /// What closing `it` early costs the reference: the call of a generator's or custom iterator's native `return`.
    pub(crate) fn close_fuel(&mut self, it: &Value) -> i32 {
        let Value::Obj(id) = it else { return 0 };
        match self.heap[*id as usize].kind {
            Kind::Generator(_) | Kind::IterHelper(_) => NATIVE_FUEL,
            Kind::Ordinary => {
                let key = self.names.return_;
                let method = self.peek(*id, key);
                if matches!(&method, Value::Obj(m) if matches!(self.heap[*m as usize].kind, Kind::Native { .. }))
                {
                    NATIVE_FUEL
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    pub(crate) fn is_closure(&self, v: &Value) -> bool {
        matches!(v, Value::Obj(id) if matches!(self.heap[*id as usize].kind, Kind::Closure(_)))
    }

    /// Fills the reference's fuel as a program starts; entering the program's own frame costs it nothing there.
    pub fn start_handover_fuel(&mut self) {
        self.settle_budget();
        self.host.meter.handover = HANDOVER_FUEL + 1;
        self.rebudget();
    }

    pub fn handlers_ref(&self) -> &Vec<Handler> {
        &self.handlers
    }

    pub fn handlers_mut(&mut self) -> &mut Vec<Handler> {
        &mut self.handlers
    }

    pub fn template_objs_ref(&self) -> &Vec<Option<Id>> {
        &self.template_objs
    }

    pub(crate) fn templates_ref(&self) -> &[TemplateSite] {
        &self.templates
    }

    pub fn template_objs_mut(&mut self) -> &mut Vec<Option<Id>> {
        &mut self.template_objs
    }

    /// Notes a suspend request, or a round trip that is due, every few steps.
    #[cold]
    fn checkpoint(&mut self) {
        if self.roundtrip_every > 0 {
            self.host.meter.fuel = self.roundtrip_every as i32;
            self.want_suspend();
        }
        // A long stretch of compute stops to move to a worker thread: see `offload`.
        if let Some(o) = &mut self.host.offload
            && o.at.is_some_and(|at| crate::time::Instant::now() >= at)
        {
            o.at = None;
            o.due = true;
            self.want_suspend();
        }
        if self.host.shared.requested() {
            self.want_suspend();
        }
    }

    /// Starts counting steps for the round-trip test mode.
    pub fn start_roundtrip(&mut self, every: u32) {
        self.roundtrip_every = every;
        self.settle_budget();
        self.host.meter.fuel = every as i32;
        self.rebudget();
    }

    /// Under `Clock::ThreadCpu`, whether the run is over a timeout of `ms` (see `cpu.rs`).
    #[cold]
    #[inline(never)]
    fn cpu_over(&mut self, ms: u64) -> bool {
        self.cpu
            .as_mut()
            .is_some_and(|c| c.over(Duration::from_millis(ms)))
    }

    /// Under `Clock::ThreadCpu`, the run's clock, idle until its first stretch.
    pub(crate) fn start_cpu_meter(&mut self) {
        if self.limits.clock == crate::Clock::ThreadCpu {
            match self.cpu.as_deref_mut() {
                Some(c) => c.reset(),
                None => self.cpu = Some(Box::new(crate::cpu::CpuMeter::new())),
            }
        }
    }

    pub fn check_time(&mut self) -> Result<(), Value> {
        if self.fatal.is_some() {
            return Err(Value::Undef);
        }
        if self
            .limits
            .stop
            .is_some_and(|stop| stop.load(std::sync::atomic::Ordering::Relaxed))
        {
            self.fatal = Some((DiagnosticKind::TimeoutExceeded, "Execution was stopped.".into()));
            return Err(Value::Undef);
        }
        if let Some(ms) = self.limits.timeout_ms
            && match self.cpu.is_some() {
                false => self.start.elapsed().as_millis() as u64 >= ms,
                true => self.cpu_over(ms),
            }
        {
            self.fatal = Some((
                DiagnosticKind::TimeoutExceeded,
                format!("Execution timed out after {ms}ms."),
            ));
            return Err(Value::Undef);
        }
        if self.slice.is_some() && self.slice_over() {
            let ms = self.limits.slice_ms.unwrap_or_default();
            self.fatal = Some((
                DiagnosticKind::SliceExceeded,
                format!("The program ran longer than {ms}ms without awaiting."),
            ));
            return Err(Value::Undef);
        }
        Ok(())
    }

    /// With `Limits::slice_ms`, whether the stretch in progress is over it.
    #[cold]
    #[inline(never)]
    fn slice_over(&mut self) -> bool {
        let Some(ms) = self.limits.slice_ms else {
            return false;
        };
        let limit = Duration::from_millis(ms);
        let (Some(s), cpu) = (self.slice.as_deref_mut(), self.cpu.as_deref_mut()) else {
            return false;
        };
        let Some(wall) = s.wall else {
            return false;
        };
        let Some(c) = cpu else {
            return wall.elapsed() >= limit;
        };
        let backstop = limit * crate::cpu::WAIT_BACKSTOP;
        match s.from {
            None => {
                let now = Instant::now();
                if now.saturating_duration_since(wall) >= limit / crate::cpu::SLICE_SLACK {
                    let from = if c.is_active() {
                        c.read()
                    } else {
                        c.enter_at(now);
                        (c.used(), c.total())
                    };
                    s.from = Some(from);
                    s.wall = Some(now + limit);
                }
                false
            }
            Some((used0, total0)) => {
                let now = Instant::now();
                if now < wall {
                    return false;
                }
                let (used, total) = c.read();
                let (used, total) = (used.saturating_sub(used0), total.saturating_sub(total0));
                if used >= limit || total >= backstop {
                    return true;
                }
                s.wall = Some(now + (limit - used).min(backstop - total));
                false
            }
        }
    }

    /// With `Limits::slice_ms`, a stretch starts: the run starts, or a host call it awaited delivers its outcome.
    #[cold]
    #[inline(never)]
    pub(crate) fn slice_restart(&mut self) {
        if self.limits.slice_ms.is_none() {
            return;
        }
        self.slice_restart_at(Instant::now());
    }

    /// With `Limits::slice_ms`, starts a stretch at an already-sampled wall-clock `now`.
    #[inline]
    pub(crate) fn slice_restart_at(&mut self, now: Instant) {
        if self.limits.slice_ms.is_none() {
            return;
        }
        let wall = Some(now);
        match self.slice.as_deref_mut() {
            Some(s) => s.reset(wall),
            None => self.slice = Some(Box::new(crate::cpu::Slice { from: None, wall })),
        }
    }

    /// With `Limits::slice_ms`, the stretch in progress ends as the run stops to wait on the host.
    #[cold]
    #[inline(never)]
    pub(crate) fn slice_pause(&mut self) {
        if let Some(s) = self.slice.as_deref_mut() {
            s.from = None;
            s.wall = None;
        }
    }

    /// With `Limits::slice_ms`, the run starts: a stretch starts, or, for a resumed run, the one in progress when it was
    /// suspended goes on from where it was (`carried`).
    #[cold]
    #[inline(never)]
    pub(crate) fn slice_start(&mut self, carried: &crate::cpu::Carried) {
        if self.limits.slice_ms.is_none() {
            return;
        }
        // A resumed run with no frames or jobs left is waiting on the host: no stretch is in progress until an outcome
        // arrives.
        if self.resumed && self.frames.is_empty() && self.jobs.is_empty() {
            match self.slice.as_deref_mut() {
                Some(s) => s.reset(None),
                None => {
                    self.slice = Some(Box::new(crate::cpu::Slice {
                        from: None,
                        wall: None,
                    }));
                }
            }
            return;
        }
        self.slice_restart();
        let resumed = self.resumed;
        let (Some(s), cpu) = (self.slice.as_deref_mut(), self.cpu.as_deref_mut()) else {
            return;
        };
        match cpu {
            None => {
                if let Some(wall) = s.wall {
                    s.wall = Some(wall.checked_sub(carried.stretch).unwrap_or(wall));
                }
            }
            // Measured from the resume on, against where it was: a run resumed again before each stretch had run the
            // part of the slice that isn't would never be.
            Some(c) if resumed => {
                let (used, total) = c.read();
                s.from = Some((
                    used.saturating_sub(carried.stretch),
                    total.saturating_sub(carried.stretch_total),
                ));
            }
            Some(_) => {}
        }
    }

    /// The run's active time and what it spent besides, from one reading of its clock, for its saved state.
    pub(crate) fn budget_used(&mut self) -> (Duration, crate::cpu::Carried) {
        let mut carried = crate::cpu::Carried::default();
        let used = match self.cpu.as_deref_mut() {
            Some(c) => {
                let (used, total, waited) = c.totals();
                carried.total = total;
                carried.waited = waited;
                if let Some(s) = self.slice.as_deref()
                    && let Some((used0, total0)) = s.from
                {
                    carried.stretch = used.saturating_sub(used0);
                    carried.stretch_total = total.saturating_sub(total0);
                }
                used
            }
            None => {
                if let Some(s) = self.slice.as_deref()
                    && let Some(wall) = s.wall
                {
                    carried.stretch = wall.elapsed();
                }
                self.start.elapsed()
            }
        };
        (used, carried)
    }

    /// Whether host wall-clock time needs to be recorded for the active clock or slice.
    #[inline]
    fn host_span_active(&self) -> bool {
        match self.cpu.as_deref() {
            Some(c) => c.is_active(),
            None => self.slice.as_deref().is_some_and(|s| s.wall.is_some()),
        }
    }

    /// Host work starts at an already-sampled `now`, when the active clock or slice excludes host wall time.
    #[inline]
    pub(crate) fn host_span_at(&self, now: Instant) -> Option<Instant> {
        self.host_span_active().then_some(now)
    }

    /// Host work starts, which neither the CPU time (`Clock::ThreadCpu`) nor a stretch under `Limits::slice_ms` counts:
    /// when it started on the wall clock, as each leaves out its wall-clock duration.
    #[inline]
    pub(crate) fn host_span(&mut self) -> Option<Instant> {
        self.host_span_active().then(Instant::now)
    }

    /// The host work that began at `span` ends.
    #[inline]
    pub(crate) fn end_host_span(&mut self, span: Option<Instant>) {
        let Some(at) = span else {
            return;
        };
        self.record_host_span(at);
    }

    #[cold]
    #[inline(never)]
    fn record_host_span(&mut self, at: Instant) {
        let wall = at.elapsed();
        match (self.cpu.as_deref_mut(), self.slice.as_deref_mut()) {
            (Some(c), _) => c.host(wall),
            (None, Some(s)) => {
                if let Some(w) = &mut s.wall {
                    *w += wall;
                }
            }
            (None, None) => {}
        }
    }

    // ---------- calls ----------

    /// Calls any callable value from native code and runs it to completion (or its first suspension).
    #[inline(always)]
    pub fn call(&mut self, f: &Value, this: Value, args: &[Value]) -> Res {
        // What a built-in running in label mode calls runs outside it (`label_vm.rs`).
        if_labels! {
            if self.in_label_mode() {
                return self.call_from_label_mode(f, this, args);
            }
        }
        match self.call_packed(f, this, args) {
            Ok(v) => Ok(v.get()),
            Err(e) => Err(e.get()),
        }
    }

    /// `call` as it is outside label mode.
    #[cfg(feature = "labels")]
    pub(crate) fn call_direct(&mut self, f: &Value, this: Value, args: &[Value]) -> Res {
        match self.call_packed(f, this, args) {
            Ok(v) => Ok(v.get()),
            Err(e) => Err(e.get()),
        }
    }

    /// `call` with each outcome packed in one word, so it comes back in registers: a two-word `Value` returned
    /// through memory stalls the caller's reload on store forwarding, measurably on short callbacks.
    #[inline(never)]
    fn call_packed(&mut self, f: &Value, this: Value, args: &[Value]) -> Result<Slot, Slot> {
        let probe = 0u8;
        if let Value::Obj(id) = *f
            && matches!(self.heap[id as usize].kind, Kind::Closure(_))
            && self.native_depth < MAX_NATIVE_DEPTH
            && self.stack_base.abs_diff(&probe as *const u8 as usize) <= self.stack_budget
        {
            let fpos = self.stack.len();
            self.push(*f);
            self.push(this);
            self.stack.extend(args.iter().map(|v| Slot::pack(*v)));
            self.push_closure_frame(id, fpos, args.len(), true)
                .map_err(Slot::pack)?;
            self.native_depth += 1;
            let r = self.run_callback();
            self.native_depth -= 1;
            return match r {
                Ok(Exit::Return(v)) | Ok(Exit::Yield(v)) => Ok(v),
                Ok(Exit::Suspend) => Ok(Slot::UNDEF),
                Err(e) => Err(Slot::pack(e)),
            };
        }
        self.call_slow(f, this, args)
            .map(Slot::pack)
            .map_err(Slot::pack)
    }

    /// Whether the native stack the run may use is spent: a call, or a built-in recursing on it, fails with a
    /// RangeError then.
    pub(crate) fn stack_spent(&self) -> bool {
        let probe = 0u8;
        self.stack_base.abs_diff(&probe as *const u8 as usize) > self.stack_budget
    }

    fn call_slow(&mut self, f: &Value, this: Value, args: &[Value]) -> Res {
        if self.stack_spent() {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        let Value::Obj(id) = f else {
            return Err(self.type_error("The called value is not a function."));
        };
        let id = *id;
        match &self.heap[id as usize].kind {
            Kind::Closure(_) => {
                if self.native_depth >= MAX_NATIVE_DEPTH {
                    return Err(self.range_error("Maximum call stack size exceeded"));
                }
                let fpos = self.stack.len();
                self.push(*f);
                self.push(this);
                self.stack.extend(args.iter().map(|v| Slot::pack(*v)));
                self.push_closure_frame(id, fpos, args.len(), true)?;
                self.native_depth += 1;
                let r = self.run_callback();
                self.native_depth -= 1;
                match r {
                    Ok(Exit::Return(v)) | Ok(Exit::Yield(v)) => Ok(v.get()),
                    Ok(Exit::Suspend) => Ok(Value::Undef),
                    Err(e) => Err(e),
                }
            }
            #[cfg(feature = "labels")]
            Kind::Native { f, fast, .. } if fast.is_label() => {
                let (f, fast) = (*f, *fast);
                self.call_labeled_slice(fast, f, id, this, args)
            }
            Kind::Native { f, .. } => {
                let f = *f;
                if self.native_depth >= MAX_NATIVE_DEPTH {
                    return Err(self.range_error("Maximum call stack size exceeded"));
                }
                self.native_depth += 1;
                self.host.meter.counted = false;
                self.reads.fault = None;
                let r = f(self, this, args, id);
                let r = self.checked_native(r);
                if self.entered {
                    let r = self.drive_entered(false);
                    self.native_depth -= 1;
                    return r;
                }
                self.native_depth -= 1;
                // Only a call from bytecode stands for the reference's own call of the built-in.
                self.host.meter.bytecode = false;
                r
            }
            Kind::Bound(b) => {
                let (target, bthis, bargs) = (b.0, b.1, b.2.clone());
                let mut all = bargs;
                all.extend_from_slice(args);
                self.call(&target, bthis, &all)
            }
            Kind::Namespace(ns) if ns.is_root() => {
                let message = format!("{} is not a function.", self.atoms.text(ns.name));
                Err(self.type_error(&message))
            }
            Kind::Namespace(_) => {
                let r = crate::host::call_namespace(self, id, args, *f);
                if self.entered {
                    return self.drive_entered(false);
                }
                r
            }
            _ => Err(self.type_error("The called value is not a function.")),
        }
    }

    /// The frames that count toward the call-stack limit: the reference runs its built-ins as internal code, which
    /// does not count, so native frames do not either.
    /// Only asked once more than `MAX_DEPTH` frames run, where `push_frame` keeps the count.
    #[inline]
    fn program_depth(&self) -> usize {
        self.frames.last().map_or(0, |f| f.depth as usize)
    }

    /// Pushes a frame. Above `MAX_DEPTH` frames, where the call-stack limit is checked, the frame also records how
    /// many frames count toward it (all but native ones): counted once on crossing, then kept from the frame below.
    #[inline]
    pub(crate) fn push_frame(&mut self, mut f: Box<Frame>) {
        let len = self.frames.len();
        if len >= MAX_DEPTH {
            let below = match len {
                MAX_DEPTH => self.counted_frames(),
                _ => self.frames[len - 1].depth,
            };
            f.depth = below + u32::from(!matches!(f.kind, FrameKind::Native(..)));
        }
        self.frames.push(f);
    }

    #[cold]
    #[inline(never)]
    fn counted_frames(&self) -> u32 {
        self.frames
            .iter()
            .filter(|f| !matches!(f.kind, FrameKind::Native(..)))
            .count() as u32
    }

    /// Counts every frame toward the call-stack limit again, after the frames were replaced at once.
    pub(crate) fn recount_frames(&mut self) {
        let mut depth = 0;
        for f in &mut self.frames {
            depth += u32::from(!matches!(f.kind, FrameKind::Native(..)));
            f.depth = depth;
        }
    }

    /// Pushes a native frame for the built-in `callee` called on `this`, with `locals` as its first slots, and has
    /// its caller run it: the frame starts at its step function's start (see `native.rs`). The built-in returns what
    /// this returns.
    pub(crate) fn enter_native(
        &mut self,
        op: crate::native::NativeOp,
        callee: Id,
        this: Value,
        locals: &[Value],
    ) -> Res {
        self.enter_native_with(op, 0, Value::Obj(callee), this, locals)
    }

    /// `enter_native` for one of a family's steps (see `native::NativeOp::Arrays`).
    pub(crate) fn enter_native_sub(
        &mut self,
        op: crate::native::NativeOp,
        sub: u16,
        callee: Id,
        this: Value,
        locals: &[Value],
    ) -> Res {
        self.enter_native_with(op, sub, Value::Obj(callee), this, locals)
    }

    /// `enter_native` for a frame no built-in's call made (a job's), or whose callee is not at hand.
    pub(crate) fn enter_native_with(
        &mut self,
        op: crate::native::NativeOp,
        sub: u16,
        callee: Value,
        this: Value,
        locals: &[Value],
    ) -> Res {
        if self.frames.len() >= 3 * MAX_DEPTH {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        let base = self.stack.len() + 2;
        self.stack.reserve(2 + locals.len());
        self.stack.push(Slot::pack(callee));
        self.stack.push(Slot::pack(this));
        self.stack.extend(locals.iter().map(|v| Slot::pack(*v)));
        self.push_native_frame(op, sub, base);
        Ok(Value::Undef)
    }

    /// `enter_native_with` with the callee, the receiver and the slots already packed.
    pub(crate) fn enter_native_slots(
        &mut self,
        op: crate::native::NativeOp,
        sub: u16,
        callee: Slot,
        this: Slot,
        locals: &[Slot],
    ) -> Res {
        if self.frames.len() >= 3 * MAX_DEPTH {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        let base = self.stack.len() + 2;
        self.stack.reserve(2 + locals.len());
        self.stack.push(callee);
        self.stack.push(this);
        self.stack.extend_from_slice(locals);
        self.push_native_frame(op, sub, base);
        Ok(Value::Undef)
    }

    /// Retires `frame` into `self.spare_frames` up to [`MAX_SPARE_FRAMES`], clearing any
    /// extra-argument buffer immediately while keeping `func` / `upvals` intact so recursive and
    /// callback-heavy calls reuse them without atomic refcount churn (`Full` GC and `trim_idle()`
    /// drop all spare frames).
    #[inline(always)]
    fn retire_frame(&mut self, mut frame: Box<Frame>) {
        if self.spare_frames.len() < MAX_SPARE_FRAMES {
            if !frame.extra.is_empty() {
                frame.extra = Box::default();
            }
            self.spare_frames.push(frame);
        }
    }

    /// Pushes the frame of a native frame whose slots start at `base`, and flags it entered.
    #[inline(always)]
    fn push_native_frame(&mut self, op: crate::native::NativeOp, sub: u16, base: usize) {
        let hbase = self.handlers.len() as u32;
        match self.spare_frames.pop() {
            // Reuse a retired frame in place; one that ran a native frame keeps the shared code and no upvalues.
            Some(mut f) => {
                if !Arc::ptr_eq(&f.func, &self.native_proto) {
                    f.func = self.native_proto.clone();
                }
                if !f.upvals.is_empty() {
                    f.upvals = self.no_upvals.clone();
                }
                if !f.extra.is_empty() {
                    f.extra = Box::default();
                }
                f.pc = crate::native::START;
                f.base = base;
                f.hbase = hbase;
                f.argc = 0;
                f.kind = FrameKind::Native(op, sub);
                f.is_base = false;
                f.yield_pc = NO_YIELD;
                self.push_frame(f);
            }
            None => self.push_frame(Box::new(Frame {
                func: self.native_proto.clone(),
                pc: crate::native::START,
                base,
                upvals: self.no_upvals.clone(),
                hbase,
                extra: Box::default(),
                argc: 0,
                kind: FrameKind::Native(op, sub),
                is_base: false,
                yield_pc: NO_YIELD,
                depth: 0,
            })),
        }
        self.entered = true;
    }

    /// Makes the native frame a job pushed the base of the run that runs it.
    pub(crate) fn take_entered(&mut self) {
        self.entered = false;
        if let Some(f) = self.frames.last_mut() {
            f.is_base = true;
        }
    }

    /// Runs the native frame a built-in called from native code pushed, to its result.
    pub(crate) fn drive_entered(&mut self, counted: bool) -> Res {
        self.entered = false;
        self.host.meter.bytecode = false;
        if let Some(f) = self.frames.last_mut() {
            f.is_base = true;
            f.argc = counted as u32;
        }
        match self.run_callback() {
            Ok(Exit::Return(v)) | Ok(Exit::Yield(v)) => Ok(v.get()),
            Ok(Exit::Suspend) => Ok(Value::Undef),
            Err(e) => Err(e),
        }
    }

    /// Pushes a frame for the closure at `stack[fpos]`, with receiver and `argc` arguments above it.
    /// The plain-closure fast path handles retired-frame reuse without
    /// `extra` args, async coroutine setup, or `MAX_DEPTH` counting; keeping it here rather than
    /// in `run_frames` or `call_op` accelerates both `Op::Call` and `call_packed` callbacks
    /// without adding register pressure to the dispatch loop or native calls.
    #[inline(never)]
    fn push_closure_frame(
        &mut self,
        id: Id,
        fpos: usize,
        argc: usize,
        is_base: bool,
    ) -> Result<(), Value> {
        if !self.spare_frames.is_empty()
            && self.budget > 1
            && self.frames.len() < MAX_DEPTH
            && let Kind::Closure(c) = &self.heap[id as usize].kind
            && c.proto.class == 0
            && !c.proto.is_async
            && (argc <= c.proto.nparams as usize || !c.proto.needs_extra)
        {
            self.budget -= 1;
            let base = fpos + 2;
            if c.proto.is_arrow {
                self.stack[fpos + 1] = c.this;
            }
            let np = c.proto.nparams as usize;
            let nlocals = c.proto.nlocals as usize;
            if argc > np {
                self.stack.truncate(base + np);
            }
            if self.stack.len() != base + nlocals {
                self.stack.resize(base + nlocals, Slot::UNDEF);
            }
            let Some(mut spare) = self.spare_frames.pop() else {
                unreachable!();
            };
            if !Arc::ptr_eq(&spare.func, &c.proto) {
                spare.func = c.proto.clone();
            }
            if !Arc::ptr_eq(&spare.upvals, &c.upvals)
                && !(spare.upvals.is_empty() && c.upvals.is_empty())
            {
                spare.upvals = c.upvals.clone();
            }
            if !spare.extra.is_empty() {
                spare.extra = Box::default();
            }
            spare.pc = 0;
            spare.base = base;
            spare.hbase = self.handlers.len() as u32;
            spare.argc = argc as u32;
            spare.kind = FrameKind::Normal;
            spare.is_base = is_base;
            spare.yield_pc = NO_YIELD;
            self.frames.push(spare);
            return Ok(());
        }
        self.push_closure_frame_slow(id, fpos, argc, is_base)
    }

    #[cold]
    #[inline(never)]
    fn push_closure_frame_slow(
        &mut self,
        id: Id,
        fpos: usize,
        argc: usize,
        is_base: bool,
    ) -> Result<(), Value> {
        let mut c = match &self.heap[id as usize].kind {
            Kind::Closure(c) => c.as_ref(),
            _ => return Ok(()),
        };
        // A class constructor runs only for `new` (see `classes.rs`).
        if c.proto.class != 0 && !std::mem::take(&mut self.constructing) {
            self.stack.truncate(fpos);
            return Err(self.class_call_error(id));
        }
        // The reference counts the program's own frame and refuses a call once more than `MAX_DEPTH` are running:
        // `MAX_DEPTH` frames may run above the program.
        if self.frames.len() > MAX_DEPTH && self.program_depth() > MAX_DEPTH {
            self.stack.truncate(fpos);
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        // `tick`, whose slow path may also stop the frame at its entry for a suspend.
        self.budget -= 1;
        if self.budget <= 0 {
            return self.push_closure_frame_out(id, fpos, argc, is_base);
        }
        if c.proto.is_arrow {
            self.stack[fpos + 1] = c.this;
        }
        let base = fpos + 2;
        let np = c.proto.nparams as usize;
        let mut extra: Box<[Value]> = Box::default();
        if argc > np {
            if c.proto.needs_extra {
                extra = self.stack.drain(base + np..).map(Slot::get).collect();
            } else {
                self.stack.truncate(base + np);
            }
        }
        let target_len = base + c.proto.nlocals as usize;
        if self.stack.len() != target_len {
            self.stack.resize(target_len, Slot::UNDEF);
        }
        let hbase = self.handlers.len() as u32;
        let kind = if c.proto.is_async && !c.proto.is_generator {
            let is_program = c.proto.is_program;
            let promise = if is_program {
                None
            } else {
                Some(self.new_promise())
            };
            let coro = self.new_coroutine(promise);
            let Kind::Closure(reloaded) = &self.heap[id as usize].kind else {
                return Ok(());
            };
            c = reloaded.as_ref();
            FrameKind::Async(coro)
        } else {
            FrameKind::Normal
        };
        // Reuse a retired frame and write its fields in place: building a fresh one on the stack and copying it in
        // stalls on store forwarding. Keep its existing `func`/`upvals` `Arc`s when they already match to avoid
        // atomic refcount churn on recursive and callback-heavy calls.
        match self.spare_frames.pop() {
            Some(mut spare) => {
                if !Arc::ptr_eq(&spare.func, &c.proto) {
                    spare.func = c.proto.clone();
                }
                if !Arc::ptr_eq(&spare.upvals, &c.upvals)
                    && !(spare.upvals.is_empty() && c.upvals.is_empty())
                {
                    spare.upvals = c.upvals.clone();
                }
                if !extra.is_empty() || !spare.extra.is_empty() {
                    spare.extra = extra;
                }
                spare.pc = 0;
                spare.base = base;
                spare.hbase = hbase;
                spare.argc = argc as u32;
                spare.kind = kind;
                spare.is_base = is_base;
                spare.yield_pc = NO_YIELD;
                self.push_frame(spare);
            }
            None => {
                let frame = Box::new(Frame {
                    func: c.proto.clone(),
                    pc: 0,
                    base,
                    upvals: c.upvals.clone(),
                    hbase,
                    extra,
                    argc: argc as u32,
                    kind,
                    is_base,
                    yield_pc: NO_YIELD,
                    depth: 0,
                });
                self.push_frame(frame);
            }
        }
        Ok(())
    }

    /// `push_closure_frame` past its step budget: the budget's slow path, then the push again with the step spent. A
    /// suspend someone wants (not the collector) puts an `EntryPause` frame above the new one, so loop-free recursion
    /// stops too, and the dispatch loop takes no step of its own for it.
    #[cold]
    #[inline(never)]
    fn push_closure_frame_out(
        &mut self,
        id: Id,
        fpos: usize,
        argc: usize,
        is_base: bool,
    ) -> Result<(), Value> {
        self.budget_out(true)?;
        self.budget += 1;
        // The check before took a class constructor's `new`.
        if let Kind::Closure(c) = &self.heap[id as usize].kind
            && c.proto.class != 0
        {
            self.constructing = true;
        }
        self.push_closure_frame(id, fpos, argc, is_base)?;
        if self.suspend_wanted && !self.gc.owns_suspend() {
            self.push_entry_pause();
        }
        Ok(())
    }

    /// Pushes an `EntryPause` frame, a new one: taking a retired frame would change which frame the next call
    /// reuses, which the call-stack limit counts by its old kind until it is written (see `push_frame`).
    #[cold]
    #[inline(never)]
    fn push_entry_pause(&mut self) {
        let base = self.stack.len() + 2;
        self.stack.extend_from_slice(&[Slot::UNDEF, Slot::UNDEF]);
        self.frames.push(Box::new(Frame {
            func: self.native_proto.clone(),
            pc: crate::native::START,
            base,
            upvals: self.no_upvals.clone(),
            hbase: self.handlers.len() as u32,
            extra: Box::default(),
            argc: 0,
            kind: FrameKind::Native(crate::native::NativeOp::EntryPause, 0),
            is_base: false,
            yield_pc: NO_YIELD,
            depth: 0,
        }));
    }

    /// Pushes a closure's frame for a call whose callee, receiver and arguments are on the stack from `fpos`.
    pub(crate) fn enter_closure(&mut self, id: Id, fpos: usize, argc: usize) -> Result<(), Value> {
        self.push_closure_frame(id, fpos, argc, false)
    }

    #[inline]
    fn call_native_op(
        &mut self,
        f: NativeFn,
        id: Id,
        this: Value,
        args: &[Value],
    ) -> Result<bool, Value> {
        self.host.meter.counted = true;
        self.convert_ok = true;
        self.reads.fault = None;
        let r = f(self, this, args, id);
        let r = self.checked_native(r);
        self.convert_ok = false;
        if self.convert_req.is_some() {
            self.convert_native(id, this, args, true, false)?;
            return Ok(true);
        }
        if self.entered {
            // The frame says how its call ends when it finishes; nothing set before that counts.
            self.entered = false;
            self.host.meter.bytecode = false;
            if let Some(f) = self.frames.last_mut() {
                f.argc = 1;
            }
            return Ok(true);
        }
        self.push(r?);
        self.native_spent();
        Ok(false)
    }

    /// Outlined from `call_op` so the `[Value; 8]` stack buffer and native-call bookkeeping do not
    /// grow `call_op`'s frame or spill registers on the `Kind::Closure` fast path.
    #[inline(never)]
    pub(crate) fn call_native_dispatch(
        &mut self,
        f: NativeFn,
        id: Id,
        fpos: usize,
        argc: usize,
    ) -> Result<bool, Value> {
        if argc == 0 {
            let this = self.stack[fpos + 1].get();
            self.stack.truncate(fpos);
            return self.call_native_op(f, id, this, &[]);
        }
        if argc == 1 {
            let a0 = self.stack[fpos + 2].get();
            let this = self.stack[fpos + 1].get();
            self.stack.truncate(fpos);
            return self.call_native_op(f, id, this, &[a0]);
        }
        if argc == 2 {
            let a0 = self.stack[fpos + 2].get();
            let a1 = self.stack[fpos + 3].get();
            let this = self.stack[fpos + 1].get();
            self.stack.truncate(fpos);
            return self.call_native_op(f, id, this, &[a0, a1]);
        }
        if argc <= 8 {
            let mut buf = [Value::Undef; 8];
            for (dst, slot) in buf[..argc].iter_mut().zip(&self.stack[fpos + 2..]) {
                *dst = slot.get();
            }
            let this = self.stack[fpos + 1].get();
            self.stack.truncate(fpos);
            return self.call_native_op(f, id, this, &buf[..argc]);
        }
        let mut args = self.arg_pool.pop().unwrap_or_default();
        args.extend(self.stack.drain(fpos + 2..).map(Slot::get));
        let this = self.pop();
        self.stack.pop();
        let res = self.call_native_op(f, id, this, &args);
        args.clear();
        self.arg_pool.push(args);
        res
    }

    #[inline(always)]
    fn lookup_map_key_slot(&self, s: Slot) -> Option<crate::object::MapKey> {
        if s.is_num() {
            let n = s.f();
            let n = if n == 0.0 { 0.0 } else { n };
            return Some(crate::object::MapKey::Num(if n.is_nan() {
                f64::NAN.to_bits()
            } else {
                n.to_bits()
            }));
        }
        self.lookup_map_key(&s.get())
    }

    /// Fast native dispatch for `Generator.prototype.next`, `String.prototype.charCodeAt`,
    /// pure-numeric 1-arg/2-arg `Math.*`, `Array.isArray`, `Array.prototype.{push,pop}`,
    /// `Map.prototype.{get,has}`, and `Set.prototype.has` directly on stack `Slot`s, falling back
    /// to `call_native_dispatch` otherwise. Outlined with the same 4-arg register signature as
    /// `call_native_dispatch` so `call_op` stays small and tail-calls both paths without spilling
    /// `argc`.
    #[inline(never)]
    fn call_fast_native(
        &mut self,
        fast: FastMath,
        id: Id,
        fpos: usize,
        argc: usize,
    ) -> Result<bool, Value> {
        use crate::builtins::string::{imul, math_max2, math_min2, math_round};
        if fast == FastMath::GeneratorNext {
            if let Some(g) = self.suspended_generator(self.stack[fpos + 1]) {
                let sent = if argc > 0 {
                    self.stack[fpos + 2]
                } else {
                    Slot::UNDEF
                };
                self.stack.truncate(fpos);
                self.spend(NATIVE_FUEL);
                if self.enter_generator(g, Resume::Result, false) {
                    self.stack.push(sent);
                }
                return Ok(true);
            }
        } else if fast == FastMath::ArrayIsArray {
            let is_arr = argc >= 1
                && self.stack[fpos + 2]
                    .obj()
                    .is_some_and(|oid| matches!(self.heap[oid as usize].kind, Kind::Array(_)));
            self.stack[fpos] = Slot::bool(is_arr);
            self.stack.truncate(fpos + 1);
            self.spend(NATIVE_FUEL);
            return Ok(false);
        } else if fast == FastMath::ArrayPush {
            // `a_push` with `argc == 1` relies solely on `NATIVE_FUEL * FUEL_BYTES` (100 B >=
            // `ELEMENT_BYTES`) via `spend(NATIVE_FUEL)` (`charge_growth(vm, 1)` is a no-op), so
            // this preserves exact `max_heap_bytes` enforcement when `heap_meter` is active.
            if argc == 1
                && !self.heap.marking
                && let Some(oid) = self.stack[fpos + 1].obj()
                && self.heap[oid as usize].flags == 0
            {
                let val = self.stack[fpos + 2];
                if val.obj().is_none()
                    && !val.is_lbl()
                    && let Kind::Array(items) = &mut self.heap[oid as usize].kind
                    && items.len() < self.gc.max_array_len as usize
                {
                    items.push(val);
                    self.stack[fpos] = Slot::index(items.len());
                    self.stack.truncate(fpos + 1);
                    self.spend(NATIVE_FUEL);
                    return Ok(false);
                }
            }
        } else if fast == FastMath::ArrayPop {
            // `a_pop` allocates nothing; `spend(NATIVE_FUEL)` preserves exact heap-meter pacing.
            if !self.heap.marking
                && let Some(oid) = self.stack[fpos + 1].obj()
                && self.heap[oid as usize].flags == 0
                && let Kind::Array(items) = &mut self.heap[oid as usize].kind
            {
                let popped = match items.pop() {
                    Some(s) if !s.is_uninit() => s,
                    _ => Slot::UNDEF,
                };
                self.stack[fpos] = popped;
                self.stack.truncate(fpos + 1);
                self.spend(NATIVE_FUEL);
                return Ok(false);
            }
        } else if fast == FastMath::MapGet {
            if let Some(oid) = self.stack[fpos + 1].obj()
                && matches!(self.heap[oid as usize].kind, Kind::Map(_))
            {
                let key_slot = if argc >= 1 {
                    self.stack[fpos + 2]
                } else {
                    Slot::UNDEF
                };
                let out = match self.lookup_map_key_slot(key_slot) {
                    Some(key) => {
                        let Kind::Map(m) = &self.heap[oid as usize].kind else {
                            unreachable!();
                        };
                        m.get_slot(key).unwrap_or(Slot::UNDEF)
                    }
                    None => Slot::UNDEF,
                };
                self.stack[fpos] = out;
                self.stack.truncate(fpos + 1);
                self.spend(NATIVE_FUEL);
                return Ok(false);
            }
        } else if fast == FastMath::MapHas {
            if let Some(oid) = self.stack[fpos + 1].obj()
                && matches!(self.heap[oid as usize].kind, Kind::Map(_))
            {
                let key_slot = if argc >= 1 {
                    self.stack[fpos + 2]
                } else {
                    Slot::UNDEF
                };
                let found = self.lookup_map_key_slot(key_slot).is_some_and(|key| {
                    let Kind::Map(m) = &self.heap[oid as usize].kind else {
                        unreachable!();
                    };
                    m.has(key)
                });
                self.stack[fpos] = Slot::bool(found);
                self.stack.truncate(fpos + 1);
                self.spend(NATIVE_FUEL);
                return Ok(false);
            }
        } else if fast == FastMath::SetHas {
            if let Some(oid) = self.stack[fpos + 1].obj()
                && matches!(self.heap[oid as usize].kind, Kind::Set(_))
            {
                let key_slot = if argc >= 1 {
                    self.stack[fpos + 2]
                } else {
                    Slot::UNDEF
                };
                let found = self.lookup_map_key_slot(key_slot).is_some_and(|key| {
                    let Kind::Set(s) = &self.heap[oid as usize].kind else {
                        unreachable!();
                    };
                    s.has(key)
                });
                self.stack[fpos] = Slot::bool(found);
                self.stack.truncate(fpos + 1);
                self.spend(NATIVE_FUEL);
                return Ok(false);
            }
        } else {
            let res = if argc == 1 {
                let a = self.stack[fpos + 2];
                if a.is_num() {
                    let x = a.f();
                    match fast {
                        FastMath::StrCharCodeAt => {
                            let this = self.stack[fpos + 1];
                            if this.is_str() {
                                let i = if x > -1.0 && x < i32::MAX as f64 {
                                    Some(x as i32 as usize)
                                } else if x.is_nan() {
                                    Some(0)
                                } else if x >= i32::MAX as f64 && x < usize::MAX as f64 {
                                    Some(x as usize)
                                } else {
                                    None
                                };
                                Some(
                                    i.and_then(|i| self.atoms.sref(this.payload()).code_unit(i))
                                        .map_or(f64::NAN, f64::from),
                                )
                            } else {
                                None
                            }
                        }
                        FastMath::Floor => Some(x.floor()),
                        FastMath::Ceil => Some(x.ceil()),
                        FastMath::Trunc => Some(x.trunc()),
                        FastMath::Round => Some(math_round(x)),
                        FastMath::Abs => Some(x.abs()),
                        FastMath::Sqrt => Some(x.sqrt()),
                        FastMath::Sin => Some(x.sin()),
                        FastMath::Cos => Some(x.cos()),
                        FastMath::Log => Some(x.ln()),
                        FastMath::Fround => Some(x as f32 as f64),
                        _ => None,
                    }
                } else if fast == FastMath::StrCharCodeAt && a == Slot::UNDEF {
                    let this = self.stack[fpos + 1];
                    this.is_str().then(|| {
                        self.atoms
                            .sref(this.payload())
                            .code_unit(0)
                            .map_or(f64::NAN, f64::from)
                    })
                } else {
                    None
                }
            } else if argc == 2 {
                let a = self.stack[fpos + 2];
                let b = self.stack[fpos + 3];
                if a.is_num() && b.is_num() {
                    let (x, y) = (a.f(), b.f());
                    match fast {
                        FastMath::Min => Some(math_min2(x, y)),
                        FastMath::Max => Some(math_max2(x, y)),
                        FastMath::Imul => Some(imul(x, y)),
                        _ => None,
                    }
                } else {
                    None
                }
            } else if argc == 0 && fast == FastMath::StrCharCodeAt {
                let this = self.stack[fpos + 1];
                this.is_str().then(|| {
                    self.atoms
                        .sref(this.payload())
                        .code_unit(0)
                        .map_or(f64::NAN, f64::from)
                })
            } else {
                None
            };
            if let Some(res) = res {
                self.stack[fpos] = Slot::num(res);
                self.stack.truncate(fpos + 1);
                self.spend(NATIVE_FUEL);
                return Ok(false);
            }
        }
        // Once the run holds a labeled value, every built-in has a label class instead of its fast path (`label_vm.rs`).
        if_labels! {
            if fast.is_label() {
                return self.call_labeled(fast, id, fpos, argc);
            }
        }
        let Kind::Native { f, .. } = self.heap[id as usize].kind else {
            unreachable!();
        };
        self.call_native_dispatch(f, id, fpos, argc)
    }

    /// Outlined from `call_op` so bound-function argument splicing and its loop do not cause LLVM
    /// to hoist loop-invariant constants into `call_op`'s prologue.
    #[cold]
    #[inline(never)]
    fn call_bound(&mut self, mut id: Id, fpos: usize, mut argc: usize) -> Result<bool, Value> {
        loop {
            let Kind::Bound(b) = &self.heap[id as usize].kind else {
                return self.call_op(argc);
            };
            let (target, bthis, bargs) = (b.0, b.1, b.2.clone());
            let n = bargs.len();
            self.stack[fpos] = Slot::pack(target);
            self.stack[fpos + 1] = Slot::pack(bthis);
            let tail = self.stack.split_off(fpos + 2);
            self.stack.extend(bargs.into_iter().map(Slot::pack));
            self.stack.extend(tail);
            argc += n;
            let Some(next) = self.stack[fpos].obj() else {
                return self.call_op(argc);
            };
            id = next;
        }
    }

    /// The `Call` instruction: returns whether a frame was pushed.
    #[inline(never)]
    pub(crate) fn call_op(&mut self, argc: usize) -> Result<bool, Value> {
        let fpos = self.stack.len() - argc - 2;
        let Some(id) = self.stack[fpos].obj() else {
            if_labels! {
                if self.stack[fpos].is_lbl() {
                    return self.call_labeled_callee(argc);
                }
            }
            self.stack.truncate(fpos);
            return Err(self.not_a_function());
        };
        match &self.heap[id as usize].kind {
            Kind::Closure(_) => {
                self.push_closure_frame(id, fpos, argc, false)?;
                Ok(true)
            }
            Kind::Native { f, fast, .. } => {
                let (f, fast) = (*f, *fast);
                if fast != FastMath::None {
                    return self.call_fast_native(fast, id, fpos, argc);
                }
                self.call_native_dispatch(f, id, fpos, argc)
            }
            Kind::Bound(_) => self.call_bound(id, fpos, argc),
            // The namespace itself is not a function.
            Kind::Namespace(ns) if ns.is_root() => {
                self.stack.truncate(fpos);
                let message = format!("{} is not a function.", self.atoms.text(ns.name));
                let e = self.type_error(&message);
                Err(self.at_site(e, crate::bytecode::Site::Object))
            }
            Kind::Namespace(_) => {
                let callee = self.stack[fpos].get();
                let args: Vec<Value> = self.stack.drain(fpos + 2..).map(Slot::get).collect();
                self.stack.truncate(fpos);
                // Program getters in the arguments are read ahead, then the call made again (see `conversion.rs`).
                self.convert_ok = true;
                let r = crate::host::call_namespace(self, id, &args, callee);
                self.convert_ok = false;
                if self.convert_req.is_some() {
                    self.convert_native(id, Value::Undef, &args, false, false)?;
                    return Ok(true);
                }
                let r = r?;
                // A call that waits for promises in its arguments runs in a native frame (see `cross.rs`).
                if std::mem::take(&mut self.entered) {
                    self.host.meter.bytecode = false;
                    if let Some(f) = self.frames.last_mut() {
                        f.argc = 1;
                    }
                    return Ok(true);
                }
                self.push(r);
                Ok(false)
            }
            _ => {
                self.stack.truncate(fpos);
                Err(self.not_a_function())
            }
        }
    }

    /// How the running call or `new` instruction names its callee, as the reference does: `o.f`, or "The called
    /// value" when it cannot be named.
    fn callee_name(&self) -> String {
        self.call_site().unwrap_or("The called value").to_owned()
    }

    /// The name of the callee of the call or `new` the running code is in, natives included, when it has one. A
    /// native frame makes its calls for the bytecode below it, as a built-in that called from Rust did.
    pub(crate) fn call_site(&self) -> Option<&str> {
        self.frames
            .iter()
            .rev()
            .find(|f| !matches!(f.kind, FrameKind::Native(..)))
            .and_then(|f| f.func.callee(f.pc.wrapping_sub(1)))
    }

    /// The source offset of that call, where an error about what it returns points.
    #[allow(dead_code)]
    pub(crate) fn call_offset(&self) -> Option<u32> {
        self.call_location().map(crate::bytecode::CallSite::offset)
    }

    /// The source site (byte offset and module source index) of the innermost non-native call.
    #[inline]
    pub(crate) fn call_location(&self) -> Option<crate::bytecode::CallSite> {
        let frame = self
            .frames
            .iter()
            .rev()
            .find(|f| !matches!(f.kind, FrameKind::Native(..)))?;
        let offset = frame.func.meta.pos.get(frame.pc.wrapping_sub(1)).copied()?;
        if self.program.is_none() {
            return Some(crate::bytecode::CallSite::from_tag(
                frame.func.source_tag,
                offset,
            ));
        }
        Some(self.call_location_with_program(frame.func.source(), offset))
    }

    #[cold]
    #[inline(never)]
    fn call_location_with_program(&self, source: u32, offset: u32) -> crate::bytecode::CallSite {
        let offset = if source == 0 && !self.in_program(offset) {
            self.program_site().unwrap_or(offset)
        } else {
            offset
        };
        crate::bytecode::CallSite::new(offset, source)
    }

    /// Whether `offset` is in the program's own lines (`Runtime::program_lines`; every offset without them).
    pub(crate) fn in_program(&self, offset: u32) -> bool {
        self.program
            .is_none_or(|(start, end)| (start..end).contains(&offset))
    }

    /// The site of the innermost frame on the stack that is in the program's own lines.
    fn program_site(&self) -> Option<u32> {
        self.frames
            .iter()
            .rev()
            .filter(|f| !matches!(f.kind, FrameKind::Native(..)) && f.func.source() == 0)
            .filter_map(|f| f.func.meta.pos.get(f.pc.wrapping_sub(1)).copied())
            .find(|&o| self.in_program(o))
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn not_a_function(&mut self) -> Value {
        let name = self.callee_name();
        let e = self.type_error(&format!("{name} is not a function."));
        self.at_site(e, crate::bytecode::Site::Object)
    }

    #[inline(never)]
    pub(crate) fn construct_op(&mut self, argc: usize) -> Result<bool, Value> {
        let fpos = self.stack.len() - argc - 2;
        let callee = self.stack[fpos].get();
        if_labels! {
            if let Value::Lbl(_) = callee {
                return self.construct_labeled_callee(argc);
            }
        }
        if let Value::Obj(id) = callee
            && self.class_of(&callee) != 0
        {
            self.construct_class(id, id, fpos, argc)?;
            return Ok(true);
        }
        let args: Vec<Value> = self.stack.drain(fpos + 2..).map(Slot::get).collect();
        self.stack.truncate(fpos);
        if let Value::Obj(id) = callee
            && let Kind::Native { f, ctor: true, .. } = &self.heap[id as usize].kind
        {
            let f = *f;
            if_labels! {
                if let Kind::Native { fast, .. } = self.heap[id as usize].kind
                    && fast.is_label()
                {
                    return self.construct_labeled(fast, f, id, args);
                }
            }
            self.host.meter.counted = false;
            self.convert_ok = true;
            self.reads.fault = None;
            let r = f(self, Value::Uninit, &args, id);
            let r = self.checked_native(r);
            self.convert_ok = false;
            if self.convert_req.is_some() {
                self.convert_native(id, Value::Uninit, &args, false, true)?;
                return Ok(true);
            }
            if std::mem::take(&mut self.entered) {
                return Ok(true);
            }
            self.host.meter.bytecode = false;
            self.push(r?);
            return Ok(false);
        }
        Err(self.not_a_constructor(callee))
    }

    #[cold]
    #[inline(never)]
    fn not_a_constructor(&mut self, callee: Value) -> Value {
        let name = self.callee_name();
        let kind = callee.as_obj().map(|id| &self.heap[id as usize].kind);
        // `Array.fromAsync` is a function of the reference's prelude.
        let prelude = callee
            .as_obj()
            .is_some_and(|id| crate::builtins::array::is_from_async(self, id));
        let message = match kind {
            Some(Kind::Native { .. }) if !prelude => {
                format!("new {name}(...) is not supported; call {name}(...) without new instead.")
            }
            Some(Kind::Closure(_) | Kind::Native { .. }) => format!(
                "{name} is not a constructor: only classes can be constructed with new. Use a class, or call it as a function that returns an object."
            ),
            _ => format!("{name} is not a constructor."),
        };
        self.type_error(&message)
    }

    /// A point where the reference's driver takes over: it starts the host calls queued so far.
    #[inline]
    pub(crate) fn handover(&mut self) {
        self.host.next_epoch();
        if !self.host.queued.is_empty() {
            self.launch_queued();
        }
    }

    #[cold]
    #[inline(never)]
    fn launch_queued(&mut self) {
        if self.fatal.is_some() || self.replay_meter.is_some() {
            return;
        }
        // The reference measures the heap here when that is due, where its driver takes the calls.
        if self.heap_meter.is_some() {
            self.heap_point(0);
            // Over the limit, the run ends before the calls start, as there.
            if self.fatal.is_some() {
                return;
            }
        }
        crate::host::launch(self);
    }

    /// The names a `for...in` loop visits: a namespace's own, or the enumerable keys up the prototype chain.
    #[inline(never)]
    fn for_in_list(&mut self, v: &Value) -> Result<Vec<Value>, Value> {
        match *v {
            // A labeled object's keys carry its labels.
            #[cfg(feature = "labels")]
            Value::Lbl(_) => {
                let (inner, set) = self.unlabel(v);
                let keys = self.for_in_list(&inner)?;
                Ok(keys.into_iter().map(|k| self.relabel(k, set)).collect())
            }
            Value::Obj(id) if self.is_namespace(id) => {
                let names = self.namespace_names(id)?;
                Ok(names
                    .into_iter()
                    .map(|k| Value::Str(self.atoms.atom_str(k)))
                    .collect())
            }
            _ => Ok(self.for_in_keys(v)),
        }
    }

    /// A namespace path as a value: a new reference each time the run reads one, as in the reference.
    pub fn ns_ref(&mut self, path: crate::object::NsPath) -> Value {
        let proto = self.realm.function_proto;
        Value::Obj(self.alloc(Obj::new(Some(proto), Kind::Namespace(path))))
    }

    /// The namespace path the reference `id` names, spelled out from its global down.
    pub(crate) fn ns_path(&self, id: Id) -> crate::object::NsRef {
        let mut keys = Vec::new();
        let mut at = id;
        let root = loop {
            match &self.heap[at as usize].kind {
                Kind::Namespace(ns) if ns.is_root() => break ns.name,
                Kind::Namespace(ns) => {
                    keys.push(crate::HostString::from_run_text(self.atoms.text(ns.name)));
                    at = ns.parent;
                }
                _ => break 0,
            }
        };
        keys.reverse();
        crate::object::NsRef { root, keys }
    }

    /// How the program names a namespace path in errors, as the reference's `member` writes it: `api.issues.list`,
    /// `api["x-y"]`.
    pub(crate) fn ns_label(&self, ns: &crate::object::NsRef) -> String {
        let root = self.atoms.text(ns.root);
        let mut out = String::with_capacity(root.len() + 8 * ns.keys.len());
        out.push_str(root);
        for key in &ns.keys {
            crate::object::push_member(&mut out, key);
        }
        out
    }

    // ---------- exceptions ----------

    /// Fills in the source location of a failure raised by the instruction before `pc`.
    #[inline(never)]
    pub(crate) fn locate(&mut self, e: &Value, func: &FuncProto, pc: usize) {
        // An error the program made, thrown in the host's code (`Runtime::program_lines`): a failure at the nearest
        // frame of the program, as an error the VM raises there is.
        if self.program.is_some()
            && func.source() == 0
            && let Value::Obj(id) = *e
            && matches!(self.heap[id as usize].kind, Kind::Error(None))
            && (func.meta.pos.get(pc.saturating_sub(1))).is_some_and(|&o| !self.in_program(o))
            && let Some(p) = self.program_site()
        {
            let (_, message) = crate::convert::error_parts(self, id);
            let trace = Some(self.stack_trace_at(Some(p), 0, None));
            self.heap[id as usize].kind = Kind::Error(Some(Box::new(Failure {
                kind: DiagnosticKind::ExecutionFailure,
                message,
                offset: Some(p),
                source: 0,
                site: Default::default(),
                host: false,
                trace,
            })));
            return;
        }
        if let Value::Obj(id) = e
            && let Kind::Error(Some(f)) = &mut self.heap[*id as usize].kind
            && f.offset.is_none()
            && !f.host
            && matches!(
                f.kind,
                DiagnosticKind::ExecutionFailure
                    | DiagnosticKind::InvalidDataValue
                    | DiagnosticKind::UnsupportedSyntax
            )
        {
            let at = pc.saturating_sub(1);
            f.offset = func
                .site(at, f.site)
                .or_else(|| func.meta.pos.get(at).copied());
            if f.offset.is_some() {
                f.source = func.source();
            }
            // Built-in code has no positions (see `builtins::array::from_async_code`): it fails at the program's call
            // of it, which its function keeps.
            if func.meta.pos.is_empty()
                && let Some(fr) = self
                    .frames
                    .iter()
                    .rev()
                    .find(|f| std::ptr::eq(&*f.func, func))
                && let Some(Value::Obj(c)) =
                    self.stack.get(fr.base.wrapping_sub(2)).map(|s| s.get())
                && let Kind::Closure(c) = &self.heap[c as usize].kind
                && let Value::Num(o) = c.fields.get()
                && let Kind::Error(Some(f)) = &mut self.heap[*id as usize].kind
            {
                f.offset = Some(o as u32);
                f.source = 0;
            }
            // Raised in the host's code: at the nearest frame of the program.
            if let Kind::Error(Some(f)) = &self.heap[*id as usize].kind
                && f.source == 0
                && let Some(o) = f.offset
                && !self.in_program(o)
                && let Some(p) = self.program_site()
                && let Kind::Error(Some(f)) = &mut self.heap[*id as usize].kind
            {
                f.offset = Some(p);
            }
            let Kind::Error(Some(f)) = &self.heap[*id as usize].kind else {
                return;
            };
            if let Some(o) = f.offset {
                let id = *id;
                let source = f.source;
                self.locate_stack(id, o, source);
            }
        }
    }

    /// Marks a failure as pointing at the part `site` of the member expression whose instruction raises it.
    pub(crate) fn at_site(&mut self, e: Value, site: crate::bytecode::Site) -> Value {
        if let Value::Obj(id) = e
            && let Kind::Error(Some(f)) = &mut self.heap[id as usize].kind
        {
            f.site = site;
        }
        e
    }

    /// Runs a step of the native frame `fi` (see `native.rs`): `Some` with the frame's result when it was this run's
    /// base, else `None` once the loop can go on with the top frame.
    #[inline(never)]
    fn native_op(
        &mut self,
        fi: usize,
        op: crate::native::NativeOp,
        sub: u16,
        base: usize,
        mode: usize,
    ) -> Result<Option<Slot>, Value> {
        let input = match mode {
            crate::native::RETURNED => {
                let hbase = self.frames[fi].hbase as usize;
                self.handlers.truncate(hbase);
                crate::native::Input::Returned(self.stack.pop().unwrap_or_default())
            }
            crate::native::THREW => {
                // Handlers the frame pushed for the call that failed go with it.
                let e = self.pop();
                let hbase = self.frames[fi].hbase as usize;
                self.handlers.truncate(hbase);
                crate::native::Input::Threw(e)
            }
            crate::native::FINISHED => {
                let hbase = self.frames[fi].hbase as usize;
                self.handlers.truncate(hbase);
                crate::native::Input::Finished(self.stack.pop().unwrap_or_default())
            }
            _ => crate::native::Input::Start,
        };
        self.frames[fi].pc = crate::native::RETURNED;
        self.reads.fault = None;
        // A labeled frame runs the op it wraps, here, so each op's step keeps this one call (`label_vm.rs`).
        #[cfg(feature = "labels")]
        let (op, sub) = match op {
            crate::native::NativeOp::Labeled => self.labeled_enter(sub)?,
            op => (op, sub),
        };
        let stepped = crate::native::step(self, op, sub, base, input);
        #[cfg(feature = "labels")]
        let stepped = if self.labels_live() {
            self.labeled_after(fi, stepped)
        } else {
            stepped
        };
        let stepped = match self.reads.fault.take() {
            None => stepped,
            Some(key) => Err(self.unreachable_accessor(key)),
        };
        match stepped? {
            crate::native::Step::Call(argc) => {
                self.call_op(argc).map_err(|e| {
                    if matches!(op, crate::native::NativeOp::Convert) {
                        crate::conversion::tag_op_error(self, sub, base, e)
                    } else {
                        e
                    }
                })?;
                if self.park
                    && let Some(result) = self.parked()
                {
                    return Ok(Some(Slot::pack(result)));
                }
                Ok(None)
            }
            crate::native::Step::Pushed => Ok(None),
            crate::native::Step::Pause => {
                let frame = self.frames.pop().expect("frame");
                self.stack.truncate(frame.base - 2);
                // The frame below stops at its entry, as at a back-edge, if the run is resumable and someone other
                // than the collector still wants the stop. `handle_throw` ends the dispatch loop for it.
                if self.run_depth != 1 || !self.suspend_wanted || self.gc_point() {
                    return Ok(None);
                }
                self.suspended = true;
                Err(Value::Uninit)
            }
            crate::native::Step::DoneEmpty => {
                let frame = self.frames.pop().expect("frame");
                self.stack.truncate(frame.base - 2);
                self.handlers.truncate(frame.hbase as usize);
                self.host.meter.bytecode = false;
                let is_base = frame.is_base;
                self.retire_frame(frame);
                Ok(is_base.then_some(Slot::UNDEF))
            }
            crate::native::Step::CallUncounted(argc) => {
                self.call_op_uncounted(argc)?;
                Ok(None)
            }
            crate::native::Step::CallSettling(argc) => {
                self.call_op_settling(argc)?;
                Ok(None)
            }
            crate::native::Step::Done(v) => {
                let frame = self.frames.pop().expect("frame");
                self.stack.truncate(frame.base - 2);
                self.handlers.truncate(frame.hbase as usize);
                if frame.argc & 1 != 0 {
                    self.native_spent();
                } else {
                    self.host.meter.bytecode = false;
                }
                let is_base = frame.is_base;
                self.retire_frame(frame);
                if is_base {
                    return Ok(Some(Slot::pack(v)));
                }
                self.push(v);
                Ok(None)
            }
        }
    }

    /// Calls `f` from a native frame's step: a closure's frame is pushed here, anything else is called as a call
    /// instruction calls it (`call_op`).
    #[inline(always)]
    pub(crate) fn native_call(&mut self, argc: usize) -> Result<crate::native::Step, Value> {
        let fpos = self.stack.len() - argc - 2;
        #[cfg(feature = "labels")]
        if self.labels_live() {
            self.carry_into_call(fpos, argc);
        }
        if let Some(id) = self.stack[fpos].obj()
            && matches!(self.heap[id as usize].kind, Kind::Closure(_))
        {
            self.push_closure_frame(id, fpos, argc, false)?;
            return Ok(crate::native::Step::Pushed);
        }
        Ok(crate::native::Step::Call(argc))
    }

    /// The call a native frame asks for with `Step::CallUncounted`: as `call` makes it from native code, so a native
    /// costs no fifty.
    #[cold]
    #[inline(never)]
    fn call_op_uncounted(&mut self, argc: usize) -> Result<bool, Value> {
        let fpos = self.stack.len() - argc - 2;
        let Some(id) = self.stack[fpos].obj() else {
            return self.call_op(argc);
        };
        match &self.heap[id as usize].kind {
            #[cfg(feature = "labels")]
            Kind::Native { fast, .. } if fast.is_label() => {
                let fast = *fast;
                self.call_labeled(fast, id, fpos, argc)
            }
            Kind::Native { f, .. } => {
                let f = *f;
                let mut args = self.arg_pool.pop().unwrap_or_default();
                args.extend(self.stack.drain(fpos + 2..).map(Slot::get));
                let this = self.pop();
                self.stack.pop();
                self.host.meter.counted = false;
                self.convert_ok = true;
                self.reads.fault = None;
                let r = f(self, this, &args, id);
                let r = self.checked_native(r);
                self.convert_ok = false;
                if self.convert_req.is_some() {
                    let c = self.convert_native(id, this, &args, false, false);
                    args.clear();
                    self.arg_pool.push(args);
                    c?;
                    return Ok(true);
                }
                args.clear();
                self.arg_pool.push(args);
                if std::mem::take(&mut self.entered) {
                    return Ok(true);
                }
                self.host.meter.bytecode = false;
                self.push(r?);
                Ok(false)
            }
            Kind::Bound(b) => {
                let (target, bthis, bargs) = (b.0, b.1, b.2.clone());
                let n = bargs.len();
                self.stack[fpos] = Slot::pack(target);
                self.stack[fpos + 1] = Slot::pack(bthis);
                let tail = self.stack.split_off(fpos + 2);
                self.stack.extend(bargs.into_iter().map(Slot::pack));
                self.stack.extend(tail);
                self.call_op_uncounted(argc + n)
            }
            _ => self.call_op(argc),
        }
    }

    /// The call a native frame asks for with `Step::CallSettling`, as the reference enters a promise handler
    /// (`enterSettlingCall`): a plain function's frame and a promise's resolve function for nothing, an async or
    /// generator function one unit, a native fifty.
    #[cold]
    #[inline(never)]
    fn call_op_settling(&mut self, argc: usize) -> Result<bool, Value> {
        let fpos = self.stack.len() - argc - 2;
        let Some(id) = self.stack[fpos].obj() else {
            // A labeled function, once the hook allows its call (`label_vm.rs`), settles as its value does.
            #[cfg(feature = "labels")]
            if self.stack[fpos].is_lbl() && self.callee_labeled(fpos)? {
                return self.call_op_settling(argc);
            }
            return self.call_op(argc);
        };
        match &self.heap[id as usize].kind {
            Kind::Bound(b) => {
                let (target, bthis, bargs) = (b.0, b.1, b.2.clone());
                let n = bargs.len();
                self.stack[fpos] = Slot::pack(target);
                self.stack[fpos + 1] = Slot::pack(bthis);
                let tail = self.stack.split_off(fpos + 2);
                self.stack.extend(bargs.into_iter().map(Slot::pack));
                self.stack.extend(tail);
                self.call_op_settling(argc + n)
            }
            Kind::Closure(c) if !c.proto.is_async && !c.proto.is_generator => {
                // Its frame's unit is not spent: credit the budget the call takes it from.
                self.budget += 1;
                self.call_op(argc)
            }
            Kind::Native { data, .. }
                if data.obj().is_some_and(|state| {
                    matches!(self.heap[state as usize].kind, Kind::Resolvers { .. })
                }) =>
            {
                self.call_op_uncounted(argc)
            }
            _ => self.call_op(argc),
        }
    }

    /// Fills in the location of a failure a native frame raised: the call of the built-in in the nearest bytecode
    /// frame below, as a built-in that returned the failure would have it.
    #[cold]
    #[inline(never)]
    pub(crate) fn locate_native(&mut self, e: &Value, fi: usize) {
        let Some(caller) = self.frames[..fi]
            .iter()
            .rev()
            .find(|f| !matches!(f.kind, FrameKind::Native(..)))
        else {
            return;
        };
        let (func, pc) = (caller.func.clone(), caller.pc);
        self.locate(e, &func, pc);
    }

    /// Unwinds to the nearest handler. `Err` carries what `run` must return when the base frame is left.
    #[inline(never)]
    fn handle_throw(&mut self, e: Value) -> Result<(), Result<Exit, Value>> {
        if self.fatal_site_stale {
            self.fatal_site_stale = false;
            self.fatal_site = self.call_location();
        }
        // Not a throw: an `EntryPause` frame stopping the run (`Step::Pause`).
        if let Value::Uninit = e {
            return Err(Ok(Exit::Suspend));
        }
        // Not a throw either: a conversion met a labeled value, and the instruction is finished with it or fails.
        if_labels! {
            let e = match e {
                Value::Lbl(crate::label_vm::SIGNAL_ID) => match self.label_resume() {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        self.locate_top(&e);
                        e
                    }
                },
                e => e,
            };
        }
        // The reference unwinds a throw in its driver loop, which starts the host calls queued so far.
        self.handover();
        let fatal = self.fatal.is_some();
        if !fatal {
            self.see_thrown(e);
        }
        loop {
            let Some(f) = self.frames.last() else {
                return Err(Err(e));
            };
            if !fatal && self.handlers.len() > f.hbase as usize {
                self.stack_caught(&e, self.frames.len() - 1);
                // A handler in bytecode receives it (the reference's prelude too); a native frame's passes it on.
                if !matches!(
                    self.frames.last().expect("frame").kind,
                    FrameKind::Native(..)
                ) {
                    self.receive_host_failure(&e);
                }
                let f = self.frames.last_mut().expect("frame");
                let h = self.handlers.pop().expect("handler");
                let sp = f.base + h.sp as usize;
                f.pc = h.pc as usize;
                self.stack.truncate(sp);
                self.push(e);
                return Ok(());
            }
            let frame = self.frames.pop().expect("frame");
            self.handlers.truncate(frame.hbase as usize);
            self.stack.truncate(frame.base - 2);
            // A built-in's frame in label mode unwound: its entry goes (`label_vm.rs`).
            if_labels! {
                if let FrameKind::Native(crate::native::NativeOp::Labeled, sub) = frame.kind {
                    self.drop_labeled_frame(sub);
                }
            }
            match frame.kind {
                FrameKind::Async(c) if !fatal => {
                    let result = match self.coroutines[c as usize].promise {
                        Some(p) => {
                            self.free_coroutine(c);
                            self.reject(p, e);
                            Value::Obj(p)
                        }
                        None => {
                            self.outcome = Some(Err(e));
                            Value::Undef
                        }
                    };
                    if frame.is_base {
                        return Err(Ok(Exit::Return(Slot::pack(result))));
                    }
                    self.push(result);
                    return Ok(());
                }
                FrameKind::Generator(g, _) => {
                    self.leave_generator(g, None);
                    if self.is_async_generator(g) && !fatal {
                        self.async_generator_finish(g, Err(e));
                        return Err(Ok(Exit::Return(Slot::pack(Value::Undef))));
                    }
                    if frame.is_base {
                        return Err(Err(e));
                    }
                }
                _ => {
                    if frame.is_base {
                        return Err(Err(e));
                    }
                }
            }
        }
    }

    #[inline(never)]
    fn save_top_frame(
        &mut self,
        pc: usize,
        started: bool,
        reuse: Option<Box<SavedFrame>>,
    ) -> (Box<SavedFrame>, bool) {
        let mut frame = self.frames.pop().expect("frame");
        frame.pc = pc;
        let mut saved = reuse.unwrap_or_else(|| {
            Box::new(SavedFrame {
                frame: None,
                stack: Vec::new(),
                handlers: Vec::new(),
                started,
                above: Vec::new(),
                splits: Vec::new(),
            })
        });
        saved.stack.clear();
        saved.stack.extend(self.stack.drain(frame.base - 2..));
        saved.handlers.clear();
        saved
            .handlers
            .extend(self.handlers.drain(frame.hbase as usize..));
        saved.started = started;
        let is_base = frame.is_base;
        saved.frame = Some(frame);
        (saved, is_base)
    }

    fn restore_frame(&mut self, saved: &mut SavedFrame) -> bool {
        if !saved.splits.is_empty() {
            return self.restore_split(saved);
        }
        let Some(mut frame) = saved.frame.take() else {
            return false;
        };
        let (base, hbase) = (self.stack.len() + 2, self.handlers.len() as u32);
        frame.base = base;
        frame.is_base = true;
        frame.hbase = hbase;
        self.stack.append(&mut saved.stack);
        self.handlers.append(&mut saved.handlers);
        self.push_frame(frame);
        if !saved.above.is_empty() {
            self.restore_above(saved, base, hbase);
        }
        true
    }

    /// `restore_frame` for frames a wait parked across running generators: the segment is split again, each
    /// generator getting its resumer's stack back and the VM switching to the generator's own, as `enter_generator`
    /// does.
    #[cold]
    #[inline(never)]
    fn restore_split(&mut self, saved: &mut SavedFrame) -> bool {
        let Some(mut first) = saved.frame.take() else {
            return false;
        };
        let flat = std::mem::take(&mut saved.stack);
        let mut splits = std::mem::take(&mut saved.splits);
        if splits.first().is_some_and(|s| s.0 == GENERATOR_FIRST) {
            splits.remove(0);
            // The generator gets the stack it is resumed from as its resumer's, and runs on its own.
            let resumer = std::mem::take(&mut self.stack);
            if let FrameKind::Generator(g, _) = first.kind
                && let Some(s) = self.running_saved(g)
            {
                s.stack = resumer;
            }
        }
        let below = self.stack.len();
        let hbase = self.handlers.len() as u32;
        first.base = below + 2;
        first.is_base = true;
        first.hbase = hbase;
        self.handlers.append(&mut saved.handlers);
        let end = |r: usize| splits.get(r).map_or(flat.len(), |s| s.1 as usize);
        self.stack.extend_from_slice(&flat[..end(0)]);
        self.push_frame(first);
        // The region of the segment the frames being restored are in: 0 below the first generator.
        let mut region = 0;
        for (j, mut f) in saved.above.drain(..).enumerate() {
            if region < splits.len() && splits[region].0 as usize == j {
                let start = splits[region].1 as usize;
                let own = flat[start..end(region + 1)].to_vec();
                let resumer = std::mem::replace(&mut self.stack, own);
                if let FrameKind::Generator(g, _) = f.kind
                    && let Kind::Generator(GenState::Running(s)) = &mut self.heap[g as usize].kind
                {
                    s.stack = resumer;
                }
                region += 1;
            }
            // A base kept relative to the first frame's: its index in the segment, less two.
            f.base = match region {
                0 => f.base + below + 2,
                r => f.base + 2 - splits[r - 1].1 as usize,
            };
            f.hbase += hbase;
            self.push_frame(f);
        }
        true
    }

    /// The frames a host call's wait parked above a restored frame, at its `base` and `hbase`.
    #[cold]
    #[inline(never)]
    fn restore_above(&mut self, saved: &mut SavedFrame, base: usize, hbase: u32) {
        for mut f in saved.above.drain(..) {
            f.base += base;
            f.hbase += hbase;
            self.push_frame(f);
        }
    }

    /// The coroutine a host call made now from bytecode would park its frames with while it waits for promises in its
    /// arguments, as the reference parks every frame above its nearest async one, or the frames of a promise job or of
    /// the program result's crossing when there is none: `None` when a native call or a generator stands in between, which cannot wait.
    pub(crate) fn parkable(&mut self) -> Option<u32> {
        for (i, f) in self.frames.iter().enumerate().rev() {
            match f.kind {
                FrameKind::Async(c) => return Some(c),
                // A generator resumed from bytecode parks with the frames that resumed it.
                FrameKind::Generator(g, _) if !f.is_base && !self.is_async_generator(g) => {}
                // An async generator, which runs from native code, parks as its `await` does.
                FrameKind::Generator(g, _) if f.is_base && self.is_async_generator(g) => {
                    return Some(self.new_coroutine(None));
                }
                FrameKind::Generator(..) => return None,
                // A promise job's, or the program result's crossing, run as the base of a resumable run.
                FrameKind::Native(..) if f.is_base && i == 0 => {
                    return Some(self.new_coroutine(None));
                }
                FrameKind::Normal | FrameKind::Native(..) if f.is_base => return None,
                FrameKind::Normal | FrameKind::Native(..) => {}
            }
        }
        None
    }

    /// Parks the frames from the nearest async function (or the promise job's) up to the waiting host call with the
    /// coroutine `c`, as an `await` there would; returns that function's promise and whether its frame was this run's
    /// base.
    fn park_frames(&mut self, c: u32) -> (Value, bool) {
        let k = self
            .frames
            .iter()
            .rposition(|f| matches!(f.kind, FrameKind::Async(a) if a == c))
            .or_else(|| {
                self.frames.iter().rposition(|f| {
                    f.is_base && matches!(f.kind, FrameKind::Generator(g, _) if self.is_async_generator(g))
                })
            })
            .unwrap_or(0);
        if self.frames[k..]
            .iter()
            .any(|f| matches!(f.kind, FrameKind::Generator(..)))
        {
            return self.park_split(c, k);
        }
        let mut parked: Vec<Box<Frame>> = self.frames.drain(k..).collect();
        let first = parked.remove(0);
        let (base, hbase) = (first.base, first.hbase);
        let mut saved = self.coroutines[c as usize].saved.take().unwrap_or_else(|| {
            Box::new(SavedFrame {
                frame: None,
                stack: Vec::new(),
                handlers: Vec::new(),
                started: true,
                above: Vec::new(),
                splits: Vec::new(),
            })
        });
        saved.stack.clear();
        saved.stack.extend(self.stack.drain(base - 2..));
        saved.handlers.clear();
        saved.handlers.extend(self.handlers.drain(hbase as usize..));
        saved.started = true;
        saved.above = parked
            .into_iter()
            .map(|mut f| {
                f.base -= base;
                f.hbase -= hbase;
                f
            })
            .collect();
        let is_base = first.is_base;
        saved.frame = Some(first);
        self.coroutines[c as usize].saved = Some(saved);
        let result = match self.coroutines[c as usize].promise {
            Some(p) => Value::Obj(p),
            None => Value::Undef,
        };
        (result, is_base)
    }

    /// What a running generator keeps while its frame runs: its resumer's stack.
    fn running_saved(&mut self, g: Id) -> Option<&mut SavedFrame> {
        match &mut self.heap[g as usize].kind {
            Kind::Generator(GenState::Running(s)) => Some(s),
            Kind::AsyncGenerator(a) => match &mut a.state {
                GenState::Running(s) => Some(s),
                _ => None,
            },
            _ => None,
        }
    }

    /// `park_frames` across running generators, whose frames run on stacks of their own: the parked frames' slots
    /// are kept as one segment, the regions below each generator (each in that generator's keeping as its resumer's
    /// stack) followed by the generators' own, with where each generator's starts (`SavedFrame::splits`). A parked
    /// frame's base is kept as its index in the segment less two.
    #[cold]
    #[inline(never)]
    fn park_split(&mut self, c: u32, k: usize) -> (Value, bool) {
        let mut parked: Vec<Box<Frame>> = self.frames.drain(k..).collect();
        let first = parked.remove(0);
        let (base, hbase) = (first.base, first.hbase);
        // The stacks of the regions, bottom up: each generator keeps the one below it, the VM the topmost.
        let gens: Vec<(usize, Id)> = parked
            .iter()
            .enumerate()
            .filter_map(|(j, f)| match f.kind {
                FrameKind::Generator(g, _) => Some((j, g)),
                _ => None,
            })
            .collect();
        let mut regions: Vec<Vec<Slot>> = gens
            .iter()
            .map(|(_, g)| match &mut self.heap[*g as usize].kind {
                Kind::Generator(GenState::Running(s)) => std::mem::take(&mut s.stack),
                _ => Vec::new(),
            })
            .collect();
        regions.push(std::mem::take(&mut self.stack));
        let mut flat: Vec<Slot> = regions[0].drain(base - 2..).collect();
        self.stack = std::mem::take(&mut regions[0]);
        let mut splits = Vec::with_capacity(gens.len() + 1);
        // An async generator parked from its own frame: the VM goes back to its resumer's stack, as its `await` does,
        // and `GENERATOR_FIRST` marks it, ahead of the splits once they are made.
        let generator_first = match first.kind {
            FrameKind::Generator(g, _) => match self.running_saved(g) {
                Some(s) => {
                    self.stack = std::mem::take(&mut s.stack);
                    true
                }
                None => false,
            },
            _ => false,
        };
        let mut region = 0;
        for (j, f) in parked.iter_mut().enumerate() {
            if region < gens.len() && gens[region].0 == j {
                splits.push((j as u32, flat.len() as u32));
                flat.append(&mut regions[region + 1]);
                region += 1;
            }
            f.base = match region {
                0 => f.base - base,
                r => splits[r - 1].1 as usize + f.base - 2,
            };
            f.hbase -= hbase;
        }
        if generator_first {
            splits.insert(0, (GENERATOR_FIRST, 0));
        }
        let mut saved = self.coroutines[c as usize].saved.take().unwrap_or_else(|| {
            Box::new(SavedFrame {
                frame: None,
                stack: Vec::new(),
                handlers: Vec::new(),
                started: true,
                above: Vec::new(),
                splits: Vec::new(),
            })
        });
        saved.stack = flat;
        saved.handlers.clear();
        saved.handlers.extend(self.handlers.drain(hbase as usize..));
        saved.started = true;
        saved.above = parked;
        saved.splits = splits;
        let is_base = first.is_base;
        saved.frame = Some(first);
        self.coroutines[c as usize].saved = Some(saved);
        let result = match self.coroutines[c as usize].promise {
            Some(p) => Value::Obj(p),
            None => Value::Undef,
        };
        (result, is_base)
    }

    /// After a call that parked its frames (a host call's wait): the promise the call answers, pushed for the frame below, or
    /// returned when the parked function was this run's base.
    #[cold]
    #[inline(never)]
    fn parked(&mut self) -> Option<Value> {
        self.park = false;
        let c = std::mem::replace(&mut self.park_coroutine, 0);
        let (result, is_base) = self.park_frames(c);
        if is_base {
            return Some(result);
        }
        self.push(result);
        None
    }

    /// Resumes a suspended async function with the settled value of what it awaited.
    /// A coroutine record for an async function (with its promise) or a park: a free one again, or a new one.
    fn new_coroutine(&mut self, promise: Option<Id>) -> u32 {
        match self.free_coroutines.pop() {
            Some(c) => {
                self.coroutines[c as usize].promise = promise;
                c
            }
            None => {
                self.coroutines.push(Coroutine {
                    saved: None,
                    promise,
                });
                self.coroutines.len() as u32 - 1
            }
        }
    }

    /// Frees a coroutine record nothing refers to any more. Its saved frame, emptied when it was restored, stays for
    /// the next one to reuse.
    fn free_coroutine(&mut self, c: u32) {
        let co = &mut self.coroutines[c as usize];
        co.promise = None;
        if co
            .saved
            .as_ref()
            .is_some_and(|s| s.frame.is_some() || !s.stack.is_empty() || !s.above.is_empty())
        {
            co.saved = None;
        }
        self.free_coroutines.push(c);
    }

    pub fn resume_coroutine(&mut self, c: u32, outcome: Result<Value, Value>) -> Result<(), Value> {
        let Some(mut saved) = self.coroutines[c as usize].saved.take() else {
            return Ok(());
        };
        let restored = self.restore_frame(&mut saved);
        self.coroutines[c as usize].saved = Some(saved);
        if !restored {
            return Ok(());
        }
        match outcome {
            Ok(v) => self.push(v),
            Err(e) => {
                if let Err(r) = self.handle_throw(e) {
                    return r.map(|_| ());
                }
            }
        }
        self.run().map(|_| ())
    }

    /// Whether `v` is a generator that can be resumed now.
    #[inline]
    fn suspended_generator(&self, v: Slot) -> Option<Id> {
        match v.get() {
            Value::Obj(id) => match &self.heap[id as usize].kind {
                Kind::Generator(GenState::Suspended(_)) => Some(id),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn is_async_generator(&self, g: Id) -> bool {
        matches!(self.heap[g as usize].kind, Kind::AsyncGenerator(_))
    }

    /// Pushes a suspended generator's frame and switches to its stack, which holds that frame's slots; the
    /// resumer's stack waits in the generator until it yields or finishes. Nothing is copied. Returns whether a
    /// `next(v)` request must push `v`: the generator waits at a `yield` whose result is used.
    fn enter_generator(&mut self, g: Id, resume: Resume, is_base: bool) -> bool {
        self.enter_generator_at(g, resume, is_base, true)
    }

    /// `enter_generator`, resuming the generator at its last `yield` (`from_yield`) or after an `await`.
    fn enter_generator_at(
        &mut self,
        g: Id,
        resume: Resume,
        is_base: bool,
        from_yield: bool,
    ) -> bool {
        let state = match &mut self.heap[g as usize].kind {
            Kind::Generator(s) => s,
            Kind::AsyncGenerator(a) => &mut a.state,
            _ => return false,
        };
        let GenState::Suspended(mut saved) = std::mem::replace(state, GenState::Done) else {
            return false;
        };
        let Some(frame) = saved.frame.take() else {
            return false;
        };
        std::mem::swap(&mut self.stack, &mut saved.stack);
        let hbase = self.handlers.len() as u32;
        if !saved.handlers.is_empty() {
            self.handlers.append(&mut saved.handlers);
        }
        *state = GenState::Running(saved);
        // Move the frame unchanged and adjust it in place: narrow writes to a moved value stall its copy.
        self.push_frame(frame);
        let f = self.frames.last_mut().expect("frame");
        f.kind = FrameKind::Generator(g, resume);
        f.is_base = is_base;
        f.hbase = hbase;
        let at = f.func.code.get(f.yield_pc as usize);
        let pushes = f.yield_pc != NO_YIELD && !matches!(at, Some(Op::YieldDrop(_)));
        // The reference's `yield*` loops back through a back-edge each time it is resumed there.
        if from_yield && matches!(at, Some(Op::YieldStar(_))) {
            self.spend(1);
        }
        pushes
    }

    /// Switches back to the resumer's stack after the generator's frame was popped: suspended again with `frame`,
    /// or finished without it.
    fn leave_generator(&mut self, g: Id, frame: Option<Box<Frame>>) {
        let state = match &mut self.heap[g as usize].kind {
            Kind::Generator(s) => s,
            Kind::AsyncGenerator(a) => &mut a.state,
            _ => return,
        };
        let GenState::Running(mut saved) = std::mem::replace(state, GenState::Done) else {
            return;
        };
        std::mem::swap(&mut self.stack, &mut saved.stack);
        if let Some(f) = frame {
            if self.handlers.len() > f.hbase as usize {
                saved
                    .handlers
                    .extend(self.handlers.drain(f.hbase as usize..));
            }
            saved.frame = Some(f);
            *state = GenState::Suspended(saved);
        }
    }

    /// Hands a `throw` (1) or `return` (2) request to the generator frame just entered, which has yielded before.
    /// `return(v)` runs the return path after its `yield`; `throw(e)` throws there, or at a `yield*` forwards it.
    fn deliver_abrupt(&mut self, kind: u8, v: Value) -> Result<(), Result<Exit, Value>> {
        let f = self.frames.last_mut().expect("frame");
        let at = f.yield_pc as usize;
        if kind == REQ_RETURN {
            f.pc = at + 1;
        } else if matches!(f.func.code.get(at), Some(Op::YieldStar(_))) {
            f.pc = at + 2;
        } else {
            return self.handle_throw(v);
        }
        self.push(v);
        Ok(())
    }

    /// Delivers a finished generator's completion value to the frame that resumed it from bytecode.
    fn generator_done(&mut self, resume: Resume, v: Value) {
        match resume {
            Resume::Collect(_) => {}
            Resume::Native => {
                if let Some(f) = self.frames.last_mut() {
                    f.pc = crate::native::FINISHED;
                }
                self.push(v);
            }
            Resume::Result => {
                let r = self.iter_result(v, true);
                self.push(r);
            }
            Resume::Delegate => {
                let Some(f) = self.frames.last_mut() else {
                    return;
                };
                if let Some(Op::DelegateResult(exit, _)) = f.func.code.get(f.pc) {
                    f.pc = *exit as usize;
                }
                self.push(v);
            }
            Resume::Iter => {
                let Some(f) = self.frames.last_mut() else {
                    return;
                };
                let base = f.base;
                match f.func.code.get(f.pc.wrapping_sub(1)) {
                    Some(Op::IterNext(slot, exit)) => {
                        f.pc = *exit as usize;
                        self.stack[base + *slot as usize] = Slot::UNDEF;
                    }
                    Some(Op::IterStep(slot)) => {
                        self.stack[base + *slot as usize] = Slot::UNDEF;
                        self.stack.push(Slot::UNDEF);
                    }
                    _ => self.push(v),
                }
            }
        }
    }

    /// Resumes a generator for the native frame on top, as `resume_generator` does (`mode` 0 for `next`, 1 for
    /// `return`, 2 for `throw`; for these two the frame must have pushed a handler, as a throw delivered now unwinds at once
    /// and must come back to it as `Input::Threw` rather than pass it while its step runs): `Some` with its value and whether it is done when it does not run, `None` once its frame
    /// is pushed, which hands the frame below its next yield as
    /// a call's result or its completion as `Input::Finished`.
    pub(crate) fn native_resume(
        &mut self,
        g: Id,
        mode: u8,
        v: Value,
    ) -> Result<Option<(Value, bool)>, Value> {
        let started = match &self.heap[g as usize].kind {
            Kind::Generator(GenState::Suspended(s)) => {
                s.frame.as_ref().is_some_and(|f| f.yield_pc != NO_YIELD)
            }
            Kind::Generator(GenState::Running(_)) => {
                return Err(self.type_error("Generator is already running"));
            }
            _ => {
                return match mode {
                    0 => Ok(Some((Value::Undef, true))),
                    1 => Ok(Some((v, true))),
                    _ => Err(v),
                };
            }
        };
        if !started && mode != 0 {
            self.heap[g as usize].kind = Kind::Generator(GenState::Done);
            return if mode == 1 {
                Ok(Some((v, true)))
            } else {
                Err(v)
            };
        }
        // A generator method called as bytecode calls it costs the reference its fifty once the generator is to run,
        // before its body does, even when the body then throws: not when the method's frame finishes.
        if let Some(f) = self.frames.last_mut()
            && f.argc & 1 != 0
            && f.kind
                == FrameKind::Native(
                    crate::native::NativeOp::Collections,
                    crate::builtins::sets::GEN_RESUME,
                )
        {
            f.argc &= !1;
            self.spend(NATIVE_FUEL);
        }
        let wants = self.enter_generator(g, Resume::Native, false);
        if mode == 0 {
            if wants {
                self.push(v);
            }
            return Ok(None);
        }
        // A throw the generator does not catch unwinds from its frame into the frames below, as a throw there does.
        let kind = if mode == 1 { REQ_RETURN } else { REQ_THROW };
        match self.deliver_abrupt(kind, v) {
            Ok(()) => Ok(None),
            Err(Err(e)) => Err(e),
            Err(Ok(_)) => Ok(None),
        }
    }

    /// Resumes a generator from native code and runs it to its next yield or its end. `mode` is 0 for `next`, 1
    /// for `return` and 2 for `throw`.
    pub fn resume_generator(&mut self, g: Id, mode: u8, v: Value) -> Result<(Value, bool), Value> {
        let started = match &self.heap[g as usize].kind {
            Kind::Generator(GenState::Suspended(s)) => {
                s.frame.as_ref().is_some_and(|f| f.yield_pc != NO_YIELD)
            }
            Kind::Generator(GenState::Running(_)) => {
                return Err(self.type_error("Generator is already running"));
            }
            _ => {
                return match mode {
                    0 => Ok((Value::Undef, true)),
                    1 => Ok((v, true)),
                    _ => Err(v),
                };
            }
        };
        if !started && mode != 0 {
            self.heap[g as usize].kind = Kind::Generator(GenState::Done);
            return if mode == 1 { Ok((v, true)) } else { Err(v) };
        }
        let wants = self.enter_generator(g, Resume::Iter, true);
        let r = match mode {
            0 => {
                if wants {
                    self.push(v);
                }
                self.run()
            }
            _ => {
                let kind = if mode == 1 { REQ_RETURN } else { REQ_THROW };
                match self.deliver_abrupt(kind, v) {
                    Ok(()) => self.run(),
                    Err(r) => r,
                }
            }
        };
        match r {
            Ok(Exit::Yield(y)) => Ok((y.get(), false)),
            Ok(Exit::Suspend) => Ok((Value::Undef, false)),
            Ok(Exit::Return(v)) => Ok((v.get(), true)),
            Err(e) => Err(e),
        }
    }

    /// Runs a generator from native code until it finishes, collecting what it yields.
    pub fn collect_generator(&mut self, g: Id) -> Result<Vec<Value>, Value> {
        let arr = self.new_array(Vec::new());
        let Value::Obj(arr) = arr else {
            return Ok(Vec::new());
        };
        if self.enter_generator(g, Resume::Collect(arr), true) {
            self.push(Value::Undef);
        }
        self.run()?;
        Ok(match &mut self.heap[arr as usize].kind {
            Kind::Array(items) => std::mem::take(items).into_iter().map(Slot::get).collect(),
            _ => Vec::new(),
        })
    }

    /// Runs an async generator's body from native code, for a request (`awaited` false) or with the outcome of
    /// what it awaited. What the body produces settles its request promises, so only a fatal failure comes back.
    pub fn run_async_generator(
        &mut self,
        g: Id,
        kind: u8,
        outcome: Result<Value, Value>,
        awaited: bool,
    ) -> Result<(), Value> {
        let wants = self.enter_generator_at(g, Resume::Iter, true, !awaited);
        let r = match (outcome, awaited) {
            (Ok(v), true) => {
                self.push(v);
                self.run()
            }
            (Err(e), true) => match self.handle_throw(e) {
                Ok(()) => self.run(),
                Err(r) => r,
            },
            (Ok(v), false) | (Err(v), false) => {
                if kind == REQ_NEXT {
                    if wants {
                        self.push(v);
                    }
                    self.run()
                } else {
                    match self.deliver_abrupt(kind, v) {
                        Ok(()) => self.run(),
                        Err(r) => r,
                    }
                }
            }
        };
        r.map(|_| ())
    }

    // ---------- the run loop ----------

    /// Whether a found own property of `o` named `key` is what [[Get]] reads, and a missing one means its prototype's.
    #[inline]
    fn ic_plain(&self, o: &Obj, key: Atom) -> bool {
        match &o.kind {
            Kind::Ordinary => true,
            Kind::Array(_) => {
                key != self.names.length && o.flags & SPARSE == 0 && self.atoms.index(key).is_none()
            }
            Kind::Closure(_) | Kind::Native { .. } => {
                key != self.names.name && key != self.names.length
            }
            Kind::Map(_) | Kind::Set(_) => key != self.names.size,
            _ => false,
        }
    }

    /// A data property's value, unless it is an accessor, a pending stack or a built-in accessor's slot.
    #[inline(always)]
    fn ic_slot_data(s: Slot, flags: u8) -> Option<Slot> {
        (flags & (crate::object::ACCESSOR | crate::object::PENDING_STACK) == 0 && s != Slot::UNINIT)
            .then_some(s)
    }

    #[inline(always)]
    fn ic_data(p: &crate::object::Prop) -> Option<Slot> {
        Self::ic_slot_data(p.slot(), p.flags)
    }

    // Inline-cache words (`FuncProto::ic`) may be shared across VMs via `CompiledModule`/`BootImage`
    // (and saturate at `u16::MAX` for `GetPropLocal`), so each `AtomicU32` stores a plain checked
    // slot-index hint rather than a VM-local `ShapeId`. Every hit verifies `key` (and flags) directly
    // against the receiver's own `Shape`/`Prop` in O(1), so cold slot-0 accesses hit immediately and
    // polymorphic `Shaped`/`Dict` sites at the same offset never thrash `ic.store`.

    #[inline(always)]
    fn ic_read_shaped(
        &self,
        shape: crate::shape::ShapeId,
        values: &[Slot],
        key: Atom,
        hint: usize,
        ic: &std::sync::atomic::AtomicU32,
        tag: u32,
    ) -> Option<Option<Slot>> {
        use std::sync::atomic::Ordering::Relaxed;
        if shape.is_empty() {
            return None;
        }
        let desc = self.shapes.get(shape);
        if desc.key_at(hint) == Some(key) {
            return Some(Some(values[hint]));
        }
        let i = desc.find(key)?;
        ic.store((i as u32) | tag, Relaxed);
        Some(Some(values[i]))
    }

    #[inline(always)]
    fn ic_read_slice(
        items: &[crate::object::Prop],
        index: Option<&FxHashMap<Atom, u32>>,
        key: Atom,
        hint: usize,
        ic: &std::sync::atomic::AtomicU32,
        tag: u32,
    ) -> Option<Option<Slot>> {
        use std::sync::atomic::Ordering::Relaxed;
        if let Some(p) = items.get(hint)
            && p.key == key
        {
            return Some(Self::ic_data(p));
        }
        let i = match index {
            Some(map) => *map.get(&key)? as usize,
            None => items.iter().position(|p| p.key == key)?,
        };
        let s = Self::ic_data(&items[i]);
        if s.is_some() {
            ic.store((i as u32) | tag, Relaxed);
        }
        Some(s)
    }

    #[inline(always)]
    fn ic_read_props(
        &self,
        props: &crate::object::Props,
        key: Atom,
        hint: usize,
        ic: &std::sync::atomic::AtomicU32,
        tag: u32,
    ) -> Option<Option<Slot>> {
        match props {
            crate::object::Props::Empty => None,
            crate::object::Props::Inline1 {
                value,
                key: k,
                flags,
            } => {
                if *k == key {
                    Some(Self::ic_slot_data(*value, *flags))
                } else {
                    None
                }
            }
            crate::object::Props::Shaped2 { shape, values } => {
                self.ic_read_shaped(*shape, &values[..], key, hint, ic, tag)
            }
            crate::object::Props::Shaped4 { shape, values } => {
                self.ic_read_shaped(*shape, &values[..], key, hint, ic, tag)
            }
            crate::object::Props::Shaped8 { shape, values } => {
                self.ic_read_shaped(*shape, &values[..], key, hint, ic, tag)
            }
            crate::object::Props::Shaped16 { shape, values } => {
                self.ic_read_shaped(*shape, &values[..], key, hint, ic, tag)
            }
            crate::object::Props::Shaped32 { shape, values } => {
                self.ic_read_shaped(*shape, &values[..], key, hint, ic, tag)
            }
            crate::object::Props::Shaped64 { shape, values } => {
                self.ic_read_shaped(*shape, &values[..], key, hint, ic, tag)
            }
            crate::object::Props::Shared(d) => {
                Self::ic_read_slice(&d.items, d.index.as_ref(), key, hint, ic, tag)
            }
            crate::object::Props::Boot(b) => {
                Self::ic_read_slice(&b.items, b.index.as_ref(), key, hint, ic, tag)
            }
            crate::object::Props::Dict(d) => {
                Self::ic_read_slice(&d.items, d.index.as_ref(), key, hint, ic, tag)
            }
        }
    }

    /// An instruction's read of a data property of `id` or of its prototype, through the site's hint.
    #[inline(never)]
    fn ic_read(&mut self, func: &FuncProto, slot: usize, id: Id, key: Atom) -> Option<Slot> {
        use std::sync::atomic::Ordering::Relaxed;
        let o = &self.heap[id as usize];
        if matches!(o.kind, Kind::Namespace(_)) && key != self.names.stack {
            return Some(if key <= SYM_LAST {
                Slot::UNDEF
            } else {
                Slot::pack(self.ns_ref(NsPath {
                    parent: id,
                    name: key,
                }))
            });
        }
        if !self.ic_plain(o, key) {
            return None;
        }
        let ic = &func.ic_slots()[slot];
        let raw = ic.load(Relaxed);
        if !matches!(o.props, crate::object::Props::Empty)
            && let Some(found) = self.ic_read_props(&o.props, key, raw as usize, ic, 0)
        {
            return found;
        }
        let Some(pid) = o.proto() else {
            return Some(Slot::UNDEF);
        };
        let proto = &self.heap[pid as usize];
        if !self.ic_plain(proto, key) {
            return None;
        }
        // Static `Props::Shared` objects come exclusively from `builtins::image()`, whose atoms
        // all precede `self.atoms.base_atoms`: any user atom `>= base_atoms` is guaranteed absent.
        if matches!(proto.props, crate::object::Props::Shared(_))
            && self.atoms.base_atoms > 0
            && key >= self.atoms.base_atoms
        {
            return proto.proto().is_none().then_some(Slot::UNDEF);
        }
        let proto_hint = if raw & PROTO_HINT_BIT != 0 {
            (raw & HINT_MASK) as usize
        } else {
            usize::MAX
        };
        if let Some(found) = self.ic_read_props(&proto.props, key, proto_hint, ic, PROTO_HINT_BIT) {
            return found;
        }
        proto.proto().is_none().then_some(Slot::UNDEF)
    }

    /// Defines an own enumerable data property directly from a packed [`Slot`] (`Op::DefineField`).
    #[inline(never)]
    fn define_slot(&mut self, id: Id, key: Atom, val: Slot) {
        self.heap.mark_contained_slot(val);
        let o = &mut self.heap[id as usize];
        if matches!(o.kind, Kind::Ordinary) {
            o.props.define_field_slot(key, val, &mut self.shapes);
            self.guard(id, key);
            return;
        }
        self.define(id, key, val.get());
    }

    #[inline(always)]
    fn ic_write_find_slice(
        items: &[crate::object::Prop],
        index: Option<&FxHashMap<Atom, u32>>,
        key: Atom,
        hint: usize,
        ic: &std::sync::atomic::AtomicU32,
    ) -> Option<usize> {
        use std::sync::atomic::Ordering::Relaxed;
        let (idx, missed) = if let Some(p) = items.get(hint)
            && p.key == key
        {
            (hint, false)
        } else {
            let i = match index {
                Some(map) => *map.get(&key)? as usize,
                None => items.iter().position(|p| p.key == key)?,
            };
            (i, true)
        };
        let p = &items[idx];
        if p.flags & (WRITABLE | ACCESSOR | PENDING_STACK) != WRITABLE || p.slot() == Slot::UNINIT {
            return None;
        }
        if missed {
            ic.store(idx as u32, Relaxed);
        }
        Some(idx)
    }

    /// An instruction's write to an existing writable own data property of `id`, through the site's
    /// hint. The caller ensures `val` is not a heap object (so circular-reference checking is a no-op).
    #[inline(never)]
    fn ic_write(&mut self, func: &FuncProto, slot: usize, id: Id, key: Atom, val: Slot) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if val.is_uninit() {
            return false;
        }
        let o = &self.heap[id as usize];
        if o.flags & (FROZEN | SPARSE) != 0
            || !(matches!(o.kind, Kind::Ordinary)
                || (matches!(o.kind, Kind::Array(_)) && key != self.names.length))
        {
            return false;
        }
        let ic = &func.ic_slots()[slot];
        let hint = ic.load(Relaxed) as usize;
        match &o.props {
            crate::object::Props::Empty => false,
            crate::object::Props::Inline1 {
                value,
                key: k,
                flags,
            } => {
                if *k != key
                    || *flags & (WRITABLE | ACCESSOR | PENDING_STACK) != WRITABLE
                    || *value == Slot::UNINIT
                {
                    return false;
                }
                self.guard(id, key);
                self.heap[id as usize]
                    .props
                    .set_slot_at(0, val, &self.shapes);
                true
            }
            crate::object::Props::Shaped2 { shape, .. }
            | crate::object::Props::Shaped4 { shape, .. }
            | crate::object::Props::Shaped8 { shape, .. }
            | crate::object::Props::Shaped16 { shape, .. }
            | crate::object::Props::Shaped32 { shape, .. }
            | crate::object::Props::Shaped64 { shape, .. } => {
                let shape = *shape;
                if shape.is_empty() {
                    return false;
                }
                let desc = self.shapes.get(shape);
                let (idx, flags, missed) = if let Some((k, f)) = desc.slot_at(hint)
                    && k == key
                {
                    (hint, f, false)
                } else {
                    let Some(i) = desc.find(key) else {
                        return false;
                    };
                    (i, desc.flags_at(i), true)
                };
                if flags & WRITABLE == 0 {
                    return false;
                }
                if missed {
                    ic.store(idx as u32, Relaxed);
                }
                self.guard(id, key);
                match &mut self.heap[id as usize].props {
                    crate::object::Props::Shaped2 { values, .. } => values[idx] = val,
                    crate::object::Props::Shaped4 { values, .. } => values[idx] = val,
                    crate::object::Props::Shaped8 { values, .. } => values[idx] = val,
                    crate::object::Props::Shaped16 { values, .. } => values[idx] = val,
                    crate::object::Props::Shaped32 { values, .. } => values[idx] = val,
                    crate::object::Props::Shaped64 { values, .. } => values[idx] = val,
                    _ => unreachable!("shape did not change"),
                }
                true
            }
            crate::object::Props::Shared(d) => {
                let Some(idx) =
                    Self::ic_write_find_slice(&d.items, d.index.as_ref(), key, hint, ic)
                else {
                    return false;
                };
                self.guard(id, key);
                self.heap[id as usize]
                    .props
                    .set_slot_at(idx, val, &self.shapes);
                true
            }
            crate::object::Props::Boot(b) => {
                let Some(idx) =
                    Self::ic_write_find_slice(&b.items, b.index.as_ref(), key, hint, ic)
                else {
                    return false;
                };
                self.guard(id, key);
                self.heap[id as usize]
                    .props
                    .set_slot_at(idx, val, &self.shapes);
                true
            }
            crate::object::Props::Dict(d) => {
                let Some(idx) =
                    Self::ic_write_find_slice(&d.items, d.index.as_ref(), key, hint, ic)
                else {
                    return false;
                };
                self.guard(id, key);
                // Mutating `self.heap[id]` may materialize `Base::Shared` via `Obj::clone_base`,
                // turning an image `Props::Dict` into `Props::Shared`, so always write through
                // `set_slot_at` rather than matching only `Props::Dict`.
                self.heap[id as usize]
                    .props
                    .set_slot_at(idx, val, &self.shapes);
                true
            }
        }
    }

    /// Out-of-line slow path for `Op::GetProp` and `Op::GetPropLocal` on an IC miss or non-object receiver.
    /// Returns `Ok(true)` when a getter frame was pushed (dispatch must reload frame state).
    #[inline(never)]
    fn get_prop_slow(&mut self, fi: usize, pc: usize, os: Slot, a: Atom) -> Result<bool, Value> {
        if os.is_str() {
            self.atoms.clear_builder(os.payload());
        }
        let o = os.get();
        // A getter, or a host-items object's `get`, is called from the read: where it is is the read's place.
        self.frames[fi].pc = pc;
        match self.op_read(&o, a)? {
            Read::Value(v) => {
                self.push(v);
                Ok(false)
            }
            Read::Getter(g) => self.enter_getter(g, o),
        }
    }

    #[inline(always)]
    pub(crate) fn pop(&mut self) -> Value {
        self.stack.pop().unwrap_or_default().get()
    }

    #[inline(always)]
    pub(crate) fn push(&mut self, v: Value) {
        self.stack.push(Slot::pack(v));
    }

    #[inline(always)]
    pub(crate) fn top(&self) -> Value {
        self.stack.last().copied().unwrap_or_default().get()
    }

    /// A template site's strings array, with its read-only `raw` array of the source text.
    #[inline(never)]
    fn template_object(&mut self, i: usize) -> Value {
        if let Some(Some(id)) = self.template_objs.get(i) {
            return Value::Obj(*id);
        }
        let Some(site) = self.templates.get(i) else {
            return Value::Undef;
        };
        let cooked: Vec<Value> = site.cooked.iter().map(|c| c.unwrap_or_default()).collect();
        let raw = site.raw.clone();
        let raw = self.new_array(raw);
        let strings = self.new_array(cooked);
        if let Value::Obj(id) = strings {
            let rk = self.atoms.intern_static("raw");
            self.heap.mark_contained(raw);
            self.heap[id as usize]
                .props
                .push_new(rk, raw, FIXED, &mut self.shapes);
            if let Some(slot) = self.template_objs.get_mut(i) {
                *slot = Some(id);
            }
        }
        strings
    }

    #[inline(never)]
    fn make_closure(&mut self, idx: u32) -> Id {
        let proto = self.protos[idx as usize].clone();
        let f = self.frames.last().expect("frame");
        let upvals: Arc<[u32]> = if proto.meta.captures.is_empty() {
            self.no_upvals.clone()
        } else {
            proto
                .meta
                .captures
                .iter()
                .map(|c| match c {
                    Capture::Cell(i) => self.stack[f.base + *i as usize].0 as u32,
                    Capture::Upval(i) => f.upvals[*i as usize],
                })
                .collect()
        };
        let this = if proto.is_arrow {
            self.stack[f.base - 1]
        } else {
            Slot::UNDEF
        };
        // An arrow that uses `super` takes its method's home object.
        let home = if proto.home {
            Slot::pack(self.home_of(self.stack[f.base - 2].get()))
        } else {
            Slot::UNDEF
        };
        let fp = match (proto.is_generator, proto.is_async) {
            (true, true) => self.realm.async_generator_function_proto,
            (true, false) => self.realm.generator_function_proto,
            (false, true) => self.realm.async_function_proto,
            (false, false) => self.realm.function_proto,
        };
        let generator = proto.is_generator.then_some(proto.is_async);
        let id = self.alloc_checked(Obj::new(
            Some(fp),
            Kind::Closure(Box::new(Closure {
                proto,
                upvals,
                this,
                home,
                fields: Slot::UNDEF,
            })),
        ));
        if id == Id::MAX {
            return Id::MAX;
        }
        // A generator function has its own `prototype`, which its generators inherit from.
        if let Some(is_async) = generator {
            let parent = if is_async {
                self.realm.async_generator_proto
            } else {
                self.realm.generator_proto
            };
            let p = self.alloc_checked(Obj::new(Some(parent), Kind::Ordinary));
            if p == Id::MAX {
                return Id::MAX;
            }
            let pk = self.names.prototype;
            self.heap[id as usize]
                .props
                .push_new(pk, Value::Obj(p), WRITABLE, &mut self.shapes);
        }
        id
    }

    /// Out-of-line slow path for `ForLoopLt` / `ForLoopLe` when `idx` or `limit` is non-numeric.
    /// Returns `Ok(Some(branch))` when synchronous, or `Ok(None)` when a convert frame was pushed.
    #[cold]
    #[inline(never)]
    fn for_loop_slow(
        &mut self,
        base: usize,
        idx: u8,
        lim: u8,
        is_le: bool,
        target: u32,
    ) -> Result<Option<bool>, Value> {
        let idx_slot = base + idx as usize;
        let lim_slot = base + lim as usize;
        let iv = self.stack[idx_slot];
        let next = if iv.is_num() {
            let n = Value::Num(iv.f() + 1.0);
            self.stack[idx_slot] = Slot::pack(n);
            n
        } else {
            let iv_val = iv.get();
            if let Value::Str(s) = iv_val {
                self.atoms.clear_builder(s);
            }
            if self.operand_calls(&iv_val) {
                let packed = (idx as u32) | ((lim as u32) << 8) | ((is_le as u32) << 16);
                self.convert_op(
                    code::FOR_LOOP_INC,
                    iv_val,
                    Value::Undef,
                    Value::Undef,
                    packed,
                    target,
                )?;
                return Ok(None);
            }
            let n = self
                .op_slow(
                    code::INC_LOCAL,
                    iv_val,
                    Value::Undef,
                    Value::Undef,
                    Value::Undef,
                    idx as u32,
                    0,
                )
                .map_err(|e| self.at_site(e, crate::bytecode::Site::Instruction))?;
            self.stack[idx_slot] = Slot::pack(n);
            n
        };
        let lv_val = self.stack[lim_slot].get();
        if let Value::Str(s) = lv_val {
            self.atoms.clear_builder(s);
        }
        let cmp = if is_le { Arith::Le } else { Arith::Lt };
        let ac = crate::conversion::arith_code(cmp);
        match self.slow_op(code::FOR_LOOP_CMP, next, lv_val, ac, target)? {
            Some(v) => Ok(Some(self.truthy(&v))),
            None => Ok(None),
        }
    }

    pub fn run(&mut self) -> Result<Exit, Value> {
        let resumable = std::mem::take(&mut self.resumable_run) && self.run_depth == 0;
        // Only a resumable run runs at depth 1, where an `EntryPause` frame stops it (`Step::Pause`).
        let depth = 2 - resumable as u32;
        self.run_depth += depth;
        let r = self.run_frames(resumable);
        self.run_depth -= depth;
        r
    }

    /// `run` for a function a built-in calls back: only a driver's run, flagged `resumable_run`, can stop for a
    /// suspend, so every other call skips that bookkeeping, which callbacks pay on each call.
    #[inline(always)]
    fn run_callback(&mut self) -> Result<Exit, Value> {
        if self.resumable_run {
            return self.run();
        }
        self.run_depth += 2;
        let r = self.run_frames(false);
        self.run_depth -= 2;
        r
    }

    /// Continues frames a suspend left on the job stack, as the entry point that started them would have.
    pub fn continue_frames(&mut self) -> Result<(), Value> {
        if self.frames.is_empty() {
            return Ok(());
        }
        self.resumable_run = true;
        let r = self.run();
        self.resumable_run = false;
        r.map(|_| ())
    }

    /// The dispatch loop. `resumable` lets a suspend stop it at a back-edge, leaving its frames for later.
    fn run_frames(&mut self, resumable: bool) -> Result<Exit, Value> {
        // Keep the two most recent `Arc<FuncProto>`s across frame switches so recursive and caller↔callee loops
        // swap pointers instead of cloning/dropping on every frame transition.
        let mut func: Option<Arc<FuncProto>> = None;
        let mut other: Option<Arc<FuncProto>> = None;
        'outer: loop {
            let fi = self.frames.len() - 1;
            if let FrameKind::Native(op, sub) = self.frames[fi].kind {
                // A native frame runs its step function, not code: where it is to continue is its `pc`.
                let (base, mode) = (self.frames[fi].base, self.frames[fi].pc);
                match self.native_op(fi, op, sub, base, mode) {
                    Ok(None) => continue 'outer,
                    Ok(Some(v)) => return Ok(Exit::Return(v)),
                    Err(e) => {
                        self.locate_native(&e, fi);
                        match self.handle_throw(e) {
                            Ok(()) => continue 'outer,
                            Err(r) => return r,
                        }
                    }
                }
            }
            if !func
                .as_ref()
                .is_some_and(|f| Arc::ptr_eq(f, &self.frames[fi].func))
            {
                std::mem::swap(&mut func, &mut other);
                if !func
                    .as_ref()
                    .is_some_and(|f| Arc::ptr_eq(f, &self.frames[fi].func))
                {
                    func = Some(self.frames[fi].func.clone());
                }
            }
            let Some(func) = func.as_deref() else {
                unreachable!();
            };
            let code: &[Op] = &func.code;
            let base = self.frames[fi].base;
            let mut pc = self.frames[fi].pc;

            macro_rules! throw {
                ($e:expr) => {{
                    let e = $e;
                    self.frames[fi].pc = pc;
                    self.locate(&e, func, pc);
                    match self.handle_throw(e) {
                        Ok(()) => continue 'outer,
                        Err(r) => return r,
                    }
                }};
            }
            macro_rules! tri {
                ($e:expr) => {
                    match $e {
                        Ok(v) => v,
                        Err(e) => throw!(e),
                    }
                };
            }
            // An iterator whose step failed is not closed afterwards, so forget it before throwing.
            macro_rules! step {
                ($slot:expr, $e:expr) => {
                    match $e {
                        Ok(v) => v,
                        Err(e) => {
                            self.stack[base + $slot as usize] = Slot::UNDEF;
                            throw!(e)
                        }
                    }
                };
            }
            // An operation whose operand converts by calling the program runs in a convert frame (see
            // `conversion.rs`), which hands its result back as the instruction would.
            macro_rules! conv_op {
                ($code:expr, $a:expr, $b:expr, $c:expr, $x:expr, $y:expr) => {{
                    self.frames[fi].pc = pc;
                    tri!(self.convert_op($code, $a, $b, $c, $x, $y));
                    continue 'outer;
                }};
            }
            // An operation's slow path, out of line (`Vm::slow_op`): its result, or the convert frame it pushed.
            macro_rules! slow {
                ($code:expr, $a:expr, $b:expr, $x:expr, $y:expr) => {{
                    self.frames[fi].pc = pc;
                    match self.slow_op($code, $a, $b, $x, $y) {
                        Ok(Some(v)) => v,
                        Ok(None) => continue 'outer,
                        Err(e) => throw!(e),
                    }
                }};
            }
            macro_rules! num_op {
                ($code:expr, $x:ident, $y:ident => $body:expr) => {{
                    let n = self.stack.len();
                    let (a, b) = (self.stack[n - 2], self.stack[n - 1]);
                    if a.is_num() && b.is_num() {
                        let ($x, $y) = (a.f(), b.f());
                        self.stack[n - 2] = Slot::num($body);
                        self.stack.pop();
                    } else {
                        let b = self.pop();
                        let a = self.pop();
                        let r = slow!($code, a, b, 0, 0);
                        self.push(r);
                    }
                }};
            }
            macro_rules! cmp_op {
                ($code:expr, $op:tt) => {{
                    let n = self.stack.len();
                    let (a, b) = (self.stack[n - 2], self.stack[n - 1]);
                    if a.is_num() && b.is_num() {
                        let r = a.f() $op b.f();
                        self.stack.pop();
                        self.stack[n - 2] = Slot::bool(r);
                        continue;
                    }
                    let b = self.pop();
                    let a = self.pop();
                    let r = slow!($code, a, b, 0, 0);
                    self.push(r);
                }};
            }

            loop {
                let op = code[pc];
                pc += 1;
                match op {
                    Op::Nop => {}
                    Op::Pop => {
                        self.stack.pop();
                    }
                    Op::Dup => {
                        let v = self.stack.last().copied().unwrap_or_default();
                        if v.is_str() {
                            self.atoms.clear_builder(v.payload());
                        }
                        self.stack.push(v);
                    }
                    Op::Dup2 => {
                        let n = self.stack.len();
                        let (a, b) = (self.stack[n - 2], self.stack[n - 1]);
                        self.stack.push(a);
                        self.stack.push(b);
                    }
                    Op::Swap => {
                        let n = self.stack.len();
                        self.stack.swap(n - 1, n - 2);
                    }
                    Op::Rot3 => {
                        let c = self.stack.pop().unwrap_or_default();
                        let n = self.stack.len();
                        self.stack.insert(n - 2, c);
                    }
                    Op::Rot3Back => {
                        let n = self.stack.len();
                        let a = self.stack.remove(n - 3);
                        self.stack.push(a);
                    }
                    Op::Undef => self.stack.push(Slot::UNDEF),
                    Op::Null => self.push(Value::Null),
                    Op::True => self.stack.push(Slot::TRUE),
                    Op::False => self.stack.push(Slot::FALSE),
                    Op::Uninit => self.stack.push(Slot::UNINIT),
                    Op::Int(i) => self.stack.push(Slot::finite(i as f64)),
                    Op::Const(i) => self.stack.push(self.consts[i as usize]),
                    Op::GetLocal(i) => {
                        let v = self.stack[base + i as usize];
                        if v.is_str() {
                            self.atoms.clear_builder(v.payload());
                        }
                        self.stack.push(v);
                    }
                    Op::GetLocal2(a, b) => {
                        for i in [a, b] {
                            let v = self.stack[base + i as usize];
                            if v.is_str() {
                                self.atoms.clear_builder(v.payload());
                            }
                            self.stack.push(v);
                        }
                    }
                    Op::AddI(k) => {
                        let n = self.stack.len();
                        let a = self.stack[n - 1];
                        if a.is_num() {
                            self.stack[n - 1] = Slot::num(a.f() + k as f64);
                        } else {
                            self.frames[fi].pc = pc;
                            match self.arith_imm_slow(Arith::Add, k) {
                                Ok(true) => {}
                                Ok(false) => continue 'outer,
                                Err(e) => throw!(e),
                            }
                        }
                    }
                    Op::SubI(k) => {
                        let n = self.stack.len();
                        let a = self.stack[n - 1];
                        if a.is_num() {
                            self.stack[n - 1] = Slot::num(a.f() - k as f64);
                        } else {
                            self.frames[fi].pc = pc;
                            match self.arith_imm_slow(Arith::Sub, k) {
                                Ok(true) => {}
                                Ok(false) => continue 'outer,
                                Err(e) => throw!(e),
                            }
                        }
                    }
                    Op::MulI(k) => {
                        let n = self.stack.len();
                        let a = self.stack[n - 1];
                        if a.is_num() {
                            self.stack[n - 1] = Slot::num(a.f() * k as f64);
                        } else {
                            self.frames[fi].pc = pc;
                            match self.arith_imm_slow(Arith::Mul, k) {
                                Ok(true) => {}
                                Ok(false) => continue 'outer,
                                Err(e) => throw!(e),
                            }
                        }
                    }
                    Op::DivI(k) => {
                        let n = self.stack.len();
                        let a = self.stack[n - 1];
                        if a.is_num() {
                            self.stack[n - 1] = Slot::num(a.f() / k as f64);
                        } else {
                            self.frames[fi].pc = pc;
                            match self.arith_imm_slow(Arith::Div, k) {
                                Ok(true) => {}
                                Ok(false) => continue 'outer,
                                Err(e) => throw!(e),
                            }
                        }
                    }
                    Op::ArithI(op, k) => {
                        let n = self.stack.len();
                        let a = self.stack[n - 1];
                        let y = k as f64;
                        if a.is_num() {
                            self.stack[n - 1] = arith_num(op, a.f(), y);
                        } else {
                            self.frames[fi].pc = pc;
                            match self.arith_imm_slow(op, k) {
                                Ok(true) => {}
                                Ok(false) => continue 'outer,
                                Err(e) => throw!(e),
                            }
                        }
                    }
                    Op::ArithLocals(op, a, b) => {
                        let va = self.stack[base + a as usize];
                        let vb = self.stack[base + b as usize];
                        if va.is_num() && vb.is_num() {
                            self.stack.push(arith_num(op, va.f(), vb.f()));
                        } else {
                            self.frames[fi].pc = pc;
                            let r = match self.arith_slow(op, va, vb) {
                                Ok(Some(v)) => v,
                                Ok(None) => continue 'outer,
                                Err(e) => throw!(e),
                            };
                            self.push(r);
                        }
                    }
                    Op::ArithLocalR(op, b) => {
                        let n = self.stack.len();
                        let va = self.stack[n - 1];
                        let vb = self.stack[base + b as usize];
                        if va.is_num() && vb.is_num() {
                            self.stack[n - 1] = arith_num(op, va.f(), vb.f());
                        } else {
                            self.stack.pop();
                            self.frames[fi].pc = pc;
                            let r = match self.arith_slow(op, va, vb) {
                                Ok(Some(v)) => v,
                                Ok(None) => continue 'outer,
                                Err(e) => throw!(e),
                            };
                            self.push(r);
                        }
                    }
                    Op::ArithLocalL(op, a) => {
                        let n = self.stack.len();
                        let va = self.stack[base + a as usize];
                        let vb = self.stack[n - 1];
                        if va.is_num() && vb.is_num() {
                            self.stack[n - 1] = arith_num(op, va.f(), vb.f());
                        } else {
                            self.stack.pop();
                            self.frames[fi].pc = pc;
                            let r = match self.arith_slow(op, va, vb) {
                                Ok(Some(v)) => v,
                                Ok(None) => continue 'outer,
                                Err(e) => throw!(e),
                            };
                            self.push(r);
                        }
                    }
                    Op::AddMulLocals(a, b, c) => {
                        let va = self.stack[base + a as usize];
                        let vb = self.stack[base + b as usize];
                        let vc = self.stack[base + c as usize];
                        if va.is_num() && vb.is_num() && vc.is_num() {
                            self.stack.push(Slot::num(va.f() + (vb.f() * vc.f())));
                        } else {
                            self.frames[fi].pc = pc;
                            match self.linear3_slow(code::ADD_MUL, va, vb, vc) {
                                Ok(true) => {}
                                Ok(false) => continue 'outer,
                                Err(e) => throw!(e),
                            }
                        }
                    }
                    Op::MulAddLocals(a, b, c) => {
                        let va = self.stack[base + a as usize];
                        let vb = self.stack[base + b as usize];
                        let vc = self.stack[base + c as usize];
                        if va.is_num() && vb.is_num() && vc.is_num() {
                            self.stack.push(Slot::num((va.f() * vb.f()) + vc.f()));
                        } else {
                            self.frames[fi].pc = pc;
                            match self.linear3_slow(code::MUL_ADD, va, vb, vc) {
                                Ok(true) => {}
                                Ok(false) => continue 'outer,
                                Err(e) => throw!(e),
                            }
                        }
                    }
                    Op::SubMulLocals(a, b, c) => {
                        let va = self.stack[base + a as usize];
                        let vb = self.stack[base + b as usize];
                        let vc = self.stack[base + c as usize];
                        if va.is_num() && vb.is_num() && vc.is_num() {
                            self.stack.push(Slot::num(va.f() - (vb.f() * vc.f())));
                        } else {
                            self.frames[fi].pc = pc;
                            match self.linear3_slow(code::SUB_MUL, va, vb, vc) {
                                Ok(true) => {}
                                Ok(false) => continue 'outer,
                                Err(e) => throw!(e),
                            }
                        }
                    }
                    Op::MulSubLocals(a, b, c) => {
                        let va = self.stack[base + a as usize];
                        let vb = self.stack[base + b as usize];
                        let vc = self.stack[base + c as usize];
                        if va.is_num() && vb.is_num() && vc.is_num() {
                            self.stack.push(Slot::num((va.f() * vb.f()) - vc.f()));
                        } else {
                            self.frames[fi].pc = pc;
                            match self.linear3_slow(code::MUL_SUB, va, vb, vc) {
                                Ok(true) => {}
                                Ok(false) => continue 'outer,
                                Err(e) => throw!(e),
                            }
                        }
                    }
                    Op::Dot2Locals(ab, cd) => {
                        let va = self.stack[base + (ab & 0xffff) as usize];
                        let vb = self.stack[base + (ab >> 16) as usize];
                        let vc = self.stack[base + (cd & 0xffff) as usize];
                        let vd = self.stack[base + (cd >> 16) as usize];
                        if va.is_num() && vb.is_num() && vc.is_num() && vd.is_num() {
                            self.stack
                                .push(Slot::num((va.f() * vb.f()) + (vc.f() * vd.f())));
                        } else {
                            self.frames[fi].pc = pc;
                            match self.dot2_slow(va, vb, vc, vd) {
                                Ok(true) => {}
                                Ok(false) => continue 'outer,
                                Err(e) => throw!(e),
                            }
                        }
                    }
                    Op::SetLocal(i) => {
                        // Guard on Some(v) so the empty-stack path does not share the
                        // bounds-check panic Location with `stack[base + i]`, preventing
                        // LLVM from hoisting the cold Location `lea` into the hot path.
                        if let Some(v) = self.stack.pop() {
                            self.stack[base + i as usize] = v;
                        }
                    }
                    Op::GetLocalChk(i, name) => {
                        let v = self.stack[base + i as usize];
                        if v == Slot::UNINIT {
                            throw!(self.tdz_error(name));
                        }
                        if v.is_str() {
                            self.atoms.clear_builder(v.payload());
                        }
                        self.stack.push(v);
                    }
                    Op::NewCell(i) => {
                        let c = self.new_cell();
                        self.stack[base + i as usize] = Slot(c);
                    }
                    Op::GetCell(i) => {
                        let c = self.stack[base + i as usize].0 as usize;
                        let v = self.cells.get(c).copied().unwrap_or(Slot::UNINIT);
                        self.stack.push(v);
                    }
                    Op::GetCellChk(i, name) => {
                        let c = self.stack[base + i as usize].0 as usize;
                        let v = self.cells.get(c).copied().unwrap_or(Slot::UNINIT);
                        if v == Slot::UNINIT {
                            throw!(self.tdz_error(name));
                        }
                        self.stack.push(v);
                    }
                    Op::SetCell(i) => {
                        let v = self.stack.pop().unwrap_or_default();
                        let c = self.stack[base + i as usize].0 as usize;
                        if self.heap.marking {
                            self.gc_cell_write(c);
                        }
                        if let Some(cell) = self.cells.get_mut(c) {
                            *cell = v;
                        }
                    }
                    Op::GetUpval(i) => {
                        let c = self.frames[fi].upvals[i as usize];
                        let v = self.cells[c as usize];
                        self.stack.push(v);
                    }
                    Op::GetUpvalChk(i, name) => {
                        let c = self.frames[fi].upvals[i as usize];
                        let v = self.cells[c as usize];
                        if v == Slot::UNINIT {
                            throw!(self.tdz_error(name));
                        }
                        self.stack.push(v);
                    }
                    Op::SetUpval(i) => {
                        let v = self.stack.pop().unwrap_or_default();
                        let c = self.frames[fi].upvals[i as usize];
                        if self.heap.marking {
                            self.gc_cell_write(c as usize);
                        }
                        self.cells[c as usize] = v;
                    }
                    Op::GetGlobal(g) => {
                        let v = self.globals[g as usize];
                        if let Value::Uninit = v {
                            let name = self.protos_global_name(g);
                            throw!(self.reference_error(&format!("Unknown identifier '{name}'.")));
                        }
                        self.push(v);
                    }
                    Op::TypeofGlobal(g) => {
                        let v = self.globals[g as usize];
                        if_labels! {
                            if v.is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, v) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        let t = if let Value::Uninit = v {
                            "undefined"
                        } else {
                            self.type_of(&v)
                        };
                        let t = self.static_str(t);
                        self.push(t);
                    }
                    Op::ThrowConst(name) => {
                        let n = self.atoms.text(name).to_owned();
                        throw!(self.type_error(&format!("Cannot assign to constant '{n}'.")));
                    }
                    Op::ThrowRef(name) => {
                        let n = self.atoms.text(name).to_owned();
                        throw!(self.reference_error(&format!("Unknown identifier '{n}'.")));
                    }
                    Op::ThrowType(msg) => {
                        let m = self.consts[msg as usize]
                            .str_id()
                            .map(|s| self.text(s).to_owned())
                            .unwrap_or_default();
                        throw!(self.type_error(&m));
                    }
                    Op::ThrowReference(msg) => {
                        let m = self.consts[msg as usize]
                            .str_id()
                            .map(|s| self.text(s).to_owned())
                            .unwrap_or_default();
                        throw!(self.reference_error(&m));
                    }
                    Op::ThrowUnsupported(kind) => {
                        let kind = self.consts[kind as usize]
                            .str_id()
                            .map(|s| self.text(s).to_owned())
                            .unwrap_or_default();
                        throw!(self.unsupported_syntax(&kind));
                    }
                    Op::ThrowRange(msg) => {
                        let m = self.consts[msg as usize]
                            .str_id()
                            .map(|s| self.text(s).to_owned())
                            .unwrap_or_default();
                        throw!(self.range_error(&m));
                    }
                    Op::ThrowSyntax(msg) => {
                        let m = self.consts[msg as usize]
                            .str_id()
                            .map(|s| self.text(s).to_owned())
                            .unwrap_or_default();
                        throw!(self.syntax_error(&m));
                    }
                    Op::This => {
                        let v = self.stack[base - 1].get();
                        self.push(v);
                    }
                    Op::Callee => {
                        let v = self.stack[base - 2].get();
                        self.push(v);
                    }
                    Op::Arguments => {
                        let f = &self.frames[fi];
                        let n = (f.argc as usize).min(func.nparams as usize);
                        let mut items: Vec<Slot> = Vec::with_capacity(n + f.extra.len());
                        items.extend_from_slice(&self.stack[base..base + n]);
                        for &s in &items {
                            if let Some(id) = s.str_id() {
                                self.atoms.clear_builder(id);
                            }
                        }
                        items.extend(f.extra.iter().copied().map(Slot::pack));
                        let proto = self.realm.object_proto;
                        let len = Value::Num(items.len() as f64);
                        self.heap.mark_contained_slots(&items);
                        let id = self.alloc(Obj::new(Some(proto), Kind::Arguments(items)));
                        let lk = self.names.length;
                        self.define_hidden(id, lk, len);
                        let values = Value::Obj(self.realm.arguments_values);
                        self.define_hidden(id, SYM_ITERATOR, values);
                        self.push(Value::Obj(id));
                    }
                    Op::Rest(_) => {
                        let extra = self.frames[fi].extra.to_vec();
                        let a = self.new_array(extra);
                        self.push(a);
                    }

                    Op::GetProp(a, slot) => {
                        let n = self.stack.len();
                        let os = self.stack[n - 1];
                        if a == self.names.length {
                            if let Some(id) = os.obj() {
                                let o = &self.heap[id as usize];
                                if let Kind::Array(items) = &o.kind
                                    && o.flags & SPARSE == 0
                                {
                                    self.stack[n - 1] = Slot::index(items.len());
                                    continue;
                                }
                            } else if os.is_str() {
                                self.stack[n - 1] =
                                    Slot::index(self.atoms.sref(os.payload()).len16());
                                continue;
                            }
                        }
                        if let Some(id) = os.obj()
                            && let Some(v) = self.ic_read(func, slot as usize, id, a)
                        {
                            self.stack[n - 1] = v;
                            continue;
                        }
                        let os = self.stack.pop().unwrap_or_default();
                        if tri!(self.get_prop_slow(fi, pc, os, a)) {
                            continue 'outer;
                        }
                    }
                    Op::GetPropLocal(packed, a) => {
                        let os = self.stack[base + (packed & 0xffff) as usize];
                        if a == self.names.length {
                            if let Some(id) = os.obj() {
                                let o = &self.heap[id as usize];
                                if let Kind::Array(items) = &o.kind
                                    && o.flags & SPARSE == 0
                                {
                                    self.stack.push(Slot::index(items.len()));
                                    continue;
                                }
                            } else if os.is_str() {
                                self.stack
                                    .push(Slot::index(self.atoms.sref(os.payload()).len16()));
                                continue;
                            }
                        }
                        if let Some(id) = os.obj()
                            && let Some(v) = self.ic_read(func, (packed >> 16) as usize, id, a)
                        {
                            self.stack.push(v);
                            continue;
                        }
                        if tri!(self.get_prop_slow(fi, pc, os, a)) {
                            continue 'outer;
                        }
                    }
                    Op::GetPropW(a) => {
                        let o = self.pop();
                        if self.write_checked(&o) {
                            tri!(self.check_writable(&o, a));
                        }
                        self.frames[fi].pc = pc;
                        match tri!(self.op_read(&o, a)) {
                            Read::Value(v) => self.push(v),
                            Read::Getter(g) => {
                                if tri!(self.enter_getter(g, o)) {
                                    continue 'outer;
                                }
                            }
                        }
                    }
                    Op::WriteKey => {
                        let n = self.stack.len();
                        let (o, k) = (self.stack[n - 2].get(), self.stack[n - 1].get());
                        if self.write_checked(&o)
                            || !matches!(k, Value::Num(_) | Value::Str(_) | Value::Sym(_))
                        {
                            self.frames[fi].pc = pc;
                            if !o.is_nullish()
                                && matches!(k, Value::Obj(_))
                                && self.operand_calls(&k)
                            {
                                self.stack.pop();
                                conv_op!(code::WRITE_KEY, k, o, Value::Undef, 0, 0);
                            }
                            let key = tri!(self.write_key(&o, &k));
                            self.stack.pop();
                            self.push(key);
                        }
                    }
                    Op::DestructProp(a) => {
                        let o = self.pop();
                        self.frames[fi].pc = pc;
                        self.op_access = true;
                        let r = self.get_destructured(&o, a);
                        self.op_access = false;
                        let v = tri!(r);
                        match self.getter_hit.take() {
                            None => self.push(v),
                            Some(g) => {
                                if tri!(self.enter_getter(g, o)) {
                                    continue 'outer;
                                }
                            }
                        }
                    }
                    Op::DestructElem => {
                        let k = self.pop();
                        let o = self.pop();
                        self.frames[fi].pc = pc;
                        self.op_access = true;
                        let r = self.get_elem_destructured(&o, &k);
                        self.op_access = false;
                        let v = tri!(r);
                        match self.getter_hit.take() {
                            None => self.push(v),
                            Some(g) => {
                                if tri!(self.enter_getter(g, o)) {
                                    continue 'outer;
                                }
                            }
                        }
                    }
                    Op::SetProp(a, slot) => {
                        let n = self.stack.len();
                        let (os, vs) = (self.stack[n - 2], self.stack[n - 1]);
                        if let Some(id) = os.obj()
                            && vs.obj().is_none()
                            && !vs.is_lbl()
                            && self.ic_write(func, slot as usize, id, a, vs)
                        {
                            self.stack[n - 2] = vs;
                            self.stack.pop();
                            continue;
                        }
                        let v = self.pop();
                        let o = self.pop();
                        tri!(self.check_assignment_at(&o, a, &v));
                        if let Some(s) = tri!(self.op_write(&o, a, v)) {
                            self.frames[fi].pc = pc;
                            tri!(self.enter_setter(s, o, v));
                            continue 'outer;
                        }
                        self.push(v);
                    }
                    Op::GetElem => {
                        let n = self.stack.len();
                        let (os, ks) = (self.stack[n - 2], self.stack[n - 1]);
                        if let Some(id) = os.obj()
                            && ks.is_num()
                            && let Some(i) = fast_index(ks.f())
                        {
                            match &self.heap[id as usize].kind {
                                Kind::Array(items) => {
                                    if let Some(&s) = items.get(i)
                                        && !s.is_uninit()
                                    {
                                        self.stack[n - 2] = s;
                                        self.stack.pop();
                                        continue;
                                    }
                                }
                                Kind::Bytes(b) if b.elem.has_elements() && !b.elem.is_big() => {
                                    let v = b.num(self, i).map_or(Slot::UNDEF, Slot::num);
                                    self.stack[n - 2] = v;
                                    self.stack.pop();
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        let k = self.pop();
                        let o = self.pop();
                        if matches!(k, Value::Obj(_)) && self.operand_calls(&k) {
                            conv_op!(code::GET_ELEM, o, k, Value::Undef, 0, 0);
                        }
                        self.frames[fi].pc = pc;
                        match tri!(self.op_read_elem(&o, &k)) {
                            Read::Value(v) => self.push(v),
                            Read::Getter(g) => {
                                if tri!(self.enter_getter(g, o)) {
                                    continue 'outer;
                                }
                            }
                        }
                    }
                    Op::GetElemLocalOff(off, arr_l, idx_l) => {
                        let arr_s = self.stack[base + arr_l as usize];
                        let idx_s = self.stack[base + idx_l as usize];
                        if let Some(id) = arr_s.obj()
                            && idx_s.is_num()
                        {
                            let n = if off == 0 {
                                idx_s.f()
                            } else {
                                idx_s.f() + off as f64
                            };
                            if let Some(i) = fast_index(n) {
                                match &self.heap[id as usize].kind {
                                    Kind::Bytes(b) if b.elem.has_elements() && !b.elem.is_big() => {
                                        let v = b.num(self, i).map_or(Slot::UNDEF, Slot::num);
                                        self.stack.push(v);
                                        continue;
                                    }
                                    Kind::Array(items) if i < items.len() => {
                                        let s = items[i];
                                        if !s.is_uninit() {
                                            self.stack.push(s);
                                            continue;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        self.frames[fi].pc = pc;
                        match tri!(self.get_elem_local_off_slow(arr_s, idx_s, off)) {
                            ElemOffRead::Value(v) => self.push(v),
                            ElemOffRead::Getter(g, o) => {
                                if tri!(self.enter_getter(g, o)) {
                                    continue 'outer;
                                }
                            }
                            ElemOffRead::Conv { code, o, k, off } => {
                                conv_op!(code, o, k, Value::Undef, off, 0);
                            }
                        }
                    }
                    Op::SetElem => {
                        let n = self.stack.len();
                        let (os, ks, vs) =
                            (self.stack[n - 3], self.stack[n - 2], self.stack[n - 1]);
                        if let Some(id) = os.obj()
                            && ks.is_num()
                            && let Some(i) = fast_index(ks.f())
                        {
                            let o = &self.heap[id as usize];
                            match &o.kind {
                                Kind::Bytes(b)
                                    if vs.is_num() && b.elem.has_elements() && !b.elem.is_big() =>
                                {
                                    let b = **b;
                                    b.set_num(self, i, vs.f());
                                    self.stack[n - 3] = vs;
                                    self.stack.truncate(n - 2);
                                    continue;
                                }
                                Kind::Array(items)
                                    if vs.obj().is_none() && !vs.is_lbl() && o.flags == 0 =>
                                {
                                    if i < items.len() {
                                        if !items[i].is_uninit() {
                                            if let Kind::Array(items) =
                                                &mut self.heap[id as usize].kind
                                            {
                                                items[i] = vs;
                                            }
                                            self.stack[n - 3] = vs;
                                            self.stack.truncate(n - 2);
                                            continue;
                                        }
                                    } else if i == items.len() && self.array_append_slot(id, i, vs)
                                    {
                                        self.stack[n - 3] = vs;
                                        self.stack.truncate(n - 2);
                                        continue;
                                    }
                                }
                                _ => {}
                            }
                        }
                        let v = self.pop();
                        let k = self.pop();
                        let o = self.pop();
                        if matches!(k, Value::Obj(_)) && self.operand_calls(&k) {
                            conv_op!(code::SET_ELEM, o, k, v, 0, 0);
                        }
                        if v.may_hold_obj() && o.may_hold_obj() {
                            let a = tri!(self.key_of(&k));
                            tri!(self.check_assignment_at(&o, a, &v));
                        }
                        if let Some(s) = tri!(self.op_write_elem(&o, &k, v)) {
                            self.frames[fi].pc = pc;
                            tri!(self.enter_setter(s, o, v));
                            continue 'outer;
                        }
                        self.push(v);
                    }
                    Op::SetElemDrop => {
                        let n = self.stack.len();
                        let (os, ks, vs) =
                            (self.stack[n - 3], self.stack[n - 2], self.stack[n - 1]);
                        self.stack.truncate(n - 3);
                        if let Some(id) = os.obj()
                            && ks.is_num()
                            && let Some(i) = fast_index(ks.f())
                        {
                            let obj = &self.heap[id as usize];
                            match &obj.kind {
                                Kind::Bytes(b)
                                    if b.elem.has_elements() && !b.elem.is_big() && vs.is_num() =>
                                {
                                    let b = **b;
                                    b.set_num(self, i, vs.f());
                                    continue;
                                }
                                Kind::Array(items)
                                    if obj.flags == 0
                                        && vs.obj().is_none()
                                        && !vs.is_lbl()
                                        && i < items.len()
                                        && !items[i].is_uninit() =>
                                {
                                    if let Kind::Array(items) = &mut self.heap[id as usize].kind {
                                        items[i] = vs;
                                    }
                                    continue;
                                }
                                _ => {}
                            }
                        }
                        match tri!(self.set_elem_drop_slow(os, ks, vs)) {
                            ElemOffWrite::Done => {}
                            ElemOffWrite::Setter(s, o, v) => {
                                self.frames[fi].pc = pc;
                                tri!(self.enter_setter_drop(s, o, v));
                                continue 'outer;
                            }
                            ElemOffWrite::Conv { o, k, v, off } => {
                                conv_op!(code::SET_ELEM_OFF, o, k, v, off, 0);
                            }
                        }
                    }
                    Op::PrepElemLocalOff(off, arr_l, idx_l) => {
                        let arr_s = self.stack[base + arr_l as usize];
                        let idx_s = self.stack[base + idx_l as usize];
                        if let Some(id) = arr_s.obj()
                            && idx_s.is_num()
                            && matches!(
                                self.heap[id as usize].kind,
                                Kind::Bytes(_) | Kind::Array(_) | Kind::Ordinary
                            )
                        {
                            let k = if off == 0 {
                                idx_s
                            } else {
                                Slot::num(idx_s.f() + off as f64)
                            };
                            self.stack.push(arr_s);
                            self.stack.push(k);
                            continue;
                        }
                        match tri!(self.prep_elem_local_off_slow(arr_s, idx_s, off)) {
                            ElemOffPrep::Ready(o, k) => {
                                self.push(o);
                                self.push(k);
                            }
                            ElemOffPrep::Conv { o, k, off } => {
                                self.push(o);
                                conv_op!(code::PREP_ELEM_OFF, o, k, Value::Undef, off, 0);
                            }
                        }
                    }
                    Op::SetElemLocalOff(off, arr_l, idx_l) => {
                        let vs = self.stack.pop().unwrap_or_default();
                        let arr_s = self.stack[base + arr_l as usize];
                        let idx_s = self.stack[base + idx_l as usize];
                        if let Some(id) = arr_s.obj()
                            && idx_s.is_num()
                        {
                            let n = if off == 0 {
                                idx_s.f()
                            } else {
                                idx_s.f() + off as f64
                            };
                            if let Some(i) = fast_index(n) {
                                let obj = &self.heap[id as usize];
                                match &obj.kind {
                                    Kind::Bytes(b)
                                        if b.elem.has_elements()
                                            && !b.elem.is_big()
                                            && vs.is_num() =>
                                    {
                                        let b = **b;
                                        b.set_num(self, i, vs.f());
                                        continue;
                                    }
                                    Kind::Array(items)
                                        if obj.flags == 0
                                            && vs.obj().is_none()
                                            && !vs.is_lbl()
                                            && i < items.len()
                                            && !items[i].is_uninit() =>
                                    {
                                        if let Kind::Array(items) = &mut self.heap[id as usize].kind
                                        {
                                            items[i] = vs;
                                        }
                                        continue;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        match tri!(self.set_elem_local_off_slow(arr_s, idx_s, vs, off)) {
                            ElemOffWrite::Done => {}
                            ElemOffWrite::Setter(s, o, v) => {
                                self.frames[fi].pc = pc;
                                tri!(self.enter_setter_drop(s, o, v));
                                continue 'outer;
                            }
                            ElemOffWrite::Conv { o, k, v, off } => {
                                conv_op!(code::SET_ELEM_OFF, o, k, v, off, 0);
                            }
                        }
                    }
                    Op::GetMethod(a, slot) => {
                        let n = self.stack.len();
                        let os = self.stack[n - 1];
                        let target = if let Some(id) = os.obj() {
                            Some(id)
                        } else if os.is_str()
                            && a != self.names.length
                            && self.atoms.index(a).is_none()
                        {
                            Some(self.realm.string_proto)
                        } else if os.is_num() {
                            Some(self.realm.number_proto)
                        } else if os == Slot::FALSE || os == Slot::TRUE {
                            Some(self.realm.boolean_proto)
                        } else {
                            None
                        };
                        if let Some(id) = target
                            && let Some(f) = self.ic_read(func, slot as usize, id, a)
                        {
                            let o = self.stack[n - 1];
                            self.stack[n - 1] = f;
                            self.stack.push(o);
                            continue;
                        }
                        let o = self.pop();
                        if_labels! {
                            if let Value::Lbl(_) = o {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, o) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        self.frames[fi].pc = pc;
                        match tri!(self.op_read(&o, a)) {
                            Read::Value(f) => {
                                self.push(f);
                                self.push(o);
                            }
                            Read::Getter(g) => {
                                tri!(self.enter_getter_method(g, o));
                                continue 'outer;
                            }
                        }
                    }
                    Op::DelProp(a) => {
                        let o = self.pop();
                        if_labels! {
                            if o.is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, o) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        let r = tri!(self.delete(&o, a));
                        self.push(Value::Bool(r));
                    }
                    Op::DelElem => {
                        if_labels! {
                            let n = self.stack.len();
                            if self.stack[n - 1].is_lbl() || self.stack[n - 2].is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        let k = self.pop();
                        let o = self.pop();
                        if matches!(k, Value::Obj(_)) && self.operand_calls(&k) {
                            conv_op!(code::DEL_ELEM, o, k, Value::Undef, 0, 0);
                        }
                        // A namespace path takes only string names, as when it is read.
                        if !matches!(k, Value::Str(_))
                            && matches!(o, Value::Obj(id) if matches!(self.heap[id as usize].kind, Kind::Namespace(_)))
                        {
                            throw!(self.namespace_key_error(o.as_obj().unwrap_or(0)));
                        }
                        let a = tri!(self.key_of(&k));
                        let r = tri!(self.delete_computed(&o, a, true));
                        self.push(Value::Bool(r));
                    }
                    Op::In => {
                        if_labels! {
                            let n = self.stack.len();
                            if self.stack[n - 1].is_lbl() || self.stack[n - 2].is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        let o = self.pop();
                        let k = self.pop();
                        if matches!(k, Value::Obj(_)) && self.in_key_calls(&o, &k) {
                            conv_op!(code::IN, o, k, Value::Undef, 0, 0);
                        }
                        let r = tri!(self.has_property(&o, &k));
                        self.push(Value::Bool(r));
                    }
                    Op::InstanceOf => {
                        if_labels! {
                            let n = self.stack.len();
                            if self.stack[n - 1].is_lbl() || self.stack[n - 2].is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        let c = self.pop();
                        let v = self.pop();
                        let r = tri!(self.instance_of(&v, &c));
                        self.push(Value::Bool(r));
                    }
                    Op::DefineAccessor(a, setter) => {
                        // A literal a labeled spread labeled (`label_vm.rs`), apart, as all of its ops are.
                        if_labels! {
                            let n = self.stack.len();
                            if self.stack[n - 2].is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        let f = self.pop();
                        if let Value::Obj(id) = self.top() {
                            self.define_accessor_half(id, a, setter, f, true);
                        }
                    }
                    Op::DefineAccessorElem(setter) => {
                        if_labels! {
                            let n = self.stack.len();
                            if self.stack[n - 3].is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        let f = self.pop();
                        let k = self.pop();
                        let a = tri!(self.key_of(&k));
                        // A computed key names the function when the literal runs: `get x`, `set [Symbol.iterator]`.
                        if let Value::Obj(fid) = f {
                            let shown = match a {
                                0..=SYM_LAST => crate::ops::symbol_shown(a).to_owned(),
                                _ => self.key_text(a),
                            };
                            let name = format!("{} {shown}", if setter { "set" } else { "get" });
                            let nv = self.str_val(&name);
                            let nk = self.names.name;
                            self.heap[fid as usize]
                                .props
                                .insert(nk, nv, 0, &mut self.shapes);
                        }
                        if let Value::Obj(id) = self.top() {
                            self.define_accessor_half(id, a, setter, f, true);
                        }
                    }
                    Op::NameByKey(mode) => tri!(self.name_by_key(mode)),
                    Op::Class(derived) => tri!(self.class_op(derived)),
                    Op::DefineMethod(a, flags) => tri!(self.define_method(a, flags)),
                    Op::SetFields => self.set_fields(),
                    Op::InitFields => {
                        self.frames[fi].pc = pc;
                        let callee = self.stack[base - 2].get();
                        if tri!(self.init_fields(callee)) {
                            continue 'outer;
                        }
                    }
                    Op::InitStatic => {
                        self.frames[fi].pc = pc;
                        if tri!(self.init_static()) {
                            continue 'outer;
                        }
                    }
                    Op::SuperCall(argc, nt) => {
                        self.frames[fi].pc = pc;
                        if tri!(self.super_call(base, argc, nt)) {
                            continue 'outer;
                        }
                    }
                    Op::SuperBind => tri!(self.super_bind()),
                    Op::GetSuper(a, flags) => {
                        if let Some((g, this)) = tri!(self.get_super(a, flags)) {
                            self.frames[fi].pc = pc;
                            if flags & 1 != 0 {
                                tri!(self.enter_getter_method(g, this));
                                continue 'outer;
                            }
                            if tri!(self.enter_getter(g, this)) {
                                continue 'outer;
                            }
                        }
                    }
                    Op::PutSuper(a, flags) => {
                        if let Some((s, this, v)) = tri!(self.put_super(a, flags)) {
                            self.frames[fi].pc = pc;
                            tri!(self.enter_setter(s, this, v));
                            continue 'outer;
                        }
                    }
                    Op::SetHome(depth) => {
                        if_labels! {
                            let n = self.stack.len();
                            if self.stack[n - 1 - depth as usize].is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        let n = self.stack.len();
                        let (f, home) = (self.stack[n - 1], self.stack[n - 1 - depth as usize]);
                        if let Some(fid) = f.obj()
                            && let Kind::Closure(c) = &mut self.heap[fid as usize].kind
                        {
                            c.home = home;
                        }
                    }
                    Op::Home => {
                        let h = self.home_of(self.stack[base - 2].get());
                        self.push(h);
                    }
                    Op::CtorReturn(derived) => tri!(self.ctor_return(derived)),
                    Op::DefineClassField(a, computed) => tri!(self.define_class_field(a, computed)),
                    Op::DefineField(a) => {
                        if_labels! {
                            let n = self.stack.len();
                            if self.stack[n - 2].is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        let v = self.stack.pop().unwrap_or(Slot::UNDEF);
                        if let Some(id) = self.stack.last().and_then(|s| s.obj()) {
                            self.define_slot(id, a, v);
                        }
                    }
                    Op::DefineElem => {
                        // A key that converts by calling the program goes through its convert frame, which defines on
                        // the literal's object (`code::DEFINE_ELEM`).
                        if_labels! {
                            let n = self.stack.len();
                            if self.stack[n - 3].is_lbl() && !self.operand_calls(&self.stack[n - 2].get()) {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        let v = self.pop();
                        let k = self.pop();
                        if matches!(k, Value::Obj(_)) && self.operand_calls(&k) {
                            conv_op!(code::DEFINE_ELEM, k, v, Value::Undef, 0, 0);
                        }
                        let a = tri!(self.key_of(&k));
                        if let Value::Obj(id) = self.top() {
                            self.define(id, a, v);
                        }
                    }
                    Op::NewObject(n) => {
                        let id = self.new_object_op();
                        if id == Id::MAX {
                            throw!(Value::Undef);
                        }
                        if n != 0 {
                            self.heap[id as usize].props.reserve_exact(n as usize);
                        }
                        self.push(Value::Obj(id));
                    }
                    Op::NewArray(n) => {
                        let id = self.new_array_from_stack(n as usize);
                        if id == Id::MAX {
                            throw!(Value::Undef);
                        }
                        self.push(Value::Obj(id));
                    }
                    Op::ArrayPush => {
                        let v = self.stack.pop().unwrap_or(Slot::UNDEF);
                        if let Some(id) = self.stack.last().and_then(|s| s.obj())
                            && let Kind::Array(items) = &mut self.heap[id as usize].kind
                        {
                            if items.len() >= self.gc.max_array_len as usize {
                                throw!(self.range_error("Invalid array length"));
                            }
                            items.push(v);
                            self.heap.mark_contained_slot(v);
                        }
                    }
                    Op::ArraySpread => {
                        let top = self.stack.last().copied().unwrap_or_default();
                        if let Some(g) = self.suspended_generator(top) {
                            self.stack.pop();
                            self.frames[fi].pc = pc;
                            let arr = self.top().as_obj().unwrap_or(0);
                            // The reference opens a generator with a call of its `Symbol.iterator`.
                            self.spend(NATIVE_FUEL);
                            if self.enter_generator(g, Resume::Collect(arr), false) {
                                self.stack.push(Slot::UNDEF);
                            }
                            continue 'outer;
                        }
                        let src = self.pop();
                        if !self.is_iterable(&src) {
                            if_labels! {
                                if let Value::Lbl(_) = src {
                                    if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, src) {
                                        return exit;
                                    }
                                    continue 'outer;
                                }
                            }
                            throw!(self.not_iterable(&src, crate::bytecode::ITER_SPREAD));
                        }
                        let open = self.open_fuel(&src, crate::bytecode::ITER_SPREAD);
                        self.spend(open);
                        if let Some(r) = self.spread_by_call(src) {
                            self.frames[fi].pc = pc;
                            tri!(r);
                            self.entered = false;
                            continue 'outer;
                        }
                        let items = tri!(self.iterate_to_vec(&src));
                        if let Value::Obj(id) = self.top() {
                            if let Kind::Array(arr) = &self.heap[id as usize].kind
                                && arr.len().saturating_add(items.len())
                                    > self.gc.max_array_len as usize
                            {
                                throw!(self.range_error("Invalid array length"));
                            }
                            self.charge_heap(items.len() as u64 * crate::heap::ELEMENT_BYTES);
                            self.heap.mark_contained_slice(&items);
                            if let Kind::Array(arr) = &mut self.heap[id as usize].kind {
                                arr.extend(items.into_iter().map(Slot::pack));
                            }
                        }
                    }
                    Op::ObjectSpread => {
                        // A labeled value spread, or a literal a labeled spread labeled before (`label_vm.rs`).
                        if_labels! {
                            let n = self.stack.len();
                            if self.stack[n - 1].is_lbl() || self.stack[n - 2].is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        self.frames[fi].pc = pc;
                        let src = self.pop();
                        if let Value::Obj(id) = self.top() {
                            tri!(self.spread_props(id, &src));
                            // Its getters are called from a frame, which leaves the object where it is.
                            if std::mem::take(&mut self.entered) {
                                continue 'outer;
                            }
                        }
                    }
                    Op::ObjRest(n) => {
                        // The rest of a labeled value (`label_vm.rs`).
                        if_labels! {
                            let at = self.stack.len() - 1 - n as usize;
                            if self.stack[at].is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        let keys: Vec<Value> = self
                            .stack
                            .drain(self.stack.len() - n as usize..)
                            .map(Slot::get)
                            .collect();
                        let src = self.pop();
                        let mut excluded = Vec::with_capacity(keys.len());
                        for k in &keys {
                            excluded.push(tri!(self.key_of(k)));
                        }
                        self.frames[fi].pc = pc;
                        let id = self.new_object();
                        tri!(self.rest_props(id, &src, &excluded));
                        // Its getters are called from a frame, which pushes the object.
                        if std::mem::take(&mut self.entered) {
                            continue 'outer;
                        }
                        self.push(Value::Obj(id));
                    }
                    Op::ToKey => {
                        let k = self.top();
                        if !matches!(k, Value::Num(_) | Value::Str(_) | Value::Sym(_)) {
                            self.frames[fi].pc = pc;
                            if self.operand_calls(&k) {
                                self.stack.pop();
                                conv_op!(code::TO_KEY, k, Value::Undef, Value::Undef, 0, 0);
                            }
                            let a = tri!(self.key_of(&k));
                            self.stack.pop();
                            let v = if a <= SYM_LAST {
                                Value::Sym(a)
                            } else {
                                self.atom_val(a)
                            };
                            // A labeled key read through `super` keeps its labels for what it reads (`get_super`).
                            #[cfg(feature = "labels")]
                            let v = match code.get(pc) {
                                Some(Op::GetSuper(_, f)) if f & 2 != 0 && k.is_lbl() => {
                                    let set = self.set_of(&k);
                                    self.relabel(v, set)
                                }
                                _ => v,
                            };
                            self.push(v);
                        }
                    }
                    Op::RequireCoercible => {
                        // A labeled value is destructured as its value is: one that is nullish throws, as reading a
                        // member of it does (a throw a labeled operand causes is not asked about, `rust/LABELS.md`).
                        #[cfg(feature = "labels")]
                        let v = self.see_through(self.top());
                        #[cfg(not(feature = "labels"))]
                        let v = self.top();
                        if v.is_nullish() {
                            let t = if let Value::Null = v {
                                "null"
                            } else {
                                "undefined"
                            };
                            throw!(
                                self.type_error(&format!("Cannot destructure {t} as it is {t}."))
                            );
                        }
                    }

                    Op::Add => {
                        let n = self.stack.len();
                        let (a, b) = (self.stack[n - 2], self.stack[n - 1]);
                        if a.is_num() && b.is_num() {
                            self.stack[n - 2] = Slot::num(a.f() + b.f());
                            self.stack.pop();
                            continue;
                        }
                        let b = self.pop();
                        let a = self.pop();
                        let r = match (&a, &b) {
                            (Value::Num(x), Value::Num(y)) => Value::Num(x + y),
                            (Value::Obj(_), _) | (_, Value::Obj(_)) => slow!(code::ADD, a, b, 0, 0),
                            _ => tri!(self.add(a, b)),
                        };
                        self.push(r);
                    }
                    Op::Sub => num_op!(code::SUB, x, y => x - y),
                    Op::Mul => num_op!(code::MUL, x, y => x * y),
                    Op::Div => num_op!(code::DIV, x, y => x / y),
                    Op::Mod => num_op!(code::MOD, x, y => js_rem(x, y)),
                    Op::Pow => num_op!(code::POW, x, y => js_pow(x, y)),
                    Op::BitAnd | Op::BitOr | Op::BitXor | Op::Shl | Op::Shr | Op::UShr => {
                        let n = self.stack.len();
                        let (a, b) = (self.stack[n - 2], self.stack[n - 1]);
                        if a.is_num() && b.is_num() {
                            let (x, y) = (to_i32(a.f()), to_i32(b.f()));
                            let r = match op {
                                Op::BitAnd => (x & y) as f64,
                                Op::BitOr => (x | y) as f64,
                                Op::BitXor => (x ^ y) as f64,
                                Op::Shl => x.wrapping_shl(y as u32 & 31) as f64,
                                Op::Shr => (x >> (y as u32 & 31)) as f64,
                                _ => ((x as u32) >> (y as u32 & 31)) as f64,
                            };
                            self.stack[n - 2] = Slot::finite(r);
                            self.stack.pop();
                            continue;
                        }
                        let c = match op {
                            Op::BitAnd => code::BIT_AND,
                            Op::BitOr => code::BIT_OR,
                            Op::BitXor => code::BIT_XOR,
                            Op::Shl => code::SHL,
                            Op::Shr => code::SHR,
                            _ => code::USHR,
                        };
                        let b = self.pop();
                        let a = self.pop();
                        let r = slow!(c, a, b, 0, 0);
                        self.push(r);
                    }
                    Op::Eq => {
                        let b = self.pop();
                        let a = self.pop();
                        let r = slow!(code::EQ, a, b, 0, 0);
                        self.push(r);
                    }
                    Op::Ne => {
                        let b = self.pop();
                        let a = self.pop();
                        let r = slow!(code::NE, a, b, 0, 0);
                        self.push(r);
                    }
                    Op::StrictEq | Op::StrictNe => {
                        let n = self.stack.len();
                        let (a, b) = (self.stack[n - 2], self.stack[n - 1]);
                        let eq = if a.is_num() && b.is_num() {
                            a.f() == b.f()
                        } else if a.0 == b.0 {
                            lbl!(a.is_lbl() => {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            } else {
                                true
                            })
                        } else if a.is_str() && b.is_str() {
                            self.str_eq(a.payload(), b.payload())
                        } else {
                            lbl!(a.is_lbl() || b.is_lbl() => {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            } else {
                                false
                            })
                        };
                        let r = if matches!(op, Op::StrictEq) { eq } else { !eq };
                        self.stack[n - 2] = Slot::pack(Value::Bool(r));
                        self.stack.pop();
                    }
                    Op::Lt => cmp_op!(code::LT, <),
                    Op::Gt => cmp_op!(code::GT, >),
                    Op::Le => cmp_op!(code::LE, <=),
                    Op::Ge => cmp_op!(code::GE, >=),
                    Op::Neg => {
                        let a = self.pop();
                        if self.operand_calls(&a) {
                            conv_op!(code::NEG, a, Value::Undef, Value::Undef, 0, 0);
                        }
                        tri!(self.data_operand(&a, "Unary operators require data values."));
                        let x = match a {
                            Value::Num(x) => x,
                            Value::Big(id) => {
                                let r = tri!(self.big_unary(code::NEG, id));
                                self.push(r);
                                continue;
                            }
                            _ => tri!(self.number_of(&a)),
                        };
                        self.push(Value::Num(-x));
                    }
                    Op::ToNumber | Op::ToNumeric => {
                        let a = self.pop();
                        if self.operand_calls(&a) {
                            let which = match (op, code.get(pc..pc + 3)) {
                                (Op::ToNumeric, Some(next)) if next.contains(&Op::Dec) => 1,
                                (Op::ToNumeric, _) => 0,
                                _ => 2,
                            };
                            conv_op!(code::TO_NUMBER, a, Value::Undef, Value::Undef, which, 0);
                        }
                        if self.is_opaque_operand(&a) {
                            let msg = match (op, code.get(pc..pc + 3)) {
                                (Op::ToNumeric, Some(next)) if next.contains(&Op::Dec) => {
                                    "'--' requires a data value."
                                }
                                (Op::ToNumeric, _) => "'++' requires a data value.",
                                _ => "Unary operators require data values.",
                            };
                            throw!(self.invalid_data(msg));
                        }
                        let x = match a {
                            Value::Num(x) => x,
                            // ToNumeric keeps a BigInt. `matches!`, not `==`: `PartialEq` takes `op` by
                            // reference, which keeps every decoded instruction in memory.
                            Value::Big(_) if matches!(op, Op::ToNumeric) => {
                                self.push(a);
                                continue;
                            }
                            _ => tri!(self.number_of(&a)),
                        };
                        self.push(Value::Num(x));
                    }
                    Op::Not => {
                        let a = self.pop();
                        if_labels! {
                            if a.is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, a) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        self.push(Value::Bool(!self.truthy(&a)));
                    }
                    Op::BitNot => {
                        let a = self.pop();
                        if self.operand_calls(&a) {
                            conv_op!(code::BIT_NOT, a, Value::Undef, Value::Undef, 0, 0);
                        }
                        tri!(self.data_operand(&a, "Unary operators require data values."));
                        if let Value::Big(id) = a {
                            let r = tri!(self.big_unary(code::BIT_NOT, id));
                            self.push(r);
                            continue;
                        }
                        let x = tri!(self.number_of(&a));
                        self.push(Value::Num(!to_i32(x) as f64));
                    }
                    Op::RegExp => {
                        let flags = self.pop();
                        let pattern = self.pop();
                        let (Value::Str(p), Value::Str(f)) = (pattern, flags) else {
                            continue;
                        };
                        let r = tri!(crate::builtins::regexp::new_regexp_ids(self, p, f));
                        self.push(r);
                    }
                    Op::Typeof => {
                        let a = self.pop();
                        if_labels! {
                            if a.is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, a) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        let t = self.type_of(&a);
                        let t = self.static_str(t);
                        self.push(t);
                    }
                    Op::Inc | Op::Dec => {
                        let a = self.pop();
                        if self.operand_calls(&a) {
                            let c = if matches!(op, Op::Inc) {
                                code::INC
                            } else {
                                code::DEC
                            };
                            conv_op!(c, a, Value::Undef, Value::Undef, 0, 0);
                        }
                        let msg = if matches!(op, Op::Inc) {
                            "'++' requires a data value."
                        } else {
                            "'--' requires a data value."
                        };
                        tri!(self.data_operand(&a, msg));
                        let x = match a {
                            Value::Num(x) => x,
                            Value::Big(id) => {
                                let c = if matches!(op, Op::Inc) {
                                    code::INC
                                } else {
                                    code::DEC
                                };
                                let r = tri!(self.big_unary(c, id));
                                self.push(r);
                                continue;
                            }
                            _ => tri!(self.number_of(&a)),
                        };
                        self.push(Value::Num(if matches!(op, Op::Inc) {
                            x + 1.0
                        } else {
                            x - 1.0
                        }));
                    }
                    Op::ToStr => {
                        let a = self.pop();
                        if self.operand_calls(&a) {
                            conv_op!(code::TO_STR, a, Value::Undef, Value::Undef, 0, 0);
                        }
                        let s = match a {
                            Value::Str(_) => a,
                            _ => Value::Str(tri!(self.string_of(&a))),
                        };
                        self.push(s);
                    }
                    Op::Concat(n) => {
                        let start = self.stack.len() - n as usize;
                        let mut parts = std::mem::take(&mut self.concat_parts);
                        parts.extend(
                            self.stack[start..]
                                .iter()
                                .filter(|p| p.is_str())
                                .map(|p| p.payload()),
                        );
                        // A part that isn't a string is labeled (`label_vm.rs`): all of them, with their labels.
                        if_labels! {
                            if parts.len() != n as usize {
                                parts.clear();
                                self.concat_parts = parts;
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        self.stack.truncate(start);
                        let len: usize = parts.iter().map(|p| self.atoms.get(*p).len()).sum();
                        let v = if len <= crate::ops::MAX_STRING_LEN {
                            self.concat_strs_checked(&parts)
                        } else {
                            Value::Uninit
                        };
                        parts.clear();
                        self.concat_parts = parts;
                        if matches!(v, Value::Uninit) {
                            if self.fatal.is_some() {
                                throw!(Value::Undef);
                            }
                            throw!(self.range_error("Invalid string length"));
                        }
                        self.push(v);
                    }
                    Op::Template(i) => {
                        let t = self.template_object(i as usize);
                        self.push(t);
                    }
                    Op::AddLocal(i) => {
                        let b = self.pop();
                        let slot = base + i as usize;
                        let a = self.stack[slot].get();
                        let r = match (a, b) {
                            (Value::Num(x), Value::Num(y)) => Value::Num(x + y),
                            (Value::Str(sa), Value::Str(sb))
                                if sa != sb && self.atoms.is_builder(sa) =>
                            {
                                let added = self.atoms.get(sb).len();
                                if self.atoms.get(sa).len() + added > crate::ops::MAX_STRING_LEN {
                                    throw!(self.range_error("Invalid string length"));
                                }
                                self.atoms.push_in_place(sa, sb);
                                a
                            }
                            (a, b) => {
                                let r = slow!(code::ADD_LOCAL, a, b, i, 0);
                                if let Value::Str(id) = r {
                                    self.atoms.set_builder(id);
                                }
                                r
                            }
                        };
                        self.stack[slot] = Slot::pack(r);
                    }
                    Op::AddLocalI(i, d) => {
                        let slot = base + i as usize;
                        let v = self.stack[slot];
                        if v.is_num() {
                            self.stack[slot] = Slot::num(v.f() + d as f64);
                        } else {
                            let r = slow!(code::ADD_LOCAL, v.get(), Value::Num(d as f64), i, 0);
                            if let Value::Str(id) = r {
                                self.atoms.set_builder(id);
                            }
                            self.stack[slot] = Slot::pack(r);
                        }
                    }
                    Op::SubLocalI(i, d) => {
                        let slot = base + i as usize;
                        let v = self.stack[slot];
                        if v.is_num() {
                            self.stack[slot] = Slot::num(v.f() - d as f64);
                        } else {
                            let r = slow!(code::SUB_LOCAL, v.get(), Value::Num(d as f64), i, 0);
                            self.stack[slot] = Slot::pack(r);
                        }
                    }
                    Op::IncLocal(i) => {
                        let slot = base + i as usize;
                        let v = self.stack[slot];
                        if v.is_num() {
                            self.stack[slot] = Slot::num(v.f() + 1.0);
                        } else {
                            let r = slow!(code::INC_LOCAL, v.get(), Value::Undef, i, 0);
                            self.stack[slot] = Slot::pack(r);
                        }
                    }
                    Op::DecLocal(i) => {
                        let slot = base + i as usize;
                        let v = self.stack[slot];
                        if v.is_num() {
                            self.stack[slot] = Slot::num(v.f() - 1.0);
                        } else {
                            let r = slow!(code::INC_LOCAL, v.get(), Value::Undef, i, 1);
                            self.stack[slot] = Slot::pack(r);
                        }
                    }
                    Op::ForLoopLt(ab, target) => {
                        tri!(self.tick());
                        if self.suspend_wanted && resumable && !self.gc_point() {
                            self.budget += 1;
                            self.frames[fi].pc = pc - 1;
                            self.suspended = true;
                            return Ok(Exit::Suspend);
                        }
                        let idx = (ab & 0xffff) as usize;
                        let lim = (ab >> 16) as usize;
                        let iv = self.stack[base + idx];
                        let lv = self.stack[base + lim];
                        if iv.is_num() && lv.is_num() {
                            let next = iv.f() + 1.0;
                            self.stack[base + idx] = Slot::num(next);
                            if next < lv.f() {
                                pc = target as usize;
                            }
                        } else {
                            self.frames[fi].pc = pc;
                            match self.for_loop_slow(base, idx as u8, lim as u8, false, target) {
                                Ok(Some(true)) => pc = target as usize,
                                Ok(Some(false)) => {}
                                Ok(None) => continue 'outer,
                                Err(e) => throw!(e),
                            }
                        }
                    }
                    Op::ForLoopLe(ab, target) => {
                        tri!(self.tick());
                        if self.suspend_wanted && resumable && !self.gc_point() {
                            self.budget += 1;
                            self.frames[fi].pc = pc - 1;
                            self.suspended = true;
                            return Ok(Exit::Suspend);
                        }
                        let idx = (ab & 0xffff) as usize;
                        let lim = (ab >> 16) as usize;
                        let iv = self.stack[base + idx];
                        let lv = self.stack[base + lim];
                        if iv.is_num() && lv.is_num() {
                            let next = iv.f() + 1.0;
                            self.stack[base + idx] = Slot::num(next);
                            if next <= lv.f() {
                                pc = target as usize;
                            }
                        } else {
                            self.frames[fi].pc = pc;
                            match self.for_loop_slow(base, idx as u8, lim as u8, true, target) {
                                Ok(Some(true)) => pc = target as usize,
                                Ok(Some(false)) => {}
                                Ok(None) => continue 'outer,
                                Err(e) => throw!(e),
                            }
                        }
                    }

                    Op::Jump(t) => {
                        if (t as usize) < pc {
                            tri!(self.tick());
                            if self.suspend_wanted && resumable && !self.gc_point() {
                                self.frames[fi].pc = t as usize;
                                self.suspended = true;
                                return Ok(Exit::Suspend);
                            }
                        }
                        pc = t as usize;
                    }
                    Op::JumpIfFalse(t) => {
                        let v = self.stack.pop().unwrap_or_default();
                        let jump = if v == Slot::FALSE {
                            true
                        } else if v == Slot::TRUE {
                            false
                        } else {
                            lbl!(v.is_lbl() => {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, v.get()) {
                                    return exit;
                                }
                                continue 'outer;
                            } else {
                                !self.truthy(&v.get())
                            })
                        };
                        if jump {
                            pc = t as usize;
                        }
                    }
                    Op::JumpUnless(cmp, t) => {
                        let n = self.stack.len();
                        let (a, b) = (self.stack[n - 2], self.stack[n - 1]);
                        self.stack.truncate(n - 2);
                        let r = if a.is_num() && b.is_num() {
                            compare(cmp, a.f(), b.f())
                        } else {
                            let ac = crate::conversion::arith_code(cmp);
                            let r = slow!(code::JUMP_UNLESS, a.get(), b.get(), ac, t);
                            self.truthy(&r)
                        };
                        if !r {
                            pc = t as usize;
                        }
                    }
                    Op::JumpUnlessI(cmp, k, t) => {
                        let a = self.stack.pop().unwrap_or_default();
                        let r = if a.is_num() {
                            compare(cmp, a.f(), k as f64)
                        } else {
                            let ac = crate::conversion::arith_code(cmp);
                            let r = slow!(code::JUMP_UNLESS, a.get(), Value::Num(k as f64), ac, t);
                            self.truthy(&r)
                        };
                        if !r {
                            pc = t as usize;
                        }
                    }
                    Op::JumpIfFalseLtLocal(ab, t) => {
                        let va = self.stack[base + (ab & 0xffff) as usize];
                        let vb = self.stack[base + (ab >> 16) as usize];
                        let r = if va.is_num() && vb.is_num() {
                            va.f() < vb.f()
                        } else {
                            if va.is_str() {
                                self.atoms.clear_builder(va.payload());
                            }
                            if vb.is_str() {
                                self.atoms.clear_builder(vb.payload());
                            }
                            let ac = crate::conversion::arith_code(Arith::Lt);
                            let r = slow!(code::JUMP_UNLESS, va.get(), vb.get(), ac, t);
                            self.truthy(&r)
                        };
                        if !r {
                            pc = t as usize;
                        }
                    }
                    Op::JumpIfFalseLeLocal(ab, t) => {
                        let va = self.stack[base + (ab & 0xffff) as usize];
                        let vb = self.stack[base + (ab >> 16) as usize];
                        let r = if va.is_num() && vb.is_num() {
                            va.f() <= vb.f()
                        } else {
                            if va.is_str() {
                                self.atoms.clear_builder(va.payload());
                            }
                            if vb.is_str() {
                                self.atoms.clear_builder(vb.payload());
                            }
                            let ac = crate::conversion::arith_code(Arith::Le);
                            let r = slow!(code::JUMP_UNLESS, va.get(), vb.get(), ac, t);
                            self.truthy(&r)
                        };
                        if !r {
                            pc = t as usize;
                        }
                    }
                    Op::JumpIfTrue(t) => {
                        let v = self.pop();
                        let jump = lbl!(v.is_lbl() => {
                            if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, v) {
                                return exit;
                            }
                            continue 'outer;
                        } else {
                            self.truthy(&v)
                        });
                        if jump {
                            if (t as usize) < pc {
                                tri!(self.tick());
                                if self.suspend_wanted && resumable && !self.gc_point() {
                                    self.frames[fi].pc = t as usize;
                                    self.suspended = true;
                                    return Ok(Exit::Suspend);
                                }
                            }
                            pc = t as usize;
                        }
                    }
                    Op::JumpIfFalseKeep(t) => {
                        let v = self.stack.last().copied().unwrap_or_default();
                        let jump = if v == Slot::FALSE {
                            true
                        } else if v == Slot::TRUE {
                            false
                        } else {
                            lbl!(v.is_lbl() => {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, v.get()) {
                                    return exit;
                                }
                                continue 'outer;
                            } else {
                                v == Slot::UNDEF || !self.truthy(&v.get())
                            })
                        };
                        if jump {
                            pc = t as usize;
                        } else {
                            self.stack.pop();
                        }
                    }
                    Op::JumpIfTrueKeep(t) => {
                        let v = self.stack.last().copied().unwrap_or_default();
                        let jump = if v == Slot::TRUE {
                            true
                        } else if v == Slot::FALSE || v == Slot::UNDEF {
                            false
                        } else {
                            lbl!(v.is_lbl() => {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, v.get()) {
                                    return exit;
                                }
                                continue 'outer;
                            } else {
                                self.truthy(&v.get())
                            })
                        };
                        if jump {
                            pc = t as usize;
                        } else {
                            self.stack.pop();
                        }
                    }
                    Op::JumpIfNotNullishKeep(t) => {
                        if_labels! {
                            if self.stack.last().is_some_and(|v| v.is_lbl()) {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        if !self.top().is_nullish() {
                            pc = t as usize;
                        } else {
                            self.stack.pop();
                        }
                    }
                    Op::JumpIfNotUndef(t) => {
                        if self.stack.last() != Some(&Slot::UNDEF) {
                            // A default value applies when a labeled value is undefined.
                            if_labels! {
                                if self.stack.last().is_some_and(|v| v.is_lbl()) {
                                    if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                        return exit;
                                    }
                                    continue 'outer;
                                }
                            }
                            pc = t as usize;
                        }
                    }
                    Op::OptChain(t) => {
                        if_labels! {
                            if self.stack.last().is_some_and(|v| v.is_lbl()) {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        if self.top().is_nullish() {
                            self.stack.pop();
                            self.push(Value::Undef);
                            pc = t as usize;
                        }
                    }
                    Op::OptCall(t) => {
                        let n = self.stack.len();
                        if_labels! {
                            if self.stack[n - 2].is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        if self.stack[n - 2].get().is_nullish() {
                            self.stack.truncate(n - 2);
                            self.push(Value::Undef);
                            pc = t as usize;
                        }
                    }

                    Op::Closure(idx) => {
                        let id = self.make_closure(idx);
                        if id == Id::MAX {
                            throw!(Value::Undef);
                        }
                        self.push(Value::Obj(id));
                    }
                    Op::Call(argc) => {
                        self.frames[fi].pc = pc;
                        if tri!(self.call_op(argc as usize)) {
                            if self.park
                                && let Some(result) = self.parked()
                            {
                                return Ok(Exit::Return(Slot::pack(result)));
                            }
                            continue 'outer;
                        }
                    }
                    Op::CallSpread => {
                        self.frames[fi].pc = pc;
                        let arr = self.pop();
                        let args = match &arr {
                            Value::Obj(id) => match &self.heap[*id as usize].kind {
                                Kind::Array(items) => crate::ops::without_holes(items),
                                _ => Vec::new(),
                            },
                            #[cfg(feature = "labels")]
                            Value::Lbl(_) => {
                                if let Some(exit) =
                                    self.labeled_instruction_at(fi, func, resumable, pc - 1, arr)
                                {
                                    return exit;
                                }
                                continue 'outer;
                            }
                            _ => Vec::new(),
                        };
                        let argc = args.len();
                        self.stack.extend(args.into_iter().map(Slot::pack));
                        if tri!(self.call_op(argc)) {
                            if self.park
                                && let Some(result) = self.parked()
                            {
                                return Ok(Exit::Return(Slot::pack(result)));
                            }
                            continue 'outer;
                        }
                    }
                    Op::New(argc) => {
                        self.frames[fi].pc = pc;
                        if tri!(self.construct_op(argc as usize)) {
                            continue 'outer;
                        }
                    }
                    Op::NewSpread => {
                        self.frames[fi].pc = pc;
                        let arr = self.pop();
                        let args = match &arr {
                            Value::Obj(id) => match &self.heap[*id as usize].kind {
                                Kind::Array(items) => crate::ops::without_holes(items),
                                _ => Vec::new(),
                            },
                            #[cfg(feature = "labels")]
                            Value::Lbl(_) => {
                                if let Some(exit) =
                                    self.labeled_instruction_at(fi, func, resumable, pc - 1, arr)
                                {
                                    return exit;
                                }
                                continue 'outer;
                            }
                            _ => Vec::new(),
                        };
                        let argc = args.len();
                        self.stack.extend(args.into_iter().map(Slot::pack));
                        if tri!(self.construct_op(argc)) {
                            continue 'outer;
                        }
                    }
                    Op::Return => {
                        let v = self.pop();
                        let frame = self.frames.pop().expect("frame");
                        // A plain function's return, the common one, needs none of what follows.
                        if let FrameKind::Normal | FrameKind::Native(..) = frame.kind {
                            self.stack.truncate(frame.base - 2);
                            self.handlers.truncate(frame.hbase as usize);
                            let is_base = frame.is_base;
                            self.retire_frame(frame);
                            if is_base {
                                return Ok(Exit::Return(Slot::pack(v)));
                            }
                            self.push(v);
                            continue 'outer;
                        }
                        // The program's body ends: its bindings are measured before they go.
                        if let FrameKind::Async(c) = frame.kind
                            && self.heap_meter.is_some()
                            && self.coroutines[c as usize].promise.is_none()
                        {
                            self.heap_body_end(v);
                        }
                        self.stack.truncate(frame.base - 2);
                        self.handlers.truncate(frame.hbase as usize);
                        let result = match frame.kind {
                            FrameKind::Normal | FrameKind::Native(..) => v,
                            FrameKind::Async(c) => match self.coroutines[c as usize].promise {
                                Some(p) => {
                                    self.free_coroutine(c);
                                    self.resolve_promise(p, v);
                                    Value::Obj(p)
                                }
                                None => {
                                    crate::cross::program_result(self, v)?;
                                    if std::mem::take(&mut self.entered) {
                                        // The result's crossing runs in a native frame, as the run's base in
                                        // place of the program's frame.
                                        self.host.meter.bytecode = false;
                                        let is_base = frame.is_base;
                                        self.retire_frame(frame);
                                        if let Some(f) = self.frames.last_mut() {
                                            f.is_base = is_base;
                                        }
                                        continue 'outer;
                                    }
                                    Value::Undef
                                }
                            },
                            FrameKind::Generator(g, resume) => {
                                self.leave_generator(g, None);
                                let is_base = frame.is_base;
                                self.retire_frame(frame);
                                if self.is_async_generator(g) {
                                    self.async_generator_finish(g, Ok(v));
                                    return Ok(Exit::Return(Slot::pack(Value::Undef)));
                                }
                                if is_base {
                                    return Ok(Exit::Return(Slot::pack(v)));
                                }
                                self.generator_done(resume, v);
                                continue 'outer;
                            }
                        };
                        let is_base = frame.is_base;
                        self.retire_frame(frame);
                        if is_base {
                            return Ok(Exit::Return(Slot::pack(result)));
                        }
                        self.push(result);
                        continue 'outer;
                    }
                    Op::GeneratorStart => {
                        let is_async = func.is_async;
                        let (pk, callee) = (self.names.prototype, self.stack[base - 2].get());
                        let proto = match callee {
                            Value::Obj(c) => self.get_obj(c, pk).as_obj(),
                            _ => None,
                        };
                        let proto = proto.unwrap_or(if is_async {
                            self.realm.async_generator_proto
                        } else {
                            self.realm.generator_proto
                        });
                        self.frames[fi].pc = pc;
                        let g = self.alloc(Obj::new(Some(proto), Kind::Generator(GenState::Done)));
                        let mut frame = self.frames.pop().expect("frame");
                        frame.kind = FrameKind::Generator(g, Resume::Iter);
                        frame.yield_pc = NO_YIELD;
                        let start = frame.base - 2;
                        let mut stack = Vec::with_capacity((self.stack.len() - start).max(16));
                        stack.extend(self.stack.drain(start..));
                        frame.base = 2;
                        let is_base = frame.is_base;
                        let state = GenState::Suspended(Box::new(SavedFrame {
                            frame: Some(frame),
                            stack,
                            handlers: Vec::new(),
                            started: false,
                            above: Vec::new(),
                            splits: Vec::new(),
                        }));
                        self.heap[g as usize].kind = if is_async {
                            Kind::AsyncGenerator(Box::new(AsyncGen {
                                state,
                                phase: AsyncPhase::Start,
                                queue: VecDeque::new(),
                            }))
                        } else {
                            Kind::Generator(state)
                        };
                        if is_base {
                            return Ok(Exit::Return(Slot::pack(Value::Obj(g))));
                        }
                        self.push(Value::Obj(g));
                        continue 'outer;
                    }
                    Op::Await => {
                        let v = self.pop();
                        let c = match self.frames[fi].kind {
                            FrameKind::Async(c) => c,
                            FrameKind::Generator(g, _) if self.is_async_generator(g) => {
                                // An async generator is always resumed from native code, so `run` returns here.
                                self.frames[fi].pc = pc;
                                let frame = self.frames.pop().expect("frame");
                                self.leave_generator(g, Some(frame));
                                let p = self.promise_resolve(v);
                                self.perform_then(p, Reaction::AwaitGen(g));
                                return Ok(Exit::Return(Slot::pack(Value::Undef)));
                            }
                            _ => {
                                throw!(self.syntax_error("await is only valid in async functions"))
                            }
                        };
                        let reuse = self.coroutines[c as usize].saved.take();
                        let (saved, is_base) = self.save_top_frame(pc, true, reuse);
                        self.coroutines[c as usize].saved = Some(saved);
                        self.await_value(v, c);
                        let result = match self.coroutines[c as usize].promise {
                            Some(p) => Value::Obj(p),
                            None => Value::Undef,
                        };
                        if is_base {
                            return Ok(Exit::Return(Slot::pack(result)));
                        }
                        self.push(result);
                        continue 'outer;
                    }
                    Op::Yield(after) | Op::YieldDrop(after) | Op::YieldStar(after) => {
                        let v = self.pop();
                        let FrameKind::Generator(g, resume) = self.frames[fi].kind else {
                            throw!(self.syntax_error("yield is only valid in generators"));
                        };
                        let pushes = !matches!(op, Op::YieldDrop(_));
                        if let Resume::Collect(arr) = resume {
                            if let Kind::Array(items) = &mut self.heap[arr as usize].kind {
                                if items.len() >= self.gc.max_array_len as usize {
                                    throw!(self.range_error("Invalid array length."));
                                }
                                items.push(Slot::pack(v));
                                self.heap.mark_contained(v);
                            }
                            if pushes {
                                self.stack.push(Slot::UNDEF);
                            }
                            pc = after as usize;
                            continue;
                        }
                        let at = pc - 1;
                        self.frames[fi].pc = after as usize;
                        self.frames[fi].yield_pc = at as u32;
                        if self.is_async_generator(g) {
                            // Answer the oldest request, then take the next queued one at once if there is one.
                            match self.async_generator_yielded(g, v) {
                                Some((REQ_NEXT, rv)) => {
                                    if pushes {
                                        self.push(rv);
                                    }
                                    pc = after as usize;
                                }
                                Some((REQ_RETURN, rv)) => {
                                    self.push(rv);
                                    pc = at + 1;
                                }
                                Some((_, rv)) => {
                                    if !matches!(op, Op::YieldStar(_)) {
                                        throw!(rv);
                                    }
                                    self.push(rv);
                                    pc = at + 2;
                                }
                                None => {
                                    let frame = self.frames.pop().expect("frame");
                                    self.leave_generator(g, Some(frame));
                                    return Ok(Exit::Yield(Slot::pack(v)));
                                }
                            }
                            continue;
                        }
                        let frame = self.frames.pop().expect("frame");
                        let is_base = frame.is_base;
                        self.leave_generator(g, Some(frame));
                        if is_base {
                            return Ok(Exit::Yield(Slot::pack(v)));
                        }
                        match resume {
                            Resume::Result => {
                                let r = self.iter_result(v, false);
                                self.push(r);
                            }
                            Resume::Delegate => {
                                self.push(v);
                                if let Some(f) = self.frames.last_mut() {
                                    f.pc += 1;
                                }
                            }
                            _ => self.push(v),
                        }
                        continue 'outer;
                    }

                    Op::Throw => {
                        let v = self.pop();
                        if_labels! {
                            if let Value::Lbl(_) = v {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, v) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        // Every `throw` is a new throw, located here.
                        self.thrown = None;
                        throw!(v);
                    }
                    Op::PushCatch(t) | Op::PushFinally(t) => {
                        let sp = (self.stack.len() - base) as u32;
                        self.handlers.push(Handler { pc: t, sp });
                    }
                    Op::PopTry => {
                        if self.handlers.len() > self.frames[fi].hbase as usize {
                            self.handlers.pop();
                        }
                    }

                    Op::GetIter(slot, ctx) => {
                        self.frames[fi].pc = pc;
                        let v = self.pop();
                        if let Some(r) = self.open_by_call(&v, slot, ctx) {
                            tri!(r);
                            self.entered = false;
                            continue 'outer;
                        }
                        let (it, next) = tri!(self.open_record(&v, ctx));
                        self.stack[base + slot as usize] = Slot::pack(it);
                        self.stack[base + slot as usize + 1] = Slot::pack(next);
                    }
                    Op::IterNext(slot, exit) => {
                        let it = self.stack[base + slot as usize];
                        if let Some(id) = it.obj() {
                            enum FastIter {
                                Array(Id, u32),
                                Gen,
                                Slow,
                            }
                            let fast = match &self.heap[id as usize].kind {
                                Kind::ArrayIter {
                                    target,
                                    pos,
                                    kind: IterKind::Values,
                                } if !self.heap.marking
                                    && self.stack[base + slot as usize + 1] == Slot::UNDEF =>
                                {
                                    FastIter::Array(*target, *pos)
                                }
                                Kind::Generator(GenState::Suspended(_)) => FastIter::Gen,
                                _ => FastIter::Slow,
                            };
                            match fast {
                                FastIter::Array(target, pos) => {
                                    let next_elem = {
                                        let o = &self.heap[target as usize];
                                        if o.flags & SPARSE == 0
                                            && let Kind::Array(items) = &o.kind
                                        {
                                            Some(items.get(pos as usize).copied())
                                        } else {
                                            None
                                        }
                                    };
                                    match next_elem {
                                        Some(Some(s)) if !s.is_uninit() => {
                                            if let Kind::ArrayIter { pos: p, .. } =
                                                &mut self.heap[id as usize].kind
                                            {
                                                *p = pos.saturating_add(1);
                                            }
                                            self.stack.push(s);
                                            continue;
                                        }
                                        Some(None) => {
                                            if let Kind::ArrayIter { pos: p, .. } =
                                                &mut self.heap[id as usize].kind
                                            {
                                                *p = u32::MAX;
                                            }
                                            self.stack[base + slot as usize] = Slot::UNDEF;
                                            pc = exit as usize;
                                            continue;
                                        }
                                        _ => {}
                                    }
                                }
                                FastIter::Gen => {
                                    self.frames[fi].pc = pc;
                                    if self.enter_generator(id, Resume::Iter, false) {
                                        self.stack.push(Slot::UNDEF);
                                    }
                                    continue 'outer;
                                }
                                FastIter::Slow => {}
                            }
                        }
                        self.frames[fi].pc = pc;
                        let next = self.stack[base + slot as usize + 1];
                        if self.steps_by_call(it, next) {
                            tri!(self.step_by_call(it, next, slot, Some(exit), false));
                            self.entered = false;
                            continue 'outer;
                        }
                        let it = it.get();
                        match step!(slot, self.iter_step_with(&it, next.get())) {
                            Some(v) => self.push(v),
                            None => {
                                self.stack[base + slot as usize] = Slot::UNDEF;
                                pc = exit as usize;
                            }
                        }
                    }
                    Op::DelegateCall(slot, flags, missing) => {
                        self.frames[fi].pc = pc;
                        let kind = flags & 3;
                        let received = self.stack.pop().unwrap_or_default();
                        let it = self.stack[base + slot as usize];
                        // The reference calls the delegated iterator's method each step, a native one for fifty: the
                        // record's `next` here, a `throw` or `return` where it is found (`sync_delegate_step`,
                        // `delegate_call`), and nothing when it is missing.
                        if kind == REQ_NEXT
                            && !self.calls_closure(&self.stack[base + slot as usize + 1].get())
                        {
                            self.spend(NATIVE_FUEL);
                        }
                        if flags & DELEGATE_ASYNC == 0 {
                            if kind == REQ_NEXT
                                && let Some(g) = self.suspended_generator(it)
                            {
                                if self.enter_generator(g, Resume::Delegate, false) {
                                    self.stack.push(received);
                                }
                                continue 'outer;
                            }
                            // Iterators the VM runs itself answer with a value and a done flag, not a result object.
                            if let Some(step) =
                                tri!(self.sync_delegate_step(it.get(), kind, received.get()))
                            {
                                // A generator resumed in a frame hands its answer over itself.
                                if std::mem::take(&mut self.entered) {
                                    continue 'outer;
                                }
                                match step {
                                    Some((v, done)) => {
                                        self.push(v);
                                        pc = match code.get(pc) {
                                            Some(Op::DelegateResult(exit, _)) if done => {
                                                *exit as usize
                                            }
                                            _ => delegate_continue(code, pc + 1),
                                        };
                                    }
                                    None => {
                                        self.stack.push(received);
                                        pc = missing as usize;
                                    }
                                }
                                continue;
                            }
                        }
                        let arg = (flags & DELEGATE_NO_ARG == 0).then(|| received.get());
                        let next = self.stack[base + slot as usize + 1].get();
                        let r = tri!(self.delegate_call(it.get(), kind, arg, next, missing));
                        // A method of the program's runs in a frame, which pushes its result itself.
                        if std::mem::take(&mut self.entered) {
                            continue 'outer;
                        }
                        match r {
                            Some(r) => self.push(r),
                            None => {
                                self.stack.push(received);
                                pc = missing as usize;
                            }
                        }
                    }
                    Op::DelegateResult(exit, kind) => {
                        let r = self.pop();
                        if let Some(entered) = self.delegate_result_by_call(&r, exit) {
                            self.frames[fi].pc = pc;
                            tri!(entered);
                            self.entered = false;
                            continue 'outer;
                        }
                        let (v, done) = tri!(self.iter_result_parts(&r, kind));
                        self.push(v);
                        pc = if done {
                            exit as usize
                        } else {
                            delegate_continue(code, pc)
                        };
                    }
                    Op::GetAsyncIter(slot, ctx) => {
                        self.frames[fi].pc = pc;
                        let v = self.pop();
                        let it = tri!(self.get_async_iterator(&v, ctx, slot));
                        // A method of the program's runs in a frame, which writes the record itself.
                        if std::mem::take(&mut self.entered) {
                            continue 'outer;
                        }
                        let next = tri!(self.record_next(&it));
                        self.stack[base + slot as usize] = Slot::pack(it);
                        self.stack[base + slot as usize + 1] = Slot::pack(next);
                    }
                    Op::AsyncClose(slot, skip) => {
                        self.frames[fi].pc = pc;
                        let it = std::mem::take(&mut self.stack[base + slot as usize]).get();
                        let r = tri!(self.async_close(it, skip));
                        if std::mem::take(&mut self.entered) {
                            continue 'outer;
                        }
                        match r {
                            Some(r) => self.push(r),
                            None => pc = skip as usize,
                        }
                    }
                    Op::CheckObject => {
                        let v = self.top();
                        if !matches!(v, Value::Obj(_)) {
                            throw!(self.type_error("Iterator return() result must be an object."));
                        }
                    }
                    Op::IterStep(slot) => {
                        self.frames[fi].pc = pc;
                        let it = self.stack[base + slot as usize];
                        if let Some(g) = self.suspended_generator(it) {
                            if self.enter_generator(g, Resume::Iter, false) {
                                self.stack.push(Slot::UNDEF);
                            }
                            continue 'outer;
                        }
                        let next = self.stack[base + slot as usize + 1];
                        if self.steps_by_call(it, next) {
                            tri!(self.step_by_call(it, next, slot, None, false));
                            self.entered = false;
                            continue 'outer;
                        }
                        let it = it.get();
                        match step!(
                            slot,
                            self.iter_step_with(&it, self.stack[base + slot as usize + 1].get())
                        ) {
                            Some(v) => self.push(v),
                            None => {
                                self.stack[base + slot as usize] = Slot::UNDEF;
                                self.push(Value::Undef);
                            }
                        }
                    }
                    Op::IterRest(slot) => {
                        self.frames[fi].pc = pc;
                        let it = self.stack[base + slot as usize];
                        if_labels! {
                            if it.is_lbl() {
                                if let Some(exit) = self.labeled_instruction_at(fi, func, resumable, pc - 1, Value::Undef) {
                                    return exit;
                                }
                                continue 'outer;
                            }
                        }
                        if let Some(g) = self.suspended_generator(it) {
                            let a = self.new_array(Vec::new());
                            self.push(a);
                            if self.enter_generator(
                                g,
                                Resume::Collect(a.as_obj().unwrap_or(0)),
                                false,
                            ) {
                                self.stack.push(Slot::UNDEF);
                            }
                            continue 'outer;
                        }
                        let next = self.stack[base + slot as usize + 1];
                        if self.steps_by_call(it, next) {
                            tri!(self.step_by_call(it, next, slot, None, true));
                            self.entered = false;
                            continue 'outer;
                        }
                        let it = it.get();
                        let mut items = Vec::new();
                        while let Some(v) = step!(
                            slot,
                            self.iter_step_with(&it, self.stack[base + slot as usize + 1].get())
                        ) {
                            items.push(v);
                        }
                        self.stack[base + slot as usize] = Slot::UNDEF;
                        let a = self.new_array(items);
                        self.push(a);
                    }
                    Op::IterClose(slot) | Op::IterCloseQuiet(slot) => {
                        self.frames[fi].pc = pc;
                        let it = std::mem::take(&mut self.stack[base + slot as usize]).get();
                        if let Some(r) =
                            self.close_by_call(&it, matches!(op, Op::IterCloseQuiet(_)))
                        {
                            tri!(r);
                            self.entered = false;
                            continue 'outer;
                        }
                        let cost = self.close_fuel(&it);
                        let r = self.iter_close(&it);
                        self.spend(cost);
                        if matches!(op, Op::IterClose(_)) || self.fatal.is_some() {
                            tri!(r);
                        }
                    }
                    Op::ForIn(slot) => {
                        let v = self.pop();
                        tri!(self.for_in_source(&v));
                        let keys = tri!(self.for_in_list(&v));
                        let proto = self.realm.iter_proto;
                        let id = self.alloc(Obj::new(
                            Some(proto),
                            Kind::ListIter {
                                items: keys.into(),
                                pos: 0,
                            },
                        ));
                        self.stack[base + slot as usize] = Slot::pack(Value::Obj(id));
                    }
                    Op::LocalStore(kind, x, y) => {
                        if !tri!(self.exec_local_op(pc, kind, x, y)) {
                            continue 'outer;
                        }
                    }
                }
            }
        }
    }

    /// Finishes the instruction at `at` that met the labeled operand `v` (`label_vm.rs`, `Vm::label_instruction`), out
    /// of the dispatch loop: `Some` when the run stops there. A jump back it took is a back-edge as any other: it counts
    /// toward the step budget, and a suspend may stop there.
    #[cfg(feature = "labels")]
    #[cold]
    #[inline(never)]
    fn labeled_instruction_at(
        &mut self,
        fi: usize,
        func: &FuncProto,
        resumable: bool,
        at: usize,
        v: Value,
    ) -> Option<Result<Exit, Value>> {
        let failed = match self.label_instruction(fi, at, v) {
            Ok(false) => return None,
            Ok(true) => match self.tick() {
                Ok(()) if self.suspend_wanted && resumable && !self.gc_point() => {
                    self.suspended = true;
                    return Some(Ok(Exit::Suspend));
                }
                Ok(()) => return None,
                Err(e) => (e, self.frames[fi].pc),
            },
            Err(e) => (e, at + 1),
        };
        let (e, pc) = failed;
        self.frames[fi].pc = pc;
        self.locate(&e, func, pc);
        self.handle_throw(e).err()
    }

    #[cold]
    #[inline(never)]
    fn get_elem_local_off_slow(
        &mut self,
        arr_s: Slot,
        idx_s: Slot,
        off: u8,
    ) -> Result<ElemOffRead, Value> {
        use crate::conversion::code;
        if arr_s.is_str() {
            self.atoms.clear_builder(arr_s.payload());
        }
        if idx_s.is_str() {
            self.atoms.clear_builder(idx_s.payload());
        }
        let o = arr_s.get();
        let k = if off == 0 {
            idx_s.get()
        } else if idx_s.is_num() {
            Value::Num(idx_s.f() + off as f64)
        } else {
            let iv = idx_s.get();
            if matches!(iv, Value::Obj(_)) && self.operand_calls(&iv) {
                return Ok(ElemOffRead::Conv {
                    code: code::GET_ELEM_OFF,
                    o,
                    k: iv,
                    off: off as u32,
                });
            }
            self.add(iv, Value::Num(off as f64))
                .map_err(|e| self.at_site(e, crate::bytecode::Site::Key))?
        };
        if matches!(k, Value::Obj(_)) && self.operand_calls(&k) {
            return Ok(ElemOffRead::Conv {
                code: code::GET_ELEM,
                o,
                k,
                off: 0,
            });
        }
        Ok(match self.op_read_elem(&o, &k)? {
            Read::Value(v) => ElemOffRead::Value(v),
            Read::Getter(g) => ElemOffRead::Getter(g, o),
        })
    }

    #[cold]
    #[inline(never)]
    fn set_elem_local_off_slow(
        &mut self,
        arr_s: Slot,
        idx_s: Slot,
        vs: Slot,
        off: u8,
    ) -> Result<ElemOffWrite, Value> {
        if arr_s.is_str() {
            self.atoms.clear_builder(arr_s.payload());
        }
        if idx_s.is_str() {
            self.atoms.clear_builder(idx_s.payload());
        }
        let o = arr_s.get();
        let v = vs.get();
        let mut k = if off == 0 {
            idx_s.get()
        } else if idx_s.is_num() {
            Value::Num(idx_s.f() + off as f64)
        } else {
            let iv = idx_s.get();
            if matches!(iv, Value::Obj(_)) && self.operand_calls(&iv) {
                return Ok(ElemOffWrite::Conv {
                    o,
                    k: iv,
                    v,
                    off: off as u32,
                });
            }
            self.add(iv, Value::Num(off as f64))?
        };
        if !o.is_nullish() && matches!(k, Value::Obj(_)) && self.operand_calls(&k) {
            return Ok(ElemOffWrite::Conv { o, k, v, off: 0 });
        }
        if self.write_checked(&o) || !matches!(k, Value::Num(_) | Value::Str(_) | Value::Sym(_)) {
            k = self.write_key(&o, &k)?;
            self.reads.fault = None;
        }
        if v.may_hold_obj() && o.may_hold_obj() {
            let a = self.key_of(&k)?;
            self.check_assignment_at(&o, a, &v)?;
        }
        if let Some(s) = self.op_write_elem(&o, &k, v)? {
            return Ok(ElemOffWrite::Setter(s, o, v));
        }
        Ok(ElemOffWrite::Done)
    }

    #[cold]
    #[inline(never)]
    fn prep_elem_local_off_slow(
        &mut self,
        arr_s: Slot,
        idx_s: Slot,
        off: u8,
    ) -> Result<ElemOffPrep, Value> {
        if arr_s.is_str() {
            self.atoms.clear_builder(arr_s.payload());
        }
        if idx_s.is_str() {
            self.atoms.clear_builder(idx_s.payload());
        }
        let o = arr_s.get();
        let k = if off == 0 {
            let k = idx_s.get();
            if !o.is_nullish() && matches!(k, Value::Obj(_)) && self.operand_calls(&k) {
                return Ok(ElemOffPrep::Conv { o, k, off: 0 });
            }
            k
        } else if idx_s.is_num() {
            Value::Num(idx_s.f() + off as f64)
        } else {
            let iv = idx_s.get();
            if matches!(iv, Value::Obj(_)) && self.operand_calls(&iv) {
                return Ok(ElemOffPrep::Conv {
                    o,
                    k: iv,
                    off: off as u32,
                });
            }
            self.add(iv, Value::Num(off as f64))?
        };
        if !o.is_nullish() && matches!(k, Value::Obj(_)) && self.operand_calls(&k) {
            return Ok(ElemOffPrep::Conv { o, k, off: 0 });
        }
        let key = if self.write_checked(&o)
            || !matches!(k, Value::Num(_) | Value::Str(_) | Value::Sym(_))
        {
            let key = self.write_key(&o, &k)?;
            self.reads.fault = None;
            key
        } else {
            k
        };
        Ok(ElemOffPrep::Ready(o, key))
    }

    #[cold]
    #[inline(never)]
    fn set_elem_drop_slow(&mut self, os: Slot, ks: Slot, vs: Slot) -> Result<ElemOffWrite, Value> {
        let o = os.get();
        let k = ks.get();
        let v = vs.get();
        if matches!(k, Value::Obj(_)) && self.operand_calls(&k) {
            return Ok(ElemOffWrite::Conv { o, k, v, off: 0 });
        }
        if v.may_hold_obj() && o.may_hold_obj() {
            let a = self.key_of(&k)?;
            self.check_assignment_at(&o, a, &v)?;
        }
        if let Some(s) = self.op_write_elem(&o, &k, v)? {
            return Ok(ElemOffWrite::Setter(s, o, v));
        }
        Ok(ElemOffWrite::Done)
    }

    fn protos_global_name(&self, g: u32) -> String {
        self.global_names
            .get(g as usize)
            .map(|a| self.atoms.text(*a).to_owned())
            .unwrap_or_default()
    }

    #[inline(never)]
    fn tdz_error(&mut self, name: Atom) -> Value {
        let n = self.atoms.text(name).to_owned();
        // A derived constructor's `this` before `super()` (see `classes.rs`).
        if n == "this" {
            return self.this_before_super();
        }
        self.reference_error(&format!("Cannot access '{n}' before initialization."))
    }

    #[cold]
    #[inline(never)]
    fn arith_imm_slow(&mut self, op: Arith, k: i32) -> Result<bool, Value> {
        let a = self.stack.pop().unwrap_or_default();
        match self.arith_slow(op, a, Slot((k as f64).to_bits()))? {
            Some(v) => {
                self.push(v);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    #[cold]
    #[inline(never)]
    fn linear3_slow(&mut self, op_code: u8, va: Slot, vb: Slot, vc: Slot) -> Result<bool, Value> {
        for s in [va, vb, vc] {
            if s.is_str() {
                self.atoms.clear_builder(s.payload());
            }
        }
        let (a, b, c) = (va.get(), vb.get(), vc.get());
        if self.operand_calls(&a) || self.operand_calls(&b) || self.operand_calls(&c) {
            self.convert_op(op_code, a, b, c, 0, 0)?;
            return Ok(false);
        }
        let r = self.op_slow(op_code, a, b, c, Value::Undef, 0, 0)?;
        self.push(r);
        Ok(true)
    }

    #[cold]
    #[inline(never)]
    fn dot2_slow(&mut self, va: Slot, vb: Slot, vc: Slot, vd: Slot) -> Result<bool, Value> {
        for s in [va, vb, vc, vd] {
            if s.is_str() {
                self.atoms.clear_builder(s.payload());
            }
        }
        let (a, b, c, d) = (va.get(), vb.get(), vc.get(), vd.get());
        if self.operand_calls(&a)
            || self.operand_calls(&b)
            || self.operand_calls(&c)
            || self.operand_calls(&d)
        {
            self.convert_op4(crate::conversion::code::DOT2, a, b, c, d, 0, 0)?;
            return Ok(false);
        }
        let r = self.op_slow(crate::conversion::code::DOT2, a, b, c, d, 0, 0)?;
        self.push(r);
        Ok(true)
    }

    /// Runs `f` (typically lazy built-in initialization) while preserving every pre-existing
    /// `global_map` entry with GC barriers, so sibling built-ins never overwrite custom globals.
    pub(crate) fn preserving_global_map(&mut self, f: impl FnOnce(&mut Vm)) {
        let saved: Vec<(Atom, Value)> = self.global_map.iter().map(|(&k, &v)| (k, v)).collect();
        f(self);
        for (k, v) in saved {
            self.gc_shade_atom(k);
            if self.heap.marking {
                self.gc_shade_value(v);
            }
            self.global_map.insert(k, v);
        }
    }

    pub(crate) fn is_global_resolved(&self, key: Atom) -> bool {
        self.global_names.contains(&key)
            || self
                .resolved_globals
                .as_deref()
                .is_some_and(|s| s.contains(&key))
    }

    pub(crate) fn mark_global_resolved(&mut self, key: Atom) {
        self.gc_shade_atom(key);
        self.resolved_globals.get_or_insert_default().insert(key);
    }

    /// Returns a unique, ABA-safe numeric identity for live object `id`, or `None` if `id` is
    /// already freed or doomed in the current GC cycle.
    pub(crate) fn object_id(&self, id: Id) -> Option<u64> {
        if self.gc_is_doomed(Value::Obj(id)) {
            return None;
        }
        let mut slot = self.object_ids.borrow_mut();
        let ids = slot.get_or_insert_with(|| Box::new(crate::live_session::ObjIds::default()));
        Some(ids.get_or_assign(id))
    }

    /// Whether `drain_jobs` has queued microtasks, settled host inbox results, unlaunched host
    /// calls, or ready async tasks. Checked by `LiveSession::enter` so empty frames skip
    /// `drain_jobs` and avoid a duplicate `gc_point()` step before `gc_live_exit()`.
    #[inline]
    pub(crate) fn has_pending_work(&self) -> bool {
        !self.jobs.is_empty()
            || !self.inbox.is_empty()
            || !self.host.queued.is_empty()
            || self.host.tasks.has_ready()
    }

    /// Drains ready microtask jobs and already-settled host inbox results (and launches any queued
    /// async host calls) without requiring `self.outcome` to be set. Used by `LiveSession::enter`.
    pub(crate) fn drain_jobs(&mut self) {
        loop {
            if self.fatal.is_some() {
                return;
            }
            if self.suspend_wanted && !self.gc_point() {
                return;
            }
            if self.host.tasks.has_ready() {
                let span = self.host_span();
                let ready = self.host.tasks.poll_ready();
                self.end_host_span(span);
                for (p, s) in ready {
                    self.host.settled(p);
                    if let crate::host::Settlement::Interrupted = s {
                        crate::host::interrupt(self);
                    }
                    self.inbox.push_back((p, s));
                }
            }
            if let Some(job) = self.jobs.pop_front() {
                if self.tick().is_err() {
                    return;
                }
                self.handover();
                if self.fatal.is_some() {
                    return;
                }
                let _ = self.run_job(job);
                continue;
            }
            if let Some((p, outcome)) = self.inbox.pop_front() {
                if self.check_time().is_err() {
                    return;
                }
                if self.slice.is_some() {
                    self.slice_restart();
                }
                crate::host::settle(self, p, outcome);
                continue;
            }
            if !self.host.queued.is_empty() {
                if self.heap_meter.is_some() {
                    self.heap_point(0);
                    if self.fatal.is_some() {
                        return;
                    }
                }
                crate::host::launch(self);
                if self.host.tasks.has_ready() || !self.jobs.is_empty() || !self.inbox.is_empty() {
                    continue;
                }
            }
            return;
        }
    }

    /// Out-of-line body for `Op::LocalStore(kind, x, y)` so 3-register arithmetic and direct
    /// destination-register element loads add minimal code and zero register pressure to `Vm::run_frames`.
    /// Keep `#[cold]` so LLVM preserves `Vm::run_frames`'s hot register allocation and block layout.
    #[cold]
    #[inline(never)]
    fn exec_local_op(&mut self, pc: usize, kind: u8, x: u32, y: u32) -> Result<bool, Value> {
        let fi = self.frames.len() - 1;
        let base = self.frames[fi].base;
        let dst = x as u8;
        if kind < crate::bytecode::LOCAL_OP_GET_ELEM {
            let va = self.stack[base + (x >> 16) as usize];
            let vb = self.stack[base + y as usize];
            if va.is_num() && vb.is_num() {
                let (a, b) = (va.f(), vb.f());
                let r = match kind {
                    crate::bytecode::LOCAL_OP_ADD => a + b,
                    crate::bytecode::LOCAL_OP_SUB => a - b,
                    crate::bytecode::LOCAL_OP_MUL => a * b,
                    _ => a / b,
                };
                self.stack[base + dst as usize] = Slot::num(r);
                return Ok(true);
            }
            let op = match kind {
                crate::bytecode::LOCAL_OP_ADD => Arith::Add,
                crate::bytecode::LOCAL_OP_SUB => Arith::Sub,
                crate::bytecode::LOCAL_OP_MUL => Arith::Mul,
                _ => Arith::Div,
            };
            self.frames[fi].pc = pc;
            return match self.arith_local3_slow(va, vb, dst, op)? {
                Some(v) => {
                    self.stack[base + dst as usize] = Slot::pack(v);
                    Ok(true)
                }
                None => Ok(false),
            };
        }
        if kind > crate::bytecode::LOCAL_OP_GET_ELEM {
            let s = self.stack[base + (x >> 16) as usize];
            let kf = f64::from(y as i32);
            if s.is_num() {
                let a = s.f();
                let r = match kind {
                    crate::bytecode::LOCAL_OP_ADD_I => a + kf,
                    crate::bytecode::LOCAL_OP_SUB_I => a - kf,
                    crate::bytecode::LOCAL_OP_SUB_IMM => kf - a,
                    crate::bytecode::LOCAL_OP_MUL_I => a * kf,
                    _ => a / kf,
                };
                self.stack[base + dst as usize] = Slot::num(r);
                return Ok(true);
            }
            let k = Slot::finite(kf);
            let (va, vb, op) = match kind {
                crate::bytecode::LOCAL_OP_ADD_I => (s, k, Arith::Add),
                crate::bytecode::LOCAL_OP_SUB_I => (s, k, Arith::Sub),
                crate::bytecode::LOCAL_OP_SUB_IMM => (k, s, Arith::Sub),
                crate::bytecode::LOCAL_OP_MUL_I => (s, k, Arith::Mul),
                _ => (s, k, Arith::Div),
            };
            self.frames[fi].pc = pc;
            return match self.arith_local3_slow(va, vb, dst, op)? {
                Some(v) => {
                    self.stack[base + dst as usize] = Slot::pack(v);
                    Ok(true)
                }
                None => Ok(false),
            };
        }
        let arr_s = self.stack[base + (x >> 16) as usize];
        let idx_s = self.stack[base + (y & 0xffff) as usize];
        let off = (y >> 16) as u8;
        if let Some(id) = arr_s.obj()
            && idx_s.is_num()
        {
            let n = if off == 0 {
                idx_s.f()
            } else {
                idx_s.f() + off as f64
            };
            if let Some(i) = fast_index(n) {
                match &self.heap[id as usize].kind {
                    Kind::Bytes(b)
                        if matches!(
                            b.elem,
                            crate::builtins::bytes::Elem::U8
                                | crate::builtins::bytes::Elem::U8C
                                | crate::builtins::bytes::Elem::F32
                        ) =>
                    {
                        let v = if i < b.len {
                            let buf = crate::builtins::bytes::storage(self, b.store);
                            if b.elem == crate::builtins::bytes::Elem::F32 {
                                buf.get(b.start..)
                                    .and_then(|tail| tail.as_chunks::<4>().0.get(i))
                                    .map_or(Slot::UNDEF, |&raw| {
                                        Slot::num(f32::from_le_bytes(raw) as f64)
                                    })
                            } else {
                                b.start
                                    .checked_add(i)
                                    .and_then(|at| buf.get(at))
                                    .map_or(Slot::UNDEF, |&byte| Slot::finite(byte as f64))
                            }
                        } else {
                            Slot::UNDEF
                        };
                        self.stack[base + dst as usize] = v;
                        return Ok(true);
                    }
                    Kind::Bytes(b) if b.elem.has_elements() && !b.elem.is_big() => {
                        let v = b.num(self, i).map_or(Slot::UNDEF, Slot::num);
                        self.stack[base + dst as usize] = v;
                        return Ok(true);
                    }
                    Kind::Array(items) => {
                        if let Some(&s) = items.get(i)
                            && !s.is_uninit()
                        {
                            self.stack[base + dst as usize] = s;
                            return Ok(true);
                        }
                    }
                    _ => {}
                }
            }
        }
        self.frames[fi].pc = pc;
        match self.get_elem_local_to_slow(arr_s, idx_s, dst, off)? {
            Some(v) => {
                self.stack[base + dst as usize] = Slot::pack(v);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Cold slow path for `ArithLocal3`.
    #[cold]
    #[inline(never)]
    fn arith_local3_slow(
        &mut self,
        va: Slot,
        vb: Slot,
        dst: u8,
        op: Arith,
    ) -> Result<Option<Value>, Value> {
        if va.is_str() {
            self.atoms.clear_builder(va.payload());
        }
        if vb.is_str() {
            self.atoms.clear_builder(vb.payload());
        }
        let ac = crate::conversion::arith_code(op);
        self.slow_op(code::ARITH_LOCAL, va.get(), vb.get(), dst as u32, ac)
    }

    /// Cold slow path for `GetElemLocalTo(dst, arr, idx, off)`.
    #[cold]
    #[inline(never)]
    fn get_elem_local_to_slow(
        &mut self,
        arr_s: Slot,
        idx_s: Slot,
        dst: u8,
        off: u8,
    ) -> Result<Option<Value>, Value> {
        if arr_s.is_str() {
            self.atoms.clear_builder(arr_s.payload());
        }
        if idx_s.is_str() {
            self.atoms.clear_builder(idx_s.payload());
        }
        let o = arr_s.get();
        let k_raw = idx_s.get();
        if matches!(k_raw, Value::Obj(_)) && self.operand_calls(&k_raw) {
            self.convert_op(
                code::GET_ELEM_LOCAL,
                o,
                k_raw,
                Value::Undef,
                dst as u32,
                off as u32,
            )?;
            return Ok(None);
        }
        let k = if off == 0 {
            k_raw
        } else {
            self.add(k_raw, Value::Num(off as f64))
                .map_err(|e| self.at_site(e, crate::bytecode::Site::Key))?
        };
        match self.op_read_elem(&o, &k)? {
            Read::Value(v) => Ok(Some(v)),
            Read::Getter(g) => {
                self.convert_getter_local(g, o, dst)?;
                Ok(None)
            }
        }
    }

    // ---------- driver ----------

    /// Runs queued jobs and delivers host results until the program has an outcome.
    pub fn drive(&mut self) -> Result<(), Value> {
        loop {
            if self.outcome.is_some() {
                return Ok(());
            }
            if self.suspended {
                return Ok(());
            }
            if (self.suspend_wanted && !self.gc_point()) || self.host.shared.requested() {
                self.suspended = true;
                return Ok(());
            }
            if self.fatal.is_some() {
                return Err(Value::Undef);
            }
            if let Some(job) = self.jobs.pop_front() {
                self.tick()?;
                self.handover();
                self.run_job(job)?;
                continue;
            }
            if let Some((p, outcome)) = self.inbox.pop_front() {
                self.check_time()?;
                // Nothing else could run: the program awaited this call, and a new stretch starts with its outcome.
                if self.slice.is_some() {
                    self.slice_restart();
                }
                crate::host::settle(self, p, outcome);
                continue;
            }
            // Nothing left to run: the reference's driver stops, starting the host calls queued so far.
            if !self.host.queued.is_empty() {
                if self.heap_meter.is_some() {
                    self.heap_wait();
                }
                self.handover();
                continue;
            }
            if self.host.waiting() {
                if self.slice.is_some() {
                    self.slice_pause();
                }
                return Ok(());
            }
            let e = self.make_error(
                self.realm.error_proto,
                "The program is waiting on a promise that can never settle: nothing else is running, so nothing can resolve it.",
            );
            self.outcome = Some(Err(e));
            return Ok(());
        }
    }
}

impl Vm {
    /// Non-numeric slow path for fused arithmetic opcodes, kept out of `run_frames` to avoid
    /// bloating the dispatch loop.
    #[cold]
    #[inline(never)]
    fn arith_slow(&mut self, op: Arith, a: Slot, b: Slot) -> Result<Option<Value>, Value> {
        if_labels! {
            if a.is_lbl() || b.is_lbl() {
                let ac = crate::conversion::arith_code(op);
                return self.slow_op(crate::conversion::code::ARITH, a.get(), b.get(), ac, 0);
            }
        }
        let va = a.get();
        let vb = b.get();
        if matches!(op, Arith::StrictEq | Arith::StrictNe) {
            let eq = self.strict_eq(&va, &vb);
            return Ok(Some(Value::Bool(eq == matches!(op, Arith::StrictEq))));
        }
        if let Value::Str(id) = va {
            self.atoms.clear_builder(id);
        }
        if let Value::Str(id) = vb {
            self.atoms.clear_builder(id);
        }
        if op == Arith::Add && !matches!((&va, &vb), (Value::Obj(_), _) | (_, Value::Obj(_))) {
            return self.add(va, vb).map(Some);
        }
        let ac = crate::conversion::arith_code(op);
        self.slow_op(crate::conversion::code::ARITH, va, vb, ac, 0)
    }
}

#[inline(always)]
fn arith_num(op: Arith, x: f64, y: f64) -> Slot {
    match op {
        Arith::Add => Slot::num(x + y),
        Arith::Sub => Slot::num(x - y),
        Arith::Mul => Slot::num(x * y),
        Arith::Div => Slot::num(x / y),
        Arith::Mod => Slot::num(js_rem(x, y)),
        Arith::Lt => Slot::bool(x < y),
        Arith::Le => Slot::bool(x <= y),
        Arith::Gt => Slot::bool(x > y),
        Arith::Ge => Slot::bool(x >= y),
        Arith::StrictEq => Slot::bool(x == y),
        Arith::StrictNe => Slot::bool(x != y),
    }
}

#[inline(always)]
fn compare(op: Arith, x: f64, y: f64) -> bool {
    match op {
        Arith::Lt => x < y,
        Arith::Le => x <= y,
        Arith::Gt => x > y,
        Arith::Ge => x >= y,
        Arith::StrictEq => x == y,
        Arith::StrictNe => x != y,
        _ => false,
    }
}

/// Non-negative 31-bit integer index fast path (`cvttsd2si` + `cvtsi2sd` + `ucomisd` on x86-64,
/// avoiding `llvm.fptoui.sat.i64.f64` and unsigned `u64 -> f64` conversion); indices `>= 2^31`
/// fall through to the slow path.
#[inline(always)]
fn fast_index(x: f64) -> Option<usize> {
    if (0.0..2_147_483_648.0).contains(&x) {
        let i = x as i32;
        if i as f64 == x {
            return Some(i as usize);
        }
    }
    None
}

#[inline]
fn to_i32(x: f64) -> i32 {
    crate::value::to_int32(x)
}

#[inline]
pub fn js_rem(x: f64, y: f64) -> f64 {
    // Fast non-negative 32-bit integer path: avoids 64-bit `idiv` and uses bitmasking for power-of-two divisors.
    let (ai, bi) = (x as i32, y as i32);
    if ai >= 0 && bi > 0 && ai as f64 == x && bi as f64 == y {
        if ai == 0 {
            // Preserves -0.0 when x is -0.0 and +0.0 when x is +0.0.
            return x;
        }
        let (au, bu) = (ai as u32, bi as u32);
        let r = if bu.is_power_of_two() {
            au & (bu - 1)
        } else {
            au % bu
        };
        return r as f64;
    }
    js_rem_slow(x, y)
}

#[cold]
#[inline(never)]
fn js_rem_slow(x: f64, y: f64) -> f64 {
    const EXACT: u64 = 1 << 53;
    // Integers below 2^53 convert exactly both ways (NaN converts to 0 and fails the check), and their remainder is
    // the integer one.
    let (a, b) = (x as i64, y as i64);
    if a as f64 == x
        && b as f64 == y
        && b != 0
        && a.unsigned_abs() < EXACT
        && b.unsigned_abs() < EXACT
    {
        let r = (a % b) as f64;
        return if r == 0.0 && x.is_sign_negative() {
            -0.0
        } else {
            r
        };
    }
    if y == 0.0 || x.is_infinite() || x.is_nan() || y.is_nan() {
        return f64::NAN;
    }
    if y.is_infinite() {
        return x;
    }
    x % y
}

/// `**` and `Math.pow` as JavaScriptCore computes them: square roots for ±0.5, square-and-multiply for small
/// non-negative integer exponents, and libm otherwise, so results match the reference to the last bit.
pub fn js_pow(x: f64, y: f64) -> f64 {
    if y.is_nan() || ((x == 1.0 || x == -1.0) && y.is_infinite()) {
        return f64::NAN;
    }
    let abs = x.abs();
    if y == 0.5 {
        return if abs == 0.0 {
            0.0
        } else if abs == f64::INFINITY {
            f64::INFINITY
        } else {
            x.sqrt()
        };
    }
    if y == -0.5 {
        return if abs == 0.0 {
            f64::INFINITY
        } else if abs == f64::INFINITY {
            0.0
        } else {
            1.0 / x.sqrt()
        };
    }
    if y.fract() == 0.0 && (0.0..=1000.0).contains(&y) {
        let (mut n, mut result, mut base) = (y as u32, 1.0, x);
        while n != 0 {
            if n & 1 == 1 {
                result *= base;
            }
            base *= base;
            n >>= 1;
        }
        return result;
    }
    x.powf(y)
}

/// Where a `yield*` goes on once its iterator answered a `throw` or `return` request without finishing: the jump at
/// `at` back to the `YieldStar`, taken here without the back-edge a backward jump costs, as the reference's `yield*`
/// yields the answer straight away. Any other instruction is where it goes on.
#[inline]
pub(crate) fn delegate_continue(code: &[Op], at: usize) -> usize {
    match code.get(at) {
        Some(Op::Jump(t)) if matches!(code.get(*t as usize), Some(Op::YieldStar(_))) => *t as usize,
        _ => at,
    }
}

#[cfg(test)]
mod layout {
    /// The dispatch loop pushes and pops `Vm::stack` on nearly every instruction. On arm64 the pointer and length are
    /// loaded and stored as a pair, whose offset must be at most 504 bytes; past that each access takes an extra
    /// instruction, about 7% on a numeric loop. A field added to `Vm` (or grown) may move it there: box it instead.
    #[test]
    fn stack_is_near() {
        let at = std::mem::offset_of!(super::Vm, stack);
        assert!(
            at + std::mem::size_of::<Vec<crate::value::Slot>>() <= 512,
            "Vm::stack is at offset {at}; keep it within 488"
        );
    }

    /// Every heap object holds a `Kind`, so a variant with a payload over 24 bytes makes each object larger: box it
    /// instead.
    #[test]
    fn kind_is_small() {
        assert_eq!(std::mem::size_of::<crate::object::Kind>(), 32);
    }

    #[test]
    fn op_is_small() {
        assert_eq!(std::mem::size_of::<crate::bytecode::Op>(), 12);
    }

    #[test]
    fn obj_is_one_cache_line() {
        assert_eq!(std::mem::size_of::<crate::object::Props>(), 16);
        assert_eq!(std::mem::size_of::<crate::shape::ShapeSlot>(), 4);
        assert!(std::mem::size_of::<super::Reaction>() <= 24);
        assert!(std::mem::size_of::<super::Job>() <= 48);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<crate::object::Obj>(), 64);
            assert_eq!(std::mem::size_of::<crate::strings::StrBuf>(), 24);
            assert!(std::mem::size_of::<crate::object::PromiseData>() <= 32);
        }
        #[cfg(target_pointer_width = "32")]
        assert!(std::mem::size_of::<crate::strings::StrBuf>() <= 16);
    }
}

#[cfg(test)]
mod js_rem_tests {
    #[test]
    fn js_rem_fast_matches_slow() {
        let vals = [
            0.0,
            -0.0,
            1.0,
            -1.0,
            2.0,
            -2.0,
            3.0,
            -3.0,
            4.0,
            -4.0,
            7.0,
            -7.0,
            8.0,
            -8.0,
            1000003.0,
            -1000003.0,
            (1u32 << 30) as f64,
            -((1u32 << 30) as f64),
            i32::MAX as f64,
            i32::MIN as f64,
            i32::MAX as f64 + 1.0,
            i32::MIN as f64 - 1.0,
            0.5,
            -0.5,
            3.5,
            -3.5,
            4.5,
            -4.5,
            1e-300,
            -1e-300,
            9_007_199_254_740_991.0,
            -9_007_199_254_740_991.0,
            9_007_199_254_740_992.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
        ];
        for &x in &vals {
            for &y in &vals {
                let fast = super::js_rem(x, y);
                let slow = super::js_rem_slow(x, y);
                if slow.is_nan() {
                    assert!(fast.is_nan(), "expected NaN for {x} % {y}, got {fast}");
                } else {
                    assert_eq!(
                        fast.to_bits(),
                        slow.to_bits(),
                        "mismatch for {x} % {y}: fast={fast:?}, slow={slow:?}"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod fast_index_tests {
    use super::fast_index;

    #[test]
    fn fast_index_boundaries() {
        assert_eq!(fast_index(-0.0), Some(0));
        assert_eq!(fast_index(0.0), Some(0));
        assert_eq!(fast_index(1.0), Some(1));
        assert_eq!(fast_index(42.0), Some(42));
        assert_eq!(fast_index(2_147_483_646.0), Some(2_147_483_646));
        assert_eq!(fast_index(2_147_483_647.0), Some(2_147_483_647));

        for x in [
            -1.0,
            -0.5,
            -2_147_483_648.0,
            0.5,
            1.5,
            f64::from_bits(1),
            f64::from_bits(0x8000_0000_0000_0001),
            2_147_483_647.5,
            f64::from_bits(2_147_483_648.0f64.to_bits() - 1),
            2_147_483_648.0,
            2_147_483_649.0,
            4_294_967_294.0,
            4_294_967_295.0,
            4_294_967_296.0,
            9_007_199_254_740_991.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            assert_eq!(fast_index(x), None, "expected None for {x:?}");
        }
    }
}

#[cfg(test)]
mod string_ic_tests {
    #[cfg(feature = "compiler")]
    use std::sync::atomic::Ordering::Relaxed;

    use crate::Limits;
    use crate::bytecode::Op;
    use crate::host::RunHost;
    use std::sync::Arc;

    #[cfg(feature = "compiler")]
    use crate::object::{Closure, FastMath, Kind, Obj};
    use crate::strings::Strings;
    #[cfg(feature = "compiler")]
    use crate::value::{Slot, Value};

    #[cfg(feature = "compiler")]
    #[test]
    fn string_proto_char_code_at_uses_fast_math_and_method_ic() {
        let mut vm = super::Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        let sp = vm.realm.string_proto;
        let key = vm.atoms.intern("charCodeAt");
        let proto = &vm.heap[sp as usize];
        assert!(matches!(proto.kind, Kind::Ordinary));
        assert!(vm.ic_plain(proto, key));
        let expected_slot = proto
            .props
            .find(key, &vm.shapes)
            .expect("charCodeAt on String.prototype");
        let Value::Obj(fn_id) = proto
            .props
            .get_at(expected_slot, &vm.shapes)
            .unwrap()
            .value()
        else {
            panic!("charCodeAt must be a function object");
        };
        let Kind::Native { f, fast, .. } = vm.heap[fn_id as usize].kind else {
            panic!("charCodeAt must be Kind::Native");
        };
        assert!(fast == FastMath::StrCharCodeAt);
        assert!(crate::builtins::string::fast_math_of(f) == FastMath::StrCharCodeAt);

        let compiled = crate::run::compile_module(
            "return 'abc'.charCodeAt(1);",
            "string_ic.js",
            false,
            0,
            1024,
        )
        .expect("compile failed");
        let mut run_vm = super::Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        run_vm.setup();
        let entry_idx = run_vm.load_module(&compiled).expect("load_module");
        let entry = run_vm.protos[entry_idx].clone();
        let ic_slot = entry
            .code
            .iter()
            .find_map(|op| match *op {
                Op::GetMethod(_, slot) => Some(slot as usize),
                _ => None,
            })
            .expect("Op::GetMethod emitted for 'abc'.charCodeAt(1)");
        assert_eq!(entry.meta.ic_len, 1);
        assert!(!entry.ic.is_init());
        assert_eq!(entry.ic.heap_bytes(), 0);
        let main = Value::Obj(run_vm.alloc(Obj::new(
            Some(run_vm.realm.function_proto),
            Kind::Closure(Box::new(Closure {
                proto: entry.clone(),
                upvals: run_vm.no_upvals.clone(),
                this: Slot::UNDEF,
                home: Slot::UNDEF,
                fields: Slot::UNDEF,
            })),
        )));
        let out = run_vm.call(&main, Value::Undef, &[]).expect("call");
        assert!(matches!(out, Value::Num(n) if n == 98.0));
        let slots = entry.ic.get().expect("IC initialized on first call");
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[ic_slot].load(Relaxed) as usize, expected_slot);
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn proto_meta_shared_across_vms_compact_ic_and_no_upvals_reuse() {
        let src = r#"
            function pureMath(a, b) {
                let acc = 0;
                for (let i = 0; i < b; i++) {
                    acc = acc + a + i;
                }
                return acc;
            }
            function propOps(o, s) {
                const x = o.x;
                const y = (0, o).y;
                o.z = x + y;
                return o.z + s.charCodeAt(0);
            }
            function makeZeroCapture() {
                return (n) => n * 2;
            }
            function makeWithCapture(k) {
                return (n) => n + k;
            }
            return { pureMath, propOps, makeZeroCapture, makeWithCapture };
        "#;

        let compiled =
            crate::run::compile_module(src, "shared_meta.js", false, 0, 1 << 20).expect("compile");
        let psbc = compiled.to_bytes();
        let decoded = crate::CompiledModule::from_bytes(&psbc).expect("from_bytes");
        assert_eq!(decoded.to_bytes(), psbc);
        assert_eq!(
            crate::snapshot::bytecode_hash(compiled.parts().0),
            crate::snapshot::bytecode_hash(decoded.parts().0),
        );

        // CompiledModule template protos carry zero per-VM IC allocations (both source & .psbc).
        for m in [&compiled, &decoded] {
            for proto in &m.parts().0.protos {
                assert!(!proto.ic.is_init());
                assert_eq!(proto.ic.heap_bytes(), 0);
            }
        }

        // Load the same CompiledModule into two independent VMs and verify ProtoMeta, CoW
        // Arc<[Op]> code sharing, and lazy zero-allocation IC before first call.
        let mut vm_a = super::Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        vm_a.setup();
        let entry_a = vm_a.load_module(&decoded).expect("load vm_a");

        let mut vm_b = super::Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        vm_b.setup();
        let entry_b = vm_b.load_module(&decoded).expect("load vm_b");

        let mod_protos = &decoded.parts().0.protos;
        assert_eq!(vm_a.protos.len() - entry_a, mod_protos.len());
        assert_eq!(vm_b.protos.len() - entry_b, mod_protos.len());

        let mut saw_pure_math = false;
        let mut prop_ops_idx = None;
        for (i, mod_p) in mod_protos.iter().enumerate() {
            let pa = &vm_a.protos[entry_a + i];
            let pb = &vm_b.protos[entry_b + i];
            assert!(Arc::ptr_eq(&mod_p.meta, &pa.meta));
            assert!(Arc::ptr_eq(&pa.meta, &pb.meta));
            // Lazy IC: zero heap bytes allocated until a function executes a property op.
            assert!(!pa.ic.is_init());
            assert!(!pb.ic.is_init());
            assert_eq!(pa.ic.heap_bytes(), 0);
            assert_eq!(pb.ic.heap_bytes(), 0);

            let prop_ops = pa
                .code
                .iter()
                .filter(|op| {
                    matches!(
                        op,
                        Op::GetProp(_, _)
                            | Op::GetPropLocal(_, _)
                            | Op::SetProp(_, _)
                            | Op::GetMethod(_, _)
                    )
                })
                .count();
            assert_eq!(pa.meta.ic_len as usize, prop_ops);
            assert!(pa.meta.ic_len as usize <= pa.code.len());

            match vm_a.atoms.text(pa.name) {
                "pureMath" => {
                    saw_pure_math = true;
                    assert_eq!(pa.meta.ic_len, 0);
                    // Unrebased bytecode shares the exact `Arc<[Op]>` across module and VMs.
                    assert!(Arc::ptr_eq(&mod_p.code, &pa.code));
                    assert!(Arc::ptr_eq(&pa.code, &pb.code));
                }
                "propOps" => {
                    prop_ops_idx = Some(i);
                    assert!(pa.meta.ic_len >= 4);
                    assert!((pa.meta.ic_len as usize) < pa.code.len());
                }
                _ => {}
            }
        }
        let prop_ops_idx = prop_ops_idx.expect("propOps proto");
        assert!(saw_pure_math);

        // Native proto uses zero-length lazy IC and shared empty ProtoMeta.
        assert!(!vm_a.native_proto.ic.is_init());
        assert_eq!(vm_a.native_proto.ic.heap_bytes(), 0);
        assert!(Arc::ptr_eq(
            &vm_a.native_proto.meta,
            &vm_b.native_proto.meta
        ));

        // Execute module entry in vm_a and verify compact IC hints & no_upvals Arc sharing.
        let main = Value::Obj(vm_a.alloc(Obj::new(
            Some(vm_a.realm.function_proto),
            Kind::Closure(Box::new(Closure {
                proto: vm_a.protos[entry_a].clone(),
                upvals: vm_a.no_upvals.clone(),
                this: Slot::UNDEF,
                home: Slot::UNDEF,
                fields: Slot::UNDEF,
            })),
        )));
        let exports = vm_a.call(&main, Value::Undef, &[]).expect("run entry");
        let Value::Obj(exports_id) = exports else {
            panic!("expected exports object");
        };

        // 0-capture closures created by make_closure reuse vm.no_upvals.
        let k_zero = vm_a.atoms.intern("makeZeroCapture");
        let make_zero = vm_a.get_obj(exports_id, k_zero);
        let c1 = vm_a.call(&make_zero, Value::Undef, &[]).expect("c1");
        let c2 = vm_a.call(&make_zero, Value::Undef, &[]).expect("c2");
        let (Value::Obj(id1), Value::Obj(id2)) = (c1, c2) else {
            panic!("expected closure objects");
        };
        let Kind::Closure(cl1) = &vm_a.heap[id1 as usize].kind else {
            panic!("expected Closure");
        };
        let Kind::Closure(cl2) = &vm_a.heap[id2 as usize].kind else {
            panic!("expected Closure");
        };
        assert!(Arc::ptr_eq(&cl1.upvals, &vm_a.no_upvals));
        assert!(Arc::ptr_eq(&cl1.upvals, &cl2.upvals));

        // Capturing closure allocates its own non-empty upvals slice.
        let k_cap = vm_a.atoms.intern("makeWithCapture");
        let make_cap = vm_a.get_obj(exports_id, k_cap);
        let c3 = vm_a
            .call(&make_cap, Value::Undef, &[Value::Num(5.0)])
            .expect("c3");
        let Value::Obj(id3) = c3 else {
            panic!("expected closure object");
        };
        let Kind::Closure(cl3) = &vm_a.heap[id3 as usize].kind else {
            panic!("expected Closure");
        };
        assert_eq!(cl3.upvals.len(), 1);
        assert!(!Arc::ptr_eq(&cl3.upvals, &vm_a.no_upvals));

        // Property operations populate dense IC hints and return exact results.
        let k_prop = vm_a.atoms.intern("propOps");
        let prop_fn = vm_a.get_obj(exports_id, k_prop);
        let obj_id = vm_a.alloc(Obj::new(Some(vm_a.realm.object_proto), Kind::Ordinary));
        let kx = vm_a.atoms.intern("x");
        let ky = vm_a.atoms.intern("y");
        let kz = vm_a.atoms.intern("z");
        vm_a.set_obj(obj_id, kx, Value::Num(10.0)).expect("set x");
        vm_a.set_obj(obj_id, ky, Value::Num(20.0)).expect("set y");
        vm_a.set_obj(obj_id, kz, Value::Num(0.0)).expect("set z");
        let s = vm_a.string_val("A".into());
        let res = vm_a
            .call(&prop_fn, Value::Undef, &[Value::Obj(obj_id), s])
            .expect("propOps");
        assert!(matches!(res, Value::Num(n) if n == 95.0));
        // First call lazily allocated propOps's IC in vm_a while vm_b's uncalled copy stays 0 B.
        let prop_a = &vm_a.protos[entry_a + prop_ops_idx];
        let prop_b = &vm_b.protos[entry_b + prop_ops_idx];
        assert!(prop_a.ic.is_init());
        assert_eq!(
            prop_a.ic.heap_bytes(),
            prop_a.meta.ic_len as usize * std::mem::size_of::<std::sync::atomic::AtomicU32>()
        );
        assert!(!prop_b.ic.is_init());
        assert_eq!(prop_b.ic.heap_bytes(), 0);
        // Second call exercises warmed dense IC slots.
        let res2 = vm_a
            .call(&prop_fn, Value::Undef, &[Value::Obj(obj_id), s])
            .expect("propOps 2");
        assert!(matches!(res2, Value::Num(n) if n == 95.0));
        assert!(std::mem::size_of::<crate::bytecode::FuncProto>() <= 72);
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn psbc_and_snapshot_round_trip_preserves_meta_and_ic() {
        let src = r#"
            function compute(obj) {
                obj.total = obj.a + obj.b;
                return obj.total;
            }
            function failCall(x) {
                return x();
            }
            return { compute, failCall };
        "#;
        let compiled = crate::Runtime::make()
            .compile_module(src, "rt_mod.js")
            .expect("compile_module");
        let psbc = compiled.to_bytes();
        let decoded = crate::CompiledModule::from_bytes(&psbc).expect("from_bytes");

        let make_rt = || {
            let m = decoded.clone();
            crate::Runtime::make().globals(move |_| {
                let m = m.clone();
                vec![(
                    "loadMod",
                    crate::HostValue::Function(crate::HostFunction::direct(move |ctx, _| {
                        ctx.eval_compiled(&m)
                    })),
                )]
            })
        };

        let rt1 = make_rt();
        let (mut s1, init) = rt1.session(
            r#"
            const m = loadMod();
            return {
                compute: (o) => m.compute(o),
                failCall: (x) => m.failCall(x),
                src: () => m.compute.toString(),
            };
            "#,
            &crate::ProgramOptions::new(),
        );
        init.json().expect("init");
        assert_eq!(
            s1.call(
                "compute",
                &[crate::Data::from(
                    serde_json::json!({ "a": 17, "b": 25, "total": 0 })
                )]
            )
            .json()
            .expect("compute"),
            serde_json::json!(42)
        );

        // Verify callee/pos metadata survives .psbc decode for diagnostics.
        let err = s1
            .call("failCall", &[crate::Data::from(serde_json::json!(1))])
            .result
            .expect_err("expected TypeError");
        assert!(err.message_lossy().contains("x is not a function"));
        assert!(err.message_lossy().contains("rt_mod.js"));

        // Save/restore session snapshot across a fresh Runtime.
        let snap = s1.save().expect("save");
        let snap_bytes = crate::to_bytes(&snap);
        let restored_snap = crate::from_bytes(&snap_bytes).expect("from_bytes");
        let rt2 = make_rt();
        let mut s2 = rt2.restore_session(&restored_snap).expect("restore");
        assert_eq!(
            s2.call(
                "compute",
                &[crate::Data::from(
                    serde_json::json!({ "a": 3, "b": 4, "total": 0 })
                )]
            )
            .json()
            .expect("compute after restore"),
            serde_json::json!(7)
        );
        assert!(
            s2.call("src", &[])
                .json()
                .expect("src")
                .as_str()
                .unwrap_or("")
                .contains("obj.total = obj.a + obj.b")
        );
    }

    #[test]
    fn assign_ic_slots_saturates_get_prop_local_and_keeps_slot_in_bounds() {
        let mut code = Vec::with_capacity(65_541);
        for i in 0..65_538u32 {
            code.push(Op::GetPropLocal(i % 1024, 7));
        }
        code.push(Op::GetProp(8, 0));
        code.push(Op::SetProp(9, 0));
        code.push(Op::GetMethod(10, 0));

        let ic_len = crate::bytecode::assign_ic_slots(&mut code);
        assert_eq!(ic_len, 65_539);
        for (i, &op) in code[..65_538].iter().enumerate() {
            let Op::GetPropLocal(packed, atom) = op else {
                panic!("expected GetPropLocal");
            };
            assert_eq!(atom, 7);
            assert_eq!(packed & 0xffff, (i as u32) % 1024);
            let slot = packed >> 16;
            assert_eq!(slot, (i as u32).min(u16::MAX as u32));
            assert!(slot < ic_len);
        }
        assert_eq!(code[65_538], Op::GetProp(8, 65_536));
        assert_eq!(code[65_539], Op::SetProp(9, 65_537));
        assert_eq!(code[65_540], Op::GetMethod(10, 65_538));
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn shape_id_ic_hit_miss_and_invalidation() {
        let src = r#"
            function sumAndBump(o) {
                const total = o.x + o.y;
                o.x = total;
                return o.x;
            }
            const a = { x: 10, y: 20 };
            const b = { x: 3, y: 4 };
            const r1 = sumAndBump(a);
            const r2 = sumAndBump(b);

            // Different property order -> different ShapeId -> IC miss updates cleanly.
            const c = { y: 100, x: 5 };
            const r3 = sumAndBump(c);

            // Delete transitions Shaped -> Dict; IC invalidates and rebinds cleanly.
            delete a.y;
            a.y = 7;
            const r4 = sumAndBump(a);

            // Non-writable property via Object.defineProperty -> write must throw TypeError.
            const ro = { x: 1, y: 2 };
            Object.defineProperty(ro, "x", { writable: false });
            let threwReadOnly = false;
            try {
                sumAndBump(ro);
            } catch (e) {
                threwReadOnly = e instanceof TypeError;
            }

            // Getter/setter via Object.defineProperty -> IC bails to accessor slow path.
            let backing = 50;
            const acc = { y: 5 };
            Object.defineProperty(acc, "x", {
                get() { return backing; },
                set(v) { backing = v * 2; },
                enumerable: true,
                configurable: true,
            });
            const r5 = sumAndBump(acc);

            // Single-property Inline1 object read/write + missing prop -> NaN.
            const one = { x: 41 };
            one.x = one.x + 1;

            return [r1, r2, r3, r4, threwReadOnly, r5, backing, one.x];
        "#;
        let out = crate::Runtime::make().execute(src).json().expect("run");
        assert_eq!(out, serde_json::json!([30, 7, 105, 37, true, 110, 110, 42]));
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn cow_builtin_prototype_first_write_via_ic_write_persists() {
        // Direct first write to a built-in prototype in a fresh VM (`Base::Shared` image holds
        // `Props::Dict`, which `own_base` clones into `Props::Shared` on the first mutable index).
        let out = crate::Runtime::make()
            .execute(r#"Error.prototype.message = "changed"; return Error.prototype.message;"#)
            .json()
            .expect("first write to Error.prototype.message");
        assert_eq!(out, serde_json::json!("changed"));

        // Also test via a looped function so `Op::SetProp` hits `ic_write` on both the initial
        // CoW transition and subsequent warmed writes.
        let out2 = crate::Runtime::make()
            .execute(
                r#"
                function setMsg(p, v) {
                    p.message = v;
                    return p.message;
                }
                const first = setMsg(Error.prototype, "changed");
                const second = setMsg(Error.prototype, "again");
                return [first, second, Error.prototype.message];
                "#,
            )
            .json()
            .expect("looped write to Error.prototype.message");
        assert_eq!(out2, serde_json::json!(["changed", "again", "again"]));
    }

    #[test]
    fn vm_boot_shares_static_native_proto_upvals_code_and_char_strs() {
        let vm_a = super::Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        let vm_b = super::Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        assert!(Arc::ptr_eq(&vm_a.native_proto, &vm_b.native_proto));
        assert!(Arc::ptr_eq(&vm_a.no_upvals, &vm_b.no_upvals));
        assert!(Arc::ptr_eq(&vm_a.code, &vm_b.code));
        assert!(matches!(vm_a.char_strs, std::borrow::Cow::Borrowed(_)));
        assert!(matches!(vm_b.char_strs, std::borrow::Cow::Borrowed(_)));
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn live_session_reclaims_saturated_shapes_on_gc_and_trim_idle() {
        let rt = crate::Runtime::make();
        let mut session = rt
            .live_session("undefined;", &crate::ProgramOptions::new())
            .expect("live session");

        // Create the retained 2-property object BEFORE saturating root transitions so it genuinely
        // holds a `Props::Shaped2` hidden class that must survive reclamation.
        let r_live = session
            .enter(|ctx| {
                let kept = ctx
                    .eval_module(
                        r#"
                        const kept = { keepA: 10, keepB: 20 };
                        for (let i = 0; i < 600; i++) {
                            const o = {};
                            o["k_" + i] = i;
                            o["v_" + i] = i * 2;
                        }
                        return kept;
                        "#,
                        "saturate_shapes.js",
                    )
                    .expect("saturate");
                ctx.root(kept).expect("root kept")
            })
            .expect("enter saturate");

        let has_shaped_kept = |vm: &super::Vm| {
            vm.heap.owned_objs().any(|o| {
                matches!(
                    o.props,
                    crate::object::Props::Shaped2 { shape, .. }
                        if vm.shapes.slot(shape, 0).is_some_and(|(k, _)| vm.atoms.text(k) == "keepA")
                            && vm.shapes.slot(shape, 1).is_some_and(|(k, _)| vm.atoms.text(k) == "keepB")
                )
            })
        };
        assert!(
            has_shaped_kept(session.vm()),
            "kept object must be Shaped2 before reclamation"
        );

        session.collect_garbage();
        assert!(
            has_shaped_kept(session.vm()),
            "kept object must stay Shaped2 after reclamation"
        );
        assert_eq!(
            session.vm().shapes.heap_bytes(),
            session.vm().shapes.recompute_heap_bytes()
        );
        assert!(
            session.vm().shapes.live_count() <= 8,
            "expected dead ephemeral shapes to be reclaimed, got {}",
            session.vm().shapes.live_count()
        );

        // Kept object stays intact and newly created shapes work again after reclamation.
        let vals = session
            .enter(|ctx| {
                let obj = ctx.get_root(r_live).expect("kept root");
                let a = ctx.get(obj, "keepA").expect("keepA").as_f64();
                let b = ctx.get(obj, "keepB").expect("keepB").as_f64();
                let fresh = ctx
                    .eval_module(
                        "const x = { fresh1: 1, fresh2: 2, fresh3: 3 }; return x.fresh1 + x.fresh2 + x.fresh3;",
                        "after_reclaim.js",
                    )
                    .expect("after reclaim")
                    .as_f64();
                (a, b, fresh)
            })
            .expect("enter verify");
        assert_eq!(vals, (Some(10.0), Some(20.0), Some(6.0)));

        session.unroot(&[r_live]);
        session.trim_idle();
        assert_eq!(
            session.vm().shapes.heap_bytes(),
            session.vm().shapes.recompute_heap_bytes()
        );
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn fast_math_array_map_set_parity_and_bailouts() {
        let src = r#"
            // Array.isArray
            const isArr = [
                Array.isArray([]),
                Array.isArray([1, 2]),
                Array.isArray({}),
                Array.isArray("abc"),
                Array.isArray(42),
                Array.isArray(null),
                Array.isArray(undefined),
                Array.isArray(),
            ];

            // Array.prototype.push / pop fast paths (primitives) & slow paths (objects, multi-arg,
            // holes, frozen, sealed, non-extensible, empty pop).
            const a = [];
            const l1 = a.push(1);
            const l2 = a.push("hi");
            const l3 = a.push(true);
            const obj = { x: 9 };
            const l4 = a.push(obj);
            const l5 = a.push(10, 20);
            const p1 = a.pop();
            const p2 = a.pop();
            const p3 = a.pop();
            const p4 = a.pop();
            const p5 = a.pop();
            const p6 = a.pop();
            const pEmpty = a.pop();

            // Hole pop yields undefined.
            const holey = new Array(2);
            holey[0] = 1;
            const holePop = holey.pop();

            // Frozen / non-extensible bailout throws TypeError.
            const frozen = Object.freeze([1, 2]);
            let frozenPushThrew = false;
            try { frozen.push(3); } catch (e) { frozenPushThrew = e instanceof TypeError; }
            let frozenPopThrew = false;
            try { frozen.pop(); } catch (e) { frozenPopThrew = e instanceof TypeError; }

            // Map.prototype.get / has & Set.prototype.has (numbers, -0/+0, NaN, strings, objects, missing).
            const m = new Map();
            const kObj = { id: 1 };
            m.set(0, "zero");
            m.set(NaN, "nan");
            m.set("hello", 77);
            m.set(kObj, "obj");
            m.set(undefined, "undef");
            const mapRes = [
                m.get(-0),
                m.get(NaN),
                m.get("hello"),
                m.get(kObj),
                m.get(undefined),
                m.get(),
                m.get("missing"),
                m.has(-0),
                m.has(NaN),
                m.has("hello"),
                m.has(kObj),
                m.has("missing"),
                m.has(),
            ];
            let mapRecvThrew = false;
            try { Map.prototype.get.call({}, "a"); } catch (e) { mapRecvThrew = e instanceof TypeError; }

            const s = new Set([0, NaN, "alpha", kObj, null]);
            const setRes = [
                s.has(-0),
                s.has(NaN),
                s.has("alpha"),
                s.has(kObj),
                s.has(null),
                s.has("beta"),
                s.has(),
            ];
            let setRecvThrew = false;
            try { Set.prototype.has.call({}, "a"); } catch (e) { setRecvThrew = e instanceof TypeError; }

            return {
                isArr,
                lens: [l1, l2, l3, l4, l5],
                pops: [p1, p2, p3 === obj, p4, p5, p6, pEmpty === undefined, holePop === undefined],
                frozenPushThrew,
                frozenPopThrew,
                mapRes,
                mapRecvThrew,
                setRes,
                setRecvThrew,
            };
        "#;
        let out = crate::Runtime::make()
            .execute(src)
            .json()
            .expect("fast_math");
        assert_eq!(
            out,
            serde_json::json!({
                "isArr": [true, true, false, false, false, false, false, false],
                "lens": [1, 2, 3, 4, 6],
                "pops": [20, 10, true, true, "hi", 1, true, true],
                "frozenPushThrew": true,
                "frozenPopThrew": true,
                "mapRes": ["zero", "nan", 77, "obj", "undef", "undef", null, true, true, true, true, false, true],
                "mapRecvThrew": true,
                "setRes": [true, true, true, true, true, false, false],
                "setRecvThrew": true,
            })
        );

        // Verify fast_math_of restores all 6 new tags accurately (used on snapshot restore).
        let vm = super::Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        let check_tag = |holder: crate::value::Id, name: &str, expected: FastMath| {
            let key = vm.atoms.lookup(name).expect("key");
            let Value::Obj(fn_id) = vm.heap[holder as usize]
                .props
                .get(key, &vm.shapes)
                .expect("method")
            else {
                panic!("expected native fn");
            };
            let Kind::Native { f, fast, .. } = vm.heap[fn_id as usize].kind else {
                panic!("expected Kind::Native");
            };
            assert!(fast == expected);
            assert!(crate::builtins::fast_math_of(f) == expected);
        };
        let array_ctor = match vm.global_map.get(&vm.atoms.lookup("Array").expect("Array")) {
            Some(&Value::Obj(id)) => id,
            _ => panic!("expected Array ctor"),
        };
        check_tag(array_ctor, "isArray", FastMath::ArrayIsArray);
        check_tag(vm.realm.array_proto, "push", FastMath::ArrayPush);
        check_tag(vm.realm.array_proto, "pop", FastMath::ArrayPop);
        check_tag(vm.realm.map_proto, "get", FastMath::MapGet);
        check_tag(vm.realm.map_proto, "has", FastMath::MapHas);
        check_tag(vm.realm.set_proto, "has", FastMath::SetHas);
    }
}
