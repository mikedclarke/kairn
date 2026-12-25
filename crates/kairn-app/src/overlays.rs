//! The one-at-a-time overlays: the session picker, the jump switcher, and
//! quick capture, plus their shared backdrop.

use std::time::Duration;

use gpui::prelude::FluentBuilder;
use gpui::{
    AppContext as _, Context, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement,
    Pixels, Point, StatefulInteractiveElement, Styled, Task, Window, div, px,
};
use gpui_component::{
    WindowExt, h_flex,
    input::{Enter, Input, InputEvent, InputState},
};
use chrono::Local;
use kairn_core as notes;

use crate::keymap::{
    Capture, CloseOverlay, InputDown, InputUp, OpenSettings, ToggleSwitcher, chord,
};
use crate::session::SessionKind;
use crate::theme::KairnTheme;
use crate::ui::{picker_item, picker_rule, switcher_item, switcher_section};
use crate::workspace::{LayoutMode, Workspace};

/// The single open overlay. One field instead of nine booleans and inputs:
/// mutual exclusion is structural, and closing (or replacing) an overlay
/// drops its input and subscription with it.
pub enum Overlay {
    /// The new-session menu, anchored near the click.
    Picker { pos: Point<Pixels> },
    /// The titlebar sessions dropdown: switch, close, or start sessions.
    Sessions { pos: Point<Pixels> },
    /// The Notes section's add menu (note or folder at the top level),
    /// anchored near the click.
    NotesMenu { pos: Point<Pixels> },
    /// The jump/search switcher.
    Switcher {
        input: gpui::Entity<InputState>,
        _sub: gpui::Subscription,
        hits: Vec<notes::SearchHit>,
        /// Matches from the library roots, shown as their own group after
        /// the vault's so notes stay on top. The keyboard selection runs
        /// across both lists.
        lib_hits: Vec<notes::SearchHit>,
        /// The text the results are for: the box can be ahead of them.
        results_query: String,
        selected: usize,
        /// Enter was pressed before the results for the text in the box were
        /// in; it acts when they land. Holds whether it was the "open beside
        /// the terminal" form.
        held_enter: Option<bool>,
        /// Bumped per keystroke; a finished search only lands if it is
        /// still the latest, so slow results never overwrite fresh ones.
        generation: u64,
        _search: Option<Task<()>>,
    },
    /// Quick capture into today's note.
    Capture {
        input: gpui::Entity<InputState>,
        _sub: gpui::Subscription,
    },
}

impl Workspace {
    /// Move the switcher's keyboard selection through the results. With no
    /// results the arrows fall through to the input's cursor movement.
    pub fn switcher_move(&mut self, delta: i64, cx: &mut Context<Self>) {
        let Some(Overlay::Switcher { hits, lib_hits, selected, .. }) = &mut self.overlay
        else {
            cx.propagate();
            return;
        };
        let total = hits.len() + lib_hits.len();
        if total == 0 {
            cx.propagate();
            return;
        }
        let last = (total - 1) as i64;
        *selected = (*selected as i64 + delta).clamp(0, last) as usize;
        cx.notify();
    }

    /// Open a switcher search hit. The note pane must end up visible, so a
    /// full-screen terminal drops back to the split.
    pub fn open_search_hit(
        &mut self,
        hit: &notes::SearchHit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match hit.date {
            Some(date) => self.select_day(date, cx),
            None => self.open_note(hit.path.clone(), cx),
        }
        self.close_overlays_into_document(window, cx);
    }

    pub fn open_picker(&mut self, pos: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.remember_focus(window, cx);
        self.overlay = Some(Overlay::Picker { pos });
        // The picker has no input of its own to take focus, so focus the
        // overlay layer itself: Escape then dispatches through the
        // backdrop's key context.
        self.overlay_focus.focus(window);
        cx.notify();
    }

    pub fn open_sessions_menu(
        &mut self,
        pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.remember_focus(window, cx);
        self.overlay = Some(Overlay::Sessions { pos });
        self.overlay_focus.focus(window);
        cx.notify();
    }

    pub fn open_notes_menu(
        &mut self,
        pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.remember_focus(window, cx);
        self.overlay = Some(Overlay::NotesMenu { pos });
        self.overlay_focus.focus(window);
        cx.notify();
    }

    /// Note what has the keyboard before an overlay takes it. One overlay
    /// replacing another keeps what the first one noted.
    fn remember_focus(&mut self, window: &Window, cx: &Context<Self>) {
        if self.overlay.is_none() {
            self.focus_before_overlay = window.focused(cx);
        }
    }

    /// Close whichever overlay is open and give the keyboard back to what had
    /// it, or to the document when that is no longer drawn. Dropping the enum
    /// drops the overlay's input and subscription with it.
    pub fn close_overlays(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let before = self.focus_before_overlay.take();
        if self.overlay.take().is_none() {
            return;
        }
        match before.filter(|had_focus| self.focus_handle.contains(had_focus, window)) {
            Some(had_focus) => window.focus(&had_focus),
            None => self.focus_document(window, cx),
        }
        cx.notify();
    }

    /// Close the overlay that opened a document and put the keyboard in it.
    fn close_overlays_into_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_before_overlay = None;
        if self.overlay.take().is_some() {
            self.focus_document(window, cx);
            cx.notify();
        }
    }

    /// Switch to a session picked in an overlay; its terminal keeps the
    /// keyboard.
    fn pick_session(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_session(idx, window, cx);
        if self.terminal_has_focus(window, cx) {
            self.focus_before_overlay = None;
            self.overlay = None;
            cx.notify();
        } else {
            self.close_overlays(window, cx);
        }
    }

    pub(crate) fn on_capture(&mut self, _: &Capture, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.overlay, Some(Overlay::Capture { .. })) {
            self.close_overlays(window, cx);
            return;
        }
        self.remember_focus(window, cx);
        // A fresh input each open: empty value, no stale state.
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Capture to today's note…")
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.submit_capture(window, cx);
                }
            },
        );
        input.update(cx, |state, cx| state.focus(window, cx));
        self.overlay = Some(Overlay::Capture { input, _sub: sub });
        cx.notify();
    }

    fn submit_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = match &self.overlay {
            Some(Overlay::Capture { input, .. }) => input.read(cx).value().to_string(),
            _ => return,
        };
        if self.root_missing {
            window.push_notification("Notes folder unavailable; nothing was captured.", cx);
            self.close_overlays(window, cx);
            return;
        }
        let today = Local::now().date_naive();
        match notes::capture(
            &self.notes_root,
            today,
            &text,
            &self.settings.daily_template_rule,
        ) {
            Ok(Some(path)) => {
                self.note_self_write(&path);
                self.reload_notes(cx)
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("kairn: capture failed: {e}");
                window.push_notification("Could not write today's note, see stderr.", cx);
            }
        }
        self.close_overlays(window, cx);
    }

    pub(crate) fn render_capture(&self, t: &KairnTheme, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let Some(Overlay::Capture { input, .. }) = &self.overlay else {
            return None;
        };
        let input = input.clone();

        let card = div()
            .w(px(600.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .rounded(px(12.))
            .border_1()
            .border_color(t.border)
            .bg(t.panel2)
            .shadow_lg()
            .overflow_hidden()
            .child(
                h_flex()
                    .px(px(16.))
                    .py(px(13.))
                    .gap(px(10.))
                    .text_size(px(15.))
                    .text_color(t.faint)
                    .border_b_1()
                    .border_color(t.border)
                    .child(div().w(px(2.)).h(px(16.)).bg(t.amber))
                    .child("Capture"),
            )
            .child(div().p(px(12.)).child(Input::new(&input)))
            .child(
                h_flex()
                    .px(px(16.))
                    .py(px(8.))
                    .gap(px(14.))
                    .border_t_1()
                    .border_color(t.border)
                    .text_size(px(11.))
                    .text_color(t.faint)
                    .child("⏎ add to today")
                    .child("esc close"),
            );

        Some(
            div()
                .id("capture-backdrop")
                .absolute()
                .inset_0()
                .flex()
                .justify_center()
                .items_start()
                .pt(px(100.))
                .bg(gpui::rgba(0x0a0b0873))
                .key_context("Overlay")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        this.close_overlays(window, cx);
                    }),
                )
                .child(card),
        )
    }

    pub(crate) fn on_toggle_switcher(
        &mut self,
        _: &ToggleSwitcher,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.overlay, Some(Overlay::Switcher { .. })) {
            self.close_overlays(window, cx);
        } else {
            self.remember_focus(window, cx);
            // A fresh search input each open: empty query, no stale results.
            let input = cx.new(|cx| {
                InputState::new(window, cx).placeholder("Search notes, days, and library…")
            });
            let sub = cx.subscribe_in(
                &input,
                window,
                |this, _, ev: &InputEvent, window, cx| {
                    match ev {
                        InputEvent::Change => {
                            if let Some(Overlay::Switcher { held_enter, .. }) = &mut this.overlay {
                                *held_enter = None;
                            }
                            this.start_search(SEARCH_DEBOUNCE, window, cx);
                        }
                        InputEvent::PressEnter { secondary } => {
                            this.switcher_enter(*secondary, window, cx);
                        }
                        _ => {}
                    }
                },
            );
            input.update(cx, |state, cx| state.focus(window, cx));
            self.overlay = Some(Overlay::Switcher {
                input,
                _sub: sub,
                hits: Vec::new(),
                lib_hits: Vec::new(),
                results_query: String::new(),
                selected: 0,
                held_enter: None,
                generation: 0,
                _search: None,
            });
            cx.notify();
        }
    }

    /// Search for the text in the switcher's box, after `wait`. Off the UI
    /// thread: the search reads the vault and the library roots, which must
    /// not run per keystroke in the input handler.
    fn start_search(&mut self, wait: Duration, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.notes_root.clone();
        let lib_roots = self.settings.library_roots();
        let Some(Overlay::Switcher { input, generation, _search, .. }) = &mut self.overlay else {
            return;
        };
        let query = input.read(cx).value().trim().to_string();
        *generation += 1;
        let generation = *generation;
        *_search = Some(cx.spawn_in(window, async move |this, cx| {
            if !wait.is_zero() {
                cx.background_executor().timer(wait).await;
            }
            let (query, results) = cx
                .background_executor()
                .spawn(async move {
                    let results = (
                        notes::search_notes(&root, &query, 12),
                        notes::search_library(&lib_roots, &query, 8),
                    );
                    (query, results)
                })
                .await;
            let _ = this.update_in(cx, |ws, window, cx| {
                let Some(Overlay::Switcher {
                    hits,
                    lib_hits,
                    results_query,
                    selected,
                    held_enter,
                    generation: current,
                    ..
                }) = &mut ws.overlay
                else {
                    return;
                };
                if *current != generation {
                    return;
                }
                (*hits, *lib_hits) = results;
                *results_query = query;
                *selected = 0;
                let held = held_enter.take();
                cx.notify();
                if let Some(secondary) = held {
                    ws.switcher_enter(secondary, window, cx);
                }
            });
        }));
    }

    /// Enter in the switcher: jump to a typed day, else open the selected
    /// result, else go to a session whose label matches.
    fn switcher_enter(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Overlay::Switcher { input, hits, lib_hits, results_query, selected, .. }) =
            &self.overlay
        else {
            return;
        };
        let query = input.read(cx).value().trim().to_string();
        let action = enter_action(&query, results_query, hits.len() + lib_hits.len(), *selected);
        // A date-shaped query jumps straight to that day (unless the user
        // arrowed onto a result).
        let moved = matches!(action, EnterAction::Open(i) if i > 0);
        if !moved
            && let Some(date) = notes::parse_day_query(&query, Local::now().date_naive())
        {
            self.select_day(date, cx);
            if secondary {
                self.layout = LayoutMode::Split;
            }
            self.close_overlays_into_document(window, cx);
            return;
        }
        match action {
            EnterAction::Wait => {
                let Some(Overlay::Switcher { held_enter, .. }) = &mut self.overlay else {
                    return;
                };
                // Enter says the typing is done, so the search starts now. A
                // repeated Enter leaves the search it is waiting for alone.
                if held_enter.replace(secondary).is_none() {
                    self.start_search(Duration::ZERO, window, cx);
                }
            }
            EnterAction::Open(i) => {
                // The selection runs vault hits first, then the library group.
                if let Some(hit) = hits.get(i).cloned() {
                    self.open_search_hit(&hit, window, cx);
                } else {
                    let path = lib_hits[i - hits.len()].path.clone();
                    self.open_library_file(path, window, cx);
                    self.close_overlays_into_document(window, cx);
                }
                // Secondary Enter opens beside the terminal, whatever layout
                // we came from.
                if secondary {
                    self.layout = LayoutMode::Split;
                }
            }
            // No note hit: the first session whose label matches wins, so
            // "her" still reaches "herdr".
            EnterAction::NoHit => {
                if !query.is_empty()
                    && let Some(i) = self
                        .sessions
                        .iter()
                        .position(|s| notes::fuzzy_score(&query, &s.label()).is_some())
                {
                    self.pick_session(i, window, cx);
                }
            }
        }
    }

    pub(crate) fn on_close_overlay(&mut self, _: &CloseOverlay, window: &mut Window, cx: &mut Context<Self>) {
        // With no overlay up, Esc closes the settings page instead (its root
        // carries the same Overlay key context).
        if self.overlay.is_none() && self.settings_view.is_some() {
            self.close_settings(window, cx);
            return;
        }
        self.close_overlays(window, cx);
    }

    pub(crate) fn render_picker(
        &self,
        t: &KairnTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let Some(Overlay::Picker { pos }) = &self.overlay else {
            return None;
        };
        let pos = *pos;

        // Keep the menu inside the window when the anchor row sits near the
        // bottom edge.
        let app_count = self.settings.local_apps.len()
            + self.settings.ssh_hosts.iter().map(|h| h.apps.len()).sum::<usize>();
        let item_count = 3 + self.settings.ssh_hosts.len().max(1) + app_count;
        let est_height = px(item_count as f32 * 30.0 + 32.0);
        let viewport = window.viewport_size();
        let top = pos
            .y
            .min(viewport.height - est_height - px(8.))
            .max(px(0.));

        let shell_name = shell_name();

        let mut menu = div()
            .absolute()
            .left(pos.x)
            .top(top)
            // Without this, the mouse-down bubbles to the click-away backdrop
            // (and through it to the row underneath) and the menu dismisses
            // before its items can receive the click.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .min_w(px(232.))
            .p(px(5.))
            .rounded(px(9.))
            .border_1()
            .border_color(t.border)
            .bg(t.panel2)
            .shadow_lg()
            .text_size(px(12.5))
            .child(
                picker_item(t, "picker-shell", cx)
                    .child(div().flex_1().child("New shell on this machine"))
                    .child(div().text_size(px(11.)).text_color(t.faint).child(shell_name))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.spawn_session(SessionKind::Local, window, cx);
                    })),
            );
        for (i, app) in self.settings.local_apps.iter().enumerate() {
            let kind = SessionKind::App { host: None, app: app.clone() };
            menu = menu.child(
                picker_item(t, ("picker-local-app", i), cx)
                    .child(div().flex_1().child(app.display_name()))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(t.faint)
                            .child("this machine"),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.spawn_session(kind.clone(), window, cx);
                    })),
            );
        }
        menu = menu.child(picker_rule(t));

        if self.settings.ssh_hosts.is_empty() {
            menu = menu.child(
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .text_color(t.faint)
                    .child("No saved SSH hosts"),
            );
        } else {
            for (i, host) in self.settings.ssh_hosts.iter().enumerate() {
                let kind = SessionKind::Ssh(host.clone());
                menu = menu.child(
                    picker_item(t, ("picker-host", i), cx)
                        .child(div().flex_1().child(host.name.clone()))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(t.faint)
                                .child(host.target.clone()),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.spawn_session(kind.clone(), window, cx);
                        })),
                );
                for (j, app) in host.apps.iter().enumerate() {
                    let kind = SessionKind::App {
                        host: Some(host.clone()),
                        app: app.clone(),
                    };
                    menu = menu.child(
                        picker_item(t, ("picker-host-app", i * 64 + j), cx)
                            .child(div().flex_1().pl(px(12.)).child(app.display_name()))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(t.faint)
                                    .child(host.name.clone()),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.spawn_session(kind.clone(), window, cx);
                            })),
                    );
                }
            }
        }

        menu = menu.child(picker_rule(t)).child(
            picker_item(t, "picker-settings", cx)
                .text_color(t.dim)
                .child("Settings…")
                .on_click(cx.listener(|this, _, window, cx| {
                    this.on_open_settings(&OpenSettings, window, cx);
                })),
        );

        Some(
            div()
                .id("picker-backdrop")
                .absolute()
                .inset_0()
                // Escape closes: the same key context as every other
                // overlay backdrop, with the overlay focus tracked so the
                // binding has a dispatch path.
                .track_focus(&self.overlay_focus)
                .key_context("Overlay")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        this.close_overlays(window, cx);
                    }),
                )
                .child(menu),
        )
    }

    /// The titlebar sessions dropdown: every open session (click to switch,
    /// ✕ to close), then the way into a new one.
    pub(crate) fn render_sessions_menu(
        &self,
        t: &KairnTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let Some(Overlay::Sessions { pos }) = &self.overlay else {
            return None;
        };
        let pos = *pos;

        // Anchored under a control at the window's right edge: clamp inside.
        const MENU_W: f32 = 300.;
        let est_height = px((self.sessions.len().max(1) as f32 + 1.) * 30.0 + 22.0);
        let viewport = window.viewport_size();
        let left = pos.x.min(viewport.width - px(MENU_W + 8.)).max(px(8.));
        let top = pos.y.min(viewport.height - est_height - px(8.)).max(px(0.));

        let mut menu = div()
            .absolute()
            .left(left)
            .top(top)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .w(px(MENU_W))
            .p(px(5.))
            .rounded(px(9.))
            .border_1()
            .border_color(t.border)
            .bg(t.panel2)
            .shadow_lg()
            .text_size(px(12.5));

        if self.sessions.is_empty() {
            menu = menu.child(
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .text_color(t.faint)
                    .child("No open sessions"),
            );
        }
        for (i, session) in self.sessions.iter().enumerate() {
            let busy = session.busy;
            let active = i == self.active_session;
            let dot = div()
                .w(px(7.))
                .h(px(7.))
                .flex_none()
                .rounded_full()
                .when_else(
                    busy,
                    |d| d.bg(t.accent),
                    |d| d.border_1().border_color(t.faint),
                );
            let mut row = picker_item(t, ("sessions-menu-row", i), cx)
                .when(active, |d| d.bg(t.sel))
                .child(dot)
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(session.label()),
                );
            if session.kind.is_remote() {
                row = row.child(
                    div()
                        .flex_none()
                        .text_size(px(9.5))
                        .border_1()
                        .border_color(t.border)
                        .rounded(px(3.))
                        .px(px(4.))
                        .text_color(t.faint)
                        .child("SSH"),
                );
            }
            if i < 9 {
                row = row.child(
                    div()
                        .flex_none()
                        .font_family(t.mono_font.clone())
                        .text_size(px(10.5))
                        .text_color(t.faint)
                        .child(chord(&(i + 1).to_string())),
                );
            }
            let hover_text = t.text;
            row = row.child(
                div()
                    .id(("sessions-menu-close", i))
                    .flex_none()
                    .px(px(4.))
                    .rounded(px(4.))
                    .text_color(t.faint)
                    .cursor_pointer()
                    .hover(move |s| s.text_color(hover_text))
                    .child("✕")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_session(i);
                    })),
            );
            menu = menu.child(row.on_click(cx.listener(move |this, _, window, cx| {
                this.pick_session(i, window, cx);
            })));
        }

        // The picker replaces this menu in place: anchored at the menu's
        // clamped corner, not the raw click position, so it stays inside
        // the window too.
        let picker_pos = gpui::point(left, top);
        menu = menu.child(picker_rule(t)).child(
            picker_item(t, "sessions-menu-new", cx)
                .text_color(t.dim)
                .child("New session…")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_picker(picker_pos, window, cx);
                })),
        );

        Some(
            div()
                .id("sessions-backdrop")
                .absolute()
                .inset_0()
                .track_focus(&self.overlay_focus)
                .key_context("Overlay")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        this.close_overlays(window, cx);
                    }),
                )
                .child(menu),
        )
    }

    /// The Notes section's + menu: create a note or folder at the top level.
    /// Deeper levels keep their right-click menus.
    pub(crate) fn render_notes_menu(
        &self,
        t: &KairnTheme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let Some(Overlay::NotesMenu { pos }) = &self.overlay else {
            return None;
        };
        let pos = *pos;
        let est_height = px(2. * 30.0 + 12.0);
        let viewport = window.viewport_size();
        let top = pos.y.min(viewport.height - est_height - px(8.)).max(px(0.));
        let notes_dir = self.notes_root.join("Notes");
        let folder_dir = notes_dir.clone();

        let menu = div()
            .absolute()
            .left(pos.x)
            .top(top)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .min_w(px(180.))
            .p(px(5.))
            .rounded(px(9.))
            .border_1()
            .border_color(t.border)
            .bg(t.panel2)
            .shadow_lg()
            .text_size(px(12.5))
            .child(
                picker_item(t, "notes-menu-note", cx)
                    .child("New note…")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.close_overlays(window, cx);
                        this.prompt_new_note(notes_dir.clone(), window, cx);
                    })),
            )
            .child(
                picker_item(t, "notes-menu-folder", cx)
                    .child("New folder…")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.close_overlays(window, cx);
                        this.prompt_new_folder(folder_dir.clone(), window, cx);
                    })),
            );

        Some(
            div()
                .id("notes-menu-backdrop")
                .absolute()
                .inset_0()
                .track_focus(&self.overlay_focus)
                .key_context("Overlay")
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        this.close_overlays(window, cx);
                    }),
                )
                .child(menu),
        )
    }

    pub(crate) fn render_switcher(&self, t: &KairnTheme, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let Some(Overlay::Switcher { input, hits, lib_hits, results_query, selected, .. }) =
            &self.overlay
        else {
            return None;
        };
        let selected = *selected;

        let today = chrono::Local::now();
        let day_label = format!(
            "{}, {} {}",
            today.format("%A"),
            today.format("%-d"),
            today.format("%B")
        );

        let mut card = div()
            .w(px(600.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // Arrow keys from the focused search input land here and move the
            // selection; with no results they fall through to the input.
            .on_action(cx.listener(|this, _: &InputUp, _, cx| this.switcher_move(-1, cx)))
            .on_action(cx.listener(|this, _: &InputDown, _, cx| this.switcher_move(1, cx)))
            // The input reports Enter as an event and passes the key up. Left
            // unhandled it comes back as a typed line break, and new text
            // takes a held Enter back.
            .on_action(|_: &Enter, _, _| {})
            .rounded(px(12.))
            .border_1()
            .border_color(t.border)
            .bg(t.panel2)
            .shadow_lg()
            .overflow_hidden()
            .text_size(px(12.5))
            .child(
                h_flex()
                    .px(px(16.))
                    .py(px(13.))
                    .gap(px(10.))
                    .text_size(px(15.))
                    .text_color(t.faint)
                    .border_b_1()
                    .border_color(t.border)
                    .child(div().w(px(2.)).h(px(16.)).bg(t.accent))
                    .child("Search notes, days, sessions"),
            );

        let query = input.read(cx).value().trim().to_string();
        card = card.child(
            div()
                .px(px(10.))
                .py(px(4.))
                .border_b_1()
                .border_color(t.border)
                .child(Input::new(input).appearance(false)),
        );

        // A live query swaps the jump lists for search results.
        if !query.is_empty() {
            if let Some(date) = notes::parse_day_query(&query, Local::now().date_naive()) {
                let label = format!(
                    "{}, {} {} {}",
                    date.format("%A"),
                    date.format("%-d"),
                    date.format("%B"),
                    date.format("%Y"),
                );
                card = card.child(switcher_section(t, "Days")).child(
                    switcher_item(t, "switcher-date-jump", cx)
                        .child(div().w(px(14.)).text_color(t.faint).child("◷"))
                        .child(div().flex_1().child(label))
                        .child(div().text_size(px(11.)).text_color(t.faint).child("jump to day"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_day(date, cx);
                            this.close_overlays_into_document(window, cx);
                        })),
                );
            }
            // Sessions stay reachable with a query, per the mockup.
            let session_hits: Vec<usize> = self
                .sessions
                .iter()
                .enumerate()
                .filter(|(_, s)| notes::fuzzy_score(&query, &s.label()).is_some())
                .map(|(i, _)| i)
                .collect();
            if self.settings.sessions_enabled && !session_hits.is_empty() {
                card = card.child(switcher_section(t, "Sessions"));
                for i in session_hits {
                    let session = &self.sessions[i];
                    let busy = session.busy;
                    card = card.child(
                        switcher_item(t, ("switcher-session-hit", i), cx)
                            .child(
                                div()
                                    .w(px(7.))
                                    .h(px(7.))
                                    .rounded_full()
                                    .when_else(
                                        busy,
                                        |d| d.bg(t.accent),
                                        |d| d.border_1().border_color(t.faint),
                                    ),
                            )
                            .child(div().flex_1().child(session.label()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.pick_session(i, window, cx);
                            })),
                    );
                }
            }
            card = card.child(switcher_section(t, "Notes & days"));
            if hits.is_empty() && lib_hits.is_empty() {
                card = card.child(
                    h_flex()
                        .px(px(16.))
                        .py(px(6.))
                        .text_color(t.faint)
                        .child("Nothing found"),
                );
            }
            for (i, hit) in hits.iter().enumerate() {
                let hit = hit.clone();
                let icon = if hit.date.is_some() { "◷" } else { "≡" };
                let snippet = hit.snippet.as_ref().map(|line| snippet_around(line, results_query));
                card = card.child(
                    switcher_item(t, ("switcher-hit", i), cx)
                        .when(i == selected, |d| d.bg(t.sel))
                        .child(div().w(px(14.)).text_color(t.faint).child(icon))
                        .child(div().flex_none().text_color(t.text).child(hit.name.clone()))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .text_size(px(11.))
                                .text_color(t.faint)
                                .children(snippet),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_search_hit(&hit, window, cx);
                        })),
                );
            }
            // The library group renders after the vault's so notes stay on
            // top; the keyboard selection continues into it.
            if !lib_hits.is_empty() {
                card = card.child(switcher_section(t, "Library"));
            }
            for (i, hit) in lib_hits.iter().enumerate() {
                let combined = hits.len() + i;
                let path = hit.path.clone();
                let snippet = hit.snippet.as_ref().map(|line| snippet_around(line, results_query));
                card = card.child(
                    switcher_item(t, ("switcher-lib-hit", i), cx)
                        .when(combined == selected, |d| d.bg(t.sel))
                        .child(div().w(px(14.)).text_color(t.faint).child("▤"))
                        .child(div().flex_none().text_color(t.text).child(hit.name.clone()))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.))
                                .overflow_hidden()
                                .text_size(px(11.))
                                .text_color(t.faint)
                                .children(snippet),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_library_file(path.clone(), window, cx);
                            this.close_overlays_into_document(window, cx);
                        })),
                );
            }
            let card = card.child(
                h_flex()
                    .px(px(16.))
                    .py(px(8.))
                    .gap(px(14.))
                    .border_t_1()
                    .border_color(t.border)
                    .text_size(px(11.))
                    .text_color(t.faint)
                    .child("↑↓ select")
                    .child("⏎ open")
                    .child(format!("{} open in split", chord("⏎")))
                    .child("esc close"),
            );
            return Some(switcher_backdrop(self, t, cx).child(card));
        }

        if self.settings.sessions_enabled {
            card = card.child(switcher_section(t, "Sessions"));

            for (i, session) in self.sessions.iter().enumerate() {
                let busy = session.busy;
                let meta = match &session.kind {
                    SessionKind::Local | SessionKind::App { host: None, .. } => {
                        if busy {
                            "local · running"
                        } else {
                            "local · idle"
                        }
                    }
                    SessionKind::Ssh(_) | SessionKind::App { host: Some(_), .. } => "SSH · connected",
                };
                card = card.child(
                    switcher_item(t, ("switcher-session", i), cx)
                        .child(
                            div()
                                .w(px(7.))
                                .h(px(7.))
                                .rounded_full()
                                .when_else(
                                    busy,
                                    |d| d.bg(t.accent),
                                    |d| d.border_1().border_color(t.faint),
                                ),
                        )
                        .child(div().flex_1().child(session.label()))
                        .child(div().text_size(px(11.)).text_color(t.faint).child(meta))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.pick_session(i, window, cx);
                        })),
                );
            }
        }

        let today_day = today.date_naive();
        card = card
            .child(switcher_section(t, "Days"))
            .child(
                switcher_item(t, "switcher-today", cx)
                    .child(div().w(px(14.)).text_color(t.faint).child("◷"))
                    .child(div().flex_1().child(day_label))
                    .child(div().text_size(px(11.)).text_color(t.faint).child("today"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_day(today_day, cx);
                        this.close_overlays_into_document(window, cx);
                    })),
            )
            .child(
                h_flex()
                    .px(px(16.))
                    .py(px(8.))
                    .gap(px(14.))
                    .border_t_1()
                    .border_color(t.border)
                    .text_size(px(11.))
                    .text_color(t.faint)
                    .child("type to search notes")
                    .child("⏎ open")
                    .child("esc close"),
            );

        Some(switcher_backdrop(self, t, cx).child(card))
    }
}

/// How long the switcher waits for more typing before it searches.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(120);

/// What Enter does in the switcher.
#[derive(Debug, PartialEq, Eq)]
enum EnterAction {
    /// Open this result, counted across the notes and then the library.
    Open(usize),
    /// The results are for other text: act when the right ones land.
    Wait,
    /// The search is done and found nothing.
    NoHit,
}

/// `hits` is how many results are listed, and `results_query` the text they
/// were found for.
fn enter_action(query: &str, results_query: &str, hits: usize, selected: usize) -> EnterAction {
    if query != results_query {
        EnterAction::Wait
    } else if hits == 0 {
        EnterAction::NoHit
    } else {
        EnterAction::Open(if selected < hits { selected } else { 0 })
    }
}

/// The part of a matching line a result row has room for: a few words before
/// the match, then what follows it.
fn snippet_around(line: &str, query: &str) -> String {
    const ROOM: usize = 48;
    const WORDS_BEFORE: usize = 3;
    if line.chars().count() <= ROOM {
        return line.to_string();
    }
    let at = notes::find_match(line, query).map_or(0, |found| found.range.start);
    // Never so far back that the match itself falls outside the room.
    let most_before = ROOM.saturating_sub(query.chars().count()).min(ROOM / 2);
    let mut start = at;
    let mut words = 0;
    for (i, c) in line[..at].char_indices().rev().take(most_before) {
        let word_starts =
            !c.is_whitespace() && line[..i].chars().next_back().is_none_or(char::is_whitespace);
        if word_starts {
            start = i;
            words += 1;
            if words == WORDS_BEFORE {
                break;
            }
        }
    }
    let rest = &line[start..];
    let shown: String = rest.chars().take(ROOM).collect();
    let before = if start > 0 { "…" } else { "" };
    let after = if shown.len() < rest.len() { "…" } else { "" };
    format!("{before}{shown}{after}")
}

/// The click-away backdrop shared by both switcher states.
fn switcher_backdrop(
    ws: &Workspace,
    _t: &KairnTheme,
    cx: &mut Context<Workspace>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id("switcher-backdrop")
        .absolute()
        .inset_0()
        .flex()
        .justify_center()
        .items_start()
        .pt(px(100.))
        .bg(gpui::rgba(0x0a0b0873))
        .track_focus(&ws.overlay_focus)
        .key_context("Overlay")
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _: &MouseDownEvent, window, cx| {
                this.close_overlays(window, cx);
            }),
        )
}

/// `$SHELL`'s basename, resolved once per process: the picker renders every
/// frame while open and the environment cannot change under us.
fn shell_name() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        std::env::var("SHELL")
            .ok()
            .and_then(|s| {
                std::path::PathBuf::from(s)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "shell".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{open_workspace, settings};
    use crate::workspace::PaneView;
    use gpui::{Entity, TestAppContext, VisualTestContext};

    #[test]
    fn enter_waits_for_the_results_of_the_text_typed() {
        assert_eq!(enter_action("budget", "b", 3, 0), EnterAction::Wait);
        assert_eq!(enter_action("budget", "b", 3, 2), EnterAction::Wait);
        assert_eq!(enter_action("budget", "", 0, 0), EnterAction::Wait);
        assert_eq!(enter_action("budget", "budget", 3, 2), EnterAction::Open(2));
        assert_eq!(enter_action("budget", "budget", 3, 3), EnterAction::Open(0));
        assert_eq!(enter_action("budget", "budget", 0, 0), EnterAction::NoHit);
    }

    #[test]
    fn a_snippet_starts_a_few_words_before_the_match() {
        let long = "one two three four five six seven eight nine ten eleven twelve seo";
        assert_eq!(snippet_around(long, "seo"), "…ten eleven twelve seo");
        // The whole word, not the first letters that happen to match.
        let line = "a museo visit, then a long walk home before writing the SEO report for the week ahead";
        assert_eq!(snippet_around(line, "seo"), "…before writing the SEO report for the week ahead");
        // A long word before the match never pushes the match out.
        let link = format!("https://a.b/{} seo", "x".repeat(80));
        assert_eq!(snippet_around(&link, "seo"), "…seo");
        // Short lines, early matches and lines without one start at the start.
        assert_eq!(snippet_around("the seo budget", "seo"), "the seo budget");
        let early = format!("the seo budget {}", "and more ".repeat(10));
        assert!(snippet_around(&early, "seo").starts_with("the seo budget"));
        assert!(snippet_around(&early, "seo").ends_with('…'));
        assert!(snippet_around(&early, "absent").starts_with("the seo budget"));
        let accents = format!("{} été", "é".repeat(70));
        assert_eq!(snippet_around(&accents, "ÉTÉ"), "…été");
    }

    fn open_switcher<'a>(
        titles: &[&str],
        cx: &'a mut TestAppContext,
    ) -> (tempfile::TempDir, Entity<Workspace>, &'a mut VisualTestContext) {
        let notes = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(notes.path().join("Notes")).unwrap();
        for title in titles {
            std::fs::write(notes.path().join(format!("Notes/{title}.md")), "text\n").unwrap();
        }
        let (ws, cx) = open_workspace(settings(&notes), cx);
        ws.update_in(cx, |ws, window, cx| ws.on_toggle_switcher(&ToggleSwitcher, window, cx));
        cx.run_until_parked();
        (notes, ws, cx)
    }

    /// Give a search the time it waits for more typing.
    fn let_results_land(cx: &mut VisualTestContext) {
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
    }

    fn open_title(ws: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<String> {
        ws.read_with(cx, |ws, _| match &ws.view {
            PaneView::Note(path) => {
                path.file_stem().and_then(|s| s.to_str()).map(str::to_string)
            }
            _ => None,
        })
    }

    fn switcher_input(ws: &Entity<Workspace>, cx: &mut VisualTestContext) -> Entity<InputState> {
        ws.read_with(cx, |ws, _| match &ws.overlay {
            Some(Overlay::Switcher { input, .. }) => input.clone(),
            _ => panic!("the switcher is closed"),
        })
    }

    #[gpui::test]
    fn enter_opens_the_text_typed_not_the_last_results(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open_switcher(&["Bread", "Budget"], cx);
        cx.simulate_input("b");
        let_results_land(cx);
        cx.simulate_input("udget");
        cx.simulate_keystrokes("enter");
        let_results_land(cx);
        assert_eq!(open_title(&ws, cx).as_deref(), Some("Budget"));
        assert!(ws.read_with(cx, |ws, _| ws.overlay.is_none()));
    }

    #[gpui::test]
    fn typing_after_enter_takes_the_enter_back(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open_switcher(&["Bread", "Budget"], cx);
        cx.simulate_input("b");
        let_results_land(cx);
        cx.simulate_input("ud");
        let input = switcher_input(&ws, cx);
        cx.update(|window, cx| {
            input.update(cx, |_, cx| cx.emit(InputEvent::PressEnter { secondary: false }));
            input.update(cx, |input, cx| input.replace("get", window, cx));
        });
        cx.run_until_parked();
        let_results_land(cx);
        assert_eq!(open_title(&ws, cx), None);
        let input = switcher_input(&ws, cx);
        assert_eq!(input.read_with(cx, |input, _| input.value()), "budget");
    }

    #[gpui::test]
    fn a_held_enter_keeps_its_open_beside_the_terminal_form(cx: &mut TestAppContext) {
        for (secondary, layout) in [(false, LayoutMode::NotesFull), (true, LayoutMode::Split)] {
            let (_notes, ws, cx) = open_switcher(&["Budget"], cx);
            ws.update(cx, |ws, _| ws.layout = LayoutMode::NotesFull);
            cx.simulate_input("budget");
            let input = switcher_input(&ws, cx);
            input.update(cx, |_, cx| cx.emit(InputEvent::PressEnter { secondary }));
            cx.run_until_parked();
            let_results_land(cx);
            assert_eq!(open_title(&ws, cx).as_deref(), Some("Budget"));
            assert!(ws.read_with(cx, |ws, _| ws.layout == layout));
        }
    }

    #[gpui::test]
    fn a_held_enter_that_finds_nothing_leaves_the_switcher_open(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open_switcher(&["Budget"], cx);
        cx.simulate_input("b");
        let_results_land(cx);
        cx.simulate_input("zzz");
        cx.simulate_keystrokes("enter");
        let_results_land(cx);
        assert_eq!(open_title(&ws, cx), None);
        switcher_input(&ws, cx);
    }

    #[gpui::test]
    fn a_date_jumps_at_once_whatever_the_last_results_were(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open_switcher(&["2027 budget", "2027 plan"], cx);
        cx.simulate_input("2027");
        let_results_land(cx);
        cx.simulate_keystrokes("down");
        cx.simulate_input("-03-05");
        cx.simulate_keystrokes("enter");
        let day = ws.read_with(cx, |ws, _| ws.selected_day);
        assert_eq!(day, chrono::NaiveDate::from_ymd_opt(2027, 3, 5).unwrap());
    }
}
