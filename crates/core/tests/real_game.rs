//! Against a real installation, which is only read: what is written goes to a
//! copy of its small files.
//!
//! `SCTOOLBOX_GAME=/games/StarCitizen/LIVE cargo test -p sctoolbox-core --release
//!  --test real_game -- --ignored --nocapture`

#![allow(clippy::unwrap_used)]

use sctoolbox_core::dcb::DataCore;
use sctoolbox_core::files;
use sctoolbox_core::install;
use sctoolbox_core::localization::{Advanced, Content, Installation, Installed, Language};
use sctoolbox_core::p4k::{Archive, Item, Kind, ROOT};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::Instant;

fn game() -> PathBuf {
    std::env::var_os("SCTOOLBOX_GAME").expect("set SCTOOLBOX_GAME").into()
}

fn timed<T>(what: &str, work: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = work();
    println!("{what}: {:.0?}", start.elapsed());
    result
}

#[test]
#[ignore = "needs a game"]
fn finds_the_game() {
    let game = game();
    assert!(install::is_game(&game));
    for chosen in [game.as_path(), game.parent().unwrap(), game.parent().unwrap().parent().unwrap()] {
        let found = install::find_games(Some(chosen), "", None, &install::CHANNELS).unwrap();
        println!("{} -> {found:?}", chosen.display());
        assert!(found.contains(&game), "{}", chosen.display());
    }
}

#[test]
#[ignore = "needs a game"]
fn reads_the_archive() {
    let archive = timed("open", || Archive::open(&game().join("Data.p4k"))).unwrap();
    println!("{} files", archive.entries().len());
    let root = timed("index", || archive.list(ROOT));
    println!("{:?}", root.iter().map(|item| archive.name(*item)).collect::<Vec<_>>());
    assert!(!root.is_empty());

    let never = AtomicBool::new(false);
    for query in ["gladius", "global.ini"] {
        let found = timed(query, || archive.search(query, ROOT, &never)).unwrap();
        println!("  {} found", found.len());
        assert!(!found.is_empty());
    }

    // A few hundred of every kind that can be shown, from all over the archive.
    for kind in [Kind::Text, Kind::Image] {
        let all: Vec<u32> = (0..archive.entries().len() as u32)
            .filter(|file| Kind::of(&archive.entry(*file).name) == kind && archive.entry(*file).uncompressed_size > 0)
            .collect();
        let sample: Vec<u32> = all.iter().copied().step_by((all.len() / 300).max(1)).collect();
        let failed: Vec<String> = timed("previews", || {
            sample
                .iter()
                .filter_map(|file| {
                    archive.preview(*file).err().map(|error| format!("{}: {error:#}", archive.entry(*file).name))
                })
                .collect()
        });
        println!("{kind:?}: {} files, {} tried, {} failed", all.len(), sample.len(), failed.len());
        failed.iter().take(15).for_each(|line| println!("  {line}"));
        assert!(failed.len() * 50 <= sample.len(), "more than 2% of {kind:?} failed");
    }
}

#[test]
#[ignore = "needs a game"]
fn reads_the_datacore() {
    let archive = Archive::open(&game().join("Data.p4k")).unwrap();
    let data = timed("unpack", || archive.read("Data\\Game2.dcb")).unwrap();
    let data = timed("open", || DataCore::open(data)).unwrap();
    println!("{}, {} records", data.size(), data.records().len());
    let step = (data.records().len() / 2000).max(1);
    timed("2000 records as XML", || {
        for record in data.records().iter().step_by(step) {
            let xml = data.xml(record.index, 1 << 20).unwrap_or_else(|error| panic!("{}: {error:#}", record.path));
            assert!(xml.text.contains('<'), "{}", record.path);
        }
    });
    let hits = timed("search", || data.search("AEGS_Gladius", &AtomicBool::new(false))).unwrap().unwrap();
    println!("{} hits", hits.len());
    assert!(!hits.is_empty());
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

#[test]
#[ignore = "needs a game"]
fn localizes_a_copy() {
    let (game, copied) = (game(), tempfile::tempdir().unwrap());
    copy(&game.join("data"), &copied.path().join("data"));
    for file in ["USER.cfg", "user.cfg"] {
        let _ = std::fs::copy(game.join(file), copied.path().join(file));
    }
    let language = Language::default();
    let (real, copied) = (Installation::new(&game, language), Installation::new(copied.path(), language));
    let before = real.status().unwrap();
    println!("installed: {before:?}");
    assert_eq!(copied.status().unwrap(), before);
    let translated = files::read_text(&real.ini_file()).unwrap().expect("a localization is installed");

    copied.set_enabled(!before.enabled).unwrap();
    assert_eq!(copied.status().unwrap().enabled, !before.enabled);
    copied.set_enabled(before.enabled).unwrap();
    assert_eq!(copied.status().unwrap(), before);

    let archive = Archive::open(&game.join("Data.p4k")).unwrap();
    let found = archive.find("Data\\Localization\\english\\global.ini");
    let Some(Item::File(file)) = found else { panic!("no English texts: {found:?}") };
    let english = files::decode(&archive.read(&archive.entry(file).name).unwrap());
    let classes = timed("sort by class", || Advanced::new(&english, &translated)).unwrap();
    println!("English and translated lines: {:?}", classes.counts());
    for class in &classes.classes {
        println!("  {}: {}", class.name("zh_CN"), class.keys.len());
    }
    let text = classes.compose();
    let content = Content { text, version: Some("test".into()), advanced: true, ..Content::default() };
    timed("install", || copied.install(&content)).unwrap();
    let after = copied.status().unwrap();
    assert!(after.enabled && after.advanced);
    assert_eq!(after.installed, Installed::Version("test".into()));

    copied.uninstall().unwrap();
    assert!(!copied.ini_file().exists());
    assert!(!copied.status().unwrap().enabled);
    assert_eq!(real.status().unwrap(), before);
}
