//! Incremental mark-sweep for long-lived runs, in the style of Lua 5.1.
//!
//! Objects, closure cells and strings keep their ids: a freed slot goes on a free list and a later allocation reuses
//! it. A cycle runs Idle → Mark → SweepWeak → Sweep → Idle (skipping SweepWeak when marking reached no `WeakMap` or
//! `WeakSet`, and ending Sweep with `Trim` after a spike), a bounded step at a time, and only at safe points
//! (`Vm::gc_point`), where every live value is in the VM's structures. Steps are paid for by allocation: a run that
//! allocates nothing does no collector work, and a run that never reaches the first threshold never collects at all.
//!
//! - Allocation stays a compare and a push. Each arena compares its length with a limit, which is the room left
//!   before the next cycle; at the limit, or whenever a free list holds slots or a cycle runs, the limit is 0 and the
//!   cold path (`gc_alloc` and friends) reuses slots, colours them and counts the debt that schedules steps.
//! - Colours: white (unreached), grey (reached, references not traced yet), black, and free. What a cycle allocates
//!   survives it: a new object is black while marking, and black or white during the sweep depending on whether the
//!   sweep has passed its slot. Cells and strings made after the cycle started are beyond the sweep's end, so they
//!   survive without a colour.
//! - Marking keeps a snapshot of the heap as the cycle started (Yuasa): the roots are scanned once, at the start, and
//!   everything they reached then survives. The first write to an object while marking traces it before the write
//!   (`Heap`'s `IndexMut`), overwriting a cell shades its old value (`Vm::gc_cell_write`), and reading a value from a
//!   `WeakMap` while marking shades that value (`Vm::gc_shade_value`), so no reference the snapshot held is lost.
//!   Values only move between the roots and the heap, and the roots need no barrier: what the program can reach later
//!   was in the snapshot or is new, hence black.
//! - `WeakMap` and `WeakSet` entries are ephemerons (Hayes, 1997): an entry lives while its table and its key do.
//!   Marking scans each live `WeakMap`'s entries in parts, between its other work, by logical position, which the
//!   program's deletes and compaction keep (`Marker::scan_weak`). An entry whose key is marked marks its value; the
//!   value of one whose key is white waits under the key, and the key's tracing releases it, to be marked a value at a
//!   time. Marking ends when nothing is grey or released and every live `WeakMap` is scanned: what still waits has a
//!   key nothing reached. That end needs no further pass, of the roots or of the tables. `SweepWeak` then deletes the
//!   entries with white keys from the live `WeakMap`s and `WeakSet`s, a part at a time, before `Sweep` frees any
//!   object. A run that has made no weak table (`Heap::weak`) marks with a loop of its own, which does none of this.
//! - Work is counted in slots traced, and an object's long part (properties, elements, entries) is traced, a weak
//!   table scanned and swept, `CHUNK` slots at a time, and a key's waiting values marked one at a time, so a step stays
//!   short whatever the objects' and tables' sizes. Only the barrier traces a whole object at once.
//! - The collector's state lives only in memory. A snapshot taken between steps, in any phase, saves the heap as it
//!   is, garbage and the entries of dead keys included, and the resumed run starts with no cycle: its first cycle
//!   collects them.
//! - Stack slots hold a cell as its raw index, which reads as a tiny number, so the stack is scanned conservatively for
//!   cells: a slot whose bits are a valid cell index keeps that cell. Zero keeps cell 0.
//! - What a fresh runtime makes (objects, strings, cells and atoms below `snapshot_base`, a compiled program's atoms
//!   among them) is permanent.
//! - An atom lives exactly as long as its string. Marking an object marks its keys' atoms, a Map or Set keeps a string
//!   key as its atom's string, and so does `JSON.stringify` for the keys it holds. The interner is a weak table: while
//!   a cycle runs, an atom it gives out is shaded, as anything the program obtains then is black. The sweep frees the
//!   atoms whose strings were not reached, before it frees strings, and the interner reuses their ids.
//! - Short strings share an arena buffer. Once it is large a cycle retires it: the sweep copies its surviving strings
//!   out, and the cycle after drops it. Any other shared buffer is dropped once no live string points into it.
//! - Snapshots save a freed object as an empty object, a freed string as "" and a freed cell as undefined, which a
//!   resumed run collects again, and a freed atom as null, which it restores as a free id.

use std::ops::{Deref, DerefMut, Index, IndexMut};
use std::sync::Arc;

use crate::object::{Kind, Obj};
use crate::reach::Ref;
use crate::strings::{Atom, NO_ATOM, NO_GROW, StrBuf, StrId, Strings};
use crate::value::{Id, Slot, Value};
use crate::vm::Vm;

const WHITE: u8 = 0;
const GREY: u8 = 1;
const BLACK: u8 = 2;
const FREE: u8 = 3;
/// Packed 2-bit colour slots per `u64` word in `ColorVec`.
const SLOTS_PER_WORD: usize = 32;
/// Word where all 32 2-bit slots hold `BLACK` (`0b10`).
const ALL_BLACK_WORD: u64 = 0xAAAA_AAAA_AAAA_AAAA;
/// Word where all 32 2-bit slots hold `FREE` (`0b11`).
const ALL_FREE_WORD: u64 = u64::MAX;

/// Slots in use (objects, cells and strings) at which the first cycle starts while the program computes. A short
/// program, which most are, stays below it and never collects: it ends first, and its whole heap goes at once.
const FIRST: usize = 64 * 1024;
/// The least room a cycle leaves before the next one starts while the program computes, so a small heap does not
/// collect all the time.
const FLOOR: usize = 64 * 1024;
/// A run that stops to wait for the host collects there, whole, once it has made this many slots since its last
/// cycle (and half of what that cycle left): the wait is time the program was not going to use, so a long-lived run,
/// which waits between its events, stays small without a program that only computes paying for it.
const IDLE_ROOM: usize = 8 * 1024;
/// Slots made since the last cycle before `LiveSession::enter` exit (`gc_live_exit`) begins an
/// incremental collection, matching `GcShrinkMode::LiveExit`'s `max(live, LIVE_EXIT_ROOM) + HEAP_CHUNK`
/// headroom (one full chunk of floating-garbage margin so steady interactive turns stay within 2–3
/// chunks with zero chunk thrashing instead of climbing to `IDLE_ROOM`'s 9 chunks).
const LIVE_EXIT_ROOM: usize = HEAP_CHUNK;
/// The most slots in use for a whole cycle at a wait: beyond it a cycle takes longer than a wait should, and the
/// run collects in steps as it allocates.
const IDLE_MAX: usize = 256 * 1024;
/// Allocations between steps.
const STEP: usize = 256;
/// Work units per allocation: enough to finish a cycle before the heap grows by about half. A unit is about what
/// tracing one slot costs, a nanosecond or so.
const MUL: usize = 128;
/// The most work units in one step, which bounds its pause.
const MAX_WORK: usize = 64 * 1024;
/// What freeing a slot's contents, or giving a string text of its own, costs on top: a call to the allocator.
const FREE_WORK: usize = 16;
/// The most heap chunks a step frees after a spike (`Trim`), each a call to the allocator for 64 KiB on 64-bit.
const TRIM_CHUNKS: usize = 8;
/// What moving a slot to the rebuilt free list costs (`Trim`): the list is new memory, which the system has to map.
const MOVE_WORK: usize = 4;
/// What deleting a dead entry from a weak table costs on top of looking at its slot.
const WEAK_DELETE: usize = 4;
/// The short strings' buffer is retired at a cycle's start once it holds this many bytes.
const ARENA_RETIRE: usize = 64 * 1024;
/// Slots of one object traced at a time; a few in the stress mode, so objects are often traced in part.
const CHUNK: usize = 4096;
const STRESS_CHUNK: usize = 3;
/// The least work units per step in the stress mode, where steps are as small as the debt allows, so cycles
/// interleave with the program as much as possible.
const STRESS_WORK: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Phase {
    #[default]
    Idle,
    /// Marking, then, with `Heap::marking` off, sweeping the weak tables (`SweepWeak`), which colours what it allocates
    /// as marking does. One variant for both keeps the allocation paths' matches as they are.
    Mark,
    Sweep,
}

/// Shrink floor policy for the active GC cycle (`Vm::gc_sparse` and `Vm::gc_aux_trim`), upgraded monotonically when a
/// cycle started during compute is driven at an idle wait, a `LiveSession::enter` exit, or an explicit full
/// collection (`Compute < Idle < LiveExit < Full`) and reset to `Compute` when the cycle returns to `Phase::Idle`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Debug)]
enum GcShrinkMode {
    /// Compute-paced cycles (`gc_point`, `gc_step`, and `LiveSession::gc_step`): retain `2 * max(live, FLOOR)`
    /// headroom so tight allocation loops reuse chunks in place instead of shrinking and reallocating them, and keep
    /// `ARENA_SHRINK_FLOOR` (4k slots) on auxiliary arenas.
    #[default]
    Compute,
    /// Standalone `Program` host-wait cycles (`gc_idle`): retain `max(live, IDLE_ROOM) + HEAP_CHUNK` headroom (at
    /// most 9 chunks / 576 KiB for `live == 0` and 10 chunks / 640 KiB for `1 <= live <= 1,024`), matching the
    /// `IDLE_ROOM` (8k) / `live / 2` collection trigger with a one-chunk margin so steady single- and two-frame waits
    /// never thrash chunks while 11+ chunk spikes reclaim automatically on idle; auxiliary arenas keep
    /// `ARENA_SHRINK_FLOOR` (4k slots).
    Idle,
    /// `LiveSession::enter` exit cycles (`gc_live_exit`): retain `max(live, LIVE_EXIT_ROOM) + HEAP_CHUNK`
    /// headroom (2–3 chunks / 128–192 KiB ceiling for `live <= 1,024`), keeping a full 1,024-object (64 KiB) active
    /// headroom even after trimming bursts so interactive turns never thrash chunks; auxiliary arenas lower their
    /// shrink floor to `LIVE_EXIT_AUX_SHRINK_FLOOR` (1k slots), small tables use `LIVE_EXIT_SMALL_FLOOR` (16),
    /// cached `arg_pool` vectors use `LIVE_EXIT_ARG_INNER_FLOOR` (32), `from_base` delta interner maps tighten to
    /// `DELTA_MAP_SHRINK_MIN` (64), and `RegExpCache` / `spare_frames` stay warm.
    LiveExit,
    /// Explicit full collection (`gc_collect_full` / `LiveSession::collect_garbage` / `LiveSession::trim_idle`):
    /// retain `max(live / 2, FULL_ROOM)` headroom so `live <= 683` trims 2+ chunks down to 1 chunk (64 KiB),
    /// `live > 683` keeps 2 chunks without thrashing, and `live <= 1,365` trims 3+ chunks; auxiliary and heap
    /// mark/free vectors lower their shrink floor to `FULL_AUX_SHRINK_FLOOR` (64 slots), `grow`/`wtf` and small
    /// tables release empty allocations (`0` floor), `stack`/`frames` tighten to `32`/`8`, the active short-string
    /// arena is retired so survivors evacuate and dead buffer bytes drop, and `RegExpCache` / `spare_frames` /
    /// `arg_pool` are cleared.
    Full,
}

impl GcShrinkMode {
    /// Minimum chunk slot budget (`live + headroom`) required to keep the trailing chunk instead of running `Trim`.
    #[inline]
    fn sparse_budget(self, live: usize) -> usize {
        let headroom = match self {
            Self::Compute => live.max(FLOOR).saturating_mul(2),
            Self::Idle => live.max(IDLE_ROOM).saturating_add(HEAP_CHUNK),
            Self::LiveExit => live.max(LIVE_EXIT_ROOM).saturating_add(HEAP_CHUNK),
            Self::Full => (live / 2).max(FULL_ROOM),
        };
        live.saturating_add(headroom)
    }

    /// Capacity floor below which `AuxTrim` and post-`Trim` vector shrinking skip shrinking auxiliary arenas
    /// (`bufs`, `cells`, atoms) and heap/auxiliary mark and free vectors (all shrink under 4× hysteresis toward
    /// `max(2 * len, floor)`).
    #[inline]
    fn aux_floor(self) -> usize {
        match self {
            Self::Compute | Self::Idle => ARENA_SHRINK_FLOOR,
            Self::LiveExit => LIVE_EXIT_AUX_SHRINK_FLOOR,
            Self::Full => FULL_AUX_SHRINK_FLOOR,
        }
    }

    /// Capacity floor for small VM execution and `LiveSession` tables: `GROW_SHRINK_FLOOR` during
    /// compute/idle cycles, `LIVE_EXIT_SMALL_FLOOR` (16) on `LiveExit`, and `0` on explicit `Full` /
    /// `trim_idle` so empty idle tables release their backing allocations completely while non-empty
    /// tables retain 2× headroom under 4× hysteresis.
    #[inline]
    fn small_floor(self) -> usize {
        match self {
            Self::Compute | Self::Idle => GROW_SHRINK_FLOOR,
            Self::LiveExit => LIVE_EXIT_SMALL_FLOOR,
            Self::Full => 0,
        }
    }

    /// Capacity floor for `Strings::grow`, `Strings::wtf`, and their auxiliary vectors:
    /// `GROW_SHRINK_FLOOR` (64) during compute/idle/`LiveExit` cycles, and `0` on explicit `Full` / `trim_idle`.
    #[inline]
    fn grow_floor(self) -> usize {
        match self {
            Self::Compute | Self::Idle | Self::LiveExit => GROW_SHRINK_FLOOR,
            Self::Full => 0,
        }
    }

    /// Capacity floor for `Vm::stack`: `STACK_SHRINK_FLOOR` (128) during compute/idle/`LiveExit`,
    /// `FULL_STACK_SHRINK_FLOOR` (32) on explicit `Full` / `trim_idle`.
    #[inline]
    fn stack_floor(self) -> usize {
        match self {
            Self::Compute | Self::Idle | Self::LiveExit => STACK_SHRINK_FLOOR,
            Self::Full => FULL_STACK_SHRINK_FLOOR,
        }
    }

    /// Capacity floor for `Vm::frames`: `FRAMES_SHRINK_FLOOR` (64) during compute/idle/`LiveExit`,
    /// `FULL_FRAMES_SHRINK_FLOOR` (8) on explicit `Full` / `trim_idle`.
    #[inline]
    fn frames_floor(self) -> usize {
        match self {
            Self::Compute | Self::Idle | Self::LiveExit => FRAMES_SHRINK_FLOOR,
            Self::Full => FULL_FRAMES_SHRINK_FLOOR,
        }
    }

    /// Capacity floor for each cached argument `Vec` inside `Vm::arg_pool` (`64` on `Compute`/`Idle`,
    /// `32` on `LiveExit` so typical variadic native calls do not oscillate, `0` on `Full`).
    #[inline]
    fn arg_pool_inner_floor(self) -> usize {
        match self {
            Self::Compute | Self::Idle => GROW_SHRINK_FLOOR,
            Self::LiveExit => LIVE_EXIT_ARG_INNER_FLOOR,
            Self::Full => 0,
        }
    }

    /// `(floor, min_cap)` bounds for `ObjIds::map` shrinking under 4× hysteresis with 2× headroom.
    #[inline]
    fn obj_ids_bounds(self) -> (usize, usize) {
        match self {
            Self::Compute | Self::Idle => (OBJ_IDS_SHRINK_FLOOR, OBJ_IDS_SHRINK_MIN),
            Self::LiveExit => (LIVE_EXIT_OBJ_IDS_SHRINK_FLOOR, LIVE_EXIT_OBJ_IDS_SHRINK_MIN),
            Self::Full => (0, 0),
        }
    }

    /// `(floor, min_cap)` bounds for `Strings::map` shrinking under 4× hysteresis with 2× headroom.
    /// When `has_base` is true (`Strings::from_base`), the delta map starts empty and typically holds
    /// few runtime-interned keys, so `LiveExit` and `Full` tighten it to a 128-bucket ceiling.
    #[inline]
    fn map_bounds(self, has_base: bool) -> (usize, usize) {
        match self {
            Self::LiveExit | Self::Full if has_base => {
                (DELTA_MAP_SHRINK_FLOOR, DELTA_MAP_SHRINK_MIN)
            }
            Self::Compute | Self::Idle | Self::LiveExit | Self::Full => {
                (MAP_SHRINK_FLOOR, MAP_SHRINK_MIN)
            }
        }
    }

    #[inline]
    fn upgrade(&mut self, next: Self) {
        if next > *self {
            *self = next;
        }
    }
}

/// Whether the stress mode is on: a cycle runs all the time, in tiny steps at every safe point the run reaches while
/// it allocates. Internal; tests turn it on with `PSYCHOSCRIPT_GC_STRESS=1` to find missing roots and barriers.
fn stress() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PSYCHOSCRIPT_GC_STRESS").is_some_and(|v| v == "1"))
}

/// Objects to a chunk of the heap: 1,024 of them are 64 KiB (64 B per `Obj` on 64-bit).
const HEAP_CHUNK_BITS: u32 = 10;
pub(crate) const HEAP_CHUNK: usize = 1 << HEAP_CHUNK_BITS;
const HEAP_CHUNK_MASK: usize = HEAP_CHUNK - 1;

/// From this many slots on, a full arena moves to a new allocation instead of growing in place.
const ARENA_MOVE_FROM: usize = 4096;
/// Minimum chunk headroom retained on explicit `GcShrinkMode::Full` collections (`live + max(live / 2, FULL_ROOM)`).
const FULL_ROOM: usize = HEAP_CHUNK / 4;
/// Capacity floors below which post-spike shrinking is skipped (`AuxTrim` and post-`Trim` vector shrinking use 4×
/// hysteresis toward `max(2 * len, GcShrinkMode::aux_floor())`; `Vm::gc_sparse` uses
/// `GcShrinkMode::sparse_budget(live) <= (chunks - 1) * HEAP_CHUNK`).
const ARENA_SHRINK_FLOOR: usize = 4096;
/// Tighter capacity floor for auxiliary arenas and heap mark/free vectors on `GcShrinkMode::LiveExit` cycles.
const LIVE_EXIT_AUX_SHRINK_FLOOR: usize = 1024;
/// Tighter capacity floor for auxiliary arenas and heap mark/free vectors on explicit `GcShrinkMode::Full` cycles.
const FULL_AUX_SHRINK_FLOOR: usize = 64;
const MAP_SHRINK_FLOOR: usize = 1024;
/// Matches `Strings::new`'s initial interner map capacity (one 512-bucket table).
const MAP_SHRINK_MIN: usize = 448;
/// Tighter delta interner map bounds when `Strings::base.is_some()` (128-bucket table: capacity 112 <= 128).
const DELTA_MAP_SHRINK_FLOOR: usize = 128;
const DELTA_MAP_SHRINK_MIN: usize = 64;
const GROW_SHRINK_FLOOR: usize = 64;
const LIVE_EXIT_SMALL_FLOOR: usize = 16;
const LIVE_EXIT_ARG_INNER_FLOOR: usize = 32;
const STACK_SHRINK_FLOOR: usize = 128;
const FULL_STACK_SHRINK_FLOOR: usize = 32;
const FRAMES_SHRINK_FLOOR: usize = 64;
const FULL_FRAMES_SHRINK_FLOOR: usize = 8;
const OBJ_IDS_SHRINK_FLOOR: usize = 128;
const OBJ_IDS_SHRINK_MIN: usize = 56;
const LIVE_EXIT_OBJ_IDS_SHRINK_FLOOR: usize = 64;
const LIVE_EXIT_OBJ_IDS_SHRINK_MIN: usize = 28;
/// Total vectors/maps visited by `AuxTrim::Shrink` (including VM execution and `LiveSession` tables).
const AUX_SHRINK_COUNT: u8 = 35;

#[inline]
pub(crate) fn shrink_vec_target(len: usize, floor: usize) -> usize {
    len.saturating_mul(2).max(floor)
}

#[inline]
pub(crate) fn should_shrink_vec<T>(v: &Vec<T>, floor: usize) -> bool {
    let cap = v.capacity();
    let len = v.len();
    cap > shrink_vec_target(len, floor) && len.saturating_mul(4) <= cap
}

#[inline]
fn should_shrink_deque<T>(d: &std::collections::VecDeque<T>, floor: usize) -> bool {
    let cap = d.capacity();
    let len = d.len();
    cap > shrink_vec_target(len, floor) && len.saturating_mul(4) <= cap
}

#[inline]
fn shrink_map_target(len: usize, min_cap: usize) -> usize {
    len.saturating_mul(2).max(min_cap)
}

#[inline]
fn should_shrink_map(map: &hashbrown::HashTable<Atom>, floor: usize, min_cap: usize) -> bool {
    let cap = map.capacity();
    let len = map.len();
    cap > floor && cap > shrink_map_target(len, min_cap) && len.saturating_mul(4) <= cap
}

#[inline]
fn should_trim_tail(
    cap: usize,
    len: usize,
    live: usize,
    floor: usize,
    base: usize,
    last_free: bool,
) -> bool {
    cap > floor && live.saturating_mul(4) <= cap && len > base && last_free
}

#[inline]
fn shrink_vec_direct<T>(v: &mut Vec<T>, floor: usize) {
    if should_shrink_vec(v, floor) {
        v.shrink_to(shrink_vec_target(v.len(), floor));
    }
}

/// Shrinks `v` toward `max(2 * len, floor)` under 4× hysteresis, performing at most one
/// `shrink_to` per GC step. Always makes progress when `work == 0 && !*shrunk`, even for tiny budgets.
pub(crate) fn try_shrink_vec<T>(
    v: &mut Vec<T>,
    floor: usize,
    work: &mut usize,
    budget: usize,
    shrunk: &mut bool,
) -> bool {
    if !should_shrink_vec(v, floor) {
        return true;
    }
    let len = v.len();
    if *shrunk || (*work > 0 && work.saturating_add(len) >= budget) {
        return false;
    }
    v.shrink_to(shrink_vec_target(len, floor));
    *work = work.saturating_add(len.max(1));
    *shrunk = true;
    true
}

/// Shrinks `VecDeque` `d` toward `max(2 * len, floor)` under 4× hysteresis, sharing the
/// single-shrink-per-step budget.
fn try_shrink_deque<T>(
    d: &mut std::collections::VecDeque<T>,
    floor: usize,
    work: &mut usize,
    budget: usize,
    shrunk: &mut bool,
) -> bool {
    if !should_shrink_deque(d, floor) {
        return true;
    }
    let len = d.len();
    if *shrunk || (*work > 0 && work.saturating_add(len) >= budget) {
        return false;
    }
    d.shrink_to(shrink_vec_target(len, floor));
    *work = work.saturating_add(len.max(1));
    *shrunk = true;
    true
}

/// Shrinks `Strings::map` toward `max(2 * len, min_cap)` under 4× hysteresis, sharing the
/// single-shrink-per-step budget.
fn try_shrink_map(
    atoms: &mut Strings,
    floor: usize,
    min_cap: usize,
    work: &mut usize,
    budget: usize,
    shrunk: &mut bool,
) -> bool {
    if !should_shrink_map(&atoms.map, floor, min_cap) {
        return true;
    }
    let cap = atoms.map.capacity();
    let len = atoms.map.len();
    if *shrunk || (*work > 0 && work.saturating_add(cap) >= budget) {
        return false;
    }
    atoms.shrink_map(shrink_map_target(len, min_cap));
    *work = work.saturating_add(cap.max(1));
    *shrunk = true;
    true
}

trait SlotId: Copy {
    fn to_usize(self) -> usize;
    fn from_usize(i: usize) -> Self;
}

impl SlotId for u32 {
    #[inline(always)]
    fn to_usize(self) -> usize {
        self as usize
    }

    #[inline(always)]
    fn from_usize(i: usize) -> Self {
        i as u32
    }
}

impl SlotId for usize {
    #[inline(always)]
    fn to_usize(self) -> usize {
        self
    }

    #[inline(always)]
    fn from_usize(i: usize) -> Self {
        i
    }
}

/// Incremental, resumable tail scan and free-list rebuild for a flat arena (`Strings` / `Vm::cells`),
/// matching `Trim` for `Heap`: every free slot resides in exactly one of `old[front..back]`, the
/// rebuilt `free` list, or the trailing run `lo..hi`. Live IDs never move.
#[derive(Clone)]
struct ListTrim<T> {
    old: Vec<T>,
    front: usize,
    back: usize,
    lo: usize,
    hi: usize,
    scanning: bool,
    free: usize,
}

impl<T: SlotId> ListTrim<T> {
    fn start(free_list: &mut Vec<T>, arena_len: usize) -> Self {
        let old = std::mem::take(free_list);
        let n = old.len();
        Self {
            old,
            front: 0,
            back: n,
            lo: arena_len,
            hi: arena_len,
            scanning: true,
            free: n,
        }
    }

    /// Hands out a free slot while trimming runs: `old` from the front, then the rebuilt `free`,
    /// then the bottom of `lo..hi` (stopping the downward scan).
    fn take(&mut self, free: &mut Vec<T>, is_free: impl Fn(usize) -> bool) -> Option<T> {
        while self.front < self.back {
            let id = self.old[self.front];
            self.front += 1;
            let idx = id.to_usize();
            if idx < self.lo && is_free(idx) {
                self.free = self.free.saturating_sub(1);
                return Some(id);
            }
        }
        let id = match free.pop() {
            Some(id) => id,
            None if self.lo < self.hi => {
                self.scanning = false;
                let idx = self.lo;
                self.lo += 1;
                T::from_usize(idx)
            }
            None => return None,
        };
        self.free = self.free.saturating_sub(1);
        Some(id)
    }

    /// Advances tail scanning and `old` draining within `budget`. Returns `true` when both finish
    /// (and, if the arena grew past `hi`, any un-truncated `lo..hi` slots have been moved back into
    /// `free`), leaving at most a contiguous free tail `lo..hi` with `hi == arena_len` to truncate.
    fn advance(
        &mut self,
        free: &mut Vec<T>,
        floor: usize,
        arena_len: usize,
        work: &mut usize,
        budget: usize,
        is_free: impl Fn(usize) -> bool,
    ) -> bool {
        if self.hi != arena_len {
            self.scanning = false;
        }
        while self.scanning && *work < budget {
            if self.lo > floor && is_free(self.lo - 1) {
                self.lo -= 1;
                *work += 1;
            } else {
                self.scanning = false;
            }
        }
        if !self.scanning {
            while self.back > self.front && *work < budget {
                self.back -= 1;
                let id = self.old[self.back];
                let idx = id.to_usize();
                if idx < self.lo && is_free(idx) {
                    free.push(id);
                    *work += MOVE_WORK;
                }
                *work += 1;
            }
            if self.back == self.front && self.old.capacity() > 0 {
                self.old = Vec::new();
            }
        }
        // If the arena grew past `hi` (e.g. `alloc_static` in `making_builtins`) while a tail run
        // `lo..hi` remained, return those slots to `free` incrementally instead of losing them.
        if self.hi != arena_len {
            debug_assert!(self.hi == self.lo || self.hi <= arena_len);
            while self.hi > self.lo && *work < budget {
                self.hi -= 1;
                if is_free(self.hi) {
                    free.push(T::from_usize(self.hi));
                    *work += MOVE_WORK;
                }
                *work += 1;
            }
            return !self.scanning && self.back == self.front && self.hi == self.lo;
        }
        !self.scanning && self.back == self.front
    }
}

/// Explicit state machine for budgeted post-sweep cleanup of `Strings` and `Vm::cells`
/// (`Vm::gc_aux_trim`). Stored inside boxed `StrGc` so `Vm` and `Strings` keep their exact layout.
#[derive(Clone)]
enum AuxTrim {
    DropGrow { at: usize, live: usize },
    Grow(ListTrim<usize>),
    Bufs(ListTrim<StrId>),
    Atoms(ListTrim<Atom>),
    Cells(ListTrim<u32>),
    Wtf(ListTrim<u32>),
    Shrink(u8),
}

impl AuxTrim {
    fn heap_bytes(&self) -> usize {
        let inner = match self {
            AuxTrim::DropGrow { .. } | AuxTrim::Shrink(_) => 0,
            AuxTrim::Grow(t) => crate::mem_stats::vec_bytes(&t.old),
            AuxTrim::Bufs(t) => crate::mem_stats::vec_bytes(&t.old),
            AuxTrim::Atoms(t) => crate::mem_stats::vec_bytes(&t.old),
            AuxTrim::Cells(t) => crate::mem_stats::vec_bytes(&t.old),
            AuxTrim::Wtf(t) => crate::mem_stats::vec_bytes(&t.old),
        };
        std::mem::size_of::<AuxTrim>().saturating_add(inner)
    }
}

/// Temporarily paused string free-slot reuse while `Vm::making_builtins` installs lazy built-ins.
pub(crate) struct PausedStrFree(Option<Vec<StrId>>, Option<Box<AuxTrim>>);

/// Makes room in a full arena (cells, strings) for more slots. A large one moves to a new allocation of twice the
/// size rather than growing in place: macOS does not reuse a large block that `realloc` grew once it is freed, so a
/// process running one large program after another would keep every arena it ever grew.
#[cold]
#[inline(never)]
pub(crate) fn grow_arena<T>(v: &mut Vec<T>) {
    let n = v.len();
    if n < ARENA_MOVE_FROM {
        // A small one grows in place by a quarter: doubled, a short program's would be half unused.
        return v.reserve_exact((n / 4).max(64));
    }
    let mut bigger = Vec::with_capacity(n * 2);
    bigger.append(v);
    *v = bigger;
}

pub(crate) fn first_limit() -> usize {
    if stress() { 0 } else { FIRST }
}

/// The run's objects. The first write to an object while marking traces it first: every `heap[id]` that may write
/// goes through `IndexMut`.
pub struct Heap {
    /// The objects, `HEAP_CHUNK` to a chunk, every chunk but the last full: object `i` is
    /// `chunks[i >> HEAP_CHUNK_BITS][i & HEAP_CHUNK_MASK]`. A chunk is allocated at its full size and never grows, except the first, which starts small for
    /// the many runs that make few objects. One vector for them all would grow with `realloc`, which leaves up to
    /// half of it unused, and macOS does not reuse a large block `realloc` grew once it is freed: a process running
    /// one large program after another kept every heap it ever grew.
    chunks: Vec<Vec<Obj>>,
    /// The fresh runtime's objects, which have the first ids: the image's own, read in place, until the run writes
    /// one, which copies them all (`own_base`). Most runs never do. Object `i` past them is at `i - base.len()` in
    /// the chunks. Empty in a heap made from scratch, as the image's is.
    base: Base,
    len: usize,
    pub(crate) marking: bool,
    /// The run has made a `WeakMap` or `WeakSet`: marking looks for the tables it reaches and the keys values wait for,
    /// and a run with none pays nothing for them.
    pub(crate) weak: bool,
    marks: Marks,
}

enum Base {
    Shared(&'static [Obj]),
    Boot(Arc<[Obj]>),
    Own(Vec<Obj>),
}

impl Base {
    #[inline(always)]
    fn get(&self) -> &[Obj] {
        match self {
            Base::Shared(objs) => objs,
            Base::Boot(objs) => objs,
            Base::Own(objs) => objs,
        }
    }
}

/// Packed 2-bit GC mark-colour vector (32 slots per `u64` word): `WHITE` (0), `GREY` (1),
/// `BLACK` (2), and `FREE` (3).
///
/// Invariant: `words.len() == len.div_ceil(SLOTS_PER_WORD)` and unused high bit-pairs in the final
/// word (`len..words.len() * SLOTS_PER_WORD`) are always `0` (`WHITE`).
#[derive(Clone, Default)]
struct ColorVec {
    words: Vec<u64>,
    len: usize,
}

impl ColorVec {
    const fn new() -> Self {
        Self {
            words: Vec::new(),
            len: 0,
        }
    }

    #[inline(always)]
    fn len(&self) -> usize {
        self.len
    }

    /// Backing capacity in 2-bit slots (`words.capacity() * 32`).
    #[cfg(test)]
    #[inline(always)]
    fn capacity(&self) -> usize {
        self.words.capacity().saturating_mul(SLOTS_PER_WORD)
    }

    /// Real Rust heap allocation in bytes (`words.capacity() * 8`).
    #[inline]
    fn heap_bytes(&self) -> usize {
        crate::mem_stats::vec_bytes(&self.words)
    }

    #[inline(always)]
    fn get(&self, i: usize) -> Option<u8> {
        if i >= self.len {
            return None;
        }
        Some(((self.words[i >> 5] >> ((i & 31) << 1)) & 3) as u8)
    }

    #[inline(always)]
    fn get_at(&self, i: usize) -> u8 {
        debug_assert!(i < self.len);
        ((self.words[i >> 5] >> ((i & 31) << 1)) & 3) as u8
    }

    #[inline(always)]
    fn set(&mut self, i: usize, c: u8) {
        debug_assert!(i < self.len);
        debug_assert!(c <= FREE);
        let shift = (i & 31) << 1;
        let w = &mut self.words[i >> 5];
        *w = (*w & !(3u64 << shift)) | ((c as u64) << shift);
    }

    /// If slot `i` is in bounds and currently `WHITE`, sets it to `new_color` in one word access
    /// and returns `true`.
    #[inline(always)]
    fn transition_white(&mut self, i: usize, new_color: u8) -> bool {
        debug_assert!(new_color <= FREE);
        if i >= self.len {
            return false;
        }
        let shift = (i & 31) << 1;
        let w = &mut self.words[i >> 5];
        if ((*w >> shift) & 3) != WHITE as u64 {
            return false;
        }
        *w |= (new_color as u64) << shift;
        true
    }

    #[inline(always)]
    fn push(&mut self, c: u8) {
        debug_assert!(c <= FREE);
        let i = self.len;
        let shift = (i & 31) << 1;
        if shift == 0 {
            self.words.push(c as u64);
        } else {
            self.words[i >> 5] |= (c as u64) << shift;
        }
        self.len = i + 1;
    }

    fn truncate(&mut self, new_len: usize) {
        if new_len >= self.len {
            return;
        }
        self.len = new_len;
        let words_len = new_len.div_ceil(SLOTS_PER_WORD);
        self.words.truncate(words_len);
        let rem = new_len & 31;
        if rem != 0 {
            let mask = (1u64 << (rem << 1)) - 1;
            self.words[words_len - 1] &= mask;
        }
    }

    fn resize(&mut self, new_len: usize, c: u8) {
        debug_assert!(c <= FREE);
        if new_len <= self.len {
            self.truncate(new_len);
            return;
        }
        let old_len = self.len;
        let new_words = new_len.div_ceil(SLOTS_PER_WORD);
        if c == WHITE {
            // Trailing padding bits in the existing last word are already `0` (`WHITE`).
            self.words.resize(new_words, 0);
            self.len = new_len;
            return;
        }
        let fill_word = match c {
            GREY => 0x5555_5555_5555_5555u64,
            BLACK => ALL_BLACK_WORD,
            FREE => ALL_FREE_WORD,
            _ => 0,
        };
        let old_rem = old_len & 31;
        if old_rem != 0 {
            let keep_mask = (1u64 << (old_rem << 1)) - 1;
            let last = self.words.len() - 1;
            self.words[last] = (self.words[last] & keep_mask) | (fill_word & !keep_mask);
        }
        self.words.resize(new_words, fill_word);
        let new_rem = new_len & 31;
        if new_rem != 0 {
            let mask = (1u64 << (new_rem << 1)) - 1;
            self.words[new_words - 1] &= mask;
        }
        self.len = new_len;
    }

    /// Marks slots `0..n` (clamped to `self.len`) `BLACK` a `u64` word (32 slots) at a time.
    fn mark_prefix_black(&mut self, n: usize) {
        let n = n.min(self.len);
        let full_words = n >> 5;
        self.words[..full_words].fill(ALL_BLACK_WORD);
        let rem = n & 31;
        if rem != 0 {
            let mask = (1u64 << (rem << 1)) - 1;
            let w = &mut self.words[full_words];
            *w = (*w & !mask) | (ALL_BLACK_WORD & mask);
        }
    }

    /// Resets slots `0..n` (clamped to `self.len`) to `WHITE` a `u64` word (32 slots) at a time.
    fn clear_prefix_white(&mut self, n: usize) {
        let n = n.min(self.len);
        let full_words = n >> 5;
        self.words[..full_words].fill(0);
        let rem = n & 31;
        if rem != 0 {
            let mask = (1u64 << (rem << 1)) - 1;
            self.words[full_words] &= !mask;
        }
    }

    /// If `at` is 32-slot word-aligned, `at + 32 <= end`, and all 32 slots in that word are
    /// uniform `BLACK` (`0xAAAA_AAAA_AAAA_AAAA`) or `FREE` (`u64::MAX`), resets all-`BLACK` to
    /// `WHITE` (`0`) in one `u64` store (leaving all-`FREE` untouched) and returns `true`.
    #[inline(always)]
    fn try_sweep_uniform_word(&mut self, at: usize, end: usize) -> bool {
        if (at & 31) == 0
            && end.saturating_sub(at) >= SLOTS_PER_WORD
            && self.len.saturating_sub(at) >= SLOTS_PER_WORD
        {
            let w = &mut self.words[at >> 5];
            if *w == ALL_BLACK_WORD {
                *w = 0;
                return true;
            }
            if *w == ALL_FREE_WORD {
                return true;
            }
        }
        false
    }

    /// Like [`Self::try_sweep_uniform_word`], but skips only all-`FREE` (`u64::MAX`) 32-slot words,
    /// leaving `BLACK` slots for per-slot inspection when retired short-string arenas must evacuate
    /// surviving strings.
    #[inline(always)]
    fn try_skip_free_word(&self, at: usize, end: usize) -> bool {
        (at & 31) == 0
            && end.saturating_sub(at) >= SLOTS_PER_WORD
            && self.len.saturating_sub(at) >= SLOTS_PER_WORD
            && self.words[at >> 5] == ALL_FREE_WORD
    }

    #[inline]
    fn should_shrink(&self, slot_floor: usize) -> bool {
        should_shrink_vec(&self.words, slot_floor.div_ceil(SLOTS_PER_WORD))
    }

    #[inline]
    fn shrink_direct(&mut self, slot_floor: usize) {
        shrink_vec_direct(&mut self.words, slot_floor.div_ceil(SLOTS_PER_WORD));
    }

    #[inline]
    fn try_shrink(
        &mut self,
        slot_floor: usize,
        work: &mut usize,
        budget: usize,
        shrunk: &mut bool,
    ) -> bool {
        try_shrink_vec(
            &mut self.words,
            slot_floor.div_ceil(SLOTS_PER_WORD),
            work,
            budget,
            shrunk,
        )
    }
}

#[derive(Default)]
struct Marks {
    color: ColorVec,
    grey: Vec<Id>,
    /// A long object traced in part: its id and the first slot of its bulk (`reach::bulk`) not
    /// traced yet (`resume_from == 0` when none; `to` is always `>= STRESS_CHUNK > 0`).
    resume_id: Id,
    resume_from: u32,
    /// Strings, cells and atoms the barrier reached, which the next step marks: their colours are not the heap's.
    pending: Vec<Ref>,
}

/// A cycle's weak tables and the values waiting for their keys, made when marking reaches the first table.
#[derive(Default)]
pub(crate) struct Weak {
    /// The live `WeakMap`s and `WeakSet`s, in the order marking reached them: marking scans the maps' entries, and
    /// `SweepWeak` sweeps them all.
    tables: Vec<Id>,
    /// Where the scan of `tables` is, and later the weak sweep: the index of a table, and the logical position of its
    /// next entry.
    at: (usize, u64),
    /// Per object, the first of the `WeakMap` values waiting for it, a white key, to be marked (`parked`, from 1; 0
    /// for none). Empty until a value waits.
    waiting: Vec<u32>,
    /// A value waiting for its key, and the next value waiting for the same key (from 1; 0 for none).
    parked: Vec<(Value, u32)>,
    /// Lists of values whose key was traced, which marking marks a value at a time.
    released: Vec<u32>,
}

impl Weak {
    #[inline(never)]
    fn release(&mut self, id: Id) {
        if let Some(first) = self.waiting.get_mut(id as usize)
            && *first != 0
        {
            self.released.push(std::mem::take(first));
        }
    }

    /// Whether every value released is marked and every table scanned.
    fn done(&self) -> bool {
        self.released.is_empty() && self.at.0 >= self.tables.len()
    }
}

impl Heap {
    pub fn with_capacity(n: usize) -> Heap {
        Heap {
            chunks: vec![Vec::with_capacity(n.min(HEAP_CHUNK))],
            base: Base::Own(Vec::new()),
            len: 0,
            marking: false,
            weak: false,
            marks: Marks::default(),
        }
    }

    /// A run's heap over the image's, whose objects it reads in place, with room for a small program's own.
    pub(crate) fn clone_base(&'static self) -> Heap {
        let mut heap = Heap::with_capacity(34);
        // Eager built-ins installed by `Vm::setup` fit in chunk 0; `BootImage` uses `flatten_for_boot` across all chunks.
        assert_eq!(
            self.chunks.len(),
            1,
            "eager builtins image heap must fit in a single chunk"
        );
        let objs = &self.chunks[0][..];
        heap.base = Base::Shared(objs);
        heap.len = objs.len();
        heap
    }

    /// Normalizes the scratch built-ins image heap so `Image` needs no `ShapeTable` and
    /// `Obj::clone_base` shares `&'static DictProps`.
    pub(crate) fn freeze_for_image(&mut self, shapes: &crate::shape::ShapeTable) {
        for chunk in &mut self.chunks {
            for o in chunk.iter_mut() {
                o.props.freeze_for_image(shapes);
            }
        }
    }

    /// Flattens a boot VM's heap into a frozen `Arc<[Obj]>` for CoW sharing in `BootImage`.
    pub(crate) fn flatten_for_boot(
        &self,
        shapes: &crate::shape::ShapeTable,
    ) -> Result<Arc<[Obj]>, &'static str> {
        let mut out = Vec::with_capacity(self.len);
        for o in self.iter() {
            out.push(o.freeze_boot(shapes)?);
        }
        Ok(Arc::from(out))
    }

    /// Creates a fresh run's heap sharing a cached `BootImage`'s frozen base objects copy-on-write.
    pub(crate) fn from_boot(objs: &Arc<[Obj]>, weak: bool) -> Heap {
        let mut heap = Heap::with_capacity(34);
        heap.len = objs.len();
        heap.base = Base::Boot(objs.clone());
        heap.weak = weak;
        heap
    }

    /// Materializes shared base objects into `Base::Own` on the first write to one.
    #[cold]
    #[inline(never)]
    fn own_base(&mut self) -> &mut Vec<Obj> {
        match &self.base {
            Base::Own(_) => {}
            Base::Shared(objs) => {
                self.base = Base::Own(objs.iter().map(Obj::clone_base).collect());
            }
            Base::Boot(objs) => {
                // `BootImage::heap_objs` was validated and frozen by `flatten_for_boot`, so each
                // object clones cleanly while keeping `Props::Boot(Arc<BootProps>)` shared.
                self.base = Base::Own(
                    objs.iter()
                        .map(|o| {
                            o.clone_boot()
                                .expect("BootImage::heap_objs only holds boot-cloneable objects")
                        })
                        .collect(),
                );
            }
        }
        match &mut self.base {
            Base::Own(objs) => objs,
            Base::Shared(_) | Base::Boot(_) => unreachable!("made its own above"),
        }
    }

    /// The bytes of storage object `i` (`Kind::Storage`), past the barrier: bytes hold no references, so writing them
    /// changes nothing marking must see.
    #[inline(always)]
    pub(crate) fn bytes_of(&mut self, i: Id) -> Option<&mut Vec<u8>> {
        if i as usize >= self.len {
            return None;
        }
        match &mut self.slot_mut(i as usize).kind {
            Kind::Storage(data) => Some(data),
            _ => None,
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// The objects in id order.
    pub fn iter(&self) -> impl Iterator<Item = &Obj> {
        self.base.get().iter().chain(self.chunks.iter().flatten())
    }

    /// Bytes reserved across owned heap chunk slabs and an owned `Base::Own` slab.
    pub(crate) fn chunk_slab_bytes(&self) -> usize {
        let mut bytes = crate::mem_stats::vec_bytes(&self.chunks);
        for chunk in &self.chunks {
            bytes = bytes.saturating_add(crate::mem_stats::vec_bytes(chunk));
        }
        if let Base::Own(base) = &self.base {
            bytes = bytes.saturating_add(crate::mem_stats::vec_bytes(base));
        }
        bytes
    }

    /// Number of objects in the base prefix (`Base::Shared`, `Base::Boot`, or `Base::Own`).
    #[inline(always)]
    pub(crate) fn base_len(&self) -> usize {
        self.base.get().len()
    }

    /// Whether the base prefix is still immutable and shared (`Base::Shared` or `Base::Boot`).
    #[inline(always)]
    pub(crate) fn is_base_shared(&self) -> bool {
        matches!(self.base, Base::Shared(_) | Base::Boot(_))
    }

    /// Shared `BootImage` base slice when this heap has not yet materialized `Base::Own`.
    pub(crate) fn boot_base(&self) -> Option<&Arc<[Obj]>> {
        match &self.base {
            Base::Boot(objs) => Some(objs),
            Base::Shared(_) | Base::Own(_) => None,
        }
    }

    /// Objects owned by this VM's heap (excluding shared `Base::Shared` and `Base::Boot`).
    pub(crate) fn owned_objs(&self) -> impl Iterator<Item = &Obj> {
        let base = match &self.base {
            Base::Shared(_) | Base::Boot(_) => &[][..],
            Base::Own(v) => v.as_slice(),
        };
        base.iter().chain(self.chunks.iter().flatten())
    }

    /// Resets `Obj::visit` stamps without materializing immutable `Base::Shared` / `Base::Boot`
    /// slabs (whose frozen objects always keep `visit == 0`).
    pub(crate) fn clear_visits(&mut self) {
        if let Base::Own(base) = &mut self.base {
            for o in base {
                o.visit = 0;
            }
        }
        for o in self.chunks.iter_mut().flatten() {
            o.visit = 0;
        }
    }

    /// Bytes reserved by the heap's GC mark vectors (`color`, `grey`, `pending`).
    pub(crate) fn marks_bytes(&self) -> usize {
        self.marks
            .color
            .heap_bytes()
            .saturating_add(crate::mem_stats::vec_bytes(&self.marks.grey))
            .saturating_add(crate::mem_stats::vec_bytes(&self.marks.pending))
    }

    #[inline(always)]
    fn slot(&self, i: usize) -> &Obj {
        let base = self.base.get();
        match base.get(i) {
            Some(o) => o,
            None => {
                let i = i - base.len();
                &self.chunks[i >> HEAP_CHUNK_BITS][i & HEAP_CHUNK_MASK]
            }
        }
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    fn slot_mut(&mut self, i: usize) -> &mut Obj {
        let base = self.base.get().len();
        if i < base {
            return &mut self.own_base()[i];
        }
        let i = i - base;
        &mut self.chunks[i >> HEAP_CHUNK_BITS][i & HEAP_CHUNK_MASK]
    }

    #[inline(always)]
    pub fn push(&mut self, o: Obj) {
        match self.chunks.last_mut() {
            Some(last) if last.len() < last.capacity() => last.push(o),
            _ => self.push_slow(o),
        }
        self.len += 1;
    }

    /// `push` with the last chunk at its capacity: the first chunk doubles until it is whole, then each new chunk
    /// is allocated whole.
    #[cold]
    #[inline(never)]
    fn push_slow(&mut self, o: Obj) {
        match self.chunks.last_mut() {
            Some(last) if last.capacity() < HEAP_CHUNK => {
                let more = last.capacity().clamp(16, HEAP_CHUNK - last.capacity());
                last.reserve_exact(more);
                last.push(o);
            }
            _ => {
                let mut chunk = Vec::with_capacity(HEAP_CHUNK);
                chunk.push(o);
                self.chunks.push(chunk);
            }
        }
    }

    /// Fills freed slot `i`, past the barrier: a reused slot is black or white already. The sweep left an empty
    /// object there, which owns no memory, so it is forgotten rather than dropped: that keeps drop code out of every
    /// `alloc`.
    #[inline(always)]
    pub(crate) fn put(&mut self, i: usize, o: Obj) {
        std::mem::forget(std::mem::replace(self.slot_mut(i), o));
    }

    /// Number of backing chunks currently allocated by this heap (each full chunk past the first is 64 KiB on 64-bit).
    #[cfg(test)]
    pub(crate) fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Drops free slots from `to` (at least `base.len()`) to the end, a chunk at most: the last chunk whole if it
    /// starts at `to` or later, else its part from `to` on. Each slot there must be free, an empty object that owns no
    /// memory, so it is forgotten rather than dropped (as in `put`). Returns how many slots went.
    fn drop_free_tail(&mut self, to: usize) -> usize {
        let base = self.base.get().len();
        let to = to.max(base);
        let len = self.len;
        if to >= len {
            return 0;
        }
        let start = base + (self.chunks.len() - 1) * HEAP_CHUNK;
        if self.chunks.len() > 1 && start >= to {
            let chunk = self.chunks.pop().expect("more than one chunk");
            chunk.into_iter().for_each(std::mem::forget);
            self.len = start;
        } else {
            let chunk = self.chunks.last_mut().expect("chunk 0");
            chunk.drain(to - start..).for_each(std::mem::forget);
            self.len = to;
        }
        self.marks.color.truncate(self.len);
        len - self.len
    }

    /// Marks `id` as referenced by a data container without triggering the GC write barrier or cloning `base`.
    #[inline(never)]
    pub(crate) fn mark_contained_id(&mut self, id: Id) {
        let base_len = self.base.get().len();
        if (id as usize) >= base_len {
            let i = id as usize - base_len;
            if let Some(chunk) = self.chunks.get_mut(i >> HEAP_CHUNK_BITS)
                && let Some(obj) = chunk.get_mut(i & HEAP_CHUNK_MASK)
            {
                obj.contained = true;
            }
        }
    }

    #[inline(always)]
    pub(crate) fn mark_contained(&mut self, v: Value) {
        if let Value::Obj(id) = v {
            self.mark_contained_id(id);
        }
        #[cfg(feature = "labels")]
        if let Value::Lbl(id) = v {
            self.mark_contained_labeled(id);
        }
    }

    /// A labeled value stored: it and the object it holds, if it holds one, are contained (a derived value's too: what
    /// made it is no data of the program's).
    #[cfg(feature = "labels")]
    #[cold]
    #[inline(never)]
    pub(crate) fn mark_contained_labeled(&mut self, id: Id) {
        self.mark_contained_id(id);
        let inner = match &self[id as usize].kind {
            Kind::Labeled { value, .. } => *value,
            Kind::LabeledFrom(f) => f.value,
            _ => return,
        };
        if let Value::Obj(inner) = inner {
            self.mark_contained_id(inner);
        }
    }

    #[inline(always)]
    pub(crate) fn mark_contained_slot(&mut self, s: Slot) {
        if let Some(id) = s.obj() {
            self.mark_contained_id(id);
        }
        #[cfg(feature = "labels")]
        if s.is_lbl() {
            self.mark_contained_labeled(s.payload());
        }
    }

    #[inline(never)]
    pub(crate) fn mark_contained_slice(&mut self, vals: &[Value]) {
        let base_len = self.base.get().len();
        for v in vals {
            #[cfg(feature = "labels")]
            if let Value::Lbl(id) = *v {
                self.mark_contained_labeled(id);
                continue;
            }
            if let Value::Obj(id) = *v
                && (id as usize) >= base_len
            {
                let i = id as usize - base_len;
                if let Some(chunk) = self.chunks.get_mut(i >> HEAP_CHUNK_BITS)
                    && let Some(obj) = chunk.get_mut(i & HEAP_CHUNK_MASK)
                {
                    obj.contained = true;
                }
            }
        }
    }

    #[inline(never)]
    pub(crate) fn mark_contained_slots(&mut self, slots: &[Slot]) {
        let base_len = self.base.get().len();
        for &s in slots {
            #[cfg(feature = "labels")]
            if s.is_lbl() {
                self.mark_contained_labeled(s.payload());
                continue;
            }
            if let Some(id) = s.obj()
                && (id as usize) >= base_len
            {
                let i = id as usize - base_len;
                if let Some(chunk) = self.chunks.get_mut(i >> HEAP_CHUNK_BITS)
                    && let Some(obj) = chunk.get_mut(i & HEAP_CHUNK_MASK)
                {
                    obj.contained = true;
                }
            }
        }
    }

    /// Marks every object of the run as contained, for a restored state: nothing says which of them it holds.
    pub(crate) fn mark_all_contained(&mut self) {
        for o in self.chunks.iter_mut().flatten() {
            o.contained = true;
        }
    }

    #[inline(always)]
    pub(crate) fn is_contained(&self, id: Id) -> bool {
        let base_len = self.base.get().len();
        if (id as usize) < base_len {
            return true;
        }
        let i = id as usize - base_len;
        self.chunks[i >> HEAP_CHUNK_BITS][i & HEAP_CHUNK_MASK].contained
    }

    /// Traces object `i` as it is, before a write, unless it is black already.
    #[cold]
    #[inline(never)]
    fn barrier(&mut self, i: usize) {
        let m = &mut self.marks;
        let Some(c) = m.color.get(i) else {
            return;
        };
        if !matches!(c, WHITE | GREY) {
            return;
        }
        // In a run with weak tables, marking sees the object again: it may be a table, or a key values wait for.
        if self.weak && c == WHITE {
            m.grey.push(i as Id);
        }
        m.color.set(i, BLACK);
        // Objects are greyed here; strings, cells and atoms wait for the next step.
        let o = {
            let base = self.base.get();
            match base.get(i) {
                Some(o) => o,
                None => {
                    let i = i - base.len();
                    &self.chunks[i >> HEAP_CHUNK_BITS][i & HEAP_CHUNK_MASK]
                }
            }
        };
        crate::reach::barrier_children(o, &mut |r| match r {
            Ref::Obj(id) => {
                if m.color.transition_white(id as usize, GREY) {
                    m.grey.push(id);
                }
            }
            _ => m.pending.push(r),
        });
    }

    /// Deletes the entries of the live `WeakMap`s and `WeakSet`s whose keys marking did not reach, `CHUNK` slots
    /// at a time from where the last step stopped, until the work reaches `budget`. Returns whether all are swept.
    ///
    /// Marking is over, so no table changes colour, and what the program adds meanwhile has a black key: an entry
    /// inserted behind the sweep is kept, and deletes and compaction keep the logical position it resumes from.
    fn sweep_weak(&mut self, weak: &mut Weak, budget: usize) -> bool {
        let chunk = if stress() { STRESS_CHUNK } else { CHUNK };
        let color = std::mem::take(&mut self.marks.color);
        let (mut at, mut pos) = weak.at;
        let mut work = 0;
        while let Some(&id) = weak.tables.get(at)
            && work < budget
        {
            let i = id as usize;
            // A still-shared base weak table has never been mutated since boot, so every key in it
            // is a permanent base object (always BLACK); skip `slot_mut` to avoid `own_base()`.
            if i < self.base_len() && self.is_base_shared() {
                work += 1;
                (at, pos) = (at + 1, 0);
                continue;
            }
            let n = match &mut self.slot_mut(i).kind {
                Kind::WeakMap(m) if color.get(i) == Some(BLACK) => {
                    let live = m.live;
                    let n = m.sweep_weak(&mut pos, chunk.min(budget - work), |k| {
                        color.get(k as usize) == Some(BLACK)
                    });
                    // A delete is a lookup in the table's index, far from the slot.
                    work += (live - m.live) * WEAK_DELETE;
                    if n == 0 {
                        work += m.compact_within(chunk);
                    }
                    n
                }
                Kind::WeakSet(s) if color.get(i) == Some(BLACK) => {
                    let live = s.live;
                    let n = s.sweep_weak(&mut pos, chunk.min(budget - work), |k| {
                        color.get(k as usize) == Some(BLACK)
                    });
                    // A delete is a lookup in the table's index, far from the slot.
                    work += (live - s.live) * WEAK_DELETE;
                    if n == 0 {
                        work += s.compact_within(chunk);
                    }
                    n
                }
                _ => 0,
            };
            work += n.max(1);
            if n == 0 {
                (at, pos) = (at + 1, 0);
            }
        }
        self.marks.color = color;
        weak.at = (at, pos);
        at >= weak.tables.len()
    }
}

impl Index<usize> for Heap {
    type Output = Obj;

    #[cfg_attr(not(debug_assertions), inline(always))]
    fn index(&self, i: usize) -> &Obj {
        self.slot(i)
    }
}

impl IndexMut<usize> for Heap {
    #[cfg_attr(not(debug_assertions), inline(always))]
    fn index_mut(&mut self, i: usize) -> &mut Obj {
        if self.marking {
            self.barrier(i);
        }
        self.slot_mut(i)
    }
}

/// The collector's state for objects and cells; strings keep theirs in `Strings::gc`.
pub struct Gc {
    phase: Phase,
    /// Shrink floor policy for the active cycle (fits in padding alongside `phase`/`requested`/`owns_suspend`).
    shrink_mode: GcShrinkMode,
    /// An allocation at this length takes the cold path.
    pub(crate) obj_limit: usize,
    pub(crate) cell_limit: usize,
    /// The run's caps ([`Limits::max_objects`](crate::Limits::max_objects), [`Limits::max_strings`](crate::Limits::max_strings),
    /// [`Limits::max_array_length`](crate::Limits::max_array_length)), resolved from its limits: plain fields, so the
    /// checks on allocation cost what comparing with a constant did.
    pub(crate) max_objects: u32,
    pub(crate) max_strings: u32,
    pub(crate) max_array_len: u32,
    free: Vec<Id>,
    cell_free: Vec<u32>,
    cell_color: ColorVec,
    /// Slots in use at which the next cycle starts.
    trigger: usize,
    /// Slots in use when marking ended, less what the sweep freed since: the live data the next threshold is set from.
    /// What the program allocates during the sweep is left out, so this cycle's floating garbage does not raise it.
    live: usize,
    /// Allocations not yet paid for with collector work.
    debt: usize,
    /// A step is due at the next safe point.
    requested: bool,
    /// The collector set `suspend_wanted` to reach a safe point; nobody else wants the run to stop.
    owns_suspend: bool,
    /// Set when program/host code runs while a cycle is active (cleared at `gc_start` when idle),
    /// so `gc_trim_idle` knows when Yuasa floating garbage may have survived the cycle.
    floating: bool,
    obj_sweep: (usize, usize),
    cell_sweep: (usize, usize),
    /// The cycle's last stage after a spike, while it runs (`Vm::gc_trim`).
    trim: Option<Box<Trim>>,
    /// The weak tables the cycle reached, from the first.
    weak: Option<Box<Weak>>,
    /// The freed slots allocations reuse while `Vm::making_builtins` records them.
    made: Option<Vec<Id>>,
    /// Number of completed GC cycles (incremented each time a sweep returns to `Phase::Idle`).
    cycles: u64,
    /// Boxed cold caches (per-cycle shape-mark bitset + append-only bytecode root cache) so `Heap`
    /// and `Gc` keep `Vm::stack` within arm64's short paired-load offset (`layout::stack_is_near`).
    cache: Option<Box<GcCache>>,
}

/// Cold per-VM GC caches released completely (`Gc::cache = None`) on `Full` trim.
#[derive(Default)]
struct GcCache {
    /// Per-cycle bitset of visited `ShapeId`s (`bit = shape.0 - 1`, `len <= 64` words for
    /// `MAX_SHAPES = 4096`; `Gc::table_bytes()` accounts actual backing capacity), deduplicating
    /// per-shape property-key atom marking.
    shape_seen: Vec<u64>,
    /// Cached `(protos.len(), consts.len(), templates.len())` watermark for incremental bytecode
    /// root indexing (`code_root_strs` / `code_root_objs`).
    code_cache_lens: (usize, usize, usize),
    /// Deduplicated non-base `StrId`s referenced by loaded bytecode (`protos`, `consts`,
    /// `templates`), built incrementally as bytecode tables append and cleared on `Full` trim.
    code_root_strs: Vec<StrId>,
    /// Deduplicated heap object `Id`s (e.g. BigInt constants) referenced by loaded bytecode.
    code_root_objs: Vec<Id>,
}

/// The cycle's last stage when the sweep left the heap much larger than the run needs (`Vm::gc_sparse`): it frees
/// the empty run of slots at the heap's end, a few chunks a step, and rebuilds the free list lowest slot last, so
/// allocations reuse the lowest slots first and the slots at the end empty out for a later cycle. Ids never move.
/// The program allocates meanwhile, and every free slot is in exactly one of three places: the sweep's list
/// (`old[front..back]`, which it takes from the front, the lowest first as the sweep freed them), the rebuilt list
/// (`Gc::free`) or the run at the end (`lo..hi`).
struct Trim {
    old: Vec<Id>,
    front: usize,
    back: usize,
    /// Slots `lo..hi` are free and on neither list; `hi` is the heap's end, unless the program pushed past it, which
    /// it does only once the run is empty.
    lo: usize,
    hi: usize,
    /// The run may still grow down: its lowest slot isn't known yet.
    scanning: bool,
    /// Started after `AuxTrim` completed (following a late `shrink_mode` upgrade); skip re-entering `gc_aux_trim`.
    post_aux: bool,
    /// Free slots, wherever they are.
    free: usize,
}

impl Trim {
    /// A free slot for an allocation: from the sweep's list, then the rebuilt one, then the bottom of the run, which
    /// then stops growing. `old`'s entries below the run that are still free are the ones nobody took.
    fn take(&mut self, free: &mut Vec<Id>, color: &ColorVec) -> Option<Id> {
        while self.front < self.back {
            let id = self.old[self.front];
            self.front += 1;
            if (id as usize) < self.lo && color.get(id as usize) == Some(FREE) {
                self.free -= 1;
                return Some(id);
            }
        }
        let id = match free.pop() {
            Some(id) => id,
            None if self.lo < self.hi => {
                self.scanning = false;
                self.lo += 1;
                (self.lo - 1) as Id
            }
            None => return None,
        };
        self.free -= 1;
        Some(id)
    }
}

impl Gc {
    /// Bytes reserved by GC free lists, cell colours, and active trim/weak scratch tables.
    pub(crate) fn table_bytes(&self) -> usize {
        let mut bytes = crate::mem_stats::vec_bytes(&self.free)
            .saturating_add(crate::mem_stats::vec_bytes(&self.cell_free))
            .saturating_add(self.cell_color.heap_bytes());
        if let Some(t) = self.trim.as_deref() {
            bytes = bytes
                .saturating_add(std::mem::size_of::<Trim>())
                .saturating_add(crate::mem_stats::vec_bytes(&t.old));
        }
        if let Some(w) = self.weak.as_deref() {
            bytes = bytes
                .saturating_add(std::mem::size_of::<Weak>())
                .saturating_add(crate::mem_stats::vec_bytes(&w.tables))
                .saturating_add(crate::mem_stats::vec_bytes(&w.waiting))
                .saturating_add(crate::mem_stats::vec_bytes(&w.parked))
                .saturating_add(crate::mem_stats::vec_bytes(&w.released));
        }
        if let Some(m) = &self.made {
            bytes = bytes.saturating_add(crate::mem_stats::vec_bytes(m));
        }
        if let Some(c) = self.cache.as_deref() {
            bytes = bytes
                .saturating_add(std::mem::size_of::<GcCache>())
                .saturating_add(crate::mem_stats::vec_bytes(&c.shape_seen))
                .saturating_add(crate::mem_stats::vec_bytes(&c.code_root_strs))
                .saturating_add(crate::mem_stats::vec_bytes(&c.code_root_objs));
        }
        bytes
    }

    /// Takes the run's caps from `limits` (the defaults where it sets none).
    pub(crate) fn apply_caps(&mut self, limits: &crate::Limits) {
        // Validated limits are within LIMIT_CEILING; a restored snapshot's are held to it here.
        let cap = |set: Option<usize>, default: usize| {
            set.unwrap_or(default).min(crate::LIMIT_CEILING) as u32
        };
        self.max_objects = cap(limits.max_objects, crate::vm::DEFAULT_MAX_OBJECTS);
        self.max_strings = cap(limits.max_strings, crate::vm::DEFAULT_MAX_STRINGS);
        self.max_array_len = cap(
            limits.max_array_length,
            crate::ops::DEFAULT_MAX_ARRAY_LENGTH,
        );
        // An allocation at the cap takes the cold path, which checks it.
        self.obj_limit = self.obj_limit.min(self.max_objects as usize);
    }

    pub fn new() -> Gc {
        Gc {
            phase: Phase::Idle,
            shrink_mode: GcShrinkMode::Compute,
            obj_limit: first_limit(),
            cell_limit: first_limit(),
            max_objects: crate::vm::DEFAULT_MAX_OBJECTS as u32,
            max_strings: crate::vm::DEFAULT_MAX_STRINGS as u32,
            max_array_len: crate::ops::DEFAULT_MAX_ARRAY_LENGTH as u32,
            free: Vec::new(),
            cell_free: Vec::new(),
            cell_color: ColorVec::new(),
            trigger: first_limit(),
            live: 0,
            debt: 0,
            requested: false,
            owns_suspend: false,
            floating: false,
            obj_sweep: (0, 0),
            cell_sweep: (0, 0),
            trim: None,
            weak: None,
            made: None,
            cycles: 0,
            cache: None,
        }
    }

    /// Free object slots, wherever they are.
    pub(crate) fn free_len(&self) -> usize {
        self.trim.as_ref().map_or(self.free.len(), |t| t.free)
    }

    /// Records the freed slots allocations reuse from now on, until `made` returns them; the record in progress, if
    /// any, waits meanwhile.
    pub(crate) fn record_made(&mut self) -> Option<Vec<Id>> {
        self.made.replace(Vec::new())
    }

    pub(crate) fn made(&mut self, outer: Option<Vec<Id>>) -> Vec<Id> {
        std::mem::replace(&mut self.made, outer).unwrap_or_default()
    }

    /// Someone other than the collector asks the run to stop.
    pub(crate) fn disown_suspend(&mut self) {
        self.owns_suspend = false;
    }

    pub(crate) fn owns_suspend(&self) -> bool {
        self.owns_suspend
    }
}

/// The collector's state for strings, made on the first write to it, which comes once a run passes its first
/// threshold: a short run allocates none. Until then it reads as an idle collector's.
#[derive(Clone, Default)]
pub struct LazyStrGc(Option<Box<StrGc>>);

impl LazyStrGc {
    /// Whether the boxed collector state has already been allocated for this `Strings`.
    #[inline(always)]
    pub(crate) fn is_init(&self) -> bool {
        self.0.is_some()
    }

    #[inline(always)]
    pub(crate) fn get_mut(&mut self) -> Option<&mut StrGc> {
        self.0.as_deref_mut()
    }

    /// Bytes reserved by boxed `StrGc` mark/free/trim vectors, or `0` when uninitialized.
    pub(crate) fn table_bytes(&self) -> usize {
        let Some(g) = self.0.as_deref() else {
            return 0;
        };
        let mut bytes = std::mem::size_of::<StrGc>()
            .saturating_add(crate::mem_stats::vec_bytes(&g.free))
            .saturating_add(g.color.heap_bytes())
            .saturating_add(crate::mem_stats::vec_bytes(&g.atom_free))
            .saturating_add(crate::mem_stats::vec_bytes(&g.grow_live))
            .saturating_add(crate::mem_stats::vec_bytes(&g.retired))
            .saturating_add(crate::mem_stats::vec_bytes(&g.grow_free))
            .saturating_add(crate::mem_stats::vec_bytes(&g.wtf_free));
        if let Some(at) = g.aux_trim.as_deref() {
            bytes = bytes.saturating_add(at.heap_bytes());
        }
        bytes
    }
}

static IDLE: StrGc = StrGc::new();

impl Deref for LazyStrGc {
    type Target = StrGc;

    fn deref(&self) -> &StrGc {
        self.0.as_deref().unwrap_or(&IDLE)
    }
}

impl DerefMut for LazyStrGc {
    fn deref_mut(&mut self) -> &mut StrGc {
        self.0.get_or_insert_with(|| Box::new(StrGc::new()))
    }
}

/// The collector's state for strings, kept in `Strings` so its allocation paths can reach it.
#[derive(Clone)]
pub struct StrGc {
    phase: Phase,
    pub(crate) free: Vec<StrId>,
    color: ColorVec,
    /// Allocations not yet paid for; the VM reads it, as strings cannot ask for a safe point themselves.
    debt: usize,
    /// Freed string slots reused since the last `heap_charge` (incremented only while `Strings::metered`).
    reused: usize,
    /// The VM should look at the debt or the threshold.
    pub(crate) wanted: bool,
    sweep: (usize, usize),
    /// Freed atoms, whose ids the interner reuses.
    pub(crate) atom_free: Vec<Atom>,
    /// The atoms the sweep looks at: those made after the fresh runtime and before marking ended.
    atom_sweep: (usize, usize),
    /// Per shared buffer as of the cycle's start: whether a live string points into it.
    grow_live: Vec<bool>,
    /// Retired short-string buffers: their surviving strings are copied out at the sweep.
    retired: Vec<bool>,
    /// Whether any entry in `retired` is `true` for the active cycle (gates 32-slot `ALL_BLACK_WORD`
    /// string sweep fast path).
    has_retired: bool,
    pub(crate) grow_free: Vec<usize>,
    /// Freed indices in `Strings::wtf`, whose entries hold an empty `Box<[u16]>`.
    pub(crate) wtf_free: Vec<u32>,
    /// Shrink mode active when the current `AuxTrim` pass started (detects late mid-`AuxTrim` upgrades).
    aux_trim_mode: GcShrinkMode,
    /// Active post-sweep arena trim state machine (`Vm::gc_aux_trim`).
    aux_trim: Option<Box<AuxTrim>>,
}

impl StrGc {
    const fn new() -> StrGc {
        StrGc {
            phase: Phase::Idle,
            free: Vec::new(),
            color: ColorVec::new(),
            debt: 0,
            reused: 0,
            wanted: false,
            sweep: (0, 0),
            atom_free: Vec::new(),
            atom_sweep: (0, 0),
            grow_live: Vec::new(),
            retired: Vec::new(),
            has_retired: false,
            grow_free: Vec::new(),
            wtf_free: Vec::new(),
            aux_trim_mode: GcShrinkMode::Compute,
            aux_trim: None,
        }
    }
}

impl Strings {
    /// Drains freed string slots reused since the last `heap_charge` without initializing `LazyStrGc`.
    #[inline]
    pub(crate) fn take_reused(&mut self) -> usize {
        self.gc
            .get_mut()
            .map_or(0, |gc| std::mem::take(&mut gc.reused))
    }

    /// Free string slots across `StrGc::free` and any active `AuxTrim::Bufs`.
    #[inline(always)]
    pub(crate) fn bufs_free_len(&self) -> usize {
        match self.gc.aux_trim.as_deref() {
            Some(AuxTrim::Bufs(t)) => t.free,
            _ => self.gc.free.len(),
        }
    }

    /// Free atom slots across `StrGc::atom_free` and any active `AuxTrim::Atoms`.
    #[cfg(feature = "gc-stats")]
    #[inline(always)]
    pub(crate) fn atom_free_len(&self) -> usize {
        match self.gc.aux_trim.as_deref() {
            Some(AuxTrim::Atoms(t)) => t.free,
            _ => self.gc.atom_free.len(),
        }
    }

    #[inline(always)]
    pub(crate) fn has_free_grow(&self) -> bool {
        !self.gc.grow_free.is_empty()
            || matches!(self.gc.aux_trim.as_deref(), Some(AuxTrim::Grow(_)))
    }

    #[inline(always)]
    pub(crate) fn has_free_wtf(&self) -> bool {
        !self.gc.wtf_free.is_empty() || matches!(self.gc.aux_trim.as_deref(), Some(AuxTrim::Wtf(_)))
    }

    /// Temporarily pauses freed string reuse so `Vm::making_builtins` appends built-in strings at the end.
    pub(crate) fn pause_free(&mut self) -> PausedStrFree {
        let Some(gc) = self.gc.get_mut() else {
            return PausedStrFree(None, None);
        };
        let free = (!gc.free.is_empty()).then(|| std::mem::take(&mut gc.free));
        let trim = matches!(gc.aux_trim.as_deref(), Some(AuxTrim::Bufs(_)))
            .then(|| gc.aux_trim.take())
            .flatten();
        PausedStrFree(free, trim)
    }

    pub(crate) fn resume_free(&mut self, PausedStrFree(free, trim): PausedStrFree) {
        if let Some(free) = free {
            debug_assert!(self.gc.free.is_empty());
            self.gc.free = free;
        }
        if let Some(trim) = trim {
            debug_assert!(self.gc.aux_trim.is_none());
            self.gc.aux_trim = Some(trim);
        }
    }

    /// `new_grow` at the index of a dropped buffer, which the current cycle must keep.
    #[cold]
    #[inline(never)]
    pub(crate) fn reuse_grow(&mut self, s: String) -> usize {
        let arena = self.arena as usize;
        let grow = &self.grow;
        let gc = &mut *self.gc;
        let popped = match gc.aux_trim.as_deref_mut() {
            Some(AuxTrim::Grow(t)) => {
                let grow_live = &gc.grow_live;
                t.take(&mut gc.grow_free, |g| {
                    grow_live.get(g) == Some(&false) && g != arena && grow[g].capacity() == 0
                })
            }
            _ => gc.grow_free.pop(),
        };
        let Some(g) = popped else {
            self.grow.push(s);
            return self.grow.len() - 1;
        };
        if let Some(l) = gc.grow_live.get_mut(g) {
            *l = true;
        }
        if let Some(r) = gc.retired.get_mut(g) {
            *r = false;
        }
        self.grow[g] = s;
        g
    }

    /// `alloc_units` at the index of a cleared `wtf` slot.
    #[cold]
    #[inline(never)]
    pub(crate) fn reuse_wtf(&mut self, units: Box<[u16]>) -> u32 {
        let wtf = &self.wtf;
        let gc = &mut *self.gc;
        let popped = match gc.aux_trim.as_deref_mut() {
            Some(AuxTrim::Wtf(t)) => t.take(&mut gc.wtf_free, |i| wtf[i].is_empty()),
            _ => gc.wtf_free.pop(),
        };
        let Some(w) = popped else {
            let w = self.wtf.len() as u32;
            self.wtf.push(units);
            return w;
        };
        self.wtf[w as usize] = units;
        w
    }

    /// Clears an overwritten builder's `wtf` slot without eagerly initializing `LazyStrGc` on short runs.
    /// Once `StrGc` is already initialized or `wtf` reaches `GROW_SHRINK_FLOOR`, queues the slot for reuse.
    #[cold]
    #[inline(never)]
    pub(crate) fn release_wtf_builder(&mut self, w: usize) {
        self.wtf[w] = Box::default();
        if self.gc.is_init() || self.wtf.len() >= GROW_SHRINK_FLOOR {
            let gc = &mut *self.gc;
            if let Some(AuxTrim::Wtf(t)) = gc.aux_trim.as_deref_mut() {
                // Live builder slots never lie inside the already-scanned free tail `lo..hi`.
                debug_assert!(w < t.lo || w >= t.hi);
                // Stop downward tail scanning before queueing `w` so `advance()` cannot also
                // absorb `w` into `lo..hi` and truncate it while `w` remains in `wtf_free`.
                t.scanning = false;
                t.free += 1;
            }
            gc.wtf_free.push(w as u32);
        }
    }

    /// `push` past the limit: counts the debt, and gives a freed slot for a string whose text is in shared buffer
    /// `grow`, coloured for the cycle in progress, or `None` to push it at the end.
    #[cold]
    #[inline(never)]
    pub(crate) fn push_slow(&mut self, grow: u32) -> Option<StrId> {
        let base_bufs = self.base_bufs as usize;
        let gc = &mut *self.gc;
        gc.debt += 1;
        gc.wanted = true;
        if gc.phase != Phase::Idle
            && let Some(l) = gc.grow_live.get_mut(grow as usize)
        {
            *l = true;
        }
        let id = match gc.aux_trim.as_deref_mut() {
            Some(AuxTrim::Bufs(t)) => {
                let color = &gc.color;
                t.take(&mut gc.free, |i| {
                    i.checked_sub(base_bufs).and_then(|d| color.get(d)) == Some(FREE)
                })
            }
            _ => gc.free.pop(),
        }?;
        if self.metered {
            gc.reused = gc.reused.saturating_add(1);
        }
        let color = reused_color(gc.phase, id as usize, gc.sweep.0, BLACK);
        gc.color.set(id as usize - base_bufs, color);
        Some(id)
    }

    /// Frees string `i`, or keeps it for the next cycle, copying it out of a retired buffer. Returns the work done.
    fn sweep_str(&mut self, i: usize) -> usize {
        let d = i - self.base_bufs as usize;
        match self.gc.color.get_at(d) {
            WHITE => {
                self.gc.color.set(d, FREE);
                // Text in a shared buffer frees nothing.
                let work = if self.bufs[d].grow_index().is_none() {
                    FREE_WORK
                } else {
                    1
                };
                self.release(d);
                self.gc.free.push(i as StrId);
                1 + work
            }
            BLACK => {
                self.gc.color.set(d, WHITE);
                if let Some(g) = self.bufs[d].grow_index()
                    && self.gc.retired.get(g) == Some(&true)
                {
                    self.own_text(i, d);
                    return 1 + FREE_WORK;
                }
                1
            }
            _ => 1,
        }
    }

    /// Starts a cycle: colours for what was made since the last one, and retires the active short-string buffer once
    /// it reaches `ARENA_RETIRE` (or whenever it has backing capacity on explicit `GcShrinkMode::Full` cycles so
    /// surviving short strings are evacuated and dead arena bytes are never pinned across turns).
    /// The fresh runtime's strings, below `base`, are never swept, so their buffers stay.
    fn start_cycle(&mut self, base: usize, retire_any_arena: bool) {
        let base_bufs = self.base_bufs as usize;
        let gc = &mut self.gc;
        gc.phase = Phase::Mark;
        self.gc_limit = 0;
        gc.color.resize(self.bufs.len(), WHITE);
        gc.grow_live.clear();
        gc.grow_live.resize(self.grow.len(), false);
        gc.retired.resize(self.grow.len(), false);
        let mut has_retired = gc.retired.iter().any(|&r| r);
        let snap_delta = base.saturating_sub(base_bufs).min(self.bufs.len());
        for b in &self.bufs[..snap_delta] {
            if let Some(g) = b.grow_index()
                && let Some(l) = self.gc.grow_live.get_mut(g)
            {
                *l = true;
            }
        }
        let g = self.arena;
        if g != NO_GROW {
            let idx = g as usize;
            if self.grow[idx].len() >= ARENA_RETIRE
                || (retire_any_arena && self.grow[idx].capacity() > 0)
            {
                self.arena = NO_GROW;
                if self.gc.grow_live[idx] {
                    // Permanently pinned by a pre-snapshot string: release trailing slack without
                    // detaching into an un-reclaimable retired copy loop.
                    self.grow[idx].shrink_to_fit();
                } else {
                    self.gc.retired[idx] = true;
                    has_retired = true;
                }
            }
        }
        self.gc.has_retired = has_retired;
    }

    /// Frees atom `a` if its string was not reached, before the string itself is swept. Returns the work done.
    fn sweep_atom(&mut self, a: usize) -> usize {
        let da = a - self.base_atoms as usize;
        let s = self.atom_str[da] as usize;
        let Some(ds) = s.checked_sub(self.base_bufs as usize) else {
            return 1;
        };
        if self.gc.color.get(ds) != Some(WHITE) {
            return 1;
        }
        self.remove_map_atom(a as Atom, s as StrId);
        self.atom_str[da] = NO_ATOM;
        self.atom_index[da] = u32::MAX;
        self.gc.atom_free.push(a as Atom);
        1 + FREE_WORK
    }

    /// `insert_atom` past the limit: at a freed atom's id if there is one, and surviving the cycle in progress.
    #[cold]
    #[inline(never)]
    pub(crate) fn insert_atom_slow(&mut self, id: StrId) -> Atom {
        let text = self.get(id);
        let hash = crate::strings::hash_str(text);
        let index = crate::value::index_of_key(text).unwrap_or(u32::MAX);
        let base_atoms = self.base_atoms as usize;
        let popped = {
            let atom_str = &self.atom_str;
            let gc = &mut *self.gc;
            match gc.aux_trim.as_deref_mut() {
                Some(AuxTrim::Atoms(t)) => t.take(&mut gc.atom_free, |i| {
                    i >= base_atoms && atom_str[i - base_atoms] == NO_ATOM
                }),
                _ => gc.atom_free.pop(),
            }
        };
        let a = match popped {
            Some(a) => {
                let da = a as usize - base_atoms;
                self.atom_str[da] = id;
                self.atom_index[da] = index;
                a
            }
            None => {
                self.atom_str.push(id);
                self.atom_index.push(index);
                (base_atoms + self.atom_str.len() - 1) as Atom
            }
        };
        self.insert_map_atom(a, hash);
        self.shade_atom(a)
    }

    /// A saved run's freed atom, restored as a free id.
    pub(crate) fn free_atom_slot(&mut self) {
        let a = self.atoms_len() as Atom;
        self.atom_str.push(NO_ATOM);
        self.atom_index.push(u32::MAX);
        self.gc.atom_free.push(a);
        self.gc_limit = 0;
    }

    /// The interner's barrier: an atom it gives out while a cycle runs survives the cycle, as the string of a new one
    /// does. While sweeping, it needs it only while the atom slot is still in the atoms' sweep range (which runs
    /// first) or the string slot is still in the strings' sweep range; a slot the sweep already passed, or past the
    /// sweep's end, must keep the colour the sweep or allocation gave it instead of turning `BLACK` behind the cursor.
    #[cold]
    #[inline(never)]
    pub(crate) fn shade_atom(&mut self, a: Atom) -> Atom {
        if a < self.base_atoms {
            return a;
        }
        let id = self.atom_str(a) as usize;
        let Some(d) = id.checked_sub(self.base_bufs as usize) else {
            return a;
        };
        let gc = &mut *self.gc;
        let unswept = match gc.phase {
            Phase::Idle => false,
            Phase::Mark => true,
            Phase::Sweep => {
                let a = a as usize;
                (a >= gc.atom_sweep.0 && a < gc.atom_sweep.1)
                    || (id >= gc.sweep.0 && id < gc.sweep.1)
            }
        };
        if !unswept || !gc.color.transition_white(d, BLACK) {
            return a;
        }
        if let Some(g) = self.bufs[d].grow_index()
            && gc.retired.get(g) != Some(&true)
            && let Some(l) = gc.grow_live.get_mut(g)
        {
            *l = true;
        }
        a
    }

    /// Marks string `id` black during marking (idempotent), keeping its non-retired shared buffer live.
    pub(crate) fn mark_str(&mut self, id: StrId) {
        let Some(d) = (id as usize).checked_sub(self.base_bufs as usize) else {
            return;
        };
        let gc = &mut *self.gc;
        if !gc.color.transition_white(d, BLACK) {
            return;
        }
        if let Some(g) = self.bufs[d].grow_index()
            && gc.retired.get(g) != Some(&true)
            && let Some(l) = gc.grow_live.get_mut(g)
        {
            *l = true;
        }
    }

    /// Fast path when `grow_live.len() <= GROW_SHRINK_FLOOR` and no arena meets its shrink floor:
    /// drops unreferenced shared buffers inline without allocating `Box<AuxTrim>`.
    fn drop_dead_grow_inline(&mut self) {
        for g in 0..self.gc.grow_live.len() {
            if self.gc.grow_live[g] || g == self.arena as usize || self.grow[g].capacity() == 0 {
                continue;
            }
            self.grow[g] = String::new();
            self.gc.retired[g] = false;
            self.gc.grow_free.push(g);
        }
    }

    /// Gives string `i` (delta slot `d`) text of its own, out of its shared buffer.
    fn own_text(&mut self, i: usize, d: usize) {
        let text: Box<str> = self.get(i as StrId).into();
        let flags = self.bufs[d].flags();
        self.bufs[d] = StrBuf::from_owned(text, flags);
    }

    /// Drops a freed delta string's text.
    fn release(&mut self, d: usize) {
        if let Some(w) = self.bufs[d].wtf_index() {
            self.wtf[w] = Box::default();
            self.gc.wtf_free.push(w as u32);
        }
        self.bufs[d] = StrBuf::empty();
    }
}

/// The colour of a reused slot: what the cycle in progress makes survives it. While sweeping, a slot the sweep
/// already passed stays white for the next cycle.
fn reused_color(phase: Phase, id: usize, swept_to: usize, marked: u8) -> u8 {
    match phase {
        Phase::Idle => WHITE,
        Phase::Mark => marked,
        Phase::Sweep if id < swept_to => WHITE,
        Phase::Sweep => BLACK,
    }
}

/// Traces from roots and grey objects, with the colours taken out of the VM so the VM can be read meanwhile.
struct Marker<'v> {
    vm: &'v Vm,
    marks: Marks,
    shape_seen: Vec<u64>,
    cells: ColorVec,
    strs: ColorVec,
    grow_live: Vec<bool>,
    weak: Option<Box<Weak>>,
    work: usize,
    /// Immutable shared base prefix (`0..shared_base`) already marked `BLACK` by `mark_prefix_black`
    /// at `gc_start()`, or `0` when the base is owned (`!heap.is_base_shared()`).
    shared_base: u32,
}

impl Marker<'_> {
    fn mark(&mut self, r: Ref) {
        self.work += 1;
        match r {
            Ref::Obj(id) => {
                if id < self.shared_base {
                    return;
                }
                let m = &mut self.marks;
                if m.color.transition_white(id as usize, GREY) {
                    m.grey.push(id);
                }
            }
            Ref::Str(s) => self.mark_str(s),
            // An atom lives as long as its string; the fresh runtime's are never swept.
            Ref::Atom(a) => {
                if let Some(s) = self.vm.atoms.atom_str_get(a) {
                    self.mark_str(s);
                }
            }
            Ref::Shape(shape) => {
                if shape.is_empty() {
                    return;
                }
                let idx = shape.0 as usize - 1;
                let word = idx >> 6;
                let mask = 1u64 << (idx & 63);
                if let Some(w) = self.shape_seen.get_mut(word) {
                    if (*w & mask) != 0 {
                        return;
                    }
                    *w |= mask;
                } else {
                    self.shape_seen.resize(word + 1, 0);
                    self.shape_seen[word] = mask;
                }
                let vm = self.vm;
                let slots = vm.shapes.slots(shape);
                self.work += slots.len();
                for &(a, _) in slots {
                    if let Some(s) = vm.atoms.atom_str_get(a) {
                        self.mark_str(s);
                    }
                }
            }
            Ref::Cell(c) => {
                if self.cells.transition_white(c as usize, BLACK) {
                    match self.vm.cells[c as usize].get() {
                        Value::Big(id) if !crate::builtins::bigint::on_heap(id) => {}
                        Value::Obj(id) | Value::Big(id) => self.mark(Ref::Obj(id)),
                        #[cfg(feature = "labels")]
                        Value::Lbl(id) => self.mark(Ref::Obj(id)),
                        Value::Str(s) => self.mark_str(s),
                        _ => {}
                    }
                }
            }
        }
    }

    fn mark_str(&mut self, s: StrId) {
        let Some(d) = (s as usize).checked_sub(self.vm.atoms.base_bufs as usize) else {
            return;
        };
        // A retired buffer's strings are copied out at the sweep, so they do not keep it.
        if self.strs.transition_white(d, BLACK)
            && let Some(g) = self.vm.atoms.bufs[d].grow_index()
            && self.vm.atoms.gc.retired.get(g) != Some(&true)
            && let Some(l) = self.grow_live.get_mut(g)
        {
            *l = true;
        }
    }

    /// Marks what the barrier reached, then, until the work reaches `budget` or nothing is left: traces grey objects,
    /// marks the values released by their keys and scans the live `WeakMap`s' entries (`ephemerons`). Returns whether
    /// nothing is left.
    fn propagate(&mut self, budget: usize) -> bool {
        for r in std::mem::take(&mut self.marks.pending) {
            self.mark(r);
        }
        if self.vm.heap.weak {
            self.trace::<true>(budget)
        } else {
            self.trace::<false>(budget)
        }
    }

    /// `propagate`'s loop, made twice: with `WEAK`, for a run that has made weak tables, and without, for one that has
    /// made none, which traces as it did before weak tables were (`reach::bulk_of`).
    fn trace<const WEAK: bool>(&mut self, budget: usize) -> bool {
        let vm = self.vm;
        while self.work < budget {
            let next = if self.marks.resume_from != 0 {
                let from = std::mem::take(&mut self.marks.resume_from) as usize;
                Some((self.marks.resume_id, from))
            } else {
                self.marks.grey.pop().map(|id| (id, 0))
            };
            let Some((id, from)) = next else {
                if self.ephemerons(budget) {
                    continue;
                }
                return true;
            };
            // Black already when the barrier traced it, which in a run with weak tables queued it for this.
            if self.marks.color.get_at(id as usize) != GREY {
                if WEAK && from == 0 {
                    self.traced(id, &vm.heap[id as usize]);
                }
                continue;
            }
            let o = &vm.heap[id as usize];
            if from == 0 {
                self.work += 1;
                if WEAK {
                    self.traced(id, o);
                }
                crate::reach::head(o, &mut |r| self.mark(r));
            }
            let len = crate::reach::bulk_len_of::<WEAK>(o, &vm.shapes);
            let to = from + if stress() { STRESS_CHUNK } else { CHUNK };
            self.work += to.min(len).saturating_sub(from);
            crate::reach::gc_bulk_of::<WEAK>(o, &vm.shapes, from, to, &mut |r| self.mark(r));
            if to < len {
                debug_assert!(to <= u32::MAX as usize);
                self.marks.resume_id = id;
                self.marks.resume_from = to as u32;
                continue;
            }
            self.marks.color.set(id as usize, BLACK);
        }
        let m = &self.marks;
        m.grey.is_empty()
            && m.resume_from == 0
            && m.pending.is_empty()
            && self.weak.as_deref().is_none_or(Weak::done)
    }

    /// Object `id` was traced, in a run with weak tables: the values waiting for it are released to be marked, and if
    /// it is a table, marking scans it and `SweepWeak` sweeps it.
    #[inline(always)]
    fn traced(&mut self, id: Id, o: &Obj) {
        if let Some(w) = self.weak.as_deref_mut()
            && !w.waiting.is_empty()
        {
            w.release(id);
        }
        if matches!(o.kind, Kind::WeakMap(_) | Kind::WeakSet(_)) {
            self.reached_weak(id);
        }
    }

    #[cold]
    #[inline(never)]
    fn reached_weak(&mut self, id: Id) {
        self.weak.get_or_insert_default().tables.push(id);
    }

    fn mark_val(&mut self, v: Value) {
        match v {
            Value::Big(id) if !crate::builtins::bigint::on_heap(id) => self.work += 1,
            Value::Obj(id) | Value::Big(id) => self.mark(Ref::Obj(id)),
            #[cfg(feature = "labels")]
            Value::Lbl(id) => self.mark(Ref::Obj(id)),
            Value::Str(s) => self.mark(Ref::Str(s)),
            _ => self.work += 1,
        }
    }

    /// With nothing grey: marks a value its key released, or else scans the next part of a live `WeakMap`. Returns
    /// whether there was either to do. Out of line, so the loop that traces objects stays as it is without weak tables.
    #[inline(never)]
    fn ephemerons(&mut self, budget: usize) -> bool {
        let Some(w) = self.weak.as_deref_mut() else {
            return false;
        };
        if let Some(n) = w.released.pop() {
            let (v, next) = w.parked[n as usize - 1];
            if next != 0 {
                w.released.push(next);
            }
            self.mark_val(v);
            return true;
        }
        if w.at.0 < w.tables.len() {
            self.scan_weak(budget);
            return true;
        }
        false
    }

    /// Scans up to `CHUNK` entries of the next live `WeakMap` (Hayes's ephemerons): an entry whose key is marked
    /// marks its value, and one whose key is white parks the value under the key (`Marks::waiting`), which releases it
    /// once it is traced. Marking an entry's value waits for its key, so a value only reachable through its own key
    /// is not kept, and every entry is looked at once: a chain of entries, each value the next one's key, takes time in
    /// proportion to its length in whatever order the entries are.
    ///
    /// The scan goes by logical position, which deletes and compaction keep, so the program may change the map
    /// between steps. An entry it adds or overwrites behind the scan holds a key and value the program had: marked
    /// or reachable in the snapshot, or new and black. One it deletes needs nothing: a value the program read from a
    /// `WeakMap` was shaded then (`Vm::gc_shade_value`).
    fn scan_weak(&mut self, budget: usize) {
        let vm = self.vm;
        let Some(w) = self.weak.as_deref() else {
            return;
        };
        let (at, mut pos) = w.at;
        let id = w.tables[at];
        let chunk = if stress() { STRESS_CHUNK } else { CHUNK };
        let n = match &vm.heap[id as usize].kind {
            Kind::WeakMap(m) => m.scan(&mut pos, chunk.min(budget - self.work), |k, v| {
                self.ephemeron(k, v)
            }),
            _ => 0,
        };
        self.work += n.max(1);
        if let Some(w) = self.weak.as_deref_mut() {
            w.at = if n == 0 { (at + 1, 0) } else { (at, pos) };
        }
    }

    fn ephemeron(&mut self, k: Value, v: Value) {
        let parks = match v {
            Value::Obj(_) | Value::Str(_) => true,
            #[cfg(feature = "labels")]
            Value::Lbl(_) => true,
            Value::Big(id) => crate::builtins::bigint::on_heap(id),
            _ => false,
        };
        if !parks {
            return;
        }
        let Value::Obj(key) = k else {
            self.mark_val(k);
            return self.mark_val(v);
        };
        let color = &self.marks.color;
        let (Some(WHITE), Some(w)) = (color.get(key as usize), self.weak.as_deref_mut()) else {
            return self.mark_val(v);
        };
        if w.waiting.is_empty() {
            // Zeroed, so the allocator hands out untouched pages: no step pays for the whole heap.
            w.waiting = vec![0; color.len()];
        }
        let Some(first) = w.waiting.get_mut(key as usize) else {
            return self.mark_val(v);
        };
        w.parked.push((v, *first));
        *first = w.parked.len() as u32;
    }

    fn roots(&mut self) {
        let vm = self.vm;
        if let Some(c) = vm.gc.cache.as_deref() {
            for &s in &c.code_root_strs {
                self.work += 1;
                self.mark_str(s);
            }
            for &id in &c.code_root_objs {
                self.mark(Ref::Obj(id));
            }
        }
        crate::reach::roots_non_code(vm, &mut |r| self.mark(r));
    }
}

impl Vm {
    /// Disables incremental GC while building a cached image (`builtins::image`, `BootImage::build`).
    /// Callers still set `atoms.gc_limit = usize::MAX` before constructing the VM because initial name interning runs first.
    pub(crate) fn disable_gc(&mut self) {
        self.gc.obj_limit = usize::MAX;
        self.gc.cell_limit = usize::MAX;
        self.gc.trigger = usize::MAX;
        self.atoms.gc_limit = usize::MAX;
    }

    /// `alloc` at its limit: a freed slot for the object, coloured for the cycle in progress, or `None` to push it
    /// at the end. The object stays with `alloc`: passing it to this out-of-line function made every allocation build
    /// it in memory first.
    #[cold]
    #[inline(never)]
    pub(crate) fn gc_alloc(&mut self) -> Option<Id> {
        self.gc.debt += 1;
        let phase = self.gc.phase;
        let id = match self.gc.trim.as_deref_mut() {
            None => self.gc.free.pop(),
            Some(t) => t.take(&mut self.gc.free, &self.heap.marks.color),
        };
        match id {
            Some(id) => {
                let color = reused_color(phase, id as usize, self.gc.obj_sweep.0, BLACK);
                self.heap.marks.color.set(id as usize, color);
                if let Some(made) = &mut self.gc.made {
                    made.push(id);
                }
                if let Some(m) = self.heap_meter.as_deref_mut() {
                    m.debt += crate::heap::OBJECT_BYTES;
                }
            }
            None => {
                if self.heap.len() >= self.gc.max_objects as usize {
                    self.object_limit();
                }
                // Past the sweep's end, so the sweep never sees it.
                match phase {
                    Phase::Mark => self.heap.marks.color.push(BLACK),
                    Phase::Sweep => self.heap.marks.color.push(WHITE),
                    Phase::Idle => {}
                }
            }
        }
        self.gc_poll();
        id
    }

    /// The BigInt interner's barrier, as `shade_atom` is the strings': a BigInt it gives out again while a cycle runs
    /// survives the cycle. It holds no references, so it is black at once.
    #[inline]
    pub(crate) fn gc_shade_big(&mut self, id: Id) {
        let i = id as usize;
        let unswept = match self.gc.phase {
            Phase::Idle => false,
            Phase::Mark => true,
            Phase::Sweep => i >= self.gc.obj_sweep.0 && i < self.gc.obj_sweep.1,
        };
        if unswept {
            self.heap.marks.color.transition_white(i, BLACK);
        }
    }

    /// Shades an atom stored into VM root tables during an active GC cycle.
    #[inline]
    pub(crate) fn gc_shade_atom(&mut self, a: Atom) {
        if self.gc.phase != Phase::Idle {
            self.atoms.shade_atom(a);
        }
    }

    /// A new closure cell at its limit, as `gc_alloc` does for objects.
    #[cold]
    #[inline(never)]
    pub(crate) fn gc_new_cell(&mut self) -> u64 {
        self.gc.debt += 1;
        let popped = match self
            .atoms
            .gc
            .get_mut()
            .and_then(|g| g.aux_trim.as_deref_mut())
        {
            Some(AuxTrim::Cells(t)) => {
                let color = &self.gc.cell_color;
                t.take(&mut self.gc.cell_free, |i| color.get(i) == Some(FREE))
            }
            _ => self.gc.cell_free.pop(),
        };
        let c = match popped {
            Some(c) => {
                self.cells[c as usize] = Slot::UNINIT;
                let color = reused_color(self.gc.phase, c as usize, self.gc.cell_sweep.0, BLACK);
                self.gc.cell_color.set(c as usize, color);
                c as u64
            }
            None => {
                self.cells.push(Slot::UNINIT);
                self.cells.len() as u64 - 1
            }
        };
        self.gc_poll();
        c
    }

    /// A new `WeakMap` or `WeakSet`: from now on marking looks for weak tables; one made while marking is black
    /// already, so marking scans it and `SweepWeak` sweeps it.
    #[cold]
    #[inline(never)]
    pub(crate) fn gc_new_weak(&mut self, id: Id) {
        self.heap.weak = true;
        if self.heap.marking {
            self.gc.weak.get_or_insert_default().tables.push(id);
        }
    }

    /// Shades a value (from a cell write or a `WeakMap` read) while marking so it survives the cycle.
    #[cold]
    #[inline(never)]
    pub(crate) fn gc_shade_value(&mut self, v: Value) {
        match v {
            Value::Big(id) if !crate::builtins::bigint::on_heap(id) => {}
            Value::Obj(id) | Value::Big(id) => {
                if self.heap.marks.color.transition_white(id as usize, GREY) {
                    self.heap.marks.grey.push(id);
                }
            }
            #[cfg(feature = "labels")]
            Value::Lbl(id) => self.gc_shade_value(Value::Obj(id)),
            Value::Str(s) => self.atoms.mark_str(s),
            _ => {}
        }
    }

    /// The barrier of cells: the value a write to cell `c` overwrites while marking survives the cycle.
    #[cold]
    #[inline(never)]
    pub(crate) fn gc_cell_write(&mut self, c: usize) {
        let Some(v) = self.cells.get(c) else {
            return;
        };
        self.gc_shade_value(v.get());
    }

    /// Decides whether a step is due, from the allocation paths and the fuel check; otherwise sets the room left
    /// before the next cycle as the arenas' limits.
    #[cold]
    #[inline(never)]
    pub(crate) fn gc_poll(&mut self) {
        self.atoms.gc.wanted = false;
        if self.gc.phase != Phase::Idle {
            if stress() || self.gc.debt + self.atoms.gc.debt >= STEP {
                self.gc_request();
            }
            return;
        }
        let used = self.gc_used();
        if used >= self.gc.trigger {
            self.gc.obj_limit = 0;
            self.gc.cell_limit = 0;
            self.atoms.gc_limit = 0;
            self.gc_request();
            return;
        }
        // Each arena may take a third of the room before the next look, so together they never overshoot it.
        let room = (self.gc.trigger - used) / 3;
        let limit = |len: usize, free: bool| if free { 0 } else { len + room };
        self.gc.obj_limit =
            limit(self.heap.len(), !self.gc.free.is_empty()).min(self.gc.max_objects as usize);
        self.gc.cell_limit = limit(self.cells.len(), !self.gc.cell_free.is_empty());
        let strings_free = !self.atoms.gc.free.is_empty() || !self.atoms.gc.atom_free.is_empty();
        self.atoms.gc_limit = limit(self.atoms.bufs.len(), strings_free);
    }

    fn gc_request(&mut self) {
        self.gc.requested = true;
        if !self.suspend_wanted {
            self.suspend_wanted = true;
            self.gc.owns_suspend = true;
        }
    }

    /// Free closure-cell slots across `Gc::cell_free` and any active `AuxTrim::Cells`.
    #[inline(always)]
    fn cell_free_len(&self) -> usize {
        match self.atoms.gc.aux_trim.as_deref() {
            Some(AuxTrim::Cells(t)) => t.free,
            _ => self.gc.cell_free.len(),
        }
    }

    #[cfg(feature = "gc-stats")]
    pub(crate) fn gc_free_counts(&self) -> (usize, usize) {
        (self.gc.free_len(), self.cell_free_len())
    }

    /// Slots in use: every object, cell and string not on a free list.
    pub(crate) fn gc_used(&self) -> usize {
        self.heap.len() - self.gc.free_len() + self.cells.len() - self.cell_free_len()
            + self.atoms.bufs_len()
            - self.atoms.bufs_free_len()
    }

    /// A step of the cycle's last stage after a spike (`Trim`), within `budget`; whether the stage is done. It looks
    /// for the run of free slots at the heap's end first, then rebuilds the free list from the sweep's, and frees
    /// the run's chunks as it goes, `TRIM_CHUNKS` at most a step.
    fn gc_trim(&mut self, work: &mut usize, budget: usize) -> bool {
        let base = self.heap.base.get().len();
        let mut floor = self.snapshot_base.heap.max(base);
        if self.gc.shrink_mode == GcShrinkMode::LiveExit {
            let live = self
                .heap
                .len()
                .saturating_sub(self.gc.free_len())
                .saturating_sub(base);
            // Retain `live` plus one full `HEAP_CHUNK` of reusable headroom (at least 2 chunks)
            // so trimming a burst leaves >= 1,024 free slots in place and subsequent interactive
            // turns do not immediately reallocate chunk 1.
            let retain_chunks = live.saturating_add(HEAP_CHUNK).div_ceil(HEAP_CHUNK).max(2);
            let retain_end = base.saturating_add(retain_chunks.saturating_mul(HEAP_CHUNK));
            floor = floor.max(retain_end.min(self.heap.len()));
        }
        let Gc {
            trim,
            free,
            shrink_mode,
            ..
        } = &mut self.gc;
        let t = trim.as_deref_mut().expect("a trim in progress");
        let color = &self.heap.marks.color;
        if t.hi != self.heap.len() {
            t.scanning = false;
        }
        while t.scanning && *work < budget {
            if t.lo > floor && color.get(t.lo - 1) == Some(FREE) {
                t.lo -= 1;
                *work += 1;
            } else {
                t.scanning = false;
            }
        }
        if !t.scanning {
            // Room for what this step can move at once, rather than growing the list a little at a time.
            free.reserve((budget.saturating_sub(*work) / (1 + MOVE_WORK)).min(t.back - t.front));
            while t.back > t.front && *work < budget {
                t.back -= 1;
                let id = t.old[t.back];
                if (id as usize) < t.lo && color.get(id as usize) == Some(FREE) {
                    free.push(id);
                    *work += MOVE_WORK;
                }
                *work += 1;
            }
            // What was moved goes back to the system as it goes, not all at once at the end.
            t.old.truncate(t.back);
            t.old.shrink_to(t.back);
        }
        let mut chunks = 0;
        while t.hi == self.heap.len() && chunks < TRIM_CHUNKS {
            // A chunk at a time, and the part of the last one left only once the run is whole.
            let whole = self.heap.chunks.len() > 1
                && self.heap.base.get().len() + (self.heap.chunks.len() - 1) * HEAP_CHUNK >= t.lo;
            if !whole && (t.scanning || t.back > t.front) {
                break;
            }
            let gone = self.heap.drop_free_tail(t.lo);
            if gone == 0 {
                break;
            }
            if let Some(m) = self.heap_meter.as_deref_mut() {
                m.on_heap_truncate(t.hi, self.heap.len());
            }
            t.hi = self.heap.len();
            t.free -= gone;
            chunks += 1;
        }
        if t.scanning || t.back > t.front || (t.hi == self.heap.len() && t.lo < t.hi) {
            return false;
        }
        *trim = None;
        let vec_floor = shrink_mode.aux_floor();
        // Shrink under the same 4× hysteresis toward `max(2 * len, vec_floor)` as `AuxTrim::Shrink`.
        self.heap.marks.color.shrink_direct(vec_floor);
        if should_shrink_vec(free, vec_floor) {
            free.shrink_to(shrink_vec_target(free.len(), vec_floor));
        }
        true
    }

    /// Whether `self.atoms` or `self.cells` needs budgeted `AuxTrim` work at the end of a sweep.
    fn needs_aux_trim(&self) -> bool {
        let base = self.snapshot_base;
        let arena_floor = self.gc.shrink_mode.aux_floor();
        let grow_floor = self.gc.shrink_mode.grow_floor();
        let a = &self.atoms;
        let gc = &*a.gc;
        let grow_len = a.grow.len();
        let live_grow = grow_len.saturating_sub(gc.grow_free.len());
        let grow_last_free = grow_len > 0
            && gc.grow_live.get(grow_len - 1) == Some(&false)
            && (grow_len - 1) != a.arena as usize
            && a.grow[grow_len - 1].capacity() == 0;
        let has_undropped_dead_grow = a.grow.capacity() > grow_floor
            && gc.grow_live.len() <= GROW_SHRINK_FLOOR
            && (0..gc.grow_live.len())
                .any(|g| !gc.grow_live[g] && g != a.arena as usize && a.grow[g].capacity() > 0);
        if gc.grow_live.len() > GROW_SHRINK_FLOOR
            || has_undropped_dead_grow
            || should_trim_tail(
                a.grow.capacity(),
                grow_len,
                live_grow,
                grow_floor,
                0,
                grow_last_free,
            )
            || should_shrink_vec(&a.grow, grow_floor)
            || should_shrink_vec(&gc.grow_live, grow_floor)
            || should_shrink_vec(&gc.retired, grow_floor)
            || should_shrink_vec(&gc.grow_free, grow_floor)
        {
            return true;
        }
        let base_bufs = a.base_bufs as usize;
        let delta_bufs = a.bufs.len();
        let live_bufs = delta_bufs.saturating_sub(gc.free.len());
        let bufs_floor = base.bufs.saturating_sub(base_bufs);
        if should_trim_tail(
            a.bufs.capacity(),
            delta_bufs,
            live_bufs,
            arena_floor,
            bufs_floor,
            delta_bufs > 0 && gc.color.get(delta_bufs - 1) == Some(FREE),
        ) || should_shrink_vec(&a.bufs, arena_floor)
            || gc.color.should_shrink(arena_floor)
            || should_shrink_vec(&gc.free, arena_floor)
        {
            return true;
        }
        let base_atoms = a.base_atoms as usize;
        let delta_atoms = a.atom_str.len();
        let live_atoms = delta_atoms.saturating_sub(gc.atom_free.len());
        let atoms_floor = base.atoms.saturating_sub(base_atoms);
        if should_trim_tail(
            a.atom_str.capacity(),
            delta_atoms,
            live_atoms,
            arena_floor,
            atoms_floor,
            delta_atoms > 0 && a.atom_str[delta_atoms - 1] == NO_ATOM,
        ) || should_shrink_vec(&a.atom_str, arena_floor)
            || should_shrink_vec(&a.atom_index, arena_floor)
            || should_shrink_vec(&gc.atom_free, arena_floor)
        {
            return true;
        }
        let (map_floor, map_min) = self.gc.shrink_mode.map_bounds(a.base.is_some());
        if should_shrink_map(&a.map, map_floor, map_min) {
            return true;
        }
        let wtf_len = a.wtf.len();
        let live_wtf = wtf_len.saturating_sub(gc.wtf_free.len());
        if should_trim_tail(
            a.wtf.capacity(),
            wtf_len,
            live_wtf,
            grow_floor,
            0,
            a.wtf.last().is_some_and(|u| u.is_empty()),
        ) || should_shrink_vec(&gc.wtf_free, grow_floor)
        {
            return true;
        }
        if let Some(v) = a.wtf.as_vec()
            && should_shrink_vec(v, grow_floor)
        {
            return true;
        }
        let cells_len = self.cells.len();
        let live_cells = cells_len.saturating_sub(self.gc.cell_free.len());
        should_trim_tail(
            self.cells.capacity(),
            cells_len,
            live_cells,
            arena_floor,
            base.cells,
            cells_len > 0 && self.gc.cell_color.get(cells_len - 1) == Some(FREE),
        ) || should_shrink_vec(&self.cells, arena_floor)
            || self.gc.cell_color.should_shrink(arena_floor)
            || should_shrink_vec(&self.gc.cell_free, arena_floor)
            || (self.gc.trim.is_none()
                && (self.heap.marks.color.should_shrink(arena_floor)
                    || should_shrink_vec(&self.gc.free, arena_floor)))
            || self.needs_vm_table_shrink(self.gc.shrink_mode)
    }

    #[inline]
    fn grey_floor(&self, mode: GcShrinkMode) -> usize {
        if self.heap.is_base_shared() {
            match mode {
                GcShrinkMode::Full => 0,
                GcShrinkMode::Compute | GcShrinkMode::Idle | GcShrinkMode::LiveExit => mode
                    .small_floor()
                    .max(self.snapshot_base.heap.saturating_sub(self.heap.base_len())),
            }
        } else {
            mode.aux_floor().max(self.snapshot_base.heap)
        }
    }

    fn needs_spare_frames_trim(&self, mode: GcShrinkMode) -> bool {
        match mode {
            GcShrinkMode::Full => !self.spare_frames.is_empty() || self.spare_frames.capacity() > 0,
            GcShrinkMode::Compute | GcShrinkMode::Idle | GcShrinkMode::LiveExit => {
                should_shrink_vec(&self.spare_frames, crate::vm::MAX_SPARE_FRAMES)
            }
        }
    }

    fn try_shrink_spare_frames(
        &mut self,
        mode: GcShrinkMode,
        work: &mut usize,
        budget: usize,
        shrunk: &mut bool,
    ) -> bool {
        match mode {
            GcShrinkMode::Full => {
                if self.spare_frames.is_empty() && self.spare_frames.capacity() == 0 {
                    return true;
                }
                let cost = self.spare_frames.len().max(1);
                if *shrunk || (*work > 0 && work.saturating_add(cost) >= budget) {
                    return false;
                }
                self.spare_frames.clear();
                self.spare_frames.shrink_to(0);
                *work = work.saturating_add(cost);
                *shrunk = true;
                true
            }
            GcShrinkMode::Compute | GcShrinkMode::Idle | GcShrinkMode::LiveExit => try_shrink_vec(
                &mut self.spare_frames,
                crate::vm::MAX_SPARE_FRAMES,
                work,
                budget,
                shrunk,
            ),
        }
    }

    fn needs_coroutine_trim(&self) -> bool {
        if self.free_coroutines.is_empty() {
            return false;
        }
        let tail = self.coroutines.len().saturating_sub(1) as u32;
        let cos = &self.coroutines;
        self.free_coroutines
            .iter()
            .any(|&c| c == tail || cos.get(c as usize).is_some_and(|co| co.saved.is_some()))
    }

    /// Releases cached `SavedFrame` buffers on free coroutines and truncates any trailing free
    /// coroutine slots without moving live coroutine indices.
    fn trim_free_coroutines(&mut self) -> usize {
        if self.free_coroutines.is_empty() {
            return 0;
        }
        let mut work = 0usize;
        for &c in &self.free_coroutines {
            if let Some(co) = self.coroutines.get_mut(c as usize)
                && co.saved.take().is_some()
            {
                work = work.saturating_add(1);
            }
        }
        let tail = self.coroutines.len().saturating_sub(1) as u32;
        if self.free_coroutines.contains(&tail) {
            self.free_coroutines.sort_unstable();
            self.free_coroutines.dedup();
            while let Some(&c) = self.free_coroutines.last()
                && c as usize + 1 == self.coroutines.len()
            {
                self.free_coroutines.pop();
                self.coroutines.pop();
                work = work.saturating_add(1);
            }
        }
        work
    }

    fn needs_arg_pool_trim(&self, mode: GcShrinkMode) -> bool {
        match mode {
            GcShrinkMode::Full => !self.arg_pool.is_empty() || self.arg_pool.capacity() > 0,
            GcShrinkMode::Compute => should_shrink_vec(&self.arg_pool, GROW_SHRINK_FLOOR),
            GcShrinkMode::Idle | GcShrinkMode::LiveExit => {
                let pool = &self.arg_pool;
                let outer_floor = mode.small_floor();
                let inner_floor = mode.arg_pool_inner_floor();
                should_shrink_vec(pool, outer_floor)
                    || pool.iter().any(|v| v.capacity() > inner_floor)
            }
        }
    }

    fn try_shrink_arg_pool(
        &mut self,
        mode: GcShrinkMode,
        work: &mut usize,
        budget: usize,
        shrunk: &mut bool,
    ) -> bool {
        match mode {
            GcShrinkMode::Full => {
                if self.arg_pool.is_empty() && self.arg_pool.capacity() == 0 {
                    return true;
                }
                let cost = self.arg_pool.len().max(1);
                if *shrunk || (*work > 0 && work.saturating_add(cost) >= budget) {
                    return false;
                }
                self.arg_pool.clear();
                self.arg_pool.shrink_to(0);
                *work = work.saturating_add(cost);
                *shrunk = true;
                true
            }
            GcShrinkMode::Compute => {
                try_shrink_vec(&mut self.arg_pool, GROW_SHRINK_FLOOR, work, budget, shrunk)
            }
            GcShrinkMode::Idle | GcShrinkMode::LiveExit => {
                let outer_floor = mode.small_floor();
                let inner_floor = mode.arg_pool_inner_floor();
                for v in &mut self.arg_pool {
                    if v.capacity() > inner_floor {
                        if *shrunk || (*work > 0 && *work >= budget) {
                            return false;
                        }
                        v.shrink_to(inner_floor);
                        *work = work.saturating_add(1);
                        *shrunk = true;
                    }
                }
                try_shrink_vec(&mut self.arg_pool, outer_floor, work, budget, shrunk)
            }
        }
    }

    fn host_functions_floor(&self) -> usize {
        let mut floor = self.snapshot_base.functions;
        for r in &self.host.results {
            floor = floor.max(r.functions.end);
        }
        floor
    }

    fn needs_host_functions_trim(&self) -> bool {
        self.host.functions.len() > self.host_functions_floor()
            && matches!(
                self.host.functions.last().map(|e| &e.f),
                Some(crate::host::Callee::Reclaimed)
            )
    }

    fn trim_host_functions_tail(&mut self) -> usize {
        let floor = self.host_functions_floor();
        let before = self.host.functions.len();
        while self.host.functions.len() > floor
            && matches!(
                self.host.functions.last().map(|e| &e.f),
                Some(crate::host::Callee::Reclaimed)
            )
        {
            self.host.functions.pop();
        }
        let after = self.host.functions.len();
        if after < before
            && let Some(live) = self.live.as_deref_mut()
        {
            live.fn_free.retain(|&idx| idx < after);
        }
        before - after
    }

    fn needs_vm_table_shrink(&self, mode: GcShrinkMode) -> bool {
        let small_floor = mode.small_floor();
        let (oids_floor, oids_min) = mode.obj_ids_bounds();
        // Whole-table tail scans (coroutine sort/drop, host.functions/LiveRoots/LiveStore tail
        // truncation) run only in explicit `Full` mode so `Compute`, incremental `Idle`, and
        // `LiveExit` steps stay O(1)-checked and pause-bounded.
        let full = mode == GcShrinkMode::Full;
        if should_shrink_vec(&self.heap.marks.grey, self.grey_floor(mode))
            || should_shrink_vec(&self.heap.marks.pending, small_floor)
            || should_shrink_vec(&self.stack, mode.stack_floor())
            || should_shrink_vec(&self.frames, mode.frames_floor())
            || self.needs_spare_frames_trim(mode)
            || should_shrink_deque(&self.jobs, small_floor)
            || (full && self.needs_coroutine_trim())
            || should_shrink_vec(&self.coroutines, small_floor)
            || should_shrink_vec(&self.free_coroutines, small_floor)
            || self.needs_arg_pool_trim(mode)
            || should_shrink_vec(&self.concat_parts, small_floor)
            || (full && self.needs_host_functions_trim())
            || should_shrink_vec(&self.host.functions, small_floor)
        {
            return true;
        }
        if let Ok(oids) = self.object_ids.try_borrow()
            && let Some(oids) = oids.as_deref()
            && oids.needs_shrink(oids_floor, oids_min)
        {
            return true;
        }
        if let Some(live) = self.live.as_deref()
            && (live.needs_shrink(small_floor, full)
                || crate::live_session::needs_live_store_trim(live.live_id, small_floor, full))
        {
            return true;
        }
        false
    }

    fn trim_vm_tables_direct(&mut self, mode: GcShrinkMode) {
        let grey_floor = self.grey_floor(mode);
        let small_floor = mode.small_floor();
        let (oids_floor, oids_min) = mode.obj_ids_bounds();
        shrink_vec_direct(&mut self.heap.marks.grey, grey_floor);
        shrink_vec_direct(&mut self.heap.marks.pending, small_floor);
        shrink_vec_direct(&mut self.stack, mode.stack_floor());
        shrink_vec_direct(&mut self.frames, mode.frames_floor());
        if mode == GcShrinkMode::Full {
            self.spare_frames.clear();
            self.spare_frames.shrink_to(0);
            self.arg_pool.clear();
            self.arg_pool.shrink_to(0);
            self.regexp_cache = None;
            self.gc.cache = None;
        } else {
            let arg_inner_floor = mode.arg_pool_inner_floor();
            shrink_vec_direct(&mut self.spare_frames, crate::vm::MAX_SPARE_FRAMES);
            for v in &mut self.arg_pool {
                if v.capacity() > arg_inner_floor {
                    v.shrink_to(arg_inner_floor);
                }
            }
            shrink_vec_direct(&mut self.arg_pool, small_floor);
        }
        if should_shrink_deque(&self.jobs, small_floor) {
            let target = shrink_vec_target(self.jobs.len(), small_floor);
            self.jobs.shrink_to(target);
        }
        self.trim_free_coroutines();
        shrink_vec_direct(&mut self.coroutines, small_floor);
        shrink_vec_direct(&mut self.free_coroutines, small_floor);
        shrink_vec_direct(&mut self.concat_parts, small_floor);
        if let Some(oids) = self.object_ids.get_mut().as_deref_mut() {
            oids.shrink_direct(oids_floor, oids_min);
        }
        self.trim_host_functions_tail();
        shrink_vec_direct(&mut self.host.functions, small_floor);
        if let Some(live) = self.live.as_deref_mut() {
            live.trim_direct(small_floor);
            crate::live_session::trim_live_store_direct(live.live_id, small_floor);
        }
    }

    /// Selects the next active `AuxTrim` stage starting at `from` (`0=Bufs, 1=Atoms, 2=Cells, 3=Wtf`).
    fn next_aux_stage(&mut self, from: u8) -> AuxTrim {
        let base = self.snapshot_base;
        let arena_floor = self.gc.shrink_mode.aux_floor();
        let grow_floor = self.gc.shrink_mode.grow_floor();
        if from == 0 {
            let a = &mut self.atoms;
            let base_bufs = a.base_bufs as usize;
            let delta_len = a.bufs.len();
            let total_len = base_bufs + delta_len;
            let live = delta_len.saturating_sub(a.gc.free.len());
            if should_trim_tail(
                a.bufs.capacity(),
                delta_len,
                live,
                arena_floor,
                base.bufs.saturating_sub(base_bufs),
                delta_len > 0 && a.gc.color.get(delta_len - 1) == Some(FREE),
            ) {
                return AuxTrim::Bufs(ListTrim::start(&mut a.gc.free, total_len));
            }
        }
        if from <= 1 {
            let a = &mut self.atoms;
            let base_atoms = a.base_atoms as usize;
            let delta_len = a.atom_str.len();
            let total_len = base_atoms + delta_len;
            let live = delta_len.saturating_sub(a.gc.atom_free.len());
            if should_trim_tail(
                a.atom_str.capacity(),
                delta_len,
                live,
                arena_floor,
                base.atoms.saturating_sub(base_atoms),
                delta_len > 0 && a.atom_str[delta_len - 1] == NO_ATOM,
            ) {
                return AuxTrim::Atoms(ListTrim::start(&mut a.gc.atom_free, total_len));
            }
        }
        if from <= 2 {
            let len = self.cells.len();
            let live = len.saturating_sub(self.gc.cell_free.len());
            if should_trim_tail(
                self.cells.capacity(),
                len,
                live,
                arena_floor,
                base.cells,
                len > 0 && self.gc.cell_color.get(len - 1) == Some(FREE),
            ) {
                return AuxTrim::Cells(ListTrim::start(&mut self.gc.cell_free, len));
            }
        }
        if from <= 3 {
            let a = &mut self.atoms;
            let len = a.wtf.len();
            let live = len.saturating_sub(a.gc.wtf_free.len());
            if should_trim_tail(
                a.wtf.capacity(),
                len,
                live,
                grow_floor,
                0,
                a.wtf.last().is_some_and(|u| u.is_empty()),
            ) {
                return AuxTrim::Wtf(ListTrim::start(&mut a.gc.wtf_free, len));
            }
        }
        AuxTrim::Shrink(0)
    }

    /// Runs a bounded step of post-sweep cleanup for `Strings` and `Vm::cells` (`DropGrow -> Grow ->
    /// Bufs -> Atoms -> Cells -> Wtf -> Shrink`). On normal cycles below the 4× hysteresis floors,
    /// drops the `<= 64` dead `grow` buffers inline without allocating `Box<AuxTrim>`.
    fn gc_aux_trim(&mut self, work: &mut usize, budget: usize) -> bool {
        let mut state = match self.atoms.gc.aux_trim.take() {
            Some(s) => s,
            None => {
                if !self.needs_aux_trim() {
                    self.atoms.drop_dead_grow_inline();
                    return true;
                }
                self.atoms.gc.aux_trim_mode = self.gc.shrink_mode;
                let live = self
                    .atoms
                    .grow
                    .len()
                    .saturating_sub(self.atoms.gc.grow_live.len());
                Box::new(AuxTrim::DropGrow { at: 0, live })
            }
        };
        if *work >= budget {
            self.atoms.gc.aux_trim = Some(state);
            return false;
        }
        let base = self.snapshot_base;
        let mut shrunk = false;
        loop {
            match &mut *state {
                AuxTrim::DropGrow { at, live } => {
                    let a = &mut self.atoms;
                    let arena = a.arena as usize;
                    let gc = &mut *a.gc;
                    while *at < gc.grow_live.len() && *work < budget {
                        let g = *at;
                        *at += 1;
                        if gc.grow_live[g] || g == arena {
                            *live += 1;
                            *work += 1;
                        } else if a.grow[g].capacity() == 0 {
                            *work += 1;
                        } else {
                            a.grow[g] = String::new();
                            gc.retired[g] = false;
                            gc.grow_free.push(g);
                            *work += 1 + FREE_WORK;
                        }
                    }
                    if *at < gc.grow_live.len() {
                        break;
                    }
                    let live_grow = *live;
                    let len = a.grow.len();
                    let last_free = len > 0
                        && gc.grow_live.get(len - 1) == Some(&false)
                        && (len - 1) != arena
                        && a.grow[len - 1].capacity() == 0;
                    let grow_floor = self.gc.shrink_mode.grow_floor();
                    *state = if should_trim_tail(
                        a.grow.capacity(),
                        len,
                        live_grow,
                        grow_floor,
                        0,
                        last_free,
                    ) {
                        AuxTrim::Grow(ListTrim::start(&mut gc.grow_free, len))
                    } else {
                        self.next_aux_stage(0)
                    };
                }
                AuxTrim::Grow(t) => {
                    let a = &mut self.atoms;
                    let arena = a.arena as usize;
                    let grow = &a.grow;
                    let gc = &mut *a.gc;
                    let grow_live = &gc.grow_live;
                    // Require `grow_live.get(g) == Some(&false)` so newly allocated buffers and any
                    // live 0-capacity builder buffer are never truncated.
                    let done = t.advance(&mut gc.grow_free, 0, grow.len(), work, budget, |g| {
                        grow_live.get(g) == Some(&false) && g != arena && grow[g].capacity() == 0
                    });
                    if !done {
                        break;
                    }
                    if t.hi == a.grow.len() && t.lo < t.hi {
                        let n = (t.hi - t.lo).min(budget.saturating_sub(*work).max(1));
                        let to = t.hi - n;
                        a.grow.truncate(to);
                        gc.grow_live.truncate(to);
                        gc.retired.truncate(to);
                        t.hi = to;
                        t.free = t.free.saturating_sub(n);
                        *work += n;
                        if t.lo < t.hi {
                            break;
                        }
                    }
                    *state = self.next_aux_stage(0);
                }
                AuxTrim::Bufs(t) => {
                    let a = &mut self.atoms;
                    let base_bufs = a.base_bufs as usize;
                    let total_len = base_bufs + a.bufs.len();
                    let floor = base.bufs.max(base_bufs);
                    let gc = &mut *a.gc;
                    let color = &gc.color;
                    // Strings pushed during the cycle extend past `gc.color` (`get(..) == None`), keeping them.
                    let done = t.advance(&mut gc.free, floor, total_len, work, budget, |i| {
                        i.checked_sub(base_bufs).and_then(|d| color.get(d)) == Some(FREE)
                    });
                    if !done {
                        break;
                    }
                    if t.hi == base_bufs + a.bufs.len() && t.lo < t.hi {
                        let n = (t.hi - t.lo).min(budget.saturating_sub(*work).max(1));
                        let old_hi = t.hi;
                        let to = old_hi - n;
                        let delta_to = to - base_bufs;
                        a.bufs.truncate(delta_to);
                        gc.color.truncate(delta_to);
                        t.hi = to;
                        t.free -= n;
                        *work += n;
                        if let Some(m) = self.heap_meter.as_deref_mut() {
                            m.on_strings_truncate(old_hi, to);
                        }
                        if t.lo < t.hi {
                            break;
                        }
                    }
                    debug_assert_eq!(gc.free.len(), t.free);
                    *state = self.next_aux_stage(1);
                }
                AuxTrim::Atoms(t) => {
                    let a = &mut self.atoms;
                    let base_atoms = a.base_atoms as usize;
                    let atom_str = &a.atom_str;
                    let total_len = base_atoms + atom_str.len();
                    let floor = base.atoms.max(base_atoms);
                    let gc = &mut *a.gc;
                    let done = t.advance(&mut gc.atom_free, floor, total_len, work, budget, |i| {
                        i >= base_atoms && atom_str[i - base_atoms] == NO_ATOM
                    });
                    if !done {
                        break;
                    }
                    if t.hi == base_atoms + a.atom_str.len() && t.lo < t.hi {
                        let gone = t.hi - t.lo;
                        let delta_to = t.lo - base_atoms;
                        a.atom_str.truncate(delta_to);
                        a.atom_index.truncate(delta_to);
                        t.hi = t.lo;
                        t.free -= gone;
                    }
                    debug_assert_eq!(gc.atom_free.len(), t.free);
                    *state = self.next_aux_stage(2);
                }
                AuxTrim::Cells(t) => {
                    let color = &self.gc.cell_color;
                    // Cells pushed during the cycle extend past `cell_color` (`get(..) == None`), keeping them.
                    let done = t.advance(
                        &mut self.gc.cell_free,
                        base.cells,
                        self.cells.len(),
                        work,
                        budget,
                        |i| color.get(i) == Some(FREE),
                    );
                    if !done {
                        break;
                    }
                    if t.hi == self.cells.len() && t.lo < t.hi {
                        let gone = t.hi - t.lo;
                        self.cells.truncate(t.lo);
                        self.gc.cell_color.truncate(t.lo);
                        t.hi = t.lo;
                        t.free -= gone;
                    }
                    debug_assert_eq!(self.gc.cell_free.len(), t.free);
                    *state = self.next_aux_stage(3);
                }
                AuxTrim::Wtf(t) => {
                    let a = &mut self.atoms;
                    let wtf = &a.wtf;
                    let gc = &mut *a.gc;
                    // Every live carrier entry is non-empty (`alloc_units(&[])` returns ASCII without pushing).
                    let done = t.advance(&mut gc.wtf_free, 0, wtf.len(), work, budget, |i| {
                        wtf[i].is_empty()
                    });
                    if !done {
                        break;
                    }
                    if t.hi == a.wtf.len() && t.lo < t.hi {
                        let n = (t.hi - t.lo).min(budget.saturating_sub(*work).max(1));
                        let to = t.hi - n;
                        a.wtf.truncate(to);
                        t.hi = to;
                        t.free = t.free.saturating_sub(n);
                        *work += n;
                        if t.lo < t.hi {
                            break;
                        }
                    }
                    *state = AuxTrim::Shrink(0);
                }
                AuxTrim::Shrink(k) => {
                    let mode = self.gc.shrink_mode;
                    let full = mode == GcShrinkMode::Full;
                    let arena_floor = mode.aux_floor();
                    let grow_floor = mode.grow_floor();
                    let stack_floor = mode.stack_floor();
                    let frames_floor = mode.frames_floor();
                    let grey_floor = self.grey_floor(mode);
                    let small_floor = mode.small_floor();
                    let (oids_floor, oids_min) = mode.obj_ids_bounds();
                    while *k < AUX_SHRINK_COUNT {
                        let ok = match *k {
                            0 => try_shrink_vec(
                                &mut self.atoms.bufs,
                                arena_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            1 => self.atoms.gc.color.try_shrink(
                                arena_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            2 => try_shrink_vec(
                                &mut self.atoms.gc.free,
                                arena_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            3 => try_shrink_vec(
                                &mut self.atoms.atom_str,
                                arena_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            4 => try_shrink_vec(
                                &mut self.atoms.atom_index,
                                arena_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            5 => try_shrink_vec(
                                &mut self.atoms.gc.atom_free,
                                arena_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            6 => {
                                let (map_floor, map_min) =
                                    mode.map_bounds(self.atoms.base.is_some());
                                try_shrink_map(
                                    &mut self.atoms,
                                    map_floor,
                                    map_min,
                                    work,
                                    budget,
                                    &mut shrunk,
                                )
                            }
                            7 => try_shrink_vec(
                                &mut self.atoms.grow,
                                grow_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            8 => try_shrink_vec(
                                &mut self.atoms.gc.grow_live,
                                grow_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            9 => try_shrink_vec(
                                &mut self.atoms.gc.retired,
                                grow_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            10 => try_shrink_vec(
                                &mut self.atoms.gc.grow_free,
                                grow_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            11 => match self.atoms.wtf.as_vec_mut() {
                                Some(v) => try_shrink_vec(v, grow_floor, work, budget, &mut shrunk),
                                None => true,
                            },
                            12 => try_shrink_vec(
                                &mut self.atoms.gc.wtf_free,
                                grow_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            13 => try_shrink_vec(
                                &mut self.cells,
                                arena_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            14 => self.gc.cell_color.try_shrink(
                                arena_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            15 => try_shrink_vec(
                                &mut self.gc.cell_free,
                                arena_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            16 => self.heap.marks.color.try_shrink(
                                arena_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            17 => try_shrink_vec(
                                &mut self.gc.free,
                                arena_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            18 => try_shrink_vec(
                                &mut self.heap.marks.grey,
                                grey_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            19 => try_shrink_vec(
                                &mut self.heap.marks.pending,
                                small_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            20 => try_shrink_vec(
                                &mut self.stack,
                                stack_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            21 => try_shrink_vec(
                                &mut self.frames,
                                frames_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            22 => self.try_shrink_spare_frames(mode, work, budget, &mut shrunk),
                            23 => try_shrink_deque(
                                &mut self.jobs,
                                small_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            24 => {
                                if full {
                                    *work = work.saturating_add(self.trim_free_coroutines());
                                }
                                try_shrink_vec(
                                    &mut self.coroutines,
                                    small_floor,
                                    work,
                                    budget,
                                    &mut shrunk,
                                )
                            }
                            25 => try_shrink_vec(
                                &mut self.free_coroutines,
                                small_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            26 => self.try_shrink_arg_pool(mode, work, budget, &mut shrunk),
                            27 => try_shrink_vec(
                                &mut self.concat_parts,
                                small_floor,
                                work,
                                budget,
                                &mut shrunk,
                            ),
                            28 => {
                                if let Some(oids) = self.object_ids.get_mut().as_deref_mut() {
                                    oids.try_shrink(oids_floor, oids_min, work, budget, &mut shrunk)
                                } else {
                                    true
                                }
                            }
                            29 => {
                                if full {
                                    *work = work.saturating_add(self.trim_host_functions_tail());
                                }
                                try_shrink_vec(
                                    &mut self.host.functions,
                                    small_floor,
                                    work,
                                    budget,
                                    &mut shrunk,
                                )
                            }
                            30 => {
                                if let Some(live) = self.live.as_deref_mut() {
                                    live.try_shrink_pinned(
                                        small_floor,
                                        full,
                                        work,
                                        budget,
                                        &mut shrunk,
                                    )
                                } else {
                                    true
                                }
                            }
                            31 => {
                                if let Some(live) = self.live.as_deref_mut() {
                                    live.try_shrink_free(small_floor, work, budget, &mut shrunk)
                                } else {
                                    true
                                }
                            }
                            32 => {
                                if let Some(live) = self.live.as_deref_mut() {
                                    live.try_shrink_fn_free(small_floor, work, budget, &mut shrunk)
                                } else {
                                    true
                                }
                            }
                            33 => {
                                if let Some(live) = self.live.as_deref() {
                                    crate::live_session::try_trim_live_store_fns(
                                        live.live_id,
                                        small_floor,
                                        full,
                                        work,
                                        budget,
                                        &mut shrunk,
                                    )
                                } else {
                                    true
                                }
                            }
                            34 => {
                                if let Some(live) = self.live.as_deref() {
                                    crate::live_session::try_trim_live_store_fn_free(
                                        live.live_id,
                                        small_floor,
                                        work,
                                        budget,
                                        &mut shrunk,
                                    )
                                } else {
                                    true
                                }
                            }
                            _ => true,
                        };
                        if !ok {
                            self.atoms.gc.aux_trim = Some(state);
                            return false;
                        }
                        *k += 1;
                    }
                    // If `shrink_mode` upgraded after earlier `AuxTrim` stages or `Shrink` slots
                    // already ran, re-check tail trims and `Shrink(0..)` once under the tighter
                    // mode (bounded: at most one restart per monotonic `GcShrinkMode` step).
                    if self.gc.shrink_mode > self.atoms.gc.aux_trim_mode {
                        self.atoms.gc.aux_trim_mode = self.gc.shrink_mode;
                        *state = self.next_aux_stage(0);
                        if *work >= budget {
                            break;
                        }
                        continue;
                    }
                    return true;
                }
            }
            if *work >= budget {
                break;
            }
        }
        self.atoms.gc.aux_trim = Some(state);
        false
    }

    /// Whether `mode.sparse_budget(live)` fits below the heap's last chunk (`<= (chunks - 1) * HEAP_CHUNK`), and a
    /// `Trim` pass can make progress: either the final slot above `floor` is free (truncatable tail) or `gc.free`
    /// endpoints satisfy `first < last` (a cheap endpoint heuristic, not a strict sortedness check, to detect an
    /// un-reversed sweep list).
    ///
    /// Budgets are scoped by `GcShrinkMode`:
    /// - `Compute` (`gc_point` / `LiveSession::gc_step`): `live + 2 * max(live, FLOOR)` (avoids chunk thrash in tight
    ///   compute loops).
    /// - `Idle` (`gc_idle`): `live + max(live, IDLE_ROOM) + HEAP_CHUNK` (keeps at most 9 chunks for `live == 0` and
    ///   10 chunks for `1 <= live <= 1,024` so steady single- and two-frame host waits never thrash, while trimming 11+
    ///   chunk spikes automatically on idle).
    /// - `LiveExit` (`gc_live_exit`): `live + max(live, HEAP_CHUNK) + HEAP_CHUNK` (keeps 2–3 chunks / 128–192 KiB
    ///   ceiling for `live <= 1,024` with a full 1,024-object headroom so interactive turns never thrash chunks while
    ///   trimming 4+ chunk bursts automatically on `LiveSession::enter` exit).
    /// - `Full` (`gc_collect_full` / `LiveSession::collect_garbage` / `LiveSession::trim_idle`):
    ///   `live + max(live / 2, FULL_ROOM)` (trims 2+ chunks down to 1 chunk for `live <= 683`, keeps 2 chunks for
    ///   `live > 683`, and trims 3+ chunks for `live <= 1,365`).
    ///
    /// The `last_free || ascending_free` guard keeps a persistently pinned tail object from running redundant `Trim`
    /// passes that would flip `gc.free` back to ascending order on even cycles.
    fn start_trim(&mut self, post_aux: bool) {
        let old = std::mem::take(&mut self.gc.free);
        self.gc.trim = Some(Box::new(Trim {
            front: 0,
            back: old.len(),
            lo: self.heap.len(),
            hi: self.heap.len(),
            scanning: true,
            post_aux,
            free: old.len(),
            old,
        }));
    }

    fn gc_sparse(&self) -> bool {
        self.gc_sparse_for(self.gc.shrink_mode)
    }

    fn gc_sparse_for(&self, mode: GcShrinkMode) -> bool {
        let chunks = self.heap.chunks.len();
        let base = self.heap.base.get().len();
        let live = self
            .heap
            .len()
            .saturating_sub(self.gc.free_len())
            .saturating_sub(base);
        if chunks <= 1
            || mode.sparse_budget(live) > chunks.saturating_sub(1).saturating_mul(HEAP_CHUNK)
        {
            return false;
        }
        let floor = self.snapshot_base.heap.max(base);
        let last_free =
            self.heap.len() > floor && self.heap.marks.color.get(self.heap.len() - 1) == Some(FREE);
        let ascending_free =
            matches!((self.gc.free.first(), self.gc.free.last()), (Some(&a), Some(&b)) if a < b);
        last_free || ascending_free
    }

    /// Whether a conversion replay or native JSON walk currently holds unrooted values in Rust locals.
    #[inline]
    fn gc_busy(&self) -> bool {
        self.replay_meter.is_some()
            || !self.replay.is_empty()
            || self.convert_req.is_some()
            || self.json_walk != 0
    }

    /// A safe point the run reached with `suspend_wanted` set: takes a collection step if one is due. Returns whether
    /// the collector alone wanted the stop, so the run goes on.
    pub(crate) fn gc_point(&mut self) -> bool {
        if self.gc.requested && !self.gc_busy() {
            self.gc.requested = false;
            self.gc_step();
        }
        if !self.gc.owns_suspend {
            return false;
        }
        if !self.gc.requested {
            self.gc.owns_suspend = false;
            self.suspend_wanted = false;
        }
        true
    }

    /// The run stopped to wait for the host: collects now, a whole cycle, if it has made enough since its last one
    /// (`IDLE_ROOM`) and is small enough for that to be quick (`IDLE_MAX`).
    pub(crate) fn gc_idle(&mut self) {
        if self.gc_busy() || stress() {
            return;
        }
        let used = self.gc_used();
        if used > IDLE_MAX {
            return;
        }
        if self.gc.phase == Phase::Idle && used < self.gc.live + IDLE_ROOM.max(self.gc.live / 2) {
            return;
        }
        self.gc.shrink_mode.upgrade(GcShrinkMode::Idle);
        loop {
            self.gc.debt = MAX_WORK;
            self.gc_step();
            if self.gc.phase == Phase::Idle {
                break;
            }
        }
        // Release cached `SavedFrame` buffers on idle free coroutines without disturbing compute
        // loops or live coroutine indices.
        for &c in &self.free_coroutines {
            if let Some(co) = self.coroutines.get_mut(c as usize) {
                co.saved = None;
            }
        }
        // A step the cycle had asked for is done with it.
        self.gc.requested = false;
        if self.gc.owns_suspend {
            self.gc.owns_suspend = false;
            self.suspend_wanted = false;
        }
    }

    /// Runs exit GC work at the end of `LiveSession::enter` under [`GcShrinkMode::LiveExit`].
    ///
    /// Normal low-allocation entries (`used < gc.trigger`) take at most one bounded incremental
    /// step using `IDLE_MAX` and `LIVE_EXIT_ROOM` (`HEAP_CHUNK`) aligned with `LiveExit`'s 2–3
    /// chunk budget. When an
    /// entry pushes usage past `gc.trigger` while in-frame GC was suppressed, this paces through
    /// the accumulated allocation debt so sustained burst loops cannot outrun collection and hit
    /// `Limits::max_objects` / `Limits::max_strings`. When live arena occupancy reaches 75% of either hard cap,
    /// it finishes a collection cycle directly.
    /// Records that host or program code ran while an incremental GC cycle was active, so
    /// `gc_trim_idle` knows Yuasa floating garbage (allocations or dropped references) may survive it.
    #[inline]
    pub(crate) fn gc_note_entry(&mut self) {
        if self.gc.phase != Phase::Idle {
            self.gc.floating = true;
        }
    }

    pub(crate) fn gc_live_exit(&mut self, used_before: usize) {
        if self.gc_busy() {
            return;
        }
        self.gc_note_entry();
        // Pure-Rust `HostCtx::string` loops bypass `gc_alloc` and JS fuel checks, setting only
        // `atoms.gc.wanted`; poll here so string-only sessions stay paced.
        if self.atoms.gc.wanted {
            self.gc_poll();
        }
        if stress() {
            if self.gc.requested {
                self.gc_point();
            }
            return;
        }
        let used = self.gc_used();
        let near_cap = |vm: &Vm| {
            let obj_cap = vm.gc.max_objects as usize / 4 * 3;
            let str_cap = vm.gc.max_strings as usize / 4 * 3;
            (vm.heap.len() >= obj_cap && vm.heap.len() - vm.gc.free_len() >= obj_cap)
                || vm.atoms.at_limit(str_cap)
        };
        if near_cap(self) && (self.gc.phase != Phase::Idle || used >= self.gc.live + LIVE_EXIT_ROOM)
        {
            let was_running = self.gc.phase != Phase::Idle;
            self.gc.shrink_mode.upgrade(GcShrinkMode::LiveExit);
            self.gc_finish_cycle();
            if was_running && near_cap(self) {
                self.gc.shrink_mode.upgrade(GcShrinkMode::LiveExit);
                self.gc_finish_cycle();
            }
            return;
        }
        if used >= self.gc.trigger {
            let mut stepped = false;
            if self.gc.phase == Phase::Idle {
                // `gc_start` zeroes `gc.debt`; carry only this entry's excess burst past the
                // first step so idle free-list reuse across earlier quiet frames never causes a
                // spurious stop-the-world stall when crossing `trigger`.
                let burst = used.saturating_sub(used_before);
                self.gc.requested = false;
                self.gc.shrink_mode.upgrade(GcShrinkMode::LiveExit);
                self.gc_step();
                stepped = true;
                if self.gc.phase != Phase::Idle && burst >= 2 * STEP {
                    self.gc.debt = burst - STEP;
                }
            }
            while self.gc.phase != Phase::Idle && self.gc.debt + self.atoms.gc.debt >= STEP {
                self.gc.requested = false;
                self.gc.shrink_mode.upgrade(GcShrinkMode::LiveExit);
                self.gc_step();
                stepped = true;
            }
            if !stepped && self.gc.phase != Phase::Idle && (self.gc.requested || used <= IDLE_MAX) {
                self.gc.requested = false;
                self.gc.shrink_mode.upgrade(GcShrinkMode::LiveExit);
                self.gc_step();
            }
            self.gc_clear_suspend_if_idle();
            return;
        }
        if self.gc.requested
            || (used <= IDLE_MAX
                && (self.gc.phase != Phase::Idle
                    || used >= self.gc.live + LIVE_EXIT_ROOM.max(self.gc.live / 2)))
        {
            self.gc.shrink_mode.upgrade(GcShrinkMode::LiveExit);
            self.gc_run_step();
        }
    }

    fn gc_run_step(&mut self) {
        self.gc.requested = false;
        self.gc_step();
        self.gc_clear_suspend_if_idle();
    }

    fn gc_clear_suspend_if_idle(&mut self) {
        if !self.gc.requested && self.gc.owns_suspend {
            self.gc.owns_suspend = false;
            self.suspend_wanted = false;
        }
    }

    /// Whether `v` refers to a heap object or string that is already freed or doomed to be swept
    /// by the current GC cycle (white in `SweepWeak`, or white ahead of the sweep cursor in
    /// `Sweep`). Live slots behind the sweep cursor (already reset to `WHITE`) or allocated past
    /// the sweep end are NOT doomed.
    pub(crate) fn gc_is_doomed(&self, v: Value) -> bool {
        match v {
            Value::Big(id) if !crate::builtins::bigint::on_heap(id) => false,
            Value::Obj(id) | Value::Big(id) => {
                let i = id as usize;
                if i >= self.heap.len() {
                    return true;
                }
                let Some(c) = self.heap.marks.color.get(i) else {
                    return false;
                };
                if c == FREE {
                    return true;
                }
                if c != WHITE {
                    return false;
                }
                match self.gc.phase {
                    Phase::Idle => false,
                    Phase::Mark => !self.heap.marking && i >= self.snapshot_base.heap,
                    Phase::Sweep => i >= self.gc.obj_sweep.0 && i < self.gc.obj_sweep.1,
                }
            }
            #[cfg(feature = "labels")]
            Value::Lbl(id) => self.gc_is_doomed(Value::Obj(id)),
            Value::Str(s) => {
                let i = s as usize;
                if i >= self.atoms.bufs_len() {
                    return true;
                }
                let Some(d) = i.checked_sub(self.atoms.base_bufs as usize) else {
                    return false;
                };
                let Some(c) = self.atoms.gc.color.get(d) else {
                    return false;
                };
                if c == FREE {
                    return true;
                }
                if c != WHITE {
                    return false;
                }
                match self.atoms.gc.phase {
                    Phase::Idle => false,
                    Phase::Mark => !self.heap.marking && i >= self.snapshot_base.bufs,
                    Phase::Sweep => i >= self.atoms.gc.sweep.0 && i < self.atoms.gc.sweep.1,
                }
            }
            _ => false,
        }
    }

    /// Runs one bounded incremental GC step (backing `LiveSession::gc_step`, staying in `GcShrinkMode::Compute`
    /// unless the active cycle was already upgraded) when a cycle is running or due and the VM is not busy.
    pub(crate) fn gc_step_bounded(&mut self) {
        if self.gc_busy() {
            return;
        }
        if self.atoms.gc.wanted {
            self.gc_poll();
        }
        if self.gc.phase == Phase::Idle && !self.gc.requested && self.gc_used() < self.gc.trigger {
            return;
        }
        self.gc_run_step();
    }

    /// Finishes any in-progress GC cycle and runs one complete
    /// `Idle -> Mark -> SweepWeak -> Sweep -> Trim -> Idle` cycle, when the VM is not busy.
    pub(crate) fn gc_collect_full(&mut self) {
        if self.gc_busy() {
            return;
        }
        if self.gc.phase != Phase::Idle {
            self.gc.shrink_mode.upgrade(GcShrinkMode::Full);
            self.gc_finish_cycle();
        }
        self.gc.shrink_mode.upgrade(GcShrinkMode::Full);
        self.gc_finish_cycle();
        self.trim_vm_tables_direct(GcShrinkMode::Full);
    }

    /// Whether Yuasa floating garbage, a newly unrooted handle, or an unretired short-string arena
    /// may have survived the active or most recently completed cycle.
    fn has_cycle_floating_garbage(&self) -> bool {
        self.gc.floating
            || self.live.as_deref().is_some_and(|l| l.roots_removed)
            || (self.atoms.arena != NO_GROW
                && self.atoms.grow[self.atoms.arena as usize].capacity() > 0)
    }

    /// Reclaims idle memory down to [`GcShrinkMode::Full`] floors without forcing a redundant
    /// double-pass GC cycle when live objects are already settled.
    pub(crate) fn gc_trim_idle(&mut self) {
        if self.gc_busy() {
            return;
        }
        if self.atoms.gc.wanted {
            self.gc_poll();
        }
        if self.gc.phase != Phase::Idle {
            self.gc.shrink_mode.upgrade(GcShrinkMode::Full);
            self.gc_finish_cycle();
            if self.has_cycle_floating_garbage() {
                self.gc.shrink_mode.upgrade(GcShrinkMode::Full);
                self.gc_finish_cycle();
                self.trim_vm_tables_direct(GcShrinkMode::Full);
            } else {
                // Ensure stages already passed under `Compute`/`Idle`/`LiveExit` floors before the
                // mid-cycle upgrade also settle down to `Full` floors in a single `trim_idle()` call.
                self.gc_trim_idle_tables_only();
            }
        } else {
            let base_used =
                self.snapshot_base.heap + self.snapshot_base.cells + self.snapshot_base.bufs;
            let used = self.gc_used();
            let baseline = self.gc.live.max(base_used);
            if used > baseline || self.has_cycle_floating_garbage() {
                self.gc.shrink_mode.upgrade(GcShrinkMode::Full);
                self.gc_finish_cycle();
                self.trim_vm_tables_direct(GcShrinkMode::Full);
            } else {
                self.gc_trim_idle_tables_only();
            }
        }
        if self.heap.marks.grey.is_empty() && self.heap.marks.grey.capacity() > 0 {
            self.heap.marks.grey.shrink_to(0);
        }
    }

    /// Trims already-reclaimed heap chunks, auxiliary arenas, and VM / `LiveSession` tables down
    /// to [`GcShrinkMode::Full`] floors while `Phase::Idle` without running a Mark+Sweep pass.
    ///
    /// Invariant: `self.gc.phase == Phase::Idle`, no active `Trim`/`AuxTrim` state exists, and
    /// every slot marked `FREE` in `marks.color` / `atoms.gc.color` / `gc.cell_color` was already
    /// reclaimed by an earlier completed sweep.
    fn gc_trim_idle_tables_only(&mut self) {
        debug_assert!(self.gc.phase == Phase::Idle);
        debug_assert!(self.gc.trim.is_none());
        debug_assert!(!self.atoms.gc.is_init() || self.atoms.gc.aux_trim.is_none());
        self.gc.shrink_mode = GcShrinkMode::Full;
        if self.gc_sparse_for(GcShrinkMode::Full) {
            self.start_trim(false);
            loop {
                let mut work = 0;
                if self.gc_trim(&mut work, MAX_WORK) {
                    break;
                }
            }
        }
        if self.atoms.gc.is_init() && self.needs_aux_trim() {
            loop {
                let mut work = 0;
                if self.gc_aux_trim(&mut work, MAX_WORK) {
                    break;
                }
            }
        }
        self.trim_vm_tables_direct(GcShrinkMode::Full);
        self.gc.shrink_mode = GcShrinkMode::Compute;
        self.gc_poll();
        // Match `gc_finish_cycle()`: in stress mode `gc_poll()` immediately re-requests a cycle.
        self.gc.requested = false;
        self.gc_clear_suspend_if_idle();
    }

    #[cfg(test)]
    pub(crate) fn gc_start_for_test(&mut self) {
        if self.gc.phase != Phase::Idle {
            self.gc_finish_cycle();
        }
        self.gc_start();
    }

    #[cfg(all(test, feature = "compiler"))]
    pub(crate) fn gc_step_one_for_test(&mut self) -> bool {
        self.gc.debt = 1;
        self.gc_step();
        self.gc.phase == Phase::Idle
    }

    #[cfg(all(test, feature = "compiler"))]
    pub(crate) fn gc_in_sweep_past(&self, id: Id) -> bool {
        self.gc.phase == Phase::Sweep && (id as usize) < self.gc.obj_sweep.0
    }

    #[cfg(all(test, feature = "compiler"))]
    pub(crate) fn gc_is_idle(&self) -> bool {
        self.gc.phase == Phase::Idle
    }

    /// Number of completed GC cycles for this VM.
    #[inline(always)]
    pub(crate) fn gc_cycles(&self) -> u64 {
        self.gc.cycles
    }

    fn gc_finish_cycle(&mut self) {
        loop {
            self.gc.debt = MAX_WORK;
            self.gc_step();
            if self.gc.phase == Phase::Idle {
                break;
            }
        }
        self.gc.requested = false;
        if self.gc.owns_suspend {
            self.gc.owns_suspend = false;
            self.suspend_wanted = false;
        }
    }

    /// Whether a step is due, for the host stop.
    pub(crate) fn gc_pending(&self) -> bool {
        self.gc.requested
    }

    fn gc_step(&mut self) {
        #[cfg(feature = "gc-stats")]
        let started = crate::time::Instant::now();
        let debt = self.gc.debt + self.atoms.gc.debt;
        let budget = if stress() {
            (debt * MUL).max(STRESS_WORK)
        } else {
            (debt * MUL).clamp(STEP * MUL, MAX_WORK)
        };
        let left = debt.saturating_sub(budget / MUL);
        self.gc.debt = left;
        self.atoms.gc.debt = 0;
        match self.gc.phase {
            Phase::Idle => self.gc_start(),
            Phase::Mark if self.heap.marking => self.gc_mark(budget),
            Phase::Mark => self.gc_sweep_weak(budget),
            Phase::Sweep => self.gc_sweep(budget),
        }
        if self.gc.phase != Phase::Idle && (stress() || self.gc.debt >= STEP) {
            self.gc_request();
        }
        #[cfg(feature = "gc-stats")]
        self.record_pause(started.elapsed().as_nanos() as u64);
    }

    /// Idle → Mark: colours for what was made since the last cycle, then the roots and the fresh runtime's objects.
    fn gc_start(&mut self) {
        // What was allocated while idle reused freed slots; this cycle pays for none of it.
        self.gc.debt = 0;
        self.gc.floating = !self.stack.is_empty() || !self.frames.is_empty();
        self.gc.phase = Phase::Mark;
        self.gc.obj_limit = 0;
        self.gc.cell_limit = 0;
        self.gc.weak = None;
        if let Some(live) = self.live.as_deref_mut() {
            live.roots_removed = false;
        }
        self.heap.marks.color.resize(self.heap.len(), WHITE);
        self.gc.cell_color.resize(self.cells.len(), WHITE);
        let base_cells = self.snapshot_base.cells.min(self.cells.len());
        // Base cells (`0..base_cells`) sit below `cell_sweep.0`, so reset them to `WHITE` at
        // every cycle start so mutated `BootImage` closure cells re-trace their current values.
        self.gc.cell_color.clear_prefix_white(base_cells);
        self.atoms.start_cycle(
            self.snapshot_base.bufs,
            self.gc.shrink_mode == GcShrinkMode::Full,
        );
        if let Some(c) = self.gc.cache.as_deref_mut() {
            c.shape_seen.clear();
        }
        self.refresh_code_root_cache();
        self.heap.marking = true;
        let base = self.snapshot_base.heap.min(self.heap.len());
        if self.heap.is_base_shared() {
            // Immutable shared base objects (`Base::Shared` / `Base::Boot`) cannot point to newly
            // allocated dynamic objects, labels, or cells past `snapshot_base.cells`. Mark them
            // directly `BLACK` without pushing onto `marks.grey`: user `WeakMap`s keyed by base
            // objects mark values immediately without parking, shared `BootImage` weak tables only
            // hold base entries (and any mid-mark insert holds already-reachable/new values while
            // triggering `own_base()` for the next cycle), and `Heap::barrier` stays a safe no-op
            // if `own_base()` triggers mid-mark.
            let shared = self.heap.base_len().min(base);
            self.heap.marks.color.mark_prefix_black(shared);
            for id in shared..base {
                self.heap.marks.color.set(id, GREY);
                self.heap.marks.grey.push(id as Id);
            }
            self.with_marker(|m| {
                for c in 0..base_cells {
                    m.mark(Ref::Cell(c as u32));
                }
                m.roots();
            });
        } else {
            for id in 0..base {
                self.heap.marks.color.set(id, GREY);
                self.heap.marks.grey.push(id as Id);
            }
            self.with_marker(|m| m.roots());
        }
    }

    fn gc_mark(&mut self, budget: usize) {
        if !self.with_marker(|m| m.propagate(budget)) {
            return;
        }
        // `SweepWeak` follows, in the same phase, if marking reached weak tables. The values still parked wait for keys
        // marking did not reach: their entries go then. Each list holds plain values, so dropping it is a free.
        self.heap.marking = false;
        let Some(w) = self.gc.weak.as_deref_mut() else {
            return self.start_sweep();
        };
        w.waiting = Vec::new();
        w.parked = Vec::new();
        w.at = (0, 0);
    }

    fn gc_sweep_weak(&mut self, budget: usize) {
        let Some(mut weak) = self.gc.weak.take() else {
            return self.start_sweep();
        };
        let done = self.heap.sweep_weak(&mut weak, budget);
        self.gc.weak = Some(weak);
        if done {
            self.start_sweep();
        }
    }

    fn start_sweep(&mut self) {
        self.gc.weak = None;
        self.gc.live = self.gc_used();
        self.gc.phase = Phase::Sweep;
        self.atoms.gc.phase = Phase::Sweep;
        let base = self.snapshot_base;
        let str_floor = base.bufs.max(self.atoms.base_bufs as usize);
        let atom_floor = base.atoms.max(self.atoms.base_atoms as usize);
        self.gc.obj_sweep = (base.heap, self.heap.len());
        self.gc.cell_sweep = (base.cells, self.gc.cell_color.len());
        self.atoms.gc.sweep = (
            str_floor,
            self.atoms.base_bufs as usize + self.atoms.gc.color.len(),
        );
        self.atoms.gc.atom_sweep = (atom_floor, self.atoms.atoms_len());
    }

    /// Incrementally indexes newly appended tails of `vm.protos`, `vm.consts`, and `vm.templates`
    /// into `GcCache::code_root_strs` / `code_root_objs` so `gc_start()` skips re-decoding loaded
    /// module bytecode on every cycle. Resets cleanly if any table shrank.
    ///
    /// Caching an atom's resolved `StrId` once is sound because:
    /// - `Marker::roots` marks every cached `StrId` on every GC cycle, so neither the string nor
    ///   its interned `Atom` is ever swept or freed while its bytecode exists;
    /// - `Strings::own_text` evacuates retired short-string buffers in place without changing
    ///   `StrId`; and
    /// - `Strings::insert_atom_slow` only reuses freed `Atom` slots, so a live atom's `atom_str`
    ///   mapping never changes.
    fn refresh_code_root_cache(&mut self) {
        let lens = (
            self.protos.len(),
            self.consts.len(),
            self.templates_ref().len(),
        );
        let cached_lens = self
            .gc
            .cache
            .as_deref()
            .map_or((0, 0, 0), |c| c.code_cache_lens);
        if cached_lens == lens {
            return;
        }
        let (from, mut strs, mut objs) =
            if cached_lens.0 > lens.0 || cached_lens.1 > lens.1 || cached_lens.2 > lens.2 {
                if let Some(c) = self.gc.cache.as_deref_mut() {
                    c.code_cache_lens = (0, 0, 0);
                    c.code_root_strs.clear();
                    c.code_root_objs.clear();
                    (
                        (0, 0, 0),
                        std::mem::take(&mut c.code_root_strs),
                        std::mem::take(&mut c.code_root_objs),
                    )
                } else {
                    ((0, 0, 0), Vec::new(), Vec::new())
                }
            } else if let Some(c) = self.gc.cache.as_deref_mut() {
                (
                    cached_lens,
                    std::mem::take(&mut c.code_root_strs),
                    std::mem::take(&mut c.code_root_objs),
                )
            } else {
                ((0, 0, 0), Vec::new(), Vec::new())
            };
        let base_bufs = self.atoms.base_bufs as usize;
        // Deduplicate on insertion with temporary sets so repeated property/constant references in
        // bytecode never inflate persistent `code_root_strs` / `code_root_objs` capacity.
        let mut seen_strs: rustc_hash::FxHashSet<StrId> = strs.iter().copied().collect();
        let mut seen_objs: rustc_hash::FxHashSet<Id> = objs.iter().copied().collect();
        {
            let vm: &Vm = self;
            crate::reach::roots_code_from(vm, from, &mut |r| match r {
                Ref::Str(s) => {
                    if (s as usize) >= base_bufs && seen_strs.insert(s) {
                        strs.push(s);
                    }
                }
                Ref::Atom(a) => {
                    if let Some(s) = vm.atoms.atom_str_get(a)
                        && s != NO_ATOM
                        && (s as usize) >= base_bufs
                        && seen_strs.insert(s)
                    {
                        strs.push(s);
                    }
                }
                Ref::Obj(id) => {
                    if seen_objs.insert(id) {
                        objs.push(id);
                    }
                }
                Ref::Cell(_) | Ref::Shape(_) => {}
            });
        }
        let cache = self.gc.cache.get_or_insert_default();
        cache.code_root_strs = strs;
        cache.code_root_objs = objs;
        cache.code_cache_lens = lens;
    }

    /// Runs `f` with the colours taken out of the VM, then puts them back.
    fn with_marker<R>(&mut self, f: impl FnOnce(&mut Marker) -> R) -> R {
        let shared_base = if self.heap.is_base_shared() {
            self.heap
                .base_len()
                .min(self.snapshot_base.heap)
                .min(self.heap.len()) as u32
        } else {
            0
        };
        let marks = std::mem::take(&mut self.heap.marks);
        let shape_seen = self
            .gc
            .cache
            .as_deref_mut()
            .map_or_else(Vec::new, |c| std::mem::take(&mut c.shape_seen));
        let cells = std::mem::take(&mut self.gc.cell_color);
        let strs = std::mem::take(&mut self.atoms.gc.color);
        let grow_live = std::mem::take(&mut self.atoms.gc.grow_live);
        let weak = self.gc.weak.take();
        let mut m = Marker {
            vm: self,
            marks,
            shape_seen,
            cells,
            strs,
            grow_live,
            weak,
            work: 0,
            shared_base,
        };
        let r = f(&mut m);
        let Marker {
            marks,
            shape_seen,
            cells,
            strs,
            grow_live,
            weak,
            ..
        } = m;
        self.gc.weak = weak;
        self.heap.marks = marks;
        if shape_seen.capacity() > 0 {
            self.gc.cache.get_or_insert_default().shape_seen = shape_seen;
        }
        self.gc.cell_color = cells;
        self.atoms.gc.color = strs;
        self.atoms.gc.grow_live = grow_live;
        r
    }

    /// Frees white slots from where the sweep stopped, objects first, then cells, then strings.
    /// Drops reclaimed `LiveSession` local closures only after all GC bookkeeping finishes so a
    /// panicking user `Drop` impl cannot leave collector invariants half-updated.
    fn gc_sweep(&mut self, budget: usize) {
        let (reclaimed_locals, finished_mode) = self.gc_sweep_inner(budget);
        if !reclaimed_locals.is_empty() {
            crate::live_session::reclaim_local_fns(&reclaimed_locals);
            if let Some(GcShrinkMode::Full) = finished_mode
                && let Some(live) = self.live.as_deref()
            {
                crate::live_session::trim_live_store_direct(
                    live.live_id,
                    GcShrinkMode::Full.small_floor(),
                );
            }
        }
    }

    fn gc_sweep_inner(&mut self, budget: usize) -> (Vec<(u64, u32, u32)>, Option<GcShrinkMode>) {
        #[cfg(feature = "gc-stats")]
        self.publish_stats();
        let mut work = 0;
        let free = self.gc.free_len() + self.cell_free_len() + self.atoms.bufs_free_len();
        // Atoms go first, while their strings' texts are still there to find them by.
        let (mut at, end) = self.atoms.gc.atom_sweep;
        while at < end && work < budget {
            work += self.atoms.sweep_atom(at);
            at += 1;
        }
        self.atoms.gc.atom_sweep.0 = at;
        let (mut at, end) = self.gc.obj_sweep;
        let freed_objs = self.gc.free.len();
        let mut reclaimed_locals: Vec<(u64, u32, u32)> = Vec::new();
        while at < end && work < budget {
            if work + SLOTS_PER_WORD <= budget
                && self.heap.marks.color.try_sweep_uniform_word(at, end)
            {
                at += SLOTS_PER_WORD;
                work += SLOTS_PER_WORD;
                continue;
            }
            work += 1;
            match self.heap.marks.color.get_at(at) {
                WHITE => {
                    self.heap.marks.color.set(at, FREE);
                    if let Some(ids) = self.object_ids.get_mut().as_deref_mut() {
                        ids.forget(at as Id);
                    }
                    match &self.heap[at].kind {
                        Kind::BigInt(n) => {
                            self.bigints.forget(at as Id, n);
                        }
                        Kind::Native { f, data, .. }
                            if data.is_num()
                                && std::ptr::fn_addr_eq(
                                    *f,
                                    crate::host::host_native as crate::vm::NativeFn,
                                ) =>
                        {
                            let index = data.f();
                            let idx = index as usize;
                            if index >= 0.0
                                && let Some(entry) = self.host.functions.get_mut(idx)
                                && entry.reclaimable
                            {
                                entry.reclaimable = false;
                                entry.label = String::new();
                                let old =
                                    std::mem::replace(&mut entry.f, crate::host::Callee::Reclaimed);
                                if let crate::host::Callee::Local {
                                    live_id,
                                    slot,
                                    generation,
                                } = old
                                {
                                    if let Some(live) = self.live.as_deref_mut() {
                                        live.fn_free.push(idx);
                                    }
                                    reclaimed_locals.push((live_id, slot, generation));
                                }
                            }
                        }
                        _ => {}
                    }
                    *self.heap.slot_mut(at) = Obj::new(None, Kind::Ordinary);
                    self.gc.free.push(at as Id);
                    work += FREE_WORK;
                }
                BLACK => self.heap.marks.color.set(at, WHITE),
                _ => {}
            }
            at += 1;
        }
        self.gc.obj_sweep.0 = at;
        if self.gc.free.len() > freed_objs && !self.lazy_builtins.is_empty() {
            let color = &self.heap.marks.color;
            self.lazy_builtins
                .retain(|&id| color.get(id as usize) != Some(FREE));
        }
        let (mut at, end) = self.gc.cell_sweep;
        while at < end && work < budget {
            if work + SLOTS_PER_WORD <= budget && self.gc.cell_color.try_sweep_uniform_word(at, end)
            {
                at += SLOTS_PER_WORD;
                work += SLOTS_PER_WORD;
                continue;
            }
            work += 1;
            match self.gc.cell_color.get_at(at) {
                WHITE => {
                    self.gc.cell_color.set(at, FREE);
                    self.cells[at] = Slot::UNDEF;
                    self.gc.cell_free.push(at as u32);
                }
                BLACK => self.gc.cell_color.set(at, WHITE),
                _ => {}
            }
            at += 1;
        }
        self.gc.cell_sweep.0 = at;
        let (mut at, end) = self.atoms.gc.sweep;
        if at < end && work < budget {
            let base_bufs = self.atoms.base_bufs as usize;
            let d_end = end - base_bufs;
            let has_retired = self.atoms.gc.has_retired;
            while at < end && work < budget {
                if work + SLOTS_PER_WORD <= budget {
                    let d = at - base_bufs;
                    let skipped = if !has_retired {
                        self.atoms.gc.color.try_sweep_uniform_word(d, d_end)
                    } else {
                        self.atoms.gc.color.try_skip_free_word(d, d_end)
                    };
                    if skipped {
                        at += SLOTS_PER_WORD;
                        work += SLOTS_PER_WORD;
                        continue;
                    }
                }
                work += self.atoms.sweep_str(at);
                at += 1;
            }
            self.atoms.gc.sweep.0 = at;
        }
        self.gc.live -=
            self.gc.free_len() + self.cell_free_len() + self.atoms.bufs_free_len() - free;
        if work >= budget {
            return (reclaimed_locals, None);
        }
        if self.gc.trim.is_none() && self.atoms.gc.aux_trim.is_none() && self.gc_sparse() {
            self.start_trim(false);
        }
        let mut skip_aux = false;
        if let Some(t) = self.gc.trim.as_deref() {
            skip_aux = t.post_aux;
            if !self.gc_trim(&mut work, budget) {
                return (reclaimed_locals, None);
            }
        }
        if !skip_aux {
            let had_aux = self.atoms.gc.aux_trim.is_some();
            if !self.gc_aux_trim(&mut work, budget) {
                return (reclaimed_locals, None);
            }
            // If `shrink_mode` was upgraded while `AuxTrim` yielded, recheck object `Trim` once within the same
            // step budget (`post_aux = true` prevents re-entering `gc_aux_trim` or looping on pinned tails).
            if had_aux && self.gc_sparse() {
                self.start_trim(true);
                if !self.gc_trim(&mut work, budget) {
                    return (reclaimed_locals, None);
                }
            }
        }
        debug_assert!(
            {
                let base_bufs = self.atoms.base_bufs as usize;
                let delta_floor = self.snapshot_base.bufs.saturating_sub(base_bufs);
                (delta_floor..self.atoms.gc.color.len())
                    .all(|d| self.atoms.gc.color.get(d) != Some(BLACK))
            },
            "GC cycle left a BLACK string slot in the swept range"
        );
        let finished_mode = self.gc.shrink_mode;
        self.atoms.gc.phase = Phase::Idle;
        self.gc.phase = Phase::Idle;
        self.gc.cycles = self.gc.cycles.wrapping_add(1);
        self.gc.shrink_mode = GcShrinkMode::Compute;
        self.gc.trigger = if stress() {
            0
        } else {
            self.gc.live + self.gc.live.max(FLOOR)
        };
        self.gc_poll();
        (reclaimed_locals, Some(finished_mode))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Limits;
    use crate::host::RunHost;
    use crate::snapshot::Base;
    use crate::strings::Strings;

    /// Objects enough that, once they die, the heap is larger than the next cycles need (`Vm::gc_sparse`).
    const SPIKE: usize = HEAP_CHUNK * 160;

    fn shrink_color_target(len: usize, floor: usize) -> usize {
        shrink_vec_target(len.div_ceil(SLOTS_PER_WORD), floor.div_ceil(SLOTS_PER_WORD))
            * SLOTS_PER_WORD
    }

    /// Steps until the collector is idle again.
    fn finish_cycle(vm: &mut Vm) {
        loop {
            vm.gc.debt = MAX_WORK;
            vm.gc_step();
            if vm.gc.phase == Phase::Idle {
                break;
            }
        }
        vm.gc.requested = false;
    }

    /// Finishes the cycle in progress, if any, then runs a whole one.
    fn collect_full(vm: &mut Vm) {
        if vm.gc.phase != Phase::Idle {
            finish_cycle(vm);
        }
        finish_cycle(vm);
    }

    /// One step, as `gc_point` takes it, if a cycle runs or is due.
    fn step_once(vm: &mut Vm) -> bool {
        if vm.gc.phase == Phase::Idle && !vm.gc.requested && vm.gc_used() < vm.gc.trigger {
            return false;
        }
        vm.gc.requested = false;
        vm.gc.debt = vm.gc.debt.max(STEP);
        vm.gc_step();
        true
    }

    #[test]
    fn free_tail_goes_a_chunk_at_a_time_and_keeps_chunk_0() {
        let mut heap = Heap::with_capacity(16);
        let len = HEAP_CHUNK * 3 + 500;
        for _ in 0..len {
            heap.push(Obj::new(None, Kind::Ordinary));
        }
        heap.marks.color.resize(len, FREE);
        assert_eq!(heap.chunk_count(), 4);
        assert_eq!(heap.drop_free_tail(100), 500);
        assert_eq!(heap.drop_free_tail(100), HEAP_CHUNK);
        assert_eq!(heap.drop_free_tail(100), HEAP_CHUNK);
        assert_eq!((heap.len(), heap.chunk_count()), (HEAP_CHUNK, 1));
        assert_eq!(heap.drop_free_tail(100), HEAP_CHUNK - 100);
        assert_eq!(heap.drop_free_tail(100), 0);
        assert_eq!(heap.drop_free_tail(0), 100);
        assert_eq!(
            (heap.len(), heap.chunk_count(), heap.marks.color.len()),
            (0, 1, 0)
        );
        // It grows again past a chunk's end.
        for _ in 0..HEAP_CHUNK + 10 {
            heap.push(Obj::new(None, Kind::Ordinary));
        }
        assert_eq!((heap.len(), heap.chunk_count()), (HEAP_CHUNK + 10, 2));
        let _ = &heap[heap.len() - 1];
    }

    #[test]
    fn gc_full_and_incremental_cycles_reclaim_transient_spike_chunks() {
        let mut vm = Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        vm.setup();
        vm.snapshot_base = Base::of(&vm);
        let base_len = vm.heap.len();
        assert_eq!(vm.heap.chunk_count(), 1);

        // Quiet heap below trigger: stepping does nothing when not in stress mode.
        if !stress() {
            assert!(!step_once(&mut vm));
        }

        // Transient spike spanning multiple 64 KiB chunks, with nothing rooted.
        for _ in 0..(SPIKE + 128) {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        assert!(vm.heap.chunk_count() > 160);

        collect_full(&mut vm);
        assert!(vm.gc.phase == Phase::Idle);
        assert_eq!(vm.heap.len(), base_len);
        assert_eq!(vm.heap.chunk_count(), 1);
        assert!(vm.gc.free.is_empty());

        // Trigger a cycle via allocation past FIRST, then step incrementally until Idle.
        for _ in 0..SPIKE {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        assert!(vm.heap.chunk_count() > 2);

        let mut steps = 0usize;
        assert!(step_once(&mut vm));
        steps += 1;
        while vm.gc.phase != Phase::Idle {
            assert!(step_once(&mut vm));
            steps += 1;
        }
        assert!(
            steps >= 3,
            "expected multi-step incremental cycle, got {steps}"
        );
        assert_eq!(vm.heap.len(), base_len);
        assert_eq!(vm.heap.chunk_count(), 1);
    }

    #[test]
    fn trim_keeps_lower_holes_and_shrinks_buffers() {
        let mut vm = Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        vm.setup();
        vm.snapshot_base = Base::of(&vm);

        // Allocate a low-index unrooted object (becomes a hole), a low-index rooted object, then a trailing spike.
        let hole_id = vm.alloc(Obj::new(None, Kind::Ordinary));
        let live_id = vm.alloc(Obj::new(None, Kind::Ordinary));
        vm.push(Value::Obj(live_id));
        for _ in 0..(SPIKE + 256) {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        assert!(vm.heap.chunk_count() >= 5);

        collect_full(&mut vm);
        assert_eq!(vm.heap.len(), live_id as usize + 1);
        assert_eq!(vm.heap.chunk_count(), 1);
        assert_eq!(vm.gc.free, [hole_id]);
        // Peak capacities from the spike are shrunk even though one lower hole was retained.
        assert!(
            vm.gc.free.capacity() <= ARENA_SHRINK_FLOOR,
            "gc.free capacity not shrunk: {}",
            vm.gc.free.capacity()
        );
        assert!(
            vm.heap.marks.color.capacity() <= ARENA_SHRINK_FLOOR,
            "marks.color capacity not shrunk: {}",
            vm.heap.marks.color.capacity()
        );

        // Next allocation reuses the retained lower hole, then subsequent allocations cross chunk boundaries cleanly.
        let reused = vm.alloc(Obj::new(None, Kind::Ordinary));
        assert_eq!(reused, hole_id);
        for _ in 0..(HEAP_CHUNK + 16) {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        assert_eq!(vm.heap.chunk_count(), 2);
        let _ = &vm.heap[live_id as usize];
        vm.pop();
    }

    #[test]
    fn free_list_is_rebuilt_lowest_first_only_when_trailing_chunks_can_empty() {
        let mut vm = Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        vm.setup();
        vm.snapshot_base = Base::of(&vm);

        // A normal cycle, half of a few chunks surviving, leaves the free list in sweep order.
        let mut keep = Vec::new();
        for i in 0..HEAP_CHUNK * 3 {
            let id = vm.alloc(Obj::new(None, Kind::Ordinary));
            if i % 2 == 0 {
                keep.push(Slot::pack(Value::Obj(id)));
            }
        }
        let holder = vm.alloc(Obj::new(None, Kind::Array(keep)));
        vm.push(Value::Obj(holder));
        collect_full(&mut vm);
        assert!(vm.gc.free.is_sorted());
        vm.pop();

        // A spike, then an object made after it, which pins the last chunk.
        for _ in 0..SPIKE {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let tail = vm.alloc(Obj::new(None, Kind::Ordinary));
        vm.push(Value::Obj(tail));
        collect_full(&mut vm);
        assert_eq!(vm.heap.len(), tail as usize + 1);
        assert!(vm.gc.free.is_sorted_by(|a, b| a > b));

        // Once it dies, what the run made meanwhile is in the lowest slots, so the next cycle frees the chunks.
        vm.pop();
        let low = vm.alloc(Obj::new(None, Kind::Ordinary));
        assert!((low as usize) < HEAP_CHUNK);
        vm.push(Value::Obj(low));
        collect_full(&mut vm);
        assert_eq!(vm.heap.len(), low as usize + 1);
        assert_eq!(vm.heap.chunk_count(), 1);
        vm.pop();
    }

    #[test]
    fn moderate_spike_below_old_floor_reclaims_trailing_chunks_with_hysteresis() {
        let mut vm = test_vm();
        let base_len = vm.heap.len();
        assert_eq!(vm.heap.chunk_count(), 1);

        // 1. Burst 12 full chunks of transient objects (well below the `FLOOR` compute gate: 129 chunks at live == 0,
        //    130 chunks for 1 <= live <= 1,024).
        for _ in 0..(HEAP_CHUNK * 12) {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let peak_chunks = vm.heap.chunk_count();
        assert!(
            (12..129).contains(&peak_chunks),
            "expected moderate burst below 129-chunk compute floor at live == 0, got {peak_chunks}"
        );
        vm.gc_collect_full();
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        assert_eq!(vm.heap.chunk_count(), 1);
        assert_eq!(vm.heap.len(), base_len);
        assert!(vm.gc.free.is_empty());
        assert!(
            vm.heap.marks.color.capacity() <= shrink_color_target(base_len, FULL_AUX_SHRINK_FLOOR)
        );
        assert!(vm.gc.free.capacity() <= FULL_AUX_SHRINK_FLOOR);

        // 2. Tighter `Full` budget (`live + max(live / 2, FULL_ROOM = 256)`):
        //    - With 0..=683 live objects in chunk 0, 2 chunks trims cleanly down to 1 chunk (budget <= 1,024).
        //    - With 684..=1,024 live objects in chunk 0, 2 chunks stays untrimmed without thrashing
        //      (budget > 1,024) while 3 chunks trims trailing empty chunks (budget <= 2,048).
        while vm.heap.chunk_count() < 2 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        vm.gc_collect_full();
        assert_eq!(vm.heap.chunk_count(), 1);

        let chunk_base = base_len.saturating_sub(vm.heap.base.get().len());
        let make_live_holder = |vm: &mut Vm, target_live: usize| -> Id {
            let user_live = target_live.saturating_sub(chunk_base + 1);
            let mut keep = Vec::with_capacity(user_live);
            for _ in 0..user_live {
                keep.push(Slot::pack(Value::Obj(
                    vm.alloc(Obj::new(None, Kind::Ordinary)),
                )));
            }
            vm.alloc(Obj::new(None, Kind::Array(keep)))
        };

        // Small idle VMs and exact boundary: live == 1, 512, 682, and 683 (683 + 341 = 1,024 <= 1,024)
        // all trim 2 chunks cleanly down to 1 chunk (64 KiB).
        for small_live in [1usize, 512, 682, 683] {
            let low_holder = make_live_holder(&mut vm, small_live);
            vm.push(Value::Obj(low_holder));
            while vm.heap.chunk_count() < 2 {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            vm.gc_collect_full();
            assert_eq!(
                vm.heap.chunk_count(),
                1,
                "Full GC with live == {small_live} must trim 2 chunks down to 1"
            );
            vm.pop();
            vm.gc_collect_full();
        }

        // Exact boundary + steady load: live == 684 (1,026 > 1,024), 900 (1,350 > 1,024), and 1,024 (1,536 > 1,024)
        // keep 2 chunks across repeated Full GCs without thrashing, while a 3-chunk spike trims cleanly down to 1.
        for steady_live in [684usize, 900, HEAP_CHUNK] {
            let steady_holder = make_live_holder(&mut vm, steady_live);
            vm.push(Value::Obj(steady_holder));
            while vm.heap.chunk_count() < 2 {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            for _ in 0..3 {
                vm.gc_collect_full();
                assert_eq!(
                    vm.heap.chunk_count(),
                    2,
                    "2-chunk steady heap with live == {steady_live} must not thrash under Full GC"
                );
                for _ in 0..500 {
                    vm.alloc(Obj::new(None, Kind::Ordinary));
                }
                assert_eq!(vm.heap.chunk_count(), 2);
            }
            while vm.heap.chunk_count() < 3 {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            vm.gc_collect_full();
            assert_eq!(
                vm.heap.chunk_count(),
                1,
                "3-chunk spike over live == {steady_live} in chunk 0 must trim back to 1 chunk"
            );
            vm.pop();
            vm.gc_collect_full();
        }

        // 3. Object chunk trimming is independent of live string count (`gc.live`).
        let mut strs = Vec::with_capacity(10_000);
        for i in 0..10_000 {
            strs.push(Slot::pack(Value::Str(
                vm.atoms.alloc(format!("live_str_{i}")),
            )));
        }
        let str_holder = vm.alloc(Obj::new(None, Kind::Array(strs)));
        vm.push(Value::Obj(str_holder));
        for _ in 0..(HEAP_CHUNK * 4) {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        assert!(vm.heap.chunk_count() >= 5);
        vm.gc_collect_full();
        assert_eq!(
            vm.heap.chunk_count(),
            1,
            "live strings must not block empty object chunk reclamation"
        );
        vm.pop();
        vm.gc_collect_full();

        // 4. Multi-chunk steady live sets:
        //    - live == 1,088 and 1,365 (2 live chunks): budget <= 2,048 so a 3-chunk spike trims cleanly back to 2.
        //    - live == 1,366 (2 live chunks): budget 2,049 > 2,048 so 3 chunks stays untrimmed, while 4 chunks
        //      (2,049 <= 3,072) trims back down to 2 chunks.
        //    - live == 2,731 (3 live chunks): budget 4,096 so 4 chunks stays untrimmed (3,072 < 4,096) and 5 trims to 3.
        //    - live == 4,096 (4 live chunks): budget 6,144 so 6 chunks stays untrimmed (5,120 < 6,144) and 7 trims to 4.
        //    - Unrooting back to live == 0 trims remaining chunks cleanly down to 1 chunk.
        for live in [HEAP_CHUNK + 64, 1_365] {
            let holder = make_live_holder(&mut vm, live);
            vm.push(Value::Obj(holder));
            assert_eq!(vm.heap.chunk_count(), 2);

            while vm.heap.chunk_count() < 3 {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            vm.gc_collect_full();
            assert_eq!(
                vm.heap.chunk_count(),
                2,
                "3-chunk spike over {live}-object live set should trim trailing empty chunk back to 2"
            );
            vm.pop();
            vm.gc_collect_full();
            assert_eq!(vm.heap.chunk_count(), 1);
        }

        for (live, live_chunks, keep_chunks, trim_chunks) in [
            (1_366usize, 2usize, 3usize, 4usize),
            (2_731, 3, 4, 5),
            (4_096, 4, 6, 7),
        ] {
            let bigger_holder = make_live_holder(&mut vm, live);
            vm.push(Value::Obj(bigger_holder));
            assert_eq!(vm.heap.chunk_count(), live_chunks);
            while vm.heap.chunk_count() < keep_chunks {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            vm.gc_collect_full();
            assert_eq!(
                vm.heap.chunk_count(),
                keep_chunks,
                "{keep_chunks}-chunk heap for {live}-object live set must stay untrimmed by 1.5x Full hysteresis"
            );
            while vm.heap.chunk_count() < trim_chunks {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            vm.gc_collect_full();
            assert_eq!(
                vm.heap.chunk_count(),
                live_chunks,
                "{trim_chunks}-chunk spike over {live}-object live set should trim trailing empty chunks back to {live_chunks}"
            );
            vm.pop();
            vm.gc_collect_full();
            assert_eq!(
                vm.heap.chunk_count(),
                1,
                "heap trims down to 1 chunk on Full GC after unrooting {live}-object live set"
            );
        }
    }

    #[test]
    fn moderate_spike_pinned_tail_rebuilds_free_list_lowest_first_and_reclaims_on_unpin() {
        let mut vm = test_vm();
        let base = vm.heap.base.get().len();
        let chunk_of = |id: Id| (id as usize - base) / HEAP_CHUNK;
        for _ in 0..(HEAP_CHUNK * 12) {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let tail = vm.alloc(Obj::new(None, Kind::Ordinary));
        let peak_chunks = vm.heap.chunk_count();
        assert!((12..130).contains(&peak_chunks));
        assert_eq!(chunk_of(tail), 12);
        vm.push(Value::Obj(tail));

        // Cycle 1 (`Full`): even with a tail root pinned after a moderate burst, `gc_sparse()` rebuilds `free` descending.
        vm.gc_collect_full();
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        assert_eq!(vm.heap.len(), tail as usize + 1);
        assert_eq!(vm.heap.chunk_count(), peak_chunks);
        assert!(vm.gc.free.is_sorted_by(|a, b| a > b));
        assert!(!vm.gc_sparse_for(GcShrinkMode::Full));

        // Cycle 2 (`Full`, 0 allocs): pinned-tail guard skips redundant `Trim` so `free` stays descending (0 oscillation).
        vm.gc_collect_full();
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        assert!(!vm.gc_sparse_for(GcShrinkMode::Full));
        assert!(vm.gc.free.is_sorted_by(|a, b| a > b));
        let after_idle = vm.alloc(Obj::new(None, Kind::Ordinary));
        assert_eq!(chunk_of(after_idle), 0);

        // Cycle 3 (moderate churn within chunk 0): `gc_sparse_for(Full)` stays false and next root lands in chunk 0.
        for _ in 0..512 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        vm.gc_collect_full();
        assert!(!vm.gc_sparse_for(GcShrinkMode::Full));
        let new_root = vm.alloc(Obj::new(None, Kind::Ordinary));
        assert_eq!(chunk_of(new_root), 0);
        vm.push(Value::Obj(new_root));

        // Cycle 4 (moderate churn < 2 * HEAP_CHUNK): `gc_sparse_for(Full)` stays false and allocs stay low, not chunk 12.
        for _ in 0..(HEAP_CHUNK + 128) {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        vm.gc_collect_full();
        assert!(!vm.gc_sparse_for(GcShrinkMode::Full));
        let after_churn = vm.alloc(Obj::new(None, Kind::Ordinary));
        assert!(chunk_of(after_churn) < 2);

        // Once `tail` is unpinned (keeping only `new_root` in chunk 0), the next `Full` cycle reclaims trailing chunks.
        vm.pop(); // new_root
        vm.pop(); // tail
        vm.push(Value::Obj(new_root));
        vm.gc_collect_full();
        assert_eq!(vm.heap.len(), new_root as usize + 1);
        assert_eq!(vm.heap.chunk_count(), 1);
        vm.pop();
    }

    #[test]
    fn gc_sparse_floor_is_scoped_by_shrink_mode_and_upgrades_monotonically() {
        // 1. Compute-paced cycles (`FLOOR` = 65,536, 2x headroom = 131,072 = 128 chunks) are unchanged in object count:
        //    - With live == 0: 128 chunks stays untrimmed (131,072 > 130,048), 129 trims to 1 (131,072 <= 131,072).
        //    - With live == 1: 129 chunks stays untrimmed (131,073 > 131,072), 130 trims to 1 (131,073 <= 132,096).
        let mut vm = test_vm();
        while vm.heap.chunk_count() < 128 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        assert_eq!(vm.heap.chunk_count(), 128);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        finish_cycle(&mut vm);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        assert_eq!(
            vm.heap.chunk_count(),
            128,
            "Compute cycle at 128 chunks (< 129 at live == 0) must not trigger Trim"
        );
        assert!(!vm.gc_sparse_for(GcShrinkMode::Compute));
        assert!(vm.gc.free.is_sorted());

        while vm.heap.chunk_count() < 129 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        finish_cycle(&mut vm);
        assert_eq!(
            vm.heap.chunk_count(),
            1,
            "Compute cycle at 129 chunks (live == 0) must trim to 1 chunk"
        );

        let compute_anchor = vm.alloc(Obj::new(None, Kind::Ordinary));
        vm.push(Value::Obj(compute_anchor));
        while vm.heap.chunk_count() < 129 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        finish_cycle(&mut vm);
        assert_eq!(
            vm.heap.chunk_count(),
            129,
            "Compute cycle at 129 chunks (live == 1) must stay untrimmed"
        );
        while vm.heap.chunk_count() < 130 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        finish_cycle(&mut vm);
        assert_eq!(
            vm.heap.chunk_count(),
            1,
            "Compute cycle at 130 chunks (live == 1) must trim to 1 chunk"
        );
        vm.pop();
        vm.gc_collect_full();
        assert_eq!(vm.heap.chunk_count(), 1);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);

        // 2. `Idle` cycles (`live + max(live, IDLE_ROOM) + HEAP_CHUNK`):
        //    - With live == 0: 9 chunks stays untrimmed (9,216 > 8,192), 10 trims to 1 (9,216 <= 9,216).
        //    - With live == 1..=1,024: up to 10 chunks stays untrimmed (9,217..=10,240 > 9,216) so steady `IDLE_ROOM`
        //      interactive renders never thrash chunks, while an 11-chunk spike trims cleanly to 1 (<= 10,240).
        while vm.heap.chunk_count() < 9 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        vm.gc.shrink_mode.upgrade(GcShrinkMode::Idle);
        finish_cycle(&mut vm);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        assert_eq!(
            vm.heap.chunk_count(),
            9,
            "Idle cycle with live == 0 must leave 9 chunks untrimmed"
        );

        while vm.heap.chunk_count() < 10 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        vm.gc.shrink_mode.upgrade(GcShrinkMode::Idle);
        finish_cycle(&mut vm);
        assert_eq!(
            vm.heap.chunk_count(),
            1,
            "Idle cycle with live == 0 must trim 10 chunks down to 1"
        );

        let anchor = vm.alloc(Obj::new(None, Kind::Ordinary));
        vm.push(Value::Obj(anchor));

        // Steady host-wait `gc_idle()` cycles at live == 1 allocating `IDLE_ROOM` (8,192)
        // transient objects settle at 9 chunks (and up to 10 chunks untrimmed) with zero chunk thrashing.
        if !stress() {
            for _ in 0..4 {
                for _ in 0..IDLE_ROOM {
                    vm.alloc(Obj::new(None, Kind::Ordinary));
                }
                assert_eq!(vm.heap.chunk_count(), 9);
                vm.gc_idle();
                assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
                assert_eq!(
                    vm.heap.chunk_count(),
                    9,
                    "steady IDLE_ROOM gc_idle() cycles at live == 1 must keep 9 chunks without thrashing"
                );
            }
            // `gc_live_exit()` triggers at `LIVE_EXIT_ROOM` (`HEAP_CHUNK`) under `LiveExit`
            // (`live + max(live, LIVE_EXIT_ROOM) + HEAP_CHUNK`): steady `2 * HEAP_CHUNK` cycles at
            // live == 1 keep 3 chunks with zero chunk thrashing and no string padding.
            vm.gc_collect_full();
            assert_eq!(vm.heap.chunk_count(), 1);
            for _ in 0..4 {
                let before = vm.gc_used();
                for _ in 0..(2 * HEAP_CHUNK) {
                    vm.alloc(Obj::new(None, Kind::Ordinary));
                }
                assert_eq!(vm.heap.chunk_count(), 3);
                vm.gc_live_exit(before);
                let mut steps = 0;
                while vm.gc.phase != Phase::Idle {
                    let u = vm.gc_used();
                    vm.gc_live_exit(u);
                    steps += 1;
                    assert!(steps < 1_000, "gc_live_exit did not converge to Idle");
                }
                assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
                assert_eq!(
                    vm.heap.chunk_count(),
                    3,
                    "steady 2-chunk-headroom gc_live_exit() cycles at live == 1 must keep 3 chunks without thrashing"
                );
            }
        } else {
            while vm.heap.chunk_count() < 10 {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            vm.gc.shrink_mode.upgrade(GcShrinkMode::Idle);
            finish_cycle(&mut vm);
            assert_eq!(
                vm.heap.chunk_count(),
                10,
                "Idle cycle with live == 1 must leave 10 chunks untrimmed"
            );
        }

        // `LiveExit` boundary at live == 1: 3 chunks stays untrimmed (2,049 > 2,048), while 4
        // chunks trims down to 2 chunks (retaining one full `HEAP_CHUNK` of reusable headroom).
        vm.gc_collect_full();
        while vm.heap.chunk_count() < 3 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        vm.gc.shrink_mode.upgrade(GcShrinkMode::LiveExit);
        finish_cycle(&mut vm);
        assert_eq!(
            vm.heap.chunk_count(),
            3,
            "LiveExit cycle with live == 1 must leave 3 chunks untrimmed"
        );
        while vm.heap.chunk_count() < 4 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        vm.gc.shrink_mode.upgrade(GcShrinkMode::LiveExit);
        finish_cycle(&mut vm);
        assert_eq!(
            vm.heap.chunk_count(),
            2,
            "LiveExit cycle with live == 1 must trim 4 chunks down to 2 (keeping 1-chunk headroom)"
        );

        // An 11-chunk transient spike over live == 1 trims cleanly to 1 chunk on `gc_idle()`.
        while vm.heap.chunk_count() < 11 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        assert_eq!(vm.heap.chunk_count(), 11);
        if !stress() {
            vm.gc_idle();
        } else {
            vm.gc.shrink_mode.upgrade(GcShrinkMode::Idle);
            finish_cycle(&mut vm);
        }
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        assert_eq!(vm.heap.chunk_count(), 1);

        // `gc_live_exit` upgrades to `LiveExit` and trims an 11-chunk burst incrementally down to
        // 2 chunks (retaining `live + HEAP_CHUNK` headroom so subsequent turns never thrash).
        if !stress() {
            let before = vm.gc_used();
            while vm.heap.chunk_count() < 11 {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            assert_eq!(vm.heap.chunk_count(), 11);
            vm.gc_live_exit(before);
            assert!(vm.gc.phase != Phase::Idle);
            assert_eq!(vm.gc.shrink_mode, GcShrinkMode::LiveExit);
            let mut steps = 0;
            while vm.gc.phase != Phase::Idle {
                let u = vm.gc_used();
                vm.gc_live_exit(u);
                steps += 1;
                assert!(steps < 1_000, "gc_live_exit did not converge to Idle");
            }
            assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
            assert_eq!(vm.heap.chunk_count(), 2);
            vm.gc_collect_full();
            assert_eq!(vm.heap.chunk_count(), 1);
        }

        // Exact `Idle` boundaries across live == 1,024 (1 chunk), 4,096 (4 chunks), and 8,192 (8 chunks):
        // Steady `IDLE_ROOM` (8,192) transient renders stay at `live_chunks + 8` chunks (and `live_chunks + 9` stays
        // untrimmed via the +1-chunk margin), while a `live_chunks + 10`-chunk spike trims cleanly down to `live_chunks`.
        for (target_live, live_chunks) in [
            (HEAP_CHUNK, 1usize),
            (4 * HEAP_CHUNK, 4),
            (8 * HEAP_CHUNK, 8),
        ] {
            let steady_chunks = live_chunks + IDLE_ROOM / HEAP_CHUNK;
            let margin_chunks = steady_chunks + 1;
            let spike_chunks = margin_chunks + 1;
            let base_live = vm
                .heap
                .len()
                .saturating_sub(vm.gc.free_len())
                .saturating_sub(vm.heap.base.get().len());
            let mut fill = Vec::with_capacity(target_live.saturating_sub(base_live + 1));
            for _ in 0..target_live.saturating_sub(base_live + 1) {
                fill.push(Slot::pack(Value::Obj(
                    vm.alloc(Obj::new(None, Kind::Ordinary)),
                )));
            }
            let holder = vm.alloc(Obj::new(None, Kind::Array(fill)));
            vm.push(Value::Obj(holder));
            assert_eq!(vm.heap.chunk_count(), live_chunks);
            if !stress() {
                for _ in 0..4 {
                    for _ in 0..IDLE_ROOM {
                        vm.alloc(Obj::new(None, Kind::Ordinary));
                    }
                    assert_eq!(vm.heap.chunk_count(), steady_chunks);
                    vm.gc_idle();
                    assert_eq!(
                        vm.heap.chunk_count(),
                        steady_chunks,
                        "steady IDLE_ROOM gc_idle() cycles at live == {target_live} must keep {steady_chunks} chunks without thrashing"
                    );
                }
            } else {
                while vm.heap.chunk_count() < margin_chunks {
                    vm.alloc(Obj::new(None, Kind::Ordinary));
                }
                vm.gc.shrink_mode.upgrade(GcShrinkMode::Idle);
                finish_cycle(&mut vm);
                assert_eq!(
                    vm.heap.chunk_count(),
                    margin_chunks,
                    "Idle cycle with live == {target_live} must keep {margin_chunks} chunks untrimmed"
                );
            }
            while vm.heap.chunk_count() < spike_chunks {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            if !stress() {
                vm.gc_idle();
            } else {
                vm.gc.shrink_mode.upgrade(GcShrinkMode::Idle);
                finish_cycle(&mut vm);
            }
            assert_eq!(
                vm.heap.chunk_count(),
                live_chunks,
                "Idle cycle with live == {target_live} must trim {spike_chunks} chunks down to {live_chunks}"
            );
            vm.pop(); // holder
            vm.gc_collect_full();
        }

        // 3. Monotonic mid-cycle upgrade: `Compute` -> `Idle` -> `LiveExit` -> `Full` never
        //    downgrades, and calling `gc_collect_full()` during an in-progress `Compute` cycle
        //    trims a 2-chunk heap (live == 1) to 1 chunk.
        let mut m = GcShrinkMode::Compute;
        m.upgrade(GcShrinkMode::Idle);
        assert_eq!(m, GcShrinkMode::Idle);
        m.upgrade(GcShrinkMode::Compute);
        assert_eq!(m, GcShrinkMode::Idle);
        m.upgrade(GcShrinkMode::LiveExit);
        assert_eq!(m, GcShrinkMode::LiveExit);
        m.upgrade(GcShrinkMode::Idle);
        assert_eq!(m, GcShrinkMode::LiveExit);
        m.upgrade(GcShrinkMode::Full);
        assert_eq!(m, GcShrinkMode::Full);
        m.upgrade(GcShrinkMode::LiveExit);
        assert_eq!(m, GcShrinkMode::Full);

        // Below-threshold no-op `gc_idle()` / `gc_live_exit()` must leave `shrink_mode` at `Compute`.
        assert!(vm.gc.phase == Phase::Idle);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        vm.gc_idle();
        assert!(vm.gc.phase == Phase::Idle);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        let quiet = vm.gc_used();
        vm.gc_live_exit(quiet);
        assert!(vm.gc.phase == Phase::Idle);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);

        // Single-cycle `Compute -> Idle` mid-cycle upgrade (not masked by `gc_collect_full`'s second cycle).
        while vm.heap.chunk_count() < 11 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        vm.gc_start_for_test();
        assert!(vm.gc.phase != Phase::Idle);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        if !stress() {
            vm.gc_idle();
        } else {
            vm.gc.shrink_mode.upgrade(GcShrinkMode::Idle);
            finish_cycle(&mut vm);
        }
        assert!(vm.gc.phase == Phase::Idle);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        assert_eq!(
            vm.heap.chunk_count(),
            1,
            "single-cycle mid-cycle Compute -> Idle upgrade must trim 11 chunks (live == 1) to 1"
        );

        // Late upgrade after `Compute` skipped object `Trim` and yielded inside `AuxTrim`.
        while vm.heap.chunk_count() < 11 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        for i in 0..16_000 {
            vm.atoms.alloc(format!("aux_late_upgrade_{i}"));
        }
        vm.gc_start_for_test();
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        let mut guard = 0usize;
        while vm.atoms.gc.aux_trim.is_none() {
            let b = if vm.gc.phase == Phase::Sweep {
                1024
            } else {
                MAX_WORK
            };
            step(&mut vm, b);
            guard += 1;
            assert!(
                guard < 20_000 && vm.gc.phase != Phase::Idle,
                "expected Compute cycle to yield inside AuxTrim before reaching Idle"
            );
        }
        assert!(
            vm.gc.trim.is_none(),
            "Compute mode must have skipped object Trim at 11 chunks"
        );
        assert_eq!(vm.heap.chunk_count(), 11);
        if !stress() {
            vm.gc_idle();
        } else {
            vm.gc.shrink_mode.upgrade(GcShrinkMode::Idle);
            finish_cycle(&mut vm);
        }
        assert!(vm.gc.phase == Phase::Idle);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        assert!(vm.atoms.gc.aux_trim.is_none());
        assert_eq!(
            vm.heap.chunk_count(),
            1,
            "late Compute -> Idle upgrade inside AuxTrim must recheck gc_sparse and trim 11 chunks to 1"
        );

        // Same late `AuxTrim` upgrade with a pinned tail object + pinned grow buffers terminates in one cycle.
        let pa = vm.atoms.alloc("a".repeat(40));
        let pb = vm.atoms.alloc("b".repeat(40));
        let mut grows = Vec::with_capacity(GROW_SHRINK_FLOOR + 8);
        for _ in 0..(GROW_SHRINK_FLOOR + 8) {
            grows.push(Slot::pack(Value::Str(vm.atoms.concat(&[pa, pb]))));
        }
        let grow_holder = vm.alloc(Obj::new(None, Kind::Array(grows)));
        vm.push(Value::Obj(grow_holder));
        while vm.heap.chunk_count() < 11 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let tail = vm.alloc(Obj::new(None, Kind::Ordinary));
        vm.push(Value::Obj(tail));
        for i in 0..12_000 {
            vm.atoms.alloc(format!("aux_pinned_tail_{i}"));
        }
        vm.gc_start_for_test();
        let mut guard = 0usize;
        while vm.atoms.gc.aux_trim.is_none() {
            let b = if vm.gc.phase == Phase::Sweep {
                1024
            } else {
                MAX_WORK
            };
            step(&mut vm, b);
            guard += 1;
            assert!(
                guard < 20_000 && vm.gc.phase != Phase::Idle,
                "expected Compute cycle with pinned tail to enter AuxTrim"
            );
        }
        vm.gc.shrink_mode.upgrade(GcShrinkMode::Idle);
        let mut finish_steps = 0usize;
        while vm.gc.phase != Phase::Idle {
            step(&mut vm, 2048);
            finish_steps += 1;
            assert!(
                finish_steps < 20_000,
                "post-AuxTrim Trim with pinned tail and grow buffers must terminate without looping"
            );
        }
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        assert!(vm.gc.free.is_sorted_by(|a, b| a > b));
        assert!(!vm.gc_sparse_for(GcShrinkMode::Idle));
        vm.pop(); // tail
        vm.pop(); // grow_holder
        vm.gc_collect_full();
        assert_eq!(vm.heap.chunk_count(), 1);

        // Mid-cycle `gc_collect_full()` upgrades `Compute -> Full` and trims a 2-chunk heap (live == 1) to 1 chunk.
        while vm.heap.chunk_count() < 2 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        vm.gc_start_for_test();
        assert!(vm.gc.phase != Phase::Idle);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        vm.gc_collect_full();
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        assert_eq!(
            vm.heap.chunk_count(),
            1,
            "mid-cycle gc_collect_full must upgrade Compute -> Full and trim 2 chunks (live == 1) to 1"
        );
        vm.pop();
    }

    #[test]
    fn idle_two_frame_render_with_aux_slots_does_not_thrash_chunks() {
        let mut vm = test_vm();
        let base_live = vm
            .heap
            .len()
            .saturating_sub(vm.gc.free_len())
            .saturating_sub(vm.heap.base.get().len());
        let live_objs = 15 * HEAP_CHUNK; // 15,360 live objects (15 full chunks)
        let aux_strs = 2 * HEAP_CHUNK; // 2,048 live strings pushing `gc.live / 2 > IDLE_ROOM`

        let mut keep = Vec::with_capacity(live_objs.saturating_sub(base_live + 1) + aux_strs);
        for _ in 0..live_objs.saturating_sub(base_live + 1) {
            keep.push(Slot::pack(Value::Obj(
                vm.alloc(Obj::new(None, Kind::Ordinary)),
            )));
        }
        for i in 0..aux_strs {
            keep.push(Slot::pack(Value::Str(
                vm.atoms.alloc(format!("aux_live_{i}")),
            )));
        }
        let holder = vm.alloc(Obj::new(None, Kind::Array(keep)));
        vm.push(Value::Obj(holder));
        vm.gc_collect_full();
        assert_eq!(vm.heap.chunk_count(), 15);
        assert!(vm.gc.live / 2 > IDLE_ROOM);

        if !stress() {
            // Two frames of 8,192 transient objects cross `gc.live / 2` on frame 2 at 31 chunks
            // (31,744 objects). The +HEAP_CHUNK Idle margin keeps 31 chunks steady across repeated
            // 2-frame cycles without trimming and reallocating 16 chunks every other frame.
            for _ in 0..4 {
                for _ in 0..IDLE_ROOM {
                    vm.alloc(Obj::new(None, Kind::Ordinary));
                }
                vm.gc_idle(); // Frame 1 stays below `gc.live / 2`.
                for _ in 0..IDLE_ROOM {
                    vm.alloc(Obj::new(None, Kind::Ordinary));
                }
                assert_eq!(vm.heap.chunk_count(), 31);
                vm.gc_idle(); // Frame 2 collects in Idle mode without trimming the 16 transient chunks.
                assert_eq!(
                    vm.heap.chunk_count(),
                    31,
                    "2-frame 8,192-obj render over 15,360 live objects + 2,048 aux slots must keep 31 chunks without thrashing"
                );
            }
        } else {
            while vm.heap.chunk_count() < 31 {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            vm.gc.shrink_mode.upgrade(GcShrinkMode::Idle);
            finish_cycle(&mut vm);
            assert_eq!(
                vm.heap.chunk_count(),
                31,
                "Idle cycle over 15,360 live objects must keep 31 chunks untrimmed"
            );
        }

        // A 32-chunk spike exceeds `live + max(live, IDLE_ROOM) + HEAP_CHUNK` (31,744 <= 31 * 1,024)
        // and trims cleanly back down to the 15 live chunks on Idle.
        while vm.heap.chunk_count() < 32 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        if !stress() {
            vm.gc_idle();
        } else {
            vm.gc.shrink_mode.upgrade(GcShrinkMode::Idle);
            finish_cycle(&mut vm);
        }
        assert_eq!(
            vm.heap.chunk_count(),
            15,
            "32-chunk spike over 15,360 live objects must trim back to 15 chunks on Idle"
        );

        vm.pop(); // holder
        vm.gc_collect_full();
        assert_eq!(vm.heap.chunk_count(), 1);
    }

    #[test]
    fn full_gc_lowers_aux_shrink_floor_and_pinned_tails_never_oscillate() {
        let mut vm = test_vm();
        let base = vm.snapshot_base;

        // 1. Spike objects (10 chunks), cells, strings, and atoms above `ARENA_SHRINK_FLOOR` (4,096).
        for i in 0..10_000 {
            vm.gc_new_cell();
            vm.atoms.intern(&format!("full_aux_atom_{i}"));
            vm.atoms.alloc(format!("full_aux_str_{i}"));
        }
        while vm.heap.chunk_count() < 10 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let peak_cells_cap = vm.cells.capacity();
        let peak_bufs_cap = vm.atoms.bufs.capacity();
        let peak_atoms_cap = vm.atoms.atom_str.capacity();
        assert!(peak_cells_cap > ARENA_SHRINK_FLOOR);
        assert!(peak_bufs_cap > ARENA_SHRINK_FLOOR);
        assert!(peak_atoms_cap > ARENA_SHRINK_FLOOR);

        // Compute and Idle cycles keep `ARENA_SHRINK_FLOOR` (4,096) on auxiliary and heap mark/free vectors.
        finish_cycle(&mut vm);
        assert_eq!(vm.cells.len(), base.cells);
        assert_eq!(vm.atoms.bufs_len(), base.bufs);
        assert_eq!(vm.atoms.atoms_len(), base.atoms);
        assert!(vm.cells.capacity() >= ARENA_SHRINK_FLOOR && vm.cells.capacity() < peak_cells_cap);
        assert!(
            vm.atoms.bufs.capacity() >= ARENA_SHRINK_FLOOR
                && vm.atoms.bufs.capacity() < peak_bufs_cap
        );
        assert!(
            vm.atoms.atom_str.capacity() >= ARENA_SHRINK_FLOOR
                && vm.atoms.atom_str.capacity() < peak_atoms_cap
        );

        let peak_color_cap = vm.heap.marks.color.capacity();
        let peak_free_cap = vm.gc.free.capacity();
        assert!(peak_color_cap > ARENA_SHRINK_FLOOR);
        assert!(peak_free_cap > ARENA_SHRINK_FLOOR);
        vm.gc.shrink_mode.upgrade(GcShrinkMode::Idle);
        finish_cycle(&mut vm);
        assert_eq!(vm.heap.chunk_count(), 1);
        assert!(vm.cells.capacity() >= ARENA_SHRINK_FLOOR && vm.cells.capacity() < peak_cells_cap);
        assert!(
            vm.atoms.bufs.capacity() >= ARENA_SHRINK_FLOOR
                && vm.atoms.bufs.capacity() < peak_bufs_cap
        );
        assert!(
            vm.atoms.atom_str.capacity() >= ARENA_SHRINK_FLOOR
                && vm.atoms.atom_str.capacity() < peak_atoms_cap
        );
        assert!(
            vm.heap.marks.color.capacity() >= ARENA_SHRINK_FLOOR
                && vm.heap.marks.color.capacity() < peak_color_cap
        );
        assert!(
            vm.gc.free.capacity() >= ARENA_SHRINK_FLOOR && vm.gc.free.capacity() < peak_free_cap
        );

        // Explicit `Full` GC directly at `chunks == 1` (no 2-chunk re-spike) lowers auxiliary arenas AND
        // `heap.marks.color` / `gc.free` down to `FULL_AUX_SHRINK_FLOOR` (64).
        let bufs_target = shrink_vec_target(base.bufs, FULL_AUX_SHRINK_FLOOR);
        let atoms_target = shrink_vec_target(base.atoms, FULL_AUX_SHRINK_FLOOR);
        let cells_target = shrink_vec_target(base.cells, FULL_AUX_SHRINK_FLOOR);
        let cell_color_target = shrink_color_target(base.cells, FULL_AUX_SHRINK_FLOOR);
        let buf_color_target = shrink_color_target(vm.atoms.bufs.len(), FULL_AUX_SHRINK_FLOOR);
        let heap_target = shrink_color_target(base.heap, FULL_AUX_SHRINK_FLOOR);
        assert!(bufs_target < ARENA_SHRINK_FLOOR);
        assert!(atoms_target < ARENA_SHRINK_FLOOR);
        assert!(cells_target <= FULL_AUX_SHRINK_FLOOR);
        assert!(heap_target < ARENA_SHRINK_FLOOR);

        vm.gc_collect_full();
        assert_eq!(vm.heap.chunk_count(), 1);
        assert!(vm.cells.capacity() <= cells_target);
        assert!(vm.gc.cell_color.capacity() <= cell_color_target);
        assert!(vm.gc.cell_free.capacity() <= FULL_AUX_SHRINK_FLOOR);
        assert!(vm.atoms.bufs.capacity() <= bufs_target);
        assert!(vm.atoms.gc.color.capacity() <= buf_color_target);
        assert!(vm.atoms.gc.free.capacity() <= FULL_AUX_SHRINK_FLOOR);
        assert!(vm.atoms.atom_str.capacity() <= atoms_target);
        assert!(vm.atoms.atom_index.capacity() <= atoms_target);
        assert!(vm.atoms.gc.atom_free.capacity() <= FULL_AUX_SHRINK_FLOOR);
        assert!(vm.heap.marks.color.capacity() <= heap_target);
        assert!(vm.gc.free.capacity() <= FULL_AUX_SHRINK_FLOOR);

        // Repeating `gc_collect_full()` settles with zero oscillation.
        vm.gc.shrink_mode.upgrade(GcShrinkMode::Full);
        assert!(!vm.needs_aux_trim());
        vm.gc.shrink_mode = GcShrinkMode::Compute;
        vm.gc_collect_full();
        assert!(vm.cells.capacity() <= cells_target);
        assert!(vm.atoms.bufs.capacity() <= bufs_target);
        assert!(vm.atoms.atom_str.capacity() <= atoms_target);

        // 2. Pinned tails at the tightened 2-chunk `Full` floor and above `FULL_AUX_SHRINK_FLOOR`
        //    must not oscillate across repeated `gc_collect_full()` calls, and must reclaim once unpinned.
        while vm.heap.chunk_count() < 2 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let tail_obj = vm.alloc(Obj::new(None, Kind::Ordinary));
        vm.push(Value::Obj(tail_obj));

        for i in 0..2_000 {
            vm.gc_new_cell();
            vm.atoms.alloc(format!("pin_str_{i}"));
            vm.atoms.intern(&format!("pin_atom_{i}"));
        }
        let tail_cell = vm.gc_new_cell() as u32;
        vm.cells[tail_cell as usize] = Slot::num(42.0);
        vm.stack.push(Slot(tail_cell as u64));
        let tail_str = vm.atoms.alloc("pinned_tail_str".to_owned());
        vm.push(Value::Str(tail_str));
        let tail_atom = vm.atoms.intern("pinned_tail_atom");
        vm.global_map.insert(tail_atom, Value::Num(1.0));

        // Cycle 1: reverses `gc.free` to descending; pinned aux tails stay intact.
        vm.gc_collect_full();
        assert_eq!(vm.heap.chunk_count(), 2);
        assert!(vm.gc.free.is_sorted_by(|a, b| a > b));
        assert!(!vm.gc_sparse_for(GcShrinkMode::Full));
        let settled_free = vm.gc.free.clone();
        let settled_caps = (
            vm.cells.capacity(),
            vm.atoms.bufs.capacity(),
            vm.atoms.atom_str.capacity(),
        );

        // Repeated `gc_collect_full()` calls must not flip `gc.free` or re-enter `Trim` / `AuxTrim`.
        for _ in 0..3 {
            vm.gc.shrink_mode.upgrade(GcShrinkMode::Full);
            assert!(!vm.needs_aux_trim());
            vm.gc.shrink_mode = GcShrinkMode::Compute;
            vm.gc_collect_full();
            assert_eq!(vm.gc.free, settled_free);
            assert!(vm.gc.free.is_sorted_by(|a, b| a > b));
            assert!(!vm.gc_sparse_for(GcShrinkMode::Full));
            assert_eq!(
                (
                    vm.cells.capacity(),
                    vm.atoms.bufs.capacity(),
                    vm.atoms.atom_str.capacity(),
                ),
                settled_caps
            );
        }

        // Unpin everything: next `gc_collect_full()` reclaims back to 1 chunk and `FULL_AUX_SHRINK_FLOOR`.
        vm.global_map.remove(&tail_atom);
        vm.stack.pop(); // tail_str
        vm.stack.pop(); // tail_cell
        vm.stack.pop(); // tail_obj
        vm.gc_collect_full();
        assert_eq!(vm.heap.chunk_count(), 1);
        assert_eq!(vm.cells.len(), base.cells);
        assert_eq!(vm.atoms.bufs_len(), base.bufs);
        assert_eq!(vm.atoms.atoms_len(), base.atoms);
        assert!(vm.cells.capacity() <= cells_target);
        assert!(vm.atoms.bufs.capacity() <= bufs_target);
        assert!(vm.atoms.atom_str.capacity() <= atoms_target);
        assert!(vm.heap.marks.color.capacity() <= heap_target);
        assert!(vm.gc.free.capacity() <= FULL_AUX_SHRINK_FLOOR);

        // 3. Late `Compute -> Full` upgrade while yielded mid-`AuxTrim::Shrink` (after earlier indices already
        //    shrank to `ARENA_SHRINK_FLOOR`): `gc_collect_full()` trims 2 chunks to 1 and lowers every auxiliary
        //    and heap mark/free vector to `FULL_AUX_SHRINK_FLOOR`.
        let anchor = vm.alloc(Obj::new(None, Kind::Ordinary));
        vm.push(Value::Obj(anchor));
        while vm.heap.chunk_count() < 2 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        for i in 0..16_000 {
            vm.atoms.alloc(format!("mid_shrink_str_{i}"));
            vm.atoms.intern(&format!("mid_shrink_atom_{i}"));
            vm.gc_new_cell();
        }
        vm.gc_start_for_test();
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        let mut guard = 0usize;
        while !matches!(
            vm.atoms.gc.aux_trim.as_deref(),
            Some(AuxTrim::Shrink(k)) if *k >= 1
        ) {
            let b = if vm.gc.phase == Phase::Sweep {
                1024
            } else {
                MAX_WORK
            };
            step(&mut vm, b);
            guard += 1;
            assert!(
                guard < 40_000 && vm.gc.phase != Phase::Idle,
                "expected Compute cycle to yield inside AuxTrim::Shrink(k >= 1)"
            );
        }
        assert!(vm.gc.trim.is_none());
        assert_eq!(vm.heap.chunk_count(), 2);
        assert!(vm.atoms.bufs.capacity() >= ARENA_SHRINK_FLOOR);

        vm.gc_collect_full();
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        assert_eq!(vm.heap.chunk_count(), 1);
        assert!(vm.atoms.bufs.capacity() <= bufs_target);
        assert!(vm.atoms.atom_str.capacity() <= atoms_target);
        assert!(vm.cells.capacity() <= cells_target);
        assert!(
            vm.heap.marks.color.capacity()
                <= shrink_color_target(base.heap + 1, FULL_AUX_SHRINK_FLOOR)
        );
        assert!(vm.gc.free.capacity() <= FULL_AUX_SHRINK_FLOOR);
        vm.pop(); // anchor
    }

    #[cfg(feature = "compiler")]
    const CODE: &str = "return 1";

    /// A VM as a run of `CODE` starts, which a snapshot of it restores into.
    #[cfg(feature = "compiler")]
    fn program_vm() -> (Vm, String) {
        let mut atoms = Strings::fresh();
        let Ok(program) = crate::run::compile(CODE, false, &mut atoms, CODE.len()) else {
            panic!("compiles");
        };
        let mut vm = Vm::new(RunHost::bare(), Limits::default(), atoms);
        vm.setup();
        crate::builtins::ensure_program(&mut vm, &program);
        crate::host::install(&mut vm, &program.globals);
        vm.snapshot_base = Base::of(&vm);
        (vm, crate::snapshot::bytecode_hash(&program))
    }

    /// 100 small arrays `[i]` in an array on the stack, then a spike that dies; steps until the trim has freed some
    /// chunks and has more to free.
    #[cfg(feature = "compiler")]
    fn trimming() -> (Vm, String) {
        let (mut vm, hash) = program_vm();
        let items = (0..100)
            .map(|i| {
                Slot::pack(Value::Obj(
                    vm.alloc(Obj::new(None, Kind::Array(vec![Slot::num(i as f64)]))),
                ))
            })
            .collect();
        let holder = vm.alloc(Obj::new(None, Kind::Array(items)));
        vm.push(Value::Obj(holder));
        for _ in 0..SPIKE {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let chunks = vm.heap.chunk_count();
        while vm.gc.trim.is_none() || vm.heap.chunk_count() == chunks {
            vm.gc.debt = MAX_WORK;
            vm.gc_step();
        }
        assert!(vm.gc.trim.is_some() && vm.heap.chunk_count() > 1);
        (vm, hash)
    }

    /// The 100 arrays `trimming` keeps are there, each with its number.
    #[cfg(feature = "compiler")]
    fn kept(vm: &Vm) -> bool {
        let Some(Value::Obj(holder)) = vm.stack.last().map(|s| s.get()) else {
            return false;
        };
        let Kind::Array(items) = &vm.heap[holder as usize].kind else {
            return false;
        };
        items.len() == 100
            && items.iter().enumerate().all(|(i, v)| match v.get() {
                Value::Obj(id) => matches!(
                    &vm.heap[id as usize].kind,
                    Kind::Array(n) if n.len() == 1 && matches!(n[0].get(), Value::Num(x) if x == i as f64)
                ),
                _ => false,
            })
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn a_trim_step_frees_a_few_chunks_while_the_program_allocates() {
        let (mut vm, _) = trimming();
        let mut made = std::collections::HashSet::new();
        while vm.gc.trim.is_some() {
            for _ in 0..STEP {
                let id = vm.alloc(Obj::new(None, Kind::Array(vec![Slot::num(-1.0)])));
                assert!(made.insert(id), "slot {id} given out twice");
                vm.push(Value::Obj(id));
            }
            let chunks = vm.heap.chunk_count();
            vm.gc.debt = MAX_WORK;
            vm.gc_step();
            assert!(chunks - vm.heap.chunk_count() <= TRIM_CHUNKS);
        }
        assert!(vm.gc.phase == Phase::Idle);
        assert!(made.iter().all(|&id| (id as usize) < vm.heap.len()));
        let mut stack = vm.stack.len();
        while stack > 0 && matches!(vm.stack[stack - 1].get(), Value::Obj(id) if made.contains(&id))
        {
            stack -= 1;
        }
        assert_eq!(vm.stack.len() - stack, made.len());
        vm.stack.truncate(stack);
        assert!(kept(&vm));
        // What it made took the lowest slots, below the holder's array and the run at the end it freed.
        assert!(vm.heap.len() <= vm.snapshot_base.heap + 101 + made.len());
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn a_run_saved_while_it_trims_resumes() {
        let (mut vm, hash) = trimming();
        let saved = crate::snapshot::capture(
            &vm,
            &crate::snapshot::Capture {
                code: CODE,
                typescript: false,
                active: std::time::Duration::ZERO,
                carried: Default::default(),
            },
        );
        let Ok(saved) = saved else {
            panic!("the run could not be saved");
        };
        let state = crate::snapshot::from_bytes(&crate::snapshot::to_bytes(&saved)).expect("reads");
        let (mut resumed, _) = program_vm();
        crate::snapshot::restore(&mut resumed, &state, &hash).expect("restores");
        assert_eq!(resumed.heap.len(), vm.heap.len());
        assert!(kept(&resumed));
        // The resumed run collects the freed slots it was saved with, and frees their chunks.
        collect_full(&mut resumed);
        assert_eq!(resumed.heap.chunk_count(), 1);
        assert!(kept(&resumed));
        // And the run it was saved from finishes its trim.
        finish_cycle(&mut vm);
        assert_eq!(vm.heap.chunk_count(), 1);
        assert!(kept(&vm));
    }

    #[test]
    fn heap_meter_stays_accurate_across_spike_and_truncate_cycles() {
        let limits = Limits {
            max_heap_bytes: Some(512 * 1024),
            ..Limits::default()
        };
        let mut vm = Vm::new(RunHost::bare(), limits, Strings::fresh());
        vm.setup();
        vm.snapshot_base = Base::of(&vm);
        vm.start_heap_meter(false, false);
        let base_len = vm.heap.len();

        // Repeated transient spikes followed by full GC + truncation stay under the heap cap.
        for _ in 0..3 {
            for _ in 0..(SPIKE + 128) {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            assert!(vm.heap.chunk_count() >= 3);
            collect_full(&mut vm);
            assert_eq!(vm.heap.len(), base_len);
            assert_eq!(vm.heap.chunk_count(), 1);
            vm.heap_point(0);
            assert!(vm.fatal.is_none(), "unexpected fatal: {:?}", vm.fatal);
        }

        // After truncation resets `HeapMeter::objects`, live allocations past the cap are charged and caught.
        let mut items = Vec::with_capacity(10_000);
        for _ in 0..10_000 {
            items.push(Slot::pack(Value::Obj(
                vm.alloc(Obj::new(None, Kind::Ordinary)),
            )));
        }
        let holder = vm.alloc(Obj::new(None, Kind::Array(items)));
        vm.push(Value::Obj(holder));
        vm.heap_point(0);
        assert!(
            matches!(
                vm.fatal,
                Some((crate::DiagnosticKind::MemoryLimitExceeded, _))
            ),
            "expected MemoryLimitExceeded after live growth post-truncation, got {:?}",
            vm.fatal
        );
        vm.pop();
    }

    fn test_vm() -> Vm {
        let mut vm = Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        vm.setup();
        vm.snapshot_base = crate::snapshot::Base::of(&vm);
        vm
    }

    #[test]
    fn max_strings_reuses_free_slots() {
        let mut vm = test_vm();
        let base = vm.snapshot_base.bufs;
        let base_bufs = vm.atoms.base_bufs as usize;
        let cap_target = 16_384;
        let delta_target = cap_target - base_bufs;
        // Fill bufs to `cap_target` with freed slots at the tail, leaving only a few live.
        vm.atoms.bufs.resize(delta_target, StrBuf::empty());
        vm.atoms.gc.color.resize(delta_target, WHITE);
        let free_start = base + 8;
        for i in free_start..cap_target {
            vm.atoms.gc.color.set(i - base_bufs, FREE);
            vm.atoms.gc.free.push(i as StrId);
        }
        vm.atoms.gc_limit = 0;
        assert_eq!(vm.atoms.bufs_len(), cap_target);
        assert!(!vm.atoms.at_limit(cap_target));
        assert!(vm.atoms.at_limit(free_start));

        // Allocating via string_val, string_of_str, concat_strs and string_of(Num) reuses free slots cleanly.
        let s1 = vm.string_val("hello".to_owned());
        let s2 = vm.string_of_str("world");
        let (Value::Str(id1), Value::Str(id2)) = (s1, s2) else {
            panic!("expected strings");
        };
        let s3 = vm.concat_strs(&[id1, id2]);
        let n_id = vm.string_of(&Value::Num(12345.0)).unwrap();
        let id3 = match s3 {
            Value::Str(id) => id,
            _ => panic!("expected string"),
        };
        assert!(vm.fatal.is_none());
        assert_eq!(vm.atoms.get(id1), "hello");
        assert_eq!(vm.atoms.get(id2), "world");
        assert_eq!(vm.atoms.get(id3), "helloworld");
        assert_eq!(vm.atoms.get(n_id), "12345");
        assert_eq!(vm.atoms.bufs_len(), cap_target);
    }

    #[test]
    fn trim_shrinks_cells_and_string_arenas_and_preserves_lower_holes() {
        let mut vm = test_vm();
        let base = vm.snapshot_base;

        // 1. Closure cells: one unrooted low-index hole, one rooted low-index live cell, then 10k spike.
        let hole_cell = vm.gc_new_cell() as u32;
        let live_cell = vm.gc_new_cell() as u32;
        vm.cells[live_cell as usize] = Slot::num(77.0);
        vm.stack.push(Slot(live_cell as u64));
        for _ in 0..10_000 {
            vm.gc_new_cell();
        }

        // 2. Dynamic property atoms: one unrooted hole, one rooted live atom, then 10k spike.
        let hole_atom = vm.atoms.intern("hole_dyn_atom");
        let live_atom = vm.atoms.intern("live_dyn_atom");
        vm.global_map.insert(live_atom, Value::Num(42.0));

        // 3. Plain strings: one unrooted low-index hole, one rooted live string.
        let hole_str = vm.atoms.alloc("hole_plain_str".to_owned());
        let live_str = vm.atoms.alloc("live_plain_str".to_owned());
        vm.push(Value::Str(live_str));

        // 4. Lone-surrogate `wtf` strings: one unrooted hole (0), one rooted live (1).
        let hole_wtf_str = vm.atoms.alloc_units(&[0xD800, 0x0061]);
        let hole_wtf = vm.atoms.buf(hole_wtf_str).wtf_index().unwrap() as u32;
        let live_wtf_str = vm.atoms.alloc_units(&[0xD83D, 0x0062]);
        let live_wtf = vm.atoms.buf(live_wtf_str).wtf_index().unwrap() as u32;
        vm.push(Value::Str(live_wtf_str));

        // 5. Shared `grow` buffers: one unrooted hole, one rooted live, active `arena` after it.
        let pad_a = vm.atoms.alloc("a".repeat(40));
        let pad_b = vm.atoms.alloc("b".repeat(40));
        let hole_grow_str = vm.atoms.concat(&[pad_a, pad_b]);
        let hole_grow = vm.atoms.buf(hole_grow_str).grow_index().unwrap();
        let live_grow_str = vm.atoms.concat(&[pad_b, pad_a]);
        let live_grow = vm.atoms.buf(live_grow_str).grow_index().unwrap();
        vm.push(Value::Str(live_grow_str));
        let _short_arena_str = vm.atoms.alloc_str("short");
        let active_arena = vm.atoms.arena as usize;
        assert_ne!(active_arena, NO_GROW as usize);
        assert!(active_arena > live_grow);

        // Trailing spikes across all five arena families.
        for i in 0..10_000 {
            vm.atoms.intern(&format!("spike_atom_{i}"));
        }
        for i in 0..20_000 {
            vm.atoms.alloc(format!("spike_str_{i}"));
        }
        for i in 0..2_000u16 {
            vm.atoms.alloc_units(&[0xD800, 0x0041 + (i % 26)]);
        }
        for _ in 0..250 {
            vm.atoms.concat(&[pad_a, pad_b]);
        }

        let peak_cells_cap = vm.cells.capacity();
        let peak_bufs_cap = vm.atoms.bufs.capacity();
        let peak_atoms_cap = vm.atoms.atom_str.capacity();
        let peak_atom_index_cap = vm.atoms.atom_index.capacity();
        let peak_map_cap = vm.atoms.map.capacity();
        let peak_grow_cap = vm.atoms.grow.capacity();
        let peak_wtf_cap = vm.atoms.wtf.capacity();
        assert!(peak_cells_cap > ARENA_SHRINK_FLOOR);
        assert!(peak_bufs_cap > ARENA_SHRINK_FLOOR);
        assert!(peak_atoms_cap > ARENA_SHRINK_FLOOR);
        assert!(peak_map_cap > MAP_SHRINK_FLOOR);
        assert!(peak_grow_cap > GROW_SHRINK_FLOOR);
        assert!(peak_wtf_cap > GROW_SHRINK_FLOOR);

        collect_full(&mut vm);

        // Cells shrank and preserved the single low-index hole.
        assert_eq!(vm.cells.len(), live_cell as usize + 1);
        assert_eq!(vm.gc.cell_color.len(), vm.cells.len());
        assert_eq!(vm.gc.cell_free, [hole_cell]);
        assert!(vm.cells.len() >= base.cells);
        assert!(vm.cells.capacity() <= ARENA_SHRINK_FLOOR && vm.cells.capacity() < peak_cells_cap);
        assert!(vm.gc.cell_color.capacity() <= ARENA_SHRINK_FLOOR);
        assert!(vm.gc.cell_free.capacity() <= ARENA_SHRINK_FLOOR);

        // Strings shrank; color matches delta len and no free ID is out of bounds.
        assert_eq!(vm.atoms.bufs_len(), live_grow_str as usize + 1);
        assert_eq!(vm.atoms.gc.color.len(), vm.atoms.bufs.len());
        assert!(vm.atoms.bufs_len() >= base.bufs);
        assert!(
            vm.atoms.bufs.capacity() <= ARENA_SHRINK_FLOOR
                && vm.atoms.bufs.capacity() < peak_bufs_cap
        );
        assert!(vm.atoms.gc.color.capacity() <= ARENA_SHRINK_FLOOR);
        assert!(vm.atoms.gc.free.capacity() <= ARENA_SHRINK_FLOOR);
        assert!(vm.atoms.gc.free.contains(&hole_str));
        assert!(
            vm.atoms
                .gc
                .free
                .iter()
                .all(|&id| (id as usize) < vm.atoms.bufs_len())
        );

        // Atoms and interner map shrank; single low-index atom hole preserved.
        assert_eq!(vm.atoms.atoms_len(), live_atom as usize + 1);
        assert_eq!(vm.atoms.atom_index.len(), vm.atoms.atom_str.len());
        assert_eq!(vm.atoms.gc.atom_free, [hole_atom]);
        assert!(vm.atoms.atoms_len() >= base.atoms);
        assert!(
            vm.atoms.atom_str.capacity() <= ARENA_SHRINK_FLOOR
                && vm.atoms.atom_str.capacity() < peak_atoms_cap
        );
        assert!(
            vm.atoms.atom_index.capacity() <= ARENA_SHRINK_FLOOR
                && vm.atoms.atom_index.capacity() < peak_atom_index_cap
        );
        assert!(vm.atoms.gc.atom_free.capacity() <= ARENA_SHRINK_FLOOR);
        assert!(
            vm.atoms.map.capacity() <= MAP_SHRINK_FLOOR && vm.atoms.map.capacity() < peak_map_cap
        );

        // Shared `grow` buffers shrank without truncating active `arena`.
        assert_eq!(vm.atoms.grow.len(), active_arena + 1);
        assert_eq!(vm.atoms.gc.grow_live.len(), vm.atoms.grow.len());
        assert_eq!(vm.atoms.gc.retired.len(), vm.atoms.grow.len());
        assert_eq!(vm.atoms.arena as usize, active_arena);
        assert_eq!(vm.atoms.gc.grow_free, [hole_grow]);
        assert!(
            vm.atoms.grow.capacity() <= GROW_SHRINK_FLOOR
                && vm.atoms.grow.capacity() < peak_grow_cap
        );
        assert!(vm.atoms.gc.grow_live.capacity() <= GROW_SHRINK_FLOOR);
        assert!(vm.atoms.gc.retired.capacity() <= GROW_SHRINK_FLOOR);
        assert!(vm.atoms.gc.grow_free.capacity() <= GROW_SHRINK_FLOOR);

        // Lone-surrogate `wtf` table shrank and preserved its low-index hole.
        assert_eq!(vm.atoms.wtf.len(), live_wtf as usize + 1);
        assert_eq!(vm.atoms.gc.wtf_free, [hole_wtf]);
        assert!(
            vm.atoms.wtf.capacity() <= GROW_SHRINK_FLOOR && vm.atoms.wtf.capacity() < peak_wtf_cap
        );
        assert!(vm.atoms.gc.wtf_free.capacity() <= GROW_SHRINK_FLOOR);

        // All live values survived untouched.
        assert!(matches!(
            vm.cells[live_cell as usize].get(),
            Value::Num(n) if n == 77.0
        ));
        assert_eq!(vm.atoms.text(live_atom), "live_dyn_atom");
        assert_eq!(vm.atoms.lookup("live_dyn_atom"), Some(live_atom));
        assert_eq!(vm.atoms.lookup("hole_dyn_atom"), None);
        assert_eq!(vm.atoms.get(live_str), "live_plain_str");
        assert_eq!(vm.atoms.sref(live_wtf_str).utf16(), [0xD83D, 0x0062]);
        assert_eq!(
            vm.atoms.get(live_grow_str),
            format!("{}{}", "b".repeat(40), "a".repeat(40))
        );

        assert!(vm.atoms.gc.aux_trim.is_none());

        // Snapshot exact set of retained low-index string holes (including `hole_str`) and confirm
        // every one is reused without growing `bufs` before any new tail slot is pushed.
        let expected_str_holes: std::collections::HashSet<StrId> =
            vm.atoms.gc.free.iter().copied().collect();
        assert_eq!(expected_str_holes.len(), vm.atoms.gc.free.len());
        assert!(expected_str_holes.contains(&hole_str));
        let trimmed_bufs_len = vm.atoms.bufs_len();

        // Low-index holes are reused on the next allocation of each kind.
        assert_eq!(vm.gc_new_cell() as u32, hole_cell);
        assert_eq!(vm.atoms.intern("reused_dyn_atom"), hole_atom);
        let reused_wtf_str = vm.atoms.alloc_units(&[0xDC00, 0x007A]);
        assert_eq!(
            vm.atoms.buf(reused_wtf_str).wtf_index(),
            Some(hole_wtf as usize)
        );
        let p1 = vm.atoms.alloc("x".repeat(40));
        let p2 = vm.atoms.alloc("y".repeat(40));
        let reused_grow_str = vm.atoms.concat(&[p1, p2]);
        assert_eq!(vm.atoms.buf(reused_grow_str).grow_index(), Some(hole_grow));
        let mut reused_strs = std::collections::HashSet::from([
            vm.atoms.atom_str(hole_atom),
            reused_wtf_str,
            p1,
            p2,
            reused_grow_str,
        ]);
        while !vm.atoms.gc.free.is_empty() {
            assert!(reused_strs.insert(vm.atoms.alloc("fill".to_owned())));
        }
        assert!(expected_str_holes.is_subset(&reused_strs));
        assert_eq!(
            vm.atoms.bufs_len(),
            trimmed_bufs_len + (reused_strs.len() - expected_str_holes.len())
        );

        // Subsequent allocations past the shrink floors grow cleanly.
        for i in 0..(ARENA_SHRINK_FLOOR + 32) {
            vm.gc_new_cell();
            vm.atoms.alloc(format!("regrow_{i}"));
            vm.atoms.intern(&format!("regrow_k_{i}"));
        }
        for _ in 0..(GROW_SHRINK_FLOOR + 8) {
            vm.atoms.alloc_units(&[0xD800]);
            vm.atoms.concat(&[p1, p2]);
        }
        assert!(vm.cells.len() > ARENA_SHRINK_FLOOR);
        assert!(vm.atoms.bufs_len() > ARENA_SHRINK_FLOOR);
        assert!(vm.atoms.atoms_len() > ARENA_SHRINK_FLOOR);
        assert!(vm.atoms.grow.len() > GROW_SHRINK_FLOOR);
        assert!(vm.atoms.wtf.len() > GROW_SHRINK_FLOOR);

        // Pop the 4 rooted stack items (`live_grow_str`, `live_wtf_str`, `live_str`, `live_cell`).
        for _ in 0..4 {
            vm.stack.pop();
        }
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn trim_preserves_snapshot_base_and_round_trips_snapshot() {
        let (mut vm, hash) = program_vm();
        let base = vm.snapshot_base;

        let live_cell = vm.gc_new_cell() as u32;
        vm.cells[live_cell as usize] = Slot::num(123.5);
        vm.stack.push(Slot(live_cell as u64));
        let live_atom = vm.atoms.intern("kept_after_shrink");
        vm.global_map.insert(live_atom, Value::Num(7.0));
        let live_str = vm.atoms.alloc("kept_str".to_owned());
        vm.push(Value::Str(live_str));
        let live_wtf = vm.atoms.alloc_units(&[0xD800, 0x004B]);
        vm.push(Value::Str(live_wtf));
        let pa = vm.atoms.alloc("p".repeat(40));
        let pb = vm.atoms.alloc("q".repeat(40));
        let live_grow = vm.atoms.concat(&[pa, pb]);
        vm.push(Value::Str(live_grow));

        for i in 0..10_000 {
            vm.gc_new_cell();
            vm.atoms.intern(&format!("tmp_a_{i}"));
        }
        for i in 0..20_000 {
            vm.atoms.alloc(format!("tmp_s_{i}"));
        }
        for _ in 0..2_000 {
            vm.atoms.alloc_units(&[0xDC00]);
        }
        for _ in 0..200 {
            vm.atoms.concat(&[pa, pb]);
        }

        collect_full(&mut vm);
        assert!(vm.cells.len() >= base.cells && vm.cells.capacity() <= ARENA_SHRINK_FLOOR);
        assert!(vm.atoms.bufs_len() >= base.bufs && vm.atoms.bufs.capacity() <= ARENA_SHRINK_FLOOR);
        assert!(
            vm.atoms.atoms_len() >= base.atoms
                && vm.atoms.atom_str.capacity() <= ARENA_SHRINK_FLOOR
        );
        assert!(vm.atoms.map.capacity() <= MAP_SHRINK_FLOOR);
        assert!(vm.atoms.grow.capacity() <= GROW_SHRINK_FLOOR);
        assert!(vm.atoms.wtf.capacity() <= GROW_SHRINK_FLOOR);

        let Ok(saved) = crate::snapshot::capture(
            &vm,
            &crate::snapshot::Capture {
                code: CODE,
                typescript: false,
                active: std::time::Duration::ZERO,
                carried: Default::default(),
            },
        ) else {
            panic!("capture after shrink");
        };
        let bytes = crate::snapshot::to_bytes(&saved);
        let decoded = crate::snapshot::from_bytes(&bytes).expect("decode snapshot");
        let (mut resumed, _) = program_vm();
        crate::snapshot::restore(&mut resumed, &decoded, &hash).expect("restore snapshot");

        assert_eq!(resumed.cells.len(), vm.cells.len());
        assert_eq!(resumed.atoms.bufs_len(), vm.atoms.bufs_len());
        assert_eq!(resumed.atoms.atoms_len(), vm.atoms.atoms_len());
        assert!(matches!(
            resumed.cells[live_cell as usize].get(),
            Value::Num(n) if n == 123.5
        ));
        assert_eq!(resumed.atoms.lookup("kept_after_shrink"), Some(live_atom));
        assert!(matches!(
            resumed.global_map.get(&live_atom),
            Some(Value::Num(n)) if *n == 7.0
        ));
        assert_eq!(resumed.atoms.get(live_str), "kept_str");
        assert_eq!(resumed.atoms.sref(live_wtf).utf16(), [0xD800, 0x004B]);
        assert_eq!(
            resumed.atoms.get(live_grow),
            format!("{}{}", "p".repeat(40), "q".repeat(40))
        );

        // Full GC on the restored VM leaves live entries intact and never drops below snapshot_base.
        collect_full(&mut resumed);
        assert!(resumed.cells.len() >= base.cells);
        assert!(resumed.atoms.bufs_len() >= base.bufs);
        assert!(resumed.atoms.atoms_len() >= base.atoms);
        assert_eq!(resumed.atoms.sref(live_wtf).utf16(), [0xD800, 0x004B]);

        // Unroot everything, spike past `ARENA_SHRINK_FLOOR` once more, and confirm truncation stops at `snapshot_base`.
        vm.global_map.remove(&live_atom);
        for _ in 0..4 {
            vm.stack.pop();
        }
        for i in 0..10_000 {
            vm.gc_new_cell();
            vm.atoms.intern(&format!("tmp_b_{i}"));
            vm.atoms.alloc(format!("tmp_t_{i}"));
        }
        collect_full(&mut vm);
        assert_eq!(vm.cells.len(), base.cells);
        assert_eq!(vm.atoms.bufs_len(), base.bufs);
        assert_eq!(vm.atoms.atoms_len(), base.atoms);
    }

    #[test]
    fn heap_meter_stays_accurate_after_string_arena_truncate() {
        let limits = Limits {
            max_heap_bytes: Some(64 * 1024),
            ..Limits::default()
        };
        let mut vm = Vm::new(RunHost::bare(), limits, Strings::fresh());
        vm.setup();
        vm.snapshot_base = Base::of(&vm);
        vm.start_heap_meter(false, false);
        let base_bufs = vm.snapshot_base.bufs;

        // Repeated transient string spikes followed by full GC + truncation stay under the heap cap.
        for _ in 0..3 {
            for i in 0..20_000 {
                vm.atoms.alloc(format!("transient_string_{i}"));
            }
            assert!(vm.atoms.bufs.capacity() > ARENA_SHRINK_FLOOR);
            collect_full(&mut vm);
            assert_eq!(vm.atoms.bufs_len(), base_bufs);
            assert!(vm.atoms.bufs.capacity() <= ARENA_SHRINK_FLOOR);
            vm.heap_point(0);
            assert!(vm.fatal.is_none(), "unexpected fatal: {:?}", vm.fatal);
        }

        // After truncation resets `HeapMeter::strings = base_bufs`, allocating 5,000 live strings adds
        // 5,000 * STRING_BYTES (16) = 80,000 B of pacing debt (+ 64 B for the holder object), exceeding the
        // 65,536 B (64 KiB) cap so `heap_point(0)` runs `heap_measure()` and trips `MemoryLimitExceeded`
        // even though `bufs.len()` stays well below the 20,000-string spike high-water mark (without
        // `on_strings_truncate`, string debt would be 0 and total debt 64 B < 65,536 B, skipping measurement).
        let mut items = Vec::with_capacity(5_000);
        for i in 0..5_000 {
            let s = vm.atoms.alloc(format!("live_str_{i:05}"));
            items.push(Slot::pack(Value::Str(s)));
        }
        assert!(vm.atoms.bufs_len() < base_bufs + 20_000);
        let holder = vm.alloc(Obj::new(None, Kind::Array(items)));
        vm.push(Value::Obj(holder));
        vm.heap_point(0);
        assert!(
            matches!(
                vm.fatal,
                Some((crate::DiagnosticKind::MemoryLimitExceeded, _))
            ),
            "expected MemoryLimitExceeded after live string growth post-truncation, got {:?}",
            vm.fatal
        );
        vm.pop();
    }

    #[test]
    fn reused_string_slots_charge_debt_only_when_metered() {
        // Metered: reusing freed string slots charges exact `STRING_BYTES` per slot via `StrGc::reused`.
        let limits = Limits {
            max_heap_bytes: Some(256 * 1024),
            ..Limits::default()
        };
        let mut vm = Vm::new(RunHost::bare(), limits, Strings::fresh());
        vm.setup();
        vm.snapshot_base = Base::of(&vm);
        vm.start_heap_meter(false, false);
        assert!(vm.atoms.metered);

        for _ in 0..2_000 {
            let _ = vm.atoms.alloc(String::new());
        }
        // Pin one tail string so `AuxTrim::Bufs` cannot truncate the freed slots away.
        let pin = vm.atoms.alloc(String::from("pin"));
        vm.push(Value::Str(pin));
        collect_full(&mut vm);
        assert!(vm.atoms.bufs_free_len() >= 2_000);

        vm.heap_point(0);
        let bufs_before = vm.atoms.bufs_len();
        let debt_before = vm.heap_meter.as_deref().unwrap().debt;
        for _ in 0..1_000 {
            let _ = vm.atoms.alloc(String::new());
        }
        assert_eq!(vm.atoms.bufs_len(), bufs_before);
        assert_eq!(vm.atoms.gc.reused, 1_000);

        vm.heap_point(0);
        let debt_after = vm.heap_meter.as_deref().unwrap().debt;
        assert_eq!(vm.atoms.gc.reused, 0);
        assert_eq!(
            debt_after - debt_before,
            1_000 * crate::heap::STRING_BYTES,
            "reused string slots must charge STRING_BYTES each"
        );
        vm.pop();

        // Unlimited: `take_reused()` does not initialize `LazyStrGc`, and `push_slow` leaves `reused == 0`.
        let mut fresh = Strings::new();
        assert!(!fresh.metered);
        assert_eq!(fresh.take_reused(), 0);
        assert!(!fresh.gc.is_init());

        let mut unlimited = Vm::new(RunHost::bare(), Limits::default(), Strings::fresh());
        unlimited.setup();
        unlimited.snapshot_base = Base::of(&unlimited);
        unlimited.start_heap_meter(false, false);
        assert!(!unlimited.atoms.metered);
        if unlimited.atoms.gc_limit > 0 {
            assert!(!unlimited.atoms.gc.is_init());
        }
        for _ in 0..2_000 {
            let _ = unlimited.atoms.alloc(String::new());
        }
        let upin = unlimited.atoms.alloc(String::from("pin"));
        unlimited.push(Value::Str(upin));
        collect_full(&mut unlimited);
        let ubufs_before = unlimited.atoms.bufs_len();
        for _ in 0..1_000 {
            let _ = unlimited.atoms.alloc(String::new());
        }
        assert_eq!(unlimited.atoms.bufs_len(), ubufs_before);
        assert_eq!(unlimited.atoms.gc.reused, 0);
        assert_eq!(unlimited.atoms.take_reused(), 0);
        unlimited.pop();
    }

    #[test]
    fn aux_trim_takes_multiple_steps_and_caps_shrink_per_step() {
        let mut vm = test_vm();
        let base = vm.snapshot_base;

        for i in 0..80_000 {
            vm.atoms.alloc(format!("s_{i}"));
        }
        for i in 0..10_000 {
            vm.atoms.intern(&format!("a_{i}"));
            vm.gc_new_cell();
        }
        for _ in 0..2_000 {
            vm.atoms.alloc_units(&[0xD800]);
        }

        // Advance to `AuxTrim` using normal `MAX_WORK` steps.
        while vm.atoms.gc.aux_trim.is_none() {
            step(&mut vm, MAX_WORK);
            assert!(vm.gc.phase != Phase::Idle, "expected AuxTrim to activate");
        }

        let mut aux_steps = 0usize;
        let caps = |vm: &Vm| {
            [
                vm.atoms.bufs.capacity(),
                vm.atoms.gc.color.capacity(),
                vm.atoms.gc.free.capacity(),
                vm.atoms.atom_str.capacity(),
                vm.atoms.atom_index.capacity(),
                vm.atoms.gc.atom_free.capacity(),
                vm.atoms.map.capacity(),
                vm.atoms.grow.capacity(),
                vm.atoms.gc.grow_live.capacity(),
                vm.atoms.gc.retired.capacity(),
                vm.atoms.gc.grow_free.capacity(),
                vm.atoms.wtf.capacity(),
                vm.atoms.gc.wtf_free.capacity(),
                vm.cells.capacity(),
                vm.gc.cell_color.capacity(),
                vm.gc.cell_free.capacity(),
                vm.heap.marks.color.capacity(),
                vm.gc.free.capacity(),
            ]
        };
        while vm.gc.phase != Phase::Idle {
            let in_shrink = matches!(vm.atoms.gc.aux_trim.as_deref(), Some(AuxTrim::Shrink(_)));
            let before = caps(&vm);
            step(&mut vm, MAX_WORK);
            aux_steps += 1;
            if in_shrink {
                let after = caps(&vm);
                let drops = before
                    .iter()
                    .zip(after.iter())
                    .filter(|(b, a)| a < b)
                    .count();
                assert!(
                    drops <= 1,
                    "expected at most 1 shrink_to per GC step, saw {drops}"
                );
            }
        }
        assert!(
            aux_steps >= 6,
            "expected multi-step budgeted AuxTrim, got {aux_steps}"
        );
        assert!(vm.atoms.gc.aux_trim.is_none());
        assert_eq!(vm.atoms.bufs_len(), base.bufs);
        assert_eq!(vm.atoms.atoms_len(), base.atoms);
        assert_eq!(vm.cells.len(), base.cells);
        assert_eq!(vm.atoms.wtf.len(), 0);
        assert!(vm.atoms.bufs.capacity() <= ARENA_SHRINK_FLOOR);
        assert!(vm.atoms.atom_str.capacity() <= ARENA_SHRINK_FLOOR);
        assert!(vm.atoms.map.capacity() <= MAP_SHRINK_FLOOR);
        assert!(vm.cells.capacity() <= ARENA_SHRINK_FLOOR);
        assert!(vm.atoms.wtf.capacity() <= GROW_SHRINK_FLOOR);
    }

    #[test]
    fn shrink_leaves_two_x_headroom_above_floor_without_thrashing() {
        // Vec: len > floor shrinks from >= 4x to 2x without immediate reallocation or re-triggering.
        let mut v: Vec<u32> = Vec::with_capacity(20_000);
        v.resize(5_000, 0);
        assert!(should_shrink_vec(&v, ARENA_SHRINK_FLOOR));
        let (mut work, mut shrunk) = (0, false);
        assert!(try_shrink_vec(
            &mut v,
            ARENA_SHRINK_FLOOR,
            &mut work,
            MAX_WORK,
            &mut shrunk
        ));
        assert!(shrunk);
        let vec_cap = v.capacity();
        assert!((10_000..20_000).contains(&vec_cap));
        assert!(!should_shrink_vec(&v, ARENA_SHRINK_FLOOR));
        v.extend(0..5_000);
        assert_eq!(v.capacity(), vec_cap);

        // Map: len above MAP_SHRINK_MIN shrinks to >= 2x without immediate rehash or re-triggering.
        let mut atoms = Strings::new();
        atoms.gc_limit = usize::MAX;
        for i in 0..1_200u32 {
            atoms.intern(&format!("k_{i}"));
        }
        atoms.reserve_map(5_000);
        let map_cap_before = atoms.map.capacity();
        assert!(should_shrink_map(
            &atoms.map,
            MAP_SHRINK_FLOOR,
            MAP_SHRINK_MIN,
        ));
        let (mut work, mut shrunk) = (0, false);
        assert!(try_shrink_map(
            &mut atoms,
            MAP_SHRINK_FLOOR,
            MAP_SHRINK_MIN,
            &mut work,
            MAX_WORK,
            &mut shrunk,
        ));
        assert!(shrunk);
        let map_cap_after = atoms.map.capacity();
        assert!(map_cap_after >= 2_400 && map_cap_after < map_cap_before);
        assert!(!should_shrink_map(
            &atoms.map,
            MAP_SHRINK_FLOOR,
            MAP_SHRINK_MIN,
        ));
        for i in 0..1_200u32 {
            assert!(atoms.lookup(&format!("k_{i}")).is_some());
        }
        for i in 1_200..2_400u32 {
            atoms.intern(&format!("k_{i}"));
        }
        assert_eq!(atoms.map.capacity(), map_cap_after);

        // Delta map (`Strings::base.is_some()`) shrinks down to `DELTA_MAP_SHRINK_MIN` (64)
        // without re-triggering once settled at <= `DELTA_MAP_SHRINK_FLOOR` (128).
        let mut delta_atoms = Strings::fresh();
        delta_atoms.gc_limit = usize::MAX;
        delta_atoms.reserve_map(1_024);
        assert!(should_shrink_map(
            &delta_atoms.map,
            DELTA_MAP_SHRINK_FLOOR,
            DELTA_MAP_SHRINK_MIN,
        ));
        let (mut work, mut shrunk) = (0, false);
        assert!(try_shrink_map(
            &mut delta_atoms,
            DELTA_MAP_SHRINK_FLOOR,
            DELTA_MAP_SHRINK_MIN,
            &mut work,
            MAX_WORK,
            &mut shrunk,
        ));
        assert!(shrunk);
        assert!(delta_atoms.map.capacity() <= DELTA_MAP_SHRINK_FLOOR);
        assert!(!should_shrink_map(
            &delta_atoms.map,
            DELTA_MAP_SHRINK_FLOOR,
            DELTA_MAP_SHRINK_MIN,
        ));

        // End-to-end GC: arenas with live len > floor keep 2x headroom and settle with !needs_aux_trim().
        let mut vm = test_vm();
        for i in 0..5_000 {
            let c = vm.gc_new_cell() as u32;
            vm.cells[c as usize] = Slot::num(i as f64);
            vm.stack.push(Slot(c as u64));
        }
        for i in 0..1_200 {
            let a = vm.atoms.intern(&format!("live_headroom_atom_{i}"));
            vm.global_map.insert(a, Value::Num(i as f64));
        }
        for i in 0..25_000 {
            vm.gc_new_cell();
            if i < 10_000 {
                vm.atoms.intern(&format!("tmp_headroom_atom_{i}"));
            }
        }
        let peak_cells_cap = vm.cells.capacity();
        let peak_map_cap = vm.atoms.map.capacity();
        assert!(vm.cells.len() > ARENA_SHRINK_FLOOR);
        assert!(peak_cells_cap >= 20_000);
        assert!(peak_map_cap > MAP_SHRINK_FLOOR);

        collect_full(&mut vm);
        let cells_cap = vm.cells.capacity();
        let map_cap = vm.atoms.map.capacity();
        assert!(cells_cap >= vm.cells.len() * 2 && cells_cap < peak_cells_cap);
        assert!(map_cap >= vm.atoms.map.len() * 2 && map_cap < peak_map_cap);
        assert!(!vm.needs_aux_trim());

        // Next allocations fit in the 2x headroom without reallocating/rehashing.
        vm.gc_new_cell();
        vm.atoms.intern("post_shrink_headroom_atom");
        assert_eq!(vm.cells.capacity(), cells_cap);
        assert_eq!(vm.atoms.map.capacity(), map_cap);
    }

    #[test]
    fn aux_trim_handles_interleaved_allocs_and_lazy_builtins() {
        let mut vm = test_vm();

        // Root one live item + leave one low-index hole of each kind.
        let _hole_cell = vm.gc_new_cell();
        let live_cell = vm.gc_new_cell() as u32;
        vm.cells[live_cell as usize] = Slot::num(55.0);
        vm.stack.push(Slot(live_cell as u64));

        let _hole_atom = vm.atoms.intern("h_atom");
        let live_atom = vm.atoms.intern("l_atom");
        vm.global_map.insert(live_atom, Value::Num(11.0));

        let _hole_str = vm.atoms.alloc("h_str".to_owned());
        let live_str = vm.atoms.alloc("l_str".to_owned());
        vm.push(Value::Str(live_str));

        let _hole_wtf = vm.atoms.alloc_units(&[0xD800, 0x0031]);
        let live_wtf = vm.atoms.alloc_units(&[0xD83D, 0x0032]);
        vm.push(Value::Str(live_wtf));

        let pa = vm.atoms.alloc("m".repeat(40));
        let pb = vm.atoms.alloc("n".repeat(40));
        vm.push(Value::Str(pa));
        vm.push(Value::Str(pb));
        let _hole_grow = vm.atoms.concat(&[pa, pb]);
        let live_grow = vm.atoms.concat(&[pb, pa]);
        vm.push(Value::Str(live_grow));

        for i in 0..20_000 {
            vm.atoms.alloc(format!("sp_s_{i}"));
        }
        for i in 0..10_000 {
            vm.atoms.intern(&format!("sp_a_{i}"));
            vm.gc_new_cell();
        }
        for i in 0..2_000u16 {
            vm.atoms.alloc_units(&[0xD800, 0x0041 + (i % 26)]);
        }
        for _ in 0..200 {
            vm.atoms.concat(&[pa, pb]);
        }

        while vm.atoms.gc.aux_trim.is_none() {
            step(&mut vm, MAX_WORK);
        }

        let mut made_strs =
            std::collections::HashSet::from([live_str, live_wtf, pa, pb, live_grow]);
        let mut made_atoms = std::collections::HashSet::from([live_atom]);
        let mut made_cells = std::collections::HashSet::from([live_cell]);
        let mut made_wtfs =
            std::collections::HashSet::from([vm.atoms.buf(live_wtf).wtf_index().unwrap()]);
        let mut injected_builtin = false;
        let mut round = 0usize;

        while vm.atoms.gc.aux_trim.is_some() {
            if !injected_builtin
                && matches!(vm.atoms.gc.aux_trim.as_deref(), Some(AuxTrim::Bufs(_)))
            {
                // Exercises `pause_free`/`resume_free` and `hi != arena_len` free-tail recovery.
                vm.making_builtins(|vm| {
                    let s = vm.atoms.alloc_static("lazy_mid_trim_builtin");
                    vm.push(Value::Str(s));
                });
                injected_builtin = true;
            }
            let s = vm.atoms.alloc(format!("mid_s_{round}"));
            assert!(made_strs.insert(s), "string slot {s} given out twice");
            vm.push(Value::Str(s));

            let a = vm.atoms.intern(&format!("mid_a_{round}"));
            assert!(made_atoms.insert(a), "atom slot {a} given out twice");
            vm.global_map.insert(a, Value::Num(round as f64));

            let c = vm.gc_new_cell() as u32;
            assert!(made_cells.insert(c), "cell slot {c} given out twice");
            vm.cells[c as usize] = Slot::num(round as f64);
            vm.stack.push(Slot(c as u64));

            let w_str = vm
                .atoms
                .alloc_units(&[0xDC00, 0x0030 + (round as u16 % 10)]);
            assert!(
                made_strs.insert(w_str),
                "wtf string slot {w_str} reused twice"
            );
            let w_idx = vm.atoms.buf(w_str).wtf_index().unwrap();
            assert!(made_wtfs.insert(w_idx), "wtf slot {w_idx} given out twice");
            vm.push(Value::Str(w_str));

            let g_str = vm.atoms.concat(&[pa, pb]);
            assert!(
                made_strs.insert(g_str),
                "grow string slot {g_str} reused twice"
            );
            vm.push(Value::Str(g_str));

            let _ = vm.gc_used();
            step(&mut vm, 4096);
            round += 1;
        }
        assert!(
            round >= 2,
            "expected multiple interleaved steps, got {round}"
        );
        assert!(injected_builtin, "expected to observe AuxTrim::Bufs stage");
        assert!(vm.gc.phase == Phase::Idle);

        // No free list contains out-of-bounds or duplicate IDs.
        let check_unique = |ids: &[u32], len: usize, name: &str| {
            let mut seen = std::collections::HashSet::with_capacity(ids.len());
            for &id in ids {
                assert!((id as usize) < len, "{name}: OOB id {id} >= {len}");
                assert!(seen.insert(id), "{name}: duplicate id {id}");
            }
        };
        check_unique(&vm.atoms.gc.free, vm.atoms.bufs_len(), "str_free");
        check_unique(&vm.atoms.gc.atom_free, vm.atoms.atoms_len(), "atom_free");
        check_unique(&vm.gc.cell_free, vm.cells.len(), "cell_free");
        check_unique(&vm.atoms.gc.wtf_free, vm.atoms.wtf.len(), "wtf_free");
        let mut grow_seen = std::collections::HashSet::new();
        for &g in &vm.atoms.gc.grow_free {
            assert!(g < vm.atoms.grow.len(), "grow_free: OOB {g}");
            assert!(grow_seen.insert(g), "grow_free: duplicate {g}");
        }

        // Original live values remain intact.
        assert!(matches!(
            vm.cells[live_cell as usize].get(),
            Value::Num(n) if n == 55.0
        ));
        assert_eq!(vm.atoms.text(live_atom), "l_atom");
        assert_eq!(vm.atoms.get(live_str), "l_str");
        assert_eq!(vm.atoms.sref(live_wtf).utf16(), [0xD83D, 0x0032]);
        assert_eq!(
            vm.atoms.get(live_grow),
            format!("{}{}", "n".repeat(40), "m".repeat(40))
        );
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn a_run_saved_while_aux_trim_runs_resumes() {
        #[derive(Clone, Copy, Debug)]
        enum AuxStop {
            Bufs,
            Atoms,
            Cells,
            Shrink,
        }
        for stop in [
            AuxStop::Bufs,
            AuxStop::Atoms,
            AuxStop::Cells,
            AuxStop::Shrink,
        ] {
            let (mut vm, hash) = program_vm();
            let live_cell = vm.gc_new_cell() as u32;
            vm.cells[live_cell as usize] = Slot::num(314.0);
            vm.stack.push(Slot(live_cell as u64));
            let live_atom = vm.atoms.intern("mid_trim_atom");
            vm.global_map.insert(live_atom, Value::Num(9.0));
            let live_str = vm.atoms.alloc("mid_trim_str".to_owned());
            vm.push(Value::Str(live_str));
            let live_wtf = vm.atoms.alloc_units(&[0xD800, 0x005A]);
            vm.push(Value::Str(live_wtf));
            let pa = vm.atoms.alloc("r".repeat(40));
            let pb = vm.atoms.alloc("s".repeat(40));
            let live_grow = vm.atoms.concat(&[pa, pb]);
            vm.push(Value::Str(live_grow));

            for i in 0..20_000 {
                vm.atoms.alloc(format!("mt_s_{i}"));
            }
            for i in 0..10_000 {
                vm.atoms.intern(&format!("mt_a_{i}"));
                vm.gc_new_cell();
            }
            for _ in 0..2_000 {
                vm.atoms.alloc_units(&[0xDC00]);
            }
            for _ in 0..200 {
                vm.atoms.concat(&[pa, pb]);
            }

            let matches_stop = |vm: &Vm| {
                matches!(
                    (stop, vm.atoms.gc.aux_trim.as_deref()),
                    (AuxStop::Bufs, Some(AuxTrim::Bufs(_)))
                        | (AuxStop::Atoms, Some(AuxTrim::Atoms(_)))
                        | (AuxStop::Cells, Some(AuxTrim::Cells(_)))
                        | (AuxStop::Shrink, Some(AuxTrim::Shrink(_)))
                )
            };
            let mut steps = 0usize;
            while !matches_stop(&vm) {
                let b = if vm.atoms.gc.aux_trim.is_some() {
                    1024
                } else {
                    MAX_WORK
                };
                step(&mut vm, b);
                steps += 1;
                assert!(
                    steps < 10_000 && (steps == 1 || vm.gc.phase != Phase::Idle),
                    "{stop:?} not reached"
                );
            }

            let Ok(saved) = crate::snapshot::capture(
                &vm,
                &crate::snapshot::Capture {
                    code: CODE,
                    typescript: false,
                    active: std::time::Duration::ZERO,
                    carried: Default::default(),
                },
            ) else {
                panic!("{stop:?}: capture failed");
            };
            let state =
                crate::snapshot::from_bytes(&crate::snapshot::to_bytes(&saved)).expect("decodes");
            let (mut resumed, _) = program_vm();
            crate::snapshot::restore(&mut resumed, &state, &hash).expect("restores");
            assert!(resumed.atoms.gc.aux_trim.is_none());

            let check_live = |v: &Vm| {
                assert!(matches!(
                    v.cells[live_cell as usize].get(),
                    Value::Num(n) if n == 314.0
                ));
                assert_eq!(v.atoms.lookup("mid_trim_atom"), Some(live_atom));
                assert!(matches!(
                    v.global_map.get(&live_atom),
                    Some(Value::Num(n)) if *n == 9.0
                ));
                assert_eq!(v.atoms.get(live_str), "mid_trim_str");
                assert_eq!(v.atoms.sref(live_wtf).utf16(), [0xD800, 0x005A]);
                assert_eq!(
                    v.atoms.get(live_grow),
                    format!("{}{}", "r".repeat(40), "s".repeat(40))
                );
            };
            check_live(&resumed);
            collect_full(&mut resumed);
            check_live(&resumed);
            assert!(resumed.atoms.bufs.capacity() <= ARENA_SHRINK_FLOOR);
            assert!(resumed.atoms.atom_str.capacity() <= ARENA_SHRINK_FLOOR);
            assert!(resumed.atoms.map.capacity() <= MAP_SHRINK_FLOOR);
            assert!(resumed.cells.capacity() <= ARENA_SHRINK_FLOOR);

            // Original VM also completes its interrupted `AuxTrim` cleanly.
            finish_cycle(&mut vm);
            check_live(&vm);
            assert!(vm.atoms.gc.aux_trim.is_none());
            assert!(vm.atoms.bufs.capacity() <= ARENA_SHRINK_FLOOR);
        }
    }

    #[test]
    fn push_wtf_mid_aux_trim_wtf_scan_never_duplicates_or_dangles() {
        // Case A: Builder sits at slot 1 directly below a 2,000-slot dead tail (2..2002); joining
        // surrogates (`\uD800` + `\uDC00`) frees slot 1 mid-scan without popping another `wtf` slot.
        // Without clearing `t.scanning`, `advance()` would absorb slot 1 into `lo..hi`, truncate
        // `wtf` to 1, and leave `1` dangling in `wtf_free`.
        {
            let mut vm = test_vm();
            let low = vm.atoms.alloc_units(&[0xDC00]);
            vm.push(Value::Str(low));
            let b = vm.atoms.alloc_units(&[0xD800]);
            vm.atoms.set_builder(b);
            vm.push(Value::Str(b));
            for i in 0..2_000u16 {
                vm.atoms.alloc_units(&[0xD800, 0x0041 + (i % 26)]);
            }
            // Wait until `AuxTrim::Wtf` is actively scanning downward (`scanning == true`).
            while !matches!(vm.atoms.gc.aux_trim.as_deref(), Some(AuxTrim::Wtf(t)) if t.scanning) {
                let b_work = if vm.gc.phase == Phase::Sweep {
                    512
                } else {
                    MAX_WORK
                };
                step(&mut vm, b_work);
                assert!(vm.gc.phase != Phase::Idle, "expected AuxTrim::Wtf scanning");
            }
            // Advance partway through the tail scan so `lo < hi` and `scanning` is still true.
            step(&mut vm, 500);
            assert!(
                matches!(vm.atoms.gc.aux_trim.as_deref(), Some(AuxTrim::Wtf(t)) if t.scanning && t.lo < t.hi)
            );
            // Release `b`'s slot (0) while `t.scanning` is true (surrogates join into U+10000).
            vm.atoms.push_in_place(b, low);
            assert!(!vm.atoms.is_wtf(b));
            assert_eq!(vm.atoms.get(b), "\u{10000}");
            assert!(matches!(
                vm.atoms.gc.aux_trim.as_deref(),
                Some(AuxTrim::Wtf(t)) if !t.scanning
            ));
            while vm.gc.phase != Phase::Idle {
                step(&mut vm, 500);
            }
            let mut seen = std::collections::HashSet::new();
            for &w in &vm.atoms.gc.wtf_free {
                assert!(
                    (w as usize) < vm.atoms.wtf.len(),
                    "dangling wtf_free slot {w} >= len {}",
                    vm.atoms.wtf.len()
                );
                assert!(seen.insert(w), "duplicate wtf_free slot {w}");
            }
            // Subsequent allocations and in-place appends reuse freed slots cleanly without panic.
            let next = vm.atoms.alloc_units(&[0xD83D, 0x0078]);
            assert_eq!(vm.atoms.sref(next).utf16(), [0xD83D, 0x0078]);
            vm.atoms.set_builder(next);
            let ch = vm.atoms.alloc_static("!");
            vm.atoms.push_in_place(next, ch);
            assert_eq!(vm.atoms.sref(next).utf16(), [0xD83D, 0x0078, 0x0021]);
            assert_eq!(vm.atoms.get(b), "\u{10000}");
            vm.pop();
            vm.pop();
        }

        // Case B: Builder sits directly below the dead tail and performs repeated `push_in_place`
        // appends mid-`AuxTrim::Wtf` (first releasing its slot while scanning, then popping from
        // `wtf_free` on subsequent appends).
        {
            let mut vm = test_vm();
            let live_b = vm.atoms.alloc_units(&[0xD800, 0x0061]);
            vm.atoms.set_builder(live_b);
            vm.push(Value::Str(live_b));
            let ch = vm.atoms.alloc_static("z");
            vm.push(Value::Str(ch));
            for i in 0..2_000u16 {
                vm.atoms.alloc_units(&[0xDC00, 0x0041 + (i % 26)]);
            }
            while !matches!(vm.atoms.gc.aux_trim.as_deref(), Some(AuxTrim::Wtf(t)) if t.scanning) {
                let b_work = if vm.gc.phase == Phase::Sweep {
                    512
                } else {
                    MAX_WORK
                };
                step(&mut vm, b_work);
                assert!(vm.gc.phase != Phase::Idle, "expected AuxTrim::Wtf scanning");
            }
            step(&mut vm, 500);
            assert!(
                matches!(vm.atoms.gc.aux_trim.as_deref(), Some(AuxTrim::Wtf(t)) if t.scanning && t.lo < t.hi)
            );
            // First append frees slot 0 (stopping downward scan); follow-up appends also pop from `wtf_free`.
            vm.atoms.push_in_place(live_b, ch);
            while matches!(vm.atoms.gc.aux_trim.as_deref(), Some(AuxTrim::Wtf(_))) {
                vm.atoms.push_in_place(live_b, ch);
                step(&mut vm, 500);
            }
            let expected_len16 = vm.atoms.sref(live_b).len16();
            while vm.gc.phase != Phase::Idle {
                step(&mut vm, 500);
            }
            let units = vm.atoms.sref(live_b).utf16();
            assert_eq!(units.len(), expected_len16);
            assert_eq!(&units[..2], &[0xD800, 0x0061]);
            assert!(units[2..].iter().all(|&u| u == b'z' as u16));

            let mut seen = std::collections::HashSet::new();
            for &w in &vm.atoms.gc.wtf_free {
                assert!(
                    (w as usize) < vm.atoms.wtf.len(),
                    "dangling wtf_free slot {w} >= len {}",
                    vm.atoms.wtf.len()
                );
                assert!(seen.insert(w), "duplicate wtf_free slot {w}");
                assert!(vm.atoms.wtf[w as usize].is_empty());
            }
            let live_idx = vm.atoms.buf(live_b).wtf_index().unwrap() as u32;
            assert!(
                !seen.contains(&live_idx),
                "live builder wtf slot on free list"
            );

            // Drain `wtf_free` via `alloc_units` and ensure `live_b` is untouched.
            let holes = vm.atoms.gc.wtf_free.len();
            for _ in 0..holes.saturating_add(4) {
                let s = vm.atoms.alloc_units(&[0xD801, 0x0030]);
                assert_eq!(vm.atoms.sref(s).utf16(), [0xD801, 0x0030]);
            }
            vm.atoms.push_in_place(live_b, ch);
            assert_eq!(vm.atoms.sref(live_b).len16(), expected_len16 + 1);
            vm.pop();
            vm.pop();
        }
    }

    #[test]
    fn repeated_string_shading_during_marking_does_not_grow_pending() {
        let mut vm = test_vm();
        let s = vm.string_val("cached_string_value".to_owned());
        let Value::Str(sid) = s else {
            panic!("expected string");
        };
        vm.gc_start();
        assert!(vm.heap.marking);
        let delta = sid as usize - vm.atoms.base_bufs as usize;
        assert_eq!(vm.atoms.gc.color.get(delta), Some(WHITE));
        let pending_before = vm.heap.marks.pending.len();
        for _ in 0..10_000 {
            vm.gc_shade_value(s);
        }
        assert_eq!(vm.atoms.gc.color.get(delta), Some(BLACK));
        assert_eq!(vm.heap.marks.pending.len(), pending_before);
    }

    /// Two thirds of the keys of a `WeakMap` die, their values pointing back at them; the rest stay, with a
    /// reverse-ordered chain kept by its first key. The run saves at `pause`; resumed, it churns entries whose keys
    /// die and reports what it finds at `probe`. `DEAD` adds entries whose keys die with no safe point after them,
    /// so no cycle can have deleted them by `pause`, even in the stress mode.
    #[cfg(feature = "compiler")]
    const WEAK_RESUME: &str = r#"
        function setup() {
          const wm = new WeakMap()
          const ws = new WeakSet()
          const keep = []
          for (let i = 0; i < 300; i++) {
            const k = { i }
            wm.set(k, { v: i, self: k, text: "t" + i })
            ws.add(k)
            if (i % 3 === 0) keep.push(k)
          }
          const ks = []
          for (let i = 0; i < 50; i++) ks.push({ c: i })
          wm.set(ks[49], { end: 1 })
          for (let i = 49; i > 0; i--) wm.set(ks[i - 1], ks[i])
          return [wm, ws, keep, ks[0]]
        }
        const [wm, ws, keep, head] = setup()
        DEAD
        await pause()
        function churn() {
          for (let r = 0; r < 3000; r++) {
            wm.set({ r }, [r])
            ws.add({ r })
            for (let j = 0; j < 20; j++) [j]
          }
        }
        churn()
        let bad = 0
        for (const k of keep) {
          const v = wm.get(k)
          if (v.v !== k.i || v.self !== k || v.text !== "t" + k.i || !ws.has(k)) bad++
        }
        let n = 0
        let k = head
        while (wm.has(k)) {
          k = wm.get(k)
          n++
        }
        await probe(JSON.stringify([keep.length, bad, n, k.end]))
    "#;

    /// `pause` waits for good in the run that saves and returns at once in the resumed one; `probe` keeps what it
    /// gets and waits for good.
    #[cfg(feature = "compiler")]
    fn weak_runtime(resumed: bool, seen: Arc<Mutex<Option<String>>>) -> crate::Runtime {
        use crate::{HostFunction, HostValue};
        crate::Runtime::make().globals(move |_| {
            let seen = seen.clone();
            [
                (
                    "pause",
                    HostFunction::new_async(move |_, _| async move {
                        if !resumed {
                            std::future::pending::<()>().await;
                        }
                        Ok(HostValue::Undefined)
                    })
                    .idempotent(),
                ),
                (
                    "probe",
                    HostFunction::new_async(move |args, _| {
                        if let Some(HostValue::String(s)) = args.first() {
                            *seen.lock().unwrap() = s.as_str().map(str::to_owned);
                        }
                        async {
                            std::future::pending::<()>().await;
                            Ok(HostValue::Undefined)
                        }
                    })
                    .idempotent(),
                ),
            ]
        })
    }

    #[cfg(feature = "compiler")]
    use std::sync::{Arc, Mutex};

    /// Where in a cycle the run is saved.
    #[cfg(feature = "compiler")]
    #[derive(Clone, Copy, Debug)]
    enum Stop {
        /// Marking, partway through a `WeakMap`'s entries, with values waiting for their keys.
        MarkScan,
        /// Marking, with values a key released still to mark.
        MarkReleased,
        /// Partway through a table in `SweepWeak`: some dead entries deleted, some not.
        SweepWeak,
        /// Partway through `Sweep`, the weak tables swept.
        Sweep,
    }

    #[cfg(feature = "compiler")]
    const STOPS: [Stop; 4] = [
        Stop::MarkScan,
        Stop::MarkReleased,
        Stop::SweepWeak,
        Stop::Sweep,
    ];

    #[cfg(feature = "compiler")]
    fn reached(vm: &Vm, stop: Stop) -> bool {
        let w = vm.gc.weak.as_deref();
        let marking = vm.gc.phase == Phase::Mark && vm.heap.marking;
        match stop {
            Stop::MarkScan => w.is_some_and(|w| {
                marking
                    && w.at.1 > 0
                    && !w.parked.is_empty()
                    && w.tables
                        .get(w.at.0)
                        .is_some_and(|&id| matches!(vm.heap[id as usize].kind, Kind::WeakMap(_)))
            }),
            Stop::MarkReleased => marking && w.is_some_and(|w| !w.released.is_empty()),
            Stop::SweepWeak => {
                vm.gc.phase == Phase::Mark && !vm.heap.marking && w.is_some_and(|w| w.at.1 > 0)
            }
            Stop::Sweep => {
                let (at, end) = vm.gc.obj_sweep;
                vm.gc.phase == Phase::Sweep && at > vm.snapshot_base.heap && at < end
            }
        }
    }

    /// One step of at most `budget` work, whatever the debt.
    fn step(vm: &mut Vm, budget: usize) {
        match vm.gc.phase {
            Phase::Idle => vm.gc_start(),
            Phase::Mark if vm.heap.marking => vm.gc_mark(budget),
            Phase::Mark => vm.gc_sweep_weak(budget),
            Phase::Sweep => vm.gc_sweep(budget),
        }
    }

    /// Ends the cycle in progress, then runs a whole one.
    #[cfg(feature = "compiler")]
    fn full_cycle(vm: &mut Vm) {
        for _ in 0..2 {
            step(vm, usize::MAX / 2);
            while vm.gc.phase != Phase::Idle {
                step(vm, usize::MAX / 2);
            }
        }
    }

    /// The live entries of the run's `WeakMap` and of its `WeakSet`.
    #[cfg(feature = "compiler")]
    fn weak_sizes(vm: &Vm) -> (usize, usize) {
        let (mut map, mut set) = (0, 0);
        for o in vm.heap.iter() {
            match &o.kind {
                Kind::WeakMap(m) => map += m.live,
                Kind::WeakSet(m) => set += m.live,
                _ => {}
            }
        }
        (map, set)
    }

    /// A run saved in the middle of each phase that touches weak tables resumes in another process: the live entries
    /// are all there, chain and values, and the next cycle deletes the dead ones. The run that saved goes on just as
    /// well. With `PSYCHOSCRIPT_GC_STRESS=1` the resumed runs collect at every safe point.
    #[cfg(feature = "compiler")]
    #[test]
    fn weak_maps_resume_from_the_middle_of_a_cycle() {
        if let Some(dir) = std::env::var_os("PSYCHOSCRIPT_TEST_WEAK_RESUME") {
            return resume_saved(std::path::Path::new(&dir));
        }
        let dir = std::env::temp_dir().join(format!("psychoscript-weak-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for stop in STOPS {
            let rt = weak_runtime(false, Arc::default());
            let dead =
                "wm.set({ dead: 1 }, { text: 'dead' + keep.length }); ws.add({});".repeat(20);
            let code = WEAK_RESUME.replace("DEAD", &dead);
            let mut program = rt.program(code.as_str(), &crate::ProgramOptions::new());
            assert!(program.poll_once(), "the run waits at pause");
            let vm = program.vm();
            let (map, set) = weak_sizes(vm);
            assert!(
                map >= 170 && set >= 120,
                "{stop:?}: {map} and {set} entries at pause"
            );
            // The cycle a step or the wait began ends first.
            while vm.gc.phase != Phase::Idle {
                step(vm, usize::MAX / 2);
            }
            let mut steps = 0;
            while !reached(vm, stop) {
                step(
                    vm,
                    if matches!(stop, Stop::MarkReleased) {
                        1
                    } else {
                        4
                    },
                );
                steps += 1;
                assert!(
                    steps < 1_000_000 && (steps == 1 || vm.gc.phase != Phase::Idle),
                    "{stop:?} not reached"
                );
            }
            let bytes = crate::to_bytes(&program.capture());
            std::fs::write(dir.join(format!("{stop:?}")), bytes).unwrap();
            let vm = program.vm();
            full_cycle(vm);
            assert_eq!(weak_sizes(vm), (150, 100), "{stop:?}: the run that saved");
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "collector::tests::weak_maps_resume_from_the_middle_of_a_cycle",
                "--exact",
                "--test-threads=1",
            ])
            .env("PSYCHOSCRIPT_TEST_WEAK_RESUME", &dir)
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "resumed in another process:\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[cfg(feature = "compiler")]
    fn resume_saved(dir: &std::path::Path) {
        for stop in STOPS {
            let bytes = std::fs::read(dir.join(format!("{stop:?}"))).unwrap();
            let seen = Arc::new(Mutex::new(None));
            let rt = weak_runtime(true, seen.clone());
            let mut program = rt.resume_bytes(&bytes).unwrap();
            for _ in 0..1000 {
                if seen.lock().unwrap().is_some() {
                    break;
                }
                assert!(program.poll_once(), "{stop:?}: the resumed run ended early");
            }
            assert_eq!(
                seen.lock().unwrap().as_deref(),
                Some("[100,0,50,1]"),
                "{stop:?}: what the resumed run found"
            );
            let vm = program.vm();
            full_cycle(vm);
            assert_eq!(
                weak_sizes(vm),
                (150, 100),
                "{stop:?}: after the resumed run's cycle"
            );
        }
    }

    #[test]
    fn gc_live_exit_is_bounded_reclaims_dead_slots_and_handles_edge_cases() {
        let mut vm = test_vm();

        // Retain 60,000 live objects and establish an exact `gc.live` baseline.
        let live_count = 60_000usize;
        let dead_count = 50_000usize;
        let mut keep = Vec::with_capacity(live_count);
        for _ in 0..live_count {
            keep.push(Slot::pack(Value::Obj(
                vm.alloc(Obj::new(None, Kind::Ordinary)),
            )));
        }
        let holder = vm.alloc(Obj::new(None, Kind::Array(keep)));
        vm.push(Value::Obj(holder));
        collect_full(&mut vm);
        let expected_live = vm.gc_used();

        if stress() {
            // In stress mode `gc_live_exit` only polls string requests and honors `gc_point`.
            let _ = vm.string_of_str("stress_poll_test");
            vm.atoms.gc.wanted = true;
            vm.gc_live_exit(expected_live);
            assert!(!vm.atoms.gc.wanted);
            vm.pop();
            return;
        }

        // Below `live + max(IDLE_ROOM, live / 2)`: early return leaves GC idle.
        for _ in 0..100 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let low_used = vm.gc_used();
        vm.gc_live_exit(expected_live);
        assert!(vm.gc.phase == Phase::Idle);
        assert_eq!(vm.gc_used(), low_used);

        // Add remaining dead slots (~110k total: >= live + live / 2, < trigger, <= IDLE_MAX).
        for _ in 0..(dead_count - 100) {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        let used = vm.gc_used();
        assert!(used <= IDLE_MAX && used < vm.gc.trigger);
        assert!(vm.gc.phase == Phase::Idle);

        // While `gc_busy()`, `gc_live_exit` returns without starting collection or clearing suspend.
        vm.json_walk = 1;
        vm.gc_live_exit(used);
        assert!(vm.gc.phase == Phase::Idle);
        vm.json_walk = 0;

        // Collector-owned suspend request clears cleanly after a single incremental start step.
        vm.gc_request();
        assert!(vm.gc.owns_suspend && vm.suspend_wanted);
        vm.gc_live_exit(used);
        assert!(
            vm.gc.phase != Phase::Idle,
            "single gc_live_exit should advance incrementally instead of finishing the whole cycle"
        );
        assert!(!vm.gc.requested);
        assert!(!vm.gc.owns_suspend);
        assert!(!vm.suspend_wanted);

        // Mid-cycle `debt >= 768` consumes MAX_WORK/MUL (512) and re-arms `gc_request()`.
        vm.gc.debt = 768;
        vm.gc.requested = false;
        vm.gc_live_exit(used);
        assert!(vm.gc.phase != Phase::Idle);
        assert_eq!(vm.gc.debt, 256);
        assert!(vm.gc.requested);
        assert!(vm.gc.owns_suspend);
        assert!(vm.suspend_wanted);

        // `atoms.gc.debt` must not be inflated by a redundant `gc.debt.max(STEP)`:
        // 600 - 512 = 88 (< STEP), so `gc.requested` must clear rather than re-arming.
        vm.gc.debt = 0;
        vm.atoms.gc.debt = 600;
        vm.gc.requested = false;
        vm.gc_live_exit(used);
        assert_eq!(vm.gc.debt, 88);
        assert!(!vm.gc.requested);
        assert!(!vm.gc.owns_suspend);
        assert!(!vm.suspend_wanted);

        // An externally owned `suspend_wanted` flag must remain untouched across `gc_live_exit`.
        vm.suspend_wanted = true;
        let mut steps = 3usize;
        while vm.gc.phase != Phase::Idle {
            vm.gc_live_exit(used);
            steps += 1;
            assert!(steps < 1_000, "gc_live_exit did not converge to Idle");
        }
        assert!(
            steps >= 5,
            "expected multi-step incremental idle cycle, got {steps}"
        );
        assert_eq!(
            vm.gc_used(),
            expected_live,
            "expected all {dead_count} dead slots to be reclaimed"
        );
        assert!(!vm.gc.requested);
        assert!(!vm.gc.owns_suspend);
        assert!(
            vm.suspend_wanted,
            "external suspend_wanted must be preserved"
        );
        vm.suspend_wanted = false;

        // Above `IDLE_MAX` but below `trigger` with no request: early return leaves GC idle.
        let mut big = Vec::with_capacity(IDLE_MAX - live_count + 1_024);
        for _ in 0..(IDLE_MAX - live_count + 1_024) {
            big.push(Slot::pack(Value::Obj(
                vm.alloc(Obj::new(None, Kind::Ordinary)),
            )));
        }
        let big_holder = vm.alloc(Obj::new(None, Kind::Array(big)));
        vm.push(Value::Obj(big_holder));
        collect_full(&mut vm);
        let big_used = vm.gc_used();
        assert!(big_used > IDLE_MAX && big_used < vm.gc.trigger);
        vm.gc.requested = false;
        vm.gc_live_exit(big_used);
        assert!(
            vm.gc.phase == Phase::Idle,
            "used > IDLE_MAX below trigger without request must stay Idle"
        );
        vm.pop();
        vm.pop();
    }

    #[test]
    fn gc_live_exit_bounds_sustained_object_and_string_bursts_below_half_caps() {
        let mut vm = test_vm();

        // 10,000 transient objects/frame * 200 frames = 2,000,000 (= DEFAULT_MAX_OBJECTS).
        for _ in 0..200 {
            let before = vm.gc_used();
            for _ in 0..10_000 {
                vm.alloc(Obj::new(None, Kind::Ordinary));
            }
            vm.gc_live_exit(before);
            assert!(vm.fatal.is_none(), "unexpected fatal: {:?}", vm.fatal);
            assert!(
                vm.heap.len() < crate::vm::DEFAULT_MAX_OBJECTS / 2,
                "heap grew past half cap: {}",
                vm.heap.len()
            );
        }

        // 10,000 pure-Rust string allocations/frame * 150 frames = 1,500,000 strings.
        for _ in 0..150 {
            let before = vm.gc_used();
            for _ in 0..10_000 {
                let _ = vm.string_of_str("transient_str");
            }
            vm.gc_live_exit(before);
            assert!(vm.fatal.is_none(), "unexpected fatal: {:?}", vm.fatal);
            assert!(
                vm.atoms.bufs_len() < crate::vm::DEFAULT_MAX_STRINGS / 2,
                "string arena grew past half cap: {}",
                vm.atoms.bufs_len()
            );
        }
    }

    #[test]
    fn live_exit_lowers_aux_small_and_delta_map_floors_without_oscillation() {
        let mut vm = test_vm();
        let base = vm.snapshot_base;
        assert!(vm.atoms.base.is_some());

        // 1. Spike objects (10 chunks), cells, strings, atoms, delta map, `arg_pool`, `ObjIds`,
        //    and small tables.
        for i in 0..8_000 {
            vm.gc_new_cell();
            vm.atoms.intern(&format!("live_exit_atom_{i}"));
            vm.atoms.alloc(format!("live_exit_str_{i}"));
        }
        let oid_ids: Vec<Id> = (0..500)
            .map(|_| vm.alloc(Obj::new(None, Kind::Ordinary)))
            .collect();
        {
            let mut oids_slot = vm.object_ids.borrow_mut();
            let oids = oids_slot.get_or_insert_with(Box::default);
            for id in oid_ids {
                oids.get_or_assign(id);
            }
        }
        while vm.heap.chunk_count() < 10 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        vm.concat_parts.reserve(256);
        vm.arg_pool.push(Vec::with_capacity(256));
        assert!(vm.cells.capacity() > ARENA_SHRINK_FLOOR);
        assert!(vm.atoms.bufs.capacity() > ARENA_SHRINK_FLOOR);
        assert!(vm.atoms.atom_str.capacity() > ARENA_SHRINK_FLOOR);
        assert!(vm.atoms.map.capacity() > MAP_SHRINK_FLOOR);
        assert!(vm.concat_parts.capacity() >= 256);

        // `LiveExit` trims 10 chunks to 2 (retaining one full `HEAP_CHUNK` of free headroom),
        // lowers auxiliary arenas to `LIVE_EXIT_AUX_SHRINK_FLOOR` (1,024), tightens `from_base`
        // delta maps to `<= DELTA_MAP_SHRINK_FLOOR` (128), lowers `ObjIds` to `<= 64`, keeps
        // `arg_pool` inner vecs at `<= 32`, and shrinks small tables to `16`.
        vm.gc.shrink_mode.upgrade(GcShrinkMode::LiveExit);
        finish_cycle(&mut vm);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        assert_eq!(vm.heap.chunk_count(), 2);
        let cells_target = shrink_vec_target(base.cells, LIVE_EXIT_AUX_SHRINK_FLOOR);
        let bufs_target = shrink_vec_target(vm.atoms.bufs.len(), LIVE_EXIT_AUX_SHRINK_FLOOR);
        let atoms_target = shrink_vec_target(vm.atoms.atom_str.len(), LIVE_EXIT_AUX_SHRINK_FLOOR);
        assert!(vm.cells.capacity() <= cells_target);
        assert!(
            vm.gc.cell_color.capacity()
                <= shrink_color_target(base.cells, LIVE_EXIT_AUX_SHRINK_FLOOR)
        );
        assert!(vm.gc.cell_free.capacity() <= LIVE_EXIT_AUX_SHRINK_FLOOR);
        assert!(vm.atoms.bufs.capacity() <= bufs_target);
        assert!(
            vm.atoms.gc.color.capacity()
                <= shrink_color_target(vm.atoms.bufs.len(), LIVE_EXIT_AUX_SHRINK_FLOOR)
        );
        assert!(vm.atoms.gc.free.capacity() <= LIVE_EXIT_AUX_SHRINK_FLOOR);
        assert!(vm.atoms.atom_str.capacity() <= atoms_target);
        assert!(vm.atoms.atom_index.capacity() <= atoms_target);
        assert!(vm.atoms.gc.atom_free.capacity() <= LIVE_EXIT_AUX_SHRINK_FLOOR);
        assert!(vm.atoms.map.capacity() <= DELTA_MAP_SHRINK_FLOOR);
        assert!(
            vm.heap.marks.color.capacity()
                <= shrink_color_target(vm.heap.len(), LIVE_EXIT_AUX_SHRINK_FLOOR)
        );
        assert!(
            vm.gc.free.capacity()
                <= shrink_vec_target(vm.gc.free.len(), LIVE_EXIT_AUX_SHRINK_FLOOR)
        );
        assert!(vm.concat_parts.capacity() <= LIVE_EXIT_SMALL_FLOOR);
        assert_eq!(vm.arg_pool.len(), 1);
        assert!(vm.arg_pool[0].capacity() <= LIVE_EXIT_ARG_INNER_FLOOR);
        let oids_cap = vm.object_ids.borrow().as_deref().unwrap().capacity();
        assert!(
            oids_cap <= LIVE_EXIT_OBJ_IDS_SHRINK_FLOOR,
            "LiveExit must tighten ObjIds to <= {LIVE_EXIT_OBJ_IDS_SHRINK_FLOOR}, got {oids_cap}"
        );

        // Settled `LiveExit` must not re-trigger `needs_aux_trim()`.
        vm.gc.shrink_mode.upgrade(GcShrinkMode::LiveExit);
        assert!(!vm.needs_aux_trim());
        vm.gc.shrink_mode = GcShrinkMode::Compute;

        // 2. Late `Compute -> LiveExit` upgrade while yielded mid-`AuxTrim::Shrink(k >= 1)` (after
        //    `k = 0` already shrank `atoms.bufs` to `ARENA_SHRINK_FLOOR`) re-runs `AuxTrim` under
        //    `LiveExit` and trims excess chunks in the same single cycle.
        for i in 0..8_000 {
            vm.gc_new_cell();
            vm.atoms.intern(&format!("late_live_exit_atom_{i}"));
            vm.atoms.alloc(format!("late_live_exit_str_{i}"));
        }
        while vm.heap.chunk_count() < 10 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        vm.gc_start_for_test();
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        let mut guard = 0usize;
        while !matches!(
            vm.atoms.gc.aux_trim.as_deref(),
            Some(AuxTrim::Shrink(k)) if *k >= 1
        ) {
            let b = if vm.gc.phase == Phase::Sweep {
                1024
            } else {
                MAX_WORK
            };
            step(&mut vm, b);
            guard += 1;
            assert!(
                guard < 40_000 && vm.gc.phase != Phase::Idle,
                "expected Compute cycle to yield inside AuxTrim::Shrink(k >= 1)"
            );
        }
        assert!(vm.gc.trim.is_none());
        assert_eq!(vm.heap.chunk_count(), 10);
        assert!(vm.atoms.bufs.capacity() >= ARENA_SHRINK_FLOOR);

        vm.gc.shrink_mode.upgrade(GcShrinkMode::LiveExit);
        finish_cycle(&mut vm);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        assert!(vm.atoms.gc.aux_trim.is_none());
        assert_eq!(vm.heap.chunk_count(), 2);
        assert!(vm.atoms.bufs.capacity() <= LIVE_EXIT_AUX_SHRINK_FLOOR);
        assert!(vm.atoms.atom_str.capacity() <= LIVE_EXIT_AUX_SHRINK_FLOOR);
        assert!(vm.atoms.map.capacity() <= DELTA_MAP_SHRINK_FLOOR);
        assert!(vm.cells.capacity() <= cells_target);
        vm.gc.shrink_mode.upgrade(GcShrinkMode::LiveExit);
        assert!(!vm.needs_aux_trim());
        vm.gc.shrink_mode = GcShrinkMode::Compute;
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn standalone_program_host_wait_keeps_idle_shrink_mode_behavior() {
        if stress() {
            return;
        }
        let rt = crate::Runtime::make().globals(|_| {
            [(
                "pause",
                crate::HostFunction::new_async(|_, _| async {
                    std::future::pending::<()>().await;
                    Ok(crate::HostValue::Undefined)
                })
                .idempotent(),
            )]
        });
        let code = r#"
            let n = 0;
            for (let i = 0; i < 8500; i++) n += ({ i }).i;
            let len = 0;
            for (let i = 0; i < 5000; i++) len += ("idle_s_" + i).length;
            await pause();
            return n + len;
        "#;
        let mut program = rt.program(code, &crate::ProgramOptions::new());
        assert!(program.poll_once(), "program should wait at pause()");
        let vm = program.vm();
        assert!(vm.gc.phase == Phase::Idle);
        assert_eq!(vm.gc.shrink_mode, GcShrinkMode::Compute);
        // Confirm `gc_idle()` actually completed a collection cycle (reclaiming dead slots onto
        // `gc.free` and updating `gc.live`) while keeping `GcShrinkMode::Idle` headroom.
        assert!(
            vm.gc.live > 0 && vm.gc.free_len() >= 8_000,
            "expected standalone Program host-wait gc_idle() to collect dead burst: live={}, free={}",
            vm.gc.live,
            vm.gc.free_len()
        );
        // Standalone `Program` host-waits stay on `GcShrinkMode::Idle`, keeping `IDLE_ROOM`
        // chunk headroom (>= 9 chunks) and `ARENA_SHRINK_FLOOR` (4,096) on auxiliary arenas.
        assert!(
            vm.heap.chunk_count() >= 9,
            "standalone Program host-wait must keep Idle chunk headroom (>= 9 chunks), got {}",
            vm.heap.chunk_count()
        );
        assert!(
            vm.atoms.bufs.capacity() >= ARENA_SHRINK_FLOOR,
            "standalone Program host-wait must keep ARENA_SHRINK_FLOOR ({ARENA_SHRINK_FLOOR}), got {}",
            vm.atoms.bufs.capacity()
        );
    }

    #[test]
    fn delta_hash_table_gc_sweep_no_atom_holes_slot_reuse_and_shrink_rehash() {
        let mut vm = test_vm();

        // Root a low batch of live delta atoms (both owned and grow-backed).
        let mut live_low = Vec::new();
        for i in 0..32u32 {
            let key = format!("live_low_{i}");
            let id = vm.atoms.alloc_str(&key);
            let a = vm.atoms.intern_id(id);
            vm.global_map.insert(a, Value::Num(i as f64));
            live_low.push((key, a));
        }

        // Intern a large transient spike of dead delta atoms (mix of owned & grow-backed).
        let mut dead_keys = Vec::with_capacity(2_048);
        for i in 0..2_048u32 {
            let key = format!("dead_hole_{i}");
            if i % 2 == 0 {
                let id = vm.atoms.alloc_str(&key);
                vm.atoms.intern_id(id);
            } else {
                vm.atoms.intern(&key);
            }
            dead_keys.push(key);
        }

        // Root a high sentinel atom AFTER the dead spike so interior NO_ATOM holes remain after
        // tail trimming and must be skipped cleanly during HashTable::shrink_to rehashing.
        let high_key = "live_high_sentinel".to_owned();
        let high_atom = vm.atoms.intern(&high_key);
        vm.global_map.insert(high_atom, Value::Num(999.0));

        let peak_cap = vm.atoms.map.capacity();
        assert!(peak_cap > MAP_SHRINK_FLOOR);

        // Full GC sweeps dead atoms (leaving interior NO_ATOM holes) and shrinks HashTable<Atom>.
        collect_full(&mut vm);

        assert!(
            vm.atoms.atom_str.contains(&NO_ATOM),
            "expected interior NO_ATOM holes below high sentinel atom"
        );
        assert!(
            !vm.atoms.gc.atom_free.is_empty(),
            "expected swept dead atoms queued for slot reuse"
        );
        assert!(
            vm.atoms.map.capacity() < peak_cap,
            "expected HashTable<Atom> to shrink after sweeping spike: cap={}, peak={peak_cap}",
            vm.atoms.map.capacity()
        );

        for (key, a) in &live_low {
            assert_eq!(vm.atoms.lookup(key), Some(*a));
            assert_eq!(vm.atoms.text(*a), key);
        }
        assert_eq!(vm.atoms.lookup(&high_key), Some(high_atom));
        assert_eq!(vm.atoms.text(high_atom), high_key);
        for key in &dead_keys {
            assert_eq!(vm.atoms.lookup(key), None);
        }

        // Intern new atoms while freed slots exist (exercising `insert_atom_slow` slot reuse),
        // root them, then trigger another grow + shrink_map rehash and full GC cycle.
        let atoms_len_before_reuse = vm.atoms.atoms_len();
        let mut reused = Vec::new();
        for i in 0..64u32 {
            let key = format!("reused_atom_{i}");
            let a = vm.atoms.intern(&key);
            assert!(
                (a as usize) < atoms_len_before_reuse,
                "expected new atom {key} ({a}) to reuse freed slot < {atoms_len_before_reuse}"
            );
            vm.global_map.insert(a, Value::Num(i as f64));
            reused.push((key, a));
        }

        vm.atoms.reserve_map(2_048);
        vm.atoms.shrink_map(0);
        collect_full(&mut vm);

        for (key, a) in live_low.iter().chain(reused.iter()) {
            assert_eq!(vm.atoms.lookup(key), Some(*a));
            assert_eq!(vm.atoms.text(*a), key);
        }
        assert_eq!(vm.atoms.lookup(&high_key), Some(high_atom));
        assert_eq!(vm.atoms.text(high_atom), high_key);
    }

    #[test]
    fn compact_strbuf_builder_grow_sweep_reuse_and_live_exit_shrink() {
        let mut vm = test_vm();
        let chunk = vm.atoms.alloc_static("_piece");
        vm.push(Value::Str(chunk));

        // 1. One unrooted builder hole and one rooted live builder promoted from Owned -> Grow.
        let hole_builder = vm.atoms.alloc("hole_b".to_owned());
        vm.atoms.set_builder(hole_builder);
        vm.atoms.push_in_place(hole_builder, chunk);
        let hole_grow = vm
            .atoms
            .buf(hole_builder)
            .grow_index()
            .expect("hole builder in grow");

        let live_builder = vm.atoms.alloc("live_b".to_owned());
        vm.atoms.set_builder(live_builder);
        vm.atoms.push_in_place(live_builder, chunk);
        vm.atoms.push_in_place(live_builder, chunk);
        assert_eq!(vm.atoms.get(live_builder), "live_b_piece_piece");
        vm.atoms.clear_builder(live_builder);
        assert!(!vm.atoms.is_builder(live_builder));
        vm.push(Value::Str(live_builder));

        // 2. Rooted lone-surrogate WTF-16 string alongside dead WTF-16 and builder spikes.
        let live_wtf = vm.atoms.alloc_units(&[0xD800, 0x0058]);
        vm.push(Value::Str(live_wtf));

        for i in 0..200u32 {
            let b = vm.atoms.alloc(format!("dead_builder_{i}"));
            vm.atoms.set_builder(b);
            vm.atoms.push_in_place(b, chunk);
            vm.atoms.clear_builder(b);
        }
        for i in 0..200u16 {
            let _ = vm.atoms.alloc_units(&[0xD801, 0x0041 + (i % 26)]);
        }
        for i in 0..5_000u32 {
            let _ = vm.atoms.alloc(format!("dead_plain_{i}"));
        }

        let peak_grow_cap = vm.atoms.grow.capacity();
        let peak_wtf_cap = vm.atoms.wtf.capacity();
        let peak_bufs_cap = vm.atoms.bufs.capacity();
        assert!(peak_grow_cap > GROW_SHRINK_FLOOR);
        assert!(peak_wtf_cap > GROW_SHRINK_FLOOR);
        assert!(peak_bufs_cap > ARENA_SHRINK_FLOOR);

        // 3. `LiveExit` sweeps dead builders/wtfs, frees their `grow` slots, and shrinks `grow`,
        //    `wtf`, and `bufs` capacities down to their floors; `Full` settles cleanly too.
        vm.gc.shrink_mode.upgrade(GcShrinkMode::LiveExit);
        collect_full(&mut vm);
        assert!(
            vm.atoms.grow.capacity() <= GROW_SHRINK_FLOOR
                && vm.atoms.grow.capacity() < peak_grow_cap,
            "expected LiveExit grow shrink <= {GROW_SHRINK_FLOOR}, got {}",
            vm.atoms.grow.capacity()
        );
        assert!(
            vm.atoms.bufs.capacity()
                <= shrink_vec_target(vm.atoms.bufs.len(), LIVE_EXIT_AUX_SHRINK_FLOOR),
            "expected LiveExit bufs shrink, got {}",
            vm.atoms.bufs.capacity()
        );
        vm.gc_collect_full();

        assert_eq!(vm.atoms.get(live_builder), "live_b_piece_piece");
        assert_eq!(vm.atoms.sref(live_wtf).utf16(), [0xD800, 0x0058]);
        assert!(
            vm.atoms.grow.capacity() <= GROW_SHRINK_FLOOR
                && vm.atoms.grow.capacity() < peak_grow_cap,
            "expected grow to shrink <= {GROW_SHRINK_FLOOR}, got {} (peak {peak_grow_cap})",
            vm.atoms.grow.capacity()
        );
        assert!(
            vm.atoms.wtf.capacity() <= GROW_SHRINK_FLOOR && vm.atoms.wtf.capacity() < peak_wtf_cap,
            "expected wtf to shrink <= {GROW_SHRINK_FLOOR}, got {} (peak {peak_wtf_cap})",
            vm.atoms.wtf.capacity()
        );
        let bufs_target = shrink_vec_target(vm.atoms.bufs.len(), FULL_AUX_SHRINK_FLOOR);
        assert!(
            vm.atoms.bufs.capacity() <= bufs_target && vm.atoms.bufs.capacity() < peak_bufs_cap,
            "expected bufs to shrink <= {bufs_target}, got {} (peak {peak_bufs_cap})",
            vm.atoms.bufs.capacity()
        );
        assert!(vm.atoms.gc.grow_free.contains(&hole_grow));
        assert!(vm.atoms.gc.free.contains(&hole_builder));

        // 4. Subsequent builder allocation reuses freed `bufs` and `grow` slots cleanly.
        let bufs_len_before = vm.atoms.bufs_len();
        let reused_b = vm.atoms.alloc("reused".to_owned());
        assert!((reused_b as usize) < bufs_len_before);
        vm.atoms.set_builder(reused_b);
        vm.atoms.push_in_place(reused_b, chunk);
        assert_eq!(vm.atoms.buf(reused_b).grow_index(), Some(hole_grow));
        assert_eq!(vm.atoms.get(reused_b), "reused_piece");
        vm.push(Value::Str(reused_b));

        // 5. Mid-`Phase::Mark` promotion of a rooted Owned builder into `Strings::grow` survives
        //    both the in-progress cycle and a subsequent full GC intact.
        let mid_b = vm.atoms.alloc("mid_mark".to_owned());
        vm.atoms.set_builder(mid_b);
        vm.push(Value::Str(mid_b));
        while vm.gc.phase != Phase::Mark {
            step(&mut vm, 1);
        }
        vm.atoms.push_in_place(mid_b, chunk);
        assert!(vm.atoms.buf(mid_b).grow_index().is_some());
        finish_cycle(&mut vm);
        vm.gc_collect_full();
        assert_eq!(vm.atoms.get(mid_b), "mid_mark_piece");
        assert_eq!(vm.atoms.get(reused_b), "reused_piece");
        assert_eq!(vm.atoms.get(live_builder), "live_b_piece_piece");
        assert_eq!(vm.atoms.sref(live_wtf).utf16(), [0xD800, 0x0058]);

        for _ in 0..5 {
            vm.pop();
        }
    }

    #[test]
    fn image_setup_keeps_gc_idle_with_zero_initial_limits() {
        // Exercises the real `builtins::image()` path directly under `PSYCHOSCRIPT_GC_STRESS=1`.
        let _ = crate::builtins::image();

        let mut atoms = Strings::new();
        atoms.gc_limit = usize::MAX;
        let mut vm = Vm::new_scratch(
            crate::host::RunHost::bare(),
            crate::Limits::default(),
            atoms,
        );
        // Simulate PSYCHOSCRIPT_GC_STRESS=1 starting limits before disabling GC for image build.
        vm.gc.obj_limit = 0;
        vm.gc.cell_limit = 0;
        vm.gc.trigger = 0;
        vm.disable_gc();
        vm.setup();
        assert!(!vm.atoms.gc.is_init());
        assert!(!vm.gc.requested);
        let frozen = std::mem::replace(&mut vm.atoms, Strings::new()).into_base();
        assert!(frozen.counts().0 > 0);
    }

    #[test]
    fn color_vec_bit_exact_ops_shrink_and_word_sweep() {
        for len in [0usize, 1, 31, 32, 33, 100] {
            let mut cv = ColorVec::new();
            cv.resize(len, WHITE);
            assert_eq!(cv.len(), len);
            assert_eq!(cv.get(len), None);
            for i in 0..len {
                assert_eq!(cv.get(i), Some(WHITE));
                let c = (i % 4) as u8;
                cv.set(i, c);
                assert_eq!(cv.get(i), Some(c));
                assert_eq!(cv.get_at(i), c);
            }
            for i in 0..len {
                assert_eq!(cv.get(i), Some((i % 4) as u8));
            }
            // Verify `push` matches a reference `Vec<u8>` across word boundaries.
            let mut pushed = ColorVec::new();
            let mut expected = Vec::with_capacity(len);
            for i in 0..len {
                let c = ((i * 3 + 1) % 4) as u8;
                pushed.push(c);
                expected.push(c);
            }
            assert_eq!(pushed.len(), len);
            for (i, &c) in expected.iter().enumerate() {
                assert_eq!(pushed.get(i), Some(c));
            }
        }

        // Non-white `resize` and `truncate` preserve lower slots and zero padding bits.
        let mut cv = ColorVec::new();
        cv.resize(5, GREY);
        cv.resize(10, FREE);
        cv.resize(32, BLACK);
        cv.resize(33, FREE);
        cv.resize(100, GREY);
        for i in 0..100 {
            let expected = match i {
                0..5 => GREY,
                5..10 => FREE,
                10..32 => BLACK,
                32 => FREE,
                _ => GREY,
            };
            assert_eq!(cv.get(i), Some(expected), "slot {i}");
        }
        for trunc in [33usize, 32, 31, 1, 0] {
            cv.truncate(trunc);
            assert_eq!(cv.len(), trunc);
            assert_eq!(cv.get(trunc), None);
            // Growing back with `WHITE` exposes zeroed trailing padding bits cleanly.
            let mut probe = cv.clone();
            probe.resize(trunc + 40, WHITE);
            for i in trunc..(trunc + 40) {
                assert_eq!(
                    probe.get(i),
                    Some(WHITE),
                    "padding after truncate({trunc}) at {i}"
                );
            }
        }

        // `transition_white` transitions `WHITE` once and rejects non-white / OOB slots.
        let mut tw = ColorVec::new();
        tw.resize(40, WHITE);
        assert!(tw.transition_white(0, GREY));
        assert!(!tw.transition_white(0, BLACK));
        assert_eq!(tw.get(0), Some(GREY));
        assert!(tw.transition_white(31, BLACK));
        assert!(tw.transition_white(32, GREY));
        assert!(!tw.transition_white(40, BLACK));
        tw.set(33, FREE);
        assert!(!tw.transition_white(33, BLACK));

        // `mark_prefix_black` / `clear_prefix_white` across partial and multi-word boundaries.
        for prefix in [0usize, 1, 31, 32, 33, 64, 100] {
            let mut pre = ColorVec::new();
            pre.resize(100, GREY);
            pre.mark_prefix_black(prefix);
            for i in 0..100 {
                let want = if i < prefix { BLACK } else { GREY };
                assert_eq!(pre.get(i), Some(want), "mark_prefix_black({prefix}) at {i}");
            }
            pre.clear_prefix_white(prefix);
            for i in 0..100 {
                let want = if i < prefix { WHITE } else { GREY };
                assert_eq!(
                    pre.get(i),
                    Some(want),
                    "clear_prefix_white({prefix}) at {i}"
                );
            }
        }

        // Word-at-a-time sweep fast path (`ALL_BLACK_WORD -> 0`, `ALL_FREE_WORD` skip, mixed fallback).
        let mut sw = ColorVec::new();
        sw.resize(100, WHITE);
        for i in 0..32 {
            sw.set(i, BLACK);
        }
        for i in 32..64 {
            sw.set(i, FREE);
        }
        for i in 64..96 {
            sw.set(i, BLACK);
        }
        sw.set(80, WHITE); // mixed word: must not fast-path
        assert!(!sw.try_skip_free_word(0, 100)); // all-BLACK must not skip
        assert!(!sw.try_skip_free_word(33, 100)); // unaligned
        assert!(!sw.try_skip_free_word(32, 63)); // short end
        assert!(sw.try_skip_free_word(32, 100)); // all-FREE skips
        assert!(!sw.try_skip_free_word(64, 100)); // mixed word
        assert!(!sw.try_sweep_uniform_word(1, 100)); // unaligned
        assert!(!sw.try_sweep_uniform_word(0, 31)); // short end
        assert!(sw.try_sweep_uniform_word(0, 100));
        for i in 0..32 {
            assert_eq!(sw.get(i), Some(WHITE));
        }
        assert!(sw.try_sweep_uniform_word(32, 100));
        for i in 32..64 {
            assert_eq!(sw.get(i), Some(FREE));
        }
        assert!(!sw.try_sweep_uniform_word(64, 100));
        assert_eq!(sw.get(64), Some(BLACK));
        assert_eq!(sw.get(80), Some(WHITE));

        // 2-bit density (-75% RAM) and 4× hysteresis shrink down to `FULL_AUX_SHRINK_FLOOR`.
        let mut big = ColorVec::new();
        big.resize(4096, WHITE);
        assert_eq!(big.heap_bytes(), big.capacity() / 4);
        assert_eq!(big.heap_bytes(), 1024);
        big.truncate(0);
        assert!(big.should_shrink(FULL_AUX_SHRINK_FLOOR));
        big.shrink_direct(FULL_AUX_SHRINK_FLOOR);
        assert!(big.capacity() <= shrink_color_target(0, FULL_AUX_SHRINK_FLOOR));
        assert_eq!(big.heap_bytes(), 16);
        assert!(!big.should_shrink(FULL_AUX_SHRINK_FLOOR));
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn shared_base_skip_preserves_weakmap_boot_cells_and_mid_mark_own_base() {
        // 1. BootImage with a mutable closure cell + boot key object: shared base stays immutable
        //    across full GC cycles while user WeakMaps keyed by `Object.prototype` / boot objects
        //    and mutated boot closure cells retain dynamic objects across multiple cycles.
        let boot_src = r#"
            void Object;
            void WeakMap;
            const { setCell, getCell } = (() => {
                let cellVal = null;
                return {
                    setCell(v) { cellVal = v; },
                    getCell() { return cellVal; },
                };
            })();
            const bootKey = { tag: "boot_key" };
            return { bootKey, setCell, getCell };
        "#;
        let boot_mod =
            crate::run::compile_module(boot_src, "shared_base_boot.js", false, 0, 1 << 20)
                .expect("compile boot module");
        let rt = crate::Runtime::make().boot_modules([boot_mod]);
        let mut session = rt
            .live_session("undefined;", &crate::ProgramOptions::new())
            .expect("live session");

        assert!(session.vm().heap.is_base_shared());
        assert!(session.vm().snapshot_base.cells > 0);
        assert_eq!(session.vm().grey_floor(GcShrinkMode::Full), 0);
        assert_eq!(
            session.vm().grey_floor(GcShrinkMode::LiveExit),
            LIVE_EXIT_SMALL_FLOOR
        );

        // Verify `gc_start` marks `0..base_len()` directly `BLACK` without pushing them to `grey`.
        let proto_id = session.vm().realm.object_proto;
        session.vm_mut().gc_start_for_test();
        assert!(session.vm().heap.is_base_shared());
        assert_eq!(
            session.vm().heap.marks.color.get(proto_id as usize),
            Some(BLACK)
        );
        assert!(!session.vm().heap.marks.grey.contains(&proto_id));
        session.collect_garbage();
        assert!(session.vm().heap.is_base_shared());

        // User WeakMap keyed by `Object.prototype` & `bootKey`, plus mutated boot closure cell.
        let wm_root = session
            .enter(|ctx| {
                let wm = ctx
                    .eval_module(
                        r#"
                        const wm = new WeakMap();
                        wm.set(Object.prototype, { n: 101 });
                        wm.set(bootKey, { n: 202 });
                        setCell({ v: 11 });
                        return wm;
                        "#,
                        "setup_wm_cell.js",
                    )
                    .expect("setup wm + cell");
                ctx.root(wm).expect("root wm")
            })
            .expect("enter setup");

        // Cycle 1: shared base remains immutable, WeakMap values and boot cell object survive.
        session.collect_garbage();
        assert!(
            session.vm().heap.is_base_shared(),
            "shared base must stay shared across WeakMap + boot-cell GC"
        );
        let check1 = session
            .enter(|ctx| {
                let wm = ctx.get_root(wm_root).expect("wm root");
                ctx.set_global("__wm", wm).expect("set __wm");
                let out = ctx
                    .eval_module(
                        r#"
                        const sum = __wm.get(Object.prototype).n + __wm.get(bootKey).n + getCell().v;
                        setCell({ v: 22 });
                        return sum;
                        "#,
                        "check_cycle1.js",
                    )
                    .expect("check cycle 1");
                out.as_f64()
            })
            .expect("enter cycle 1");
        assert_eq!(check1, Some(314.0));

        // Cycle 2: boot cell mutated again between cycles still re-traces its new dynamic value.
        session.collect_garbage();
        assert!(session.vm().heap.is_base_shared());
        let check2 = session
            .enter(|ctx| {
                let out = ctx
                    .eval_module(
                        "return __wm.get(Object.prototype).n + __wm.get(bootKey).n + getCell().v;",
                        "check_cycle2.js",
                    )
                    .expect("check cycle 2");
                out.as_f64()
            })
            .expect("enter cycle 2");
        assert_eq!(check2, Some(325.0));
        session.unroot(&[wm_root]);

        // 2. `own_base()` mid-mark SATB barrier: mutating a shared-base object mid-mark preserves
        //    both a newly allocated dynamic object and a pre-existing `WHITE` child object across
        //    the current cycle and subsequent full GC cycles.
        let mut vm = test_vm();
        assert!(vm.heap.is_base_shared());
        let proto = vm.realm.object_proto;
        let k_holder = vm.atoms.intern("holder_global");
        let k_child = vm.atoms.intern("child");

        let child = vm.alloc(Obj::new(Some(proto), Kind::Ordinary));
        let holder = vm.alloc(Obj::new(Some(proto), Kind::Ordinary));
        vm.heap[holder as usize]
            .props
            .push_new(k_child, Value::Obj(child), 0, &mut vm.shapes);
        vm.global_map.insert(k_holder, Value::Obj(holder));

        vm.gc_start_for_test();
        assert!(vm.heap.marking);
        assert!(vm.heap.is_base_shared());
        assert_eq!(vm.heap.marks.color.get(proto as usize), Some(BLACK));
        assert_eq!(vm.heap.marks.color.get(child as usize), Some(WHITE));

        // Intern keys during marking (shading them via `shade_atom`), allocate `dyn_obj` (`BLACK`),
        // and mutate `Object.prototype` (`own_base()`).
        let k_new = vm.atoms.intern("mid_mark_new");
        let k_white = vm.atoms.intern("mid_mark_white");
        let dyn_obj = vm.alloc(Obj::new(Some(proto), Kind::Ordinary));
        vm.heap[proto as usize]
            .props
            .push_new(k_new, Value::Obj(dyn_obj), 0, &mut vm.shapes);
        vm.heap[proto as usize]
            .props
            .push_new(k_white, Value::Obj(child), 0, &mut vm.shapes);
        assert!(!vm.heap.is_base_shared());
        // Drop `holder` root so `child` is reachable only through `Object.prototype` next cycle.
        vm.global_map.remove(&k_holder);

        finish_cycle(&mut vm);
        assert_eq!(vm.atoms.lookup("mid_mark_new"), Some(k_new));
        assert_eq!(vm.atoms.lookup("mid_mark_white"), Some(k_white));
        assert!(matches!(
            vm.heap[proto as usize].props.get(k_new, &vm.shapes),
            Some(Value::Obj(id)) if id == dyn_obj
        ));
        assert!(matches!(
            vm.heap[proto as usize].props.get(k_white, &vm.shapes),
            Some(Value::Obj(id)) if id == child
        ));
        assert_ne!(vm.heap.marks.color.get(dyn_obj as usize), Some(FREE));
        assert_ne!(vm.heap.marks.color.get(child as usize), Some(FREE));

        // Next full cycle traces `0..base` since `is_base_shared()` is now `false`.
        vm.gc_collect_full();
        assert_eq!(vm.atoms.lookup("mid_mark_new"), Some(k_new));
        assert_eq!(vm.atoms.lookup("mid_mark_white"), Some(k_white));
        assert!(matches!(
            vm.heap[proto as usize].props.get(k_new, &vm.shapes),
            Some(Value::Obj(id)) if id == dyn_obj
        ));
        assert!(matches!(
            vm.heap[proto as usize].props.get(k_white, &vm.shapes),
            Some(Value::Obj(id)) if id == child
        ));
        assert_ne!(vm.heap.marks.color.get(dyn_obj as usize), Some(FREE));
        assert_ne!(vm.heap.marks.color.get(child as usize), Some(FREE));
    }

    #[test]
    fn full_gc_tightens_floors_and_seals_short_string_arena() {
        let mut vm = test_vm();
        assert!(vm.heap.is_base_shared());

        // 1. Spike auxiliary arenas, grow/wtf vectors, stack, frames, grey worklist, and a
        //    sub-`ARENA_RETIRE` dead short-string arena.
        for i in 0..2_000 {
            vm.gc_new_cell();
            vm.atoms.alloc(format!("tight_str_{i}"));
            vm.atoms.intern(&format!("tight_atom_{i}"));
        }
        for i in 0..100u16 {
            let _ = vm.atoms.alloc_units(&[0xD800, 0x0041 + (i % 26)]);
        }
        for _ in 0..100 {
            let _ = vm.atoms.alloc_str("short_dead_piece");
        }
        vm.stack.reserve(512);
        vm.frames.reserve(256);
        vm.heap.marks.grey.reserve(1024);

        let dead_arena = vm.atoms.arena;
        assert_ne!(dead_arena, NO_GROW);
        assert!(vm.atoms.grow[dead_arena as usize].len() < ARENA_RETIRE);

        // `gc_collect_full()` seals the sub-64 KiB arena, drops it completely when dead, lowers
        // auxiliary arenas to `FULL_AUX_SHRINK_FLOOR` (64), lowers `grow`/`wtf` to `0`, tightens
        // `stack`/`frames` to `32`/`8`, and shrinks shared-base `marks.grey` to `0`.
        vm.gc_collect_full();
        assert_eq!(vm.atoms.arena, NO_GROW);
        assert!(vm.cells.capacity() <= FULL_AUX_SHRINK_FLOOR);
        assert!(
            vm.gc.cell_color.capacity()
                <= shrink_color_target(vm.cells.len(), FULL_AUX_SHRINK_FLOOR)
        );
        assert!(vm.gc.cell_free.capacity() <= FULL_AUX_SHRINK_FLOOR);
        assert!(vm.atoms.bufs.capacity() <= FULL_AUX_SHRINK_FLOOR);
        assert!(
            vm.atoms.gc.color.capacity()
                <= shrink_color_target(vm.atoms.bufs.len(), FULL_AUX_SHRINK_FLOOR)
        );
        assert!(vm.atoms.gc.free.capacity() <= FULL_AUX_SHRINK_FLOOR);
        assert!(vm.atoms.atom_str.capacity() <= FULL_AUX_SHRINK_FLOOR);
        assert!(vm.atoms.atom_index.capacity() <= FULL_AUX_SHRINK_FLOOR);
        assert!(vm.atoms.gc.atom_free.capacity() <= FULL_AUX_SHRINK_FLOOR);
        assert!(vm.gc.free.capacity() <= FULL_AUX_SHRINK_FLOOR);
        assert_eq!(vm.atoms.grow.capacity(), 0);
        assert_eq!(vm.atoms.gc.grow_live.capacity(), 0);
        assert_eq!(vm.atoms.gc.retired.capacity(), 0);
        assert_eq!(vm.atoms.gc.grow_free.capacity(), 0);
        assert_eq!(vm.atoms.wtf.capacity(), 0);
        assert_eq!(vm.atoms.gc.wtf_free.capacity(), 0);
        assert!(vm.stack.capacity() <= FULL_STACK_SHRINK_FLOOR);
        assert!(vm.frames.capacity() <= FULL_FRAMES_SHRINK_FLOOR);
        assert_eq!(vm.heap.marks.grey.capacity(), 0);

        // 2. Live short string inside a sub-`ARENA_RETIRE` arena with dead bytes and slack capacity:
        //    `gc_trim_idle` retires the arena, evacuates the survivor to owned text, and drops the
        //    entire arena buffer cleanly.
        let kept = vm.atoms.alloc_str("live_short_piece");
        vm.push(Value::Str(kept));
        for _ in 0..80 {
            let _ = vm.atoms.alloc_str("pad_short_piece");
        }
        let live_arena = vm.atoms.arena;
        assert_ne!(live_arena, NO_GROW);
        let arena_idx = live_arena as usize;
        vm.atoms.grow[arena_idx].reserve(4096);
        assert!(vm.atoms.grow[arena_idx].len() < ARENA_RETIRE);

        vm.gc_trim_idle();
        assert_eq!(vm.atoms.arena, NO_GROW);
        assert_eq!(vm.atoms.grow.capacity(), 0);
        assert_eq!(vm.atoms.get(kept), "live_short_piece");

        // Zero oscillation on settled `Full` state.
        vm.gc.shrink_mode.upgrade(GcShrinkMode::Full);
        assert!(!vm.needs_aux_trim());
        vm.gc.shrink_mode = GcShrinkMode::Compute;

        // 3. `grey_floor` prevents shrink/regrow oscillation when `snapshot_base.heap > base_len()`
        //    during Compute/Idle/LiveExit while still releasing to `0` on `Full`.
        for _ in 0..100 {
            vm.alloc(Obj::new(None, Kind::Ordinary));
        }
        vm.snapshot_base = Base::of(&vm);
        let extra = vm.snapshot_base.heap - vm.heap.base_len();
        assert!(extra >= 100);
        assert!(vm.heap.is_base_shared());
        assert_eq!(vm.grey_floor(GcShrinkMode::Compute), extra);
        assert_eq!(vm.grey_floor(GcShrinkMode::Idle), extra);
        assert_eq!(vm.grey_floor(GcShrinkMode::LiveExit), extra);
        assert_eq!(vm.grey_floor(GcShrinkMode::Full), 0);

        vm.pop();
    }

    #[test]
    fn full_gc_and_trim_idle_retire_sub_64k_arenas_without_pinning_across_turns() {
        // 1. 10 consecutive `gc_collect_full()` turns, each allocating ~40 KiB of temporary short
        //    strings + retaining 1 live short string: survivors evacuate out of the retired arena
        //    so total `grow` buffer bytes never accumulate (`10 * 40 KiB` would leak if detached
        //    without retirement).
        let mut vm = test_vm();
        let mut kept_full = Vec::new();
        for turn in 0..10usize {
            let live_text = format!("turn_full_{turn}");
            let s = vm.atoms.alloc_str(&live_text);
            vm.push(Value::Str(s));
            kept_full.push((s, live_text));
            for _ in 0..2_560 {
                let _ = vm.atoms.alloc_str("0123456789abcdef");
            }
            assert_ne!(vm.atoms.arena, NO_GROW);
            assert!(vm.atoms.grow[vm.atoms.arena as usize].len() < ARENA_RETIRE);
            vm.gc_collect_full();
            assert_eq!(vm.atoms.arena, NO_GROW);
        }
        let grow_bytes_full: usize = vm.atoms.grow.iter().map(String::capacity).sum();
        assert!(
            grow_bytes_full < 8 * 1024,
            "10 full-GC turns must not pin dead short-string arenas, got {grow_bytes_full} B"
        );
        assert_eq!(grow_bytes_full, 0);
        for (id, text) in &kept_full {
            assert_eq!(vm.atoms.get(*id), text.as_str());
        }

        // 2. 10 consecutive `gc_trim_idle()` turns under the same ~40 KiB/turn workload.
        let mut kept_idle = Vec::new();
        for turn in 0..10usize {
            let live_text = format!("turn_idle_{turn}");
            let s = vm.atoms.alloc_str(&live_text);
            vm.push(Value::Str(s));
            kept_idle.push((s, live_text));
            for _ in 0..2_560 {
                let _ = vm.atoms.alloc_str("fedcba9876543210");
            }
            assert_ne!(vm.atoms.arena, NO_GROW);
            assert!(vm.atoms.grow[vm.atoms.arena as usize].len() < ARENA_RETIRE);
            vm.gc_trim_idle();
            assert_eq!(vm.atoms.arena, NO_GROW);
        }
        let grow_bytes_idle: usize = vm.atoms.grow.iter().map(String::capacity).sum();
        assert!(
            grow_bytes_idle < 8 * 1024,
            "10 trim_idle turns must not pin dead short-string arenas, got {grow_bytes_idle} B"
        );
        assert_eq!(grow_bytes_idle, 0);
        for (id, text) in &kept_idle {
            assert_eq!(vm.atoms.get(*id), text.as_str());
        }

        // 3. Mid-cycle `gc_trim_idle()` with a `>= ARENA_RETIRE` arena and zero unroots must still
        //    retire and drop the oversized arena in one call.
        vm.gc_start_for_test();
        let mid_keep = vm.atoms.alloc_str("mid_cycle_survivor");
        vm.push(Value::Str(mid_keep));
        for _ in 0..4_500 {
            let _ = vm.atoms.alloc_str("0123456789abcdef");
        }
        assert_ne!(vm.atoms.arena, NO_GROW);
        assert!(vm.atoms.grow[vm.atoms.arena as usize].len() >= ARENA_RETIRE);
        vm.gc_trim_idle();
        assert_eq!(vm.atoms.arena, NO_GROW);
        let grow_bytes_mid: usize = vm.atoms.grow.iter().map(String::capacity).sum();
        assert_eq!(grow_bytes_mid, 0);
        assert_eq!(vm.atoms.get(mid_keep), "mid_cycle_survivor");

        // 4. Empty (`len == 0`) active arena with backing capacity is retired and reclaimed with
        //    zero leaked `grow` slots.
        let empty_keep = vm.atoms.alloc_str("");
        vm.push(Value::Str(empty_keep));
        assert_ne!(vm.atoms.arena, NO_GROW);
        assert_eq!(vm.atoms.grow[vm.atoms.arena as usize].len(), 0);
        assert!(vm.atoms.grow[vm.atoms.arena as usize].capacity() > 0);
        vm.gc_trim_idle();
        assert_eq!(vm.atoms.arena, NO_GROW);
        assert_eq!(vm.atoms.grow.len(), 0);
        assert_eq!(vm.atoms.grow.capacity(), 0);
        assert_eq!(vm.atoms.get(empty_keep), "");

        for _ in 0..(kept_full.len() + kept_idle.len() + 2) {
            vm.pop();
        }
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn shape_seen_dedup_code_root_cache_and_string_word_sweep() {
        // 1. Per-cycle `shape_seen` dedup, `Heap::marks_bytes()` accounting, multi-chunk shaped
        //    tracing (4 props > `STRESS_CHUNK`), and `gc_trim_idle()` shrink-to-0.
        let mut vm = test_vm();
        let proto = vm.realm.object_proto;
        let ka = vm.atoms.intern("shape_dedup_a");
        let kb = vm.atoms.intern("shape_dedup_b");
        let kc = vm.atoms.intern("shape_dedup_c");
        let kd = vm.atoms.intern("shape_dedup_d");
        let mut ids = Vec::new();
        for i in 0..8usize {
            let id = vm.alloc(Obj::new(Some(proto), Kind::Ordinary));
            let v = Value::Num(i as f64);
            let s = vm.atoms.alloc_str(&format!("shape_val_{i}"));
            vm.heap[id as usize]
                .props
                .push_new(ka, v, 0, &mut vm.shapes);
            vm.heap[id as usize]
                .props
                .push_new(kb, v, 0, &mut vm.shapes);
            vm.heap[id as usize]
                .props
                .push_new(kc, v, 0, &mut vm.shapes);
            vm.heap[id as usize]
                .props
                .push_new(kd, Value::Str(s), 0, &mut vm.shapes);
            vm.push(Value::Obj(id));
            ids.push((id, s));
        }
        let shape = vm.heap[ids[0].0 as usize].props.shape_id().expect("shaped");
        for &(id, _) in &ids {
            assert_eq!(vm.heap[id as usize].props.shape_id(), Some(shape));
        }
        finish_cycle(&mut vm);
        let bit_idx = shape.0 as usize - 1;
        {
            let cache = vm.gc.cache.as_deref().expect("gc cache");
            assert!(
                (cache.shape_seen[bit_idx >> 6] & (1u64 << (bit_idx & 63))) != 0,
                "visited shape bit must be set in shape_seen"
            );
            assert!(
                vm.gc.table_bytes()
                    >= std::mem::size_of::<GcCache>()
                        + crate::mem_stats::vec_bytes(&cache.shape_seen)
            );
        }
        assert_eq!(vm.atoms.lookup("shape_dedup_a"), Some(ka));
        assert_eq!(vm.atoms.lookup("shape_dedup_b"), Some(kb));
        assert_eq!(vm.atoms.lookup("shape_dedup_c"), Some(kc));
        assert_eq!(vm.atoms.lookup("shape_dedup_d"), Some(kd));
        for (i, &(_, s)) in ids.iter().enumerate() {
            assert_eq!(vm.atoms.get(s), format!("shape_val_{i}"));
        }

        vm.gc_trim_idle();
        assert!(vm.gc.cache.is_none());
        assert_eq!(vm.atoms.lookup("shape_dedup_a"), Some(ka));
        assert_eq!(vm.atoms.lookup("shape_dedup_d"), Some(kd));
        for _ in 0..ids.len() {
            vm.pop();
        }

        // 2. Append-only loaded-bytecode root cache on `Gc`: incremental indexing from a non-zero
        //    watermark, on-insertion dedup keeping persistent capacity bounded, `table_bytes()`
        //    accounting, reuse across cycles, and `Full` trim release + clean rebuild.
        //    BigInt, template, string-const, and property-key expressions stay unevaluated until
        //    after GC so only the bytecode root cache retains them across cycles.
        let rt = crate::Runtime::make();
        let mut session = rt
            .live_session("undefined;", &crate::ProgramOptions::new())
            .expect("live session");
        session
            .enter(|ctx| {
                let v = ctx
                    .eval_module(
                        r#"
                        const tag = (parts) => parts.raw[0];
                        return {
                            make() {
                                const o = { code_root_key: "code_root_lit_" + tag`tpl_raw_piece` };
                                return [o.code_root_key, 1234567890123456789012345678901234567890n];
                            },
                        };
                        "#,
                        "code_cache_mod1.js",
                    )
                    .expect("eval module 1");
                ctx.set_global("__mod1", v).expect("set global 1");
            })
            .expect("enter mod 1");
        let (lens1, strs_len1, objs_len1) = {
            let vm = session.vm_mut();
            finish_cycle(vm);
            let lens1 = (vm.protos.len(), vm.consts.len(), vm.templates_ref().len());
            let (s_len, o_len) = {
                let cache = vm.gc.cache.as_deref().expect("gc cache");
                assert_eq!(cache.code_cache_lens, lens1);
                assert!(!cache.code_root_strs.is_empty());
                assert!(!cache.code_root_objs.is_empty());
                assert!(
                    vm.gc.table_bytes()
                        >= std::mem::size_of::<GcCache>()
                            + crate::mem_stats::vec_bytes(&cache.code_root_strs)
                            + crate::mem_stats::vec_bytes(&cache.code_root_objs)
                );
                (cache.code_root_strs.len(), cache.code_root_objs.len())
            };
            finish_cycle(vm);
            assert_eq!(
                vm.gc.cache.as_deref().expect("gc cache").code_cache_lens,
                lens1
            );
            (lens1, s_len, o_len)
        };
        // Load a second module after warming the cache (non-zero watermark) with many repeated
        // reads of one dynamic property to verify incremental tail indexing and bounded capacity.
        let mut mod2_src = String::from(
            "const tag2 = (parts) => parts.raw[0]; return { make2() { const o = { mod2_dup_key: 1 }; let n = 0;",
        );
        for _ in 0..128 {
            mod2_src.push_str(" n += o.mod2_dup_key;");
        }
        mod2_src.push_str(
            r#" return [n, "mod2_lit_" + tag2`mod2_tpl_piece`, 9876543210987654321098765432109876543210n]; } };"#,
        );
        session
            .enter(|ctx| {
                let v = ctx
                    .eval_module(&mod2_src, "code_cache_mod2.js")
                    .expect("eval module 2");
                ctx.set_global("__mod2", v).expect("set global 2");
            })
            .expect("enter mod 2");
        {
            let vm = session.vm_mut();
            finish_cycle(vm);
            let lens2 = (vm.protos.len(), vm.consts.len(), vm.templates_ref().len());
            assert!(lens2.0 > lens1.0 && lens2.1 > lens1.1 && lens2.2 > lens1.2);
            {
                let cache = vm.gc.cache.as_deref().expect("gc cache");
                assert_eq!(cache.code_cache_lens, lens2);
                assert!(cache.code_root_strs.len() > strs_len1);
                assert!(cache.code_root_objs.len() > objs_len1);
                // 128 repeated reads of `mod2_dup_key` must deduplicate on insertion without
                // inflating persistent capacity.
                assert!(
                    cache.code_root_strs.capacity() < 64,
                    "expected bounded deduped capacity, got {}",
                    cache.code_root_strs.capacity()
                );
                let unique_strs: rustc_hash::FxHashSet<StrId> =
                    cache.code_root_strs.iter().copied().collect();
                assert_eq!(unique_strs.len(), cache.code_root_strs.len());
                let unique_objs: rustc_hash::FxHashSet<Id> =
                    cache.code_root_objs.iter().copied().collect();
                assert_eq!(unique_objs.len(), cache.code_root_objs.len());
            }

            vm.gc_trim_idle();
            assert!(vm.gc.cache.is_none());

            finish_cycle(vm);
            assert_eq!(
                vm.gc.cache.as_deref().expect("gc cache").code_cache_lens,
                lens2
            );
        }
        let ok = session
            .enter(|ctx| {
                let out = ctx
                    .eval_module(
                        r#"
                        const r1 = __mod1.make();
                        const r2 = __mod2.make2();
                        return r1[0] === "code_root_lit_tpl_raw_piece"
                            && r1[1] === 1234567890123456789012345678901234567890n
                            && r2[0] === 128
                            && r2[1] === "mod2_lit_mod2_tpl_piece"
                            && r2[2] === 9876543210987654321098765432109876543210n;
                        "#,
                        "verify_code_cache.js",
                    )
                    .expect("verify");
                out.as_bool()
            })
            .expect("enter verify");
        assert_eq!(ok, Some(true));

        // 3. String 32-slot uniform word sweep: bulk `ALL_BLACK_WORD` sweep when `!has_retired`,
        //    and retired-arena evacuation + `ALL_FREE_WORD` skip when `has_retired`.
        let mut vm = test_vm();
        let mut live_strs = Vec::new();
        for i in 0..96usize {
            let text = format!("uniform_word_live_str_{i:03}");
            let s = vm.atoms.alloc_str(&text);
            vm.push(Value::Str(s));
            live_strs.push((s, text));
        }
        finish_cycle(&mut vm);
        assert!(!vm.atoms.gc.has_retired);
        for (id, text) in &live_strs {
            assert_eq!(vm.atoms.get(*id), text.as_str());
        }
        for _ in 0..64 {
            let _ = vm.atoms.alloc_str("dead_free_word_filler");
        }
        finish_cycle(&mut vm);
        let survivor = vm.atoms.alloc_str("retired_survivor_word_sweep");
        vm.push(Value::Str(survivor));
        vm.gc_collect_full();
        assert_eq!(vm.atoms.arena, NO_GROW);
        assert_eq!(vm.atoms.get(survivor), "retired_survivor_word_sweep");
        for (id, text) in &live_strs {
            assert_eq!(vm.atoms.get(*id), text.as_str());
        }
        for _ in 0..(live_strs.len() + 1) {
            vm.pop();
        }
    }

    #[test]
    fn shade_atom_during_sweep_does_not_revive_swept_string_slot() {
        let mut vm = test_vm();
        let base_bufs = vm.atoms.base_bufs as usize;
        let first = vm.atoms.bufs_len();
        for i in 0..4 {
            vm.atoms.alloc(format!("dead_shade_sweep_{i}"));
        }
        let part_a = vm.atoms.alloc("a".repeat(32));
        let part_b = vm.atoms.alloc("b".repeat(32));
        vm.push(Value::Str(part_a));
        vm.push(Value::Str(part_b));
        vm.atoms.gc_limit = 0;

        vm.gc_start_for_test();
        while vm.gc.phase != Phase::Sweep {
            step(&mut vm, MAX_WORK);
        }
        assert_eq!(vm.atoms.gc.atom_sweep.0, vm.atoms.gc.atom_sweep.1);
        // Each dead inline string costs 1 + FREE_WORK; stop right after all four are swept.
        step(&mut vm, 4 * (1 + FREE_WORK));
        assert!(vm.gc.phase == Phase::Sweep);
        assert_eq!(vm.atoms.gc.sweep.0, first + 4);

        let s = vm.atoms.concat(&[part_a, part_b]);
        assert_eq!(s as usize, first + 3);
        assert!((s as usize) < vm.atoms.gc.sweep.0);
        let a = vm.atoms.intern_id(s);
        vm.push(Value::Str(s));
        finish_cycle(&mut vm);

        let d = s as usize - base_bufs;
        let color_after_cycle1 = vm.atoms.gc.color.get(d);

        // Next cycle + Full trim: the bug dropped and truncated the string's grow buffer.
        vm.gc_collect_full();
        let text = vm.atoms.get(s).to_owned();
        assert_eq!(text, format!("{}{}", "a".repeat(32), "b".repeat(32)));
        assert_eq!(vm.atoms.text(a), text);
        assert_eq!(
            color_after_cycle1,
            Some(WHITE),
            "swept string slot stayed BLACK after cycle 1"
        );
        assert_eq!(vm.atoms.gc.color.get(d), Some(WHITE));
        vm.pop(); // s
        vm.pop(); // part_b
        vm.pop(); // part_a
    }

    #[test]
    fn shade_atom_during_sweep_does_not_revive_swept_live_string() {
        let mut vm = test_vm();
        let base_bufs = vm.atoms.base_bufs as usize;
        let first = vm.atoms.bufs_len();
        let part_a = vm.atoms.alloc("a".repeat(32));
        let part_b = vm.atoms.alloc("b".repeat(32));
        vm.push(Value::Str(part_a));
        vm.push(Value::Str(part_b));
        let s = vm.atoms.concat(&[part_a, part_b]);
        assert_eq!(s as usize, first + 2);
        vm.push(Value::Str(s));
        vm.atoms.gc_limit = 0;

        vm.gc_start_for_test();
        while vm.gc.phase != Phase::Sweep {
            step(&mut vm, MAX_WORK);
        }
        // Each swept BLACK string costs 1 work; stop right after `s`.
        step(&mut vm, 3);
        assert!(vm.gc.phase == Phase::Sweep);
        assert_eq!(vm.atoms.gc.sweep.0, first + 3);
        let d = s as usize - base_bufs;
        assert_eq!(vm.atoms.gc.color.get(d), Some(WHITE));

        let a = vm.atoms.intern_id(s);
        finish_cycle(&mut vm);
        let color_after_cycle1 = vm.atoms.gc.color.get(d);

        vm.gc_collect_full();
        let text = vm.atoms.get(s).to_owned();
        assert_eq!(text, format!("{}{}", "a".repeat(32), "b".repeat(32)));
        assert_eq!(vm.atoms.text(a), text);
        assert_eq!(vm.atoms.atom_str_get(a), Some(s));
        assert_eq!(
            color_after_cycle1,
            Some(WHITE),
            "swept live string slot stayed BLACK after cycle 1"
        );
        assert_eq!(vm.atoms.gc.color.get(d), Some(WHITE));
        vm.pop(); // s
        vm.pop(); // part_b
        vm.pop(); // part_a
    }

    #[test]
    fn shade_atom_during_sweep_protects_unswept_atom_and_string() {
        let mut vm = test_vm();
        let text = "shade_atom_during_sweep_unswept_probe";
        let a = vm.atoms.intern(text);
        let id = vm.atoms.atom_str(a);
        assert_eq!(vm.atoms.lookup(text), Some(a));
        vm.atoms.gc_limit = 0;

        vm.gc_start_for_test();
        while vm.gc.phase != Phase::Sweep {
            step(&mut vm, MAX_WORK);
        }
        let (at, end) = vm.atoms.gc.atom_sweep;
        assert!(a as usize >= at && (a as usize) < end);
        assert!((id as usize) >= vm.atoms.gc.sweep.0 && (id as usize) < vm.atoms.gc.sweep.1);
        let d = id as usize - vm.atoms.base_bufs as usize;
        assert_eq!(vm.atoms.gc.color.get(d), Some(WHITE));

        // Re-interning it during Sweep must shade the still-unswept atom's string.
        assert_eq!(vm.atoms.intern(text), a);
        assert_eq!(vm.atoms.gc.color.get(d), Some(BLACK));

        finish_cycle(&mut vm);
        assert_eq!(vm.atoms.atom_str_get(a), Some(id));
        assert_eq!(vm.atoms.text(a), text);
        assert_eq!(vm.atoms.gc.color.get(d), Some(WHITE));
    }

    #[test]
    fn shade_atom_during_sweep_protects_unswept_string_for_new_atom() {
        let mut vm = test_vm();
        let base_bufs = vm.atoms.base_bufs as usize;
        let part_a = vm.atoms.alloc("p".repeat(32));
        let part_b = vm.atoms.alloc("q".repeat(32));
        vm.push(Value::Str(part_a));
        vm.push(Value::Str(part_b));
        // Unrooted Grow string: still WHITE when Sweep begins.
        let s = vm.atoms.concat(&[part_a, part_b]);
        vm.atoms.gc_limit = 0;

        vm.gc_start_for_test();
        while vm.gc.phase != Phase::Sweep {
            step(&mut vm, MAX_WORK);
        }
        // atom_sweep is already done while `s` is strictly ahead of the string sweep cursor.
        assert_eq!(vm.atoms.gc.atom_sweep.0, vm.atoms.gc.atom_sweep.1);
        assert!((s as usize) >= vm.atoms.gc.sweep.0 && (s as usize) < vm.atoms.gc.sweep.1);
        let d = s as usize - base_bufs;
        assert_eq!(vm.atoms.gc.color.get(d), Some(WHITE));

        // Interning `s` creates a brand-new atom past `atom_sweep.1`; clause 2 (`id` unswept) must
        // shade `s` BLACK so `sweep_str` keeps it alive and resets it to WHITE.
        let a = vm.atoms.intern_id(s);
        assert!((a as usize) >= vm.atoms.gc.atom_sweep.1);
        assert_eq!(vm.atoms.gc.color.get(d), Some(BLACK));
        vm.push(Value::Str(s));

        finish_cycle(&mut vm);
        assert_eq!(vm.atoms.atom_str_get(a), Some(s));
        assert_eq!(vm.atoms.gc.color.get(d), Some(WHITE));

        vm.gc_collect_full();
        let expected = format!("{}{}", "p".repeat(32), "q".repeat(32));
        assert_eq!(vm.atoms.get(s), expected);
        assert_eq!(vm.atoms.text(a), expected);
        vm.pop(); // s
        vm.pop(); // part_b
        vm.pop(); // part_a
    }

    #[cfg(feature = "compiler")]
    #[test]
    fn shade_atom_during_sweep_live_session_keeps_interned_concat_string() {
        let rt = crate::Runtime::make();
        let mut session = rt
            .live_session("undefined;", &crate::ProgramOptions::new())
            .expect("live session");
        session
            .enter(|ctx| {
                let parts = ctx
                    .eval_module(
                        r#"return { a: "a".repeat(32), b: "b".repeat(32), target: {} };"#,
                        "shade_sweep_setup.js",
                    )
                    .expect("setup");
                ctx.set_global("__shade_sweep", parts)
                    .expect("set __shade_sweep");
            })
            .expect("enter setup");
        let assign = rt
            .compile_module(
                r#"const p = __shade_sweep; const s = p.a + p.b; p.saved = s; p.target[s] = 1;"#,
                "shade_sweep_intern.js",
            )
            .expect("compile assign");
        session.collect_garbage();

        let base_bufs = session.vm().atoms.base_bufs as usize;
        let dead_first = session.vm().atoms.bufs_len();
        for i in 0..16_000 {
            session
                .vm_mut()
                .atoms
                .alloc(format!("dead_shade_sweep_{i}"));
        }
        let free_before = {
            let vm = session.vm_mut();
            vm.atoms.gc_limit = 0;
            vm.gc_start_for_test();
            vm.atoms.gc.free.len()
        };
        while session.vm().gc.phase != Phase::Sweep {
            step(session.vm_mut(), MAX_WORK);
        }
        loop {
            let ready = {
                let vm = session.vm();
                let (at, end) = vm.atoms.gc.atom_sweep;
                vm.gc.phase == Phase::Sweep
                    && at == end
                    && vm.atoms.gc.sweep.0 > dead_first
                    && vm.atoms.gc.free.len() > free_before
                    && vm
                        .atoms
                        .gc
                        .free
                        .last()
                        .is_some_and(|&id| (id as usize) < vm.atoms.gc.sweep.0)
            };
            if ready {
                break;
            }
            assert!(session.vm().gc.phase == Phase::Sweep);
            step(session.vm_mut(), 4096);
        }

        session
            .enter(|ctx| {
                if let Err(err) = ctx.eval_compiled(&assign) {
                    panic!("assign failed: {err:?}");
                }
            })
            .expect("enter assign");
        let (saved, d) = {
            let vm = session.vm();
            let parts_atom = vm.atoms.lookup("__shade_sweep").expect("parts atom");
            let parts = match vm.global_map.get(&parts_atom) {
                Some(Value::Obj(id)) => *id,
                _ => panic!("__shade_sweep must be an object"),
            };
            let saved_atom = vm.atoms.lookup("saved").expect("saved key atom");
            let saved = match vm.heap[parts as usize].props.get(saved_atom, &vm.shapes) {
                Some(Value::Str(id)) => id,
                _ => panic!("p.saved must be a string"),
            };
            (saved, saved as usize - base_bufs)
        };
        assert!((saved as usize) < session.vm().atoms.gc.sweep.0);

        session.collect_garbage();
        session.trim_idle();
        let vm = session.vm();
        let text = vm.atoms.get(saved).to_owned();
        assert_eq!(text, format!("{}{}", "a".repeat(32), "b".repeat(32)));
        let key_atom = vm.atoms.lookup(&text).expect("interned property key atom");
        assert_eq!(vm.atoms.text(key_atom), text);
        assert_eq!(vm.atoms.gc.color.get(d), Some(WHITE));
    }
}
