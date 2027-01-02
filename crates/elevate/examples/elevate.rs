//! Runs one operation with the real prompt: for tests on Windows, as a plain
//! exe and inside an MSIX package.
//!
//! `elevate hosts | hosts-off | nvme | nvme-off | write <LIVE> | grant <LIVE> |
//! anti-cheat <LIVE> | launcher <RSI Launcher.exe> | patch <RSI Launcher.exe>
//! <version> <script> | restore <RSI Launcher.exe>`, with `ELEVATE_ALIAS` for
//! the package's execution alias.

use sctoolbox_elevate::hosts::{Host, HostEntry};
use sctoolbox_elevate::{Elevator, FileChange, Operation, Run};
use std::path::PathBuf;

fn main() {
    if let Some(code) = sctoolbox_elevate::helper_main() {
        std::process::exit(code);
    }
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let path = || PathBuf::from(arguments.get(1).map(String::as_str).unwrap_or_default());
    let operation = match arguments.first().map(String::as_str) {
        Some("hosts") => {
            Operation::SetHosts { entries: vec![HostEntry { ip: [1, 1, 1, 1].into(), host: Host::Recaptcha }] }
        }
        Some("hosts-off") => Operation::SetHosts { entries: Vec::new() },
        Some("nvme") => Operation::SetNvmeSectorSize { enabled: true },
        Some("nvme-off") => Operation::SetNvmeSectorSize { enabled: false },
        Some("write") => {
            let change = FileChange::Write { path: "data/Localization/test/global.ini".into(), text: "a=b".into() };
            Operation::ChangeGameFiles { game: path(), changes: vec![change] }
        }
        Some("grant") => Operation::GrantGameAccess { game: path() },
        Some("anti-cheat") => Operation::InstallAntiCheat { game: path() },
        Some("launcher") => Operation::LaunchRsiLauncher { launcher: path(), affinity: None },
        Some("patch") => {
            let argument = |at: usize| arguments.get(at).cloned().unwrap_or_default();
            let script = std::fs::read_to_string(argument(3)).unwrap_or_default();
            Operation::PatchRsiLauncher { launcher: path(), version: argument(2), script }
        }
        Some("restore") => Operation::RestoreRsiLauncher { launcher: path() },
        _ => {
            eprintln!("see the top of examples/elevate.rs");
            std::process::exit(2);
        }
    };
    println!("elevated already: {}", sctoolbox_elevate::is_elevated());
    let mut elevator = Elevator::default();
    if let Ok(alias) = std::env::var("ELEVATE_ALIAS") {
        elevator = elevator.execution_alias(alias);
    }
    match elevator.run(&[operation]) {
        Ok(done) => println!("{done:?}"),
        Err(error) => {
            println!("{error:?}: {error}");
            std::process::exit(1);
        }
    }
}
