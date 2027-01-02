//! Host functions a program calls as globals, the counterpart of the reference's `Host` (`host-function.ts`): plain
//! functions ([`HostFunction`], `Host.fn`), functions whose work keeps running across a suspend ([`DurableFunction`],
//! `Host.durableFn`), lazy path-addressed objects of functions ([`Namespace`], `Host.namespace`), and failures with
//! their own diagnostic kind ([`Failure`], `Host.fail` and `Host.missing`).
//!
//! Every value crossing in either direction is a copy ([`HostValue`]), never shared: plain data, `Date`, `Map`, `Set`,
//! `Uint8Array`, `URL`, `Headers` and errors. A function inside a result is callable too. Work a host function does is
//! a future instead of the reference's Effect.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::exec::BoxFuture;
use crate::host::RunId;
use crate::{Data, Json};

/// A string crossing the boundary: any string a program can hold, including one with an unpaired surrogate, which
/// has no UTF-8 form. It keeps such a string's UTF-16 code units, so a host sees and returns exactly what the program
/// had; [`HostString::to_string_lossy`] gives a Rust `String` when one is wanted, with U+FFFD for each unpaired
/// surrogate.
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct HostString(Text);

#[derive(Clone, PartialEq, Eq, Hash)]
enum Text {
    Utf8(String),
    /// Code units holding at least one unpaired surrogate.
    Utf16(Box<[u16]>),
}

impl Default for Text {
    fn default() -> Self {
        Text::Utf8(String::new())
    }
}

impl HostString {
    /// The string of UTF-16 code units, well formed or not.
    pub fn from_utf16(units: &[u16]) -> Self {
        match String::from_utf16(units) {
            Ok(s) => HostString(Text::Utf8(s)),
            Err(_) => HostString(Text::Utf16(units.into())),
        }
    }

    /// The string as UTF-8, when it has no unpaired surrogate.
    pub fn as_str(&self) -> Option<&str> {
        match &self.0 {
            Text::Utf8(s) => Some(s),
            Text::Utf16(_) => None,
        }
    }

    /// Whether it has no unpaired surrogate, so it has a UTF-8 form.
    pub fn is_well_formed(&self) -> bool {
        matches!(self.0, Text::Utf8(_))
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        match &self.0 {
            Text::Utf8(s) => s.capacity(),
            Text::Utf16(units) => units.len().saturating_mul(std::mem::size_of::<u16>()),
        }
    }

    /// The string as UTF-8, with U+FFFD for each unpaired surrogate.
    pub fn to_string_lossy(&self) -> std::borrow::Cow<'_, str> {
        match &self.0 {
            Text::Utf8(s) => std::borrow::Cow::Borrowed(s),
            Text::Utf16(units) => std::borrow::Cow::Owned(String::from_utf16_lossy(units)),
        }
    }

    /// The string's UTF-16 code units.
    pub fn to_utf16(&self) -> std::borrow::Cow<'_, [u16]> {
        match &self.0 {
            Text::Utf8(s) => std::borrow::Cow::Owned(s.encode_utf16().collect()),
            Text::Utf16(units) => std::borrow::Cow::Borrowed(units),
        }
    }

    /// The string as UTF-8 when it is well formed, or itself.
    pub fn into_string(self) -> Result<String, Self> {
        match self.0 {
            Text::Utf8(s) => Ok(s),
            text => Err(HostString(text)),
        }
    }

    /// The text a run's string has (its carrier form: see `strings`).
    pub(crate) fn from_run_text(text: &str) -> Self {
        if !crate::strings::has_mark(text) {
            return HostString(Text::Utf8(text.to_owned()));
        }
        Self::from_utf16(&crate::strings::units_of(text))
    }

    /// The string as a run's text: its carrier form when it has an unpaired surrogate or a `MARK`.
    pub(crate) fn to_run_text(&self) -> String {
        match &self.0 {
            Text::Utf8(s) => crate::strings::external_text(s.clone()),
            Text::Utf16(units) => crate::strings::from_units(units),
        }
    }
}

impl From<String> for HostString {
    fn from(s: String) -> Self {
        HostString(Text::Utf8(s))
    }
}

impl From<&str> for HostString {
    fn from(s: &str) -> Self {
        HostString(Text::Utf8(s.to_owned()))
    }
}

impl From<&String> for HostString {
    fn from(s: &String) -> Self {
        HostString(Text::Utf8(s.clone()))
    }
}

impl PartialEq<str> for HostString {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == Some(other)
    }
}

impl PartialEq<&str> for HostString {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == Some(*other)
    }
}

impl PartialEq<String> for HostString {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == Some(other.as_str())
    }
}

impl fmt::Display for HostString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_string_lossy())
    }
}

impl fmt::Debug for HostString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Text::Utf8(s) => fmt::Debug::fmt(s, f),
            Text::Utf16(units) => write!(f, "HostString::from_utf16(&{units:?})"),
        }
    }
}

/// The kind of a [`TypedArray`]: one of the typed arrays, or an `ArrayBuffer`.
pub use crate::builtins::bytes::Elem as TypedKind;

/// The bytes behind a [`TypedArray`], which a call shares among the views of one buffer.
#[derive(Clone, Default)]
pub(crate) struct SharedBytes(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl SharedBytes {
    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, Vec<u8>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn same(&self, other: &SharedBytes) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn addr(&self) -> usize {
        std::sync::Arc::as_ptr(&self.0) as usize
    }

    pub(crate) fn is_unique(&self) -> bool {
        std::sync::Arc::strong_count(&self.0) == 1
    }

    /// Returns the backing `Vec<u8>` capacity without blocking, or `0` if currently locked.
    pub(crate) fn try_capacity(&self) -> usize {
        match self.0.try_lock() {
            Ok(guard) => guard.capacity(),
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner().capacity(),
            Err(std::sync::TryLockError::WouldBlock) => 0,
        }
    }
}

/// An `ArrayBuffer` or typed array on the host's side.
///
/// A host function gets one for each `ArrayBuffer`, `DataView` and typed array other than Uint8Array among its
/// arguments (a Uint8Array still arrives as [`HostValue::Bytes`], a copy). A synchronous host
/// function borrows the program's own bytes for the duration of the call, with no copy: read them with
/// [`TypedArray::with_bytes`], for instance to upload them to a GPU, or write them with [`TypedArray::with_bytes_mut`].
/// After the call returns the handle is empty: the bytes are the program's again. An async or durable host function
/// gets a copy, as the program runs on while it works.
///
/// A host function may return one: bytes it owns ([`TypedArray::new`] takes the `Vec` without copying), which become
/// the program's, or one it got during the same call, which is the program's buffer again. Elements are
/// little-endian, as on every platform JS runs on.
#[derive(Clone)]
pub struct TypedArray {
    pub(crate) kind: TypedKind,
    pub(crate) buf: SharedBytes,
    /// Where the view starts, in bytes, and how many elements it has.
    pub(crate) start: usize,
    pub(crate) len: usize,
}

impl TypedArray {
    /// A typed array of `kind` over `bytes`, which it takes without copying; `None` when their length is not a whole
    /// number of elements.
    pub fn new(kind: TypedKind, bytes: Vec<u8>) -> Option<TypedArray> {
        if !bytes.len().is_multiple_of(kind.size()) {
            return None;
        }
        let len = bytes.len() / kind.size();
        Some(TypedArray {
            kind,
            buf: SharedBytes(std::sync::Arc::new(std::sync::Mutex::new(bytes))),
            start: 0,
            len,
        })
    }

    /// A Float32Array of `values`.
    pub fn from_f32(values: &[f32]) -> TypedArray {
        let bytes = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        TypedArray::new(TypedKind::F32, bytes).unwrap_or_else(|| unreachable!())
    }

    pub fn kind(&self) -> TypedKind {
        self.kind
    }

    /// Its length in elements; in bytes for an `ArrayBuffer`.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn byte_len(&self) -> usize {
        self.len * self.kind.size()
    }

    /// Calls `f` with the view's bytes, borrowed in place: during the call that got it, or of bytes the host made.
    /// Empty otherwise.
    pub fn with_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let b = self.buf.lock();
        f(b.get(self.start..self.start + self.byte_len())
            .unwrap_or(&[]))
    }

    /// Calls `f` with the view's bytes, borrowed in place for writing, as [`TypedArray::with_bytes`] does.
    pub fn with_bytes_mut<R>(&self, f: impl FnOnce(&mut [u8]) -> R) -> R {
        let mut b = self.buf.lock();
        let end = self.start + self.byte_len();
        f(b.get_mut(self.start..end).unwrap_or(&mut []))
    }

    /// The view's bytes, copied.
    pub fn to_vec(&self) -> Vec<u8> {
        self.with_bytes(<[u8]>::to_vec)
    }

    /// The elements as numbers, copied; an `ArrayBuffer`'s bytes.
    pub fn values(&self) -> Vec<f64> {
        let size = self.kind.size();
        self.with_bytes(|b| b.chunks_exact(size).map(|c| self.kind.read(c)).collect())
    }
}

impl std::fmt::Debug for TypedArray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{:?}", self.kind.name(), self.values())
    }
}

/// A value on the host's side of the boundary. More kinds may come, so a `match` on it needs a wildcard arm.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub enum HostValue {
    #[default]
    Undefined,
    Null,
    Bool(bool),
    Number(f64),
    String(HostString),
    /// `None` is a hole.
    Array(Vec<Option<HostValue>>),
    Object(Vec<(HostString, HostValue)>),
    Map(Vec<(HostValue, HostValue)>),
    Set(Vec<HostValue>),
    Function(HostFunction),
    /// A durable function, among a runtime's globals.
    Durable(DurableFunction),
    /// A namespace of functions, among a runtime's globals.
    Namespace(Namespace),
    Error(Box<HostError>),
    /// A failure with its own diagnostic kind, which a host function throws: see [`Failure`].
    Failure(Failure),
    /// An error a host function throws (`Err(HostError::located(name, message))`) that the program catches as the
    /// standard error class `name`, located at the call, the reference's `Host.error`: its `stack` names the call
    /// and, uncaught, the run's message gives the call's line and column. Only its name and message cross; as a
    /// value, it is an [`HostValue::Error`].
    Located(Box<HostError>),
    /// Milliseconds since the epoch; `NaN` is an invalid date.
    Date(f64),
    RegExp {
        source: HostString,
        flags: String,
    },
    /// A URL by its `href`.
    Url(String),
    /// `URLSearchParams` by its name-value pairs.
    SearchParams(Vec<(String, String)>),
    /// `Headers` by its entries.
    Headers(Vec<(String, String)>),
    /// A `Uint8Array`, or an `ArrayBuffer`'s bytes.
    Bytes(Vec<u8>),
    /// A Node `Buffer`.
    Buffer(Vec<u8>),
    /// An `ArrayBuffer` or a typed array other than Uint8Array, sharing its bytes with the program: see
    /// [`TypedArray`]. A host may return one of any kind, Uint8Array too.
    TypedArray(TypedArray),
    /// A live HTTP response whose body the host streams, the reference's `StreamingResponse`.
    Response(crate::streaming::StreamingResponse),
    /// A program function inside an argument under [`TranslateFunctions::Mark`](crate::TranslateFunctions::Mark), the
    /// reference's `Host.functionMarker`: nothing to call and no identity, only where a function was. `to_json`
    /// leaves it out, as it would the function. It cannot be passed back.
    FunctionMarker,
    /// What a host function throws (`Err(HostValue::Interrupt)`) to interrupt the whole run, as the reference's
    /// host functions do with `Effect.interrupt`: the run ends with [`Interrupted`](crate::Interrupted).
    Interrupt,
    /// An opaque 48-bit host token packed inline into the VM's NaN-boxed `Slot` (zero heap
    /// allocation). Only the low 48 bits (`0..=TOKEN_MASK`) are preserved when crossing into the
    /// VM (higher bits are masked in both debug and release builds). Serializes as `{}` under
    /// `to_json()` / `JSON.stringify`, and snapshots reject runs holding reachable tokens.
    Token(u64),
    /// A value with labels (Rust only, the `labels` feature, with [`Runtime::labels`](crate::Runtime::labels) on): a
    /// host function returns one, anywhere in its result, for the program to carry its labels; a labeled value of the
    /// program crosses to a host function as one, anywhere in its arguments. Make one with [`HostValue::labeled`],
    /// which never nests them.
    #[cfg(feature = "labels")]
    Labeled(Box<LabeledValue>),
}

/// What [`HostValue::Labeled`] holds: a value, never labeled itself, its labels, and for text the program joined
/// from labeled parts, where they are.
#[cfg(feature = "labels")]
#[derive(Clone, Debug)]
pub struct LabeledValue {
    value: HostValue,
    labels: crate::Labels,
    parts: Vec<LabeledPart>,
}

/// Where a labeled part of a string is ([`LabeledValue::parts`]): its range of UTF-16 code units, as
/// `String.prototype.length` counts them, and the labels of what the program joined there.
#[cfg(feature = "labels")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabeledPart {
    pub start: usize,
    pub end: usize,
    pub labels: crate::Labels,
}

#[cfg(feature = "labels")]
impl LabeledValue {
    /// The value. A labeled value carries the labels of the value it holds.
    pub fn value(&self) -> &HostValue {
        &self.value
    }

    pub fn labels(&self) -> &crate::Labels {
        &self.labels
    }

    pub fn into_parts(self) -> (HostValue, crate::Labels) {
        (self.value, self.labels)
    }

    /// For a string the program joined from labeled and plain text (with `+`, a template, `Array.prototype.join` or
    /// `String.prototype.concat`), where each labeled piece of it is, in order and apart; empty for any other value. A
    /// piece that was itself joined from labeled parts is its parts. Whatever else the program does with the string
    /// gives one without them.
    pub fn parts(&self) -> &[LabeledPart] {
        &self.parts
    }

    /// The string cut where its parts start and end: each piece's text, with the labels of the part it is, or `None`
    /// for the text between parts. `None` for a value without parts.
    pub fn pieces(&self) -> Option<Vec<(crate::HostString, Option<&crate::Labels>)>> {
        let HostValue::String(s) = &self.value else {
            return None;
        };
        if self.parts.is_empty() {
            return None;
        }
        let units = s.to_utf16();
        let text = |from: usize, to: usize| {
            crate::HostString::from_utf16(units.get(from..to).unwrap_or_default())
        };
        let mut out = Vec::new();
        let mut at = 0;
        for p in &self.parts {
            if p.start > at {
                out.push((text(at, p.start), None));
            }
            out.push((text(p.start, p.end), Some(&p.labels)));
            at = p.end;
        }
        if at < units.len() {
            out.push((text(at, units.len()), None));
        }
        Some(out)
    }
}

/// How deep `HostValue::discard` recurses at a time, as `Data::discard`.
const LEVELS: usize = 64;

impl HostValue {
    /// Drops the value recursing at most `LEVELS` deep at a time: a value the host makes may nest deeper than a
    /// recursive drop gets on any stack, so what the run drops of the host's, it drops with this.
    #[inline(never)]
    pub(crate) fn discard(self) {
        let mut deeper = Vec::new();
        self.drop_within(LEVELS, &mut deeper);
        while let Some(v) = deeper.pop() {
            v.drop_within(LEVELS, &mut deeper);
        }
    }

    /// Drops `levels` levels of the value, leaving what is deeper in `deeper`.
    fn drop_within(self, levels: usize, deeper: &mut Vec<HostValue>) {
        match self {
            v if levels == 0 && v.holds_values() => deeper.push(v),
            HostValue::Array(items) => items
                .into_iter()
                .flatten()
                .for_each(|i| i.drop_within(levels - 1, deeper)),
            HostValue::Object(fields) => fields
                .into_iter()
                .for_each(|(_, v)| v.drop_within(levels - 1, deeper)),
            HostValue::Map(entries) => entries.into_iter().for_each(|(k, v)| {
                k.drop_within(levels - 1, deeper);
                v.drop_within(levels - 1, deeper);
            }),
            HostValue::Set(items) => items
                .into_iter()
                .for_each(|i| i.drop_within(levels - 1, deeper)),
            HostValue::Error(e) | HostValue::Located(e) => {
                let HostError { cause, fields, .. } = *e;
                if let Some(c) = cause {
                    (*c).drop_within(levels - 1, deeper);
                }
                fields
                    .into_iter()
                    .for_each(|(_, v)| v.drop_within(levels - 1, deeper));
            }
            HostValue::Function(mut f) => drop_properties(&mut f.properties, levels, deeper),
            HostValue::Durable(mut f) => drop_properties(&mut f.properties, levels, deeper),
            #[cfg(feature = "labels")]
            HostValue::Labeled(l) => l.value.drop_within(levels - 1, deeper),
            _ => {}
        }
    }

    /// Whether it holds other values.
    #[inline]
    fn holds_values(&self) -> bool {
        matches!(
            self,
            HostValue::Array(_)
                | HostValue::Object(_)
                | HostValue::Map(_)
                | HostValue::Set(_)
                | HostValue::Error(_)
                | HostValue::Located(_)
                | HostValue::Function(_)
                | HostValue::Durable(_)
        ) || self.is_labeled()
    }
}

/// Drops `levels` levels of a function's own properties, leaving what is deeper in `deeper`, when it is their only
/// holder; others drop them when they're done.
fn drop_properties(properties: &mut Properties, levels: usize, deeper: &mut Vec<HostValue>) {
    if let Some(items) = Arc::get_mut(properties) {
        items
            .iter_mut()
            .for_each(|(_, v)| std::mem::take(v).drop_within(levels - 1, deeper));
    }
}

impl HostValue {
    pub fn object<K: Into<HostString>>(fields: impl IntoIterator<Item = (K, HostValue)>) -> Self {
        HostValue::Object(fields.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }

    pub fn array(items: impl IntoIterator<Item = HostValue>) -> Self {
        HostValue::Array(items.into_iter().map(Some).collect())
    }

    /// A field of an object, if it is one.
    pub fn get(&self, key: &str) -> Option<&HostValue> {
        match self {
            HostValue::Object(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            HostValue::String(s) => s.as_str(),
            _ => None,
        }
    }

    /// The string, when the value is one, unpaired surrogates kept.
    pub fn as_host_string(&self) -> Option<HostString> {
        match self {
            HostValue::String(s) => Some(s.clone()),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            HostValue::Number(n) => Some(*n),
            _ => None,
        }
    }

    /// Creates an opaque 48-bit host token, masking `payload` to `0..=TOKEN_MASK`.
    pub fn token(payload: u64) -> Self {
        HostValue::Token(payload & crate::value::TOKEN_MASK)
    }

    /// Checked version of [`HostValue::token`]: returns `None` if `payload > TOKEN_MASK`.
    pub fn try_token(payload: u64) -> Option<Self> {
        (payload <= crate::value::TOKEN_MASK).then_some(HostValue::Token(payload))
    }

    pub fn as_token(&self) -> Option<u64> {
        match self {
            HostValue::Token(payload) => Some(*payload),
            _ => None,
        }
    }

    /// Whether it is [`HostValue::Labeled`]: never, without the `labels` feature.
    #[inline(always)]
    fn is_labeled(&self) -> bool {
        #[cfg(feature = "labels")]
        if let HostValue::Labeled(..) = self {
            return true;
        }
        false
    }

    /// The value with `labels` added (see [`HostValue::Labeled`]): its own labels and these, around the value
    /// without them. No labels leave it as it is.
    #[cfg(feature = "labels")]
    pub fn labeled(self, labels: crate::Labels) -> Self {
        if labels.is_empty() {
            return self;
        }
        match self {
            HostValue::Labeled(mut l) => {
                let union = l.labels.union(&labels);
                // A label of the whole that no part has: no text of it is plain any more.
                if union.len() != l.labels.len() {
                    l.parts.clear();
                }
                l.labels = union;
                HostValue::Labeled(l)
            }
            value => HostValue::Labeled(Box::new(LabeledValue {
                value,
                labels,
                parts: Vec::new(),
            })),
        }
    }

    /// The labels of this value itself, not of what it holds: `None` unless it is [`HostValue::Labeled`].
    #[cfg(feature = "labels")]
    pub fn labels(&self) -> Option<&crate::Labels> {
        match self {
            HostValue::Labeled(l) => Some(&l.labels),
            _ => None,
        }
    }

    /// A labeled string with where its labeled parts are (`LabeledValue::parts`); any other value as it is.
    #[cfg(feature = "labels")]
    pub(crate) fn with_parts(self, parts: Vec<LabeledPart>) -> Self {
        match self {
            HostValue::Labeled(mut l)
                if !parts.is_empty() && matches!(l.value, HostValue::String(_)) =>
            {
                l.parts = parts;
                HostValue::Labeled(l)
            }
            v => v,
        }
    }

    /// The value without its own labels (those of what it holds stay): itself, without the `labels` feature.
    pub fn unlabeled(&self) -> &HostValue {
        match self {
            #[cfg(feature = "labels")]
            HostValue::Labeled(l) => &l.value,
            v => v,
        }
    }

    /// Whether it or anything it holds is labeled.
    #[cfg(feature = "labels")]
    fn holds_labels(&self) -> bool {
        let mut stack = vec![self];
        while let Some(v) = stack.pop() {
            match v {
                HostValue::Labeled(_) => return true,
                HostValue::Array(items) => stack.extend(items.iter().flatten()),
                HostValue::Set(items) => stack.extend(items.iter()),
                HostValue::Object(fields) => stack.extend(fields.iter().map(|(_, v)| v)),
                HostValue::Map(entries) => stack.extend(entries.iter().flat_map(|(k, v)| [k, v])),
                HostValue::Error(e) | HostValue::Located(e) => {
                    stack.extend(e.cause.as_deref());
                    stack.extend(e.fields.iter().map(|(_, v)| v));
                }
                _ => {}
            }
        }
        false
    }

    /// Every label in the value: its own and those of everything it holds.
    #[cfg(feature = "labels")]
    pub fn all_labels(&self) -> crate::Labels {
        let mut out = crate::Labels::default();
        let mut stack = vec![self];
        while let Some(v) = stack.pop() {
            match v {
                HostValue::Labeled(l) => {
                    out = out.union(&l.labels);
                    stack.push(&l.value);
                }
                HostValue::Array(items) => stack.extend(items.iter().flatten()),
                HostValue::Object(fields) => stack.extend(fields.iter().map(|(_, v)| v)),
                HostValue::Map(entries) => {
                    for (k, v) in entries {
                        stack.push(k);
                        stack.push(v);
                    }
                }
                HostValue::Set(items) => stack.extend(items.iter()),
                HostValue::Error(e) | HostValue::Located(e) => {
                    stack.extend(e.cause.as_deref());
                    stack.extend(e.fields.iter().map(|(_, v)| v));
                }
                _ => {}
            }
        }
        out
    }

    /// The host's explicit declassification: the value with the labels `remove` picks taken off it and everything it
    /// holds, an error's cause and fields too. A value it leaves without labels is plain again. It walks the value in a
    /// loop, so a deep one can't overflow the native stack.
    #[cfg(feature = "labels")]
    pub fn declassify(self, remove: impl Fn(&crate::Label) -> bool) -> HostValue {
        /// What is left to do: a value to visit, or one to put back together from the visited values on `out`.
        enum Work {
            Visit(HostValue),
            Labeled(crate::Labels, Vec<LabeledPart>),
            Array(Vec<bool>),
            Object(Vec<HostString>),
            Map(usize),
            Set(usize),
            Error(Box<HostError>, bool, Vec<HostString>, bool),
        }
        let mut work = vec![Work::Visit(self)];
        let mut out: Vec<HostValue> = Vec::new();
        let take = |out: &mut Vec<HostValue>, n: usize| out.split_off(out.len().saturating_sub(n));
        while let Some(w) = work.pop() {
            match w {
                Work::Visit(HostValue::Labeled(l)) => {
                    let LabeledValue {
                        value,
                        labels,
                        parts,
                    } = *l;
                    // A part whose labels all go is plain text again.
                    let parts = parts
                        .into_iter()
                        .map(|p| LabeledPart {
                            labels: p.labels.retain(|x| !remove(x)),
                            ..p
                        })
                        .filter(|p| !p.labels.is_empty())
                        .collect();
                    work.push(Work::Labeled(labels.retain(|x| !remove(x)), parts));
                    work.push(Work::Visit(value));
                }
                Work::Visit(HostValue::Array(items)) => {
                    work.push(Work::Array(items.iter().map(Option::is_some).collect()));
                    work.extend(items.into_iter().flatten().rev().map(Work::Visit));
                }
                Work::Visit(HostValue::Object(fields)) => {
                    let (keys, values): (Vec<_>, Vec<_>) = fields.into_iter().unzip();
                    work.push(Work::Object(keys));
                    work.extend(values.into_iter().rev().map(Work::Visit));
                }
                Work::Visit(HostValue::Map(entries)) => {
                    work.push(Work::Map(entries.len()));
                    for (k, v) in entries.into_iter().rev() {
                        work.push(Work::Visit(v));
                        work.push(Work::Visit(k));
                    }
                }
                Work::Visit(HostValue::Set(items)) => {
                    work.push(Work::Set(items.len()));
                    work.extend(items.into_iter().rev().map(Work::Visit));
                }
                Work::Visit(v @ (HostValue::Error(_) | HostValue::Located(_))) => {
                    let located = matches!(v, HostValue::Located(_));
                    let (HostValue::Error(mut e) | HostValue::Located(mut e)) = v else {
                        continue;
                    };
                    let cause = e.cause.take();
                    let (keys, values): (Vec<_>, Vec<_>) =
                        std::mem::take(&mut e.fields).into_iter().unzip();
                    work.push(Work::Error(e, cause.is_some(), keys, located));
                    work.extend(values.into_iter().rev().map(Work::Visit));
                    work.extend(cause.map(|c| Work::Visit(*c)));
                }
                Work::Visit(v) => out.push(v),
                Work::Labeled(labels, parts) => {
                    let v = out.pop().unwrap_or_default();
                    out.push(v.labeled(labels).with_parts(parts));
                }
                Work::Array(shape) => {
                    let mut values =
                        take(&mut out, shape.iter().filter(|s| **s).count()).into_iter();
                    let items = shape
                        .into_iter()
                        .map(|s| if s { values.next() } else { None })
                        .collect();
                    out.push(HostValue::Array(items));
                }
                Work::Object(keys) => {
                    let values = take(&mut out, keys.len());
                    out.push(HostValue::Object(keys.into_iter().zip(values).collect()));
                }
                Work::Map(n) => {
                    let mut flat = take(&mut out, 2 * n).into_iter();
                    let mut entries = Vec::with_capacity(n);
                    while let (Some(k), Some(v)) = (flat.next(), flat.next()) {
                        entries.push((k, v));
                    }
                    out.push(HostValue::Map(entries));
                }
                Work::Set(n) => {
                    let items = take(&mut out, n);
                    out.push(HostValue::Set(items));
                }
                Work::Error(mut e, cause, keys, located) => {
                    let mut values = take(&mut out, keys.len() + cause as usize).into_iter();
                    if cause {
                        e.cause = values.next().map(Box::new);
                    }
                    e.fields = keys.into_iter().zip(values).collect();
                    out.push(if located {
                        HostValue::Located(e)
                    } else {
                        HostValue::Error(e)
                    });
                }
            }
        }
        out.pop().unwrap_or_default()
    }

    /// Plain JSON data as a host value.
    pub fn from_json(json: &Json) -> Self {
        match json {
            Json::Null => HostValue::Null,
            Json::Bool(b) => HostValue::Bool(*b),
            Json::Number(n) => HostValue::Number(n.as_f64().unwrap_or(f64::NAN)),
            Json::String(s) => HostValue::String(s.into()),
            Json::Array(items) => HostValue::array(items.iter().map(HostValue::from_json)),
            Json::Object(map) => HostValue::Object(
                map.iter()
                    .map(|(k, v)| (k.into(), HostValue::from_json(v)))
                    .collect(),
            ),
        }
    }

    /// The value as JSON, the way `JSON.stringify` would see it: functions and `undefined` vanish. JSON has no labels:
    /// a value that holds a labeled one has none until it is declassified ([`HostValue::declassify`]).
    pub fn to_json(&self) -> Option<Json> {
        #[cfg(feature = "labels")]
        if self.holds_labels() {
            return None;
        }
        self.json_of()
    }

    /// `to_json` of a value known to hold no labeled one. Without labels, all of `to_json`.
    #[cfg_attr(not(feature = "labels"), inline(always))]
    fn json_of(&self) -> Option<Json> {
        // Only arrays, Sets and objects recurse here, in plain loops, so each level's frame stays small however deep
        // the value (see `tests/value_depth.rs`).
        Some(match self {
            HostValue::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(match item {
                        Some(item) => item.json_of().unwrap_or(Json::Null),
                        None => Json::Null,
                    });
                }
                Json::Array(out)
            }
            HostValue::Set(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(item.json_of().unwrap_or(Json::Null));
                }
                Json::Array(out)
            }
            HostValue::Object(fields) => {
                let mut out = serde_json::Map::new();
                for (k, v) in fields {
                    if let Some(j) = v.json_of() {
                        out.insert(k.to_string_lossy().into_owned(), j);
                    }
                }
                Json::Object(out)
            }
            other => return other.leaf_json(),
        })
    }

    /// `to_json` of a value that holds no others it writes.
    // Apart in a debug build, to keep the frames of a deep value small; inlined in a release build.
    #[cfg_attr(debug_assertions, inline(never))]
    fn leaf_json(&self) -> Option<Json> {
        Some(match self {
            HostValue::Undefined
            | HostValue::Function(_)
            | HostValue::Durable(_)
            | HostValue::Namespace(_)
            | HostValue::FunctionMarker
            | HostValue::Interrupt => return None,
            // JSON has no labels: declassify a labeled value first.
            #[cfg(feature = "labels")]
            HostValue::Labeled(_) => return None,
            HostValue::Null => Json::Null,
            HostValue::Bool(b) => Json::Bool(*b),
            HostValue::Number(n) if n.fract() == 0.0 && n.abs() < 9.0e15 => Json::from(*n as i64),
            HostValue::Number(n) => {
                serde_json::Number::from_f64(*n).map_or(Json::Null, Json::Number)
            }
            HostValue::String(s) => Json::String(s.to_string_lossy().into_owned()),
            HostValue::Array(_) | HostValue::Set(_) | HostValue::Object(_) => return None,
            HostValue::Map(_)
            | HostValue::RegExp { .. }
            | HostValue::SearchParams(_)
            | HostValue::Headers(_)
            | HostValue::Token(_) => Json::Object(Default::default()),
            HostValue::Response(r) => {
                serde_json::json!({ "response": {}, "redirected": r.redirected })
            }
            HostValue::Date(t) => match t.is_finite() {
                true => Json::String(crate::builtins::date::iso_string(*t)),
                false => Json::Null,
            },
            HostValue::Url(href) => Json::String(href.clone()),
            HostValue::Bytes(data) => Json::Object(
                data.iter()
                    .enumerate()
                    .map(|(i, b)| (i.to_string(), Json::from(*b)))
                    .collect(),
            ),
            HostValue::Buffer(data) => serde_json::json!({ "type": "Buffer", "data": data }),
            HostValue::TypedArray(t) => match t.kind() {
                TypedKind::ArrayBuffer | TypedKind::DataView => Json::Object(Default::default()),
                _ => Json::Object(
                    t.values()
                        .into_iter()
                        .enumerate()
                        .map(|(i, v)| (i.to_string(), Json::from(v)))
                        .collect(),
                ),
            },
            HostValue::Error(e) | HostValue::Located(e) => {
                let mut map = serde_json::Map::new();
                map.insert(
                    "name".into(),
                    Json::String(e.name.to_string_lossy().into_owned()),
                );
                map.insert(
                    "message".into(),
                    Json::String(e.message.to_string_lossy().into_owned()),
                );
                Json::Object(map)
            }
            HostValue::Failure(f) => {
                let lossy = |s: &HostString| Json::String(s.to_string_lossy().into_owned());
                serde_json::json!({
                    "kind": f.kind,
                    "message": lossy(&f.message),
                    "suggestions": f.suggestions.iter().map(lossy).collect::<Vec<_>>(),
                })
            }
        })
    }
}

impl From<&str> for HostValue {
    fn from(s: &str) -> Self {
        HostValue::String(s.into())
    }
}

impl From<String> for HostValue {
    fn from(s: String) -> Self {
        HostValue::String(s.into())
    }
}

impl From<f64> for HostValue {
    fn from(n: f64) -> Self {
        HostValue::Number(n)
    }
}

impl From<bool> for HostValue {
    fn from(b: bool) -> Self {
        HostValue::Bool(b)
    }
}

impl From<HostFunction> for HostValue {
    fn from(f: HostFunction) -> Self {
        HostValue::Function(f)
    }
}

impl From<DurableFunction> for HostValue {
    fn from(f: DurableFunction) -> Self {
        HostValue::Durable(f)
    }
}

impl From<Namespace> for HostValue {
    fn from(n: Namespace) -> Self {
        HostValue::Namespace(n)
    }
}

impl From<HostError> for HostValue {
    fn from(e: HostError) -> Self {
        HostValue::Error(Box::new(e))
    }
}

impl From<Failure> for HostValue {
    fn from(f: Failure) -> Self {
        HostValue::Failure(f)
    }
}

/// An error crossing the boundary: its name (`TypeError`, ...), message, cause, and own data such as Node's `code`.
#[derive(Clone, Debug, Default)]
pub struct HostError {
    pub name: HostString,
    pub message: HostString,
    pub cause: Option<Box<HostValue>>,
    pub fields: Vec<(HostString, HostValue)>,
}

impl HostError {
    /// An `Error`.
    pub fn new(message: impl Into<HostString>) -> Self {
        Self::named("Error", message)
    }

    /// An error of a built-in type: `TypeError`, `RangeError`, `SyntaxError`, ... Other names become `Error`.
    pub fn named(name: impl Into<HostString>, message: impl Into<HostString>) -> Self {
        Self {
            name: name.into(),
            message: message.into(),
            cause: None,
            fields: Vec::new(),
        }
    }

    /// The reference's `Host.error`: an error of the standard class `name` (`TypeError`, `RangeError`, `Error`, ...;
    /// other names make an `Error`) that a host function throws, located at the call: see [`HostValue::Located`].
    pub fn located(name: impl Into<HostString>, message: impl Into<HostString>) -> HostValue {
        HostValue::Located(Box::new(Self::named(name, message)))
    }

    pub fn with_cause(mut self, cause: impl Into<HostValue>) -> Self {
        self.cause = Some(Box::new(cause.into()));
        self
    }

    pub fn with_field(mut self, key: impl Into<HostString>, value: impl Into<HostValue>) -> Self {
        self.fields.push((key.into(), value.into()));
        self
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message == "" {
            write!(f, "{}", self.name)
        } else {
            write!(f, "{}: {}", self.name, self.message)
        }
    }
}

impl std::error::Error for HostError {}

/// A failure with its own diagnostic `kind` and `suggestions`, the reference's `Host.fail` and `Host.missing`: a host
/// function throws it (`Err(failure.into())`), and a namespace resolves a path with no function to it. Uncaught, the
/// run fails with that kind, message and suggestions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub kind: String,
    pub message: HostString,
    pub suggestions: Vec<HostString>,
}

impl Failure {
    /// `Host.fail(kind, message)`.
    pub fn new(kind: impl Into<String>, message: impl Into<HostString>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            suggestions: Vec::new(),
        }
    }

    /// `Host.missing(message)`: what a namespace gives for a path with no function, an `ExecutionFailure` unless
    /// [`Failure::kind`] says otherwise.
    pub fn missing(message: impl Into<HostString>) -> Self {
        Self::new("ExecutionFailure", message)
    }

    pub fn kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = kind.into();
        self
    }

    pub fn suggestions<S: Into<HostString>>(
        mut self,
        suggestions: impl IntoIterator<Item = S>,
    ) -> Self {
        self.suggestions = suggestions.into_iter().map(Into::into).collect();
        self
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message.to_string_lossy())
    }
}

impl std::error::Error for Failure {}

/// What a host function gives back: a value, or a value it throws (a [`HostValue::Error`] or [`HostValue::Failure`]).
pub type HostResult = Result<HostValue, HostValue>;

/// What a synchronous host function returns, the forms the reference's `Host.fn` result takes.
pub enum Returned {
    /// Its outcome now: a value, or what it throws.
    Now(HostResult),
    /// Work still pending, which reaches the program as a promise, the reference's returned Promise. It starts at the
    /// run's next handover, as the reference queues it.
    Pending(BoxFuture<'static, HostResult>),
    /// Work the program waits for before its next statement, the reference's returned Effect: the run's queued host
    /// calls start first and keep running meanwhile, and a suspend is refused until it completes. Its value reaches
    /// the program as `Now`'s does.
    Block(BoxFuture<'static, HostResult>),
}

impl From<HostResult> for Returned {
    fn from(r: HostResult) -> Self {
        Returned::Now(r)
    }
}

impl From<HostValue> for Returned {
    fn from(v: HostValue) -> Self {
        Returned::Now(Ok(v))
    }
}

/// What every call of a host function gets.
#[derive(Clone)]
pub struct Call {
    run_id: RunId,
    call: u64,
    suspending: Arc<AtomicBool>,
    /// The call's site, its line offset, and the source it is in.
    site: Option<(u32, u32, Arc<str>)>,
    raw: Option<Vec<HostString>>,
}

impl Call {
    pub(crate) fn new(
        run_id: RunId,
        call: u64,
        suspending: Arc<AtomicBool>,
        site: Option<(u32, u32, Arc<str>)>,
    ) -> Self {
        Self {
            run_id,
            call,
            suspending,
            site,
            raw: None,
        }
    }

    pub(crate) fn with_raw(mut self, raw: Option<Vec<HostString>>) -> Self {
        self.raw = raw;
        self
    }

    /// For a tagged template's tag, the source text of its strings (`strings.raw`), where its first argument has the
    /// cooked ones: `None` when the first argument is no template strings array. Not kept across a resume.
    pub fn raw_strings(&self) -> Option<Vec<HostString>> {
        self.raw.clone()
    }

    /// The 1-based line and column of the call in the program, or with
    /// [`Runtime::program_lines`](crate::Runtime::program_lines) of the nearest frame of the program when it was made.
    pub fn location(&self) -> Option<(u32, u32)> {
        let (offset, line_offset, code) = self.site.as_ref()?;
        Some(crate::run::line_col_with_offset(
            code,
            *offset,
            *line_offset,
        ))
    }

    /// The call's key, `<runId>:<callId>`: the same across a suspended run's resumes.
    pub fn key(&self) -> String {
        crate::host::call_key(&self.run_id, self.call)
    }

    /// Whether the run is being suspended: an interruption now detaches the call instead of ending it.
    pub fn suspending(&self) -> bool {
        self.suspending.load(Ordering::Relaxed)
    }
}

impl fmt::Debug for Call {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Call({})", self.key())
    }
}

/// What every call of a durable function gets: also the arguments it was called with, as they crossed.
#[derive(Clone, Debug)]
pub struct DurableCall {
    pub call: Call,
    pub args: Vec<HostValue>,
}

impl std::ops::Deref for DurableCall {
    type Target = Call;
    fn deref(&self) -> &Call {
        &self.call
    }
}

type SyncFn = dyn Fn(Vec<HostValue>, &Call) -> Returned + Send + Sync;
type AsyncFn = dyn Fn(Vec<HostValue>, Call) -> BoxFuture<'static, HostResult> + Send + Sync;

#[derive(Clone)]
pub(crate) enum Body {
    Sync(Arc<SyncFn>),
    Async(Arc<AsyncFn>),
    /// A synchronous function working on the program's values in place (`session.rs`).
    Direct(Arc<crate::session::DirectFn>),
    /// A function a resumed run lost: calling it throws this message at the call.
    Lost(Arc<str>),
    /// A live response's state, read with no call of the host (the reference's `hostGetter`).
    Getter(crate::streaming::Getter),
    /// A built-in of a live response the reference makes in the program (`getReader`): it runs as a native, with no
    /// call of the host.
    Native(Arc<NativeBody>),
}

/// The work of a `Body::Native` function: the run and the call's arguments.
pub(crate) type NativeBody =
    dyn Fn(&mut crate::vm::Vm, &[crate::value::Value]) -> crate::vm::Res + Send + Sync;

/// How a call of a host function reaches the program, the reference's `Host.Type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallType {
    /// The program waits for the function: its value, or a promise for work it left pending.
    Sync,
    /// The program gets a promise at once, and the function runs once the program's current step ends.
    Async,
    /// As `Sync`, and an object result also has hidden `then`, `catch` and `finally`.
    SyncThenable,
}

/// A handle that prevents a run from suspending (or a session from saving) while active and
/// attached to any reachable [`HostFunction`] via [`HostFunction::blocks_suspend`].
///
/// Cheap to clone (`Arc`-backed) and `Send + Sync`. Once [`SuspendGuard::release`] is called —
/// or once every host function carrying this guard becomes unreachable from the VM's roots —
/// suspending succeeds cleanly.
#[derive(Clone, Debug)]
pub struct SuspendGuard(Arc<SuspendGuardInner>);

#[derive(Debug)]
struct SuspendGuardInner {
    active: AtomicBool,
    reason: String,
    /// True when created internally for a `StreamingResponse`, preserving its exact refusal message.
    streaming_response: bool,
}

impl SuspendGuard {
    /// Creates an active guard that blocks suspension with `reason` until
    /// [`SuspendGuard::release`] is called or all guarded functions become unreachable.
    pub fn new(reason: impl Into<String>) -> Self {
        Self(Arc::new(SuspendGuardInner {
            active: AtomicBool::new(true),
            reason: reason.into(),
            streaming_response: false,
        }))
    }

    /// Internal guard for `StreamingResponse`, preserving the conformance error message format.
    pub(crate) fn streaming(label: String) -> Self {
        Self(Arc::new(SuspendGuardInner {
            active: AtomicBool::new(true),
            reason: label,
            streaming_response: true,
        }))
    }

    /// Marks the guarded resource as closed/finished so it no longer blocks suspension.
    pub fn release(&self) {
        self.0.active.store(false, Ordering::Release);
    }

    /// Returns `true` while this guard still blocks suspension.
    pub fn is_active(&self) -> bool {
        self.0.active.load(Ordering::Acquire)
    }

    /// The reason (or streaming call label) associated with this guard.
    pub fn reason(&self) -> &str {
        &self.0.reason
    }

    pub(crate) fn is_streaming(&self) -> bool {
        self.0.streaming_response
    }
}

/// A host function, the reference's `Host.fn`: it gets the program's arguments, as they crossed, and the call.
///
/// A synchronous function returns before the next statement, like `fs.readFileSync`, and may block the thread to do
/// so; work it leaves pending reaches the program as a promise. An asynchronous one hands the program a promise, and
/// its future runs on whatever drives the program.
#[derive(Clone)]
pub struct HostFunction {
    pub(crate) name: Arc<str>,
    pub(crate) length: u8,
    pub(crate) body: Body,
    pub(crate) thenable: bool,
    pub(crate) idempotent: bool,
    pub(crate) constructible: bool,
    pub(crate) takes_functions: bool,
    pub(crate) snapshot: Option<SnapshotHooks>,
    /// Whether its name is its own, even when empty; otherwise an unnamed function is named by where it is.
    pub(crate) own_name: bool,
    pub(crate) properties: Properties,
    /// The guard of the resource it was made for, which blocks a suspend while it is active and the run still
    /// reaches the function (see [`HostFunction::blocks_suspend`]).
    pub(crate) suspend_guard: Option<SuspendGuard>,
}

/// A host function's own properties in the program (see [`HostFunction::properties`]).
pub(crate) type Properties = Arc<[(HostString, HostValue)]>;

fn properties<K: Into<HostString>>(items: impl IntoIterator<Item = (K, HostValue)>) -> Properties {
    items.into_iter().map(|(k, v)| (k.into(), v)).collect()
}

impl HostFunction {
    /// A synchronous function: the program waits for it. It returns a [`HostResult`], a [`HostValue`], or a
    /// [`Returned::Pending`] future, which the program holds as a promise.
    pub fn new<R: Into<Returned>>(
        f: impl Fn(Vec<HostValue>, &Call) -> R + Send + Sync + 'static,
    ) -> Self {
        Self::with_body(Body::Sync(Arc::new(move |args, call| f(args, call).into())))
    }

    /// A synchronous function that works on the program's own values, with no copy: it reads its receiver and
    /// arguments ([`Args`](crate::Args)) and makes its value through the [`HostCtx`](crate::HostCtx) of the call, and
    /// its `Err` is what the call throws. The values are the call's only (nothing collects them meanwhile). It runs
    /// where the run computes, which for a run driven as a future may be the run's worker thread.
    pub fn direct<F>(f: F) -> Self
    where
        F: for<'a> Fn(
                &mut crate::HostCtx<'a>,
                crate::Args<'a>,
            ) -> Result<crate::Val<'a>, crate::Val<'a>>
            + Send
            + Sync
            + 'static,
    {
        Self::with_body(Body::Direct(Arc::new(f)))
    }

    /// An asynchronous function: the program gets a promise at once.
    pub fn new_async<F>(f: impl Fn(Vec<HostValue>, Call) -> F + Send + Sync + 'static) -> Self
    where
        F: Future<Output = HostResult> + Send + 'static,
    {
        Self::with_body(Body::Async(Arc::new(move |args, call| {
            Box::pin(f(args, call))
        })))
    }

    /// A function the crate makes for its own globals (a streaming response's methods), named and with a `length`.
    pub(crate) fn internal(
        name: &str,
        length: u8,
        f: impl Fn(Vec<HostValue>) -> HostResult + Send + Sync + 'static,
    ) -> Self {
        let mut made = Self::new(move |args, _: &Call| f(args));
        made.name = name.into();
        made.length = length;
        made.own_name = true;
        made
    }

    pub(crate) fn internal_async<F>(
        name: &str,
        length: u8,
        f: impl Fn(Vec<HostValue>) -> F + Send + Sync + 'static,
    ) -> Self
    where
        F: Future<Output = HostResult> + Send + 'static,
    {
        // A plain function of the reference that returns a promise: it runs at the call, and its work reaches the
        // program as a promise.
        let mut made = Self::new(move |args, _: &Call| Returned::Pending(Box::pin(f(args))));
        made.name = name.into();
        made.length = length;
        made.own_name = true;
        made
    }

    fn with_body(body: Body) -> Self {
        Self {
            name: Arc::from(""),
            length: 0,
            body,
            thenable: false,
            idempotent: false,
            constructible: false,
            takes_functions: false,
            snapshot: None,
            own_name: false,
            properties: Arc::new([]),
            suspend_guard: None,
        }
    }

    /// Ties it to the suspend guard of the resource it was made for (see
    /// [`crate::streaming::StreamingResponse`]).
    pub(crate) fn holding(mut self, guard: &Option<SuspendGuard>) -> Self {
        self.suspend_guard = guard.clone();
        self
    }

    /// Prevents [`Suspender::suspend`](crate::Suspender::suspend) and
    /// [`Session::save`](crate::Session::save) while `guard.is_active()` and this function
    /// remains reachable from the VM's roots.
    pub fn blocks_suspend(mut self, guard: &SuspendGuard) -> Self {
        self.suspend_guard = Some(guard.clone());
        self
    }

    /// A function a resumed run lost: calling it throws `message`.
    /// The getter of a live response's accessor (`get bodyUsed`, `get locked`).
    pub(crate) fn live_getter(name: &str, g: crate::streaming::Getter) -> Self {
        let mut made = Self::with_body(Body::Getter(g));
        made.name = name.into();
        made.own_name = true;
        made
    }

    pub(crate) fn native_body(
        name: &str,
        length: u8,
        f: impl Fn(&mut crate::vm::Vm, &[crate::value::Value]) -> crate::vm::Res + Send + Sync + 'static,
    ) -> Self {
        let mut made = Self::with_body(Body::Native(Arc::new(f)));
        made.name = name.into();
        made.length = length;
        made.own_name = true;
        made
    }

    pub(crate) fn lost(name: &str, message: String) -> Self {
        let mut made = Self::with_body(Body::Lost(message.into()));
        made.name = name.into();
        made.own_name = true;
        made
    }

    /// The name the program reads as the function's `name`; by default, the last part of where it is
    /// (`readFile` for `fs.readFile`).
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = Arc::from(name.into());
        self.own_name = true;
        self
    }

    /// What the program reads as the function's `length`.
    pub fn length(mut self, length: u8) -> Self {
        self.length = length;
        self
    }

    /// The reference's `"sync-thenable"` type: as a synchronous function, and an object result also has hidden
    /// `then`, `catch` and `finally`, so the program can use it directly or await it.
    ///
    /// # Panics
    ///
    /// On an asynchronous function.
    pub fn thenable(mut self) -> Self {
        assert!(
            !matches!(self.body, Body::Async(_)),
            "A sync-thenable function is synchronous."
        );
        self.thenable = true;
        self
    }

    /// Safe to run twice: a suspend interrupts a call in progress, and the resumed run calls it again with the same
    /// key. Without it, a suspend fails while a call is in progress.
    ///
    /// # Panics
    ///
    /// On a synchronous function: idempotent applies only to asynchronous ones, as in the reference.
    pub fn idempotent(mut self) -> Self {
        assert!(
            matches!(self.body, Body::Async(_)),
            "idempotent applies only to async functions."
        );
        self.idempotent = true;
        self
    }

    /// Lets a program call the function with `new`, as it would a class. `new` calls it the same way a plain call
    /// does, and the program gets what it returns.
    pub fn constructible(mut self) -> Self {
        self.constructible = true;
        self
    }

    /// Lets the program pass back a function that was inside a result, on its own or inside an argument: it arrives as
    /// the host function itself, and the run can't be suspended until the call completes. Without it, such a function
    /// is treated like any other function in an argument (see [`Translate`](crate::Translate)).
    pub fn takes_functions(mut self) -> Self {
        self.takes_functions = true;
        self
    }

    /// Own properties the function has in the program (methods, nested objects, constants), so one global or returned
    /// value is both callable and has members: `agent(prompt)` and `agent.start(options)`. They cross into the program
    /// as a result's values do.
    pub fn properties<K: Into<HostString>>(
        mut self,
        properties: impl IntoIterator<Item = (K, HostValue)>,
    ) -> Self {
        self.properties = self::properties(properties);
        self
    }

    /// Lets a saved run keep the functions inside values this function returned: `encode` gets such a value and gives
    /// plain data (JSON values and bytes); `decode` gets that data back on resume and gives a value of the same shape,
    /// whose functions the program's copies call from then on. Without it, those functions are lost on resume.
    pub fn snapshot(
        mut self,
        encode: impl Fn(&HostValue) -> Result<HostValue, HostError> + Send + Sync + 'static,
        decode: impl Fn(HostValue) -> HostValue + Send + Sync + 'static,
    ) -> Self {
        self.snapshot = Some(SnapshotHooks {
            encode: Arc::new(encode),
            decode: Arc::new(decode),
        });
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// How its calls reach the program.
    pub fn call_type(&self) -> CallType {
        match (&self.body, self.thenable) {
            (Body::Async(_), _) => CallType::Async,
            (_, true) => CallType::SyncThenable,
            _ => CallType::Sync,
        }
    }

    pub fn is_async(&self) -> bool {
        matches!(self.body, Body::Async(_))
    }

    pub fn is_idempotent(&self) -> bool {
        self.idempotent
    }

    pub fn is_constructible(&self) -> bool {
        self.constructible
    }

    pub fn accepts_functions(&self) -> bool {
        self.takes_functions
    }
}

impl fmt::Debug for HostFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[Function {}]", self.name)
    }
}

/// A host function's `snapshot` hooks; see [`HostFunction::snapshot`].
#[derive(Clone)]
pub struct SnapshotHooks {
    pub(crate) encode: Arc<SnapshotEncode>,
    pub(crate) decode: Arc<SnapshotDecode>,
}

pub type SnapshotEncode = dyn Fn(&HostValue) -> Result<HostValue, HostError> + Send + Sync;
pub type SnapshotDecode = dyn Fn(HostValue) -> HostValue + Send + Sync;

impl fmt::Debug for SnapshotHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SnapshotHooks")
    }
}

type StartFn =
    dyn Fn(Vec<HostValue>, Call) -> BoxFuture<'static, Result<Data, HostValue>> + Send + Sync;
type WaitFn = dyn Fn(Data, DurableCall) -> BoxFuture<'static, HostResult> + Send + Sync;
type CancelFn = dyn Fn(Data, DurableCall) -> BoxFuture<'static, ()> + Send + Sync;

/// A host function whose work keeps running across a suspend, the reference's `Host.durableFn`. `start` begins it
/// and gives JSON data, kept in a saved run; `wait(data)` runs right after, and again after a resume, for the result.
/// `cancel(data)` runs only when the run is interrupted, or ends with the work still running. The program always gets
/// a promise.
#[derive(Clone)]
pub struct DurableFunction {
    pub(crate) start: Arc<StartFn>,
    pub(crate) wait: Arc<WaitFn>,
    pub(crate) cancel: Arc<CancelFn>,
    pub(crate) properties: Properties,
}

impl DurableFunction {
    pub fn new<S, W, C>(
        start: impl Fn(Vec<HostValue>, Call) -> S + Send + Sync + 'static,
        wait: impl Fn(Data, DurableCall) -> W + Send + Sync + 'static,
        cancel: impl Fn(Data, DurableCall) -> C + Send + Sync + 'static,
    ) -> Self
    where
        S: Future<Output = Result<Data, HostValue>> + Send + 'static,
        W: Future<Output = HostResult> + Send + 'static,
        C: Future<Output = ()> + Send + 'static,
    {
        Self {
            start: Arc::new(move |args, call| Box::pin(start(args, call))),
            wait: Arc::new(move |data, call| Box::pin(wait(data, call))),
            cancel: Arc::new(move |data, call| Box::pin(cancel(data, call))),
            properties: Arc::new([]),
        }
    }

    /// Own properties the function has in the program, as [`HostFunction::properties`].
    pub fn properties<K: Into<HostString>>(
        mut self,
        properties: impl IntoIterator<Item = (K, HostValue)>,
    ) -> Self {
        self.properties = self::properties(properties);
        self
    }
}

impl fmt::Debug for DurableFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[DurableFunction]")
    }
}

/// What a namespace gives for a path: the function a call reaches, or the failure the call throws.
pub enum Resolved {
    Function(HostFunction),
    Durable(DurableFunction),
    Missing(Failure),
}

impl From<HostFunction> for Resolved {
    fn from(f: HostFunction) -> Self {
        Resolved::Function(f)
    }
}

impl From<DurableFunction> for Resolved {
    fn from(f: DurableFunction) -> Self {
        Resolved::Durable(f)
    }
}

impl From<Failure> for Resolved {
    fn from(f: Failure) -> Self {
        Resolved::Missing(f)
    }
}

type KeysFn = dyn Fn(&[HostString]) -> Result<Vec<HostString>, HostValue> + Send + Sync;
type ResolveFn = dyn Fn(&[HostString]) -> Resolved + Send + Sync;

/// A lazy object of host functions, for sets of functions too large to build as objects, the reference's `Host.namespace`.
/// `keys(path)` lists the names under a path, for `Object.keys` and `for...in`, or fails with what `Object.keys` then
/// throws (a [`Failure`], say); `resolve(path)` gives the function a call reaches, or a failure (see
/// [`Failure::missing`]) the call throws. Any path can be read, so `ns.a.b` is a path
/// whether or not anything is there.
#[derive(Clone)]
pub struct Namespace {
    pub(crate) keys: Arc<KeysFn>,
    pub(crate) resolve: Arc<ResolveFn>,
}

impl Namespace {
    pub fn new<R: Into<Resolved>>(
        keys: impl Fn(&[HostString]) -> Result<Vec<HostString>, HostValue> + Send + Sync + 'static,
        resolve: impl Fn(&[HostString]) -> R + Send + Sync + 'static,
    ) -> Self {
        Self {
            keys: Arc::new(keys),
            resolve: Arc::new(move |path| resolve(path).into()),
        }
    }
}

impl fmt::Debug for Namespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[Namespace]")
    }
}
