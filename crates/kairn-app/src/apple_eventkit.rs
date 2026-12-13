//! Apple's calendar and reminders store (EventKit), the macOS
//! [`Backend`](crate::agenda_source::Backend). The only file that touches
//! Objective-C. One `EKEventStore` lives for the app's life on its own
//! thread: the store's objects are not thread-safe, so every call is a job
//! sent to that thread, and callers (on the background executor) wait for
//! the answer. The store is created by the first job, never at launch.

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use chrono::{Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone as _, Timelike as _};
use kairn_core::agenda::{CalendarEvent, EventDraft, Reminder, ReminderDraft};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, Bool, NSObjectProtocol, ProtocolObject};
use objc2_core_graphics::{CGColor, CGColorRenderingIntent, CGColorSpace, kCGColorSpaceSRGB};
use objc2_event_kit::{
    EKAlarm, EKAuthorizationStatus, EKCalendar, EKEntityType, EKEvent, EKEventStatus, EKEventStore,
    EKEventStoreChangedNotification, EKParticipantStatus, EKReminder, EKSpan,
};
use objc2_foundation::{
    NSArray, NSCalendar, NSCalendarIdentifierGregorian, NSDate, NSDateComponents, NSError,
    NSNotification, NSNotificationCenter, NSString, NSTimeZone,
};
use parking_lot::Mutex;

use crate::agenda_source::{
    Access, Backend, Collection, Kind, chosen_collection, due_from_components, hex_from_rgb,
    normalized_end,
};

/// Longest wait for the store's asynchronous reminder fetch.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

type Job = Box<dyn FnOnce(&Store) + Send>;

pub(crate) struct EventKitStore {
    jobs: Mutex<mpsc::Sender<Job>>,
    changes: Mutex<Option<futures::channel::mpsc::UnboundedReceiver<()>>>,
}

/// The store and its change observer, owned by the EventKit thread.
struct Store {
    ek: Retained<EKEventStore>,
    _observer: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

impl EventKitStore {
    pub(crate) fn new() -> Self {
        let (jobs, rx) = mpsc::channel::<Job>();
        let (changes_tx, changes_rx) = futures::channel::mpsc::unbounded();
        let spawned = std::thread::Builder::new()
            .name("kairn-eventkit".into())
            .spawn(move || {
                let store = autoreleasepool(|_| Store::new(changes_tx));
                while let Ok(job) = rx.recv() {
                    autoreleasepool(|_| job(&store));
                }
            });
        if let Err(e) = spawned {
            eprintln!("kairn: could not start the calendar thread: {e}");
        }
        Self {
            jobs: Mutex::new(jobs),
            changes: Mutex::new(Some(changes_rx)),
        }
    }

    /// Run `f` on the EventKit thread and wait for its answer; `None` when
    /// the thread is gone.
    fn run<R: Send + 'static>(&self, f: impl FnOnce(&Store) -> R + Send + 'static) -> Option<R> {
        let (tx, rx) = mpsc::channel();
        let job: Job = Box::new(move |store| {
            let _ = tx.send(f(store));
        });
        self.jobs.lock().send(job).ok()?;
        rx.recv().ok()
    }
}

impl Store {
    fn new(changes: futures::channel::mpsc::UnboundedSender<()>) -> Self {
        // SAFETY: plain EventKit calls on the thread that owns the store; the
        // observer block only forwards a unit value, from any thread.
        unsafe {
            let ek = EKEventStore::new();
            let block = RcBlock::new(move |_: NonNull<NSNotification>| {
                let _ = changes.unbounded_send(());
            });
            let observer = NSNotificationCenter::defaultCenter()
                .addObserverForName_object_queue_usingBlock(
                    Some(EKEventStoreChangedNotification),
                    Some(&*ek as &AnyObject),
                    None,
                    &block,
                );
            Self {
                ek,
                _observer: observer,
            }
        }
    }
}

fn entity(kind: Kind) -> EKEntityType {
    match kind {
        Kind::Events => EKEntityType::Event,
        Kind::Reminders => EKEntityType::Reminder,
    }
}

fn access_of(status: EKAuthorizationStatus) -> Access {
    if status == EKAuthorizationStatus::FullAccess {
        Access::On
    } else if status == EKAuthorizationStatus::NotDetermined {
        Access::Off
    } else {
        Access::NoAccess
    }
}

fn error_text(e: &NSError) -> String {
    e.localizedDescription().to_string()
}

/// An absolute time as local wall-clock time in the system time zone.
fn local_from(date: &NSDate) -> NaiveDateTime {
    let secs = date.timeIntervalSince1970();
    let whole = secs.floor();
    let nanos = ((secs - whole) * 1e9) as u32;
    chrono::DateTime::from_timestamp(whole as i64, nanos)
        .map(|utc| utc.with_timezone(&Local).naive_local())
        .unwrap_or_default()
}

/// Local wall-clock time in the system time zone as an absolute time. A
/// time skipped by a clock change resolves to the moment after the gap.
fn date_from(local: NaiveDateTime) -> Retained<NSDate> {
    let stamp = Local
        .from_local_datetime(&local)
        .earliest()
        .or_else(|| {
            Local
                .from_local_datetime(&(local + chrono::Duration::hours(1)))
                .earliest()
        })
        .map(|dt| dt.timestamp() as f64)
        .unwrap_or_default();
    NSDate::dateWithTimeIntervalSince1970(stamp)
}

/// A calendar's colour as `#RRGGBB` in sRGB.
fn calendar_hex(calendar: &EKCalendar) -> String {
    // SAFETY: CoreGraphics colour conversion on a colour the calendar owns;
    // the component pointer is read within the converted colour's lifetime
    // and only up to its reported component count.
    unsafe {
        let Some(color) = calendar.CGColor() else {
            return "#8F8F8F".into();
        };
        let Some(srgb) = CGColorSpace::with_name(Some(kCGColorSpaceSRGB)) else {
            return "#8F8F8F".into();
        };
        let Some(converted) = CGColor::new_copy_by_matching_to_color_space(
            Some(&srgb),
            CGColorRenderingIntent::RenderingIntentDefault,
            Some(&color),
            None,
        ) else {
            return "#8F8F8F".into();
        };
        let n = CGColor::number_of_components(Some(&converted));
        let c = CGColor::components(Some(&converted));
        if n < 3 || c.is_null() {
            return "#8F8F8F".into();
        }
        hex_from_rgb(*c, *c.add(1), *c.add(2))
    }
}

impl Store {
    fn calendars(&self, kind: Kind) -> Vec<Retained<EKCalendar>> {
        // SAFETY: EventKit read on the owning thread.
        unsafe { self.ek.calendarsForEntityType(entity(kind)).to_vec() }
    }

    fn enabled(&self, kind: Kind, hidden: &[String]) -> Vec<Retained<EKCalendar>> {
        self.calendars(kind)
            .into_iter()
            // SAFETY: EventKit read on the owning thread.
            .filter(|c| !hidden.contains(&unsafe { c.calendarIdentifier() }.to_string()))
            .collect()
    }

    fn request(&self, kind: Kind) -> Access {
        let (tx, rx) = mpsc::channel();
        let block = RcBlock::new(move |granted: Bool, _: *mut NSError| {
            let _ = tx.send(granted.as_bool());
        });
        // SAFETY: the completion block outlives the call (EventKit copies
        // it); the handler runs once on a background queue.
        unsafe {
            let handler = &*block as *const _ as *mut _;
            match kind {
                Kind::Events => self.ek.requestFullAccessToEventsWithCompletion(handler),
                Kind::Reminders => self.ek.requestFullAccessToRemindersWithCompletion(handler),
            }
        }
        // No timeout: the answer waits on the person reading the prompt.
        let granted = rx.recv().unwrap_or(false);
        if granted {
            // A store made before the grant can hold an empty view of the
            // calendars; reset reloads it.
            // SAFETY: EventKit call on the owning thread.
            unsafe { self.ek.reset() };
        }
        // SAFETY: class method, any thread.
        access_of(unsafe { EKEventStore::authorizationStatusForEntityType(entity(kind)) })
    }

    fn collections(&self, kind: Kind) -> Vec<Collection> {
        self.calendars(kind)
            .iter()
            .map(|c| {
                // SAFETY: EventKit reads on the owning thread.
                unsafe {
                    Collection {
                        id: c.calendarIdentifier().to_string(),
                        title: c.title().to_string(),
                        account: c
                            .source()
                            .map(|s| s.title().to_string())
                            .unwrap_or_else(|| "Other".into()),
                        color: calendar_hex(c),
                        writable: c.allowsContentModifications(),
                    }
                }
            })
            .collect()
    }

    fn events(&self, day: NaiveDate, hidden: &[String]) -> Vec<CalendarEvent> {
        let calendars = self.enabled(Kind::Events, hidden);
        if calendars.is_empty() {
            return Vec::new();
        }
        let Some(next) = day.succ_opt() else {
            return Vec::new();
        };
        let mut colors: HashMap<String, String> = HashMap::new();
        // SAFETY: EventKit reads on the owning thread.
        unsafe {
            let predicate = self.ek.predicateForEventsWithStartDate_endDate_calendars(
                &date_from(day.and_time(NaiveTime::MIN)),
                &date_from(next.and_time(NaiveTime::MIN)),
                Some(&NSArray::from_retained_slice(&calendars)),
            );
            self.ek
                .eventsMatchingPredicate(&predicate)
                .iter()
                .filter_map(|e| event_from(&e, &mut colors))
                .collect()
        }
    }

    fn reminders(&self, hidden: &[String]) -> Vec<Reminder> {
        let lists = self.enabled(Kind::Reminders, hidden);
        if lists.is_empty() {
            return Vec::new();
        }
        let colors: HashMap<String, String> = lists
            .iter()
            // SAFETY: EventKit reads on the owning thread.
            .map(|l| {
                (
                    unsafe { l.calendarIdentifier() }.to_string(),
                    calendar_hex(l),
                )
            })
            .collect();
        let (tx, rx) = mpsc::channel();
        let block = RcBlock::new(move |found: *mut NSArray<EKReminder>| {
            // SAFETY: EventKit hands the completion an array it owns for the
            // call, or null; items are read within the call.
            let items = unsafe { found.as_ref() }
                .map(|arr| {
                    arr.iter()
                        .filter_map(|r| unsafe { reminder_from(&r, &colors) })
                        .collect()
                })
                .unwrap_or_default();
            let _ = tx.send(items);
        });
        // SAFETY: EventKit call on the owning thread; the block is copied.
        unsafe {
            let predicate = self
                .ek
                .predicateForRemindersInCalendars(Some(&NSArray::from_retained_slice(&lists)));
            let _ = self
                .ek
                .fetchRemindersMatchingPredicate_completion(&predicate, &block);
        }
        rx.recv_timeout(FETCH_TIMEOUT).unwrap_or_default()
    }

    fn reminder(&self, id: &str) -> Option<Retained<EKReminder>> {
        // SAFETY: EventKit read on the owning thread.
        unsafe { self.ek.calendarItemWithIdentifier(&NSString::from_str(id)) }?
            .downcast::<EKReminder>()
            .ok()
    }

    fn set_completed(&self, id: &str, done: bool) -> Result<(), String> {
        let reminder = self
            .reminder(id)
            .ok_or_else(|| "That reminder no longer exists.".to_string())?;
        // SAFETY: EventKit write on the owning thread.
        unsafe {
            reminder.setCompleted(done);
            self.ek
                .saveReminder_commit_error(&reminder, true)
                .map_err(|e| error_text(&e))
        }
    }

    fn create(&self, draft: &ReminderDraft, list: Option<&str>) -> Result<String, String> {
        // SAFETY: EventKit calls on the owning thread.
        unsafe {
            let chosen = list
                .and_then(|id| self.ek.calendarWithIdentifier(&NSString::from_str(id)))
                .filter(|c| {
                    self.calendars(Kind::Reminders).iter().any(|r| {
                        r.calendarIdentifier()
                            .isEqualToString(&c.calendarIdentifier())
                    })
                });
            let calendar = chosen
                .or_else(|| self.ek.defaultCalendarForNewReminders())
                .ok_or_else(|| "There is no Reminders list to save into.".to_string())?;
            let reminder = EKReminder::reminderWithEventStore(&self.ek);
            reminder.setTitle(Some(&NSString::from_str(&draft.title)));
            if !draft.notes.is_empty() {
                reminder.setNotes(Some(&NSString::from_str(&draft.notes)));
            }
            reminder.setCalendar(Some(&calendar));
            if let Some(date) = draft.due_date {
                use chrono::Datelike as _;
                let parts = NSDateComponents::new();
                parts.setCalendar(Some(
                    &NSCalendar::calendarWithIdentifier(NSCalendarIdentifierGregorian)
                        .unwrap_or_else(NSCalendar::currentCalendar),
                ));
                parts.setYear(date.year() as isize);
                parts.setMonth(date.month() as isize);
                parts.setDay(date.day() as isize);
                if let Some(time) = draft.due_time {
                    parts.setHour(time.hour() as isize);
                    parts.setMinute(time.minute() as isize);
                    parts.setTimeZone(Some(&NSTimeZone::systemTimeZone()));
                    reminder.addAlarm(&EKAlarm::alarmWithAbsoluteDate(&date_from(
                        date.and_time(time),
                    )));
                }
                reminder.setDueDateComponents(Some(&parts));
            }
            self.ek
                .saveReminder_commit_error(&reminder, true)
                .map_err(|e| error_text(&e))?;
            Ok(reminder.calendarItemIdentifier().to_string())
        }
    }

    fn create_event(&self, draft: &EventDraft, calendar: Option<&str>) -> Result<String, String> {
        // SAFETY: EventKit calls on the owning thread.
        unsafe {
            let writable: Vec<String> = self
                .calendars(Kind::Events)
                .iter()
                .filter(|c| c.allowsContentModifications())
                .map(|c| c.calendarIdentifier().to_string())
                .collect();
            let chosen = chosen_collection(calendar, &writable)
                .and_then(|id| self.ek.calendarWithIdentifier(&NSString::from_str(id)));
            let calendar = chosen
                .or_else(|| self.ek.defaultCalendarForNewEvents())
                .ok_or_else(|| "There is no calendar to save into.".to_string())?;
            let event = EKEvent::eventWithEventStore(&self.ek);
            event.setTitle(Some(&NSString::from_str(&draft.title)));
            event.setStartDate(Some(&date_from(draft.start)));
            event.setEndDate(Some(&date_from(draft.end)));
            if !draft.notes.is_empty() {
                event.setNotes(Some(&NSString::from_str(&draft.notes)));
            }
            event.setCalendar(Some(&calendar));
            self.ek
                .saveEvent_span_commit_error(&event, EKSpan::ThisEvent, true)
                .map_err(|e| error_text(&e))?;
            Ok(event.calendarItemIdentifier().to_string())
        }
    }
}

/// One occurrence as the shared rules take it, or `None` when it is
/// cancelled or the current user declined it.
///
/// # Safety
/// EventKit reads; call on the thread that owns the event's store.
unsafe fn event_from(e: &EKEvent, colors: &mut HashMap<String, String>) -> Option<CalendarEvent> {
    unsafe {
        if e.status() == EKEventStatus::Canceled {
            return None;
        }
        let declined = e.attendees().is_some_and(|people| {
            people.iter().any(|p| {
                p.isCurrentUser() && p.participantStatus() == EKParticipantStatus::Declined
            })
        });
        if declined {
            return None;
        }
        let calendar = e.calendar();
        let calendar_id = calendar
            .as_ref()
            .map(|c| c.calendarIdentifier().to_string())
            .unwrap_or_default();
        let color = match (&calendar, colors.get(&calendar_id)) {
            (_, Some(hex)) => hex.clone(),
            (Some(c), None) => {
                let hex = calendar_hex(c);
                colors.insert(calendar_id.clone(), hex.clone());
                hex
            }
            (None, None) => "#8F8F8F".into(),
        };
        let start = local_from(&e.startDate());
        let all_day = e.isAllDay();
        let end = normalized_end(start, local_from(&e.endDate()), all_day);
        let title = e.title().to_string();
        let title = title.trim();
        let id = e
            .eventIdentifier()
            .unwrap_or_else(|| e.calendarItemIdentifier())
            .to_string();
        Some(CalendarEvent {
            id: format!("{id}@{}", start.and_utc().timestamp()),
            title: if title.is_empty() {
                "Untitled".into()
            } else {
                title.into()
            },
            start,
            end,
            all_day,
            color,
            calendar_id,
        })
    }
}

/// A reminder with a due date as the shared rules take it; `None` for one
/// with no due date.
///
/// # Safety
/// EventKit reads on a reminder handed to the current call.
unsafe fn reminder_from(r: &EKReminder, colors: &HashMap<String, String>) -> Option<Reminder> {
    unsafe {
        let parts = r.dueDateComponents()?;
        let (due_date, due_time) = due_from_components(
            parts.year(),
            parts.month(),
            parts.day(),
            parts.hour(),
            parts.minute(),
        )?;
        let list_id = r
            .calendar()
            .map(|c| c.calendarIdentifier().to_string())
            .unwrap_or_default();
        let title = r.title().to_string();
        let title = title.trim();
        Some(Reminder {
            id: r.calendarItemIdentifier().to_string(),
            title: if title.is_empty() {
                "Untitled".into()
            } else {
                title.into()
            },
            due_date,
            due_time,
            completed: r.isCompleted(),
            color: colors
                .get(&list_id)
                .cloned()
                .unwrap_or_else(|| "#8F8F8F".into()),
            list_id,
        })
    }
}

impl Backend for EventKitStore {
    fn access(&self, kind: Kind) -> Access {
        // SAFETY: class method, any thread; no store needed.
        access_of(unsafe { EKEventStore::authorizationStatusForEntityType(entity(kind)) })
    }

    fn request_access(&self, kind: Kind) -> Access {
        self.run(move |s| s.request(kind))
            .unwrap_or(Access::NoAccess)
    }

    fn collections(&self, kind: Kind) -> Vec<Collection> {
        self.run(move |s| s.collections(kind)).unwrap_or_default()
    }

    fn default_list(&self) -> Option<String> {
        self.run(|s| {
            // SAFETY: EventKit read on the owning thread.
            unsafe { s.ek.defaultCalendarForNewReminders() }
                .map(|c| unsafe { c.calendarIdentifier() }.to_string())
        })
        .flatten()
    }

    fn default_calendar(&self) -> Option<String> {
        self.run(|s| {
            // SAFETY: EventKit read on the owning thread.
            unsafe { s.ek.defaultCalendarForNewEvents() }
                .map(|c| unsafe { c.calendarIdentifier() }.to_string())
        })
        .flatten()
    }

    fn events(&self, day: NaiveDate, hidden: &[String]) -> Vec<CalendarEvent> {
        let hidden = hidden.to_vec();
        self.run(move |s| s.events(day, &hidden))
            .unwrap_or_default()
    }

    fn reminders(&self, hidden: &[String]) -> Vec<Reminder> {
        let hidden = hidden.to_vec();
        self.run(move |s| s.reminders(&hidden)).unwrap_or_default()
    }

    fn set_completed(&self, id: &str, done: bool) -> Result<(), String> {
        let id = id.to_string();
        self.run(move |s| s.set_completed(&id, done))
            .unwrap_or_else(|| Err("The calendar store is not running.".into()))
    }

    fn create_reminder(&self, draft: &ReminderDraft, list: Option<&str>) -> Result<String, String> {
        let draft = draft.clone();
        let list = list.map(str::to_string);
        self.run(move |s| s.create(&draft, list.as_deref()))
            .unwrap_or_else(|| Err("The calendar store is not running.".into()))
    }

    fn create_event(&self, draft: &EventDraft, calendar: Option<&str>) -> Result<String, String> {
        let draft = draft.clone();
        let calendar = calendar.map(str::to_string);
        self.run(move |s| s.create_event(&draft, calendar.as_deref()))
            .unwrap_or_else(|| Err("The calendar store is not running.".into()))
    }

    fn take_changes(&self) -> Option<futures::channel::mpsc::UnboundedReceiver<()>> {
        self.changes.lock().take()
    }
}
