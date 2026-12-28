pub mod console_palette;
mod failure_panel;
pub(crate) mod phase_summary;
mod run_timeline;
pub(crate) mod screen_chrome;
pub(crate) mod screen_spacing;
mod tree_height_fitting;
pub(crate) mod unit_tree;

use std::{iter::once, rc::Rc, time::Duration};

use jiff::fmt::friendly::{Designator, FractionalUnit, Spacing, SpanPrinter};
use ratatui_core::{
    buffer::Buffer,
    layout::{
        Constraint::{self, Fill, Length},
        Layout, Rect,
    },
    style::Color,
    symbols::border,
    text::{Line, Span},
    widgets::Widget,
};
use ratatui_widgets::{block::Block, borders::Borders, table::Row};
use unicode_truncate::UnicodeTruncateStr;
use unicode_width::UnicodeWidthStr;

pub use self::screen_chrome::{PasswordPrompt, ShownPrompt};
use self::{
    failure_panel::FailurePanel,
    phase_summary::PhaseSummary,
    run_timeline::{RunningRun, Timeline, TimelineRoom, timeline_room},
    screen_chrome::{Footer, Header, PasswordPopup, TotalTime},
    screen_spacing::{
        COLUMN_GAP_WIDTH, PANEL_MINIMUM_HEIGHT, RULED_ROW_HEIGHT, TEXT_ROW_HEIGHT, text_width,
    },
    tree_height_fitting::nodes_within_height,
    unit_tree::{EarlierPhase, UnitTree},
};
use crate::{
    boot_model::{
        BootTracker, BootTreeNode, JobFailure, Phase, UnitKind, UnitStatus, boot_origin::BootOrigin,
    },
    screen_glyphs::Glyphs,
    screen_settings::{color_scheme::Colors, config_file::Timing},
};

const MIN_TIMELINE_HEIGHT: u16 = RULED_ROW_HEIGHT + PANEL_MINIMUM_HEIGHT;
const ENDED_TRUNK: &str = "   ";

const ELAPSED: SpanPrinter = SpanPrinter::new()
    .designator(Designator::Compact)
    .spacing(Spacing::None)
    .fractional(Some(FractionalUnit::Second))
    .precision(Some(1));

const RUNNING_ELAPSED: SpanPrinter = ELAPSED.precision(Some(2));

const WHOLE_UNITS: SpanPrinter = SpanPrinter::new()
    .designator(Designator::Compact)
    .spacing(Spacing::None);

pub struct BootView<'a> {
    pub boot_tracker: &'a BootTracker,
    pub boot_projection: &'a BootProjection,
    pub screen_timing: &'a Timing,
    pub screen_look: ScreenLook,
    pub drawn_at: Duration,
    pub boot_origin: &'a BootOrigin,
    pub password_prompt: ShownPrompt<'a>,
}

pub struct ScreenLook {
    pub screen_colors: Colors,
    pub glyph_table: Rc<Glyphs>,
}

pub(crate) fn failures_with_own_cause<'a>(
    state: &'a BootTracker,
    look: &'a ScreenLook,
) -> FailurePanel<'a> {
    FailurePanel {
        newest_first: state
            .failed
            .iter()
            .rev()
            .filter(|failed| failed.failure != JobFailure::Dependency)
            .collect(),
        colors: &look.screen_colors.failures,
        glyphs: &look.glyph_table,
    }
}

impl BootView<'_> {
    pub fn paint(self, palette: console_palette::ConsolePalette, buffer: &mut Buffer) {
        let area = buffer.area;
        self.render(area, buffer);
        palette.fit_frame(buffer);
    }

    fn timeline(&self) -> Timeline<'_> {
        let running_root_switch = (self.boot_tracker.phase == Phase::RealRootSwitch)
            .then(|| self.boot_tracker.phase_started_at());
        let mut running: Vec<RunningRun> = BootTreeNode::depth_first(&self.boot_projection.forest)
            .filter_map(|node| match node {
                BootTreeNode::Unit {
                    unit,
                    unit_status:
                        UnitStatus::Running {
                            queued_at, since, ..
                        },
                    ..
                } if unit.unit_kind != UnitKind::Target => Some(RunningRun {
                    label: &unit.display_label,
                    queued_at: *queued_at,
                    since: *since,
                }),
                BootTreeNode::Unit { .. } | BootTreeNode::RootTarget { .. } => None,
            })
            .collect();
        running.sort_by_key(|run| run.since);
        Timeline {
            origin: self.boot_tracker.origin,
            now: self.drawn_at,
            root_switches: self
                .boot_tracker
                .finished_phases
                .iter()
                .filter(|finished_phase| finished_phase.phase == Phase::RealRootSwitch)
                .map(|root_switch| root_switch.started_at)
                .chain(running_root_switch)
                .collect(),
            current_phase: self.boot_tracker.phase,
            finished_phases: &self.boot_tracker.finished_phases,
            finished: self
                .boot_tracker
                .finished_runs
                .iter()
                .filter(|run| {
                    run.finished_at
                        .checked_sub(run.started_at)
                        .expect("a run is recorded only when it finished after it started")
                        >= self.screen_timing.hide_runs_shorter_than
                })
                .collect(),
            running,
            colors: &self.screen_look.screen_colors.timeline,
            glyphs: &self.screen_look.glyph_table,
        }
    }
}

impl Widget for BootView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let forest = &self.boot_projection.forest;
        let pending_count = BootTreeNode::depth_first(forest).count();
        let timeline = self.timeline();
        let header = Header {
            origin: self.boot_origin,
            total: if timeline.root_switches.is_empty() {
                TotalTime::Hidden
            } else {
                TotalTime::Shown(
                    self.drawn_at
                        .checked_sub(self.boot_tracker.origin)
                        .expect("the screen clock never runs behind a reported timestamp"),
                )
            },
            colors: &self.screen_look.screen_colors.header,
            glyphs: &self.screen_look.glyph_table,
        };
        let phase_summary = PhaseSummary {
            state: self.boot_tracker,
            now: self.drawn_at,
            colors: &self.screen_look.screen_colors.phases,
            glyphs: &self.screen_look.glyph_table,
        };
        let failure_panel = failures_with_own_cause(self.boot_tracker, &self.screen_look);
        let footer = Footer {
            tally: self.boot_tracker.tally(),
            colors: &self.screen_look.screen_colors.footer,
            glyphs: &self.screen_look.glyph_table,
        };
        let [header_area, phase_area, body_area, footer_area] = area.layout(&Layout::vertical([
            Length(TEXT_ROW_HEIGHT),
            Length(phase_summary.height()),
            Fill(1),
            Length(RULED_ROW_HEIGHT),
        ]));
        let heights = Heights::share(
            body_area,
            UnitTree::table_height(pending_count, 0),
            failure_panel.height(),
            match timeline_room(body_area) {
                TimelineRoom::Fits => timeline.height(),
                TimelineRoom::TooNarrow => 0,
            },
        );
        let [tree_room, failure_area, timeline_area] = body_area.layout(&Layout::vertical([
            Length(heights.tree),
            Length(heights.failures),
            Length(heights.timeline),
        ]));
        let [_, tree_row_room] =
            tree_room.layout(&Layout::vertical([Length(TEXT_ROW_HEIGHT), Fill(1)]));
        let fitted_nodes = nodes_within_height(forest, usize::from(tree_row_room.height));
        let mut tree = UnitTree {
            column_names: Row::default(),
            earlier_phases: Vec::new(),
            phase: phase_summary.current_phase(),
            tree_nodes: &fitted_nodes,
            hidden: pending_count - shown_units(&fitted_nodes),
            now: self.drawn_at,
            hide_runs_shorter_than: self.screen_timing.hide_runs_shorter_than,
            colors: &self.screen_look.screen_colors.tree,
            glyphs: &self.screen_look.glyph_table,
        };
        let tree_columns = tree.columns(area.width);
        tree.column_names = phase_summary.column_names(&tree_columns, tree.unit_labels());
        let [_, spare_room] = tree_room.layout(&Layout::vertical([Length(tree.height()), Fill(1)]));
        let phase_rows = phase_summary.finished_phase_rows(&tree_columns);
        tree.earlier_phases = EarlierPhase::within_spare_rows(
            self.boot_tracker,
            phase_rows,
            usize::from(spare_room.height),
        );
        let [tree_area, _] = phase_area.union(tree_room).layout(&Layout::vertical([
            Length(tree.height_with_earlier_phases()),
            Fill(1),
        ]));

        header.render(header_area, buf);
        tree.render(tree_area, buf);
        if heights.failures > 0 {
            failure_panel.render(failure_area, buf);
        }
        if heights.timeline > 0 {
            timeline.render(timeline_area, buf);
        }
        footer.render(footer_area, buf);
        if let ShownPrompt::Asking(asking) = &self.password_prompt {
            PasswordPopup {
                asking,
                colors: &self.screen_look.screen_colors.password,
                glyphs: &self.screen_look.glyph_table,
            }
            .render(area, buf);
        }
    }
}

struct Heights {
    tree: u16,
    failures: u16,
    timeline: u16,
}

impl Heights {
    fn share(body_area: Rect, tree_need: u16, failures_need: u16, timeline_need: u16) -> Self {
        let [_, beside_tree_minimum] =
            body_area.layout(&Layout::vertical([Length(PANEL_MINIMUM_HEIGHT), Fill(1)]));
        let [_, beside_tree] = body_area.layout(&Layout::vertical([Length(tree_need), Fill(1)]));
        let reserved = PANEL_MINIMUM_HEIGHT
            .min(failures_need)
            .min(beside_tree_minimum.height);
        let failures = failures_need.min(beside_tree.height).max(reserved);
        let failures = if failures >= RULED_ROW_HEIGHT {
            failures
        } else {
            0
        };
        let [_, leftover] = beside_tree.layout(&Layout::vertical([Length(failures), Fill(1)]));
        let timeline = if leftover.height >= MIN_TIMELINE_HEIGHT {
            timeline_need.min(leftover.height)
        } else {
            0
        };
        Self {
            tree: body_area.height - failures - timeline,
            failures,
            timeline,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct BootProjection {
    pub forest: Vec<BootTreeNode>,
}

#[must_use]
pub fn project_boot(state: &BootTracker, timing: &Timing, now: Duration) -> BootProjection {
    #[expect(
        clippy::disallowed_methods,
        reason = "early in boot, before the keep window has passed, every finished unit is still kept"
    )]
    let keep_finished_after = now.saturating_sub(timing.keep_finished_units_for);
    BootProjection {
        forest: state.waiting_forest(keep_finished_after.max(state.running_phase_units_since())),
    }
}

fn rule(
    color: Color,
    frame: &'static border::Set<'static>,
    corner: &'static str,
    title: Line<'static>,
) -> Block<'static> {
    let titled: Vec<Span<'static>> = once(Span::styled(corner, color))
        .chain(title.spans)
        .collect();
    Block::new()
        .borders(Borders::TOP)
        .border_set(*frame)
        .border_style(color)
        .title(Line::from(titled))
}

fn shown_units(fitted_nodes: &[BootTreeNode]) -> usize {
    BootTreeNode::depth_first(fitted_nodes)
        .map(|node| match node {
            BootTreeNode::RootTarget { .. } => 1,
            BootTreeNode::Unit { folded_chain, .. } => 1 + folded_chain.len(),
        })
        .sum()
}

fn solved_widths(constraints: &[Constraint], width: u16) -> Rc<[Rect]> {
    Layout::horizontal(constraints)
        .spacing(COLUMN_GAP_WIDTH)
        .split(Rect::new(0, 0, width, TEXT_ROW_HEIGHT))
}

fn fit_width(text: &str, room: u16, ellipsis: &str) -> String {
    if text.width() <= usize::from(room) {
        return text.to_owned();
    }
    let [kept_room, _] = Rect::new(0, 0, room, TEXT_ROW_HEIGHT)
        .layout(&Layout::horizontal([Fill(1), Length(text_width(ellipsis))]));
    let (kept, _) = text.unicode_truncate(usize::from(kept_room.width));
    format!("{kept}{ellipsis}")
}

fn unit_count(count: usize) -> String {
    match count {
        1 => "1 unit".to_owned(),
        count => format!("{count} units"),
    }
}
