//! Crossing the host boundary as JSON copies, `JSON.stringify`/`JSON.parse`, and console formatting.

use std::fmt::Write as _;

use crate::accessors::Got;
use crate::object::*;

use crate::value::{Id, Slot, Value, write_num};
use crate::vm::{Res, Vm};
use crate::{Data, DiagnosticKind, HostString};

/// The deepest nesting a value may have where it crosses between the program and the host, and `JSON.stringify`
/// copies on its fast path, unless [`Limits::max_value_depth`](crate::Limits::max_value_depth) says otherwise.
pub const DEFAULT_VALUE_DEPTH: usize = 256;
/// The most [`Limits::max_value_depth`](crate::Limits::max_value_depth) may be. The copies recurse on the native stack
/// once a level; at this depth they fit the stack a run has (measured in `tests/value_depth.rs`).
pub const MAX_VALUE_DEPTH_LIMIT: usize = 256;
/// The depth the walk that runs a program's `toJSON`s and awaits promises allows, at the least.
const WALK_DEPTH: usize = 100;
/// How deep `console.log` formats a value.
const MAX_CONSOLE_DEPTH: usize = 32;

impl Vm {
    /// The run's `max_value_depth`.
    #[inline]
    pub(crate) fn value_depth(&self) -> usize {
        self.limits.max_value_depth.unwrap_or(DEFAULT_VALUE_DEPTH)
    }

    /// The depth the walk allows: its own, or the run's `max_value_depth` when that is deeper.
    pub(crate) fn walk_depth(&self) -> usize {
        self.value_depth().max(WALK_DEPTH)
    }
}

/// A string of the result, decoded from run text (a carrier keeps unpaired surrogates: see `strings`).
pub(crate) fn host_data(vm: &Vm, s: crate::strings::StrId) -> Data {
    Data::String(HostString::from_run_text(vm.text(s)))
}

/// Host data as a fresh program value, bounded by `vm.value_depth()`, failing with a `TypeError` past it.
pub fn from_data_bounded(vm: &mut Vm, d: &crate::Data) -> Res {
    from_data_at(vm, d, 0)
}

#[allow(clippy::question_mark)]
fn from_data_at(vm: &mut Vm, d: &crate::Data, depth: usize) -> Res {
    use crate::Data;
    if depth > vm.value_depth() {
        let msg = format!(
            "Value exceeds the maximum value depth of {}.",
            vm.value_depth()
        );
        return Err(vm.type_error(&msg));
    }
    match d {
        Data::Array(items) => array_from_data(vm, items, depth),
        Data::Object(fields) => object_from_data(vm, fields, depth),
        _ => Ok(leaf_from_data(vm, d)),
    }
}

#[allow(clippy::question_mark)]
fn array_from_data(vm: &mut Vm, items: &[crate::Data], depth: usize) -> Res {
    let mut vals = Vec::with_capacity(items.len());
    for item in items {
        match from_data_at(vm, item, depth + 1) {
            Ok(v) => vals.push(v),
            Err(e) => return Err(e),
        }
    }
    Ok(vm.new_array(vals))
}

#[allow(clippy::question_mark)]
fn object_from_data(vm: &mut Vm, fields: &[(crate::HostString, crate::Data)], depth: usize) -> Res {
    let id = vm.new_object();
    for (k, v) in fields {
        match from_data_at(vm, v, depth + 1) {
            Ok(val) => {
                let a = vm.atoms.intern(&k.to_run_text());
                vm.define(id, a, val);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(Value::Obj(id))
}

#[cfg_attr(debug_assertions, inline(never))]
fn leaf_from_data(vm: &mut Vm, d: &crate::Data) -> Value {
    use crate::Data;
    match d {
        Data::Null => Value::Null,
        Data::FunctionMarker => Value::Undef,
        Data::Bool(b) => Value::Bool(*b),
        Data::Number(n) => Value::Num(n.as_f64().unwrap_or(f64::NAN)),
        Data::String(s) => vm.string_val(s.to_run_text()),
        Data::Array(_) | Data::Object(_) => Value::Undef,
    }
}

/// Host data as a fresh program value, its strings exactly as the host gave them.
pub fn from_data(vm: &mut Vm, d: &crate::Data) -> Value {
    use crate::Data;
    match d {
        Data::Null => Value::Null,
        Data::FunctionMarker => Value::Undef,
        Data::Bool(b) => Value::Bool(*b),
        Data::Number(n) => Value::Num(n.as_f64().unwrap_or(f64::NAN)),
        Data::String(s) => vm.string_val(s.to_run_text()),
        Data::Array(items) => {
            let vals = items.iter().map(|i| from_data(vm, i)).collect();
            vm.new_array(vals)
        }
        Data::Object(fields) => {
            let id = vm.new_object();
            for (k, v) in fields {
                let val = from_data(vm, v);
                let a = vm.atoms.intern(&k.to_run_text());
                vm.define(id, a, val);
            }
            Value::Obj(id)
        }
    }
}

pub(crate) fn data_number(n: f64) -> Data {
    if n.fract() == 0.0 && n.abs() < 9.2e18 {
        return Data::Number((n as i64).into());
    }
    serde_json::Number::from_f64(n)
        .map(Data::Number)
        .unwrap_or(Data::Null)
}

/// A program value as the host sees it: what `JSON.stringify` would serialize, plus the boundary table. Built as
/// `Data`, not `Json`, so an object keeps its keys in the program's order whatever order `serde_json` keeps.
pub fn to_data(vm: &mut Vm, v: &Value) -> Result<Data, Value> {
    let mut stack = Vec::new();
    Ok(to_data_inner(vm, v, Key::Empty, &mut stack)?.unwrap_or(Data::Null))
}

fn to_data_inner(
    vm: &mut Vm,
    v: &Value,
    key: Key,
    stack: &mut Vec<Id>,
) -> Result<Option<Data>, Value> {
    if_labels! {
        let v = &vm.crossed(*v);
    }
    let v = apply_to_json(vm, v, key, None)?;
    let v = crate::builtins::exotic::json_value(vm, &v, true)?;
    if_labels! {
        let v = vm.crossed(v);
    }
    Ok(Some(match &v {
        Value::Null => Data::Null,
        Value::Bool(b) => Data::Bool(*b),
        Value::Num(n) => data_number(*n),
        Value::Str(s) => host_data(vm, *s),
        Value::Undef | Value::Uninit | Value::Sym(_) => return Ok(None),
        Value::Token(_) => Data::Object(Vec::new()),
        Value::Big(_) => return Err(crate::builtins::bigint::json_error(vm, true)),
        #[cfg(feature = "labels")]
        Value::Lbl(_) => return Ok(None),
        Value::Obj(id) => {
            let id = *id;
            if vm.heap[id as usize].is_callable() {
                return Ok(crate::cross::marked(vm));
            }
            if stack.contains(&id) {
                return Err(vm.type_error("Converting circular structure to JSON"));
            }
            if stack.len() >= vm.value_depth() {
                let msg = format!("Data is nested more than {} levels deep.", vm.value_depth());
                return Err(invalid_data(vm, &msg));
            }
            stack.push(id);
            vm.densify(id)?;
            let out = match &vm.heap[id as usize].kind {
                Kind::Array(items) => {
                    let items = items.clone();
                    let mut out = Vec::with_capacity(items.len());
                    for (i, &item) in items.iter().enumerate() {
                        out.push(
                            to_data_inner(vm, &item.get(), Key::Index(i), stack)?
                                .unwrap_or(Data::Null),
                        );
                    }
                    Data::Array(out)
                }
                Kind::Set(s) => {
                    let items: Vec<Value> = s.iter().collect();
                    let mut out = Vec::with_capacity(items.len());
                    for (i, item) in items.iter().enumerate() {
                        out.push(
                            to_data_inner(vm, item, Key::Index(i), stack)?.unwrap_or(Data::Null),
                        );
                    }
                    Data::Array(out)
                }
                Kind::Error(_) => {
                    let mut map = Vec::new();
                    // What it is made of crosses as the rest of the result does (`Vm::crossed`).
                    let (name, message, _set) = error_parts_labeled(vm, id);
                    #[cfg(feature = "labels")]
                    vm.crossed_set(_set);
                    map.push((
                        "name".into(),
                        Data::String(HostString::from_run_text(&name)),
                    ));
                    map.push((
                        "message".into(),
                        Data::String(HostString::from_run_text(&message)),
                    ));
                    for (k, val) in vm.own_entries(id) {
                        let ks = vm.atoms.text(k).to_owned();
                        if ks == "__proto__" || ks == "name" || ks == "message" {
                            continue;
                        }
                        if let Some(j) = to_data_inner(vm, &val, Key::Atom(k), stack)? {
                            map.push((HostString::from_run_text(&ks), j));
                        }
                    }
                    Data::Object(map)
                }
                Kind::Ordinary | Kind::HostItems(_) | Kind::Arguments(_) => {
                    let mut map = Vec::new();
                    for (k, val) in vm.own_entries(id) {
                        if vm.atoms.text(k) == "__proto__" {
                            continue;
                        }
                        if let Some(j) = to_data_inner(vm, &val, Key::Atom(k), stack)? {
                            map.push((HostString::from_run_text(vm.text(vm.atoms.atom_str(k))), j));
                        }
                    }
                    Data::Object(map)
                }
                _ => Data::Object(Vec::new()),
            };
            stack.pop();
            out
        }
    }))
}

fn invalid_data(vm: &mut Vm, msg: &str) -> Value {
    let p = vm.realm.type_error_proto;
    vm.failure(p, msg, DiagnosticKind::InvalidDataValue)
}

/// The key a value is serialized under, materialized only when a `toJSON` or replacer needs it.
#[derive(Clone, Copy)]
pub enum Key {
    Empty,
    Index(usize),
    Atom(Atom),
}

fn key_value(vm: &mut Vm, key: Key) -> Value {
    match key {
        Key::Empty => vm.static_str(""),
        Key::Index(i) => vm.string_val(i.to_string()),
        Key::Atom(a) => vm.atom_val(a),
    }
}

fn apply_to_json(vm: &mut Vm, v: &Value, key: Key, mode: Option<&Mode>) -> Res {
    if let Value::Big(_) = v {
        let k = vm.names.to_json;
        let f = vm.get(v, k)?;
        if vm.callable_through(&f) {
            let kv = key_value(vm, key);
            return vm.call_through(&f, *v, &[kv]);
        }
        return Ok(*v);
    }
    if let Value::Obj(id) = v
        && !matches!(
            vm.heap[*id as usize].kind,
            Kind::Promise(_)
                | Kind::Closure(_)
                | Kind::Native { .. }
                | Kind::Bound(_)
                | Kind::Namespace(_)
        )
    {
        let k = vm.names.to_json;
        let f = vm.get_obj(*id, k);
        if vm.callable_through(&f) {
            // The native walk calls only Date's and URL's own; any other makes it start over as the internal walk.
            if let Some(mode) = mode
                && !native_to_json(vm, &f)
            {
                mode.restart.set(true);
                return Ok(Value::Undef);
            }
            let kv = key_value(vm, key);
            return vm.call_through(&f, *v, &[kv]);
        }
    }
    Ok(*v)
}

pub fn error_parts(vm: &mut Vm, id: Id) -> (String, String) {
    let (name, message, _set) = error_parts_labeled(vm, id);
    // Shown in label mode (`console`, `JSON.stringify`, a diagnostic), the labels of what it is made of are met.
    #[cfg(feature = "labels")]
    if vm.in_label_mode() {
        vm.label_seen(_set);
    }
    (name, message)
}

/// An error's name and message, and the labels of the values they are made of (0 without labels).
pub fn error_parts_labeled(vm: &mut Vm, id: Id) -> (String, String, u32) {
    let (nk, mk) = (vm.names.name, vm.names.message);
    let (name, message) = (vm.peek(id, nk), vm.peek(id, mk));
    // A labeled part is its value's text. One that is an object converts as a labeled value does (`Vm::convert_through`):
    // in label mode the program's `toString` gets it labeled, and elsewhere it calls nothing and is empty.
    #[cfg(feature = "labels")]
    let ((name, a), (message, b)) = {
        let part = |vm: &Vm, v: Value| match vm.unlabel(&v) {
            (Value::Obj(_), set) => (v, set),
            plain => plain,
        };
        (part(vm, name), part(vm, message))
    };
    #[cfg(feature = "labels")]
    let set = vm.union(a, b);
    #[cfg(not(feature = "labels"))]
    let set = 0;
    let name = match name {
        Value::Undef => "Error".to_owned(),
        v => vm.quiet_string(&v),
    };
    let message = match message {
        Value::Undef => String::new(),
        v => vm.quiet_string(&v),
    };
    (name, message, set)
}

/// `Error.prototype.toString`.
pub fn error_to_string(vm: &mut Vm, id: Id) -> String {
    let (name, message) = error_parts(vm, id);
    error_text(name, message)
}

/// An error's text of its name and message, as `Error.prototype.toString` makes it.
pub fn error_text(name: String, message: String) -> String {
    if message.is_empty() {
        return name;
    }
    if name.is_empty() {
        return message;
    }
    format!("{name}: {message}")
}

// ---------- JSON.stringify ----------

pub struct Stringify {
    pub indent: String,
    pub replacer_fn: Option<Value>,
    pub allow: Option<Vec<Atom>>,
}

/// How `JSON.stringify` runs in the reference, for its fuel: a native walk, or its internal bytecode walk
/// (`$vmJsonWalk`), which a replacer, a property list, a `toJSON` other than Date's and URL's, a promise, or more than
/// `REVISITS` visits of objects it has seen already need. The native walk (`write_json`, which calls no program code)
/// stops (`restart`) at the first value that needs the other, before it calls anything, and the stringify starts over
/// as that walk, which runs in a native frame (`stringify_step`).
struct Mode {
    restart: std::cell::Cell<bool>,
    /// The stamp of a native walk (see `Vm::start_json_walk`); one nested in another keeps the objects it has seen.
    stamp: u32,
    seen: std::cell::RefCell<rustc_hash::FxHashSet<Id>>,
    revisits: std::cell::Cell<u32>,
    /// The run's value depth, past which the walk stops.
    max: usize,
    /// `Object.prototype` and its chain have neither `toJSON` nor any program accessor.
    clean_obj_proto: bool,
    /// `Array.prototype` and its chain have neither `toJSON` nor any program accessor.
    clean_arr_proto: bool,
    /// Whether `BigInt.prototype` (or `Object.prototype` before lazy init) has `toJSON`.
    has_bigint_to_json: bool,
    /// Whether any exotic JSON-form built-in group (`bytes`, `typed`, `web`) is loaded.
    may_have_exotic_forms: bool,
}

/// The visits of objects seen already the reference's native walk allows (its `VISIT_BUDGET`): it gives up at the
/// last.
const REVISITS: u32 = 2048;

impl Mode {
    fn new(vm: &mut Vm) -> Self {
        let tk = vm.names.to_json;
        let obj_proto = vm.realm.object_proto;
        let arr_proto = vm.realm.array_proto;
        let clean_obj_proto = !vm.accessors_on_chain(obj_proto) && !vm.has_key(obj_proto, tk);
        let clean_arr_proto = !vm.accessors_on_chain(arr_proto) && !vm.has_key(arr_proto, tk);
        let has_bigint_to_json = if vm.realm.std.bigint != 0 {
            vm.has_key(vm.realm.std.bigint, tk)
        } else {
            vm.has_key(obj_proto, tk)
        };
        let may_have_exotic_forms = crate::builtins::exotic::may_have_json_forms(vm);
        Self {
            restart: std::cell::Cell::new(false),
            stamp: vm.start_json_walk().unwrap_or(0),
            seen: Default::default(),
            revisits: std::cell::Cell::new(REVISITS),
            max: vm.value_depth(),
            clean_obj_proto,
            clean_arr_proto,
            has_bigint_to_json,
            may_have_exotic_forms,
        }
    }

    /// Counts a native walk's visit of `id`; whether the walk gives up there. A function is not counted, and a promise
    /// makes the walk give up anyway.
    #[inline(always)]
    fn revisited(&self, vm: &mut Vm, id: Id) -> bool {
        let first = if self.stamp != 0
            && !((id as usize) < vm.heap.base_len() && vm.heap.is_base_shared())
        {
            let o = &mut vm.heap[id as usize];
            std::mem::replace(&mut o.visit, self.stamp) != self.stamp
        } else {
            self.seen.borrow_mut().insert(id)
        };
        if first
            || vm.heap[id as usize].is_callable()
            || matches!(vm.heap[id as usize].kind, Kind::Promise(_))
        {
            return false;
        }
        let left = self.revisits.get() - 1;
        self.revisits.set(left);
        left == 0
    }

    /// Ends the walk, so another native walk may stamp objects.
    fn end(&self, vm: &mut Vm) {
        if self.stamp != 0 {
            vm.json_walk = 0;
        }
    }
}

/// `JSON.stringify` on the reference's native walk: its result (`Value::Str` or `Value::Undef`), or `None` when it
/// needs the internal walk (`enter_stringify`).
pub fn stringify(vm: &mut Vm, v: &Value, opts: &Stringify) -> Result<Option<Value>, Value> {
    if opts.replacer_fn.is_some() || opts.allow.is_some() {
        return Ok(None);
    }
    let mode = Mode::new(vm);
    let out = stringify_in(vm, v, opts, &mode);
    mode.end(vm);
    let out = out?;
    Ok(if mode.restart.get() { None } else { Some(out) })
}

fn stringify_in(vm: &mut Vm, v: &Value, opts: &Stringify, mode: &Mode) -> Result<Value, Value> {
    let mut out = SCRATCH.take();
    out.clear();
    let mut stack = Vec::new();
    // The holder `{ "": v }` the reference makes, though nothing here reads it.
    let holder = vm.new_object();
    let empty = vm.atoms.intern_static("");
    vm.define(holder, empty, *v);
    let r = write_json(vm, &mut out, Key::Empty, *v, opts, mode, &mut stack, "");
    match r {
        Ok(true) if !mode.restart.get() => {
            if out.capacity() <= SCRATCH_CAP {
                let val = vm.string_of_str(&out);
                out.clear();
                SCRATCH.set(out);
                Ok(val)
            } else {
                Ok(vm.string_val(out))
            }
        }
        Ok(_) => {
            restore_scratch(out);
            Ok(Value::Undef)
        }
        Err(e) => {
            restore_scratch(out);
            Err(e)
        }
    }
}

/// Whether `f` is Date's or URL's own built-in `Kind::Native` `toJSON` (never a program or host
/// replacement assigned to `Date.prototype.toJSON` / `URL.prototype.toJSON`), which the native
/// walk applies directly without executing program code.
fn native_to_json(vm: &mut Vm, f: &Value) -> bool {
    let Value::Obj(fn_id) = *f else {
        return false;
    };
    let k = vm.names.to_json;
    let expected_len = match &vm.heap[fn_id as usize].kind {
        Kind::Native {
            f: func,
            data,
            name,
            length,
            ctor: false,
            ..
        } if *name == k
            && *data == Slot::UNDEF
            && !std::ptr::fn_addr_eq(*func, crate::host::host_native as crate::vm::NativeFn) =>
        {
            *length
        }
        _ => return false,
    };
    let (date, url) = (vm.realm.std.date, vm.realm.std.url);
    [(date, 1u8), (url, 0u8)]
        .into_iter()
        .filter(|&(p, len)| p != 0 && len == expected_len)
        .any(|(p, _)| matches!(vm.get_obj(p, k), Value::Obj(a) if a == fn_id))
}

/// The native walk: writes `v` (`holder[key]`) and says whether it wrote anything.
#[allow(clippy::too_many_arguments)]
// Without `?`, whose temporaries each take a slot of a debug build's frame, at every level of a value.
#[allow(clippy::question_mark)]
fn write_json(
    vm: &mut Vm,
    out: &mut String,
    key: Key,
    v: Value,
    opts: &Stringify,
    mode: &Mode,
    stack: &mut Vec<Id>,
    gap: &str,
) -> Result<bool, Value> {
    // Its parts are apart, so that the frames each level of a value takes stay small (see `tests/value_depth.rs`).
    let id = match write_head(vm, out, key, v, opts, mode, stack, gap) {
        Ok(Written::Open(id)) => id,
        Ok(Written::Done(written)) => return Ok(written),
        Err(e) => return Err(e),
    };
    stack.push(id);
    let inner_owned: String;
    let inner: &str = if opts.indent.is_empty() {
        ""
    } else {
        inner_owned = format!("{gap}{}", opts.indent);
        &inner_owned
    };
    let r = if matches!(vm.heap[id as usize].kind, Kind::Array(_)) {
        write_items(vm, out, id, opts, mode, stack, gap, inner)
    } else {
        write_fields(vm, out, id, opts, mode, stack, gap, inner)
    };
    if let Err(e) = r {
        return Err(e);
    }
    stack.pop();
    if out.len() > crate::ops::MAX_STRING_LEN {
        return Err(vm.range_error("Invalid string length"));
    }
    Ok(true)
}

/// What `write_head` did with a value: wrote it (or nothing, `false`), or found the object it opens.
enum Written {
    Done(bool),
    Open(Id),
}

#[allow(clippy::too_many_arguments)]
// Apart in a debug build, to keep the frames of a deep value small; inlined in a release build, where with labels it
// grows past what the inliner takes on its own.
#[cfg_attr(debug_assertions, inline(never))]
#[cfg_attr(all(feature = "labels", not(debug_assertions)), inline(always))]
fn write_head(
    vm: &mut Vm,
    out: &mut String,
    key: Key,
    v: Value,
    opts: &Stringify,
    mode: &Mode,
    stack: &mut Vec<Id>,
    gap: &str,
) -> Result<Written, Value> {
    if mode.restart.get() {
        return Ok(Written::Done(false));
    }
    // A labeled value is written as its value, its labels going to the text.
    if_labels! {
        let v = vm.seen(v);
    }
    // Every value is checked, a primitive too: the native walk stops past the run's value depth.
    if stack.len() > mode.max {
        let msg = format!("Value exceeds the maximum depth of {}.", mode.max);
        return Err(vm.range_error(&msg));
    }
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if b { "true" } else { "false" }),
        Value::Num(n) => write_number(out, n),
        Value::Str(s) => quote_str(vm, out, s),
        // The reference's walk takes a symbol for an object with no fields.
        Value::Sym(_) | Value::Token(_) => out.push_str("{}"),
        Value::Undef | Value::Uninit => return Ok(Written::Done(false)),
        // A BigInt's `toJSON` is the program's, which the internal walk calls.
        Value::Big(_) => {
            if mode.has_bigint_to_json {
                mode.restart.set(true);
                return Ok(Written::Done(false));
            }
            return Err(crate::builtins::bigint::json_error(vm, false));
        }
        // Seen through above: a labeled value never holds another.
        #[cfg(feature = "labels")]
        Value::Lbl(_) => unreachable!("a labeled value holds no labeled value"),
        Value::Obj(id) => {
            if mode.revisited(vm, id) {
                mode.restart.set(true);
                return Ok(Written::Done(false));
            }
            let tk = vm.names.to_json;
            let o = &vm.heap[id as usize];
            let clean_proto = match (&o.kind, o.proto()) {
                (Kind::Ordinary, Some(p)) => p == vm.realm.object_proto && mode.clean_obj_proto,
                (Kind::Array(_), Some(p)) => p == vm.realm.array_proto && mode.clean_arr_proto,
                (Kind::Ordinary | Kind::Array(_), None) => true,
                _ => false,
            };
            if clean_proto && o.flags & ACCESSORS == 0 && o.props.find(tk, &vm.shapes).is_none() {
                let is_array = matches!(o.kind, Kind::Array(_));
                if stack.contains(&id) {
                    return Err(vm.type_error("Converting circular structure to JSON"));
                }
                if stack.len() > 512 {
                    return Err(vm.range_error("Maximum call stack size exceeded"));
                }
                if is_array {
                    vm.densify(id)?;
                }
                return Ok(Written::Open(id));
            }
            return write_head_obj_slow(vm, out, key, id, opts, mode, stack, gap);
        }
    }
    if out.len() > crate::ops::MAX_STRING_LEN {
        return Err(vm.range_error("Invalid string length"));
    }
    Ok(Written::Done(true))
}

/// Whether `id` (`Kind::Error`) has an object-valued `name` or `message` that could invoke program
/// `toString` or `[Symbol.toPrimitive]` inside `error_parts_labeled -> vm.quiet_string`.
fn error_has_object_part(vm: &mut Vm, id: Id) -> bool {
    let (nk, mk) = (vm.names.name, vm.names.message);
    for k in [nk, mk] {
        let v = vm.peek(id, k);
        if_labels! {
            let v = vm.unlabel(&v).0;
        }
        if matches!(v, Value::Obj(_)) {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
#[cold]
#[inline(never)]
fn write_head_obj_slow(
    vm: &mut Vm,
    out: &mut String,
    key: Key,
    id: Id,
    opts: &Stringify,
    mode: &Mode,
    stack: &mut Vec<Id>,
    gap: &str,
) -> Result<Written, Value> {
    // Program getters (and object-valued Error `name`/`message`, whose conversion could run user
    // `toString`/`[Symbol.toPrimitive]`) run in the internal walk so native `write_json` never
    // executes program code.
    let (tk, nk, mk) = (vm.names.to_json, vm.names.name, vm.names.message);
    if vm.heap[id as usize].flags & ACCESSORS != 0
        || vm.has_program_getter(id, tk)
        || (matches!(vm.heap[id as usize].kind, Kind::Error(_))
            && (vm.has_program_getter(id, nk)
                || vm.has_program_getter(id, mk)
                || error_has_object_part(vm, id)))
    {
        mode.restart.set(true);
        return Ok(Written::Done(false));
    }
    let v = Value::Obj(id);
    let mut v = apply_to_json(vm, &v, key, Some(mode))?;
    // `toJSON` gave a labeled value: written as its value, its labels going to the text.
    #[cfg(feature = "labels")]
    {
        v = vm.seen(v);
    }
    if mode.may_have_exotic_forms {
        let headers =
            matches!(v, Value::Obj(id) if matches!(vm.heap[id as usize].kind, Kind::Headers(_)));
        v = crate::builtins::exotic::json_value(vm, &v, false)?;
        // Headers are JSON of their own in the reference, a record of their entries: neither the replacer nor the
        // walk reaches inside, though a property list still picks among them.
        if headers {
            let mode = Mode::new(vm);
            let r = write_json(vm, out, key, v, opts, &mode, stack, gap);
            mode.end(vm);
            return r.map(Written::Done);
        }
    }
    match &v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Num(n) => write_number(out, *n),
        Value::Str(s) => quote_str(vm, out, *s),
        // The reference's walk takes a symbol for an object with no fields.
        Value::Sym(_) | Value::Token(_) => out.push_str("{}"),
        Value::Big(_) => return Err(crate::builtins::bigint::json_error(vm, false)),
        Value::Undef | Value::Uninit => return Ok(Written::Done(false)),
        // Seen through above: a labeled value never holds another.
        #[cfg(feature = "labels")]
        Value::Lbl(_) => unreachable!("a labeled value holds no labeled value"),
        Value::Obj(id) => {
            let id = *id;
            if vm.heap[id as usize].is_callable() {
                return Ok(Written::Done(false));
            }
            if matches!(vm.heap[id as usize].kind, Kind::Promise(_)) {
                mode.restart.set(true);
                return Ok(Written::Done(false));
            }
            if stack.contains(&id) {
                return Err(vm.type_error("Converting circular structure to JSON"));
            }
            if stack.len() > 512 {
                return Err(vm.range_error("Maximum call stack size exceeded"));
            }
            if matches!(vm.heap[id as usize].kind, Kind::Array(_)) {
                vm.densify(id)?;
            }
            return Ok(Written::Open(id));
        }
    }
    if out.len() > crate::ops::MAX_STRING_LEN {
        return Err(vm.range_error("Invalid string length"));
    }
    Ok(Written::Done(true))
}

#[allow(clippy::too_many_arguments)]
fn write_items(
    vm: &mut Vm,
    out: &mut String,
    id: Id,
    opts: &Stringify,
    mode: &Mode,
    stack: &mut Vec<Id>,
    gap: &str,
    inner: &str,
) -> Result<(), Value> {
    let len = match &vm.heap[id as usize].kind {
        Kind::Array(items) => items.len(),
        _ => 0,
    };
    if len == 0 {
        out.push_str("[]");
        return Ok(());
    }
    out.push('[');
    for i in 0..len {
        if i > 0 {
            out.push(',');
        }
        if !opts.indent.is_empty() {
            out.push('\n');
            out.push_str(inner);
        }
        let item = array_item(vm, id, i);
        match write_json(vm, out, Key::Index(i), item, opts, mode, stack, inner) {
            Ok(true) => {}
            Ok(false) => out.push_str("null"),
            Err(e) => return Err(e),
        }
        if mode.restart.get() {
            break;
        }
    }
    if !opts.indent.is_empty() {
        out.push('\n');
        out.push_str(gap);
    }
    out.push(']');
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(debug_assertions), inline(always))]
fn write_field(
    vm: &mut Vm,
    out: &mut String,
    k: Atom,
    val: Value,
    opts: &Stringify,
    mode: &Mode,
    stack: &mut Vec<Id>,
    inner: &str,
    first: &mut bool,
) -> Result<(), Value> {
    let mark = out.len();
    if !*first {
        out.push(',');
    }
    if !opts.indent.is_empty() {
        out.push('\n');
        out.push_str(inner);
    }
    quote_str(vm, out, vm.atoms.atom_str(k));
    out.push(':');
    if !opts.indent.is_empty() {
        out.push(' ');
    }
    match write_json(vm, out, Key::Atom(k), val, opts, mode, stack, inner) {
        Ok(true) => *first = false,
        Ok(false) => out.truncate(mark),
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Reads the `i`-th slot of a `Props::Shaped*` object if it is an enumerable string property.
#[inline(always)]
fn shaped_enumerable_slot(vm: &Vm, id: Id, i: usize) -> Option<(Atom, Value)> {
    let p = vm.heap[id as usize].props.get_at(i, &vm.shapes)?;
    if p.flags & ENUMERABLE == 0 || p.key <= SYM_LAST {
        return None;
    }
    Some((p.key, p.value()))
}

#[allow(clippy::too_many_arguments)]
fn write_fields(
    vm: &mut Vm,
    out: &mut String,
    id: Id,
    opts: &Stringify,
    mode: &Mode,
    stack: &mut Vec<Id>,
    gap: &str,
    inner: &str,
) -> Result<(), Value> {
    if opts.allow.is_none() && matches!(vm.heap[id as usize].kind, Kind::Ordinary) {
        match &vm.heap[id as usize].props {
            Props::Empty => {
                out.push_str("{}");
                return Ok(());
            }
            Props::Inline1 { key, value, flags } => {
                if *flags & ENUMERABLE == 0 || *key <= SYM_LAST {
                    out.push_str("{}");
                    return Ok(());
                }
                if *flags & (ACCESSOR | PENDING_STACK) == 0 && !value.is_uninit() {
                    let (k, val) = (*key, value.get());
                    out.push('{');
                    let mut first = true;
                    write_field(vm, out, k, val, opts, mode, stack, inner, &mut first)?;
                    if !first && !opts.indent.is_empty() {
                        out.push('\n');
                        out.push_str(gap);
                    }
                    out.push('}');
                    return Ok(());
                }
            }
            Props::Shaped2 { shape, .. }
            | Props::Shaped4 { shape, .. }
            | Props::Shaped8 { shape, .. }
            | Props::Shaped16 { shape, .. }
            | Props::Shaped32 { shape, .. }
            | Props::Shaped64 { shape, .. } => {
                let shape = *shape;
                if shape.is_empty() {
                    out.push_str("{}");
                    return Ok(());
                }
                let desc = vm.shapes.get(shape);
                let len = desc.len();
                let mut plain = true;
                for (i, &(k, ())) in desc.keys.iter().enumerate() {
                    if desc.flags_at(i) & ENUMERABLE == 0 || k <= SYM_LAST {
                        continue;
                    }
                    if vm.atoms.index(k).is_some() {
                        plain = false;
                        break;
                    }
                }
                if plain {
                    out.push('{');
                    let mut first = true;
                    for i in 0..len {
                        let Some((k, val)) = shaped_enumerable_slot(vm, id, i) else {
                            continue;
                        };
                        write_field(vm, out, k, val, opts, mode, stack, inner, &mut first)?;
                        if mode.restart.get() {
                            break;
                        }
                    }
                    if !first && !opts.indent.is_empty() {
                        out.push('\n');
                        out.push_str(gap);
                    }
                    out.push('}');
                    return Ok(());
                }
            }
            _ => {}
        }
    }
    write_fields_slow(vm, out, id, opts, mode, stack, gap, inner)
}

#[allow(clippy::too_many_arguments)]
#[cold]
#[inline(never)]
fn write_fields_slow(
    vm: &mut Vm,
    out: &mut String,
    id: Id,
    opts: &Stringify,
    mode: &Mode,
    stack: &mut Vec<Id>,
    gap: &str,
    inner: &str,
) -> Result<(), Value> {
    let entries = json_entries(vm, id, opts.allow.as_deref());
    out.push('{');
    let mut first = true;
    for (k, val) in entries {
        write_field(vm, out, k, val, opts, mode, stack, inner, &mut first)?;
        if mode.restart.get() {
            break;
        }
    }
    if !first && !opts.indent.is_empty() {
        out.push('\n');
        out.push_str(gap);
    }
    out.push('}');
    Ok(())
}

#[inline(always)]
fn write_number(out: &mut String, n: f64) {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        write_int(out, n);
    } else if n.is_finite() {
        write_num(out, n);
    } else {
        out.push_str("null");
    }
}

/// Writes a safe integer as `write_num` does, without the formatting machinery.
fn write_int(out: &mut String, n: f64) {
    if n < 0.0 {
        out.push('-');
    }
    out.push_str(digits(&mut [0; 20], n.abs() as u64));
}

/// The decimal digits of `n`, written into `buf`.
fn digits(buf: &mut [u8; 20], n: u64) -> &str {
    let mut rest = n;
    let mut at = buf.len();
    loop {
        at -= 1;
        buf[at] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[at..]).unwrap_or_default()
}

/// The element at `i` of the dense array `id`, a hole as undefined.
#[inline(always)]
fn array_item(vm: &Vm, id: Id, i: usize) -> Value {
    match &vm.heap[id as usize].kind {
        Kind::Array(items) => match items.get(i) {
            Some(&s) if !s.is_uninit() => s.get(),
            _ => Value::Undef,
        },
        _ => Value::Undef,
    }
}

/// The properties an object serializes, in order: an error's name and message first, then its own entries; only the
/// listed ones, in the list's order, when there is a property list.
fn json_entries(vm: &mut Vm, id: Id, allow: Option<&[Atom]>) -> Vec<(Atom, Value)> {
    let entries: Vec<(Atom, Value)> = match &vm.heap[id as usize].kind {
        Kind::Error(_) => {
            let (name, message) = error_parts(vm, id);
            let (nk, mk) = (vm.names.name, vm.names.message);
            let (name, message) = (vm.string_val(name), vm.string_val(message));
            let mut e = vec![(nk, name), (mk, message)];
            e.extend(
                vm.own_entries(id)
                    .into_iter()
                    .filter(|(k, _)| *k != nk && *k != mk),
            );
            e
        }
        Kind::Ordinary | Kind::HostItems(_) | Kind::Arguments(_) => vm.own_entries(id),
        _ => Vec::new(),
    };
    match allow {
        Some(allow) => allow
            .iter()
            .filter_map(|k| entries.iter().find(|(e, _)| e == k).cloned())
            .collect(),
        None => entries,
    }
}

// ---------- JSON.stringify's internal walk ----------

/// The current key's atom as the walk keeps it in `J_ATOM`. A number holds no atom alive, but `J_KEY` always holds
/// the same key as its atom's string, which does.
fn atom_slot(a: Atom) -> Value {
    Value::Num(a as f64)
}

/// Pushes the reference's `$JsonNames` off the host boundary as atoms (an error's name and message first, then the own
/// keys), or with a property list the listed ones it has, in the list's order: how many.
fn push_walk_keys(vm: &mut Vm, id: Id, allow: Option<Id>) -> usize {
    let (nk, mk) = (vm.names.name, vm.names.message);
    let start = vm.stack.len();
    match vm.heap[id as usize].kind {
        Kind::Error(_) => {
            let rest = vm.own_keys(id).into_iter().filter(|k| *k != nk && *k != mk);
            let keys: Vec<Atom> = [nk, mk].into_iter().chain(rest).collect();
            vm.stack
                .extend(keys.into_iter().map(|k| key_slot(&vm.atoms, k)));
        }
        Kind::Ordinary | Kind::HostItems(_) => {
            // Without index keys, the own keys are the enumerable string-keyed properties in their order.
            let mut has_int = false;
            match &vm.heap[id as usize].props {
                Props::Empty => {}
                Props::Inline1 { key, flags, .. } => {
                    if *flags & ENUMERABLE != 0 && *key > SYM_LAST {
                        vm.stack.push(key_slot(&vm.atoms, *key));
                    }
                }
                Props::Shaped2 { shape, .. }
                | Props::Shaped4 { shape, .. }
                | Props::Shaped8 { shape, .. }
                | Props::Shaped16 { shape, .. }
                | Props::Shaped32 { shape, .. }
                | Props::Shaped64 { shape, .. } => {
                    if !shape.is_empty() {
                        let desc = vm.shapes.get(*shape);
                        vm.stack.reserve(desc.len());
                        for (i, &(k, ())) in desc.keys.iter().enumerate() {
                            if desc.flags_at(i) & ENUMERABLE == 0 || k <= SYM_LAST {
                                continue;
                            }
                            if vm.atoms.index(k).is_some() {
                                has_int = true;
                                break;
                            }
                            vm.stack.push(key_slot(&vm.atoms, k));
                        }
                    }
                }
                props => {
                    for p in props.iter(&vm.shapes) {
                        if p.flags & ENUMERABLE == 0 || p.key <= SYM_LAST {
                            continue;
                        }
                        if vm.atoms.index(p.key).is_some() {
                            has_int = true;
                            break;
                        }
                        vm.stack.push(key_slot(&vm.atoms, p.key));
                    }
                }
            }
            if has_int {
                vm.stack.truncate(start);
                let keys = vm.own_keys(id);
                vm.stack
                    .extend(keys.into_iter().map(|k| key_slot(&vm.atoms, k)));
            }
        }
        Kind::Arguments(_) => {
            let keys = vm.own_keys(id);
            vm.stack
                .extend(keys.into_iter().map(|k| key_slot(&vm.atoms, k)));
        }
        _ => {}
    }
    // The property list holds the keys' atoms' strings, as the keys do.
    if let Some(allow) = allow {
        let own = vm.stack.split_off(start);
        if let Kind::Array(listed) = &vm.heap[allow as usize].kind {
            vm.stack
                .extend(listed.iter().copied().filter(|k| own.contains(k)));
        }
    }
    vm.stack.len() - start
}

/// A key as the walk's slots keep it: its atom's string, which keeps the atom alive while the walk holds it.
fn key_slot(atoms: &crate::strings::Strings, a: Atom) -> Slot {
    Slot::pack(Value::Str(atoms.atom_str(a)))
}

// The slots of the internal walk's frame: the replacer (or undefined), the property list (an internal array of its
// keys' atoms' strings, or undefined), the indent (undefined for none), the output written before the last call (an
// internal byte buffer, or undefined), and how many containers deep the walk is; then the value it visits
// (`holder[key]`, the key a number for an array's element, the value read once the visit starts), what the call it
// waits on is for, and the key's atom off an array; then, per container, an object's keys (as their atoms' strings, so
// the collector sees them), then the container, whether it is an
// object (undefined for an array), how many children it has, the next one, and whether none was written yet. The
// innermost container's slots are the top of the frame's stack whenever a step runs.
const J_F: usize = 0;
const J_ALLOW: usize = 1;
const J_INDENT: usize = 2;
const J_OUT: usize = 3;
const J_DEPTH: usize = 4;
const J_HOLDER: usize = 5;
const J_KEY: usize = 6;
const J_VAL: usize = 7;
const J_PHASE: usize = 8;
const J_ATOM: usize = 9;
const LEVEL: usize = 5;
const L_ID: usize = 0;
const L_OBJECT: usize = 1;
const L_N: usize = 2;
const L_I: usize = 3;
const L_FIRST: usize = 4;

/// What the walk's call returns to: the value's `toJSON`, or the replacer.
const TO_JSON: usize = 0;
const REPLACED: usize = 1;
/// A program getter `holder[key]` met, whose value is the one visited.
const GOT: usize = 2;
/// A program getter for the value's `toJSON`, called from the frame as the reference's walk reads it in bytecode.
const GOT_TO_JSON: usize = 3;

/// Where a step of the internal walk is.
#[derive(Clone, Copy)]
enum Stage {
    /// The value's depth check and `toJSON`.
    Visit,
    /// The value read (`J_VAL`): its promise check and `toJSON`.
    Check,
    /// The replacer.
    Replace,
    /// Writing the value, or entering it.
    Emit,
    /// The innermost container goes on to its next child, or ends.
    Child,
    /// A value was visited, written or not; its container goes on.
    After(bool),
}

/// Pushes the frame of `JSON.stringify`'s internal walk over `v`, after `JSON.stringify`'s own call: `$vmJsonVisitor`,
/// the root `visit` generator and its first `next`. Each value then costs what `visit` spends (see `builtins/fuel.rs`).
pub fn enter_stringify(vm: &mut Vm, callee: Id, v: Value, opts: Stringify) -> Res {
    vm.fuel(crate::vm::NATIVE_FUEL);
    vm.fuel(1);
    vm.fuel(1);
    vm.fuel(crate::vm::NATIVE_FUEL);
    let holder = vm.new_object();
    let empty = vm.atoms.intern_static("");
    vm.define(holder, empty, v);
    let allow = match opts.allow {
        Some(allow) => {
            let keys = allow.into_iter().map(|a| vm.atom_val(a)).collect();
            vm.new_array(keys)
        }
        None => Value::Undef,
    };
    let indent = if opts.indent.is_empty() {
        Value::Undef
    } else {
        vm.string_val(opts.indent)
    };
    let key = vm.atom_val(empty);
    let slots = [
        opts.replacer_fn.unwrap_or_default(),
        allow,
        indent,
        Value::Undef,
        Value::Num(0.0),
        Value::Obj(holder),
        key,
        Value::Undef,
        Value::Num(0.0),
        atom_slot(empty),
    ];
    vm.enter_native_sub(
        crate::native::NativeOp::Callbacks,
        crate::builtins::object::SUB_STRINGIFY,
        callee,
        Value::Undef,
        &slots,
    )
}

/// Calls the visited value's `toJSON` `f`, once read, when it is callable.
fn call_to_json(
    vm: &mut Vm,
    fr: crate::native::Frame,
    out: &mut String,
    f: Value,
) -> Result<Option<crate::native::Step>, Value> {
    if !vm.callable_through(&f) {
        return Ok(None);
    }
    let kv = walk_key(vm, fr);
    flush(vm, fr, out);
    fr.set_index(vm, J_PHASE, TO_JSON);
    let v = fr.slot(vm, J_VAL);
    fr.call_slots(vm, Slot::pack(f), v, [Slot::pack(kv)])
        .map(Some)
}

/// Maximum capacity retained in the thread-local JSON scratch buffer (`64 KiB`).
const SCRATCH_CAP: usize = 64 * 1024;

// Reusable buffer across `JSON.stringify` (`stringify_in`, `stringify_step`) and non-reviver
// `JSON.parse` (`parse_str_id`); capped at `SCRATCH_CAP` and released by `trim_scratch`.
thread_local! {
    static SCRATCH: std::cell::Cell<String> = const { std::cell::Cell::new(String::new()) };
}

#[inline]
fn restore_scratch(mut buf: String) {
    if buf.capacity() <= SCRATCH_CAP {
        buf.clear();
        SCRATCH.set(buf);
    }
}

pub(crate) fn trim_scratch() {
    let _ = SCRATCH.try_with(|cell| {
        drop(cell.take());
    });
}

#[cfg(test)]
pub(crate) fn scratch_capacity() -> usize {
    SCRATCH
        .try_with(|cell| {
            let s = cell.take();
            let cap = s.capacity();
            cell.set(s);
            cap
        })
        .unwrap_or(0)
}

/// The step of the internal walk: it writes what it can, and keeps what it wrote in its slots before each call of a
/// `toJSON` or the replacer. A key and its separator are written only once the value under it is known to be written,
/// so nothing written has to be taken back.
pub(crate) fn stringify_step(
    vm: &mut Vm,
    fr: crate::native::Frame,
    input: crate::native::Input,
) -> Result<crate::native::Step, Value> {
    let mut out = SCRATCH.take();
    out.clear();
    let r = stringify_walk(vm, fr, input, &mut out);
    restore_scratch(out);
    r
}

fn stringify_walk(
    vm: &mut Vm,
    fr: crate::native::Frame,
    input: crate::native::Input,
    out: &mut String,
) -> Result<crate::native::Step, Value> {
    use crate::native::{Input, Step};
    let indent = match fr.get(vm, J_INDENT) {
        Value::Str(s) => vm.text(s).to_owned(),
        _ => String::new(),
    };
    let mut stage = match input {
        Input::Start => Stage::Visit,
        Input::Returned(f) if fr.index(vm, J_PHASE) == GOT_TO_JSON => {
            if let Some(step) = call_to_json(vm, fr, out, f.get())? {
                return Ok(step);
            }
            Stage::Replace
        }
        Input::Returned(r) => {
            fr.set_slot(vm, J_VAL, r);
            match fr.index(vm, J_PHASE) {
                TO_JSON => Stage::Replace,
                GOT => Stage::Check,
                _ => Stage::Emit,
            }
        }
        Input::Threw(e) => return Err(e),
        Input::Finished(_) => return Ok(Step::Done(Value::Undef)),
    };
    loop {
        let depth = fr.index(vm, J_DEPTH);
        stage = match stage {
            Stage::Visit => {
                // `$Throw` in `visit`, a native that throws and so costs nothing.
                if depth > vm.walk_depth() {
                    let msg = format!("Value exceeds the maximum depth of {}.", vm.walk_depth());
                    return Err(vm.range_error(&msg));
                }
                // `holder[key]`, read as the walk reaches it.
                let (holder, key) = (fr.get(vm, J_HOLDER), fr.get(vm, J_KEY));
                vm.op_access = true;
                let v = match key {
                    Value::Num(_) => vm.get_elem(&holder, &key),
                    _ => {
                        let atom = fr.index(vm, J_ATOM) as Atom;
                        match plain_prop(vm, fr, holder, atom, depth) {
                            Some(v) => Ok(v),
                            None => vm.get(&holder, atom),
                        }
                    }
                };
                vm.op_access = false;
                let v = v?;
                if let Some(g) = vm.getter_hit.take() {
                    flush(vm, fr, out);
                    fr.set_index(vm, J_PHASE, GOT);
                    return fr.call_slots(vm, Slot::pack(g), Slot::pack(holder), []);
                }
                fr.set(vm, J_VAL, v);
                Stage::Check
            }
            Stage::Check => {
                let v = fr.get(vm, J_VAL);
                // A labeled value's `toJSON` is its value's, called on it labeled; its labels go to the text.
                if_labels! {
                    let v = vm.seen(v);
                }
                if matches!(v, Value::Obj(id) if matches!(vm.heap[id as usize].kind, Kind::Promise(_)))
                {
                    return Err(vm.invalid_data(
                        "JSON.stringify received an un-awaited Promise; await it first - e.g. `const result = await \
                         load(...)`.",
                    ));
                }
                if let Value::Obj(id) = v
                    && !matches!(
                        vm.heap[id as usize].kind,
                        Kind::Closure(_)
                            | Kind::Native { .. }
                            | Kind::Bound(_)
                            | Kind::Namespace(_)
                    )
                {
                    let k = vm.names.to_json;
                    match vm.get_stepping(id, k)? {
                        Got::Value(f) => {
                            if let Some(step) = call_to_json(vm, fr, out, f)? {
                                return Ok(step);
                            }
                        }
                        Got::Call(step) => {
                            flush(vm, fr, out);
                            fr.set_index(vm, J_PHASE, GOT_TO_JSON);
                            return Ok(step);
                        }
                    }
                }
                if let Value::Big(_) = v {
                    let k = vm.names.to_json;
                    match vm.get_stepping_value(&v, k)? {
                        Got::Value(f) => {
                            if let Some(step) = call_to_json(vm, fr, out, f)? {
                                return Ok(step);
                            }
                        }
                        Got::Call(step) => {
                            flush(vm, fr, out);
                            fr.set_index(vm, J_PHASE, GOT_TO_JSON);
                            return Ok(step);
                        }
                    }
                }
                Stage::Replace
            }
            Stage::Replace => {
                let f = fr.slot(vm, J_F);
                if f.obj().is_none() {
                    Stage::Emit
                } else {
                    let kv = walk_key(vm, fr);
                    flush(vm, fr, out);
                    fr.set_index(vm, J_PHASE, REPLACED);
                    let (holder, v) = (fr.slot(vm, J_HOLDER), fr.slot(vm, J_VAL));
                    return fr.call_slots(vm, f, holder, [Slot::pack(kv), v]);
                }
            }
            Stage::Emit => emit(vm, fr, out, &indent, depth)?,
            Stage::Child => child(vm, fr, out, &indent, depth)?,
            Stage::After(written) => {
                if depth == 0 {
                    let buf = fr.get(vm, J_OUT).as_obj();
                    let text = match buf.map(|b| &mut vm.heap[b as usize].kind) {
                        Some(Kind::Storage(b)) => {
                            let mut bytes = std::mem::take(b);
                            bytes.extend_from_slice(out.as_bytes());
                            // Only whole strings were written to it.
                            String::from_utf8(bytes).unwrap_or_default()
                        }
                        _ => std::mem::take(out),
                    };
                    vm.bytecode_builtin();
                    return Ok(Step::Done(if written {
                        vm.string_val(text)
                    } else {
                        Value::Undef
                    }));
                }
                let at = top(vm, fr);
                if fr.slot(vm, at + L_OBJECT) == Slot::UNDEF {
                    if !written {
                        out.push_str("null");
                    }
                } else if written {
                    fr.set_index(vm, at + L_FIRST, 0);
                    // `$Define` of the property.
                    vm.fuel(crate::vm::NATIVE_FUEL);
                }
                vm.fuel(1);
                let i = fr.index(vm, at + L_I);
                fr.set_index(vm, at + L_I, i + 1);
                Stage::Child
            }
        };
    }
}

/// Where the innermost container's slots start in the frame: at the top of its stack.
#[inline(always)]
fn top(vm: &Vm, fr: crate::native::Frame) -> usize {
    vm.stack.len() - fr.base() - LEVEL
}

/// The containers the walk is in, innermost first, off the frame's stack.
fn open_containers(stack: &[Slot], depth: usize) -> impl Iterator<Item = Id> + '_ {
    let mut end = stack.len();
    (0..depth).map(move |_| {
        let at = end - LEVEL;
        let keys = if stack[at + L_OBJECT] == Slot::UNDEF {
            0
        } else {
            stack[at + L_N].f() as usize
        };
        end = at - keys;
        stack[at + L_ID].obj().unwrap_or(0)
    })
}

/// `holder[atom]` for an ordinary object whose own property at the child's position is that key's plain value, as
/// it is when every own key serializes: the read without a search.
#[inline(always)]
fn plain_prop(
    vm: &Vm,
    fr: crate::native::Frame,
    holder: Value,
    atom: Atom,
    depth: usize,
) -> Option<Value> {
    let Value::Obj(id) = holder else {
        return None;
    };
    let o = &vm.heap[id as usize];
    if depth == 0 || !matches!(o.kind, Kind::Ordinary) {
        return None;
    }
    let p = o
        .props
        .get_at(fr.index(vm, top(vm, fr) + L_I), &vm.shapes)?;
    (p.key == atom && p.flags & ACCESSOR == 0 && !matches!(p.value(), Value::Uninit))
        .then_some(p.value())
}

/// The key of the value the walk visits, as a `toJSON` or the replacer receives it.
fn walk_key(vm: &mut Vm, fr: crate::native::Frame) -> Value {
    match fr.get(vm, J_KEY) {
        // An index's string, interned: an array's keys repeat from one array to the next.
        Value::Num(i) => vm.static_str(digits(&mut [0; 20], i as u64)),
        k => k,
    }
}

/// Keeps what the step wrote in the frame's slots, before a call: in a byte buffer the frame owns.
fn flush(vm: &mut Vm, fr: crate::native::Frame, out: &mut String) {
    if out.is_empty() {
        return;
    }
    let buf = match fr.get(vm, J_OUT).as_obj() {
        Some(b) => b,
        None => {
            let b = vm.alloc(Obj::new(None, Kind::Storage(Vec::new())));
            fr.set(vm, J_OUT, Value::Obj(b));
            b
        }
    };
    if let Some(b) = vm.heap.bytes_of(buf) {
        b.extend_from_slice(out.as_bytes());
        vm.charge_heap(out.len() as u64);
    }
    out.clear();
}

/// How much the walk wrote before the last call.
fn flushed(vm: &Vm, fr: crate::native::Frame) -> usize {
    match fr
        .get(vm, J_OUT)
        .as_obj()
        .map(|b| &vm.heap[b as usize].kind)
    {
        Some(Kind::Storage(b)) => b.len(),
        _ => 0,
    }
}

/// The length check after each value written, on all the walk has written.
fn check_length(vm: &mut Vm, fr: crate::native::Frame, out: &str) -> Result<(), Value> {
    if flushed(vm, fr) + out.len() > crate::ops::MAX_STRING_LEN {
        return Err(vm.range_error("Invalid string length"));
    }
    Ok(())
}

/// A new line indented `depth` times.
fn write_indent(out: &mut String, indent: &str, depth: usize) {
    out.push('\n');
    for _ in 0..depth {
        out.push_str(indent);
    }
}

/// Writes what goes before a value in an object: the separator, the indent, the key and the colon.
fn write_prefix(vm: &Vm, fr: crate::native::Frame, out: &mut String, indent: &str, depth: usize) {
    if depth == 0 {
        return;
    }
    let at = top(vm, fr);
    if fr.slot(vm, at + L_OBJECT) == Slot::UNDEF {
        return;
    }
    if fr.index(vm, at + L_FIRST) == 0 {
        out.push(',');
    }
    if !indent.is_empty() {
        write_indent(out, indent, depth);
    }
    if let Value::Str(k) = fr.get(vm, J_KEY) {
        quote_str(vm, out, k);
    }
    out.push(':');
    if !indent.is_empty() {
        out.push(' ');
    }
}

/// The value the walk visits, after its `toJSON` and the replacer: written, or entered when it is a container.
fn emit(
    vm: &mut Vm,
    fr: crate::native::Frame,
    out: &mut String,
    indent: &str,
    depth: usize,
) -> Result<Stage, Value> {
    let mut v = fr.get(vm, J_VAL);
    // A labeled value is written as its value, its labels going to the text.
    if_labels! {
        v = vm.seen(v);
    }
    if crate::builtins::exotic::may_have_json_forms(vm) {
        let headers =
            matches!(v, Value::Obj(id) if matches!(vm.heap[id as usize].kind, Kind::Headers(_)));
        v = crate::builtins::exotic::json_value(vm, &v, false)?;
        if_labels! {
            v = vm.seen(v);
        }
        // Headers are JSON of their own in the reference, a record of their entries: neither the replacer nor the
        // walk reaches inside, though a property list still picks among them. They are written on the native walk.
        if headers {
            return emit_headers(vm, fr, out, indent, depth, v);
        }
    }
    match v {
        Value::Null => out_value(vm, fr, out, indent, depth, |_, out| out.push_str("null")),
        Value::Bool(b) => out_value(vm, fr, out, indent, depth, |_, out| {
            out.push_str(if b { "true" } else { "false" })
        }),
        Value::Num(n) => out_value(vm, fr, out, indent, depth, |_, out| write_number(out, n)),
        Value::Str(s) => out_value(vm, fr, out, indent, depth, |vm, out| quote_str(vm, out, s)),
        Value::Undef | Value::Uninit => Ok(Stage::After(false)),
        // `$JsonSpecial` of a value that is not an object: an empty object.
        Value::Sym(_) | Value::Token(_) => {
            out_value(vm, fr, out, indent, depth, |_, out| out.push_str("{}"))
        }
        Value::Big(_) => Err(crate::builtins::bigint::json_error(vm, false)),
        #[cfg(feature = "labels")]
        Value::Lbl(_) => Ok(Stage::After(false)),
        Value::Obj(id) => {
            if vm.heap[id as usize].is_callable() {
                return Ok(Stage::After(false));
            }
            if open_containers(&vm.stack, depth).any(|c| c == id) {
                return Err(vm.type_error("Converting circular structure to JSON."));
            }
            write_prefix(vm, fr, out, indent, depth);
            let (object, n) = if matches!(vm.heap[id as usize].kind, Kind::Array(_)) {
                vm.densify(id)?;
                let len = match &vm.heap[id as usize].kind {
                    Kind::Array(items) => items.len(),
                    _ => 0,
                };
                if len == 0 {
                    out.push_str("[]");
                    check_length(vm, fr, out)?;
                    return Ok(Stage::After(true));
                }
                out.push('[');
                (Slot::UNDEF, len)
            } else {
                let allow = fr.slot(vm, J_ALLOW).obj();
                let n = push_walk_keys(vm, id, allow);
                out.push('{');
                (Slot::index(1), n)
            };
            vm.stack.extend_from_slice(&[
                Slot::pack(Value::Obj(id)),
                object,
                Slot::index(n),
                Slot::index(0),
                Slot::index(1),
            ]);
            fr.set_index(vm, J_DEPTH, depth + 1);
            Ok(Stage::Child)
        }
    }
}

/// Writes a primitive the walk visits.
fn out_value(
    vm: &mut Vm,
    fr: crate::native::Frame,
    out: &mut String,
    indent: &str,
    depth: usize,
    write: impl FnOnce(&Vm, &mut String),
) -> Result<Stage, Value> {
    write_prefix(vm, fr, out, indent, depth);
    write(vm, out);
    check_length(vm, fr, out)?;
    Ok(Stage::After(true))
}

/// The property list's keys.
fn allow_list(vm: &mut Vm, fr: crate::native::Frame) -> Option<Vec<Atom>> {
    let id = fr.get(vm, J_ALLOW).as_obj()?;
    let keys = match &vm.heap[id as usize].kind {
        Kind::Array(items) => items.clone(),
        _ => Vec::new(),
    };
    Some(
        keys.iter()
            .filter_map(|k| k.str_id().map(|s| vm.atoms.intern_id(s)))
            .collect(),
    )
}

/// Headers the walk visits, as the record of entries `json_value` made of them, written on the native walk.
fn emit_headers(
    vm: &mut Vm,
    fr: crate::native::Frame,
    out: &mut String,
    indent: &str,
    depth: usize,
    v: Value,
) -> Result<Stage, Value> {
    let mark = out.len();
    write_prefix(vm, fr, out, indent, depth);
    let plain = Stringify {
        indent: indent.to_owned(),
        replacer_fn: None,
        allow: allow_list(vm, fr),
    };
    let mut stack: Vec<Id> = open_containers(&vm.stack, depth).collect();
    stack.reverse();
    let mode = Mode::new(vm);
    let r = write_json(
        vm,
        out,
        Key::Empty,
        v,
        &plain,
        &mode,
        &mut stack,
        &indent.repeat(depth),
    );
    mode.end(vm);
    if !r? {
        out.truncate(mark);
        return Ok(Stage::After(false));
    }
    check_length(vm, fr, out)?;
    Ok(Stage::After(true))
}

/// The innermost container's next child, as its loop in `visit` opens it, or the container's end.
fn child(
    vm: &mut Vm,
    fr: crate::native::Frame,
    out: &mut String,
    indent: &str,
    depth: usize,
) -> Result<Stage, Value> {
    let at = top(vm, fr);
    let id = fr.slot(vm, at + L_ID).obj().unwrap_or(0);
    let (i, n) = (fr.index(vm, at + L_I), fr.index(vm, at + L_N));
    let object = fr.slot(vm, at + L_OBJECT) != Slot::UNDEF;
    if i >= n {
        if !indent.is_empty() && (!object || fr.index(vm, at + L_FIRST) == 0) {
            write_indent(out, indent, depth - 1);
        }
        out.push(if object { '}' } else { ']' });
        vm.stack
            .truncate(fr.base() + at - if object { n } else { 0 });
        fr.set_index(vm, J_DEPTH, depth - 1);
        check_length(vm, fr, out)?;
        return Ok(Stage::After(true));
    }
    let key = match object {
        false => {
            if i > 0 {
                out.push(',');
            }
            if !indent.is_empty() {
                write_indent(out, indent, depth);
            }
            // `String(i)`, the child `visit` generator, `yield*` opening it and its `next`.
            vm.fuel(crate::vm::NATIVE_FUEL);
            vm.fuel(1);
            vm.fuel(crate::vm::NATIVE_FUEL);
            vm.fuel(crate::vm::NATIVE_FUEL);
            Value::Num(i as f64)
        }
        true => {
            vm.fuel(1);
            vm.fuel(crate::vm::NATIVE_FUEL);
            vm.fuel(crate::vm::NATIVE_FUEL);
            let key = fr.get(vm, at - n + i);
            let atom = match key {
                Value::Str(s) => vm.atoms.intern_id(s),
                _ => 0,
            };
            fr.set_index(vm, J_ATOM, atom as usize);
            key
        }
    };
    fr.set(vm, J_HOLDER, Value::Obj(id));
    fr.set(vm, J_KEY, key);
    Ok(Stage::Visit)
}

/// Quotes text as JSON.stringify does, checking it for a carrier first.
pub fn quote(out: &mut String, s: &str) {
    if crate::strings::has_mark(s) {
        return quote_units(out, s);
    }
    quote_plain(out, s);
}

/// Quotes a run's string, whose carrier flag says how.
#[inline]
fn quote_str(vm: &Vm, out: &mut String, s: crate::strings::StrId) {
    if vm.atoms.is_wtf(s) {
        quote_units(out, vm.text(s));
    } else {
        quote_plain(out, vm.text(s));
    }
}

/// Quotes text that is not a carrier.
#[inline(always)]
fn quote_plain(out: &mut String, s: &str) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x08 => "\\b",
            0x0c => "\\f",
            0..=0x1f => "",
            _ => continue,
        };
        out.push_str(&s[start..i]);
        if esc.is_empty() {
            let _ = write!(out, "\\u{:04x}", b);
        } else {
            out.push_str(esc);
        }
        start = i + 1;
    }
    out.push_str(&s[start..]);
    out.push('"');
}

/// `quote` for a carrier text: a lone surrogate is written as a `\\u` escape, as well-formed JSON.stringify does.
#[cold]
#[inline(never)]
fn quote_units(out: &mut String, s: &str) {
    out.push('"');
    for r in char::decode_utf16(crate::strings::units_of(s)) {
        match r {
            Ok('"') => out.push_str("\\\""),
            Ok('\\') => out.push_str("\\\\"),
            Ok('\n') => out.push_str("\\n"),
            Ok('\r') => out.push_str("\\r"),
            Ok('\t') => out.push_str("\\t"),
            Ok('\u{8}') => out.push_str("\\b"),
            Ok('\u{c}') => out.push_str("\\f"),
            Ok(c) if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            Ok(c) => crate::strings::push_char(out, c),
            Err(e) => {
                let _ = write!(out, "\\u{:04x}", e.unpaired_surrogate());
            }
        }
    }
    out.push('"');
}

// ---------- JSON.parse ----------

/// Nesting depths tracked by `Parser::predicted_shapes`.
const PREDICT_DEPTH: usize = 32;
/// Maximum slot count materialized directly by the shape-predicted object fast path (`Inline1` + `Shaped2..=16`).
const PREDICT_SLOTS: usize = 16;

struct Parser<'s> {
    s: &'s [u8],
    text: &'s str,
    i: usize,
    depth: usize,
    /// Whether to record each value's snapshot in `snapshot`, for a reviver.
    snapshots: bool,
    snapshot: Value,
    /// Last non-empty shape (`1..=16` slots) seen at each nesting depth (`depth - 1`), predicted for sibling objects.
    predicted_shapes: [crate::shape::ShapeId; PREDICT_DEPTH],
}

pub fn parse(vm: &mut Vm, text: &str) -> Res {
    parse_with(vm, text, false).map(|(v, _)| v)
}

/// Parses a VM string by `StrId` without reviver snapshots, reusing the thread-local `SCRATCH` buffer so repeated
/// `JSON.parse` calls avoid allocating a fresh `String` copy per call.
pub(crate) fn parse_str_id(vm: &mut Vm, id: crate::strings::StrId) -> Res {
    let mut buf = SCRATCH.take();
    buf.clear();
    buf.push_str(vm.text(id));
    let r = parse(vm, &buf);
    restore_scratch(buf);
    r
}

/// `parse`, and the parsed value's snapshot for a reviver (the reference's `revivable`): `[object, its children's
/// snapshots by key]` (a null-prototype object), or `[source text, primitive]`.
pub fn parse_revivable(vm: &mut Vm, text: &str) -> Result<(Value, Value), Value> {
    parse_with(vm, text, true)
}

fn parse_with(vm: &mut Vm, text: &str, snapshots: bool) -> Result<(Value, Value), Value> {
    let mut p = Parser {
        s: text.as_bytes(),
        text,
        i: 0,
        depth: 0,
        snapshots,
        snapshot: Value::Undef,
        predicted_shapes: [crate::shape::ShapeId::EMPTY; PREDICT_DEPTH],
    };
    p.ws();
    let v = p.value(vm)?;
    p.ws();
    if p.i < p.s.len() {
        return Err(p.error(vm));
    }
    Ok((v, p.snapshot))
}

/// Scans an unescaped run of JSON string bytes starting at `start`, stopping at `"`, `\`, a control byte `< 0x20`,
/// or EOF, while tracking whether every scanned byte is ASCII (`< 0x80`).
#[inline(always)]
fn scan_str_run(s: &[u8], start: usize) -> (usize, bool) {
    let mut ascii = true;
    for (offset, &b) in s[start..].iter().enumerate() {
        if b == b'"' || b == b'\\' || b < 0x20 {
            return (start + offset, ascii);
        }
        ascii &= b < 0x80;
    }
    (s.len(), ascii)
}

/// Walks `shapes.parent_of` from `shape` (of length `shape_len`) down to its `len`-slot prefix.
#[inline]
fn shape_prefix(
    shapes: &crate::shape::ShapeTable,
    mut shape: crate::shape::ShapeId,
    shape_len: usize,
    len: usize,
) -> crate::shape::ShapeId {
    debug_assert!(len <= shape_len);
    for _ in len..shape_len {
        shape = shapes.parent_of(shape);
    }
    debug_assert_eq!(shapes.len_of(shape), len);
    shape
}

/// Materializes `slots` with `shape` directly into `vm.heap[id].props` (`Inline1` or `Shaped2..=16`), shading every
/// shape atom whenever an incremental GC cycle is active (`Mark`, `SweepWeak`, or `Sweep`).
#[inline]
fn materialize_shaped(vm: &mut Vm, id: Id, shape: crate::shape::ShapeId, slots: &[Slot]) {
    for i in 0..slots.len() {
        let k = vm.shapes.slots(shape)[i].0;
        vm.gc_shade_atom(k);
    }
    let props = match slots.len() {
        1 => Props::Inline1 {
            value: slots[0],
            key: vm.shapes.slots(shape)[0].0,
            flags: DEFAULT_FLAGS,
        },
        2 => Props::Shaped2 {
            values: Box::new([slots[0], slots[1]]),
            shape,
        },
        3..=4 => {
            let mut values = Box::new([Slot::UNDEF; 4]);
            values[..slots.len()].copy_from_slice(slots);
            Props::Shaped4 { values, shape }
        }
        5..=8 => {
            let mut values = Box::new([Slot::UNDEF; 8]);
            values[..slots.len()].copy_from_slice(slots);
            Props::Shaped8 { values, shape }
        }
        9..=16 => {
            let mut values = Box::new([Slot::UNDEF; 16]);
            values[..slots.len()].copy_from_slice(slots);
            Props::Shaped16 { values, shape }
        }
        _ => unreachable!("predicted shape length is always 1..=16"),
    };
    vm.heap[id as usize].props = props;
}

impl<'s> Parser<'s> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    /// The reference's `JSON.parse` passes on its host runtime's message.
    fn error(&self, vm: &mut Vm) -> Value {
        let why = crate::streaming::json_parse_error(self.text);
        vm.syntax_error(&format!("JSON.parse received invalid JSON: {why}"))
    }

    fn value(&mut self, vm: &mut Vm) -> Res {
        if !self.snapshots {
            return self.token(vm);
        }
        let start = self.i;
        let v = self.token(vm)?;
        if !matches!(v, Value::Obj(_)) {
            let source = vm.string_val(self.text[start..self.i].to_owned());
            self.snapshot = vm.new_array(vec![source, v]);
        }
        Ok(v)
    }

    /// The children's snapshots of an object or array being parsed, when recording them.
    fn children(&self, vm: &mut Vm) -> Option<Id> {
        self.snapshots
            .then(|| vm.alloc(Obj::new(None, Kind::Ordinary)))
    }

    /// Ends an object's or array's snapshot.
    fn snapshot_of(&mut self, vm: &mut Vm, v: Value, children: Option<Id>) -> Value {
        if let Some(c) = children {
            self.snapshot = vm.new_array(vec![v, Value::Obj(c)]);
        }
        v
    }

    // Inlined into `value`. Each kind of token is its own function, so that the frame each level of a nested value
    // takes holds only what an object or array needs: in a debug build, a frame holds every branch's locals.
    #[inline(always)]
    fn token(&mut self, vm: &mut Vm) -> Res {
        match self.s.get(self.i) {
            Some(b'{') => self.object(vm),
            Some(b'[') => self.array(vm),
            Some(&c) => self.scalar(vm, c),
            None => Err(self.error(vm)),
        }
    }

    #[inline(never)]
    fn object(&mut self, vm: &mut Vm) -> Res {
        self.depth += 1;
        // A debug build's frames are larger: its stack budget may run out first.
        if self.depth > 512 || vm.stack_spent() {
            return Err(vm.range_error("Maximum call stack size exceeded"));
        }
        self.i += 1;
        let id = vm.new_object_contained(self.depth > 1);
        let children = self.children(vm);
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            self.depth -= 1;
            return Ok(self.snapshot_of(vm, Value::Obj(id), children));
        }
        if !self.snapshots
            && self.depth <= PREDICT_DEPTH
            && !self.predicted_shapes[self.depth - 1].is_empty()
        {
            return self.object_predicted(vm, id);
        }
        // Its count is not known yet: room for four, which most parsed objects fill without growing again.
        vm.heap[id as usize].props.reserve_exact(4);
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                return Err(self.error(vm));
            }
            let k = self.string(vm)?;
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                return Err(self.error(vm));
            }
            self.i += 1;
            self.ws();
            let v = self.value(vm)?;
            let a = vm.atoms.intern(&k);
            vm.define_marked(id, a, v);
            if let Some(c) = children {
                vm.define(c, a, self.snapshot);
            }
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    if !self.snapshots
                        && self.depth <= PREDICT_DEPTH
                        && let Some(shape) = vm.heap[id as usize].props.shape_id()
                        && vm.shapes.len_of(shape) <= PREDICT_SLOTS
                    {
                        self.predicted_shapes[self.depth - 1] = shape;
                    }
                    self.depth -= 1;
                    return Ok(self.snapshot_of(vm, Value::Obj(id), children));
                }
                _ => return Err(self.error(vm)),
            }
        }
    }

    /// Shape-predicted fast path for `!self.snapshots && self.depth <= PREDICT_DEPTH`: matches unescaped keys by raw
    /// bytes against `predicted_shapes[depth - 1]` into a stack `[Slot; 16]` buffer and materializes exact
    /// `Props::{Inline1, Shaped2..=16}` at `}`, falling back via `parent_of` prefix + `define_marked` on any mismatch,
    /// escape, extra key, or duplicate key.
    #[inline(never)]
    fn object_predicted(&mut self, vm: &mut Vm, id: Id) -> Res {
        let pred = self.predicted_shapes[self.depth - 1];
        let pred_len = vm.shapes.len_of(pred);
        debug_assert!((1..=PREDICT_SLOTS).contains(&pred_len));

        let mut slots = [Slot::UNDEF; PREDICT_SLOTS];
        let mut matched = 0usize;

        loop {
            if matched > 0 {
                self.ws();
            }
            if self.s.get(self.i) != Some(&b'"') {
                return Err(self.error(vm));
            }
            if matched < pred_len {
                let key_start = self.i + 1;
                let (key_end, ascii) = scan_str_run(self.s, key_start);
                if self.s.get(key_end) == Some(&b'"') {
                    let raw = &self.s[key_start..key_end];
                    let expected = vm.shapes.slots(pred)[matched].0;
                    let expected_str = vm.atoms.atom_str(expected);
                    let key_matches = if ascii {
                        raw == vm.atoms.get(expected_str).as_bytes()
                    } else {
                        !vm.atoms.is_wtf(expected_str)
                            && !crate::strings::has_mark(&self.text[key_start..key_end])
                            && raw == vm.atoms.get(expected_str).as_bytes()
                    };
                    if key_matches {
                        self.i = key_end + 1;
                        self.ws();
                        if self.s.get(self.i) != Some(&b':') {
                            return Err(self.error(vm));
                        }
                        self.i += 1;
                        self.ws();
                        let v = self.value(vm)?;
                        slots[matched] = Slot::pack(v);
                        matched += 1;
                        self.ws();
                        match self.s.get(self.i) {
                            Some(b',') => {
                                self.i += 1;
                                continue;
                            }
                            Some(b'}') => {
                                self.i += 1;
                                let final_shape = shape_prefix(&vm.shapes, pred, pred_len, matched);
                                materialize_shaped(vm, id, final_shape, &slots[..matched]);
                                self.predicted_shapes[self.depth - 1] = final_shape;
                                self.depth -= 1;
                                return Ok(Value::Obj(id));
                            }
                            _ => return Err(self.error(vm)),
                        }
                    }
                }
            }

            if matched > 0 {
                let prefix_shape = shape_prefix(&vm.shapes, pred, pred_len, matched);
                materialize_shaped(vm, id, prefix_shape, &slots[..matched]);
            } else {
                vm.heap[id as usize].props.reserve_exact(4);
            }
            return self.object_fallback(vm, id);
        }
    }

    /// Finishes parsing an object after `object_predicted` flushed any matched prefix onto `id`.
    #[inline(never)]
    fn object_fallback(&mut self, vm: &mut Vm, id: Id) -> Res {
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                return Err(self.error(vm));
            }
            let k = self.string(vm)?;
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                return Err(self.error(vm));
            }
            self.i += 1;
            self.ws();
            let v = self.value(vm)?;
            let a = vm.atoms.intern(&k);
            vm.define_marked(id, a, v);
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    if let Some(shape) = vm.heap[id as usize].props.shape_id()
                        && vm.shapes.len_of(shape) <= PREDICT_SLOTS
                    {
                        self.predicted_shapes[self.depth - 1] = shape;
                    }
                    self.depth -= 1;
                    return Ok(Value::Obj(id));
                }
                _ => return Err(self.error(vm)),
            }
        }
    }

    #[inline(never)]
    fn array(&mut self, vm: &mut Vm) -> Res {
        self.depth += 1;
        // A debug build's frames are larger: its stack budget may run out first.
        if self.depth > 512 || vm.stack_spent() {
            return Err(vm.range_error("Maximum call stack size exceeded"));
        }
        self.i += 1;
        let mut items: Vec<Slot> = Vec::new();
        let children = self.children(vm);
        self.ws();
        if self.s.get(self.i) == Some(&b']') {
            self.i += 1;
            let nested = self.depth > 1;
            self.depth -= 1;
            let a = vm.new_array_marked_contained_slots(items, nested);
            return Ok(self.snapshot_of(vm, a, children));
        }
        loop {
            self.ws();
            let v = self.value(vm)?;
            if items.len() >= vm.gc.max_array_len as usize {
                return Err(vm.range_error("Invalid array length"));
            }
            items.push(Slot::pack(v));
            if let Some(c) = children {
                let a = vm.atoms.intern(&(items.len() - 1).to_string());
                vm.define(c, a, self.snapshot);
            }
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    let nested = self.depth > 1;
                    self.depth -= 1;
                    let a = vm.new_array_marked_contained_slots(items, nested);
                    return Ok(self.snapshot_of(vm, a, children));
                }
                _ => return Err(self.error(vm)),
            }
        }
    }

    /// A string, number, `true`, `false` or `null`.
    #[inline(never)]
    fn scalar(&mut self, vm: &mut Vm, c: u8) -> Res {
        match c {
            b'"' => Ok(match self.string(vm)? {
                std::borrow::Cow::Borrowed(s) => vm.string_of_str(s),
                std::borrow::Cow::Owned(s) => vm.string_val(s),
            }),
            b't' if self.s[self.i..].starts_with(b"true") => {
                self.i += 4;
                Ok(Value::Bool(true))
            }
            b'f' if self.s[self.i..].starts_with(b"false") => {
                self.i += 5;
                Ok(Value::Bool(false))
            }
            b'n' if self.s[self.i..].starts_with(b"null") => {
                self.i += 4;
                Ok(Value::Null)
            }
            b'-' | b'0'..=b'9' => {
                let start = self.i;
                let neg = self.s[self.i] == b'-';
                if neg {
                    self.i += 1;
                }
                let int_start = self.i;
                let mut acc: u64 = 0;
                while self.i < self.s.len() {
                    let d = self.s[self.i].wrapping_sub(b'0');
                    if d > 9 {
                        break;
                    }
                    if self.i - int_start < 15 {
                        acc = acc * 10 + d as u64;
                    }
                    self.i += 1;
                }
                let digits = self.i - int_start;
                if digits == 0 || (self.s[int_start] == b'0' && digits > 1) {
                    return Err(self.error(vm));
                }
                let next = self.s.get(self.i).copied();
                if !matches!(next, Some(b'.' | b'e' | b'E')) && digits <= 15 {
                    let n = if neg { -(acc as f64) } else { acc as f64 };
                    return Ok(Value::Num(n));
                }
                if next == Some(b'.') {
                    self.i += 1;
                    let f = self.i;
                    while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
                        self.i += 1;
                    }
                    if self.i == f {
                        return Err(self.error(vm));
                    }
                }
                if matches!(self.s.get(self.i), Some(b'e' | b'E')) {
                    self.i += 1;
                    if matches!(self.s.get(self.i), Some(b'+' | b'-')) {
                        self.i += 1;
                    }
                    let e = self.i;
                    while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
                        self.i += 1;
                    }
                    if self.i == e {
                        return Err(self.error(vm));
                    }
                }
                Ok(Value::Num(
                    self.text[start..self.i].parse().unwrap_or(f64::NAN),
                ))
            }
            _ => Err(self.error(vm)),
        }
    }

    /// A string's text: the input's own when it has no escape, which is nearly every key and most values, so
    /// reading it allocates nothing.
    fn string(&mut self, vm: &mut Vm) -> Result<std::borrow::Cow<'s, str>, Value> {
        self.i += 1;
        let start = self.i;
        let (mut i, _) = scan_str_run(self.s, start);
        match self.s.get(i).copied() {
            Some(b'"') => {
                let rest = &self.text[start..i];
                self.i = i + 1;
                return Ok(std::borrow::Cow::Borrowed(rest));
            }
            Some(b'\\') => {}
            _ => {
                self.i = i;
                return Err(self.error(vm));
            }
        }
        let mut out = String::new();
        let mut run_start = start;
        loop {
            out.push_str(&self.text[run_start..i]);
            i += 1;
            let Some(&e) = self.s.get(i) else {
                self.i = i;
                return Err(self.error(vm));
            };
            i += 1;
            match e {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'b' => out.push('\u{8}'),
                b'f' => out.push('\u{c}'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    self.i = i;
                    let first = self.hex4(vm)?;
                    if (0xd800..0xdc00).contains(&first)
                        && self.s.get(self.i) == Some(&b'\\')
                        && self.s.get(self.i + 1) == Some(&b'u')
                    {
                        let mut units = vec![first];
                        while (0xd800..0xdc00).contains(units.last().unwrap_or(&0))
                            && self.s.get(self.i) == Some(&b'\\')
                            && self.s.get(self.i + 1) == Some(&b'u')
                        {
                            self.i += 2;
                            units.push(self.hex4(vm)?);
                        }
                        out.push_str(&crate::strings::from_units(&units));
                    } else if let Some(ch) = char::from_u32(first as u32) {
                        crate::strings::push_char(&mut out, ch);
                    } else {
                        out.push_str(&crate::strings::from_units(&[first]));
                    }
                    i = self.i;
                }
                _ => {
                    self.i = i - 1;
                    return Err(self.error(vm));
                }
            }
            run_start = i;
            let (next_i, _) = scan_str_run(self.s, run_start);
            i = next_i;
            match self.s.get(i).copied() {
                Some(b'"') => {
                    out.push_str(&self.text[run_start..i]);
                    self.i = i + 1;
                    return Ok(std::borrow::Cow::Owned(out));
                }
                Some(b'\\') => {}
                _ => {
                    self.i = i;
                    return Err(self.error(vm));
                }
            }
        }
    }

    fn hex4(&mut self, vm: &mut Vm) -> Result<u16, Value> {
        let h = self
            .text
            .get(self.i..self.i + 4)
            .and_then(|h| u16::from_str_radix(h, 16).ok());
        match h {
            Some(v) => {
                self.i += 4;
                Ok(v)
            }
            None => Err(self.error(vm)),
        }
    }
}

// ---------- console ----------

/// One value as `console.log` shows it, refused with the reference's RangeError past the string limit: shared parts
/// show in full wherever they recur, so the text can be exponentially longer than the value.
pub fn format_value_bounded(vm: &mut Vm, v: &Value) -> Result<String, Value> {
    let text = format_value(vm, v);
    if text_too_long(&text) {
        return Err(vm.range_error("Invalid string length"));
    }
    Ok(text)
}

/// Whether `text` is longer than the string limit, in UTF-16 units.
pub fn text_too_long(text: &str) -> bool {
    text.len() > crate::ops::MAX_STRING_LEN
        && text.encode_utf16().count() > crate::ops::MAX_STRING_LEN
}

/// One value as `console.log` shows it. Past the string limit (three bytes per UTF-16 unit) the rest is left out,
/// for `format_value_bounded` to refuse.
pub fn format_value(vm: &mut Vm, v: &Value) -> String {
    match v {
        Value::Undef | Value::Uninit => "undefined".into(),
        Value::Str(s) => vm.text(*s).to_owned(),
        _ => {
            let mut out = String::new();
            let mut seen = Vec::new();
            format_inner(vm, &mut out, v, &mut seen);
            out
        }
    }
}

fn format_inner(vm: &mut Vm, out: &mut String, v: &Value, seen: &mut Vec<Id>) {
    if out.len() > 3 * crate::ops::MAX_STRING_LEN {
        return;
    }
    match v {
        // A labeled value shows as its value; `console` asks the hook before it writes the text (`Vm::log_check`).
        #[cfg(feature = "labels")]
        Value::Lbl(_) => {
            let (inner, set) = vm.unlabel(v);
            if vm.in_label_mode() {
                vm.label_seen(set);
            }
            format_inner(vm, out, &inner, seen)
        }
        Value::Undef => out.push_str("undefined"),
        Value::Uninit | Value::Null => out.push_str("null"),
        Value::Str(s) => quote_str(vm, out, *s),
        Value::Num(n) => write_num(out, *n),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Sym(s) => out.push_str(crate::ops::symbol_text(*s)),
        Value::Token(_) => out.push_str("{}"),
        Value::Big(id) => {
            out.push_str(&vm.big_text(*id));
            out.push('n');
        }
        Value::Obj(id) => {
            let id = *id;
            if seen.len() > MAX_CONSOLE_DEPTH {
                out.push_str("...");
                return;
            }
            if seen.contains(&id) {
                out.push_str("[Circular]");
                return;
            }
            seen.push(id);
            match &vm.heap[id as usize].kind {
                Kind::Array(items) => {
                    let items = items.clone();
                    let _ = vm.densify(id);
                    let items = match &vm.heap[id as usize].kind {
                        Kind::Array(dense) if dense.len() != items.len() => dense.clone(),
                        _ => items,
                    };
                    out.push('[');
                    for (i, &item) in items.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        // A hole prints as nothing, as in an array literal.
                        if !item.is_uninit() {
                            format_inner(vm, out, &item.get(), seen);
                        }
                    }
                    // An array too long to lay out shows the elements it starts with.
                    if vm.heap[id as usize].flags & SPARSE != 0 {
                        out.push_str(",…");
                    }
                    out.push(']');
                }
                Kind::Closure(c) if c.proto.class != 0 => {
                    let s = vm.class_shown(id);
                    out.push_str(&s);
                }
                Kind::Ordinary | Kind::HostItems(_) | Kind::Arguments(_) => {
                    // An instance of a class shows its class's name first.
                    if let Some(name) = vm.instance_class_name(id) {
                        out.push_str(&name);
                        out.push(' ');
                    }
                    out.push('{');
                    for (i, (k, val)) in vm.shown_entries(id).into_iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        quote_str(vm, out, vm.atoms.atom_str(k));
                        out.push(':');
                        match val {
                            Ok(val) => format_inner(vm, out, &val, seen),
                            // Showing a value never runs program code: a program accessor shows what it is.
                            Err(label) => out.push_str(label),
                        }
                    }
                    out.push('}');
                }
                Kind::Error(_) => {
                    let s = error_to_string(vm, id);
                    out.push_str(&s);
                }
                Kind::Map(m) => {
                    let entries: Vec<(Value, Value)> = m.iter().collect();
                    let _ = write!(out, "Map({}) [", entries.len());
                    for (i, (k, val)) in entries.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        out.push('[');
                        format_inner(vm, out, k, seen);
                        out.push(',');
                        format_inner(vm, out, val, seen);
                        out.push(']');
                    }
                    out.push(']');
                }
                Kind::Set(s) => {
                    let entries: Vec<Value> = s.iter().collect();
                    let _ = write!(out, "Set({}) [", entries.len());
                    for (i, k) in entries.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        format_inner(vm, out, k, seen);
                    }
                    out.push(']');
                }
                Kind::Promise(_) => out.push_str("[Promise (await it to get its value)]"),
                _ => match crate::builtins::exotic::inspect(vm, id) {
                    Some(s) => out.push_str(&s),
                    None => out.push_str("[opaque reference]"),
                },
            }
            seen.pop();
        }
    }
}

/// Whether a value holds what is not data, at any depth: a function, a promise, a namespace, an iterator, or a built-in
/// object such as a Map or a Date. The reference's `containsRuntimeReference`, which keeps a thrown value's internals
/// out of a run's failure.
pub fn holds_runtime_reference(vm: &Vm, v: &Value) -> bool {
    let mut seen = Vec::new();
    let mut pending = vec![*v];
    while let Some(v) = pending.pop() {
        let Value::Obj(id) = v else {
            continue;
        };
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        let o = &vm.heap[id as usize];
        match &o.kind {
            Kind::Ordinary => {}
            Kind::Array(items) | Kind::Arguments(items) => {
                pending.extend(items.iter().map(|s| s.get()));
            }
            _ => return true,
        }
        pending.extend(
            o.props
                .iter(&vm.shapes)
                .filter(|p| p.flags & ACCESSOR == 0)
                .map(|p| p.value()),
        );
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Limits;
    #[cfg(feature = "compiler")]
    use crate::Runtime;
    use crate::host::RunHost;
    use crate::strings::Strings;
    #[cfg(feature = "compiler")]
    use serde_json::json;

    fn fresh_vm() -> Vm {
        let mut vm = Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        vm.setup();
        vm
    }

    #[test]
    fn shape_predicted_parse_materializes_inline1_and_shaped_variants() {
        let mut vm = fresh_vm();
        // Arities 1, 2, 4, 8, 16: the second sibling hits `object_predicted` and materializes the
        // exact `Inline1` / `Shaped2..=16` storage variant sharing the predicted `ShapeId`.
        for arity in [1usize, 2, 4, 8, 16] {
            let fields: Vec<String> = (0..arity).map(|i| format!("\"k{i}\":{i}")).collect();
            let obj = format!("{{{}}}", fields.join(","));
            let json = format!("[{obj},{obj}]");
            let arr = parse(&mut vm, &json).expect("parse homogeneous array");
            let Value::Obj(arr_id) = arr else {
                panic!("expected array");
            };
            let (first_id, second_id) = match &vm.heap[arr_id as usize].kind {
                Kind::Array(items) => (
                    items[0].obj().expect("first obj"),
                    items[1].obj().expect("second obj"),
                ),
                _ => panic!("expected array"),
            };
            let props = &vm.heap[second_id as usize].props;
            let exact = match arity {
                1 => matches!(props, Props::Inline1 { .. }),
                2 => matches!(props, Props::Shaped2 { .. }),
                4 => matches!(props, Props::Shaped4 { .. }),
                8 => matches!(props, Props::Shaped8 { .. }),
                16 => matches!(props, Props::Shaped16 { .. }),
                _ => unreachable!(),
            };
            assert!(
                exact,
                "arity {arity} expected exact Props variant on predicted sibling"
            );
            if arity >= 2 {
                assert_eq!(
                    vm.heap[first_id as usize].props.shape_id(),
                    vm.heap[second_id as usize].props.shape_id(),
                    "arity {arity} siblings should share ShapeId"
                );
            }
            let opts = Stringify {
                indent: String::new(),
                replacer_fn: None,
                allow: None,
            };
            let out = stringify(&mut vm, &arr, &opts)
                .expect("stringify")
                .expect("native walk");
            let Value::Str(sid) = out else {
                panic!("expected string");
            };
            assert_eq!(vm.text(sid), json);
        }
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn shape_predicted_parse_handles_prefix_fallback_duplicates_and_proto() {
        let rt = Runtime::make();
        let outcome = rt.execute(
            r#"
            // Shorter prefix, longer extension, key mismatch, duplicates, escaped keys, and __proto__.
            const a = JSON.parse('[{"a":1,"b":2,"c":3},{"a":10,"b":20},{"a":100},{"a":1,"b":2,"c":3,"d":4}]');
            const b = JSON.parse('[{"a":1,"b":2},{"a":1,"a":2},{"a":1,"b":2,"a":9},{"x":5,"y":6}]');
            const c = JSON.parse('[{"ab":1,"café":2},{"a\\u0062":3,"café":4}]');
            const d = JSON.parse('[{"__proto__":1,"k":2},{"__proto__":3,"k":4}]');
            const protoOk = Object.getPrototypeOf(d[1]) === Object.prototype
                && Object.prototype.hasOwnProperty.call(d[1], "__proto__")
                && d[1]["__proto__"] === 3
                && d[1].k === 4;
            return [
                JSON.stringify(a),
                JSON.stringify(b),
                JSON.stringify(c),
                protoOk,
                JSON.stringify(d)
            ];
            "#,
        );
        assert_eq!(
            outcome.json().expect("eval"),
            json!([
                r#"[{"a":1,"b":2,"c":3},{"a":10,"b":20},{"a":100},{"a":1,"b":2,"c":3,"d":4}]"#,
                r#"[{"a":1,"b":2},{"a":2},{"a":9,"b":2},{"x":5,"y":6}]"#,
                r#"[{"ab":1,"café":2},{"ab":3,"café":4}]"#,
                true,
                r#"[{"__proto__":1,"k":2},{"__proto__":3,"k":4}]"#,
            ])
        );
    }

    #[test]
    fn shape_predicted_parse_shades_atoms_during_incremental_gc_marking() {
        let mut vm = fresh_vm();
        vm.gc_start_for_test();
        assert!(vm.heap.marking, "expected active GC marking phase");
        let text =
            r#"[{"alpha":1,"beta":"two","gamma":true},{"alpha":3,"beta":"four","gamma":false}]"#;
        let parsed = parse(&mut vm, text).expect("parse during marking");
        vm.stack.push(Slot::pack(parsed));
        vm.gc_collect_full();
        let root = vm.stack.pop().expect("root").get();
        let opts = Stringify {
            indent: String::new(),
            replacer_fn: None,
            allow: None,
        };
        let s = stringify(&mut vm, &root, &opts)
            .expect("stringify")
            .expect("native");
        let Value::Str(sid) = s else {
            panic!("expected string");
        };
        assert_eq!(vm.text(sid), text);
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn fast_number_and_string_lexing_preserve_edge_cases() {
        let rt = Runtime::make();
        let outcome = rt.execute(
            r#"
            const negZero = Object.is(JSON.parse("-0"), -0);
            const posZero = Object.is(JSON.parse("0"), 0);
            const negFloatZero = Object.is(JSON.parse("-0.0"), -0);
            const max15 = JSON.parse("999999999999999") === 999999999999999;
            const min15 = JSON.parse("-999999999999999") === -999999999999999;
            const big16 = JSON.parse("9007199254740993") === 9007199254740992;
            const sci = JSON.parse("-1.5e-2") === -0.015;
            const esc = JSON.parse('"a\\nb\\tc\\"\\\\\\/\\u0041\\u00e9\\uD83D\\uDE00"') === 'a\nb\tc"\\/Aé😀';
            const lone = JSON.parse('"\\uD800"').charCodeAt(0) === 0xd800;
            const bad = ["01", "-01", "1.", "1e", "-", "\"a\nb\"", "\"\\x\""].every(s => {
                try { JSON.parse(s); return false; } catch (_) { return true; }
            });
            return [negZero, posZero, negFloatZero, max15, min15, big16, sci, esc, lone, bad];
            "#,
        );
        assert_eq!(
            outcome.json().expect("eval"),
            json!([true, true, true, true, true, true, true, true, true, true])
        );
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn stringify_fast_walk_respects_proto_to_json_bigint_getters_and_index_order() {
        let rt = Runtime::make();
        let outcome = rt.execute(
            r#"
            // Empty, Inline1, Shaped, index keys, non-enumerable, symbol, indent, null proto.
            const nullProto = Object.create(null);
            nullProto.a = 1;
            const indexed = { b: 1, "2": "two", "0": "zero", a: 2 };
            const nonEnum = { a: 1 };
            Object.defineProperty(nonEnum, "secret", { value: 2, enumerable: false });
            nonEnum[Symbol.toStringTag] = "tag";
            const pretty = JSON.stringify({ a: [1, { b: 2 }] }, null, 2);

            // Clean prototype cache must invalidate when Object.prototype / Array.prototype / BigInt.prototype has toJSON.
            const base = [
                JSON.stringify({}),
                JSON.stringify({ x: 1 }),
                JSON.stringify(nullProto),
                JSON.stringify(indexed),
                JSON.stringify(nonEnum),
                pretty,
                JSON.stringify({ a: 1, toJSON() { return 42; } }),
                JSON.stringify({ get g() { return 7; } }),
            ];

            BigInt.prototype.toJSON = function() { return this.toString(); };
            const bigStr = JSON.stringify({ n: 123n });
            delete BigInt.prototype.toJSON;

            Object.prototype.toJSON = function() { return "obj"; };
            const objProtoStr = JSON.stringify({ a: 1 });
            const arrInheritedStr = JSON.stringify([1, 2]);
            delete Object.prototype.toJSON;

            Array.prototype.toJSON = function() { return "arr"; };
            const arrProtoStr = JSON.stringify([1, 2]);
            delete Array.prototype.toJSON;

            return [...base, bigStr, objProtoStr, arrInheritedStr, arrProtoStr];
            "#,
        );
        assert_eq!(
            outcome.json().expect("eval"),
            json!([
                "{}",
                r#"{"x":1}"#,
                r#"{"a":1}"#,
                r#"{"0":"zero","2":"two","b":1,"a":2}"#,
                r#"{"a":1}"#,
                "{\n  \"a\": [\n    1,\n    {\n      \"b\": 2\n    }\n  ]\n}",
                "42",
                r#"{"g":7}"#,
                r#"{"n":"123"}"#,
                "\"obj\"",
                "\"obj\"",
                "\"arr\"",
            ])
        );
    }

    #[test]
    fn scratch_buffer_is_reused_and_capped_at_64_kib() {
        trim_scratch();
        assert_eq!(scratch_capacity(), 0);

        let mut vm = fresh_vm();
        let small = vm.string_of_str(r#"{"a":1,"b":"hello"}"#);
        let Value::Str(small_id) = small else {
            panic!("expected string");
        };
        let parsed = parse_str_id(&mut vm, small_id).expect("parse small");
        assert!(scratch_capacity() > 0 && scratch_capacity() <= SCRATCH_CAP);

        let opts = Stringify {
            indent: String::new(),
            replacer_fn: None,
            allow: None,
        };
        let _ = stringify(&mut vm, &parsed, &opts).expect("stringify small");
        assert!(scratch_capacity() > 0 && scratch_capacity() <= SCRATCH_CAP);

        // Payloads larger than `SCRATCH_CAP` must not retain oversized capacity in TLS.
        let big_payload = format!("\"{}\"", "x".repeat(SCRATCH_CAP + 4096));
        let big = vm.string_val(big_payload);
        let Value::Str(big_id) = big else {
            panic!("expected string");
        };
        let big_parsed = parse_str_id(&mut vm, big_id).expect("parse big");
        assert!(scratch_capacity() <= SCRATCH_CAP);
        let _ = stringify(&mut vm, &big_parsed, &opts).expect("stringify big");
        assert!(scratch_capacity() <= SCRATCH_CAP);

        trim_scratch();
        assert_eq!(scratch_capacity(), 0);
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn overwritten_date_to_json_restarts_before_running_user_code() {
        let rt = Runtime::make();
        let outcome = rt.execute(
            r#"
            const origDateToJson = Date.prototype.toJSON;
            let calls = 0;
            const parent = { d: new Date(0), o: { k: 1 }, b: 2, n: 5n };
            Date.prototype.toJSON = function () {
                calls += 1;
                Object.prototype.toJSON = function () { return "patched-obj"; };
                BigInt.prototype.toJSON = function () { return "patched-big-" + this.toString(); };
                parent.b = 99;
                return "patched-date";
            };
            const first = JSON.stringify(parent);
            Date.prototype.toJSON = origDateToJson;
            delete Object.prototype.toJSON;
            delete BigInt.prototype.toJSON;

            // Also verify deleting a property from an enclosing Shaped* parent inside overwritten Date.prototype.toJSON.
            let delCalls = 0;
            const parent2 = { d: new Date(0), dropMe: 1, keep: 2 };
            Date.prototype.toJSON = function () {
                delCalls += 1;
                delete parent2.dropMe;
                parent2.keep = 42;
                return "ok";
            };
            const second = JSON.stringify(parent2);
            Date.prototype.toJSON = origDateToJson;

            return [calls, first, delCalls, second];
            "#,
        );
        assert_eq!(
            outcome.json().expect("eval"),
            json!([
                1,
                r#"{"d":"patched-date","o":"patched-obj","b":99,"n":"patched-big-5"}"#,
                1,
                r#"{"d":"ok","keep":42}"#,
            ])
        );
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn error_object_name_or_message_restarts_native_stringify() {
        let rt = Runtime::make();
        let outcome = rt.execute(
            r#"
            // An Error whose message is an object with `toString` must restart into the internal walk
            // (never running `toString` during native `write_json`).
            let toStringRan = false;
            const err1 = new Error("init");
            const parent1 = { e: err1, b: 1 };
            err1.message = {
                toString() {
                    toStringRan = true;
                    BigInt.prototype.toJSON = function () { return this.toString(); };
                    parent1.b = 99;
                    return "mutated";
                },
            };
            const out1 = JSON.stringify(parent1);

            // An Error whose message object has `toJSON` mutating `BigInt.prototype.toJSON` and the
            // enclosing Shaped* parent object must run cleanly in the internal walk once.
            let toJsonCalls = 0;
            const err2 = new Error("init");
            const parent2 = { e: err2, b: 1, n: 5n };
            err2.message = {
                toString() {
                    toStringRan = true;
                    return "unexpected";
                },
                toJSON() {
                    toJsonCalls += 1;
                    BigInt.prototype.toJSON = function () { return "big-" + this.toString(); };
                    parent2.b = 99;
                    return "from-tojson";
                },
            };
            const out2 = JSON.stringify(parent2);
            delete BigInt.prototype.toJSON;

            // Object-valued `name` also restarts cleanly.
            const err3 = new Error("msg");
            const parent3 = { e: err3, x: 1 };
            err3.name = {
                toJSON() {
                    parent3.x = 42;
                    return "CustomErr";
                },
            };
            const out3 = JSON.stringify(parent3);

            return [toStringRan, out1, toJsonCalls, out2, out3];
            "#,
        );
        assert_eq!(
            outcome.json().expect("eval"),
            json!([
                false,
                r#"{"e":{"name":"Error","message":{}},"b":1}"#,
                1,
                r#"{"e":{"name":"Error","message":"from-tojson"},"b":99,"n":"big-5"}"#,
                r#"{"e":{"name":"CustomErr","message":"msg"},"x":42}"#,
            ])
        );
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn shape_predicted_parse_handles_single_slot_duplicate_and_unpaired_surrogate_key() {
        let rt = Runtime::make();
        let outcome = rt.execute(
            r#"
            // 1-slot predicted shape followed by a duplicate key on the second sibling.
            const dup = JSON.parse('[{"a":1},{"a":1,"a":2}]');
            const dupKeys = Object.keys(dup[1]);

            // Escaped and raw carrier unpaired-surrogate keys (`\uD800`) across predicted siblings.
            const escSurr = JSON.parse('[{"\\uD800":1,"k":2},{"\\uD800":3,"k":4}]');
            const rawText = '[{"' + "\uD800" + '":1,"k":2},{"' + "\uD800" + '":3,"k":4}]';
            const rawSurr = JSON.parse(rawText);
            const escKeyCode = Object.keys(escSurr[1])[0].charCodeAt(0);
            const rawKeyCode = Object.keys(rawSurr[1])[0].charCodeAt(0);

            return [
                JSON.stringify(dup),
                dupKeys,
                escKeyCode === 0xd800 && escSurr[1]["\uD800"] === 3 && escSurr[1].k === 4,
                rawKeyCode === 0xd800 && rawSurr[1]["\uD800"] === 3 && rawSurr[1].k === 4,
                JSON.stringify(escSurr),
                JSON.stringify(rawSurr),
            ];
            "#,
        );
        assert_eq!(
            outcome.json().expect("eval"),
            json!([
                r#"[{"a":1},{"a":2}]"#,
                ["a"],
                true,
                true,
                r#"[{"\ud800":1,"k":2},{"\ud800":3,"k":4}]"#,
                r#"[{"\ud800":1,"k":2},{"\ud800":3,"k":4}]"#,
            ])
        );
    }
}
