//! Typed local IPC transport shared by the daemon and its clients.
//!
//! Unix uses the existing socket at [`crate::server::socket_path`]. Windows maps
//! the same path to a local-only named pipe with a same-user DACL, remote
//! clients rejected, and first-instance ownership enforced by the kernel.
//! The wire protocol (NDJSON lines) is unchanged on both platforms.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
mod imp {
    use super::*;
    use std::os::unix::net::{UnixListener, UnixStream};

    pub struct Listener(UnixListener);

    pub struct Stream(UnixStream);

    impl Listener {
        pub fn bind(path: &Path) -> io::Result<Self> {
            UnixListener::bind(path).map(Self)
        }

        pub fn accept(&self) -> io::Result<Stream> {
            self.0.accept().map(|(stream, _)| Stream(stream))
        }
    }

    impl Stream {
        pub fn connect(path: &Path) -> io::Result<Self> {
            UnixStream::connect(path).map(Self)
        }

        pub fn try_clone(&self) -> io::Result<Self> {
            self.0.try_clone().map(Self)
        }

        pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            self.0.set_read_timeout(timeout)
        }

        pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            self.0.set_write_timeout(timeout)
        }

        pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
            self.0.shutdown(how)
        }

        pub fn pair() -> io::Result<(Self, Self)> {
            UnixStream::pair().map(|(a, b)| (Self(a), Self(b)))
        }
    }

    pub fn endpoint_exists(path: &Path) -> bool {
        path.exists()
    }

    impl Read for Stream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl Write for Stream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::fs;
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use windows_sys::Win32::Foundation::{
        CloseHandle, DuplicateHandle, GetLastError, LocalFree, DUPLICATE_SAME_ACCESS,
        ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND,
        ERROR_INVALID_HANDLE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED,
        ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, ERROR_SEM_TIMEOUT, FALSE,
        GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenUser, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
        OPEN_EXISTING, PIPE_ACCESS_DUPLEX, SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeServerProcessId, SetNamedPipeHandleState,
        WaitNamedPipeW, NAMED_PIPE_MODE, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
        WaitForSingleObject, INFINITE, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

    const PIPE_BUFFER_BYTES: u32 = 64 * 1024;
    const CONNECT_BUSY_WAIT_MS: u32 = 200;
    const CONNECT_BUSY_RETRIES: usize = 5;

    struct OwnedHandle(HANDLE);

    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    struct EventGuard(HANDLE);

    unsafe impl Send for EventGuard {}
    unsafe impl Sync for EventGuard {}

    impl EventGuard {
        fn new() -> io::Result<Self> {
            let handle = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                Err(last_error())
            } else {
                Ok(Self(handle))
            }
        }
    }

    impl Drop for EventGuard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    enum PipeFailure {
        Win32(u32),
        Timeout,
    }

    impl PipeFailure {
        fn to_io(&self) -> io::Error {
            match self {
                PipeFailure::Timeout => {
                    io::Error::new(io::ErrorKind::TimedOut, "local pipe operation timed out")
                }
                PipeFailure::Win32(code) => match *code {
                    ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED | ERROR_NO_DATA => io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        format!("Windows pipe error {code}"),
                    ),
                    ERROR_ACCESS_DENIED => io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("Windows pipe error {code}"),
                    ),
                    ERROR_FILE_NOT_FOUND => io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("Windows pipe error {code}"),
                    ),
                    ERROR_PIPE_BUSY => io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!("Windows pipe error {code}"),
                    ),
                    ERROR_SEM_TIMEOUT => io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("Windows pipe error {code}"),
                    ),
                    ERROR_OPERATION_ABORTED | ERROR_CANCELLED | ERROR_INVALID_HANDLE => {
                        io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            format!("Windows pipe error {code}"),
                        )
                    }
                    _ => io::Error::from_raw_os_error(*code as i32),
                },
            }
        }
    }

    fn last_error() -> io::Error {
        io::Error::last_os_error()
    }

    fn last_failure() -> PipeFailure {
        PipeFailure::Win32(unsafe { GetLastError() })
    }

    fn wide_null(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn read_wide(ptr: *const u16) -> String {
        let mut len = 0usize;
        unsafe {
            while *ptr.add(len) != 0 && len < 4096 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
        }
    }

    fn normalize_pipe_path(path: &Path) -> PathBuf {
        if let Ok(canonical) = fs::canonicalize(path) {
            return canonical;
        }
        if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
            if let Ok(canonical_parent) = fs::canonicalize(parent) {
                return canonical_parent.join(name);
            }
        }
        std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
    }

    fn pipe_name(path: &Path) -> Vec<u16> {
        let normalized = normalize_pipe_path(path);
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for unit in normalized.as_os_str().encode_wide() {
            let unit = if unit <= 0x7f {
                (unit as u8).to_ascii_lowercase() as u16
            } else {
                unit
            };
            hash ^= unit as u64;
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        wide_null(&format!("\\\\.\\pipe\\dingo-{hash:016x}"))
    }

    fn token_sid_string(token: HANDLE) -> io::Result<String> {
        let mut needed: u32 = 0;
        unsafe {
            GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return Err(last_error());
        }
        // TOKEN_USER contains pointers, so allocate with pointer alignment.
        let words = (needed as usize).div_ceil(std::mem::size_of::<usize>());
        let mut buffer = vec![0usize; words];
        if unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr() as *mut std::ffi::c_void,
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(last_error());
        }
        let token_user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };

        let mut sid_string: *mut u16 = ptr::null_mut();
        if unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_string) } == 0 {
            return Err(last_error());
        }
        let sid = read_wide(sid_string);
        unsafe {
            LocalFree(sid_string as *mut std::ffi::c_void);
        }
        Ok(sid)
    }

    fn current_process_sid_string() -> io::Result<String> {
        let mut token: HANDLE = ptr::null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(last_error());
        }
        let token = OwnedHandle(token);
        token_sid_string(token.0)
    }

    fn process_sid_string(pid: u32) -> io::Result<String> {
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
        if process.is_null() || process == INVALID_HANDLE_VALUE {
            return Err(last_error());
        }
        let process = OwnedHandle(process);
        let mut token: HANDLE = ptr::null_mut();
        if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) } == 0 {
            return Err(last_error());
        }
        let token = OwnedHandle(token);
        token_sid_string(token.0)
    }

    /// Verifies the remote end of a connected named pipe was created by a
    /// process running as the same user before any protocol bytes are exchanged.
    fn verify_same_user_server(pipe: HANDLE) -> io::Result<()> {
        let mut server_pid: u32 = 0;
        if unsafe { GetNamedPipeServerProcessId(pipe, &mut server_pid) } == 0 {
            return Err(last_error());
        }
        let server_sid = process_sid_string(server_pid)?;
        let current_sid = current_process_sid_string()?;
        if server_sid != current_sid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "named pipe server process {server_pid} does not belong to the current user"
                ),
            ));
        }
        Ok(())
    }

    fn current_user_sddl() -> io::Result<Vec<u16>> {
        let sid = current_process_sid_string()?;
        Ok(wide_null(&format!("D:P(A;;GA;;;{sid})")))
    }

    fn with_security_attributes<T>(
        sddl: &[u16],
        f: impl FnOnce(*const SECURITY_ATTRIBUTES) -> T,
    ) -> io::Result<T> {
        let mut descriptor: *mut std::ffi::c_void = ptr::null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(last_error());
        }
        let result = {
            let attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: FALSE,
            };
            f(&attributes)
        };
        unsafe {
            LocalFree(descriptor);
        }
        Ok(result)
    }

    fn create_pipe_instance(name: &[u16], sddl: &[u16], first: bool) -> io::Result<OwnedHandle> {
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let pipe_mode =
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
        with_security_attributes(sddl, |attributes| {
            let handle = unsafe {
                CreateNamedPipeW(
                    name.as_ptr(),
                    open_mode,
                    pipe_mode,
                    PIPE_UNLIMITED_INSTANCES,
                    PIPE_BUFFER_BYTES,
                    PIPE_BUFFER_BYTES,
                    0,
                    attributes,
                )
            };
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                Err(last_error())
            } else {
                Ok(OwnedHandle(handle))
            }
        })?
    }

    pub struct Listener {
        name: Vec<u16>,
        sddl: Vec<u16>,
        next: Mutex<Option<OwnedHandle>>,
    }

    impl Listener {
        pub fn bind(path: &Path) -> io::Result<Self> {
            let name = pipe_name(path);
            let sddl = current_user_sddl()?;
            let first = create_pipe_instance(&name, &sddl, true)?;
            Ok(Self {
                name,
                sddl,
                next: Mutex::new(Some(first)),
            })
        }

        pub fn accept(&self) -> io::Result<Stream> {
            loop {
                let handle = {
                    let mut guard = self.next.lock().unwrap_or_else(|p| p.into_inner());
                    match guard.take() {
                        Some(handle) => handle,
                        None => create_pipe_instance(&self.name, &self.sddl, false)?,
                    }
                };
                let connected = wait_for_client(&handle);
                // Before `handle` can be dropped, whatever the outcome: without an instance the
                // pipe does not exist, and a client that connects then finds no daemon.
                if let Ok(replacement) = create_pipe_instance(&self.name, &self.sddl, false) {
                    let mut guard = self.next.lock().unwrap_or_else(|p| p.into_inner());
                    *guard = Some(replacement);
                }
                match connected {
                    Ok(()) => return Ok(Stream::new(handle)),
                    // This client connected and left before the server looked.
                    Err(PipeFailure::Win32(ERROR_NO_DATA)) => continue,
                    Err(failure) => return Err(failure.to_io()),
                }
            }
        }
    }

    fn wait_for_client(handle: &OwnedHandle) -> Result<(), PipeFailure> {
        let event = EventGuard::new().map_err(|_| last_failure())?;
        let mut overlapped = OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        };
        if unsafe { ConnectNamedPipe(handle.0, &mut overlapped) } != 0 {
            return Ok(());
        }
        match last_failure() {
            PipeFailure::Win32(ERROR_PIPE_CONNECTED) => return Ok(()),
            PipeFailure::Win32(ERROR_IO_PENDING) => {}
            failure => return Err(failure),
        }
        let wait = unsafe { WaitForSingleObject(event.0, INFINITE) };
        let mut transferred = 0u32;
        if wait != WAIT_OBJECT_0 {
            let failure = if wait == WAIT_TIMEOUT {
                PipeFailure::Timeout
            } else {
                last_failure()
            };
            unsafe {
                CancelIoEx(handle.0, &overlapped);
                GetOverlappedResult(handle.0, &overlapped, &mut transferred, 1);
            }
            return Err(failure);
        }
        if unsafe { GetOverlappedResult(handle.0, &overlapped, &mut transferred, 0) } == 0 {
            let failure = last_failure();
            if !matches!(failure, PipeFailure::Win32(ERROR_PIPE_CONNECTED)) {
                return Err(failure);
            }
        }
        Ok(())
    }

    fn open_client(name: &[u16]) -> io::Result<OwnedHandle> {
        let mut attempt = 0usize;
        loop {
            let handle = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
                    ptr::null_mut(),
                )
            };
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                let owned = OwnedHandle(handle);
                verify_same_user_server(owned.0)?;
                let mode: NAMED_PIPE_MODE = PIPE_READMODE_BYTE;
                if unsafe { SetNamedPipeHandleState(owned.0, &mode, ptr::null(), ptr::null()) } == 0
                {
                    return Err(last_error());
                }
                return Ok(owned);
            }
            let failure = last_failure();
            match failure {
                PipeFailure::Win32(ERROR_PIPE_BUSY) if attempt < CONNECT_BUSY_RETRIES => {
                    attempt += 1;
                    if unsafe { WaitNamedPipeW(name.as_ptr(), CONNECT_BUSY_WAIT_MS) } == 0 {
                        return Err(last_failure().to_io());
                    }
                }
                other => return Err(other.to_io()),
            }
        }
    }

    pub fn endpoint_exists(path: &Path) -> bool {
        let name = pipe_name(path);
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
                ptr::null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return !matches!(last_failure(), PipeFailure::Win32(ERROR_FILE_NOT_FOUND));
        }
        drop(OwnedHandle(handle));
        true
    }

    fn duration_to_millis(timeout: Option<Duration>) -> u32 {
        match timeout {
            None => INFINITE,
            Some(duration) => {
                let millis = duration.as_millis();
                if millis == 0 {
                    1
                } else {
                    millis.min(u32::MAX as u128) as u32
                }
            }
        }
    }

    fn run_overlapped(
        handle: HANDLE,
        timeout: Option<Duration>,
        mut start: impl FnMut(&mut OVERLAPPED, *mut u32) -> windows_sys::core::BOOL,
    ) -> Result<u32, PipeFailure> {
        let event = EventGuard::new().map_err(|e| match e.raw_os_error() {
            Some(code) => PipeFailure::Win32(code as u32),
            None => PipeFailure::Win32(ERROR_INVALID_HANDLE),
        })?;
        let mut overlapped = OVERLAPPED {
            hEvent: event.0,
            ..Default::default()
        };
        let mut transferred: u32 = 0;
        if start(&mut overlapped, &mut transferred) != 0 {
            return Ok(transferred);
        }
        let failure = last_failure();
        match failure {
            PipeFailure::Win32(ERROR_IO_PENDING) => {}
            other => return Err(other),
        }
        let wait = unsafe { WaitForSingleObject(event.0, duration_to_millis(timeout)) };
        if wait == WAIT_OBJECT_0 {
            let mut bytes: u32 = 0;
            if unsafe { GetOverlappedResult(handle, &overlapped, &mut bytes, 0) } != 0 {
                return Ok(bytes);
            }
            return Err(last_failure());
        }
        let failure = if wait == WAIT_TIMEOUT {
            PipeFailure::Timeout
        } else {
            last_failure()
        };
        // Cancel and drain before returning so the OS no longer references the
        // caller's buffer or this stack-allocated OVERLAPPED.
        unsafe {
            CancelIoEx(handle, &overlapped);
        }
        let mut transferred = 0u32;
        let _ = unsafe { GetOverlappedResult(handle, &overlapped, &mut transferred, 1) };
        Err(failure)
    }

    pub struct Stream {
        handle: OwnedHandle,
        read_timeout: Mutex<Option<Duration>>,
        write_timeout: Mutex<Option<Duration>>,
        read_closed: Arc<AtomicBool>,
        write_closed: Arc<AtomicBool>,
    }

    impl Stream {
        fn new(handle: OwnedHandle) -> Self {
            Self {
                handle,
                read_timeout: Mutex::new(None),
                write_timeout: Mutex::new(None),
                read_closed: Arc::new(AtomicBool::new(false)),
                write_closed: Arc::new(AtomicBool::new(false)),
            }
        }

        pub fn connect(path: &Path) -> io::Result<Self> {
            let name = pipe_name(path);
            open_client(&name).map(Self::new)
        }

        pub fn try_clone(&self) -> io::Result<Self> {
            let mut target: HANDLE = ptr::null_mut();
            if unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    self.handle.0,
                    GetCurrentProcess(),
                    &mut target,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            } == 0
            {
                return Err(last_error());
            }
            let read_timeout = *self.read_timeout.lock().unwrap_or_else(|p| p.into_inner());
            let write_timeout = *self.write_timeout.lock().unwrap_or_else(|p| p.into_inner());
            Ok(Self {
                handle: OwnedHandle(target),
                read_timeout: Mutex::new(read_timeout),
                write_timeout: Mutex::new(write_timeout),
                read_closed: Arc::clone(&self.read_closed),
                write_closed: Arc::clone(&self.write_closed),
            })
        }

        pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            if matches!(timeout, Some(duration) if duration.is_zero()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cannot set a 0 duration timeout",
                ));
            }
            *self.read_timeout.lock().unwrap_or_else(|p| p.into_inner()) = timeout;
            Ok(())
        }

        pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            if matches!(timeout, Some(duration) if duration.is_zero()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cannot set a 0 duration timeout",
                ));
            }
            *self.write_timeout.lock().unwrap_or_else(|p| p.into_inner()) = timeout;
            Ok(())
        }

        pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
            if matches!(how, Shutdown::Read | Shutdown::Both) {
                self.read_closed.store(true, Ordering::SeqCst);
            }
            if matches!(how, Shutdown::Write | Shutdown::Both) {
                self.write_closed.store(true, Ordering::SeqCst);
            }
            unsafe {
                CancelIoEx(self.handle.0, ptr::null());
            }
            Ok(())
        }

        pub fn pair() -> io::Result<(Self, Self)> {
            static PAIR_COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = PAIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = unsafe { GetCurrentProcessId() };
            let name = wide_null(&format!("\\\\.\\pipe\\dingo-pair-{pid}-{id}"));
            let sddl = current_user_sddl()?;
            let server = create_pipe_instance(&name, &sddl, true)?;

            let event = EventGuard::new()?;
            let mut overlapped = OVERLAPPED {
                hEvent: event.0,
                ..Default::default()
            };
            let mut pending = false;
            if unsafe { ConnectNamedPipe(server.0, &mut overlapped) } == 0 {
                match last_failure() {
                    PipeFailure::Win32(ERROR_PIPE_CONNECTED) => {}
                    PipeFailure::Win32(ERROR_IO_PENDING) => pending = true,
                    other => return Err(other.to_io()),
                }
            }
            let client = match open_client(&name) {
                Ok(client) => client,
                Err(err) => {
                    if pending {
                        unsafe {
                            CancelIoEx(server.0, &overlapped);
                        }
                        let mut transferred = 0u32;
                        let _ = unsafe {
                            GetOverlappedResult(server.0, &overlapped, &mut transferred, 1)
                        };
                    }
                    return Err(err);
                }
            };
            if pending {
                let wait = unsafe { WaitForSingleObject(event.0, INFINITE) };
                if wait != WAIT_OBJECT_0 {
                    return Err(last_error());
                }
                let mut transferred = 0u32;
                if unsafe { GetOverlappedResult(server.0, &overlapped, &mut transferred, 0) } == 0 {
                    let failure = last_failure();
                    if !matches!(failure, PipeFailure::Win32(ERROR_PIPE_CONNECTED)) {
                        return Err(failure.to_io());
                    }
                }
            }
            Ok((Self::new(client), Self::new(server)))
        }
    }

    impl Read for Stream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() || self.read_closed.load(Ordering::SeqCst) {
                return Ok(0);
            }
            let len = buf.len().min(u32::MAX as usize) as u32;
            let timeout = *self.read_timeout.lock().unwrap_or_else(|p| p.into_inner());
            let handle = self.handle.0;
            match run_overlapped(handle, timeout, |overlapped, transferred| unsafe {
                ReadFile(handle, buf.as_mut_ptr(), len, transferred, overlapped)
            }) {
                Ok(bytes) => Ok(bytes as usize),
                Err(PipeFailure::Win32(
                    ERROR_BROKEN_PIPE
                    | ERROR_PIPE_NOT_CONNECTED
                    | ERROR_NO_DATA
                    | ERROR_OPERATION_ABORTED,
                )) => Ok(0),
                Err(failure) => Err(failure.to_io()),
            }
        }
    }

    impl Write for Stream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            if self.write_closed.load(Ordering::SeqCst) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "local pipe is shut down for writing",
                ));
            }
            let len = buf.len().min(u32::MAX as usize) as u32;
            let timeout = *self.write_timeout.lock().unwrap_or_else(|p| p.into_inner());
            let handle = self.handle.0;
            let written = run_overlapped(handle, timeout, |overlapped, transferred| unsafe {
                WriteFile(handle, buf.as_ptr(), len, transferred, overlapped)
            })
            .map_err(|failure| match failure {
                PipeFailure::Win32(ERROR_OPERATION_ABORTED)
                    if self.write_closed.load(Ordering::SeqCst) =>
                {
                    io::Error::new(io::ErrorKind::BrokenPipe, "local pipe is shut down")
                }
                other => other.to_io(),
            })?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write to local pipe",
                ));
            }
            Ok(written as usize)
        }

        fn flush(&mut self) -> io::Result<()> {
            // Named pipe writes are not buffered on the client side. A timed-out
            // or broken write was already surfaced by `write`.
            Ok(())
        }
    }
}

/// Reports whether any local daemon endpoint exists at `path`.
///
/// Unix checks the socket path itself (which can remain after an unclean exit).
/// Windows probes for a named-pipe instance instead of touching the filesystem.
pub fn endpoint_exists(path: impl AsRef<Path>) -> bool {
    imp::endpoint_exists(path.as_ref())
}

/// A listening endpoint for local daemon connections.
pub struct LocalListener(imp::Listener);

impl LocalListener {
    /// Creates a listener bound to the local endpoint derived from `path`.
    ///
    /// Unix binds a socket at `path`; Windows creates the first local-only
    /// named pipe instance for `path` with a same-user DACL.
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        imp::Listener::bind(path.as_ref()).map(Self)
    }

    /// Waits for and returns the next local connection.
    pub fn accept(&self) -> io::Result<LocalStream> {
        self.0.accept().map(LocalStream)
    }
}

/// A full-duplex local connection to the daemon.
pub struct LocalStream(imp::Stream);

impl LocalStream {
    /// Connects to the local endpoint derived from `path`.
    pub fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        imp::Stream::connect(path.as_ref()).map(Self)
    }

    /// Duplicates the connection handle for a concurrent reader or writer.
    pub fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }

    /// Bounds blocking reads. `None` clears the timeout.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(timeout)
    }

    /// Bounds blocking writes. `None` clears the timeout.
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_write_timeout(timeout)
    }

    /// Cancels pending I/O / shuts down the requested direction.
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.0.shutdown(how)
    }

    /// Creates a connected in-process pair, used by clients and tests.
    pub fn pair() -> io::Result<(Self, Self)> {
        imp::Stream::pair().map(|(a, b)| (Self(a), Self(b)))
    }
}

impl Read for LocalStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for LocalStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    fn unique_path(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!("dg-{tag}-{}-{n}", std::process::id()))
            .join("s")
    }

    #[test]
    fn pair_is_full_duplex_and_clonable() {
        let (a, mut b) = LocalStream::pair().expect("pair");
        let mut a_writer = a.try_clone().expect("clone");
        a_writer.write_all(b"ping\n").expect("write");
        a_writer.flush().expect("flush");

        let mut line = String::new();
        BufReader::new(&mut b).read_line(&mut line).expect("read");
        assert_eq!(line, "ping\n");

        b.write_all(b"pong\n").expect("write back");
        line.clear();
        let mut a_reader = BufReader::new(a.try_clone().expect("clone reader"));
        a_reader.read_line(&mut line).expect("read back");
        assert_eq!(line, "pong\n");
    }

    #[test]
    fn read_timeout_expires_and_stream_stays_usable() {
        let (mut a, mut b) = LocalStream::pair().expect("pair");
        b.set_read_timeout(Some(Duration::from_millis(50)))
            .expect("set timeout");
        let mut byte = [0u8; 4];
        let err = b.read(&mut byte).expect_err("read should time out");
        assert!(
            matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
            "unexpected timeout error: {err:?}"
        );
        b.set_read_timeout(None).expect("clear timeout");
        a.write_all(b"ok").expect("write");
        assert_eq!(b.read(&mut byte).expect("read after timeout"), 2);
        assert_eq!(&byte[..2], b"ok");
    }

    #[test]
    fn listener_accepts_connection_and_rejects_second_bind() {
        let path = unique_path("listen");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create temp dir");
        }
        let listener = LocalListener::bind(&path).expect("bind listener");
        assert!(
            LocalListener::bind(&path).is_err(),
            "second listener on the same endpoint must fail"
        );

        let server = thread::spawn(move || {
            let mut stream = listener.accept().expect("accept");
            let mut line = String::new();
            BufReader::new(&mut stream)
                .read_line(&mut line)
                .expect("server read");
            stream.write_all(b"done\n").expect("server write");
            stream.flush().expect("server flush");
        });

        let mut client = LocalStream::connect(&path).expect("connect client");
        client.write_all(b"hello\n").expect("client write");
        client.flush().expect("client flush");
        let mut line = String::new();
        BufReader::new(&mut client)
            .read_line(&mut line)
            .expect("client read");
        assert_eq!(line, "done\n");
        let _ = client.shutdown(Shutdown::Both);
        server.join().expect("join server");

        #[cfg(unix)]
        let _ = std::fs::remove_file(&path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn listener_accepts_sequential_reconnects() {
        let path = unique_path("reconnect");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create temp dir");
        }
        let listener = LocalListener::bind(&path).expect("bind listener");
        let server = thread::spawn(move || {
            for reply in [b"one\n".as_slice(), b"two\n".as_slice()] {
                let mut stream = listener.accept().expect("accept");
                let mut line = String::new();
                BufReader::new(&mut stream)
                    .read_line(&mut line)
                    .expect("server read");
                stream.write_all(reply).expect("server write");
                stream.flush().expect("server flush");
            }
        });

        for request in [b"first\n".as_slice(), b"second\n".as_slice()] {
            let mut client = LocalStream::connect(&path).expect("connect client");
            client.write_all(request).expect("client write");
            client.flush().expect("client flush");
            let mut line = String::new();
            BufReader::new(&mut client)
                .read_line(&mut line)
                .expect("client read");
            assert!(!line.is_empty());
            let _ = client.shutdown(Shutdown::Both);
        }
        server.join().expect("join server");
        #[cfg(unix)]
        let _ = std::fs::remove_file(&path);
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn endpoint_exists_tracks_bound_listener() {
        let path = unique_path("exists");
        assert!(!endpoint_exists(&path));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create temp dir");
        }
        let listener = LocalListener::bind(&path).expect("bind listener");
        assert!(endpoint_exists(&path));
        drop(listener);
        #[cfg(unix)]
        let _ = std::fs::remove_file(&path);
        #[cfg(unix)]
        assert!(!endpoint_exists(&path));
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[test]
    fn connect_without_listener_fails() {
        let path = unique_path("missing");
        assert!(LocalStream::connect(&path).is_err());
    }
}
