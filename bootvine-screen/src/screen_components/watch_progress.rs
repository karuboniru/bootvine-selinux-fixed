use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::info;

use crate::screen_components::{
    component::Component,
    screen_application::{Command, Subscription},
};

#[derive(Debug)]
pub enum WatchEnding {
    BootCompleted,
    ViewerLeft,
    ShellTookOver,
    ViewerFollows,
}

#[derive(Debug)]
pub enum WatchProgress {
    Watching,
    HandingOver { deadline: Duration },
    SettlingForShell { deadline: Duration },
    Ended(WatchEnding),
}

#[derive(Debug)]
pub enum WatchProgressMessage {
    DeadlinePassed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatusRelease {
    AtShutdown,
    Immediately,
    ByFollowingViewer,
}

impl Component for WatchProgress {
    type Message = WatchProgressMessage;
    type Action = Vec<Command>;

    fn update(&mut self, message: WatchProgressMessage, now: Duration) -> Vec<Command> {
        match message {
            WatchProgressMessage::DeadlinePassed => self.deadline_passed(now),
        }
    }
}

impl WatchProgress {
    fn deadline_passed(&mut self, now: Duration) -> Vec<Command> {
        if self.deadline().is_none_or(|deadline| now < deadline) {
            return Vec::new();
        }
        match self {
            Self::HandingOver { .. } => {
                info!("nothing took the console, switching back");
                *self = Self::Ended(WatchEnding::BootCompleted);
                Vec::new()
            }
            Self::SettlingForShell { .. } => {
                *self = Self::Ended(WatchEnding::ShellTookOver);
                vec![Command::StayInFront]
            }
            Self::Watching | Self::Ended(_) => Vec::new(),
        }
    }

    pub fn subscriptions(&self) -> impl Iterator<Item = Subscription> + use<> {
        self.deadline().map(Subscription::DeadlineAt).into_iter()
    }

    #[must_use]
    pub fn deadline(&self) -> Option<Duration> {
        match self {
            Self::HandingOver { deadline } | Self::SettlingForShell { deadline } => Some(*deadline),
            Self::Watching | Self::Ended(_) => None,
        }
    }
}
