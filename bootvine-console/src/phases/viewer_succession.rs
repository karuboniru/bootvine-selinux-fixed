use std::{
    fs::{self, File, OpenOptions},
    io, mem,
    os::{fd::AsFd, unix::fs::OpenOptionsExt},
};

use bootvine_screen::{boot_model::FinishedPhase, phases::viewer_succession::CarriedPhases};
use bootvine_service_manager::console_session_error::ConsoleSessionError;
use crossterm::{
    cursor::MoveTo,
    execute,
    terminal::{Clear, ClearType},
};
use rustix::fs::OFlags;
use tracing::warn;

use crate::console_session::{
    console_takeover::{
        BOOTVINE_TERMINAL_NUMBER, ForegroundVt, HeldTerminal, VIRTUAL_TERMINAL_PREFIX,
    },
    virtual_console_ioctls::activate_virtual_console,
};

const EARLIER_TERMINAL_RECORD: &str = "/run/bootvine/earlier-terminal";
const FINISHED_PHASES_RECORD: &str = "/run/bootvine/finished-phases.toml";

pub(crate) fn record_finished_phases(
    finished_phases: &[FinishedPhase],
) -> Result<(), ConsoleSessionError> {
    let carried = CarriedPhases {
        finished_phases: finished_phases.to_vec(),
    };
    fs::write(FINISHED_PHASES_RECORD, toml::to_string(&carried)?)?;
    Ok(())
}

pub(crate) fn recorded_finished_phases() -> Result<CarriedPhases, ConsoleSessionError> {
    let recorded = match fs::read_to_string(FINISHED_PHASES_RECORD) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(CarriedPhases::default());
        }
        read => read?,
    };
    fs::remove_file(FINISHED_PHASES_RECORD)?;
    Ok(toml::from_str(&recorded)?)
}

pub(crate) fn previous_terminal() -> Option<u16> {
    let recorded = fs::read_to_string(EARLIER_TERMINAL_RECORD).ok()?;
    let previous = recorded.trim().parse().ok()?;
    fs::remove_file(EARLIER_TERMINAL_RECORD).ok()?;
    Some(previous)
}

pub(crate) struct EarlierTerminal {
    own_terminal: File,
    earlier: u16,
}

pub(crate) enum HostedReturn {
    LeftToHost,
    ToEarlierTerminal(EarlierTerminal),
}

impl HostedReturn {
    pub(crate) fn recorded() -> io::Result<Self> {
        let recorded = match fs::read_to_string(EARLIER_TERMINAL_RECORD) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::LeftToHost),
            read => read?,
        };
        fs::remove_file(EARLIER_TERMINAL_RECORD)?;
        let mut own_terminal = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(OFlags::NOCTTY.bits().cast_signed())
            .open(format!(
                "{VIRTUAL_TERMINAL_PREFIX}{BOOTVINE_TERMINAL_NUMBER}"
            ))?;
        execute!(own_terminal, Clear(ClearType::All), MoveTo(0, 0))?;
        Ok(Self::ToEarlierTerminal(EarlierTerminal {
            own_terminal,
            earlier: recorded
                .trim()
                .parse()
                .expect("bootvine recorded the earlier virtual console as a number"),
        }))
    }
}

impl Drop for EarlierTerminal {
    fn drop(&mut self) {
        if let Err(error) = activate_virtual_console(self.own_terminal.as_fd(), self.earlier) {
            warn!(error = %error, vt = self.earlier, "could not switch back to the earlier virtual console");
        }
    }
}

impl ForegroundVt {
    fn leave_to_following_viewer(self) -> io::Result<()> {
        fs::write(EARLIER_TERMINAL_RECORD, self.previous.to_string())?;
        self.stay_switched();
        Ok(())
    }
}

impl HeldTerminal {
    pub(crate) fn leave_to_following_viewer(&mut self) -> io::Result<()> {
        match mem::replace(self, Self::StayingBehind) {
            Self::Holding(foreground) => foreground.leave_to_following_viewer(),
            kept @ (Self::Hosted(_) | Self::StayingBehind) => {
                *self = kept;
                Ok(())
            }
        }
    }
}
