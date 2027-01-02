//! On a real file system. Those that change the system itself are ignored:
//! run them where that does no harm (`-- --ignored`), such as in a fresh Wine
//! prefix.

use super::folder::{Folder, set_hosts};
use super::pipe::{self, Server};
use super::{acl, helper, registry, signature, system_folder};
use crate::hosts::{self, Host, HostEntry};
use crate::{Done, Failure, FileChange};
use std::io::{ErrorKind, Read, Write};
use std::os::windows::io::{BorrowedHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ;

struct Game {
    dir: tempfile::TempDir,
    live: PathBuf,
}

fn game() -> Game {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join(r"StarCitizen\LIVE");
    std::fs::create_dir_all(live.join("Bin64")).unwrap();
    std::fs::write(live.join("Data.p4k"), "").unwrap();
    std::fs::write(live.join(r"Bin64\StarCitizen.exe"), "").unwrap();
    Game { dir, live }
}

fn write(path: &str) -> FileChange {
    FileChange::Write { path: path.into(), text: "new".into() }
}

fn read(path: PathBuf) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn link_folder(link: &Path, to: &Path) -> bool {
    let status = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(link).arg(to).status();
    let made = status.is_ok_and(|status| status.success()) && link.symlink_metadata().is_ok();
    if !made {
        eprintln!("no links here: a part of this test is left out");
    }
    made
}

#[test]
fn files_are_written_replaced_and_removed() {
    let Game { live, dir: _dir } = game();
    let folder = Folder::game(&live).unwrap();
    std::fs::write(live.join("user.cfg"), "old").unwrap();
    for path in ["user.cfg", r"data\Localization\chinese_(simplified)\global.ini", "data/system.cfg"] {
        folder.change(&write(path)).unwrap();
        assert_eq!(read(live.join(path)), "new");
        folder.change(&write(path)).unwrap();
        folder.change(&FileChange::Remove { path: path.into() }).unwrap();
        assert!(!live.join(path).exists());
        folder.change(&FileChange::Remove { path: path.into() }).unwrap();
    }
    folder.change(&FileChange::Remove { path: "user/none/a.xml".into() }).unwrap();
    // Nothing temporary stays.
    assert_eq!(std::fs::read_dir(&live).unwrap().count(), 3);
}

#[test]
fn a_folder_without_the_game_is_refused() {
    let Game { dir, live } = game();
    assert!(Folder::game(dir.path()).is_err());
    std::fs::remove_file(live.join("Data.p4k")).unwrap();
    assert!(Folder::game(&live).is_err());
}

#[test]
fn a_second_name_of_another_file_is_not_written_through() {
    let Game { dir, live } = game();
    let other = dir.path().join("other.txt");
    std::fs::write(&other, "other").unwrap();
    std::fs::hard_link(&other, live.join("user.cfg")).unwrap();
    let folder = Folder::game(&live).unwrap();
    folder.change(&write("user.cfg")).unwrap();
    assert_eq!((read(other), read(live.join("user.cfg"))), ("other".into(), "new".into()));
}

#[test]
fn a_file_is_made_from_the_old_one() {
    let Game { dir, live } = game();
    let (path, other) = (live.join(r"Bin64\a.asar"), dir.path().join("other"));
    std::fs::write(&other, "old").unwrap();
    std::fs::hard_link(&other, &path).unwrap();
    let folder = Folder::game(&live).unwrap();
    let count = || std::fs::read_dir(live.join("Bin64")).unwrap().count();
    let before = count();
    let failed = folder.rewrite(&["Bin64"], "a.asar", |_, new| {
        new.write_all(b"half")?;
        Err(ErrorKind::InvalidData.into())
    });
    assert!(failed.is_err());
    assert_eq!((read(path.clone()), count()), ("old".into(), before));
    let add = |old: &mut std::fs::File, new: &mut std::fs::File| {
        std::io::copy(old, new)?;
        new.write_all(b" and new")
    };
    folder.rewrite(&["Bin64"], "a.asar", add).unwrap();
    assert_eq!((read(path), read(other), count()), ("old and new".into(), "old".into(), before));
    assert!(folder.rewrite(&["Bin64"], "none.asar", add).is_err());
}

#[test]
fn links_below_the_game_are_refused() {
    let Game { dir, live } = game();
    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    if !link_folder(&live.join("data"), &outside) {
        return;
    }
    let folder = Folder::game(&live).unwrap();
    for change in [write("data/system.cfg"), write("data/Localization/a/global.ini")] {
        assert!(matches!(folder.change(&change), Err(Failure::Refused(_))));
    }
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
    // To the game's folder they may lead.
    let moved = dir.path().join("moved");
    assert!(link_folder(&moved, &live));
    assert!(Folder::game(&moved).unwrap().path().ends_with(r"StarCitizen\LIVE"));
}

#[test]
fn a_held_folder_stays() {
    let Game { dir, live } = game();
    let folder = Folder::game(&live).unwrap();
    assert!(std::fs::rename(&live, dir.path().join("gone")).is_err());
    drop(folder);
    std::fs::rename(&live, dir.path().join("gone")).unwrap();
}

#[test]
fn access_is_granted_to_what_is_only_the_games() {
    let Game { dir, live } = game();
    let other = dir.path().join("other.txt");
    std::fs::write(&other, "").unwrap();
    std::fs::hard_link(&other, live.join("user.cfg")).unwrap();
    let granted = acl::grant(&Folder::game(&live).unwrap()).unwrap();
    assert!(acl::grant(&Folder::open(dir.path()).unwrap()).is_err());
    // LIVE, Data.p4k, Bin64, StarCitizen.exe.
    assert_eq!(granted, Done::AccessGranted { changed: 4, skipped: 1 });
    std::fs::write(live.join("Data.p4k"), "still writable").unwrap();
}

#[test]
fn an_unsigned_program_does_not_run() {
    let Game { live, dir: _dir } = game();
    let folder = Folder::game(&live).unwrap();
    let program = folder.file(&["Bin64"], "StarCitizen.exe", FILE_GENERIC_READ).unwrap();
    assert!(matches!(signature::check(&program, signature::LAUNCHER), Err(Failure::Unsigned(_))));
}

#[test]
fn the_tests_are_not_the_helper() {
    assert_eq!(helper::helper_main(), None);
}

#[test]
#[ignore = "changes the hosts file"]
fn the_hosts_file_keeps_other_lines() {
    let path = system_folder().unwrap().join(r"drivers\etc\hosts");
    let before = std::fs::read(&path).unwrap_or_default();
    let entries = [HostEntry { ip: "8.8.8.8".parse().unwrap(), host: Host::Rsi }];
    set_hosts(&entries).unwrap();
    assert_eq!(hosts::read(&std::fs::read(&path).unwrap()), entries);
    set_hosts(&[]).unwrap();
    assert!(std::fs::read(&path).unwrap().starts_with(&before));
}

#[test]
#[ignore = "changes the registry"]
fn the_sector_size_is_set_and_removed() {
    registry::set_nvme_sector_size(true).unwrap();
    registry::set_nvme_sector_size(false).unwrap();
    registry::set_nvme_sector_size(false).unwrap();
}

/// For `ELEVATE_TEST_LAUNCHER` and `ELEVATE_TEST_ANTI_CHEAT`, the real files.
#[test]
#[ignore = "needs the makers' programs"]
fn the_makers_programs_are_recognized() {
    for (variable, maker) in
        [("ELEVATE_TEST_LAUNCHER", signature::LAUNCHER), ("ELEVATE_TEST_ANTI_CHEAT", signature::ANTI_CHEAT)]
    {
        let path = PathBuf::from(std::env::var_os(variable).expect(variable));
        let folder = Folder::open(path.parent().unwrap()).unwrap();
        let program = folder.file(&[], path.file_name().unwrap().to_str().unwrap(), FILE_GENERIC_READ).unwrap();
        signature::check(&program, maker).unwrap();
        assert!(signature::check(&program, "Somebody Else").is_err());
    }
}

/// Something to watch that doesn't end.
fn this_process() -> OwnedHandle {
    // SAFETY: the pseudo handle; what is kept is a copy.
    let this = unsafe { BorrowedHandle::borrow_raw(windows_sys::Win32::System::Threading::GetCurrentProcess()) };
    this.try_clone_to_owned().unwrap()
}

fn client(id: &str) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new().read(true).write(true).open(pipe::name(id))
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

#[test]
fn a_big_message_goes_both_ways() {
    let id = crate::files::random_hex().unwrap();
    let server = Server::new(&id).unwrap();
    assert!(Server::new(&id).is_err(), "the name is taken");
    let this = this_process();
    let text: Vec<u8> = (0..5_000_000u32).map(|n| n as u8).collect();
    std::thread::scope(|scope| {
        let echo = scope.spawn(|| {
            let mut pipe = client(&id).unwrap();
            assert!(client(&id).is_err(), "there is room for one");
            let mut text = vec![0; 5_000_000];
            pipe.read_exact(&mut text).unwrap();
            pipe.write_all(&text).unwrap();
            pipe.sync_all().unwrap();
        });
        let mut connection = server.accept(&this, std::process::id(), soon()).unwrap();
        connection.write_all(&text).unwrap();
        let mut back = vec![0; text.len()];
        connection.read_exact(&mut back).unwrap();
        assert!(back == text);
        echo.join().unwrap();
        assert_eq!(connection.read(&mut [0]).unwrap(), 0);
    });
}

#[test]
fn another_process_is_thrown_out() {
    let id = crate::files::random_hex().unwrap();
    let server = Server::new(&id).unwrap();
    std::thread::scope(|scope| {
        let stranger = scope.spawn(|| client(&id).unwrap().read(&mut [0]));
        let deadline = Instant::now() + Duration::from_millis(500);
        let this = this_process();
        let result = server.accept(&this, std::process::id() + 1, deadline);
        assert_eq!(result.err().unwrap().kind(), ErrorKind::TimedOut);
        assert!(!matches!(stranger.join().unwrap(), Ok(1..)));
    });
}

#[test]
fn a_helper_that_ends_is_noticed() {
    let server = Server::new(&crate::files::random_hex().unwrap()).unwrap();
    let helper = std::process::Command::new("cmd").args(["/C", "exit"]).spawn().unwrap();
    let (id, helper) = (helper.id(), OwnedHandle::from(helper));
    let start = Instant::now();
    let result = server.accept(&helper, id, soon());
    assert_eq!(result.err().unwrap().kind(), ErrorKind::UnexpectedEof);
    assert!(start.elapsed() < Duration::from_secs(4));
}
