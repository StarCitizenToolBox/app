//! Changes below a folder that may belong to an attacker, who exchanges
//! folders for links between our looking and our writing.
//!
//! Every folder on the way is opened without following links and held without
//! `FILE_SHARE_DELETE`: then neither it nor one above it can be renamed or
//! removed, and only an empty folder can be turned into a link. For those, the
//! path of what was opened is read back from the system before it is used.

use super::{check, system_folder, wide};
use crate::files::temporary_name;
use crate::game::{self, Target};
use crate::hosts::{self, HostEntry};
use crate::{Failure, FileChange};
use sctoolbox_text::encode_all;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, GENERIC_READ, GENERIC_WRITE,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_FLAG_DELETE,
    FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO,
    FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
    FILE_INFO_BY_HANDLE_CLASS, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FileDispositionInfo, FileDispositionInfoEx, FileRenameInfo, FileRenameInfoEx, GetDriveTypeW,
    GetFinalPathNameByHandleW, ReplaceFileW, SetFileInformationByHandle,
};
use windows_sys::Win32::System::WindowsProgramming::{
    DRIVE_FIXED, DRIVE_REMOVABLE, FILE_RENAME_FLAG_POSIX_SEMANTICS, FILE_RENAME_FLAG_REPLACE_IF_EXISTS,
};

/// Not in windows-sys; from `ntifs.h`.
const FILE_RENAME_FLAG_IGNORE_READONLY_ATTRIBUTE: u32 = 0x40;
const MAX_HOSTS: u64 = 4 << 20;

/// A folder that stays where it is while this lives.
pub struct Folder {
    path: PathBuf,
    _held: Vec<File>,
}

impl Folder {
    /// `path` itself may go through links (players move the game to another
    /// drive that way): the folder is where they lead.
    pub fn open(path: &Path) -> Result<Self, Failure> {
        let folder = folder_options().custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path);
        let folder = folder.map_err(|error| Failure::system(path.display().to_string(), &error))?;
        let path = final_path(&folder).map_err(|error| Failure::system(path.display().to_string(), &error))?;
        let refused = |why| Err(Failure::Refused(format!("{}: {why}", path.display())));
        if !folder.metadata().is_ok_and(|metadata| metadata.is_dir()) {
            return refused("not a folder");
        }
        game::check_full(&path)?;
        let drive: PathBuf = path.components().take(2).collect();
        // SAFETY: a text that ends with a zero.
        if ![DRIVE_FIXED, DRIVE_REMOVABLE].contains(&unsafe { GetDriveTypeW(wide(&drive).as_ptr()) }) {
            return refused("not on a drive of this computer");
        }
        Ok(Self { path, _held: vec![folder] })
    }

    /// A channel's folder. Its marks are inside: who can put them into a
    /// folder can change that folder without us.
    pub fn game(path: &Path) -> Result<Self, Failure> {
        let game = Self::open(path)?;
        game::check_folder(&game.path)?;
        for (folders, name) in [(&[][..], "Data.p4k"), (&["Bin64"][..], "StarCitizen.exe")] {
            game.file(folders, name, FILE_READ_ATTRIBUTES).map_err(|_| {
                Failure::Refused(format!("{}: not a folder of the game, {name} is missing", game.path.display()))
            })?;
        }
        Ok(game)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// An ordinary file below, held against changes while it is open.
    pub fn file(&self, folders: &[&str], name: &str, access: u32) -> Result<HeldFile, Failure> {
        let what = || self.path.join(folders.join("\\")).join(name).display().to_string();
        let result = self.descend(folders, false).and_then(|folder| {
            let path = folder.path.join(name);
            let file = OpenOptions::new()
                .access_mode(access)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&path)?;
            ordinary(&file, &path)?;
            Ok(HeldFile { file, path, _folder: folder })
        });
        result.map_err(|error| failure(what(), error))
    }

    /// A new file made from the one of that name, in its place.
    pub fn rewrite(
        &self,
        folders: &[&str],
        name: &str,
        write: impl FnOnce(&mut File, &mut File) -> io::Result<()>,
    ) -> Result<(), Failure> {
        let mut old = self.file(folders, name, FILE_GENERIC_READ)?;
        let path = old.path.display().to_string();
        let result = self.descend(folders, false).and_then(|folder| {
            let new = folder.temporary(|new| write(&mut old.file, new))?;
            // Held as it is, nothing could take its name.
            drop(old);
            folder.put(&new, name)
        });
        result.map_err(|error| failure(path, error))
    }

    pub fn change(&self, change: &FileChange) -> Result<(), Failure> {
        let target = Target::parse(change.path())?;
        let result = match change {
            FileChange::Write { text, .. } => {
                self.descend(target.folders(), true).and_then(|folder| folder.replace(target.file(), &encode_all(text)))
            }
            FileChange::Remove { .. } => match self.descend(target.folders(), false) {
                Ok(folder) => folder.remove(target.file()),
                Err(error) => Err(error),
            }
            .or_else(|error| if error.kind() == ErrorKind::NotFound { Ok(()) } else { Err(error) }),
        };
        result.map_err(|error| failure(target.below(&self.path).display().to_string(), error))
    }

    fn descend(&self, folders: &[&str], create: bool) -> io::Result<Self> {
        let mut path = self.path.clone();
        let mut held = Vec::new();
        for name in folders {
            path.push(name);
            if create
                && let Err(error) = std::fs::create_dir(&path)
                && error.kind() != ErrorKind::AlreadyExists
            {
                return Err(error);
            }
            let flags = FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT;
            let folder = folder_options().custom_flags(flags).open(&path)?;
            if !folder.metadata()?.is_dir() {
                return Err(refused(&path, "not a folder"));
            }
            expect(&folder, &path)?;
            held.push(folder);
        }
        Ok(Self { path, _held: held })
    }

    /// A new file takes the name of the old one. Writing into the old one
    /// would also change it under its other names, wherever those are.
    fn replace(&self, name: &str, content: &[u8]) -> io::Result<()> {
        self.put(&self.temporary(|file| file.write_all(content))?, name)
    }

    fn put(&self, temporary: &File, name: &str) -> io::Result<()> {
        let result = rename(temporary, &self.path.join(name));
        if result.is_err() {
            let _ = delete(temporary);
        }
        result
    }

    fn temporary(&self, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<File> {
        let path = self.path.join(temporary_name()?);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .access_mode(GENERIC_READ | GENERIC_WRITE | DELETE | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ)
            .open(&path)?;
        // From here the folder isn't empty. Was it still the one?
        let result = expect(&file, &path).and_then(|()| write(&mut file)).and_then(|()| file.sync_all());
        match result {
            Ok(()) => Ok(file),
            Err(error) => {
                let _ = delete(&file);
                Err(error)
            }
        }
    }

    fn remove(&self, name: &str) -> io::Result<()> {
        let path = self.path.join(name);
        let file = OpenOptions::new()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)?;
        ordinary(&file, &path)?;
        delete(&file)
    }
}

/// Keeps the folders above it in place, too.
pub struct HeldFile {
    pub file: File,
    pub path: PathBuf,
    _folder: Folder,
}

impl HeldFile {
    pub fn read(&mut self, max: u64) -> io::Result<Vec<u8>> {
        read(&mut self.file, max)
    }
}

/// The hosts file; its folder belongs to the administrators.
pub fn set_hosts(entries: &[HostEntry]) -> io::Result<()> {
    let folder = Folder { path: system_folder()?.join(r"drivers\etc"), _held: Vec::new() };
    let path = folder.path.join("hosts");
    let options = || {
        let mut options = OpenOptions::new();
        options.read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        options
    };
    let old = match options().open(&path) {
        Ok(mut file) => {
            ordinary(&file, &path)?;
            Some(read(&mut file, MAX_HOSTS)?)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let new = hosts::replace(old.as_deref().unwrap_or_default(), entries);
    if old.as_deref().unwrap_or_default() == new {
        return Ok(());
    }
    if old.is_none() {
        return folder.replace("hosts", &new);
    }
    // Unlike renaming, this keeps the old file's access list and attributes.
    let temporary = folder.path.join(temporary_name()?);
    std::fs::write(&temporary, &new)?;
    let (to, from) = (wide(&path), wide(&temporary));
    let (none, nothing) = (std::ptr::null(), std::ptr::null());
    // SAFETY: texts that end with a zero.
    let result = check(unsafe { ReplaceFileW(to.as_ptr(), from.as_ptr(), std::ptr::null(), 0, none, nothing) });
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn folder_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    // Attributes alone don't count for sharing: listing makes the hold real.
    options.access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES).share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    options
}

fn read(file: &mut File, max: u64) -> io::Result<Vec<u8>> {
    let mut content = Vec::new();
    if file.take(max + 1).read_to_end(&mut content)? as u64 > max {
        return Err(io::Error::new(ErrorKind::InvalidData, "the file is too big"));
    }
    Ok(content)
}

/// Our own refusals, told apart from the system's errors by the kind.
fn refused(path: &Path, why: &str) -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, format!("{}: {why}", path.display()))
}

fn failure(what: String, error: io::Error) -> Failure {
    if error.kind() == ErrorKind::InvalidInput && error.raw_os_error().is_none() {
        Failure::Refused(error.to_string())
    } else {
        Failure::system(what, &error)
    }
}

fn ordinary(file: &File, path: &Path) -> io::Result<()> {
    if !file.metadata()?.is_file() {
        return Err(refused(path, "not an ordinary file"));
    }
    expect(file, path)
}

/// The opened thing is no link, and is where it was asked for.
pub fn expect(file: &File, path: &Path) -> io::Result<()> {
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(refused(path, "a link"));
    }
    let lower = |path: &Path| path.to_string_lossy().to_lowercase();
    if lower(&final_path(file)?) != lower(path) {
        return Err(refused(path, "leads elsewhere"));
    }
    Ok(())
}

/// `C:\…`, without links and short names.
fn final_path(file: &File) -> io::Result<PathBuf> {
    let mut buffer = vec![0u16; 32768];
    let size = buffer.len() as u32;
    // SAFETY: the length given is the buffer's.
    let length = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle(), buffer.as_mut_ptr(), size, 0) };
    if length == 0 || length >= size {
        return Err(io::Error::last_os_error());
    }
    let path = &buffer[..length as usize];
    let prefix: Vec<u16> = r"\\?\".encode_utf16().collect();
    // A share keeps its `UNC\`, which is no full path on a drive.
    Ok(OsString::from_wide(path.strip_prefix(&prefix[..]).unwrap_or(path)).into())
}

/// First as newer Windows can: also over a file that is read-only or open.
fn rename(file: &File, to: &Path) -> io::Result<()> {
    let to: Vec<u16> = OsString::from(r"\\?\").encode_wide().chain(to.as_os_str().encode_wide()).collect();
    let flags = FILE_RENAME_FLAG_REPLACE_IF_EXISTS
        | FILE_RENAME_FLAG_POSIX_SEMANTICS
        | FILE_RENAME_FLAG_IGNORE_READONLY_ATTRIBUTE;
    let attempt = |class, flags: u32| {
        // The structure ends with the name; the one unit it has is for the zero.
        let size = size_of::<FILE_RENAME_INFO>() + to.len() * 2;
        let mut buffer = vec![0u64; size.div_ceil(8)];
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: the buffer is aligned and has room for the structure and name.
        unsafe {
            (*info).Anonymous.Flags = flags;
            (*info).FileNameLength = (to.len() * 2) as u32;
            let name = (&raw mut (*info).FileName).cast::<u16>();
            std::ptr::copy_nonoverlapping(to.as_ptr(), name, to.len());
            check(SetFileInformationByHandle(file.as_raw_handle(), class, info.cast(), size as u32))
        }
    };
    newer_first(|| attempt(FileRenameInfoEx, flags), || attempt(FileRenameInfo, 1))
}

fn delete(file: &File) -> io::Result<()> {
    fn set<T>(file: &File, class: FILE_INFO_BY_HANDLE_CLASS, info: T) -> io::Result<()> {
        // SAFETY: the structure of this class.
        let (info, size) = ((&raw const info).cast(), size_of::<T>() as u32);
        check(unsafe { SetFileInformationByHandle(file.as_raw_handle(), class, info, size) })
    }
    let flags = FILE_DISPOSITION_FLAG_DELETE
        | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
        | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE;
    newer_first(
        || set(file, FileDispositionInfoEx, FILE_DISPOSITION_INFO_EX { Flags: flags }),
        || set(file, FileDispositionInfo, FILE_DISPOSITION_INFO { DeleteFile: true }),
    )
}

/// Older Windows, and file systems other than NTFS, don't know the newer way.
fn newer_first(newer: impl FnOnce() -> io::Result<()>, older: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let unknown = [ERROR_INVALID_PARAMETER, ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED];
    match newer() {
        Err(error) if error.raw_os_error().is_some_and(|code| unknown.contains(&(code as u32))) => older(),
        result => result,
    }
}
