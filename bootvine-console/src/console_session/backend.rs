use std::{io, pin::pin, time::Duration};

use bootvine_screen::{
    boot_model::{Phase, RootRequest, Scope},
    screen_components::{password_request::PasswordRequest, watch_progress::StatusRelease},
};
use bootvine_service_manager::{
    console_session_error::ConsoleSessionError, monotonic_clock::monotonic_now,
    service_manager::ServiceManager,
};
use futures::{StreamExt, stream};
use tokio::{net::UnixStream, time::timeout};
use tracing::{info, warn};

use super::handoff::{Event, Request, align_snapshot, receive, send};

const SNAPSHOT_WAIT: Duration = Duration::from_secs(10);

enum Input {
    Event(Event),
    Request(Request),
}

pub(super) async fn serve<Manager: ServiceManager>(
    manager: Manager,
    peer: UnixStream,
    target: RootRequest,
) -> Result<StatusRelease, Manager::ManagerError> {
    let (reader, mut writer) = peer.into_split();
    let mut changes =
        pin!(manager.boot_changes(Phase::StageTwoModuleLoading, Scope::System, target));
    let mut first = timeout(SNAPSHOT_WAIT, changes.next())
        .await
        .map_err(|_| {
            ConsoleSessionError::from(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out waiting for the host boot snapshot",
            ))
        })?
        .ok_or_else(|| {
            ConsoleSessionError::from(io::Error::other(
                "host feed ended before the first snapshot",
            ))
        })??;
    align_snapshot(&mut first, monotonic_now());
    send(&mut writer, &Event::Boot(first))
        .await
        .map_err(ConsoleSessionError::from)?;

    let boot = changes.map(|batch| batch.map(Event::Boot));
    let passwords = manager
        .password_requests()
        .map(|list| list.map(Event::Passwords));
    let prompts = manager
        .console_prompts()
        .map(|prompt| prompt.map(Event::Prompt));
    let events = stream::select(boot, stream::select(passwords, prompts))
        .map(|event| event.map(Input::Event));
    // The stream retains the current frame read when a manager event arrives.
    let requests = stream::unfold(reader, |mut reader| async move {
        let request = receive(&mut reader)
            .await
            .map(Input::Request)
            .map_err(ConsoleSessionError::from)
            .map_err(Manager::ManagerError::from);
        Some((request, reader))
    });
    let mut inputs = pin!(stream::select(events, requests));
    let mut listed: Vec<PasswordRequest> = Vec::new();
    loop {
        let input = inputs
            .next()
            .await
            .expect("the request stream reports EOF as an error")?;
        let event = match input {
            Input::Event(event) => event,
            Input::Request(Request::Answer(file, answer)) => {
                let valid = listed
                    .iter()
                    .any(|request| request.file == file && request.socket == answer.socket);
                let delivered = if valid {
                    match manager.answer_password(answer).await {
                        Ok(()) => {
                            info!(path = %file.display(), "answered a password prompt");
                            true
                        }
                        Err(error) => {
                            warn!(path = %file.display(), %error, "cannot answer the password prompt");
                            false
                        }
                    }
                } else {
                    warn!(path = %file.display(), "password request is no longer listed");
                    false
                };
                Event::Delivered(file, delivered)
            }
            Input::Request(Request::Successor) => {
                Event::Successor(manager.console_successor().await?)
            }
            Input::Request(Request::Display) => Event::Display(manager.display_manager().await?),
            Input::Request(Request::Finish(release)) => return Ok(release),
        };
        send(&mut writer, &event)
            .await
            .map_err(ConsoleSessionError::from)?;
        if let Event::Passwords(passwords) = event {
            listed = passwords;
        }
    }
}
