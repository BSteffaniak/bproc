//! "Administrator rights" dialog: why they are needed, how to get them
//! (sudo with a password typed here, or the system's own prompt), and what
//! is happening while bproc waits.
use super::super::hits::Hit;
use super::super::paint::{Frame, centered, theme, truncate};
use super::super::{ExplorerState, UiRequest};
use super::OverlayOutcome;
use super::widgets::{self, Button, Target};
use crate::privileged::elevate::{Method, Probe};
use bmux_keyboard::KeyCode;
use bmux_tui::event::{Event, MouseButton, MouseEventKind};
use bmux_tui::geometry::Rect;

pub const CANCEL: u16 = 1;
pub const ELEVATE: u16 = 2;

/// A password that never shows up in debug output or logs.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(…)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        // SAFETY: zero bytes are valid UTF-8.
        unsafe { self.0.as_bytes_mut().fill(0) };
    }
}

/// What the dialog asks the runtime to do.
#[derive(Debug, Clone, PartialEq)]
pub enum ElevateRequest {
    /// Open the dialog (from a toast or the "Administrator rights" action).
    Open { reason: String },
    /// Start the helper with `method`.
    Start {
        method: Method,
        password: Option<Secret>,
    },
    /// The dialog was cancelled.
    Cancel,
    /// Give the rights back (stop the helper).
    Drop,
    /// Hand root-owned leftovers of earlier `sudo bproc` runs back to the user.
    Repair,
}

pub struct ElevateDialog {
    /// "Bandwidth limits need administrator rights."
    pub reason: String,
    /// `None` while bproc is still finding out what works.
    pub probe: Option<Probe>,
    pub method: Method,
    pub password: Secret,
    pub error: Option<String>,
    /// Waiting for the helper (and possibly a system prompt).
    pub busy: bool,
    pub cancel_focused: bool,
    hover: Target,
}

impl ElevateDialog {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            probe: None,
            method: if cfg!(windows) {
                Method::Uac
            } else {
                Method::Sudo
            },
            password: Secret::default(),
            error: None,
            busy: false,
            cancel_focused: false,
            hover: Target::Outside,
        }
    }

    /// Results of the background probe.
    pub fn probed(&mut self, probe: Probe) {
        if !probe.methods.contains(&self.method)
            && let Some(first) = probe.methods.first()
        {
            self.method = *first;
        }
        self.probe = Some(probe);
    }

    /// The helper could not be started.
    pub fn failed(&mut self, error: String) {
        self.busy = false;
        self.error = Some(error);
        self.password = Secret::default();
    }

    fn methods(&self) -> &[Method] {
        self.probe.as_ref().map_or(&[], |p| p.methods.as_slice())
    }

    fn needs_password(&self) -> bool {
        self.probe
            .as_ref()
            .is_some_and(|p| p.needs_password(self.method))
    }

    fn ready(&self) -> bool {
        !self.busy
            && self.methods().contains(&self.method)
            && (!self.needs_password() || !self.password.0.is_empty())
    }

    fn cycle(&mut self, step: isize) {
        let methods = self.methods();
        if methods.len() < 2 || self.busy {
            return;
        }
        let at = methods.iter().position(|m| *m == self.method).unwrap_or(0) as isize;
        let next = (at + step).rem_euclid(methods.len() as isize) as usize;
        self.method = methods[next];
        self.error = None;
    }

    fn start(&mut self, state: &mut ExplorerState) {
        if !self.ready() {
            if self.needs_password() && self.password.0.is_empty() {
                self.error = Some("Type your password first".into());
            }
            return;
        }
        let password = self
            .needs_password()
            .then(|| std::mem::take(&mut self.password));
        self.busy = true;
        self.error = None;
        state.request(UiRequest::Elevate(ElevateRequest::Start {
            method: self.method,
            password,
        }));
    }

    fn status(&self) -> (String, bmux_tui::style::Style) {
        if let Some(error) = &self.error {
            return (error.clone(), theme::error());
        }
        let text = match (&self.probe, self.busy, self.method) {
            (None, _, _) => "Checking how to get administrator rights…".to_string(),
            (Some(p), _, _) if p.methods.is_empty() => {
                "No way to get administrator rights here (sudo not found)".to_string()
            }
            (_, true, Method::Sudo) => "Starting the helper with sudo…".to_string(),
            (_, true, _) => "Answer the system prompt to continue…".to_string(),
            (Some(p), false, Method::Sudo) if p.sudo_ready => {
                "sudo will not ask for a password (credentials cached).".to_string()
            }
            (_, false, Method::Sudo) => "Type your password, then press Enter.".to_string(),
            (_, false, Method::Dialog) if cfg!(target_os = "macos") => {
                "macOS will ask for your password or Touch ID.".to_string()
            }
            (_, false, Method::Dialog) => "Your desktop will ask for your password.".to_string(),
            (_, false, Method::Uac) => "Windows will ask you to allow bproc's helper.".to_string(),
        };
        (text, widgets::muted())
    }

    pub fn draw(&self, frame: &mut Frame<'_, '_, '_>, area: Rect, index: usize) {
        let rect = centered(area, 66, 13);
        let inner = frame.panel(
            rect,
            Some("Administrator rights"),
            theme::panel_border(),
            theme::panel_bg(),
        );
        frame.hit(rect, Hit::OverlayBody { overlay: index });
        let Some(buttons_y) = widgets::last_row(inner) else {
            return;
        };
        let x = inner.x.saturating_add(1);
        let w = inner.width.saturating_sub(2);
        let rows = buttons_y.saturating_sub(inner.y);
        let row = |i: u16| (i < rows).then(|| inner.y + i);
        let body = widgets::body();
        let muted = widgets::muted();
        let hover = match self.hover {
            Target::Control(c) => Some(c),
            _ => None,
        };

        let reason = widgets::wrap(&self.reason, w as usize, 2);
        for (i, line) in reason.iter().enumerate() {
            if let Some(y) = row(i as u16) {
                frame.text(Rect::new(x, y, w, 1), line, body.patch(theme::bold()));
            }
        }
        let note = widgets::wrap(
            "bproc keeps running as you. A small helper gets the rights and stops when bproc exits.",
            w as usize,
            2,
        );
        for (i, line) in note.iter().enumerate() {
            if let Some(y) = row(2 + i as u16) {
                frame.text(Rect::new(x, y, w, 1), line, muted);
            }
        }

        if let Some(y) = row(5) {
            frame.text(Rect::new(x, y, 10, 1), "Method:", body);
            let mut cx = x + 10;
            for (i, method) in self.methods().iter().enumerate() {
                let label = format!(" {} ", method.label());
                let width = label.chars().count() as u16;
                let style = if *method == self.method {
                    theme::chip_on()
                } else if self.hover == Target::Item(i) {
                    widgets::hovered(theme::chip_off())
                } else {
                    theme::chip_off()
                };
                let r = Rect::new(cx, y, width, 1).intersection(inner);
                frame.text(r, &label, style);
                frame.hit(
                    r,
                    Hit::OverlayItem {
                        overlay: index,
                        item: i,
                    },
                );
                cx = cx.saturating_add(width + 1);
            }
            if self.methods().len() > 1 {
                frame.text(
                    Rect::new(cx.saturating_add(1), y, (x + w).saturating_sub(cx + 1), 1),
                    "Tab switches",
                    muted,
                );
            }
        }
        if let Some(y) = row(7)
            && self.needs_password()
        {
            frame.text(Rect::new(x, y, 10, 1), "Password:", body);
            let dots = "•".repeat(self.password.0.chars().count().min(w as usize - 14));
            let field = Rect::new(x + 10, y, w.saturating_sub(10), 1);
            frame.text(
                field,
                &format!(" {dots}{}", if self.busy { "" } else { "▏" }),
                theme::selected(),
            );
        }
        if let Some(y) = row(9) {
            let (text, style) = self.status();
            frame.text(Rect::new(x, y, w, 1), &truncate(&text, w as usize), style);
        }

        let elevate_style = if self.ready() {
            theme::button_primary()
        } else {
            theme::button()
        };
        widgets::buttons(
            frame,
            inner,
            buttons_y,
            index,
            &[
                Button {
                    label: "Cancel",
                    style: theme::button(),
                    control: CANCEL,
                },
                Button {
                    label: if self.busy { "Waiting…" } else { "Elevate" },
                    style: elevate_style,
                    control: ELEVATE,
                },
            ],
            Some(if self.cancel_focused { CANCEL } else { ELEVATE }),
            hover,
        );
    }

    fn cancel(&self, state: &mut ExplorerState) -> OverlayOutcome {
        state.request(UiRequest::Elevate(ElevateRequest::Cancel));
        OverlayOutcome::Close
    }

    pub fn handle(
        &mut self,
        index: usize,
        event: &Event,
        state: &mut ExplorerState,
    ) -> OverlayOutcome {
        match event {
            Event::Key(key) => match key.key {
                KeyCode::Escape => return self.cancel(state),
                KeyCode::Enter => {
                    if self.cancel_focused {
                        return self.cancel(state);
                    }
                    self.start(state);
                }
                KeyCode::Tab if key.modifiers.shift => self.cycle(-1),
                KeyCode::Tab => self.cycle(1),
                KeyCode::Right if !self.needs_password() => self.cycle(1),
                KeyCode::Left if !self.needs_password() => self.cycle(-1),
                KeyCode::Backspace if !self.busy => {
                    self.password.0.pop();
                }
                KeyCode::Char(c) if self.needs_password() && !self.busy => {
                    self.error = None;
                    self.password.0.push(c);
                }
                _ => {}
            },
            Event::Paste(text) if self.needs_password() && !self.busy => {
                self.password
                    .0
                    .push_str(text.trim_end_matches(['\r', '\n']));
            }
            Event::Mouse(mouse) => {
                let target = widgets::resolve(state, index, mouse.position);
                match mouse.kind {
                    MouseEventKind::Move => self.hover = target,
                    MouseEventKind::Down(MouseButton::Left) => match target {
                        Target::Item(i) if !self.busy => {
                            if let Some(method) = self.methods().get(i).copied() {
                                self.method = method;
                                self.error = None;
                            }
                        }
                        Target::Control(CANCEL) => return self.cancel(state),
                        Target::Control(ELEVATE) => self.start(state),
                        _ => {}
                    },
                    _ => {}
                }
            }
            _ => {}
        }
        OverlayOutcome::Consumed
    }
}
