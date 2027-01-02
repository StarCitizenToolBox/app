//! Value labels (Rust only, opt-in with [`Runtime::labels`](crate::Runtime::labels)): host-defined labels on program
//! values, carried by what the program computes from them, and a hook the host answers when a labeled value decides
//! the program's control flow. `rust/LABELS.md` describes the model and what each operation does with a labeled value.
//!
//! These are the host's types. The VM's side, built only with the `labels` feature, is `label_vm.rs`.

use std::fmt;
use std::sync::Arc;

use crate::host_function::{Failure, HostValue};

/// A host-defined label: an opaque name, such as `pending:bucket.arn` or `secret:stripe`, or a small payload or id
/// the host encodes as text. The VM only compares labels and keeps them in sets.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Label(Arc<str>);

impl Label {
    pub fn new(name: impl Into<Arc<str>>) -> Self {
        Label(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for Label {
    fn from(s: &str) -> Self {
        Label::new(s)
    }
}

impl AsRef<str> for Label {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for Label {
    fn from(s: String) -> Self {
        Label::new(s)
    }
}

/// A set of labels, sorted and without duplicates. Cheap to clone.
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub struct Labels(Arc<[Label]>);

impl Labels {
    pub fn new<L: Into<Label>>(labels: impl IntoIterator<Item = L>) -> Self {
        let mut v: Vec<Label> = labels.into_iter().map(Into::into).collect();
        v.sort();
        v.dedup();
        Labels(v.into())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Label> {
        self.0.iter()
    }

    pub fn contains(&self, label: &str) -> bool {
        self.0.binary_search_by(|l| l.as_str().cmp(label)).is_ok()
    }

    /// Whether any label's name starts with `prefix`.
    pub fn any_prefixed(&self, prefix: &str) -> bool {
        self.0.iter().any(|l| l.as_str().starts_with(prefix))
    }

    /// The labels of both sets.
    pub fn union(&self, other: &Labels) -> Labels {
        if other.is_empty() || Arc::ptr_eq(&self.0, &other.0) {
            return self.clone();
        }
        if self.is_empty() {
            return other.clone();
        }
        let (mut a, mut b) = (self.0.iter().peekable(), other.0.iter().peekable());
        let mut out = Vec::with_capacity(self.len() + other.len());
        loop {
            match (a.peek(), b.peek()) {
                (Some(x), Some(y)) => match x.cmp(y) {
                    std::cmp::Ordering::Less => out.push(a.next().cloned()),
                    std::cmp::Ordering::Greater => out.push(b.next().cloned()),
                    std::cmp::Ordering::Equal => {
                        out.push(a.next().cloned());
                        b.next();
                    }
                },
                (Some(_), None) => out.push(a.next().cloned()),
                (None, Some(_)) => out.push(b.next().cloned()),
                (None, None) => break,
            }
        }
        Labels(out.into_iter().flatten().collect())
    }

    /// The labels `keep` keeps.
    pub fn retain(&self, keep: impl Fn(&Label) -> bool) -> Labels {
        Labels(self.0.iter().filter(|l| keep(l)).cloned().collect())
    }
}

impl<'a> IntoIterator for &'a Labels {
    type Item = &'a Label;
    type IntoIter = std::slice::Iter<'a, Label>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<L: Into<Label>> FromIterator<L> for Labels {
    fn from_iter<I: IntoIterator<Item = L>>(iter: I) -> Self {
        Labels::new(iter)
    }
}

impl fmt::Debug for Labels {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.iter()).finish()
    }
}

/// What a labeled value decided, for [`Decision::kind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DecisionKind {
    /// A branch: `if`, `?:`, a loop's test, a `switch` case, `!` of a condition.
    Branch,
    /// `&&` or `||`.
    Logical,
    /// `??`, `?.`, or whether a default value applies (`x = 1` in parameters and destructuring).
    Nullish,
    /// Iterating a labeled value: `for-of`, `for-in`, `yield*`, a spread into a call, or a built-in that visits a
    /// labeled array or calls back for each of its elements.
    Iterate,
    /// A computed property key: `o[k]`, `k in o`, `delete o[k]`, a computed key in a literal or class.
    Key,
    /// A `Map`, `Set`, `WeakMap` or `WeakSet` key.
    MapKey,
    /// Calling a labeled function, or `new` with one.
    Callee,
    /// Throwing a labeled value.
    Throw,
    /// Sorting labeled values, with a comparator or without.
    Sort,
    /// A built-in with no label semantics given a labeled value ([`Decision::detail`] names it). If the hook allows
    /// it, the built-in runs on the values without their labels and its result carries them all.
    Builtin,
    /// The program's result holds labeled values (`labels` are all of theirs): if the hook allows it, it crosses to
    /// the host as data without them; a failure is the run's.
    Result,
}

/// A labeled value about to decide the program's control flow, for the hook of
/// [`Runtime::labels`](crate::Runtime::labels).
#[non_exhaustive]
pub struct Decision<'a> {
    pub kind: DecisionKind,
    /// The labels of the value, or values, deciding.
    pub labels: &'a Labels,
    /// The 1-based line and column in the program, as [`Call::location`](crate::Call::location) gives them.
    pub location: Option<(u32, u32)>,
    /// The named module the decision is in (`Session::eval_module`, `HostCtx::eval_module`), whose lines
    /// `location` counts; `None` in the program itself.
    pub module: Option<&'a str>,
    /// What decides, where the kind alone doesn't say: the built-in's name for [`DecisionKind::Builtin`] and the
    /// callback built-ins' branches.
    pub detail: Option<&'a str>,
    pub(crate) vm: Option<&'a crate::vm::Vm>,
    pub(crate) value: Option<crate::value::Value>,
}

impl fmt::Debug for Decision<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decision")
            .field("kind", &self.kind)
            .field("labels", &self.labels)
            .field("location", &self.location)
            .field("module", &self.module)
            .field("detail", &self.detail)
            .finish_non_exhaustive()
    }
}

impl Decision<'_> {
    /// The value that decides, for a decision on one value's truthiness or nullishness (a `Branch`, `Logical` or
    /// `Nullish` the program makes): copied out as a derivation's inputs are ([`Derivation::inputs`]), labeled. Text
    /// the program joined from labeled parts says where they are ([`LabeledValue::parts`](crate::LabeledValue::parts)),
    /// so a host can tell a branch on text with plain text around its parts, which is never empty, from one on a part
    /// alone. `None` for other decisions.
    pub fn value(&self) -> Option<HostValue> {
        let mut left = crate::label_vm::COPY_BYTES;
        Some(self.vm?.derived_copy(self.value.as_ref()?, 0, &mut left))
    }

    /// What made the value that decides (see [`Decision::value`]), when an operation derived it from a label the host
    /// picks and the derivation hook allowed it ([`Runtime::derivations`](crate::Runtime::derivations)): the
    /// operation, as [`Derivation::op`] names it, and what it took, each copied out as [`Derivation::inputs`] are,
    /// with its labels (an input that was text with labeled parts without them: an origin keeps each input's value and
    /// labels). So a host tells `if (x)` from `if (x !== null)`, there or where the comparison was made, without
    /// reading the program. `None` for any other value: one the host gave, one made where no derivation asked.
    pub fn origin(&self) -> Option<Origin> {
        let vm = self.vm?;
        let (op, inputs) = vm.origin_of(self.value.as_ref()?)?;
        let mut left = crate::label_vm::COPY_BYTES;
        Some(Origin {
            op: op.to_owned(),
            inputs: inputs
                .iter()
                .map(|(v, set)| vm.derived_copy(v, 0, &mut left).labeled(vm.labels_of(*set)))
                .collect(),
        })
    }

    /// Whether [`Verdict::Take`] answers this decision: a [`DecisionKind::Branch`], [`DecisionKind::Logical`] or
    /// [`DecisionKind::Nullish`] one.
    pub fn takes_answer(&self) -> bool {
        matches!(
            self.kind,
            DecisionKind::Branch | DecisionKind::Logical | DecisionKind::Nullish
        )
    }
}

/// What made a decision's value ([`Decision::origin`]): an operation, and what it took.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Origin {
    /// The operation, as [`Derivation::op`] names it: `!==`, `typeof`, `String.prototype.startsWith`.
    pub op: String,
    /// What it took, as [`Derivation::inputs`] gives it: each one's value as it was, with its labels.
    pub inputs: Vec<HostValue>,
}

/// The hook's verdict on a [`Decision`] it lets the program go on with (a refusal is the hook's `Err`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Verdict {
    /// The program goes on, deciding by the value.
    Allow,
    /// The program goes on as if the deciding value's truthiness were this (for [`DecisionKind::Nullish`], as if the
    /// value were null or undefined when it is `true`), without reading the value: a host can run the program with
    /// each answer to preview both ways of a branch on a value it doesn't know yet. Only a decision that
    /// [`Decision::takes_answer`] takes it; for any other it is `Allow`.
    Take(bool),
    /// The run ends here with this failure, which the program can't catch: no `catch` or `finally` runs.
    Abort(Failure),
}

/// The host's answer to a [`Decision`]: a [`Verdict`] that lets the program go on (or ends the run), or a failure the
/// program throws there, which it can catch.
pub type LabelHook = dyn Fn(&Decision<'_>) -> Result<Verdict, Failure> + Send + Sync;

/// A value an operation derived from labeled ones, one of them carrying a label the host picked, for the hook of
/// [`Runtime::derivations`](crate::Runtime::derivations): the operation, what it took and gave, and where it is.
#[non_exhaustive]
pub struct Derivation<'a> {
    /// The operation: an operator as the program writes it (`+`, `*`, `===`, `<`, `!`, `typeof`, `in`, `delete`;
    /// a unary `-`, `+`, `~`, `++` or `--` takes one input), `template` for a template literal's text, `String` for a
    /// value other than text a template turns into text, `get` for a member of a labeled string (`s.length`, `s[0]`,
    /// a character a spread, destructuring or a loop takes from it), or a built-in by its name, as
    /// [`Decision::detail`] gives it (`Math.min`, `String.prototype.trim`, `new Date`).
    pub op: &'a str,
    /// The labels the result carries: those of everything it was derived from.
    pub labels: &'a Labels,
    /// The 1-based line and column in the program, as [`Decision::location`] gives them.
    pub location: Option<(u32, u32)>,
    /// The named module the operation is in; `None` in the program itself.
    pub module: Option<&'a str>,
    pub(crate) vm: &'a crate::vm::Vm,
    pub(crate) inputs: &'a [crate::value::Value],
    pub(crate) result: crate::value::Value,
}

impl Derivation<'_> {
    /// What the operation took, as it took them: an operator's operands, or a built-in's receiver and then its
    /// arguments (none for a built-in that ran in steps, calling the program, such as `map`). Each is copied out for
    /// the host without calling the program, a labeled one as [`HostValue::Labeled`], as `rust/LABELS.md` says.
    pub fn inputs(&self) -> Vec<HostValue> {
        let mut left = crate::label_vm::COPY_BYTES;
        self.inputs
            .iter()
            .map(|v| self.vm.derived_copy(v, 0, &mut left))
            .collect()
    }

    /// What the operation gave, without the labels it would carry, copied out as the inputs are.
    pub fn result(&self) -> HostValue {
        self.vm
            .derived_copy(&self.result, 0, &mut crate::label_vm::COPY_BYTES.clone())
    }
}

impl fmt::Debug for Derivation<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Derivation")
            .field("op", &self.op)
            .field("labels", &self.labels)
            .field("location", &self.location)
            .field("module", &self.module)
            .finish_non_exhaustive()
    }
}

/// The derivation hook's answer to a [`Derivation`] it lets the program go on with (a failure the program throws
/// where the operation is, which it can catch, is the hook's `Err`).
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Derived {
    /// The result carries the labels, as it does without the hook.
    Allow,
    /// The operation gives this value instead: with its labels when it is a [`HostValue::Labeled`], or without any
    /// (the host declassified it).
    Give(HostValue),
    /// The run ends here with this failure, which the program can't catch: no `catch` or `finally` runs.
    Abort(Failure),
}

/// The host's answer to a [`Derivation`].
pub type DeriveHook = dyn Fn(&Derivation<'_>) -> Result<Derived, Failure> + Send + Sync;

/// What [`Runtime::derivations`](crate::Runtime::derivations) sets: which labels' derivations ask, and the hook.
pub(crate) struct Derivations {
    pub(crate) pick: Box<dyn Fn(&Label) -> bool + Send + Sync>,
    pub(crate) hook: Box<DeriveHook>,
}
