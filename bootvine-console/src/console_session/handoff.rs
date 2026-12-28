// The host prepares its systemd subscription before asking the initrd viewer to
// release the VT. The socket is bound before switch-root and lives on /run.
use std::{env, fs, io, os::unix::fs::PermissionsExt, path::Path, time::Duration};

use bootvine_screen::boot_model::BootChange;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::timeout,
};
use tracing::info;

pub(super) const RESTORE: &str = "/run/bootvine/restore-after-timeout";
pub(super) const SOCKET: &str = "/run/bootvine/takeover.sock";
const REQUEST: &[u8] = b"BOOTVINE/1 TAKE";
const RELEASED: &[u8] = b"RELEASED";
const HOST_WAIT: Duration = Duration::from_secs(12);
const IO_WAIT: Duration = Duration::from_secs(2);

pub(super) fn initrd() -> bool {
    env::var("BOOTVINE_HANDOFF").as_deref() == Ok("initrd")
}

pub(super) fn host() -> bool {
    env::var("BOOTVINE_HANDOFF").as_deref() == Ok("host")
        && !Path::new("/etc/initrd-release").exists()
}

// The old viewer kept drawing while this snapshot was being fetched. Close
// its phase at release, and keep the boot clock even if StartupFinished raced
// the initial job query. Job timestamps remain the actual observation times.
pub(super) fn align_snapshot(batch: &mut [BootChange], now: Duration) {
    for change in batch {
        if let BootChange::ManagerConnected { at } = change {
            *at = now;
        } else if let BootChange::SetOrigin(origin) = change {
            *origin = Duration::ZERO;
        }
    }
}

pub(super) struct Listener(UnixListener);

impl Listener {
    pub(super) fn bind() -> io::Result<Self> {
        let listener = Self(UnixListener::bind(SOCKET)?);
        fs::set_permissions(SOCKET, fs::Permissions::from_mode(0o600))?;
        Ok(listener)
    }

    pub(super) async fn wait(&self) -> io::Result<UnixStream> {
        info!("animating the root switch until the host viewer is ready");
        timeout(HOST_WAIT, async {
            loop {
                let (mut peer, _) = self.0.accept().await?;
                if peer.peer_cred()?.uid() == 0
                    && matches!(
                        timeout(IO_WAIT, expect(&mut peer, REQUEST)).await,
                        Ok(Ok(()))
                    )
                {
                    return Ok(peer);
                }
            }
        })
        .await?
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_file(SOCKET) {
            tracing::warn!(%error, "could not remove the takeover socket");
        }
    }
}

async fn expect(peer: &mut UnixStream, token: &[u8]) -> io::Result<()> {
    let mut bytes = vec![0; token.len()];
    peer.read_exact(&mut bytes).await?;
    if bytes == token {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected viewer handoff message",
        ))
    }
}

pub(super) async fn release(mut peer: UnixStream) -> io::Result<()> {
    timeout(IO_WAIT, peer.write_all(RELEASED)).await??;
    info!("released the console to the host viewer");
    Ok(())
}

pub(super) async fn take() -> io::Result<bool> {
    timeout(IO_WAIT, async {
        let mut peer = match UnixStream::connect(SOCKET).await {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(false);
            }
            result => result?,
        };
        if peer.peer_cred()?.uid() != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "non-root initrd viewer",
            ));
        }
        peer.write_all(REQUEST).await?;
        expect(&mut peer, RELEASED).await?;
        info!("received the console from the initrd viewer");
        Ok(true)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::join;

    #[test]
    fn prefetch_does_not_shorten_the_switch_or_restart_elapsed_time() {
        let at = Duration::from_secs(5);
        let now = Duration::from_secs(6);
        let mut batch = [
            BootChange::ManagerConnected { at },
            BootChange::SetOrigin(at),
            BootChange::BootFinished,
        ];
        align_snapshot(&mut batch, now);
        assert_eq!(
            batch,
            [
                BootChange::ManagerConnected { at: now },
                BootChange::SetOrigin(Duration::ZERO),
                BootChange::BootFinished
            ]
        );
    }

    #[test]
    fn request_precedes_release_and_invalid_frames_fail_closed() {
        crate::console_session::saved_console_state::console_runtime()
            .unwrap()
            .block_on(async {
                let (mut old, mut new) = UnixStream::pair().unwrap();
                join(
                    async {
                        expect(&mut old, REQUEST).await.unwrap();
                        release(old).await.unwrap();
                    },
                    async {
                        new.write_all(REQUEST).await.unwrap();
                        expect(&mut new, RELEASED).await.unwrap();
                    },
                )
                .await;
                let (mut a, mut b) = UnixStream::pair().unwrap();
                a.write_all(b"BADFRAME").await.unwrap();
                assert_eq!(
                    expect(&mut b, RELEASED).await.unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
                drop(a);
                assert_eq!(
                    expect(&mut b, RELEASED).await.unwrap_err().kind(),
                    io::ErrorKind::UnexpectedEof
                );
            });
    }
}
