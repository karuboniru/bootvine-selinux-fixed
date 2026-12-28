use std::{io, mem, path::Path, pin::pin};

use bootvine_screen::{
    boot_model::{BootProgress, Phase, RootRequest, RunRequest, Scope},
    boot_view::console_palette::ConsoleLook,
    screen_components::{
        component::Component,
        console_claim::Refresh,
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
    StreamExt,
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
    // The host service starts directly, without two helper processes ahead
    // of the subscription. An active initrd viewer must always be released,
    // even when PID 1 finishes startup before the first batch arrives.
    let taking_over = if system_boot && std::env::var("BOOTVINE_HANDOFF").as_deref() == Ok("host") {
        save_console_state()?;
        handoff::host()
            && Path::new(handoff::SOCKET)
                .try_exists()
                .map_err(ConsoleSessionError::from)?
    } else {
        false
    };
    if system_boot
        && !taking_over
        && service_manager.boot_progress().await? == BootProgress::Finished
    {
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
    let mut changes =
        Box::pin(service_manager.boot_changes(phase, settings.scope, settings.target.clone()));
    // Keep the subscribed connection and its buffered events. No terminal
    // ownership changes until the host has fetched its complete first batch.
    let mut first = None;
    let inherited = if handoff::host()
        && phase == Phase::StageTwoModuleLoading
        && Path::new(handoff::SOCKET)
            .try_exists()
            .map_err(ConsoleSessionError::from)?
    {
        first = Some(changes.next().await.transpose()?.ok_or_else(|| {
            ConsoleSessionError::from(io::Error::other("host feed ended before takeover"))
        })?);
        handoff::take().await.map_err(ConsoleSessionError::from)?
    } else {
        false
    };
    if inherited && let Some(batch) = &mut first {
        handoff::align_snapshot(batch, monotonic_now());
    }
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
    let inputs = runtime.inputs(stream::iter(first.map(Ok)).chain(changes))?;
    let mut terminal = if inherited {
        // EnterAlternateScreen would erase the frame we just inherited.
        model.console_claim.request(Refresh::Repaint);
        ratatui::try_init_with_options(ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fullscreen,
        })
    } else {
        ratatui::try_init()
    }
    .map_err(ConsoleSessionError::from)?;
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
            record_finished_phases(&model.boot_screen.boot_tracker.finished_phases)?;
            crossterm::terminal::disable_raw_mode()?;
            runtime.release_console()?;
            // Drop may write a cursor escape. Complete it before the ACK.
            drop(terminal);
            super::virtual_console_ioctls::detach_controlling_terminal()?;
            handoff::release(peer).await?;
            Ok::<_, ConsoleSessionError>(())
        }
        .await;
        match transfer {
            Ok(()) => return Ok(StatusRelease::ByFollowingViewer),
            Err(ConsoleSessionError::Console(error)) if error.kind() == io::ErrorKind::TimedOut => {
                warn!("host viewer did not take over, returning the console");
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
    match mem::replace(&mut model.watch_progress, WatchProgress::Watching) {
        WatchProgress::Ended(WatchEnding::BootCompleted) => Ok(StatusRelease::AtShutdown),
        WatchProgress::Ended(WatchEnding::ViewerLeft | WatchEnding::ShellTookOver) => {
            Ok(StatusRelease::Immediately)
        }
        WatchProgress::Ended(WatchEnding::ViewerFollows) => Ok(StatusRelease::ByFollowingViewer),
        WatchProgress::Watching
        | WatchProgress::HandingOver { .. }
        | WatchProgress::SettlingForShell { .. } => {
            unreachable!("the screen loop returns only once the watch has ended")
        }
    }
}
