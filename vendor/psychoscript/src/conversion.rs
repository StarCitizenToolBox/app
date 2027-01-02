//! Conversions that call the program: an object's own `valueOf` or `toString`, called by an operator or a built-in.
//!
//! The reference converts in its internal bytecode (`$vmToPrimitive`, `$vmBinary`, `$vmConvert`), so those calls are
//! bytecode calls that can park, suspend and be saved. Rust does the same with a convert frame (see `native.rs`):
//!
//! - A built-in called from bytecode (`Vm::call_op`) converts with `convert_ok` set. A conversion that would call
//!   the program then does not call it: it records the request (`convert_req`) and fails with a sentinel. The call
//!   pushes a convert frame, which runs ToPrimitive as calls, then runs the built-in again from the start with the
//!   answers so far replayed in order, as the reference's `$vmConvert` reruns a built-in, until it completes.
//! - An instruction whose operand converts by calling the program pushes a convert frame for the operation, which
//!   runs the operation's slow path (`Vm::op_slow`) the same way and hands its result back as the instruction would.
//! - A native frame's step converts a value explicitly (`Frame::convert`): the primitive comes back as a call's result.
//!
//! A replay spends no fuel twice: the fuel spent until the last answer is taken is rewound to what it was when the
//! replay started (`end_replay`), so the fuel and its order are those of the conversions made inline.

use std::collections::VecDeque;

use crate::bytecode::Arith;
use crate::native::{Frame, Input, NativeOp, Step};
use crate::object::*;
use crate::ops::Hint;
use crate::value::{Id, Slot, Value};
use crate::vm::{Res, Vm};

/// What a convert frame does once a value is converted, by its sub-op.
const OP: u16 = 0;
const NATIVE: u16 = 1;
const RETURN: u16 = 2;

// The slots of a convert frame.
const VALUE: usize = 0;
const HINT: usize = 1;
/// The next of the value's two methods to try.
const STAGE: usize = 2;
/// The primitives so far, in the order they were asked for (an internal array).
const ANSWERS: usize = 3;
const PHASE: usize = 4;
/// An operation: its code, its operands, and what the code needs besides.
const CODE: usize = 5;
const A: usize = 6;
const B: usize = 7;
const C: usize = 8;
const EXTRA: usize = 9;
const EXTRA2: usize = 10;
/// A built-in: its function, receiver, whether its call was counted, whether it constructs, its arguments.
const CALLEE: usize = 5;
const THIS: usize = 6;
const COUNTED: usize = 7;
const CONSTRUCTING: usize = 8;
const ARGC: usize = 9;
/// A list of conversions (`fuel::Conversions`) being made: whether one is, its values and their hints (internal
/// arrays), whether each is made a number or a string too, the next, and those made so far.
const LISTING: usize = 11;
const LIST: usize = 12;
const HINTS: usize = 13;
const COERCE: usize = 14;
const LIST_I: usize = 15;
const LIST_OUT: usize = 16;
/// The getters read ahead for a built-in (receiver, key, value, …), the pairs still to read (receiver, key, …) and
/// the next of them (see `Request::Read`).
const READS: usize = 17;
const READ_PAIRS: usize = 18;
const READ_I: usize = 19;
const ARGS: usize = 20;
/// Extra slots used only by `OP` convert frames (disjoint from `NATIVE`-only `LIST..=READ_I`,
/// preserving `LISTING == 11` and `ARGS == 20` for `snapshot::FORMAT == 4`): fourth operand (`DOT2`)
/// and staged multi-op checkpoint state (`ADD_MUL..=DOT2`).
const D: usize = 12;
const CHAIN_STAGE: usize = 13;
const CHAIN_P1: usize = 14;
const CHAIN_P2: usize = 15;

/// Waiting for a conversion method's result; waiting for the frame a rerun built-in pushed.
const CONVERTING: usize = 0;
const WAITING: usize = 1;
/// Waiting for a getter read ahead.
const READING: usize = 2;
/// Waiting for a program getter of the value's method, `valueOf` or `toString`.
const GETTING: usize = 3;
/// Waiting for a program getter of the value's `Symbol.toPrimitive` (the hint in `STAGE`), or for its call.
const EXOTIC_GETTING: usize = 4;
const EXOTIC: usize = 5;

/// The operations an instruction converts in (`Vm::op_slow`).
pub(crate) mod code {
    pub const SUB: u8 = 0;
    pub const MUL: u8 = 1;
    pub const DIV: u8 = 2;
    pub const MOD: u8 = 3;
    pub const POW: u8 = 4;
    pub const BIT_AND: u8 = 5;
    pub const BIT_OR: u8 = 6;
    pub const BIT_XOR: u8 = 7;
    pub const SHL: u8 = 8;
    pub const SHR: u8 = 9;
    pub const USHR: u8 = 10;
    pub const ADD: u8 = 11;
    pub const LT: u8 = 12;
    pub const GT: u8 = 13;
    pub const LE: u8 = 14;
    pub const GE: u8 = 15;
    /// `Vm::arith` with the `Arith` in `extra`.
    pub const ARITH: u8 = 16;
    pub const EQ: u8 = 17;
    pub const NE: u8 = 18;
    pub const NEG: u8 = 19;
    /// `extra`: which message an opaque operand gets (0 for `++`, 1 for `--`, 2 for a unary operator).
    pub const TO_NUMBER: u8 = 20;
    pub const BIT_NOT: u8 = 21;
    pub const INC: u8 = 22;
    pub const DEC: u8 = 23;
    pub const TO_STR: u8 = 24;
    pub const GET_ELEM: u8 = 25;
    pub const SET_ELEM: u8 = 26;
    pub const DEL_ELEM: u8 = 27;
    /// Defines `b` as key `a` on the object on top of the instruction's stack.
    pub const DEFINE_ELEM: u8 = 28;
    pub const TO_KEY: u8 = 29;
    pub const IN: u8 = 30;
    /// `extra` is the `Arith`, `extra2` the jump taken when the comparison fails.
    pub const JUMP_UNLESS: u8 = 31;
    /// Adds `b` to local `extra`.
    pub const ADD_LOCAL: u8 = 32;
    /// Increments local `extra` (`extra2` 1 to decrement).
    pub const INC_LOCAL: u8 = 33;
    /// `Vm::write_key` of key `a` on base `b`.
    pub const WRITE_KEY: u8 = 34;
    /// Subtracts `b` from local `extra`.
    pub const SUB_LOCAL: u8 = 35;
    /// `GetElemLocalOff` slow path: `a[b + extra]` (`extra == 0` means `a[b]`).
    pub const GET_ELEM_OFF: u8 = 36;
    /// `SetElemLocalOff` slow path: `a[b + extra] = c` in statement position.
    pub const SET_ELEM_OFF: u8 = 37;
    /// `PrepElemLocalOff` slow path: evaluates `b + extra` (when `extra > 0`) and `write_key(a, k)`.
    pub const PREP_ELEM_OFF: u8 = 38;
    /// Direct 3-register binary arithmetic into local `extra` (`extra2` is `arith_code`).
    pub const ARITH_LOCAL: u8 = 39;
    /// Direct destination-register element load into local `extra`: `a[b]` (`extra2 == 0`) or `a[b + extra2]`.
    pub const GET_ELEM_LOCAL: u8 = 40;
    /// `a + (b * c)`
    pub const ADD_MUL: u8 = 41;
    /// `(a * b) + c`
    pub const MUL_ADD: u8 = 42;
    /// `a - (b * c)`
    pub const SUB_MUL: u8 = 43;
    /// `(a * b) - c`
    pub const MUL_SUB: u8 = 44;
    /// `(a * b) + (c * d)`
    pub const DOT2: u8 = 45;
    /// `extra` is `arith_code(Lt/Le)`, `extra2` is the loop body target taken when the comparison is truthy.
    pub const FOR_LOOP_CMP: u8 = 46;
    /// `extra` packs `idx | (lim << 8) | (is_le << 16)`, `extra2` is the loop body target.
    pub const FOR_LOOP_INC: u8 = 47;
}

pub(crate) const ARITHS: [Arith; 11] = [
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

pub(crate) fn arith_code(a: Arith) -> u32 {
    ARITHS.iter().position(|x| *x == a).unwrap_or(0) as u32
}

/// Whether frame `fi` converts what a built-in's `new` takes (`Vm::convert_native` constructing).
#[cfg(feature = "labels")]
pub(crate) fn constructing(vm: &Vm, fi: usize) -> bool {
    let f = &vm.frames[fi];
    matches!(
        f.kind,
        crate::vm::FrameKind::Native(NativeOp::Convert, NATIVE)
    ) && matches!(
        vm.frame_slot(fi, f.base + CONSTRUCTING),
        Some(Value::Bool(true))
    )
}

/// What a replay rewinds: the step budget and the meter.
pub(crate) type Meter = [i32; 4];

/// A conversion a restartable run asked for: one value, or a built-in's list of them (`fuel::Conversions`), whose
/// answer is the whole list converted.
pub(crate) enum Request {
    One(Value, Hint),
    List(Vec<Value>, Vec<Hint>, bool),
    /// Program getters a built-in met (`Vm::with_reads`), by receiver and key: read in program code, then the
    /// built-in runs again with their values, as the reference's `$vmReplay` reads a `Prefetch`.
    Read(Vec<(Value, Atom)>),
}

impl Vm {
    /// Whether converting `v` with `hint` calls the program: one of the methods ToPrimitive may call is not native,
    /// or is an array's `toString` over an element whose conversion calls it.
    pub(crate) fn converts_by_call(&mut self, v: &Value, hint: Hint) -> bool {
        self.converts_by_call_at(v, hint, 0)
    }

    fn converts_by_call_at(&mut self, v: &Value, hint: Hint, depth: u32) -> bool {
        let Value::Obj(id) = v else { return false };
        // An opaque value converts without consulting its methods (see `Vm::primitive_of`).
        if self.is_opaque_operand(v) {
            return false;
        }
        let hint = if hint == Hint::Default && crate::builtins::exotic::prefers_string(self, *id) {
            Hint::String
        } else {
            hint
        };
        // `Symbol.toPrimitive`, when the value has one, is the only method ToPrimitive calls.
        if self.has_program_getter(*id, SYM_TO_PRIMITIVE) {
            return true;
        }
        let exotic = self.get_obj(*id, SYM_TO_PRIMITIVE);
        if !matches!(exotic, Value::Undef | Value::Null | Value::Uninit) {
            return self.is_callable(&exotic)
                && !matches!(&exotic, Value::Obj(m) if matches!(self.heap[*m as usize].kind, Kind::Native { .. }));
        }
        let names = match hint {
            Hint::String => [self.names.to_string, self.names.value_of],
            _ => [self.names.value_of, self.names.to_string],
        };
        names.into_iter().any(|name| {
            // A program getter is program code, which runs where the conversion can be restarted.
            if self.has_program_getter(*id, name) {
                return true;
            }
            let f = self.get_obj(*id, name);
            if crate::builtins::array::is_builtin_to_string(self, &f) {
                // `toString` calls the receiver's `join`.
                let jk = self.atoms.intern_static("join");
                if self.has_program_getter(*id, jk) {
                    return true;
                }
                let j = self.get_obj(*id, jk);
                if !crate::builtins::array::is_builtin_join(self, &j) {
                    return self.is_callable(&j)
                        && !matches!(&j, Value::Obj(m) if matches!(self.heap[*m as usize].kind, Kind::Native { .. }));
                }
            }
            if crate::builtins::array::is_join(self, &f) {
                // `join` converts each element, as the reference's bytecode calls it: an element that calls the
                // program makes the array's conversion one that does (an array nested deeper than this is left
                // inline, as one that holds itself would recurse).
                let items = match &self.heap[*id as usize].kind {
                    Kind::Array(items) if depth < 8 => items.clone(),
                    _ => Vec::new(),
                };
                return items
                    .iter()
                    .any(|e| self.converts_by_call_at(&e.get(), Hint::String, depth + 1));
            }
            self.is_callable(&f) && !matches!(&f, Value::Obj(m) if matches!(self.heap[*m as usize].kind, Kind::Native { .. }))
        })
    }

    /// Whether an operand of an instruction converts by calling the program, for any hint.
    #[cold]
    #[inline(never)]
    pub(crate) fn operand_calls(&mut self, v: &Value) -> bool {
        matches!(v, Value::Obj(_))
            && (self.converts_by_call(v, Hint::Number) || self.converts_by_call(v, Hint::String))
    }

    /// Whether `in` converts its key `k` by calling the program: only with a data object on the right (see
    /// `Vm::has_property`).
    #[cold]
    #[inline(never)]
    pub(crate) fn in_key_calls(&mut self, o: &Value, k: &Value) -> bool {
        self.is_convertible_obj(o) && self.operand_calls(k)
    }

    /// A conversion asked for where it can be restarted: the replayed answer, or the request (an `Err` the caller
    /// passes on). `None` when the conversion is made inline.
    #[inline]
    pub(crate) fn restartable_conversion(&mut self, v: &Value, hint: Hint) -> Option<Res> {
        if !self.convert_ok || !matches!(v, Value::Obj(_)) || !self.converts_by_call(v, hint) {
            return None;
        }
        if let Some(a) = self.replay.pop_front() {
            if self.replay.is_empty() {
                self.end_replay(true);
            }
            return Some(Ok(a));
        }
        if self.convert_req.is_none() {
            self.convert_req = Some(Request::One(*v, hint));
        }
        Some(Err(Value::Undef))
    }

    /// A built-in's list of conversions made where it can be restarted, once its bookkeeping is spent: the replayed
    /// list, or the request. `None` when the list is converted inline.
    pub(crate) fn restartable_list(
        &mut self,
        hints: &[Hint],
        values: &[Value],
        coerce: bool,
    ) -> Option<Result<Vec<Value>, Value>> {
        if !self.convert_ok {
            return None;
        }
        let calls = (0..values.len())
            .any(|i| self.converts_by_call(&values[i], hints[i.min(hints.len() - 1)]));
        if !calls {
            return None;
        }
        if let Some(a) = self.replay.pop_front() {
            if self.replay.is_empty() {
                self.end_replay(true);
            }
            let list = match a.as_obj().map(|id| &self.heap[id as usize].kind) {
                Some(Kind::Array(items)) => items.iter().map(|s| s.get()).collect(),
                _ => values.to_vec(),
            };
            return Some(Ok(list));
        }
        if self.convert_req.is_none() {
            let hints = (0..values.len())
                .map(|i| hints[i.min(hints.len() - 1)])
                .collect();
            self.convert_req = Some(Request::List(values.to_vec(), hints, coerce));
        }
        Some(Err(Value::Undef))
    }

    /// Starts a replay of `answers`.
    fn start_replay(&mut self, answers: Vec<Value>) {
        self.replay = VecDeque::from(answers);
        self.replay_meter = Some(self.meter_state());
    }

    /// Ends a replay: with `rewind`, the fuel spent since it started is given back.
    pub(crate) fn end_replay(&mut self, rewind: bool) {
        self.replay.clear();
        if let Some(m) = self.replay_meter.take()
            && rewind
        {
            self.set_meter_state(m);
        }
    }

    /// Pushes a convert frame for the instruction operation `code` on `a`, `b` and `c`.
    #[cold]
    #[inline(never)]
    pub(crate) fn convert_op(
        &mut self,
        code: u8,
        a: Value,
        b: Value,
        c: Value,
        extra: u32,
        extra2: u32,
    ) -> Res {
        self.convert_op4(code, a, b, c, Value::Undef, extra, extra2)
    }

    /// Pushes a convert frame for the instruction operation `code` on up to four operands `a..d`.
    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn convert_op4(
        &mut self,
        code: u8,
        a: Value,
        b: Value,
        c: Value,
        d: Value,
        extra: u32,
        extra2: u32,
    ) -> Res {
        let mut slots = [Value::Undef; ARGS];
        slots[STAGE] = Value::Num(0.0);
        slots[PHASE] = Value::Num(CONVERTING as f64);
        slots[CODE] = Value::Num(code as f64);
        slots[A] = a;
        slots[B] = b;
        slots[C] = c;
        slots[EXTRA] = Value::Num(extra as f64);
        slots[EXTRA2] = Value::Num(extra2 as f64);
        slots[LISTING] = Value::Bool(false);
        slots[D] = d;
        slots[CHAIN_STAGE] = Value::Num(0.0);
        let r = self.enter_native_with(NativeOp::Convert, OP, Value::Undef, Value::Undef, &slots);
        self.entered = false;
        r
    }

    /// Pushes a convert frame that invokes program getter `g` on `receiver` and stores its result
    /// directly into caller local `dst` (for `Op::GetElemLocalTo`).
    #[cold]
    #[inline(never)]
    pub(crate) fn convert_getter_local(&mut self, g: Value, receiver: Value, dst: u8) -> Res {
        let mut slots = [Value::Undef; ARGS];
        slots[STAGE] = Value::Num(0.0);
        slots[PHASE] = Value::Num(WAITING as f64);
        slots[CODE] = Value::Num(code::GET_ELEM_LOCAL as f64);
        slots[A] = receiver;
        slots[B] = g;
        slots[EXTRA] = Value::Num(dst as f64);
        slots[LISTING] = Value::Bool(false);
        let r = self.enter_native_with(NativeOp::Convert, OP, Value::Undef, Value::Undef, &slots);
        self.entered = false;
        r
    }

    /// After a built-in asked for a conversion: pushes the convert frame that converts, then reruns it.
    #[cold]
    #[inline(never)]
    pub(crate) fn convert_native(
        &mut self,
        callee: Id,
        this: Value,
        args: &[Value],
        counted: bool,
        constructing: bool,
    ) -> Res {
        if self.convert_req.is_none() {
            return Ok(Value::Undef);
        }
        self.end_replay(false);
        self.entered = false;
        let mut slots = vec![Value::Undef; ARGS];
        slots[STAGE] = Value::Num(0.0);
        slots[PHASE] = Value::Num(CONVERTING as f64);
        slots[CALLEE] = Value::Obj(callee);
        slots[THIS] = this;
        slots[COUNTED] = Value::Bool(counted);
        slots[CONSTRUCTING] = Value::Bool(constructing);
        slots[ARGC] = Value::Num(args.len() as f64);
        slots[LISTING] = Value::Bool(false);
        slots.extend_from_slice(args);
        let r = self.enter_native_with(NativeOp::Convert, NATIVE, Value::Obj(callee), this, &slots);
        self.entered = false;
        // The frame starts with the request, as a rerun's next request (see `convert_next`).
        // The frame ends the call as `call_op` would have ended it.
        if r.is_ok()
            && let Some(f) = self.frames.last_mut()
        {
            f.argc = counted as u32;
        }
        r
    }

    /// An instruction's slow path on two operands, out of line: its result, or `None` once it pushed a convert frame
    /// because an operand converts by calling the program.
    #[inline(never)]
    pub(crate) fn slow_op(
        &mut self,
        code: u8,
        a: Value,
        b: Value,
        extra: u32,
        extra2: u32,
    ) -> Result<Option<Value>, Value> {
        if self.operand_calls(&a) || self.operand_calls(&b) {
            self.convert_op(code, a, b, Value::Undef, extra, extra2)?;
            return Ok(None);
        }
        self.op_slow(code, a, b, Value::Undef, Value::Undef, extra, extra2)
            .map(Some)
    }

    /// The slow path of the instruction operation `code`, after its operands were popped: what the instruction
    /// pushes. A local or a jump it writes itself is written by the convert frame (`finish_op`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn op_slow(
        &mut self,
        code: u8,
        a: Value,
        b: Value,
        c: Value,
        d: Value,
        extra: u32,
        extra2: u32,
    ) -> Res {
        use code::*;
        // A labeled operand: the operation on the values, labeled (`label_vm.rs`). Member accesses take their labeled
        // base or key themselves.
        if_labels! {
            if (a.is_lbl() || b.is_lbl() || c.is_lbl() || d.is_lbl())
                && !matches!(
                    code,
                    GET_ELEM
                        | SET_ELEM
                        | DEL_ELEM
                        | DEFINE_ELEM
                        | TO_KEY
                        | WRITE_KEY
                        | GET_ELEM_OFF
                        | SET_ELEM_OFF
                        | PREP_ELEM_OFF
                        | GET_ELEM_LOCAL
                )
            {
                return self.labeled_op(code, a, b, c, d, extra, extra2);
            }
        }
        Ok(match code {
            SUB..=USHR => {
                self.data_operands(&a, &b)?;
                let pa = self.op_primitive(&a, &b, Hint::Number)?;
                let pb = self.op_primitive(&b, &a, Hint::Number)?;
                if matches!(pa, Value::Big(_)) || matches!(pb, Value::Big(_)) {
                    return self.big_binary(code, &pa, &pb);
                }
                let (x, y) = (self.operand_number(&pa)?, self.operand_number(&pb)?);
                Value::Num(match code {
                    SUB => x - y,
                    MUL => x * y,
                    DIV => x / y,
                    MOD => crate::vm::js_rem(x, y),
                    POW => crate::vm::js_pow(x, y),
                    BIT_AND => (to_i32(x) & to_i32(y)) as f64,
                    BIT_OR => (to_i32(x) | to_i32(y)) as f64,
                    BIT_XOR => (to_i32(x) ^ to_i32(y)) as f64,
                    SHL => to_i32(x).wrapping_shl(to_u32(y) & 31) as f64,
                    SHR => (to_i32(x) >> (to_u32(y) & 31)) as f64,
                    _ => (to_u32(x) >> (to_u32(y) & 31)) as f64,
                })
            }
            SUB_LOCAL => {
                self.data_operands(&a, &b)?;
                let pa = self.op_primitive(&a, &b, Hint::Number)?;
                let pb = self.op_primitive(&b, &a, Hint::Number)?;
                if matches!(pa, Value::Big(_)) || matches!(pb, Value::Big(_)) {
                    return self.big_binary(SUB, &pa, &pb);
                }
                let (x, y) = (self.operand_number(&pa)?, self.operand_number(&pb)?);
                Value::Num(x - y)
            }
            ADD | ADD_LOCAL => self.add(a, b)?,
            LT..=GE => {
                self.data_operands(&a, &b)?;
                let (swap, neg) = match code {
                    LT => (false, false),
                    GT => (true, false),
                    LE => (true, true),
                    _ => (false, true),
                };
                let (l, r) = if swap { (b, a) } else { (a, b) };
                Value::Bool(match self.less_than(&l, &r, !swap)? {
                    Some(v) => v != neg,
                    None => false,
                })
            }
            ARITH | JUMP_UNLESS => self.arith(ARITHS[extra as usize % ARITHS.len()], a, b)?,
            ARITH_LOCAL => self.arith(ARITHS[extra2 as usize % ARITHS.len()], a, b)?,
            FOR_LOOP_CMP => self
                .arith(ARITHS[extra as usize % ARITHS.len()], a, b)
                .map_err(|e| self.at_site(e, crate::bytecode::Site::Key))?,
            EQ | NE => {
                self.loose_eq_operands(&a, &b)?;
                Value::Bool(self.loose_eq(&a, &b)? == (code == EQ))
            }
            NEG => {
                self.data_operand(&a, "Unary operators require data values.")?;
                let p = self.primitive_of(&a, Hint::Number)?;
                if let Value::Big(id) = p {
                    return self.big_unary(NEG, id);
                }
                Value::Num(-self.number_of(&p)?)
            }
            TO_NUMBER => {
                if self.is_opaque_operand(&a) {
                    let msg = match extra {
                        0 => "'++' requires a data value.",
                        1 => "'--' requires a data value.",
                        _ => "Unary operators require data values.",
                    };
                    return Err(self.invalid_data(msg));
                }
                // ToNumeric keeps a BigInt; unary plus is ToNumber, which refuses one.
                let p = self.primitive_of(&a, Hint::Number)?;
                if let (Value::Big(_), 0 | 1) = (p, extra) {
                    return Ok(p);
                }
                Value::Num(self.number_of(&p)?)
            }
            BIT_NOT => {
                self.data_operand(&a, "Unary operators require data values.")?;
                let p = self.primitive_of(&a, Hint::Number)?;
                if let Value::Big(id) = p {
                    return self.big_unary(BIT_NOT, id);
                }
                Value::Num(!to_i32(self.number_of(&p)?) as f64)
            }
            INC | DEC => {
                let msg = if code == INC {
                    "'++' requires a data value."
                } else {
                    "'--' requires a data value."
                };
                self.data_operand(&a, msg)?;
                let p = self.primitive_of(&a, Hint::Number)?;
                if let Value::Big(id) = p {
                    return self.big_unary(code, id);
                }
                let x = self.number_of(&p)?;
                Value::Num(if code == INC { x + 1.0 } else { x - 1.0 })
            }
            INC_LOCAL => {
                self.data_operand(
                    &a,
                    if extra2 == 0 {
                        "'++' requires a data value."
                    } else {
                        "'--' requires a data value."
                    },
                )?;
                let p = self.primitive_of(&a, Hint::Number)?;
                if let Value::Big(id) = p {
                    return self.big_unary(if extra2 == 0 { INC } else { DEC }, id);
                }
                let x = self.number_of(&p)?;
                Value::Num(if extra2 == 0 { x + 1.0 } else { x - 1.0 })
            }
            FOR_LOOP_INC => {
                self.data_operand(&a, "'++' requires a data value.")?;
                let p = self.primitive_of(&a, Hint::Number)?;
                if let Value::Big(id) = p {
                    return self.big_unary(INC, id);
                }
                let x = self.number_of(&p)?;
                Value::Num(x + 1.0)
            }
            TO_STR => Value::Str(self.string_of(&a)?),
            // A program getter or setter the access meets is handed back for the convert frame to call (`run_op`).
            // A nullish base fails before its key converts.
            GET_ELEM if a.is_nullish() => self.get_elem(&a, &b)?,
            SET_ELEM if a.is_nullish() => {
                self.set_elem(&a, &b, c)?;
                c
            }
            GET_ELEM => {
                let k = self.key_of(&b)?;
                self.op_access = true;
                let v = self.get_computed(&a, k, true);
                self.op_access = false;
                v?
            }
            GET_ELEM_LOCAL => {
                let k = if extra2 == 0 {
                    b
                } else {
                    self.add(b, Value::Num(extra2 as f64))
                        .map_err(|e| self.at_site(e, crate::bytecode::Site::Key))?
                };
                self.op_access = true;
                let v = self.get_elem(&a, &k);
                self.op_access = false;
                v?
            }
            SET_ELEM => {
                let k = self.key_of(&b)?;
                self.check_assignment_at(&a, k, &c)?;
                self.op_access = true;
                let r = self.set_computed(&a, k, c, true);
                self.op_access = false;
                r?;
                c
            }
            GET_ELEM_OFF => {
                let k = if extra == 0 {
                    b
                } else {
                    self.add(b, Value::Num(extra as f64))
                        .map_err(|e| self.at_site(e, crate::bytecode::Site::Key))?
                };
                self.op_access = true;
                let v = self.get_elem(&a, &k);
                self.op_access = false;
                v?
            }
            SET_ELEM_OFF => {
                let k = if extra == 0 {
                    b
                } else {
                    self.add(b, Value::Num(extra as f64))?
                };
                let k = self.write_key(&a, &k)?;
                // `write_key` checks primitive writability via `set` with `op_access = false`, which
                // records `reads.fault` when a primitive prototype setter exists; clear it before
                // running the actual setter below so `native_op` does not reject the write.
                self.reads.fault = None;
                let key = self.key_of(&k)?;
                self.check_assignment_at(&a, key, &c)?;
                self.op_access = true;
                let r = self.set_computed(&a, key, c, true);
                self.op_access = false;
                r?;
                c
            }
            PREP_ELEM_OFF => {
                let k = if extra == 0 {
                    b
                } else {
                    self.add(b, Value::Num(extra as f64))?
                };
                let key = self.write_key(&a, &k)?;
                self.reads.fault = None;
                key
            }
            DEL_ELEM => {
                let k = self.key_of(&b)?;
                Value::Bool(self.delete_computed(&a, k, true)?)
            }
            DEFINE_ELEM => {
                let k = self.key_of(&a)?;
                Value::Num(k as f64)
            }
            WRITE_KEY => self.write_key(&b, &a)?,
            TO_KEY => {
                let k = self.key_of(&a)?;
                if k <= SYM_LAST {
                    Value::Sym(k)
                } else {
                    self.atom_val(k)
                }
            }
            IN => Value::Bool(self.has_property(&a, &b)?),
            ADD_MUL => {
                let prod = self
                    .op_slow(MUL, b, c, Value::Undef, Value::Undef, 0, 0)
                    .map_err(|e| self.at_site(e, crate::bytecode::Site::Object))?;
                self.add(a, prod)?
            }
            MUL_ADD => {
                let prod = self
                    .op_slow(MUL, a, b, Value::Undef, Value::Undef, 0, 0)
                    .map_err(|e| self.at_site(e, crate::bytecode::Site::Object))?;
                self.add(prod, c)?
            }
            SUB_MUL => {
                let prod = self
                    .op_slow(MUL, b, c, Value::Undef, Value::Undef, 0, 0)
                    .map_err(|e| self.at_site(e, crate::bytecode::Site::Object))?;
                self.op_slow(SUB, a, prod, Value::Undef, Value::Undef, 0, 0)?
            }
            MUL_SUB => {
                let prod = self
                    .op_slow(MUL, a, b, Value::Undef, Value::Undef, 0, 0)
                    .map_err(|e| self.at_site(e, crate::bytecode::Site::Object))?;
                self.op_slow(SUB, prod, c, Value::Undef, Value::Undef, 0, 0)?
            }
            DOT2 => {
                let p1 = self
                    .op_slow(MUL, a, b, Value::Undef, Value::Undef, 0, 0)
                    .map_err(|e| self.at_site(e, crate::bytecode::Site::Object))?;
                let p2 = self
                    .op_slow(MUL, c, d, Value::Undef, Value::Undef, 0, 0)
                    .map_err(|e| self.at_site(e, crate::bytecode::Site::Key))?;
                self.add(p1, p2)?
            }
            _ => Value::Undef,
        })
    }
}

fn to_i32(x: f64) -> i32 {
    crate::value::to_int32(x)
}

fn to_u32(x: f64) -> u32 {
    crate::value::to_uint32(x)
}

fn hint_code(h: Hint) -> f64 {
    match h {
        Hint::Number => 0.0,
        Hint::String => 1.0,
        Hint::Default => 2.0,
    }
}

fn hint_of(v: usize) -> Hint {
    match v {
        0 => Hint::Number,
        1 => Hint::String,
        _ => Hint::Default,
    }
}

impl Frame {
    /// Converts `v` with `hint` for a native frame's step: the primitive comes back as `Input::Returned`. `v` must be
    /// an object.
    pub fn convert(self, vm: &mut Vm, v: Value, hint: Hint) -> Result<Step, Value> {
        let slots = [
            v,
            Value::Num(hint_code(hint)),
            Value::Num(0.0),
            Value::Undef,
            Value::Num(CONVERTING as f64),
        ];
        vm.enter_native_with(
            NativeOp::Convert,
            RETURN,
            Value::Undef,
            Value::Undef,
            &slots,
        )?;
        vm.entered = false;
        Ok(Step::Pushed)
    }
}

/// Tags an error raised during a staged multi-operator `OP` convert frame (`ADD_MUL..=DOT2`,
/// `FOR_LOOP_INC`, `FOR_LOOP_CMP`) with the active sub-operation's source site, covering both
/// direct `step` failures and synchronous `Step::Call` failures in `Vm::native_op`.
pub(crate) fn tag_op_error(vm: &mut Vm, sub: u16, base: usize, e: Value) -> Value {
    if sub == OP && base + CHAIN_STAGE < vm.stack.len() {
        let code = vm.stack[base + CODE].f() as u8;
        if is_chain_code(code) {
            let stage = vm.stack[base + CHAIN_STAGE].f() as usize;
            return vm.at_site(e, chain_stage_site(code, stage));
        }
        if code == code::FOR_LOOP_INC {
            return vm.at_site(e, crate::bytecode::Site::Instruction);
        }
        if code == code::FOR_LOOP_CMP {
            return vm.at_site(e, crate::bytecode::Site::Key);
        }
    }
    e
}

/// The step of a convert frame.
pub(crate) fn step(vm: &mut Vm, sub: u16, fr: Frame, input: Input) -> Result<Step, Value> {
    step_inner(vm, sub, fr, input).map_err(|e| tag_op_error(vm, sub, fr.base(), e))
}

fn step_inner(vm: &mut Vm, sub: u16, fr: Frame, input: Input) -> Result<Step, Value> {
    match input {
        Input::Start => match sub {
            OP => run_op(vm, fr),
            NATIVE => convert_next(vm, fr),
            _ => begin(vm, fr),
        },
        Input::Returned(r) if fr.index(vm, PHASE) == WAITING => {
            if sub == OP {
                let c = fr.index(vm, CODE) as u8;
                if c == code::GET_ELEM_LOCAL {
                    let caller = vm.frames.len().saturating_sub(2);
                    if let Some(s) = vm.frames[caller]
                        .base
                        .checked_add(fr.index(vm, EXTRA))
                        .and_then(|at| vm.stack.get_mut(at))
                    {
                        *s = r;
                    }
                    return Ok(Step::DoneEmpty);
                }
                if c == code::SET_ELEM_OFF {
                    return Ok(Step::DoneEmpty);
                }
            }
            Ok(Step::Done(r.get()))
        }
        Input::Returned(r) if fr.index(vm, PHASE) == GETTING => {
            fr.set_index(vm, PHASE, CONVERTING);
            let f = r.get();
            if vm.is_callable(&f) {
                let v = fr.get(vm, VALUE);
                return fr.call_slots(vm, Slot::pack(f), Slot::pack(v), []);
            }
            next_method(vm, fr)
        }
        Input::Returned(r) if fr.index(vm, PHASE) == EXOTIC_GETTING => {
            let hint = hint_of(fr.index(vm, STAGE));
            call_exotic(vm, fr, r.get(), hint)
        }
        Input::Returned(r) if fr.index(vm, PHASE) == EXOTIC => {
            fr.set_index(vm, PHASE, CONVERTING);
            let r = r.get();
            if matches!(r, Value::Obj(_)) {
                return Err(unconvertible(vm));
            }
            if sub != RETURN && matches!(fr.get(vm, LISTING), Value::Bool(true)) {
                return listed(vm, fr, r);
            }
            answered(vm, sub, fr, r)
        }
        Input::Returned(r) if fr.index(vm, PHASE) == READING => {
            fr.set_index(vm, PHASE, CONVERTING);
            read_one(vm, fr, r.get());
            next_read(vm, fr)
        }
        Input::Returned(r) => {
            let r = r.get();
            if matches!(r, Value::Obj(_)) {
                return next_method(vm, fr);
            }
            if sub != RETURN && matches!(fr.get(vm, LISTING), Value::Bool(true)) {
                return listed(vm, fr, r);
            }
            answered(vm, sub, fr, r)
        }
        Input::Threw(e) => Err(e),
        Input::Finished(_) => Ok(Step::Done(Value::Undef)),
    }
}

/// ToPrimitive of the frame's value, as `Vm::primitive_of` makes it: its fuel, then its first method.
fn begin(vm: &mut Vm, fr: Frame) -> Result<Step, Value> {
    vm.fuel(1);
    let hint = hint_of(fr.index(vm, HINT));
    if let Value::Obj(id) = fr.get(vm, VALUE)
        && hint_of(fr.index(vm, HINT)) == Hint::Default
        && crate::builtins::exotic::prefers_string(vm, id)
    {
        fr.set_index(vm, HINT, 1);
    }
    fr.set_index(vm, STAGE, 0);
    fr.set_index(vm, PHASE, CONVERTING);
    exotic(vm, fr, hint)
}

/// The value's `Symbol.toPrimitive`, which ToPrimitive calls with the hint before `valueOf` and `toString`.
fn exotic(vm: &mut Vm, fr: Frame, hint: Hint) -> Result<Step, Value> {
    let v = fr.get(vm, VALUE);
    let Value::Obj(id) = v else {
        return next_method(vm, fr);
    };
    vm.op_access = true;
    let f = vm.get_obj(id, SYM_TO_PRIMITIVE);
    vm.op_access = false;
    if let Some(g) = vm.getter_hit.take() {
        fr.set(vm, STAGE, Value::Num(hint_code(hint)));
        fr.set_index(vm, PHASE, EXOTIC_GETTING);
        return fr.call_slots(vm, Slot::pack(g), Slot::pack(v), []);
    }
    call_exotic(vm, fr, f, hint)
}

/// Calls a `Symbol.toPrimitive` method read, or goes on to `valueOf` and `toString` without one.
fn call_exotic(vm: &mut Vm, fr: Frame, f: Value, hint: Hint) -> Result<Step, Value> {
    fr.set_index(vm, STAGE, 0);
    fr.set_index(vm, PHASE, CONVERTING);
    if matches!(f, Value::Undef | Value::Null | Value::Uninit) {
        return next_method(vm, fr);
    }
    if !vm.is_callable(&f) {
        return Err(vm.type_error("Symbol.toPrimitive must be a function."));
    }
    fr.set_index(vm, PHASE, EXOTIC);
    let (v, h) = (fr.get(vm, VALUE), vm.static_str(hint.name()));
    fr.call_slots(vm, Slot::pack(f), Slot::pack(v), [Slot::pack(h)])
}

/// Calls the next of the value's methods that is callable, as bytecode calls it; none left fails.
fn next_method(vm: &mut Vm, fr: Frame) -> Result<Step, Value> {
    let v = fr.get(vm, VALUE);
    let Value::Obj(id) = v else {
        return Err(unconvertible(vm));
    };
    let names = match hint_of(fr.index(vm, HINT)) {
        Hint::String => [vm.names.to_string, vm.names.value_of],
        _ => [vm.names.value_of, vm.names.to_string],
    };
    let mut stage = fr.index(vm, STAGE);
    while stage < 2 {
        vm.op_access = true;
        let f = vm.get_obj(id, names[stage]);
        vm.op_access = false;
        stage += 1;
        if let Some(g) = vm.getter_hit.take() {
            // `v[name]` in the reference's `$vmToPrimitive`: the getter runs, then its value is called if callable.
            fr.set_index(vm, STAGE, stage);
            fr.set_index(vm, PHASE, GETTING);
            return fr.call_slots(vm, Slot::pack(g), Slot::pack(v), []);
        }
        if vm.is_callable(&f) {
            fr.set_index(vm, STAGE, stage);
            return fr.call_slots(vm, Slot::pack(f), Slot::pack(v), []);
        }
    }
    Err(unconvertible(vm))
}

/// A value with no method that converts it. The only member instructions that convert are those whose key does, so
/// at one the failure points at the key, as the reference's key conversion does.
fn unconvertible(vm: &mut Vm) -> Value {
    let e = vm.type_error("Cannot convert object to primitive value.");
    vm.at_site(e, crate::bytecode::Site::Key)
}

/// A value converted to `r`: kept with the answers, then the operation or built-in runs again.
fn answered(vm: &mut Vm, sub: u16, fr: Frame, r: Value) -> Result<Step, Value> {
    if sub == RETURN {
        return Ok(Step::Done(r));
    }
    let answers = match fr.get(vm, ANSWERS) {
        Value::Obj(a) => a,
        _ => {
            let a = vm.new_array(Vec::new());
            fr.set(vm, ANSWERS, a);
            a.as_obj().unwrap_or(0)
        }
    };
    if let Kind::Array(items) = &mut vm.heap[answers as usize].kind {
        items.push(Slot::pack(r));
    }
    if sub == OP {
        return run_op(vm, fr);
    }
    rerun_native(vm, fr)
}

fn answers_of(vm: &Vm, fr: Frame) -> Vec<Value> {
    match fr
        .get(vm, ANSWERS)
        .as_obj()
        .map(|a| &vm.heap[a as usize].kind)
    {
        Some(Kind::Array(items)) => items.iter().map(|s| s.get()).collect(),
        _ => Vec::new(),
    }
}

/// After a run that asked for another conversion: converts that value, or that list, next.
fn convert_next(vm: &mut Vm, fr: Frame) -> Result<Step, Value> {
    let Some(req) = vm.convert_req.take() else {
        return Ok(Step::Done(Value::Undef));
    };
    vm.end_replay(false);
    match req {
        Request::One(v, hint) => {
            fr.set(vm, LISTING, Value::Bool(false));
            fr.set(vm, VALUE, v);
            fr.set_index(vm, HINT, hint_code(hint) as usize);
            begin(vm, fr)
        }
        Request::Read(pairs) => {
            let flat: Vec<Value> = pairs
                .iter()
                .flat_map(|(r, k)| [*r, key_value(vm, *k)])
                .collect();
            let list = vm.new_array(flat);
            fr.set(vm, READ_PAIRS, list);
            fr.set_index(vm, READ_I, 0);
            next_read(vm, fr)
        }
        Request::List(values, hints, coerce) => {
            let list = vm.new_array(values);
            let hints = vm.new_array(
                hints
                    .into_iter()
                    .map(|h| Value::Num(hint_code(h)))
                    .collect(),
            );
            let out = vm.new_array(Vec::new());
            fr.set(vm, LISTING, Value::Bool(true));
            fr.set(vm, LIST, list);
            fr.set(vm, HINTS, hints);
            fr.set(vm, COERCE, Value::Bool(coerce));
            fr.set_index(vm, LIST_I, 0);
            fr.set(vm, LIST_OUT, out);
            next_listed(vm, fr)
        }
    }
}

/// A key as a value, for the frame's slots.
pub(crate) fn key_value(vm: &Vm, k: Atom) -> Value {
    if k <= SYM_LAST {
        Value::Sym(k)
    } else {
        vm.atom_val(k)
    }
}

/// The pair at `READ_I`: its receiver and key.
fn read_pair(vm: &mut Vm, fr: Frame) -> Option<(Value, Atom)> {
    let i = fr.index(vm, READ_I);
    let list = fr.get(vm, READ_PAIRS).as_obj()?;
    let (r, k) = match &vm.heap[list as usize].kind {
        Kind::Array(items) => (items.get(2 * i)?.get(), items.get(2 * i + 1)?.get()),
        _ => return None,
    };
    let key = match k {
        Value::Sym(s) => s,
        k => vm.key_of(&k).ok()?,
    };
    Some((r, key))
}

/// The pair at `READ_I` read as `v`: kept with the reads, then the next.
fn read_one(vm: &mut Vm, fr: Frame, v: Value) {
    let Some((r, k)) = read_pair(vm, fr) else {
        return;
    };
    let kv = key_value(vm, k);
    let reads = match fr.get(vm, READS) {
        Value::Obj(a) => a,
        _ => {
            let a = vm.new_array(Vec::new());
            fr.set(vm, READS, a);
            a.as_obj().unwrap_or(0)
        }
    };
    if let Kind::Array(items) = &mut vm.heap[reads as usize].kind {
        items.extend([Slot::pack(r), Slot::pack(kv), Slot::pack(v)]);
    }
    let i = fr.index(vm, READ_I);
    fr.set_index(vm, READ_I, i + 1);
}

/// Reads the getters still to read, as the reference's `receiver[key]` reads each, then runs the built-in again.
fn next_read(vm: &mut Vm, fr: Frame) -> Result<Step, Value> {
    while let Some((r, k)) = read_pair(vm, fr) {
        vm.op_access = true;
        let got = vm.get(&r, k);
        vm.op_access = false;
        let v = got?;
        if let Some(g) = vm.getter_hit.take() {
            fr.set_index(vm, PHASE, READING);
            return fr.call_slots(vm, Slot::pack(g), Slot::pack(r), []);
        }
        read_one(vm, fr, v);
    }
    rerun_native(vm, fr)
}

/// The getters read ahead so far, as the table a built-in reads them from.
fn reads_of(vm: &Vm, fr: Frame) -> Vec<(Value, Atom, Value)> {
    let items = match fr
        .get(vm, READS)
        .as_obj()
        .map(|a| &vm.heap[a as usize].kind)
    {
        Some(Kind::Array(items)) => items.clone(),
        _ => return Vec::new(),
    };
    items
        .chunks(3)
        .filter_map(|c| match c {
            [r, k, v] => match k.get() {
                Value::Sym(s) => Some((r.get(), s, v.get())),
                Value::Str(s) => Some((r.get(), vm.atoms.lookup(vm.text(s))?, v.get())),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// The next value of a list of conversions, as `fuel::Conversions::convert` converts it: ToPrimitive, made a number
/// or a string with `coerce`, then a back-edge. A primitive is not called for.
fn next_listed(vm: &mut Vm, fr: Frame) -> Result<Step, Value> {
    loop {
        let i = fr.index(vm, LIST_I);
        let list = fr.get(vm, LIST).as_obj().unwrap_or(0);
        let item = match &vm.heap[list as usize].kind {
            Kind::Array(items) => items.get(i).map(|s| s.get()),
            _ => None,
        };
        let Some(v) = item else {
            let out = fr.get(vm, LIST_OUT);
            return answered(vm, NATIVE, fr, out);
        };
        let hints = fr.get(vm, HINTS).as_obj().unwrap_or(0);
        let hint = match &vm.heap[hints as usize].kind {
            Kind::Array(h) => h.get(i).map_or(0, |x| x.as_num() as usize),
            _ => 0,
        };
        if vm.is_opaque_operand(&v) {
            // ToPrimitive keeps an opaque value, for its call's fuel (see `Vm::primitive_of`).
            vm.fuel(1);
        } else if vm.is_convertible_obj(&v) {
            fr.set(vm, VALUE, v);
            fr.set_index(vm, HINT, hint);
            return begin(vm, fr);
        }
        push_listed(vm, fr, v, hint)?;
    }
}

/// A list's value converted to the primitive `p`: coerced, kept, then a back-edge.
fn push_listed(vm: &mut Vm, fr: Frame, p: Value, hint: usize) -> Result<(), Value> {
    let p = match fr.get(vm, COERCE) {
        Value::Bool(true) => match hint_of(hint) {
            Hint::String => Value::Str(vm.string_of(&p)?),
            _ => Value::Num(vm.number_of(&p)?),
        },
        _ => p,
    };
    if let Some(Kind::Array(out)) = fr
        .get(vm, LIST_OUT)
        .as_obj()
        .map(|o| &mut vm.heap[o as usize].kind)
    {
        out.push(Slot::pack(p));
    }
    crate::builtins::fuel::step(vm);
    let i = fr.index(vm, LIST_I);
    fr.set_index(vm, LIST_I, i + 1);
    Ok(())
}

/// A list's object value converted to `r`: the rest of the list next.
fn listed(vm: &mut Vm, fr: Frame, r: Value) -> Result<Step, Value> {
    let hint = fr.index(vm, HINT);
    push_listed(vm, fr, r, hint)?;
    next_listed(vm, fr)
}

fn is_chain_code(code: u8) -> bool {
    matches!(
        code,
        code::ADD_MUL | code::MUL_ADD | code::SUB_MUL | code::MUL_SUB | code::DOT2
    )
}

fn chain_stage_site(code: u8, stage: usize) -> crate::bytecode::Site {
    use crate::bytecode::Site;
    match (code, stage) {
        (code::ADD_MUL | code::MUL_ADD | code::SUB_MUL | code::MUL_SUB, 0) => Site::Object,
        (code::DOT2, 0) => Site::Object,
        (code::DOT2, 1) => Site::Key,
        _ => Site::Instruction,
    }
}

/// Runs a staged multi-operator instruction (`ADD_MUL..=DOT2`) one sub-operation at a time,
/// checkpointing each completed multiplication into `CHAIN_P1`/`CHAIN_P2` and clearing `ANSWERS`
/// so a later `valueOf()` replay never re-executes an earlier completed multiplication.
fn run_chain_op(vm: &mut Vm, fr: Frame, code: u8) -> Result<Step, Value> {
    let (a, b, c, d) = (fr.get(vm, A), fr.get(vm, B), fr.get(vm, C), fr.get(vm, D));
    loop {
        let stage = fr.index(vm, CHAIN_STAGE);
        let answers = answers_of(vm, fr);
        if !answers.is_empty() {
            vm.start_replay(answers);
        }
        vm.convert_ok = true;
        let r = match (code, stage) {
            (code::ADD_MUL | code::SUB_MUL, 0) => {
                vm.op_slow(code::MUL, b, c, Value::Undef, Value::Undef, 0, 0)
            }
            (code::MUL_ADD | code::MUL_SUB | code::DOT2, 0) => {
                vm.op_slow(code::MUL, a, b, Value::Undef, Value::Undef, 0, 0)
            }
            (code::ADD_MUL, 1) => vm.add(a, fr.get(vm, CHAIN_P1)),
            (code::MUL_ADD, 1) => vm.add(fr.get(vm, CHAIN_P1), c),
            (code::SUB_MUL, 1) => {
                let p1 = fr.get(vm, CHAIN_P1);
                vm.op_slow(code::SUB, a, p1, Value::Undef, Value::Undef, 0, 0)
            }
            (code::MUL_SUB, 1) => {
                let p1 = fr.get(vm, CHAIN_P1);
                vm.op_slow(code::SUB, p1, c, Value::Undef, Value::Undef, 0, 0)
            }
            (code::DOT2, 1) => vm.op_slow(code::MUL, c, d, Value::Undef, Value::Undef, 0, 0),
            (code::DOT2, _) => vm.add(fr.get(vm, CHAIN_P1), fr.get(vm, CHAIN_P2)),
            _ => Ok(Value::Undef),
        };
        vm.convert_ok = false;
        if vm.convert_req.is_some() {
            vm.getter_hit = None;
            vm.setter_hit = None;
            return convert_next(vm, fr);
        }
        vm.end_replay(false);
        let v = r?;
        match (code, stage) {
            (code::ADD_MUL | code::MUL_ADD | code::SUB_MUL | code::MUL_SUB | code::DOT2, 0) => {
                fr.set(vm, CHAIN_P1, v);
                fr.set(vm, ANSWERS, Value::Undef);
                fr.set_index(vm, CHAIN_STAGE, 1);
            }
            (code::DOT2, 1) => {
                fr.set(vm, CHAIN_P2, v);
                fr.set(vm, ANSWERS, Value::Undef);
                fr.set_index(vm, CHAIN_STAGE, 2);
            }
            _ => return Ok(Step::Done(v)),
        }
    }
}

/// Runs the operation with the answers so far.
fn run_op(vm: &mut Vm, fr: Frame) -> Result<Step, Value> {
    let code = fr.index(vm, CODE) as u8;
    if fr.index(vm, PHASE) == WAITING && code == code::GET_ELEM_LOCAL {
        let (a, g) = (fr.get(vm, A), fr.get(vm, B));
        return fr.call_slots(vm, Slot::pack(g), Slot::pack(a), []);
    }
    if is_chain_code(code) {
        return run_chain_op(vm, fr, code);
    }
    let answers = answers_of(vm, fr);
    if !answers.is_empty() {
        vm.start_replay(answers);
    }
    let (a, b, c, d) = (fr.get(vm, A), fr.get(vm, B), fr.get(vm, C), fr.get(vm, D));
    let (extra, extra2) = (fr.index(vm, EXTRA) as u32, fr.index(vm, EXTRA2) as u32);
    vm.convert_ok = true;
    let r = vm.op_slow(code, a, b, c, d, extra, extra2);
    vm.convert_ok = false;
    if vm.convert_req.is_some() {
        vm.getter_hit = None;
        vm.setter_hit = None;
        return convert_next(vm, fr);
    }
    vm.end_replay(false);
    let v = r?;
    // The element read or written is a program accessor's: its call's outcome is the instruction's.
    if let Some(g) = vm.getter_hit.take() {
        fr.set_index(vm, PHASE, WAITING);
        return fr.call_slots(vm, Slot::pack(g), Slot::pack(a), []);
    }
    if let Some(s) = vm.setter_hit.take() {
        fr.set_index(vm, PHASE, WAITING);
        vm.enter_setter(s, a, c)?;
        return Ok(Step::Pushed);
    }
    finish_op(vm, fr, code, v, extra, extra2)
}

/// Hands an operation's result back as its instruction does.
fn finish_op(
    vm: &mut Vm,
    fr: Frame,
    code: u8,
    v: Value,
    extra: u32,
    extra2: u32,
) -> Result<Step, Value> {
    let caller = vm.frames.len().saturating_sub(2);
    match code {
        code::JUMP_UNLESS => {
            if !vm.truthy(&v) {
                vm.frames[caller].pc = extra2 as usize;
            }
            Ok(Step::DoneEmpty)
        }
        code::FOR_LOOP_CMP => {
            let Some(caller) = vm.frames.len().checked_sub(2) else {
                return Ok(Step::DoneEmpty);
            };
            if vm.truthy(&v) && (extra2 as usize) < vm.frames[caller].func.code.len() {
                vm.frames[caller].pc = extra2 as usize;
            }
            Ok(Step::DoneEmpty)
        }
        code::FOR_LOOP_INC => {
            let Some(caller) = vm.frames.len().checked_sub(2) else {
                return Ok(Step::DoneEmpty);
            };
            let idx = (extra & 0xff) as usize;
            let lim = ((extra >> 8) & 0xff) as usize;
            let is_le = ((extra >> 16) & 1) != 0;
            let caller_base = vm.frames[caller].base;
            if let Some(at) = caller_base.checked_add(idx)
                && let Some(s) = vm.stack.get_mut(at)
            {
                *s = Slot::pack(v);
            }
            let lv = caller_base
                .checked_add(lim)
                .and_then(|at| vm.stack.get(at))
                .copied()
                .unwrap_or_default()
                .get();
            let cmp = if is_le { Arith::Le } else { Arith::Lt };
            let ac = arith_code(cmp);
            fr.set_index(vm, CODE, code::FOR_LOOP_CMP as usize);
            if vm.operand_calls(&lv) {
                fr.set_index(vm, STAGE, 0);
                fr.set(vm, ANSWERS, Value::Undef);
                fr.set_index(vm, PHASE, CONVERTING);
                fr.set(vm, A, v);
                fr.set(vm, B, lv);
                fr.set(vm, C, Value::Undef);
                fr.set_index(vm, EXTRA, ac as usize);
                fr.set_index(vm, EXTRA2, extra2 as usize);
                fr.set(vm, LISTING, Value::Bool(false));
                return run_op(vm, fr);
            }
            // As `FOR_LOOP_CMP` compares: a labeled index or limit through `labeled_op` (a derivation, then a branch).
            let r = vm.op_slow(
                code::FOR_LOOP_CMP,
                v,
                lv,
                Value::Undef,
                Value::Undef,
                ac,
                extra2,
            )?;
            if vm.truthy(&r) && (extra2 as usize) < vm.frames[caller].func.code.len() {
                vm.frames[caller].pc = extra2 as usize;
            }
            Ok(Step::DoneEmpty)
        }
        code::SET_ELEM_OFF => Ok(Step::DoneEmpty),
        code::ADD_LOCAL
        | code::SUB_LOCAL
        | code::INC_LOCAL
        | code::ARITH_LOCAL
        | code::GET_ELEM_LOCAL => {
            if let Some(s) = vm.frames[caller]
                .base
                .checked_add(extra as usize)
                .and_then(|at| vm.stack.get_mut(at))
            {
                *s = Slot::pack(v);
            }
            Ok(Step::DoneEmpty)
        }
        code::DEFINE_ELEM => {
            let (k, val) = (v.as_num() as u32, fr.get(vm, B));
            let target = vm.stack[fr.base() - 3].get();
            // A literal a labeled spread labeled defines on its object (`Vm::label_literal`).
            #[cfg(feature = "labels")]
            let target = vm.see_through(target);
            if let Value::Obj(id) = target {
                vm.define(id, k, val);
            }
            Ok(Step::DoneEmpty)
        }
        _ => Ok(Step::Done(v)),
    }
}

/// Runs the built-in again from the start with the answers so far, as `call_op` calls it.
fn namespace_call(
    vm: &mut Vm,
    _this: Value,
    args: &[Value],
    id: crate::value::Id,
) -> crate::vm::Res {
    crate::host::call_namespace(vm, id, args, Value::Obj(id))
}

fn rerun_native(vm: &mut Vm, fr: Frame) -> Result<Step, Value> {
    let answers = answers_of(vm, fr);
    vm.start_replay(answers);
    let Some(id) = fr.slot(vm, CALLEE).obj() else {
        return Ok(Step::Done(Value::Undef));
    };
    let f = match &vm.heap[id as usize].kind {
        Kind::Native { f, .. } => *f,
        // A host call through a namespace, whose arguments' getters were read ahead.
        Kind::Namespace(_) => namespace_call,
        _ => return Ok(Step::Done(Value::Undef)),
    };
    let counted = matches!(fr.get(vm, COUNTED), Value::Bool(true));
    let this = match fr.get(vm, CONSTRUCTING) {
        Value::Bool(true) => Value::Uninit,
        _ => fr.get(vm, THIS),
    };
    let argc = fr.index(vm, ARGC);
    let at = fr.base() + ARGS;
    let args: Vec<Value> = vm.stack[at..at + argc].iter().map(|s| s.get()).collect();
    vm.host.meter.counted = counted;
    vm.convert_ok = true;
    vm.reads.fault = None;
    let table = reads_of(vm, fr);
    let outer = std::mem::replace(&mut vm.reads.table, table);
    let r = f(vm, this, &args, id);
    vm.reads.table = outer;
    let r = vm.checked_native(r);
    vm.convert_ok = false;
    if vm.convert_req.is_some() {
        vm.entered = false;
        return convert_next(vm, fr);
    }
    vm.end_replay(false);
    if std::mem::take(&mut vm.entered) {
        // The built-in went on in a frame of its own: its result is the call's.
        if let Some(inner) = vm.frames.last_mut() {
            inner.argc = counted as u32;
        }
        vm.host.meter.bytecode = false;
        let me = vm.frames.len() - 2;
        vm.frames[me].argc = 0;
        fr.set_index(vm, PHASE, WAITING);
        return Ok(Step::Pushed);
    }
    Ok(Step::Done(r?))
}
