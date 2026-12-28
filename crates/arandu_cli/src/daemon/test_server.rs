//! Single-threaded warm test daemon (Wave 12B).
//!
//! Keeps one Salsa `DatabaseImpl` and per-file JIT cache warm across repeated
//! `arandu test` runs without spawning any background threads, so Copy-on-Write
//! `fork()` in `run_cases_fast_unix` remains strictly single-threaded and
//! POSIX-safe.

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use super::endpoint::{self, Connection};
use super::protocol::{Outcome, Request, Response, read_frame, write_frame};
use super::server::{HEARTBEAT, idle_timeout, resident_bytes, rss_ceiling};
use crate::cli_error::{CliFailure, CliResult, CliSuccess};
use crate::commands::test::{ParsedTestArgs, WarmTestSession, parse_test_args};
use crate::project::ProjectFlags;
use arandu_middle::layout::DataLayout;

#[derive(Clone)]
struct TestSessionKey {
    start: PathBuf,
    flags: ProjectFlags,
    data_layout: DataLayout,
}

impl TestSessionKey {
    fn matches(&self, start: &Path, flags: &ProjectFlags, data_layout: DataLayout) -> bool {
        self.start == start
            && self.data_layout == data_layout
            && self.flags.stdlib_path == flags.stdlib_path
            && self.flags.cache_dir == flags.cache_dir
            && self.flags.warnings_as_errors == flags.warnings_as_errors
            && self.flags.locked == flags.locked
            && self.flags.offline == flags.offline
            && self.flags.target == flags.target
            && self.flags.cpu == flags.cpu
            && self.flags.target_feature == flags.target_feature
            && self.flags.target_selection == flags.target_selection
    }
}

pub fn serve(args: &[String]) -> CliResult {
    let [root, socket] = &args[2..] else {
        return Err(CliFailure::usage(
            "usage: arandu __test-daemon <root> <socket>",
        ));
    };
    let (root, socket) = (PathBuf::from(root), PathBuf::from(socket));
    let lock_path = root.join(".arandu").join("test-daemon.lock");
    let failure = |operation, error: std::io::Error| {
        CliFailure::operational(operation, Some(root.clone()), error.to_string())
    };
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).map_err(|error| failure("create test daemon state", error))?;
    }
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|error| failure("open test daemon lock", error))?;
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while lock.try_lock().is_err() {
        if Instant::now() >= deadline {
            // Another live test daemon already owns this project.
            return Ok(CliSuccess::Done);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let identity = super::identity().map_err(|error| failure("identify toolchain", error))?;
    let socket_matches = endpoint::test_socket_path(&root).ok().as_deref()
        == Some(socket.as_path())
        || fs::canonicalize(&root)
            .ok()
            .and_then(|canon| endpoint::test_socket_path(&canon).ok())
            .as_deref()
            == Some(socket.as_path());
    if !socket_matches {
        return Err(CliFailure::usage(
            "the test daemon socket does not belong to this project",
        ));
    }

    let mut listener =
        endpoint::Listener::bind(&socket).map_err(|error| failure("bind test daemon", error))?;
    let (_wake, woken) =
        endpoint::waker().map_err(|error| failure("create test daemon wake", error))?;
    let idle = idle_timeout();
    let mut last_activity = Instant::now();
    let mut session: Option<(TestSessionKey, WarmTestSession)> = None;

    loop {
        match listener.accept() {
            Ok(stream) => {
                let should_stop = serve_connection(stream, &identity, &mut session);
                last_activity = Instant::now();
                if should_stop || resident_bytes().is_some_and(|bytes| bytes > rss_ceiling()) {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                let idle_for = last_activity.elapsed();
                if idle_for >= idle {
                    break;
                }
                listener.wait(&woken, idle.saturating_sub(idle_for).max(HEARTBEAT));
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    }

    drop(listener);
    drop(session);
    drop(lock);
    Ok(CliSuccess::Done)
}

fn serve_connection(
    mut stream: Connection,
    identity: &str,
    session: &mut Option<(TestSessionKey, WarmTestSession)>,
) -> bool {
    if !endpoint::peer_is_owner(&stream) {
        return false;
    }
    if stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .is_err()
    {
        return false;
    }
    let Ok(request) = read_frame::<Request>(&mut stream) else {
        return false;
    };

    match request {
        Request::Shutdown { identity: client } => client == identity,
        Request::Test {
            identity: client, ..
        } if client != identity => {
            *session = None;
            let _ = write_frame(&mut stream, &Response::Mismatch);
            true
        }
        Request::Build { .. } | Request::Run { .. } => {
            let _ = write_frame(&mut stream, &Response::Unsupported);
            false
        }
        Request::Test {
            cwd, args, style, ..
        } => {
            if std::env::set_current_dir(&cwd).is_err() {
                let _ = write_frame(&mut stream, &Response::Unsupported);
                return false;
            }
            let inv = crate::args::parse_invocation(args);
            if !inv.z_flags.is_empty() || inv.watch || inv.no_daemon || !inv.program_args.is_empty()
            {
                let _ = write_frame(&mut stream, &Response::Unsupported);
                return false;
            }
            let Ok(parsed) = parse_test_args(&inv, &cwd) else {
                let _ = write_frame(&mut stream, &Response::Unsupported);
                return false;
            };
            if parsed.doc_tests || parsed.harness_child {
                let _ = write_frame(&mut stream, &Response::Unsupported);
                return false;
            }

            // Acknowledge acceptance immediately so the client leaves the
            // handshake timeout and switches to EOF-driven wait for long
            // single-threaded compilations.
            if write_frame(&mut stream, &Response::Heartbeat).is_err() {
                return false;
            }
            crate::test_runner::process::CANCELLED
                .store(false, std::sync::atomic::Ordering::Release);

            let conn = Rc::new(RefCell::new(stream));
            let out_conn = Rc::clone(&conn);
            let hb_conn = Rc::clone(&conn);

            let mut stop_after = false;
            let outcome = crate::output::capture(
                move |target, text: &str| {
                    if write_frame(
                        &mut *out_conn.borrow_mut(),
                        &Response::Output {
                            stream: target,
                            text: text.to_owned(),
                        },
                    )
                    .is_err()
                    {
                        crate::test_runner::process::CANCELLED
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                },
                style,
                || {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let mut on_heartbeat = || {
                            if write_frame(&mut *hb_conn.borrow_mut(), &Response::Heartbeat)
                                .is_err()
                            {
                                crate::test_runner::process::CANCELLED
                                    .store(true, std::sync::atomic::Ordering::Release);
                            }
                        };
                        run_test_session(
                            session,
                            &parsed,
                            &inv.project_flags,
                            inv.data_layout,
                            &mut on_heartbeat,
                        )
                    }))
                },
            );
            crate::test_runner::process::CANCELLED
                .store(false, std::sync::atomic::Ordering::Release);

            let result = match outcome {
                Ok(res) => res,
                Err(_) => {
                    *session = None;
                    stop_after = true;
                    Err(CliFailure::operational(
                        "run tests in daemon",
                        None,
                        "test execution panicked; the test daemon restarts on the next run",
                    ))
                }
            };
            let _ = write_frame(
                &mut *conn.borrow_mut(),
                &Response::Done(Outcome::of(&result)),
            );
            stop_after
        }
    }
}

fn run_test_session(
    slot: &mut Option<(TestSessionKey, WarmTestSession)>,
    parsed: &ParsedTestArgs,
    flags: &ProjectFlags,
    data_layout: DataLayout,
    on_heartbeat: &mut dyn FnMut(),
) -> CliResult {
    let needs_open = match slot {
        Some((key, sess)) => {
            !(key.matches(&parsed.start, flags, data_layout)
                && sess.matches(&parsed.start, flags, data_layout))
        }
        None => true,
    };
    if needs_open {
        *slot = None;
        let sess = WarmTestSession::open(&parsed.start, flags.clone(), data_layout)?;
        let key = TestSessionKey {
            start: parsed.start.clone(),
            flags: flags.clone(),
            data_layout,
        };
        *slot = Some((key, sess));
    }
    let Some((_, sess)) = slot.as_mut() else {
        return Err(CliFailure::operational(
            "run tests in daemon",
            None,
            "missing warm test session",
        ));
    };
    sess.run(parsed, flags, on_heartbeat)
}
