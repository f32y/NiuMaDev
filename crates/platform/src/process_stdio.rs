//! Cross-platform async child-process stdio helpers.
//!
//! On Windows, `spawn_with_async_stdio` replaces `Stdio::piped()` with IOCP-backed asymmetric
//! named pipes (`nmd_platform::async_pipe`) so active child stdout/stderr/stdin streams consume
//! **zero** Tokio blocking threads. On Unix, standard non-blocking `tokio::process` pipes are used.

use std::io;
use std::process::Output;

use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
#[cfg(not(windows))]
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

#[cfg(windows)]
use crate::windows::async_pipe::{AsyncPipeReader, AsyncPipeWriter};

#[cfg(windows)]
pub type ProcessStdin = AsyncPipeWriter;

#[cfg(windows)]
pub type ProcessStdout = AsyncPipeReader;

#[cfg(windows)]
pub type ProcessStderr = AsyncPipeReader;

#[cfg(not(windows))]
pub type ProcessStdin = ChildStdin;

#[cfg(not(windows))]
pub type ProcessStdout = ChildStdout;

#[cfg(not(windows))]
pub type ProcessStderr = ChildStderr;

/// Spawned child process paired with its optional captured async stdio handles.
pub struct SpawnedProcessStdio {
    pub child: Child,
    pub stdin: Option<ProcessStdin>,
    pub stdout: Option<ProcessStdout>,
    pub stderr: Option<ProcessStderr>,
}

/// Spawns `cmd` by value with optional async stdio pipes.
///
/// Taking `cmd` by value guarantees that on Windows any parent-side copies of the child's
/// synchronous pipe handles stored inside `std::process::Command` are dropped immediately after
/// `spawn()`, ensuring EOF reaches `stdout`/`stderr` as soon as the child exits.
pub fn spawn_with_async_stdio(
    mut cmd: Command,
    capture_stdin: bool,
    capture_stdout: bool,
    capture_stderr: bool,
) -> io::Result<SpawnedProcessStdio> {
    #[cfg(windows)]
    {
        use crate::windows::async_pipe::{async_stdin_pipe, async_stdout_pipe};

        let stdin = if capture_stdin {
            let (writer, child_stdio) = async_stdin_pipe()?;
            cmd.stdin(child_stdio);
            Some(writer)
        } else {
            None
        };

        let stdout = if capture_stdout {
            let (reader, child_stdio) = async_stdout_pipe()?;
            cmd.stdout(child_stdio);
            Some(reader)
        } else {
            None
        };

        let stderr = if capture_stderr {
            let (reader, child_stdio) = async_stdout_pipe()?;
            cmd.stderr(child_stdio);
            Some(reader)
        } else {
            None
        };

        let child = cmd.spawn()?;

        // Drop `cmd` immediately so parent copies of the child pipe handles close now.
        drop(cmd);

        Ok(SpawnedProcessStdio {
            child,
            stdin,
            stdout,
            stderr,
        })
    }

    #[cfg(not(windows))]
    {
        use std::process::Stdio;

        if capture_stdin {
            cmd.stdin(Stdio::piped());
        }
        if capture_stdout {
            cmd.stdout(Stdio::piped());
        }
        if capture_stderr {
            cmd.stderr(Stdio::piped());
        }

        let mut child = cmd.spawn()?;

        let stdin = if capture_stdin {
            child.stdin.take()
        } else {
            None
        };

        let stdout = if capture_stdout {
            child.stdout.take()
        } else {
            None
        };

        let stderr = if capture_stderr {
            child.stderr.take()
        } else {
            None
        };

        Ok(SpawnedProcessStdio {
            child,
            stdin,
            stdout,
            stderr,
        })
    }
}

/// Runs `cmd` to completion and collects `stdout` (and optionally `stderr`) using async stdio
/// pipes (zero Tokio blocking threads on Windows).
pub async fn output_with_async_stdio(
    cmd: Command,
    capture_stdout: bool,
    capture_stderr: bool,
) -> io::Result<Output> {
    let SpawnedProcessStdio {
        mut child,
        stdout,
        stderr,
        ..
    } = spawn_with_async_stdio(cmd, false, capture_stdout, capture_stderr)?;

    let read_stdout = async {
        let mut buf = Vec::new();
        if let Some(mut reader) = stdout {
            reader.read_to_end(&mut buf).await?;
        }
        Ok::<Vec<u8>, io::Error>(buf)
    };

    let read_stderr = async {
        let mut buf = Vec::new();
        if let Some(mut reader) = stderr {
            reader.read_to_end(&mut buf).await?;
        }
        Ok::<Vec<u8>, io::Error>(buf)
    };

    let (status, stdout, stderr) = tokio::try_join!(child.wait(), read_stdout, read_stderr)?;

    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(all(test, windows))]
mod tests {
    use std::process::Stdio;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::runtime::{BlockingExecutor, BlockingTaskType, BlockingWork, Builder};

    use super::*;
    use crate::configure_no_window;

    struct CountingBlockingExecutor {
        blocking_count: Arc<AtomicUsize>,
        blocking_io_count: Arc<AtomicUsize>,
    }

    impl BlockingExecutor for CountingBlockingExecutor {
        fn execute(&self, work: BlockingWork) -> io::Result<()> {
            match work.task_type() {
                BlockingTaskType::Blocking => {
                    self.blocking_count.fetch_add(1, Ordering::SeqCst);
                }
                BlockingTaskType::BlockingIo => {
                    self.blocking_io_count.fetch_add(1, Ordering::SeqCst);
                }
                _ => {}
            }

            thread::spawn(move || work.run());

            Ok(())
        }
    }

    #[test]
    fn windows_child_stdio_runs_40_concurrent_processes_with_zero_blocking_tasks() {
        let blocking_count = Arc::new(AtomicUsize::new(0));
        let blocking_io_count = Arc::new(AtomicUsize::new(0));

        let rt = Builder::new_multi_thread()
            .worker_threads(2)
            .blocking_executor(CountingBlockingExecutor {
                blocking_count: Arc::clone(&blocking_count),
                blocking_io_count: Arc::clone(&blocking_io_count),
            })
            .enable_all()
            .build()
            .expect("build runtime");

        rt.block_on(async {
            let mut tasks = Vec::new();

            for i in 0..40usize {
                tasks.push(tokio::spawn(async move {
                    let mut cmd = Command::new("cmd.exe");
                    cmd.args(["/D", "/C", &format!("echo out-{i} && echo err-{i} 1>&2")])
                        .stdin(Stdio::null())
                        .kill_on_drop(true);
                    configure_no_window(cmd.as_std_mut());

                    let output = output_with_async_stdio(cmd, true, true)
                        .await
                        .expect("run child with async stdio");

                    assert!(output.status.success());
                    let out = String::from_utf8_lossy(&output.stdout);
                    let err = String::from_utf8_lossy(&output.stderr);
                    assert!(out.contains(&format!("out-{i}")), "stdout={out:?}");
                    assert!(err.contains(&format!("err-{i}")), "stderr={err:?}");
                }));
            }

            for task in tasks {
                task.await.expect("child task succeeded");
            }
        });

        drop(rt);

        assert_eq!(
            blocking_io_count.load(Ordering::SeqCst),
            0,
            "Windows IOCP async stdio must spawn zero BlockingIo tasks"
        );
        assert_eq!(
            blocking_count.load(Ordering::SeqCst),
            0,
            "Windows IOCP async stdio must spawn zero Blocking tasks"
        );
    }

    #[test]
    fn windows_child_stdin_write_and_shutdown_eof_works_via_iocp() {
        let blocking_io_count = Arc::new(AtomicUsize::new(0));

        let rt = Builder::new_multi_thread()
            .worker_threads(2)
            .blocking_executor(CountingBlockingExecutor {
                blocking_count: Arc::new(AtomicUsize::new(0)),
                blocking_io_count: Arc::clone(&blocking_io_count),
            })
            .enable_all()
            .build()
            .expect("build runtime");

        rt.block_on(async {
            // `findstr .*` echoes every line read from stdin and exits cleanly upon stdin EOF.
            let mut cmd = Command::new("findstr.exe");
            cmd.arg(".*").kill_on_drop(true);
            configure_no_window(cmd.as_std_mut());

            let SpawnedProcessStdio {
                mut child,
                stdin,
                stdout,
                stderr,
            } = spawn_with_async_stdio(cmd, true, true, true).expect("spawn findstr");

            let mut stdin = stdin.expect("stdin");
            let mut stdout = stdout.expect("stdout");
            let mut stderr = stderr.expect("stderr");

            let payload: String = (0..200).map(|i| format!("line-{i:04}\r\n")).collect();
            let payload_bytes = payload.into_bytes();
            let expected_len = payload_bytes.len();

            let writer = async move {
                stdin.write_all(&payload_bytes).await.expect("write stdin");
                stdin.shutdown().await.expect("shutdown stdin for EOF");
            };

            let reader = async move {
                let mut out = Vec::new();
                stdout.read_to_end(&mut out).await.expect("read stdout");
                out
            };

            let err_reader = async move {
                let mut err = Vec::new();
                stderr.read_to_end(&mut err).await.expect("read stderr");
                err
            };

            let ((), out, err, status) = tokio::join!(writer, reader, err_reader, child.wait());
            assert!(status.expect("wait child").success());
            assert!(
                err.is_empty(),
                "unexpected stderr: {}",
                String::from_utf8_lossy(&err)
            );
            assert_eq!(out.len(), expected_len);
        });

        drop(rt);
        assert_eq!(blocking_io_count.load(Ordering::SeqCst), 0);
    }
}
