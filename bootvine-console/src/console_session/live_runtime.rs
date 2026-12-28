use std::{future::Future, rc::Rc, time::Duration};

use bootvine_screen::{
    boot_model::{BootChange, BootTracker, ConsolePrompt, Phase, Scope},
    boot_view::console_palette::{ConsoleLook, ConsolePalette},
    screen_components::{
        boot_screen::BootScreen,
        console_claim::{ConsoleClaim, ConsoleMessage, Foreground, ForegroundOutcome, OwnConsole},
        prompt::{Prompt, PromptMessage},
        screen_application::{BootWatch, Command, Message},
        watch_progress::{StatusRelease, WatchProgress},
    },
    screen_settings::{color_scheme::Colors, config_file::Timing},
};
use bootvine_service_manager::{
    console_session_error::ConsoleSessionError, monotonic_clock::monotonic_now,
    service_manager::ServiceManager,
};
use futures::{
    Stream, StreamExt,
    lock::Mutex,
    stream::{self, select},
};
use rustix::stdio::stdin;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tracing::{info, warn};

use crate::{
    console_session::{
        console_takeover::{
            BOOTVINE_TERMINAL_NUMBER, HeldTerminal, KernelConsole, StdinTerminal, console_look,
            keep_raw_mode,
        },
        handoff::{self, Event, Request},
        origin_reading::read_boot_origin,
        screen_loop::{Performed, ScreenInputs},
        stream_sources::{
            ConsoleContentWatch, console_overwrite_inputs, key_inputs, terminal_switch_inputs,
            termination_inputs,
        },
        terminal_font_coverage::{TerminalFontError, probe_hosted_terminal_glyphs},
    },
    phases::{
        hibernation_resume::{resume_marker_inputs, resume_marker_presence},
        viewer_succession::recorded_finished_phases,
    },
};

type Proxy = Rc<Mutex<Option<OwnedWriteHalf>>>;

enum ConsoleContents {
    Watched(Rc<ConsoleContentWatch>),
    Unwatched,
}

impl ConsoleContents {
    fn open_for_terminal(stdin_terminal: StdinTerminal) -> Self {
        let StdinTerminal::VirtualConsole(console_number) = stdin_terminal else {
            info!("not on a virtual console, not watching for writes by other programs");
            return Self::Unwatched;
        };
        Self::Watched(
            ConsoleContentWatch::open(console_number)
                .expect("the contents of bootvine's virtual console are readable"),
        )
    }
}

pub struct StartedScreen<Manager: ServiceManager> {
    pub runtime: LiveRuntime<Manager>,
    pub model: BootWatch,
}

type ManagerMessages<Manager> = Result<Vec<Message>, <Manager as ServiceManager>::ManagerError>;

#[cfg_attr(not(feature = "fontconfig"), must_use)]
pub fn hosted_console_look() -> Result<ConsoleLook, TerminalFontError> {
    let stdin_terminal = StdinTerminal::try_from(stdin())
        .expect("naming the terminal on stdin fails only when there is none");
    Ok(match stdin_terminal {
        #[cfg(feature = "fontconfig")]
        StdinTerminal::OtherTerminal => ConsoleLook {
            glyph_table: Rc::new(probe_hosted_terminal_glyphs()?),
            console_palette: ConsolePalette::Terminal,
        },
        #[cfg(not(feature = "fontconfig"))]
        StdinTerminal::OtherTerminal => ConsoleLook {
            glyph_table: Rc::new(probe_hosted_terminal_glyphs()),
            console_palette: ConsolePalette::Terminal,
        },
        StdinTerminal::VirtualConsole(_) | StdinTerminal::NotATerminal => ConsoleLook::default(),
    })
}

pub struct LiveSettings {
    pub scope: Scope,
    pub phase: Phase,
    pub colors: Colors,
    pub timing: Timing,
    pub hosted_look: ConsoleLook,
}

pub struct LiveRuntime<Manager: ServiceManager> {
    service_manager: Manager,
    proxy: Option<Proxy>,
    scope: Scope,
    stdin_terminal: StdinTerminal,
    held_terminal: HeldTerminal,
    kernel: KernelConsole,
    console_contents: ConsoleContents,
    hosted_look: ConsoleLook,
}

impl From<&HeldTerminal> for Foreground {
    fn from(held_terminal: &HeldTerminal) -> Self {
        match held_terminal {
            HeldTerminal::Holding(_) => Self::Switching,
            HeldTerminal::Hosted(_) => Self::Holding,
            HeldTerminal::StayingBehind => Self::StayingBehind,
        }
    }
}

async fn request_host(proxy: &Proxy, request: &Request) -> Result<(), ConsoleSessionError> {
    // A cancelled write may have sent a partial frame. Never reuse it.
    let mut slot = proxy.lock().await;
    let mut writer = slot
        .take()
        .ok_or(std::io::ErrorKind::BrokenPipe)
        .map_err(std::io::Error::from)?;
    handoff::send(&mut writer, request).await?;
    *slot = Some(writer);
    Ok(())
}

async fn ask_manager<Manager: ServiceManager>(
    service_manager: Manager,
    proxy: Option<Proxy>,
    request: Request,
) -> ManagerMessages<Manager> {
    if let Some(proxy) = proxy {
        request_host(&proxy, &request).await?;
        return Ok(Vec::new());
    }
    Ok(vec![match request {
        Request::Finish(_) => unreachable!("only the proxy receives a finish message"),
        Request::Answer(file, answer) => match service_manager.answer_password(answer).await {
            Ok(()) => {
                info!(path = %file.display(), "answered a password prompt");
                Message::Prompt(PromptMessage::AnswerDelivered(file))
            }
            Err(error) => {
                warn!(path = %file.display(), error = %error, "cannot answer the password prompt");
                Message::Prompt(PromptMessage::AnswerUndelivered(file))
            }
        },
        Request::Successor => {
            Message::ConsoleSuccessorAnswered(service_manager.console_successor().await?)
        }
        Request::Display => {
            Message::DisplayManagerAnswered(service_manager.display_manager().await?)
        }
    }])
}

impl<Manager: ServiceManager> LiveRuntime<Manager> {
    pub fn start(
        service_manager: Manager,
        settings: LiveSettings,
    ) -> Result<StartedScreen<Manager>, Manager::ManagerError> {
        let stdin_terminal = StdinTerminal::try_from(stdin())
            .expect("naming the terminal on stdin fails only when there is none");
        let (kernel, held_terminal) = match settings.scope {
            Scope::System
                if matches!(stdin_terminal, StdinTerminal::VirtualConsole(_))
                    && service_manager.console_prompt()? == ConsolePrompt::Showing =>
            {
                info!("a password prompt is already showing, staying behind it");
                (KernelConsole::quiet(), HeldTerminal::StayingBehind)
            }
            Scope::System => (KernelConsole::quiet(), HeldTerminal::take(stdin_terminal)),
            Scope::User => (KernelConsole::LeftAsIs, HeldTerminal::take(stdin_terminal)),
        };
        let hosted_look = settings.hosted_look;
        let own_console = match (stdin_terminal, settings.scope) {
            (StdinTerminal::VirtualConsole(number), _) => OwnConsole::Virtual(number),
            (StdinTerminal::OtherTerminal, Scope::System) => {
                OwnConsole::Hosted(BOOTVINE_TERMINAL_NUMBER)
            }
            (StdinTerminal::OtherTerminal, Scope::User) | (StdinTerminal::NotATerminal, _) => {
                OwnConsole::Elsewhere
            }
        };
        let mut boot_tracker = BootTracker::new(settings.phase, &service_manager.vocabulary());
        boot_tracker.carry_phases(recorded_finished_phases()?);
        let model = BootWatch {
            boot_screen: BootScreen::new(boot_tracker, settings.timing, monotonic_now()),
            boot_origin: read_boot_origin(),
            screen_colors: settings.colors,
            watch_scope: settings.scope,
            password_prompt: Prompt::default(),
            console_claim: ConsoleClaim::new(
                own_console,
                Foreground::from(&held_terminal),
                resume_marker_presence(),
                console_look(stdin_terminal, hosted_look.clone()),
            ),
            watch_progress: WatchProgress::Watching,
        };
        let runtime = Self {
            service_manager,
            proxy: None,
            scope: settings.scope,
            stdin_terminal,
            held_terminal,
            kernel,
            console_contents: ConsoleContents::open_for_terminal(stdin_terminal),
            hosted_look,
        };
        Ok(StartedScreen { runtime, model })
    }
}

impl<Manager: ServiceManager> Drop for LiveRuntime<Manager> {
    fn drop(&mut self) {
        let console_prompt = self
            .service_manager
            .console_prompt()
            .inspect_err(
                |error| warn!(error = %error, "cannot tell whether a password prompt is showing"),
            )
            .ok();
        if console_prompt == Some(ConsolePrompt::Showing) {
            info!("leaving a password prompt to the console agent on this terminal");
            self.held_terminal.stay_switched();
        }
    }
}

impl<Manager: ServiceManager> LiveRuntime<Manager> {
    pub fn perform(
        &mut self,
        command: Command,
    ) -> Performed<impl Future<Output = ManagerMessages<Manager>> + use<Manager>> {
        let ask = |request| ask_manager(self.service_manager.clone(), self.proxy.clone(), request);
        match command {
            Command::TakeForeground => {
                self.held_terminal = HeldTerminal::take(self.stdin_terminal);
                Performed::Now(vec![Message::Console(ConsoleMessage::ForegroundTaken(
                    match self.held_terminal {
                        HeldTerminal::Holding(_) | HeldTerminal::Hosted(_) => {
                            ForegroundOutcome::Taken
                        }
                        HeldTerminal::StayingBehind => ForegroundOutcome::Refused,
                    },
                ))])
            }
            Command::ActivateOwnTerminal => Performed::Now(match &self.held_terminal {
                HeldTerminal::Holding(held) => vec![Message::Console(
                    ConsoleMessage::OwnTerminalPlaced(held.insist()),
                )],
                HeldTerminal::Hosted(_) | HeldTerminal::StayingBehind => Vec::new(),
            }),
            Command::QuietKernel => {
                self.kernel.keep_quiet();
                Performed::Now(Vec::new())
            }
            Command::InspectConsole => {
                match &self.held_terminal {
                    HeldTerminal::Holding(_) => keep_raw_mode(),
                    HeldTerminal::Hosted(_) | HeldTerminal::StayingBehind => {}
                }
                Performed::Now(vec![Message::Console(ConsoleMessage::Inspected {
                    kernel: self.kernel.level(),
                    look: console_look(self.stdin_terminal, self.hosted_look.clone()),
                })])
            }
            Command::ReadOrigin => Performed::Now(vec![Message::OriginRead(read_boot_origin())]),
            Command::StayInFront => {
                self.held_terminal.stay_switched();
                Performed::Now(Vec::new())
            }
            Command::LeaveFrameToFollowingViewer => {
                self.held_terminal
                    .leave_to_following_viewer()
                    .expect("the directory for bootvine's console records is writable");
                Performed::Now(Vec::new())
            }
            Command::StepAside => {
                self.held_terminal = HeldTerminal::StayingBehind;
                Performed::Now(Vec::new())
            }
            Command::SendAnswer { file, answer } => {
                Performed::Later(ask(Request::Answer(file, answer)))
            }
            Command::AskConsoleSuccessor => Performed::Later(ask(Request::Successor)),
            Command::AskDisplayManagerState => Performed::Later(ask(Request::Display)),
        }
    }

    pub(super) fn inputs<
        Changes: Stream<Item = Result<Vec<BootChange>, Manager::ManagerError>> + 'static,
    >(
        &self,
        changes: Changes,
        remote: Option<OwnedReadHalf>,
    ) -> Result<
        ScreenInputs<
            impl Stream<Item = ManagerMessages<Manager>> + use<Manager, Changes>,
            impl Stream<Item = Message> + use<Manager, Changes>,
        >,
        ConsoleSessionError,
    > {
        let boot_batches = changes.map(|batch| batch.map(|changes| vec![Message::Boot(changes)]));
        let key_batches = key_inputs()?
            .map(|batch| batch.map_err(|error| ConsoleSessionError::from(error).into()));
        let remote_batches = stream::iter(remote).flat_map(|reader| {
            stream::try_unfold(reader, |mut reader| async move {
                let event: Event = handoff::receive(&mut reader)
                    .await
                    .map_err(ConsoleSessionError::from)?;
                Ok::<_, Manager::ManagerError>(Some((vec![Message::from(event)], reader)))
            })
        });
        let system_batches = match self.scope {
            Scope::System if self.proxy.is_some() => None,
            Scope::System => Some(select(
                self.service_manager
                    .password_requests()
                    .map(|listed| Ok(vec![Message::PasswordRequestsListed(listed?)])),
                self.service_manager.console_prompts().map(|prompt| {
                    Ok(vec![Message::Console(ConsoleMessage::PromptChanged(
                        prompt?,
                    ))])
                }),
            )),
            Scope::User => None,
        };
        let resume_markers = match self.scope {
            Scope::System => resume_marker_inputs()?,
            Scope::User => None,
        };
        let console_writes = match &self.console_contents {
            ConsoleContents::Watched(watch) => Some(console_overwrite_inputs(Rc::clone(watch))),
            ConsoleContents::Unwatched => None,
        };
        // PID 1 and early boot programs can write while a frame is being
        // drawn. The VCS notification then gets acknowledged with our own
        // writes. Repair the retained VT without clearing or re-entering it.
        let repairs = (self.proxy.is_some() && console_writes.is_some()).then(|| {
            stream::unfold(true, |first| async move {
                if !first {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                Some((Message::Console(ConsoleMessage::Overwritten), false))
            })
        });
        let console_batches = select(
            stream::iter(terminal_switch_inputs()?).flatten(),
            stream::iter(resume_markers).flatten(),
        )
        .map(|console_input| {
            console_input
                .map(|message| vec![message])
                .map_err(|error| ConsoleSessionError::from(error).into())
        });
        Ok(ScreenInputs {
            batches: select(
                select(select(boot_batches, remote_batches), key_batches),
                select(stream::iter(system_batches).flatten(), console_batches),
            ),
            messages: select(
                termination_inputs()?,
                select(
                    stream::iter(console_writes).flatten(),
                    stream::iter(repairs).flatten(),
                ),
            ),
        })
    }

    pub(super) fn use_proxy(&mut self, writer: OwnedWriteHalf) {
        self.proxy = Some(Rc::new(Mutex::new(Some(writer))));
    }

    pub(super) async fn finish_proxy(
        &self,
        release: StatusRelease,
    ) -> Result<(), ConsoleSessionError> {
        if let Some(proxy) = &self.proxy {
            request_host(proxy, &Request::Finish(release)).await?;
        }
        Ok(())
    }

    pub(super) fn defer_kernel_restore(&mut self) {
        self.kernel.pass_to_host();
    }

    pub fn own_writes_forgetter(&self) -> impl FnMut() + use<Manager> {
        let watched_contents = match &self.console_contents {
            ConsoleContents::Watched(watch) => ConsoleContents::Watched(Rc::clone(watch)),
            ConsoleContents::Unwatched => ConsoleContents::Unwatched,
        };
        move || {
            if let ConsoleContents::Watched(watch) = &watched_contents {
                watch.forget_own_writes();
            }
        }
    }
}
