//! Owning a socket path safely, and trusting only peers of our own user.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::time::timeout;

use crate::report::{IoFailure, PeerProblem};
use crate::transport::TransportError;

fn euid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Checks the socket's immediate directory: a real directory, owned by the effective uid, mode
/// exactly 0700. Its ancestors must be trusted by the caller; this is no sandbox against
/// processes of the same uid.
pub fn check_socket_path(socket: &Path) -> Result<(), TransportError> {
    let dir = socket
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let meta = std::fs::symlink_metadata(dir).map_err(|_| TransportError::UnsafeDirectory(dir.to_owned()))?;
    if !meta.is_dir() || meta.permissions().mode() & 0o777 != 0o700 || meta.uid() != euid() {
        return Err(TransportError::UnsafeDirectory(dir.to_owned()));
    }
    Ok(())
}

/// The peer runs as our effective uid.
pub(crate) fn check_peer(stream: &UnixStream) -> Result<(), PeerProblem> {
    let cred = stream
        .peer_cred()
        .map_err(|e| PeerProblem::CredentialsUnavailable(IoFailure::from(&e)))?;
    if cred.uid() == euid() {
        Ok(())
    } else {
        Err(PeerProblem::WrongUid { uid: cred.uid() })
    }
}

/// A bound socket and its lock. Dropping it removes the socket, if it is still ours.
// The lock inode is deliberately retained across restarts. Unlinking it would let two owners
// lock different inodes. The private directory protects both files from other uids.
pub(crate) struct BoundSocket {
    path: PathBuf,
    identity: (u64, u64),
    _lock: File,
}

impl BoundSocket {
    /// Takes the lock beside `path`, replaces a stale socket (one that refuses connections),
    /// and binds with mode 0600. `probe` bounds the connection attempt that tells a stale socket
    /// from a live one.
    pub(crate) async fn bind(path: PathBuf, probe: Duration) -> Result<(Self, UnixListener), TransportError> {
        check_socket_path(&path)?;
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
        if !meta.is_file() || meta.uid() != euid() {
            return Err(TransportError::Io(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe socket lock",
            )));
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
                match timeout(probe, UnixStream::connect(&path)).await {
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
        std::fs::set_permissions(&bound.path, std::fs::Permissions::from_mode(0o600))
            .map_err(TransportError::Io)?;
        Ok((bound, listener))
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

    const PROBE: Duration = Duration::from_secs(2);

    #[tokio::test]
    async fn socket_lock_blocks_competitors_and_reclaims_stale_socket() {
        let dir = directory();
        let path = socket_path(dir.path(), "session.sock");
        let (bound, listener) = BoundSocket::bind(path.clone(), PROBE).await.unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(matches!(
            BoundSocket::bind(path.clone(), PROBE).await,
            Err(TransportError::AlreadyRunning(_))
        ));
        let client = UnixStream::connect(&path).await.unwrap();
        assert_eq!(check_peer(&client), Ok(()));
        drop((client, listener, bound));
        assert!(!path.exists());
        let stale = std::os::unix::net::UnixListener::bind(&path).unwrap();
        drop(stale);
        let (bound, listener) = BoundSocket::bind(path.clone(), PROBE).await.unwrap();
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
        assert!(matches!(
            BoundSocket::bind(path.clone(), PROBE).await,
            Err(TransportError::NotASocket(_))
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep me");
        std::fs::remove_file(&path).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        assert!(matches!(
            BoundSocket::bind(path.clone(), PROBE).await,
            Err(TransportError::AlreadyRunning(_))
        ));
        drop(listener);
    }
}
