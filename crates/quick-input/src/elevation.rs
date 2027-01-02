//! Windows lets no program send keys to one with more rights, and no hook see
//! the keys typed there.

use std::sync::OnceLock;
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HANDLE, HWND};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Whether the window's program runs as administrator and we don't.
pub fn is_out_of_reach(window: HWND) -> bool {
    static OWN: OnceLock<bool> = OnceLock::new();
    if *OWN.get_or_init(|| is_elevated(unsafe { GetCurrentProcess() }).unwrap_or(false)) {
        return false;
    }
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else { return false };
    let process = Handle(process);
    // Its token is kept from us as well.
    is_elevated(process.0).unwrap_or_else(|error| error.code() == E_ACCESSDENIED)
}

fn is_elevated(process: HANDLE) -> windows::core::Result<bool> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token)? };
    let token = Handle(token);
    let mut elevation = TOKEN_ELEVATION::default();
    let size = size_of::<TOKEN_ELEVATION>() as u32;
    let to = Some((&raw mut elevation).cast());
    unsafe { GetTokenInformation(token.0, TokenElevation, to, size, &mut 0)? };
    Ok(elevation.TokenIsElevated != 0)
}
