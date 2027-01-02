//! The archive's folders. A P4K only lists files, more than a million of them,
//! so names are never copied: a folder is a piece of some file's path, and a
//! file costs eight bytes.

use super::{Archive, Entry};
use rayon::prelude::*;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;

/// A folder: its position among all folders, parents before children.
pub type Dir = u32;

pub const ROOT: Dir = 0;

/// A row in a listing. A file is its position in [`Archive::entries`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Item {
    Dir(Dir),
    File(u32),
}

pub(super) struct Tree {
    /// Each folder is followed by everything below it.
    dirs: Vec<Node>,
    /// Folder and file, ordered by folder and then by name.
    files: Vec<(Dir, u32)>,
}

struct Node {
    /// The path is the first `len` bytes of this entry's.
    entry: u32,
    len: u32,
    parent: Dir,
    /// The first folder that is not below this one.
    end: Dir,
    /// The first of its files in `Tree::files`.
    files: u32,
}

impl Tree {
    pub(super) fn build(entries: &[Entry]) -> Self {
        let path = |(entry, len): (u32, u32)| entries.get(entry as usize).map_or("", |e| &e.name[..len as usize]);

        // Folders in the order they turn up, and for each file the number of its.
        let mut found = vec![(0, 0)];
        let mut numbers = HashMap::from([(Folded(""), 0)]);
        let mut last = ("", 0);
        let mut files = Vec::with_capacity(entries.len());
        for (index, entry) in (0u32..).zip(entries) {
            let (folder, name) = entry.name.rsplit_once('\\').unwrap_or(("", &entry.name));
            if name.is_empty() {
                continue;
            }
            if !folder.eq_ignore_ascii_case(last.0) {
                let mut above = folder;
                while !numbers.contains_key(&Folded(above)) {
                    numbers.insert(Folded(above), found.len() as u32);
                    found.push((index, above.len() as u32));
                    above = parent(above);
                }
                last = (folder, numbers[&Folded(folder)]);
            }
            files.push((last.1, index));
        }

        let mut order: Vec<u32> = (0..found.len() as u32).collect();
        order.par_sort_unstable_by(|&a, &b| compare_paths(path(found[a as usize]), path(found[b as usize])));
        let mut position = vec![0; order.len()];
        for (new, &old) in (0u32..).zip(&order) {
            position[old as usize] = new;
        }
        let mut dirs: Vec<Node> = order
            .iter()
            .map(|&old| {
                let (entry, len) = found[old as usize];
                let parent = position[numbers[&Folded(parent(path((entry, len))))] as usize];
                Node { entry, len, parent, end: 0, files: 0 }
            })
            .collect();
        for dir in (0..dirs.len()).rev() {
            let end = dirs[dir].end.max(dir as u32 + 1);
            dirs[dir].end = end;
            let parent = dirs[dir].parent as usize;
            dirs[parent].end = dirs[parent].end.max(end);
        }

        files.par_iter_mut().for_each(|(dir, _)| *dir = position[*dir as usize]);
        let name = |&(dir, file): &(Dir, u32)| {
            let len = dirs[dir as usize].len as usize;
            &entries[file as usize].name[if len == 0 { 0 } else { len + 1 }..]
        };
        files.par_sort_unstable_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| compare_names(name(a), name(b))).then_with(|| a.1.cmp(&b.1))
        });
        files.dedup_by(|b, a| a.0 == b.0 && name(a).eq_ignore_ascii_case(name(b)));
        files.shrink_to_fit();

        let mut next = 0;
        for (dir, node) in (0u32..).zip(&mut dirs) {
            node.files = next;
            next += files[next as usize..].iter().take_while(|file| file.0 == dir).count() as u32;
        }
        Self { dirs, files }
    }

    /// The files of the folders in this range.
    fn files(&self, dirs: Range<Dir>) -> &[(Dir, u32)] {
        let start = |dir: Dir| self.dirs.get(dir as usize).map_or(self.files.len(), |node| node.files as usize);
        &self.files[start(dirs.start)..start(dirs.end)]
    }

    fn children(&self, dir: Dir) -> impl Iterator<Item = Dir> {
        let end = self.dirs[dir as usize].end;
        let below = move |dir: &Dir| *dir < end;
        std::iter::successors(Some(dir + 1).filter(below), move |&child| {
            Some(self.dirs[child as usize].end).filter(below)
        })
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.dirs.capacity() * size_of::<Node>() + self.files.capacity() * size_of::<(Dir, u32)>()
    }
}

impl Archive {
    /// Built on first use, which takes a moment: call this off the UI thread.
    pub(super) fn tree(&self) -> &Tree {
        self.tree.get_or_init(|| Tree::build(self.entries()))
    }

    /// Prepares listing and searching, and counts the files. Off the UI thread.
    pub fn index(&self) -> usize {
        self.tree().files.len()
    }

    /// The path without a leading backslash; empty for the root.
    pub fn path(&self, item: Item) -> &str {
        match item {
            Item::File(file) => &self.entry(file).name,
            Item::Dir(ROOT) => "",
            Item::Dir(dir) => {
                let node = &self.tree().dirs[dir as usize];
                &self.entry(node.entry).name[..node.len as usize]
            }
        }
    }

    pub fn name(&self, item: Item) -> &str {
        let path = self.path(item);
        path.rsplit_once('\\').map_or(path, |(_, name)| name)
    }

    /// The folder an item is in; the root is in itself.
    pub fn parent(&self, item: Item) -> Dir {
        match item {
            Item::Dir(dir) => self.tree().dirs[dir as usize].parent,
            Item::File(file) => match self.find(parent(&self.entry(file).name)) {
                Some(Item::Dir(dir)) => dir,
                _ => ROOT,
            },
        }
    }

    /// Folders, then files, both by name.
    pub fn list(&self, dir: Dir) -> Vec<Item> {
        let tree = self.tree();
        let files = tree.files(dir..dir + 1).iter().map(|&(_, file)| Item::File(file));
        tree.children(dir).map(Item::Dir).chain(files).collect()
    }

    /// Everything below a folder: the folders and the files.
    pub(super) fn below(&self, dir: Dir) -> (Range<Dir>, &[(Dir, u32)]) {
        let tree = self.tree();
        let end = tree.dirs[dir as usize].end;
        (dir + 1..end, tree.files(dir..end))
    }

    /// What is at a path, whatever its case and slashes.
    pub fn find(&self, path: &str) -> Option<Item> {
        let path = path.trim().replace('/', "\\");
        let path = path.trim_matches('\\');
        if path.is_empty() {
            return Some(Item::Dir(ROOT));
        }
        if let Some(dir) = self.find_dir(path) {
            return Some(Item::Dir(dir));
        }
        let (folder, name) = path.rsplit_once('\\').unwrap_or(("", path));
        let dir = self.find_dir(folder)?;
        let files = self.tree().files(dir..dir + 1);
        let found = files.binary_search_by(|&(_, file)| compare_names(self.name(Item::File(file)), name)).ok()?;
        Some(Item::File(files[found].1))
    }

    fn find_dir(&self, path: &str) -> Option<Dir> {
        if path.is_empty() {
            return Some(ROOT);
        }
        let dirs = &self.tree().dirs;
        let index = dirs.partition_point(|node| {
            let own = self.entries().get(node.entry as usize).map_or("", |e| &e.name[..node.len as usize]);
            compare_paths(own, path) == Ordering::Less
        });
        let dir = Item::Dir(index as u32);
        (index < dirs.len() && self.path(dir).eq_ignore_ascii_case(path)).then_some(index as u32)
    }
}

fn parent(path: &str) -> &str {
    path.rsplit_once('\\').map_or("", |(above, _)| above)
}

pub(super) fn compare_names(a: &str, b: &str) -> Ordering {
    a.bytes().map(|b| b.to_ascii_lowercase()).cmp(b.bytes().map(|b| b.to_ascii_lowercase()))
}

/// Folder by folder: what is below `a\b` comes before `a\b c`.
fn compare_paths(a: &str, b: &str) -> Ordering {
    let key = |byte: u8| if byte == b'\\' { 0 } else { byte.to_ascii_lowercase() };
    a.bytes().map(key).cmp(b.bytes().map(key))
}

/// A path that is equal to itself in another case.
#[derive(Clone, Copy)]
struct Folded<'a>(&'a str);

impl PartialEq for Folded<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(other.0)
    }
}

impl Eq for Folded<'_> {}

impl Hash for Folded<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for chunk in self.0.as_bytes().chunks(16) {
            let mut lower = [0; 16];
            lower[..chunk.len()].copy_from_slice(chunk);
            lower.make_ascii_lowercase();
            state.write(&lower);
        }
    }
}
