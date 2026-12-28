use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::info;

use crate::{
    boot_model::{BootProgress, BootTracker, Phase},
    screen_components::{
        console_claim::{Foreground, OwnConsole, OwnTerminalPlacement, Refresh, TerminalSwitch},
        screen_application::{BootWatch, Command},
        watch_progress::{WatchEnding, WatchProgress},
    },
    screen_settings::config_file::Timing,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplayHandoff {
    ToUnit(String),
    NotExpected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayManager {
    Running,
    NotRunning,
}

impl WatchProgress {
    fn follow_boot(&mut self, boot: &BootTracker, timing: &Timing, now: Duration) {
        if !matches!(self, Self::Watching) {
            return;
        }
        let (reached, wait) = if let Some(display_manager) = boot.started_display_manager() {
            (display_manager, timing.wait_for_display_manager)
        } else if boot.progress() == BootProgress::Finished {
            (
                boot.root.unit().unwrap_or("boot"),
                timing.keep_final_frame_for,
            )
        } else {
            return;
        };
        info!(unit = reached, "reached, handing the console over");
        *self = Self::HandingOver {
            deadline: now + wait,
        };
    }
}

impl BootTracker {
    pub(crate) fn enter_console_handover(&mut self, at: Duration) {
        if matches!(
            self.phase,
            Phase::StageTwoModuleLoading | Phase::StageTwoStartup
        ) {
            self.finish_phase(at, Phase::ConsoleHandover);
        }
    }
}

impl BootWatch {
    pub(crate) fn hand_console_over_when_reached(&mut self, now: Duration) {
        self.watch_progress.follow_boot(
            &self.boot_screen.boot_tracker,
            &self.boot_screen.screen_timing,
            now,
        );
        if matches!(self.watch_progress, WatchProgress::HandingOver { .. }) {
            let reached_at = self.boot_screen.boot_tracker.screen_clock(now);
            self.boot_screen
                .boot_tracker
                .enter_console_handover(reached_at);
        }
    }

    fn leave_console_to_another_program(&mut self) -> Vec<Command> {
        info!("another program took the console, leaving it there");
        self.console_claim.foreground_state = Foreground::StayingBehind;
        self.watch_progress = WatchProgress::Ended(WatchEnding::BootCompleted);
        vec![Command::StayInFront]
    }

    pub(crate) fn switch_terminal(&mut self, active: u16) -> Vec<Command> {
        if self.console_claim.own_console == OwnConsole::Virtual(active) {
            self.console_claim
                .own_terminal_placed(OwnTerminalPlacement::InFront);
            return Vec::new();
        }
        if self.console_claim.terminal_switched(active) == TerminalSwitch::Ignored {
            return Vec::new();
        }
        match self.watch_progress {
            WatchProgress::Watching => vec![Command::AskDisplayManagerState],
            WatchProgress::HandingOver { .. } => self.leave_console_to_another_program(),
            WatchProgress::SettlingForShell { .. } | WatchProgress::Ended(_) => Vec::new(),
        }
    }

    pub(crate) fn display_manager_answered(
        &mut self,
        display_manager: DisplayManager,
    ) -> Vec<Command> {
        if !matches!(
            self.watch_progress,
            WatchProgress::Watching | WatchProgress::HandingOver { .. }
        ) {
            return Vec::new();
        }
        match display_manager {
            DisplayManager::Running => self.leave_console_to_another_program(),
            DisplayManager::NotRunning => {
                self.console_claim.request(Refresh::Repaint);
                vec![Command::ActivateOwnTerminal]
            }
        }
    }
}
