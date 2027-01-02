//! An error's `stack`, as the reference makes it: an own data property, not enumerable, whose `    at` lines are fixed
//! when the error is made and whose `name: message` header is formatted when it is first read (V8 formats on first
//! access, so a subclass constructor that sets `this.name` is in the header). Until then the property holds the lines
//! alone and has `PENDING_STACK` among its flags; any read formats it (`Vm::fix_stack`), a write replaces it.

use crate::object::*;
use crate::value::{Id, Value};
use crate::vm::{FrameKind, Vm};

/// How many frames a `stack` shows, as V8's `Error.stackTraceLimit`.
const STACK_LIMIT: usize = 10;

/// The same value, as a throw goes on with it.
pub(crate) fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Num(x), Value::Num(y)) => x.to_bits() == y.to_bits(),
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Obj(x), Value::Obj(y)) | (Value::Big(x), Value::Big(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Sym(x), Value::Sym(y)) => x == y,
        (Value::Token(x), Value::Token(y)) => x == y,
        (Value::Undef, Value::Undef)
        | (Value::Null, Value::Null)
        | (Value::Uninit, Value::Uninit) => true,
        _ => false,
    }
}

impl Vm {
    /// The program frames on the stack as `stack` lines, innermost first: a function's by its `name` (or
    /// `<anonymous>`), the program's own without one, each at the site it is at. Native frames are left out, and with
    /// `Runtime::program_lines` those in the host's lines. Then, as V8's async stack traces, `at async` lines for the
    /// async functions (and the program) awaiting the one the stack started in, each at its `await`.
    pub(crate) fn stack_trace(&mut self) -> String {
        self.stack_trace_at(None, 0, None)
    }

    /// `stack_trace` for a failure at `top`, the reference's `Vm.stackTrace(top, settled)`: `top` stands for the
    /// innermost frame's site, or is the only line when that frame isn't where it happened (a failure from elsewhere).
    /// With `settled`, the promise a host call at `top` settles while the program is elsewhere, the stack starts at the
    /// frame awaiting it instead, when that frame awaits the call at `top`.
    pub(crate) fn stack_trace_at(
        &mut self,
        top: Option<u32>,
        top_source: u32,
        settled: Option<Id>,
    ) -> String {
        let mut trace = String::new();
        let mut shown = 0;
        // The coroutine whose promise the async walk follows.
        let mut root = None;
        match settled {
            None => {
                for i in (0..self.frames.len()).rev() {
                    if shown == STACK_LIMIT {
                        break;
                    }
                    let f = &self.frames[i];
                    let site = self.frame_site(f);
                    let Some(site) = site else { continue };
                    let source = f.func.source();
                    if shown == 0
                        && let Some(top) = top
                        && (source != top_source || !self.frame_encloses(i, top))
                    {
                        return self.stack_line(top, None, top_source);
                    }
                    let at = if shown == 0 {
                        top.unwrap_or(site)
                    } else {
                        site
                    };
                    let name = self.frame_name(i);
                    trace.push_str(&self.stack_line_as(at, name.as_deref(), false, source));
                    shown += 1;
                }
                root = match self.frames.first().map(|f| &f.kind) {
                    Some(FrameKind::Async(c)) => Some(*c),
                    _ => None,
                };
            }
            Some(p) => {
                if let (Some(top), Some(c)) = (top, self.awaiter(p))
                    && let Some((func, pc, callee)) = self.parked_frame(c)
                    && func.source() == top_source
                    && func.meta.pos.get(pc.wrapping_sub(2)) == Some(&top)
                {
                    if func.source() != 0 || self.in_program(top) {
                        let name = self.name_of(&func, callee);
                        trace.push_str(&self.stack_line_as(
                            top,
                            name.as_deref(),
                            false,
                            func.source(),
                        ));
                        shown += 1;
                    }
                    root = Some(c);
                }
            }
        }
        // Bounded, as a forged saved state could make the awaiting coroutines a cycle.
        let mut hops = 0;
        while shown < STACK_LIMIT && hops < 100 {
            hops += 1;
            let Some(p) = root.and_then(|c| self.coroutines.get(c as usize)?.promise) else {
                break;
            };
            root = self.awaiter(p);
            let Some((func, pc, callee)) = root.and_then(|c| self.parked_frame(c)) else {
                break;
            };
            if let Some(&site) = func.meta.pos.get(pc.wrapping_sub(1))
                && (func.source() != 0 || self.in_program(site))
            {
                let name = self.name_of(&func, callee);
                trace.push_str(&self.stack_line_as(site, name.as_deref(), true, func.source()));
                shown += 1;
            }
        }
        match top {
            Some(top) if shown == 0 => self.stack_line(top, None, top_source),
            _ => trace,
        }
    }

    /// A frame's site for `stack`: none for a native frame, built-in code, an implicit constructor, or the host's
    /// lines.
    fn frame_site(&self, f: &crate::vm::Frame) -> Option<u32> {
        if matches!(f.kind, FrameKind::Native(..)) || f.func.meta.implicit {
            return None;
        }
        let site = f.func.meta.pos.get(f.pc.saturating_sub(1)).copied()?;
        (f.func.source() != 0 || self.in_program(site)).then_some(site)
    }

    /// Whether a failure at `top` happened in frame `i`: at the instruction it is at, or a part of it, or the call an
    /// `await` there awaits.
    fn frame_encloses(&self, i: usize, top: u32) -> bool {
        let f = &self.frames[i];
        let at = f.pc.saturating_sub(1);
        f.func.meta.pos.get(at) == Some(&top)
            || [crate::bytecode::Site::Object, crate::bytecode::Site::Key]
                .into_iter()
                .any(|s| f.func.site(at, s) == Some(top))
            || (matches!(f.func.code.get(at), Some(crate::bytecode::Op::Await))
                && at > 0
                && f.func.meta.pos.get(at - 1) == Some(&top))
    }

    /// The name frame `i` shows: none for the program's own or a module's top-level entry.
    fn frame_name(&mut self, i: usize) -> Option<String> {
        let f = &self.frames[i];
        let func = f.func.clone();
        let callee = self.stack.get(f.base.wrapping_sub(2)).map(|s| s.get());
        self.name_of(&func, callee)
    }

    fn name_of(
        &mut self,
        func: &crate::bytecode::FuncProto,
        callee: Option<Value>,
    ) -> Option<String> {
        if func.is_program || func.meta.is_module_entry {
            return None;
        }
        let name = match callee {
            Some(Value::Obj(c)) if self.heap[c as usize].is_callable() => {
                let nk = self.names.name;
                match self.peek(c, nk) {
                    Value::Str(s) => self.text(s).to_owned(),
                    _ => String::new(),
                }
            }
            _ => self.atoms.text(func.name).to_owned(),
        };
        Some(if name.is_empty() {
            "<anonymous>".to_owned()
        } else {
            name
        })
    }

    /// The coroutine awaiting promise `p`, by its first `await` reaction.
    fn awaiter(&self, p: Id) -> Option<u32> {
        if p as usize >= self.heap.len() {
            return None;
        }
        let Kind::Promise(d) = &self.heap[p as usize].kind else {
            return None;
        };
        d.reactions.iter().find_map(|r| match r {
            crate::vm::Reaction::Await(c) => Some(*c),
            _ => None,
        })
    }

    /// The frame coroutine `c` waits in, its pc and its callee.
    fn parked_frame(
        &self,
        c: u32,
    ) -> Option<(
        std::sync::Arc<crate::bytecode::FuncProto>,
        usize,
        Option<Value>,
    )> {
        let saved = self.coroutines.get(c as usize)?.saved.as_ref()?;
        let f = saved.frame.as_ref()?;
        Some((f.func.clone(), f.pc, saved.stack.first().map(|s| s.get())))
    }

    /// One `stack` line for a site of a program or named module: `at name (file:line:col)`, or `at file:line:col`.
    pub(crate) fn stack_line(&self, offset: u32, name: Option<&str>, source: u32) -> String {
        self.stack_line_as(offset, name, false, source)
    }

    /// `stack_line`, with `async` after `at` for a frame awaiting the one above it. A name is the program's to set:
    /// one line of at most 200 characters, so it cannot make lines of its own.
    fn stack_line_as(
        &self,
        offset: u32,
        name: Option<&str>,
        awaiting: bool,
        source: u32,
    ) -> String {
        let (file, code, line_offset) = self.source_info(source);
        let (line, column) = crate::run::line_col_with_offset(code, offset, line_offset);
        let at = if awaiting { "async " } else { "" };
        match name {
            Some(n) => {
                let n: String =
                    crate::strings::from_units(&n.encode_utf16().take(200).collect::<Vec<u16>>())
                        .chars()
                        .map(|c| match c {
                            '\r' | '\n' | '\u{2028}' | '\u{2029}' => ' ',
                            c => c,
                        })
                        .collect();
                format!("\n    at {at}{n} ({file}:{line}:{column})")
            }
            None => format!("\n    at {at}{file}:{line}:{column}"),
        }
    }

    /// Gives the new error `id` its `stack`, its lines `trace`, after the properties it has so far.
    pub(crate) fn add_stack(&mut self, id: Id, trace: String) {
        let sk = self.names.stack;
        let text = self.string_val(trace);
        self.heap[id as usize]
            .props
            .push_new(sk, text, HIDDEN | PENDING_STACK, &mut self.shapes);
    }

    /// Locates a host failure made at a call, at `site`, and gives it the program's stack there (see
    /// `stack_trace_at`).
    pub(crate) fn host_failure_stack(
        &mut self,
        id: Id,
        offset: u32,
        source: u32,
        settled: Option<Id>,
    ) {
        let line = self.stack_trace_at(Some(offset), source, settled);
        if let Kind::Error(Some(f)) = &mut self.heap[id as usize].kind {
            f.offset = Some(offset);
            f.source = source;
            f.trace = Some(line.clone());
        }
        let sk = self.names.stack;
        if let Some(i) = self.heap[id as usize].props.find(sk, &self.shapes) {
            let text = self.string_val(line);
            self.heap[id as usize]
                .props
                .set_value_at(i, text, &self.shapes);
        }
    }

    /// The run sees `e` thrown: where it was first thrown, unless that is known already (a rejection that goes on).
    /// A value that is not an Error gets the program's stack there; an Error made with no `stack` lines (a host's)
    /// gets them as its `stack`.
    pub(crate) fn see_thrown(&mut self, e: Value) {
        if !matches!(self.thrown.as_deref(), Some((v, _)) if same_value(v, &e)) {
            let site = self.call_location();
            self.thrown = Some(Box::new((
                e,
                crate::object::Thrown {
                    offset: site.map(crate::bytecode::CallSite::offset),
                    source: site.map_or(0, crate::bytecode::CallSite::source),
                    trace: None,
                },
            )));
        }
        let Some((_, t)) = self.thrown.as_deref() else {
            return;
        };
        let Some(offset) = t.offset else { return };
        let source = t.source;
        match e {
            Value::Obj(id) if matches!(self.heap[id as usize].kind, Kind::Error(_)) => {
                if matches!(self.heap[id as usize].kind, Kind::Error(None)) {
                    self.locate_stack(id, offset, source);
                }
            }
            _ if t.trace.is_none() => {
                let trace = self.stack_trace_at(Some(offset), source, None);
                if let Some((_, t)) = self.thrown.as_deref_mut() {
                    t.trace = Some(trace);
                }
            }
            _ => {}
        }
    }

    /// Where `e` was thrown, taken for a promise it rejects.
    pub(crate) fn take_thrown(&mut self, e: &Value) -> Option<crate::object::Thrown> {
        match self.thrown.take() {
            Some(b) if same_value(&b.0, e) => Some(b.1),
            other => {
                self.thrown = other;
                None
            }
        }
    }

    /// Promise `p`, made at `site`, is rejected with `e`: a failure not located yet is located there, as the
    /// reference's `Resolving` locates it, and so is a value not seen thrown. Gives where `e` was thrown.
    pub(crate) fn rejected_at(
        &mut self,
        p: Id,
        e: &Value,
        site: Option<crate::bytecode::CallSite>,
    ) -> crate::object::Thrown {
        if let (Value::Obj(id), Some(s)) = (*e, site)
            && let Kind::Error(Some(f)) = &self.heap[id as usize].kind
            && f.offset.is_none()
        {
            if f.host {
                self.host_failure_stack(id, s.offset(), s.source(), Some(p));
            } else {
                if let Kind::Error(Some(f)) = &mut self.heap[id as usize].kind {
                    f.offset = Some(s.offset());
                    f.source = s.source();
                }
                self.locate_stack_settled(id, s.offset(), s.source(), Some(p));
            }
        }
        self.take_thrown(e).unwrap_or(crate::object::Thrown {
            offset: site.map(crate::bytecode::CallSite::offset),
            source: site.map_or(0, crate::bytecode::CallSite::source),
            trace: None,
        })
    }

    /// Leaves the lines of a host failure's `stack` to the handler that catches it (see `stack_caught`): until then
    /// they are undefined, which reads as none.
    pub(crate) fn stack_at_handler(&mut self, id: Id) {
        let sk = self.names.stack;
        if let Some(i) = self.heap[id as usize].props.find(sk, &self.shapes) {
            self.heap[id as usize]
                .props
                .set_value_at(i, Value::Undef, &self.shapes);
        }
    }

    /// A handler of the frame `fi` caught `e`: a host failure's `stack` not read yet names the frame's site, where
    /// the program observed it (none in a native frame, the reference's internal code).
    pub(crate) fn stack_caught(&mut self, e: &Value, fi: usize) {
        let Value::Obj(id) = *e else { return };
        if !matches!(self.heap[id as usize].kind, Kind::Error(_)) {
            return;
        }
        let sk = self.names.stack;
        let Some(i) = self.heap[id as usize].props.find(sk, &self.shapes) else {
            return;
        };
        let p = self.heap[id as usize]
            .props
            .get_at(i, &self.shapes)
            .unwrap();
        if p.flags & PENDING_STACK == 0 || !matches!(p.value(), Value::Undef) {
            return;
        }
        let f = &self.frames[fi];
        let source = f.func.source();
        let offset = match f.kind {
            FrameKind::Native(..) => None,
            _ => f.func.meta.pos.get(f.pc.saturating_sub(1)).copied(),
        };
        let line = offset
            .map(|o| self.stack_line(o, None, source))
            .unwrap_or_default();
        let text = self.string_val(line);
        self.heap[id as usize]
            .props
            .set_value_at(i, text, &self.shapes);
    }

    /// Points the lines of a failure's `stack` not read yet at the site `offset` it failed at, once it has one.
    pub(crate) fn locate_stack(&mut self, id: Id, offset: u32, source: u32) {
        self.locate_stack_settled(id, offset, source, None);
    }

    /// `locate_stack` for a host call at `offset` that settles `settled` (see `stack_trace_at`).
    pub(crate) fn locate_stack_settled(
        &mut self,
        id: Id,
        offset: u32,
        source: u32,
        settled: Option<Id>,
    ) {
        let sk = self.names.stack;
        let slot = self.heap[id as usize]
            .props
            .find(sk, &self.shapes)
            .filter(|&i| {
                let p = self.heap[id as usize]
                    .props
                    .get_at(i, &self.shapes)
                    .unwrap();
                p.flags & PENDING_STACK != 0
                    && matches!(p.value(), Value::Str(s) if self.text(s).is_empty())
            });
        let traced =
            matches!(&self.heap[id as usize].kind, Kind::Error(Some(f)) if f.trace.is_none());
        if slot.is_none() && !traced {
            return;
        }
        let line = self.stack_trace_at(Some(offset), source, settled);
        if traced && let Kind::Error(Some(f)) = &mut self.heap[id as usize].kind {
            f.trace = Some(line.clone());
        }
        if let Some(i) = slot {
            let text = self.string_val(line);
            self.heap[id as usize]
                .props
                .set_value_at(i, text, &self.shapes);
        }
    }

    /// The `stack` of `id` at its first read: its header, the error's name and message read as display reads them
    /// (a program getter runs no code and reads as undefined), then its lines, from now on its value.
    pub(crate) fn fix_stack(&mut self, id: Id, key: Atom) -> Value {
        let Some(i) = self.heap[id as usize].props.find(key, &self.shapes) else {
            return Value::Undef;
        };
        // Undefined lines are a host failure's no handler caught.
        let trace = match self.heap[id as usize]
            .props
            .get_at(i, &self.shapes)
            .unwrap()
            .value()
        {
            Value::Str(s) => self.text(s).to_owned(),
            _ => String::new(),
        };
        let (name, message, _set) = crate::convert::error_parts_labeled(self, id);
        let header = crate::convert::error_text(name, message);
        let text = self.string_val(format!("{header}{trace}"));
        // Made of labeled values, it carries their labels.
        #[cfg(feature = "labels")]
        let text = self.relabel(text, _set);
        self.heap[id as usize]
            .props
            .set_value_clear_pending_at(i, text, &self.shapes);
        text
    }
}
