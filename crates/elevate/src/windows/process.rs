//! Who a process is.

use super::check;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, LUID};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, GetTokenInformation, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_DEBUG_NAME,
    SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_INFORMATION_CLASS, TOKEN_PRIVILEGES,
    TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};

fn own_token(access: u32) -> io::Result<OwnedHandle> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the pseudo handle needs no closing; `token` is ours on success.
    unsafe {
        check(OpenProcessToken(GetCurrentProcess(), access, &mut token))?;
        Ok(OwnedHandle::from_raw_handle(token))
    }
}

/// The information as the system lays it out, aligned for its structures.
pub fn token_information(class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u64>> {
    let token = own_token(TOKEN_QUERY)?;
    let mut buffer = vec![0u64; 64];
    let mut needed = 0;
    let size = size_of_val(&buffer[..]) as u32;
    // SAFETY: the size given is the buffer's.
    check(unsafe { GetTokenInformation(token.as_raw_handle(), class, buffer.as_mut_ptr().cast(), size, &mut needed) })?;
    Ok(buffer)
}

pub fn is_elevated() -> bool {
    token_information(TokenElevation).is_ok_and(|information| {
        // SAFETY: that is what this class returns.
        unsafe { (*information.as_ptr().cast::<TOKEN_ELEVATION>()).TokenIsElevated != 0 }
    })
}

pub fn session(process: u32) -> io::Result<u32> {
    let mut session = 0;
    // SAFETY: writes one number.
    check(unsafe { ProcessIdToSessionId(process, &mut session) })?;
    Ok(session)
}

/// The executable a process runs. `None` is this one.
pub fn executable(process: Option<u32>) -> io::Result<PathBuf> {
    let opened = process.map(open).transpose()?;
    // SAFETY: the pseudo handle needs no closing.
    let handle = opened.as_ref().map_or_else(|| unsafe { GetCurrentProcess() }, |handle| handle.as_raw_handle());
    let mut buffer = vec![0u16; 32768];
    let mut length = buffer.len() as u32;
    // SAFETY: the length given is the buffer's.
    check(unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut length) })?;
    Ok(std::ffi::OsString::from_wide(&buffer[..length as usize]).into())
}

/// An administrator of another account needs a privilege to look at the
/// user's process.
fn open(process: u32) -> io::Result<OwnedHandle> {
    let attempt = || {
        // SAFETY: a null handle is the error.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process);
            if handle.is_null() { Err(io::Error::last_os_error()) } else { Ok(OwnedHandle::from_raw_handle(handle)) }
        }
    };
    match attempt() {
        Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32) => {
            debug_privilege(true)?;
            let result = attempt();
            let _ = debug_privilege(false);
            result
        }
        result => result,
    }
}

fn debug_privilege(enabled: bool) -> io::Result<()> {
    let token = own_token(TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY)?;
    let mut luid = LUID::default();
    // SAFETY: the structures live through the calls.
    unsafe {
        check(LookupPrivilegeValueW(std::ptr::null(), SE_DEBUG_NAME, &mut luid))?;
        let attributes = if enabled { SE_PRIVILEGE_ENABLED } else { 0 };
        let privileges = [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: attributes }];
        let state = TOKEN_PRIVILEGES { PrivilegeCount: 1, Privileges: privileges };
        let (none, nothing) = (std::ptr::null_mut(), std::ptr::null_mut());
        check(AdjustTokenPrivileges(token.as_raw_handle(), 0, &state, 0, none, nothing))?;
        // It succeeds without having done it.
        if GetLastError() == ERROR_NOT_ALL_ASSIGNED {
            return Err(io::Error::from_raw_os_error(ERROR_NOT_ALL_ASSIGNED as i32));
        }
    }
    Ok(())
}
