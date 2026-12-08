use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll, ready};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{io, mem, process, ptr};

use futures::task::AtomicWaker;
use tokio::net::windows::named_pipe::NamedPipeServer;
use windows_sys::Win32::Foundation::{
    ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PeekNamedPipe,
};
use windows_sys::Win32::System::Threading::{CreateEventW, WT_EXECUTEINWAITTHREAD};

use crate::pty::windows::win32_string;
use crate::pty::windows_child::RegisteredWait;

const PIPE_BUFFER: usize = 64 * 1024;
const WRITE_CHUNK: usize = 64 * 1024;

static NEXT_PIPE: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy)]
enum Direction {
    Inbound,
    Outbound,
}

/// Create the console output pipe: overlapped reader registered with Tokio's
/// IOCP on our side, synchronous write handle passed to ConPTY.
pub(crate) fn conout_pair() -> io::Result<(ConoutPipe, OwnedHandle)> {
    let (ours, theirs) = pipe_pair(Direction::Inbound)?;

    let pipe = unsafe { NamedPipeServer::from_raw_handle(ours.into_raw_handle()) }?;

    Ok((ConoutPipe { pipe }, theirs))
}

/// Create the console input pipe: synchronous read handle passed to ConPTY,
/// overlapped writer driven by an auto-reset event on our side.
pub(crate) fn conin_pair() -> io::Result<(OwnedHandle, ConinPipe)> {
    let (ours, theirs) = pipe_pair(Direction::Outbound)?;

    Ok((theirs, ConinPipe::new(ours)?))
}

/// Single-instance named pipe pair: `FILE_FLAG_FIRST_PIPE_INSTANCE` and max
/// instances = 1 ensure no third process can attach to the terminal stream.
fn pipe_pair(direction: Direction) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (access, peer_access) = match direction {
        Direction::Inbound => (PIPE_ACCESS_INBOUND, GENERIC_WRITE),
        Direction::Outbound => (PIPE_ACCESS_OUTBOUND, GENERIC_READ),
    };

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());

    let name = win32_string(&format!(
        r"\\.\pipe\nmt-conpty.{}.{}.{nanos}",
        process::id(),
        NEXT_PIPE.fetch_add(1, Ordering::Relaxed),
    ));

    let ours = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            access | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            PIPE_BUFFER as u32,
            PIPE_BUFFER as u32,
            0,
            ptr::null(),
        )
    };

    if ours == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    let ours = unsafe { OwnedHandle::from_raw_handle(ours) };

    let theirs = unsafe {
        CreateFileW(
            name.as_ptr(),
            peer_access,
            0,
            ptr::null(),
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };

    if theirs == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    Ok((ours, unsafe { OwnedHandle::from_raw_handle(theirs) }))
}

unsafe extern "system" fn operation_completed(ctx: *mut c_void, _timed_out: bool) {
    let waker = unsafe { &*(ctx as *const AtomicWaker) };

    waker.wake();
}

struct PipeEnd {
    handle: OwnedHandle,
    // Boxed so the kernel holds a stable OVERLAPPED address across moves.
    overlapped: Box<OVERLAPPED>,
    _event: OwnedHandle,
    wait: RegisteredWait<AtomicWaker>,
    in_flight: bool,
}

unsafe impl Send for PipeEnd {}

impl PipeEnd {
    fn new(handle: OwnedHandle) -> io::Result<Self> {
        let event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };

        if event.is_null() {
            return Err(io::Error::last_os_error());
        }

        let event = unsafe { OwnedHandle::from_raw_handle(event) };

        let mut overlapped: Box<OVERLAPPED> = Box::new(unsafe { mem::zeroed() });

        overlapped.hEvent = event.as_raw_handle();

        let wait = RegisteredWait::new(
            event.as_raw_handle(),
            AtomicWaker::new(),
            operation_completed,
            WT_EXECUTEINWAITTHREAD,
        )?;

        Ok(Self {
            handle,
            overlapped,
            _event: event,
            wait,
            in_flight: false,
        })
    }

    fn register_task_waker(&self, cx: &Context<'_>) {
        self.wait.context().register(cx.waker());
    }

    fn submit(&mut self, bytes: &[u8]) -> io::Result<()> {
        let succeeded = unsafe {
            WriteFile(
                self.handle.as_raw_handle(),
                bytes.as_ptr(),
                bytes.len() as u32,
                ptr::null_mut(),
                &mut *self.overlapped,
            )
        };

        if succeeded == 0 {
            let error = io::Error::last_os_error();

            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
        }

        self.in_flight = true;

        Ok(())
    }

    fn result(&mut self) -> Poll<io::Result<usize>> {
        let mut transferred = 0;

        let done = unsafe {
            GetOverlappedResult(
                self.handle.as_raw_handle(),
                &*self.overlapped,
                &mut transferred,
                0,
            )
        };

        if done != 0 {
            self.in_flight = false;

            return Poll::Ready(Ok(transferred as usize));
        }

        let error = io::Error::last_os_error();

        if error.raw_os_error() == Some(ERROR_IO_INCOMPLETE as i32) {
            return Poll::Pending;
        }

        self.in_flight = false;

        Poll::Ready(Err(error))
    }
}

impl Drop for PipeEnd {
    fn drop(&mut self) {
        // Unregister wait callback before blocking on cancelled I/O so the
        // callback cannot consume the auto-reset event ahead of GetOverlappedResult.
        self.wait.unregister();

        if !self.in_flight {
            return;
        }

        unsafe {
            CancelIoEx(self.handle.as_raw_handle(), &*self.overlapped);

            let mut transferred = 0;

            GetOverlappedResult(
                self.handle.as_raw_handle(),
                &*self.overlapped,
                &mut transferred,
                1,
            );
        }
    }
}

/// IOCP-backed console output reader with `PeekNamedPipe` EOF disambiguation.
pub(crate) struct ConoutPipe {
    pipe: NamedPipeServer,
}

impl ConoutPipe {
    pub(crate) fn poll_read(
        &mut self,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            ready!(self.pipe.poll_read_ready(cx))?;

            match self.pipe.try_read(buf) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Ok(0) if !buf.is_empty() => {
                    // Distinguish zero-byte peer writes from an actual disconnect.
                    let connected = unsafe {
                        PeekNamedPipe(
                            self.pipe.as_raw_handle(),
                            ptr::null_mut(),
                            0,
                            ptr::null_mut(),
                            ptr::null_mut(),
                            ptr::null_mut(),
                        )
                    };

                    if connected == 0 {
                        return Poll::Ready(Err(io::Error::last_os_error()));
                    }
                }
                result => return Poll::Ready(result),
            }
        }
    }
}

/// Overlapped console input writer that retains its in-flight buffer until done.
pub(crate) struct ConinPipe {
    // Declared before `buf` so Drop cancels and drains in-flight I/O first.
    end: PipeEnd,
    buf: Vec<u8>,
    sent: usize,
}

impl ConinPipe {
    fn new(handle: OwnedHandle) -> io::Result<Self> {
        Ok(Self {
            end: PipeEnd::new(handle)?,
            buf: Vec::new(),
            sent: 0,
        })
    }

    pub(crate) fn poll_write(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.end.register_task_waker(cx);

        ready!(self.settle())?;

        // Zero-length byte-pipe writes look like EOF to some readers.
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        let accepted = buf.len().min(WRITE_CHUNK);

        self.buf.clear();
        self.buf.extend_from_slice(&buf[..accepted]);

        self.sent = 0;

        self.end.submit(&self.buf)?;

        if let Poll::Ready(Err(error)) = self.settle() {
            return Poll::Ready(Err(error));
        }

        Poll::Ready(Ok(accepted))
    }

    pub(crate) fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.end.register_task_waker(cx);

        self.settle()
    }

    fn settle(&mut self) -> Poll<io::Result<()>> {
        while self.end.in_flight {
            let transferred = ready!(self.end.result())?;

            self.sent += transferred;

            if self.sent < self.buf.len() {
                if transferred == 0 {
                    return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
                }

                self.end.submit(&self.buf[self.sent..])?;
            }
        }

        Poll::Ready(Ok(()))
    }
}
