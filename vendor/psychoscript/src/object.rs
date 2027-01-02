//! Heap objects, property storage and the atom interner.

use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::DiagnosticKind;
use crate::bytecode::FuncProto;
pub use crate::strings::{
    Atom, SYM_ASYNC_ITERATOR, SYM_ITERATOR, SYM_LAST, SYM_TO_PRIMITIVE, SYM_TO_STRING_TAG,
};
use crate::value::{Id, Slot, Value};
use crate::vm::{NativeFn, SavedFrame};

pub const ENUMERABLE: u8 = 1;
pub const WRITABLE: u8 = 2;
pub const DEFAULT_FLAGS: u8 = ENUMERABLE | WRITABLE;
pub const HIDDEN: u8 = WRITABLE;
/// Not configurable, so `delete` refuses it: the reference's frozen built-in constants and prototypes.
pub const FIXED: u8 = 4;
/// An accessor property: its value is a `Kind::Accessor` object holding the getter and the setter. Its `WRITABLE`
/// bit means nothing.
pub const ACCESSOR: u8 = 8;
/// An error's `stack` not read yet: its value is its `    at` lines, and its header is added at its first read (see
/// `stack.rs`).
pub const PENDING_STACK: u8 = 16;

/// One property: 16 bytes, its value packed in a word as on the stack.
#[derive(Clone, Copy)]
pub struct Prop {
    value: Slot,
    pub key: Atom,
    pub flags: u8,
}

impl Prop {
    #[inline(always)]
    pub fn new(key: Atom, value: Value, flags: u8) -> Prop {
        Prop {
            value: Slot::pack(value),
            key,
            flags,
        }
    }

    #[inline(always)]
    pub fn from_slot(key: Atom, value: Slot, flags: u8) -> Prop {
        Prop { value, key, flags }
    }

    #[inline(always)]
    pub fn value(&self) -> Value {
        self.value.get()
    }

    #[inline(always)]
    pub fn slot(&self) -> Slot {
        self.value
    }

    #[inline(always)]
    pub fn set_slot(&mut self, value: Slot) {
        self.value = value;
    }
}

const INDEX_THRESHOLD: usize = 12;

/// Heap-backed insertion-ordered dictionary property storage: thin 8 B pointer inside
/// [`Props::Dict`] and `&'static DictProps` inside [`Props::Shared`] for built-in objects.
#[derive(Clone, Default)]
pub struct DictProps {
    pub items: Vec<Prop>,
    pub index: Option<FxHashMap<Atom, u32>>,
}

impl DictProps {
    #[inline]
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            items: Vec::with_capacity(cap),
            index: None,
        }
    }

    fn from_shaped_extra(
        shape: crate::shape::ShapeId,
        values: &[Slot],
        extra: usize,
        shapes: &crate::shape::ShapeTable,
    ) -> Self {
        let len = shapes.len_of(shape);
        let mut items = Vec::with_capacity(len.saturating_add(extra).max(2));
        if !shape.is_empty() {
            let desc = shapes.get(shape);
            for (i, &(k, ())) in desc.keys.iter().enumerate() {
                items.push(Prop::from_slot(k, values[i], desc.flags_at(i)));
            }
        }
        let index = if items.len() > INDEX_THRESHOLD {
            Some(
                items
                    .iter()
                    .enumerate()
                    .map(|(i, p)| (p.key, i as u32))
                    .collect(),
            )
        } else {
            None
        };
        Self { items, index }
    }

    #[inline]
    pub fn find(&self, key: Atom) -> Option<usize> {
        if let Some(idx) = &self.index {
            return idx.get(&key).map(|&i| i as usize);
        }
        self.items.iter().position(|p| p.key == key)
    }

    #[inline]
    fn push_new_slot(&mut self, key: Atom, slot: Slot, flags: u8) {
        let i = self.items.len();
        if self.items.capacity() == 0 {
            self.items.reserve_exact(2);
        }
        self.items.push(Prop::from_slot(key, slot, flags));
        if let Some(idx) = &mut self.index {
            idx.insert(key, i as u32);
        } else if self.items.len() > INDEX_THRESHOLD {
            let map = self
                .items
                .iter()
                .enumerate()
                .map(|(i, p)| (p.key, i as u32))
                .collect();
            self.index = Some(map);
        }
    }

    fn rebuild_index(&mut self) {
        if self.index.is_some() || self.items.len() > INDEX_THRESHOLD {
            let map = self
                .items
                .iter()
                .enumerate()
                .map(|(i, p)| (p.key, i as u32))
                .collect();
            self.index = Some(map);
        }
    }

    fn remove(&mut self, key: Atom) -> bool {
        let Some(i) = self.find(key) else {
            return false;
        };
        self.items.remove(i);
        if self.index.is_some() {
            self.rebuild_index();
        }
        true
    }
}

/// Immutable frozen property storage shared copy-on-write across runs via [`Props::Boot`].
pub struct BootProps {
    pub items: Box<[Prop]>,
    pub index: Option<FxHashMap<Atom, u32>>,
}

impl BootProps {
    fn from_shaped(
        shape: crate::shape::ShapeId,
        values: &[Slot],
        shapes: &crate::shape::ShapeTable,
    ) -> Self {
        let items: Box<[Prop]> = if shape.is_empty() {
            Box::default()
        } else {
            let desc = shapes.get(shape);
            desc.keys
                .iter()
                .enumerate()
                .map(|(i, &(k, ()))| Prop::from_slot(k, values[i], desc.flags_at(i)))
                .collect()
        };
        let index = if items.len() > INDEX_THRESHOLD {
            Some(
                items
                    .iter()
                    .enumerate()
                    .map(|(i, p)| (p.key, i as u32))
                    .collect(),
            )
        } else {
            None
        };
        Self { items, index }
    }

    #[inline]
    pub fn find(&self, key: Atom) -> Option<usize> {
        if let Some(idx) = &self.index {
            return idx.get(&key).map(|&i| i as usize);
        }
        self.items.iter().position(|p| p.key == key)
    }
}

/// Insertion-ordered object properties packed into 16 bytes (zero `unsafe`).
///
/// - `Empty`: 0 B heap for property-less objects (arrays, closures, maps, sets, promises, `{}`).
/// - `Inline1`: 0 B heap for single-property objects stored inline in the 16 B enum.
/// - `Shaped2` / `Shaped4` / `Shaped8` / `Shaped16` / `Shaped32` / `Shaped64`: single-allocation
///   hidden-class `8 B/slot` value storage paired with a [`ShapeId`](crate::shape::ShapeId) in
///   `Vm::shapes` (covering all `MAX_SHAPE_LEN == 64` with zero double indirection).
/// - `Shared`: thin 8 B `&'static DictProps` pointing into `builtins::image()`.
/// - `Boot`: thin 8 B `Arc<BootProps>` shared copy-on-write across `BootImage` runs.
/// - `Dict`: thin 8 B `Box<DictProps>` fallback for deleted, reconfigured, accessor, or
///   polymorphic/large-dictionary objects.
#[derive(Clone, Default)]
pub enum Props {
    #[default]
    Empty,
    Inline1 {
        value: Slot,
        key: Atom,
        flags: u8,
    },
    Shaped2 {
        values: Box<[Slot; 2]>,
        shape: crate::shape::ShapeId,
    },
    Shaped4 {
        values: Box<[Slot; 4]>,
        shape: crate::shape::ShapeId,
    },
    Shaped8 {
        values: Box<[Slot; 8]>,
        shape: crate::shape::ShapeId,
    },
    Shaped16 {
        values: Box<[Slot; 16]>,
        shape: crate::shape::ShapeId,
    },
    Shaped32 {
        values: Box<[Slot; 32]>,
        shape: crate::shape::ShapeId,
    },
    Shaped64 {
        values: Box<[Slot; 64]>,
        shape: crate::shape::ShapeId,
    },
    Shared(&'static DictProps),
    Boot(Arc<BootProps>),
    Dict(Box<DictProps>),
}

const _: () = assert!(std::mem::size_of::<Props>() == 16);

/// Iterator over an object's own properties in insertion order.
pub enum PropsIter<'a> {
    Empty,
    Inline1(Option<Prop>),
    Shaped {
        shape: &'a crate::shape::Shape,
        values: &'a [Slot],
        idx: usize,
    },
    Slice(std::slice::Iter<'a, Prop>),
}

impl Iterator for PropsIter<'_> {
    type Item = Prop;

    #[inline]
    fn next(&mut self) -> Option<Prop> {
        match self {
            PropsIter::Empty => None,
            PropsIter::Inline1(opt) => opt.take(),
            PropsIter::Shaped { shape, values, idx } => {
                let i = *idx;
                let (key, flags) = shape.slot_at(i)?;
                *idx = i + 1;
                Some(Prop::from_slot(key, values[i], flags))
            }
            PropsIter::Slice(iter) => iter.next().copied(),
        }
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.len();
        (n, Some(n))
    }
}

impl ExactSizeIterator for PropsIter<'_> {
    #[inline]
    fn len(&self) -> usize {
        match self {
            PropsIter::Empty => 0,
            PropsIter::Inline1(opt) => usize::from(opt.is_some()),
            PropsIter::Shaped { shape, idx, .. } => shape.len().saturating_sub(*idx),
            PropsIter::Slice(iter) => iter.len(),
        }
    }
}

impl Props {
    pub fn from_items(items: Vec<Prop>, shapes: &mut crate::shape::ShapeTable) -> Self {
        let mut props = Props::Empty;
        if items.len() >= 2 {
            props.reserve_exact(items.len());
        }
        for p in items {
            // Route through `define_with_flags` so malformed snapshots with duplicate keys update
            // in place rather than inserting duplicate `Atom` slots into `ShapeTable`.
            props.define_with_flags(p.key, p.value(), p.flags, shapes);
        }
        props
    }

    /// Room for exactly `n` properties, for an object whose count is known as it is made.
    #[inline]
    pub fn reserve_exact(&mut self, n: usize) {
        match self {
            Props::Empty => match n {
                0 | 1 => {}
                2 => {
                    *self = Props::Shaped2 {
                        values: Box::new([Slot::UNDEF; 2]),
                        shape: crate::shape::ShapeId::EMPTY,
                    };
                }
                3 | 4 => {
                    *self = Props::Shaped4 {
                        values: Box::new([Slot::UNDEF; 4]),
                        shape: crate::shape::ShapeId::EMPTY,
                    };
                }
                5..=8 => {
                    *self = Props::Shaped8 {
                        values: Box::new([Slot::UNDEF; 8]),
                        shape: crate::shape::ShapeId::EMPTY,
                    };
                }
                9..=16 => {
                    *self = Props::Shaped16 {
                        values: Box::new([Slot::UNDEF; 16]),
                        shape: crate::shape::ShapeId::EMPTY,
                    };
                }
                17..=32 => {
                    *self = Props::Shaped32 {
                        values: Box::new([Slot::UNDEF; 32]),
                        shape: crate::shape::ShapeId::EMPTY,
                    };
                }
                33..=crate::shape::MAX_SHAPE_LEN => {
                    *self = Props::Shaped64 {
                        values: Box::new([Slot::UNDEF; 64]),
                        shape: crate::shape::ShapeId::EMPTY,
                    };
                }
                _ => {
                    *self = Props::Dict(Box::new(DictProps::with_capacity(n)));
                }
            },
            Props::Dict(d) => d.items.reserve_exact(n),
            _ => {}
        }
    }

    /// Returns the non-empty `ShapeId` if these properties are hidden-class backed.
    #[inline(always)]
    pub(crate) fn shape_id(&self) -> Option<crate::shape::ShapeId> {
        match self {
            Props::Shaped2 { shape, .. }
            | Props::Shaped4 { shape, .. }
            | Props::Shaped8 { shape, .. }
            | Props::Shaped16 { shape, .. }
            | Props::Shaped32 { shape, .. }
            | Props::Shaped64 { shape, .. }
                if !shape.is_empty() =>
            {
                Some(*shape)
            }
            _ => None,
        }
    }

    #[inline(always)]
    fn shaped_parts(&self) -> Option<(crate::shape::ShapeId, &[Slot])> {
        match self {
            Props::Shaped2 { shape, values } => Some((*shape, &values[..])),
            Props::Shaped4 { shape, values } => Some((*shape, &values[..])),
            Props::Shaped8 { shape, values } => Some((*shape, &values[..])),
            Props::Shaped16 { shape, values } => Some((*shape, &values[..])),
            Props::Shaped32 { shape, values } => Some((*shape, &values[..])),
            Props::Shaped64 { shape, values } => Some((*shape, &values[..])),
            _ => None,
        }
    }

    #[inline(always)]
    fn shaped_parts_mut(&mut self) -> Option<(crate::shape::ShapeId, &mut [Slot])> {
        match self {
            Props::Shaped2 { shape, values } => Some((*shape, &mut values[..])),
            Props::Shaped4 { shape, values } => Some((*shape, &mut values[..])),
            Props::Shaped8 { shape, values } => Some((*shape, &mut values[..])),
            Props::Shaped16 { shape, values } => Some((*shape, &mut values[..])),
            Props::Shaped32 { shape, values } => Some((*shape, &mut values[..])),
            Props::Shaped64 { shape, values } => Some((*shape, &mut values[..])),
            _ => None,
        }
    }

    #[inline(always)]
    fn shaped_slot_mut(&mut self) -> Option<(&mut crate::shape::ShapeId, &mut [Slot])> {
        match self {
            Props::Shaped2 { shape, values } => Some((shape, &mut values[..])),
            Props::Shaped4 { shape, values } => Some((shape, &mut values[..])),
            Props::Shaped8 { shape, values } => Some((shape, &mut values[..])),
            Props::Shaped16 { shape, values } => Some((shape, &mut values[..])),
            Props::Shaped32 { shape, values } => Some((shape, &mut values[..])),
            Props::Shaped64 { shape, values } => Some((shape, &mut values[..])),
            _ => None,
        }
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        match self {
            Props::Empty => true,
            Props::Inline1 { .. } => false,
            Props::Shaped2 { shape, .. }
            | Props::Shaped4 { shape, .. }
            | Props::Shaped8 { shape, .. }
            | Props::Shaped16 { shape, .. }
            | Props::Shaped32 { shape, .. }
            | Props::Shaped64 { shape, .. } => shape.is_empty(),
            Props::Shared(d) => d.items.is_empty(),
            Props::Boot(b) => b.items.is_empty(),
            Props::Dict(d) => d.items.is_empty(),
        }
    }

    #[inline(always)]
    pub fn len(&self, shapes: &crate::shape::ShapeTable) -> usize {
        match self {
            Props::Empty => 0,
            Props::Inline1 { .. } => 1,
            Props::Shaped2 { shape, .. }
            | Props::Shaped4 { shape, .. }
            | Props::Shaped8 { shape, .. }
            | Props::Shaped16 { shape, .. }
            | Props::Shaped32 { shape, .. }
            | Props::Shaped64 { shape, .. } => shapes.len_of(*shape),
            Props::Shared(d) => d.items.len(),
            Props::Boot(b) => b.items.len(),
            Props::Dict(d) => d.items.len(),
        }
    }

    #[inline]
    pub fn iter<'a>(&'a self, shapes: &'a crate::shape::ShapeTable) -> PropsIter<'a> {
        if let Some((shape, values)) = self.shaped_parts() {
            if shape.is_empty() {
                return PropsIter::Empty;
            }
            let desc = shapes.get(shape);
            return PropsIter::Shaped {
                shape: desc,
                values: &values[..desc.len()],
                idx: 0,
            };
        }
        match self {
            Props::Empty => PropsIter::Empty,
            Props::Inline1 { value, key, flags } => {
                PropsIter::Inline1(Some(Prop::from_slot(*key, *value, *flags)))
            }
            Props::Shared(d) => PropsIter::Slice(d.items.iter()),
            Props::Boot(b) => PropsIter::Slice(b.items.iter()),
            Props::Dict(d) => PropsIter::Slice(d.items.iter()),
            Props::Shaped2 { .. }
            | Props::Shaped4 { .. }
            | Props::Shaped8 { .. }
            | Props::Shaped16 { .. }
            | Props::Shaped32 { .. }
            | Props::Shaped64 { .. } => unreachable!(),
        }
    }

    /// Visits `(key, slot)` for property indices `from..to` (clamped to `len`).
    #[inline]
    pub fn trace_range(
        &self,
        shapes: &crate::shape::ShapeTable,
        from: usize,
        to: usize,
        f: &mut impl FnMut(Atom, Slot),
    ) {
        if let Some((shape, values)) = self.shaped_parts() {
            let meta = shapes.slots(shape);
            let start = from.min(meta.len());
            let end = to.min(meta.len());
            for (&(k, ()), &v) in meta[start..end].iter().zip(&values[start..end]) {
                f(k, v);
            }
            return;
        }
        match self {
            Props::Empty => {}
            Props::Inline1 { value, key, .. } => {
                if from == 0 && to > 0 {
                    f(*key, *value);
                }
            }
            Props::Shared(d) => {
                let start = from.min(d.items.len());
                let end = to.min(d.items.len());
                for p in &d.items[start..end] {
                    f(p.key, p.slot());
                }
            }
            Props::Boot(b) => {
                let start = from.min(b.items.len());
                let end = to.min(b.items.len());
                for p in &b.items[start..end] {
                    f(p.key, p.slot());
                }
            }
            Props::Dict(d) => {
                let start = from.min(d.items.len());
                let end = to.min(d.items.len());
                for p in &d.items[start..end] {
                    f(p.key, p.slot());
                }
            }
            Props::Shaped2 { .. }
            | Props::Shaped4 { .. }
            | Props::Shaped8 { .. }
            | Props::Shaped16 { .. }
            | Props::Shaped32 { .. }
            | Props::Shaped64 { .. } => unreachable!(),
        }
    }

    #[inline]
    pub fn find(&self, key: Atom, shapes: &crate::shape::ShapeTable) -> Option<usize> {
        match self {
            Props::Empty => None,
            Props::Inline1 { key: k, .. } => (*k == key).then_some(0),
            Props::Shaped2 { shape, .. }
            | Props::Shaped4 { shape, .. }
            | Props::Shaped8 { shape, .. }
            | Props::Shaped16 { shape, .. }
            | Props::Shaped32 { shape, .. }
            | Props::Shaped64 { shape, .. } => shapes.find(*shape, key),
            Props::Shared(d) => d.find(key),
            Props::Boot(b) => b.find(key),
            Props::Dict(d) => d.find(key),
        }
    }

    #[inline]
    pub fn get_at(&self, i: usize, shapes: &crate::shape::ShapeTable) -> Option<Prop> {
        if let Some((shape, values)) = self.shaped_parts() {
            let (k, f) = shapes.slot(shape, i)?;
            return Some(Prop::from_slot(k, values[i], f));
        }
        match self {
            Props::Empty => None,
            Props::Inline1 { value, key, flags } => {
                (i == 0).then_some(Prop::from_slot(*key, *value, *flags))
            }
            Props::Shared(d) => d.items.get(i).copied(),
            Props::Boot(b) => b.items.get(i).copied(),
            Props::Dict(d) => d.items.get(i).copied(),
            Props::Shaped2 { .. }
            | Props::Shaped4 { .. }
            | Props::Shaped8 { .. }
            | Props::Shaped16 { .. }
            | Props::Shaped32 { .. }
            | Props::Shaped64 { .. } => unreachable!(),
        }
    }

    /// The property `key`, data or accessor.
    #[inline]
    pub fn prop(&self, key: Atom, shapes: &crate::shape::ShapeTable) -> Option<Prop> {
        if let Some((shape, values)) = self.shaped_parts() {
            let i = shapes.find(shape, key)?;
            let (k, f) = shapes.slot(shape, i)?;
            return Some(Prop::from_slot(k, values[i], f));
        }
        match self {
            Props::Empty => None,
            Props::Inline1 {
                value,
                key: k,
                flags,
            } => (*k == key).then_some(Prop::from_slot(*k, *value, *flags)),
            Props::Shared(d) => d.find(key).map(|i| d.items[i]),
            Props::Boot(b) => b.find(key).map(|i| b.items[i]),
            Props::Dict(d) => d.find(key).map(|i| d.items[i]),
            Props::Shaped2 { .. }
            | Props::Shaped4 { .. }
            | Props::Shaped8 { .. }
            | Props::Shaped16 { .. }
            | Props::Shaped32 { .. }
            | Props::Shaped64 { .. } => unreachable!(),
        }
    }

    #[inline]
    pub fn get(&self, key: Atom, shapes: &crate::shape::ShapeTable) -> Option<Value> {
        self.prop(key, shapes).map(|p| p.value())
    }

    /// Converts non-`Dict` storage losslessly into `Props::Dict` with room for `extra` new entries.
    fn make_dict_with_extra(
        &mut self,
        extra: usize,
        shapes: &crate::shape::ShapeTable,
    ) -> &mut DictProps {
        if !matches!(self, Props::Dict(_)) {
            let dict = if let Some((shape, values)) = self.shaped_parts() {
                DictProps::from_shaped_extra(shape, values, extra, shapes)
            } else {
                match self {
                    Props::Empty => DictProps::with_capacity(extra.max(2)),
                    Props::Inline1 { value, key, flags } => {
                        let mut d = DictProps::with_capacity(1 + extra);
                        d.items.push(Prop::from_slot(*key, *value, *flags));
                        d
                    }
                    Props::Shared(d) => {
                        let mut items = Vec::with_capacity(d.items.len() + extra);
                        items.extend_from_slice(&d.items);
                        DictProps {
                            items,
                            index: d.index.clone(),
                        }
                    }
                    Props::Boot(b) => {
                        let mut items = Vec::with_capacity(b.items.len() + extra);
                        items.extend_from_slice(&b.items);
                        DictProps {
                            items,
                            index: b.index.clone(),
                        }
                    }
                    Props::Dict(_)
                    | Props::Shaped2 { .. }
                    | Props::Shaped4 { .. }
                    | Props::Shaped8 { .. }
                    | Props::Shaped16 { .. }
                    | Props::Shaped32 { .. }
                    | Props::Shaped64 { .. } => unreachable!(),
                }
            };
            *self = Props::Dict(Box::new(dict));
        }
        match self {
            Props::Dict(d) => d,
            _ => unreachable!("converted to Dict above"),
        }
    }

    /// Fast path for defining a default-flags property directly from a packed [`Slot`].
    ///
    /// On `Shaped*` receivers with remaining inline capacity, probes an existing default-flags
    /// transition first: a hit proves `key` is absent without `shapes.find` or `push_new_slot`.
    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn define_field_slot(
        &mut self,
        key: Atom,
        slot: Slot,
        shapes: &mut crate::shape::ShapeTable,
    ) {
        if !slot.is_uninit()
            && let Some((shape, values)) = self.shaped_slot_mut()
            && let Some((cur_len, next)) = shapes.peek_default_transition(*shape, key)
            && cur_len < values.len()
        {
            values[cur_len] = slot;
            *shape = next;
            return;
        }
        if matches!(self, Props::Empty) {
            *self = Props::Inline1 {
                value: slot,
                key,
                flags: DEFAULT_FLAGS,
            };
            return;
        }
        self.define_field_slot_slow(key, slot, shapes);
    }

    #[cold]
    #[inline(never)]
    fn define_field_slot_slow(
        &mut self,
        key: Atom,
        slot: Slot,
        shapes: &mut crate::shape::ShapeTable,
    ) {
        if let Some((shape, values)) = self.shaped_parts_mut() {
            if let Some(i) = shapes.find(shape, key) {
                if !slot.is_uninit()
                    && shapes
                        .slot(shape, i)
                        .is_some_and(|(_, f)| f == DEFAULT_FLAGS)
                {
                    values[i] = slot;
                    return;
                }
                let d = self.make_dict_with_extra(0, shapes);
                d.items[i].set_slot(slot);
                d.items[i].flags = DEFAULT_FLAGS;
                return;
            }
            self.push_new_slot(key, slot, DEFAULT_FLAGS, shapes);
            return;
        }
        match self {
            Props::Empty => {
                *self = Props::Inline1 {
                    value: slot,
                    key,
                    flags: DEFAULT_FLAGS,
                };
                return;
            }
            Props::Inline1 {
                value: v0,
                key: k0,
                flags: f0,
            } => {
                if *k0 == key {
                    *v0 = slot;
                    *f0 = DEFAULT_FLAGS;
                    return;
                }
            }
            Props::Shared(_) | Props::Boot(_) | Props::Dict(_) => {
                if let Some(i) = self.find(key, shapes) {
                    let d = self.make_dict_with_extra(0, shapes);
                    d.items[i].set_slot(slot);
                    d.items[i].flags = DEFAULT_FLAGS;
                    return;
                }
            }
            Props::Shaped2 { .. }
            | Props::Shaped4 { .. }
            | Props::Shaped8 { .. }
            | Props::Shaped16 { .. }
            | Props::Shaped32 { .. }
            | Props::Shaped64 { .. } => unreachable!(),
        }
        self.push_new_slot(key, slot, DEFAULT_FLAGS, shapes);
    }

    /// Fast path for defining a default-flags property on object literals and spreads.
    #[cfg_attr(debug_assertions, inline(never))]
    #[cfg_attr(not(debug_assertions), inline(always))]
    pub fn define_field(&mut self, key: Atom, value: Value, shapes: &mut crate::shape::ShapeTable) {
        self.define_field_slot(key, Slot::pack(value), shapes);
    }

    /// Sets `key` to `(value, flags)`, replacing any existing value and flags.
    pub fn define_with_flags(
        &mut self,
        key: Atom,
        value: Value,
        flags: u8,
        shapes: &mut crate::shape::ShapeTable,
    ) {
        if let Some(i) = self.find(key, shapes) {
            self.set_value_and_flags_at(i, value, flags, shapes);
            return;
        }
        self.push_new(key, value, flags, shapes);
    }

    /// Sets `key`'s value if present (preserving its flags), or appends `(key, value, flags)`.
    pub fn insert(
        &mut self,
        key: Atom,
        value: Value,
        flags: u8,
        shapes: &mut crate::shape::ShapeTable,
    ) {
        if let Some(i) = self.find(key, shapes) {
            self.set_value_at(i, value, shapes);
            return;
        }
        self.push_new(key, value, flags, shapes);
    }

    /// Appends a key known to be absent.
    pub fn push_new(
        &mut self,
        key: Atom,
        value: Value,
        flags: u8,
        shapes: &mut crate::shape::ShapeTable,
    ) {
        self.push_new_slot(key, Slot::pack(value), flags, shapes);
    }

    fn push_new_slot(
        &mut self,
        key: Atom,
        slot: Slot,
        flags: u8,
        shapes: &mut crate::shape::ShapeTable,
    ) {
        let shapeable = flags & (ACCESSOR | PENDING_STACK) == 0 && !slot.is_uninit();
        match self {
            Props::Empty => {
                *self = Props::Inline1 {
                    value: slot,
                    key,
                    flags,
                };
            }
            Props::Inline1 {
                value: v0,
                key: k0,
                flags: f0,
            } => {
                let (v0, k0, f0) = (*v0, *k0, *f0);
                if shapeable
                    && f0 & (ACCESSOR | PENDING_STACK) == 0
                    && !v0.is_uninit()
                    && let Some(s1) = shapes.transition(crate::shape::ShapeId::EMPTY, k0, f0)
                    && let Some(s2) = shapes.transition(s1, key, flags)
                {
                    *self = Props::Shaped2 {
                        values: Box::new([v0, slot]),
                        shape: s2,
                    };
                    return;
                }
                let mut d = DictProps::with_capacity(2);
                d.push_new_slot(k0, v0, f0);
                d.push_new_slot(key, slot, flags);
                *self = Props::Dict(Box::new(d));
            }
            Props::Shaped2 { shape, values } => {
                let cur_len = shapes.len_of(*shape);
                if shapeable && let Some(next) = shapes.transition(*shape, key, flags) {
                    if cur_len < 2 {
                        values[cur_len] = slot;
                        *shape = next;
                        return;
                    }
                    let [v0, v1] = **values;
                    *self = Props::Shaped4 {
                        values: Box::new([v0, v1, slot, Slot::UNDEF]),
                        shape: next,
                    };
                    return;
                }
                self.make_dict_with_extra(2, shapes)
                    .push_new_slot(key, slot, flags);
            }
            Props::Shaped4 { shape, values } => {
                let cur_len = shapes.len_of(*shape);
                if shapeable && let Some(next) = shapes.transition(*shape, key, flags) {
                    if cur_len < 4 {
                        values[cur_len] = slot;
                        *shape = next;
                        return;
                    }
                    let [v0, v1, v2, v3] = **values;
                    *self = Props::Shaped8 {
                        values: Box::new([
                            v0,
                            v1,
                            v2,
                            v3,
                            slot,
                            Slot::UNDEF,
                            Slot::UNDEF,
                            Slot::UNDEF,
                        ]),
                        shape: next,
                    };
                    return;
                }
                self.make_dict_with_extra(2, shapes)
                    .push_new_slot(key, slot, flags);
            }
            Props::Shaped8 { shape, values } => {
                let cur_len = shapes.len_of(*shape);
                if shapeable && let Some(next) = shapes.transition(*shape, key, flags) {
                    if cur_len < 8 {
                        values[cur_len] = slot;
                        *shape = next;
                        return;
                    }
                    let mut grown = Box::new([Slot::UNDEF; 16]);
                    grown[..8].copy_from_slice(&values[..]);
                    grown[8] = slot;
                    *self = Props::Shaped16 {
                        values: grown,
                        shape: next,
                    };
                    return;
                }
                self.make_dict_with_extra(4, shapes)
                    .push_new_slot(key, slot, flags);
            }
            Props::Shaped16 { shape, values } => {
                let cur_len = shapes.len_of(*shape);
                if shapeable && let Some(next) = shapes.transition(*shape, key, flags) {
                    if cur_len < 16 {
                        values[cur_len] = slot;
                        *shape = next;
                        return;
                    }
                    let mut grown = Box::new([Slot::UNDEF; 32]);
                    grown[..16].copy_from_slice(&values[..]);
                    grown[16] = slot;
                    *self = Props::Shaped32 {
                        values: grown,
                        shape: next,
                    };
                    return;
                }
                self.make_dict_with_extra(4, shapes)
                    .push_new_slot(key, slot, flags);
            }
            Props::Shaped32 { shape, values } => {
                let cur_len = shapes.len_of(*shape);
                if shapeable && let Some(next) = shapes.transition(*shape, key, flags) {
                    if cur_len < 32 {
                        values[cur_len] = slot;
                        *shape = next;
                        return;
                    }
                    let mut grown = Box::new([Slot::UNDEF; 64]);
                    grown[..32].copy_from_slice(&values[..]);
                    grown[32] = slot;
                    *self = Props::Shaped64 {
                        values: grown,
                        shape: next,
                    };
                    return;
                }
                self.make_dict_with_extra(4, shapes)
                    .push_new_slot(key, slot, flags);
            }
            Props::Shaped64 { shape, values } => {
                let cur_len = shapes.len_of(*shape);
                if shapeable
                    && cur_len < 64
                    && let Some(next) = shapes.transition(*shape, key, flags)
                {
                    values[cur_len] = slot;
                    *shape = next;
                    return;
                }
                self.make_dict_with_extra(4, shapes)
                    .push_new_slot(key, slot, flags);
            }
            Props::Shared(d) => {
                let extra = d.items.len().max(2);
                self.make_dict_with_extra(extra, shapes)
                    .push_new_slot(key, slot, flags);
            }
            Props::Boot(b) => {
                let extra = b.items.len().max(2);
                self.make_dict_with_extra(extra, shapes)
                    .push_new_slot(key, slot, flags);
            }
            Props::Dict(d) => d.push_new_slot(key, slot, flags),
        }
    }

    /// Updates the slot value at index `i` (preserving flags).
    #[inline]
    pub fn set_slot_at(&mut self, i: usize, slot: Slot, shapes: &crate::shape::ShapeTable) {
        if !slot.is_uninit()
            && let Some((_, values)) = self.shaped_parts_mut()
        {
            values[i] = slot;
            return;
        }
        match self {
            Props::Empty => unreachable!("set_slot_at on Empty"),
            Props::Inline1 { value, .. } => *value = slot,
            Props::Dict(d) => d.items[i].set_slot(slot),
            _ => {
                self.make_dict_with_extra(0, shapes).items[i].set_slot(slot);
            }
        }
    }

    /// Updates the value at index `i` (preserving flags).
    #[inline]
    pub fn set_value_at(&mut self, i: usize, value: Value, shapes: &crate::shape::ShapeTable) {
        self.set_slot_at(i, Slot::pack(value), shapes);
    }

    /// Updates the value at index `i` and clears `PENDING_STACK`.
    #[inline]
    pub fn set_value_clear_pending_at(
        &mut self,
        i: usize,
        value: Value,
        shapes: &crate::shape::ShapeTable,
    ) {
        let slot = Slot::pack(value);
        // Shaped properties never carry PENDING_STACK.
        if !slot.is_uninit()
            && let Some((_, values)) = self.shaped_parts_mut()
        {
            values[i] = slot;
            return;
        }
        match self {
            Props::Empty => unreachable!("set_value_clear_pending_at on Empty"),
            Props::Inline1 {
                value: v, flags, ..
            } => {
                *v = slot;
                *flags &= !PENDING_STACK;
            }
            Props::Dict(d) => {
                let p = &mut d.items[i];
                p.set_slot(slot);
                p.flags &= !PENDING_STACK;
            }
            _ => {
                let p = &mut self.make_dict_with_extra(0, shapes).items[i];
                p.set_slot(slot);
                p.flags &= !PENDING_STACK;
            }
        }
    }

    /// Updates both value and flags at index `i`, demoting `Shaped` to `Dict` if flags change or
    /// the new entry is not shape-eligible.
    pub fn set_value_and_flags_at(
        &mut self,
        i: usize,
        value: Value,
        flags: u8,
        shapes: &crate::shape::ShapeTable,
    ) {
        let slot = Slot::pack(value);
        if !slot.is_uninit()
            && let Some((shape, values)) = self.shaped_parts_mut()
            && shapes.slot(shape, i).is_some_and(|(_, f)| f == flags)
        {
            values[i] = slot;
            return;
        }
        match self {
            Props::Empty => unreachable!("set_value_and_flags_at on Empty"),
            Props::Inline1 {
                value: v, flags: f, ..
            } => {
                *v = slot;
                *f = flags;
            }
            Props::Dict(d) => {
                d.items[i].set_slot(slot);
                d.items[i].flags = flags;
            }
            _ => {
                let p = &mut self.make_dict_with_extra(0, shapes).items[i];
                p.set_slot(slot);
                p.flags = flags;
            }
        }
    }

    /// Puts a key known to be absent just before `before`, or last without it.
    pub fn insert_before(
        &mut self,
        before: Atom,
        key: Atom,
        value: Value,
        flags: u8,
        shapes: &mut crate::shape::ShapeTable,
    ) {
        let Some(i) = self.find(before, shapes) else {
            return self.push_new(key, value, flags, shapes);
        };
        let d = self.make_dict_with_extra(1, shapes);
        d.items.insert(i, Prop::new(key, value, flags));
        d.rebuild_index();
    }

    pub fn remove(&mut self, key: Atom, shapes: &crate::shape::ShapeTable) -> bool {
        match self {
            Props::Empty => false,
            Props::Inline1 { key: k, .. } => {
                if *k == key {
                    *self = Props::Empty;
                    true
                } else {
                    false
                }
            }
            Props::Shaped2 { shape, .. }
            | Props::Shaped4 { shape, .. }
            | Props::Shaped8 { shape, .. }
            | Props::Shaped16 { shape, .. }
            | Props::Shaped32 { shape, .. }
            | Props::Shaped64 { shape, .. } => {
                if shapes.find(*shape, key).is_none() {
                    return false;
                }
                self.make_dict_with_extra(0, shapes).remove(key)
            }
            Props::Shared(d) => {
                if d.find(key).is_none() {
                    return false;
                }
                self.make_dict_with_extra(0, shapes).remove(key)
            }
            Props::Boot(b) => {
                if b.find(key).is_none() {
                    return false;
                }
                self.make_dict_with_extra(0, shapes).remove(key)
            }
            Props::Dict(d) => d.remove(key),
        }
    }

    /// Normalizes a fresh `builtins::image()` object's properties so `Image` needs no `ShapeTable`
    /// and [`Props::shared`] borrows `&'static DictProps` directly.
    pub(crate) fn freeze_for_image(&mut self, shapes: &crate::shape::ShapeTable) {
        let len = self.len(shapes);
        if len == 0 {
            *self = Props::Empty;
            return;
        }
        if len == 1
            && let Some(p) = self.get_at(0, shapes)
        {
            *self = Props::Inline1 {
                value: p.slot(),
                key: p.key,
                flags: p.flags,
            };
            return;
        }
        if self.shaped_parts().is_some() {
            self.make_dict_with_extra(0, shapes);
        }
        // Populate an O(1) hash index on static built-in image objects with >= 4 properties (such
        // as `Object.prototype`) so prototype lookups avoid linear scans.
        if let Props::Dict(d) = self
            && d.index.is_none()
            && d.items.len() >= 4
        {
            d.index = Some(
                d.items
                    .iter()
                    .enumerate()
                    .map(|(i, p)| (p.key, i as u32))
                    .collect(),
            );
        }
    }

    /// These properties, read in place from the image's object they are of.
    pub(crate) fn shared(&'static self) -> Props {
        match self {
            Props::Empty => Props::Empty,
            Props::Inline1 { value, key, flags } => Props::Inline1 {
                value: *value,
                key: *key,
                flags: *flags,
            },
            Props::Shared(d) => Props::Shared(d),
            Props::Boot(b) => Props::Boot(Arc::clone(b)),
            Props::Dict(d) => Props::Shared(d),
            Props::Shaped2 { .. }
            | Props::Shaped4 { .. }
            | Props::Shaped8 { .. }
            | Props::Shaped16 { .. }
            | Props::Shaped32 { .. }
            | Props::Shaped64 { .. } => {
                unreachable!("builtins::image freezes shaped props before sharing")
            }
        }
    }

    /// Freezes owned property storage into an immutable `Arc<BootProps>` for copy-on-write sharing
    /// in a cached `BootImage`, leaving empty/1-prop objects inline and preserving `Props::Shared`
    /// for untouched built-in properties.
    pub(crate) fn freeze_boot(&self, shapes: &crate::shape::ShapeTable) -> Props {
        if let Some((shape, values)) = self.shaped_parts() {
            return Self::freeze_boot_shaped(shape, values, shapes);
        }
        match self {
            Props::Empty => Props::Empty,
            Props::Inline1 { value, key, flags } => Props::Inline1 {
                value: *value,
                key: *key,
                flags: *flags,
            },
            Props::Shared(d) => Props::Shared(d),
            Props::Boot(b) => Props::Boot(Arc::clone(b)),
            Props::Dict(d) => match d.items.as_slice() {
                [] => Props::Empty,
                [p] => Props::Inline1 {
                    value: p.slot(),
                    key: p.key,
                    flags: p.flags,
                },
                items => Props::Boot(Arc::new(BootProps {
                    items: items.into(),
                    index: d.index.clone(),
                })),
            },
            Props::Shaped2 { .. }
            | Props::Shaped4 { .. }
            | Props::Shaped8 { .. }
            | Props::Shaped16 { .. }
            | Props::Shaped32 { .. }
            | Props::Shaped64 { .. } => unreachable!(),
        }
    }

    fn freeze_boot_shaped(
        shape: crate::shape::ShapeId,
        values: &[Slot],
        shapes: &crate::shape::ShapeTable,
    ) -> Props {
        match shapes.len_of(shape) {
            0 => Props::Empty,
            1 => {
                let (k, f) = shapes.slot(shape, 0).expect("len 1 shape has slot 0");
                Props::Inline1 {
                    value: values[0],
                    key: k,
                    flags: f,
                }
            }
            _ => Props::Boot(Arc::new(BootProps::from_shaped(shape, values, shapes))),
        }
    }

    #[cfg(all(test, feature = "compiler"))]
    pub(crate) fn index_ptr(&self) -> Option<usize> {
        match self {
            Props::Boot(b) => b.index.as_ref().map(|m| std::ptr::from_ref(m) as usize),
            Props::Dict(d) => d.index.as_ref().map(|m| std::ptr::from_ref(m) as usize),
            Props::Shared(d) => d.index.as_ref().map(|m| std::ptr::from_ref(m) as usize),
            _ => None,
        }
    }

    #[cfg(all(test, feature = "compiler"))]
    pub(crate) fn capacity(&self) -> usize {
        match self {
            Props::Empty | Props::Shared(_) | Props::Boot(_) => 0,
            Props::Inline1 { .. } => 1,
            Props::Shaped2 { .. } => 2,
            Props::Shaped4 { .. } => 4,
            Props::Shaped8 { .. } => 8,
            Props::Shaped16 { .. } => 16,
            Props::Shaped32 { .. } => 32,
            Props::Shaped64 { .. } => 64,
            Props::Dict(d) => d.items.capacity(),
        }
    }

    /// Heap bytes backing these properties (zero for `Empty`, `Inline1`, `Shared`; exact slot
    /// buffers for `Shaped*`; deduplicated `Arc<BootProps>` for `Boot`; `DictProps` for `Dict`).
    pub(crate) fn heap_bytes(&self, seen_shared: &mut std::collections::HashSet<usize>) -> usize {
        match self {
            Props::Empty | Props::Inline1 { .. } | Props::Shared(_) => 0,
            Props::Shaped2 { .. } => std::mem::size_of::<[Slot; 2]>(),
            Props::Shaped4 { .. } => std::mem::size_of::<[Slot; 4]>(),
            Props::Shaped8 { .. } => std::mem::size_of::<[Slot; 8]>(),
            Props::Shaped16 { .. } => std::mem::size_of::<[Slot; 16]>(),
            Props::Shaped32 { .. } => std::mem::size_of::<[Slot; 32]>(),
            Props::Shaped64 { .. } => std::mem::size_of::<[Slot; 64]>(),
            Props::Boot(b) => {
                if Arc::strong_count(b) == 1 || seen_shared.insert(Arc::as_ptr(b) as usize) {
                    crate::mem_stats::arc_overhead()
                        .saturating_add(std::mem::size_of::<BootProps>())
                        .saturating_add(b.items.len().saturating_mul(std::mem::size_of::<Prop>()))
                        .saturating_add(b.index.as_ref().map_or(0, |map| {
                            crate::mem_stats::hash_table_bytes::<(Atom, u32)>(map.capacity())
                        }))
                } else {
                    0
                }
            }
            Props::Dict(d) => std::mem::size_of::<DictProps>()
                .saturating_add(crate::mem_stats::vec_bytes(&d.items))
                .saturating_add(d.index.as_ref().map_or(0, |map| {
                    crate::mem_stats::hash_table_bytes::<(Atom, u32)>(map.capacity())
                })),
        }
    }
}

/// An accessor property's halves: a function, or undefined for a missing half. A native half is the companion of a
/// built-in's accessor (see `builtins::accessors`); anything else callable is a program function, which only program
/// code may call.
#[derive(Clone, Copy, Debug)]
pub struct Accessor {
    pub get: Value,
    pub set: Value,
}

/// Inline 16-byte accessor pair stored directly in `Kind::Accessor` (`0 B` heap allocation).
#[derive(Clone, Copy)]
pub struct AccessorSlots {
    pub get: Slot,
    pub set: Slot,
}

const _: () = assert!(std::mem::size_of::<AccessorSlots>() == 16);

/// A path into a host namespace among the globals, as a small heap object: the path it was read from (`parent`) and
/// the name read (`name`); a namespace global itself has no parent, and its name is the global's label. Each read makes
/// a new one, as the reference's `HostNamespace` does; its whole path and label are built only when a call or a
/// message needs them (`Vm::ns_path`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NsPath {
    pub parent: u32,
    pub name: crate::strings::Atom,
}

impl NsPath {
    /// The `parent` of a namespace global.
    pub const ROOT: u32 = u32::MAX;

    pub fn is_root(&self) -> bool {
        self.parent == Self::ROOT
    }
}

/// A namespace path spelled out: the global it is under, by its label's atom, and the names below it.
pub struct NsRef {
    pub root: crate::strings::Atom,
    pub keys: Vec<crate::HostString>,
}

/// Appends `.key`, or `["key"]` when the key is not an identifier, to a label, as the reference's `member` writes it
/// (`JSON.stringify` escapes an unpaired surrogate, so a label is always well formed).
pub fn push_member(out: &mut String, key: &crate::HostString) {
    let ident = key.as_str().filter(|k| {
        let mut chars = k.chars();
        chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    });
    match ident {
        Some(k) => {
            out.push('.');
            out.push_str(k);
        }
        None => {
            out.push('[');
            out.push_str(&crate::Data::String(key.clone()).to_json_string());
            out.push(']');
        }
    }
}

/// A failure the interpreter or host raised, kept on the error object so a rethrow reports the same diagnostic.
#[derive(Clone, Debug)]
pub struct Failure {
    pub kind: DiagnosticKind,
    pub message: String,
    /// Source offset of the instruction that raised it, filled in when first thrown.
    pub offset: Option<u32>,
    /// Loaded module source index `offset` belongs to (`0` = `Vm::code`).
    pub source: u32,
    /// The part of the raising member expression the offset is taken from when it is filled in.
    pub site: crate::bytecode::Site,
    /// A host's failure (`Failure`, the reference's `HostFailure`): whatever its kind's name, uncaught it fails as an
    /// `Error` with its message, its kind kept.
    pub host: bool,
    /// The program's stack where it was first thrown, as `stack` lines; its first line is `offset`.
    pub trace: Option<String>,
}

/// Where the run first saw a value thrown, and the program's stack there as `stack` lines (the reference's `Throw`
/// node and trace): a value that is not an Error has no `stack` of its own to say it.
#[derive(Clone, Debug, Default)]
pub struct Thrown {
    pub offset: Option<u32>,
    pub source: u32,
    pub trace: Option<String>,
}

#[derive(Clone)]
pub struct Closure {
    pub proto: Arc<FuncProto>,
    pub upvals: Arc<[u32]>,
    pub this: Slot,
    /// [[HomeObject]]: the object a method was defined on, which `super` reads from; undefined for others.
    pub home: Slot,
    /// A class constructor's instance field initializer, once its class has one; for a function of built-in code
    /// (`Array.fromAsync`'s), the source offset of the program's call of it.
    pub fields: Slot,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Closure>() <= 56);

/// Heap-allocated reaction list for promises with 2+ pending reactions (thin 8 B box in `PromiseState`).
pub struct ReactionList(pub Vec<crate::vm::Reaction>);

/// Merged promise state and pending reactions (`16 B` inline inside `32 B` `PromiseData`).
pub enum PromiseState {
    PendingNone,
    PendingOne(Box<crate::vm::Reaction>),
    PendingMany(Box<ReactionList>),
    Fulfilled(Slot),
    Rejected(Slot),
}

const _: () = assert!(std::mem::size_of::<PromiseState>() <= 16);

impl PromiseState {
    #[inline(always)]
    pub fn is_pending(&self) -> bool {
        matches!(
            self,
            PromiseState::PendingNone | PromiseState::PendingOne(_) | PromiseState::PendingMany(_)
        )
    }

    #[inline(always)]
    pub fn has_reactions(&self) -> bool {
        matches!(
            self,
            PromiseState::PendingOne(_) | PromiseState::PendingMany(_)
        )
    }

    #[inline]
    pub fn reactions(&self) -> &[crate::vm::Reaction] {
        match self {
            PromiseState::PendingOne(r) => std::slice::from_ref(r),
            PromiseState::PendingMany(rs) => &rs.0,
            PromiseState::PendingNone | PromiseState::Fulfilled(_) | PromiseState::Rejected(_) => {
                &[]
            }
        }
    }

    #[inline]
    pub fn iter(&self) -> std::slice::Iter<'_, crate::vm::Reaction> {
        self.reactions().iter()
    }

    #[inline]
    pub fn push(&mut self, reaction: crate::vm::Reaction) {
        let prev = std::mem::replace(self, PromiseState::PendingNone);
        *self = match prev {
            PromiseState::PendingNone => PromiseState::PendingOne(Box::new(reaction)),
            PromiseState::PendingOne(first) => {
                PromiseState::PendingMany(Box::new(ReactionList(vec![*first, reaction])))
            }
            PromiseState::PendingMany(mut list) => {
                list.0.push(reaction);
                PromiseState::PendingMany(list)
            }
            settled => settled,
        };
    }

    /// Heap bytes owned by pending reaction storage (`0` for `PendingNone` / settled).
    #[inline]
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            PromiseState::PendingOne(_) => std::mem::size_of::<crate::vm::Reaction>(),
            PromiseState::PendingMany(list) => std::mem::size_of::<ReactionList>()
                .saturating_add(crate::mem_stats::vec_bytes(&list.0)),
            PromiseState::PendingNone | PromiseState::Fulfilled(_) | PromiseState::Rejected(_) => 0,
        }
    }
}

pub struct PromiseData {
    /// Merged promise state and pending reactions (field named `reactions` so `stack.rs`'s
    /// `d.reactions.iter()` works directly).
    pub reactions: PromiseState,
    /// Where the program made it (the call of the built-in, the `new Promise`): a reason it rejects with, not located
    /// yet, is thrown there (the reference's `Resolving.site`).
    pub site: Option<crate::bytecode::CallSite>,
    /// Where its rejection reason was thrown, once it is rejected.
    pub thrown: Option<Box<Thrown>>,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<PromiseData>() <= 32);

/// Key for Map and Set under SameValueZero; strings compare by their interned atom.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MapKey {
    Undef,
    Null,
    Bool(bool),
    Num(u64),
    Str(Atom),
    Obj(Id),
    Sym(u32),
    Token(u64),
}

/// One word per key. A number's bits fold their high half into the low half: an integer's double has its low
/// mantissa bits all zero, and those are the bits the Fx hash puts in the table's tag, which then matches in every
/// slot of a probed group.
impl std::hash::Hash for MapKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let (tag, x) = match *self {
            MapKey::Undef => (0u64, 0),
            MapKey::Null => (1, 0),
            MapKey::Bool(b) => (2, b as u64),
            MapKey::Num(n) => (3, n ^ (n >> 32)),
            MapKey::Str(a) => (4, a as u64),
            MapKey::Obj(id) => (5, id as u64),
            MapKey::Sym(s) => (6, s as u64),
            MapKey::Token(t) => (7, t ^ (t >> 32)),
        };
        state.write_u64(x ^ (tag << 61));
    }
}

const _: () = assert!(std::mem::size_of::<(Slot, Slot)>() == 16);

/// Insertion-ordered hash map. Each entry has a logical position, numbered in insertion order and never reused, and
/// iterators hold logical positions, so they stay valid across deletes, inserts, `clear()` and compaction.
/// Entries are packed into 16-byte `(Slot, Slot)` pairs; a delete writes `Slot::TOMBSTONE` in the key slot, and
/// once tombstones outnumber live entries they are dropped.
#[derive(Clone, Default)]
pub struct OrderedMap {
    entries: Vec<(Slot, Slot)>,
    /// While `sparse` is `None`, entry `i` is at logical position `base + i`.
    base: u64,
    sparse: Option<Sparse>,
    /// Key to slot in `entries`, plus `shift` (wrapping), so dropping entries off the front leaves it as it is.
    index: FxHashMap<MapKey, u32>,
    shift: u32,
    pub live: usize,
}

/// The logical positions of a map or set whose compaction left gaps between them.
#[derive(Clone)]
struct Sparse {
    /// One per entry, increasing.
    positions: Vec<u64>,
    /// The position the next inserted entry gets.
    next: u64,
}

impl OrderedMap {
    /// A map with these live entries at these logical positions and the position the next insert gets, as a
    /// snapshot saved it, or `None` if the positions don't increase below `end`.
    pub fn restore(end: u64, entries: Vec<(u64, Value, Value)>, keys: Vec<MapKey>) -> Option<Self> {
        if !entries.windows(2).all(|w| w[0].0 < w[1].0)
            || entries.last().is_some_and(|e| e.0 >= end)
        {
            return None;
        }
        let positions = entries.iter().map(|e| e.0).collect();
        let mut packed = Vec::with_capacity(entries.len());
        packed.extend(
            entries
                .iter()
                .map(|&(_, k, v)| (Slot::pack(k), Slot::pack(v))),
        );
        let mut map = OrderedMap {
            index: keys.into_iter().zip(0..).collect(),
            live: packed.len(),
            entries: packed,
            ..OrderedMap::default()
        };
        map.place(positions, end);
        Some(map)
    }

    /// The storage, deleted entries included, for tracing it a range at a time. A delete may compact it; the collector
    /// traces a map whole before any write to it, so a range never shifts under it.
    pub fn slots(&self) -> &[(Slot, Slot)] {
        &self.entries
    }

    /// The live entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (Value, Value)> + '_ {
        self.entries
            .iter()
            .filter(|&&(k, _)| !k.is_tombstone())
            .map(|&(k, v)| (k.get(), v.get()))
    }

    /// The live entries in insertion order, with their logical positions.
    pub fn positioned(&self) -> impl Iterator<Item = (u64, Value, Value)> + '_ {
        self.entries
            .iter()
            .enumerate()
            .filter(|&(_, &(k, _))| !k.is_tombstone())
            .map(|(i, &(k, v))| (self.position(i), k.get(), v.get()))
    }

    /// The logical position the next inserted entry gets.
    pub fn end(&self) -> u64 {
        match &self.sparse {
            Some(s) => s.next,
            None => self.base + self.entries.len() as u64,
        }
    }

    /// The first live entry at logical position `*at` or after; moves `*at` just past it.
    #[inline(always)]
    pub fn next_entry(&self, at: &mut u64) -> Option<(Value, Value)> {
        // An iterator's next entry is usually the one right after its last.
        if self.sparse.is_none()
            && let Some(&(k, v)) = at
                .checked_sub(self.base)
                .and_then(|i| self.entries.get(usize::try_from(i).ok()?))
            && !k.is_tombstone()
        {
            *at += 1;
            return Some((k.get(), v.get()));
        }
        self.seek(at)
    }

    /// Out of line, so iterators inline only the common case of `next_entry`.
    #[inline(never)]
    fn seek(&self, at: &mut u64) -> Option<(Value, Value)> {
        let mut i = match &self.sparse {
            Some(s) => s.positions.partition_point(|&q| q < *at),
            None => usize::try_from(at.saturating_sub(self.base)).unwrap_or(usize::MAX),
        };
        while let Some(&(k, v)) = self.entries.get(i) {
            if !k.is_tombstone() {
                *at = self.position(i) + 1;
                return Some((k.get(), v.get()));
            }
            i += 1;
        }
        None
    }

    fn position(&self, i: usize) -> u64 {
        match &self.sparse {
            Some(s) => s.positions[i],
            None => self.base + i as u64,
        }
    }

    #[inline]
    pub fn get(&self, key: MapKey) -> Option<Value> {
        self.get_slot(key).map(Slot::get)
    }

    #[inline]
    pub fn get_slot(&self, key: MapKey) -> Option<Slot> {
        let i = self.index.get(&key)?.wrapping_sub(self.shift);
        let (k, v) = self.entries[i as usize];
        (!k.is_tombstone()).then_some(v)
    }

    #[inline]
    pub fn has(&self, key: MapKey) -> bool {
        self.index.contains_key(&key)
    }

    pub fn set(&mut self, key: MapKey, k: Value, v: Value) {
        let next = (self.entries.len() as u32).wrapping_add(self.shift);
        match self.index.entry(key) {
            std::collections::hash_map::Entry::Occupied(i) => {
                let e = &mut self.entries[i.get().wrapping_sub(self.shift) as usize];
                if !e.0.is_tombstone() {
                    e.1 = Slot::pack(v);
                }
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(next);
                let k = if let Value::Num(n) = k {
                    Value::Num(if n == 0.0 { 0.0 } else { n })
                } else {
                    k
                };
                self.entries.push((Slot::pack(k), Slot::pack(v)));
                if let Some(s) = &mut self.sparse {
                    s.positions.push(s.next);
                    s.next += 1;
                }
                self.live += 1;
            }
        }
    }

    pub fn delete(&mut self, key: MapKey) -> bool {
        let Some(i) = self.index.remove(&key) else {
            return false;
        };
        self.entries[i.wrapping_sub(self.shift) as usize] = (Slot::TOMBSTONE, Slot::UNDEF);
        self.live -= 1;
        if self.entries.len() - self.live > self.live.max(32) {
            self.compact();
        }
        true
    }

    /// The index in the storage of the first slot at logical position `at` or after.
    fn slot_at(&self, at: u64) -> usize {
        match &self.sparse {
            Some(s) => s.positions.partition_point(|&q| q < at),
            None => usize::try_from(at.saturating_sub(self.base)).unwrap_or(usize::MAX),
        }
        .min(self.entries.len())
    }

    /// Up to `max` storage slots from logical position `*at` on, each live entry passed to `f`; moves `*at` past
    /// them. Returns how many slots it looked at, 0 at the end. Logical positions survive deletes and compaction, so
    /// the collector scans a `WeakMap` a part at a time while the program changes it.
    pub fn scan(&self, at: &mut u64, max: usize, mut f: impl FnMut(Value, Value)) -> usize {
        let from = self.slot_at(*at);
        let to = from.saturating_add(max).min(self.entries.len());
        for &(k, v) in &self.entries[from..to] {
            if !k.is_tombstone() {
                f(k.get(), v.get());
            }
        }
        if to > from {
            *at = self.position(to - 1) + 1;
        }
        to - from
    }

    /// `scan` for the collector's weak sweep: deletes each entry whose object key is not `live`, and leaves the
    /// tombstones to `compact_within`, or to a later insert (`compact_before_growing`) or delete. Returns how many
    /// slots it looked at, 0 at the end.
    pub fn sweep_weak(&mut self, at: &mut u64, max: usize, live: impl Fn(Id) -> bool) -> usize {
        let from = self.slot_at(*at);
        let to = from.saturating_add(max).min(self.entries.len());
        for e in &mut self.entries[from..to] {
            if let Some(id) = e.0.obj()
                && !live(id)
            {
                self.index.remove(&MapKey::Obj(id));
                *e = (Slot::TOMBSTONE, Slot::UNDEF);
                self.live -= 1;
            }
        }
        if to > from {
            *at = self.position(to - 1) + 1;
        }
        to - from
    }

    /// Before an insert into a weak table: if the storage is full and tombstones the collector left are most of it,
    /// compacts it rather than let it grow.
    pub fn compact_before_growing(&mut self) {
        if self.entries.len() == self.entries.capacity()
            && self.entries.len() - self.live > self.live.max(32)
        {
            self.compact();
        }
    }

    /// Compacts the storage if tombstones are most of it, as a delete would, when that touches at most `max` slots;
    /// returns how many it touched.
    pub fn compact_within(&mut self, max: usize) -> usize {
        let len = self.entries.len();
        if len - self.live <= self.live.max(32) || len > max {
            return 0;
        }
        self.compact();
        len
    }

    /// Entries added after a `clear()` follow every position handed out before it, so iterators continue with them.
    pub fn clear(&mut self) {
        let end = self.end();
        self.entries.clear();
        self.index.clear();
        self.live = 0;
        self.place(Vec::new(), end);
    }

    /// Drops the tombstones, keeping each survivor's logical position: those in front alone if few are left behind
    /// them, which moves the rest down without touching the index.
    #[inline(never)]
    fn compact(&mut self) {
        let end = self.end();
        let front = self
            .entries
            .iter()
            .take_while(|e| e.0.is_tombstone())
            .count();
        if self.entries.len() - self.live - front <= self.live.max(32) / 2 {
            self.entries.drain(..front);
            self.shift = self.shift.wrapping_add(front as u32);
            match self.sparse.take() {
                Some(mut s) => {
                    s.positions.drain(..front);
                    self.place(s.positions, end);
                }
                None => self.base += front as u64,
            }
            return;
        }
        let old = self.sparse.take();
        let mut slots = vec![0; self.entries.len()];
        let mut positions = Vec::with_capacity(self.live);
        let mut kept = 0;
        for (i, slot) in slots.iter_mut().enumerate() {
            *slot = kept as u32;
            let e = self.entries[i];
            if !e.0.is_tombstone() {
                self.entries[kept] = e;
                positions.push(match &old {
                    Some(old) => old.positions[i],
                    None => self.base + i as u64,
                });
                kept += 1;
            }
        }
        self.entries.truncate(kept);
        for i in self.index.values_mut() {
            *i = slots[i.wrapping_sub(self.shift) as usize];
        }
        self.shift = 0;
        self.place(positions, end);
    }

    /// Gives the entries these increasing logical positions, below `end`, the position the next insert gets.
    fn place(&mut self, positions: Vec<u64>, end: u64) {
        match positions.first() {
            None => {
                self.base = end;
                self.sparse = None;
            }
            Some(&first) if first + positions.len() as u64 == end => {
                self.base = first;
                self.sparse = None;
            }
            Some(_) => {
                self.sparse = Some(Sparse {
                    positions,
                    next: end,
                })
            }
        }
    }

    /// Heap bytes backing this ordered map's entries, optional sparse positions, and hash index.
    pub(crate) fn heap_bytes(&self) -> usize {
        crate::mem_stats::vec_bytes(&self.entries)
            .saturating_add(
                self.sparse
                    .as_ref()
                    .map_or(0, |s| crate::mem_stats::vec_bytes(&s.positions)),
            )
            .saturating_add(crate::mem_stats::hash_table_bytes::<(MapKey, u32)>(
                self.index.capacity(),
            ))
    }
}

/// Insertion-ordered hash set for `Set` and `WeakSet`. Like [`OrderedMap`], each entry has a
/// monotonic logical position so live iterators survive deletes, inserts, `clear()` and
/// compaction, while storing a single 8-byte [`Slot`] per entry with [`Slot::TOMBSTONE`] for
/// deleted slots.
#[derive(Clone, Default)]
pub struct OrderedSet {
    entries: Vec<Slot>,
    /// While `sparse` is `None`, entry `i` is at logical position `base + i`.
    base: u64,
    sparse: Option<Sparse>,
    /// Key to slot in `entries`, plus `shift` (wrapping), so dropping entries off the front leaves it as it is.
    index: FxHashMap<MapKey, u32>,
    shift: u32,
    pub live: usize,
}

impl OrderedSet {
    /// A set with these live entries at these logical positions and the position the next insert gets, as a
    /// snapshot saved it, or `None` if the positions don't increase below `end`.
    pub fn restore(end: u64, entries: Vec<(u64, Value)>, keys: Vec<MapKey>) -> Option<Self> {
        if !entries.windows(2).all(|w| w[0].0 < w[1].0)
            || entries.last().is_some_and(|e| e.0 >= end)
        {
            return None;
        }
        let positions = entries.iter().map(|e| e.0).collect();
        let mut packed = Vec::with_capacity(entries.len());
        packed.extend(entries.iter().map(|&(_, k)| Slot::pack(k)));
        let mut set = OrderedSet {
            index: keys.into_iter().zip(0..).collect(),
            live: packed.len(),
            entries: packed,
            ..OrderedSet::default()
        };
        set.place(positions, end);
        Some(set)
    }

    /// The storage, deleted entries included, for tracing it a range at a time.
    pub fn slots(&self) -> &[Slot] {
        &self.entries
    }

    /// The live entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = Value> + '_ {
        self.entries
            .iter()
            .filter(|&&k| !k.is_tombstone())
            .map(|&k| k.get())
    }

    /// The live entries in insertion order, with their logical positions.
    pub fn positioned(&self) -> impl Iterator<Item = (u64, Value)> + '_ {
        self.entries
            .iter()
            .enumerate()
            .filter(|&(_, &k)| !k.is_tombstone())
            .map(|(i, &k)| (self.position(i), k.get()))
    }

    /// The logical position the next inserted entry gets.
    pub fn end(&self) -> u64 {
        match &self.sparse {
            Some(s) => s.next,
            None => self.base + self.entries.len() as u64,
        }
    }

    /// The first live entry at logical position `*at` or after; moves `*at` just past it.
    #[inline(always)]
    pub fn next_entry(&self, at: &mut u64) -> Option<Value> {
        if self.sparse.is_none()
            && let Some(&k) = at
                .checked_sub(self.base)
                .and_then(|i| self.entries.get(usize::try_from(i).ok()?))
            && !k.is_tombstone()
        {
            *at += 1;
            return Some(k.get());
        }
        self.seek(at)
    }

    /// Out of line, so iterators inline only the common case of `next_entry`.
    #[inline(never)]
    fn seek(&self, at: &mut u64) -> Option<Value> {
        let mut i = match &self.sparse {
            Some(s) => s.positions.partition_point(|&q| q < *at),
            None => usize::try_from(at.saturating_sub(self.base)).unwrap_or(usize::MAX),
        };
        while let Some(&k) = self.entries.get(i) {
            if !k.is_tombstone() {
                *at = self.position(i) + 1;
                return Some(k.get());
            }
            i += 1;
        }
        None
    }

    fn position(&self, i: usize) -> u64 {
        match &self.sparse {
            Some(s) => s.positions[i],
            None => self.base + i as u64,
        }
    }

    #[inline]
    pub fn has(&self, key: MapKey) -> bool {
        self.index.contains_key(&key)
    }

    pub fn add(&mut self, key: MapKey, k: Value) {
        let next = (self.entries.len() as u32).wrapping_add(self.shift);
        if let std::collections::hash_map::Entry::Vacant(slot) = self.index.entry(key) {
            slot.insert(next);
            let k = if let Value::Num(n) = k {
                Value::Num(if n == 0.0 { 0.0 } else { n })
            } else {
                k
            };
            self.entries.push(Slot::pack(k));
            if let Some(s) = &mut self.sparse {
                s.positions.push(s.next);
                s.next += 1;
            }
            self.live += 1;
        }
    }

    pub fn delete(&mut self, key: MapKey) -> bool {
        let Some(i) = self.index.remove(&key) else {
            return false;
        };
        self.entries[i.wrapping_sub(self.shift) as usize] = Slot::TOMBSTONE;
        self.live -= 1;
        if self.entries.len() - self.live > self.live.max(32) {
            self.compact();
        }
        true
    }

    /// The index in the storage of the first slot at logical position `at` or after.
    fn slot_at(&self, at: u64) -> usize {
        match &self.sparse {
            Some(s) => s.positions.partition_point(|&q| q < at),
            None => usize::try_from(at.saturating_sub(self.base)).unwrap_or(usize::MAX),
        }
        .min(self.entries.len())
    }

    /// Collector's weak sweep: deletes each entry whose object key is not `live`, leaving
    /// tombstones to `compact_within`, or to a later insert (`compact_before_growing`) or delete.
    /// Returns how many slots it looked at, 0 at the end.
    pub fn sweep_weak(&mut self, at: &mut u64, max: usize, live: impl Fn(Id) -> bool) -> usize {
        let from = self.slot_at(*at);
        let to = from.saturating_add(max).min(self.entries.len());
        for e in &mut self.entries[from..to] {
            if let Some(id) = e.obj()
                && !live(id)
            {
                self.index.remove(&MapKey::Obj(id));
                *e = Slot::TOMBSTONE;
                self.live -= 1;
            }
        }
        if to > from {
            *at = self.position(to - 1) + 1;
        }
        to - from
    }

    /// Before an insert into a weak table: if the storage is full and tombstones the collector left are most of it,
    /// compacts it rather than let it grow.
    pub fn compact_before_growing(&mut self) {
        if self.entries.len() == self.entries.capacity()
            && self.entries.len() - self.live > self.live.max(32)
        {
            self.compact();
        }
    }

    /// Compacts the storage if tombstones are most of it, as a delete would, when that touches at most `max` slots;
    /// returns how many it touched.
    pub fn compact_within(&mut self, max: usize) -> usize {
        let len = self.entries.len();
        if len - self.live <= self.live.max(32) || len > max {
            return 0;
        }
        self.compact();
        len
    }

    /// Entries added after a `clear()` follow every position handed out before it, so iterators continue with them.
    pub fn clear(&mut self) {
        let end = self.end();
        self.entries.clear();
        self.index.clear();
        self.live = 0;
        self.place(Vec::new(), end);
    }

    /// Drops the tombstones, keeping each survivor's logical position: those in front alone if few are left behind
    /// them, which moves the rest down without touching the index.
    #[inline(never)]
    fn compact(&mut self) {
        let end = self.end();
        let front = self.entries.iter().take_while(|e| e.is_tombstone()).count();
        if self.entries.len() - self.live - front <= self.live.max(32) / 2 {
            self.entries.drain(..front);
            self.shift = self.shift.wrapping_add(front as u32);
            match self.sparse.take() {
                Some(mut s) => {
                    s.positions.drain(..front);
                    self.place(s.positions, end);
                }
                None => self.base += front as u64,
            }
            return;
        }
        let old = self.sparse.take();
        let mut slots = vec![0; self.entries.len()];
        let mut positions = Vec::with_capacity(self.live);
        let mut kept = 0;
        for (i, slot) in slots.iter_mut().enumerate() {
            *slot = kept as u32;
            let e = self.entries[i];
            if !e.is_tombstone() {
                self.entries[kept] = e;
                positions.push(match &old {
                    Some(old) => old.positions[i],
                    None => self.base + i as u64,
                });
                kept += 1;
            }
        }
        self.entries.truncate(kept);
        for i in self.index.values_mut() {
            *i = slots[i.wrapping_sub(self.shift) as usize];
        }
        self.shift = 0;
        self.place(positions, end);
    }

    /// Gives the entries these increasing logical positions, below `end`, the position the next insert gets.
    fn place(&mut self, positions: Vec<u64>, end: u64) {
        match positions.first() {
            None => {
                self.base = end;
                self.sparse = None;
            }
            Some(&first) if first + positions.len() as u64 == end => {
                self.base = first;
                self.sparse = None;
            }
            Some(_) => {
                self.sparse = Some(Sparse {
                    positions,
                    next: end,
                })
            }
        }
    }

    /// Heap bytes backing this ordered set's entries, optional sparse positions, and hash index.
    pub(crate) fn heap_bytes(&self) -> usize {
        crate::mem_stats::vec_bytes(&self.entries)
            .saturating_add(
                self.sparse
                    .as_ref()
                    .map_or(0, |s| crate::mem_stats::vec_bytes(&s.positions)),
            )
            .saturating_add(crate::mem_stats::hash_table_bytes::<(MapKey, u32)>(
                self.index.capacity(),
            ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IterKind {
    Keys,
    Values,
    Entries,
}

pub enum GenState {
    /// Not running: its frame and its own value stack.
    Suspended(Box<SavedFrame>),
    /// Running on its own stack; the box holds the stack of whoever resumed it, until it yields or finishes.
    Running(Box<SavedFrame>),
    Done,
}

/// An async generator: its body, where it is, and the requests waiting for it.
pub struct AsyncGen {
    pub state: GenState,
    pub phase: AsyncPhase,
    pub queue: std::collections::VecDeque<AsyncRequest>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AsyncPhase {
    Start,
    /// Suspended at a `yield`, waiting for a request.
    Yield,
    /// Running, or suspended at an `await` inside its body.
    Executing,
    /// Settling a `return` request after the body ended.
    AwaitingReturn,
    Completed,
}

/// A `next`, `throw` or `return` (0, 1, 2) request and the promise it answers.
pub struct AsyncRequest {
    pub kind: u8,
    pub value: Value,
    pub promise: Id,
}

/// Built-ins that `Op::Call` can evaluate directly on `Slot`s without building a native call argument slice.
/// Fits in the padding byte of `Kind::Native`, keeping `size_of::<Kind>() == 32`.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum FastMath {
    #[default]
    None = 0,
    GeneratorNext,
    StrCharCodeAt,
    Floor,
    Ceil,
    Trunc,
    Round,
    Abs,
    Sqrt,
    Sin,
    Cos,
    Log,
    Fround,
    Min,
    Max,
    Imul,
    /// With labels on, every built-in's class instead (`labels.rs`), which routes its calls through
    /// `Vm::call_labeled`: what it does with labeled arguments. A run with labels off has none of these.
    #[cfg(feature = "labels")]
    LabelPure,
    #[cfg(feature = "labels")]
    LabelPureNoCallback,
    #[cfg(feature = "labels")]
    LabelStore,
    #[cfg(feature = "labels")]
    LabelInvoke,
    #[cfg(feature = "labels")]
    LabelMapKey,
    #[cfg(feature = "labels")]
    LabelIterate,
    #[cfg(feature = "labels")]
    LabelSort,
    #[cfg(feature = "labels")]
    LabelLog,
    #[cfg(feature = "labels")]
    LabelHost,
    #[cfg(feature = "labels")]
    LabelHook,
    #[cfg(feature = "labels")]
    LabelRegExp,
    #[cfg(feature = "labels")]
    LabelAssign,
    /// `Array.prototype.join` and `String.prototype.concat`, which keep where labeled parts are in what they join.
    #[cfg(feature = "labels")]
    LabelJoin,
    /// Fast-path native built-ins placed strictly after `LabelJoin` (`>= 32`) so saved snapshot
    /// label-class codes `16..=28` never shift.
    ArrayIsArray = 32,
    ArrayPush,
    ArrayPop,
    MapGet,
    MapHas,
    SetHas,
}

#[cfg(feature = "labels")]
const _: () = {
    assert!(FastMath::LabelPure as u8 == 16);
    assert!(FastMath::LabelJoin as u8 == 28);
    assert!(FastMath::ArrayIsArray as u8 == 32);
};

#[cfg(feature = "labels")]
impl FastMath {
    /// Whether it is a label class (see above).
    #[inline(always)]
    pub fn is_label(self) -> bool {
        (FastMath::LabelPure as u8..=FastMath::LabelJoin as u8).contains(&(self as u8))
    }

    /// The label class of a code (`as u8`), as a snapshot saves it.
    pub fn label_class(code: u8) -> Option<FastMath> {
        use FastMath::*;
        [
            LabelPure,
            LabelPureNoCallback,
            LabelStore,
            LabelInvoke,
            LabelMapKey,
            LabelIterate,
            LabelSort,
            LabelLog,
            LabelHost,
            LabelHook,
            LabelRegExp,
            LabelAssign,
            LabelJoin,
        ]
        .into_iter()
        .find(|c| *c as u8 == code)
    }
}

pub enum Kind {
    Ordinary,
    Array(Vec<Slot>),
    Arguments(Vec<Slot>),
    Closure(Box<Closure>),
    Native {
        f: NativeFn,
        data: Slot,
        name: Atom,
        length: u8,
        ctor: bool,
        fast: FastMath,
    },
    Bound(Box<(Value, Value, Vec<Value>)>),
    Error(Option<Box<Failure>>),
    Promise(Box<PromiseData>),
    Map(Box<OrderedMap>),
    Set(Box<OrderedSet>),
    Generator(GenState),
    ArrayIter {
        target: Id,
        pos: u32,
        kind: IterKind,
    },
    MapIter {
        target: Id,
        /// The logical position to continue from (see `OrderedMap`), `u64::MAX` once done.
        pos: u64,
        kind: IterKind,
    },
    StrIter {
        s: crate::strings::StrId,
        pos: u32,
    },
    ListIter {
        items: Arc<[Value]>,
        pos: u32,
    },
    /// A path into a host namespace among the globals, the reference's `HostNamespace`.
    Namespace(NsPath),
    /// An ordinary object whose keys missing from it and its prototypes are the host's. The three slots are
    /// `get`, `set` and `delete`: a read calls `get` (this, key, computed), a write calls `set` (this, key, value,
    /// computed) when it is a function, and a delete calls `delete` (this, key, computed) when it is a function.
    /// `computed` is `false` for a static name (`ob.k`) and `true` for a bracket key (`ob['k']`, `ob[expr]`,
    /// `ob[0]`). Made only by [`HostCtx::host_items`](crate::HostCtx::host_items) and its sibling
    /// [`HostCtx::host_items_with_delete`](crate::HostCtx::host_items_with_delete).
    HostItems(Box<[Value; 3]>),
    /// Shared state of a promise's resolve/reject pair: the promise, and whether either already ran.
    Resolvers {
        promise: Id,
        done: bool,
    },
    /// Shared state of a `Promise.all`-family combinator.
    Combinator(Box<Combinator>),
    RegExp(Box<crate::builtins::regexp::RegExpData>),
    /// A Date's time value.
    Date(f64),
    Bytes(Box<crate::builtins::bytes::Bytes>),
    /// A typed array buffer's bytes, which its views and its `ArrayBuffer` (`Bytes`) reference by id. Programs never
    /// see it. Its prototype slot holds its `ArrayBuffer` object once one is made, so every view gives the same one.
    Storage(Vec<u8>),
    TextDecoder(Box<crate::builtins::bytes::Decoder>),
    WeakMap(Box<OrderedMap>),
    WeakSet(Box<OrderedSet>),
    IterHelper(Box<crate::builtins::iterator::Helper>),
    Url(Box<crate::builtins::web::UrlData>),
    SearchParams(Box<crate::builtins::web::Params>),
    Headers(Box<crate::builtins::web::HeaderList>),
    /// A live iterator over a standard-library collection.
    /// A crossing to the host in progress (see `cross`).
    Cross(Box<crate::cross::Cross>),
    ExoticIter {
        target: Id,
        pos: u32,
        kind: IterKind,
    },
    AsyncGenerator(Box<AsyncGen>),
    /// An async iterator over a sync one, for `for await` and an async generator's `yield*`.
    AsyncFromSync {
        sync: Id,
        next: Slot,
    },
    /// An object with accessors the host answers, such as a streaming response.
    /// The getter and setter of an accessor property (see `ACCESSOR`), never reachable as a value.
    Accessor(AccessorSlots),
    /// The integer of a `Value::Big`, immutable and never reachable as an object: in place up to 128 bits, boxed beyond (`BigNum`).
    BigInt(crate::builtins::bigint::BigNum),
    /// The value and label set of a `Value::Lbl` (see `labels.rs`), immutable and never reachable as an object. The
    /// value is never labeled itself.
    #[cfg(feature = "labels")]
    Labeled {
        value: Value,
        set: u32,
    },
    /// A labeled string the program joined from labeled and plain text, with where its labeled parts are
    /// (`label_vm.rs`): as `Labeled` otherwise.
    #[cfg(feature = "labels")]
    LabeledText(Box<LabeledText>),
    /// A labeled value an operation derived, the derivation hook allowing it, with the operation and what it took
    /// (`label_vm.rs`, `Decision::origin`): as `Labeled` otherwise.
    #[cfg(feature = "labels")]
    LabeledFrom(Box<LabeledFrom>),
}

/// What `Kind::LabeledFrom` holds: the value, its label set, the operation that made it, and what that took, each
/// input's value without its labels and its label set (so an input's own origin is no part of it).
#[cfg(feature = "labels")]
#[derive(Clone)]
pub struct LabeledFrom {
    pub value: Value,
    pub set: u32,
    pub op: std::borrow::Cow<'static, str>,
    pub inputs: FromInputs,
}

/// What a `LabeledFrom`'s operation took: two or fewer in place, as an operator's are, or more.
#[cfg(feature = "labels")]
#[derive(Clone)]
pub enum FromInputs {
    Two(u8, [(Value, u32); 2]),
    Many(Box<[(Value, u32)]>),
}

#[cfg(feature = "labels")]
impl FromInputs {
    pub fn of(inputs: impl ExactSizeIterator<Item = (Value, u32)>) -> FromInputs {
        let n = inputs.len();
        if n > 2 {
            return FromInputs::Many(inputs.collect());
        }
        let mut two = [(Value::Undef, 0); 2];
        for (slot, i) in two.iter_mut().zip(inputs) {
            *slot = i;
        }
        FromInputs::Two(n as u8, two)
    }
}

#[cfg(feature = "labels")]
impl std::ops::Deref for FromInputs {
    type Target = [(Value, u32)];

    fn deref(&self) -> &[(Value, u32)] {
        match self {
            FromInputs::Two(n, two) => two.get(..*n as usize).unwrap_or_default(),
            FromInputs::Many(inputs) => inputs,
        }
    }
}

/// What `Kind::LabeledText` holds: the text, its label set, and its labeled parts, in order and apart.
#[cfg(feature = "labels")]
#[derive(Clone)]
pub struct LabeledText {
    pub value: Value,
    pub set: u32,
    pub parts: TextParts,
}

/// The labeled parts of a `LabeledText`: one in place, as most joined text has, or more.
#[cfg(feature = "labels")]
#[derive(Clone)]
pub enum TextParts {
    One(TextPart),
    Many(Box<[TextPart]>),
}

#[cfg(feature = "labels")]
impl TextParts {
    /// The parts of a list of them: none for an empty one.
    pub fn of(parts: Vec<TextPart>) -> Option<TextParts> {
        match parts.len() {
            0 => None,
            1 => parts.first().copied().map(TextParts::One),
            _ => Some(TextParts::Many(parts.into_boxed_slice())),
        }
    }
}

#[cfg(feature = "labels")]
impl std::ops::Deref for TextParts {
    type Target = [TextPart];

    fn deref(&self) -> &[TextPart] {
        match self {
            TextParts::One(p) => std::slice::from_ref(p),
            TextParts::Many(parts) => parts,
        }
    }
}

/// A labeled part of a `LabeledText`: a range of its UTF-16 code units and the label set of what was joined there.
#[cfg(feature = "labels")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextPart {
    pub start: u32,
    pub end: u32,
    pub set: u32,
}

#[derive(Clone)]
pub struct Combinator {
    pub kind: CombKind,
    pub promise: Id,
    pub values: Vec<Value>,
    pub remaining: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CombKind {
    All,
    AllSettled,
    Any,
}

pub const NON_EXTENSIBLE: u8 = 1;
pub const FROZEN: u8 = 2;
pub const SEALED: u8 = 4;
/// A function whose own `name` was deleted; it reads the inherited one.
pub const NAME_DELETED: u8 = 8;
/// A function whose own `length` was deleted; it reads the inherited one.
pub const LENGTH_DELETED: u8 = 16;
/// An array too long for its items: they hold a dense prefix, and its other elements and its length are own
/// properties (see `Vm::array_len`).
pub const SPARSE: u8 = 32;
/// A built-in callback sites don't admit (the reference's `callback: false`): the `Promise` statics and `Symbol`.
pub const NOT_CALLBACK: u8 = 64;
/// A program accessor was defined here at some point (the reference's `hasProgramAccessors`): the bulk readers' cue to
/// take their slow paths.
pub const ACCESSORS: u8 = 128;

/// Sentinel stored in `Obj::proto` for objects with a `null` prototype.
/// (`Id(0)` is a valid heap object id, so `Option<NonZeroU32>` must not be used.)
pub const NO_PROTO: u32 = u32::MAX;

pub struct Obj {
    pub kind: Kind,
    pub props: Props,
    proto: u32,
    /// The native `JSON.stringify` walk that last visited it (`Vm::json_walk`).
    pub visit: u32,
    pub flags: u8,
    /// Set once a reference to this object has been stored in a data container (array, arguments, or object property).
    /// An uncontained object can only form a cycle with itself.
    pub contained: bool,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Obj>() == 64);

impl Obj {
    #[inline(always)]
    pub fn proto(&self) -> Option<Id> {
        (self.proto != NO_PROTO).then_some(self.proto)
    }

    #[inline(always)]
    pub fn set_proto(&mut self, proto: Option<Id>) {
        self.proto = proto.unwrap_or(NO_PROTO);
    }

    pub fn new(proto: Option<Id>, kind: Kind) -> Obj {
        Obj {
            kind,
            props: Props::default(),
            proto: proto.unwrap_or(NO_PROTO),
            visit: 0,
            flags: 0,
            contained: false,
        }
    }

    pub fn new_contained(proto: Option<Id>, kind: Kind, contained: bool) -> Obj {
        Obj {
            kind,
            props: Props::default(),
            proto: proto.unwrap_or(NO_PROTO),
            visit: 0,
            flags: 0,
            contained,
        }
    }

    pub(crate) fn from_snapshot(proto: Option<Id>, props: Props, kind: Kind, flags: u8) -> Obj {
        Obj {
            kind,
            props,
            proto: proto.unwrap_or(NO_PROTO),
            visit: 0,
            flags,
            contained: true,
        }
    }

    /// A run's copy of an object of the image, whose kinds are the few with nothing a run owns alone. Its properties
    /// stay the image's until the run writes one.
    pub(crate) fn clone_base(&'static self) -> Obj {
        let kind = match &self.kind {
            Kind::Ordinary => Kind::Ordinary,
            Kind::Array(items) => Kind::Array(items.clone()),
            Kind::Native {
                f,
                data,
                name,
                length,
                ctor,
                fast,
            } => Kind::Native {
                f: *f,
                data: *data,
                name: *name,
                length: *length,
                ctor: *ctor,
                fast: *fast,
            },
            Kind::Accessor(a) => Kind::Accessor(*a),
            Kind::Namespace(n) => Kind::Namespace(*n),
            Kind::Error(None) => Kind::Error(None),
            Kind::Date(t) => Kind::Date(*t),
            _ => unreachable!("a fresh runtime makes no object of this kind"),
        };
        Obj {
            kind,
            props: self.props.shared(),
            proto: self.proto,
            visit: 0,
            flags: self.flags,
            contained: true,
        }
    }

    /// Freezes an object from a finished boot VM into an immutable `BootImage` entry:
    /// converts non-empty `Shaped`/`Dict` properties into `Props::Boot(Arc<BootProps>)` while
    /// keeping `Props::Empty`, `Props::Inline1`, and `Props::Shared` intact.
    pub(crate) fn freeze_boot(
        &self,
        shapes: &crate::shape::ShapeTable,
    ) -> Result<Obj, &'static str> {
        self.clone_boot_with(self.props.freeze_boot(shapes))
    }

    /// Clones an object from a cached `BootImage` into a VM's owned base heap (materializing
    /// `Base::Own` on first mutation). Preserves `Props::Shared` and `Props::Boot` `Arc`s so
    /// untouched objects remain copy-on-write.
    pub(crate) fn clone_boot(&self) -> Result<Obj, &'static str> {
        self.clone_boot_with(self.props.clone())
    }

    fn clone_boot_with(&self, props: Props) -> Result<Obj, &'static str> {
        let kind = match &self.kind {
            Kind::Ordinary => Kind::Ordinary,
            Kind::Array(items) => Kind::Array(items.clone()),
            Kind::Arguments(items) => Kind::Arguments(items.clone()),
            Kind::Closure(c) => Kind::Closure(c.clone()),
            Kind::Native {
                f,
                data,
                name,
                length,
                ctor,
                fast,
            } => Kind::Native {
                f: *f,
                data: *data,
                name: *name,
                length: *length,
                ctor: *ctor,
                fast: *fast,
            },
            Kind::Bound(b) => Kind::Bound(b.clone()),
            Kind::Error(e) => Kind::Error(e.clone()),
            Kind::Promise(p) => {
                // `vm::Reaction` is not `Clone`, so settled/empty-pending promises clone cleanly
                // while promises with pending reactions cannot be cached in a boot image.
                let reactions = match &p.reactions {
                    PromiseState::PendingNone => PromiseState::PendingNone,
                    PromiseState::Fulfilled(v) => PromiseState::Fulfilled(*v),
                    PromiseState::Rejected(e) => PromiseState::Rejected(*e),
                    PromiseState::PendingOne(_) | PromiseState::PendingMany(_) => {
                        return Err("boot module left pending promise reactions");
                    }
                };
                Kind::Promise(Box::new(PromiseData {
                    reactions,
                    site: p.site,
                    thrown: p.thrown.clone(),
                }))
            }
            Kind::Map(m) => Kind::Map(m.clone()),
            Kind::Set(m) => Kind::Set(m.clone()),
            Kind::WeakMap(m) => Kind::WeakMap(m.clone()),
            Kind::WeakSet(m) => Kind::WeakSet(m.clone()),
            Kind::Generator(g) => match g {
                GenState::Done => Kind::Generator(GenState::Done),
                GenState::Suspended(_) | GenState::Running(_) => {
                    return Err("boot module left an active generator or host crossing");
                }
            },
            Kind::ArrayIter { target, pos, kind } => Kind::ArrayIter {
                target: *target,
                pos: *pos,
                kind: *kind,
            },
            Kind::MapIter { target, pos, kind } => Kind::MapIter {
                target: *target,
                pos: *pos,
                kind: *kind,
            },
            Kind::StrIter { s, pos } => Kind::StrIter { s: *s, pos: *pos },
            Kind::ListIter { items, pos } => Kind::ListIter {
                items: items.clone(),
                pos: *pos,
            },
            Kind::Namespace(n) => Kind::Namespace(*n),
            Kind::HostItems(hooks) => Kind::HostItems(hooks.clone()),
            Kind::Resolvers { promise, done } => Kind::Resolvers {
                promise: *promise,
                done: *done,
            },
            Kind::Combinator(c) => Kind::Combinator(c.clone()),
            Kind::RegExp(r) => Kind::RegExp(r.clone()),
            Kind::Date(t) => Kind::Date(*t),
            Kind::Bytes(b) => Kind::Bytes(b.clone()),
            Kind::Storage(v) => Kind::Storage(v.clone()),
            Kind::TextDecoder(d) => Kind::TextDecoder(d.clone()),
            Kind::IterHelper(h) => Kind::IterHelper(h.clone()),
            // Cloned field by field so `builtins/web.rs` needs no extra derives.
            Kind::Url(u) => Kind::Url(Box::new(crate::builtins::web::UrlData {
                url: u.url.clone(),
                params: u.params,
            })),
            Kind::SearchParams(p) => Kind::SearchParams(Box::new(crate::builtins::web::Params {
                list: p.list.clone(),
                url: p.url,
            })),
            Kind::Headers(h) => Kind::Headers(Box::new(crate::builtins::web::HeaderList {
                list: h.list.clone(),
            })),
            Kind::Cross(_) => {
                return Err("boot module left an active generator or host crossing");
            }
            Kind::ExoticIter { target, pos, kind } => Kind::ExoticIter {
                target: *target,
                pos: *pos,
                kind: *kind,
            },
            Kind::AsyncGenerator(_) => {
                return Err("boot module left an active generator or host crossing");
            }
            Kind::AsyncFromSync { sync, next } => Kind::AsyncFromSync {
                sync: *sync,
                next: *next,
            },
            Kind::Accessor(a) => Kind::Accessor(*a),
            Kind::BigInt(n) => Kind::BigInt(n.clone()),
            #[cfg(feature = "labels")]
            Kind::Labeled { value, set } => Kind::Labeled {
                value: *value,
                set: *set,
            },
            #[cfg(feature = "labels")]
            Kind::LabeledText(t) => Kind::LabeledText(t.clone()),
            #[cfg(feature = "labels")]
            Kind::LabeledFrom(f) => Kind::LabeledFrom(f.clone()),
        };
        Ok(Obj {
            proto: self.proto,
            props,
            kind,
            flags: self.flags,
            contained: self.contained,
            visit: 0,
        })
    }

    pub fn is_callable(&self) -> bool {
        match &self.kind {
            Kind::Closure(_) | Kind::Native { .. } | Kind::Bound(_) => true,
            Kind::Namespace(n) => !n.is_root(),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(n: u64) -> (MapKey, Value) {
        (MapKey::Num((n as f64).to_bits()), Value::Num(n as f64))
    }

    fn num(v: Value) -> f64 {
        match v {
            Value::Num(n) => n,
            _ => unreachable!(),
        }
    }

    fn keys(m: &OrderedMap) -> Vec<f64> {
        m.iter().map(|(k, _)| num(k)).collect()
    }

    fn set_keys(s: &OrderedSet) -> Vec<f64> {
        s.iter().map(num).collect()
    }

    /// A small deterministic generator.
    fn lcg(state: &mut u64) -> u64 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        *state >> 33
    }

    fn assert_bounded(m: &OrderedMap) {
        assert!(
            m.entries.len() <= m.live + m.live.max(32),
            "{} slots for {} entries",
            m.entries.len(),
            m.live
        );
    }

    fn assert_set_bounded(s: &OrderedSet) {
        assert!(
            s.entries.len() <= s.live + s.live.max(32),
            "{} slots for {} entries",
            s.entries.len(),
            s.live
        );
    }

    #[test]
    fn churn_around_two_thousand_entries_stays_within_twice_the_live_ones() {
        // A Map deleting random keys, and a Set deleting its oldest: 400k operations each around 2,000 entries.
        let (mut map, mut set) = (OrderedMap::default(), OrderedSet::default());
        let (mut live, mut order) = (Vec::new(), std::collections::VecDeque::new());
        let mut rng = 7;
        for n in 0..200_000u64 {
            let (k, v) = key(n);
            map.set(k, v, v);
            set.add(k, v);
            live.push(n);
            order.push_back(n);
            if live.len() > 2000 {
                let gone = live.swap_remove(lcg(&mut rng) as usize % live.len());
                assert!(map.delete(key(gone).0));
                assert!(set.delete(key(order.pop_front().unwrap()).0));
            }
            assert_bounded(&map);
            assert_set_bounded(&set);
        }
        live.sort_unstable();
        let mut got = keys(&map);
        got.sort_by(f64::total_cmp);
        assert_eq!(got, live.iter().map(|&n| n as f64).collect::<Vec<_>>());
        assert_eq!(
            set_keys(&set),
            order.iter().map(|&n| n as f64).collect::<Vec<_>>()
        );
        assert_eq!(map.get(key(199_999).0).map(num), Some(199_999.0));
        assert!(set.has(key(199_999).0));
    }

    #[test]
    fn a_permanent_first_key_with_churn_behind_it_stays_bounded() {
        let mut m = OrderedMap::default();
        let (k, v) = key(u64::MAX >> 12);
        m.set(k, v, v);
        for n in 0..400_000u64 {
            let (k, v) = key(n);
            m.set(k, v, v);
            if n >= 2000 {
                assert!(m.delete(key(n - 2000).0));
            }
            assert_bounded(&m);
        }
        assert!(m.sparse.is_some());
        let got = keys(&m);
        assert_eq!(got[0], (u64::MAX >> 12) as f64);
        assert_eq!(
            got[1..],
            (398_000..400_000).map(|n| n as f64).collect::<Vec<_>>()[..]
        );
        let mut at = 0;
        assert_eq!(m.next_entry(&mut at).map(|e| num(e.0)), Some(num(v)));
        assert_eq!(m.get(key(399_999).0).map(num), Some(399_999.0));
    }

    /// The collector's weak scan and sweep go a few slots at a time while deletes compact the map and inserts follow:
    /// the scan sees each entry there throughout exactly once, and the sweep leaves exactly the live keys.
    #[test]
    fn weak_scan_and_sweep_resume_through_compaction() {
        fn obj(n: u32) -> (MapKey, Value) {
            (MapKey::Obj(n), Value::Obj(n))
        }
        fn id(v: &Value) -> u32 {
            match v {
                Value::Obj(n) => *n,
                _ => unreachable!(),
            }
        }
        /// A few deletes and inserts, as the program makes between two steps.
        fn churn(m: &mut OrderedMap, present: &mut Vec<u32>, next: &mut u32, rng: &mut u64) {
            for _ in 0..lcg(rng) % 8 {
                if !lcg(rng).is_multiple_of(4) && !present.is_empty() {
                    // The sweep may have deleted it first.
                    let gone = present.swap_remove(lcg(rng) as usize % present.len());
                    m.delete(obj(gone).0);
                } else {
                    let (k, v) = obj(*next);
                    m.set(k, v, v);
                    present.push(*next);
                    *next += 1;
                }
            }
        }
        let mut rng = 5;
        for _ in 0..50 {
            let mut m = OrderedMap::default();
            let mut present: Vec<u32> = (0..500).collect();
            for &n in &present {
                let (k, v) = obj(n);
                m.set(k, v, v);
            }
            let mut next = 500;
            let start = present.clone();
            let (mut seen, mut at) = (Vec::new(), 0);
            let mut compactions = 0;
            while m.scan(&mut at, 3, |k, _| seen.push(id(&k))) > 0 {
                let slots = m.entries.len();
                churn(&mut m, &mut present, &mut next, &mut rng);
                compactions += usize::from(m.entries.len() < slots);
            }
            assert!(compactions > 0);
            let mut counts = std::collections::HashMap::new();
            for n in seen {
                *counts.entry(n).or_insert(0) += 1;
            }
            assert!(counts.values().all(|&c| c == 1));
            for n in start.iter().filter(|n| present.contains(n)) {
                assert_eq!(counts.get(n), Some(&1), "{n} stayed but was not scanned");
            }
            // Keys made during the sweep are black, as the program's are.
            let born = next;
            let mut at = 0;
            while m.sweep_weak(&mut at, 3, |n| n % 2 == 0 || n >= born) > 0 {
                churn(&mut m, &mut present, &mut next, &mut rng);
            }
            let mut left: Vec<u32> = m.iter().map(|(k, _)| id(&k)).collect();
            left.sort_unstable();
            let mut want: Vec<u32> = present
                .iter()
                .copied()
                .filter(|&n| n % 2 == 0 || n >= born)
                .collect();
            want.sort_unstable();
            assert_eq!(left, want);
            assert_eq!(m.live, left.len());
            for &n in &left {
                assert!(m.get(obj(n).0).is_some_and(|v| id(&v) == n));
            }
        }
    }

    /// Cursors over a compacting map step exactly as over a list that only ever gains tombstones.
    #[test]
    fn cursors_follow_logical_positions_through_compaction_and_clear() {
        let mut m = OrderedMap::default();
        let mut model: Vec<Option<u64>> = Vec::new();
        let mut slot = std::collections::HashMap::new();
        let mut live = Vec::new();
        let mut cursors = [(0u64, 0usize); 4];
        let mut rng = 11;
        let mut next = 0;
        for round in 0..200_000 {
            match lcg(&mut rng) % 100 {
                0..45 => {
                    let (k, v) = key(next);
                    m.set(k, v, v);
                    slot.insert(next, model.len());
                    model.push(Some(next));
                    live.push(next);
                    next += 1;
                }
                45..90 if !live.is_empty() => {
                    let gone = live.swap_remove(lcg(&mut rng) as usize % live.len());
                    assert!(m.delete(key(gone).0));
                    model[slot.remove(&gone).unwrap()] = None;
                }
                90 if round % 7 == 0 => {
                    m.clear();
                    model.iter_mut().for_each(|e| *e = None);
                    slot.clear();
                    live.clear();
                }
                _ => {
                    let (at, i) = &mut cursors[lcg(&mut rng) as usize % 4];
                    while *i < model.len() && model[*i].is_none() {
                        *i += 1;
                    }
                    let want = model.get(*i).copied().flatten();
                    if want.is_some() {
                        *i += 1;
                    }
                    let got = m.next_entry(at).map(|e| num(e.0));
                    assert_eq!(got, want.map(|n| n as f64));
                }
            }
            assert_bounded(&m);
        }
    }

    #[test]
    fn closure_and_slot_entry_sizes() {
        #[cfg(target_pointer_width = "64")]
        assert!(std::mem::size_of::<Closure>() <= 56);
        assert_eq!(std::mem::size_of::<(Slot, Slot)>(), 16);
        assert_eq!(std::mem::size_of::<Slot>(), 8);
    }

    #[test]
    fn ordered_map_and_set_tombstone_reinsert_special_keys_and_tokens() {
        let nan_key = MapKey::Num(f64::NAN.to_bits());
        let zero_key = MapKey::Num(0.0f64.to_bits());
        let tok_a = MapKey::Token(0x0000_1234_5678_9abc);
        let tok_b = MapKey::Token(crate::value::TOKEN_MASK);

        let mut map = OrderedMap::default();
        map.set(zero_key, Value::Num(-0.0), Value::Num(10.0));
        map.set(nan_key, Value::Num(f64::NAN), Value::Num(20.0));
        map.set(tok_a, Value::Token(0x0000_1234_5678_9abc), Value::Num(30.0));
        map.set(
            tok_b,
            Value::Token(crate::value::TOKEN_MASK),
            Value::Num(40.0),
        );

        // Update existing key in place preserves insertion order; -0.0 was normalized to +0.0.
        map.set(zero_key, Value::Num(0.0), Value::Num(11.0));
        assert_eq!(map.live, 4);
        assert_eq!(map.get(zero_key).map(num), Some(11.0));
        assert_eq!(map.get(nan_key).map(num), Some(20.0));
        assert_eq!(map.get(tok_a).map(num), Some(30.0));
        assert_eq!(map.get(tok_b).map(num), Some(40.0));

        // Delete middle key -> tombstone; re-insert appends at the end.
        assert!(map.delete(nan_key));
        assert!(!map.has(nan_key));
        assert!(map.get(nan_key).is_none());
        assert!(map.slots()[1].0.is_tombstone());
        map.set(nan_key, Value::Num(f64::NAN), Value::Num(21.0));
        assert_eq!(map.live, 4);
        let order: Vec<f64> = map.iter().map(|(_, v)| num(v)).collect();
        assert_eq!(order, vec![11.0, 30.0, 40.0, 21.0]);
        let first_key = map.iter().next().unwrap().0;
        assert!(matches!(first_key, Value::Num(x) if x == 0.0 && x.is_sign_positive()));

        // Same invariants for dedicated OrderedSet (8 B/entry).
        let mut set = OrderedSet::default();
        set.add(zero_key, Value::Num(-0.0));
        set.add(nan_key, Value::Num(f64::NAN));
        set.add(tok_a, Value::Token(0x0000_1234_5678_9abc));
        set.add(tok_b, Value::Token(crate::value::TOKEN_MASK));
        // Duplicate add is a no-op and preserves insertion position.
        set.add(zero_key, Value::Num(0.0));
        assert_eq!(set.live, 4);

        assert!(set.delete(nan_key));
        assert!(!set.has(nan_key));
        assert!(set.slots()[1].is_tombstone());
        set.add(nan_key, Value::Num(f64::NAN));
        assert_eq!(set.live, 4);

        let items: Vec<Value> = set.iter().collect();
        assert!(matches!(items[0], Value::Num(x) if x == 0.0 && x.is_sign_positive()));
        assert!(matches!(items[1], Value::Token(0x0000_1234_5678_9abc)));
        assert!(matches!(items[2], Value::Token(crate::value::TOKEN_MASK)));
        assert!(matches!(items[3], Value::Num(x) if x.is_nan()));
    }

    #[test]
    fn ordered_set_weak_sweep_and_cursors_survive_compaction() {
        let mut s = OrderedSet::default();
        for id in 0..200u32 {
            s.add(MapKey::Obj(id), Value::Obj(id));
        }
        let mut at = 0u64;
        // Advance cursor partway, sweep 3/4 of objects (leaving 50 live / 150 tombstones) so
        // `compact_within` genuinely compacts before resuming the cursor.
        let mut seen = Vec::new();
        for _ in 0..50 {
            if let Some(Value::Obj(id)) = s.next_entry(&mut at) {
                seen.push(id);
            }
        }
        assert_eq!(seen, (0..50u32).collect::<Vec<_>>());
        let mut sweep_at = 0u64;
        while s.sweep_weak(&mut sweep_at, 7, |id| id.is_multiple_of(4)) > 0 {}
        assert_eq!(s.live, 50);
        assert_eq!(s.slots().len(), 200);
        let compacted = s.compact_within(usize::MAX);
        assert_eq!(compacted, 200);
        assert_eq!(s.slots().len(), 50);
        assert!(s.sparse.is_some());
        while let Some(Value::Obj(id)) = s.next_entry(&mut at) {
            seen.push(id);
        }
        let mut expected: Vec<u32> = (0..50).collect();
        expected.extend((50..200u32).filter(|id| id.is_multiple_of(4)));
        assert_eq!(seen, expected);

        // Restoring from snapshot entries allocates exact Slot capacity (never retaining oversized
        // source Vec buffers via stdlib in-place collect).
        let map_entries: Vec<(u64, Value, Value)> = (0..256u64)
            .map(|i| (i, Value::Num(i as f64), Value::Num(i as f64)))
            .collect();
        let map_keys: Vec<MapKey> = (0..256u64)
            .map(|i| MapKey::Num((i as f64).to_bits()))
            .collect();
        let restored_map = OrderedMap::restore(256, map_entries, map_keys.clone()).unwrap();
        assert_eq!(restored_map.entries.capacity(), 256);

        let set_entries: Vec<(u64, Value)> =
            (0..256u64).map(|i| (i, Value::Num(i as f64))).collect();
        let restored_set = OrderedSet::restore(256, set_entries, map_keys).unwrap();
        assert_eq!(restored_set.entries.capacity(), 256);
    }

    #[test]
    fn obj_and_props_packed_sizes() {
        assert_eq!(std::mem::size_of::<Props>(), 16);
        assert_eq!(std::mem::size_of::<Kind>(), 32);
        assert_eq!(std::mem::size_of::<AccessorSlots>(), 16);
        assert!(std::mem::size_of::<PromiseState>() <= 16);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(std::mem::size_of::<Obj>(), 64);
            assert!(std::mem::size_of::<PromiseData>() <= 32);
        }

        // `Id(0)` is a valid prototype id and must round-trip cleanly alongside `None`.
        let mut o = Obj::new(Some(0), Kind::Ordinary);
        assert_eq!(o.proto(), Some(0));
        o.set_proto(None);
        assert_eq!(o.proto(), None);
        o.set_proto(Some(42));
        assert_eq!(o.proto(), Some(42));
    }

    #[test]
    fn props_transitions_inline1_shaped_dict_delete_reinsert_and_flags() {
        let mut shapes = crate::shape::ShapeTable::default();
        let mut p = Props::default();
        assert!(matches!(p, Props::Empty));
        assert!(p.is_empty());
        assert_eq!(p.len(&shapes), 0);

        // Empty -> Inline1 (0 B heap)
        p.define_field(10, Value::Num(1.0), &mut shapes);
        assert!(matches!(p, Props::Inline1 { .. }));
        assert_eq!(p.len(&shapes), 1);
        assert_eq!(p.get(10, &shapes).map(num), Some(1.0));
        assert_eq!(p.heap_bytes(&mut std::collections::HashSet::new()), 0);

        // Inline1 delete returns to Empty (0 B heap)
        assert!(p.remove(10, &shapes));
        assert!(matches!(p, Props::Empty));
        assert!(!p.remove(10, &shapes));

        // Empty -> Inline1 -> Shaped2 -> Shaped4 -> Shaped8 -> Shaped16 -> Shaped32 -> Shaped64
        for i in 0..40u32 {
            p.define_field(100 + i, Value::Num(i as f64), &mut shapes);
            assert_eq!(p.len(&shapes), (i + 1) as usize);
            match i {
                0 => assert!(matches!(p, Props::Inline1 { .. })),
                1 => assert!(matches!(p, Props::Shaped2 { .. })),
                2..=3 => assert!(matches!(p, Props::Shaped4 { .. })),
                4..=7 => assert!(matches!(p, Props::Shaped8 { .. })),
                8..=15 => assert!(matches!(p, Props::Shaped16 { .. })),
                16..=31 => assert!(matches!(p, Props::Shaped32 { .. })),
                _ => assert!(matches!(p, Props::Shaped64 { .. })),
            }
        }

        // Second object with identical key sequence shares the exact same ShapeId.
        let mut p2 = Props::default();
        for i in 0..40u32 {
            p2.define_field(100 + i, Value::Num((i * 10) as f64), &mut shapes);
        }
        match (&p, &p2) {
            (Props::Shaped64 { shape: s1, .. }, Props::Shaped64 { shape: s2, .. }) => {
                assert_eq!(s1, s2);
            }
            _ => panic!("expected both objects to be Shaped64"),
        }

        // Deleting a non-existent key keeps Shaped intact.
        assert!(!p.remove(9999, &shapes));
        assert!(matches!(p, Props::Shaped64 { .. }));

        // Deleting an existing key demotes Shaped -> Dict and preserves insertion order.
        assert!(p.remove(105, &shapes));
        assert!(matches!(p, Props::Dict(_)));
        assert_eq!(p.len(&shapes), 39);
        assert!(p.get(105, &shapes).is_none());
        // Re-inserting appends at the end.
        p.define_field(105, Value::Num(555.0), &mut shapes);
        let keys: Vec<u32> = p.iter(&shapes).map(|prop| prop.key).collect();
        let mut expected: Vec<u32> = (100..140).filter(|&k| k != 105).collect();
        expected.push(105);
        assert_eq!(keys, expected);
        assert_eq!(p.get(105, &shapes).map(num), Some(555.0));

        // Changing flags on a Shaped object demotes cleanly to Dict.
        let mut p3 = Props::default();
        p3.define_field(1, Value::Num(10.0), &mut shapes);
        p3.define_field(2, Value::Num(20.0), &mut shapes);
        assert!(matches!(p3, Props::Shaped2 { .. }));
        p3.define_with_flags(1, Value::Num(11.0), FIXED, &mut shapes);
        assert!(matches!(p3, Props::Dict(_)));
        let prop1 = p3.prop(1, &shapes).unwrap();
        assert_eq!(num(prop1.value()), 11.0);
        assert_eq!(prop1.flags, FIXED);

        // Adding an ACCESSOR property on a Shaped object demotes cleanly to Dict.
        let mut p4 = Props::default();
        p4.define_field(1, Value::Num(1.0), &mut shapes);
        p4.define_field(2, Value::Num(2.0), &mut shapes);
        assert!(matches!(p4, Props::Shaped2 { .. }));
        p4.push_new(3, Value::Obj(7), ACCESSOR | ENUMERABLE, &mut shapes);
        assert!(matches!(p4, Props::Dict(_)));
        assert_eq!(p4.prop(3, &shapes).unwrap().flags, ACCESSOR | ENUMERABLE);
    }

    #[test]
    fn shape_table_caps_fall_back_cleanly_to_dict() {
        let mut shapes = crate::shape::ShapeTable::default();

        // Exceeding MAX_SHAPE_LEN falls back to Dict without losing any property.
        let mut wide = Props::default();
        for i in 0..(crate::shape::MAX_SHAPE_LEN as u32 + 10) {
            wide.define_field(i + 1, Value::Num(i as f64), &mut shapes);
        }
        assert!(matches!(wide, Props::Dict(_)));
        assert_eq!(wide.len(&shapes), crate::shape::MAX_SHAPE_LEN + 10);
        for i in 0..(crate::shape::MAX_SHAPE_LEN as u32 + 10) {
            assert_eq!(wide.get(i + 1, &shapes).map(num), Some(i as f64));
        }

        // Exceeding MAX_TRANSITIONS on a non-root shape falls back cleanly to Dict.
        let mut shapes2 = crate::shape::ShapeTable::default();
        let mut fell_back = 0usize;
        for i in 0..(crate::shape::MAX_TRANSITIONS as u32 + 5) {
            let mut o = Props::default();
            o.define_field(1, Value::Num(0.0), &mut shapes2);
            o.define_field(100 + i, Value::Num(i as f64), &mut shapes2);
            assert_eq!(o.get(100 + i, &shapes2).map(num), Some(i as f64));
            if matches!(o, Props::Dict(_)) {
                fell_back += 1;
            }
        }
        assert_eq!(fell_back, 5);

        // Exceeding MAX_ROOT_TRANSITIONS falls back cleanly and bounds ShapeTable::len().
        let mut shapes3 = crate::shape::ShapeTable::default();
        for i in 0..(crate::shape::MAX_ROOT_TRANSITIONS as u32 + 20) {
            let mut o = Props::default();
            o.define_field(10_000 + i, Value::Num(1.0), &mut shapes3);
            o.define_field(20_000 + i, Value::Num(2.0), &mut shapes3);
            assert_eq!(o.len(&shapes3), 2);
            assert_eq!(o.get(20_000 + i, &shapes3).map(num), Some(2.0));
        }
        assert!(shapes3.count() <= crate::shape::MAX_SHAPES);
        assert_eq!(shapes3.heap_bytes(), shapes3.recompute_heap_bytes());

        // Exceeding MAX_SHAPE_BYTES with deep indexed shapes bounds table bytes and falls back to Dict.
        let mut shapes4 = crate::shape::ShapeTable::default();
        let mut hit_byte_cap = false;
        'outer: for root in 0..300u32 {
            for branch in 0..16u32 {
                let mut o = Props::default();
                o.define_field(100_000 + root, Value::Num(0.0), &mut shapes4);
                for slot in 0..40u32 {
                    o.define_field(
                        200_000 + branch * 64 + slot,
                        Value::Num(slot as f64),
                        &mut shapes4,
                    );
                }
                assert_eq!(o.len(&shapes4), 41);
                if matches!(o, Props::Dict(_)) {
                    hit_byte_cap = true;
                    break 'outer;
                }
            }
        }
        assert!(
            hit_byte_cap,
            "expected deep-shape stress to hit MAX_SHAPE_BYTES and fall back to Dict"
        );
        assert!(
            shapes4.heap_bytes() <= crate::shape::MAX_SHAPE_BYTES + 16 * 1024,
            "ShapeTable bytes must stay bounded near MAX_SHAPE_BYTES, got {}",
            shapes4.heap_bytes()
        );
        assert_eq!(shapes4.heap_bytes(), shapes4.recompute_heap_bytes());

        // Duplicate keys in Props::from_items (e.g. malformed snapshot) never duplicate Shape slots.
        let mut shapes5 = crate::shape::ShapeTable::default();
        let dup = Props::from_items(
            vec![
                Prop::new(1, Value::Num(10.0), DEFAULT_FLAGS),
                Prop::new(2, Value::Num(20.0), DEFAULT_FLAGS),
                Prop::new(1, Value::Num(99.0), DEFAULT_FLAGS),
            ],
            &mut shapes5,
        );
        assert_eq!(dup.len(&shapes5), 2);
        assert_eq!(dup.get(1, &shapes5).map(num), Some(99.0));
        assert_eq!(dup.get(2, &shapes5).map(num), Some(20.0));
    }
}
