//! Program values, strings and number formatting.

use std::fmt::Write as _;

use crate::strings::StrId;

/// Index of an object in the run's heap.
pub type Id = u32;

/// A program value. `Uninit` marks a binding in its temporal dead zone and never escapes to programs.
#[derive(Clone, Copy, Debug, Default)]
#[repr(C, u64)]
pub enum Value {
    #[default]
    Undef,
    Null,
    Bool(bool),
    Num(f64),
    Str(StrId),
    Obj(Id),
    /// A well-known symbol; only `Symbol.iterator` exists.
    Sym(u32),
    /// A BigInt: a `Kind::BigInt` heap object, which programs never see as an object.
    Big(Id),
    /// An opaque 48-bit host token packed inline into a NaN-boxed `Slot` (zero heap allocation).
    Token(u64),
    Uninit,
    /// A labeled value (Rust only, the `labels` feature, see `labels.rs`): a `Kind::Labeled` heap object holding the
    /// value and its labels, which programs never see as an object. Only a run with labels on makes one.
    #[cfg(feature = "labels")]
    Lbl(Id),
}

impl Value {
    #[inline]
    pub fn is_nullish(&self) -> bool {
        matches!(self, Value::Undef | Value::Null)
    }

    /// The number this holds, or NaN.
    #[inline]
    pub fn as_num(&self) -> f64 {
        match self {
            Value::Num(n) => *n,
            _ => f64::NAN,
        }
    }

    pub fn as_obj(&self) -> Option<Id> {
        match self {
            Value::Obj(id) => Some(*id),
            _ => None,
        }
    }

    /// Whether it may hold an object, for the checks that keep a value from referring to itself: an object, or a
    /// labeled value, whose value may be one.
    #[inline(always)]
    pub fn may_hold_obj(&self) -> bool {
        matches!(self, Value::Obj(_)) || self.is_lbl()
    }

    /// Whether it is a labeled value (see `labels.rs`): never, without the `labels` feature.
    #[cfg(feature = "labels")]
    #[inline(always)]
    pub fn is_lbl(&self) -> bool {
        matches!(self, Value::Lbl(_))
    }

    #[cfg(not(feature = "labels"))]
    #[inline(always)]
    pub fn is_lbl(&self) -> bool {
        false
    }
}

/// The shortest decimal digits that round-trip a finite positive `x`, and the power of ten of the first. Of two
/// equally close candidates JavaScript takes the even one, where Rust's formatter may take the other.
pub fn shortest_digits(x: f64) -> (String, i32) {
    let e = format!("{x:e}");
    let (mantissa, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let last = digits.as_bytes()[digits.len() - 1] - b'0';
    if last.is_multiple_of(2) || digits.len() > 17 {
        return (digits, exp);
    }
    // A tie means x is exactly halfway to a neighbour: equal to these digits followed by a 5, one way or the other.
    let k = digits.len();
    let below = format!("{}{}5", &digits[..k - 1], last - 1);
    let above = format!("{digits}5");
    let neighbour = if equals_decimal(x, &below, exp - k as i32) {
        Some(last - 1)
    } else if last < 9 && equals_decimal(x, &above, exp - k as i32) {
        Some(last + 1)
    } else {
        None
    };
    if let Some(d) = neighbour {
        let candidate = format!("{}{}", &digits[..k - 1], d);
        let text = format!("{}.{}e{}", &candidate[..1], &candidate[1..], exp);
        if text.parse::<f64>().ok() == Some(x) {
            return (candidate, exp);
        }
    }
    (digits, exp)
}

/// Whether the finite positive `x` is exactly the decimal `digits` × 10^`q`; false when that cannot be decided in
/// 128-bit integers, which only happens far from any tie a double can make.
fn equals_decimal(x: f64, digits: &str, q: i32) -> bool {
    let Ok(d) = digits.parse::<u128>() else {
        return false;
    };
    let bits = x.to_bits();
    let raw = ((bits >> 52) & 0x7ff) as i32;
    let (mut m, mut p) = if raw == 0 {
        (bits & ((1 << 52) - 1), -1074)
    } else {
        ((bits & ((1 << 52) - 1)) | (1 << 52), raw - 1075)
    };
    while m & 1 == 0 && m != 0 {
        m >>= 1;
        p += 1;
    }
    let (mut lhs, mut rhs) = (m as u128, d);
    let shift = |v: u128, n: u32| v.checked_mul(1u128.checked_shl(n)?);
    let scale = |v: u128, n: u32| v.checked_mul(10u128.checked_pow(n)?);
    let r = (|| {
        if p >= 0 {
            lhs = shift(lhs, p as u32)?;
        } else {
            rhs = shift(rhs, (-p) as u32)?;
        }
        if q >= 0 {
            rhs = scale(rhs, q as u32)?;
        } else {
            lhs = scale(lhs, (-q) as u32)?;
        }
        Some(lhs == rhs)
    })();
    r.unwrap_or(false)
}

/// An integer's decimal digits, without the formatting machinery a hot `"k" + i` would pay for.
#[inline]
pub fn write_int(out: &mut String, n: i64) {
    let mut buf = [0u8; 20];
    let mut at = buf.len();
    let mut m = n.unsigned_abs();
    loop {
        at -= 1;
        buf[at] = b'0' + (m % 10) as u8;
        m /= 10;
        if m == 0 {
            break;
        }
    }
    if n < 0 {
        out.push('-');
    }
    for &b in &buf[at..] {
        out.push(b as char);
    }
}

/// `Number.prototype.toString()` with radix 10.
pub fn num_to_string(x: f64) -> String {
    let mut out = String::new();
    write_num(&mut out, x);
    out
}

pub fn write_num(out: &mut String, x: f64) {
    if x.is_nan() {
        out.push_str("NaN");
        return;
    }
    if x == 0.0 {
        out.push('0');
        return;
    }
    if x.is_infinite() {
        out.push_str(if x > 0.0 { "Infinity" } else { "-Infinity" });
        return;
    }
    if x.fract() == 0.0 && x.abs() < 9_007_199_254_740_992.0 {
        write_int(out, x as i64);
        return;
    }
    if x < 0.0 {
        out.push('-');
    }
    let (digits, exp) = shortest_digits(x.abs());
    let k = digits.len() as i32;
    let n = exp + 1;
    if k <= n && n <= 21 {
        out.push_str(&digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if 0 < n && n <= 21 {
        out.push_str(&digits[..n as usize]);
        out.push('.');
        out.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(&digits);
    } else {
        let e = n - 1;
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if e < 0 { '-' } else { '+' });
        let _ = write!(out, "{}", e.abs());
    }
}

/// `Number.prototype.toFixed`, rounding the exact binary value half away from zero like JavaScript.
pub fn num_to_fixed(x: f64, digits: usize) -> String {
    if !x.is_finite() {
        return num_to_string(x);
    }
    match fixed_fast(x, digits) {
        Some(out) => out,
        None => fixed_exact(x, digits),
    }
}

/// `num_to_fixed` in machine arithmetic, for a number whose digits fit in 52 bits once scaled, which is nearly every
/// one a program formats. `x * 10^digits` rounds, so the part the product lost comes from a fused multiply-add, which
/// gives it exactly: together they say which way the true value rounds. `None` when they are too close to tell, or
/// the number is out of range, for `fixed_exact`.
fn fixed_fast(x: f64, digits: usize) -> Option<String> {
    const POW10: [f64; 16] = [
        1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
    ];
    let a = x.abs();
    let scale = *POW10.get(digits)?;
    let p = a * scale;
    // Below 2^52 the product's fraction is exact; a product near the smallest numbers loses more than one rounding.
    if p >= 4503599627370496.0 || (a != 0.0 && a < 1e-250) {
        return None;
    }
    let lost = a.mul_add(scale, -p);
    let floor = p.floor();
    // The true value is `floor + 0.5 + past + lost`: it rounds up from a half on.
    let past = (p - floor) - 0.5;
    let up = if past == 0.0 {
        lost >= 0.0
    } else if past.abs() > lost.abs() {
        past > 0.0
    } else {
        return None;
    };
    let n = floor as u64 + up as u64;
    let unit = 10u64.pow(digits as u32);
    let mut out = String::with_capacity(24);
    if x < 0.0 && n != 0 {
        out.push('-');
    }
    write_int(&mut out, (n / unit) as i64);
    if digits > 0 {
        out.push('.');
        let frac = n % unit;
        let mut width = 10u64.pow(digits as u32 - 1);
        while width > 0 {
            out.push((b'0' + (frac / width % 10) as u8) as char);
            width /= 10;
        }
    }
    Some(out)
}

/// `num_to_fixed` from the number's exact decimal expansion.
fn fixed_exact(x: f64, digits: usize) -> String {
    let exact = format!("{:.1100}", x.abs());
    let (int, frac) = exact.split_once('.').unwrap_or((&exact, ""));
    let mut buf: Vec<u8> = int.bytes().chain(frac.bytes().take(digits)).collect();
    let round_up = frac.as_bytes().get(digits).is_some_and(|d| *d >= b'5');
    if round_up {
        let mut i = buf.len();
        loop {
            if i == 0 {
                buf.insert(0, b'1');
                break;
            }
            i -= 1;
            if buf[i] == b'9' {
                buf[i] = b'0';
            } else {
                buf[i] += 1;
                break;
            }
        }
    }
    let split = buf.len() - digits;
    let mut out = String::new();
    let negative = x < 0.0 && buf.iter().any(|b| *b != b'0');
    if negative {
        out.push('-');
    }
    out.push_str(std::str::from_utf8(&buf[..split]).unwrap_or("0"));
    if digits > 0 {
        out.push('.');
        out.push_str(std::str::from_utf8(&buf[split..]).unwrap_or(""));
    }
    out
}

pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{9}' | '\u{a}' | '\u{b}' | '\u{c}' | '\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// ToNumber applied to a string.
pub fn str_to_num(s: &str) -> f64 {
    let t = s.trim_matches(is_js_whitespace);
    if t.is_empty() {
        return 0.0;
    }
    let (sign, body) = match t.as_bytes()[0] {
        b'+' => (1.0, &t[1..]),
        b'-' => (-1.0, &t[1..]),
        _ => (1.0, t),
    };
    if body == "Infinity" {
        return sign * f64::INFINITY;
    }
    if t.len() > 2 && body.len() == t.len() {
        let radix = match t.get(..2) {
            Some("0x" | "0X") => 16,
            Some("0o" | "0O") => 8,
            Some("0b" | "0B") => 2,
            _ => 0,
        };
        if radix != 0 {
            let mut v = 0.0f64;
            for c in t[2..].chars() {
                match c.to_digit(radix) {
                    Some(d) => v = v * radix as f64 + d as f64,
                    None => return f64::NAN,
                }
            }
            return v;
        }
    }
    if !is_decimal_literal(body) {
        return f64::NAN;
    }
    body.parse::<f64>().map(|v| sign * v).unwrap_or(f64::NAN)
}

fn is_decimal_literal(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    let int_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let mut digits = i > int_start;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let f = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        digits |= i > f;
    }
    if !digits {
        return false;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let e = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == e {
            return false;
        }
    }
    i == b.len()
}

/// The longest decimal prefix `parseFloat` accepts.
pub fn parse_float_prefix(s: &str) -> f64 {
    let t = s.trim_start_matches(is_js_whitespace);
    let b = t.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    if t[i..].starts_with("Infinity") {
        return if b.first() == Some(&b'-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    let start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i == start || &t[start..i] == "." {
        return f64::NAN;
    }
    let mantissa_end = i;
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let d = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > d {
            i = j;
        }
    }
    let end = if i > mantissa_end { i } else { mantissa_end };
    t[..end].parse::<f64>().unwrap_or(f64::NAN)
}

#[inline]
pub fn to_int32(x: f64) -> i32 {
    if (-9_007_199_254_740_992.0..9_007_199_254_740_992.0).contains(&x) {
        return (x as i64) as i32;
    }
    to_int32_slow(x)
}

#[cold]
#[inline(never)]
fn to_int32_slow(x: f64) -> i32 {
    if !x.is_finite() {
        return 0;
    }
    let m = x.trunc().rem_euclid(4294967296.0);
    m as u32 as i32
}

pub fn to_uint32(x: f64) -> u32 {
    to_int32(x) as u32
}

/// ToIntegerOrInfinity.
pub fn to_integer(x: f64) -> f64 {
    if x.is_nan() { 0.0 } else { x.trunc() + 0.0 }
}

/// If `s` is a canonical array index ("0", "17", not "01"), returns it.
pub fn index_of_key(s: &str) -> Option<u32> {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 10 || (b.len() > 1 && b[0] == b'0') {
        return None;
    }
    let mut v: u64 = 0;
    for c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (c - b'0') as u64;
    }
    if v < u32::MAX as u64 {
        Some(v as u32)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_formatting() {
        assert_eq!(num_to_string(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(num_to_string(1e21), "1e+21");
        assert_eq!(num_to_string(1.5e-7), "1.5e-7");
        assert_eq!(num_to_string(123456789012.0), "123456789012");
        assert_eq!(num_to_string(-1e-7), "-1e-7");
        assert_eq!(num_to_string(0.000001), "0.000001");
        assert_eq!(num_to_fixed(1.23456, 2), "1.23");
        assert_eq!(num_to_fixed(2.5, 0), "3");
        assert_eq!(num_to_fixed(1.005, 2), "1.00");
    }

    #[test]
    fn string_to_number() {
        assert_eq!(str_to_num(" 3.5 "), 3.5);
        assert!(str_to_num("x").is_nan());
        assert!(str_to_num("inf").is_nan());
        assert_eq!(str_to_num(""), 0.0);
        assert_eq!(str_to_num("0x1f"), 31.0);
        assert_eq!(parse_float_prefix("2.5e1x"), 25.0);
        assert!(str_to_num("\u{180e}").is_nan());
        assert!(str_to_num("1\u{180e}").is_nan());
    }

    #[test]
    fn to_int32_fast_matches_slow() {
        let mut cases = vec![
            0.0,
            -0.0,
            f64::from_bits(1),
            f64::from_bits(0x8000_0000_0000_0001),
            f64::MIN_POSITIVE,
            -f64::MIN_POSITIVE,
            0.1,
            -0.1,
            0.5,
            -0.5,
            0.9,
            -0.9,
            1.0,
            -1.0,
            1.5,
            -1.5,
            1.999_999_999,
            -1.999_999_999,
            (i32::MAX - 1) as f64,
            i32::MAX as f64,
            i32::MAX as f64 + 0.5,
            i32::MAX as f64 + 1.0,
            i32::MAX as f64 + 2.0,
            i32::MIN as f64 + 1.0,
            i32::MIN as f64,
            i32::MIN as f64 - 0.5,
            i32::MIN as f64 - 1.0,
            i32::MIN as f64 - 2.0,
            0x8000_0000u32 as f64,
            0xdead_beefu32 as f64,
            0xff00_0000u32 as f64,
            0xffff_fffeu32 as f64,
            0xffff_ffffu32 as f64,
            -(0x8000_0000u32 as f64),
            -(0xdead_beefu32 as f64),
            -(0xff00_0000u32 as f64),
            -(0xffff_ffffu32 as f64),
            4_294_967_295.0,
            4_294_967_295.9,
            4_294_967_296.0,
            4_294_967_297.0,
            4_294_967_301.0,
            -4_294_967_295.0,
            -4_294_967_295.9,
            -4_294_967_296.0,
            -4_294_967_297.0,
            -4_294_967_301.0,
            (1u64 << 32) as f64 + 0x8000_0000u32 as f64,
            -((1u64 << 32) as f64 + 0x8000_0000u32 as f64),
            4_503_599_627_370_496.0,
            -4_503_599_627_370_496.0,
            9_007_199_254_740_990.0,
            9_007_199_254_740_991.0,
            9_007_199_254_740_992.0,
            9_007_199_254_740_994.0,
            -9_007_199_254_740_990.0,
            -9_007_199_254_740_991.0,
            -9_007_199_254_740_992.0,
            -9_007_199_254_740_994.0,
            9_223_372_036_854_775_808.0,
            -9_223_372_036_854_775_808.0,
            1e20,
            -1e20,
            1e30,
            -1e30,
            f64::MAX,
            f64::MIN,
            f64::NAN,
            f64::from_bits(0x7ff8_0000_0000_0001),
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        // Adjacent ULPs around every signed/unsigned/safe-integer boundary.
        for b in [
            2_147_483_648.0f64,
            -2_147_483_648.0,
            4_294_967_296.0,
            -4_294_967_296.0,
            9_007_199_254_740_992.0,
            -9_007_199_254_740_992.0,
        ] {
            let bits = b.to_bits();
            cases.push(f64::from_bits(bits - 1));
            cases.push(f64::from_bits(bits + 1));
        }
        for x in cases {
            assert_eq!(
                to_int32(x),
                to_int32_slow(x),
                "to_int32 mismatch for {x:?} (bits={:#018x})",
                x.to_bits()
            );
            assert_eq!(
                to_uint32(x),
                to_int32_slow(x) as u32,
                "to_uint32 mismatch for {x:?}"
            );
        }
        // Spot-check exact ECMA-262 values for unsigned 32-bit bitmasks and safe-int boundaries.
        assert_eq!(to_int32(0x8000_0000u32 as f64), i32::MIN);
        assert_eq!(to_int32(0xff00_0000u32 as f64), -16_777_216);
        assert_eq!(to_int32(0xdead_beefu32 as f64), 0xdead_beefu32 as i32);
        assert_eq!(to_int32(0xffff_ffffu32 as f64), -1);
        assert_eq!(to_int32(9_007_199_254_740_991.0), -1);
        assert_eq!(to_int32(-9_007_199_254_740_991.0), 1);
        assert_eq!(to_int32(9_007_199_254_740_992.0), 0);
        assert_eq!(to_int32(-9_007_199_254_740_992.0), 0);

        // Deterministic sweep across arbitrary bit patterns and scaled doubles in [-2^53, 2^53).
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..50_000 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            let raw = f64::from_bits(s);
            assert_eq!(to_int32(raw), to_int32_slow(raw), "raw {raw:?}");
            let signed = ((s as i64) >> 10) as f64 + ((s & 0xff) as f64) / 256.0;
            assert_eq!(to_int32(signed), to_int32_slow(signed), "signed {signed:?}");
        }
    }
}

/// Bitmask for the 48-bit immediate payload of [`Value::Token`].
pub const TOKEN_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

const QNAN: u64 = 0x7ff8_0000_0000_0000;
#[cfg(not(feature = "labels"))]
const TAGGED: u64 = 0xfff7_0000_0000_0000;
/// With labels, one more tag below the others: a negative NaN that `Slot::num` never makes.
#[cfg(feature = "labels")]
const TAGGED: u64 = 0xfff6_0000_0000_0000;
#[cfg(feature = "labels")]
const T_LBL: u64 = 0xfff6;
const T_TOKEN: u64 = 0xfff7;
const T_BIG: u64 = 0xfff8;
const T_UNDEF: u64 = 0xfff9;
const T_NULL: u64 = 0xfffa;
const T_BOOL: u64 = 0xfffb;
const T_STR: u64 = 0xfffc;
const T_OBJ: u64 = 0xfffd;
const T_SYM: u64 = 0xfffe;
const T_UNINIT: u64 = 0xffff;

/// A value packed into one word (NaN-boxing), for the VM stack and closure cells. Numbers are
/// their own bits, with every NaN canonicalized; other values live in the negative quiet-NaN space
/// with a 32-bit payload, except [`Value::Token`], which carries a 48-bit immediate payload.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Slot(pub u64);

impl Default for Slot {
    fn default() -> Self {
        Slot::UNDEF
    }
}

impl Slot {
    pub const UNDEF: Slot = Slot(T_UNDEF << 48);
    pub const NULL: Slot = Slot(T_NULL << 48);
    pub const UNINIT: Slot = Slot(T_UNINIT << 48);
    /// Internal negative quiet-NaN sentinel for deleted `OrderedMap` / `OrderedSet` entries
    /// (`0xffff_0000_0000_0001`). Never exposed as a JS `Value`; disjoint from every
    /// packed/canonicalized number produced by `Slot::num` / `Slot::finite`, canonical `QNAN`,
    /// `-Inf`, `Slot::UNINIT`, `T_TOKEN` (48-bit payload), and `T_LBL`.
    pub const TOMBSTONE: Slot = Slot((T_UNINIT << 48) | 1);
    pub const FALSE: Slot = Slot::bool(false);
    pub const TRUE: Slot = Slot::bool(true);

    #[inline(always)]
    pub const fn bool(b: bool) -> Slot {
        Slot((T_BOOL << 48) | b as u64)
    }

    #[inline(always)]
    pub const fn is_tombstone(self) -> bool {
        self.0 == Self::TOMBSTONE.0
    }

    #[inline(always)]
    pub const fn is_uninit(self) -> bool {
        self.0 == Self::UNINIT.0
    }

    #[inline(always)]
    pub const fn is_undef(self) -> bool {
        self.0 == Self::UNDEF.0
    }

    #[inline(always)]
    pub const fn is_nullish(self) -> bool {
        self.0 == Self::UNDEF.0 || self.0 == Self::NULL.0
    }

    #[inline(always)]
    pub fn num(f: f64) -> Slot {
        if f.is_nan() {
            Slot(QNAN)
        } else {
            Slot(f.to_bits())
        }
    }

    /// A number guaranteed not to be NaN (e.g. converted from an integer), skipping the NaN canonicalization check.
    #[inline(always)]
    pub fn finite(f: f64) -> Slot {
        debug_assert!(!f.is_nan());
        Slot(f.to_bits())
    }

    #[inline(always)]
    pub fn is_num(self) -> bool {
        self.0 < TAGGED
    }

    #[inline(always)]
    pub fn f(self) -> f64 {
        f64::from_bits(self.0)
    }

    #[inline(always)]
    pub fn is_str(self) -> bool {
        self.0 >> 48 == T_STR
    }

    /// The string id this holds.
    #[inline(always)]
    pub fn str_id(self) -> Option<StrId> {
        (self.0 >> 48 == T_STR).then_some(self.0 as u32)
    }

    #[inline(always)]
    pub fn is_big(self) -> bool {
        self.0 >> 48 == T_BIG
    }

    /// The number this holds, or NaN.
    #[inline(always)]
    pub fn as_num(self) -> f64 {
        if self.is_num() { self.f() } else { f64::NAN }
    }

    /// Whether it is a labeled value (see `labels.rs`): never, without the `labels` feature.
    #[cfg(feature = "labels")]
    #[inline(always)]
    pub fn is_lbl(self) -> bool {
        self.0 >> 48 == T_LBL
    }

    #[cfg(not(feature = "labels"))]
    #[inline(always)]
    pub fn is_lbl(self) -> bool {
        false
    }

    /// The object this holds.
    #[inline(always)]
    pub fn obj(self) -> Option<Id> {
        (self.0 >> 48 == T_OBJ).then_some(self.0 as u32)
    }

    /// A count or an index, which is never NaN.
    #[inline(always)]
    pub fn index(i: usize) -> Slot {
        Slot((i as f64).to_bits())
    }

    #[inline(always)]
    pub fn payload(self) -> u32 {
        self.0 as u32
    }

    #[inline(always)]
    pub fn pack(v: Value) -> Slot {
        match v {
            Value::Num(f) => Slot::num(f),
            Value::Undef => Slot::UNDEF,
            Value::Null => Slot(T_NULL << 48),
            Value::Bool(b) => Slot::bool(b),
            Value::Str(s) => Slot(T_STR << 48 | s as u64),
            Value::Obj(o) => Slot(T_OBJ << 48 | o as u64),
            Value::Sym(s) => Slot(T_SYM << 48 | s as u64),
            Value::Big(b) => Slot(T_BIG << 48 | b as u64),
            Value::Token(t) => Slot((T_TOKEN << 48) | (t & TOKEN_MASK)),
            Value::Uninit => Slot::UNINIT,
            #[cfg(feature = "labels")]
            Value::Lbl(l) => Slot(T_LBL << 48 | l as u64),
        }
    }

    #[inline(always)]
    pub fn get(self) -> Value {
        if self.0 < TAGGED {
            return Value::Num(f64::from_bits(self.0));
        }
        debug_assert!(
            !self.is_tombstone(),
            "tombstone slot must never be exposed as a Value"
        );
        let p = self.0 as u32;
        match self.0 >> 48 {
            T_UNDEF => Value::Undef,
            T_NULL => Value::Null,
            T_BOOL => Value::Bool(p != 0),
            T_STR => Value::Str(p),
            T_OBJ => Value::Obj(p),
            T_SYM => Value::Sym(p),
            T_BIG => Value::Big(p),
            T_TOKEN => Value::Token(self.0 & TOKEN_MASK),
            #[cfg(feature = "labels")]
            T_LBL => Value::Lbl(p),
            _ => Value::Uninit,
        }
    }
}

#[cfg(test)]
mod fixed_tests {
    use super::*;

    /// The fast path gives what the exact one gives, on numbers at and around ties and on a spread of others.
    #[test]
    fn fast_path_is_exact() {
        let mut state = 0x9e3779b97f4a7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut checked = 0;
        let mut check = |x: f64| {
            for digits in 0..=20 {
                if let Some(fast) = fixed_fast(x, digits) {
                    assert_eq!(fast, fixed_exact(x, digits), "{x:e} to {digits} digits");
                    checked += 1;
                }
            }
        };
        for x in [
            0.0, -0.0, 0.5, 1.5, 2.5, 1.005, 1.45, 8.345, 0.000001, 1e21, 123.456, -1.5, -0.0001,
            1e-7,
        ] {
            check(x);
        }
        for _ in 0..20_000 {
            let r = next();
            // A decimal with up to six places, where ties live, scaled across magnitudes; then any double.
            let decimal = (r % 2_000_000_000) as f64
                / [1.0, 10.0, 100.0, 1e3, 1e4, 1e5, 1e6][(r >> 40) as usize % 7];
            check(decimal);
            check(-decimal);
            check(decimal + 0.5);
            let any = f64::from_bits(next());
            if any.is_finite() {
                check(any);
            }
            check((next() % 1_000_000) as f64 / 1e9);
        }
        assert!(checked > 500_000, "the fast path took {checked} cases");
    }
}

#[cfg(test)]
mod slot_tests {
    use super::*;

    #[test]
    fn packing_round_trips() {
        for v in [
            Value::Num(-0.0),
            Value::Num(f64::NEG_INFINITY),
            Value::Num(1.5),
            Value::Str(7),
            Value::Obj(u32::MAX),
            Value::Big(3),
            Value::Token(0),
            Value::Token(1),
            Value::Token(0x1234_5678_9abc),
            Value::Token(TOKEN_MASK),
            #[cfg(feature = "labels")]
            Value::Lbl(9),
        ] {
            assert_eq!(format!("{:?}", Slot::pack(v).get()), format!("{v:?}"));
        }
        assert!(Slot::pack(Value::Num(f64::from_bits(0xffff_0000_0000_0001))).get_num_is_nan());
        assert!(matches!(
            Slot::pack(Value::Bool(true)).get(),
            Value::Bool(true)
        ));
        assert!(matches!(Slot::UNINIT.get(), Value::Uninit));
        assert!(Slot::pack(Value::Num(f64::NEG_INFINITY)).is_num());
        assert!(!Slot::pack(Value::Token(0)).is_num());
        assert!(!Slot::pack(Value::Token(TOKEN_MASK)).is_num());
        assert!(matches!(
            Slot::pack(Value::Token(u64::MAX)).get(),
            Value::Token(TOKEN_MASK)
        ));
        #[cfg(feature = "labels")]
        {
            let lbl_zero = Slot::pack(Value::Lbl(0));
            let lbl_max = Slot::pack(Value::Lbl(u32::MAX));
            let tok_zero = Slot::pack(Value::Token(0));
            assert!(!lbl_zero.is_num());
            assert!(lbl_zero.is_lbl());
            assert!(!tok_zero.is_lbl());
            assert_ne!(lbl_zero.0, tok_zero.0);
            assert!(matches!(lbl_max.get(), Value::Lbl(u32::MAX)));
        }
    }

    #[test]
    fn tombstone_never_collides_with_any_value_or_tag() {
        assert_eq!(std::mem::size_of::<Slot>(), 8);
        assert_eq!(std::mem::size_of::<(Slot, Slot)>(), 16);
        assert!(Slot::TOMBSTONE.is_tombstone());
        assert!(!Slot::TOMBSTONE.is_num());
        assert!(!Slot::TOMBSTONE.is_uninit());
        assert!(!Slot::TOMBSTONE.is_undef());
        assert!(!Slot::TOMBSTONE.is_nullish());
        assert!(!Slot::TOMBSTONE.is_str());
        assert!(!Slot::TOMBSTONE.is_big());
        assert!(!Slot::TOMBSTONE.is_lbl());
        assert_eq!(Slot::TOMBSTONE.obj(), None);
        assert_eq!(Slot::TOMBSTONE.str_id(), None);
        // Quiet-NaN bit pattern (sign=1, exp=0x7ff, quiet bit 51=1).
        assert_eq!(
            Slot::TOMBSTONE.0 & 0xfff8_0000_0000_0000,
            0xfff8_0000_0000_0000
        );
        assert_ne!(Slot::TOMBSTONE.0, QNAN);

        let samples = [
            Value::Undef,
            Value::Null,
            Value::Bool(false),
            Value::Bool(true),
            Value::Num(0.0),
            Value::Num(-0.0),
            Value::Num(1.0),
            Value::Num(-1.0),
            Value::Num(f64::NAN),
            Value::Num(f64::from_bits(0xffff_0000_0000_0001)),
            Value::Num(f64::from_bits(0xffff_ffff_ffff_ffff)),
            Value::Num(f64::from_bits(0x7ff8_0000_0000_0001)),
            Value::Num(f64::INFINITY),
            Value::Num(f64::NEG_INFINITY),
            Value::Num(f64::MAX),
            Value::Num(f64::MIN),
            Value::Num(f64::MIN_POSITIVE),
            Value::Num(f64::from_bits(1)),
            Value::Str(0),
            Value::Str(1),
            Value::Str(u32::MAX),
            Value::Obj(0),
            Value::Obj(1),
            Value::Obj(u32::MAX),
            Value::Sym(0),
            Value::Sym(1),
            Value::Sym(u32::MAX),
            Value::Big(0),
            Value::Big(1),
            Value::Big(u32::MAX),
            Value::Token(0),
            Value::Token(1),
            Value::Token(0x1234_5678_9abc),
            Value::Token(TOKEN_MASK),
            Value::Token(u64::MAX),
            Value::Uninit,
            #[cfg(feature = "labels")]
            Value::Lbl(0),
            #[cfg(feature = "labels")]
            Value::Lbl(1),
            #[cfg(feature = "labels")]
            Value::Lbl(u32::MAX),
        ];
        for v in samples {
            let s = Slot::pack(v);
            assert!(
                !s.is_tombstone(),
                "Slot::pack({v:?}) collided with Slot::TOMBSTONE ({:#018x})",
                s.0
            );
            assert_ne!(s.0, Slot::TOMBSTONE.0);
        }
        assert!(!Slot::UNINIT.is_tombstone());
        assert!(!Slot::UNDEF.is_tombstone());
        assert!(!Slot::NULL.is_tombstone());
        assert!(!Slot::FALSE.is_tombstone());
        assert!(!Slot::TRUE.is_tombstone());
    }

    impl Slot {
        fn get_num_is_nan(self) -> bool {
            matches!(self.get(), Value::Num(n) if n.is_nan())
        }
    }
}
