//! Array and Array.prototype.

use super::{arg, fuel, to_index};
use crate::native::{FOR_OF_SLOTS, Flow, ForOf, Frame, Input, Step, enter_for_of};
use crate::object::*;
use crate::ops::{Hint, without_holes};
use crate::strings::StrId;
use crate::value::{Id, Slot, Value, to_integer};
use crate::vm::{Res, Vm};

pub fn setup(vm: &mut Vm) {
    let ap = vm.realm.array_proto;
    let array = vm.ctor("Array", 1, array_ctor, ap, Value::Undef);
    vm.methods(
        array,
        &[
            ("isArray", 1, array_is_array),
            ("of", 0, array_of),
            ("from", 1, array_from),
        ],
    );
    vm.methods(
        ap,
        &[
            ("join", 1, a_join),
            ("toString", 0, a_to_string),
            ("includes", 1, a_includes),
            ("indexOf", 1, a_index_of),
            ("lastIndexOf", 1, a_last_index_of),
            ("at", 1, a_at),
            ("slice", 2, a_slice),
            ("concat", 1, a_concat),
            ("flat", 0, a_flat),
            ("reverse", 0, a_reverse),
            ("sort", 1, a_sort),
            ("toSorted", 1, a_to_sorted),
            ("toReversed", 0, a_to_reversed),
            ("with", 2, a_with),
            ("push", 1, a_push),
            ("unshift", 1, a_unshift),
            ("pop", 0, a_pop),
            ("shift", 0, a_shift),
            ("splice", 2, a_splice),
            ("toSpliced", 2, a_to_spliced),
            ("fill", 1, a_fill),
            ("copyWithin", 2, a_copy_within),
            ("keys", 0, a_keys),
            ("values", 0, a_values),
            ("entries", 0, a_entries),
            ("map", 1, a_map),
            ("filter", 1, a_filter),
            ("forEach", 1, a_for_each),
            ("some", 1, a_some),
            ("every", 1, a_every),
            ("find", 1, a_find),
            ("findIndex", 1, a_find_index),
            ("findLast", 1, a_find_last),
            ("findLastIndex", 1, a_find_last_index),
            ("reduce", 1, a_reduce),
            ("reduceRight", 1, a_reduce_right),
            ("flatMap", 1, a_flat_map),
            ("toLocaleString", 0, a_to_locale_string),
        ],
    );
    let vk = vm.atoms.intern_static("values");
    let values = vm.get_obj(ap, vk);
    vm.define_hidden(ap, SYM_ITERATOR, values);
}

/// `this` as the array an `Array.prototype` method needs, or the reference's error naming `callee`, the method.
fn arr_id(vm: &mut Vm, this: &Value, callee: Id) -> Result<Id, Value> {
    if let Value::Obj(id) = this
        && let Kind::Array(_) = vm.heap[*id as usize].kind
    {
        return Ok(*id);
    }
    Err(not_an_array(vm, this, callee))
}

#[cold]
#[inline(never)]
fn not_an_array(vm: &mut Vm, this: &Value, callee: Id) -> Value {
    let name = match vm.heap[callee as usize].kind {
        Kind::Native { name, .. } => vm.atoms.text(name).to_owned(),
        _ => String::new(),
    };
    super::incompatible(vm, &format!("Array.prototype.{name}"), this)
}

fn items(vm: &Vm, id: Id) -> &[Slot] {
    match &vm.heap[id as usize].kind {
        Kind::Array(items) => items,
        _ => &[],
    }
}

#[inline]
fn len(vm: &Vm, id: Id) -> usize {
    vm.array_len(id)
}

#[inline]
fn is_sparse(vm: &Vm, id: Id) -> bool {
    vm.heap[id as usize].flags & SPARSE != 0
}

/// A sparse array's own element `i` past its items.
fn tail_elem(vm: &Vm, id: Id, i: usize) -> Option<Value> {
    if !is_sparse(vm, id) {
        return None;
    }
    let key = vm.atoms.lookup(&i.to_string())?;
    vm.heap[id as usize].props.get(key, &vm.shapes)
}

/// Element `i` as the array holds it, with a hole read as `undefined` and not looked up on the prototypes.
fn item(vm: &Vm, id: Id, i: usize) -> Value {
    match items(vm, id).get(i) {
        Some(&s) => undef_slot(s),
        None => tail_elem(vm, id, i).unwrap_or_default(),
    }
}

/// The indexes below `n` a method that skips holes visits: `None` for all of them, or for a sparse array only
/// those it holds, so a huge length is not walked index by index.
fn visit_order(vm: &Vm, id: Id, n: usize) -> Option<Vec<usize>> {
    if !is_sparse(vm, id) {
        return None;
    }
    let dense = items(vm, id).len().min(n);
    let tail = vm
        .sparse_tail(id)
        .into_iter()
        .map(|(i, _)| i)
        .filter(|i| *i < n);
    Some((0..dense).chain(tail).collect())
}

/// The `k`th index of a visit order over `n` indexes, or `None` past its end.
#[inline]
fn visit_at(order: &Option<Vec<usize>>, n: usize, k: usize) -> Option<usize> {
    match order {
        None => (k < n).then_some(k),
        Some(o) => o.get(k).copied(),
    }
}

/// Makes `this` array dense for a method that walks its items.
fn dense_id(vm: &mut Vm, this: &Value, callee: Id) -> Result<Id, Value> {
    let id = arr_id(vm, this, callee)?;
    vm.densify(id)?;
    Ok(id)
}

#[inline(always)]
fn undef_slot(s: Slot) -> Value {
    if s.is_uninit() { Value::Undef } else { s.get() }
}

/// Element `i` as `array[i]` reads it: a hole or an index past the end may be inherited.
#[inline]
fn read(vm: &mut Vm, id: Id, i: usize) -> Value {
    match items(vm, id).get(i) {
        Some(&s) if !s.is_uninit() => s.get(),
        _ => vm.missing_elem(id, i),
    }
}

/// Element `i` when the array has it as its own, as the reference's callback methods test `i in array`: a hole is
/// skipped even where a prototype has that index.
#[inline]
fn present(vm: &mut Vm, id: Id, i: usize) -> Option<Value> {
    match items(vm, id).get(i) {
        Some(&s) if !s.is_uninit() => Some(s.get()),
        _ => vm.own_far_elem(id, i),
    }
}

/// Element `i` when `i in array` through the prototypes too, as `copyWithin`'s `HasProperty` tests it.
#[inline]
fn present_inherited(vm: &mut Vm, id: Id, i: usize) -> Option<Value> {
    match items(vm, id).get(i) {
        Some(&s) if !s.is_uninit() => Some(s.get()),
        _ => inherited(vm, id, i),
    }
}

#[cold]
fn inherited(vm: &mut Vm, id: Id, i: usize) -> Option<Value> {
    vm.inherited_elem(id, i)
}

/// The array's items for a mutating method, after `check_mutable`.
fn items_mut(vm: &mut Vm, id: Id, growth: Option<i64>) -> Result<&mut Vec<Slot>, Value> {
    check_mutable(vm, id, growth)?;
    array_items(vm, id)
}

/// Charges the heap meter with the items a method adds at once, past the one item its fuel allowance covers.
#[inline(always)]
fn charge_growth(vm: &mut Vm, added: i64) {
    if added > 1 {
        vm.charge_elements(added as usize);
    }
}

/// The reference's check of what a mutating method's first write would hit on a frozen, sealed or non-extensible
/// array. `growth` is given by the methods that always write `length`: how many items they add (or remove, when
/// negative).
fn check_mutable(vm: &mut Vm, id: Id, growth: Option<i64>) -> Result<(), Value> {
    let flags = vm.heap[id as usize].flags;
    if flags & (NON_EXTENSIBLE | SEALED | FROZEN) == 0 {
        return Ok(());
    }
    let n = len(vm, id);
    let g = growth.unwrap_or(0);
    if g > 0 && flags & NON_EXTENSIBLE != 0 {
        return Err(vm.type_error(&format!(
            "Cannot add property {n}, object is not extensible."
        )));
    }
    if g < 0 && n > 0 && flags & SEALED != 0 {
        return Err(vm.type_error(&format!("Cannot delete property '{}'.", n - 1)));
    }
    if flags & FROZEN != 0 && (n > 0 || growth.is_some()) {
        let k = if n > 0 { "0" } else { "length" };
        return Err(vm.type_error(&format!("Cannot assign to read only property '{k}'.")));
    }
    Ok(())
}

fn array_items(vm: &mut Vm, id: Id) -> Result<&mut Vec<Slot>, Value> {
    if !matches!(vm.heap[id as usize].kind, Kind::Array(_)) {
        return Err(vm.type_error("not an array"));
    }
    match &mut vm.heap[id as usize].kind {
        Kind::Array(items) => Ok(items),
        _ => unreachable!("checked above"),
    }
}

fn callback(vm: &mut Vm, args: &[Value], name: &str) -> Result<Value, Value> {
    super::require_callback(vm, &arg(args, 0), name)
}

fn array_ctor(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    if args.len() == 1
        && let Value::Num(n) = args[0]
    {
        if n < 0.0 || n.fract() != 0.0 || n > vm.gc.max_array_len as f64 {
            return Err(vm.range_error("Invalid array length."));
        }
        let slots = crate::heap::slots_uninit(vm, n as usize)?;
        return Ok(vm.new_array_marked_slots(slots));
    }
    Ok(vm.new_array(args.to_vec()))
}

fn array_is_array(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    Ok(Value::Bool(
        matches!(arg(args, 0), Value::Obj(id) if matches!(vm.heap[id as usize].kind, Kind::Array(_))),
    ))
}

fn array_of(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    Ok(vm.new_array(args.to_vec()))
}

// The slots of `Array.from` over an iterable, after the loop's (see `native::ForOf`).
const FROM_MAPPER: usize = FOR_OF_SLOTS;
const FROM_THIS: usize = FOR_OF_SLOTS + 1;
const FROM_OUT: usize = FOR_OF_SLOTS + 2;

/// The reference's `arrayFromIterable`: each value is mapped as it is read, and a mapper that throws closes the
/// iterator.
pub(crate) struct ArrayFromIterable;

impl ForOf for ArrayFromIterable {
    fn item(vm: &mut Vm, fr: Frame, x: Value) -> Result<Flow, Value> {
        let out = fr.slot(vm, FROM_OUT).obj().unwrap_or(0);
        let n = len(vm, out);
        if n >= vm.gc.max_array_len as usize {
            return Err(vm.range_error("Invalid array length."));
        }
        let mapper = fr.slot(vm, FROM_MAPPER);
        if mapper == Slot::UNDEF {
            if let Kind::Array(items) = &mut vm.heap[out as usize].kind {
                items.push(Slot::pack(x));
                vm.heap.mark_contained(x);
            }
            return Ok(Flow::Next);
        }
        let this_arg = fr.slot(vm, FROM_THIS);
        Ok(Flow::Call(fr.catching(
            vm,
            mapper,
            this_arg,
            [Slot::pack(x), Slot::index(n)],
        )?))
    }

    fn returned(vm: &mut Vm, fr: Frame, r: Slot) -> Result<Flow, Value> {
        let out = fr.slot(vm, FROM_OUT).obj().unwrap_or(0);
        vm.heap.mark_contained_slot(r);
        if let Kind::Array(items) = &mut vm.heap[out as usize].kind {
            items.push(r);
        }
        Ok(Flow::Next)
    }

    fn finish(vm: &mut Vm, fr: Frame) -> Res {
        vm.bytecode_builtin();
        Ok(fr.get(vm, FROM_OUT))
    }
}

fn array_from(vm: &mut Vm, _this: Value, args: &[Value], callee: Id) -> Res {
    let src = arg(args, 0);
    let mapper = match arg(args, 1) {
        Value::Undef => None,
        f => Some(super::require_callback(vm, &f, "Array.from")?),
    };
    let this_arg = arg(args, 2);
    let iterable = match src {
        // The reference reads a getter for the method ahead (`Vm::reading`) to choose, and its loop reads it again.
        Value::Obj(id) if vm.convert_ok && vm.has_program_getter(id, SYM_ITERATOR) => !vm
            .reading(|vm| Ok(vm.get_obj(id, SYM_ITERATOR)))?
            .is_nullish(),
        _ => vm.is_iterable(&src),
    };
    if iterable {
        fuel::handoff(vm);
        let out = vm.new_array(Vec::new());
        return enter_for_of(
            vm,
            crate::native::NativeOp::ArrayFromIterable,
            callee,
            Value::Undef,
            src,
            &[mapper.unwrap_or_default(), this_arg, out],
        );
    }
    let id = match src {
        Value::Obj(id)
            if !matches!(
                vm.heap[id as usize].kind,
                Kind::Promise(_) | Kind::Namespace(_)
            ) =>
        {
            id
        }
        _ => {
            let d = vm.describe_data(&src);
            return Err(vm.invalid_data(&format!(
                "Array.from expects an iterable or array-like value, received {d}."
            )));
        }
    };
    let lk = vm.names.length;
    let lv = vm.get_obj(id, lk);
    let n = to_integer(vm.number_of(&lv)?).max(0.0);
    if n > vm.gc.max_array_len as f64 {
        return Err(vm.range_error("Invalid array length."));
    }
    let n = n as usize;
    let has_indexes = vm.heap[id as usize]
        .props
        .iter(&vm.shapes)
        .any(|p| vm.atoms.index(p.key).is_some());
    // With a mapper, the reference's `arrayFromLike`.
    if let Some(f) = mapper {
        fuel::handoff(vm);
        let out = vm.new_array_marked_slots(Vec::with_capacity(n));
        let op = crate::native::NativeOp::ArrayFromLike;
        let slots = [
            f,
            this_arg,
            src,
            Value::Num(n as f64),
            Value::Num(0.0),
            Value::Bool(has_indexes),
            out,
        ];
        return vm.enter_native(op, callee, Value::Undef, &slots);
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(match has_indexes {
            true => vm.get_elem(&src, &Value::Num(i as f64))?,
            false => Value::Undef,
        });
    }
    Ok(vm.new_array(out))
}

/// The reference's `Array.fromAsync` source (`src/prelude/source.ts`), kept for parity testing against
/// the compiler-independent bytecode builder in `build_from_async`.
#[cfg(all(test, feature = "compiler"))]
const FROM_ASYNC: &str = r#"async function Array$fromAsync(items, mapper = undefined, thisArg = undefined) {
  if (mapper !== undefined) $Callback(mapper, "Array.fromAsync")
  if (items === null || items === undefined) $Throw("TypeError", "Array.fromAsync expects an iterable or array-like value.")
  let index = 0
  if (items[Symbol.asyncIterator] != null || items[Symbol.iterator] != null) {
    const result = []
    for await (const item of items) {
      $ArraySet(result, index, mapper === undefined ? item : await $Call(mapper, thisArg, item, index))
      index++
    }
    return result
  }
  const length = Math.min(Math.max(Math.trunc(+items.length) || 0, 0), Number.MAX_SAFE_INTEGER)
  const result = new Array(length)
  let item
  while (index < length) {
    item = await items[index]
    $ArraySet(result, index, mapper === undefined ? item : await $Call(mapper, thisArg, item, index))
    index++
  }
  return result
}"#;

/// `Array.fromAsync`: the prelude function, called as bytecode calls it (its frame costs its unit; this native costs
/// nothing). The native's data is the function's code in `Vm::protos`, once compiled.
fn array_from_async(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let at = match vm.native_data(callee) {
        Value::Num(at) => at as usize,
        _ => {
            let Some(at) = from_async_code(vm, true) else {
                return Err(vm.type_error("Array.fromAsync is not available."));
            };
            if let Kind::Native { data, .. } = &mut vm.heap[callee as usize].kind {
                *data = Slot::index(at);
            }
            at
        }
    };
    let proto = vm.protos[at].clone();
    let fp = vm.realm.async_function_proto;
    // Its `fields` hold where the program called it, where its failures point (see `Vm::locate`).
    let origin = vm
        .call_location()
        .filter(|s| s.is_program())
        .map_or(Slot::UNDEF, |s| Slot::finite(s.offset() as f64));
    let f = vm.alloc(Obj::new(
        Some(fp),
        Kind::Closure(Box::new(Closure {
            proto,
            upvals: vm.no_upvals.clone(),
            this: Slot::UNDEF,
            home: Slot::UNDEF,
            fields: origin,
        })),
    ));
    let mut slots = vec![Value::Obj(f), this, Value::Num(args.len() as f64)];
    slots.extend_from_slice(args);
    vm.enter_native(
        crate::native::NativeOp::Invoke,
        callee,
        Value::Undef,
        &slots,
    )
}

/// `Array.fromAsync`, made when a program names `Array` (see `LAZY`).
pub(crate) fn setup_from_async(vm: &mut Vm) {
    let (ap, ck) = (vm.realm.array_proto, vm.names.constructor);
    if let Value::Obj(array) = vm.get_obj(ap, ck) {
        vm.method(array, "fromAsync", 1, array_from_async);
    }
}

/// Whether `id` is `Array.fromAsync`, an async function in the reference.
pub(crate) fn is_from_async(vm: &Vm, id: Id) -> bool {
    matches!(vm.heap[id as usize].kind, Kind::Native { f, .. }
        if std::ptr::fn_addr_eq(f, array_from_async as crate::vm::NativeFn))
}

struct FromAsyncEmit {
    code: Vec<crate::bytecode::Op>,
    callees: Vec<(u32, Box<str>)>,
}

impl FromAsyncEmit {
    fn new() -> Self {
        Self {
            code: Vec::with_capacity(112),
            callees: Vec::with_capacity(6),
        }
    }

    fn here(&self) -> u32 {
        self.code.len() as u32
    }

    fn emit(&mut self, op: crate::bytecode::Op) -> usize {
        let at = self.code.len();
        self.code.push(op);
        at
    }

    fn emit_call(&mut self, op: crate::bytecode::Op, name: &str) {
        let at = self.emit(op);
        self.callees.push((at as u32, name.into()));
    }

    fn patch(&mut self, at: usize) {
        use crate::bytecode::Op;
        let target = self.here();
        match &mut self.code[at] {
            Op::Jump(t)
            | Op::JumpIfFalse(t)
            | Op::JumpIfTrueKeep(t)
            | Op::DelegateResult(t, _)
            | Op::PushFinally(t)
            | Op::PushCatch(t)
            | Op::AsyncClose(_, t) => *t = target,
            _ => unreachable!("unpatchable opcode in build_from_async"),
        }
    }
}

/// Builds the bytecode for `Array.fromAsync` directly without invoking the JS compiler so
/// `Array.fromAsync` works identically with or without the `compiler` feature and produces the
/// exact same `snapshot::build_id()` and `module_bytes::bytecode_format_id()` across both builds.
fn build_from_async(atoms: &mut crate::strings::Strings) -> crate::bytecode::Program {
    use crate::bytecode::{
        DELEGATE_ASYNC, DELEGATE_NO_ARG, FuncProto, ITER_FOR_AWAIT, Ic, Op, PROGRAM_SOURCE_TAG,
        PosTable, Program, ProtoMeta, assign_ic_slots,
    };
    use crate::vm::REQ_NEXT;

    const L_ITEMS: u32 = 0;
    const L_MAPPER: u32 = 1;
    const L_THIS_ARG: u32 = 2;
    const L_INDEX: u32 = 3;
    const L_RESULT: u32 = 4;
    const L_ITER: u32 = 5; // occupies slots 5 (iterator) and 6 (next)
    const L_ITEM: u32 = 7;
    const L_EXC: u32 = 8;
    const L_LENGTH: u32 = 9;
    const NLOCALS: u32 = 10;

    const C_FROM_ASYNC: u32 = 0;
    const C_TYPE_ERROR: u32 = 1;
    const C_EXPECTS_ITER: u32 = 2;

    const G_CALLBACK: u32 = 0;
    const G_THROW: u32 = 1;
    const G_SYMBOL: u32 = 2;
    const G_MATH: u32 = 3;
    const G_NUMBER: u32 = 4;
    const G_ARRAY: u32 = 5;

    let c_from_async = atoms.alloc("Array.fromAsync".to_owned());
    let c_type_error = atoms.alloc("TypeError".to_owned());
    let c_expects_iter =
        atoms.alloc("Array.fromAsync expects an iterable or array-like value.".to_owned());
    let consts = vec![
        Slot::pack(Value::Str(c_from_async)),
        Slot::pack(Value::Str(c_type_error)),
        Slot::pack(Value::Str(c_expects_iter)),
    ];
    let globals = vec![
        atoms.intern("$Callback"),
        atoms.intern("$Throw"),
        atoms.intern("Symbol"),
        atoms.intern("Math"),
        atoms.intern("Number"),
        atoms.intern("Array"),
    ];

    let fn_name = atoms.intern("Array$fromAsync");
    let a_async_iterator = atoms.intern("asyncIterator");
    let a_iterator = atoms.intern("iterator");
    let a_length = atoms.intern("length");
    let a_min = atoms.intern("min");
    let a_max = atoms.intern("max");
    let a_trunc = atoms.intern("trunc");
    let a_max_safe_int = atoms.intern("MAX_SAFE_INTEGER");

    let mut e = FromAsyncEmit::new();

    // $ArraySet(result, index, mapper === undefined ? item : await $Call(mapper, thisArg, item, index))
    let emit_array_set_mapped = |e: &mut FromAsyncEmit| {
        e.emit(Op::GetLocal(L_RESULT));
        e.emit(Op::GetLocal(L_INDEX));
        e.emit(Op::WriteKey);
        e.emit(Op::GetLocal(L_MAPPER));
        e.emit(Op::Undef);
        e.emit(Op::StrictEq);
        let j_has_mapper = e.emit(Op::JumpIfFalse(0));
        e.emit(Op::GetLocal(L_ITEM));
        let j_val_done = e.emit(Op::Jump(0));
        e.patch(j_has_mapper);
        e.emit(Op::GetLocal(L_MAPPER));
        e.emit(Op::GetLocal(L_THIS_ARG));
        e.emit(Op::GetLocal(L_ITEM));
        e.emit(Op::GetLocal(L_INDEX));
        e.emit(Op::Call(2));
        e.emit(Op::Await);
        e.patch(j_val_done);
        e.emit(Op::SetElem);
        e.emit(Op::Pop);
    };

    // if (mapper !== undefined) $Callback(mapper, "Array.fromAsync")
    e.emit(Op::GetLocal(L_MAPPER));
    e.emit(Op::Undef);
    e.emit(Op::StrictNe);
    let j_no_cb = e.emit(Op::JumpIfFalse(0));
    e.emit(Op::GetGlobal(G_CALLBACK));
    e.emit(Op::Undef);
    e.emit(Op::GetLocal(L_MAPPER));
    e.emit(Op::Const(C_FROM_ASYNC));
    e.emit_call(Op::Call(2), "$Callback");
    e.emit(Op::Pop);
    e.patch(j_no_cb);

    // if (items === null || items === undefined) $Throw("TypeError", "Array.fromAsync expects ...")
    e.emit(Op::GetLocal(L_ITEMS));
    e.emit(Op::Null);
    e.emit(Op::StrictEq);
    let j_is_null = e.emit(Op::JumpIfTrueKeep(0));
    e.emit(Op::GetLocal(L_ITEMS));
    e.emit(Op::Undef);
    e.emit(Op::StrictEq);
    e.patch(j_is_null);
    let j_not_nullish = e.emit(Op::JumpIfFalse(0));
    e.emit(Op::GetGlobal(G_THROW));
    e.emit(Op::Undef);
    e.emit(Op::Const(C_TYPE_ERROR));
    e.emit(Op::Const(C_EXPECTS_ITER));
    e.emit_call(Op::Call(2), "$Throw");
    e.emit(Op::Pop);
    e.patch(j_not_nullish);

    // let index = 0
    e.emit(Op::Int(0));
    e.emit(Op::SetLocal(L_INDEX));

    // if (items[Symbol.asyncIterator] != null || items[Symbol.iterator] != null) { ... }
    e.emit(Op::GetLocal(L_ITEMS));
    e.emit(Op::GetGlobal(G_SYMBOL));
    e.emit(Op::GetProp(a_async_iterator, 0));
    e.emit(Op::GetElem);
    e.emit(Op::Null);
    e.emit(Op::Ne);
    let j_has_async_iter = e.emit(Op::JumpIfTrueKeep(0));
    e.emit(Op::GetLocal(L_ITEMS));
    e.emit(Op::GetGlobal(G_SYMBOL));
    e.emit(Op::GetProp(a_iterator, 0));
    e.emit(Op::GetElem);
    e.emit(Op::Null);
    e.emit(Op::Ne);
    e.patch(j_has_async_iter);
    let j_not_iterable = e.emit(Op::JumpIfFalse(0));

    // const result = []
    e.emit(Op::NewArray(0));
    e.emit(Op::SetLocal(L_RESULT));

    // for await (const item of items) { ... }
    e.emit(Op::GetLocal(L_ITEMS));
    e.emit(Op::GetAsyncIter(L_ITER, ITER_FOR_AWAIT));
    let iter_top = e.here();
    e.emit(Op::Undef);
    e.emit(Op::DelegateCall(
        L_ITER,
        DELEGATE_ASYNC | DELEGATE_NO_ARG,
        0,
    ));
    e.emit(Op::Await);
    let iter_exit = e.emit(Op::DelegateResult(0, REQ_NEXT));
    e.emit(Op::SetLocal(L_ITEM));
    let iter_handler = e.emit(Op::PushFinally(0));
    emit_array_set_mapped(&mut e);
    e.emit(Op::IncLocal(L_INDEX));
    e.emit(Op::PopTry);
    e.emit(Op::Jump(iter_top));

    e.patch(iter_handler);
    e.emit(Op::SetLocal(L_EXC));
    let swallow = e.emit(Op::PushCatch(0));
    let skip_close = e.emit(Op::AsyncClose(L_ITER, 0));
    e.emit(Op::Await);
    e.emit(Op::Pop);
    e.patch(skip_close);
    e.emit(Op::PopTry);
    let rethrow = e.emit(Op::Jump(0));
    e.patch(swallow);
    e.emit(Op::Pop);
    e.patch(rethrow);
    e.emit(Op::GetLocal(L_EXC));
    e.emit(Op::Throw);

    e.patch(iter_exit);
    e.emit(Op::Pop);
    e.emit(Op::GetLocal(L_RESULT));
    e.emit(Op::Return);

    // Array-like path:
    // const length = Math.min(Math.max(Math.trunc(+items.length) || 0, 0), Number.MAX_SAFE_INTEGER)
    e.patch(j_not_iterable);
    e.emit(Op::GetGlobal(G_MATH));
    e.emit(Op::GetMethod(a_min, 0));
    e.emit(Op::GetGlobal(G_MATH));
    e.emit(Op::GetMethod(a_max, 0));
    e.emit(Op::GetGlobal(G_MATH));
    e.emit(Op::GetMethod(a_trunc, 0));
    e.emit(Op::GetLocal(L_ITEMS));
    e.emit(Op::GetProp(a_length, 0));
    e.emit(Op::ToNumber);
    e.emit_call(Op::Call(1), "Math.trunc");
    let j_trunc_truthy = e.emit(Op::JumpIfTrueKeep(0));
    e.emit(Op::Int(0));
    e.patch(j_trunc_truthy);
    e.emit(Op::Int(0));
    e.emit_call(Op::Call(2), "Math.max");
    e.emit(Op::GetGlobal(G_NUMBER));
    e.emit(Op::GetProp(a_max_safe_int, 0));
    e.emit_call(Op::Call(2), "Math.min");
    e.emit(Op::SetLocal(L_LENGTH));

    // const result = new Array(length)
    e.emit(Op::GetGlobal(G_ARRAY));
    e.emit(Op::Undef);
    e.emit(Op::GetLocal(L_LENGTH));
    e.emit_call(Op::New(1), "Array");
    e.emit(Op::SetLocal(L_RESULT));

    // while (index < length) { ... }
    let while_top = e.here();
    e.emit(Op::GetLocal(L_INDEX));
    e.emit(Op::GetLocal(L_LENGTH));
    e.emit(Op::Lt);
    let while_exit = e.emit(Op::JumpIfFalse(0));
    e.emit(Op::GetLocal(L_ITEMS));
    e.emit(Op::GetLocal(L_INDEX));
    e.emit(Op::GetElem);
    e.emit(Op::Await);
    e.emit(Op::SetLocal(L_ITEM));
    emit_array_set_mapped(&mut e);
    e.emit(Op::IncLocal(L_INDEX));
    e.emit(Op::Jump(while_top));

    e.patch(while_exit);
    e.emit(Op::GetLocal(L_RESULT));
    e.emit(Op::Return);

    let ic_len = assign_ic_slots(&mut e.code);
    let proto = FuncProto {
        ic: Ic::default(),
        code: std::sync::Arc::from(e.code),
        meta: std::sync::Arc::new(ProtoMeta {
            pos: PosTable::default(),
            captures: Box::new([]),
            callees: e.callees.into_boxed_slice(),
            sites: Box::new([]),
            text: None,
            ic_len,
            length: 1,
            is_module_entry: false,
            implicit: false,
        }),
        name: fn_name,
        nparams: 3,
        nlocals: NLOCALS,
        source_tag: PROGRAM_SOURCE_TAG,
        is_async: true,
        is_generator: false,
        is_arrow: false,
        is_program: false,
        home: false,
        needs_extra: false,
        class: 0,
    };
    Program {
        protos: vec![std::sync::Arc::new(proto)],
        consts,
        bigints: Vec::new(),
        globals,
        templates: Vec::new(),
        names_constructor: false,
    }
}

/// Appends `Array.fromAsync`'s prebuilt bytecode into the run's code, after the program's, and gives where its
/// function is. Its code has no source positions: its failures and `stack` lines point at the program's call. Its
/// `$` helpers are globals only it reads, bound here for a `live` run; a restored run gets them back with the other
/// globals.
pub(crate) fn from_async_code(vm: &mut Vm, live: bool) -> Option<usize> {
    let program = build_from_async(&mut vm.atoms);
    if !program.templates.is_empty() || !program.bigints.is_empty() {
        return None;
    }
    let (protos, consts, globals) = (
        vm.protos.len() as u32,
        vm.consts.len() as u32,
        vm.globals.len() as u32,
    );
    let mut at = None;
    for (i, p) in program.protos.into_iter().enumerate() {
        let mut p = std::sync::Arc::unwrap_or_clone(p);
        let rebase = |code: &mut [crate::bytecode::Op]| {
            use crate::bytecode::Op;
            for op in code.iter_mut() {
                match op {
                    Op::Closure(i) => *i += protos,
                    Op::Const(i)
                    | Op::ThrowType(i)
                    | Op::ThrowUnsupported(i)
                    | Op::ThrowSyntax(i)
                    | Op::ThrowRange(i)
                    | Op::ThrowReference(i) => *i += consts,
                    Op::GetGlobal(i) | Op::TypeofGlobal(i) => *i += globals,
                    _ => {}
                }
            }
        };
        if let Some(code) = std::sync::Arc::get_mut(&mut p.code) {
            rebase(code);
        } else {
            let mut owned = p.code.to_vec();
            rebase(&mut owned);
            p.code = std::sync::Arc::from(owned);
        }
        let meta = std::sync::Arc::make_mut(&mut p.meta);
        meta.pos = crate::bytecode::PosTable::default();
        meta.sites = Box::new([]);
        if p.is_async && !p.is_program {
            at = Some(protos as usize + i);
        }
        vm.protos.push(std::sync::Arc::new(p));
    }
    vm.consts.extend(program.consts);
    for a in program.globals {
        let v = match vm.atoms.text(a) {
            "$Callback" if live => vm.native_fn("$Callback", 2, helper_callback, Value::Undef),
            "$Throw" if live => vm.native_fn("$Throw", 2, helper_throw, Value::Undef),
            _ => vm.global_map.get(&a).copied().unwrap_or(Value::Uninit),
        };
        vm.global_names.push(a);
        vm.globals.push(v);
    }
    vm.record_from_async();
    at
}

/// The prelude's `$Callback`: the callback itself, or the TypeError for one a callback site doesn't admit.
fn helper_callback(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    let label = super::builtin_string(vm, &arg(args, 1))?;
    super::require_callback(vm, &arg(args, 0), &label)
}

/// The prelude's `$Throw`: throws a program error of the type named, with the message.
fn helper_throw(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    let message = super::builtin_string(vm, &arg(args, 1))?;
    let kind = super::builtin_string(vm, &arg(args, 0))?;
    Err(match kind.as_str() {
        "RangeError" => vm.range_error(&message),
        "InvalidData" => vm.invalid_data(&message),
        _ => vm.type_error(&message),
    })
}

/// The natives `from_async_code` binds, which a snapshot saves by position.
pub(crate) fn snapshot_natives() -> [(&'static str, crate::vm::NativeFn); 2] {
    [
        ("helper_callback", helper_callback),
        ("helper_throw", helper_throw),
    ]
}

/// The step of `Array.from` over an array-like value with a mapper: the slots are the mapper, its receiver, the
/// source, its length, the next index, whether the source has indexes to read, and the result.
pub(crate) fn from_like_step(vm: &mut Vm, fr: Frame, input: Input) -> Result<Step, Value> {
    let out = fr.slot(vm, 6).obj().unwrap_or(0);
    let mut i = fr.index(vm, 4);
    match input {
        Input::Returned(r) => {
            vm.heap.mark_contained_slot(r);
            if let Kind::Array(items) = &mut vm.heap[out as usize].kind {
                items.push(r);
            }
            fuel::step(vm);
            i += 1;
            fr.set_index(vm, 4, i);
        }
        Input::Threw(e) => return Err(e),
        Input::Start | Input::Finished(_) => {}
    }
    if i >= fr.index(vm, 3) {
        vm.bytecode_builtin();
        return Ok(Step::Done(Value::Obj(out)));
    }
    let v = match fr.get(vm, 5) {
        Value::Bool(true) => {
            let src = fr.get(vm, 2);
            vm.get_elem(&src, &Value::Num(i as f64))?
        }
        _ => Value::Undef,
    };
    let (f, this_arg) = (fr.slot(vm, 0), fr.slot(vm, 1));
    fr.call_slots(vm, f, this_arg, [Slot::pack(v), Slot::index(i)])
}

fn a_push(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    if args.len() == 1
        && let Value::Obj(id) = this
        && vm.heap[id as usize].flags == 0
        && matches!(vm.heap[id as usize].kind, Kind::Array(_))
    {
        charge_growth(vm, 1);
        let val = args[0];
        if val.may_hold_obj() {
            vm.reject_circular(id, &val, "Array.push result")?;
            vm.heap.mark_contained(val);
        }
        if let Kind::Array(items) = &mut vm.heap[id as usize].kind {
            if items.len() >= vm.gc.max_array_len as usize {
                return Err(vm.range_error("Invalid array length."));
            }
            items.push(Slot::pack(val));
            return Ok(Value::Num(items.len() as f64));
        }
    }
    let id = arr_id(vm, &this, callee)?;
    check_mutable(vm, id, Some(args.len() as i64))?;
    charge_growth(vm, args.len() as i64);
    for a in args {
        if a.may_hold_obj() {
            vm.reject_circular(id, a, "Array.push result")?;
            vm.heap.mark_contained(*a);
        }
    }
    if is_sparse(vm, id) {
        return push_sparse(vm, id, args);
    }
    let max = vm.gc.max_array_len as usize;
    let items = array_items(vm, id)?;
    if items.len().saturating_add(args.len()) > max {
        return Err(vm.range_error("Invalid array length."));
    }
    items.extend(args.iter().copied().map(Slot::pack));
    Ok(Value::Num(items.len() as f64))
}

/// Slow path for pushing a single value onto an array (`HostCtx::array_push`): enforces
/// frozen/sealed/non-extensible checks, circularity checks, heap metering, and sparse push with
/// exact `Array.prototype.push` semantics.
#[cold]
#[inline(never)]
pub(crate) fn push_slow(vm: &mut Vm, id: Id, val: Value) -> Res {
    check_mutable(vm, id, Some(1))?;
    vm.reject_circular(id, &val, "Array.push result")?;
    vm.heap.mark_contained(val);
    if vm.heap_meter.is_some() {
        vm.charge_elements(1);
    }
    if vm.heap.marking {
        vm.gc_shade_value(val);
    }
    if is_sparse(vm, id) {
        return push_sparse(vm, id, &[val]);
    }
    let max = vm.gc.max_array_len as usize;
    let items = array_items(vm, id)?;
    if items.len() >= max {
        return Err(vm.range_error("Invalid array length."));
    }
    items.push(Slot::pack(val));
    Ok(Value::Num(items.len() as f64))
}

/// `push` on a sparse array: each value is a far element, up to the largest length an array may have.
fn push_sparse(vm: &mut Vm, id: Id, args: &[Value]) -> Res {
    let n = len(vm, id);
    if (n as u64) + (args.len() as u64) > u32::MAX as u64 {
        // As the reference's host words it: one value and several take different paths there.
        return Err(vm.range_error(if args.len() == 1 {
            "Length exceeded the maximum array length"
        } else {
            "Invalid array length"
        }));
    }
    for (k, v) in args.iter().enumerate() {
        let key = vm.atoms.intern(&(n + k).to_string());
        vm.set_obj(id, key, *v)?;
    }
    Ok(Value::Num((n + args.len()) as f64))
}

fn a_pop(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    let id = arr_id(vm, &this, callee)?;
    if is_sparse(vm, id) {
        check_mutable(vm, id, Some(-1))?;
        let n = len(vm, id);
        let last = vm.atoms.intern(&(n - 1).to_string());
        let v = item(vm, id, n - 1);
        let lk = vm.names.length;
        let o = &mut vm.heap[id as usize];
        o.props.remove(last, &vm.shapes);
        o.props
            .insert(lk, Value::Num((n - 1) as f64), 0, &mut vm.shapes);
        return Ok(v);
    }
    Ok(undef_slot(
        items_mut(vm, id, Some(-1))?.pop().unwrap_or_default(),
    ))
}

fn a_shift(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    let id = dense_id(vm, &this, callee)?;
    let items = items_mut(vm, id, Some(-1))?;
    if items.is_empty() {
        return Ok(Value::Undef);
    }
    Ok(undef_slot(items.remove(0)))
}

fn a_unshift(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = dense_id(vm, &this, callee)?;
    check_mutable(vm, id, Some(args.len() as i64))?;
    if len(vm, id).saturating_add(args.len()) > vm.gc.max_array_len as usize {
        return Err(vm.range_error("Invalid array length"));
    }
    charge_growth(vm, args.len() as i64);
    for a in args {
        if a.may_hold_obj() {
            vm.reject_circular(id, a, "Array.unshift result")?;
            vm.heap.mark_contained(*a);
        }
    }
    let items = array_items(vm, id)?;
    items.splice(0..0, args.iter().copied().map(Slot::pack));
    Ok(Value::Num(items.len() as f64))
}

fn a_slice(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = arr_id(vm, &this, callee)?;
    integers(vm, args, &[0, 1], |vm, args| {
        let n = len(vm, id);
        let s = to_index(vm, &arg(args, 0), n, 0)?;
        let e = to_index(vm, &arg(args, 1), n, n)?;
        if s >= e {
            return Ok(vm.new_array(Vec::new()));
        }
        if is_sparse(vm, id) {
            return slice_sparse(vm, id, s, e);
        }
        let out = items(vm, id)[s..e].to_vec();
        Ok(vm.new_array_marked_slots(out))
    })
}

/// `slice` of a sparse array: the elements it holds in the range, with holes between them.
fn slice_sparse(vm: &mut Vm, id: Id, s: usize, e: usize) -> Res {
    if e - s > vm.gc.max_array_len as usize {
        return Err(vm.range_error("Invalid array length."));
    }
    let mut out = crate::heap::slots_uninit(vm, e - s)?;
    let dense = items(vm, id);
    for (i, &v) in dense.iter().enumerate().take(e).skip(s) {
        out[i - s] = v;
    }
    for (i, v) in vm.sparse_tail(id) {
        if (s..e).contains(&i) {
            out[i - s] = Slot::pack(v);
        }
    }
    Ok(vm.new_array_marked_slots(out))
}

fn splice_args(vm: &mut Vm, args: &[Value], n: usize) -> Result<(usize, usize), Value> {
    let start = to_index(vm, &arg(args, 0), n, 0)?;
    let count = match args.len() {
        0 => 0,
        1 => n - start,
        _ => (to_integer(vm.number_of(&args[1])?).max(0.0) as usize).min(n - start),
    };
    Ok((start, count))
}

fn a_splice(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = dense_id(vm, &this, callee)?;
    integers(vm, args, &[0, 1], |vm, args| {
        let n = len(vm, id);
        let (start, count) = splice_args(vm, args, n)?;
        if (n - count).saturating_add(args.len().saturating_sub(2)) > vm.gc.max_array_len as usize {
            return Err(vm.range_error("Invalid array length"));
        }
        let insert: Vec<Value> = args.iter().skip(2).cloned().collect();
        for a in &insert {
            if a.may_hold_obj() {
                vm.reject_circular(id, a, "Array.splice result")?;
                vm.heap.mark_contained(*a);
            }
        }
        let growth = insert.len() as i64 - count as i64;
        charge_growth(vm, growth);
        let items = items_mut(vm, id, Some(growth))?;
        let removed: Vec<Slot> = items
            .splice(start..start + count, insert.into_iter().map(Slot::pack))
            .collect();
        Ok(vm.new_array_marked_slots(removed))
    })
}

fn a_to_spliced(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = dense_id(vm, &this, callee)?;
    integers(vm, args, &[0, 1], |vm, args| {
        let n = len(vm, id);
        let (start, count) = splice_args(vm, args, n)?;
        if (n - count).saturating_add(args.len().saturating_sub(2)) > vm.gc.max_array_len as usize {
            return Err(vm.range_error("Invalid array length"));
        }
        let mut out = crate::ops::without_holes_slots(items(vm, id));
        if args.len() > 2 {
            vm.heap.mark_contained_slice(&args[2..]);
        }
        out.splice(
            start..start + count,
            args.iter().skip(2).copied().map(Slot::pack),
        );
        Ok(vm.new_array_marked_slots(out))
    })
}

fn a_concat(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    if let Value::Obj(id) = this
        && vm.heap[id as usize].flags == 0
        && let Kind::Array(head) = &vm.heap[id as usize].kind
    {
        let mut total = head.len();
        let mut fast = true;
        for a in args {
            if let Value::Obj(o) = *a {
                let obj = &vm.heap[o as usize];
                if let Kind::Array(src) = &obj.kind {
                    if obj.flags != 0 {
                        fast = false;
                        break;
                    }
                    total = total.saturating_add(src.len());
                } else {
                    total = total.saturating_add(1);
                }
            } else {
                total = total.saturating_add(1);
            }
        }
        if fast {
            if total > vm.gc.max_array_len as usize {
                return Err(vm.range_error("Invalid array length."));
            }
            let mut out = Vec::with_capacity(total);
            out.extend_from_slice(items(vm, id));
            for a in args {
                if let Value::Obj(o) = *a
                    && let Kind::Array(src) = &vm.heap[o as usize].kind
                {
                    out.extend_from_slice(src);
                } else {
                    if a.may_hold_obj() {
                        vm.heap.mark_contained(*a);
                    }
                    out.push(Slot::pack(*a));
                }
            }
            return Ok(vm.new_array_marked_slots(out));
        }
    }
    let id = dense_id(vm, &this, callee)?;
    if items(vm, id).len() > vm.gc.max_array_len as usize {
        return Err(vm.range_error("Invalid array length."));
    }
    let mut out = items(vm, id).to_vec();
    for a in args {
        match a {
            Value::Obj(o) if matches!(vm.heap[*o as usize].kind, Kind::Array(_)) => {
                vm.densify(*o)?;
                out.extend_from_slice(items(vm, *o));
            }
            v => {
                vm.heap.mark_contained(*v);
                out.push(Slot::pack(*v));
            }
        }
        if out.len() > vm.gc.max_array_len as usize {
            return Err(vm.range_error("Invalid array length."));
        }
    }
    Ok(vm.new_array_marked_slots(out))
}

pub fn join(vm: &mut Vm, id: Id, sep: &str, seen: &mut Vec<Id>) -> Result<String, Value> {
    if seen.contains(&id) {
        return Ok(String::new());
    }
    seen.push(id);
    vm.densify(id)?;
    let mut out = String::new();
    let n = len(vm, id);
    for i in 0..n {
        super::budget_point(vm, i, 1023)?;
        if i > 0 {
            out.push_str(sep);
        }
        match items(vm, id).get(i).copied().unwrap_or_default().get() {
            Value::Undef | Value::Null | Value::Uninit => {}
            Value::Str(s) => out.push_str(vm.text(s)),
            Value::Num(x) => crate::value::write_num(&mut out, x),
            Value::Obj(o) if matches!(vm.heap[o as usize].kind, Kind::Array(_)) => {
                let s = join(vm, o, ",", seen)?;
                out.push_str(&s);
            }
            v => {
                let t = vm.string_of(&v)?;
                out.push_str(vm.text(t));
            }
        }
        if out.len() > crate::ops::MAX_STRING_LEN {
            return Err(vm.range_error("Invalid string length"));
        }
    }
    seen.pop();
    Ok(out)
}

fn a_join(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = arr_id(vm, &this, callee)?;
    let sep = match arg(args, 0) {
        Value::Undef => vm.static_str(","),
        v => v,
    };
    joined(vm, id, Some(sep))
}

/// Whether `f` is the arrays' `toString` or `join`, which convert each element.
pub(crate) fn is_join(vm: &Vm, f: &Value) -> bool {
    let Value::Obj(id) = *f else { return false };
    matches!(vm.heap[id as usize].kind, Kind::Native { f, .. }
        if std::ptr::fn_addr_eq(f, a_to_string as crate::vm::NativeFn) || std::ptr::fn_addr_eq(f, a_join as crate::vm::NativeFn))
}

/// The reference's `toString`: the receiver's `join`, called as `call` calls it, or `Object.prototype.toString`'s
/// result when it has none.
fn a_to_string(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    let readable = match this {
        Value::Obj(id) => !vm.is_namespace(id),
        Value::Str(_)
        | Value::Num(_)
        | Value::Big(_)
        | Value::Bool(_)
        | Value::Sym(_)
        | Value::Token(_) => true,
        _ => false,
    };
    if !readable {
        return Err(vm.type_error("Array.prototype.toString called on null or undefined."));
    }
    let jk = vm.atoms.intern_static("join");
    let join = vm.reading(|vm| vm.get(&this, jk))?;
    if vm.reads_pending() {
        return Ok(Value::Undef);
    }
    if vm.type_of(&join) != "function" {
        let t = format!("[object {}]", super::object::class_tag(vm, &this));
        return Ok(vm.static_str(&t));
    }
    let join = super::require_callback(vm, &join, "Array.prototype.toString")?;
    if is_builtin_join(vm, &join) {
        // The built-in `join`, called here: the call costs a native's fifty, which the reference spends before it
        // runs, as `toString`'s own.
        if vm.host.meter.counted {
            fuel::native(vm);
        }
        return a_join(vm, this, &[], callee);
    }
    super::object::invoke(vm, callee, join, this, &[])
}

/// Whether `f` is the arrays' built-in `join`.
pub(crate) fn is_builtin_join(vm: &Vm, f: &Value) -> bool {
    let Value::Obj(id) = *f else { return false };
    matches!(vm.heap[id as usize].kind, Kind::Native { f, .. }
        if std::ptr::fn_addr_eq(f, a_join as crate::vm::NativeFn))
}

/// Whether `f` is the arrays' built-in `toString`.
pub(crate) fn is_builtin_to_string(vm: &Vm, f: &Value) -> bool {
    let Value::Obj(id) = *f else { return false };
    matches!(vm.heap[id as usize].kind, Kind::Native { f, .. }
        if std::ptr::fn_addr_eq(f, a_to_string as crate::vm::NativeFn))
}

/// The reference's `join` and `toString`: the separator (`join`'s) and the elements, holes and nullish ones as "",
/// are one list of conversions with the string hint (see `fuel::Conversions`), then joined. An element that is an
/// array converts through its own `toString`, as any object does.
fn joined(vm: &mut Vm, id: Id, sep: Option<Value>) -> Res {
    vm.densify(id)?;
    if !sep.as_ref().is_some_and(|v| matches!(v, Value::Obj(_)))
        && !items(vm, id).iter().any(|s| s.obj().is_some())
    {
        let sep = match sep {
            Some(v) => {
                let t = vm.string_of(&v)?;
                vm.text(t).to_owned()
            }
            None => ",".to_owned(),
        };
        if items(vm, id).iter().any(|s| s.is_big()) {
            let list: Vec<Value> = items(vm, id).iter().map(|s| s.get()).collect();
            check_join_length(vm, &list, &sep)?;
        }
        let s = join(vm, id, &sep, &mut Vec::new())?;
        return Ok(vm.string_val(s));
    }
    let empty = vm.static_str("");
    let mut list: Vec<Value> = sep.into_iter().collect();
    let parts = list.len();
    list.extend(items(vm, id).iter().map(|&s| {
        if s.is_nullish() || s.is_uninit() {
            empty
        } else {
            s.get()
        }
    }));
    let mut c = fuel::Conversions::default();
    c.convert(vm, &[Hint::String], &mut list, false)?;
    let sep = match parts {
        0 => ",".to_owned(),
        _ => {
            let t = vm.string_of(&list[0])?;
            vm.text(t).to_owned()
        }
    };
    check_join_length(vm, &list[parts..], &sep)?;
    let mut out = String::new();
    for (i, v) in list[parts..].iter().enumerate() {
        if i > 0 {
            out.push_str(&sep);
        }
        let t = vm.string_of(v)?;
        out.push_str(vm.text(t));
        if out.len() > crate::ops::MAX_STRING_LEN {
            return Err(vm.range_error("Invalid string length"));
        }
    }
    let r = Ok(vm.string_val(out));
    c.finish(vm, r)
}

/// The reference's `joinText` bound: with a BigInt among the elements, whose decimal text takes long to make near the
/// size cap, a join refuses a result too long before it converts any, its length estimated from the BigInts' bits.
fn check_join_length(vm: &mut Vm, list: &[Value], sep: &str) -> Result<(), Value> {
    if !list.iter().any(|v| matches!(v, Value::Big(_))) {
        return Ok(());
    }
    let sep = sep.encode_utf16().count() as f64;
    let mut total = -sep;
    for v in list {
        total += sep
            + match v {
                // At most this many characters, sign included.
                Value::Big(b) => {
                    let hex = vm.big(*b).bits().div_ceil(4).max(1) as f64;
                    (hex * 4.0 * std::f64::consts::LOG10_E * std::f64::consts::LN_2).floor() + 2.0
                }
                Value::Str(s) => vm.atoms.sref(*s).len16() as f64,
                _ => 0.0,
            };
    }
    if total > crate::ops::MAX_STRING_LEN as f64 {
        return Err(vm.range_error("Invalid string length"));
    }
    Ok(())
}

/// The arguments at `positions` as the reference's `optNumber` reads them before `body` does: an object converts
/// without consulting its own methods (`coerceToNumber`), so it is no number unless it is an array or a Date.
fn integers(
    vm: &mut Vm,
    args: &[Value],
    positions: &[usize],
    body: impl FnOnce(&mut Vm, &[Value]) -> Res,
) -> Res {
    if !positions
        .iter()
        .any(|&p| matches!(args.get(p), Some(Value::Obj(_))))
    {
        return body(vm, args);
    }
    let mut converted = args.to_vec();
    for &p in positions {
        if let Some(v @ Value::Obj(_)) = args.get(p) {
            converted[p] = Value::Num(super::builtin_number(vm, v)?);
        }
    }
    body(vm, &converted)
}

fn a_to_locale_string(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    fuel::method(vm);
    let id = dense_id(vm, &this, callee)?;
    fuel::native(vm);
    let empty = vm.static_str("");
    let op = crate::native::NativeOp::ToLocaleString;
    vm.enter_native(
        op,
        callee,
        Value::Obj(id),
        &[
            empty,
            Value::Num(0.0),
            Value::Num(0.0),
            arg(args, 0),
            arg(args, 1),
        ],
    )
}

/// The step of `toLocaleString`: the slots are the text so far, the next index, whether a result is being
/// converted by a call, and the locales and options.
pub(crate) fn to_locale_string_step(vm: &mut Vm, fr: Frame, input: Input) -> Result<Step, Value> {
    let id = fr.this_slot(vm).obj().unwrap_or(0);
    let mut i = fr.index(vm, 1);
    match input {
        Input::Returned(r) => {
            let r = r.get();
            let converted = fr.index(vm, 2) == 1;
            fr.set_index(vm, 2, 0);
            if !converted && vm.converts_by_call(&r, Hint::String) {
                fr.set_index(vm, 2, 1);
                return fr.convert(vm, r, Hint::String);
            }
            let s = vm.string_of(&r)?;
            fuel::native(vm);
            let out = fr.get(vm, 0);
            let Value::Str(o) = out else {
                return Ok(Step::Done(out));
            };
            if vm.text(o).len() + vm.text(s).len() > crate::ops::MAX_STRING_LEN {
                return Err(vm.range_error("Invalid string length"));
            }
            let joined = vm.concat_strs(&[o, s]);
            fr.set(vm, 0, joined);
            i += 1;
            fuel::step(vm);
        }
        Input::Threw(e) => return Err(e),
        Input::Start | Input::Finished(_) => {}
    }
    let key = vm.atoms.intern_static("toLocaleString");
    while i < len(vm, id) {
        if i > 0
            && let Value::Str(o) = fr.get(vm, 0)
        {
            let comma = vm.static_id(",");
            let joined = vm.concat_strs(&[o, comma]);
            fr.set(vm, 0, joined);
        }
        let item = read(vm, id, i);
        if !item.is_nullish() {
            let f = vm.get(&item, key)?;
            fr.set_index(vm, 1, i);
            // Every element's `toLocaleString` gets the locales and options, as the reference passes them.
            let (locales, options) = (fr.slot(vm, 3), fr.slot(vm, 4));
            return fr.call_slots(vm, Slot::pack(f), Slot::pack(item), [locales, options]);
        }
        i += 1;
        fuel::step(vm);
    }
    vm.bytecode_builtin();
    Ok(Step::Done(fr.get(vm, 0)))
}

#[inline(always)]
fn labels_live(vm: &Vm) -> bool {
    #[cfg(feature = "labels")]
    {
        vm.labels_live()
    }
    #[cfg(not(feature = "labels"))]
    {
        let _ = vm;
        false
    }
}

/// Searches `slice[from..]` forward directly over packed `Slot`s without `Slot -> Value` unpacking.
///
/// Returns `Ok(Some(idx))` on match, `Ok(None)` on definitive miss, or `Err(bail_at)` when a hole
/// (`Slot::UNINIT`) or labeled slot (`s.is_lbl()`) is encountered so the caller can resume from
/// `bail_at` on the slow path.
fn slot_find_fwd(
    vm: &Vm,
    slice: &[Slot],
    from: usize,
    x: Value,
    same_value_zero: bool,
) -> Result<Option<usize>, usize> {
    if from >= slice.len() {
        return Ok(None);
    }
    if x.is_lbl() || matches!(x, Value::Uninit) {
        return Err(from);
    }
    let tail = &slice[from..];
    match x {
        Value::Num(num) if num.is_nan() => {
            if !same_value_zero {
                // Under StrictEq, NaN never matches anything, unless live labels require visiting
                // labeled elements to record their labels via `compare_labeled`.
                if labels_live(vm) {
                    return Err(from);
                }
                return Ok(None);
            }
            let target = Slot::num(f64::NAN);
            for (offset, &s) in tail.iter().enumerate() {
                if s == target {
                    return Ok(Some(from + offset));
                }
                if s.is_uninit() || s.is_lbl() {
                    return Err(from + offset);
                }
            }
            Ok(None)
        }
        Value::Num(0.0) => {
            // Both +0.0 (0x0000_0000_0000_0000) and -0.0 (0x8000_0000_0000_0000) shift left to 0;
            // no other number or tagged `Slot` does.
            for (offset, &s) in tail.iter().enumerate() {
                if (s.0 << 1) == 0 {
                    return Ok(Some(from + offset));
                }
                if s.is_uninit() || s.is_lbl() {
                    return Err(from + offset);
                }
            }
            Ok(None)
        }
        Value::Str(x_id) => {
            let target = Slot::pack(x);
            let needle = vm.atoms.get(x_id);
            for (offset, &s) in tail.iter().enumerate() {
                if s == target {
                    return Ok(Some(from + offset));
                }
                if let Some(sid) = s.str_id() {
                    if vm.atoms.get(sid) == needle {
                        return Ok(Some(from + offset));
                    }
                    continue;
                }
                if s.is_uninit() || s.is_lbl() {
                    return Err(from + offset);
                }
            }
            Ok(None)
        }
        Value::Token(t) if (t & !crate::value::TOKEN_MASK) != 0 => Err(from),
        _ => {
            let target = Slot::pack(x);
            for (offset, &s) in tail.iter().enumerate() {
                if s == target {
                    return Ok(Some(from + offset));
                }
                if s.is_uninit() || s.is_lbl() {
                    return Err(from + offset);
                }
            }
            Ok(None)
        }
    }
}

/// Searches `slice[..=end]` backward directly over packed `Slot`s using `StrictEq`.
///
/// Returns `Ok(Some(idx))` on match, `Ok(None)` on definitive miss, or `Err(bail_at)` when a hole
/// (`Slot::UNINIT`) or labeled slot (`s.is_lbl()`) is encountered at `bail_at`.
fn slot_find_rev(vm: &Vm, slice: &[Slot], end: usize, x: Value) -> Result<Option<usize>, usize> {
    if slice.is_empty() {
        return Ok(None);
    }
    let end = end.min(slice.len() - 1);
    if x.is_lbl() || matches!(x, Value::Uninit) {
        return Err(end);
    }
    let prefix = &slice[..=end];
    match x {
        Value::Num(num) if num.is_nan() => {
            if labels_live(vm) {
                return Err(end);
            }
            Ok(None)
        }
        Value::Num(0.0) => {
            for (i, &s) in prefix.iter().enumerate().rev() {
                if (s.0 << 1) == 0 {
                    return Ok(Some(i));
                }
                if s.is_uninit() || s.is_lbl() {
                    return Err(i);
                }
            }
            Ok(None)
        }
        Value::Str(x_id) => {
            let target = Slot::pack(x);
            let needle = vm.atoms.get(x_id);
            for (i, &s) in prefix.iter().enumerate().rev() {
                if s == target {
                    return Ok(Some(i));
                }
                if let Some(sid) = s.str_id() {
                    if vm.atoms.get(sid) == needle {
                        return Ok(Some(i));
                    }
                    continue;
                }
                if s.is_uninit() || s.is_lbl() {
                    return Err(i);
                }
            }
            Ok(None)
        }
        Value::Token(t) if (t & !crate::value::TOKEN_MASK) != 0 => Err(end),
        _ => {
            let target = Slot::pack(x);
            for (i, &s) in prefix.iter().enumerate().rev() {
                if s == target {
                    return Ok(Some(i));
                }
                if s.is_uninit() || s.is_lbl() {
                    return Err(i);
                }
            }
            Ok(None)
        }
    }
}

fn a_reverse(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    if let Value::Obj(id) = this
        && !vm.heap.marking
    {
        let obj = &vm.heap[id as usize];
        if obj.flags == 0
            && let Kind::Array(items) = &obj.kind
        {
            let n = items.len();
            if n > 1
                && let Kind::Array(slots) = &mut vm.heap[id as usize].kind
            {
                slots.reverse();
            }
            return Ok(this);
        }
    }
    let id = dense_id(vm, &this, callee)?;
    // Fewer than two items means no writes at all, so a frozen one-item array reverses fine.
    if len(vm, id) > 1 {
        items_mut(vm, id, None)?.reverse();
    }
    Ok(this)
}

fn a_to_reversed(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    let id = if let Value::Obj(id) = this
        && vm.heap[id as usize].flags == 0
        && matches!(vm.heap[id as usize].kind, Kind::Array(_))
    {
        id
    } else {
        dense_id(vm, &this, callee)?
    };
    let out: Vec<Slot> = items(vm, id)
        .iter()
        .rev()
        .map(|&s| if s.is_uninit() { Slot::UNDEF } else { s })
        .collect();
    Ok(vm.new_array_marked_slots(out))
}

fn a_index_of(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = arr_id(vm, &this, callee)?;
    let x = arg(args, 0);
    let n = len(vm, id);
    // An empty array answers before fromIndex converts.
    if n == 0 {
        return Ok(Value::Num(-1.0));
    }
    integers(vm, args, &[1], |vm, args| {
        let n = len(vm, id);
        let from = to_index(vm, &arg(args, 1), n, 0)?;
        if from >= n {
            return Ok(Value::Num(-1.0));
        }
        let sparse = is_sparse(vm, id);
        let slice = items(vm, id);
        let r = if !sparse {
            match slot_find_fwd(vm, slice, from, x, false) {
                Ok(found) => found,
                Err(bail_at) => slice
                    .iter()
                    .enumerate()
                    .skip(bail_at)
                    .find(|(_, s)| !s.is_uninit() && vm.strict_eq(&s.get(), &x))
                    .map(|(i, _)| i),
            }
        } else {
            let r = slice
                .iter()
                .enumerate()
                .skip(from)
                .find(|(_, s)| !s.is_uninit() && vm.strict_eq(&s.get(), &x))
                .map(|(i, _)| i);
            // A sparse array's far elements come after its items.
            r.or_else(|| {
                vm.sparse_tail(id)
                    .into_iter()
                    .find(|(i, v)| *i >= from && *i < n && vm.strict_eq(v, &x))
                    .map(|(i, _)| i)
            })
        };
        Ok(Value::Num(r.map_or(-1.0, |i| i as f64)))
    })
}

fn a_last_index_of(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = arr_id(vm, &this, callee)?;
    let x = arg(args, 0);
    let n = len(vm, id);
    if n == 0 {
        return Ok(Value::Num(-1.0));
    }
    integers(vm, args, &[1], |vm, args| {
        let n = len(vm, id);
        let from = if args.len() > 1 {
            let k = to_integer(vm.number_of(&args[1])?);
            if k < 0.0 {
                n as f64 + k
            } else {
                k.min(n as f64 - 1.0)
            }
        } else {
            n as f64 - 1.0
        };
        if from < 0.0 {
            return Ok(Value::Num(-1.0));
        }
        let from = from as usize;
        let slice = items(vm, id);
        if !is_sparse(vm, id) {
            let r = match slot_find_rev(vm, slice, from, x) {
                Ok(found) => found,
                Err(bail_at) => (0..=bail_at)
                    .rev()
                    .find(|&i| !slice[i].is_uninit() && vm.strict_eq(&slice[i].get(), &x)),
            };
            return Ok(Value::Num(r.map_or(-1.0, |i| i as f64)));
        }
        let tail = vm.sparse_tail(id);
        let far = tail
            .iter()
            .rev()
            .find(|(i, v)| *i <= from && vm.strict_eq(v, &x))
            .map(|(i, _)| *i);
        let r = far.or_else(|| {
            (0..=from.min(slice.len().saturating_sub(1)))
                .rev()
                .find(|i| {
                    slice
                        .get(*i)
                        .is_some_and(|s| !s.is_uninit() && vm.strict_eq(&s.get(), &x))
                })
        });
        Ok(Value::Num(r.map_or(-1.0, |i| i as f64)))
    })
}

fn a_includes(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = arr_id(vm, &this, callee)?;
    let x = arg(args, 0);
    let n = len(vm, id);
    if n == 0 {
        return Ok(Value::Bool(false));
    }
    integers(vm, args, &[1], |vm, args| {
        let n = len(vm, id);
        let from = to_index(vm, &arg(args, 1), n, 0)?;
        if is_sparse(vm, id) {
            return Ok(Value::Bool(includes_sparse(vm, id, &x, from, n)));
        }
        let slice = items(vm, id);
        let found = match slot_find_fwd(vm, slice, from, x, true) {
            Ok(hit) => hit.is_some(),
            Err(bail_at) => slice
                .iter()
                .skip(bail_at)
                .any(|&s| vm.same_value_zero(&undef_slot(s), &x)),
        };
        Ok(Value::Bool(found))
    })
}

/// `includes` on a sparse array: its elements from `from`, and its holes, which read as undefined.
fn includes_sparse(vm: &Vm, id: Id, x: &Value, from: usize, n: usize) -> bool {
    let dense = items(vm, id);
    let tail = vm.sparse_tail(id);
    let mut held = 0;
    for &s in dense.iter().skip(from) {
        if !s.is_uninit() {
            held += 1;
        }
        if vm.same_value_zero(&undef_slot(s), x) {
            return true;
        }
    }
    for (i, v) in &tail {
        if *i >= from && *i < n {
            held += 1;
            if vm.same_value_zero(v, x) {
                return true;
            }
        }
    }
    matches!(x, Value::Undef) && held < n.saturating_sub(from)
}

/// The back-edges the reference's loop spends on the holes from `walked` up to `to`, which a sparse array's visit
/// skips here.
fn holes(vm: &mut Vm, walked: &mut usize, to: usize) {
    if to > *walked {
        vm.fuel_steps(to - *walked);
        *walked = to;
    }
}

// The callback methods run as native frames (see `native.rs`): each checks its receiver and callback as the reference's
// prelude function does, then its frame calls the callback once per index. The slots of an `each` frame:
const EACH_F: usize = 0;
const EACH_THIS: usize = 1;
const EACH_N: usize = 2;
/// The position in the walk: an index, or for a sparse array a position in `EACH_ORDER`.
const EACH_K: usize = 3;
/// A sparse array's visit order (see `visit_order`) as an array of indexes, or `undefined`.
const EACH_ORDER: usize = 4;
/// The positions the reference's loop has passed, holes included (see `holes`).
const EACH_WALKED: usize = 5;
/// `map`'s and `filter`'s result.
const EACH_OUT: usize = 6;
const EACH_MODE: usize = 7;
/// The element and index of the call that is running.
const EACH_V: usize = 8;
const EACH_I: usize = 9;

const FOR_EACH: usize = 0;
const MAP: usize = 1;
const FILTER: usize = 2;
const SOME: usize = 3;
const EVERY: usize = 4;
/// The find methods visit every index below the starting length, holes included, reading each element live.
const FIND: usize = 5;
const FIND_INDEX: usize = 6;
const FIND_LAST: usize = 7;
const FIND_LAST_INDEX: usize = 8;

/// Starts a callback method on the array `id`, once `fuel::method` and the receiver check are spent: the rest of the
/// prologue of the reference's `findItem`, `forEachItem`, `mapItems`, `filterItems` or `testItems` (see `fuel.rs`).
fn each_start(
    vm: &mut Vm,
    id: Id,
    callee: Id,
    args: &[Value],
    mode: usize,
    name: &str,
    out: Value,
) -> Res {
    fuel::receiver_then_loop(vm);
    let f = callback(vm, args, name)?;
    fuel::native(vm);
    let n = len(vm, id);
    let order = match mode >= FIND {
        true => None,
        false => visit_order(vm, id, n),
    };
    let order = match order {
        Some(o) => vm.new_array(o.into_iter().map(|i| Value::Num(i as f64)).collect()),
        None => Value::Undef,
    };
    let zero = Value::Num(0.0);
    vm.enter_native(
        crate::native::NativeOp::ArrayEach,
        callee,
        Value::Obj(id),
        &[
            f,
            arg(args, 1),
            Value::Num(n as f64),
            zero,
            order,
            zero,
            out,
            Value::Num(mode as f64),
            Value::Undef,
            zero,
        ],
    )
}

/// The step of an `each` frame. Its slots stay packed: a callback runs per step, so this is the callback methods'
/// loop.
pub(crate) fn each_step(vm: &mut Vm, fr: Frame, input: Input) -> Result<Step, Value> {
    let mode = fr.index(vm, EACH_MODE);
    let order = fr.slot(vm, EACH_ORDER).obj();
    let mut k = fr.index(vm, EACH_K);
    match input {
        Input::Start => {}
        Input::Returned(r) => {
            let i = fr.index(vm, EACH_I);
            // A callback's labeled answer decides where `some`, `every` and the `find` methods stop, and what `filter`
            // keeps (`label_vm.rs`).
            #[cfg(feature = "labels")]
            let r = if mode >= FILTER && r.is_lbl() {
                Slot::pack(vm.callback_decides(r.get(), each_name(mode))?)
            } else {
                r
            };
            if mode != FOR_EACH
                && let Some(done) = each_visit(vm, fr, mode, i, r)
            {
                vm.bytecode_builtin();
                return Ok(Step::Done(done));
            }
            fuel::step(vm);
            if order.is_some() {
                fr.set_index(vm, EACH_WALKED, i + 1);
            }
            k += 1;
        }
        Input::Threw(e) => return Err(e),
        Input::Finished(_) => {}
    }
    let this = fr.this_slot(vm);
    let Some(id) = this.obj() else {
        return Ok(Step::Done(Value::Undef));
    };
    let n = fr.index(vm, EACH_N);
    if mode >= FIND {
        if k >= n {
            vm.bytecode_builtin();
            return Ok(Step::Done(each_end(vm, fr, mode)));
        }
        let i = if mode >= FIND_LAST { n - 1 - k } else { k };
        let v = read(vm, id, i);
        return each_call(vm, fr, this, k, i, v);
    }
    let Some(order) = order else {
        while k < n {
            if let Some(v) = present(vm, id, k) {
                return each_call(vm, fr, this, k, k, v);
            }
            fuel::step(vm);
            k += 1;
        }
        vm.bytecode_builtin();
        return Ok(Step::Done(each_end(vm, fr, mode)));
    };
    let mut walked = fr.index(vm, EACH_WALKED);
    while let Some(i) = items(vm, order).get(k).map(|v| v.as_num() as usize) {
        holes(vm, &mut walked, i);
        if let Some(v) = present(vm, id, i) {
            fr.set_index(vm, EACH_WALKED, walked);
            return each_call(vm, fr, this, k, i, v);
        }
        fuel::step(vm);
        walked = i + 1;
        k += 1;
    }
    holes(vm, &mut walked, n);
    vm.bytecode_builtin();
    Ok(Step::Done(each_end(vm, fr, mode)))
}

/// Calls the callback of an `each` frame at position `k` on element `i`.
#[inline(always)]
fn each_call(
    vm: &mut Vm,
    fr: Frame,
    this: Slot,
    k: usize,
    i: usize,
    v: Value,
) -> Result<Step, Value> {
    let v = Slot::pack(v);
    fr.set_index(vm, EACH_K, k);
    fr.set_slot(vm, EACH_V, v);
    fr.set_index(vm, EACH_I, i);
    let (f, this_arg) = (fr.slot(vm, EACH_F), fr.slot(vm, EACH_THIS));
    fr.call_slots(vm, f, this_arg, [v, Slot::index(i), this])
}

/// What the callback's result `r` on element `i` does: the method's result when it stops the walk.
#[inline]
fn each_visit(vm: &mut Vm, fr: Frame, mode: usize, i: usize, r: Slot) -> Option<Value> {
    match mode {
        MAP => {
            vm.heap.mark_contained_slot(r);
            if let Some(Kind::Array(out)) = fr
                .slot(vm, EACH_OUT)
                .obj()
                .map(|o| &mut vm.heap[o as usize].kind)
            {
                out[i] = r;
            }
            None
        }
        FILTER => {
            let r = r.get();
            let v = fr.slot(vm, EACH_V);
            if vm.truthy(&r)
                && let Some(Kind::Array(out)) = fr
                    .slot(vm, EACH_OUT)
                    .obj()
                    .map(|o| &mut vm.heap[o as usize].kind)
            {
                out.push(v);
            }
            None
        }
        SOME => vm.truthy(&r.get()).then_some(Value::Bool(true)),
        EVERY => (!vm.truthy(&r.get())).then_some(Value::Bool(false)),
        FIND | FIND_LAST => vm.truthy(&r.get()).then(|| fr.get(vm, EACH_V)),
        FIND_INDEX | FIND_LAST_INDEX => vm.truthy(&r.get()).then_some(Value::Num(i as f64)),
        _ => None,
    }
}

/// The built-in an `each` frame of `mode` runs, for a decision's detail.
#[cfg(feature = "labels")]
fn each_name(mode: usize) -> &'static str {
    match mode {
        FILTER => "Array.prototype.filter",
        SOME => "Array.prototype.some",
        EVERY => "Array.prototype.every",
        FIND => "Array.prototype.find",
        FIND_INDEX => "Array.prototype.findIndex",
        FIND_LAST => "Array.prototype.findLast",
        _ => "Array.prototype.findLastIndex",
    }
}

/// The result of an `each` frame that visited every index.
fn each_end(vm: &Vm, fr: Frame, mode: usize) -> Value {
    match mode {
        MAP | FILTER => fr.get(vm, EACH_OUT),
        SOME => Value::Bool(false),
        EVERY => Value::Bool(true),
        FIND_INDEX | FIND_LAST_INDEX => Value::Num(-1.0),
        _ => Value::Undef,
    }
}

fn each_method(
    vm: &mut Vm,
    this: Value,
    args: &[Value],
    callee: Id,
    mode: usize,
    name: &str,
) -> Res {
    fuel::method(vm);
    let id = arr_id(vm, &this, callee)?;
    each_start(vm, id, callee, args, mode, name, Value::Undef)
}

fn a_find(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    each_method(vm, this, args, callee, FIND, "Array.find")
}

fn a_find_index(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    each_method(vm, this, args, callee, FIND_INDEX, "Array.findIndex")
}

fn a_find_last(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    each_method(vm, this, args, callee, FIND_LAST, "Array.findLast")
}

fn a_find_last_index(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    each_method(
        vm,
        this,
        args,
        callee,
        FIND_LAST_INDEX,
        "Array.findLastIndex",
    )
}

fn a_some(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    each_method(vm, this, args, callee, SOME, "Array.some")
}

fn a_every(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    each_method(vm, this, args, callee, EVERY, "Array.every")
}

fn a_for_each(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    each_method(vm, this, args, callee, FOR_EACH, "Array.forEach")
}

fn a_filter(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    fuel::method(vm);
    let id = arr_id(vm, &this, callee)?;
    let out = vm.new_array(Vec::new());
    each_start(vm, id, callee, args, FILTER, "Array.filter", out)
}

fn a_map(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    fuel::method(vm);
    let id = arr_id(vm, &this, callee)?;
    if len(vm, id) > vm.gc.max_array_len as usize {
        return Err(vm.range_error("Invalid array length."));
    }
    // Skipped indexes stay holes.
    let out = vm.new_array_marked_slots(vec![Slot::UNINIT; len(vm, id)]);
    each_start(vm, id, callee, args, MAP, "Array.map", out)
}

// The slots of a `reduce` frame.
const RED_F: usize = 0;
/// How many positions the walk visits: every index, or a sparse array's visit order.
const RED_N: usize = 1;
const RED_K: usize = 2;
const RED_ORDER: usize = 3;
const RED_WALKED: usize = 4;
const RED_ACC: usize = 5;
const RED_REVERSE: usize = 6;
/// The array's length.
const RED_FULL: usize = 7;

fn reduce(vm: &mut Vm, this: Value, args: &[Value], callee: Id, reverse: bool) -> Res {
    fuel::method(vm);
    let id = arr_id(vm, &this, callee)?;
    fuel::receiver_then_loop(vm);
    let f = callback(
        vm,
        args,
        if reverse {
            "Array.reduceRight"
        } else {
            "Array.reduce"
        },
    )?;
    fuel::native(vm);
    let full = len(vm, id);
    let order = visit_order(vm, id, full);
    let n = order.as_ref().map_or(full, Vec::len);
    // The reference's loops walk every index, holes a sparse array skips here included: `walked` counts the
    // positions its loops have passed, from the end for `reduceRight`.
    let sparse = order.is_some();
    let mut walked = 0;
    let mut k = 0;
    let acc = if args.len() >= 2 {
        args[1]
    } else {
        loop {
            if k >= n {
                if sparse {
                    holes(vm, &mut walked, full);
                }
                let label = if reverse { "reduceRight" } else { "reduce" };
                return Err(vm.type_error(&format!(
                    "Array.{label} of an empty array with no initial value."
                )));
            }
            k += 1;
            let i = reduce_index(&order, n, reverse, k - 1);
            if sparse {
                let at = if reverse { full - 1 - i } else { i };
                holes(vm, &mut walked, at);
                walked = at + 1;
            }
            if let Some(v) = present(vm, id, i) {
                break v;
            }
            fuel::step(vm);
        }
    };
    let order = match order {
        Some(o) => vm.new_array(o.into_iter().map(|i| Value::Num(i as f64)).collect()),
        None => Value::Undef,
    };
    vm.enter_native(
        crate::native::NativeOp::ArrayReduce,
        callee,
        this,
        &[
            f,
            Value::Num(n as f64),
            Value::Num(k as f64),
            order,
            Value::Num(walked as f64),
            acc,
            Value::Num(reverse as u8 as f64),
            Value::Num(full as f64),
        ],
    )
}

/// The index at position `k` of a reduce's walk.
fn reduce_index(order: &Option<Vec<usize>>, n: usize, reverse: bool, k: usize) -> usize {
    let k = if reverse { n - 1 - k } else { k };
    match order {
        None => k,
        Some(o) => o[k],
    }
}

/// The step of a `reduce` frame, on packed slots as `each_step`.
pub(crate) fn reduce_step(vm: &mut Vm, fr: Frame, input: Input) -> Result<Step, Value> {
    match input {
        Input::Start => {}
        Input::Returned(r) => {
            fr.set_slot(vm, RED_ACC, r);
            fuel::step(vm);
        }
        Input::Threw(e) => return Err(e),
        Input::Finished(_) => {}
    }
    let this = fr.this_slot(vm);
    let Some(id) = this.obj() else {
        return Ok(Step::Done(Value::Undef));
    };
    let n = fr.index(vm, RED_N);
    let reverse = fr.index(vm, RED_REVERSE) != 0;
    let order = fr.slot(vm, RED_ORDER).obj();
    let mut k = fr.index(vm, RED_K);
    while k < n {
        let p = if reverse { n - 1 - k } else { k };
        let i = match order {
            None => p,
            Some(o) => items(vm, o).get(p).map_or(0, |v| v.as_num() as usize),
        };
        k += 1;
        if order.is_some() {
            let full = fr.index(vm, RED_FULL);
            let mut walked = fr.index(vm, RED_WALKED);
            let at = if reverse { full - 1 - i } else { i };
            holes(vm, &mut walked, at);
            fr.set_index(vm, RED_WALKED, at + 1);
        }
        if let Some(v) = present(vm, id, i) {
            fr.set_index(vm, RED_K, k);
            let (f, acc) = (fr.slot(vm, RED_F), fr.slot(vm, RED_ACC));
            return fr.call_slots(
                vm,
                f,
                Slot::UNDEF,
                [acc, Slot::pack(v), Slot::index(i), this],
            );
        }
        fuel::step(vm);
    }
    if order.is_some() {
        let (full, mut walked) = (fr.index(vm, RED_FULL), fr.index(vm, RED_WALKED));
        holes(vm, &mut walked, full);
    }
    vm.bytecode_builtin();
    Ok(Step::Done(fr.get(vm, RED_ACC)))
}

fn a_reduce(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    reduce(vm, this, args, callee, false)
}

fn a_reduce_right(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    reduce(vm, this, args, callee, true)
}

/// Checks a sort's comparator as the reference does, naming the method (`Array.sort`) in the error.
pub(super) fn sort_comparator(vm: &mut Vm, cmp: &Value, name: &str) -> Result<(), Value> {
    if !matches!(cmp, Value::Undef) {
        super::require_callback(vm, cmp, name)?;
    }
    Ok(())
}

/// A number's default-sort key: its bits mapped so that they order as the numbers do (-0 is 0, and NaN sorts last),
/// the reference's `numberKey`.
fn number_key(n: f64) -> u64 {
    let n = if n == 0.0 {
        0.0
    } else if n.is_nan() {
        f64::NAN
    } else {
        n
    };
    let bits = n.to_bits();
    if bits >> 63 == 1 {
        !bits
    } else {
        bits | 1 << 63
    }
}

/// An object a default sort has no order for (the reference's `unsortable`): any but an array, a Date, a RegExp, a
/// URL, URLSearchParams, a Uint8Array or Buffer, and an Error, which sort by their strings.
fn unsortable(vm: &Vm, v: &Value) -> bool {
    if !vm.is_convertible_obj(v) {
        return false;
    }
    let Value::Obj(id) = v else { return false };
    !match &vm.heap[*id as usize].kind {
        Kind::Array(_)
        | Kind::Date(_)
        | Kind::RegExp(_)
        | Kind::Url(_)
        | Kind::SearchParams(_)
        | Kind::Error(_) => true,
        Kind::Bytes(b) => b.elem == super::bytes::Elem::U8,
        _ => false,
    }
}

/// The default sort of `list`: `undefined` last, the rest in numeric order when they are all numbers and BigInts (a
/// deliberate difference from JavaScript), otherwise by their strings. One that would compare an object with no text
/// of its own asks for a comparator (`name` is `sort` or `toSorted`).
fn sort_default(vm: &mut Vm, list: Vec<Value>, name: &str) -> Result<Vec<Value>, Value> {
    let (defined, undefs): (Vec<Value>, Vec<Value>) =
        list.into_iter().partition(|v| !matches!(v, Value::Undef));
    if defined.len() > 1 && defined.iter().any(|v| unsortable(vm, v)) {
        return Err(vm.type_error(&format!(
            "{name} without a comparator needs numbers or strings; pass a comparator for objects, e.g. (a, b) => a.age - b.age"
        )));
    }
    // Objects convert as `String` would, in program code where that calls the program (the reference's
    // `withPrimitives`). Over `SORT_RUN` the reference sorts in bounded native steps in its prelude (`sortDefault`).
    let stepped = defined.len() > SORT_RUN;
    let mut c = fuel::Conversions::default();
    let mut objects: Vec<Value> = defined
        .iter()
        .filter(|v| matches!(v, Value::Obj(_)))
        .copied()
        .collect();
    c.convert(vm, &[Hint::String], &mut objects, true)?;
    let mut texts = objects.into_iter();
    let primitives: Vec<Value> = defined
        .iter()
        .map(|v| match v {
            Value::Obj(_) => texts.next().unwrap_or_default(),
            v => *v,
        })
        .collect();
    if !primitives.is_empty() && primitives.iter().all(|p| matches!(p, Value::Num(_))) {
        let keys: Vec<u64> = primitives.iter().map(|p| number_key(p.as_num())).collect();
        drop(primitives);
        let mut keyed: Vec<(u64, Value)> = keys.into_iter().zip(defined).collect();
        if stepped {
            sort_default_fuel(vm, &c, keyed.len());
        }
        c.finish(vm, Ok(()))?;
        // Stable, as the reference's sort.
        keyed.sort_by_key(|k| k.0);
        let mut out: Vec<Value> = keyed.into_iter().map(|(_, v)| v).collect();
        out.extend(undefs);
        return Ok(out);
    }
    if !primitives.is_empty()
        && primitives
            .iter()
            .all(|p| matches!(p, Value::Num(_) | Value::Big(_)))
    {
        let mut keyed: Vec<(Value, Value)> = primitives.into_iter().zip(defined).collect();
        if stepped {
            sort_default_fuel(vm, &c, keyed.len());
        }
        c.finish(vm, Ok(()))?;
        // By value, -0, 0 and 0n equal and NaN last; stable, as the reference's sort.
        keyed.sort_by(|(a, _), (x, _)| {
            let nan = |v: &Value| matches!(v, Value::Num(n) if n.is_nan());
            match (nan(a), nan(x)) {
                (true, true) => std::cmp::Ordering::Equal,
                (true, false) => std::cmp::Ordering::Greater,
                (false, true) => std::cmp::Ordering::Less,
                _ => match (a, x) {
                    (Value::Num(p), Value::Num(q)) => {
                        p.partial_cmp(q).unwrap_or(std::cmp::Ordering::Equal)
                    }
                    _ => vm
                        .big_compare(a, x)
                        .ok()
                        .flatten()
                        .unwrap_or(std::cmp::Ordering::Equal),
                },
            }
        });
        let mut out: Vec<Value> = keyed.into_iter().map(|(_, v)| v).collect();
        out.extend(undefs);
        return Ok(out);
    }
    let mut keys = Vec::with_capacity(primitives.len());
    // Equal BigInts, whose decimal text is slow to make, share one key.
    let mut texts = rustc_hash::FxHashMap::default();
    for p in primitives.iter() {
        keys.push(match p {
            Value::Big(b) => match texts.get(b) {
                Some(s) => *s,
                None => {
                    let s = vm.string_of(p)?;
                    texts.insert(*b, s);
                    s
                }
            },
            p => vm.string_of(p)?,
        });
    }
    drop(primitives);
    let keyed: Vec<(StrId, Value)> = keys.into_iter().zip(defined).collect();
    if stepped {
        sort_default_fuel(vm, &c, keyed.len());
    }
    c.finish(vm, Ok(()))?;
    let mut sorted = merge_sort(
        vm,
        keyed,
        &mut |vm, a: &(StrId, Value), b: &(StrId, Value)| {
            Ok(vm.atoms.sref(a.0).cmp16(vm.atoms.sref(b.0)).is_gt())
        },
    )?;
    let mut out: Vec<Value> = sorted.drain(..).map(|(_, v)| v).collect();
    out.extend(undefs);
    Ok(out)
}

/// The most values the reference's default sort sorts in one native call, and how many a merge step of the
/// bounded sort past it merges.
const SORT_RUN: usize = 4096;
const MERGE_STEP: usize = 65_536;

/// The fuel of the reference's `sortDefault` over `n` values: `$SortState`, a `$SortStep` per run of `SORT_RUN` and
/// per `MERGE_STEP` values of each merge pass, a back-edge after each step that leaves work, `$SortResult` and
/// `$Sorted`, after the native's own call.
fn sort_default_fuel(vm: &mut Vm, c: &fuel::Conversions, n: usize) {
    c.handoff(vm);
    fuel::native(vm);
    let mut steps = n.div_ceil(SORT_RUN);
    let mut width = SORT_RUN;
    while width < n {
        steps += n.div_ceil(MERGE_STEP);
        width *= 2;
    }
    for i in 0..steps {
        fuel::native(vm);
        if i + 1 < steps {
            fuel::step(vm);
        }
    }
    fuel::native(vm);
    fuel::native(vm);
    vm.bytecode_builtin();
}

/// Where a sort with a comparator puts its result (see `sort_with`).
pub(super) const SORT_IN_PLACE: usize = 0;
pub(super) const SORT_COPY: usize = 1;
pub(super) const SORT_BYTES: usize = 2;

// The slots of a sort frame. The values being sorted, the merge buffer and the plan follow them on the frame's stack,
// already packed: a comparison reads and writes only the frame's own slots.
const SORT_F: usize = 0;
/// How many values are sorted: `undefined` and holes are left out.
const SORT_N: usize = 1;
const SORT_M: usize = 2;
/// The merge being made: its bounds, and where it has got to in each half.
const SORT_LOW: usize = 3;
const SORT_MIDDLE: usize = 4;
const SORT_HIGH: usize = 5;
const SORT_LEFT: usize = 6;
const SORT_RIGHT: usize = 7;
const SORT_UNDEFS: usize = 8;
const SORT_HOLES: usize = 9;
const SORT_TARGET: usize = 10;
/// Set while the comparator's result is converted by a call (see `Frame::convert`).
const SORT_CONV: usize = 11;
/// The values, at `SORT_WORK + i`; the buffer a merge fills, at the same indexes past `SORT_WORK + n`; then the
/// merges to make, in order, as `low, middle, high` triples.
const SORT_WORK: usize = 12;

/// Starts a sort with the comparator `f` as the reference's `sortWith` runs it: a stable top-down merge sort, its
/// merges planned in post-order so the comparator sees the pairs the recursive sort compares, in the same order. A
/// result that is not above zero, or NaN, keeps the left value first. `undefined` sorts after the rest, then
/// `holes` holes; `target` says where the result goes.
pub(super) fn sort_with(
    vm: &mut Vm,
    callee: Id,
    this: Value,
    list: Vec<Value>,
    f: Value,
    holes: usize,
    target: usize,
) -> Res {
    fn plan(low: usize, high: usize, out: &mut Vec<Slot>) {
        if high - low <= 1 {
            return;
        }
        let middle = low + (high - low) / 2;
        plan(low, middle, out);
        plan(middle, high, out);
        out.extend([low, middle, high].map(Slot::index));
    }
    let (work, undefs): (Vec<Value>, Vec<Value>) =
        list.into_iter().partition(|v| !matches!(v, Value::Undef));
    let n = work.len();
    let mut merges = Vec::with_capacity(3 * n);
    plan(0, n, &mut merges);
    fuel::handoff(vm);
    let (low, middle, high) = match merges.get(0..3) {
        Some(t) => (t[0].f(), t[1].f(), t[2].f()),
        None => (0.0, 0.0, 0.0),
    };
    vm.enter_native(
        crate::native::NativeOp::SortWith,
        callee,
        this,
        &[
            f,
            Value::Num(n as f64),
            Value::Num(0.0),
            Value::Num(low),
            Value::Num(middle),
            Value::Num(high),
            Value::Num(low),
            Value::Num(middle),
            Value::Num(undefs.len() as f64),
            Value::Num(holes as f64),
            Value::Num(target as f64),
            Value::Num(0.0),
        ],
    )?;
    vm.stack.extend(work.into_iter().map(Slot::pack));
    vm.stack.resize(vm.stack.len() + n, Slot::UNDEF);
    vm.stack.extend(merges);
    Ok(Value::Undef)
}

/// The step of a sort frame: one comparison per call.
pub(crate) fn sort_step(vm: &mut Vm, fr: Frame, input: Input) -> Result<Step, Value> {
    let (mut left, mut right) = (fr.index(vm, SORT_LEFT), fr.index(vm, SORT_RIGHT));
    let (mut middle, mut high) = (fr.index(vm, SORT_MIDDLE), fr.index(vm, SORT_HIGH));
    let n = fr.index(vm, SORT_N);
    match input {
        Input::Start => {}
        Input::Returned(r) => {
            let converted = fr.index(vm, SORT_CONV) == 1;
            fr.set_index(vm, SORT_CONV, 0);
            let order = match r.is_num() {
                true => r.f(),
                false => {
                    let v = r.get();
                    // A labeled comparison decides the order the array is left in (`label_vm.rs`).
                    if_labels! {
                        if v.is_lbl() {
                            let set = vm.set_of(&v);
                            vm.decide(crate::labels::DecisionKind::Sort, set, None)?;
                        }
                    }
                    if !converted && vm.converts_by_call(&v, Hint::Number) {
                        fr.set_index(vm, SORT_CONV, 1);
                        return fr.convert(vm, v, Hint::Number);
                    }
                    vm.number_of(&v)?
                }
            };
            // Merged values fill the merge's range in order: as many as each half has given.
            let at = left + right - middle;
            let item = if order <= 0.0 || order.is_nan() {
                left += 1;
                fr.set_index(vm, SORT_LEFT, left);
                fr.slot(vm, SORT_WORK + left - 1)
            } else {
                right += 1;
                fr.set_index(vm, SORT_RIGHT, right);
                fr.slot(vm, SORT_WORK + right - 1)
            };
            fr.set_slot(vm, SORT_WORK + n + at, item);
            fuel::step(vm);
        }
        Input::Threw(e) => return Err(e),
        Input::Finished(_) => {}
    }
    // Fewer than two values make no merges.
    if n >= 2 {
        loop {
            if left < middle && right < high {
                let (a, b) = (
                    fr.slot(vm, SORT_WORK + left),
                    fr.slot(vm, SORT_WORK + right),
                );
                let f = fr.slot(vm, SORT_F);
                return fr.call_slots(vm, f, Slot::UNDEF, [a, b]);
            }
            let low = fr.index(vm, SORT_LOW);
            let at = left + right - middle;
            let work = fr.base() + SORT_WORK;
            let aux = work + n;
            vm.stack.copy_within(work + left..work + middle, aux + at);
            vm.stack
                .copy_within(work + right..work + high, aux + at + middle - left);
            vm.stack.copy_within(aux + low..aux + high, work + low);
            // `$MergeRest`, and the back-edge to the next merge.
            fuel::native(vm);
            fuel::step(vm);
            let m = fr.index(vm, SORT_M) + 1;
            let plan = SORT_WORK + 2 * n + 3 * m;
            if m + 1 >= n {
                break;
            }
            fr.set_index(vm, SORT_M, m);
            let (low, mid, hi) = (
                fr.index(vm, plan),
                fr.index(vm, plan + 1),
                fr.index(vm, plan + 2),
            );
            (left, right, middle, high) = (low, mid, mid, hi);
            for (k, i) in [
                (SORT_LOW, low),
                (SORT_MIDDLE, mid),
                (SORT_HIGH, hi),
                (SORT_LEFT, low),
                (SORT_RIGHT, mid),
            ] {
                fr.set_index(vm, k, i);
            }
        }
    }
    fuel::native(vm);
    vm.bytecode_builtin();
    let work = fr.base() + SORT_WORK;
    let mut sorted: Vec<Value> = vm.stack[work..work + n].iter().map(|s| s.get()).collect();
    sorted.resize(n + fr.index(vm, SORT_UNDEFS), Value::Undef);
    let this = fr.this_slot(vm).get();
    match fr.index(vm, SORT_TARGET) {
        SORT_COPY => Ok(Step::Done(vm.new_array_marked(sorted))),
        SORT_BYTES => {
            if let Some(id) = this.as_obj() {
                super::bytes::put_sorted(vm, id, &sorted);
            }
            Ok(Step::Done(this))
        }
        _ => {
            let holes = fr.index(vm, SORT_HOLES);
            let mut packed = Vec::with_capacity(sorted.len() + holes);
            packed.extend(sorted.into_iter().map(Slot::pack));
            packed.resize(packed.len() + holes, Slot::UNINIT);
            if let Some(id) = this.as_obj()
                && let Kind::Array(items) = &mut vm.heap[id as usize].kind
            {
                *items = packed;
            }
            Ok(Step::Done(this))
        }
    }
}

type Greater<'a, T> = dyn FnMut(&mut Vm, &T, &T) -> Result<bool, Value> + 'a;

/// Stable merge sort with a fallible comparator; `greater(a, b)` means `a` sorts after `b`.
fn merge_sort<T: Clone>(
    vm: &mut Vm,
    mut v: Vec<T>,
    greater: &mut Greater<T>,
) -> Result<Vec<T>, Value> {
    let n = v.len();
    if n < 2 {
        return Ok(v);
    }
    let run = 8;
    for start in (0..n).step_by(run) {
        let end = (start + run).min(n);
        for i in start + 1..end {
            let mut j = i;
            while j > start && greater(vm, &v[j - 1], &v[j])? {
                v.swap(j - 1, j);
                j -= 1;
            }
        }
    }
    let mut width = run;
    let mut buf: Vec<T> = Vec::with_capacity(n);
    while width < n {
        buf.clear();
        let mut start = 0;
        while start < n {
            let mid = (start + width).min(n);
            let end = (start + 2 * width).min(n);
            let (mut i, mut j) = (start, mid);
            while i < mid && j < end {
                if greater(vm, &v[i], &v[j])? {
                    buf.push(v[j].clone());
                    j += 1;
                } else {
                    buf.push(v[i].clone());
                    i += 1;
                }
            }
            buf.extend_from_slice(&v[i..mid]);
            buf.extend_from_slice(&v[j..end]);
            start = end;
        }
        std::mem::swap(&mut v, &mut buf);
        width *= 2;
    }
    Ok(v)
}

/// Makes `this` dense for a sort, which fails as the reference's host does when it cannot copy the elements.
fn sort_id(vm: &mut Vm, this: &Value, callee: Id) -> Result<Id, Value> {
    let id = arr_id(vm, this, callee)?;
    if len(vm, id) > vm.gc.max_array_len as usize {
        return Err(vm.range_error("Out of memory"));
    }
    vm.densify(id)?;
    Ok(id)
}

fn a_sort(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = sort_id(vm, &this, callee)?;
    // Holes sort last, after undefined, and stay holes; a comparator that throws leaves the array as it was.
    let cmp = arg(args, 0);
    let list = items_mut(vm, id, None)?.clone();
    sort_comparator(vm, &cmp, "Array.sort")?;
    let holes = list.iter().filter(|s| s.is_uninit()).count();
    let list: Vec<Value> = list
        .into_iter()
        .filter(|s| !s.is_uninit())
        .map(Slot::get)
        .collect();
    if !matches!(cmp, Value::Undef) {
        return sort_with(vm, callee, this, list, cmp, holes, SORT_IN_PLACE);
    }
    let sorted = sort_default(vm, list, "sort")?;
    let mut packed = Vec::with_capacity(sorted.len() + holes);
    packed.extend(sorted.into_iter().map(Slot::pack));
    packed.resize(packed.len() + holes, Slot::UNINIT);
    if let Kind::Array(items) = &mut vm.heap[id as usize].kind {
        *items = packed;
    }
    Ok(this)
}

fn a_to_sorted(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = sort_id(vm, &this, callee)?;
    let cmp = arg(args, 0);
    sort_comparator(vm, &cmp, "Array.toSorted")?;
    let list = without_holes(items(vm, id));
    if !matches!(cmp, Value::Undef) {
        return sort_with(vm, callee, this, list, cmp, 0, SORT_COPY);
    }
    let sorted = sort_default(vm, list, "toSorted")?;
    Ok(vm.new_array_marked(sorted))
}

/// Flattens `list` into `out`, dropping holes at every level. Returns `false` if the result would exceed `max`.
fn flatten(vm: &Vm, out: &mut Vec<Slot>, list: &[Slot], depth: f64, max: usize) -> bool {
    for &s in list {
        if s.is_uninit() {
            continue;
        }
        // A labeled array is flattened too: what the result holds then depends on it, so its labels are met.
        #[cfg(feature = "labels")]
        if depth >= 1.0
            && s.is_lbl()
            && let (Value::Obj(o), set) = vm.unlabel(&s.get())
            && set != 0
            && let Kind::Array(_) = &vm.heap[o as usize].kind
        {
            vm.label_seen(set);
            if !flatten(vm, out, &[Slot::pack(Value::Obj(o))], depth, max) {
                return false;
            }
            continue;
        }
        if depth >= 1.0
            && let Some(o) = s.obj()
            && let Kind::Array(inner) = &vm.heap[o as usize].kind
        {
            if !flatten(vm, out, inner, depth - 1.0, max) {
                return false;
            }
            // A sparse array's far elements follow its items; its holes are dropped anyway.
            let tail: Vec<Slot> = vm
                .sparse_tail(o)
                .into_iter()
                .map(|(_, v)| Slot::pack(v))
                .collect();
            if !flatten(vm, out, &tail, depth - 1.0, max) {
                return false;
            }
            continue;
        }
        if out.len() >= max {
            return false;
        }
        out.push(s);
    }
    true
}

fn a_flat(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = dense_id(vm, &this, callee)?;
    integers(vm, args, &[0], |vm, args| {
        let depth = match arg(args, 0) {
            Value::Undef => 1.0,
            v => to_integer(vm.number_of(&v)?),
        };
        let list = items(vm, id).to_vec();
        let max = vm.gc.max_array_len as usize;
        let mut out = Vec::new();
        if !flatten(vm, &mut out, &list, depth.min(64.0), max) {
            return Err(vm.range_error("Invalid array length"));
        }
        Ok(vm.new_array_marked_slots(out))
    })
}

fn a_flat_map(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    // A returned array is read like the callback methods read theirs: live, skipping indexes not in it. The fuel is
    // the reference's `Array$prototype$flatMap`, which runs its loops itself.
    fuel::method(vm);
    let id = arr_id(vm, &this, callee)?;
    fuel::native(vm);
    let f = callback(vm, args, "Array.flatMap")?;
    fuel::native(vm);
    let n = len(vm, id);
    let order = match visit_order(vm, id, n) {
        Some(o) => vm.new_array(o.into_iter().map(|i| Value::Num(i as f64)).collect()),
        None => Value::Undef,
    };
    let out = vm.new_array(Vec::new());
    let zero = Value::Num(0.0);
    let op = crate::native::NativeOp::FlatMap;
    vm.enter_native(
        op,
        callee,
        this,
        &[
            f,
            arg(args, 1),
            Value::Num(n as f64),
            zero,
            order,
            zero,
            out,
            zero,
        ],
    )
}

/// The step of `flatMap`: the slots are the callback, its receiver, the length, the position, the visit order of a
/// sparse array, the positions walked, the result, and the index of the running call.
pub(crate) fn flat_map_step(vm: &mut Vm, fr: Frame, input: Input) -> Result<Step, Value> {
    let this = fr.this_slot(vm);
    let id = this.obj().unwrap_or(0);
    let out = fr.slot(vm, 6).obj().unwrap_or(0);
    let order = fr.slot(vm, 4).obj();
    let n = fr.index(vm, 2);
    let (mut k, mut walked) = (fr.index(vm, 3), fr.index(vm, 5));
    match input {
        Input::Returned(r) => {
            let max = vm.gc.max_array_len as usize;
            let existing = len(vm, out);
            let mut flat = Vec::new();
            let r = r.get();
            // A labeled array is flattened too: what the result holds then depends on it, so its labels are met.
            #[cfg(feature = "labels")]
            let r = match vm.unlabel(&r) {
                (inner @ Value::Obj(i), set)
                    if set != 0 && matches!(vm.heap[i as usize].kind, Kind::Array(_)) =>
                {
                    vm.label_seen(set);
                    inner
                }
                _ => r,
            };
            match r {
                Value::Obj(inner) if matches!(vm.heap[inner as usize].kind, Kind::Array(_)) => {
                    let m = len(vm, inner);
                    let inner_order = visit_order(vm, inner, m);
                    let mut inner_walked = 0;
                    let mut j = 0;
                    while let Some(at) = visit_at(&inner_order, len(vm, inner).min(m), j) {
                        j += 1;
                        holes(vm, &mut inner_walked, at);
                        if let Some(v) = present(vm, inner, at) {
                            if existing.saturating_add(flat.len()) >= max {
                                return Err(vm.range_error("Invalid array length"));
                            }
                            flat.push(v);
                        }
                        fuel::step(vm);
                        inner_walked = at + 1;
                    }
                    let end = len(vm, inner).min(m);
                    holes(vm, &mut inner_walked, end);
                }
                r => {
                    if existing >= max {
                        return Err(vm.range_error("Invalid array length"));
                    }
                    flat.push(r);
                }
            }
            vm.heap.mark_contained_slice(&flat);
            if let Kind::Array(items) = &mut vm.heap[out as usize].kind {
                if items.len().saturating_add(flat.len()) > max {
                    return Err(vm.range_error("Invalid array length"));
                }
                items.extend(flat.into_iter().map(Slot::pack));
            }
            fuel::step(vm);
            walked = fr.index(vm, 7) + 1;
        }
        Input::Threw(e) => return Err(e),
        Input::Start | Input::Finished(_) => {}
    }
    loop {
        let i = match order {
            None => (k < n).then_some(k),
            Some(o) => items(vm, o).get(k).map(|v| v.as_num() as usize),
        };
        let Some(i) = i else { break };
        k += 1;
        holes(vm, &mut walked, i);
        if let Some(v) = present(vm, id, i) {
            fr.set_index(vm, 3, k);
            fr.set_index(vm, 5, walked);
            fr.set_index(vm, 7, i);
            let (f, this_arg) = (fr.slot(vm, 0), fr.slot(vm, 1));
            return fr.call_slots(vm, f, this_arg, [Slot::pack(v), Slot::index(i), this]);
        }
        fuel::step(vm);
        walked = i + 1;
    }
    holes(vm, &mut walked, n);
    vm.bytecode_builtin();
    Ok(Step::Done(Value::Obj(out)))
}

fn a_fill(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    if args.len() <= 1
        && let Value::Obj(id) = this
        && !vm.heap.marking
    {
        let obj = &vm.heap[id as usize];
        if obj.flags == 0
            && let Kind::Array(slots) = &obj.kind
        {
            let n = slots.len();
            let v = arg(args, 0);
            if v.may_hold_obj() {
                vm.reject_circular(id, &v, "Array.fill result")?;
                if n > 0 {
                    vm.heap.mark_contained(v);
                }
            }
            if n > 0
                && let Kind::Array(slots) = &mut vm.heap[id as usize].kind
            {
                slots.fill(Slot::pack(v));
            }
            return Ok(this);
        }
    }
    let id = arr_id(vm, &this, callee)?;
    integers(vm, args, &[1, 2], |vm, args| {
        let n = len(vm, id);
        let s = to_index(vm, &arg(args, 1), n, 0)?;
        let e = to_index(vm, &arg(args, 2), n, n)?;
        let v = arg(args, 0);
        check_mutable(vm, id, None)?;
        if v.may_hold_obj() {
            vm.reject_circular(id, &v, "Array.fill result")?;
        }
        if e > items(vm, id).len() {
            vm.densify(id)?;
        }
        if s < e {
            let items = array_items(vm, id)?;
            items[s..e].fill(Slot::pack(v));
            if v.may_hold_obj() {
                vm.heap.mark_contained(v);
            }
        }
        Ok(this)
    })
}

fn a_copy_within(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = dense_id(vm, &this, callee)?;
    // `len` rides through the conversions as their first value, as Date setters carry their time, so it is read
    // once before `start`'s coercion can shrink the array.
    let mut listed = vec![Value::Num(len(vm, id) as f64)];
    for p in 0..3 {
        listed.push(arg(args, p));
    }
    fuel::with_primitive_list(vm, &[Hint::Number], &listed, false, |vm, values| {
        let n = values[0].as_num() as usize;
        let target = to_index(vm, &values[1], n, 0)?;
        let start = to_index(vm, &values[2], n, 0)?;
        let end = to_index(vm, &values[3], n, n)?;
        check_mutable(vm, id, None)?;
        if start >= end {
            return Ok(this);
        }
        let count = (end - start).min(n - target);
        // An unchanged length and no holes in the source range copy in one slice; the per-index HasProperty/Set or
        // delete loop runs only after a shrink or over holes.
        if !is_sparse(vm, id)
            && len(vm, id) == n
            && !items(vm, id)[start..start + count]
                .iter()
                .any(|s| s.is_uninit())
        {
            let out = array_items(vm, id)?;
            out.copy_within(start..start + count, target);
            return Ok(this);
        }
        let (mut from, mut to, direction): (i64, i64, i64) =
            if start < target && target < start + count {
                ((start + count - 1) as i64, (target + count - 1) as i64, -1)
            } else {
                (start as i64, target as i64, 1)
            };
        for _ in 0..count {
            let from_i = from as usize;
            let to_i = to as usize;
            if let Some(v) = present_inherited(vm, id, from_i) {
                vm.set_elem(&Value::Obj(id), &Value::Num(to_i as f64), v)?;
            } else {
                let key = vm.atoms.intern(&to_i.to_string());
                if !vm.delete(&Value::Obj(id), key)? {
                    return Err(vm.type_error(&format!("Cannot delete property '{to_i}'.")));
                }
            }
            from += direction;
            to += direction;
        }
        Ok(this)
    })
}

fn rel_index(vm: &mut Vm, v: &Value, n: usize) -> Result<Option<usize>, Value> {
    let mut i = to_integer(vm.number_of(v)?);
    if i < 0.0 {
        i += n as f64;
    }
    Ok(if i < 0.0 || i >= n as f64 {
        None
    } else {
        Some(i as usize)
    })
}

fn a_at(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = arr_id(vm, &this, callee)?;
    integers(vm, args, &[0], |vm, args| {
        let n = len(vm, id);
        Ok(match rel_index(vm, &arg(args, 0), n)? {
            Some(i) => item(vm, id, i),
            None => Value::Undef,
        })
    })
}

fn a_with(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = dense_id(vm, &this, callee)?;
    integers(vm, args, &[0], |vm, args| {
        let n = len(vm, id);
        let Some(i) = rel_index(vm, &arg(args, 0), n)? else {
            return Err(vm.range_error("Array.with index is out of range."));
        };
        let mut out = crate::ops::without_holes_slots(items(vm, id));
        let v = arg(args, 1);
        vm.heap.mark_contained(v);
        out[i] = Slot::pack(v);
        Ok(vm.new_array_marked_slots(out))
    })
}

fn array_iter(vm: &mut Vm, this: &Value, kind: IterKind, callee: Id) -> Res {
    let id = arr_id(vm, this, callee)?;
    let proto = vm.realm.iter_proto;
    Ok(Value::Obj(vm.alloc(Obj::new(
        Some(proto),
        Kind::ArrayIter {
            target: id,
            pos: 0,
            kind,
        },
    ))))
}

fn a_keys(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    array_iter(vm, &this, IterKind::Keys, callee)
}

fn a_values(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    array_iter(vm, &this, IterKind::Values, callee)
}

fn a_entries(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    array_iter(vm, &this, IterKind::Entries, callee)
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "compiler")]
    use serde_json::json;

    use super::{slot_find_fwd, slot_find_rev};
    use crate::Limits;
    #[cfg(feature = "compiler")]
    use crate::Runtime;
    use crate::host::RunHost;
    use crate::strings::Strings;
    use crate::value::{Slot, Value};
    use crate::vm::Vm;

    #[test]
    fn slot_find_direct_edges() {
        let mut vm = Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());

        // Two distinct StrIds holding identical text must match via string content comparison.
        let s1 = vm.atoms.alloc("hello".to_owned());
        let s2 = vm.atoms.alloc("hello".to_owned());
        assert_ne!(s1, s2);
        let other = vm.atoms.alloc("world".to_owned());
        let str_slice = [Slot::pack(Value::Str(other)), Slot::pack(Value::Str(s1))];
        assert_eq!(
            slot_find_fwd(&vm, &str_slice, 0, Value::Str(s2), true),
            Ok(Some(1))
        );
        assert_eq!(
            slot_find_fwd(&vm, &str_slice, 0, Value::Str(s2), false),
            Ok(Some(1))
        );
        assert_eq!(
            slot_find_rev(&vm, &str_slice, 1, Value::Str(s2)),
            Ok(Some(1))
        );

        // Tokens with bits above TOKEN_MASK must bail out rather than aliasing masked slots.
        let tok_slice = [Slot::pack(Value::Token(1)), Slot::pack(Value::Token(42))];
        let hi_tok = Value::Token((1u64 << 52) | 42);
        assert_eq!(slot_find_fwd(&vm, &tok_slice, 0, hi_tok, false), Err(0));
        assert_eq!(slot_find_fwd(&vm, &tok_slice, 0, hi_tok, true), Err(0));
        assert_eq!(slot_find_rev(&vm, &tok_slice, 1, hi_tok), Err(1));
        assert_eq!(
            slot_find_fwd(&vm, &tok_slice, 0, Value::Token(42), false),
            Ok(Some(1))
        );
        assert_eq!(
            slot_find_rev(&vm, &tok_slice, 1, Value::Token(42)),
            Ok(Some(1))
        );

        // Holes (Slot::UNINIT) bail out at the hole index so callers resume on the slow path.
        let holey = [Slot::finite(1.0), Slot::UNINIT, Slot::UNDEF];
        assert_eq!(slot_find_fwd(&vm, &holey, 0, Value::Undef, true), Err(1));
        assert_eq!(slot_find_fwd(&vm, &holey, 0, Value::Undef, false), Err(1));
        assert_eq!(slot_find_rev(&vm, &holey, 1, Value::Num(1.0)), Err(1));
        assert_eq!(slot_find_rev(&vm, &holey, 2, Value::Undef), Ok(Some(2)));

        // -0.0 == +0.0 under both StrictEq and SameValueZero; NaN matches only SameValueZero.
        let nums = [Slot::num(-0.0), Slot::num(f64::NAN), Slot::num(0.0)];
        assert_eq!(
            slot_find_fwd(&vm, &nums, 0, Value::Num(0.0), false),
            Ok(Some(0))
        );
        assert_eq!(
            slot_find_fwd(&vm, &nums, 0, Value::Num(-0.0), true),
            Ok(Some(0))
        );
        assert_eq!(slot_find_rev(&vm, &nums, 2, Value::Num(-0.0)), Ok(Some(2)));
        assert_eq!(
            slot_find_fwd(&vm, &nums, 0, Value::Num(f64::NAN), true),
            Ok(Some(1))
        );
        assert_eq!(
            slot_find_fwd(&vm, &nums, 0, Value::Num(f64::NAN), false),
            Ok(None)
        );
        assert_eq!(slot_find_rev(&vm, &nums, 2, Value::Num(f64::NAN)), Ok(None));
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn slot_array_builtins_semantics() {
        let rt = Runtime::make();
        let eval = |code: &str| rt.execute(code).json().expect("script succeeds");

        // Hole bailout and resume for includes / indexOf / lastIndexOf.
        assert_eq!(
            eval("return [, undefined].includes(undefined)"),
            json!(true)
        );
        assert_eq!(eval("return [, 1].includes(undefined)"), json!(true));
        assert_eq!(eval("return [, undefined].indexOf(undefined)"), json!(1));
        assert_eq!(eval("return [, 1, , 2].indexOf(2)"), json!(3));
        assert_eq!(eval("return [, 1, , 1].lastIndexOf(1)"), json!(3));
        assert_eq!(
            eval("return [1, , undefined].lastIndexOf(undefined)"),
            json!(2)
        );
        assert_eq!(eval("return [, 1].lastIndexOf(undefined)"), json!(-1));

        // -0 vs +0 and NaN (SameValueZero vs StrictEq).
        assert_eq!(eval("return [-0].indexOf(0)"), json!(0));
        assert_eq!(eval("return [0].indexOf(-0)"), json!(0));
        assert_eq!(eval("return [-0].lastIndexOf(0)"), json!(0));
        assert_eq!(eval("return [-0].includes(0)"), json!(true));
        assert_eq!(eval("return [NaN].includes(NaN)"), json!(true));
        assert_eq!(eval("return [NaN].indexOf(NaN)"), json!(-1));
        assert_eq!(eval("return [NaN].lastIndexOf(NaN)"), json!(-1));

        // Distinct dynamically allocated strings with identical contents.
        assert_eq!(
            eval(r#"const s = "he" + "llo"; return ["world", s].includes("hello")"#),
            json!(true)
        );
        assert_eq!(
            eval(r#"const s = "he" + "llo"; return ["world", s].indexOf("hello")"#),
            json!(1)
        );
        assert_eq!(
            eval(
                r#"const s = "he" + "llo"; return [s, "world", "he" + "llo"].lastIndexOf("hello")"#
            ),
            json!(2)
        );

        // concat: zero-arg plain & frozen receiver, frozen arg, holey arg, sparse arg/receiver.
        assert_eq!(eval("return [1, 2].concat()"), json!([1, 2]));
        assert_eq!(eval("return Object.freeze([1, 2]).concat()"), json!([1, 2]));
        assert_eq!(
            eval("return [1].concat(Object.freeze([2, 3]), 4)"),
            json!([1, 2, 3, 4])
        );
        assert_eq!(
            eval("const a = [1, 2]; return a.concat(a)"),
            json!([1, 2, 1, 2])
        );
        assert_eq!(
            eval(
                "const h = []; h[2] = 9; const r = [1].concat(h); return [r.length, 1 in r, 2 in r, r[3]]"
            ),
            json!([4, false, false, 9])
        );
        assert_eq!(
            eval(
                "const sp = []; sp[10000001] = 1; \
                 const checks = [() => [1].concat(sp), () => sp.concat(), () => Object.freeze(sp).concat()]; \
                 return checks.map((f) => { try { f(); return false; } catch (e) { return e instanceof RangeError; } });"
            ),
            json!([true, true, true])
        );

        // reverse, toReversed, and fill (plain, holes, partial ranges, frozen arrays).
        assert_eq!(
            eval("const a = [1, 2, 3]; const r = a.reverse(); return [r === a, a]"),
            json!([true, [3, 2, 1]])
        );
        assert_eq!(eval("return Object.freeze([42]).reverse()"), json!([42]));
        assert_eq!(
            eval(
                "try { Object.freeze([1, 2]).reverse(); return false; } catch (e) { return e instanceof TypeError; }"
            ),
            json!(true)
        );
        assert_eq!(
            eval(
                "const a = [1, , 3]; const r = a.toReversed(); return [r.length, 1 in r, r[0], r[1] === undefined, r[2], 1 in a]"
            ),
            json!([3, true, 3, true, 1, false])
        );
        assert_eq!(eval("return [1, 2, 3].fill(9)"), json!([9, 9, 9]));
        assert_eq!(
            eval("return [1, 2, 3, 4].fill(7, 1, 3)"),
            json!([1, 7, 7, 4])
        );
        assert_eq!(
            eval(
                "try { Object.freeze([1, 2]).fill(0); return false; } catch (e) { return e instanceof TypeError; }"
            ),
            json!(true)
        );
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn from_async_prebuilt_bytecode_covers_all_paths_and_matches_reference() {
        let mut atoms = Strings::fresh();
        let ref_prog = crate::compiler::compile_internal(super::FROM_ASYNC, &mut atoms)
            .expect("reference FROM_ASYNC compiles");
        let ref_fn = ref_prog
            .protos
            .iter()
            .find(|p| p.is_async && !p.is_program)
            .expect("reference async proto");
        let mut built_atoms = Strings::fresh();
        let built_prog = super::build_from_async(&mut built_atoms);
        assert_eq!(built_prog.protos.len(), 1);
        let built_fn = &built_prog.protos[0];
        assert_eq!(built_fn.nparams, ref_fn.nparams);
        assert_eq!(built_fn.meta.length, ref_fn.meta.length);
        assert_eq!(built_fn.is_async, ref_fn.is_async);
        assert_eq!(built_fn.is_program, ref_fn.is_program);
        assert_eq!(built_atoms.text(built_fn.name), atoms.text(ref_fn.name));

        let rt = Runtime::make();
        let eval = |code: &str| rt.execute(code).json().expect("script succeeds");

        // Sync iterable, promises, mapper + thisArg, async mapper.
        assert_eq!(
            eval("return await Array.fromAsync([1, Promise.resolve(2), 3])"),
            json!([1, 2, 3])
        );
        assert_eq!(
            eval(
                r#"
                const ctx = { mul: 10 };
                return await Array.fromAsync(
                    new Set([2, 3]),
                    async function(v, i) { return v * this.mul + i; },
                    ctx,
                );
                "#,
            ),
            json!([20, 31])
        );

        // Async iterable + mapper throw triggers AsyncIteratorClose (original error wins even if return() throws).
        assert_eq!(
            eval(
                r#"
                let closed = false;
                const src = {
                    [Symbol.asyncIterator]() {
                        let n = 0;
                        return {
                            async next() {
                                return n < 3 ? { value: ++n, done: false } : { value: undefined, done: true };
                            },
                            async return() {
                                closed = true;
                                throw new Error('close-err');
                            },
                        };
                    },
                };
                let msg = '';
                try {
                    await Array.fromAsync(src, (v) => {
                        if (v === 2) throw new Error('map-err');
                        return v;
                    });
                } catch (e) {
                    msg = e.message;
                }
                return [closed, msg];
                "#,
            ),
            json!([true, "map-err"])
        );

        // Array-like with promises, fractional/negative/NaN lengths, and mapper.
        assert_eq!(
            eval(
                r#"
                const like = { length: 3.9, 0: Promise.resolve(5), 1: 6, 2: Promise.resolve(7) };
                return await Array.fromAsync(like, (v, i) => v + i);
                "#,
            ),
            json!([5, 7, 9])
        );
        assert_eq!(
            eval(
                "return [await Array.fromAsync({ length: -4 }), await Array.fromAsync({ length: NaN })]"
            ),
            json!([[], []])
        );

        // Validation errors: non-callable mapper checked before null/undefined items.
        assert_eq!(
            eval(
                r#"
                const errs = [];
                for (const call of [
                    () => Array.fromAsync(null),
                    () => Array.fromAsync(undefined),
                    () => Array.fromAsync([1], 42),
                ]) {
                    try {
                        await call();
                        errs.push('ok');
                    } catch (e) {
                        errs.push(e.name);
                    }
                }
                return errs;
                "#,
            ),
            json!(["TypeError", "TypeError", "TypeError"])
        );
    }
}
