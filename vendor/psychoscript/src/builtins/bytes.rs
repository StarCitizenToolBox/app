//! Uint8Array, TextEncoder, TextDecoder, atob and btoa.

use super::{arg, describe_value, fuel, incompatible};
use crate::native::{FOR_OF_SLOTS, Flow, ForOf, Frame, Input, Step};
use crate::object::*;
use crate::ops::MAX_STRING_LEN;
use crate::value::{Id, Slot, Value};
use crate::vm::{Res, Vm};

/// What a typed array holds, or `ArrayBuffer` for an `ArrayBuffer` and `DataView` for a `DataView`, which have no
/// elements of their own: their length is in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Elem {
    U8,
    U16,
    U32,
    I32,
    F32,
    F64,
    ArrayBuffer,
    DataView,
    I8,
    /// A Uint8ClampedArray.
    U8C,
    I16,
    F16,
    BigI64,
    BigU64,
}

impl Elem {
    /// The typed arrays, in the order their globals are set up.
    pub const TYPED: [Elem; 12] = [
        Elem::U8,
        Elem::U16,
        Elem::U32,
        Elem::I32,
        Elem::F32,
        Elem::F64,
        Elem::I8,
        Elem::U8C,
        Elem::I16,
        Elem::F16,
        Elem::BigI64,
        Elem::BigU64,
    ];

    /// Whether its elements are BigInts.
    pub fn is_big(self) -> bool {
        matches!(self, Elem::BigI64 | Elem::BigU64)
    }

    /// Whether it is a typed array, with elements: not an `ArrayBuffer` or a `DataView`.
    pub fn has_elements(self) -> bool {
        !matches!(self, Elem::ArrayBuffer | Elem::DataView)
    }

    pub fn size(self) -> usize {
        match self {
            Elem::U8 | Elem::ArrayBuffer | Elem::DataView | Elem::I8 | Elem::U8C => 1,
            Elem::U16 | Elem::I16 | Elem::F16 => 2,
            Elem::U32 | Elem::I32 | Elem::F32 => 4,
            Elem::F64 | Elem::BigI64 | Elem::BigU64 => 8,
        }
    }

    /// The constructor's name.
    pub fn name(self) -> &'static str {
        match self {
            Elem::U8 => "Uint8Array",
            Elem::U16 => "Uint16Array",
            Elem::U32 => "Uint32Array",
            Elem::I32 => "Int32Array",
            Elem::F32 => "Float32Array",
            Elem::F64 => "Float64Array",
            Elem::ArrayBuffer => "ArrayBuffer",
            Elem::DataView => "DataView",
            Elem::I8 => "Int8Array",
            Elem::U8C => "Uint8ClampedArray",
            Elem::I16 => "Int16Array",
            Elem::F16 => "Float16Array",
            Elem::BigI64 => "BigInt64Array",
            Elem::BigU64 => "BigUint64Array",
        }
    }

    pub fn code(self) -> u8 {
        self as u8
    }

    pub fn from_code(c: u64) -> Option<Elem> {
        [
            Elem::U8,
            Elem::U16,
            Elem::U32,
            Elem::I32,
            Elem::F32,
            Elem::F64,
            Elem::ArrayBuffer,
            Elem::DataView,
            Elem::I8,
            Elem::U8C,
            Elem::I16,
            Elem::F16,
            Elem::BigI64,
            Elem::BigU64,
        ]
        .get(c as usize)
        .copied()
    }

    /// The element little-endian at the start of `b`.
    #[inline]
    pub fn read(self, b: &[u8]) -> f64 {
        match self {
            Elem::U8 | Elem::U8C | Elem::ArrayBuffer | Elem::DataView => b[0] as f64,
            Elem::U32 => u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
            Elem::I32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
            Elem::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64,
            Elem::F64 => f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            Elem::U16 => u16::from_le_bytes([b[0], b[1]]) as f64,
            Elem::I8 => b[0] as i8 as f64,
            Elem::I16 => i16::from_le_bytes([b[0], b[1]]) as f64,
            Elem::F16 => f16_to_f64(u16::from_le_bytes([b[0], b[1]])),
            // A BigInt's value as the nearest number: `big` reads it exactly.
            Elem::BigI64 => {
                i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as f64
            }
            Elem::BigU64 => {
                u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as f64
            }
        }
    }

    /// A BigInt element little-endian at the start of `b`, exactly.
    pub fn read_big(self, b: &[u8]) -> i128 {
        let raw = [b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]];
        match self {
            Elem::BigU64 => u64::from_le_bytes(raw) as i128,
            _ => i64::from_le_bytes(raw) as i128,
        }
    }

    /// Writes `n` little-endian at the start of `out`, converted as a JS typed array does: float32 rounding, integer
    /// wrapping. A NaN is the canonical quiet NaN.
    #[inline]
    pub fn write(self, n: f64, out: &mut [u8]) {
        match self {
            Elem::U8 | Elem::ArrayBuffer | Elem::DataView => out[0] = to_u8(n),
            Elem::U8C => out[0] = to_u8_clamped(n),
            Elem::U32 => out[..4].copy_from_slice(&to_u32(n).to_le_bytes()),
            Elem::I32 => out[..4].copy_from_slice(&to_i32(n).to_le_bytes()),
            Elem::F32 => {
                let f = if n.is_nan() { f32::NAN } else { n as f32 };
                out[..4].copy_from_slice(&f.to_le_bytes());
            }
            Elem::F64 => {
                let f = if n.is_nan() { f64::NAN } else { n };
                out[..8].copy_from_slice(&f.to_le_bytes());
            }
            Elem::U16 => out[..2].copy_from_slice(&to_u16(n).to_le_bytes()),
            Elem::I8 => out[0] = to_i8(n) as u8,
            Elem::I16 => out[..2].copy_from_slice(&to_i16(n).to_le_bytes()),
            Elem::F16 => out[..2].copy_from_slice(&f64_to_f16(n).to_le_bytes()),
            // A number into a BigInt element only from the host's side; the program's writes take BigInts.
            Elem::BigI64 | Elem::BigU64 => {
                let i = if n.is_finite() { n.trunc() as i64 } else { 0 };
                out[..8].copy_from_slice(&i.to_le_bytes());
            }
        }
    }

    /// `values` as this kind's bytes.
    pub fn encode(self, values: &[f64]) -> Vec<u8> {
        let size = self.size();
        let mut out = vec![0; values.len() * size];
        for (i, v) in values.iter().enumerate() {
            self.write(*v, &mut out[i * size..]);
        }
        out
    }
}

/// A half-precision float's value.
pub fn f16_to_f64(h: u16) -> f64 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = (h >> 10) & 0x1f;
    let frac = (h & 0x3ff) as f64;
    sign * match exp {
        0 => frac * 2f64.powi(-24),
        0x1f if frac == 0.0 => f64::INFINITY,
        0x1f => f64::NAN,
        e => (1.0 + frac / 1024.0) * 2f64.powi(e as i32 - 15),
    }
}

/// `n` rounded to the nearest half-precision float, ties to even, as its bits.
pub fn f64_to_f16(n: f64) -> u16 {
    if n.is_nan() {
        return 0x7e00;
    }
    let sign = if n.is_sign_negative() { 0x8000 } else { 0 };
    let a = n.abs();
    if a < 2f64.powi(-14) {
        // Subnormal: a multiple of 2^-24, which may round up to the smallest normal.
        return sign | (a * 2f64.powi(24)).round_ties_even() as u16;
    }
    let e = ((a.to_bits() >> 52) & 0x7ff) as i32 - 1023;
    if e > 15 {
        return sign | 0x7c00;
    }
    let mut m = (a * 2f64.powi(10 - e)).round_ties_even();
    let mut e = e;
    if m == 2048.0 {
        m = 1024.0;
        e += 1;
    }
    if e > 15 {
        return sign | 0x7c00;
    }
    sign | (((e + 15) as u16) << 10) | (m as u16 - 1024)
}

/// `v` as an element of `elem`, its bytes little-endian: ToNumber then the kind's conversion, or ToBigInt for a BigInt
/// kind, without the program's own methods.
pub fn element_bytes(vm: &mut Vm, elem: Elem, v: &Value) -> Result<[u8; 8], Value> {
    let mut raw = [0u8; 8];
    if elem.is_big() {
        let p = match v {
            Value::Obj(_) => {
                let s = super::builtin_string(vm, v)?;
                vm.string_val(s)
            }
            v => *v,
        };
        let big = vm.bigint_of(&p)?;
        return Ok(big_bytes(vm, &big));
    }
    let n = super::builtin_number(vm, v)?;
    elem.write(n, &mut raw);
    Ok(raw)
}

/// The low 64 bits of BigInt `v`, in two's complement (ToBigInt64 and ToBigUint64 as bytes).
pub fn big_bytes(vm: &Vm, v: &Value) -> [u8; 8] {
    let Value::Big(id) = v else { return [0; 8] };
    let n = vm.big(*id);
    let mut le = n.to_signed_bytes_le();
    let fill = if n.sign() == num_bigint::Sign::Minus {
        0xff
    } else {
        0
    };
    le.resize(8, fill);
    le[..8].try_into().unwrap_or([0; 8])
}

/// ToUint32: modulo 2^32, with NaN and infinities as 0.
#[inline]
pub fn to_u32(n: f64) -> u32 {
    if (0.0..4294967296.0).contains(&n) {
        return n as u32;
    }
    to_u32_slow(n)
}

#[cold]
#[inline(never)]
fn to_u32_slow(n: f64) -> u32 {
    if !n.is_finite() {
        return 0;
    }
    n.trunc().rem_euclid(4294967296.0) as u32
}

/// ToInt32: signed 32-bit two's complement, with NaN and infinities as 0.
#[inline]
pub fn to_i32(n: f64) -> i32 {
    if (-2147483648.0..2147483648.0).contains(&n) {
        return n as i32;
    }
    to_u32_slow(n) as i32
}

/// ToUint16: modulo 2^16, with NaN and infinities as 0.
#[inline]
pub fn to_u16(n: f64) -> u16 {
    if (0.0..65536.0).contains(&n) {
        return n as u16;
    }
    to_u16_slow(n)
}

#[cold]
#[inline(never)]
fn to_u16_slow(n: f64) -> u16 {
    if !n.is_finite() {
        return 0;
    }
    n.trunc().rem_euclid(65536.0) as u16
}

/// ToInt16: signed 16-bit two's complement, with NaN and infinities as 0.
#[inline]
pub fn to_i16(n: f64) -> i16 {
    if (-32768.0..32768.0).contains(&n) {
        return n as i16;
    }
    to_u16_slow(n) as i16
}

/// ToInt8: signed 8-bit two's complement, with NaN and infinities as 0.
#[inline]
pub fn to_i8(n: f64) -> i8 {
    if (-128.0..128.0).contains(&n) {
        return n as i8;
    }
    to_u8_slow(n) as i8
}

/// ToUint8Clamp: NaN is 0, clamped to 0..=255, rounding half to even.
#[inline]
pub fn to_u8_clamped(n: f64) -> u8 {
    if (0.0..=255.0).contains(&n) {
        return n.round_ties_even() as u8;
    }
    if n > 255.0 { 255 } else { 0 }
}

/// A typed array: a view of `len` elements at byte `start` of a storage object, a `Kind::Storage` heap object that
/// holds the buffer's bytes and that its views and its `ArrayBuffer` reference by id. An `ArrayBuffer` (`elem`
/// `ArrayBuffer`) is the whole buffer, `len` bytes from 0. A run's objects are its own, so the bytes need no lock.
#[derive(Clone, Copy)]
pub struct Bytes {
    pub store: Id,
    pub start: usize,
    pub len: usize,
    /// A Node Buffer: text conversions default to UTF-8.
    pub buffer: bool,
    pub elem: Elem,
}

/// The bytes of storage object `store`; none if it is not one.
#[inline(always)]
pub fn storage(vm: &Vm, store: Id) -> &[u8] {
    match &vm.heap[store as usize].kind {
        Kind::Storage(data) => data,
        _ => &[],
    }
}

/// The bytes of storage object `store`, to write; none if it is not one. A write to bytes needs no collector
/// barrier, as bytes hold no references: this reads the heap past it.
#[inline(always)]
pub fn storage_mut(vm: &mut Vm, store: Id) -> &mut [u8] {
    match vm.heap.bytes_of(store) {
        Some(data) => data.as_mut_slice(),
        None => &mut [],
    }
}

/// A new storage object holding `data`.
pub fn new_storage(vm: &mut Vm, data: Vec<u8>) -> Id {
    if let Some(m) = vm.heap_meter.as_deref_mut() {
        m.debt += data.len() as u64;
    }
    vm.alloc(Obj::new(None, Kind::Storage(data)))
}

impl Bytes {
    /// A typed array (or an `ArrayBuffer`) of `elem` over all of storage object `store`, which holds `bytes` bytes.
    pub fn whole(store: Id, bytes: usize, elem: Elem, buffer: bool) -> Bytes {
        Bytes {
            store,
            start: 0,
            len: bytes / elem.size(),
            buffer,
            elem,
        }
    }

    /// The view's length in bytes.
    pub fn byte_len(&self) -> usize {
        self.len * self.elem.size()
    }

    /// The view's bytes.
    #[inline(always)]
    pub fn data<'v>(&self, vm: &'v Vm) -> &'v [u8] {
        storage(vm, self.store)
            .get(self.start..self.start + self.byte_len())
            .unwrap_or(&[])
    }

    /// The view's bytes, to write.
    #[inline(always)]
    pub fn data_mut<'v>(&self, vm: &'v mut Vm) -> &'v mut [u8] {
        let (start, end) = (self.start, self.start + self.byte_len());
        storage_mut(vm, self.store)
            .get_mut(start..end)
            .unwrap_or(&mut [])
    }

    /// The view's bytes, copied.
    pub fn to_vec(self, vm: &Vm) -> Vec<u8> {
        self.data(vm).to_vec()
    }

    /// The byte at `i` of a Uint8Array.
    pub fn get(&self, vm: &Vm, i: usize) -> Option<u8> {
        self.data(vm).get(i).copied()
    }

    /// Writes the byte at `i` of a Uint8Array.
    pub fn put(&self, vm: &mut Vm, i: usize, v: u8) {
        if let Some(slot) = self.data_mut(vm).get_mut(i) {
            *slot = v;
        }
    }

    /// The element at `i`, as a number.
    #[inline]
    pub fn num(&self, vm: &Vm, i: usize) -> Option<f64> {
        if i >= self.len {
            return None;
        }
        let buf = storage(vm, self.store);
        match self.elem {
            Elem::U8 | Elem::U8C => self
                .start
                .checked_add(i)
                .and_then(|at| buf.get(at))
                .map(|&b| b as f64),
            Elem::U32 => buf
                .get(self.start..)?
                .as_chunks::<4>()
                .0
                .get(i)
                .map(|&b| u32::from_le_bytes(b) as f64),
            Elem::I32 => buf
                .get(self.start..)?
                .as_chunks::<4>()
                .0
                .get(i)
                .map(|&b| i32::from_le_bytes(b) as f64),
            Elem::F32 => buf
                .get(self.start..)?
                .as_chunks::<4>()
                .0
                .get(i)
                .map(|&b| f32::from_le_bytes(b) as f64),
            Elem::F64 => buf
                .get(self.start..)?
                .as_chunks::<8>()
                .0
                .get(i)
                .map(|&b| f64::from_le_bytes(b)),
            elem => {
                let tail = buf.get(self.start..)?;
                let size = elem.size();
                let at = i.checked_mul(size)?;
                let end = at.checked_add(size)?;
                tail.get(at..end).map(|b| elem.read(b))
            }
        }
    }

    /// Writes the element at `i`, converted; an index out of range writes nothing.
    #[inline]
    pub fn set_num(&self, vm: &mut Vm, i: usize, n: f64) {
        if i >= self.len {
            return;
        }
        let buf = storage_mut(vm, self.store);
        match self.elem {
            Elem::U8 => {
                if let Some(at) = self.start.checked_add(i)
                    && let Some(slot) = buf.get_mut(at)
                {
                    *slot = to_u8(n);
                }
            }
            Elem::U8C => {
                if let Some(at) = self.start.checked_add(i)
                    && let Some(slot) = buf.get_mut(at)
                {
                    *slot = to_u8_clamped(n);
                }
            }
            Elem::U32 => {
                if let Some(tail) = buf.get_mut(self.start..)
                    && let Some(slot) = tail.as_chunks_mut::<4>().0.get_mut(i)
                {
                    *slot = to_u32(n).to_le_bytes();
                }
            }
            Elem::I32 => {
                if let Some(tail) = buf.get_mut(self.start..)
                    && let Some(slot) = tail.as_chunks_mut::<4>().0.get_mut(i)
                {
                    *slot = to_i32(n).to_le_bytes();
                }
            }
            Elem::F32 => {
                if let Some(tail) = buf.get_mut(self.start..)
                    && let Some(slot) = tail.as_chunks_mut::<4>().0.get_mut(i)
                {
                    let f = if n.is_nan() { f32::NAN } else { n as f32 };
                    *slot = f.to_le_bytes();
                }
            }
            Elem::F64 => {
                if let Some(tail) = buf.get_mut(self.start..)
                    && let Some(slot) = tail.as_chunks_mut::<8>().0.get_mut(i)
                {
                    let f = if n.is_nan() { f64::NAN } else { n };
                    *slot = f.to_le_bytes();
                }
            }
            elem => {
                let size = elem.size();
                if let Some(tail) = buf.get_mut(self.start..)
                    && let Some(at) = i.checked_mul(size)
                    && let Some(end) = at.checked_add(size)
                    && let Some(b) = tail.get_mut(at..end)
                {
                    elem.write(n, b);
                }
            }
        }
    }

    /// The element at `i` as the program reads it: a number, or a BigInt for a BigInt kind.
    pub fn value(&self, vm: &mut Vm, i: usize) -> Option<Value> {
        if !self.elem.is_big() {
            return self.num(vm, i).map(Value::Num);
        }
        let n = self.big(vm, i)?;
        Some(vm.big_small(n))
    }

    /// A BigInt kind's element at `i`.
    pub fn big(&self, vm: &Vm, i: usize) -> Option<i128> {
        if i >= self.len {
            return None;
        }
        let at = self.start + i * 8;
        storage(vm, self.store)
            .get(at..at + 8)
            .map(|b| self.elem.read_big(b))
    }

    /// Writes the element at `i`, `v` converted as an index write converts it, without the program's own methods;
    /// an index out of range writes nothing.
    pub fn set_value(&self, vm: &mut Vm, i: usize, v: &Value) -> Result<(), Value> {
        let raw = element_bytes(vm, self.elem, v)?;
        let size = self.elem.size();
        if i < self.len {
            let at = self.start + i * size;
            if let Some(b) = storage_mut(vm, self.store).get_mut(at..at + size) {
                b.copy_from_slice(&raw[..size]);
            }
        }
        Ok(())
    }

    /// Every element, as numbers.
    pub fn nums(&self, vm: &Vm) -> Vec<f64> {
        let size = self.elem.size();
        self.data(vm)
            .chunks_exact(size)
            .map(|c| self.elem.read(c))
            .collect()
    }

    /// A view of elements `start..end` on the same bytes.
    pub fn view(&self, start: usize, end: usize, buffer: bool) -> Bytes {
        let end = end.max(start).min(self.len);
        let start = start.min(end);
        Bytes {
            store: self.store,
            start: self.start + start * self.elem.size(),
            len: end - start,
            buffer,
            elem: self.elem,
        }
    }
}

/// ToUint8: modulo 256, with NaN and infinities as 0.
#[inline]
pub fn to_u8(n: f64) -> u8 {
    if (0.0..256.0).contains(&n) {
        return n as u8;
    }
    to_u8_slow(n)
}

#[cold]
#[inline(never)]
fn to_u8_slow(n: f64) -> u8 {
    if !n.is_finite() {
        return 0;
    }
    n.trunc().rem_euclid(256.0) as u8
}

/// A new typed array (or `ArrayBuffer`) of `elem` over `data`.
pub fn new_typed(vm: &mut Vm, data: Vec<u8>, elem: Elem) -> Value {
    super::ensure(vm, group_of(elem));
    let bytes = data.len();
    let store = new_storage(vm, data);
    let proto = vm.realm.std.typed_proto(elem);
    let b = Bytes::whole(store, bytes, elem, false);
    let id = vm.alloc(Obj::new(Some(proto), Kind::Bytes(Box::new(b))));
    if elem == Elem::ArrayBuffer {
        vm.heap[store as usize].set_proto(Some(id));
    }
    Value::Obj(id)
}

pub fn new_bytes(vm: &mut Vm, data: Vec<u8>, buffer: bool) -> Value {
    super::ensure(vm, super::LAZY_BYTES);
    let proto = if buffer {
        vm.realm.std.buffer
    } else {
        vm.realm.std.uint8
    };
    let bytes = data.len();
    let store = new_storage(vm, data);
    let b = Bytes::whole(store, bytes, Elem::U8, buffer);
    Value::Obj(vm.alloc(Obj::new(Some(proto), Kind::Bytes(Box::new(b)))))
}

pub fn view_value(vm: &mut Vm, b: Bytes) -> Value {
    let proto = if b.buffer {
        vm.realm.std.buffer
    } else {
        vm.realm.std.uint8
    };
    Value::Obj(vm.alloc(Obj::new(Some(proto), Kind::Bytes(Box::new(b)))))
}

/// A Uint8Array (or Buffer): the bytes the byte built-ins take.
pub fn as_bytes(vm: &Vm, v: &Value) -> Option<Bytes> {
    match v {
        Value::Obj(id) => match &vm.heap[*id as usize].kind {
            Kind::Bytes(b) if b.elem == Elem::U8 => Some(**b),
            _ => None,
        },
        _ => None,
    }
}

/// Any typed array, not an `ArrayBuffer`.
pub fn as_typed(vm: &Vm, v: &Value) -> Option<Bytes> {
    match v {
        Value::Obj(id) => match &vm.heap[*id as usize].kind {
            Kind::Bytes(b) if b.elem.has_elements() => Some(**b),
            _ => None,
        },
        _ => None,
    }
}

pub fn bytes_of(vm: &Vm, v: &Value) -> Option<Vec<u8>> {
    as_bytes(vm, v).map(|b| b.to_vec(vm))
}

fn this_bytes(vm: &mut Vm, this: &Value, name: &str) -> Result<Id, Value> {
    if let Value::Obj(id) = this
        && let Kind::Bytes(b) = &vm.heap[*id as usize].kind
        && b.elem == Elem::U8
    {
        return Ok(*id);
    }
    Err(incompatible(
        vm,
        &format!("Uint8Array.prototype.{name}"),
        this,
    ))
}

pub fn bytes_ref(vm: &Vm, id: Id) -> Bytes {
    match &vm.heap[id as usize].kind {
        Kind::Bytes(b) => **b,
        _ => unreachable!("checked by this_bytes"),
    }
}

fn len_of(vm: &Vm, id: Id) -> usize {
    bytes_ref(vm, id).len
}

// ---------- accessors ----------

pub fn get_prop(vm: &mut Vm, id: Id, key: Atom) -> Option<Value> {
    let b = bytes_ref(vm, id);
    if b.elem == Elem::ArrayBuffer {
        return (key == vm.names.byte_length).then_some(Value::Num(b.len as f64));
    }
    if b.elem == Elem::DataView {
        return if key == vm.names.byte_length {
            Some(Value::Num(b.len as f64))
        } else if key == vm.names.byte_offset {
            Some(Value::Num(b.start as f64))
        } else if key == vm.names.buffer {
            Some(Value::Obj(array_buffer_of(vm, id)))
        } else {
            None
        };
    }
    if let Some(i) = vm.atoms.index(key) {
        return Some(b.value(vm, i as usize).unwrap_or(Value::Undef));
    }
    if key == vm.names.length {
        return Some(Value::Num(b.len as f64));
    }
    if key == vm.names.byte_length {
        return Some(Value::Num(b.byte_len() as f64));
    }
    if key == vm.names.byte_offset {
        return Some(Value::Num(b.start as f64));
    }
    if key == vm.names.buffer {
        return Some(Value::Obj(array_buffer_of(vm, id)));
    }
    None
}

/// The lazy group that makes the prototype of a typed array of `elem` (see `builtins::LAZY`).
pub fn group_of(elem: Elem) -> u16 {
    match elem {
        Elem::U8 => super::LAZY_BYTES,
        _ => super::LAZY_TYPED,
    }
}

/// The `ArrayBuffer` object of a typed array's buffer, made the first time it is needed.
pub fn array_buffer_of(vm: &mut Vm, id: Id) -> Id {
    let store = bytes_ref(vm, id).store;
    if let Some(owner) = vm.heap[store as usize].proto() {
        return owner;
    }
    super::ensure(vm, super::LAZY_TYPED);
    let len = storage(vm, store).len();
    let proto = vm.realm.std.array_buffer;
    let b = Bytes::whole(store, len, Elem::ArrayBuffer, false);
    let owner = vm.alloc(Obj::new(Some(proto), Kind::Bytes(Box::new(b))));
    vm.heap[store as usize].set_proto(Some(owner));
    owner
}

pub fn set_prop(vm: &mut Vm, id: Id, key: Atom, val: Value) -> Option<Result<(), Value>> {
    let elem = bytes_ref(vm, id).elem;
    if elem == Elem::ArrayBuffer {
        return (key == vm.names.byte_length).then(|| Err(vm.only_getter(&Value::Obj(id), key)));
    }
    if elem == Elem::DataView {
        let names = &vm.names;
        return [names.byte_length, names.byte_offset, names.buffer]
            .contains(&key)
            .then(|| Err(vm.only_getter(&Value::Obj(id), key)));
    }
    if let Some(i) = vm.atoms.index(key) {
        return Some(bytes_ref(vm, id).set_value(vm, i as usize, &val));
    }
    let names = &vm.names;
    if [names.length, names.byte_length, names.byte_offset].contains(&key) {
        return Some(Err(vm.only_getter(&Value::Obj(id), key)));
    }
    if key == vm.names.buffer {
        return Some(Err(vm.only_getter(&Value::Obj(id), key)));
    }
    // A typed array has no element at another numeric key (-1, 1.5, 2 ** 32): writing one does nothing.
    let text = vm.atoms.text(key);
    if text == "-0"
        || text
            .parse::<f64>()
            .is_ok_and(|n| crate::value::num_to_string(n) == text)
    {
        return Some(Ok(()));
    }
    None
}

pub fn has_own(vm: &Vm, id: Id, key: Atom) -> bool {
    let b = bytes_ref(vm, id);
    b.elem.has_elements() && vm.atoms.index(key).is_some_and(|i| (i as usize) < b.len)
}

pub fn index_len(vm: &Vm, id: Id) -> usize {
    let b = bytes_ref(vm, id);
    if b.elem.has_elements() { b.len } else { 0 }
}

/// A typed array's elements as JS prints them, joined by `sep`.
pub fn join_nums(vm: &Vm, b: &Bytes, sep: &str) -> String {
    if b.elem == Elem::U8 {
        return join_bytes(b.data(vm), sep);
    }
    if b.elem.is_big() {
        let parts: Vec<String> = (0..b.len)
            .filter_map(|i| b.big(vm, i))
            .map(|n| n.to_string())
            .collect();
        return parts.join(sep);
    }
    let parts: Vec<String> = b
        .nums(vm)
        .into_iter()
        .map(crate::value::num_to_string)
        .collect();
    parts.join(sep)
}

/// The message for a typed array or `ArrayBuffer` at the result boundary.
pub fn boundary_message(elem: Elem) -> String {
    match elem {
        Elem::U8 => "A Uint8Array cannot cross to the host; pass text instead, e.g. `new TextDecoder().decode(bytes)` or `bytes.toBase64()`.".to_owned(),
        Elem::DataView => "A DataView cannot cross to the host; pass text instead, e.g. `new TextDecoder().decode(bytes)` or `bytes.toBase64()`.".to_owned(),
        Elem::ArrayBuffer => "An ArrayBuffer cannot cross to the host as data; pass a typed array of it to a host function, or its values, e.g. `Array.from(new Uint8Array(buffer))`.".to_owned(),
        e => {
            let article = if e.name().starts_with('I') { "An" } else { "A" };
            format!("{article} {} cannot cross to the host as data; pass it to a host function, or its values, e.g. `Array.from(values)`.", e.name())
        }
    }
}

pub fn inspect(vm: &Vm, id: Id) -> String {
    let b = bytes_ref(vm, id);
    if b.elem == Elem::ArrayBuffer {
        return format!("ArrayBuffer {{ byteLength: {} }}", b.len);
    }
    if b.elem == Elem::DataView {
        return format!(
            "DataView {{ byteLength: {}, byteOffset: {} }}",
            b.len, b.start
        );
    }
    if b.elem.is_big() {
        let parts: Vec<String> = (0..b.len)
            .filter_map(|i| b.big(vm, i))
            .map(|n| format!("{n}n"))
            .collect();
        return format!("{}({}) [{}]", b.elem.name(), b.len, parts.join(","));
    }
    if b.elem != Elem::U8 {
        return format!("{}({}) [{}]", b.elem.name(), b.len, join_nums(vm, &b, ","));
    }
    let data = b.to_vec(vm);
    if b.buffer {
        let shown: Vec<String> = data.iter().take(50).map(|x| format!("{x:02x}")).collect();
        let more = if data.len() > 50 {
            format!(" ... {} more bytes", data.len() - 50)
        } else {
            String::new()
        };
        let shown = shown.join(" ");
        return format!(
            "<Buffer{}{more}>",
            if shown.is_empty() {
                String::new()
            } else {
                format!(" {shown}")
            }
        );
    }
    let list: Vec<String> = data.iter().map(u8::to_string).collect();
    format!("Uint8Array({}) [{}]", data.len(), list.join(","))
}

/// JSON form: index keys in `JSON.stringify`, and refused at the host boundary.
pub fn json_value(vm: &mut Vm, id: Id, boundary: bool) -> Res {
    if boundary {
        let p = vm.realm.type_error_proto;
        let message = boundary_message(bytes_ref(vm, id).elem);
        return Err(vm.failure(p, &message, crate::DiagnosticKind::InvalidDataValue));
    }
    let b = bytes_ref(vm, id);
    let len = if b.elem.has_elements() { b.len } else { 0 };
    let o = vm.new_object();
    for i in 0..len {
        let v = b.value(vm, i).unwrap_or(Value::Undef);
        let k = vm.atoms.intern(&i.to_string());
        vm.define(o, k, v);
    }
    Ok(Value::Obj(o))
}

// ---------- base64 and hex ----------

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn base64_encode(data: &[u8], url: bool, pad: bool) -> String {
    let table = if url { B64URL } else { B64 };
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (chunk.get(1).copied().unwrap_or(0) as u32) << 8
            | chunk.get(2).copied().unwrap_or(0) as u32;
        out.push(table[(n >> 18) as usize & 63] as char);
        out.push(table[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(table[(n >> 6) as usize & 63] as char);
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(table[n as usize & 63] as char);
        } else if pad {
            out.push('=');
        }
    }
    out
}

fn b64_value(c: char, url: Option<bool>) -> Option<u32> {
    Some(match c {
        'A'..='Z' => c as u32 - 'A' as u32,
        'a'..='z' => c as u32 - 'a' as u32 + 26,
        '0'..='9' => c as u32 - '0' as u32 + 52,
        '+' if url != Some(true) => 62,
        '/' if url != Some(true) => 63,
        '-' if url != Some(false) => 62,
        '_' if url != Some(false) => 63,
        _ => return None,
    })
}

/// Forgiving-base64 decode (WHATWG), as `atob` and `Uint8Array.fromBase64` read it.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut s: Vec<char> = text
        .chars()
        .filter(|c| !matches!(c, ' ' | '\t' | '\n' | '\u{c}' | '\r'))
        .collect();
    if s.len().is_multiple_of(4) && s.last() == Some(&'=') {
        s.pop();
        if s.last() == Some(&'=') {
            s.pop();
        }
    }
    if s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s {
        let v = b64_value(c, Some(false))?;
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Lenient decode for Node's base64 and base64url: either alphabet, stopping at the first invalid character.
pub fn base64_decode_node(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0;
    for c in text.chars() {
        if c == '=' {
            break;
        }
        let Some(v) = b64_value(c, None) else {
            if c.is_whitespace() {
                continue;
            }
            break;
        };
        acc = acc << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

pub fn hex_encode(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let b = text.as_bytes();
    b.chunks(2)
        .map(|p| {
            let hi = (p[0] as char).to_digit(16)?;
            let lo = (p[1] as char).to_digit(16)?;
            Some((hi * 16 + lo) as u8)
        })
        .collect()
}

// ---------- Uint8Array ----------

pub fn setup(vm: &mut Vm) {
    let op = vm.realm.object_proto;
    let proto = vm.plain(op);
    vm.realm.std.uint8 = proto;
    let ctor = vm.ctor("Uint8Array", 3, uint8_ctor, proto, Value::Undef);
    vm.methods(
        ctor,
        &[
            ("from", 1, uint8_from),
            ("of", 0, uint8_of),
            ("fromBase64", 1, uint8_from_base64),
            ("fromHex", 1, uint8_from_hex),
        ],
    );
    vm.constant(ctor, "BYTES_PER_ELEMENT", Value::Num(1.0));
    vm.constant(proto, "BYTES_PER_ELEMENT", Value::Num(1.0));
    super::accessors(vm, proto, &["length", "byteLength", "byteOffset", "buffer"]);
    vm.methods(
        proto,
        &[
            ("at", 1, u_at),
            ("slice", 2, u_slice),
            ("subarray", 2, u_subarray),
            ("set", 1, u_set),
            ("fill", 1, u_fill),
            ("reverse", 0, u_reverse),
            ("sort", 1, u_sort),
            ("toSorted", 1, u_to_sorted),
            ("toReversed", 0, u_to_reversed),
            ("with", 2, u_with),
            ("copyWithin", 2, u_copy_within),
            ("indexOf", 1, u_index_of),
            ("lastIndexOf", 1, u_last_index_of),
            ("includes", 1, u_includes),
            ("join", 1, u_join),
            ("toString", 0, u_to_string),
            ("toBase64", 0, u_to_base64),
            ("toHex", 0, u_to_hex),
            ("setFromBase64", 1, u_set_from_base64),
            ("setFromHex", 1, u_set_from_hex),
            ("keys", 0, u_keys),
            ("values", 0, u_values),
            ("entries", 0, u_entries),
            ("map", 1, u_map),
            ("filter", 1, u_filter),
            ("forEach", 1, u_for_each),
            ("some", 1, u_some),
            ("every", 1, u_every),
            ("find", 1, u_find),
            ("findIndex", 1, u_find_index),
            ("findLast", 1, u_find_last),
            ("findLastIndex", 1, u_find_last_index),
            ("reduce", 1, u_reduce),
            ("reduceRight", 1, u_reduce_right),
        ],
    );
    let vk = vm.atoms.intern_static("values");
    let values = vm.get_obj(proto, vk);
    vm.define_hidden(proto, SYM_ITERATOR, values);

    let ep = vm.plain(op);
    vm.realm.std.text_encoder = ep;
    let utf8 = vm.static_str("utf-8");
    let ek = vm.atoms.intern_static("encoding");
    vm.define_hidden(ep, ek, utf8);
    vm.method(ep, "encode", 0, encoder_encode);
    vm.method(ep, "encodeInto", 2, encoder_encode_into);
    vm.ctor("TextEncoder", 0, encoder_ctor, ep, Value::Undef);

    let dp = vm.plain(op);
    vm.realm.std.text_decoder = dp;
    super::accessors(vm, dp, &["encoding", "fatal", "ignoreBOM"]);
    vm.method(dp, "decode", 0, decoder_decode);
    vm.ctor("TextDecoder", 0, decoder_ctor, dp, Value::Undef);

    let atob = vm.native_fn("atob", 1, global_atob, Value::Undef);
    vm.global("atob", atob);
    let btoa = vm.native_fn("btoa", 1, global_btoa, Value::Undef);
    vm.global("btoa", btoa);
}

fn requires_new(vm: &mut Vm, this: &Value, name: &str) -> Result<(), Value> {
    if matches!(this, Value::Uninit) {
        Ok(())
    } else {
        Err(vm.type_error(&format!("Constructor {name} requires 'new'.")))
    }
}

fn is_iterable(vm: &mut Vm, v: &Value) -> bool {
    match v {
        Value::Obj(id) => {
            matches!(
                vm.heap[*id as usize].kind,
                Kind::Array(_) | Kind::Map(_) | Kind::Set(_) | Kind::Generator(_)
            ) || vm.has_program_getter(*id, SYM_ITERATOR)
                || !matches!(vm.get_obj(*id, SYM_ITERATOR), Value::Undef | Value::Null)
        }
        Value::Str(_) => true,
        _ => false,
    }
}

/// What a built-in does with the bytes it collected: `new Uint8Array(...)` and `Uint8Array.from` make a Uint8Array of
/// them, `set` writes them into `target` at `offset`.
#[derive(Clone, Copy)]
pub(super) enum Sink {
    New(Elem),
    Set { target: Id, offset: Value },
}

/// The values a Uint8Array, array, iterable or array-like describes, each mapped (with the original values) then
/// converted, handed to `into`. An iterable is read and mapped by a native frame (`Collect`), an array-like's values
/// read ahead (`Vm::reading`) and mapped by one.
pub(super) fn collect(
    vm: &mut Vm,
    source: &Value,
    name: &str,
    mapper: Option<(Value, Value)>,
    native: bool,
    into: Sink,
    callee: Id,
) -> Res {
    if let (Some(b), None) = (as_typed(vm, source), &mapper) {
        let elem = sink_elem(vm, into);
        if b.elem.is_big() != elem.is_big() {
            return Err(
                vm.type_error("Cannot mix BigInt and other types, use explicit conversions")
            );
        }
        if elem.is_big() || b.elem == elem {
            if let Sink::Set { target, offset } = into {
                let dst = bytes_ref(vm, target);
                if b.store == dst.store {
                    let offset = match offset {
                        Value::Undef => 0.0,
                        v => super::builtin_integer(vm, &v)?,
                    };
                    if offset < 0.0 || b.len as f64 + offset > dst.len as f64 {
                        let name = dst.elem.name();
                        return Err(vm.range_error(&format!(
                            "{name}.set: the source does not fit at that offset."
                        )));
                    }
                    let size = dst.elem.size();
                    if let Some(byte_len) = b.len.checked_mul(size)
                        && byte_len > 0
                        && let Some(src_end) = b.start.checked_add(byte_len)
                        && let Some(off_bytes) = (offset as usize).checked_mul(size)
                        && let Some(dst_start) = dst.start.checked_add(off_bytes)
                        && let Some(dst_end) = dst_start.checked_add(byte_len)
                    {
                        let buf = storage_mut(vm, dst.store);
                        if src_end <= buf.len() && dst_end <= buf.len() {
                            buf.copy_within(b.start..src_end, dst_start);
                        }
                    }
                    return Ok(Value::Undef);
                }
            }
            return collected_bytes(vm, b.to_vec(vm), b.len, into);
        }
        let values = b.nums(vm);
        return collected(vm, &values, into);
    }
    let like = match source {
        Value::Undef | Value::Null | Value::Uninit => None,
        v if is_iterable(vm, v) => None,
        v => Some(vm.reading(|vm| array_like_values(vm, v))?),
    };
    // The reference's `collectBytes`, after the native's own call when a native hands on to it (see `fuel.rs`).
    if native {
        fuel::handoff(vm);
    } else {
        fuel::method(vm);
    }
    if source.is_nullish() || matches!(source, Value::Uninit) {
        let d = describe_value(vm, source);
        fuel::native(vm);
        return Err(vm.type_error(&format!(
            "{name} expects a Uint8Array, an array, an iterable, or an array-like of numbers, received {d}."
        )));
    }
    fuel::native(vm);
    let (target, offset) = match into {
        Sink::New(elem) => (Value::Undef, Value::Num(elem.code() as f64)),
        Sink::Set { target, offset } => (Value::Obj(target), offset),
    };
    if let Some(values) = like {
        // `$Length`, then a back-edge per index read.
        fuel::native(vm);
        for _ in &values {
            fuel::step(vm);
        }
        let Some((f, this_arg)) = mapper else {
            return convert(vm, &values, into);
        };
        let values = vm.new_array(values);
        return crate::native::enter_after_loop_sub(
            vm,
            crate::native::NativeOp::Arrays,
            COLLECT,
            callee,
            Value::Undef,
            &[f, this_arg, values, target, offset, Value::Num(0.0)],
        );
    }
    if mapper.is_none() && steps_natively(vm, source) {
        let values = fuel::for_of(vm, source)?;
        return convert(vm, &values, into);
    }
    let (f, this_arg) = mapper.unwrap_or_default();
    let values = vm.new_array(Vec::new());
    crate::native::enter_for_of_sub(
        vm,
        crate::native::NativeOp::Arrays,
        COLLECT,
        callee,
        Value::Undef,
        *source,
        &[f, this_arg, values, target, offset, Value::Num(0.0)],
    )
}

/// An array-like's values: its `length` as ToLength gives it (capped like arrays), then each index.
fn array_like_values(vm: &mut Vm, v: &Value) -> Result<Vec<Value>, Value> {
    let lk = vm.names.length;
    let len = vm.get(v, lk)?;
    let n = super::builtin_integer(vm, &len)?.max(0.0);
    if n > vm.gc.max_array_len as f64 {
        return Err(vm.range_error("Invalid array length"));
    }
    let mut values = Vec::with_capacity(n as usize);
    for i in 0..n as usize {
        values.push(vm.get_elem(v, &Value::Num(i as f64))?);
    }
    Ok(values)
}

/// Whether iterating `v` runs no program code: its iterator is the VM's own over its items (see `Vm::walks`), which
/// reads them without calling anything.
fn steps_natively(vm: &Vm, v: &Value) -> bool {
    match v {
        Value::Str(_) => true,
        Value::Obj(id) => matches!(
            vm.heap[*id as usize].kind,
            Kind::Array(_) | Kind::Map(_) | Kind::Set(_)
        ),
        _ => false,
    }
}

/// The kind of typed array collected values go into.
fn sink_elem(vm: &Vm, into: Sink) -> Elem {
    match into {
        Sink::New(elem) => elem,
        Sink::Set { target, .. } => bytes_ref(vm, target).elem,
    }
}

/// The end of the reference's `collectBytes`: each collected value converted to a number.
fn convert(vm: &mut Vm, values: &[Value], into: Sink) -> Res {
    fuel::native(vm);
    vm.bytecode_builtin();
    let elem = sink_elem(vm, into);
    if elem.is_big() {
        let mut bytes = Vec::with_capacity(values.len() * 8);
        for v in values {
            bytes.extend_from_slice(&element_bytes(vm, elem, v)?);
        }
        return collected_bytes(vm, bytes, values.len(), into);
    }
    let mut data = Vec::with_capacity(values.len());
    for v in values {
        data.push(super::builtin_number(vm, v)?);
    }
    collected(vm, &data, into)
}

/// Hands collected values to what the built-in does with them, converted to the typed array's elements.
fn collected(vm: &mut Vm, data: &[f64], into: Sink) -> Res {
    let (target, offset) = match into {
        Sink::New(elem) => return Ok(new_typed(vm, elem.encode(data), elem)),
        Sink::Set { target, offset } => (target, offset),
    };
    let offset = match offset {
        Value::Undef => 0.0,
        v => super::builtin_integer(vm, &v)?,
    };
    let b = bytes_ref(vm, target);
    if offset < 0.0 || data.len() as f64 + offset > b.len as f64 {
        let name = b.elem.name();
        return Err(vm.range_error(&format!(
            "{name}.set: the source does not fit at that offset."
        )));
    }
    let (size, elem, start) = (
        b.elem.size(),
        b.elem,
        b.start + offset as usize * b.elem.size(),
    );
    let bytes = super::bytes::storage_mut(vm, b.store);
    for (i, v) in data.iter().enumerate() {
        elem.write(*v, &mut bytes[start + i * size..]);
    }
    Ok(Value::Undef)
}

/// `collected` for elements already converted to the typed array's bytes: `count` of them.
fn collected_bytes(vm: &mut Vm, bytes: Vec<u8>, count: usize, into: Sink) -> Res {
    let (target, offset) = match into {
        Sink::New(elem) => return Ok(new_typed(vm, bytes, elem)),
        Sink::Set { target, offset } => (target, offset),
    };
    let offset = match offset {
        Value::Undef => 0.0,
        v => super::builtin_integer(vm, &v)?,
    };
    let b = bytes_ref(vm, target);
    if offset < 0.0 || count as f64 + offset > b.len as f64 {
        let name = b.elem.name();
        return Err(vm.range_error(&format!(
            "{name}.set: the source does not fit at that offset."
        )));
    }
    let size = b.elem.size();
    if let Some(off_bytes) = (offset as usize).checked_mul(size)
        && let Some(start) = b.start.checked_add(off_bytes)
        && let Some(end) = start.checked_add(bytes.len())
        && let Some(dst) = storage_mut(vm, b.store).get_mut(start..end)
    {
        dst.copy_from_slice(&bytes);
    }
    Ok(Value::Undef)
}

// The native frames of this family, by sub-op (see `family_step`).
const COLLECT: u16 = 0;
const WALK: u16 = 1;
const REDUCE: u16 = 2;

// The slots of a `Collect` frame, after the loop's: the mapper and its receiver, the values read (an array), where
// they go (`set`'s target or undefined, and its offset), and the index the mapper is at.
const COL_MAPPER: usize = FOR_OF_SLOTS;
const COL_THIS: usize = FOR_OF_SLOTS + 1;
const COL_VALUES: usize = FOR_OF_SLOTS + 2;
const COL_TARGET: usize = FOR_OF_SLOTS + 3;
const COL_OFFSET: usize = FOR_OF_SLOTS + 4;
const COL_K: usize = FOR_OF_SLOTS + 5;

/// The reference's `collectBytes` over an iterable: every value is read first, then each is mapped, with a back-edge
/// after each call.
struct Collect;

impl ForOf for Collect {
    fn item(vm: &mut Vm, fr: Frame, x: Value) -> Result<Flow, Value> {
        if let Some(Kind::Array(values)) = fr
            .slot(vm, COL_VALUES)
            .obj()
            .map(|o| &mut vm.heap[o as usize].kind)
        {
            values.push(Slot::pack(x));
        }
        Ok(Flow::Next)
    }

    fn finish(vm: &mut Vm, fr: Frame) -> Res {
        let values: Vec<Value> = values_of(vm, fr.slot(vm, COL_VALUES))
            .iter()
            .map(|s| s.get())
            .collect();
        let into = match fr.get(vm, COL_TARGET) {
            Value::Obj(target) => Sink::Set {
                target,
                offset: fr.get(vm, COL_OFFSET),
            },
            _ => Sink::New(
                Elem::from_code(fr.get(vm, COL_OFFSET).as_num() as u64).unwrap_or(Elem::U8),
            ),
        };
        convert(vm, &values, into)
    }

    fn done(vm: &mut Vm, fr: Frame) -> Result<Step, Value> {
        if fr.slot(vm, COL_MAPPER) == Slot::UNDEF {
            return Ok(Step::Done(Self::finish(vm, fr)?));
        }
        collect_map(vm, fr, 0)
    }

    fn after(vm: &mut Vm, fr: Frame, input: Input) -> Result<Step, Value> {
        let k = fr.index(vm, COL_K);
        match input {
            Input::Returned(r) => {
                if let Some(Kind::Array(values)) = fr
                    .slot(vm, COL_VALUES)
                    .obj()
                    .map(|o| &mut vm.heap[o as usize].kind)
                    && let Some(v) = values.get_mut(k)
                {
                    *v = r;
                }
                fuel::step(vm);
                collect_map(vm, fr, k + 1)
            }
            Input::Threw(e) => Err(e),
            Input::Start | Input::Finished(_) => collect_map(vm, fr, k),
        }
    }
}

/// Calls the mapper on the value at `k`, or finishes once every value is mapped.
fn collect_map(vm: &mut Vm, fr: Frame, k: usize) -> Result<Step, Value> {
    let Some(v) = values_of(vm, fr.slot(vm, COL_VALUES)).get(k).copied() else {
        return Ok(Step::Done(Collect::finish(vm, fr)?));
    };
    fr.set_index(vm, COL_K, k);
    let (f, this_arg) = (fr.slot(vm, COL_MAPPER), fr.slot(vm, COL_THIS));
    fr.call_slots(vm, f, this_arg, [v, Slot::index(k)])
}

fn values_of(vm: &Vm, s: Slot) -> &[Slot] {
    match s.obj().map(|o| &vm.heap[o as usize].kind) {
        Some(Kind::Array(values)) => values,
        _ => &[],
    }
}

fn uint8_ctor(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    requires_new(vm, &this, "Uint8Array")?;
    let source = arg(args, 0);
    if let Some(buf) = super::typed::as_array_buffer(vm, &source) {
        return super::typed::from_buffer(vm, Elem::U8, buf, &arg(args, 1), &arg(args, 2));
    }
    if vm.type_of(&source) == "object" && !matches!(source, Value::Null) {
        return collect(
            vm,
            &source,
            "new Uint8Array(...)",
            None,
            false,
            Sink::New(Elem::U8),
            callee,
        );
    }
    let n = typed_length(vm, &source)?;
    let data = crate::heap::storage_zeroed(vm, n)?;
    Ok(new_bytes(vm, data, false))
}

/// A typed array's length from a primitive, as ToIndex reads it: fractions truncate and NaN is 0.
pub(super) fn typed_length(vm: &mut Vm, source: &Value) -> Result<usize, Value> {
    let n = match source {
        Value::Undef => 0.0,
        v => crate::value::to_integer(super::builtin_number(vm, v)?),
    };
    if !n.is_finite() || n < 0.0 {
        let s = vm.string_of(source)?;
        let s = vm.text(s).to_owned();
        return Err(vm.range_error(&format!("Invalid typed array length: {s}")));
    }
    if n > vm.gc.max_array_len as f64 {
        return Err(vm.range_error("Invalid array length"));
    }
    Ok(n as usize)
}

fn optional_callback(vm: &mut Vm, f: &Value, name: &str) -> Result<Option<Value>, Value> {
    if let Value::Undef = f {
        return Ok(None);
    }
    super::require_callback(vm, f, name).map(Some)
}

fn uint8_from(vm: &mut Vm, _this: Value, args: &[Value], callee: Id) -> Res {
    let mapper = optional_callback(vm, &arg(args, 1), "Uint8Array.from")?;
    collect(
        vm,
        &arg(args, 0),
        "Uint8Array.from",
        mapper.map(|f| (f, arg(args, 2))),
        true,
        Sink::New(Elem::U8),
        callee,
    )
}

fn uint8_of(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    let mut data = Vec::with_capacity(args.len());
    for a in args {
        data.push(to_u8(super::builtin_number(vm, a)?));
    }
    Ok(new_bytes(vm, data, false))
}

fn uint8_from_base64(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    const NAME: &str = "Uint8Array.fromBase64";
    let Value::Str(s) = arg(args, 0) else {
        return Err(vm.type_error("Uint8Array.fromBase64 expects a string."));
    };
    // The options are read through their getters, ahead (`Vm::reading`).
    let (url, last) = vm.reading(|vm| {
        let options = base64_options(vm, &arg(args, 1), NAME)?;
        let url = base64_option(vm, options, "alphabet", &["base64", "base64url"], NAME)? == 1;
        let last = base64_option(
            vm,
            options,
            "lastChunkHandling",
            &["loose", "strict", "stop-before-partial"],
            NAME,
        )?;
        Ok((url, last))
    })?;
    match from_base64(vm.text(s), url, last) {
        Some(d) => Ok(new_bytes(vm, d, false)),
        None => Err(vm.syntax_error("Uint8Array.fromBase64: the string is not valid base64.")),
    }
}

/// The options object of the base64 methods: undefined or an object.
fn base64_options(vm: &mut Vm, v: &Value, name: &str) -> Result<Option<Id>, Value> {
    match v {
        Value::Undef => Ok(None),
        Value::Obj(id) if !vm.is_namespace(*id) => Ok(Some(*id)),
        _ => Err(vm.type_error(&format!("{name} requires that options be an object."))),
    }
}

/// A string option of the base64 methods: the index of the one of `allowed` it is, 0 when undefined.
fn base64_option(
    vm: &mut Vm,
    options: Option<Id>,
    key: &'static str,
    allowed: &[&str],
    name: &str,
) -> Result<usize, Value> {
    let Some(id) = options else { return Ok(0) };
    let k = vm.atoms.intern_static(key);
    let v = vm.get_obj(id, k);
    if let Value::Undef = v {
        return Ok(0);
    }
    if let Value::Str(s) = v
        && let Some(i) = allowed.iter().position(|a| *a == vm.text(s))
    {
        return Ok(i);
    }
    let list: Vec<String> = allowed.iter().map(|a| format!("\"{a}\"")).collect();
    Err(vm.type_error(&format!(
        "{name} requires that {key} be {}.",
        list.join(" or ")
    )))
}

/// FromBase64 of the base64 proposal: `url` picks the alphabet, `last` the last chunk's handling (0 loose, 1 strict,
/// 2 stop-before-partial). `None` for a SyntaxError.
fn from_base64(text: &str, url: bool, last: usize) -> Option<Vec<u8>> {
    let units: Vec<char> = text.chars().collect();
    let ws = |c: char| matches!(c, '\t' | '\n' | '\u{c}' | '\r' | ' ');
    let skip = |mut i: usize| {
        while i < units.len() && ws(units[i]) {
            i += 1;
        }
        i
    };
    let mut out = Vec::new();
    let mut chunk: Vec<u32> = Vec::with_capacity(4);
    let mut i = 0;
    loop {
        i = skip(i);
        if i == units.len() {
            if !chunk.is_empty() {
                match last {
                    2 => return Some(out),
                    0 if chunk.len() > 1 => decode_chunk(&chunk, false, &mut out)?,
                    _ => return None,
                }
            }
            return Some(out);
        }
        let c = units[i];
        i += 1;
        if c == '=' {
            if chunk.len() < 2 {
                return None;
            }
            i = skip(i);
            if chunk.len() == 2 {
                if i == units.len() {
                    return (last == 2).then_some(out);
                }
                if units[i] == '=' {
                    i = skip(i + 1);
                }
            }
            if i < units.len() {
                return None;
            }
            decode_chunk(&chunk, last == 1, &mut out)?;
            return Some(out);
        }
        let c = match (url, c) {
            (true, '+' | '/') | (false, '-' | '_') => return None,
            (true, '-') => '+',
            (true, '_') => '/',
            (_, c) => c,
        };
        chunk.push(b64_value(c, Some(false))?);
        if chunk.len() == 4 {
            decode_chunk(&chunk, false, &mut out)?;
            chunk.clear();
        }
    }
}

/// DecodeBase64Chunk: 2, 3 or 4 sextets; `strict` refuses non-zero bits past the last byte.
fn decode_chunk(chunk: &[u32], strict: bool, out: &mut Vec<u8>) -> Option<()> {
    let n = chunk
        .iter()
        .chain(std::iter::repeat(&0))
        .take(4)
        .fold(0u32, |acc, s| acc << 6 | s);
    let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
    let keep = chunk.len() - 1;
    if strict && bytes[keep..].iter().any(|b| *b != 0) {
        return None;
    }
    out.extend_from_slice(&bytes[..keep]);
    Some(())
}

fn uint8_from_hex(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    let Value::Str(s) = arg(args, 0) else {
        return Err(vm.type_error("Uint8Array.fromHex expects a string."));
    };
    match hex_decode(vm.text(s)) {
        Some(d) => Ok(new_bytes(vm, d, false)),
        None => Err(vm.syntax_error("Uint8Array.fromHex: the string is not valid hex.")),
    }
}

/// A relative index (negative counts from the end), clamped to `0..=len`; `undefined` is `default`.
pub fn rel_index(vm: &mut Vm, v: &Value, len: usize, default: usize) -> Result<usize, Value> {
    if let Value::Undef = v {
        return Ok(default);
    }
    let n = super::builtin_integer(vm, v)?;
    Ok(if n < 0.0 {
        (len as f64 + n).max(0.0) as usize
    } else {
        n.min(len as f64) as usize
    })
}

fn u_at(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "at")?;
    let len = len_of(vm, id) as f64;
    let mut i = super::builtin_integer(vm, &arg(args, 0))?;
    if i < 0.0 {
        i += len;
    }
    if i < 0.0 || i >= len {
        return Ok(Value::Undef);
    }
    Ok(match bytes_ref(vm, id).get(vm, i as usize) {
        Some(b) => Value::Num(b as f64),
        None => Value::Undef,
    })
}

fn range(vm: &mut Vm, id: Id, args: &[Value]) -> Result<(usize, usize), Value> {
    let len = len_of(vm, id);
    let start = rel_index(vm, &arg(args, 0), len, 0)?;
    let end = rel_index(vm, &arg(args, 1), len, len)?;
    Ok((start, end.max(start)))
}

fn u_slice(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "slice")?;
    let (s, e) = range(vm, id, args)?;
    // New bytes of the receiver's kind: a Buffer's are a Buffer.
    let b = bytes_ref(vm, id);
    let (data, buffer) = (b.view(s, e, false).to_vec(vm), b.buffer);
    Ok(new_bytes(vm, data, buffer))
}

fn u_subarray(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "subarray")?;
    let (s, e) = range(vm, id, args)?;
    let b = bytes_ref(vm, id);
    let v = b.view(s, e, b.buffer);
    Ok(view_value(vm, v))
}

fn u_set(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_bytes(vm, &this, "set")?;
    // The reference reads the offset as a number (which calls nothing) before the source, so its failure comes first.
    if !matches!(arg(args, 1), Value::Undef) {
        super::builtin_number(vm, &arg(args, 1))?;
    }
    let into = Sink::Set {
        target: id,
        offset: arg(args, 1),
    };
    collect(
        vm,
        &arg(args, 0),
        "Uint8Array.set",
        None,
        true,
        into,
        callee,
    )
}

fn u_fill(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "fill")?;
    let v = to_u8(super::builtin_number(vm, &arg(args, 0))?);
    let len = len_of(vm, id);
    let s = rel_index(vm, &arg(args, 1), len, 0)?;
    let e = rel_index(vm, &arg(args, 2), len, len)?;
    if e > s {
        let b = bytes_ref(vm, id);
        if let Some(target) = b.data_mut(vm).get_mut(s..e) {
            target.fill(v);
        }
    }
    Ok(this)
}

fn u_reverse(vm: &mut Vm, this: Value, _args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "reverse")?;
    let b = bytes_ref(vm, id);
    let mut data = b.to_vec(vm);
    data.reverse();
    for (i, v) in data.into_iter().enumerate() {
        b.put(vm, i, v);
    }
    Ok(this)
}

fn u_sort(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_bytes(vm, &this, "sort")?;
    let cmp = arg(args, 0);
    super::array::sort_comparator(vm, &cmp, "Uint8Array.sort")?;
    let mut data = bytes_ref(vm, id).to_vec(vm);
    if !matches!(cmp, Value::Undef) {
        let list: Vec<Value> = data.iter().map(|b| Value::Num(*b as f64)).collect();
        return super::array::sort_with(vm, callee, this, list, cmp, 0, super::array::SORT_BYTES);
    }
    data.sort_unstable();
    let b = bytes_ref(vm, id);
    for (i, v) in data.into_iter().enumerate() {
        b.put(vm, i, v);
    }
    Ok(this)
}

fn u_to_sorted(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    let id = this_bytes(vm, &this, "toSorted")?;
    let mut data = bytes_ref(vm, id).to_vec(vm);
    let cmp = arg(args, 0);
    if matches!(cmp, Value::Undef) {
        data.sort_unstable();
        return Ok(new_bytes(vm, data, false));
    }
    let copy = new_bytes(vm, data.clone(), false);
    super::array::sort_comparator(vm, &cmp, "Uint8Array.toSorted")?;
    let list: Vec<Value> = data.iter().map(|b| Value::Num(*b as f64)).collect();
    super::array::sort_with(vm, callee, copy, list, cmp, 0, super::array::SORT_BYTES)
}

fn u_to_reversed(vm: &mut Vm, this: Value, _args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "toReversed")?;
    let mut data = bytes_ref(vm, id).to_vec(vm);
    data.reverse();
    Ok(new_bytes(vm, data, false))
}

fn u_with(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "with")?;
    let len = len_of(vm, id) as f64;
    let index = match arg(args, 0) {
        Value::Undef => 0.0,
        v => super::builtin_number(vm, &v)?,
    };
    let resolved = if index < 0.0 { len + index } else { index };
    // The value is converted before the index is checked, as in JS.
    let value = super::builtin_number(vm, &arg(args, 1))?;
    if resolved < 0.0 || resolved >= len {
        return Err(vm.range_error("Uint8Array.with index is out of range."));
    }
    let mut data = bytes_ref(vm, id).to_vec(vm);
    data[crate::value::to_integer(resolved) as usize] = to_u8(value);
    Ok(new_bytes(vm, data, false))
}

fn u_copy_within(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "copyWithin")?;
    let len = len_of(vm, id);
    let to = rel_index(vm, &arg(args, 0), len, 0)?;
    let from = rel_index(vm, &arg(args, 1), len, 0)?;
    let end = rel_index(vm, &arg(args, 2), len, len)?;
    let count = end.saturating_sub(from).min(len - to);
    if count > 0 {
        let b = bytes_ref(vm, id);
        let start = b.start;
        storage_mut(vm, b.store).copy_within(start + from..start + from + count, start + to);
    }
    Ok(this)
}

/// Writes a sort's result, the typed array's own elements, back into the typed array `id`.
pub(super) fn put_sorted(vm: &mut Vm, id: Id, sorted: &[Value]) {
    let b = bytes_ref(vm, id);
    for (i, v) in sorted.iter().enumerate() {
        match v {
            Value::Num(n) => b.set_num(vm, i, *n),
            v => {
                let _ = b.set_value(vm, i, v);
            }
        }
    }
}

/// A search value: only numbers can equal a byte.
fn search_value(v: &Value) -> f64 {
    match v {
        Value::Num(n) => *n,
        _ => f64::NAN,
    }
}

fn u_index_of(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "indexOf")?;
    let x = search_value(&arg(args, 0));
    let len = len_of(vm, id);
    let from = rel_index(vm, &arg(args, 1), len, 0)?;
    let data = bytes_ref(vm, id).to_vec(vm);
    Ok(Value::Num(
        (from..len)
            .find(|i| data[*i] as f64 == x)
            .map(|i| i as f64)
            .unwrap_or(-1.0),
    ))
}

fn u_last_index_of(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "lastIndexOf")?;
    let x = search_value(&arg(args, 0));
    let len = len_of(vm, id) as f64;
    let from = if args.len() < 2 {
        len - 1.0
    } else {
        let n = super::builtin_integer(vm, &args[1])?;
        if n < 0.0 { len + n } else { n.min(len - 1.0) }
    };
    let data = bytes_ref(vm, id).to_vec(vm);
    if from < 0.0 {
        return Ok(Value::Num(-1.0));
    }
    Ok(Value::Num(
        (0..=from as usize)
            .rev()
            .find(|i| data[*i] as f64 == x)
            .map(|i| i as f64)
            .unwrap_or(-1.0),
    ))
}

fn u_includes(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "includes")?;
    let x = search_value(&arg(args, 0));
    let len = len_of(vm, id);
    let from = rel_index(vm, &arg(args, 1), len, 0)?;
    let data = bytes_ref(vm, id).to_vec(vm);
    Ok(Value::Bool((from..len).any(|i| data[i] as f64 == x)))
}

pub fn join_bytes(data: &[u8], sep: &str) -> String {
    let parts: Vec<String> = data.iter().map(u8::to_string).collect();
    parts.join(sep)
}

fn u_join(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "join")?;
    let sep = match arg(args, 0) {
        Value::Undef => ",".to_owned(),
        v => {
            let s = vm.string_of(&v)?;
            vm.text(s).to_owned()
        }
    };
    let out = join_bytes(&bytes_ref(vm, id).to_vec(vm), &sep);
    if out.len() > MAX_STRING_LEN {
        return Err(vm.range_error("Invalid string length"));
    }
    Ok(vm.string_val(out))
}

fn u_to_string(vm: &mut Vm, this: Value, _args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "toString")?;
    let out = join_bytes(&bytes_ref(vm, id).to_vec(vm), ",");
    Ok(vm.string_val(out))
}

fn u_to_base64(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    const NAME: &str = "Uint8Array.prototype.toBase64";
    let id = this_bytes(vm, &this, "toBase64")?;
    let (url, pad) = vm.reading(|vm| {
        let options = base64_options(vm, &arg(args, 0), NAME)?;
        let url = base64_option(vm, options, "alphabet", &["base64", "base64url"], NAME)? == 1;
        let omit = match options {
            Some(o) => {
                let k = vm.atoms.intern_static("omitPadding");
                let v = vm.get_obj(o, k);
                vm.truthy_kept(&v)?
            }
            None => false,
        };
        Ok((url, !omit))
    })?;
    let out = base64_encode(&bytes_ref(vm, id).to_vec(vm), url, pad);
    Ok(vm.string_val(out))
}

fn u_to_hex(vm: &mut Vm, this: Value, _args: &[Value], _: Id) -> Res {
    let id = this_bytes(vm, &this, "toHex")?;
    let out = hex_encode(&bytes_ref(vm, id).to_vec(vm));
    Ok(vm.string_val(out))
}

/// What `setFromBase64` and `setFromHex` report: `{ read, written }`.
fn read_written(vm: &mut Vm, read: usize, written: usize) -> Value {
    let o = vm.new_object();
    let (rk, wk) = (
        vm.atoms.intern_static("read"),
        vm.atoms.intern_static("written"),
    );
    vm.define(o, rk, Value::Num(read as f64));
    vm.define(o, wk, Value::Num(written as f64));
    Value::Obj(o)
}

/// Writes what was decoded into the bytes `id`, then reports it, or fails as the reference's host refuses the text.
fn set_decoded(vm: &mut Vm, id: Id, decoded: Decoded, name: &str, format: &str) -> Res {
    let b = bytes_ref(vm, id);
    for (i, v) in decoded.bytes.iter().enumerate() {
        b.put(vm, i, *v);
    }
    if !decoded.ok {
        return Err(vm.syntax_error(&format!("{name}: the string is not valid {format}.")));
    }
    Ok(read_written(vm, decoded.read, decoded.bytes.len()))
}

fn u_set_from_base64(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    const NAME: &str = "Uint8Array.prototype.setFromBase64";
    let id = this_bytes(vm, &this, "setFromBase64")?;
    let Value::Str(s) = arg(args, 0) else {
        return Err(vm.type_error(&format!("{NAME} expects a string.")));
    };
    let (url, last) = vm.reading(|vm| {
        let options = base64_options(vm, &arg(args, 1), NAME)?;
        let url = base64_option(vm, options, "alphabet", &["base64", "base64url"], NAME)? == 1;
        let last = base64_option(
            vm,
            options,
            "lastChunkHandling",
            &["loose", "strict", "stop-before-partial"],
            NAME,
        )?;
        Ok((url, last))
    })?;
    let units = vm.atoms.sref(s).utf16();
    let decoded = base64_into(&units, url, last, len_of(vm, id));
    set_decoded(vm, id, decoded, NAME, "base64")
}

fn u_set_from_hex(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    const NAME: &str = "Uint8Array.prototype.setFromHex";
    let id = this_bytes(vm, &this, "setFromHex")?;
    let Value::Str(s) = arg(args, 0) else {
        return Err(vm.type_error(&format!("{NAME} expects a string.")));
    };
    let units = vm.atoms.sref(s).utf16();
    let decoded = hex_into(&units, len_of(vm, id));
    set_decoded(vm, id, decoded, NAME, "hex")
}

/// What FromBase64 or FromHex decoded into at most a given number of bytes: the bytes, the code units read, and
/// whether the text was valid up to where decoding stopped.
struct Decoded {
    bytes: Vec<u8>,
    read: usize,
    ok: bool,
}

/// FromBase64 of the base64 proposal with a maximum length, as `setFromBase64` decodes: `url` picks the alphabet,
/// `last` the last chunk's handling (0 loose, 1 strict, 2 stop-before-partial).
fn base64_into(units: &[u16], url: bool, last: usize, max: usize) -> Decoded {
    let mut d = Decoded {
        bytes: Vec::new(),
        read: 0,
        ok: true,
    };
    if max == 0 {
        return d;
    }
    let len = units.len();
    let ws = |c: u16| matches!(c, 0x09 | 0x0a | 0x0c | 0x0d | 0x20);
    let skip = |mut i: usize| {
        while i < len && ws(units[i]) {
            i += 1;
        }
        i
    };
    let fail = |mut d: Decoded| {
        d.ok = false;
        d
    };
    let mut chunk: Vec<u32> = Vec::with_capacity(4);
    let mut i = 0;
    loop {
        i = skip(i);
        if i == len {
            if !chunk.is_empty() {
                match last {
                    2 => return d,
                    0 if chunk.len() > 1 => {
                        if decode_chunk(&chunk, false, &mut d.bytes).is_none() {
                            return fail(d);
                        }
                    }
                    _ => return fail(d),
                }
            }
            d.read = len;
            return d;
        }
        let c = units[i];
        i += 1;
        if c == u16::from(b'=') {
            if chunk.len() < 2 {
                return fail(d);
            }
            i = skip(i);
            if chunk.len() == 2 {
                if i == len {
                    return if last == 2 { d } else { fail(d) };
                }
                if units[i] == u16::from(b'=') {
                    i = skip(i + 1);
                }
            }
            if i < len {
                return fail(d);
            }
            let mut out = std::mem::take(&mut d.bytes);
            let ok = decode_chunk(&chunk, last == 1, &mut out).is_some();
            d.bytes = out;
            if !ok {
                return fail(d);
            }
            d.read = len;
            return d;
        }
        let c = match char::from_u32(u32::from(c)) {
            Some(c) => c,
            None => return fail(d),
        };
        let c = match (url, c) {
            (true, '+' | '/') | (false, '-' | '_') => return fail(d),
            (true, '-') => '+',
            (true, '_') => '/',
            (_, c) => c,
        };
        let Some(v) = b64_value(c, Some(false)) else {
            return fail(d);
        };
        let remaining = max - d.bytes.len();
        if (remaining == 1 && chunk.len() == 2) || (remaining == 2 && chunk.len() == 3) {
            return d;
        }
        chunk.push(v);
        if chunk.len() == 4 {
            let mut out = std::mem::take(&mut d.bytes);
            let ok = decode_chunk(&chunk, false, &mut out).is_some();
            d.bytes = out;
            if !ok {
                return fail(d);
            }
            chunk.clear();
            d.read = i;
            if d.bytes.len() == max {
                return d;
            }
        }
    }
}

/// FromHex of the base64 proposal with a maximum length, as `setFromHex` decodes.
fn hex_into(units: &[u16], max: usize) -> Decoded {
    let mut d = Decoded {
        bytes: Vec::new(),
        read: 0,
        ok: true,
    };
    if !units.len().is_multiple_of(2) {
        d.ok = false;
        return d;
    }
    let digit = |u: u16| char::from_u32(u32::from(u)).and_then(|c| c.to_digit(16));
    while d.read < units.len() && d.bytes.len() < max {
        let (Some(hi), Some(lo)) = (digit(units[d.read]), digit(units[d.read + 1])) else {
            d.ok = false;
            return d;
        };
        d.read += 2;
        d.bytes.push((hi * 16 + lo) as u8);
    }
    d
}

fn u_iter(vm: &mut Vm, this: &Value, name: &str, kind: IterKind) -> Res {
    let id = this_bytes(vm, this, name)?;
    Ok(super::iterator::exotic_iter(vm, id, kind))
}

fn u_keys(vm: &mut Vm, this: Value, _args: &[Value], _: Id) -> Res {
    u_iter(vm, &this, "keys", IterKind::Keys)
}

fn u_values(vm: &mut Vm, this: Value, _args: &[Value], _: Id) -> Res {
    u_iter(vm, &this, "values", IterKind::Values)
}

fn u_entries(vm: &mut Vm, this: Value, _args: &[Value], _: Id) -> Res {
    u_iter(vm, &this, "entries", IterKind::Entries)
}

/// One step of a live iterator over bytes.
pub fn iter_step(vm: &mut Vm, target: Id, pos: usize, kind: IterKind) -> Option<Value> {
    let b = bytes_ref(vm, target).value(vm, pos)?;
    Some(match kind {
        IterKind::Keys => Value::Num(pos as f64),
        IterKind::Values => b,
        IterKind::Entries => vm.new_array(vec![Value::Num(pos as f64), b]),
    })
}

/// The element at `i` of a typed array of any kind, as the program reads it.
fn element_at(vm: &mut Vm, id: Id, i: usize) -> Value {
    bytes_ref(vm, id).value(vm, i).unwrap_or(Value::Undef)
}

/// The typed array of any kind a method shared by every kind but Uint8Array was called on, as #152's
/// `%TypedArray%.prototype` checks it.
pub(super) fn this_elements(vm: &mut Vm, this: &Value, name: &str) -> Result<Id, Value> {
    if let Value::Obj(id) = this
        && let Kind::Bytes(b) = &vm.heap[*id as usize].kind
        && b.elem.has_elements()
    {
        return Ok(*id);
    }
    Err(incompatible(
        vm,
        &format!("%TypedArray%.prototype.{name}"),
        this,
    ))
}

/// The receiver of a callback method and the label its errors name: Uint8Array's own (`Uint8Array.map`), or, with
/// `typed`, the one every other kind shares (`TypedArray.map`), which takes a typed array of any kind.
fn callback_receiver(
    vm: &mut Vm,
    this: &Value,
    name: &str,
    typed: bool,
) -> Result<(Id, &'static str), Value> {
    if typed {
        Ok((this_elements(vm, this, name)?, "TypedArray"))
    } else {
        Ok((this_bytes(vm, this, name)?, "Uint8Array"))
    }
}

// The callback methods run as native frames (see `native.rs`): each checks its receiver and callback as the reference's
// `Uint8Array$prototype$...` (or #152's `TypedArray$prototype$...`) and its shared item loop do (see `fuel.rs`), then
// its frame calls the callback once per index of the length fixed at the start, reading each element live. The slots
// of a `walk` frame:
const WALK_F: usize = 0;
const WALK_THIS: usize = 1;
const WALK_N: usize = 2;
const WALK_K: usize = 3;
const WALK_MODE: usize = 4;
/// `map`'s results and `filter`'s elements, as an array, converted to the receiver's kind once the walk ends.
const WALK_OUT: usize = 5;
/// The element and index of the call that is running.
const WALK_V: usize = 6;
const WALK_I: usize = 7;

pub(super) const FOR_EACH: usize = 0;
pub(super) const MAP: usize = 1;
pub(super) const FILTER: usize = 2;
pub(super) const SOME: usize = 3;
pub(super) const EVERY: usize = 4;
pub(super) const FIND: usize = 5;
pub(super) const FIND_INDEX: usize = 6;
/// The methods from here on walk from the end.
pub(super) const FIND_LAST: usize = 7;
pub(super) const FIND_LAST_INDEX: usize = 8;

pub(super) fn walk(
    vm: &mut Vm,
    this: Value,
    args: &[Value],
    callee: Id,
    mode: usize,
    name: &str,
    typed: bool,
) -> Res {
    fuel::method(vm);
    let (id, label) = callback_receiver(vm, &this, name, typed)?;
    fuel::receiver_then_loop(vm);
    let f = super::require_callback(vm, &arg(args, 0), &format!("{label}.{name}"))?;
    fuel::native(vm);
    let out = match mode {
        MAP | FILTER => vm.new_array(Vec::new()),
        _ => Value::Undef,
    };
    let len = len_of(vm, id);
    vm.enter_native_sub(
        crate::native::NativeOp::Arrays,
        WALK,
        callee,
        this,
        &[
            f,
            arg(args, 1),
            Value::Num(len as f64),
            Value::Num(0.0),
            Value::Num(mode as f64),
            out,
            Value::Undef,
            Value::Num(0.0),
        ],
    )
}

/// The step of a `walk` frame.
fn walk_step(vm: &mut Vm, fr: Frame, input: Input) -> Result<Step, Value> {
    let mode = fr.index(vm, WALK_MODE);
    let mut k = fr.index(vm, WALK_K);
    match input {
        Input::Start | Input::Finished(_) => {}
        Input::Returned(r) => {
            // A callback's labeled answer decides what `filter` keeps and where `some`, `every` and the `find`
            // methods stop (`label_vm.rs`).
            #[cfg(feature = "labels")]
            let r = if mode >= FILTER && r.is_lbl() {
                Slot::pack(vm.callback_decides(r.get(), walk_name(mode))?)
            } else {
                r
            };
            if let Some(done) = walk_visit(vm, fr, mode, r.get()) {
                vm.bytecode_builtin();
                return Ok(Step::Done(done));
            }
            fuel::step(vm);
            k += 1;
        }
        Input::Threw(e) => return Err(e),
    }
    let this = fr.this_slot(vm);
    let (Some(id), n) = (this.obj(), fr.index(vm, WALK_N)) else {
        return Ok(Step::Done(Value::Undef));
    };
    if k >= n {
        return walk_end(vm, fr, mode);
    }
    let i = if mode >= FIND_LAST { n - 1 - k } else { k };
    let v = Slot::pack(element_at(vm, id, i));
    fr.set_index(vm, WALK_K, k);
    fr.set_slot(vm, WALK_V, v);
    fr.set_index(vm, WALK_I, i);
    let (f, this_arg) = (fr.slot(vm, WALK_F), fr.slot(vm, WALK_THIS));
    fr.call_slots(vm, f, this_arg, [v, Slot::index(i), this])
}

/// A typed array method that a callback's answer decides, for `Decision::detail`.
#[cfg(feature = "labels")]
fn walk_name(mode: usize) -> &'static str {
    match mode {
        FILTER => "TypedArray.prototype.filter",
        SOME => "TypedArray.prototype.some",
        EVERY => "TypedArray.prototype.every",
        FIND => "TypedArray.prototype.find",
        FIND_INDEX => "TypedArray.prototype.findIndex",
        FIND_LAST => "TypedArray.prototype.findLast",
        _ => "TypedArray.prototype.findLastIndex",
    }
}

/// What the callback's result `r` does: the method's result when it stops the walk.
fn walk_visit(vm: &mut Vm, fr: Frame, mode: usize, r: Value) -> Option<Value> {
    match mode {
        MAP => {
            push_out(vm, fr, r);
            None
        }
        FILTER => {
            if vm.truthy(&r) {
                let item = fr.get(vm, WALK_V);
                push_out(vm, fr, item);
            }
            None
        }
        SOME => vm.truthy(&r).then_some(Value::Bool(true)),
        EVERY => (!vm.truthy(&r)).then_some(Value::Bool(false)),
        FIND | FIND_LAST => vm.truthy(&r).then(|| fr.get(vm, WALK_V)),
        FIND_INDEX | FIND_LAST_INDEX => vm
            .truthy(&r)
            .then(|| Value::Num(fr.index(vm, WALK_I) as f64)),
        _ => None,
    }
}

fn push_out(vm: &mut Vm, fr: Frame, v: Value) {
    if let Some(Kind::Array(out)) = fr
        .slot(vm, WALK_OUT)
        .obj()
        .map(|o| &mut vm.heap[o as usize].kind)
    {
        out.push(Slot::pack(v));
    }
}

/// The result of a `walk` frame that visited every index.
fn walk_end(vm: &mut Vm, fr: Frame, mode: usize) -> Result<Step, Value> {
    // The values, converted in order as the reference's `$DerivedBytes` converts them, into the receiver's kind: a
    // Buffer's map makes a Buffer.
    let made = match mode {
        MAP | FILTER => {
            let Some(source) = fr.this_slot(vm).obj().map(|id| bytes_ref(vm, id)) else {
                return Ok(Step::Done(Value::Undef));
            };
            let values = values_of(vm, fr.slot(vm, WALK_OUT)).to_vec();
            let size = source.elem.size();
            let Some(byte_len) = values.len().checked_mul(size) else {
                return Err(vm.range_error("Invalid typed array length"));
            };
            if byte_len > vm.gc.max_array_len as usize {
                return Err(vm.range_error("Invalid array length"));
            }
            let mut data = Vec::with_capacity(byte_len);
            for &s in &values {
                data.extend_from_slice(&element_bytes(vm, source.elem, &s.get())?[..size]);
            }
            fuel::native(vm);
            Some(match source.elem {
                Elem::U8 => new_bytes(vm, data, source.buffer),
                elem => new_typed(vm, data, elem),
            })
        }
        _ => None,
    };
    vm.bytecode_builtin();
    Ok(Step::Done(match mode {
        MAP | FILTER => made.unwrap_or(Value::Undef),
        SOME => Value::Bool(false),
        EVERY => Value::Bool(true),
        FIND_INDEX | FIND_LAST_INDEX => Value::Num(-1.0),
        _ => Value::Undef,
    }))
}

fn u_for_each(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    walk(vm, this, args, callee, FOR_EACH, "forEach", false)
}

fn u_map(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    walk(vm, this, args, callee, MAP, "map", false)
}

fn u_filter(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    walk(vm, this, args, callee, FILTER, "filter", false)
}

fn u_find(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    walk(vm, this, args, callee, FIND, "find", false)
}

fn u_find_index(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    walk(vm, this, args, callee, FIND_INDEX, "findIndex", false)
}

fn u_find_last(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    walk(vm, this, args, callee, FIND_LAST, "findLast", false)
}

fn u_find_last_index(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    walk(
        vm,
        this,
        args,
        callee,
        FIND_LAST_INDEX,
        "findLastIndex",
        false,
    )
}

fn u_some(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    walk(vm, this, args, callee, SOME, "some", false)
}

fn u_every(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    walk(vm, this, args, callee, EVERY, "every", false)
}

// The slots of a `reduce` frame: the callback, the length fixed at the start, the next position, whether it walks
// from the end, and the accumulator.
const RED_F: usize = 0;
const RED_N: usize = 1;
const RED_K: usize = 2;
const RED_REVERSE: usize = 3;
const RED_ACC: usize = 4;

pub(super) fn reduce(
    vm: &mut Vm,
    this: Value,
    args: &[Value],
    callee: Id,
    right: bool,
    typed: bool,
) -> Res {
    let name = if right { "reduceRight" } else { "reduce" };
    fuel::method(vm);
    let (id, label) = callback_receiver(vm, &this, name, typed)?;
    fuel::receiver_then_loop(vm);
    let f = super::require_callback(vm, &arg(args, 0), &format!("{label}.{name}"))?;
    fuel::native(vm);
    let len = len_of(vm, id);
    let (acc, k) = match args.get(1) {
        Some(acc) => (*acc, 0),
        None if len == 0 => {
            return Err(vm.type_error(&format!(
                "{label}.{name} of an empty array with no initial value."
            )));
        }
        None => (element_at(vm, id, if right { len - 1 } else { 0 }), 1),
    };
    vm.enter_native_sub(
        crate::native::NativeOp::Arrays,
        REDUCE,
        callee,
        this,
        &[
            f,
            Value::Num(len as f64),
            Value::Num(k as f64),
            Value::Bool(right),
            acc,
        ],
    )
}

/// The step of a `reduce` frame.
fn reduce_step(vm: &mut Vm, fr: Frame, input: Input) -> Result<Step, Value> {
    match input {
        Input::Start | Input::Finished(_) => {}
        Input::Returned(r) => {
            fr.set_slot(vm, RED_ACC, r);
            fuel::step(vm);
        }
        Input::Threw(e) => return Err(e),
    }
    let this = fr.this_slot(vm);
    let (Some(id), n, k) = (this.obj(), fr.index(vm, RED_N), fr.index(vm, RED_K)) else {
        return Ok(Step::Done(Value::Undef));
    };
    if k >= n {
        vm.bytecode_builtin();
        return Ok(Step::Done(fr.get(vm, RED_ACC)));
    }
    let i = if matches!(fr.get(vm, RED_REVERSE), Value::Bool(true)) {
        n - 1 - k
    } else {
        k
    };
    fr.set_index(vm, RED_K, k + 1);
    let (f, acc) = (fr.slot(vm, RED_F), fr.slot(vm, RED_ACC));
    let v = Slot::pack(element_at(vm, id, i));
    fr.call_slots(vm, f, Slot::UNDEF, [acc, v, Slot::index(i), this])
}

fn u_reduce(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    reduce(vm, this, args, callee, false, false)
}

fn u_reduce_right(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    reduce(vm, this, args, callee, true, false)
}

// ---------- TextEncoder and TextDecoder ----------

#[derive(Clone)]
pub struct Decoder {
    pub fatal: bool,
    pub ignore_bom: bool,
    pub(crate) queued: Vec<u8>,
    pub(crate) seen: bool,
}

fn encoder_ctor(vm: &mut Vm, this: Value, _args: &[Value], _: Id) -> Res {
    requires_new(vm, &this, "TextEncoder")?;
    let proto = vm.realm.std.text_encoder;
    Ok(Value::Obj(vm.alloc(Obj::new(Some(proto), Kind::Ordinary))))
}

fn encoder_encode(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    let s = match arg(args, 0) {
        Value::Undef => String::new(),
        v => {
            let s = vm.string_of(&v)?;
            crate::strings::host_text(vm.text(s)).into_owned()
        }
    };
    Ok(new_bytes(vm, s.into_bytes(), false))
}

fn encoder_encode_into(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    let target = arg(args, 1);
    let Some(b) = as_bytes(vm, &target) else {
        let d = describe_value(vm, &target);
        return Err(vm.type_error(&format!(
            "TextEncoder.encodeInto expects a Uint8Array, received {d}."
        )));
    };
    let text = super::builtin_string(vm, &arg(args, 0))?;
    let text = crate::strings::host_text(&text).into_owned();
    // As many whole characters as fit, each counted in the UTF-16 code units it was.
    let (mut read, mut out) = (0, Vec::with_capacity(b.len.min(text.len())));
    for c in text.chars() {
        if out.len() + c.len_utf8() > b.len {
            break;
        }
        let mut buf = [0; 4];
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        read += c.len_utf16();
    }
    for (i, v) in out.iter().enumerate() {
        b.put(vm, i, *v);
    }
    Ok(read_written(vm, read, out.len()))
}

const UTF8_LABELS: [&str; 6] = [
    "unicode-1-1-utf-8",
    "unicode11utf8",
    "unicode20utf8",
    "utf-8",
    "utf8",
    "x-unicode20utf8",
];

fn decoder_ctor(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    requires_new(vm, &this, "TextDecoder")?;
    let label = match arg(args, 0) {
        Value::Undef => "utf-8".to_owned(),
        v => {
            let s = vm.string_of(&v)?;
            vm.text(s)
                .trim_matches(|c: char| c.is_ascii_whitespace())
                .to_lowercase()
        }
    };
    if !UTF8_LABELS.contains(&label.as_str()) {
        return Err(vm.range_error(&format!(
            "The \"{label}\" encoding is not supported; only UTF-8 is."
        )));
    }
    let mut flag = |name: &'static str| -> Result<bool, Value> {
        match arg(args, 1) {
            Value::Obj(o) => {
                let k = vm.atoms.intern_static(name);
                let v = vm.get_obj(o, k);
                vm.truthy_kept(&v)
            }
            _ => Ok(false),
        }
    };
    let fatal = flag("fatal")?;
    let ignore_bom = flag("ignoreBOM")?;
    let proto = vm.realm.std.text_decoder;
    let d = Decoder {
        fatal,
        ignore_bom,
        queued: Vec::new(),
        seen: false,
    };
    Ok(Value::Obj(vm.alloc(Obj::new(
        Some(proto),
        Kind::TextDecoder(Box::new(d)),
    ))))
}

pub fn decoder_prop(vm: &mut Vm, id: Id, key: Atom) -> Option<Value> {
    let Kind::TextDecoder(d) = &vm.heap[id as usize].kind else {
        return None;
    };
    let (fatal, ignore) = (d.fatal, d.ignore_bom);
    match vm.atoms.text(key) {
        "encoding" => Some(vm.static_str("utf-8")),
        "fatal" => Some(Value::Bool(fatal)),
        "ignoreBOM" => Some(Value::Bool(ignore)),
        _ => None,
    }
}

/// Where a streamed chunk can be decoded up to: before an incomplete trailing sequence, or after the first error
/// in fatal mode.
fn stream_boundary(bytes: &[u8], fatal: bool) -> (usize, bool) {
    let mut next = if fatal {
        0
    } else {
        bytes.len().saturating_sub(3)
    };
    while next < bytes.len() {
        let start = next;
        let lead = bytes[next];
        next += 1;
        if lead < 0x80 {
            continue;
        }
        if !(0xc2..=0xf4).contains(&lead) {
            if fatal {
                return (next, true);
            }
            continue;
        }
        let width = if lead < 0xe0 {
            2
        } else if lead < 0xf0 {
            3
        } else {
            4
        };
        let mut lower = match lead {
            0xe0 => 0xa0,
            0xf0 => 0x90,
            _ => 0x80,
        };
        let mut upper = match lead {
            0xed => 0x9f,
            0xf4 => 0x8f,
            _ => 0xbf,
        };
        while next < start + width {
            if next == bytes.len() {
                return (start, false);
            }
            let b = bytes[next];
            if b < lower || b > upper {
                if fatal {
                    return (next, true);
                }
                break;
            }
            next += 1;
            lower = 0x80;
            upper = 0xbf;
        }
    }
    (next, false)
}

fn decoder_decode(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let id = match this {
        Value::Obj(id) if matches!(vm.heap[id as usize].kind, Kind::TextDecoder(_)) => id,
        _ => return Err(incompatible(vm, "TextDecoder.prototype.decode", &this)),
    };
    let input = arg(args, 0);
    // An ArrayBuffer, a typed array of any kind or a DataView: the bytes it holds or views, as #152 decodes them.
    let bytes = match input {
        Value::Obj(o) => match &vm.heap[o as usize].kind {
            Kind::Bytes(b) => Some(**b),
            _ => None,
        },
        _ => None,
    };
    let chunk = match (input, bytes) {
        (Value::Undef, _) => Vec::new(),
        (_, Some(b)) => b.to_vec(vm),
        (v, None) => {
            let d = describe_value(vm, &v);
            return Err(vm.type_error(&format!(
                "TextDecoder.decode expects an ArrayBuffer or a Uint8Array, received {d}."
            )));
        }
    };
    let stream = match arg(args, 1) {
        Value::Undef => false,
        Value::Obj(o) => {
            let k = vm.atoms.intern_static("stream");
            let v = vm.get_obj(o, k);
            vm.truthy_kept(&v)?
        }
        Value::Null => false,
        _ => return Err(vm.type_error("TextDecoder.decode expects an options object.")),
    };
    let Kind::TextDecoder(d) = &mut vm.heap[id as usize].kind else {
        return Ok(Value::Undef);
    };
    let mut bytes = std::mem::take(&mut d.queued);
    bytes.extend_from_slice(&chunk);
    let (end, error) = if stream {
        stream_boundary(&bytes, d.fatal)
    } else {
        (bytes.len(), false)
    };
    d.queued = bytes[end.min(bytes.len())..].to_vec();
    let strip = !d.ignore_bom && !d.seen;
    if !stream {
        d.seen = false;
    }
    let fatal = d.fatal;
    if error {
        return Err(vm.type_error("TextDecoder.decode: the input is not valid utf-8."));
    }
    let part = &bytes[..end.min(bytes.len())];
    let text = if fatal {
        match std::str::from_utf8(part) {
            Ok(s) => s.to_owned(),
            Err(_) => {
                return Err(vm.type_error("TextDecoder.decode: the input is not valid utf-8."));
            }
        }
    } else {
        String::from_utf8_lossy(part).into_owned()
    };
    if stream
        && !text.is_empty()
        && let Kind::TextDecoder(d) = &mut vm.heap[id as usize].kind
    {
        d.seen = true;
    }
    let text = match text.strip_prefix('\u{feff}') {
        Some(rest) if strip => rest.to_owned(),
        _ => text,
    };
    Ok(vm.string_val(crate::strings::external_text(text)))
}

// ---------- atob and btoa ----------

fn global_atob(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    if args.is_empty() {
        return Err(vm.type_error("atob requires 1 argument (a string)"));
    }
    let s = vm.string_of(&args[0])?;
    match base64_decode(vm.text(s)) {
        Some(d) => {
            let out: String = d.into_iter().map(char::from).collect();
            Ok(vm.string_val(out))
        }
        None => Err(vm.type_error("The string contains invalid characters.")),
    }
}

fn global_btoa(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    if args.is_empty() {
        return Err(vm.type_error("btoa requires 1 argument (a string)"));
    }
    let s = vm.string_of(&args[0])?;
    let mut data = Vec::new();
    for c in vm.text(s).chars() {
        if c as u32 > 0xff {
            return Err(vm.type_error("The string contains invalid characters."));
        }
        data.push(c as u8);
    }
    let out = base64_encode(&data, false, true);
    Ok(vm.string_val(out))
}

/// The steps of this family's native frames (`native::NativeOp::Arrays`), by sub-op; see `native.rs`.
pub(crate) fn family_step(vm: &mut Vm, sub: u16, fr: Frame, input: Input) -> Result<Step, Value> {
    match sub {
        COLLECT => crate::native::for_of_step::<Collect>(vm, fr, input),
        WALK => walk_step(vm, fr, input),
        REDUCE => reduce_step(vm, fr, input),
        _ => Ok(Step::Done(Value::Undef)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ref_to_u8(n: f64) -> u8 {
        if !n.is_finite() {
            return 0;
        }
        n.trunc().rem_euclid(256.0) as u8
    }

    fn ref_to_i8(n: f64) -> i8 {
        ref_to_u8(n) as i8
    }

    fn ref_to_u16(n: f64) -> u16 {
        if !n.is_finite() {
            return 0;
        }
        n.trunc().rem_euclid(65536.0) as u16
    }

    fn ref_to_i16(n: f64) -> i16 {
        ref_to_u16(n) as i16
    }

    fn ref_to_u32(n: f64) -> u32 {
        if !n.is_finite() {
            return 0;
        }
        n.trunc().rem_euclid(4294967296.0) as u32
    }

    fn ref_to_i32(n: f64) -> i32 {
        ref_to_u32(n) as i32
    }

    fn ref_to_u8_clamped(n: f64) -> u8 {
        if n.is_nan() {
            0
        } else {
            n.clamp(0.0, 255.0).round_ties_even() as u8
        }
    }

    #[test]
    fn integer_conversions_match_ecma262_edge_cases() {
        let mut samples = vec![
            0.0,
            -0.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::from_bits(1),
            -f64::from_bits(1),
            f64::MIN_POSITIVE,
            -f64::MIN_POSITIVE,
            f64::MAX,
            f64::MIN,
            1e-300,
            -1e-300,
            0.1,
            -0.1,
            0.49999999999999994,
            0.5,
            -0.5,
            0.5000000000000001,
            0.9,
            -0.9,
            1.0,
            -1.0,
            1.5,
            -1.5,
            2.5,
            -2.5,
            3.5,
            -3.5,
            126.5,
            127.0,
            127.5,
            127.9,
            128.0_f64.next_down(),
            128.0,
            128.0_f64.next_up(),
            128.5,
            -127.5,
            -127.9,
            -128.0_f64.next_up(),
            -128.0,
            -128.0_f64.next_down(),
            -128.5,
            -129.0,
            254.5,
            255.0,
            255.4,
            255.5,
            255.9,
            256.0_f64.next_down(),
            256.0,
            256.0_f64.next_up(),
            256.5,
            257.0,
            -255.0,
            -255.5,
            -256.0,
            -256.5,
            -257.0,
            32767.0,
            32767.9,
            32768.0_f64.next_down(),
            32768.0,
            32768.5,
            -32767.9,
            -32768.0,
            -32768.0_f64.next_down(),
            -32768.5,
            -32769.0,
            65535.0,
            65535.9,
            65536.0_f64.next_down(),
            65536.0,
            65536.5,
            -65535.0,
            -65536.0,
            -65537.0,
            2147483647.0,
            2147483648.0_f64.next_down(),
            2147483648.0,
            2147483648.5,
            2147483649.0,
            -2147483647.0,
            -2147483648.0,
            -2147483648.0_f64.next_down(),
            -2147483648.5,
            -2147483649.0,
            4294967295.0,
            4294967296.0_f64.next_down(),
            4294967296.0,
            4294967296.5,
            4294967297.0,
            -4294967295.0,
            -4294967296.0,
            -4294967297.0,
            9007199254740991.0,  // 2^53 - 1
            9007199254740992.0,  // 2^53
            -9007199254740991.0, // -(2^53 - 1)
            -9007199254740992.0, // -2^53
            1e20,
            -1e20,
        ];
        // Dense sweep around 0..=260 including half-integers for round-ties-even.
        for i in -10..=260 {
            samples.push(i as f64);
            samples.push(i as f64 + 0.5);
        }

        for n in samples {
            assert_eq!(to_u8(n), ref_to_u8(n), "to_u8({n:?})");
            assert_eq!(to_i8(n), ref_to_i8(n), "to_i8({n:?})");
            assert_eq!(to_u16(n), ref_to_u16(n), "to_u16({n:?})");
            assert_eq!(to_i16(n), ref_to_i16(n), "to_i16({n:?})");
            assert_eq!(to_u32(n), ref_to_u32(n), "to_u32({n:?})");
            assert_eq!(to_i32(n), ref_to_i32(n), "to_i32({n:?})");
            assert_eq!(
                to_u8_clamped(n),
                ref_to_u8_clamped(n),
                "to_u8_clamped({n:?})"
            );
        }
    }
}
