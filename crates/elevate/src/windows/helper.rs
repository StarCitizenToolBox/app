//! The elevated side. Trusts nothing it is told.

use super::folder::{self, Folder, HeldFile};
use super::{ARGUMENT, acl, check, pipe, process, registry, signature, system_folder};
use crate::wire::{self, Answer, MAX_ANSWER, MAX_REQUEST, Request};
use crate::{Done, Failure, Operation, game, operation};
use sctoolbox_asar::Archive;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_READ, SECURITY_IDENTIFICATION};
use windows_sys::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories};
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessAffinityMask, HIGH_PRIORITY_CLASS, SetProcessAffinityMask, WaitForSingleObject,
};

/// To connect and to be told what to do. Afterwards an operation is at work.
const PATIENCE: Duration = Duration::from_secs(30);
const SETUP_TIME: Duration = Duration::from_secs(120);
/// For whoever looks at the exit code; the app gets an [`Answer`].
const FAILED: i32 = 1;

pub fn helper_main() -> Option<i32> {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next()? != ARGUMENT {
        return None;
    }
    let arguments: Option<Vec<String>> = arguments.map(|argument| argument.into_string().ok()).collect();
    Some(match arguments.as_deref() {
        Some([id, app]) if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) => {
            app.parse().map_or(FAILED, |app| if serve(id, app).is_ok() { 0 } else { FAILED })
        }
        _ => FAILED,
    })
}

fn serve(id: &str, app: u32) -> io::Result<()> {
    // SAFETY: no library of the folder we or the user are in.
    check(unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) })?;
    if !process::is_elevated() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    let asked = Arc::new(AtomicBool::new(false));
    give_up_unless(asked.clone());
    let mut pipe = connect(id)?;
    check_app(&pipe, app)?;
    let request: Request = wire::receive(&mut pipe, MAX_REQUEST)?;
    asked.store(true, Ordering::SeqCst);
    let answer = answer(&request);
    give_up_unless(Arc::default());
    wire::send(&mut pipe, &answer, MAX_ANSWER)?;
    // Waits until the app has read it.
    pipe.sync_all()
}

/// Never stays behind because the app doesn't talk or listen.
fn give_up_unless(done: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        std::thread::sleep(PATIENCE);
        if !done.load(Ordering::SeqCst) {
            std::process::exit(FAILED);
        }
    });
}

fn connect(id: &str) -> io::Result<File> {
    let start = Instant::now();
    loop {
        // Who owns the pipe may learn who we are, but not act as us.
        let pipe =
            OpenOptions::new().read(true).write(true).security_qos_flags(SECURITY_IDENTIFICATION).open(pipe::name(id));
        match pipe {
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && start.elapsed() < PATIENCE => {
                std::thread::sleep(Duration::from_millis(50));
            }
            pipe => return pipe,
        }
    }
}

/// The pipe is of the process that says so, in the user's session, and that
/// runs this very executable. Not proof against a program that has put itself
/// into the app; the operations have to be harmless enough for that.
fn check_app(pipe: &File, app: u32) -> io::Result<()> {
    let mut server = 0;
    // SAFETY: writes one number.
    check(unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut server) })?;
    let lower = |path: std::path::PathBuf| path.to_string_lossy().to_lowercase();
    let same = server == app
        && process::session(app)? == process::session(std::process::id())?
        && lower(process::executable(Some(app))?) == lower(process::executable(None)?);
    if same { Ok(()) } else { Err(ErrorKind::PermissionDenied.into()) }
}

fn answer(request: &Request) -> Answer {
    let mut done = Vec::new();
    let refused = |why: String| Answer { done: Vec::new(), failed: Some(Failure::Refused(why)) };
    if request.version != wire::VERSION {
        return refused("the app was updated, start it again".into());
    }
    // All of them before the first is done.
    if let Err(invalid) = operation::validate_all(&request.operations) {
        return refused(invalid.to_string());
    }
    for operation in &request.operations {
        match perform(operation) {
            Ok(result) => done.push(result),
            Err(failure) => return Answer { done, failed: Some(failure) },
        }
    }
    Answer { done, failed: None }
}

fn perform(operation: &Operation) -> Result<Done, Failure> {
    match operation {
        Operation::SetHosts { entries } => {
            folder::set_hosts(entries).map_err(|error| Failure::system("the hosts file", &error))?;
        }
        Operation::SetNvmeSectorSize { enabled } => {
            registry::set_nvme_sector_size(*enabled).map_err(|error| Failure::system("the registry", &error))?;
        }
        Operation::ChangeGameFiles { game, changes } => {
            let game = Folder::game(game)?;
            changes.iter().try_for_each(|change| game.change(change))?;
        }
        Operation::GrantGameAccess { game } => return acl::grant(&Folder::game(game)?),
        Operation::InstallAntiCheat { game } => install_anti_cheat(game)?,
        Operation::LaunchRsiLauncher { launcher, affinity } => launch(launcher, *affinity)?,
        Operation::PatchRsiLauncher { launcher, version, script } => rewrite(launcher, |archive, new| {
            if archive.version() != version {
                return Err(io::Error::new(ErrorKind::InvalidInput, "the launcher was updated in the meantime"));
            }
            archive.patch(script, new)
        })?,
        Operation::RestoreRsiLauncher { launcher } => rewrite(launcher, |archive, new| archive.restore(new))?,
    }
    Ok(Done::Finished)
}

fn install_anti_cheat(path: &Path) -> Result<(), Failure> {
    const FOLDER: &str = "EasyAntiCheat";
    let game = Folder::game(path)?;
    let mut settings = game.file(&[FOLDER], "Settings.json", FILE_GENERIC_READ)?;
    let settings = settings.read(1 << 20).map_err(|error| Failure::system("EasyAntiCheat's settings", &error))?;
    let product = game::anti_cheat_product(&settings)?;
    let setup = game.file(&[FOLDER], "EasyAntiCheat_EOS_Setup.exe", FILE_GENERIC_READ)?;
    signature::check(&setup, signature::ANTI_CHEAT)?;
    let failed = |error: io::Error| Failure::system(setup.path.display().to_string(), &error);
    let mut child = command(&setup.path)?.args(["install", &product]).spawn().map_err(failed)?;
    match wait(&mut child, SETUP_TIME).map_err(failed)? {
        Some(0) => Ok(()),
        Some(code) => Err(Failure::ExitCode(code)),
        None => Err(Failure::TimedOut),
    }
}

/// The launcher by its maker's signature, and its folder.
fn launcher(path: &Path) -> Result<(Folder, HeldFile), Failure> {
    let (Some(folder), Some(name)) = (path.parent(), path.file_name().and_then(|name| name.to_str())) else {
        return Err(Failure::Refused(path.display().to_string()));
    };
    let folder = Folder::open(folder)?;
    let launcher = folder.file(&[], name, FILE_GENERIC_READ)?;
    signature::check(&launcher, signature::LAUNCHER)?;
    Ok((folder, launcher))
}

fn rewrite(
    path: &Path,
    change: impl FnOnce(&mut Archive<&mut File>, &mut File) -> io::Result<()>,
) -> Result<(), Failure> {
    let (folder, _launcher) = launcher(path)?;
    folder.rewrite(&["resources"], "app.asar", |old, new| change(&mut Archive::open(old)?, new))
}

fn launch(path: &Path, affinity: Option<u64>) -> Result<(), Failure> {
    let (_, launcher) = launcher(path)?;
    let mut command = command(&launcher.path)?;
    let spawn = |command: &mut Command| {
        command.spawn().map(drop).map_err(|error| Failure::system(launcher.path.display().to_string(), &error))
    };
    let Some(affinity) = affinity else { return spawn(&mut command) };
    command.creation_flags(HIGH_PRIORITY_CLASS);
    // A program starts with the processors of the one that starts it.
    let failed = |error: io::Error| Failure::system("choosing processors", &error);
    let (mut own, mut all) = (0, 0);
    // SAFETY: the pseudo handle needs no closing.
    let set = |mask| check(unsafe { SetProcessAffinityMask(GetCurrentProcess(), mask) });
    // SAFETY: writes two numbers.
    check(unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut own, &mut all) }).map_err(failed)?;
    set(affinity as usize & all).map_err(failed)?;
    let result = spawn(&mut command);
    let _ = set(own);
    result
}

fn command(program: &Path) -> Result<Command, Failure> {
    let mut command = Command::new(program);
    command.current_dir(system_folder().map_err(|error| Failure::system("the system folder", &error))?);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    Ok(command)
}

/// The exit code, or `None` after killing it when the time is over.
fn wait(child: &mut Child, time: Duration) -> io::Result<Option<i32>> {
    // SAFETY: a valid handle.
    if unsafe { WaitForSingleObject(child.as_raw_handle(), time.as_millis() as u32) } != WAIT_OBJECT_0 {
        child.kill()?;
        child.wait()?;
        return Ok(None);
    }
    Ok(child.wait()?.code())
}
