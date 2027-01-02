//! Native frames: built-ins that call back into the program, run by the dispatch loop like bytecode.
//!
//! A built-in that calls a callback (`Array.prototype.map`), a conversion method or a promise handler does not call it
//! from Rust. It checks its arguments, then pushes a native frame (`Vm::enter_native`) holding its state in the frame's
//! slots, as a bytecode frame holds its locals: the callback, the index, the accumulator. The dispatch loop runs the
//! built-in's step function whenever the frame is on top, instead of code. A step either asks for a call, whose frame the
//! loop pushes above it as a call from bytecode, or finishes with the built-in's result, which the caller receives as
//! a native's. When the called frame returns, the step function runs again with its value; when it throws past a
//! handler the step pushed, with what it threw.
//!
//! No Rust frame waits on a callback, so a native frame parks for a host call's wait, suspends and snapshots like any
//! other: a snapshot saves its slots with the stack and its step function by `NativeOp`.

use crate::bytecode::{FuncProto, Op};

/// Where a native frame continues, as its `pc`: with the value a call returned, with what a call threw (the `pc` of
/// the handlers it pushes), or from the start.
pub const RETURNED: usize = 0;
pub const THREW: usize = 1;
pub const START: usize = 2;
/// With the completion value of a generator it resumed (`Vm::native_resume`).
pub const FINISHED: usize = 3;
use crate::accessors::Got;
use crate::value::{Slot, Value};
use crate::vm::{Res, Vm};

/// The step function a native frame runs, saved by its number in snapshots.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u16)]
pub enum NativeOp {
    /// The callback methods of arrays that visit each index (`forEach`, `map`, `filter`, `some`, `every`, the find
    /// methods): see `builtins::array::each_step`.
    ArrayEach,
    /// `reduce` and `reduceRight`.
    ArrayReduce,
    /// A sort with a comparator.
    SortWith,
    /// `Array.from` over an iterable.
    ArrayFromIterable,
    /// `new Map(iterable)` and `new Set(iterable)`.
    FillCollection,
    /// A promise handler, a `finally` cleanup, a thenable job, an executor or a `Promise.try` callback.
    Settle,
    /// A callback called on a list of arguments fixed when it starts (see `enter_call_list`).
    CallList,
    /// `Map.prototype.forEach` and `Set.prototype.forEach`.
    MapForEach,
    /// `Array.prototype.flatMap`.
    FlatMap,
    /// `Array.from` over an array-like value, with a mapper.
    ArrayFromLike,
    /// `Array.prototype.toLocaleString`.
    ToLocaleString,
    /// `Object.groupBy` and `Map.groupBy`.
    GroupBy,
    /// `replace` and `replaceAll` with a callback.
    ReplaceWith,
    /// `forEach`, `some`, `every`, `find`, `toArray` and `reduce` of `Iterator.prototype`.
    IterConsume,
    /// `JSON.parse` with a reviver.
    Revive,
    /// `Function.prototype.call` and `apply`.
    Invoke,
    /// The steps of a family of built-ins, by the frame's sub-op, each in the family's own file: `Uint8Array` and
    /// arrays (`builtins::bytes::family_step`), iterators (`builtins::iterator::family_step`), collections
    /// (`builtins::sets::family_step`), and other callbacks: JSON, crossings, strings, web
    /// (`builtins::object::family_step`). A family numbers its own steps and keeps each number once a snapshot may
    /// hold it. Push one with `Vm::enter_native_sub`.
    Arrays,
    Iterators,
    Collections,
    Callbacks,
    /// Iteration in bytecode over an iterator the VM does not step itself, by sub-op (see `iteration.rs`).
    Iteration,
    /// A conversion that calls the program, by sub-op (see `conversion.rs`).
    Convert,
    /// A built-in's frame in a run with labels on: the step it runs and the labels for its result are the run's
    /// entry `sub` (see `label_vm.rs`).
    #[cfg(feature = "labels")]
    Labeled,
    /// Stops the frame below at its entry for a suspend (`sub == 0`, see `Vm::push_closure_frame_out`), or parks a
    /// cooperative `Returned::Block` host call on the driving thread (`sub != 0`, see `host::block_step`). Never
    /// appears in a snapshot, so it has no code in `OPS`.
    EntryPause,
}

#[cfg(feature = "labels")]
const OPS: [NativeOp; 23] = [
    NativeOp::ArrayEach,
    NativeOp::ArrayReduce,
    NativeOp::SortWith,
    NativeOp::ArrayFromIterable,
    NativeOp::FillCollection,
    NativeOp::Settle,
    NativeOp::CallList,
    NativeOp::MapForEach,
    NativeOp::FlatMap,
    NativeOp::ArrayFromLike,
    NativeOp::ToLocaleString,
    NativeOp::GroupBy,
    NativeOp::ReplaceWith,
    NativeOp::IterConsume,
    NativeOp::Revive,
    NativeOp::Invoke,
    NativeOp::Arrays,
    NativeOp::Iterators,
    NativeOp::Collections,
    NativeOp::Callbacks,
    NativeOp::Iteration,
    NativeOp::Convert,
    NativeOp::Labeled,
];

#[cfg(not(feature = "labels"))]
const OPS: [NativeOp; 22] = [
    NativeOp::ArrayEach,
    NativeOp::ArrayReduce,
    NativeOp::SortWith,
    NativeOp::ArrayFromIterable,
    NativeOp::FillCollection,
    NativeOp::Settle,
    NativeOp::CallList,
    NativeOp::MapForEach,
    NativeOp::FlatMap,
    NativeOp::ArrayFromLike,
    NativeOp::ToLocaleString,
    NativeOp::GroupBy,
    NativeOp::ReplaceWith,
    NativeOp::IterConsume,
    NativeOp::Revive,
    NativeOp::Invoke,
    NativeOp::Arrays,
    NativeOp::Iterators,
    NativeOp::Collections,
    NativeOp::Callbacks,
    NativeOp::Iteration,
    NativeOp::Convert,
];

impl NativeOp {
    pub fn code(self) -> u16 {
        self as u16
    }

    pub fn from_code(code: u16) -> Option<Self> {
        OPS.get(code as usize).copied()
    }
}

/// What a native frame continues with.
pub enum Input {
    /// It was just pushed.
    Start,
    /// The call it asked for returned this.
    Returned(Slot),
    /// The call it asked for threw this, which a handler it pushed (`catching`) caught.
    Threw(Value),
    /// The generator it resumed finished with this.
    Finished(Slot),
}

/// What a step asks of the loop.
pub enum Step {
    /// Call the callee pushed above the frame's slots, with its receiver and this many arguments (see `call`).
    Call(usize),
    /// The frame of the call was pushed already.
    Pushed,
    /// Pop the frame, and stop a resumable run there (`NativeOp::EntryPause`).
    Pause,
    /// Finished without a result for the caller, whose frame the step has updated (see `iteration.rs`).
    DoneEmpty,
    /// `Call`, as native code calls: a native costs no fifty.
    CallUncounted(usize),
    /// `Call`, as the reference enters a promise handler (`enterSettlingCall`): a plain function's frame and a
    /// promise's resolve function for nothing, anything else as bytecode calls it.
    CallSettling(usize),
    /// The built-in's result: the frame is popped and its caller receives this.
    Done(Value),
}

/// The code of every native frame, which never runs: one instruction for each place it continues from.
pub fn proto() -> FuncProto {
    FuncProto {
        ic: crate::bytecode::Ic::default(),
        code: std::sync::Arc::from(vec![Op::Nop; 4]),
        meta: crate::bytecode::ProtoMeta::empty(),
        name: 0,
        nparams: 0,
        nlocals: 0,
        source_tag: crate::bytecode::PROGRAM_SOURCE_TAG,
        is_async: false,
        is_generator: false,
        is_arrow: false,
        is_program: false,
        class: 0,
        home: false,
        needs_extra: false,
    }
}

/// Process-wide shared native frame prototype (`0` per-VM heap allocations).
pub(crate) fn shared_proto() -> std::sync::Arc<FuncProto> {
    static PROTO: std::sync::OnceLock<std::sync::Arc<FuncProto>> = std::sync::OnceLock::new();
    std::sync::Arc::clone(PROTO.get_or_init(|| std::sync::Arc::new(proto())))
}

/// Process-wide shared empty upvalue slice (`0` per-VM heap allocations).
pub(crate) fn empty_upvals() -> std::sync::Arc<[u32]> {
    static EMPTY: std::sync::OnceLock<std::sync::Arc<[u32]>> = std::sync::OnceLock::new();
    std::sync::Arc::clone(EMPTY.get_or_init(|| std::sync::Arc::from([])))
}

/// Process-wide shared empty source string (`0` per-VM heap allocations).
pub(crate) fn empty_code() -> std::sync::Arc<str> {
    static EMPTY: std::sync::OnceLock<std::sync::Arc<str>> = std::sync::OnceLock::new();
    std::sync::Arc::clone(EMPTY.get_or_init(|| std::sync::Arc::from("")))
}

pub fn step(vm: &mut Vm, op: NativeOp, sub: u16, base: usize, input: Input) -> Result<Step, Value> {
    let frame = Frame(base);
    match op {
        NativeOp::ArrayEach => crate::builtins::array::each_step(vm, frame, input),
        NativeOp::ArrayReduce => crate::builtins::array::reduce_step(vm, frame, input),
        NativeOp::SortWith => crate::builtins::array::sort_step(vm, frame, input),
        NativeOp::ArrayFromIterable => {
            for_of_step::<crate::builtins::array::ArrayFromIterable>(vm, frame, input)
        }
        NativeOp::FillCollection => {
            for_of_step::<crate::builtins::collections::FillCollection>(vm, frame, input)
        }
        NativeOp::Settle => crate::promise::settle_step(vm, frame, input),
        NativeOp::CallList => call_list_step(vm, frame, input),
        NativeOp::MapForEach => crate::builtins::collections::map_for_each_step(vm, frame, input),
        NativeOp::FlatMap => crate::builtins::array::flat_map_step(vm, frame, input),
        NativeOp::ArrayFromLike => crate::builtins::array::from_like_step(vm, frame, input),
        NativeOp::ToLocaleString => crate::builtins::array::to_locale_string_step(vm, frame, input),
        NativeOp::GroupBy => for_of_step::<crate::builtins::sets::GroupBy>(vm, frame, input),
        NativeOp::ReplaceWith => crate::builtins::string::replace_with_step(vm, frame, input),
        NativeOp::IterConsume => {
            for_of_step::<crate::builtins::iterator::Consume>(vm, frame, input)
        }
        NativeOp::Revive => crate::builtins::object::revive_step(vm, frame, input),
        NativeOp::Invoke => crate::builtins::object::invoke_step(vm, frame, input),
        NativeOp::Arrays => crate::builtins::bytes::family_step(vm, sub, frame, input),
        NativeOp::Iterators => crate::builtins::iterator::family_step(vm, sub, frame, input),
        NativeOp::Collections => crate::builtins::sets::family_step(vm, sub, frame, input),
        NativeOp::Callbacks => crate::builtins::object::family_step(vm, sub, frame, input),
        NativeOp::Iteration => crate::iteration::step(vm, sub, frame, input),
        NativeOp::Convert => crate::conversion::step(vm, sub, frame, input),
        NativeOp::EntryPause if sub == 0 => Ok(Step::Pause),
        NativeOp::EntryPause => crate::host::block_step(vm, sub),
        // The dispatch loop runs the op a labeled frame wraps in its place (`Vm::native_op`, `label_vm.rs`).
        #[cfg(feature = "labels")]
        NativeOp::Labeled => Err(vm.label_unsupported("A built-in's frame")),
    }
}

/// A native frame's slots, by index: what the built-in passed to `enter_native`, then anything it keeps.
#[derive(Clone, Copy)]
pub struct Frame(usize);

impl Frame {
    #[inline]
    pub fn get(self, vm: &Vm, k: usize) -> Value {
        vm.stack[self.0 + k].get()
    }

    /// Where the frame's slots start on the stack.
    #[inline(always)]
    pub fn base(self) -> usize {
        self.0
    }

    #[inline(always)]
    pub fn slot(self, vm: &Vm, k: usize) -> Slot {
        vm.stack[self.0 + k]
    }

    #[inline(always)]
    pub fn set_slot(self, vm: &mut Vm, k: usize, s: Slot) {
        vm.stack[self.0 + k] = s;
    }

    /// A slot holding an index or a count.
    #[inline(always)]
    pub fn index(self, vm: &Vm, k: usize) -> usize {
        vm.stack[self.0 + k].f() as usize
    }

    #[inline(always)]
    pub fn set_index(self, vm: &mut Vm, k: usize, i: usize) {
        vm.stack[self.0 + k] = Slot::index(i);
    }

    /// The built-in the frame runs for (or what a frame no built-in made keeps there).
    #[inline(always)]
    pub fn callee(self, vm: &Vm) -> Slot {
        vm.stack[self.0 - 2]
    }

    /// The receiver the built-in was called on.
    #[inline(always)]
    pub fn this_slot(self, vm: &Vm) -> Slot {
        vm.stack[self.0 - 1]
    }

    /// Calls `f` with `this` and `args`, as a call instruction would; the frame's next step receives the result.
    #[inline(always)]
    pub fn call_slots<const N: usize>(
        self,
        vm: &mut Vm,
        f: Slot,
        this: Slot,
        args: [Slot; N],
    ) -> Result<Step, Value> {
        vm.stack.extend_from_slice(&[f, this]);
        vm.stack.extend_from_slice(&args);
        vm.native_call(N)
    }

    /// `call_slots` with another kind of call (`Step::CallUncounted`, `Step::CallSettling`).
    pub fn call_slots_as<const N: usize>(
        self,
        vm: &mut Vm,
        f: Slot,
        this: Slot,
        args: [Slot; N],
        mode: fn(usize) -> Step,
    ) -> Result<Step, Value> {
        vm.stack.extend_from_slice(&[f, this]);
        vm.stack.extend_from_slice(&args);
        Ok(mode(N))
    }

    /// `call_slots`, with what the call throws coming back to this frame as `Input::Threw`.
    pub fn catching<const N: usize>(
        self,
        vm: &mut Vm,
        f: Slot,
        this: Slot,
        args: [Slot; N],
    ) -> Result<Step, Value> {
        let sp = (vm.stack.len() - self.0) as u32;
        vm.handlers_mut().push(crate::vm::Handler {
            pc: THREW as u32,
            sp,
        });
        self.call_slots(vm, f, this, args)
    }

    /// A call of `f` with any number of arguments, of the kind `mode` asks for, with what it throws coming back to this
    /// frame as `Input::Threw`.
    pub fn catching_list(
        self,
        vm: &mut Vm,
        f: Slot,
        this: Slot,
        args: &[Slot],
        mode: fn(usize) -> Step,
    ) -> Step {
        let sp = (vm.stack.len() - self.0) as u32;
        vm.handlers_mut().push(crate::vm::Handler {
            pc: THREW as u32,
            sp,
        });
        vm.stack.extend_from_slice(&[f, this]);
        vm.stack.extend_from_slice(args);
        mode(args.len())
    }

    #[inline(always)]
    pub fn set(self, vm: &mut Vm, k: usize, v: Value) {
        vm.stack[self.0 + k] = Slot::pack(v);
    }
}

/// A built-in that iterates a value as the reference's prelude does with `for...of` (see `fuel::for_of`): opened as
/// the reference opens it, stepped one value at a time, closed when the built-in stops early or its body throws.
/// Its frame's first `FOR_OF_SLOTS` slots are the loop's; its own follow.
pub trait ForOf {
    /// One value from the iterator.
    fn item(vm: &mut Vm, fr: Frame, x: Value) -> Result<Flow, Value>;
    /// The result of the call `item` or `returned` asked for with `Flow::Call`.
    fn returned(_vm: &mut Vm, _fr: Frame, _r: Slot) -> Result<Flow, Value> {
        Ok(Flow::Next)
    }
    /// The built-in's result once the iterator is done.
    fn finish(vm: &mut Vm, fr: Frame) -> Res;
    /// The body stopped the loop (`Flow::Stop`) and the iterator closed.
    fn stopped(_vm: &mut Vm) {}
    /// What the frame does once the iterator is done: by default it finishes with `finish`. A built-in with work
    /// left that calls the program (a mapper over what it collected) may call instead: its next step then goes to
    /// `after`.
    fn done(vm: &mut Vm, fr: Frame) -> Result<Step, Value> {
        Ok(Step::Done(Self::finish(vm, fr)?))
    }
    /// A step after `done` called.
    fn after(_vm: &mut Vm, _fr: Frame, _input: Input) -> Result<Step, Value> {
        Ok(Step::Done(Value::Undef))
    }
}

/// An entry's `0` or `1` (`index`) for a `ForOf` body (`Object.fromEntries`, `new Map`), read as the reference's
/// bytecode reads `entry[0]` and `entry[1]`: a program getter is called from the frame, and what it throws closes the
/// iterator. `Err` has the flow to return; the body's `ForOf::returned` then gets the getter's result, and
/// `entry_getter` says which it was. Its three slots from `at` keep the entry, which getter runs and a key read.
pub fn entry_get(
    vm: &mut Vm,
    fr: Frame,
    x: Value,
    at: usize,
    index: usize,
) -> Result<Result<Value, Flow>, Value> {
    fr.set(vm, at, x);
    let key = vm.atoms.intern_static(if index == 0 { "0" } else { "1" });
    match vm.get_stepping_value(&x, key)? {
        Got::Value(v) => Ok(Ok(v)),
        Got::Call(step) => {
            fr.set_index(vm, at + 1, index + 1);
            let sp = (vm.stack.len() - 2 - fr.0) as u32;
            vm.handlers_mut().push(crate::vm::Handler {
                pc: THREW as u32,
                sp,
            });
            Ok(Err(Flow::Call(step)))
        }
    }
}

/// Which of the entry's getters `entry_get` called returned, if one did: `0` or `1`.
pub fn entry_getter(vm: &mut Vm, fr: Frame, at: usize) -> Option<usize> {
    let stage = fr.index(vm, at + 1);
    fr.set_index(vm, at + 1, 0);
    stage.checked_sub(1)
}

/// The entry kept at `at`, as `entry_get` keeps it.
pub fn kept_entry(vm: &Vm, fr: Frame, at: usize) -> Value {
    fr.get(vm, at)
}

/// Both of an entry's elements, `0` then `1`, with `entry_get`: `new Map`'s.
pub fn read_entry(
    vm: &mut Vm,
    fr: Frame,
    x: Value,
    at: usize,
) -> Result<Result<(Value, Value), Flow>, Value> {
    match entry_get(vm, fr, x, at, 0)? {
        Ok(k) => read_entry_value(vm, fr, k, at),
        Err(flow) => Ok(Err(flow)),
    }
}

/// `read_entry` after the getter it called returned `r`.
pub fn entry_read(
    vm: &mut Vm,
    fr: Frame,
    r: Value,
    at: usize,
) -> Result<Result<(Value, Value), Flow>, Value> {
    if entry_getter(vm, fr, at) == Some(0) {
        return read_entry_value(vm, fr, r, at);
    }
    Ok(Ok((fr.get(vm, at + 2), r)))
}

fn read_entry_value(
    vm: &mut Vm,
    fr: Frame,
    k: Value,
    at: usize,
) -> Result<Result<(Value, Value), Flow>, Value> {
    let x = fr.get(vm, at);
    fr.set(vm, at + 2, k);
    Ok(entry_get(vm, fr, x, at, 1)?.map(|v| (k, v)))
}

/// What a `ForOf` body does next.
pub enum Flow {
    /// Go on to the next value (after a back-edge).
    Next,
    /// Close the iterator, then finish with this.
    Stop(Value),
    /// The body called `Frame::catching` and waits for its result (`ForOf::returned`); a throw closes the iterator.
    Call(Step),
}

const LOOP_SOURCE: usize = 0;
const LOOP_IT: usize = 1;
const LOOP_NEXT: usize = 2;
const LOOP_PHASE: usize = 3;
/// Opening: the fuel the open costs once the method returned. Closing: the error to throw once closed, or the result.
const LOOP_STASH: usize = 4;
pub const FOR_OF_SLOTS: usize = 5;

/// Where a loop is: what the call it waits on, if any, is for.
const OPENING: usize = 0;
const STEPPING: usize = 1;
const BODY: usize = 2;
const CLOSING: usize = 3;
const CLOSING_THROW: usize = 4;
const STEP: usize = 5;
const START_LOOP: usize = 6;
/// The iterator is done and the built-in's own work goes on (`ForOf::after`).
const AFTER: usize = 7;
/// A program getter called from a frame, as the reference's bytecode calls it: the source's `[Symbol.iterator]` (the
/// open's fuel in `LOOP_STASH`), the opened iterator's `next` (the iterator in `LOOP_IT`), the result's `done` and
/// `value` (a `RESULT` frame, see `iteration::read_result`), the iterator's `next` read on each step, or its `return`
/// while closing (and after a throw).
const READ_METHOD: usize = 8;
const READ_OPENED: usize = 9;
const READ_RESULT: usize = 10;
const READ_NEXT: usize = 11;
const READ_RETURN: usize = 12;
const READ_RETURN_THROW: usize = 13;

/// Pushes a `ForOf` frame over `source`, with the built-in's own slots after the loop's.
pub fn enter_for_of(
    vm: &mut Vm,
    op: NativeOp,
    callee: crate::value::Id,
    this: Value,
    source: Value,
    own: &[Value],
) -> Res {
    enter_for_of_sub(vm, op, 0, callee, this, source, own)
}

/// `enter_for_of` for one of a family's steps (see `NativeOp::Arrays`).
pub fn enter_for_of_sub(
    vm: &mut Vm,
    op: NativeOp,
    sub: u16,
    callee: crate::value::Id,
    this: Value,
    source: Value,
    own: &[Value],
) -> Res {
    let mut slots = vec![
        source,
        Value::Undef,
        Value::Undef,
        Value::Num(START_LOOP as f64),
        Value::Undef,
    ];
    slots.extend_from_slice(own);
    vm.enter_native_sub(op, sub, callee, this, &slots)
}

/// Pushes a `ForOf` frame of one of a family's steps whose values are collected already: it starts at `ForOf::after`.
pub fn enter_after_loop_sub(
    vm: &mut Vm,
    op: NativeOp,
    sub: u16,
    callee: crate::value::Id,
    this: Value,
    own: &[Value],
) -> Res {
    let mut slots = vec![
        Value::Undef,
        Value::Undef,
        Value::Undef,
        Value::Num(AFTER as f64),
        Value::Undef,
    ];
    slots.extend_from_slice(own);
    vm.enter_native_sub(op, sub, callee, this, &slots)
}

/// Pushes a `ForOf` frame over an iterator record already open: `next` is the method to call, or undefined to step
/// the iterator as the reference steps its own.
#[allow(clippy::too_many_arguments)]
pub fn enter_for_of_record(
    vm: &mut Vm,
    op: NativeOp,
    callee: crate::value::Id,
    this: Value,
    it: Value,
    next: Value,
    own: &[Value],
) -> Res {
    enter_for_of_record_sub(vm, op, 0, callee, this, it, next, own)
}

/// `enter_for_of_record` for one of a family's steps (see `NativeOp::Arrays`).
#[allow(clippy::too_many_arguments)]
pub fn enter_for_of_record_sub(
    vm: &mut Vm,
    op: NativeOp,
    sub: u16,
    callee: crate::value::Id,
    this: Value,
    it: Value,
    next: Value,
    own: &[Value],
) -> Res {
    let mut slots = vec![
        Value::Undef,
        it,
        next,
        Value::Num(STEP as f64),
        Value::Undef,
    ];
    slots.extend_from_slice(own);
    vm.enter_native_sub(op, sub, callee, this, &slots)
}

/// The step of a `ForOf` frame.
pub fn for_of_step<C: ForOf>(vm: &mut Vm, fr: Frame, input: Input) -> Result<Step, Value> {
    let mut phase = fr.index(vm, LOOP_PHASE);
    if phase == AFTER {
        return C::after(vm, fr, input);
    }
    let mut flow = None;
    match input {
        Input::Start => {}
        Input::Returned(r) => match phase {
            OPENING | READ_OPENED => {
                let (it, next) = if phase == READ_OPENED {
                    (fr.get(vm, LOOP_IT), r.get())
                } else {
                    let it = r.get();
                    let Value::Obj(id) = it else {
                        return Err(vm.type_error("Iterator method result must be an object."));
                    };
                    let nk = vm.names.next;
                    match vm.get_stepping(id, nk)? {
                        Got::Value(next) => (it, next),
                        Got::Call(step) => {
                            fr.set(vm, LOOP_IT, it);
                            fr.set_index(vm, LOOP_PHASE, READ_OPENED);
                            return Ok(step);
                        }
                    }
                };
                if !vm.is_callable(&next) {
                    return Err(vm.type_error("Iterator next must be a function."));
                }
                let open = fr.index(vm, LOOP_STASH) as i32;
                vm.fuel(open);
                let source = fr.get(vm, LOOP_SOURCE);
                let next = vm.record_next_read(&source, &it, next)?;
                fr.set(vm, LOOP_IT, it);
                fr.set(vm, LOOP_NEXT, next);
                phase = STEP;
            }
            STEPPING | READ_RESULT => {
                let got = if phase == READ_RESULT {
                    crate::iteration::item_of(r)
                } else {
                    match crate::iteration::read_result(vm, r, None)? {
                        Ok(got) => got,
                        Err(step) => {
                            fr.set_index(vm, LOOP_PHASE, READ_RESULT);
                            return Ok(step);
                        }
                    }
                };
                let Some(v) = got else {
                    return loop_done::<C>(vm, fr);
                };
                flow = Some(body::<C>(vm, fr, |vm, fr| C::item(vm, fr, v)));
            }
            READ_METHOD => {
                let open = fr.index(vm, LOOP_STASH) as i32;
                if let Some(step) = open_with::<C>(vm, fr, r.get(), open)? {
                    return Ok(step);
                }
            }
            READ_NEXT => {
                let it = fr.slot(vm, LOOP_IT);
                return call_next(vm, fr, it, r, true);
            }
            READ_RETURN | READ_RETURN_THROW => {
                fr.set_index(
                    vm,
                    LOOP_PHASE,
                    if phase == READ_RETURN {
                        CLOSING
                    } else {
                        CLOSING_THROW
                    },
                );
                return close_with::<C>(vm, fr, r.get());
            }
            // A generator yielded.
            STEP => flow = Some(body::<C>(vm, fr, |vm, fr| C::item(vm, fr, r.get()))),
            BODY => flow = Some(body::<C>(vm, fr, |vm, fr| C::returned(vm, fr, r))),
            CLOSING => return close_done::<C>(vm, fr, Some(r)),
            _ => return close_done::<C>(vm, fr, None),
        },
        Input::Finished(_) => match phase {
            STEP => return loop_done::<C>(vm, fr),
            _ => return close_done::<C>(vm, fr, None),
        },
        Input::Threw(e) => match phase {
            BODY => return close::<C>(vm, fr, Err(e)),
            // A close after the loop stopped throws what closing threw, before its fuel.
            CLOSING => return Err(e),
            // A failing close of a loop that threw keeps the loop's error.
            _ => return close_done::<C>(vm, fr, None),
        },
    }
    if phase == START_LOOP {
        let source = fr.get(vm, LOOP_SOURCE);
        let open = vm.open_fuel(&source, crate::bytecode::ITER_FOR_OF);
        let method = match source {
            Value::Obj(id) if !vm.walks(&source) && !is_builtin_iterator(vm, id) => {
                match vm.get_stepping(id, crate::object::SYM_ITERATOR)? {
                    Got::Value(m) => m,
                    Got::Call(step) => {
                        fr.set_index(vm, LOOP_STASH, open as usize);
                        fr.set_index(vm, LOOP_PHASE, READ_METHOD);
                        return Ok(step);
                    }
                }
            }
            _ => Value::Undef,
        };
        if let Some(step) = open_with::<C>(vm, fr, method, open)? {
            return Ok(step);
        }
    }
    loop {
        match flow.take() {
            None => {}
            Some(Err(e)) => return close::<C>(vm, fr, Err(e)),
            Some(Ok(Flow::Next)) => crate::builtins::fuel::step(vm),
            Some(Ok(Flow::Stop(v))) => return close::<C>(vm, fr, Ok(v)),
            Some(Ok(Flow::Call(step))) => {
                fr.set_index(vm, LOOP_PHASE, BODY);
                return Ok(step);
            }
        }
        // The next value.
        let (it, next) = (fr.get(vm, LOOP_IT), fr.get(vm, LOOP_NEXT));
        let Value::Obj(id) = it else {
            return loop_done::<C>(vm, fr);
        };
        let direct = next.is_nullish();
        let kind = &vm.heap[id as usize].kind;
        use crate::object::Kind;
        let stepped = match kind {
            Kind::ArrayIter { .. }
            | Kind::MapIter { .. }
            | Kind::StrIter { .. }
            | Kind::ListIter { .. }
                if direct =>
            {
                None
            }
            Kind::Generator(_) => {
                fr.set_index(vm, LOOP_PHASE, STEP);
                match vm.native_resume(id, 0, Value::Undef)? {
                    None => return Ok(Step::Pushed),
                    Some((_, true)) => return loop_done::<C>(vm, fr),
                    Some((v, false)) => Some(v),
                }
            }
            _ => {
                let uncounted = match kind {
                    Kind::IterHelper(_) => true,
                    Kind::ExoticIter { .. } => direct,
                    _ => false,
                };
                let f = if direct {
                    let nk = vm.names.next;
                    match vm.get_stepping(id, nk)? {
                        Got::Value(f) => f,
                        Got::Call(step) => {
                            fr.set_index(vm, LOOP_PHASE, READ_NEXT);
                            return Ok(step);
                        }
                    }
                } else {
                    next
                };
                return call_next(vm, fr, Slot::pack(it), Slot::pack(f), uncounted);
            }
        };
        let x = match stepped {
            Some(v) => v,
            None => match vm.iter_step_with(&it, next)? {
                Some(v) => v,
                None => return loop_done::<C>(vm, fr),
            },
        };
        flow = Some(body::<C>(vm, fr, |vm, fr| C::item(vm, fr, x)));
    }
}

/// Opens the loop's source with its `[Symbol.iterator]` method once read: a method of the program's is called from
/// the frame (`Some` step), none opens the source as the VM does.
fn open_with<C: ForOf>(
    vm: &mut Vm,
    fr: Frame,
    method: Value,
    open: i32,
) -> Result<Option<Step>, Value> {
    let source = fr.get(vm, LOOP_SOURCE);
    if method.is_nullish() {
        let it = vm.get_iterator(&source)?;
        vm.fuel(open);
        let next = vm.record_next_of(&source, &it)?;
        fr.set(vm, LOOP_IT, it);
        fr.set(vm, LOOP_NEXT, next);
        fr.set_index(vm, LOOP_PHASE, START_LOOP);
        return Ok(None);
    }
    if !vm.is_callable(&method) {
        return Err(vm.type_error("Iterator method must be a function."));
    }
    fr.set_index(vm, LOOP_STASH, open as usize);
    fr.set_index(vm, LOOP_PHASE, OPENING);
    fr.call_slots_as(
        vm,
        Slot::pack(method),
        Slot::pack(source),
        [],
        Step::CallUncounted,
    )
    .map(Some)
}

/// Calls the iterator's `next`, once read: the VM's own helpers and exotic iterators without a native's fifty.
fn call_next(vm: &mut Vm, fr: Frame, it: Slot, f: Slot, uncounted: bool) -> Result<Step, Value> {
    fr.set_index(vm, LOOP_PHASE, STEPPING);
    let mode = if uncounted {
        Step::CallUncounted
    } else {
        Step::Call
    };
    fr.call_slots_as(vm, f, it, [], mode)
}

/// The iterator is done: the built-in finishes, or goes on to work of its own (`ForOf::done`).
fn loop_done<C: ForOf>(vm: &mut Vm, fr: Frame) -> Result<Step, Value> {
    fr.set_index(vm, LOOP_PHASE, AFTER);
    C::done(vm, fr)
}

/// Runs a body hook, closing the iterator if it fails before calling anything.
fn body<C: ForOf>(
    vm: &mut Vm,
    fr: Frame,
    f: impl FnOnce(&mut Vm, Frame) -> Result<Flow, Value>,
) -> Result<Flow, Value> {
    fr.set_index(vm, LOOP_PHASE, BODY);
    f(vm, fr)
}

fn is_builtin_iterator(vm: &Vm, id: crate::value::Id) -> bool {
    use crate::object::Kind;
    matches!(
        vm.heap[id as usize].kind,
        Kind::Generator(_)
            | Kind::ArrayIter { .. }
            | Kind::MapIter { .. }
            | Kind::StrIter { .. }
            | Kind::ListIter { .. }
            | Kind::Arguments(_)
    )
}

/// Closes the loop's iterator: after the loop stopped with `Ok(result)`, or threw `Err(error)` (unless fatal).
fn close<C: ForOf>(vm: &mut Vm, fr: Frame, outcome: Result<Value, Value>) -> Result<Step, Value> {
    if let Err(e) = &outcome
        && vm.fatal.is_some()
    {
        return Err(*e);
    }
    let throwing = outcome.is_err();
    let stash = match outcome {
        Ok(v) | Err(v) => v,
    };
    fr.set(vm, LOOP_STASH, stash);
    fr.set_index(
        vm,
        LOOP_PHASE,
        if throwing { CLOSING_THROW } else { CLOSING },
    );
    let it = fr.get(vm, LOOP_IT);
    let Value::Obj(id) = it else {
        return close_done::<C>(vm, fr, None);
    };
    use crate::object::{GenState, Kind};
    match &vm.heap[id as usize].kind {
        Kind::Generator(GenState::Suspended(_)) => {
            // What closing throws comes back to the frame (see `Vm::native_resume`).
            let sp = (vm.stack.len() - fr.0) as u32;
            vm.handlers_mut().push(crate::vm::Handler {
                pc: THREW as u32,
                sp,
            });
            match vm.native_resume(id, 1, Value::Undef) {
                Ok(None) => Ok(Step::Pushed),
                Ok(Some(_)) => close_done::<C>(vm, fr, None),
                Err(_) if throwing => close_done::<C>(vm, fr, None),
                Err(e) => Err(e),
            }
        }
        Kind::Generator(_)
        | Kind::ArrayIter { .. }
        | Kind::MapIter { .. }
        | Kind::StrIter { .. }
        | Kind::ListIter { .. } => close_done::<C>(vm, fr, None),
        _ => {
            let rk = vm.names.return_;
            match vm.get_stepping(id, rk)? {
                Got::Value(f) => close_with::<C>(vm, fr, f),
                Got::Call(step) => {
                    let reading = if throwing {
                        READ_RETURN_THROW
                    } else {
                        READ_RETURN
                    };
                    fr.set_index(vm, LOOP_PHASE, reading);
                    Ok(step)
                }
            }
        }
    }
}

/// Closes the loop's iterator with its `return` method, once read.
fn close_with<C: ForOf>(vm: &mut Vm, fr: Frame, f: Value) -> Result<Step, Value> {
    let throwing = fr.index(vm, LOOP_PHASE) == CLOSING_THROW;
    let it = fr.get(vm, LOOP_IT);
    if f.is_nullish() {
        return close_done::<C>(vm, fr, None);
    }
    if !vm.is_callable(&f) {
        if throwing {
            return close_done::<C>(vm, fr, None);
        }
        return Err(vm.type_error("Iterator return must be a function."));
    }
    if throwing {
        let sp = (vm.stack.len() - fr.0) as u32;
        vm.handlers_mut().push(crate::vm::Handler {
            pc: THREW as u32,
            sp,
        });
    }
    fr.call_slots_as(vm, Slot::pack(f), Slot::pack(it), [], Step::CallUncounted)
}

/// The iterator closed (`result` is what its `return()` returned, when it was called): spends the close's fuel, then
/// throws the loop's error or finishes with its result.
fn close_done<C: ForOf>(vm: &mut Vm, fr: Frame, result: Option<Slot>) -> Result<Step, Value> {
    let throwing = fr.index(vm, LOOP_PHASE) == CLOSING_THROW;
    if !throwing
        && let Some(r) = result
        && r.obj().is_none()
    {
        return Err(vm.type_error("Iterator return() result must be an object."));
    }
    let it = fr.get(vm, LOOP_IT);
    let cost = vm.close_fuel(&it);
    vm.fuel(cost);
    let stash = fr.get(vm, LOOP_STASH);
    if throwing {
        return Err(stash);
    }
    C::stopped(vm);
    Ok(Step::Done(stash))
}

// The slots of a `CallList` frame: the callback, its receiver, the result, how many calls, the next one, and how many
// arguments each takes; then the arguments of every call.
const LIST_F: usize = 0;
const LIST_THIS: usize = 1;
const LIST_RESULT: usize = 2;
const LIST_N: usize = 3;
const LIST_K: usize = 4;
const LIST_ARITY: usize = 5;
const LIST_ARGS: usize = 6;

/// Pushes a frame that calls `f` once per entry of `calls`, each `arity` arguments, as a counted call with a back-edge
/// after it, as the prelude loops over a list do; it ends as a bytecode built-in's call with `result`.
pub fn enter_call_list(
    vm: &mut Vm,
    callee: crate::value::Id,
    f: Value,
    this_arg: Value,
    arity: usize,
    calls: Vec<Value>,
    result: Value,
) -> Res {
    let n = calls.len() / arity.max(1);
    let mut slots = vec![
        f,
        this_arg,
        result,
        Value::Num(n as f64),
        Value::Num(0.0),
        Value::Num(arity as f64),
    ];
    slots.extend(calls);
    vm.enter_native(NativeOp::CallList, callee, Value::Undef, &slots)
}

fn call_list_step(vm: &mut Vm, fr: Frame, input: Input) -> Result<Step, Value> {
    let mut k = fr.index(vm, LIST_K);
    match input {
        Input::Returned(_) => {
            crate::builtins::fuel::step(vm);
            k += 1;
            fr.set_index(vm, LIST_K, k);
        }
        Input::Threw(e) => return Err(e),
        Input::Start | Input::Finished(_) => {}
    }
    if k >= fr.index(vm, LIST_N) {
        vm.bytecode_builtin();
        return Ok(Step::Done(fr.get(vm, LIST_RESULT)));
    }
    let arity = fr.index(vm, LIST_ARITY);
    let at = fr.base() + LIST_ARGS + k * arity;
    let args: Vec<Slot> = vm.stack[at..at + arity].to_vec();
    let (f, this) = (fr.slot(vm, LIST_F), fr.slot(vm, LIST_THIS));
    vm.stack.extend_from_slice(&[f, this]);
    vm.stack.extend_from_slice(&args);
    vm.native_call(arity)
}
