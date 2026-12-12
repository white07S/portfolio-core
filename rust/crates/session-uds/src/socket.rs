//! Owning a socket path safely, and trusting only peers of the one expected user.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use tokio::net::{UnixListener, UnixStream};
use tokio::time::timeout;

use crate::config::TransportConfig;
use crate::report::{IoFailure, PeerProblem};
use crate::transport::TransportError;

fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// The one uid this end trusts: the configured peer, or else its own as it is now. Asked for
/// each connection, since a process may change its effective uid.
pub(crate) fn expected_peer(transport: &TransportConfig) -> u32 {
    transport.peer_uid().unwrap_or_else(euid)
}

/// Checks the socket's immediate directory for the same-user default: a real directory, owned
/// by the effective uid, mode exactly 0700. Its ancestors must be trusted by the caller; this is
/// no sandbox against processes of the same uid. An acceptor with a socket group instead
/// requires that group and mode 02710.
pub fn check_socket_path(socket: &Path) -> Result<(), TransportError> {
    check_directory(socket, None)
}

/// Checks the socket group and immediate directory as [`accept`](crate::accept) does before
/// binding, without creating a socket or lock. Call this at startup if binding happens later.
/// For the same user, the directory must pass [`check_socket_path`] and the socket group
/// must be unset. For another user, the directory must belong to the acceptor and the
/// configured socket group and have mode 02710. The caller must trust its ancestors.
pub fn check_acceptor_socket_path(socket: &Path, transport: &TransportConfig) -> Result<(), TransportError> {
    let group = transport.socket_group();
    match (expected_peer(transport) != euid(), group) {
        (true, None) => Err(TransportError::SocketGroupRequired),
        (false, Some(_)) => Err(TransportError::SocketGroupNotUsed),
        (true, Some(_)) | (false, None) => check_directory(socket, group),
    }
}

/// With a `group`, the directory also has that gid and lets the group traverse it, nothing
/// more; setgid gives what is created inside it the same group.
fn check_directory(socket: &Path, group: Option<u32>) -> Result<(), TransportError> {
    let dir = socket
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let meta = std::fs::symlink_metadata(dir).map_err(|_| TransportError::UnsafeDirectory(dir.to_owned()))?;
    let mode = meta.permissions().mode();
    let private_enough = match group {
        None => mode & 0o777 == 0o700,
        Some(gid) => mode & 0o7777 == 0o2710 && meta.gid() == gid,
    };
    if !meta.is_dir() || meta.uid() != euid() || !private_enough {
        return Err(TransportError::UnsafeDirectory(dir.to_owned()));
    }
    Ok(())
}

/// The peer runs as `expected`, by the kernel's account of it.
pub(crate) fn check_peer(stream: &UnixStream, expected: u32) -> Result<(), PeerProblem> {
    admit(stream.peer_cred().map(|cred| cred.uid()), expected)
}

/// Refuses a peer whose uid could not be read, or is not the expected one.
fn admit(peer_uid: io::Result<u32>, expected: u32) -> Result<(), PeerProblem> {
    let uid = peer_uid.map_err(|e| PeerProblem::CredentialsUnavailable(IoFailure::from(&e)))?;
    if uid == expected {
        Ok(())
    } else {
        Err(PeerProblem::WrongUid { uid })
    }
}

fn denied(what: &'static str) -> TransportError {
    TransportError::Io(io::Error::new(io::ErrorKind::PermissionDenied, what))
}

/// A bound socket and its lock. Dropping it removes the socket, if it is still ours.
// The lock inode is deliberately retained across restarts. Unlinking it would let two owners
// lock different inodes. Only the directory's owner can replace either file.
pub(crate) struct BoundSocket {
    path: PathBuf,
    identity: (u64, u64),
    _lock: File,
}

impl BoundSocket {
    /// Takes the lock beside `path`, replaces a stale socket (one that refuses connections),
    /// and binds with mode 0600 by default or mode 0660 with the configured socket group.
    pub(crate) async fn bind(
        path: PathBuf,
        transport: &TransportConfig,
    ) -> Result<(Self, UnixListener), TransportError> {
        check_acceptor_socket_path(&path, transport)?;
        let group = transport.socket_group();
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(lock_path)
            .map_err(TransportError::Io)?;
        let meta = lock.metadata().map_err(TransportError::Io)?;
        // With a group the directory can be traversed, so the lock must itself be exactly 0600.
        let exposed = group.is_some() && meta.permissions().mode() & 0o7777 != 0o600;
        if !meta.is_file() || meta.uid() != euid() || exposed {
            return Err(denied("unsafe socket lock"));
        }
        lock.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => TransportError::AlreadyRunning(path.clone()),
            std::fs::TryLockError::Error(e) => TransportError::Io(e),
        })?;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta.file_type().is_socket() || meta.uid() != euid() {
                    return Err(TransportError::NotASocket(path));
                }
                match timeout(transport.io_timeout(), UnixStream::connect(&path)).await {
                    Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => {
                        std::fs::remove_file(&path).map_err(TransportError::Io)?;
                    }
                    Ok(Err(e)) => return Err(TransportError::Io(e)),
                    Ok(Ok(_)) | Err(_) => return Err(TransportError::AlreadyRunning(path)),
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(TransportError::Io(e)),
        }
        let listener = UnixListener::bind(&path).map_err(TransportError::Io)?;
        let meta = std::fs::symlink_metadata(&path).map_err(TransportError::Io)?;
        let bound = Self {
            path,
            identity: (meta.dev(), meta.ino()),
            _lock: lock,
        };
        bound.restrict(group)?;
        Ok((bound, listener))
    }

    /// Gives the socket its group and mode, and with a group verifies both before anyone is
    /// served.
    fn restrict(&self, group: Option<u32>) -> Result<(), TransportError> {
        let mode = if group.is_some() { 0o660 } else { 0o600 };
        if group.is_some() {
            std::os::unix::fs::lchown(&self.path, None, group).map_err(TransportError::Io)?;
        }
        std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(mode))
            .map_err(TransportError::Io)?;
        if let Some(gid) = group {
            let meta = std::fs::symlink_metadata(&self.path).map_err(TransportError::Io)?;
            if (meta.dev(), meta.ino()) != self.identity
                || meta.permissions().mode() & 0o777 != mode
                || meta.gid() != gid
            {
                return Err(denied("unsafe socket permissions"));
            }
        }
        Ok(())
    }
}

impl Drop for BoundSocket {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.path).is_ok_and(|m| (m.dev(), m.ino()) == self.identity) {
            // Nothing to report to from a destructor; a leftover socket is reclaimed as stale
            // by the next bind.
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{directory, socket_path};

    #[tokio::test]
    async fn socket_lock_blocks_competitors_and_reclaims_stale_socket() {
        let dir = directory();
        let path = socket_path(dir.path(), "session.sock");
        let transport = TransportConfig::default();
        let (bound, listener) = BoundSocket::bind(path.clone(), &transport).await.unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(matches!(
            BoundSocket::bind(path.clone(), &transport).await,
            Err(TransportError::AlreadyRunning(_))
        ));
        let client = UnixStream::connect(&path).await.unwrap();
        assert_eq!(check_peer(&client, euid()), Ok(()));
        drop((client, listener, bound));
        assert!(!path.exists());
        let stale = std::os::unix::net::UnixListener::bind(&path).unwrap();
        drop(stale);
        let (bound, listener) = BoundSocket::bind(path.clone(), &transport).await.unwrap();
        drop((listener, bound));
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn refuses_unsafe_directory_regular_file_and_live_unlocked_socket() {
        let dir = directory();
        let path = socket_path(dir.path(), "session.sock");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            check_socket_path(&path),
            Err(TransportError::UnsafeDirectory(_))
        ));
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&path, "keep me").unwrap();
        let transport = TransportConfig::default();
        assert!(matches!(
            BoundSocket::bind(path.clone(), &transport).await,
            Err(TransportError::NotASocket(_))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep me");
        std::fs::remove_file(&path).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        assert!(matches!(
            BoundSocket::bind(path.clone(), &transport).await,
            Err(TransportError::AlreadyRunning(_))
        ));
        drop(listener);
    }

    #[test]
    fn a_peer_without_credentials_or_of_another_user_is_refused() {
        let unavailable = io::Error::from(io::ErrorKind::NotConnected);
        assert_eq!(
            admit(Err(unavailable), 7),
            Err(PeerProblem::CredentialsUnavailable(IoFailure {
                kind: io::ErrorKind::NotConnected,
                os_code: None,
            }))
        );
        assert_eq!(admit(Ok(8), 7), Err(PeerProblem::WrongUid { uid: 8 }));
        assert_eq!(admit(Ok(7), 7), Ok(()));
    }
}
