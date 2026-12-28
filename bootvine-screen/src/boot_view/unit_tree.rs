use std::{iter::once, time::Duration};

use ratatui_core::{
    buffer::Buffer,
    layout::{
        Constraint::{self, Fill, Length},
        Layout, Rect,
    },
    style::{Style, Stylize},
    symbols::line,
    text::{Line, Span},
    widgets::Widget,
};
use ratatui_widgets::table::{Row, Table};
use unicode_width::UnicodeWidthStr;

use super::{
    ENDED_TRUNK, RUNNING_ELAPSED, WHOLE_UNITS, fit_width,
    phase_summary::CurrentPhaseRow,
    screen_spacing::{ANNOTATION_COLUMN_WIDTH, COLUMN_GAP_WIDTH, TEXT_ROW_HEIGHT, text_width},
    solved_widths,
};
use crate::{
    boot_model::{
        BootTracker, BootTreeNode, JobFailure, RootTargetProgress, RunDeadline, UnitDescription,
        UnitKind, UnitStatus, UnitSummary,
    },
    screen_glyphs::{Glyphs, UnitMarkers},
    screen_settings::color_scheme::TreeColors,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct TreeConnectors {
    pub(super) branch: String,
    pub(super) last_branch: String,
    pub(super) passing_trunk: String,
}

impl From<&line::Set<'_>> for TreeConnectors {
    fn from(line_set: &line::Set<'_>) -> Self {
        Self {
            branch: format!("{}{} ", line_set.vertical_right, line_set.horizontal),
            last_branch: format!("{}{} ", line_set.bottom_left, line_set.horizontal),
            passing_trunk: format!("{}  ", line_set.vertical),
        }
    }
}

const SPINNER_STEP: Duration = Duration::from_millis(100);
const LABEL_SHARE: u16 = 3;
const DESCRIPTION_SHARE: u16 = 2;
const SHOW_TIMEOUT_AFTER: Duration = Duration::from_secs(5);
const UNITS_TRUNK: &str = "      ";

#[derive(Clone, Copy)]
pub(crate) enum UnitLabels {
    StartingAt(u16),
    NotDrawn,
}

pub(super) const TIMEOUT_HEADER: &str = "Timeout";

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunTimeout {
    Within(Duration),
    Exceeded(Duration),
    NotShown,
}

pub(super) struct EarlierPhase<'a> {
    pub phase_row: Row<'static>,
    pub tree_nodes: &'a [BootTreeNode],
    pub shown_units: ShownUnits,
}

impl<'a> EarlierPhase<'a> {
    pub(super) fn within_spare_rows(
        boot_tracker: &'a BootTracker,
        phase_rows: Vec<Row<'static>>,
        mut spare_rows: usize,
    ) -> Vec<Self> {
        let mut newest_first: Vec<Self> = boot_tracker
            .finished_phases
            .iter()
            .zip(phase_rows)
            .rev()
            .map(|(finished_phase, phase_row)| {
                let tree_nodes = boot_tracker
                    .finished_phase_trees
                    .iter()
                    .find(|finished_tree| finished_tree.phase == finished_phase.phase)
                    .map_or(&[][..], |finished_tree| finished_tree.tree_nodes.as_slice());
                let unit_count = BootTreeNode::depth_first(tree_nodes).count();
                let shown_units = ShownUnits::within(unit_count, spare_rows);
                spare_rows -= shown_units.rows(unit_count);
                Self {
                    phase_row,
                    tree_nodes,
                    shown_units,
                }
            })
            .collect();
        newest_first.reverse();
        newest_first
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ShownUnits {
    Every,
    First(usize),
    NotShown,
}

impl ShownUnits {
    pub(super) fn within(unit_count: usize, row_budget: usize) -> Self {
        if unit_count == 0 || row_budget == 0 {
            Self::NotShown
        } else if unit_count <= row_budget {
            Self::Every
        } else if row_budget > 1 {
            Self::First(row_budget - 1)
        } else {
            Self::NotShown
        }
    }

    pub(super) fn rows(self, unit_count: usize) -> usize {
        match self {
            Self::Every => unit_count,
            Self::First(shown) => shown + 1,
            Self::NotShown => 0,
        }
    }
}

pub(super) struct UnitTree<'a> {
    pub column_names: Row<'static>,
    pub earlier_phases: Vec<EarlierPhase<'a>>,
    pub phase: CurrentPhaseRow,
    pub tree_nodes: &'a [BootTreeNode],
    pub hidden: usize,
    pub now: Duration,
    pub hide_runs_shorter_than: Duration,
    pub colors: &'a TreeColors,
    pub glyphs: &'a Glyphs,
}

struct TreeLayout {
    columns: Columns,
    connectors: TreeConnectors,
}

pub(crate) struct Columns {
    pub(super) constraints: Vec<Constraint>,
    label: u16,
    annotations: AnnotationColumns,
    timeout: TimeoutColumn,
}

#[derive(Clone, Copy)]
enum AnnotationColumns {
    Shown { description_width: u16 },
    Hidden,
}

#[derive(Clone, Copy)]
enum TimeoutColumn {
    Shown,
    Hidden,
}

#[derive(PartialEq, Eq)]
enum PhasePlacement {
    InLabelColumn,
    OverTheTable,
}

pub(super) fn spinner_at(now: Duration, frames: &'static [&'static str]) -> &'static str {
    let steps = now.as_millis() / SPINNER_STEP.as_millis();
    let frame_count = u128::try_from(frames.len()).expect("a frame count fits in u128");
    frames[usize::try_from(steps % frame_count).expect("a frame index fits in usize")]
}

fn label_only_columns(width: u16, timeout: TimeoutColumn) -> Columns {
    let constraints = with_trailing_columns(vec![Fill(1)], timeout);
    let solved = solved_widths(&constraints, width);
    Columns {
        label: solved[0].width,
        constraints,
        annotations: AnnotationColumns::Hidden,
        timeout,
    }
}

impl Columns {
    pub(super) fn fitted_description(&self, description: &str, ellipsis: &str) -> String {
        match self.annotations {
            AnnotationColumns::Shown { description_width } => {
                fit_width(description, description_width, ellipsis)
            }
            AnnotationColumns::Hidden => String::new(),
        }
    }

    pub(crate) fn without_units(width: u16) -> Self {
        annotated_columns(width, TimeoutColumn::Hidden)
    }
}

fn annotated_columns(width: u16, timeout: TimeoutColumn) -> Columns {
    let constraints = with_trailing_columns(
        vec![
            Fill(LABEL_SHARE),
            Length(ANNOTATION_COLUMN_WIDTH),
            Fill(DESCRIPTION_SHARE),
        ],
        timeout,
    );
    let solved = solved_widths(&constraints, width);
    Columns {
        label: solved[0].width,
        annotations: AnnotationColumns::Shown {
            description_width: solved[2].width,
        },
        constraints,
        timeout,
    }
}

fn with_trailing_columns(leading: Vec<Constraint>, timeout: TimeoutColumn) -> Vec<Constraint> {
    let timeout_constraint = match timeout {
        TimeoutColumn::Shown => vec![Length(ANNOTATION_COLUMN_WIDTH)],
        TimeoutColumn::Hidden => Vec::new(),
    };
    leading
        .into_iter()
        .chain(once(Length(ANNOTATION_COLUMN_WIDTH)))
        .chain(timeout_constraint)
        .collect()
}

impl UnitTree<'_> {
    pub(super) fn table_height(rows: usize, hidden: usize) -> u16 {
        u16::try_from((rows + usize::from(hidden > 0)).min(usize::from(u16::MAX - TEXT_ROW_HEIGHT)))
            .expect("the rows are capped below u16::MAX")
            + TEXT_ROW_HEIGHT
    }

    fn rows_above_running_phase(&self) -> u16 {
        let earlier_rows: usize = self
            .earlier_phases
            .iter()
            .map(|earlier| {
                1 + earlier
                    .shown_units
                    .rows(BootTreeNode::depth_first(earlier.tree_nodes).count())
            })
            .sum();
        TEXT_ROW_HEIGHT
            + u16::try_from(earlier_rows).expect("the rows of earlier phases fit a terminal")
    }

    pub(super) fn height_with_earlier_phases(&self) -> u16 {
        self.rows_above_running_phase() + self.height()
    }

    fn earlier_phase_rows(&self, earlier: &EarlierPhase, layout: &TreeLayout) -> Vec<Row<'static>> {
        let trunk = format!("{}{ENDED_TRUNK}", layout.connectors.passing_trunk);
        let unit_count = BootTreeNode::depth_first(earlier.tree_nodes).count();
        let unit_rows = self.table_rows(earlier.tree_nodes, &trunk, layout);
        let shown_rows: Vec<Row<'static>> = match earlier.shown_units {
            ShownUnits::Every => unit_rows,
            ShownUnits::NotShown => Vec::new(),
            ShownUnits::First(shown) => unit_rows
                .into_iter()
                .take(shown)
                .chain(once(Row::new([format!(
                    "{trunk}{} {} more",
                    self.glyphs.ellipsis,
                    unit_count - shown
                )
                .fg(self.colors.overflow)])))
                .collect(),
        };
        once(earlier.phase_row.clone()).chain(shown_rows).collect()
    }

    pub(super) fn height(&self) -> u16 {
        Self::table_height(
            BootTreeNode::depth_first(self.tree_nodes).count(),
            self.hidden,
        )
    }

    pub(super) fn unit_labels(&self) -> UnitLabels {
        let Some(first_unit) = self.tree_nodes.first() else {
            return UnitLabels::NotDrawn;
        };
        UnitLabels::StartingAt(
            text_width(UNITS_TRUNK)
                + text_width(&TreeConnectors::from(self.glyphs.tree).last_branch)
                + text_width(&self.status_marker(first_unit).content),
        )
    }

    fn phase_placement(&self, columns: &Columns) -> PhasePlacement {
        if self.phase.label.width() <= usize::from(columns.label) {
            PhasePlacement::InLabelColumn
        } else {
            PhasePlacement::OverTheTable
        }
    }

    fn header(&self, columns: &Columns) -> Row<'static> {
        if self.phase_placement(columns) == PhasePlacement::OverTheTable {
            return Row::default().height(TEXT_ROW_HEIGHT);
        }
        Row::new(columns.shown([
            self.phase.label.clone(),
            self.phase.kind.clone(),
            Line::from(Span::styled(
                columns.fitted_description(&self.phase.description.content, self.glyphs.ellipsis),
                self.phase.description.style,
            )),
            self.phase.elapsed.clone(),
            Line::default(),
        ]))
    }

    fn run_timeout(&self, node: &BootTreeNode) -> RunTimeout {
        let BootTreeNode::Unit {
            unit_status:
                UnitStatus::Running {
                    since,
                    deadline: RunDeadline::At(deadline),
                    ..
                },
            ..
        } = *node
        else {
            return RunTimeout::NotShown;
        };
        let elapsed = self
            .now
            .checked_sub(since)
            .expect("the screen clock never runs behind a reported timestamp");
        #[expect(
            clippy::disallowed_methods,
            reason = "a deadline at or before the start leaves no time limit to show"
        )]
        let limit = deadline.saturating_sub(since);
        if elapsed < SHOW_TIMEOUT_AFTER {
            RunTimeout::NotShown
        } else if elapsed < limit {
            RunTimeout::Within(limit)
        } else {
            RunTimeout::Exceeded(limit)
        }
    }

    fn timeout_cell(&self, node: &BootTreeNode) -> Line<'static> {
        let limit_text = |limit| Line::from(WHOLE_UNITS.unsigned_duration_to_string(&limit));
        match self.run_timeout(node) {
            RunTimeout::Within(limit) => limit_text(limit).fg(self.colors.columns),
            RunTimeout::Exceeded(limit) => limit_text(limit).fg(self.colors.failed_unit),
            RunTimeout::NotShown => Line::default(),
        }
        .right_aligned()
    }

    fn table_rows(
        &self,
        tree_nodes: &[BootTreeNode],
        trunk_prefix: &str,
        layout: &TreeLayout,
    ) -> Vec<Row<'static>> {
        tree_nodes
            .iter()
            .enumerate()
            .flat_map(|(index, node)| {
                let (connector, passing_trunk) = if index + 1 == tree_nodes.len() {
                    (layout.connectors.last_branch.as_str(), ENDED_TRUNK)
                } else {
                    (
                        layout.connectors.branch.as_str(),
                        layout.connectors.passing_trunk.as_str(),
                    )
                };
                once(self.table_row(node, format!("{trunk_prefix}{connector}"), &layout.columns))
                    .chain(self.table_rows(
                        node.child_nodes(),
                        &format!("{trunk_prefix}{passing_trunk}"),
                        layout,
                    ))
            })
            .collect()
    }

    fn label_style(&self, node: &BootTreeNode) -> Style {
        match node {
            BootTreeNode::RootTarget {
                target_progress: RootTargetProgress::Current,
                ..
            } => Style::from(self.colors.current_root_target).bold(),
            BootTreeNode::RootTarget {
                target_progress: RootTargetProgress::Reached,
                ..
            } => self.colors.reached_root_target.into(),
            BootTreeNode::Unit {
                unit, unit_status, ..
            } => self.unit_label_style(unit, *unit_status),
        }
    }

    fn unit_label_style(&self, unit: &UnitSummary, unit_status: UnitStatus) -> Style {
        match unit_status {
            UnitStatus::Failed(failure) if failure != JobFailure::Dependency => {
                Style::from(self.colors.failed_unit).bold()
            }
            UnitStatus::Failed(_) => Style::from(self.colors.failed_unit).dim(),
            _ if unit.unit_kind == UnitKind::Target => self.colors.target.into(),
            UnitStatus::Running { .. } => self.colors.running_unit.into(),
            UnitStatus::Waiting => self.colors.waiting_unit.into(),
            UnitStatus::Finished { .. } | UnitStatus::NoJob => self.colors.finished_unit.into(),
        }
    }

    fn status_marker(&self, node: &BootTreeNode) -> Span<'static> {
        match node {
            BootTreeNode::RootTarget {
                target_progress: RootTargetProgress::Current,
                ..
            } => {
                format!("{} ", self.glyphs.root_target_current).fg(self.colors.current_root_target)
            }
            BootTreeNode::RootTarget {
                target_progress: RootTargetProgress::Reached,
                ..
            } => format!("{} ", self.glyphs.done).fg(self.colors.reached_root_target),
            BootTreeNode::Unit {
                unit, unit_status, ..
            } => self.unit_marker(unit, *unit_status),
        }
    }

    fn unit_marker(&self, unit: &UnitSummary, unit_status: UnitStatus) -> Span<'static> {
        let framed = |mark: &str| match self.glyphs.unit_markers {
            UnitMarkers::Bare { .. } => format!("{mark} "),
            UnitMarkers::Bracketed => format!("[{mark}] "),
        };
        match unit_status {
            UnitStatus::Failed(_) => framed(self.glyphs.failed).fg(self.colors.failed_unit),
            _ if unit.unit_kind == UnitKind::Target => Span::default(),
            UnitStatus::Running { .. } => {
                framed(spinner_at(self.now, self.glyphs.spinner)).fg(self.colors.running_marker)
            }
            UnitStatus::Waiting => match self.glyphs.unit_markers {
                UnitMarkers::Bare { waiting } => {
                    format!("{waiting} ").fg(self.colors.waiting_marker)
                }
                UnitMarkers::Bracketed => "[ ] ".fg(self.colors.waiting_marker),
            },
            UnitStatus::Finished { .. } | UnitStatus::NoJob => {
                framed(self.glyphs.done).fg(self.colors.finished_marker)
            }
        }
    }

    fn chained_label(&self, label: &str, folded_chain: &[String], room: u16) -> String {
        let link = format!(" {} ", self.glyphs.chain_link);
        let chained_labels: Vec<_> = once(label)
            .chain(folded_chain.iter().map(String::as_str))
            .collect();
        let full = chained_labels.join(&link);
        let label = match folded_chain {
            [_, .., last] if full.width() > usize::from(room) => {
                format!("{label}{link}{}{link}{last}", self.glyphs.ellipsis)
            }
            _ => full,
        };
        fit_width(&label, room, self.glyphs.ellipsis)
    }

    pub(super) fn columns(&self, width: u16) -> Columns {
        let timeout = if BootTreeNode::depth_first(self.tree_nodes)
            .any(|node| self.run_timeout(node) != RunTimeout::NotShown)
        {
            TimeoutColumn::Shown
        } else {
            TimeoutColumn::Hidden
        };
        let annotated = annotated_columns(width, timeout);
        match annotated.annotations {
            AnnotationColumns::Shown { description_width }
                if description_width >= ANNOTATION_COLUMN_WIDTH =>
            {
                annotated
            }
            AnnotationColumns::Shown { .. } | AnnotationColumns::Hidden => {
                label_only_columns(width, timeout)
            }
        }
    }

    fn table_row(
        &self,
        node: &BootTreeNode,
        branch_prefix: String,
        columns: &Columns,
    ) -> Row<'static> {
        let summary = node.summary();
        let folded_chain = node.folded_chain();
        let marker = self.status_marker(node);
        let [_, _, label_room] =
            Rect::new(0, 0, columns.label, TEXT_ROW_HEIGHT).layout(&Layout::horizontal([
                Length(text_width(&branch_prefix)),
                Length(text_width(&marker.content)),
                Fill(1),
            ]));
        let room = label_room.width;
        let annotation = |text: &str, width: u16| {
            if folded_chain.is_empty() {
                fit_width(text, width, self.glyphs.ellipsis)
            } else {
                String::new()
            }
        };
        let timer = match node {
            BootTreeNode::Unit {
                unit_status: UnitStatus::Running { since, .. },
                ..
            } if self
                .now
                .checked_sub(*since)
                .expect("the screen clock never runs behind a reported timestamp")
                >= self.hide_runs_shorter_than =>
            {
                RUNNING_ELAPSED.unsigned_duration_to_string(
                    &self
                        .now
                        .checked_sub(*since)
                        .expect("the screen clock never runs behind a reported timestamp"),
                )
            }
            BootTreeNode::Unit { .. } | BootTreeNode::RootTarget { .. } => String::new(),
        };
        let style = self.label_style(node);
        Row::new(
            columns.shown([
                Line::from(vec![
                    branch_prefix.fg(self.colors.branches),
                    marker,
                    Span::styled(
                        self.chained_label(&summary.display_label, folded_chain, room),
                        style,
                    ),
                ]),
                Line::from(annotation(
                    &summary.unit_kind.tag().map_or_else(String::new, |tag| {
                        format!("{}{tag}", self.glyphs.icons.kind_icon(summary.unit_kind))
                    }),
                    ANNOTATION_COLUMN_WIDTH,
                ))
                .fg(self.colors.columns),
                match (&summary.unit_description, columns.annotations) {
                    (
                        UnitDescription::Text(description),
                        AnnotationColumns::Shown { description_width },
                    ) => Line::from(annotation(description, description_width))
                        .fg(self.colors.columns),
                    (UnitDescription::Missing, _) | (_, AnnotationColumns::Hidden) => {
                        Line::default()
                    }
                },
                Line::from(timer).style(style).right_aligned(),
                self.timeout_cell(node),
            ]),
        )
    }
}

impl Columns {
    pub(super) fn shown<Cell>(&self, cells: [Cell; 5]) -> impl Iterator<Item = Cell> {
        let [label, kind, description, running, timeout] = cells;
        let annotations = match self.annotations {
            AnnotationColumns::Shown { .. } => vec![kind, description],
            AnnotationColumns::Hidden => Vec::new(),
        };
        let timeouts = match self.timeout {
            TimeoutColumn::Shown => vec![timeout],
            TimeoutColumn::Hidden => Vec::new(),
        };
        once(label)
            .chain(annotations)
            .chain(once(running))
            .chain(timeouts)
    }
}

impl Widget for UnitTree<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let layout = TreeLayout {
            columns: self.columns(area.width),
            connectors: TreeConnectors::from(self.glyphs.tree),
        };
        let [_, running_phase_area] = area.layout(&Layout::vertical([
            Length(self.rows_above_running_phase()),
            Fill(1),
        ]));
        let [running_phase_row, row_area] =
            running_phase_area.layout(&Layout::vertical([Length(TEXT_ROW_HEIGHT), Fill(1)]));
        let [rows_above_overflow, _] =
            row_area.layout(&Layout::vertical([Fill(1), Length(TEXT_ROW_HEIGHT)]));
        let node_count = BootTreeNode::depth_first(self.tree_nodes).count();
        let shown = if self.height() - TEXT_ROW_HEIGHT > row_area.height {
            usize::from(rows_above_overflow.height).min(node_count)
        } else {
            node_count
        };
        let hidden = node_count - shown + self.hidden;
        let overflow = (hidden > 0).then(|| {
            Row::new([
                format!("{UNITS_TRUNK}{} {hidden} more", self.glyphs.ellipsis)
                    .fg(self.colors.overflow),
            ])
        });
        let rows = self
            .earlier_phases
            .iter()
            .flat_map(|earlier| self.earlier_phase_rows(earlier, &layout))
            .chain(once(self.header(&layout.columns)))
            .chain(
                self.table_rows(self.tree_nodes, UNITS_TRUNK, &layout)
                    .into_iter()
                    .take(shown),
            )
            .chain(overflow);
        Table::new(rows, layout.columns.constraints.clone())
            .column_spacing(COLUMN_GAP_WIDTH)
            .header(self.column_names.clone())
            .render(area, buf);
        if self.phase_placement(&layout.columns) == PhasePlacement::OverTheTable {
            self.phase.label.render(running_phase_row, buf);
        }
    }
}
