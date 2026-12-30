//! Windows IOCP-backed asymmetric named pipes for true asynchronous child-process stdio and ConPTY.
//!
//! Standard `Stdio::piped()` uses `CreatePipe()`, which creates synchronous anonymous pipes that
//! cannot bind to IOCP and therefore pin 1 Tokio blocking thread per active read/write. Creating
//! a single-instance named pipe with `FILE_FLAG_OVERLAPPED` on the parent side and opening the
//! peer synchronously (without `FILE_FLAG_OVERLAPPED`) for the child gives the child a normal
//! synchronous `FILE_TYPE_PIPE` handle while multiplexing all parent I/O on Tokio's IOCP reactor
//! with zero blocking threads.

use std::ffi::OsStr;
use std::iter::once;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
use std::pin::Pin;
use std::process::{self, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, ready};
use std::{io, ptr};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::windows::named_pipe::NamedPipeServer;
use uuid::Uuid;
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND,
};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PeekNamedPipe,
};

const PIPE_BUFFER_BYTES: u32 = 64 * 1024;

static NEXT_PIPE_ID: AtomicU64 = AtomicU64::new(0);

/// Direction of an asymmetric Windows named pipe pair from the parent's perspective.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PipeDirection {
    /// Parent reads asynchronously (`PIPE_ACCESS_INBOUND`), child writes synchronously (`GENERIC_WRITE`).
    Inbound,
    /// Parent writes asynchronously (`PIPE_ACCESS_OUTBOUND`), child reads synchronously (`GENERIC_READ`).
    Outbound,
}

/// Creates a single-instance asymmetric named pipe pair: `(overlapped_parent_end, sync_child_end)`.
///
/// Uses a CSPRNG UUID suffix, `FILE_FLAG_FIRST_PIPE_INSTANCE`, `max_instances = 1`, and
/// `PIPE_REJECT_REMOTE_CLIENTS`, and connects the local peer synchronously before returning so no
/// third process can attach to the pipe.
pub fn pipe_pair(direction: PipeDirection) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (access, peer_access) = match direction {
        PipeDirection::Inbound => (PIPE_ACCESS_INBOUND, GENERIC_WRITE),
        PipeDirection::Outbound => (PIPE_ACCESS_OUTBOUND, GENERIC_READ),
    };

    let seq = NEXT_PIPE_ID.fetch_add(1, Ordering::Relaxed);
    let token = Uuid::new_v4().simple();

    let name: Vec<u16> = OsStr::new(&format!(
        r"\\.\pipe\nmd-pipe.{}.{seq}.{token}",
        process::id()
    ))
    .encode_wide()
    .chain(once(0))
    .collect();

    let ours = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            access | FILE_FLAG_OVERLAPPED | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            PIPE_BUFFER_BYTES,
            PIPE_BUFFER_BYTES,
            0,
            ptr::null(),
        )
    };

    if ours == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `ours` is a newly created valid pipe handle.
    let ours = unsafe { OwnedHandle::from_raw_handle(ours) };

    // Open the child side WITHOUT `FILE_FLAG_OVERLAPPED` so synchronous child CRT/OS I/O works
    // identically to a standard anonymous pipe.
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

    // SAFETY: `theirs` is a newly created valid file/pipe handle.
    let theirs = unsafe { OwnedHandle::from_raw_handle(theirs) };

    Ok((ours, theirs))
}

/// IOCP-backed async reader for a child process's stdout or stderr pipe.
#[derive(Debug)]
pub struct AsyncPipeReader {
    pipe: NamedPipeServer,
}

impl AsyncPipeReader {
    fn from_owned_handle(handle: OwnedHandle) -> io::Result<Self> {
        // SAFETY: `handle` is an overlapped `CreateNamedPipeW` handle exclusively owned here.
        let pipe = unsafe { NamedPipeServer::from_raw_handle(handle.into_raw_handle()) }?;
        Ok(Self { pipe })
    }
}

impl AsyncRead for AsyncPipeReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }

        loop {
            ready!(self.pipe.poll_read_ready(cx))?;

            let dst = buf.initialize_unfilled();

            match self.pipe.try_read(dst) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(error)
                    if matches!(
                        error.raw_os_error().map(|code| code as u32),
                        Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)
                    ) =>
                {
                    return Poll::Ready(Ok(()));
                }
                Err(error) => return Poll::Ready(Err(error)),
                Ok(0) => {
                    // Distinguish a zero-byte peer write from an actual peer disconnect.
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
                        let error = io::Error::last_os_error();

                        if matches!(
                            error.raw_os_error().map(|code| code as u32),
                            Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)
                        ) {
                            return Poll::Ready(Ok(()));
                        }

                        return Poll::Ready(Err(error));
                    }

                    // Peer is still connected after a zero-byte write; wait for real bytes.
                    continue;
                }
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
            }
        }
    }
}

/// IOCP-backed async writer for a child process's stdin pipe.
///
/// Wrapping [`NamedPipeServer`] in `Option` ensures [`AsyncWrite::poll_shutdown`] closes the pipe
/// handle and delivers a clean EOF to the child process (matching `tokio::process::ChildStdin`).
#[derive(Debug)]
pub struct AsyncPipeWriter {
    pipe: Option<NamedPipeServer>,
}

impl AsyncPipeWriter {
    fn from_owned_handle(handle: OwnedHandle) -> io::Result<Self> {
        // SAFETY: `handle` is an overlapped `CreateNamedPipeW` handle exclusively owned here.
        let pipe = unsafe { NamedPipeServer::from_raw_handle(handle.into_raw_handle()) }?;
        Ok(Self { pipe: Some(pipe) })
    }
}

#[cold]
fn stdin_closed_error() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "child stdin has been shut down")
}

impl AsyncWrite for AsyncPipeWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.pipe.as_mut() {
            Some(pipe) => Pin::new(pipe).poll_write(cx, buf),
            None => Poll::Ready(Err(stdin_closed_error())),
        }
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.pipe.as_mut() {
            Some(pipe) => Pin::new(pipe).poll_write_vectored(cx, bufs),
            None => Poll::Ready(Err(stdin_closed_error())),
        }
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.pipe.as_mut() {
            Some(pipe) => Pin::new(pipe).poll_flush(cx),
            None => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Some(pipe) = self.pipe.as_mut() {
            ready!(Pin::new(pipe).poll_flush(cx))?;
            self.pipe = None;
        }
        Poll::Ready(Ok(()))
    }
}

/// Creates a parent-side IOCP writer paired with a child-side synchronous [`Stdio`] for stdin.
pub fn async_stdin_pipe() -> io::Result<(AsyncPipeWriter, Stdio)> {
    let (ours, theirs) = pipe_pair(PipeDirection::Outbound)?;
    let writer = AsyncPipeWriter::from_owned_handle(ours)?;
    Ok((writer, Stdio::from(theirs)))
}

/// Creates a parent-side IOCP reader paired with a child-side synchronous [`Stdio`] for stdout/stderr.
pub fn async_stdout_pipe() -> io::Result<(AsyncPipeReader, Stdio)> {
    let (ours, theirs) = pipe_pair(PipeDirection::Inbound)?;
    let reader = AsyncPipeReader::from_owned_handle(ours)?;
    Ok((reader, Stdio::from(theirs)))
}
