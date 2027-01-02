//! The app's side: the prompt, and the conversation with the helper.

use super::pipe::Server;
use super::{ARGUMENT, system_folder, wide};
use crate::wire::{self, Answer, MAX_ANSWER, MAX_REQUEST, Request};
use crate::{Done, Elevator, Error, Operation, files};
use std::io::{self, ErrorKind};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::time::Instant;
use windows_sys::Win32::Foundation::{APPMODEL_ERROR_NO_PACKAGE, ERROR_CANCELLED};
use windows_sys::Win32::Storage::Packaging::Appx::GetCurrentPackageFamilyName;
use windows_sys::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows_sys::Win32::System::Threading::GetProcessId;
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{SHOW_WINDOW_CMD, SW_HIDE, SW_SHOWNORMAL};

pub fn run(elevator: &Elevator, operations: &[Operation]) -> Result<Vec<Done>, Error> {
    let id = files::random_hex().map_err(Error::Launch)?;
    // There before the helper, so that nobody can take the name meanwhile.
    let server = Server::new(&id).map_err(Error::Launch)?;
    let arguments = format!("{ARGUMENT} {id} {}", std::process::id());
    let executable = executable(elevator.alias.as_deref()).map_err(Error::Launch)?;
    let owner = elevator.owner;
    // The shell wants a thread of its own kind.
    let started = std::thread::scope(|scope| scope.spawn(|| start(&executable, &arguments, owner, SW_HIDE)).join());
    let helper = match started {
        Ok(result) => result?,
        Err(_) => return Err(Error::Helper("could not be started".into())),
    };
    let deadline = Instant::now() + elevator.timeout;
    // SAFETY: a valid handle.
    let process = unsafe { GetProcessId(helper.as_raw_handle()) };
    if process == 0 {
        return Err(Error::Launch(io::Error::last_os_error()));
    }
    let answer = (|| {
        let mut connection = server.accept(&helper, process, deadline)?;
        if let Some(first) = elevator.allowed {
            first();
        }
        let request = Request { version: wire::VERSION, operations: operations.to_owned() };
        wire::send(&mut connection, &request, MAX_REQUEST)?;
        wire::receive::<Answer>(&mut connection, MAX_ANSWER)
    })();
    match answer {
        Ok(Answer { done, failed: Some(failure) }) => Err(Error::Operation { index: done.len(), failure }),
        Ok(Answer { done, failed: None }) if done.len() == operations.len() => Ok(done),
        Ok(_) => Err(Error::Helper("left operations out".into())),
        Err(error) if error.kind() == ErrorKind::TimedOut => Err(Error::TimedOut),
        Err(error) => Err(Error::Helper(format!("ended without an answer ({error})"))),
    }
}

/// Another program, which is not waited for.
pub fn open(program: &Path, arguments: &str, owner: isize) -> Result<(), Error> {
    std::thread::scope(|scope| scope.spawn(|| start(program, arguments, owner, SW_SHOWNORMAL)).join())
        .unwrap_or_else(|_| Err(Error::Helper("could not be started".into())))
        .map(drop)
}

fn start(executable: &Path, arguments: &str, owner: isize, show: SHOW_WINDOW_CMD) -> Result<OwnedHandle, Error> {
    let (file, parameters, verb) = (wide(executable), wide(arguments), wide("runas"));
    let folder = wide(system_folder().map_err(Error::Launch)?);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        hwnd: owner as _,
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        lpParameters: parameters.as_ptr(),
        lpDirectory: folder.as_ptr(),
        nShow: show,
        ..Default::default()
    };
    // SAFETY: the texts live through the call; the process handle is ours.
    unsafe {
        let com = CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
        let result = super::check(ShellExecuteExW(&mut info));
        if com >= 0 {
            CoUninitialize();
        }
        match result {
            Err(error) if error.raw_os_error() == Some(ERROR_CANCELLED as i32) => Err(Error::Cancelled),
            Err(error) => Err(Error::Launch(error)),
            Ok(()) if info.hProcess.is_null() => Err(Error::Helper("was started out of sight".into())),
            Ok(()) => Ok(OwnedHandle::from_raw_handle(info.hProcess)),
        }
    }
}

/// This one; in a package its alias, if the user hasn't turned that off.
/// Should it lead elsewhere, that process can't answer: not the same file.
fn executable(alias: Option<&str>) -> io::Result<PathBuf> {
    if let Some(alias) = alias
        && let Some(family) = package_family()
        && let Some(data) = std::env::var_os("LOCALAPPDATA")
    {
        let alias = PathBuf::from(data).join(r"Microsoft\WindowsApps").join(family).join(alias);
        if alias.symlink_metadata().is_ok() {
            return Ok(alias);
        }
    }
    std::env::current_exe()
}

pub fn package_family() -> Option<String> {
    let mut buffer = [0u16; 128];
    let mut length = buffer.len() as u32;
    // SAFETY: the length given is the buffer's; it comes back with the zero.
    let result = unsafe { GetCurrentPackageFamilyName(&mut length, buffer.as_mut_ptr()) };
    debug_assert!(result == 0 || result == APPMODEL_ERROR_NO_PACKAGE);
    (result == 0).then(|| String::from_utf16_lossy(&buffer[..(length as usize).saturating_sub(1)]))
}
