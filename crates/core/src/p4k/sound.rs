//! What the game calls its sounds. Their files are only numbers; the sound
//! banks say which event plays which of them, and lists beside them what the
//! events are called.

use super::{Archive, Entry, Source};
use rayon::prelude::*;
use starbreaker_wwise::{BnkFile, Hierarchy, HircObject, fnv1_hash, load_game_audio};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};

/// By the number of a file: the events that play it, in alphabetical order.
#[derive(Debug, Default, PartialEq)]
pub struct SoundNames(HashMap<u32, Vec<String>>);

impl SoundNames {
    /// Of `Data\Sounds\wwise\Media\1000043036.wem`. Empty where nothing says it.
    pub fn of(&self, path: &str) -> &[String] {
        number(path).and_then(|number| self.0.get(&number)).map_or(&[], Vec::as_slice)
    }

    /// Who names them: for what stands in for a game.
    pub fn new(names: HashMap<u32, Vec<String>>) -> Self {
        Self(names)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

fn number(path: &str) -> Option<u32> {
    let name = path.rsplit('\\').next()?;
    let (number, suffix) = name.split_once('.')?;
    suffix.eq_ignore_ascii_case("wem").then(|| number.parse().ok()).flatten()
}

/// What of a bank's objects leads from an event to files.
enum Object {
    /// Its actions.
    Event(Vec<u32>),
    /// What it plays; other actions are left out.
    Play(u32),
    Holds(Vec<u32>),
    Files(Vec<u32>),
}

/// By number, of all banks: they refer to each other's.
type Objects = HashMap<u32, Object>;

impl Object {
    fn of(object: &HircObject) -> Option<Self> {
        Some(match object {
            HircObject::Event(event) => Self::Event(event.action_ids.clone()),
            HircObject::Action(action) if action.is_play() => Self::Play(action.target_id),
            HircObject::Sound(sound) => Self::Files(sound.is_codec().then_some(sound.media_id).into_iter().collect()),
            HircObject::MusicTrack(track) => {
                let files = track.sources.iter().filter(|source| source.is_codec());
                Self::Files(files.map(|source| source.media_id).collect())
            }
            object => Self::Holds(object.children()?.to_vec()),
        })
    }
}

/// Goes on from what `id` stands for. One thing may be below two others.
fn follow(id: u32, objects: &Objects, seen: &mut HashSet<u32>, files: &mut BTreeSet<u32>) {
    let mut open = vec![id];
    while let Some(id) = open.pop() {
        if !seen.insert(id) {
            continue;
        }
        match objects.get(&id) {
            Some(Object::Event(next) | Object::Holds(next)) => open.extend(next),
            Some(Object::Play(target)) => open.push(*target),
            Some(Object::Files(own)) => files.extend(own),
            None => {}
        }
    }
}

/// `events`: what they are called. A name belongs to a number by its hash.
fn link(events: impl Iterator<Item = String>, objects: &Objects) -> SoundNames {
    let mut names: HashMap<u32, Vec<String>> = HashMap::new();
    for event in events {
        let mut files = BTreeSet::new();
        let id = fnv1_hash(&event);
        if matches!(objects.get(&id), Some(Object::Event(_))) {
            follow(id, objects, &mut HashSet::new(), &mut files);
        }
        for file in files {
            names.entry(file).or_default().push(event.clone());
        }
    }
    for events in names.values_mut() {
        events.sort_unstable();
        events.dedup();
    }
    SoundNames(names)
}

impl Archive {
    /// Reads every sound bank: a second or so. What can't be read is left out.
    pub fn sound_names(&self) -> SoundNames {
        let Source::File(reader) = &self.source else { return SoundNames::default() };
        let Ok(Ok((events, _))) = catch_unwind(AssertUnwindSafe(|| load_game_audio(reader))) else {
            return SoundNames::default();
        };
        let objects = |entry: &Entry| {
            let data = reader.read(entry).ok()?;
            let parse = || {
                let section = BnkFile::parse(&data).ok()?.hirc?;
                let all = Hierarchy::from_section(&section);
                let own = |id| Some((id, Object::of(all.get(id)?)?));
                Some(section.entries.iter().filter_map(|entry| own(entry.object_id)).collect::<Vec<_>>())
            };
            catch_unwind(AssertUnwindSafe(parse)).ok()?
        };
        let is_bank = |entry: &&Entry| entry.name.to_ascii_lowercase().ends_with(".bnk");
        let banks: Vec<&Entry> = reader.entries().iter().filter(is_bank).collect();
        let found: Vec<_> = banks.par_iter().filter_map(|entry| objects(entry)).collect();
        link(events.iter().map(|(_, event)| event.wwise_event_name.clone()), &found.into_iter().flatten().collect())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_called_by_every_event_that_plays_it() {
        let (start, stop, both) = (fnv1_hash("Play_start"), fnv1_hash("Stop_start"), fnv1_hash("Play_both"));
        let objects = Objects::from([
            (start, Object::Event(vec![1])),
            (stop, Object::Event(vec![3])),
            (both, Object::Event(vec![1, 2])),
            (1, Object::Play(10)),
            (2, Object::Play(11)),
            // In itself by mistake, and with something that is in no bank.
            (10, Object::Holds(vec![20, 21, 10, 99])),
            (11, Object::Files(vec![702])),
            (20, Object::Files(vec![700])),
            (21, Object::Files(vec![701])),
        ]);
        let events = ["Play_start", "Stop_start", "Play_both", "Play_both", "Play_unknown"];
        let names = link(events.iter().map(ToString::to_string), &objects);
        assert_eq!(names.of(r"Data\Sounds\wwise\Media\700.wem"), ["Play_both", "Play_start"]);
        assert_eq!(names.of("702.WEM"), ["Play_both"]);
        assert_eq!(names.len(), 3);
        for none in ["703.wem", "700.bnk", "x.wem", "700"] {
            assert!(names.of(none).is_empty(), "{none}");
        }
    }

    /// `SHOT_ARCHIVE=.../Data.p4k cargo test -p sctoolbox-core names_of_the_game -- --ignored --nocapture`
    #[test]
    #[ignore = "needs the game"]
    fn names_of_the_game() {
        let archive = Archive::open(std::path::Path::new(&std::env::var("SHOT_ARCHIVE").unwrap())).unwrap();
        let start = std::time::Instant::now();
        let names = archive.sound_names();
        println!("{} named in {:?}", names.len(), start.elapsed());
        let files: Vec<&Entry> = archive.entries().iter().filter(|entry| number(&entry.name).is_some()).collect();
        let mut events = [0; 4];
        for file in &files {
            events[names.of(&file.name).len().min(3)] += 1;
        }
        println!("of {} files with no, one, two and more events: {events:?}", files.len());
        let size = |named: bool| -> u64 {
            files
                .iter()
                .filter(|file| names.of(&file.name).is_empty() != named)
                .map(|file| file.uncompressed_size)
                .sum()
        };
        println!("bytes named {} and not {}", size(true) >> 20, size(false) >> 20);
        let mut large = files.clone();
        large.sort_by_key(|file| std::cmp::Reverse(file.uncompressed_size));
        for file in large.iter().take(15).chain(files.iter().step_by(files.len() / 25)) {
            let names = names.of(&file.name);
            println!(
                "{:>10} {} {:?} {}",
                file.uncompressed_size,
                file.name,
                names.iter().take(3).collect::<Vec<_>>(),
                names.len()
            );
        }
    }

    /// Likewise `every_kind_of_sound_plays`.
    #[test]
    #[ignore = "needs the game"]
    fn every_kind_of_sound_plays() {
        use crate::sound::{Pcm, seconds};
        use std::sync::atomic::AtomicBool;
        let archive = Archive::open(std::path::Path::new(&std::env::var("SHOT_ARCHIVE").unwrap())).unwrap();
        let mut files: Vec<u32> = (0..archive.entries().len() as u32).collect();
        files.retain(|file| archive.entry(*file).name.ends_with(".wem"));
        let play = |file: &u32| {
            let wem = archive.read_raw(*file).unwrap();
            if wem.starts_with(b"PLUG") {
                return None;
            }
            let name = &archive.entry(*file).name;
            let sound =
                Pcm::of(&wem, &AtomicBool::new(false)).unwrap_or_else(|error| panic!("{name}: {error}")).unwrap();
            let told = seconds(&wem).unwrap();
            assert!((told - sound.seconds()).abs() < 0.05, "{name}: {told} and {}", sound.seconds());
            Some((sound.seconds(), sound.rate, name.clone()))
        };
        let mut sounds: Vec<_> = files.par_iter().step_by(20).filter_map(play).collect();
        sounds.sort_by(|a, b| b.0.total_cmp(&a.0));
        println!("{} sounds, the longest {:?}", sounds.len(), &sounds[..3]);
        files.sort_by_key(|file| std::cmp::Reverse(archive.entry(*file).uncompressed_size));
        let start = std::time::Instant::now();
        println!("the largest: {:?} in {:?}", play(&files[0]), start.elapsed());
    }
}
