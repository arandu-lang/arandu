//! Where a project's daemon listens and who may talk to it (HOT.3), on Unix.
//! `endpoint_windows.rs` gives the same interface over named pipes.
//!
//! The socket lives in a directory only the current user can enter:
//! `$XDG_RUNTIME_DIR/arandu`, or `/tmp/arandu-$UID` when there is no runtime
//! directory. A directory that is a symlink, belongs to another user or is
//! open to others is refused rather than repaired, and every connection is
//! checked against the peer's credentials.

use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A connection between a client and its daemon.
pub type Connection = UnixStream;

/// `sun_path` holds 108 bytes on Linux and 104 on macOS, the terminator
/// included.
const MAX_SOCKET_PATH: usize = 103;

fn effective_uid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// The private directories for this user's daemon sockets, preferred first:
/// the runtime directory, then the temporary one.
fn socket_dirs() -> Vec<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && private_dir(path).is_ok())
        .map(|runtime| runtime.join("arandu"));
    let temporary = std::env::temp_dir().join(format!("arandu-{}", effective_uid()));
    runtime.into_iter().chain([temporary]).collect()
}

/// A private directory for this user's daemon sockets.
#[cfg(test)]
fn socket_dir() -> io::Result<PathBuf> {
    let dir = socket_dirs()
        .into_iter()
        .next()
        .ok_or_else(|| io::Error::other("no socket directory"))?;
    ensure_private(&dir)?;
    Ok(dir)
}

fn ensure_private(dir: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    private_dir(dir)
}

/// The directory exists, is not a symlink, belongs to this user and no one
/// else may enter it.
fn private_dir(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    let refuse = |reason: &str| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{}: {reason}", path.display()),
        ))
    };
    if !metadata.is_dir() {
        return refuse("not a directory");
    }
    if metadata.uid() != effective_uid() {
        return refuse("owned by another user");
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        return refuse("accessible to other users");
    }
    Ok(())
}

/// The socket of the daemon serving `root`. One per project, whatever the
/// toolchain: a client of another toolchain reaches the running daemon and
/// the handshake replaces it.
pub fn socket_path(root: &Path) -> io::Result<PathBuf> {
    socket_path_with_prefix(root, b"arandu-daemon-endpoint/v1\0", "")
}

/// The socket of the warm test daemon serving `root`.
pub fn test_socket_path(root: &Path) -> io::Result<PathBuf> {
    socket_path_with_prefix(root, b"arandu-test-daemon-endpoint/v1\0", "test-")
}

fn socket_path_with_prefix(root: &Path, domain: &[u8], file_prefix: &str) -> io::Result<PathBuf> {
    let mut key = blake3::Hasher::new();
    key.update(domain);
    key.update(root.as_os_str().as_encoded_bytes());
    let name = format!("{file_prefix}{}.sock", &key.finalize().to_hex()[..32]);
    // A runtime directory too deep for `sun_path` gives way to the shorter
    // temporary one.
    for dir in socket_dirs() {
        let path = dir.join(&name);
        if path.as_os_str().len() <= MAX_SOCKET_PATH && ensure_private(&dir).is_ok() {
            return Ok(path);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "no private socket directory fits sun_path",
    ))
}

/// Whether a daemon still listens at `socket`: a stopping daemon removes it
/// once it stops accepting.
pub fn listening(socket: &Path) -> bool {
    socket.exists()
}

pub fn connect(socket: &Path) -> io::Result<Connection> {
    UnixStream::connect(socket)
}

/// The daemon's socket, bound only by the holder of the project's daemon
/// lock. Dropping it removes the socket unless another daemon replaced it.
pub struct Listener {
    listener: UnixListener,
    socket: PathBuf,
    bound: Option<u64>,
}

impl Listener {
    pub fn bind(socket: &Path) -> io::Result<Self> {
        // The lock proves no daemon listens on a leftover socket.
        let _ = fs::remove_file(socket);
        let listener = UnixListener::bind(socket)?;
        fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            socket: socket.to_path_buf(),
            bound: socket_inode(socket),
        })
    }

    /// A waiting client, or `WouldBlock` when none is.
    pub fn accept(&mut self) -> io::Result<Connection> {
        let (stream, _) = self.listener.accept()?;
        stream.set_nonblocking(false)?;
        Ok(stream)
    }

    /// Blocks until a client connects, `woken` is woken or `timeout` passes.
    pub fn wait(&self, woken: &Woken, timeout: Duration) {
        use std::os::fd::AsRawFd;
        let mut fds = [self.listener.as_raw_fd(), woken.0.as_raw_fd()].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        let timeout = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: `fds` is a valid array of `pollfd` of the length passed.
        unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if socket_inode(&self.socket) == self.bound {
            let _ = fs::remove_file(&self.socket);
        }
    }
}

fn socket_inode(path: &Path) -> Option<u64> {
    fs::symlink_metadata(path)
        .ok()
        .map(|metadata| metadata.ino())
}

/// Wakes a [`Listener::wait`] on its [`Woken`] from another thread.
pub struct Wake(UnixStream);

pub struct Woken(UnixStream);

impl Wake {
    pub fn wake(&self) {
        let _ = (&self.0).write(&[0]);
    }
}

pub fn waker() -> io::Result<(Wake, Woken)> {
    let (wake, woken) = UnixStream::pair()?;
    wake.set_nonblocking(true)?;
    Ok((Wake(wake), Woken(woken)))
}

/// Whether the process at the other end runs as this user.
pub fn peer_is_owner(stream: &UnixStream) -> bool {
    peer_uid(stream).is_some_and(|uid| uid == effective_uid())
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;

    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `credentials` and `length` describe a writable `ucred` buffer of
    // the size the call expects, and the descriptor is a live socket.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &raw mut length,
        )
    };
    (result == 0 && length as usize == std::mem::size_of::<libc::ucred>())
        .then_some(credentials.uid)
}

#[cfg(not(target_os = "linux"))]
fn peer_uid(stream: &UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;

    let mut uid = 0;
    let mut gid = 0;
    // SAFETY: both out-parameters are valid for writes and the descriptor is
    // a live connected socket.
    let result = unsafe { libc::getpeereid(stream.as_raw_fd(), &raw mut uid, &raw mut gid) };
    (result == 0).then_some(uid)
}

/// A spawned daemon process handle.
pub struct SpawnedDaemon {
    child: std::process::Child,
}

impl SpawnedDaemon {
    pub fn has_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    pub fn detach(mut self) {
        // Reap the daemon if it exits later; it is not our child to wait for
        // in the meantime.
        std::thread::spawn(move || self.child.wait());
    }
}

/// Spawns `executable __daemon <root> <socket>` detached from the terminal's
/// process group with stdio redirected to `/dev/null`.
pub fn spawn_daemon(executable: &Path, root: &Path, socket: &Path) -> io::Result<SpawnedDaemon> {
    spawn_service_daemon(executable, "__daemon", root, socket)
}

/// Spawns `executable __test-daemon <root> <socket>` detached from the terminal's
/// process group with stdio redirected to `/dev/null`.
pub fn spawn_test_daemon(
    executable: &Path,
    root: &Path,
    socket: &Path,
) -> io::Result<SpawnedDaemon> {
    spawn_service_daemon(executable, "__test-daemon", root, socket)
}

fn spawn_service_daemon(
    executable: &Path,
    subcommand: &str,
    root: &Path,
    socket: &Path,
) -> io::Result<SpawnedDaemon> {
    let mut command = std::process::Command::new(executable);
    command
        .arg(subcommand)
        .arg(root)
        .arg(socket)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // Out of the terminal's process group: Ctrl-C on a build does not end
    // the daemon other builds share.
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    Ok(SpawnedDaemon {
        child: command.spawn()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_socket_directory_is_private_and_a_public_one_is_refused() {
        let dir = socket_dir().unwrap();
        let mode = fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{}", dir.display());

        let public = std::env::temp_dir().join(format!("arandu-public-{}", std::process::id()));
        fs::create_dir_all(&public).unwrap();
        fs::set_permissions(&public, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(private_dir(&public).is_err());
        let link = public.with_extension("link");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(private_dir(&link).is_err(), "a symlink is never trusted");
        let _ = fs::remove_file(&link);
        let _ = fs::remove_dir(&public);
    }

    #[test]
    fn a_connected_peer_of_this_process_is_its_owner() {
        let (left, _right) = UnixStream::pair().unwrap();
        assert!(peer_is_owner(&left));
    }

    #[test]
    fn socket_names_depend_on_the_project_root() {
        let a = socket_path(Path::new("/p")).unwrap();
        assert_ne!(a, socket_path(Path::new("/q")).unwrap());
        assert_eq!(a, socket_path(Path::new("/p")).unwrap());
    }
}
