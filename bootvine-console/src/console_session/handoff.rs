// The initrd owns the VT for the whole boot. Only the manager feed moves.
use std::{
    env, fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use bootvine_screen::{
    boot_model::{BootChange, ConsolePrompt},
    phases::{console_handover::DisplayManager, viewer_succession::ConsoleSuccessor},
    screen_components::{
        console_claim::ConsoleMessage,
        password_request::{PasswordAnswer, PasswordRequest},
        prompt::PromptMessage,
        screen_application::Message,
        watch_progress::StatusRelease,
    },
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    time::timeout,
};
use tracing::info;
use zeroize::Zeroizing;

pub(super) const RESTORE: &str = "/run/bootvine/restore-after-timeout";
pub(super) const SOCKET: &str = "/run/bootvine/takeover.sock";
const REQUEST: &[u8] = b"BOOTVINE/2 PROXY";
const ACCEPTED: &[u8] = b"ACCEPTED";
const HOST_WAIT: Duration = Duration::from_secs(12);
const IO_WAIT: Duration = Duration::from_secs(2);

pub(super) fn initrd() -> bool {
    env::var("BOOTVINE_HANDOFF").as_deref() == Ok("initrd")
}

pub(super) fn host() -> bool {
    env::var("BOOTVINE_HANDOFF").as_deref() == Ok("host")
        && !Path::new("/etc/initrd-release").exists()
}

// Close the switch phase at the first snapshot. Keep the boot clock even if
// StartupFinished raced the initial job query. Preserve job timestamps.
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
        info!("animating the root switch until the host systemd proxy is ready");
        timeout(HOST_WAIT, async {
            loop {
                let (mut peer, _) = self.0.accept().await?;
                if peer.peer_cred()?.uid() == 0
                    && matches!(
                        timeout(IO_WAIT, expect(&mut peer, REQUEST)).await,
                        Ok(Ok(()))
                    )
                {
                    timeout(IO_WAIT, peer.write_all(ACCEPTED)).await??;
                    info!("connected to host systemd proxy");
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

pub(super) async fn connect() -> io::Result<Option<UnixStream>> {
    timeout(IO_WAIT, async {
        let mut peer = match UnixStream::connect(SOCKET).await {
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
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
        expect(&mut peer, ACCEPTED).await?;
        info!("serving initrd viewer");
        Ok(Some(peer))
    })
    .await?
}

#[derive(Serialize, Deserialize)]
pub(super) enum Request {
    Answer(PathBuf, PasswordAnswer),
    Successor,
    Display,
    Finish(StatusRelease),
}

#[derive(Serialize, Deserialize)]
pub(super) enum Event {
    Boot(Vec<BootChange>),
    Passwords(Vec<PasswordRequest>),
    Prompt(ConsolePrompt),
    Delivered(PathBuf, bool),
    Successor(ConsoleSuccessor),
    Display(DisplayManager),
}

impl From<Event> for Message {
    fn from(event: Event) -> Self {
        match event {
            Event::Boot(batch) => Self::Boot(batch),
            Event::Passwords(list) => Self::PasswordRequestsListed(list),
            Event::Prompt(prompt) => Self::Console(ConsoleMessage::PromptChanged(prompt)),
            Event::Delivered(file, true) => Self::Prompt(PromptMessage::AnswerDelivered(file)),
            Event::Delivered(file, false) => Self::Prompt(PromptMessage::AnswerUndelivered(file)),
            Event::Successor(answer) => Self::ConsoleSuccessorAnswered(answer),
            Event::Display(answer) => Self::DisplayManagerAnswered(answer),
        }
    }
}

// Bound allocations and stalled transfers. Idle boots may legitimately wait
// indefinitely for user input, so only time out after a frame has started.
const MAX_FRAME: usize = 16 * 1024 * 1024;

pub(super) async fn send<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    value: &T,
) -> io::Result<()> {
    let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| io::ErrorKind::InvalidData)?);
    if bytes.len() > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let length = u32::try_from(bytes.len()).map_err(|_| io::ErrorKind::InvalidData)?;
    timeout(IO_WAIT, async {
        writer.write_u32(length).await?;
        writer.write_all(&bytes).await
    })
    .await?
}

pub(super) async fn receive<T: DeserializeOwned>(
    reader: &mut (impl AsyncRead + Unpin),
) -> io::Result<T> {
    let mut header = [0; 4];
    reader.read_exact(&mut header[..1]).await?;
    timeout(IO_WAIT, async {
        reader.read_exact(&mut header[1..]).await?;
        let length = u32::from_be_bytes(header) as usize;
        if length > MAX_FRAME {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = Zeroizing::new(vec![0; length]);
        reader.read_exact(&mut bytes).await?;
        serde_json::from_slice(&bytes).map_err(|_| io::ErrorKind::InvalidData.into())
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
    fn request_precedes_acceptance_and_invalid_frames_fail_closed() {
        crate::console_session::saved_console_state::console_runtime()
            .unwrap()
            .block_on(async {
                let (mut old, mut new) = UnixStream::pair().unwrap();
                join(
                    async {
                        expect(&mut old, REQUEST).await.unwrap();
                        old.write_all(ACCEPTED).await.unwrap();
                    },
                    async {
                        new.write_all(REQUEST).await.unwrap();
                        expect(&mut new, ACCEPTED).await.unwrap();
                    },
                )
                .await;
                let (mut a, mut b) = UnixStream::pair().unwrap();
                a.write_all(b"BADFRAME").await.unwrap();
                assert_eq!(
                    expect(&mut b, ACCEPTED).await.unwrap_err().kind(),
                    io::ErrorKind::InvalidData
                );
                drop(a);
                assert_eq!(
                    expect(&mut b, ACCEPTED).await.unwrap_err().kind(),
                    io::ErrorKind::UnexpectedEof
                );
            });
    }

    #[test]
    fn bidirectional_stream_keeps_batch_boundaries_and_password_replies() {
        crate::console_session::saved_console_state::console_runtime().unwrap().block_on(async {
            let (mut viewer, mut host) = UnixStream::pair().unwrap();
            let changes = vec![BootChange::ManagerConnected { at: Duration::from_millis(3123) },
                BootChange::SetRoot("default.target".into()), BootChange::BootFinished];
            send(&mut host, &Event::Boot(changes.clone())).await.unwrap();
            send(&mut host, &Event::Passwords(Vec::new())).await.unwrap();
            assert!(matches!(receive::<Event>(&mut viewer).await.unwrap(), Event::Boot(batch) if batch == changes));
            assert!(matches!(receive::<Event>(&mut viewer).await.unwrap(), Event::Passwords(list) if list.is_empty()));
            let file = PathBuf::from("/run/systemd/ask-password/ask.test");
            let answer = PasswordAnswer { socket: "/run/systemd/ask-password/sck.test".into(), passphrase: "sample-密码".into() };
            send(&mut viewer, &Request::Answer(file.clone(), answer.clone())).await.unwrap();
            assert!(matches!(receive::<Request>(&mut host).await.unwrap(), Request::Answer(path, reply) if path == file && reply == answer));
            send(&mut viewer, &Request::Finish(StatusRelease::Immediately)).await.unwrap();
            assert!(matches!(receive::<Request>(&mut host).await.unwrap(), Request::Finish(StatusRelease::Immediately)));
        });
    }

    #[test]
    fn rejects_oversized_malformed_and_truncated_frames() {
        crate::console_session::saved_console_state::console_runtime()
            .unwrap()
            .block_on(async {
                for (bytes, kind) in [
                    (&[255, 255, 255, 255][..], io::ErrorKind::InvalidData),
                    (&[0, 0, 0, 1, b'?'][..], io::ErrorKind::InvalidData),
                    (&[0, 0, 0, 2, b'{'][..], io::ErrorKind::UnexpectedEof),
                    (&[][..], io::ErrorKind::UnexpectedEof),
                ] {
                    assert_eq!(
                        receive::<Event>(&mut &bytes[..])
                            .await
                            .err()
                            .unwrap()
                            .kind(),
                        kind
                    );
                }
            });
    }
}
