//! The app's end of the pipe. Overlapped, so that a helper that never comes,
//! dies or hangs doesn't hold the app.

use super::{check, process, wide};
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::Instant;
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{SECURITY_ATTRIBUTES, TOKEN_USER, TokenUser};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForMultipleObjects};

const BUFFER: u32 = 64 << 10;

pub fn name(id: &str) -> String {
    format!(r"\\.\pipe\sctoolbox-elevate-{id}")
}

pub struct Server {
    pipe: OwnedHandle,
    event: OwnedHandle,
}

impl Server {
    /// Fails when somebody else has a pipe of this name.
    pub fn new(id: &str) -> io::Result<Self> {
        let name = wide(name(id));
        // This user, who is the app; the administrators, one of whom the
        // helper may be; and nobody of a lower integrity than the app.
        let access = format!("D:P(A;;GA;;;{})(A;;GRGW;;;BA)(A;;GA;;;SY)S:(ML;;NWNR;;;ME)", own_sid()?);
        let access = wide(access);
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: the descriptor is freed once the pipe is made, which copies it.
        unsafe {
            let (revision, no_size) = (SDDL_REVISION_1, std::ptr::null_mut());
            check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                access.as_ptr(),
                revision,
                &mut descriptor,
                no_size,
            ))?;
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            };
            let pipe = CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                BUFFER,
                BUFFER,
                0,
                &attributes,
            );
            let error = io::Error::last_os_error();
            LocalFree(descriptor);
            if pipe == INVALID_HANDLE_VALUE {
                return Err(error);
            }
            let pipe = OwnedHandle::from_raw_handle(pipe);
            let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            if event.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { pipe, event: OwnedHandle::from_raw_handle(event) })
        }
    }

    /// Waits for `helper`; whoever else connects is thrown out.
    pub fn accept<'a>(&'a self, helper: &'a OwnedHandle, id: u32, deadline: Instant) -> io::Result<Connection<'a>> {
        let connection = Connection { server: self, helper, deadline };
        loop {
            // SAFETY: `transfer` keeps the structure until the call is over.
            let result = connection.transfer(|overlapped| unsafe { ConnectNamedPipe(self.raw(), overlapped) });
            match result {
                Err(error) if error.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) => return Err(error),
                _ => {}
            }
            let mut client = 0;
            // SAFETY: writes one number.
            let known = check(unsafe { GetNamedPipeClientProcessId(self.raw(), &mut client) });
            if known.is_ok() && client == id {
                return Ok(connection);
            }
            // SAFETY: a valid pipe.
            unsafe { DisconnectNamedPipe(self.raw()) };
        }
    }

    fn raw(&self) -> *mut core::ffi::c_void {
        self.pipe.as_raw_handle()
    }
}

fn own_sid() -> io::Result<String> {
    let information = process::token_information(TokenUser)?;
    let mut text = std::ptr::null_mut();
    // SAFETY: that is what this class returns; the text ends with a zero.
    unsafe {
        let user = &*information.as_ptr().cast::<TOKEN_USER>();
        check(ConvertSidToStringSidW(user.User.Sid, &mut text))?;
        let length = (0..).take_while(|&index| *text.add(index) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        Ok(sid)
    }
}

pub struct Connection<'a> {
    server: &'a Server,
    helper: &'a OwnedHandle,
    deadline: Instant,
}

impl Connection<'_> {
    /// Starts a call and waits for its end, the helper's, or the deadline.
    fn transfer(&self, start: impl FnOnce(*mut OVERLAPPED) -> i32) -> io::Result<u32> {
        let mut overlapped = OVERLAPPED { hEvent: self.server.event.as_raw_handle(), ..Default::default() };
        let mut count = 0;
        // SAFETY: the structure stays in place until the system is done with
        // it: every way out below has waited for the result.
        unsafe {
            if start(&mut overlapped) == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                    return Err(error);
                }
            }
            let handles = [self.server.event.as_raw_handle(), self.helper.as_raw_handle()];
            let left = self.deadline.saturating_duration_since(Instant::now()).as_millis();
            let waited = WaitForMultipleObjects(2, handles.as_ptr(), 0, u32::try_from(left).unwrap_or(u32::MAX - 1));
            if waited != WAIT_OBJECT_0 {
                CancelIoEx(self.server.raw(), &overlapped);
            }
            // It may have been done just before it was cancelled.
            match check(GetOverlappedResult(self.server.raw(), &overlapped, &mut count, 1)) {
                Ok(()) => Ok(count),
                Err(_) if waited == WAIT_TIMEOUT => Err(ErrorKind::TimedOut.into()),
                Err(_) if waited != WAIT_OBJECT_0 => Err(ErrorKind::UnexpectedEof.into()),
                Err(error) => Err(error),
            }
        }
    }
}

impl Read for Connection<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let size = buffer.len().min(BUFFER as usize) as u32;
        // SAFETY: the buffer outlives the call, which `transfer` waits for.
        let result = self.transfer(|overlapped| unsafe {
            ReadFile(self.server.raw(), buffer.as_mut_ptr(), size, std::ptr::null_mut(), overlapped)
        });
        match result {
            Err(error) if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) => Ok(0),
            result => result.map(|count| count as usize),
        }
    }
}

impl Write for Connection<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let size = buffer.len().min(BUFFER as usize) as u32;
        // SAFETY: as in `read`.
        let result = self.transfer(|overlapped| unsafe {
            WriteFile(self.server.raw(), buffer.as_ptr(), size, std::ptr::null_mut(), overlapped)
        });
        result.map(|count| count as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
