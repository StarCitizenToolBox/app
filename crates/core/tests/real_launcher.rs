//! Against a real RSI Launcher, which is only read: a copy of its archive is
//! changed, in the folder `SCTOOLBOX_COPY`, and left there changed for other
//! readers.
//!
//! `SCTOOLBOX_COPY=/tmp/copy SCTOOLBOX_LAUNCHER="/…/RSI Launcher"
//!  SCTOOLBOX_LAUNCHER_SCRIPT=/…/b2243dcc.tar.gz cargo test -p sctoolbox-core
//!  --test real_launcher -- --ignored --nocapture`

#![allow(clippy::unwrap_used)]

use sctoolbox_core::launcher::{self, Language, Launcher, Options};
use std::path::{Path, PathBuf};
use std::time::Instant;

fn path(name: &str) -> PathBuf {
    std::env::var_os(name).unwrap_or_else(|| panic!("set {name}")).into()
}

fn timed<T>(what: &str, work: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = work();
    println!("{what}: {:.0?}", start.elapsed());
    result
}

#[test]
#[ignore = "needs a launcher"]
fn finds_the_launcher() {
    let launcher = path("SCTOOLBOX_LAUNCHER");
    println!("found by itself: {:?}", launcher::find(None, None, None));
    println!("running: {}", timed("processes", launcher::is_running));
    assert_eq!(launcher::find(Some(&launcher), None, None), Some(launcher));
}

#[test]
#[ignore = "needs a launcher"]
fn changes_a_copy_and_changes_it_back() {
    let (source, copy) = (path("SCTOOLBOX_LAUNCHER").join("resources/app.asar"), path("SCTOOLBOX_COPY"));
    let archive = copy.join("resources/app.asar");
    std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
    std::fs::copy(&source, &archive).unwrap();
    let same = |path: &Path| std::fs::read(path).unwrap() == std::fs::read(&source).unwrap();

    let launcher = timed("read", || Launcher::read(&copy)).unwrap();
    println!("{launcher:?}");
    assert!(!launcher.patched, "take a launcher nobody changed");
    let script = timed("script", || launcher::read_script(&path("SCTOOLBOX_LAUNCHER_SCRIPT"))).unwrap();
    println!("published: {:?}", Options::read(&script));
    for (language, boost) in [(Language::French, false), (Language::Simplified, true)] {
        let options = Options { language: Some(language), boost: Some(boost) };
        timed("patch", || launcher.patch(&options.write(&script))).unwrap();
        let patched = Launcher::read(&copy).unwrap();
        assert_eq!(patched, Launcher { patched: true, restorable: true, options, ..launcher.clone() });
    }
    let patched = copy.join("patched.asar");
    std::fs::copy(&archive, &patched).unwrap();
    timed("restore", || launcher.restore()).unwrap();
    assert!(same(&archive));
    std::fs::rename(&patched, &archive).unwrap();
}
