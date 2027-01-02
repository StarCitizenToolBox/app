//! Searching, filtering and sorting what a listing shows.

use super::tree::compare_names;
use super::{Archive, Dir, Item};
use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sort {
    /// Newest first, then the largest. Folders have neither and come last.
    #[default]
    Newest,
    /// Folders first in this and the others.
    Smallest,
    Largest,
    OldestDate,
    NewestDate,
}

/// What files to show; folders are always shown.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Filter {
    /// As in [`Archive::suffix`]; all when empty.
    pub suffixes: BTreeSet<String>,
    /// In bytes.
    pub size: Option<RangeInclusive<u64>>,
    /// Days as of [`super::day`].
    pub days: Option<RangeInclusive<u16>>,
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// How many names a thread looks at before it checks for a cancel.
const CHUNK: usize = 4096;

impl Archive {
    /// Lower-case, with its dot; empty for `name`, `.name` and `name.`.
    pub fn suffix(&self, item: Item) -> String {
        let name = self.name(item);
        match name.rfind('.') {
            Some(dot) if dot > 0 && dot + 1 < name.len() && matches!(item, Item::File(_)) => {
                name[dot..].to_ascii_lowercase()
            }
            _ => String::new(),
        }
    }

    /// The suffixes of the files among these.
    pub fn suffixes(&self, items: &[Item]) -> BTreeSet<String> {
        items.iter().map(|&item| self.suffix(item)).filter(|suffix| !suffix.is_empty()).collect()
    }

    /// Folders and then files below `within` whose name matches: a regular
    /// expression, or if it is not a valid one, a piece of the path. `None` when
    /// `cancel` was set meanwhile.
    pub fn search(&self, query: &str, within: Dir, cancel: &AtomicBool) -> Option<Vec<Item>> {
        let regex = |pattern: &str| RegexBuilder::new(pattern).case_insensitive(true).build();
        let on_name = regex(query).ok();
        let on_path = regex(&regex::escape(query)).ok();
        let matches = |names: &Option<Regex>, paths: &Option<Regex>, item| match (names, paths) {
            (Some(names), _) => names.is_match(self.name(item)),
            (None, Some(paths)) => paths.is_match(self.path(item)),
            (None, None) => false,
        };

        let (dirs, files) = self.below(within);
        let mut found: Vec<Item> = dirs.map(Item::Dir).filter(|&dir| matches(&on_name, &on_path, dir)).collect();
        let files: Vec<Vec<Item>> = files
            .par_chunks(CHUNK)
            // Threads that share one regex wait for each other.
            .map_init(
                || (on_name.clone(), on_path.clone()),
                |(on_name, on_path), files| {
                    if cancel.load(Relaxed) {
                        return Vec::new();
                    }
                    let files = files.iter().map(|&(_, file)| Item::File(file));
                    files.filter(|&file| matches(on_name, on_path, file)).collect()
                },
            )
            .collect();
        if cancel.load(Relaxed) {
            return None;
        }
        found.extend(files.into_iter().flatten());
        Some(found)
    }

    /// Filters and sorts a listing. Search results keep their folders on top.
    pub fn arrange(&self, items: &[Item], filter: &Filter, sort: Sort, folders_on_top: bool) -> Vec<Item> {
        let mut shown: Vec<Item> = items.iter().copied().filter(|&item| self.passes(item, filter)).collect();
        // Folders have neither a size nor a date.
        let facts = |item: Item| match item {
            Item::Dir(_) => (0, 0),
            Item::File(file) => {
                let entry = self.entry(file);
                (entry.last_modified, entry.uncompressed_size)
            }
        };
        let folders_first = folders_on_top || sort != Sort::Newest;
        shown.par_sort_by(|&a, &b| {
            let (is_file_a, is_file_b) = (matches!(a, Item::File(_)), matches!(b, Item::File(_)));
            let ((date_a, size_a), (date_b, size_b)) = (facts(a), facts(b));
            let order = match sort {
                Sort::Newest => date_b.cmp(&date_a).then(size_b.cmp(&size_a)),
                Sort::Smallest => size_a.cmp(&size_b),
                Sort::Largest => size_b.cmp(&size_a),
                Sort::OldestDate => date_a.cmp(&date_b),
                Sort::NewestDate => date_b.cmp(&date_a),
            };
            let kind = if folders_first { is_file_a.cmp(&is_file_b) } else { std::cmp::Ordering::Equal };
            kind.then(order).then_with(|| compare_names(self.path(a), self.path(b)))
        });
        shown
    }

    fn passes(&self, item: Item, filter: &Filter) -> bool {
        let Item::File(file) = item else { return true };
        let entry = self.entry(file);
        filter.size.as_ref().is_none_or(|size| size.contains(&entry.uncompressed_size))
            && filter.days.as_ref().is_none_or(|days| days.contains(&((entry.last_modified >> 16) as u16)))
            && (filter.suffixes.is_empty() || filter.suffixes.contains(&self.suffix(item)))
    }
}
