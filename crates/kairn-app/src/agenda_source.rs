//! The day's calendar events and reminders from the OS store, as the day
//! view and the sidebar timeline see them. The store sits behind
//! [`Backend`]: EventKit on macOS (`apple_eventkit`), nothing elsewhere, and
//! in debug builds a JSON fixture named by `KAIRN_AGENDA_FIXTURE`. Which
//! events and reminders belong to a day is decided in `kairn_core::agenda`;
//! this module fetches, caches, and carries out ticks and new reminders.

use std::sync::Arc;

use chrono::{Local, NaiveDate, NaiveDateTime, NaiveTime};
use futures::StreamExt as _;
use gpui::{Context, Entity, Hsla, Task, WeakEntity, Window};
use kairn_core::agenda::{
    CalendarEvent, DayReminder, EventDraft, Reminder, ReminderDraft, day_events, day_reminders,
    event_draft, reminder_draft,
};

use crate::note_editor::NoteEditor;
use crate::workspace::{PaneView, Workspace};

/// The two kinds of item the store holds, each with its own permission.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Events,
    Reminders,
}

impl Kind {
    fn ix(self) -> usize {
        match self {
            Kind::Events => 0,
            Kind::Reminders => 1,
        }
    }
}

/// Where the app stands with the OS over one kind.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(clippy::enum_variant_names)]
pub enum Access {
    /// Not asked yet: turning the switch on asks.
    Off,
    /// Full access granted.
    On,
    /// Refused or restricted (or a store this platform does not have).
    NoAccess,
}

/// A calendar or a reminder list.
#[derive(Clone, Debug, PartialEq)]
pub struct Collection {
    pub id: String,
    pub title: String,
    /// The account it belongs to (iCloud, Google, On My Mac...).
    pub account: String,
    /// `#RRGGBB`.
    pub color: String,
    /// New items can be saved into it (a subscribed or read-only calendar
    /// cannot take a new event).
    pub writable: bool,
}

/// The store. Every call may block (EventKit answers synchronously or after
/// a permission prompt), so the UI only calls it from the background
/// executor.
pub trait Backend: Send + Sync {
    fn access(&self, kind: Kind) -> Access;
    /// Ask the OS for access to `kind` (the only call that may prompt) and
    /// wait for the answer.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn request_access(&self, kind: Kind) -> Access;
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn collections(&self, kind: Kind) -> Vec<Collection>;
    /// The store's own default list for new reminders.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn default_list(&self) -> Option<String>;
    /// The store's own default calendar for new events.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn default_calendar(&self) -> Option<String>;
    /// Event occurrences overlapping `day`, cancelled and declined ones and
    /// those on `hidden` calendars left out.
    fn events(&self, day: NaiveDate, hidden: &[String]) -> Vec<CalendarEvent>;
    /// Every reminder with a due date in the lists not `hidden`.
    fn reminders(&self, hidden: &[String]) -> Vec<Reminder>;
    fn set_completed(&self, id: &str, done: bool) -> Result<(), String>;
    /// Save a new reminder from `draft` into `list` (or the default list
    /// when that is unset or gone), returning its identifier.
    fn create_reminder(&self, draft: &ReminderDraft, list: Option<&str>) -> Result<String, String>;
    /// Save a new event from `draft` into `calendar` (or the default
    /// calendar when that is unset, gone or read-only), returning its
    /// identifier.
    fn create_event(&self, draft: &EventDraft, calendar: Option<&str>) -> Result<String, String>;
    /// The store's change signal, handed out once.
    fn take_changes(&self) -> Option<futures::channel::mpsc::UnboundedReceiver<()>>;
}

/// A store with nothing in it and no way to ask: the platforms without
/// EventKit.
#[cfg_attr(target_os = "macos", allow(dead_code))]
struct NoStore;

impl Backend for NoStore {
    fn access(&self, _: Kind) -> Access {
        Access::NoAccess
    }
    fn request_access(&self, _: Kind) -> Access {
        Access::NoAccess
    }
    fn collections(&self, _: Kind) -> Vec<Collection> {
        Vec::new()
    }
    fn default_list(&self) -> Option<String> {
        None
    }
    fn default_calendar(&self) -> Option<String> {
        None
    }
    fn events(&self, _: NaiveDate, _: &[String]) -> Vec<CalendarEvent> {
        Vec::new()
    }
    fn reminders(&self, _: &[String]) -> Vec<Reminder> {
        Vec::new()
    }
    fn set_completed(&self, _: &str, _: bool) -> Result<(), String> {
        Err("Reminders are not available on this system.".into())
    }
    fn create_reminder(&self, _: &ReminderDraft, _: Option<&str>) -> Result<String, String> {
        Err("Reminders are not available on this system.".into())
    }
    fn create_event(&self, _: &EventDraft, _: Option<&str>) -> Result<String, String> {
        Err("Calendar is not available on this system.".into())
    }
    fn take_changes(&self) -> Option<futures::channel::mpsc::UnboundedReceiver<()>> {
        None
    }
}

fn make_backend() -> Arc<dyn Backend> {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("KAIRN_AGENDA_FIXTURE").filter(|p| !p.is_empty()) {
        match fixture::FixtureStore::load(std::path::Path::new(&path)) {
            Ok(store) => return Arc::new(store),
            Err(e) => eprintln!("kairn: agenda fixture {}: {e}", path.to_string_lossy()),
        }
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(crate::apple_eventkit::EventKitStore::new())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Arc::new(NoStore)
    }
}

/// Whether this build can show the store at all: the settings tab and the
/// Send to Reminders and Send to Calendar actions exist only where it can.
pub const SUPPORTED: bool = cfg!(target_os = "macos");

/// Whether Send to Reminders is offered: the reminders switch is on and
/// access is granted. The note editor reads it when building its menu.
#[derive(Clone, Copy, Default)]
pub(crate) struct RemindersReady(pub bool);

impl gpui::Global for RemindersReady {}

/// Whether Send to Calendar is offered: the calendar switch is on and
/// access is granted.
#[derive(Clone, Copy, Default)]
pub(crate) struct CalendarReady(pub bool);

impl gpui::Global for CalendarReady {}

/// The workspace's view of the store: the selected day's events, every
/// dated reminder, the calendars and lists for settings, and the line of
/// news for the banner.
#[derive(Default)]
pub(crate) struct Agenda {
    backend: Option<Arc<dyn Backend>>,
    access: [Option<Access>; 2],
    pub events: Vec<CalendarEvent>,
    events_day: Option<NaiveDate>,
    pub reminders: Vec<Reminder>,
    /// The calendars and lists, for the settings tab (macOS only).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub calendars: Vec<Collection>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub lists: Vec<Collection>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub store_default_list: Option<String>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub store_default_calendar: Option<String>,
    /// A failed tick or send, or a send that left the line: shown in the
    /// note banner until dismissed or the day changes.
    pub notice: Option<String>,
    /// Bumped on each fetch so a slow answer never overwrites a newer one.
    events_gen: u64,
    reminders_gen: u64,
    /// The send still waiting for the store's answer; no other starts until
    /// it has one.
    sending: Option<u64>,
    last_send_id: u64,
    /// When either send chord was last pressed, sent or refused.
    last_send_press_ms: Option<u64>,
    _changes: Option<Task<()>>,
    _activation: Option<gpui::Subscription>,
}

/// A line on its way to the store, to be taken out of its note once saved.
struct SentLine {
    id: u64,
    to: Kind,
    editor: WeakEntity<NoteEditor>,
    /// The line's block as it was sent, and the byte offset it sat at.
    block: String,
    at: usize,
}

/// How long the send chords must rest before a press counts as a new one.
const SEND_REST_MS: u64 = 700;

/// Whether a press of either send chord may send. A held key repeats, and the
/// caret sits on the next task as soon as one is sent, so a press right after
/// the last one, sent or refused, is not a new request.
fn accept_send(last_press_ms: Option<u64>, now_ms: u64, in_flight: bool) -> bool {
    !in_flight && last_press_ms.is_none_or(|last| now_ms.saturating_sub(last) >= SEND_REST_MS)
}

impl Agenda {
    /// Access for `kind` as last read; `Off` until the first read.
    pub fn access(&self, kind: Kind) -> Access {
        self.access[kind.ix()].unwrap_or(Access::Off)
    }

    /// Record a press of a send chord; `false` when it must not send.
    pub(crate) fn accept_send_press(&mut self, now_ms: u64) -> bool {
        let accepted = accept_send(self.last_send_press_ms, now_ms, self.sending.is_some());
        self.last_send_press_ms = Some(now_ms);
        accepted
    }
}

impl Workspace {
    /// Hook the agenda up to the window: refetch when it comes forward, and
    /// load what the switches ask for.
    pub(crate) fn init_agenda(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !SUPPORTED && !fixture_requested() {
            return;
        }
        self.agenda._activation = Some(cx.observe_window_activation(window, |ws, window, cx| {
            if window.is_window_active() {
                ws.refresh_agenda(cx);
            }
        }));
        self.refresh_agenda(cx);
    }

    fn agenda_wanted(&self) -> bool {
        self.settings.show_calendar_events || self.settings.show_reminders
    }

    /// The store, created on first use (never at launch unless a switch is
    /// already on, and never with a prompt), with its change signal wired
    /// to a refetch.
    fn agenda_backend(&mut self, cx: &mut Context<Self>) -> Arc<dyn Backend> {
        if let Some(backend) = &self.agenda.backend {
            return backend.clone();
        }
        let backend = make_backend();
        if let Some(mut changes) = backend.take_changes() {
            self.agenda._changes = Some(cx.spawn(async move |this, cx| {
                while changes.next().await.is_some() {
                    // A burst of store changes (a sync landing) fetches once.
                    while changes.try_recv().is_ok() {}
                    if this.update(cx, |ws, cx| ws.refresh_agenda(cx)).is_err() {
                        break;
                    }
                }
            }));
        }
        self.agenda.backend = Some(backend.clone());
        backend
    }

    /// Refetch everything the switches show: access, the selected day's
    /// events, and the reminder cache.
    pub(crate) fn refresh_agenda(&mut self, cx: &mut Context<Self>) {
        if !self.agenda_wanted() && self.agenda.backend.is_none() {
            return;
        }
        let backend = self.agenda_backend(cx);
        let show_events = self.settings.show_calendar_events;
        let show_reminders = self.settings.show_reminders;
        let hidden_calendars = self.settings.hidden_calendars.clone();
        let hidden_lists = self.settings.hidden_reminder_lists.clone();
        let day = self.selected_day;
        self.agenda.events_gen += 1;
        self.agenda.reminders_gen += 1;
        let (events_gen, reminders_gen) = (self.agenda.events_gen, self.agenda.reminders_gen);
        let fetch = cx.background_executor().spawn(async move {
            let access = [
                backend.access(Kind::Events),
                backend.access(Kind::Reminders),
            ];
            let events = if show_events && access[0] == Access::On {
                backend.events(day, &hidden_calendars)
            } else {
                Vec::new()
            };
            let reminders = if show_reminders && access[1] == Access::On {
                backend.reminders(&hidden_lists)
            } else {
                Vec::new()
            };
            (access, events, reminders)
        });
        cx.spawn(async move |this, cx| {
            let (access, events, reminders) = fetch.await;
            let _ = this.update(cx, |ws, cx| {
                ws.agenda.access = [Some(access[0]), Some(access[1])];
                if ws.agenda.events_gen == events_gen {
                    ws.agenda.events = events;
                    ws.agenda.events_day = Some(day);
                }
                if ws.agenda.reminders_gen == reminders_gen {
                    ws.agenda.reminders = reminders;
                }
                ws.sync_reminders_ready(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Fetch the selected day's events if the cache holds another day's.
    /// Reminders are cached whole, so a day switch filters them instead.
    pub(crate) fn sync_agenda_day(&mut self, cx: &mut Context<Self>) {
        if self.agenda.events_day == Some(self.selected_day) || !self.settings.show_calendar_events
        {
            return;
        }
        self.agenda.notice = None;
        self.fetch_day_events(cx);
    }

    /// Fetch the selected day's events, keeping the ones shown until the
    /// answer lands.
    fn fetch_day_events(&mut self, cx: &mut Context<Self>) {
        let backend = self.agenda_backend(cx);
        let hidden = self.settings.hidden_calendars.clone();
        let day = self.selected_day;
        self.agenda.events_gen += 1;
        let generation = self.agenda.events_gen;
        let fetch = cx.background_executor().spawn(async move {
            if backend.access(Kind::Events) == Access::On {
                backend.events(day, &hidden)
            } else {
                Vec::new()
            }
        });
        cx.spawn(async move |this, cx| {
            let events = fetch.await;
            let _ = this.update(cx, |ws, cx| {
                if ws.agenda.events_gen == generation {
                    ws.agenda.events = events;
                    ws.agenda.events_day = Some(day);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn sync_reminders_ready(&self, cx: &mut Context<Self>) {
        let ready =
            self.settings.show_reminders && self.agenda.access(Kind::Reminders) == Access::On;
        cx.set_global(RemindersReady(ready));
        let ready =
            self.settings.show_calendar_events && self.agenda.access(Kind::Events) == Access::On;
        cx.set_global(CalendarReady(ready));
    }

    /// What the day view lists under the masthead: the events and reminders
    /// of the selected day, when the view is a day and the switches allow.
    pub(crate) fn agenda_for_day(&self) -> (Vec<CalendarEvent>, Vec<DayReminder>) {
        if !matches!(self.view, PaneView::Day) {
            return (Vec::new(), Vec::new());
        }
        self.agenda_items(self.selected_day)
    }

    /// The selected day's events and reminders regardless of the pane's
    /// view: the timeline always shows the selected day.
    pub(crate) fn agenda_items(&self, day: NaiveDate) -> (Vec<CalendarEvent>, Vec<DayReminder>) {
        let events = if self.settings.show_calendar_events
            && self.agenda.access(Kind::Events) == Access::On
            && self.agenda.events_day == Some(day)
        {
            day_events(day, &self.agenda.events)
        } else {
            Vec::new()
        };
        let reminders =
            if self.settings.show_reminders && self.agenda.access(Kind::Reminders) == Access::On {
                day_reminders(day, Local::now().date_naive(), &self.agenda.reminders)
            } else {
                Vec::new()
            };
        (events, reminders)
    }

    /// Tick or untick a reminder: the row changes at once, the store is
    /// written in the background, and a failure puts the row back and says
    /// why in the note banner.
    pub(crate) fn toggle_reminder(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(reminder) = self.agenda.reminders.iter_mut().find(|r| r.id == id) else {
            return;
        };
        reminder.completed = !reminder.completed;
        let done = reminder.completed;
        self.agenda.notice = None;
        cx.notify();
        let backend = self.agenda_backend(cx);
        let id = id.to_string();
        let save = {
            let id = id.clone();
            cx.background_executor()
                .spawn(async move { backend.set_completed(&id, done) })
        };
        cx.spawn(async move |this, cx| {
            if let Err(e) = save.await {
                let _ = this.update(cx, |ws, cx| {
                    if let Some(r) = ws.agenda.reminders.iter_mut().find(|r| r.id == id) {
                        r.completed = !done;
                    }
                    ws.agenda.notice = Some(format!("Couldn't update the reminder: {e}"));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Send the open task on `line_idx` of the open note to Reminders, then
    /// take its block out of the note as one undoable edit. The note is
    /// touched only once the store has saved the reminder. Ignored while
    /// another send is waiting for its answer.
    pub(crate) fn send_to_reminders(&mut self, line_idx: usize, cx: &mut Context<Self>) {
        let ready = cx.try_global::<RemindersReady>().is_some_and(|r| r.0);
        if !ready || self.agenda.sending.is_some() {
            return;
        }
        let Some(editor) = self.note_editor.clone() else {
            return;
        };
        let note_day = matches!(self.view, PaneView::Day).then_some(self.selected_day);
        let Some(draft) = reminder_draft(editor.read(cx).doc(), line_idx, note_day) else {
            return;
        };
        let send = self.start_send(Kind::Reminders, &editor, &draft.block, draft.block_range.start);
        let backend = self.agenda_backend(cx);
        let list = self.settings.default_reminder_list.clone();
        let save = cx
            .background_executor()
            .spawn(async move { backend.create_reminder(&draft, list.as_deref()) });
        self.await_send(send, save, cx);
    }

    /// Send the timed line on `line_idx` of the open note to Calendar as an
    /// event, then take its block out of the note as one undoable edit. The
    /// note is touched only once the store has saved the event. Ignored while
    /// another send is waiting for its answer.
    pub(crate) fn send_to_calendar(&mut self, line_idx: usize, cx: &mut Context<Self>) {
        let ready = cx.try_global::<CalendarReady>().is_some_and(|r| r.0);
        if !ready || self.agenda.sending.is_some() {
            return;
        }
        let Some(editor) = self.note_editor.clone() else {
            return;
        };
        let note_day = matches!(self.view, PaneView::Day).then_some(self.selected_day);
        let Some(draft) = event_draft(editor.read(cx).doc(), line_idx, note_day) else {
            return;
        };
        let send = self.start_send(Kind::Events, &editor, &draft.block, draft.block_range.start);
        let backend = self.agenda_backend(cx);
        let calendar = self.settings.default_event_calendar.clone();
        let save = cx
            .background_executor()
            .spawn(async move { backend.create_event(&draft, calendar.as_deref()) });
        self.await_send(send, save, cx);
    }

    fn start_send(
        &mut self,
        to: Kind,
        editor: &Entity<NoteEditor>,
        block: &str,
        at: usize,
    ) -> SentLine {
        self.agenda.notice = None;
        self.agenda.last_send_id += 1;
        let id = self.agenda.last_send_id;
        self.agenda.sending = Some(id);
        SentLine { id, to, editor: editor.downgrade(), block: block.to_string(), at }
    }

    fn await_send(
        &mut self,
        send: SentLine,
        save: Task<Result<String, String>>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let saved = save.await;
            let _ = this.update(cx, |ws, cx| ws.finish_send(&send, saved, cx));
        })
        .detach();
    }

    /// The store's answer to `send`. Only the first counts: another would take
    /// out whichever line looks the same by then.
    fn finish_send(
        &mut self,
        send: &SentLine,
        saved: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        if self.agenda.sending != Some(send.id) {
            return;
        }
        self.agenda.sending = None;
        let (name, line) = match send.to {
            Kind::Reminders => ("Reminders", "task line"),
            Kind::Events => ("Calendar", "line"),
        };
        match saved {
            Err(e) => self.agenda.notice = Some(format!("Couldn't send to {name}: {e}")),
            Ok(_) => {
                if send.to == Kind::Events {
                    self.fetch_day_events(cx);
                }
                if !self.remove_sent(&send.editor, &send.block, send.at, cx) {
                    self.agenda.notice = Some(format!(
                        "Sent to {name}; the {line} had changed, so it was left in the note."
                    ));
                }
            }
        }
        cx.notify();
    }

    /// Take a sent block out of `editor` when it is still the open note's
    /// editor; `false` when the note was left alone.
    fn remove_sent(
        &mut self,
        editor: &WeakEntity<NoteEditor>,
        block: &str,
        at: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        let current = self.note_editor.as_ref().map(|e| e.entity_id());
        editor
            .upgrade()
            .filter(|e| Some(e.entity_id()) == current)
            .is_some_and(|e| e.update(cx, |ed, cx| ed.remove_sent_block(block, at, cx)))
    }

    /// Turn a switch on or off. On asks the OS first when it has not been
    /// asked, and stores the switch only once access is granted.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn set_agenda_switch(&mut self, kind: Kind, on: bool, cx: &mut Context<Self>) {
        if !on {
            match kind {
                Kind::Events => {
                    self.settings.show_calendar_events = false;
                    self.agenda.events.clear();
                    self.agenda.events_day = None;
                }
                Kind::Reminders => {
                    self.settings.show_reminders = false;
                    self.agenda.reminders.clear();
                }
            }
            self.save_agenda_settings(cx);
            return;
        }
        let backend = self.agenda_backend(cx);
        let ask = cx.background_executor().spawn(async move {
            match backend.access(kind) {
                Access::Off => backend.request_access(kind),
                other => other,
            }
        });
        cx.spawn(async move |this, cx| {
            let access = ask.await;
            let _ = this.update(cx, |ws, cx| {
                ws.agenda.access[kind.ix()] = Some(access);
                if access == Access::On {
                    match kind {
                        Kind::Events => ws.settings.show_calendar_events = true,
                        Kind::Reminders => ws.settings.show_reminders = true,
                    }
                    ws.save_agenda_settings(cx);
                    ws.load_agenda_collections(cx);
                } else {
                    ws.sync_reminders_ready(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Show or hide one calendar or reminder list.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn set_collection_hidden(
        &mut self,
        kind: Kind,
        id: &str,
        hidden: bool,
        cx: &mut Context<Self>,
    ) {
        let list = match kind {
            Kind::Events => &mut self.settings.hidden_calendars,
            Kind::Reminders => &mut self.settings.hidden_reminder_lists,
        };
        list.retain(|x| x != id);
        if hidden {
            list.push(id.to_string());
        }
        self.save_agenda_settings(cx);
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn set_default_reminder_list(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        self.settings.default_reminder_list = id;
        if let Err(e) = self.settings.save() {
            eprintln!("kairn: failed to save settings: {e}");
        }
        cx.notify();
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn set_default_event_calendar(
        &mut self,
        id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.settings.default_event_calendar = id;
        if let Err(e) = self.settings.save() {
            eprintln!("kairn: failed to save settings: {e}");
        }
        cx.notify();
    }

    fn save_agenda_settings(&mut self, cx: &mut Context<Self>) {
        if let Err(e) = self.settings.save() {
            eprintln!("kairn: failed to save settings: {e}");
        }
        self.sync_reminders_ready(cx);
        self.refresh_agenda(cx);
        cx.notify();
    }

    /// Read the calendars and lists (and access) for the settings tab.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn load_agenda_collections(&mut self, cx: &mut Context<Self>) {
        let backend = self.agenda_backend(cx);
        let fetch = cx.background_executor().spawn(async move {
            let access = [
                backend.access(Kind::Events),
                backend.access(Kind::Reminders),
            ];
            let (calendars, default_calendar) = if access[0] == Access::On {
                (
                    sorted(backend.collections(Kind::Events)),
                    backend.default_calendar(),
                )
            } else {
                (Vec::new(), None)
            };
            let (lists, default) = if access[1] == Access::On {
                (
                    sorted(backend.collections(Kind::Reminders)),
                    backend.default_list(),
                )
            } else {
                (Vec::new(), None)
            };
            (access, calendars, default_calendar, lists, default)
        });
        cx.spawn(async move |this, cx| {
            let (access, calendars, default_calendar, lists, default) = fetch.await;
            let _ = this.update(cx, |ws, cx| {
                ws.agenda.access = [Some(access[0]), Some(access[1])];
                ws.agenda.calendars = calendars;
                ws.agenda.store_default_calendar = default_calendar;
                ws.agenda.lists = lists;
                ws.agenda.store_default_list = default;
                ws.sync_reminders_ready(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Open the sidebar's day timeline (an event row's click), leaving it
    /// open when it already is.
    pub(crate) fn open_agenda_timeline(&mut self, cx: &mut Context<Self>) {
        if !self.settings.show_daily {
            return;
        }
        self.sidebar_open = true;
        if !self.timeline_open {
            self.toggle_timeline(cx);
        }
    }
}

fn fixture_requested() -> bool {
    cfg!(debug_assertions)
        && std::env::var_os("KAIRN_AGENDA_FIXTURE").is_some_and(|p| !p.is_empty())
}

/// Calendars or lists in settings order: by account, then by name, both
/// compared naturally ("Work 2" before "Work 10"), case ignored.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn sorted(mut items: Vec<Collection>) -> Vec<Collection> {
    items.sort_by(|a, b| {
        natural_cmp(&a.account, &b.account).then_with(|| natural_cmp(&a.title, &b.title))
    });
    items
}

/// Compare two labels with runs of digits taken as numbers and letters
/// compared without case.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |it: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut digits = String::new();
                    while let Some(c) = it.peek().copied().filter(char::is_ascii_digit) {
                        digits.push(c);
                        it.next();
                    }
                    digits
                };
                let (da, db) = (take(&mut a), take(&mut b));
                let (ta, tb) = (da.trim_start_matches('0'), db.trim_start_matches('0'));
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(x), Some(y)) => {
                let ord = x.to_lowercase().cmp(y.to_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                a.next();
                b.next();
            }
        }
    }
}

/// Where a new item goes: `wanted` when it is still among the `writable`
/// collections' ids, else `None`, which means the store's default.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn chosen_collection<'a>(
    wanted: Option<&'a str>,
    writable: &[String],
) -> Option<&'a str> {
    wanted.filter(|id| writable.iter().any(|w| w == id))
}

/// A `#RRGGBB` colour, or `None` when it does not parse.
pub(crate) fn hex_color(hex: &str) -> Option<Hsla> {
    let digits = hex.strip_prefix('#')?;
    if digits.len() != 6 {
        return None;
    }
    let value = u32::from_str_radix(digits, 16).ok()?;
    Some(gpui::rgb(value).into())
}

/// The colour components a platform reports (0 to 1, sRGB) as `#RRGGBB`.
pub(crate) fn hex_from_rgb(r: f64, g: f64, b: f64) -> String {
    let byte = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02X}{:02X}{:02X}", byte(r), byte(g), byte(b))
}

/// The value a store uses for a date component it leaves unset
/// (`NSDateComponentUndefined`).
pub(crate) const COMPONENT_UNDEFINED: isize = isize::MAX;

/// A reminder's due date from its date components: year, month and day must
/// all be set; the time counts only when both hour and minute are.
pub(crate) fn due_from_components(
    year: isize,
    month: isize,
    day: isize,
    hour: isize,
    minute: isize,
) -> Option<(NaiveDate, Option<NaiveTime>)> {
    let set = |v: isize| v != COMPONENT_UNDEFINED;
    if !(set(year) && set(month) && set(day)) {
        return None;
    }
    let date = NaiveDate::from_ymd_opt(
        i32::try_from(year).ok()?,
        u32::try_from(month).ok()?,
        u32::try_from(day).ok()?,
    )?;
    let time = (set(hour) && set(minute))
        .then(|| NaiveTime::from_hms_opt(u32::try_from(hour).ok()?, u32::try_from(minute).ok()?, 0))
        .flatten();
    Some((date, time))
}

/// An event's end as the shared rules read it: an all-day event that the
/// store ends at its last day's 23:59:59 ends at the next midnight instead.
pub(crate) fn normalized_end(
    start: NaiveDateTime,
    end: NaiveDateTime,
    all_day: bool,
) -> NaiveDateTime {
    if !all_day || end.time() == NaiveTime::MIN {
        return end;
    }
    end.date()
        .succ_opt()
        .map(|d| d.and_time(NaiveTime::MIN))
        .filter(|next| *next > start)
        .unwrap_or(end)
}

#[cfg(debug_assertions)]
mod fixture {
    //! A store read from a JSON file, for running the app with known events
    //! and reminders and no OS prompts. Ticks, new reminders and new events
    //! change the in-memory copy only. Debug builds only.

    use std::collections::HashMap;
    use std::path::Path;

    use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
    use parking_lot::Mutex;
    use serde_json::Value;

    use super::{Access, Backend, Collection, Kind, chosen_collection};
    use kairn_core::agenda::{CalendarEvent, EventDraft, Reminder, ReminderDraft};

    /// Each collection's colour, by id.
    fn colors_by_id(items: &[Collection]) -> HashMap<String, String> {
        items
            .iter()
            .map(|c| (c.id.clone(), c.color.clone()))
            .collect()
    }

    pub(super) struct FixtureStore {
        calendars: Vec<Collection>,
        lists: Vec<Collection>,
        events: Mutex<Vec<CalendarEvent>>,
        reminders: Mutex<Vec<Reminder>>,
        next_id: Mutex<u64>,
        changes_tx: futures::channel::mpsc::UnboundedSender<()>,
        changes_rx: Mutex<Option<futures::channel::mpsc::UnboundedReceiver<()>>>,
    }

    fn collections(v: &Value, key: &str) -> Vec<Collection> {
        v[key]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| Collection {
                id: c["id"].as_str().unwrap_or_default().to_string(),
                title: c["title"].as_str().unwrap_or_default().to_string(),
                account: c["account"].as_str().unwrap_or("On My Mac").to_string(),
                color: c["color"].as_str().unwrap_or("#8F8F8F").to_string(),
                writable: c["writable"].as_bool().unwrap_or(true),
            })
            .collect()
    }

    fn datetime(v: &Value) -> Option<NaiveDateTime> {
        NaiveDateTime::parse_from_str(v.as_str()?, "%Y-%m-%dT%H:%M").ok()
    }

    impl FixtureStore {
        pub(super) fn load(path: &Path) -> anyhow::Result<Self> {
            let v: Value = serde_json::from_str(&std::fs::read_to_string(path)?)?;
            let calendars = collections(&v, "calendars");
            let lists = collections(&v, "lists");
            let cal_colors = colors_by_id(&calendars);
            let list_colors = colors_by_id(&lists);
            let events = v["events"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .filter_map(|(i, e)| {
                    let calendar_id = e["calendar"].as_str().unwrap_or_default().to_string();
                    let start = datetime(&e["start"])?;
                    Some(CalendarEvent {
                        id: format!("event-{i}"),
                        title: e["title"].as_str().unwrap_or("Untitled").to_string(),
                        start,
                        end: datetime(&e["end"]).unwrap_or(start),
                        all_day: e["all_day"].as_bool().unwrap_or(false),
                        color: cal_colors.get(&calendar_id).cloned().unwrap_or_default(),
                        calendar_id,
                    })
                })
                .collect();
            let reminders = v["reminders"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .filter_map(|(i, r)| {
                    let list_id = r["list"].as_str().unwrap_or_default().to_string();
                    Some(Reminder {
                        id: format!("reminder-{i}"),
                        title: r["title"].as_str().unwrap_or("Untitled").to_string(),
                        due_date: NaiveDate::parse_from_str(r["due"].as_str()?, "%Y-%m-%d").ok()?,
                        due_time: r["time"]
                            .as_str()
                            .and_then(|t| NaiveTime::parse_from_str(t, "%H:%M").ok()),
                        completed: r["done"].as_bool().unwrap_or(false),
                        color: list_colors.get(&list_id).cloned().unwrap_or_default(),
                        list_id,
                    })
                })
                .collect();
            let (changes_tx, changes_rx) = futures::channel::mpsc::unbounded();
            Ok(Self {
                calendars,
                lists,
                events: Mutex::new(events),
                reminders: Mutex::new(reminders),
                next_id: Mutex::new(0),
                changes_tx,
                changes_rx: Mutex::new(Some(changes_rx)),
            })
        }
    }

    impl Backend for FixtureStore {
        fn access(&self, _: Kind) -> Access {
            Access::On
        }
        fn request_access(&self, _: Kind) -> Access {
            Access::On
        }
        fn collections(&self, kind: Kind) -> Vec<Collection> {
            match kind {
                Kind::Events => self.calendars.clone(),
                Kind::Reminders => self.lists.clone(),
            }
        }
        fn default_list(&self) -> Option<String> {
            self.lists.first().map(|l| l.id.clone())
        }
        fn default_calendar(&self) -> Option<String> {
            self.calendars
                .iter()
                .find(|c| c.writable)
                .map(|c| c.id.clone())
        }
        fn events(&self, day: NaiveDate, hidden: &[String]) -> Vec<CalendarEvent> {
            self.events
                .lock()
                .iter()
                .filter(|e| !hidden.contains(&e.calendar_id) && e.overlaps(day))
                .cloned()
                .collect()
        }
        fn reminders(&self, hidden: &[String]) -> Vec<Reminder> {
            self.reminders
                .lock()
                .iter()
                .filter(|r| !hidden.contains(&r.list_id))
                .cloned()
                .collect()
        }
        fn set_completed(&self, id: &str, done: bool) -> Result<(), String> {
            let mut reminders = self.reminders.lock();
            let r = reminders
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or_else(|| "That reminder no longer exists.".to_string())?;
            r.completed = done;
            drop(reminders);
            let _ = self.changes_tx.unbounded_send(());
            Ok(())
        }
        fn create_reminder(
            &self,
            draft: &ReminderDraft,
            list: Option<&str>,
        ) -> Result<String, String> {
            if draft.title.contains("[fail]") {
                return Err("The fixture refused this reminder.".into());
            }
            let list = list
                .filter(|l| self.lists.iter().any(|x| x.id == *l))
                .map(str::to_string)
                .or_else(|| self.default_list())
                .ok_or_else(|| "There is no Reminders list to save into.".to_string())?;
            let color = colors_by_id(&self.lists)
                .get(&list)
                .cloned()
                .unwrap_or_default();
            let id = {
                let mut n = self.next_id.lock();
                *n += 1;
                format!("created-{n}")
            };
            if let Some(due_date) = draft.due_date {
                self.reminders.lock().push(Reminder {
                    id: id.clone(),
                    title: draft.title.clone(),
                    due_date,
                    due_time: draft.due_time,
                    completed: false,
                    color,
                    list_id: list,
                });
            }
            eprintln!(
                "kairn: fixture reminder {id}: {:?} due {:?} {:?} notes {:?}",
                draft.title, draft.due_date, draft.due_time, draft.notes
            );
            let _ = self.changes_tx.unbounded_send(());
            Ok(id)
        }
        fn create_event(
            &self,
            draft: &EventDraft,
            calendar: Option<&str>,
        ) -> Result<String, String> {
            if draft.title.contains("[fail]") {
                return Err("The fixture refused this event.".into());
            }
            let writable: Vec<String> = self
                .calendars
                .iter()
                .filter(|c| c.writable)
                .map(|c| c.id.clone())
                .collect();
            let calendar_id = chosen_collection(calendar, &writable)
                .map(str::to_string)
                .or_else(|| self.default_calendar())
                .ok_or_else(|| "There is no calendar to save into.".to_string())?;
            let color = colors_by_id(&self.calendars)
                .get(&calendar_id)
                .cloned()
                .unwrap_or_default();
            let id = {
                let mut n = self.next_id.lock();
                *n += 1;
                format!("created-event-{n}")
            };
            self.events.lock().push(CalendarEvent {
                id: id.clone(),
                title: draft.title.clone(),
                start: draft.start,
                end: draft.end,
                all_day: false,
                color,
                calendar_id,
            });
            eprintln!(
                "kairn: fixture event {id}: {:?} {} to {} notes {:?}",
                draft.title, draft.start, draft.end, draft.notes
            );
            let _ = self.changes_tx.unbounded_send(());
            Ok(id)
        }
        fn take_changes(&self) -> Option<futures::channel::mpsc::UnboundedReceiver<()>> {
            self.changes_rx.lock().take()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{open_workspace, settings};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A store that grants everything, keeps nothing, and counts what it is
    /// asked to create.
    #[derive(Default)]
    struct CountingStore {
        created: AtomicUsize,
    }

    impl Backend for CountingStore {
        fn access(&self, _: Kind) -> Access {
            Access::On
        }
        fn request_access(&self, _: Kind) -> Access {
            Access::On
        }
        fn collections(&self, _: Kind) -> Vec<Collection> {
            Vec::new()
        }
        fn default_list(&self) -> Option<String> {
            None
        }
        fn default_calendar(&self) -> Option<String> {
            None
        }
        fn events(&self, _: NaiveDate, _: &[String]) -> Vec<CalendarEvent> {
            Vec::new()
        }
        fn reminders(&self, _: &[String]) -> Vec<Reminder> {
            Vec::new()
        }
        fn set_completed(&self, _: &str, _: bool) -> Result<(), String> {
            Ok(())
        }
        fn create_reminder(&self, _: &ReminderDraft, _: Option<&str>) -> Result<String, String> {
            let n = self.created.fetch_add(1, Ordering::SeqCst);
            Ok(format!("reminder-{n}"))
        }
        fn create_event(&self, _: &EventDraft, _: Option<&str>) -> Result<String, String> {
            let n = self.created.fetch_add(1, Ordering::SeqCst);
            Ok(format!("event-{n}"))
        }
        fn take_changes(&self) -> Option<futures::channel::mpsc::UnboundedReceiver<()>> {
            None
        }
    }

    /// Today's note holding `text`, with a counting store behind it.
    fn open_sending<'a>(
        text: &str,
        cx: &'a mut gpui::TestAppContext,
    ) -> (
        tempfile::TempDir,
        Arc<CountingStore>,
        gpui::Entity<Workspace>,
        &'a mut gpui::VisualTestContext,
    ) {
        let notes = tempfile::tempdir().unwrap();
        kairn_core::ensure_layout(notes.path());
        let today = Local::now().date_naive();
        std::fs::write(kairn_core::daily_path(notes.path(), today), text).unwrap();
        let (ws, cx) = open_workspace(settings(&notes), cx);
        let store = Arc::new(CountingStore::default());
        ws.update(cx, |ws, cx| {
            // In place before the switches go on, which would open the real one.
            ws.agenda.backend = Some(store.clone());
            ws.settings.show_reminders = true;
            ws.settings.show_calendar_events = true;
            ws.refresh_agenda(cx);
        });
        cx.run_until_parked();
        (notes, store, ws, cx)
    }

    fn note(ws: &gpui::Entity<Workspace>, cx: &mut gpui::VisualTestContext) -> String {
        ws.read_with(cx, |ws, cx| ws.note_editor.as_ref().unwrap().read(cx).doc().to_string())
    }

    #[gpui::test]
    fn two_presses_create_one_reminder(cx: &mut gpui::TestAppContext) {
        let (_notes, store, ws, cx) = open_sending("* call Sam\n* other\n* call Sam\n", cx);
        ws.update(cx, |ws, cx| {
            ws.send_to_reminders(0, cx);
            ws.send_to_reminders(0, cx);
        });
        cx.run_until_parked();
        assert_eq!(store.created.load(Ordering::SeqCst), 1);
        assert_eq!(note(&ws, cx), "* other\n* call Sam\n");
        // Answered, the next one goes.
        ws.update(cx, |ws, cx| ws.send_to_reminders(1, cx));
        cx.run_until_parked();
        assert_eq!(store.created.load(Ordering::SeqCst), 2);
        assert_eq!(note(&ws, cx), "* other\n");
    }

    #[gpui::test]
    fn a_calendar_send_waits_for_a_reminder_send(cx: &mut gpui::TestAppContext) {
        let (_notes, store, ws, cx) = open_sending("* 14:00 call Sam\n* other\n", cx);
        ws.update(cx, |ws, cx| {
            ws.send_to_reminders(0, cx);
            ws.send_to_calendar(0, cx);
        });
        cx.run_until_parked();
        assert_eq!(store.created.load(Ordering::SeqCst), 1);
        assert_eq!(note(&ws, cx), "* other\n");
    }

    #[gpui::test]
    fn double_send_with_a_twin_line(cx: &mut gpui::TestAppContext) {
        let (_notes, _store, ws, cx) = open_sending("* call Sam\n* other\n* call Sam\n", cx);
        ws.update(cx, |ws, cx| {
            let editor = ws.note_editor.clone().unwrap();
            let sent = ws.start_send(Kind::Reminders, &editor, "* call Sam", 0);
            ws.finish_send(&sent, Ok("reminder".into()), cx);
            assert_eq!(editor.read(cx).doc(), "* other\n* call Sam\n");
            ws.finish_send(&sent, Ok("reminder".into()), cx);
            assert_eq!(editor.read(cx).doc(), "* other\n* call Sam\n");
        });
    }

    #[test]
    fn accept_send_takes_one_press_of_a_held_key() {
        // The first press, at 0, is answered at 200.
        let (mut last, mut accepted) = (None, Vec::new());
        for now in [0, 500, 590, 680, 2_000] {
            let in_flight = !accepted.is_empty() && now < 200;
            if accept_send(last, now, in_flight) {
                accepted.push(now);
            }
            last = Some(now);
        }
        assert_eq!(accepted, [0, 2_000]);
        assert!(!accept_send(None, 0, true), "one is still on its way");
        assert!(accept_send(Some(0), 700, false));
        assert!(!accept_send(Some(5_000), 1_000, false), "the clock was put back");
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn a_held_chord_sends_one_task(cx: &mut gpui::TestAppContext) {
        use gpui::Focusable as _;
        let (_notes, store, ws, cx) = open_sending("* buy milk\n* ring Sam\n* post parcel\n", cx);
        ws.update_in(cx, |ws, window, cx| {
            window.focus(&ws.note_editor.as_ref().unwrap().read(cx).focus_handle(cx));
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-shift-r");
        assert_eq!(note(&ws, cx), "* ring Sam\n* post parcel\n");
        for repeat in ["cmd-shift-r", "cmd-shift-r", "cmd-shift-e"] {
            // However slow this machine is, the repeat follows the press at once.
            ws.update(cx, |ws, _| {
                let last = ws.agenda.last_send_press_ms.as_mut().expect("the press was recorded");
                *last += 60_000;
            });
            cx.simulate_keystrokes(repeat);
        }
        assert_eq!(store.created.load(Ordering::SeqCst), 1);
        assert_eq!(note(&ws, cx), "* ring Sam\n* post parcel\n");
    }

    #[test]
    fn date_components_map_to_a_due_date_and_optional_time() {
        let u = COMPONENT_UNDEFINED;
        let d = NaiveDate::from_ymd_opt(2026, 12, 13).unwrap();
        assert_eq!(due_from_components(2026, 12, 13, u, u), Some((d, None)));
        assert_eq!(
            due_from_components(2026, 12, 13, 14, 30),
            Some((d, Some(NaiveTime::from_hms_opt(14, 30, 0).unwrap())))
        );
        // An hour without a minute (or the reverse) is not a time.
        assert_eq!(due_from_components(2026, 12, 13, 9, u), Some((d, None)));
        assert_eq!(due_from_components(2026, 12, 13, u, 15), Some((d, None)));
        // No day, no due date.
        assert_eq!(due_from_components(2026, 12, u, u, u), None);
        assert_eq!(due_from_components(u, u, u, u, u), None);
        // Nonsense components are dropped, not a panic.
        assert_eq!(due_from_components(2026, 13, 40, u, u), None);
        assert_eq!(due_from_components(2026, 12, 13, 25, 0), Some((d, None)));
    }

    #[test]
    fn colours_round_trip_through_hex() {
        assert_eq!(hex_from_rgb(1.0, 0.584, 0.0), "#FF9500");
        assert_eq!(hex_from_rgb(-0.2, 0.5, 1.4), "#0080FF");
        assert!(hex_color("#FF9500").is_some());
        assert!(hex_color("FF9500").is_none());
        assert!(hex_color("#FF95").is_none());
        assert!(hex_color("#GG9500").is_none());
    }

    #[test]
    fn all_day_end_moves_to_the_next_midnight() {
        let d = |day| NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
        let start = d(13).and_time(NaiveTime::MIN);
        let late = d(14).and_hms_opt(23, 59, 59).unwrap();
        assert_eq!(
            normalized_end(start, late, true),
            d(15).and_time(NaiveTime::MIN)
        );
        // Already at midnight, or a timed event: unchanged.
        let midnight = d(14).and_time(NaiveTime::MIN);
        assert_eq!(normalized_end(start, midnight, true), midnight);
        assert_eq!(normalized_end(start, late, false), late);
    }

    #[test]
    fn a_new_item_goes_to_the_chosen_collection_only_while_it_is_writable() {
        let writable = vec!["home".to_string(), "work".to_string()];
        assert_eq!(chosen_collection(Some("work"), &writable), Some("work"));
        // Gone, read-only (not among the writable) or unset: the default.
        assert_eq!(chosen_collection(Some("holidays"), &writable), None);
        assert_eq!(chosen_collection(None, &writable), None);
        assert_eq!(chosen_collection(Some("work"), &[]), None);
    }

    #[test]
    fn labels_sort_naturally() {
        let mut v = vec!["Work 10", "work 2", "Home", "Work 1", "Birthdays"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["Birthdays", "Home", "Work 1", "work 2", "Work 10"]);
    }
}
