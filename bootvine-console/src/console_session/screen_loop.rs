use std::{
    future::{Future, pending, poll_fn},
    iter,
    ops::ControlFlow,
    path::PathBuf,
    pin::pin,
    task::{Context, Poll},
    time::Duration,
};

use bootvine_screen::boot_model::BootChange;
use bootvine_screen::screen_components::{
    component::{Component, Viewed},
    console_claim::{ConsoleMessage, Refresh},
    password_request::{PromptAsker, PromptDeadline},
    prompt::PromptMessage,
    screen_application::{BootWatch, Command, Message, ScreenView, Subscription},
    watch_progress::{WatchProgress, WatchProgressMessage},
};
use bootvine_service_manager::console_session_error::ConsoleSessionError;
use futures::{Stream, StreamExt, stream::FuturesUnordered};
use ratatui::{
    Terminal,
    backend::Backend,
    buffer::{Buffer, CellDiffOption},
};
use tokio::time::sleep;

use crate::console_session::stream_sources::FRAME_INTERVAL;

const INPUT_BATCH: usize = 64;

pub enum Performed<Finishing> {
    Now(Vec<Message>),
    Later(Finishing),
}

pub struct ScreenInputs<Batches, Messages> {
    pub batches: Batches,
    pub messages: Messages,
}

#[derive(PartialEq, Eq)]
enum WatchedRequest {
    Asked {
        file: PathBuf,
        deadline: PromptDeadline,
        asker: PromptAsker,
    },
    Nothing,
}

impl From<&[Subscription]> for WatchedRequest {
    fn from(subscriptions: &[Subscription]) -> Self {
        subscriptions
            .iter()
            .find_map(|subscription| match subscription {
                Subscription::AbandonmentOf {
                    file,
                    deadline,
                    asker,
                } => Some(Self::Asked {
                    file: file.clone(),
                    deadline: *deadline,
                    asker: *asker,
                }),
                Subscription::FrameTicks | Subscription::DeadlineAt(_) => None,
            })
            .unwrap_or(Self::Nothing)
    }
}

struct Wakeup {
    after: Duration,
    message: Message,
}

fn scheduled_wakeup(subscription: &Subscription, now: Duration) -> Option<Wakeup> {
    match subscription {
        Subscription::FrameTicks => Some(Wakeup {
            after: FRAME_INTERVAL,
            message: Message::Tick,
        }),
        Subscription::DeadlineAt(deadline) => {
            #[expect(
                clippy::disallowed_methods,
                reason = "a deadline already behind the clock passes at once"
            )]
            let after = deadline.saturating_sub(now);
            Some(Wakeup {
                after,
                message: Message::WatchProgress(WatchProgressMessage::DeadlinePassed),
            })
        }
        Subscription::AbandonmentOf { .. } => None,
    }
}

async fn next_wakeup(subscriptions: &[Subscription], now: Duration) -> Message {
    let earliest = subscriptions
        .iter()
        .filter_map(|subscription| scheduled_wakeup(subscription, now))
        .min_by_key(|wakeup| wakeup.after);
    match earliest {
        Some(wakeup) => {
            sleep(wakeup.after).await;
            wakeup.message
        }
        None => pending().await,
    }
}

fn ready_items<Source: Stream + Unpin>(
    source: &mut Source,
    context: &mut Context<'_>,
) -> impl Iterator<Item = Source::Item> {
    iter::from_fn(move || match source.poll_next_unpin(context) {
        Poll::Ready(arrived) => arrived,
        Poll::Pending => None,
    })
}

enum WatchContinuation {
    Continues,
    Ended,
}

fn deliver_messages<Finishing>(
    model: &mut BootWatch,
    perform: &mut impl FnMut(Command) -> Performed<Finishing>,
    clock: &impl Fn() -> Duration,
    pending_commands: &FuturesUnordered<Finishing>,
    messages: Vec<Message>,
) -> WatchContinuation {
    if messages.is_empty() {
        return WatchContinuation::Continues;
    }
    let followed_up = messages
        .into_iter()
        .try_fold(Vec::new(), |mut follow_ups, message| {
            model
                .update(message, clock())
                .into_iter()
                .for_each(|command| match perform(command) {
                    Performed::Now(answers) => follow_ups.extend(answers),
                    Performed::Later(finishing) => pending_commands.push(finishing),
                });
            match model.watch_progress {
                WatchProgress::Ended(_) => ControlFlow::Break(()),
                WatchProgress::Watching
                | WatchProgress::HandingOver { .. }
                | WatchProgress::SettlingForShell { .. } => ControlFlow::Continue(follow_ups),
            }
        });
    match followed_up {
        ControlFlow::Break(()) => WatchContinuation::Ended,
        ControlFlow::Continue(follow_ups) => {
            deliver_messages(model, perform, clock, pending_commands, follow_ups)
        }
    }
}

pub async fn run_screen<Failure, Finishing, Abandoning, Console: Backend>(
    model: &mut BootWatch,
    inputs: ScreenInputs<
        impl Stream<Item = Result<Vec<Message>, Failure>>,
        impl Stream<Item = Message>,
    >,
    mut perform: impl FnMut(Command) -> Performed<Finishing>,
    abandonment: impl Fn(PromptDeadline, PromptAsker) -> Abandoning,
    clock: impl Fn() -> Duration,
    mut drawn: impl FnMut(),
    terminal: &mut Terminal<Console>,
) -> Result<(), Failure>
where
    Failure: From<ConsoleSessionError>,
    Finishing: Future<Output = Result<Vec<Message>, Failure>>,
    Abandoning: Future<Output = Result<(), Failure>>,
    ConsoleSessionError: From<Console::Error>,
{
    let ScreenInputs { batches, messages } = inputs;
    let initrd = super::handoff::initrd();
    let mut batches = pin!(batches.fuse());
    let mut messages = pin!(messages.fuse());
    let mut pending_commands = FuturesUnordered::<Finishing>::new();
    let mut watched_request = WatchedRequest::Nothing;
    let mut abandonments = FuturesUnordered::new();
    loop {
        let wanted = model.subscriptions();
        let wanted_request = WatchedRequest::from(wanted.as_slice());
        if wanted_request != watched_request {
            watched_request = wanted_request;
            abandonments.clear();
            if let WatchedRequest::Asked {
                deadline, asker, ..
            } = &watched_request
            {
                abandonments.push(abandonment(*deadline, *asker));
            }
        }
        let mut wakeup = pin!(next_wakeup(&wanted, clock()));
        let arrived = poll_fn(
            |context| -> Poll<Result<ControlFlow<Vec<Message>, Vec<Message>>, Failure>> {
                let mut arrived = Vec::new();
                for command in ready_items(&mut pending_commands, context) {
                    arrived.extend(command?);
                }
                for batch in ready_items(&mut batches, context) {
                    let batch = batch?;
                    // Stop draining immediately. An obsolete password or VT watch
                    // could fail while its underlying mount is being moved.
                    if initrd
                        && let [Message::Boot(changes)] = batch.as_slice()
                        && matches!(changes.as_slice(), [BootChange::SwitchRoot { .. }])
                    {
                        return Poll::Ready(Ok(ControlFlow::Break(batch)));
                    }
                    arrived.extend(batch);
                }
                let abandoned: Result<Vec<()>, Failure> =
                    ready_items(&mut abandonments, context).collect();
                let abandoned = match abandoned {
                    Err(error) => return Poll::Ready(Err(error)),
                    Ok(abandoned) => abandoned,
                };
                arrived.extend(ready_items(&mut messages, context).take(INPUT_BATCH));
                if let WatchedRequest::Asked { file, .. } = &watched_request
                    && !abandoned.is_empty()
                {
                    arrived.push(Message::Prompt(PromptMessage::Abandoned(file.clone())));
                }
                if let Poll::Ready(message) = wakeup.as_mut().poll(context) {
                    arrived.push(message);
                }
                if arrived.is_empty() {
                    Poll::Pending
                } else {
                    Poll::Ready(Ok(ControlFlow::Continue(arrived)))
                }
            },
        )
        .await?;
        // During the mount move /proc and /run may not yet be reachable
        // under the new root. Retain the open terminal and monotonic clock,
        // but skip the normal phase change's OS and printk probes.
        let arrived = match arrived {
            ControlFlow::Break(switch) => {
                for message in switch {
                    let _ = model.update(message, clock());
                }
                return Ok(());
            }
            ControlFlow::Continue(arrived) => arrived,
        };
        let continuation =
            deliver_messages(model, &mut perform, &clock, &pending_commands, arrived);
        match continuation {
            WatchContinuation::Continues => {
                draw_screen(model, clock(), &mut drawn, terminal)?;
            }
            WatchContinuation::Ended => return Ok(()),
        }
    }
}

pub(super) fn draw_screen<Console: Backend>(
    model: &mut BootWatch,
    now: Duration,
    drawn: &mut impl FnMut(),
    terminal: &mut Terminal<Console>,
) -> Result<(), ConsoleSessionError>
where
    ConsoleSessionError: From<Console::Error>,
{
    let refresh = model.console_claim.pending_refresh;
    let palette = model.console_claim.console_look.console_palette;
    let ScreenView::Boot(boot_view) = model.view(now) else {
        return Ok(());
    };
    if refresh == Refresh::Clear {
        terminal.clear()?;
    }
    let completed = terminal.draw(|canvas| boot_view.paint(palette, canvas.buffer_mut()))?;
    if refresh == Refresh::Repaint {
        let painted = completed.buffer.clone();
        overwrite_every_cell(terminal.backend_mut(), &painted)?;
    }
    drawn();
    let _ = model.update(Message::Console(ConsoleMessage::Drawn), now);
    Ok(())
}

pub(crate) fn overwrite_every_cell<Console: Backend>(
    backend: &mut Console,
    frame: &Buffer,
) -> Result<(), Console::Error> {
    backend.draw(
        frame
            .content
            .iter()
            .enumerate()
            .filter(|(_, cell)| cell.diff_option != CellDiffOption::Skip)
            .map(|(index, cell)| {
                let (column, row) = frame.pos_of(index);
                (column, row, cell)
            }),
    )?;
    backend.flush()
}
