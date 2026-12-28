use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActiveState {
    #[default]
    Unknown,
    Activating,
    Active,
    Deactivating,
    Reloading,
    Failed,
    Inactive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobResult {
    Done,
    Skipped,
    Canceled,
    Collected,
    Timeout,
    Dependency,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimeLimit {
    Within(Duration),
    #[default]
    Unlimited,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RunDeadline {
    At(Duration),
    Unlimited,
}

impl TimeLimit {
    pub(super) fn deadline_from(self, started_at: Duration) -> RunDeadline {
        match self {
            Self::Within(limit) => RunDeadline::At(started_at + limit),
            Self::Unlimited => RunDeadline::Unlimited,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionTime {
    At(Duration),
    #[default]
    Unreported,
}

impl TransitionTime {
    fn or(self, earlier_report: Self) -> Self {
        match self {
            Self::At(_) => self,
            Self::Unreported => earlier_report,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnitDescription {
    Text(String),
    #[default]
    Missing,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitTimeouts {
    pub start: TimeLimit,
    pub stop: TimeLimit,
    pub job: TimeLimit,
    pub job_running: TimeLimit,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitFacts {
    pub name: String,
    pub short_name: String,
    pub kind: UnitKind,
    pub description: UnitDescription,
    pub after: Vec<String>,
    pub before: Vec<String>,
    pub timeouts: UnitTimeouts,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    pub state: ActiveState,
    pub inactive_exit: TransitionTime,
    pub active_enter: TransitionTime,
    pub active_exit: TransitionTime,
}

impl Activity {
    pub(super) fn reported_times(self) -> impl Iterator<Item = Duration> {
        [self.inactive_exit, self.active_enter, self.active_exit]
            .into_iter()
            .filter_map(|transition| match transition {
                TransitionTime::At(at) => Some(at),
                TransitionTime::Unreported => None,
            })
    }

    pub(super) fn merge(self, newer: Self) -> Self {
        Self {
            state: match newer.state {
                ActiveState::Unknown => self.state,
                known_state @ (ActiveState::Activating
                | ActiveState::Active
                | ActiveState::Deactivating
                | ActiveState::Reloading
                | ActiveState::Failed
                | ActiveState::Inactive) => known_state,
            },
            inactive_exit: newer.inactive_exit.or(self.inactive_exit),
            active_enter: newer.active_enter.or(self.active_enter),
            active_exit: newer.active_exit.or(self.active_exit),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobType {
    Stop,
    Unknown,
    Start,
    Restart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnitKind {
    Service,
    Target,
    Socket,
    Mount,
    Automount,
    Device,
    Swap,
    Path,
    Timer,
    Slice,
    Scope,
    Other,
}

impl UnitKind {
    #[must_use]
    pub fn tag(self) -> Option<&'static str> {
        match self {
            Self::Other => None,
            Self::Service => Some("Service"),
            Self::Target => Some("Target"),
            Self::Socket => Some("Socket"),
            Self::Mount => Some("Mount"),
            Self::Automount => Some("Automount"),
            Self::Device => Some("Device"),
            Self::Swap => Some("Swap"),
            Self::Path => Some("Path"),
            Self::Timer => Some("Timer"),
            Self::Slice => Some("Slice"),
            Self::Scope => Some("Scope"),
        }
    }
}

impl From<&str> for UnitKind {
    fn from(unit_name: &str) -> Self {
        match unit_name.rsplit_once('.').map(|(_, suffix)| suffix) {
            Some("service") => Self::Service,
            Some("target") => Self::Target,
            Some("socket") => Self::Socket,
            Some("mount") => Self::Mount,
            Some("automount") => Self::Automount,
            Some("device") => Self::Device,
            Some("swap") => Self::Swap,
            Some("path") => Self::Path,
            Some("timer") => Self::Timer,
            Some("slice") => Self::Slice,
            Some("scope") => Self::Scope,
            _ => Self::Other,
        }
    }
}

impl From<&str> for ActiveState {
    fn from(state_name: &str) -> Self {
        match state_name {
            "activating" => Self::Activating,
            "active" => Self::Active,
            "deactivating" => Self::Deactivating,
            "reloading" => Self::Reloading,
            "failed" => Self::Failed,
            _ => Self::Inactive,
        }
    }
}

impl From<&str> for JobResult {
    fn from(result_name: &str) -> Self {
        match result_name {
            "done" => Self::Done,
            "skipped" => Self::Skipped,
            "canceled" => Self::Canceled,
            "collected" => Self::Collected,
            "timeout" => Self::Timeout,
            "dependency" => Self::Dependency,
            _ => Self::Failed,
        }
    }
}

impl From<&str> for JobType {
    fn from(type_name: &str) -> Self {
        match type_name {
            "stop" => Self::Stop,
            "restart" => Self::Restart,
            _ => Self::Start,
        }
    }
}

fn description_label(facts: &UnitFacts) -> Option<&String> {
    match (&facts.description, facts.kind) {
        (
            UnitDescription::Text(description),
            UnitKind::Device | UnitKind::Mount | UnitKind::Swap | UnitKind::Automount,
        ) => Some(description),
        _ => None,
    }
}

pub(super) fn display_label(facts: &UnitFacts) -> String {
    description_label(facts).map_or_else(|| facts.short_name.clone(), Clone::clone)
}

pub(super) fn shown_description(facts: &UnitFacts) -> UnitDescription {
    let UnitDescription::Text(description) = &facts.description else {
        return UnitDescription::Missing;
    };
    if description_label(facts).is_some()
        || *description == facts.name
        || description.eq_ignore_ascii_case(&display_label(facts))
    {
        return UnitDescription::Missing;
    }
    facts.description.clone()
}
