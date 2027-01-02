//! Native built-ins: prototypes, constructors and global functions, created fresh for every run.

pub(crate) mod array;
pub mod bigint;
mod buffer;
pub mod bytes;
pub(crate) mod collections;
pub mod date;
pub(crate) mod date_locale;
pub mod exotic;
pub(crate) mod fuel;
pub mod iterator;
pub(crate) mod number_locale;
mod numfmt;
pub(crate) mod object;
pub mod regexp;
mod regexp_syntax;
pub(crate) mod sets;
pub(crate) mod string;
pub mod typed;
mod uri;
pub mod web;

use crate::object::*;
use crate::value::{Id, Slot, Value};
use crate::vm::{NativeFn, Res, Vm};

/// The fresh runtime, made once for the process: what `Vm::new_scratch` and `Vm::setup` make before any program or
/// host global, which is the same for every run. A run copies it instead of making it again, which was most of what
/// a short program cost. Its strings come first in every run's (`Strings::fresh`), so its atoms and string ids are
/// the same in all of them.
pub(crate) struct Image {
    pub atoms: std::sync::Arc<crate::strings::BaseStrings>,
    pub heap: crate::collector::Heap,
    pub realm: crate::vm::Realm,
    pub names: crate::vm::Names,
    pub global_map: rustc_hash::FxHashMap<Atom, Value>,
    pub char_strs: Vec<crate::strings::StrId>,
    /// Native function pointers for `Array.isArray`, `Array.prototype.push`, `Array.prototype.pop`
    /// so `fast_math_of` can restore their `FastMath` tags without touching `builtins/array.rs`.
    pub array_fast: Option<(NativeFn, NativeFn, NativeFn)>,
}

impl Image {
    /// Whether `atoms` started as this image's: its strings and atoms are the first of them.
    pub fn seeds(&self, atoms: &crate::strings::Strings) -> bool {
        if atoms.has_base(&self.atoms) {
            return true;
        }
        let (bufs, count) = self.atoms.counts();
        let (have_bufs, have) = atoms.counts();
        have_bufs >= bufs
            && have >= count
            && atoms.lookup("length") == Some(self.names.length)
            && atoms.lookup("buffer") == Some(self.names.buffer)
    }
}

pub(crate) fn image() -> &'static Image {
    static IMAGE: std::sync::OnceLock<Image> = std::sync::OnceLock::new();
    IMAGE.get_or_init(|| {
        let mut atoms = crate::strings::Strings::new();
        atoms.gc_limit = usize::MAX;
        let mut vm = Vm::new_scratch(
            crate::host::RunHost::bare(),
            crate::Limits::default(),
            atoms,
        );
        vm.disable_gc();
        vm.setup();
        let array_fast = extract_array_fast_fns(&vm);
        vm.heap.freeze_for_image(&vm.shapes);
        Image {
            atoms: std::mem::replace(&mut vm.atoms, crate::strings::Strings::new()).into_base(),
            heap: std::mem::replace(&mut vm.heap, crate::collector::Heap::with_capacity(0)),
            realm: vm.realm.clone(),
            names: vm.names.clone(),
            global_map: std::mem::take(&mut vm.global_map),
            char_strs: std::mem::replace(&mut vm.char_strs, std::borrow::Cow::Borrowed(&[]))
                .into_owned(),
            array_fast,
        }
    })
}

fn tag_native_prop(vm: &mut Vm, holder: Id, name: &str, tag: FastMath) {
    let Some(key) = vm.atoms.lookup(name) else {
        return;
    };
    if let Some(Value::Obj(id)) = vm.heap[holder as usize].props.get(key, &vm.shapes)
        && let Kind::Native { fast, .. } = &mut vm.heap[id as usize].kind
    {
        *fast = tag;
    }
}

fn tag_array_fast_methods(vm: &mut Vm) {
    if let Some(array_key) = vm.atoms.lookup("Array")
        && let Some(&Value::Obj(array_ctor)) = vm.global_map.get(&array_key)
    {
        tag_native_prop(vm, array_ctor, "isArray", FastMath::ArrayIsArray);
    }
    let ap = vm.realm.array_proto;
    tag_native_prop(vm, ap, "push", FastMath::ArrayPush);
    tag_native_prop(vm, ap, "pop", FastMath::ArrayPop);
}

fn native_fn_prop(vm: &Vm, holder: Id, name: &str) -> Option<NativeFn> {
    let key = vm.atoms.lookup(name)?;
    let Value::Obj(id) = vm.heap[holder as usize].props.get(key, &vm.shapes)? else {
        return None;
    };
    match &vm.heap[id as usize].kind {
        Kind::Native { f, .. } => Some(*f),
        _ => None,
    }
}

fn extract_array_fast_fns(vm: &Vm) -> Option<(NativeFn, NativeFn, NativeFn)> {
    let array_key = vm.atoms.lookup("Array")?;
    let &Value::Obj(array_ctor) = vm.global_map.get(&array_key)? else {
        return None;
    };
    let is_array = native_fn_prop(vm, array_ctor, "isArray")?;
    let ap = vm.realm.array_proto;
    let push = native_fn_prop(vm, ap, "push")?;
    let pop = native_fn_prop(vm, ap, "pop")?;
    Some((is_array, push, pop))
}

/// Restores the `FastMath` tag for any built-in native function (used on snapshot restore).
pub(crate) fn fast_math_of(f: NativeFn) -> FastMath {
    let fast = string::fast_math_of(f);
    if fast != FastMath::None {
        return fast;
    }
    if std::ptr::fn_addr_eq(f, collections::MAP_GET) {
        return FastMath::MapGet;
    }
    if std::ptr::fn_addr_eq(f, collections::MAP_HAS) {
        return FastMath::MapHas;
    }
    if std::ptr::fn_addr_eq(f, collections::SET_HAS) {
        return FastMath::SetHas;
    }
    if let Some((is_array, push, pop)) = image().array_fast {
        if std::ptr::fn_addr_eq(f, is_array) {
            return FastMath::ArrayIsArray;
        }
        if std::ptr::fn_addr_eq(f, push) {
            return FastMath::ArrayPush;
        }
        if std::ptr::fn_addr_eq(f, pop) {
            return FastMath::ArrayPop;
        }
    }
    FastMath::None
}

/// Prototypes of the standard-library kinds beyond the core ones in `Realm`.
#[derive(Clone, Default)]
pub struct StdProtos {
    pub regexp: Id,
    pub date: Id,
    pub uint8: Id,
    pub buffer: Id,
    pub text_encoder: Id,
    pub text_decoder: Id,
    pub weak_map: Id,
    pub weak_set: Id,
    pub iterator_helper: Id,
    pub uri_error: Id,
    pub url: Id,
    pub params: Id,
    pub headers: Id,
    pub array_buffer: Id,
    /// `DataView.prototype`, made with the typed arrays (`LAZY_TYPED`).
    pub data_view: Id,
    /// `Math`, `JSON` and `crypto` (with its lazy group), whose `Symbol.toStringTag` objects inheriting from them
    /// report (see `object::class_tag`).
    pub math: Id,
    pub json: Id,
    pub crypto: Id,
    /// `BigInt.prototype`, made with its lazy group (`LAZY_BIGINT`).
    pub bigint: Id,
    /// The prototypes of the typed arrays other than Uint8Array, in `Elem::TYPED` order.
    pub typed: [Id; 11],
    /// The lazily installed groups already set up (see `LAZY`).
    pub loaded: u16,
}

impl StdProtos {
    /// The prototype of a typed array of `elem`, or of `ArrayBuffer`.
    pub fn typed_proto(&self, elem: bytes::Elem) -> Id {
        match elem {
            bytes::Elem::U8 => self.uint8,
            bytes::Elem::ArrayBuffer => self.array_buffer,
            bytes::Elem::DataView => self.data_view,
            e => {
                let i = bytes::Elem::TYPED.iter().position(|t| *t == e).unwrap_or(1);
                self.typed[i.saturating_sub(1)]
            }
        }
    }
}

/// Built-in groups installed only when a program names one of their globals (or makes one of their values), so a
/// run pays for what it uses: (bit, globals, setup).
/// A lazy group: its bit, the globals it defines, and its setup.
type LazyGroup = (u16, &'static [&'static str], fn(&mut Vm));

const LAZY: &[LazyGroup] = &[
    (1, &["RegExp"], regexp::setup),
    (2, &["Date"], date::setup),
    (
        4,
        &[
            "Uint8Array",
            "Buffer",
            "TextEncoder",
            "TextDecoder",
            "atob",
            "btoa",
        ],
        setup_bytes,
    ),
    // The typed arrays besides Uint8Array: also made when a program reaches a typed array's `buffer` or a host
    // function returns one.
    (
        LAZY_TYPED,
        &[
            "ArrayBuffer",
            "DataView",
            "Uint16Array",
            "Uint32Array",
            "Int32Array",
            "Float32Array",
            "Float64Array",
            "Int8Array",
            "Uint8ClampedArray",
            "Int16Array",
            "Float16Array",
            "BigInt64Array",
            "BigUint64Array",
        ],
        typed::setup,
    ),
    (
        LAZY_COLLECTIONS,
        &["Map", "Set", "Object", "WeakMap", "WeakSet"],
        sets::setup,
    ),
    (
        16,
        &[
            "encodeURI",
            "encodeURIComponent",
            "decodeURI",
            "decodeURIComponent",
        ],
        uri::setup,
    ),
    (32, &["URL", "URLSearchParams", "Headers"], web::setup),
    (64, &["crypto", "structuredClone"], web::setup_globals),
    (LAZY_BIGINT, &["BigInt"], bigint::setup),
    // Members a core global gained, made when a program names their holder (or one that leads to it).
    (256, &["console"], object::setup_console),
    (LAZY_SYMBOLS, &["Symbol", "Object"], object::setup_symbols),
    (LAZY_FROM_ASYNC, &["Array"], array::setup_from_async),
];

pub const LAZY_REGEXP: u16 = 1;
pub const LAZY_DATE: u16 = 2;
pub const LAZY_BYTES: u16 = 4;
pub const LAZY_COLLECTIONS: u16 = 8;
pub const LAZY_WEB: u16 = 32;
pub const LAZY_BIGINT: u16 = 128;
pub const LAZY_SYMBOLS: u16 = 512;
pub const LAZY_FROM_ASYNC: u16 = 1024;
pub const LAZY_TYPED: u16 = 2048;

fn setup_bytes(vm: &mut Vm) {
    bytes::setup(vm);
    buffer::setup(vm);
}

/// Installs the lazy group with `bit`, once.
pub fn ensure(vm: &mut Vm, bit: u16) {
    if vm.realm.std.loaded & bit != 0 {
        return;
    }
    vm.realm.std.loaded |= bit;
    if let Some((_, _, setup)) = LAZY.iter().find(|(b, _, _)| *b == bit) {
        // The group's built-ins take their label classes as they are made (`Vm::classify_natives`): the objects
        // `making_builtins` notes.
        #[cfg(feature = "labels")]
        let before = vm.lazy_builtins.len();
        vm.making_builtins(*setup);
        #[cfg(feature = "labels")]
        if vm.labels.is_some() {
            let made: rustc_hash::FxHashSet<_> =
                vm.lazy_builtins[before..].iter().copied().collect();
            vm.classify_natives(Some(&made));
        }
    }
}

/// Whether `name` triggers any lazy built-in group not yet loaded in `vm`.
pub(crate) fn has_unloaded_global(vm: &Vm, name: &str) -> bool {
    LAZY.iter()
        .any(|(bit, names, _)| vm.realm.std.loaded & *bit == 0 && names.contains(&name))
}

/// Installs the lazy groups `name` brings (one defines it, others add to it); false when no group does.
pub fn ensure_global(vm: &mut Vm, name: &str) -> bool {
    let mut found = false;
    for (bit, names, _) in LAZY {
        if names.contains(&name) {
            ensure(vm, *bit);
            found = true;
        }
    }
    found
}

/// Installs the lazy groups a program needs: those its globals bring, and the lazy members of `Object` and `Array` when
/// it names `constructor`, which reaches them from any object or array.
pub fn ensure_program(vm: &mut Vm, program: &crate::bytecode::Program) {
    ensure_globals(vm, &program.globals);
    if program.names_constructor {
        ensure(vm, LAZY_COLLECTIONS);
        ensure(vm, LAZY_SYMBOLS);
        ensure(vm, LAZY_FROM_ASYNC);
    }
}

/// Installs the lazy groups a program's referenced globals need.
pub fn ensure_globals(vm: &mut Vm, globals: &[Atom]) {
    for a in globals {
        let name = vm.atoms.text(*a);
        let bits: Vec<u16> = LAZY
            .iter()
            .filter(|(_, names, _)| names.contains(&name))
            .map(|(bit, _, _)| *bit)
            .collect();
        for bit in bits {
            ensure(vm, bit);
        }
    }
}

#[inline]
pub fn arg(args: &[Value], i: usize) -> Value {
    args.get(i).cloned().unwrap_or_default()
}

/// A safe point in a long native loop: every `mask + 1` iterations it checks the run's time and slice limits, and its
/// heap limit when the run meters the heap, so a built-in that stays in Rust for a long time still respects them. A
/// short loop pays one bit test an iteration.
#[inline(always)]
pub(crate) fn budget_point(vm: &mut Vm, iter: usize, mask: usize) -> Res {
    if (iter & mask) != mask {
        return Ok(Value::Undef);
    }
    budget_point_slow(vm)
}

#[cold]
#[inline(never)]
fn budget_point_slow(vm: &mut Vm) -> Res {
    vm.check_time()?;
    if vm.heap_meter.is_some() && vm.replay_meter.is_none() {
        vm.heap_point(0);
        // Over the limit, the run ends at this point, as at any other.
        if vm.fatal.is_some() {
            return Err(Value::Undef);
        }
    }
    Ok(Value::Undef)
}

impl Vm {
    // Inlined into `method`; see there.
    #[inline(always)]
    pub fn native_fn(&mut self, name: &'static str, length: u8, f: NativeFn, data: Value) -> Value {
        self.native_fn_fast(name, length, f, data, FastMath::None)
    }

    #[inline(always)]
    pub(crate) fn native_fn_fast(
        &mut self,
        name: &'static str,
        length: u8,
        f: NativeFn,
        data: Value,
        fast: FastMath,
    ) -> Value {
        let name = self.atoms.intern_static(name);
        let proto = self.realm.function_proto;
        Value::Obj(self.alloc(Obj::new(
            Some(proto),
            Kind::Native {
                f,
                data: Slot::pack(data),
                name,
                length,
                ctor: false,
                fast,
            },
        )))
    }

    #[inline(always)]
    pub(crate) fn fast_method(
        &mut self,
        target: Id,
        name: &'static str,
        length: u8,
        f: NativeFn,
        fast: FastMath,
    ) -> Value {
        let v = self.native_fn_fast(name, length, f, Value::Undef, fast);
        let key = self.atoms.intern(name);
        self.define_hidden(target, key, v);
        v
    }

    // Inlined into the setup of built-ins, which runs for every run: with the collector's hooks in `alloc`, `heap[_]`
    // and the interner, the compiler stops doing so itself, and setting up a run costs a few percent more.
    #[inline(always)]
    pub fn method(&mut self, target: Id, name: &'static str, length: u8, f: NativeFn) -> Value {
        let v = self.native_fn(name, length, f, Value::Undef);
        let key = self.atoms.intern(name);
        self.define_hidden(target, key, v);
        v
    }

    fn methods(&mut self, target: Id, list: &[(&'static str, u8, NativeFn)]) {
        for (name, len, f) in list {
            self.method(target, name, *len, *f);
        }
    }

    // Inlined as `method` is.
    #[inline(always)]
    pub(crate) fn constant(&mut self, target: Id, name: &'static str, v: Value) {
        let key = self.atoms.intern_static(name);
        self.heap.mark_contained(v);
        self.heap[target as usize]
            .props
            .insert(key, v, FIXED, &mut self.shapes);
    }

    /// A constructor whose `prototype` is `proto`; `data` reaches the native as its callee data.
    fn ctor(&mut self, name: &'static str, length: u8, f: NativeFn, proto: Id, data: Value) -> Id {
        let name_atom = self.atoms.intern_static(name);
        let fp = self.realm.function_proto;
        let c = self.alloc(Obj::new(
            Some(fp),
            Kind::Native {
                f,
                data: Slot::pack(data),
                name: name_atom,
                length,
                ctor: true,
                fast: FastMath::None,
            },
        ));
        let (pk, ck) = (self.names.prototype, self.names.constructor);
        self.heap[c as usize]
            .props
            .insert(pk, Value::Obj(proto), FIXED, &mut self.shapes);
        self.define_hidden(proto, ck, Value::Obj(c));
        self.global(name, Value::Obj(c));
        c
    }

    fn global(&mut self, name: &'static str, v: Value) {
        let a = self.atoms.intern_static(name);
        self.global_map.insert(a, v);
    }

    fn plain(&mut self, proto: Id) -> Id {
        self.alloc(Obj::new(Some(proto), Kind::Ordinary))
    }

    pub fn native_data(&self, callee: Id) -> Value {
        match &self.heap[callee as usize].kind {
            Kind::Native { data, .. } => data.get(),
            _ => Value::Undef,
        }
    }

    /// An iterator result `{ value, done }`.
    pub fn iter_result(&mut self, value: Value, done: bool) -> Value {
        let id = self.new_object();
        let (vk, dk) = (self.names.value, self.names.done);
        self.heap.mark_contained(value);
        let slot = Slot::pack(value);
        if !slot.is_uninit()
            && let Some(shape) = self.shapes.iter_result_shape(vk, dk)
        {
            self.heap[id as usize].props = Props::Shaped2 {
                values: Box::new([slot, Slot::pack(Value::Bool(done))]),
                shape,
            };
        } else {
            let props = &mut self.heap[id as usize].props;
            props.push_new(vk, value, DEFAULT_FLAGS, &mut self.shapes);
            props.push_new(dk, Value::Bool(done), DEFAULT_FLAGS, &mut self.shapes);
        }
        Value::Obj(id)
    }

    /// Makes the fresh runtime's built-ins, unless the VM was made with them (`Vm::new` from the image).
    pub fn setup(&mut self) {
        if self.heap.len() != 0 {
            return;
        }
        let object_proto = self.alloc(Obj::new(None, Kind::Ordinary));
        self.realm.object_proto = object_proto;
        // Function.prototype is itself a function that accepts anything and returns undefined, as in JS.
        let name = self.atoms.intern_static("");
        let function_proto = self.alloc(Obj::new(
            Some(object_proto),
            Kind::Native {
                f: function_proto_call,
                data: Slot::UNDEF,
                name,
                length: 0,
                ctor: false,
                fast: FastMath::None,
            },
        ));
        self.realm.function_proto = function_proto;
        // Array.prototype is itself an array, as in the reference.
        self.realm.array_proto = self.alloc(Obj::new(Some(object_proto), Kind::Array(Vec::new())));
        self.realm.string_proto = self.plain(object_proto);
        self.realm.number_proto = self.plain(object_proto);
        self.realm.boolean_proto = self.plain(object_proto);
        self.realm.symbol_proto = self.plain(object_proto);
        self.realm.error_proto = self.plain(object_proto);
        let ep = self.realm.error_proto;
        self.realm.type_error_proto = self.plain(ep);
        self.realm.range_error_proto = self.plain(ep);
        self.realm.syntax_error_proto = self.plain(ep);
        self.realm.reference_error_proto = self.plain(ep);
        self.realm.aggregate_error_proto = self.plain(ep);
        self.realm.promise_proto = self.plain(object_proto);
        self.realm.map_proto = self.plain(object_proto);
        self.realm.set_proto = self.plain(object_proto);
        self.realm.iter_proto = self.plain(object_proto);
        let ip = self.realm.iter_proto;
        self.realm.generator_proto = self.plain(ip);
        // %GeneratorPrototype%'s `constructor` is %GeneratorFunction.prototype%, read-only, before its methods.
        let fp = self.realm.function_proto;
        let gfp = self.alloc(Obj::new(Some(fp), Kind::Ordinary));
        self.realm.generator_function_proto = gfp;
        let (gp, ck) = (self.realm.generator_proto, self.names.constructor);
        self.heap[gp as usize]
            .props
            .push_new(ck, Value::Obj(gfp), 0, &mut self.shapes);
        let values = self.native_fn("argumentsValues", 0, arguments_values, Value::Undef);
        self.realm.arguments_values = values.as_obj().unwrap_or(0);

        object::setup(self);
        array::setup(self);
        tag_array_fast_methods(self);
        string::setup(self);
        collections::setup(self);
        iterator::setup(self);
        iterator::setup_helpers(self);
        self.setup_async_iteration();

        self.global("NaN", Value::Num(f64::NAN));
        self.global("Infinity", Value::Num(f64::INFINITY));
        self.global("undefined", Value::Undef);
    }
}

fn function_proto_call(_vm: &mut Vm, _this: Value, _args: &[Value], _: Id) -> crate::vm::Res {
    Ok(Value::Undef)
}

pub fn this_obj(vm: &mut Vm, this: &Value, what: &str) -> Result<Id, Value> {
    match this {
        Value::Obj(id) => Ok(*id),
        _ => Err(vm.type_error(&format!("{what} called on a non-object"))),
    }
}

/// `Frame::convert` with what the conversion throws coming back to the frame as `Input::Threw`, as `Frame::catching`
/// calls: a `ForOf` body that converts waits on it with `Flow::Call`, so a throw closes the iterator.
pub(crate) fn convert_catching(
    vm: &mut Vm,
    fr: crate::native::Frame,
    v: Value,
    hint: crate::ops::Hint,
) -> Result<crate::native::Step, Value> {
    let sp = (vm.stack.len() - fr.base()) as u32;
    vm.handlers_mut().push(crate::vm::Handler {
        pc: crate::native::THREW as u32,
        sp,
    });
    fr.convert(vm, v, hint)
}

pub fn to_index(vm: &mut Vm, v: &Value, len: usize, default: usize) -> Result<usize, Value> {
    if let Value::Undef = v {
        return Ok(default);
    }
    let n = crate::value::to_integer(vm.number_of(v)?);
    Ok(if n < 0.0 {
        (len as f64 + n).max(0.0) as usize
    } else {
        n.min(len as f64) as usize
    })
}

/// ToString without consulting program-defined methods, as the reference's `coerceToString`: an array joins its
/// elements, a Date, RegExp or Error uses its built-in form, any other object is `[object Tag]`.
pub fn builtin_string(vm: &mut Vm, v: &Value) -> Result<String, Value> {
    let Value::Obj(id) = v else {
        let s = vm.string_of(v)?;
        return Ok(vm.text(s).to_owned());
    };
    let id = *id;
    if matches!(vm.heap[id as usize].kind, Kind::Array(_)) {
        vm.densify(id)?;
    }
    Ok(match &vm.heap[id as usize].kind {
        Kind::Array(items) => {
            let items = items.clone();
            let mut out = String::new();
            for (i, &item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if !item.is_nullish() && !item.is_uninit() {
                    out.push_str(&builtin_string(vm, &item.get())?);
                }
                if out.len() > crate::ops::MAX_STRING_LEN {
                    return Err(vm.range_error("Invalid string length"));
                }
            }
            out
        }
        Kind::Date(t) => date::display(*t),
        Kind::RegExp(_) => regexp::inspect(vm, id),
        Kind::Bytes(b) if b.elem == bytes::Elem::ArrayBuffer => "[object ArrayBuffer]".to_owned(),
        Kind::Bytes(b) if b.elem == bytes::Elem::DataView => "[object DataView]".to_owned(),
        Kind::Bytes(b) if b.elem != bytes::Elem::U8 => bytes::join_nums(vm, b, ","),
        Kind::Bytes(b) if b.buffer => {
            crate::strings::external_text(String::from_utf8_lossy(&b.to_vec(vm)).into_owned())
        }
        Kind::Bytes(b) => {
            let parts: Vec<String> = b.to_vec(vm).iter().map(u8::to_string).collect();
            parts.join(",")
        }
        Kind::Error(_) => {
            let (nk, mk) = (vm.names.name, vm.names.message);
            let name = match vm.get_obj(id, nk) {
                Value::Str(s) => vm.text(s).to_owned(),
                _ => "Error".to_owned(),
            };
            let message = match vm.get_obj(id, mk) {
                Value::Str(s) => vm.text(s).to_owned(),
                _ => String::new(),
            };
            if message.is_empty() {
                name
            } else if name.is_empty() {
                message
            } else {
                format!("{name}: {message}")
            }
        }
        Kind::Namespace(_) => "[object Object]".to_owned(),
        Kind::Url(_) => web::url_href(vm, id),
        Kind::SearchParams(_) => web::params_text(vm, id),
        _ => format!("[object {}]", object::tag_of(vm, v)),
    })
}

/// ToNumber without consulting program-defined methods, as the reference's `coerceToNumber`.
pub fn builtin_number(vm: &mut Vm, v: &Value) -> Result<f64, Value> {
    match v {
        Value::Obj(id) => {
            if let Kind::Date(t) = vm.heap[*id as usize].kind {
                return Ok(t);
            }
            if let Kind::Namespace(_) = vm.heap[*id as usize].kind {
                return Ok(f64::NAN);
            }
            let s = builtin_string(vm, v)?;
            Ok(crate::value::str_to_num(&s))
        }
        v => vm.number_of(v),
    }
}

/// ToIntegerOrInfinity over `builtin_number`.
pub fn builtin_integer(vm: &mut Vm, v: &Value) -> Result<f64, Value> {
    Ok(crate::value::to_integer(builtin_number(vm, v)?))
}

/// How diagnostics refer to a value, as the reference's `describeValue` does: `a number`, `an array`, `a Date`.
pub fn describe_value(vm: &Vm, v: &Value) -> String {
    let tag = match v {
        Value::Undef | Value::Uninit => return "undefined".into(),
        Value::Null => return "null".into(),
        Value::Token(_) => return "an opaque host token".into(),
        Value::Obj(id) => match &vm.heap[*id as usize].kind {
            Kind::Array(_) => return "an array".into(),
            Kind::Namespace(_) => return "a namespace reference".into(),
            Kind::Closure(_) | Kind::Native { .. } | Kind::Bound(_) => return "a function".into(),
            Kind::Promise(_) => return "an un-awaited Promise".into(),
            Kind::Generator(_) => return "a generator".into(),
            Kind::ArrayIter { .. }
            | Kind::MapIter { .. }
            | Kind::StrIter { .. }
            | Kind::ListIter { .. } => return "an iterator".into(),
            _ => object::tag_of(vm, v),
        },
        _ => return format!("a {}", vm.type_of(v)),
    };
    if tag == "Object" {
        return "a data object".into();
    }
    let article = if tag.starts_with(['A', 'E', 'I', 'O']) {
        "an"
    } else {
        "a"
    };
    format!("{article} {tag}")
}

/// The reference's error for a method called on the wrong kind of receiver.
pub fn incompatible(vm: &mut Vm, method: &str, this: &Value) -> Value {
    let d = describe_value(vm, this);
    vm.type_error(&format!("{method} called on incompatible receiver {d}."))
}

/// Checks a callback argument, as the reference's `requireCallback` does.
pub fn require_callback(vm: &mut Vm, f: &Value, name: &str) -> Result<Value, Value> {
    if supported_callback(vm, f) {
        return Ok(*f);
    }
    if vm.type_of(f) == "function" {
        return Err(unsupported_callable(
            vm,
            name,
            "callback",
            "(value) => fn(value)",
        ));
    }
    Err(vm.type_error(&format!("{name} expects a function callback.")))
}

/// Whether callback sites (array methods, replacers, promise reactions) admit `f`, as the reference's
/// `isSupportedCallback`: any function but a namespace reference and the built-ins marked `NOT_CALLBACK`.
pub fn supported_callback(vm: &Vm, f: &Value) -> bool {
    let Value::Obj(id) = f else {
        return false;
    };
    let o = &vm.heap[*id as usize];
    match o.kind {
        Kind::Namespace(_) => false,
        Kind::Native { .. } => o.flags & NOT_CALLBACK == 0,
        _ => o.is_callable(),
    }
}

/// The error for a function a callback site doesn't admit, with the arrow function to wrap it in.
pub fn unsupported_callable(vm: &mut Vm, name: &str, role: &str, example: &str) -> Value {
    vm.type_error(&format!(
        "{name} cannot use this callable as a {role}; wrap it in an arrow function, e.g. {example}."
    ))
}

/// Declares getter-only accessor properties on a built-in prototype. Instances answer them through their exotic
/// hooks; the slot on the prototype holds `Uninit`, which a property read turns into `accessor_error`, so reading
/// one from the prototype itself (or an object that merely inherits it) throws as the reference's getters do.
fn accessors(vm: &mut Vm, proto: Id, names: &[&'static str]) {
    for name in names {
        let k = vm.atoms.intern_static(name);
        vm.heap[proto as usize]
            .props
            .insert(k, Value::Uninit, 0, &mut vm.shapes);
    }
}

/// Reading an accessor of `this` that its kind doesn't answer: `RegExp.prototype` reads as the empty pattern with no
/// flags set, as in JS; anything else is `accessor_error`.
#[cold]
pub fn accessor_read(vm: &mut Vm, this: Id, key: Atom) -> Res {
    if !vm.restricted_hit
        && let Some(v) = prototype_read(vm, this, key)
    {
        return Ok(v);
    }
    // `Symbol.prototype.description` of anything but a symbol.
    if !vm.restricted_hit && vm.symbol_accessor(this, key) {
        return Err(object::this_symbol(vm, &Value::Obj(this), "description").unwrap_err());
    }
    Err(accessor_error(vm, this, key))
}

/// A built-in accessor read from the prototype that has it, which answers for itself: `RegExp.prototype`'s.
pub fn prototype_read(vm: &mut Vm, this: Id, key: Atom) -> Option<Value> {
    if vm.realm.std.loaded & LAZY_REGEXP != 0 && this == vm.realm.std.regexp {
        return regexp::prototype_prop(vm, key);
    }
    None
}

/// The error for reading an accessor of `this`, which is not the kind the accessor belongs to.
pub fn accessor_error(vm: &mut Vm, this: Id, key: Atom) -> Value {
    if std::mem::take(&mut vm.restricted_hit) {
        return object::restricted(vm, Value::Undef, &[], 0).unwrap_err();
    }
    let (pk, nk) = (vm.names.constructor, vm.names.name);
    let mut owner = Some(this);
    while let Some(o) = owner {
        if matches!(
            vm.heap[o as usize].props.get(key, &vm.shapes),
            Some(Value::Uninit)
        ) {
            break;
        }
        owner = vm.heap[o as usize].proto();
    }
    let ctor = match owner.map(|o| vm.get_obj(o, pk)) {
        Some(Value::Obj(c)) => match vm.get_obj(c, nk) {
            Value::Str(s) => vm.text(s).to_owned(),
            _ => String::new(),
        },
        _ => String::new(),
    };
    let k = vm.atoms.text(key).to_owned();
    incompatible(vm, &format!("{ctor}.prototype.{k}"), &Value::Obj(this))
}

/// An arguments object's `[Symbol.iterator]`: its values by `length` and index, read when it is called.
fn arguments_values(vm: &mut Vm, this: Value, _args: &[Value], _: Id) -> Res {
    let Value::Obj(id) = this else {
        return Err(vm.type_error("argumentsValues called on a non-object."));
    };
    let lk = vm.names.length;
    let len = vm.get_calling(id, lk)?;
    let n = crate::value::to_integer(vm.number_of(&len)?).max(0.0) as usize;
    let mut items = Vec::with_capacity(n.min(1 << 16));
    for i in 0..n {
        let k = vm.atoms.intern(&i.to_string());
        items.push(vm.get_calling(id, k)?);
    }
    let proto = vm.realm.iter_proto;
    let it = Kind::ListIter {
        items: items.into(),
        pos: 0,
    };
    Ok(Value::Obj(vm.alloc(Obj::new(Some(proto), it))))
}
