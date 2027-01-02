//! Saving a run's state as plain data and restoring it into a fresh VM, the counterpart of the reference's
//! `src/snapshot*`.
//!
//! - **Code is never saved.** A snapshot keeps the program's source; restoring compiles it again and refuses it when
//!   the bytecode differs, so a pc always means the same instruction.
//! - **Built-ins are saved by position.** A fresh run makes the same objects, strings and host globals in the same
//!   order before the program starts (the base). Only base objects the run changed are saved, and everything made
//!   after the base is saved whole.
//! - **Natives are named** by their index in a table of every native the VM can make, built once per process.
//! - **Host calls in flight** are saved by kind: an idempotent call as queued, to run again with the same key; a
//!   started durable call with its data, to wait on again. Any other one in flight refuses the suspend.
//! - **The state is hashed.** The header keeps a hash of the state's JSON, so a state damaged or edited since it was
//!   saved is refused whole; restoring checks what it reads, but trusts the frames and stack to fit the bytecode.

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::sync::OnceLock;

use rustc_hash::FxHashMap;
use serde_json::{Value as J, json};

use crate::host::{self, CallKind, Callee, FnEntry, ResultRoot, Settled, Settlement};
use crate::host_function::{HostError, HostFunction, HostValue};
use crate::object::*;
use crate::value::{Id, Slot, Value};
use crate::vm::{
    Coroutine, Frame, FrameKind, Handler, Job, NativeFn, Reaction, Resume, SavedFrame, Vm,
};
use crate::{DiagnosticKind, Json, Limits};

/// Bumped whenever the shape of saved state changes.
pub const FORMAT: u64 = 4;

/// The format of a state saved by a run with labels on (`label_vm.rs`): only a build with the `labels` feature reads it.
/// A run with labels off saves `FORMAT` whatever the build. 6 since labeled text keeps where its labeled parts are, 7
/// since a derived value keeps what made it (`lf`).
#[cfg(feature = "labels")]
pub const LABELED_FORMAT: u64 = 7;

/// A run's saved state: plain JSON, with a `header` that says where it can resume. A state changed since it was saved
/// is refused, by a hash of it in the header; the hash guards against damage, not forgery, so resume only states your
/// own runtimes saved.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot(pub Json);

/// The state as bytes, to store or send.
pub fn to_bytes(state: &Snapshot) -> Vec<u8> {
    serde_json::to_vec(&state.0).unwrap_or_default()
}

/// A state read back from [`to_bytes`].
pub fn from_bytes(bytes: &[u8]) -> Result<Snapshot, SnapshotError> {
    serde_json::from_slice(bytes)
        .map(Snapshot)
        .map_err(|e| SnapshotError::new(format!("Invalid snapshot: {e}.")))
}

/// Why a state cannot resume here: another build, other host globals, a changed source, or malformed data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotError {
    pub message: String,
}

impl SnapshotError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SnapshotError {}

fn invalid(message: impl fmt::Display) -> SnapshotError {
    SnapshotError::new(format!("Invalid snapshot: {message}"))
}

type R<T> = Result<T, SnapshotError>;

/// What a fresh run has made before its program starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Base {
    pub heap: usize,
    pub bufs: usize,
    pub atoms: usize,
    pub cells: usize,
    pub functions: usize,
}

impl Base {
    pub fn of(vm: &Vm) -> Base {
        let (bufs, atoms) = vm.atoms.counts();
        Base {
            heap: vm.heap.len(),
            bufs,
            atoms,
            cells: vm.cells.len(),
            functions: vm.host.functions.len(),
        }
    }

    fn json(&self) -> J {
        json!([self.heap, self.bufs, self.atoms, self.cells, self.functions])
    }
}

// ---------- the native table ----------

struct Natives {
    list: Vec<NativeFn>,
    index: FxHashMap<usize, u32>,
    /// Identifies what a fresh VM makes, for the build id.
    shape: u64,
}

/// A fresh VM with every lazy group made, and how many objects it had before them.
fn image() -> (Vm, usize) {
    let mut vm = Vm::new(
        host::RunHost::bare(),
        Limits::default(),
        crate::strings::Strings::fresh(),
    );
    vm.setup();
    let base = vm.heap.len();
    for bit in 0..16 {
        crate::builtins::ensure(&mut vm, 1 << bit);
    }
    (vm, base)
}

/// Whether a restored run holds what only a run with labels makes: a labeled value, an iterator or a reaction that
/// labels what it gives, or a native frame running in label mode.
#[cfg(feature = "labels")]
fn holds_labels(vm: &Vm) -> bool {
    use crate::builtins::iterator::HelperOp;
    let relabels = |r: &Reaction| matches!(r, Reaction::Relabel { .. });
    let labeled_frame =
        |k: &FrameKind| matches!(k, FrameKind::Native(crate::native::NativeOp::Labeled, _));
    let saved_labeled = |s: &SavedFrame| {
        s.frame
            .iter()
            .chain(s.above.iter())
            .any(|f| labeled_frame(&f.kind))
    };
    vm.heap.iter().any(|o| match &o.kind {
        Kind::Labeled { .. } | Kind::LabeledText(_) | Kind::LabeledFrom(_) => true,
        Kind::IterHelper(h) => matches!(h.op, HelperOp::Label(_)),
        Kind::Promise(p) => p.reactions.iter().any(relabels),
        Kind::Generator(
            crate::object::GenState::Suspended(s) | crate::object::GenState::Running(s),
        ) => saved_labeled(s),
        Kind::AsyncGenerator(g) => matches!(
            &g.state,
            crate::object::GenState::Suspended(s) | crate::object::GenState::Running(s)
                if saved_labeled(s)
        ),
        _ => false,
    }) || vm
        .jobs
        .iter()
        .any(|j| matches!(j, Job::Reaction { reaction, .. } if relabels(reaction)))
        || vm.frames.iter().any(|f| labeled_frame(&f.kind))
        || vm
            .coroutines
            .iter()
            .filter_map(|c| c.saved.as_deref())
            .any(saved_labeled)
}

/// The natives made outside the image, with their names.
fn named_natives() -> impl Iterator<Item = (&'static str, NativeFn)> {
    host::snapshot_natives()
        .into_iter()
        .chain(crate::builtins::array::snapshot_natives())
        .chain(crate::promise::snapshot_natives())
}

fn natives() -> &'static Natives {
    static TABLE: OnceLock<Natives> = OnceLock::new();
    TABLE.get_or_init(|| {
        let (mut vm, base) = image();
        let (names, mut list): (Vec<_>, Vec<NativeFn>) = named_natives().unzip();
        for o in vm.heap.iter() {
            if let Kind::Native { f, .. } = &o.kind {
                list.push(*f);
            }
        }
        // Numbered by position, not by address: an optimized build may fold natives with the same code into one
        // address, which would renumber the ones after them. A native is saved as its address's first position.
        let mut index = FxHashMap::default();
        for (i, f) in list.iter().enumerate() {
            index.entry(*f as usize).or_insert(i as u32);
        }
        let mut natives = Natives {
            list,
            index,
            shape: 0,
        };
        natives.shape = shape(&mut vm, base, &natives, &names);
        natives
    })
}

/// A hash of what a snapshot refers to by position: the natives the heap doesn't hold and the native-frame steps, by
/// name in order, then every string, atom, object, cell and global of `vm` (from `image`) and the code of the bytecode
/// built-ins. Natives in the heap are named by their objects. Nothing in it is an address or in hash order, so a build
/// hashes the same on every platform and profile. The `locale` feature makes the same image, and a state resumes under
/// any locale provider, so it is not in it.
fn shape(vm: &mut Vm, base: usize, natives: &Natives, names: &[&str]) -> u64 {
    use std::io::Write;
    crate::builtins::array::from_async_code(vm, false);
    let vm = &*vm;
    let mut h = Fnv(0xcbf2_9ce4_8422_2325);
    let (bufs, atoms) = vm.atoms.counts();
    for n in [
        FORMAT,
        base as u64,
        natives.list.len() as u64,
        bufs as u64,
        atoms as u64,
    ] {
        h.n(n);
    }
    for name in names {
        h.text(name);
    }
    // Writing to it can't fail. A labeled frame's step is the labels feature's, which doesn't make another build.
    for op in (0..).map_while(crate::native::NativeOp::from_code) {
        #[cfg(feature = "labels")]
        if matches!(op, crate::native::NativeOp::Labeled) {
            continue;
        }
        let _ = write!(h, "{op:?},");
    }
    for id in 0..bufs {
        h.text(vm.atoms.get(id as crate::strings::StrId));
    }
    for a in 0..atoms {
        h.n(vm.atoms.atom_str(a as crate::strings::Atom) as u64);
    }
    let mut enc = Enc {
        vm,
        natives,
        protos: FxHashMap::default(),
        has_token: std::cell::Cell::new(false),
        scrub_dead: std::cell::Cell::new(false),
    };
    for o in vm.heap.iter() {
        h.n(o.proto().map_or(u64::MAX, u64::from));
        h.n(o.flags as u64);
        h.n(o.props.len(&vm.shapes) as u64);
        for p in o.props.iter(&vm.shapes) {
            h.n(p.key as u64);
            h.val(&p.value());
            h.n(p.flags as u64);
        }
        match &o.kind {
            Kind::Ordinary => h.n(0),
            // Its number is its address's first position, which folding changes; its object names it.
            Kind::Native {
                data,
                name,
                length,
                ctor,
                ..
            } => {
                h.n(1);
                h.val(&data.get());
                h.n(*name as u64);
                h.n(*length as u64);
                h.n(*ctor as u64);
            }
            k => {
                h.n(2);
                let saved = enc.kind(k).unwrap_or_else(|e| J::from(e.message));
                let _ = serde_json::to_writer(&mut h, &saved);
            }
        }
    }
    let mut global_map: Vec<_> = vm.global_map.iter().collect();
    global_map.sort_by_key(|(a, _)| **a);
    for (a, v) in global_map {
        h.n(*a as u64);
        h.val(v);
    }
    for v in vm
        .cells
        .iter()
        .map(|s| s.get())
        .chain(vm.globals.iter().copied())
        .chain(vm.consts.iter().map(|s| s.get()))
    {
        h.val(&v);
    }
    for p in &vm.protos {
        let _ = write!(h, "{:?}|{};", LogicalCode(&p.code), p.nlocals);
    }
    h.0
}

/// The build a snapshot belongs to: the package version and a hash of what its snapshots refer to by position.
pub fn build_id() -> String {
    format!("{}+{:016x}", env!("CARGO_PKG_VERSION"), natives().shape)
}

/// FNV-1a, for the build, source and state hashes.
fn hash(bytes: &[u8]) -> u64 {
    fnv(0xcbf2_9ce4_8422_2325, bytes)
}

fn fnv(mut h: u64, bytes: &[u8]) -> u64 {
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// The hash of a state's JSON text, made as it is written: the header keeps it, so a state changed since (truncated,
/// corrupted, edited) is refused before anything of it is read. It guards against damage, not forgery.
fn state_hash(state: &J) -> String {
    let mut h = Fnv(0xcbf2_9ce4_8422_2325);
    // Writing to it can't fail, and a `J` always serializes.
    let _ = serde_json::to_writer(&mut h, state);
    hex(h.0)
}

/// FNV-1a over what is written to it.
struct Fnv(u64);

impl std::io::Write for Fnv {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = fnv(self.0, bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Fnv {
    /// A number at once, as FNV-1a takes a byte.
    fn n(&mut self, n: u64) {
        self.0 = (self.0 ^ n).wrapping_mul(0x0100_0000_01b3);
    }

    fn text(&mut self, s: &str) {
        self.n(s.len() as u64);
        self.0 = fnv(self.0, s.as_bytes());
    }

    /// A value as `val` saves it: a NaN as one, whatever its bits.
    fn val(&mut self, v: &Value) {
        let (tag, n) = match *v {
            Value::Undef => (0, 0),
            Value::Null => (1, 0),
            Value::Bool(b) => (2, b as u64),
            Value::Num(x) if x.is_nan() => (3, 0),
            Value::Num(x) => (4, x.to_bits()),
            Value::Str(s) => (5, s as u64),
            Value::Obj(o) => (6, o as u64),
            Value::Sym(s) => (7, s as u64),
            Value::Big(b) => (8, b as u64),
            Value::Uninit => (9, 0),
            #[cfg(feature = "labels")]
            Value::Lbl(l) => (10, l as u64),
            Value::Token(t) => (11, t),
        };
        self.n(tag);
        self.n(n);
    }
}

fn hex(h: u64) -> String {
    format!("{h:016x}")
}

/// The shape of a run's host globals: their names, the functions among them by label (with whether they have
/// `snapshot` hooks or are durable), and their namespaces, the reference's `hosts` shape, optionally folding in
/// capability scope digests and a boot-modules digest. When `scopes` is empty and `boot_digest` is `None`, the
/// hashed string and digest are identical to the plain globals shape.
pub(crate) fn hosts_id_with(
    globals: &[(String, HostValue)],
    scopes: &[String],
    boot_digest: Option<&str>,
) -> String {
    fn shape(v: &HostValue, label: &str, text: &mut String) {
        match v {
            HostValue::Function(f) => {
                text.push_str(label);
                text.push_str(if f.snapshot.is_some() { "+;" } else { ";" });
                for (k, item) in f.properties.iter() {
                    shape(item, &format!("{label}.{k}"), text);
                }
            }
            HostValue::Durable(f) => {
                text.push_str(label);
                text.push_str("~;");
                for (k, item) in f.properties.iter() {
                    shape(item, &format!("{label}.{k}"), text);
                }
            }
            HostValue::Namespace(_) => {
                text.push_str(label);
                text.push_str("*;");
            }
            HostValue::Object(fields) => {
                for (k, item) in fields {
                    shape(item, &format!("{label}.{k}"), text);
                }
            }
            // A labeled global is the value it holds.
            #[cfg(feature = "labels")]
            HostValue::Labeled(l) => shape(l.value(), label, text),
            _ => {}
        }
    }
    let mut text = String::new();
    for (name, value) in globals {
        text.push_str(name);
        text.push(',');
        shape(value, name, &mut text);
        text.push('\n');
    }
    if !scopes.is_empty() {
        text.push_str("\0scope:");
        for scope in scopes {
            text.push_str(&format!("{}:{scope};", scope.len()));
        }
    }
    if let Some(boot) = boot_digest {
        text.push_str("\0boot:");
        text.push_str(boot);
    }
    hex(hash(text.as_bytes()))
}

/// Formats an instruction identically to its logical wire form (omitting ephemeral dense IC slot
/// operands) so `build_id()` and `bytecode_hash()` remain stable across IC compaction.
struct LogicalOp(crate::bytecode::Op);

impl fmt::Debug for LogicalOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use crate::bytecode::Op;
        match self.0 {
            Op::GetProp(a, _) => f.debug_tuple("GetProp").field(&a).finish(),
            Op::SetProp(a, _) => f.debug_tuple("SetProp").field(&a).finish(),
            Op::GetMethod(a, _) => f.debug_tuple("GetMethod").field(&a).finish(),
            Op::GetPropLocal(packed, a) => f
                .debug_tuple("GetPropLocal")
                .field(&(packed & 0xffff))
                .field(&a)
                .finish(),
            other => fmt::Debug::fmt(&other, f),
        }
    }
}

struct LogicalCode<'a>(&'a [crate::bytecode::Op]);

impl fmt::Debug for LogicalCode<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.0.iter().copied().map(LogicalOp))
            .finish()
    }
}

/// The bytecode of a compiled program, for checking a restore compiles the same instructions.
pub fn bytecode_hash(program: &crate::bytecode::Program) -> String {
    let mut text = String::new();
    for p in &program.protos {
        text.push_str(&format!(
            "{:?}|{:?}|{}\n",
            LogicalCode(&p.code),
            p.meta.pos,
            p.nlocals
        ));
    }
    text.push_str(&format!("{}", program.consts.len()));
    hex(hash(text.as_bytes()))
}

/// Full content hash of a source-stripped compiled module: bytecode, positions, prototype metadata,
/// constant values (including resolved string texts and BigInts), globals, template strings, and
/// delta string/atom tables. Used by `extension::boot_modules_digest` when source text is absent so
/// stripped boot modules differing only in constants or string literals never collide.
pub(crate) fn stripped_module_hash(
    program: &crate::bytecode::Program,
    atoms: &crate::strings::ModuleStrings,
) -> String {
    use std::io::Write;

    let mut h = Fnv(0xcbf2_9ce4_8422_2325);
    h.n(u64::from(program.names_constructor));

    // Delta string & atom tables (binds every StrId/Atom operand in `code` to its exact text).
    h.text(atoms.delta_text());
    let delta_ends = atoms.delta_ends();
    h.n(delta_ends.len() as u64);
    for &end in delta_ends {
        h.n(u64::from(end));
    }
    let delta_atoms = atoms.delta_atom_str();
    h.n(delta_atoms.len() as u64);
    for &id in delta_atoms {
        h.n(u64::from(id));
    }

    // Constant pool values (with string text resolved so `"red"` vs `"tan"` never collide).
    h.n(program.consts.len() as u64);
    for s in &program.consts {
        let v = s.get();
        h.val(&v);
        if let Value::Str(id) = v {
            h.text(atoms.get(id));
        }
    }

    // BigInt constants.
    h.n(program.bigints.len() as u64);
    for (idx, n) in &program.bigints {
        h.n(u64::from(*idx));
        let (sign, mag) = n.to_bytes_le();
        h.n(match sign {
            num_bigint::Sign::NoSign => 0,
            num_bigint::Sign::Plus => 1,
            num_bigint::Sign::Minus => 2,
        });
        h.n(mag.len() as u64);
        h.0 = fnv(h.0, &mag);
    }

    // Referenced globals by name.
    h.n(program.globals.len() as u64);
    for &a in &program.globals {
        h.text(atoms.text(a));
    }

    // Tagged template sites.
    h.n(program.templates.len() as u64);
    for site in &program.templates {
        h.n(site.cooked.len() as u64);
        for item in &site.cooked {
            match item {
                None => h.n(0),
                Some(Value::Str(id)) => {
                    h.n(1);
                    h.text(atoms.get(*id));
                }
                Some(v) => {
                    h.n(2);
                    h.val(v);
                }
            }
        }
        h.n(site.raw.len() as u64);
        for v in &site.raw {
            h.val(v);
            if let Value::Str(id) = *v {
                h.text(atoms.get(id));
            }
        }
    }

    // Prototypes: metadata, captures, logical opcodes, positions, callees, and member sites.
    h.n(program.protos.len() as u64);
    for p in &program.protos {
        h.text(atoms.text(p.name));
        h.n(u64::from(p.nparams));
        h.n(u64::from(p.meta.length));
        h.n(u64::from(p.nlocals));
        let flags: u8 = u8::from(p.is_async)
            | (u8::from(p.is_generator) << 1)
            | (u8::from(p.is_arrow) << 2)
            | (u8::from(p.is_program) << 3)
            | (u8::from(p.meta.is_module_entry) << 4)
            | (u8::from(p.home) << 5)
            | (u8::from(p.needs_extra) << 6)
            | (u8::from(p.meta.implicit) << 7);
        h.n(u64::from(flags));
        h.n(u64::from(p.class));
        h.n(p.meta.captures.len() as u64);
        for cap in &p.meta.captures {
            match *cap {
                crate::bytecode::Capture::Cell(i) => {
                    h.n(0);
                    h.n(u64::from(i));
                }
                crate::bytecode::Capture::Upval(i) => {
                    h.n(1);
                    h.n(u64::from(i));
                }
            }
        }
        let _ = write!(h, "{:?}|{:?};", LogicalCode(&p.code), p.meta.pos);
        h.n(p.meta.callees.len() as u64);
        for (pc, name) in &p.meta.callees {
            h.n(u64::from(*pc));
            h.text(name);
        }
        h.n(p.meta.sites.len() as u64);
        for &(pc, [obj_off, key_off]) in &p.meta.sites {
            h.n(u64::from(pc));
            h.n(u64::from(obj_off));
            h.n(u64::from(key_off));
        }
    }

    hex(h.0)
}

// ---------- values ----------

fn num(n: f64) -> J {
    if n.is_nan() {
        return J::from("NaN");
    }
    if n.is_infinite() {
        return J::from(if n > 0.0 { "Inf" } else { "-Inf" });
    }
    if n == 0.0 && n.is_sign_negative() {
        return J::from("-0");
    }
    serde_json::Number::from_f64(n).map_or(J::Null, J::Number)
}

fn val(v: &Value) -> J {
    match v {
        Value::Undef => J::from("u"),
        Value::Null => J::Null,
        Value::Bool(b) => J::Bool(*b),
        Value::Num(n) => num(*n),
        Value::Str(s) => J::from(format!("s{s}")),
        Value::Obj(o) => J::from(format!("o{o}")),
        Value::Sym(s) => J::from(format!("y{s}")),
        Value::Big(b) => J::from(format!("b{b}")),
        Value::Token(_) => J::from("tok"),
        Value::Uninit => J::from("i"),
        #[cfg(feature = "labels")]
        Value::Lbl(l) => J::from(format!("l{l}")),
    }
}

/// Encodes a call site: plain `offset` when in `Vm::code` (preserving the existing format),
/// or `[offset, source]` when in a loaded named module.
fn call_site(s: &Option<crate::bytecode::CallSite>) -> J {
    match s {
        None => J::Null,
        Some(s) if s.is_program() => json!(s.offset()),
        Some(s) => json!([s.offset(), s.source()]),
    }
}

/// Where a rejection's reason was thrown, as `[offset, trace]` (or `[offset, trace, source]` for a module).
fn thrown(t: &Option<Box<crate::object::Thrown>>) -> J {
    match t {
        Some(t) if t.source == 0 => json!([t.offset, t.trace]),
        Some(t) => json!([t.offset, t.trace, t.source]),
        None => J::Null,
    }
}

/// A failure's stack lines, as the run writes them: at most 10 `    at` lines naming program or loaded module places,
/// each name at most 200 characters. They reach a diagnostic's message, so a saved state can't make them anything else.
fn trace_from(j: Option<&J>, modules: &[Arc<crate::bytecode::ModuleSource>]) -> R<Option<String>> {
    let text = match j {
        None | Some(J::Null) => return Ok(None),
        Some(j) => string(j)?,
    };
    let max_name = modules
        .iter()
        .map(|m| m.name.chars().count())
        .max()
        .unwrap_or(0);
    let max_line = 240usize.saturating_add(max_name);
    let max_total = 4_000usize.saturating_add(max_name.saturating_mul(10));
    let has_known_file = |line: &str| {
        line.contains("<program>:")
            || modules.iter().any(|m| {
                line.match_indices(&*m.name)
                    .any(|(i, _)| line[i + m.name.len()..].starts_with(':'))
            })
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let valid = text.len() <= max_total
        && lines.first() == Some(&"")
        && lines.len() <= 11
        && lines[1..].iter().all(|l| {
            l.strip_prefix("    at ")
                .is_some_and(|l| has_known_file(l) && l.chars().count() <= max_line)
        });
    if !valid {
        return Err(invalid("a failure's stack is not stack lines."));
    }
    Ok(Some(text))
}

fn opt_id(id: Option<Id>) -> J {
    id.map_or(J::Null, J::from)
}

// ---------- capture ----------

/// What a capture needs to know beyond the VM.
pub struct Capture<'c> {
    pub code: &'c str,
    /// Whether the program was compiled in erasable TypeScript mode.
    pub typescript: bool,
    pub active: std::time::Duration,
    pub carried: crate::cpu::Carried,
}

struct Enc<'v> {
    vm: &'v Vm,
    natives: &'v Natives,
    protos: FxHashMap<usize, usize>,
    has_token: std::cell::Cell<bool>,
    scrub_dead: std::cell::Cell<bool>,
}

/// Why a suspend was refused: the calls that block it, or a state that can't be saved.
pub enum Refusal {
    Running(Vec<(u64, String)>),
    Other(String),
}

/// Saves the VM's state as it is now. The VM must be at a safe point: between jobs, or stopped at a back-edge.
pub fn capture(vm: &Vm, c: &Capture) -> Result<Snapshot, Refusal> {
    let running: Vec<(u64, String)> = vm
        .host
        .calls
        .iter()
        .filter(|call| {
            call.holds_functions
                || match &call.kind {
                    CallKind::Blocking => true,
                    CallKind::Idempotent => false,
                    CallKind::Durable(data, ..) => data.lock().map(|d| d.is_none()).unwrap_or(true),
                }
        })
        .map(|call| (call.call, call.label.clone()))
        .collect();
    if !running.is_empty() {
        let mut running = running;
        running.sort_by_key(|(call, _)| *call);
        return Err(Refusal::Running(running));
    }
    let mut enc = Enc {
        vm,
        natives: natives(),
        protos: vm
            .protos
            .iter()
            .enumerate()
            .map(|(i, p)| (Arc::as_ptr(p) as usize, i))
            .collect(),
        has_token: std::cell::Cell::new(false),
        scrub_dead: std::cell::Cell::new(false),
    };
    let state = enc.state(c).map_err(|e| Refusal::Other(e.message))?;
    let base = vm.snapshot_base;
    // The run accepted its source when it started: it compiles again whatever its size.
    let fresh = &mut crate::strings::Strings::fresh();
    let program = crate::run::compile(c.code, c.typescript, fresh, c.code.len())
        .map_err(|e| Refusal::Other(e.message))?;
    let limits = *vm.limits;
    // Deep metadata is saved flat: as plain JSON, it would pass the nesting limit of the JSON reader in `from_bytes`.
    let (metadata, metadata_data) = vm.host.run.update_metadata(|m| {
        let deep = nested_past(m, FLAT_METADATA);
        let json = if deep { J::Null } else { m.to_json() };
        (json, (deep || !well_formed(m)).then(|| data_value(m)))
    });
    let mut header = json!({
        "build": build_id(),
        "hosts": hosts_id_with(
            &vm.host.globals,
            vm.host.scope_ids(),
            vm.host.boot_digest(),
        ),
        "runId": vm.host.run.id.get().cloned(),
        "metadata": metadata,
        "metadataData": metadata_data,
        "source": {
            "code": c.code,
            "hash": hex(hash(c.code.as_bytes())),
            "bytecode": bytecode_hash(&program),
        },
        "limits": {
            "timeoutMs": limits.timeout_ms,
            "maxOutputBytes": limits.max_output_bytes,
        },
        "budget": {
            "activeMs": c.active.as_millis() as u64,
            "activeUs": c.active.as_micros() as u64,
        },
        "base": base.json(),
        "state": state_hash(&state),
    });
    // Omitted in plain JavaScript mode, so JavaScript snapshots stay byte-for-byte as they were.
    if c.typescript {
        header["source"]["typescript"] = json!(true);
    }
    // Omitted for a source with no wrapper lines, so ordinary snapshots stay byte-for-byte as they were.
    if vm.line_offset > 0 {
        header["source"]["lineOffset"] = json!(vm.line_offset);
    }
    if let Some(n) = limits.max_heap_bytes {
        header["limits"]["maxHeapBytes"] = json!(n);
    }
    // Omitted when unset, so other snapshots stay byte-for-byte as they were.
    if let Some(n) = limits.max_result_bytes {
        header["limits"]["maxResultBytes"] = json!(n);
    }
    // Each omitted when unset, so a snapshot of a run with the default caps stays byte-for-byte as it was.
    for (key, set) in [
        ("maxObjects", limits.max_objects),
        ("maxStrings", limits.max_strings),
        ("maxArrayLength", limits.max_array_length),
    ] {
        if let Some(n) = set {
            header["limits"][key] = json!(n);
        }
    }
    // What the run spent besides its active time, in microseconds, so that a resume goes on from it (`cpu::Carried`):
    // a round trip makes one, which would lose a stretch rounded to milliseconds.
    let us = |d: std::time::Duration| json!(d.as_micros() as u64);
    // The run's time is its CPU time (`activeMs` too); a wall-clock run's header is as it always was.
    if limits.clock == crate::Clock::ThreadCpu {
        header["limits"]["clock"] = json!("threadCpu");
        header["budget"]["totalUs"] = us(c.carried.total);
        header["budget"]["waitedUs"] = us(c.carried.waited);
    }
    if let Some(ms) = limits.slice_ms {
        header["limits"]["sliceMs"] = json!(ms);
        header["budget"]["stretchUs"] = us(c.carried.stretch);
        if limits.clock == crate::Clock::ThreadCpu {
            header["budget"]["stretchTotalUs"] = us(c.carried.stretch_total);
        }
    }
    if let Some(n) = limits.max_value_depth {
        header["limits"]["maxValueDepth"] = json!(n);
    }
    // A run with a step budget goes on from the steps it took: saved with it, so a resume doesn't hand it a fresh one.
    // Without the limit nothing is written, so an ordinary state is byte for byte what it always was.
    if let Some(n) = limits.max_steps {
        header["limits"]["maxSteps"] = json!(n);
        header["budget"]["stepsUsed"] = json!(vm.steps_used());
    }
    // Only a state that holds labels is one a build without them can't read.
    #[cfg(feature = "labels")]
    let format = if state.get("labels").is_some() {
        LABELED_FORMAT
    } else {
        FORMAT
    };
    #[cfg(not(feature = "labels"))]
    let format = FORMAT;
    Ok(Snapshot(
        json!({ "format": format, "header": header, "state": state }),
    ))
}

impl Enc<'_> {
    fn val(&self, v: &Value) -> J {
        if matches!(v, Value::Token(_)) {
            if self.scrub_dead.get() {
                return val(&Value::Undef);
            }
            self.has_token.set(true);
        }
        val(v)
    }

    fn cell_slot(&self, ci: usize, s: &Slot, live: Option<&(Vec<bool>, Vec<bool>)>) -> J {
        let dead = live.is_some_and(|(_, cells)| !cells.get(ci).copied().unwrap_or(false));
        let prev = self.scrub_dead.replace(dead);
        let j = self.slot(s);
        self.scrub_dead.set(prev);
        j
    }

    fn heap_obj(&mut self, id: usize, o: &Obj, live: Option<&(Vec<bool>, Vec<bool>)>) -> R<J> {
        let dead = live.is_some_and(|(objs, _)| !objs.get(id).copied().unwrap_or(false));
        let prev = self.scrub_dead.replace(dead);
        let r = self.obj(o);
        self.scrub_dead.set(prev);
        r
    }

    fn slot(&self, s: &Slot) -> J {
        self.val(&s.get())
    }

    fn slots(&self, items: &[Slot]) -> J {
        J::Array(items.iter().map(|s| self.slot(s)).collect())
    }

    fn vals(&self, items: &[Value]) -> J {
        J::Array(items.iter().map(|v| self.val(v)).collect())
    }

    fn outcome(&self, o: &Result<Value, Value>) -> J {
        match o {
            Ok(v) => json!(["ok", self.val(v)]),
            Err(e) => json!(["err", self.val(e)]),
        }
    }

    /// A crossing to the host in progress (`cross::Cross`).
    fn cross(&self, c: &crate::cross::Cross) -> J {
        use crate::cross::{Step, Waiting};
        let stack: Vec<J> = c
            .stack
            .iter()
            .map(|v| {
                let step = match &v.step {
                    Step::Start => json!(["s"]),
                    Step::Array {
                        target,
                        out,
                        len,
                        i,
                    } => json!(["a", self.val(target), out, len, i]),
                    Step::Object {
                        target,
                        out,
                        names,
                        i,
                    } => json!(["o", self.val(target), out, self.vals(names), i]),
                };
                json!([self.val(&v.holder), self.val(&v.key), v.depth, step])
            })
            .collect();
        let waiting = match c.waiting {
            Waiting::No => 0,
            Waiting::Root => 1,
            Waiting::Value => 2,
            Waiting::Getter => 3,
        };
        json!([
            "x",
            self.vals(&c.roots),
            self.vals(&c.crossed),
            stack,
            self.vals(&c.ancestors),
            json!(["result"]),
            waiting,
            c.owed
        ])
    }

    /// The live entries with their logical positions, which iterators and native frames hold.
    fn map(&self, m: &OrderedMap) -> J {
        let entries: Vec<J> = m
            .positioned()
            .map(|(p, k, v)| json!([p, self.val(&k), self.val(&v)]))
            .collect();
        json!([m.end(), entries])
    }

    /// The live set items with their logical positions (same wire shape as `map`, with `undefined` values).
    fn set(&self, s: &OrderedSet) -> J {
        let undef = self.val(&Value::Undef);
        let entries: Vec<J> = s
            .positioned()
            .map(|(p, k)| json!([p, self.val(&k), undef]))
            .collect();
        json!([s.end(), entries])
    }

    fn reaction(&self, r: &Reaction) -> J {
        match r {
            Reaction::Then {
                on_ful,
                on_rej,
                derived,
            } => json!([
                "then",
                self.val(&on_ful.get()),
                self.val(&on_rej.get()),
                derived
            ]),
            Reaction::Await(c) => json!(["await", c]),
            Reaction::Resolve(t) => json!(["resolve", t]),
            Reaction::Comb { comb, index } => json!(["comb", comb, index]),
            Reaction::Finally { cleanup, derived } => {
                json!(["finally", self.val(&cleanup.get()), derived])
            }
            Reaction::Restore { derived, value, ok } => {
                let o = if *ok {
                    Ok(value.get())
                } else {
                    Err(value.get())
                };
                json!(["restore", derived, self.outcome(&o)])
            }
            Reaction::Program => json!(["program"]),
            Reaction::Cross(id) => json!(["cross", id]),
            Reaction::AwaitGen(g) => json!(["awaitgen", g]),
            Reaction::GenReturn(g) => json!(["genreturn", g]),
            Reaction::FromSync { made, done, close } => {
                json!(["fromsync", made, done, opt_id(*close)])
            }
            #[cfg(feature = "labels")]
            Reaction::Relabel { target, set } => json!(["relabel", target, set]),
        }
    }

    fn host_value(&self, v: &HostValue) -> J {
        host_value_checked(v, Some(&self.has_token))
    }

    fn state(&mut self, c: &Capture) -> R<J> {
        let state = self.state_inner(c, None)?;
        if !self.has_token.get() {
            return Ok(state);
        }
        // Slow path: a token appeared somewhere in the VM; check reachability so discarded
        // temporary tokens in uncollected garbage do not block `Session::save`.
        let masks = reachable_masks(self.vm);
        self.has_token.set(false);
        let state = self.state_inner(c, Some(&masks))?;
        if self.has_token.get() {
            return Err(SnapshotError::new(
                "opaque host tokens cannot be saved in a snapshot.",
            ));
        }
        Ok(state)
    }

    fn state_inner(&mut self, c: &Capture, live: Option<&(Vec<bool>, Vec<bool>)>) -> R<J> {
        let vm = self.vm;
        let base = vm.snapshot_base;
        let (texts, atoms) = vm.atoms.save_from(base.bufs, base.atoms);
        let baseline = baseline(vm, c.code, c.typescript)?;
        let mut changed = Vec::new();
        for (id, o) in vm.heap.iter().enumerate().take(base.heap) {
            let now = self.heap_obj(id, o, live)?;
            let fresh = baseline.get(id);
            if fresh != Some(&now) {
                changed.push(json!([id, now]));
            }
        }
        let mut rest = Vec::new();
        for (offset, o) in vm.heap.iter().skip(base.heap).enumerate() {
            rest.push(self.heap_obj(base.heap + offset, o, live)?);
        }
        let mut global_map: Vec<(&u32, &Value)> = vm.global_map.iter().collect();
        global_map.sort_by_key(|(a, _)| **a);
        let host = self.host(c)?;
        let std = &vm.realm.std;
        let cells_from = base.cells.min(vm.cells.len());
        let mut state = json!({
            "strings": texts
                .iter()
                .map(|s| {
                    if s.builtin {
                        json!([s.text, s.builder, true])
                    } else {
                        json!([s.text, s.builder])
                    }
                })
                .collect::<Vec<_>>(),
            "atoms": atoms,
            "cells": vm.cells[cells_from..]
                .iter()
                .enumerate()
                .map(|(i, s)| self.cell_slot(cells_from + i, s, live))
                .collect::<Vec<_>>(),
            "changed": changed,
            "heap": rest,
            "stack": vm.stack.iter().map(|s| self.slot(s)).collect::<Vec<_>>(),
            "frames": vm.frames.iter().map(|f| self.frame(f)).collect::<R<Vec<_>>>()?,
            "handlers": vm.handlers_ref().iter().map(handler).collect::<Vec<_>>(),
            "globals": self.vals(&vm.globals),
            "code": vm.protos.len(),
            "globalMap": global_map
                .iter()
                .map(|(a, v)| json!([a, self.val(v)]))
                .collect::<Vec<_>>(),
            "templates": vm.template_objs_ref().iter().map(|t| opt_id(*t)).collect::<Vec<_>>(),
            "jobs": vm.jobs.iter().map(|j| self.job(j)).collect::<Vec<_>>(),
            "inbox": vm.inbox.iter().map(|(p, s)| self.settlement(*p, s)).collect::<R<Vec<_>>>()?,
            "coroutines": vm.coroutines.iter().map(|co| self.coroutine(co)).collect::<R<Vec<_>>>()?,
            "logs": vm.logs,
            "console": vm.console.as_ref().map(|c| json!({
                "counts": c.counts,
                "timers": c.timers,
                "indent": c.indent,
            })),
            "rng": vm.rng.to_string(),
            "arraysWalked": vm.arrays_walked,
            "lazyBuiltins": vm.lazy_builtins,
            "std": [std.regexp, std.date, std.uint8, std.buffer, std.text_encoder, std.text_decoder,
                    std.weak_map, std.weak_set, std.iterator_helper, std.uri_error, std.url, std.params,
                    std.headers, std.loaded, std.array_buffer, std.typed, std.bigint, std.data_view, std.crypto],
            "host": host,
        });
        // Only a session's state has one (`session.rs`).
        if let Some(s) = &vm.session {
            state["session"] = json!({ "exports": s.exports.as_ref().map(|v| self.val(v)) });
        }
        // The boot image's own cells, which a boot run's base covers and a resumed run rebuilds from the image.
        if base.cells > 0 {
            state["bootCells"] = json!(
                vm.cells[..cells_from]
                    .iter()
                    .enumerate()
                    .map(|(i, s)| self.cell_slot(i, s, live))
                    .collect::<Vec<_>>()
            );
        }
        // Only runs that loaded named modules emit `modules`, keeping single-file snapshots unchanged. A boot run's
        // loaded sources start with the boot image's, which a resumed run rebuilds rather than saves.
        let boot_sources = vm.host.boot().map_or(0, |boot| boot.loaded_sources.len());
        if let Some(loaded) = vm.loaded_code.as_deref()
            && (loaded.sources.len() > boot_sources
                || (boot_sources > 0 && !loaded.loads.is_empty()))
        {
            let stripped = loaded.sources[boot_sources..]
                .iter()
                .find(|s| s.source_stripped)
                .or_else(|| {
                    loaded.loads.iter().flatten().find_map(|&idx| {
                        loaded
                            .sources
                            .get(idx as usize)
                            .filter(|s| s.source_stripped)
                    })
                });
            if let Some(stripped) = stripped {
                return Err(SnapshotError::new(format!(
                    "The run can't be saved because module {} was loaded without source text.",
                    stripped.name
                )));
            }
            state["modules"] = json!({
                "sources": loaded.sources[boot_sources..]
                    .iter()
                    .map(|s| {
                        if s.line_offset > 0 {
                            json!([&*s.name, &*s.code, s.typescript, s.line_offset])
                        } else if s.typescript {
                            json!([&*s.name, &*s.code, true])
                        } else {
                            json!([&*s.name, &*s.code])
                        }
                    })
                    .collect::<Vec<_>>(),
                "loads": loaded.loads,
            });
        }
        // Only a run with labels on has them (`label_vm.rs`): its interned label sets, its built-ins' frames in label
        // mode, and the labels its result held.
        #[cfg(feature = "labels")]
        // A run that never held a labeled value saves what a run with labels off does (`LabelState::live`).
        if let Some(l) = vm.labels.as_deref()
            && l.live.get()
        {
            state["labels"] = json!({
                "sets": l
                    .saved_sets()
                    .iter()
                    .map(|s| match s {
                        Ok(labels) => labels_json(labels),
                        Err((a, b)) => json!([a, b]),
                    })
                    .collect::<Vec<_>>(),
                "frames": l
                    .frames
                    .borrow()
                    .iter()
                    .map(|w| {
                        w.map_or(J::Null, |w| {
                            let mut f = json!([
                                w.op.code(),
                                w.sub,
                                w.set,
                                w.carry,
                                w.native,
                                w.store,
                                w.allowed
                            ]);
                            // `new` of the built-in, only when it is: a frame of a call reads as before.
                            if w.constructed
                                && let J::Array(f) = &mut f
                            {
                                f.push(J::Bool(true));
                            }
                            f
                        })
                    })
                    .collect::<Vec<_>>(),
                "crossed": l.crossed.get(),
                "classes": vm
                    .label_classes()
                    .iter()
                    .map(|(f, c, name)| match name {
                        Some(name) => json!([f, c, &**name]),
                        None => json!([f, c]),
                    })
                    .collect::<Vec<_>>(),
            });
        }
        Ok(state)
    }

    fn host(&mut self, _c: &Capture) -> R<J> {
        let h = &self.vm.host;
        let base = self.vm.snapshot_base;
        // Each result its owner's hooks can bring back, as the data its `encode` made.
        let mut results = Vec::new();
        for root in &h.results {
            let Some(hooks) = h.hooks(&root.owner) else {
                continue;
            };
            let data = encode(&hooks, &root.owner, &root.value)?;
            results.push(json!([
                root.owner,
                self.host_value(&data),
                root.functions.start,
                root.functions.end
            ]));
        }
        let functions: Vec<J> = h.functions[base.functions.min(h.functions.len())..]
            .iter()
            .map(|f| {
                let (name, length, own) = match &f.f {
                    Callee::Fn(hf) => (hf.name(), hf.length, hf.own_name),
                    Callee::Durable(_) | Callee::Local { .. } | Callee::Reclaimed => ("", 0, false),
                };
                json!([
                    f.label,
                    f.path.as_deref().map(texts),
                    f.owner,
                    f.installed,
                    name,
                    length,
                    own
                ])
            })
            .collect();
        let mut suggestions: Vec<(&Id, &Vec<crate::HostString>)> = h.suggestions.iter().collect();
        suggestions.sort_by_key(|(id, _)| **id);
        let mut modules: Vec<(&String, &Value)> = h.modules_loaded.iter().collect();
        modules.sort_by(|a, b| a.0.cmp(b.0));
        let mut namespaces: Vec<(&String, &Value)> = h.namespaces.iter().collect();
        namespaces.sort_by(|a, b| a.0.cmp(b.0));
        let mut calls = Vec::new();
        for call in &h.calls {
            let start = match &call.kind {
                CallKind::Idempotent => json!(["again"]),
                CallKind::Durable(data, ..) => {
                    match data.lock().ok().and_then(|d| d.as_deref().map(data_value)) {
                        Some(data) => json!(["wait", data]),
                        None => continue,
                    }
                }
                CallKind::Blocking => continue,
            };
            if !call.args.iter().all(plain_arg) {
                return Err(SnapshotError::new(format!(
                    "The call {} ({}) holds arguments with no data form.",
                    h.key(call.call),
                    call.label
                )));
            }
            let args = J::Array(call.args.iter().map(|v| self.host_value(v)).collect());
            let mut entry = json!([
                start,
                call.promise,
                call.call,
                call.label,
                call.path.as_deref().map(texts),
                args,
                call.owner,
                call_site(&call.site)
            ]);
            // A tag's raw strings, only for a call that has them.
            if let (Some(raw), J::Array(entry)) = (&call.raw, &mut entry) {
                entry.push(texts(raw));
            }
            calls.push(entry);
        }
        Ok(json!({
            "nextCall": h.next_call,
            "functions": functions,
            "results": results,
            "suggestions": suggestions.iter().map(|(id, s)| json!([id, texts(s)])).collect::<Vec<_>>(),
            "promiseLike": opt_id(h.promise_like),
            "unhandled": h
                .unhandled
                .iter()
                .map(|(p, v)| json!([p, self.val(v)]))
                .collect::<Vec<_>>(),
            "modules": modules
                .iter()
                .map(|(k, v)| json!([k, self.val(v)]))
                .collect::<Vec<_>>(),
            "namespaces": namespaces
                .iter()
                .map(|(k, v)| json!([k, self.val(v)]))
                .collect::<Vec<_>>(),
            "calls": calls,
        }))
    }

    fn obj(&mut self, o: &Obj) -> R<J> {
        let props: Vec<J> = o
            .props
            .iter(&self.vm.shapes)
            .map(|p| json!([p.key, self.val(&p.value()), p.flags]))
            .collect();
        Ok(json!([
            opt_id(o.proto()),
            o.flags,
            props,
            self.kind(&o.kind)?
        ]))
    }

    fn kind(&mut self, k: &Kind) -> R<J> {
        Ok(match k {
            Kind::Ordinary => J::from("o"),
            Kind::Array(items) => json!(["a", self.slots(items)]),
            Kind::Arguments(items) => json!(["g", self.slots(items)]),
            Kind::Closure(c) => {
                let proto = self.proto(&c.proto)?;
                json!([
                    "c",
                    proto,
                    c.upvals.to_vec(),
                    self.slot(&c.this),
                    self.slot(&c.home),
                    self.slot(&c.fields)
                ])
            }
            Kind::Native {
                f,
                data,
                name,
                length,
                ctor,
                ..
            } => {
                let Some(i) = self.natives.index.get(&(*f as usize)).map(|&i| i as usize) else {
                    return Err(SnapshotError::new(
                        "The run can't be suspended: it holds a native function this build can't name.",
                    ));
                };
                json!(["n", i, self.slot(data), name, length, ctor])
            }
            Kind::Bound(b) => json!(["b", self.val(&b.0), self.val(&b.1), self.vals(&b.2)]),
            Kind::Error(f) => match f {
                None => json!(["e", J::Null]),
                // A host's failure keeps that it is one: its kind may be named like the language's.
                Some(f) if f.source == 0 => {
                    json!(["e", [f.kind.name(), f.message, f.offset, f.host, f.trace]])
                }
                Some(f) => json!([
                    "e",
                    [
                        f.kind.name(),
                        f.message,
                        f.offset,
                        f.host,
                        f.trace,
                        f.source
                    ]
                ]),
            },
            Kind::Promise(d) => {
                let state = match &d.reactions {
                    PromiseState::PendingNone
                    | PromiseState::PendingOne(_)
                    | PromiseState::PendingMany(_) => json!(["pending"]),
                    PromiseState::Fulfilled(v) => json!(["ok", self.val(&v.get())]),
                    PromiseState::Rejected(e) => json!(["err", self.val(&e.get())]),
                };
                let reactions: Vec<J> = d.reactions.iter().map(|r| self.reaction(r)).collect();
                json!(["p", state, reactions, call_site(&d.site), thrown(&d.thrown)])
            }
            Kind::Map(m) => json!(["m", self.map(m)]),
            Kind::Set(s) => json!(["s", self.set(s)]),
            Kind::WeakMap(m) => json!(["wm", self.map(m)]),
            Kind::WeakSet(s) => json!(["ws", self.set(s)]),
            Kind::Generator(g) => json!(["gen", self.gen_state(g)?]),
            Kind::ArrayIter { target, pos, kind } => json!(["ai", target, pos, iter_kind(*kind)]),
            Kind::MapIter { target, pos, kind } => json!(["mi", target, pos, iter_kind(*kind)]),
            Kind::ExoticIter { target, pos, kind } => {
                json!(["xi", target, pos, iter_kind(*kind)])
            }
            Kind::StrIter { s, pos } => json!(["si", s, pos]),
            Kind::Cross(c) => self.cross(c),
            Kind::ListIter { items, pos } => json!(["li", self.vals(items), pos]),
            Kind::Namespace(ns) => json!(["t", (!ns.is_root()).then_some(ns.parent), ns.name]),
            Kind::HostItems(hooks) => match hooks[2] {
                Value::Undef => json!(["hi", self.val(&hooks[0]), self.val(&hooks[1])]),
                del => json!([
                    "hi",
                    self.val(&hooks[0]),
                    self.val(&hooks[1]),
                    self.val(&del)
                ]),
            },
            Kind::Resolvers { promise, done } => json!(["r", promise, done]),
            Kind::Combinator(c) => {
                let kind = match c.kind {
                    CombKind::All => 0,
                    CombKind::AllSettled => 1,
                    CombKind::Any => 2,
                };
                json!(["cb", kind, c.promise, self.vals(&c.values), c.remaining])
            }
            Kind::RegExp(r) => json!(["re", r.source(), r.flags(), num(r.last_index)]),
            Kind::Date(t) => json!(["d", num(*t)]),
            Kind::Bytes(b) => json!(["y", b.store, b.start, b.len, b.buffer, b.elem.code()]),
            Kind::Storage(data) => json!(["st", bytes_hex(data)]),
            // Hexadecimal converts in linear time either way; decimal is quadratic for large values.
            Kind::BigInt(n) => json!(["bi", n.to_big().to_str_radix(16)]),
            #[cfg(feature = "labels")]
            Kind::Labeled { value, set } => json!(["lb", self.val(value), set]),
            #[cfg(feature = "labels")]
            Kind::LabeledText(t) => {
                let parts: Vec<J> = t
                    .parts
                    .iter()
                    .map(|p| json!([p.start, p.end, p.set]))
                    .collect();
                json!(["lt", self.val(&t.value), t.set, parts])
            }
            #[cfg(feature = "labels")]
            Kind::LabeledFrom(f) => {
                let inputs: Vec<J> = f
                    .inputs
                    .iter()
                    .map(|(v, set)| json!([self.val(v), set]))
                    .collect();
                json!(["lf", self.val(&f.value), f.set, &*f.op, inputs])
            }
            Kind::TextDecoder(d) => {
                json!(["td", d.fatal, d.ignore_bom, bytes_hex(&d.queued), d.seen])
            }
            Kind::IterHelper(h) => {
                use crate::builtins::iterator::{HelperOp, HelperState};
                let op = match &h.op {
                    HelperOp::Wrap => json!(["wrap"]),
                    HelperOp::Map(f) => json!(["map", self.val(f)]),
                    HelperOp::Filter(f) => json!(["filter", self.val(f)]),
                    HelperOp::Take(n) => json!(["take", num(*n)]),
                    HelperOp::Drop(n) => json!(["drop", num(*n)]),
                    HelperOp::FlatMap(f, inner) => json!([
                        "flatmap",
                        self.val(f),
                        inner.map_or(J::Null, |(a, b)| json!([self.val(&a), self.val(&b)]))
                    ]),
                    #[cfg(feature = "labels")]
                    HelperOp::Label(set) => json!(["label", set]),
                };
                let state = match h.state {
                    HelperState::Start => 0,
                    HelperState::Suspended => 1,
                    HelperState::Running => 2,
                    HelperState::Done => 3,
                };
                json!([
                    "ih",
                    self.val(&h.iter),
                    self.val(&h.next),
                    op,
                    num(h.counter),
                    state,
                    self.val(&h.site)
                ])
            }
            Kind::Url(u) => json!(["url", u.url.as_str(), u.params]),
            Kind::SearchParams(p) => json!(["sp", p.list, opt_id(p.url)]),
            Kind::Headers(h) => json!(["h", h.list]),
            Kind::AsyncGenerator(a) => {
                let phase = match a.phase {
                    AsyncPhase::Start => 0,
                    AsyncPhase::Yield => 1,
                    AsyncPhase::Executing => 2,
                    AsyncPhase::AwaitingReturn => 3,
                    AsyncPhase::Completed => 4,
                };
                let queue: Vec<J> = a
                    .queue
                    .iter()
                    .map(|r| json!([r.kind, self.val(&r.value), r.promise]))
                    .collect();
                json!(["ag", self.gen_state(&a.state)?, phase, queue])
            }
            Kind::AsyncFromSync { sync, next } => json!(["afs", sync, self.slot(next)]),
            Kind::Accessor(a) => {
                json!(["acc", self.val(&a.get.get()), self.val(&a.set.get())])
            }
        })
    }

    fn proto(&self, p: &Arc<crate::bytecode::FuncProto>) -> R<usize> {
        self.protos
            .get(&(Arc::as_ptr(p) as usize))
            .copied()
            .ok_or_else(|| {
                SnapshotError::new("The run can't be suspended: a function is not this run's code.")
            })
    }

    fn gen_state(&self, g: &GenState) -> R<J> {
        Ok(match g {
            GenState::Done => json!(["done"]),
            GenState::Suspended(s) => json!(["susp", self.saved(s)?]),
            GenState::Running(s) => json!(["run", self.saved(s)?]),
        })
    }

    fn saved(&self, s: &SavedFrame) -> R<J> {
        let frame = match &s.frame {
            Some(f) => self.frame(f)?,
            None => J::Null,
        };
        let mut out = json!([
            frame,
            s.stack
                .iter()
                .map(|slot| self.slot(slot))
                .collect::<Vec<_>>(),
            s.handlers.iter().map(handler).collect::<Vec<_>>(),
            s.started
        ]);
        if !s.above.is_empty()
            && let J::Array(items) = &mut out
        {
            items.push(J::Array(
                s.above
                    .iter()
                    .map(|f| self.frame(f))
                    .collect::<R<Vec<_>>>()?,
            ));
            if !s.splits.is_empty() {
                items.push(json!(s.splits));
            }
        }
        Ok(out)
    }

    fn frame(&self, f: &Frame) -> R<J> {
        let kind = match f.kind {
            FrameKind::Normal => json!(["n"]),
            FrameKind::Native(op, sub) => json!(["x", op.code(), sub]),
            FrameKind::Async(c) => json!(["a", c]),
            FrameKind::Generator(g, r) => {
                let r = match r {
                    Resume::Iter => json!("i"),
                    Resume::Delegate => json!("d"),
                    Resume::Collect(a) => json!(["c", a]),
                    Resume::Result => json!("r"),
                    Resume::Native => json!("x"),
                };
                json!(["g", g, r])
            }
        };
        // A native frame's code is not the program's: its step function is in its mode.
        let proto = match f.kind {
            FrameKind::Native(..) => 0,
            _ => self.proto(&f.func)?,
        };
        Ok(json!([
            proto,
            f.pc,
            f.base,
            f.upvals.to_vec(),
            f.hbase,
            self.vals(&f.extra),
            f.argc,
            kind,
            f.is_base,
            f.yield_pc
        ]))
    }

    fn coroutine(&self, c: &Coroutine) -> R<J> {
        let saved = match &c.saved {
            Some(s) => self.saved(s)?,
            None => J::Null,
        };
        Ok(json!([saved, opt_id(c.promise)]))
    }

    fn job(&self, j: &Job) -> J {
        match j {
            Job::Reaction {
                reaction,
                value,
                thrown: t,
                ok,
            } => {
                let o = if *ok {
                    Ok(value.get())
                } else {
                    Err(value.get())
                };
                json!(["r", self.reaction(reaction), self.outcome(&o), thrown(t)])
            }
            Job::Thenable {
                promise,
                thenable,
                then,
            } => json!([
                "t",
                promise,
                self.val(&thenable.get()),
                self.val(&then.get())
            ]),
        }
    }

    fn settlement(&self, p: Id, s: &Settlement) -> R<J> {
        Ok(match s {
            Settlement::Undefined => json!([p, "undef"]),
            Settlement::Failure(f) => {
                let (kind, message, suggestions) = f.parts();
                json!([p, "fail", kind.name(), text(message), texts(suggestions)])
            }
            Settlement::Lost(message, site) => json!([p, "lost", message, call_site(site)]),
            Settlement::Host(h) => {
                let Settled {
                    result,
                    label,
                    owner,
                    site,
                } = h.as_ref();
                let (ok, v) = match &**result {
                    Ok(v) => (true, v),
                    Err(v) => (false, v),
                };
                let hooks = owner.as_deref().and_then(|o| self.vm.host.hooks(o));
                let encoded = match (hooks, owner) {
                    (Some(hooks), Some(owner)) if ok && has_functions(v) => {
                        Some(encode(&hooks, owner, v)?)
                    }
                    _ => None,
                };
                let (hooked, data) = (encoded.is_some(), encoded.as_ref().unwrap_or(v));
                // The reference saves a value with no data form (a live response) as a `Lost`, which can't cross into
                // the program once the run resumes: the call fails there, at the place that names it.
                if ok && let Some(at_label) = lost_path(data, label) {
                    let message =
                        format!("{at_label} produced a Lost, which the program cannot hold.");
                    return Ok(json!([p, "lost", message, call_site(site)]));
                }
                json!([
                    p,
                    "host",
                    ok,
                    label,
                    owner,
                    hooked,
                    self.host_value(data),
                    call_site(site)
                ])
            }
            Settlement::Interrupted => json!([p, "interrupted"]),
        })
    }
}

/// What a host function's `snapshot` hooks save of a value it returned: plain data, or why they can't.
fn encode(hooks: &crate::SnapshotHooks, owner: &str, v: &HostValue) -> R<HostValue> {
    let data = (hooks.encode)(v).map_err(|e| {
        SnapshotError::new(format!(
            "The host function {owner} couldn't save a value it returned: {}",
            e.message
        ))
    })?;
    if !plain(&data) {
        return Err(SnapshotError::new(format!(
            "The host function {owner} couldn't save a value it returned: it gave data that isn't plain."
        )));
    }
    Ok(data)
}

/// An argument a resumed call can be given again: anything but a function.
fn plain_arg(v: &HostValue) -> bool {
    let mut fns = Vec::new();
    collect_functions(v, &mut fns);
    fns.is_empty()
        && !matches!(
            v,
            HostValue::Durable(_) | HostValue::Namespace(_) | HostValue::Response(_)
        )
        && !host_has_token(v)
}

/// Iteratively checks whether `root` or any nested value (including `HostValue::Located`
/// cause/fields) holds a [`HostValue::Token`].
fn host_has_token(root: &HostValue) -> bool {
    let mut stack = vec![root];
    while let Some(v) = stack.pop() {
        match v {
            HostValue::Token(_) => return true,
            HostValue::Array(items) => stack.extend(items.iter().flatten()),
            HostValue::Object(fields) => stack.extend(fields.iter().map(|(_, v)| v)),
            HostValue::Map(entries) => {
                for (k, v) in entries {
                    stack.push(k);
                    stack.push(v);
                }
            }
            HostValue::Set(items) => stack.extend(items.iter()),
            HostValue::Error(e) | HostValue::Located(e) => {
                if let Some(c) = e.cause.as_deref() {
                    stack.push(c);
                }
                stack.extend(e.fields.iter().map(|(_, v)| v));
            }
            HostValue::Function(f) => stack.extend(f.properties.iter().map(|(_, v)| v)),
            HostValue::Durable(f) => stack.extend(f.properties.iter().map(|(_, v)| v)),
            #[cfg(feature = "labels")]
            HostValue::Labeled(l) => stack.push(l.value()),
            _ => {}
        }
    }
    false
}

/// Computes `(live_objs, live_cells)` reachable from `vm`'s roots so unreachable dead heap/cell
/// slots holding discarded temporary tokens do not falsely block snapshotting.
fn reachable_masks(vm: &Vm) -> (Vec<bool>, Vec<bool>) {
    use crate::reach::Ref;
    let mut objects = vec![false; vm.heap.len()];
    let mut cells = vec![false; vm.cells.len()];
    let mut work: Vec<Id> = Vec::new();
    let mut see = |r: Ref, work: &mut Vec<Id>| match r {
        Ref::Obj(id) => {
            if let Some(seen) = objects.get_mut(id as usize)
                && !*seen
            {
                *seen = true;
                work.push(id);
            }
        }
        Ref::Cell(c) => {
            if let Some(seen) = cells.get_mut(c as usize)
                && !*seen
            {
                *seen = true;
                let obj = match vm.cells[c as usize].get() {
                    Value::Obj(id) => Some(id),
                    Value::Big(id) if crate::builtins::bigint::on_heap(id) => Some(id),
                    #[cfg(feature = "labels")]
                    Value::Lbl(id) => Some(id),
                    _ => None,
                };
                if let Some(id) = obj
                    && let Some(seen) = objects.get_mut(id as usize)
                    && !*seen
                {
                    *seen = true;
                    work.push(id);
                }
            }
        }
        Ref::Str(_) | Ref::Atom(_) | Ref::Shape(_) => {}
    };
    crate::reach::roots(vm, &mut |r| see(r, &mut work));
    while let Some(id) = work.pop() {
        let o = &vm.heap[id as usize];
        let mut found = Vec::new();
        crate::reach::head(o, &mut |r| found.push(r));
        crate::reach::bulk_of::<false>(o, &vm.shapes, 0, usize::MAX, &mut |r| found.push(r));
        for r in found {
            see(r, &mut work);
        }
    }
    (objects, cells)
}

fn handler(h: &Handler) -> J {
    json!([h.pc, h.sp])
}

fn iter_kind(k: IterKind) -> u8 {
    match k {
        IterKind::Keys => 0,
        IterKind::Values => 1,
        IterKind::Entries => 2,
    }
}

fn bytes_hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

fn hex_bytes(s: &str) -> R<Vec<u8>> {
    if !s.is_ascii() || !s.len().is_multiple_of(2) {
        return Err(invalid("a byte string is not hex."));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| invalid("a byte string is not hex."))
        })
        .collect()
}

/// Each object of a fresh run's base, encoded, to see which ones the run changed.
fn baseline(vm: &Vm, code: &str, typescript: bool) -> R<Vec<J>> {
    let mut atoms = crate::strings::Strings::fresh();
    let program = crate::run::compile(code, typescript, &mut atoms, code.len())
        .map_err(|e| SnapshotError::new(e.message))?;
    let h = &vm.host;
    let mut host = host::RunHost::new(
        h.globals.clone(),
        h.modules.clone(),
        h.translate,
        h.run.clone(),
    );
    host.extra = h.extra.clone();
    #[cfg(feature = "labels")]
    host.set_labels(h.label_hook(), h.derivations());
    // A boot run's base starts from the boot image, as the run did.
    if let Some(boot) = vm.host.boot() {
        let (fresh, _, _) = crate::run::init_boot_vm(host, *vm.limits, boot, &program, &atoms)
            .map_err(SnapshotError::new)?;
        let mut enc = Enc {
            protos: fresh
                .protos
                .iter()
                .enumerate()
                .map(|(i, p)| (Arc::as_ptr(p) as usize, i))
                .collect(),
            vm: &fresh,
            natives: natives(),
            has_token: std::cell::Cell::new(false),
            scrub_dead: std::cell::Cell::new(false),
        };
        return fresh.heap.iter().map(|o| enc.obj(o)).collect::<R<Vec<_>>>();
    }
    let mut fresh = Vm::new(host, *vm.limits, atoms);
    fresh.setup();
    crate::builtins::ensure_program(&mut fresh, &program);
    host::install(&mut fresh, &program.globals);
    let mut enc = Enc {
        vm: &fresh,
        natives: natives(),
        protos: FxHashMap::default(),
        has_token: std::cell::Cell::new(false),
        scrub_dead: std::cell::Cell::new(false),
    };
    fresh.heap.iter().map(|o| enc.obj(o)).collect()
}

// ---------- host values ----------

fn has_functions(v: &HostValue) -> bool {
    let mut out = Vec::new();
    collect_functions(v, &mut out);
    !out.is_empty()
}

/// The functions of a host value, in the order the VM wraps them when it copies the value in.
fn collect_functions(v: &HostValue, out: &mut Vec<HostFunction>) {
    match v {
        HostValue::Function(f) => {
            out.push(f.clone());
            f.properties
                .iter()
                .for_each(|(_, i)| collect_functions(i, out));
        }
        HostValue::Array(items) => items
            .iter()
            .flatten()
            .for_each(|i| collect_functions(i, out)),
        HostValue::Object(fields) => fields.iter().for_each(|(_, i)| collect_functions(i, out)),
        HostValue::Map(entries) => entries.iter().for_each(|(k, i)| {
            collect_functions(k, out);
            collect_functions(i, out);
        }),
        HostValue::Set(items) => items.iter().for_each(|i| collect_functions(i, out)),
        // An error's own functions are dropped when it crosses; only its cause can hold some.
        HostValue::Error(e) | HostValue::Located(e) => {
            if let Some(c) = &e.cause {
                collect_functions(c, out);
            }
        }
        #[cfg(feature = "labels")]
        HostValue::Labeled(l) => collect_functions(l.value(), out),
        _ => {}
    }
}

/// Plain data, as `snapshot.encode` must return: JSON values and bytes.
fn plain(v: &HostValue) -> bool {
    match v {
        HostValue::Null
        | HostValue::Bool(_)
        | HostValue::Number(_)
        | HostValue::String(_)
        | HostValue::Bytes(_) => true,
        HostValue::Array(items) => items.iter().all(|i| i.as_ref().is_some_and(plain)),
        HostValue::Object(fields) => fields.iter().all(|(_, i)| plain(i)),
        _ => false,
    }
}

/// A host value as saved: `["hv", node, ...]`, its nodes in preorder, where a container's node says how many children
/// follow (an object's and an error's fields each as its key, then its value). It is one level of JSON however deep the
/// value is, so reading it back neither recurses nor meets the JSON reader's nesting limit (see `host_value_from`), and
/// it is made without recursing, as a call's result is the host's and may nest at any depth until the program takes it.
#[cfg(test)]
fn host_value(v: &HostValue) -> J {
    host_value_checked(v, None)
}

fn host_value_checked<'v>(v: &'v HostValue, has_token: Option<&std::cell::Cell<bool>>) -> J {
    enum Next<'v> {
        Value(&'v HostValue),
        Key(&'v crate::HostString),
        Hole,
    }
    let mut nodes = vec![J::from("hv")];
    let mut next = vec![Next::Value(v)];
    while let Some(n) = next.pop() {
        let v = match n {
            Next::Value(v) => v,
            Next::Key(k) => {
                nodes.push(text(k));
                continue;
            }
            Next::Hole => {
                nodes.push(hole_node());
                continue;
            }
        };
        let first = next.len();
        let fields = |fields: &'v [(crate::HostString, HostValue)]| {
            fields
                .iter()
                .flat_map(|(k, v)| [Next::Key(k), Next::Value(v)])
        };
        match v {
            HostValue::Array(items) => {
                nodes.push(count_node("a", items.len()));
                next.extend(
                    items
                        .iter()
                        .map(|i| i.as_ref().map_or(Next::Hole, Next::Value)),
                );
            }
            HostValue::Object(f) => {
                nodes.push(count_node("o", f.len()));
                next.extend(fields(f));
            }
            HostValue::Map(entries) => {
                nodes.push(count_node("m", entries.len()));
                next.extend(
                    entries
                        .iter()
                        .flat_map(|(k, v)| [Next::Value(k), Next::Value(v)]),
                );
            }
            HostValue::Set(items) => {
                nodes.push(count_node("set", items.len()));
                next.extend(items.iter().map(Next::Value));
            }
            HostValue::Error(e) => {
                nodes.push(error_node(e));
                next.extend(e.cause.as_deref().map(Next::Value));
                next.extend(fields(&e.fields));
            }
            HostValue::Located(e) => {
                if let Some(flag) = has_token
                    && (e.cause.as_deref().is_some_and(host_has_token)
                        || e.fields.iter().any(|(_, fv)| host_has_token(fv)))
                {
                    flag.set(true);
                }
                nodes.push(scalar_node(v));
            }
            #[cfg(feature = "labels")]
            HostValue::Labeled(l) => {
                nodes.push(labels_node(l.labels(), l.parts()));
                next.push(Next::Value(l.value()));
            }
            _ => {
                if matches!(v, HostValue::Token(_))
                    && let Some(flag) = has_token
                {
                    flag.set(true);
                }
                nodes.push(scalar_node(v));
            }
        }
        next[first..].reverse();
    }
    J::Array(nodes)
}

#[inline(never)]
fn count_node(tag: &str, n: usize) -> J {
    json!([tag, n])
}

/// A saved labeled host value's parts (`labels_node`): in order and apart, each with labels, all of them `labels`'
/// and together all of them, no more than a run makes.
#[cfg(feature = "labels")]
fn host_parts_from(node: &J, labels: &crate::Labels) -> R<Vec<crate::LabeledPart>> {
    let out_of_place = || invalid("a labeled part of text is out of place.");
    let Some(list) = node.get(2) else {
        return Ok(Vec::new());
    };
    let list = list
        .as_array()
        .ok_or_else(|| invalid("labeled parts are not a list."))?;
    if list.len() > crate::label_vm::MAX_TEXT_PARTS {
        return Err(invalid("labeled text has more parts than a run makes."));
    }
    let mut parts: Vec<crate::LabeledPart> = Vec::with_capacity(list.len());
    let mut all = crate::Labels::default();
    for p in list {
        let part = crate::LabeledPart {
            start: usize_(at(p, 0)?)?,
            end: usize_(at(p, 1)?)?,
            labels: labels_from(at(p, 2)?)?,
        };
        if part.end < part.start || parts.last().is_some_and(|q| part.start < q.end) {
            return Err(out_of_place());
        }
        if part.labels.is_empty() || part.labels.iter().any(|l| !labels.contains(l.as_str())) {
            return Err(invalid("a labeled part's labels aren't its text's."));
        }
        all = all.union(&part.labels);
        parts.push(part);
    }
    if !parts.is_empty() && all.len() != labels.len() {
        return Err(invalid("labeled text's parts don't carry its labels."));
    }
    Ok(parts)
}

/// A labeled host value's labels, before its value.
#[cfg(feature = "labels")]
#[inline(never)]
fn labels_node(labels: &crate::Labels, parts: &[crate::LabeledPart]) -> J {
    if parts.is_empty() {
        return json!(["lab", labels_json(labels)]);
    }
    let parts: Vec<J> = parts
        .iter()
        .map(|p| json!([p.start, p.end, labels_json(&p.labels)]))
        .collect();
    json!(["lab", labels_json(labels), parts])
}

#[cfg(feature = "labels")]
pub(crate) fn labels_json(labels: &crate::Labels) -> J {
    J::Array(labels.iter().map(|l| J::from(l.as_str())).collect())
}

#[cfg(feature = "labels")]
pub(crate) fn labels_from(j: &J) -> R<crate::Labels> {
    let items = j
        .as_array()
        .ok_or_else(|| invalid("a label set is not a list."))?;
    let mut out = Vec::with_capacity(items.len());
    for l in items {
        out.push(crate::Label::new(string(l)?));
    }
    Ok(crate::Labels::new(out))
}

#[inline(never)]
fn hole_node() -> J {
    json!(["hole"])
}

#[inline(never)]
fn error_node(e: &HostError) -> J {
    json!([
        "e",
        text(&e.name),
        text(&e.message),
        e.cause.is_some(),
        e.fields.len()
    ])
}

/// The node of a host value that holds no others.
#[inline(never)]
fn scalar_node(v: &HostValue) -> J {
    match v {
        HostValue::Undefined | HostValue::Interrupt => json!(["u"]),
        HostValue::Null => J::Null,
        HostValue::Bool(b) => J::Bool(*b),
        HostValue::Number(n) => json!(["n", num(*n)]),
        HostValue::String(s) => text(s),
        HostValue::Function(f) => json!(["f", f.name(), f.length]),
        HostValue::Durable(_) | HostValue::Namespace(_) => json!(["f", "", 0]),
        HostValue::FunctionMarker => json!(["fm"]),
        HostValue::Failure(f) => json!(["fail", f.kind, text(&f.message), texts(&f.suggestions)]),
        HostValue::Located(e) => json!(["loc", text(&e.name), text(&e.message)]),
        HostValue::Date(t) => json!(["date", num(*t)]),
        HostValue::RegExp { source, flags } => json!(["re", text(source), flags]),
        HostValue::Url(href) => json!(["url", href]),
        HostValue::SearchParams(pairs) => json!(["sp", pairs]),
        HostValue::Headers(entries) => json!(["hd", entries]),
        HostValue::Bytes(b) => json!(["u8", bytes_hex(b)]),
        HostValue::Buffer(b) => json!(["buf", bytes_hex(b)]),
        HostValue::TypedArray(t) => json!(["ta", t.kind.code(), bytes_hex(&t.to_vec())]),
        HostValue::Response(_) => json!(["resp"]),
        HostValue::Token(_) => json!(["tok"]),
        HostValue::Array(_)
        | HostValue::Object(_)
        | HostValue::Map(_)
        | HostValue::Set(_)
        | HostValue::Error(_) => J::Null,
        #[cfg(feature = "labels")]
        HostValue::Labeled(_) => J::Null,
    }
}

/// Where a host value holds a live response, named as the reference names what crosses: `label.key` in an object,
/// `label[i]` in an array, `label` in a Map or Set. It looks without recursing, as the host's value may nest at any
/// depth until the program takes it.
fn lost_path(v: &HostValue, label: &str) -> Option<String> {
    enum Step<'v> {
        Index(usize),
        Key(&'v crate::HostString),
        Within,
    }
    // What is left to look in, depth first in order: each value with how deep it is and the step to it.
    let mut next = vec![(v, 0, Step::Within)];
    let mut path = Vec::new();
    while let Some((v, depth, step)) = next.pop() {
        path.truncate(depth);
        path.push(step);
        let first = next.len();
        match v {
            HostValue::Response(_) => {
                let mut named = label.to_owned();
                for step in &path {
                    match step {
                        Step::Index(i) => named.push_str(&format!("[{i}]")),
                        Step::Key(k) => named.push_str(&format!(".{}", k.to_string_lossy())),
                        Step::Within => {}
                    }
                }
                return Some(named);
            }
            HostValue::Array(items) => next.extend(
                items
                    .iter()
                    .enumerate()
                    .filter_map(|(i, item)| Some((item.as_ref()?, depth + 1, Step::Index(i)))),
            ),
            HostValue::Object(fields) => {
                next.extend(fields.iter().map(|(k, v)| (v, depth + 1, Step::Key(k))));
            }
            HostValue::Map(entries) => {
                for (k, v) in entries {
                    next.push((k, depth + 1, Step::Within));
                    next.push((v, depth + 1, Step::Within));
                }
            }
            HostValue::Set(items) => {
                next.extend(items.iter().map(|i| (i, depth + 1, Step::Within)))
            }
            _ => {}
        }
        next[first..].reverse();
    }
    None
}

/// How deep metadata is saved as plain JSON, well within the JSON reader's nesting limit of 128.
const FLAT_METADATA: usize = 64;

/// Whether data has containers with something in them nested more than `n` levels deep, looking no deeper.
fn nested_past(d: &crate::Data, n: usize) -> bool {
    use crate::Data;
    match d {
        Data::Array(items) if !items.is_empty() => {
            n == 0 || items.iter().any(|i| nested_past(i, n - 1))
        }
        Data::Object(fields) if !fields.is_empty() => {
            n == 0 || fields.iter().any(|(_, v)| nested_past(v, n - 1))
        }
        _ => false,
    }
}

/// Data as saved: the nodes `host_value` writes for `d.to_host()`, made without recursing, so data of any depth (a
/// run's metadata, a durable call's data, which the host makes) saves on any stack; `data_from` reads it back.
fn data_value(d: &crate::Data) -> J {
    use crate::Data;
    enum Next<'d> {
        Key(&'d crate::HostString),
        Data(&'d Data),
    }
    let mut nodes = vec![J::from("hv")];
    let mut next = vec![Next::Data(d)];
    while let Some(n) = next.pop() {
        match n {
            Next::Key(k) => nodes.push(text(k)),
            Next::Data(Data::Array(items)) => {
                nodes.push(count_node("a", items.len()));
                next.extend(items.iter().rev().map(Next::Data));
            }
            Next::Data(Data::Object(fields)) => {
                nodes.push(count_node("o", fields.len()));
                for (k, v) in fields.iter().rev() {
                    next.push(Next::Data(v));
                    next.push(Next::Key(k));
                }
            }
            Next::Data(d) => nodes.push(scalar_node(&d.to_host())),
        }
    }
    J::Array(nodes)
}

/// Data back from `data_value`, as `Data::from_host` reads the host value, without recursing or a depth limit.
fn data_from(j: &J) -> R<crate::Data> {
    use crate::Data;
    enum Open {
        Array(Vec<Data>, usize),
        Object(
            Vec<(crate::HostString, Data)>,
            Option<crate::HostString>,
            usize,
        ),
    }
    let malformed = || invalid("a host value is malformed.");
    let mut nodes = match j {
        J::Array(a) if a.first().and_then(J::as_str) == Some("hv") => a[1..].iter(),
        _ => return Err(malformed()),
    };
    let mut open: Vec<Open> = Vec::new();
    loop {
        let node = nodes.next().ok_or_else(malformed)?;
        if let Some(Open::Object(_, key @ None, _)) = open.last_mut() {
            *key = Some(text_from(node)?);
            continue;
        }
        let tag = node.as_array().and_then(|a| a.first()).and_then(J::as_str);
        let mut done = match tag {
            Some("a" | "o") => match uint(at(node, 1)?)? as usize {
                0 if tag == Some("a") => Data::Array(Vec::new()),
                0 => Data::Object(Vec::new()),
                n => {
                    open.push(match tag {
                        Some("a") => Open::Array(Vec::new(), n),
                        _ => Open::Object(Vec::new(), None, n),
                    });
                    continue;
                }
            },
            Some("m" | "set" | "e" | "hole") => return Err(malformed()),
            _ => Data::from_host(&host_scalar(node)?),
        };
        // The data is complete: it goes into what holds it, which may be complete in turn.
        loop {
            let left = match open.last_mut() {
                None if nodes.next().is_none() => return Ok(done),
                None => return Err(malformed()),
                Some(Open::Array(items, n)) => {
                    items.push(done);
                    *n -= 1;
                    *n
                }
                Some(Open::Object(fields, key, n)) => {
                    fields.push((key.take().ok_or_else(malformed)?, done));
                    *n -= 1;
                    *n
                }
            };
            if left > 0 {
                break;
            }
            done = match open.pop() {
                Some(Open::Array(items, _)) => Data::Array(items),
                Some(Open::Object(fields, ..)) => Data::Object(fields),
                None => return Err(malformed()),
            };
        }
    }
}

/// Whether data's strings and keys are all well formed, so plain JSON holds it exactly.
fn well_formed(d: &crate::Data) -> bool {
    use crate::Data;
    match d {
        Data::String(s) => s.is_well_formed(),
        Data::Array(items) => items.iter().all(well_formed),
        Data::Object(fields) => fields
            .iter()
            .all(|(k, v)| k.is_well_formed() && well_formed(v)),
        _ => true,
    }
}

/// A host string as saved: JSON text when well formed, else its UTF-16 code units.
fn text(s: &crate::HostString) -> J {
    match s.as_str() {
        Some(s) => J::from(s),
        None => json!(["s16", s.to_utf16()]),
    }
}

fn texts(list: &[crate::HostString]) -> J {
    J::Array(list.iter().map(text).collect())
}

fn texts_from(j: &J) -> R<Vec<crate::HostString>> {
    j.as_array()
        .ok_or_else(|| invalid("a list of strings is not a list."))?
        .iter()
        .map(text_from)
        .collect()
}

fn text_from(j: &J) -> R<crate::HostString> {
    match j {
        J::String(s) => Ok(s.into()),
        J::Array(a) if a.first().and_then(J::as_str) == Some("s16") => {
            let units = list(a.get(1))?
                .iter()
                .map(|u| u.as_u64().and_then(|u| u16::try_from(u).ok()))
                .collect::<Option<Vec<u16>>>()
                .ok_or_else(|| invalid("a string's code units are malformed."))?;
            Ok(crate::HostString::from_utf16(&units))
        }
        _ => Err(invalid("a string is malformed.")),
    }
}

/// A container `host_value_from` is filling: what it holds so far, and how many children it still takes.
enum Open {
    Array(Vec<Option<HostValue>>, usize),
    /// An object, with the key its next value goes under once read.
    Object(
        Vec<(crate::HostString, HostValue)>,
        Option<crate::HostString>,
        usize,
    ),
    /// A Map, with the key its next value goes under once read.
    Map(Vec<(HostValue, HostValue)>, Option<HostValue>, usize),
    Set(Vec<HostValue>, usize),
    /// An error, whether its cause is still to come (it comes first), and the key of its next field once read.
    Error(Box<HostError>, bool, Option<crate::HostString>, usize),
    /// A labeled value's labels, where its parts are, and its value once read.
    #[cfg(feature = "labels")]
    Labeled(crate::Labels, Vec<crate::LabeledPart>, Option<HostValue>),
}

impl Open {
    fn left(&self) -> usize {
        match self {
            Open::Array(_, n) | Open::Object(_, _, n) | Open::Map(_, _, n) | Open::Set(_, n) => *n,
            Open::Error(_, cause, _, n) => *n + usize::from(*cause),
            #[cfg(feature = "labels")]
            Open::Labeled(_, _, v) => usize::from(v.is_none()),
        }
    }

    /// Whether its next node is a key, which is text rather than a value.
    fn wants_key(&self) -> bool {
        matches!(
            self,
            Open::Object(_, None, _) | Open::Error(_, false, None, _)
        )
    }

    fn key(&mut self, k: crate::HostString) {
        if let Open::Object(_, key, _) | Open::Error(_, _, key, _) = self {
            *key = Some(k);
        }
    }

    /// Takes its next child, which only an array's may be a hole (`None`).
    fn take(&mut self, v: Option<HostValue>) -> R<()> {
        let hole = || invalid("a host value has a hole outside an array.");
        match self {
            Open::Array(items, n) => {
                items.push(v);
                *n -= 1;
            }
            Open::Object(fields, key, n) => {
                fields.push((key.take().ok_or_else(hole)?, v.ok_or_else(hole)?));
                *n -= 1;
            }
            Open::Map(entries, key, n) => {
                let v = v.ok_or_else(hole)?;
                match key.take() {
                    None => *key = Some(v),
                    Some(k) => {
                        entries.push((k, v));
                        *n -= 1;
                    }
                }
            }
            Open::Set(items, n) => {
                items.push(v.ok_or_else(hole)?);
                *n -= 1;
            }
            Open::Error(e, cause, key, n) => {
                let v = v.ok_or_else(hole)?;
                if std::mem::take(cause) {
                    e.cause = Some(Box::new(v));
                } else {
                    e.fields.push((key.take().ok_or_else(hole)?, v));
                    *n -= 1;
                }
            }
            #[cfg(feature = "labels")]
            Open::Labeled(_, _, inner) => *inner = Some(v.ok_or_else(hole)?),
        }
        Ok(())
    }

    fn close(self) -> R<HostValue> {
        Ok(match self {
            Open::Array(items, _) => HostValue::Array(items),
            Open::Object(fields, ..) => HostValue::Object(fields),
            Open::Map(entries, ..) => HostValue::Map(entries),
            Open::Set(items, _) => HostValue::Set(items),
            Open::Error(e, ..) => HostValue::Error(e),
            #[cfg(feature = "labels")]
            Open::Labeled(labels, parts, v) => {
                let v = v.unwrap_or_default();
                // Parts are of text, and inside it.
                if let Some(last) = parts.last() {
                    let HostValue::String(s) = &v else {
                        return Err(invalid("labeled parts are on a value that isn't text."));
                    };
                    if last.end > s.to_utf16().len() {
                        return Err(invalid("a labeled part of text is out of place."));
                    }
                }
                v.labeled(labels).with_parts(parts)
            }
        })
    }
}

/// A saved host value back (see `host_value`), without recursing. One nested deeper than any value a run may cross
/// (`MAX_VALUE_DEPTH_LIMIT`) is refused, as using it would recurse that deep.
fn host_value_from(j: &J) -> R<HostValue> {
    host_value_within(j, crate::MAX_VALUE_DEPTH_LIMIT)
}

/// A saved host value back, refused when nested more than `deepest` levels.
fn host_value_within(j: &J, deepest: usize) -> R<HostValue> {
    let malformed = || invalid("a host value is malformed.");
    let mut nodes = match j {
        J::Array(a) if a.first().and_then(J::as_str) == Some("hv") => a[1..].iter(),
        _ => return Err(malformed()),
    };
    let mut open: Vec<Open> = Vec::new();
    loop {
        let node = nodes.next().ok_or_else(malformed)?;
        if let Some(top) = open.last_mut()
            && top.wants_key()
        {
            top.key(text_from(node)?);
            continue;
        }
        let count = |i: usize| uint(at(node, i)?).map(|n| n as usize);
        let tag = node.as_array().and_then(|a| a.first()).and_then(J::as_str);
        let opened = match tag {
            Some("a") => Some(Open::Array(Vec::new(), count(1)?)),
            Some("o") => Some(Open::Object(Vec::new(), None, count(1)?)),
            Some("m") => Some(Open::Map(Vec::new(), None, count(1)?)),
            Some("set") => Some(Open::Set(Vec::new(), count(1)?)),
            #[cfg(feature = "labels")]
            Some("lab") => {
                let labels = labels_from(at(node, 1)?)?;
                Some(Open::Labeled(
                    labels.clone(),
                    host_parts_from(node, &labels)?,
                    None,
                ))
            }
            Some("e") => {
                let error = HostError {
                    name: text_from(at(node, 1)?)?,
                    message: text_from(at(node, 2)?)?,
                    cause: None,
                    fields: Vec::new(),
                };
                Some(Open::Error(
                    Box::new(error),
                    boolean(at(node, 3)?)?,
                    None,
                    count(4)?,
                ))
            }
            _ => None,
        };
        let mut done = match opened {
            Some(o) if o.left() > 0 => {
                if open.len() >= deepest {
                    return Err(invalid("a host value is nested too deeply."));
                }
                open.push(o);
                continue;
            }
            Some(o) => Some(o.close()?),
            None if tag == Some("hole") => None,
            None => Some(host_scalar(node)?),
        };
        // The value is complete: it goes into what holds it, which may be complete in turn.
        loop {
            let Some(top) = open.last_mut() else {
                return match (done, nodes.next()) {
                    (Some(v), None) => Ok(v),
                    _ => Err(malformed()),
                };
            };
            top.take(done.take())?;
            if top.left() > 0 {
                break;
            }
            done = open.pop().map(Open::close).transpose()?;
        }
    }
}

/// A host value that holds no others, as `host_value` saved it.
fn host_scalar(j: &J) -> R<HostValue> {
    Ok(match j {
        J::Null => HostValue::Null,
        J::Bool(b) => HostValue::Bool(*b),
        J::String(s) => HostValue::String(s.into()),
        J::Array(a) => match a.first().and_then(J::as_str) {
            Some("s16") => HostValue::String(text_from(j)?),
            Some("u") => HostValue::Undefined,
            Some("fm") => HostValue::FunctionMarker,
            Some("n") => HostValue::Number(unnum(a.get(1).unwrap_or(&J::Null))?),
            Some("f") => HostValue::Function(host::lost_function(
                a.get(1).and_then(J::as_str).unwrap_or(""),
            )),
            Some("fail") => HostValue::Failure(
                crate::Failure::new(string(at(j, 1)?)?, text_from(at(j, 2)?)?)
                    .suggestions(texts_from(at(j, 3)?)?),
            ),
            Some("loc") => HostError::located(text_from(at(j, 1)?)?, text_from(at(j, 2)?)?),
            Some("date") => HostValue::Date(unnum(a.get(1).unwrap_or(&J::Null))?),
            Some("re") => HostValue::RegExp {
                source: text_from(at(j, 1)?)?,
                flags: string(at(j, 2)?)?,
            },
            Some("url") => HostValue::Url(string(at(j, 1)?)?),
            Some("sp") => HostValue::SearchParams(pairs(at(j, 1)?)?),
            Some("hd") => HostValue::Headers(pairs(at(j, 1)?)?),
            Some("u8") => HostValue::Bytes(hex_bytes(&string(at(j, 1)?)?)?),
            Some("ta") => {
                let kind = crate::TypedKind::from_code(uint(at(j, 1)?)?)
                    .ok_or_else(|| invalid("a typed array's kind is unknown."))?;
                let bytes = hex_bytes(&string(at(j, 2)?)?)?;
                HostValue::TypedArray(
                    crate::TypedArray::new(kind, bytes)
                        .ok_or_else(|| invalid("a typed array's bytes are not whole elements."))?,
                )
            }
            Some("buf") => HostValue::Buffer(hex_bytes(&string(at(j, 1)?)?)?),
            // A live response has no data form; a settlement holding one is saved as lost (see `lost_path`).
            Some("resp") => HostValue::Undefined,
            _ => return Err(invalid("a host value has an unknown tag.")),
        },
        J::Number(_) | J::Object(_) => return Err(invalid("a host value is malformed.")),
    })
}

// ---------- decoding helpers ----------

fn at(j: &J, i: usize) -> R<&J> {
    j.as_array()
        .and_then(|a| a.get(i))
        .ok_or_else(|| invalid(format!("an entry lacks field {i}.")))
}

fn list(j: Option<&J>) -> R<&Vec<J>> {
    j.and_then(J::as_array)
        .ok_or_else(|| invalid("a list is missing."))
}

fn field<'j>(j: &'j J, name: &str) -> R<&'j J> {
    j.get(name)
        .ok_or_else(|| invalid(format!("the state lacks {name}.")))
}

fn field_list<'j>(j: &'j J, name: &str) -> R<&'j Vec<J>> {
    field(j, name)?
        .as_array()
        .ok_or_else(|| invalid(format!("{name} is not a list.")))
}

fn uint(j: &J) -> R<u64> {
    j.as_u64()
        .ok_or_else(|| invalid("a count is not a number."))
}

fn u32_(j: &J) -> R<u32> {
    u32::try_from(uint(j)?).map_err(|_| invalid("a count is out of range."))
}

fn usize_(j: &J) -> R<usize> {
    usize::try_from(uint(j)?).map_err(|_| invalid("a count is out of range."))
}

fn boolean(j: &J) -> R<bool> {
    j.as_bool()
        .ok_or_else(|| invalid("a flag is not a boolean."))
}

fn string(j: &J) -> R<String> {
    j.as_str()
        .map(str::to_owned)
        .ok_or_else(|| invalid("a text is not a string."))
}

fn unnum(j: &J) -> R<f64> {
    match j {
        J::Number(n) => n.as_f64().ok_or_else(|| invalid("a number is malformed.")),
        J::String(s) => match s.as_str() {
            "NaN" => Ok(f64::NAN),
            "Inf" => Ok(f64::INFINITY),
            "-Inf" => Ok(f64::NEG_INFINITY),
            "-0" => Ok(-0.0),
            _ => Err(invalid("a number is malformed.")),
        },
        _ => Err(invalid("a number is malformed.")),
    }
}

fn opt_u32(j: &J) -> R<Option<u32>> {
    match j {
        J::Null => Ok(None),
        other => u32_(other).map(Some),
    }
}

fn kind_named(name: &str) -> R<DiagnosticKind> {
    Ok(DiagnosticKind::named(name))
}

// ---------- restore ----------

struct Dec<'p> {
    natives: &'static Natives,
    heap_len: usize,
    bufs_len: usize,
    protos: usize,
    sources: Vec<Arc<crate::bytecode::ModuleSource>>,
    /// The objects that are labeled values: only `"l"` refers to one, and `"l"` to nothing else.
    #[cfg(feature = "labels")]
    labeled: rustc_hash::FxHashSet<u32>,
    _p: std::marker::PhantomData<&'p ()>,
}

impl Dec<'_> {
    fn source_id(&self, j: Option<&J>) -> R<u32> {
        let Some(j) = j else {
            return Ok(0);
        };
        if j.is_null() {
            return Ok(0);
        }
        let id = u32_(j)?;
        if id as usize > self.sources.len() {
            return Err(invalid("a module source index is out of range."));
        }
        Ok(id)
    }

    fn call_site(&self, j: Option<&J>) -> R<Option<crate::bytecode::CallSite>> {
        match j {
            None | Some(J::Null) => Ok(None),
            Some(J::Number(_)) => Ok(Some(crate::bytecode::CallSite::new(u32_(j.unwrap())?, 0))),
            Some(J::Array(_)) => {
                let j = j.unwrap();
                Ok(Some(crate::bytecode::CallSite::new(
                    u32_(at(j, 0)?)?,
                    self.source_id(Some(at(j, 1)?))?,
                )))
            }
            _ => Err(invalid("a call site is malformed.")),
        }
    }

    fn thrown_from(&self, j: Option<&J>) -> R<Option<Box<crate::object::Thrown>>> {
        match j {
            None | Some(J::Null) => Ok(None),
            Some(j) => Ok(Some(Box::new(crate::object::Thrown {
                offset: opt_u32(at(j, 0)?)?,
                source: self.source_id(j.get(2))?,
                trace: trace_from(j.get(1), &self.sources)?,
            }))),
        }
    }
}

impl Dec<'_> {
    fn val(&self, j: &J) -> R<Value> {
        let id = |s: &str| -> R<u32> {
            s[1..]
                .parse::<u32>()
                .map_err(|_| invalid("a value reference is malformed."))
        };
        Ok(match j {
            J::Null => Value::Null,
            J::Bool(b) => Value::Bool(*b),
            J::Number(_) => Value::Num(unnum(j)?),
            J::String(s) => match s.as_str() {
                "u" => Value::Undef,
                "i" => Value::Uninit,
                "NaN" | "Inf" | "-Inf" | "-0" => Value::Num(unnum(j)?),
                t if t.starts_with('s') => {
                    let s = id(t)?;
                    if s as usize >= self.bufs_len {
                        return Err(invalid("a string reference is out of range."));
                    }
                    Value::Str(s)
                }
                t if t.starts_with('o') => {
                    let o = id(t)?;
                    if o as usize >= self.heap_len {
                        return Err(invalid("an object reference is out of range."));
                    }
                    #[cfg(feature = "labels")]
                    if self.labeled.contains(&o) {
                        return Err(invalid("an object reference names a labeled value."));
                    }
                    Value::Obj(o)
                }
                t if t.starts_with('b') => {
                    let b = id(t)?;
                    if crate::builtins::bigint::on_heap(b) && b as usize >= self.heap_len {
                        return Err(invalid("a BigInt reference is out of range."));
                    }
                    Value::Big(b)
                }
                #[cfg(feature = "labels")]
                t if t.starts_with('l') => {
                    let l = id(t)?;
                    if !self.labeled.contains(&l) {
                        return Err(invalid("a labeled value reference names no labeled value."));
                    }
                    Value::Lbl(l)
                }
                t if t.starts_with('y') => {
                    let a = id(t)?;
                    if a > SYM_LAST {
                        return Err(invalid("a symbol is unknown."));
                    }
                    Value::Sym(a)
                }
                _ => return Err(invalid("a value is malformed.")),
            },
            _ => return Err(invalid("a value is malformed.")),
        })
    }

    fn vals(&self, j: &J) -> R<Vec<Value>> {
        j.as_array()
            .ok_or_else(|| invalid("a value list is not a list."))?
            .iter()
            .map(|v| self.val(v))
            .collect()
    }

    fn slot(&self, j: &J) -> R<Slot> {
        Ok(Slot::pack(self.val(j)?))
    }

    fn slots(&self, j: &J) -> R<Vec<Slot>> {
        j.as_array()
            .ok_or_else(|| invalid("a stack is not a list."))?
            .iter()
            .map(|v| self.slot(v))
            .collect()
    }

    fn slot_vals(&self, j: &J) -> R<Vec<Slot>> {
        j.as_array()
            .ok_or_else(|| invalid("a value list is not a list."))?
            .iter()
            .map(|v| self.slot(v))
            .collect()
    }

    fn id(&self, j: &J) -> R<Id> {
        let id = u32_(j)?;
        if id as usize >= self.heap_len {
            return Err(invalid("an object id is out of range."));
        }
        Ok(id)
    }

    fn opt_id(&self, j: &J) -> R<Option<Id>> {
        match j {
            J::Null => Ok(None),
            other => self.id(other).map(Some),
        }
    }

    fn outcome(&self, j: &J) -> R<Result<Value, Value>> {
        let v = self.val(at(j, 1)?)?;
        match at(j, 0)?.as_str() {
            Some("ok") => Ok(Ok(v)),
            Some("err") => Ok(Err(v)),
            _ => Err(invalid("an outcome is malformed.")),
        }
    }

    fn reaction(&self, j: &J) -> R<Reaction> {
        let tag = at(j, 0)?.as_str().unwrap_or("");
        Ok(match tag {
            "then" => Reaction::Then {
                on_ful: Slot::pack(self.val(at(j, 1)?)?),
                on_rej: Slot::pack(self.val(at(j, 2)?)?),
                derived: self.id(at(j, 3)?)?,
            },
            "await" => Reaction::Await(u32_(at(j, 1)?)?),
            "resolve" => Reaction::Resolve(self.id(at(j, 1)?)?),
            "comb" => Reaction::Comb {
                comb: self.id(at(j, 1)?)?,
                index: u32_(at(j, 2)?)?,
            },
            "finally" => Reaction::Finally {
                cleanup: Slot::pack(self.val(at(j, 1)?)?),
                derived: self.id(at(j, 2)?)?,
            },
            "restore" => {
                let derived = self.id(at(j, 1)?)?;
                let (ok, value) = match self.outcome(at(j, 2)?)? {
                    Ok(v) => (true, Slot::pack(v)),
                    Err(e) => (false, Slot::pack(e)),
                };
                Reaction::Restore { derived, value, ok }
            }
            "program" => Reaction::Program,
            "cross" => Reaction::Cross(self.id(at(j, 1)?)?),
            "awaitgen" => Reaction::AwaitGen(self.id(at(j, 1)?)?),
            "genreturn" => Reaction::GenReturn(self.id(at(j, 1)?)?),
            "fromsync" => Reaction::FromSync {
                made: self.id(at(j, 1)?)?,
                done: boolean(at(j, 2)?)?,
                close: self.opt_id(at(j, 3)?)?,
            },
            #[cfg(feature = "labels")]
            "relabel" => Reaction::Relabel {
                target: self.id(at(j, 1)?)?,
                set: u32_(at(j, 2)?)?,
            },
            _ => return Err(invalid(format!("unknown reaction {tag}."))),
        })
    }

    fn handlers(&self, j: &J) -> R<Vec<Handler>> {
        j.as_array()
            .ok_or_else(|| invalid("handlers are not a list."))?
            .iter()
            .map(|h| {
                Ok(Handler {
                    pc: u32_(at(h, 0)?)?,
                    sp: u32_(at(h, 1)?)?,
                })
            })
            .collect()
    }

    fn frame(&self, vm: &Vm, j: &J) -> R<Box<Frame>> {
        let kind = at(j, 7)?;
        let native = at(kind, 0)?.as_str() == Some("x");
        let proto = usize_(at(j, 0)?)?;
        if !native && proto >= self.protos {
            return Err(invalid("a frame's function is not in the program."));
        }
        let func = match native {
            true => vm.native_proto.clone(),
            false => vm.protos[proto].clone(),
        };
        let pc = usize_(at(j, 1)?)?;
        if pc >= func.code.len() {
            return Err(invalid(format!("a frame's pc {pc} is out of range.")));
        }
        let kind = match at(kind, 0)?.as_str() {
            Some("n") => FrameKind::Normal,
            Some("x") => {
                let code = u32_(at(kind, 1)?)?;
                let op = u16::try_from(code)
                    .ok()
                    .and_then(crate::native::NativeOp::from_code)
                    .ok_or_else(|| invalid("a native frame's step is unknown."))?;
                let sub = match kind.get(2) {
                    Some(s) => u16::try_from(u32_(s)?)
                        .map_err(|_| invalid("a native frame's step is unknown."))?,
                    None => 0,
                };
                FrameKind::Native(op, sub)
            }
            Some("a") => FrameKind::Async(u32_(at(kind, 1)?)?),
            Some("g") => {
                let g = self.id(at(kind, 1)?)?;
                let r = at(kind, 2)?;
                let r = match r {
                    J::String(s) if s == "i" => Resume::Iter,
                    J::String(s) if s == "d" => Resume::Delegate,
                    J::String(s) if s == "r" => Resume::Result,
                    J::String(s) if s == "x" => Resume::Native,
                    J::Array(_) => Resume::Collect(self.id(at(r, 1)?)?),
                    _ => return Err(invalid("a generator frame's resume is unknown.")),
                };
                FrameKind::Generator(g, r)
            }
            _ => return Err(invalid("a frame's mode is unknown.")),
        };
        let upvals: Vec<u32> = at(j, 3)?
            .as_array()
            .ok_or_else(|| invalid("a frame's upvalues are not a list."))?
            .iter()
            .map(u32_)
            .collect::<R<_>>()?;
        let upvals = if upvals.is_empty() {
            vm.no_upvals.clone()
        } else {
            upvals.into()
        };
        Ok(Box::new(Frame {
            func,
            pc,
            base: usize_(at(j, 2)?)?,
            upvals,
            hbase: u32_(at(j, 4)?)?,
            extra: self.vals(at(j, 5)?)?.into(),
            argc: u32_(at(j, 6)?)?,
            kind,
            is_base: boolean(at(j, 8)?)?,
            yield_pc: u32_(at(j, 9)?)?,
            depth: 0,
        }))
    }

    fn saved(&self, vm: &Vm, j: &J) -> R<Box<SavedFrame>> {
        let frame = match at(j, 0)? {
            J::Null => None,
            f => Some(self.frame(vm, f)?),
        };
        let above = match j.get(4) {
            Some(J::Array(items)) => items
                .iter()
                .map(|f| self.frame(vm, f))
                .collect::<R<Vec<_>>>()?,
            _ => Vec::new(),
        };
        let splits = match j.get(5) {
            Some(J::Array(items)) => items
                .iter()
                .map(|s| Ok((u32_(at(s, 0)?)?, u32_(at(s, 1)?)?)))
                .collect::<R<Vec<_>>>()?,
            _ => Vec::new(),
        };
        Ok(Box::new(SavedFrame {
            frame,
            stack: self.slots(at(j, 1)?)?,
            handlers: self.handlers(at(j, 2)?)?,
            started: boolean(at(j, 3)?)?,
            above,
            splits,
        }))
    }

    fn gen_state(&self, vm: &Vm, j: &J) -> R<GenState> {
        Ok(match at(j, 0)?.as_str() {
            Some("done") => GenState::Done,
            Some("susp") => GenState::Suspended(self.saved(vm, at(j, 1)?)?),
            Some("run") => GenState::Running(self.saved(vm, at(j, 1)?)?),
            _ => return Err(invalid("a generator's state is unknown.")),
        })
    }

    fn map(&self, vm: &mut Vm, j: &J, weak: bool) -> R<Box<OrderedMap>> {
        let mut entries = Vec::new();
        let mut keys = Vec::new();
        let mut seen = weak.then(rustc_hash::FxHashSet::default);
        for e in at(j, 1)?
            .as_array()
            .ok_or_else(|| invalid("a map is not a list."))?
        {
            let k = self.val(at(e, 1)?)?;
            if weak && !matches!(k, Value::Obj(_)) {
                return Err(invalid("a weak collection key is not an object."));
            }
            let v = self.val(at(e, 2)?)?;
            let key = vm.map_key(&k);
            if let Some(seen) = &mut seen
                && !seen.insert(key)
            {
                return Err(invalid("a weak collection contains a duplicate key."));
            }
            keys.push(key);
            entries.push((uint(at(e, 0)?)?, vm.map_entry_key(key, k), v));
        }
        OrderedMap::restore(uint(at(j, 0)?)?, entries, keys)
            .map(Box::new)
            .ok_or_else(|| invalid("a map's positions are out of order."))
    }

    fn set(&self, vm: &mut Vm, j: &J, weak: bool) -> R<Box<OrderedSet>> {
        let mut entries = Vec::new();
        let mut keys = Vec::new();
        let mut seen = weak.then(rustc_hash::FxHashSet::default);
        for e in at(j, 1)?
            .as_array()
            .ok_or_else(|| invalid("a set is not a list."))?
        {
            let k = self.val(at(e, 1)?)?;
            if weak && !matches!(k, Value::Obj(_)) {
                return Err(invalid("a weak collection key is not an object."));
            }
            let v = self.val(at(e, 2)?)?;
            if weak && !matches!(v, Value::Undef) {
                return Err(invalid("a weak set entry value is not undefined."));
            }
            let key = vm.map_key(&k);
            if let Some(seen) = &mut seen
                && !seen.insert(key)
            {
                return Err(invalid("a weak collection contains a duplicate key."));
            }
            keys.push(key);
            entries.push((uint(at(e, 0)?)?, vm.map_entry_key(key, k)));
        }
        OrderedSet::restore(uint(at(j, 0)?)?, entries, keys)
            .map(Box::new)
            .ok_or_else(|| invalid("a set's positions are out of order."))
    }

    fn iter_kind(j: &J) -> R<IterKind> {
        Ok(match uint(j)? {
            0 => IterKind::Keys,
            1 => IterKind::Values,
            2 => IterKind::Entries,
            _ => return Err(invalid("an iterator kind is unknown.")),
        })
    }

    fn obj(&self, vm: &mut Vm, j: &J) -> R<Obj> {
        let proto = self.opt_id(at(j, 0)?)?;
        let flags = u32_(at(j, 1)?)? as u8;
        let mut items = Vec::new();
        for p in at(j, 2)?
            .as_array()
            .ok_or_else(|| invalid("properties are not a list."))?
        {
            items.push(Prop::new(
                u32_(at(p, 0)?)?,
                self.val(at(p, 1)?)?,
                u32_(at(p, 2)?)? as u8,
            ));
        }
        let kind = self.kind(vm, at(j, 3)?)?;
        Ok(Obj::from_snapshot(
            proto,
            Props::from_items(items, &mut vm.shapes),
            kind,
            flags,
        ))
    }

    fn cross<'j>(&self, f: impl Fn(usize) -> R<&'j J>) -> R<Kind> {
        use crate::cross::{Cross, Step, Visit, Waiting};
        let stack = f(3)?
            .as_array()
            .ok_or_else(|| invalid("a crossing's visits are not a list."))?
            .iter()
            .map(|v| {
                let s = at(v, 3)?;
                let step = match at(s, 0)?.as_str() {
                    Some("s") => Step::Start,
                    Some("a") => Step::Array {
                        target: self.val(at(s, 1)?)?,
                        out: self.id(at(s, 2)?)?,
                        len: u32_(at(s, 3)?)?,
                        i: u32_(at(s, 4)?)?,
                    },
                    Some("o") => Step::Object {
                        target: self.val(at(s, 1)?)?,
                        out: self.id(at(s, 2)?)?,
                        names: self.vals(at(s, 3)?)?,
                        i: u32_(at(s, 4)?)?,
                    },
                    _ => return Err(invalid("a crossing's visit is unknown.")),
                };
                Ok(Visit {
                    holder: self.val(at(v, 0)?)?,
                    key: self.val(at(v, 1)?)?,
                    depth: u32_(at(v, 2)?)?,
                    step,
                })
            })
            .collect::<R<Vec<_>>>()?;
        // Only the program's result crosses this way.
        if at(f(5)?, 0)?.as_str() != Some("result") {
            return Err(invalid("a crossing's target is unknown."));
        }
        let waiting = match uint(f(6)?)? {
            0 => Waiting::No,
            1 => Waiting::Root,
            3 => Waiting::Getter,
            _ => Waiting::Value,
        };
        Ok(Kind::Cross(Box::new(Cross {
            roots: self.vals(f(1)?)?,
            crossed: self.vals(f(2)?)?,
            stack,
            ancestors: self.vals(f(4)?)?,
            waiting,
            owed: boolean(f(7)?)?,
        })))
    }

    fn kind(&self, vm: &mut Vm, j: &J) -> R<Kind> {
        if j.as_str() == Some("o") {
            return Ok(Kind::Ordinary);
        }
        let tag = at(j, 0)?.as_str().unwrap_or("").to_owned();
        let f = |i: usize| at(j, i);
        Ok(match tag.as_str() {
            "a" => Kind::Array(self.slot_vals(f(1)?)?),
            "g" => Kind::Arguments(self.slot_vals(f(1)?)?),
            "c" => {
                let proto = usize_(f(1)?)?;
                if proto >= self.protos {
                    return Err(invalid("a closure's function is not in the program."));
                }
                let upvals: Vec<u32> = f(2)?
                    .as_array()
                    .ok_or_else(|| invalid("a closure's cells are not a list."))?
                    .iter()
                    .map(u32_)
                    .collect::<R<_>>()?;
                let p = vm.protos[proto].clone();
                if upvals.len() != p.meta.captures.len() {
                    return Err(invalid("a closure's cells do not match its captures."));
                }
                let upvals = if upvals.is_empty() {
                    vm.no_upvals.clone()
                } else {
                    upvals.into()
                };
                Kind::Closure(Box::new(Closure {
                    proto: p,
                    upvals,
                    this: self.slot(f(3)?)?,
                    home: self.slot(f(4)?)?,
                    fields: self.slot(f(5)?)?,
                }))
            }
            "n" => {
                let i = usize_(f(1)?)?;
                let Some(native) = self.natives.list.get(i) else {
                    return Err(invalid("a native function is unknown."));
                };
                Kind::Native {
                    f: *native,
                    data: self.slot(f(2)?)?,
                    name: u32_(f(3)?)?,
                    length: u32_(f(4)?)? as u8,
                    ctor: boolean(f(5)?)?,
                    fast: crate::builtins::fast_math_of(*native),
                }
            }
            "b" => Kind::Bound(Box::new((
                self.val(f(1)?)?,
                self.val(f(2)?)?,
                self.vals(f(3)?)?,
            ))),
            "e" => Kind::Error(match f(1)? {
                J::Null => None,
                e => Some(Box::new(Failure {
                    kind: kind_named(&string(at(e, 0)?)?)?,
                    message: string(at(e, 1)?)?,
                    offset: opt_u32(at(e, 2)?)?,
                    source: self.source_id(e.get(5))?,
                    site: Default::default(),
                    host: e.get(3).is_some_and(|h| h == &J::Bool(true)),
                    trace: trace_from(e.get(4), &self.sources)?,
                })),
            }),
            "p" => {
                let s = f(1)?;
                let reactions_list: Vec<Reaction> = f(2)?
                    .as_array()
                    .ok_or_else(|| invalid("reactions are not a list."))?
                    .iter()
                    .map(|r| self.reaction(r))
                    .collect::<R<_>>()?;
                let reactions = match at(s, 0)?.as_str() {
                    Some("pending") => {
                        let mut iter = reactions_list.into_iter();
                        match iter.next() {
                            None => PromiseState::PendingNone,
                            Some(first) => match iter.next() {
                                None => PromiseState::PendingOne(Box::new(first)),
                                Some(second) => {
                                    let mut all = Vec::with_capacity(2 + iter.len());
                                    all.push(first);
                                    all.push(second);
                                    all.extend(iter);
                                    PromiseState::PendingMany(Box::new(ReactionList(all)))
                                }
                            },
                        }
                    }
                    Some("ok") => PromiseState::Fulfilled(Slot::pack(self.val(at(s, 1)?)?)),
                    Some("err") => PromiseState::Rejected(Slot::pack(self.val(at(s, 1)?)?)),
                    _ => return Err(invalid("a promise state is unknown.")),
                };
                let site = self.call_site(f(3).ok())?;
                let thrown = self.thrown_from(f(4).ok())?;
                Kind::Promise(Box::new(PromiseData {
                    reactions,
                    site,
                    thrown,
                }))
            }
            "m" => Kind::Map(self.map(vm, f(1)?, false)?),
            "s" => Kind::Set(self.set(vm, f(1)?, false)?),
            "wm" => {
                vm.heap.weak = true;
                Kind::WeakMap(self.map(vm, f(1)?, true)?)
            }
            "ws" => {
                vm.heap.weak = true;
                Kind::WeakSet(self.set(vm, f(1)?, true)?)
            }
            "gen" => Kind::Generator(self.gen_state(vm, f(1)?)?),
            "ai" | "mi" | "xi" => {
                let target = self.id(f(1)?)?;
                let kind = Self::iter_kind(f(3)?)?;
                match tag.as_str() {
                    "ai" => Kind::ArrayIter {
                        target,
                        pos: u32_(f(2)?)?,
                        kind,
                    },
                    "mi" => Kind::MapIter {
                        target,
                        pos: uint(f(2)?)?,
                        kind,
                    },
                    _ => Kind::ExoticIter {
                        target,
                        pos: u32_(f(2)?)?,
                        kind,
                    },
                }
            }
            "si" => {
                let s = u32_(f(1)?)?;
                if s as usize >= self.bufs_len {
                    return Err(invalid("a string iterator's string is out of range."));
                }
                Kind::StrIter {
                    s,
                    pos: u32_(f(2)?)?,
                }
            }
            "li" => Kind::ListIter {
                items: self.vals(f(1)?)?.into(),
                pos: u32_(f(2)?)?,
            },
            "hi" => {
                let del = match j.as_array().and_then(|a| a.get(3)) {
                    Some(v) => self.val(v)?,
                    None => Value::Undef,
                };
                Kind::HostItems(Box::new([self.val(f(1)?)?, self.val(f(2)?)?, del]))
            }
            "t" => Kind::Namespace(NsPath {
                parent: match f(1)? {
                    J::Null => NsPath::ROOT,
                    p => self.id(p)?,
                },
                name: u32_(f(2)?)?,
            }),
            "r" => Kind::Resolvers {
                promise: self.id(f(1)?)?,
                done: boolean(f(2)?)?,
            },
            "x" => self.cross(f)?,
            "cb" => Kind::Combinator(Box::new(Combinator {
                kind: match uint(f(1)?)? {
                    0 => CombKind::All,
                    1 => CombKind::AllSettled,
                    _ => CombKind::Any,
                },
                promise: self.id(f(2)?)?,
                values: self.vals(f(3)?)?,
                remaining: usize_(f(4)?)?,
            })),
            "re" => {
                let source = string(f(1)?)?;
                let flags = string(f(2)?)?;
                let compiled =
                    crate::builtins::regexp::compile_cached_restored(vm, &source, &flags)
                        .map_err(|_| invalid("a regular expression does not compile."))?;
                Kind::RegExp(Box::new(crate::builtins::regexp::RegExpData {
                    compiled,
                    last_index: unnum(f(3)?)?,
                }))
            }
            "d" => Kind::Date(unnum(f(1)?)?),
            // A view past its storage reads as empty: the element accessors check every range.
            "y" => Kind::Bytes(Box::new(crate::builtins::bytes::Bytes {
                store: self.id(f(1)?)?,
                start: usize_(f(2)?)?,
                len: usize_(f(3)?)?,
                buffer: boolean(f(4)?)?,
                elem: crate::builtins::bytes::Elem::from_code(uint(f(5)?)?)
                    .ok_or_else(|| invalid("a typed array's kind is unknown."))?,
            })),
            "st" => Kind::Storage(hex_bytes(&string(f(1)?)?)?),
            // A labeled value holds a value that isn't one: never another labeled value, nor itself.
            #[cfg(feature = "labels")]
            "lb" => match self.val(f(1)?)? {
                Value::Lbl(_) => return Err(invalid("a labeled value holds a labeled value.")),
                value => Kind::Labeled {
                    value,
                    set: u32_(f(2)?)?,
                },
            },
            // Text with its labeled parts: a string, its parts in order, apart and inside it.
            #[cfg(feature = "labels")]
            "lt" => {
                let Value::Str(s) = self.val(f(1)?)? else {
                    return Err(invalid("labeled text holds no text."));
                };
                let len = vm.atoms.sref(s).len16() as u64;
                let mut parts = Vec::new();
                let mut from = 0;
                for p in list(f(3).ok())? {
                    let part = crate::object::TextPart {
                        start: u32_(at(p, 0)?)?,
                        end: u32_(at(p, 1)?)?,
                        set: u32_(at(p, 2)?)?,
                    };
                    if part.start < from || part.end < part.start || part.end as u64 > len {
                        return Err(invalid("a labeled part of text is out of place."));
                    }
                    from = part.end;
                    parts.push(part);
                }
                if parts.len() > crate::label_vm::MAX_TEXT_PARTS {
                    return Err(invalid("labeled text has more parts than a run makes."));
                }
                let Some(parts) = crate::object::TextParts::of(parts) else {
                    return Err(invalid("labeled text has no labeled part."));
                };
                Kind::LabeledText(Box::new(crate::object::LabeledText {
                    value: Value::Str(s),
                    set: u32_(f(2)?)?,
                    parts,
                }))
            }
            // A derived value with what made it: neither it nor what it took is a labeled value.
            #[cfg(feature = "labels")]
            "lf" => {
                let unlabeled = |v: Value| match v {
                    Value::Lbl(_) => Err(invalid("a labeled value holds a labeled value.")),
                    v => Ok(v),
                };
                let mut inputs = Vec::new();
                for i in list(f(4).ok())? {
                    inputs.push((unlabeled(self.val(at(i, 0)?)?)?, u32_(at(i, 1)?)?));
                }
                Kind::LabeledFrom(Box::new(crate::object::LabeledFrom {
                    value: unlabeled(self.val(f(1)?)?)?,
                    set: u32_(f(2)?)?,
                    op: string(f(3)?)?.into(),
                    inputs: crate::object::FromInputs::of(inputs.into_iter()),
                }))
            }
            "bi" => {
                let digits = string(f(1)?)?;
                let magnitude = digits.strip_prefix('-').unwrap_or(&digits);
                let n = (magnitude.len() as u64 <= crate::builtins::bigint::MAX_BIGINT_BITS / 4)
                    .then(|| num_bigint::BigInt::parse_bytes(digits.as_bytes(), 16))
                    .flatten()
                    .filter(|_| magnitude.bytes().all(|c| c.is_ascii_hexdigit()));
                // One small enough for an id is never an object: a state that holds one is not one this wrote.
                let n = n.and_then(crate::builtins::bigint::BigNum::heap_form);
                Kind::BigInt(n.ok_or_else(|| invalid("a BigInt is malformed."))?)
            }
            "td" => Kind::TextDecoder(Box::new(crate::builtins::bytes::Decoder {
                fatal: boolean(f(1)?)?,
                ignore_bom: boolean(f(2)?)?,
                queued: hex_bytes(&string(f(3)?)?)?,
                seen: boolean(f(4)?)?,
            })),
            "ih" => {
                use crate::builtins::iterator::{Helper, HelperOp, HelperState};
                let op = f(3)?;
                let op = match at(op, 0)?.as_str() {
                    Some("wrap") => HelperOp::Wrap,
                    Some("map") => HelperOp::Map(self.val(at(op, 1)?)?),
                    Some("filter") => HelperOp::Filter(self.val(at(op, 1)?)?),
                    Some("take") => HelperOp::Take(unnum(at(op, 1)?)?),
                    Some("drop") => HelperOp::Drop(unnum(at(op, 1)?)?),
                    Some("flatmap") => HelperOp::FlatMap(
                        self.val(at(op, 1)?)?,
                        match at(op, 2)? {
                            J::Null => None,
                            p => Some((self.val(at(p, 0)?)?, self.val(at(p, 1)?)?)),
                        },
                    ),
                    #[cfg(feature = "labels")]
                    Some("label") => HelperOp::Label(u32_(at(op, 1)?)?),
                    _ => return Err(invalid("an iterator helper is unknown.")),
                };
                let state = match uint(f(5)?)? {
                    0 => HelperState::Start,
                    1 => HelperState::Suspended,
                    2 => HelperState::Running,
                    _ => HelperState::Done,
                };
                Kind::IterHelper(Box::new(Helper {
                    iter: self.val(f(1)?)?,
                    next: self.val(f(2)?)?,
                    op,
                    counter: unnum(f(4)?)?,
                    state,
                    site: self.val(f(6)?)?,
                }))
            }
            "url" => {
                let url = url::Url::parse(&string(f(1)?)?)
                    .map_err(|_| invalid("a URL does not parse."))?;
                Kind::Url(Box::new(crate::builtins::web::UrlData {
                    url,
                    params: self.id(f(2)?)?,
                }))
            }
            "sp" => Kind::SearchParams(Box::new(crate::builtins::web::Params {
                list: pairs(f(1)?)?,
                url: self.opt_id(f(2)?)?,
            })),
            "h" => Kind::Headers(Box::new(crate::builtins::web::HeaderList {
                list: pairs(f(1)?)?,
            })),
            "ag" => {
                let phase = match uint(f(2)?)? {
                    0 => AsyncPhase::Start,
                    1 => AsyncPhase::Yield,
                    2 => AsyncPhase::Executing,
                    3 => AsyncPhase::AwaitingReturn,
                    _ => AsyncPhase::Completed,
                };
                let mut queue = VecDeque::new();
                for r in f(3)?
                    .as_array()
                    .ok_or_else(|| invalid("a request queue is not a list."))?
                {
                    queue.push_back(AsyncRequest {
                        kind: u32_(at(r, 0)?)? as u8,
                        value: self.val(at(r, 1)?)?,
                        promise: self.id(at(r, 2)?)?,
                    });
                }
                Kind::AsyncGenerator(Box::new(AsyncGen {
                    state: self.gen_state(vm, f(1)?)?,
                    phase,
                    queue,
                }))
            }
            "acc" => Kind::Accessor(AccessorSlots {
                get: Slot::pack(self.val(f(1)?)?),
                set: Slot::pack(self.val(f(2)?)?),
            }),
            "afs" => Kind::AsyncFromSync {
                sync: self.id(f(1)?)?,
                next: self.slot(f(2)?)?,
            },
            _ => return Err(invalid(format!("an object kind {tag} is unknown."))),
        })
    }

    fn job(&self, j: &J) -> R<Job> {
        Ok(match at(j, 0)?.as_str() {
            Some("r") => {
                let reaction = self.reaction(at(j, 1)?)?;
                let (ok, value) = match self.outcome(at(j, 2)?)? {
                    Ok(v) => (true, Slot::pack(v)),
                    Err(e) => (false, Slot::pack(e)),
                };
                Job::Reaction {
                    reaction,
                    value,
                    thrown: self.thrown_from(j.get(3))?,
                    ok,
                }
            }
            Some("t") => Job::Thenable {
                promise: self.id(at(j, 1)?)?,
                thenable: Slot::pack(self.val(at(j, 2)?)?),
                then: Slot::pack(self.val(at(j, 3)?)?),
            },
            _ => return Err(invalid("a job is unknown.")),
        })
    }
}

fn pairs(j: &J) -> R<Vec<(String, String)>> {
    j.as_array()
        .ok_or_else(|| invalid("a list of pairs is not a list."))?
        .iter()
        .map(|p| Ok((string(at(p, 0)?)?, string(at(p, 1)?)?)))
        .collect()
}

/// A saved state, checked against this runtime and ready to resume.
pub struct Restored {
    pub code: String,
    pub typescript: bool,
    /// Wrapper lines prepended before the body, subtracted when reporting a position.
    pub line_offset: u32,
    pub run_id: Option<String>,
    pub metadata: crate::Data,
    /// The shape of the host globals it was saved with (`hosts_id`).
    pub hosts: String,
    pub limits: Limits,
    /// Steps the run had spent against `Limits::max_steps`, 0 when it has none.
    pub steps: u64,
    pub active: std::time::Duration,
    pub carried: crate::cpu::Carried,
}

/// Reads a state's header, checking it belongs to this build and its source matches its hash; the run's setup then
/// checks its host globals (`hosts_id`).
pub fn header(snapshot: &Snapshot) -> R<Restored> {
    let s = &snapshot.0;
    let format = s.get("format").and_then(J::as_u64);
    #[cfg(feature = "labels")]
    let format = format
        .filter(|f| *f == LABELED_FORMAT)
        .map(|_| FORMAT)
        .or(format);
    if format != Some(FORMAT) {
        return Err(invalid("its format is unknown."));
    }
    let header = field(s, "header")?;
    let build = field(header, "build")?.as_str().unwrap_or("");
    let expected = build_id();
    if build != expected {
        return Err(SnapshotError::new(format!(
            "This state was saved by another psychoscript build ({build}); this runtime is {expected}, so it can't resume it."
        )));
    }
    let source = field(header, "source")?;
    let code = string(field(source, "code")?)?;
    if field(source, "hash")?.as_str() != Some(hex(hash(code.as_bytes())).as_str()) {
        return Err(SnapshotError::new("Source main does not match its hash."));
    }
    let typescript = match source.get("typescript") {
        None => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| invalid("the source's typescript flag is invalid."))?,
    };
    let line_offset = match source.get("lineOffset") {
        None | Some(J::Null) => 0,
        Some(v) => u32_(v)?,
    };
    if field(header, "state")?.as_str() != Some(state_hash(field(s, "state")?).as_str()) {
        return Err(invalid("its state does not match its hash."));
    }
    let limits = field(header, "limits")?;
    let opt = |name: &str| field(limits, name).map(J::as_u64);
    let cap = |name: &str, what: &str| -> R<Option<usize>> {
        match limits.get(name) {
            None => Ok(None),
            Some(v) => v
                .as_u64()
                .filter(|&n| (1..=crate::LIMIT_CEILING as u64).contains(&n))
                .map(|n| Some(n as usize))
                .ok_or_else(|| invalid(format!("{what} is out of range."))),
        }
    };
    let budget = field(header, "budget")?;
    // Saved only where they apply, and not before this build: none is nothing spent.
    let us = |name: &str| {
        std::time::Duration::from_micros(budget.get(name).and_then(J::as_u64).unwrap_or(0))
    };
    Ok(Restored {
        code,
        typescript,
        line_offset,
        run_id: field(header, "runId")?.as_str().map(str::to_owned),
        metadata: match header.get("metadataData") {
            Some(saved) if !saved.is_null() => data_from(saved)?,
            _ => crate::Data::from_json(header.get("metadata").unwrap_or(&J::Null)),
        },
        hosts: string(field(header, "hosts")?)?,
        limits: Limits {
            stop: None,
            timeout_ms: opt("timeoutMs")?,
            max_output_bytes: opt("maxOutputBytes")?.map(|n| n as usize),
            max_result_bytes: match limits.get("maxResultBytes") {
                None => None,
                Some(v) => Some(
                    v.as_u64()
                        .filter(|&n| n > 0)
                        .and_then(|n| usize::try_from(n).ok())
                        .ok_or_else(|| invalid("the result limit is out of range."))?,
                ),
            },
            max_heap_bytes: limits.get("maxHeapBytes").and_then(J::as_u64),
            max_objects: cap("maxObjects", "the live object limit")?,
            max_strings: cap("maxStrings", "the live string limit")?,
            max_array_length: cap("maxArrayLength", "the array length limit")?,
            // Host configuration, never saved: the runtime that resumes the run gives its own.
            names: crate::LimitNames::default(),
            slice_ms: limits.get("sliceMs").and_then(J::as_u64),
            clock: match limits.get("clock").and_then(J::as_str) {
                Some("threadCpu") => crate::Clock::ThreadCpu,
                _ => crate::Clock::Wall,
            },
            max_value_depth: match limits.get("maxValueDepth") {
                None => None,
                // Checked as `Runtime::limits` checks it: past the bound, the copies could run out of stack.
                Some(d) => Some(
                    d.as_u64()
                        .map(|d| d as usize)
                        .filter(|d| (1..=crate::MAX_VALUE_DEPTH_LIMIT).contains(d))
                        .ok_or_else(|| invalid("the value depth is out of range."))?,
                ),
            },
            // Not saved: it bounds the source a run starts from, and a state brings its own.
            max_source_bytes: None,
            max_steps: limits.get("maxSteps").and_then(J::as_u64),
        },
        steps: budget.get("stepsUsed").and_then(J::as_u64).unwrap_or(0),
        active: {
            let active_ms = field(budget, "activeMs")?.as_u64().unwrap_or(0);
            match budget.get("activeUs").and_then(J::as_u64) {
                Some(us) => std::time::Duration::from_micros(us),
                None => std::time::Duration::from_millis(active_ms).max(us("stretchUs")),
            }
        },
        carried: crate::cpu::Carried {
            stretch: us("stretchUs"),
            stretch_total: us("stretchTotalUs"),
            total: us("totalUs"),
            waited: us("waitedUs"),
        },
    })
}

/// Fills `vm`, made fresh for the saved program (compiled, set up and loaded with no bindings), with the state.
pub fn restore(vm: &mut Vm, snapshot: &Snapshot, program_hash: &str) -> R<()> {
    let s = &snapshot.0;
    let header = field(s, "header")?;
    let source = field(header, "source")?;
    if field(source, "bytecode")?.as_str() != Some(program_hash) {
        return Err(SnapshotError::new(
            "Source main compiles to other bytecode in this build, so it can't resume.",
        ));
    }
    let base = field(header, "base")?;
    let base = Base {
        heap: usize_(at(base, 0)?)?,
        bufs: usize_(at(base, 1)?)?,
        atoms: usize_(at(base, 2)?)?,
        cells: usize_(at(base, 3)?)?,
        functions: usize_(at(base, 4)?)?,
    };
    if base != vm.snapshot_base {
        return Err(invalid(
            "the state's built-ins do not match this runtime's.",
        ));
    }
    let st = field(s, "state")?;

    // Strings first: values refer to them.
    let mut texts = Vec::new();
    for t in field_list(st, "strings")? {
        let builtin = match t.as_array().and_then(|a| a.get(2)) {
            Some(v) => boolean(v)?,
            None => false,
        };
        texts.push(crate::strings::SavedStr {
            text: string(at(t, 0)?)?,
            builder: boolean(at(t, 1)?)?,
            builtin,
        });
    }
    // A freed atom is saved as null and restored as a free id.
    let atoms: Vec<Option<u32>> = field_list(st, "atoms")?
        .iter()
        .map(|a| {
            if a.is_null() {
                Ok(None)
            } else {
                u32_(a).map(Some)
            }
        })
        .collect::<R<_>>()?;
    vm.atoms.restore(texts, atoms).map_err(invalid)?;

    // Dynamically compiled code (`Array.fromAsync` and named modules), replayed in exact load order.
    let code = st
        .get("code")
        .map(usize_)
        .transpose()?
        .unwrap_or(vm.protos.len());
    // A boot run's VM starts with the boot image's own sources, which the saved sources follow.
    let mut restored_sources: Vec<Arc<crate::bytecode::ModuleSource>> =
        vm.module_sources().to_vec();
    let mut pending_bigints: Vec<(usize, num_bigint::BigInt)> = Vec::new();
    if let Some(mods) = st.get("modules") {
        for pair in field_list(mods, "sources")? {
            let arr = pair
                .as_array()
                .ok_or_else(|| invalid("a module source is not a list."))?;
            let (typescript, line_offset) = match arr.len() {
                2 => (false, 0),
                3 => (
                    arr[2]
                        .as_bool()
                        .ok_or_else(|| invalid("a module source's typescript flag is invalid."))?,
                    0,
                ),
                4 => (
                    arr[2]
                        .as_bool()
                        .ok_or_else(|| invalid("a module source's typescript flag is invalid."))?,
                    u32_(at(pair, 3)?)?,
                ),
                _ => {
                    return Err(invalid(
                        "a module source is not a list of two, three or four items.",
                    ));
                }
            };
            restored_sources.push(Arc::new(crate::bytecode::ModuleSource {
                name: Arc::from(string(at(pair, 0)?)?),
                code: Arc::from(string(at(pair, 1)?)?),
                typescript,
                line_offset,
                source_stripped: false,
            }));
        }
        let loads: Vec<Option<u32>> = field_list(mods, "loads")?
            .iter()
            .map(|entry| {
                if entry.is_null() {
                    Ok(None)
                } else {
                    let idx = u32_(entry)?;
                    if idx as usize >= restored_sources.len() {
                        return Err(invalid("a loaded module index is out of range."));
                    }
                    Ok(Some(idx))
                }
            })
            .collect::<R<_>>()?;
        vm.loaded_code = Some(Box::new(crate::vm::LoadedCodeState {
            sources: restored_sources.clone(),
            loads: Vec::with_capacity(loads.len()),
        }));
        for entry in loads {
            match entry {
                None => {
                    if crate::builtins::array::from_async_code(vm, false).is_none() {
                        return Err(invalid("built-in code failed to compile."));
                    }
                }
                Some(idx) => {
                    let src = &restored_sources[idx as usize];
                    let mut mod_atoms = crate::strings::Strings::fresh();
                    let program = crate::run::compile_module_program(
                        &src.code,
                        src.typescript,
                        &mut mod_atoms,
                        src.code.len(),
                    )
                    .map_err(|_| {
                        SnapshotError::new(format!(
                            "Module {} does not compile in this build, so it can't resume.",
                            src.name
                        ))
                    })?;
                    vm.restore_module(idx + 1, &program, &mod_atoms, &mut pending_bigints)
                        .map_err(invalid)?;
                    vm.loaded_code.get_or_insert_default().loads.push(Some(idx));
                }
            }
        }
    } else if code > vm.protos.len() {
        crate::builtins::array::from_async_code(vm, false);
    }
    if code != vm.protos.len() {
        return Err(invalid("the run's code does not match."));
    }
    let rest = field_list(st, "heap")?;
    let changed = field_list(st, "changed")?;
    // Which objects are labeled values, read ahead so a reference to one is checked as it is decoded.
    #[cfg(feature = "labels")]
    let labeled = {
        let tagged = |o: &J| {
            at(o, 3)
                .ok()
                .and_then(|k| at(k, 0).ok())
                .and_then(J::as_str)
                .is_some_and(|tag| tag == "lb" || tag == "lt" || tag == "lf")
        };
        let mut labeled = rustc_hash::FxHashSet::default();
        for c in changed {
            if tagged(at(c, 1)?) {
                labeled.insert(u32_(at(c, 0)?)?);
            }
        }
        for (i, o) in rest.iter().enumerate() {
            if tagged(o) {
                labeled.insert((base.heap + i) as u32);
            }
        }
        labeled
    };
    let dec = Dec {
        natives: natives(),
        heap_len: base.heap + rest.len(),
        bufs_len: vm.atoms.counts().0,
        protos: vm.protos.len(),
        sources: restored_sources,
        #[cfg(feature = "labels")]
        labeled,
        _p: std::marker::PhantomData,
    };
    if vm.heap.len() != base.heap {
        return Err(invalid(
            "the state's built-ins do not match this runtime's.",
        ));
    }
    // Placeholders first, so objects can refer forward; then each one decoded in place.
    for _ in 0..rest.len() {
        vm.heap.push(Obj::new(None, Kind::Ordinary));
    }
    #[cfg(feature = "labels")]
    let mut decoded = rustc_hash::FxHashSet::default();
    for c in changed {
        let id = usize_(at(c, 0)?)?;
        if id >= base.heap {
            return Err(invalid("a changed built-in is out of range."));
        }
        // Each once: a second one would replace what the first said, a labeled value included.
        #[cfg(feature = "labels")]
        if !decoded.insert(id) {
            return Err(invalid("a changed built-in is saved twice."));
        }
        vm.heap[id] = dec.obj(vm, at(c, 1)?)?;
    }
    for (i, o) in rest.iter().enumerate() {
        vm.heap[base.heap + i] = dec.obj(vm, o)?;
    }
    // What `l<id>` references name is a labeled value, as decoded.
    #[cfg(feature = "labels")]
    if dec.labeled.iter().any(|l| {
        !matches!(
            vm.heap[*l as usize].kind,
            Kind::Labeled { .. } | Kind::LabeledText(_) | Kind::LabeledFrom(_)
        )
    }) {
        return Err(invalid("a labeled value reference names no labeled value."));
    }
    // Every heap object is decoded; verify weak collection keys are not host namespaces (matching `weak_key`).
    for o in vm.heap.iter() {
        match &o.kind {
            Kind::WeakMap(m) => {
                for (k, _) in m.iter() {
                    if let Value::Obj(kid) = k
                        && matches!(vm.heap[kid as usize].kind, Kind::Namespace(_))
                    {
                        return Err(invalid("a weak collection key cannot be a namespace."));
                    }
                }
            }
            Kind::WeakSet(s) => {
                for k in s.iter() {
                    if let Value::Obj(kid) = k
                        && matches!(vm.heap[kid as usize].kind, Kind::Namespace(_))
                    {
                        return Err(invalid("a weak collection key cannot be a namespace."));
                    }
                }
            }
            _ => {}
        }
    }
    // The restored state may hold what this runtime made anew for the run, a host global's value.
    vm.heap.mark_all_contained();
    if_labels! {
        vm.flag_natives();
    }

    // A boot run's cells start from the boot image's, saved as they are now rather than rebuilt from the image.
    if base.cells > 0 {
        let boot_cells = field_list(st, "bootCells")?;
        if boot_cells.len() != base.cells || vm.cells.len() < base.cells {
            return Err(invalid("boot cells do not match."));
        }
        for (i, c) in boot_cells.iter().enumerate() {
            vm.cells[i] = dec.slot(c)?;
        }
    }
    let cells = field_list(st, "cells")?;
    vm.cells.truncate(base.cells);
    for c in cells {
        vm.cells.push(dec.slot(c)?);
    }
    vm.stack = dec.slots(field(st, "stack")?)?;
    vm.frames = field_list(st, "frames")?
        .iter()
        .map(|f| dec.frame(vm, f))
        .collect::<R<_>>()?;
    vm.recount_frames();
    *vm.handlers_mut() = dec.handlers(field(st, "handlers")?)?;
    vm.globals = dec.vals(field(st, "globals")?)?;
    if vm.globals.len() != vm.global_names.len() {
        return Err(invalid("the program's globals do not match."));
    }
    vm.global_map.clear();
    for g in field_list(st, "globalMap")? {
        vm.global_map.insert(u32_(at(g, 0)?)?, dec.val(at(g, 1)?)?);
    }
    let templates: Vec<Option<Id>> = field_list(st, "templates")?
        .iter()
        .map(|t| dec.opt_id(t))
        .collect::<R<_>>()?;
    if templates.len() != vm.template_objs_ref().len() {
        return Err(invalid("the program's template sites do not match."));
    }
    *vm.template_objs_mut() = templates;
    vm.jobs = field_list(st, "jobs")?
        .iter()
        .map(|j| dec.job(j))
        .collect::<R<_>>()?;
    vm.coroutines = field_list(st, "coroutines")?
        .iter()
        .map(|c| {
            Ok(Coroutine {
                saved: match at(c, 0)? {
                    J::Null => None,
                    sv => Some(dec.saved(vm, sv)?),
                },
                promise: dec.opt_id(at(c, 1)?)?,
            })
        })
        .collect::<R<_>>()?;
    vm.logs = field_list(st, "logs")?
        .iter()
        .map(string)
        .collect::<R<_>>()?;
    vm.recount_logs();
    vm.console = match st.get("console") {
        None | Some(J::Null) => None,
        Some(c) => {
            let pairs = |key: &str| -> R<Vec<(String, f64)>> {
                field_list(c, key)?
                    .iter()
                    .map(|p| {
                        let n = at(p, 1)?.as_f64();
                        Ok((
                            string(at(p, 0)?)?,
                            n.ok_or_else(|| invalid("a console count is malformed."))?,
                        ))
                    })
                    .collect()
            };
            Some(Box::new(crate::builtins::object::ConsoleState {
                counts: pairs("counts")?,
                timers: pairs("timers")?,
                indent: string(field(c, "indent")?)?,
            }))
        }
    };
    #[cfg(feature = "labels")]
    let labeled = vm.labels.as_deref();
    #[cfg(not(feature = "labels"))]
    let labeled: Option<&()> = None;
    match (st.get("labels"), labeled) {
        #[cfg(feature = "labels")]
        (Some(j), Some(l)) => {
            // A set is its labels, or (two numbers) the union of two sets before it.
            let mut sets = Vec::new();
            for s in field_list(j, "sets")? {
                let pair = s
                    .as_array()
                    .filter(|p| p.len() == 2 && p.iter().all(J::is_number));
                sets.push(match pair {
                    Some(p) => Err((u32_(&p[0])?, u32_(&p[1])?)),
                    None => Ok(labels_from(s)?),
                });
            }
            if !matches!(sets.first(), Some(Ok(s)) if s.is_empty()) {
                return Err(invalid("the label sets don't start with the empty one."));
            }
            let count = sets.len();
            if !l.restore_sets(sets) {
                return Err(invalid("a label set is out of range."));
            }
            let mut frames = Vec::new();
            for f in field_list(j, "frames")? {
                frames.push(match f {
                    J::Null => None,
                    f => {
                        let op = u16::try_from(uint(at(f, 0)?)?)
                            .ok()
                            .and_then(crate::native::NativeOp::from_code)
                            .ok_or_else(|| invalid("a labeled frame's step is unknown."))?;
                        let sub = u16::try_from(uint(at(f, 1)?)?)
                            .map_err(|_| invalid("a labeled frame's step is unknown."))?;
                        let set = u32_(at(f, 2)?)?;
                        let carry = u32_(at(f, 3)?)?;
                        let native = u32_(at(f, 4)?)?;
                        let store = at(f, 5)?
                            .as_bool()
                            .ok_or_else(|| invalid("a labeled frame is malformed."))?;
                        let allowed = u32_(at(f, 6)?)?;
                        let constructed = match f.get(7) {
                            None => false,
                            Some(c) => c
                                .as_bool()
                                .ok_or_else(|| invalid("a labeled frame is malformed."))?,
                        };
                        if [set, carry, allowed].iter().any(|s| *s as usize >= count) {
                            return Err(invalid("a label set is out of range."));
                        }
                        Some(crate::label_vm::Wrapped::restored(
                            op,
                            sub,
                            set,
                            carry,
                            native,
                            store,
                            allowed,
                            constructed,
                        ))
                    }
                });
            }
            *l.frames.borrow_mut() = frames;
            let crossed = u32_(field(j, "crossed")?)?;
            if crossed as usize >= count {
                return Err(invalid("a label set is out of range."));
            }
            l.crossed.set(crossed);
            let relabels = |r: &Reaction| match r {
                Reaction::Relabel { set, .. } => *set,
                _ => 0,
            };
            for o in vm.heap.iter() {
                let set = match &o.kind {
                    Kind::Labeled { set, .. } => *set,
                    Kind::LabeledText(t) => t.parts.iter().map(|p| p.set).fold(t.set, u32::max),
                    Kind::LabeledFrom(f) => f.inputs.iter().map(|i| i.1).fold(f.set, u32::max),
                    Kind::IterHelper(h) => match h.op {
                        crate::builtins::iterator::HelperOp::Label(set) => set,
                        _ => 0,
                    },
                    Kind::Promise(p) => p.reactions.iter().map(relabels).max().unwrap_or(0),
                    _ => 0,
                };
                if set as usize >= count {
                    return Err(invalid("a label set is out of range."));
                }
                // Labeled text's parts carry every label of the whole and none beyond it, each part some.
                if let Kind::LabeledText(t) = &o.kind {
                    let union = t.parts.iter().fold(0, |u, p| l.union(u, p.set));
                    if t.set == 0
                        || t.parts
                            .iter()
                            .any(|p| p.set == 0 || !l.covers(t.set, p.set))
                        || !l.covers(union, t.set)
                    {
                        return Err(invalid("labeled text's parts don't carry its labels."));
                    }
                }
                if let Kind::LabeledFrom(f) = &o.kind
                    && f.set == 0
                {
                    return Err(invalid("a derived value has no labels."));
                }
            }
            for job in &vm.jobs {
                if let Job::Reaction { reaction: r, .. } = job
                    && relabels(r) as usize >= count
                {
                    return Err(invalid("a label set is out of range."));
                }
            }
            // A run that had made a label set had held a labeled value: its built-ins take their label classes, the
            // ones they were given when they were made.
            l.live.set(count > 1);
            let mut classes = Vec::new();
            for c in field_list(j, "classes")? {
                let code = u8::try_from(uint(at(c, 1)?)?)
                    .map_err(|_| invalid("a built-in's label class is unknown."))?;
                let name = match c.get(2) {
                    Some(n) => Some(string(n)?),
                    None => None,
                };
                classes.push((u32_(at(c, 0)?)?, code, name));
            }
            if !vm.restore_label_classes(classes) {
                return Err(invalid("a built-in's label class is unknown."));
            }
            vm.flag_natives();
        }
        (Some(_), None) => {
            return Err(SnapshotError::new(
                "This state was saved by a run with labels on; resume it with a runtime that has them (Runtime::labels).",
            ));
        }
        _ => {}
    }
    // Labeled values, and what makes or runs them, come only with the labels they were saved with.
    #[cfg(feature = "labels")]
    if st.get("labels").is_none() && holds_labels(vm) {
        return Err(invalid("it holds labeled values but no labels."));
    }
    vm.session = match st.get("session") {
        None => None,
        Some(s) => Some(Box::new(crate::session::SessionState {
            exports: match field(s, "exports")? {
                J::Null => None,
                j => Some(dec.val(j)?),
            },
        })),
    };
    vm.rng = field(st, "rng")?
        .as_str()
        .and_then(|r| r.parse().ok())
        .ok_or_else(|| invalid("the random state is malformed."))?;
    vm.arrays_walked = field(st, "arraysWalked")?
        .as_bool()
        .ok_or_else(|| invalid("the array-iteration protector is malformed."))?;
    vm.lazy_builtins = match st.get("lazyBuiltins") {
        Some(ids) => ids
            .as_array()
            .ok_or_else(|| invalid("the lazy built-ins are malformed."))?
            .iter()
            .map(u32_)
            .collect::<R<_>>()?,
        None => Vec::new(),
    };
    let std = field_list(st, "std")?;
    let id = |i: usize| -> R<Id> {
        u32_(
            std.get(i)
                .ok_or_else(|| invalid("built-in prototypes are missing."))?,
        )
    };
    let realm = &mut vm.realm.std;
    realm.regexp = id(0)?;
    realm.date = id(1)?;
    realm.uint8 = id(2)?;
    realm.buffer = id(3)?;
    realm.text_encoder = id(4)?;
    realm.text_decoder = id(5)?;
    realm.weak_map = id(6)?;
    realm.weak_set = id(7)?;
    realm.iterator_helper = id(8)?;
    realm.uri_error = id(9)?;
    realm.url = id(10)?;
    realm.params = id(11)?;
    realm.headers = id(12)?;
    realm.loaded = id(13)? as u16;
    realm.array_buffer = id(14)?;
    let typed = std
        .get(15)
        .and_then(J::as_array)
        .ok_or_else(|| invalid("built-in prototypes are missing."))?;
    for (i, t) in typed.iter().enumerate().take(realm.typed.len()) {
        realm.typed[i] = u32_(t)?;
    }
    realm.bigint = id(16)?;
    realm.data_view = id(17)?;
    realm.crypto = id(18)?;
    if !vm.intern_restored(base.heap) {
        return Err(invalid("a BigInt is saved twice."));
    }
    for (const_idx, n) in pending_bigints {
        vm.consts[const_idx] = Slot::pack(vm.big_val(n));
    }

    restore_host(vm, &dec, field(st, "host")?, base)?;
    let inbox = field_list(st, "inbox")?;
    for i in inbox {
        let entry = restore_settlement(vm, &dec, i)?;
        vm.inbox.push_back(entry);
    }
    // A state saved with labels off, resumed with them: its built-ins' classes by where they are under their own
    // names, once the realm is back. A native the program made (a promise's resolve function) has none.
    #[cfg(feature = "labels")]
    if st.get("labels").is_none() && vm.labels.is_some() {
        let lazy: rustc_hash::FxHashSet<Id> = vm.lazy_builtins.iter().copied().collect();
        let builtins = vm
            .native_ids()
            .into_iter()
            .filter(|i| (*i as usize) < base.heap || lazy.contains(i))
            .collect();
        vm.classify_natives(Some(&builtins));
    }
    Ok(())
}

fn restore_settlement(vm: &mut Vm, dec: &Dec, j: &J) -> R<(Id, Settlement)> {
    let p = dec.id(at(j, 0)?)?;
    let s = match at(j, 1)?.as_str() {
        Some("undef") => Settlement::Undefined,
        Some("fail") => Settlement::Failure(host::Failed::from_parts(
            kind_named(&string(at(j, 2)?)?)?,
            text_from(at(j, 3)?)?,
            texts_from(at(j, 4)?)?,
        )),
        Some("host") => {
            let ok = boolean(at(j, 2)?)?;
            let label = string(at(j, 3)?)?;
            let owner = opt_string(at(j, 4)?)?;
            let hooked = boolean(at(j, 5)?)?;
            let saved = at(j, 6)?;
            let site = dec.call_site(j.get(7))?;
            // What a call returned is the host's until the program takes it, and may nest at any depth: the program
            // meets `max_value_depth` when it takes it, as it would have without a suspend.
            let mut v = host_value_within(saved, usize::MAX)?;
            if hooked && let Some(owner) = &owner {
                v = decode(vm, owner, v)?;
            }
            Settlement::host(if ok { Ok(v) } else { Err(v) }, label, owner, site)
        }
        Some("lost") => Settlement::Lost(string(at(j, 2)?)?, dec.call_site(j.get(3))?),
        Some("interrupted") => Settlement::Interrupted,
        _ => return Err(invalid("a settlement is unknown.")),
    };
    Ok((p, s))
}

fn opt_string(j: &J) -> R<Option<String>> {
    match j {
        J::Null => Ok(None),
        other => string(other).map(Some),
    }
}

fn opt_path(j: &J) -> R<Option<Vec<crate::HostString>>> {
    match j {
        J::Null => Ok(None),
        other => texts_from(other).map(Some),
    }
}

/// A value its owner's `snapshot` hooks bring back from their data.
fn decode(vm: &Vm, owner: &str, data: HostValue) -> R<HostValue> {
    let hooks = vm.host.hooks(owner).ok_or_else(|| {
        SnapshotError::new(format!("The host function {owner} has no snapshot hooks."))
    })?;
    Ok((hooks.decode)(data))
}

fn restore_host(vm: &mut Vm, dec: &Dec, j: &J, base: Base) -> R<()> {
    vm.host.next_call = uint(field(j, "nextCall")?)?;
    // Results their owners' hooks saved: decoded once each, their functions taken in order.
    let mut restored: Vec<(usize, Vec<HostFunction>)> = Vec::new();
    for r in field_list(j, "results")? {
        let owner = string(at(r, 0)?)?;
        let value = decode(vm, &owner, host_value_from(at(r, 1)?)?)?;
        let mut fns = Vec::new();
        collect_functions(&value, &mut fns);
        let start = usize_(at(r, 2)?)?;
        let end = usize_(at(r, 3)?)?;
        if fns.len() != end.saturating_sub(start) {
            return Err(SnapshotError::new(format!(
                "The host function {owner} restored a value of another shape, so this state can't resume."
            )));
        }
        restored.push((start, fns));
        vm.host.results.push(ResultRoot {
            owner,
            value,
            functions: start..end,
        });
    }
    vm.host.functions.truncate(base.functions);
    for (i, f) in field_list(j, "functions")?.iter().enumerate() {
        let index = base.functions + i;
        let label = string(at(f, 0)?)?;
        let path = opt_path(at(f, 1)?)?;
        let owner = opt_string(at(f, 2)?)?;
        let installed = boolean(at(f, 3)?)?;
        let name = string(at(f, 4)?)?;
        let from_root = restored
            .iter()
            .find_map(|(start, fns)| index.checked_sub(*start).and_then(|k| fns.get(k)).cloned());
        // A function among the globals is found again at its path; one inside a result through its owner's hooks.
        let found = match &path {
            Some(path) => vm.host.resolve(path),
            None => from_root.map(Callee::Fn),
        };
        vm.host.functions.push(FnEntry {
            f: found.unwrap_or_else(|| Callee::Fn(host::lost_function(&name))),
            label,
            path,
            owner,
            installed,
            reclaimable: false,
        });
    }
    vm.host.suggestions.clear();
    for s in field_list(j, "suggestions")? {
        vm.host
            .suggestions
            .insert(dec.id(at(s, 0)?)?, texts_from(at(s, 1)?)?);
    }
    vm.host.promise_like = dec.opt_id(field(j, "promiseLike")?)?;
    vm.host.unhandled = field_list(j, "unhandled")?
        .iter()
        .map(|u| Ok((dec.id(at(u, 0)?)?, dec.val(at(u, 1)?)?)))
        .collect::<R<_>>()?;
    vm.host.modules_loaded.clear();
    for m in field_list(j, "modules")? {
        vm.host
            .modules_loaded
            .insert(string(at(m, 0)?)?, dec.val(at(m, 1)?)?);
    }
    vm.host.namespaces.clear();
    for m in field_list(j, "namespaces")? {
        vm.host
            .namespaces
            .insert(string(at(m, 0)?)?, dec.val(at(m, 1)?)?);
    }
    // Calls in flight start again: an idempotent one reruns with its key, a started durable one waits on its data.
    for c in field_list(j, "calls")? {
        let start = at(c, 0)?;
        let label = string(at(c, 3)?)?;
        let path = opt_path(at(c, 4)?)?;
        let start = match at(start, 0)?.as_str() {
            Some("again") => host::Start::Again,
            Some("wait") => {
                let durable = path
                    .as_deref()
                    .and_then(|path| vm.host.resolve(path))
                    .is_some_and(|f| matches!(f, Callee::Durable(_)));
                let call = uint(at(c, 2)?)?;
                if !durable {
                    return Err(SnapshotError::new(format!(
                        "The pending durable call {} ({label}) cannot resume because that function is no longer a durable function in this runtime.",
                        vm.host.key(call)
                    )));
                }
                host::Start::Wait(crate::data::Kept(data_from(at(start, 1)?)?))
            }
            _ => return Err(invalid("a call in flight is unknown.")),
        };
        let restart = host::Restart {
            promise: dec.id(at(c, 1)?)?,
            call: uint(at(c, 2)?)?,
            label,
            path,
            args: at(c, 5)?
                .as_array()
                .ok_or_else(|| invalid("a call's arguments are not a list."))?
                .iter()
                .map(host_value_from)
                .collect::<R<_>>()?,
            owner: opt_string(at(c, 6)?)?,
            site: dec.call_site(c.get(7))?,
            start,
            raw: c.get(8).map(texts_from).transpose()?,
        };
        vm.host.restarts.push(restart);
    }
    vm.rebudget();
    Ok(())
}

/// The calls a resumed run restarts, in the order they were in flight, so their futures start on the run's executor.
pub fn restart_calls(vm: &mut Vm) {
    if vm.host.restarts.is_empty() {
        return;
    }
    let span = vm.host_span();
    for r in std::mem::take(&mut vm.host.restarts) {
        host::restart(vm, r);
    }
    vm.end_host_span(span);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_located_error_keeps_its_class_and_message_when_saved() {
        let saved = host_value(&HostError::located("RangeError", "too big"));
        let HostValue::Located(e) = host_value_from(&saved).unwrap() else {
            panic!("expected a located error back");
        };
        assert_eq!(
            (e.name.as_str(), e.message.as_str()),
            (Some("RangeError"), Some("too big"))
        );
    }

    #[test]
    fn data_of_any_depth_saves_and_reads_back_without_recursing() {
        use crate::Data;
        // How deep the data is, taking it apart without recursing, as dropping it would.
        fn depth_of(mut d: Data) -> (usize, Data) {
            let mut n = 0;
            while let Data::Array(mut items) = d {
                d = items.pop().unwrap();
                assert_eq!(items, [Data::Null]);
                n += 1;
            }
            (n, d)
        }
        let leaf = || Data::Object(vec![("k".into(), Data::Bool(true))]);
        let depth = 1_000_000;
        let read = std::thread::Builder::new()
            .stack_size(64 << 10)
            .spawn(move || {
                let mut d = leaf();
                for _ in 0..depth {
                    d = Data::Array(vec![Data::Null, d]);
                }
                let saved = data_value(&d);
                assert_eq!(depth_of(d), (depth, leaf()));
                depth_of(data_from(&saved).unwrap())
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(read, (depth, leaf()));
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn weak_collection_with_namespace_key_is_refused_on_restore() {
        use std::sync::mpsc;

        use crate::{Namespace, ProgramOptions, RunOutcome, Runtime};

        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let rt = Runtime::make().globals(move |_| {
            let tx = tx.clone();
            [
                (
                    "ns",
                    HostValue::Namespace(Namespace::new(
                        |_| Ok(Vec::new()),
                        |_| -> crate::Resolved { crate::Failure::missing("none").into() },
                    )),
                ),
                (
                    "pause",
                    HostValue::Function(
                        HostFunction::new_async(move |_, _| {
                            let tx = tx.clone();
                            async move {
                                let _ = tx.send(());
                                std::future::pending::<()>().await;
                                Ok(HostValue::Undefined)
                            }
                        })
                        .idempotent(),
                    ),
                ),
            ]
        });
        let code = r#"
            const wm = new WeakMap([[{}, 1]])
            const ws = new WeakSet([{}])
            const sub = ns.child
            await pause()
            return [wm.has(sub), ws.has(sub)]
        "#;
        let program = rt.program(code, &ProgramOptions::new());
        let suspender = program.suspender();
        let outcome = std::thread::scope(|s| {
            let h = s.spawn(move || {
                rx.recv().unwrap();
                suspender.suspend(None).unwrap();
            });
            let out = program.run_resumable().unwrap();
            h.join().unwrap();
            out
        });
        let RunOutcome::Suspended(saved) = outcome else {
            panic!("expected suspend");
        };
        let base_heap = saved.state.0["header"]["base"][0].as_u64().unwrap();
        let heap = saved.state.0["state"]["heap"].as_array().unwrap();
        let ns_id = heap
            .iter()
            .enumerate()
            .find_map(|(i, o)| (o[3][0].as_str() == Some("t")).then_some(base_heap + i as u64))
            .expect("namespace object in snapshot");
        for tag in ["wm", "ws"] {
            let mut tampered = saved.state.clone();
            let rest = tampered.0["state"]["heap"].as_array_mut().unwrap();
            let obj = rest
                .iter_mut()
                .find(|o| o[3][0].as_str() == Some(tag))
                .expect("weak collection in snapshot");
            // Replace the key of entry 0 with the namespace object id.
            obj[3][1][1][0][1] = val(&Value::Obj(ns_id as Id));
            tampered.0["header"]["state"] = json!(state_hash(&tampered.0["state"]));
            let err = rt
                .resume(&tampered)
                .err()
                .expect("namespace key must be rejected");
            assert!(
                err.message.contains("cannot be a namespace"),
                "{tag}: unexpected error: {}",
                err.message
            );
        }
    }

    /// The shape `natives` keeps, of a fresh image `change` was applied to.
    fn shape_of(change: impl FnOnce(&mut Vm)) -> u64 {
        shape_with(change, natives())
    }

    fn shape_with(change: impl FnOnce(&mut Vm), natives: &Natives) -> u64 {
        let (mut vm, base) = image();
        change(&mut vm);
        let names: Vec<_> = named_natives().map(|(name, _)| name).collect();
        shape(&mut vm, base, natives, &names)
    }

    fn id_of(shape: u64) -> String {
        format!("{}+{shape:016x}", env!("CARGO_PKG_VERSION"))
    }

    /// `Boolean.prototype.toString` and `valueOf` made the other way around: each at the other's id.
    fn swap_boolean_methods(vm: &mut Vm) {
        let proto = vm.realm.boolean_proto as usize;
        let keys = [vm.atoms.lookup("toString"), vm.atoms.lookup("valueOf")].map(Option::unwrap);
        let at = keys.map(|k| vm.heap[proto].props.find(k, &vm.shapes).unwrap());
        let ids = at.map(
            |i| match vm.heap[proto].props.get_at(i, &vm.shapes).unwrap().value() {
                Value::Obj(id) => id,
                _ => unreachable!(),
            },
        );
        vm.heap[proto]
            .props
            .set_value_at(at[0], Value::Obj(ids[1]), &vm.shapes);
        vm.heap[proto]
            .props
            .set_value_at(at[1], Value::Obj(ids[0]), &vm.shapes);
        let first = std::mem::replace(
            &mut vm.heap[ids[0] as usize],
            Obj::new(None, Kind::Ordinary),
        );
        let second = std::mem::replace(&mut vm.heap[ids[1] as usize], first);
        vm.heap[ids[0] as usize] = second;
    }

    #[test]
    fn a_state_from_a_build_that_made_its_built_ins_in_another_order_is_refused() {
        assert_eq!(id_of(shape_of(|_| {})), build_id());
        let swapped = id_of(shape_of(swap_boolean_methods));
        assert_ne!(swapped, build_id());
        let state = Snapshot(json!({ "format": FORMAT, "header": { "build": swapped } }));
        let message = header(&state).err().unwrap().message;
        assert_eq!(
            message,
            format!(
                "This state was saved by another psychoscript build ({swapped}); this runtime is {}, so it can't resume it.",
                build_id()
            )
        );
    }

    #[test]
    fn the_build_id_holds_no_addresses() {
        // Addresses change with the platform and the build profile, and an optimized build may fold natives with the
        // same code into one: two images, at other addresses, hash the same, and so does one whose natives' addresses
        // are all unknown.
        let shape = shape_of(|_| {});
        assert_eq!(shape, shape_of(|_| {}));
        let unknown = Natives {
            list: natives().list.clone(),
            index: FxHashMap::default(),
            shape: 0,
        };
        assert_eq!(shape, shape_with(|_| {}, &unknown));
    }

    #[test]
    fn host_value_located_with_token_sets_has_token_and_plain_arg_rejects_nested() {
        let located_field = HostValue::Located(Box::new(
            HostError::named("Error", "boom").with_field("tok", HostValue::Token(7)),
        ));
        let flag = std::cell::Cell::new(false);
        let _ = host_value_checked(&located_field, Some(&flag));
        assert!(flag.get(), "Located field token must set has_token");

        let located_cause = HostValue::Located(Box::new(
            HostError::named("Error", "boom").with_cause(HostValue::Token(9)),
        ));
        let flag2 = std::cell::Cell::new(false);
        let _ = host_value_checked(&located_cause, Some(&flag2));
        assert!(flag2.get(), "Located cause token must set has_token");

        let nested_arg = HostValue::object([("inner", HostValue::array([HostValue::Token(1)]))]);
        assert!(!plain_arg(&nested_arg));
        assert!(!plain_arg(&located_field));
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn discarded_temporary_token_does_not_block_session_save_and_restored_regexps_share_compiled() {
        let rt = crate::Runtime::make().globals(|_| {
            [(
                "makeToken",
                HostFunction::direct(|_, _| Ok(crate::Val::token(0x1234))),
            )]
        });
        let src = r#"
            let tmp = { t: makeToken() };
            tmp = null;
            const r1 = /abc_[0-9]+/g;
            const r2 = /abc_[0-9]+/g;
            r1.exec("abc_1 abc_2");
            return {
                check() {
                    return [r1.lastIndex, r2.lastIndex, r1.exec("abc_1 abc_2")[0]];
                },
            };
        "#;
        let (s, started) = rt.session(src, &crate::ProgramOptions::new());
        assert!(started.result.is_ok(), "start failed: {started:?}");

        let snap = s
            .save()
            .expect("discarded unreachable token must not block save");
        let bytes = to_bytes(&snap);
        let decoded = from_bytes(&bytes).expect("from_bytes");
        let mut restored = rt.restore_session(&decoded).expect("restore_session");

        let vm = restored.vm_ref().expect("restored vm");
        let regexps: Vec<&crate::builtins::regexp::RegExpData> = vm
            .heap
            .iter()
            .filter_map(|o| match &o.kind {
                Kind::RegExp(r) if r.source() == "abc_[0-9]+" => Some(r.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(regexps.len(), 2);
        assert!(Arc::ptr_eq(&regexps[0].compiled, &regexps[1].compiled));
        assert_ne!(regexps[0].last_index, regexps[1].last_index);

        let out = restored.call("check", &[]);
        assert_eq!(
            out.result.unwrap().to_json(),
            serde_json::json!([5, 0, "abc_2"])
        );
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn session_save_rejects_dynamically_loaded_stripped_module() {
        let rt = crate::Runtime::make();
        let compiled = rt
            .compile_module("return { answer: () => 42 };", "stripped_dyn.js")
            .expect("compile_module");
        let stripped =
            crate::CompiledModule::from_bytes(&compiled.to_bytes_stripped()).expect("from_bytes");
        assert!(stripped.is_source_stripped());

        let (mut session, init) = rt.session("return {};", &crate::ProgramOptions::new());
        assert!(init.result.is_ok(), "session init: {init:?}");
        let eval = session.eval_compiled(&stripped);
        assert!(eval.result.is_ok(), "eval_compiled: {eval:?}");

        let err = session
            .save()
            .expect_err("saving a session with a dynamically loaded stripped module must fail");
        assert!(
            err.message.contains("stripped_dyn.js") && err.message.contains("without source text"),
            "unexpected save refusal message: {}",
            err.message
        );

        // Re-evaluating a stripped boot module dynamically also refuses save.
        let boot_rt = crate::Runtime::make().boot_modules([stripped.clone()]);
        let (mut boot_session, boot_init) = boot_rt.session(
            "return { get: () => answer() };",
            &crate::ProgramOptions::new(),
        );
        assert!(boot_init.result.is_ok(), "boot session init: {boot_init:?}");
        // Saving with only the immutable boot module succeeds.
        assert!(boot_session.save().is_ok());
        // Dynamically re-evaluating the stripped module records a load entry and refuses save.
        assert!(boot_session.eval_compiled(&stripped).result.is_ok());
        let err2 = boot_session
            .save()
            .expect_err("re-evaluating a stripped boot module dynamically must refuse save");
        assert!(
            err2.message.contains("stripped_dyn.js"),
            "unexpected save refusal message: {}",
            err2.message
        );
    }
}
