use std::collections::VecDeque;
use std::io::{self, ErrorKind};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use parking_lot::Mutex;

use crate::pty::{AsyncPty, PtySize};

#[derive(Clone, Copy, Default)]
enum MockExitState {
    #[default]
    Running,
    Exited(Option<i32>),
}

#[derive(Default)]
struct SharedMockState {
    output_queue: VecDeque<u8>,
    written_input: Vec<u8>,
    resizes: Vec<PtySize>,
    exit_state: MockExitState,
    closed: bool,
    read_waker: Option<Waker>,
    exit_waker: Option<Waker>,
    input_waker: Option<Waker>,
}

/// In-memory `AsyncPty` implementation for deterministic headless and GPUI tests.
pub struct MockPty {
    state: Arc<Mutex<SharedMockState>>,
}

/// Test handle for feeding PTY output, inspecting written input, and simulating exit.
#[derive(Clone)]
pub struct MockPtyController {
    state: Arc<Mutex<SharedMockState>>,
}

impl MockPty {
    pub fn pair() -> (Self, MockPtyController) {
        let state = Arc::new(Mutex::new(SharedMockState::default()));

        (
            Self {
                state: Arc::clone(&state),
            },
            MockPtyController { state },
        )
    }
}

impl MockPtyController {
    pub fn push_output(&self, bytes: &[u8]) {
        let mut state = self.state.lock();

        state.output_queue.extend(bytes);

        if let Some(waker) = state.read_waker.take() {
            waker.wake();
        }
    }

    pub fn exit(&self, code: Option<i32>) {
        let mut state = self.state.lock();

        state.exit_state = MockExitState::Exited(code);

        if let Some(waker) = state.exit_waker.take() {
            waker.wake();
        }

        if let Some(waker) = state.read_waker.take() {
            waker.wake();
        }
    }

    pub fn written_input(&self) -> Vec<u8> {
        self.state.lock().written_input.clone()
    }

    pub fn resizes(&self) -> Vec<PtySize> {
        self.state.lock().resizes.clone()
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().closed
    }
}

impl AsyncPty for MockPty {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        let mut state = self.state.lock();

        if !state.output_queue.is_empty() {
            let count = buf.len().min(state.output_queue.len());

            for slot in buf.iter_mut().take(count) {
                if let Some(byte) = state.output_queue.pop_front() {
                    *slot = byte;
                }
            }

            return Poll::Ready(Ok(count));
        }

        if matches!(state.exit_state, MockExitState::Exited(_)) || state.closed {
            return Poll::Ready(Err(io::Error::from(ErrorKind::BrokenPipe)));
        }

        state.read_waker = Some(cx.waker().clone());

        Poll::Pending
    }

    fn poll_write(&mut self, _cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let mut state = self.state.lock();

        if state.closed {
            return Poll::Ready(Err(io::Error::from(ErrorKind::BrokenPipe)));
        }

        state.written_input.extend_from_slice(buf);

        if let Some(waker) = state.input_waker.take() {
            waker.wake();
        }

        Poll::Ready(Ok(buf.len()))
    }

    fn poll_exit(&mut self, cx: &mut Context<'_>) -> Poll<Option<i32>> {
        let mut state = self.state.lock();

        if let MockExitState::Exited(code) = state.exit_state {
            return Poll::Ready(code);
        }

        state.exit_waker = Some(cx.waker().clone());

        Poll::Pending
    }

    fn poll_resize(&mut self, _cx: &mut Context<'_>, size: PtySize) -> Poll<io::Result<()>> {
        let mut state = self.state.lock();

        if state.closed {
            return Poll::Ready(Err(io::Error::other("mock pty is closed")));
        }

        state.resizes.push(size);

        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut state = self.state.lock();

        state.closed = true;

        if let Some(waker) = state.read_waker.take() {
            waker.wake();
        }

        Poll::Ready(Ok(()))
    }
}
