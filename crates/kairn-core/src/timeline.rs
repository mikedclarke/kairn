//! Time-blocked lines of a daily note, for the day's timeline pill row:
//! `09:00 gerrards checks`, `14:00-15:30 call`, `2:30pm review`.

use std::ops::Range;

use chrono::NaiveTime;

use crate::parse::{self, Line, SpanKind, TaskState};

/// One time-blocked line: when it starts, when it ends if the line says,
/// the line's text with the time token and bookkeeping stripped, and where
/// the line lives in its note so edits can write back to it.
#[derive(Clone, Debug, PartialEq)]
pub struct TimeBlock {
    pub start: NaiveTime,
    pub end: Option<NaiveTime>,
    pub label: String,
    pub line_idx: usize,
    pub line: String,
}

/// The time-blocked lines of a note, in start order. A block is any task,
/// bullet, or plain text line whose visible text carries a time: `HH:MM`
/// 24-hour or `H:MM` with am/pm, optionally a `-HH:MM` range. Cancelled
/// tasks don't block time; headings, quotes, and rules aren't schedulable
/// lines. Labels drop the time token, `>date` refs, and `@done(...)`-style
/// bookkeeping; URLs are never searched for times (10:30 inside a link is
/// not an appointment).
pub fn time_blocks(text: &str) -> Vec<TimeBlock> {
    let mut blocks: Vec<TimeBlock> = Vec::new();
    for (line_idx, line) in text.lines().enumerate() {
        let parsed = parse::parse_line(line);
        let spans = match &parsed {
            Line::Task { state, spans } if *state != TaskState::Cancelled => spans,
            Line::Bullet { spans } | Line::Text { spans } => spans,
            _ => continue,
        };
        let (label, Some((start, end))) = label_and_time(spans) else { continue };
        blocks.push(TimeBlock { start, end, label, line_idx, line: line.to_string() });
    }
    blocks.sort_by_key(|b| b.start);
    blocks
}

/// A line's visible text with its first time token, `>date` refs and
/// `@done(...)`-style bookkeeping taken out, plus that time token's start
/// and optional end. The label is what a timeline pill or a reminder title
/// shows; the time is `None` when the line carries none.
pub(crate) fn label_and_time(spans: &[parse::Span]) -> (String, Option<(NaiveTime, Option<NaiveTime>)>) {
    let mut found: Option<(usize, Range<usize>, NaiveTime, Option<NaiveTime>)> = None;
    for (i, (kind, text)) in spans.iter().enumerate() {
        if !searchable(*kind) {
            continue;
        }
        if let Some((range, start, end)) = find_time(text) {
            found = Some((i, range, start, end));
            break;
        }
    }
    let mut label = String::new();
    for (i, (kind, text)) in spans.iter().enumerate() {
        if !keep_in_label(kind, text) {
            continue;
        }
        match &found {
            Some((span_ix, token, _, _)) if i == *span_ix => {
                // The token goes, and so does the connective it hung from:
                // "call simon at 14:00" reads "call simon". The connective
                // is trimmed off the label built so far because the token
                // may open its own span (SpanKind::Time), leaving "at" at
                // the tail of the span before it.
                label.push_str(&text[..token.start]);
                let kept = strip_connective(label.trim_end()).len();
                label.truncate(kept);
                label.push_str(&text[token.end..]);
            }
            _ => label.push_str(text),
        }
    }
    (clean_label(&label), found.map(|(_, _, start, end)| (start, end)))
}

/// `line` with its time token rewritten to say `start` (and `end`, when
/// given). The token keeps its written style: am/pm stays am/pm, a padded
/// 24-hour hour stays padded, and an existing range keeps its separator.
/// `None` when the line has no time token to rewrite.
pub fn retime_line(line: &str, start: NaiveTime, end: Option<NaiveTime>) -> Option<String> {
    let spans = match parse::parse_line(line) {
        Line::Task { state, spans } if state != TaskState::Cancelled => spans,
        Line::Bullet { spans } | Line::Text { spans } => spans,
        _ => return None,
    };
    let mut offset = parse::spans_start_col(line);
    for (kind, text) in spans {
        if searchable(kind)
            && let Some((range, _, _)) = find_time(&text)
        {
            let i = offset + range.start;
            let end_ix = offset + range.end;
            let token = &line[i..end_ix];
            let lower = token.to_ascii_lowercase();
            let meridiem = lower.contains("am") || lower.contains("pm");
            let padded = token.starts_with('0');
            let sep = [" – ", " - ", "–", "-"]
                .into_iter()
                .find(|s| token.contains(s))
                .unwrap_or(" - ");
            let mut new_token = fmt_time(start, meridiem, padded);
            if let Some(end) = end {
                new_token.push_str(sep);
                new_token.push_str(&fmt_time(end, meridiem, padded));
            }
            return Some(format!("{}{}{}", &line[..i], new_token, &line[end_ix..]));
        }
        offset += text.len();
    }
    None
}

/// A clock time in the written style of the token it replaces.
fn fmt_time(t: NaiveTime, meridiem: bool, padded: bool) -> String {
    use chrono::Timelike;
    if meridiem {
        let h = match t.hour() % 12 {
            0 => 12,
            h => h,
        };
        let suffix = if t.hour() < 12 { "am" } else { "pm" };
        format!("{}:{:02}{}", h, t.minute(), suffix)
    } else if padded {
        format!("{:02}:{:02}", t.hour(), t.minute())
    } else {
        format!("{}:{:02}", t.hour(), t.minute())
    }
}

/// Span kinds whose text can contain the line's time token. Plain text
/// times arrive pre-split as [`SpanKind::Time`] spans; emphasis spans keep
/// their times inline, so their text is still searched.
fn searchable(kind: SpanKind) -> bool {
    matches!(
        kind,
        SpanKind::Time | SpanKind::Text | SpanKind::Bold | SpanKind::Italic | SpanKind::Highlight
    )
}

/// Span kinds and values that belong in a pill label: everything visible
/// minus schedule refs and `@done(...)`-style bookkeeping mentions.
fn keep_in_label(kind: &SpanKind, text: &str) -> bool {
    match kind {
        SpanKind::Hidden | SpanKind::DateRef => false,
        SpanKind::Mention => !text.contains('('),
        _ => true,
    }
}

/// The connective a time token hung from, dropped along with it.
fn strip_connective(text: &str) -> &str {
    for connective in ["at", "from", "until", "till"] {
        if let Some(rest) = text.strip_suffix(connective)
            && (rest.is_empty() || rest.ends_with(' '))
        {
            return rest.trim_end();
        }
    }
    text
}

/// Collapse the whitespace the token splice leaves behind and trim
/// dangling separators.
fn clean_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    for word in label.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out.trim_matches(|c: char| c == '-' || c == '–' || c == ':' || c == ',' || c == ' ')
        .to_string()
}

/// The first time token in `text`: its byte range and the parsed start and
/// optional end. Tokens must sit on a word boundary so `14:000`, `x9:30`,
/// and digits inside longer runs don't match.
fn find_time(text: &str) -> Option<(Range<usize>, NaiveTime, Option<NaiveTime>)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let boundary = i == 0
            || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b':';
        if boundary
            && bytes[i].is_ascii_digit()
            && let Some((end_ix, start, end)) = parse::parse_time_token(text, i)
        {
            return Some((i..end_ix, start, end));
        }
        i += 1;
    }
    None
}

/// The last minute of the day, and the last 5-minute mark in it.
const DAY_END: i32 = 23 * 60 + 59;
const LAST_MARK: i32 = 23 * 60 + 55;

/// How many minutes a block runs. An end earlier than the start is on the
/// next day.
pub fn block_minutes(start: NaiveTime, end: NaiveTime) -> i32 {
    let minutes = minutes_of(end) - minutes_of(start);
    if minutes < 0 { minutes + 24 * 60 } else { minutes }
}

/// The times a dragged block takes with the pointer at `pointer_min` minutes
/// from midnight (which may lie outside the day), snapped to 5 minutes.
///
/// A resize keeps the start and moves the end within the day, at least 15
/// minutes on or as near as the day has room for. A move keeps the length:
/// a block within one day stays in it, one that crosses midnight may start
/// anywhere and its end wraps, and one with no end still has none.
/// `grab_offset_min` is how far below the block's top it was picked up.
pub fn drag_times(
    start: NaiveTime,
    end: Option<NaiveTime>,
    resize: bool,
    pointer_min: i32,
    grab_offset_min: i32,
) -> (NaiveTime, Option<NaiveTime>) {
    let start_min = minutes_of(start);
    if resize {
        if start_min >= DAY_END {
            return (start, end);
        }
        let least = (start_min + 15).min(DAY_END);
        let most = if least > LAST_MARK { DAY_END } else { LAST_MARK };
        return (start, Some(time_of(snap5(pointer_min).clamp(least, most))));
    }
    let length = end.map(|end| block_minutes(start, end).max(5));
    let crosses_midnight = end.is_some_and(|end| end < start);
    let latest = match length {
        Some(length) if !crosses_midnight => (LAST_MARK - length).max(0),
        _ => LAST_MARK,
    };
    let moved = snap5(pointer_min - grab_offset_min).clamp(0, latest);
    (time_of(moved), length.map(|length| time_of(moved + length)))
}

fn minutes_of(t: NaiveTime) -> i32 {
    use chrono::Timelike;
    (t.hour() * 60 + t.minute()) as i32
}

/// The clock time `min` minutes after midnight, wrapping into the next day.
fn time_of(min: i32) -> NaiveTime {
    let min = min.rem_euclid(24 * 60) as u32;
    NaiveTime::from_hms_opt(min / 60, min % 60, 0).expect("wrapped to a valid time")
}

/// `min` rounded to the nearest 5-minute mark.
fn snap5(min: i32) -> i32 {
    (min + 2).div_euclid(5) * 5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retime_accepts_unicode_whitespace() {
        for space in ['\u{00a0}', '\u{2003}', '\u{202f}'] {
            let line = format!("* call{space}09:00");
            assert_eq!(retime_line(&line, t(10, 0), None), Some(format!("* call{space}10:00")));
        }
    }

    fn t(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).expect("valid time")
    }

    #[test]
    fn finds_and_sorts_time_blocked_lines() {
        let text = "# Thursday\n\
                    * 14:00 call simon\n\
                    * [x] 09:00-10:30 kairn pass\n\
                    - 16:00 net monitor review\n\
                    * plain task without a time\n";
        let blocks = time_blocks(text);
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0].start, t(9, 0));
        assert_eq!(blocks[0].end, Some(t(10, 30)));
        assert_eq!(blocks[0].label, "kairn pass");
        assert_eq!(blocks[1].start, t(14, 0));
        assert_eq!(blocks[1].label, "call simon");
        assert_eq!(blocks[2].start, t(16, 0));
    }

    #[test]
    fn mid_line_times_and_connectives() {
        let blocks = time_blocks("* call simon at 14:00\n* lunch from 12:30, outside\n");
        assert_eq!(blocks[0].start, t(12, 30));
        assert_eq!(blocks[0].label, "lunch, outside");
        assert_eq!(blocks[1].start, t(14, 0));
        assert_eq!(blocks[1].label, "call simon");
    }

    #[test]
    fn twelve_hour_times() {
        let blocks = time_blocks("* 2:30pm review\n* 9:15 am standup\n* 12:00pm lunch\n* 12:30am late\n");
        assert_eq!(blocks[0].start, t(0, 30));
        assert_eq!(blocks[1].start, t(9, 15));
        assert_eq!(blocks[1].label, "standup");
        assert_eq!(blocks[2].start, t(12, 0));
        assert_eq!(blocks[3].start, t(14, 30));
        assert_eq!(blocks[3].label, "review");
    }

    #[test]
    fn rejects_non_times_and_unschedulable_lines() {
        // Invalid clock values, digits mid-word, headings, quotes,
        // cancelled tasks, and times inside URLs are all skipped.
        let text = "* 25:00 not a time\n\
                    * 9:99 not a time\n\
                    * x14:00 glued to a word\n\
                    ## 09:00 heading standup\n\
                    > 10:00 quoted\n\
                    * [-] 11:00 cancelled\n\
                    * see https://example.com/a/10:30/page\n";
        assert!(time_blocks(text).is_empty());
    }

    #[test]
    fn labels_drop_refs_and_bookkeeping() {
        let blocks = time_blocks(
            "* [x] 09:00 gerrards checks >2026-08-07 @done(2026-08-07 09:40) #ops\n",
        );
        assert_eq!(blocks[0].label, "gerrards checks #ops");
        // The am suffix is not stolen from a following word.
        let blocks = time_blocks("* 9:30amber alert\n");
        assert_eq!(blocks[0].start, t(9, 30));
        assert_eq!(blocks[0].label, "amber alert");
    }

    #[test]
    fn spaced_ranges() {
        let blocks = time_blocks("* 09:00 - 10:30 deep work\n");
        assert_eq!(blocks[0].start, t(9, 0));
        assert_eq!(blocks[0].end, Some(t(10, 30)));
        assert_eq!(blocks[0].label, "deep work");
    }

    #[test]
    fn carries_line_locations() {
        let blocks = time_blocks("# Thursday\n* 14:00 call simon\n\n* 09:00 standup\n");
        assert_eq!(blocks[0].line_idx, 3);
        assert_eq!(blocks[0].line, "* 09:00 standup");
        assert_eq!(blocks[1].line_idx, 1);
    }

    #[test]
    fn retime_preserves_written_style() {
        assert_eq!(
            retime_line("* [ ] 09:00-10:30 deep work", t(9, 30), Some(t(11, 0))),
            Some("* [ ] 09:30-11:00 deep work".into())
        );
        assert_eq!(
            retime_line("* 9:00 - 10:30 deep work", t(13, 5), Some(t(14, 0))),
            Some("* 13:05 - 14:00 deep work".into())
        );
        assert_eq!(
            retime_line("* 2:30pm review >2026-08-07", t(15, 0), Some(t(15, 45))),
            Some("* 3:00pm - 3:45pm review >2026-08-07".into())
        );
        assert_eq!(
            retime_line("* call simon at 14:00", t(9, 0), None),
            Some("* call simon at 9:00".into())
        );
        // Gaining an end time where the line had none.
        assert_eq!(
            retime_line("* 14:00 call simon", t(14, 0), Some(t(14, 30))),
            Some("* 14:00 - 14:30 call simon".into())
        );
        assert_eq!(retime_line("* no time here", t(9, 0), None), None);
        assert_eq!(retime_line("## 09:00 heading", t(10, 0), None), None);
        // A URL's time-shaped segment is left alone; the real token moves.
        assert_eq!(
            retime_line("* see https://example.com/10:30/x at 11:00", t(9, 0), None),
            Some("* see https://example.com/10:30/x at 9:00".into())
        );
    }

    #[test]
    fn retiming_uses_the_same_span_as_the_timeline() {
        for (line, expected) in [
            ("* [[Log 09:00]] 10:00 call", "* [[Log 09:00]] 11:00 call"),
            ("* [09:00](https://example.com/08:00) 10:00 call", "* [09:00](https://example.com/08:00) 11:00 call"),
            ("  + [ ] [[日記 09:00]]\u{2003}**10:00** call", "  + [ ] [[日記 09:00]]\u{2003}**11:00** call"),
            ("* @done(2026-08-07 09:00) 10:00 call", "* @done(2026-08-07 09:00) 11:00 call"),
        ] {
            assert_eq!(time_blocks(line)[0].start, t(10, 0));
            let retimed = retime_line(line, t(11, 0), None).unwrap();
            assert_eq!(retimed, expected);
            assert_eq!(time_blocks(&retimed)[0].start, t(11, 0));
        }
        assert!(retime_line("* [[Only 09:00]]", t(11, 0), None).is_none());
    }

    #[test]
    fn f12_timeline_clamp() {
        let min = |h: i32, m: i32| h * 60 + m;
        // Dragged as far down as it goes, late in the day.
        let (start, end) = drag_times(t(23, 41), None, true, min(24, 30), 0);
        assert_eq!(start, t(23, 41));
        assert!(end.unwrap() > t(23, 41) && end.unwrap() <= t(23, 59), "{end:?}");
        for pointer in [0, min(23, 0), min(24, 30)] {
            let (_, end) = drag_times(t(23, 58), None, true, pointer, 0);
            assert_eq!(end, Some(t(23, 59)));
            let last = drag_times(t(23, 59), None, true, pointer, 0);
            assert_eq!(last, (t(23, 59), None), "no room left to give it an end");
        }
        assert_eq!(drag_times(t(23, 40), None, true, min(24, 30), 0).1, Some(t(23, 55)));
        assert_eq!(drag_times(t(9, 0), Some(t(10, 0)), true, min(8, 0), 0).1, Some(t(9, 15)));
        assert_eq!(drag_times(t(9, 0), Some(t(10, 0)), true, min(11, 2), 0).1, Some(t(11, 0)));

        let all_day = (t(0, 0), Some(t(23, 59)));
        assert_eq!(drag_times(all_day.0, all_day.1, false, 30, 0), all_day);
        // Within one day a block keeps its length and stays in the day.
        let moved = |pointer| drag_times(t(9, 0), Some(t(10, 0)), false, pointer, 0);
        assert_eq!(moved(min(11, 0)), (t(11, 0), Some(t(12, 0))));
        assert_eq!(moved(min(24, 30)), (t(22, 55), Some(t(23, 55))));
        assert_eq!(moved(-90), (t(0, 0), Some(t(1, 0))));
        assert_eq!(drag_times(t(9, 0), None, false, min(9, 40), 10), (t(9, 30), None));

        // Across midnight the end wraps, wherever the start is dropped.
        let late = |pointer| drag_times(t(22, 0), Some(t(1, 0)), false, pointer, 0);
        assert_eq!(late(min(21, 0)), (t(21, 0), Some(t(0, 0))));
        assert_eq!(late(min(20, 0)), (t(20, 0), Some(t(23, 0))));
        assert_eq!(late(min(24, 30)), (t(23, 55), Some(t(2, 55))));
        assert_eq!(late(-90), (t(0, 0), Some(t(3, 0))));
    }

    #[test]
    fn a_block_ending_before_it_starts_runs_into_the_next_day() {
        assert_eq!(block_minutes(t(9, 0), t(10, 30)), 90);
        assert_eq!(block_minutes(t(22, 0), t(1, 0)), 180);
        assert_eq!(block_minutes(t(21, 0), t(0, 0)), 180);
        assert_eq!(block_minutes(t(9, 0), t(9, 0)), 0);
    }
}
