use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Waker};
use std::{io, mem, ptr};

use futures::task::AtomicWaker;
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, STILL_ACTIVE};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, INFINITE, RegisterWaitForSingleObject, UnregisterWaitEx,
    WT_EXECUTEINWAITTHREAD, WT_EXECUTEONLYONCE,
};

/// Persistent readiness flag paired with an `AtomicWaker` so a completion
/// arriving before a task registers is still observed on the next poll.
#[derive(Clone, Default)]
pub(crate) struct SoftReady {
    inner: Arc<SoftReadyInner>,
}

#[derive(Default)]
struct SoftReadyInner {
    ready: AtomicBool,
    task_waker: AtomicWaker,
}

impl SoftReady {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_ready(&self) {
        self.inner.ready.store(true, Ordering::SeqCst);
        self.inner.task_waker.wake();
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.inner.ready.load(Ordering::SeqCst)
    }

    pub(crate) fn register_task_waker(&self, waker: &Waker) {
        self.inner.task_waker.register(waker);
    }
}

/// Wait-thread callback registered on a Windows kernel handle with a boxed
/// context whose address remains stable until a blocking unregister finishes.
pub(crate) struct RegisteredWait<T> {
    wait: HANDLE,
    context: Box<T>,
}

unsafe impl<T: Send + Sync> Send for RegisteredWait<T> {}

impl<T> RegisteredWait<T> {
    pub(crate) fn new(
        object: HANDLE,
        context: T,
        callback: unsafe extern "system" fn(*mut c_void, bool),
        flags: u32,
    ) -> io::Result<Self>
    where
        T: Sync,
    {
        let context = Box::new(context);

        let mut wait: HANDLE = ptr::null_mut();

        let registered = unsafe {
            RegisterWaitForSingleObject(
                &mut wait,
                object,
                Some(callback),
                ptr::from_ref::<T>(&context).cast_mut().cast(),
                INFINITE,
                flags,
            )
        };

        if registered == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(Self { wait, context })
    }

    pub(crate) fn context(&self) -> &T {
        &self.context
    }

    /// Block until any running wait callback exits before freeing `context`.
    pub(crate) fn unregister(&mut self) {
        let wait = mem::replace(&mut self.wait, ptr::null_mut());

        if !wait.is_null() {
            unsafe { UnregisterWaitEx(wait, INVALID_HANDLE_VALUE) };
        }
    }
}

impl<T> Drop for RegisteredWait<T> {
    fn drop(&mut self) {
        self.unregister();
    }
}

unsafe extern "system" fn child_exit_callback(ctx: *mut c_void, timed_out: bool) {
    if timed_out {
        return;
    }

    let soft = unsafe { &*(ctx as *const SoftReady) };

    soft.set_ready();
}

/// Watches a child process handle asynchronously and retrieves its exit code.
pub(crate) struct ChildExitWatcher {
    // Declared first so the wait unregisters before the process handle closes.
    wait: RegisteredWait<SoftReady>,
    child_handle: OwnedHandle,
}

impl ChildExitWatcher {
    pub(crate) fn new(child_handle: HANDLE) -> io::Result<Self> {
        let child_handle = unsafe { OwnedHandle::from_raw_handle(child_handle) };

        let wait = RegisteredWait::new(
            child_handle.as_raw_handle(),
            SoftReady::new(),
            child_exit_callback,
            WT_EXECUTEINWAITTHREAD | WT_EXECUTEONLYONCE,
        )?;

        Ok(Self { wait, child_handle })
    }

    pub(crate) fn exited(&self) -> bool {
        self.wait.context().is_ready()
    }

    pub(crate) fn exit_code(&self) -> Option<i32> {
        if !self.exited() {
            return None;
        }

        let mut code: u32 = 0;

        let ok = unsafe { GetExitCodeProcess(self.child_handle.as_raw_handle(), &mut code) };

        if ok == 0 || code == STILL_ACTIVE as u32 {
            None
        } else {
            Some(code as i32)
        }
    }

    pub(crate) fn poll_exit(&self, cx: &mut Context<'_>) -> Poll<Option<i32>> {
        self.wait.context().register_task_waker(cx.waker());

        if self.exited() {
            Poll::Ready(self.exit_code())
        } else {
            Poll::Pending
        }
    }
}
