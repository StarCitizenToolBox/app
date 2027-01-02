//! Property access, conversions, operators and iteration on program values.

use crate::builtins::exotic;
use crate::bytecode::{ITER_FOR_OF, Site};
use crate::iteration::{BY_CLOSE, BY_COUNTED, BY_RESUME, BY_UNCOUNTED};
use crate::object::*;
use crate::strings::StrId;
use crate::value::{Id, Slot, Value, num_to_string, str_to_num};
use crate::vm::{NATIVE_FUEL, REQ_NEXT, REQ_RETURN, Res, Vm};

pub const MAX_STRING_LEN: usize = 1 << 24;
const UNAWAITED: &str =
    "This value is an un-awaited Promise; await it first - e.g. `const result = await load(...)`.";
/// [`Limits::max_array_length`](crate::Limits::max_array_length)'s default.
pub const DEFAULT_MAX_ARRAY_LENGTH: usize = 10_000_000;

#[derive(Clone, Copy, PartialEq)]
pub enum Hint {
    Default,
    Number,
    String,
}

impl Hint {
    /// The hint a `Symbol.toPrimitive` method gets.
    pub fn name(self) -> &'static str {
        match self {
            Hint::Default => "default",
            Hint::Number => "number",
            Hint::String => "string",
        }
    }
}

impl Vm {
    // ---------- property reads ----------

    /// A member read through a static key (`ob.k`): a host-items object's missing key is the host's, with
    /// `computed` false.
    #[inline]
    pub fn get(&mut self, v: &Value, key: Atom) -> Res {
        self.get_computed(v, key, false)
    }

    /// A member read; `computed` says its key came from a bracket expression (`ob['k']`, `ob[expr]`, `ob[0]`)
    /// rather than a static name, and is what a host-items object's `get` hook is told.
    #[inline(never)]
    pub(crate) fn get_computed(&mut self, v: &Value, key: Atom, computed: bool) -> Res {
        match v {
            #[cfg(feature = "labels")]
            Value::Lbl(_) => self.get_labeled(v, key, computed),
            Value::Obj(id) => {
                if key == self.names.stack {
                    let v = self.get_stack(*id);
                    if matches!(v, Value::Undef)
                        && let Kind::HostItems(hooks) = &self.heap[*id as usize].kind
                    {
                        let get = hooks[0];
                        return self.host_item_get(*id, get, key, computed);
                    }
                    return Ok(v);
                }
                let v = self.get_obj(*id, key);
                if let Value::Uninit = v {
                    return crate::builtins::accessor_read(self, *id, key);
                }
                if matches!(v, Value::Undef) {
                    match &self.heap[*id as usize].kind {
                        Kind::HostItems(hooks) => {
                            let get = hooks[0];
                            return self.host_item_get(*id, get, key, computed);
                        }
                        Kind::Promise(_) if !self.has_key(*id, key) => {
                            return Err(self.unawaited());
                        }
                        _ => {}
                    }
                }
                Ok(v)
            }
            Value::Str(s) => {
                let s = *s;
                if key == self.names.length {
                    return Ok(Value::Num(self.atoms.sref(s).len16() as f64));
                }
                if let Some(i) = self.atoms.index(key) {
                    return Ok(match self.atoms.sref(s).code_unit(i as usize) {
                        Some(c) => self.char_str(c),
                        None => Value::Undef,
                    });
                }
                let p = self.realm.string_proto;
                Ok(self.get_obj(p, key))
            }
            Value::Num(_) => {
                let p = self.realm.number_proto;
                Ok(self.get_obj(p, key))
            }
            Value::Bool(_) => {
                let p = self.realm.boolean_proto;
                Ok(self.get_obj(p, key))
            }
            Value::Big(_) => {
                let p = self.bigint_proto();
                Ok(self.get_obj(p, key))
            }
            Value::Sym(s) => {
                let s = *s;
                let p = self.realm.symbol_proto;
                match self.get_obj(p, key) {
                    // A built-in accessor of `Symbol.prototype` (`description`) serves the symbol.
                    Value::Uninit => match self.companion_value(Value::Sym(s), key) {
                        Value::Uninit => crate::builtins::accessor_read(self, p, key),
                        v => Ok(v),
                    },
                    v => Ok(v),
                }
            }
            Value::Token(_) => {
                let p = self.realm.object_proto;
                if let Some(pair) = self.primitive_accessor(v, key) {
                    let r = self.accessor_read(pair, *v, key);
                    if let Value::Uninit = r {
                        return crate::builtins::accessor_read(self, p, key);
                    }
                    return Ok(r);
                }
                Ok(self.get_obj(p, key))
            }
            Value::Undef | Value::Null | Value::Uninit => {
                let k = self.key_text(key);
                let t = if let Value::Null = v {
                    "null"
                } else {
                    "undefined"
                };
                Err(self.nullish_read(t, &k))
            }
        }
    }

    /// A member read through a labeled value: the member of its value, with its labels. A program getter it meets is
    /// called with the labeled value as `this`, so what it reads from it carries them too.
    #[cfg(feature = "labels")]
    #[cold]
    #[inline(never)]
    fn get_labeled(&mut self, v: &Value, key: Atom, computed: bool) -> Res {
        let (inner, set) = self.unlabel(v);
        let r = self.get_computed(&inner, key, computed)?;
        if self.getter_hit.is_some() {
            return Ok(r);
        }
        // A string's own member, its length or a character, is made of its text (`Runtime::derivations`).
        if let Value::Str(_) = inner
            && self.string_own(key)
        {
            let k = self.atom_val(key);
            return self.derived("get", &[*v, k], r, set);
        }
        Ok(self.relabel(r, set))
    }

    /// A destructuring pattern's read: a member read, except that a promise's missing key reads as undefined
    /// instead of reporting a missing await, as the reference's `destructuredProperty` does.
    pub fn get_destructured(&mut self, v: &Value, key: Atom) -> Res {
        if let Value::Obj(id) = v
            && self.is_promise(*id)
        {
            let r = self.get_obj(*id, key);
            if let Value::Uninit = r {
                return crate::builtins::accessor_read(self, *id, key);
            }
            return Ok(r);
        }
        self.get(v, key)
    }

    /// [`Vm::get_destructured`] with a key value `ToKey` made.
    pub fn get_elem_destructured(&mut self, v: &Value, k: &Value) -> Res {
        if let Value::Obj(id) = v
            && self.is_promise(*id)
        {
            let a = self.key_of(k)?;
            return self.get_destructured(v, a);
        }
        self.get_elem(v, k)
    }

    pub fn key_text(&self, key: Atom) -> String {
        if key <= SYM_LAST {
            return symbol_text(key).to_owned();
        }
        self.atoms.text(key).to_owned()
    }

    /// A key's text in a message about a nullish base, made without calling the program, as the reference's
    /// `coerceToString` does.
    fn key_message(&mut self, k: &Value) -> String {
        match k {
            Value::Obj(_) => crate::builtins::builtin_string(self, k).unwrap_or_default(),
            k => self.quiet_string(k),
        }
    }

    /// [[Get]] of an error's `stack`, which its first read formats (see `stack.rs`).
    #[cold]
    #[inline(never)]
    pub(crate) fn get_stack(&mut self, id: Id) -> Value {
        let key = self.names.stack;
        let mut cur = Some(id);
        while let Some(c) = cur {
            if let Some(p) = self.heap[c as usize].props.prop(key, &self.shapes) {
                if p.flags & PENDING_STACK != 0 {
                    return self.fix_stack(c, key);
                }
                break;
            }
            cur = self.heap[c as usize].proto();
        }
        self.get_obj(id, key)
    }

    #[inline(never)]
    pub fn get_obj(&mut self, id: Id, key: Atom) -> Value {
        let mut cur = id;
        loop {
            let o = &self.heap[cur as usize];
            match &o.kind {
                Kind::Array(items) => {
                    if let Some(i) = self.atoms.index(key) {
                        // A hole or an index past the end may still be inherited.
                        if let Some(&s) = items.get(i as usize)
                            && !s.is_uninit()
                        {
                            return s.get();
                        }
                    } else if key == self.names.length && o.flags & SPARSE == 0 {
                        return Value::Num(items.len() as f64);
                    }
                }
                Kind::Arguments(items) => {
                    // An arguments object is ordinary: an index past its arguments is a plain property, and its
                    // `length` is a hidden one.
                    if let Some(i) = self.atoms.index(key)
                        && let Some(&s) = items.get(i as usize)
                        && !s.is_uninit()
                    {
                        return s.get();
                    }
                }
                Kind::Closure(c) if o.props.find(key, &self.shapes).is_none() => {
                    if key == self.names.name && o.flags & NAME_DELETED == 0 {
                        return Value::Str(self.atoms.atom_str(c.proto.name));
                    }
                    if key == self.names.length && o.flags & LENGTH_DELETED == 0 {
                        return Value::Num(c.proto.meta.length as f64);
                    }
                }
                Kind::Native { name, length, .. } if o.props.find(key, &self.shapes).is_none() => {
                    if key == self.names.name && o.flags & NAME_DELETED == 0 {
                        return Value::Str(self.atoms.atom_str(*name));
                    }
                    if key == self.names.length && o.flags & LENGTH_DELETED == 0 {
                        return Value::Num(*length as f64);
                    }
                }
                Kind::Map(m) if cur == id && key == self.names.size => {
                    return Value::Num(m.live as f64);
                }
                Kind::Set(s) if cur == id && key == self.names.size => {
                    return Value::Num(s.live as f64);
                }
                Kind::Namespace(_) if cur == id => {
                    // `then` is a path like any other; a namespace is never a thenable (`resolve_promise`).
                    if key <= SYM_LAST {
                        return Value::Undef;
                    }
                    return self.ns_ref(NsPath {
                        parent: id,
                        name: key,
                    });
                }
                // A Map's or Set's only own accessor is `size`, above.
                Kind::Map(_) | Kind::Set(_) => {}
                k if cur == id && exotic::is_exotic(k) => {
                    if let Some(v) = exotic::get(self, id, key) {
                        return v;
                    }
                }
                _ => {}
            }
            let o = &self.heap[cur as usize];
            if let Some(p) = o.props.prop(key, &self.shapes) {
                if p.flags & ACCESSOR == 0 {
                    return p.value();
                }
                let pair = p.value();
                return self.accessor_read(pair, Value::Obj(id), key);
            }
            match o.proto() {
                Some(p) => cur = p,
                None => return Value::Undef,
            }
        }
    }

    /// A host-items object's key that neither it nor its prototypes have: the host's read (`Kind::HostItems`). A
    /// symbol is never the host's. The hook's second argument is `computed`: whether the key came from a bracket
    /// expression.
    #[cold]
    #[inline(never)]
    fn host_item_get(&mut self, id: Id, get: Value, key: Atom, computed: bool) -> Res {
        if key <= SYM_LAST || self.has_key(id, key) || !self.is_callable(&get) {
            return Ok(Value::Undef);
        }
        let k = Value::Str(self.atoms.atom_str(key));
        let outer = self.op_access;
        self.op_access = false;
        let r = self.call(&get, Value::Obj(id), &[k, Value::Bool(computed)]);
        self.op_access = outer;
        r
    }

    /// A host-items object's write of a key that neither it nor its prototypes have, when the host takes writes;
    /// `None` for an ordinary write.
    #[cold]
    #[inline(never)]
    fn host_item_set(
        &mut self,
        id: Id,
        set: Value,
        key: Atom,
        val: Value,
        computed: bool,
    ) -> Option<Result<(), Value>> {
        if key <= SYM_LAST || !self.is_callable(&set) || self.has_key(id, key) {
            return None;
        }
        let k = Value::Str(self.atoms.atom_str(key));
        let outer = self.op_access;
        self.op_access = false;
        let r = self
            .call(&set, Value::Obj(id), &[k, val, Value::Bool(computed)])
            .map(drop);
        self.op_access = outer;
        Some(r)
    }

    /// A host-items object's delete of a key that neither it nor its prototypes have: the host's `delete` is
    /// called with the object as `this`, the key's text and `computed`. `false` when there is no hook.
    #[cold]
    #[inline(never)]
    fn host_item_delete(
        &mut self,
        id: Id,
        del: Value,
        key: Atom,
        computed: bool,
    ) -> Result<bool, Value> {
        if !self.is_callable(&del) {
            return Ok(false);
        }
        let k = Value::Str(self.atoms.atom_str(key));
        let outer = self.op_access;
        self.op_access = false;
        let r = self.call(&del, Value::Obj(id), &[k, Value::Bool(computed)]);
        self.op_access = outer;
        let ret = r?;
        // What `delete` gives can't carry the labels of the hook's answer: one that has them fails.
        #[cfg(feature = "labels")]
        if ret.is_lbl() {
            return Err(self.label_unsupported("A host-items object's delete"));
        }
        Ok(self.truthy(&ret))
    }

    /// The accessor property `key` a primitive's wrapper prototype chain has first, if any.
    pub(crate) fn primitive_accessor(&self, v: &Value, key: Atom) -> Option<Value> {
        let proto = match v {
            Value::Str(_) => self.realm.string_proto,
            Value::Num(_) => self.realm.number_proto,
            Value::Bool(_) => self.realm.boolean_proto,
            // Before its group is made, `BigInt.prototype` would have no accessors of its own.
            Value::Big(_) if self.realm.std.loaded & crate::builtins::LAZY_BIGINT == 0 => {
                self.realm.object_proto
            }
            Value::Big(_) => self.realm.std.bigint,
            Value::Sym(_) => self.realm.symbol_proto,
            Value::Token(_) => self.realm.object_proto,
            _ => return None,
        };
        if !self.accessors_on_chain(proto) {
            return None;
        }
        let mut cur = Some(proto);
        while let Some(c) = cur {
            if self.has_own(c, key) {
                return self.heap[c as usize]
                    .props
                    .prop(key, &self.shapes)
                    .filter(|p| p.flags & ACCESSOR != 0)
                    .map(|p| p.value());
            }
            cur = self.heap[c as usize].proto();
        }
        None
    }

    /// The accessor property `key` on the chain above `id`, when the first property found there is one.
    pub(crate) fn inherited_accessor(&self, id: Id, key: Atom) -> Option<Value> {
        let proto = self.heap[id as usize].proto()?;
        if !self.accessors_on_chain(proto) {
            return None;
        }
        let mut cur = Some(proto);
        while let Some(c) = cur {
            if self.has_own(c, key) {
                return self.heap[c as usize]
                    .props
                    .prop(key, &self.shapes)
                    .filter(|p| p.flags & ACCESSOR != 0)
                    .map(|p| p.value());
            }
            cur = self.heap[c as usize].proto();
        }
        None
    }

    /// A write that reached an accessor property on `receiver`'s chain: its setter takes it. A program setter is not
    /// called here: an instruction calls it (`setter_hit`); a built-in cannot (`Reads::fault`).
    pub(crate) fn accessor_write(
        &mut self,
        pair: Value,
        receiver: Value,
        key: Atom,
        val: Value,
    ) -> Result<(), Value> {
        let s = self.pair(pair).set;
        if let Value::Undef = s {
            let k = self.key_text(key);
            let d = crate::builtins::describe_value(self, &receiver);
            return Err(self.type_error(&format!(
                "Cannot set property '{k}' of {d} which has only a getter."
            )));
        }
        if self.is_restricted(&s) {
            return crate::builtins::object::restricted(self, receiver, &[], 0).map(|_| ());
        }
        if self.is_companion(&s) {
            let id = s.as_obj().unwrap_or(0);
            crate::accessors::companion_set(self, receiver, &[val], id)?;
            return Ok(());
        }
        if self.op_access {
            self.setter_hit = Some(s);
        } else if self.reads.fault.is_none() {
            self.reads.fault = Some(key);
        }
        Ok(())
    }

    /// An array's element that is a hole or past its end, which its prototypes may still have.
    #[cold]
    pub(crate) fn missing_elem(&mut self, id: Id, i: usize) -> Value {
        self.inherited_elem(id, i).unwrap_or_default()
    }

    /// A sparse array's own element `i` past its dense items, which it keeps as a property.
    #[cold]
    pub(crate) fn own_far_elem(&mut self, id: Id, i: usize) -> Option<Value> {
        if self.heap[id as usize].flags & SPARSE == 0 {
            return None;
        }
        let key = self.atoms.lookup(&i.to_string())?;
        self.heap[id as usize].props.get(key, &self.shapes)
    }

    /// Element `i` of `id`'s prototypes, if one has it. An index never used as a key can still sit in an array
    /// prototype's items (`Array.prototype[0] = x`), which store it without interning it.
    #[cold]
    pub(crate) fn inherited_elem(&mut self, id: Id, i: usize) -> Option<Value> {
        if self.heap[id as usize].flags & SPARSE != 0
            && let Some(key) = self.atoms.lookup(&i.to_string())
            && let Some(v) = self.heap[id as usize].props.get(key, &self.shapes)
        {
            return Some(v);
        }
        let proto = self.heap[id as usize].proto()?;
        if let Some(key) = self.atoms.lookup(&i.to_string()) {
            return self.has_key(proto, key).then(|| self.get_obj(proto, key));
        }
        let mut cur = Some(proto);
        while let Some(p) = cur {
            let o = &self.heap[p as usize];
            if let Kind::Array(items) = &o.kind
                && let Some(&s) = items.get(i)
                && !s.is_uninit()
            {
                return Some(s.get());
            }
            cur = o.proto();
        }
        None
    }

    #[inline(never)]
    pub fn get_elem(&mut self, v: &Value, k: &Value) -> Res {
        match (v, k) {
            (Value::Obj(id), Value::Num(n)) => {
                match &self.heap[*id as usize].kind {
                    Kind::Array(items) => {
                        let i = *n as usize;
                        // 2^32 - 1 and above are not array indexes but plain keys.
                        if i as f64 == *n && i < u32::MAX as usize {
                            return Ok(match items.get(i) {
                                Some(&s) if !s.is_uninit() => s.get(),
                                _ => self.missing_elem(*id, i),
                            });
                        }
                    }
                    // A typed array's element, read in place; out of range is undefined.
                    Kind::Bytes(b) if b.elem.has_elements() && !b.elem.is_big() => {
                        let i = *n as usize;
                        if i as f64 == *n {
                            return Ok(b.num(self, i).map_or(Value::Undef, Value::Num));
                        }
                    }
                    _ => {}
                }
                if self.is_namespace(*id) {
                    return Err(self.namespace_key_error(*id));
                }
            }
            (Value::Obj(id), Value::Sym(_)) if self.is_namespace(*id) => {
                return Err(self.namespace_key_error(*id));
            }
            (Value::Str(s), Value::Num(n)) => {
                let i = *n as usize;
                if i as f64 == *n {
                    return Ok(match self.atoms.sref(*s).code_unit(i) {
                        Some(c) => self.char_str(c),
                        None => Value::Undef,
                    });
                }
            }
            (Value::Undef | Value::Null, _) => {
                let k = self.key_message(k);
                let t = if let Value::Null = v {
                    "null"
                } else {
                    "undefined"
                };
                return Err(self.nullish_read(t, &k));
            }
            #[cfg(feature = "labels")]
            (Value::Lbl(_), _) | (_, Value::Lbl(_)) => return self.get_elem_labeled(v, k),
            _ => {}
        }
        let a = self.key_of(k)?;
        self.get_computed(v, a, true)
    }

    #[inline(never)]
    pub fn key_of(&mut self, k: &Value) -> Result<Atom, Value> {
        Ok(match k {
            #[cfg(feature = "labels")]
            Value::Lbl(_) => {
                let inner = self.key_through(k)?;
                return self.key_of(&inner);
            }
            Value::Str(s) => self.atoms.intern_id(*s),
            Value::Num(n) => {
                let s = num_to_string(*n);
                self.atoms.intern(&s)
            }
            Value::Sym(s) => *s,
            Value::Big(id) => {
                let s = self.big_text(*id);
                self.atoms.intern(&s)
            }
            Value::Obj(_) => {
                // A member's key that fails to convert fails at the key.
                let p = self
                    .primitive_of(k, Hint::String)
                    .map_err(|e| self.at_site(e, Site::Key))?;
                // A namespace or a promise stays as it is; its key is its text.
                if let Value::Obj(_) = p {
                    let s = self.string_of(&p)?;
                    return Ok(self.atoms.intern_id(s));
                }
                return self.key_of(&p);
            }
            Value::Token(_) => self.atoms.intern_static("[object Object]"),
            Value::Bool(b) => self.atoms.intern(if *b { "true" } else { "false" }),
            Value::Null => self.atoms.intern_static("null"),
            Value::Undef | Value::Uninit => self.atoms.intern_static("undefined"),
        })
    }

    // ---------- data guards ----------

    /// Whether `id` is a namespace reference, which the reference keeps outside its objects (`HostNamespace`).
    #[inline]
    pub(crate) fn is_namespace(&self, id: Id) -> bool {
        matches!(self.heap[id as usize].kind, Kind::Namespace(_))
    }

    #[inline]
    pub(crate) fn is_promise(&self, id: Id) -> bool {
        matches!(self.heap[id as usize].kind, Kind::Promise(_))
    }

    /// Whether `v` is an object the reference converts (`instanceof Obj`): not a primitive and not a namespace.
    #[inline]
    pub(crate) fn is_convertible_obj(&self, v: &Value) -> bool {
        matches!(v, Value::Obj(id) if !self.is_namespace(*id))
    }

    /// The reference's `isOpaque`: a function, a promise, a generator, an iterator or a namespace path. It is not
    /// data: ToPrimitive keeps it as it is, without consulting its methods, and operators reject it.
    pub fn is_opaque_operand(&self, v: &Value) -> bool {
        matches!(v, Value::Obj(id) if {
            let o = &self.heap[*id as usize];
            o.is_callable() || crate::cross::opaque(&o.kind)
        })
    }

    /// The text an opaque value converts to without consulting its methods: `[object <tag>]`, by the reference's
    /// class tags (every function is a `Function`, a helper's iterator an `Iterator`).
    fn opaque_text(&self, id: Id) -> &'static str {
        match &self.heap[id as usize].kind {
            Kind::Namespace(_) => "[object Object]",
            Kind::Promise(_) => "[object Promise]",
            // An iterator helper, and `Iterator.from`'s wrapper, are generators in the reference.
            Kind::Generator(_) | Kind::AsyncGenerator(_) | Kind::IterHelper(_) => {
                "[object Generator]"
            }
            Kind::AsyncFromSync { .. } => "[object AsyncFromSyncIterator]",
            _ if self.heap[id as usize].is_callable() => "[object Function]",
            _ => match crate::builtins::object::tag_of(self, &Value::Obj(id)) {
                "Array Iterator" => "[object Array Iterator]",
                "Map Iterator" => "[object Map Iterator]",
                "Set Iterator" => "[object Set Iterator]",
                "String Iterator" => "[object String Iterator]",
                "URLSearchParams Iterator" => "[object URLSearchParams Iterator]",
                "Headers Iterator" => "[object Headers Iterator]",
                _ => "[object Iterator]",
            },
        }
    }

    pub fn data_operand(&mut self, v: &Value, msg: &str) -> Result<(), Value> {
        if self.is_opaque_operand(v) {
            return Err(self.invalid_data(msg));
        }
        Ok(())
    }

    #[inline]
    pub fn data_operands(&mut self, a: &Value, b: &Value) -> Result<(), Value> {
        if self.is_opaque_operand(a) || self.is_opaque_operand(b) {
            return Err(self.invalid_data("Binary operators require data values."));
        }
        Ok(())
    }

    /// `==` compares objects by identity and nullish values without coercion, so only a mixed comparison of an
    /// opaque value with data is rejected.
    pub fn loose_eq_operands(&mut self, a: &Value, b: &Value) -> Result<(), Value> {
        match (a, b) {
            (Value::Obj(_), Value::Obj(_)) => Ok(()),
            (x, y) if x.is_nullish() || y.is_nullish() => Ok(()),
            _ => self.data_operands(a, b),
        }
    }

    // ---------- property writes ----------

    #[cold]
    #[inline(never)]
    fn circular_error(&mut self, label: &str) -> Value {
        let msg = format!("{label} contains a circular value.");
        let p = self.realm.type_error_proto;
        self.failure(p, &msg, crate::DiagnosticKind::InvalidDataValue)
    }

    fn reaches_container(&self, container: Id, start: Id) -> bool {
        const INLINE: usize = 8;
        if !matches!(
            self.heap[start as usize].kind,
            Kind::Array(_)
                | Kind::Arguments(_)
                | Kind::Ordinary
                | Kind::HostItems(_)
                | Kind::Error(_)
        ) {
            return false;
        }
        let mut pending = [0u32; INLINE];
        let mut p_len = 1usize;
        pending[0] = start;
        let mut seen = [0u32; INLINE];
        let mut s_len = 0usize;
        while p_len > 0 {
            p_len -= 1;
            let id = pending[p_len];
            if id == container {
                return true;
            }
            if seen[..s_len].contains(&id) {
                continue;
            }
            if s_len == INLINE {
                return self.reaches_container_slow(container, id, &pending[..p_len], &seen);
            }
            seen[s_len] = id;
            s_len += 1;
            let o = &self.heap[id as usize];
            let mut spill = false;
            if let Kind::Array(items) | Kind::Arguments(items) = &o.kind {
                for &s in items {
                    #[cfg(feature = "labels")]
                    let child = if s.is_lbl() {
                        self.see_through(s.get()).as_obj()
                    } else {
                        s.obj()
                    };
                    #[cfg(not(feature = "labels"))]
                    let child = s.obj();
                    if let Some(child) = child {
                        if child == container {
                            return true;
                        }
                        if p_len == INLINE {
                            spill = true;
                            break;
                        }
                        pending[p_len] = child;
                        p_len += 1;
                    }
                }
            } else if !matches!(o.kind, Kind::Ordinary | Kind::HostItems(_) | Kind::Error(_)) {
                continue;
            }
            if !spill {
                for p in o.props.iter(&self.shapes) {
                    #[cfg(feature = "labels")]
                    let pv = self.see_through(p.value());
                    #[cfg(not(feature = "labels"))]
                    let pv = p.value();
                    if p.flags & ACCESSOR == 0
                        && let Value::Obj(child) = pv
                    {
                        if child == container {
                            return true;
                        }
                        if p_len == INLINE {
                            spill = true;
                            break;
                        }
                        pending[p_len] = child;
                        p_len += 1;
                    }
                }
            }
            if spill {
                s_len -= 1;
                return self.reaches_container_slow(
                    container,
                    id,
                    &pending[..p_len],
                    &seen[..s_len],
                );
            }
        }
        false
    }

    #[cold]
    #[inline(never)]
    fn reaches_container_slow(
        &self,
        container: Id,
        current: Id,
        rest_pending: &[Id],
        prior_seen: &[Id],
    ) -> bool {
        let mut pending = Vec::with_capacity(rest_pending.len() + 16);
        pending.extend_from_slice(rest_pending);
        pending.push(current);
        let mut seen: rustc_hash::FxHashSet<Id> = prior_seen.iter().copied().collect();
        while let Some(id) = pending.pop() {
            if id == container {
                return true;
            }
            if !seen.insert(id) {
                continue;
            }
            let o = &self.heap[id as usize];
            #[cfg(feature = "labels")]
            let obj = |v: Value| self.see_through(v).as_obj();
            #[cfg(not(feature = "labels"))]
            let obj = |v: Value| v.as_obj();
            if let Kind::Array(items) | Kind::Arguments(items) = &o.kind {
                pending.extend(items.iter().filter_map(|&s| {
                    #[cfg(feature = "labels")]
                    if s.is_lbl() {
                        return self.see_through(s.get()).as_obj();
                    }
                    s.obj()
                }));
            } else if !matches!(o.kind, Kind::Ordinary | Kind::HostItems(_) | Kind::Error(_)) {
                continue;
            }
            pending.extend(
                o.props
                    .iter(&self.shapes)
                    .filter(|p| p.flags & ACCESSOR == 0)
                    .filter_map(|p| obj(p.value())),
            );
        }
        false
    }

    /// Rejects storing `value` into `container` when `container` is reachable from it through data objects, as
    /// the reference does, so a value never refers to itself. Opaque values (functions, promises, collections) end
    /// the walk but still match. An object nothing stored in an array or as a data property (`Obj::contained`) is
    /// reachable only from itself, so the walk is skipped for it: every such store marks what it stores
    /// (`Heap::mark_contained`).
    #[inline(never)]
    pub fn reject_circular(
        &mut self,
        container: Id,
        value: &Value,
        label: &str,
    ) -> Result<(), Value> {
        // A labeled value refers to what its value does.
        #[cfg(feature = "labels")]
        let value = &self.see_through(*value);
        let Value::Obj(start) = value else {
            return Ok(());
        };
        if *start == container {
            return Err(self.circular_error(label));
        }
        if !self.heap.is_contained(container) {
            #[cfg(debug_assertions)]
            debug_assert!(
                !self.reaches_container(container, *start),
                "uncontained object {container} reached from {start}"
            );
            return Ok(());
        }
        if self.reaches_container(container, *start) {
            return Err(self.circular_error(label));
        }
        Ok(())
    }

    /// The circularity check of a member assignment `o[k] = v`.
    #[inline]
    pub fn check_assignment(&mut self, o: &Value, v: &Value) -> Result<(), Value> {
        // A write through a labeled object reaches its value (`label_vm.rs`).
        #[cfg(feature = "labels")]
        let o = &self.see_through(*o);
        if let Value::Obj(c) = o
            && v.may_hold_obj()
        {
            let label = if matches!(self.heap[*c as usize].kind, Kind::Array(_)) {
                "Array assignment result"
            } else {
                "Object assignment result"
            };
            return self.reject_circular(*c, v, label);
        }
        Ok(())
    }

    /// `check_assignment` for a write of `key`: a write an accessor takes makes no cycle, as in the reference's
    /// `assignToReference`.
    pub fn check_assignment_at(&mut self, o: &Value, key: Atom, v: &Value) -> Result<(), Value> {
        let r = self.check_assignment(o, v);
        #[cfg(feature = "labels")]
        let o = &self.see_through(*o);
        if r.is_err()
            && let Value::Obj(id) = o
            && (self.accessor_on_chain(*id, key).is_some()
                || (key > SYM_LAST
                    && matches!(&self.heap[*id as usize].kind, Kind::HostItems(hooks) if self.is_callable(&hooks[1]))
                    && !self.has_key(*id, key)))
        {
            return Ok(());
        }
        r
    }

    /// A member write through a static key (`ob.k = v`), with `computed` false.
    #[inline]
    pub fn set(&mut self, v: &Value, key: Atom, val: Value) -> Result<(), Value> {
        self.set_computed(v, key, val, false)
    }

    /// A member write; `computed` says its key came from a bracket expression and is what a host-items object's
    /// `set` hook is told.
    #[inline(never)]
    pub(crate) fn set_computed(
        &mut self,
        v: &Value,
        key: Atom,
        val: Value,
        computed: bool,
    ) -> Result<(), Value> {
        match v {
            Value::Obj(id) => self.set_obj_computed(*id, key, val, computed),
            // A write through a labeled object reaches the object: what reads it through the labeled value gets its
            // labels.
            #[cfg(feature = "labels")]
            Value::Lbl(_) => {
                let inner = self.unlabel(v).0;
                self.set_computed(&inner, key, val, computed)
            }
            // The reference resolves the base as a read does, so a nullish one fails as a read.
            Value::Undef | Value::Null | Value::Uninit => {
                let k = self.key_text(key);
                let t = if let Value::Null = v {
                    "null"
                } else {
                    "undefined"
                };
                Err(self.nullish_read(t, &k))
            }
            // A string's length and indexes are its own values, not fields.
            Value::Str(_) if key == self.names.length || self.atoms.index(key).is_some() => {
                Err(self.type_error("Only data fields may be assigned."))
            }
            // Only an inherited setter can take a primitive's or token's write, with it as `this`.
            Value::Str(_)
            | Value::Num(_)
            | Value::Bool(_)
            | Value::Big(_)
            | Value::Sym(_)
            | Value::Token(_)
                if self.primitive_accessor(v, key).is_some() =>
            {
                let pair = self.primitive_accessor(v, key).unwrap_or_default();
                self.accessor_write(pair, *v, key, val)
            }
            Value::Token(_) => Err(self.not_extensible(key)),
            _ => {
                let k = self.key_text(key);
                let t = self.type_of(v);
                let s = match v {
                    Value::Sym(s) => symbol_text(*s).to_owned(),
                    v => {
                        let s = self.string_of(v)?;
                        self.text(s).to_owned()
                    }
                };
                Err(self.type_error(&format!("Cannot create property '{k}' on {t} '{s}'.")))
            }
        }
    }

    /// Whether a member write through `v` needs [`Vm::check_writable`]: it is not a plain object.
    #[inline]
    pub(crate) fn write_checked(&self, v: &Value) -> bool {
        !matches!(v, Value::Obj(id) if !self.is_namespace(*id) && !self.is_promise(*id))
    }

    /// The reference's check of the member an assignment or update writes through before it reads or writes it
    /// (`writableReference`, then `readReference`): only a data field of an object, of a promise one it has.
    #[cold]
    #[inline(never)]
    pub(crate) fn check_writable(&mut self, v: &Value, key: Atom) -> Result<(), Value> {
        match v {
            Value::Obj(id) if self.is_namespace(*id) => {
                if key <= SYM_LAST {
                    return Err(self.namespace_key_error(*id));
                }
                Err(self.type_error("Only data fields may be assigned."))
            }
            Value::Obj(id) if self.is_promise(*id) && !self.has_key(*id, key) => {
                Err(self.unawaited())
            }
            Value::Obj(_) => Ok(()),
            Value::Token(_) if self.primitive_accessor(v, key).is_some() => Ok(()),
            Value::Undef | Value::Null | Value::Uninit => {
                let k = self.key_text(key);
                let t = if let Value::Null = v {
                    "null"
                } else {
                    "undefined"
                };
                Err(self.nullish_read(t, &k))
            }
            #[cfg(feature = "labels")]
            Value::Lbl(_) => {
                let inner = self.unlabel(v).0;
                self.check_writable(&inner, key)
            }
            // A primitive has no field to write: the write fails as it would.
            v => self.set(v, key, Value::Undef),
        }
    }

    /// A computed member's key as a write target: `[o, k]` -> the key, after the base is checked as read (a nullish
    /// one fails before the key converts) and then as written, as the reference's `emitWritableKey` checks it.
    pub(crate) fn write_key(&mut self, o: &Value, k: &Value) -> Res {
        if o.is_nullish() {
            let k = self.key_message(k);
            let t = if let Value::Null = o {
                "null"
            } else {
                "undefined"
            };
            return Err(self.nullish_read(t, &k));
        }
        // A number stays a number, as the reference's `TO_KEY` keeps it: a namespace path refuses it.
        let key = match k {
            Value::Num(_) | Value::Str(_) | Value::Sym(_) => *k,
            k => {
                let a = self.key_of(k)?;
                if a <= SYM_LAST {
                    Value::Sym(a)
                } else {
                    self.atom_val(a)
                }
            }
        };
        if self.write_checked(o) {
            if let (Value::Num(_), Value::Obj(id)) = (&key, o)
                && self.is_namespace(*id)
            {
                return Err(self.namespace_key_error(*id));
            }
            let a = self.key_of(&key)?;
            self.check_writable(o, a)?;
        }
        Ok(key)
    }

    /// A member write on an object by a static key, with `computed` false.
    #[inline]
    pub fn set_obj(&mut self, id: Id, key: Atom, val: Value) -> Result<(), Value> {
        self.set_obj_computed(id, key, val, false)
    }

    /// A member write on an object; `computed` says its key came from a bracket expression and is what a
    /// host-items object's `set` hook is told.
    #[inline(never)]
    pub(crate) fn set_obj_computed(
        &mut self,
        id: Id,
        key: Atom,
        val: Value,
        computed: bool,
    ) -> Result<(), Value> {
        match &self.heap[id as usize].kind {
            Kind::Promise(_) if !self.has_key(id, key) => return Err(self.unawaited()),
            Kind::HostItems(hooks) => {
                let set = hooks[1];
                if let Some(r) = self.host_item_set(id, set, key, val, computed) {
                    return r;
                }
            }
            _ => {}
        }
        self.heap.mark_contained(val);
        let flags = self.heap[id as usize].flags;
        let length = self.names.length;
        let index = self.atoms.index(key);
        let is_name_or_length = key == length || key == self.names.name;
        match &mut self.heap[id as usize].kind {
            Kind::Array(items) => {
                if let Some(i) = index {
                    let i = i as usize;
                    if flags & FROZEN != 0 {
                        return Err(self.read_only(key));
                    }
                    if i < items.len() && !items[i].is_uninit() {
                        items[i] = Slot::pack(val);
                        return Ok(());
                    }
                    // A hole or a new element looks at the prototypes first, which may hold a program setter there.
                    if let Some(pair) = self.inherited_accessor(id, key) {
                        return self.accessor_write(pair, Value::Obj(id), key, val);
                    }
                    let Kind::Array(items) = &mut self.heap[id as usize].kind else {
                        return Ok(());
                    };
                    if flags & NON_EXTENSIBLE != 0 {
                        return Err(self.not_extensible(key));
                    }
                    if i < items.len() {
                        items[i] = Slot::pack(val);
                        return Ok(());
                    }
                    if flags & SPARSE != 0 || i >= self.gc.max_array_len as usize {
                        self.sparse_set(id, key, i, val);
                        return Ok(());
                    }
                    if i == items.len() {
                        items.push(Slot::pack(val));
                    } else {
                        self.write_past_end(id, i, val);
                    }
                    return Ok(());
                }
                if key == length {
                    if flags & FROZEN != 0 {
                        return Err(self.read_only(key));
                    }
                    // An object converts without consulting its own methods (the reference's `coerceToNumber`).
                    let n = match val {
                        Value::Num(n) => n,
                        _ => crate::builtins::builtin_number(self, &val)?,
                    };
                    if n < 0.0 || n.fract() != 0.0 || n > self.gc.max_array_len as f64 {
                        return Err(self.range_error("Invalid array length"));
                    }
                    let new_len = n as usize;
                    if flags & SPARSE != 0 {
                        self.unsparse(id, new_len)?;
                    } else {
                        let old_len = match &self.heap[id as usize].kind {
                            Kind::Array(items) => items.len(),
                            _ => 0,
                        };
                        let grown = new_len.saturating_sub(old_len);
                        if grown > 0 {
                            if self.heap_meter.is_some()
                                && !self.heap_admit(grown as u64 * crate::heap::ELEMENT_BYTES)
                            {
                                return Err(Value::Undef);
                            }
                            if let Kind::Array(items) = &mut self.heap[id as usize].kind {
                                if items.try_reserve(grown).is_err() {
                                    self.out_of_memory();
                                    return Err(Value::Undef);
                                }
                                items.resize(new_len, Slot::UNINIT);
                            }
                            self.charge_heap(grown as u64 * crate::heap::ELEMENT_BYTES);
                        } else if let Kind::Array(items) = &mut self.heap[id as usize].kind {
                            items.truncate(new_len);
                        }
                    }
                    return Ok(());
                }
            }
            Kind::Arguments(items) => {
                if let Some(i) = index
                    && let Some(slot) = items.get_mut(i as usize)
                {
                    if flags & FROZEN != 0 {
                        return Err(self.read_only(key));
                    }
                    if slot.is_uninit() && flags & NON_EXTENSIBLE != 0 {
                        return Err(self.not_extensible(key));
                    }
                    *slot = Slot::pack(val);
                    return Ok(());
                }
            }
            Kind::Closure(_) | Kind::Native { .. } | Kind::Bound(_) if is_name_or_length => {
                return Err(self.read_only(key));
            }
            Kind::Namespace(_) => return Err(self.type_error("Only data fields may be assigned.")),
            k if exotic::is_exotic(k) => {
                if let Some(r) = exotic::set(self, id, key, val) {
                    return r;
                }
            }
            _ => {}
        }
        let o = &self.heap[id as usize];
        match o.props.find(key, &self.shapes) {
            Some(i) => {
                let p = o.props.get_at(i, &self.shapes).unwrap();
                if p.flags & ACCESSOR != 0 {
                    let pair = p.value();
                    return self.accessor_write(pair, Value::Obj(id), key, val);
                }
                // A built-in accessor on the prototype itself: as the inherited one, its getter takes no write.
                if matches!(p.value(), Value::Uninit) {
                    let text = self.atoms.text(key).to_owned();
                    if id == self.realm.std.url && text != "origin" && text != "searchParams" {
                        return Err(crate::builtins::incompatible(
                            self,
                            &format!("URL.prototype.{text}"),
                            &Value::Obj(id),
                        ));
                    }
                    return Err(self.only_getter(&Value::Obj(id), key));
                }
                if flags & FROZEN != 0 || p.flags & WRITABLE == 0 {
                    return Err(self.read_only(key));
                }
                self.guard(id, key);
                self.heap[id as usize]
                    .props
                    .set_value_clear_pending_at(i, val, &self.shapes);
            }
            None => {
                if let Some(pair) = self.inherited_accessor(id, key) {
                    return self.accessor_write(pair, Value::Obj(id), key, val);
                }
                if let Some(e) = self.builtin_accessor_write(id, key) {
                    return Err(e);
                }
                if flags & NON_EXTENSIBLE != 0 {
                    return Err(self.not_extensible(key));
                }
                self.guard(id, key);
                self.heap[id as usize]
                    .props
                    .push_new(key, val, DEFAULT_FLAGS, &mut self.shapes);
            }
        }
        Ok(())
    }

    /// Clears the array-iteration protector when a program changes `Array.prototype[Symbol.iterator]` or the built-in
    /// iterators' `next` (the reference's `guard`): from then on, for the rest of the run, arrays are iterated through
    /// the iterator protocol (see `Vm::walks`).
    #[inline]
    pub(crate) fn guard(&mut self, id: Id, key: Atom) {
        if (key == SYM_ITERATOR && id == self.realm.array_proto)
            || (key == self.names.next && id == self.realm.iter_proto)
        {
            self.arrays_walked = false;
        }
    }

    /// Whether the array `id` is iterated directly, as the reference's `Arr.iterator` decides: while the protector
    /// holds, with `Array.prototype` its prototype and no `[Symbol.iterator]` of its own.
    pub(crate) fn array_walked(&self, id: Id) -> bool {
        let o = &self.heap[id as usize];
        self.arrays_walked
            && o.proto() == Some(self.realm.array_proto)
            && (o.props.is_empty() || o.props.find(SYM_ITERATOR, &self.shapes).is_none())
    }

    /// The error for a write a built-in accessor with no setter refuses, as the reference's `failedAssignment` words it.
    pub(crate) fn only_getter(&mut self, receiver: &Value, key: Atom) -> Value {
        let k = self.key_text(key);
        let d = crate::builtins::describe_value(self, receiver);
        self.type_error(&format!(
            "Cannot set property '{k}' of {d} which has only a getter."
        ))
    }

    /// A write that reaches a built-in accessor (an `Uninit` slot) on the chain above `id` before any other property:
    /// a URL field's setter refuses a receiver of another kind, and an accessor with no setter refuses the write.
    fn builtin_accessor_write(&mut self, id: Id, key: Atom) -> Option<Value> {
        let mut cur = self.heap[id as usize].proto();
        while let Some(c) = cur {
            if let Some(p) = self.heap[c as usize].props.prop(key, &self.shapes) {
                if !matches!(p.value(), Value::Uninit) {
                    return None;
                }
                let text = self.atoms.text(key).to_owned();
                if c == self.realm.std.url && text != "origin" && text != "searchParams" {
                    return Some(crate::builtins::incompatible(
                        self,
                        &format!("URL.prototype.{text}"),
                        &Value::Obj(id),
                    ));
                }
                return Some(self.only_getter(&Value::Obj(id), key));
            }
            if self.has_own(c, key) {
                return None;
            }
            cur = self.heap[c as usize].proto();
        }
        None
    }

    fn read_only(&mut self, key: Atom) -> Value {
        let k = self.key_text(key);
        self.type_error(&format!("Cannot assign to read only property '{k}'."))
    }

    fn not_extensible(&mut self, key: Atom) -> Value {
        let k = self.key_text(key);
        self.type_error(&format!(
            "Cannot add property {k}, object is not extensible."
        ))
    }

    #[inline(never)]
    pub fn set_elem(&mut self, v: &Value, k: &Value, val: Value) -> Result<(), Value> {
        if let (Value::Obj(id), Value::Num(_) | Value::Sym(_)) = (v, k)
            && self.is_namespace(*id)
        {
            return Err(self.namespace_key_error(*id));
        }
        if let (Value::Obj(id), Value::Num(n), Value::Num(x)) = (v, k, &val)
            && let Kind::Bytes(b) = &self.heap[*id as usize].kind
            && b.elem.has_elements()
            && !b.elem.is_big()
        {
            let b = **b;
            // A typed array's element, written in place; out of range writes nothing.
            let i = *n as usize;
            if i as f64 == *n {
                b.set_num(self, i, *x);
                return Ok(());
            }
        }
        if let (Value::Obj(id), Value::Num(n)) = (v, k) {
            let o = &mut self.heap[*id as usize];
            if o.flags == 0
                && let Kind::Array(items) = &mut o.kind
            {
                let i = *n as usize;
                if i as f64 == *n && i < items.len() {
                    items[i] = Slot::pack(val);
                    self.heap.mark_contained(val);
                    return Ok(());
                }
                if i as f64 == *n && i == items.len() {
                    items.push(Slot::pack(val));
                    self.heap.mark_contained(val);
                    return Ok(());
                }
            }
        }
        // The reference resolves the base as a read does, so a nullish one fails as a read.
        if v.is_nullish() {
            let k = self.key_message(k);
            let t = if let Value::Null = v {
                "null"
            } else {
                "undefined"
            };
            return Err(self.nullish_read(t, &k));
        }
        let a = self.key_of(k)?;
        self.set_computed(v, a, val, true)
    }

    /// Writes element `i` of dense array `id` past its end, holes before it, charged to the heap meter.
    #[cold]
    #[inline(never)]
    fn write_past_end(&mut self, id: Id, i: usize, val: Value) {
        let Kind::Array(items) = &mut self.heap[id as usize].kind else {
            return;
        };
        let grown = i + 1 - items.len();
        items.resize(i, Slot::UNINIT);
        items.push(Slot::pack(val));
        self.charge_elements(grown);
    }

    /// Defines an own enumerable data property, as object literals do.
    #[inline(never)]
    pub fn define(&mut self, id: Id, key: Atom, val: Value) {
        self.heap.mark_contained(val);
        let o = &mut self.heap[id as usize];
        if matches!(o.kind, Kind::Ordinary) {
            o.props.define_field(key, val, &mut self.shapes);
            self.guard(id, key);
            return;
        }
        self.define_other(id, key, val);
    }

    /// Like `define`, when any object in `val` is already marked `contained`.
    #[inline(never)]
    pub(crate) fn define_marked(&mut self, id: Id, key: Atom, val: Value) {
        let o = &mut self.heap[id as usize];
        if matches!(o.kind, Kind::Ordinary) {
            o.props.define_field(key, val, &mut self.shapes);
            self.guard(id, key);
            return;
        }
        self.define_other(id, key, val);
    }

    #[inline(never)]
    fn define_other(&mut self, id: Id, key: Atom, val: Value) {
        let index = self.atoms.index(key);
        let o = &mut self.heap[id as usize];
        if let (Kind::Array(items), Some(i)) = (&mut o.kind, index) {
            let i = i as usize;
            if i < items.len() {
                items[i] = Slot::pack(val);
            } else if i < self.gc.max_array_len as usize && o.flags & SPARSE == 0 {
                if i == items.len() {
                    items.push(Slot::pack(val));
                } else {
                    self.write_past_end(id, i, val);
                }
            } else {
                self.sparse_set(id, key, i, val);
            }
            return;
        }
        o.props.define_field(key, val, &mut self.shapes);
        self.guard(id, key);
    }

    pub fn define_hidden(&mut self, id: Id, key: Atom, val: Value) {
        self.heap.mark_contained(val);
        self.heap[id as usize]
            .props
            .insert(key, val, HIDDEN, &mut self.shapes);
    }

    /// A member delete through a static key (`delete ob.k`), with `computed` false.
    #[inline]
    pub fn delete(&mut self, v: &Value, key: Atom) -> Result<bool, Value> {
        self.delete_computed(v, key, false)
    }

    /// A member delete; `computed` says its key came from a bracket expression and is what a host-items object's
    /// `delete` hook is told.
    #[inline(never)]
    pub(crate) fn delete_computed(
        &mut self,
        v: &Value,
        key: Atom,
        computed: bool,
    ) -> Result<bool, Value> {
        let Value::Obj(id) = v else {
            if_labels! {
                if let Value::Lbl(_) = v {
                    let inner = self.unlabel(v).0;
                    return self.delete_computed(&inner, key, computed);
                }
            }
            return self.delete_primitive(v, key);
        };
        let id = *id;
        if exotic::is_exotic(&self.heap[id as usize].kind)
            && let Some(r) = exotic::delete(self, id, key)
        {
            return r;
        }
        if let Kind::HostItems(hooks) = &self.heap[id as usize].kind
            && key > SYM_LAST
            && !self.has_key(id, key)
        {
            let del = hooks[2];
            if self.host_item_delete(id, del, key, computed)? {
                return Ok(true);
            }
            let k = self.key_text(key);
            return Err(self.type_error(&format!("Cannot delete property '{k}'.")));
        }
        let flags = self.heap[id as usize].flags;
        let index = self.atoms.index(key);
        let (name, length) = (self.names.name, self.names.length);
        let fixed = flags & (FROZEN | SEALED) != 0;
        let own_fn_key = self.own_name_or_length(flags, key);
        // Whether an own property is there that cannot be deleted; a missing one deletes fine.
        let o = &mut self.heap[id as usize];
        let refused = match &mut o.kind {
            Kind::Namespace(_) => return Err(self.invalid_data("Only data fields may be deleted.")),
            Kind::Array(_) if key == length => true,
            Kind::Array(items) | Kind::Arguments(items) if index.is_some() => {
                match items.get_mut(index.unwrap_or_default() as usize) {
                    Some(s) if s.is_uninit() => false,
                    // A sparse array's far element is a property.
                    None => fixed && o.props.find(key, &self.shapes).is_some(),
                    Some(_) if fixed => true,
                    Some(slot) => {
                        *slot = Slot::UNINIT;
                        return Ok(true);
                    }
                }
            }
            Kind::Closure(_) | Kind::Native { .. }
                if own_fn_key && o.props.find(key, &self.shapes).is_none() =>
            {
                if !fixed {
                    o.flags |= if key == name {
                        NAME_DELETED
                    } else {
                        LENGTH_DELETED
                    };
                    return Ok(true);
                }
                true
            }
            _ => o
                .props
                .prop(key, &self.shapes)
                .is_some_and(|p| fixed || p.flags & FIXED != 0),
        };
        if refused {
            let k = self.key_text(key);
            return Err(self.type_error(&format!("Cannot delete property '{k}'.")));
        }
        if self.heap[id as usize].props.remove(key, &self.shapes) {
            self.guard(id, key);
        }
        Ok(true)
    }

    /// `delete` on a primitive: it has no data field of its own to delete (the reference resolves the member on its
    /// prototype), so it fails as a delete of anything but a data field does.
    fn delete_primitive(&mut self, v: &Value, key: Atom) -> Result<bool, Value> {
        match v {
            Value::Undef | Value::Null | Value::Uninit => {
                let k = self.key_text(key);
                let t = if let Value::Null = v {
                    "null"
                } else {
                    "undefined"
                };
                Err(self.nullish_read(t, &k))
            }
            Value::Token(_) => Ok(true),
            _ => Err(self.invalid_data("Only data fields may be deleted.")),
        }
    }

    #[inline(never)]
    pub fn has_property(&mut self, o: &Value, k: &Value) -> Result<bool, Value> {
        // Membership on labeled operands: the answer is of their values, labeled by the caller (`Op::In`).
        if_labels! {
            if o.is_lbl() || k.is_lbl() {
                let (o, k) = (self.seen(*o), self.seen(*k));
                return self.has_property(&o, &k);
            }
        }
        // A small non-negative integer in an array is one of its own elements or nothing, as the reference tests it
        // on the array's items: a hole is not inherited.
        if let (Value::Obj(id), Value::Num(n)) = (o, k)
            && *n >= 0.0
            && *n == (*n as i32) as f64
            && let Kind::Array(items) = &self.heap[*id as usize].kind
        {
            let i = *n as usize;
            if items.get(i).is_some_and(|s| !s.is_uninit()) {
                return Ok(true);
            }
            return Ok(self.own_far_elem(*id, i).is_some());
        }
        // The reference's `in`: an object on the right and no opaque value on the left, else an opaque operand is
        // not data, else the right side is no object.
        if let Value::Obj(id) = o
            && !self.is_namespace(*id)
            && !self.is_opaque_operand(k)
        {
            let key = self.key_of(k)?;
            return Ok(self.has_key(*id, key));
        }
        if let Value::Token(_) = o
            && !self.is_opaque_operand(k)
        {
            let key = self.key_of(k)?;
            return Ok(self.has_key(self.realm.object_proto, key));
        }
        if self.is_opaque_operand(o) || self.is_opaque_operand(k) {
            return Err(self.invalid_data("Binary operators require data values."));
        }
        Err(self.type_error("The 'in' operator requires a data object on the right-hand side."))
    }

    pub fn has_key(&self, id: Id, key: Atom) -> bool {
        let mut cur = id;
        loop {
            let o = &self.heap[cur as usize];
            match &o.kind {
                Kind::Array(items) | Kind::Arguments(items) => {
                    if let Some(i) = self.atoms.index(key) {
                        if items.get(i as usize).is_some_and(|s| !s.is_uninit()) {
                            return true;
                        }
                    } else if key == self.names.length && matches!(o.kind, Kind::Array(_)) {
                        return true;
                    }
                }
                Kind::Closure(_) | Kind::Native { .. } if self.own_name_or_length(o.flags, key) => {
                    return true;
                }
                k if exotic::is_exotic(k) && exotic::has_own(self, cur, key) => return true,
                _ => {}
            }
            if o.props.find(key, &self.shapes).is_some() {
                return true;
            }
            match o.proto() {
                Some(p) => cur = p,
                None => return false,
            }
        }
    }

    /// Whether a function still has its own `name` or `length` slot for `key`.
    fn own_name_or_length(&self, flags: u8, key: Atom) -> bool {
        (key == self.names.name && flags & NAME_DELETED == 0)
            || (key == self.names.length && flags & LENGTH_DELETED == 0)
    }

    pub fn has_own(&self, id: Id, key: Atom) -> bool {
        let o = &self.heap[id as usize];
        match &o.kind {
            Kind::Array(items) | Kind::Arguments(items) => {
                if let Some(i) = self.atoms.index(key) {
                    // A sparse array keeps far elements as properties.
                    if items.get(i as usize).is_some_and(|s| !s.is_uninit()) {
                        return true;
                    }
                } else if key == self.names.length && matches!(o.kind, Kind::Array(_)) {
                    return true;
                }
            }
            Kind::Closure(_) | Kind::Native { .. } if self.own_name_or_length(o.flags, key) => {
                return true;
            }
            k if exotic::is_exotic(k) && exotic::has_own(self, id, key) => return true,
            _ => {}
        }
        o.props.find(key, &self.shapes).is_some()
    }

    #[inline(never)]
    pub fn instance_of(&mut self, v: &Value, c: &Value) -> Result<bool, Value> {
        if_labels! {
            if v.is_lbl() || c.is_lbl() {
                let (v, c) = (self.seen(*v), self.seen(*c));
                return self.instance_of(&v, &c);
            }
        }
        let Value::Obj(cid) = c else {
            return Err(self.type_error("The right-hand side of 'instanceof' is not callable."));
        };
        if !self.is_callable(c) || self.is_namespace(*cid) {
            return Err(self.type_error("The right-hand side of 'instanceof' is not callable."));
        }
        let pk = self.names.prototype;
        let Value::Obj(proto) = self.get_obj(*cid, pk) else {
            return Err(
                self.type_error("The right-hand side of 'instanceof' has no 'prototype' object.")
            );
        };
        // A namespace is no object, so it has no prototype chain.
        let mut cur = match v {
            Value::Obj(cur) if !self.is_namespace(*cur) => *cur,
            Value::Token(_) => {
                let mut cur = self.realm.object_proto;
                loop {
                    if cur == proto {
                        return Ok(true);
                    }
                    match self.heap[cur as usize].proto() {
                        Some(p) => cur = p,
                        None => return Ok(false),
                    }
                }
            }
            _ => return Ok(false),
        };
        while let Some(p) = self.heap[cur as usize].proto() {
            if p == proto {
                return Ok(true);
            }
            cur = p;
        }
        Ok(false)
    }

    /// An array's length; a sparse array keeps it as an own property.
    #[inline]
    pub fn array_len(&self, id: Id) -> usize {
        let o = &self.heap[id as usize];
        match &o.kind {
            Kind::Array(_) if o.flags & SPARSE != 0 => {
                match o.props.get(self.names.length, &self.shapes) {
                    Some(Value::Num(n)) => n as usize,
                    _ => 0,
                }
            }
            Kind::Array(items) => items.len(),
            _ => 0,
        }
    }

    /// Writes element `i` of an array past its items: a far element is an own property, which makes the array
    /// sparse, and the length grows to cover it.
    #[cold]
    #[inline(never)]
    fn sparse_set(&mut self, id: Id, key: Atom, i: usize, val: Value) {
        let len = self.array_len(id);
        let lk = self.names.length;
        let o = &mut self.heap[id as usize];
        o.flags |= SPARSE;
        o.props.insert(key, val, DEFAULT_FLAGS, &mut self.shapes);
        if i >= len {
            o.props
                .insert(lk, Value::Num((i + 1) as f64), 0, &mut self.shapes);
        }
    }

    /// The indexes and values of a sparse array's elements past its items, in index order.
    pub fn sparse_tail(&self, id: Id) -> Vec<(usize, Value)> {
        let o = &self.heap[id as usize];
        let mut tail: Vec<(usize, Value)> = o
            .props
            .iter(&self.shapes)
            .filter_map(|p| Some((self.atoms.index(p.key)? as usize, p.value())))
            .collect();
        tail.sort_unstable_by_key(|(i, _)| *i);
        tail
    }

    /// Makes a sparse array of length `n` (at most `self.gc.max_array_len`) dense again, dropping elements at `n` and past.
    #[cold]
    #[inline(never)]
    pub(crate) fn unsparse(&mut self, id: Id, n: usize) -> Result<(), Value> {
        let old_len = match &self.heap[id as usize].kind {
            Kind::Array(items) => items.len(),
            _ => 0,
        };
        let grown = n.saturating_sub(old_len);
        if grown > 0 {
            if self.heap_meter.is_some()
                && !self.heap_admit(grown as u64 * crate::heap::ELEMENT_BYTES)
            {
                return Err(Value::Undef);
            }
            if let Kind::Array(items) = &mut self.heap[id as usize].kind
                && items.try_reserve(grown).is_err()
            {
                self.out_of_memory();
                return Err(Value::Undef);
            }
        }
        let tail = self.sparse_tail(id);
        let lk = self.names.length;
        let o = &mut self.heap[id as usize];
        let keys: Vec<Atom> = o
            .props
            .iter(&self.shapes)
            .filter(|p| p.key == lk || self.atoms.index(p.key).is_some())
            .map(|p| p.key)
            .collect();
        for k in keys {
            o.props.remove(k, &self.shapes);
        }
        o.flags &= !SPARSE;
        if let Kind::Array(items) = &mut o.kind {
            items.resize(n, Slot::UNINIT);
            for (i, v) in tail {
                if i < n {
                    items[i] = Slot::pack(v);
                }
            }
        }
        if grown > 0 {
            self.charge_heap(grown as u64 * crate::heap::ELEMENT_BYTES);
        }
        Ok(())
    }

    /// Makes an array dense for code that walks its items, which fails when it is longer than an array may be.
    #[inline]
    pub fn densify(&mut self, id: Id) -> Result<(), Value> {
        if self.heap[id as usize].flags & SPARSE == 0 {
            return Ok(());
        }
        self.densify_sparse(id)
    }

    #[cold]
    #[inline(never)]
    fn densify_sparse(&mut self, id: Id) -> Result<(), Value> {
        let n = self.array_len(id);
        if n > self.gc.max_array_len as usize {
            return Err(self.range_error("Invalid array length."));
        }
        self.unsparse(id, n)
    }

    /// Own enumerable string keys in JavaScript order: integer keys ascending, then insertion order.
    pub fn own_keys(&mut self, id: Id) -> Vec<Atom> {
        if self.is_namespace(id) {
            return self.namespace_names(id).unwrap_or_default();
        }
        if matches!(
            self.heap[id as usize].kind,
            Kind::Ordinary | Kind::Error(_) | Kind::HostItems(_)
        ) {
            match &self.heap[id as usize].props {
                Props::Empty => return Vec::new(),
                Props::Inline1 { key, flags, .. } => {
                    return if *flags & ENUMERABLE != 0 && *key > SYM_LAST {
                        vec![*key]
                    } else {
                        Vec::new()
                    };
                }
                Props::Shaped2 { shape, .. }
                | Props::Shaped4 { shape, .. }
                | Props::Shaped8 { shape, .. }
                | Props::Shaped16 { shape, .. }
                | Props::Shaped32 { shape, .. }
                | Props::Shaped64 { shape, .. } => {
                    if shape.is_empty() {
                        return Vec::new();
                    }
                    let desc = self.shapes.get(*shape);
                    let mut out = Vec::with_capacity(desc.len());
                    let mut has_int = false;
                    for (i, &(k, ())) in desc.keys.iter().enumerate() {
                        if desc.flags_at(i) & ENUMERABLE == 0 || k <= SYM_LAST {
                            continue;
                        }
                        if self.atoms.index(k).is_some() {
                            has_int = true;
                            break;
                        }
                        out.push(k);
                    }
                    if !has_int {
                        return out;
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        match &self.heap[id as usize].kind {
            Kind::Array(items) | Kind::Arguments(items) => {
                for (i, &s) in items.iter().enumerate() {
                    if !s.is_uninit() {
                        out.push(self.atoms.intern(&i.to_string()));
                    }
                }
            }
            k if exotic::is_exotic(k) => {
                for i in 0..exotic::index_len(self, id) {
                    out.push(self.atoms.intern(&i.to_string()));
                }
            }
            _ => {}
        }
        let props = &self.heap[id as usize].props;
        let mut ints = Vec::new();
        let mut strs = Vec::new();
        for p in props.iter(&self.shapes) {
            if p.flags & ENUMERABLE == 0 || p.key <= SYM_LAST {
                continue;
            }
            match self.atoms.index(p.key) {
                Some(i) => ints.push((i, p.key)),
                None => strs.push(p.key),
            }
        }
        if !ints.is_empty() {
            ints.sort_unstable_by_key(|(i, _)| *i);
            out.extend(ints.into_iter().map(|(_, k)| k));
        }
        // A function's `length` and `name` come first, where the reference makes them.
        if matches!(
            self.heap[id as usize].kind,
            Kind::Closure(_) | Kind::Native { .. }
        ) {
            let (lk, nk) = (self.names.length, self.names.name);
            let lead: Vec<Atom> = [lk, nk].into_iter().filter(|k| strs.contains(k)).collect();
            strs.retain(|k| !lead.contains(k));
            out.extend(lead);
        }
        if out.is_empty() {
            return strs;
        }
        out.extend(strs);
        out
    }

    #[inline]
    fn shaped_own_entries(
        &self,
        shape: crate::shape::ShapeId,
        values: &[Slot],
    ) -> Option<Vec<(Atom, Value)>> {
        if shape.is_empty() {
            return Some(Vec::new());
        }
        let desc = self.shapes.get(shape);
        let mut out = Vec::with_capacity(desc.len());
        for (i, (&(k, ()), &v)) in desc.keys.iter().zip(values.iter()).enumerate() {
            if desc.flags_at(i) & ENUMERABLE == 0 || k <= SYM_LAST {
                continue;
            }
            if self.atoms.index(k).is_some() {
                return None;
            }
            out.push((k, v.get()));
        }
        Some(out)
    }

    /// Own enumerable entries of an object in key order.
    pub fn own_entries(&mut self, id: Id) -> Vec<(Atom, Value)> {
        if let Kind::Ordinary | Kind::Error(_) = self.heap[id as usize].kind {
            match &self.heap[id as usize].props {
                Props::Empty => return Vec::new(),
                Props::Inline1 { key, value, flags } => {
                    if *flags & ENUMERABLE == 0 || *key <= SYM_LAST {
                        return Vec::new();
                    }
                    if *flags & (ACCESSOR | PENDING_STACK) == 0 && !value.is_uninit() {
                        return vec![(*key, value.get())];
                    }
                }
                Props::Shaped2 { shape, values } => {
                    if let Some(out) = self.shaped_own_entries(*shape, &values[..]) {
                        return out;
                    }
                }
                Props::Shaped4 { shape, values } => {
                    if let Some(out) = self.shaped_own_entries(*shape, &values[..]) {
                        return out;
                    }
                }
                Props::Shaped8 { shape, values } => {
                    if let Some(out) = self.shaped_own_entries(*shape, &values[..]) {
                        return out;
                    }
                }
                Props::Shaped16 { shape, values } => {
                    if let Some(out) = self.shaped_own_entries(*shape, &values[..]) {
                        return out;
                    }
                }
                Props::Shaped32 { shape, values } => {
                    if let Some(out) = self.shaped_own_entries(*shape, &values[..]) {
                        return out;
                    }
                }
                Props::Shaped64 { shape, values } => {
                    if let Some(out) = self.shaped_own_entries(*shape, &values[..]) {
                        return out;
                    }
                }
                props => {
                    let simple = props.iter(&self.shapes).all(|p| {
                        p.flags & ENUMERABLE == 0
                            || p.key <= SYM_LAST
                            || (self.atoms.index(p.key).is_none()
                                && p.flags & (ACCESSOR | PENDING_STACK) == 0
                                && !p.slot().is_uninit())
                    });
                    if simple {
                        let mut out = Vec::with_capacity(props.len(&self.shapes));
                        for p in props.iter(&self.shapes) {
                            if p.flags & ENUMERABLE != 0 && p.key > SYM_LAST {
                                out.push((p.key, p.value()));
                            }
                        }
                        return out;
                    }
                }
            }
        }
        let keys = self.own_keys(id);
        keys.into_iter().map(|k| (k, self.get_obj(id, k))).collect()
    }

    /// Own enumerable properties keyed by the well-known symbols, which spread and `Object.assign` copy too.
    pub fn own_symbol_entries(&mut self, id: Id) -> Vec<(Atom, Value)> {
        let keys: Vec<Atom> = self.heap[id as usize]
            .props
            .iter(&self.shapes)
            .filter(|p| p.key <= SYM_LAST && p.flags & ENUMERABLE != 0)
            .map(|p| p.key)
            .collect();
        keys.into_iter().map(|k| (k, self.get_obj(id, k))).collect()
    }

    /// CopyDataProperties from a source with program accessors (the reference's `$vmCopyDataProps`): its own keys
    /// (strings and the iterator symbols, less `excluded`), each copied as data if it is enumerable when it is reached,
    /// its getter called then, in key order.
    pub(crate) fn copy_data_calling(
        &mut self,
        target: Id,
        src: Id,
        excluded: &[Atom],
        strings_only: bool,
    ) -> Result<Vec<(Atom, Value)>, Value> {
        let keys = self.own_property_keys(src);
        let mut out = Vec::new();
        for k in keys {
            // The reference's `$OwnKeys`: strings, or strings and the iterator symbols.
            if (k <= SYM_LAST && (strings_only || k > SYM_ASYNC_ITERATOR)) || excluded.contains(&k)
            {
                continue;
            }
            if !self.own_slot(src, k).is_some_and(|s| s.enumerable) {
                continue;
            }
            let v = self.get_calling(src, k)?;
            if target != 0 || !strings_only {
                self.define(target, k, v);
            }
            out.push((k, v));
        }
        Ok(out)
    }

    /// A namespace path read with a number or a symbol, which the reference refuses.
    #[cold]
    pub(crate) fn namespace_key_error(&mut self, id: Id) -> Value {
        let message = format!(
            "{} paths must use string property names.",
            self.namespace_root(id)
        );
        let e = self.type_error(&message);
        self.at_site(e, Site::Key)
    }

    /// Reading `key` of a nullish base, which the reference reports at the member's object.
    #[cold]
    fn nullish_read(&mut self, t: &str, k: &str) -> Value {
        let e = self.type_error(&format!("Cannot read properties of {t} (reading '{k}')."));
        self.at_site(e, Site::Object)
    }

    /// A member of a promise it doesn't have, read or written: a missing await, reported at the member's object.
    #[cold]
    fn unawaited(&mut self) -> Value {
        let e = self.invalid_data(UNAWAITED);
        self.at_site(e, Site::Object)
    }

    /// The reference's `enumerableSource`: the value whose own enumerable properties `label` (`Object.keys(...)`,
    /// `for...in`, `Object spread`, ...) reads. Null and undefined have none to read, and a promise or a namespace
    /// is not data; anything else reads as its own properties (a primitive as an empty object, a string as its
    /// characters).
    #[inline(never)]
    pub(crate) fn enumerable_source(&mut self, label: &str, v: &Value) -> Result<(), Value> {
        match v {
            Value::Null => {
                Err(self.type_error(&format!("{label} cannot convert null to an object.")))
            }
            Value::Undef | Value::Uninit => {
                Err(self.type_error(&format!("{label} cannot convert undefined to an object.")))
            }
            Value::Obj(id) if self.is_promise(*id) => Err(self.invalid_data(&format!(
                "{label} received an un-awaited Promise; await it before inspecting the result."
            ))),
            Value::Obj(id) if self.is_namespace(*id) => {
                let root = self.namespace_root(*id);
                Err(self.invalid_data(&format!(
                    "{label} cannot read {root}: it is a namespace of host functions, not plain data. Use \
                     Object.keys({root}) for its names."
                )))
            }
            _ => Ok(()),
        }
    }

    /// An object spread of `v` into `target`: null and undefined spread nothing.
    #[inline(never)]
    pub(crate) fn spread_props(&mut self, target: Id, v: &Value) -> Result<(), Value> {
        if_labels! {
            if let Value::Lbl(_) = v {
                return self.copy_props_labeled(target, v, &[]);
            }
        }
        if v.is_nullish() {
            return Ok(());
        }
        self.enumerable_source("Object spread", v)?;
        if self.copies_by_frame(v) {
            return self
                .copy_by_frame(
                    crate::accessors::COPY_SPREAD,
                    Value::Obj(target),
                    vec![*v],
                    &[],
                )
                .map(|_| ());
        }
        let before = self.heap[target as usize].props.len(&self.shapes);
        self.copy_props(target, v, &[])?;
        self.charge_props(target, before);
        Ok(())
    }

    /// Whether copying `v`'s properties calls a program getter, which a frame calls (see `Vm::copy_by_frame`); the
    /// caller sees `Vm::entered`.
    fn copies_by_frame(&self, v: &Value) -> bool {
        matches!(v, Value::Obj(id) if self.heap[*id as usize].flags & ACCESSORS != 0)
    }

    /// An object rest pattern's properties of `v`, but `excluded`, copied into `target`.
    #[inline(never)]
    pub(crate) fn rest_props(
        &mut self,
        target: Id,
        v: &Value,
        excluded: &[Atom],
    ) -> Result<(), Value> {
        if_labels! {
            if let Value::Lbl(_) = v {
                return self.copy_props_labeled(target, v, excluded);
            }
        }
        self.enumerable_source("Object destructuring", v)?;
        if self.copies_by_frame(v) {
            return self
                .copy_by_frame(
                    crate::accessors::COPY_REST,
                    Value::Obj(target),
                    vec![*v],
                    excluded,
                )
                .map(|_| ());
        }
        self.copy_props(target, v, excluded)
    }

    /// A `for...in` source: a namespace lists its names, and null and undefined iterate nothing.
    #[inline(never)]
    pub(crate) fn for_in_source(&mut self, v: &Value) -> Result<(), Value> {
        match v {
            // Which keys a labeled object has decides how often the loop runs.
            #[cfg(feature = "labels")]
            Value::Lbl(_) => {
                let (inner, set) = self.unlabel(v);
                self.decide(crate::labels::DecisionKind::Iterate, set, None)?;
                self.for_in_source(&inner)
            }
            Value::Obj(id) if self.is_namespace(*id) => Ok(()),
            v if v.is_nullish() => Ok(()),
            v => self.enumerable_source("for...in", v),
        }
    }

    /// The names under a namespace path, for `Object.keys` and `for...in`, or what listing them threw.
    pub(crate) fn namespace_names(&mut self, id: Id) -> Result<Vec<Atom>, Value> {
        if !self.is_namespace(id) {
            return Ok(Vec::new());
        }
        let names = crate::host::namespace_keys(self, id)?;
        Ok(names
            .iter()
            .map(|c| self.atoms.intern(&c.to_run_text()))
            .collect())
    }

    /// The global a namespace path is under, which names it in messages.
    pub(crate) fn namespace_root(&self, id: Id) -> String {
        let root = self.ns_path(id).root;
        self.atoms.text(root).to_owned()
    }

    /// Copies own enumerable data properties from an ordinary shaped source object into `target`
    /// without temporary `Vec` allocations. Relies on the `shape.rs` invariants that every
    /// `Props::Shaped*` slot holds a plain data value (`flags & (ACCESSOR | PENDING_STACK) == 0`,
    /// non-`Uninit`) and that `ShapeId` transitions from `ShapeId::EMPTY` are deterministic for
    /// identical `(key, flags)` sequences. Returns `false` if the source contains array-index or
    /// symbol keys (or > 8 properties on a non-empty / excluded target) so the caller falls back to
    /// the general ECMA-262 ordering path.
    fn copy_shaped_ordinary(&mut self, target: Id, src_id: Id, excluded: &[Atom]) -> bool {
        let (shape, is_small) = match &self.heap[src_id as usize].props {
            Props::Shaped2 { shape, .. }
            | Props::Shaped4 { shape, .. }
            | Props::Shaped8 { shape, .. } => (*shape, true),
            Props::Shaped16 { shape, .. }
            | Props::Shaped32 { shape, .. }
            | Props::Shaped64 { shape, .. } => (*shape, false),
            _ => return false,
        };
        if shape.is_empty() {
            return true;
        }
        let desc = self.shapes.get(shape);
        let n = desc.len();
        // Empty ordinary target with no exclusions: clone the shaped `Props` directly (same
        // `ShapeId`, zero transitions, zero temporary `Vec`s) when every slot is a plain
        // default-flags non-index string property.
        if excluded.is_empty()
            && target != src_id
            && target != self.realm.array_proto
            && target != self.realm.iter_proto
            && matches!(self.heap[target as usize].kind, Kind::Ordinary)
            && self.heap[target as usize].props.is_empty()
            && desc.keys.iter().enumerate().all(|(i, &(k, ()))| {
                desc.flags_at(i) == DEFAULT_FLAGS && k > SYM_LAST && self.atoms.index(k).is_none()
            })
        {
            let cloned = match &self.heap[src_id as usize].props {
                Props::Shaped2 { shape, values } => Props::Shaped2 {
                    shape: *shape,
                    values: values.clone(),
                },
                Props::Shaped4 { shape, values } => Props::Shaped4 {
                    shape: *shape,
                    values: values.clone(),
                },
                Props::Shaped8 { shape, values } => Props::Shaped8 {
                    shape: *shape,
                    values: values.clone(),
                },
                Props::Shaped16 { shape, values } => Props::Shaped16 {
                    shape: *shape,
                    values: values.clone(),
                },
                Props::Shaped32 { shape, values } => Props::Shaped32 {
                    shape: *shape,
                    values: values.clone(),
                },
                Props::Shaped64 { shape, values } => Props::Shaped64 {
                    shape: *shape,
                    values: values.clone(),
                },
                _ => return false,
            };
            match &cloned {
                Props::Shaped2 { values, .. } => self.heap.mark_contained_slots(&values[..n]),
                Props::Shaped4 { values, .. } => self.heap.mark_contained_slots(&values[..n]),
                Props::Shaped8 { values, .. } => self.heap.mark_contained_slots(&values[..n]),
                Props::Shaped16 { values, .. } => self.heap.mark_contained_slots(&values[..n]),
                Props::Shaped32 { values, .. } => self.heap.mark_contained_slots(&values[..n]),
                Props::Shaped64 { values, .. } => self.heap.mark_contained_slots(&values[..n]),
                _ => {}
            }
            self.heap[target as usize].props = cloned;
            return true;
        }
        if !is_small {
            return false;
        }
        // Small shaped source (<= 8 props) into a non-empty target or with exclusions: copy via a
        // 128 B stack buffer to avoid allocating `own_entries` + `own_symbol_entries` `Vec`s.
        let mut buf: [(Atom, Slot); 8] = [(0, Slot::UNDEF); 8];
        let mut count = 0usize;
        let values: &[Slot] = match &self.heap[src_id as usize].props {
            Props::Shaped2 { values, .. } => &values[..],
            Props::Shaped4 { values, .. } => &values[..],
            Props::Shaped8 { values, .. } => &values[..],
            _ => return false,
        };
        for (i, (&(k, ()), &v)) in desc.keys.iter().zip(values.iter()).enumerate() {
            if desc.flags_at(i) & ENUMERABLE == 0 {
                continue;
            }
            if k <= SYM_LAST || self.atoms.index(k).is_some() {
                return false;
            }
            if !excluded.contains(&k) {
                buf[count] = (k, v);
                count += 1;
            }
        }
        if count > 0 {
            self.heap[target as usize].props.reserve_exact(count);
            for &(k, v) in &buf[..count] {
                self.define(target, k, v.get());
            }
        }
        true
    }

    #[inline(never)]
    pub fn copy_props(&mut self, target: Id, src: &Value, excluded: &[Atom]) -> Result<(), Value> {
        match src {
            Value::Obj(id) => {
                let src_id = *id;
                let src_obj = &self.heap[src_id as usize];
                if src_obj.flags & ACCESSORS != 0 {
                    self.copy_data_calling(target, src_id, excluded, false)?;
                    return Ok(());
                }
                let mut is_shaped = false;
                match &src_obj.kind {
                    Kind::Map(_) | Kind::Set(_) | Kind::Closure(_) | Kind::Native { .. }
                        if src_obj.props.is_empty() =>
                    {
                        return Ok(());
                    }
                    Kind::Ordinary => match &src_obj.props {
                        Props::Empty => return Ok(()),
                        Props::Inline1 { key, value, flags } => {
                            let (key, value, flags) = (*key, *value, *flags);
                            if flags & ENUMERABLE == 0 {
                                return Ok(());
                            }
                            if flags & (ACCESSOR | PENDING_STACK) == 0 && !value.is_uninit() {
                                if !excluded.contains(&key) {
                                    self.define(target, key, value.get());
                                }
                                return Ok(());
                            }
                        }
                        Props::Shaped2 { .. }
                        | Props::Shaped4 { .. }
                        | Props::Shaped8 { .. }
                        | Props::Shaped16 { .. }
                        | Props::Shaped32 { .. }
                        | Props::Shaped64 { .. } => is_shaped = true,
                        _ => {}
                    },
                    _ => {}
                }
                if is_shaped && self.copy_shaped_ordinary(target, src_id, excluded) {
                    return Ok(());
                }
                let mut entries = self.own_entries(src_id);
                entries.extend(self.own_symbol_entries(src_id));
                self.heap[target as usize]
                    .props
                    .reserve_exact(entries.len().saturating_sub(excluded.len()));
                for (k, v) in entries {
                    if !excluded.contains(&k) {
                        self.define(target, k, v);
                    }
                }
            }
            Value::Str(s) => {
                let units = self.atoms.sref(*s).utf16();
                for (i, c) in units.iter().enumerate() {
                    let k = self.atoms.intern(&i.to_string());
                    if !excluded.contains(&k) {
                        let v = self.char_str(*c);
                        self.define(target, k, v);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    #[inline(never)]
    pub fn for_in_keys(&mut self, v: &Value) -> Vec<Value> {
        match v {
            Value::Obj(id) => {
                // Each level's own enumerable keys that no nearer level has as an own key of any kind.
                let mut chain = vec![*id];
                let mut cur = self.heap[*id as usize].proto();
                while let Some(p) = cur {
                    chain.push(p);
                    cur = self.heap[p as usize].proto();
                }
                let mut out: Vec<Atom> = Vec::new();
                for (depth, level) in chain.iter().enumerate() {
                    for k in self.own_keys(*level) {
                        if !chain[..depth].iter().any(|n| self.has_own(*n, k)) {
                            out.push(k);
                        }
                    }
                }
                out.into_iter()
                    .map(|k| Value::Str(self.atoms.atom_str(k)))
                    .collect()
            }
            Value::Str(s) => {
                let n = self.atoms.sref(*s).len16();
                (0..n).map(|i| self.string_val(i.to_string())).collect()
            }
            _ => Vec::new(),
        }
    }

    // ---------- conversions ----------

    pub fn truthy(&self, v: &Value) -> bool {
        match v {
            // In a built-in running in label mode, its result carries the labels; the instructions that branch ask the
            // hook first (`Vm::branch_labeled`).
            #[cfg(feature = "labels")]
            Value::Lbl(_) => self.truthy_labeled(v),
            Value::Bool(b) => *b,
            Value::Num(n) => *n != 0.0 && !n.is_nan(),
            Value::Str(s) => !self.atoms.get(*s).is_empty(),
            Value::Big(id) => !self.big_is_zero(*id),
            Value::Obj(_) | Value::Sym(_) | Value::Token(_) => true,
            Value::Undef | Value::Null | Value::Uninit => false,
        }
    }

    pub fn is_callable(&self, v: &Value) -> bool {
        match v {
            Value::Obj(id) => self.heap[*id as usize].is_callable(),
            _ => false,
        }
    }

    // Inlined in the dispatch loop (see `Vm::new_object`).
    #[inline]
    pub fn type_of(&self, v: &Value) -> &'static str {
        match v {
            #[cfg(feature = "labels")]
            Value::Lbl(_) => self.type_of_labeled(v),
            Value::Undef | Value::Uninit => "undefined",
            Value::Null | Value::Token(_) => "object",
            Value::Bool(_) => "boolean",
            Value::Num(_) => "number",
            Value::Str(_) => "string",
            Value::Sym(_) => "symbol",
            Value::Big(_) => "bigint",
            Value::Obj(_) => {
                if self.is_callable(v) {
                    "function"
                } else {
                    "object"
                }
            }
        }
    }

    /// A value's string for a message, made inline with a failure ignored: never a restartable conversion, whose
    /// request an ignored failure would leave behind (see `conversion.rs`).
    pub(crate) fn quiet_string(&mut self, v: &Value) -> String {
        let ok = std::mem::replace(&mut self.convert_ok, false);
        let s = self
            .string_of(v)
            .map(|s| self.text(s).to_owned())
            .unwrap_or_default();
        self.convert_ok = ok;
        s
    }

    /// ToNumber of a binary operator's primitive operand: the reference's host operator refuses a symbol in its own
    /// words, without the full stop of its ToNumber.
    pub(crate) fn operand_number(&mut self, p: &Value) -> Result<f64, Value> {
        if let Value::Sym(_) = p {
            return Err(self.type_error("Cannot convert a symbol to a number"));
        }
        self.number_of(p)
    }

    #[inline(never)]
    pub fn number_of(&mut self, v: &Value) -> Result<f64, Value> {
        Ok(match v {
            #[cfg(feature = "labels")]
            Value::Lbl(_) => {
                let inner = self.convert_through(v)?;
                return self.number_of(&inner);
            }
            Value::Num(n) => *n,
            Value::Str(s) => str_to_num(self.atoms.get(*s)),
            Value::Bool(b) => *b as u8 as f64,
            Value::Null => 0.0,
            Value::Undef | Value::Uninit | Value::Token(_) => f64::NAN,
            Value::Sym(_) => {
                return Err(self.type_error("Cannot convert a symbol to a number."));
            }
            Value::Big(_) => {
                return Err(self.type_error("Cannot convert a BigInt value to a number."));
            }
            Value::Obj(_) => {
                // An opaque value converts without a call, to its text: never a number.
                if self.is_opaque_operand(v) {
                    return Ok(f64::NAN);
                }
                let p = self.primitive_of(v, Hint::Number)?;
                return self.number_of(&p);
            }
        })
    }

    #[inline(never)]
    pub fn string_of(&mut self, v: &Value) -> Result<StrId, Value> {
        Ok(match v {
            #[cfg(feature = "labels")]
            Value::Lbl(_) => {
                let inner = self.convert_through(v)?;
                return self.string_of(&inner);
            }
            Value::Str(s) => *s,
            Value::Num(n) => {
                if *n >= 0.0 && *n < 10.0 && n.fract() == 0.0 {
                    return Ok(self.char_strs[b'0' as usize + *n as usize]);
                }
                if self.atoms.bufs_len() >= self.gc.max_strings as usize {
                    self.strings_full_err()?;
                }
                self.atoms.alloc_num(*n)
            }
            Value::Bool(b) => return Ok(self.static_id(if *b { "true" } else { "false" })),
            Value::Null => return Ok(self.static_id("null")),
            Value::Undef | Value::Uninit => return Ok(self.static_id("undefined")),
            // The reference's ToString of a symbol is its host's `String`, which names it.
            Value::Sym(s) => return Ok(self.static_id(symbol_text(*s))),
            Value::Token(_) => return Ok(self.static_id("[object Object]")),
            Value::Big(id) => {
                let s = self.big_text(*id);
                if self.atoms.bufs_len() >= self.gc.max_strings as usize {
                    self.strings_full_err()?;
                }
                return Ok(match self.string_val(s) {
                    Value::Str(s) => s,
                    _ => self.static_id(""),
                });
            }
            Value::Obj(id) => {
                // An opaque value converts without consulting its methods (`$vmToPrimitive` keeps it); a function
                // to its source text, as `Function.prototype.toString` gives it.
                if self.is_opaque_operand(v) {
                    if self.heap[*id as usize].is_callable() && !self.is_namespace(*id) {
                        let text = crate::builtins::object::function_text(self, *id);
                        if self.atoms.bufs_len() >= self.gc.max_strings as usize {
                            self.strings_full_err()?;
                        }
                        return Ok(match self.string_val(text) {
                            Value::Str(s) => s,
                            _ => self.static_id(""),
                        });
                    }
                    let text = self.opaque_text(*id);
                    return Ok(self.static_id(text));
                }
                let p = self.primitive_of(v, Hint::String)?;
                return self.string_of(&p);
            }
        })
    }

    /// `map_key` for a read (`get`, `has`, `delete`): `None` for a string no key was ever made of, which no Map or
    /// Set holds, rather than interning it.
    #[inline]
    pub fn lookup_map_key(&self, v: &Value) -> Option<MapKey> {
        Some(match v {
            #[cfg(feature = "labels")]
            Value::Lbl(_) => return self.map_key_labeled(v),
            Value::Undef | Value::Uninit => MapKey::Undef,
            Value::Null => MapKey::Null,
            Value::Bool(b) => MapKey::Bool(*b),
            Value::Num(n) => {
                let n = if *n == 0.0 { 0.0 } else { *n };
                MapKey::Num(if n.is_nan() {
                    f64::NAN.to_bits()
                } else {
                    n.to_bits()
                })
            }
            Value::Str(s) => MapKey::Str(self.atoms.lookup(self.atoms.get(*s))?),
            // The interner gives each BigInt value one object.
            Value::Obj(id) | Value::Big(id) => MapKey::Obj(*id),
            Value::Sym(s) => MapKey::Sym(*s),
            Value::Token(t) => MapKey::Token(*t),
        })
    }

    /// Whether `f` can be called: with labels, a labeled function too (`toJSON`, `then`), whose call asks the hook
    /// (`DecisionKind::Callee`).
    #[inline(always)]
    pub(crate) fn callable_through(&self, f: &Value) -> bool {
        #[cfg(feature = "labels")]
        if f.is_lbl() {
            return self.is_callable(&self.see_through(*f));
        }
        self.is_callable(f)
    }

    /// `call` of what `callable_through` said can be called: a labeled function once the hook allows it.
    #[inline]
    pub(crate) fn call_through(&mut self, f: &Value, this: Value, args: &[Value]) -> Res {
        #[cfg(feature = "labels")]
        if f.is_lbl() {
            let (inner, set) = self.unlabel(f);
            self.decide(crate::labels::DecisionKind::Callee, set, None)?;
            return self.call(&inner, this, args);
        }
        self.call(f, this, args)
    }

    /// `truthy` of a flag a built-in keeps (a property descriptor's, a decoder's option): with labels, a labeled one
    /// asks the hook first where the built-in keeps what it is given (`Vm::truthy_kept_labeled`).
    #[inline(always)]
    pub(crate) fn truthy_kept(&mut self, v: &Value) -> Result<bool, Value> {
        #[cfg(feature = "labels")]
        if v.is_lbl() {
            return self.truthy_kept_labeled(v);
        }
        Ok(self.truthy(v))
    }

    #[inline]
    pub fn map_key(&mut self, v: &Value) -> MapKey {
        match v {
            Value::Str(s) => MapKey::Str(self.atoms.intern_id(*s)),
            // A labeled key is its value's (`label_vm.rs`): a built-in reading it carries its labels.
            #[cfg(feature = "labels")]
            Value::Lbl(_) => self.map_key_of_labeled(v),
            // Only a string's key can be missing.
            _ => self.lookup_map_key(v).unwrap_or(MapKey::Undef),
        }
    }

    /// A Map or Set key as its entry keeps it: a string as its atom's own string, so the entry keeps the atom, and
    /// with it the key's hash, alive.
    #[inline]
    pub fn map_entry_key(&mut self, key: MapKey, k: Value) -> Value {
        // A labeled key is kept with its labels: iterating the Map or Set gives it labeled.
        if_labels! {
            if let Value::Lbl(_) = k {
                return self.map_entry_key_labeled(key, k);
            }
        }
        match key {
            MapKey::Str(a) => self.atom_val(a),
            _ => k,
        }
    }

    /// `BigInt.prototype`, made with its group the first time a BigInt's property is read.
    pub(crate) fn bigint_proto(&mut self) -> Id {
        crate::builtins::ensure(self, crate::builtins::LAZY_BIGINT);
        self.realm.std.bigint
    }

    pub fn static_id(&mut self, s: &str) -> StrId {
        let a = self.atoms.intern(s);
        self.atoms.atom_str(a)
    }

    /// ToPrimitive. The reference runs it in its internal bytecode (`$vmToPrimitive`), entered for one unit, and
    /// calls `toString` and `valueOf` as bytecode calls them (see `builtins/fuel.rs`).
    pub fn primitive_of(&mut self, v: &Value, hint: Hint) -> Res {
        let Value::Obj(id) = v else {
            if_labels! {
                if let Value::Lbl(_) = v {
                    return self.primitive_labeled(v, hint);
                }
            }
            if let Value::Token(_) = v {
                return Ok(self.static_str("[object Object]"));
            }
            return Ok(*v);
        };
        // A namespace is not an object to the reference's `$vmToPrimitive`: it stays as it is, for nothing.
        if self.is_namespace(*id) {
            return Ok(*v);
        }
        if self.convert_ok
            && let Some(r) = self.restartable_conversion(v, hint)
        {
            return r;
        }
        self.fuel(1);
        // `$vmToPrimitive` keeps an opaque value, so that what reads it rejects it (a promise as an un-awaited value)
        // or converts it without consulting its methods.
        if self.is_opaque_operand(v) {
            return Ok(*v);
        }
        // `Symbol.toPrimitive`, called with the hint, before `valueOf` and `toString`.
        let f = self.get_calling(*id, SYM_TO_PRIMITIVE)?;
        if !matches!(f, Value::Undef | Value::Null | Value::Uninit) {
            if !self.is_callable(&f) {
                return Err(self.type_error("Symbol.toPrimitive must be a function."));
            }
            let h = self.static_str(hint.name());
            let r = self.call_counted(&f, *v, &[h])?;
            if matches!(r, Value::Obj(_) | Value::Token(_)) {
                return Err(self.type_error("Cannot convert object to primitive value."));
            }
            return Ok(r);
        }
        let hint = if hint == Hint::Default && exotic::prefers_string(self, *id) {
            Hint::String
        } else {
            hint
        };
        let order = if hint == Hint::String {
            [self.names.to_string, self.names.value_of]
        } else {
            [self.names.value_of, self.names.to_string]
        };
        for name in order {
            let f = self.get_calling(*id, name)?;
            if self.is_callable(&f) {
                let r = self.call_counted(&f, *v, &[])?;
                if !matches!(r, Value::Obj(_) | Value::Token(_)) {
                    return Ok(r);
                }
            }
        }
        Err(self.type_error("Cannot convert object to primitive value."))
    }

    /// An operand of a binary operator that converts its operands: once either is an object, the reference's
    /// `$vmBinary` runs ToPrimitive on both, so a primitive costs its call too.
    #[inline]
    pub fn op_primitive(&mut self, v: &Value, other: &Value, hint: Hint) -> Res {
        if !matches!(v, Value::Obj(_) | Value::Token(_))
            && matches!(other, Value::Obj(_) | Value::Token(_))
        {
            self.fuel(1);
        }
        self.primitive_of(v, hint)
    }

    /// Whether freed string slots leave no room under `Limits::max_strings`; out of line, as strings past it are rare.
    #[cold]
    #[inline(never)]
    fn strings_at_limit(&self) -> bool {
        self.atoms.at_limit(self.gc.max_strings as usize)
    }

    /// `Strings::concat_num`, counted against the strings a run may make.
    #[inline]
    fn concat_num(&mut self, s: StrId, n: f64, num_first: bool) -> Option<Value> {
        if self.atoms.bufs_len() >= self.gc.max_strings as usize && self.strings_at_limit() {
            return None;
        }
        self.atoms.concat_num(s, n, num_first).map(Value::Str)
    }

    fn concat(&mut self, x: &str, y: &str) -> Res {
        if x.len() + y.len() > MAX_STRING_LEN {
            return Err(self.range_error("Invalid string length"));
        }
        let mut s = String::with_capacity(x.len() + y.len());
        s.push_str(x);
        s.push_str(y);
        if self.atoms.bufs_len() >= self.gc.max_strings as usize {
            self.strings_full_err()?;
        }
        Ok(self.string_val(s))
    }

    fn concat_ids(&mut self, x: StrId, y: StrId) -> Res {
        if self.atoms.get(x).len() + self.atoms.get(y).len() > MAX_STRING_LEN {
            return Err(self.range_error("Invalid string length"));
        }
        let v = self.concat_strs_checked(&[x, y]);
        if matches!(v, Value::Uninit) {
            return Err(Value::Undef);
        }
        Ok(v)
    }

    #[inline(never)]
    pub fn add(&mut self, a: Value, b: Value) -> Res {
        match (&a, &b) {
            (Value::Num(x), Value::Num(y)) => return Ok(Value::Num(x + y)),
            (Value::Str(x), Value::Str(y)) => return self.concat_ids(*x, *y),
            (Value::Str(x), Value::Num(y)) => {
                if let Some(s) = self.concat_num(*x, *y, false) {
                    return Ok(s);
                }
                let y = self.string_of(&Value::Num(*y))?;
                return self.concat_ids(*x, y);
            }
            (Value::Num(x), Value::Str(y)) => {
                if let Some(s) = self.concat_num(*y, *x, true) {
                    return Ok(s);
                }
                let x = num_to_string(*x);
                let y = self.atoms.get(*y).to_owned();
                return self.concat(&x, &y);
            }
            #[cfg(feature = "labels")]
            (Value::Lbl(_), _) | (_, Value::Lbl(_)) => return self.labeled_add(a, b),
            _ => {}
        }
        self.data_operands(&a, &b)?;
        let pa = self.op_primitive(&a, &b, Hint::Default)?;
        let pb = self.op_primitive(&b, &a, Hint::Default)?;
        if matches!(pa, Value::Str(_)) || matches!(pb, Value::Str(_)) {
            // The host's `+`, unlike its `String`, refuses to make a symbol text.
            if matches!(pa, Value::Sym(_)) || matches!(pb, Value::Sym(_)) {
                return Err(self.type_error("Cannot convert a symbol to a string"));
            }
            let x = self.string_of(&pa)?;
            let y = self.string_of(&pb)?;
            return self.concat_ids(x, y);
        }
        if matches!(pa, Value::Big(_)) || matches!(pb, Value::Big(_)) {
            return self.big_binary(crate::conversion::code::ADD, &pa, &pb);
        }
        Ok(Value::Num(
            self.operand_number(&pa)? + self.operand_number(&pb)?,
        ))
    }

    /// The generic form of an operator fused with an immediate operand.
    #[inline(never)]
    pub fn arith(&mut self, op: crate::bytecode::Arith, a: Value, b: Value) -> Res {
        use crate::bytecode::Arith as A;
        if !matches!(op, A::Add | A::StrictEq | A::StrictNe) {
            self.data_operands(&a, &b)?;
        }
        Ok(match op {
            A::Add => return self.add(a, b),
            A::Sub | A::Mul | A::Div | A::Mod => {
                let pa = self.op_primitive(&a, &b, Hint::Number)?;
                let pb = self.op_primitive(&b, &a, Hint::Number)?;
                if matches!(pa, Value::Big(_)) || matches!(pb, Value::Big(_)) {
                    use crate::conversion::code;
                    let c = match op {
                        A::Sub => code::SUB,
                        A::Mul => code::MUL,
                        A::Div => code::DIV,
                        _ => code::MOD,
                    };
                    return self.big_binary(c, &pa, &pb);
                }
                let (x, y) = (self.operand_number(&pa)?, self.operand_number(&pb)?);
                Value::Num(match op {
                    A::Sub => x - y,
                    A::Mul => x * y,
                    A::Div => x / y,
                    _ => crate::vm::js_rem(x, y),
                })
            }
            A::Lt => Value::Bool(self.less_than(&a, &b, true)?.unwrap_or(false)),
            A::Gt => Value::Bool(self.less_than(&b, &a, false)?.unwrap_or(false)),
            A::Le => Value::Bool(self.less_than(&b, &a, false)?.is_some_and(|v| !v)),
            A::Ge => Value::Bool(self.less_than(&a, &b, true)?.is_some_and(|v| !v)),
            A::StrictEq => Value::Bool(self.strict_eq(&a, &b)),
            A::StrictNe => Value::Bool(!self.strict_eq(&a, &b)),
        })
    }

    /// IsLessThan: `None` when either side is NaN.
    #[inline(never)]
    pub fn less_than(
        &mut self,
        a: &Value,
        b: &Value,
        left_first: bool,
    ) -> Result<Option<bool>, Value> {
        let (pa, pb) = if left_first {
            let pa = self.op_primitive(a, b, Hint::Number)?;
            (pa, self.op_primitive(b, a, Hint::Number)?)
        } else {
            let pb = self.op_primitive(b, a, Hint::Number)?;
            (self.op_primitive(a, b, Hint::Number)?, pb)
        };
        if let (Value::Str(x), Value::Str(y)) = (&pa, &pb) {
            return Ok(Some(self.atoms.sref(*x).cmp16(self.atoms.sref(*y)).is_lt()));
        }
        if matches!(pa, Value::Big(_)) || matches!(pb, Value::Big(_)) {
            return self.big_less_than(&pa, &pb);
        }
        let x = self.operand_number(&pa)?;
        let y = self.operand_number(&pb)?;
        if x.is_nan() || y.is_nan() {
            return Ok(None);
        }
        Ok(Some(x < y))
    }

    #[inline(never)]
    pub fn loose_eq(&mut self, a: &Value, b: &Value) -> Result<bool, Value> {
        Ok(match (a, b) {
            (Value::Undef | Value::Null, Value::Undef | Value::Null) => true,
            (Value::Undef | Value::Null, _) | (_, Value::Undef | Value::Null) => false,
            (Value::Num(x), Value::Str(s)) | (Value::Str(s), Value::Num(x)) => {
                *x == str_to_num(self.atoms.get(*s))
            }
            (Value::Str(x), Value::Str(y)) => self.atoms.get(*x) == self.atoms.get(*y),
            (Value::Bool(x), _) => {
                let n = Value::Num(*x as u8 as f64);
                return self.loose_eq(&n, b);
            }
            (_, Value::Bool(y)) => {
                let n = Value::Num(*y as u8 as f64);
                return self.loose_eq(a, &n);
            }
            (Value::Big(_), Value::Num(_) | Value::Str(_))
            | (Value::Num(_) | Value::Str(_), Value::Big(_)) => return self.big_loose_eq(a, b),
            (
                Value::Obj(_) | Value::Token(_),
                Value::Num(_) | Value::Str(_) | Value::Sym(_) | Value::Big(_),
            ) => {
                let p = self.primitive_of(a, Hint::Default)?;
                self.fuel(1);
                if matches!(p, Value::Obj(_) | Value::Token(_)) {
                    return Ok(false);
                }
                return self.loose_eq(&p, b);
            }
            (
                Value::Num(_) | Value::Str(_) | Value::Sym(_) | Value::Big(_),
                Value::Obj(_) | Value::Token(_),
            ) => {
                self.fuel(1);
                let p = self.primitive_of(b, Hint::Default)?;
                if matches!(p, Value::Obj(_) | Value::Token(_)) {
                    return Ok(false);
                }
                return self.loose_eq(a, &p);
            }
            _ => self.strict_eq(a, b),
        })
    }

    #[cfg(feature = "test262")]
    pub fn error_text(&mut self, e: &Value) -> String {
        if let Value::Obj(id) = e
            && let Kind::Error(_) = self.heap[*id as usize].kind
        {
            let m = self.names.message;
            if let Value::Str(s) = self.get_obj(*id, m) {
                return self.text(s).to_owned();
            }
        }
        crate::convert::format_value(self, e)
    }

    // ---------- iteration ----------

    #[inline(never)]
    pub fn iterate_to_vec(&mut self, v: &Value) -> Result<Vec<Value>, Value> {
        if let Value::Obj(id) = v {
            match &self.heap[*id as usize].kind {
                Kind::Array(_) if !self.array_walked(*id) => {}
                Kind::Array(_) if self.heap[*id as usize].flags & SPARSE != 0 => {
                    if self.array_len(*id) > self.gc.max_array_len as usize {
                        return Err(self.range_error("Invalid array length"));
                    }
                    self.densify(*id)?;
                    return self.iterate_to_vec(v);
                }
                Kind::Array(items) => return Ok(without_holes(items)),
                Kind::Set(s) => {
                    return Ok(s.iter().collect());
                }
                Kind::Generator(GenState::Suspended(_)) => return self.collect_generator(*id),
                _ => {}
            }
        }
        if let Value::Str(s) = v {
            let text = self.atoms.get(*s).to_owned();
            let mut out = Vec::new();
            let mut at = 0;
            while let Some(cp) = crate::strings::code_point_at(&text, at) {
                at += cp.len();
                out.push(match cp.as_bytes() {
                    [b] if *b < 128 => Value::Str(self.char_strs[*b as usize]),
                    _ => self.str_val(cp),
                });
            }
            return Ok(out);
        }
        let it = self.get_iterator(v)?;
        let next = self.record_next_of(v, &it)?;
        let mut out = Vec::new();
        while let Some(x) = self.iter_step_with(&it, next)? {
            if out.len() >= self.gc.max_array_len as usize {
                return Err(self.range_error("Invalid array length"));
            }
            out.push(x);
        }
        Ok(out)
    }

    /// Calls an iterator method that is present, which must be a function returning an object with a `next`
    /// method.
    fn open_with(&mut self, f: &Value, v: &Value) -> Res {
        if !self.is_callable(f) {
            return Err(self.type_error("Iterator method must be a function."));
        }
        let it = self.call(f, *v, &[])?;
        let Value::Obj(id) = it else {
            return Err(self.type_error("Iterator method result must be an object."));
        };
        let nk = self.names.next;
        let next = self.get_calling(id, nk)?;
        if !self.is_callable(&next) {
            return Err(self.type_error("Iterator next must be a function."));
        }
        // The `next` read, for the record its caller keeps (`Vm::record_next_of`): a getter is called once.
        self.opened_next = Some((id, next));
        Ok(it)
    }

    /// GetIterator, with the error for a value that is not iterable worded for where it is iterated.
    pub fn get_iterator_in(&mut self, v: &Value, ctx: u8) -> Res {
        if !self.is_iterable(v) {
            return Err(self.not_iterable(v, ctx));
        }
        self.get_iterator(v)
    }

    /// Whether `v` has a sync iterator to get.
    pub fn is_iterable(&mut self, v: &Value) -> bool {
        match v {
            Value::Str(_) => true,
            Value::Obj(id) => match &self.heap[*id as usize].kind {
                Kind::Array(_)
                | Kind::Arguments(_)
                | Kind::Map(_)
                | Kind::Set(_)
                | Kind::Generator(_)
                | Kind::ArrayIter { .. }
                | Kind::MapIter { .. }
                | Kind::StrIter { .. }
                | Kind::ListIter { .. } => true,
                _ => {
                    self.has_program_getter(*id, SYM_ITERATOR)
                        || !self.get_obj(*id, SYM_ITERATOR).is_nullish()
                }
            },
            _ => false,
        }
    }

    /// How the reference names a value in a data error: `a data object`, `a function`, `null`, `a Date`.
    pub fn describe_data(&self, v: &Value) -> String {
        crate::builtins::describe_value(self, v)
    }

    pub fn not_iterable(&mut self, v: &Value, ctx: u8) -> Value {
        use crate::bytecode::{ITER_DELEGATE, ITER_DESTRUCTURE, ITER_FOR_AWAIT, ITER_SPREAD};
        match ctx {
            ITER_DESTRUCTURE => {
                self.type_error("Array destructuring requires a supported iterable value.")
            }
            ITER_DELEGATE => self.type_error("yield* requires a compatible iterable value."),
            ITER_SPREAD => self.type_error("Spread requires a synchronous iterable."),
            _ => {
                let what = if ctx == ITER_FOR_AWAIT {
                    "for await...of"
                } else {
                    "for...of"
                };
                let d = self.describe_data(v);
                self.invalid_data(&format!("{what} requires an iterable value, received {d}."))
            }
        }
    }

    #[inline(never)]
    pub fn get_iterator(&mut self, v: &Value) -> Res {
        let proto = self.realm.iter_proto;
        match v {
            Value::Obj(id) => {
                if let Kind::Arguments(_) = self.heap[*id as usize].kind
                    && self.arrays_walked
                {
                    // Like the reference: the values of its enumerable own keys when iteration starts.
                    let items: std::sync::Arc<[Value]> =
                        self.own_entries(*id).into_iter().map(|(_, v)| v).collect();
                    let it = Kind::ListIter { items, pos: 0 };
                    return Ok(Value::Obj(self.alloc(Obj::new(Some(proto), it))));
                }
                let kind = match &self.heap[*id as usize].kind {
                    Kind::Array(_) if self.array_walked(*id) => Some(Kind::ArrayIter {
                        target: *id,
                        pos: 0,
                        kind: IterKind::Values,
                    }),
                    Kind::Map(_) => Some(Kind::MapIter {
                        target: *id,
                        pos: 0,
                        kind: IterKind::Entries,
                    }),
                    Kind::Set(_) => Some(Kind::MapIter {
                        target: *id,
                        pos: 0,
                        kind: IterKind::Values,
                    }),
                    Kind::Generator(_)
                    | Kind::ArrayIter { .. }
                    | Kind::MapIter { .. }
                    | Kind::StrIter { .. }
                    | Kind::ListIter { .. } => return Ok(*v),
                    _ => None,
                };
                if let Some(k) = kind {
                    return Ok(Value::Obj(self.alloc(Obj::new(Some(proto), k))));
                }
                let f = self.get_calling(*id, SYM_ITERATOR)?;
                if !f.is_nullish() {
                    return self.open_with(&f, v);
                }
            }
            Value::Str(s) => {
                return Ok(Value::Obj(
                    self.alloc(Obj::new(Some(proto), Kind::StrIter { s: *s, pos: 0 })),
                ));
            }
            _ => {}
        }
        // Where the reference iterates in its prelude, a value with no iterator fails its `for...of`.
        Err(self.not_iterable(v, crate::bytecode::ITER_FOR_OF))
    }

    /// A `yield*` step on an iterator the VM runs itself, as a value and a done flag: `Ok(None)` for any other
    /// iterator, `Ok(Some(None))` when it lacks the `throw` or `return` method asked for. A suspended generator is
    /// resumed in a frame (`Vm::resume_delegate_by_frame`), which hands its answer to the instruction itself: the
    /// caller sees `Vm::entered`.
    #[inline(never)]
    pub fn sync_delegate_step(
        &mut self,
        it: Value,
        kind: u8,
        received: Value,
    ) -> Result<Option<Option<(Value, bool)>>, Value> {
        let Value::Obj(id) = it else { return Ok(None) };
        match &self.heap[id as usize].kind {
            Kind::Generator(state) => {
                let mode = match kind {
                    REQ_NEXT => 0,
                    REQ_RETURN => 1,
                    _ => 2,
                };
                // The reference's `throw` or `return` here is the generator's native method, which costs fifty
                // unless it throws before the body runs (a running generator, or a finished one asked to throw).
                // `next` was charged by the caller.
                let charged = kind != REQ_NEXT;
                if matches!(state, GenState::Suspended(_)) {
                    if charged {
                        self.fuel(NATIVE_FUEL);
                    }
                    self.resume_delegate_by_frame(id, mode, received)?;
                    return Ok(Some(Some((Value::Undef, false))));
                }
                let step = self.resume_generator(id, mode, received)?;
                if charged {
                    self.fuel(NATIVE_FUEL);
                }
                Ok(Some(Some(step)))
            }
            // An iterator over an array is stepped by its `next` once the protector is cleared (see `Vm::guard`).
            Kind::ArrayIter { .. } if !self.arrays_walked => Ok(None),
            Kind::ArrayIter { .. }
            | Kind::MapIter { .. }
            | Kind::StrIter { .. }
            | Kind::ListIter { .. }
            | Kind::ExoticIter { .. } => {
                if kind != REQ_NEXT {
                    return Ok(Some(None));
                }
                Ok(Some(Some(match self.iter_step(&it)? {
                    Some(v) => (v, false),
                    None => (Value::Undef, true),
                })))
            }
            _ => Ok(None),
        }
    }

    /// Calls an iterator's `next`, `throw` or `return` for `yield*` or `for await`, returning its result; `None` when
    /// `throw` or `return` is missing. A method of the program's is called by a frame, which pushes the result for
    /// the instruction itself: the caller sees `Vm::entered`.
    #[inline(never)]
    pub fn delegate_call(
        &mut self,
        it: Value,
        kind: u8,
        arg: Option<Value>,
        cached_next: Value,
        missing: u32,
    ) -> Result<Option<Value>, Value> {
        if let Value::Obj(id) = it
            && let Kind::AsyncFromSync { sync, next } = self.heap[id as usize].kind
        {
            // The adapter's `throw` and `return` are natives, each called for fifty (`next` was charged by the caller).
            if kind != REQ_NEXT {
                self.fuel(NATIVE_FUEL);
            }
            return self
                .async_from_sync_call(sync, next.get(), kind, arg)
                .map(Some);
        }
        let m = if kind == REQ_NEXT && !cached_next.is_nullish() {
            cached_next
        } else {
            let name = self.request_name(kind);
            // A program getter is called from a frame, which takes the method as below.
            if let Some(entered) = self.method_by_call(it, name, kind, arg, false, missing) {
                entered?;
                return Ok(Some(Value::Undef));
            }
            self.get_calling_value(&it, name)?
        };
        if kind != REQ_NEXT && m.is_nullish() {
            return Ok(None);
        }
        if kind != REQ_NEXT && !self.is_callable(&m) {
            let name = self.request_name(kind);
            let name = self.atoms.text(name).to_owned();
            return Err(self.type_error(&format!("Iterator {name} must be a function.")));
        }
        if self.calls_program(&m) {
            self.delegate_by_call(m, it, arg)?;
            return Ok(Some(Value::Undef));
        }
        // A native `throw` or `return` costs fifty, before an async generator's body it resumes runs.
        if kind != REQ_NEXT {
            self.fuel(NATIVE_FUEL);
        }
        let args: &[Value] = match &arg {
            Some(a) => std::slice::from_ref(a),
            None => &[],
        };
        self.call(&m, it, args).map(Some)
    }

    /// Whether a call of `f` as bytecode makes it runs a closure (through any bound functions), which costs one
    /// unit rather than a native's fifty.
    #[inline]
    pub(crate) fn calls_closure(&self, f: &Value) -> bool {
        let mut f = *f;
        while let Value::Obj(id) = f {
            match &self.heap[id as usize].kind {
                Kind::Closure(_) => return true,
                Kind::Bound(b) => f = b.0,
                _ => return false,
            }
        }
        false
    }

    pub(crate) fn request_name(&mut self, kind: u8) -> Atom {
        match kind {
            REQ_NEXT => self.names.next,
            REQ_RETURN => self.names.return_,
            _ => self.atoms.intern_static("throw"),
        }
    }

    /// The `value` and `done` of the result of an iterator's `next`, `throw` or `return` (`REQ_*`), which must be
    /// an object.
    pub fn iter_result_parts(&mut self, r: &Value, kind: u8) -> Result<(Value, bool), Value> {
        let Value::Obj(rid) = r else {
            let name = self.request_name(kind);
            let name = self.atoms.text(name).to_owned();
            return Err(self.type_error(&format!("Iterator {name}() result must be an object.")));
        };
        let (dk, vk) = (self.names.done, self.names.value);
        let d = self.get_calling(*rid, dk)?;
        // A labeled `done` decides when the iteration ends (`label_vm.rs`).
        if_labels! {
            let d = self.done_labeled(d)?;
        }
        let done = self.truthy(&d);
        Ok((self.get_calling(*rid, vk)?, done))
    }

    /// GetIterator for `for await` (`ITER_FOR_AWAIT`) or an async generator's `yield*` (`ITER_DELEGATE`), with the
    /// async hint: `[Symbol.asyncIterator]()`, or the sync iterator adapted. A method of the program's is called by a
    /// frame, which writes the instruction's iterator record in `slot` itself: the caller sees `Vm::entered`.
    #[inline(never)]
    pub fn get_async_iterator(&mut self, v: &Value, ctx: u8, slot: u32) -> Res {
        if_labels! {
            if let Value::Lbl(_) = v {
                return self.open_async_labeled(v, ctx, slot);
            }
        }
        if let Value::Obj(id) = v {
            // A program getter is called from the frame, which opens with what it gives.
            if self.has_program_getter(*id, SYM_ASYNC_ITERATOR) {
                return self.open_async_by_getter(*v, slot, ctx);
            }
            let f = self.get_obj(*id, SYM_ASYNC_ITERATOR);
            if !f.is_nullish() {
                if self.calls_program(&f) {
                    return self.open_async_by_call(f, *v, slot, None);
                }
                return self.open_async_native(&f, v);
            }
        }
        match self.open_sync_for_async(v, ctx)? {
            Ok(it) => Ok(it),
            Err((method, open)) => self.open_async_by_call(method, *v, slot, Some(open)),
        }
    }

    /// `[Symbol.asyncIterator]` of the host's or the VM's, called as the reference's bytecode calls it.
    pub(crate) fn open_async_native(&mut self, f: &Value, v: &Value) -> Res {
        let it = self.open_with(f, v)?;
        if !self.is_closure(f) {
            self.fuel(NATIVE_FUEL);
        }
        Ok(it)
    }

    /// `GetAsyncIter` with no `[Symbol.asyncIterator]`: the sync iterator, adapted, or `Err` with the program's
    /// `[Symbol.iterator]` method to call from a frame and the open's fuel.
    pub(crate) fn open_sync_for_async(
        &mut self,
        v: &Value,
        ctx: u8,
    ) -> Result<Result<Value, (Value, i32)>, Value> {
        // Anything but a value the reference walks itself it opens in its internal bytecode
        // (`$vmOpenSyncForAsync`), entered for one unit, which calls the `Symbol.iterator` method.
        let open = self.open_fuel(v, ITER_FOR_OF);
        if !self.walks(v) && self.is_iterable(v) {
            self.fuel(1);
        }
        if self.is_iterable(v)
            && let Some(method) = self.program_iterator_method(v)
        {
            let method = method?;
            if self.calls_program(&method) {
                return Ok(Err((method, open)));
            }
        }
        let Value::Obj(sync) = self.get_iterator_in(v, ctx)? else {
            return Err(self.type_error("Iterator method result must be an object."));
        };
        self.fuel(open);
        let next = self.record_next_of(v, &Value::Obj(sync))?;
        let proto = self.realm.async_from_sync_proto;
        Ok(Ok(Value::Obj(self.alloc(Obj::new(
            Some(proto),
            Kind::AsyncFromSync {
                sync,
                next: Slot::pack(next),
            },
        )))))
    }

    /// The promise of an async-from-sync iterator's `next`, `throw` or `return`. A step that calls the program or
    /// resumes a generator is taken by a frame (`Vm::adapt_by_frame`), which hands the promise to the instruction
    /// itself: the caller sees `Vm::entered`.
    fn async_from_sync_call(&mut self, sync: Id, next: Value, kind: u8, arg: Option<Value>) -> Res {
        let made = self.new_promise();
        let sv = Value::Obj(sync);
        let step = match kind {
            REQ_NEXT => self.sync_step(made, sync, arg, next),
            _ => {
                let name = self.request_name(kind);
                let m = self.get_calling(sync, name)?;
                if m.is_nullish() {
                    if kind == REQ_RETURN {
                        let r = self.iter_result(arg.unwrap_or_default(), true);
                        self.resolve_promise(made, r);
                        return Ok(Value::Obj(made));
                    }
                    let rk = self.names.return_;
                    let generator = matches!(
                        self.heap[sync as usize].kind,
                        Kind::Generator(GenState::Suspended(_))
                    );
                    let ret = match self.heap[sync as usize].kind {
                        // A suspended generator closes through its own `return`, from a frame, for nothing.
                        Kind::Generator(GenState::Suspended(_)) => self.get_obj(sync, rk),
                        Kind::Generator(_)
                        | Kind::ArrayIter { .. }
                        | Kind::MapIter { .. }
                        | Kind::StrIter { .. }
                        | Kind::ListIter { .. } => Value::Undef,
                        _ => self.get_obj(sync, rk),
                    };
                    let closed = if generator || self.calls_program(&ret) {
                        match self.adapt_by_frame(BY_CLOSE, made, sync, kind, None, ret) {
                            Ok(_) => return Ok(Value::Undef),
                            Err(e) => Err(e),
                        }
                    } else {
                        self.iter_close(&sv)
                    };
                    let e = match closed {
                        Err(e) => e,
                        Ok(()) => self.type_error(
                            "The delegated iterator does not provide a throw() method.",
                        ),
                    };
                    self.reject(made, e);
                    return Ok(Value::Obj(made));
                }
                if self.calls_program(&m) {
                    self.adapt_by_frame(BY_UNCOUNTED, made, sync, kind, arg, m)
                        .map(|_| None)
                } else if matches!(
                    self.heap[sync as usize].kind,
                    Kind::Generator(GenState::Suspended(_))
                ) {
                    // A generator's own method runs its body: from a frame, as bytecode calls it.
                    self.adapt_by_frame(BY_COUNTED, made, sync, kind, arg, m)
                        .map(|_| None)
                } else {
                    let args: &[Value] = match &arg {
                        Some(a) => std::slice::from_ref(a),
                        None => &[],
                    };
                    // `$vmAsyncFromSync` calls it as bytecode calls it.
                    self.call_counted(&m, sv, args)
                        .and_then(|r| self.iter_result_parts(&r, kind))
                        .map(Some)
                }
            }
        };
        let Some(step) = step.transpose() else {
            return Ok(Value::Undef);
        };
        self.settle_from_sync(made, sync, kind, step)?;
        Ok(Value::Obj(made))
    }

    /// One `next` on a sync iterator, as a value and a done flag, or `None` once a frame takes it for the promise
    /// `made` (a call of the program's `next`, a generator resumed). The reference's `$vmAsyncFromSync` calls it as
    /// bytecode calls it, except on an iterator it walks itself: a generator's or helper's native `next` costs its
    /// fifty before the body runs.
    fn sync_step(
        &mut self,
        made: Id,
        sync: Id,
        arg: Option<Value>,
        next: Value,
    ) -> Result<Option<(Value, bool)>, Value> {
        let it = Value::Obj(sync);
        let generator = matches!(
            self.heap[sync as usize].kind,
            Kind::Generator(_) | Kind::IterHelper(_)
        );
        if generator {
            self.fuel(NATIVE_FUEL);
        }
        if next.is_nullish() {
            if matches!(
                self.heap[sync as usize].kind,
                Kind::Generator(GenState::Suspended(_))
            ) {
                self.adapt_by_frame(BY_RESUME, made, sync, REQ_NEXT, arg, Value::Undef)?;
                return Ok(None);
            }
            if let Some(Some(step)) =
                self.sync_delegate_step(it, REQ_NEXT, arg.unwrap_or_default())?
            {
                return Ok(Some(step));
            }
        }
        let m = if next.is_nullish() {
            let nk = self.names.next;
            self.get_calling_value(&it, nk)?
        } else {
            next
        };
        if self.calls_program(&m) {
            let how = if generator { BY_UNCOUNTED } else { BY_COUNTED };
            self.adapt_by_frame(how, made, sync, REQ_NEXT, arg, m)?;
            return Ok(None);
        }
        let args: &[Value] = match &arg {
            Some(a) => std::slice::from_ref(a),
            None => &[],
        };
        let r = if generator {
            self.call(&m, it, args)?
        } else {
            self.call_counted(&m, it, args)?
        };
        self.iter_result_parts(&r, REQ_NEXT).map(Some)
    }

    /// Starts closing an async iterator: the result of its `return()`, or `None` when it has none. A `return` of the
    /// program's is called by a frame, which pushes the result for the instruction itself: the caller sees
    /// `Vm::entered`.
    #[inline(never)]
    pub fn async_close(&mut self, it: Value, skip: u32) -> Result<Option<Value>, Value> {
        match it {
            Value::Undef | Value::Null => Ok(None),
            Value::Obj(id)
                if !matches!(self.heap[id as usize].kind, Kind::AsyncFromSync { .. }) =>
            {
                let rk = self.names.return_;
                if let Some(entered) = self.method_by_call(it, rk, REQ_RETURN, None, true, skip) {
                    entered?;
                    return Ok(Some(Value::Undef));
                }
                let m = self.get_calling_value(&it, rk)?;
                if m.is_nullish() {
                    return Ok(None);
                }
                if !self.is_callable(&m) {
                    return Err(self.type_error("Iterator return must be a function."));
                }
                if self.calls_program(&m) {
                    self.delegate_by_call(m, it, None)?;
                    return Ok(Some(Value::Undef));
                }
                // The reference calls it as bytecode calls it.
                self.call_counted(&m, it, &[]).map(Some)
            }
            _ => self.delegate_call(it, REQ_RETURN, None, Value::Undef, 0),
        }
    }

    #[inline(never)]
    pub fn iter_step(&mut self, it: &Value) -> Result<Option<Value>, Value> {
        self.iter_step_with(it, Value::Undef)
    }

    /// The `next` method of an iterator the VM does not run itself, read once when it opens, as iterator records
    /// keep it; `Undef` for any other iterator.
    pub fn record_next(&mut self, it: &Value) -> Res {
        let Value::Obj(id) = it else {
            return Ok(Value::Undef);
        };
        match self.heap[*id as usize].kind {
            Kind::ArrayIter { .. }
            | Kind::MapIter { .. }
            | Kind::StrIter { .. }
            | Kind::ListIter { .. }
            | Kind::ExoticIter { .. }
            | Kind::Generator(_)
            | Kind::AsyncFromSync { .. } => Ok(Value::Undef),
            _ => {
                let next = self.names.next;
                self.get_calling_value(it, next)
            }
        }
    }

    /// One iterator step, calling `next` (when not `Undef`) instead of reading the iterator's `next` again. A built-in
    /// iterator is stepped directly only when its record keeps no `next` (see `Vm::record_next_of`).
    #[inline(never)]
    pub fn iter_step_with(&mut self, it: &Value, next: Value) -> Result<Option<Value>, Value> {
        let Value::Obj(id) = it else {
            if_labels! {
                if let Value::Lbl(_) = it {
                    return self.iter_step_labeled(it, next);
                }
            }
            return Ok(None);
        };
        let id = *id;
        let direct = next.is_nullish();
        match &self.heap[id as usize].kind {
            Kind::ArrayIter { target, pos, kind } if direct => {
                let (target, pos, kind) = (*target, *pos as usize, *kind);
                let item = match &self.heap[target as usize].kind {
                    Kind::Array(items) | Kind::Arguments(items) => items
                        .get(pos)
                        .map(|&s| if s.is_uninit() { Value::Undef } else { s.get() }),
                    _ => None,
                };
                let item = match item {
                    None if self.heap[target as usize].flags & SPARSE != 0
                        && pos < self.array_len(target) =>
                    {
                        Some(self.inherited_elem(target, pos).unwrap_or_default())
                    }
                    item => item,
                };
                let step = if item.is_some() { 1 } else { u32::MAX };
                if let Kind::ArrayIter { pos: p, .. } = &mut self.heap[id as usize].kind {
                    *p = p.saturating_add(step);
                }
                let Some(v) = item else { return Ok(None) };
                Ok(Some(match kind {
                    IterKind::Values => v,
                    IterKind::Keys => Value::Num(pos as f64),
                    IterKind::Entries => self.new_array_marked(vec![Value::Num(pos as f64), v]),
                }))
            }
            Kind::MapIter { target, pos, kind } if direct => {
                let (target, mut at, kind) = (*target, *pos, *kind);
                let entry = match &self.heap[target as usize].kind {
                    Kind::Map(m) => m.next_entry(&mut at),
                    Kind::Set(s) => s.next_entry(&mut at).map(|k| (k, k)),
                    _ => None,
                };
                if let Kind::MapIter { pos: p, .. } = &mut self.heap[id as usize].kind {
                    *p = if entry.is_some() { at } else { u64::MAX };
                }
                let Some((k, v)) = entry else { return Ok(None) };
                Ok(Some(match kind {
                    IterKind::Keys => k,
                    IterKind::Values => v,
                    IterKind::Entries => {
                        self.heap.mark_contained(k);
                        self.heap.mark_contained(v);
                        self.new_array_marked(vec![k, v])
                    }
                }))
            }
            Kind::StrIter { s, pos } if direct => {
                let p = *pos as usize;
                let Some(cp) = crate::strings::code_point_at(self.atoms.get(*s), p) else {
                    return Ok(None);
                };
                let step = cp.len() as u32;
                let v = match cp.as_bytes() {
                    [b] if *b < 128 => self.char_str(*b as u16),
                    _ => {
                        let cp = cp.to_owned();
                        self.string_val(cp)
                    }
                };
                if let Kind::StrIter { pos, .. } = &mut self.heap[id as usize].kind {
                    *pos += step;
                }
                Ok(Some(v))
            }
            Kind::ListIter { items, pos } if direct => {
                let v = items.get(*pos as usize).cloned();
                if v.is_some()
                    && let Kind::ListIter { pos, .. } = &mut self.heap[id as usize].kind
                {
                    *pos += 1;
                }
                Ok(v)
            }
            Kind::Generator(_) => {
                let (v, done) = self.resume_generator(id, 0, Value::Undef)?;
                Ok(if done { None } else { Some(v) })
            }
            _ => {
                let f = if next.is_nullish() {
                    let nk = self.names.next;
                    self.get_calling(id, nk)?
                } else {
                    next
                };
                // The reference steps its own iterators and helpers without a call; any other `next` is called as
                // bytecode calls it.
                let r = if match self.heap[id as usize].kind {
                    Kind::IterHelper(_) => true,
                    Kind::ExoticIter { .. } => direct,
                    _ => false,
                } {
                    self.call(&f, *it, &[])?
                } else {
                    self.call_counted(&f, *it, &[])?
                };
                let Value::Obj(rid) = r else {
                    return Err(self.type_error("Iterator next() result must be an object."));
                };
                let done = self.names.done;
                let d = self.get_calling(rid, done)?;
                if_labels! {
                    let d = self.done_labeled(d)?;
                }
                if self.truthy(&d) {
                    return Ok(None);
                }
                let value = self.names.value;
                Ok(Some(self.get_calling(rid, value)?))
            }
        }
    }

    #[inline(never)]
    pub fn iter_close(&mut self, it: &Value) -> Result<(), Value> {
        let Value::Obj(id) = it else {
            if_labels! {
                if let Value::Lbl(_) = it {
                    let inner = self.unlabel(it).0;
                    return self.iter_close(&inner);
                }
            }
            return Ok(());
        };
        let id = *id;
        match &self.heap[id as usize].kind {
            Kind::Generator(GenState::Suspended(_)) => {
                self.resume_generator(id, 1, Value::Undef)?;
                Ok(())
            }
            Kind::Generator(_)
            | Kind::ArrayIter { .. }
            | Kind::MapIter { .. }
            | Kind::StrIter { .. }
            | Kind::ListIter { .. } => Ok(()),
            _ => {
                let ret = self.names.return_;
                let f = self.get_calling(id, ret)?;
                if f.is_nullish() {
                    return Ok(());
                }
                if !self.is_callable(&f) {
                    return Err(self.type_error("Iterator return must be a function."));
                }
                let r = self.call(&f, *it, &[])?;
                if !matches!(r, Value::Obj(_)) {
                    return Err(self.type_error("Iterator return() result must be an object."));
                }
                Ok(())
            }
        }
    }
}

/// An array's items with each hole read as `undefined`, as spreading and iterating read them.
pub fn without_holes(items: &[Slot]) -> Vec<Value> {
    items
        .iter()
        .map(|&s| if s.is_uninit() { Value::Undef } else { s.get() })
        .collect()
}

/// An array's packed slots with each hole replaced by `Slot::UNDEF`.
pub(crate) fn without_holes_slots(items: &[Slot]) -> Vec<Slot> {
    let mut out = items.to_vec();
    for s in &mut out {
        if s.is_uninit() {
            *s = Slot::UNDEF;
        }
    }
    out
}

/// How the reference's host names one of its well-known symbols.
pub(crate) fn symbol_text(s: Atom) -> &'static str {
    match s {
        SYM_ITERATOR => "Symbol(Symbol.iterator)",
        SYM_ASYNC_ITERATOR => "Symbol(Symbol.asyncIterator)",
        SYM_TO_PRIMITIVE => "Symbol(Symbol.toPrimitive)",
        _ => "Symbol(Symbol.toStringTag)",
    }
}

/// A well-known symbol's key as a function's name shows it: `[Symbol.iterator]`.
pub(crate) fn symbol_shown(s: Atom) -> &'static str {
    match s {
        SYM_ITERATOR => "[Symbol.iterator]",
        SYM_ASYNC_ITERATOR => "[Symbol.asyncIterator]",
        SYM_TO_PRIMITIVE => "[Symbol.toPrimitive]",
        _ => "[Symbol.toStringTag]",
    }
}

#[cfg(all(test, feature = "compiler"))]
mod tests {
    #[test]
    fn shaped_spread_own_keys_entries_and_json_preserve_flags_and_order() {
        let rt = crate::Runtime::make();
        let mut session = rt
            .live_session("return undefined;", &crate::ProgramOptions::new())
            .unwrap();
        session
            .enter(|ctx| {
                let res = ctx
                    .eval_module(
                        r#"
                        // 1. Shaped object with non-enumerable, non-writable, and FIXED slots.
                        const src = { a: 1, b: 2 };
                        Object.defineProperty(src, "hidden", {
                            value: 99,
                            enumerable: false,
                            writable: true,
                            configurable: true,
                        });
                        Object.defineProperty(src, "fixed", {
                            value: 3,
                            enumerable: true,
                            writable: false,
                            configurable: false,
                        });
                        const spreadEmpty = { ...src };
                        const spreadNonEmpty = { pre: 0, ...src };
                        const { b, ...rest } = src;
                        const descFixed = Object.getOwnPropertyDescriptor(spreadEmpty, "fixed");
                        spreadEmpty.fixed = 30;
                        const deletedFixed = delete spreadEmpty.fixed;

                        // 2. Mixed integer-index keys + string keys preserve ECMA-262 order.
                        const mixed = { a: 1, "2": 20, b: 2, "0": 10, "1": 15 };
                        const mixedSpread = { ...mixed };
                        const mixedKeys = Object.keys(mixed);
                        const mixedEntries = Object.entries(mixed).map(([k, v]) => `${k}:${v}`);
                        const mixedJson = JSON.stringify(mixed);

                        // 3. Enumerable well-known symbol keys: omitted by keys/entries/JSON,
                        // copied after string keys by spread.
                        const withSym = { [Symbol.toStringTag]: "Tag", x: 1, y: 2 };
                        const symSpread = { ...withSym };
                        const symKeys = Object.keys(withSym);
                        const symEntries = Object.entries(withSym).map(([k]) => k);
                        const symJson = JSON.stringify(withSym);

                        // 4. Empty and Inline1 objects across keys/entries/spread/JSON.
                        const emptyObj = {};
                        const oneObj = { only: 42 };
                        const oneSpread = { ...oneObj };

                        return {
                            hiddenOmittedEmpty: !("hidden" in spreadEmpty),
                            hiddenOmittedNonEmpty: !("hidden" in spreadNonEmpty),
                            srcKeys: Object.keys(src).join(","),
                            srcEntries: Object.entries(src).map(([k, v]) => `${k}:${v}`).join(","),
                            srcJson: JSON.stringify(src),
                            spreadNonEmptyKeys: Object.keys(spreadNonEmpty).join(","),
                            restKeys: Object.keys(rest).join(","),
                            descWritable: descFixed.writable,
                            descEnumerable: descFixed.enumerable,
                            descConfigurable: descFixed.configurable,
                            deletedFixed,
                            mixedKeys: mixedKeys.join(","),
                            mixedSpreadKeys: Object.keys(mixedSpread).join(","),
                            mixedEntries: mixedEntries.join(","),
                            mixedJson,
                            symKeys: symKeys.join(","),
                            symEntries: symEntries.join(","),
                            symJson,
                            symCopied: symSpread[Symbol.toStringTag],
                            symSpreadKeys: Object.keys(symSpread).join(","),
                            emptyJson: JSON.stringify(emptyObj),
                            emptyKeysLen: Object.keys(emptyObj).length,
                            oneSpreadOnly: oneSpread.only,
                            oneKeys: Object.keys(oneObj).join(","),
                            oneJson: JSON.stringify(oneObj),
                        };
                        "#,
                        "shaped_ops.js",
                    )
                    .unwrap();

                fn check_bool<'a>(
                    ctx: &mut crate::HostCtx<'a>,
                    res: crate::Val<'a>,
                    k: &str,
                    expected: bool,
                ) {
                    assert_eq!(ctx.get(res, k).unwrap().as_bool(), Some(expected), "{k}");
                }
                fn check_str<'a>(
                    ctx: &mut crate::HostCtx<'a>,
                    res: crate::Val<'a>,
                    k: &str,
                    expected: &str,
                ) {
                    let v = ctx.get(res, k).unwrap();
                    assert_eq!(ctx.text(v).as_deref(), Some(expected), "{k}");
                }

                check_bool(ctx, res, "hiddenOmittedEmpty", true);
                check_bool(ctx, res, "hiddenOmittedNonEmpty", true);
                check_str(ctx, res, "srcKeys", "a,b,fixed");
                check_str(ctx, res, "srcEntries", "a:1,b:2,fixed:3");
                check_str(ctx, res, "srcJson", r#"{"a":1,"b":2,"fixed":3}"#);
                check_str(ctx, res, "spreadNonEmptyKeys", "pre,a,b,fixed");
                check_str(ctx, res, "restKeys", "a,fixed");
                check_bool(ctx, res, "descWritable", true);
                check_bool(ctx, res, "descEnumerable", true);
                check_bool(ctx, res, "descConfigurable", true);
                check_bool(ctx, res, "deletedFixed", true);
                check_str(ctx, res, "mixedKeys", "0,1,2,a,b");
                check_str(ctx, res, "mixedSpreadKeys", "0,1,2,a,b");
                check_str(ctx, res, "mixedEntries", "0:10,1:15,2:20,a:1,b:2");
                check_str(
                    ctx,
                    res,
                    "mixedJson",
                    r#"{"0":10,"1":15,"2":20,"a":1,"b":2}"#,
                );
                check_str(ctx, res, "symKeys", "x,y");
                check_str(ctx, res, "symEntries", "x,y");
                check_str(ctx, res, "symJson", r#"{"x":1,"y":2}"#);
                check_str(ctx, res, "symCopied", "Tag");
                check_str(ctx, res, "symSpreadKeys", "x,y");
                check_str(ctx, res, "emptyJson", "{}");
                assert_eq!(ctx.get(res, "emptyKeysLen").unwrap().as_f64(), Some(0.0));
                assert_eq!(ctx.get(res, "oneSpreadOnly").unwrap().as_f64(), Some(42.0));
                check_str(ctx, res, "oneKeys", "only");
                check_str(ctx, res, "oneJson", r#"{"only":42}"#);
            })
            .unwrap();
    }
}
