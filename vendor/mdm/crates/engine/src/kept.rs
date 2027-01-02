//! Which of the bytes on disk are compared with the copy at a new address, when its server gives
//! nothing to tell it for the same file by (`download::compare_kept`).

use crate::planner::SavedSegment;

/// Up to this much on disk, all of it is compared: a difference anywhere in it is found, for at
/// most what starting over would download again.
pub(crate) const WHOLE: u64 = 8 << 20;
/// Past that, this many places spread evenly over it, the first and the last bytes among them,
/// `PLACE` bytes each: 4 MiB however big the download is. A copy that differs everywhere, or in a
/// good part of the file, is found; one that differs in a few bytes only is found when a place
/// falls on them.
const PLACES: u64 = 32;
const PLACE: u64 = 128 << 10;
/// The most one request asks for: what a failed one asks again.
const REQUEST: u64 = 1 << 20;

/// The pieces `[from, to)` of the file to compare, in the file's order: bytes of `saved` that are
/// on disk only, none twice, each at most `cap` bytes (`Options::request_cap`).
pub(crate) fn pieces(saved: &[SavedSegment], cap: Option<u64>) -> Vec<(u64, u64)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for s in saved.iter().filter(|s| s.cursor > s.start) {
        match runs.last_mut() {
            Some((_, end)) if *end == s.start => *end = s.cursor,
            _ => runs.push((s.start, s.cursor)),
        }
    }
    let total: u64 = runs.iter().map(|(from, to)| to - from).sum();
    // Places among the bytes on disk, counted one after another whatever is missing between.
    let places: Vec<(u64, u64)> = match total <= WHOLE {
        true => vec![(0, total)],
        false => (0..PLACES)
            .map(|i| (u128::from(total - PLACE) * u128::from(i) / u128::from(PLACES - 1)) as u64)
            .map(|at| (at, at + PLACE))
            .collect(),
    };
    let most = cap.unwrap_or(REQUEST).clamp(1, REQUEST);
    let mut out = Vec::new();
    for (from, to) in places {
        let mut before = 0;
        for &(start, end) in &runs {
            let len = end - start;
            let (a, b) = (from.max(before), to.min(before + len));
            let mut at = a;
            while at < b {
                let next = b.min(at + most);
                out.push((start + at - before, start + next - before));
                at = next;
            }
            before += len;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn seg(start: u64, cursor: u64, end: u64) -> SavedSegment {
        SavedSegment { start, cursor, end }
    }

    #[test]
    fn little_on_disk_is_compared_whole() {
        assert!(pieces(&[seg(0, 0, 100)], None).is_empty());
        assert_eq!(
            pieces(
                &[seg(0, 50, 50), seg(50, 80, 100), seg(100, 130, 200)],
                None
            ),
            [(0, 80), (100, 130)],
            "parts that touch are asked in one request"
        );
        assert_eq!(
            pieces(&[seg(0, 25, 100)], Some(10)),
            [(0, 10), (10, 20), (20, 25)],
            "a server that serves pieces is asked for pieces"
        );
        assert_eq!(pieces(&[seg(0, WHOLE, 1 << 30)], None).len(), 8);
    }

    #[test]
    fn much_on_disk_is_compared_at_places_spread_over_it() {
        let got = pieces(
            &[seg(0, 1 << 30, 1 << 30), seg(1 << 30, 3 << 30, 4 << 30)],
            None,
        );
        assert_eq!(got.len() as u64, PLACES);
        assert_eq!(got[0], (0, PLACE));
        assert_eq!(got[31], ((3 << 30) - PLACE, 3 << 30));
    }

    proptest! {
        /// Whatever is on disk: only bytes of it, in order, none twice, none longer than a
        /// request may be, all of it up to `WHOLE` and `PLACES` places of it past that.
        #[test]
        fn pieces_are_bytes_on_disk_each_once(
            parts in proptest::collection::vec((0u64..6 << 20, 0u64..6 << 20), 0..12),
            cap in proptest::option::of(200_000u64..4 << 20),
        ) {
            let mut at = 0;
            let saved: Vec<SavedSegment> = parts
                .iter()
                .map(|(have, miss)| {
                    let s = seg(at, at + have, at + have + miss);
                    at = s.end;
                    s
                })
                .collect();
            let total: u64 = saved.iter().map(|s| s.cursor - s.start).sum();
            let got = pieces(&saved, cap);
            let mut end = 0;
            let mut sum = 0;
            for (from, to) in got {
                prop_assert!(from >= end && to > from, "{from}-{to} after {end}");
                prop_assert!(to - from <= cap.unwrap_or(REQUEST).min(REQUEST));
                let on_disk: u64 = saved
                    .iter()
                    .map(|s| to.min(s.cursor).saturating_sub(from.max(s.start)))
                    .sum();
                prop_assert_eq!(on_disk, to - from);
                end = to;
                sum += to - from;
            }
            prop_assert_eq!(sum, if total <= WHOLE { total } else { PLACES * PLACE });
        }
    }
}
