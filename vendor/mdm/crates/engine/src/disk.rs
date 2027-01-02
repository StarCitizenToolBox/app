//! Disk preflight: will a download fit where it is going? (notes/PLAN.md "Disk preflight";
//! lessons from AB Download Manager, Motrix, JDownloader, aria2.)

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Room kept free beyond the file itself (the OS, our list file, other programs).
pub const MARGIN: u64 = 128 << 20;
/// The longest the volume probe may run before the check is skipped (a stale network drive
/// can hang it), counted from when it starts running: see [`probe`].
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// FAT32's largest file: 4 GiB − 1.
pub const FAT32_MAX: u64 = (4 << 30) - 1;

/// Free space and file system of the volume holding `path`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// The bytes a new file may take, as each system counts them for the user: on Windows the
    /// space this user may use, disk quotas included (GetDiskFreeSpaceExW); on Linux and other
    /// Unix systems the blocks left to programs that aren't root (statvfs's `f_bavail`); on
    /// macOS a local volume's capacity "for important usage", which includes the purgeable space
    /// (caches, local snapshots) the system frees as soon as a program writes. Finder shows the
    /// same number; statvfs leaves the purgeable space out, and would refuse a download that
    /// fits. A network volume on macOS has no purgeable space and answers that capacity with 0:
    /// its statvfs count is used (#623, `free_on_apple`).
    pub free: u64,
    /// As the system names it (`NTFS`, `FAT32`, `exFAT`; `ext4`, `vfat`; `apfs`, `msdos`), or
    /// empty when it can't tell: the space is still checked.
    pub file_system: String,
}

/// Extend a download through its already authorized handle, retaining sparse-file behavior.
pub fn resize_download_file(file: &std::fs::File, length: u64) -> std::io::Result<()> {
    if length >= crate::sparse::MIN_SIZE {
        crate::sparse::set(file, true);
    }
    file.set_len(length)
}

/// `file`'s bytes and length, on the disk when this returns: what every file MDM keeps goes
/// through before anything says it is there (progress, a rename, the original's delete).
///
/// On macOS a full flush (F_FULLFSYNC, what `sync_all` and `sync_data` ask for there) also empties
/// the drive's own cache, and a file system may not know it: an SMB share answers ENOTSUP (#3252).
/// There, and only when the answer is that the full flush isn't supported (ENOTSUP, or ENOTTY for
/// the same), the plain `fsync` is what the share has. Any other error (a full disk, a failing
/// one) is the flush's own.
#[allow(clippy::disallowed_methods)] // the one place they are called (clippy.toml)
pub fn flush(file: &File) -> io::Result<()> {
    settle(file, file.sync_all())
}

/// [`flush`] for bytes written inside a file whose dates don't matter (cheaper on Linux).
#[allow(clippy::disallowed_methods)]
pub fn flush_data(file: &File) -> io::Result<()> {
    settle(file, file.sync_data())
}

/// What a flush comes to, `full` being the system's own answer.
fn settle(file: &File, full: io::Result<()>) -> io::Result<()> {
    #[cfg(test)]
    let full = refused::answer().map_or(full, Err);
    // Asks for the plain one on Apple's systems only.
    craft_atomic::or_plain_fsync(full, || plain(file))
}

#[cfg(unix)]
fn plain(file: &File) -> io::Result<()> {
    Ok(rustix::fs::fsync(file)?)
}

/// Never asked for: no other system has two flushes.
#[cfg(not(unix))]
fn plain(_file: &File) -> io::Result<()> {
    Ok(())
}

/// What the next flushes on this thread are answered with, as the system would (a test's share
/// or broken disk).
#[cfg(test)]
pub(crate) mod refused {
    use std::cell::Cell;

    thread_local!(static ERROR: Cell<Option<i32>> = const { Cell::new(None) });

    /// `run` with every flush on this thread answered by the system's error `code`.
    pub(crate) fn with<T>(code: i32, run: impl FnOnce() -> T) -> T {
        ERROR.set(Some(code));
        let out = run();
        ERROR.set(None);
        out
    }

    pub(super) fn answer() -> Option<std::io::Error> {
        ERROR.get().map(std::io::Error::from_raw_os_error)
    }
}

/// The volume `path` is on, or will be once created: a missing folder is looked up through the
/// nearest folder above it that exists. Only that volume is asked (a network drive too). None
/// when no folder of the path exists (a removed drive) or the system can't tell: the check is
/// then skipped.
pub fn volume_of(path: &Path) -> Option<Volume> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    let path = std::path::absolute(path).ok()?;
    let dir = path.ancestors().find(|p| p.is_dir())?;
    // Android can hide a picked USB folder from ordinary path lookups (#3243). Above
    // the grant, the first visible folder may be on the phone itself.
    if dir != path.as_path() && crate::docs::covered(&path) && !crate::docs::covered(dir) {
        return None;
    }
    imp::volume_of(dir)
}

/// [`volume_of`] off the async threads, skipped (None) if it runs for [`PROBE_TIMEOUT`].
///
/// The time counts from when the probe starts, not from when it is asked for: on a starved CPU
/// the blocking thread itself can take seconds to start (#224: 1 in 90 starved runs refused
/// nothing, the check skipped though the probe takes under a millisecond). Waiting for a
/// thread is not a hung drive.
pub async fn probe(path: PathBuf) -> Option<Volume> {
    bounded(move || volume_of(&path), PROBE_TIMEOUT)
        .await
        .flatten()
}

/// The space promised to the files being written with a known size (#3228). A new download's
/// part file takes its full size at once, but sparse: the drive's free space shrinks only as its
/// data arrives. Downloads that started together (a playlist's videos, a queue's files) each saw
/// the whole free space, and together needed more than there was. Each such file is listed here
/// for as long as it is written ([`Promise`]), and a new file's check counts what the others on
/// its volume still need as taken ([`promise`]).
static PROMISED: Mutex<Vec<Promised>> = Mutex::new(Vec::new());
static NEXT_PROMISE: AtomicU64 = AtomicU64::new(1);

struct Promised {
    id: u64,
    /// Its volume, as [`imp::volume_key`] tells it.
    volume: u64,
    size: u64,
    /// The part file, once it is made: what it already takes on the disk is no longer owed.
    part: Option<PathBuf>,
}

/// A file's share of the free space, while it is written: dropped (the download done, stopped or
/// failed), the space goes back.
#[derive(Debug)]
pub struct Promise {
    id: u64,
}

impl Promise {
    /// The part file the promised bytes go to: from now on only what it doesn't take on the disk
    /// yet is counted.
    pub fn part(&self, path: &Path) {
        let mut list = PROMISED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = list.iter_mut().find(|p| p.id == self.id) {
            p.part = Some(path.to_owned());
        }
    }
}

impl Drop for Promise {
    fn drop(&mut self) {
        PROMISED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|p| p.id != self.id);
    }
}

/// [`check`] for a new file of `size` bytes in `folder` (a folder that exists), with what the
/// files already being written on its volume still need counted as taken; Ok: its [`Promise`],
/// to keep for as long as it is written. None: the volume couldn't be told, nothing is checked.
/// It reads the disk: on a blocking thread ([`promise`]).
pub fn check_and_promise(
    folder: &Path,
    volume: &Volume,
    size: u64,
) -> Option<Result<Promise, Refusal>> {
    Some(promise_on(imp::volume_key(folder)?, volume, size))
}

/// [`check_and_promise`] on the volume `key` names.
fn promise_on(key: u64, volume: &Volume, size: u64) -> Result<Promise, Refusal> {
    // What the files listed on the volume still need, their part files asked outside the lock
    // (a disk call).
    let seen: Vec<(u64, Option<PathBuf>, u64)> = PROMISED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|p| p.volume == key)
        .map(|p| (p.id, p.part.clone(), p.size))
        .collect();
    let seen: Vec<(u64, u64)> = seen
        .into_iter()
        .map(|(id, part, size)| {
            (
                id,
                still_owed(size, part.as_deref().and_then(imp::allocated)),
            )
        })
        .collect();
    #[cfg(test)]
    while_checking();
    // Decided and listed in one step. A file is listed only once its own check passed: a refused
    // one is never counted by another check (CI 2026-12-19: a petabyte refused, listed while its
    // check ran, refused a small download beside it). Of two files checked at the same time, the
    // second counts the first: one listed since the look above is counted in full.
    let mut list = PROMISED.lock().unwrap_or_else(|e| e.into_inner());
    let owed = list
        .iter()
        .filter(|p| p.volume == key)
        .map(|p| {
            seen.iter()
                .find(|(id, _)| *id == p.id)
                .map_or(p.size, |&(_, owed)| owed)
        })
        .fold(0u64, u64::saturating_add);
    check_beside(volume, size, owed)?;
    let id = NEXT_PROMISE.fetch_add(1, Ordering::Relaxed);
    list.push(Promised {
        id,
        volume: key,
        size,
        part: None,
    });
    Ok(Promise { id })
}

#[cfg(test)]
thread_local! {
    /// Run once by the next [`promise_on`] on this thread while its own check runs: a test's
    /// other check made "at the same time", with no sleep hoping for the overlap.
    static WHILE_CHECKING: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn while_checking() {
    if let Some(other) = WHILE_CHECKING.take() {
        other();
    }
}

/// What a file of `size` bytes still needs of its drive when `allocated` bytes of it are there
/// already (None: its part file isn't made, or its size on the disk can't be told: all of it).
fn still_owed(size: u64, allocated: Option<u64>) -> u64 {
    allocated.map_or(size, |a| size.saturating_sub(a))
}

/// [`check_and_promise`] off the async threads, for `folder` (created already), skipped (None)
/// if the volume probe runs for [`PROBE_TIMEOUT`], as [`probe`] is.
pub async fn promise(folder: PathBuf, size: u64) -> Result<Option<Promise>, Refusal> {
    bounded(
        move || {
            let volume = volume_of(&folder)?;
            check_and_promise(&folder, &volume, size)
        },
        PROBE_TIMEOUT,
    )
    .await
    .flatten()
    .transpose()
}

/// `f` on a blocking thread, given up (None) once it has run for `limit`.
async fn bounded<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
    limit: Duration,
) -> Option<T> {
    let started = Arc::new(OnceLock::new());
    let mut task = tokio::task::spawn_blocking({
        let started = started.clone();
        move || {
            let _ = started.set(Instant::now());
            f()
        }
    });
    loop {
        let left = started
            .get()
            .map_or(limit, |t: &Instant| limit.saturating_sub(t.elapsed()));
        match tokio::time::timeout(left, &mut task).await {
            Ok(done) => return done.ok(),
            Err(_) if started.get().is_some_and(|t| t.elapsed() >= limit) => return None,
            // Not started yet, or only just: wait on.
            Err(_) => {}
        }
    }
}

#[cfg(windows)]
#[allow(unsafe_code)] // Two calls; the engine's other unsafe code is in `crate::sparse`.
mod imp {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, GetCompressedFileSizeW, GetDiskFreeSpaceExW,
        GetVolumeInformationByHandleW, INVALID_FILE_SIZE,
    };

    pub fn volume_of(dir: &Path) -> Option<super::Volume> {
        // A folder of the volume; a share's root (`\\server\share\`) needs its backslash.
        let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
        if !matches!(wide.last(), Some(&c) if c == u16::from(b'\\') || c == u16::from(b'/')) {
            wide.push(u16::from(b'\\'));
        }
        wide.push(0);
        let mut free = 0u64;
        // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call; `free` is a
        // valid u64 (the space this user may use, quotas included); the two other outputs are
        // optional and left null.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return None;
        }
        Some(super::Volume {
            free,
            file_system: file_system(dir).unwrap_or_default(),
        })
    }

    /// The volume the folder really is on (through junctions and mounted folders): its serial
    /// number.
    pub fn volume_key(dir: &Path) -> Option<u64> {
        let dir = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)
            .ok()?;
        let mut serial = 0u32;
        // SAFETY: `dir` owns the handle and outlives the call; `serial` is a valid u32; every
        // other output is optional and left null (with size 0).
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                dir.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                &mut serial,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            )
        };
        (ok != 0).then_some(u64::from(serial))
    }

    /// The bytes a file takes on its drive: a sparse file's written parts only (a file that
    /// isn't sparse has its whole length allocated as it is set).
    pub fn allocated(file: &Path) -> Option<u64> {
        let mut wide: Vec<u16> = file.as_os_str().encode_wide().collect();
        wide.push(0);
        let mut high = 0u32;
        // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call; `high` is a
        // valid u32 for the size's upper half.
        let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
        // INVALID_FILE_SIZE is also a size's valid lower half: only an error with it is one.
        if low == INVALID_FILE_SIZE && std::io::Error::last_os_error().raw_os_error() != Some(0) {
            return None;
        }
        Some((u64::from(high) << 32) | u64::from(low))
    }

    /// The file system of the volume the folder really is on (through junctions and mounted
    /// folders), from a handle to the folder that asks for no access.
    fn file_system(dir: &Path) -> Option<String> {
        let dir = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)
            .ok()?;
        // MAX_PATH + 1, the size the documentation asks for.
        let mut name = [0u16; 261];
        // SAFETY: `dir` owns the handle and outlives the call; `name` is a writable buffer of
        // the length passed; every other output is optional and left null (with size 0).
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                dir.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                name.as_mut_ptr(),
                name.len() as u32,
            )
        };
        if ok == 0 {
            return None;
        }
        let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        Some(String::from_utf16_lossy(&name[..len]))
    }
}

#[cfg(unix)]
mod imp {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    /// The device the folder is on.
    pub fn volume_key(dir: &Path) -> Option<u64> {
        std::fs::metadata(dir).ok().map(|m| m.dev())
    }

    /// The bytes a file takes on its drive (its blocks, of 512 bytes each): a sparse file's
    /// written parts only.
    pub fn allocated(file: &Path) -> Option<u64> {
        std::fs::metadata(file)
            .ok()
            .map(|m| m.blocks().saturating_mul(512))
    }

    pub fn volume_of(dir: &Path) -> Option<super::Volume> {
        let st = rustix::fs::statvfs(dir).ok()?;
        let block = if st.f_frsize > 0 {
            st.f_frsize
        } else {
            st.f_bsize
        };
        // The blocks a program may use (without the reserve kept for root).
        let free = st.f_bavail.saturating_mul(block);
        #[cfg(target_vendor = "apple")]
        let free = super::free_on_apple(free, apple::important_capacity(dir), apple::is_local(dir));
        Some(super::Volume {
            free,
            file_system: file_system(dir),
        })
    }

    /// The capacity Apple's systems give "for important usage" (a download the user asked for
    /// is one): the free space plus the purgeable space the system frees on demand, as Finder
    /// shows it. Asked of the folder's volume only. `target_vendor` rather than `target_os =
    /// "macos"`, as for the file system's name below: the key is on iOS (11+) too. It needs macOS
    /// 10.13; the macOS build asks for 11.0 (build-macos.sh).
    #[cfg(target_vendor = "apple")]
    #[allow(unsafe_code)] // One call and its key; the engine's other unsafe code is in `crate::sparse`.
    mod apple {
        use std::path::Path;

        use core_foundation::base::{CFType, TCFType};
        use core_foundation::number::CFNumber;
        use core_foundation::url::CFURL;
        use core_foundation_sys::base::{Boolean, CFTypeRef};
        use core_foundation_sys::error::CFErrorRef;
        use core_foundation_sys::string::CFStringRef;
        use core_foundation_sys::url::CFURLRef;

        // Both are commented out in core-foundation-sys 0.8.
        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            static kCFURLVolumeAvailableCapacityForImportantUsageKey: CFStringRef;
            fn CFURLCopyResourcePropertyForKey(
                url: CFURLRef,
                key: CFStringRef,
                value: *mut CFTypeRef,
                error: *mut CFErrorRef,
            ) -> Boolean;
        }

        /// None when the system can't tell (the key unknown to the volume, a failed call): the
        /// statvfs count is used then.
        pub fn important_capacity(dir: &Path) -> Option<u64> {
            let url = CFURL::from_path(dir, true)?;
            let mut value: CFTypeRef = std::ptr::null();
            // SAFETY: `url` is a live CFURL that outlives the call; the key is a constant
            // CFString CoreFoundation exports (macOS 10.13+, iOS 11+); `value` is a writable
            // pointer the call fills with a +1 reference or leaves null; the error output is
            // optional and left null.
            let ok = unsafe {
                CFURLCopyResourcePropertyForKey(
                    url.as_concrete_TypeRef(),
                    kCFURLVolumeAvailableCapacityForImportantUsageKey,
                    &mut value,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || value.is_null() {
                return None;
            }
            // SAFETY: a non-null `value` from a Copy function is ours to release: the CFType
            // takes that reference and releases it when dropped.
            let value = unsafe { CFType::wrap_under_create_rule(value) };
            // A CFNumber (a 64-bit integer); anything else, or a negative count, is no answer.
            let bytes = value.downcast::<CFNumber>()?.to_i64()?;
            u64::try_from(bytes).ok()
        }

        /// Whether the folder's volume is on this computer (`MNT_LOCAL` in statfs's flags), not a
        /// network share (SMB, AFP, NFS, WebDAV). False when the system can't tell.
        pub fn is_local(dir: &Path) -> bool {
            /// `<sys/mount.h>`: "filesystem is stored locally".
            const MNT_LOCAL: u32 = 0x0000_1000;
            rustix::fs::statfs(dir).is_ok_and(|st| st.f_flags & MNT_LOCAL != 0)
        }
    }

    /// Linux tells a file system by a number; the FAT check needs `vfat`'s, the others are
    /// named for messages.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn file_system(dir: &Path) -> String {
        let Ok(st) = rustix::fs::statfs(dir) else {
            return String::new();
        };
        let name = match i128::from(st.f_type) {
            0x4d44 => "vfat",
            0x2011_bab0 => "exfat",
            0xef53 => "ext4",
            0x9123_683e => "btrfs",
            0x5846_5342 => "xfs",
            0x2fc1_2fc1 => "zfs",
            0xf2f5_2010 => "f2fs",
            0x0102_1994 => "tmpfs",
            0x794c_7630 => "overlay",
            0x6969 => "nfs",
            0xff53_4d42 => "cifs",
            0xfe53_4d42 => "smb2",
            0x5346_544e => "ntfs",
            0x7366_746e => "ntfs3",
            0x6573_5546 => "fuse",
            _ => "",
        };
        name.to_owned()
    }

    /// macOS names it (`apfs`, `hfs`, `msdos`, `exfat`, `smbfs`).
    #[cfg(target_vendor = "apple")]
    fn file_system(dir: &Path) -> String {
        let Ok(st) = rustix::fs::statfs(dir) else {
            return String::new();
        };
        let bytes: Vec<u8> = st
            .f_fstypename
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Other Unix systems: the space only.
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    fn file_system(_: &Path) -> String {
        String::new()
    }
}

/// The free space a new file may take on Apple's systems, from statvfs's count (`statvfs`), the
/// volume's capacity "for important usage" (`important`, None when it can't tell) and whether the
/// volume is on this computer (`local`).
///
/// The important-usage capacity adds the purgeable space the system frees on demand, a local
/// volume's notion (APFS caches and snapshots). A network volume (SMB, AFP, NFS) answers it with
/// 0, and taking that 0 refused every download to it (#623): there, and whenever it answers 0,
/// statvfs's count is the free space. Portable, so its tests run on every system.
#[cfg(any(target_vendor = "apple", test))]
fn free_on_apple(statvfs: u64, important: Option<u64>, local: bool) -> u64 {
    match important {
        Some(bytes) if local && bytes > 0 => bytes,
        _ => statvfs,
    }
}

/// Neither Windows nor Unix: no probe, the check is skipped.
#[cfg(not(any(windows, unix)))]
mod imp {
    pub fn volume_of(_: &std::path::Path) -> Option<super::Volume> {
        None
    }

    pub fn volume_key(_: &std::path::Path) -> Option<u64> {
        None
    }

    pub fn allocated(_: &std::path::Path) -> Option<u64> {
        None
    }
}

/// Why a file of `size` bytes can't go on `volume`, if it can't.
pub fn check(volume: &Volume, size: u64) -> Result<(), Refusal> {
    check_beside(volume, size, 0)
}

/// [`check`], where the files already being written on the volume still need `owed` bytes of
/// its free space ([`check_and_promise`]). A refusal's "needed" counts them too.
fn check_beside(volume: &Volume, size: u64, owed: u64) -> Result<(), Refusal> {
    let fs = volume.file_system.to_ascii_uppercase();
    // Windows names it FAT32 (or FAT), Linux vfat, macOS msdos.
    if size > FAT32_MAX && matches!(fs.as_str(), "FAT32" | "FAT" | "VFAT" | "MSDOS") {
        return Err(Refusal::TooBigForFileSystem {
            size,
            file_system: volume.file_system.clone(),
        });
    }
    let needed = size.saturating_add(MARGIN).saturating_add(owed);
    if needed > volume.free {
        return Err(Refusal::NoSpace {
            // What the check compares, and the space the volume really has: a disk with 100 MB
            // free must not be reported as having none just because the margin didn't fit.
            needed,
            free: volume.free,
        });
    }
    Ok(())
}

/// A size for messages: `512 bytes`, `1.5 MB`, `4.00 GB` (binary units, as IDM shows them).
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["KB", "MB", "GB", "TB", "PB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    let decimals = if v < 10.0 {
        2
    } else if v < 100.0 {
        1
    } else {
        0
    };
    format!("{v:.decimals$} {}", UNITS[unit])
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    NoSpace { needed: u64, free: u64 },
    TooBigForFileSystem { size: u64, file_system: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vol(free: u64, fs: &str) -> Volume {
        Volume {
            free,
            file_system: fs.into(),
        }
    }

    #[test]
    fn needs_the_file_plus_a_margin() {
        assert!(check(&vol(10 << 30, "NTFS"), 1 << 30).is_ok());
        assert!(matches!(
            check(&vol((1 << 30) + MARGIN - 1, "NTFS"), 1 << 30),
            Err(Refusal::NoSpace { .. })
        ));
    }

    #[test]
    fn a_refusal_reports_the_need_and_the_real_free_space() {
        let free = 100 << 20;
        let size = 50 << 20;
        let refusal = check(&vol(free, "NTFS"), size).unwrap_err();
        assert_eq!(
            refusal,
            Refusal::NoSpace {
                needed: size + MARGIN,
                free,
            },
            "the file plus the margin, against what the volume has"
        );
    }

    /// A key no real volume has: the promises these tests make are counted by no other test's
    /// download (the list is the process's).
    const TEST_VOLUME: u64 = u64::MAX - 3228;
    const MIB: u64 = 1 << 20;

    /// #3228: files started together on one volume (a playlist's videos) each count what the
    /// others still need; each used to see the whole free space, and together they didn't fit.
    #[test]
    fn a_file_counts_the_space_promised_to_the_others_on_its_volume() {
        let v = vol(MARGIN + 100 * MIB, "ext4");
        let first = promise_on(TEST_VOLUME, &v, 60 * MIB).expect("alone, it fits");
        assert_eq!(
            promise_on(TEST_VOLUME, &v, 60 * MIB).unwrap_err(),
            Refusal::NoSpace {
                needed: 60 * MIB + MARGIN + 60 * MIB,
                free: v.free,
            },
            "the second counts the first's 60 MiB as taken"
        );
        // Another volume's promises aren't counted.
        let elsewhere = promise_on(TEST_VOLUME - 1, &v, 60 * MIB).expect("another volume");
        // The first done (or stopped): its space is free again.
        drop(first);
        let second = promise_on(TEST_VOLUME, &v, 60 * MIB).expect("the first gone");
        drop((second, elsewhere));
    }

    /// `first` is checked, and while its check runs, `second` is (on its volume, `key`): what
    /// each check answered.
    fn checked_together(
        key: u64,
        v: &Volume,
        first: u64,
        second: u64,
    ) -> (Result<Promise, Refusal>, Result<Promise, Refusal>) {
        let other = std::rc::Rc::new(std::cell::RefCell::new(None));
        WHILE_CHECKING.set(Some(Box::new({
            let (other, v) = (other.clone(), v.clone());
            move || *other.borrow_mut() = Some(promise_on(key, &v, second))
        })));
        let first = promise_on(key, v, first);
        let second = other.borrow_mut().take().expect("the second was checked");
        (first, second)
    }

    /// Found by CI (2026-12-19): a file too big for the drive was refused, but while its own
    /// check ran it was listed as promised, and a small download checked at that moment on the
    /// same drive counted its petabyte as taken: refused "not enough space". A refused file
    /// takes nothing from the others.
    #[test]
    fn a_refused_file_is_never_counted_by_another_check() {
        let v = vol(MARGIN + 100 * MIB, "NTFS");
        let (huge, small) = checked_together(TEST_VOLUME - 3, &v, 1 << 50, MIB);
        assert!(
            matches!(huge, Err(Refusal::NoSpace { .. })),
            "1 PiB doesn't fit: {huge:?}"
        );
        let small = small.unwrap_or_else(|e| panic!("1 MiB fits beside nothing: {e:?}"));
        // And once its check is over, the refused file is no one's either.
        let after = promise_on(TEST_VOLUME - 3, &v, 98 * MIB);
        assert!(after.is_ok(), "only the 1 MiB is owed: {after:?}");
        drop((small, after));
    }

    /// Two files that each fit but not together, checked at the same moment: one of them is
    /// refused, whichever check ends first.
    #[test]
    fn of_two_files_checked_at_once_the_second_counts_the_first() {
        let v = vol(MARGIN + 100 * MIB, "NTFS");
        let (first, second) = checked_together(TEST_VOLUME - 4, &v, 60 * MIB, 60 * MIB);
        assert!(
            first.is_ok() != second.is_ok(),
            "60 + 60 MiB on 100 free: exactly one fits ({first:?}, {second:?})"
        );
        let refused = first.as_ref().err().or(second.as_ref().err()).unwrap();
        assert_eq!(
            refused,
            &Refusal::NoSpace {
                needed: 60 * MIB + MARGIN + 60 * MIB,
                free: v.free,
            },
            "the refused one counts the other's 60 MiB"
        );
    }

    /// What a file's data already takes on the disk is out of the free space already: only the
    /// rest of it is owed.
    #[test]
    fn a_promise_owes_only_what_its_part_file_doesnt_take_yet() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("written.part");
        std::fs::write(&part, vec![7u8; (8 * MIB) as usize]).unwrap();
        let v = vol(MARGIN + 10 * MIB, "ext4");
        let first = promise_on(TEST_VOLUME - 2, &v, 8 * MIB).unwrap();
        assert!(
            promise_on(TEST_VOLUME - 2, &v, 8 * MIB).is_err(),
            "8 + 8 MiB owed, 10 free"
        );
        // Its 8 MiB are on the disk now: nothing more is owed for it.
        first.part(&part);
        let second = promise_on(TEST_VOLUME - 2, &v, 8 * MIB).expect("the first's data is there");
        drop((first, second));
    }

    /// A sparse part file (as a download's is, set to its full size at once) takes only what was
    /// written to it.
    #[test]
    fn a_sparse_part_files_size_on_the_disk_is_what_was_written() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.part");
        let mut file = std::fs::File::create(&path).unwrap();
        let sparse = crate::sparse::set(&file, true);
        file.set_len(64 * MIB).unwrap();
        file.write_all(&vec![1u8; MIB as usize]).unwrap();
        flush(&file).unwrap();
        let on_disk = imp::allocated(&path).expect("its size on the disk");
        if sparse || cfg!(unix) {
            assert!(
                (MIB..8 * MIB).contains(&on_disk),
                "1 MiB written of 64: {on_disk} bytes on the disk"
            );
        }
        assert_eq!(still_owed(64 * MIB, Some(on_disk)), 64 * MIB - on_disk);
        assert_eq!(still_owed(64 * MIB, None), 64 * MIB, "no part file yet");
    }

    #[test]
    fn fat32_refuses_4_gib_files() {
        for fs in ["FAT32", "vfat", "msdos"] {
            assert!(check(&vol(64 << 30, fs), FAT32_MAX).is_ok());
            assert!(
                matches!(
                    check(&vol(64 << 30, fs), 4 << 30),
                    Err(Refusal::TooBigForFileSystem { .. })
                ),
                "{fs}"
            );
        }
        assert!(check(&vol(64 << 30, "exFAT"), 8 << 30).is_ok());
        // Unknown: the space is still checked.
        assert!(check(&vol(64 << 30, ""), 8 << 30).is_ok());
        assert!(check(&vol(1 << 30, ""), 8 << 30).is_err());
    }

    #[test]
    fn a_network_volume_on_apple_counts_statvfs() {
        const TB: u64 = 1 << 40;
        // #623: a share with terabytes free answers 0 for important usage. The probe took that
        // 0, and a 3.28 KB download was refused with "0 bytes free".
        let free = free_on_apple(4 * TB, Some(0), false);
        assert_eq!(free, 4 * TB);
        assert!(check(&vol(free, "smbfs"), 3360).is_ok());
        assert!(matches!(
            check(&vol(0, "smbfs"), 3360),
            Err(Refusal::NoSpace { free: 0, .. })
        ));
        // A share's answer isn't taken even when it isn't 0 (it has no purgeable space).
        for fs_answer in [Some(1), Some(TB), None] {
            assert_eq!(
                free_on_apple(4 * TB, fs_answer, false),
                4 * TB,
                "{fs_answer:?}"
            );
        }
        // A local volume: the important-usage capacity, purgeable space included (#224), unless
        // it says 0 or nothing.
        assert_eq!(free_on_apple(10 << 30, Some(12 << 30), true), 12 << 30);
        assert_eq!(free_on_apple(10 << 30, Some(0), true), 10 << 30);
        assert_eq!(free_on_apple(10 << 30, None, true), 10 << 30);
    }

    #[test]
    fn sizes_read_like_idms() {
        assert_eq!(human(512), "512 bytes");
        assert_eq!(human(1536), "1.50 KB");
        assert_eq!(human(4 << 30), "4.00 GB");
        assert_eq!(human(150 << 20), "150 MB");
    }

    /// The volume as `sysinfo` lists it (the probe before #224, which listed every volume).
    fn listed(path: &Path) -> Option<(u64, String)> {
        let path = std::fs::canonicalize(path).ok()?;
        let p = path.to_string_lossy().to_ascii_lowercase();
        let p = p.strip_prefix(r"\\?\").unwrap_or(&p).to_owned();
        let disks = sysinfo::Disks::new_with_refreshed_list().ok()?;
        disks
            .iter()
            .filter(|d| p.starts_with(&d.mount_point().to_string_lossy().to_ascii_lowercase()))
            .max_by_key(|d| d.mount_point().as_os_str().len())
            .map(|d| {
                (
                    d.available_space(),
                    d.file_system().to_string_lossy().into_owned(),
                )
            })
    }

    #[test]
    fn finds_the_volume_of_a_real_path() {
        let dir = tempfile::tempdir().unwrap();
        let v = volume_of(dir.path()).expect("the temp folder's volume");
        assert!(v.free > 0, "{v:?}");
        // The volume sysinfo lists, give or take what other programs wrote meanwhile. On macOS
        // sysinfo counts the important-usage capacity too (purgeable space included), so the
        // two agree there as well: statvfs alone fell short of it by more than 1 GiB on CI.
        if let Some((free, fs)) = listed(dir.path()) {
            assert!(
                v.file_system.eq_ignore_ascii_case(&fs),
                "{v:?} against {fs}"
            );
            assert!(v.free.abs_diff(free) < 1 << 30, "{v:?} against {free}");
        }
    }

    #[test]
    fn a_picked_folder_never_borrows_space_from_outside_its_grant() {
        use crate::docs;

        // #3243: the phone can see a parent of the USB drive by path, but the picked
        // folder and everything beneath it are accessible only through the provider.
        docs::test::install();
        let phone = tempfile::tempdir().unwrap();
        let picked = phone.path().join(format!("{}usb", docs::test::ROOT));
        assert!(volume_of(phone.path()).is_some());
        assert!(docs::covered(&picked));
        assert_eq!(volume_of(&picked), None);
        assert_eq!(volume_of(&picked.join("new").join("file.bin")), None);

        // A folder the OS can see inside the grant can still answer for a new subfolder.
        std::fs::create_dir(&picked).unwrap();
        assert!(volume_of(&picked).is_some());
        assert!(volume_of(&picked.join("new")).is_some());
    }

    #[test]
    fn a_missing_folder_is_on_the_volume_of_the_folder_above() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("not").join("yet");
        let v = volume_of(&missing).expect("found through its parent");
        let above = volume_of(dir.path()).unwrap();
        assert_eq!(v.file_system, above.file_system);
        assert!(v.free.abs_diff(above.free) < 1 << 30);
        // A file's path is looked up through its folder.
        let file = dir.path().join("f.bin");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(volume_of(&file).unwrap().file_system, above.file_system);
        // A relative path, and the empty one, are in the current folder.
        assert!(volume_of(Path::new("")).is_some());
        assert!(volume_of(Path::new("some/missing/folder")).is_some());
    }

    /// A runtime with one blocking thread, so a test can keep it busy.
    fn one_blocking_thread() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap()
    }

    #[test]
    fn a_probe_that_hangs_is_given_up() {
        // Given up before it ends: waited for, it would answer `Some(())`.
        let v = one_blocking_thread().block_on(bounded(
            || std::thread::sleep(Duration::from_secs(1)),
            Duration::from_millis(200),
        ));
        assert_eq!(v, None);
    }

    #[test]
    fn a_probe_that_starts_late_still_answers() {
        // #224: on a starved CPU the probe's thread started after the time the probe is given.
        // Here the only blocking thread is busy for 3 times that first.
        one_blocking_thread().block_on(async {
            let busy =
                tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(600)));
            let t = Instant::now();
            let v = bounded(|| 7, Duration::from_millis(200)).await;
            assert_eq!(v, Some(7));
            assert!(
                t.elapsed() >= Duration::from_millis(500),
                "{:?}",
                t.elapsed()
            );
            busy.await.unwrap();
        });
    }

    #[test]
    fn the_probe_answers_off_the_async_threads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing");
        let v = one_blocking_thread().block_on(probe(path.clone()));
        assert_eq!(
            v.map(|v| v.file_system),
            volume_of(&path).map(|v| v.file_system)
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_drive_that_isnt_there_has_no_volume() {
        let free = (b'D'..=b'Z')
            .rev()
            .map(|l| format!("{}:\\", l as char))
            .find(|root| !Path::new(root).exists())
            .expect("a drive letter not in use");
        assert_eq!(volume_of(&Path::new(&free).join("Downloads")), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_share_is_probed_like_a_drive() {
        // `\\?\C:\…`, and C: as the administrative share `\\localhost\C$\…` when it is there.
        let dir = tempfile::tempdir().unwrap();
        let local = volume_of(dir.path()).unwrap();
        let verbatim = volume_of(&std::fs::canonicalize(dir.path()).unwrap()).unwrap();
        assert_eq!(verbatim.file_system, local.file_system);
        let path = dir.path().to_string_lossy().into_owned();
        if let Some(rest) = path.strip_prefix("C:\\") {
            let share = std::path::PathBuf::from(format!(r"\\localhost\C$\{rest}"));
            if share.is_dir() {
                let v = volume_of(&share).expect("the share's volume");
                assert!(
                    v.free.abs_diff(local.free) < 1 << 30,
                    "{v:?} against {local:?}"
                );
                assert!(!v.file_system.is_empty(), "{v:?}");
            }
        }
    }
}
