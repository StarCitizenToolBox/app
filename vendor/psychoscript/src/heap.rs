//! `Limits::max_heap_bytes`: how much a run's heap may hold, as the reference measures it (`src/runtime/heap.ts`).
//! The heap is measured, not the process: everything the run can still reach, in a size model both implementations
//! share, so a measurement is the same on every platform and garbage never counts.
//!
//! - An object made by the run: `OBJECT_BYTES`, plus `PROPERTY_BYTES` per own property, plus `ELEMENT_BYTES` per
//!   array element or argument (holes included), `ENTRY_BYTES` per Map or Set entry, and `ENTRY_BYTES` per reachable
//!   WeakMap or WeakSet entry whose key is reachable (ephemerons). A function's `name` and `length` are part of it,
//!   an accessor's own object part of its property, and the program body's function object, which the reference has
//!   none of, counts nothing.
//! - A typed array's storage: one per byte, once for every view and `ArrayBuffer` that shares it.
//! - What the fresh runtime made (built-ins, host globals, and the lazy groups of built-ins it sets up later) counts
//!   nothing, though the objects the program stored on it do.
//! - A string value or dynamically interned property key: `STRING_BYTES` plus two per UTF-16 code unit, once per
//!   live string allocation (`StrId`). Compile-time/built-in property keys count as part of their property, an error's
//!   `stack` text as part of the error, a built-in's own texts nothing, and a string the program stores on a built-in
//!   like any other string it made.
//! - A `console` line the run logged and still keeps: its UTF-8 bytes plus one, once per line; `max_output_bytes`
//!   bounds what it keeps.
//! - A BigInt wider than 128 bits: `BIGINT_BYTES` plus one per magnitude byte (`bits.div_ceil(8)`), once per
//!   distinct value (BigInts are interned). Smaller BigInts count nothing.
//!
//! Measuring walks the reachable heap (`reach.rs`), so it is paced by allocation: the run counts roughly what it
//! allocated since the last measurement (objects and strings made, what concatenations copy, array contents, elements
//! and properties added at once, and `FUEL_BYTES` per unit of the reference's fuel for the rest), and measures again at
//! its next safe point once that could have taken it past the limit, and always as its body returns (its bindings
//! still live) and when the run ends. Over the limit, the run stops with `MemoryLimitExceeded`. When the
//! measurements between the first and the last fall differs from the reference's; what each one finds is the same.

use rustc_hash::FxHashMap;

use crate::DiagnosticKind;
use std::sync::Arc;

use crate::object::{Kind, Obj};
use crate::reach::Ref;
use crate::strings::{Atom, StrId};
use crate::value::{Id, Value};
use crate::vm::Vm;

/// What one object counts toward [`Limits::max_heap_bytes`](crate::Limits::max_heap_bytes) in the size model, before
/// its properties and elements: an embedder can derive [`Limits::max_objects`](crate::Limits::max_objects) from a
/// byte budget with it (`max_heap_bytes / OBJECT_BYTES`, plus headroom for base/built-in/boot objects that
/// `max_heap_bytes` does not charge).
pub const OBJECT_BYTES: u64 = 64;
pub(crate) const PROPERTY_BYTES: u64 = 32;
pub(crate) const ELEMENT_BYTES: u64 = 16;
pub(crate) const ENTRY_BYTES: u64 = 32;
/// What one string counts toward [`Limits::max_heap_bytes`](crate::Limits::max_heap_bytes) in the size model, before
/// its text (two per UTF-16 code unit): an embedder can derive [`Limits::max_strings`](crate::Limits::max_strings)
/// from a byte budget with it (`max_heap_bytes / STRING_BYTES`, plus headroom for base/built-in/boot strings that
/// `max_heap_bytes` does not charge).
pub const STRING_BYTES: u64 = 16;
pub(crate) const BIGINT_BYTES: u64 = 16;
/// What a unit of fuel is assumed to allocate, for growth nothing else counts (`push`, a property added).
pub(crate) const FUEL_BYTES: u64 = 2;

/// One run's pacing of measurements against its limit, or at its waits for the host when it has none.
pub(crate) struct HeapMeter {
    pub(crate) limit: Option<u64>,
    /// Measures at the run's waits for the host too ([`Runtime::measure_heap`](crate::Runtime::measure_heap)).
    waits: bool,
    /// Roughly what the run allocated since the last measurement.
    pub(crate) debt: u64,
    /// The last measurement, or `None` before the first one of a restored run.
    live: Option<u64>,
    /// Objects and strings in the arenas as of the last look, whose growth is charged.
    objects: usize,
    strings: usize,
}

impl HeapMeter {
    fn due(&self) -> bool {
        let Some(limit) = self.limit else {
            return false;
        };
        match self.live {
            None => true,
            Some(live) => self.debt >= limit.saturating_sub(live).max(limit / 16),
        }
    }

    /// At a wait for the host: once the run allocated a sixteenth of what it last reached, the pacing of a limit's
    /// last stretch.
    fn due_at_wait(&self) -> bool {
        match self.live {
            None => true,
            Some(live) => self.debt > 0 && self.debt >= live / 16,
        }
    }

    /// Charges any uncharged object growth up to `old_len` and resets the high-water mark after the collector frees
    /// slots at the heap's end.
    pub(crate) fn on_heap_truncate(&mut self, old_len: usize, new_len: usize) {
        self.debt += old_len.saturating_sub(self.objects) as u64 * OBJECT_BYTES;
        self.objects = new_len;
    }

    /// Charges any uncharged string growth up to `old_len` and resets the high-water mark after the collector frees
    /// slots at the string arena's end.
    pub(crate) fn on_strings_truncate(&mut self, old_len: usize, new_len: usize) {
        self.debt += old_len.saturating_sub(self.strings) as u64 * STRING_BYTES;
        self.strings = new_len;
    }
}

/// Previous `Vm::heap_meter` state saved across a scoped limit override (`LiveSession::enter_with`).
pub(crate) enum SavedHeapMeter {
    /// Limit did not change; nothing to restore.
    Unchanged,
    /// `Vm::heap_meter` was `None` before; drop the temporary meter and clear `atoms.metered`.
    WasNone,
    /// `Vm::heap_meter` was temporarily removed (`Some(a) -> None` without `measure_heap`); put it back.
    Paused {
        meter: Box<HeapMeter>,
        atoms_metered: bool,
    },
    /// `Vm::heap_meter` stayed `Some` and only its `limit` changed; restore `limit` and `atoms.metered`.
    Limit {
        limit: Option<u64>,
        atoms_metered: bool,
    },
}

impl Vm {
    /// Starts pacing measurements once the run is set up, if it has a heap limit or measures at its waits; a restored
    /// run measures at its first safe point under a limit, else at its first wait.
    pub(crate) fn start_heap_meter(&mut self, restored: bool, waits: bool) {
        let limit = self.limits.max_heap_bytes;
        let metered = limit.is_some() || waits;
        self.atoms.metered = metered;
        self.atoms.take_reused();
        self.heap_meter = metered.then(|| {
            Box::new(HeapMeter {
                limit,
                waits,
                debt: 0,
                live: if restored { None } else { Some(0) },
                objects: self.heap.len(),
                strings: self.atoms.bufs_len(),
            })
        });
    }

    /// Applies a scoped `max_heap_bytes` override for a `LiveSession::enter_with` call, returning the previous
    /// meter state to be passed to [`Vm::restore_heap_limit`].
    pub(crate) fn enter_heap_limit(&mut self, new_limit: Option<u64>) -> SavedHeapMeter {
        let prev_limit = self.heap_meter.as_deref().and_then(|m| m.limit);
        if prev_limit == new_limit {
            return SavedHeapMeter::Unchanged;
        }
        let Some(m) = self.heap_meter.as_deref() else {
            // `prev_limit` was `None` and `new_limit` is `Some`: attach a temporary meter with unknown `live`
            // so the first safe point, storage admission, or entry exit measures the live heap accurately.
            self.atoms.metered = true;
            self.atoms.take_reused();
            self.heap_meter = Some(Box::new(HeapMeter {
                limit: new_limit,
                waits: false,
                debt: 0,
                live: None,
                objects: self.heap.len(),
                strings: self.atoms.bufs_len(),
            }));
            return SavedHeapMeter::WasNone;
        };
        let waits = m.waits;
        let atoms_metered = self.atoms.metered;
        if new_limit.is_none() && !waits {
            let meter = self.heap_meter.take().expect("heap_meter");
            self.atoms.metered = false;
            self.atoms.take_reused();
            return SavedHeapMeter::Paused {
                meter,
                atoms_metered,
            };
        }
        self.heap_charge(0);
        let m = self.heap_meter.as_deref_mut().expect("heap_meter");
        m.limit = new_limit;
        if let Some(cap) = new_limit
            && m.live.is_some_and(|live| live.saturating_add(m.debt) > cap)
        {
            // Tightened below current estimate: force re-measurement rather than waiting for hysteresis debt.
            m.live = None;
            m.debt = 0;
        }
        SavedHeapMeter::Limit {
            limit: prev_limit,
            atoms_metered,
        }
    }

    /// Restores the heap meter state saved by [`Vm::enter_heap_limit`].
    pub(crate) fn restore_heap_limit(&mut self, saved: SavedHeapMeter) {
        match saved {
            SavedHeapMeter::Unchanged => {}
            SavedHeapMeter::WasNone => {
                self.heap_meter = None;
                self.atoms.metered = false;
                self.atoms.take_reused();
            }
            SavedHeapMeter::Paused {
                mut meter,
                atoms_metered,
            } => {
                // Arena growth during the unmetered entry was uncounted; force re-measurement on next check.
                meter.live = None;
                meter.debt = 0;
                meter.objects = self.heap.len();
                meter.strings = self.atoms.bufs_len();
                self.heap_meter = Some(meter);
                self.atoms.metered = atoms_metered;
                self.atoms.take_reused();
            }
            SavedHeapMeter::Limit {
                limit,
                atoms_metered,
            } => {
                self.heap_charge(0);
                if let Some(m) = self.heap_meter.as_deref_mut() {
                    m.limit = limit;
                    if let Some(cap) = limit
                        && m.live.is_some_and(|live| live.saturating_add(m.debt) > cap)
                    {
                        m.live = None;
                        m.debt = 0;
                    }
                }
                self.atoms.metered = atoms_metered;
            }
        }
    }

    /// Runs `setup`, a lazy group's, noting the objects and strings it makes as built-ins, meter or not: a state saved
    /// without one may resume with one.
    pub(crate) fn making_builtins(&mut self, setup: fn(&mut Vm)) {
        let len = self.heap.len();
        let outer = self.gc.record_made();
        // Its strings go at the end, as built-in names do, so they are the ones past `str_len`: freed slots wait.
        let str_len = self.atoms.bufs_len();
        let str_free = self.atoms.pause_free();
        setup(self);
        // Only a collection step frees strings, and steps run only at safe points, never inside setup.
        self.atoms.resume_free(str_free);
        let made = self.gc.made(outer);
        self.lazy_builtins.extend(made);
        self.lazy_builtins.extend(len as Id..self.heap.len() as Id);
        for id in str_len..self.atoms.bufs_len() {
            self.atoms.set_builtin(id as StrId);
        }
    }

    /// Charges the heap meter with `bytes` an instruction or built-in adds to an existing array or object, which
    /// allocates no object or string the arenas' growth would count.
    #[inline]
    pub(crate) fn charge_heap(&mut self, bytes: u64) {
        if let Some(m) = self.heap_meter.as_deref_mut() {
            m.debt += bytes;
        }
    }

    /// Charges the heap meter with `n` elements added to an existing array at once.
    #[cold]
    #[inline(never)]
    pub(crate) fn charge_elements(&mut self, n: usize) {
        self.charge_heap(n as u64 * ELEMENT_BYTES);
    }

    /// Adds a `console` line: once `max_output_bytes` worth of lines is kept, the rest are only counted, as
    /// `bound_output` would drop them; what is kept is charged to the heap meter as it is logged.
    pub(crate) fn push_log_line(&mut self, line: String) {
        let bytes = log_line_bytes(&line);
        if let Some(max) = self.limits.max_output_bytes
            && (self.log_dropped > 0 || self.log_bytes.saturating_add(bytes) > max as u64)
        {
            self.log_dropped += 1;
            return;
        }
        self.log_bytes += bytes;
        self.charge_heap(bytes);
        self.logs.push(line);
    }

    /// Takes the `console` lines logged and how many were past `max_output_bytes`, resetting both.
    pub(crate) fn take_logs(&mut self) -> (Vec<String>, usize) {
        self.log_bytes = 0;
        (
            std::mem::take(&mut self.logs),
            std::mem::take(&mut self.log_dropped),
        )
    }

    /// Recounts what restored `logs` keeps: a run saved and resumed continues within the output limit it had.
    /// The lines counted but not kept before the save are not saved with it, so the final report counts the ones
    /// this segment logged.
    pub(crate) fn recount_logs(&mut self) {
        self.log_bytes = self.logs.iter().map(|l| log_line_bytes(l)).sum();
        self.log_dropped = 0;
    }

    /// Admits `bytes` of storage about to be allocated: under a heap limit, what cannot fit is refused before the
    /// allocator sees it, and the limit's error ends the run instead.
    #[cold]
    #[inline(never)]
    pub(crate) fn heap_admit(&mut self, bytes: u64) -> bool {
        let Some((limit, needs_measure)) = self.heap_meter.as_deref().and_then(|m| {
            let limit = m.limit?;
            let needs_measure = m
                .live
                .is_none_or(|live| live.saturating_add(m.debt).saturating_add(bytes) > limit);
            Some((limit, needs_measure))
        }) else {
            return true;
        };
        if self.fatal.is_some() {
            return false;
        }
        if !needs_measure {
            return true;
        }
        // The rough count includes garbage the last measurement didn't see: measure what is reachable first.
        self.heap_measure();
        if self.fatal.is_some() {
            return false;
        }
        let live = self.heap_meter.as_deref().and_then(|m| m.live).unwrap_or(0);
        let projected = live.saturating_add(bytes);
        if projected <= limit {
            return true;
        }
        self.host.run.set_heap_bytes(projected);
        self.heap_over(limit);
        false
    }

    /// Ends the run with the limit's `MemoryLimitExceeded`, as a measurement over it does.
    fn heap_over(&mut self, limit: u64) {
        let message = match self.limits.names.max_heap_bytes() {
            Some(setting) => {
                format!("Execution exceeded its memory limit of {limit} bytes; raise {setting}.")
            }
            None => format!("Execution exceeded its memory limit of {limit} bytes."),
        };
        // Unlocated, as the reference's is (`heap.ts`): the recordings hold Rust to it.
        self.fatal = Some((DiagnosticKind::MemoryLimitExceeded, message));
        self.stop_soon();
    }

    /// Charges the heap meter with the own properties `id` gained since it had `before`.
    pub(crate) fn charge_props(&mut self, id: Id, before: usize) {
        let now = self.heap[id as usize].props.len(&self.shapes);
        self.charge_heap(now.saturating_sub(before) as u64 * PROPERTY_BYTES);
    }

    /// Charges what the arenas grew by (including reused string slots), and `fuel` units of the reference's fuel.
    fn heap_charge(&mut self, fuel: u64) {
        let Some(m) = self.heap_meter.as_deref_mut() else {
            return;
        };
        let (objects, strings, reused) = (
            self.heap.len(),
            self.atoms.bufs_len(),
            self.atoms.take_reused(),
        );
        m.debt += objects.saturating_sub(m.objects) as u64 * OBJECT_BYTES
            + (strings.saturating_sub(m.strings) as u64 + reused as u64) * STRING_BYTES
            + fuel * FUEL_BYTES;
        m.objects = objects;
        m.strings = strings;
    }

    /// A safe point after `fuel` units of the reference's fuel: measures the heap when that is due.
    #[cold]
    pub(crate) fn heap_point(&mut self, fuel: u64) {
        self.heap_charge(fuel);
        if self.heap_meter.as_deref().is_some_and(HeapMeter::due) {
            self.heap_measure();
        }
    }

    /// The body is returning `v`: the heap is measured once more, with the body's own bindings still on the stack, and
    /// `v` among them, as they are as it ends.
    #[cold]
    pub(crate) fn heap_body_end(&mut self, v: Value) {
        if self.fatal.is_some() || !self.heap_limited() {
            return;
        }
        self.heap_charge(0);
        self.push(v);
        self.heap_measure();
        self.pop();
    }

    /// The run stopped to wait for the host: with [`Runtime::measure_heap`](crate::Runtime::measure_heap), measures
    /// when it allocated enough since the last measurement, so [`Run::heap_bytes`](crate::Run::heap_bytes) stays
    /// current for an idle run.
    #[cold]
    pub(crate) fn heap_wait(&mut self) {
        if self.fatal.is_some()
            || self.outcome.is_some()
            || self.replay_meter.is_some()
            || !self.heap_meter.as_deref().is_some_and(|m| m.waits)
        {
            return;
        }
        self.heap_charge(0);
        if self
            .heap_meter
            .as_deref()
            .is_some_and(HeapMeter::due_at_wait)
        {
            self.heap_measure();
        }
    }

    /// The run ended: what it leaves reachable, its value among it, is measured once more against the limit.
    pub(crate) fn heap_final(&mut self) {
        if self.fatal.is_none() && self.heap_limited() {
            self.heap_measure();
        }
    }

    /// End of a `LiveSession::enter` call: charges arena growth, measures whenever the limit
    /// could have been exceeded (including Rust-side `HostCtx::set` mutations), and updates
    /// `measure_heap` waits when enabled.
    pub(crate) fn heap_enter_end(&mut self) {
        if self.fatal.is_some() || self.heap_meter.is_none() {
            return;
        }
        self.heap_charge(0);
        let over_estimate = self.heap_meter.as_deref().is_some_and(|m| {
            m.due()
                || m.limit.is_some_and(|limit| {
                    m.live
                        .is_none_or(|live| live.saturating_add(m.debt) > limit)
                })
        });
        if over_estimate {
            self.heap_measure();
        } else {
            self.heap_wait();
        }
    }

    fn heap_limited(&self) -> bool {
        self.heap_meter
            .as_deref()
            .is_some_and(|m| m.limit.is_some())
    }

    /// Measures the heap; over the limit, the run stops at its next check, which no handler sees.
    fn heap_measure(&mut self) {
        let bytes = measure(self);
        self.host.run.set_heap_bytes(bytes);
        let Some(m) = self.heap_meter.as_deref_mut() else {
            return;
        };
        m.live = Some(bytes);
        m.debt = 0;
        let Some(limit) = m.limit else {
            return;
        };
        if bytes <= limit || self.fatal.is_some() {
            return;
        }
        self.heap_over(limit);
    }
}

/// What one `console` line counts as once it crosses to the host, as `bound_output` measures it: its UTF-8 bytes,
/// with U+FFFD's three for each unpaired surrogate, plus one for the line itself.
fn log_line_bytes(line: &str) -> u64 {
    crate::strings::host_text(line).len() as u64 + 1
}

/// A zero-filled storage buffer of `len` bytes: the heap limit admits it before it is allocated, and reserving it
/// fails into `ExecutionFailure` rather than aborting the process when the allocator cannot provide it.
pub(crate) fn storage_zeroed(vm: &mut Vm, len: usize) -> Result<Vec<u8>, Value> {
    if !vm.heap_admit(len as u64) {
        return Err(Value::Undef);
    }
    let mut data = Vec::new();
    if data.try_reserve_exact(len).is_err() {
        vm.out_of_memory();
        return Err(Value::Undef);
    }
    data.resize(len, 0);
    Ok(data)
}

/// A hole-filled array backing of `len` slots: the heap limit admits it before it is allocated, and reserving it
/// fails into `ExecutionFailure` rather than aborting the process when the allocator cannot provide it.
pub(crate) fn slots_uninit(vm: &mut Vm, len: usize) -> Result<Vec<crate::value::Slot>, Value> {
    if len == 0 {
        return Ok(Vec::new());
    }
    if vm.heap_meter.is_some() && !vm.heap_admit(len as u64 * ELEMENT_BYTES) {
        return Err(Value::Undef);
    }
    let mut slots = Vec::new();
    if slots.try_reserve_exact(len).is_err() {
        vm.out_of_memory();
        return Err(Value::Undef);
    }
    slots.resize(len, crate::value::Slot::UNINIT);
    Ok(slots)
}

/// Size of a heap BigInt in the shared model, independent of internal storage: `BIGINT_BYTES` plus its
/// magnitude in bytes once wider than 128 bits, else `0`.
pub(crate) fn bigint_bytes(n: &crate::builtins::bigint::BigNum) -> u64 {
    match n {
        crate::builtins::bigint::BigNum::Large(b) if b.bits() > 128 => {
            BIGINT_BYTES + b.bits().div_ceil(8)
        }
        _ => 0,
    }
}

/// What the run can still reach, in the size model above.
pub(crate) fn measure(vm: &Vm) -> u64 {
    let mut w = Walk {
        vm,
        objects: BitSet::new(vm.heap.len()),
        cells: BitSet::new(vm.cells.len()),
        strings: BitSet::new(vm.atoms.bufs_len()),
        atoms: BitSet::new(vm.atoms.atoms_len()),
        shapes: BitSet::new(vm.shapes.slot_count()),
        work: Vec::new(),
        weak: Vec::new(),
        bytes: 0,
    };
    crate::reach::roots_but(vm, true, &mut |r| w.see(r));
    let stack = vm.atoms.lookup("stack");
    let named = [Some(vm.names.name), Some(vm.names.length)];
    let base = vm.snapshot_base.heap;
    let base_strings = vm.snapshot_base.bufs;
    let own = lazy_builtin_bitset(vm, base);
    // O(N + E) ephemeron fixpoint: each reachable `WeakMap` is scanned once, parking values whose keys are not yet
    // visited in `waiting` and releasing them as soon as their key is popped.
    let mut scanned_weak = 0;
    let mut waiting: FxHashMap<Id, Vec<Value>> = FxHashMap::default();
    loop {
        while let Some(id) = w.work.pop() {
            if !waiting.is_empty()
                && let Some(vals) = waiting.remove(&id)
            {
                for v in vals {
                    w.value(v);
                }
            }
            let o = &vm.heap[id as usize];
            if let Kind::BigInt(n) = &o.kind {
                w.bytes += bigint_bytes(n);
                continue;
            }
            if (id as usize) < base || own.get(id as usize - base) {
                // A built-in: what the program stored on it counts, its own names and texts do not. A string is the
                // runtime's own when it is a base one or its lazy setup marked it, and the program's otherwise.
                let mut visit = |r| {
                    let builtin = match r {
                        Ref::Str(s) => (s as usize) < base_strings || vm.atoms.is_builtin(s),
                        _ => false,
                    };
                    if !builtin {
                        w.see(r)
                    }
                };
                crate::reach::head(o, &mut visit);
                crate::reach::gc_bulk_of::<true>(o, &vm.shapes, 0, usize::MAX, &mut visit);
                continue;
            }
            if matches!(o.kind, Kind::WeakMap(_) | Kind::WeakSet(_)) {
                w.weak.push(id);
            }
            w.bytes += object_bytes(vm, o);
            // A typed array's storage counts once, whole, however many views and `ArrayBuffer`s share it.
            if let Kind::Storage(data) = &o.kind {
                w.bytes += data.len() as u64;
            }
            // An error's `stack` text counts as part of the error, a function's `name` and `length` as part of it.
            let skip: &[Option<Atom>] = match &o.kind {
                Kind::Error(_) => &[stack, stack],
                Kind::Closure(_) | Kind::Native { .. } | Kind::Bound(_) => &named,
                _ => &[],
            };
            if skip.is_empty() {
                crate::reach::head(o, &mut |r| w.see(r));
                crate::reach::gc_bulk_of::<true>(o, &vm.shapes, 0, usize::MAX, &mut |r| w.see(r));
                continue;
            }
            crate::reach::head(o, &mut |r| w.see(r));
            for p in o.props.iter(&vm.shapes) {
                if !skip.contains(&Some(p.key)) {
                    w.see(Ref::Atom(p.key));
                    w.value(p.value());
                }
            }
        }
        if scanned_weak >= w.weak.len() {
            break;
        }
        while scanned_weak < w.weak.len() {
            let id = w.weak[scanned_weak];
            scanned_weak += 1;
            if let Kind::WeakMap(m) = &vm.heap[id as usize].kind {
                for (k, v) in m.iter() {
                    let Value::Obj(kid) = k else {
                        w.value(k);
                        w.value(v);
                        continue;
                    };
                    if w.objects.get(kid as usize) {
                        w.value(v);
                    } else {
                        waiting.entry(kid).or_default().push(v);
                    }
                }
            }
        }
        if w.work.is_empty() {
            break;
        }
    }
    for &id in &w.weak {
        match &vm.heap[id as usize].kind {
            Kind::WeakMap(m) => {
                let live = m
                    .iter()
                    .filter(|(k, _)| match *k {
                        Value::Obj(kid) => w.objects.get(kid as usize),
                        _ => true,
                    })
                    .count();
                w.bytes += ENTRY_BYTES * live as u64;
            }
            Kind::WeakSet(s) => {
                let live = s
                    .iter()
                    .filter(|k| match *k {
                        Value::Obj(kid) => w.objects.get(kid as usize),
                        _ => true,
                    })
                    .count();
                w.bytes += ENTRY_BYTES * live as u64;
            }
            _ => {}
        }
    }
    // The console lines the run keeps live in the VM, outside the heap, and count as they are logged; so do the run's
    // label sets.
    #[cfg(feature = "labels")]
    let labels = vm.label_bytes();
    #[cfg(not(feature = "labels"))]
    let labels = 0;
    w.bytes + vm.log_bytes + labels
}

fn object_bytes(vm: &Vm, o: &Obj) -> u64 {
    let props = match &o.kind {
        // A function's own `name` and `length` count as part of it.
        Kind::Closure(_) | Kind::Native { .. } | Kind::Bound(_) => o
            .props
            .iter(&vm.shapes)
            .filter(|p| p.key != vm.names.name && p.key != vm.names.length)
            .count(),
        _ => o.props.len(&vm.shapes),
    };
    let own = OBJECT_BYTES + PROPERTY_BYTES * props as u64;
    match &o.kind {
        // An accessor's own object is part of its property; a buffer's storage counts as its bytes.
        // A BigInt is counted in `measure` before the built-in skip.
        Kind::Accessor(_) | Kind::Storage(_) | Kind::BigInt(_) => 0,
        // The program's body, which the reference runs with no function object.
        Kind::Closure(c) if vm.protos.first().is_some_and(|p| Arc::ptr_eq(p, &c.proto)) => 0,
        Kind::Array(items) | Kind::Arguments(items) => own + ELEMENT_BYTES * items.len() as u64,
        Kind::Map(m) => own + ENTRY_BYTES * m.live as u64,
        Kind::Set(s) => own + ENTRY_BYTES * s.live as u64,
        Kind::WeakMap(_) | Kind::WeakSet(_) => own,
        #[cfg(feature = "labels")]
        Kind::LabeledText(t) => own + ELEMENT_BYTES * t.parts.len() as u64,
        #[cfg(feature = "labels")]
        Kind::LabeledFrom(f) => own + ELEMENT_BYTES * f.inputs.len() as u64 + f.op.len() as u64,

        _ => own,
    }
}

/// Compact, bounds-checked bit set replacing `Vec<bool>` mark arrays in [`measure`].
struct BitSet {
    words: Vec<u64>,
    len: usize,
}

impl BitSet {
    fn new(len: usize) -> Self {
        let mut words = vec![0u64; len.div_ceil(64)];
        let rem = len & 63;
        if rem != 0
            && let Some(last) = words.last_mut()
        {
            // Pre-set padding bits `len..words.len() * 64` so `insert` needs only one bounds check.
            *last = !0u64 << rem;
        }
        Self { words, len }
    }

    #[inline]
    fn get(&self, i: usize) -> bool {
        i < self.len
            && self
                .words
                .get(i >> 6)
                .is_some_and(|&w| (w & (1u64 << (i & 63))) != 0)
    }

    /// Sets bit `i`, returning `true` when `i < self.len` and the bit was previously unset.
    #[inline]
    fn insert(&mut self, i: usize) -> bool {
        let Some(word) = self.words.get_mut(i >> 6) else {
            return false;
        };
        let mask = 1u64 << (i & 63);
        let old = *word;
        if (old & mask) != 0 {
            return false;
        }
        *word = old | mask;
        true
    }
}

/// Builds the lazy-built-in mask above `base`, sized only through the highest in-range lazy ID
/// (and allocating 0 bytes when `vm.lazy_builtins` has no in-range entries).
fn lazy_builtin_bitset(vm: &Vm, base: usize) -> BitSet {
    if vm.lazy_builtins.is_empty() {
        return BitSet::new(0);
    }
    let heap_above_base = vm.heap.len().saturating_sub(base);
    let own_len = vm
        .lazy_builtins
        .iter()
        .filter_map(|&id| (id as usize).checked_sub(base))
        .filter(|&i| i < heap_above_base)
        .max()
        .map_or(0, |max_i| max_i + 1);
    let mut own = BitSet::new(own_len);
    if own_len > 0 {
        for &id in &vm.lazy_builtins {
            if let Some(i) = (id as usize).checked_sub(base) {
                own.insert(i);
            }
        }
    }
    own
}

struct Walk<'v> {
    vm: &'v Vm,
    objects: BitSet,
    cells: BitSet,
    strings: BitSet,
    atoms: BitSet,
    shapes: BitSet,
    work: Vec<Id>,
    weak: Vec<Id>,
    bytes: u64,
}

impl Walk<'_> {
    fn see(&mut self, r: Ref) {
        match r {
            Ref::Obj(id) => {
                if self.objects.insert(id as usize) {
                    self.work.push(id);
                }
            }
            Ref::Str(s) => self.string(s),
            Ref::Cell(c) => {
                if self.cells.insert(c as usize) {
                    self.value(self.vm.cells[c as usize].get());
                }
            }
            Ref::Atom(a) => self.atom(a),
            Ref::Shape(shape) => {
                if !shape.is_empty() && self.shapes.insert(shape.0 as usize - 1) {
                    for &(a, _) in self.vm.shapes.slots(shape) {
                        self.atom(a);
                    }
                }
            }
        }
    }

    fn atom(&mut self, a: Atom) {
        if (a as usize) < self.vm.snapshot_base.atoms || !self.atoms.insert(a as usize) {
            return;
        }
        let Some(s) = self.vm.atoms.atom_str_get(a) else {
            return;
        };
        if s == crate::strings::NO_ATOM {
            return;
        }
        if s as usize >= self.vm.atoms.bufs_len() || self.vm.atoms.is_builtin(s) {
            return;
        }
        self.string(s);
    }

    fn value(&mut self, v: Value) {
        match v {
            Value::Obj(id) => self.see(Ref::Obj(id)),
            #[cfg(feature = "labels")]
            Value::Lbl(id) => self.see(Ref::Obj(id)),
            Value::Big(id) if crate::builtins::bigint::on_heap(id) => self.see(Ref::Obj(id)),
            Value::Str(s) => self.string(s),
            _ => {}
        }
    }

    fn string(&mut self, s: u32) {
        if !self.strings.insert(s as usize) {
            return;
        }
        let r = self.vm.atoms.sref(s);
        self.bytes += STRING_BYTES + 2 * r.len16() as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "compiler")]
    use crate::{ProgramOptions, Runtime};

    #[test]
    fn bitset_empty_and_out_of_range() {
        let mut bs = BitSet::new(0);
        assert_eq!(bs.words.capacity(), 0);
        for i in [0, 1, 63, 64, 65, usize::MAX] {
            assert!(!bs.get(i), "empty get({i})");
            assert!(!bs.insert(i), "empty insert({i})");
        }
    }

    #[test]
    fn bitset_word_boundaries_and_padding_bits() {
        for len in [1, 63, 64, 65, 127, 128, 129, 200] {
            let mut bs = BitSet::new(len);
            assert_eq!(bs.words.len(), len.div_ceil(64));

            // Out-of-range indices, including padding bits inside the final u64 word, must stay false.
            let word_end = bs.words.len() * 64;
            for i in [
                len,
                len + 1,
                word_end.saturating_sub(1),
                word_end,
                usize::MAX,
            ] {
                if i >= len {
                    assert!(!bs.get(i), "len={len} get({i})");
                    assert!(!bs.insert(i), "len={len} insert({i})");
                    assert!(!bs.get(i), "len={len} get after insert({i})");
                }
            }

            // Boundary indices inside `0..len` toggle from unset -> set once without disturbing neighbors.
            let mut probes = vec![0, 1, 62, 63, 64, 65, 126, 127, 128, len - 1];
            probes.retain(|&i| i < len);
            probes.sort_unstable();
            probes.dedup();
            for &i in &probes {
                assert!(!bs.get(i), "len={len} initial get({i})");
                assert!(bs.insert(i), "len={len} first insert({i})");
                assert!(bs.get(i), "len={len} post-insert get({i})");
                assert!(!bs.insert(i), "len={len} second insert({i})");
            }
            for i in 0..len {
                assert_eq!(bs.get(i), probes.contains(&i), "len={len} check({i})");
            }
        }
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn measure_empty_lazy_builtins_allocates_zero_own_bytes() {
        let rt = Runtime::make();
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .unwrap();
        session
            .enter(|ctx| {
                let v = ctx
                    .eval_module(
                        r#"
                        const kept = [];
                        const dup = "shared_text";
                        for (let i = 0; i < 140; i++) {
                            let count = i;
                            kept.push({ i, s: (i & 1) === 0 ? dup : "u" + i, inc: () => ++count });
                        }
                        return kept;
                        "#,
                        "init.js",
                    )
                    .unwrap();
                ctx.set_global("__kept", v).unwrap();
                let vm = ctx.vm();
                assert!(vm.lazy_builtins.is_empty());
                let own = lazy_builtin_bitset(vm, vm.snapshot_base.heap);
                assert_eq!(own.len, 0);
                assert_eq!(own.words.capacity(), 0);
                let baseline = measure(vm);
                assert!(baseline > 140 * OBJECT_BYTES);

                // Out-of-range lazy built-in IDs (below base or >= heap.len()) stay ignored and allocate nothing.
                let base = vm.snapshot_base.heap;
                let vm_mut = ctx.vm_mut();
                vm_mut.lazy_builtins.push(0);
                if base > 0 {
                    vm_mut.lazy_builtins.push((base - 1) as Id);
                }
                vm_mut.lazy_builtins.push(vm_mut.heap.len() as Id);
                vm_mut.lazy_builtins.push(Id::MAX);
                let own_oob = lazy_builtin_bitset(vm_mut, base);
                assert_eq!(own_oob.len, 0);
                assert_eq!(own_oob.words.capacity(), 0);
                assert_eq!(measure(vm_mut), baseline);
            })
            .unwrap();
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn measure_populated_lazy_builtins_and_weak_ephemerons() {
        let rt = Runtime::make();
        // Early lazy built-ins stay compact even when many user objects follow them.
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .unwrap();
        session
            .enter(|ctx| {
                let api = ctx
                    .eval_module(
                        r#"
                        const wm = new WeakMap();
                        const ws = new WeakSet();
                        const k1 = { tag: 1 };
                        const k2 = { tag: 2 };
                        const payload = { s: "ephemeron_value" };
                        const big = BigInt("0x100000000000000000000000000000000"); // 129 bits -> counted
                        const small = BigInt(42);
                        // Chained ephemeron (k1 -> k2 -> payload) plus unreachable dead entries.
                        wm.set(k2, payload);
                        wm.set(k1, k2);
                        wm.set({ dead: 1 }, { drop: "dead_payload_text" });
                        ws.add(k1);
                        ws.add({ dead: 2 });
                        const filler = [];
                        for (let i = 0; i < 400; i++) filler.push({ i });
                        let alive = k1;
                        return {
                            keep() { return [wm, ws, alive, big, small, filler.length]; },
                            dropKey() { alive = null; },
                        };
                        "#,
                        "weak.js",
                    )
                    .unwrap();
                ctx.set_global("__api", api).unwrap();
                let vm = ctx.vm();
                let base = vm.snapshot_base.heap;
                assert!(!vm.lazy_builtins.is_empty());
                let own = lazy_builtin_bitset(vm, base);
                let heap_above_base = vm.heap.len().saturating_sub(base);
                assert!(
                    own.len < heap_above_base,
                    "expected compact own bitset ({} < {})",
                    own.len,
                    heap_above_base
                );
            })
            .unwrap();

        let with_key = session.heap_bytes() as u64;
        // Dropping `k1` makes `k1`, `k2`, `payload`, `"ephemeron_value"`, two WeakMap entries, and one WeakSet entry unreachable.
        session
            .enter(|ctx| {
                let api = ctx.get_global("__api").unwrap();
                let drop_key = ctx.get(api, "dropKey").unwrap();
                ctx.call(drop_key, api, &[]).unwrap();
            })
            .unwrap();
        let without_key = session.heap_bytes() as u64;
        // eval_module keys above snapshot_base.atoms count once while live ("tag" shared by k1/k2, "s" on payload).
        let expected_delta = 3 * (OBJECT_BYTES + PROPERTY_BYTES)
            + (STRING_BYTES + 2 * "ephemeron_value".len() as u64)
            + (STRING_BYTES + 2 * "tag".len() as u64)
            + (STRING_BYTES + 2 * "s".len() as u64)
            + 3 * ENTRY_BYTES;
        assert_eq!(with_key - without_key, expected_delta);

        // Late lazy built-in loaded after user objects counts 0 itself and preserves user accounting.
        let mut live = rt
            .live_session("undefined;", &ProgramOptions::new())
            .unwrap();
        live.enter(|ctx| {
            let v = ctx
                .eval_module(
                    "const a = []; for (let i = 0; i < 150; i++) a.push({ i }); return a;",
                    "init.js",
                )
                .unwrap();
            ctx.set_global("__a", v).unwrap();
        })
        .unwrap();
        let before_date = live.heap_bytes();
        live.enter(|ctx| {
            let _ = ctx
                .eval_module("return new Date(0).getTime();", "date.js")
                .unwrap();
            assert!(!ctx.vm().lazy_builtins.is_empty());
        })
        .unwrap();
        let after_date = live.heap_bytes();
        assert_eq!(after_date, before_date);
    }
}
