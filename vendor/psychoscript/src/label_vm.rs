//! The VM's side of value labels (`labels.rs`), built with the `labels` feature only: a build without it makes no
//! labeled value and compiles none of this.
//!
//! A labeled value is a `Value::Lbl` naming a `Kind::Labeled` heap object, which holds the value (never labeled
//! itself) and its label set, interned here by number (0 is no labels). A run with labels off never makes one, so a
//! path that meets one is always past the fast paths: arithmetic on a labeled number is not arithmetic on two
//! numbers. Where an operation can't carry labels, it fails closed: the hook is asked, or the run throws.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::sync::Arc;

use rustc_hash::FxHashMap;

use crate::host_function::Failure;
use crate::labels::{Decision, DecisionKind, Derivations, Derived, LabelHook, Labels, Verdict};
use crate::object::{Kind, Obj, TextPart, TextParts};
use crate::value::{Id, Slot, Value};
use crate::vm::{Res, Vm};

/// A label set of the run's table: its labels, or the union of two sets made before it, kept as that pair so a run
/// that adds labels to a value one at a time holds each union in constant space (`Table::union`).
enum Set {
    Flat(Labels),
    Union(u32, u32),
}

/// Unions of sets this small are made flat, and so deduplicated.
const FLAT_UNION: usize = 8;
/// The most unions the table remembers, to answer one asked again; past it, it forgets them all.
const MAX_UNIONS: usize = 1 << 16;
/// The most sets a run makes: past it, the run ends as out of memory (`Vm::bill_labels`).
const MAX_SETS: usize = 1 << 24;

/// The interned label sets of a run: set 0 is the empty one.
struct Table {
    sets: Vec<Set>,
    index: FxHashMap<Labels, u32>,
    unions: FxHashMap<(u32, u32), u32>,
    /// What its sets take, in the heap's size model, and what of it the heap meter hasn't been charged yet.
    bytes: u64,
    unbilled: u64,
    /// The labels `Runtime::derivations` picks, and for each set whether it has one: a value of a picked set that an
    /// operation derives asks the derivation hook. Empty without derivations.
    pick: Option<Arc<Derivations>>,
    picked: Vec<bool>,
}

impl Table {
    fn new(pick: Option<Arc<Derivations>>) -> Self {
        let mut t = Table {
            sets: Vec::new(),
            index: FxHashMap::default(),
            unions: FxHashMap::default(),
            bytes: 0,
            unbilled: 0,
            pick,
            picked: Vec::new(),
        };
        if t.pick.is_some() {
            t.picked.push(false);
        }
        t.sets.push(Set::Flat(Labels::default()));
        t.index.insert(Labels::default(), 0);
        t
    }

    fn push(&mut self, set: Set) -> u32 {
        let bytes = match &set {
            Set::Flat(l) => 48 + 24 * l.len() as u64,
            Set::Union(..) => 16,
        };
        self.bytes += bytes;
        self.unbilled += bytes;
        if let Some(d) = &self.pick {
            let picked = match &set {
                Set::Flat(l) => l.iter().any(|l| (d.pick)(l)),
                Set::Union(a, b) => self.picked(*a) || self.picked(*b),
            };
            self.picked.push(picked);
        }
        let i = self.sets.len() as u32;
        self.sets.push(set);
        i
    }

    /// Whether set `set` has a label the derivations pick.
    fn picked(&self, set: u32) -> bool {
        self.picked.get(set as usize).copied().unwrap_or(false)
    }

    fn intern(&mut self, labels: &Labels) -> u32 {
        if let Some(&i) = self.index.get(labels) {
            return i;
        }
        let i = self.push(Set::Flat(labels.clone()));
        self.index.insert(labels.clone(), i);
        i
    }

    fn small(&self, set: u32) -> Option<&Labels> {
        match self.sets.get(set as usize) {
            Some(Set::Flat(l)) if l.len() <= FLAT_UNION => Some(l),
            _ => None,
        }
    }

    fn union(&mut self, a: u32, b: u32) -> u32 {
        if a == b || b == 0 {
            return a;
        }
        if a == 0 {
            return b;
        }
        let key = (a.min(b), a.max(b));
        if let Some(&u) = self.unions.get(&key) {
            return u;
        }
        let u = match (self.small(a), self.small(b)) {
            (Some(x), Some(y)) if x.len() + y.len() <= FLAT_UNION => {
                let both = x.union(y);
                self.intern(&both)
            }
            _ => self.push(Set::Union(key.0, key.1)),
        };
        if self.unions.len() >= MAX_UNIONS {
            self.unions.clear();
        }
        self.unions.insert(key, u);
        u
    }

    /// The labels of `set`, its unions walked.
    fn get(&self, set: u32) -> Labels {
        match self.sets.get(set as usize) {
            Some(Set::Flat(l)) => l.clone(),
            Some(Set::Union(..)) => {
                let mut all: Vec<crate::labels::Label> = Vec::new();
                let mut seen = rustc_hash::FxHashSet::default();
                let mut stack = vec![set];
                while let Some(s) = stack.pop() {
                    if !seen.insert(s) {
                        continue;
                    }
                    match self.sets.get(s as usize) {
                        Some(Set::Flat(l)) => all.extend(l.iter().cloned()),
                        Some(Set::Union(x, y)) => {
                            stack.push(*x);
                            stack.push(*y);
                        }
                        None => {}
                    }
                }
                Labels::new(all)
            }
            None => Labels::default(),
        }
    }

    /// Whether every label of `set` is in `of`.
    fn covers(&self, of: u32, set: u32) -> bool {
        if set == 0 || set == of {
            return true;
        }
        let of = self.get(of);
        self.get(set).iter().all(|l| of.contains(l.as_str()))
    }
}

/// A run's labels, when they are on: the hook, the interned sets, and what built-ins running in label mode met.
pub(crate) struct LabelState {
    pub(crate) hook: Arc<LabelHook>,
    /// What `Runtime::derivations` picks, and its hook.
    derive: Option<Arc<Derivations>>,
    table: RefCell<Table>,
    /// What the built-in running in label mode carries (see `Vm::call_labeled`).
    mode: Cell<Mode>,
    /// How many built-ins are running in label mode: outside them, a conversion that meets a labeled value fails
    /// closed instead of collecting its labels.
    depth: Cell<u32>,
    /// The labels a built-in not in label mode read without carrying them (one already running when the run's
    /// first labeled value appeared, or one made while it ran): it fails when it returns (`Vm::checked_native`).
    fault: Cell<u32>,
    /// The labeled value an instruction's conversion met, for `Vm::label_resume` to finish the instruction with.
    signal: Cell<Option<Value>>,
    /// The labels the program's result held as it crossed to the host, for the hook's `DecisionKind::Result`.
    pub(crate) crossed: Cell<u32>,
    /// The frames of built-ins called in label mode, by the sub-op of their `NativeOp::Labeled` frame.
    pub(crate) frames: RefCell<Vec<Option<Wrapped>>>,
    /// Whether the run has held a labeled value: until it does, its built-ins run as they do with labels off
    /// (`Vm::flag_natives`), so turning labels on costs a run that never sees one nothing.
    pub(crate) live: Cell<bool>,
    /// Each built-in's label class, given when it was made (`Vm::classify_natives`).
    pub(crate) classes: RefCell<FxHashMap<Id, FastMath>>,
    /// Each built-in's name as `Decision::detail` gives it, where it was made (`Object.assign`,
    /// `Headers.prototype.get`): one not under a global's own name has its own name.
    pub(crate) names: RefCell<FxHashMap<Id, NameOf>>,
    /// The line and column of each call site a decision was made at, by source and offset: found in the source once.
    sites: RefCell<FxHashMap<(u32, u32), (u32, u32)>>,
    /// How the run ended when the hook answered `Verdict::Abort`: the failure where the decision was, for the outcome.
    pub(crate) aborted: RefCell<Option<crate::Diagnostic>>,
}

/// Where a built-in was made, for its name in `Decision::detail` (`Vm::native_name`).
#[derive(Clone)]
pub(crate) enum NameOf {
    /// A global, by its own name (`parseInt`).
    Global(crate::object::Atom),
    /// A member of a holder `class_of` knows (`Array.prototype`, `push`).
    Member(&'static str, crate::object::Atom),
    /// A member of a global, or of its prototype (`Headers`, `get`).
    Of(crate::object::Atom, bool, crate::object::Atom),
    /// As a saved state says it.
    Text(Box<str>),
}

/// The most call sites `LabelState::sites` remembers; past it, it forgets them all.
const MAX_SITES: usize = 1 << 12;

/// The most bytes one copy-out for the host makes (`Derivation::inputs`, `Derivation::result`): see `Vm::derived_copy`.
pub(crate) const COPY_BYTES: usize = 8 << 20;

/// The most labeled parts text keeps: past it, its labels are on the whole of it (`Vm::joined_parts`). Text joined
/// from the same parted piece many times would otherwise have parts without end, whatever its length.
pub(crate) const MAX_TEXT_PARTS: usize = 1 << 12;

/// What a built-in running in label mode carries, saved and restored around it (`Vm::enter_label_mode`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Mode {
    /// The labels it met where it read a labeled value: its result carries them.
    acc: u32,
    /// The labels of its receiver and arguments as it took them: program code it calls gets them on its receiver and
    /// arguments, and a callback of a labeled array, Map or Set gets them on each element it is given.
    carry: u32,
    /// The built-in, for a decision's detail.
    native: Id,
    /// It changes state its labels can't reach (its receiver's slots, a typed array's bytes, an array's length): a
    /// labeled value it converts asks the hook first (`DecisionKind::Builtin`).
    store: bool,
    /// The labels the hook allowed for its conversions so far.
    allowed: u32,
    /// It runs as `new` of the built-in: its derivation is `new` of its name.
    constructed: bool,
}

impl Mode {
    /// The labels met.
    pub(crate) fn met(&self) -> u32 {
        self.acc
    }
}

/// A built-in's native frame in label mode: the step it runs, the labels its result carries so far, and what each
/// step runs with (`Mode`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Wrapped {
    pub op: crate::native::NativeOp,
    pub sub: u16,
    pub set: u32,
    pub carry: u32,
    pub native: Id,
    pub store: bool,
    pub allowed: u32,
    /// It runs as `new` of the built-in (`Mode::constructed`).
    pub constructed: bool,
    /// While a step runs: the mode it entered from, to restore.
    outer: Mode,
    /// A step runs in label mode (`Vm::labeled_enter`): a frame wrapped while its step ran (`Vm::go_live`) finishes
    /// that step outside it.
    active: bool,
}

impl Wrapped {
    /// A frame's entry as a snapshot saved it (`outer` is a step's only, never saved).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn restored(
        op: crate::native::NativeOp,
        sub: u16,
        set: u32,
        carry: u32,
        native: Id,
        store: bool,
        allowed: u32,
        constructed: bool,
    ) -> Self {
        Wrapped {
            op,
            sub,
            set,
            carry,
            native,
            store,
            allowed,
            constructed,
            outer: Mode::default(),
            active: false,
        }
    }
}

/// The error a conversion outside a label-mode built-in returns for a labeled value: never a program value, caught
/// in `Vm::handle_throw` before anything else sees it.
pub(crate) const SIGNAL: Value = Value::Lbl(SIGNAL_ID);
pub(crate) const SIGNAL_ID: Id = u32::MAX;

impl LabelState {
    pub(crate) fn new(hook: Arc<LabelHook>, derive: Option<Arc<Derivations>>) -> Self {
        LabelState {
            hook,
            table: RefCell::new(Table::new(derive.clone())),
            derive,
            mode: Cell::new(Mode::default()),
            depth: Cell::new(0),
            fault: Cell::new(0),
            signal: Cell::new(None),
            crossed: Cell::new(0),
            frames: RefCell::new(Vec::new()),
            live: Cell::new(false),
            classes: RefCell::new(FxHashMap::default()),
            names: RefCell::new(FxHashMap::default()),
            sites: RefCell::new(FxHashMap::default()),
            aborted: RefCell::new(None),
        }
    }

    pub(crate) fn intern(&self, labels: &Labels) -> u32 {
        self.table.borrow_mut().intern(labels)
    }

    pub(crate) fn union(&self, a: u32, b: u32) -> u32 {
        if a == b || b == 0 {
            return a;
        }
        if a == 0 {
            return b;
        }
        self.table.borrow_mut().union(a, b)
    }

    pub(crate) fn labels(&self, set: u32) -> Labels {
        self.table.borrow().get(set)
    }

    /// Whether every label of `set` is in `of`.
    pub(crate) fn covers(&self, of: u32, set: u32) -> bool {
        self.table.borrow().covers(of, set)
    }

    /// What the label sets take in the heap's size model.
    pub(crate) fn bytes(&self) -> u64 {
        self.table.borrow().bytes
    }

    /// The interned sets, in order, for a snapshot: each its labels, or the two sets it is the union of.
    pub(crate) fn saved_sets(&self) -> Vec<Result<Labels, (u32, u32)>> {
        self.table
            .borrow()
            .sets
            .iter()
            .map(|s| match s {
                Set::Flat(l) => Ok(l.clone()),
                Set::Union(a, b) => Err((*a, *b)),
            })
            .collect()
    }

    /// Restores the interned sets a snapshot saved (`saved_sets`): `false` when a union names a set not made before it.
    pub(crate) fn restore_sets(&self, sets: Vec<Result<Labels, (u32, u32)>>) -> bool {
        let mut t = Table::new(self.derive.clone());
        for s in sets.into_iter().skip(1) {
            let i = t.sets.len() as u32;
            match s {
                Ok(l) => {
                    t.index.entry(l.clone()).or_insert(i);
                    t.push(Set::Flat(l));
                }
                Err((a, b)) if a < i && b < i => {
                    t.push(Set::Union(a, b));
                }
                Err(_) => return false,
            }
        }
        t.unbilled = 0;
        *self.table.borrow_mut() = t;
        true
    }
}

impl Vm {
    /// Whether this run has labels on.
    #[inline]
    pub(crate) fn labels_on(&self) -> bool {
        self.labels.is_some()
    }

    /// The value and label set of the labeled value `id`.
    #[inline]
    pub(crate) fn lbl(&self, id: Id) -> (Value, u32) {
        if (id as usize) < self.heap.len() {
            match &self.heap[id as usize].kind {
                Kind::Labeled { value, set } => return (*value, *set),
                Kind::LabeledText(t) => return (t.value, t.set),
                Kind::LabeledFrom(f) => return (f.value, f.set),
                _ => {}
            }
        }
        (Value::Undef, 0)
    }

    /// Where the labeled parts of `v` are, when it is text the program joined from labeled parts (`LabeledText`).
    pub(crate) fn text_parts(&self, v: &Value) -> Option<&[TextPart]> {
        match v {
            Value::Lbl(id) if (*id as usize) < self.heap.len() => {
                match &self.heap[*id as usize].kind {
                    Kind::LabeledText(t) => Some(&t.parts[..]),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The text `text` with the labels of `set`, its labeled parts where `parts` says (`LabeledText`): `relabel`,
    /// without parts.
    pub(crate) fn labeled_text(
        &mut self,
        text: Value,
        set: u32,
        parts: Option<TextParts>,
    ) -> Value {
        let Some(parts) =
            parts.filter(|p| set != 0 && matches!(text, Value::Str(_)) && self.parts_cover(p, set))
        else {
            return self.relabel(text, set);
        };
        self.go_live();
        self.bill_labels();
        self.charge_heap(crate::heap::ELEMENT_BYTES * parts.len() as u64);
        let t = crate::object::LabeledText {
            value: text,
            set,
            parts,
        };
        Value::Lbl(self.alloc(Obj::new(None, Kind::LabeledText(Box::new(t)))))
    }

    /// Whether `parts` carry every label of `set`: text whose parts leave out a label of the whole (a joined array's
    /// own, a separator nothing joined with) has none, its labels on the whole of it.
    fn parts_cover(&self, parts: &[TextPart], set: u32) -> bool {
        match parts {
            [one] => one.set == set,
            _ => {
                let union = parts.iter().fold(0, |u, p| self.union(u, p.set));
                self.covers(union, set)
            }
        }
    }

    /// `v` with the labels of `set`, remembering the operation that derived it and what that took (`LabeledFrom`,
    /// `Decision::origin`).
    fn labeled_from(
        &mut self,
        v: Value,
        set: u32,
        op: Cow<'static, str>,
        inputs: &[Value],
    ) -> Value {
        let (value, own) = self.unlabel(&v);
        let set = self.union(own, set);
        if set == 0 {
            return value;
        }
        let inputs = crate::object::FromInputs::of(inputs.iter().map(|i| self.unlabel(i)));
        self.go_live();
        self.bill_labels();
        self.charge_heap(crate::heap::ELEMENT_BYTES * inputs.len() as u64 + op.len() as u64);
        let f = crate::object::LabeledFrom {
            value,
            set,
            op,
            inputs,
        };
        Value::Lbl(self.alloc(Obj::new(None, Kind::LabeledFrom(Box::new(f)))))
    }

    /// What derived `v`, when it remembers it (`labeled_from`): the operation, and what it took.
    pub(crate) fn origin_of(&self, v: &Value) -> Option<(&str, &[(Value, u32)])> {
        match v {
            Value::Lbl(id) if (*id as usize) < self.heap.len() => {
                match &self.heap[*id as usize].kind {
                    Kind::LabeledFrom(f) => Some((&*f.op, &*f.inputs)),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The labeled parts of `v` as a host sees them (`LabeledValue::parts`).
    pub(crate) fn host_parts(&self, v: &Value) -> Vec<crate::LabeledPart> {
        self.text_parts(v)
            .unwrap_or_default()
            .iter()
            .map(|p| crate::LabeledPart {
                start: p.start as usize,
                end: p.end as usize,
                labels: self.labels_of(p.set),
            })
            .collect()
    }

    /// `v` without its labels, and its label set (0 when it has none).
    #[inline]
    pub(crate) fn unlabel(&self, v: &Value) -> (Value, u32) {
        match v {
            Value::Lbl(id) => self.lbl(*id),
            v => (*v, 0),
        }
    }

    /// `Vm::map_key` of a labeled key: its value's, its labels met.
    #[cold]
    #[inline(never)]
    pub(crate) fn map_key_of_labeled(&mut self, v: &Value) -> crate::object::MapKey {
        let (inner, set) = self.unlabel(v);
        self.label_seen(set);
        match inner {
            Value::Str(s) => crate::object::MapKey::Str(self.atoms.intern_id(s)),
            _ => self
                .lookup_map_key(&inner)
                .unwrap_or(crate::object::MapKey::Undef),
        }
    }

    /// `Vm::map_entry_key` of a labeled key: kept with its labels, so iterating the Map or Set gives it labeled.
    #[cold]
    #[inline(never)]
    pub(crate) fn map_entry_key_labeled(&mut self, key: crate::object::MapKey, k: Value) -> Value {
        let (_, set) = self.unlabel(&k);
        let e = match key {
            crate::object::MapKey::Str(a) => self.atom_val(a),
            _ => self.unlabel(&k).0,
        };
        self.relabel(e, set)
    }

    /// The value `v` holds, a labeled one's value.
    #[inline]
    pub(crate) fn see_through(&self, v: Value) -> Value {
        match v {
            Value::Lbl(id) => self.lbl(id).0,
            v => v,
        }
    }

    /// The label set of `v` (0 when it has none).
    #[inline]
    pub(crate) fn set_of(&self, v: &Value) -> u32 {
        match v {
            Value::Lbl(id) => self.lbl(*id).1,
            _ => 0,
        }
    }

    pub(crate) fn union(&self, a: u32, b: u32) -> u32 {
        match &self.labels {
            Some(l) => l.union(a, b),
            None => 0,
        }
    }

    /// The labels of set `set`.
    pub(crate) fn labels_of(&self, set: u32) -> Labels {
        match &self.labels {
            Some(l) => l.labels(set),
            None => Labels::default(),
        }
    }

    /// The set of `labels`, interned.
    pub(crate) fn intern_labels(&self, labels: &Labels) -> u32 {
        match &self.labels {
            Some(l) if !labels.is_empty() => l.intern(labels),
            _ => 0,
        }
    }

    /// `v` with the labels of `set` added to its own.
    pub(crate) fn relabel(&mut self, v: Value, set: u32) -> Value {
        if set == 0 || self.labels.is_none() {
            return v;
        }
        let (inner, own) = self.unlabel(&v);
        let set = self.union(own, set);
        if set == own {
            return v;
        }
        if own == 0 {
            self.go_live();
        }
        self.bill_labels();
        Value::Lbl(self.alloc(Obj::new(None, Kind::Labeled { value: inner, set })))
    }

    /// Charges the heap meter with the label sets made since it last did (`Table::unbilled`): a run's labels count
    /// toward `Limits::max_heap_bytes`. Past the most sets a run makes, it ends as out of memory.
    #[inline]
    fn bill_labels(&mut self) {
        let Some(l) = self.labels.as_deref() else {
            return;
        };
        let (n, full) = {
            let mut t = l.table.borrow_mut();
            (std::mem::take(&mut t.unbilled), t.sets.len() > MAX_SETS)
        };
        if n > 0 {
            self.charge_heap(n);
        }
        if full {
            self.out_of_memory();
        }
    }

    /// What the run's label state allocates, for `mem_stats`: its sets, their tables, the frames running in label mode,
    /// the built-ins' classes and names, and the call sites it found.
    pub(crate) fn label_state_bytes(&self) -> usize {
        use crate::mem_stats::{hash_table_bytes, vec_bytes};
        let Some(l) = self.labels.as_deref() else {
            return 0;
        };
        let t = l.table.borrow();
        let labels: usize = t
            .sets
            .iter()
            .map(|s| match s {
                Set::Flat(l) => l.len() * std::mem::size_of::<crate::labels::Label>(),
                Set::Union(..) => 0,
            })
            .sum();
        std::mem::size_of::<LabelState>()
            .saturating_add(vec_bytes(&t.sets))
            .saturating_add(labels)
            .saturating_add(hash_table_bytes::<(Labels, u32)>(t.index.capacity()))
            .saturating_add(hash_table_bytes::<((u32, u32), u32)>(t.unions.capacity()))
            .saturating_add(vec_bytes(&l.frames.borrow()))
            .saturating_add(hash_table_bytes::<(Id, FastMath)>(
                l.classes.borrow().capacity(),
            ))
            .saturating_add(hash_table_bytes::<(Id, NameOf)>(
                l.names.borrow().capacity(),
            ))
            .saturating_add(hash_table_bytes::<((u32, u32), (u32, u32))>(
                l.sites.borrow().capacity(),
            ))
    }

    /// What the run's label sets take, for `heap::measure`.
    pub(crate) fn label_bytes(&self) -> u64 {
        self.labels.as_deref().map_or(0, LabelState::bytes)
    }

    /// The run's first labeled value: from now on its built-ins take their label classes (`flag_natives`), and the
    /// native frames already on the stack (a callback built-in whose callback made it) run in label mode from their
    /// next step. A built-in running on the native stack itself fails closed on a labeled value it reads
    /// (`LabelState::fault`).
    #[inline]
    fn go_live(&mut self) {
        if let Some(l) = &self.labels
            && !l.live.get()
        {
            l.live.set(true);
            self.flag_natives();
            self.wrap_running_frames();
        }
    }

    #[cold]
    #[inline(never)]
    fn wrap_running_frames(&mut self) {
        for fi in 0..self.frames.len() {
            let crate::vm::FrameKind::Native(op, sub) = self.frames[fi].kind else {
                continue;
            };
            if matches!(op, NativeOp::Labeled | NativeOp::EntryPause) {
                continue;
            }
            // The built-in it runs, below its receiver, and whether as `new` of it: what its derivation is named.
            let native = self.frames[fi]
                .base
                .checked_sub(2)
                .and_then(|at| self.frame_slot(fi, at))
                .and_then(|v| v.as_obj())
                .unwrap_or(0);
            let constructed = self.frame_constructs(fi);
            let w = Wrapped::restored(op, sub, 0, 0, native, false, 0, constructed);
            if let Some(at) = self.labeled_slot(w) {
                self.frames[fi].kind = crate::vm::FrameKind::Native(NativeOp::Labeled, at);
            }
        }
    }

    /// Slot `at` of the stack frame `fi` runs on: the run's, or, below a running generator, the one that generator was
    /// resumed from and keeps while it runs.
    pub(crate) fn frame_slot(&self, fi: usize, at: usize) -> Option<Value> {
        let above = self
            .frames
            .get(fi + 1..)?
            .iter()
            .find_map(|f| match f.kind {
                crate::vm::FrameKind::Generator(g, _) => Some(g),
                _ => None,
            });
        let stack = match above {
            None => &self.stack,
            Some(g) => match &self.heap[g as usize].kind {
                Kind::Generator(crate::object::GenState::Running(s)) => &s.stack,
                Kind::AsyncGenerator(a) => match &a.state {
                    crate::object::GenState::Running(s) => &s.stack,
                    _ => return None,
                },
                _ => return None,
            },
        };
        stack.get(at).map(|s| s.get())
    }

    /// Whether native frame `fi` runs `new` of a built-in, as far as the frame says: the steps of `new Map`, `new Set`,
    /// `new WeakMap` or `new WeakSet` filling it from an iterable, or a conversion for a built-in's `new`.
    fn frame_constructs(&self, fi: usize) -> bool {
        match self.frames[fi].kind {
            crate::vm::FrameKind::Native(NativeOp::FillCollection, _) => true,
            crate::vm::FrameKind::Native(NativeOp::Collections, sub) => {
                sub == crate::builtins::sets::WEAK_FILL
            }
            _ => crate::conversion::constructing(self, fi),
        }
    }

    /// A free entry for a labeled frame, `None` past the most a run keeps at once.
    fn labeled_slot(&self, w: Wrapped) -> Option<u16> {
        let l = self.labels.as_deref()?;
        let mut frames = l.frames.borrow_mut();
        let at = match frames.iter().position(Option::is_none) {
            Some(at) => at,
            None if frames.len() <= u16::MAX as usize => {
                frames.push(None);
                frames.len() - 1
            }
            None => return None,
        };
        frames[at] = Some(w);
        u16::try_from(at).ok()
    }

    /// A built-in met a labeled value of `set` where it reads it: in label mode its result carries `set`; a built-in
    /// not in label mode fails when it returns (`LabelState::fault`).
    #[inline]
    pub(crate) fn label_seen(&self, set: u32) {
        if set == 0 {
            return;
        }
        if let Some(l) = &self.labels {
            if l.depth.get() > 0 {
                let mut m = l.mode.get();
                m.acc = l.union(m.acc, set);
                l.mode.set(m);
            } else {
                l.fault.set(l.union(l.fault.get(), set));
            }
        }
    }

    /// The failure of a built-in that read labeled values outside label mode (`label_seen`), taken.
    #[cold]
    #[inline(never)]
    pub(crate) fn take_label_fault(&mut self) -> Option<Value> {
        let l = self.labels.as_deref()?;
        if l.fault.replace(0) == 0 {
            return None;
        }
        Some(self.label_unsupported("This built-in"))
    }

    /// `v` without its labels as the program's result crosses to the host as data: they are collected for the hook's
    /// `DecisionKind::Result` (`result_crossing`).
    /// The run's end the hook asked for (`Verdict::Abort`), taken.
    pub(crate) fn take_label_abort(&self) -> Option<crate::Diagnostic> {
        self.labels
            .as_deref()
            .and_then(|l| l.aborted.borrow_mut().take())
    }

    /// The labels of `set` crossed with the result (`crossed`).
    pub(crate) fn crossed_set(&self, set: u32) {
        if set != 0
            && let Some(l) = &self.labels
        {
            l.crossed.set(l.union(l.crossed.get(), set));
        }
    }

    pub(crate) fn crossed(&self, v: Value) -> Value {
        match v {
            Value::Lbl(id) => {
                let (inner, set) = self.lbl(id);
                if let Some(l) = &self.labels {
                    l.crossed.set(l.union(l.crossed.get(), set));
                }
                inner
            }
            v => v,
        }
    }

    /// The program's result crossed as data, without the labels it held (`crossed`): the hook decides whether it
    /// may (`DecisionKind::Result`).
    #[cold]
    #[inline(never)]
    pub(crate) fn result_crossing(&mut self) -> Result<(), Value> {
        let set = self.take_crossed();
        self.decide(DecisionKind::Result, set, None).map(|_| ())
    }

    /// The labels the result held as it crossed, taken: a call that failed after its result crossed leaves none for the
    /// next one.
    pub(crate) fn take_crossed(&self) -> u32 {
        match &self.labels {
            Some(l) => l.crossed.replace(0),
            None => 0,
        }
    }

    /// A failure or a warning made of a value the run didn't catch, as the host gets it: its text, with the labels of
    /// what it was made from collected as it is written (as `console` writes, `Vm::log_check`). With some, the hook
    /// decides (`DecisionKind::Result`, `detail` `uncaught`); a refusal is what reaches the host instead.
    pub(crate) fn diagnose_crossing<T>(
        &mut self,
        e: &Value,
        mut diagnose: impl FnMut(&mut Vm, &Value) -> T,
    ) -> T {
        let outer = self.enter_label_mode(0, 0, false);
        let (inner, set) = self.unlabel(e);
        self.label_seen(set);
        let d = diagnose(self, &inner);
        let met = self.leave_label_mode(outer).met();
        if met == 0 {
            return d;
        }
        match self.decide(DecisionKind::Result, met, Some("uncaught")) {
            Ok(_) => d,
            Err(refused) => diagnose(self, &refused),
        }
    }

    /// `v` without its labels, which a built-in reads: in label mode they go to its result; outside it the built-in
    /// fails (`label_seen`).
    #[inline(always)]
    pub(crate) fn seen(&self, v: Value) -> Value {
        match v {
            Value::Lbl(id) => self.seen_labeled(id),
            v => v,
        }
    }

    #[cold]
    #[inline(never)]
    fn seen_labeled(&self, id: Id) -> Value {
        let (inner, set) = self.lbl(id);
        self.label_seen(set);
        inner
    }

    /// A conversion met the labeled value `v`: in a built-in running in label mode, `Ok` with the value without its
    /// labels, which go to the built-in's result; elsewhere it fails closed (`label_signal`).
    #[inline]
    pub(crate) fn convert_through(&mut self, v: &Value) -> Result<Value, Value> {
        if self.in_label_mode() {
            let (inner, set) = self.unlabel(v);
            self.allow_store(set)?;
            self.label_seen(set);
            return Ok(inner);
        }
        Err(self.label_signal(*v))
    }

    /// A built-in that changes state its labels can't reach converts a labeled value of `set`: the hook decides
    /// (`DecisionKind::Builtin`, once for each set in a call), before what it makes of the value is kept.
    #[inline]
    fn allow_store(&mut self, set: u32) -> Result<(), Value> {
        let Some(l) = self.labels.as_deref() else {
            return Ok(());
        };
        let m = l.mode.get();
        if !m.store || set == 0 || l.covers(m.allowed, set) {
            return Ok(());
        }
        self.decide_store(m, set)
    }

    #[cold]
    #[inline(never)]
    fn decide_store(&mut self, m: Mode, set: u32) -> Result<(), Value> {
        let name = self.native_name(m.native);
        self.decide(DecisionKind::Builtin, set, Some(&name))?;
        if let Some(l) = self.labels.as_deref() {
            let mut now = l.mode.get();
            now.allowed = l.union(now.allowed, set);
            l.mode.set(now);
        }
        Ok(())
    }

    /// `truthy` of a labeled value's value, its labels seen (`seen`). Apart, so the functions the dispatch loop
    /// inlines never call themselves.
    #[cold]
    #[inline(never)]
    pub(crate) fn truthy_labeled(&self, v: &Value) -> bool {
        self.truthy(&self.seen(*v))
    }

    /// `Vm::truthy_kept` of a labeled value: in a built-in that keeps what it is given, the hook decides first
    /// (`allow_store`); outside label mode the built-in fails (`label_seen`).
    #[cold]
    #[inline(never)]
    pub(crate) fn truthy_kept_labeled(&mut self, v: &Value) -> Result<bool, Value> {
        let (inner, set) = self.unlabel(v);
        if self.in_label_mode() {
            self.allow_store(set)?;
        }
        self.label_seen(set);
        Ok(self.truthy(&inner))
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn type_of_labeled(&self, v: &Value) -> &'static str {
        self.type_of(&self.seen(*v))
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn map_key_labeled(&self, v: &Value) -> Option<crate::object::MapKey> {
        self.lookup_map_key(&self.seen(*v))
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn primitive_labeled(&mut self, v: &Value, hint: crate::ops::Hint) -> Res {
        let inner = self.convert_through(v)?;
        self.primitive_of(&inner, hint)
    }

    /// `strict_eq` (`how` 0), `same_value` (1) or `same_value_zero` (2) of labeled values' values, their labels seen.
    #[cold]
    #[inline(never)]
    pub(crate) fn compare_labeled(&self, a: &Value, b: &Value, how: u8) -> bool {
        let (a, b) = (self.seen(*a), self.seen(*b));
        match how {
            0 => self.strict_eq(&a, &b),
            1 => self.same_value(&a, &b),
            _ => self.same_value_zero(&a, &b),
        }
    }

    /// A labeled key decides which property an operation reaches: the hook is asked (`DecisionKind::Key`), and in a
    /// built-in running in label mode the result carries the key's labels.
    #[cold]
    #[inline(never)]
    pub(crate) fn key_through(&mut self, k: &Value) -> Result<Value, Value> {
        let (inner, set) = self.unlabel(k);
        self.decide(DecisionKind::Key, set, None)?;
        if self.in_label_mode() {
            self.label_seen(set);
        }
        Ok(inner)
    }

    /// Whether a built-in read a labeled value outside label mode (`LabelState::fault`), for `take_label_fault`.
    #[inline(always)]
    pub(crate) fn label_fault_pending(&self) -> bool {
        self.labels.as_deref().is_some_and(|l| l.fault.get() != 0)
    }

    /// Whether the run has held a labeled value (`LabelState::live`): until it does, nothing in it is labeled.
    #[inline(always)]
    pub(crate) fn labels_live(&self) -> bool {
        self.labels.as_deref().is_some_and(|l| l.live.get())
    }

    /// Whether a conversion that meets a labeled value is in a built-in running in label mode, which collects its
    /// labels for its result; elsewhere it fails closed (`label_signal`).
    #[inline]
    pub(crate) fn in_label_mode(&self) -> bool {
        self.labels.as_deref().is_some_and(|l| l.depth.get() > 0)
    }

    /// Enters a built-in running in label mode (`Mode`): the labels it meets are collected from nothing, until
    /// `leave_label_mode` gives back its mode and restores the outer one.
    pub(crate) fn enter_label_mode(&self, carry: u32, native: Id, store: bool) -> Mode {
        self.enter_mode(Mode {
            acc: 0,
            carry,
            native,
            store,
            allowed: 0,
            constructed: false,
        })
    }

    fn enter_mode(&self, m: Mode) -> Mode {
        match &self.labels {
            Some(l) => {
                l.depth.set(l.depth.get() + 1);
                l.mode.replace(m)
            }
            None => Mode::default(),
        }
    }

    pub(crate) fn leave_label_mode(&self, outer: Mode) -> Mode {
        match &self.labels {
            Some(l) => {
                l.depth.set(l.depth.get().saturating_sub(1));
                l.mode.replace(outer)
            }
            None => Mode::default(),
        }
    }

    /// The call a native frame running in label mode makes (`Vm::native_call`): the program function gets the labels the
    /// built-in carries on its receiver and arguments (`Mode::carry`), before its frame takes them.
    #[cold]
    #[inline(never)]
    pub(crate) fn carry_into_call(&mut self, fpos: usize, argc: usize) {
        let carry = match self.labels.as_deref() {
            Some(l) if l.depth.get() > 0 => {
                let m = l.mode.get();
                l.union(m.carry, m.acc)
            }
            _ => 0,
        };
        if carry == 0 || self.is_builtin(&self.stack[fpos].get()) {
            return;
        }
        for i in fpos + 1..fpos + 2 + argc {
            let v = self.relabel(self.stack[i].get(), carry);
            self.stack[i] = Slot::pack(v);
        }
    }

    /// What a built-in running in label mode calls (`Vm::call`: a program function, a getter, a host function) runs
    /// outside label mode, as the program does, with the built-in's labels on its receiver and arguments
    /// (`Mode::carry`).
    #[cold]
    #[inline(never)]
    pub(crate) fn call_from_label_mode(&mut self, f: &Value, this: Value, args: &[Value]) -> Res {
        // Another built-in runs in its own label mode, and gives back what it is given as it is.
        if self.is_builtin(f) {
            return self.call_direct(f, this, args);
        }
        let (depth, m) = match self.labels.as_deref() {
            Some(l) => (l.depth.replace(0), l.mode.replace(Mode::default())),
            None => (0, Mode::default()),
        };
        // What the built-in has read so far may be what it calls the program with (an element's `toString`).
        let carry = self.union(m.carry, m.acc);
        let this = self.relabel(this, carry);
        let args: Vec<Value> = args.iter().map(|a| self.relabel(*a, carry)).collect();
        let r = self.call(f, this, &args);
        if let Some(l) = self.labels.as_deref() {
            l.depth.set(depth);
            l.mode.set(m);
        }
        r
    }

    /// A conversion met the labeled value `v` where its labels can't go: `SIGNAL`, for `Vm::handle_throw` to finish the
    /// instruction with `v` (`label_resume`), or to fail it.
    #[cold]
    #[inline(never)]
    pub(crate) fn label_signal(&self, v: Value) -> Value {
        if let Some(l) = &self.labels {
            l.signal.set(Some(v));
        }
        SIGNAL
    }

    /// Takes the labeled value of the last `label_signal`.
    pub(crate) fn take_signal(&self) -> Option<Value> {
        self.labels.as_deref().and_then(|l| l.signal.take())
    }

    /// Asks the hook about a decision of `kind` on a value of label set `set`: `Err` is the failure to throw, `Some`
    /// the answer the hook gave (`Decision::answer`).
    #[cold]
    #[inline(never)]
    pub(crate) fn decide(
        &mut self,
        kind: DecisionKind,
        set: u32,
        detail: Option<&str>,
    ) -> Result<Option<bool>, Value> {
        self.decide_on(kind, set, detail, None)
    }

    /// `decide` about the value `value`, which the hook may look at (`Decision::value`).
    pub(crate) fn decide_on(
        &mut self,
        kind: DecisionKind,
        set: u32,
        detail: Option<&str>,
        value: Option<Value>,
    ) -> Result<Option<bool>, Value> {
        let Some(state) = self.labels.as_deref() else {
            return Ok(None);
        };
        if set == 0 {
            return Ok(None);
        }
        let labels = state.labels(set);
        let hook = state.hook.clone();
        let site = self.call_location();
        let location = site.and_then(|s| self.site_line_col(s));
        let module = site
            .filter(|s| !s.is_program())
            .and_then(|s| self.module_sources().get(s.source() as usize - 1))
            .map(|m| m.name.clone());
        let decision = Decision {
            kind,
            labels: &labels,
            location,
            module: module.as_deref(),
            detail,
            vm: Some(self),
            value,
        };
        let takes = decision.takes_answer();
        match hook(&decision) {
            Ok(Verdict::Take(answer)) if takes => Ok(Some(answer)),
            Ok(Verdict::Allow | Verdict::Take(_)) => Ok(None),
            Ok(Verdict::Abort(f)) => Err(self.label_abort(f, site)),
            Err(f) => Err(self.label_failure(f, site)),
        }
    }

    /// The run ends where a decision or a derivation is (`Verdict::Abort`, `Derived::Abort`): no handler takes it
    /// (`Vm::fatal`), and the outcome is the failure, located there.
    fn label_abort(&mut self, f: Failure, site: Option<crate::bytecode::CallSite>) -> Value {
        let kind = crate::DiagnosticKind::named(&f.kind);
        let message = f.message.to_string();
        let e = self.label_failure(f, site);
        if self.fatal.is_none() {
            self.fatal = Some((kind, message));
            // As an uncaught refusal would reach the host: its message, the stack where the decision was, its
            // location and suggestions.
            let code = self.code.clone();
            let d = crate::run::diagnose_plain(self, &e, &code);
            if let Some(l) = self.labels.as_deref() {
                *l.aborted.borrow_mut() = Some(d);
            }
            self.stop_soon();
        }
        e
    }

    /// Whether a value an operation derives with the labels of `set` asks the derivation hook: one of them is a label
    /// the host picked (`Runtime::derivations`).
    #[inline]
    pub(crate) fn derives(&self, set: u32) -> bool {
        set != 0
            && self
                .labels
                .as_deref()
                .is_some_and(|l| l.derive.is_some() && l.table.borrow().picked(set))
    }

    /// Whether a run asks about derivations at all (`Runtime::derivations`): a built-in keeps what it took for them.
    #[inline]
    pub(crate) fn derivations_on(&self) -> bool {
        self.labels.as_deref().is_some_and(|l| l.derive.is_some())
    }

    /// What operation `op` derived from labeled values (`inputs`, as it took them): `r` with the labels of `set`, once
    /// the derivation hook allows it, or what the hook gives in its place (`Runtime::derivations`). `Err` is what the
    /// hook throws there, or the end of the run.
    #[inline]
    pub(crate) fn derived(
        &mut self,
        op: &'static str,
        inputs: &[Value],
        r: Value,
        set: u32,
    ) -> Res {
        if !self.derives(set) {
            return Ok(self.relabel(r, set));
        }
        self.ask_derivation(Cow::Borrowed(op), inputs, r, set, None)
    }

    /// `derived` of text joined from labeled parts, which says where they are (`labeled_text`).
    pub(crate) fn derived_text(
        &mut self,
        op: &'static str,
        inputs: &[Value],
        r: Value,
        set: u32,
        parts: Option<TextParts>,
    ) -> Res {
        if !self.derives(set) {
            return Ok(self.labeled_text(r, set, parts));
        }
        self.ask_derivation(Cow::Borrowed(op), inputs, r, set, parts)
    }

    #[cold]
    #[inline(never)]
    fn ask_derivation(
        &mut self,
        op: Cow<'static, str>,
        inputs: &[Value],
        r: Value,
        set: u32,
        parts: Option<TextParts>,
    ) -> Res {
        let Some(derive) = self.labels.as_deref().and_then(|l| l.derive.clone()) else {
            return Ok(self.labeled_text(r, set, parts));
        };
        let labels = self.labels_of(set);
        let site = self.call_location();
        let location = site.and_then(|s| self.site_line_col(s));
        let module = site
            .filter(|s| !s.is_program())
            .and_then(|s| self.module_sources().get(s.source() as usize - 1))
            .map(|m| m.name.clone());
        let answer = (derive.hook)(&crate::labels::Derivation {
            op: &op,
            labels: &labels,
            location,
            module: module.as_deref(),
            vm: self,
            inputs,
            result: self.see_through(r),
        });
        match answer {
            // Text keeps where its parts are; anything else, what made it.
            Ok(Derived::Allow) if parts.is_none() => Ok(self.labeled_from(r, set, op, inputs)),
            Ok(Derived::Allow) => Ok(self.labeled_text(r, set, parts)),
            Ok(Derived::Give(v)) => crate::host::given_from_host(self, v),
            Ok(Derived::Abort(f)) => Err(self.label_abort(f, site)),
            Err(f) => Err(self.label_failure(f, site)),
        }
    }

    /// A value a derivation took or gave, copied out for the hook (`Derivation::inputs`) without calling the program
    /// or changing the run: what isn't data (a symbol, a bigint) is undefined, a function a marker, an object its own
    /// enumerable data properties. What is deeper than the run's `max_value_depth` (64 at most) is undefined, and so is
    /// what is past `left` bytes (`COPY_BYTES` for one copy-out), each value counted with its text: a value that shares
    /// its parts is copied in each place it is, so its copy can be far larger than it.
    pub(crate) fn derived_copy(&self, v: &Value, depth: u32, left: &mut usize) -> crate::HostValue {
        use crate::HostValue;
        let Some(rest) = left.checked_sub(std::mem::size_of::<HostValue>()) else {
            *left = 0;
            return HostValue::Undefined;
        };
        *left = rest;
        match v {
            Value::Undef | Value::Uninit | Value::Sym(_) | Value::Big(_) => HostValue::Undefined,
            Value::Null => HostValue::Null,
            Value::Bool(b) => HostValue::Bool(*b),
            Value::Num(n) => HostValue::Number(*n),
            Value::Token(t) => HostValue::Token(*t),
            Value::Str(s) => {
                let text = self.text(*s);
                let Some(rest) = left.checked_sub(text.len()) else {
                    *left = 0;
                    return HostValue::Undefined;
                };
                *left = rest;
                HostValue::String(crate::HostString::from_run_text(text))
            }
            Value::Lbl(id) => {
                let (inner, set) = self.lbl(*id);
                let copy = self
                    .derived_copy(&inner, depth, left)
                    .labeled(self.labels_of(set));
                copy.with_parts(self.host_parts(v))
            }
            Value::Obj(_)
                if depth as usize >= self.limits.max_value_depth.map_or(64, |d| d.min(64)) =>
            {
                HostValue::Undefined
            }
            Value::Obj(id) => {
                let o = &self.heap[*id as usize];
                if o.is_callable() {
                    return HostValue::FunctionMarker;
                }
                if let Kind::Array(items) = &o.kind {
                    let mut out = Vec::new();
                    for &s in items {
                        if *left == 0 {
                            break;
                        }
                        out.push(if s.is_uninit() {
                            // A hole counts as the slot it takes.
                            *left = left.saturating_sub(std::mem::size_of::<Option<HostValue>>());
                            None
                        } else {
                            Some(self.derived_copy(&s.get(), depth + 1, left))
                        });
                    }
                    return HostValue::Array(out);
                }
                let mut fields: Vec<(crate::object::Atom, Value)> = o
                    .props
                    .iter(&self.shapes)
                    .filter(|p| {
                        p.key > crate::strings::SYM_LAST
                            && p.flags & crate::object::ENUMERABLE != 0
                            && p.flags & crate::object::ACCESSOR == 0
                    })
                    .map(|p| (p.key, p.value()))
                    .collect();
                // Integer keys first, ascending, as an object's own keys are.
                fields.sort_by_key(|(k, _)| self.atoms.index(*k).map_or(u64::MAX, u64::from));
                let mut out = Vec::new();
                for (k, v) in fields {
                    // A key counts with its text.
                    let text = self.atoms.text(k);
                    let Some(rest) = left.checked_sub(
                        std::mem::size_of::<crate::HostString>().saturating_add(text.len()),
                    ) else {
                        *left = 0;
                        break;
                    };
                    *left = rest;
                    let key = crate::HostString::from_run_text(text);
                    out.push((key, self.derived_copy(&v, depth + 1, left)));
                }
                HostValue::Object(out)
            }
        }
    }

    /// The line and column of call site `s`, from its source once (`LabelState::sites`).
    fn site_line_col(&self, s: crate::bytecode::CallSite) -> Option<(u32, u32)> {
        let key = (s.source(), s.offset());
        let state = self.labels.as_deref()?;
        if let Some(lc) = state.sites.borrow().get(&key) {
            return Some(*lc);
        }
        let (offset, line_offset, code) = self.call_site_code(Some(s))?;
        let lc = crate::run::line_col_with_offset(&code, offset, line_offset);
        let mut sites = state.sites.borrow_mut();
        if sites.len() >= MAX_SITES {
            sites.clear();
        }
        sites.insert(key, lc);
        Some(lc)
    }

    /// A failure of the hook as the program receives it: as a host function's (`Host.fail`), located at the decision.
    fn label_failure(&mut self, f: Failure, site: Option<crate::bytecode::CallSite>) -> Value {
        let e = crate::host::failure_value(
            self,
            crate::DiagnosticKind::named(&f.kind),
            f.message,
            f.suggestions,
        );
        if let (Value::Obj(id), Some(s)) = (e, site) {
            self.host_failure_stack(id, s.offset(), s.source(), None);
        }
        e
    }

    /// The error a run with labels throws where an operation has no label semantics and no hook to ask.
    #[cold]
    #[inline(never)]
    pub(crate) fn label_unsupported(&mut self, what: &str) -> Value {
        let msg = format!("{what} doesn't take a labeled value.");
        let p = self.realm.type_error_proto;
        self.failure(p, &msg, crate::DiagnosticKind::InvalidDataValue)
    }
}

// ---------- instructions ----------

impl Vm {
    /// An instruction's slow path (`op_slow`) on labeled operands: the operation on their values, its result carrying
    /// all their labels. A comparison that decides a jump asks the hook first and decides on the values.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn labeled_op(
        &mut self,
        code: u8,
        a0: Value,
        b0: Value,
        c0: Value,
        d0: Value,
        extra: u32,
        extra2: u32,
    ) -> Res {
        use crate::conversion::code::*;
        // A fused instruction is its operations one after the other, each deriving its own result.
        if matches!(code, ADD_MUL | MUL_ADD | SUB_MUL | MUL_SUB | DOT2) && self.derivations_on() {
            return self.labeled_fused(code, a0, b0, c0, d0);
        }
        let (a, sa) = self.unlabel(&a0);
        let (b, sb) = self.unlabel(&b0);
        let (c, sc) = self.unlabel(&c0);
        let (d, sd) = self.unlabel(&d0);
        let set = self.union(self.union(sa, sb), self.union(sc, sd));
        self.no_program_conversion(&[a, b, c, d])?;
        let op = op_name(code, extra, extra2);
        let inputs: &[Value] = match code {
            NEG | TO_NUMBER | BIT_NOT | INC | DEC | TO_STR | INC_LOCAL | FOR_LOOP_INC => &[a0],
            _ => &[a0, b0],
        };
        if matches!(code, JUMP_UNLESS | FOR_LOOP_CMP) {
            // A comparison asked about as a derivation gives the value the jump then branches on.
            if self.derives(set) {
                let r = self.op_slow(code, a, b, c, d, extra, extra2)?;
                let r = self.derived(op, inputs, r, set)?;
                return self
                    .branch_labeled(r, DecisionKind::Branch)
                    .map(Value::Bool);
            }
            if let Some(answer) = self.decide(DecisionKind::Branch, set, None)? {
                return Ok(Value::Bool(answer));
            }
            return self.op_slow(code, a, b, c, d, extra, extra2);
        }
        // A conversion that gives the value back as it is (a template's part that is text, `+` of a number) derives
        // nothing new.
        // `++` and `--` convert with ToNumeric, which gives a BigInt back as it is too.
        if matches!(
            (code, a),
            (TO_STR, Value::Str(_)) | (TO_NUMBER, Value::Num(_))
        ) || (code == TO_NUMBER && extra != 2 && matches!(a, Value::Big(_)))
        {
            return Ok(a0);
        }
        let r = self.op_slow(code, a, b, c, d, extra, extra2)?;
        // `+` of text: where the labeled parts of what it joins are.
        if op == "+" && inputs.len() == 2 && matches!(r, Value::Str(_)) {
            let parts = self.joined_parts(&[a0, b0], &r);
            return self.derived_text(op, inputs, r, set, parts);
        }
        self.derived(op, inputs, r, set)
    }

    /// A fused instruction's operations on labeled operands, one at a time: `a + b * c`, `a * b + c`, `a - b * c`,
    /// `a * b - c` and `a * b + c * d`.
    fn labeled_fused(&mut self, code: u8, a: Value, b: Value, c: Value, d: Value) -> Res {
        use crate::conversion::code::*;
        let (mul, add) = (MUL, ADD);
        match code {
            ADD_MUL => {
                let p = self.labeled_step(mul, b, c)?;
                self.labeled_step(add, a, p)
            }
            MUL_ADD => {
                let p = self.labeled_step(mul, a, b)?;
                self.labeled_step(add, p, c)
            }
            SUB_MUL => {
                let p = self.labeled_step(mul, b, c)?;
                self.labeled_step(SUB, a, p)
            }
            MUL_SUB => {
                let p = self.labeled_step(mul, a, b)?;
                self.labeled_step(SUB, p, c)
            }
            _ => {
                let p = self.labeled_step(mul, a, b)?;
                let q = self.labeled_step(mul, c, d)?;
                self.labeled_step(add, p, q)
            }
        }
    }

    /// One binary operation of a fused instruction: labeled when an operand is.
    fn labeled_step(&mut self, code: u8, a: Value, b: Value) -> Res {
        if a.is_lbl() || b.is_lbl() {
            return self.labeled_op(code, a, b, Value::Undef, Value::Undef, 0, 0);
        }
        self.op_slow(code, a, b, Value::Undef, Value::Undef, 0, 0)
    }

    /// `+` with a labeled operand: the sum or concatenation of the values, with their labels.
    #[cold]
    #[inline(never)]
    pub(crate) fn labeled_add(&mut self, a0: Value, b0: Value) -> Res {
        let (a, sa) = self.unlabel(&a0);
        let (b, sb) = self.unlabel(&b0);
        self.no_program_conversion(&[a, b])?;
        let r = self.add(a, b)?;
        let set = self.union(sa, sb);
        let parts = match r {
            Value::Str(_) => self.joined_parts(&[a0, b0], &r),
            _ => None,
        };
        self.derived_text("+", &[a0, b0], r, set, parts)
    }

    /// Where the labeled parts of `joined` are, which is the text of `pieces` one after the other: each labeled piece
    /// is a part, with its labels, or its own parts when it is text joined from them and has no labels of its own
    /// beyond theirs. None when a piece isn't a string, a number, a boolean, null or undefined, or the text doesn't add
    /// up.
    pub(crate) fn joined_parts(&mut self, pieces: &[Value], joined: &Value) -> Option<TextParts> {
        let Value::Str(j) = *joined else {
            return None;
        };
        // Joined text mostly has one labeled part: kept in place until there is a second.
        let mut one: Option<TextPart> = None;
        let mut parts: Vec<TextPart> = Vec::new();
        let mut push = |p: TextPart| match one.take() {
            None if parts.is_empty() => one = Some(p),
            Some(first) => parts.extend([first, p]),
            None => parts.push(p),
        };
        let mut at: u64 = 0;
        let mut count = 0;
        for p in pieces {
            let (inner, set) = self.unlabel(p);
            let len = match inner {
                Value::Str(s) => self.atoms.sref(s).len16() as u64,
                Value::Num(_) | Value::Bool(_) | Value::Null | Value::Undef => {
                    match self.string_of(&inner) {
                        Ok(s) => self.atoms.sref(s).len16() as u64,
                        Err(_) => return None,
                    }
                }
                _ => return None,
            };
            let (start, end) = (at, at + len);
            if set != 0 {
                let own = self.text_parts(p).map(<[TextPart]>::to_vec);
                let covered = own.as_ref().is_some_and(|own| {
                    let union = own.iter().fold(0, |u, q| self.union(u, q.set));
                    self.covers(union, set)
                });
                // Counted before they are kept, so no text keeps more than `MAX_TEXT_PARTS`.
                count += own.as_ref().filter(|_| covered).map_or(1, Vec::len);
                if count > MAX_TEXT_PARTS {
                    return None;
                }
                match own {
                    Some(own) if covered => own.into_iter().for_each(|q| {
                        push(TextPart {
                            start: q.start + start as u32,
                            end: q.end + start as u32,
                            set: q.set,
                        })
                    }),
                    _ => push(TextPart {
                        start: start as u32,
                        end: end as u32,
                        set,
                    }),
                }
            }
            at = end;
        }
        if at != self.atoms.sref(j).len16() as u64 || at > u32::MAX as u64 {
            return None;
        }
        match one {
            Some(p) => Some(TextParts::One(p)),
            None => TextParts::of(parts),
        }
    }

    /// Whether every label of `set` is in `of`.
    fn covers(&self, of: u32, set: u32) -> bool {
        self.labels.as_deref().is_some_and(|l| l.covers(of, set))
    }

    /// Where the labeled parts of what `Array.prototype.join` or `String.prototype.concat` gave are, from what it took
    /// (`inputs`, as they were): `join` of an array's elements, primitive ones, and its separator; `concat` of the
    /// text and its arguments.
    fn join_parts(&mut self, id: Id, inputs: &[Value], joined: &Value) -> Option<TextParts> {
        if self.builtin_own_name(id) == "concat" {
            return self.joined_parts(inputs, joined);
        }
        // A labeled array's labels are on all of what it joins: no part is plain.
        let (receiver, rs) = self.unlabel(inputs.first().unwrap_or(&Value::Undef));
        let (Value::Obj(a), 0) = (receiver, rs) else {
            return None;
        };
        let Kind::Array(items) = &self.heap[a as usize].kind else {
            return None;
        };
        let items: Vec<Value> = items.iter().map(|s| s.get()).collect();
        let sep = match inputs.get(1).copied() {
            None | Some(Value::Undef) => self.str_val(","),
            Some(s) => s,
        };
        let mut pieces = Vec::with_capacity(items.len() * 2);
        for (i, v) in items.into_iter().enumerate() {
            if i > 0 {
                pieces.push(sep);
            }
            // A hole, null or undefined joins as nothing: a labeled one is an empty part.
            let v = match self.unlabel(&v) {
                (Value::Uninit | Value::Undef | Value::Null, 0) => self.str_val(""),
                (Value::Uninit | Value::Undef | Value::Null, set) => {
                    let e = self.str_val("");
                    self.relabel(e, set)
                }
                _ => v,
            };
            pieces.push(v);
        }
        self.joined_parts(&pieces, joined)
    }

    /// A labeled value's conversion to a primitive that would call the program (its own `valueOf` or `toString`)
    /// fails closed: that call would see the value without its labels.
    fn no_program_conversion(&mut self, values: &[Value]) -> Result<(), Value> {
        for v in values {
            if self.operand_calls(v) {
                return Err(self.label_unsupported("A conversion that calls the program"));
            }
        }
        Ok(())
    }

    /// A branch on a labeled value: the hook decides whether it goes on, then the value's truthiness does.
    #[cold]
    #[inline(never)]
    pub(crate) fn branch_labeled(&mut self, v: Value, kind: DecisionKind) -> Result<bool, Value> {
        self.branch_labeled_at(v, kind, None)
    }

    /// `branch_labeled` with a detail for the decision: a built-in's name.
    pub(crate) fn branch_labeled_at(
        &mut self,
        v: Value,
        kind: DecisionKind,
        detail: Option<&str>,
    ) -> Result<bool, Value> {
        let (inner, set) = self.unlabel(&v);
        if let Some(answer) = self.decide_on(kind, set, detail, Some(v))? {
            return Ok(answer);
        }
        Ok(self.truthy(&inner))
    }

    /// Whether a labeled value is nullish, for `??`, `?.` and default values, once the hook allows the decision.
    #[cold]
    #[inline(never)]
    pub(crate) fn nullish_labeled(&mut self, v: Value) -> Result<bool, Value> {
        let (inner, set) = self.unlabel(&v);
        if let Some(answer) = self.decide_on(DecisionKind::Nullish, set, None, Some(v))? {
            return Ok(answer);
        }
        Ok(inner.is_nullish())
    }

    /// Whether the default value applies to the labeled value on top (`JumpIfNotUndef`): once the hook allows the
    /// decision, when its value is undefined, which then replaces it.
    #[cold]
    #[inline(never)]
    pub(crate) fn default_labeled(&mut self) -> Result<bool, Value> {
        let top = self.top();
        let (inner, set) = self.unlabel(&top);
        let answer = self.decide_on(DecisionKind::Nullish, set, None, Some(top))?;
        if answer.unwrap_or(matches!(inner, Value::Undef)) {
            self.stack.pop();
            self.stack.push(Slot::UNDEF);
            return Ok(true);
        }
        Ok(false)
    }

    /// `!` of a labeled value: a labeled boolean, pushed.
    #[cold]
    #[inline(never)]
    pub(crate) fn not_labeled(&mut self, v: Value) -> Result<(), Value> {
        let (inner, set) = self.unlabel(&v);
        let r = Value::Bool(!self.truthy(&inner));
        let r = self.derived("!", &[v], r, set)?;
        self.push(r);
        Ok(())
    }

    /// `typeof` of a labeled value: a labeled string.
    #[cold]
    #[inline(never)]
    pub(crate) fn typeof_labeled(&mut self, v: Value) -> Res {
        let (inner, set) = self.unlabel(&v);
        let t = self.type_of(&inner);
        let t = self.static_str(t);
        self.derived("typeof", &[v], t, set)
    }

    /// Throwing a labeled value: the hook decides, then the value is thrown with its labels.
    #[cold]
    #[inline(never)]
    pub(crate) fn throw_labeled(&mut self, v: Value) -> Result<(), Value> {
        let set = self.set_of(&v);
        self.decide(DecisionKind::Throw, set, None).map(|_| ())
    }

    /// A template literal or `String.raw`-free concatenation (`Concat`) whose parts include labeled strings: the text
    /// of all of them, with all their labels.
    #[cold]
    #[inline(never)]
    pub(crate) fn concat_labeled(&mut self, start: usize) -> Result<(), Value> {
        let v = self.concat_labeled_value(start)?;
        self.push(v);
        Ok(())
    }

    fn concat_labeled_value(&mut self, start: usize) -> Res {
        let parts: Vec<Value> = self.stack[start..].iter().map(|s| s.get()).collect();
        self.stack.truncate(start);
        let mut set = 0;
        let mut ids = Vec::with_capacity(parts.len());
        for p in &parts {
            let (inner, s) = self.unlabel(p);
            set = self.union(set, s);
            match inner {
                Value::Str(id) => ids.push(id),
                other => ids.push(self.string_of(&other)?),
            }
        }
        let len: usize = ids.iter().map(|p| self.atoms.get(*p).len()).sum();
        if len > crate::ops::MAX_STRING_LEN {
            return Err(self.range_error("Invalid string length"));
        }
        let v = self.concat_strs(&ids);
        let text = self.joined_parts(&parts, &v);
        self.derived_text("template", &parts, v, set, text)
    }

    /// An element read with a labeled base or key: the element of the values. A labeled key decides which element
    /// (`DecisionKind::Key`); the element carries the labels of both.
    #[cold]
    #[inline(never)]
    pub(crate) fn get_elem_labeled(&mut self, v: &Value, k: &Value) -> Res {
        let (o, so) = self.unlabel(v);
        let (key, sk) = self.unlabel(k);
        self.decide(DecisionKind::Key, sk, None)?;
        // A string's own member is made of its text whatever its key is before it converts (`s[0n]`, `s[[0]]`): the
        // key converts once, here.
        let (r, own) = match o {
            Value::Str(_) => {
                let a = self.key_of(&key)?;
                (self.get_computed(&o, a, true)?, self.string_own(a))
            }
            _ => (self.get_elem(&o, &key)?, false),
        };
        if self.getter_hit.is_some() {
            return Ok(r);
        }
        let set = self.union(so, sk);
        if own {
            return self.derived("get", &[*v, *k], r, set);
        }
        Ok(self.relabel(r, set))
    }

    /// Whether key `a` of a string is one of its own, which its text decides: `length` or an index.
    pub(crate) fn string_own(&self, a: crate::object::Atom) -> bool {
        a > crate::strings::SYM_LAST && (a == self.names.length || self.atoms.index(a).is_some())
    }

    /// An object spread (`{...v}`) or rest pattern of a labeled value: its value's properties, each carrying its
    /// labels. Program getters would read them without labels, so they fail closed.
    #[cold]
    #[inline(never)]
    pub(crate) fn copy_props_labeled(
        &mut self,
        target: Id,
        v: &Value,
        excluded: &[crate::object::Atom],
    ) -> Result<(), Value> {
        let (inner, set) = self.unlabel(v);
        let Value::Obj(src) = inner else {
            // A labeled string's characters: copied through an object of them, each made of its text, as `s[i]` is.
            let chars = self.new_object();
            self.spread_props(chars, &inner)?;
            for (k, x) in self.own_entries(chars) {
                if !excluded.contains(&k) {
                    let key = self.atom_val(k);
                    let x = self.derived("get", &[*v, key], x, set)?;
                    self.define(target, k, x);
                }
            }
            return Ok(());
        };
        if self.heap[src as usize].flags & crate::object::ACCESSORS != 0 {
            return Err(self.label_unsupported("A spread of an object with getters"));
        }
        if excluded.is_empty() {
            self.spread_props(target, &inner)?;
        } else {
            self.rest_props(target, &inner, excluded)?;
        }
        for (k, _) in self.own_entries(src) {
            if let Some(i) = self.heap[target as usize].props.find(k, &self.shapes) {
                let v = self.heap[target as usize]
                    .props
                    .get_at(i, &self.shapes)
                    .unwrap()
                    .value();
                let v = self.relabel(v, set);
                self.heap[target as usize]
                    .props
                    .set_value_at(i, v, &self.shapes);
            }
        }
        Ok(())
    }

    /// An object literal spread a labeled value into the object on top (`{ ...v }`): what it makes is made of the
    /// value, so it carries its labels, as `Object.keys` labels the array it makes. The object is the literal's only, so
    /// the rest of the literal defines on it through its labels (`Vm::define_target`).
    #[cold]
    #[inline(never)]
    pub(crate) fn label_literal(&mut self, src: &Value) {
        let set = self.set_of(src);
        let v = self.relabel(self.top(), set);
        if let Some(top) = self.stack.last_mut() {
            *top = Slot::pack(v);
        }
    }

    /// The object of a literal a labeled spread labeled (`label_literal`), on top.
    #[inline(always)]
    pub(crate) fn literal_target(&self) -> Option<Id> {
        match self.top() {
            Value::Lbl(id) => self.literal_object(id),
            _ => None,
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn literal_object(&self, id: Id) -> Option<Id> {
        self.lbl(id).0.as_obj()
    }

    /// `{ ...v }` of a labeled value, or into a literal a labeled spread labeled before.
    fn spread_labeled_into_literal(&mut self, src: &Value) -> Result<(), Value> {
        let id = match self.top() {
            Value::Obj(id) => id,
            _ => match self.literal_target() {
                Some(id) => id,
                None => return Ok(()),
            },
        };
        self.spread_props(id, src)?;
        // Its getters are called from a frame, which leaves the object where it is.
        if !std::mem::take(&mut self.entered) && src.is_lbl() {
            self.label_literal(src);
        }
        Ok(())
    }

    /// An op of an object literal a labeled spread labeled, or one that spreads or takes apart a labeled value
    /// (`label_instruction`): as `Vm::run_frames` runs it, on the literal's object, its result labeled.
    fn labeled_literal_op(&mut self, op: crate::bytecode::Op) -> Result<(), Value> {
        use crate::bytecode::Op;
        match op {
            Op::DefineField(a) => {
                let v = self.pop();
                if let Some(id) = self.literal_target() {
                    self.define(id, a, v);
                }
            }
            Op::DefineElem => {
                let v = self.pop();
                let k = self.pop();
                let a = self.key_of(&k)?;
                if let Some(id) = self.literal_target() {
                    self.define(id, a, v);
                }
            }
            Op::DefineAccessor(a, setter) => {
                let f = self.pop();
                if let Some(id) = self.literal_target() {
                    self.define_accessor_half(id, a, setter, f, true);
                }
            }
            Op::DefineAccessorElem(setter) => {
                let f = self.pop();
                let k = self.pop();
                let a = self.key_of(&k)?;
                // A computed key names the function when the literal runs, as `run_frames` names it.
                if let Value::Obj(fid) = f {
                    let shown = match a {
                        0..=crate::strings::SYM_LAST => crate::ops::symbol_shown(a).to_owned(),
                        _ => self.key_text(a),
                    };
                    let name = format!("{} {shown}", if setter { "set" } else { "get" });
                    let nv = self.str_val(&name);
                    let nk = self.names.name;
                    self.heap[fid as usize]
                        .props
                        .insert(nk, nv, 0, &mut self.shapes);
                }
                if let Some(id) = self.literal_target() {
                    self.define_accessor_half(id, a, setter, f, true);
                }
            }
            // The literal is the method's home object itself.
            Op::SetHome(depth) => {
                let n = self.stack.len();
                let f = self.stack[n - 1];
                let home = Slot::pack(self.see_through(self.stack[n - 1 - depth as usize].get()));
                if let Some(fid) = f.obj()
                    && let Kind::Closure(c) = &mut self.heap[fid as usize].kind
                {
                    c.home = home;
                }
            }
            Op::ObjectSpread => {
                let src = self.pop();
                self.spread_labeled_into_literal(&src)?;
            }
            // The rest of a labeled value is made of it: it carries its labels.
            Op::ObjRest(n) => {
                let keys: Vec<Value> = self
                    .stack
                    .drain(self.stack.len() - n as usize..)
                    .map(Slot::get)
                    .collect();
                let src = self.pop();
                let mut excluded = Vec::with_capacity(keys.len());
                for k in &keys {
                    excluded.push(self.key_of(k)?);
                }
                let id = self.new_object();
                self.rest_props(id, &src, &excluded)?;
                // Its getters are called from a frame, which pushes the object.
                if !std::mem::take(&mut self.entered) {
                    let rest = self.relabel(Value::Obj(id), self.set_of(&src));
                    self.push(rest);
                }
            }
            _ => return Err(self.label_unsupported("This operation")),
        }
        Ok(())
    }

    /// Calling a labeled function: the hook decides (`DecisionKind::Callee`), then its value is called.
    #[cold]
    #[inline(never)]
    pub(crate) fn callee_labeled(&mut self, fpos: usize) -> Result<bool, Value> {
        let (inner, set) = self.unlabel(&self.stack[fpos].get());
        self.decide(DecisionKind::Callee, set, None)?;
        self.stack[fpos] = Slot::pack(inner);
        Ok(inner.as_obj().is_some())
    }

    /// `Vm::call_op` with a labeled callee on the stack: the hook decides, then its value is called. Apart, so
    /// `call_op` never calls itself.
    #[cold]
    #[inline(never)]
    pub(crate) fn call_labeled_callee(&mut self, argc: usize) -> Result<bool, Value> {
        let fpos = self.stack.len() - argc - 2;
        if self.callee_labeled(fpos)? {
            return self.call_op(argc);
        }
        self.stack.truncate(fpos);
        Err(self.not_a_function())
    }

    /// `Vm::construct_op` with a labeled callee: as `call_labeled_callee`.
    #[cold]
    #[inline(never)]
    pub(crate) fn construct_labeled_callee(&mut self, argc: usize) -> Result<bool, Value> {
        let fpos = self.stack.len() - argc - 2;
        self.callee_labeled(fpos)?;
        self.construct_op(argc)
    }

    /// The iterator of a labeled value: iterating it is a decision (`DecisionKind::Iterate`), how many times a loop
    /// runs or how long a spread is, but for destructuring, which takes elements by position (a rest element asks in
    /// `Op::IterRest`). Each element it gives carries its labels: the iterator is labeled, and `iter_step_with` labels
    /// what it gives.
    #[cold]
    #[inline(never)]
    pub(crate) fn open_labeled(&mut self, v: &Value, ctx: u8) -> Result<(Value, Value), Value> {
        use crate::bytecode::{ITER_DELEGATE, ITER_DESTRUCTURE, ITER_FOR_AWAIT};
        let (inner, set) = self.unlabel(v);
        if ctx != ITER_DESTRUCTURE {
            self.decide(DecisionKind::Iterate, set, None)?;
        }
        // `yield*` and `for await` hand the iterator to steps that take no labeled one: an iterator of the value's,
        // each value it gives labeled.
        if matches!(ctx, ITER_DELEGATE | ITER_FOR_AWAIT) {
            let labeled = self.label_iterator(&inner, set)?;
            return self.open_record(&labeled, ctx);
        }
        let (it, next) = self.open_record(&inner, ctx)?;
        Ok((self.relabel(it, set), next))
    }

    /// Resolving `p` with a labeled value: a labeled promise or thenable settles it as that one settles, its value or
    /// reason labeled (`Reaction::Relabel`). Calling a labeled thenable's `then` asks the hook first (`Callee`).
    #[cold]
    #[inline(never)]
    pub(crate) fn resolve_labeled(&mut self, p: Id, v: Value) {
        let (inner, set) = self.unlabel(&v);
        let Value::Obj(id) = inner else {
            return self.fulfill(p, v);
        };
        if self.as_promise(&inner).is_some() {
            let q = self.new_promise();
            self.resolve_promise(q, inner);
            return self.perform_then(q, crate::vm::Reaction::Relabel { target: p, set });
        }
        let key = self.names.then;
        if matches!(self.heap[id as usize].kind, Kind::Namespace(_)) {
            return self.fulfill(p, v);
        }
        // A program getter runs from the job (`Undef`), as for any thenable.
        let then = match self.has_program_getter(id, key) {
            true => Value::Undef,
            false => match self.get_obj(id, key) {
                then if self.callable_through(&then) => then,
                _ => return self.fulfill(p, v),
            },
        };
        if let Err(e) = self.decide(DecisionKind::Callee, set, Some("then")) {
            return self.reject(p, e);
        }
        // Its `then`, or the getter of it, gets it labeled.
        let q = self.new_promise();
        self.jobs.push_back(crate::vm::Job::Thenable {
            promise: q,
            thenable: Slot::pack(v),
            then: Slot::pack(then),
        });
        self.perform_then(q, crate::vm::Reaction::Relabel { target: p, set });
    }

    /// The promise `then`, `catch` and `finally` react to, called on a promise reached through labeled values (the
    /// labels they carry, `Mode::carry`): one that settles as it does, its value or reason with those labels.
    #[inline]
    pub(crate) fn reacting_promise(&mut self, p: Id) -> Id {
        let carry = self.labels.as_deref().map_or(0, |l| l.mode.get().carry);
        if carry == 0 {
            return p;
        }
        self.relabeled_promise(p, carry)
    }

    #[cold]
    #[inline(never)]
    fn relabeled_promise(&mut self, p: Id, carry: u32) -> Id {
        let q = self.new_promise();
        let relabel = crate::vm::Reaction::Relabel {
            target: q,
            set: carry,
        };
        self.perform_then(p, relabel);
        q
    }

    /// An iterator of `inner`'s values, each with the labels of `set` (`HelperOp::Label`).
    fn label_iterator(&mut self, inner: &Value, set: u32) -> Result<Value, Value> {
        use crate::bytecode::ITER_FOR_OF;
        let (it, next) = self.open_record(inner, ITER_FOR_OF)?;
        // A built-in iterator's record keeps no `next` (`Vm::record_next`): the helper calls the one it has.
        let next = match next {
            Value::Undef => {
                let nk = self.names.next;
                self.get_calling_value(&it, nk)?
            }
            next => next,
        };
        Ok(crate::builtins::iterator::label_helper(self, it, next, set))
    }

    /// `for await` or an async generator's `yield*` over a labeled value, once the hook allows it (`Iterate`): a
    /// sync iterable's values, each labeled, as an async iterator. A labeled async iterable is not iterated.
    pub(crate) fn open_async_labeled(
        &mut self,
        v: &Value,
        ctx: u8,
        slot: u32,
    ) -> Result<Value, Value> {
        let (inner, set) = self.unlabel(v);
        self.decide(DecisionKind::Iterate, set, None)?;
        if let Value::Obj(id) = inner
            && (self.has_program_getter(id, crate::strings::SYM_ASYNC_ITERATOR)
                || !self
                    .get_obj(id, crate::strings::SYM_ASYNC_ITERATOR)
                    .is_nullish())
        {
            return Err(self.label_unsupported("An async iterator"));
        }
        let labeled = self.label_iterator(&inner, set)?;
        self.get_async_iterator(&labeled, ctx, slot)
    }

    /// A step of a labeled iterator: its iterator's step, with its labels.
    #[cold]
    #[inline(never)]
    pub(crate) fn iter_step_labeled(
        &mut self,
        it: &Value,
        next: Value,
    ) -> Result<Option<Value>, Value> {
        let (inner, set) = self.unlabel(it);
        let next = self.unlabel(&next).0;
        match self.iter_step_with(&inner, next)? {
            Some(v) => self.labeled_item(&inner, v, set).map(Some),
            None => Ok(None),
        }
    }

    /// What iterator `it` of a labeled value gave: with its labels, or, from labeled text, a character made of the
    /// text, as `s[i]` is (`get`, at its index), once the derivation hook allows it.
    pub(crate) fn labeled_item(&mut self, it: &Value, v: Value, set: u32) -> Res {
        if self.derives(set)
            && let Value::Obj(id) = it
            && let Kind::StrIter { s, pos } = self.heap[*id as usize].kind
            && let Value::Str(c) = v
        {
            // The iterator has gone past the character it gave, `pos` a byte of the text: its index is in UTF-16 units.
            let before = (pos as usize).saturating_sub(self.atoms.get(c).len());
            let at = match self.atoms.is_ascii(s) {
                true => before,
                false => self
                    .atoms
                    .get(s)
                    .get(..before)
                    .map_or(0, |t| crate::strings::units_of(t).len()),
            };
            let text = self.relabel(Value::Str(s), set);
            return self.derived("get", &[text, Value::Num(at as f64)], v, set);
        }
        Ok(self.relabel(v, set))
    }

    /// What iterating labeled `src` gave at once (`items`, in order): each with its labels, or, from labeled text,
    /// each character made of the text, as `labeled_item` gives it.
    fn labeled_items(
        &mut self,
        src: &Value,
        items: Vec<Value>,
        set: u32,
    ) -> Result<Vec<Value>, Value> {
        if !(self.derives(set) && matches!(self.unlabel(src).0, Value::Str(_))) {
            return Ok(items.into_iter().map(|v| self.relabel(v, set)).collect());
        }
        let mut at = 0;
        let mut out = Vec::with_capacity(items.len());
        for v in items {
            let len = match v {
                Value::Str(c) => self.atoms.sref(c).len16(),
                _ => 0,
            };
            out.push(self.derived("get", &[*src, Value::Num(at as f64)], v, set)?);
            at += len;
        }
        Ok(out)
    }

    /// An iterator result's labeled `done`: whether the iteration ends is a decision (`DecisionKind::Iterate`), then
    /// the value decides it.
    #[inline]
    pub(crate) fn done_labeled(&mut self, d: Value) -> Result<Value, Value> {
        if !d.is_lbl() {
            return Ok(d);
        }
        self.done_decides(d)
    }

    #[cold]
    #[inline(never)]
    fn done_decides(&mut self, d: Value) -> Result<Value, Value> {
        let (inner, set) = self.unlabel(&d);
        self.decide(DecisionKind::Iterate, set, Some("iterator result done"))?;
        Ok(Value::Bool(self.truthy(&inner)))
    }

    /// A callback's labeled result that decides where a built-in stops (`some`, `every`, the `find` methods, an
    /// iterator's `filter`): a branch (`DecisionKind::Branch`, the built-in in `detail`), answered by the hook or by
    /// the value.
    #[cold]
    #[inline(never)]
    pub(crate) fn callback_decides(&mut self, r: Value, what: &str) -> Result<Value, Value> {
        Ok(Value::Bool(self.branch_labeled_at(
            r,
            DecisionKind::Branch,
            Some(what),
        )?))
    }

    /// A labeled count of what a built-in makes (an argument list's `length`): how many is a decision
    /// (`DecisionKind::Iterate`, the built-in in `detail`); the value without its labels.
    #[inline]
    pub(crate) fn count_labeled(&mut self, n: Value, what: &str) -> Result<Value, Value> {
        if !n.is_lbl() {
            return Ok(n);
        }
        let (inner, set) = self.unlabel(&n);
        self.decide(DecisionKind::Iterate, set, Some(what))?;
        Ok(inner)
    }

    /// `Function.prototype.apply`'s labeled argument list: once the hook allows its length (`DecisionKind::Iterate`),
    /// its elements, each with its labels.
    #[cold]
    #[inline(never)]
    pub(crate) fn apply_list_labeled(&mut self, list: Value) -> Result<Vec<Value>, Value> {
        let (inner, set) = self.unlabel(&list);
        self.decide(DecisionKind::Iterate, set, Some("Function.prototype.apply"))?;
        let items = match inner {
            Value::Undef | Value::Null => Vec::new(),
            Value::Obj(id) if !self.is_namespace(id) => {
                self.reading(|vm| crate::builtins::object::array_like(vm, &Value::Obj(id)))?
            }
            _ => {
                return Err(self
                    .type_error("Function.prototype.apply expects an array-like argument list."));
            }
        };
        Ok(items.into_iter().map(|v| self.relabel(v, set)).collect())
    }

    /// The elements of a labeled iterable spread into the array literal on top, each with its labels.
    #[cold]
    #[inline(never)]
    pub(crate) fn spread_labeled(&mut self, src: &Value) -> Result<(), Value> {
        let (inner, set) = self.unlabel(src);
        // How many elements it adds is the labeled value's length.
        self.decide(DecisionKind::Iterate, set, None)?;
        let items = self.iterate_to_vec(&inner)?;
        let items = self.labeled_items(src, items, set)?;
        if let Value::Obj(id) = self.top() {
            if let Kind::Array(arr) = &self.heap[id as usize].kind
                && arr.len().saturating_add(items.len()) > self.gc.max_array_len as usize
            {
                return Err(self.range_error("Invalid array length"));
            }
            self.charge_heap(items.len() as u64 * crate::heap::ELEMENT_BYTES);
            self.heap.mark_contained_slice(&items);
            if let Kind::Array(arr) = &mut self.heap[id as usize].kind {
                arr.extend(items.into_iter().map(Slot::pack));
            }
        }
        Ok(())
    }

    /// The arguments of a spread call whose argument list a labeled iterable made: their number is the labeled
    /// value's, so the call is a decision (`DecisionKind::Iterate`).
    #[cold]
    #[inline(never)]
    pub(crate) fn spread_args_labeled(&mut self, arr: &Value) -> Result<Vec<Value>, Value> {
        let (inner, set) = self.unlabel(arr);
        self.decide(DecisionKind::Iterate, set, None)?;
        Ok(match &inner {
            Value::Obj(id) => match &self.heap[*id as usize].kind {
                Kind::Array(items) => crate::ops::without_holes(items)
                    .into_iter()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .map(|v| self.relabel(v, set))
                    .collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        })
    }

    /// Locates an error made after its instruction's `throw!` located nothing: at the top frame's instruction.
    #[cold]
    #[inline(never)]
    pub(crate) fn locate_top(&mut self, e: &Value) {
        let Some(f) = self.frames.last() else { return };
        if matches!(f.kind, crate::vm::FrameKind::Native(..)) {
            let fi = self.frames.len() - 1;
            self.locate_native(e, fi);
            return;
        }
        let (func, pc) = (f.func.clone(), f.pc);
        self.locate(e, &func, pc);
    }

    /// Finishes the instruction at `at` of frame `fi`, which met a labeled operand (`v`, when it took it off the stack),
    /// out of the dispatch loop (`Vm::labeled_instruction_at`): the decision it makes asks the hook, then it goes on with
    /// the values, its result labeled. Sets where the frame goes on, and says whether that is a jump back; `Err` is what
    /// it throws.
    #[cold]
    #[inline(never)]
    pub(crate) fn label_instruction(
        &mut self,
        fi: usize,
        at: usize,
        v: Value,
    ) -> Result<bool, Value> {
        use crate::bytecode::Op;
        let func = self.frames[fi].func.clone();
        let base = self.frames[fi].base;
        let Some(&op) = func.code.get(at) else {
            return Err(self.label_unsupported("This operation"));
        };
        self.frames[fi].pc = at + 1;
        let jump = |vm: &mut Vm, t: u32| vm.frames[fi].pc = t as usize;
        match op {
            Op::GetMethod(a, _) => {
                let (inner, set) = self.unlabel(&v);
                match self.op_read(&inner, a)? {
                    crate::accessors::Read::Value(f) => {
                        // A built-in or class method found through the prototype is not the labeled value's own.
                        let own = matches!(inner, Value::Obj(id) if self.has_own(id, a));
                        let f = if own { self.relabel(f, set) } else { f };
                        self.push(f);
                        self.push(v);
                    }
                    crate::accessors::Read::Getter(g) => {
                        self.enter_getter_method(g, v)?;
                    }
                }
            }
            Op::ArraySpread => self.spread_labeled(&v)?,
            Op::DefineField(_)
            | Op::DefineElem
            | Op::DefineAccessor(..)
            | Op::DefineAccessorElem(_)
            | Op::SetHome(_)
            | Op::ObjectSpread
            | Op::ObjRest(_) => self.labeled_literal_op(op)?,
            Op::TypeofGlobal(_) | Op::Typeof => {
                let t = self.typeof_labeled(v)?;
                self.push(t);
            }
            Op::Not => self.not_labeled(v)?,
            // `in`, `instanceof`, `===` and `!==` with a labeled operand: a labeled boolean of their values. A labeled
            // key of `in` decides which property is asked about (`DecisionKind::Key`).
            Op::In | Op::InstanceOf | Op::StrictEq | Op::StrictNe => {
                let (b0, a0) = (self.pop(), self.pop());
                let ((b, sb), (a, sa)) = (self.unlabel(&b0), self.unlabel(&a0));
                let (r, name) = match op {
                    // `k in o`: the key under the object.
                    Op::In => {
                        self.decide(DecisionKind::Key, sa, None)?;
                        (self.has_property(&b, &a)?, "in")
                    }
                    Op::InstanceOf => (self.instance_of(&a, &b)?, "instanceof"),
                    Op::StrictEq => (self.strict_eq(&a, &b), "==="),
                    _ => (!self.strict_eq(&a, &b), "!=="),
                };
                let set = self.union(sa, sb);
                let r = self.derived(name, &[a0, b0], Value::Bool(r), set)?;
                self.push(r);
            }
            // `delete` through a labeled object, or of a labeled key (`DecisionKind::Key`): its answer carries their
            // labels.
            Op::DelProp(a) => {
                let (o, so) = self.unlabel(&v);
                let r = self.delete(&o, a)?;
                let key = self.atom_val(a);
                let r = self.derived("delete", &[v, key], Value::Bool(r), so)?;
                self.push(r);
            }
            Op::DelElem => {
                let (k0, o0) = (self.pop(), self.pop());
                let ((k, sk), (o, so)) = (self.unlabel(&k0), self.unlabel(&o0));
                self.decide(DecisionKind::Key, sk, None)?;
                let a = self.key_of(&k)?;
                let r = self.delete_computed(&o, a, true)?;
                let set = self.union(so, sk);
                let r = self.derived("delete", &[o0, k0], Value::Bool(r), set)?;
                self.push(r);
            }
            Op::Concat(n) => {
                let start = self.stack.len().saturating_sub(n as usize);
                self.concat_labeled(start)?;
            }
            Op::JumpIfFalse(t) => {
                if !self.branch_labeled(v, DecisionKind::Branch)? {
                    jump(self, t);
                    return Ok((t as usize) <= at);
                }
            }
            Op::JumpIfTrue(t) => {
                if self.branch_labeled(v, DecisionKind::Branch)? {
                    jump(self, t);
                    return Ok((t as usize) <= at);
                }
            }
            Op::JumpIfFalseKeep(t) => {
                if self.branch_labeled(self.top(), DecisionKind::Logical)? {
                    self.stack.pop();
                } else {
                    jump(self, t);
                }
            }
            Op::JumpIfTrueKeep(t) => {
                if self.branch_labeled(self.top(), DecisionKind::Logical)? {
                    jump(self, t);
                } else {
                    self.stack.pop();
                }
            }
            Op::JumpIfNotNullishKeep(t) => {
                if self.nullish_labeled(self.top())? {
                    self.stack.pop();
                } else {
                    jump(self, t);
                }
            }
            Op::JumpIfNotUndef(t) => {
                if !self.default_labeled()? {
                    jump(self, t);
                }
            }
            Op::OptChain(t) => {
                if self.nullish_labeled(self.top())? {
                    self.stack.pop();
                    self.push(Value::Undef);
                    jump(self, t);
                }
            }
            Op::OptCall(t) => {
                let n = self.stack.len();
                if self.nullish_labeled(self.stack[n - 2].get())? {
                    self.stack.truncate(n - 2);
                    self.push(Value::Undef);
                    jump(self, t);
                }
            }
            // A spread call's argument list a labeled iterable made: once the hook allows its length, the call again
            // with its elements, each labeled.
            Op::CallSpread | Op::NewSpread => {
                let args = self.spread_args_labeled(&v)?;
                let arr = self.new_array(args);
                self.push(arr);
                self.frames[fi].pc = at;
            }
            Op::Throw => {
                self.throw_labeled(v)?;
                self.thrown = None;
                return Err(v);
            }
            // A rest element (`[a, ...rest] = v`) of a labeled iterator: how long it is is the labeled value's.
            Op::IterRest(slot) => {
                let at_slot = base + slot as usize;
                let it = self.stack[at_slot].get();
                self.decide(DecisionKind::Iterate, self.set_of(&it), None)?;
                let mut items = Vec::new();
                loop {
                    let next = self.stack[at_slot + 1].get();
                    match self.iter_step_with(&it, next) {
                        Ok(Some(v)) => items.push(v),
                        Ok(None) => break,
                        Err(e) => {
                            self.stack[at_slot] = Slot::UNDEF;
                            return Err(e);
                        }
                    }
                }
                self.stack[at_slot] = Slot::UNDEF;
                let a = self.new_array(items);
                self.push(a);
            }
            _ => return Err(self.label_unsupported("This operation")),
        }
        Ok(false)
    }

    /// Finishes the instruction whose conversion met a labeled value and signaled (`label_signal`): a unary operation
    /// on it, done on its value and labeled. Any other instruction fails closed, with an error located there.
    #[cold]
    #[inline(never)]
    pub(crate) fn label_resume(&mut self) -> Result<(), Value> {
        use crate::bytecode::Op;
        use crate::conversion::code;
        let v = self.take_signal().unwrap_or_default();
        let at = self
            .frames
            .last()
            .filter(|f| !matches!(f.kind, crate::vm::FrameKind::Native(..)))
            .and_then(|f| f.func.code.get(f.pc.wrapping_sub(1)).copied());
        let unary = match at {
            Some(Op::ToStr) => Some(code::TO_STR),
            Some(Op::Neg) => Some(code::NEG),
            Some(Op::BitNot) => Some(code::BIT_NOT),
            Some(Op::Inc) => Some(code::INC),
            Some(Op::Dec) => Some(code::DEC),
            Some(Op::ToNumber | Op::ToNumeric) => Some(code::TO_NUMBER),
            _ => None,
        };
        let (Some(c), Value::Lbl(_)) = (unary, v) else {
            return Err(self.label_unsupported("This operation"));
        };
        let extra = match at {
            Some(Op::ToNumber) => 2,
            _ => 0,
        };
        let r = self.labeled_op(c, v, Value::Undef, Value::Undef, Value::Undef, extra, 0)?;
        self.push(r);
        Ok(())
    }
}

// ---------- built-ins ----------

use crate::native::{NativeOp, Step};
use crate::object::FastMath;

/// Where a built-in is, which with its name says what it does with labeled values.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Holder {
    Global,
    StringProto,
    StringCtor,
    NumberProto,
    NumberCtor,
    BooleanProto,
    ArrayProto,
    ArrayCtor,
    ObjectProto,
    ObjectCtor,
    FunctionProto,
    PromiseProto,
    PromiseCtor,
    MapProto,
    SetProto,
    GeneratorProto,
    Math,
    Json,
    Console,
    DateProto,
    DateCtor,
    RegExpProto,
    ErrorProto,
}

/// The label class of the built-in `name` of `holder` (see `FastMath::LabelPure` and the next ones, and
/// `rust/LABELS.md`): what it does with a labeled receiver or argument. One not listed asks the hook.
fn class_of(holder: Holder, name: &str) -> FastMath {
    use FastMath::*;
    use Holder::*;
    match (holder, name) {
        // A Date's setters keep what they are given in the Date, out of its labels' reach.
        (
            DateProto,
            "setTime" | "setMilliseconds" | "setUTCMilliseconds" | "setSeconds" | "setUTCSeconds"
            | "setMinutes" | "setUTCMinutes" | "setHours" | "setUTCHours" | "setDate"
            | "setUTCDate" | "setMonth" | "setUTCMonth" | "setFullYear" | "setUTCFullYear",
        ) => LabelStore,
        (
            DateProto,
            "getTime" | "valueOf" | "toISOString" | "toJSON" | "toString" | "toDateString"
            | "toTimeString" | "toUTCString" | "toGMTString" | "toLocaleString"
            | "toLocaleDateString" | "toLocaleTimeString" | "getTimezoneOffset" | "getFullYear"
            | "getUTCFullYear" | "getMonth" | "getUTCMonth" | "getDate" | "getUTCDate" | "getDay"
            | "getUTCDay" | "getHours" | "getUTCHours" | "getMinutes" | "getUTCMinutes"
            | "getSeconds" | "getUTCSeconds" | "getMilliseconds" | "getUTCMilliseconds",
        ) => LabelPure,
        (DateCtor, "now" | "parse" | "UTC") => LabelPure,
        (RegExpProto, "exec" | "test") => LabelRegExp,
        (RegExpProto, "toString") | (ErrorProto, "toString") => LabelPure,
        (
            Math,
            "random" | "max" | "min" | "hypot" | "abs" | "acos" | "acosh" | "asin" | "asinh"
            | "atan" | "atan2" | "atanh" | "floor" | "ceil" | "round" | "trunc" | "sign" | "sqrt"
            | "cbrt" | "pow" | "cos" | "cosh" | "sin" | "sinh" | "tan" | "tanh" | "log" | "log2"
            | "log10" | "log1p" | "exp" | "expm1" | "f16round" | "fround" | "clz32" | "imul"
            | "sumPrecise",
        ) => LabelPure,
        (
            StringProto,
            "at" | "charAt" | "charCodeAt" | "codePointAt" | "endsWith" | "includes" | "indexOf"
            | "lastIndexOf" | "localeCompare" | "match" | "matchAll" | "normalize" | "padEnd"
            | "padStart" | "repeat" | "search" | "slice" | "split" | "startsWith" | "substring"
            | "substr" | "toLowerCase" | "toUpperCase" | "toLocaleLowerCase" | "toLocaleUpperCase"
            | "toString" | "trim" | "trimStart" | "trimEnd" | "trimLeft" | "trimRight" | "valueOf"
            | "isWellFormed" | "toWellFormed",
        ) => LabelPure,
        (StringProto, "replace" | "replaceAll") => LabelPureNoCallback,
        (StringProto, "concat") | (ArrayProto, "join") => LabelJoin,
        (StringCtor, "fromCharCode" | "fromCodePoint" | "raw") => LabelPure,
        (
            NumberProto,
            "toFixed" | "toPrecision" | "toExponential" | "toString" | "toLocaleString" | "valueOf",
        )
        | (BooleanProto, "toString" | "valueOf") => LabelPure,
        (
            NumberCtor,
            "isInteger" | "isFinite" | "isNaN" | "isSafeInteger" | "parseFloat" | "parseInt",
        ) => LabelPure,
        (
            Global,
            "parseInt" | "parseFloat" | "isNaN" | "isFinite" | "encodeURI" | "encodeURIComponent"
            | "decodeURI" | "decodeURIComponent" | "escape" | "unescape" | "atob" | "btoa"
            | "String" | "Number" | "Boolean" | "Array" | "Object",
        ) => LabelPure,
        (Json, "parse" | "stringify") => LabelPureNoCallback,
        (
            ObjectCtor,
            "keys"
            | "values"
            | "entries"
            | "getOwnPropertyNames"
            | "getPrototypeOf"
            | "is"
            | "hasOwn"
            | "freeze"
            | "seal"
            | "preventExtensions"
            | "isFrozen"
            | "isSealed"
            | "isExtensible",
        ) => LabelPure,
        (ObjectCtor, "assign") => LabelAssign,
        (
            ObjectProto,
            "hasOwnProperty"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "toString"
            | "toLocaleString"
            | "valueOf",
        ) => LabelPure,
        (ArrayCtor, "isArray") => LabelPure,
        (ArrayCtor, "of") => LabelStore,
        (
            ArrayProto,
            "indexOf" | "lastIndexOf" | "includes" | "at" | "slice" | "concat" | "toString"
            | "flat" | "keys" | "values" | "entries" | "toReversed" | "toSpliced" | "with" | "pop"
            | "shift" | "reverse",
        ) => LabelPure,
        (ArrayProto, "push" | "unshift" | "fill" | "splice" | "copyWithin") => LabelStore,
        (
            ArrayProto,
            "forEach" | "map" | "filter" | "reduce" | "reduceRight" | "some" | "every" | "find"
            | "findIndex" | "findLast" | "findLastIndex" | "flatMap",
        ) => LabelIterate,
        (ArrayProto, "sort" | "toSorted") => LabelSort,
        (
            MapProto | SetProto,
            "get" | "set" | "has" | "delete" | "add" | "getOrInsert" | "getOrInsertComputed",
        ) => LabelMapKey,
        (MapProto | SetProto, "clear" | "keys" | "values" | "entries" | "size") => LabelPure,
        (MapProto | SetProto, "forEach") => LabelIterate,
        (
            PromiseCtor,
            "resolve" | "reject" | "all" | "allSettled" | "any" | "race" | "withResolvers" | "try",
        )
        | (PromiseProto, "then" | "catch" | "finally")
        | (GeneratorProto, "next" | "return" | "throw") => LabelStore,
        (FunctionProto, "call" | "apply" | "bind") => LabelInvoke,
        (FunctionProto, "toString") => LabelPure,
        (
            Console,
            "log" | "info" | "debug" | "warn" | "error" | "dir" | "table" | "assert" | "count"
            | "countReset" | "group" | "groupCollapsed" | "groupEnd" | "trace" | "time" | "timeLog"
            | "timeEnd",
        ) => LabelLog,
        _ => LabelHook,
    }
}

impl Vm {
    /// The built-in holders `class_of` knows, as the realm made them, each with what its built-ins' names start with.
    fn known_holders(&self) -> Vec<(Id, Holder, &'static str)> {
        let r = &self.realm;
        let mut holders = vec![
            (r.string_proto, Holder::StringProto, "String.prototype"),
            (r.number_proto, Holder::NumberProto, "Number.prototype"),
            (r.boolean_proto, Holder::BooleanProto, "Boolean.prototype"),
            (r.array_proto, Holder::ArrayProto, "Array.prototype"),
            (r.object_proto, Holder::ObjectProto, "Object.prototype"),
            (
                r.function_proto,
                Holder::FunctionProto,
                "Function.prototype",
            ),
            (r.promise_proto, Holder::PromiseProto, "Promise.prototype"),
            (r.map_proto, Holder::MapProto, "Map.prototype"),
            (r.set_proto, Holder::SetProto, "Set.prototype"),
            (
                r.generator_proto,
                Holder::GeneratorProto,
                "Generator.prototype",
            ),
            (r.std.weak_map, Holder::MapProto, "WeakMap.prototype"),
            (r.std.weak_set, Holder::SetProto, "WeakSet.prototype"),
            (r.std.date, Holder::DateProto, "Date.prototype"),
            (r.std.regexp, Holder::RegExpProto, "RegExp.prototype"),
            (r.error_proto, Holder::ErrorProto, "Error.prototype"),
        ];
        for (name, holder) in [
            ("String", Holder::StringCtor),
            ("Number", Holder::NumberCtor),
            ("Array", Holder::ArrayCtor),
            ("Object", Holder::ObjectCtor),
            ("Promise", Holder::PromiseCtor),
            ("Math", Holder::Math),
            ("JSON", Holder::Json),
            ("console", Holder::Console),
            ("Date", Holder::DateCtor),
        ] {
            if let Some(a) = self.atoms.lookup(name)
                && let Some(Value::Obj(id)) = self.global_map.get(&a)
            {
                holders.push((*id, holder, name));
            }
        }
        holders.retain(|(id, kind, _)| *id != 0 || *kind == Holder::ObjectProto);
        holders
    }

    /// Gives the built-ins just made their label class (`class_of`), from where the realm put them and the names it
    /// gave them: before the program runs (`made` = `None`, every native there is), and as a lazy group is installed
    /// (`made`, the ones it made). A program can't move a built-in elsewhere first and change its class, and a native
    /// made as the program runs (a promise's resolve function) has none: it takes labeled values as they are, and fails
    /// closed on one it converts.
    pub(crate) fn classify_natives(&mut self, made: Option<&rustc_hash::FxHashSet<Id>>) {
        let Some(l) = self.labels.as_deref() else {
            return;
        };
        {
            let wanted = |f: Id| made.is_none_or(|m| m.contains(&f));
            // A native's class is by where it is only under its own name: one put elsewhere, or under another name,
            // by a program (as a restored state may be) asks the hook instead.
            let named = |f: Id, key: crate::object::Atom| {
                wanted(f)
                    && matches!(&self.heap[f as usize].kind, Kind::Native { name, .. } if *name == key)
            };
            let mut classes = l.classes.borrow_mut();
            let mut names = l.names.borrow_mut();
            // A global's own name first: `String` is also `String.prototype.constructor`.
            for (k, v) in &self.global_map {
                if let Value::Obj(f) = v
                    && named(*f, *k)
                {
                    classes
                        .entry(*f)
                        .or_insert_with(|| class_of(Holder::Global, self.atoms.text(*k)));
                    names.entry(*f).or_insert(NameOf::Global(*k));
                }
            }
            for (holder, kind, prefix) in self.known_holders() {
                for p in self.heap[holder as usize].props.iter(&self.shapes) {
                    if let Value::Obj(f) = p.value()
                        && named(f, p.key)
                    {
                        classes
                            .entry(f)
                            .or_insert_with(|| class_of(kind, self.atoms.text(p.key)));
                        names.entry(f).or_insert(NameOf::Member(prefix, p.key));
                    }
                }
            }
            // The others' names, under a global or its prototype as they were made (`Headers.prototype.get`).
            let proto_key = self.names.prototype;
            for (k, v) in &self.global_map {
                let Value::Obj(g) = v else { continue };
                let proto = match self.heap[*g as usize]
                    .props
                    .prop(proto_key, &self.shapes)
                    .map(|p| p.value())
                {
                    Some(Value::Obj(p)) if p != *g => Some(p),
                    _ => None,
                };
                for (holder, of_proto) in [(Some(*g), false), (proto, true)] {
                    let Some(holder) = holder else { continue };
                    for p in self.heap[holder as usize].props.iter(&self.shapes) {
                        if p.flags & crate::object::ACCESSOR == 0
                            && let Value::Obj(f) = p.value()
                            && f != *g
                            && named(f, p.key)
                        {
                            names.entry(f).or_insert(NameOf::Of(*k, of_proto, p.key));
                        }
                    }
                }
            }
            // Every other built-in asks the hook.
            let mut other = |i: Id| {
                if let Kind::Native { f, .. } = &self.heap[i as usize].kind
                    && !std::ptr::fn_addr_eq(*f, crate::host::host_native as crate::vm::NativeFn)
                {
                    classes.entry(i).or_insert(FastMath::LabelHook);
                }
            };
            match made {
                Some(m) => m.iter().for_each(|i| other(*i)),
                None => (0..self.heap.len() as Id).for_each(other),
            }
        }
        self.flag_natives();
    }

    /// The natives of the heap, for `classify_natives` after a restore.
    pub(crate) fn native_ids(&self) -> rustc_hash::FxHashSet<Id> {
        (0..self.heap.len())
            .filter(|i| matches!(self.heap[*i].kind, Kind::Native { .. }))
            .map(|i| i as Id)
            .collect()
    }

    /// Gives every built-in its label class (`classify_natives`), so its calls go through `call_labeled`, once the run
    /// holds a labeled value (`go_live`): then, as a lazy group is installed, and when it is restored. A host function
    /// crosses its labeled arguments itself (`FastMath::LabelHost`).
    pub(crate) fn flag_natives(&mut self) {
        let Some(l) = self.labels.as_deref() else {
            return;
        };
        if !l.live.get() {
            return;
        }
        let classes = l.classes.borrow();
        let mut updates = Vec::new();
        for i in 0..self.heap.len() {
            if let Kind::Native { f, fast, .. } = &self.heap[i].kind
                && !fast.is_label()
            {
                if std::ptr::fn_addr_eq(*f, crate::host::host_native as crate::vm::NativeFn) {
                    updates.push((i, FastMath::LabelHost));
                } else if let Some(c) = classes.get(&(i as Id)) {
                    updates.push((i, *c));
                }
            }
        }
        drop(classes);
        for (i, class) in updates {
            if let Kind::Native { fast, .. } = &mut self.heap[i].kind {
                *fast = class;
            }
        }
    }

    /// The label classes of the run's built-ins, for a snapshot: by native, each class's code.
    pub(crate) fn label_classes(&self) -> Vec<(Id, u8, Option<Box<str>>)> {
        let Some(l) = self.labels.as_deref() else {
            return Vec::new();
        };
        let names = l.names.borrow();
        let mut out: Vec<(Id, u8, Option<Box<str>>)> = l
            .classes
            .borrow()
            .iter()
            .map(|(f, c)| (*f, *c as u8, names.get(f).map(|n| self.name_text(n).into())))
            .collect();
        out.sort_unstable();
        out
    }

    /// Restores the label classes and names a snapshot saved (`label_classes`): `false` when one is not a native's.
    pub(crate) fn restore_label_classes(&mut self, saved: Vec<(Id, u8, Option<String>)>) -> bool {
        let Some(l) = self.labels.as_deref() else {
            return saved.is_empty();
        };
        let mut classes = FxHashMap::default();
        let mut names = FxHashMap::default();
        for (f, code, name) in saved {
            let native = (f as usize) < self.heap.len()
                && matches!(self.heap[f as usize].kind, Kind::Native { .. });
            let Some(c) = FastMath::label_class(code) else {
                return false;
            };
            if !native {
                return false;
            }
            classes.insert(f, c);
            if let Some(name) = name {
                names.insert(f, NameOf::Text(name.into_boxed_str()));
            }
        }
        *l.classes.borrow_mut() = classes;
        *l.names.borrow_mut() = names;
        true
    }

    /// What a built-in's class does with its labeled receiver and arguments (`vals`, the receiver first) before it
    /// runs: the labels it carries (`Mode::carry`, which its result carries too) and whether it changes state its labels
    /// can't reach (`Mode::store`). It may ask the hook, and replaces what it takes without labels.
    fn prepare_labeled(
        &mut self,
        class: FastMath,
        id: Id,
        vals: &mut [Value],
    ) -> Result<(u32, bool), Value> {
        let any = |vm: &Vm, vals: &[Value]| vals.iter().any(|v| vm.set_of(v) != 0);
        let unwrap_all = |vm: &mut Vm, vals: &mut [Value]| {
            let mut set = 0;
            for v in vals.iter_mut() {
                let (inner, s) = vm.unlabel(v);
                set = vm.union(set, s);
                *v = inner;
            }
            set
        };
        // A global or sticky RegExp keeps where it stopped (`lastIndex`), which what it is given then decides.
        let moving =
            |vm: &Vm, v: &Value| matches!(vm.see_through(*v), Value::Obj(r) if vm.regexp_moves(r));
        Ok(match class {
            FastMath::LabelPure | FastMath::LabelPureNoCallback | FastMath::LabelJoin
                if any(self, vals) =>
            {
                // A callback (labeled or not) runs with the values a pure built-in would carry, and a moving RegExp
                // keeps what they make of it: the hook decides first.
                let callback = class == FastMath::LabelPureNoCallback
                    && vals[1..]
                        .iter()
                        .any(|v| self.is_callable(&self.see_through(*v)));
                if callback || vals.iter().any(|v| moving(self, v)) {
                    let name = self.native_name(id);
                    let set = vals.iter().fold(0, |s, v| self.union(s, self.set_of(v)));
                    self.decide(DecisionKind::Builtin, set, Some(&name))?;
                }
                (unwrap_all(self, vals), false)
            }
            FastMath::LabelPure | FastMath::LabelPureNoCallback | FastMath::LabelJoin => (0, false),
            // What it stores keeps its labels; a labeled index or count it converts asks the hook.
            FastMath::LabelStore => (unwrap_all(self, &mut vals[..1]), true),
            // `exec` and `test` of a global or sticky RegExp leave where they stopped in its `lastIndex`.
            FastMath::LabelRegExp => {
                let moves = moving(self, &vals[0]);
                if moves {
                    (unwrap_all(self, &mut vals[..1]), true)
                } else {
                    (unwrap_all(self, vals), false)
                }
            }
            // `Object.assign`: a labeled source is copied with its labels on each value it gives; the target takes
            // them as they are, and a target that converts them (an array's length, a typed array) asks the hook.
            FastMath::LabelAssign => {
                let target = vals.len().min(2);
                let set = unwrap_all(self, &mut vals[..target]);
                for v in vals[target..].iter_mut() {
                    if let Value::Lbl(_) = v {
                        let copy = self.new_object();
                        self.copy_props_labeled(copy, v, &[])?;
                        *v = Value::Obj(copy);
                    }
                }
                (set, true)
            }
            FastMath::LabelInvoke => {
                let (inner, set) = self.unlabel(&vals[0]);
                self.decide(DecisionKind::Callee, set, None)?;
                vals[0] = inner;
                (0, false)
            }
            FastMath::LabelMapKey => {
                let set = unwrap_all(self, &mut vals[..1]);
                let weak = matches!(vals[0], Value::Obj(c)
                    if matches!(self.heap[c as usize].kind, Kind::WeakMap(_) | Kind::WeakSet(_)));
                match vals.get(1).copied() {
                    Some(k) if k.is_lbl() => {
                        let (inner, sk) = self.unlabel(&k);
                        self.decide(DecisionKind::MapKey, sk, None)?;
                        // Which entry is reached depends on the key: what a read gives carries its labels. A key
                        // stored keeps them, so iterating the Map or Set gives it labeled.
                        let name = self.builtin_own_name(id);
                        let stores = matches!(
                            name.as_str(),
                            "set" | "add" | "getOrInsert" | "getOrInsertComputed"
                        );
                        if stores && !weak {
                            (set, false)
                        } else {
                            vals[1] = inner;
                            (self.union(set, sk), false)
                        }
                    }
                    _ => (set, false),
                }
            }
            FastMath::LabelIterate => {
                let (inner, set) = self.unlabel(&vals[0]);
                if set != 0 {
                    self.decide(DecisionKind::Iterate, set, None)?;
                    vals[0] = inner;
                }
                self.labeled_callback(vals)?;
                (set, false)
            }
            FastMath::LabelSort => {
                self.labeled_callback(vals)?;
                let (inner, set) = self.unlabel(&vals[0]);
                let mut all = set;
                if let Value::Obj(a) = inner
                    && let Kind::Array(items) = &self.heap[a as usize].kind
                {
                    let items: Vec<Slot> = items.clone();
                    for &s in &items {
                        all = self.union(all, self.set_of(&s.get()));
                    }
                }
                self.decide(DecisionKind::Sort, all, None)?;
                vals[0] = inner;
                (set, false)
            }
            // `console`: what it writes is checked as it is formatted (`Vm::log_check`). Whether `assert` writes at all
            // is a branch on its condition.
            FastMath::LabelLog => {
                if vals.len() > 1 && vals[1].is_lbl() && self.builtin_own_name(id) == "assert" {
                    vals[1] = self.callback_decides(vals[1], "console.assert")?;
                }
                (0, false)
            }
            _ => {
                if any(self, vals) {
                    let name = self.native_name(id);
                    let set = vals.iter().fold(0, |s, v| self.union(s, self.set_of(v)));
                    self.decide(DecisionKind::Builtin, set, Some(&name))?;
                }
                // A built-in with no label semantics may change anything it is given.
                (unwrap_all(self, vals), true)
            }
        })
    }

    /// A built-in's labeled callback, its first argument: which function it calls is a decision (`DecisionKind::Callee`),
    /// as a call of a labeled function is.
    fn labeled_callback(&mut self, vals: &mut [Value]) -> Result<(), Value> {
        if let Some(cb) = vals.get(1).copied()
            && cb.is_lbl()
        {
            let (f, set) = self.unlabel(&cb);
            if self.is_callable(&f) {
                self.decide(DecisionKind::Callee, set, None)?;
                vals[1] = f;
            }
        }
        Ok(())
    }

    /// Whether a RegExp's `exec` moves its `lastIndex`: it is global or sticky.
    fn regexp_moves(&self, r: Id) -> bool {
        match &self.heap[r as usize].kind {
            Kind::RegExp(re) => re.global() || re.sticky(),
            _ => false,
        }
    }

    /// Whether `f` is a built-in, not the program's code or a host function: one a built-in calls gets what it is
    /// given as it is.
    fn is_builtin(&self, f: &Value) -> bool {
        match f {
            Value::Obj(id) => matches!(self.heap[*id as usize].kind,
                Kind::Native { f, .. } if !std::ptr::fn_addr_eq(f, crate::host::host_native as crate::vm::NativeFn)),
            _ => false,
        }
    }

    /// A built-in's name, for `Decision::detail`: where the runtime made it (`Vm::classify_natives`), or its own.
    pub(crate) fn native_name(&self, id: Id) -> String {
        match self
            .labels
            .as_deref()
            .and_then(|l| l.names.borrow().get(&id).cloned())
        {
            Some(name) => self.name_text(&name),
            None => self.builtin_own_name(id),
        }
    }

    fn name_text(&self, name: &NameOf) -> String {
        let text = |a| self.atoms.text(a);
        match name {
            NameOf::Global(k) => text(*k).to_owned(),
            NameOf::Member(holder, k) => format!("{holder}.{}", text(*k)),
            NameOf::Of(g, false, k) => format!("{}.{}", text(*g), text(*k)),
            NameOf::Of(g, true, k) => format!("{}.prototype.{}", text(*g), text(*k)),
            NameOf::Text(t) => t.to_string(),
        }
    }

    /// A built-in's own name, as its `name` says.
    fn builtin_own_name(&self, id: Id) -> String {
        if (id as usize) < self.heap.len()
            && let Kind::Native { name, .. } = &self.heap[id as usize].kind
        {
            return self.atoms.text(*name).to_owned();
        }
        String::new()
    }

    /// `console` is about to write a message: one formatted from labeled values (the labels its built-in met) is
    /// written once the hook allows it (`DecisionKind::Builtin`, `console.<method>`); the message carries no labels.
    #[inline]
    pub(crate) fn log_check(&mut self) -> Result<(), Value> {
        let Some(l) = self.labels.as_deref() else {
            return Ok(());
        };
        if l.depth.get() == 0 {
            return match self.take_label_fault() {
                Some(e) => Err(e),
                None => Ok(()),
            };
        }
        let m = l.mode.get();
        if m.acc == 0 {
            return Ok(());
        }
        l.mode.set(Mode { acc: 0, ..m });
        let name = self.native_name(m.native);
        self.decide(DecisionKind::Builtin, m.acc, Some(&name))
            .map(|_| ())
    }

    /// A built-in's call in a run with labels on, its callee, receiver and arguments on the stack from `fpos` (see
    /// `flag_natives`): its class's work on labeled ones, then the call, in label mode: its result, or the frame it
    /// pushed, carries the labels it took and those it met.
    #[cold]
    #[inline(never)]
    pub(crate) fn call_labeled(
        &mut self,
        class: FastMath,
        id: Id,
        fpos: usize,
        argc: usize,
    ) -> Result<bool, Value> {
        let Kind::Native { f, .. } = self.heap[id as usize].kind else {
            return Err(self.label_unsupported("This call"));
        };
        if class == FastMath::LabelHost {
            return self.call_native_dispatch(f, id, fpos, argc);
        }
        let mut vals: Vec<Value> = self.stack[fpos + 1..].iter().map(|s| s.get()).collect();
        // What it took, for the derivation hook, and for where the parts of what `join` joins are.
        let inputs = match self.derivations_on() || class == FastMath::LabelJoin {
            true => vals.clone(),
            false => Vec::new(),
        };
        let (carry, store) = match self.prepare_labeled(class, id, &mut vals) {
            Ok(p) => p,
            Err(e) => {
                self.stack.truncate(fpos);
                return Err(e);
            }
        };
        for (i, v) in vals.iter().enumerate() {
            self.stack[fpos + 1 + i] = Slot::pack(*v);
        }
        let outer = self.enter_label_mode(carry, id, store);
        let r = self.call_native_dispatch(f, id, fpos, argc);
        let m = self.leave_label_mode(outer);
        let set = self.union(carry, m.acc);
        match r {
            Ok(false) => {
                if set != 0 {
                    let v = self.pop();
                    let parts = match class {
                        FastMath::LabelJoin => self.join_parts(id, &inputs, &v),
                        _ => None,
                    };
                    let v = self.native_derived(id, false, &inputs, v, set, parts)?;
                    self.push(v);
                }
                Ok(false)
            }
            Ok(true) => {
                self.wrap_frame(
                    set,
                    Mode {
                        carry,
                        native: id,
                        store,
                        ..m
                    },
                )?;
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    /// `call_labeled` for a built-in called from native code (`Vm::call`): the result.
    #[cold]
    #[inline(never)]
    pub(crate) fn call_labeled_slice(
        &mut self,
        class: FastMath,
        f: crate::vm::NativeFn,
        id: Id,
        this: Value,
        args: &[Value],
    ) -> Res {
        let mut vals = Vec::with_capacity(args.len() + 1);
        vals.push(this);
        vals.extend_from_slice(args);
        let inputs = match self.derivations_on() || class == FastMath::LabelJoin {
            true => vals.clone(),
            false => Vec::new(),
        };
        let (carry, store) = if class == FastMath::LabelHost {
            (0, false)
        } else {
            self.prepare_labeled(class, id, &mut vals)?
        };
        if self.native_depth >= crate::vm::MAX_NATIVE_DEPTH {
            return Err(self.range_error("Maximum call stack size exceeded"));
        }
        self.native_depth += 1;
        self.host.meter.counted = false;
        self.reads.fault = None;
        let outer = self.enter_label_mode(carry, id, store);
        let r = f(self, vals[0], &vals[1..], id);
        let m = self.leave_label_mode(outer);
        let r = self.checked_native(r);
        let set = self.union(carry, m.acc);
        // The frame it pushed runs in label mode step by step, never while the program runs.
        if self.entered {
            let r = match self.wrap_frame(
                set,
                Mode {
                    carry,
                    native: id,
                    store,
                    ..m
                },
            ) {
                Ok(()) => self.drive_entered(false),
                Err(e) => Err(e),
            };
            self.native_depth -= 1;
            return r;
        }
        self.native_depth -= 1;
        self.host.meter.bytecode = false;
        let r = r?;
        let parts = match class {
            FastMath::LabelJoin if set != 0 => self.join_parts(id, &inputs, &r),
            _ => None,
        };
        self.native_derived(id, false, &inputs, r, set, parts)
    }

    /// `new` of a built-in in a run with labels on: as `call_labeled`, its arguments taken by its class.
    #[cold]
    #[inline(never)]
    pub(crate) fn construct_labeled(
        &mut self,
        class: FastMath,
        f: crate::vm::NativeFn,
        id: Id,
        args: Vec<Value>,
    ) -> Result<bool, Value> {
        let mut vals = Vec::with_capacity(args.len() + 1);
        vals.push(Value::Undef);
        vals.extend(args);
        let inputs = match self.derivations_on() {
            true => vals.clone(),
            false => Vec::new(),
        };
        let (carry, store) = self.prepare_labeled(class, id, &mut vals)?;
        let args = &vals[1..];
        self.host.meter.counted = false;
        self.convert_ok = true;
        self.reads.fault = None;
        let outer = self.enter_label_mode(carry, id, store);
        let r = f(self, Value::Uninit, args, id);
        let m = self.leave_label_mode(outer);
        let r = self.checked_native(r);
        let set = self.union(carry, m.acc);
        let mode = Mode {
            carry,
            native: id,
            store,
            constructed: true,
            ..m
        };
        self.convert_ok = false;
        if self.convert_req.is_some() {
            self.convert_native(id, Value::Uninit, args, false, true)?;
            self.wrap_frame(set, mode)?;
            return Ok(true);
        }
        if std::mem::take(&mut self.entered) {
            self.wrap_frame(set, mode)?;
            return Ok(true);
        }
        self.host.meter.bytecode = false;
        let r = r?;
        let v = self.native_derived(id, true, &inputs, r, set, None)?;
        self.push(v);
        Ok(false)
    }

    /// What built-in `id` gave (`new` of it with `constructed`), from what it took (`inputs`): with the labels of
    /// `set`, once the derivation hook allows it (`derived`). A built-in another built-in calls doesn't ask: the outer
    /// one asks for its own result.
    #[allow(clippy::too_many_arguments)]
    fn native_derived(
        &mut self,
        id: Id,
        constructed: bool,
        inputs: &[Value],
        v: Value,
        set: u32,
        parts: Option<TextParts>,
    ) -> Res {
        if !self.derives(set) || self.in_label_mode() {
            return Ok(self.labeled_text(v, set, parts));
        }
        let name = match constructed {
            true => format!("new {}", self.native_name(id)),
            false => self.native_name(id),
        };
        self.ask_derivation(Cow::Owned(name), inputs, v, set, parts)
    }

    /// Makes the native frame a built-in just pushed run in label mode (`NativeOp::Labeled`), its result to carry
    /// `set` and the labels its steps meet, each step in `mode`. A frame of another kind can't carry labels: with some
    /// to carry, it fails.
    pub(crate) fn wrap_frame(&mut self, set: u32, mode: Mode) -> Result<(), Value> {
        let Some(state) = self.labels.as_deref() else {
            return Ok(());
        };
        let kind = self.frames.last().map(|f| f.kind);
        match kind {
            Some(crate::vm::FrameKind::Native(NativeOp::Labeled, sub)) => {
                if let Some(Some(w)) = state.frames.borrow_mut().get_mut(sub as usize) {
                    w.set = state.union(w.set, set);
                }
                Ok(())
            }
            Some(crate::vm::FrameKind::Native(op, sub)) => {
                let w = Wrapped::restored(
                    op,
                    sub,
                    set,
                    mode.carry,
                    mode.native,
                    mode.store,
                    mode.allowed,
                    mode.constructed,
                );
                let Some(at) = self.labeled_slot(w) else {
                    return Err(self.label_unsupported("A built-in this deep in label mode"));
                };
                if let Some(f) = self.frames.last_mut() {
                    f.kind = crate::vm::FrameKind::Native(NativeOp::Labeled, at);
                }
                Ok(())
            }
            _ if set == 0 => Ok(()),
            _ => Err(self.label_unsupported("A built-in that runs the program directly")),
        }
    }

    fn wrapped(&self, sub: u16) -> Option<Wrapped> {
        self.labels
            .as_deref()
            .and_then(|l| l.frames.borrow().get(sub as usize).copied().flatten())
    }

    fn set_wrapped(&self, sub: u16, w: Option<Wrapped>) {
        if let Some(l) = self.labels.as_deref()
            && let Some(slot) = l.frames.borrow_mut().get_mut(sub as usize)
        {
            *slot = w;
        }
    }

    /// A native frame leaves the stack without finishing (a throw unwinding it, a run ending): its entry goes.
    #[cold]
    #[inline(never)]
    pub(crate) fn drop_labeled_frame(&self, sub: u16) {
        self.set_wrapped(sub, None);
    }
}

impl Vm {
    /// A `NativeOp::Labeled` frame's step is the step of the op it wraps, in label mode: the op and its sub-op.
    /// `Vm::native_op` runs it in its place, so the dispatch keeps one call of each step; `labeled_after` finishes it.
    #[cold]
    #[inline(never)]
    pub(crate) fn labeled_enter(&mut self, sub: u16) -> Result<(NativeOp, u16), Value> {
        let Some(mut w) = self.wrapped(sub) else {
            return Err(self.label_unsupported("A built-in's frame"));
        };
        // What it read in the steps before is what it carries too: a value it calls the program with may be made of it.
        let carry = self.union(w.carry, w.set);
        w.outer = self.enter_mode(Mode {
            acc: 0,
            carry,
            native: w.native,
            store: w.store,
            allowed: w.allowed,
            constructed: w.constructed,
        });
        w.active = true;
        self.set_wrapped(sub, Some(w));
        Ok((w.op, w.sub))
    }

    /// After a native frame's step, with labels on: a labeled frame's result carries the labels its built-in met
    /// (`labeled_enter`), and a program function it calls gets its labels on what it passes (`Mode::carry`). A
    /// frame not in label mode that read a labeled value fails (`LabelState::fault`).
    #[cold]
    #[inline(never)]
    pub(crate) fn labeled_after(
        &mut self,
        fi: usize,
        r: Result<Step, Value>,
    ) -> Result<Step, Value> {
        let crate::vm::FrameKind::Native(NativeOp::Labeled, sub) = self.frames[fi].kind else {
            return match self.take_label_fault() {
                Some(e) => Err(e),
                None => r,
            };
        };
        let Some(w) = self.wrapped(sub) else {
            return r;
        };
        // A frame wrapped while its step ran finishes it outside label mode: what that step read is its labels.
        let (met, allowed) = if w.active {
            let m = self.leave_label_mode(w.outer);
            (m.acc, m.allowed)
        } else {
            let fault = self.labels.as_deref().map_or(0, |l| l.fault.replace(0));
            (fault, w.allowed)
        };
        let set = self.union(w.set, met);
        let w = Wrapped {
            set,
            allowed,
            active: false,
            ..w
        };
        match r {
            Ok(Step::Done(v)) => {
                self.set_wrapped(sub, None);
                // What it took went to its steps: the hook gets none.
                self.native_derived(w.native, w.constructed, &[], v, set, None)
                    .map(Step::Done)
            }
            Ok(Step::DoneEmpty) => {
                self.set_wrapped(sub, None);
                Ok(Step::DoneEmpty)
            }
            Ok(Step::Call(argc) | Step::CallUncounted(argc) | Step::CallSettling(argc)) => {
                self.set_wrapped(sub, Some(w));
                let n = self.stack.len();
                let carry = self.union(w.carry, set);
                if carry != 0 && !self.is_builtin(&self.stack[n - argc - 2].get()) {
                    for i in n - argc - 1..n {
                        let v = self.relabel(self.stack[i].get(), carry);
                        self.stack[i] = Slot::pack(v);
                    }
                }
                r
            }
            Err(e) => {
                self.set_wrapped(sub, None);
                Err(e)
            }
            r => {
                self.set_wrapped(sub, Some(w));
                r
            }
        }
    }
}

/// An instruction's operation, as the derivation hook names it (`Derivation::op`).
fn op_name(code: u8, extra: u32, extra2: u32) -> &'static str {
    use crate::bytecode::Arith;
    use crate::conversion::code::*;
    let arith =
        |i: u32| match crate::conversion::ARITHS[i as usize % crate::conversion::ARITHS.len()] {
            Arith::Add => "+",
            Arith::Sub => "-",
            Arith::Mul => "*",
            Arith::Div => "/",
            Arith::Mod => "%",
            Arith::Lt => "<",
            Arith::Le => "<=",
            Arith::Gt => ">",
            Arith::Ge => ">=",
            Arith::StrictEq => "===",
            Arith::StrictNe => "!==",
        };
    match code {
        SUB | SUB_LOCAL | NEG => "-",
        MUL => "*",
        DIV => "/",
        MOD => "%",
        POW => "**",
        BIT_AND => "&",
        BIT_OR => "|",
        BIT_XOR => "^",
        SHL => "<<",
        SHR => ">>",
        USHR => ">>>",
        ADD | ADD_LOCAL | TO_NUMBER => "+",
        LT => "<",
        GT => ">",
        LE => "<=",
        GE => ">=",
        EQ => "==",
        NE => "!=",
        ARITH | JUMP_UNLESS | FOR_LOOP_CMP => arith(extra),
        ARITH_LOCAL => arith(extra2),
        BIT_NOT => "~",
        INC | FOR_LOOP_INC => "++",
        DEC => "--",
        INC_LOCAL if extra2 == 0 => "++",
        INC_LOCAL => "--",
        TO_STR => "String",
        IN => "in",
        _ => "operation",
    }
}
