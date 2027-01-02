//! What a drive tells about itself.

use std::path::Path;

/// `C` of `C:\..`.
pub fn letter(path: &Path) -> Option<char> {
    let mut start = path.to_str()?.chars();
    let letter = start.next().filter(char::is_ascii_alphabetic)?;
    (start.next() == Some(':')).then(|| letter.to_ascii_uppercase())
}

/// What the drive calls its physical sector, in bytes. The game's installer
/// fails with more than 4096.
#[cfg(windows)]
pub fn sector_size(drive: char) -> Option<u32> {
    use std::mem::offset_of;
    use windows_sys::Win32::System::Ioctl::{STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR, StorageAccessAlignmentProperty};
    let answer = ask(drive, StorageAccessAlignmentProperty)?;
    number(&answer, offset_of!(STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR, BytesPerPhysicalSector))
}

#[cfg(not(windows))]
pub fn sector_size(_drive: char) -> Option<u32> {
    None
}

/// What the maker calls the drive that holds this place. `name`: the device,
/// as the system names it.
#[cfg(windows)]
pub fn model(_name: &str, mount: &Path) -> Option<String> {
    use std::mem::offset_of;
    use windows_sys::Win32::System::Ioctl::{STORAGE_DEVICE_DESCRIPTOR, StorageDeviceProperty};
    let answer = ask(letter(mount)?, StorageDeviceProperty)?;
    // Where the text starts; 0 if there is none.
    let start = number(&answer, offset_of!(STORAGE_DEVICE_DESCRIPTOR, ProductIdOffset))? as usize;
    let text = answer.get(start..).filter(|_| start > 0)?;
    plain(&String::from_utf8_lossy(text.split(|byte| *byte == 0).next()?))
}

#[cfg(target_os = "linux")]
pub fn model(name: &str, _mount: &Path) -> Option<String> {
    let device = std::fs::canonicalize(name).ok()?;
    of_block(&Path::new("/sys/class/block").join(device.file_name()?), 0)
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn model(_name: &str, _mount: &Path) -> Option<String> {
    None
}

/// A whole drive has a model, a part of it is in the drive's folder, and an
/// encrypted one names what it lies on.
#[cfg(target_os = "linux")]
fn of_block(block: &Path, depth: u8) -> Option<String> {
    let block = std::fs::canonicalize(block).ok()?;
    let read = |folder: &Path| plain(&std::fs::read_to_string(folder.join("device/model")).ok()?);
    let below = || {
        let first = std::fs::read_dir(block.join("slaves")).ok()?.next()?.ok()?;
        (depth < 4).then(|| of_block(&first.path(), depth + 1))?
    };
    read(&block).or_else(|| read(block.parent()?)).or_else(below)
}

#[cfg(any(windows, target_os = "linux"))]
fn plain(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

#[cfg(windows)]
fn number(answer: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(answer.get(at..at + 4)?.try_into().ok()?))
}

/// The drive's answer to a question about one of its properties.
#[cfg(windows)]
fn ask(drive: char, property: windows_sys::Win32::System::Ioctl::STORAGE_PROPERTY_ID) -> Option<Vec<u8>> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_PROPERTY_QUERY,
    };
    // Without access, which an ordinary user doesn't have, it still answers this.
    let device = std::fs::OpenOptions::new().access_mode(0).open(format!(r"\\.\{drive}:")).ok()?;
    let query =
        STORAGE_PROPERTY_QUERY { PropertyId: property, QueryType: PropertyStandardQuery, AdditionalParameters: [0] };
    let mut answer = vec![0u8; 1024];
    let mut returned = 0;
    // SAFETY: both live through the call, with their own sizes.
    let done = unsafe {
        DeviceIoControl(
            device.as_raw_handle(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast(),
            size_of_val(&query) as u32,
            answer.as_mut_ptr().cast(),
            answer.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    answer.truncate(returned as usize);
    (done != 0).then_some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drives_have_letters() {
        assert_eq!(letter(Path::new(r"d:\StarCitizen\LIVE")), Some('D'));
        assert_eq!(letter(Path::new("/games/LIVE")), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_model_is_that_of_the_whole_drive() {
        let dir = tempfile::tempdir().unwrap();
        let (drive, mapped) = (dir.path().join("nvme0n1"), dir.path().join("dm-0"));
        std::fs::create_dir_all(drive.join("nvme0n1p2")).unwrap();
        std::fs::create_dir_all(drive.join("device")).unwrap();
        std::fs::write(drive.join("device/model"), "Fast One 2TB   \n").unwrap();
        std::fs::create_dir_all(mapped.join("slaves")).unwrap();
        std::os::unix::fs::symlink(drive.join("nvme0n1p2"), mapped.join("slaves/nvme0n1p2")).unwrap();
        for block in [&drive, &drive.join("nvme0n1p2"), &mapped] {
            assert_eq!(of_block(block, 0).as_deref(), Some("Fast One 2TB"));
        }
        assert_eq!(of_block(&dir.path().join("none"), 0), None);
    }
}
