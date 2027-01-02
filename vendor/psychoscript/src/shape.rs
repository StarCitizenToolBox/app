//! Hidden-class (`Shape`) table for compact, O(1)-indexed JS object properties.
//!
//! Each `Shape` describes an immutable insertion-ordered sequence of `(Atom, flags)` slots for plain
//! data properties (`flags & (ACCESSOR | PENDING_STACK) == 0`, value != `Slot::UNINIT`). Objects
//! sharing the same shape store only `8 B` [`Slot`](crate::value::Slot) values in `Props::Shaped*`
//! while sharing key/flag metadata and any hash index once in `Vm::shapes`.
//!
//! Transitions, total shape count, and total native byte footprint are strictly bounded
//! ([`MAX_SHAPES`], [`MAX_SHAPE_LEN`], [`MAX_TRANSITIONS`], [`MAX_ROOT_TRANSITIONS`],
//! [`MAX_SHAPE_BYTES`]) so polymorphic or adversarial dynamic-key workloads fall back cleanly to
//! `Props::Dict` with bounded `ShapeTable` memory. Dead shapes are reclaimed on GC / idle trims
//! (`Vm::reclaim_dead_shapes`) so long-lived sessions never stay permanently saturated.
//!
//! ## Atom-Reuse Soundness Invariant
//!
//! `ShapeTable` intentionally does **not** root its `Atom`s during GC so dynamic keys on dead
//! objects are still collected. This remains sound when `Strings` frees and reuses dead `Atom` IDs:
//!
//! 1. Every live `Props::Shaped*` object traces every `Atom` in `Shape::keys` (directly via
//!    `reach::bulk_of` during marking and via `Ref::Shape` in `Heap::barrier` -> `Marker::mark`),
//!    so no `Atom` referenced by any live object's `Shape` can be freed.
//! 2. `Shape` descriptors store only `Atom` integer IDs (never string payloads), and live `Atom`s
//!    are bijective with live interned strings. A shape is only entered from `ShapeId::EMPTY` via
//!    transitions on currently-live `Atom`s, so any live object reaching a shape sees exclusively
//!    those live `Atom`s in exact insertion order with a matching `index`.
//! 3. Dead shapes whose `Atom`s were freed are unreachable from any live object until those exact
//!    `Atom` IDs are re-assigned to new live strings and traversed again from `ShapeId::EMPTY` (or
//!    until `reclaim_dead_shapes` frees them).

use rustc_hash::FxHashMap;

use crate::object::{Atom, DEFAULT_FLAGS, ENUMERABLE, FIXED, WRITABLE};

/// Maximum number of properties stored in a single hidden class before falling back to `Dict`.
pub const MAX_SHAPE_LEN: usize = 64;

/// Maximum number of live non-empty shapes allocated per VM before falling back to `Dict`.
pub const MAX_SHAPES: usize = 4096;

/// Maximum native heap bytes owned by a VM's [`ShapeTable`] before falling back to `Dict`.
/// Prevents adversarial dynamic-key scripts under tight `Limits::max_heap_bytes` from amplifying
/// unbilled shape-table memory with deep shapes + hash indices.
pub const MAX_SHAPE_BYTES: usize = 512 * 1024;

/// Maximum outgoing transition edges on a non-root shape before falling back to `Dict`.
pub const MAX_TRANSITIONS: usize = 32;

/// Maximum outgoing transition edges from the empty root shape (`ShapeId::EMPTY`) before falling
/// back to `Dict`. Higher than `MAX_TRANSITIONS` so programs with many distinct object-literal
/// shapes all get shapes, while dynamic first-key loops remain strictly bounded.
pub const MAX_ROOT_TRANSITIONS: usize = 512;

/// Slot count above which a shape builds an `FxHashMap<Atom, u16>` shared by all instances.
const SHAPE_INDEX_THRESHOLD: usize = 12;

/// Bits reserved for `Atom` in [`ShapeSlot`] (`key < (1 << 29)`).
const SLOT_KEY_BITS: u32 = 29;
const SLOT_KEY_MASK: u32 = (1 << SLOT_KEY_BITS) - 1;
/// Property flags representable inside a hidden class (`ENUMERABLE | WRITABLE | FIXED`).
const SLOT_FLAGS_MASK: u8 = ENUMERABLE | WRITABLE | FIXED;

const _: () = assert!(SLOT_FLAGS_MASK <= 0x7);
const _: () = assert!(MAX_SHAPE_LEN.is_multiple_of(2));

/// Packed 4-byte `(key: Atom, flags: u8)` descriptor for hidden-class slots and transition edges.
///
/// Packs `key < (1 << 29)` in bits `0..29` and `(ENUMERABLE | WRITABLE | FIXED)` in bits `29..32`.
/// Keys or flags outside this domain return `None` from [`ShapeSlot::new`] and fall back to
/// `Props::Dict`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ShapeSlot(u32);

const _: () = assert!(std::mem::size_of::<ShapeSlot>() == 4);
const _: () = assert!(std::mem::size_of::<(ShapeSlot, ShapeId)>() == 8);
const _: () = assert!(std::mem::size_of::<(Atom, ())>() == 4);

impl ShapeSlot {
    #[inline(always)]
    pub const fn new(key: Atom, flags: u8) -> Option<Self> {
        if key > SLOT_KEY_MASK || flags & !SLOT_FLAGS_MASK != 0 {
            return None;
        }
        Some(ShapeSlot(key | ((flags as u32) << SLOT_KEY_BITS)))
    }

    #[cfg(test)]
    #[inline(always)]
    pub const fn key(self) -> Atom {
        self.0 & SLOT_KEY_MASK
    }

    #[cfg(test)]
    #[inline(always)]
    pub const fn flags(self) -> u8 {
        (self.0 >> SLOT_KEY_BITS) as u8
    }
}

/// Compact 4-bit-per-slot flag storage (`32 B` for all `MAX_SHAPE_LEN = 64` slots), allocated
/// lazily only on shapes that contain at least one slot with `flags != DEFAULT_FLAGS`.
struct ShapeFlags([u8; MAX_SHAPE_LEN / 2]);

impl ShapeFlags {
    #[inline]
    fn new_default() -> Self {
        let pair = (DEFAULT_FLAGS << 4) | DEFAULT_FLAGS;
        Self([pair; MAX_SHAPE_LEN / 2])
    }

    #[inline(always)]
    fn get(&self, idx: usize) -> u8 {
        (self.0[idx >> 1] >> ((idx & 1) << 2)) & 0x0F
    }

    #[inline(always)]
    fn set(&mut self, idx: usize, flags: u8) {
        let shift = (idx & 1) << 2;
        let byte = &mut self.0[idx >> 1];
        *byte = (*byte & !(0x0F << shift)) | ((flags & 0x0F) << shift);
    }
}

/// Opaque identifier of a hidden class in a VM's [`ShapeTable`].
/// `ShapeId(0)` is always the empty root shape (`len == 0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ShapeId(pub u32);

impl ShapeId {
    pub const EMPTY: ShapeId = ShapeId(0);

    #[inline(always)]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// One immutable hidden-class descriptor inside a [`ShapeTable`].
pub struct Shape {
    /// Ordered property keys stored as `4 B/slot` `(Atom, ())` (`-50%` vs `(Atom, u8)`),
    /// keeping `ShapeTable::slots` directly iterable as `&(atom, _)` by GC marking.
    pub keys: Box<[(Atom, ())]>,
    /// Optional per-slot property flags (`None` when every slot has `DEFAULT_FLAGS` -> `0 B` heap).
    flags: Option<Box<ShapeFlags>>,
    /// Parent shape (`ShapeId::EMPTY` for 1-slot shapes), walked during dead-shape reclamation.
    pub parent: ShapeId,
    /// Hash lookup index built once `keys.len() > SHAPE_INDEX_THRESHOLD`, shared across all
    /// instances of this shape.
    pub index: Option<Box<FxHashMap<Atom, u16>>>,
    /// Outgoing transition edges `(ShapeSlot, child_shape)` (`8 B/edge`, `-33%` vs
    /// `(Atom, u8, ShapeId)`, capped at [`MAX_TRANSITIONS`]).
    pub transitions: Vec<(ShapeSlot, ShapeId)>,
}

impl Shape {
    #[inline]
    fn dead() -> Self {
        Self {
            keys: Box::default(),
            flags: None,
            parent: ShapeId::EMPTY,
            index: None,
            transitions: Vec::new(),
        }
    }

    #[inline(always)]
    pub fn is_dead(&self) -> bool {
        self.keys.is_empty()
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    #[inline(always)]
    pub fn key_at(&self, idx: usize) -> Option<Atom> {
        self.keys.get(idx).map(|&(k, ())| k)
    }

    #[inline(always)]
    pub fn flags_at(&self, idx: usize) -> u8 {
        match self.flags.as_deref() {
            None => DEFAULT_FLAGS,
            Some(f) => f.get(idx),
        }
    }

    #[inline(always)]
    pub fn slot_at(&self, idx: usize) -> Option<(Atom, u8)> {
        self.keys.get(idx).map(|&(k, ())| (k, self.flags_at(idx)))
    }

    #[inline]
    pub fn find(&self, key: Atom) -> Option<usize> {
        if let Some(idx) = &self.index {
            return idx.get(&key).map(|&i| i as usize);
        }
        self.keys.iter().position(|&(k, ())| k == key)
    }
}

/// Per-VM hidden-class table.
///
/// `ShapeId::EMPTY` (`0`) is implicit so a fresh VM allocates zero shape heap bytes until a
/// shaped object is created. Non-empty shape `ShapeId(k)` (`k >= 1`) lives at `shapes[k - 1]`.
#[derive(Default)]
pub struct ShapeTable {
    shapes: Vec<Shape>,
    /// Reclaimed dead shape slots available for reuse by [`ShapeTable::transition`].
    free: Vec<ShapeId>,
    root_transitions: FxHashMap<ShapeSlot, ShapeId>,
    /// Cached `ShapeId` for `{ value, done }` iterator results (`Vm::iter_result`).
    iter_result: Option<ShapeId>,
    /// O(1)-tracked approximate native heap bytes owned by this table (bounded by
    /// [`MAX_SHAPE_BYTES`]).
    bytes: usize,
    /// Monotonic `vm.gc_cycles()` watermark of the last `reclaim_dead_shapes()` pass.
    last_reclaim_gc_cycles: u64,
    /// Set whenever a shape-table cap (`MAX_SHAPES`, `MAX_ROOT_TRANSITIONS`, `MAX_TRANSITIONS`,
    /// or `MAX_SHAPE_BYTES`) rejects a transition; cleared on `sweep_dead`.
    had_transition_cap_miss: bool,
}

#[inline]
fn add_vec_growth<T>(bytes: &mut usize, old_cap: usize, new_cap: usize) {
    if new_cap > old_cap {
        *bytes = bytes.saturating_add((new_cap - old_cap).saturating_mul(std::mem::size_of::<T>()));
    }
}

#[inline]
fn add_map_growth<T>(bytes: &mut usize, old_cap: usize, new_cap: usize) {
    if new_cap > old_cap {
        let old_b = crate::mem_stats::hash_table_bytes::<T>(old_cap);
        let new_b = crate::mem_stats::hash_table_bytes::<T>(new_cap);
        *bytes = bytes.saturating_add(new_b.saturating_sub(old_b));
    }
}

impl ShapeTable {
    /// Number of live non-empty shapes currently allocated.
    #[inline(always)]
    pub fn live_count(&self) -> usize {
        self.shapes.len().saturating_sub(self.free.len())
    }

    /// Number of live non-empty shapes currently allocated (test alias).
    #[cfg(test)]
    pub fn count(&self) -> usize {
        self.live_count()
    }

    /// Total shape-slot array length (including any reclaimed free holes).
    #[inline(always)]
    pub(crate) fn slot_count(&self) -> usize {
        self.shapes.len()
    }

    /// Whether the shape table has no allocated shapes or edges.
    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        self.shapes.is_empty() && self.root_transitions.is_empty()
    }

    /// Whether any table cap has passed 75% occupancy.
    #[inline]
    pub(crate) fn needs_reclaim(&self) -> bool {
        self.live_count() > (MAX_SHAPES * 3) / 4
            || self.root_transitions.len() > (MAX_ROOT_TRANSITIONS * 3) / 4
            || self.bytes > (MAX_SHAPE_BYTES * 3) / 4
    }

    /// Whether `LiveSession::enter` exit should automatically run `reclaim_dead_shapes`: requires
    /// both GC progress since the last reclamation (`gc_cycles != last_reclaim_gc_cycles`, so
    /// sessions with >75% legitimately live shapes never rescan on read-only exits) and either a
    /// 75% cap threshold or a recorded transition cap miss (including per-shape `MAX_TRANSITIONS`).
    #[inline]
    pub(crate) fn should_reclaim_on_exit(&self, gc_cycles: u64) -> bool {
        gc_cycles != self.last_reclaim_gc_cycles
            && (self.needs_reclaim() || self.had_transition_cap_miss)
    }

    /// Descriptor for a non-empty `ShapeId` (`id.0 != 0`).
    #[inline(always)]
    pub fn get(&self, id: ShapeId) -> &Shape {
        &self.shapes[id.0 as usize - 1]
    }

    /// Parent shape of `id` (`ShapeId::EMPTY` for root or 1-slot shapes).
    #[inline(always)]
    pub(crate) fn parent_of(&self, id: ShapeId) -> ShapeId {
        if id.0 == 0 {
            ShapeId::EMPTY
        } else {
            self.shapes[id.0 as usize - 1].parent
        }
    }

    /// Number of property slots described by `id` (`0` for `ShapeId::EMPTY`).
    #[inline(always)]
    pub fn len_of(&self, id: ShapeId) -> usize {
        if id.0 == 0 {
            0
        } else {
            self.shapes[id.0 as usize - 1].keys.len()
        }
    }

    /// Ordered key slice for `id` (empty for `ShapeId::EMPTY`), stored at `4 B/slot`.
    #[inline(always)]
    pub fn slots(&self, id: ShapeId) -> &[(Atom, ())] {
        if id.0 == 0 {
            &[]
        } else {
            &self.shapes[id.0 as usize - 1].keys
        }
    }

    /// Slot index of `key` in `id`, if present.
    #[inline]
    pub fn find(&self, id: ShapeId, key: Atom) -> Option<usize> {
        if id.0 == 0 {
            None
        } else {
            self.shapes[id.0 as usize - 1].find(key)
        }
    }

    /// `(key, flags)` metadata for slot `idx` of `id`, if in bounds.
    #[inline(always)]
    pub fn slot(&self, id: ShapeId, idx: usize) -> Option<(Atom, u8)> {
        if id.0 == 0 {
            None
        } else {
            self.shapes[id.0 as usize - 1].slot_at(idx)
        }
    }

    /// Looks up an existing `(key, DEFAULT_FLAGS)` transition from `from` without allocating.
    ///
    /// Because transition edges are only ever created for keys absent from `from`, a hit proves
    /// `key` is absent in O(1) and yields `(cur_len, child)`.
    #[inline(always)]
    pub fn peek_default_transition(&self, from: ShapeId, key: Atom) -> Option<(usize, ShapeId)> {
        let edge = ShapeSlot::new(key, DEFAULT_FLAGS)?;
        if from.0 == 0 {
            return self.root_transitions.get(&edge).map(|&child| (0, child));
        }
        let parent = &self.shapes[from.0 as usize - 1];
        for &(te, child) in &parent.transitions {
            if te == edge {
                return Some((parent.keys.len(), child));
            }
        }
        None
    }

    /// Conservative lower-bound marginal bytes needed to add a new shape with `new_len` slots.
    #[inline]
    fn estimate_new_shape_bytes(&self, new_len: usize, needs_flags: bool) -> usize {
        let slots_bytes = new_len.saturating_mul(std::mem::size_of::<(Atom, ())>());
        let flags_bytes = if needs_flags {
            std::mem::size_of::<ShapeFlags>()
        } else {
            0
        };
        let index_bytes = if new_len > SHAPE_INDEX_THRESHOLD {
            std::mem::size_of::<FxHashMap<Atom, u16>>()
                .saturating_add(crate::mem_stats::hash_table_bytes::<(Atom, u16)>(new_len))
        } else {
            0
        };
        let shapes_vec_growth =
            if self.free.is_empty() && self.shapes.len() == self.shapes.capacity() {
                self.shapes
                    .capacity()
                    .max(4)
                    .saturating_mul(std::mem::size_of::<Shape>())
            } else {
                0
            };
        slots_bytes
            .saturating_add(flags_bytes)
            .saturating_add(index_bytes)
            .saturating_add(shapes_vec_growth)
    }

    #[inline]
    fn alloc_shape(&mut self, shape: Shape, extra_bytes: usize) -> ShapeId {
        if let Some(id) = self.free.pop() {
            debug_assert!(self.shapes[id.0 as usize - 1].is_dead());
            self.shapes[id.0 as usize - 1] = shape;
            self.bytes = self.bytes.saturating_add(extra_bytes);
            id
        } else {
            let new_id = ShapeId((self.shapes.len() + 1) as u32);
            let old_cap = self.shapes.capacity();
            self.shapes.push(shape);
            add_vec_growth::<Shape>(&mut self.bytes, old_cap, self.shapes.capacity());
            self.bytes = self.bytes.saturating_add(extra_bytes);
            new_id
        }
    }

    /// Transitions from `from` by appending a new plain data property `(key, flags)`.
    /// Returns `None` if `key`/`flags` cannot pack into [`ShapeSlot`] or if any cap is hit.
    pub fn transition(&mut self, from: ShapeId, key: Atom, flags: u8) -> Option<ShapeId> {
        let edge = ShapeSlot::new(key, flags)?;
        if from.0 == 0 {
            if let Some(&child) = self.root_transitions.get(&edge) {
                return Some(child);
            }
            if self.live_count() >= MAX_SHAPES
                || self.root_transitions.len() >= MAX_ROOT_TRANSITIONS
            {
                self.had_transition_cap_miss = true;
                return None;
            }
            let needs_flags = flags != DEFAULT_FLAGS;
            let est = self.estimate_new_shape_bytes(1, needs_flags);
            if self.bytes.saturating_add(est) > MAX_SHAPE_BYTES {
                self.had_transition_cap_miss = true;
                return None;
            }
            let shape_flags = if needs_flags {
                let mut f = Box::new(ShapeFlags::new_default());
                f.set(0, flags);
                Some(f)
            } else {
                None
            };
            let extra_bytes = std::mem::size_of::<(Atom, ())>().saturating_add(if needs_flags {
                std::mem::size_of::<ShapeFlags>()
            } else {
                0
            });
            let new_id = self.alloc_shape(
                Shape {
                    keys: Box::new([(key, ())]),
                    flags: shape_flags,
                    parent: ShapeId::EMPTY,
                    index: None,
                    transitions: Vec::new(),
                },
                extra_bytes,
            );

            let old_root_cap = self.root_transitions.capacity();
            self.root_transitions.insert(edge, new_id);
            add_map_growth::<(ShapeSlot, ShapeId)>(
                &mut self.bytes,
                old_root_cap,
                self.root_transitions.capacity(),
            );
            return Some(new_id);
        }

        let parent_idx = from.0 as usize - 1;
        let (new_len, parent_has_flags) = {
            let parent = &self.shapes[parent_idx];
            for &(te, child) in &parent.transitions {
                if te == edge {
                    return Some(child);
                }
            }
            if parent.keys.len() >= MAX_SHAPE_LEN {
                return None;
            }
            if parent.transitions.len() >= MAX_TRANSITIONS || self.live_count() >= MAX_SHAPES {
                self.had_transition_cap_miss = true;
                return None;
            }
            (parent.keys.len() + 1, parent.flags.is_some())
        };

        let needs_flags = parent_has_flags || flags != DEFAULT_FLAGS;
        let est = self.estimate_new_shape_bytes(new_len, needs_flags);
        if self.bytes.saturating_add(est) > MAX_SHAPE_BYTES {
            self.had_transition_cap_miss = true;
            return None;
        }

        let mut keys = Vec::with_capacity(new_len);
        keys.extend_from_slice(&self.shapes[parent_idx].keys);
        keys.push((key, ()));

        let shape_flags = if needs_flags {
            let mut f = match self.shapes[parent_idx].flags.as_deref() {
                Some(pf) => Box::new(ShapeFlags(pf.0)),
                None => Box::new(ShapeFlags::new_default()),
            };
            f.set(new_len - 1, flags);
            Some(f)
        } else {
            None
        };

        let index = if keys.len() > SHAPE_INDEX_THRESHOLD {
            let map: FxHashMap<Atom, u16> = keys
                .iter()
                .enumerate()
                .map(|(i, &(k, ()))| (k, i as u16))
                .collect();
            Some(Box::new(map))
        } else {
            None
        };
        let slots_bytes = keys.len().saturating_mul(std::mem::size_of::<(Atom, ())>());
        let flags_bytes = if shape_flags.is_some() {
            std::mem::size_of::<ShapeFlags>()
        } else {
            0
        };
        let index_bytes = index.as_ref().map_or(0, |idx| {
            std::mem::size_of::<FxHashMap<Atom, u16>>().saturating_add(
                crate::mem_stats::hash_table_bytes::<(Atom, u16)>(idx.capacity()),
            )
        });

        let new_id = self.alloc_shape(
            Shape {
                keys: keys.into_boxed_slice(),
                flags: shape_flags,
                parent: from,
                index,
                transitions: Vec::new(),
            },
            slots_bytes
                .saturating_add(flags_bytes)
                .saturating_add(index_bytes),
        );

        let old_trans_cap = self.shapes[parent_idx].transitions.capacity();
        self.shapes[parent_idx].transitions.push((edge, new_id));
        let new_trans_cap = self.shapes[parent_idx].transitions.capacity();
        add_vec_growth::<(ShapeSlot, ShapeId)>(&mut self.bytes, old_trans_cap, new_trans_cap);
        Some(new_id)
    }

    /// Sweeps dead shapes (those with `live[id.0 - 1] == false`), pruning dead transition edges,
    /// freeing dead shape allocations, reclaiming slots into `free` (or truncating the tail),
    /// shrinking oversized tables, and recomputing `self.bytes`.
    pub(crate) fn sweep_dead(&mut self, live: &[bool], gc_cycles: u64) {
        debug_assert_eq!(live.len(), self.shapes.len());
        self.last_reclaim_gc_cycles = gc_cycles;
        self.had_transition_cap_miss = false;
        if let Some(id) = self.iter_result
            && (id.is_empty() || !live.get(id.0 as usize - 1).copied().unwrap_or(false))
        {
            self.iter_result = None;
        }
        self.root_transitions
            .retain(|_, child| !child.is_empty() && live[child.0 as usize - 1]);
        if self.root_transitions.capacity() > self.root_transitions.len().saturating_mul(2).max(16)
        {
            self.root_transitions.shrink_to_fit();
        }
        for (idx, shape) in self.shapes.iter_mut().enumerate() {
            if live[idx] {
                shape
                    .transitions
                    .retain(|&(_, child)| !child.is_empty() && live[child.0 as usize - 1]);
                if shape.transitions.capacity() > shape.transitions.len().saturating_mul(2).max(4) {
                    shape.transitions.shrink_to_fit();
                }
            } else if !shape.is_dead() {
                *shape = Shape::dead();
            }
        }
        while self.shapes.last().is_some_and(Shape::is_dead) {
            self.shapes.pop();
        }
        self.free.clear();
        for (idx, shape) in self.shapes.iter().enumerate() {
            if shape.is_dead() {
                self.free.push(ShapeId((idx + 1) as u32));
            }
        }
        if self.shapes.is_empty() {
            self.shapes = Vec::new();
            self.free = Vec::new();
            self.root_transitions = FxHashMap::default();
        } else {
            if self.shapes.capacity() > self.shapes.len().saturating_mul(2).max(16) {
                self.shapes.shrink_to_fit();
            }
            if self.free.capacity() > self.free.len().saturating_mul(2).max(16) {
                self.free.shrink_to_fit();
            }
        }
        self.bytes = self.compute_heap_bytes();
    }

    /// Cached 2-slot shape for `{ value, done }` iterator result objects.
    #[inline]
    pub fn iter_result_shape(&mut self, value_key: Atom, done_key: Atom) -> Option<ShapeId> {
        if let Some(id) = self.iter_result {
            return Some(id);
        }
        let s1 = self.transition(ShapeId::EMPTY, value_key, DEFAULT_FLAGS)?;
        let s2 = self.transition(s1, done_key, DEFAULT_FLAGS)?;
        self.iter_result = Some(s2);
        Some(s2)
    }

    /// Approximate heap bytes backing this shape table (O(1), for `mem_stats`).
    #[inline(always)]
    pub(crate) fn heap_bytes(&self) -> usize {
        self.bytes
    }

    /// Exact recomputation of `heap_bytes` by walking all shapes and tables.
    pub(crate) fn compute_heap_bytes(&self) -> usize {
        let mut bytes = crate::mem_stats::vec_bytes(&self.shapes)
            .saturating_add(crate::mem_stats::vec_bytes(&self.free))
            .saturating_add(crate::mem_stats::hash_table_bytes::<(ShapeSlot, ShapeId)>(
                self.root_transitions.capacity(),
            ));
        for s in &self.shapes {
            bytes = bytes
                .saturating_add(
                    s.keys
                        .len()
                        .saturating_mul(std::mem::size_of::<(Atom, ())>()),
                )
                .saturating_add(crate::mem_stats::vec_bytes(&s.transitions));
            if s.flags.is_some() {
                bytes = bytes.saturating_add(std::mem::size_of::<ShapeFlags>());
            }
            if let Some(idx) = &s.index {
                bytes = bytes
                    .saturating_add(std::mem::size_of::<FxHashMap<Atom, u16>>())
                    .saturating_add(crate::mem_stats::hash_table_bytes::<(Atom, u16)>(
                        idx.capacity(),
                    ));
            }
        }
        bytes
    }

    /// Recomputes `heap_bytes` by walking all shapes (test-only invariant verification).
    #[cfg(test)]
    pub(crate) fn recompute_heap_bytes(&self) -> usize {
        self.compute_heap_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::{ACCESSOR, PENDING_STACK};

    #[test]
    fn shape_slot_packing_and_bounds() {
        assert_eq!(std::mem::size_of::<ShapeSlot>(), 4);
        assert_eq!(std::mem::size_of::<(ShapeSlot, ShapeId)>(), 8);

        for flags in [
            0,
            ENUMERABLE,
            WRITABLE,
            DEFAULT_FLAGS,
            FIXED,
            SLOT_FLAGS_MASK,
        ] {
            for key in [0, 1, 42, SLOT_KEY_MASK] {
                let packed = ShapeSlot::new(key, flags).expect("valid ShapeSlot");
                assert_eq!(packed.key(), key);
                assert_eq!(packed.flags(), flags);
            }
        }
        assert!(ShapeSlot::new(SLOT_KEY_MASK + 1, DEFAULT_FLAGS).is_none());
        assert!(ShapeSlot::new(u32::MAX, DEFAULT_FLAGS).is_none());
        assert!(ShapeSlot::new(1, ACCESSOR).is_none());
        assert!(ShapeSlot::new(1, PENDING_STACK).is_none());
    }

    #[test]
    fn shape_table_reclaim_frees_saturated_shapes_and_reuses_slots() {
        let mut table = ShapeTable::default();
        // Saturate root_transitions with ephemeral shapes.
        let mut kept = ShapeId::EMPTY;
        for i in 0..(MAX_ROOT_TRANSITIONS as u32 + 10) {
            if let Some(s1) = table.transition(ShapeId::EMPTY, 1000 + i, DEFAULT_FLAGS)
                && let Some(s2) = table.transition(s1, 2000 + i, FIXED)
                && i == 5
            {
                kept = s2;
            }
        }
        assert!(!kept.is_empty());
        assert!(table.needs_reclaim());
        assert_eq!(table.heap_bytes(), table.recompute_heap_bytes());
        // Root cap is saturated before reclamation.
        assert!(
            table
                .transition(ShapeId::EMPTY, 999_999, DEFAULT_FLAGS)
                .is_none()
        );

        // Keep only `kept` and its parent alive.
        let mut live = vec![false; table.slot_count()];
        let mut cur = kept;
        while !cur.is_empty() {
            live[cur.0 as usize - 1] = true;
            cur = table.parent_of(cur);
        }
        // Automatic enter-exit reclamation requires GC cycle progress since the last sweep.
        assert!(!table.should_reclaim_on_exit(0));
        assert!(table.should_reclaim_on_exit(1));

        table.sweep_dead(&live, 1);
        assert_eq!(table.live_count(), 2);
        assert_eq!(table.slot(kept, 0), Some((1005, DEFAULT_FLAGS)));
        assert_eq!(table.slot(kept, 1), Some((2005, FIXED)));
        assert_eq!(table.heap_bytes(), table.recompute_heap_bytes());
        assert!(!table.needs_reclaim());
        assert!(!table.should_reclaim_on_exit(1));
        assert!(!table.should_reclaim_on_exit(2));

        // New root transitions succeed again and reuse reclaimed slots.
        let fresh = table
            .transition(ShapeId::EMPTY, 999_999, DEFAULT_FLAGS)
            .expect("reclaimed root transition cap");
        assert_eq!(table.slot(fresh, 0), Some((999_999, DEFAULT_FLAGS)));
        assert_eq!(table.heap_bytes(), table.recompute_heap_bytes());

        // Saturating per-shape MAX_TRANSITIONS sets had_transition_cap_miss so exit reclamation
        // triggers on the next GC cycle even when total shapes are far below 75%.
        for i in 0..(MAX_TRANSITIONS as u32) {
            assert!(table.transition(fresh, 50_000 + i, DEFAULT_FLAGS).is_some());
        }
        assert!(!table.needs_reclaim());
        assert!(!table.should_reclaim_on_exit(2));
        assert!(table.transition(fresh, 60_000, DEFAULT_FLAGS).is_none());
        assert!(!table.should_reclaim_on_exit(1));
        assert!(table.should_reclaim_on_exit(2));

        // Sweeping everything empties the table to 0 bytes and clears the cap-miss flag.
        let none_live = vec![false; table.slot_count()];
        table.sweep_dead(&none_live, 2);
        assert_eq!(table.live_count(), 0);
        assert_eq!(table.heap_bytes(), 0);
        assert_eq!(table.recompute_heap_bytes(), 0);
        assert!(!table.should_reclaim_on_exit(3));
    }
}
