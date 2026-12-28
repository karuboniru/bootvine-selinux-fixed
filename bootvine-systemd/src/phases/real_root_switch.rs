use std::os::fd::OwnedFd;

use bootvine_screen::boot_model::Phase;
use rustix::{
    fs::{Mode, OFlags, open},
    io::Errno,
    process::{chdir, chroot, fchdir},
};
use tracing::warn;

use crate::{boot_feed::BootTracker, link_error::LinkFailure};

const SYSROOT: &str = "/sysroot";
pub(crate) const SWITCH_ROOT_UNIT: &str = "initrd-switch-root.service";
pub(crate) const INITRD_RELEASE: &str = "/etc/initrd-release";

pub(crate) struct Sysroot {
    directory: OwnedFd,
}

impl Sysroot {
    pub(crate) fn hold() -> Result<Self, Errno> {
        let directory = open(
            SYSROOT,
            OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self { directory })
    }

    pub(crate) fn enter(&self) -> Result<(), Errno> {
        fchdir(&self.directory)?;
        chroot(".")?;
        chdir("/")
    }
}

pub(crate) enum RootSwitch {
    NotQueued,
    Queued(Sysroot),
}

pub(crate) enum RootSwitchOutcome {
    EnteredNewRoot,
    NotQueued,
}

impl BootTracker {
    pub(crate) fn arm_root_switch<'unit>(
        &mut self,
        mut queued_units: impl Iterator<Item = &'unit str>,
    ) -> Result<(), LinkFailure> {
        if matches!(
            self.phase,
            Phase::InitrdModuleLoading | Phase::InitrdStartup
        ) && matches!(self.root_switch, RootSwitch::NotQueued)
            && queued_units.any(|unit| unit == SWITCH_ROOT_UNIT)
        {
            match Sysroot::hold() {
                Err(Errno::NOENT) => warn!("the initrd has no new root to follow"),
                held_sysroot => self.root_switch = RootSwitch::Queued(held_sysroot?),
            }
        }
        Ok(())
    }

    pub(crate) fn follow_root_switch(&mut self) -> Result<RootSwitchOutcome, Errno> {
        let RootSwitch::Queued(sysroot) = &self.root_switch else {
            return Ok(RootSwitchOutcome::NotQueued);
        };
        sysroot.enter()?;
        self.root_switch = RootSwitch::NotQueued;
        self.unit_paths.clear();
        self.explained_failures.clear();
        self.units_in_failed_state.clear();
        self.phase = Phase::StageTwoModuleLoading;
        Ok(RootSwitchOutcome::EnteredNewRoot)
    }
}
