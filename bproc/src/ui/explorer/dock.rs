//! Where the details panel docks beside the process table, and its size: a
//! two-panel `PanelLayout` (table filling, inspector a fixed number of cells)
//! that resizes within each panel's limits and saves as a `PanelSnapshot`.
use crate::config::DockPosition;
use bmux_tui_components::panel_group::{PanelDividerMode, PanelGroupAxis};
use bmux_tui_components::panel_layout::{
    Node, PanelLayout, PanelLayoutOptions, PanelSnapshot, PanelSpec, Size, column, panel, row,
};
use serde::{Deserialize, Serialize};

/// The panels of the Processes screen.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub enum Pane {
    #[default]
    Table,
    Inspector,
}

/// Default inspector height in rows (bottom dock).
pub const DEFAULT_ROWS: u16 = 14;
/// Smallest bottom dock in rows.
pub const MIN_ROWS: u16 = 6;
/// Smallest right dock in columns.
pub const MIN_COLS: u16 = 32;
/// Rows and columns the table always keeps beside the dock.
pub const TABLE_MIN: (u16, u16) = (40, 5);
/// One resize step: a row below the table, four columns beside it.
pub const fn step(dock: DockPosition) -> u16 {
    match dock {
        DockPosition::Bottom => 1,
        DockPosition::Right => 4,
    }
}

/// The table and the inspector docked at `dock`, `cells` rows or columns.
pub fn layout(dock: DockPosition, cells: u16) -> PanelLayout<Pane> {
    let members = [
        panel(Pane::Table).fill(),
        panel(Pane::Inspector).size(Size::cells(cells)),
    ];
    let root = match dock {
        DockPosition::Bottom => column(members),
        DockPosition::Right => row(members),
    };
    let fixed = PanelSpec::new()
        .closable(false)
        .minimizable(false)
        .maximizable(false)
        .movable(false);
    PanelLayout::new(root)
        .with_spec(&Pane::Table, fixed.clone().min(TABLE_MIN.0, TABLE_MIN.1))
        .with_spec(&Pane::Inspector, fixed.min(MIN_COLS, MIN_ROWS))
        .with_options(PanelLayoutOptions {
            // The splitter is the inspector's first cell: its title row
            // below the table, a `┃` column beside it.
            divider_mode: PanelDividerMode::Overlay {
                before: 0,
                after: 1,
            },
            ..PanelLayoutOptions::default()
        })
}

/// The saved form of [`layout`].
pub fn snapshot(dock: DockPosition, cells: u16) -> PanelSnapshot<Pane> {
    PanelSnapshot {
        // Focus is not part of what bproc saves.
        focus: None,
        ..layout(dock, cells).snapshot()
    }
}

/// The layout of a fresh config.
pub fn default_snapshot() -> PanelSnapshot<Pane> {
    snapshot(DockPosition::Bottom, DEFAULT_ROWS)
}

/// Settings written before panel layouts: `dock_size` counted rows below the
/// table and four-column units beside it.
pub fn legacy_snapshot(dock: DockPosition, dock_size: u16) -> PanelSnapshot<Pane> {
    let size = dock_size.clamp(MIN_ROWS, 1000);
    match dock {
        DockPosition::Bottom => snapshot(dock, size),
        DockPosition::Right => snapshot(dock, size.saturating_mul(4)),
    }
}

/// Where `root` docks the inspector and its requested size in cells.
pub fn dock_of(root: &Node<Pane>) -> (DockPosition, u16) {
    let Node::Group(group) = root else {
        return (DockPosition::Bottom, DEFAULT_ROWS);
    };
    let dock = match group.axis() {
        PanelGroupAxis::Horizontal => DockPosition::Right,
        PanelGroupAxis::Vertical => DockPosition::Bottom,
    };
    let cells = group
        .members()
        .iter()
        .find(|member| matches!(member.node(), Node::Panel(Pane::Inspector)))
        .and_then(|member| match member.requested() {
            Size::Cells(cells) => Some(cells),
            Size::Share(_) | Size::Weight(_) => None,
        })
        .unwrap_or(match dock {
            DockPosition::Bottom => DEFAULT_ROWS,
            DockPosition::Right => DEFAULT_ROWS * 4,
        });
    (dock, cells)
}

/// `cells` at `from` converted for `to`: rows below become four-column units
/// beside, as the old `dock_size` did.
pub fn convert(cells: u16, from: DockPosition, to: DockPosition) -> u16 {
    match (from, to) {
        (DockPosition::Bottom, DockPosition::Right) => cells.saturating_mul(4),
        (DockPosition::Right, DockPosition::Bottom) => cells.div_ceil(4),
        _ => cells,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tui::geometry::Rect;

    #[test]
    fn layout_reads_back_its_dock_and_size() {
        for dock in [DockPosition::Bottom, DockPosition::Right] {
            assert_eq!(dock_of(&snapshot(dock, 21).root), (dock, 21));
        }
    }

    #[test]
    fn legacy_sizes_convert_to_cells() {
        let bottom = legacy_snapshot(DockPosition::Bottom, 3);
        assert_eq!(dock_of(&bottom.root), (DockPosition::Bottom, MIN_ROWS));
        let right = legacy_snapshot(DockPosition::Right, 12);
        assert_eq!(dock_of(&right.root), (DockPosition::Right, 48));
        let huge = legacy_snapshot(DockPosition::Bottom, 60_000);
        assert_eq!(dock_of(&huge.root), (DockPosition::Bottom, 1000));
    }

    #[test]
    fn the_table_keeps_its_minimum_beside_a_big_dock() {
        let area = Rect::new(0, 0, 120, 30);
        let below = layout(DockPosition::Bottom, 500).arrange(area);
        assert_eq!(below.panel(&Pane::Table).unwrap().rect.height, TABLE_MIN.1);
        let beside = layout(DockPosition::Right, 500).arrange(area);
        assert_eq!(beside.panel(&Pane::Table).unwrap().rect.width, TABLE_MIN.0);
        let small = layout(DockPosition::Right, 4).arrange(area);
        assert_eq!(small.panel(&Pane::Inspector).unwrap().rect.width, MIN_COLS);
    }

    #[test]
    fn dock_conversion_matches_old_units() {
        assert_eq!(convert(14, DockPosition::Bottom, DockPosition::Right), 56);
        assert_eq!(convert(56, DockPosition::Right, DockPosition::Bottom), 14);
        assert_eq!(convert(50, DockPosition::Right, DockPosition::Bottom), 13);
    }
}
