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
/// threads mutating locks/allocators) at the moment this is called.
#[cfg(unix)]
#[allow(dead_code)]
pub(crate) fn run_forked_case<F>(
    id: &str,
    timeout: Duration,
    sequence: u64,
    child_exec: F,
) -> TestEventV1
where
    F: FnOnce(std::path::PathBuf) -> i32,
{
    let started = Instant::now();
    let mut events = run_forked_cases_parallel(
        vec![(sequence, id.to_string(), child_exec)],
        timeout,
        1,
        |_| {},
        || {},
    );
    events.pop().unwrap_or_else(|| {
        failed_event(
            sequence,
            id,
            started,
            TestStatus::Crashed,
            "missing event".to_string(),
        )
    })
}

#[cfg(unix)]
struct ActiveForkedChild {
    sequence: u64,
    id: String,
    pid: libc::pid_t,
    started: Instant,
    deadline: Instant,
    temp_root: std::path::PathBuf,
    ipc_stream: Option<std::os::unix::net::UnixStream>,
    ipc_buf: Vec<u8>,
    ipc_truncated: bool,
    stdout_file: Option<fs::File>,
    stdout_buf: Vec<u8>,
    stdout_truncated: bool,
    stderr_file: Option<fs::File>,
    stderr_buf: Vec<u8>,
    stderr_truncated: bool,
    wait_outcome: Option<WaitOutcome>,
    exited_at: Option<Instant>,
}

#[cfg(unix)]
fn set_fd_nonblocking(fd: libc::c_int) {
    // SAFETY: `fd` is an open descriptor owned by this process.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

#[cfg(unix)]
fn drain_nonblocking<R: Read>(
    reader_opt: &mut Option<R>,
    dst: &mut Vec<u8>,
    truncated: &mut bool,
    limit: usize,
) {
    let Some(reader) = reader_opt.as_mut() else {
        return;
    };
    let mut buf = [0_u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                *reader_opt = None;
                break;
            }
            Ok(n) => {
                let remaining = limit.saturating_sub(dst.len());
                dst.extend_from_slice(&buf[..n.min(remaining)]);
                if n > remaining {
                    *truncated = true;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => {
                *reader_opt = None;
                break;
            }
        }
    }
}

#[cfg(unix)]
impl ActiveForkedChild {
    fn drain_all(&mut self) {
        drain_nonblocking(
            &mut self.ipc_stream,
            &mut self.ipc_buf,
            &mut self.ipc_truncated,
            arandu_codegen::testing::MAX_FRAME_PAYLOAD_SIZE + 16,
        );
        drain_nonblocking(
            &mut self.stdout_file,
            &mut self.stdout_buf,
            &mut self.stdout_truncated,
            crate::test_runner::ipc::CAPTURE_LIMIT,
        );
        drain_nonblocking(
            &mut self.stderr_file,
            &mut self.stderr_buf,
            &mut self.stderr_truncated,
            crate::test_runner::ipc::CAPTURE_LIMIT,
        );
    }

    fn all_closed(&self) -> bool {
        self.ipc_stream.is_none() && self.stdout_file.is_none() && self.stderr_file.is_none()
    }
}

#[cfg(unix)]
fn spawn_forked_child<F>(
    sequence: u64,
    id: String,
    timeout: Duration,
    child_exec: F,
) -> Result<ActiveForkedChild, Box<TestEventV1>>
where
    F: FnOnce(std::path::PathBuf) -> i32,
{
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::os::unix::net::UnixStream;

    let started = Instant::now();
    let temp_root = match create_temp_root(&id, sequence) {
        Ok(path) => path,
        Err(error) => {
            return Err(Box::new(failed_event(
                sequence,
                &id,
                started,
                TestStatus::Crashed,
                error,
            )));
        }
    };

    let (parent_stream, child_stream) = match UnixStream::pair() {
        Ok(pair) => pair,
        Err(error) => {
            let _ = fs::remove_dir_all(&temp_root);
            return Err(Box::new(failed_event(
                sequence,
                &id,
                started,
                TestStatus::Crashed,
                format!("failed creating IPC socketpair: {error}"),
            )));
        }
    };

    let mut stdout_fds = [-1_i32; 2];
    if unsafe { libc::pipe(stdout_fds.as_mut_ptr()) } != 0 {
        let err = std::io::Error::last_os_error();
        let _ = fs::remove_dir_all(&temp_root);
        return Err(Box::new(failed_event(
            sequence,
            &id,
            started,
            TestStatus::Crashed,
            format!("failed creating stdout pipe: {err}"),
        )));
    }

    let mut stderr_fds = [-1_i32; 2];
    if unsafe { libc::pipe(stderr_fds.as_mut_ptr()) } != 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::close(stdout_fds[0]);
            libc::close(stdout_fds[1]);
        }
        let _ = fs::remove_dir_all(&temp_root);
        return Err(Box::new(failed_event(
            sequence,
            &id,
            started,
            TestStatus::Crashed,
            format!("failed creating stderr pipe: {err}"),
        )));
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
        return Err(Box::new(failed_event(
            sequence,
            &id,
            started,
            TestStatus::Crashed,
            format!("failed forking test child: {err}"),
        )));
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
    set_fd_nonblocking(parent_stream.as_raw_fd());
    set_fd_nonblocking(stdout_fds[0]);
    set_fd_nonblocking(stderr_fds[0]);
    let stdout_file = unsafe { fs::File::from_raw_fd(stdout_fds[0]) };
    let stderr_file = unsafe { fs::File::from_raw_fd(stderr_fds[0]) };

    Ok(ActiveForkedChild {
        sequence,
        id,
        pid,
        started,
        deadline: started + timeout,
        temp_root,
        ipc_stream: Some(parent_stream),
        ipc_buf: Vec::new(),
        ipc_truncated: false,
        stdout_file: Some(stdout_file),
        stdout_buf: Vec::new(),
        stdout_truncated: false,
        stderr_file: Some(stderr_file),
        stderr_buf: Vec::new(),
        stderr_truncated: false,
        wait_outcome: None,
        exited_at: None,
    })
}

/// Runs a batch of pre-compiled test cases using Copy-on-Write `fork()` with
/// up to `max_jobs` concurrent child processes, driven purely on the caller's
/// single thread via non-blocking `poll()` (never spawning threads before `fork()`).
#[cfg(unix)]
pub(crate) fn run_forked_cases_parallel<F>(
    cases: Vec<(u64, String, F)>,
    timeout: Duration,
    max_jobs: usize,
    mut on_event: impl FnMut(&TestEventV1),
    mut on_heartbeat: impl FnMut(),
) -> Vec<TestEventV1>
where
    F: FnOnce(std::path::PathBuf) -> i32,
{
    use std::collections::VecDeque;
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::ExitStatusExt;

    let system_limit = thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        .saturating_mul(2)
        .clamp(1, 64);
    let concurrency = max_jobs.max(1).min(system_limit);
    let total = cases.len();
    let mut pending: VecDeque<(u64, String, F)> = cases.into();
    let mut active: Vec<ActiveForkedChild> = Vec::with_capacity(concurrency.min(total));
    let mut finished: Vec<TestEventV1> = Vec::with_capacity(total);
    let mut last_heartbeat = Instant::now();

    while !pending.is_empty() || !active.is_empty() {
        while active.len() < concurrency && !CANCELLED.load(Ordering::Acquire) {
            let Some((sequence, id, child_exec)) = pending.pop_front() else {
                break;
            };
            match spawn_forked_child(sequence, id, timeout, child_exec) {
                Ok(child) => active.push(child),
                Err(event) => {
                    on_event(&event);
                    finished.push(*event);
                }
            }
        }
        if CANCELLED.load(Ordering::Acquire) {
            pending.clear();
        }
        if active.is_empty() {
            break;
        }

        let mut pollfds: Vec<libc::pollfd> = Vec::with_capacity(active.len() * 3);
        for child in &active {
            if let Some(ref ipc) = child.ipc_stream {
                pollfds.push(libc::pollfd {
                    fd: ipc.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            if let Some(ref out) = child.stdout_file {
                pollfds.push(libc::pollfd {
                    fd: out.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
            if let Some(ref err) = child.stderr_file {
                pollfds.push(libc::pollfd {
                    fd: err.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                });
            }
        }
        if !pollfds.is_empty() {
            // SAFETY: `pollfds` points to valid initialized `pollfd` structs.
            unsafe {
                libc::poll(pollfds.as_mut_ptr(), pollfds.len() as libc::nfds_t, 20);
            }
        } else {
            thread::sleep(Duration::from_millis(5));
        }

        let now = Instant::now();
        let cancelled = CANCELLED.load(Ordering::Acquire);
        let mut idx = 0;
        while idx < active.len() {
            active[idx].drain_all();
            if active[idx].wait_outcome.is_none() {
                if cancelled || now >= active[idx].deadline {
                    let pid = active[idx].pid;
                    unsafe { libc::killpg(pid, libc::SIGKILL) };
                    let mut raw_status: libc::c_int = 0;
                    loop {
                        let res = unsafe { libc::waitpid(pid, &mut raw_status, 0) };
                        if res >= 0
                            || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                        {
                            break;
                        }
                    }
                    active[idx].wait_outcome = Some(WaitOutcome::TimedOut);
                    active[idx].exited_at = Some(Instant::now());
                    active[idx].drain_all();
                } else {
                    let mut raw_status: libc::c_int = 0;
                    let res =
                        unsafe { libc::waitpid(active[idx].pid, &mut raw_status, libc::WNOHANG) };
                    if res == active[idx].pid {
                        active[idx].wait_outcome = Some(WaitOutcome::Exited(
                            std::process::ExitStatus::from_raw(raw_status),
                        ));
                        active[idx].exited_at = Some(Instant::now());
                        active[idx].drain_all();
                    } else if res < 0
                        && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                    {
                        active[idx].wait_outcome =
                            Some(WaitOutcome::Exited(std::process::ExitStatus::from_raw(0)));
                        active[idx].exited_at = Some(Instant::now());
                        active[idx].drain_all();
                    }
                }
            }

            let ready = active[idx].wait_outcome.is_some()
                && (active[idx].all_closed()
                    || active[idx]
                        .exited_at
                        .is_some_and(|t| t.elapsed() >= Duration::from_millis(100)));
            if ready {
                let mut child = active.swap_remove(idx);
                child.drain_all();
                let frame_result = if child.ipc_truncated {
                    Err("IPC control frame exceeded maximum permitted size".to_string())
                } else if child.ipc_buf.is_empty() {
                    match child.wait_outcome {
                        Some(WaitOutcome::TimedOut) => {
                            Err("process timed out without IPC frame".to_string())
                        }
                        _ => Err("child exited without sending IPC control frame".to_string()),
                    }
                } else {
                    let mut cursor = std::io::Cursor::new(&child.ipc_buf);
                    read_ipc_frame(&mut cursor, child.sequence, &child.id)
                };
                let _ = fs::remove_dir_all(&child.temp_root);
                let stdout = arandu_codegen::testing::CapturedOutput {
                    bytes: child.stdout_buf,
                    truncated: child.stdout_truncated,
                };
                let stderr = arandu_codegen::testing::CapturedOutput {
                    bytes: child.stderr_buf,
                    truncated: child.stderr_truncated,
                };
                let event = assemble_event(
                    child.sequence,
                    &child.id,
                    child.started,
                    child.wait_outcome.unwrap_or(WaitOutcome::TimedOut),
                    frame_result,
                    stdout,
                    stderr,
                );
                on_event(&event);
                finished.push(event);
            } else {
                idx += 1;
            }
        }

        if last_heartbeat.elapsed() >= Duration::from_secs(1) {
            on_heartbeat();
            last_heartbeat = Instant::now();
        }
    }

    finished.sort_by_key(|e| e.sequence);
    finished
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
        let mut last_error = None;
        for attempt in 0..8 {
            let res = unsafe {
                windows_sys::Win32::Storage::FileSystem::MoveFileExW(
                    src.as_ptr(),
                    dst.as_ptr(),
                    windows_sys::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING
                        | windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH,
                )
            };
            if res != 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            let transient = matches!(error.raw_os_error(), Some(5 | 32 | 33));
            last_error = Some(error);
            if !transient || attempt == 7 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5 << attempt.min(3)));
        }
        let _ = fs::remove_file(&staging);
        Err(format!(
            "replace {}: {}",
            path.display(),
            last_error.unwrap_or_else(|| std::io::Error::other("MoveFileExW failed"))
        ))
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
