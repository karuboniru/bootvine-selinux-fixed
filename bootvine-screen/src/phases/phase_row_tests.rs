use std::{rc::Rc, time::Duration};

use ratatui_core::{buffer::Buffer, layout::Rect, widgets::Widget};

use crate::{
    boot_model::{
        BootChange, BootTracker, FinishedPhase, JobResult, Phase, Scope, boot_origin::BootOrigin,
    },
    boot_test_fixtures::{queue_unit, test_vocabulary, waiting},
    boot_view::{BootView, ScreenLook, ShownPrompt},
    phases::viewer_succession::CarriedPhases,
    screen_components::{
        boot_screen::BootScreen,
        component::{Component, Viewed},
        console_claim::{ConsoleClaim, Foreground, MarkerPresence, OwnConsole},
        prompt::Prompt,
        screen_application::{BootWatch, Message, ScreenView, Subscription},
        watch_progress::WatchProgress,
    },
    screen_glyphs::Glyphs,
    screen_settings::{color_scheme::Colors, config_file::Timing},
};

const MODULE_LOADER: &str = "systemd-modules-load.service";

fn seconds(count: u64) -> Duration {
    Duration::from_secs(count)
}

fn finished_labels(state: &BootTracker) -> Vec<&'static str> {
    state
        .finished_phases
        .iter()
        .map(|finished_phase| finished_phase.phase.label())
        .collect()
}

fn initrd_until_real_root() -> BootTracker {
    let mut state = BootTracker::new(Phase::InitrdModuleLoading, &test_vocabulary());
    queue_unit(&mut state, 1, waiting(MODULE_LOADER, &[]), Duration::ZERO);
    queue_unit(&mut state, 2, waiting("udev.service", &[]), Duration::ZERO);
    state.apply(vec![BootChange::FinishJob {
        id: 1,
        result: JobResult::Done,
        at: seconds(1),
    }]);
    state.apply(vec![
        BootChange::FinishJob {
            id: 2,
            result: JobResult::Done,
            at: seconds(2),
        },
        BootChange::SwitchRoot { at: seconds(3) },
    ]);
    state
}

#[test]
fn module_loading_ends_when_the_loader_finishes() {
    let mut state = BootTracker::new(Phase::InitrdModuleLoading, &test_vocabulary());
    queue_unit(&mut state, 1, waiting(MODULE_LOADER, &[]), Duration::ZERO);
    state.apply(Vec::new());
    assert_eq!(state.phase, Phase::InitrdModuleLoading);
    state.apply(vec![BootChange::FinishJob {
        id: 1,
        result: JobResult::Done,
        at: seconds(1),
    }]);
    assert_eq!(state.phase, Phase::InitrdStartup);
    assert_eq!(state.finished_phases[0].reached_at, seconds(1));
}

#[test]
fn every_phase_until_stage_two_leaves_a_row_with_its_own_unit_count() {
    let mut state = initrd_until_real_root();
    state.apply(vec![BootChange::ManagerConnected { at: seconds(4) }]);
    assert_eq!(
        finished_labels(&state),
        ["Initrd: systemd-modules-load", "Initrd", "Root switch"]
    );
    let unit_counts: Vec<usize> = state
        .finished_phases
        .iter()
        .map(|finished_phase| finished_phase.finished_units)
        .collect();
    assert_eq!(unit_counts, [1, 1, 0]);
    assert_eq!(state.phase, Phase::StageTwoModuleLoading);
    assert_eq!(state.tally().done, 2);
}

#[test]
fn the_console_handover_closes_the_stage_two_row_once() {
    let mut state = BootTracker::new(Phase::StageTwoStartup, &test_vocabulary());
    state.enter_console_handover(seconds(5));
    state.enter_console_handover(seconds(6));
    assert_eq!(finished_labels(&state), ["Stage 2"]);
    assert_eq!(state.phase, Phase::ConsoleHandover);
}

#[test]
fn a_following_viewer_keeps_the_rows_of_earlier_phases() {
    let leaving_viewer = initrd_until_real_root();
    let mut following_viewer = BootTracker::new(Phase::StageTwoModuleLoading, &test_vocabulary());
    following_viewer.carry_phases(CarriedPhases {
        finished_phases: leaving_viewer.finished_phases,
    });
    assert_eq!(following_viewer.phase, Phase::RealRootSwitch);
    assert_eq!(following_viewer.screen_clock(Duration::ZERO), seconds(3));
    following_viewer.apply(vec![BootChange::ManagerConnected { at: seconds(4) }]);
    assert_eq!(
        finished_labels(&following_viewer),
        ["Initrd: systemd-modules-load", "Initrd", "Root switch"]
    );
    assert_eq!(following_viewer.tally().done, 2);
}

#[test]
fn the_root_switch_keeps_animating_until_a_following_viewer_connects() {
    let watching = |state, now| BootWatch {
        boot_screen: BootScreen::new(state, Timing::default(), now),
        boot_origin: BootOrigin::default(),
        screen_colors: Colors::default(),
        watch_scope: Scope::System,
        password_prompt: Prompt::default(),
        console_claim: ConsoleClaim::new(
            OwnConsole::Virtual(12),
            Foreground::Holding,
            MarkerPresence::Absent,
            Default::default(),
        ),
        watch_progress: WatchProgress::Watching,
    };
    let draw = |watcher: &BootWatch, now| {
        assert!(watcher.subscriptions().contains(&Subscription::FrameTicks));
        let ScreenView::Boot(view) = watcher.view(now) else {
            panic!("the viewer is drawing boot frames");
        };
        frame_rows(view, 24)
    };
    let mut initrd = watching(
        BootTracker::new(Phase::InitrdModuleLoading, &test_vocabulary()),
        seconds(2),
    );
    let switch_started = seconds(3);
    let _ = initrd.update(
        Message::Boot(vec![BootChange::SwitchRoot { at: switch_started }]),
        switch_started,
    );

    let first_tick = Duration::from_millis(4100);
    let _ = initrd.update(Message::Tick, first_tick);
    let first_frame = draw(&initrd, first_tick);
    assert!(first_frame[0].ends_with("4.1s"));
    assert!(
        first_frame
            .iter()
            .any(|row| { row.contains("Root switch /") && row.trim_end().ends_with("1.10s") })
    );

    let handoff_at = Duration::from_millis(8200);
    let _ = initrd.update(Message::Tick, handoff_at);
    let last_frame = draw(&initrd, handoff_at);
    assert!(last_frame[0].ends_with("8.2s"));
    assert!(
        last_frame
            .iter()
            .any(|row| { row.contains("Root switch -") && row.trim_end().ends_with("5.20s") })
    );
    let glyphs = &initrd.console_claim.console_look.glyph_table;
    let running_label = format!("{} Root switch", glyphs.running_mark);
    let bar_length = |rows: &[String]| {
        rows.iter()
            .find(|row| row.contains(&running_label))
            .expect("the root switch is growing on the timeline")
            .matches(glyphs.bead)
            .count()
    };
    assert!(bar_length(&last_frame) > bar_length(&first_frame));

    let mut carried = BootTracker::new(Phase::StageTwoModuleLoading, &test_vocabulary());
    carried.carry_phases(CarriedPhases {
        finished_phases: initrd.boot_screen.boot_tracker.finished_phases.clone(),
    });
    let mut host = watching(carried, handoff_at);
    assert_eq!(draw(&host, handoff_at), last_frame);
    let host_tick = seconds(9);
    let _ = host.update(Message::Tick, host_tick);
    assert!(draw(&host, host_tick)[0].ends_with("9.0s"));

    let connected = seconds(10);
    let _ = host.update(
        Message::Boot(vec![
            BootChange::ManagerConnected { at: connected },
            BootChange::SetOrigin(Duration::ZERO),
        ]),
        connected,
    );
    let frame = draw(&host, connected);
    assert!(frame[0].ends_with("10.0s"));
    assert!(
        frame
            .iter()
            .any(|row| row.contains("Root switch (0 units)"))
    );
    let root_switch = host
        .boot_screen
        .boot_tracker
        .finished_phases
        .last()
        .expect("the host connection finished the root switch");
    assert_eq!(root_switch.phase, Phase::RealRootSwitch);
    assert_eq!(root_switch.started_at, switch_started);
    assert_eq!(root_switch.reached_at, connected);
}

#[test]
fn a_shutdown_viewer_carries_no_boot_rows() {
    let mut shutdown_viewer = BootTracker::new(Phase::SystemShutdown, &test_vocabulary());
    shutdown_viewer.carry_phases(CarriedPhases {
        finished_phases: vec![FinishedPhase {
            phase: Phase::StageTwoStartup,
            finished_units: 3,
            failed_units: 0,
            started_at: seconds(1),
            reached_at: seconds(2),
        }],
    });
    assert_eq!(finished_labels(&shutdown_viewer), [""; 0]);
}

#[test]
fn labels_of_earlier_versions_still_name_a_phase() {
    let parsed: Vec<Phase> = ["Initrd", "Stage 2", "Shutdown", "User"]
        .into_iter()
        .map(|label| label.parse().expect("an earlier version logged this label"))
        .collect();
    assert_eq!(
        parsed,
        [
            Phase::InitrdStartup,
            Phase::StageTwoStartup,
            Phase::SystemShutdown,
            Phase::UserSessionStartup
        ]
    );
}

fn drawn_rows(state: &BootTracker, now: Duration, screen_height: u16) -> Vec<String> {
    let mut boot_screen = BootScreen::new(state.clone(), Timing::default(), now);
    boot_screen.project(now);
    let view = BootView {
        boot_tracker: &boot_screen.boot_tracker,
        boot_projection: boot_screen.boot_projection(),
        screen_timing: &boot_screen.screen_timing,
        screen_look: ScreenLook {
            screen_colors: Colors::default(),
            glyph_table: Rc::new(Glyphs::default()),
        },
        drawn_at: now,
        boot_origin: &BootOrigin::default(),
        password_prompt: ShownPrompt::Hidden,
    };
    frame_rows(view, screen_height)
}

fn frame_rows(view: BootView<'_>, screen_height: u16) -> Vec<String> {
    let area = Rect::new(0, 0, 120, screen_height);
    let mut drawn = Buffer::empty(area);
    view.render(area, &mut drawn);
    area.rows()
        .map(|row| {
            row.columns()
                .map(|cell| drawn[(cell.x, cell.y)].symbol().to_owned())
                .collect()
        })
        .collect()
}

#[test]
fn a_phase_row_puts_its_kind_and_description_in_the_columns_of_the_units() {
    let mut state = initrd_until_real_root();
    state.apply(vec![BootChange::ManagerConnected { at: seconds(4) }]);
    queue_unit(
        &mut state,
        3,
        waiting("multi-user.target", &["app.service"]),
        seconds(4),
    );
    queue_unit(&mut state, 4, waiting("app.service", &[]), seconds(4));
    state.set_root("multi-user.target".to_owned());
    let rows = drawn_rows(&state, seconds(5), 16);
    let column_of = |row_text: &str, cell_text: &str| {
        rows.iter()
            .find(|row| row.contains(row_text))
            .and_then(|row| {
                row.find(cell_text)
                    .map(|start| row[..start].chars().count())
            })
            .unwrap_or_else(|| panic!("{cell_text} in the row of {row_text}, drawn {rows:#?}"))
    };
    assert_eq!(
        column_of("Root switch", "Phase"),
        column_of("[ ] app", "Service"),
        "drawn {rows:#?}"
    );
    assert_eq!(
        column_of("Stage 2: systemd-modules-load", "Phase"),
        column_of("[ ] app", "Service"),
        "drawn {rows:#?}"
    );
    assert_eq!(
        column_of("Kind", "Unit"),
        column_of("multi-user.target", "multi-user.target"),
        "drawn {rows:#?}"
    );
    assert_eq!(
        column_of("Kind", "Phase"),
        column_of(
            "Initrd: systemd-modules-load",
            "Initrd: systemd-modules-load"
        ),
        "drawn {rows:#?}"
    );
    assert_eq!(
        column_of("Initrd: systemd-modules-load", "Loads the kernel"),
        column_of("Kind", "Description"),
        "drawn {rows:#?}"
    );
}

#[test]
fn a_finished_phase_keeps_its_units_below_its_row_on_a_tall_screen() {
    let mut state = initrd_until_real_root();
    state.apply(vec![BootChange::ManagerConnected { at: seconds(4) }]);
    queue_unit(&mut state, 3, waiting("app.service", &[]), seconds(4));
    let rows = drawn_rows(&state, seconds(5), 40);
    let row_of = |row_text: &str| {
        rows.iter()
            .position(|row| row.contains(row_text))
            .unwrap_or_else(|| panic!("a row with {row_text}, drawn {rows:#?}"))
    };
    assert_eq!(
        row_of("[√] systemd-modules-load"),
        row_of("Initrd: systemd-modules-load (1 unit)") + 1,
        "drawn {rows:#?}"
    );
    assert_eq!(
        row_of("[√] udev"),
        row_of("Initrd (1 unit)") + 1,
        "drawn {rows:#?}"
    );
    assert_eq!(
        row_of("Root switch"),
        row_of("[√] udev") + 1,
        "drawn {rows:#?}"
    );
    let short_rows = drawn_rows(&state, seconds(5), 8);
    assert!(
        short_rows.iter().all(|row| !row.contains("[√] udev")),
        "drawn {short_rows:#?}"
    );
    assert!(
        short_rows.iter().any(|row| row.contains("Root switch")),
        "drawn {short_rows:#?}"
    );
}
