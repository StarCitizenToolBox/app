//! One value.

use super::{check_code, wide};
use std::io;
use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, KEY_WOW64_64KEY, REG_MULTI_SZ, REG_OPTION_NON_VOLATILE, RegCloseKey,
    RegCreateKeyExW, RegDeleteValueW, RegSetValueExW,
};

const KEY: &str = r"SYSTEM\CurrentControlSet\Services\stornvme\Parameters\Device";
const VALUE: &str = "ForcedPhysicalSectorSizeInBytes";
/// Every drive, with sectors of 4095 bytes: Windows then uses 4096. A list of
/// texts, which an empty one ends.
const DATA: &str = "* 4095\0\0";

pub fn set_nvme_sector_size(enabled: bool) -> io::Result<()> {
    let (path, name) = (wide(KEY), wide(VALUE));
    let data: Vec<u16> = DATA.encode_utf16().collect();
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: the texts end with a zero, the size is the data's, and the key
    // is closed after its last use.
    unsafe {
        let (class, security, existed) = (std::ptr::null(), std::ptr::null(), std::ptr::null_mut());
        let access = KEY_SET_VALUE | KEY_WOW64_64KEY;
        let options = REG_OPTION_NON_VOLATILE;
        let root = HKEY_LOCAL_MACHINE;
        check_code(RegCreateKeyExW(root, path.as_ptr(), 0, class, options, access, security, &mut key, existed))?;
        let result = if enabled {
            let size = size_of_val(&data[..]) as u32;
            RegSetValueExW(key, name.as_ptr(), 0, REG_MULTI_SZ, data.as_ptr().cast(), size)
        } else {
            match RegDeleteValueW(key, name.as_ptr()) {
                ERROR_FILE_NOT_FOUND => 0,
                result => result,
            }
        };
        RegCloseKey(key);
        check_code(result)
    }
}
