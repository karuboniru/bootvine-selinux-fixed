use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{Activity, BootTracker, FailureCause, JobResult, JobType, RunEnding, UnitFacts};
use crate::phases::console_handover::DisplayHandoff;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BootChange {
    TrackUnit {
        facts: UnitFacts,
        activity: Activity,
    },
    UpdateActivity {
        unit: String,
        activity: Activity,
    },
    QueueJob {
        id: u32,
        unit: String,
        kind: JobType,
        at: Duration,
    },
    FinishJob {
        id: u32,
        result: JobResult,
        at: Duration,
    },
    ReasonFailure {
        unit: String,
        reason: String,
    },
    ExplainFailure {
        unit: String,
        cause: FailureCause,
    },
    SetRoot(String),
    SetHandoff(String),
    SetOrigin(Duration),
    SwitchRoot {
        at: Duration,
    },
    ManagerConnected {
        at: Duration,
    },
    ForgetJobs,
    ManagerExited {
        at: Duration,
    },
    BootFinished,
}

impl BootTracker {
    #[must_use]
    pub fn screen_clock(&self, now: Duration) -> Duration {
        now.max(self.latest_report)
    }

    pub fn apply(&mut self, changes: Vec<BootChange>) {
        changes.into_iter().for_each(|change| self.update(change));
        self.follow_module_loading();
    }

    pub fn update(&mut self, change: BootChange) {
        match change {
            BootChange::TrackUnit { facts, activity } => self.track_unit(facts, activity),
            BootChange::UpdateActivity { unit, activity } => self.update_activity(&unit, activity),
            BootChange::QueueJob { id, unit, kind, at } => self.queue_job(id, &unit, kind, at),
            BootChange::FinishJob { id, result, at } => self.finish_job(id, result, at),
            BootChange::ReasonFailure { unit, reason } => self.reason_failure(&unit, reason),
            BootChange::ExplainFailure { unit, cause } => self.explain_failure(&unit, cause),
            BootChange::SetRoot(root) => self.set_root(root),
            BootChange::SetHandoff(unit) => {
                if let DisplayHandoff::ToUnit(handoff_unit) = &mut self.handoff {
                    *handoff_unit = unit;
                }
            }
            BootChange::SetOrigin(origin) => {
                self.origin = origin;
                self.latest_report = self.latest_report.max(origin);
            }
            BootChange::SwitchRoot { at } => self.switch_root(at),
            BootChange::ManagerConnected { at } => self.connect_in_real_root(at),
            BootChange::ForgetJobs => self.forget_jobs(),
            BootChange::ManagerExited { at } => {
                let at = at.max(self.origin);
                self.latest_report = self.latest_report.max(at);
                self.run_ending = RunEnding::ManagerExited { at };
            }
            BootChange::BootFinished => self.run_ending = RunEnding::BootFinished,
        }
    }
}
