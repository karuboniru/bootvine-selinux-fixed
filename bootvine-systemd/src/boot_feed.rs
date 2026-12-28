use std::{
    collections::{HashMap, HashSet},
    io,
    iter::{self, once},
    pin::pin,
    process,
    time::{Duration, Instant},
};

use bootvine_screen::boot_model::{
    ActiveState, Activity, BootChange, BootProgress, FailureCause, JobResult, JobType,
    JournalExcerpt, Phase, RootRequest, Scope, UnitDescription, UnitFacts, UnitTimeouts,
};
use bootvine_service_manager::monotonic_clock::monotonic_now;
use futures::{FutureExt, Stream, StreamExt, future::select, stream, stream::FuturesUnordered};
use tokio::{
    task::{JoinHandle, spawn_blocking},
    time::sleep,
};
use tracing::{debug, info, warn};
use zbus::OwnedObjectPath;

use crate::{
    bootvine_runs::WATCHING_MESSAGE,
    descriptor_streams::{CarriedItem, DirectoryWatch, directory_changes, unfold_carrying},
    failure_reason::FailureReason,
    journal_tail::settled_unit_messages,
    link_error::{LinkError, LinkFailure},
    phases::{
        console_handover::HANDOFF_UNIT,
        kernel_module_loading::MODULE_LOADING_UNIT,
        real_root_switch::{RootSwitch, RootSwitchOutcome},
        system_shutdown::SHUTDOWN_ROOT,
    },
    systemd_bus::{
        BusConnection, FetchedUnit, JobListing, Signal, SignalBatch, StatusOutput, UnitLookup,
    },
    systemd_names::systemd_unit_facts,
};

const PRIVATE_SOCKET_DIRECTORY: &str = "/run/systemd";
const RECONNECT_BACKSTOP: Duration = Duration::from_millis(100);
const RECONNECT_PATIENCE: Duration = Duration::from_secs(60);
const JOURNAL_SETTLING_PATIENCE: Duration = Duration::from_secs(1);
const LOG_LINES_KEPT: usize = 6;
const JOURNAL_READ_PANICKED: &str = "reading the journal does not panic";
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnectAttempt {
    First,
    Again,
}

enum Link {
    Connected(Box<BusConnection>),
    Connecting {
        deadline: Instant,
        attempt: ConnectAttempt,
    },
    Finished,
}

impl Link {
    fn connecting(attempt: ConnectAttempt) -> Self {
        Self::Connecting {
            deadline: Instant::now() + RECONNECT_PATIENCE,
            attempt,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum FailedStateChange {
    Entered,
    NotEntered,
}

enum TrackedUnit {
    Known(String),
    New {
        facts: Box<UnitFacts>,
        activity: Activity,
    },
    NotLoaded(String),
}

impl TrackedUnit {
    fn name(&self) -> &str {
        match self {
            Self::Known(name) | Self::NotLoaded(name) => name,
            Self::New { facts, .. } => &facts.name,
        }
    }

    fn into_change(self) -> Option<BootChange> {
        match self {
            Self::Known(_) | Self::NotLoaded(_) => None,
            Self::New { facts, activity } => Some(BootChange::TrackUnit {
                facts: *facts,
                activity,
            }),
        }
    }
}

fn queued_units(signals: &[Signal]) -> impl Iterator<Item = &str> {
    signals.iter().filter_map(|signal| {
        if let Signal::JobNew { unit, .. } = signal {
            Some(unit.as_str())
        } else {
            None
        }
    })
}

pub(crate) type FeedBatch = Result<Vec<BootChange>, LinkError>;

fn spawn_explanation(unit: String, reason: String) -> JoinHandle<BootChange> {
    spawn_blocking(move || {
        let journal_excerpt =
            settled_unit_messages(&unit, LOG_LINES_KEPT, JOURNAL_SETTLING_PATIENCE)
                .inspect_err(|error| {
                    warn!(unit = %unit, error = %error, "could not read the journal of the unit");
                })
                .ok()
                .map_or(JournalExcerpt::Unreadable, JournalExcerpt::Lines);
        BootChange::ExplainFailure {
            unit,
            cause: FailureCause {
                reason,
                journal_excerpt,
            },
        }
    })
}

fn connected_inputs(changes: Vec<BootChange>) -> Vec<FeedBatch> {
    (!changes.is_empty())
        .then_some(Ok(changes))
        .into_iter()
        .collect()
}

pub(crate) struct BootTracker {
    scope: Scope,
    target: RootRequest,
    pub(crate) phase: Phase,
    pub(crate) unit_paths: HashMap<OwnedObjectPath, String>,
    pub(crate) explained_failures: HashSet<String>,
    pub(crate) units_in_failed_state: HashSet<String>,
    pub(crate) root_switch: RootSwitch,
    pending_journal_reads: FuturesUnordered<JoinHandle<BootChange>>,
}

async fn reconnect_opportunity(socket_directory: io::Result<DirectoryWatch>) -> io::Result<()> {
    let changes = directory_changes(socket_directory?)?;
    select(pin!(changes).next(), pin!(sleep(RECONNECT_BACKSTOP))).await;
    Ok(())
}

struct BusFeed {
    link: Link,
    tracker: BootTracker,
}

struct FeedProgress<'feed> {
    tracker: &'feed mut BootTracker,
    connection: &'feed mut BusConnection,
    changes: Vec<BootChange>,
}

impl BusFeed {
    fn new(phase: Phase, scope: Scope, target: RootRequest) -> Self {
        Self {
            link: Link::connecting(ConnectAttempt::First),
            tracker: BootTracker {
                scope,
                target,
                phase,
                unit_paths: HashMap::new(),
                explained_failures: HashSet::new(),
                units_in_failed_state: HashSet::new(),
                root_switch: RootSwitch::NotQueued,
                pending_journal_reads: FuturesUnordered::new(),
            },
        }
    }

    async fn next_inputs(&mut self) -> Option<Vec<FeedBatch>> {
        match &mut self.link {
            Link::Finished => None,
            Link::Connecting { deadline, attempt } => {
                let deadline = *deadline;
                let attempt = *attempt;
                Some(self.connect(deadline, attempt).await)
            }
            Link::Connected(connection) => {
                let received = self.tracker.receive(connection).await;
                Some(match received {
                    Ok(mut changes) => {
                        changes.extend(self.tracker.finished_journal_reads());
                        connected_inputs(changes)
                    }
                    Err(LinkFailure::Disconnected) => self.lose_connection(),
                    Err(error) => {
                        self.link = Link::Finished;
                        vec![Err(error.into())]
                    }
                })
            }
        }
    }

    async fn open_watched(
        &mut self,
        attempt: ConnectAttempt,
    ) -> Result<Vec<BootChange>, LinkFailure> {
        let mut connection = BusConnection::open(self.tracker.scope).await?;
        let changes = self
            .tracker
            .start_watching(&mut connection, attempt)
            .await?;
        self.link = Link::Connected(Box::new(connection));
        Ok(changes)
    }

    async fn connect(&mut self, deadline: Instant, attempt: ConnectAttempt) -> Vec<FeedBatch> {
        let socket_directory = DirectoryWatch::open(PRIVATE_SOCKET_DIRECTORY);
        match self.open_watched(attempt).await {
            Ok(changes) => vec![Ok(changes)],
            Err(LinkFailure::Disconnected)
                if std::env::var("BOOTVINE_HANDOFF").as_deref() == Ok("initrd") =>
            {
                self.lose_connection()
            }
            Err(error) if Instant::now() < deadline => {
                debug!(error = %error, "systemd is not reachable yet, trying again");
                match reconnect_opportunity(socket_directory).await {
                    Ok(()) => Vec::new(),
                    Err(watch_error) => {
                        self.link = Link::Finished;
                        vec![Err(LinkFailure::SocketWatch(watch_error).into())]
                    }
                }
            }
            Err(error) => {
                self.link = Link::Finished;
                vec![Err(LinkFailure::ManagerUnreachable(Box::new(error)).into())]
            }
        }
    }

    fn lose_connection(&mut self) -> Vec<FeedBatch> {
        let at = monotonic_now();
        let tracker = &mut self.tracker;
        if std::env::var("BOOTVINE_HANDOFF").as_deref() == Ok("initrd")
            && matches!(
                tracker.phase,
                Phase::InitrdModuleLoading | Phase::InitrdStartup
            )
            && matches!(tracker.root_switch, RootSwitch::NotQueued)
            && std::path::Path::new("/sysroot/usr/lib/os-release").is_file()
            && let Ok(root) = crate::phases::real_root_switch::Sysroot::hold()
        {
            // A disconnect can preempt delivery of the switch-root JobNew.
            tracker.root_switch = RootSwitch::Queued(root);
        }
        match tracker.follow_root_switch() {
            Err(error) => {
                self.link = Link::Finished;
                vec![Err(LinkFailure::from(error).into())]
            }
            Ok(RootSwitchOutcome::EnteredNewRoot) => {
                self.link = if std::env::var("BOOTVINE_HANDOFF").as_deref() == Ok("initrd") {
                    Link::Finished
                } else {
                    Link::connecting(ConnectAttempt::Again)
                };
                vec![Ok(vec![BootChange::SwitchRoot { at }])]
            }
            Ok(RootSwitchOutcome::NotQueued) if tracker.phase == Phase::SystemShutdown => {
                self.link = Link::Finished;
                vec![Ok(vec![BootChange::ManagerExited { at }])]
            }
            Ok(RootSwitchOutcome::NotQueued) => {
                tracker.unit_paths.clear();
                self.link = Link::connecting(ConnectAttempt::Again);
                vec![Ok(vec![BootChange::ForgetJobs])]
            }
        }
    }
}

enum FeedWakeReason<JournalRead> {
    BusSignals(Result<(), LinkFailure>),
    JournalRead(Option<JournalRead>),
}

impl BootTracker {
    fn preparing_handoff(&self) -> bool {
        matches!(self.root_switch, RootSwitch::Queued(_))
            && std::env::var("BOOTVINE_HANDOFF").as_deref() == Ok("initrd")
    }

    async fn wait_for_bus_or_journal(
        &mut self,
        connection: &mut BusConnection,
    ) -> Result<Vec<BootChange>, LinkFailure> {
        if self.pending_journal_reads.is_empty() {
            connection.wait_for_signals().await?;
            return Ok(Vec::new());
        }
        let (wake_reason, _) = select(
            pin!(
                connection
                    .wait_for_signals()
                    .map(FeedWakeReason::BusSignals)
            ),
            self.pending_journal_reads
                .next()
                .map(FeedWakeReason::JournalRead),
        )
        .await
        .factor_first();
        match wake_reason {
            FeedWakeReason::BusSignals(waited) => waited.map(|()| Vec::new()),
            FeedWakeReason::JournalRead(Some(read)) => Ok(vec![read.expect(JOURNAL_READ_PANICKED)]),
            FeedWakeReason::JournalRead(None) => Ok(Vec::new()),
        }
    }

    async fn receive(
        &mut self,
        connection: &mut BusConnection,
    ) -> Result<Vec<BootChange>, LinkFailure> {
        let finished_reads = self.wait_for_bus_or_journal(connection).await?;
        match connection.take_signals()? {
            SignalBatch::Open(signals) => {
                self.arm_root_switch(queued_units(&signals))?;
                // The last JobNew can precede a reset in the middle of any
                // property call. Stop issuing RPCs as soon as we have the root.
                if self.preparing_handoff() {
                    return Err(LinkFailure::Disconnected);
                }
                let mut changes = self
                    .collect_changes(connection, signals, async |tracker, connection, signal| {
                        tracker.changes_for(connection, signal).await
                    })
                    .await?;
                changes.extend(finished_reads);
                Ok(changes)
            }
            SignalBatch::Closed(signals) => {
                self.arm_root_switch(queued_units(&signals))?;
                Err(LinkFailure::Disconnected)
            }
        }
    }

    async fn collect_changes<Item>(
        &mut self,
        connection: &mut BusConnection,
        items: Vec<Item>,
        step: impl AsyncFn(&mut Self, &mut BusConnection, Item) -> Result<Vec<BootChange>, LinkFailure>,
    ) -> Result<Vec<BootChange>, LinkFailure> {
        let step = &step;
        let opening = FeedProgress {
            tracker: self,
            connection,
            changes: Vec::new(),
        };
        let progress = stream::iter(items)
            .fold(Ok(opening), |progress, item| async move {
                let mut progress: FeedProgress = progress?;
                let changes = step(progress.tracker, progress.connection, item).await?;
                progress.changes.extend(changes);
                Ok::<_, LinkFailure>(progress)
            })
            .await?;
        Ok(progress.changes)
    }

    async fn requested_root(&self, connection: &mut BusConnection) -> Result<String, LinkFailure> {
        let RootRequest::Named(target) = &self.target else {
            if self.phase != Phase::SystemShutdown {
                return connection.default_target().await;
            }
            return Ok(SHUTDOWN_ROOT.to_owned());
        };
        Ok(target.clone())
    }

    async fn boot_progress_changes(
        &self,
        connection: &mut BusConnection,
        attempt: ConnectAttempt,
    ) -> Result<Vec<BootChange>, LinkFailure> {
        let progress = connection.boot_progress().await?;
        let origin = (attempt == ConnectAttempt::First).then(|| {
            BootChange::SetOrigin(match progress {
                BootProgress::InProgress => Duration::ZERO,
                BootProgress::Finished => monotonic_now(),
            })
        });
        let finished = match progress {
            BootProgress::InProgress => Vec::new(),
            BootProgress::Finished => self.boot_finished(),
        };
        Ok(origin.into_iter().chain(finished).collect())
    }

    async fn start_watching(
        &mut self,
        connection: &mut BusConnection,
        attempt: ConnectAttempt,
    ) -> Result<Vec<BootChange>, LinkFailure> {
        if self.scope == Scope::System {
            connection
                .change_status_output(StatusOutput::Silent)
                .await?;
        }
        connection.subscribe().await?;
        let shutting_down = self.phase == Phase::SystemShutdown;
        let jobs: Vec<JobListing> = connection
            .list_jobs()
            .await?
            .into_iter()
            .filter(|job| shutting_down || matches!(job.kind, JobType::Start | JobType::Restart))
            .collect();
        self.arm_root_switch(jobs.iter().map(|job| job.unit.as_str()))?;
        if self.preparing_handoff() {
            return Err(LinkFailure::Disconnected);
        }
        let requested_root = self.requested_root(connection).await?;
        let boot_progress = self.boot_progress_changes(connection, attempt).await?;
        let tracked_root = self.track(connection, &requested_root).await?;
        let root = tracked_root.name().to_owned();
        let tracked_handoff = self.track(connection, HANDOFF_UNIT).await?;
        let handoff = match &tracked_handoff {
            TrackedUnit::NotLoaded(_) => None,
            loaded @ (TrackedUnit::Known(_) | TrackedUnit::New { .. }) => {
                Some(BootChange::SetHandoff(loaded.name().to_owned()))
            }
        };
        let watched_units = jobs
            .iter()
            .map(|job| job.unit.clone())
            .chain(once(MODULE_LOADING_UNIT.to_owned()))
            .collect();
        let tracked_changes = self
            .collect_changes(
                connection,
                watched_units,
                async |tracker, connection, unit| {
                    let tracked = tracker.track(connection, &unit).await?;
                    Ok(tracked.into_change().into_iter().collect())
                },
            )
            .await?;
        info!(
            unit = %root,
            phase = self.phase.label(),
            pid = process::id(),
            transport = %connection.transport(),
            "{WATCHING_MESSAGE}",
        );
        let queued_at = monotonic_now();
        Ok(once(BootChange::ManagerConnected { at: queued_at })
            .chain(boot_progress)
            .chain(tracked_root.into_change())
            .chain(tracked_handoff.into_change())
            .chain(handoff)
            .chain(tracked_changes)
            .chain(once(BootChange::SetRoot(root)))
            .chain(jobs.into_iter().map(|job| BootChange::QueueJob {
                id: job.id,
                unit: job.unit,
                kind: job.kind,
                at: queued_at,
            }))
            .collect())
    }

    async fn track(
        &mut self,
        connection: &mut BusConnection,
        unit: &str,
    ) -> Result<TrackedUnit, LinkFailure> {
        if self.unit_paths.values().any(|known| known == unit) {
            return Ok(TrackedUnit::Known(unit.to_owned()));
        }
        let UnitLookup::Loaded(fetched) = connection.fetch_unit(unit).await? else {
            return Ok(TrackedUnit::NotLoaded(unit.to_owned()));
        };
        let FetchedUnit {
            path,
            facts,
            activity,
        } = *fetched;
        if self.unit_paths.values().any(|known| *known == facts.name) {
            return Ok(TrackedUnit::Known(facts.name));
        }
        self.unit_paths.insert(path, facts.name.clone());
        Ok(TrackedUnit::New {
            facts: Box::new(facts),
            activity,
        })
    }

    async fn changes_for(
        &mut self,
        connection: &mut BusConnection,
        signal: Signal,
    ) -> Result<Vec<BootChange>, LinkFailure> {
        let at = monotonic_now();
        Ok(match signal {
            Signal::JobNew { id, job, unit } => {
                self.queue_new_job(connection, id, &job, unit, at).await?
            }
            Signal::JobRemoved { id, unit, result } => {
                let explanation = match result {
                    JobResult::Failed => self.explain_failure(connection, unit, "failed").await?,
                    JobResult::Timeout => {
                        self.explain_failure(connection, unit, "timed out").await?
                    }
                    JobResult::Done
                    | JobResult::Skipped
                    | JobResult::Canceled
                    | JobResult::Collected
                    | JobResult::Dependency => None,
                };
                once(BootChange::FinishJob { id, result, at })
                    .chain(explanation)
                    .collect()
            }
            Signal::UnitChanged { path, activity } => {
                let Some(unit) = self.unit_paths.get(&path).cloned() else {
                    return Ok(Vec::new());
                };
                let explanation = match self.follow_failed_state(&unit, activity) {
                    FailedStateChange::Entered => {
                        self.explain_failure(connection, unit.clone(), "failed")
                            .await?
                    }
                    FailedStateChange::NotEntered => None,
                };
                once(BootChange::UpdateActivity { unit, activity })
                    .chain(explanation)
                    .collect()
            }
            Signal::BootFinished => self.boot_finished(),
        })
    }

    fn follow_failed_state(&mut self, unit: &str, activity: Activity) -> FailedStateChange {
        match activity.state {
            ActiveState::Failed if self.units_in_failed_state.insert(unit.to_owned()) => {
                FailedStateChange::Entered
            }
            ActiveState::Failed | ActiveState::Unknown => FailedStateChange::NotEntered,
            ActiveState::Activating
            | ActiveState::Active
            | ActiveState::Deactivating
            | ActiveState::Reloading
            | ActiveState::Inactive => {
                self.units_in_failed_state.remove(unit);
                FailedStateChange::NotEntered
            }
        }
    }

    async fn explain_failure(
        &mut self,
        connection: &mut BusConnection,
        unit: String,
        fallback_reason: &str,
    ) -> Result<Option<BootChange>, LinkFailure> {
        if !self.unit_paths.values().any(|known| *known == unit) {
            return Ok(None);
        }
        self.explained_failures.insert(unit.clone());
        let reason = match connection.failure_reason(&unit).await? {
            FailureReason::Explained(reason) => reason,
            FailureReason::Unexplained => fallback_reason.to_owned(),
        };
        self.pending_journal_reads
            .push(spawn_explanation(unit.clone(), reason.clone()));
        Ok(Some(BootChange::ReasonFailure { unit, reason }))
    }

    fn finished_journal_reads(&mut self) -> Vec<BootChange> {
        iter::from_fn(|| self.pending_journal_reads.next().now_or_never().flatten())
            .map(|read| read.expect(JOURNAL_READ_PANICKED))
            .collect()
    }

    async fn reload(
        &mut self,
        connection: &mut BusConnection,
        unit: &str,
    ) -> Result<TrackedUnit, LinkFailure> {
        let UnitLookup::Loaded(fetched) = connection.load_unit(unit).await? else {
            return Ok(TrackedUnit::New {
                facts: Box::new(systemd_unit_facts(
                    unit.to_owned(),
                    UnitDescription::Missing,
                    Vec::new(),
                    Vec::new(),
                    UnitTimeouts::default(),
                )),
                activity: Activity::default(),
            });
        };
        let FetchedUnit {
            path,
            facts,
            activity,
        } = *fetched;
        self.unit_paths.insert(path, facts.name.clone());
        Ok(TrackedUnit::New {
            facts: Box::new(facts),
            activity,
        })
    }

    async fn queue_new_job(
        &mut self,
        connection: &mut BusConnection,
        id: u32,
        job: &OwnedObjectPath,
        unit: String,
        at: Duration,
    ) -> Result<Vec<BootChange>, LinkFailure> {
        let kind = connection.job_type(job).await?;
        if kind == JobType::Stop && self.phase != Phase::SystemShutdown {
            return Ok(Vec::new());
        }
        let tracked = match self.track(connection, &unit).await? {
            TrackedUnit::NotLoaded(unloaded) => self.reload(connection, &unloaded).await?,
            tracked @ (TrackedUnit::Known(_) | TrackedUnit::New { .. }) => tracked,
        };
        let unit = tracked.name().to_owned();
        Ok(tracked
            .into_change()
            .into_iter()
            .chain(once(BootChange::QueueJob { id, unit, kind, at }))
            .collect())
    }
}

pub(crate) fn boot_change_stream(
    phase: Phase,
    scope: Scope,
    target: RootRequest,
) -> impl Stream<Item = FeedBatch> + 'static {
    unfold_carrying(BusFeed::new(phase, scope, target), |mut feed| async move {
        let inputs = feed.next_inputs().await?;
        Some(CarriedItem {
            item: inputs,
            state: feed,
        })
    })
    .flat_map(stream::iter)
}
