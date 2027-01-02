//! String, Number and Math.

use super::fuel::{self, Conversions};
use super::{arg, regexp, to_index};
use crate::HostString;
use crate::object::*;
use crate::ops::{Hint, MAX_STRING_LEN};
use crate::strings::{StrId, StrRef};
use crate::value::{
    Id, Slot, Value, is_js_whitespace, num_to_fixed, num_to_string, to_integer, to_uint32,
};
use crate::vm::{Res, Vm};

pub fn setup(vm: &mut Vm) {
    let sp = vm.realm.string_proto;
    let string = vm.ctor("String", 1, string_ctor, sp, Value::Undef);
    vm.methods(
        string,
        &[
            ("fromCharCode", 1, string_from_char_code),
            ("fromCodePoint", 1, string_from_code_point),
            ("raw", 1, string_raw),
        ],
    );
    vm.methods(
        sp,
        &[
            ("toString", 0, s_to_string),
            ("valueOf", 0, s_to_string),
            ("toLowerCase", 0, s_to_lower),
            ("toUpperCase", 0, s_to_upper),
            ("toLocaleLowerCase", 0, s_to_lower),
            ("toLocaleUpperCase", 0, s_to_upper),
            ("trim", 0, s_trim),
            ("trimStart", 0, s_trim_start),
            ("trimLeft", 0, s_trim_start),
            ("trimEnd", 0, s_trim_end),
            ("trimRight", 0, s_trim_end),
            ("localeCompare", 1, s_locale_compare),
            ("normalize", 0, s_normalize),
            ("split", 2, s_split),
            ("slice", 2, s_slice),
            ("includes", 1, s_includes),
            ("startsWith", 1, s_starts_with),
            ("endsWith", 1, s_ends_with),
            ("indexOf", 1, s_index_of),
            ("lastIndexOf", 1, s_last_index_of),
            ("replace", 2, s_replace),
            ("replaceAll", 2, s_replace_all),
            ("match", 1, s_match),
            ("matchAll", 1, s_match_all),
            ("search", 1, s_search),
            ("repeat", 1, s_repeat),
            ("padStart", 2, s_pad_start),
            ("padEnd", 2, s_pad_end),
            ("charAt", 1, s_char_at),
            ("at", 1, s_at),
            ("substring", 2, s_substring),
            ("substr", 2, s_substr),
            ("isWellFormed", 0, s_is_well_formed),
            ("toWellFormed", 0, s_to_well_formed),
        ],
    );
    vm.fast_method(sp, "charCodeAt", 1, s_char_code_at, FastMath::StrCharCodeAt);
    vm.methods(
        sp,
        &[("codePointAt", 1, s_code_point_at), ("concat", 1, s_concat)],
    );
    let iter = vm.native_fn("[Symbol.iterator]", 0, s_iterator, Value::Undef);
    vm.define_hidden(sp, SYM_ITERATOR, iter);

    let np = vm.realm.number_proto;
    let number = vm.ctor("Number", 1, number_ctor, np, Value::Undef);
    for (name, v) in [
        ("MAX_SAFE_INTEGER", 9007199254740991.0),
        ("MIN_SAFE_INTEGER", -9007199254740991.0),
        ("MAX_VALUE", f64::MAX),
        ("MIN_VALUE", 5e-324),
        ("EPSILON", f64::EPSILON),
        ("NaN", f64::NAN),
        ("POSITIVE_INFINITY", f64::INFINITY),
        ("NEGATIVE_INFINITY", f64::NEG_INFINITY),
    ] {
        vm.constant(number, name, Value::Num(v));
    }
    vm.methods(
        number,
        &[
            ("isInteger", 1, n_is_integer),
            ("isFinite", 1, n_is_finite),
            ("isNaN", 1, n_is_nan),
            ("isSafeInteger", 1, n_is_safe_integer),
            ("parseInt", 2, super::object::global_parse_int),
            ("parseFloat", 1, super::object::global_parse_float),
        ],
    );
    vm.methods(
        np,
        &[
            ("toFixed", 1, n_to_fixed),
            ("toLocaleString", 0, n_to_locale_string),
            ("toExponential", 1, n_to_exponential),
            ("toPrecision", 1, n_to_precision),
            ("toString", 1, n_to_string),
            ("valueOf", 0, n_value_of),
        ],
    );

    let math = vm.new_object();
    vm.realm.std.math = math;
    for (name, v) in [
        ("PI", std::f64::consts::PI),
        ("E", std::f64::consts::E),
        ("LN2", std::f64::consts::LN_2),
        ("LN10", std::f64::consts::LN_10),
        ("LOG2E", std::f64::consts::LOG2_E),
        ("LOG10E", std::f64::consts::LOG10_E),
        ("SQRT2", std::f64::consts::SQRT_2),
        ("SQRT1_2", std::f64::consts::FRAC_1_SQRT_2),
    ] {
        vm.constant(math, name, Value::Num(v));
    }
    for &(name, len, f) in &[
        ("random", 0, m_random as crate::vm::NativeFn),
        ("max", 2, m_max),
        ("min", 2, m_min),
        ("hypot", 2, m_hypot),
        ("abs", 1, m_abs),
        ("acos", 1, m_acos),
        ("acosh", 1, m_acosh),
        ("asin", 1, m_asin),
        ("asinh", 1, m_asinh),
        ("atan", 1, m_atan),
        ("atan2", 2, m_atan2),
        ("atanh", 1, m_atanh),
        ("floor", 1, m_floor),
        ("ceil", 1, m_ceil),
        ("round", 1, m_round),
        ("trunc", 1, m_trunc),
        ("sign", 1, m_sign),
        ("sqrt", 1, m_sqrt),
        ("cbrt", 1, m_cbrt),
        ("pow", 2, m_pow),
        ("cos", 1, m_cos),
        ("cosh", 1, m_cosh),
        ("sin", 1, m_sin),
        ("sinh", 1, m_sinh),
        ("tan", 1, m_tan),
        ("tanh", 1, m_tanh),
        ("log", 1, m_log),
        ("log2", 1, m_log2),
        ("log10", 1, m_log10),
        ("log1p", 1, m_log1p),
        ("exp", 1, m_exp),
        ("expm1", 1, m_expm1),
        ("f16round", 1, m_f16round),
        ("fround", 1, m_fround),
        ("clz32", 1, m_clz32),
        ("imul", 2, m_imul),
        ("sumPrecise", 1, m_sum_precise),
    ] {
        vm.fast_method(math, name, len, f, fast_math_of(f));
    }
    vm.global("Math", Value::Obj(math));
}

/// The receiver's text; null and undefined fail with the method's name, as the reference's `simple` does.
fn this_str(vm: &mut Vm, this: &Value, callee: Id) -> Result<StrId, Value> {
    match this {
        Value::Str(s) => Ok(*s),
        Value::Undef | Value::Null => {
            let name = match vm.heap[callee as usize].kind {
                Kind::Native { name, .. } => vm.atoms.text(name).to_owned(),
                _ => String::new(),
            };
            Err(vm.type_error(&format!(
                "String.prototype.{name} called on null or undefined."
            )))
        }
        v => vm.string_of(v),
    }
}

/// The reference's `simple` for a `String.prototype` method: the receiver (with the string hint) and the arguments
/// the method reads (`hints`, one each) are one list of conversions (see `fuel::Conversions`), after the receiver's
/// null check and before `body` runs on the receiver's text and the arguments.
fn simple(
    vm: &mut Vm,
    callee: Id,
    this: Value,
    args: &[Value],
    hints: &[Hint],
    body: impl FnOnce(&mut Vm, &mut Conversions, StrId, &[Value]) -> Res,
) -> Res {
    let n = hints.len().min(args.len());
    let mut c = Conversions::default();
    if !matches!(this, Value::Obj(_)) && !args[..n].iter().any(|v| matches!(v, Value::Obj(_))) {
        let s = this_str(vm, &this, callee)?;
        let r = body(vm, &mut c, s, args);
        return c.finish(vm, r);
    }
    if this.is_nullish() {
        this_str(vm, &this, callee)?;
    }
    let mut list = Vec::with_capacity(args.len() + 1);
    list.push(this);
    list.extend_from_slice(&args[..n]);
    let mut kinds = Vec::with_capacity(n + 1);
    kinds.push(Hint::String);
    kinds.extend_from_slice(&hints[..n]);
    c.convert(vm, &kinds, &mut list, false)?;
    let s = this_str(vm, &list[0], callee)?;
    list.remove(0);
    list.extend_from_slice(&args[n..]);
    let r = body(vm, &mut c, s, &list);
    c.finish(vm, r)
}

/// The reference's `str`: argument `i` as text, once it is data (see `data_arg`).
fn arg_str(vm: &mut Vm, name: &str, args: &[Value], i: usize) -> Result<StrId, Value> {
    let v = data_arg(vm, name, args, i)?;
    vm.string_of(&v)
}

/// The reference's `requireDataArgument`: an argument a `String` method reads that is still a promise or a namespace
/// once the receiver and the arguments converted (conversion keeps both) is not data.
fn data_arg(vm: &mut Vm, name: &str, args: &[Value], i: usize) -> Res {
    let v = arg(args, i);
    if vm.is_opaque_operand(&v) {
        return Err(vm.invalid_data(&format!(
            "String.{name} expects argument {} to be a data value.",
            i + 1
        )));
    }
    Ok(v)
}

fn string_ctor(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    if let Value::Uninit = this {
        return Err(vm.type_error(
            "new String(...) is not supported; call String(...) without new instead.",
        ));
    }
    if args.is_empty() {
        return Ok(vm.static_str(""));
    }
    fuel::with_primitives(vm, &[Hint::String], [args[0]], false, |vm, [v]| {
        Ok(Value::Str(vm.string_of(&v)?))
    })
}

fn string_from_char_code(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    if args.len() == 1
        && let Value::Num(n) = args[0]
    {
        let c = (to_uint32(n) & 0xffff) as u16;
        return Ok(vm.char_str(c));
    }
    // Each argument converts without consulting its own methods (the reference's `coerceToNumber`).
    let mut units = Vec::with_capacity(args.len());
    for a in args {
        units.push((to_uint32(super::builtin_number(vm, a)?) & 0xffff) as u16);
    }
    Ok(Value::Str(vm.atoms.alloc_units(&units)))
}

fn string_raw(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    // Program getters on the template are read ahead (`Vm::with_reads`).
    let parts = vm.reading(|vm| raw_parts(vm, args))?;
    fuel::with_primitive_list(vm, &[Hint::String], &parts, true, |vm, parts| {
        let mut out = String::new();
        for p in parts {
            let t = vm.string_of(p)?;
            out.push_str(vm.text(t));
        }
        if out.encode_utf16().count() > MAX_STRING_LEN {
            return Err(vm.range_error("Invalid string length"));
        }
        Ok(vm.string_val(out))
    })
}

/// `String.raw`'s literals, each followed by its substitution but the last.
fn raw_parts(vm: &mut Vm, args: &[Value]) -> Result<Vec<Value>, Value> {
    let template = arg(args, 0);
    let raw = match template {
        Value::Obj(id) if !vm.is_namespace(id) => {
            let k = vm.atoms.intern_static("raw");
            vm.get_obj(id, k)
        }
        _ => Value::Undef,
    };
    // Like other array-likes, a string raw reads its code units.
    let raw = match raw {
        Value::Str(s) => {
            let n = vm.atoms.sref(s).len16();
            let units = (0..n)
                .map(|i| match vm.atoms.sref(s).code_unit(i) {
                    Some(c) => vm.char_str(c),
                    None => Value::Undef,
                })
                .collect();
            vm.new_array(units)
        }
        raw => raw,
    };
    if !matches!(raw, Value::Obj(_)) {
        return Err(vm.type_error("String.raw expects a template object with a raw array."));
    }
    let lk = vm.names.length;
    let len = vm.get(&raw, lk)?;
    let count = to_integer(vm.number_of(&len)?).max(0.0);
    if count > vm.gc.max_array_len as f64 {
        return Err(vm.range_error("Invalid array length"));
    }
    let count = count as usize;
    let mut parts = Vec::with_capacity(count * 2);
    for i in 0..count {
        parts.push(vm.get_elem(&raw, &Value::Num(i as f64))?);
        if i + 1 < count && i + 1 < args.len() {
            parts.push(args[i + 1]);
        }
    }
    Ok(parts)
}

fn string_from_code_point(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    // Each argument converts without consulting its own methods (the reference's `coerceToNumber`).
    let mut out = String::new();
    for a in args {
        let n = super::builtin_number(vm, a)?;
        match char::from_u32(n as u32) {
            Some(c) if n.fract() == 0.0 && n >= 0.0 => out.push(c),
            // The reference's host words every invalid code point alike.
            _ => {
                return Err(
                    vm.range_error("Arguments contain a value that is out of range of code points")
                );
            }
        }
    }
    Ok(vm.string_val(crate::strings::external_text(out)))
}

fn pos_arg(vm: &mut Vm, name: &str, args: &[Value], i: usize) -> Result<f64, Value> {
    let v = data_arg(vm, name, args, i)?;
    Ok(to_integer(vm.number_of(&v)?))
}

fn s_char_at(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[Hint::Number], |vm, _, s, args| {
        let i = pos_arg(vm, "charAt", args, 0)?;
        let c = if i < 0.0 {
            None
        } else {
            vm.atoms.sref(s).code_unit(i as usize)
        };
        Ok(match c {
            Some(c) => vm.char_str(c),
            None => vm.static_str(""),
        })
    })
}

fn s_char_code_at(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[Hint::Number], |vm, _, s, args| {
        let i = pos_arg(vm, "charCodeAt", args, 0)?;
        if i < 0.0 {
            return Ok(Value::Num(f64::NAN));
        }
        Ok(Value::Num(
            vm.atoms
                .sref(s)
                .code_unit(i as usize)
                .map(|c| c as f64)
                .unwrap_or(f64::NAN),
        ))
    })
}

fn s_code_point_at(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[Hint::Number], |vm, _, s, args| {
        let i = pos_arg(vm, "codePointAt", args, 0)?;
        let units = vm.atoms.sref(s).utf16();
        if i < 0.0 || i as usize >= units.len() {
            return Ok(Value::Undef);
        }
        let i = i as usize;
        let a = units[i];
        if (0xd800..0xdc00).contains(&a)
            && let Some(&b) = units.get(i + 1)
            && (0xdc00..0xe000).contains(&b)
        {
            return Ok(Value::Num(
                (((a as u32 - 0xd800) << 10) + (b as u32 - 0xdc00) + 0x10000) as f64,
            ));
        }
        Ok(Value::Num(a as f64))
    })
}

fn s_at(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[Hint::Number], |vm, _, s, args| {
        let len = vm.atoms.sref(s).len16() as f64;
        let mut i = pos_arg(vm, "at", args, 0)?;
        if i < 0.0 {
            i += len;
        }
        if i < 0.0 || i >= len {
            return Ok(Value::Undef);
        }
        Ok(match vm.atoms.sref(s).code_unit(i as usize) {
            Some(c) => vm.char_str(c),
            None => Value::Undef,
        })
    })
}

/// Where `needle` first is in `hay`, in bytes. The standard library's search sets up a two-way searcher for each
/// call, which costs more than the search itself for the short needles programs look for.
#[inline]
fn find_text(hay: &str, needle: &str) -> Option<usize> {
    memchr::memmem::find(hay.as_bytes(), needle.as_bytes())
}

/// Finds `needle` in `hay` at or after code unit `from`, in code units.
fn find16(hay: StrRef, needle: StrRef, from: usize) -> Option<usize> {
    if hay.ascii && needle.ascii {
        if from > hay.s.len() {
            return None;
        }
        return find_text(&hay.s[from..], needle.s).map(|i| i + from);
    }
    let h = hay.utf16();
    let n = needle.utf16();
    if n.is_empty() {
        return if from <= h.len() { Some(from) } else { None };
    }
    if n.len() > h.len() {
        return None;
    }
    (from..=h.len() - n.len()).find(|&i| h[i..i + n.len()] == n[..])
}

fn rfind16(hay: StrRef, needle: StrRef, from: usize) -> Option<usize> {
    if hay.ascii && needle.ascii {
        if needle.s.is_empty() {
            return Some(from.min(hay.s.len()));
        }
        if needle.s.len() > hay.s.len() {
            return None;
        }
        let end = from.saturating_add(needle.s.len()).min(hay.s.len());
        return memchr::memmem::rfind(&hay.s.as_bytes()[..end], needle.s.as_bytes());
    }
    let h = hay.utf16();
    let n = needle.utf16();
    if n.len() > h.len() {
        return None;
    }
    let start = from.min(h.len() - n.len());
    (0..=start).rev().find(|&i| h[i..i + n.len()] == n[..])
}

fn s_index_of(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    if let (Value::Str(s), [Value::Str(n)]) = (this, args) {
        let r = find16(vm.atoms.sref(s), vm.atoms.sref(*n), 0);
        return Ok(Value::Num(r.map_or(-1.0, |i| i as f64)));
    }
    simple(
        vm,
        callee,
        this,
        args,
        &[Hint::String, Hint::Number],
        |vm, _, s, args| {
            let n = arg_str(vm, "indexOf", args, 0)?;
            let len = vm.atoms.sref(s).len16() as f64;
            let from = pos_arg(vm, "indexOf", args, 1)?.clamp(0.0, len) as usize;
            let r = find16(vm.atoms.sref(s), vm.atoms.sref(n), from);
            Ok(Value::Num(r.map_or(-1.0, |i| i as f64)))
        },
    )
}

fn s_last_index_of(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    if let (Value::Str(s), [Value::Str(n)]) = (this, args) {
        let r = rfind16(vm.atoms.sref(s), vm.atoms.sref(*n), usize::MAX);
        return Ok(Value::Num(r.map_or(-1.0, |i| i as f64)));
    }
    simple(
        vm,
        callee,
        this,
        args,
        &[Hint::String, Hint::Number],
        |vm, _, s, args| {
            let n = arg_str(vm, "lastIndexOf", args, 0)?;
            let pos = {
                let v = data_arg(vm, "lastIndexOf", args, 1)?;
                vm.number_of(&v)?
            };
            let from = if pos.is_nan() {
                usize::MAX
            } else {
                to_integer(pos).max(0.0) as usize
            };
            let r = rfind16(vm.atoms.sref(s), vm.atoms.sref(n), from);
            Ok(Value::Num(r.map_or(-1.0, |i| i as f64)))
        },
    )
}

/// `includes`, `startsWith` and `endsWith` reject a RegExp before converting their arguments.
fn reject_regexp(vm: &mut Vm, args: &[Value], name: &str) -> Result<(), Value> {
    if regexp::as_regexp(vm, &arg(args, 0)).is_some() {
        return Err(vm.type_error(&format!(
            "String.{name} cannot take a regular expression; use regex.test(string) or String.search instead."
        )));
    }
    Ok(())
}

fn s_includes(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    if let (Value::Str(s), [Value::Str(n)]) = (this, args) {
        return Ok(Value::Bool(
            find16(vm.atoms.sref(s), vm.atoms.sref(*n), 0).is_some(),
        ));
    }
    simple(vm, callee, this, args, &[], |vm, c, s, args| {
        reject_regexp(vm, args, "includes")?;
        let listed = &args[..args.len().min(2)];
        let args = c.converted(vm, &[Hint::String, Hint::Number], listed, false)?;
        let n = arg_str(vm, "includes", &args, 0)?;
        let len = vm.atoms.sref(s).len16() as f64;
        let from = pos_arg(vm, "includes", &args, 1)?.clamp(0.0, len) as usize;
        Ok(Value::Bool(
            find16(vm.atoms.sref(s), vm.atoms.sref(n), from).is_some(),
        ))
    })
}

fn s_starts_with(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    if let (Value::Str(s), [Value::Str(n)]) = (this, args) {
        let (h, n) = (vm.atoms.sref(s), vm.atoms.sref(*n));
        if h.ascii && n.ascii {
            return Ok(Value::Bool(h.s.starts_with(n.s)));
        }
        let (h, n) = (h.utf16(), n.utf16());
        return Ok(Value::Bool(h.starts_with(&n)));
    }
    simple(vm, callee, this, args, &[], |vm, c, s, args| {
        reject_regexp(vm, args, "startsWith")?;
        let listed = &args[..args.len().min(2)];
        let args = c.converted(vm, &[Hint::String, Hint::Number], listed, false)?;
        let n = arg_str(vm, "startsWith", &args, 0)?;
        let len = vm.atoms.sref(s).len16() as f64;
        let from = pos_arg(vm, "startsWith", &args, 1)?.clamp(0.0, len) as usize;
        let (h, n) = (vm.atoms.sref(s), vm.atoms.sref(n));
        if h.ascii && n.ascii {
            return Ok(Value::Bool(h.s[from..].starts_with(n.s)));
        }
        let (h, n) = (h.utf16(), n.utf16());
        Ok(Value::Bool(
            h.len() >= from + n.len() && h[from..from + n.len()] == n[..],
        ))
    })
}

fn s_ends_with(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    if let (Value::Str(s), [Value::Str(n)]) = (this, args) {
        let (h, n) = (vm.atoms.sref(s), vm.atoms.sref(*n));
        if h.ascii && n.ascii {
            return Ok(Value::Bool(h.s.ends_with(n.s)));
        }
        let (h, n) = (h.utf16(), n.utf16());
        return Ok(Value::Bool(h.ends_with(&n)));
    }
    simple(vm, callee, this, args, &[], |vm, c, s, args| {
        reject_regexp(vm, args, "endsWith")?;
        let listed = &args[..args.len().min(2)];
        let args = c.converted(vm, &[Hint::String, Hint::Number], listed, false)?;
        let n = arg_str(vm, "endsWith", &args, 0)?;
        let len = vm.atoms.sref(s).len16();
        let end = match data_arg(vm, "endsWith", &args, 1)? {
            Value::Undef => len,
            v => to_integer(vm.number_of(&v)?).clamp(0.0, len as f64) as usize,
        };
        let (h, n) = (vm.atoms.sref(s), vm.atoms.sref(n));
        if h.ascii && n.ascii {
            return Ok(Value::Bool(h.s[..end].ends_with(n.s)));
        }
        let (h, n) = (h.utf16(), n.utf16());
        Ok(Value::Bool(
            end >= n.len() && h[end - n.len()..end] == n[..],
        ))
    })
}

/// Returns a JS string for valid UTF-8 byte range `lo..hi` of `s`. Reuses `s` on a full-range
/// no-op (after clearing its builder flag so an aliased `+=` local cannot mutate it in place),
/// `static_str("")` on empty, `char_str` on 1-byte ASCII, and a stack buffer + `string_of_str` on
/// short ASCII slices (`< 64` bytes, matching `Strings::alloc_str`'s shared-arena threshold).
fn subslice_str(vm: &mut Vm, s: StrId, lo: usize, hi: usize, ascii_slice: bool) -> Value {
    let text_len = vm.text(s).len();
    if lo == 0 && hi == text_len {
        vm.atoms.clear_builder(s);
        return Value::Str(s);
    }
    if lo >= hi {
        return vm.static_str("");
    }
    let n = hi - lo;
    if ascii_slice {
        if n == 1 {
            let b = vm.text(s).as_bytes()[lo];
            return vm.char_str(b as u16);
        }
        if n < 64 {
            let mut buf = [0u8; 64];
            buf[..n].copy_from_slice(&vm.text(s).as_bytes()[lo..hi]);
            if let Ok(sub) = std::str::from_utf8(&buf[..n]) {
                return vm.string_of_str(sub);
            }
        }
    }
    let out = vm.text(s)[lo..hi].to_owned();
    vm.string_val(out)
}

/// Slices UTF-16 code-unit range `start..end` of `s` (whose UTF-16 length is `len`), reusing `s`
/// on `0..len` (with `clear_builder`), `static_str("")` on empty, and ASCII arena reuse on ASCII.
fn slice_str(vm: &mut Vm, s: StrId, start: usize, end: usize, len: usize) -> Value {
    let lo = start.min(len);
    let hi = end.min(len);
    if lo == 0 && hi == len {
        vm.atoms.clear_builder(s);
        return Value::Str(s);
    }
    if lo >= hi {
        return vm.static_str("");
    }
    if vm.atoms.is_ascii(s) {
        return subslice_str(vm, s, lo, hi, true);
    }
    let out = vm.atoms.sref(s).slice16(lo, hi);
    vm.string_val(out)
}

fn s_slice(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(
        vm,
        callee,
        this,
        args,
        &[Hint::Number, Hint::Number],
        |vm, _, s, args| {
            let len = vm.atoms.sref(s).len16();
            let start = data_arg(vm, "slice", args, 0)?;
            let start = to_index(vm, &start, len, 0)?;
            let end = data_arg(vm, "slice", args, 1)?;
            let end = to_index(vm, &end, len, len)?;
            Ok(slice_str(vm, s, start, end, len))
        },
    )
}

fn s_substring(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(
        vm,
        callee,
        this,
        args,
        &[Hint::Number, Hint::Number],
        |vm, _, s, args| {
            let len = vm.atoms.sref(s).len16();
            let len_f = len as f64;
            let a = pos_arg(vm, "substring", args, 0)?.clamp(0.0, len_f) as usize;
            let b = match data_arg(vm, "substring", args, 1)? {
                Value::Undef => len,
                v => to_integer(vm.number_of(&v)?).clamp(0.0, len_f) as usize,
            };
            Ok(slice_str(vm, s, a.min(b), a.max(b), len))
        },
    )
}

fn s_substr(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(
        vm,
        callee,
        this,
        args,
        &[Hint::Number, Hint::Number],
        |vm, _, s, args| {
            let len = vm.atoms.sref(s).len16();
            let start = data_arg(vm, "substr", args, 0)?;
            let start = to_index(vm, &start, len, 0)?;
            let count = match data_arg(vm, "substr", args, 1)? {
                Value::Undef => len,
                v => to_integer(vm.number_of(&v)?).max(0.0) as usize,
            };
            Ok(slice_str(vm, s, start, start.saturating_add(count), len))
        },
    )
}

fn s_to_upper(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, &[], &[], |vm, _, s, _| {
        if vm.atoms.is_ascii(s) {
            let bytes = vm.text(s).as_bytes();
            if !bytes.iter().any(u8::is_ascii_lowercase) {
                vm.atoms.clear_builder(s);
                return Ok(Value::Str(s));
            }
            let n = bytes.len();
            if n == 1 {
                let b = bytes[0].to_ascii_uppercase();
                return Ok(vm.char_str(b as u16));
            }
            if n < 64 {
                let mut buf = [0u8; 64];
                for (dst, &src) in buf[..n].iter_mut().zip(bytes) {
                    *dst = src.to_ascii_uppercase();
                }
                return Ok(match std::str::from_utf8(&buf[..n]) {
                    Ok(upper) => vm.string_of_str(upper),
                    Err(_) => vm.string_val(vm.text(s).to_ascii_uppercase()),
                });
            }
            let out = vm.text(s).to_ascii_uppercase();
            return Ok(vm.string_val(out));
        }
        let out = vm.text(s).to_uppercase();
        Ok(vm.string_val(out))
    })
}

fn s_to_lower(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, &[], &[], |vm, _, s, _| {
        if vm.atoms.is_ascii(s) {
            let bytes = vm.text(s).as_bytes();
            if !bytes.iter().any(u8::is_ascii_uppercase) {
                vm.atoms.clear_builder(s);
                return Ok(Value::Str(s));
            }
            let n = bytes.len();
            if n == 1 {
                let b = bytes[0].to_ascii_lowercase();
                return Ok(vm.char_str(b as u16));
            }
            if n < 64 {
                let mut buf = [0u8; 64];
                for (dst, &src) in buf[..n].iter_mut().zip(bytes) {
                    *dst = src.to_ascii_lowercase();
                }
                return Ok(match std::str::from_utf8(&buf[..n]) {
                    Ok(lower) => vm.string_of_str(lower),
                    Err(_) => vm.string_val(vm.text(s).to_ascii_lowercase()),
                });
            }
            let out = vm.text(s).to_ascii_lowercase();
            return Ok(vm.string_val(out));
        }
        let out = vm.text(s).to_lowercase();
        Ok(vm.string_val(out))
    })
}

fn s_trim(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, &[], &[], |vm, _, s, _| {
        let text = vm.text(s);
        let after_start = text.trim_start_matches(is_js_whitespace);
        let lo = text.len() - after_start.len();
        let trimmed = after_start.trim_end_matches(is_js_whitespace);
        let hi = lo + trimmed.len();
        let ascii_slice = vm.atoms.is_ascii(s) || trimmed.is_ascii();
        Ok(subslice_str(vm, s, lo, hi, ascii_slice))
    })
}

fn s_trim_start(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, &[], &[], |vm, _, s, _| {
        let text = vm.text(s);
        let trimmed = text.trim_start_matches(is_js_whitespace);
        let lo = text.len() - trimmed.len();
        let hi = text.len();
        let ascii_slice = vm.atoms.is_ascii(s) || trimmed.is_ascii();
        Ok(subslice_str(vm, s, lo, hi, ascii_slice))
    })
}

fn s_trim_end(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, &[], &[], |vm, _, s, _| {
        let text = vm.text(s);
        let trimmed = text.trim_end_matches(is_js_whitespace);
        let hi = trimmed.len();
        let ascii_slice = vm.atoms.is_ascii(s) || trimmed.is_ascii();
        Ok(subslice_str(vm, s, 0, hi, ascii_slice))
    })
}

fn pad(vm: &mut Vm, callee: Id, this: Value, args: &[Value], at_start: bool) -> Res {
    let name = if at_start { "padStart" } else { "padEnd" };
    simple(
        vm,
        callee,
        this,
        args,
        &[Hint::Number, Hint::String],
        |vm, _, s, args| {
            let target = pos_arg(vm, name, args, 0)?;
            if target > MAX_STRING_LEN as f64 {
                return Err(vm.range_error("Invalid string length"));
            }
            let fill = match arg(args, 1) {
                Value::Undef => " ".to_owned(),
                _ => {
                    let f = arg_str(vm, name, args, 1)?;
                    vm.text(f).to_owned()
                }
            };
            let len = vm.atoms.sref(s).len16();
            if target <= len as f64 || fill.is_empty() {
                return Ok(Value::Str(s));
            }
            let need = target as usize - len;
            let padding: Vec<u16> = crate::strings::units_of(&fill)
                .into_iter()
                .cycle()
                .take(need)
                .collect();
            let padding = crate::strings::from_units(&padding);
            let out = if at_start {
                padding + vm.text(s)
            } else {
                vm.text(s).to_owned() + &padding
            };
            Ok(vm.string_val(out))
        },
    )
}

fn s_pad_start(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    pad(vm, callee, this, args, true)
}

fn s_pad_end(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    pad(vm, callee, this, args, false)
}

fn s_repeat(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[Hint::Number], |vm, _, s, args| {
        // The count as a number, not an integer: NaN (`undefined` too) is no count, as a negative fraction is not.
        let v = data_arg(vm, "repeat", args, 0)?;
        let n = vm.number_of(&v)?;
        if !n.is_finite() || n < 0.0 {
            return Err(vm.range_error("String.repeat expects a finite non-negative count."));
        }
        let n = n.trunc();
        if vm.text(s).len() as f64 * n > MAX_STRING_LEN as f64 {
            return Err(vm.range_error("Invalid string length"));
        }
        let out = vm.text(s).repeat(n as usize);
        Ok(vm.string_val(out))
    })
}

fn s_split(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[], split)
}

/// The reference's `split` body: the limit, then a separator that is not a RegExp, are one list of conversions.
fn split(vm: &mut Vm, c: &mut Conversions, s: StrId, args: &[Value]) -> Res {
    let re = regexp::as_regexp(vm, &arg(args, 0));
    let mut listed = [
        arg(args, 1),
        if re.is_some() {
            Value::Undef
        } else {
            arg(args, 0)
        },
    ];
    c.convert(vm, &[Hint::Number, Hint::String], &mut listed, false)?;
    // Whether there is a limit is the argument's question; a limit that converts to undefined is NaN, so zero.
    let limit = match (arg(args, 1), listed[0]) {
        (Value::Undef, _) => Value::Undef,
        (_, Value::Undef) => Value::Num(f64::NAN),
        (_, v) => data_arg(vm, "split", &[Value::Undef, v], 1)?,
    };
    if let Some(re) = re {
        return regexp::string_split(vm, s, re, limit);
    }
    let limit = match limit {
        Value::Undef => u32::MAX as usize,
        v => to_uint32(vm.number_of(&v)?) as usize,
    };
    let max = vm.gc.max_array_len as usize;
    let parts: Vec<Slot> = match arg(args, 0) {
        Value::Undef if limit == 0 => Vec::new(),
        Value::Undef => {
            vm.atoms.clear_builder(s);
            vec![Slot::pack(Value::Str(s))]
        }
        _ => {
            let sep = arg_str(vm, "split", &listed[1..], 0)?;
            if limit == 0 {
                Vec::new()
            } else if vm.text(sep).is_empty() {
                let units = vm.atoms.sref(s).utf16();
                let take = units.len().min(limit);
                if take > max {
                    return Err(vm.range_error("Invalid array length"));
                }
                units
                    .iter()
                    .take(take)
                    .map(|c| Slot::pack(vm.char_str(*c)))
                    .collect()
            } else if vm.atoms.is_wtf(s) || vm.atoms.is_wtf(sep) {
                // A separator can cut a pair, so carriers split by code units.
                let (h, n) = (vm.atoms.sref(s).utf16(), vm.atoms.sref(sep).utf16());
                let mut pieces = Vec::new();
                let (mut start, mut i) = (0, 0);
                while pieces.len() < limit && i + n.len() <= h.len() {
                    if h[i..i + n.len()] == n[..] {
                        if pieces.len() >= max {
                            return Err(vm.range_error("Invalid array length"));
                        }
                        pieces.push(h[start..i].to_vec());
                        i += n.len();
                        start = i;
                    } else {
                        i += 1;
                    }
                }
                if pieces.len() < limit {
                    if pieces.len() >= max {
                        return Err(vm.range_error("Invalid array length"));
                    }
                    pieces.push(h[start..].to_vec());
                }
                pieces
                    .iter()
                    .map(|p| Slot::pack(Value::Str(vm.atoms.alloc_units(p))))
                    .collect()
            } else {
                let sep_len = vm.text(sep).len();
                let sep_byte = vm.text(sep).as_bytes()[0];
                let first = {
                    let text = vm.text(s).as_bytes();
                    if sep_len == 1 {
                        memchr::memchr(sep_byte, text)
                    } else {
                        memchr::memmem::find(text, vm.text(sep).as_bytes())
                    }
                };
                let Some(first) = first else {
                    vm.atoms.clear_builder(s);
                    return Ok(vm.new_array_marked_slots(vec![Slot::pack(Value::Str(s))]));
                };
                if limit == 1 {
                    let piece = subslice_str(vm, s, 0, first, vm.atoms.is_ascii(s));
                    return Ok(vm.new_array_marked_slots(vec![Slot::pack(piece)]));
                }
                // One copy of the text (and the separator only when multi-byte), then each piece
                // packs straight into the final `Vec<Slot>`.
                let text = vm.text(s).to_owned();
                let mut pieces = Vec::with_capacity(limit.min(4));
                pieces.push(Slot::pack(vm.string_of_str(&text[..first])));
                let mut from = first + sep_len;
                if sep_len == 1 {
                    while pieces.len() < limit {
                        if pieces.len() >= max {
                            return Err(vm.range_error("Invalid array length"));
                        }
                        let at =
                            memchr::memchr(sep_byte, &text.as_bytes()[from..]).map(|i| from + i);
                        pieces.push(Slot::pack(
                            vm.string_of_str(&text[from..at.unwrap_or(text.len())]),
                        ));
                        match at {
                            Some(at) => from = at + 1,
                            None => break,
                        }
                    }
                } else {
                    let sep_owned = vm.text(sep).to_owned();
                    let finder = memchr::memmem::Finder::new(sep_owned.as_bytes());
                    while pieces.len() < limit {
                        if pieces.len() >= max {
                            return Err(vm.range_error("Invalid array length"));
                        }
                        let at = finder.find(&text.as_bytes()[from..]).map(|i| from + i);
                        pieces.push(Slot::pack(
                            vm.string_of_str(&text[from..at.unwrap_or(text.len())]),
                        ));
                        match at {
                            Some(at) => from = at + sep_len,
                            None => break,
                        }
                    }
                }
                pieces
            }
        }
    };
    Ok(vm.new_array_marked_slots(parts))
}

fn expand_replacement(out: &mut String, template: &str, matched: &str, pos: usize, subject: &str) {
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('$') => {
                chars.next();
                out.push('$');
            }
            Some('&') => {
                chars.next();
                out.push_str(matched);
            }
            Some('`') => {
                chars.next();
                out.push_str(&subject[..pos]);
            }
            Some('\'') => {
                chars.next();
                out.push_str(&subject[pos + matched.len()..]);
            }
            _ => out.push('$'),
        }
    }
}

fn replace(vm: &mut Vm, callee: Id, this: Value, args: &[Value], all: bool) -> Res {
    simple(vm, callee, this, args, &[], |vm, c, s, args| {
        replace_in(vm, c, s, args, all)
    })
}

/// The reference's `replace` body: a pattern that is not a RegExp, then a replacement that is not a callback, are
/// one list of conversions.
fn replace_in(vm: &mut Vm, c: &mut Conversions, s: StrId, args: &[Value], all: bool) -> Res {
    let re = regexp::as_regexp(vm, &arg(args, 0));
    let rep = arg(args, 1);
    let callable = super::supported_callback(vm, &rep);
    // A function callback sites don't admit fails once the pattern converted.
    let refused = !callable && vm.type_of(&rep) == "function";
    let mut listed = [
        if re.is_some() {
            Value::Undef
        } else {
            arg(args, 0)
        },
        if callable { Value::Undef } else { rep },
    ];
    c.convert(vm, &[Hint::String], &mut listed, false)?;
    if refused {
        let name = format!("String.{}", if all { "replaceAll" } else { "replace" });
        return Err(super::unsupported_callable(
            vm,
            &name,
            "replacer",
            "(match) => fn(match)",
        ));
    }
    let name = if all { "replaceAll" } else { "replace" };
    if let Some(re) = re {
        let rep = if callable {
            rep
        } else {
            data_arg(vm, name, &listed, 1)?
        };
        return regexp::string_replace(vm, c, s, re, &rep, all);
    }
    let pat = arg_str(vm, name, &listed, 0)?;
    let rep = if callable { rep } else { listed[1] };
    let template_id = if callable {
        None
    } else {
        Some(arg_str(vm, name, &listed, 1)?)
    };
    if !(vm.atoms.sref(s).ascii && vm.atoms.sref(pat).ascii) {
        let template = template_id.map(|t| vm.text(t).to_owned());
        return replace16(vm, c, s, pat, &rep, template, all);
    }
    let first = {
        let subject = vm.text(s);
        let needle = vm.text(pat);
        if needle.is_empty() {
            Some(0)
        } else {
            find_text(subject, needle)
        }
    };
    let Some(first) = first else {
        // With a callback, the reference finds the matches, then hands them to its prelude's `replaceWith`.
        if callable {
            c.handoff(vm);
            vm.bytecode_builtin();
        }
        vm.atoms.clear_builder(s);
        return Ok(Value::Str(s));
    };
    if let Some(t_id) = template_id {
        let out = {
            let subject = vm.text(s);
            let needle = vm.text(pat);
            let template = vm.text(t_id);
            let has_dollar = memchr::memchr(b'$', template.as_bytes()).is_some();
            let mut out = String::with_capacity(subject.len());
            if needle.is_empty() {
                if all {
                    for pos in 0..=subject.len() {
                        if pos > 0 {
                            out.push_str(&subject[pos - 1..pos]);
                        }
                        if has_dollar {
                            expand_replacement(&mut out, template, "", pos, subject);
                        } else {
                            out.push_str(template);
                        }
                    }
                } else {
                    if has_dollar {
                        expand_replacement(&mut out, template, "", 0, subject);
                    } else {
                        out.push_str(template);
                    }
                    out.push_str(subject);
                }
            } else if !all {
                out.push_str(&subject[..first]);
                if has_dollar {
                    expand_replacement(&mut out, template, needle, first, subject);
                } else {
                    out.push_str(template);
                }
                out.push_str(&subject[first + needle.len()..]);
            } else {
                let mut last = 0;
                {
                    let mut emit = |pos: usize| {
                        out.push_str(&subject[last..pos]);
                        if has_dollar {
                            expand_replacement(&mut out, template, needle, pos, subject);
                        } else {
                            out.push_str(template);
                        }
                        last = pos + needle.len();
                    };
                    emit(first);
                    let tail_start = first + needle.len();
                    for rel in memchr::memmem::find_iter(
                        &subject.as_bytes()[tail_start..],
                        needle.as_bytes(),
                    ) {
                        emit(tail_start + rel);
                    }
                }
                out.push_str(&subject[last..]);
            }
            out
        };
        return Ok(vm.string_val(out));
    }
    // With a callback, the reference finds the matches, then hands them to its prelude's `replaceWith`.
    c.handoff(vm);
    let subject = vm.text(s).to_owned();
    let needle = vm.text(pat).to_owned();
    let mut positions = Vec::new();
    if needle.is_empty() {
        if all {
            positions.extend(0..=subject.len());
        } else {
            positions.push(0);
        }
    } else {
        positions.push(first);
        if all {
            let tail_start = first + needle.len();
            for rel in
                memchr::memmem::find_iter(&subject.as_bytes()[tail_start..], needle.as_bytes())
            {
                positions.push(tail_start + rel);
            }
        }
    }
    let mut gaps = Vec::with_capacity(positions.len());
    let mut calls = Vec::with_capacity(positions.len());
    let mut last = 0;
    for pos in positions {
        gaps.push(vm.str_val(&subject[last..pos]));
        calls.push(vec![Value::Str(pat), Value::Num(pos as f64), Value::Str(s)]);
        last = pos + needle.len();
    }
    let tail = vm.str_val(&subject[last..]);
    enter_replace_with(vm, rep, gaps, calls, tail, false)
}

// The slots of a `replace` frame with a callback: the callback, the text so far, the next match, how many there are,
// and whether the text is checked against the longest string after each; then, for each match, the text before it and
// its call's arguments (an internal array), then the text after the last.
const REP_F: usize = 0;
const REP_OUT: usize = 1;
const REP_K: usize = 2;
const REP_N: usize = 3;
const REP_CHECK: usize = 4;
/// Set while a callback's result is converted by a call (see `Frame::convert`).
const REP_CONV: usize = 5;
const REP_MATCHES: usize = 6;

/// Pushes a frame that replaces each match with what the callback `f` returns for it, as the reference's prelude
/// `replaceWith` does once the matches are found: the result as a string, then `String`'s fifty and a back-edge.
pub(crate) fn enter_replace_with(
    vm: &mut Vm,
    f: Value,
    gaps: Vec<Value>,
    calls: Vec<Vec<Value>>,
    tail: Value,
    check: bool,
) -> Res {
    let empty = vm.static_str("");
    let n = calls.len();
    let mut slots = vec![
        f,
        empty,
        Value::Num(0.0),
        Value::Num(n as f64),
        Value::Bool(check),
        Value::Num(0.0),
    ];
    for (gap, args) in gaps.into_iter().zip(calls) {
        let args = vm.new_array(args);
        slots.extend([gap, args]);
    }
    slots.push(tail);
    let callee = match f {
        Value::Obj(id) => id,
        _ => 0,
    };
    vm.enter_native(
        crate::native::NativeOp::ReplaceWith,
        callee,
        Value::Undef,
        &slots,
    )
}

/// The step of a `replace` frame.
pub(crate) fn replace_with_step(
    vm: &mut Vm,
    fr: crate::native::Frame,
    input: crate::native::Input,
) -> Result<crate::native::Step, Value> {
    use crate::native::{Input, Step};
    let mut k = fr.index(vm, REP_K);
    let append = |vm: &mut Vm, piece: Value| {
        if let (Value::Str(o), Value::Str(p)) = (fr.get(vm, REP_OUT), piece) {
            let joined = vm.concat_strs(&[o, p]);
            fr.set(vm, REP_OUT, joined);
        }
    };
    match input {
        Input::Returned(r) => {
            let r = r.get();
            let converted = fr.index(vm, REP_CONV) == 1;
            fr.set_index(vm, REP_CONV, 0);
            if !converted && vm.converts_by_call(&r, crate::ops::Hint::String) {
                fr.set_index(vm, REP_CONV, 1);
                return fr.convert(vm, r, crate::ops::Hint::String);
            }
            let r = vm.string_of(&r)?;
            super::fuel::native(vm);
            super::fuel::step(vm);
            append(vm, Value::Str(r));
            if matches!(fr.get(vm, REP_CHECK), Value::Bool(true))
                && let Value::Str(o) = fr.get(vm, REP_OUT)
                && vm.text(o).len() > MAX_STRING_LEN
            {
                return Err(vm.range_error("Invalid string length"));
            }
            k += 1;
            fr.set_index(vm, REP_K, k);
        }
        Input::Threw(e) => return Err(e),
        Input::Start | Input::Finished(_) => {}
    }
    let n = fr.index(vm, REP_N);
    if k >= n {
        let tail = fr.get(vm, REP_MATCHES + 2 * n);
        append(vm, tail);
        vm.bytecode_builtin();
        return Ok(Step::Done(fr.get(vm, REP_OUT)));
    }
    let gap = fr.get(vm, REP_MATCHES + 2 * k);
    append(vm, gap);
    let args = match fr
        .get(vm, REP_MATCHES + 2 * k + 1)
        .as_obj()
        .map(|a| &vm.heap[a as usize].kind)
    {
        Some(crate::object::Kind::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    let f = fr.slot(vm, REP_F);
    vm.stack.extend_from_slice(&[f, crate::value::Slot::UNDEF]);
    vm.stack.extend_from_slice(&args);
    vm.native_call(args.len())
}

/// `replace` by code units, for a subject or pattern beyond ASCII: matches and an empty pattern's positions fall
/// between code units, even inside a pair.
fn replace16(
    vm: &mut Vm,
    c: &Conversions,
    s: StrId,
    pat: StrId,
    rep: &Value,
    template: Option<String>,
    all: bool,
) -> Res {
    let subject = vm.atoms.sref(s).utf16();
    let needle = vm.atoms.sref(pat).utf16();
    let template = template.map(|t| crate::strings::units_of(&t));
    let mut positions = Vec::new();
    if needle.is_empty() {
        if all {
            positions.extend(0..=subject.len());
        } else {
            positions.push(0);
        }
    } else {
        let mut i = 0;
        while i + needle.len() <= subject.len() {
            if subject[i..i + needle.len()] == needle[..] {
                positions.push(i);
                if !all {
                    break;
                }
                i += needle.len();
            } else {
                i += 1;
            }
        }
    }
    let callable = template.is_none();
    if callable {
        c.handoff(vm);
    }
    if positions.is_empty() {
        if callable {
            vm.bytecode_builtin();
        }
        vm.atoms.clear_builder(s);
        return Ok(Value::Str(s));
    }
    if callable {
        let mut gaps = Vec::with_capacity(positions.len());
        let mut calls = Vec::with_capacity(positions.len());
        let mut last = 0;
        for pos in positions {
            gaps.push(Value::Str(vm.atoms.alloc_units(&subject[last..pos])));
            calls.push(vec![Value::Str(pat), Value::Num(pos as f64), Value::Str(s)]);
            last = pos + needle.len();
        }
        let tail = Value::Str(vm.atoms.alloc_units(&subject[last..]));
        return enter_replace_with(vm, *rep, gaps, calls, tail, false);
    }
    let mut out: Vec<u16> = Vec::with_capacity(subject.len());
    let mut last = 0;
    for pos in positions {
        out.extend_from_slice(&subject[last..pos]);
        if let Some(t) = &template {
            expand_replacement16(&mut out, t, &needle, pos, &subject);
        }
        last = pos + needle.len();
    }
    out.extend_from_slice(&subject[last..]);
    Ok(Value::Str(vm.atoms.alloc_units(&out)))
}

/// `expand_replacement` in code units.
fn expand_replacement16(
    out: &mut Vec<u16>,
    template: &[u16],
    matched: &[u16],
    pos: usize,
    subject: &[u16],
) {
    let dollar = b'$' as u16;
    let mut i = 0;
    while i < template.len() {
        let c = template[i];
        i += 1;
        if c != dollar {
            out.push(c);
            continue;
        }
        match template
            .get(i)
            .map(|n| *n as u8 as char)
            .filter(|_| template[i] < 128)
        {
            Some('$') => out.push(dollar),
            Some('&') => out.extend_from_slice(matched),
            Some('`') => out.extend_from_slice(&subject[..pos]),
            Some('\'') => out.extend_from_slice(&subject[pos + matched.len()..]),
            _ => {
                out.push(dollar);
                continue;
            }
        }
        i += 1;
    }
}

fn s_replace(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    replace(vm, callee, this, args, false)
}

fn s_replace_all(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    replace(vm, callee, this, args, true)
}

fn s_concat(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[], |vm, c, s, args| {
        let args = c.converted(vm, &[Hint::String], args, false)?;
        let mut out = vm.text(s).to_owned();
        for i in 0..args.len() {
            let t = arg_str(vm, "concat", &args, i)?;
            out.push_str(vm.text(t));
        }
        Ok(vm.string_val(out))
    })
}

fn s_to_string(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[], |_, _, s, _| Ok(Value::Str(s)))
}

// Through the run's locale provider, as the reference's host `Intl.Collator`; without one (no `locale` feature, none of
// the host's), the locales and options are ignored.
fn s_locale_compare(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[Hint::String], |vm, c, s, args| {
        let o = arg_str(vm, "localeCompare", args, 0)?;
        // The default compares the run's own text, uncopied; a host's provider gets copies.
        let Some(provider) = vm.locale.clone() else {
            #[cfg(feature = "locale")]
            let order = {
                let (tags, options) = collator_args(vm, c, args)?;
                collate(vm.atoms.sref(s), vm.atoms.sref(o), &tags, options.as_ref())
            };
            #[cfg(not(feature = "locale"))]
            let order = nfc_order(vm.text(s), vm.text(o));
            return Ok(order_value(order));
        };
        let (tags, options) = collator_args(vm, c, args)?;
        let a = HostString::from_run_text(vm.text(s));
        let b = HostString::from_run_text(vm.text(o));
        match provider.compare(&a, &b, &tags, options.as_ref()) {
            Ok(order) => Ok(order_value(order)),
            Err(message) => Err(vm.range_error(&message)),
        }
    })
}

/// The locale tags and resolved collator options of a `localeCompare` call; `None` without locales and options.
fn collator_args(
    vm: &mut Vm,
    c: &mut Conversions,
    args: &[Value],
) -> Result<(Vec<String>, Option<crate::locale::CollatorOptions>), Value> {
    let (locales, options) = (arg(args, 1), arg(args, 2));
    if matches!(locales, Value::Undef) && matches!(options, Value::Undef) {
        return Ok((Vec::new(), None));
    }
    let (tags, options) = collator_options(vm, c, locales, options)?;
    Ok((tags, Some(options)))
}

fn order_value(order: std::cmp::Ordering) -> Value {
    Value::Num(match order {
        std::cmp::Ordering::Less => -1.0,
        std::cmp::Ordering::Equal => 0.0,
        std::cmp::Ordering::Greater => 1.0,
    })
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn normalize_text(text: &str, form: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    match form {
        "NFC" => text.nfc().collect(),
        "NFD" => text.nfd().collect(),
        "NFKC" => text.nfkc().collect(),
        "NFKD" => text.nfkd().collect(),
        _ => unreachable!("validated normalization form"),
    }
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
fn normalize_text(text: &str, form: &str) -> String {
    // Carrier escapes for lone surrogates use starter code points that Unicode normalization
    // leaves intact, so delegating the run's UTF-8 text to JS `String.prototype.normalize`
    // preserves lone surrogates while dropping `unicode-normalization` tables from browser wasm.
    String::from(js_sys::JsString::from(text).normalize(form))
}

/// `localeCompare` without locale data (`FallbackLocale`): the NFC forms' UTF-16 code units, of two run texts.
pub(crate) fn nfc_order(a: &str, b: &str) -> std::cmp::Ordering {
    if a.is_ascii() && b.is_ascii() {
        a.cmp(b)
    } else if !crate::strings::has_mark(a) && !crate::strings::has_mark(b) {
        let na = normalize_text(a, "NFC");
        let nb = normalize_text(b, "NFC");
        na.encode_utf16().cmp(nb.encode_utf16())
    } else {
        // Carrier escapes for lone surrogates use starter code points that NFC leaves intact;
        // decode them back to UTF-16 code units after normalization.
        let na = normalize_text(a, "NFC");
        let nb = normalize_text(b, "NFC");
        crate::strings::units_of(&na).cmp(&crate::strings::units_of(&nb))
    }
}

/// Collates strings with lone surrogates as the reference's ICU does, where each weighs like an unassigned code
/// point of its own value: above every assigned character, below private use and U+FFFD. ICU4X weighs them as
/// U+FFFD, so they stand in as U+D7FF, the unassigned code point just below them, and strings equal at the primary
/// level then order by their lone surrogates, which ICU tells apart at that level.
#[cfg(feature = "locale")]
fn compare_lone(
    full: &icu_collator::CollatorBorrowed,
    primary: &icu_collator::CollatorBorrowed,
    a: &[u16],
    b: &[u16],
) -> std::cmp::Ordering {
    let lone = |u: &[u16]| -> (Vec<u16>, Vec<u16>) {
        let mut text = Vec::with_capacity(u.len());
        let mut lone = Vec::new();
        for r in char::decode_utf16(u.iter().copied()) {
            match r {
                Ok(c) => {
                    let mut buf = [0u16; 2];
                    text.extend_from_slice(c.encode_utf16(&mut buf));
                }
                Err(e) => {
                    text.push(0xD7FF);
                    lone.push(e.unpaired_surrogate());
                }
            }
        }
        (text, lone)
    };
    let ((ta, la), (tb, lb)) = (lone(a), lone(b));
    if primary.compare_utf16(&ta, &tb).is_eq() && la != lb {
        return la.cmp(&lb);
    }
    full.compare_utf16(&ta, &tb)
}

/// The reference's `withPattern`: a RegExp as is, anything else a list of its own, converted with the string hint.
fn pattern_value(vm: &mut Vm, c: &mut Conversions, args: &[Value]) -> Res {
    let mut p = [arg(args, 0)];
    if regexp::as_regexp(vm, &p[0]).is_some() {
        return Ok(p[0]);
    }
    c.convert(vm, &[Hint::String], &mut p, false)?;
    Ok(p[0])
}

fn s_match(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[], |vm, c, s, args| {
        let p = pattern_value(vm, c, args)?;
        regexp::string_match(vm, s, &p)
    })
}

fn s_match_all(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[], |vm, c, s, args| {
        let p = pattern_value(vm, c, args)?;
        regexp::string_match_all(vm, s, &p)
    })
}

fn s_search(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[], |vm, c, s, args| {
        let p = pattern_value(vm, c, args)?;
        regexp::string_search(vm, s, &p)
    })
}

fn s_normalize(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[Hint::String], |vm, _, s, args| {
        normalize(vm, s, args)
    })
}

fn normalize(vm: &mut Vm, s: StrId, args: &[Value]) -> Res {
    let form = match arg(args, 0) {
        Value::Undef => "NFC".to_owned(),
        _ => {
            let f = arg_str(vm, "normalize", args, 0)?;
            vm.text(f).to_owned()
        }
    };
    if !matches!(form.as_str(), "NFC" | "NFD" | "NFKC" | "NFKD") {
        let mut q = String::new();
        crate::convert::quote(&mut q, &form);
        return Err(vm.range_error(&format!(
            "String.normalize expects the form \"NFC\", \"NFD\", \"NFKC\", or \"NFKD\" (got {q})."
        )));
    }
    let text = vm.text(s);
    if text.is_ascii() {
        return Ok(Value::Str(s));
    }
    let out = normalize_text(text, &form);
    if out == text {
        return Ok(Value::Str(s));
    }
    Ok(vm.string_val(out))
}

fn s_is_well_formed(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[], |vm, _, s, _| {
        Ok(Value::Bool(vm.atoms.sref(s).well_formed()))
    })
}

fn s_to_well_formed(vm: &mut Vm, this: Value, args: &[Value], callee: Id) -> Res {
    simple(vm, callee, this, args, &[], |vm, _, s, _| {
        if vm.atoms.sref(s).well_formed() {
            return Ok(Value::Str(s));
        }
        let fixed = String::from_utf16_lossy(&vm.atoms.sref(s).utf16());
        Ok(vm.string_val(crate::strings::external_text(fixed)))
    })
}

/// The receiver converts without consulting its own methods (the reference's `self`, `coerceToString`).
fn s_iterator(vm: &mut Vm, this: Value, _args: &[Value], callee: Id) -> Res {
    let s = match this {
        Value::Obj(_) => {
            let text = super::builtin_string(vm, &this)?;
            match vm.string_val(text) {
                Value::Str(s) => s,
                _ => vm.static_id(""),
            }
        }
        v => this_str(vm, &v, callee)?,
    };
    vm.get_iterator(&Value::Str(s))
}

// ---------- Number ----------

fn number_ctor(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    if let Value::Uninit = this {
        return Err(vm.type_error(
            "new Number(...) is not supported; call Number(...) without new instead.",
        ));
    }
    if args.is_empty() {
        return Ok(Value::Num(0.0));
    }
    fuel::with_primitives(vm, &[Hint::Number], [args[0]], false, |vm, [v]| {
        if let Value::Big(id) = v {
            return Ok(Value::Num(super::bigint::big_to_f64(&vm.big(id))));
        }
        Ok(Value::Num(vm.number_of(&v)?))
    })
}

fn num_arg(args: &[Value]) -> Option<f64> {
    match args.first() {
        Some(Value::Num(n)) => Some(*n),
        _ => None,
    }
}

fn n_is_integer(_vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    Ok(Value::Bool(
        num_arg(args).is_some_and(|n| n.is_finite() && n.fract() == 0.0),
    ))
}

fn n_is_safe_integer(_vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    Ok(Value::Bool(num_arg(args).is_some_and(|n| {
        n.fract() == 0.0 && n.abs() <= 9007199254740991.0
    })))
}

fn n_is_finite(_vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    Ok(Value::Bool(num_arg(args).is_some_and(f64::is_finite)))
}

fn n_is_nan(_vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    Ok(Value::Bool(num_arg(args).is_some_and(f64::is_nan)))
}

fn this_num(vm: &mut Vm, this: &Value, name: &str) -> Result<f64, Value> {
    match this {
        Value::Num(n) => Ok(*n),
        _ => Err(vm.type_error(&format!(
            "Number.prototype.{name} requires that 'this' be a Number."
        ))),
    }
}

/// The reference's `formatting`: after the receiver's check, the one argument is a list of conversions.
fn formatting(vm: &mut Vm, args: &[Value], body: impl FnOnce(&mut Vm, &[Value]) -> Res) -> Res {
    fuel::with_primitives(vm, &[Hint::Number], [arg(args, 0)], false, |vm, digits| {
        body(vm, &digits)
    })
}

fn n_to_fixed(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let x = this_num(vm, &this, "toFixed")?;
    formatting(vm, args, |vm, args| {
        let d = to_integer(vm.number_of(&arg(args, 0))?);
        if !(0.0..=100.0).contains(&d) {
            return Err(vm.range_error("toFixed() argument must be between 0 and 100"));
        }
        if x.abs() >= 1e21 {
            return Ok(vm.string_val(num_to_string(x)));
        }
        // The sign stays even when the digits round to zero: `(-0.0001).toFixed(2)` is "-0.00".
        let sign = if x < 0.0 { "-" } else { "" };
        Ok(vm.string_val(format!("{sign}{}", num_to_fixed(x.abs(), d as usize))))
    })
}

fn n_to_string(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let x = this_num(vm, &this, "toString")?;
    formatting(vm, args, |vm, args| {
        let radix = match arg(args, 0) {
            Value::Undef => 10.0,
            v => to_integer(vm.number_of(&v)?),
        };
        if !(2.0..=36.0).contains(&radix) {
            return Err(vm.range_error("toString() radix argument must be between 2 and 36"));
        }
        Ok(vm.string_val(if radix == 10.0 {
            num_to_string(x)
        } else {
            super::numfmt::to_radix(x, radix as u32)
        }))
    })
}

fn n_to_exponential(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let x = this_num(vm, &this, "toExponential")?;
    formatting(vm, args, |vm, args| {
        let digits = match arg(args, 0) {
            Value::Undef => None,
            v => Some(to_integer(vm.number_of(&v)?)),
        };
        if !x.is_finite() {
            return Ok(vm.string_val(num_to_string(x)));
        }
        if digits.is_some_and(|d| !(0.0..=100.0).contains(&d)) {
            return Err(vm.range_error("toExponential() argument must be between 0 and 100"));
        }
        let out = super::numfmt::to_exponential(x, digits.map(|d| d as usize));
        Ok(vm.string_val(out))
    })
}

fn n_to_precision(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let x = this_num(vm, &this, "toPrecision")?;
    formatting(vm, args, |vm, args| {
        if let Value::Undef = arg(args, 0) {
            return Ok(vm.string_val(num_to_string(x)));
        }
        let p = to_integer(vm.number_of(&arg(args, 0))?);
        if !x.is_finite() {
            return Ok(vm.string_val(num_to_string(x)));
        }
        if !(1.0..=100.0).contains(&p) {
            return Err(vm.range_error("toPrecision() argument must be between 1 and 100"));
        }
        let out = super::numfmt::to_precision(x, p as usize);
        Ok(vm.string_val(out))
    })
}

fn n_value_of(vm: &mut Vm, this: Value, _args: &[Value], _: Id) -> Res {
    Ok(Value::Num(this_num(vm, &this, "valueOf")?))
}

// Through the run's locale provider, as the reference's host `Intl.NumberFormat` (see `number_locale`).
fn n_to_locale_string(vm: &mut Vm, this: Value, args: &[Value], _: Id) -> Res {
    let x = this_num(vm, &this, "toLocaleString")?;
    super::number_locale::to_locale_string(
        vm,
        crate::locale::Numeric::Number(x),
        args,
        "Number.prototype.toLocaleString",
    )
}

// ---------- Math ----------

fn n0(vm: &mut Vm, args: &[Value]) -> Result<f64, Value> {
    match args.first() {
        Some(Value::Num(n)) => Ok(*n),
        Some(v) => vm.number_of(v),
        None => Ok(f64::NAN),
    }
}

fn n1(vm: &mut Vm, args: &[Value]) -> Result<f64, Value> {
    match args.get(1) {
        Some(Value::Num(n)) => Ok(*n),
        Some(v) => vm.number_of(v),
        None => Ok(f64::NAN),
    }
}

macro_rules! math1 {
    ($name:ident, $f:expr) => {
        fn $name(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
            let f = $f;
            if let Some(Value::Obj(_)) = args.first() {
                return math(vm, &args[..1], |xs| f(xs[0]));
            }
            let x = n0(vm, args)?;
            Ok(Value::Num(f(x)))
        }
    };
}

/// The reference's Math methods: the arguments a method reads (`args`) are one list of conversions with the number
/// hint, then `f` runs on their numbers.
fn math(vm: &mut Vm, args: &[Value], f: impl FnOnce(&[f64]) -> f64) -> Res {
    fuel::with_primitive_list(vm, &[Hint::Number], args, false, |vm, args| {
        let mut xs = Vec::with_capacity(args.len());
        for a in args {
            xs.push(vm.number_of(a)?);
        }
        Ok(Value::Num(f(&xs)))
    })
}

/// The first two arguments, which a two-argument Math method reads, padded with `undefined`.
fn two(args: &[Value]) -> [Value; 2] {
    [arg(args, 0), arg(args, 1)]
}

math1!(m_floor, f64::floor);
math1!(m_ceil, f64::ceil);
math1!(m_trunc, f64::trunc);
math1!(m_abs, f64::abs);
math1!(m_sqrt, f64::sqrt);
math1!(m_cbrt, f64::cbrt);
math1!(m_exp, f64::exp);
math1!(m_expm1, f64::exp_m1);
math1!(m_log, f64::ln);
math1!(m_log2, f64::log2);
math1!(m_log10, f64::log10);
math1!(m_log1p, f64::ln_1p);
math1!(m_sin, f64::sin);
math1!(m_cos, f64::cos);
math1!(m_tan, f64::tan);
math1!(m_asin, f64::asin);
math1!(m_acos, f64::acos);
math1!(m_atan, f64::atan);
math1!(m_sinh, f64::sinh);
math1!(m_cosh, f64::cosh);
math1!(m_tanh, f64::tanh);
math1!(m_asinh, f64::asinh);
math1!(m_acosh, f64::acosh);
math1!(m_atanh, f64::atanh);
math1!(m_fround, |x: f64| x as f32 as f64);
math1!(m_f16round, super::numfmt::f16_round);
math1!(m_clz32, |x: f64| to_uint32(x).leading_zeros() as f64);
math1!(m_sign, |x: f64| if x.is_nan() || x == 0.0 {
    x
} else {
    x.signum()
});
/// ECMA-262 `Math.round(x)`: rounds ties toward `+Infinity`, preserving `-0.0` for `[-0.5, -0.0]`.
#[inline(always)]
pub(crate) fn math_round(x: f64) -> f64 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    let r = x.floor();
    let v = if x - r >= 0.5 { r + 1.0 } else { r };
    if v == 0.0 && x < 0.0 { -0.0 } else { v }
}

/// ECMA-262 2-argument `Math.min(x, y)`: propagates `NaN` and prefers `-0.0` over `+0.0`.
#[inline(always)]
pub(crate) fn math_min2(x: f64, y: f64) -> f64 {
    if x < y {
        x
    } else if y < x {
        y
    } else if x == y {
        if x.is_sign_negative() { x } else { y }
    } else {
        f64::NAN
    }
}

/// ECMA-262 2-argument `Math.max(x, y)`: propagates `NaN` and prefers `+0.0` over `-0.0`.
#[inline(always)]
pub(crate) fn math_max2(x: f64, y: f64) -> f64 {
    if x > y {
        x
    } else if y > x {
        y
    } else if x == y {
        if x.is_sign_positive() { x } else { y }
    } else {
        f64::NAN
    }
}

/// Maps a built-in `Math.*` function pointer to its inline fast-path tag (called at built-in setup and snapshot restore).
pub(crate) fn fast_math_of(f: crate::vm::NativeFn) -> FastMath {
    use crate::vm::NativeFn;
    if std::ptr::fn_addr_eq(f, super::collections::gen_next as NativeFn) {
        FastMath::GeneratorNext
    } else if std::ptr::fn_addr_eq(f, s_char_code_at as NativeFn) {
        FastMath::StrCharCodeAt
    } else if std::ptr::fn_addr_eq(f, m_floor as NativeFn) {
        FastMath::Floor
    } else if std::ptr::fn_addr_eq(f, m_ceil as NativeFn) {
        FastMath::Ceil
    } else if std::ptr::fn_addr_eq(f, m_trunc as NativeFn) {
        FastMath::Trunc
    } else if std::ptr::fn_addr_eq(f, m_round as NativeFn) {
        FastMath::Round
    } else if std::ptr::fn_addr_eq(f, m_abs as NativeFn) {
        FastMath::Abs
    } else if std::ptr::fn_addr_eq(f, m_sqrt as NativeFn) {
        FastMath::Sqrt
    } else if std::ptr::fn_addr_eq(f, m_sin as NativeFn) {
        FastMath::Sin
    } else if std::ptr::fn_addr_eq(f, m_cos as NativeFn) {
        FastMath::Cos
    } else if std::ptr::fn_addr_eq(f, m_log as NativeFn) {
        FastMath::Log
    } else if std::ptr::fn_addr_eq(f, m_fround as NativeFn) {
        FastMath::Fround
    } else if std::ptr::fn_addr_eq(f, m_min as NativeFn) {
        FastMath::Min
    } else if std::ptr::fn_addr_eq(f, m_max as NativeFn) {
        FastMath::Max
    } else if std::ptr::fn_addr_eq(f, m_imul as NativeFn) {
        FastMath::Imul
    } else {
        FastMath::None
    }
}

math1!(m_round, math_round);

fn m_sum_precise(vm: &mut Vm, _this: Value, args: &[Value], callee: Id) -> Res {
    // The reference's prelude `Math$sumPrecise`: a back-edge per value, then `$SumPrecise`.
    super::fuel::method(vm);
    let source = arg(args, 0);
    if !vm.is_iterable(&source) {
        return Err(vm.not_iterable(&source, crate::bytecode::ITER_FOR_OF));
    }
    let values = vm.new_array(Vec::new());
    crate::native::enter_for_of_sub(
        vm,
        crate::native::NativeOp::Callbacks,
        super::object::SUB_SUM_PRECISE,
        callee,
        Value::Undef,
        source,
        &[values],
    )
}

/// `Math.sumPrecise` over its values: its own slot is the numbers read so far, an internal array.
pub(crate) struct SumPrecise;

impl crate::native::ForOf for SumPrecise {
    fn item(vm: &mut Vm, fr: crate::native::Frame, x: Value) -> Result<crate::native::Flow, Value> {
        let Value::Num(_) = x else {
            return Err(vm.type_error("Math.sumPrecise expects an iterable of numbers."));
        };
        let values = fr
            .get(vm, crate::native::FOR_OF_SLOTS)
            .as_obj()
            .unwrap_or(0);
        let Kind::Array(items) = &mut vm.heap[values as usize].kind else {
            return Ok(crate::native::Flow::Next);
        };
        if items.len() >= vm.gc.max_array_len as usize {
            return Err(vm.range_error("Invalid array length"));
        }
        items.push(crate::value::Slot::pack(x));
        Ok(crate::native::Flow::Next)
    }

    fn finish(vm: &mut Vm, fr: crate::native::Frame) -> Res {
        let values = fr
            .get(vm, crate::native::FOR_OF_SLOTS)
            .as_obj()
            .unwrap_or(0);
        let values: Vec<f64> = match &vm.heap[values as usize].kind {
            Kind::Array(items) => items.iter().map(|s| s.as_num()).collect(),
            _ => Vec::new(),
        };
        super::fuel::native(vm);
        vm.bytecode_builtin();
        Ok(Value::Num(super::numfmt::sum_precise(&values)))
    }
}

fn m_atan2(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    if args.iter().take(2).any(|v| matches!(v, Value::Obj(_))) {
        return math(vm, &two(args), |xs| xs[0].atan2(xs[1]));
    }
    let (y, x) = (n0(vm, args)?, n1(vm, args)?);
    Ok(Value::Num(y.atan2(x)))
}

fn m_pow(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    if args.iter().take(2).any(|v| matches!(v, Value::Obj(_))) {
        return math(vm, &two(args), |xs| crate::vm::js_pow(xs[0], xs[1]));
    }
    let (x, y) = (n0(vm, args)?, n1(vm, args)?);
    Ok(Value::Num(crate::vm::js_pow(x, y)))
}

#[inline(always)]
pub(crate) fn imul(x: f64, y: f64) -> f64 {
    (to_uint32(x) as i32).wrapping_mul(to_uint32(y) as i32) as f64
}

fn m_imul(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    if args.iter().take(2).any(|v| matches!(v, Value::Obj(_))) {
        return math(vm, &two(args), |xs| imul(xs[0], xs[1]));
    }
    let (x, y) = (n0(vm, args)?, n1(vm, args)?);
    Ok(Value::Num(imul(x, y)))
}

fn m_max(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    fuel::with_primitive_list(vm, &[Hint::Number], args, false, |vm, args| {
        let mut r = f64::NEG_INFINITY;
        for a in args {
            let x = vm.number_of(a)?;
            if x.is_nan() || r.is_nan() {
                r = f64::NAN;
            } else if x > r || (x == 0.0 && r == 0.0 && !x.is_sign_negative()) {
                r = x;
            }
        }
        Ok(Value::Num(r))
    })
}

fn m_min(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    fuel::with_primitive_list(vm, &[Hint::Number], args, false, |vm, args| {
        let mut r = f64::INFINITY;
        for a in args {
            let x = vm.number_of(a)?;
            if x.is_nan() || r.is_nan() {
                r = f64::NAN;
            } else if x < r || (x == 0.0 && r == 0.0 && x.is_sign_negative()) {
                r = x;
            }
        }
        Ok(Value::Num(r))
    })
}

fn m_hypot(vm: &mut Vm, _this: Value, args: &[Value], _: Id) -> Res {
    // Every argument converts before any is examined, so a later conversion's throw is not skipped.
    math(vm, args, hypot)
}

/// `Math.hypot` as JavaScriptCore computes it: libm for two values, a scaled sum for three, and a running scaled
/// fused sum beyond.
fn hypot(xs: &[f64]) -> f64 {
    if xs.iter().any(|x| x.is_infinite()) {
        return f64::INFINITY;
    }
    if xs.iter().any(|x| x.is_nan()) {
        return f64::NAN;
    }
    match xs {
        [] => 0.0,
        [x] => x.abs(),
        [x, y] => x.hypot(*y),
        [x, y, z] => {
            let (x, y, z) = (x.abs(), y.abs(), z.abs());
            let a = x.max(y).max(z);
            if a == 0.0 {
                return 0.0;
            }
            let (x, y, z) = (x / a, y / a, z / a);
            a * (x * x + y * y + z * z).sqrt()
        }
        _ => {
            let (mut max, mut sum) = (0.0f64, 0.0f64);
            for x in xs {
                let a = x.abs();
                if max < a {
                    let s = max / a;
                    sum = sum.mul_add(s * s, 1.0);
                    max = a;
                } else if max != 0.0 {
                    let s = a / max;
                    sum = s.mul_add(s, sum);
                }
            }
            if max == 0.0 { 0.0 } else { sum.sqrt() * max }
        }
    }
}

fn m_random(vm: &mut Vm, _this: Value, _args: &[Value], _: Id) -> Res {
    if let Some(random) = vm.host.random() {
        let res = random.next_f64();
        return match res {
            Ok(n) => Ok(Value::Num(n)),
            Err(msg) => Err(vm.error(&msg)),
        };
    }
    let mut x = vm.rng;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    vm.rng = x;
    Ok(Value::Num((x >> 11) as f64 / (1u64 << 53) as f64))
}

// The options the host's Intl.Collator reads, in its order; the boolean ones take an object as true.
const COLLATOR_OPTIONS: [&str; 7] = [
    "usage",
    "localeMatcher",
    "collation",
    "numeric",
    "caseFirst",
    "sensitivity",
    "ignorePunctuation",
];

/// The locale tags and collator options of `localeCompare` with locales or options, as the reference hands them to
/// the host's Intl.Collator: the locale list and the options are read through their getters, objects among them
/// converted to strings, then resolved; what the collator refuses fails as the host's message, named for
/// `String.localeCompare`.
fn collator_options(
    vm: &mut Vm,
    c: &mut Conversions,
    locales: Value,
    options: Value,
) -> Result<(Vec<String>, crate::locale::CollatorOptions), Value> {
    if matches!(locales, Value::Null) || matches!(options, Value::Null) {
        return Err(vm.type_error(
            "String.localeCompare cannot take null locales or options; pass undefined for the defaults.",
        ));
    }
    let locale_list = locales.as_obj().filter(|id| !vm.is_namespace(*id));
    let option_obj = options.as_obj().filter(|id| !vm.is_namespace(*id));
    let read = vm.reading(|vm| {
        let mut values = Vec::new();
        if let Some(id) = locale_list {
            let lk = vm.names.length;
            let len = match vm.get_obj(id, lk) {
                Value::Num(n) if n.is_finite() && n > 0.0 => n.trunc(),
                Value::Num(n) if n == f64::INFINITY => n,
                _ => 0.0,
            };
            if len > vm.gc.max_array_len as f64 {
                return Err(vm.range_error("Invalid array length"));
            }
            for i in 0..len as usize {
                values.push(vm.get_elem(&Value::Obj(id), &Value::Num(i as f64))?);
            }
        }
        if let Some(id) = option_obj {
            for (i, key) in COLLATOR_OPTIONS.iter().enumerate() {
                let k = vm.atoms.intern_static(key);
                let v = vm.get_obj(id, k);
                let flag = i == 3 || i == 6;
                values.push(if flag && matches!(v, Value::Obj(_)) {
                    Value::Bool(true)
                } else {
                    v
                });
            }
        }
        Ok(values)
    })?;
    let values = c.converted(vm, &[Hint::String], &read, false)?.into_owned();
    let n = if locale_list.is_some() {
        values.len() - if option_obj.is_some() { 7 } else { 0 }
    } else {
        0
    };
    let tags: Vec<Value> = match locale_list {
        Some(_) => values[..n].to_vec(),
        None => match locales {
            Value::Str(_) => vec![locales],
            _ => Vec::new(),
        },
    };
    let opts: Vec<Value> = match option_obj {
        Some(_) => values[n..].to_vec(),
        None => vec![Value::Undef; 7],
    };
    resolve_collator(vm, &tags, &opts)
}

/// Validates the host collator's locale tags and resolves its options.
fn resolve_collator(
    vm: &mut Vm,
    tags: &[Value],
    opts: &[Value],
) -> Result<(Vec<String>, crate::locale::CollatorOptions), Value> {
    use crate::locale::{CaseFirst, CollatorOptions, Sensitivity, Usage};
    let range = |vm: &mut Vm, m: String| vm.range_error(&format!("String.localeCompare: {m}"));
    let mut texts = Vec::with_capacity(tags.len());
    for t in tags {
        let Value::Str(t) = t else {
            return Err(
                vm.type_error("String.localeCompare: locale value must be a string or object")
            );
        };
        let text = vm.text(*t).to_owned();
        if text.contains('_') || icu_locale_core::Locale::try_from_str(&text).is_err() {
            return Err(range(vm, format!("invalid language tag: {text}")));
        }
        texts.push(text);
    }
    // An option's string, by ToString; `None` when it is undefined.
    let text = |vm: &mut Vm, v: &Value| -> Result<Option<String>, Value> {
        Ok(match v {
            Value::Undef => None,
            v => {
                let s = vm.string_of(v)?;
                Some(vm.text(s).to_owned())
            }
        })
    };
    let choose = |vm: &mut Vm,
                  v: &Value,
                  key: &str,
                  allowed: &[&str],
                  said: &str|
     -> Result<Option<String>, Value> {
        match text(vm, v)? {
            Some(t) if !allowed.contains(&t.as_str()) => {
                Err(range(vm, format!("{key} must be either {said}")))
            }
            t => Ok(t),
        }
    };
    let usage = choose(
        vm,
        &opts[0],
        "usage",
        &["sort", "search"],
        "\"sort\" or \"search\"",
    )?;
    choose(
        vm,
        &opts[1],
        "localeMatcher",
        &["lookup", "best fit"],
        "\"lookup\" or \"best fit\"",
    )?;
    let collation = text(vm, &opts[2])?;
    if let Some(co) = &collation {
        let well_formed = !co.is_empty()
            && co.split('-').all(|p| {
                (3..=8).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphanumeric())
            });
        if !well_formed {
            return Err(range(
                vm,
                "collation is not a well-formed collation value".to_owned(),
            ));
        }
    }
    let numeric = match &opts[3] {
        Value::Undef => None,
        v => Some(vm.truthy(v)),
    };
    let case_first = choose(
        vm,
        &opts[4],
        "caseFirst",
        &["upper", "lower", "false"],
        "\"upper\", \"lower\", or \"false\"",
    )?;
    let sensitivity = choose(
        vm,
        &opts[5],
        "sensitivity",
        &["base", "accent", "case", "variant"],
        "\"base\", \"accent\", \"case\", or \"variant\"",
    )?;
    let ignore_punctuation = match &opts[6] {
        Value::Undef => false,
        v => vm.truthy(v),
    };
    let options = CollatorOptions {
        usage: match usage.as_deref() {
            Some("search") => Usage::Search,
            _ => Usage::Sort,
        },
        collation,
        numeric,
        case_first: case_first.map(|cf| match cf.as_str() {
            "upper" => CaseFirst::Upper,
            "lower" => CaseFirst::Lower,
            _ => CaseFirst::False,
        }),
        sensitivity: sensitivity.map(|s| match s.as_str() {
            "base" => Sensitivity::Base,
            "accent" => Sensitivity::Accent,
            "case" => Sensitivity::Case,
            _ => Sensitivity::Variant,
        }),
        ignore_punctuation,
    };
    Ok((texts, options))
}

/// Compares with ICU4X (`IcuLocale`): with the reference host's default collation when the call passed neither locales
/// nor options, else with the collator its locale tags and resolved options make.
#[cfg(feature = "locale")]
pub(crate) fn collate(
    a: StrRef,
    b: StrRef,
    tags: &[String],
    options: Option<&crate::locale::CollatorOptions>,
) -> std::cmp::Ordering {
    use crate::locale::{CaseFirst, Sensitivity, Usage};
    use icu_collator::options::{AlternateHandling, CaseLevel, CollatorOptions, Strength};
    use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering, CollationType};
    use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};
    let Some(resolved) = options else {
        // The root collation the reference's host uses for its default locale (en-US), built once per process.
        static COLLATOR: std::sync::LazyLock<Option<CollatorBorrowed<'static>>> =
            std::sync::LazyLock::new(|| {
                Collator::try_new(Default::default(), CollatorOptions::default()).ok()
            });
        static PRIMARY: std::sync::LazyLock<Option<CollatorBorrowed<'static>>> =
            std::sync::LazyLock::new(|| {
                let mut options = CollatorOptions::default();
                options.strength = Some(Strength::Primary);
                Collator::try_new(Default::default(), options).ok()
            });
        return match (COLLATOR.as_ref(), PRIMARY.as_ref()) {
            (Some(c), Some(p)) if a.units.is_some() || b.units.is_some() => {
                compare_lone(c, p, &a.utf16(), &b.utf16())
            }
            (Some(c), _) => c.compare(a.s, b.s),
            _ => a.cmp16(b),
        };
    };
    // The first tag, else the host's default locale, en-US.
    let locale = tags
        .first()
        .and_then(|t| icu_locale_core::Locale::try_from_str(t).ok())
        .unwrap_or(icu_locale_core::locale!("en-US"));
    let mut prefs = CollatorPreferences::from(&locale);
    // An option overrides the locale's own extension keyword.
    if let Some(n) = resolved.numeric {
        prefs.numeric_ordering = Some(if n {
            CollationNumericOrdering::True
        } else {
            CollationNumericOrdering::False
        });
    }
    if let Some(cf) = resolved.case_first {
        prefs.case_first = Some(match cf {
            CaseFirst::Upper => CollationCaseFirst::Upper,
            CaseFirst::Lower => CollationCaseFirst::Lower,
            CaseFirst::False => CollationCaseFirst::False,
        });
    }
    let named = |co: &str| {
        Some(match co {
            "compat" => CollationType::Compat,
            "dict" => CollationType::Dict,
            "emoji" => CollationType::Emoji,
            "eor" => CollationType::Eor,
            "phonebk" => CollationType::Phonebk,
            "phonetic" => CollationType::Phonetic,
            "pinyin" => CollationType::Pinyin,
            "searchjl" => CollationType::Searchjl,
            "stroke" => CollationType::Stroke,
            "trad" => CollationType::Trad,
            "unihan" => CollationType::Unihan,
            "zhuyin" => CollationType::Zhuyin,
            // `standard` and `search` are chosen by `usage`, not by name.
            _ => return None,
        })
    };
    if let Some(t) = resolved.collation.as_deref().and_then(named) {
        prefs.collation_type = Some(t);
    }
    if resolved.usage == Usage::Search {
        prefs.collation_type = Some(CollationType::Search);
    }
    let mut options = CollatorOptions::default();
    match resolved.sensitivity {
        Some(Sensitivity::Base) => options.strength = Some(Strength::Primary),
        Some(Sensitivity::Accent) => options.strength = Some(Strength::Secondary),
        Some(Sensitivity::Case) => {
            options.strength = Some(Strength::Primary);
            options.case_level = Some(CaseLevel::On);
        }
        _ => options.strength = Some(Strength::Tertiary),
    }
    if resolved.ignore_punctuation {
        options.alternate_handling = Some(AlternateHandling::Shifted);
    }
    let Ok(collator) = Collator::try_new(prefs, options) else {
        return a.cmp16(b);
    };
    collator.compare_utf16(&a.utf16(), &b.utf16())
}

#[cfg(all(test, feature = "compiler"))]
mod tests {
    use super::*;

    #[test]
    fn noop_trim_case_and_slice_reuse_str_id_and_clear_builder() {
        let rt = crate::Runtime::make();
        let mut session = rt
            .live_session("return undefined;", &crate::ProgramOptions::new())
            .unwrap();
        session
            .enter(|ctx| {
                // End-to-end JS: no-op trim/case/slice preserve exact StrId.
                let arr = ctx
                    .eval_module(
                        r#"
                        const lower = "hello_world_123";
                        const upper = "HELLO_WORLD_123";
                        return [
                            lower,
                            lower.trim(),
                            lower.trimStart(),
                            lower.trimEnd(),
                            lower.toLowerCase(),
                            lower.slice(0),
                            lower.substring(0),
                            lower.substr(0),
                            upper,
                            upper.toUpperCase(),
                        ];
                        "#,
                        "noop_str.js",
                    )
                    .unwrap();
                let mut str_id = |i: u32| match ctx.get_index(arr, i).unwrap().v {
                    Value::Str(id) => id,
                    other => panic!("expected Str at {i}, got {other:?}"),
                };
                let base_id = str_id(0);
                for i in 1..=7 {
                    assert_eq!(str_id(i), base_id, "no-op at index {i} should reuse StrId");
                }
                let upper_id = str_id(8);
                assert_eq!(str_id(9), upper_id, "no-op toUpperCase should reuse StrId");

                // End-to-end JS: `+=` builder mutation must not corrupt returned no-op aliases.
                let aliased = ctx
                    .eval_module(
                        r#"
                        let b = "alpha";
                        for (let i = 0; i < 32; i++) b += "a";
                        const t1 = b.trim();
                        const t2 = b.trimStart();
                        const t3 = b.trimEnd();
                        const t4 = b.toLowerCase();
                        const t5 = b.slice(0);
                        const t6 = b.substring(0);
                        const t7 = b.substr(0);
                        b += "_MUTATED";
                        return [
                            t1.endsWith("_MUTATED"),
                            t2.endsWith("_MUTATED"),
                            t3.endsWith("_MUTATED"),
                            t4.endsWith("_MUTATED"),
                            t5.endsWith("_MUTATED"),
                            t6.endsWith("_MUTATED"),
                            t7.endsWith("_MUTATED"),
                            b.endsWith("_MUTATED"),
                            t1 === t2 && t2 === t3 && t3 === t4 && t4 === t5 && t5 === t6 && t6 === t7,
                        ];
                        "#,
                        "builder_alias.js",
                    )
                    .unwrap();
                for i in 0..7 {
                    assert_eq!(ctx.get_index(aliased, i).unwrap().as_bool(), Some(false));
                }
                assert_eq!(ctx.get_index(aliased, 7).unwrap().as_bool(), Some(true));
                assert_eq!(ctx.get_index(aliased, 8).unwrap().as_bool(), Some(true));

                // Direct VM check: builder flag is cleared on every no-op fast path.
                let vm = ctx.vm_mut();
                let Value::Str(low_id) = vm.string_val("builder_lower".to_owned()) else {
                    panic!("expected Str");
                };
                let fns: [crate::vm::NativeFn; 7] = [
                    s_trim,
                    s_trim_start,
                    s_trim_end,
                    s_to_lower,
                    s_slice,
                    s_substring,
                    s_substr,
                ];
                for f in fns {
                    vm.atoms.set_builder(low_id);
                    assert!(vm.atoms.is_builder(low_id));
                    let out = f(vm, Value::Str(low_id), &[], 0).unwrap();
                    assert!(matches!(out, Value::Str(id) if id == low_id));
                    assert!(!vm.atoms.is_builder(low_id));
                }
                let Value::Str(up_id) = vm.string_val("BUILDER_UPPER".to_owned()) else {
                    panic!("expected Str");
                };
                vm.atoms.set_builder(up_id);
                assert!(vm.atoms.is_builder(up_id));
                let out = s_to_upper(vm, Value::Str(up_id), &[], 0).unwrap();
                assert!(matches!(out, Value::Str(id) if id == up_id));
                assert!(!vm.atoms.is_builder(up_id));
            })
            .unwrap();
    }
}
