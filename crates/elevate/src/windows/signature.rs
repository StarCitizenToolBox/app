//! Whether a program is its maker's.

use super::folder::HeldFile;
use super::wide;
use crate::Failure;
use std::os::windows::io::AsRawHandle;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Security::Cryptography::{CERT_NAME_ATTR_TYPE, CertGetNameStringW, szOID_ORGANIZATION_NAME};
use windows_sys::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO, WTD_CHOICE_FILE,
    WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvSignerFromChain,
    WTHelperProvDataFromStateData, WinVerifyTrust,
};

/// The organization in the certificate, as of RSI Launcher 2.x and the
/// EasyAntiCheat that comes with the game at the end of 2026.
pub const LAUNCHER: &str = "Roberts Space Industries LLC";
pub const ANTI_CHEAT: &str = "EasyAntiCheat Oy";

/// The file stays open, and so unchanged, from here until it runs.
pub fn check(program: &HeldFile, maker: &str) -> Result<(), Failure> {
    if organization(program).as_deref() == Some(maker) {
        return Ok(());
    }
    Err(Failure::Unsigned(program.path.display().to_string()))
}

/// Of the signer, if the signature is valid and trusted. Without asking the
/// network whether it was revoked: that would be a refusal when offline.
fn organization(program: &HeldFile) -> Option<String> {
    let path = wide(&program.path);
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: path.as_ptr(),
        hFile: program.file.as_raw_handle(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // No window, and none to ask for.
    let window: HANDLE = std::ptr::null_mut();
    // SAFETY: the structures live until the state is closed, and what is read
    // from the state is copied before.
    unsafe {
        let trusted = WinVerifyTrust(window, &mut action, (&raw mut data).cast()) == 0;
        let name = trusted.then(|| signer(data.hWVTStateData)).flatten();
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(window, &mut action, (&raw mut data).cast());
        name
    }
}

/// # Safety
/// `state` is that of a successful check, not closed yet.
unsafe fn signer(state: HANDLE) -> Option<String> {
    // SAFETY: each pointer is looked at before it is followed.
    unsafe {
        let provider = WTHelperProvDataFromStateData(state);
        let signer = (!provider.is_null()).then(|| WTHelperGetProvSignerFromChain(provider, 0, 0, 0))?;
        if signer.is_null() || (*signer).csCertChain == 0 || (*signer).pasCertChain.is_null() {
            return None;
        }
        let certificate = (*(*signer).pasCertChain).pCert;
        let mut buffer = [0u16; 256];
        let (oid, size) = (szOID_ORGANIZATION_NAME.cast(), buffer.len() as u32);
        let length = CertGetNameStringW(certificate, CERT_NAME_ATTR_TYPE, 0, oid, buffer.as_mut_ptr(), size);
        Some(String::from_utf16_lossy(&buffer[..(length as usize).saturating_sub(1)]))
    }
}
