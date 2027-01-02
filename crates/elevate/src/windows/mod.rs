//! The app's side is `launch`, the elevated one `helper`.

mod acl;
mod folder;
mod helper;
mod launch;
mod pipe;
mod process;
mod registry;
mod signature;
#[cfg(test)]
mod tests;

pub use helper::helper_main;
pub use launch::{open, package_family, run};
pub use process::is_elevated;

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

/// `SCToolBox.exe --sctoolbox-elevated <pipe> <process id of the app>`.
const ARGUMENT: &str = "--sctoolbox-elevated";

fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

/// For functions that return zero when they fail.
fn check(result: i32) -> io::Result<()> {
    if result == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// For functions that return the error.
fn check_code(code: u32) -> io::Result<()> {
    if code == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(code as i32)) }
}

/// Not from the environment, which belongs to the user.
fn system_folder() -> io::Result<PathBuf> {
    let mut buffer = [0u16; 260];
    // SAFETY: the length given is the buffer's.
    let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if length == 0 || length >= buffer.len() {
        return Err(io::Error::last_os_error());
    }
    Ok(std::ffi::OsString::from_wide(&buffer[..length]).into())
}
