//! The assistant panel: a chat with bproc's bcode assistant, shown as the
//! Assistant screen or docked beside the process table (see
//! docs/assistant.md).
//!
//! This module only knows bproc's own transcript types. The runtime turns
//! bcode's session snapshots into [`Entry`]s and executes the
//! [`AssistantRequest`]s queued here, so builds without the assistant compile
//! the same UI and show why it is unavailable.
use super::hits::{Hit, Screen};
use super::paint::{Frame, theme, truncate};
use super::screens::input::{TextInput, is};
use super::{Click, ExplorerState, Outcome, UiRequest};
use bmux_keyboard::{KeyCode, KeyStroke};
use bmux_tui::geometry::Rect;
use bmux_tui::style::{Modifier, Style};
use bmux_tui::text::{Line, Span};
use bmux_tui::text_width::display_width;

/// Requests the panel queues for the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssistantRequest {
    /// Connect to bcode (first time the panel is shown).
    Start,
    /// Send a message to the conversation (creating one first if needed).
    Send(String),
    /// Stop the running turn.
    Cancel,
    /// Leave the current conversation; the next message starts a new one.
    NewConversation,
    /// Answer a bcode permission question.
    Answer {
        id: String,
        allow: bool,
        remember: bool,
    },
    /// List the models to choose from (Ctrl+O).
    ListModels,
    /// List earlier conversations to resume (Ctrl+R).
    ListConversations,
    /// Use this model (`provider/model`) from the next message on.
    PickModel(String),
    /// Continue this earlier conversation.
    Resume(String),
}

/// What a [`Picker`] chooses.
// Constructed only by the assistant runtime, absent without the feature.
#[cfg_attr(not(feature = "assistant"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerKind {
    Model,
    Conversation,
}

/// A choice shown in place of the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerItem {
    pub id: String,
    pub label: String,
    pub detail: String,
}

/// A list to choose from: models or earlier conversations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picker {
    pub kind: PickerKind,
    pub items: Vec<PickerItem>,
    pub selected: usize,
}

impl Picker {
    fn choose(&self) -> Option<AssistantRequest> {
        let item = self.items.get(self.selected)?;
        Some(match self.kind {
            PickerKind::Model => AssistantRequest::PickModel(item.id.clone()),
            PickerKind::Conversation => AssistantRequest::Resume(item.id.clone()),
        })
    }
}

// Constructed only by the assistant runtime, absent without the feature.
#[cfg_attr(not(feature = "assistant"), allow(dead_code))]
/// What a transcript entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    User,
    Assistant,
    /// A tool call: `text` names it, `detail` summarises its result.
    Tool(ToolState),
    /// Reasoning streaming right now.
    Thinking,
    Notice,
    Error,
}

// Constructed only by the assistant runtime, absent without the feature.
#[cfg_attr(not(feature = "assistant"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    Running,
    Done,
    Failed,
}

/// One transcript entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub kind: EntryKind,
    pub text: String,
    pub detail: Option<String>,
}

impl Entry {
    #[cfg_attr(not(feature = "assistant"), allow(dead_code))]
    pub fn new(kind: EntryKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            detail: None,
        }
    }
}

/// A permission question bcode asks before a tool runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub id: String,
    pub title: String,
    pub detail: String,
    /// Destructive actions never offer "always".
    pub destructive: bool,
}

// Constructed only by the assistant runtime, absent without the feature.
#[cfg_attr(not(feature = "assistant"), allow(dead_code))]
/// Whether the assistant can be used, and why not.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Availability {
    /// Not connected yet; opening the panel connects.
    #[default]
    Idle,
    Connecting,
    /// Connected; `runtime` says which bcode serves it.
    Ready {
        runtime: String,
    },
    /// Connecting failed or the connection closed; opening retries.
    Failed(String),
    /// Off for good this session (built without it, disabled in config).
    Unavailable(String),
}

/// Panel state, owned by [`ExplorerState`].
#[derive(Debug, Clone, Default)]
pub struct AssistantPanel {
    pub entries: Vec<Entry>,
    pub input: TextInput,
    /// Lines scrolled up from the bottom of the transcript.
    pub scroll: usize,
    /// Shown beside the process table.
    pub docked: bool,
    /// The dock owns the keyboard (the Assistant screen always does).
    pub focused: bool,
    pub availability: Availability,
    /// A turn is running.
    pub busy: bool,
    pub cancelling: bool,
    pub question: Option<Question>,
    /// bproc (and so the embedded assistant) runs as root.
    pub root: bool,
    /// Model and usage, for the title.
    pub model: Option<String>,
    /// Models or conversations to choose from, shown over the transcript.
    pub picker: Option<Picker>,
    pub usage: Option<String>,
    /// Lines the transcript wrapped to at the last draw, for paging.
    last_height: usize,
}

const SUGGESTION: &str = "Ask about what's running, e.g. \"what is making my computer slow?\"";

impl ExplorerState {
    /// Whether keys go to the assistant panel.
    pub fn assistant_focused(&self) -> bool {
        match self.screen {
            Screen::Assistant => true,
            Screen::Processes => {
                self.assistant.docked && self.assistant.focused && !self.detail.is_full()
            }
            Screen::Events | Screen::Watches => false,
        }
    }

    /// Connect on first use, and retry after a failure.
    fn assistant_start(&mut self) {
        if matches!(
            self.assistant.availability,
            Availability::Idle | Availability::Failed(_)
        ) {
            self.assistant.availability = Availability::Connecting;
            self.request(UiRequest::Assistant(AssistantRequest::Start));
        }
    }

    /// Show the Assistant screen.
    pub fn open_assistant_screen(&mut self) {
        self.screen = Screen::Assistant;
        self.assistant_start();
    }

    /// `a`: dock and focus the panel; focus it when docked; hide it when
    /// focused.
    pub fn toggle_assistant_dock(&mut self) {
        let panel = &mut self.assistant;
        if !panel.docked {
            panel.docked = true;
            panel.focused = true;
        } else if !panel.focused || self.screen != Screen::Processes {
            panel.focused = true;
        } else {
            panel.docked = false;
            panel.focused = false;
        }
        if self.assistant.docked {
            self.screen = Screen::Processes;
            self.detail.set_full(false);
            // Docking it is asking to see it.
            let _ = self
                .detail
                .panels
                .get_mut()
                .set_minimized(&super::dock::Pane::Assistant, false);
            self.assistant_start();
        }
    }
}

// ---- input -------------------------------------------------------------------------

pub fn handle_key(state: &mut ExplorerState, key: &KeyStroke) -> Outcome {
    let m = key.modifiers;
    if let Some(question) = state.assistant.question.clone() {
        let answer = match key.key {
            KeyCode::Char('y') | KeyCode::Enter => Some((true, false)),
            KeyCode::Char('a') if !question.destructive => Some((true, true)),
            KeyCode::Char('n') | KeyCode::Escape => Some((false, false)),
            KeyCode::Char('d') => Some((false, true)),
            _ => None,
        };
        if let Some((allow, remember)) = answer {
            state.assistant.question = None;
            state.request(UiRequest::Assistant(AssistantRequest::Answer {
                id: question.id,
                allow,
                remember,
            }));
        }
        // Everything else waits for the answer.
        return Outcome::Consumed;
    }
    if let Some(picker) = &mut state.assistant.picker {
        let last = picker.items.len().saturating_sub(1);
        match key.key {
            KeyCode::Up | KeyCode::Char('k') => picker.selected = picker.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => picker.selected = (picker.selected + 1).min(last),
            KeyCode::Home => picker.selected = 0,
            KeyCode::End => picker.selected = last,
            KeyCode::Enter => {
                let choice = picker.choose();
                state.assistant.picker = None;
                if let Some(choice) = choice {
                    state.request(UiRequest::Assistant(choice));
                }
            }
            KeyCode::Escape => state.assistant.picker = None,
            _ => {}
        }
        return Outcome::Consumed;
    }
    if m.ctrl && key.key == KeyCode::Char('n') {
        state.assistant.scroll = 0;
        state.request(UiRequest::Assistant(AssistantRequest::NewConversation));
        return Outcome::Consumed;
    }
    if m.ctrl && matches!(key.key, KeyCode::Char('o') | KeyCode::Char('r')) {
        if let Availability::Unavailable(reason) = &state.assistant.availability {
            let reason = reason.clone();
            state.flash(reason);
            return Outcome::Consumed;
        }
        state.assistant_start();
        state.request(UiRequest::Assistant(if key.key == KeyCode::Char('o') {
            AssistantRequest::ListModels
        } else {
            AssistantRequest::ListConversations
        }));
        return Outcome::Consumed;
    }
    match key.key {
        KeyCode::Escape if is(key, KeyCode::Escape) => {
            if state.assistant.busy {
                state.assistant.cancelling = true;
                state.request(UiRequest::Assistant(AssistantRequest::Cancel));
            } else if state.screen == Screen::Assistant {
                state.screen = Screen::Processes;
            } else {
                state.assistant.focused = false;
            }
            return Outcome::Consumed;
        }
        KeyCode::Enter if is(key, KeyCode::Enter) => {
            let text = state.assistant.input.text.trim().to_string();
            if text.is_empty() {
                return Outcome::Consumed;
            }
            if let Availability::Unavailable(reason) = &state.assistant.availability {
                let reason = reason.clone();
                state.flash(reason);
                return Outcome::Consumed;
            }
            state.assistant.input = TextInput::default();
            state.assistant.scroll = 0;
            state.assistant_start();
            state.request(UiRequest::Assistant(AssistantRequest::Send(text)));
            return Outcome::Consumed;
        }
        KeyCode::PageUp => {
            let page = (state.assistant.last_height / 2).max(1);
            state.assistant.scroll = state.assistant.scroll.saturating_add(page);
            return Outcome::Consumed;
        }
        KeyCode::PageDown => {
            let page = (state.assistant.last_height / 2).max(1);
            state.assistant.scroll = state.assistant.scroll.saturating_sub(page);
            return Outcome::Consumed;
        }
        _ => {}
    }
    if state.assistant.input.handle_key(key) {
        return Outcome::Consumed;
    }
    Outcome::Ignored
}

pub fn paste(state: &mut ExplorerState, text: &str) -> Outcome {
    state
        .assistant
        .input
        .insert_str(&text.replace(['\r', '\n'], " "));
    Outcome::Consumed
}

pub fn handle_mouse(state: &mut ExplorerState, click: &Click<'_>) -> Outcome {
    let wheel = click.wheel();
    if wheel < 0 {
        state.assistant.scroll = state
            .assistant
            .scroll
            .saturating_add(wheel.unsigned_abs() as usize);
    } else if wheel > 0 {
        state.assistant.scroll = state.assistant.scroll.saturating_sub(wheel as usize);
    } else if click.is_left() {
        state.assistant.focused = true;
        state.search.focused = false;
        if let Hit::AssistantPick { index } = *click.hit
            && let Some(picker) = &mut state.assistant.picker
        {
            if picker.selected == index || click.double {
                picker.selected = index;
                let choice = picker.choose();
                state.assistant.picker = None;
                if let Some(choice) = choice {
                    state.request(UiRequest::Assistant(choice));
                }
            } else {
                picker.selected = index;
            }
        } else if let Hit::AssistantAnswer { allow, remember } = *click.hit
            && let Some(question) = state.assistant.question.take()
        {
            state.request(UiRequest::Assistant(AssistantRequest::Answer {
                id: question.id,
                allow,
                remember: remember && !question.destructive,
            }));
        }
    }
    Outcome::Consumed
}

// ---- drawing -----------------------------------------------------------------------

/// Wrap `text` to `width` cells, breaking at spaces where possible and
/// keeping explicit line breaks.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for paragraph in text.split('\n') {
        let mut line = String::new();
        let mut used = 0;
        for word in paragraph.split(' ') {
            let w = display_width(word);
            let gap = usize::from(!line.is_empty());
            if used + gap + w <= width {
                if gap == 1 {
                    line.push(' ');
                }
                line.push_str(word);
                used += gap + w;
                continue;
            }
            if !line.is_empty() {
                out.push(std::mem::take(&mut line));
                used = 0;
            }
            // A word wider than the line is hard-broken.
            for ch in word.chars() {
                let cw = display_width(ch.encode_utf8(&mut [0; 4]));
                if used + cw > width && !line.is_empty() {
                    out.push(std::mem::take(&mut line));
                    used = 0;
                }
                line.push(ch);
                used += cw;
            }
        }
        out.push(line);
    }
    out
}

/// The transcript as styled, wrapped lines.
fn transcript(panel: &AssistantPanel, width: usize) -> Vec<Line> {
    let mut lines = Vec::new();
    let styled = |text: String, style: Style| Line::from_spans(vec![Span::styled(text, style)]);
    for entry in &panel.entries {
        match entry.kind {
            EntryKind::User => {
                if !lines.is_empty() {
                    lines.push(Line::default());
                }
                for (i, part) in wrap(&entry.text, width.saturating_sub(2))
                    .into_iter()
                    .enumerate()
                {
                    let prefix = if i == 0 { "› " } else { "  " };
                    lines.push(styled(
                        format!("{prefix}{part}"),
                        theme::accent().add_modifier(Modifier::BOLD),
                    ));
                }
            }
            EntryKind::Assistant => {
                for part in wrap(entry.text.trim(), width) {
                    lines.push(styled(part, theme::base()));
                }
            }
            EntryKind::Tool(state) => {
                let (mark, style) = match state {
                    ToolState::Running => ("◌", theme::dim()),
                    ToolState::Done => ("▸", theme::dim()),
                    ToolState::Failed => ("✗", theme::warn()),
                };
                let mut text = format!("{mark} {}", entry.text);
                if let Some(detail) = entry.detail.as_deref().filter(|d| !d.is_empty()) {
                    text.push_str(" · ");
                    text.push_str(detail);
                }
                lines.push(styled(truncate(&text, width), style));
            }
            EntryKind::Thinking => {
                lines.push(styled(
                    truncate(&format!("… {}", entry.text.trim()), width),
                    theme::dim().add_modifier(Modifier::ITALIC),
                ));
            }
            EntryKind::Notice => {
                for part in wrap(&entry.text, width) {
                    lines.push(styled(part, theme::dim()));
                }
            }
            EntryKind::Error => {
                for part in wrap(&entry.text, width) {
                    lines.push(styled(part, theme::error()));
                }
            }
        }
    }
    lines
}

fn status_text(panel: &AssistantPanel) -> Option<(String, Style)> {
    match &panel.availability {
        Availability::Idle => Some((SUGGESTION.to_string(), theme::dim())),
        Availability::Connecting => Some(("Starting the assistant…".to_string(), theme::dim())),
        Availability::Ready { .. } if panel.entries.is_empty() => {
            Some((SUGGESTION.to_string(), theme::dim()))
        }
        Availability::Ready { .. } => None,
        Availability::Failed(error) => Some((
            format!("The assistant could not start: {error}"),
            theme::error(),
        )),
        Availability::Unavailable(reason) => Some((reason.clone(), theme::warn())),
    }
}

/// The picker's items, one per line, scrolled to keep the selection shown.
fn draw_picker(frame: &mut Frame<'_, '_, '_>, area: Rect, picker: &Picker) {
    let title = match picker.kind {
        PickerKind::Model => "Choose a model",
        PickerKind::Conversation => "Resume a conversation",
    };
    let width = area.width as usize;
    frame.text(
        Rect::new(area.x, area.y, area.width, 1),
        &truncate(title, width),
        theme::bold(),
    );
    let rows = area.height.saturating_sub(1) as usize;
    if rows == 0 {
        return;
    }
    if picker.items.is_empty() {
        frame.text(
            Rect::new(area.x, area.y + 1, area.width, 1),
            &truncate("Nothing to choose from.", width),
            theme::dim(),
        );
        return;
    }
    let first = picker.selected.saturating_sub(rows.saturating_sub(1));
    for (row, (index, item)) in picker
        .items
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .enumerate()
    {
        let rect = Rect::new(area.x, area.y + 1 + row as u16, area.width, 1);
        let style = if index == picker.selected {
            theme::selected()
        } else {
            theme::base()
        };
        let text = if item.detail.is_empty() {
            item.label.clone()
        } else {
            format!("{}  {}", item.label, item.detail)
        };
        frame.line_bg(
            rect,
            &Line::from_spans(vec![Span::styled(truncate(&text, width), style)]),
            style,
        );
        frame.hit(rect, Hit::AssistantPick { index });
    }
}

/// The panel's title: the model and usage when known.
pub fn title(state: &ExplorerState) -> String {
    let panel = &state.assistant;
    let mut title = String::from("Assistant");
    if let Some(model) = &panel.model {
        title.push_str(" · ");
        title.push_str(model);
    }
    if let Some(usage) = &panel.usage {
        title.push_str(" · ");
        title.push_str(usage);
    }
    title
}

/// The Assistant screen: the panel in its own frame.
pub fn draw(frame: &mut Frame<'_, '_, '_>, area: Rect, state: &mut ExplorerState) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let border = if state.assistant_focused() {
        theme::accent()
    } else {
        theme::panel_border()
    };
    let inner = frame.panel(area, Some(&title(state)), border, theme::base());
    frame.hit(area, Hit::AssistantBody);
    draw_body(frame, inner, state);
}

/// The panel's content inside its frame (docked: the layout's pane).
pub fn draw_body(frame: &mut Frame<'_, '_, '_>, inner: Rect, state: &mut ExplorerState) {
    frame.hit(inner, Hit::AssistantBody);
    if inner.width == 0 || inner.height < 2 {
        return;
    }
    let focused = state.assistant_focused();
    let panel = &mut state.assistant;
    let width = inner.width as usize;
    let mut top = inner.y;
    let mut bottom = inner.y + inner.height;

    if panel.root {
        let text = "⚠ bproc runs as root, and so does the assistant";
        frame.line_bg(
            Rect::new(inner.x, top, inner.width, 1),
            &Line::from_spans(vec![Span::styled(truncate(text, width), theme::warn())]),
            theme::base(),
        );
        top += 1;
    }

    // Input line (and its hint) at the bottom.
    bottom = bottom.saturating_sub(1);
    let input_row = Rect::new(inner.x, bottom, inner.width, 1);
    let hint = if panel.question.is_some() {
        "answer the question above"
    } else if panel.busy {
        "Esc stop"
    } else if panel.picker.is_some() {
        "↑↓ choose · Enter pick · Esc close"
    } else if focused {
        "Enter send · Ctrl+N new · Ctrl+R history · Ctrl+O model · Esc leave"
    } else {
        "a or click to type"
    };
    frame.text(input_row, "› ", theme::accent());
    let field = Rect::new(inner.x + 2, bottom, inner.width.saturating_sub(2), 1);
    let placeholder = if panel.busy {
        if panel.cancelling {
            "stopping…".to_string()
        } else {
            "working…".to_string()
        }
    } else {
        hint.to_string()
    };
    panel.input.draw(
        frame,
        field,
        theme::base(),
        focused && panel.question.is_none(),
        &placeholder,
    );
    frame.hit(input_row, Hit::AssistantInput);

    // The permission question, above the input.
    if let Some(question) = &panel.question {
        let mut body = wrap(&question.detail, width.saturating_sub(2));
        body.truncate(6);
        let height = (body.len() as u16 + 3).min(bottom.saturating_sub(top));
        if height >= 3 {
            bottom -= height;
            let card = Rect::new(inner.x, bottom, inner.width, height);
            let style = if question.destructive {
                theme::alert()
            } else {
                theme::warn()
            };
            let card_inner = frame.panel(card, Some(&question.title), style, theme::panel_bg());
            for (i, line) in body.iter().enumerate() {
                if i as u16 >= card_inner.height.saturating_sub(1) {
                    break;
                }
                frame.text(
                    Rect::new(
                        card_inner.x + 1,
                        card_inner.y + i as u16,
                        card_inner.width.saturating_sub(1),
                        1,
                    ),
                    line,
                    theme::base().patch(theme::panel_bg()),
                );
            }
            let buttons_y = card_inner.y + card_inner.height.saturating_sub(1);
            let mut x = card_inner.x + 1;
            let mut buttons = vec![("y allow", true, false, theme::button_primary())];
            if !question.destructive {
                buttons.push(("a always", true, true, theme::button()));
            }
            buttons.push(("n deny", false, false, theme::button()));
            buttons.push(("d never", false, true, theme::button()));
            for (label, allow, remember, style) in buttons {
                let text = format!(" {label} ");
                let w = display_width(&text) as u16;
                if x + w > card_inner.x + card_inner.width {
                    break;
                }
                let r = Rect::new(x, buttons_y, w, 1);
                frame.text(r, &text, style);
                frame.hit(r, Hit::AssistantAnswer { allow, remember });
                x += w + 1;
            }
        }
    }

    // Transcript.
    let height = bottom.saturating_sub(top) as usize;
    panel.last_height = height;
    if height == 0 {
        return;
    }
    if let Some(picker) = &panel.picker {
        draw_picker(
            frame,
            Rect::new(inner.x, top, inner.width, height as u16),
            picker,
        );
        return;
    }
    let mut lines = transcript(panel, width);
    if let Some((text, style)) = status_text(panel) {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        for part in wrap(&text, width) {
            lines.push(Line::from_spans(vec![Span::styled(part, style)]));
        }
    }
    if panel.busy && !panel.entries.iter().any(|e| e.kind == EntryKind::Thinking) {
        lines.push(Line::from_spans(vec![Span::styled(
            if panel.cancelling {
                "stopping…"
            } else {
                "working…"
            }
            .to_string(),
            theme::dim().add_modifier(Modifier::ITALIC),
        )]));
    }
    let max_scroll = lines.len().saturating_sub(height);
    panel.scroll = panel.scroll.min(max_scroll);
    let end = lines.len() - panel.scroll;
    let start = end.saturating_sub(height);
    for (row, line) in lines[start..end].iter().enumerate() {
        frame.line(Rect::new(inner.x, top + row as u16, inner.width, 1), line);
    }
    if panel.scroll > 0 {
        let more = format!(" ↓ {} more ", panel.scroll);
        let w = display_width(&more) as u16;
        frame.text(
            Rect::new(
                inner.x + inner.width.saturating_sub(w),
                bottom.saturating_sub(1),
                w,
                1,
            ),
            &more,
            theme::chip_on(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_breaks_at_spaces_and_hard_breaks_long_words() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("a\n\nb", 10), ["a", "", "b"]);
        assert_eq!(wrap("", 10), [""]);
    }

    fn key(code: KeyCode) -> KeyStroke {
        KeyStroke::simple(code)
    }

    #[test]
    fn pickers_choose_with_arrows_and_enter() {
        let mut state = ExplorerState {
            screen: Screen::Assistant,
            ..ExplorerState::default()
        };
        let item = |id: &str| PickerItem {
            id: id.into(),
            label: id.into(),
            detail: String::new(),
        };
        state.assistant.picker = Some(Picker {
            kind: PickerKind::Model,
            items: vec![item("a/one"), item("b/two")],
            selected: 0,
        });
        handle_key(&mut state, &key(KeyCode::Down));
        handle_key(&mut state, &key(KeyCode::Down));
        handle_key(&mut state, &key(KeyCode::Enter));
        assert!(state.assistant.picker.is_none());
        assert_eq!(
            state.take_requests(),
            vec![UiRequest::Assistant(AssistantRequest::PickModel(
                "b/two".into()
            ))]
        );
        state.assistant.picker = Some(Picker {
            kind: PickerKind::Conversation,
            items: vec![item("s1")],
            selected: 0,
        });
        handle_key(&mut state, &key(KeyCode::Escape));
        assert!(state.assistant.picker.is_none());
        assert!(state.take_requests().is_empty());
    }

    #[test]
    fn the_dock_key_docks_focuses_then_hides() {
        let mut state = ExplorerState::default();
        state.toggle_assistant_dock();
        assert!(state.assistant.docked && state.assistant_focused());
        assert_eq!(
            state.take_requests(),
            vec![UiRequest::Assistant(AssistantRequest::Start)]
        );
        state.assistant.focused = false;
        state.toggle_assistant_dock();
        assert!(state.assistant_focused());
        state.toggle_assistant_dock();
        assert!(!state.assistant.docked && !state.assistant_focused());
        // Already connecting: no second start.
        state.toggle_assistant_dock();
        assert!(state.take_requests().is_empty());
    }

    #[test]
    fn enter_sends_the_message_and_clears_the_input() {
        let mut state = ExplorerState::default();
        state.open_assistant_screen();
        state.take_requests();
        state.assistant.input = TextInput::new("why so slow?");
        assert_eq!(
            handle_key(&mut state, &key(KeyCode::Enter)),
            Outcome::Consumed
        );
        assert_eq!(
            state.take_requests(),
            vec![UiRequest::Assistant(AssistantRequest::Send(
                "why so slow?".into()
            ))]
        );
        assert!(state.assistant.input.text.is_empty());
    }

    #[test]
    fn unavailable_assistants_explain_instead_of_sending() {
        let mut state = ExplorerState::default();
        state.assistant.availability = Availability::Unavailable("built without".into());
        state.open_assistant_screen();
        state.assistant.input = TextInput::new("hi");
        handle_key(&mut state, &key(KeyCode::Enter));
        assert!(state.take_requests().is_empty());
        assert!(
            state
                .flash
                .as_ref()
                .is_some_and(|(m, _)| m == "built without")
        );
    }

    #[test]
    fn questions_take_every_key_and_never_remember_destructive_answers() {
        let mut state = ExplorerState {
            screen: Screen::Assistant,
            ..ExplorerState::default()
        };
        state.assistant.question = Some(Question {
            id: "p1".into(),
            title: "Kill".into(),
            detail: "2 processes".into(),
            destructive: true,
        });
        assert_eq!(
            handle_key(&mut state, &key(KeyCode::Char('a'))),
            Outcome::Consumed
        );
        assert!(state.assistant.question.is_some(), "always is not offered");
        handle_key(&mut state, &key(KeyCode::Char('y')));
        assert_eq!(
            state.take_requests(),
            vec![UiRequest::Assistant(AssistantRequest::Answer {
                id: "p1".into(),
                allow: true,
                remember: false
            })]
        );
        assert!(state.assistant.question.is_none());
    }

    #[test]
    fn escape_stops_a_turn_before_leaving() {
        let mut state = ExplorerState::default();
        state.toggle_assistant_dock();
        state.take_requests();
        state.assistant.busy = true;
        handle_key(&mut state, &key(KeyCode::Escape));
        assert_eq!(
            state.take_requests(),
            vec![UiRequest::Assistant(AssistantRequest::Cancel)]
        );
        assert!(state.assistant_focused());
        state.assistant.busy = false;
        handle_key(&mut state, &key(KeyCode::Escape));
        assert!(!state.assistant_focused() && state.assistant.docked);
    }
}
