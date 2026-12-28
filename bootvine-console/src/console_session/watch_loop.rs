use std::{io, mem, path::Path, pin::pin};

use bootvine_screen::{
    boot_model::{BootProgress, Phase, RootRequest, RunRequest, Scope},
    boot_view::console_palette::ConsoleLook,
    screen_components::{
        component::Component,
        screen_application::Message,
        watch_progress::{StatusRelease, WatchEnding, WatchProgress},
    },
    screen_settings::{color_scheme::Colors, config_file::Timing},
};
use bootvine_service_manager::{
    console_session_error::ConsoleSessionError, monotonic_clock::monotonic_now,
    service_manager::ServiceManager,
};
use futures::{
    future::{Either, select},
    stream,
};
use tracing::{info, warn};

use crate::{
    console_session::{
        handoff,
        live_runtime::{LiveRuntime, LiveSettings, StartedScreen},
        saved_console_state::{console_runtime, save_console_state},
        screen_loop::{draw_screen, run_screen},
        stream_sources::FRAME_INTERVAL,
    },
    phases::{maintenance_shell::print_shell_summary, viewer_succession::record_finished_phases},
};

pub struct Settings {
    pub scope: Scope,
    pub request: RunRequest,
    pub target: RootRequest,
    pub timing: Timing,
    pub colors: Colors,
    pub hosted_look: ConsoleLook,
}

pub fn run<Manager: ServiceManager>(
    service_manager: Manager,
    settings: &Settings,
) -> Result<(), Manager::ManagerError> {
    console_runtime()?.block_on(watch_with(service_manager, settings))
}

async fn watch_with<Manager: ServiceManager>(
    service_manager: Manager,
    settings: &Settings,
) -> Result<(), Manager::ManagerError> {
    let request = settings.request;
    let system_boot = settings.scope == Scope::System && request == RunRequest::Boot;
    if system_boot && handoff::host() {
        save_console_state()?;
        if Path::new(handoff::SOCKET)
            .try_exists()
            .map_err(ConsoleSessionError::from)?
            && let Some(peer) = handoff::connect()
                .await
                .map_err(ConsoleSessionError::from)?
        {
            return service_manager
                .clone()
                .quiet_status_output_during(super::backend::serve(
                    service_manager,
                    peer,
                    settings.target.clone(),
                ))
                .await;
        }
    }
    if system_boot && service_manager.boot_progress().await? == BootProgress::Finished {
        info!("boot already finished, leaving the console alone");
        return Ok(());
    }
    let phase = service_manager.starting_phase(settings.scope, request);
    watch_live_boot(service_manager, settings, phase).await
}

async fn watch_live_boot<Manager: ServiceManager>(
    service_manager: Manager,
    settings: &Settings,
    phase: Phase,
) -> Result<(), Manager::ManagerError> {
    match settings.scope {
        Scope::System => {
            service_manager
                .clone()
                .quiet_status_output_during(watch_on_console(service_manager, settings, phase))
                .await
        }
        Scope::User => watch_on_console(service_manager, settings, phase)
            .await
            .map(drop),
    }
}

async fn watch_on_console<Manager: ServiceManager>(
    service_manager: Manager,
    settings: &Settings,
    phase: Phase,
) -> Result<StatusRelease, Manager::ManagerError> {
    let abandoning_manager = service_manager.clone();
    let listener = if handoff::initrd() && phase == Phase::InitrdModuleLoading {
        // Serialize keyboard access with systemd's console password agent.
        rustix::process::ioctl_tiocsctty(io::stdin())
            .map_err(io::Error::from)
            .map_err(ConsoleSessionError::from)?;
        Some(handoff::Listener::bind().map_err(ConsoleSessionError::from)?)
    } else {
        None
    };
    let changes = service_manager.boot_changes(phase, settings.scope, settings.target.clone());
    let StartedScreen {
        mut runtime,
        mut model,
    } = LiveRuntime::start(
        service_manager,
        LiveSettings {
            scope: settings.scope,
            phase,
            colors: settings.colors,
            timing: settings.timing,
            hosted_look: settings.hosted_look.clone(),
        },
    )?;
    let inputs = runtime.inputs(changes, None)?;
    let mut terminal = ratatui::try_init().map_err(ConsoleSessionError::from)?;
    let mut proxied = false;
    let forget_own_writes = runtime.own_writes_forgetter();
    let mut outcome = run_screen(
        &mut model,
        inputs,
        |command| runtime.perform(command),
        |deadline, asker| abandoning_manager.password_abandoned(deadline, asker),
        monotonic_now,
        forget_own_writes,
        &mut terminal,
    )
    .await;
    if let Some(listener) = listener
        && outcome.is_ok()
        && model.boot_screen.boot_tracker.phase == Phase::RealRootSwitch
        && matches!(model.watch_progress, WatchProgress::Watching)
    {
        // PID 1 runs the cleanup helper in the host domain on failure. Even
        // the timeout path must not try to write printk from kernel_t.
        runtime.defer_kernel_restore();
        let transfer = async {
            let mut wait = pin!(listener.wait());
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            let mut drawn = runtime.own_writes_forgetter();
            let peer = loop {
                let mut stop = pin!(terminate.recv());
                let mut tick = pin!(tokio::time::sleep(FRAME_INTERVAL));
                let wake = select(stop.as_mut(), tick.as_mut());
                match select(wait.as_mut(), wake).await {
                    Either::Left((peer, _)) => break peer?,
                    Either::Right((Either::Left(_), _)) => {
                        return Err(ConsoleSessionError::from(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "viewer stopped during takeover",
                        )));
                    }
                    Either::Right((Either::Right(_), _)) => {
                        let now = monotonic_now();
                        let _ = model.update(Message::Tick, now);
                        draw_screen(&mut model, now, &mut drawn, &mut terminal)?;
                    }
                }
            };
            Ok::<_, ConsoleSessionError>(peer)
        }
        .await;
        match transfer {
            Ok(peer) => {
                proxied = true;
                let (reader, writer) = peer.into_split();
                runtime.use_proxy(writer);
                outcome = async {
                    let inputs = runtime.inputs(stream::empty(), Some(reader))?;
                    let drawn = runtime.own_writes_forgetter();
                    run_screen(
                        &mut model,
                        inputs,
                        |command| runtime.perform(command),
                        |deadline, asker| abandoning_manager.password_abandoned(deadline, asker),
                        monotonic_now,
                        drawn,
                        &mut terminal,
                    )
                    .await
                }
                .await;
            }
            Err(ConsoleSessionError::Console(error)) if error.kind() == io::ErrorKind::TimedOut => {
                warn!("host systemd proxy did not connect, returning the console");
                ratatui::try_restore().map_err(ConsoleSessionError::from)?;
                std::fs::write(handoff::RESTORE, b"").map_err(ConsoleSessionError::from)?;
                // ExecStopPost is launched by the host manager in a domain
                // allowed to reset systemd status output and printk.
                return Ok(StatusRelease::ByFollowingViewer);
            }
            Err(error) => outcome = Err(error.into()),
        }
    }
    if let (Ok(()), WatchProgress::Ended(WatchEnding::ViewerFollows)) =
        (&outcome, &model.watch_progress)
    {
        record_finished_phases(&model.boot_screen.boot_tracker.finished_phases)?;
        runtime
            .finish_proxy(StatusRelease::ByFollowingViewer)
            .await?;
        return Ok(StatusRelease::ByFollowingViewer);
    }
    let restored = ratatui::try_restore();
    match outcome {
        Err(cause) => {
            restored
                .inspect_err(|error| {
                    warn!(error = %error, "could not restore the terminal after the watch failed");
                })
                .ok();
            return Err(cause);
        }
        Ok(()) => restored.map_err(ConsoleSessionError::from)?,
    }
    print_shell_summary(&model, monotonic_now()).map_err(ConsoleSessionError::from)?;
    let release = match mem::replace(&mut model.watch_progress, WatchProgress::Watching) {
        WatchProgress::Ended(WatchEnding::BootCompleted) => StatusRelease::AtShutdown,
        WatchProgress::Ended(WatchEnding::ViewerLeft | WatchEnding::ShellTookOver) => {
            StatusRelease::Immediately
        }
        WatchProgress::Ended(WatchEnding::ViewerFollows) => StatusRelease::ByFollowingViewer,
        WatchProgress::Watching
        | WatchProgress::HandingOver { .. }
        | WatchProgress::SettlingForShell { .. } => {
            unreachable!("the screen loop returns only once the watch has ended")
        }
    };
    runtime.finish_proxy(release).await?;
    Ok(if proxied {
        StatusRelease::ByFollowingViewer
    } else {
        release
    })
}
