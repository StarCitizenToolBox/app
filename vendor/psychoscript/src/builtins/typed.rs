//! `ArrayBuffer`, `DataView` and the typed arrays besides Uint8Array (`bytes.rs`), from Int8Array to BigUint64Array.
//! Every typed array is a `Kind::Bytes` view of elements on one contiguous byte buffer,
//! a `Kind::Storage` heap object which its `ArrayBuffer` and its other views reference by id; elements are read and
//! written little-endian, with float32 rounding and integer wrapping as in JS.

use super::bytes::{
    self as b, Bytes, Elem, Sink, as_typed, bytes_ref, collect, join_nums, rel_index, this_elements,
};
use super::{arg, incompatible};
use crate::object::*;
use crate::ops::MAX_STRING_LEN;
use crate::value::{Id, Value};
use crate::vm::{Res, Vm};

pub fn setup(vm: &mut Vm) {
    let op = vm.realm.object_proto;
    let ab = vm.plain(op);
    vm.realm.std.array_buffer = ab;
    let ctor = vm.ctor("ArrayBuffer", 1, buffer_ctor, ab, Value::Undef);
    vm.method(ctor, "isView", 1, buffer_is_view);
    super::accessors(vm, ab, &["byteLength"]);
    vm.method(ab, "slice", 2, buffer_slice);

    let dv = vm.plain(op);
    vm.realm.std.data_view = dv;
    vm.ctor("DataView", 1, view_ctor, dv, Value::Undef);
    super::accessors(vm, dv, &["buffer", "byteLength", "byteOffset"]);
    for (i, (name, _)) in VIEW_TYPES.iter().enumerate() {
        let data = Value::Num(i as f64);
        let get = vm.native_fn(VIEW_GETS[i], 1, view_get, data);
        let k = vm.atoms.intern_static(VIEW_GETS[i]);
        vm.define_hidden(dv, k, get);
        let set = vm.native_fn(VIEW_SETS[i], 2, view_set, data);
        let k = vm.atoms.intern_static(VIEW_SETS[i]);
        vm.define_hidden(dv, k, set);
        debug_assert!(VIEW_GETS[i].ends_with(name));
    }

    for (i, elem) in Elem::TYPED[1..].iter().enumerate() {
        let proto = vm.plain(op);
        vm.realm.std.typed[i] = proto;
        let data = Value::Num(elem.code() as f64);
        let ctor = vm.ctor(elem.name(), 3, typed_ctor, proto, data);
        let size = Value::Num(elem.size() as f64);
        for (name, len, f) in [("from", 1, typed_from as NativeFn), ("of", 0, typed_of)] {
            let v = vm.native_fn(name, len, f, data);
            let k = vm.atoms.intern_static(name);
            vm.define_hidden(ctor, k, v);
        }
        vm.constant(ctor, "BYTES_PER_ELEMENT", size);
        vm.constant(proto, "BYTES_PER_ELEMENT", size);
        super::accessors(vm, proto, &["length", "byteLength", "byteOffset", "buffer"]);
        let methods: [(&'static str, u8, NativeFn); 30] = [
            ("at", 1, t_at),
            ("slice", 2, t_slice),
            ("subarray", 2, t_subarray),
            ("set", 1, t_set),
            ("fill", 1, t_fill),
            ("reverse", 0, t_reverse),
            ("sort", 1, t_sort),
            ("toSorted", 1, t_to_sorted),
            ("toReversed", 0, t_to_reversed),
            ("with", 2, t_with),
            ("copyWithin", 2, t_copy_within),
            ("indexOf", 1, t_index_of),
            ("lastIndexOf", 1, t_last_index_of),
            ("includes", 1, t_includes),
            ("join", 1, t_join),
            ("toString", 0, t_to_string),
            ("keys", 0, t_keys),
            ("values", 0, t_values),
            ("entries", 0, t_entries),
            ("map", 1, t_map),
            ("filter", 1, t_filter),
            ("forEach", 1, t_for_each),
            ("some", 1, t_some),
            ("every", 1, t_every),
            ("find", 1, t_find),
            ("findIndex", 1, t_find_index),
            ("findLast", 1, t_find_last),
            ("findLastIndex", 1, t_find_last_index),
            ("reduce", 1, t_reduce),
            ("reduceRight", 1, t_reduce_right),
        ];
        for (name, len, f) in methods {
            let v = vm.native_fn(name, len, f, data);
            let k = vm.atoms.intern_static(name);
            vm.define_hidden(proto, k, v);
        }
        let vk = vm.atoms.intern_static("values");
        let values = vm.get_obj(proto, vk);
        vm.define_hidden(proto, SYM_ITERATOR, values);
    }
}

type NativeFn = crate::vm::NativeFn;

/// The kind a typed-array built-in belongs to, from its callee data.
fn elem_of(vm: &Vm, callee: Id) -> Elem {
    Elem::from_code(vm.native_data(callee).as_num() as u64).unwrap_or(Elem::U8)
}

fn requires_new(vm: &mut Vm, this: &Value, name: &str) -> Result<(), Value> {
    if matches!(this, Value::Uninit) {
        Ok(())
    } else {
        Err(vm.type_error(&format!("Constructor {name} requires 'new'.")))
    }
}

/// ToIndex for a byte offset or a length: undefined is 0, fractions truncate, and a negative one is `None`.
fn to_index(vm: &mut Vm, v: &Value) -> Result<Option<f64>, Value> {
    if let Value::Undef = v {
        return Ok(Some(0.0));
    }
    let n = super::builtin_integer(vm, v)?;
    Ok((n >= 0.0).then_some(n))
}

fn number_text(n: f64) -> String {
    crate::value::num_to_string(n)
}

// ---------- ArrayBuffer ----------

fn buffer_ctor(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    requires_new(vm, &this, "ArrayBuffer")?;
    match to_index(vm, &arg(args, 0))? {
        Some(n) if n <= (vm.gc.max_array_len as usize).saturating_mul(8) as f64 => {
            let data = crate::heap::storage_zeroed(vm, n as usize)?;
            Ok(super::bytes::new_typed(vm, data, Elem::ArrayBuffer))
        }
        _ => Err(vm.range_error("Invalid array buffer length")),
    }
}

fn buffer_is_view(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    let view = as_typed(vm, &arg(args, 0)).is_some() || as_view(vm, &arg(args, 0)).is_some();
    Ok(Value::Bool(view))
}

// ---------- DataView ----------

/// The DataView element types and their sizes in bytes, as the reference lists them.
const VIEW_TYPES: [(&str, usize); 11] = [
    ("Int8", 1),
    ("Uint8", 1),
    ("Int16", 2),
    ("Uint16", 2),
    ("Int32", 4),
    ("Uint32", 4),
    ("Float16", 2),
    ("Float32", 4),
    ("Float64", 8),
    ("BigInt64", 8),
    ("BigUint64", 8),
];
const VIEW_GETS: [&str; 11] = [
    "getInt8",
    "getUint8",
    "getInt16",
    "getUint16",
    "getInt32",
    "getUint32",
    "getFloat16",
    "getFloat32",
    "getFloat64",
    "getBigInt64",
    "getBigUint64",
];
const VIEW_SETS: [&str; 11] = [
    "setInt8",
    "setUint8",
    "setInt16",
    "setUint16",
    "setInt32",
    "setUint32",
    "setFloat16",
    "setFloat32",
    "setFloat64",
    "setBigInt64",
    "setBigUint64",
];
const OUTSIDE: &str = "Offset is outside the bounds of the DataView";

/// The `DataView` `v` is, if it is one.
pub fn as_view(vm: &Vm, v: &Value) -> Option<Bytes> {
    match v {
        Value::Obj(id) => match &vm.heap[*id as usize].kind {
            Kind::Bytes(b) if b.elem == Elem::DataView => Some(**b),
            _ => None,
        },
        _ => None,
    }
}

/// ToIntegerOrInfinity on a number.
fn integer(n: f64) -> f64 {
    if n.is_nan() { 0.0 } else { n.trunc() + 0.0 }
}

/// ToNumber of `v` after ToPrimitive, which may call the program (see `fuel::Conversions`).
fn view_number(vm: &mut Vm, c: &mut super::fuel::Conversions, v: Value) -> Result<f64, Value> {
    let mut list = [v];
    c.convert(vm, &[crate::ops::Hint::Number], &mut list, true)?;
    vm.number_of(&list[0])
}

fn view_ctor(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    requires_new(vm, &this, "DataView")?;
    let Some(buf) = as_array_buffer(vm, &arg(args, 0)) else {
        return Err(vm.type_error("First argument to DataView constructor must be an ArrayBuffer"));
    };
    let mut c = super::fuel::Conversions::default();
    let offset = integer(view_number(vm, &mut c, arg(args, 1))?);
    let available = bytes_ref(vm, buf).len as f64;
    if offset < 0.0 || offset > available {
        let msg = format!(
            "Start offset {} is outside the bounds of the buffer",
            number_text(offset)
        );
        return Err(vm.range_error(&msg));
    }
    let raw = view_number(vm, &mut c, arg(args, 2))?;
    let length = match arg(args, 2) {
        Value::Undef => available - offset,
        _ => integer(raw),
    };
    if length < 0.0 || offset + length > available {
        let msg = format!("Invalid DataView length {}", number_text(length));
        return Err(vm.range_error(&msg));
    }
    let view = Bytes {
        store: bytes_ref(vm, buf).store,
        start: offset as usize,
        len: length as usize,
        buffer: false,
        elem: Elem::DataView,
    };
    let proto = vm.realm.std.data_view;
    let made = Value::Obj(vm.alloc(Obj::new(Some(proto), Kind::Bytes(Box::new(view)))));
    c.finish(vm, Ok(made))
}

/// The DataView a method was called on, and the method's type.
fn this_view(
    vm: &mut Vm,
    this: &Value,
    callee: Id,
    names: &[&str; 11],
) -> Result<(Bytes, usize), Value> {
    let ty = vm.native_data(callee).as_num() as usize % VIEW_TYPES.len();
    match as_view(vm, this) {
        Some(b) => Ok((b, ty)),
        None => Err(incompatible(
            vm,
            &format!("DataView.prototype.{}", names[ty]),
            this,
        )),
    }
}

/// GetViewValue's index: converted, then a RangeError past the safe integers.
fn view_index(vm: &mut Vm, c: &mut super::fuel::Conversions, v: Value) -> Result<f64, Value> {
    let at = integer(view_number(vm, c, v)?);
    if !(0.0..=9007199254740991.0).contains(&at) {
        return Err(vm.range_error(OUTSIDE));
    }
    Ok(at)
}

/// Where element `size` bytes long at `at` starts in the view's storage, if it fits in the view.
fn view_at(vm: &mut Vm, b: &Bytes, at: f64, size: usize) -> Result<usize, Value> {
    if at + size as f64 > b.len as f64 {
        return Err(vm.range_error(OUTSIDE));
    }
    Ok(b.start + at as usize)
}

fn view_get(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let (b, ty) = this_view(vm, &this, callee, &VIEW_GETS)?;
    let mut c = super::fuel::Conversions::default();
    let at = view_index(vm, &mut c, arg(args, 0))?;
    let little = vm.truthy(&arg(args, 1));
    let size = VIEW_TYPES[ty].1;
    let start = view_at(vm, &b, at, size)?;
    let mut raw = [0u8; 8];
    raw[..size].copy_from_slice(&super::bytes::storage(vm, b.store)[start..start + size]);
    if !little {
        raw[..size].reverse();
    }
    let v = match ty {
        0 => Value::Num(raw[0] as i8 as f64),
        1 => Value::Num(raw[0] as f64),
        2 => Value::Num(i16::from_le_bytes([raw[0], raw[1]]) as f64),
        3 => Value::Num(u16::from_le_bytes([raw[0], raw[1]]) as f64),
        4 => Value::Num(i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as f64),
        5 => Value::Num(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as f64),
        6 => Value::Num(super::bytes::f16_to_f64(u16::from_le_bytes([
            raw[0], raw[1],
        ]))),
        7 => Value::Num(f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as f64),
        8 => Value::Num(f64::from_le_bytes(raw)),
        9 => vm.big_small(i64::from_le_bytes(raw) as i128),
        _ => vm.big_small(u64::from_le_bytes(raw) as i128),
    };
    c.finish(vm, Ok(v))
}

fn view_set(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let (b, ty) = this_view(vm, &this, callee, &VIEW_SETS)?;
    let mut c = super::fuel::Conversions::default();
    let at = view_index(vm, &mut c, arg(args, 0))?;
    let mut list = [arg(args, 1)];
    c.convert(vm, &[crate::ops::Hint::Number], &mut list, false)?;
    let size = VIEW_TYPES[ty].1;
    let raw: [u8; 8] = if ty >= 9 {
        let big = vm.bigint_of(&list[0])?;
        super::bytes::big_bytes(vm, &big)
    } else {
        let n = vm.number_of(&list[0])?;
        let mut out = [0u8; 8];
        match ty {
            0 => out[0] = super::bytes::to_i8(n) as u8,
            1 => out[0] = super::bytes::to_u8(n),
            2 => out[..2].copy_from_slice(&super::bytes::to_i16(n).to_le_bytes()),
            3 => out[..2].copy_from_slice(&super::bytes::to_u16(n).to_le_bytes()),
            4 => out[..4].copy_from_slice(&super::bytes::to_i32(n).to_le_bytes()),
            5 => out[..4].copy_from_slice(&super::bytes::to_u32(n).to_le_bytes()),
            6 => out[..2].copy_from_slice(&super::bytes::f64_to_f16(n).to_le_bytes()),
            7 => out[..4].copy_from_slice(&(n as f32).to_le_bytes()),
            _ => out.copy_from_slice(&n.to_le_bytes()),
        }
        out
    };
    let start = view_at(vm, &b, at, size)?;
    let mut raw = raw;
    if !vm.truthy(&arg(args, 2)) {
        raw[..size].reverse();
    }
    super::bytes::storage_mut(vm, b.store)[start..start + size].copy_from_slice(&raw[..size]);
    c.finish(vm, Ok(Value::Undef))
}

fn this_buffer(vm: &mut Vm, this: &Value, name: &str) -> Result<Id, Value> {
    if let Value::Obj(id) = this
        && let Kind::Bytes(b) = &vm.heap[*id as usize].kind
        && b.elem == Elem::ArrayBuffer
    {
        return Ok(*id);
    }
    Err(incompatible(
        vm,
        &format!("ArrayBuffer.prototype.{name}"),
        this,
    ))
}

fn buffer_slice(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = this_buffer(vm, &this, "slice")?;
    let len = bytes_ref(vm, id).len;
    let s = rel_index(vm, &arg(args, 0), len, 0)?;
    let e = rel_index(vm, &arg(args, 1), len, len)?.max(s);
    let data = bytes_ref(vm, id).data(vm)[s..e].to_vec();
    Ok(super::bytes::new_typed(vm, data, Elem::ArrayBuffer))
}

/// A view of `elem` on the `ArrayBuffer` `buf`, as `new Float32Array(buffer, byteOffset, length)` makes it.
pub fn from_buffer(vm: &mut Vm, elem: Elem, buf: Id, offset: &Value, length: &Value) -> Res {
    let (name, size) = (elem.name(), elem.size());
    let total = bytes_ref(vm, buf).len;
    let Some(start) = to_index(vm, offset)? else {
        let s = vm.string_of(offset)?;
        let s = vm.text(s).to_owned();
        return Err(vm.range_error(&format!(
            "Start offset {s} is outside the bounds of the buffer"
        )));
    };
    if start % size as f64 != 0.0 {
        return Err(vm.range_error(&format!(
            "start offset of {name} should be a multiple of {size}"
        )));
    }
    let len = if let Value::Undef = length {
        if !total.is_multiple_of(size) {
            return Err(vm.range_error(&format!(
                "byte length of {name} should be a multiple of {size}"
            )));
        }
        if start > total as f64 {
            return Err(vm.range_error(&format!(
                "Start offset {} is outside the bounds of the buffer",
                number_text(start)
            )));
        }
        (total - start as usize) / size
    } else {
        match to_index(vm, length)? {
            Some(n) if start + n * size as f64 <= total as f64 => n as usize,
            _ => {
                let s = vm.string_of(length)?;
                let s = vm.text(s).to_owned();
                return Err(vm.range_error(&format!("Invalid typed array length: {s}")));
            }
        }
    };
    let view = Bytes {
        store: bytes_ref(vm, buf).store,
        start: start as usize,
        len,
        buffer: false,
        elem,
    };
    let proto = vm.realm.std.typed_proto(elem);
    Ok(Value::Obj(
        vm.alloc(Obj::new(Some(proto), Kind::Bytes(Box::new(view)))),
    ))
}

/// The `ArrayBuffer` `v` is, if it is one.
pub fn as_array_buffer(vm: &Vm, v: &Value) -> Option<Id> {
    match v {
        Value::Obj(id) => match &vm.heap[*id as usize].kind {
            Kind::Bytes(b) if b.elem == Elem::ArrayBuffer => Some(*id),
            _ => None,
        },
        _ => None,
    }
}

// ---------- the typed arrays ----------

fn typed_ctor(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let elem = elem_of(vm, callee);
    let name = elem.name();
    requires_new(vm, &this, name)?;
    let source = arg(args, 0);
    if let Some(buf) = as_array_buffer(vm, &source) {
        return from_buffer(vm, elem, buf, &arg(args, 1), &arg(args, 2));
    }
    if vm.type_of(&source) == "object" && !matches!(source, Value::Null) {
        let what = format!("new {name}(...)");
        return collect(vm, &source, &what, None, false, Sink::New(elem), callee);
    }
    let n = super::bytes::typed_length(vm, &source)?;
    let Some(bytes) = n.checked_mul(elem.size()) else {
        return Err(vm.range_error("Invalid typed array length"));
    };
    let data = crate::heap::storage_zeroed(vm, bytes)?;
    Ok(super::bytes::new_typed(vm, data, elem))
}

fn typed_from(vm: &mut Vm, _this: Value, args: &[Value], callee: Id) -> Res {
    let elem = elem_of(vm, callee);
    let what = format!("{}.from", elem.name());
    let mapper = match arg(args, 1) {
        Value::Undef => None,
        f => Some((super::require_callback(vm, &f, &what)?, arg(args, 2))),
    };
    collect(
        vm,
        &arg(args, 0),
        &what,
        mapper,
        true,
        Sink::New(elem),
        callee,
    )
}

fn typed_of(vm: &mut Vm, _this: Value, args: &[Value], callee: Id) -> Res {
    let elem = elem_of(vm, callee);
    let Some(bytes) = args.len().checked_mul(elem.size()) else {
        return Err(vm.range_error("Invalid typed array length"));
    };
    let mut data = Vec::with_capacity(bytes);
    for a in args {
        let raw = super::bytes::element_bytes(vm, elem, a)?;
        data.extend_from_slice(&raw[..elem.size()]);
    }
    Ok(super::bytes::new_typed(vm, data, elem))
}

/// The typed array a method was called on, any kind but an `ArrayBuffer`.
fn this_typed(vm: &mut Vm, this: &Value, callee: Id, name: &str) -> Result<Id, Value> {
    if let Value::Obj(id) = this
        && let Kind::Bytes(b) = &vm.heap[*id as usize].kind
        && b.elem != Elem::ArrayBuffer
    {
        return Ok(*id);
    }
    let kind = elem_of(vm, callee).name();
    Err(incompatible(vm, &format!("{kind}.prototype.{name}"), this))
}

fn range(vm: &mut Vm, id: Id, args: &[Value]) -> Result<(usize, usize), Value> {
    let len = bytes_ref(vm, id).len;
    let start = rel_index(vm, &arg(args, 0), len, 0)?;
    let end = rel_index(vm, &arg(args, 1), len, len)?;
    Ok((start, end.max(start)))
}

fn t_at(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_typed(vm, &this, callee, "at")?;
    let len = bytes_ref(vm, id).len as f64;
    let mut i = super::builtin_integer(vm, &arg(args, 0))?;
    if i < 0.0 {
        i += len;
    }
    if i < 0.0 || i >= len {
        return Ok(Value::Undef);
    }
    Ok(bytes_ref(vm, id)
        .value(vm, i as usize)
        .unwrap_or(Value::Undef))
}

fn t_slice(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_typed(vm, &this, callee, "slice")?;
    let (s, e) = range(vm, id, args)?;
    let b = bytes_ref(vm, id);
    let (data, elem) = (b.view(s, e, false).to_vec(vm), b.elem);
    Ok(super::bytes::new_typed(vm, data, elem))
}

fn t_subarray(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_typed(vm, &this, callee, "subarray")?;
    let (s, e) = range(vm, id, args)?;
    let b = bytes_ref(vm, id);
    let view = b.view(s, e, false);
    let proto = vm.realm.std.typed_proto(view.elem);
    Ok(Value::Obj(
        vm.alloc(Obj::new(Some(proto), Kind::Bytes(Box::new(view)))),
    ))
}

fn t_set(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_typed(vm, &this, callee, "set")?;
    if !matches!(arg(args, 1), Value::Undef) {
        super::builtin_number(vm, &arg(args, 1))?;
    }
    let what = format!("{}.set", bytes_ref(vm, id).elem.name());
    let into = Sink::Set {
        target: id,
        offset: arg(args, 1),
    };
    collect(vm, &arg(args, 0), &what, None, true, into, callee)
}

fn t_fill(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_typed(vm, &this, callee, "fill")?;
    let one = super::bytes::element_bytes(vm, bytes_ref(vm, id).elem, &arg(args, 0))?;
    let len = bytes_ref(vm, id).len;
    let s = rel_index(vm, &arg(args, 1), len, 0)?;
    let e = rel_index(vm, &arg(args, 2), len, len)?;
    if e <= s {
        return Ok(this);
    }
    let b = bytes_ref(vm, id);
    let size = b.elem.size();
    let Some(target) = b.data_mut(vm).get_mut(s * size..e * size) else {
        return Ok(this);
    };
    let first = one[0];
    if size == 1 || one[..size].iter().all(|&byte| byte == first) {
        target.fill(first);
    } else {
        match size {
            2 => {
                let pat = [one[0], one[1]];
                let (chunks, _) = target.as_chunks_mut::<2>();
                chunks.fill(pat);
            }
            4 => {
                let pat = [one[0], one[1], one[2], one[3]];
                let (chunks, _) = target.as_chunks_mut::<4>();
                chunks.fill(pat);
            }
            8 => {
                let pat = [
                    one[0], one[1], one[2], one[3], one[4], one[5], one[6], one[7],
                ];
                let (chunks, _) = target.as_chunks_mut::<8>();
                chunks.fill(pat);
            }
            _ => {
                for c in target.chunks_exact_mut(size) {
                    c.copy_from_slice(&one[..size]);
                }
            }
        }
    }
    Ok(this)
}

fn t_reverse(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    let id = this_typed(vm, &this, callee, "reverse")?;
    let b = bytes_ref(vm, id);
    let size = b.elem.size();
    let bytes = b.data_mut(vm);
    let reversed: Vec<u8> = bytes.chunks_exact(size).rev().flatten().copied().collect();
    bytes.copy_from_slice(&reversed);
    Ok(this)
}

/// A search value: only a number can equal an element.
fn search(v: &Value) -> Option<f64> {
    match v {
        Value::Num(n) => Some(*n),
        _ => None,
    }
}

/// The elements as a search compares them, with the search value; `None` when it can't equal any. A BigInt kind's
/// compare exactly: each is 1 when it equals the BigInt searched for, else 0, and the search is for 1.
fn searched(vm: &Vm, id: Id, v: &Value) -> Option<(Vec<f64>, f64)> {
    let b = bytes_ref(vm, id);
    if !b.elem.is_big() {
        return search(v).map(|x| (b.nums(vm), x));
    }
    let Value::Big(x) = v else { return None };
    let x = vm.big(*x).to_string().parse::<i128>().ok();
    let hits = (0..b.len)
        .map(|i| {
            if x.is_some() && b.big(vm, i) == x {
                1.0
            } else {
                0.0
            }
        })
        .collect();
    Some((hits, 1.0))
}

fn t_index_of(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_typed(vm, &this, callee, "indexOf")?;
    let len = bytes_ref(vm, id).len;
    let from = rel_index(vm, &arg(args, 1), len, 0)?;
    let Some((data, x)) = searched(vm, id, &arg(args, 0)) else {
        return Ok(Value::Num(-1.0));
    };
    Ok(Value::Num(
        (from..len)
            .find(|i| data[*i] == x)
            .map_or(-1.0, |i| i as f64),
    ))
}

fn t_last_index_of(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_typed(vm, &this, callee, "lastIndexOf")?;
    let len = bytes_ref(vm, id).len as f64;
    let from = if args.len() < 2 {
        len - 1.0
    } else {
        let n = super::builtin_integer(vm, &args[1])?;
        if n < 0.0 { len + n } else { n.min(len - 1.0) }
    };
    let Some((data, x)) = searched(vm, id, &arg(args, 0)) else {
        return Ok(Value::Num(-1.0));
    };
    if from < 0.0 {
        return Ok(Value::Num(-1.0));
    }
    Ok(Value::Num(
        (0..=from as usize)
            .rev()
            .find(|i| data[*i] == x)
            .map_or(-1.0, |i| i as f64),
    ))
}

fn t_includes(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_typed(vm, &this, callee, "includes")?;
    let len = bytes_ref(vm, id).len;
    let from = rel_index(vm, &arg(args, 1), len, 0)?;
    let Some((data, x)) = searched(vm, id, &arg(args, 0)) else {
        return Ok(Value::Bool(false));
    };
    Ok(Value::Bool(
        data[from.min(len)..]
            .iter()
            .any(|v| *v == x || (v.is_nan() && x.is_nan())),
    ))
}

fn t_join(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_typed(vm, &this, callee, "join")?;
    let sep = match arg(args, 0) {
        Value::Undef => ",".to_owned(),
        v => {
            let s = vm.string_of(&v)?;
            vm.text(s).to_owned()
        }
    };
    let out = join_nums(vm, &bytes_ref(vm, id), &sep);
    if out.len() > MAX_STRING_LEN {
        return Err(vm.range_error("Invalid string length"));
    }
    Ok(vm.string_val(out))
}

fn t_to_string(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    let id = this_typed(vm, &this, callee, "toString")?;
    let out = join_nums(vm, &bytes_ref(vm, id), ",");
    Ok(vm.string_val(out))
}

fn t_iter(vm: &mut Vm, this: &Value, callee: Id, name: &str, kind: IterKind) -> Res {
    let id = this_typed(vm, this, callee, name)?;
    Ok(super::iterator::exotic_iter(vm, id, kind))
}

fn t_keys(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    t_iter(vm, &this, callee, "keys", IterKind::Keys)
}

fn t_values(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    t_iter(vm, &this, callee, "values", IterKind::Values)
}

fn t_entries(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    t_iter(vm, &this, callee, "entries", IterKind::Entries)
}

// The methods below are #152's `%TypedArray%.prototype` ones, which every kind but Uint8Array (`bytes.rs`, as the
// reference's `dev` has it) gets: they take a typed array of any kind, name `%TypedArray%` and `TypedArray` in their
// errors, and convert their index arguments through a program `valueOf`.

/// How a default sort orders two elements of `elem`: numerically, -0 before +0 and NaN last.
fn element_order(elem: Elem, x: &[u8], y: &[u8]) -> std::cmp::Ordering {
    if elem.is_big() {
        return elem.read_big(x).cmp(&elem.read_big(y));
    }
    let (x, y) = (elem.read(x), elem.read(y));
    match (x.is_nan(), y.is_nan()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        _ => x.total_cmp(&y),
    }
}

/// Sorts the typed array `id` in place without a comparator.
fn sort_elements(vm: &mut Vm, id: Id) {
    let view = bytes_ref(vm, id);
    let (elem, size) = (view.elem, view.elem.size());
    let data = view.data(vm);
    let mut order: Vec<&[u8]> = data.chunks_exact(size).collect();
    order.sort_by(|x, y| element_order(elem, x, y));
    let sorted = order.concat();
    view.data_mut(vm).copy_from_slice(&sorted);
}

/// The elements of the typed array `id`, as the program reads them.
fn element_values(vm: &mut Vm, id: Id) -> Vec<Value> {
    let view = bytes_ref(vm, id);
    (0..view.len)
        .map(|i| view.value(vm, i).unwrap_or(Value::Undef))
        .collect()
}

fn t_sort(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_elements(vm, &this, "sort")?;
    let cmp = arg(args, 0);
    if let Value::Undef = cmp {
        sort_elements(vm, id);
        return Ok(this);
    }
    super::array::sort_comparator(vm, &cmp, "TypedArray.sort")?;
    let list = element_values(vm, id);
    super::array::sort_with(vm, callee, this, list, cmp, 0, super::array::SORT_BYTES)
}

/// A copy of the typed array `id`'s elements, of its kind (TypedArrayCreateSameType: a Buffer's are a Uint8Array).
fn same_kind(vm: &mut Vm, id: Id, data: Vec<u8>) -> Value {
    let elem = bytes_ref(vm, id).elem;
    b::new_typed(vm, data, elem)
}

fn t_to_sorted(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_elements(vm, &this, "toSorted")?;
    let data = bytes_ref(vm, id).to_vec(vm);
    let copy = same_kind(vm, id, data);
    let Some(copy_id) = copy.as_obj() else {
        return Ok(copy);
    };
    let cmp = arg(args, 0);
    if let Value::Undef = cmp {
        sort_elements(vm, copy_id);
        return Ok(copy);
    }
    super::array::sort_comparator(vm, &cmp, "TypedArray.toSorted")?;
    let list = element_values(vm, copy_id);
    super::array::sort_with(vm, callee, copy, list, cmp, 0, super::array::SORT_BYTES)
}

fn t_to_reversed(vm: &mut Vm, this: Value, _args: &[Value], _: Id) -> Res {
    let id = this_elements(vm, &this, "toReversed")?;
    let view = bytes_ref(vm, id);
    let data: Vec<u8> = view
        .data(vm)
        .chunks_exact(view.elem.size())
        .rev()
        .flatten()
        .copied()
        .collect();
    Ok(same_kind(vm, id, data))
}

/// Converts `list` through the program's `valueOf` when one is an object, as #152's `integers` and `element` do; a
/// list of primitives is left as it is.
fn primitives(
    vm: &mut Vm,
    c: &mut super::fuel::Conversions,
    list: &mut [Value],
    coerce: bool,
) -> Result<(), Value> {
    if list.iter().any(|v| matches!(v, Value::Obj(_))) {
        c.convert(vm, &[crate::ops::Hint::Number], list, coerce)?;
    }
    Ok(())
}

fn t_with(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = this_elements(vm, &this, "with")?;
    let mut c = super::fuel::Conversions::default();
    let mut index = [arg(args, 0)];
    primitives(vm, &mut c, &mut index, true)?;
    let index = match index[0] {
        Value::Undef => 0.0,
        v => super::builtin_integer(vm, &v)?,
    };
    // The value is converted before the index is checked, as in JS.
    let mut value = [arg(args, 1)];
    primitives(vm, &mut c, &mut value, false)?;
    let view = bytes_ref(vm, id);
    let raw = b::element_bytes(vm, view.elem, &value[0])?;
    let len = view.len as f64;
    let at = if index < 0.0 { len + index } else { index };
    if at < 0.0 || at >= len {
        return Err(vm.range_error("Invalid typed array index"));
    }
    let size = view.elem.size();
    let mut data = view.to_vec(vm);
    let at = at as usize * size;
    data[at..at + size].copy_from_slice(&raw[..size]);
    let made = same_kind(vm, id, data);
    c.finish(vm, Ok(made))
}

fn t_copy_within(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = this_elements(vm, &this, "copyWithin")?;
    let mut c = super::fuel::Conversions::default();
    let mut list = [arg(args, 0), arg(args, 1), arg(args, 2)];
    primitives(vm, &mut c, &mut list, true)?;
    // An undefined argument stays undefined, its default, once converted.
    for (i, v) in list.iter_mut().enumerate() {
        if let Value::Undef = arg(args, i) {
            *v = Value::Undef;
        }
    }
    let view = bytes_ref(vm, id);
    let len = view.len;
    let to = rel_index(vm, &list[0], len, 0)?;
    let from = rel_index(vm, &list[1], len, 0)?;
    let end = rel_index(vm, &list[2], len, len)?;
    let count = end.saturating_sub(from).min(len - to);
    if count > 0 {
        let size = view.elem.size();
        let start = view.start;
        b::storage_mut(vm, view.store).copy_within(
            start + from * size..start + (from + count) * size,
            start + to * size,
        );
    }
    c.finish(vm, Ok(this))
}

fn t_map(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    b::walk(vm, this, args, callee, b::MAP, "map", true)
}

fn t_filter(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    b::walk(vm, this, args, callee, b::FILTER, "filter", true)
}

fn t_for_each(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    b::walk(vm, this, args, callee, b::FOR_EACH, "forEach", true)
}

fn t_some(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    b::walk(vm, this, args, callee, b::SOME, "some", true)
}

fn t_every(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    b::walk(vm, this, args, callee, b::EVERY, "every", true)
}

fn t_find(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    b::walk(vm, this, args, callee, b::FIND, "find", true)
}

fn t_find_index(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    b::walk(vm, this, args, callee, b::FIND_INDEX, "findIndex", true)
}

fn t_find_last(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    b::walk(vm, this, args, callee, b::FIND_LAST, "findLast", true)
}

fn t_find_last_index(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    b::walk(
        vm,
        this,
        args,
        callee,
        b::FIND_LAST_INDEX,
        "findLastIndex",
        true,
    )
}

fn t_reduce(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    b::reduce(vm, this, args, callee, false, true)
}

fn t_reduce_right(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    b::reduce(vm, this, args, callee, true, true)
}

/// A typed array (or `ArrayBuffer`) over the bytes a host function returned, without copying them: the program's own
/// buffer again for a handle the call got, or the host's bytes, which become the program's.
pub fn from_host(vm: &mut Vm, t: &crate::TypedArray, label: &str) -> Res {
    super::ensure(vm, super::bytes::group_of(t.kind));
    let known = vm.lends.iter().find(|(_, h)| h.same(&t.buf));
    let store = match known {
        Some((store, _)) => *store,
        None => {
            let data = std::mem::take(&mut *t.buf.lock());
            let store = super::bytes::new_storage(vm, data);
            vm.lends.push((store, t.buf.clone()));
            store
        }
    };
    let view = Bytes {
        store,
        start: t.start,
        len: t.len,
        buffer: false,
        elem: t.kind,
    };
    if view.start + view.byte_len() > super::bytes::storage(vm, store).len() {
        return Err(vm.type_error(&format!(
            "{label} returned a {} whose bytes are gone: a typed array a host function gets is only valid during that call.",
            t.kind.name()
        )));
    }
    let proto = vm.realm.std.typed_proto(t.kind);
    let id = vm.alloc(Obj::new(Some(proto), Kind::Bytes(Box::new(view))));
    if t.kind == Elem::ArrayBuffer && vm.heap[store as usize].proto().is_none() {
        vm.heap[store as usize].set_proto(Some(id));
    }
    Ok(Value::Obj(id))
}
