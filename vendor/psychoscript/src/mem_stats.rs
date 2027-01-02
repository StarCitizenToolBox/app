//! Detailed heap and VM-table allocation breakdown ([`AllocatedBytes`]) for a PsychoScript VM.
//!
//! Unlike [`crate::heap::measure`] (the portable, deterministic size model for
//! [`crate::Limits::max_heap_bytes`]), this module accounts for real Rust heap allocations:
//! unoccupied `Heap` chunk slabs, per-object `Props` and `Kind` backing buffers, bytecode
//! prototypes and inline caches, shared `Arc` metadata (deduplicated across VMs via a shared
//! pointer set), string/atom interner arenas, VM execution and GC tables, and host bindings.
//!
//! Because some third-party or type-erased structures do not expose their internal allocations,
//! values are a close lower-bound approximation rather than an allocator-exact RSS figure:
//! - Compiled `regress::Regex` automaton tables are opaque and excluded (only `RegExpData`,
//!   deduplicated `Arc<CompiledRegExp>`, `source`, and `flags` lengths are counted).
//! - Heap buffers owned inside type-erased [`LiveSession::set_data`](crate::LiveSession::set_data)
//!   values and [`HostCtx::local_fn`](crate::HostCtx::local_fn) closures are opaque (only the
//!   outer `Box<dyn Any>` / `Rc<dyn Fn>` concrete sizes via `size_of_val` are counted).
//! - `hashbrown` trailing SIMD control-group padding bytes are excluded (bucket count plus one
//!   control byte per bucket is counted).
//! - Excess capacity inside `url::Url` strings and `num_bigint::BigInt` digit buffers is excluded
//!   (active length / limb count is counted).
//! - Opaque `HostFunction`, `DurableFunction`, `Namespace`, and `StreamingResponse` internals are
//!   excluded.
//! - Re-entrant `RefCell::try_borrow` (on `LIVE_STORES` / `object_ids`) and `Mutex::try_lock` (on
//!   `SharedBytes`) return `0` on contention rather than panicking or blocking.

use std::collections::{HashSet, VecDeque};
use std::mem::size_of;
use std::ops::AddAssign;
use std::sync::{Arc, Mutex};

use rustc_hash::{FxHashMap, FxHashSet};

use crate::bytecode::{Capture, FuncProto, ModuleSource, Op, ProtoMeta};
use crate::conversion::Request as ConvertRequest;
use crate::cross::{Cross, Step, Visit};
use crate::data::Data;
use crate::host::{
    FnEntry, HostExtra, HostProviders, InFlight, Queued, Restart, Settled, Settlement,
};
use crate::host_function::{HostError, HostValue, SharedBytes};
use crate::object::{
    AsyncGen, Closure, Combinator, Failure, GenState, Kind, Obj, OrderedMap, OrderedSet,
    PromiseData, Thrown,
};
use crate::strings::{BaseStrings, StrBuf, StrId, Strings};
use crate::value::{Id, Value};
use crate::vm::{Frame, Job, LoadedCodeState, SavedFrame, Vm};

/// Detailed breakdown of approximate heap and VM-table memory allocated by a PsychoScript VM or
/// session, in bytes.
///
/// Use [`LiveSession::allocated_bytes`](crate::LiveSession::allocated_bytes) or
/// [`Session::allocated_bytes`](crate::Session::allocated_bytes) for a single session, or pass a
/// fresh `HashSet<usize>` to `allocated_bytes_dedup` across multiple live sessions sharing
/// `BootImage`, `CompiledModule`, or runtime host globals to avoid double-counting shared `Arc`
/// allocations.
///
/// Results are a close lower-bound approximation; opaque internals are excluded:
/// - `regress::Regex` compiled automaton tables,
/// - nested heap buffers inside type-erased `LiveSession::set_data` / `HostCtx::local_fn`
///   closures (outer `Box<dyn Any>` / `Rc<dyn Fn>` inline sizes are counted via `size_of_val`),
/// - `hashbrown` trailing SIMD control-group padding bytes,
/// - excess capacity inside `url::Url` strings and `num_bigint::BigInt` digit vectors,
/// - opaque `HostFunction` / `DurableFunction` / `Namespace` / `StreamingResponse` internals,
/// - `try_borrow` / `try_lock` entries that are currently borrowed/locked (counted as `0`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllocatedBytes {
    /// Heap object chunk slabs (`chunks` capacities * `size_of::<Obj>()`) plus owned `base` slab.
    pub heap_chunks: usize,
    /// Per-object `Props` and `Kind` dynamic heap allocations (arrays, maps, sets, closures,
    /// buffers, regexes, etc.).
    pub heap_payload: usize,
    /// Per-VM owned bytecode prototypes (`FuncProto` struct, VM-owned `code`, initialized `ic`,
    /// VM-owned `ProtoMeta`, and the `protos` vector capacity).
    pub protos_owned: usize,
    /// Shared `Arc<ProtoMeta>`, shared `Arc<[Op]>` bytecode, and shared `Arc<FuncProto>`
    /// allocations deduplicated across VMs via `seen_shared`.
    pub protos_shared: usize,
    /// String and atom interner arenas (`bufs`, `grow`, `wtf`, `map`, `atom_str`, `atom_index`,
    /// and owned UTF-8/UTF-16 heap buffers).
    pub atoms: usize,
    /// VM execution, global, constant, GC mark/free, pending inbox/result, and loaded-code tables
    /// (`cells`, `stack`, `frames`, `spare_frames`, `globals`, `global_names`, `global_map`,
    /// `consts`, GC mark/free vectors, `loaded_code`, `inbox`, `result_data`, `lends`, etc.).
    pub vm_tables: usize,
    /// Host function tables, shared host globals/modules (deduped via `seen_shared`), in-flight
    /// call payloads, live-session roots, and thread-local `LiveSession` closures and host data.
    pub host: usize,
}

impl AllocatedBytes {
    /// Total allocated bytes across all categories (saturating on overflow).
    pub fn total(&self) -> usize {
        self.heap_chunks
            .saturating_add(self.heap_payload)
            .saturating_add(self.protos_owned)
            .saturating_add(self.protos_shared)
            .saturating_add(self.atoms)
            .saturating_add(self.vm_tables)
            .saturating_add(self.host)
    }
}

impl AddAssign for AllocatedBytes {
    fn add_assign(&mut self, rhs: Self) {
        self.heap_chunks = self.heap_chunks.saturating_add(rhs.heap_chunks);
        self.heap_payload = self.heap_payload.saturating_add(rhs.heap_payload);
        self.protos_owned = self.protos_owned.saturating_add(rhs.protos_owned);
        self.protos_shared = self.protos_shared.saturating_add(rhs.protos_shared);
        self.atoms = self.atoms.saturating_add(rhs.atoms);
        self.vm_tables = self.vm_tables.saturating_add(rhs.vm_tables);
        self.host = self.host.saturating_add(rhs.host);
    }
}

/// Control-block overhead of `Arc<T>` / `Rc<T>` (strong + weak reference counts).
#[inline]
pub(crate) const fn arc_overhead() -> usize {
    size_of::<usize>().saturating_mul(2)
}

#[inline]
pub(crate) fn vec_bytes<T>(v: &Vec<T>) -> usize {
    v.capacity().saturating_mul(size_of::<T>())
}

#[inline]
fn deque_bytes<T>(d: &VecDeque<T>) -> usize {
    d.capacity().saturating_mul(size_of::<T>())
}

/// Approximate bucket-table allocation for `hashbrown`-backed `HashMap`/`HashSet` with entry type
/// `T` (`(K, V)` for maps, `K` for sets) and `capacity() == cap` (excluding trailing SIMD control
/// group padding).
#[inline]
pub(crate) fn hash_table_bytes<T>(cap: usize) -> usize {
    if cap == 0 {
        return 0;
    }
    let buckets = cap
        .saturating_mul(8)
        .div_ceil(7)
        .max(4)
        .checked_next_power_of_two()
        .unwrap_or(cap);
    buckets.saturating_mul(size_of::<T>().saturating_add(1))
}

#[inline]
fn arc_addr<T>(arc: &Arc<T>) -> usize {
    Arc::as_ptr(arc) as usize
}

#[inline]
fn arc_str_addr(arc: &Arc<str>) -> usize {
    Arc::as_ptr(arc) as *const u8 as usize
}

#[inline]
fn arc_slice_addr<T>(arc: &Arc<[T]>) -> usize {
    Arc::as_ptr(arc) as *const T as usize
}

/// Accounts for an `Arc<str>`, deduplicating via `seen_shared` when shared externally.
fn arc_str_bytes(s: &Arc<str>, seen_shared: &mut HashSet<usize>) -> usize {
    if Arc::strong_count(s) == 1 || seen_shared.insert(arc_str_addr(s)) {
        arc_overhead().saturating_add(s.len())
    } else {
        0
    }
}

/// Accounts for an `Arc<[T]>` control block + slice payload, deduplicating via `seen_shared` when
/// shared. Pass `count_empty = false` when skipping empty slices (e.g. shared `vm.no_upvals`
/// references on closures/frames).
pub(crate) fn arc_slice_bytes<T>(
    slice: &Arc<[T]>,
    seen_shared: &mut HashSet<usize>,
    count_empty: bool,
) -> usize {
    if !count_empty && slice.is_empty() {
        return 0;
    }
    if Arc::strong_count(slice) == 1 || seen_shared.insert(arc_slice_addr(slice)) {
        arc_overhead().saturating_add(slice.len().saturating_mul(size_of::<T>()))
    } else {
        0
    }
}

fn shared_bytes_bytes(sb: &SharedBytes, seen_shared: &mut HashSet<usize>) -> usize {
    if sb.is_unique() || seen_shared.insert(sb.addr()) {
        arc_overhead()
            .saturating_add(size_of::<Mutex<Vec<u8>>>())
            .saturating_add(sb.try_capacity())
    } else {
        0
    }
}

/// Accounts for a shared `Arc<CompiledRegExp>` control block, struct, and escaped `source`/`flags`
/// slices, deduplicating via `seen_shared` when shared across RegExp instances or the VM cache.
pub(crate) fn compiled_regexp_bytes(
    compiled: &Arc<crate::builtins::regexp::CompiledRegExp>,
    seen_shared: &mut HashSet<usize>,
) -> usize {
    if Arc::strong_count(compiled) == 1 || seen_shared.insert(arc_addr(compiled)) {
        arc_overhead()
            .saturating_add(size_of::<crate::builtins::regexp::CompiledRegExp>())
            .saturating_add(compiled.source.len())
            .saturating_add(compiled.flags.len())
    } else {
        0
    }
}

/// Iteratively accounts for heap allocations inside a [`HostValue`] without recursing on the call
/// stack, deduplicating shared `TypedArray` buffers via `seen_shared`.
fn host_value_bytes(root: &HostValue, seen_shared: &mut HashSet<usize>) -> usize {
    let mut total = 0usize;
    let mut stack: Vec<&HostValue> = vec![root];
    while let Some(v) = stack.pop() {
        match v {
            HostValue::Undefined
            | HostValue::Null
            | HostValue::Bool(_)
            | HostValue::Number(_)
            | HostValue::Date(_)
            | HostValue::Function(_)
            | HostValue::Durable(_)
            | HostValue::Namespace(_)
            | HostValue::Response(_)
            | HostValue::FunctionMarker
            | HostValue::Interrupt
            | HostValue::Token(_) => {}
            HostValue::String(s) => {
                total = total.saturating_add(s.heap_bytes());
            }
            #[cfg(feature = "labels")]
            HostValue::Labeled(l) => {
                total = total
                    .saturating_add(size_of::<crate::LabeledValue>())
                    .saturating_add(l.labels().len() * size_of::<crate::Label>());
                stack.push(l.value());
            }
            HostValue::Array(items) => {
                total = total.saturating_add(vec_bytes(items));
                for item in items.iter().flatten() {
                    stack.push(item);
                }
            }
            HostValue::Object(fields) => {
                total = total.saturating_add(vec_bytes(fields));
                for (k, val) in fields {
                    total = total.saturating_add(k.heap_bytes());
                    stack.push(val);
                }
            }
            HostValue::Map(entries) => {
                total = total.saturating_add(vec_bytes(entries));
                for (k, val) in entries {
                    stack.push(k);
                    stack.push(val);
                }
            }
            HostValue::Set(items) => {
                total = total.saturating_add(vec_bytes(items));
                for item in items {
                    stack.push(item);
                }
            }
            HostValue::Error(e) | HostValue::Located(e) => {
                total = total
                    .saturating_add(size_of::<HostError>())
                    .saturating_add(e.name.heap_bytes())
                    .saturating_add(e.message.heap_bytes())
                    .saturating_add(vec_bytes(&e.fields));
                if let Some(cause) = e.cause.as_deref() {
                    total = total.saturating_add(size_of::<HostValue>());
                    stack.push(cause);
                }
                for (k, val) in &e.fields {
                    total = total.saturating_add(k.heap_bytes());
                    stack.push(val);
                }
            }
            HostValue::Failure(f) => {
                total = total
                    .saturating_add(f.kind.capacity())
                    .saturating_add(f.message.heap_bytes())
                    .saturating_add(vec_bytes(&f.suggestions));
                for s in &f.suggestions {
                    total = total.saturating_add(s.heap_bytes());
                }
            }
            HostValue::RegExp { source, flags } => {
                total = total
                    .saturating_add(source.heap_bytes())
                    .saturating_add(flags.capacity());
            }
            HostValue::Url(s) => {
                total = total.saturating_add(s.capacity());
            }
            HostValue::SearchParams(list) | HostValue::Headers(list) => {
                total = total.saturating_add(vec_bytes(list));
                for (k, val) in list {
                    total = total
                        .saturating_add(k.capacity())
                        .saturating_add(val.capacity());
                }
            }
            HostValue::Bytes(b) | HostValue::Buffer(b) => {
                total = total.saturating_add(vec_bytes(b));
            }
            HostValue::TypedArray(ta) => {
                total = total.saturating_add(shared_bytes_bytes(&ta.buf, seen_shared));
            }
        }
    }
    total
}

/// Iteratively accounts for heap allocations inside a [`Data`] value without recursing on the call
/// stack.
fn data_bytes(root: &Data) -> usize {
    let mut total = 0usize;
    let mut stack: Vec<&Data> = vec![root];
    while let Some(d) = stack.pop() {
        match d {
            Data::Null | Data::Bool(_) | Data::Number(_) | Data::FunctionMarker => {}
            Data::String(s) => {
                total = total.saturating_add(s.heap_bytes());
            }
            Data::Array(items) => {
                total = total.saturating_add(vec_bytes(items));
                for item in items {
                    stack.push(item);
                }
            }
            Data::Object(fields) => {
                total = total.saturating_add(vec_bytes(fields));
                for (k, val) in fields {
                    total = total.saturating_add(k.heap_bytes());
                    stack.push(val);
                }
            }
        }
    }
    total
}

fn settlement_bytes(s: &Settlement, seen_shared: &mut HashSet<usize>) -> usize {
    match s {
        Settlement::Undefined | Settlement::Interrupted => 0,
        Settlement::Failure(f) => f.heap_bytes(),
        Settlement::Host(settled) => {
            let mut bytes = size_of::<Settled>()
                .saturating_add(settled.label.capacity())
                .saturating_add(settled.owner.as_ref().map_or(0, String::capacity));
            match &*settled.result {
                Ok(v) | Err(v) => {
                    bytes = bytes.saturating_add(host_value_bytes(v, seen_shared));
                }
            }
            bytes
        }
        Settlement::Lost(msg, _) => msg.capacity(),
    }
}

/// Records an internal `Arc<FuncProto>` reference inside this VM when `strong_count > 1` so we
/// can distinguish VM-owned prototypes referenced by internal closures/frames from prototypes
/// shared externally (e.g. via `BootImage` or `Compiled`).
#[inline]
fn record_internal_proto(p: &Arc<FuncProto>, counts: &mut FxHashMap<usize, usize>) {
    if Arc::strong_count(p) > 1 {
        *counts.entry(arc_addr(p)).or_insert(0) += 1;
    }
}

fn record_saved_frame_protos(sf: &SavedFrame, counts: &mut FxHashMap<usize, usize>) {
    if let Some(f) = sf.frame.as_deref() {
        record_internal_proto(&f.func, counts);
    }
    for f in &sf.above {
        record_internal_proto(&f.func, counts);
    }
}

fn thrown_bytes(t: &Thrown) -> usize {
    size_of::<Thrown>().saturating_add(t.trace.as_ref().map_or(0, String::capacity))
}

fn frame_bytes(f: &Frame, seen_shared: &mut HashSet<usize>) -> usize {
    size_of::<Frame>()
        .saturating_add(f.extra.len().saturating_mul(size_of::<Value>()))
        .saturating_add(arc_slice_bytes(&f.upvals, seen_shared, false))
}

fn saved_frame_bytes(sf: &SavedFrame, seen_shared: &mut HashSet<usize>) -> usize {
    let mut bytes = size_of::<SavedFrame>()
        .saturating_add(vec_bytes(&sf.stack))
        .saturating_add(vec_bytes(&sf.handlers))
        .saturating_add(vec_bytes(&sf.above))
        .saturating_add(vec_bytes(&sf.splits));
    if let Some(f) = sf.frame.as_deref() {
        bytes = bytes.saturating_add(frame_bytes(f, seen_shared));
    }
    for f in &sf.above {
        bytes = bytes.saturating_add(frame_bytes(f, seen_shared));
    }
    bytes
}

fn gen_state_bytes(g: &GenState, seen_shared: &mut HashSet<usize>) -> usize {
    match g {
        GenState::Suspended(sf) | GenState::Running(sf) => saved_frame_bytes(sf, seen_shared),
        GenState::Done => 0,
    }
}

fn visit_bytes(v: &Visit) -> usize {
    match &v.step {
        Step::Start | Step::Array { .. } => 0,
        Step::Object { names, .. } => vec_bytes(names),
    }
}

fn obj_payload_bytes(
    o: &Obj,
    seen_shared: &mut HashSet<usize>,
    internal_protos: Option<&mut FxHashMap<usize, usize>>,
) -> usize {
    let props_bytes = o.props.heap_bytes(seen_shared);
    let kind_bytes = match &o.kind {
        #[cfg(feature = "labels")]
        Kind::Labeled { .. } => 0,
        #[cfg(feature = "labels")]
        Kind::LabeledFrom(f) => {
            size_of::<crate::object::LabeledFrom>()
                + match &f.op {
                    std::borrow::Cow::Owned(op) => op.capacity(),
                    std::borrow::Cow::Borrowed(_) => 0,
                }
                + match &f.inputs {
                    crate::object::FromInputs::Many(inputs) => {
                        inputs.len() * size_of::<(crate::value::Value, u32)>()
                    }
                    crate::object::FromInputs::Two(..) => 0,
                }
        }
        #[cfg(feature = "labels")]
        Kind::LabeledText(t) => {
            size_of::<crate::object::LabeledText>()
                + match &t.parts {
                    crate::object::TextParts::One(_) => 0,
                    crate::object::TextParts::Many(parts) => {
                        parts.len() * size_of::<crate::object::TextPart>()
                    }
                }
        }
        Kind::Ordinary
        | Kind::Native { .. }
        | Kind::ArrayIter { .. }
        | Kind::MapIter { .. }
        | Kind::StrIter { .. }
        | Kind::Namespace(_)
        | Kind::Resolvers { .. }
        | Kind::Date(_)
        | Kind::ExoticIter { .. }
        | Kind::AsyncFromSync { .. } => 0,
        Kind::Array(items) | Kind::Arguments(items) => vec_bytes(items),
        Kind::Closure(c) => {
            if let Some(counts) = internal_protos {
                record_internal_proto(&c.proto, counts);
            }
            size_of::<Closure>().saturating_add(arc_slice_bytes(&c.upvals, seen_shared, false))
        }
        Kind::Bound(b) => size_of::<(Value, Value, Vec<Value>)>().saturating_add(vec_bytes(&b.2)),
        Kind::Error(e) => e.as_deref().map_or(0, |f| {
            size_of::<Failure>()
                .saturating_add(f.message.capacity())
                .saturating_add(f.trace.as_ref().map_or(0, String::capacity))
        }),
        Kind::Promise(p) => size_of::<PromiseData>()
            .saturating_add(p.reactions.heap_bytes())
            .saturating_add(p.thrown.as_deref().map_or(0, thrown_bytes)),
        Kind::Map(m) | Kind::WeakMap(m) => size_of::<OrderedMap>().saturating_add(m.heap_bytes()),
        Kind::Set(s) | Kind::WeakSet(s) => size_of::<OrderedSet>().saturating_add(s.heap_bytes()),
        Kind::Generator(g) => {
            if let Some(counts) = internal_protos
                && let GenState::Suspended(sf) | GenState::Running(sf) = g
            {
                record_saved_frame_protos(sf, counts);
            }
            gen_state_bytes(g, seen_shared)
        }
        Kind::ListIter { items, .. } => arc_slice_bytes(items, seen_shared, false),
        Kind::HostItems(_) => size_of::<[Value; 3]>(),
        Kind::Combinator(c) => size_of::<Combinator>().saturating_add(vec_bytes(&c.values)),
        Kind::RegExp(r) => size_of::<crate::builtins::regexp::RegExpData>()
            .saturating_add(compiled_regexp_bytes(&r.compiled, seen_shared)),
        Kind::Bytes(_) => size_of::<crate::builtins::bytes::Bytes>(),
        Kind::Storage(data) => vec_bytes(data),
        Kind::TextDecoder(d) => {
            size_of::<crate::builtins::bytes::Decoder>().saturating_add(vec_bytes(&d.queued))
        }
        Kind::IterHelper(_) => size_of::<crate::builtins::iterator::Helper>(),
        Kind::Url(u) => {
            size_of::<crate::builtins::web::UrlData>().saturating_add(u.url.as_str().len())
        }
        Kind::SearchParams(p) => {
            let mut b =
                size_of::<crate::builtins::web::Params>().saturating_add(vec_bytes(&p.list));
            for (k, v) in &p.list {
                b = b.saturating_add(k.capacity()).saturating_add(v.capacity());
            }
            b
        }
        Kind::Headers(h) => {
            let mut b =
                size_of::<crate::builtins::web::HeaderList>().saturating_add(vec_bytes(&h.list));
            for (k, v) in &h.list {
                b = b.saturating_add(k.capacity()).saturating_add(v.capacity());
            }
            b
        }
        Kind::Cross(c) => {
            let mut b = size_of::<Cross>()
                .saturating_add(vec_bytes(&c.roots))
                .saturating_add(vec_bytes(&c.crossed))
                .saturating_add(vec_bytes(&c.stack))
                .saturating_add(vec_bytes(&c.ancestors));
            for v in &c.stack {
                b = b.saturating_add(visit_bytes(v));
            }
            b
        }
        Kind::AsyncGenerator(ag) => {
            if let Some(counts) = internal_protos
                && let GenState::Suspended(sf) | GenState::Running(sf) = &ag.state
            {
                record_saved_frame_protos(sf, counts);
            }
            size_of::<AsyncGen>()
                .saturating_add(gen_state_bytes(&ag.state, seen_shared))
                .saturating_add(deque_bytes(&ag.queue))
        }
        Kind::Accessor(_) => 0,
        Kind::BigInt(n) => match n {
            crate::builtins::bigint::BigNum::Small(_) => 0,
            crate::builtins::bigint::BigNum::Large(b) => {
                size_of::<num_bigint::BigInt>().saturating_add(bigint_limbs_bytes(b))
            }
        },
    };
    props_bytes.saturating_add(kind_bytes)
}

/// `num_bigint::BigInt` stores magnitude in `Vec<BigDigit>` (`u32` limbs; 4 bytes per limb).
/// Excess vector capacity is excluded.
fn bigint_limbs_bytes(b: &num_bigint::BigInt) -> usize {
    let bits = usize::try_from(b.bits()).unwrap_or(usize::MAX);
    bits.div_ceil(32).saturating_mul(4)
}

fn proto_struct_bytes(p: &FuncProto) -> usize {
    arc_overhead()
        .saturating_add(size_of::<FuncProto>())
        .saturating_add(p.ic.heap_bytes())
}

fn proto_code_bytes(code: &Arc<[Op]>) -> usize {
    arc_overhead().saturating_add(code.len().saturating_mul(size_of::<Op>()))
}

fn proto_meta_bytes(m: &ProtoMeta) -> usize {
    let mut bytes = arc_overhead()
        .saturating_add(size_of::<ProtoMeta>())
        .saturating_add(m.pos.len().saturating_mul(size_of::<u32>()))
        .saturating_add(m.captures.len().saturating_mul(size_of::<Capture>()))
        .saturating_add(m.callees.len().saturating_mul(size_of::<(u32, Box<str>)>()))
        .saturating_add(m.sites.len().saturating_mul(size_of::<(u32, [u32; 2])>()));
    for (_, name) in &m.callees {
        bytes = bytes.saturating_add(name.len());
    }
    bytes
}

fn base_strings_bytes(base: &Arc<BaseStrings>, seen_shared: &mut HashSet<usize>) -> usize {
    if Arc::ptr_eq(base, &crate::builtins::image().atoms) || !seen_shared.insert(arc_addr(base)) {
        return 0;
    }
    let bufs_bytes = base.bufs.len().saturating_mul(size_of::<StrBuf>());
    let wtf_bytes = base.wtf.len().saturating_mul(size_of::<Box<[u16]>>());
    let map_bytes = base.map.allocation_size();
    let atom_str_bytes = base.atom_str.len().saturating_mul(size_of::<StrId>());
    let atom_idx_bytes = base.atom_index.len().saturating_mul(size_of::<u32>());
    let mut bytes = arc_overhead()
        .saturating_add(size_of::<BaseStrings>())
        .saturating_add(bufs_bytes)
        .saturating_add(wtf_bytes)
        .saturating_add(map_bytes)
        .saturating_add(atom_str_bytes)
        .saturating_add(atom_idx_bytes);

    for buf in base.bufs.iter() {
        bytes = bytes.saturating_add(buf.owned_heap_bytes());
    }
    for w in base.wtf.iter() {
        bytes = bytes.saturating_add(w.len().saturating_mul(size_of::<u16>()));
    }
    bytes
}

fn atoms_bytes(atoms: &Strings, seen_shared: &mut HashSet<usize>) -> usize {
    let mut bytes = atoms
        .base()
        .map_or(0, |base| base_strings_bytes(base, seen_shared))
        .saturating_add(vec_bytes(&atoms.bufs))
        .saturating_add(vec_bytes(&atoms.grow))
        .saturating_add(atoms.wtf.heap_bytes())
        .saturating_add(atoms.map.allocation_size())
        .saturating_add(vec_bytes(&atoms.atom_str))
        .saturating_add(vec_bytes(&atoms.atom_index));

    for buf in &atoms.bufs {
        bytes = bytes.saturating_add(buf.owned_heap_bytes());
    }
    for g in &atoms.grow {
        bytes = bytes.saturating_add(g.capacity());
    }
    bytes
}

fn job_bytes(job: &Job) -> usize {
    match job {
        Job::Reaction { thrown, .. } => thrown.as_deref().map_or(0, thrown_bytes),
        Job::Thenable { .. } => 0,
    }
}

fn module_source_bytes(src: &Arc<ModuleSource>, seen_shared: &mut HashSet<usize>) -> usize {
    if Arc::strong_count(src) == 1 || seen_shared.insert(arc_addr(src)) {
        arc_overhead()
            .saturating_add(size_of::<ModuleSource>())
            .saturating_add(arc_str_bytes(&src.name, seen_shared))
            .saturating_add(arc_str_bytes(&src.code, seen_shared))
    } else {
        0
    }
}

fn loaded_code_bytes(lc: &LoadedCodeState, seen_shared: &mut HashSet<usize>) -> usize {
    let mut bytes = size_of::<LoadedCodeState>()
        .saturating_add(vec_bytes(&lc.sources))
        .saturating_add(vec_bytes(&lc.loads));
    for src in &lc.sources {
        bytes = bytes.saturating_add(module_source_bytes(src, seen_shared));
    }
    bytes
}

fn host_bytes(vm: &Vm, seen_shared: &mut HashSet<usize>) -> usize {
    let h = &vm.host;
    let mut bytes = vec_bytes(&h.functions)
        .saturating_add(vec_bytes(&h.calls))
        .saturating_add(vec_bytes(&h.results))
        .saturating_add(vec_bytes(&h.restarts))
        .saturating_add(vec_bytes(&h.queued))
        .saturating_add(hash_table_bytes::<(Id, Vec<crate::HostString>)>(
            h.suggestions.capacity(),
        ))
        .saturating_add(vec_bytes(&h.unhandled))
        .saturating_add(hash_table_bytes::<(String, Value)>(
            h.modules_loaded.capacity(),
        ))
        .saturating_add(hash_table_bytes::<(String, Value)>(h.namespaces.capacity()))
        .saturating_add(hash_table_bytes::<(
            crate::strings::Atom,
            (crate::Namespace, Vec<crate::HostString>),
        )>(h.host_namespaces.capacity()));

    // Shared runtime globals & module aliases (`Arc<[...]>`), deduplicated across VMs.
    if !h.globals.is_empty()
        && (Arc::strong_count(&h.globals) == 1 || seen_shared.insert(arc_slice_addr(&h.globals)))
    {
        bytes = bytes.saturating_add(arc_overhead()).saturating_add(
            h.globals
                .len()
                .saturating_mul(size_of::<(String, HostValue)>()),
        );
        for (name, val) in h.globals.iter() {
            bytes = bytes
                .saturating_add(name.capacity())
                .saturating_add(host_value_bytes(val, seen_shared));
        }
    }
    if !h.modules.is_empty()
        && (Arc::strong_count(&h.modules) == 1 || seen_shared.insert(arc_slice_addr(&h.modules)))
    {
        bytes = bytes.saturating_add(arc_overhead()).saturating_add(
            h.modules
                .len()
                .saturating_mul(size_of::<(String, String)>()),
        );
        for (spec, target) in h.modules.iter() {
            bytes = bytes
                .saturating_add(spec.capacity())
                .saturating_add(target.capacity());
        }
    }

    for entry in &h.functions {
        bytes = bytes.saturating_add(fn_entry_bytes(entry));
    }
    for call in &h.calls {
        bytes = bytes.saturating_add(in_flight_bytes(call, seen_shared));
    }
    for res in &h.results {
        bytes = bytes
            .saturating_add(res.owner.capacity())
            .saturating_add(host_value_bytes(&res.value, seen_shared));
    }
    for restart in &h.restarts {
        bytes = bytes.saturating_add(restart_bytes(restart, seen_shared));
    }
    for queued in &h.queued {
        match queued {
            Queued::Call(_, _, r, _) => {
                bytes = bytes
                    .saturating_add(size_of::<Restart>())
                    .saturating_add(restart_bytes(r, seen_shared));
            }
            Queued::Work(_, _, inf) => {
                bytes = bytes
                    .saturating_add(size_of::<InFlight>())
                    .saturating_add(in_flight_bytes(inf, seen_shared));
            }
        }
    }
    for list in h.suggestions.values() {
        bytes = bytes.saturating_add(vec_bytes(list));
        for s in list {
            bytes = bytes.saturating_add(s.heap_bytes());
        }
    }
    for k in h.modules_loaded.keys() {
        bytes = bytes.saturating_add(k.capacity());
    }
    for k in h.namespaces.keys() {
        bytes = bytes.saturating_add(k.capacity());
    }
    for (_, path) in h.host_namespaces.values() {
        bytes = bytes.saturating_add(vec_bytes(path));
        for s in path {
            bytes = bytes.saturating_add(s.heap_bytes());
        }
    }
    if h.offload.is_some() {
        bytes = bytes.saturating_add(size_of::<crate::offload::Offload>());
    }
    if h.providers.is_some() {
        bytes = bytes.saturating_add(size_of::<HostProviders>());
    }
    if let Some(extra) = h.extra.as_deref() {
        bytes = bytes.saturating_add(size_of::<HostExtra>());
        if !extra.scope_ids.is_empty()
            && (Arc::strong_count(&extra.scope_ids) == 1
                || seen_shared.insert(arc_slice_addr(&extra.scope_ids)))
        {
            bytes = bytes
                .saturating_add(arc_overhead())
                .saturating_add(extra.scope_ids.len().saturating_mul(size_of::<String>()));
            for s in extra.scope_ids.iter() {
                bytes = bytes.saturating_add(s.capacity());
            }
        }
    }
    if let Some(live) = vm.live.as_deref() {
        bytes = bytes
            .saturating_add(live.table_bytes())
            .saturating_add(crate::live_session::live_store_bytes(live.live_id));
    }
    if vm.pending_block.is_some() {
        bytes = bytes.saturating_add(size_of::<crate::host::PendingBlock>());
    }
    bytes
}

fn fn_entry_bytes(e: &FnEntry) -> usize {
    let mut b = e.label.capacity();
    if let Some(path) = &e.path {
        b = b.saturating_add(vec_bytes(path));
        for s in path {
            b = b.saturating_add(s.heap_bytes());
        }
    }
    if let Some(owner) = &e.owner {
        b = b.saturating_add(owner.capacity());
    }
    b
}

fn in_flight_bytes(c: &InFlight, seen_shared: &mut HashSet<usize>) -> usize {
    let mut b = c
        .label
        .capacity()
        .saturating_add(vec_bytes(&c.args))
        .saturating_add(c.owner.as_ref().map_or(0, String::capacity));
    for arg in &c.args {
        b = b.saturating_add(host_value_bytes(arg, seen_shared));
    }
    if let Some(path) = &c.path {
        b = b.saturating_add(vec_bytes(path));
        for s in path {
            b = b.saturating_add(s.heap_bytes());
        }
    }
    if let Some(raw) = &c.raw {
        b = b.saturating_add(vec_bytes(raw));
        for s in raw {
            b = b.saturating_add(s.heap_bytes());
        }
    }
    b
}

fn restart_bytes(r: &Restart, seen_shared: &mut HashSet<usize>) -> usize {
    let mut b = r
        .label
        .capacity()
        .saturating_add(vec_bytes(&r.args))
        .saturating_add(r.owner.as_ref().map_or(0, String::capacity));
    for arg in &r.args {
        b = b.saturating_add(host_value_bytes(arg, seen_shared));
    }
    if let Some(path) = &r.path {
        b = b.saturating_add(vec_bytes(path));
        for s in path {
            b = b.saturating_add(s.heap_bytes());
        }
    }
    if let Some(raw) = &r.raw {
        b = b.saturating_add(vec_bytes(raw));
        for s in raw {
            b = b.saturating_add(s.heap_bytes());
        }
    }
    b
}

/// Computes a detailed approximate allocation breakdown for `vm`, deduplicating shared `Arc`
/// allocations (`Arc<ProtoMeta>`, `Arc<FuncProto>`, shared module sources, shared host
/// globals/buffers, etc.) against `seen_shared`.
pub(crate) fn measure_allocated(vm: &Vm, seen_shared: &mut HashSet<usize>) -> AllocatedBytes {
    // 1. Heap chunk slabs (owned chunks + Base::Own + deduplicated Base::Boot).
    let mut heap_chunks = vm.heap.chunk_slab_bytes();

    // 2. Per-object Props + Kind payloads; simultaneously record internal `Arc<FuncProto>`
    //    references from closures and suspended/running generator frames.
    let mut internal_protos: FxHashMap<usize, usize> = FxHashMap::default();
    let mut heap_payload = 0usize;
    for obj in vm.heap.owned_objs() {
        let bytes = obj_payload_bytes(obj, seen_shared, Some(&mut internal_protos));
        heap_payload = heap_payload.saturating_add(bytes);
    }
    if let Some(boot_objs) = vm.heap.boot_base()
        && seen_shared.insert(arc_slice_addr(boot_objs))
    {
        heap_chunks = heap_chunks
            .saturating_add(arc_overhead())
            .saturating_add(boot_objs.len().saturating_mul(size_of::<Obj>()));
        for obj in boot_objs.iter() {
            let bytes = obj_payload_bytes(obj, seen_shared, Some(&mut internal_protos));
            heap_payload = heap_payload.saturating_add(bytes);
        }
    }

    // 3. VM execution/global/GC tables (also records internal `Arc<FuncProto>` refs on frames
    //    and coroutines).
    let mut vm_tables = vec_bytes(&vm.cells)
        .saturating_add(vec_bytes(&vm.stack))
        .saturating_add(vec_bytes(&vm.frames))
        .saturating_add(vec_bytes(&vm.spare_frames))
        .saturating_add(vec_bytes(&vm.handlers))
        .saturating_add(vec_bytes(&vm.globals))
        .saturating_add(vec_bytes(&vm.global_names))
        .saturating_add(hash_table_bytes::<(crate::strings::Atom, Value)>(
            vm.global_map.capacity(),
        ))
        .saturating_add(vec_bytes(&vm.consts))
        .saturating_add(vec_bytes(&vm.templates))
        .saturating_add(vec_bytes(&vm.template_objs))
        .saturating_add(deque_bytes(&vm.jobs))
        .saturating_add(deque_bytes(&vm.inbox))
        .saturating_add(vec_bytes(&vm.coroutines))
        .saturating_add(vec_bytes(&vm.free_coroutines))
        .saturating_add(vec_bytes(&vm.logs))
        .saturating_add(size_of::<crate::Limits>())
        .saturating_add(vec_bytes(&vm.arg_pool))
        .saturating_add(vec_bytes(&vm.concat_parts))
        .saturating_add(match &vm.char_strs {
            std::borrow::Cow::Borrowed(_) => 0,
            std::borrow::Cow::Owned(v) => vec_bytes(v),
        })
        .saturating_add(arc_slice_bytes(&vm.no_upvals, seen_shared, true))
        .saturating_add(arc_str_bytes(&vm.code, seen_shared))
        .saturating_add(deque_bytes(&vm.replay))
        .saturating_add(vec_bytes(&vm.reads.table))
        .saturating_add(vec_bytes(&vm.reads.missing))
        .saturating_add(vm.heap.marks_bytes())
        .saturating_add(vm.gc.table_bytes())
        .saturating_add(vm.atoms.gc.table_bytes())
        .saturating_add(vm.bigints.heap_bytes())
        .saturating_add(vm.shapes.heap_bytes())
        .saturating_add(vec_bytes(&vm.lazy_builtins))
        .saturating_add(vec_bytes(&vm.lends));

    for f in &vm.frames {
        record_internal_proto(&f.func, &mut internal_protos);
        vm_tables = vm_tables.saturating_add(frame_bytes(f, seen_shared));
    }
    for f in &vm.spare_frames {
        record_internal_proto(&f.func, &mut internal_protos);
        vm_tables = vm_tables.saturating_add(frame_bytes(f, seen_shared));
    }
    for t in &vm.templates {
        vm_tables = vm_tables
            .saturating_add(vec_bytes(&t.cooked))
            .saturating_add(vec_bytes(&t.raw));
    }
    for job in &vm.jobs {
        vm_tables = vm_tables.saturating_add(job_bytes(job));
    }
    for (_, settlement) in &vm.inbox {
        vm_tables = vm_tables.saturating_add(settlement_bytes(settlement, seen_shared));
    }
    for c in &vm.coroutines {
        if let Some(sf) = c.saved.as_deref() {
            record_saved_frame_protos(sf, &mut internal_protos);
            vm_tables = vm_tables.saturating_add(saved_frame_bytes(sf, seen_shared));
        }
    }
    for line in &vm.logs {
        vm_tables = vm_tables.saturating_add(line.capacity());
    }
    // The run's labels: their sets, the frames running in label mode and the built-ins' classes (`label_vm.rs`).
    #[cfg(feature = "labels")]
    {
        vm_tables = vm_tables.saturating_add(vm.label_state_bytes());
    }
    if let Some((_, msg)) = &vm.fatal {
        vm_tables = vm_tables.saturating_add(msg.capacity());
    }
    if let Some(data) = &vm.result_data {
        vm_tables = vm_tables.saturating_add(data_bytes(data));
    }
    for v in &vm.arg_pool {
        vm_tables = vm_tables.saturating_add(vec_bytes(v));
    }
    if let Some(t) = vm.thrown.as_deref() {
        vm_tables = vm_tables
            .saturating_add(size_of::<(Value, Thrown)>())
            .saturating_add(t.1.trace.as_ref().map_or(0, String::capacity));
    }
    if let Some(req) = &vm.convert_req {
        let req_bytes = match req {
            ConvertRequest::One(_, _) => 0,
            ConvertRequest::List(vals, hints, _) => {
                vec_bytes(vals).saturating_add(vec_bytes(hints))
            }
            ConvertRequest::Read(pairs) => vec_bytes(pairs),
        };
        vm_tables = vm_tables.saturating_add(req_bytes);
    }
    for (_, sb) in &vm.lends {
        vm_tables = vm_tables.saturating_add(shared_bytes_bytes(sb, seen_shared));
    }
    if vm.heap_meter.is_some() {
        vm_tables = vm_tables.saturating_add(size_of::<crate::heap::HeapMeter>());
    }
    if vm.cpu.is_some() {
        vm_tables = vm_tables.saturating_add(size_of::<crate::cpu::CpuMeter>());
    }
    if vm.slice.is_some() {
        vm_tables = vm_tables.saturating_add(size_of::<crate::cpu::Slice>());
    }
    if let Some(c) = vm.console.as_deref() {
        vm_tables = vm_tables
            .saturating_add(size_of::<crate::builtins::object::ConsoleState>())
            .saturating_add(vec_bytes(&c.counts))
            .saturating_add(vec_bytes(&c.timers))
            .saturating_add(c.indent.capacity());
        for (s, _) in &c.counts {
            vm_tables = vm_tables.saturating_add(s.capacity());
        }
        for (s, _) in &c.timers {
            vm_tables = vm_tables.saturating_add(s.capacity());
        }
    }
    if vm.session.is_some() {
        vm_tables = vm_tables.saturating_add(size_of::<crate::session::SessionState>());
    }
    if let Some(lc) = vm.loaded_code.as_deref() {
        vm_tables = vm_tables.saturating_add(loaded_code_bytes(lc, seen_shared));
    }
    if let Ok(oids) = vm.object_ids.try_borrow()
        && let Some(oids) = oids.as_deref()
    {
        vm_tables = vm_tables.saturating_add(oids.table_bytes());
    }
    if let Some(rg) = vm.resolved_globals.as_deref() {
        vm_tables = vm_tables
            .saturating_add(size_of::<FxHashSet<crate::strings::Atom>>())
            .saturating_add(hash_table_bytes::<crate::strings::Atom>(rg.capacity()));
    }
    if let Some(cache) = vm.regexp_cache.as_deref() {
        vm_tables = vm_tables.saturating_add(cache.heap_bytes(seen_shared));
    }

    // 4. Prototypes (`protos_owned` vs `protos_shared`), using internal refcounts so closures
    //    inside this VM do not cause owned `Arc<FuncProto>` to be misclassified as shared.
    for p in &vm.protos {
        record_internal_proto(p, &mut internal_protos);
    }
    record_internal_proto(&vm.native_proto, &mut internal_protos);

    // Pre-pass: count internal `Arc<[Op]>` and `Arc<ProtoMeta>` refs held by distinct VM-owned
    // `FuncProto`s.
    let mut seen_proto_pass: FxHashSet<usize> = FxHashSet::default();
    let mut internal_codes: FxHashMap<usize, usize> = FxHashMap::default();
    let mut internal_metas: FxHashMap<usize, usize> = FxHashMap::default();
    for p in vm.protos.iter().chain(std::iter::once(&vm.native_proto)) {
        let p_addr = arc_addr(p);
        if !seen_proto_pass.insert(p_addr) {
            continue;
        }
        let p_shared = Arc::strong_count(p) > internal_protos.get(&p_addr).copied().unwrap_or(1);
        if !p_shared {
            if Arc::strong_count(&p.code) > 1 {
                *internal_codes.entry(arc_slice_addr(&p.code)).or_insert(0) += 1;
            }
            if Arc::strong_count(&p.meta) > 1 {
                *internal_metas.entry(arc_addr(&p.meta)).or_insert(0) += 1;
            }
        }
    }

    let mut protos_owned = vec_bytes(&vm.protos);
    let mut protos_shared = 0usize;
    let mut seen_local_protos: FxHashSet<usize> = FxHashSet::default();
    let mut seen_local_codes: FxHashSet<usize> = FxHashSet::default();
    let mut seen_local_metas: FxHashSet<usize> = FxHashSet::default();

    for p in vm.protos.iter().chain(std::iter::once(&vm.native_proto)) {
        let p_addr = arc_addr(p);
        let p_shared = Arc::strong_count(p) > internal_protos.get(&p_addr).copied().unwrap_or(1);
        if p_shared {
            if seen_shared.insert(p_addr) {
                protos_shared = protos_shared.saturating_add(proto_struct_bytes(p));
                let c_addr = arc_slice_addr(&p.code);
                if seen_shared.insert(c_addr) {
                    protos_shared = protos_shared.saturating_add(proto_code_bytes(&p.code));
                }
                let m_addr = arc_addr(&p.meta);
                if seen_shared.insert(m_addr) {
                    protos_shared = protos_shared.saturating_add(proto_meta_bytes(&p.meta));
                }
            }
        } else if seen_local_protos.insert(p_addr) {
            protos_owned = protos_owned.saturating_add(proto_struct_bytes(p));
            let c_addr = arc_slice_addr(&p.code);
            let c_shared =
                Arc::strong_count(&p.code) > internal_codes.get(&c_addr).copied().unwrap_or(1);
            if c_shared {
                if seen_shared.insert(c_addr) {
                    protos_shared = protos_shared.saturating_add(proto_code_bytes(&p.code));
                }
            } else if seen_local_codes.insert(c_addr) {
                protos_owned = protos_owned.saturating_add(proto_code_bytes(&p.code));
            }
            let m_addr = arc_addr(&p.meta);
            let m_shared =
                Arc::strong_count(&p.meta) > internal_metas.get(&m_addr).copied().unwrap_or(1);
            if m_shared {
                if seen_shared.insert(m_addr) {
                    protos_shared = protos_shared.saturating_add(proto_meta_bytes(&p.meta));
                }
            } else if seen_local_metas.insert(m_addr) {
                protos_owned = protos_owned.saturating_add(proto_meta_bytes(&p.meta));
            }
        }
    }

    // 5. String and atom interner arenas.
    let atoms = atoms_bytes(&vm.atoms, seen_shared);

    // 6. Host tables + shared host globals/modules + live-session roots and thread-local data.
    let host = host_bytes(vm, seen_shared);

    AllocatedBytes {
        heap_chunks,
        heap_payload,
        protos_owned,
        protos_shared,
        atoms,
        vm_tables,
        host,
    }
}

fn proto_dedup_bytes(p: &Arc<FuncProto>, seen_shared: &mut HashSet<usize>) -> usize {
    if !seen_shared.insert(arc_addr(p)) {
        return 0;
    }
    let mut bytes = proto_struct_bytes(p);
    if seen_shared.insert(arc_slice_addr(&p.code)) {
        bytes = bytes.saturating_add(proto_code_bytes(&p.code));
    }
    if seen_shared.insert(arc_addr(&p.meta)) {
        bytes = bytes.saturating_add(proto_meta_bytes(&p.meta));
    }
    bytes
}

fn program_bytes(program: &crate::bytecode::Program, seen_shared: &mut HashSet<usize>) -> usize {
    let mut bytes = vec_bytes(&program.protos)
        .saturating_add(vec_bytes(&program.consts))
        .saturating_add(vec_bytes(&program.bigints))
        .saturating_add(vec_bytes(&program.globals))
        .saturating_add(vec_bytes(&program.templates));
    for p in &program.protos {
        bytes = bytes.saturating_add(proto_dedup_bytes(p, seen_shared));
    }
    for (_, b) in &program.bigints {
        bytes = bytes.saturating_add(bigint_limbs_bytes(b));
    }
    for t in &program.templates {
        bytes = bytes
            .saturating_add(vec_bytes(&t.cooked))
            .saturating_add(vec_bytes(&t.raw));
    }
    bytes
}

fn diagnostic_heap_bytes(d: &crate::Diagnostic) -> usize {
    let mut bytes = d
        .message
        .heap_bytes()
        .saturating_add(vec_bytes(&d.suggestions));
    if let crate::DiagnosticKind::Host(name) = &d.kind {
        bytes = bytes.saturating_add(name.len());
    }
    for s in &d.suggestions {
        bytes = bytes.saturating_add(s.heap_bytes());
    }
    bytes
}

pub(crate) fn compiled_retained_bytes(
    compiled: &Arc<crate::run::CompiledProgram>,
    seen_shared: &mut HashSet<usize>,
) -> usize {
    if !seen_shared.insert(arc_addr(compiled)) {
        return 0;
    }
    arc_overhead()
        .saturating_add(size_of::<crate::run::CompiledProgram>())
        .saturating_add(arc_str_bytes(&compiled.code, seen_shared))
        .saturating_add(program_bytes(&compiled.program, seen_shared))
        .saturating_add(atoms_bytes(&compiled.atoms, seen_shared))
        .saturating_add(compiled.atoms.gc.table_bytes())
}

pub(crate) fn compiled_module_retained_bytes(
    module: &Arc<crate::run::CompiledModuleInner>,
    seen_shared: &mut HashSet<usize>,
) -> usize {
    if !seen_shared.insert(arc_addr(module)) {
        return 0;
    }
    let atoms = &module.atoms;
    let ends_bytes = atoms.delta_ends().len().saturating_mul(size_of::<u32>());
    let atom_str_bytes = atoms
        .delta_atom_str()
        .len()
        .saturating_mul(size_of::<crate::strings::StrId>());
    let delta_atoms_bytes = atoms
        .delta_text()
        .len()
        .saturating_add(ends_bytes)
        .saturating_add(atom_str_bytes);
    arc_overhead()
        .saturating_add(size_of::<crate::run::CompiledModuleInner>())
        .saturating_add(module_source_bytes(&module.source, seen_shared))
        .saturating_add(program_bytes(&module.program, seen_shared))
        .saturating_add(delta_atoms_bytes)
}

pub(crate) fn boot_image_retained_bytes(
    boot: &Arc<crate::extension::BootImage>,
    seen_shared: &mut HashSet<usize>,
) -> usize {
    if !seen_shared.insert(arc_addr(boot)) {
        return 0;
    }
    let mut bytes = arc_overhead()
        .saturating_add(size_of::<crate::extension::BootImage>())
        .saturating_add(base_strings_bytes(&boot.atoms, seen_shared))
        .saturating_add(vec_bytes(&boot.cells))
        .saturating_add(hash_table_bytes::<(crate::strings::Atom, Value)>(
            boot.global_map.capacity(),
        ))
        .saturating_add(match &boot.char_strs {
            std::borrow::Cow::Borrowed(_) => 0,
            std::borrow::Cow::Owned(v) => vec_bytes(v),
        })
        .saturating_add(vec_bytes(&boot.protos))
        .saturating_add(vec_bytes(&boot.consts))
        .saturating_add(vec_bytes(&boot.templates))
        .saturating_add(vec_bytes(&boot.template_objs))
        .saturating_add(vec_bytes(&boot.globals))
        .saturating_add(vec_bytes(&boot.global_names))
        .saturating_add(vec_bytes(&boot.loaded_sources))
        .saturating_add(boot.bigints.heap_bytes())
        .saturating_add(boot.digest.capacity());

    if seen_shared.insert(arc_slice_addr(&boot.heap_objs)) {
        bytes = bytes
            .saturating_add(arc_overhead())
            .saturating_add(boot.heap_objs.len().saturating_mul(size_of::<Obj>()));
        for obj in boot.heap_objs.iter() {
            bytes = bytes.saturating_add(obj_payload_bytes(obj, seen_shared, None));
        }
    }
    for p in &boot.protos {
        bytes = bytes.saturating_add(proto_dedup_bytes(p, seen_shared));
    }
    for t in &boot.templates {
        bytes = bytes
            .saturating_add(vec_bytes(&t.cooked))
            .saturating_add(vec_bytes(&t.raw));
    }
    for src in &boot.loaded_sources {
        bytes = bytes.saturating_add(module_source_bytes(src, seen_shared));
    }
    bytes
}

pub(crate) fn runtime_retained_bytes(
    setup: &Arc<crate::runtime::Setup>,
    seen_shared: &mut HashSet<usize>,
) -> usize {
    if !seen_shared.insert(arc_addr(setup)) {
        return 0;
    }
    let mut bytes = arc_overhead()
        .saturating_add(size_of::<crate::runtime::Setup>())
        .saturating_add(setup.config_table_bytes(seen_shared))
        .saturating_add(vec_bytes(&setup.boot_modules));

    let mods = &setup.modules;
    if !mods.is_empty()
        && (Arc::strong_count(mods) == 1 || seen_shared.insert(arc_slice_addr(mods)))
    {
        bytes = bytes
            .saturating_add(arc_overhead())
            .saturating_add(mods.len().saturating_mul(size_of::<(String, String)>()));
        for (spec, target) in mods.iter() {
            bytes = bytes
                .saturating_add(spec.capacity())
                .saturating_add(target.capacity());
        }
    }
    if !setup.scope_ids.is_empty()
        && (Arc::strong_count(&setup.scope_ids) == 1
            || seen_shared.insert(arc_slice_addr(&setup.scope_ids)))
    {
        bytes = bytes
            .saturating_add(arc_overhead())
            .saturating_add(setup.scope_ids.len().saturating_mul(size_of::<String>()));
        for s in setup.scope_ids.iter() {
            bytes = bytes.saturating_add(s.capacity());
        }
    }
    for module in &setup.boot_modules {
        bytes = bytes.saturating_add(module.retained_bytes_dedup(seen_shared));
    }
    if seen_shared.insert(setup.boot_cache_addr()) {
        bytes = bytes
            .saturating_add(arc_overhead())
            .saturating_add(crate::runtime::Setup::boot_cache_slot_bytes());
        if let Some(entry) = setup.boot_cache_entry() {
            match entry {
                Ok(boot) => {
                    bytes = bytes.saturating_add(boot_image_retained_bytes(boot, seen_shared));
                }
                Err(diag) => {
                    bytes = bytes.saturating_add(diagnostic_heap_bytes(diag));
                }
            }
        }
    }
    bytes
}

#[cfg(all(test, feature = "compiler"))]
mod tests {
    use std::collections::HashSet;
    use std::mem::size_of;

    use super::*;
    use crate::{CompiledModule, Extension, HostValue, ProgramOptions, Runtime, Val};

    struct BootExt(Vec<CompiledModule>);

    impl Extension for BootExt {
        fn boot_modules(&self) -> Vec<CompiledModule> {
            self.0.clone()
        }
    }

    #[test]
    fn fresh_vm_breakdown_is_nonzero_and_consistent() {
        let rt = Runtime::make();
        let session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("live session");

        let b = session.allocated_bytes();
        assert_eq!(
            b.total(),
            b.heap_chunks
                + b.heap_payload
                + b.protos_owned
                + b.protos_shared
                + b.atoms
                + b.vm_tables
                + b.host
        );
        assert!(b.total() > 0);
        // Fresh heap starts with a 34-slot initial chunk (plus outer Vec<Vec<Obj>>).
        assert!(
            b.heap_chunks >= 34 * size_of::<Obj>(),
            "expected heap_chunks >= initial chunk, got {}",
            b.heap_chunks
        );
        assert!(b.protos_owned > 0);
        // Fresh "undefined;" VM shares static `builtins::image().atoms` with zero delta strings.
        assert_eq!(b.atoms, 0);
        assert!(b.vm_tables > 0);
        assert!(b.host > 0);

        // Durable Session also reports non-zero breakdown.
        let (durable, outcome) =
            rt.session("return { ping() { return 1; } };", &ProgramOptions::new());
        assert!(outcome.result.is_ok());
        let db = durable.allocated_bytes();
        assert!(db.total() > 0);
        assert!(db.heap_chunks >= 34 * size_of::<Obj>());
        assert!(db.protos_owned > 0);
        assert!(db.atoms > 0);
        assert!(db.vm_tables > 0);

        // AddAssign sums all fields cleanly.
        let mut sum = b;
        sum += db;
        assert_eq!(sum.heap_chunks, b.heap_chunks + db.heap_chunks);
        assert_eq!(sum.heap_payload, b.heap_payload + db.heap_payload);
        assert_eq!(sum.protos_owned, b.protos_owned + db.protos_owned);
        assert_eq!(sum.protos_shared, b.protos_shared + db.protos_shared);
        assert_eq!(sum.atoms, b.atoms + db.atoms);
        assert_eq!(sum.vm_tables, b.vm_tables + db.vm_tables);
        assert_eq!(sum.host, b.host + db.host);
        assert_eq!(sum.total(), b.total() + db.total());
    }

    #[test]
    fn failed_session_without_active_vm_reports_zero_allocated_bytes() {
        let rt = Runtime::make();
        let (failed_session, outcome) = rt.session("function (", &ProgramOptions::new());
        assert!(outcome.result.is_err());
        assert_eq!(failed_session.allocated_bytes(), AllocatedBytes::default());
        assert_eq!(failed_session.allocated_bytes().total(), 0);
    }

    #[test]
    fn spike_grows_heap_chunks_and_full_gc_shrinks_chunks_and_tables() {
        let rt = Runtime::make();
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("live session");

        let baseline = session.allocated_bytes();

        // Allocate > 20,000 transient objects (20+ 64 KiB chunks) plus strings and map payloads.
        session
            .enter(|ctx| {
                ctx.eval_module(
                    r#"
                    const tmp = [];
                    for (let i = 0; i < 20000; i++) {
                        tmp.push({ a: i, b: "str_" + i });
                    }
                    return tmp.length;
                    "#,
                    "spike.js",
                )
                .expect("spike eval");
            })
            .expect("enter spike");

        let spiked = session.allocated_bytes();
        assert!(
            spiked.heap_chunks >= 20 * crate::collector::HEAP_CHUNK * size_of::<Obj>(),
            "expected multi-chunk spike (>= 20 chunks), got {}",
            spiked.heap_chunks
        );
        assert!(spiked.heap_chunks > baseline.heap_chunks);
        assert!(spiked.total() > baseline.total());

        // Full GC trims trailing chunks and shrinks auxiliary mark/free vectors.
        session.collect_garbage();
        // Run a second full GC in case retired short-string arena drops on the next cycle.
        session.collect_garbage();

        let after_gc = session.allocated_bytes();
        assert!(
            after_gc.heap_chunks < spiked.heap_chunks,
            "expected heap_chunks to drop after full GC ({} < {})",
            after_gc.heap_chunks,
            spiked.heap_chunks
        );
        assert!(
            after_gc.heap_chunks <= 2 * crate::collector::HEAP_CHUNK * size_of::<Obj>(),
            "expected at most 2 chunks after full GC, got {}",
            after_gc.heap_chunks
        );
        assert!(
            after_gc.vm_tables < spiked.vm_tables || after_gc.total() < spiked.total(),
            "expected tables/total to drop after full GC: before={spiked:?}, after={after_gc:?}"
        );
        // Verify heap_bytes() still works and stays deterministic/low after GC.
        assert!(session.heap_bytes() < after_gc.heap_chunks);
    }

    #[test]
    fn shared_compiled_module_dedups_proto_meta_across_vms() {
        let rt = Runtime::make();
        let module = rt
            .compile_module(
                r#"
                function compute(a, b, c) {
                    const obj = { x: a + b, y: b * c, z: a - c };
                    return obj.x + obj.y + obj.z;
                }
                function makeClosures(n) {
                    const out = [];
                    for (let i = 0; i < n; i++) {
                        let captured = i;
                        out.push(() => compute(captured, i, 2));
                    }
                    return out;
                }
                return { compute, makeClosures };
                "#,
                "shared_mod.js",
            )
            .expect("compile_module");

        let mut vm1 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("vm1");
        let mut vm2 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("vm2");

        // Load the same CompiledModule into both VMs and keep closures alive inside vm1 so
        // internal `Arc<FuncProto>` refcounts are > 1 on vm1's rebased protos.
        let r1 = vm1
            .enter(|ctx| {
                let api = ctx.eval_compiled(&module).expect("eval vm1");
                let mk = ctx.get(api, "makeClosures").expect("get");
                let closures = ctx.call(mk, api, &[Val::num(8.0)]).expect("call");
                ctx.set_global("__closures", closures).expect("set_global");
                ctx.root(api).expect("root")
            })
            .expect("enter vm1");
        let r2 = vm2
            .enter(|ctx| {
                let api = ctx.eval_compiled(&module).expect("eval vm2");
                ctx.root(api).expect("root")
            })
            .expect("enter vm2");

        let mut seen = HashSet::new();
        let b1 = vm1.allocated_bytes_dedup(&mut seen);
        let b2 = vm2.allocated_bytes_dedup(&mut seen);

        assert!(
            b1.protos_shared > 0,
            "vm1 should count shared Arc<ProtoMeta>, got {b1:?}"
        );
        assert_eq!(
            b2.protos_shared, 0,
            "vm2 must not double-count shared Arc<ProtoMeta>, got {b2:?}"
        );
        // Both VMs still own their own FuncProto structs, rebased code, initialized ICs, heap
        // chunks, and atoms.
        assert!(b1.protos_owned > 0);
        assert!(b2.protos_owned > 0);
        assert!(b1.heap_chunks > 0);
        assert!(b2.heap_chunks > 0);
        assert!(b1.atoms > 0);
        assert!(b2.atoms > 0);
        // Closures kept inside vm1 must NOT misclassify vm1's owned FuncProtos as shared; vm1
        // called `makeClosures` (`out.push` -> 1 lazy IC slot) while vm2 did not.
        assert_eq!(
            b1.protos_owned,
            b2.protos_owned + size_of::<std::sync::atomic::AtomicU32>(),
            "vm1 differs from vm2 only by makeClosures's lazily initialized 1-slot IC"
        );

        // Without dedup, vm2 independently reports the same shared bytes as vm1.
        let b2_solo = vm2.allocated_bytes();
        assert_eq!(b2_solo.protos_shared, b1.protos_shared);

        vm1.unroot(&[r1]);
        vm2.unroot(&[r2]);
    }

    #[test]
    fn shared_boot_image_dedups_func_proto_and_meta_across_vms() {
        let base_rt = Runtime::make();
        let boot_mod = base_rt
            .compile_module(
                r#"
                function bootHelper(items) {
                    let sum = 0;
                    for (let i = 0; i < items.length; i++) {
                        sum += items[i].value * 2 + 1;
                    }
                    return sum;
                }
                function bootTransform(x, y) {
                    return { sum: x + y, prod: x * y, diff: x - y };
                }
                return { bootHelper, bootTransform };
                "#,
                "boot_lib.js",
            )
            .expect("compile boot module");

        let rt = Runtime::make().extension(BootExt(vec![boot_mod]));

        let vm1 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("boot vm1");
        let vm2 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("boot vm2");

        let mut seen = HashSet::new();
        let b1 = vm1.allocated_bytes_dedup(&mut seen);
        let b2 = vm2.allocated_bytes_dedup(&mut seen);

        // BootImage shares Arc<FuncProto> (code + ic + FuncProto) AND Arc<ProtoMeta> across VMs.
        assert!(
            b1.protos_shared > size_of::<FuncProto>() + size_of::<ProtoMeta>(),
            "vm1 should account for shared BootImage Arc<FuncProto> + Arc<ProtoMeta>: {b1:?}"
        );
        assert_eq!(
            b2.protos_shared, 0,
            "vm2 must report 0 protos_shared after vm1 populated seen_shared: {b2:?}"
        );
        assert!(b1.protos_owned > 0);
        assert!(b2.protos_owned > 0);
        assert!(b1.heap_chunks > 0);
        assert!(b2.heap_chunks > 0);
        assert!(
            b1.heap_chunks > b2.heap_chunks,
            "vm1 counts shared Base::Boot slab once while vm2 dedups it: b1={b1:?}, b2={b2:?}"
        );
        assert!(b1.atoms > 0);
        assert_eq!(
            b2.atoms, 0,
            "vm2 sharing BootImage BaseStrings with zero delta strings reports 0 atoms: {b2:?}"
        );
        assert_eq!(vm2.allocated_bytes().atoms, b1.atoms);

        // Also verify Session::allocated_bytes_dedup on the same BootImage runtime.
        let (s1, out1) = rt.session(
            "return { ok() { return bootTransform(2, 3); } };",
            &ProgramOptions::new(),
        );
        assert!(out1.result.is_ok());
        let sb1 = s1.allocated_bytes_dedup(&mut seen);
        assert_eq!(
            sb1.protos_shared, 0,
            "Session sharing the same BootImage must also report 0 protos_shared: {sb1:?}"
        );
    }

    #[test]
    fn host_and_payload_accounting_tracks_local_fns_and_typed_arrays() {
        let rt = Runtime::make();
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("live session");

        let before = session.allocated_bytes();

        // Register a typed host value and several local_fn closures plus a 16 KiB Uint8Array.
        session.set_data([0u64; 128]); // 1024 bytes boxed in LIVE_STORES
        let root = session
            .enter(|ctx| {
                let mut fns = Vec::new();
                for i in 0..16u64 {
                    let payload = [i; 16]; // 128-byte captured closure state
                    let f = ctx
                        .local_fn("cb", move |_, _| Ok(Val::num(payload[0] as f64)))
                        .expect("local_fn");
                    fns.push(f);
                }
                let arr = ctx.array(&fns);
                let buf = ctx
                    .eval_module("return new Uint8Array(16384);", "buf.js")
                    .expect("buf");
                let pair = ctx.array(&[arr, buf]);
                ctx.root(pair).expect("root")
            })
            .expect("enter");

        let after = session.allocated_bytes();
        assert!(
            after.host >= before.host + 1024 + 16 * 128,
            "expected host bytes to grow by set_data + local_fn closures: before={}, after={}",
            before.host,
            after.host
        );
        assert!(
            after.heap_payload >= before.heap_payload + 16384,
            "expected heap_payload to include 16 KiB Uint8Array storage: before={}, after={}",
            before.heap_payload,
            after.heap_payload
        );

        // Unroot and collect: local_fn closures and Uint8Array storage must be reclaimed.
        session.unroot(&[root]);
        session.collect_garbage();
        let reclaimed = session.allocated_bytes();
        assert!(
            reclaimed.heap_payload < after.heap_payload,
            "expected heap_payload to drop after reclaiming Uint8Array: after={}, reclaimed={}",
            after.heap_payload,
            reclaimed.heap_payload
        );
        assert!(
            reclaimed.host < after.host,
            "expected host bytes to drop after reclaiming local_fn closures: after={}, reclaimed={}",
            after.host,
            reclaimed.host
        );
    }

    #[test]
    fn host_value_bytes_payload_accounted_in_host_globals() {
        let rt_plain = Runtime::make();
        let plain = rt_plain
            .live_session("undefined;", &ProgramOptions::new())
            .expect("plain");
        let plain_host = plain.allocated_bytes().host;

        let rt_bytes = Runtime::make()
            .globals(|_| vec![("blob".to_owned(), HostValue::Bytes(vec![0xAB; 32 * 1024]))]);
        let s_bytes = rt_bytes
            .live_session("undefined;", &ProgramOptions::new())
            .expect("bytes session");
        let with_blob = s_bytes.allocated_bytes().host;
        assert!(
            with_blob >= plain_host + 32 * 1024,
            "expected host bytes to include 32 KiB HostValue::Bytes global: plain={plain_host}, with_blob={with_blob}"
        );
    }

    #[test]
    fn heap_payload_accounts_for_collections_regexp_web_and_bigint() {
        let rt = Runtime::make();
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("live session");

        let baseline = session.allocated_bytes();
        let root = session
            .enter(|ctx| {
                let v = ctx
                    .eval_module(
                        r#"
                        const m = new Map();
                        const s = new Set();
                        for (let i = 0; i < 64; i++) {
                            m.set("k" + i, i * 2);
                            s.add("v" + i);
                        }
                        const re = new RegExp("hello_[0-9]+_world", "gi");
                        const u = new URL("https://example.com/path/to/resource?a=1&b=2&c=3");
                        const h = new Headers([["content-type", "application/json"], ["x-custom", "value"]]);
                        const big = BigInt("0x" + "ff".repeat(64));
                        const err = new Error("something went wrong with details");
                        const bound = (function(a, b, c) { return a + b + c; }).bind(null, 1, 2, 3);
                        return { m, s, re, u, h, big, err, bound };
                        "#,
                        "payloads.js",
                    )
                    .expect("eval payloads");
                ctx.root(v).expect("root")
            })
            .expect("enter payloads");

        let loaded = session.allocated_bytes();
        assert!(loaded.heap_payload > baseline.heap_payload + 2048);
        assert!(loaded.total() > baseline.total());
        session.unroot(&[root]);
    }

    #[test]
    fn trim_thread_caches_releases_compiler_arena_and_recompiles_cleanly() {
        let rt = Runtime::make();
        let m1 = rt
            .compile_module(
                "function add(a, b) { return a + b; } return { add };",
                "arena_probe.js",
            )
            .expect("compile_module");
        assert!(
            crate::compiler::arena_capacity() > 0,
            "expected thread-local Oxc parse arena to retain capacity after compile"
        );

        crate::trim_thread_caches();
        assert_eq!(
            crate::compiler::arena_capacity(),
            0,
            "trim_thread_caches() must release the thread-local Oxc parse arena"
        );

        let m2 = rt
            .compile_module("return 40 + 2;", "after_trim.js")
            .expect("compile after trim");
        assert!(crate::compiler::arena_capacity() > 0);
        assert_eq!(m1.name(), "arena_probe.js");
        assert_eq!(m2.name(), "after_trim.js");

        crate::trim_thread_caches();
        crate::trim_thread_caches();
        assert_eq!(crate::compiler::arena_capacity(), 0);
    }

    #[test]
    fn compiled_module_and_compiled_retained_bytes_dedup_against_allocated_bytes() {
        let rt = Runtime::make();
        let module = rt
            .compile_module(
                r#"
                function calc(x, y) {
                    const obj = { sum: x + y, prod: x * y };
                    return obj.sum + obj.prod;
                }
                return { calc };
                "#,
                "dedup_mod.js",
            )
            .expect("compile_module");

        // Cloned CompiledModule deduplicates to 0 with a shared pointer set.
        let mut clone_seen = HashSet::new();
        let first = module.retained_bytes_dedup(&mut clone_seen);
        let second = module.clone().retained_bytes_dedup(&mut clone_seen);
        assert!(first > 0);
        assert_eq!(second, 0);

        let mut vm1 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("vm1");
        let mut vm2 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("vm2");
        let r1 = vm1
            .enter(|ctx| {
                let api = ctx.eval_compiled(&module).expect("eval vm1");
                ctx.root(api).expect("root1")
            })
            .expect("enter vm1");
        let r2 = vm2
            .enter(|ctx| {
                let api = ctx.eval_compiled(&module).expect("eval vm2");
                ctx.root(api).expect("root2")
            })
            .expect("enter vm2");

        // Order A: CompiledModule first, then VMs.
        let mut seen_a = HashSet::new();
        let mod_a = module.retained_bytes_dedup(&mut seen_a);
        let vm1_a = vm1.allocated_bytes_dedup(&mut seen_a);
        let vm2_a = vm2.allocated_bytes_dedup(&mut seen_a);

        // Order B: VMs first, then CompiledModule.
        let mut seen_b = HashSet::new();
        let vm1_b = vm1.allocated_bytes_dedup(&mut seen_b);
        let vm2_b = vm2.allocated_bytes_dedup(&mut seen_b);
        let mod_b = module.retained_bytes_dedup(&mut seen_b);

        assert!(
            mod_a > mod_b,
            "shared ProtoMeta and ModuleSource must dedup"
        );
        assert!(vm1_a.protos_shared < vm1_b.protos_shared);
        assert_eq!(vm2_a.protos_shared, 0);
        assert_eq!(vm2_b.protos_shared, 0);
        assert_eq!(
            mod_a + vm1_a.total() + vm2_a.total(),
            vm1_b.total() + vm2_b.total() + mod_b,
            "combined retained + allocated total must be order-independent"
        );
        vm1.unroot(&[r1]);
        vm2.unroot(&[r2]);

        // Compiled program dedups Arc<FuncProto>, Arc<ProtoMeta>, and Arc<str> source with VM.
        let compiled = rt
            .compile(
                r#"
                function helper(a, b) { return a * b + 1; }
                return helper(6, 7);
                "#,
            )
            .expect("compile");
        let mut c_clone_seen = HashSet::new();
        let c1 = compiled.retained_bytes_dedup(&mut c_clone_seen);
        let c2 = compiled.clone().retained_bytes_dedup(&mut c_clone_seen);
        assert!(c1 > 0);
        assert_eq!(c2, 0);

        let vm_c = rt
            .live_session(&compiled, &ProgramOptions::new())
            .expect("live_session compiled");

        let mut seen_ca = HashSet::new();
        let comp_a = compiled.retained_bytes_dedup(&mut seen_ca);
        let vmc_a = vm_c.allocated_bytes_dedup(&mut seen_ca);

        let mut seen_cb = HashSet::new();
        let vmc_b = vm_c.allocated_bytes_dedup(&mut seen_cb);
        let comp_b = compiled.retained_bytes_dedup(&mut seen_cb);

        assert!(
            comp_a > comp_b,
            "shared FuncProto/ProtoMeta/code must dedup"
        );
        assert!(vmc_a.protos_shared < vmc_b.protos_shared);
        assert_eq!(
            comp_a + vmc_a.total(),
            vmc_b.total() + comp_b,
            "Compiled + LiveSession combined total must be order-independent"
        );
    }

    #[test]
    fn runtime_retained_bytes_dedups_boot_image_without_initializing_lazily() {
        let base_rt = Runtime::make();
        let boot_mod = base_rt
            .compile_module(
                r#"
                function preludeSum(arr) {
                    let acc = 0;
                    for (let i = 0; i < arr.length; i++) acc += arr[i];
                    return acc;
                }
                return { preludeSum };
                "#,
                "prelude_dedup.js",
            )
            .expect("compile boot module");

        let rt = Runtime::make()
            .modules([("std:prelude", "preludeSum")])
            .scope_id("scope-v1")
            .extension(BootExt(vec![boot_mod.clone()]));

        // Measuring before any session starts must stay read-only and NOT build the BootImage.
        let mut cold_seen = HashSet::new();
        let cold_bytes = rt.retained_bytes_dedup(&mut cold_seen);
        assert!(cold_bytes > 0);
        assert!(
            rt.setup().boot_cache_entry().is_none(),
            "Runtime::retained_bytes_dedup must not lazily initialize BootImage"
        );
        // Cloned Runtime sharing the same Arc<Setup> deduplicates to 0.
        assert_eq!(rt.clone().retained_bytes_dedup(&mut cold_seen), 0);

        // Create two LiveSessions from `rt`, initializing the shared BootImage.
        let vm1 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("boot vm1");
        let vm2 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("boot vm2");
        assert!(rt.setup().boot_cache_entry().is_some());

        let mut warm_seen = HashSet::new();
        let warm_bytes = rt.retained_bytes_dedup(&mut warm_seen);
        assert!(
            warm_bytes > cold_bytes,
            "initialized BootImage must be included in Runtime::retained_bytes_dedup"
        );

        // Order A: Runtime -> cached boot_mod clone -> vm1 -> vm2.
        let mut seen_a = HashSet::new();
        let rt_a = rt.retained_bytes_dedup(&mut seen_a);
        let mod_a = boot_mod.retained_bytes_dedup(&mut seen_a);
        let vm1_a = vm1.allocated_bytes_dedup(&mut seen_a);
        let vm2_a = vm2.allocated_bytes_dedup(&mut seen_a);

        // Order B: vm1 -> vm2 -> Runtime -> cached boot_mod clone.
        let mut seen_b = HashSet::new();
        let vm1_b = vm1.allocated_bytes_dedup(&mut seen_b);
        let vm2_b = vm2.allocated_bytes_dedup(&mut seen_b);
        let rt_b = rt.retained_bytes_dedup(&mut seen_b);
        let mod_b = boot_mod.retained_bytes_dedup(&mut seen_b);

        assert_eq!(mod_a, 0, "boot_mod already accounted inside Runtime");
        assert_eq!(mod_b, 0, "boot_mod already accounted inside Runtime");
        assert!(
            rt_a > rt_b,
            "BootImage shared protos/sources must dedup with VMs"
        );
        assert!(vm1_a.protos_shared < vm1_b.protos_shared);
        assert_eq!(vm2_a.protos_shared, 0);
        assert_eq!(vm2_b.protos_shared, 0);
        assert_eq!(
            rt_a + mod_a + vm1_a.total() + vm2_a.total(),
            vm1_b.total() + vm2_b.total() + rt_b + mod_b,
            "Runtime + BootImage + VMs combined total must be order-independent"
        );

        // Derived Runtime via `Arc::make_mut` owns a distinct `Arc<Setup>` but still shares
        // `boot_cache`, `BootImage`, `boot_modules`, `modules`, and `scope_ids` with `rt`.
        let rt_derived = rt.clone().limits(crate::Limits {
            max_steps: Some(100_000),
            ..crate::Limits::default()
        });
        let derived_after = rt_derived.retained_bytes_dedup(&mut seen_a);
        assert!(derived_after > 0);
        assert!(
            derived_after < cold_bytes,
            "derived Runtime must dedup shared state: derived={derived_after}, cold={cold_bytes}"
        );

        // Failing boot module populates `boot_cache` with `Err(Diagnostic)`, accounted safely.
        let bad_boot = base_rt
            .compile_module("throw new Error('boot failure details');", "bad_boot.js")
            .expect("compile bad boot");
        let rt_err = Runtime::make().boot_modules([bad_boot]);
        assert!(
            rt_err
                .live_session("undefined;", &ProgramOptions::new())
                .is_err()
        );
        let entry = rt_err.setup().boot_cache_entry();
        assert!(entry.is_some_and(Result::is_err));
        let mut err_seen = HashSet::new();
        let err_bytes = rt_err.retained_bytes_dedup(&mut err_seen);
        assert!(err_bytes > 0);
        assert_eq!(rt_err.clone().retained_bytes_dedup(&mut err_seen), 0);
    }

    #[test]
    fn trim_thread_caches_releases_stringify_scratch_and_is_reentrant_in_to_json() {
        let rt = Runtime::make();
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("live session");

        let ok = session
            .enter(|ctx| {
                let trim_fn = ctx
                    .local_fn("__trim", |_, _| {
                        crate::trim_thread_caches();
                        Ok(Val::undefined())
                    })
                    .expect("local_fn");
                ctx.set_global("__trim", trim_fn).expect("set_global");
                let res = ctx
                    .eval_module(
                        r#"
                        const s = JSON.stringify({
                            pad: "x".repeat(4096),
                            nested: {
                                toJSON() {
                                    __trim();
                                    return { ok: 42 };
                                },
                            },
                        });
                        return s.endsWith('"nested":{"ok":42}}') && s.length > 4096;
                        "#,
                        "tojson_reentrant.js",
                    )
                    .expect("eval toJSON");
                res.as_bool()
            })
            .expect("enter");
        assert_eq!(ok, Some(true));

        assert!(
            crate::convert::scratch_capacity() > 0,
            "expected JSON.stringify with toJSON to leave cached scratch buffer"
        );
        crate::trim_thread_caches();
        assert_eq!(
            crate::convert::scratch_capacity(),
            0,
            "trim_thread_caches() must release JSON.stringify scratch buffer"
        );
    }

    #[test]
    fn cow_boot_heap_props_index_and_base_strings_dedup_order_independently() {
        let base_rt = Runtime::make();
        let boot_mod = base_rt
            .compile_module(
                r#"
                const cfgA = {};
                const cfgB = {};
                for (let i = 0; i < 20; i++) {
                    cfgA["a" + i] = i;
                    cfgB["b" + i] = i * 2;
                }
                function readBoth() { return cfgA.a0 + cfgB.b19; }
                return { cfgA, cfgB, readBoth };
                "#,
                "cow_mem_stats.js",
            )
            .expect("compile boot module");

        let rt = Runtime::make().extension(BootExt(vec![boot_mod]));

        // vm1 & vm2 stay on Base::Boot with zero delta string allocations at boot.
        let vm1 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("vm1");
        let vm2 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("vm2");
        // vm3 mutates cfgA (triggering own_base + Props::index Arc::make_mut) while leaving
        // cfgB sharing Props::Boot(Arc<BootProps>) with BootImage.
        let vm3 = rt
            .live_session("cfgA.extra = 42;", &ProgramOptions::new())
            .expect("vm3");

        assert!(vm1.vm().heap.boot_base().is_some());
        assert!(vm2.vm().heap.boot_base().is_some());
        assert!(vm3.vm().heap.boot_base().is_none());
        assert_eq!(vm1.vm().atoms.bufs.capacity(), 0);
        assert_eq!(vm1.vm().atoms.map.capacity(), 0);
        assert_eq!(vm2.vm().atoms.bufs.capacity(), 0);
        assert_eq!(vm2.vm().atoms.map.capacity(), 0);

        // Order A: Runtime -> vm1 -> vm2 -> vm3.
        let mut seen_a = HashSet::new();
        let rt_a = rt.retained_bytes_dedup(&mut seen_a);
        let vm1_a = vm1.allocated_bytes_dedup(&mut seen_a);
        let vm2_a = vm2.allocated_bytes_dedup(&mut seen_a);
        let vm3_a = vm3.allocated_bytes_dedup(&mut seen_a);
        let sum_a = rt_a + vm1_a.total() + vm2_a.total() + vm3_a.total();

        // Order B: vm1 -> vm2 -> vm3 -> Runtime.
        let mut seen_b = HashSet::new();
        let vm1_b = vm1.allocated_bytes_dedup(&mut seen_b);
        let vm2_b = vm2.allocated_bytes_dedup(&mut seen_b);
        let vm3_b = vm3.allocated_bytes_dedup(&mut seen_b);
        let rt_b = rt.retained_bytes_dedup(&mut seen_b);
        let sum_b = vm1_b.total() + vm2_b.total() + vm3_b.total() + rt_b;

        // Order C: vm3 (Base::Own) -> Runtime -> vm1 -> vm2.
        let mut seen_c = HashSet::new();
        let vm3_c = vm3.allocated_bytes_dedup(&mut seen_c);
        let rt_c = rt.retained_bytes_dedup(&mut seen_c);
        let vm1_c = vm1.allocated_bytes_dedup(&mut seen_c);
        let vm2_c = vm2.allocated_bytes_dedup(&mut seen_c);
        let sum_c = vm3_c.total() + rt_c + vm1_c.total() + vm2_c.total();

        // Order D: vm3 (Base::Own) -> vm1 (Base::Boot) -> vm2 -> Runtime.
        let mut seen_d = HashSet::new();
        let vm3_d = vm3.allocated_bytes_dedup(&mut seen_d);
        let vm1_d = vm1.allocated_bytes_dedup(&mut seen_d);
        let vm2_d = vm2.allocated_bytes_dedup(&mut seen_d);
        let rt_d = rt.retained_bytes_dedup(&mut seen_d);
        let sum_d = vm3_d.total() + vm1_d.total() + vm2_d.total() + rt_d;

        assert_eq!(sum_a, sum_b, "Order A vs B must match exactly");
        assert_eq!(sum_a, sum_c, "Order A vs C must match exactly");
        assert_eq!(sum_a, sum_d, "Order A vs D must match exactly");

        // After Runtime accounts for Base::Boot and BaseStrings, vm1 and vm2 report 0 for them.
        assert_eq!(vm1_a.heap_chunks, vm2_a.heap_chunks);
        assert_eq!(vm1_a.atoms, 0);
        assert_eq!(vm2_a.atoms, 0);
        assert!(vm1_b.heap_chunks > vm2_b.heap_chunks);
        assert!(vm1_b.atoms > 0);
        assert_eq!(vm2_b.atoms, 0);

        // Untouched cfgB Props::Boot(Arc<BootProps>) on vm3 dedup against Runtime.
        let vm3_solo = vm3.allocated_bytes();
        assert!(
            vm3_a.heap_payload < vm3_solo.heap_payload,
            "vm3 untouched boot Props/index must dedup against BootImage: after_rt={}, solo={}",
            vm3_a.heap_payload,
            vm3_solo.heap_payload
        );
    }

    #[test]
    fn cow_bytecode_arc_sharing_and_lazy_ic_dedup_across_vms() {
        use crate::strings::StrTable;

        let rt = Runtime::make();
        let module = rt
            .compile_module(
                r#"
                function pureSum(n) {
                    let acc = 0;
                    for (let i = 0; i < n; i++) {
                        acc = acc + i;
                    }
                    return acc;
                }
                function readFields(o) {
                    return o.a + o.b + o.c;
                }
                function unusedHelper(o) {
                    return o.x + o.y;
                }
                return { pureSum, readFields, unusedHelper };
                "#,
                "cow_ic.js",
            )
            .expect("compile_module");

        let mut vm1 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("vm1");
        let mut vm2 = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("vm2");

        let r1 = vm1
            .enter(|ctx| {
                let api = ctx.eval_compiled(&module).expect("eval vm1");
                ctx.root(api).expect("root1")
            })
            .expect("enter vm1");
        let r2 = vm2
            .enter(|ctx| {
                let api = ctx.eval_compiled(&module).expect("eval vm2");
                ctx.root(api).expect("root2")
            })
            .expect("enter vm2");

        // Unrebased pureSum bytecode shares the exact `Arc<[Op]>` across CompiledModule, vm1, vm2.
        let (mod_prog, mod_atoms) = module.parts();
        let mod_pure = mod_prog
            .protos
            .iter()
            .find(|p| mod_atoms.atom_text(p.name) == "pureSum")
            .expect("mod pureSum");
        let find_proto_idx = |s: &crate::LiveSession, name: &str| {
            s.vm()
                .protos
                .iter()
                .position(|p| s.vm().atoms.text(p.name) == name)
                .expect("proto")
        };
        let vm1_pure_idx = find_proto_idx(&vm1, "pureSum");
        let vm2_pure_idx = find_proto_idx(&vm2, "pureSum");
        let vm1_read_idx = find_proto_idx(&vm1, "readFields");
        let vm2_read_idx = find_proto_idx(&vm2, "readFields");
        let vm1_unused_idx = find_proto_idx(&vm1, "unusedHelper");

        assert!(Arc::ptr_eq(
            &mod_pure.code,
            &vm1.vm().protos[vm1_pure_idx].code
        ));
        assert!(Arc::ptr_eq(
            &vm1.vm().protos[vm1_pure_idx].code,
            &vm2.vm().protos[vm2_pure_idx].code
        ));

        // Uncalled functions hold zero IC heap bytes before first property access.
        assert_eq!(vm1.vm().protos[vm1_read_idx].meta.ic_len, 3);
        assert_eq!(vm1.vm().protos[vm1_unused_idx].meta.ic_len, 2);
        assert!(!vm1.vm().protos[vm1_read_idx].ic.is_init());
        assert_eq!(vm1.vm().protos[vm1_read_idx].ic.heap_bytes(), 0);
        assert!(!vm2.vm().protos[vm2_read_idx].ic.is_init());
        assert_eq!(vm2.vm().protos[vm2_read_idx].ic.heap_bytes(), 0);
        assert!(!vm1.vm().protos[vm1_unused_idx].ic.is_init());
        assert_eq!(vm1.vm().protos[vm1_unused_idx].ic.heap_bytes(), 0);

        // Shared Arc<[Op]> and Arc<ProtoMeta> dedup order-independently across module + VMs.
        let mut seen_a = HashSet::new();
        let mod_a = module.retained_bytes_dedup(&mut seen_a);
        let b1_a = vm1.allocated_bytes_dedup(&mut seen_a);
        let b2_a = vm2.allocated_bytes_dedup(&mut seen_a);

        let mut seen_b = HashSet::new();
        let b1_b = vm1.allocated_bytes_dedup(&mut seen_b);
        let b2_b = vm2.allocated_bytes_dedup(&mut seen_b);
        let mod_b = module.retained_bytes_dedup(&mut seen_b);

        // After `module` populates `seen_shared`, vm1 only counts the shared process-wide
        // `native_proto` (`FuncProto` + `code` + `ProtoMeta::empty()`); all module `Arc<[Op]>` and
        // `Arc<ProtoMeta>` bytes dedup to 0.
        assert_eq!(
            b1_a.protos_shared,
            proto_struct_bytes(&vm1.vm().native_proto)
                + proto_code_bytes(&vm1.vm().native_proto.code)
                + proto_meta_bytes(&vm1.vm().native_proto.meta)
        );
        assert_eq!(b2_a.protos_shared, 0);
        assert!(
            b1_b.protos_shared
                >= b1_a.protos_shared + proto_code_bytes(&vm1.vm().protos[vm1_pure_idx].code)
        );
        assert_eq!(b2_b.protos_shared, 0);
        assert_eq!(
            mod_a + b1_a.total() + b2_a.total(),
            b1_b.total() + b2_b.total() + mod_b,
            "shared Arc<[Op]> + Arc<ProtoMeta> accounting must be order-independent"
        );

        // Calling readFields in vm1 lazily initializes its 3-slot IC with exact protos_owned delta,
        // while uncalled unusedHelper in vm1 and readFields in vm2 keep 0 IC heap bytes.
        let before_call = vm1.allocated_bytes();
        let (first_val, second_val) = vm1
            .enter(|ctx| {
                let api = ctx.get_root(r1).expect("root1");
                let f = ctx.get(api, "readFields").expect("get readFields");
                let obj = ctx.object();
                ctx.set(obj, "a", Val::num(10.0)).expect("set a");
                ctx.set(obj, "b", Val::num(20.0)).expect("set b");
                ctx.set(obj, "c", Val::num(12.0)).expect("set c");
                let v1 = ctx.call(f, api, &[obj]).expect("call 1").as_f64();
                let v2 = ctx.call(f, api, &[obj]).expect("call 2").as_f64();
                (v1, v2)
            })
            .expect("enter call");
        assert_eq!(first_val, Some(42.0));
        assert_eq!(second_val, Some(42.0));

        let expected_ic = 3 * size_of::<std::sync::atomic::AtomicU32>();
        assert!(vm1.vm().protos[vm1_read_idx].ic.is_init());
        assert_eq!(vm1.vm().protos[vm1_read_idx].ic.heap_bytes(), expected_ic);
        assert!(!vm1.vm().protos[vm1_unused_idx].ic.is_init());
        assert_eq!(vm1.vm().protos[vm1_unused_idx].ic.heap_bytes(), 0);
        assert!(!vm2.vm().protos[vm2_read_idx].ic.is_init());
        assert_eq!(vm2.vm().protos[vm2_read_idx].ic.heap_bytes(), 0);
        assert_eq!(
            vm1.allocated_bytes().protos_owned,
            before_call.protos_owned + expected_ic
        );

        // Compiled program and BootImage also share `Arc<[Op]>` across two VMs.
        let compiled = rt
            .compile("function sq(x) { return x * x; } return sq(7);")
            .expect("compile");
        let cvm1 = rt
            .live_session(&compiled, &ProgramOptions::new())
            .expect("cvm1");
        let cvm2 = rt
            .live_session(&compiled, &ProgramOptions::new())
            .expect("cvm2");
        let c1_sq = find_proto_idx(&cvm1, "sq");
        let c2_sq = find_proto_idx(&cvm2, "sq");
        assert!(Arc::ptr_eq(
            &cvm1.vm().protos[c1_sq].code,
            &cvm2.vm().protos[c2_sq].code
        ));

        let boot_rt = Runtime::make().extension(BootExt(vec![module.clone()]));
        let bvm1 = boot_rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("bvm1");
        let bvm2 = boot_rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("bvm2");
        let b1_pure = find_proto_idx(&bvm1, "pureSum");
        let b2_pure = find_proto_idx(&bvm2, "pureSum");
        assert!(Arc::ptr_eq(
            &bvm1.vm().protos[b1_pure].code,
            &bvm2.vm().protos[b2_pure].code
        ));
        assert!(Arc::ptr_eq(&mod_pure.code, &bvm1.vm().protos[b1_pure].code));

        vm1.unroot(&[r1]);
        vm2.unroot(&[r2]);
    }

    #[test]
    fn compact_strbuf_owned_grow_builder_and_wtf_mem_stats_accounting() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<StrBuf>(), 24);
        #[cfg(target_pointer_width = "32")]
        assert!(size_of::<StrBuf>() <= 16);

        let mut atoms = Strings::fresh();
        atoms.gc_limit = usize::MAX;
        let mut seen = HashSet::new();
        assert_eq!(atoms_bytes(&atoms, &mut seen), 0);

        // Short string (<= INLINE_CAP) fits inline in StrBuf with 0 B owned heap text.
        let inline_id = atoms.alloc("inline_short".to_owned());
        assert_eq!(atoms.buf(inline_id).owned_heap_bytes(), 0);
        assert_eq!(
            atoms_bytes(&atoms, &mut HashSet::new()),
            vec_bytes(&atoms.bufs)
        );

        // Owned(Box<str>) (> INLINE_CAP) trims slack capacity from input String and accounts for
        // exact byte len.
        let mut slack = String::with_capacity(256);
        slack.push_str("owned_string_over_twenty_one");
        let owned_id = atoms.alloc(slack);
        assert_eq!(atoms.buf(owned_id).owned_heap_bytes(), 28);
        let after_owned = atoms_bytes(&atoms, &mut HashSet::new());
        assert_eq!(after_owned, vec_bytes(&atoms.bufs) + 28);

        // Static string owns 0 heap text bytes.
        let static_id = atoms.alloc_static("static_tail");
        assert_eq!(atoms.buf(static_id).owned_heap_bytes(), 0);

        // Promoting builder into `Strings::grow` shifts bytes from `Box<str>` to `atoms.grow`.
        atoms.set_builder(owned_id);
        atoms.push_in_place(owned_id, static_id);
        let g = atoms.buf(owned_id).grow_index().expect("builder in grow");
        assert_eq!(atoms.buf(owned_id).owned_heap_bytes(), 0);
        let expected_after_grow =
            vec_bytes(&atoms.bufs) + vec_bytes(&atoms.grow) + atoms.grow[g].capacity();
        assert_eq!(
            atoms_bytes(&atoms, &mut HashSet::new()),
            expected_after_grow
        );

        // Lone-surrogate WTF-16 string accounts for both `LazyWtf` and carrier `Box<str>` bytes.
        let wtf_id = atoms.alloc_units(&[0xD800, 0x0041, 0xDC00]);
        assert!(atoms.wtf.heap_bytes() > 0);
        assert!(atoms.buf(wtf_id).owned_heap_bytes() > 0);
        let expected_after_wtf = vec_bytes(&atoms.bufs)
            + vec_bytes(&atoms.grow)
            + atoms.grow[g].capacity()
            + atoms.wtf.heap_bytes()
            + atoms.buf(wtf_id).owned_heap_bytes();
        assert_eq!(atoms_bytes(&atoms, &mut HashSet::new()), expected_after_wtf);

        // Freezing into `BaseStrings` accounts for compact 24-byte `StrBuf`s, owned text, and wtf.
        let frozen = atoms.into_base();
        let base_bytes = base_strings_bytes(&frozen, &mut HashSet::new());
        assert!(base_bytes > frozen.bufs.len() * size_of::<StrBuf>());

        // End-to-end LiveSession builder + lone-surrogate burst grows `atoms` while rooted and
        // drops cleanly once unrooted and collected (immune to `LiveExit` / `GC_STRESS`).
        let rt = Runtime::make();
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("live session");
        let baseline = session.allocated_bytes();
        let root = session
            .enter(|ctx| {
                let out = ctx
                    .eval_module(
                        r#"
                        const out = [];
                        for (let i = 0; i < 400; i++) {
                            let s = "row_" + i;
                            for (let j = 0; j < 20; j++) s += "_chunk_" + j;
                            out.push(s);
                            out.push("\uD800_" + i);
                        }
                        return out;
                        "#,
                        "strbuf_burst.js",
                    )
                    .expect("burst eval");
                ctx.root(out).expect("root burst")
            })
            .expect("enter burst");
        let spiked = session.allocated_bytes();
        assert!(
            spiked.atoms > baseline.atoms,
            "expected builder + wtf burst to grow atoms bytes: baseline={baseline:?}, spiked={spiked:?}"
        );
        session.unroot(&[root]);
        session.collect_garbage();
        session.collect_garbage();
        let after_gc = session.allocated_bytes();
        assert!(
            after_gc.atoms < spiked.atoms,
            "expected full GC to reclaim builder + wtf burst: spiked={spiked:?}, after_gc={after_gc:?}"
        );
    }

    #[test]
    fn slot_packed_arrays_maps_sets_and_closures_stay_compact() {
        let rt = Runtime::make();
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("live session");

        // 1. HostCtx::array allocates exact Slot capacity (4096 * 8 = 32 KiB, never retaining an
        //    oversized 64 KiB Vec<Value> buffer).
        let b0 = session.allocated_bytes();
        let r_host_arr = session
            .enter(|ctx| {
                let vals: Vec<Val<'_>> = (0..4096).map(|i| Val::num(i as f64)).collect();
                let arr = ctx.array(&vals);
                ctx.root(arr).expect("root host arr")
            })
            .expect("enter host arr");
        let b1 = session.allocated_bytes();
        let host_arr_delta = b1.heap_payload.saturating_sub(b0.heap_payload);
        assert_eq!(
            host_arr_delta,
            4096 * size_of::<crate::value::Slot>(),
            "expected exact 4096 * 8 B HostCtx::array payload, got {host_arr_delta}"
        );

        // 2. JS new Array(4096): 32 KiB backing slots (was 64 KiB with 16-byte Value).
        let r_arr = session
            .enter(|ctx| {
                let arr = ctx
                    .eval_module(
                        "const a = new Array(4096); for (let i = 0; i < 4096; i++) a[i] = i; return a;",
                        "packed_arr.js",
                    )
                    .expect("arr eval");
                ctx.root(arr).expect("root arr")
            })
            .expect("enter arr");
        let b2 = session.allocated_bytes();
        let arr_delta = b2.heap_payload.saturating_sub(b1.heap_payload);
        assert!(
            (32 * 1024..40 * 1024).contains(&arr_delta),
            "expected 4096-element JS Array payload ~32 KiB, got {arr_delta}"
        );

        // 3. Packed Map (16 B/entry) vs dedicated OrderedSet (8 B/entry) with identical 4096-key
        //    hash indices so the delta isolates the 8 B/entry savings (~32 KiB).
        let r_map = session
            .enter(|ctx| {
                let m = ctx
                    .eval_module(
                        "const m = new Map(); for (let i = 0; i < 4096; i++) m.set(i, i * 2); return m;",
                        "packed_map.js",
                    )
                    .expect("map eval");
                ctx.root(m).expect("root map")
            })
            .expect("enter map");
        let b3 = session.allocated_bytes();
        let map_delta = b3.heap_payload.saturating_sub(b2.heap_payload);

        let r_set = session
            .enter(|ctx| {
                let s = ctx
                    .eval_module(
                        "const s = new Set(); for (let i = 0; i < 4096; i++) s.add(i); return s;",
                        "packed_set.js",
                    )
                    .expect("set eval");
                ctx.root(s).expect("root set")
            })
            .expect("enter set");
        let b4 = session.allocated_bytes();
        let set_delta = b4.heap_payload.saturating_sub(b3.heap_payload);

        assert!(
            set_delta + 30 * 1024 <= map_delta,
            "expected OrderedSet (8 B/entry) to save ~32 KiB over OrderedMap (16 B/entry): set={set_delta}, map={map_delta}"
        );

        // 4. Packed Closure (<= 56 B on 64-bit, down from 72 B).
        let r_closures = session
            .enter(|ctx| {
                let list = ctx
                    .eval_module(
                        "const fs = new Array(256); for (let i = 0; i < 256; i++) fs[i] = () => 1; return fs;",
                        "packed_closures.js",
                    )
                    .expect("closures eval");
                ctx.root(list).expect("root closures")
            })
            .expect("enter closures");
        let b5 = session.allocated_bytes();
        let closure_delta = b5.heap_payload.saturating_sub(b4.heap_payload);
        // 256 closures * 48 B + 256 * 8 B array = 14,336 B (plus 1 module closure = 48 B).
        assert!(
            closure_delta <= 256 * (size_of::<Closure>() + size_of::<crate::value::Slot>()) + 256,
            "expected 256 packed closures + array <= 16 KiB, got {closure_delta}"
        );

        session.unroot(&[r_host_arr, r_arr, r_map, r_set, r_closures]);
    }

    #[test]
    fn obj64_inline1_and_shaped_props_report_compact_heap_bytes() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<Obj>(), 64);
        assert_eq!(size_of::<crate::object::Props>(), 16);

        let rt = Runtime::make();
        let mut session = rt
            .live_session("undefined;", &ProgramOptions::new())
            .expect("live session");

        // 1. 256 single-property Inline1 objects add ZERO per-object property heap bytes
        //    (only the holding array's 256 * 8 B slots).
        let before_inline = session.allocated_bytes();
        let r_inline = session
            .enter(|ctx| {
                let arr = ctx
                    .eval_module(
                        "const a = []; for (let i = 0; i < 256; i++) a.push({ v: i }); return a;",
                        "inline1.js",
                    )
                    .expect("inline1");
                ctx.root(arr).expect("root inline1")
            })
            .expect("enter inline1");
        let after_inline = session.allocated_bytes();
        let inline_payload_delta = after_inline
            .heap_payload
            .saturating_sub(before_inline.heap_payload);
        // Only the 256-slot array (<= 512 * 8 B) + 1 module closure (<= 56 B); zero prop buffers!
        assert!(
            inline_payload_delta <= 512 * size_of::<crate::value::Slot>() + 256,
            "expected 256 Inline1 objects to allocate 0 prop heap bytes, got delta {inline_payload_delta}"
        );

        // 2. 256 4-property Shaped4 objects share one ShapeId and use 32 B/object (8 B/slot),
        //    half the old 64 B/object Vec<Prop> storage.
        let before_shaped = session.allocated_bytes();
        let r_shaped = session
            .enter(|ctx| {
                let arr = ctx
                    .eval_module(
                        "const a = []; for (let i = 0; i < 256; i++) a.push({ a: i, b: i + 1, c: i + 2, d: i + 3 }); return a;",
                        "shaped4.js",
                    )
                    .expect("shaped4");
                ctx.root(arr).expect("root shaped4")
            })
            .expect("enter shaped4");
        let after_shaped = session.allocated_bytes();
        let shaped_payload_delta = after_shaped
            .heap_payload
            .saturating_sub(before_shaped.heap_payload);
        // 256 * 32 B (Shaped4) = 8,192 B + array (<= 4,096 B) + closure (<= 56 B) < 13,000 B
        // (vs old 256 * 64 B = 16,384 B + array > 20,000 B).
        assert!(
            shaped_payload_delta >= 256 * 32,
            "expected >= 256 * 32 B for 256 Shaped4 objects, got {shaped_payload_delta}"
        );
        assert!(
            shaped_payload_delta <= 256 * 32 + 512 * size_of::<crate::value::Slot>() + 256,
            "expected compact Shaped4 payload <= ~12.5 KiB, got {shaped_payload_delta}"
        );
        assert!(
            session.vm().shapes.heap_bytes() > 0,
            "ShapeTable must report non-zero heap bytes once shapes are created"
        );
        assert!(after_shaped.vm_tables >= session.vm().shapes.heap_bytes());

        session.unroot(&[r_inline, r_shaped]);
    }
}
