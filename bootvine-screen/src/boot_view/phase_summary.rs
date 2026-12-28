use std::time::Duration;

use ratatui_core::{
    buffer::Buffer,
    layout::Rect,
    style::Stylize,
    text::{Line, Span},
    widgets::Widget,
};
use ratatui_widgets::table::{Row, Table};

use super::{
    RUNNING_ELAPSED,
    screen_spacing::{COLUMN_GAP_WIDTH, TEXT_ROW_HEIGHT, text_width},
    unit_count,
    unit_tree::{Columns, TIMEOUT_HEADER, TreeConnectors, UnitLabels, spinner_at},
};
use crate::{
    boot_model::{BootTracker, Phase, Root, RunEnding},
    screen_glyphs::Glyphs,
    screen_settings::color_scheme::PhaseColors,
};

const AWAITING_MANAGER: &str = "waiting for the system manager";

pub(crate) struct PhaseSummary<'a> {
    pub state: &'a BootTracker,
    pub now: Duration,
    pub colors: &'a PhaseColors,
    pub glyphs: &'a Glyphs,
}

pub(crate) struct CurrentPhaseRow {
    pub label: Line<'static>,
    pub kind: Line<'static>,
    pub description: Span<'static>,
    pub elapsed: Line<'static>,
}

impl PhaseSummary<'_> {
    pub(crate) fn height(&self) -> u16 {
        u16::try_from(self.state.finished_phases.len())
            .expect("a boot passes fewer phases than a terminal has rows")
            + TEXT_ROW_HEIGHT
    }

    fn finished_phase_cells(&self) -> Vec<FinishedPhaseCells> {
        let connectors = TreeConnectors::from(self.glyphs.tree);
        self.state
            .finished_phases
            .iter()
            .map(|finished_phase| FinishedPhaseCells {
                branch: connectors
                    .branch
                    .trim_end()
                    .to_owned()
                    .fg(self.colors.branches),
                label: finished_phase.phase.label().fg(self.colors.finished_label),
                kind: format!(
                    "{}Phase",
                    self.glyphs.icons.phase_icon(finished_phase.phase)
                )
                .fg(self.colors.description),
                description: finished_phase
                    .phase
                    .description()
                    .fg(self.colors.description),
                took: RUNNING_ELAPSED
                    .unsigned_duration_to_string(
                        &finished_phase
                            .reached_at
                            .checked_sub(finished_phase.started_at)
                            .expect("reported timestamps are kept at or after the origin"),
                    )
                    .fg(self.colors.finished_time),
                units: format!(" ({}", unit_count(finished_phase.finished_units))
                    .fg(self.colors.unit_count),
                failed: if finished_phase.failed_units > 0 {
                    format!(
                        ", {} {} failed",
                        self.glyphs.failed, finished_phase.failed_units
                    )
                    .fg(self.colors.failed_count)
                    .bold()
                } else {
                    Span::default()
                },
                units_end: ")".fg(self.colors.unit_count),
            })
            .collect()
    }

    pub(crate) fn current_phase(&self) -> CurrentPhaseRow {
        let started_at = self.state.phase_started_at();
        let shown_until = match self.state.run_ending {
            RunEnding::ManagerExited { at } => at.max(started_at),
            RunEnding::Ongoing | RunEnding::BootFinished => self.now,
        };
        let elapsed = RUNNING_ELAPSED.unsigned_duration_to_string(
            &shown_until
                .checked_sub(started_at)
                .expect("the screen clock never runs behind a reported timestamp"),
        );
        let description = match (self.state.phase, self.state.run_ending) {
            (_, RunEnding::ManagerExited { .. }) => {
                format!("Handing over to {}", self.state.shutdown_successor)
            }
            (Phase::ConsoleHandover, RunEnding::Ongoing | RunEnding::BootFinished) => format!(
                "Handing the console to {}",
                self.state
                    .started_display_manager()
                    .unwrap_or("the login prompt")
            ),
            (
                Phase::InitrdModuleLoading
                | Phase::InitrdStartup
                | Phase::RealRootSwitch
                | Phase::StageTwoModuleLoading
                | Phase::StageTwoStartup
                | Phase::SystemShutdown
                | Phase::UserSessionStartup,
                RunEnding::Ongoing | RunEnding::BootFinished,
            ) => self.state.phase.description().to_owned(),
        };
        CurrentPhaseRow {
            label: Line::from(vec![
                TreeConnectors::from(self.glyphs.tree)
                    .last_branch
                    .fg(self.colors.branches),
                self.state.phase.label().fg(self.colors.current).bold(),
                if self.state.root == Root::Unresolved {
                    let divider = if self.state.phase == Phase::RealRootSwitch {
                        spinner_at(self.now, self.glyphs.spinner)
                    } else {
                        self.glyphs.separator
                    };
                    format!(" {divider} {AWAITING_MANAGER}").fg(self.colors.current)
                } else {
                    Span::default()
                },
            ]),
            kind: Line::from(format!(
                "{}Phase",
                self.glyphs.icons.phase_icon(self.state.phase)
            ))
            .fg(self.colors.description),
            description: description.fg(self.colors.description),
            elapsed: Line::from(elapsed).fg(self.colors.current).right_aligned(),
        }
    }
}

impl PhaseSummary<'_> {
    pub(crate) fn column_names(&self, columns: &Columns, unit_labels: UnitLabels) -> Row<'static> {
        let column_name = |name: &'static str| Line::from(name).fg(self.colors.description);
        let phase_indent = text_width(&TreeConnectors::from(self.glyphs.tree).branch);
        let phase_name_width = usize::from(match unit_labels {
            UnitLabels::StartingAt(unit_label_column) => {
                unit_label_column.max(phase_indent) - phase_indent
            }
            UnitLabels::NotDrawn => 0,
        });
        let unit_name = match unit_labels {
            UnitLabels::StartingAt(_) => "Unit",
            UnitLabels::NotDrawn => "",
        };
        Row::new(columns.shown([
            Line::from(vec![
                format!(
                    "{:<phase_indent$}",
                    TreeConnectors::from(self.glyphs.tree)
                        .passing_trunk
                        .trim_end(),
                    phase_indent = usize::from(phase_indent),
                )
                .fg(self.colors.branches),
                format!("{:<phase_name_width$}{unit_name}", "Phase").fg(self.colors.description),
            ]),
            column_name("Kind"),
            column_name("Description"),
            column_name("Running").right_aligned(),
            column_name(TIMEOUT_HEADER).right_aligned(),
        ]))
    }

    pub(crate) fn finished_phase_rows(&self, columns: &Columns) -> Vec<Row<'static>> {
        self.finished_phase_cells()
            .into_iter()
            .map(|cells| {
                Row::new(columns.shown([
                    Line::from(vec![
                        cells.branch,
                        Span::from(" "),
                        cells.label,
                        cells.units,
                        cells.failed,
                        cells.units_end,
                    ]),
                    Line::from(cells.kind),
                    Line::from(
                        Span::styled(
                            columns.fitted_description(
                                &cells.description.content,
                                self.glyphs.ellipsis,
                            ),
                            cells.description.style,
                        ),
                    ),
                    Line::from(cells.took).right_aligned(),
                    Line::default(),
                ]))
            })
            .collect()
    }

    pub(crate) fn render_in_tree_columns(
        self,
        area: Rect,
        buf: &mut Buffer,
        columns: &Columns,
        unit_labels: UnitLabels,
    ) {
        Table::new(
            self.finished_phase_rows(columns),
            columns.constraints.clone(),
        )
        .header(self.column_names(columns, unit_labels))
        .column_spacing(COLUMN_GAP_WIDTH)
        .render(area, buf);
    }
}

struct FinishedPhaseCells {
    branch: Span<'static>,
    label: Span<'static>,
    units: Span<'static>,
    failed: Span<'static>,
    units_end: Span<'static>,
    kind: Span<'static>,
    description: Span<'static>,
    took: Span<'static>,
}
