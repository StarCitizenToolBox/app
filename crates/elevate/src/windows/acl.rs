//! Lets ordinary users change the game's files. Object by object, on handles:
//! the usual functions pass a folder's entry on to everything below by name,
//! and a second name of a system file there would open that file, too.

use super::folder::{Folder, expect};
use super::{check, check_code};
use crate::{Done, Failure, game};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use windows_sys::Win32::Foundation::{LocalFree, WIN32_ERROR};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, GetSecurityInfo, NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, SetEntriesInAclW,
    TRUSTEE_IS_SID, TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    CreateWellKnownSid, DACL_SECURITY_INFORMATION, GetSecurityDescriptorControl, InitializeSecurityDescriptor,
    NO_INHERITANCE, SE_DACL_AUTO_INHERITED, SE_DACL_PROTECTED, SECURITY_DESCRIPTOR, SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    SetKernelObjectSecurity, SetSecurityDescriptorControl, SetSecurityDescriptorDacl, WinBuiltinUsersSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_EXECUTE, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_LIST_DIRECTORY,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
    READ_CONTROL, WRITE_DAC,
};

/// "Modify", not "full control": no right to change the access list again.
const MODIFY: u32 = FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE;
const MAX_DEPTH: usize = 32;
const MAX_OBJECTS: u32 = 500_000;
const SECURITY_DESCRIPTOR_REVISION: u32 = 1;

pub fn grant(game: &Folder) -> Result<Done, Failure> {
    game::check_library(game.path())?;
    let mut users = [0u64; 9];
    let mut size = size_of_val(&users) as u32;
    // SAFETY: the buffer has the largest size of a SID, and its alignment.
    let made =
        unsafe { CreateWellKnownSid(WinBuiltinUsersSid, std::ptr::null_mut(), users.as_mut_ptr().cast(), &mut size) };
    check(made).map_err(|error| Failure::system("the group of users", &error))?;
    let mut walk = Walk { users, changed: 0, skipped: 0 };
    walk.folder(game.path(), 0)?;
    Ok(Done::AccessGranted { changed: walk.changed, skipped: walk.skipped })
}

struct Walk {
    users: [u64; 9],
    changed: u32,
    skipped: u32,
}

impl Walk {
    fn folder(&mut self, path: &Path, depth: usize) -> Result<(), Failure> {
        let failed = |error: io::Error| Failure::system(path.display().to_string(), &error);
        if depth > MAX_DEPTH || self.changed + self.skipped > MAX_OBJECTS {
            return Err(Failure::Refused(format!("{}: too much for a folder of the game", path.display())));
        }
        // Held while its content is opened by name.
        let folder = open(path, FILE_LIST_DIRECTORY, FILE_SHARE_READ | FILE_SHARE_WRITE).map_err(failed)?;
        if !self.change(&folder, path).map_err(failed)? {
            return Ok(());
        }
        for entry in std::fs::read_dir(path).map_err(failed)? {
            let entry = entry.map_err(failed)?;
            let path = entry.path();
            if entry.file_type().map_err(failed)?.is_dir() {
                self.folder(&path, depth + 1)?;
                continue;
            }
            let failed = |error| Failure::system(path.display().to_string(), &error);
            match open(&path, 0, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE) {
                // Gone meanwhile, such as a log of the game.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(failed(error)),
                Ok(file) => _ = self.change(&file, &path).map_err(failed)?,
            }
        }
        Ok(())
    }

    /// False for what is left alone: links, and files with another name.
    fn change(&mut self, file: &File, path: &Path) -> io::Result<bool> {
        let metadata = file.metadata()?;
        let mut information = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: fills the structure.
        check(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) })?;
        let link = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
        if link || (metadata.is_file() && information.nNumberOfLinks != 1) {
            self.skipped += 1;
            return Ok(false);
        }
        // The folder it was listed in may have been emptied and made a link
        // since; what is open stays what it is.
        expect(file, path)?;
        self.add_entry(file, metadata.is_dir())?;
        self.changed += 1;
        Ok(true)
    }

    fn add_entry(&mut self, file: &File, folder: bool) -> io::Result<()> {
        let handle = file.as_raw_handle();
        let (mut old, mut descriptor, mut new) = (std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut());
        let (none, nothing) = (std::ptr::null_mut(), std::ptr::null_mut());
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: MODIFY,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: if folder { SUB_CONTAINERS_AND_OBJECTS_INHERIT } else { NO_INHERITANCE },
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
                ptstrName: self.users.as_mut_ptr().cast(),
            },
        };
        // SAFETY: `old` points into `descriptor`; that and `new` are freed
        // after their last use.
        unsafe {
            let info = DACL_SECURITY_INFORMATION;
            let sacl = std::ptr::null_mut();
            let read: WIN32_ERROR =
                GetSecurityInfo(handle, SE_FILE_OBJECT, info, none, nothing, &mut old, sacl, &mut descriptor);
            check_code(read)?;
            let result = check_code(SetEntriesInAclW(1, &entry, old, &mut new)).and_then(|()| {
                let mut changed = SECURITY_DESCRIPTOR::default();
                let target = (&raw mut changed).cast();
                let (mut control, mut revision) = (0, 0);
                check(GetSecurityDescriptorControl(descriptor, &mut control, &mut revision))?;
                check(InitializeSecurityDescriptor(target, SECURITY_DESCRIPTOR_REVISION))?;
                check(SetSecurityDescriptorDacl(target, 1, new, 0))?;
                // Whether entries come from above stays as it was.
                let kept = SE_DACL_AUTO_INHERITED | SE_DACL_PROTECTED;
                check(SetSecurityDescriptorControl(target, kept, control & kept))?;
                check(SetKernelObjectSecurity(handle, info, target))
            });
            LocalFree(new.cast());
            LocalFree(descriptor);
            result
        }
    }
}

fn open(path: &Path, access: u32, share: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access | READ_CONTROL | WRITE_DAC | FILE_READ_ATTRIBUTES)
        .share_mode(share)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}
