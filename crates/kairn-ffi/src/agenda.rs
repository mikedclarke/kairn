//! Reminders on a day and the hand-off of a note task to a reminder. The
//! rules live in [`kairn_core::agenda`]; the app reads and writes Apple's
//! reminders store itself and calls in for the day's order and the draft.
//! Times cross as minutes since midnight, dates as [`FfiDate`].

use chrono::{NaiveTime, Timelike};

use crate::vault::FfiDate;

/// One reminder with a due date, as the store reports it.
#[derive(uniffi::Record, Clone, Debug, PartialEq)]
pub struct FfiReminder {
    pub id: String,
    pub title: String,
    pub due_date: FfiDate,
    /// `None` for a reminder due on a day with no time.
    pub due_minutes: Option<u32>,
    pub completed: bool,
    /// `#RRGGBB`.
    pub color: String,
    pub list_id: String,
}

/// A reminder placed on a day; `overdue` when it is unfinished, due before
/// today, and shown on today.
#[derive(uniffi::Record, Clone, Debug, PartialEq)]
pub struct FfiDayReminder {
    pub reminder: FfiReminder,
    pub overdue: bool,
}

/// What a reminder made from a note task says, and the block of the note
/// that goes with it. Pass it back unchanged to [`remove_task_block`].
#[derive(uniffi::Record, Clone, Debug, PartialEq)]
pub struct FfiReminderDraft {
    pub title: String,
    pub due_date: Option<FfiDate>,
    pub due_minutes: Option<u32>,
    /// The lines indented under the task, dedented; empty when none.
    pub notes: String,
    /// The task line and its indented lines as they sit in the note.
    pub block: String,
    /// Byte offset of `block` in the note when the draft was made.
    pub block_start: u64,
}

fn minutes(t: NaiveTime) -> u32 {
    t.hour() * 60 + t.minute()
}

fn time_of(minutes: u32) -> Option<NaiveTime> {
    NaiveTime::from_hms_opt(minutes / 60, minutes % 60, 0)
}

impl FfiReminder {
    fn to_core(&self) -> Option<kairn_core::Reminder> {
        Some(kairn_core::Reminder {
            id: self.id.clone(),
            title: self.title.clone(),
            due_date: self.due_date.to_naive()?,
            due_time: match self.due_minutes {
                Some(m) => Some(time_of(m)?),
                None => None,
            },
            completed: self.completed,
            color: self.color.clone(),
            list_id: self.list_id.clone(),
        })
    }
}

/// The reminders to show on `day`: every reminder due that day, finished or
/// not, plus on today the unfinished ones from earlier days (overdue).
/// Overdue first, then open before finished, timed by time before untimed,
/// then by title. Reminders with an impossible date or time are dropped.
#[uniffi::export]
pub fn day_reminders(
    day: FfiDate,
    today: FfiDate,
    reminders: Vec<FfiReminder>,
) -> Vec<FfiDayReminder> {
    let (Some(day), Some(today)) = (day.to_naive(), today.to_naive()) else {
        return Vec::new();
    };
    let core: Vec<kairn_core::Reminder> =
        reminders.iter().filter_map(FfiReminder::to_core).collect();
    kairn_core::day_reminders(day, today, &core)
        .into_iter()
        .map(|d| {
            let r = d.reminder;
            FfiDayReminder {
                reminder: FfiReminder {
                    id: r.id,
                    title: r.title,
                    due_date: r.due_date.into(),
                    due_minutes: r.due_time.map(minutes),
                    completed: r.completed,
                    color: r.color,
                    list_id: r.list_id,
                },
                overdue: d.overdue,
            }
        })
        .collect()
}

/// The reminder to make from the open task on line `line_idx` of `text`;
/// `None` unless that line is an open task. `note_day` is the daily note's
/// date when the task lives in one. Title drops the marker, time, `>date`
/// and `@done(...)`; the date is the task's `>date`, else `note_day`; the
/// time is the task's (a range's start) and only kept with a date.
#[uniffi::export]
pub fn reminder_draft(
    text: String,
    line_idx: u64,
    note_day: Option<FfiDate>,
) -> Option<FfiReminderDraft> {
    let note_day = note_day.and_then(FfiDate::to_naive);
    let d = kairn_core::reminder_draft(&text, line_idx as usize, note_day)?;
    Some(FfiReminderDraft {
        title: d.title,
        due_date: d.due_date.map(Into::into),
        due_minutes: d.due_time.map(minutes),
        notes: d.notes,
        block: d.block,
        block_start: d.block_range.start as u64,
    })
}

/// `text` with the draft's block (and the line break ending it) removed:
/// found where the draft was made, else anywhere it occurs exactly once.
/// `None` when it cannot be found unambiguously; leave the note alone then.
#[uniffi::export]
pub fn remove_task_block(text: String, draft: FfiReminderDraft) -> Option<String> {
    let start = draft.block_start as usize;
    let core = kairn_core::ReminderDraft {
        title: draft.title,
        due_date: None,
        due_time: None,
        notes: draft.notes,
        block_range: start..start + draft.block.len(),
        block: draft.block,
    };
    kairn_core::remove_task_block(&text, &core)
}

/// What a calendar event made from a timed note line says, and the block of
/// the note that goes with it. Pass `block` and `block_start` back to
/// [`remove_line_block`].
#[derive(uniffi::Record, Clone, Debug, PartialEq)]
pub struct FfiEventDraft {
    pub title: String,
    pub start_date: FfiDate,
    pub start_minutes: u32,
    pub end_date: FfiDate,
    pub end_minutes: u32,
    /// The lines indented under the line, dedented; empty when none.
    pub notes: String,
    /// The line and its indented lines as they sit in the note.
    pub block: String,
    /// Byte offset of `block` in the note when the draft was made.
    pub block_start: u64,
}

/// The event to make from line `line_idx` of `text`; `None` unless the line
/// is an open task, a bullet or plain text with a time and a day (its
/// `>date`, else `note_day`). A line with only a start time lasts 30
/// minutes; a range crossing midnight ends the next day.
#[uniffi::export]
pub fn event_draft(
    text: String,
    line_idx: u64,
    note_day: Option<FfiDate>,
) -> Option<FfiEventDraft> {
    let note_day = note_day.and_then(FfiDate::to_naive);
    let d = kairn_core::event_draft(&text, line_idx as usize, note_day)?;
    Some(FfiEventDraft {
        title: d.title,
        start_date: d.start.date().into(),
        start_minutes: minutes(d.start.time()),
        end_date: d.end.date().into(),
        end_minutes: minutes(d.end.time()),
        notes: d.notes,
        block: d.block,
        block_start: d.block_range.start as u64,
    })
}

/// `text` without `block` (and the line break ending it), found at byte
/// offset `block_start` or, failing that, anywhere it occurs exactly once;
/// `None` when it cannot be found unambiguously.
#[uniffi::export]
pub fn remove_line_block(text: String, block: String, block_start: u64) -> Option<String> {
    kairn_core::remove_block(&text, &block, block_start as usize)
}

/// `text` with each line whose only change from a line of `base` is
/// straight quotes turned typographic put back as `base` has it; `None`
/// when no line needed it. Call before writing a note over `base`.
#[uniffi::export]
pub fn keep_quote_style(base: String, text: String) -> Option<String> {
    kairn_core::keep_quote_style(&base, &text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(day: u32) -> FfiDate {
        FfiDate {
            year: 2026,
            month: 12,
            day,
        }
    }

    #[test]
    fn draft_round_trip_removes_the_block() {
        let text = "* call at 14:30\n\tbring notes\n* next\n".to_string();
        let draft = reminder_draft(text.clone(), 0, Some(date(13))).unwrap();
        assert_eq!(draft.title, "call");
        assert_eq!(draft.due_date, Some(date(13)));
        assert_eq!(draft.due_minutes, Some(870));
        assert_eq!(draft.notes, "bring notes");
        assert_eq!(remove_task_block(text, draft).as_deref(), Some("* next\n"));
    }

    #[test]
    fn reminders_map_minutes_and_overdue() {
        let r = |id: &str, day: u32, mins: Option<u32>| FfiReminder {
            id: id.into(),
            title: id.into(),
            due_date: date(day),
            due_minutes: mins,
            completed: false,
            color: "#ff9500".into(),
            list_id: "l".into(),
        };
        let got = day_reminders(
            date(13),
            date(13),
            vec![
                r("a", 13, Some(600)),
                r("old", 10, None),
                r("bad", 13, Some(5000)),
            ],
        );
        let ids: Vec<(&str, bool)> = got
            .iter()
            .map(|d| (d.reminder.id.as_str(), d.overdue))
            .collect();
        assert_eq!(ids, [("old", true), ("a", false)]);
        assert_eq!(got[1].reminder.due_minutes, Some(600));
    }

    #[test]
    fn event_draft_and_quote_guard_cross_the_bridge() {
        let text = "- 23:30-00:30 late call\n* next\n".to_string();
        let d = event_draft(text.clone(), 0, Some(date(13))).unwrap();
        assert_eq!((d.start_date, d.start_minutes), (date(13), 1410));
        assert_eq!((d.end_date, d.end_minutes), (date(14), 30));
        assert_eq!(
            remove_line_block(text, d.block, d.block_start).as_deref(),
            Some("* next\n")
        );
        assert_eq!(
            keep_quote_style("* Mike's\n".into(), "* Mike\u{2019}s\n".into()).as_deref(),
            Some("* Mike's\n")
        );
    }
}
