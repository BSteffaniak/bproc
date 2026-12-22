//! The panels of the Processes screen: the process table, the inspector and
//! the docked assistant, as a `PanelLayout` the user rearranges (drag
//! dividers and titles, minimize, maximize, close) and bproc saves with
//! `PanelLayout::save`.
//!
//! Narrow and short terminals are the layout's rules, never app code: the
//! inspector moves under the table and the assistant under everything when
//! there is no room beside them, low-priority panels drop out when short,
//! and a tiny terminal shows the table alone, without chrome.
use crate::config::DockPosition;
use bmux_tui_components::panel_group::PanelGroupAxis;
use bmux_tui_components::panel_layout::{
    CloseBehavior, Direction, Group, Member, Node, PanelLayout, PanelLayoutOptions, PanelSave,
    PanelSpec, Relocation, Size, Target, column, panel, row,
};
use serde::{Deserialize, Serialize};

/// The panels of the Processes screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Pane {
    Table,
    Inspector,
    Assistant,
}

/// Default inspector height in rows (bottom dock).
pub const DEFAULT_ROWS: u16 = 14;
/// Smallest bottom dock in rows, border and title included.
pub const MIN_ROWS: u16 = 7;
/// Smallest right dock in columns.
pub const MIN_COLS: u16 = 32;
/// Rows and columns the table always keeps beside the dock (with its frame).
pub const TABLE_MIN: (u16, u16) = (40, 7);
/// The docked assistant's default share of the width.
pub const ASSISTANT_PERCENT: u16 = 40;
/// The docked assistant's smallest width and height.
pub const ASSISTANT_MIN: (u16, u16) = (36, 6);
/// The docked assistant's largest width.
pub const ASSISTANT_MAX_COLS: u16 = 90;
/// Below this many columns the inspector sits under the table.
pub const INSPECTOR_BESIDE_MIN: u16 = 84;
/// Below this many columns or rows only one panel shows (the table, unless
/// another is maximized), without chrome.
pub const ALONE_BELOW: (u16, u16) = (44, 9);

/// One resize step: a row below the table, four columns beside it.
pub const fn step(dock: DockPosition) -> u16 {
    match dock {
        DockPosition::Bottom => 1,
        DockPosition::Right => 4,
    }
}

/// The default tree: the table with the inspector docked at `dock`
/// (`cells` rows or columns), and the assistant beside both.
pub fn root(dock: DockPosition, cells: u16) -> Member<Pane> {
    let members = [
        panel(Pane::Table).fill(),
        panel(Pane::Inspector).size(Size::cells(cells)),
    ];
    let work = match dock {
        DockPosition::Bottom => column(members),
        DockPosition::Right => row(members),
    };
    row([
        work.fill(),
        panel(Pane::Assistant).size(Size::percent(ASSISTANT_PERCENT)),
    ])
}

/// The Processes screen's layout, with the inspector docked at `dock`.
/// Resetting it always brings back the default bottom dock.
pub fn layout(dock: DockPosition, cells: u16) -> PanelLayout<Pane> {
    let mut layout = PanelLayout::new(root(dock, cells))
        .with_spec(
            &Pane::Table,
            PanelSpec::new()
                .closable(false)
                .primary(true)
                .min(TABLE_MIN.0, TABLE_MIN.1),
        )
        // Closing either side panel is bproc's: the inspector closes the
        // process it shows, the assistant undocks.
        .with_spec(
            &Pane::Inspector,
            PanelSpec::new()
                .on_close(CloseBehavior::Request)
                .min(MIN_COLS, MIN_ROWS)
                .priority(1),
        )
        .with_spec(
            &Pane::Assistant,
            PanelSpec::new()
                .on_close(CloseBehavior::Request)
                .min(ASSISTANT_MIN.0, ASSISTANT_MIN.1)
                .max_width(ASSISTANT_MAX_COLS)
                .priority(0),
        )
        .with_options(PanelLayoutOptions {
            focus_only_below: Some(ALONE_BELOW.0),
            focus_only_below_height: Some(ALONE_BELOW.1),
            bare_when_alone: true,
            ..PanelLayoutOptions::default()
        });
    layout.set_default(root(DockPosition::Bottom, DEFAULT_ROWS));
    apply_rules(&mut layout);
    // Nothing has focus until bproc says what does.
    let _ = layout.focus(&Pane::Table);
    layout.drain_events();
    layout
}

/// The relocation rules, keyed by panel so they follow the user's moves.
pub fn apply_rules(layout: &mut PanelLayout<Pane>) {
    layout.set_relocation(
        &Pane::Inspector,
        Some(
            Relocation::new(
                INSPECTOR_BESIDE_MIN,
                Target::Edge {
                    of: Pane::Table,
                    side: Direction::Down,
                },
            )
            .size(Size::cells(DEFAULT_ROWS)),
        ),
    );
    layout.set_relocation(
        &Pane::Assistant,
        Some(
            // Under everything once the panels beside it no longer fit at
            // their smallest.
            Relocation::when_cramped(Target::Root(Direction::Down)).size(Size::percent(50)),
        ),
    );
}

/// What bproc saves of `layout`: its arrangement and sizes, without what is
/// transient (focus, the full-screen inspector, panels bproc shows or hides
/// itself).
pub fn saved(layout: &PanelLayout<Pane>) -> PanelSave<Pane> {
    let mut save = layout.save();
    save.snapshot.focus = None;
    save.snapshot.maximized = None;
    save.snapshot.closed.clear();
    save
}

/// The saved form of [`layout`].
pub fn snapshot(dock: DockPosition, cells: u16) -> PanelSave<Pane> {
    saved(&layout(dock, cells))
}

/// The layout of a fresh config.
pub fn default_snapshot() -> PanelSave<Pane> {
    snapshot(DockPosition::Bottom, DEFAULT_ROWS)
}

/// Settings written before panel layouts: `dock_size` counted rows below the
/// table and four-column units beside it.
pub fn legacy_snapshot(dock: DockPosition, dock_size: u16) -> PanelSave<Pane> {
    let size = dock_size.clamp(MIN_ROWS, 1000);
    match dock {
        DockPosition::Bottom => snapshot(dock, size),
        DockPosition::Right => snapshot(dock, size.saturating_mul(4)),
    }
}

/// The group holding `key` (directly or as a tab), and `key`'s member in it.
fn parent_of(node: &Node<Pane>, key: Pane) -> Option<(&Group<Pane>, &Member<Pane>)> {
    let Node::Group(group) = node else {
        return None;
    };
    group
        .members()
        .iter()
        .find_map(|member| match member.node() {
            Node::Panel(k) if *k == key => Some((group, member)),
            Node::Stack(stack) if stack.tabs().contains(&key) => Some((group, member)),
            child @ Node::Group(_) => parent_of(child, key),
            _ => None,
        })
}

/// Where `root` docks the inspector and its requested size in cells: beside
/// (right) when its group is a row, below when a column.
pub fn dock_of(root: &Node<Pane>) -> (DockPosition, u16) {
    let Some((group, member)) = parent_of(root, Pane::Inspector) else {
        return (DockPosition::Bottom, DEFAULT_ROWS);
    };
    let dock = match group.axis() {
        PanelGroupAxis::Horizontal => DockPosition::Right,
        PanelGroupAxis::Vertical => DockPosition::Bottom,
    };
    let cells = match member.requested() {
        Size::Cells(cells) => cells,
        Size::Share(_) | Size::Weight(_) => match dock {
            DockPosition::Bottom => DEFAULT_ROWS,
            DockPosition::Right => DEFAULT_ROWS * 4,
        },
    };
    (dock, cells)
}

/// Where the inspector goes to dock at `dock`.
pub const fn target(dock: DockPosition) -> Target<Pane> {
    Target::Edge {
        of: Pane::Table,
        side: match dock {
            DockPosition::Bottom => Direction::Down,
            DockPosition::Right => Direction::Right,
        },
    }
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

    fn without_assistant(dock: DockPosition, cells: u16) -> PanelLayout<Pane> {
        let mut layout = layout(dock, cells);
        layout.set_present(&Pane::Assistant, false);
        layout
    }

    #[test]
    fn layout_reads_back_its_dock_and_size() {
        for dock in [DockPosition::Bottom, DockPosition::Right] {
            assert_eq!(dock_of(&snapshot(dock, 21).snapshot.root), (dock, 21));
        }
    }

    #[test]
    fn legacy_sizes_convert_to_cells() {
        let bottom = legacy_snapshot(DockPosition::Bottom, 3);
        assert_eq!(
            dock_of(&bottom.snapshot.root),
            (DockPosition::Bottom, MIN_ROWS)
        );
        let right = legacy_snapshot(DockPosition::Right, 12);
        assert_eq!(dock_of(&right.snapshot.root), (DockPosition::Right, 48));
        let huge = legacy_snapshot(DockPosition::Bottom, 60_000);
        assert_eq!(dock_of(&huge.snapshot.root), (DockPosition::Bottom, 1000));
    }

    #[test]
    fn the_table_keeps_its_minimum_beside_a_big_dock() {
        let area = Rect::new(0, 0, 120, 30);
        let below = without_assistant(DockPosition::Bottom, 500).arrange(area);
        assert_eq!(below.panel(&Pane::Table).unwrap().rect.height, TABLE_MIN.1);
        let beside = without_assistant(DockPosition::Right, 500).arrange(area);
        assert_eq!(beside.panel(&Pane::Table).unwrap().rect.width, TABLE_MIN.0);
        let small = without_assistant(DockPosition::Right, 4).arrange(area);
        assert_eq!(small.panel(&Pane::Inspector).unwrap().rect.width, MIN_COLS);
    }

    #[test]
    fn dock_conversion_matches_old_units() {
        assert_eq!(convert(14, DockPosition::Bottom, DockPosition::Right), 56);
        assert_eq!(convert(56, DockPosition::Right, DockPosition::Bottom), 14);
        assert_eq!(convert(50, DockPosition::Right, DockPosition::Bottom), 13);
    }

    #[test]
    fn a_right_dock_moves_under_the_table_when_narrow_then_the_table_shows_alone() {
        let layout = without_assistant(DockPosition::Right, 48);
        let wide = layout.arrange(Rect::new(0, 0, 120, 30));
        let inspector = wide.panel(&Pane::Inspector).unwrap().rect;
        assert_eq!((inspector.y, inspector.right()), (0, 120), "beside");
        let narrow = layout.arrange(Rect::new(0, 0, 70, 30));
        let inspector = narrow.panel(&Pane::Inspector).unwrap().rect;
        assert_eq!((inspector.x, inspector.width), (0, 70), "under the table");
        assert_eq!(narrow.relocated, vec![Pane::Inspector]);
        // The user's arrangement is unchanged.
        assert_eq!(dock_of(layout.root()), (DockPosition::Right, 48));
        let tiny = layout.arrange(Rect::new(0, 0, 40, 30));
        assert_eq!(tiny.panels.len(), 1);
        assert_eq!(tiny.panels[0].key, Pane::Table);
        assert!(tiny.bare);
        let short = layout.arrange(Rect::new(0, 0, 120, 8));
        assert_eq!(short.panels.len(), 1);
        assert_eq!(short.panels[0].key, Pane::Table);
    }

    #[test]
    fn a_short_terminal_drops_the_inspector_before_the_table() {
        let layout = without_assistant(DockPosition::Bottom, DEFAULT_ROWS);
        let short = layout.arrange(Rect::new(0, 0, 120, 12));
        assert!(short.shows(&Pane::Table));
        assert!(!short.shows(&Pane::Inspector), "{short:?}");
    }

    #[test]
    fn the_assistant_sits_beside_everything_until_it_no_longer_fits() {
        let beside = |layout: &PanelLayout<Pane>, width: u16| {
            let arranged = layout.arrange(Rect::new(0, 0, width, 40));
            let assistant = arranged.panel(&Pane::Assistant).unwrap().rect;
            if (assistant.y, assistant.height, assistant.right()) == (0, 40, width) {
                true
            } else {
                assert_eq!((assistant.x, assistant.width), (0, width), "under");
                assert_eq!(assistant.bottom(), 40);
                false
            }
        };
        // The table, then the inspector below it: beside while the table and
        // the assistant fit at their smallest.
        let below = layout(DockPosition::Bottom, DEFAULT_ROWS);
        let fits = TABLE_MIN.0 + ASSISTANT_MIN.0;
        assert!(beside(&below, 150));
        assert!(beside(&below, fits));
        assert!(!beside(&below, fits - 1));
        // With the inspector beside the table too, it needs room for all three.
        let right = layout(DockPosition::Right, 48);
        assert!(beside(&right, 150));
        assert!(!beside(&right, 100));
    }

    #[test]
    fn saved_layouts_leave_out_transient_state() {
        let mut layout = layout(DockPosition::Bottom, DEFAULT_ROWS);
        layout.set_maximized(Some(&Pane::Inspector)).unwrap();
        let save = saved(&layout);
        assert_eq!(save.snapshot.maximized, None);
        assert_eq!(save.snapshot.focus, None);
        assert_eq!(save, default_snapshot());
    }

    #[test]
    fn snapshots_from_before_the_assistant_was_a_panel_still_load() {
        // Earlier versions saved a `PanelSnapshot` of the table and inspector.
        let old = PanelLayout::new(row([
            panel(Pane::Table).fill(),
            panel(Pane::Inspector).size(Size::cells(60)),
        ]))
        .snapshot();
        let json = serde_json::to_string(&old).unwrap();
        let save: PanelSave<Pane> = serde_json::from_str(&json).unwrap();
        let mut layout = layout(DockPosition::Bottom, DEFAULT_ROWS);
        layout.load(save);
        assert_eq!(dock_of(layout.root()), (DockPosition::Right, 60));
        assert!(layout.contains(&Pane::Assistant));
    }
}
