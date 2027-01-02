//! The per-run string arena and the property-key interner.
//!
//! Strings live for the whole run, like objects, so `Value` can be `Copy`. They are immutable, except that a string
//! built by `local += x` is held only by that local until the local is read, and grows in place meanwhile.
//!
//! Concatenation results are ranges of shared growable buffers: a long one starts a buffer of its own, a short one
//! goes at the end of the buffer all short results share, so making it allocates nothing. Appending to the string
//! that ends its buffer extends the buffer and makes a longer range, so `s = s + x` in a loop costs amortized linear
//! time while every earlier `s` keeps its text.
//!
//! A string that is not well-formed UTF-16 (it holds a lone surrogate) has no UTF-8 form. It keeps its code units in
//! `Strings::wtf`, and its text is a carrier: UTF-8 in which each lone surrogate is `MARK` followed by one
//! private-use character that encodes it, and a real `MARK` is doubled. The carrier is canonical, so text equality
//! is string equality and property keys work unchanged, and every allocation decodes it again, which joins a high
//! and a low surrogate brought together into their character. Code that works on code units reads `wtf` through
//! `StrRef`; text that leaves the run goes through `host_text`, where lone surrogates become U+FFFD as in UTF-8.

use std::borrow::Cow;
use std::hash::BuildHasher;
use std::sync::Arc;

use hashbrown::HashTable;
use rustc_hash::FxBuildHasher;

use crate::value::index_of_key;

pub type StrId = u32;
/// An interned property key.
pub type Atom = u32;

/// The atom of `Symbol.iterator`, unreachable from strings.
pub const SYM_ITERATOR: Atom = 0;
/// The atom of `Symbol.asyncIterator`, unreachable from strings.
pub const SYM_ASYNC_ITERATOR: Atom = 1;
/// The atom of `Symbol.toPrimitive`, unreachable from strings.
pub const SYM_TO_PRIMITIVE: Atom = 2;
/// The atom of `Symbol.toStringTag`, unreachable from strings.
pub const SYM_TO_STRING_TAG: Atom = 3;
/// The last of the well-known symbols' atoms, which are the only symbols: every atom up to it is one.
pub const SYM_LAST: Atom = SYM_TO_STRING_TAG;

const FLAG_ASCII: u8 = 1 << 0;
const FLAG_BUILDER: u8 = 1 << 1;
const FLAG_BUILTIN: u8 = 1 << 2;
const FLAG_WTF: u8 = 1 << 3;

/// Maximum UTF-8 byte length stored inline inside `StrBuf` without heap allocation.
#[cfg(target_pointer_width = "64")]
pub(crate) const INLINE_CAP: usize = 21;
#[cfg(not(target_pointer_width = "64"))]
pub(crate) const INLINE_CAP: usize = 13;

#[derive(Clone)]
enum StrRepr {
    /// Static text (`""` for empty/freed slots, or built-in names from `alloc_static`).
    Static { flags: u8, s: &'static str },
    /// Inline small-string storage (`<= INLINE_CAP` bytes, `0 B` heap). Never stores a carrier
    /// containing `MARK` so lone-surrogate `LazyWtf` entries always stay `Owned`.
    Inline {
        flags: u8,
        len: u8,
        bytes: [u8; INLINE_CAP],
    },
    /// Heap-owned immutable text (`Box<str>`). When `wtf != NO_WTF` (`FLAG_WTF` set), the text is
    /// a carrier and `Strings::wtf[wtf]` (or `BaseStrings::wtf[wtf]`) holds the UTF-16 code units.
    Owned { flags: u8, wtf: u32, s: Box<str> },
    /// Slice `off..off + len` of `Strings::grow[grow]` (shared arena, concatenation chain, or an
    /// active `+=` builder growing in place).
    Grow {
        flags: u8,
        grow: u32,
        off: u32,
        len: u32,
    },
}

#[derive(Clone)]
pub struct StrBuf {
    repr: StrRepr,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<StrBuf>() == 24);
#[cfg(not(target_pointer_width = "64"))]
const _: () = assert!(std::mem::size_of::<StrBuf>() <= 16);

pub(crate) const NO_GROW: u32 = u32::MAX;
/// The string of a freed atom.
pub(crate) const NO_ATOM: StrId = StrId::MAX;
const NO_WTF: u32 = u32::MAX;

impl StrBuf {
    /// The entry of a freed string, or of one whose entry moved to another id.
    #[inline(always)]
    pub(crate) fn empty() -> StrBuf {
        StrBuf {
            repr: StrRepr::Static {
                flags: FLAG_ASCII,
                s: "",
            },
        }
    }

    #[inline(always)]
    fn from_static(s: &'static str, flags: u8) -> StrBuf {
        StrBuf {
            repr: StrRepr::Static { flags, s },
        }
    }

    #[inline(always)]
    fn from_inline(s: &str, flags: u8) -> StrBuf {
        debug_assert_eq!(flags & FLAG_WTF, 0);
        debug_assert!(s.len() <= INLINE_CAP);
        debug_assert!((flags & FLAG_ASCII) != 0 || !has_mark(s));
        let mut bytes = [0u8; INLINE_CAP];
        bytes[..s.len()].copy_from_slice(s.as_bytes());
        StrBuf {
            repr: StrRepr::Inline {
                flags,
                len: s.len() as u8,
                bytes,
            },
        }
    }

    #[inline(always)]
    pub(crate) fn from_owned(s: Box<str>, flags: u8) -> StrBuf {
        debug_assert_eq!(flags & FLAG_WTF, 0);
        if s.len() <= INLINE_CAP && ((flags & FLAG_ASCII) != 0 || !has_mark(&s)) {
            return Self::from_inline(&s, flags);
        }
        StrBuf {
            repr: StrRepr::Owned {
                flags,
                wtf: NO_WTF,
                s,
            },
        }
    }

    #[inline(always)]
    fn from_str_or_owned(s: &str, flags: u8) -> StrBuf {
        debug_assert_eq!(flags & FLAG_WTF, 0);
        if s.len() <= INLINE_CAP && ((flags & FLAG_ASCII) != 0 || !has_mark(s)) {
            return Self::from_inline(s, flags);
        }
        StrBuf {
            repr: StrRepr::Owned {
                flags,
                wtf: NO_WTF,
                s: s.into(),
            },
        }
    }

    #[inline(always)]
    fn from_grow(grow: u32, off: u32, len: u32, flags: u8) -> StrBuf {
        debug_assert_eq!(flags & FLAG_WTF, 0);
        StrBuf {
            repr: StrRepr::Grow {
                flags,
                grow,
                off,
                len,
            },
        }
    }

    #[inline(always)]
    pub(crate) fn flags(&self) -> u8 {
        match &self.repr {
            StrRepr::Static { flags, .. }
            | StrRepr::Inline { flags, .. }
            | StrRepr::Owned { flags, .. }
            | StrRepr::Grow { flags, .. } => *flags,
        }
    }

    #[inline(always)]
    fn flags_mut(&mut self) -> &mut u8 {
        match &mut self.repr {
            StrRepr::Static { flags, .. }
            | StrRepr::Inline { flags, .. }
            | StrRepr::Owned { flags, .. }
            | StrRepr::Grow { flags, .. } => flags,
        }
    }

    #[inline(always)]
    pub(crate) fn is_ascii(&self) -> bool {
        (self.flags() & FLAG_ASCII) != 0
    }

    #[inline(always)]
    pub(crate) fn is_builder(&self) -> bool {
        (self.flags() & FLAG_BUILDER) != 0
    }

    #[inline(always)]
    pub(crate) fn set_builder(&mut self) {
        *self.flags_mut() |= FLAG_BUILDER;
    }

    #[inline(always)]
    pub(crate) fn clear_builder(&mut self) {
        *self.flags_mut() &= !FLAG_BUILDER;
    }

    #[inline(always)]
    pub(crate) fn is_builtin(&self) -> bool {
        (self.flags() & FLAG_BUILTIN) != 0
    }

    #[inline(always)]
    pub(crate) fn is_wtf(&self) -> bool {
        (self.flags() & FLAG_WTF) != 0
    }

    /// For a carrier, its index in `Strings::wtf` (or `BaseStrings::wtf`).
    #[inline(always)]
    pub(crate) fn wtf_index(&self) -> Option<usize> {
        match &self.repr {
            StrRepr::Owned { wtf, .. } if *wtf != NO_WTF => Some(*wtf as usize),
            _ => None,
        }
    }

    #[inline(always)]
    fn set_wtf(&mut self, w: u32) {
        match &mut self.repr {
            StrRepr::Owned { flags, wtf, .. } => {
                *wtf = w;
                *flags |= FLAG_WTF;
            }
            _ => unreachable!("only Owned strings can be wtf carriers"),
        }
    }

    /// For a string backed by `Strings::grow`, its buffer index; else `None`.
    #[inline(always)]
    pub(crate) fn grow_index(&self) -> Option<usize> {
        match &self.repr {
            StrRepr::Grow { grow, .. } => Some(*grow as usize),
            StrRepr::Static { .. } | StrRepr::Inline { .. } | StrRepr::Owned { .. } => None,
        }
    }

    /// Raw `grow` buffer index, or `NO_GROW` when this entry owns or borrows its text directly.
    #[inline(always)]
    pub(crate) fn grow_raw(&self) -> u32 {
        match &self.repr {
            StrRepr::Grow { grow, .. } => *grow,
            StrRepr::Static { .. } | StrRepr::Inline { .. } | StrRepr::Owned { .. } => NO_GROW,
        }
    }

    /// Text of a `Static`, `Inline`, or `Owned` entry (used for `BaseStrings`, where `Grow` never occurs).
    #[inline(always)]
    pub(crate) fn as_own_str(&self) -> &str {
        match &self.repr {
            StrRepr::Static { s, .. } => s,
            StrRepr::Inline { len, bytes, .. } => {
                std::str::from_utf8(&bytes[..*len as usize]).unwrap_or_default()
            }
            StrRepr::Owned { s, .. } => s,
            StrRepr::Grow { .. } => {
                debug_assert!(false, "BaseStrings entry cannot be Grow");
                ""
            }
        }
    }

    /// Heap bytes owned directly by this entry (`Box<str>`), excluding `Strings::grow` and
    /// `Strings::wtf`.
    #[inline(always)]
    pub(crate) fn owned_heap_bytes(&self) -> usize {
        match &self.repr {
            StrRepr::Owned { s, .. } => s.len(),
            StrRepr::Static { .. } | StrRepr::Inline { .. } | StrRepr::Grow { .. } => 0,
        }
    }
}

/// Starts an escape in a carrier text. U+10FFFF is a noncharacter, so real text almost never holds one.
pub const MARK: char = '\u{10FFFF}';
/// A lone surrogate `u` follows `MARK` as the character `PAYLOAD + (u - 0xD800)`.
const PAYLOAD: u32 = 0x10F000;
const MARK_UTF8: [u8; 4] = [0xF4, 0x8F, 0xBF, 0xBF];

/// Whether `s` holds `MARK`, so it may be a carrier.
#[inline]
pub fn has_mark(s: &str) -> bool {
    if s.is_ascii() {
        return false;
    }
    let b = s.as_bytes();
    let mut from = 0;
    while let Some(i) = b[from..].iter().position(|c| *c == 0xF4) {
        if b.get(from + i..from + i + 4) == Some(&MARK_UTF8[..]) {
            return true;
        }
        from += i + 1;
    }
    false
}

/// The text of UTF-16 code units: plain UTF-8 when they are well formed and hold no `MARK`, else the carrier.
pub fn from_units(units: &[u16]) -> String {
    let mut out = String::with_capacity(units.len());
    for r in char::decode_utf16(units.iter().copied()) {
        match r {
            Ok(MARK) => {
                out.push(MARK);
                out.push(MARK);
            }
            Ok(c) => out.push(c),
            Err(e) => {
                out.push(MARK);
                let c = PAYLOAD + (e.unpaired_surrogate() as u32 - 0xD800);
                out.push(char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER));
            }
        }
    }
    out
}

/// Appends a decoded character to text that becomes a string: a real `MARK` is doubled.
#[inline]
pub fn push_char(out: &mut String, c: char) {
    out.push(c);
    if c == MARK {
        out.push(MARK);
    }
}

/// The UTF-16 code units of a text, decoding a carrier.
pub fn units_of(text: &str) -> Vec<u16> {
    let mut out = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut buf = [0u16; 2];
    while let Some(c) = chars.next() {
        if c == MARK {
            match chars.peek().map(|n| *n as u32) {
                Some(n) if n == MARK as u32 => {
                    chars.next();
                }
                Some(n) if (PAYLOAD..PAYLOAD + 0x800).contains(&n) => {
                    chars.next();
                    out.push((0xD800 + n - PAYLOAD) as u16);
                    continue;
                }
                _ => {}
            }
        }
        out.extend_from_slice(c.encode_utf16(&mut buf));
    }
    out
}

/// The text of the code point at byte `at` of a text: one character, or the two that escape a lone surrogate or a
/// `MARK` in a carrier.
pub fn code_point_at(text: &str, at: usize) -> Option<&str> {
    let rest = text.get(at..)?;
    let mut chars = rest.chars();
    let c = chars.next()?;
    let mut end = c.len_utf8();
    if c == MARK
        && let Some(n) = chars.next()
        && (n == MARK || (PAYLOAD..PAYLOAD + 0x800).contains(&(n as u32)))
    {
        end += n.len_utf8();
    }
    Some(&rest[..end])
}

/// Text as it leaves the run for the host, logs or UTF-8 bytes: a lone surrogate becomes U+FFFD, as `TextEncoder`
/// writes it.
pub fn host_text(s: &str) -> Cow<'_, str> {
    if !has_mark(s) {
        return Cow::Borrowed(s);
    }
    Cow::Owned(String::from_utf16_lossy(&units_of(s)))
}

/// Text from outside the run, which is plain UTF-8: a `MARK` in it is real, so it is doubled to keep it.
pub fn external_text(s: String) -> String {
    if !has_mark(&s) {
        return s;
    }
    s.replace(MARK, "\u{10FFFF}\u{10FFFF}")
}
/// Concatenations shorter than this copy into a plain string.
const GROW_MIN: usize = 64;

/// Formats common JS numbers (`NaN`, `0`, `±Infinity`, safe integers) into a stack buffer with
/// zero heap allocation, matching `crate::value::write_num` bit-for-bit.
#[inline]
fn format_simple_num(x: f64, buf: &mut [u8; 24]) -> Option<&str> {
    if x.is_nan() {
        return Some("NaN");
    }
    if x == 0.0 {
        return Some("0");
    }
    if x.is_infinite() {
        return Some(if x > 0.0 { "Infinity" } else { "-Infinity" });
    }
    if x.fract() == 0.0 && x.abs() < 9_007_199_254_740_992.0 {
        let n = x as i64;
        let neg = n < 0;
        let mut v = n.unsigned_abs();
        let mut i = buf.len();
        while v > 0 {
            i -= 1;
            buf[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        if neg {
            i -= 1;
            buf[i] = b'-';
        }
        return std::str::from_utf8(&buf[i..]).ok();
    }
    None
}

#[inline(always)]
pub(crate) fn hash_str(s: &str) -> u64 {
    FxBuildHasher.hash_one(s)
}

#[inline(always)]
fn str_from_parts<'a>(
    base: Option<&'a BaseStrings>,
    base_bufs: u32,
    bufs: &'a [StrBuf],
    grow: &'a [String],
    id: StrId,
) -> &'a str {
    if id < base_bufs {
        return base.expect("base_len > 0 implies base").get(id);
    }
    match &bufs[(id - base_bufs) as usize].repr {
        StrRepr::Static { s, .. } => s,
        StrRepr::Inline { len, bytes, .. } => {
            std::str::from_utf8(&bytes[..*len as usize]).unwrap_or_default()
        }
        StrRepr::Owned { s, .. } => s,
        StrRepr::Grow {
            grow: g, off, len, ..
        } => {
            let off = *off as usize;
            grow[*g as usize]
                .get(off..off + *len as usize)
                .unwrap_or_default()
        }
    }
}

#[inline(always)]
fn delta_atom_text<'a>(
    base: Option<&'a BaseStrings>,
    base_bufs: u32,
    base_atoms: u32,
    bufs: &'a [StrBuf],
    grow: &'a [String],
    atom_str: &'a [StrId],
    a: Atom,
) -> &'a str {
    debug_assert!(a >= base_atoms);
    let id = atom_str[(a - base_atoms) as usize];
    str_from_parts(base, base_bufs, bufs, grow, id)
}

/// Immutable string and atom prefix shared across VMs via `Arc<BaseStrings>` (`builtins::image()`
/// and cached `BootImage`s).
///
/// Entries live at IDs `0..bufs.len()` and atoms `0..atom_str.len()`. Every string has
/// self-contained text (`Static` or `Owned`, `builder == false`), and any lone-surrogate carrier
/// code units live in `wtf` indexed by `StrBuf::wtf_index`.
pub(crate) struct BaseStrings {
    pub(crate) bufs: Box<[StrBuf]>,
    pub(crate) wtf: Box<[Box<[u16]>]>,
    pub(crate) map: HashTable<Atom>,
    pub(crate) atom_str: Box<[StrId]>,
    pub(crate) atom_index: Box<[u32]>,
}

impl BaseStrings {
    #[inline(always)]
    pub(crate) fn counts(&self) -> (usize, usize) {
        (self.bufs.len(), self.atom_str.len())
    }

    #[inline(always)]
    pub(crate) fn get(&self, id: StrId) -> &str {
        self.bufs[id as usize].as_own_str()
    }

    #[inline(always)]
    pub(crate) fn atom_str(&self, a: Atom) -> StrId {
        self.atom_str[a as usize]
    }

    #[inline(always)]
    pub(crate) fn text(&self, a: Atom) -> &str {
        self.get(self.atom_str(a))
    }

    #[inline(always)]
    pub(crate) fn lookup_hashed(&self, s: &str, hash: u64) -> Option<Atom> {
        self.map.find(hash, |&a| self.text(a) == s).copied()
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn lookup(&self, s: &str) -> Option<Atom> {
        self.lookup_hashed(s, hash_str(s))
    }
}

#[derive(Clone, Default)]
struct WtfBuf(Vec<Box<[u16]>>);

/// Cold storage for lone-surrogate UTF-16 code units, boxed lazily on first use so `Strings`
/// keeps its exact inline size (keeping `Vm::stack` within arm64 paired-load range).
#[derive(Clone, Default)]
pub(crate) struct LazyWtf(Option<Box<WtfBuf>>);

impl LazyWtf {
    #[inline(always)]
    fn as_slice(&self) -> &[Box<[u16]>] {
        self.0.as_deref().map_or(&[], |w| w.0.as_slice())
    }

    #[inline(always)]
    pub(crate) fn len(&self) -> usize {
        self.0.as_deref().map_or(0, |w| w.0.len())
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline(always)]
    pub(crate) fn capacity(&self) -> usize {
        self.0.as_deref().map_or(0, |w| w.0.capacity())
    }

    #[inline(always)]
    pub(crate) fn last(&self) -> Option<&[u16]> {
        self.0.as_deref().and_then(|w| w.0.last().map(|b| &**b))
    }

    #[inline(always)]
    pub(crate) fn as_vec(&self) -> Option<&Vec<Box<[u16]>>> {
        self.0.as_deref().map(|w| &w.0)
    }

    #[inline(always)]
    pub(crate) fn as_vec_mut(&mut self) -> Option<&mut Vec<Box<[u16]>>> {
        self.0.as_deref_mut().map(|w| &mut w.0)
    }

    #[inline]
    pub(crate) fn push(&mut self, units: Box<[u16]>) {
        self.0.get_or_insert_with(Box::default).0.push(units);
    }

    #[inline]
    pub(crate) fn truncate(&mut self, len: usize) {
        if let Some(w) = self.0.as_deref_mut() {
            w.0.truncate(len);
        }
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        let Some(w) = self.0.as_deref() else {
            return 0;
        };
        let mut bytes =
            std::mem::size_of::<WtfBuf>().saturating_add(crate::mem_stats::vec_bytes(&w.0));
        for units in &w.0 {
            bytes = bytes.saturating_add(units.len().saturating_mul(std::mem::size_of::<u16>()));
        }
        bytes
    }
}

impl std::ops::Index<usize> for LazyWtf {
    type Output = Box<[u16]>;

    #[inline(always)]
    fn index(&self, i: usize) -> &Box<[u16]> {
        &self.as_slice()[i]
    }
}

impl std::ops::IndexMut<usize> for LazyWtf {
    #[inline(always)]
    fn index_mut(&mut self, i: usize) -> &mut Box<[u16]> {
        &mut self.0.as_deref_mut().expect("wtf index").0[i]
    }
}

#[derive(Clone)]
pub struct Strings {
    /// Immutable shared prefix (`0..base_bufs`, `0..base_atoms`), or `None` for scratch tables.
    pub(crate) base: Option<Arc<BaseStrings>>,
    /// Cached `base.bufs.len() as u32` (`0` when `base.is_none()`).
    pub(crate) base_bufs: u32,
    /// Cached `base.atom_str.len() as u32` (`0` when `base.is_none()`).
    pub(crate) base_atoms: u32,
    /// Mutable delta strings starting at `StrId == base_bufs`.
    pub bufs: Vec<StrBuf>,
    pub(crate) grow: Vec<String>,
    /// The `grow` buffer short strings are appended to, so making one allocates nothing of its own.
    pub(crate) arena: u32,
    /// Whether `Vm::heap_meter` is active; gates `StrGc::reused` counting in `push_slow` (fits in padding after `arena`).
    pub(crate) metered: bool,
    pub(crate) wtf: LazyWtf,
    /// Mutable delta intern table (holds only atoms `>= base_atoms`), keyed by `FxHasher` of
    /// `self.text(atom)` with zero duplicate key string allocations.
    pub(crate) map: HashTable<Atom>,
    /// Mutable delta atom string IDs starting at `Atom == base_atoms`.
    pub(crate) atom_str: Vec<StrId>,
    /// Mutable delta atom array indices starting at `Atom == base_atoms`.
    pub(crate) atom_index: Vec<u32>,
    /// A new delta string at this many delta strings takes the collector's path (`push_slow`, `insert_atom_slow`): 0
    /// while a cycle runs or freed strings or atoms wait for reuse. The rest of its state is boxed, as only
    /// this is read on every allocation, and a larger `Strings` moves the VM's fields after it out of the dispatch
    /// loop's short addressing.
    pub(crate) gc_limit: usize,
    pub(crate) gc: crate::collector::LazyStrGc,
}

/// One string entry serialized in a snapshot.
pub(crate) struct SavedStr {
    pub(crate) text: String,
    pub(crate) builder: bool,
    pub(crate) builtin: bool,
}

/// A borrowed string with its ASCII flag and, for a carrier, its code units, for code-unit arithmetic.
#[derive(Clone, Copy)]
pub struct StrRef<'a> {
    pub s: &'a str,
    pub ascii: bool,
    pub units: Option<&'a [u16]>,
}

impl Strings {
    pub fn new() -> Self {
        let mut s = Strings {
            base: None,
            base_bufs: 0,
            base_atoms: 0,
            // Sized for what a fresh runtime makes (about 380 strings, 250 of them atoms), so setting one up grows none
            // of these.
            bufs: Vec::with_capacity(448),
            grow: Vec::new(),
            arena: NO_GROW,
            metered: false,
            wtf: LazyWtf::default(),
            map: HashTable::with_capacity(448),
            atom_str: Vec::with_capacity(320),
            atom_index: Vec::with_capacity(320),
            gc_limit: crate::collector::first_limit(),
            gc: Default::default(),
        };
        for name in [
            "Symbol(Symbol.iterator)",
            "Symbol(Symbol.asyncIterator)",
            "Symbol(Symbol.toPrimitive)",
            "Symbol(Symbol.toStringTag)",
        ] {
            let id = s.alloc_static(name);
            s.atom_str.push(id);
            s.atom_index.push(u32::MAX);
        }
        s
    }

    /// Creates a mutable delta table over an immutable shared `BaseStrings` prefix with zero
    /// upfront delta allocations.
    pub(crate) fn from_base(base: Arc<BaseStrings>) -> Self {
        let base_bufs = base.bufs.len() as u32;
        let base_atoms = base.atom_str.len() as u32;
        let gc_limit = crate::collector::first_limit().saturating_sub(base_bufs as usize);
        Strings {
            base: Some(base),
            base_bufs,
            base_atoms,
            bufs: Vec::new(),
            grow: Vec::new(),
            arena: NO_GROW,
            metered: false,
            wtf: LazyWtf::default(),
            map: HashTable::new(),
            atom_str: Vec::new(),
            atom_index: Vec::new(),
            gc_limit,
            gc: Default::default(),
        }
    }

    /// Freezes this string/atom table into a single immutable `Arc<BaseStrings>` prefix,
    /// materializing any `grow`-backed strings, compacting `wtf` slices, clearing `builder` flags,
    /// and merging base + delta intern maps.
    pub(crate) fn into_base(mut self) -> Arc<BaseStrings> {
        debug_assert!(!self.gc.is_init());
        let total_bufs = self.bufs_len();
        let total_atoms = self.atoms_len();
        let mut bufs = Vec::with_capacity(total_bufs);
        let mut wtf: Vec<Box<[u16]>> = Vec::new();

        if let Some(base) = &self.base {
            for b in base.bufs.iter() {
                let mut entry = b.clone();
                entry.clear_builder();
                if let Some(w) = entry.wtf_index() {
                    let nw = wtf.len() as u32;
                    wtf.push(base.wtf[w].clone());
                    entry.set_wtf(nw);
                }
                bufs.push(entry);
            }
        }
        for mut entry in self.bufs {
            let grown = match &entry.repr {
                StrRepr::Grow {
                    flags,
                    grow: g,
                    off,
                    len,
                } => Some((*flags, *g, *off, *len)),
                StrRepr::Static { .. } | StrRepr::Inline { .. } | StrRepr::Owned { .. } => None,
            };
            if let Some((flags, g, off, len)) = grown {
                let off = off as usize;
                let slice = self.grow[g as usize]
                    .get(off..off + len as usize)
                    .unwrap_or_default();
                bufs.push(StrBuf::from_str_or_owned(slice, flags & !FLAG_BUILDER));
            } else {
                entry.clear_builder();
                if let Some(w) = entry.wtf_index() {
                    let nw = wtf.len() as u32;
                    wtf.push(std::mem::take(&mut self.wtf[w]));
                    entry.set_wtf(nw);
                }
                bufs.push(entry);
            }
        }

        let mut atom_str = Vec::with_capacity(total_atoms);
        let mut atom_index = Vec::with_capacity(total_atoms);
        if let Some(base) = &self.base {
            atom_str.extend_from_slice(&base.atom_str);
            atom_index.extend_from_slice(&base.atom_index);
        }
        atom_str.extend_from_slice(&self.atom_str);
        atom_index.extend_from_slice(&self.atom_index);

        let base_map_len = self.base.as_ref().map_or(0, |b| b.map.len());
        let mut map = HashTable::with_capacity(base_map_len + self.map.len());
        if let Some(base) = self.base.take() {
            for &a in &base.map {
                let h = hash_str(bufs[atom_str[a as usize] as usize].as_own_str());
                map.insert_unique(h, a, |&existing| {
                    hash_str(bufs[atom_str[existing as usize] as usize].as_own_str())
                });
            }
        }
        for &a in &self.map {
            let h = hash_str(bufs[atom_str[a as usize] as usize].as_own_str());
            map.insert_unique(h, a, |&existing| {
                hash_str(bufs[atom_str[existing as usize] as usize].as_own_str())
            });
        }

        Arc::new(BaseStrings {
            bufs: bufs.into_boxed_slice(),
            wtf: wtf.into_boxed_slice(),
            map,
            atom_str: atom_str.into_boxed_slice(),
            atom_index: atom_index.into_boxed_slice(),
        })
    }

    #[inline(always)]
    pub(crate) fn base(&self) -> Option<&Arc<BaseStrings>> {
        self.base.as_ref()
    }

    #[inline(always)]
    pub(crate) fn has_base(&self, base: &Arc<BaseStrings>) -> bool {
        self.base.as_ref().is_some_and(|b| Arc::ptr_eq(b, base))
    }

    #[inline(always)]
    fn base_ref(&self) -> &BaseStrings {
        self.base.as_deref().expect("base_len > 0 implies base")
    }

    /// Total string slots across the shared base prefix and mutable delta table.
    #[inline(always)]
    pub fn bufs_len(&self) -> usize {
        self.base_bufs as usize + self.bufs.len()
    }

    /// Total atom slots across the shared base prefix and mutable delta table.
    #[inline(always)]
    pub fn atoms_len(&self) -> usize {
        self.base_atoms as usize + self.atom_str.len()
    }

    /// Total interned atom entries across base and delta maps.
    #[inline(always)]
    pub(crate) fn map_len(&self) -> usize {
        self.base.as_ref().map_or(0, |b| b.map.len()) + self.map.len()
    }

    #[inline(always)]
    pub(crate) fn buf(&self, id: StrId) -> &StrBuf {
        if id < self.base_bufs {
            &self.base_ref().bufs[id as usize]
        } else {
            &self.bufs[(id - self.base_bufs) as usize]
        }
    }

    #[inline(always)]
    pub(crate) fn is_ascii(&self, id: StrId) -> bool {
        self.buf(id).is_ascii()
    }

    #[inline(always)]
    pub(crate) fn is_builder(&self, id: StrId) -> bool {
        id >= self.base_bufs && self.bufs[(id - self.base_bufs) as usize].is_builder()
    }

    #[inline(always)]
    pub(crate) fn set_builder(&mut self, id: StrId) {
        if id >= self.base_bufs {
            self.bufs[(id - self.base_bufs) as usize].set_builder();
        }
    }

    #[inline(always)]
    pub(crate) fn clear_builder(&mut self, id: StrId) {
        if id >= self.base_bufs {
            self.bufs[(id - self.base_bufs) as usize].clear_builder();
        }
    }

    /// Shrinks and detaches the active short-string arena so pre-snapshot literals never share a
    /// buffer with later runtime short strings (which could otherwise pin a retired arena).
    pub(crate) fn seal_arena(&mut self) {
        if self.arena != NO_GROW {
            self.grow[self.arena as usize].shrink_to_fit();
            self.arena = NO_GROW;
        }
    }

    /// A string of text borrowed from elsewhere, routing non-carrier strings `<= INLINE_CAP`
    /// directly into inline `StrBuf` storage (`0 B` heap, without touching `arena`), and longer
    /// short ASCII strings into `alloc_str`.
    pub fn alloc_inline_str(&mut self, s: &str) -> StrId {
        if s.len() <= INLINE_CAP {
            if s.is_ascii() {
                return self.push_entry(StrBuf::from_inline(s, FLAG_ASCII));
            }
            if !has_mark(s) {
                return self.push_entry(StrBuf::from_inline(s, 0));
            }
            return self.alloc(s.to_owned());
        }
        self.alloc_str(s)
    }

    /// A string of text borrowed from elsewhere, a piece of another string as a rule. A short ASCII
    /// one goes at the end of the shared short-strings `arena` so it allocates nothing of its own.
    pub fn alloc_str(&mut self, s: &str) -> StrId {
        if s.len() >= GROW_MIN || !s.is_ascii() {
            return self.alloc(s.to_owned());
        }
        let g = self.arena();
        let mut buf = std::mem::take(&mut self.grow[g]);
        let start = buf.len();
        buf.push_str(s);
        self.push_grown(buf, g, start, true)
    }

    /// The strings a compile starts from: shares the fresh runtime's (`builtins::image`) immutable
    /// prefix with empty per-VM delta tables, keeping deterministic IDs without cloning the prefix.
    pub fn fresh() -> Self {
        Self::from_base(crate::builtins::image().atoms.clone())
    }

    #[inline]
    pub fn alloc(&mut self, s: String) -> StrId {
        let ascii = s.is_ascii();
        if !ascii {
            return self.alloc_wide(s);
        }
        if s.len() <= INLINE_CAP {
            return self.push_entry(StrBuf::from_inline(&s, FLAG_ASCII));
        }
        self.push_owned(s.into_boxed_str(), true)
    }

    /// `alloc` for text beyond ASCII, which may be a carrier.
    #[inline(never)]
    fn alloc_wide(&mut self, s: String) -> StrId {
        if has_mark(&s) {
            return self.alloc_units(&units_of(&s));
        }
        if s.len() <= INLINE_CAP {
            return self.push_entry(StrBuf::from_inline(&s, 0));
        }
        self.push_owned(s.into_boxed_str(), false)
    }

    /// A string of UTF-16 code units, which may hold lone surrogates.
    pub fn alloc_units(&mut self, units: &[u16]) -> StrId {
        let text = from_units(units);
        if !has_mark(&text) {
            let ascii = text.is_ascii();
            return self.push_owned(text.into_boxed_str(), ascii);
        }
        let id = self.push_owned(text.into_boxed_str(), false);
        let w = if self.has_free_wtf() {
            self.reuse_wtf(units.into())
        } else {
            let w = self.wtf.len() as u32;
            self.wtf.push(units.into());
            w
        };
        self.bufs[(id - self.base_bufs) as usize].set_wtf(w);
        id
    }

    /// Whether a string's text is a carrier.
    #[inline]
    pub fn is_wtf(&self, id: StrId) -> bool {
        self.buf(id).is_wtf()
    }

    pub fn alloc_static(&mut self, s: &'static str) -> StrId {
        // Built-in names, interned once each, skip a collector's path (`push_entry`): a string pushed at the end
        // with text of its own needs no colour, and setting up a run makes over a thousand.
        let flags = FLAG_BUILTIN | if s.is_ascii() { FLAG_ASCII } else { 0 };
        self.bufs.push(StrBuf::from_static(s, flags));
        self.base_bufs + (self.bufs.len() - 1) as StrId
    }

    fn push_owned(&mut self, s: Box<str>, ascii: bool) -> StrId {
        let flags = if ascii { FLAG_ASCII } else { 0 };
        self.push_entry(StrBuf::from_owned(s, flags))
    }

    #[inline]
    fn push_entry(&mut self, entry: StrBuf) -> StrId {
        if self.bufs.len() >= self.gc_limit
            && let Some(id) = self.push_slow(entry.grow_raw())
        {
            // A freed slot holds `StrBuf::empty()`, which owns nothing: see `Heap::put`.
            debug_assert!(id >= self.base_bufs);
            let old = std::mem::replace(&mut self.bufs[(id - self.base_bufs) as usize], entry);
            debug_assert!(matches!(old.repr, StrRepr::Static { s: "", .. }));
            std::mem::forget(old);
            return id;
        }
        if self.bufs.len() == self.bufs.capacity() {
            crate::collector::grow_arena(&mut self.bufs);
        }
        self.bufs.push(entry);
        self.base_bufs + (self.bufs.len() - 1) as StrId
    }

    /// A new shared buffer holding `s`; a collector may give it the index of a dropped one.
    #[inline]
    fn new_grow(&mut self, s: String) -> usize {
        if self.has_free_grow() {
            return self.reuse_grow(s);
        }
        self.grow.push(s);
        self.grow.len() - 1
    }

    #[inline]
    pub fn get(&self, id: StrId) -> &str {
        str_from_parts(
            self.base.as_deref(),
            self.base_bufs,
            &self.bufs,
            &self.grow,
            id,
        )
    }

    /// The concatenation of `parts`, which must not be empty. Extends the first part's buffer when it ends there.
    /// A short ASCII string joined with a number's text (`"k" + i`, `i + "k"`): one new string, the number written
    /// straight into it. `None` for a string this does not take, which `concat` joins instead.
    pub fn concat_num(&mut self, s: StrId, n: f64, num_first: bool) -> Option<StrId> {
        if self.is_wtf(s) || self.byte_len(s) + 24 >= GROW_MIN {
            return None;
        }
        let ascii = self.is_ascii(s);
        let mut num_buf = [0u8; 24];
        if let Some(num_s) = format_simple_num(n, &mut num_buf) {
            let s_len = self.byte_len(s);
            let total = s_len + num_s.len();
            if total <= INLINE_CAP {
                let mut bytes = [0u8; INLINE_CAP];
                let s_bytes = self.get(s).as_bytes();
                if num_first {
                    bytes[..num_s.len()].copy_from_slice(num_s.as_bytes());
                    bytes[num_s.len()..total].copy_from_slice(s_bytes);
                } else {
                    bytes[..s_len].copy_from_slice(s_bytes);
                    bytes[s_len..total].copy_from_slice(num_s.as_bytes());
                }
                if ascii || std::str::from_utf8(&bytes[..total]).is_ok_and(|t| !has_mark(t)) {
                    let flags = if ascii { FLAG_ASCII } else { 0 };
                    return Some(self.push_entry(StrBuf {
                        repr: StrRepr::Inline {
                            flags,
                            len: total as u8,
                            bytes,
                        },
                    }));
                }
            }
        }
        if self.arena == NO_GROW {
            let mut tmp = String::with_capacity(self.byte_len(s) + 24);
            if !num_first {
                tmp.push_str(self.get(s));
            }
            crate::value::write_num(&mut tmp, n);
            if num_first {
                tmp.push_str(self.get(s));
            }
            if tmp.len() <= INLINE_CAP && (ascii || !has_mark(&tmp)) {
                let flags = if ascii { FLAG_ASCII } else { 0 };
                return Some(self.push_entry(StrBuf::from_inline(&tmp, flags)));
            }
            let g = self.arena();
            let mut buf = std::mem::take(&mut self.grow[g]);
            let start = buf.len();
            buf.push_str(&tmp);
            return Some(self.push_grown(buf, g, start, ascii));
        }
        let g = self.arena as usize;
        let mut buf = std::mem::take(&mut self.grow[g]);
        let start = buf.len();
        if !num_first {
            self.append_to(&mut buf, g, s);
        }
        crate::value::write_num(&mut buf, n);
        if num_first {
            self.append_to(&mut buf, g, s);
        }
        if buf.len() - start <= INLINE_CAP {
            let slice = &buf[start..];
            if ascii || !has_mark(slice) {
                let flags = if ascii { FLAG_ASCII } else { 0 };
                let entry = StrBuf::from_inline(slice, flags);
                buf.truncate(start);
                self.grow[g] = buf;
                return Some(self.push_entry(entry));
            }
        }
        Some(self.push_grown(buf, g, start, ascii))
    }

    /// A number's text, stored inline in `StrBuf` when `<= INLINE_CAP` or else in the short arena.
    pub fn alloc_num(&mut self, n: f64) -> StrId {
        let mut num_buf = [0u8; 24];
        if let Some(s) = format_simple_num(n, &mut num_buf)
            && s.len() <= INLINE_CAP
        {
            return self.push_entry(StrBuf::from_inline(s, FLAG_ASCII));
        }
        if self.arena == NO_GROW {
            let mut tmp = String::with_capacity(24);
            crate::value::write_num(&mut tmp, n);
            if tmp.len() <= INLINE_CAP {
                return self.push_entry(StrBuf::from_inline(&tmp, FLAG_ASCII));
            }
            return self.push_owned(tmp.into_boxed_str(), true);
        }
        let g = self.arena as usize;
        let mut buf = std::mem::take(&mut self.grow[g]);
        let start = buf.len();
        crate::value::write_num(&mut buf, n);
        if buf.len() - start <= INLINE_CAP {
            let entry = StrBuf::from_inline(&buf[start..], FLAG_ASCII);
            buf.truncate(start);
            self.grow[g] = buf;
            return self.push_entry(entry);
        }
        self.push_grown(buf, g, start, true)
    }

    /// The index of the short strings' buffer, made on first use.
    fn arena(&mut self) -> usize {
        if self.arena == NO_GROW {
            self.arena = self.new_grow(String::with_capacity(1024)) as u32;
        }
        self.arena as usize
    }

    /// A string of the text `buf` got from `start` on, `buf` going back to `grow[g]` it was taken from.
    fn push_grown(&mut self, buf: String, g: usize, start: usize, ascii: bool) -> StrId {
        let len = (buf.len() - start) as u32;
        self.grow[g] = buf;
        let flags = if ascii { FLAG_ASCII } else { 0 };
        self.push_entry(StrBuf::from_grow(g as u32, start as u32, len, flags))
    }

    /// Whether a concatenation starting with `first` appends to its buffer in place (`concat`), copying only the rest.
    pub(crate) fn appends_in_place(&self, first: StrId) -> bool {
        if first < self.base_bufs {
            return false;
        }
        match &self.bufs[(first - self.base_bufs) as usize].repr {
            StrRepr::Grow { grow, off, len, .. } => {
                self.grow[*grow as usize].len() == (*off + *len) as usize
            }
            StrRepr::Static { .. } | StrRepr::Inline { .. } | StrRepr::Owned { .. } => false,
        }
    }

    /// The length of `id`'s text in bytes, `get(id).len()` without slicing it.
    pub(crate) fn byte_len(&self, id: StrId) -> usize {
        match &self.buf(id).repr {
            StrRepr::Static { s, .. } => s.len(),
            StrRepr::Inline { len, .. } => *len as usize,
            StrRepr::Owned { s, .. } => s.len(),
            StrRepr::Grow { len, .. } => *len as usize,
        }
    }

    pub fn concat(&mut self, parts: &[StrId]) -> StrId {
        let Some((&first, rest)) = parts.split_first() else {
            return self.alloc_static("");
        };
        let total: usize = parts.iter().map(|p| self.byte_len(*p)).sum();
        let ascii = parts.iter().all(|p| self.is_ascii(*p));
        // A carrier is never ASCII.
        if !ascii && parts.iter().any(|p| self.is_wtf(*p)) {
            return self.concat_wtf(parts, total);
        }
        if total <= INLINE_CAP {
            let mut bytes = [0u8; INLINE_CAP];
            let mut pos = 0;
            for &p in parts {
                let b = self.get(p).as_bytes();
                bytes[pos..pos + b.len()].copy_from_slice(b);
                pos += b.len();
            }
            if ascii || std::str::from_utf8(&bytes[..total]).is_ok_and(|t| !has_mark(t)) {
                let flags = if ascii { FLAG_ASCII } else { 0 };
                return self.push_entry(StrBuf {
                    repr: StrRepr::Inline {
                        flags,
                        len: total as u8,
                        bytes,
                    },
                });
            }
        }
        // The first part ends its buffer: the result extends it. Otherwise a long result starts a buffer of its own,
        // and a short one goes at the end of the short strings' buffer.
        let extend = match &self.buf(first).repr {
            StrRepr::Grow { grow, off, len, .. }
                if self.grow[*grow as usize].len() == (*off + *len) as usize =>
            {
                Some((*grow as usize, *off as usize))
            }
            _ => None,
        };
        let (g, start, rest) = if let Some((g, start)) = extend {
            (g, start, rest)
        } else if total >= GROW_MIN {
            (self.new_grow(String::with_capacity(total * 2)), 0, parts)
        } else {
            let g = self.arena();
            (g, self.grow[g].len(), parts)
        };
        let mut buf = std::mem::take(&mut self.grow[g]);
        for p in rest {
            self.append_to(&mut buf, g, *p);
        }
        self.push_grown(buf, g, start, ascii)
    }

    /// `concat` with a carrier among the parts, decoded afresh so a high and a low surrogate that meet become one
    /// character.
    #[cold]
    #[inline(never)]
    fn concat_wtf(&mut self, parts: &[StrId], total: usize) -> StrId {
        let mut out = String::with_capacity(total);
        for p in parts {
            out.push_str(self.get(*p));
        }
        self.alloc(out)
    }

    /// Appends `b` to `a` itself; only for a string that nothing else can observe.
    #[inline(never)]
    pub fn push_in_place(&mut self, a: StrId, b: StrId) {
        debug_assert!(a >= self.base_bufs);
        let b_len = self.byte_len(b);
        if b_len == 0 {
            return;
        }
        let ai = (a - self.base_bufs) as usize;
        let ascii = self.is_ascii(b);
        if !(ascii && self.bufs[ai].is_ascii()) && (self.is_wtf(a) || self.is_wtf(b)) {
            return self.push_wtf(a, b);
        }
        // Fast path: `a` already sits at the end of a non-arena `grow` buffer, so append in place.
        let fast = match &self.bufs[ai].repr {
            StrRepr::Grow {
                grow,
                off,
                len,
                flags,
            } if *grow != self.arena
                && self.grow[*grow as usize].len() == (*off + *len) as usize =>
            {
                Some((*grow, *off, *flags))
            }
            _ => None,
        };
        if let Some((grow, off, flags)) = fast {
            let g = grow as usize;
            let mut buf = std::mem::take(&mut self.grow[g]);
            self.append_to(&mut buf, g, b);
            let new_len = buf.len() as u32 - off;
            let new_flags = if ascii { flags } else { flags & !FLAG_ASCII };
            self.bufs[ai] = StrBuf::from_grow(grow, off, new_len, new_flags);
            self.grow[g] = buf;
            return;
        }
        // Otherwise promote `a` into its own `Strings::grow` buffer and append `b` (guaranteed
        // non-empty since `b_len > 0`, so `capacity() > 0` and GC never mistakes it for a free slot).
        let old_flags = self.bufs[ai].flags();
        let new_flags = if ascii {
            old_flags
        } else {
            old_flags & !FLAG_ASCII
        };
        let s = if a != b && matches!(self.bufs[ai].repr, StrRepr::Owned { .. }) {
            let prev = std::mem::replace(&mut self.bufs[ai], StrBuf::empty());
            let StrRepr::Owned { s: owned, .. } = prev.repr else {
                unreachable!()
            };
            let mut s = owned.into_string();
            s.reserve(b_len.max(s.len()));
            s.push_str(self.get(b));
            s
        } else {
            let a_len = self.byte_len(a);
            let cap = a_len.saturating_add(b_len).max(a_len.saturating_mul(2));
            let mut s = String::with_capacity(cap);
            s.push_str(self.get(a));
            s.push_str(self.get(b));
            s
        };
        let new_len = s.len() as u32;
        let g = self.new_grow(s) as u32;
        self.bufs[ai] = StrBuf::from_grow(g, 0, new_len, new_flags);
    }

    /// `push_in_place` with a carrier: the joined text is decoded afresh into `a`'s entry.
    #[cold]
    #[inline(never)]
    fn push_wtf(&mut self, a: StrId, b: StrId) {
        debug_assert!(a >= self.base_bufs);
        let ai = (a - self.base_bufs) as usize;
        let joined = format!("{}{}", self.get(a), self.get(b));
        let made = self.alloc(joined);
        let made_i = (made - self.base_bufs) as usize;
        let keep_flags = self.bufs[ai].flags() & (FLAG_BUILDER | FLAG_BUILTIN);
        // A collector may have made it in a freed slot rather than at the end.
        let mut entry = if made_i + 1 == self.bufs.len() {
            self.bufs.pop().unwrap_or_else(StrBuf::empty)
        } else {
            std::mem::replace(&mut self.bufs[made_i], StrBuf::empty())
        };
        if let Some(w) = self.bufs[ai].wtf_index() {
            self.release_wtf_builder(w);
        }
        *entry.flags_mut() |= keep_flags;
        self.bufs[ai] = entry;
    }

    /// Appends the text of `p` to `buf`, which was taken out of `grow[g]`.
    fn append_to(&self, buf: &mut String, g: usize, p: StrId) {
        if let StrRepr::Grow { grow, off, len, .. } = &self.buf(p).repr
            && *grow as usize == g
        {
            let off = *off as usize;
            buf.extend_from_within(off..off + *len as usize);
        } else {
            buf.push_str(self.get(p));
        }
    }

    #[inline]
    pub fn sref(&self, id: StrId) -> StrRef<'_> {
        if id < self.base_bufs {
            let base = self.base_ref();
            return match &base.bufs[id as usize].repr {
                StrRepr::Static { flags, s } => StrRef {
                    s,
                    ascii: (*flags & FLAG_ASCII) != 0,
                    units: None,
                },
                StrRepr::Inline { flags, len, bytes } => StrRef {
                    s: std::str::from_utf8(&bytes[..*len as usize]).unwrap_or_default(),
                    ascii: (*flags & FLAG_ASCII) != 0,
                    units: None,
                },
                StrRepr::Owned { flags, wtf, s } => StrRef {
                    s,
                    ascii: (*flags & FLAG_ASCII) != 0,
                    units: (*wtf != NO_WTF).then(|| &*base.wtf[*wtf as usize]),
                },
                StrRepr::Grow { .. } => {
                    debug_assert!(false, "BaseStrings entry cannot be Grow");
                    StrRef {
                        s: "",
                        ascii: true,
                        units: None,
                    }
                }
            };
        }
        match &self.bufs[(id - self.base_bufs) as usize].repr {
            StrRepr::Static { flags, s } => StrRef {
                s,
                ascii: (*flags & FLAG_ASCII) != 0,
                units: None,
            },
            StrRepr::Inline { flags, len, bytes } => StrRef {
                s: std::str::from_utf8(&bytes[..*len as usize]).unwrap_or_default(),
                ascii: (*flags & FLAG_ASCII) != 0,
                units: None,
            },
            StrRepr::Owned { flags, wtf, s } => StrRef {
                s,
                ascii: (*flags & FLAG_ASCII) != 0,
                units: (*wtf != NO_WTF).then(|| &*self.wtf[*wtf as usize]),
            },
            StrRepr::Grow {
                flags,
                grow: g,
                off,
                len,
            } => {
                let off = *off as usize;
                let s = self.grow[*g as usize]
                    .get(off..off + *len as usize)
                    .unwrap_or_default();
                StrRef {
                    s,
                    ascii: (*flags & FLAG_ASCII) != 0,
                    units: None,
                }
            }
        }
    }

    pub fn intern(&mut self, s: &str) -> Atom {
        let hash = hash_str(s);
        if let Some(a) = self.lookup_hashed(s, hash) {
            return self.found(a);
        }
        let ascii = s.is_ascii();
        if !ascii && has_mark(s) {
            // Keyed by the canonical carrier the string gets.
            let id = self.alloc(s.to_owned());
            return self.intern_id(id);
        }
        let id = if s.len() <= INLINE_CAP {
            let flags = if ascii { FLAG_ASCII } else { 0 };
            self.push_entry(StrBuf::from_inline(s, flags))
        } else {
            self.push_owned(Box::<str>::from(s), ascii)
        };
        self.insert_atom_with_hash(id, hash)
    }

    /// The atom for `s` if one was ever made, given its precomputed `hash_str(s)`.
    #[inline]
    fn lookup_hashed(&self, s: &str, hash: u64) -> Option<Atom> {
        if let Some(base) = self.base.as_deref()
            && let Some(a) = base.lookup_hashed(s, hash)
        {
            return Some(a);
        }
        if self.map.is_empty() {
            return None;
        }
        self.map.find(hash, |&a| self.text(a) == s).copied()
    }

    /// The atom for `s` if one was ever made; no object can have a key that has no atom.
    #[inline]
    pub fn lookup(&self, s: &str) -> Option<Atom> {
        self.lookup_hashed(s, hash_str(s))
    }

    pub fn intern_static(&mut self, s: &'static str) -> Atom {
        let hash = hash_str(s);
        if let Some(a) = self.lookup_hashed(s, hash) {
            return self.found(a);
        }
        let id = self.alloc_static(s);
        self.insert_atom_with_hash(id, hash)
    }

    pub fn intern_id(&mut self, id: StrId) -> Atom {
        let text = self.get(id);
        let hash = hash_str(text);
        if let Some(a) = self.lookup_hashed(text, hash) {
            return self.found(a);
        }
        self.clear_builder(id);
        self.insert_atom_with_hash(id, hash)
    }

    /// Live string slots, excluding freed slots waiting on the collector's free list.
    #[inline(always)]
    pub fn live_len(&self) -> usize {
        self.bufs_len().saturating_sub(self.bufs_free_len())
    }

    /// Whether live strings have reached `max`; checks `bufs_len()` first so the hot path avoids touching `gc`.
    #[inline(always)]
    pub(crate) fn at_limit(&self, max: usize) -> bool {
        self.bufs_len() >= max && self.live_len() >= max
    }

    /// Whether built-in setup made string `id`.
    pub(crate) fn is_builtin(&self, id: StrId) -> bool {
        self.buf(id).is_builtin()
    }

    /// Notes that built-in setup made string `id`, giving it text of its own first if it is in a shared buffer.
    pub(crate) fn set_builtin(&mut self, id: StrId) {
        debug_assert!(id >= self.base_bufs);
        let i = (id - self.base_bufs) as usize;
        let grow_flags = match &self.bufs[i].repr {
            StrRepr::Grow { flags, .. } => Some(*flags),
            StrRepr::Static { .. } | StrRepr::Inline { .. } | StrRepr::Owned { .. } => None,
        };
        if let Some(flags) = grow_flags {
            let entry = StrBuf::from_str_or_owned(self.get(id), flags | FLAG_BUILTIN);
            self.bufs[i] = entry;
        } else {
            *self.bufs[i].flags_mut() |= FLAG_BUILTIN;
        }
    }

    /// How many strings and atoms there are, for a snapshot's base.
    pub(crate) fn counts(&self) -> (usize, usize) {
        (self.bufs_len(), self.atoms_len())
    }

    /// The strings and atoms made after the given counts: each string's text, builder flag, and built-in provenance,
    /// and each atom's string (`None` for a freed atom).
    pub(crate) fn save_from(
        &self,
        bufs: usize,
        atoms: usize,
    ) -> (Vec<SavedStr>, Vec<Option<StrId>>) {
        let total_bufs = self.bufs_len();
        let texts = (bufs..total_bufs)
            .map(|i| SavedStr {
                text: self.get(i as StrId).to_owned(),
                builder: self.is_builder(i as StrId),
                builtin: self.is_builtin(i as StrId),
            })
            .collect();
        let total_atoms = self.atoms_len();
        let atoms = (atoms..total_atoms)
            .map(|a| {
                let id = self.atom_str(a as Atom);
                (id != NO_ATOM).then_some(id)
            })
            .collect();
        (texts, atoms)
    }

    /// Appends saved strings and atoms after the base this table has, each atom at its saved id.
    pub(crate) fn restore(
        &mut self,
        texts: Vec<SavedStr>,
        atoms: Vec<Option<StrId>>,
    ) -> Result<(), String> {
        for SavedStr {
            text,
            builder,
            builtin,
        } in texts
        {
            let id = self.alloc(text);
            if builder {
                self.set_builder(id);
            }
            if builtin {
                self.set_builtin(id);
            }
        }
        for id in atoms {
            let Some(id) = id else {
                self.free_atom_slot();
                continue;
            };
            if id as usize >= self.bufs_len() {
                return Err(format!("atom string {id} does not exist"));
            }
            let text = self.get(id);
            let hash = hash_str(text);
            if self.lookup_hashed(text, hash).is_some() {
                return Err(format!("atom {text:?} is saved twice"));
            }
            let index = index_of_key(text).unwrap_or(u32::MAX);
            // Clear any restored builder flag so the atom's backing text can never be mutated
            // in place by `push_in_place` and invalidate its hash in `self.map`.
            self.clear_builder(id);
            let a = self.atoms_len() as Atom;
            self.atom_str.push(id);
            self.atom_index.push(index);
            self.insert_map_atom(a, hash);
        }
        Ok(())
    }

    fn insert_atom_with_hash(&mut self, id: StrId, hash: u64) -> Atom {
        if self.gc_limit == 0 {
            return self.insert_atom_slow(id);
        }
        let text = self.get(id);
        debug_assert_eq!(hash, hash_str(text));
        let index = index_of_key(text).unwrap_or(u32::MAX);
        let a = self.atoms_len() as Atom;
        self.atom_str.push(id);
        self.atom_index.push(index);
        self.insert_map_atom(a, hash);
        a
    }

    /// Inserts unique delta atom `a` (already recorded in `atom_str`) into `self.map`.
    #[inline]
    pub(crate) fn insert_map_atom(&mut self, a: Atom, hash: u64) {
        let base = self.base.as_deref();
        let base_bufs = self.base_bufs;
        let base_atoms = self.base_atoms;
        let bufs = self.bufs.as_slice();
        let grow = self.grow.as_slice();
        let atom_str = self.atom_str.as_slice();
        self.map.insert_unique(hash, a, |&existing| {
            hash_str(delta_atom_text(
                base, base_bufs, base_atoms, bufs, grow, atom_str, existing,
            ))
        });
    }

    /// Removes delta atom `a` (whose text lives at string `id`) from the delta intern table.
    pub(crate) fn remove_map_atom(&mut self, a: Atom, id: StrId) {
        let hash = hash_str(self.get(id));
        let removed = if let Ok(entry) = self.map.find_entry(hash, |&existing| existing == a) {
            entry.remove();
            true
        } else {
            false
        };
        debug_assert!(
            removed || a <= SYM_LAST,
            "delta atom {a} missing from intern table under hash of string {id}"
        );
        if !removed {
            self.remove_map_atom_fallback(a);
        }
    }

    #[cold]
    #[inline(never)]
    fn remove_map_atom_fallback(&mut self, a: Atom) {
        self.map.retain(|e| *e != a);
    }

    /// Shrinks the delta intern table to at least `min_capacity` entries, rehashing live delta
    /// atoms from their backing string text.
    pub(crate) fn shrink_map(&mut self, min_capacity: usize) {
        let base = self.base.as_deref();
        let base_bufs = self.base_bufs;
        let base_atoms = self.base_atoms;
        let bufs = self.bufs.as_slice();
        let grow = self.grow.as_slice();
        let atom_str = self.atom_str.as_slice();
        self.map.shrink_to(min_capacity, |&existing| {
            hash_str(delta_atom_text(
                base, base_bufs, base_atoms, bufs, grow, atom_str, existing,
            ))
        });
    }

    #[cfg(test)]
    pub(crate) fn reserve_map(&mut self, additional: usize) {
        let base = self.base.as_deref();
        let base_bufs = self.base_bufs;
        let base_atoms = self.base_atoms;
        let bufs = self.bufs.as_slice();
        let grow = self.grow.as_slice();
        let atom_str = self.atom_str.as_slice();
        self.map.reserve(additional, |&existing| {
            hash_str(delta_atom_text(
                base, base_bufs, base_atoms, bufs, grow, atom_str, existing,
            ))
        });
    }

    /// An atom the interner gives out: while a cycle runs, it must survive it, as everything the program comes by
    /// then does.
    #[inline(always)]
    fn found(&mut self, a: Atom) -> Atom {
        if self.gc_limit != 0 {
            return a;
        }
        // A tail call, so the interner's lookups need no frame of their own for it.
        self.shade_atom(a)
    }

    /// The string value of an atom.
    #[inline]
    pub fn atom_str(&self, a: Atom) -> StrId {
        if a < self.base_atoms {
            self.base_ref().atom_str[a as usize]
        } else {
            self.atom_str[(a - self.base_atoms) as usize]
        }
    }

    /// Checked lookup of an atom's string ID across base and delta tables.
    #[inline]
    pub(crate) fn atom_str_get(&self, a: Atom) -> Option<StrId> {
        if a < self.base_atoms {
            self.base.as_deref()?.atom_str.get(a as usize).copied()
        } else {
            self.atom_str.get((a - self.base_atoms) as usize).copied()
        }
    }

    #[inline]
    pub fn text(&self, a: Atom) -> &str {
        self.get(self.atom_str(a))
    }

    /// The array index an atom names, if it is canonical.
    #[inline]
    pub fn index(&self, a: Atom) -> Option<u32> {
        let i = if a < self.base_atoms {
            self.base_ref().atom_index[a as usize]
        } else {
            self.atom_index[(a - self.base_atoms) as usize]
        };
        if i == u32::MAX { None } else { Some(i) }
    }
}

/// Read-only string/atom lookup shared between full [`Strings`] (used during snapshot restore)
/// and compact [`ModuleStrings`] (stored in [`CompiledModule`](crate::CompiledModule)).
pub(crate) trait StrTable {
    fn get_str(&self, id: StrId) -> &str;
    fn atom_text(&self, a: Atom) -> &str;
    /// Whether atoms `0..builtins::image().atoms.atom_str.len()` match `builtins::image()`
    /// verbatim, allowing `Vm::append_rebased_module` to short-circuit base atom remapping.
    fn has_builtins_prefix(&self) -> bool;
}

impl StrTable for Strings {
    #[inline]
    fn get_str(&self, id: StrId) -> &str {
        self.get(id)
    }

    #[inline]
    fn atom_text(&self, a: Atom) -> &str {
        self.text(a)
    }

    #[inline]
    fn has_builtins_prefix(&self) -> bool {
        crate::builtins::image().seeds(self)
    }
}

/// Compact, immutable string/atom delta table stored inside a [`CompiledModule`](crate::CompiledModule).
///
/// Built-in strings and atoms (`0..base_bufs`, `0..base_atoms`) resolve directly from
/// `builtins::image().atoms` without cloning it; only strings and atoms introduced by the module
/// itself are stored here in three flat allocations (`text`, `ends`, `atom_str`).
pub(crate) struct ModuleStrings {
    /// Concatenated UTF-8 (or canonical carrier) text of all delta strings.
    text: Box<str>,
    /// Cumulative byte end offset in `text` for each delta string (`len == delta_bufs`).
    ends: Box<[u32]>,
    /// `StrId` of each delta atom beyond `builtins::image().atoms` (`len == delta_atoms`).
    atom_str: Box<[StrId]>,
}

impl ModuleStrings {
    /// Extracts the delta beyond `builtins::image().atoms` from a freshly compiled `Strings`.
    pub(crate) fn from_strings(strings: &Strings) -> Self {
        let (base_bufs, base_atoms) = crate::builtins::image().atoms.counts();
        let (total_bufs, total_atoms) = strings.counts();
        let delta_bufs = total_bufs.saturating_sub(base_bufs);
        let delta_atoms = total_atoms.saturating_sub(base_atoms);

        let total_bytes: usize = (base_bufs..total_bufs)
            .map(|i| strings.get(i as StrId).len())
            .sum();
        let mut text = String::with_capacity(total_bytes);
        let mut ends = Vec::with_capacity(delta_bufs);
        for i in base_bufs..total_bufs {
            text.push_str(strings.get(i as StrId));
            let end =
                u32::try_from(text.len()).expect("module string table exceeds u32::MAX bytes");
            ends.push(end);
        }

        let mut atom_str = Vec::with_capacity(delta_atoms);
        for a in base_atoms..total_atoms {
            atom_str.push(strings.atom_str(a as Atom));
        }

        Self {
            text: text.into_boxed_str(),
            ends: ends.into_boxed_slice(),
            atom_str: atom_str.into_boxed_slice(),
        }
    }

    /// Constructs a `ModuleStrings` from pre-validated decoded delta buffers.
    pub(crate) fn from_delta(text: Box<str>, ends: Box<[u32]>, atom_str: Box<[StrId]>) -> Self {
        Self {
            text,
            ends,
            atom_str,
        }
    }

    #[inline]
    pub(crate) fn counts(&self) -> (usize, usize) {
        let (base_bufs, base_atoms) = crate::builtins::image().atoms.counts();
        (
            base_bufs + self.ends.len(),
            base_atoms + self.atom_str.len(),
        )
    }

    #[inline]
    pub(crate) fn delta_text(&self) -> &str {
        &self.text
    }

    #[inline]
    pub(crate) fn delta_ends(&self) -> &[u32] {
        &self.ends
    }

    #[inline]
    pub(crate) fn delta_atom_str(&self) -> &[StrId] {
        &self.atom_str
    }

    #[inline]
    pub(crate) fn get(&self, id: StrId) -> &str {
        let base = &crate::builtins::image().atoms;
        let base_bufs = base.bufs.len();
        let idx = id as usize;
        if idx < base_bufs {
            base.get(id)
        } else {
            let i = idx - base_bufs;
            let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
            let end = self.ends[i] as usize;
            &self.text[start..end]
        }
    }

    #[inline]
    pub(crate) fn atom_str(&self, a: Atom) -> StrId {
        let base = &crate::builtins::image().atoms;
        let base_atoms = base.atom_str.len();
        let idx = a as usize;
        if idx < base_atoms {
            base.atom_str(a)
        } else {
            self.atom_str[idx - base_atoms]
        }
    }

    #[inline]
    pub(crate) fn text(&self, a: Atom) -> &str {
        self.get(self.atom_str(a))
    }
}

impl StrTable for ModuleStrings {
    #[inline]
    fn get_str(&self, id: StrId) -> &str {
        self.get(id)
    }

    #[inline]
    fn atom_text(&self, a: Atom) -> &str {
        self.text(a)
    }

    #[inline]
    fn has_builtins_prefix(&self) -> bool {
        true
    }
}

impl<'a> StrRef<'a> {
    /// Length in UTF-16 code units, as JavaScript counts it.
    pub fn len16(self) -> usize {
        match self.units {
            Some(u) => u.len(),
            None if self.ascii => self.s.len(),
            None => self.s.encode_utf16().count(),
        }
    }

    pub fn utf16(self) -> Vec<u16> {
        match self.units {
            Some(u) => u.to_vec(),
            None => self.s.encode_utf16().collect(),
        }
    }

    /// The code units one by one.
    pub fn iter16(self) -> Units16<'a> {
        match self.units {
            Some(u) => Units16::Units(u.iter()),
            None => Units16::Text(self.s.encode_utf16()),
        }
    }

    pub fn code_unit(self, i: usize) -> Option<u16> {
        match self.units {
            Some(u) => u.get(i).copied(),
            None if self.ascii => self.s.as_bytes().get(i).map(|b| *b as u16),
            None => self.s.encode_utf16().nth(i),
        }
    }

    /// Whether the string is well-formed UTF-16: it holds no lone surrogate.
    pub fn well_formed(self) -> bool {
        self.units
            .is_none_or(|u| char::decode_utf16(u.iter().copied()).all(|r| r.is_ok()))
    }

    /// The code units `start..end` (clamped), as text: a slice that cuts a pair holds a lone surrogate.
    pub fn slice16(self, start: usize, end: usize) -> String {
        if self.ascii {
            let len = self.s.len();
            let (s, e) = (start.min(len), end.min(len));
            return if s >= e {
                String::new()
            } else {
                self.s[s..e].to_owned()
            };
        }
        let units = self.utf16();
        let (s, e) = (start.min(units.len()), end.min(units.len()));
        if s >= e {
            String::new()
        } else {
            from_units(&units[s..e])
        }
    }

    /// Compares by UTF-16 code units, as JavaScript orders strings.
    pub fn cmp16(self, other: StrRef) -> std::cmp::Ordering {
        if self.ascii && other.ascii {
            return self.s.cmp(other.s);
        }
        self.iter16().cmp(other.iter16())
    }
}

/// The code units of a `StrRef`.
pub enum Units16<'a> {
    Units(std::slice::Iter<'a, u16>),
    Text(std::str::EncodeUtf16<'a>),
}

impl Iterator for Units16<'_> {
    type Item = u16;

    #[inline]
    fn next(&mut self) -> Option<u16> {
        match self {
            Units16::Units(u) => u.next().copied(),
            Units16::Text(t) => t.next(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carriers_round_trip_code_units() {
        let cases: [&[u16]; 6] = [
            &[0x61, 0xd800, 0x62],
            &[0xdc00, 0xd800],
            &[0xd83d, 0xde00],
            &[0xdbff, 0xdfff, 0xd800],
            &[0xdbff, 0xdfff],
            &[],
        ];
        for units in cases {
            let text = from_units(units);
            assert_eq!(units_of(&text), units);
        }
        assert!(!has_mark(&from_units(&[0xd83d, 0xde00])));
        assert!(has_mark(&from_units(&[0xdbff, 0xdfff])));
    }

    #[test]
    fn allocation_joins_surrogates_that_meet() {
        let mut s = Strings::new();
        let (h, l) = (s.alloc_units(&[0xd83d]), s.alloc_units(&[0xde00]));
        assert!(s.is_wtf(h) && s.is_wtf(l));
        let joined = s.concat(&[h, l]);
        assert!(!s.is_wtf(joined));
        assert_eq!(s.get(joined), "\u{1f600}");
        let back = s.concat(&[l, h]);
        assert_eq!(s.sref(back).utf16(), [0xde00, 0xd83d]);
        assert_eq!(host_text(s.get(back)), "\u{fffd}\u{fffd}");
    }

    #[test]
    fn short_strings_share_a_buffer_and_keep_their_text() {
        let mut s = Strings::new();
        let k = s.alloc_static("k");
        let a = s.concat_num(k, 12.0, false).expect("short");
        // `a` ends the shared buffer, so this extends it; `c` no longer can.
        let b = s.concat(&[a, k]);
        let c = s.concat(&[a, a]);
        let d = s.concat_num(k, -1.5, true).expect("short");
        let n = s.alloc_num(1e21);
        assert_eq!(
            [a, b, c, d, n].map(|id| s.get(id)),
            ["k12", "k12k", "k12k12", "-1.5k", "1e+21"]
        );
        // A builder leaves the shared buffer for text of its own, and the strings after it keep theirs.
        s.set_builder(a);
        s.push_in_place(a, k);
        s.push_in_place(a, n);
        assert_eq!(
            [a, b, c].map(|id| s.get(id)),
            ["k12k1e+21", "k12k", "k12k12"]
        );
        let wide = s.alloc_units(&[0xd800]);
        assert!(s.concat_num(wide, 1.0, false).is_none() && s.is_wtf(wide) && !s.is_wtf(b));
    }

    #[test]
    fn alloc_units_empty_never_pushes_wtf_and_push_wtf_reuses_slots() {
        let mut s = Strings::new();
        let empty = s.alloc_units(&[]);
        assert!(!s.is_wtf(empty) && s.wtf.is_empty());

        // Short runs clear overwritten `wtf` slots without eagerly initializing `LazyStrGc`.
        let base = s.alloc_units(&[0xD800]);
        let ch = s.alloc_static("x");
        s.set_builder(base);
        for _ in 0..10 {
            s.push_in_place(base, ch);
        }
        if s.gc_limit > 0 {
            assert!(
                !s.gc.is_init(),
                "short push_wtf run must not allocate StrGc"
            );
            assert!(s.wtf[0].is_empty());
        } else {
            // Under PSYCHOSCRIPT_GC_STRESS=1, gc_limit is 0 so alloc_units initializes StrGc immediately.
            assert!(s.wtf.len() <= 2);
        }

        // Once `wtf` reaches the shrink floor (64), slots are queued and reused so growth stops.
        for _ in 0..200 {
            s.push_in_place(base, ch);
        }
        assert!(s.gc.is_init());
        assert!(s.is_wtf(base));
        assert_eq!(s.sref(base).len16(), 211);
        assert!(
            s.wtf.len() <= 64,
            "expected push_wtf to cap wtf growth at shrink floor, got len={}",
            s.wtf.len()
        );

        // When `StrGc` is already initialized, `push_wtf` reuses slots immediately (at most 2 live/prev).
        let mut s2 = Strings::new();
        let _ = &mut *s2.gc;
        let b2 = s2.alloc_units(&[0xD800]);
        let ch2 = s2.alloc_static("y");
        s2.set_builder(b2);
        for _ in 0..100 {
            s2.push_in_place(b2, ch2);
        }
        assert!(s2.wtf.len() <= 2, "got len={}", s2.wtf.len());
    }

    #[test]
    fn external_marks_stay_one_code_point() {
        let mut s = Strings::new();
        let id = s.alloc(external_text("\u{10ffff}".to_owned()));
        assert_eq!(s.sref(id).utf16(), [0xdbff, 0xdfff]);
        assert_eq!(host_text(s.get(id)), "\u{10ffff}");
    }

    #[test]
    fn base_strings_shares_prefix_with_zero_delta_allocations() {
        let mut s1 = Strings::fresh();
        let mut s2 = Strings::fresh();

        // Fresh delta tables allocate nothing upfront and share builtins::image().atoms.
        assert_eq!(s1.bufs.capacity(), 0);
        assert_eq!(s1.atom_str.capacity(), 0);
        assert_eq!(s1.atom_index.capacity(), 0);
        assert_eq!(s1.map.capacity(), 0);
        assert_eq!(s1.grow.capacity(), 0);
        assert_eq!(s1.wtf.capacity(), 0);
        assert!(Arc::ptr_eq(
            s1.base().expect("base"),
            &crate::builtins::image().atoms
        ));
        assert!(Arc::ptr_eq(
            s1.base().expect("s1 base"),
            s2.base().expect("s2 base")
        ));

        let (base_bufs, base_atoms) = crate::builtins::image().atoms.counts();
        assert_eq!(s1.counts(), (base_bufs, base_atoms));
        let len_atom = s1.lookup("length").expect("base length atom");
        assert!((len_atom as usize) < base_atoms);
        assert_eq!(s1.text(len_atom), "length");

        // Builder flags on base IDs stay false (immutable prefix).
        let base_str = s1.atom_str(len_atom);
        s1.set_builder(base_str);
        assert!(!s1.is_builder(base_str));
        s1.clear_builder(base_str);

        // Disable string GC on s1 before testing into_base() (so GC stress mode keeps gc idle).
        s1.gc_limit = usize::MAX;

        // Delta allocations start right after base_bufs / base_atoms without mutating s2.
        let d_short = s1.alloc_str("delta_short");
        let d_wtf = s1.alloc_units(&[0xD800, 0x0041]);
        let d_atom = s1.intern("delta_key");
        let d_idx = s1.intern("42");
        assert_eq!(d_short as usize, base_bufs);
        assert_eq!(d_wtf as usize, base_bufs + 1);
        assert_eq!(d_atom as usize, base_atoms);
        assert_eq!(s1.index(d_idx), Some(42));
        assert_eq!(s1.sref(d_wtf).utf16(), [0xD800, 0x0041]);
        assert_eq!(s2.bufs.capacity(), 0);
        assert_eq!(s2.lookup("delta_key"), None);

        // Builder flags work normally on delta strings.
        s1.set_builder(d_short);
        assert!(s1.is_builder(d_short));
        s1.push_in_place(d_short, base_str);
        assert_eq!(s1.get(d_short), "delta_shortlength");

        // Snapshot save_from/restore preserves exact delta IDs, builder flags, and carriers.
        let (saved_strs, saved_atoms) = s1.save_from(base_bufs, base_atoms);
        s2.restore(saved_strs, saved_atoms).expect("restore delta");
        assert_eq!(s2.counts(), s1.counts());
        assert_eq!(s2.get(d_short), "delta_shortlength");
        assert!(s2.is_builder(d_short));
        assert_eq!(s2.sref(d_wtf).utf16(), [0xD800, 0x0041]);
        assert_eq!(s2.lookup("delta_key"), Some(d_atom));
        assert_eq!(s2.index(d_idx), Some(42));

        // Freezing into BaseStrings materializes grow strings, compacts wtf, and clears builder.
        let frozen = s1.into_base();
        let s3 = Strings::from_base(Arc::clone(&frozen));
        assert_eq!(s3.bufs.capacity(), 0);
        assert_eq!(s3.map.capacity(), 0);
        assert_eq!(s3.get(d_short), "delta_shortlength");
        assert!(!s3.is_builder(d_short));
        assert_eq!(s3.sref(d_wtf).utf16(), [0xD800, 0x0041]);
        assert_eq!(s3.lookup("delta_key"), Some(d_atom));
    }

    #[test]
    fn delta_hash_table_intern_lookup_shrink_and_snapshot_roundtrip() {
        let mut s1 = Strings::fresh();
        s1.gc_limit = usize::MAX;
        let (base_bufs, base_atoms) = crate::builtins::image().atoms.counts();

        // Base atom lookup does not populate the delta hash table.
        let base_len = s1.intern("length");
        assert!((base_len as usize) < base_atoms);
        assert_eq!(s1.map.len(), 0);
        assert_eq!(s1.map.capacity(), 0);

        // Intern via owned string, static string, grow-backed short string, builder string,
        // concatenated grow string, numeric key, and lone-surrogate carrier.
        let a_own = s1.intern("delta_owned_key");
        let a_static = s1.intern_static("delta_static_key");

        let id_grow = s1.alloc_str("delta_grow_key_exceeds_inline_cap");
        assert_ne!(s1.buf(id_grow).grow_raw(), NO_GROW);
        let a_grow = s1.intern_id(id_grow);

        let id_builder = s1.alloc("delta_builder_key".to_owned());
        s1.set_builder(id_builder);
        assert!(s1.is_builder(id_builder));
        let a_builder = s1.intern_id(id_builder);
        // Interning clears builder so the atom's backing text can never be mutated in place.
        assert!(!s1.is_builder(id_builder));

        let id_prefix = s1.alloc_str("item_");
        let id_concat = s1
            .concat_num(id_prefix, 42.0, false)
            .expect("short ascii concat_num");
        let a_concat = s1.intern_id(id_concat);

        let a_num = s1.intern("123");
        assert_eq!(s1.index(a_num), Some(123));

        let id_wtf = s1.alloc_units(&[0xD800, 0x0061]);
        let a_wtf = s1.intern_id(id_wtf);
        let wtf_text = s1.get(id_wtf).to_owned();

        assert_eq!(s1.map.len(), 7);
        assert_eq!(s1.lookup("delta_owned_key"), Some(a_own));
        assert_eq!(s1.lookup("delta_static_key"), Some(a_static));
        assert_eq!(s1.lookup("delta_grow_key_exceeds_inline_cap"), Some(a_grow));
        assert_eq!(s1.lookup("delta_builder_key"), Some(a_builder));
        assert_eq!(s1.lookup("item_42"), Some(a_concat));
        assert_eq!(s1.lookup("123"), Some(a_num));
        assert_eq!(s1.lookup(&wtf_text), Some(a_wtf));
        // Duplicate intern calls return the exact existing atom without growing the table.
        assert_eq!(s1.intern_id(id_grow), a_grow);
        assert_eq!(s1.intern("item_42"), a_concat);
        assert_eq!(s1.map.len(), 7);

        // Snapshot save_from/restore into a fresh delta table reproduces every atom identically.
        let (saved_strs, saved_atoms) = s1.save_from(base_bufs, base_atoms);
        let mut s2 = Strings::fresh();
        s2.gc_limit = usize::MAX;
        s2.restore(saved_strs, saved_atoms)
            .expect("restore delta hash table");
        assert_eq!(s2.counts(), s1.counts());
        assert_eq!(s2.map.len(), 7);
        assert_eq!(s2.lookup("delta_owned_key"), Some(a_own));
        assert_eq!(s2.lookup("delta_static_key"), Some(a_static));
        assert_eq!(s2.lookup("delta_grow_key_exceeds_inline_cap"), Some(a_grow));
        assert_eq!(s2.lookup("delta_builder_key"), Some(a_builder));
        assert_eq!(s2.lookup("item_42"), Some(a_concat));
        assert_eq!(s2.lookup("123"), Some(a_num));
        assert_eq!(s2.index(a_num), Some(123));
        assert_eq!(s2.lookup(&wtf_text), Some(a_wtf));

        // Freezing into BaseStrings merges base + delta into HashTable<Atom>.
        let frozen = s2.into_base();
        assert_eq!(frozen.lookup("length"), Some(base_len));
        assert_eq!(
            frozen.lookup("delta_grow_key_exceeds_inline_cap"),
            Some(a_grow)
        );
        assert_eq!(frozen.lookup("item_42"), Some(a_concat));
        assert_eq!(frozen.lookup(&wtf_text), Some(a_wtf));

        // Removal and shrink rehashing preserve all remaining delta atoms.
        s1.reserve_map(256);
        let cap_before = s1.map.capacity();
        assert!(cap_before >= 256);
        let own_str = s1.atom_str(a_own);
        s1.remove_map_atom(a_own, own_str);
        assert_eq!(s1.lookup("delta_owned_key"), None);
        assert_eq!(s1.map.len(), 6);
        s1.shrink_map(0);
        assert!(s1.map.capacity() < cap_before);
        assert_eq!(s1.lookup("delta_static_key"), Some(a_static));
        assert_eq!(s1.lookup("delta_grow_key_exceeds_inline_cap"), Some(a_grow));
        assert_eq!(s1.lookup("delta_builder_key"), Some(a_builder));
        assert_eq!(s1.lookup("item_42"), Some(a_concat));
        assert_eq!(s1.lookup("123"), Some(a_num));
        assert_eq!(s1.lookup(&wtf_text), Some(a_wtf));
    }

    #[test]
    fn restore_clears_builder_flag_on_atom_backing_string() {
        let mut s = Strings::fresh();
        s.gc_limit = usize::MAX;
        let (base_bufs, base_atoms) = crate::builtins::image().atoms.counts();
        let atom_str_id = base_bufs as StrId;
        let plain_builder_id = (base_bufs + 1) as StrId;

        let texts = vec![
            SavedStr {
                text: "restored_atom_key".to_owned(),
                builder: true,
                builtin: false,
            },
            SavedStr {
                text: "plain_builder".to_owned(),
                builder: true,
                builtin: false,
            },
        ];
        let atoms = vec![Some(atom_str_id)];
        s.restore(texts, atoms)
            .expect("restore with builder atom string");

        let restored_atom = base_atoms as Atom;
        assert!(!s.is_builder(atom_str_id));
        assert!(s.is_builder(plain_builder_id));
        assert_eq!(s.lookup("restored_atom_key"), Some(restored_atom));
        assert_eq!(s.text(restored_atom), "restored_atom_key");

        // Subsequent concatenation on the non-atom builder and map growth/shrink keep the restored
        // atom's hash and lookup intact.
        let suffix = s.alloc_static("_tail");
        s.push_in_place(plain_builder_id, suffix);
        assert_eq!(s.get(plain_builder_id), "plain_builder_tail");
        s.reserve_map(256);
        let extra = s.intern("extra_after_restore");
        s.shrink_map(0);
        assert_eq!(s.lookup("restored_atom_key"), Some(restored_atom));
        assert_eq!(s.lookup("extra_after_restore"), Some(extra));
        assert_eq!(s.text(restored_atom), "restored_atom_key");
    }

    #[test]
    fn compact_str_buf_layout_and_builder_lifecycle() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<StrBuf>(), 24);
        #[cfg(target_pointer_width = "32")]
        assert!(std::mem::size_of::<StrBuf>() <= 16);

        let mut s1 = Strings::fresh();
        s1.gc_limit = usize::MAX;
        let (base_bufs, base_atoms) = crate::builtins::image().atoms.counts();

        let empty = s1.alloc_static("");
        let tail_ascii = s1.alloc_static("_tail");
        let tail_utf8 = s1.alloc("_\u{00e9}".to_owned());

        // 1. Owned builder: empty append is a no-op; non-empty append promotes into `Strings::grow`,
        //    non-ASCII append flips `ascii` in place on the same `grow` slot, and self-append works.
        let own_b = s1.alloc("hello".to_owned());
        s1.set_builder(own_b);
        assert!(s1.is_builder(own_b));
        assert!(s1.is_ascii(own_b));
        assert_eq!(s1.buf(own_b).grow_index(), None);
        s1.push_in_place(own_b, empty);
        assert_eq!(s1.buf(own_b).grow_index(), None);
        s1.push_in_place(own_b, tail_ascii);
        let own_g = s1.buf(own_b).grow_index().expect("promoted to grow");
        assert_eq!(s1.get(own_b), "hello_tail");
        assert!(s1.is_ascii(own_b));
        s1.push_in_place(own_b, tail_utf8);
        assert_eq!(s1.buf(own_b).grow_index(), Some(own_g));
        assert_eq!(s1.get(own_b), "hello_tail_\u{00e9}");
        assert!(!s1.is_ascii(own_b));
        s1.push_in_place(own_b, own_b);
        assert_eq!(s1.get(own_b), "hello_tail_\u{00e9}hello_tail_\u{00e9}");

        // 2. Static builder promotion preserves builtin provenance and builder flag.
        let static_b = s1.alloc_static("init");
        assert!(s1.is_builtin(static_b));
        s1.set_builder(static_b);
        s1.push_in_place(static_b, tail_ascii);
        assert!(s1.buf(static_b).grow_index().is_some());
        assert!(s1.is_builtin(static_b));
        assert!(s1.is_builder(static_b));
        assert_eq!(s1.get(static_b), "init_tail");

        // 3. Short arena builder moves off `arena` without disturbing neighboring arena strings,
        //    and `clear_builder` clears only the builder flag while preserving text.
        let arena_b = s1.alloc_str("short_a");
        let arena_neighbor = s1.alloc_str("short_b");
        s1.set_builder(arena_b);
        s1.push_in_place(arena_b, tail_ascii);
        assert_ne!(s1.buf(arena_b).grow_raw(), s1.arena);
        assert_eq!(s1.get(arena_b), "short_a_tail");
        assert_eq!(s1.get(arena_neighbor), "short_b");
        s1.clear_builder(arena_b);
        assert!(!s1.is_builder(arena_b));
        assert_eq!(s1.get(arena_b), "short_a_tail");

        // 4. Lone-surrogate WTF-16 builder appends and collapses surrogate pairs cleanly.
        let wtf_b = s1.alloc_units(&[0xD800, 0x0041]);
        s1.set_builder(wtf_b);
        s1.push_in_place(wtf_b, tail_ascii);
        assert!(s1.is_wtf(wtf_b));
        assert_eq!(
            s1.sref(wtf_b).utf16(),
            [
                0xD800,
                0x0041,
                b'_' as u16,
                b't' as u16,
                b'a' as u16,
                b'i' as u16,
                b'l' as u16
            ]
        );
        let pair_b = s1.alloc_units(&[0xD83D]);
        let pair_low = s1.alloc_units(&[0xDE00]);
        s1.set_builder(pair_b);
        s1.push_in_place(pair_b, pair_low);
        assert!(!s1.is_wtf(pair_b));
        assert_eq!(s1.get(pair_b), "\u{1F600}");

        // Interning a cleared builder keeps exact lookup across restore and freeze.
        let atom_arena = s1.intern_id(arena_b);
        assert_eq!(s1.lookup("short_a_tail"), Some(atom_arena));

        // 5. Snapshot save_from/restore preserves active builders, cleared builders, built-ins,
        //    and lone-surrogate WTF-16 carriers; restored builders keep growing cleanly.
        let (saved_strs, saved_atoms) = s1.save_from(base_bufs, base_atoms);
        let mut s2 = Strings::fresh();
        s2.gc_limit = usize::MAX;
        s2.restore(saved_strs, saved_atoms)
            .expect("restore compact strbuf state");
        assert_eq!(s2.get(own_b), "hello_tail_\u{00e9}hello_tail_\u{00e9}");
        assert!(s2.is_builder(own_b));
        assert!(!s2.is_ascii(own_b));
        assert!(s2.is_builtin(static_b));
        assert!(s2.is_builder(static_b));
        assert!(!s2.is_builder(arena_b));
        assert_eq!(s2.get(arena_b), "short_a_tail");
        assert_eq!(s2.lookup("short_a_tail"), Some(atom_arena));
        assert!(s2.is_wtf(wtf_b));
        assert_eq!(s2.sref(wtf_b).utf16(), s1.sref(wtf_b).utf16());
        assert_eq!(s2.get(pair_b), "\u{1F600}");

        // Continuing to append to a restored active builder promotes cleanly from Owned -> Grow.
        let more = s2.alloc_static("!");
        s2.push_in_place(own_b, more);
        assert!(s2.buf(own_b).grow_index().is_some());
        assert_eq!(s2.get(own_b), "hello_tail_\u{00e9}hello_tail_\u{00e9}!");

        // 6. Freezing into BaseStrings materializes every Grow entry into Owned(Box<str>),
        //    clears builder flags, compacts wtf, and preserves atoms and built-in provenance.
        let frozen = s1.into_base();
        let s3 = Strings::from_base(Arc::clone(&frozen));
        for id in [own_b, static_b, arena_b, arena_neighbor, wtf_b, pair_b] {
            assert_eq!(s3.buf(id).grow_index(), None);
            assert!(!s3.is_builder(id));
        }
        assert_eq!(s3.get(own_b), "hello_tail_\u{00e9}hello_tail_\u{00e9}");
        assert!(s3.is_builtin(static_b));
        assert_eq!(s3.get(arena_b), "short_a_tail");
        assert_eq!(s3.lookup("short_a_tail"), Some(atom_arena));
        assert!(s3.is_wtf(wtf_b));
        assert_eq!(
            s3.sref(wtf_b).utf16(),
            [
                0xD800,
                0x0041,
                b'_' as u16,
                b't' as u16,
                b'a' as u16,
                b'i' as u16,
                b'l' as u16
            ]
        );
    }

    #[test]
    fn inline_sso_zero_heap_and_excludes_lone_surrogates() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<StrBuf>(), 24);
        #[cfg(target_pointer_width = "32")]
        assert!(std::mem::size_of::<StrBuf>() <= 16);

        let mut s = Strings::fresh();
        s.gc_limit = usize::MAX;

        // Exact INLINE_CAP boundary stays Inline (0 B heap) across alloc, alloc_str, alloc_num,
        // concat_num, concat, intern, from_owned, and into_base.
        let exact = "a".repeat(INLINE_CAP);
        let over = "b".repeat(INLINE_CAP + 1);
        let id_exact = s.alloc(exact.clone());
        let id_over = s.alloc(over.clone());
        assert_eq!(s.get(id_exact), exact);
        assert_eq!(s.buf(id_exact).owned_heap_bytes(), 0);
        assert!(matches!(s.buf(id_exact).repr, StrRepr::Inline { .. }));
        assert_eq!(s.get(id_over), over);
        assert_eq!(s.buf(id_over).owned_heap_bytes(), INLINE_CAP + 1);
        assert!(matches!(s.buf(id_over).repr, StrRepr::Owned { .. }));

        let id_str = s.alloc_inline_str("caf\u{00e9}");
        assert_eq!(s.get(id_str), "caf\u{00e9}");
        assert!(!s.is_ascii(id_str));
        assert_eq!(s.buf(id_str).owned_heap_bytes(), 0);
        assert!(matches!(s.buf(id_str).repr, StrRepr::Inline { .. }));

        let id_num = s.alloc_num(-42.0);
        assert_eq!(s.get(id_num), "-42");
        assert_eq!(s.buf(id_num).owned_heap_bytes(), 0);
        assert!(matches!(s.buf(id_num).repr, StrRepr::Inline { .. }));
        assert_eq!(s.arena, NO_GROW);

        let id_k = s.alloc_inline_str("k_");
        let id_cn = s.concat_num(id_k, 123.0, false).expect("inline concat_num");
        assert_eq!(s.get(id_cn), "k_123");
        assert_eq!(s.buf(id_cn).owned_heap_bytes(), 0);
        assert!(matches!(s.buf(id_cn).repr, StrRepr::Inline { .. }));
        assert_eq!(s.arena, NO_GROW);

        // Non-integer float concat_num also stays Inline without allocating the 1 KiB arena.
        let id_cnf = s
            .concat_num(id_k, 1.5, false)
            .expect("inline float concat_num");
        assert_eq!(s.get(id_cnf), "k_1.5");
        assert_eq!(s.buf(id_cnf).owned_heap_bytes(), 0);
        assert!(matches!(s.buf(id_cnf).repr, StrRepr::Inline { .. }));
        assert_eq!(s.arena, NO_GROW);

        let id_cc = s.concat(&[id_k, id_str]);
        assert_eq!(s.get(id_cc), "k_caf\u{00e9}");
        assert!(!s.is_ascii(id_cc));
        assert_eq!(s.buf(id_cc).owned_heap_bytes(), 0);
        assert!(matches!(s.buf(id_cc).repr, StrRepr::Inline { .. }));

        let atom = s.intern("short_key");
        let atom_id = s.atom_str(atom);
        assert_eq!(s.buf(atom_id).owned_heap_bytes(), 0);
        assert!(matches!(s.buf(atom_id).repr, StrRepr::Inline { .. }));

        // Short Box<str> through StrBuf::from_owned routes to Inline (0 B heap).
        let buf_inline = StrBuf::from_owned("tiny".into(), FLAG_ASCII);
        assert_eq!(buf_inline.owned_heap_bytes(), 0);
        assert!(matches!(buf_inline.repr, StrRepr::Inline { .. }));

        // Lone-surrogate carriers and real MARK carriers (even <= INLINE_CAP bytes!) MUST NEVER
        // become Inline so LazyWtf stays Owned.
        let lone = s.alloc_units(&[0xD800]);
        assert!(s.is_wtf(lone));
        assert!(s.buf(lone).wtf_index().is_some());
        assert!(s.buf(lone).owned_heap_bytes() > 0);
        assert!(matches!(s.buf(lone).repr, StrRepr::Owned { .. }));

        let mark = s.alloc(external_text("\u{10FFFF}".to_owned()));
        assert!(s.is_wtf(mark));
        assert!(s.buf(mark).wtf_index().is_some());
        assert!(s.buf(mark).owned_heap_bytes() > 0);
        assert!(matches!(s.buf(mark).repr, StrRepr::Owned { .. }));
        assert_eq!(host_text(s.get(mark)), "\u{10FFFF}");

        let buf_mark = StrBuf::from_owned(from_units(&[0xD800]).into_boxed_str(), 0);
        assert!(matches!(buf_mark.repr, StrRepr::Owned { .. }));

        // Freezing into BaseStrings keeps Inline entries at 0 B heap and preserves WTF carriers.
        let frozen = s.into_base();
        assert_eq!(frozen.bufs[id_exact as usize].owned_heap_bytes(), 0);
        assert_eq!(frozen.bufs[id_str as usize].owned_heap_bytes(), 0);
        assert_eq!(frozen.bufs[id_num as usize].owned_heap_bytes(), 0);
        assert!(frozen.bufs[lone as usize].is_wtf());
        assert!(frozen.bufs[lone as usize].wtf_index().is_some());
    }
}
