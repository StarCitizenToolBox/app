//! Bytecode: a compact stack-machine instruction set and compiled function prototypes.

use std::sync::Arc;

use crate::object::Atom;

/// One instruction. Operands are slot, constant, atom or jump-target indexes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Nop,
    Pop,
    Dup,
    /// `a b` -> `a b a b`
    Dup2,
    /// `a b` -> `b a`
    Swap,
    /// `a b c` -> `c a b`
    Rot3,
    /// `a b c` -> `b c a`
    Rot3Back,
    Undef,
    Null,
    True,
    False,
    Uninit,
    Int(i32),
    Const(u32),

    GetLocal(u32),
    /// Two `GetLocal`s.
    GetLocal2(u32, u32),
    SetLocal(u32),
    /// Reads a local that may be in its temporal dead zone; the second operand is the name's atom.
    GetLocalChk(u32, Atom),
    /// Allocates a fresh closure cell into a local slot; the cell instructions take that slot.
    NewCell(u32),
    GetCell(u32),
    GetCellChk(u32, Atom),
    SetCell(u32),
    GetUpval(u32),
    GetUpvalChk(u32, Atom),
    SetUpval(u32),
    GetGlobal(u32),
    TypeofGlobal(u32),
    ThrowConst(Atom),
    ThrowRef(Atom),
    /// Throws a `TypeError` with a constant message, for syntax that is only rejected when it runs.
    ThrowType(u32),
    /// Throws the `UnsupportedSyntax` `SyntaxError` for the syntax whose ESTree node type is the string constant: the
    /// reference compiles unsupported syntax to a throw where it stands, so code that never reaches it still runs.
    ThrowUnsupported(u32),
    /// Throws a `SyntaxError` with a constant message, for syntax that is only rejected when it runs.
    ThrowSyntax(u32),
    /// Throws a `RangeError` with a constant message: a BigInt literal past the size cap.
    ThrowRange(u32),
    This,
    Callee,
    Arguments,
    Rest(u32),

    /// Property read: `(atom, ic_slot)` where `ic_slot` indexes `FuncProto::ic`.
    GetProp(Atom, u32),
    /// `GetLocal(i)` followed by `GetProp(a)`: reads property `a` of local `i` without pushing the receiver.
    /// Packed as `(local | (ic_slot << 16), atom)` (`local <= 65_535`, dense `ic_slot` saturating at `65_535`).
    GetPropLocal(u32, Atom),
    /// Property write: `(atom, ic_slot)` where `ic_slot` indexes `FuncProto::ic`.
    SetProp(Atom, u32),
    GetElem,
    /// `local_arr[local_idx]` (`off == 0`) or `local_arr[local_idx + off]` (`off >= 1`): `(off, arr, idx)`.
    GetElemLocalOff(u8, u32, u32),
    SetElem,
    /// Statement-position `SetElem` that discards the assigned value.
    SetElemDrop,
    /// Pre-RHS target preparation for statement-position `local_arr[local_idx + off] = rhs`:
    /// pushes `[arr, key]` after `write_key` so `rhs` runs after base/key evaluation and validation.
    PrepElemLocalOff(u8, u32, u32),
    /// Statement-position `local_arr[local_idx + off] = pop()` when RHS is proven pure: `(off, arr, idx)`.
    SetElemLocalOff(u8, u32, u32),
    /// A destructuring pattern's read of `key`: a member read that lets a promise's missing key read as undefined.
    DestructProp(Atom),
    /// `obj key` -> `value`: [`Op::DestructProp`] with a key that `ToKey` made.
    DestructElem,
    /// `obj` -> `value`: the read of a member an assignment or update then writes, which fails first unless the member
    /// can be written (`Vm::check_writable`).
    GetPropW(Atom),
    /// `obj key` -> `obj key`: a computed member's key as a write target (`Vm::write_key`).
    WriteKey,
    /// `obj` -> `f obj`: `(atom, ic_slot)` where `ic_slot` indexes `FuncProto::ic`.
    GetMethod(Atom, u32),
    DelProp(Atom),
    DelElem,
    In,
    InstanceOf,
    DefineField(Atom),
    DefineElem,
    /// An object literal's `get x() {}` (`false`) or `set x(v) {}` (`true`): the function on top, the object under it.
    DefineAccessor(Atom, bool),
    /// The same with a computed key, which is under the function.
    DefineAccessorElem(bool),
    /// Names the anonymous function on top by the key under it (the reference's `SET_NAME` 1, 2 and 3): `0` the key,
    /// `1` `get <key>`, `2` `set <key>`.
    NameByKey(u8),
    /// Classes. `Class(derived)` makes the constructor on top a class: `[ctor] -> [ctor, proto]`, or with a parent
    /// `[parent, ctor] -> [ctor, proto]`.
    Class(bool),
    /// `[ctor, proto, (key), fn] -> [ctor, proto]`: a hidden method of the prototype, or of the constructor when
    /// static. The flags: 1 static, 2 computed key, 4 getter, 8 setter.
    DefineMethod(Atom, u8),
    /// `[ctor, proto, fn] -> [ctor, proto]`: `fn` defines the class's instance fields.
    SetFields,
    /// `[this] -> [result]`: runs the running constructor's instance field initializer on `this`, when it has one.
    InitFields,
    /// `[ctor, fn] -> [result]`: runs a static field initializer with the constructor as `this`.
    InitStatic,
    /// `super(...)` in a derived constructor: constructs its parent for the new target in local `.1`, `[...args] ->
    /// [instance]` with `.0` arguments, or `[argsArr] -> [instance]` when `.0` is `u32::MAX`.
    SuperCall(u32, u32),
    /// `[instance, this] -> [instance]`: fails unless the `this` binding is still unbound.
    SuperBind,
    /// `super.x`: `[home, this, (key)] -> [value]`, or `[value, this]` to call it. The flags: 1 keep the receiver,
    /// 2 computed key.
    GetSuper(Atom, u8),
    /// `super.x = v`: `[home, this, (key), v] -> [v]`. The flags: 2 computed key.
    PutSuper(Atom, u8),
    /// Throws a ReferenceError with this message.
    ThrowReference(u32),
    /// An object literal method that uses `super` gets the object `.0` below it as its home: `[o, .., fn]`.
    SetHome(u32),
    /// The running method's home object.
    Home,
    /// A class constructor's result, `[v, this] -> [result]`: `v` if it is an object, else `this`; a derived
    /// constructor (`true`) refuses any other value and an unbound `this`.
    CtorReturn(bool),
    /// A class field, `[o, (key), v] -> [o]` (key on the stack when `.1`): defined as data, or a TypeError.
    DefineClassField(Atom, bool),
    /// A new object; the operand is how many properties its literal names, which it gets room for at once.
    NewObject(u32),
    NewArray(u32),
    ArrayPush,
    ArraySpread,
    ObjectSpread,
    /// `src k1..kn` -> `rest`
    ObjRest(u32),
    RequireCoercible,
    /// ToPropertyKey on the top, so a key converts once when it is both read and written.
    ToKey,

    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    UShr,
    Eq,
    Ne,
    StrictEq,
    StrictNe,
    Lt,
    Le,
    Gt,
    Ge,
    /// Direct binary arithmetic with an integer immediate right operand (1-stage dispatch).
    AddI(i32),
    SubI(i32),
    MulI(i32),
    DivI(i32),
    /// A binary operator whose right operand is an integer immediate (mod and comparisons).
    ArithI(Arith, i32),
    /// `local[a] op local[b]` -> pushes result.
    ArithLocals(Arith, u32, u32),
    /// `<tos> op local[b]` -> replaces top of stack in place.
    ArithLocalR(Arith, u32),
    /// `local[a] op <tos>` -> replaces top of stack in place (when RHS does not write `local[a]`).
    ArithLocalL(Arith, u32),
    /// Fused 3-local linear-algebra ops (plain local slots < 256).
    /// Uses `Op`'s existing `(u8, u32, u32)` / `(u32, u32)` payload shapes (leaving bytes 2..4
    /// dead padding) so the dispatch header stays at 4 loads.
    /// `local[a] + (local[b] * local[c])`
    AddMulLocals(u8, u32, u32),
    /// `(local[a] * local[b]) + local[c]`
    MulAddLocals(u8, u32, u32),
    /// `local[a] - (local[b] * local[c])`
    SubMulLocals(u8, u32, u32),
    /// `(local[a] * local[b]) - local[c]`
    MulSubLocals(u8, u32, u32),
    /// Fused 4-local dot-product op: `(local[a] * local[b]) + (local[c] * local[d])`,
    /// packed as `((a as u32) | ((b as u32) << 16), (c as u32) | ((d as u32) << 16))`.
    Dot2Locals(u32, u32),
    Neg,
    ToNumber,
    ToNumeric,
    Not,
    BitNot,
    Typeof,
    /// Pops the pattern and flags strings, pushes a new RegExp.
    RegExp,
    Inc,
    Dec,
    ToStr,
    Concat(u32),
    /// Pushes the strings array of a tagged template site, made once per run.
    Template(u32),
    /// `local += pop()` in statement position, appending in place to a string only this local holds.
    AddLocal(u32),
    /// `local += k` on a plain local in statement position for an integer immediate.
    AddLocalI(u32, i32),
    /// `local -= k` on a plain local in statement position for an integer immediate.
    SubLocalI(u32, i32),
    /// `local++` on a plain local in statement position.
    IncLocal(u32),
    /// `local--` on a plain local in statement position.
    DecLocal(u32),
    /// Counted `for` loop footer (`((idx as u32) | ((lim as u32) << 16), body_target)`):
    /// back-edge tick, `idx++`, branch to `body_target` while `idx < lim`.
    ForLoopLt(u32, u32),
    /// Counted `for` loop footer (`((idx as u32) | ((lim as u32) << 16), body_target)`):
    /// back-edge tick, `idx++`, branch to `body_target` while `idx <= lim`.
    ForLoopLe(u32, u32),

    Jump(u32),
    JumpIfFalse(u32),
    JumpIfTrue(u32),
    /// A comparison fused with the `JumpIfFalse` after it: `a b` -> ``, jumping when `a op b` is false.
    JumpUnless(Arith, u32),
    /// `JumpUnless` with an integer immediate as the right operand: `a` -> ``.
    JumpUnlessI(Arith, i32, u32),
    /// Fused `GetLocal2(a, b) + Lt + JumpIfFalse(t)`: `((a as u32) | ((b as u32) << 16), t)`.
    JumpIfFalseLtLocal(u32, u32),
    /// Fused `GetLocal2(a, b) + Le + JumpIfFalse(t)`: `((a as u32) | ((b as u32) << 16), t)`.
    JumpIfFalseLeLocal(u32, u32),
    JumpIfFalseKeep(u32),
    JumpIfTrueKeep(u32),
    JumpIfNotNullishKeep(u32),
    JumpIfNotUndef(u32),
    /// If the top is nullish, replace it with `undefined` and jump.
    OptChain(u32),
    /// If the callee under the receiver is nullish, replace both with `undefined` and jump.
    OptCall(u32),

    Closure(u32),
    Call(u32),
    CallSpread,
    New(u32),
    NewSpread,
    Return,
    GeneratorStart,
    Await,
    /// Suspends a generator. `next(v)` resumes at the operand with `v` pushed; `return(v)` resumes just after the
    /// `yield`, at its inline return path, with `v` pushed; `throw(e)` throws at the `yield`.
    Yield(u32),
    /// A `yield` whose result is unused: `next` resumes it without pushing.
    YieldDrop(u32),
    /// The `yield` of a `yield*`: like `Yield`, but `throw(e)` resumes two instructions after it with `e` pushed.
    YieldStar(u32),

    Throw,
    PushCatch(u32),
    PushFinally(u32),
    PopTry,

    /// Opens an iterator into a slot; the context (`ITER_*`) words the error for a value that is not iterable.
    GetIter(u32, u8),
    IterNext(u32, u32),
    /// One `yield*` step: `received` -> `result`, calling the iterator's `next`, `throw` or `return` (the flag's low
    /// bits 0, 1, 2) with it. Jumps with `received` when `throw` or `return` is missing. Without the async flag, an
    /// iterator the VM runs itself skips the result: it pushes the value and continues after the `DelegateResult`
    /// that follows, or at that instruction's target when done.
    DelegateCall(u32, u8, u32),
    /// `result` -> `value`, jumping when the iterator result is done.
    DelegateResult(u32, u8),
    /// Opens an async iterator into a slot: `Symbol.asyncIterator`, or a sync iterator adapted to async; the
    /// context is `ITER_FOR_AWAIT` or `ITER_DELEGATE`.
    GetAsyncIter(u32, u8),
    /// Pushes the result of calling the iterator's `return()`, or jumps when it has none.
    AsyncClose(u32, u32),
    /// Throws a `TypeError` unless the top is an object.
    CheckObject,
    IterStep(u32),
    IterRest(u32),
    IterClose(u32),
    IterCloseQuiet(u32),
    ForIn(u32),
    /// Direct destination-register local superinstruction (`LOCAL_OP_*`):
    /// - `LOCAL_OP_ADD/SUB/MUL/DIV`: `local[dst] = local[a] op local[b]` with `x = dst | (a << 16)`, `y = b`.
    /// - `LOCAL_OP_GET_ELEM`: `local[dst] = local[arr][local[idx] + off]` with `x = dst | (arr << 16)`, `y = idx | (off << 16)`.
    /// - `LOCAL_OP_ADD_I/SUB_I/SUB_IMM/MUL_I/DIV_I`: `local[dst] = local[src] op k` (or `k - local[src]`) with `x = dst | (src << 16)`, `y = k as u32`.
    ///
    /// Uses `Op`'s existing `(u8, u32, u32)` payload shape so the dispatch header stays at 4 loads.
    LocalStore(u8, u32, u32),
}

// Keep bytecode dense: new superinstructions must fit within the existing 12-byte Op layout.
const _: () = assert!(std::mem::size_of::<Op>() == 12);

pub const LOCAL_OP_ADD: u8 = 0;
pub const LOCAL_OP_SUB: u8 = 1;
pub const LOCAL_OP_MUL: u8 = 2;
pub const LOCAL_OP_DIV: u8 = 3;
pub const LOCAL_OP_GET_ELEM: u8 = 4;
pub const LOCAL_OP_ADD_I: u8 = 5;
pub const LOCAL_OP_SUB_I: u8 = 6;
pub const LOCAL_OP_SUB_IMM: u8 = 7;
pub const LOCAL_OP_MUL_I: u8 = 8;
pub const LOCAL_OP_DIV_I: u8 = 9;
pub const ITER_FOR_OF: u8 = 0;
pub const ITER_DESTRUCTURE: u8 = 1;
pub const ITER_DELEGATE: u8 = 2;
pub const ITER_SPREAD: u8 = 3;
pub const ITER_FOR_AWAIT: u8 = 4;

/// The largest program accepted when [`Limits::max_source_bytes`](crate::Limits::max_source_bytes) is `None`
/// (256 KiB); `run::compile` refuses a larger one.
pub const DEFAULT_MAX_SOURCE_BYTES: usize = 256 * 1024;
/// The `DelegateCall` flag for an async generator's `yield*`, whose results are awaited.
pub const DELEGATE_ASYNC: u8 = 4;
/// The `DelegateCall` flag for `for await`, which calls `next()` without an argument.
pub const DELEGATE_NO_ARG: u8 = 8;
/// The reference's orientation to the supported subset, which unsupported syntax reports and suggests.
pub const SUPPORTED_SYNTAX: &str = "This is a restricted JavaScript-like language. Supported: plain and async functions, data literals, destructuring, standard control flow, await and Promise, and built-ins such as Array, Object, Math, JSON, Date, RegExp, Map, Set, and URL. Unsupported: private class members and custom Symbols.";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Arith {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Lt,
    Le,
    Gt,
    Ge,
    StrictEq,
    StrictNe,
}

#[cfg(feature = "compiler")]
impl Arith {
    pub fn is_comparison(self) -> bool {
        !matches!(
            self,
            Arith::Add | Arith::Sub | Arith::Mul | Arith::Div | Arith::Mod
        )
    }

    pub fn of(op: Op) -> Option<Arith> {
        Some(match op {
            Op::Add => Arith::Add,
            Op::Sub => Arith::Sub,
            Op::Mul => Arith::Mul,
            Op::Div => Arith::Div,
            Op::Mod => Arith::Mod,
            Op::Lt => Arith::Lt,
            Op::Le => Arith::Le,
            Op::Gt => Arith::Gt,
            Op::Ge => Arith::Ge,
            Op::StrictEq => Arith::StrictEq,
            Op::StrictNe => Arith::StrictNe,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Capture {
    /// A cell of the enclosing frame.
    Cell(u32),
    /// An upvalue of the enclosing closure.
    Upval(u32),
}

pub const CLASS_BASE: u8 = 1;
pub const CLASS_DERIVED: u8 = 2;

/// Per-module source metadata attached to [`FuncProto`]s compiled as named modules.
#[derive(Clone, Debug)]
pub struct ModuleSource {
    pub name: Arc<str>,
    pub code: Arc<str>,
    pub typescript: bool,
    /// Wrapper lines prepended before the body, subtracted when reporting a position.
    pub line_offset: u32,
    /// Whether the module's source text was stripped during `.psbc` serialization
    /// (`CompiledModule::to_bytes_stripped`).
    pub source_stripped: bool,
}

/// Source tag for `Vm::code` (`source == 0`), stored as `1` so `Option<CallSite>` uses niche `0`
/// and stays 8 bytes with `offset` uninitialized on `None` (matching `Option<u32>` exactly).
pub(crate) const PROGRAM_SOURCE_TAG: std::num::NonZeroU32 = std::num::NonZeroU32::MIN;

/// A bytecode source site: `tag = source + 1` (`1` = `Vm::code`, `2..` = loaded named module) and
/// byte `offset`. `Option<CallSite>` is 8 bytes, identical to `Option<u32>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CallSite {
    pub(crate) tag: std::num::NonZeroU32,
    pub(crate) offset: u32,
}

impl CallSite {
    #[inline(always)]
    pub(crate) fn new(offset: u32, source: u32) -> Self {
        Self {
            tag: std::num::NonZeroU32::new(source.saturating_add(1)).unwrap_or(PROGRAM_SOURCE_TAG),
            offset,
        }
    }

    #[inline(always)]
    pub(crate) fn from_tag(tag: std::num::NonZeroU32, offset: u32) -> Self {
        Self { tag, offset }
    }

    #[inline(always)]
    pub(crate) fn is_program(self) -> bool {
        self.tag == PROGRAM_SOURCE_TAG
    }

    #[inline(always)]
    pub(crate) fn offset(self) -> u32 {
        self.offset
    }

    #[inline(always)]
    pub(crate) fn source(self) -> u32 {
        self.tag.get() - 1
    }
}

/// Rebases table indices and remaps interned atoms in a single instruction when merging a
/// precompiled module into a live VM. Returns `false` on `u32` table index overflow.
///
/// Intentionally exhaustive (no wildcard arm): adding a new [`Op`] variant forces classification
/// here so proto/const/global/template/atom operands can never be silently corrupted.
pub(crate) fn rebase_op(
    op: &mut Op,
    proto_base: u32,
    const_base: u32,
    global_base: u32,
    template_base: u32,
    remap_atom: &mut impl FnMut(Atom) -> Atom,
) -> bool {
    match op {
        // Proto index
        Op::Closure(i) => {
            let Some(next) = i.checked_add(proto_base) else {
                return false;
            };
            *i = next;
        }
        // Constant pool index
        Op::Const(i)
        | Op::ThrowType(i)
        | Op::ThrowUnsupported(i)
        | Op::ThrowSyntax(i)
        | Op::ThrowRange(i)
        | Op::ThrowReference(i) => {
            let Some(next) = i.checked_add(const_base) else {
                return false;
            };
            *i = next;
        }
        // Global slot index
        Op::GetGlobal(i) | Op::TypeofGlobal(i) => {
            let Some(next) = i.checked_add(global_base) else {
                return false;
            };
            *i = next;
        }
        // Tagged template site index
        Op::Template(i) => {
            let Some(next) = i.checked_add(template_base) else {
                return false;
            };
            *i = next;
        }
        // Interned property/binding name atoms
        Op::GetLocalChk(_, a)
        | Op::GetCellChk(_, a)
        | Op::GetUpvalChk(_, a)
        | Op::ThrowConst(a)
        | Op::ThrowRef(a)
        | Op::GetProp(a, _)
        | Op::GetPropLocal(_, a)
        | Op::SetProp(a, _)
        | Op::DestructProp(a)
        | Op::GetPropW(a)
        | Op::GetMethod(a, _)
        | Op::DelProp(a)
        | Op::DefineField(a)
        | Op::DefineAccessor(a, _)
        | Op::DefineMethod(a, _)
        | Op::GetSuper(a, _)
        | Op::PutSuper(a, _)
        | Op::DefineClassField(a, _) => *a = remap_atom(*a),
        // Instructions carrying no table indices or atoms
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
        | Op::GetLocal(_)
        | Op::GetLocal2(_, _)
        | Op::SetLocal(_)
        | Op::NewCell(_)
        | Op::GetCell(_)
        | Op::SetCell(_)
        | Op::GetUpval(_)
        | Op::SetUpval(_)
        | Op::This
        | Op::Callee
        | Op::Arguments
        | Op::Rest(_)
        | Op::GetElem
        | Op::GetElemLocalOff(_, _, _)
        | Op::SetElem
        | Op::SetElemDrop
        | Op::PrepElemLocalOff(_, _, _)
        | Op::SetElemLocalOff(_, _, _)
        | Op::DestructElem
        | Op::WriteKey
        | Op::DelElem
        | Op::In
        | Op::InstanceOf
        | Op::DefineElem
        | Op::DefineAccessorElem(_)
        | Op::NameByKey(_)
        | Op::Class(_)
        | Op::SetFields
        | Op::InitFields
        | Op::InitStatic
        | Op::SuperCall(_, _)
        | Op::SuperBind
        | Op::SetHome(_)
        | Op::Home
        | Op::CtorReturn(_)
        | Op::NewObject(_)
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
        | Op::ArithLocals(_, _, _)
        | Op::ArithLocalR(_, _)
        | Op::ArithLocalL(_, _)
        | Op::AddMulLocals(_, _, _)
        | Op::MulAddLocals(_, _, _)
        | Op::SubMulLocals(_, _, _)
        | Op::MulSubLocals(_, _, _)
        | Op::Dot2Locals(_, _)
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
        | Op::AddLocal(_)
        | Op::AddLocalI(_, _)
        | Op::SubLocalI(_, _)
        | Op::LocalStore(_, _, _)
        | Op::IncLocal(_)
        | Op::DecLocal(_)
        | Op::ForLoopLt(_, _)
        | Op::ForLoopLe(_, _)
        | Op::Jump(_)
        | Op::JumpIfFalse(_)
        | Op::JumpIfTrue(_)
        | Op::JumpUnless(_, _)
        | Op::JumpUnlessI(_, _, _)
        | Op::JumpIfFalseLtLocal(_, _)
        | Op::JumpIfFalseLeLocal(_, _)
        | Op::JumpIfFalseKeep(_)
        | Op::JumpIfTrueKeep(_)
        | Op::JumpIfNotNullishKeep(_)
        | Op::JumpIfNotUndef(_)
        | Op::OptChain(_)
        | Op::OptCall(_)
        | Op::Call(_)
        | Op::CallSpread
        | Op::New(_)
        | Op::NewSpread
        | Op::Return
        | Op::GeneratorStart
        | Op::Await
        | Op::Yield(_)
        | Op::YieldDrop(_)
        | Op::YieldStar(_)
        | Op::Throw
        | Op::PushCatch(_)
        | Op::PushFinally(_)
        | Op::PopTry
        | Op::GetIter(_, _)
        | Op::IterNext(_, _)
        | Op::DelegateCall(_, _, _)
        | Op::DelegateResult(_, _)
        | Op::GetAsyncIter(_, _)
        | Op::AsyncClose(_, _)
        | Op::CheckObject
        | Op::IterStep(_)
        | Op::IterRest(_)
        | Op::IterClose(_)
        | Op::IterCloseQuiet(_)
        | Op::ForIn(_) => {}
    }
    true
}

const _: () = assert!(std::mem::size_of::<Op>() == 12);

/// Assigns dense inline-cache slot indices to all property-access instructions (`GetProp`,
/// `GetPropLocal`, `SetProp`, `GetMethod`) and returns the number of IC slots required (`0` when
/// the function has no property-access instructions).
///
/// For `GetPropLocal(packed, atom)`, the low 16 bits hold the local index (`<= 65_535`) and the
/// high 16 bits hold the dense IC slot (saturating at `u16::MAX` if a single function exceeds
/// 65,535 property sites; IC entries are checked hints so sharing the last slot is always sound).
pub(crate) fn assign_ic_slots(code: &mut [Op]) -> u32 {
    let mut next: u32 = 0;
    for op in code.iter_mut() {
        match op {
            Op::GetProp(_, slot) | Op::SetProp(_, slot) | Op::GetMethod(_, slot) => {
                *slot = next.min(u32::MAX - 1);
                next = next.saturating_add(1);
            }
            Op::GetPropLocal(packed, _) => {
                let local = *packed & 0xffff;
                let slot = next.min(u16::MAX as u32);
                *packed = local | (slot << 16);
                if slot == next {
                    next += 1;
                }
            }
            _ => {}
        }
    }
    next
}

/// One inline-cache word per property-access instruction: where a member instruction last found its
/// key in the holder's properties. A hint only, checked on every use, so a stale or shared one is
/// never wrong.
///
/// Allocated lazily on first property access inside the function so uncalled functions and
/// compiled templates hold zero IC heap bytes. Shared `BootImage`/`Compiled` `Arc<FuncProto>`s
/// initialize their lazy IC once on first use across sharing VMs (preserving prior sharing at
/// zero idle bytes).
#[derive(Debug, Default)]
pub(crate) struct Ic(std::sync::OnceLock<Box<[std::sync::atomic::AtomicU32]>>);

impl Ic {
    #[inline(always)]
    pub(crate) fn get(&self) -> Option<&[std::sync::atomic::AtomicU32]> {
        self.0.get().map(Box::as_ref)
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn init(&self, n: usize) -> &[std::sync::atomic::AtomicU32] {
        self.0.get_or_init(|| {
            (0..n)
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect()
        })
    }

    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn is_init(&self) -> bool {
        self.0.get().is_some()
    }

    /// Heap bytes currently allocated by this inline cache (`0` until lazily initialized).
    #[inline(always)]
    pub(crate) fn heap_bytes(&self) -> usize {
        self.0.get().map_or(0, |slots| {
            slots
                .len()
                .saturating_mul(std::mem::size_of::<std::sync::atomic::AtomicU32>())
        })
    }
}

impl Clone for Ic {
    fn clone(&self) -> Ic {
        Ic::default()
    }
}

/// Run-length encoded per-instruction source-offset table.
///
/// Consecutive identical offsets are stored as `[end_pc_0, offset_0, end_pc_1, offset_1, ...]`
/// where each `end_pc` is an exclusive instruction index (`dense == false`). Whenever RLE would
/// not strictly shrink the table (`runs * 2 >= pos.len()`), the raw 1:1 per-`pc` slice is kept
/// (`dense == true`), guaranteeing `words.len() <= pos.len()` in all cases.
#[derive(Clone, Default)]
pub struct PosTable {
    words: Box<[u32]>,
    dense: bool,
}

impl PosTable {
    /// Compresses a dense per-`pc` offset vector into RLE pairs when strictly smaller, or keeps it
    /// dense otherwise.
    pub fn from_dense(pos: Vec<u32>) -> Self {
        if pos.is_empty() {
            return Self::default();
        }
        let mut runs: usize = 1;
        let mut prev = pos[0];
        for &p in &pos[1..] {
            if p != prev {
                runs += 1;
                prev = p;
            }
        }
        if runs.saturating_mul(2) >= pos.len() || u32::try_from(pos.len()).is_err() {
            return Self {
                words: pos.into_boxed_slice(),
                dense: true,
            };
        }
        let mut words = Vec::with_capacity(runs * 2);
        let mut cur = pos[0];
        for (i, &p) in pos.iter().enumerate().skip(1) {
            if p != cur {
                words.push(i as u32);
                words.push(cur);
                cur = p;
            }
        }
        words.push(pos.len() as u32);
        words.push(cur);
        debug_assert_eq!(words.len(), runs * 2);
        Self {
            words: words.into_boxed_slice(),
            dense: false,
        }
    }

    /// Number of stored `u32` words in the backing buffer (distinct from [`Self::expanded_len`],
    /// which returns the per-`pc` instruction count). Used by `mem_stats` for exact heap
    /// accounting.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.words.len()
    }

    /// Whether the table holds no positions at all.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Number of instructions represented by this table (the expanded per-`pc` length).
    #[inline]
    pub fn expanded_len(&self) -> usize {
        if self.dense {
            self.words.len()
        } else if self.words.len() >= 2 {
            self.words[self.words.len() - 2] as usize
        } else {
            0
        }
    }

    /// Returns the source offset at instruction index `pc`, or `None` if out of bounds.
    #[inline]
    pub fn get(&self, pc: usize) -> Option<&u32> {
        if self.dense {
            return self.words.get(pc);
        }
        let Ok(pc) = u32::try_from(pc) else {
            return None;
        };
        let n = self.words.len() / 2;
        let mut lo = 0usize;
        let mut hi = n;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.words[mid * 2] <= pc {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo < n {
            Some(&self.words[lo * 2 + 1])
        } else {
            None
        }
    }

    /// Iterates over the expanded per-`pc` source offsets in instruction order.
    #[inline]
    pub fn iter(&self) -> PosTableIter<'_> {
        PosTableIter {
            words: &self.words,
            dense: self.dense,
            idx: 0,
            pc: 0,
            total: self.expanded_len(),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_dense(&self) -> bool {
        self.dense
    }
}

/// Iterator over the expanded per-`pc` source offsets of a [`PosTable`].
#[derive(Clone)]
pub struct PosTableIter<'a> {
    words: &'a [u32],
    dense: bool,
    idx: usize,
    pc: u32,
    total: usize,
}

impl Iterator for PosTableIter<'_> {
    type Item = u32;

    #[inline]
    fn next(&mut self) -> Option<u32> {
        if self.dense {
            let v = *self.words.get(self.idx)?;
            self.idx += 1;
            return Some(v);
        }
        while self.idx + 1 < self.words.len() {
            let end_pc = self.words[self.idx];
            if self.pc < end_pc {
                let pos = self.words[self.idx + 1];
                self.pc += 1;
                return Some(pos);
            }
            self.idx += 2;
        }
        None
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = if self.dense {
            self.total - self.idx
        } else {
            self.total - self.pc as usize
        };
        (rem, Some(rem))
    }
}

impl ExactSizeIterator for PosTableIter<'_> {}

impl std::fmt::Debug for PosTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// Cold, immutable metadata of a compiled [`FuncProto`], shared via [`Arc`] across
/// [`CompiledModule`](crate::CompiledModule) and all VMs that load it.
#[derive(Clone, Debug, Default)]
pub struct ProtoMeta {
    /// Source offset of each instruction, for diagnostics.
    pub pos: PosTable,
    pub captures: Box<[Capture]>,
    /// How each call or `new` names its callee in errors (`o.f`, `f(...)`), by the instruction's index, ascending.
    /// A callee that cannot be named is not listed.
    pub callees: Box<[(u32, Box<str>)]>,
    /// The source offsets of the object and the key of each member instruction whose errors may point at them
    /// instead of at the member, by the instruction's index, ascending.
    pub sites: Box<[(u32, [u32; 2])]>,
    /// Where the function's source text starts and ends in the program, as `Function.prototype.toString` returns
    /// it; `None` for built-in or compiler-made code.
    pub text: Option<[u32; 2]>,
    /// Number of dense inline-cache slots referenced by property-access instructions in `code`.
    pub(crate) ic_len: u32,
    /// Function `length` property (number of formal parameters before the first default or rest).
    pub length: u32,
    /// Top-level entry prototype of a synchronous [`CompiledModule`](crate::CompiledModule).
    pub(crate) is_module_entry: bool,
    /// A class's implicit constructor, which the program didn't write: its frame never shows in a stack, as in the
    /// reference.
    pub implicit: bool,
}

impl ProtoMeta {
    pub(crate) fn empty() -> Arc<ProtoMeta> {
        static EMPTY: std::sync::OnceLock<Arc<ProtoMeta>> = std::sync::OnceLock::new();
        EMPTY.get_or_init(|| Arc::new(ProtoMeta::default())).clone()
    }
}

#[derive(Clone, Debug)]
pub struct FuncProto {
    pub(crate) ic: Ic,
    pub code: Arc<[Op]>,
    pub meta: Arc<ProtoMeta>,
    pub name: Atom,
    pub nparams: u32,
    pub nlocals: u32,
    /// Loaded module source tag (`1` = `Vm::code`, `source + 1` for a loaded module).
    pub(crate) source_tag: std::num::NonZeroU32,
    pub is_async: bool,
    pub is_generator: bool,
    pub is_arrow: bool,
    pub is_program: bool,
    /// A class constructor: `CLASS_BASE` or `CLASS_DERIVED`, else 0. Only `new` may call it.
    pub class: u8,
    /// An arrow that reads its method's home object (`super`): it takes it when it is made.
    pub home: bool,
    /// Keeps arguments beyond `nparams` for rest parameters and `arguments`.
    pub needs_extra: bool,
}

impl FuncProto {
    /// Returns this function's inline-cache slots, allocating them lazily on first access.
    #[inline(always)]
    pub(crate) fn ic_slots(&self) -> &[std::sync::atomic::AtomicU32] {
        if let Some(slots) = self.ic.get() {
            return slots;
        }
        self.ic.init(self.meta.ic_len as usize)
    }

    /// Loaded module source index (`0` = `Vm::code`, `1..` = 1-based index into `Vm::loaded_code`).
    #[inline(always)]
    pub(crate) fn source(&self) -> u32 {
        self.source_tag.get() - 1
    }
    /// The atoms the function's code names: its own name, and the keys and binding names of its instructions.
    pub fn atoms(&self) -> impl Iterator<Item = Atom> + '_ {
        std::iter::once(self.name).chain(self.code.iter().filter_map(|op| match *op {
            Op::GetLocalChk(_, a)
            | Op::GetCellChk(_, a)
            | Op::GetUpvalChk(_, a)
            | Op::ThrowConst(a)
            | Op::ThrowRef(a)
            | Op::GetProp(a, _)
            | Op::GetPropLocal(_, a)
            | Op::SetProp(a, _)
            | Op::DestructProp(a)
            | Op::GetPropW(a)
            | Op::GetMethod(a, _)
            | Op::DelProp(a)
            | Op::DefineField(a)
            | Op::DefineAccessor(a, _)
            | Op::DefineMethod(a, _)
            | Op::GetSuper(a, _)
            | Op::PutSuper(a, _)
            | Op::DefineClassField(a, _) => Some(a),
            _ => None,
        }))
    }

    /// The name of the callee of the call or `new` instruction at `at`.
    pub fn callee(&self, at: usize) -> Option<&str> {
        let i = self
            .meta
            .callees
            .binary_search_by_key(&(at as u32), |(pc, _)| *pc)
            .ok()?;
        Some(&self.meta.callees[i].1)
    }

    /// Where an error the instruction at `at` raised points, for an error that names the part `site` of its member
    /// expression; `None` when the instruction has no member site.
    pub fn site(&self, at: usize, site: Site) -> Option<u32> {
        let i = self
            .meta
            .sites
            .binary_search_by_key(&(at as u32), |(pc, _)| *pc)
            .ok()?;
        match site {
            Site::Instruction => None,
            Site::Object => Some(self.meta.sites[i].1[0]),
            Site::Key => Some(self.meta.sites[i].1[1]),
        }
    }
}

/// The part of a member expression an error points at, as the reference locates each failure at a node: a base that
/// cannot be read at the object, a namespace path's non-string key at the key, anything else at the instruction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Site {
    #[default]
    Instruction,
    Object,
    Key,
}

#[derive(Clone)]
pub struct Program {
    pub protos: Vec<Arc<FuncProto>>,
    pub consts: Vec<crate::value::Slot>,
    /// The BigInt constants, by their index in `consts`, which holds them once the program loads (`Vm::load_bigints`).
    pub bigints: Vec<(u32, num_bigint::BigInt)>,
    /// Global names referenced by `GetGlobal`, by slot.
    pub globals: Vec<Atom>,
    /// The strings of each tagged template site, for `Template`.
    pub templates: Vec<TemplateSite>,
    /// Whether it names `constructor`, through which it may reach a built-in constructor without its global (see
    /// `builtins::ensure_program`).
    pub names_constructor: bool,
}

/// A tagged template's text: each part cooked (`None` for an invalid escape) and raw, as string constants.
#[derive(Clone)]
pub struct TemplateSite {
    pub cooked: Vec<Option<crate::value::Value>>,
    pub raw: Vec<crate::value::Value>,
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    use super::{Ic, PosTable};

    #[test]
    fn lazy_ic_starts_empty_initializes_once_and_clones_empty() {
        let ic = Ic::default();
        assert!(!ic.is_init());
        assert!(ic.get().is_none());
        assert_eq!(ic.heap_bytes(), 0);

        let slots = ic.init(4);
        assert!(ic.is_init());
        assert_eq!(slots.len(), 4);
        assert_eq!(ic.heap_bytes(), 4 * size_of::<AtomicU32>());
        slots[2].store(17, Relaxed);
        assert_eq!(ic.get().expect("initialized")[2].load(Relaxed), 17);

        // Cloning a populated IC yields a fresh uninitialized IC holding zero heap bytes.
        let cloned = ic.clone();
        assert!(!cloned.is_init());
        assert!(cloned.get().is_none());
        assert_eq!(cloned.heap_bytes(), 0);
    }

    fn assert_pos_table_parity(dense: &[u32], table: &PosTable) {
        assert!(
            table.len() <= dense.len(),
            "PosTable ({} words) must never exceed dense length ({})",
            table.len(),
            dense.len()
        );
        assert_eq!(table.is_empty(), dense.is_empty());
        assert_eq!(table.expanded_len(), dense.len());
        for pc in 0..=dense.len() + 3 {
            assert_eq!(
                table.get(pc),
                dense.get(pc),
                "get({pc}) mismatch for {dense:?}"
            );
        }
        assert_eq!(table.get(usize::MAX), None);
        let iter = table.iter();
        assert_eq!(iter.len(), dense.len());
        assert_eq!(iter.collect::<Vec<_>>(), dense);
        assert_eq!(format!("{table:?}"), format!("{dense:?}"));
        assert_eq!(format!("{table:#?}"), format!("{dense:#?}"));
    }

    #[test]
    fn pos_table_empty() {
        let default = PosTable::default();
        assert_pos_table_parity(&[], &default);
        let from_empty = PosTable::from_dense(Vec::new());
        assert_pos_table_parity(&[], &from_empty);
    }

    #[test]
    fn pos_table_rle_compression_and_parity() {
        let mut dense = Vec::new();
        dense.extend(std::iter::repeat_n(10u32, 8));
        dense.extend(std::iter::repeat_n(42u32, 5));
        dense.extend(std::iter::repeat_n(100u32, 12));
        // Non-monotonic offsets (compiler saves/restores spans across expressions).
        dense.extend(std::iter::repeat_n(42u32, 4));
        dense.extend(std::iter::repeat_n(u32::MAX, 20));

        let table = PosTable::from_dense(dense.clone());
        assert!(!table.is_dense(), "5 runs over 49 ops should use RLE");
        assert_eq!(table.len(), 5 * 2);
        assert!(table.len() * 4 < dense.len());
        assert_pos_table_parity(&dense, &table);
    }

    #[test]
    fn pos_table_dense_fallback_and_boundaries() {
        // Strictly unique high-entropy sequence falls back to dense 1:1 storage.
        let unique: Vec<u32> = (0..32).collect();
        let unique_table = PosTable::from_dense(unique.clone());
        assert!(unique_table.is_dense());
        assert_eq!(unique_table.len(), unique.len());
        assert_pos_table_parity(&unique, &unique_table);

        // Exact RLE threshold boundaries: RLE only when `runs * 2 < pos.len()`.
        let cases: &[(&[u32], bool, usize)] = &[
            (&[7], true, 1),
            (&[7, 7], true, 2),
            (&[7, 7, 7], false, 2),
            (&[10, 10, 20, 20], true, 4),
            (&[10, 10, 20, 20, 20], false, 4),
            (&[1, 2, 1, 2, 1, 2], true, 6),
            (&[0, 0, 0, 1, 0, 0, 0], false, 6),
        ];
        for &(seq, expect_dense, expect_words) in cases {
            let table = PosTable::from_dense(seq.to_vec());
            assert_eq!(table.is_dense(), expect_dense, "dense flag for {seq:?}");
            assert_eq!(table.len(), expect_words, "word len for {seq:?}");
            assert_pos_table_parity(seq, &table);
        }
    }
}
