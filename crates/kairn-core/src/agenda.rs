//! A day's calendar events and reminders from an OS calendar store, and the
//! hand-off of a note task to a reminder. The store itself (EventKit on
//! Apple platforms) lives in the apps; this module holds the rules both
//! apps share: which events and reminders belong to a day and in what
//! order, what a reminder made from a task says, and which lines of the
//! note go with it. Times are local wall-clock times; the platform layer
//! converts from the store's absolute times before calling in.

use std::ops::Range;

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};

use crate::blocks::{block_range, line_indent_width};
use crate::parse::{Line, TaskState, parse_line};
use crate::tasks::due_token;
use crate::timeline::label_and_time;

/// One calendar event occurrence, already filtered by the platform layer
/// (cancelled, declined, and switched-off calendars left out).
#[derive(Clone, Debug, PartialEq)]
pub struct CalendarEvent {
    pub id: String,
    pub title: String,
    pub start: NaiveDateTime,
    pub end: NaiveDateTime,
    pub all_day: bool,
    /// The calendar's colour as `#RRGGBB`.
    pub color: String,
    pub calendar_id: String,
}

impl CalendarEvent {
    /// Whether the event covers any of `day`. An all-day event's end is the
    /// start of the day after its last day; a timed event ending exactly at
    /// midnight does not reach into the next day.
    pub fn overlaps(&self, day: NaiveDate) -> bool {
        let day_start = day.and_time(NaiveTime::MIN);
        let Some(next) = day.succ_opt() else {
            return false;
        };
        let next_start = next.and_time(NaiveTime::MIN);
        if self.end <= self.start {
            return self.start >= day_start && self.start < next_start;
        }
        self.start < next_start && self.end > day_start
    }

    /// The start time to show on `day`: none for an all-day event or one
    /// that began on an earlier day.
    pub fn shown_time(&self, day: NaiveDate) -> Option<NaiveTime> {
        (!self.all_day && self.start.date() == day).then(|| self.start.time())
    }
}

/// One reminder with a due date, as the store reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct Reminder {
    pub id: String,
    pub title: String,
    pub due_date: NaiveDate,
    /// `None` for a reminder due on a day with no time.
    pub due_time: Option<NaiveTime>,
    pub completed: bool,
    /// The list's colour as `#RRGGBB`.
    pub color: String,
    pub list_id: String,
}

/// A reminder placed on a day: `overdue` when it is unfinished, due before
/// today, and shown on today.
#[derive(Clone, Debug, PartialEq)]
pub struct DayReminder {
    pub reminder: Reminder,
    pub overdue: bool,
}

/// The events covering `day`: all-day events first, then by start time,
/// then by title, so the order is stable between refreshes.
pub fn day_events(day: NaiveDate, events: &[CalendarEvent]) -> Vec<CalendarEvent> {
    let mut out: Vec<CalendarEvent> = events.iter().filter(|e| e.overlaps(day)).cloned().collect();
    out.sort_by(|a, b| {
        let key = |e: &CalendarEvent| (!(e.all_day || e.start.date() < day), e.start);
        key(a).cmp(&key(b)).then_with(|| a.title.cmp(&b.title))
    });
    out
}

/// The reminders to show on `day`: every reminder due that day, finished or
/// not, plus on today the unfinished ones due on an earlier day (marked
/// overdue). Overdue first, oldest first; then open before finished; then
/// timed by time before untimed; then by title.
pub fn day_reminders(day: NaiveDate, today: NaiveDate, reminders: &[Reminder]) -> Vec<DayReminder> {
    let mut out: Vec<DayReminder> = reminders
        .iter()
        .filter_map(|r| {
            if r.due_date == day {
                Some(DayReminder {
                    reminder: r.clone(),
                    overdue: false,
                })
            } else if day == today && r.due_date < today && !r.completed {
                Some(DayReminder {
                    reminder: r.clone(),
                    overdue: true,
                })
            } else {
                None
            }
        })
        .collect();
    out.sort_by(|a, b| {
        let key = |d: &DayReminder| {
            let r = &d.reminder;
            (
                !d.overdue,
                r.completed,
                r.due_date,
                r.due_time.is_none(),
                r.due_time,
            )
        };
        key(a)
            .cmp(&key(b))
            .then_with(|| a.reminder.title.cmp(&b.reminder.title))
    });
    out
}

/// What a reminder made from a note task says, and the part of the note
/// that goes with it.
#[derive(Clone, Debug, PartialEq)]
pub struct ReminderDraft {
    /// The task text without its marker, time token, `>date` and
    /// `@done(...)`-style bookkeeping.
    pub title: String,
    /// The task's `>date`, else the daily note's own date, else none.
    pub due_date: Option<NaiveDate>,
    /// The task's time (a range's start); only kept with a due date, since
    /// a reminder cannot have a time without a day.
    pub due_time: Option<NaiveTime>,
    /// The lines indented under the task, dedented, for the reminder's
    /// notes. Empty when there are none.
    pub notes: String,
    /// The task line and the lines indented under it, exactly as they sit in
    /// the note (no trailing newline): what leaves the note once the
    /// reminder is saved.
    pub block: String,
    /// Where `block` started when the draft was made.
    pub block_range: Range<usize>,
}

/// The reminder to make from the open task on line `line_idx` of `text`, or
/// `None` when that line is not an open task (done, cancelled and moved
/// tasks, bullets, headings and text cannot be sent). `note_day` is the
/// daily note's date when the task lives in one.
pub fn reminder_draft(
    text: &str,
    line_idx: usize,
    note_day: Option<NaiveDate>,
) -> Option<ReminderDraft> {
    let line_start = line_offset(text, line_idx)?;
    let line = text[line_start..].lines().next().unwrap_or("");
    let Line::Task {
        state: TaskState::Open,
        spans,
    } = parse_line(line)
    else {
        return None;
    };
    let (title, time) = label_and_time(&spans);
    let due_date = due_token(&spans).or(note_day);
    let due_time = due_date.and(time.map(|(start, _)| start));
    let (range, block, notes) = block_with_notes(text, line_start);

    Some(ReminderDraft {
        title: or_untitled(title),
        due_date,
        due_time,
        notes,
        block,
        block_range: range,
    })
}

/// How long an event made from a line with only a start time lasts.
pub const DEFAULT_EVENT_MINUTES: i64 = 30;

/// What a calendar event made from a timed note line says, and the part of
/// the note that goes with it.
#[derive(Clone, Debug, PartialEq)]
pub struct EventDraft {
    /// The line text without its marker, time token, `>date` and
    /// `@done(...)`-style bookkeeping.
    pub title: String,
    pub start: NaiveDateTime,
    /// The line's end time; [`DEFAULT_EVENT_MINUTES`] after the start when
    /// the line gives none; on the next day when the range crosses midnight.
    pub end: NaiveDateTime,
    /// The lines indented under the line, dedented; empty when none.
    pub notes: String,
    /// The line and the lines indented under it, exactly as in the note.
    pub block: String,
    /// Where `block` started when the draft was made.
    pub block_range: Range<usize>,
}

/// The event to make from line `line_idx` of `text`, or `None` unless that
/// line is an open task, a bullet or plain text carrying a time (`14:00`,
/// `14:00-15:30`, `2:30pm`) and has a day: its `>date`, else `note_day` (the
/// daily note's date). Done, cancelled and moved tasks, headings and quotes
/// cannot be sent.
pub fn event_draft(text: &str, line_idx: usize, note_day: Option<NaiveDate>) -> Option<EventDraft> {
    let line_start = line_offset(text, line_idx)?;
    let line = text[line_start..].lines().next().unwrap_or("");
    let spans = match parse_line(line) {
        Line::Task {
            state: TaskState::Open,
            spans,
        } => spans,
        Line::Bullet { spans } | Line::Text { spans } => spans,
        _ => return None,
    };
    let (title, time) = label_and_time(&spans);
    let (start_time, end_time) = time?;
    let day = due_token(&spans).or(note_day)?;
    let start = day.and_time(start_time);
    let end = match end_time {
        Some(end) if end > start_time => day.and_time(end),
        Some(end) => day.succ_opt()?.and_time(end),
        None => start + chrono::Duration::minutes(DEFAULT_EVENT_MINUTES),
    };
    let (range, block, notes) = block_with_notes(text, line_start);
    Some(EventDraft {
        title: or_untitled(title),
        start,
        end,
        notes,
        block,
        block_range: range,
    })
}

fn or_untitled(title: String) -> String {
    if title.is_empty() {
        "Untitled".to_string()
    } else {
        title
    }
}

/// The block starting at `line_start` (the line plus the lines indented
/// under it), its text, and those indented lines dedented for a notes field.
fn block_with_notes(text: &str, line_start: usize) -> (Range<usize>, String, String) {
    let range = block_range(text, line_start);
    let block = text[range.clone()].to_string();
    let children: Vec<&str> = block.lines().skip(1).collect();
    let indent = children
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| line_indent_width(l))
        .min()
        .unwrap_or(0);
    let notes = children
        .iter()
        .map(|l| dedent(l, indent))
        .collect::<Vec<_>>()
        .join("\n")
        .trim_matches('\n')
        .to_string();
    (range, block, notes)
}

/// `text` with the draft's block removed, along with the line break that
/// ended it (or, for a block at the end of the note, the one before it).
/// The block is looked for where the draft found it, then anywhere else in
/// the note if it occurs exactly once there (the note moved under it);
/// `None` when it cannot be found unambiguously, so the note is left alone.
pub fn remove_task_block(text: &str, draft: &ReminderDraft) -> Option<String> {
    remove_block(text, &draft.block, draft.block_range.start)
}

/// [`remove_task_block`] for any sent block: `block` as it sat at byte
/// offset `at` when its draft was made.
pub fn remove_block(text: &str, block: &str, at: usize) -> Option<String> {
    let Range { start, end } = sent_block_range(text, block, at)?;
    let (cut_start, cut_end) = if text[end..].starts_with('\n') {
        (start, end + 1)
    } else if start > 0 {
        (start - 1, end)
    } else {
        (start, end)
    };
    Some(format!("{}{}", &text[..cut_start], &text[cut_end..]))
}

/// Where a sent block stands in `text` now, the line break that ends it left
/// out, found the way [`remove_task_block`] describes.
pub fn sent_block_range(text: &str, block: &str, at: usize) -> Option<Range<usize>> {
    let in_place = text.get(at..at + block.len()) == Some(block)
        && starts_line(text, at)
        && ends_line(text, at + block.len());
    let start = if in_place {
        at
    } else {
        let mut found = text
            .match_indices(block)
            .map(|(i, _)| i)
            .filter(|&i| starts_line(text, i) && ends_line(text, i + block.len()));
        let first = found.next()?;
        if found.next().is_some() {
            return None;
        }
        first
    };
    Some(start..start + block.len())
}

fn line_offset(text: &str, line_idx: usize) -> Option<usize> {
    if line_idx == 0 {
        return Some(0);
    }
    let mut seen = 0;
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            seen += 1;
            if seen == line_idx {
                return (i + 1 < text.len()).then_some(i + 1);
            }
        }
    }
    None
}

fn starts_line(text: &str, at: usize) -> bool {
    at == 0 || text.as_bytes().get(at - 1) == Some(&b'\n')
}

fn ends_line(text: &str, at: usize) -> bool {
    at == text.len() || text.as_bytes().get(at) == Some(&b'\n')
}

/// `line` with up to `width` columns of leading whitespace removed (a tab
/// counts as 4, as in [`line_indent_width`]).
fn dedent(line: &str, width: usize) -> &str {
    let mut cols = 0;
    for (i, c) in line.char_indices() {
        if cols >= width {
            return &line[i..];
        }
        match c {
            ' ' => cols += 1,
            '\t' => cols += 4,
            _ => return &line[i..],
        }
    }
    ""
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn t(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    fn event(
        title: &str,
        start: NaiveDateTime,
        end: NaiveDateTime,
        all_day: bool,
    ) -> CalendarEvent {
        CalendarEvent {
            id: title.into(),
            title: title.into(),
            start,
            end,
            all_day,
            color: "#336699".into(),
            calendar_id: "cal".into(),
        }
    }

    fn reminder(title: &str, due: NaiveDate, time: Option<NaiveTime>, done: bool) -> Reminder {
        Reminder {
            id: title.into(),
            title: title.into(),
            due_date: due,
            due_time: time,
            completed: done,
            color: "#ff9500".into(),
            list_id: "list".into(),
        }
    }

    #[test]
    fn events_on_a_day_all_day_first_then_by_start() {
        let day = d(2026, 12, 13);
        let events = vec![
            event(
                "lunch",
                day.and_time(t(12, 0)),
                day.and_time(t(13, 0)),
                false,
            ),
            event(
                "standup",
                day.and_time(t(9, 0)),
                day.and_time(t(9, 15)),
                false,
            ),
            event(
                "holiday",
                day.and_time(t(0, 0)),
                d(2026, 12, 14).and_time(t(0, 0)),
                true,
            ),
            event(
                "tomorrow",
                d(2026, 12, 14).and_time(t(9, 0)),
                d(2026, 12, 14).and_time(t(10, 0)),
                false,
            ),
            event(
                "ends at midnight",
                d(2026, 12, 12).and_time(t(23, 0)),
                day.and_time(t(0, 0)),
                false,
            ),
            event(
                "overnight",
                d(2026, 12, 12).and_time(t(22, 0)),
                day.and_time(t(2, 0)),
                false,
            ),
        ];
        let got: Vec<String> = day_events(day, &events)
            .into_iter()
            .map(|e| e.title)
            .collect();
        assert_eq!(got, ["overnight", "holiday", "standup", "lunch"]);
        let overnight = &events[5];
        assert_eq!(overnight.shown_time(day), None);
        assert_eq!(events[1].shown_time(day), Some(t(9, 0)));
        assert_eq!(events[2].shown_time(day), None);
    }

    #[test]
    fn zero_length_event_sits_on_its_start_day() {
        let day = d(2026, 12, 13);
        let e = event(
            "ping",
            day.and_time(t(10, 0)),
            day.and_time(t(10, 0)),
            false,
        );
        assert!(e.overlaps(day));
        assert!(!e.overlaps(d(2026, 12, 14)));
    }

    #[test]
    fn reminders_due_on_the_day_and_overdue_on_today_only() {
        let today = d(2026, 12, 13);
        let all = vec![
            reminder("untimed", today, None, false),
            reminder("done today", today, Some(t(8, 0)), true),
            reminder("at ten", today, Some(t(10, 0)), false),
            reminder("late open", d(2026, 12, 10), None, false),
            reminder("late done", d(2026, 12, 11), None, true),
            reminder("later", d(2026, 12, 15), None, false),
        ];
        let got: Vec<(String, bool)> = day_reminders(today, today, &all)
            .into_iter()
            .map(|r| (r.reminder.title, r.overdue))
            .collect();
        assert_eq!(
            got,
            [
                ("late open".to_string(), true),
                ("at ten".to_string(), false),
                ("untimed".to_string(), false),
                ("done today".to_string(), false),
            ]
        );
        // A past day shows only what was due then, finished or not, never overdue.
        let past: Vec<String> = day_reminders(d(2026, 12, 11), today, &all)
            .into_iter()
            .map(|r| r.reminder.title)
            .collect();
        assert_eq!(past, ["late done"]);
        let future: Vec<String> = day_reminders(d(2026, 12, 15), today, &all)
            .into_iter()
            .map(|r| r.reminder.title)
            .collect();
        assert_eq!(future, ["later"]);
    }

    #[test]
    fn draft_from_a_timed_task_in_a_daily_note() {
        let text = "# notes\n* call Simon at 14:00-15:30 #work\n* other\n";
        let draft = reminder_draft(text, 1, Some(d(2026, 12, 13))).unwrap();
        assert_eq!(draft.title, "call Simon #work");
        assert_eq!(draft.due_date, Some(d(2026, 12, 13)));
        assert_eq!(draft.due_time, Some(t(14, 0)));
        assert_eq!(draft.notes, "");
        assert_eq!(draft.block, "* call Simon at 14:00-15:30 #work");
    }

    #[test]
    fn draft_prefers_the_task_date_and_drops_a_time_without_a_day() {
        let text = "* pay invoice >2026-12-20 9:30am\n* 10:00 undated in a plain note\n";
        let draft = reminder_draft(text, 0, Some(d(2026, 12, 13))).unwrap();
        assert_eq!(draft.title, "pay invoice");
        assert_eq!(draft.due_date, Some(d(2026, 12, 20)));
        assert_eq!(draft.due_time, Some(t(9, 30)));
        let plain = reminder_draft(text, 1, None).unwrap();
        assert_eq!(plain.title, "undated in a plain note");
        assert_eq!(plain.due_date, None);
        assert_eq!(plain.due_time, None);
    }

    #[test]
    fn only_open_tasks_can_be_sent() {
        let text = "* [x] done\n* [-] cancelled\n* [>] moved\n- bullet\n## heading\ntext\n";
        for i in 0..6 {
            assert_eq!(reminder_draft(text, i, None), None, "line {i}");
        }
        assert_eq!(reminder_draft(text, 99, None), None);
    }

    #[test]
    fn indented_lines_travel_into_the_notes() {
        let text = "* plan trip\n\t* book train\n\t\tseat by window\n\n\t- pack\n* next task\n";
        let draft = reminder_draft(text, 0, None).unwrap();
        assert_eq!(draft.notes, "* book train\n\tseat by window\n\n- pack");
        assert_eq!(
            draft.block,
            "* plan trip\n\t* book train\n\t\tseat by window\n\n\t- pack"
        );
        assert_eq!(remove_task_block(text, &draft).unwrap(), "* next task\n");
    }

    #[test]
    fn event_from_a_timed_range_line() {
        let text = "* call Simon at 14:00-15:30 #work\n\tagenda: prices\n- 23:30-00:30 late call\n";
        let draft = event_draft(text, 0, Some(d(2026, 12, 13))).unwrap();
        assert_eq!(draft.title, "call Simon #work");
        assert_eq!(draft.start, d(2026, 12, 13).and_time(t(14, 0)));
        assert_eq!(draft.end, d(2026, 12, 13).and_time(t(15, 30)));
        assert_eq!(draft.notes, "agenda: prices");
        assert_eq!(
            remove_block(text, &draft.block, draft.block_range.start).unwrap(),
            "- 23:30-00:30 late call\n"
        );
        // A range crossing midnight ends the next day; a bullet can be sent.
        let late = event_draft(text, 2, Some(d(2026, 12, 13))).unwrap();
        assert_eq!(late.title, "late call");
        assert_eq!(late.end, d(2026, 12, 14).and_time(t(0, 30)));
    }

    #[test]
    fn event_defaults_and_refusals() {
        let text = "* 9:30am standup >2026-12-20\n* no time here\n* [x] 10:00 done\n## 11:00 heading\n* 12:00 lunch\n";
        let draft = event_draft(text, 0, Some(d(2026, 12, 13))).unwrap();
        assert_eq!(draft.start, d(2026, 12, 20).and_time(t(9, 30)));
        assert_eq!(draft.end, d(2026, 12, 20).and_time(t(10, 0)));
        assert_eq!(event_draft(text, 1, Some(d(2026, 12, 13))), None, "no time");
        assert_eq!(
            event_draft(text, 2, Some(d(2026, 12, 13))),
            None,
            "done task"
        );
        assert_eq!(event_draft(text, 3, Some(d(2026, 12, 13))), None, "heading");
        assert_eq!(event_draft(text, 4, None), None, "no day");
    }

    #[test]
    fn removal_handles_last_line_and_a_moved_note() {
        let text = "* first\n* last";
        let draft = reminder_draft(text, 1, None).unwrap();
        assert_eq!(remove_task_block(text, &draft).unwrap(), "* first");

        // A line inserted above since the draft: found by content instead.
        let draft = reminder_draft("* a\n* send me\n* b\n", 1, None).unwrap();
        assert_eq!(
            remove_task_block("* new\n* a\n* send me\n* b\n", &draft).unwrap(),
            "* new\n* a\n* b\n"
        );
        // Gone, or now ambiguous: the note is left alone.
        assert_eq!(remove_task_block("* a\n* b\n", &draft), None);
        assert_eq!(
            remove_task_block("* send me\n* zz\n* send me\n", &draft),
            None
        );
        // A longer line that merely starts with the block is not a match.
        assert_eq!(remove_task_block("* send me later\n", &draft), None);
    }

    #[test]
    fn a_sent_block_is_found_where_it_stands_now() {
        assert_eq!(sent_block_range("* a\n* b\n", "* b", 4), Some(4..7));
        assert_eq!(sent_block_range("* new\n* a\n* b\n", "* b", 4), Some(10..13));
        assert_eq!(sent_block_range("* b\n* zz\n* b\n", "* b", 5), None);
        assert_eq!(sent_block_range("* a\n", "* b", 0), None);
        // A place that is no longer a character boundary is only a hint gone stale.
        assert_eq!(sent_block_range("£\n* b\n", "* b", 1), Some(3..6));
    }
}
