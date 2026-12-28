use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::info;

use crate::{
    boot_model::{BootTracker, FinishedPhase, Phase, Scope},
    screen_components::{
        console_claim::{Foreground, OwnConsole},
        screen_application::{BootWatch, Command},
        watch_progress::{WatchEnding, WatchProgress},
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConsoleSuccessor {
    Shell,
    FollowingViewer,
    EarlierTerminal,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarriedPhases {
    pub finished_phases: Vec<FinishedPhase>,
}

impl BootTracker {
    pub fn carry_phases(&mut self, carried: CarriedPhases) {
        let starting_phase = self.phase;
        if starting_phase > Phase::ConsoleHandover {
            return;
        }
        self.finished_phases = carried
            .finished_phases
            .into_iter()
            .filter(|finished_phase| finished_phase.phase < starting_phase)
            .collect();
        self.latest_report = self
            .finished_phases
            .iter()
            .map(|finished_phase| finished_phase.reached_at)
            .fold(self.latest_report, Duration::max);
        let root_switch_left_open = self.finished_phases.last().is_some_and(|last_carried| {
            matches!(
                last_carried.phase,
                Phase::InitrdModuleLoading | Phase::InitrdStartup
            )
        });
        if root_switch_left_open && starting_phase == Phase::StageTwoModuleLoading {
            self.phase = Phase::RealRootSwitch;
        }
        self.finished_units_in_earlier_roots = self
            .finished_phases
            .iter()
            .map(|finished_phase| finished_phase.finished_units)
            .sum();
    }
}

impl BootWatch {
    pub(crate) fn terminate(&mut self) -> Vec<Command> {
        if self.watch_scope == Scope::System
            && self.console_claim.foreground_state != Foreground::StayingBehind
            && matches!(self.console_claim.own_console, OwnConsole::Virtual(_))
            && matches!(
                self.watch_progress,
                WatchProgress::Watching | WatchProgress::HandingOver { .. }
            )
        {
            return vec![Command::AskConsoleSuccessor];
        }
        self.watch_progress = WatchProgress::Ended(WatchEnding::ViewerLeft);
        Vec::new()
    }

    pub(crate) fn console_successor_answered(
        &mut self,
        successor: ConsoleSuccessor,
        now: Duration,
    ) -> Vec<Command> {
        match successor {
            ConsoleSuccessor::Shell => {
                info!("a shell is starting, leaving the failures above it");
                self.watch_progress.settle_for_shell(now);
                self.finish_when_settled()
            }
            ConsoleSuccessor::FollowingViewer => {
                info!("another viewer follows, leaving the last frame in front");
                self.watch_progress = WatchProgress::Ended(WatchEnding::ViewerFollows);
                vec![Command::LeaveFrameToFollowingViewer]
            }
            ConsoleSuccessor::EarlierTerminal => {
                self.watch_progress = WatchProgress::Ended(WatchEnding::ViewerLeft);
                Vec::new()
            }
        }
    }
}
