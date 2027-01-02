//! The passphrase at rest: on Windows only this user can read it, elsewhere the
//! file is theirs alone.

#[cfg(windows)]
mod system {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    fn run(data: &[u8], protect: bool) -> Option<Vec<u8>> {
        let given = CRYPT_INTEGER_BLOB { cbData: u32::try_from(data.len()).ok()?, pbData: data.as_ptr().cast_mut() };
        let mut made = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        let (none, flags) = (std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN);
        // SAFETY: `given` lives until the call returns and is only read; `made`
        // is the system's, copied and given back.
        unsafe {
            let done = if protect {
                CryptProtectData(&given, none, none.cast(), none.cast(), none.cast(), flags, &mut made)
            } else {
                CryptUnprotectData(
                    &given,
                    std::ptr::null_mut(),
                    none.cast(),
                    none.cast(),
                    none.cast(),
                    flags,
                    &mut made,
                )
            };
            if done == 0 {
                return None;
            }
            let bytes = std::slice::from_raw_parts(made.pbData, made.cbData as usize).to_vec();
            LocalFree(made.pbData.cast());
            Some(bytes)
        }
    }

    pub fn seal(data: &[u8]) -> Option<Vec<u8>> {
        run(data, true)
    }

    pub fn open(data: &[u8]) -> Option<Vec<u8>> {
        run(data, false)
    }
}

#[cfg(not(windows))]
mod system {
    pub fn seal(data: &[u8]) -> Option<Vec<u8>> {
        Some(data.to_vec())
    }

    pub fn open(data: &[u8]) -> Option<Vec<u8>> {
        Some(data.to_vec())
    }
}

pub fn seal(text: &str) -> Option<String> {
    Some(system::seal(text.as_bytes())?.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub fn open(sealed: &str) -> Option<String> {
    let bytes = (0..sealed.len()).step_by(2).map(|i| u8::from_str_radix(sealed.get(i..i + 2)?, 16).ok());
    String::from_utf8(system::open(&bytes.collect::<Option<Vec<_>>>()?)?).ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn what_is_sealed_opens_again() {
        let sealed = super::seal("pass phrase").unwrap();
        assert!(!sealed.contains("pass"));
        assert_eq!(super::open(&sealed).as_deref(), Some("pass phrase"));
        assert!(super::open("zz").is_none() && super::open("abc").is_none());
    }
}
