//! Process spawning, worker threadpool isolation, timeouts, and process-tree cleanup.

use arandu_codegen::testing::{TestEventV1, TestFailure, TestStatus};
use std::fs;
use std::io::{Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::test_runner::ipc::{
    create_ipc_pipe_pair, drain, empty_capture, join_capture, read_ipc_frame,
};
use crate::test_runner::reporters::{human, report};
use crate::test_runner::types::{RunnerOptions, TestOutputFormat};

pub static CANCELLED: AtomicBool = AtomicBool::new(false);

/// Registers Ctrl-C signal handler to set global cancellation flag.
pub fn install_ctrlc_handler() {
    #[cfg(windows)]
    {
        unsafe extern "system" fn handler(_type: u32) -> i32 {
            CANCELLED.store(true, Ordering::Release);
            1 // Handled
        }
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(handler), 1);
        }
    }
    #[cfg(unix)]
    {
        // On Unix, default SIGINT terminates process group or can be caught if needed.
    }
}

pub fn run_cases(
    project: &Path,
    stdlib_root: &Path,
    mut cases: Vec<String>,
    options: &RunnerOptions,
) -> Result<bool, String> {
    if cases.is_empty() {
        if options.format == TestOutputFormat::Human {
            human::report_run_header_human(0);
        }
        let empty_events: Vec<TestEventV1> = Vec::new();
        report(&empty_events, options)?;
        return Ok(true);
    }

    let total = cases.len();
    if options.format == TestOutputFormat::Human {
        human::report_run_header_human(total);
    }

    deterministic_shuffle(&mut cases, options.seed);
    let cases = Arc::new(cases);
    let next = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let system_limit = thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .saturating_mul(2)
        .clamp(1, 64);
    let workers = options.jobs.max(1).min(cases.len()).min(system_limit);
    let channel_bound = workers.saturating_mul(2).max(1);
    let (sender, receiver) = mpsc::sync_channel(channel_bound);
    let mut handles = Vec::new();
    let mut spawn_error = None;

    for _ in 0..workers {
        let cases = Arc::clone(&cases);
        let next = Arc::clone(&next);
        let stop = Arc::clone(&stop);
        let sender = sender.clone();
        let project = project.to_path_buf();
        let stdlib_root = stdlib_root.to_path_buf();
        let timeout = options.timeout;
        let fail_fast = options.fail_fast;
        let doc_tests = options.doc_tests;

        match thread::Builder::new()
            .name("arandu-test-worker".to_string())
            .spawn(move || {
                loop {
                    if CANCELLED.load(Ordering::Acquire)
                        || (fail_fast && stop.load(Ordering::Acquire))
                    {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::AcqRel);
                    let Some(id) = cases.get(index) else { break };
                    let sequence = u64::try_from(index).unwrap_or(u64::MAX);
                    let started = Instant::now();
                    let event = run_case_guarded(sequence, id, started, || {
                        run_case(&project, &stdlib_root, id, timeout, sequence, doc_tests)
                    });
                    if !matches!(event.status, TestStatus::Passed | TestStatus::Skipped) {
                        stop.store(true, Ordering::Release);
                    }
                    if sender.send(event).is_err() {
                        break;
                    }
                }
            }) {
            Ok(handle) => handles.push(handle),
            Err(error) => {
                spawn_error = Some(error.to_string());
                break;
            }
        }
    }
    drop(sender);

    let mut events = Vec::with_capacity(total);
    for event in receiver {
        if options.format == TestOutputFormat::Human {
            human::report_case_human(&event, events.len() + 1, total);
        }
        events.push(event);
    }
    let mut join_error = false;
    for handle in handles {
        join_error |= handle.join().is_err();
    }

    events.sort_by(|left, right| left.id.cmp(&right.id));
    report(&events, options)?;

    if let Some(error) = spawn_error {
        return Err(format!("failed spawning test worker: {error}"));
    }
    if join_error {
        return Err("test worker terminated without a structured result".to_string());
    }

    Ok(events
        .iter()
        .all(|event| matches!(event.status, TestStatus::Passed | TestStatus::Skipped)))
}

fn run_case_guarded(
    sequence: u64,
    id: &str,
    started: Instant,
    run: impl FnOnce() -> TestEventV1,
) -> TestEventV1 {
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|payload| {
        failed_event(
            sequence,
            id,
            started,
            TestStatus::Crashed,
            format!("test worker panicked: {}", panic_message(&payload)),
        )
    })
}

fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload")
}

pub(crate) fn run_case(
    project: &Path,
    stdlib_root: &Path,
    id: &str,
    timeout: Duration,
    sequence: u64,
    doc_tests: bool,
) -> TestEventV1 {
    let started = Instant::now();
    let temp_root = match create_temp_root(id, sequence) {
        Ok(path) => path,
        Err(error) => {
            return failed_event(sequence, id, started, TestStatus::Crashed, error);
        }
    };

    let (parent_reader, child_stdio) = match create_ipc_pipe_pair() {
        Ok(pair) => pair,
        Err(error) => {
            let _ = fs::remove_dir_all(&temp_root);
            return failed_event(
                sequence,
                id,
                started,
                TestStatus::Crashed,
                format!("failed creating IPC pipe: {error}"),
            );
        }
    };

    let executable = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            let _ = fs::remove_dir_all(&temp_root);
            return failed_event(
                sequence,
                id,
                started,
                TestStatus::Crashed,
                error.to_string(),
            );
        }
    };

    let mut command = Command::new(executable);
    command.args([
        "test",
        project.to_string_lossy().as_ref(),
        "--exact",
        id,
        "--harness-child",
    ]);
    if doc_tests {
        command.arg("--doc");
    }
    command
        .env("ARANDU_TEST_SEQUENCE", sequence.to_string())
        .env("ARANDU_TEST_TEMP_ROOT", &temp_root)
        .env("ARANDU_STDLIB", stdlib_root)
        .stdin(child_stdio)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = fs::remove_dir_all(&temp_root);
            return failed_event(
                sequence,
                id,
                started,
                TestStatus::Crashed,
                format!("failed spawning child process: {error}"),
            );
        }
    };

    let stdout_handle = drain(child.stdout.take());
    let stderr_handle = drain(child.stderr.take());

    let (status_outcome, frame_result) =
        wait_and_read_frame(&mut child, parent_reader, timeout, sequence, id);

    let stdout = join_capture(stdout_handle);
    let stderr = join_capture(stderr_handle);
    let _ = fs::remove_dir_all(&temp_root);

    assemble_event(
        sequence,
        id,
        started,
        status_outcome,
        frame_result,
        stdout,
        stderr,
    )
}

fn create_temp_root(id: &str, sequence: u64) -> Result<std::path::PathBuf, String> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp_root = std::env::temp_dir().join(format!(
        "arandu-test-run-{}-{sequence}-{nonce}",
        blake3::hash(id.as_bytes()).to_hex()
    ));
    fs::create_dir(&temp_root).map_err(|error| format!("failed creating test sandbox: {error}"))?;
    Ok(temp_root)
}

fn assemble_event(
    sequence: u64,
    id: &str,
    started: Instant,
    status_outcome: WaitOutcome,
    frame_result: Result<TestEventV1, String>,
    stdout: arandu_codegen::testing::CapturedOutput,
    stderr: arandu_codegen::testing::CapturedOutput,
) -> TestEventV1 {
    let (event_status, failure, secondary_failures, logs, logs_truncated) = match status_outcome {
        WaitOutcome::TimedOut => (
            TestStatus::TimedOut,
            Some(TestFailure::simple("test timed out")),
            Vec::new(),
            Vec::new(),
            false,
        ),
        WaitOutcome::Exited(exit) => match frame_result {
            Ok(event) if exit.success() && event.status == TestStatus::Passed => (
                TestStatus::Passed,
                None,
                event.secondary_failures,
                event.logs,
                event.logs_truncated,
            ),
            Ok(event) => (
                event.status,
                event.failure,
                event.secondary_failures,
                event.logs,
                event.logs_truncated,
            ),
            // Keep the exit status: a trap (e.g. an out-of-bounds index)
            // terminates the child by signal before it can send its frame.
            Err(error) => (
                TestStatus::Crashed,
                Some(TestFailure::simple(format!(
                    "protocol failure: {error} ({exit})"
                ))),
                Vec::new(),
                Vec::new(),
                false,
            ),
        },
    };

    TestEventV1 {
        sequence,
        id: id.into(),
        status: event_status,
        duration: started.elapsed(),
        stdout,
        stderr,
        failure,
        secondary_failures,
        logs,
        logs_truncated,
    }
}

/// Runs a single pre-compiled test case in an isolated forked child process.
///
/// Precondition: the caller MUST be single-threaded (no concurrent background
/// threads mutating locks/allocators) at the moment this is called. All reader
/// threads spawned internally are joined before returning.
#[cfg(unix)]
pub(crate) fn run_forked_case<F>(
    id: &str,
    timeout: Duration,
    sequence: u64,
    child_exec: F,
) -> TestEventV1
where
    F: FnOnce(std::path::PathBuf) -> i32,
{
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;

    let started = Instant::now();
    let temp_root = match create_temp_root(id, sequence) {
        Ok(path) => path,
        Err(error) => {
            return failed_event(sequence, id, started, TestStatus::Crashed, error);
        }
    };

    let (mut parent_stream, child_stream) = match UnixStream::pair() {
        Ok(pair) => pair,
        Err(error) => {
            let _ = fs::remove_dir_all(&temp_root);
            return failed_event(
                sequence,
                id,
                started,
                TestStatus::Crashed,
                format!("failed creating IPC socketpair: {error}"),
            );
        }
    };

    let mut stdout_fds = [-1_i32; 2];
    if unsafe { libc::pipe(stdout_fds.as_mut_ptr()) } != 0 {
        let err = std::io::Error::last_os_error();
        let _ = fs::remove_dir_all(&temp_root);
        return failed_event(
            sequence,
            id,
            started,
            TestStatus::Crashed,
            format!("failed creating stdout pipe: {err}"),
        );
    }

    let mut stderr_fds = [-1_i32; 2];
    if unsafe { libc::pipe(stderr_fds.as_mut_ptr()) } != 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::close(stdout_fds[0]);
            libc::close(stdout_fds[1]);
        }
        let _ = fs::remove_dir_all(&temp_root);
        return failed_event(
            sequence,
            id,
            started,
            TestStatus::Crashed,
            format!("failed creating stderr pipe: {err}"),
        );
    }

    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    unsafe {
        libc::fflush(std::ptr::null_mut());
    }

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::close(stdout_fds[0]);
            libc::close(stdout_fds[1]);
            libc::close(stderr_fds[0]);
            libc::close(stderr_fds[1]);
        }
        let _ = fs::remove_dir_all(&temp_root);
        return failed_event(
            sequence,
            id,
            started,
            TestStatus::Crashed,
            format!("failed forking test child: {err}"),
        );
    }

    if pid == 0 {
        unsafe {
            libc::setpgid(0, 0);
            libc::close(stdout_fds[0]);
            libc::close(stderr_fds[0]);
        }
        drop(parent_stream);

        let ipc_fd = child_stream.as_raw_fd();
        unsafe {
            if ipc_fd != libc::STDIN_FILENO {
                libc::dup2(ipc_fd, libc::STDIN_FILENO);
            }
            if stdout_fds[1] != libc::STDOUT_FILENO {
                libc::dup2(stdout_fds[1], libc::STDOUT_FILENO);
                if stdout_fds[1] > 2 {
                    libc::close(stdout_fds[1]);
                }
            }
            if stderr_fds[1] != libc::STDERR_FILENO {
                libc::dup2(stderr_fds[1], libc::STDERR_FILENO);
                if stderr_fds[1] > 2 {
                    libc::close(stderr_fds[1]);
                }
            }
        }
        if ipc_fd > 2 {
            drop(child_stream);
        } else {
            std::mem::forget(child_stream);
        }

        let code = child_exec(temp_root);
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        unsafe {
            libc::fflush(std::ptr::null_mut());
            libc::_exit(code);
        }
    }

    // Parent process.
    drop(child_stream);
    unsafe {
        libc::close(stdout_fds[1]);
        libc::close(stderr_fds[1]);
    }
    let stdout_file = unsafe { std::fs::File::from_raw_fd(stdout_fds[0]) };
    let stderr_file = unsafe { std::fs::File::from_raw_fd(stderr_fds[0]) };
    let stdout_handle = drain(Some(stdout_file));
    let stderr_handle = drain(Some(stderr_file));

    let (frame_tx, frame_rx) = mpsc::channel::<Result<TestEventV1, String>>();
    let id_clone = id.to_string();
    let ipc_handle = thread::spawn(move || {
        let result = read_ipc_frame(&mut parent_stream, sequence, &id_clone);
        let _ = frame_tx.send(result);
    });

    let deadline = Instant::now() + timeout;
    let status_outcome = loop {
        if CANCELLED.load(Ordering::Acquire) || Instant::now() >= deadline {
            unsafe { libc::killpg(pid, libc::SIGKILL) };
            let mut raw_status: libc::c_int = 0;
            loop {
                let res = unsafe { libc::waitpid(pid, &mut raw_status, 0) };
                if res >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break;
                }
            }
            break WaitOutcome::TimedOut;
        }
        let mut raw_status: libc::c_int = 0;
        let res = unsafe { libc::waitpid(pid, &mut raw_status, libc::WNOHANG) };
        if res == pid {
            break WaitOutcome::Exited(std::process::ExitStatus::from_raw(raw_status));
        }
        if res < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            break WaitOutcome::Exited(std::process::ExitStatus::from_raw(0));
        }
        thread::sleep(Duration::from_millis(2));
    };

    let frame_result = match status_outcome {
        WaitOutcome::Exited(_) => frame_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|_| Err("child exited without sending IPC control frame".to_string())),
        WaitOutcome::TimedOut => frame_rx
            .recv_timeout(Duration::from_millis(200))
            .unwrap_or_else(|_| Err("process timed out without IPC frame".to_string())),
    };
    let _ = ipc_handle.join();
    let stdout = join_capture(stdout_handle);
    let stderr = join_capture(stderr_handle);
    let _ = fs::remove_dir_all(&temp_root);

    assemble_event(
        sequence,
        id,
        started,
        status_outcome,
        frame_result,
        stdout,
        stderr,
    )
}

enum WaitOutcome {
    Exited(std::process::ExitStatus),
    TimedOut,
}

fn wait_and_read_frame<R: Read + Send + 'static>(
    child: &mut Child,
    mut reader: R,
    timeout: Duration,
    sequence: u64,
    id: &str,
) -> (WaitOutcome, Result<TestEventV1, String>) {
    let (frame_tx, frame_rx) = mpsc::channel::<Result<TestEventV1, String>>();
    let id_clone = id.to_string();
    thread::spawn(move || {
        let result = read_ipc_frame(&mut reader, sequence, &id_clone);
        let _ = frame_tx.send(result);
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let frame_res = frame_rx
                    .recv_timeout(Duration::from_secs(2))
                    .unwrap_or_else(|_| {
                        Err("child exited without sending IPC control frame".to_string())
                    });
                return (WaitOutcome::Exited(status), frame_res);
            }
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            _ => {
                kill_process_tree(child);
                let frame_res = frame_rx
                    .recv_timeout(Duration::from_millis(200))
                    .unwrap_or_else(|_| Err("process timed out without IPC frame".to_string()));
                return (WaitOutcome::TimedOut, frame_res);
            }
        }
    }
}

pub fn kill_process_tree(child: &mut Child) {
    let pid = child.id();
    #[cfg(unix)]
    {
        if let Ok(pid_i32) = i32::try_from(pid) {
            // SAFETY: `pid_i32` is the checked process id returned by `Child`.
            // The child is spawned as the leader of its own process group, so
            // `killpg` targets only that test and its descendants.
            let _ = unsafe { libc::killpg(pid_i32, libc::SIGKILL) };
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn failed_event(
    sequence: u64,
    id: &str,
    started: Instant,
    status: TestStatus,
    failure: String,
) -> TestEventV1 {
    TestEventV1 {
        sequence,
        id: id.into(),
        status,
        duration: started.elapsed(),
        stdout: empty_capture(),
        stderr: empty_capture(),
        failure: Some(TestFailure::simple(failure)),
        secondary_failures: Vec::new(),
        logs: Vec::new(),
        logs_truncated: false,
    }
}

pub fn deterministic_shuffle(cases: &mut [String], mut state: u64) {
    if state == 0 {
        return;
    }
    for index in (1..cases.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let upper = u64::try_from(index + 1).unwrap_or(u64::MAX);
        let selected = usize::try_from(state % upper).unwrap_or(0);
        cases.swap(index, selected);
    }
}

pub fn atomic_write_file(path: &Path, content: &[u8]) -> Result<(), String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create report directory {}: {error}", parent.display()))?;
    }
    let staging = path.with_extension("arandu-test-staging");
    fs::write(&staging, content).map_err(|error| error.to_string())?;

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let src: Vec<u16> = staging
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let res = unsafe {
            windows_sys::Win32::Storage::FileSystem::MoveFileExW(
                src.as_ptr(),
                dst.as_ptr(),
                windows_sys::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING
                    | windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH,
            )
        };
        if res == 0 {
            // Fallback if target file replace failed
            let _ = fs::remove_file(path);
            let _ = fs::rename(&staging, path);
        }
        let _ = fs::remove_file(&staging);
        Ok(())
    }

    #[cfg(not(windows))]
    {
        fs::rename(&staging, path).map_err(|error| {
            let _ = fs::remove_file(&staging);
            error.to_string()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_panic_becomes_a_structured_crash_event() {
        let event = run_case_guarded(7, "panic-case", Instant::now(), || {
            panic!("synthetic runner panic")
        });
        assert_eq!(event.sequence, 7);
        assert_eq!(event.id, "panic-case");
        assert_eq!(event.status, TestStatus::Crashed);
        assert!(event.failure.is_some());
    }
}
