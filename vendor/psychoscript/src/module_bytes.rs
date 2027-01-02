//! Compact binary serialization and decoding for [`CompiledModule`](crate::CompiledModule).
//!
//! **Trust model:** `.psbc` blobs are **host-trusted precompiled artifacts** (for example,
//! precompiled in `build.rs` and embedded via `include_bytes!`, or stored in a host-controlled
//! cache). Decoding verifies a 64-bit payload checksum and structurally validates every length,
//! tag, index, slot, and jump target so corrupted, truncated, or wrong-build blobs return
//! `Err(DecodeError)` without panicking or over-allocating. However, *executing* forged `.psbc`
//! bytes can panic the VM or bypass [`Limits::timeout_ms`](crate::Limits::timeout_ms), so callers
//! must only load host-trusted artifacts and always compile untrusted JavaScript from source via
//! [`Runtime::compile_module`](crate::Runtime::compile_module).
//!
//! Format (`PSBC` v3):
//! - Header (24 bytes): 4-byte magic (`"PSBC"`), `u32` LE version, `u64` LE `bytecode_format_id()`
//!   (hashes `snapshot::build_id()`, `builtins::image().atoms`, and the exhaustive `Op`/`Arith`
//!   codec schema; never includes `Runtime::locale`), and `u64` LE FNV-1a checksum over the
//!   entire payload following the header.
//! - `ModuleSource`: module name, source text (UTF-8), an erasable TypeScript flag and an optional
//!   wrapper line offset, preserved intact so stack traces, `Function.prototype.toString`, and
//!   portable session snapshots work identically after decoding.
//! - Delta `ModuleStrings`: only the strings and interned atoms beyond `builtins::image().atoms`.
//! - `Program`: `names_constructor`, `consts`, `bigints`, `globals`, `templates`, `protos`.

use std::fmt;
use std::sync::{Arc, OnceLock};

use num_bigint::{BigInt, Sign};

use crate::bytecode::{
    Arith, CLASS_BASE, CLASS_DERIVED, Capture, FuncProto, ITER_DELEGATE, ITER_DESTRUCTURE,
    ITER_FOR_AWAIT, ITER_FOR_OF, ITER_SPREAD, Ic, LOCAL_OP_ADD, LOCAL_OP_ADD_I, LOCAL_OP_DIV,
    LOCAL_OP_DIV_I, LOCAL_OP_GET_ELEM, LOCAL_OP_MUL, LOCAL_OP_MUL_I, LOCAL_OP_SUB, LOCAL_OP_SUB_I,
    LOCAL_OP_SUB_IMM, ModuleSource, Op, PROGRAM_SOURCE_TAG, PosTable, Program, ProtoMeta,
    TemplateSite, assign_ic_slots,
};
use crate::run::CompiledModule;
use crate::strings::{Atom, ModuleStrings, SYM_LAST, StrId};
use crate::value::{Slot, Value};

const MAGIC: [u8; 4] = *b"PSBC";
const FORMAT_VERSION: u32 = 3;
/// Header length in bytes: magic (4) + version (4) + format_id (8) + payload_checksum (8).
const HEADER_LEN: usize = 24;
/// Maximum locals allowed in a single decoded prototype.
const MAX_LOCALS: u32 = 65_535;
const _: () = assert!(MAX_LOCALS <= u16::MAX as u32);
/// Maximum upfront `Vec::with_capacity` reservation while decoding untrusted counts.
const MAX_PREALLOC: usize = 4096;
/// Maximum literal property reservation accepted on `Op::NewObject(n)`.
const MAX_NEW_OBJECT_PROPS: usize = 65_536;
/// Maximum byte length of a BigInt magnitude (`MAX_BIGINT_BITS` / 8 + 1).
const MAX_BIGINT_BYTES: usize = (crate::builtins::bigint::MAX_BIGINT_BITS as usize / 8) + 1;

/// Why serialized module bytes could not be decoded: wrong magic/version, another build,
/// checksum mismatch, or malformed/truncated bytecode.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodeError {
    message: String,
}

impl DecodeError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Human-readable description of why decoding failed.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DecodeError {}

type R<T> = Result<T, DecodeError>;

// ---------- FNV-1a format fingerprint ----------

struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn u64(&mut self, n: u64) {
        self.0 = (self.0 ^ n).wrapping_mul(0x0100_0000_01b3);
    }

    fn str(&mut self, s: &str) {
        self.u64(s.len() as u64);
        self.bytes(s.as_bytes());
    }
}

const LOCAL_OP_SCHEMA: [(&str, u8); 10] = [
    ("LOCAL_OP_ADD", LOCAL_OP_ADD),
    ("LOCAL_OP_SUB", LOCAL_OP_SUB),
    ("LOCAL_OP_MUL", LOCAL_OP_MUL),
    ("LOCAL_OP_DIV", LOCAL_OP_DIV),
    ("LOCAL_OP_GET_ELEM", LOCAL_OP_GET_ELEM),
    ("LOCAL_OP_ADD_I", LOCAL_OP_ADD_I),
    ("LOCAL_OP_SUB_I", LOCAL_OP_SUB_I),
    ("LOCAL_OP_SUB_IMM", LOCAL_OP_SUB_IMM),
    ("LOCAL_OP_MUL_I", LOCAL_OP_MUL_I),
    ("LOCAL_OP_DIV_I", LOCAL_OP_DIV_I),
];

const ITER_SCHEMA: [(&str, u8); 5] = [
    ("ITER_FOR_OF", ITER_FOR_OF),
    ("ITER_DESTRUCTURE", ITER_DESTRUCTURE),
    ("ITER_DELEGATE", ITER_DELEGATE),
    ("ITER_SPREAD", ITER_SPREAD),
    ("ITER_FOR_AWAIT", ITER_FOR_AWAIT),
];

/// Deterministic fingerprint of this build's bytecode ISA, base string/atom table, and snapshot
/// build identity. Any change to opcodes, codec layout, built-in strings/atoms, or crate version
/// changes this value and causes `from_bytes` to reject stale `.psbc` bytes cleanly.
///
/// Independent of `Runtime::locale`, CPU architecture, and build profile.
pub(crate) fn bytecode_format_id() -> u64 {
    static ID: OnceLock<u64> = OnceLock::new();
    *ID.get_or_init(|| {
        let mut h = Fnv::new();
        h.bytes(&MAGIC);
        h.u64(FORMAT_VERSION as u64);
        h.str(env!("CARGO_PKG_VERSION"));
        h.str(&crate::snapshot::build_id());
        // Base strings/atoms table that delta encoding is relative to.
        let base = &crate::builtins::image().atoms;
        let (bufs, atoms) = base.counts();
        h.u64(bufs as u64);
        h.u64(atoms as u64);
        for id in 0..bufs {
            h.str(base.get(id as StrId));
        }
        for a in 0..atoms {
            h.u64(base.atom_str(a as Atom) as u64);
        }
        // Exhaustive Op / Arith / bytecode constants schema.
        h.u64(SYM_LAST as u64);
        h.u64(CLASS_BASE as u64);
        h.u64(CLASS_DERIVED as u64);
        h.u64(LOCAL_OP_SCHEMA.len() as u64);
        for &(name, val) in &LOCAL_OP_SCHEMA {
            h.str(name);
            h.u64(val as u64);
        }
        h.u64(ITER_SCHEMA.len() as u64);
        for &(name, val) in &ITER_SCHEMA {
            h.str(name);
            h.u64(val as u64);
        }
        hash_arith_schema(&mut h);
        hash_op_schema(&mut h);
        h.0
    })
}

// ---------- compact LE / varint writer & bounds-checked reader ----------

#[inline]
fn write_u8(out: &mut Vec<u8>, v: u8) {
    out.push(v);
}

#[inline]
fn write_bool(out: &mut Vec<u8>, v: bool) {
    out.push(u8::from(v));
}

#[inline]
fn write_var_u32(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn write_var_i32(out: &mut Vec<u8>, v: i32) {
    // Zigzag encode signed i32 -> u32 so small negative/positive values take 1 byte.
    let zz = ((v << 1) ^ (v >> 31)) as u32;
    write_var_u32(out, zz);
}

fn fnv64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[inline]
fn write_len(out: &mut Vec<u8>, len: usize) {
    let n = u32::try_from(len).expect("serialized length exceeds u32::MAX");
    write_var_u32(out, n);
}

#[inline]
fn write_str(out: &mut Vec<u8>, s: &str) {
    write_len(out, s.len());
    out.extend_from_slice(s.as_bytes());
}

#[cold]
#[inline(never)]
fn err_static(msg: &'static str) -> DecodeError {
    DecodeError::new(msg)
}

#[cold]
#[inline(never)]
fn eof() -> DecodeError {
    DecodeError::new("Invalid module bytes: unexpected end of input.")
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    #[inline(always)]
    fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    #[inline(always)]
    fn read_u8(&mut self) -> R<u8> {
        let Some(&b) = self.bytes.get(self.pos) else {
            return Err(eof());
        };
        self.pos += 1;
        Ok(b)
    }

    #[inline(always)]
    fn read_bool(&mut self) -> R<bool> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            b => Err(DecodeError::new(format!(
                "Invalid module bytes: invalid boolean byte {b}."
            ))),
        }
    }

    #[inline(always)]
    fn read_array<const N: usize>(&mut self) -> R<[u8; N]> {
        let slice = self.take_bytes(N)?;
        let mut arr = [0u8; N];
        arr.copy_from_slice(slice);
        Ok(arr)
    }

    #[inline(always)]
    fn read_u32_le(&mut self) -> R<u32> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    #[inline(always)]
    fn read_u64_le(&mut self) -> R<u64> {
        Ok(u64::from_le_bytes(self.read_array::<8>()?))
    }

    #[inline(always)]
    fn read_f64_le(&mut self) -> R<f64> {
        Ok(f64::from_le_bytes(self.read_array::<8>()?))
    }

    #[inline(always)]
    fn read_var_u32(&mut self) -> R<u32> {
        let b = self.read_u8()?;
        if b < 0x80 {
            return Ok(u32::from(b));
        }
        self.read_var_u32_slow(b)
    }

    #[cold]
    #[inline(never)]
    fn read_var_u32_slow(&mut self, first: u8) -> R<u32> {
        let mut out = u32::from(first & 0x7f);
        let mut shift = 7u32;
        for _ in 0..4 {
            let b = self.read_u8()?;
            if shift == 28 && b > 0x0f {
                return Err(err_static("Invalid module bytes: varint u32 overflow."));
            }
            out |= u32::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Ok(out);
            }
            shift += 7;
        }
        Err(err_static("Invalid module bytes: unterminated varint u32."))
    }

    #[inline(always)]
    fn read_var_i32(&mut self) -> R<i32> {
        let zz = self.read_var_u32()?;
        Ok(((zz >> 1) as i32) ^ -((zz & 1) as i32))
    }

    /// Reads a count of items where each item requires at least `min_bytes_per_item` bytes,
    /// capping pre-allocation safely against malformed huge counts.
    #[inline(always)]
    fn read_count(&mut self, min_bytes_per_item: usize) -> R<usize> {
        let n = self.read_var_u32()? as usize;
        if n > self.remaining() / min_bytes_per_item.max(1) {
            return Err(err_static(
                "Invalid module bytes: item count exceeds remaining input.",
            ));
        }
        Ok(n)
    }

    #[inline(always)]
    fn take_bytes(&mut self, len: usize) -> R<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&e| e <= self.bytes.len())
            .ok_or_else(eof)?;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    #[inline(always)]
    fn read_str(&mut self) -> R<&'a str> {
        let len = self.read_var_u32()? as usize;
        let bytes = self.take_bytes(len)?;
        std::str::from_utf8(bytes)
            .map_err(|_| err_static("Invalid module bytes: invalid UTF-8 string."))
    }
}

// ---------- Arith codec ----------

fn encode_arith(out: &mut Vec<u8>, a: Arith) {
    let tag = match a {
        Arith::Add => 0,
        Arith::Sub => 1,
        Arith::Mul => 2,
        Arith::Div => 3,
        Arith::Mod => 4,
        Arith::Lt => 5,
        Arith::Le => 6,
        Arith::Gt => 7,
        Arith::Ge => 8,
        Arith::StrictEq => 9,
        Arith::StrictNe => 10,
    };
    write_u8(out, tag);
}

fn decode_arith(r: &mut Reader<'_>) -> R<Arith> {
    match r.read_u8()? {
        0 => Ok(Arith::Add),
        1 => Ok(Arith::Sub),
        2 => Ok(Arith::Mul),
        3 => Ok(Arith::Div),
        4 => Ok(Arith::Mod),
        5 => Ok(Arith::Lt),
        6 => Ok(Arith::Le),
        7 => Ok(Arith::Gt),
        8 => Ok(Arith::Ge),
        9 => Ok(Arith::StrictEq),
        10 => Ok(Arith::StrictNe),
        t => Err(DecodeError::new(format!(
            "Invalid module bytes: unknown Arith tag {t}."
        ))),
    }
}

fn hash_arith_schema(h: &mut Fnv) {
    let all = [
        Arith::Add,
        Arith::Sub,
        Arith::Mul,
        Arith::Div,
        Arith::Mod,
        Arith::Lt,
        Arith::Le,
        Arith::Gt,
        Arith::Ge,
        Arith::StrictEq,
        Arith::StrictNe,
    ];
    for (i, a) in all.iter().enumerate() {
        h.u64(i as u64);
        h.str(&format!("{a:?}"));
    }
}

// ---------- Exhaustive Op codec ----------
//
// Single source of truth for encode_op, decode_op, and hash_op_schema.
// Adding a new `Op` variant in `bytecode.rs` causes a compile error in `encode_op` (no wildcard)
// until it is registered here.

macro_rules! define_op_codec {
    (
        $( $tag:literal => $variant:ident $shape:ident ),* $(,)?
    ) => {
        fn encode_op(out: &mut Vec<u8>, op: Op) {
            match op {
                $(
                    define_op_codec!(@pat $variant $shape, a, b, c) => {
                        write_u8(out, $tag);
                        define_op_codec!(@enc out $shape, a, b, c);
                    }
                )*
            }
        }

        fn decode_op(r: &mut Reader<'_>) -> R<Op> {
            match r.read_u8()? {
                $(
                    $tag => define_op_codec!(@dec r $variant $shape),
                )*
                t => Err(DecodeError::new(format!(
                    "Invalid module bytes: unknown Op tag {t}."
                ))),
            }
        }

        fn hash_op_schema(h: &mut Fnv) {
            $(
                h.u64($tag as u64);
                h.str(stringify!($variant));
                h.str(define_op_codec!(@wire_shape $shape));
            )*
        }
    };

    (@wire_shape u32_ic) => { "u32" };
    (@wire_shape local_ic_u32) => { "u32_u32" };
    (@wire_shape $other:ident) => { stringify!($other) };

    (@pat $v:ident unit, $a:ident, $b:ident, $c:ident) => { Op::$v };
    (@pat $v:ident u32, $a:ident, $b:ident, $c:ident) => { Op::$v($a) };
    (@pat $v:ident i32, $a:ident, $b:ident, $c:ident) => { Op::$v($a) };
    (@pat $v:ident bool, $a:ident, $b:ident, $c:ident) => { Op::$v($a) };
    (@pat $v:ident u8, $a:ident, $b:ident, $c:ident) => { Op::$v($a) };
    (@pat $v:ident u32_u32, $a:ident, $b:ident, $c:ident) => { Op::$v($a, $b) };
    (@pat $v:ident u32_i32, $a:ident, $b:ident, $c:ident) => { Op::$v($a, $b) };
    (@pat $v:ident u32_bool, $a:ident, $b:ident, $c:ident) => { Op::$v($a, $b) };
    (@pat $v:ident u32_u8, $a:ident, $b:ident, $c:ident) => { Op::$v($a, $b) };
    (@pat $v:ident u8_u32_u32, $a:ident, $b:ident, $c:ident) => { Op::$v($a, $b, $c) };
    (@pat $v:ident u32_u8_u32, $a:ident, $b:ident, $c:ident) => { Op::$v($a, $b, $c) };
    (@pat $v:ident arith_i32, $a:ident, $b:ident, $c:ident) => { Op::$v($a, $b) };
    (@pat $v:ident arith_u32, $a:ident, $b:ident, $c:ident) => { Op::$v($a, $b) };
    (@pat $v:ident arith_u32_u32, $a:ident, $b:ident, $c:ident) => { Op::$v($a, $b, $c) };
    (@pat $v:ident arith_i32_u32, $a:ident, $b:ident, $c:ident) => { Op::$v($a, $b, $c) };
    (@pat $v:ident u32_ic, $a:ident, $b:ident, $c:ident) => { Op::$v($a, _) };
    (@pat $v:ident local_ic_u32, $a:ident, $b:ident, $c:ident) => { Op::$v($a, $b) };

    (@enc $out:ident unit, $a:ident, $b:ident, $c:ident) => {};
    (@enc $out:ident u32, $a:ident, $b:ident, $c:ident) => { write_var_u32($out, $a); };
    (@enc $out:ident i32, $a:ident, $b:ident, $c:ident) => { write_var_i32($out, $a); };
    (@enc $out:ident bool, $a:ident, $b:ident, $c:ident) => { write_bool($out, $a); };
    (@enc $out:ident u8, $a:ident, $b:ident, $c:ident) => { write_u8($out, $a); };
    (@enc $out:ident u32_u32, $a:ident, $b:ident, $c:ident) => { write_var_u32($out, $a); write_var_u32($out, $b); };
    (@enc $out:ident u32_i32, $a:ident, $b:ident, $c:ident) => { write_var_u32($out, $a); write_var_i32($out, $b); };
    (@enc $out:ident u32_bool, $a:ident, $b:ident, $c:ident) => { write_var_u32($out, $a); write_bool($out, $b); };
    (@enc $out:ident u32_u8, $a:ident, $b:ident, $c:ident) => { write_var_u32($out, $a); write_u8($out, $b); };
    (@enc $out:ident u8_u32_u32, $a:ident, $b:ident, $c:ident) => { write_u8($out, $a); write_var_u32($out, $b); write_var_u32($out, $c); };
    (@enc $out:ident u32_u8_u32, $a:ident, $b:ident, $c:ident) => { write_var_u32($out, $a); write_u8($out, $b); write_var_u32($out, $c); };
    (@enc $out:ident arith_i32, $a:ident, $b:ident, $c:ident) => { encode_arith($out, $a); write_var_i32($out, $b); };
    (@enc $out:ident arith_u32, $a:ident, $b:ident, $c:ident) => { encode_arith($out, $a); write_var_u32($out, $b); };
    (@enc $out:ident arith_u32_u32, $a:ident, $b:ident, $c:ident) => { encode_arith($out, $a); write_var_u32($out, $b); write_var_u32($out, $c); };
    (@enc $out:ident arith_i32_u32, $a:ident, $b:ident, $c:ident) => { encode_arith($out, $a); write_var_i32($out, $b); write_var_u32($out, $c); };
    (@enc $out:ident u32_ic, $a:ident, $b:ident, $c:ident) => { write_var_u32($out, $a); };
    (@enc $out:ident local_ic_u32, $a:ident, $b:ident, $c:ident) => { write_var_u32($out, $a & 0xffff); write_var_u32($out, $b); };

    (@dec $r:ident $v:ident unit) => { Ok(Op::$v) };
    (@dec $r:ident $v:ident u32) => { Ok(Op::$v($r.read_var_u32()?)) };
    (@dec $r:ident $v:ident i32) => { Ok(Op::$v($r.read_var_i32()?)) };
    (@dec $r:ident $v:ident bool) => { Ok(Op::$v($r.read_bool()?)) };
    (@dec $r:ident $v:ident u8) => { Ok(Op::$v($r.read_u8()?)) };
    (@dec $r:ident $v:ident u32_u32) => { Ok(Op::$v($r.read_var_u32()?, $r.read_var_u32()?)) };
    (@dec $r:ident $v:ident u32_i32) => { Ok(Op::$v($r.read_var_u32()?, $r.read_var_i32()?)) };
    (@dec $r:ident $v:ident u32_bool) => { Ok(Op::$v($r.read_var_u32()?, $r.read_bool()?)) };
    (@dec $r:ident $v:ident u32_u8) => { Ok(Op::$v($r.read_var_u32()?, $r.read_u8()?)) };
    (@dec $r:ident $v:ident u8_u32_u32) => { Ok(Op::$v($r.read_u8()?, $r.read_var_u32()?, $r.read_var_u32()?)) };
    (@dec $r:ident $v:ident u32_u8_u32) => { Ok(Op::$v($r.read_var_u32()?, $r.read_u8()?, $r.read_var_u32()?)) };
    (@dec $r:ident $v:ident arith_i32) => { Ok(Op::$v(decode_arith($r)?, $r.read_var_i32()?)) };
    (@dec $r:ident $v:ident arith_u32) => { Ok(Op::$v(decode_arith($r)?, $r.read_var_u32()?)) };
    (@dec $r:ident $v:ident arith_u32_u32) => { Ok(Op::$v(decode_arith($r)?, $r.read_var_u32()?, $r.read_var_u32()?)) };
    (@dec $r:ident $v:ident arith_i32_u32) => { Ok(Op::$v(decode_arith($r)?, $r.read_var_i32()?, $r.read_var_u32()?)) };
    (@dec $r:ident $v:ident u32_ic) => { Ok(Op::$v($r.read_var_u32()?, 0)) };
    (@dec $r:ident $v:ident local_ic_u32) => {{
        let l = $r.read_var_u32()?;
        if l > MAX_LOCALS {
            return Err(DecodeError::new(format!(
                "Invalid module bytes: local slot {l} out of bounds."
            )));
        }
        Ok(Op::$v(l, $r.read_var_u32()?))
    }};
}

define_op_codec! {
    0 => Nop unit,
    1 => Pop unit,
    2 => Dup unit,
    3 => Dup2 unit,
    4 => Swap unit,
    5 => Rot3 unit,
    6 => Rot3Back unit,
    7 => Undef unit,
    8 => Null unit,
    9 => True unit,
    10 => False unit,
    11 => Uninit unit,
    12 => Int i32,
    13 => Const u32,
    14 => GetLocal u32,
    15 => GetLocal2 u32_u32,
    16 => SetLocal u32,
    17 => GetLocalChk u32_u32,
    18 => NewCell u32,
    19 => GetCell u32,
    20 => GetCellChk u32_u32,
    21 => SetCell u32,
    22 => GetUpval u32,
    23 => GetUpvalChk u32_u32,
    24 => SetUpval u32,
    25 => GetGlobal u32,
    26 => TypeofGlobal u32,
    27 => ThrowConst u32,
    28 => ThrowRef u32,
    29 => ThrowType u32,
    30 => ThrowUnsupported u32,
    31 => ThrowSyntax u32,
    32 => ThrowRange u32,
    33 => This unit,
    34 => Callee unit,
    35 => Arguments unit,
    36 => Rest u32,
    37 => GetProp u32_ic,
    38 => SetProp u32_ic,
    39 => GetElem unit,
    40 => GetElemLocalOff u8_u32_u32,
    41 => SetElem unit,
    42 => SetElemDrop unit,
    43 => PrepElemLocalOff u8_u32_u32,
    44 => SetElemLocalOff u8_u32_u32,
    45 => DestructProp u32,
    46 => DestructElem unit,
    47 => GetPropW u32,
    48 => WriteKey unit,
    49 => GetMethod u32_ic,
    50 => DelProp u32,
    51 => DelElem unit,
    52 => In unit,
    53 => InstanceOf unit,
    54 => DefineField u32,
    55 => DefineElem unit,
    56 => DefineAccessor u32_bool,
    57 => DefineAccessorElem bool,
    58 => NameByKey u8,
    59 => Class bool,
    60 => DefineMethod u32_u8,
    61 => SetFields unit,
    62 => InitFields unit,
    63 => InitStatic unit,
    64 => SuperCall u32_u32,
    65 => SuperBind unit,
    66 => GetSuper u32_u8,
    67 => PutSuper u32_u8,
    68 => ThrowReference u32,
    69 => SetHome u32,
    70 => Home unit,
    71 => CtorReturn bool,
    72 => DefineClassField u32_bool,
    73 => NewObject u32,
    74 => NewArray u32,
    75 => ArrayPush unit,
    76 => ArraySpread unit,
    77 => ObjectSpread unit,
    78 => ObjRest u32,
    79 => RequireCoercible unit,
    80 => ToKey unit,
    81 => Add unit,
    82 => Sub unit,
    83 => Mul unit,
    84 => Div unit,
    85 => Mod unit,
    86 => Pow unit,
    87 => BitAnd unit,
    88 => BitOr unit,
    89 => BitXor unit,
    90 => Shl unit,
    91 => Shr unit,
    92 => UShr unit,
    93 => Eq unit,
    94 => Ne unit,
    95 => StrictEq unit,
    96 => StrictNe unit,
    97 => Lt unit,
    98 => Le unit,
    99 => Gt unit,
    100 => Ge unit,
    101 => ArithI arith_i32,
    102 => ArithLocals arith_u32_u32,
    103 => ArithLocalR arith_u32,
    104 => ArithLocalL arith_u32,
    105 => Neg unit,
    106 => ToNumber unit,
    107 => ToNumeric unit,
    108 => Not unit,
    109 => BitNot unit,
    110 => Typeof unit,
    111 => RegExp unit,
    112 => Inc unit,
    113 => Dec unit,
    114 => ToStr unit,
    115 => Concat u32,
    116 => Template u32,
    117 => AddLocal u32,
    118 => AddLocalI u32_i32,
    119 => SubLocalI u32_i32,
    120 => IncLocal u32,
    121 => DecLocal u32,
    122 => Jump u32,
    123 => JumpIfFalse u32,
    124 => JumpIfTrue u32,
    125 => JumpUnless arith_u32,
    126 => JumpUnlessI arith_i32_u32,
    127 => JumpIfFalseLtLocal u32_u32,
    128 => JumpIfFalseLeLocal u32_u32,
    129 => JumpIfFalseKeep u32,
    130 => JumpIfTrueKeep u32,
    131 => JumpIfNotNullishKeep u32,
    132 => JumpIfNotUndef u32,
    133 => OptChain u32,
    134 => OptCall u32,
    135 => Closure u32,
    136 => Call u32,
    137 => CallSpread unit,
    138 => New u32,
    139 => NewSpread unit,
    140 => Return unit,
    141 => GeneratorStart unit,
    142 => Await unit,
    143 => Yield u32,
    144 => YieldDrop u32,
    145 => YieldStar u32,
    146 => Throw unit,
    147 => PushCatch u32,
    148 => PushFinally u32,
    149 => PopTry unit,
    150 => GetIter u32_u8,
    151 => IterNext u32_u32,
    152 => DelegateCall u32_u8_u32,
    153 => DelegateResult u32_u8,
    154 => GetAsyncIter u32_u8,
    155 => AsyncClose u32_u32,
    156 => CheckObject unit,
    157 => IterStep u32,
    158 => IterRest u32,
    159 => IterClose u32,
    160 => IterCloseQuiet u32,
    161 => ForIn u32,
    162 => LocalStore u8_u32_u32,
    163 => GetPropLocal local_ic_u32,
    164 => AddI i32,
    165 => SubI i32,
    166 => MulI i32,
    167 => DivI i32,
    168 => AddMulLocals u8_u32_u32,
    169 => MulAddLocals u8_u32_u32,
    170 => SubMulLocals u8_u32_u32,
    171 => MulSubLocals u8_u32_u32,
    172 => Dot2Locals u32_u32,
    173 => ForLoopLt u32_u32,
    174 => ForLoopLe u32_u32,
}

// ---------- encode ----------

pub(crate) fn encode(module: &CompiledModule) -> Vec<u8> {
    encode_with(module, true)
}

pub(crate) fn encode_stripped(module: &CompiledModule) -> Vec<u8> {
    encode_with(module, false)
}

fn encode_with(module: &CompiledModule, include_source: bool) -> Vec<u8> {
    let source = module.source_arc();
    let (program, atoms) = module.parts();
    let source_stripped = !include_source || source.source_stripped;
    let source_code = if source_stripped { "" } else { &*source.code };

    let mut out =
        Vec::with_capacity(256 + source.name.len() + source_code.len() + program.protos.len() * 64);

    // Header: magic (4) + version (4) + format_id (8) + payload_checksum (8, filled below)
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&bytecode_format_id().to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    debug_assert_eq!(out.len(), HEADER_LEN);

    // ModuleSource: a flags byte (0x01 typescript, 0x02 line_offset, 0x04 source_stripped),
    // followed by the wrapper line offset when 0x02 is set.
    write_str(&mut out, &source.name);
    write_str(&mut out, source_code);
    let mut flags = 0u8;
    if source.typescript {
        flags |= 0x01;
    }
    if source.line_offset > 0 {
        flags |= 0x02;
    }
    if source_stripped {
        flags |= 0x04;
    }
    out.push(flags);
    if source.line_offset > 0 {
        write_var_u32(&mut out, source.line_offset);
    }

    // Delta Strings (relative to builtins::image().atoms):
    // one contiguous UTF-8 text blob, followed by per-string lengths and delta atom StrIds.
    write_str(&mut out, atoms.delta_text());
    let delta_ends = atoms.delta_ends();
    write_len(&mut out, delta_ends.len());
    let mut prev_end: u32 = 0;
    for &end in delta_ends {
        write_var_u32(&mut out, end - prev_end);
        prev_end = end;
    }
    let delta_atoms = atoms.delta_atom_str();
    write_len(&mut out, delta_atoms.len());
    for &id in delta_atoms {
        write_var_u32(&mut out, id);
    }

    // Program
    write_bool(&mut out, program.names_constructor);

    // Consts
    write_len(&mut out, program.consts.len());
    for &s in &program.consts {
        match s.get() {
            Value::Undef => write_u8(&mut out, 0),
            Value::Null => write_u8(&mut out, 1),
            Value::Bool(false) => write_u8(&mut out, 2),
            Value::Bool(true) => write_u8(&mut out, 3),
            Value::Num(n) => {
                write_u8(&mut out, 4);
                out.extend_from_slice(&n.to_le_bytes());
            }
            Value::Str(id) => {
                write_u8(&mut out, 5);
                write_var_u32(&mut out, id);
            }
            // Program::consts only holds compile-time literals (Str, Num, or Undef BigInt slots).
            _ => unreachable!("non-literal Value in Program::consts"),
        }
    }

    // BigInts
    write_len(&mut out, program.bigints.len());
    for (idx, n) in &program.bigints {
        write_var_u32(&mut out, *idx);
        let (sign, mag) = n.to_bytes_le();
        match sign {
            Sign::NoSign => write_u8(&mut out, 0),
            Sign::Plus => {
                write_u8(&mut out, 1);
                write_len(&mut out, mag.len());
                out.extend_from_slice(&mag);
            }
            Sign::Minus => {
                write_u8(&mut out, 2);
                write_len(&mut out, mag.len());
                out.extend_from_slice(&mag);
            }
        }
    }

    // Globals
    write_len(&mut out, program.globals.len());
    for &a in &program.globals {
        write_var_u32(&mut out, a);
    }

    // Templates
    write_len(&mut out, program.templates.len());
    for site in &program.templates {
        write_len(&mut out, site.cooked.len());
        for opt in &site.cooked {
            match opt {
                None => write_u8(&mut out, 0),
                Some(Value::Str(id)) => {
                    write_u8(&mut out, 1);
                    write_var_u32(&mut out, *id);
                }
                Some(_) => unreachable!("non-string Value in TemplateSite::cooked"),
            }
        }
        write_len(&mut out, site.raw.len());
        for v in &site.raw {
            match v {
                Value::Str(id) => write_var_u32(&mut out, *id),
                _ => unreachable!("non-string Value in TemplateSite::raw"),
            }
        }
    }

    // FuncProtos
    write_len(&mut out, program.protos.len());
    for p in &program.protos {
        write_var_u32(&mut out, p.name);
        write_var_u32(&mut out, p.nparams);
        write_var_u32(&mut out, p.meta.length);
        write_var_u32(&mut out, p.nlocals);
        let flags: u8 = u8::from(p.is_async)
            | (u8::from(p.is_generator) << 1)
            | (u8::from(p.is_arrow) << 2)
            | (u8::from(p.is_program) << 3)
            | (u8::from(p.meta.is_module_entry) << 4)
            | (u8::from(p.home) << 5)
            | (u8::from(p.needs_extra) << 6)
            | (u8::from(p.meta.implicit) << 7);
        write_u8(&mut out, flags);
        write_u8(&mut out, p.class);
        match p.meta.text.filter(|_| !source_stripped) {
            None => write_u8(&mut out, 0),
            Some([start, end]) => {
                write_u8(&mut out, 1);
                write_var_u32(&mut out, start);
                write_var_u32(&mut out, end);
            }
        }

        // Captures
        write_len(&mut out, p.meta.captures.len());
        for cap in &p.meta.captures {
            match *cap {
                Capture::Cell(i) => {
                    write_u8(&mut out, 0);
                    write_var_u32(&mut out, i);
                }
                Capture::Upval(i) => {
                    write_u8(&mut out, 1);
                    write_var_u32(&mut out, i);
                }
            }
        }

        // Code + delta-encoded pos (same length)
        debug_assert_eq!(p.code.len(), p.meta.pos.expanded_len());
        write_len(&mut out, p.code.len());
        for &op in p.code.iter() {
            encode_op(&mut out, op);
        }
        let mut prev_pos: u32 = 0;
        for pos in p.meta.pos.iter() {
            write_var_i32(&mut out, pos.wrapping_sub(prev_pos) as i32);
            prev_pos = pos;
        }

        // Callees
        write_len(&mut out, p.meta.callees.len());
        for (pc, name) in &p.meta.callees {
            write_var_u32(&mut out, *pc);
            write_str(&mut out, name);
        }

        // Member sites
        write_len(&mut out, p.meta.sites.len());
        for &(pc, [obj_off, key_off]) in &p.meta.sites {
            write_var_u32(&mut out, pc);
            write_var_u32(&mut out, obj_off);
            write_var_u32(&mut out, key_off);
        }
    }

    let checksum = fnv64(&out[HEADER_LEN..]);
    out[16..HEADER_LEN].copy_from_slice(&checksum.to_le_bytes());
    out
}

// ---------- decode & validate ----------

pub(crate) fn decode(bytes: &[u8]) -> R<CompiledModule> {
    let mut r = Reader::new(bytes);

    // Header: magic (4) + version (4) + format_id (8) + payload_checksum (8)
    let magic = r.read_array::<4>()?;
    if magic != MAGIC {
        return Err(DecodeError::new(
            "Invalid module bytes: bad magic header (expected PSBC).",
        ));
    }
    let version = r.read_u32_le()?;
    if version != FORMAT_VERSION {
        return Err(DecodeError::new(format!(
            "Unsupported module bytecode format version {version} (expected {FORMAT_VERSION})."
        )));
    }
    let format_id = r.read_u64_le()?;
    let expected_id = bytecode_format_id();
    if format_id != expected_id {
        return Err(DecodeError::new(
            "Incompatible module bytes: produced by a different build of psychoscript.",
        ));
    }
    let expected_checksum = r.read_u64_le()?;
    debug_assert_eq!(r.pos, HEADER_LEN);
    let actual_checksum = fnv64(&bytes[HEADER_LEN..]);
    if actual_checksum != expected_checksum {
        return Err(DecodeError::new(
            "Invalid module bytes: payload checksum mismatch.",
        ));
    }

    // ModuleSource: a flags byte, then the wrapper line offset when it is flagged.
    let name = r.read_str()?;
    let code = r.read_str()?;
    let flags = r.read_u8()?;
    if flags & !0x07 != 0 {
        return Err(DecodeError::new(
            "Invalid module bytes: unknown module source flags.",
        ));
    }
    let typescript = (flags & 0x01) != 0;
    let line_offset = if (flags & 0x02) != 0 {
        r.read_var_u32()?
    } else {
        0
    };
    let source_stripped = (flags & 0x04) != 0;
    if source_stripped && !code.is_empty() {
        return Err(DecodeError::new(
            "Invalid module bytes: source_stripped flag set with non-empty source.",
        ));
    }
    let source = Arc::new(ModuleSource {
        name: Arc::from(name),
        code: Arc::from(code),
        typescript,
        line_offset,
        source_stripped,
    });

    // Delta Strings (contiguous UTF-8 blob + cumulative end offsets + delta atom StrIds)
    let delta_text_str = r.read_str()?;
    let delta_text_len = u32::try_from(delta_text_str.len())
        .map_err(|_| DecodeError::new("Invalid module bytes: string table exceeds u32."))?;
    let delta_bufs = r.read_count(1)?;
    let (base_bufs, base_atoms) = crate::builtins::image().atoms.counts();
    let total_bufs = base_bufs
        .checked_add(delta_bufs)
        .filter(|&n| n <= crate::vm::DEFAULT_MAX_STRINGS && u32::try_from(n).is_ok())
        .ok_or_else(|| DecodeError::new("Invalid module bytes: string table exceeds capacity."))?;
    let mut ends = Vec::with_capacity(delta_bufs.min(MAX_PREALLOC));
    let mut cur_end: u32 = 0;
    for _ in 0..delta_bufs {
        let len = r.read_var_u32()?;
        cur_end = cur_end
            .checked_add(len)
            .filter(|&e| e <= delta_text_len && delta_text_str.is_char_boundary(e as usize))
            .ok_or_else(|| {
                DecodeError::new("Invalid module bytes: string slice offset out of bounds.")
            })?;
        ends.push(cur_end);
    }
    if cur_end != delta_text_len {
        return Err(DecodeError::new(
            "Invalid module bytes: trailing bytes in string text blob.",
        ));
    }
    let delta_atoms = r.read_count(1)?;
    let total_atoms = base_atoms
        .checked_add(delta_atoms)
        .filter(|&n| n <= crate::vm::DEFAULT_MAX_STRINGS && u32::try_from(n).is_ok())
        .ok_or_else(|| DecodeError::new("Invalid module bytes: atom table exceeds capacity."))?;
    let mut atom_str = Vec::with_capacity(delta_atoms.min(MAX_PREALLOC));
    for _ in 0..delta_atoms {
        let id = r.read_var_u32()?;
        if (id as usize) >= total_bufs {
            return Err(DecodeError::new(format!(
                "Invalid module bytes: atom string {id} out of bounds."
            )));
        }
        atom_str.push(id);
    }
    let atoms = ModuleStrings::from_delta(
        Box::<str>::from(delta_text_str),
        ends.into_boxed_slice(),
        atom_str.into_boxed_slice(),
    );

    let check_str = |id: StrId| -> R<StrId> {
        if (id as usize) < total_bufs {
            Ok(id)
        } else {
            Err(DecodeError::new(format!(
                "Invalid module bytes: string index {id} out of bounds."
            )))
        }
    };
    let check_atom = |a: Atom| -> R<Atom> {
        if (a as usize) < total_atoms && atoms.atom_str(a) != crate::strings::NO_ATOM {
            Ok(a)
        } else {
            Err(DecodeError::new(format!(
                "Invalid module bytes: atom index {a} out of bounds."
            )))
        }
    };

    // Program
    let names_constructor = r.read_bool()?;

    // Consts
    let const_count = r.read_count(1)?;
    let mut consts = Vec::with_capacity(const_count.min(MAX_PREALLOC));
    for _ in 0..const_count {
        let v = match r.read_u8()? {
            0 => Slot::UNDEF,
            1 => Slot::NULL,
            2 => Slot::FALSE,
            3 => Slot::TRUE,
            4 => Slot::num(r.read_f64_le()?),
            5 => Slot::pack(Value::Str(check_str(r.read_var_u32()?)?)),
            t => {
                return Err(DecodeError::new(format!(
                    "Invalid module bytes: unknown const tag {t}."
                )));
            }
        };
        consts.push(v);
    }

    // BigInts (strictly ascending const indices)
    let bigint_count = r.read_count(2)?;
    let mut bigints = Vec::with_capacity(bigint_count.min(MAX_PREALLOC));
    let mut prev_bigint_idx: Option<u32> = None;
    for _ in 0..bigint_count {
        let idx = r.read_var_u32()?;
        if prev_bigint_idx.is_some_and(|p| idx <= p) {
            return Err(DecodeError::new(format!(
                "Invalid module bytes: duplicate or out-of-order BigInt const index {idx}."
            )));
        }
        prev_bigint_idx = Some(idx);
        let Some(&slot) = consts.get(idx as usize) else {
            return Err(DecodeError::new(format!(
                "Invalid module bytes: BigInt const index {idx} out of bounds."
            )));
        };
        if !slot.is_undef() {
            return Err(DecodeError::new(format!(
                "Invalid module bytes: BigInt const slot {idx} is not empty."
            )));
        }
        let n = match r.read_u8()? {
            0 => BigInt::ZERO,
            sign_tag @ (1 | 2) => {
                let len = r.read_var_u32()? as usize;
                if len > MAX_BIGINT_BYTES {
                    return Err(DecodeError::new(
                        "Invalid module bytes: BigInt constant exceeds maximum size.",
                    ));
                }
                let mag = r.take_bytes(len)?;
                let sign = if sign_tag == 1 {
                    Sign::Plus
                } else {
                    Sign::Minus
                };
                BigInt::from_bytes_le(sign, mag)
            }
            t => {
                return Err(DecodeError::new(format!(
                    "Invalid module bytes: unknown BigInt sign tag {t}."
                )));
            }
        };
        if !crate::builtins::bigint::fits(&n) {
            return Err(DecodeError::new(
                "Invalid module bytes: BigInt constant exceeds maximum size.",
            ));
        }
        bigints.push((idx, n));
    }

    // Globals
    let global_count = r.read_count(1)?;
    let mut globals = Vec::with_capacity(global_count.min(MAX_PREALLOC));
    for _ in 0..global_count {
        globals.push(check_atom(r.read_var_u32()?)?);
    }

    // Templates
    let template_count = r.read_count(2)?;
    let mut templates = Vec::with_capacity(template_count.min(MAX_PREALLOC));
    for _ in 0..template_count {
        let cooked_len = r.read_count(1)?;
        let mut cooked = Vec::with_capacity(cooked_len.min(MAX_PREALLOC));
        for _ in 0..cooked_len {
            let item = match r.read_u8()? {
                0 => None,
                1 => Some(Value::Str(check_str(r.read_var_u32()?)?)),
                t => {
                    return Err(DecodeError::new(format!(
                        "Invalid module bytes: unknown template cooked tag {t}."
                    )));
                }
            };
            cooked.push(item);
        }
        let raw_len = r.read_count(1)?;
        let mut raw = Vec::with_capacity(raw_len.min(MAX_PREALLOC));
        for _ in 0..raw_len {
            raw.push(Value::Str(check_str(r.read_var_u32()?)?));
        }
        if cooked.len() != raw.len() {
            return Err(DecodeError::new(
                "Invalid module bytes: template cooked/raw length mismatch.",
            ));
        }
        templates.push(TemplateSite { cooked, raw });
    }

    // FuncProtos
    let proto_count = r.read_count(10)?;
    if proto_count == 0 {
        return Err(DecodeError::new(
            "Invalid module bytes: module contains no function prototypes.",
        ));
    }
    let mut protos: Vec<Arc<FuncProto>> = Vec::with_capacity(proto_count.min(MAX_PREALLOC));
    for proto_idx in 0..proto_count {
        let name = check_atom(r.read_var_u32()?)?;
        let nparams = r.read_var_u32()?;
        let length = r.read_var_u32()?;
        let nlocals = r.read_var_u32()?;
        if nlocals > MAX_LOCALS || nparams > nlocals {
            return Err(DecodeError::new(
                "Invalid module bytes: invalid function local/param counts.",
            ));
        }
        let flags = r.read_u8()?;
        let is_async = flags & 1 != 0;
        let is_generator = flags & (1 << 1) != 0;
        let is_arrow = flags & (1 << 2) != 0;
        let is_program = flags & (1 << 3) != 0;
        let is_module_entry = flags & (1 << 4) != 0;
        let home = flags & (1 << 5) != 0;
        let needs_extra = flags & (1 << 6) != 0;
        let implicit = flags & (1 << 7) != 0;
        let class = r.read_u8()?;
        if class != 0 && class != CLASS_BASE && class != CLASS_DERIVED {
            return Err(DecodeError::new(format!(
                "Invalid module bytes: unknown class kind {class}."
            )));
        }
        if is_program {
            return Err(DecodeError::new(
                "Invalid module bytes: sync module prototype cannot set is_program.",
            ));
        }
        if proto_idx == 0 {
            if !is_module_entry
                || is_async
                || is_generator
                || is_arrow
                || home
                || needs_extra
                || implicit
                || class != 0
                || nparams != 0
                || length != 0
            {
                return Err(DecodeError::new(
                    "Invalid module bytes: invalid module entry prototype flags or signature.",
                ));
            }
        } else if is_module_entry {
            return Err(DecodeError::new(
                "Invalid module bytes: non-entry prototype cannot set is_module_entry.",
            ));
        }
        let text = match r.read_u8()? {
            0 => None,
            1 => {
                let start = r.read_var_u32()?;
                let end = r.read_var_u32()?;
                if start > end
                    || (end as usize) > source.code.len()
                    || !source.code.is_char_boundary(start as usize)
                    || !source.code.is_char_boundary(end as usize)
                {
                    return Err(DecodeError::new(
                        "Invalid module bytes: function source span out of bounds.",
                    ));
                }
                Some([start, end])
            }
            t => {
                return Err(DecodeError::new(format!(
                    "Invalid module bytes: unknown text span tag {t}."
                )));
            }
        };

        let cap_count = r.read_count(2)?;
        if proto_idx == 0 && cap_count != 0 {
            return Err(DecodeError::new(
                "Invalid module bytes: module entry prototype cannot have captures.",
            ));
        }
        let mut captures = Vec::with_capacity(cap_count.min(MAX_PREALLOC));
        for _ in 0..cap_count {
            let cap = match r.read_u8()? {
                0 => Capture::Cell(r.read_var_u32()?),
                1 => Capture::Upval(r.read_var_u32()?),
                t => {
                    return Err(DecodeError::new(format!(
                        "Invalid module bytes: unknown capture tag {t}."
                    )));
                }
            };
            captures.push(cap);
        }

        // Code + pos (each instruction takes at least 2 bytes: 1 op tag + 1 pos delta).
        let code_len = r.read_count(2)?;
        if code_len == 0 {
            return Err(DecodeError::new(
                "Invalid module bytes: function prototype has empty bytecode.",
            ));
        }
        let mut code_ops = Vec::with_capacity(code_len.min(MAX_PREALLOC));
        for _ in 0..code_len {
            code_ops.push(decode_op(&mut r)?);
        }
        let mut pos = Vec::with_capacity(code_len.min(MAX_PREALLOC));
        let mut prev_pos: u32 = 0;
        for _ in 0..code_len {
            let delta = r.read_var_i32()?;
            prev_pos = prev_pos.wrapping_add(delta as u32);
            pos.push(prev_pos);
        }

        let callee_count = r.read_count(2)?;
        let mut callees = Vec::with_capacity(callee_count.min(MAX_PREALLOC));
        let mut prev_pc: Option<u32> = None;
        for _ in 0..callee_count {
            let pc = r.read_var_u32()?;
            if (pc as usize) >= code_len || prev_pc.is_some_and(|p| pc <= p) {
                return Err(DecodeError::new(
                    "Invalid module bytes: callee entry pc out of order or bounds.",
                ));
            }
            prev_pc = Some(pc);
            callees.push((pc, Box::<str>::from(r.read_str()?)));
        }

        let site_count = r.read_count(3)?;
        let mut sites = Vec::with_capacity(site_count.min(MAX_PREALLOC));
        let mut prev_site_pc: Option<u32> = None;
        for _ in 0..site_count {
            let pc = r.read_var_u32()?;
            let obj_off = r.read_var_u32()?;
            let key_off = r.read_var_u32()?;
            if (pc as usize) >= code_len || prev_site_pc.is_some_and(|p| pc <= p) {
                return Err(DecodeError::new(
                    "Invalid module bytes: member site pc out of order or bounds.",
                ));
            }
            prev_site_pc = Some(pc);
            sites.push((pc, [obj_off, key_off]));
        }

        let ic_len = assign_ic_slots(&mut code_ops);
        protos.push(Arc::new(FuncProto {
            ic: Ic::default(),
            code: Arc::from(code_ops),
            meta: Arc::new(ProtoMeta {
                pos: PosTable::from_dense(pos),
                captures: captures.into_boxed_slice(),
                callees: callees.into_boxed_slice(),
                sites: sites.into_boxed_slice(),
                text,
                ic_len,
                length,
                is_module_entry,
                implicit,
            }),
            name,
            nparams,
            nlocals,
            source_tag: PROGRAM_SOURCE_TAG,
            is_async,
            is_generator,
            is_arrow,
            is_program,
            home,
            needs_extra,
            class,
        }));
    }

    if r.remaining() != 0 {
        return Err(DecodeError::new(format!(
            "Invalid module bytes: {} trailing byte(s).",
            r.remaining()
        )));
    }

    let program = Program {
        protos,
        consts,
        bigints,
        globals,
        templates,
        names_constructor,
    };
    validate_program(&program, &atoms, source.code.len())?;

    Ok(CompiledModule::from_parts(source, program, atoms))
}

const SLOT_NEW_CELL: u8 = 1;
const SLOT_NON_CELL_WRITE: u8 = 2;
const SLOT_CELL_USE: u8 = 4;

/// Validates every instruction operand across all prototypes so malformed bytecode can never
/// cause out-of-bounds table, local, upvalue, cell, atom, or jump-target indexing or OOM
/// reservation aborts.
///
/// Exhaustive match on [`Op`]: adding a new opcode forces validation here too.
fn validate_program(program: &Program, atoms: &ModuleStrings, source_code_len: usize) -> R<()> {
    let (_, total_atoms) = atoms.counts();
    let check_atom = |a: Atom| -> R<()> {
        if (a as usize) < total_atoms && atoms.atom_str(a) != crate::strings::NO_ATOM {
            Ok(())
        } else {
            Err(DecodeError::new(format!(
                "Invalid module bytes: opcode atom {a} out of bounds."
            )))
        }
    };
    let check_const = |i: u32| -> R<()> {
        if (i as usize) < program.consts.len() {
            Ok(())
        } else {
            Err(DecodeError::new(format!(
                "Invalid module bytes: opcode const {i} out of bounds."
            )))
        }
    };
    let check_global = |i: u32| -> R<()> {
        if (i as usize) < program.globals.len() {
            Ok(())
        } else {
            Err(DecodeError::new(format!(
                "Invalid module bytes: opcode global {i} out of bounds."
            )))
        }
    };
    let check_template = |i: u32| -> R<()> {
        if (i as usize) < program.templates.len() {
            Ok(())
        } else {
            Err(DecodeError::new(format!(
                "Invalid module bytes: opcode template {i} out of bounds."
            )))
        }
    };

    let mut slot_flags: Vec<u8> = Vec::new();
    for proto in &program.protos {
        let code_len = proto.code.len();
        // Stripped `.psbc` blobs omit source text (`source_code_len == 0`); bound `NewObject(n)`
        // by this prototype's bytecode length (each literal property emits at least one defining
        // op), preserving OOM protection while allowing object literals with >64 properties.
        let max_new_object_props = if source_code_len > 0 {
            source_code_len.clamp(64, MAX_NEW_OBJECT_PROPS) as u32
        } else {
            code_len.clamp(64, MAX_NEW_OBJECT_PROPS) as u32
        };
        let nlocals = proto.nlocals;
        let nupvals = proto.meta.captures.len() as u32;
        if !matches!(proto.code.last(), Some(Op::Return | Op::Throw)) {
            return Err(DecodeError::new(
                "Invalid module bytes: function bytecode does not terminate with Return/Throw.",
            ));
        }

        slot_flags.clear();
        slot_flags.resize(nlocals as usize, 0);

        let check_local = |l: u32| -> R<()> {
            if l < nlocals {
                Ok(())
            } else {
                Err(DecodeError::new(format!(
                    "Invalid module bytes: local slot {l} out of bounds ({nlocals})."
                )))
            }
        };
        let check_iter_slot = |slot: u32| -> R<()> {
            if slot.checked_add(1).is_some_and(|s| s < nlocals) {
                Ok(())
            } else {
                Err(DecodeError::new(format!(
                    "Invalid module bytes: iterator slot {slot} out of bounds ({nlocals})."
                )))
            }
        };
        let check_upval = |u: u32| -> R<()> {
            if u < nupvals {
                Ok(())
            } else {
                Err(DecodeError::new(format!(
                    "Invalid module bytes: upvalue slot {u} out of bounds ({nupvals})."
                )))
            }
        };
        let check_jump = |t: u32| -> R<()> {
            if (t as usize) < code_len {
                Ok(())
            } else {
                Err(DecodeError::new(format!(
                    "Invalid module bytes: jump target {t} out of bounds ({code_len})."
                )))
            }
        };

        for (pc, &op) in proto.code.iter().enumerate() {
            match op {
                Op::Closure(i) => {
                    let Some(child) = program.protos.get(i as usize) else {
                        return Err(DecodeError::new(format!(
                            "Invalid module bytes: closure proto {i} out of bounds."
                        )));
                    };
                    for &cap in &child.meta.captures {
                        match cap {
                            Capture::Cell(slot) => {
                                check_local(slot)?;
                                slot_flags[slot as usize] |= SLOT_CELL_USE;
                            }
                            Capture::Upval(u) => check_upval(u)?,
                        }
                    }
                }
                Op::Const(i)
                | Op::ThrowType(i)
                | Op::ThrowUnsupported(i)
                | Op::ThrowSyntax(i)
                | Op::ThrowRange(i)
                | Op::ThrowReference(i) => check_const(i)?,
                Op::GetGlobal(i) | Op::TypeofGlobal(i) => check_global(i)?,
                Op::Template(i) => check_template(i)?,

                Op::NewObject(n) => {
                    if n > max_new_object_props {
                        return Err(DecodeError::new(format!(
                            "Invalid module bytes: NewObject property reservation {n} exceeds cap ({max_new_object_props})."
                        )));
                    }
                }

                Op::NewCell(l) => {
                    check_local(l)?;
                    slot_flags[l as usize] |= SLOT_NEW_CELL;
                }
                Op::GetCell(l) | Op::SetCell(l) => {
                    check_local(l)?;
                    slot_flags[l as usize] |= SLOT_CELL_USE;
                }
                Op::GetCellChk(l, a) => {
                    check_local(l)?;
                    check_atom(a)?;
                    slot_flags[l as usize] |= SLOT_CELL_USE;
                }

                Op::SetLocal(l)
                | Op::AddLocal(l)
                | Op::AddLocalI(l, _)
                | Op::SubLocalI(l, _)
                | Op::IncLocal(l)
                | Op::DecLocal(l) => {
                    check_local(l)?;
                    slot_flags[l as usize] |= SLOT_NON_CELL_WRITE;
                }

                Op::GetLocal(l) | Op::ArithLocalR(_, l) | Op::ArithLocalL(_, l) => check_local(l)?,

                Op::GetLocal2(a, b) | Op::ArithLocals(_, a, b) => {
                    check_local(a)?;
                    check_local(b)?;
                }
                Op::GetElemLocalOff(_, arr, idx)
                | Op::PrepElemLocalOff(_, arr, idx)
                | Op::SetElemLocalOff(_, arr, idx) => {
                    check_local(arr)?;
                    check_local(idx)?;
                }
                Op::GetPropLocal(packed, a) => {
                    check_local(packed & 0xffff)?;
                    check_atom(a)?;
                }
                Op::AddMulLocals(a, b, c)
                | Op::MulAddLocals(a, b, c)
                | Op::SubMulLocals(a, b, c)
                | Op::MulSubLocals(a, b, c) => {
                    check_local(u32::from(a))?;
                    check_local(b)?;
                    check_local(c)?;
                }
                Op::Dot2Locals(ab, cd) => {
                    check_local(ab & 0xffff)?;
                    check_local(ab >> 16)?;
                    check_local(cd & 0xffff)?;
                    check_local(cd >> 16)?;
                }
                Op::ForLoopLt(ab, t) | Op::ForLoopLe(ab, t) => {
                    if ab & 0xff00_ff00 != 0 {
                        return Err(DecodeError::new(
                            "Invalid module bytes: non-zero unused bits in ForLoop operands.",
                        ));
                    }
                    let idx = ab & 0xff;
                    let lim = (ab >> 16) & 0xff;
                    check_local(idx)?;
                    check_local(lim)?;
                    slot_flags[idx as usize] |= SLOT_NON_CELL_WRITE;
                    check_jump(t)?;
                }
                Op::GetLocalChk(l, a) => {
                    check_local(l)?;
                    check_atom(a)?;
                }
                Op::GetUpval(u) | Op::SetUpval(u) => check_upval(u)?,
                Op::GetUpvalChk(u, a) => {
                    check_upval(u)?;
                    check_atom(a)?;
                }
                Op::SuperCall(_, nt) => check_local(nt)?,

                Op::ThrowConst(a)
                | Op::ThrowRef(a)
                | Op::GetProp(a, _)
                | Op::SetProp(a, _)
                | Op::DestructProp(a)
                | Op::GetPropW(a)
                | Op::GetMethod(a, _)
                | Op::DelProp(a)
                | Op::DefineField(a)
                | Op::DefineAccessor(a, _)
                | Op::DefineClassField(a, _) => check_atom(a)?,

                Op::NameByKey(mode) => {
                    if mode > 2 {
                        return Err(DecodeError::new(format!(
                            "Invalid module bytes: invalid NameByKey mode {mode}."
                        )));
                    }
                }
                Op::DefineMethod(a, flags) => {
                    check_atom(a)?;
                    if flags & !0b1111 != 0 {
                        return Err(DecodeError::new(format!(
                            "Invalid module bytes: invalid DefineMethod flags {flags}."
                        )));
                    }
                }
                Op::GetSuper(a, flags) => {
                    check_atom(a)?;
                    if flags & !0b11 != 0 {
                        return Err(DecodeError::new(format!(
                            "Invalid module bytes: invalid GetSuper flags {flags}."
                        )));
                    }
                }
                Op::PutSuper(a, flags) => {
                    check_atom(a)?;
                    if flags & !0b10 != 0 {
                        return Err(DecodeError::new(format!(
                            "Invalid module bytes: invalid PutSuper flags {flags}."
                        )));
                    }
                }

                Op::Jump(t)
                | Op::JumpIfFalse(t)
                | Op::JumpIfTrue(t)
                | Op::JumpUnless(_, t)
                | Op::JumpUnlessI(_, _, t)
                | Op::JumpIfFalseKeep(t)
                | Op::JumpIfTrueKeep(t)
                | Op::JumpIfNotNullishKeep(t)
                | Op::JumpIfNotUndef(t)
                | Op::OptChain(t)
                | Op::OptCall(t)
                | Op::PushCatch(t)
                | Op::PushFinally(t) => check_jump(t)?,

                Op::Yield(t) | Op::YieldDrop(t) => {
                    check_jump(t)?;
                    if pc + 1 >= code_len {
                        return Err(DecodeError::new(
                            "Invalid module bytes: Yield at end of bytecode.",
                        ));
                    }
                }
                Op::YieldStar(t) => {
                    check_jump(t)?;
                    if pc + 2 >= code_len {
                        return Err(DecodeError::new(
                            "Invalid module bytes: YieldStar without resume target.",
                        ));
                    }
                }

                Op::JumpIfFalseLtLocal(ab, t) | Op::JumpIfFalseLeLocal(ab, t) => {
                    check_local(ab & 0xffff)?;
                    check_local(ab >> 16)?;
                    check_jump(t)?;
                }

                Op::GetIter(slot, ctx) | Op::GetAsyncIter(slot, ctx) => {
                    check_iter_slot(slot)?;
                    if ctx > ITER_FOR_AWAIT {
                        return Err(DecodeError::new(format!(
                            "Invalid module bytes: invalid iterator context {ctx}."
                        )));
                    }
                    slot_flags[slot as usize] |= SLOT_NON_CELL_WRITE;
                    slot_flags[slot as usize + 1] |= SLOT_NON_CELL_WRITE;
                }
                Op::IterNext(slot, t) | Op::AsyncClose(slot, t) => {
                    check_iter_slot(slot)?;
                    check_jump(t)?;
                }
                Op::DelegateCall(slot, flags, t) => {
                    check_iter_slot(slot)?;
                    if (flags & !0b1111) != 0 || (flags & 3) > 2 {
                        return Err(DecodeError::new(format!(
                            "Invalid module bytes: invalid DelegateCall flags {flags}."
                        )));
                    }
                    check_jump(t)?;
                    if pc + 2 >= code_len {
                        return Err(DecodeError::new(
                            "Invalid module bytes: DelegateCall without continuation instruction.",
                        ));
                    }
                }
                Op::DelegateResult(t, kind) => {
                    check_jump(t)?;
                    if kind > 2 {
                        return Err(DecodeError::new(format!(
                            "Invalid module bytes: invalid DelegateResult kind {kind}."
                        )));
                    }
                }
                Op::IterStep(slot)
                | Op::IterRest(slot)
                | Op::IterClose(slot)
                | Op::IterCloseQuiet(slot) => check_iter_slot(slot)?,
                Op::ForIn(slot) => {
                    check_iter_slot(slot)?;
                    slot_flags[slot as usize] |= SLOT_NON_CELL_WRITE;
                    slot_flags[slot as usize + 1] |= SLOT_NON_CELL_WRITE;
                }

                Op::LocalStore(kind, x, y) => {
                    if kind > LOCAL_OP_DIV_I {
                        return Err(DecodeError::new(format!(
                            "Invalid module bytes: invalid LocalStore kind {kind}."
                        )));
                    }
                    if x & 0xff00 != 0 {
                        return Err(DecodeError::new(
                            "Invalid module bytes: non-zero unused bits in LocalStore destination.",
                        ));
                    }
                    let dst = x & 0xff;
                    check_local(dst)?;
                    check_local(x >> 16)?;
                    slot_flags[dst as usize] |= SLOT_NON_CELL_WRITE;
                    if kind <= LOCAL_OP_DIV {
                        check_local(y)?;
                    } else if kind == LOCAL_OP_GET_ELEM {
                        if y >> 24 != 0 {
                            return Err(DecodeError::new(
                                "Invalid module bytes: non-zero unused bits in LocalStore element offset.",
                            ));
                        }
                        check_local(y & 0xffff)?;
                    }
                    // LOCAL_OP_ADD_I..=LOCAL_OP_DIV_I carry an arbitrary i32 immediate in `y`.
                }

                Op::Nop
                | Op::Pop
                | Op::Dup
                | Op::Dup2
                | Op::Swap
                | Op::Rot3
                | Op::Rot3Back
                | Op::Undef
                | Op::Null
                | Op::True
                | Op::False
                | Op::Uninit
                | Op::Int(_)
                | Op::This
                | Op::Callee
                | Op::Arguments
                | Op::Rest(_)
                | Op::GetElem
                | Op::SetElem
                | Op::SetElemDrop
                | Op::DestructElem
                | Op::WriteKey
                | Op::DelElem
                | Op::In
                | Op::InstanceOf
                | Op::DefineElem
                | Op::DefineAccessorElem(_)
                | Op::Class(_)
                | Op::SetFields
                | Op::InitFields
                | Op::InitStatic
                | Op::SuperBind
                | Op::SetHome(_)
                | Op::Home
                | Op::CtorReturn(_)
                | Op::NewArray(_)
                | Op::ArrayPush
                | Op::ArraySpread
                | Op::ObjectSpread
                | Op::ObjRest(_)
                | Op::RequireCoercible
                | Op::ToKey
                | Op::Add
                | Op::Sub
                | Op::Mul
                | Op::Div
                | Op::Mod
                | Op::Pow
                | Op::BitAnd
                | Op::BitOr
                | Op::BitXor
                | Op::Shl
                | Op::Shr
                | Op::UShr
                | Op::Eq
                | Op::Ne
                | Op::StrictEq
                | Op::StrictNe
                | Op::Lt
                | Op::Le
                | Op::Gt
                | Op::Ge
                | Op::AddI(_)
                | Op::SubI(_)
                | Op::MulI(_)
                | Op::DivI(_)
                | Op::ArithI(_, _)
                | Op::Neg
                | Op::ToNumber
                | Op::ToNumeric
                | Op::Not
                | Op::BitNot
                | Op::Typeof
                | Op::RegExp
                | Op::Inc
                | Op::Dec
                | Op::ToStr
                | Op::Concat(_)
                | Op::Call(_)
                | Op::CallSpread
                | Op::New(_)
                | Op::NewSpread
                | Op::Return
                | Op::GeneratorStart
                | Op::Await
                | Op::Throw
                | Op::PopTry
                | Op::CheckObject => {}
            }
        }

        // Every cell slot read by GetCell/SetCell or captured by a child closure must be
        // initialized by NewCell in this prototype and never overwritten by a non-cell local write.
        for (slot, &f) in slot_flags.iter().enumerate() {
            if f & SLOT_CELL_USE != 0
                && (slot < proto.nparams as usize
                    || (f & SLOT_NEW_CELL == 0)
                    || (f & SLOT_NON_CELL_WRITE != 0))
            {
                return Err(err_static(
                    "Invalid module bytes: closure cell slot is not initialized exclusively by NewCell.",
                ));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytecode_format_id_hashes_all_sub_opcode_constants_and_round_trips() {
        let local_vals: Vec<u8> = LOCAL_OP_SCHEMA.iter().map(|&(_, v)| v).collect();
        let expected_local: Vec<u8> = (0..=LOCAL_OP_DIV_I).collect();
        assert_eq!(local_vals, expected_local);

        let iter_vals: Vec<u8> = ITER_SCHEMA.iter().map(|&(_, v)| v).collect();
        let expected_iter: Vec<u8> = (0..=ITER_FOR_AWAIT).collect();
        assert_eq!(iter_vals, expected_iter);

        assert_ne!(bytecode_format_id(), 0);

        #[cfg(feature = "compiler")]
        {
            let compiled = crate::run::compile_module(
                "const sum = (a, b) => a + b; return { sum };",
                "test.js",
                false,
                0,
                1024,
            )
            .expect("compile_module");
            assert!(!compiled.is_source_stripped());
            let bytes = compiled.to_bytes();
            let decoded = CompiledModule::from_bytes(&bytes).expect("from_bytes");
            assert!(!decoded.is_source_stripped());
            assert_eq!(decoded.to_bytes(), bytes);
        }
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn to_bytes_stripped_omits_source_preserves_pos_table_and_executes() {
        use std::fmt::Write;
        let mut props = String::from("const big = {");
        for i in 0..100 {
            let _ = write!(props, " k{i}: {i},");
        }
        props.push_str(" };");
        let src = format!(
            "// padding comment to make source text significantly larger than bytecode\n             {props}\n             function sumBig() {{\n                 return big.k0 + big.k50 + big.k99;\n             }}\n             function boom() {{\n                 return null.x;\n             }}\n             return {{ sumBig, boom, desc: () => sumBig.toString() }};"
        );
        let compiled =
            crate::run::compile_module(&src, "stripped_mod.js", false, 2, src.len() + 64)
                .expect("compile_module");
        let full = compiled.to_bytes();
        let stripped = compiled.to_bytes_stripped();
        assert!(
            stripped.len() + src.len() / 2 < full.len(),
            "stripped ({}) should omit source ({} B) vs full ({})",
            stripped.len(),
            src.len(),
            full.len()
        );

        let decoded = CompiledModule::from_bytes(&stripped).expect("from_bytes stripped");
        assert_eq!(decoded.name(), "stripped_mod.js");
        assert_eq!(decoded.code(), "");
        assert!(decoded.is_source_stripped());
        assert_eq!(decoded.line_offset(), 2);
        assert!(!decoded.is_typescript());
        assert_eq!(decoded.to_bytes(), stripped);
        assert_eq!(decoded.to_bytes_stripped(), stripped);
        // Re-decoding via to_bytes() keeps source_stripped = true.
        assert!(
            CompiledModule::from_bytes(&decoded.to_bytes())
                .expect("re-decode")
                .is_source_stripped()
        );

        // PosTable is preserved verbatim while Function.prototype.toString spans are cleared.
        let orig_protos = &compiled.parts().0.protos;
        let dec_protos = &decoded.parts().0.protos;
        assert_eq!(orig_protos.len(), dec_protos.len());
        for (orig, dec) in orig_protos.iter().zip(dec_protos.iter()) {
            assert_eq!(
                orig.meta.pos.iter().collect::<Vec<_>>(),
                dec.meta.pos.iter().collect::<Vec<_>>()
            );
            assert!(dec.meta.text.is_none());
        }

        // Executes cleanly via LiveSession::start_boot_only (including >64-prop object literal).
        let rt = crate::Runtime::make().boot_modules([decoded]);
        let mut session = crate::LiveSession::start_boot_only(&rt, &crate::ProgramOptions::new())
            .expect("start_boot_only");
        session
            .enter(|ctx| {
                let sum_fn = ctx.get_global("sumBig").unwrap();
                let sum = ctx.call(sum_fn, crate::Val::undefined(), &[]).unwrap();
                assert_eq!(sum.as_f64(), Some(149.0));

                let desc_fn = ctx.get_global("desc").unwrap();
                let desc = ctx.call(desc_fn, crate::Val::undefined(), &[]).unwrap();
                assert_eq!(
                    ctx.text(desc).as_deref(),
                    Some("function sumBig() { [native code] }")
                );

                let boom_fn = ctx.get_global("boom").unwrap();
                let err = ctx
                    .call(boom_fn, crate::Val::undefined(), &[])
                    .expect_err("boom throws TypeError");
                let stack = ctx.get(err, "stack").unwrap();
                let stack_text = ctx.text(stack).unwrap_or_default();
                assert!(
                    stack_text.contains("boom (stripped_mod.js:"),
                    "expected module and function name in stack, got: {stack_text}"
                );
            })
            .expect("enter");
    }
}
