mod boot_change;
pub mod boot_origin;
mod forest_layout;
#[cfg(test)]
mod job_accounting_tests;
mod job_ingestion;
mod journal_classification;
#[cfg(test)]
mod timestamp_order_tests;
mod unit_facts;
mod unit_status;
#[cfg(test)]
mod waiting_forest_tests;
mod waiting_graph;

use std::{collections::HashMap, error::Error, fmt, str::FromStr, time::Duration};

use serde::{Deserialize, Serialize};

pub use self::{
    boot_change::BootChange,
    forest_layout::{BootTreeNode, FinishedPhaseTree, RootTargetProgress, UnitSummary},
    unit_facts::{
        ActiveState, Activity, JobResult, JobType, RunDeadline, TimeLimit, TransitionTime,
        UnitDescription, UnitFacts, UnitKind, UnitTimeouts,
    },
    unit_status::UnitStatus,
};
use crate::phases::{console_handover::DisplayHandoff, kernel_module_loading::ModuleLoading};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootRequest {
    Named(String),
    ManagerDefault,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    System,
    User,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Phase {
    InitrdModuleLoading,
    InitrdStartup,
    RealRootSwitch,
    StageTwoModuleLoading,
    StageTwoStartup,
    ConsoleHandover,
    SystemShutdown,
    UserSessionStartup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunRequest {
    Boot,
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootProgress {
    InProgress,
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConsolePrompt {
    Showing,
    Absent,
}

impl Phase {
    const ALL: [Self; 8] = [
        Self::InitrdModuleLoading,
        Self::InitrdStartup,
        Self::RealRootSwitch,
        Self::StageTwoModuleLoading,
        Self::StageTwoStartup,
        Self::ConsoleHandover,
        Self::SystemShutdown,
        Self::UserSessionStartup,
    ];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::InitrdModuleLoading => "Initrd: systemd-modules-load",
            Self::InitrdStartup => "Initrd",
            Self::RealRootSwitch => "Root switch",
            Self::StageTwoModuleLoading => "Stage 2: systemd-modules-load",
            Self::StageTwoStartup => "Stage 2",
            Self::ConsoleHandover => "Hand-over",
            Self::SystemShutdown => "Shutdown",
            Self::UserSessionStartup => "User",
        }
    }

    #[must_use]
    pub fn description(self) -> &'static str {
        match self {
            Self::InitrdModuleLoading => "Loads the kernel modules listed for the initrd",
            Self::InitrdStartup => "Devices appear, the root file system is unlocked and mounted",
            Self::RealRootSwitch => "systemd re-executes itself from the root file system",
            Self::StageTwoModuleLoading => "Loads the kernel modules listed for the system",
            Self::StageTwoStartup => "Mounts, network and services up to the default target",
            Self::ConsoleHandover => "The display manager or a login prompt takes the console",
            Self::SystemShutdown => "Services stop, then file systems unmount",
            Self::UserSessionStartup => "Services of the user session up to its default target",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownPhaseLabel;

impl fmt::Display for UnknownPhaseLabel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("no phase has this label")
    }
}

impl Error for UnknownPhaseLabel {}

impl FromStr for Phase {
    type Err = UnknownPhaseLabel;

    fn from_str(label: &str) -> Result<Self, UnknownPhaseLabel> {
        Self::ALL
            .into_iter()
            .find(|phase| phase.label() == label)
            .ok_or(UnknownPhaseLabel)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PendingJob {
    id: u32,
    queued_at: Duration,
    job_type: JobType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobFailure {
    Failed,
    Timeout,
    Dependency,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureCause {
    pub reason: String,
    pub journal_excerpt: JournalExcerpt,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JournalExcerpt {
    Lines(Vec<JournalLine>),
    Unreadable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalLine {
    pub severity: LineSeverity,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineSeverity {
    Error,
    Warning,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FailureExplanation {
    Unexplained,
    Reasoned(String),
    Explained(FailureCause),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailedUnit {
    pub unit: String,
    pub label: String,
    pub failure: JobFailure,
    pub explanation: FailureExplanation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobProgress {
    NoJob,
    Pending(PendingJob),
    Removed {
        job_type: JobType,
        result: JobResult,
        at: Duration,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct UnitRecord {
    pub(crate) facts: UnitFacts,
    pub(crate) activity: Activity,
    pub(crate) progress: JobProgress,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    pub done: usize,
    pub running: usize,
    pub waiting: usize,
    pub failed: usize,
}

#[derive(Clone, Copy, Debug)]
pub enum JournalLines {
    Awaited,
    Complete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunOutcome {
    Ended,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunEnding {
    Ongoing,
    BootFinished,
    ManagerExited { at: Duration },
}

#[derive(Clone, Debug)]
pub struct FinishedRun {
    pub label: String,
    pub started_at: Duration,
    pub finished_at: Duration,
    pub outcome: RunOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishedPhase {
    pub phase: Phase,
    pub finished_units: usize,
    pub failed_units: usize,
    pub started_at: Duration,
    pub reached_at: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Root {
    Unresolved,
    Awaiting(String),
    Queued(String),
}

impl Root {
    #[must_use]
    pub fn unit(&self) -> Option<&str> {
        match self {
            Self::Unresolved => None,
            Self::Awaiting(unit) | Self::Queued(unit) => Some(unit),
        }
    }
}

#[derive(Clone, Debug)]
pub struct BootTracker {
    pub phase: Phase,
    pub origin: Duration,
    pub root: Root,
    pub failed: Vec<FailedUnit>,
    pub finished_phases: Vec<FinishedPhase>,
    pub finished_phase_trees: Vec<FinishedPhaseTree>,
    pub finished_runs: Vec<FinishedRun>,
    pub handoff: DisplayHandoff,
    pub run_ending: RunEnding,
    pub shutdown_successor: String,
    pub(crate) module_loading: ModuleLoading,
    pub(crate) finished_units_in_earlier_roots: usize,
    pub(crate) finished_units_in_closed_phases: usize,
    pub(crate) failed_units_in_closed_phases: usize,
    pub(crate) shell_units: Vec<String>,
    pub(crate) units: HashMap<String, UnitRecord>,
    pub(crate) jobs: HashMap<u32, String>,
    pub(crate) latest_report: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagerVocabulary {
    pub module_loading: ModuleLoading,
    pub handoff_unit: String,
    pub shell_units: Vec<String>,
    pub shutdown_successor: String,
}
