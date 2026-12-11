//! The Unix socket the gateway uses to reach the driver.
//!
//! The driver runs as root but the gateway does not, so this differs from
//! OpenShell's same-uid helper: the socket belongs to the gateway's uid,
//! and every connection is checked against it with `SO_PEERCRED`.

use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};

use futures::Stream;
use tokio::net::{UnixListener, UnixStream};

/// Default socket path; the gateway's `socket_path` must match.
pub const DEFAULT_SOCKET_PATH: &str = "/run/openshell-proxmox/driver.sock";

/// Bind the driver socket so that only `gateway_uid` (and root) can connect.
pub fn bind(path: &Path, gateway_uid: u32) -> Result<UnixListener, String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("socket path {} has no parent", path.display()))?;
    let my_uid = rustix::process::geteuid().as_raw();

    std::fs::create_dir_all(parent)
        .map_err(|error| format!("create {}: {error}", parent.display()))?;
    let metadata = std::fs::symlink_metadata(parent)
        .map_err(|error| format!("stat {}: {error}", parent.display()))?;
    if !metadata.file_type().is_dir() || metadata.uid() != my_uid {
        return Err(format!(
            "{} must be a directory owned by uid {my_uid}",
            parent.display()
        ));
    }
    // Others may traverse the directory but not list it.
    set_mode(parent, 0o711)?;

    match std::fs::symlink_metadata(path) {
        Ok(existing) if existing.file_type().is_socket() => std::fs::remove_file(path)
            .map_err(|error| format!("remove stale socket {}: {error}", path.display()))?,
        Ok(_) => return Err(format!("{} exists and is not a socket", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("stat {}: {error}", path.display())),
    }

    let listener =
        UnixListener::bind(path).map_err(|error| format!("bind {}: {error}", path.display()))?;
    set_mode(path, 0o600)?;
    if gateway_uid != my_uid {
        std::os::unix::fs::chown(path, Some(gateway_uid), None)
            .map_err(|error| format!("chown {}: {error}", path.display()))?;
    }
    Ok(listener)
}

fn set_mode(path: &Path, mode: u32) -> Result<(), String> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|error| format!("chmod {}: {error}", path.display()))
}

/// Removes the socket file when dropped.
pub struct SocketCleanup(pub PathBuf);

impl Drop for SocketCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Accepted connections, keeping only peers whose uid is allowed.
pub struct PeerCheckedIncoming {
    listener: UnixListener,
    allowed_uid: u32,
}

impl PeerCheckedIncoming {
    pub fn new(listener: UnixListener, allowed_uid: u32) -> Self {
        Self {
            listener,
            allowed_uid,
        }
    }
}

impl Stream for PeerCheckedIncoming {
    type Item = io::Result<UnixStream>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match this.listener.poll_accept(cx) {
                Poll::Ready(Ok((stream, _))) => match stream.peer_cred() {
                    Ok(peer) if peer.uid() == this.allowed_uid => {
                        return Poll::Ready(Some(Ok(stream)));
                    }
                    Ok(peer) => tracing::warn!(
                        peer_uid = peer.uid(),
                        allowed_uid = this.allowed_uid,
                        "rejected driver socket client"
                    ),
                    Err(error) => tracing::warn!(%error, "cannot identify driver socket client"),
                },
                Poll::Ready(Err(error)) => return Poll::Ready(Some(Err(error))),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn my_uid() -> u32 {
        rustix::process::geteuid().as_raw()
    }

    #[tokio::test]
    async fn binds_a_private_socket_and_admits_the_allowed_uid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run/driver.sock");
        let listener = bind(&path, my_uid()).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let mut incoming = PeerCheckedIncoming::new(listener, my_uid());
        let _client = UnixStream::connect(&path).await.unwrap();
        assert!(incoming.next().await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn rejects_other_uids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("driver.sock");
        let listener = bind(&path, my_uid()).unwrap();
        let mut incoming = PeerCheckedIncoming::new(listener, my_uid().wrapping_add(1));

        let _client = UnixStream::connect(&path).await.unwrap();
        let accepted =
            tokio::time::timeout(std::time::Duration::from_millis(200), incoming.next()).await;
        assert!(accepted.is_err(), "a foreign uid must not be accepted");
    }

    #[test]
    fn refuses_to_replace_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("driver.sock");
        std::fs::write(&path, "not a socket").unwrap();
        let error = bind(&path, my_uid()).unwrap_err();
        assert!(error.contains("not a socket"), "{error}");
    }
}
