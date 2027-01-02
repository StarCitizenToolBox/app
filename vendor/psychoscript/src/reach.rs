//! Which heap objects a run can still reach. [`roots`] lists every reference the VM holds outside its heap, and
//! [`children`] every reference one object holds: a walk over the two (the collector's marking) sees everything a run
//! can reach. `WeakMap` and `WeakSet` entries are ephemerons, so [`bulk`] omits them and the collector and heap meter
//! trace them separately.

use crate::object::*;
use crate::strings::{Atom, StrId};
use crate::value::{Id, Slot, Value};
use crate::vm::{Frame, FrameKind, Job, Reaction, Resume, SavedFrame, Vm};

/// What a walk finds: an object, a string, a closure cell, or an atom (a property key or a name). A stack slot whose
/// bits could be a cell's raw index (see `Op::NewCell`) is reported as that cell, which may not exist.
#[derive(Clone, Copy)]
pub enum Ref {
    Obj(Id),
    Str(StrId),
    Cell(u32),
    Atom(Atom),
    Shape(crate::shape::ShapeId),
}

/// Every reference the VM holds outside its heap objects and cells: stacks, frames, globals, constants, the realm's
/// lazily made prototypes, jobs, coroutines, the host's calls (queued, in flight, settled), and the outcome.
pub fn roots(vm: &Vm, visit: &mut impl FnMut(Ref)) {
    roots_but(vm, false, visit);
}

/// [`roots`], without the compiled program's constants when `measuring`: a heap measurement counts a literal
/// only where the program stored it.
pub fn roots_but(vm: &Vm, measuring: bool, visit: &mut impl FnMut(Ref)) {
    roots_non_code(vm, visit);
    if !measuring {
        roots_code_from(vm, (0, 0, 0), visit);
    }
}

/// Every reference held by loaded bytecode tails starting at `(protos, consts, templates)`, always
/// skipping the immutable `BootImage` prefix (`boot_protos_len`, `boot_consts_len`).
pub fn roots_code_from(
    vm: &Vm,
    (from_protos, from_consts, from_templates): (usize, usize, usize),
    visit: &mut impl FnMut(Ref),
) {
    let mut t = Tracer(visit);
    // Built-in code (`Array.fromAsync`, no positions) and dynamically loaded named modules
    // (`p.source != 0`): their atoms were made after the permanent ones, so they live by their
    // code, without billing the run's heap limit.
    let p_start = from_protos.max(vm.boot_protos_len as usize);
    let protos_slice = vm.protos.get(p_start..).unwrap_or_default();
    for p in protos_slice
        .iter()
        .filter(|p| p.meta.pos.is_empty() || p.source() != 0)
    {
        for a in p.atoms() {
            t.atom(a);
        }
    }
    let c_start = from_consts.max(vm.boot_consts_len as usize);
    let consts_slice = vm.consts.get(c_start..).unwrap_or_default();
    t.slot_vals(consts_slice);
    let templates_slice = vm.templates_ref().get(from_templates..).unwrap_or_default();
    for site in templates_slice {
        t.vals(site.cooked.iter().flatten());
        t.vals(site.raw.iter());
    }
}

/// Every non-bytecode root the VM holds outside its heap objects and cells (all of [`roots`] except
/// `vm.protos`, `vm.consts`, and `vm.templates`).
pub fn roots_non_code(vm: &Vm, visit: &mut impl FnMut(Ref)) {
    let mut t = Tracer(visit);
    t.slots(&vm.stack);
    for f in &vm.frames {
        t.frame(f);
    }
    t.vals(vm.globals.iter());
    if let Some(s) = &vm.session {
        t.vals(s.exports.iter());
    }
    if let Some(live) = &vm.live {
        for s in live.slots() {
            t.slot_val(s);
        }
    }
    for &(store, _) in &vm.lends {
        t.id(store);
    }
    for (k, v) in &vm.global_map {
        t.atom(*k);
        t.val(v);
    }
    for a in &vm.global_names {
        t.atom(*a);
    }
    if let Some(resolved) = &vm.resolved_globals {
        for a in resolved.iter() {
            t.atom(*a);
        }
    }
    let std = &vm.realm.std;
    for id in [
        std.regexp,
        std.date,
        std.uint8,
        std.buffer,
        std.text_encoder,
        std.text_decoder,
        std.weak_map,
        std.weak_set,
        std.iterator_helper,
        std.uri_error,
        std.url,
        std.params,
        std.headers,
        std.array_buffer,
        std.data_view,
        std.bigint,
        std.crypto,
    ]
    .into_iter()
    .chain(std.typed)
    {
        t.id(id);
    }
    for id in vm.template_objs_ref().iter().flatten() {
        t.id(*id);
    }
    for j in &vm.jobs {
        match j {
            Job::Reaction {
                reaction, value, ..
            } => {
                t.reaction(reaction);
                t.slot_val(*value);
            }
            Job::Thenable {
                promise,
                thenable,
                then,
            } => {
                t.id(*promise);
                t.slot_val(*thenable);
                t.slot_val(*then);
            }
        }
    }
    for (p, _) in &vm.inbox {
        t.id(*p);
    }
    // The built-ins the run's labels class, and the atoms they are named by (`label_vm.rs`): one the program deleted
    // stays, so the table never names an object or an atom the collector freed or made again.
    #[cfg(feature = "labels")]
    if let Some(l) = vm.labels.as_deref() {
        for id in l.classes.borrow().keys() {
            t.id(*id);
        }
        for name in l.names.borrow().values() {
            match name {
                crate::label_vm::NameOf::Global(a) | crate::label_vm::NameOf::Member(_, a) => {
                    t.atom(*a)
                }
                crate::label_vm::NameOf::Of(g, _, k) => {
                    t.atom(*g);
                    t.atom(*k);
                }
                crate::label_vm::NameOf::Text(_) => {}
            }
        }
    }
    for c in &vm.coroutines {
        if let Some(s) = &c.saved {
            t.saved(s);
        }
        if let Some(p) = c.promise {
            t.id(p);
        }
    }
    t.vals(vm.replay.iter());
    match &vm.convert_req {
        Some(crate::conversion::Request::One(v, _)) => t.val(v),
        Some(crate::conversion::Request::List(values, ..)) => t.vals(values.iter()),
        Some(crate::conversion::Request::Read(pairs)) => {
            for (r, _) in pairs {
                t.val(r);
            }
        }
        None => {}
    }
    for (r, _, v) in &vm.reads.table {
        t.val(r);
        t.val(v);
    }
    for (r, _) in &vm.reads.missing {
        t.val(r);
    }
    if let Some((it, next)) = &vm.opened_next {
        t.id(*it);
        t.val(next);
    }
    let h = &vm.host;
    for q in &h.queued {
        match q {
            crate::host::Queued::Call(p, _, r, _) => {
                t.id(*p);
                t.id(r.promise);
            }
            crate::host::Queued::Work(p, _, f) => {
                t.id(*p);
                t.id(f.promise);
            }
        }
    }
    for tag in h.tasks.tags() {
        t.id(tag);
    }
    for call in &h.calls {
        t.id(call.promise);
    }
    for r in &h.restarts {
        t.id(r.promise);
    }
    for id in h.suggestions.keys() {
        t.id(*id);
    }
    if let Some(p) = h.promise_like {
        t.id(p);
    }
    for (p, v) in &h.unhandled {
        t.id(*p);
        t.val(v);
    }
    t.vals(h.modules_loaded.values());
    t.vals(h.namespaces.values());
    for a in h.host_namespaces.keys() {
        t.atom(*a);
    }
    if let Some(o) = &vm.outcome {
        t.outcome(o);
    }
}

/// Every reference an object holds: its prototype, its properties, and what its kind keeps.
#[allow(dead_code)]
pub fn children(o: &Obj, shapes: &crate::shape::ShapeTable, visit: &mut impl FnMut(Ref)) {
    head(o, visit);
    bulk_of::<true>(o, shapes, 0, usize::MAX, visit);
}

/// Every reference an object holds, for the GC write barrier (`Heap::barrier`) which has no
/// `&ShapeTable`: emits `Ref::Shape(shape)` for shaped objects so `Marker::propagate` marks their
/// property key atoms, and traces all property value slots and kind entries immediately.
pub fn barrier_children(o: &Obj, visit: &mut impl FnMut(Ref)) {
    head(o, visit);
    let mut t = Tracer(visit);
    match &o.props {
        Props::Empty => {}
        Props::Inline1 { value, key, .. } => {
            t.atom(*key);
            t.slot_val(*value);
        }
        Props::Shaped2 { shape, values } => {
            if !shape.is_empty() {
                (t.0)(Ref::Shape(*shape));
                t.slot_vals(&values[..]);
            }
        }
        Props::Shaped4 { shape, values } => {
            if !shape.is_empty() {
                (t.0)(Ref::Shape(*shape));
                t.slot_vals(&values[..]);
            }
        }
        Props::Shaped8 { shape, values } => {
            if !shape.is_empty() {
                (t.0)(Ref::Shape(*shape));
                t.slot_vals(&values[..]);
            }
        }
        Props::Shaped16 { shape, values } => {
            if !shape.is_empty() {
                (t.0)(Ref::Shape(*shape));
                t.slot_vals(&values[..]);
            }
        }
        Props::Shaped32 { shape, values } => {
            if !shape.is_empty() {
                (t.0)(Ref::Shape(*shape));
                t.slot_vals(&values[..]);
            }
        }
        Props::Shaped64 { shape, values } => {
            if !shape.is_empty() {
                (t.0)(Ref::Shape(*shape));
                t.slot_vals(&values[..]);
            }
        }
        Props::Shared(d) => {
            for p in &d.items {
                t.atom(p.key);
                t.slot_val(p.slot());
            }
        }
        Props::Boot(b) => {
            for p in &b.items {
                t.atom(p.key);
                t.slot_val(p.slot());
            }
        }
        Props::Dict(d) => {
            for p in &d.items {
                t.atom(p.key);
                t.slot_val(p.slot());
            }
        }
    }
    bulk_kind::<true>(&mut t, &o.kind, 0, usize::MAX);
}

/// What `o` holds apart from its [`bulk_of`]: a bounded number of references, unless its kind keeps a list (a bound
/// function's arguments, a promise's reactions, a generator's saved stack).
pub fn head(o: &Obj, visit: &mut impl FnMut(Ref)) {
    Tracer(visit).head(o);
}

/// The slots of `o` from `from` to `to`, with `WeakMap` and `WeakSet` entries traced as a Map's unless `EPHEMERONS`:
/// the collector's marking traces so in a run that has made no weak table, where it is the same thing, at what
/// tracing cost before weak tables.
pub fn bulk_of<const EPHEMERONS: bool>(
    o: &Obj,
    shapes: &crate::shape::ShapeTable,
    from: usize,
    to: usize,
    visit: &mut impl FnMut(Ref),
) {
    let mut t = Tracer(visit);
    o.props.trace_range(shapes, from, to, &mut |k, v| {
        t.atom(k);
        t.slot_val(v);
    });
    let plen = o.props.len(shapes);
    let (from, to) = (from.saturating_sub(plen), to.saturating_sub(plen));
    bulk_kind::<EPHEMERONS>(&mut t, &o.kind, from, to);
}

/// Like [`bulk_of`], for GC marking and heap measurement: for `Props::Shaped*` with a non-empty
/// shape, emits `Ref::Shape(*shape)` once when `from == 0` and traces only the value slots in
/// `from..to`, letting callers deduplicate per-shape property-key atom visits.
pub fn gc_bulk_of<const EPHEMERONS: bool>(
    o: &Obj,
    shapes: &crate::shape::ShapeTable,
    from: usize,
    to: usize,
    visit: &mut impl FnMut(Ref),
) {
    let mut t = Tracer(visit);
    let plen = match &o.props {
        Props::Empty => 0,
        Props::Inline1 { value, key, .. } => {
            if from == 0 && to > 0 {
                t.atom(*key);
                t.slot_val(*value);
            }
            1
        }
        Props::Shaped2 { shape, values } => {
            trace_shaped(&mut t, *shape, &values[..], shapes, from, to)
        }
        Props::Shaped4 { shape, values } => {
            trace_shaped(&mut t, *shape, &values[..], shapes, from, to)
        }
        Props::Shaped8 { shape, values } => {
            trace_shaped(&mut t, *shape, &values[..], shapes, from, to)
        }
        Props::Shaped16 { shape, values } => {
            trace_shaped(&mut t, *shape, &values[..], shapes, from, to)
        }
        Props::Shaped32 { shape, values } => {
            trace_shaped(&mut t, *shape, &values[..], shapes, from, to)
        }
        Props::Shaped64 { shape, values } => {
            trace_shaped(&mut t, *shape, &values[..], shapes, from, to)
        }
        Props::Shared(d) => {
            for p in range(&d.items, from, to) {
                t.atom(p.key);
                t.slot_val(p.slot());
            }
            d.items.len()
        }
        Props::Boot(b) => {
            for p in range(&b.items, from, to) {
                t.atom(p.key);
                t.slot_val(p.slot());
            }
            b.items.len()
        }
        Props::Dict(d) => {
            for p in range(&d.items, from, to) {
                t.atom(p.key);
                t.slot_val(p.slot());
            }
            d.items.len()
        }
    };
    let (from, to) = (from.saturating_sub(plen), to.saturating_sub(plen));
    bulk_kind::<EPHEMERONS>(&mut t, &o.kind, from, to);
}

#[inline(always)]
fn trace_shaped(
    t: &mut Tracer<'_, impl FnMut(Ref)>,
    shape: crate::shape::ShapeId,
    values: &[Slot],
    shapes: &crate::shape::ShapeTable,
    from: usize,
    to: usize,
) -> usize {
    if shape.is_empty() {
        return 0;
    }
    if from == 0 {
        (t.0)(Ref::Shape(shape));
    }
    let plen = shapes.len_of(shape);
    let start = from.min(plen);
    let end = to.min(plen);
    t.slot_vals(&values[start..end]);
    plen
}

fn bulk_kind<const EPHEMERONS: bool>(
    t: &mut Tracer<'_, impl FnMut(Ref)>,
    kind: &Kind,
    from: usize,
    to: usize,
) {
    match kind {
        Kind::Array(items) | Kind::Arguments(items) => t.slot_vals(range(items, from, to)),
        Kind::ListIter { items, .. } => t.vals(range(items, from, to)),
        Kind::Map(m) => {
            for &(k, v) in range(m.slots(), from, to) {
                if !k.is_tombstone() {
                    t.slot_val(k);
                    t.slot_val(v);
                }
            }
        }
        Kind::Set(s) => {
            for &k in range(s.slots(), from, to) {
                if !k.is_tombstone() {
                    t.slot_val(k);
                }
            }
        }
        Kind::WeakMap(m) if !EPHEMERONS => {
            for &(k, v) in range(m.slots(), from, to) {
                if !k.is_tombstone() {
                    t.slot_val(k);
                    t.slot_val(v);
                }
            }
        }
        Kind::WeakSet(s) if !EPHEMERONS => {
            for &k in range(s.slots(), from, to) {
                if !k.is_tombstone() {
                    t.slot_val(k);
                }
            }
        }
        // WeakMap and WeakSet entries are ephemerons, traced by the collector and heap meter.
        _ => {}
    }
}

/// How many slots [`bulk_of`] has for `o`.
pub fn bulk_len_of<const EPHEMERONS: bool>(o: &Obj, shapes: &crate::shape::ShapeTable) -> usize {
    o.props.len(shapes)
        + match &o.kind {
            Kind::Array(items) | Kind::Arguments(items) => items.len(),
            Kind::ListIter { items, .. } => items.len(),
            Kind::Map(m) => m.slots().len(),
            Kind::Set(s) => s.slots().len(),
            Kind::WeakMap(m) if !EPHEMERONS => m.slots().len(),
            Kind::WeakSet(s) if !EPHEMERONS => s.slots().len(),
            _ => 0,
        }
}

/// The part of `s` from `from` to `to`, as far as it goes.
fn range<T>(s: &[T], from: usize, to: usize) -> &[T] {
    &s[from.min(s.len())..to.min(s.len())]
}

struct Tracer<'f, F>(&'f mut F);

impl<F: FnMut(Ref)> Tracer<'_, F> {
    fn id(&mut self, id: Id) {
        (self.0)(Ref::Obj(id));
    }

    fn atom(&mut self, a: Atom) {
        (self.0)(Ref::Atom(a));
    }

    fn val(&mut self, v: &Value) {
        match v {
            Value::Big(id) if !crate::builtins::bigint::on_heap(*id) => {}
            Value::Obj(id) | Value::Big(id) => (self.0)(Ref::Obj(*id)),
            #[cfg(feature = "labels")]
            Value::Lbl(id) => (self.0)(Ref::Obj(*id)),
            Value::Str(s) => (self.0)(Ref::Str(*s)),
            _ => {}
        }
    }

    fn vals<'a>(&mut self, vs: impl IntoIterator<Item = &'a Value>) {
        for v in vs {
            self.val(v);
        }
    }

    #[inline(always)]
    fn slot_val(&mut self, s: Slot) {
        if !s.is_num() {
            self.val(&s.get());
        }
    }

    fn slot_vals(&mut self, slots: &[Slot]) {
        for &s in slots {
            self.slot_val(s);
        }
    }

    fn slots(&mut self, slots: &[Slot]) {
        for &s in slots {
            if s.is_num() {
                if let Ok(c) = u32::try_from(s.0) {
                    (self.0)(Ref::Cell(c));
                }
            } else {
                self.val(&s.get());
            }
        }
    }

    fn frame(&mut self, f: &Frame) {
        self.vals(f.extra.iter());
        for c in f.upvals.iter() {
            (self.0)(Ref::Cell(*c));
        }
        if let FrameKind::Generator(g, resume) = f.kind {
            self.id(g);
            if let Resume::Collect(a) = resume {
                self.id(a);
            }
        }
    }

    fn saved(&mut self, s: &SavedFrame) {
        if let Some(f) = &s.frame {
            self.frame(f);
        }
        for f in &s.above {
            self.frame(f);
        }
        self.slots(&s.stack);
    }

    fn gen_state(&mut self, g: &GenState) {
        match g {
            GenState::Suspended(s) | GenState::Running(s) => self.saved(s),
            GenState::Done => {}
        }
    }

    fn outcome(&mut self, o: &Result<Value, Value>) {
        match o {
            Ok(v) | Err(v) => self.val(v),
        }
    }

    fn reaction(&mut self, r: &Reaction) {
        match r {
            Reaction::Then {
                on_ful,
                on_rej,
                derived,
            } => {
                self.slot_val(*on_ful);
                self.slot_val(*on_rej);
                self.id(*derived);
            }
            Reaction::Await(_) | Reaction::Program => {}
            Reaction::Cross(id) => self.id(*id),
            Reaction::Resolve(t) => self.id(*t),
            Reaction::Comb { comb, .. } => self.id(*comb),
            Reaction::Finally { cleanup, derived } => {
                self.slot_val(*cleanup);
                self.id(*derived);
            }
            Reaction::Restore { derived, value, .. } => {
                self.id(*derived);
                self.slot_val(*value);
            }
            Reaction::AwaitGen(g) | Reaction::GenReturn(g) => self.id(*g),
            Reaction::FromSync { made, close, .. } => {
                self.id(*made);
                if let Some(c) = close {
                    self.id(*c);
                }
            }
            #[cfg(feature = "labels")]
            Reaction::Relabel { target, .. } => self.id(*target),
        }
    }

    fn head(&mut self, o: &Obj) {
        if let Some(p) = o.proto() {
            self.id(p);
        }
        match &o.kind {
            Kind::Ordinary
            | Kind::Array(_)
            | Kind::Arguments(_)
            | Kind::ListIter { .. }
            | Kind::Map(_)
            | Kind::Set(_)
            | Kind::WeakMap(_)
            | Kind::WeakSet(_)
            | Kind::Error(_)
            | Kind::RegExp(_)
            | Kind::Date(_)
            | Kind::TextDecoder(_)
            | Kind::Headers(_)
            | Kind::BigInt(_) => {}
            Kind::StrIter { s, .. } => self.val(&Value::Str(*s)),
            Kind::Bytes(b) => self.id(b.store),
            // Its prototype slot, traced above, is its `ArrayBuffer`.
            Kind::Storage(_) => {}
            Kind::HostItems(hooks) => {
                self.val(&hooks[0]);
                self.val(&hooks[1]);
                self.val(&hooks[2]);
            }
            Kind::Namespace(ns) => {
                self.atom(ns.name);
                if !ns.is_root() {
                    self.id(ns.parent);
                }
            }
            Kind::Closure(c) => {
                self.slot_val(c.this);
                self.slot_val(c.home);
                self.slot_val(c.fields);
                for cell in c.upvals.iter() {
                    (self.0)(Ref::Cell(*cell));
                }
            }
            Kind::Native { data, name, .. } => {
                self.atom(*name);
                self.slot_val(*data);
            }
            Kind::Bound(b) => {
                self.val(&b.0);
                self.val(&b.1);
                self.vals(b.2.iter());
            }
            Kind::Promise(p) => match &p.reactions {
                PromiseState::PendingNone => {}
                PromiseState::PendingOne(r) => self.reaction(r),
                PromiseState::PendingMany(list) => {
                    for r in &list.0 {
                        self.reaction(r);
                    }
                }
                PromiseState::Fulfilled(v) | PromiseState::Rejected(v) => self.slot_val(*v),
            },
            Kind::Generator(g) => self.gen_state(g),
            Kind::ArrayIter { target, .. }
            | Kind::MapIter { target, .. }
            | Kind::ExoticIter { target, .. } => self.id(*target),
            Kind::Resolvers { promise, .. } => self.id(*promise),
            Kind::Cross(c) => {
                let values: Vec<Value> = crate::cross::values(c).collect();
                self.vals(values.iter());
            }
            Kind::Combinator(c) => {
                self.id(c.promise);
                self.vals(c.values.iter());
            }
            Kind::IterHelper(h) => {
                use crate::builtins::iterator::HelperOp;
                self.val(&h.iter);
                self.val(&h.next);
                self.val(&h.site);
                match &h.op {
                    HelperOp::Map(f) | HelperOp::Filter(f) => self.val(f),
                    HelperOp::FlatMap(f, inner) => {
                        self.val(f);
                        if let Some((a, b)) = inner {
                            self.val(a);
                            self.val(b);
                        }
                    }
                    HelperOp::Wrap | HelperOp::Take(_) | HelperOp::Drop(_) => {}
                    #[cfg(feature = "labels")]
                    HelperOp::Label(_) => {}
                }
            }
            Kind::Url(u) => self.id(u.params),
            Kind::SearchParams(p) => {
                if let Some(u) = p.url {
                    self.id(u);
                }
            }
            Kind::AsyncGenerator(a) => {
                self.gen_state(&a.state);
                for r in &a.queue {
                    self.val(&r.value);
                    self.id(r.promise);
                }
            }
            Kind::Accessor(a) => {
                self.slot_val(a.get);
                self.slot_val(a.set);
            }
            Kind::AsyncFromSync { sync, next } => {
                self.id(*sync);
                self.slot_val(*next);
            }
            #[cfg(feature = "labels")]
            Kind::Labeled { value, .. } => self.val(value),
            #[cfg(feature = "labels")]
            Kind::LabeledText(t) => self.val(&t.value),
            #[cfg(feature = "labels")]
            Kind::LabeledFrom(f) => {
                self.val(&f.value);
                for (v, _) in f.inputs.iter() {
                    self.val(v);
                }
            }
        }
    }
}
