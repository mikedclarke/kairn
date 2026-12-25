use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use chrono::{Local, NaiveDate};
use gpui::{
    App, Context, FocusHandle, Focusable as _, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Task,
    Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{Root, WindowExt as _};
use kairn_core as notes;

use crate::history::{UndoTarget, undo_target};
use crate::overlays::Overlay;
use crate::session::{Session, SessionKind, spawn};
use crate::theme::{self, KairnTheme, KairnThemeExt, Mode};

// The keymap (actions, chord labels) and small UI helpers are re-exported
// here so the render modules keep one import surface for workspace types.
pub use crate::keymap::*;
pub use kairn_core::TaskQuery;
use kairn_core::settings::Settings;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LayoutMode {
    Split,
    /// The note pane at full width with the sidebar: the terminal closed
    /// via the titlebar toggle, not the focused Writing layout.
    NotesFull,
    TerminalFull,
    Writing,
}

impl LayoutMode {
    /// Whether the terminal pane is on screen in this layout.
    pub fn shows_terminal(self) -> bool {
        matches!(self, LayoutMode::Split | LayoutMode::TerminalFull)
    }
}

/// What the note pane is showing.
#[derive(Clone, PartialEq, Debug)]
pub enum PaneView {
    /// The selected day's daily note.
    Day,
    /// The weekly note of the week containing the selected day.
    Week,
    /// The monthly note of the month containing the selected day.
    Month,
    /// A note from the `Notes/` tree.
    Note(PathBuf),
    /// A file from a sidebar Library root: rendered by kind (markdown
    /// editor, image, or a metadata card), never fed into tasks or links.
    Library(PathBuf),
    /// A generated list of open tasks from the daily notes.
    Tasks(TaskQuery),
}

/// The hold-for-heading gesture over a day drop target: dwelling an
/// in-flight line drag on a day for a moment opens a menu of that day's
/// headings; sliding onto one and releasing drops at that section's end.
pub(crate) enum HoldState {
    Idle,
    /// The pointer is dwelling on a day; the timer opens the menu unless
    /// the pointer moves away first (dropping the task cancels it).
    Arming {
        day: NaiveDate,
        anchor: gpui::Point<gpui::Pixels>,
        _timer: Task<()>,
    },
    Open(HoldMenu),
}

/// A drag on a sidebar timeline block. Times are recomputed from the
/// pointer each frame (the block renders at the provisional slot) and the
/// note line is rewritten only on release.
pub(crate) struct TimelineDrag {
    pub line_idx: usize,
    /// The raw line at grab time, the write-back verification token.
    pub expected: String,
    pub start: chrono::NaiveTime,
    pub end: Option<chrono::NaiveTime>,
    /// Dragging the bottom edge (retime the end) rather than the body
    /// (move the whole block).
    pub resize: bool,
    /// Pointer minutes-from-midnight minus block-start minutes at grab
    /// time, so the block doesn't snap its top edge to the pointer.
    pub grab_offset_min: i32,
    pub origin: gpui::Point<gpui::Pixels>,
    pub position: gpui::Point<gpui::Pixels>,
    /// True once the pointer has travelled past the drag threshold;
    /// releases before that are clicks, not edits.
    pub moved: bool,
}

pub(crate) struct HoldMenu {
    pub day: NaiveDate,
    pub items: Vec<HoldItem>,
    /// Anchor for the popup, near the pointer at open time.
    pub origin: gpui::Point<gpui::Pixels>,
    /// Rows' painted bounds, keyed by heading line index (`TOP_OF_NOTE` for
    /// the synthetic first row): the release hit-tests these. The mouse
    /// button is down throughout, so rows carry no click handlers.
    pub item_bounds: HoldItemBounds,
    pub menu_bounds: std::rc::Rc<std::cell::RefCell<Option<gpui::Bounds<gpui::Pixels>>>>,
}

pub(crate) type HoldItemBounds =
    std::rc::Rc<std::cell::RefCell<Vec<(usize, gpui::Bounds<gpui::Pixels>)>>>;

pub(crate) struct HoldItem {
    pub line_idx: usize,
    /// The raw heading line, for verify-by-content at drop time.
    pub raw: String,
    pub display: String,
    pub level: u8,
}

/// Where the user was going when a failed save stopped them.
pub(crate) enum Leaving {
    Quit,
    CloseWindow,
    CloseSettings,
    /// To another view, on this day.
    Go(PaneView, NaiveDate),
}

/// A way out the save-error box can still offer. It stands for exactly the
/// text its recovery copy holds, so any edit withdraws it.
pub(crate) struct Waiting {
    leaving: Leaving,
    text: String,
    _edits: Subscription,
}

/// Sentinel item key for the menu's "Top of note" row.
pub(crate) const TOP_OF_NOTE: usize = usize::MAX;
/// Most headings the hold menu lists: it can't scroll mid-drag, so the tail
/// of a very long note is summarised instead.
pub(crate) const HOLD_MENU_CAP: usize = 16;

pub struct Workspace {
    pub settings: Settings,
    pub(crate) focus_handle: FocusHandle,
    pub(crate) overlay_focus: FocusHandle,
    pub layout: LayoutMode,
    pub(crate) sidebar_open: bool,
    /// The one open overlay (picker, switcher, or capture), if any.
    pub(crate) overlay: Option<Overlay>,
    /// The settings page, replacing the whole area below the titlebar while
    /// open. Its batch edits apply when it closes.
    pub(crate) settings_view: Option<gpui::Entity<crate::settings_dialog::SettingsEditor>>,
    /// The single-buffer editor over the pane's document: the only editing
    /// model. The Writing layout is a focused-width view of the same
    /// editor, not a separate one. Absent when nothing here is editable
    /// (task views, unreadable notes, missing root).
    pub(crate) note_editor: Option<gpui::Entity<crate::note_editor::NoteEditor>>,
    pub(crate) _note_editor_sub: Option<gpui::Subscription>,
    pub sessions: Vec<Session>,
    pub active_session: usize,
    next_session_id: u64,
    pub cal_offset: i32,
    pub notes_root: PathBuf,
    pub(crate) notes_root_override: Option<PathBuf>,
    pub selected_day: NaiveDate,
    pub view: PaneView,
    /// The pane's document as read from disk (or the daily template for a
    /// day with no file yet), seeded into the editor on each reload.
    pub(crate) doc_text: Option<String>,
    /// The file `doc_text` was read from (`.md` or NotePlan's `.txt`).
    pub(crate) doc_path: Option<PathBuf>,
    /// Lines elsewhere that link to the pane's document.
    pub mentions: Vec<notes::Mention>,
    /// Syncthing conflict copies sitting next to the pane's document.
    pub conflicts: Vec<PathBuf>,
    /// Every Syncthing conflict in the vault as (owner note, conflict copy),
    /// for the sidebar's conflict list: conflicts on notes that aren't open
    /// would otherwise stay invisible.
    pub vault_conflicts: Vec<(PathBuf, PathBuf)>,
    /// Read error for the pane's document: the file exists but couldn't be
    /// read (permissions, invalid UTF-8). Rendered instead of pretending
    /// there is no note.
    pub doc_error: Option<String>,
    /// Daily notes that exist but couldn't be read this reload.
    pub notes_scan_errors: usize,
    /// The configured notes folder doesn't exist (unmounted drive, moved
    /// path): the note pane blocks instead of showing a convincing empty
    /// vault, and nothing writes into the void.
    pub root_missing: bool,
    /// Daily-note file per date, for calendar indicators and lookups.
    pub note_days: HashMap<NaiveDate, PathBuf>,
    /// Per-day open/done task tallies (by due date) for the calendar's
    /// NotePlan-style day indicators.
    pub day_stats: HashMap<NaiveDate, notes::DayTaskStats>,
    /// Every open task across the daily notes, newest first.
    pub open_tasks: Vec<notes::TaskRef>,
    /// Visible rows of the sidebar Notes browser.
    pub notes_tree: Vec<notes::NoteEntry>,
    /// Folders currently expanded in the Notes browser.
    pub(crate) notes_expanded: HashSet<PathBuf>,
    /// Each configured library root with its visible tree rows, in the
    /// settings order. Rebuilt on reload; empty when no roots are set.
    pub library_trees: Vec<(PathBuf, Vec<notes::LibraryEntry>)>,
    /// Library roots and folders currently expanded in the sidebar.
    pub(crate) library_expanded: HashSet<PathBuf>,
    /// Images sharing the open library image's folder, for the sibling
    /// strip under the image view. Computed on reload, not per frame.
    pub(crate) library_siblings: Vec<PathBuf>,
    /// The plain-text editor over a library code/text file. Present only
    /// while a Text-kind library file is on screen.
    pub(crate) library_text: Option<crate::vault_state::LibraryTextEditor>,
    /// Open/done task tallies for Monday..Sunday of the selected day's week,
    /// so the week strip can show the same indicators as the calendar.
    pub week_stats: [notes::DayTaskStats; 7],
    /// Time-blocked lines of the selected day's note, for the sidebar's
    /// timeline view; empty for other views. Recomputed on reload, not per
    /// frame.
    pub day_timeline: Vec<notes::TimeBlock>,
    /// Whether the sidebar's day timeline hangs open under the calendar
    /// (the clock tab); while open the other sidebar sections make way and
    /// the sidebar scroll scrolls the timeline. Session state, not a
    /// setting.
    pub(crate) timeline_open: bool,
    /// An in-flight drag of a timeline block: moving it to another time,
    /// resizing its end, or carrying it onto a calendar day.
    pub(crate) timeline_drag: Option<TimelineDrag>,
    /// The timeline's 24-hour canvas bounds from the last paint, the ruler
    /// that converts drag positions to clock times.
    pub(crate) timeline_bounds:
        std::rc::Rc<std::cell::RefCell<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// Open-task counts for the Today/Open/Overdue views, from the last
    /// reload; renders read these instead of re-scanning per frame.
    pub(crate) task_counts: [usize; 3],
    /// Recent entries from `.kairn/activity.jsonl`, newest first: what
    /// agents did to the notes via the CLI, for the sidebar's Agents feed.
    pub agent_activity: Vec<notes::ActivityEntry>,
    /// Recent writes by this instance, for watcher self-event suppression.
    pub(crate) self_writes: crate::vault_state::SelfWrites,
    /// Daily-note text carried across reloads; unchanged files skip the read.
    pub(crate) daily_cache: notes::TextCache,
    /// Non-daily note text (period notes, Notes/ files) for the task scan.
    pub(crate) note_cache: notes::TextCache,
    /// Week-strip day cells' window bounds from the last paint, captured so
    /// a task drag can hit-test its drop day without a second layout pass.
    pub(crate) week_strip_bounds: crate::vault_state::DayBounds,
    /// Mini-calendar day cells' window bounds, same contract as the strip.
    pub(crate) calendar_drop_bounds: crate::vault_state::DayBounds,
    /// Sidebar Daily rows' window bounds, same contract as the strip.
    pub(crate) daily_drop_bounds: crate::vault_state::DayBounds,
    /// The sidebar scroll container's window bounds this frame. Cells
    /// scrolled out of its clip still prepaint their capture canvases, so a
    /// sidebar drop must also fall inside this to count.
    pub(crate) sidebar_bounds:
        std::rc::Rc<std::cell::RefCell<Option<gpui::Bounds<gpui::Pixels>>>>,
    /// Hold-for-heading state: dwelling a drag on a day target for a moment
    /// opens a menu of that day's headings to drop under.
    pub(crate) hold: HoldState,
    /// Structural undo: cross-note moves and timeline retimes, which the
    /// note buffer's own undo cannot represent. The undo chord orders these
    /// against buffer steps by timestamp.
    pub(crate) vault_history: crate::history::VaultHistory,
    /// The sidebar scroll position, tracked so synthesized momentum can
    /// keep it moving after a touchpad flick (see `sidebar_flick`).
    pub(crate) sidebar_scroll: gpui::ScrollHandle,
    /// Timestamped vertical deltas from the last ~100ms of touchpad
    /// scrolling, the velocity source for synthesized momentum.
    pub(crate) sidebar_flick_samples: std::collections::VecDeque<(std::time::Instant, f32)>,
    /// The pending momentum watchdog or animation; replacing it cancels
    /// the old one, so fresh finger input always wins.
    pub(crate) _sidebar_kinetic_task: Option<Task<()>>,
    _activity_timer: Task<()>,
    /// Watches the notes root so outside edits (agents, Syncthing, NotePlan
    /// elsewhere) appear without a restart. Dropped with the workspace.
    pub(crate) _notes_watcher: Option<notify::RecommendedWatcher>,
    pub(crate) _notes_watch_task: Task<()>,
    /// One watcher per library root (agent writes and Syncthing must appear
    /// live there too), plus the shared debounce task draining their events.
    pub(crate) _library_watchers: Vec<notify::RecommendedWatcher>,
    pub(crate) _library_watch_task: Option<Task<()>>,
    /// The OS calendar and reminders store as the day view and timeline
    /// show it (macOS; empty elsewhere).
    pub(crate) agenda: crate::agenda_source::Agenda,
    /// What had the keyboard when the open overlay took it.
    pub(crate) focus_before_overlay: Option<FocusHandle>,
    /// What a failed save stopped, until an edit or a good save.
    pub(crate) waiting: Option<Waiting>,
    _focus_lost: Subscription,
    _app_quit: Subscription,
}

impl Workspace {
    pub fn new(settings: Settings, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // Sidebar status dots reflect the PTY foreground process. Poll it here
        // and repaint only when a session's busy state actually changed: a
        // repaint is a full-window rebuild, far too expensive for a blind tick.
        let activity_timer = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let tick = this.update(cx, |ws, cx| {
                    let mut changed = false;
                    for session in &mut ws.sessions {
                        let busy = session.is_busy();
                        if busy != session.busy {
                            session.busy = busy;
                            changed = true;
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                });
                if tick.is_err() {
                    break;
                }
            }
        });

        // KAIRN_ROOT overrides the configured notes folder for this process
        // only (dev, testing, screenshots); it is never written to settings.
        // The CLI honours the same variable via --root.
        let notes_root_override = std::env::var_os("KAIRN_ROOT")
            .filter(|r| !r.is_empty()).map(PathBuf::from);
        let notes_root = settings.effective_notes_root(notes_root_override.as_deref());
        // A configured folder that isn't there means an unmounted drive or
        // a moved path: creating a fresh empty vault at that spot would be
        // worse than stopping. The default ~/kairn is always created.
        let root_missing = (notes_root_override.is_some()
            || settings.notes_root.as_deref().is_some_and(|r| !r.is_empty()))
            && !notes_root.is_dir();
        if !root_missing {
            notes::ensure_layout(&notes_root);
        }
        let self_writes = crate::vault_state::SelfWrites::default();
        let recovery = notes::recovery_directory();
        if !notes::recovery_files(&recovery).is_empty() {
            let window = window.window_handle();
            cx.defer(move |cx| {
                let _ = window.update(cx, |_, window, cx| {
                    window.push_notification(format!("Unsaved edits have recovery copies in {}", recovery.display()), cx);
                });
            });
        }
        let (notes_watcher, notes_watch_task) =
            Self::watch_notes(notes_root.clone(), self_writes.clone(), cx);
        let (library_watchers, library_watch_task) =
            Self::watch_library(settings.library_roots(), self_writes.clone(), cx);

        // Closing the window must not drop a pending edit.
        let flush = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            if !flush
                .update(cx, |ws, cx| ws.flush_before(Leaving::CloseWindow, cx))
                .unwrap_or(true)
            {
                return false;
            }
            if cfg!(target_os = "macos") {
                // Minimize instead of destroying the window: the workspace
                // (and its live terminal sessions) survives, and a Dock
                // click brings it back. Destroying it leaves a windowless
                // process the Dock can't reopen. Quit remains the way to
                // exit.
                minimize_soon(window, cx);
                false
            } else {
                // Linux: a closed window with no Dock to reopen from would
                // strand a headless process, so close means quit.
                cx.quit();
                true
            }
        });

        // A quit from the Dock, a logout and a restart ask nobody and only
        // tell. Nothing saves while an accent is half typed, so it ends first.
        let app_quit = cx.on_app_quit(|ws, cx| {
            if let Some(editor) = &ws.note_editor {
                editor.update(cx, |ed, cx| ed.end_composition(cx));
            }
            ws.flush_note_editor(cx);
            async {}
        });
        // Shortcuts reach the workspace only from something focused inside it.
        let focus_lost =
            cx.on_focus_lost(window, |ws, window, _| window.focus(&ws.focus_handle));

        let mut this = Self {
            settings,
            focus_handle: cx.focus_handle(),
            overlay_focus: cx.focus_handle(),
            layout: LayoutMode::Split,
            sidebar_open: true,
            overlay: None,
            settings_view: None,
            note_editor: None,
            _note_editor_sub: None,
            sessions: Vec::new(),
            active_session: 0,
            next_session_id: 1,
            cal_offset: 0,
            notes_root,
            notes_root_override,
            selected_day: Local::now().date_naive(),
            view: PaneView::Day,
            doc_text: None,
            doc_path: None,
            mentions: Vec::new(),
            conflicts: Vec::new(),
            vault_conflicts: Vec::new(),
            doc_error: None,
            notes_scan_errors: 0,
            root_missing,
            note_days: HashMap::new(),
            day_stats: HashMap::new(),
            open_tasks: Vec::new(),
            notes_tree: Vec::new(),
            notes_expanded: HashSet::new(),
            library_trees: Vec::new(),
            library_expanded: HashSet::new(),
            library_siblings: Vec::new(),
            library_text: None,
            week_stats: [notes::DayTaskStats::default(); 7],
            day_timeline: Vec::new(),
            task_counts: [0; 3],
            agent_activity: Vec::new(),
            self_writes,
            daily_cache: notes::TextCache::default(),
            note_cache: notes::TextCache::default(),
            week_strip_bounds: Default::default(),
            calendar_drop_bounds: Default::default(),
            daily_drop_bounds: Default::default(),
            sidebar_bounds: Default::default(),
            timeline_open: false,
            timeline_drag: None,
            timeline_bounds: Default::default(),
            sidebar_scroll: gpui::ScrollHandle::new(),
            sidebar_flick_samples: std::collections::VecDeque::new(),
            _sidebar_kinetic_task: None,
            hold: HoldState::Idle,
            vault_history: Default::default(),
            _activity_timer: activity_timer,
            _notes_watcher: notes_watcher,
            _notes_watch_task: notes_watch_task,
            _library_watchers: library_watchers,
            _library_watch_task: library_watch_task,
            agenda: Default::default(),
            focus_before_overlay: None,
            waiting: None,
            _focus_lost: focus_lost,
            _app_quit: app_quit,
        };
        this.reload_notes(cx);
        this.init_agenda(window, cx);
        // No session on launch: the terminal pane opens on the start page
        // and the first session is whatever the user picks there. Nothing has
        // had the keyboard yet, so there is no loss of it to listen for.
        window.focus(&this.focus_handle);
        this
    }

    // ----- sessions -----

    pub fn spawn_session(
        &mut self,
        kind: SessionKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.settings.sessions_enabled {
            return;
        }
        let id = self.next_session_id;
        self.next_session_id += 1;
        let weak = cx.weak_entity();
        match spawn(id, kind, weak, window, cx) {
            Ok(session) => {
                self.sessions.push(session);
                self.activate_session(self.sessions.len() - 1, window, cx);
                self.overlay = None;
                self.focus_before_overlay = None;
            }
            Err(e) => {
                eprintln!("kairn: failed to start session: {e}");
                self.close_overlays(window, cx);
            }
        }
        cx.notify();
    }

    pub fn activate_session(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings.sessions_enabled || idx >= self.sessions.len() {
            return;
        }
        self.active_session = idx;
        // Activating a session must show its terminal.
        if !self.layout.shows_terminal() {
            self.layout = LayoutMode::Split;
        }
        self.focus_active_terminal(window, cx);
        cx.notify();
    }

    pub fn focus_active_terminal(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(session) = self.sessions.get(self.active_session) {
            session.view.read(cx).focus_handle().clone().focus(window);
        }
    }

    /// Put the keyboard in the document on screen: the note editor, or the
    /// Library file's text box. With neither drawn it goes to the settings
    /// page when that is open, else to the workspace itself.
    pub(crate) fn focus_document(&self, window: &mut Window, cx: &App) {
        let handle = if let Some(settings) = &self.settings_view {
            Some(settings.read(cx).focus_handle())
        } else if self.layout == LayoutMode::TerminalFull {
            None
        } else if let Some(editor) = &self.note_editor {
            Some(editor.read(cx).focus_handle(cx))
        } else {
            self.library_text.as_ref().map(|ed| ed.input.read(cx).focus_handle(cx))
        };
        window.focus(handle.as_ref().unwrap_or(&self.focus_handle));
    }

    /// The layout changed, so whatever had the keyboard may be gone: give it
    /// to a terminal on screen when `terminal` asks for one, else to the
    /// document. An overlay or the settings page covers the panes and keeps it.
    fn focus_after_layout(&self, terminal: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay.is_some() || self.settings_view.is_some() {
            return;
        }
        if terminal && self.layout.shows_terminal() && !self.sessions.is_empty() {
            self.focus_active_terminal(window, cx);
        } else {
            self.focus_document(window, cx);
        }
    }

    /// Signal the process; the child wait task removes the session on exit.
    pub fn close_session(&mut self, idx: usize) {
        if let Some(session) = self.sessions.get_mut(idx) {
            session.terminate();
        }
    }

    pub fn set_session_title(&mut self, id: u64, title: SharedString, cx: &mut Context<Self>) {
        if let Some(session) = self.sessions.iter_mut().find(|s| s.id == id)
            && session.title != title {
                session.title = title;
                cx.notify();
            }
    }

    pub(crate) fn session_visible(&self, id: u64) -> bool {
        self.settings.sessions_enabled
            && self.layout.shows_terminal()
            && self.settings_view.is_none()
            && self.overlay.is_none()
            && self.sessions.get(self.active_session).is_some_and(|session| session.id == id)
    }

    pub fn handle_session_exit(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let active_id = self.sessions.get(self.active_session).map(|session| session.id);
        let focus_next = active_id == Some(id)
            && self.session_visible(id)
            && self.sessions[self.active_session].view.read(cx).focus_handle().is_focused(window);
        self.sessions.retain(|session| session.id != id);
        self.active_session = active_id
            .and_then(|active| self.sessions.iter().position(|session| session.id == active))
            .unwrap_or_else(|| self.active_session.min(self.sessions.len().saturating_sub(1)));
        if focus_next {
            self.focus_active_terminal(window, cx);
        }
        cx.notify();
    }

    // ----- action handlers -----

    pub(crate) fn on_toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        cx.notify();
    }

    fn on_toggle_terminal_full(
        &mut self,
        _: &ToggleTerminalFull,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.settings.sessions_enabled {
            return;
        }
        self.layout = if self.layout == LayoutMode::TerminalFull {
            LayoutMode::Split
        } else {
            LayoutMode::TerminalFull
        };
        self.focus_after_layout(true, window, cx);
        cx.notify();
    }

    fn on_toggle_writing(
        &mut self,
        _: &ToggleWriting,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Writing toggles back to the normal working layout, which is
        // full-width notes when sessions are off (there is no split to
        // return to) and the split otherwise.
        let base = if self.settings.sessions_enabled {
            LayoutMode::Split
        } else {
            LayoutMode::NotesFull
        };
        self.layout = if self.layout == LayoutMode::Writing {
            base
        } else {
            LayoutMode::Writing
        };
        self.focus_after_layout(false, window, cx);
        cx.notify();
    }

    /// The titlebar segment: set one of the three layouts directly. Split and
    /// TerminalFull hand focus to an open terminal; the others, to the
    /// document. Also the escape from Writing back into a normal layout.
    pub(crate) fn set_layout(&mut self, mode: LayoutMode, window: &mut Window, cx: &mut Context<Self>) {
        // Notes-only has no terminal layouts to switch to.
        if !self.settings.sessions_enabled && mode.shows_terminal() {
            return;
        }
        if self.layout == mode {
            return;
        }
        self.layout = mode;
        self.focus_after_layout(true, window, cx);
        cx.notify();
    }

    /// Whether a sidebar section is collapsed, by its header label.
    pub fn section_collapsed(&self, label: &str) -> bool {
        self.settings.sidebar_collapsed.iter().any(|s| s == label)
    }

    /// Collapse or expand a sidebar section, persisted like every other
    /// setting.
    pub fn toggle_section(&mut self, label: &str, cx: &mut Context<Self>) {
        match self.settings.sidebar_collapsed.iter().position(|s| s == label) {
            Some(i) => {
                self.settings.sidebar_collapsed.remove(i);
            }
            None => self.settings.sidebar_collapsed.push(label.to_string()),
        }
        if let Err(e) = self.settings.save() {
            eprintln!("kairn: failed to save settings: {e}");
        }
        cx.notify();
    }

    /// Set week-strip visibility: "always", "daily", or "off".
    pub fn set_week_strip(&mut self, mode: &str, cx: &mut Context<Self>) {
        if self.settings.week_strip == mode {
            return;
        }
        self.settings.week_strip = mode.to_string();
        if let Err(e) = self.settings.save() {
            eprintln!("kairn: failed to save settings: {e}");
        }
        cx.notify();
    }

    /// Show or hide the sidebar's Agents activity section.
    pub fn set_show_agents(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.settings.show_agents == on {
            return;
        }
        self.settings.show_agents = on;
        if let Err(e) = self.settings.save() {
            eprintln!("kairn: failed to save settings: {e}");
        }
        cx.notify();
    }

    /// Show or hide the sidebar's Daily section.
    pub fn set_show_daily(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.settings.show_daily == on {
            return;
        }
        self.settings.show_daily = on;
        if let Err(e) = self.settings.save() {
            eprintln!("kairn: failed to save settings: {e}");
        }
        cx.notify();
    }

    /// Show or hide the sidebar's Tasks section.
    pub fn set_show_tasks(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.settings.show_tasks == on {
            return;
        }
        self.settings.show_tasks = on;
        if let Err(e) = self.settings.save() {
            eprintln!("kairn: failed to save settings: {e}");
        }
        cx.notify();
    }

    /// Turn terminal sessions on or off. Off makes the app notes-only: the
    /// layout drops to full-width notes if a terminal layout was showing, and
    /// the session UI and shortcuts stop responding. Live sessions keep their
    /// processes so they return unchanged when sessions are turned back on.
    pub fn set_sessions_enabled(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.settings.sessions_enabled == on {
            return;
        }
        self.settings.sessions_enabled = on;
        if !on && self.layout.shows_terminal() {
            self.layout = LayoutMode::NotesFull;
        }
        if let Err(e) = self.settings.save() {
            eprintln!("kairn: failed to save settings: {e}");
        }
        cx.notify();
    }

    /// Order library files by "modified" (newest first) or "name".
    pub fn set_library_sort(&mut self, mode: &str, cx: &mut Context<Self>) {
        if self.settings.library_sort == mode {
            return;
        }
        self.settings.library_sort = mode.to_string();
        if let Err(e) = self.settings.save() {
            eprintln!("kairn: failed to save settings: {e}");
        }
        self.reload_library_trees();
        cx.notify();
    }

    pub(crate) fn on_toggle_theme(&mut self, _: &ToggleThemeMode, window: &mut Window, cx: &mut Context<Self>) {
        // With a custom theme active, the toggle jumps to the built-in of
        // the opposite mode: a predictable escape hatch, not a cycle.
        let name = match cx.kairn().mode {
            Mode::Dark => "light",
            Mode::Light => "dark",
        };
        self.set_theme(name, window, cx);
    }

    pub fn set_theme(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.theme = name.to_string();
        if let Err(e) = self.settings.save() {
            eprintln!("kairn: failed to save settings: {e}");
        }
        theme::apply(&self.settings, &self.notes_root, Some(window), cx);
        self.retheme_sessions(cx);
        cx.notify();
    }

    /// Push the active theme's terminal palette and mono font into every
    /// live session.
    pub(crate) fn retheme_sessions(&self, cx: &mut Context<Self>) {
        let (colors, font) = {
            let t = cx.kairn();
            (t.term_colors.clone(), t.mono_font.to_string())
        };
        for session in &self.sessions {
            session.view.update(cx, |view, cx| {
                let mut config = view.config().clone();
                config.colors = colors.clone();
                config.font_family = font.clone();
                view.update_config(config, cx);
            });
        }
    }

    pub(crate) fn on_open_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings(window, cx);
    }

    /// Open the settings page, or close it (applying its edits) when it is
    /// already up, so the settings chord toggles.
    pub fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_view.is_some() {
            self.close_settings(window, cx);
            return;
        }
        self.overlay = None;
        self.focus_before_overlay = None;
        let editor = crate::settings_dialog::open(self, window, cx);
        window.focus(&editor.read(cx).focus_handle());
        self.settings_view = Some(editor);
        cx.notify();
    }

    /// Close the settings page, applying its batch edits. The patch is
    /// collected in the editor's context and applied here, so neither
    /// entity re-enters the other.
    pub(crate) fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.flush_before(Leaving::CloseSettings, cx) {
            self.finish_closing_settings(window, cx);
        }
    }

    fn finish_closing_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.settings_view.take() {
            let patch = editor.update(cx, |editor, cx| editor.collect_patch(cx));
            self.apply_settings(patch, window, cx);
            window.focus(&self.focus_handle);
            cx.notify();
        }
    }

    fn on_new_local_session(
        &mut self,
        _: &NewLocalSession,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.settings.sessions_enabled {
            return;
        }
        self.spawn_session(SessionKind::Local, window, cx);
    }

    fn on_quit(&mut self, _: &Quit, _: &mut Window, cx: &mut Context<Self>) {
        if self.flush_before(Leaving::Quit, cx) {
            cx.quit();
        }
    }

    // ----- leaving a document that cannot be saved -----

    /// Flush on the way out; a refusal is remembered.
    fn flush_before(&mut self, leaving: Leaving, cx: &mut Context<Self>) -> bool {
        let saved = self.flush_note_editor(cx);
        if !saved {
            self.stopped_leaving(leaving, cx);
        }
        saved
    }

    /// The save behind the save-error box: the open note's, else the Library
    /// text file's.
    pub(crate) fn failing_save<'a>(&'a self, cx: &'a App) -> Option<&'a notes::DocumentLifecycle> {
        self.note_editor
            .as_ref()
            .map(|ed| &ed.read(cx).lifecycle)
            .filter(|lifecycle| lifecycle.error().is_some())
            .or_else(|| {
                self.library_text
                    .as_ref()
                    .map(|ed| &ed.lifecycle)
                    .filter(|lifecycle| lifecycle.error().is_some())
            })
    }

    /// Whether the save-error box offers to leave anyway: something is waiting,
    /// and the text it would leave behind is in a recovery copy.
    pub(crate) fn can_leave_anyway(&self, cx: &App) -> bool {
        self.waiting.is_some() && self.failing_save(cx).is_some_and(|save| save.recovered())
    }

    /// A flush refused, so the user is still here: remember where they were
    /// going, for the save-error box to offer.
    pub(crate) fn stopped_leaving(&mut self, leaving: Leaving, cx: &mut Context<Self>) {
        if let Leaving::Go(view, day) = &leaving
            && *view == self.view
            && *day == self.selected_day
        {
            return;
        }
        let failing_note = self
            .note_editor
            .clone()
            .filter(|ed| ed.read(cx).lifecycle.error().is_some());
        let (text, edits) = if let Some(editor) = failing_note {
            let text = editor.read(cx).doc().to_string();
            let edits = cx.observe(&editor, |ws, editor, cx| {
                let editor = editor.read(cx);
                if editor.lifecycle.error().is_none()
                    || ws.waiting.as_ref().is_some_and(|w| w.text != editor.doc())
                {
                    ws.waiting = None;
                    cx.notify();
                }
            });
            (text, edits)
        } else if let Some(ed) =
            self.library_text.as_ref().filter(|ed| ed.lifecycle.error().is_some())
        {
            let input = ed.input.clone();
            let text = input.read(cx).value().to_string();
            let edits = cx.observe(&input, |ws, input, cx| {
                let value = input.read(cx).value();
                if ws.waiting.as_ref().is_some_and(|w| w.text != value.as_ref()) {
                    ws.waiting = None;
                    cx.notify();
                }
            });
            (text, edits)
        } else {
            // Refused without a failed save, as while an accent is half typed.
            return;
        };
        self.waiting = Some(Waiting { leaving, text, _edits: edits });
        // The box is drawn over the note, which a full-screen terminal hides.
        if self.layout == LayoutMode::TerminalFull {
            self.layout = LayoutMode::Split;
        }
        cx.notify();
    }

    /// Do what a failed save stopped, without saving again: the recovery copy
    /// keeps the text. Leaving the document drops its unsaved edits here;
    /// closing the settings page or minimizing leaves it open with them.
    pub(crate) fn leave_anyway(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_leave_anyway(cx) {
            return;
        }
        let Some(waiting) = self.waiting.take() else { return };
        match waiting.leaving {
            Leaving::CloseSettings => self.finish_closing_settings(window, cx),
            Leaving::CloseWindow if cfg!(target_os = "macos") => minimize_soon(window, cx),
            Leaving::Quit | Leaving::CloseWindow => {
                self.drop_open_document();
                cx.quit();
            }
            Leaving::Go(view, day) => {
                self.drop_open_document();
                match view {
                    PaneView::Day => self.select_day(day, cx),
                    PaneView::Week => self.select_week(day, cx),
                    PaneView::Month => self.select_month(day, cx),
                    PaneView::Note(path) => self.open_note(path, cx),
                    PaneView::Library(path) => self.open_library_file(path, window, cx),
                    PaneView::Tasks(query) => self.open_task_view(query, cx),
                }
            }
        }
        cx.notify();
    }

    /// Let go of the open document as it stands: every flush after this finds
    /// nothing to save.
    fn drop_open_document(&mut self) {
        self.note_editor = None;
        self._note_editor_sub = None;
        self.library_text = None;
    }

    /// A press of either send chord, before the editor sees it: a held key's
    /// repeats stop here.
    fn on_send_press(&mut self, cx: &mut Context<Self>) {
        if !self.agenda.accept_send_press(crate::note_editor::now_ms()) {
            cx.stop_propagation();
        }
    }

    /// Whether the active terminal has the keyboard: the undo chords are then
    /// taken and dropped, never applied to a note the user is not typing in
    /// nor passed on to the running program.
    pub(crate) fn terminal_has_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        self.sessions
            .get(self.active_session)
            .is_some_and(|session| session.view.read(cx).focus_handle().is_focused(window))
    }

    /// The undo chord, owned here rather than by the editor: whichever the
    /// user did most recently is what gets taken back, a buffer
    /// step (typing, an in-note reorder) or a structural op (a block moved
    /// to another day, a timeline retime). Text inputs bind their own undo
    /// in a deeper context and never reach this.
    fn on_undo(&mut self, _: &EditorUndo, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_view.is_some() || self.terminal_has_focus(window, cx) {
            return;
        }
        let (buffer_ms, forgotten_ms) = self.note_editor.as_ref().map_or((None, None), |e| {
            let editor = e.read(cx);
            (editor.last_undo_ms(), editor.forgotten_undo_ms())
        });
        match undo_target(buffer_ms, forgotten_ms, self.vault_history.last_undo_ms()) {
            UndoTarget::Vault => self.vault_undo(window, cx),
            UndoTarget::Note => {
                if let Some(editor) = &self.note_editor {
                    editor.update(cx, |ed, cx| ed.undo(cx));
                }
            }
            UndoTarget::Nothing => {}
        }
    }

    /// Redo mirrors undo: steps were undone newest-first across both
    /// histories, so they re-apply oldest-first.
    fn on_redo(&mut self, _: &EditorRedo, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_view.is_some() || self.terminal_has_focus(window, cx) {
            return;
        }
        let buffer_ms = self.note_editor.as_ref().and_then(|e| e.read(cx).last_redo_ms());
        let vault_ms = self.vault_history.last_redo_ms();
        let structural = match (buffer_ms, vault_ms) {
            (Some(b), Some(v)) => v < b,
            (None, Some(_)) => true,
            _ => false,
        };
        if structural {
            self.vault_redo(window, cx);
        } else if let Some(editor) = &self.note_editor {
            editor.update(cx, |ed, cx| ed.redo(cx));
        }
    }

    fn on_activate_nth(&mut self, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_session(n, window, cx);
    }

    // Terminal font zoom, carried over from the spike (cmd/ctrl +/-).
    fn on_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        if !(ks.modifiers.platform || ks.modifiers.control) {
            return;
        }
        let delta = match ks.key.as_str() {
            "+" | "=" => 1.0,
            "-" => -1.0,
            _ => return,
        };
        if let Some(session) = self.sessions.get(self.active_session) {
            session.view.update(cx, |terminal, cx| {
                let mut config = terminal.config().clone();
                let new_size = config.font_size + px(delta);
                if new_size >= px(6.0) {
                    config.font_size = new_size;
                    terminal.update_config(config, cx);
                }
            });
            cx.stop_propagation();
        }
    }
}

/// Minimize the window once the caller has returned: AppKit's close-button
/// sequence reverses a miniaturize issued from inside windowShouldClose.
fn minimize_soon(window: &Window, cx: &mut App) {
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        cx.background_executor().timer(Duration::from_millis(50)).await;
        handle.update(cx, |_, window, _| window.minimize_window()).ok();
    })
    .detach();
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.kairn().clone();

        // The hold menu lives only as long as its drag: mouse-up and Escape
        // end the drag in the editor, and this render-side sweep folds the
        // menu (and any armed timer) the frame after.
        if !matches!(self.hold, HoldState::Idle) {
            let drag_live = self
                .note_editor
                .as_ref()
                .is_some_and(|e| e.read(cx).line_drag().is_some());
            if !drag_live {
                self.hold = HoldState::Idle;
            }
        }

        let mut body = div().flex().flex_1().min_h(px(0.));
        if let Some(editor) = &self.settings_view {
            // Settings take over everything below the titlebar. The hidden
            // panes' drop stores must not linger as invisible hit zones.
            self.sidebar_bounds.borrow_mut().take();
            self.calendar_drop_bounds.borrow_mut().clear();
            self.daily_drop_bounds.borrow_mut().clear();
            let editor = editor.clone();
            // The note's save-error box, which this page would hide.
            body = match self.render_save_error(&t, cx) {
                Some(error) => body.child(
                    div()
                        .flex()
                        .flex_col()
                        .size_full()
                        .child(div().flex_none().px(px(12.)).pt(px(12.)).child(error))
                        .child(div().flex_1().min_h(px(0.)).child(editor)),
                ),
                None => body.child(editor),
            };
        } else {
            // Writing is the focused layout: the note at a comfortable
            // measure, no sidebar.
            if self.sidebar_open && self.layout != LayoutMode::Writing {
                body = body.child(self.render_sidebar(&t, cx));
            } else {
                // No sidebar this frame: its drop targets must not linger as
                // invisible hit zones for an in-flight drag.
                self.sidebar_bounds.borrow_mut().take();
                self.calendar_drop_bounds.borrow_mut().clear();
                self.daily_drop_bounds.borrow_mut().clear();
            }
            body = body.child(self.render_main(&t, window, cx));
        }

        div()
            .id("kairn-root")
            .key_context("Workspace")
            .track_focus(&self.focus_handle)
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(t.bg)
            .text_color(t.text)
            .text_size(t.ui_px(13.))
            .when_some(t.ui_font.clone(), |d, f| d.font_family(f))
            .on_action(cx.listener(Self::on_toggle_sidebar))
            .on_action(cx.listener(Self::on_toggle_terminal_full))
            .on_action(cx.listener(Self::on_toggle_writing))
            .on_action(cx.listener(|this, _: &LayoutNotes, w, cx| {
                this.set_layout(LayoutMode::NotesFull, w, cx)
            }))
            .on_action(cx.listener(|this, _: &LayoutSplit, w, cx| {
                this.set_layout(LayoutMode::Split, w, cx)
            }))
            .on_action(cx.listener(|this, _: &LayoutTerminal, w, cx| {
                this.set_layout(LayoutMode::TerminalFull, w, cx)
            }))
            .on_action(cx.listener(|this, _: &LayoutWriting, w, cx| {
                this.set_layout(LayoutMode::Writing, w, cx)
            }))
            .on_action(cx.listener(Self::on_toggle_switcher))
            .on_action(cx.listener(Self::on_close_overlay))
            .on_action(cx.listener(Self::on_toggle_theme))
            .on_action(cx.listener(Self::on_open_settings))
            .on_action(cx.listener(Self::on_capture))
            .on_action(cx.listener(Self::on_save_note))
            .on_action(cx.listener(Self::on_undo))
            .on_action(cx.listener(Self::on_redo))
            .on_action(cx.listener(Self::on_new_local_session))
            .on_action(cx.listener(Self::on_quit))
            .capture_action(cx.listener(|this, _: &SendToReminders, _, cx| this.on_send_press(cx)))
            .capture_action(cx.listener(|this, _: &SendToCalendar, _, cx| this.on_send_press(cx)))
            .on_action(cx.listener(|this, _: &Session1, w, cx| this.on_activate_nth(0, w, cx)))
            .on_action(cx.listener(|this, _: &Session2, w, cx| this.on_activate_nth(1, w, cx)))
            .on_action(cx.listener(|this, _: &Session3, w, cx| this.on_activate_nth(2, w, cx)))
            .on_action(cx.listener(|this, _: &Session4, w, cx| this.on_activate_nth(3, w, cx)))
            .on_action(cx.listener(|this, _: &Session5, w, cx| this.on_activate_nth(4, w, cx)))
            .on_action(cx.listener(|this, _: &Session6, w, cx| this.on_activate_nth(5, w, cx)))
            .on_action(cx.listener(|this, _: &Session7, w, cx| this.on_activate_nth(6, w, cx)))
            .on_action(cx.listener(|this, _: &Session8, w, cx| this.on_activate_nth(7, w, cx)))
            .on_action(cx.listener(|this, _: &Session9, w, cx| this.on_activate_nth(8, w, cx)))
            .on_key_down(cx.listener(Self::on_key_down))
            .child(self.render_titlebar(&t, cx))
            .child(body)
            .children(
                self.settings_view
                    .is_none()
                    .then(|| self.render_settings_fab(&t, cx)),
            )
            .children(self.render_statusbar(&t, cx))
            .children(self.render_picker(&t, window, cx))
            .children(self.render_sessions_menu(&t, window, cx))
            .children(self.render_notes_menu(&t, window, cx))
            .children(self.render_switcher(&t, cx))
            .children(self.render_capture(&t, cx))
            .children(self.render_drag_ghost(&t, cx))
            .children(self.render_hold_menu(&t, window, cx))
            .children(Root::render_dialog_layer(window, cx))
            .children(Root::render_notification_layer(window, cx))
    }
}

impl Workspace {
    /// The way into Settings: a floating gear pinned to the window's
    /// bottom-left corner, above the pane content but under every overlay.
    fn render_settings_fab(&self, t: &KairnTheme, cx: &mut Context<Self>) -> impl IntoElement {
        let hover_bg = t.hover;
        let hover_text = t.text;
        div()
            .id("settings-fab")
            .absolute()
            .left(px(10.))
            .bottom(px(10.))
            .size(px(30.))
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(t.panel2)
            .border_1()
            .border_color(t.border)
            .shadow_md()
            .text_size(t.ui_px(14.))
            .text_color(t.dim)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(hover_text))
            .child("⚙")
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_settings(window, cx);
            }))
    }

    /// The hold-for-heading menu: a floating card of the target day's
    /// headings while a drag dwells on its day cell. Rows carry no click
    /// handlers (the mouse button is down for the whole gesture) — their
    /// painted bounds are captured and the release hit-tests them.
    fn render_hold_menu(
        &self,
        t: &theme::KairnTheme,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let HoldState::Open(menu) = &self.hold else { return None };
        let (_, _, position) = self.note_editor.as_ref()?.read(cx).line_drag()?;
        let hovered = menu
            .item_bounds
            .borrow()
            .iter()
            .find(|(_, b)| b.contains(&position))
            .map(|(idx, _)| *idx);
        menu.item_bounds.borrow_mut().clear();

        const MENU_W: f32 = 230.;
        let row_h = 26.;
        let shown = menu.items.len().min(HOLD_MENU_CAP);
        let truncated = menu.items.len() - shown;
        let approx_h = px(12. + row_h * (shown + 1 + usize::from(truncated > 0)) as f32);
        let viewport = window.viewport_size();
        let x = menu.origin.x.min(viewport.width - px(MENU_W + 8.)).max(px(8.));
        let y = menu.origin.y.min(viewport.height - approx_h - px(8.)).max(px(8.));

        let menu_store = menu.menu_bounds.clone();
        let mut card = div()
            .absolute()
            .left(x)
            .top(y)
            .w(px(MENU_W))
            .py(px(6.))
            .rounded(px(10.))
            .bg(t.panel)
            .border_1()
            .border_color(t.border)
            .shadow_lg()
            .text_size(t.ui_px(12.))
            .text_color(t.dim)
            .child(
                gpui::canvas(
                    move |bounds, _, _| {
                        menu_store.borrow_mut().replace(bounds);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            );

        let row = |key: usize, indent: f32, label: String, faint: bool| {
            let bounds_store = menu.item_bounds.clone();
            let is_hover = hovered == Some(key);
            div()
                .relative()
                .h(px(row_h))
                .flex()
                .items_center()
                .mx(px(5.))
                .pl(px(9. + indent))
                .pr(px(9.))
                .rounded(px(6.))
                .when(is_hover, |d| d.bg(t.sel).text_color(t.accent))
                .when(faint, |d| d.text_color(t.faint))
                .child(
                    gpui::canvas(
                        move |bounds, _, _| bounds_store.borrow_mut().push((key, bounds)),
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
                .child(label)
        };

        card = card.child(row(TOP_OF_NOTE, 0., "↑  Top of note".into(), false));
        let min_level = menu.items.iter().map(|i| i.level).min().unwrap_or(1);
        for item in menu.items.iter().take(HOLD_MENU_CAP) {
            let indent = f32::from(item.level.saturating_sub(min_level)) * 10.;
            card = card.child(row(item.line_idx, indent, item.display.clone(), false));
        }
        if truncated > 0 {
            card = card.child(
                div()
                    .h(px(row_h))
                    .flex()
                    .items_center()
                    .pl(px(14.))
                    .text_color(t.faint)
                    .child(format!("… {truncated} more")),
            );
        }
        Some(card)
    }

    /// The floating ghost that follows a line drag: a small card with the
    /// block's first line, offset from the pointer so it never sits under it
    /// (which would block the drop targets' hit-testing).
    fn render_drag_ghost(
        &self,
        t: &theme::KairnTheme,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let (line, extra, position) = self.note_editor.as_ref()?.read(cx).line_drag()?;
        let text = line.trim_start();
        let is_task = ["* ", "+ "].iter().any(|m| text.starts_with(m));
        let text = ["* ", "+ ", "- ", "> "]
            .iter()
            .find_map(|m| text.strip_prefix(m))
            .unwrap_or(text)
            .trim_start();
        let text = text.strip_prefix("[ ]").map(str::trim_start).unwrap_or(text);
        let text = text.trim_start_matches('#').trim_start();
        let text: String = text.chars().take(48).collect();
        Some(
            div()
                .absolute()
                .left(position.x + px(14.))
                .top(position.y + px(10.))
                .flex()
                .items_center()
                .gap(px(6.))
                .px(px(10.))
                .py(px(5.))
                .rounded(px(7.))
                .bg(t.panel)
                .border_1()
                .border_color(t.border)
                .shadow_md()
                .text_size(t.ui_px(12.))
                .text_color(t.dim)
                .when(is_task, |d| {
                    d.child(
                        div()
                            .w(px(10.))
                            .h(px(10.))
                            .flex_none()
                            .rounded(px(3.))
                            .border_1()
                            .border_color(t.faint),
                    )
                })
                .child(text)
                .when(extra > 0, |d| {
                    d.child(
                        div()
                            .flex_none()
                            .px(px(5.))
                            .rounded(px(4.))
                            .bg(t.sel)
                            .text_size(t.ui_px(10.))
                            .text_color(t.faint)
                            .child(format!("+{extra}")),
                    )
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{open_workspace, settings};
    use gpui::{Entity, EntityInputHandler as _, TestAppContext, VisualTestContext};

    fn open(
        cx: &mut TestAppContext,
    ) -> (tempfile::TempDir, Entity<Workspace>, &mut VisualTestContext) {
        let notes = tempfile::tempdir().unwrap();
        let (ws, cx) = open_workspace(settings(&notes), cx);
        (notes, ws, cx)
    }

    /// The primary letter chord as this platform binds it.
    fn letter(key: &str) -> String {
        if cfg!(target_os = "macos") { format!("cmd-{key}") } else { format!("super-{key}") }
    }

    fn layout_chord(digit: u8) -> String {
        if cfg!(target_os = "macos") {
            format!("cmd-alt-{digit}")
        } else {
            format!("ctrl-alt-{digit}")
        }
    }

    fn focus_note(ws: &Entity<Workspace>, cx: &mut VisualTestContext) {
        ws.update_in(cx, |ws, window, cx| {
            window.focus(&ws.note_editor.as_ref().unwrap().read(cx).focus_handle(cx));
        });
        cx.run_until_parked();
    }

    fn note_focused(ws: &Entity<Workspace>, cx: &mut VisualTestContext) -> bool {
        ws.update_in(cx, |ws, window, cx| {
            ws.note_editor
                .as_ref()
                .is_some_and(|ed| ed.read(cx).focus_handle(cx).is_focused(window))
        })
    }

    fn terminal_focused(ws: &Entity<Workspace>, cx: &mut VisualTestContext) -> bool {
        ws.update_in(cx, |ws, window, cx| ws.terminal_has_focus(window, cx))
    }

    /// Type into the open note without a key press, the way an input method does.
    fn type_text(ws: &Entity<Workspace>, text: &str, cx: &mut VisualTestContext) {
        let editor = ws.read_with(cx, |ws, _| ws.note_editor.clone().unwrap());
        editor.update_in(cx, |ed, window, cx| ed.replace_text_in_range(None, text, window, cx));
        cx.run_until_parked();
    }

    fn day_file(ws: &Entity<Workspace>, cx: &mut VisualTestContext) -> PathBuf {
        ws.read_with(cx, |ws, _| notes::daily_path(&ws.notes_root, ws.selected_day))
    }

    fn on_disk(path: &std::path::Path) -> String {
        std::fs::read_to_string(path).unwrap_or_default()
    }

    /// The system's own quit: no key press, no action, no window to ask.
    fn shut_down(cx: &mut VisualTestContext) {
        cx.app.borrow_mut().shutdown();
    }

    #[gpui::test]
    fn closing_an_overlay_gives_the_keyboard_back(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open(cx);
        focus_note(&ws, cx);
        ws.update_in(cx, |ws, window, cx| ws.on_toggle_switcher(&ToggleSwitcher, window, cx));
        cx.run_until_parked();
        assert!(!note_focused(&ws, cx), "the switcher takes the keyboard");
        ws.update_in(cx, |ws, window, cx| ws.close_overlays(window, cx));
        cx.run_until_parked();
        assert!(note_focused(&ws, cx), "after the switcher");

        ws.update_in(cx, |ws, window, cx| ws.on_capture(&Capture, window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        assert!(note_focused(&ws, cx), "after quick capture");

        // One overlay replacing another still leads back to the note.
        ws.update_in(cx, |ws, window, cx| ws.on_capture(&Capture, window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes(&letter("j"));
        cx.simulate_keystrokes("escape");
        assert!(note_focused(&ws, cx), "after two overlays");
        cx.simulate_input("x");
        let typed = ws.read_with(cx, |ws, cx| {
            ws.note_editor.as_ref().unwrap().read(cx).doc().contains('x')
        });
        assert!(typed, "the next letter goes into the note");
    }

    #[gpui::test]
    fn a_date_jump_puts_the_keyboard_in_that_day(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open(cx);
        focus_note(&ws, cx);
        ws.update_in(cx, |ws, window, cx| ws.on_toggle_switcher(&ToggleSwitcher, window, cx));
        cx.run_until_parked();
        cx.simulate_input("2027-03-05");
        cx.simulate_keystrokes("enter");
        let day = ws.read_with(cx, |ws, _| ws.selected_day);
        assert_eq!(day, NaiveDate::from_ymd_opt(2027, 3, 5).unwrap());
        assert!(note_focused(&ws, cx));
    }

    #[gpui::test]
    fn a_library_file_from_the_switcher_takes_the_keyboard(cx: &mut TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let library = tempfile::tempdir().unwrap();
        std::fs::write(library.path().join("zebra.rs"), "fn main() {}\n").unwrap();
        let mut settings = settings(&folder);
        settings.library_roots = vec![library.path().to_string_lossy().into_owned()];
        let (ws, cx) = open_workspace(settings, cx);
        ws.update_in(cx, |ws, window, cx| ws.on_toggle_switcher(&ToggleSwitcher, window, cx));
        cx.run_until_parked();
        cx.simulate_input("zebra");
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        ws.update_in(cx, |ws, window, cx| {
            assert!(matches!(ws.view, PaneView::Library(_)), "{:?}", ws.view);
            let input = &ws.library_text.as_ref().unwrap().input;
            assert!(input.read(cx).focus_handle(cx).is_focused(window));
        });
    }

    #[gpui::test]
    fn the_terminal_gets_the_keyboard_back_only_if_it_had_it(cx: &mut TestAppContext) {
        let notes = tempfile::tempdir().unwrap();
        let mut settings = settings(&notes);
        settings.sessions_enabled = true;
        let (ws, cx) = open_workspace(settings, cx);
        ws.update_in(cx, |ws, window, cx| {
            ws.sessions.push(Session::idle(1, window, cx));
            ws.activate_session(0, window, cx);
        });
        cx.run_until_parked();
        assert!(terminal_focused(&ws, cx));
        cx.simulate_keystrokes(&letter("j"));
        cx.simulate_keystrokes("escape");
        assert!(terminal_focused(&ws, cx), "it had the keyboard");

        focus_note(&ws, cx);
        cx.simulate_keystrokes(&letter("j"));
        cx.simulate_keystrokes("escape");
        assert!(note_focused(&ws, cx), "it did not");

        // Picking the session from the switcher leaves the keyboard there.
        cx.simulate_keystrokes(&letter("j"));
        cx.simulate_input("idle");
        cx.simulate_keystrokes("enter");
        assert!(terminal_focused(&ws, cx), "a picked session");
        assert!(ws.read_with(cx, |ws, _| ws.overlay.is_none()));

        // A day opened from the terminal is where the typing goes.
        cx.simulate_keystrokes(&letter("j"));
        cx.simulate_input("2027-03-05");
        cx.simulate_keystrokes("enter");
        assert!(note_focused(&ws, cx), "a day opened");
    }

    #[gpui::test]
    fn shortcuts_work_in_a_new_window(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open(cx);
        cx.simulate_keystrokes(&letter("j"));
        ws.read_with(cx, |ws, _| {
            assert!(matches!(ws.overlay, Some(Overlay::Switcher { .. })));
        });
    }

    #[gpui::test]
    fn shortcuts_work_after_a_layout_change(cx: &mut TestAppContext) {
        let notes = tempfile::tempdir().unwrap();
        let mut settings = settings(&notes);
        settings.sessions_enabled = true;
        let (ws, cx) = open_workspace(settings, cx);
        ws.update_in(cx, |ws, window, cx| ws.set_layout(LayoutMode::NotesFull, window, cx));
        focus_note(&ws, cx);
        ws.update_in(cx, |ws, window, cx| ws.set_layout(LayoutMode::TerminalFull, window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes(&layout_chord(2));
        assert_eq!(ws.read_with(cx, |ws, _| ws.layout), LayoutMode::NotesFull);
        assert!(note_focused(&ws, cx), "the note is back on screen");
        cx.simulate_keystrokes(&layout_chord(1));
        assert_eq!(ws.read_with(cx, |ws, _| ws.layout), LayoutMode::Writing);
        assert!(note_focused(&ws, cx));
    }

    #[gpui::test]
    fn the_back_row_leaves_settings_the_way_escape_does(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open(cx);
        type_text(&ws, "unsaved words", cx);
        let path = day_file(&ws, cx);
        assert!(!on_disk(&path).contains("unsaved words"));
        ws.update_in(cx, |ws, window, cx| ws.open_settings(window, cx));
        cx.run_until_parked();
        let back = cx.debug_bounds("settings-back").expect("the Back row is drawn");
        cx.simulate_click(back.center(), gpui::Modifiers::none());
        ws.update_in(cx, |ws, window, _| {
            assert!(ws.settings_view.is_none());
            assert!(ws.focus_handle.is_focused(window));
        });
        assert!(on_disk(&path).contains("unsaved words"));
    }

    #[gpui::test]
    fn quitting_saves_the_open_note(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open(cx);
        type_text(&ws, "last words", cx);
        let path = day_file(&ws, cx);
        assert!(!on_disk(&path).contains("last words"));
        shut_down(cx);
        assert!(on_disk(&path).contains("last words"));
    }

    #[gpui::test]
    fn quitting_saves_a_half_typed_accent(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open(cx);
        let path = day_file(&ws, cx);
        let editor = ws.read_with(cx, |ws, _| ws.note_editor.clone().unwrap());
        editor.update_in(cx, |ed, window, cx| {
            ed.replace_text_in_range(None, "caf", window, cx);
            ed.replace_and_mark_text_in_range(None, "´", None, window, cx);
        });
        shut_down(cx);
        assert!(on_disk(&path).contains("caf´"));
    }

    #[gpui::test]
    fn a_link_that_is_not_a_web_address_asks_first(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open(cx);
        let editor = ws.read_with(cx, |ws, _| ws.note_editor.clone().unwrap());
        let follow = |url: &str, cx: &mut VisualTestContext| {
            editor.update(cx, |ed, cx| ed.open_link(notes::LinkTarget::Url(url.into()), cx));
            cx.run_until_parked();
        };
        follow("https://a.b", cx);
        assert_eq!(cx.opened_url().as_deref(), Some("https://a.b"));
        assert!(!cx.has_pending_prompt());

        let app = "file:///Applications/Calculator.app";
        follow(app, cx);
        assert_eq!(cx.opened_url().as_deref(), Some("https://a.b"), "not opened yet");
        let (title, detail) = cx.pending_prompt().expect("a question");
        assert_eq!(title, "Open this link?");
        assert!(detail.contains(app), "{detail}");
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert_eq!(cx.opened_url().as_deref(), Some("https://a.b"));

        follow(app, cx);
        cx.simulate_prompt_answer("Open link");
        cx.run_until_parked();
        assert_eq!(cx.opened_url().as_deref(), Some(app));
    }

    /// The recovery copies holding exactly `text`.
    fn recovery_copies(text: &str) -> usize {
        notes::recovery_files(&notes::recovery_directory())
            .iter()
            .filter(|copy| on_disk(copy) == text)
            .count()
    }

    fn click(selector: &'static str, cx: &mut VisualTestContext) {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("no {selector} drawn"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    }

    fn offered(ws: &Entity<Workspace>, cx: &mut VisualTestContext) -> bool {
        ws.read_with(cx, |ws, cx| ws.can_leave_anyway(cx))
    }

    #[gpui::test]
    fn leave_anyway_goes_where_a_failed_save_stopped_you(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open(cx);
        let path = day_file(&ws, cx);
        let today = ws.read_with(cx, |ws, _| ws.selected_day);
        let next = today + chrono::Days::new(1);
        let _busy = notes::NoteLock::acquire(&path).unwrap();
        type_text(&ws, "kept in the copy: day", cx);
        assert!(!offered(&ws, cx));
        ws.update(cx, |ws, cx| ws.select_day(next, cx));
        cx.run_until_parked();
        assert_eq!(ws.read_with(cx, |ws, _| ws.selected_day), today, "still on the note");
        assert!(offered(&ws, cx));

        // More typing is not in the copy: asking again is what offers it.
        type_text(&ws, "!", cx);
        assert!(!offered(&ws, cx));
        ws.update(cx, |ws, cx| ws.select_day(next, cx));
        cx.run_until_parked();

        click("leave-anyway", cx);
        assert_eq!(ws.read_with(cx, |ws, _| ws.selected_day), next);
        assert_eq!(recovery_copies("kept in the copy: day!"), 1);
        assert!(!path.exists(), "left without saving");
        assert!(!offered(&ws, cx));
    }

    #[gpui::test]
    fn leave_anyway_is_not_offered_without_a_recovery_copy(cx: &mut TestAppContext) {
        let (notes, ws, cx) = open(cx);
        let path = day_file(&ws, cx);
        let blocked = notes.path().join("blocked");
        std::fs::write(&blocked, "not a folder").unwrap();
        let _busy = notes::NoteLock::acquire(&path).unwrap();
        ws.update(cx, |ws, cx| {
            ws.note_editor.as_ref().unwrap().update(cx, |ed, _| {
                ed.lifecycle = notes::DocumentLifecycle::new(blocked);
            });
        });
        type_text(&ws, "nowhere else", cx);
        ws.update(cx, |ws, cx| ws.open_task_view(TaskQuery::Open, cx));
        cx.run_until_parked();
        assert!(ws.read_with(cx, |ws, cx| ws.failing_save(cx).is_some()));
        assert!(!offered(&ws, cx));
        ws.update_in(cx, |ws, window, cx| ws.leave_anyway(window, cx));
        assert_eq!(ws.read_with(cx, |ws, _| ws.view.clone()), PaneView::Day);
    }

    #[gpui::test]
    fn leave_anyway_is_not_offered_after_a_good_save(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open(cx);
        let path = day_file(&ws, cx);
        let busy = notes::NoteLock::acquire(&path).unwrap();
        type_text(&ws, "saved in the end", cx);
        ws.update(cx, |ws, cx| ws.open_task_view(TaskQuery::Open, cx));
        cx.run_until_parked();
        assert!(offered(&ws, cx));
        drop(busy);
        ws.update(cx, |ws, cx| assert!(ws.flush_note_editor(cx)));
        cx.run_until_parked();
        assert!(!offered(&ws, cx));
        assert!(ws.read_with(cx, |ws, _| ws.waiting.is_none()));
        assert!(on_disk(&path).contains("saved in the end"));
    }

    #[gpui::test]
    fn leave_anyway_closes_settings_and_keeps_the_note_open(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open(cx);
        let path = day_file(&ws, cx);
        let _busy = notes::NoteLock::acquire(&path).unwrap();
        type_text(&ws, "kept in the copy: settings", cx);
        ws.update_in(cx, |ws, window, cx| ws.open_settings(window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        assert!(ws.read_with(cx, |ws, _| ws.settings_view.is_some()));
        click("leave-anyway", cx);
        ws.read_with(cx, |ws, cx| {
            assert!(ws.settings_view.is_none());
            let editor = ws.note_editor.as_ref().unwrap().read(cx);
            assert_eq!(editor.doc(), "kept in the copy: settings");
        });
        assert_eq!(recovery_copies("kept in the copy: settings"), 1);
    }

    #[gpui::test]
    fn leave_anyway_quits_without_saving_again(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open(cx);
        let path = day_file(&ws, cx);
        let busy = notes::NoteLock::acquire(&path).unwrap();
        type_text(&ws, "kept in the copy: quit", cx);
        cx.simulate_keystrokes(&letter("q"));
        drop(busy);
        click("leave-anyway", cx);
        shut_down(cx);
        assert_eq!(recovery_copies("kept in the copy: quit"), 1);
        assert!(!path.exists());
    }

    #[gpui::test]
    fn a_blocked_quit_brings_the_note_out_from_behind_the_terminal(cx: &mut TestAppContext) {
        let notes = tempfile::tempdir().unwrap();
        let mut settings = settings(&notes);
        settings.sessions_enabled = true;
        let (ws, cx) = open_workspace(settings, cx);
        let path = day_file(&ws, cx);
        let _busy = notes::NoteLock::acquire(&path).unwrap();
        type_text(&ws, "kept in the copy: terminal", cx);
        ws.update_in(cx, |ws, window, cx| ws.set_layout(LayoutMode::TerminalFull, window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes(&letter("q"));
        assert_eq!(ws.read_with(cx, |ws, _| ws.layout), LayoutMode::Split);
        assert!(cx.debug_bounds("leave-anyway").is_some());
    }

    #[gpui::test]
    fn leave_anyway_covers_a_library_text_file(cx: &mut TestAppContext) {
        let (_notes, ws, cx) = open(cx);
        let library = tempfile::tempdir().unwrap();
        let path = library.path().join("script.rs");
        std::fs::write(&path, "old\n").unwrap();
        ws.update_in(cx, |ws, window, cx| {
            ws.open_library_file(path.clone(), window, cx);
            let input = ws.library_text.as_ref().unwrap().input.clone();
            input.update(cx, |input, cx| input.set_value("kept in the copy: library", window, cx));
        });
        cx.run_until_parked();
        let _busy = notes::NoteLock::acquire(&path).unwrap();
        let today = ws.read_with(cx, |ws, _| ws.selected_day);
        ws.update(cx, |ws, cx| ws.select_day(today, cx));
        cx.run_until_parked();
        assert!(ws.read_with(cx, |ws, _| matches!(ws.view, PaneView::Library(_))));
        click("leave-anyway", cx);
        assert_eq!(ws.read_with(cx, |ws, _| ws.view.clone()), PaneView::Day);
        assert_eq!(recovery_copies("kept in the copy: library"), 1);
        assert_eq!(on_disk(&path), "old\n");
    }
}
