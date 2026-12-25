//! The editable note buffer: one string of markdown, every mutation an
//! undoable operation, and a baseline snapshot anchoring merges with the
//! file on disk. UI-free on purpose: the app's editor and (later) the CLI
//! both drive this, and all the invariants live here where they can be
//! tested without a window.
//!
//! The save contract: disk is only ever compared against `baseline`, and
//! buffer text only ever reaches disk through [`NoteBuffer::reconcile`] (or
//! a clean write when disk still equals the baseline). External edits merge
//! in line-by-line; a genuine collision keeps the disk side and returns our
//! side as a conflict for the caller to surface, so neither side is ever
//! silently lost.

use std::ops::Range;

use crate::merge::{adopt_seeded, lcs_pairs, merge3};
use crate::parse::{content_start_col, continuation_prefix};

/// Milliseconds within which consecutive typing coalesces into one undo step.
const COALESCE_MS: u64 = 750;

/// One text replacement: `removed` was replaced by `inserted` at byte `at`.
struct EditOp {
    at: usize,
    removed: String,
    inserted: String,
}

impl EditOp {
    /// Apply the op to `text`; `false`, and nothing changed, when the text it
    /// replaced is not there.
    fn apply(&self, text: &mut String) -> bool {
        swap(text, self.at, &self.removed, &self.inserted)
    }

    /// Take the op back out of `text`, with the same check.
    fn revert(&self, text: &mut String) -> bool {
        swap(text, self.at, &self.inserted, &self.removed)
    }
}

/// Replace `old` at byte `at` with `new`, only when `text` holds `old` there.
fn swap(text: &mut String, at: usize, old: &str, new: &str) -> bool {
    let range = at..at.saturating_add(old.len());
    if text.get(range.clone()) != Some(old) {
        return false;
    }
    text.replace_range(range, new);
    true
}

fn text_hash(text: &str) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

#[derive(Clone, Copy, PartialEq)]
enum GroupKind {
    /// A run of plain insertions (typing forward).
    Insert,
    /// A run of plain deletions (backspace or delete).
    Delete,
    /// Anything else: selection replaces, structural edits. Never coalesces.
    Other,
}

/// A unit of undo: one or more coalesced ops plus the cursor positions to
/// restore on undo (before) and redo (after).
struct UndoGroup {
    ops: Vec<EditOp>,
    cursor_before: usize,
    cursor_after: usize,
    last_ms: u64,
    kind: GroupKind,
    /// Hashes of the whole text before and after the step. A step only runs
    /// against the text it was recorded on: comparing the text at its own
    /// place is not enough, since that always matches for a deletion.
    before: u64,
    after: u64,
}

impl UndoGroup {
    /// The text with this step taken back, `None` when it does not fit.
    fn reverted(&self, text: &str) -> Option<String> {
        let mut text = text.to_string();
        self.ops.iter().rev().all(|op| op.revert(&mut text)).then_some(text)
    }

    /// The text with this step applied again, `None` when it does not fit.
    fn reapplied(&self, text: &str) -> Option<String> {
        let mut text = text.to_string();
        self.ops.iter().all(|op| op.apply(&mut text)).then_some(text)
    }
}

/// What absorbing a disk version did to the text.
pub struct Reconciled {
    /// The caller's cursor, moved with its text.
    pub cursor: usize,
    /// Local hunks that collided with a disk change.
    pub conflicts: Vec<String>,
    /// Where every other position the caller holds has gone.
    pub positions: PositionMap,
}

pub struct NoteBuffer {
    text: String,
    /// The file content our edits are relative to: what was last loaded,
    /// saved, or absorbed from disk.
    baseline: String,
    /// The text is a pre-rendered seed (the daily template) over a blank
    /// file, untouched by the user: nothing saves until a real edit lands,
    /// and content arriving on disk replaces the seed instead of merging
    /// with it.
    seeded: bool,
    /// The seed itself, kept once the user has edited it until the first
    /// save or the first real content from disk: what tells the user's own
    /// lines from the placeholder's when the real note arrives late.
    seed: Option<String>,
    /// Bumped by every change to `text` and by nothing else, so a caller
    /// caching work derived from the text can compare one integer instead
    /// of the document.
    revision: u64,
    undo: Vec<UndoGroup>,
    redo: Vec<UndoGroup>,
    forgotten_undo_ms: Option<u64>,
}

impl NoteBuffer {
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            baseline: text.clone(),
            text,
            seeded: false,
            seed: None,
            revision: 0,
            undo: Vec::new(),
            redo: Vec::new(),
            forgotten_undo_ms: None,
        }
    }

    /// A buffer opened over a blank (or absent) file with `seed` rendered in
    /// place of the emptiness: the daily-template case. The baseline stays
    /// the real disk content — treating the seed as disk state would make the
    /// next reconcile read every seed line as externally deleted and wipe the
    /// note (the pre-created empty daily file bug).
    pub fn with_seed(disk: impl Into<String>, seed: impl Into<String>) -> Self {
        let seed = seed.into();
        Self {
            baseline: disk.into(),
            text: seed.clone(),
            seeded: true,
            seed: Some(seed),
            revision: 0,
            undo: Vec::new(),
            redo: Vec::new(),
            forgotten_undo_ms: None,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn baseline(&self) -> &str {
        &self.baseline
    }

    /// How many times the text has changed since the buffer was opened.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether the buffer holds edits the baseline (last known disk state)
    /// does not. An untouched seed is not an edit: a day the user only
    /// looked at never writes a file.
    pub fn is_dirty(&self) -> bool {
        !self.seeded && self.text != self.baseline
    }

    /// Record that `text()` was just written to disk successfully.
    pub fn mark_saved(&mut self) {
        self.baseline = self.text.clone();
        self.seed = None;
    }

    /// Replace `range` with `insert`; the caller's timestamp drives undo
    /// coalescing. Out-of-range or mid-character bounds are clamped, never a
    /// panic: the app feeds this raw positions from hit-testing. Returns the
    /// cursor position after the edit.
    pub fn edit(&mut self, range: Range<usize>, insert: &str, cursor_before: usize, now_ms: u64) -> usize {
        let kind = match (range.is_empty(), insert.is_empty()) {
            (true, false) => GroupKind::Insert,
            (false, true) => GroupKind::Delete,
            _ => GroupKind::Other,
        };
        self.edit_with_kind(range, insert, cursor_before, now_ms, kind)
    }

    fn edit_with_kind(
        &mut self,
        range: Range<usize>,
        insert: &str,
        cursor_before: usize,
        now_ms: u64,
        kind: GroupKind,
    ) -> usize {
        let start = floor_boundary(&self.text, range.start);
        let end = floor_boundary(&self.text, range.end).max(start);
        let removed = self.text[start..end].to_string();
        if removed.is_empty() && insert.is_empty() {
            return floor_boundary(&self.text, cursor_before);
        }
        // The first real edit makes the seed the user's own content.
        self.seeded = false;
        let before = text_hash(&self.text);
        self.text.replace_range(start..end, insert);
        let after = text_hash(&self.text);
        self.revision += 1;
        let cursor_after = start + insert.len();
        self.redo.clear();

        let multiline = insert.contains('\n') || removed.contains('\n');
        let coalesce = !multiline
            && kind != GroupKind::Other
            && self.undo.last().is_some_and(|g| {
                g.kind == kind
                    && g.after == before
                    && now_ms.saturating_sub(g.last_ms) <= COALESCE_MS
                    && match kind {
                        GroupKind::Insert => start == g.cursor_after,
                        // A backspace run walks backward (end meets the
                        // cursor); a delete run stands still (start does).
                        GroupKind::Delete => end == g.cursor_after || start == g.cursor_after,
                        GroupKind::Other => false,
                    }
            });

        let op = EditOp { at: start, removed, inserted: insert.to_string() };
        if coalesce {
            let g = self.undo.last_mut().expect("checked above");
            g.ops.push(op);
            g.cursor_after = cursor_after;
            g.last_ms = now_ms;
            g.after = after;
        } else {
            // `cursor_before` is relative to the pre-edit text; undo clamps
            // it against the restored text, so it is stored as given.
            self.undo.push(UndoGroup {
                ops: vec![op],
                cursor_before,
                cursor_after,
                last_ms: now_ms,
                kind,
                before,
                after,
            });
        }
        cursor_after
    }

    /// End any open coalescing run: the next edit starts a fresh undo step.
    /// Call when the cursor moves by click or arrow.
    pub fn break_undo_group(&mut self) {
        if let Some(g) = self.undo.last_mut() {
            g.kind = GroupKind::Other;
        }
    }

    /// Timestamp of the most recent undo step, `None` when the stack is
    /// empty. A history above the buffer (the workspace's cross-file move
    /// stack) orders its own entries against these.
    pub fn last_undo_ms(&self) -> Option<u64> {
        self.undo.last().map(|g| g.last_ms)
    }

    /// Timestamp of the newest undo step that had to be forgotten because
    /// the text it belonged to changed from outside. A history above the
    /// buffer must not reach past it to something older: the user's later
    /// work is still in the text, only its record is gone.
    pub fn forgotten_undo_ms(&self) -> Option<u64> {
        self.forgotten_undo_ms
    }

    /// Timestamp of the most recently undone step (the next redo), `None`
    /// when there is nothing to redo.
    pub fn last_redo_ms(&self) -> Option<u64> {
        self.redo.last().map(|g| g.last_ms)
    }

    /// Discard the most recent undo step without applying it: for an edit
    /// whose undo a higher-level history owns (the buffer half of a
    /// cross-file move). The text keeps the edit; only the record goes, and
    /// the older steps move to where their text now sits.
    pub fn drop_last_undo(&mut self) {
        let Some(g) = self.undo.pop() else { return };
        match g.reverted(&self.text).filter(|_| g.after == text_hash(&self.text)) {
            Some(older) => self.rebase_undo(ChangedLines::between(&older, &self.text)),
            None => self.forget_undo(self.undo.len()),
        }
    }

    /// Forget the oldest `count` undo steps.
    fn forget_undo(&mut self, count: usize) {
        let newest = self.undo.drain(..count).map(|g| g.last_ms).max();
        self.forgotten_undo_ms = self.forgotten_undo_ms.max(newest);
    }

    /// The text has just changed outside the undo record. Move every step
    /// clear of the change to where its text now sits and record its hashes
    /// afresh; the first step that is not clear of it is forgotten, with
    /// everything older.
    fn rebase_undo(&mut self, mut change: ChangedLines) {
        // Walked newest to oldest, taking each step back on a scratch copy,
        // so `change` and the copy always stand where the step left them.
        let mut scratch = self.text.clone();
        let mut hash = text_hash(&scratch);
        let mut kept_from = self.undo.len();
        'steps: for (i, g) in self.undo.iter_mut().enumerate().rev() {
            g.after = hash;
            let mut followed = false;
            for (n, op) in g.ops.iter_mut().rev().enumerate() {
                let Some(follows) = change.is_before(op) else { break 'steps };
                followed = follows;
                if n == 0 {
                    g.cursor_after = change.shift(g.cursor_after, follows);
                }
                if follows {
                    op.at = change.shift(op.at, true);
                } else {
                    change.resize_before(op.inserted.len(), op.removed.len());
                }
                if !op.revert(&mut scratch) || !change.stands_alone(&scratch) {
                    break 'steps;
                }
            }
            g.cursor_before = change.shift(g.cursor_before, followed);
            hash = text_hash(&scratch);
            g.before = hash;
            kept_from = i;
        }
        self.forget_undo(kept_from);
    }

    /// Undo the most recent group. Returns the cursor position to restore,
    /// `None` if there was nothing to undo. A step that does not belong to
    /// the current text is forgotten, never applied.
    pub fn undo(&mut self) -> Option<usize> {
        let now = text_hash(&self.text);
        while let Some(g) = self.undo.pop() {
            if g.after == now
                && let Some(text) = g.reverted(&self.text)
            {
                self.text = text;
                self.revision += 1;
                let cursor = floor_boundary(&self.text, g.cursor_before);
                self.redo.push(g);
                return Some(cursor);
            }
            self.forgotten_undo_ms = self.forgotten_undo_ms.max(Some(g.last_ms));
        }
        None
    }

    /// Re-apply the most recently undone group. Returns the cursor position
    /// to restore, `None` if there was nothing to redo. Checked like
    /// [`Self::undo`].
    pub fn redo(&mut self) -> Option<usize> {
        let now = text_hash(&self.text);
        while let Some(g) = self.redo.pop() {
            if g.before == now
                && let Some(text) = g.reapplied(&self.text)
            {
                self.text = text;
                self.revision += 1;
                let cursor = floor_boundary(&self.text, g.cursor_after);
                self.undo.push(g);
                return Some(cursor);
            }
        }
        None
    }

    /// Enter at `offset`, NotePlan-style: at the end of a list line the list
    /// continues on a new line below; a bare list marker clears itself
    /// instead; mid-line it splits at the cursor (never inside a marker or
    /// task bracket), the remainder keeping the list style. Returns the new
    /// cursor position.
    pub fn split_line(&mut self, offset: usize, now_ms: u64) -> usize {
        let offset = floor_boundary(&self.text, offset);
        let line_start = self.text[..offset].rfind('\n').map_or(0, |i| i + 1);
        let line_end = self.text[offset..].find('\n').map_or(self.text.len(), |i| offset + i);
        let line = self.text[line_start..line_end].to_string();

        // Never split inside a list marker or task bracket: the earliest
        // split point is the start of the line's content.
        let content_col = content_start_col(&line).min(line.len());
        let col = (offset - line_start).max(content_col).min(line.len());
        let split_at = line_start + floor_boundary(&line, col);
        let head = &self.text[line_start..split_at];
        let tail_empty = split_at == line_end;
        let prefix = continuation_prefix(head);

        if tail_empty && !head.is_empty() && head == prefix {
            // Enter on a bare marker: the list is over; the marker clears.
            return self.edit_with_kind(line_start..line_end, "", offset, now_ms, GroupKind::Other);
        }
        if offset <= line_start + content_col && !tail_empty && !head.is_empty() && head != prefix
        {
            // Enter at (or before) the visible start of a line whose prefix a
            // continuation would not recreate (heading hashes, the quote
            // marker, bare indentation): the whole line moves down intact,
            // like any editor at a line start, instead of stranding the
            // prefix above. The cursor stays at the content it sat on.
            self.edit_with_kind(line_start..line_start, "\n", offset, now_ms, GroupKind::Other);
            // The returned cursor tracks the moved content, not the insert
            // point; keep the undo record's redo cursor in step with it.
            if let Some(g) = self.undo.last_mut() {
                g.cursor_after = offset + 1;
            }
            return offset + 1;
        }
        let insert = format!("\n{prefix}");
        self.edit_with_kind(split_at..split_at, &insert, offset, now_ms, GroupKind::Other)
    }

    /// Move the whole line containing `offset` so it sits at the line
    /// boundary `target` (a line-start offset in the current text, or the
    /// text length to move it to the end). One undoable step; a drop back
    /// onto the source line is a no-op. Returns the byte offset the moved
    /// line starts at afterwards.
    pub fn move_line(
        &mut self,
        offset: usize,
        target: usize,
        cursor_before: usize,
        now_ms: u64,
    ) -> usize {
        let offset = floor_boundary(&self.text, offset);
        let line_start = self.text[..offset].rfind('\n').map_or(0, |i| i + 1);
        let line_end =
            self.text[line_start..].find('\n').map_or(self.text.len(), |i| line_start + i);
        let target = floor_boundary(&self.text, target);
        if target >= line_start && target <= line_end + 1 {
            return line_start;
        }

        let trailing_nl = self.text.ends_with('\n');
        let mut lines: Vec<String> = self.text.split('\n').map(str::to_string).collect();
        if trailing_nl {
            lines.pop();
        }
        let src = self.text[..line_start].matches('\n').count();
        let mut dst = if target >= self.text.len() {
            lines.len()
        } else {
            self.text[..target].matches('\n').count()
        };
        if src < dst {
            dst -= 1;
        }
        let line = lines.remove(src);
        let dst = dst.min(lines.len());
        lines.insert(dst, line);
        let mut new_text = lines.join("\n");
        if trailing_nl {
            new_text.push('\n');
        }
        let new_start: usize = lines.iter().take(dst).map(|l| l.len() + 1).sum();
        self.apply_rewrite(&new_text, cursor_before, now_ms);
        new_start
    }

    /// Move a whole block of lines (`range` spans the first line's start to
    /// the last line's end, final newline excluded, as `block_range` returns)
    /// so its first line sits at the line boundary `target` (a line-start
    /// offset, or the text length for the end). One undoable step; a target
    /// inside the block's own span is a no-op. Returns the byte offset the
    /// block starts at afterwards.
    pub fn move_block(
        &mut self,
        range: Range<usize>,
        target: usize,
        cursor_before: usize,
        now_ms: u64,
    ) -> usize {
        let start = floor_boundary(&self.text, range.start.min(range.end));
        let block_start = self.text[..start].rfind('\n').map_or(0, |i| i + 1);
        let end = floor_boundary(&self.text, range.end.min(self.text.len())).max(start);
        let block_end = self.text[end..].find('\n').map_or(self.text.len(), |i| end + i);
        let target = floor_boundary(&self.text, target);
        if target >= block_start && target <= block_end + 1 {
            return block_start;
        }

        let trailing_nl = self.text.ends_with('\n');
        let mut lines: Vec<String> = self.text.split('\n').map(str::to_string).collect();
        if trailing_nl {
            lines.pop();
        }
        let src = self.text[..block_start].matches('\n').count();
        let count = self.text[block_start..block_end].matches('\n').count() + 1;
        let mut dst = if target >= self.text.len() {
            lines.len()
        } else {
            self.text[..target].matches('\n').count()
        };
        if dst > src {
            dst -= count;
        }
        let block: Vec<String> = lines.drain(src..(src + count).min(lines.len())).collect();
        let dst = dst.min(lines.len());
        lines.splice(dst..dst, block);
        let mut new_text = lines.join("\n");
        if trailing_nl {
            new_text.push('\n');
        }
        let new_start: usize = lines.iter().take(dst).map(|l| l.len() + 1).sum();
        self.apply_rewrite(&new_text, cursor_before, now_ms);
        new_start
    }

    /// Move several whole-line blocks (each range spanning first line start
    /// to last line end as [`crate::block_range`] returns, non-overlapping,
    /// in document order) so they sit together at the line boundary `target`
    /// (a line-start offset, or the text length for the end), keeping their
    /// document order. One undoable step; a move that changes nothing
    /// records nothing. Returns the byte offset the first moved block starts
    /// at afterwards.
    pub fn move_blocks(
        &mut self,
        ranges: &[Range<usize>],
        target: usize,
        cursor_before: usize,
        now_ms: u64,
    ) -> usize {
        match ranges {
            [] => return floor_boundary(&self.text, cursor_before),
            [only] => return self.move_block(only.clone(), target, cursor_before, now_ms),
            _ => {}
        }
        let trailing_nl = self.text.ends_with('\n');
        let mut lines: Vec<String> = self.text.split('\n').map(str::to_string).collect();
        if trailing_nl {
            lines.pop();
        }
        let moved_flags = self.block_line_flags(ranges, lines.len());
        let target = floor_boundary(&self.text, target);
        let dst_line = if target >= self.text.len() {
            lines.len()
        } else {
            self.text[..target].matches('\n').count()
        };
        // The insert position among the lines that stay put: dragged lines
        // above the target no longer count.
        let dst = moved_flags[..dst_line.min(lines.len())].iter().filter(|d| !**d).count();
        let moved: Vec<String> = lines
            .iter()
            .zip(&moved_flags)
            .filter(|(_, d)| **d)
            .map(|(l, _)| l.clone())
            .collect();
        let mut remaining: Vec<String> = lines
            .into_iter()
            .zip(&moved_flags)
            .filter(|(_, d)| !**d)
            .map(|(l, _)| l)
            .collect();
        remaining.splice(dst..dst, moved);
        let mut new_text = remaining.join("\n");
        if trailing_nl {
            new_text.push('\n');
        }
        let new_start: usize = remaining.iter().take(dst).map(|l| l.len() + 1).sum();
        self.apply_rewrite(&new_text, cursor_before, now_ms);
        new_start
    }

    /// Remove several whole-line blocks (ranges as [`crate::block_range`]
    /// returns, non-overlapping, in document order), each taking its line
    /// ending with it. One undoable step. Returns the cursor position after
    /// the edit.
    pub fn remove_blocks(
        &mut self,
        ranges: &[Range<usize>],
        cursor_before: usize,
        now_ms: u64,
    ) -> usize {
        let trailing_nl = self.text.ends_with('\n');
        let mut lines: Vec<String> = self.text.split('\n').map(str::to_string).collect();
        if trailing_nl {
            lines.pop();
        }
        let removed_flags = self.block_line_flags(ranges, lines.len());
        let remaining: Vec<String> = lines
            .into_iter()
            .zip(&removed_flags)
            .filter(|(_, d)| !**d)
            .map(|(l, _)| l)
            .collect();
        let mut new_text = remaining.join("\n");
        if trailing_nl && !remaining.is_empty() {
            new_text.push('\n');
        }
        self.apply_rewrite(&new_text, cursor_before, now_ms)
    }

    /// Which line indices the byte ranges cover, each range extended to
    /// whole lines the way [`Self::move_block`] treats its span.
    fn block_line_flags(&self, ranges: &[Range<usize>], line_count: usize) -> Vec<bool> {
        let mut flags = vec![false; line_count];
        for range in ranges {
            let start = floor_boundary(&self.text, range.start.min(range.end));
            let block_start = self.text[..start].rfind('\n').map_or(0, |i| i + 1);
            let end = floor_boundary(&self.text, range.end.min(self.text.len())).max(start);
            let block_end = self.text[end..].find('\n').map_or(self.text.len(), |i| end + i);
            let first = self.text[..block_start].matches('\n').count();
            let count = self.text[block_start..block_end].matches('\n').count() + 1;
            for flag in flags.iter_mut().skip(first).take(count) {
                *flag = true;
            }
        }
        flags
    }

    /// Replace the whole text with `new_text` as one undo step, recording
    /// only the region that actually changed. Identical texts record
    /// nothing. Returns the cursor position after the edit.
    fn apply_rewrite(&mut self, new_text: &str, cursor_before: usize, now_ms: u64) -> usize {
        let old_len = self.text.len();
        let mut prefix = self
            .text
            .bytes()
            .zip(new_text.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        while !self.text.is_char_boundary(prefix) || !new_text.is_char_boundary(prefix) {
            prefix -= 1;
        }
        let mut suffix = self
            .text
            .bytes()
            .rev()
            .zip(new_text.bytes().rev())
            .take_while(|(a, b)| a == b)
            .count()
            .min(old_len - prefix)
            .min(new_text.len() - prefix);
        while !self.text.is_char_boundary(old_len - suffix)
            || !new_text.is_char_boundary(new_text.len() - suffix)
        {
            suffix -= 1;
        }
        self.edit_with_kind(
            prefix..old_len - suffix,
            &new_text[prefix..new_text.len() - suffix],
            cursor_before,
            now_ms,
            GroupKind::Other,
        )
    }

    /// Absorb the file's current content into the buffer without writing:
    /// the merge path for watcher events landing mid-edit and for saves over
    /// a changed file. After this, `text()` holds the merge and the baseline
    /// is `disk`, so a subsequent clean save writes exactly the merge.
    /// The change is never an undo step: undo takes back only what was done
    /// here. Returns the cursor, moved with its text, and any conflicting
    /// local hunks the caller must surface.
    pub fn reconcile(&mut self, disk: &str, cursor: usize) -> (usize, Vec<String>) {
        let done = self
            .try_reconcile(disk, cursor, |_| Ok::<_, std::convert::Infallible>(()))
            .unwrap_or_else(|never| match never {});
        (done.cursor, done.conflicts)
    }

    /// Preserve the full local text before applying a conflicting merge.
    /// If preservation fails, text, baseline, and undo history stay unchanged.
    pub fn try_reconcile<E>(
        &mut self,
        disk: &str,
        cursor: usize,
        preserve: impl FnOnce(&str) -> Result<(), E>,
    ) -> Result<Reconciled, E> {
        if disk == self.baseline {
            return Ok(self.reconciled(cursor, Vec::new(), PositionMap::default()));
        }
        if self.seeded {
            // The file changed under an untouched seed. Still blank: keep
            // showing the seed over the new baseline. Real content: the day
            // is no longer blank, the seed bows out, and the disk side is
            // adopted wholesale — nothing typed exists to conflict with.
            self.baseline = disk.to_string();
            let mut positions = PositionMap::default();
            if !disk.trim().is_empty() {
                positions = PositionMap::between(&self.text, disk);
                self.text = disk.to_string();
                self.revision += 1;
                self.seeded = false;
                self.seed = None;
                self.undo.clear();
                self.redo.clear();
            }
            return Ok(self.reconciled(cursor, Vec::new(), positions));
        }
        let arrived = self.baseline.trim().is_empty() && !disk.trim().is_empty();
        let (text, conflicts) = match self.seed.take_if(|_| arrived) {
            // The day was blank when the user typed over its seed: their
            // lines go into the real note, the seed's own do not.
            Some(seed) => (adopt_seeded(&seed, &self.text, disk), Vec::new()),
            None => {
                let merged = merge3(&self.baseline, disk, &self.text);
                if !merged.conflicts.is_empty() {
                    preserve(&self.text)?;
                }
                (merged.text, merged.conflicts)
            }
        };
        let mut positions = PositionMap::default();
        if text != self.text {
            positions = PositionMap::between(&self.text, &text);
            let change = ChangedLines::between(&self.text, &text);
            self.text = text;
            self.revision += 1;
            self.redo.clear();
            self.rebase_undo(change);
        }
        self.baseline = disk.to_string();
        Ok(self.reconciled(cursor, conflicts, positions))
    }

    fn reconciled(
        &self,
        cursor: usize,
        conflicts: Vec<String>,
        positions: PositionMap,
    ) -> Reconciled {
        let cursor = floor_boundary(&self.text, positions.map(cursor));
        Reconciled { cursor, conflicts, positions }
    }
}

/// The one block of whole lines that differs between two texts: bytes
/// `start..old_end` of the old became `start..new_end` of the new.
struct ChangedLines {
    start: usize,
    old_end: usize,
    new_end: usize,
    /// The block begins at the start of a line. Otherwise it begins at the
    /// end of a last line that has no newline of its own, and one side of it
    /// opens with that newline.
    opens_line: bool,
}

impl ChangedLines {
    fn between(old: &str, new: &str) -> Self {
        let (a, b): (Vec<&str>, Vec<&str>) =
            (old.split('\n').collect(), new.split('\n').collect());
        let shorter = a.len().min(b.len());
        let above = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
        let below = a
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take(shorter - above)
            .take_while(|(x, y)| x == y)
            .count();
        let opens_line = above < shorter || below > 0;
        let start = line_offset(&a, above) - usize::from(!opens_line);
        let tail: usize = a[a.len() - below..].iter().map(|l| l.len() + 1).sum();
        // The last line carries no newline, so the tail counts one too many.
        let tail = tail.saturating_sub(1);
        Self { start, old_end: old.len() - tail, new_end: new.len() - tail, opens_line }
    }

    /// Whether the change lies before the text `op` inserted (so the op
    /// moves with it) or after it; `None` when they touch the same lines.
    fn is_before(&self, op: &EditOp) -> Option<bool> {
        let end = op.at + op.inserted.len();
        if op.at >= self.old_end && (end > self.start || self.opens_line) {
            Some(true)
        } else if end <= self.start {
            Some(false)
        } else {
            None
        }
    }

    /// Where a position beside the change goes. `follows` settles the one
    /// that sits exactly at it.
    fn shift(&self, at: usize, follows: bool) -> usize {
        if at > self.old_end || (at == self.old_end && follows) {
            at - self.old_end + self.new_end
        } else {
            at
        }
    }

    /// Text above the change went from `old` bytes long to `new`.
    fn resize_before(&mut self, old: usize, new: usize) {
        for at in [&mut self.start, &mut self.old_end, &mut self.new_end] {
            *at = *at - old + new;
        }
    }

    /// Whether the change's new lines are still lines of their own in `text`,
    /// not run together with what is around them; for a removal, whether the
    /// lines it left on either side are.
    fn stands_alone(&self, text: &str) -> bool {
        let (Some(above), Some(own), Some(below)) = (
            text.get(..self.start),
            text.get(self.start..self.new_end),
            text.get(self.new_end..),
        ) else {
            return false;
        };
        let apart = |upper: &str, lower: &str| {
            upper.is_empty() || lower.is_empty() || upper.ends_with('\n') || lower.starts_with('\n')
        };
        if own.is_empty() { apart(above, below) } else { apart(above, own) && apart(own, below) }
    }
}

/// Byte offset of line `ix` in a text split into `lines` at its newlines.
fn line_offset(lines: &[&str], ix: usize) -> usize {
    lines.iter().take(ix).map(|l| l.len() + 1).sum()
}

/// Where the positions of one text have gone in the text that replaced it.
/// The default leaves every position where it is.
#[derive(Default)]
pub struct PositionMap(Option<ReplacedText>);

struct ReplacedText {
    old: String,
    new: String,
    /// For each line of `old`, the line of `new` it still stands as.
    partners: Vec<Option<usize>>,
}

impl PositionMap {
    pub fn between(old: &str, new: &str) -> Self {
        if old == new {
            return Self::default();
        }
        let (a, b): (Vec<&str>, Vec<&str>) =
            (old.split('\n').collect(), new.split('\n').collect());
        let mut partners = vec![None; a.len()];
        for (i, j) in lcs_pairs(&a, &b) {
            partners[i] = Some(j);
        }
        Self(Some(ReplacedText { old: old.to_string(), new: new.to_string(), partners }))
    }

    /// The new place of byte `at`: the same column of the same line; on a
    /// rewritten line, the same text; the start of what follows when the
    /// line is gone. Always a character boundary of the new text.
    pub fn map(&self, at: usize) -> usize {
        let Some(ReplacedText { old, new, partners }) = &self.0 else { return at };
        let at = floor_boundary(old, at);
        let (a, b): (Vec<&str>, Vec<&str>) =
            (old.split('\n').collect(), new.split('\n').collect());
        let line = old[..at].matches('\n').count();
        let col = at - line_offset(&a, line);
        if let Some(j) = partners[line] {
            return floor_boundary(new, line_offset(&b, j) + col);
        }
        // The run of rewritten lines this one sits in, on both sides.
        let (a_start, b_start) = partners[..line]
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, j)| Some((i + 1, (*j)? + 1)))
            .unwrap_or((0, 0));
        let (a_end, b_end) = partners
            .iter()
            .enumerate()
            .skip(line)
            .find_map(|(i, j)| Some((i, (*j)?)))
            .unwrap_or((a.len(), b.len()));
        let mapped = if a_end - a_start == b_end - b_start {
            let j = b_start + line - a_start;
            line_offset(&b, j) + map_column(a[line], b[j], col)
        } else {
            line_offset(&b, b_end)
        };
        floor_boundary(new, mapped)
    }

    /// [`Self::map`] for the end of a range, which stays with the text before
    /// it: past a line break, that is the line above, not the one below.
    pub fn map_end(&self, at: usize) -> usize {
        let mapped = self.map(at);
        match &self.0 {
            Some(ReplacedText { old, new, .. })
                if old[..floor_boundary(old, at)].ends_with('\n') =>
            {
                floor_boundary(new, self.map(at - 1) + 1).min(mapped)
            }
            _ => mapped,
        }
    }

    /// [`Self::map`] for a range whose text the caller relies on: `None` when
    /// that text no longer stands there.
    pub fn map_range(&self, range: &Range<usize>) -> Option<Range<usize>> {
        let mapped = self.map(range.start)..self.map_end(range.end);
        match &self.0 {
            Some(ReplacedText { old, new, .. }) => {
                let held = old.get(range.clone())?;
                (new.get(mapped.clone()) == Some(held)).then_some(mapped)
            }
            None => Some(mapped),
        }
    }
}

/// Where column `col` of a line goes when `old` is rewritten as `new`: text
/// before the changed part stays, text after it moves with it, and a column
/// inside it is held to its new end.
fn map_column(old: &str, new: &str, col: usize) -> usize {
    let same = |(x, y): &(char, char)| x == y;
    let bytes = |(x, _): (char, char)| x.len_utf8();
    let head: usize = old.chars().zip(new.chars()).take_while(same).map(bytes).sum();
    let tail: usize = old[head..]
        .chars()
        .rev()
        .zip(new[head..].chars().rev())
        .take_while(same)
        .map(bytes)
        .sum();
    if col >= old.len() - tail {
        new.len() - (old.len() - col)
    } else if col <= head {
        col
    } else {
        new.len() - tail
    }
}

/// Largest char boundary at or below `i`, clamped to the text.
fn floor_boundary(text: &str, mut i: usize) -> usize {
    i = i.min(text.len());
    while !text.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ScratchRoot;
    use std::fs;
    use std::path::{Path, PathBuf};

    #[test]
    fn typing_run_is_one_undo_step() {
        let mut b = NoteBuffer::new("ab");
        let c = b.edit(2..2, "c", 2, 1000);
        let c = b.edit(c..c, "d", c, 1200);
        b.edit(c..c, "e", c, 1400);
        assert_eq!(b.text(), "abcde");
        assert_eq!(b.undo(), Some(2));
        assert_eq!(b.text(), "ab");
        assert_eq!(b.redo(), Some(5));
        assert_eq!(b.text(), "abcde");
    }

    #[test]
    fn pause_or_newline_starts_a_new_step() {
        let mut b = NoteBuffer::new("");
        let c = b.edit(0..0, "a", 0, 1000);
        let c = b.edit(c..c, "b", c, 5000); // long pause
        b.edit(c..c, "\n", c, 5100); // newline never coalesces
        assert_eq!(b.text(), "ab\n");
        b.undo();
        assert_eq!(b.text(), "ab");
        b.undo();
        assert_eq!(b.text(), "a");
        b.undo();
        assert_eq!(b.text(), "");
    }

    #[test]
    fn backspace_run_coalesces() {
        let mut b = NoteBuffer::new("abcd");
        let c = b.edit(3..4, "", 4, 1000);
        let c = b.edit(2..3, "", c, 1100);
        b.edit(1..2, "", c, 1200);
        assert_eq!(b.text(), "a");
        assert_eq!(b.undo(), Some(4));
        assert_eq!(b.text(), "abcd");
    }

    #[test]
    fn selection_replace_is_its_own_step() {
        let mut b = NoteBuffer::new("hello world");
        b.edit(6..11, "", 11, 1000);
        b.edit(0..5, "goodbye", 5, 1050);
        assert_eq!(b.text(), "goodbye ");
        b.undo();
        assert_eq!(b.text(), "hello ");
        b.undo();
        assert_eq!(b.text(), "hello world");
    }

    #[test]
    fn break_undo_group_splits_a_typing_run() {
        let mut b = NoteBuffer::new("");
        let c = b.edit(0..0, "a", 0, 1000);
        b.break_undo_group();
        b.edit(c..c, "b", c, 1010);
        b.undo();
        assert_eq!(b.text(), "a");
    }

    #[test]
    fn edit_clamps_to_char_boundaries() {
        let mut b = NoteBuffer::new("aé b"); // é is 2 bytes at offset 1..3
        b.edit(2..2, "x", 2, 1000); // mid-character: clamps down to 1
        assert_eq!(b.text(), "axé b");
    }

    #[test]
    fn new_edit_clears_redo() {
        let mut b = NoteBuffer::new("");
        b.edit(0..0, "a", 0, 1000);
        b.undo();
        b.edit(0..0, "b", 0, 2000);
        assert_eq!(b.redo(), None);
        assert_eq!(b.text(), "b");
    }

    #[test]
    fn split_line_continues_a_task_list() {
        let mut b = NoteBuffer::new("* [ ] buy milk");
        let c = b.split_line(14, 1000);
        assert_eq!(b.text(), "* [ ] buy milk\n* [ ] ");
        assert_eq!(c, b.text().len());
    }

    #[test]
    fn split_line_on_bare_marker_clears_it() {
        let mut b = NoteBuffer::new("* [ ] task\n* [ ] ");
        let c = b.split_line(17, 1000);
        assert_eq!(b.text(), "* [ ] task\n");
        assert_eq!(c, 11);
    }

    #[test]
    fn split_line_mid_line_keeps_list_style_and_marker_intact() {
        let mut b = NoteBuffer::new("* buy milk");
        // Cursor inside the marker clamps to the content start.
        let c = b.split_line(1, 1000);
        assert_eq!(b.text(), "* \n* buy milk");
        assert_eq!(c, 5);
        // A genuine mid-content split carries the remainder onto the new
        // list line.
        let mut b = NoteBuffer::new("* buy milk");
        let c = b.split_line(5, 2000);
        assert_eq!(b.text(), "* buy\n*  milk");
        assert_eq!(c, 8);
    }

    #[test]
    fn split_line_at_heading_start_moves_the_whole_line() {
        let mut b = NoteBuffer::new("## Title\nbody");
        // Cursor at the heading's visible start (after the hashes): the
        // heading moves down intact instead of stranding "## " above.
        let c = b.split_line(3, 1000);
        assert_eq!(b.text(), "\n## Title\nbody");
        assert_eq!(c, 4);
        b.undo();
        assert_eq!(b.text(), "## Title\nbody");
    }

    #[test]
    fn split_line_mid_heading_still_splits() {
        let mut b = NoteBuffer::new("## Title");
        let c = b.split_line(5, 1000);
        assert_eq!(b.text(), "## Ti\ntle");
        assert_eq!(c, 6);
    }

    #[test]
    fn split_line_at_end_of_bare_heading_opens_a_line_below() {
        let mut b = NoteBuffer::new("## ");
        let c = b.split_line(3, 1000);
        assert_eq!(b.text(), "## \n");
        assert_eq!(c, 4);
    }

    #[test]
    fn split_line_at_quote_start_moves_the_whole_line() {
        let mut b = NoteBuffer::new("> quoted");
        let c = b.split_line(2, 1000);
        assert_eq!(b.text(), "\n> quoted");
        assert_eq!(c, 3);
    }

    #[test]
    fn split_line_plain_text_has_no_prefix() {
        let mut b = NoteBuffer::new("just a sentence");
        let c = b.split_line(15, 1000);
        assert_eq!(b.text(), "just a sentence\n");
        assert_eq!(c, 16);
    }

    #[test]
    fn split_is_undoable() {
        let mut b = NoteBuffer::new("* task");
        b.split_line(6, 1000);
        assert_eq!(b.text(), "* task\n* ");
        b.undo();
        assert_eq!(b.text(), "* task");
    }

    #[test]
    fn move_line_down_and_up() {
        let mut b = NoteBuffer::new("a\nb\nc\n");
        // Move "a" to sit where "c" starts.
        assert_eq!(b.move_line(0, 4, 0, 1000), 2);
        assert_eq!(b.text(), "b\na\nc\n");
        // Move "c" (now still at 4) to the top.
        assert_eq!(b.move_line(4, 0, 0, 2000), 0);
        assert_eq!(b.text(), "c\nb\na\n");
    }

    #[test]
    fn move_line_to_end_without_trailing_newline() {
        let mut b = NoteBuffer::new("a\nb\nc");
        assert_eq!(b.move_line(0, 5, 0, 1000), 4);
        assert_eq!(b.text(), "b\nc\na");
        // And the last line back to the top.
        let mut b = NoteBuffer::new("a\nb\nc");
        assert_eq!(b.move_line(4, 0, 0, 1000), 0);
        assert_eq!(b.text(), "c\na\nb");
    }

    #[test]
    fn move_line_onto_itself_is_a_no_op() {
        let mut b = NoteBuffer::new("a\nb\nc\n");
        assert_eq!(b.move_line(2, 2, 0, 1000), 2);
        // Dropping on the boundary just below is the same position.
        assert_eq!(b.move_line(2, 4, 0, 1000), 2);
        assert_eq!(b.text(), "a\nb\nc\n");
        assert_eq!(b.undo(), None);
    }

    #[test]
    fn move_line_is_one_undo_step() {
        let mut b = NoteBuffer::new("a\nb\nc\n");
        b.move_line(0, 6, 5, 1000);
        assert_eq!(b.text(), "b\nc\na\n");
        assert_eq!(b.undo(), Some(5));
        assert_eq!(b.text(), "a\nb\nc\n");
        assert!(b.redo().is_some());
        assert_eq!(b.text(), "b\nc\na\n");
    }

    #[test]
    fn move_block_down_and_up_with_children() {
        // "* a" and its two children move as one; "z" stays put.
        let mut b = NoteBuffer::new("* a\n\tone\n\ttwo\nz\nend\n");
        let block = 0..13; // "* a\n\tone\n\ttwo"
        assert_eq!(b.move_block(block, 16, 0, 1000), 2);
        assert_eq!(b.text(), "z\n* a\n\tone\n\ttwo\nend\n");
        // And back to the top.
        assert_eq!(b.move_block(2..15, 0, 0, 2000), 0);
        assert_eq!(b.text(), "* a\n\tone\n\ttwo\nz\nend\n");
    }

    #[test]
    fn move_block_with_interior_blank_line() {
        let mut b = NoteBuffer::new("* a\n\tone\n\n\ttwo\nz\n");
        let block = 0..14; // includes the interior blank
        assert_eq!(b.move_block(block, 17, 0, 1000), 2);
        assert_eq!(b.text(), "z\n* a\n\tone\n\n\ttwo\n");
    }

    #[test]
    fn move_block_to_end_without_trailing_newline() {
        let mut b = NoteBuffer::new("* a\n\tsub\nz");
        assert_eq!(b.move_block(0..8, 10, 0, 1000), 2);
        assert_eq!(b.text(), "z\n* a\n\tsub");
    }

    #[test]
    fn move_block_onto_itself_is_a_no_op() {
        let mut b = NoteBuffer::new("* a\n\tsub\nz\n");
        // Anywhere inside its own span, including the boundary just below.
        assert_eq!(b.move_block(0..8, 0, 0, 1000), 0);
        assert_eq!(b.move_block(0..8, 4, 0, 1000), 0);
        assert_eq!(b.move_block(0..8, 9, 0, 1000), 0);
        assert_eq!(b.text(), "* a\n\tsub\nz\n");
        assert_eq!(b.undo(), None);
    }

    #[test]
    fn move_block_is_one_undo_step() {
        let mut b = NoteBuffer::new("* a\n\tsub\nz\nend\n");
        b.move_block(0..8, 11, 5, 1000);
        assert_eq!(b.text(), "z\n* a\n\tsub\nend\n");
        assert_eq!(b.undo(), Some(5));
        assert_eq!(b.text(), "* a\n\tsub\nz\nend\n");
        assert!(b.redo().is_some());
        assert_eq!(b.text(), "z\n* a\n\tsub\nend\n");
    }

    #[test]
    fn move_block_of_one_line_matches_move_line() {
        let mut b = NoteBuffer::new("a\nb\nc\n");
        assert_eq!(b.move_block(0..1, 4, 0, 1000), 2);
        assert_eq!(b.text(), "b\na\nc\n");
    }

    #[test]
    fn move_blocks_gathers_disjoint_blocks_in_order() {
        // "* a" (with child) and "* c" travel together past "z".
        let mut b = NoteBuffer::new("* a\n\tsub\nx\n* c\nz\nend\n");
        let new_start = b.move_blocks(&[0..8, 11..14], 17, 0, 1000);
        assert_eq!(b.text(), "x\nz\n* a\n\tsub\n* c\nend\n");
        assert_eq!(new_start, 4);
        assert_eq!(&b.text()[new_start..new_start + 3], "* a");
    }

    #[test]
    fn move_blocks_to_end_and_to_top() {
        let mut b = NoteBuffer::new("a\nb\nc\nd");
        assert_eq!(b.move_blocks(&[0..1, 4..5], 7, 0, 1000), 4);
        assert_eq!(b.text(), "b\nd\na\nc");
        let mut b = NoteBuffer::new("a\nb\nc\nd");
        assert_eq!(b.move_blocks(&[2..3, 6..7], 0, 0, 1000), 0);
        assert_eq!(b.text(), "b\nd\na\nc");
    }

    #[test]
    fn move_blocks_is_one_undo_step() {
        let mut b = NoteBuffer::new("a\nb\nc\nd\n");
        b.move_blocks(&[0..1, 4..5], 8, 3, 1000);
        assert_eq!(b.text(), "b\nd\na\nc\n");
        assert_eq!(b.undo(), Some(3));
        assert_eq!(b.text(), "a\nb\nc\nd\n");
        assert!(b.redo().is_some());
        assert_eq!(b.text(), "b\nd\na\nc\n");
    }

    #[test]
    fn move_blocks_noop_records_nothing() {
        // Both blocks already sit together right where the target is.
        let mut b = NoteBuffer::new("a\nb\nc\n");
        b.move_blocks(&[0..1, 2..3], 0, 0, 1000);
        assert_eq!(b.text(), "a\nb\nc\n");
        assert_eq!(b.undo(), None);
    }

    #[test]
    fn remove_blocks_takes_lines_and_endings() {
        let mut b = NoteBuffer::new("* a\n\tsub\nkeep\n* c\n");
        b.remove_blocks(&[0..8, 14..17], 0, 1000);
        assert_eq!(b.text(), "keep\n");
        assert_eq!(b.undo(), Some(0));
        assert_eq!(b.text(), "* a\n\tsub\nkeep\n* c\n");
    }

    #[test]
    fn remove_blocks_at_eof_without_trailing_newline() {
        let mut b = NoteBuffer::new("keep\n* a\n\tsub");
        b.remove_blocks(&[5..13], 0, 1000);
        assert_eq!(b.text(), "keep");
    }

    #[test]
    fn remove_blocks_everything_leaves_empty() {
        let mut b = NoteBuffer::new("a\nb\n");
        b.remove_blocks(&[0..1, 2..3], 0, 1000);
        assert_eq!(b.text(), "");
        b.undo();
        assert_eq!(b.text(), "a\nb\n");
    }

    #[test]
    fn undo_stack_peeks_and_drops() {
        let mut b = NoteBuffer::new("");
        assert_eq!(b.last_undo_ms(), None);
        b.edit(0..0, "a", 0, 1000);
        b.break_undo_group();
        b.edit(1..1, "b", 1, 2000);
        assert_eq!(b.last_undo_ms(), Some(2000));
        b.undo();
        assert_eq!(b.last_undo_ms(), Some(1000));
        assert_eq!(b.last_redo_ms(), Some(2000));
        // Dropping the record keeps the text but forgets the step.
        b.drop_last_undo();
        assert_eq!(b.text(), "a");
        assert_eq!(b.last_undo_ms(), None);
        assert_eq!(b.undo(), None);
    }

    #[test]
    fn reconcile_with_unchanged_disk_is_a_no_op() {
        let mut b = NoteBuffer::new("a\n");
        b.edit(2..2, "b", 2, 1000);
        let (cursor, conflicts) = b.reconcile("a\n", 3);
        assert_eq!(cursor, 3);
        assert!(conflicts.is_empty());
        assert_eq!(b.text(), "a\nb");
        assert!(b.is_dirty());
    }

    #[test]
    fn reconcile_absorbs_external_append_while_typing() {
        let mut b = NoteBuffer::new("top\nbottom\n");
        b.edit(0..3, "TOP", 3, 1000);
        let (_, conflicts) = b.reconcile("top\nbottom\n* agent line\n", 3);
        assert!(conflicts.is_empty());
        assert_eq!(b.text(), "TOP\nbottom\n* agent line\n");
        // Our edit is still pending relative to the new baseline.
        assert!(b.is_dirty());
        assert_eq!(b.baseline(), "top\nbottom\n* agent line\n");
    }

    #[test]
    fn reconcile_collision_keeps_disk_and_reports_ours() {
        let mut b = NoteBuffer::new("line\n");
        b.edit(0..4, "line ours", 4, 1000);
        let (_, conflicts) = b.reconcile("line disk\n", 9);
        assert_eq!(b.text(), "line disk\n");
        assert_eq!(conflicts, vec!["line ours".to_string()]);
        assert!(!b.is_dirty());
    }

    #[test]
    fn reconcile_is_never_an_undo_step() {
        let mut b = NoteBuffer::new("a\nb\n");
        b.edit(0..1, "A", 1, 1000);
        b.reconcile("a\nb\nagent\n", 1);
        assert_eq!(b.text(), "A\nb\nagent\n");
        assert_eq!(b.last_undo_ms(), Some(1000));
        b.undo();
        assert_eq!(b.text(), "a\nb\nagent\n");
        assert_eq!(b.undo(), None);
        assert_eq!(b.text(), "a\nb\nagent\n");
    }

    #[test]
    fn typing_on_the_last_line_during_an_append_keeps_both() {
        let mut b = NoteBuffer::new("a\n");
        b.edit(2..2, "typed", 2, 1000);
        let (_, conflicts) = b.reconcile("a\nagent\n", 7);
        assert_eq!(b.text(), "a\nagent\ntyped");
        assert!(conflicts.is_empty());
        assert!(b.is_dirty());
    }

    #[test]
    fn seeded_buffer_only_saves_after_a_real_edit() {
        let mut b = NoteBuffer::with_seed("", "## Tasks\n\n## Notes\n");
        assert!(!b.is_dirty());
        b.edit(9..9, "* call the bank\n", 9, 1000);
        assert!(b.is_dirty());
    }

    #[test]
    fn typing_into_a_seeded_day_survives_reconcile_with_the_empty_file() {
        // A pre-created empty daily file: the template renders as a seed
        // while disk holds "". Saving must not read the seed lines as
        // externally deleted and move the typed text into conflicts.
        let mut b = NoteBuffer::with_seed("", "## Tasks\n\n## Notes\n");
        b.edit(9..9, "* call the bank\n", 9, 1000);
        let (_, conflicts) = b.reconcile("", 25);
        assert!(conflicts.is_empty());
        assert_eq!(b.text(), "## Tasks\n* call the bank\n\n## Notes\n");
        assert!(b.is_dirty());
    }

    #[test]
    fn seeded_buffer_adopts_external_content_without_conflicts() {
        let mut b = NoteBuffer::with_seed("", "## Tasks\n\n## Notes\n");
        let (_, conflicts) = b.reconcile("* captured\n", 0);
        assert!(conflicts.is_empty());
        assert_eq!(b.text(), "* captured\n");
        assert!(!b.is_dirty());
    }

    #[test]
    fn seeded_buffer_keeps_the_seed_over_a_still_blank_rewrite() {
        let mut b = NoteBuffer::with_seed("", "## Tasks\n");
        let (_, conflicts) = b.reconcile("\n", 0);
        assert!(conflicts.is_empty());
        assert_eq!(b.text(), "## Tasks\n");
        assert_eq!(b.baseline(), "\n");
        assert!(!b.is_dirty());
    }

    #[test]
    fn revision_counts_text_changes_only() {
        let mut b = NoteBuffer::new("a\n");
        assert_eq!(b.revision(), 0);
        b.edit(2..2, "b", 2, 1000);
        assert_eq!(b.revision(), 1);
        // Reads and a successful save leave the text alone.
        assert_eq!(b.text(), "a\nb");
        b.mark_saved();
        assert_eq!(b.revision(), 1);
        // An edit that replaces nothing with nothing is not a change.
        b.edit(1..1, "", 1, 1100);
        assert_eq!(b.revision(), 1);
        assert_eq!(b.undo(), Some(2));
        assert_eq!(b.revision(), 2);
        // Nothing left to undo, nothing to bump.
        assert_eq!(b.undo(), None);
        assert_eq!(b.revision(), 2);
    }

    #[test]
    fn save_cycle_round_trips() {
        let mut b = NoteBuffer::new("a\n");
        b.edit(2..2, "b\n", 2, 1000);
        assert!(b.is_dirty());
        // Clean save path: disk still equals baseline, caller writes text().
        let (_, conflicts) = b.reconcile("a\n", 4);
        assert!(conflicts.is_empty());
        b.mark_saved();
        assert!(!b.is_dirty());
        assert_eq!(b.baseline(), "a\nb\n");
    }

    // --- outside changes and the undo record -------------------------------

    const DAY: &str = "### Todays Tasks\n* one\n\n### Daily Notes\nRang the plumber\n";

    fn save(path: &Path, b: &mut NoteBuffer, cursor: usize) -> crate::DocumentSave {
        let recovery = path.parent().unwrap().join("recovery");
        crate::DocumentLifecycle::new(recovery).save_buffer(path, b, cursor, false)
    }

    fn reload(path: &Path, b: &mut NoteBuffer, cursor: usize) -> usize {
        b.reconcile(&fs::read_to_string(path).unwrap(), cursor).0
    }

    #[test]
    fn f1_a_caret_stays_with_its_text_when_a_line_lands_above() {
        let mut b = NoteBuffer::new("a\nb\n");
        assert_eq!(b.reconcile("new\na\nb\n", 4).0, 8, "the end of the note");
        let mut b = NoteBuffer::new("a\nb\n");
        assert_eq!(b.reconcile("new\na\nb\n", 3).0, 7, "after b");
        // The caret's own line is rewritten around it.
        let mut b = NoteBuffer::new("x\n* call Sam\n");
        let (at, _) = b.reconcile("x\n* [x] call Sam\n", 6);
        assert_eq!(&b.text()[at..], "ll Sam\n");
    }

    #[test]
    fn f1_b_the_rest_of_a_word_lands_where_he_was_typing() {
        let root = ScratchRoot::new("caret-word");
        let path = root.write("Calendar/20261224.md", DAY);
        let mut b = NoteBuffer::new(DAY);
        let c = b.edit(DAY.len()..DAY.len(), "about the boi", DAY.len(), 1000);
        crate::append_to_section(&path, "Todays Tasks", "* Call Sam back").unwrap();
        let saved = save(&path, &mut b, c);
        assert!(saved.saved && saved.change.conflict_copy.is_none());
        let c = saved.change.cursor;
        let c = b.edit(c..c, "ler", c, 1400);
        save(&path, &mut b, c);
        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.contains("### Daily Notes\n"), "{disk}");
        assert!(disk.contains("about the boiler"), "{disk}");
    }

    #[test]
    fn f2_undo_takes_back_his_own_line_not_the_agents() {
        let root = ScratchRoot::new("undo-own");
        let path = root.write("Calendar/20261224.md", DAY);
        let mut b = NoteBuffer::new(DAY);
        let c = b.edit(DAY.len()..DAY.len(), "my line\n", DAY.len(), 1000);
        save(&path, &mut b, c);
        crate::append_to_section(&path, "Todays Tasks", "* agent line").unwrap();
        reload(&path, &mut b, c);
        let c = b.undo().unwrap();
        save(&path, &mut b, c);
        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.contains("* agent line"), "undo deleted the agent's line: {disk}");
        assert!(!disk.contains("my line"), "undo did not take back his own line: {disk}");
    }

    #[test]
    fn f2_b_a_note_only_open_never_typed_in() {
        let mut b = NoteBuffer::new("a\n");
        b.reconcile("a\nagent\n", 0);
        b.undo();
        assert_eq!(b.text(), "a\nagent\n");
        assert!(!b.is_dirty());
    }

    #[test]
    fn a_dropped_record_never_replays_older_steps() {
        let mut b = NoteBuffer::new("14:00 call\n");
        b.reconcile("14:00 - 14:45 call\n", 0);
        b.reconcile("14:00 call\n", 0);
        b.drop_last_undo();
        b.undo();
        assert_eq!(b.text(), "14:00 call\n");
    }

    /// The app's two histories over one open note: the buffer's own steps,
    /// and timeline drags `(ms, line index, before, after)` made on disk.
    struct TwoHistories {
        path: PathBuf,
        b: NoteBuffer,
        cursor: usize,
        drags: Vec<(u64, usize, String, String)>,
    }

    impl TwoHistories {
        fn new(root: &ScratchRoot, text: &str) -> Self {
            let path = root.write("Calendar/20261224.md", text);
            Self { path, b: NoteBuffer::new(text), cursor: 0, drags: Vec::new() }
        }

        fn flush(&mut self) {
            self.cursor = save(&self.path, &mut self.b, self.cursor).change.cursor;
        }

        fn reload(&mut self) {
            self.cursor = reload(&self.path, &mut self.b, self.cursor);
        }

        fn retime(
            &mut self,
            ms: u64,
            idx: usize,
            before: &str,
            start: (u32, u32),
            end: Option<(u32, u32)>,
        ) {
            let time = |(h, m)| chrono::NaiveTime::from_hms_opt(h, m, 0).unwrap();
            let after = crate::retime_line(before, time(start), end.map(time)).unwrap();
            self.flush();
            let idx =
                crate::replace_line_on_disk(&self.path, idx, before, &after).unwrap().unwrap();
            self.drags.push((ms, idx, before.into(), after));
            self.reload();
        }

        /// Whether the chord took back a drag rather than a buffer step.
        fn undo(&mut self) -> bool {
            let newest = self.b.last_undo_ms().max(self.b.forgotten_undo_ms());
            let drag = self.drags.pop_if(|d| newest.is_none_or(|ms| d.0 > ms));
            if let Some((_, idx, before, after)) = drag {
                self.flush();
                crate::replace_line_on_disk(&self.path, idx, &after, &before).unwrap();
                self.reload();
                return true;
            }
            if let Some(cursor) = self.b.undo() {
                self.cursor = cursor;
            }
            false
        }
    }

    #[test]
    fn f3b_retime_shorter_then_undo_twice() {
        let root = ScratchRoot::new("retime-shorter");
        let text = "### Todays Tasks\n* 14:00 - 15:00 dentist\n";
        let mut w = TwoHistories::new(&root, text);
        w.retime(5000, 1, "* 14:00 - 15:00 dentist", (9, 0), Some((10, 0)));
        w.undo();
        w.undo();
        w.flush();
        assert_eq!(w.b.text(), text);
        assert_eq!(fs::read_to_string(&w.path).unwrap(), text);
    }

    #[test]
    fn f3c_cmd_z_after_an_agent_write_undoes_his_typing_not_an_old_drag() {
        let root = ScratchRoot::new("typing-not-drag");
        let mut w = TwoHistories::new(&root, "* 14:00 dentist\nnotes\n");
        w.retime(1000, 0, "* 14:00 dentist", (16, 0), None);
        let end = w.b.text().len();
        w.cursor = w.b.edit(end..end, "typed later", end, 9000);
        w.flush();
        crate::append_line(&w.path, "* agent").unwrap();
        w.reload();
        assert!(!w.undo(), "the old drag was undone instead of the typing");
        assert!(w.b.text().contains("16:00"));
        assert!(!w.b.text().contains("typed later"));
        assert!(w.b.text().contains("* agent"));
    }

    #[test]
    fn f3d_dropping_a_merge_step_that_was_already_there() {
        let mut b = NoteBuffer::new("aaa\nbbb\n");
        b.edit(7..7, " typed", 7, 500);
        b.mark_saved();
        b.reconcile("agent line\naaa\nbbb typed\n", 13);
        b.undo();
        assert_eq!(b.text(), "agent line\naaa\nbbb\n");
    }

    #[test]
    fn f3d_an_unrecorded_block_removal_whose_undo_was_refused() {
        let mut b = NoteBuffer::new("* moved task\nsecond\nthird\n");
        b.edit(19..19, " typed", 19, 500);
        b.remove_blocks(&[0..12], 0, 1000);
        b.drop_last_undo();
        b.undo();
        assert_eq!(b.text(), "second\nthird\n");
    }

    #[test]
    fn f1_a_b_timeline() {
        for (text, start, end) in [
            ("14:00 call\n", (14, 0), Some((14, 45))),
            ("* 10:00 call\n* next\n", (9, 0), None),
        ] {
            let root = ScratchRoot::new("timeline");
            let mut w = TwoHistories::new(&root, text);
            w.retime(1000, 0, text.lines().next().unwrap(), start, end);
            assert_ne!(w.b.text(), text);
            assert!(w.undo());
            assert_eq!(w.b.text(), text);
            w.undo();
            assert_eq!(w.b.text(), text, "the second undo changes nothing");
        }
    }

    /// The buffer and disk halves of dragging `line` onto tomorrow's note.
    /// Returns tomorrow's note and the line's index in today's.
    fn drag_away(
        b: &mut NoteBuffer,
        today: &Path,
        root: &ScratchRoot,
        line: &str,
        ms: u64,
    ) -> (PathBuf, usize) {
        let range = crate::block_range(b.text(), b.text().find(line).unwrap());
        let block = b.text()[range.clone()].to_string();
        let idx = b.text()[..range.start].matches('\n').count();
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
        let tomorrow = crate::insert_block_at_top(&root.0, day, &block, "off").unwrap();
        b.remove_blocks(&[range], 0, ms);
        b.drop_last_undo();
        save(today, b, 0);
        (tomorrow, idx)
    }

    #[test]
    fn f1_c_lost_task() {
        let root = ScratchRoot::new("lost-task");
        let text = "* a\n* moved task\n* z\n";
        let today = root.write("Calendar/20261224.md", text);
        let mut b = NoteBuffer::new(text);
        let (tomorrow, idx) = drag_away(&mut b, &today, &root, "* moved task", 1000);
        let end = b.text().len();
        b.edit(end..end, "typed\n", end, 5000);
        save(&today, &mut b, 0);
        crate::append_line(&today, "* agent line").unwrap();
        reload(&today, &mut b, 0);
        // The drag is taken back on disk, then folded into the open note.
        crate::remove_block_lines(&tomorrow, "* moved task").unwrap().unwrap();
        crate::insert_block_at_line(&today, idx, "* moved task").unwrap();
        reload(&today, &mut b, 0);
        b.undo();
        assert_eq!(b.text(), "* a\n* moved task\n* z\n* agent line\n");
    }

    #[test]
    fn f1_d_refused_vault_undo() {
        let root = ScratchRoot::new("refused-undo");
        let text = "* a\n* moved task\n* z\n";
        let today = root.write("Calendar/20261224.md", text);
        let mut b = NoteBuffer::new(text);
        b.edit(text.len()..text.len(), "typed line", text.len(), 500);
        let (tomorrow, _) = drag_away(&mut b, &today, &root, "* moved task", 1000);
        crate::replace_line_on_disk(&tomorrow, 0, "* moved task", "* [x] moved task")
            .unwrap()
            .unwrap();
        assert_eq!(crate::remove_block_lines(&tomorrow, "* moved task").unwrap(), None);
        b.undo();
        assert_eq!(b.text(), "* a\n* z\n");
    }

    #[test]
    fn f1_fix_check_misses_deletions() {
        for (text, undone) in [
            ("* a\n* moved task\n* z end\n", "* a\n* z end\n"),
            (
                "* a\n* moved task\n* z end\n* one more line here\n",
                "* a\n* z end\n* one more line here\n",
            ),
        ] {
            let mut b = NoteBuffer::new(text);
            let at = text.find(" end").unwrap();
            b.edit(at..at + 4, "", at + 4, 500);
            let range = crate::block_range(b.text(), 4);
            b.remove_blocks(&[range], 0, 1000);
            b.drop_last_undo();
            b.undo();
            assert_eq!(b.text(), undone);
        }
    }

    #[test]
    fn f5_a_real_note_arriving_under_an_edited_seed() {
        let seed = "### Todays Tasks\n\n### Daily Notes\n\n";
        let real = "### Plan\n- p\n\n### Todays Tasks\n* t1\n\n### Daily Notes\n";
        let root = ScratchRoot::new("seed-arrival");
        let path = root.0.join("Calendar/20261225.md");
        let mut b = NoteBuffer::with_seed("", seed);
        let c = b.edit(seed.len() - 1..seed.len() - 1, "typed", seed.len() - 1, 1000);
        fs::write(&path, real).unwrap();
        let out = save(&path, &mut b, c);
        assert!(out.change.conflict_copy.is_none());
        let disk = fs::read_to_string(&path).unwrap();
        assert_eq!(disk, format!("{real}typed\n"));
        assert_eq!(&disk[..out.change.cursor], format!("{real}typed"));
    }

    #[test]
    fn dropping_a_removed_line_keeps_the_typing_on_the_line_below() {
        // The two lines open alike, so the shortest byte difference would
        // reach into the line that was typed.
        let mut b = NoteBuffer::new("* call Sam\n");
        b.edit(11..11, "* call Bob", 11, 500);
        b.remove_blocks(&[0..10], 0, 1000);
        b.drop_last_undo();
        assert_eq!(b.text(), "* call Bob");
        assert_eq!(b.last_undo_ms(), Some(500));
        assert_eq!(b.forgotten_undo_ms(), None, "the dropped record itself is not forgotten work");
        b.undo();
        assert_eq!(b.text(), "");
    }

    #[test]
    fn a_step_on_a_line_the_outside_rewrote_is_forgotten_with_everything_older() {
        let mut b = NoteBuffer::new("a\nb\nc\n");
        b.edit(5..5, "1", 5, 1000);
        b.break_undo_group();
        b.edit(3..3, "2", 3, 2000);
        b.break_undo_group();
        b.edit(1..1, "3", 1, 3000);
        b.mark_saved();
        b.reconcile("a3\nB2\nc1\n", 0);
        assert_eq!(b.last_undo_ms(), Some(3000));
        assert_eq!(b.forgotten_undo_ms(), Some(2000));
        b.undo();
        assert_eq!(b.text(), "a\nB2\nc1\n");
        assert_eq!(b.undo(), None);
        b.redo();
        assert_eq!(b.text(), "a3\nB2\nc1\n");
    }

    #[test]
    fn undo_never_joins_an_outside_line_to_its_neighbours() {
        // A line split in two, with somebody else's line now in between.
        let mut b = NoteBuffer::new("ab\n");
        b.edit(1..1, "\n", 1, 1000);
        b.mark_saved();
        b.reconcile("a\nX\nb\n", 0);
        assert_eq!(b.undo(), None);
        assert_eq!(b.text(), "a\nX\nb\n");
        // The end of the last line deleted, then that line rewritten.
        let mut b = NoteBuffer::new("a\nb end");
        b.edit(3..7, "", 7, 1000);
        b.mark_saved();
        b.reconcile("a\nB", 0);
        assert_eq!(b.undo(), None);
        assert_eq!(b.text(), "a\nB");
    }

    #[test]
    fn a_step_recorded_on_another_text_is_forgotten_not_applied() {
        let mut b = NoteBuffer::new("one two\n");
        b.edit(3..7, "", 7, 1000);
        // A deletion always finds its own (empty) insertion in place.
        b.text = "six ten\n".into();
        assert_eq!(b.undo(), None);
        assert_eq!(b.text(), "six ten\n");
        assert_eq!(b.forgotten_undo_ms(), Some(1000));
        let mut b = NoteBuffer::new("one\n");
        b.edit(3..3, " two", 3, 1000);
        b.undo();
        b.text = "six\n".into();
        assert_eq!(b.redo(), None);
        assert_eq!(b.text(), "six\n");
    }

    #[test]
    fn positions_move_with_their_text() {
        let map = |old: &str, new: &str, at: usize| PositionMap::between(old, new).map(at);
        // The line is gone: the start of what follows, or the end.
        assert_eq!(map("a\ngone\nb\n", "a\nb\n", 4), 2);
        assert_eq!(map("a\ngone", "a", 5), 1);
        // One line became two: no column to keep.
        assert_eq!(map("a\nold\nb\n", "a\nx\ny\nb\n", 3), 6);
        // Inside the part that was rewritten: its new end.
        assert_eq!(map("at 14:00 call\n", "at 9:30 call\n", 6), 6);
        assert_eq!(map("at 14:00 call\n", "at 9:30 call\n", 2), 2);
        assert_eq!(map("at 14:00 call\n", "at 9:30 call\n", 13), 12);
        // Never inside a character, however far out the position was.
        assert_eq!(map("£\n", "a£\n", 1), 1);
        assert_eq!(map("a", "é", 99), 2);
        let moved = PositionMap::between("one\ntwo\n", "new\none\nTWO\n");
        assert_eq!(moved.map_range(&(0..3)), Some(4..7));
        assert_eq!(moved.map_range(&(4..7)), None, "that text is gone");
        // The end of a range stays with the line above it.
        let under = PositionMap::between("a\nb\n", "a\nnew\nb\n");
        assert_eq!((under.map(2), under.map_end(2)), (6, 2));
        assert_eq!(under.map_range(&(0..2)), Some(0..2));
        let gone = PositionMap::between("a\nx\ny\nb\n", "a\nb\n");
        assert_eq!(gone.map_end(6), 2);
    }

    #[test]
    fn a_seed_is_let_go_at_the_first_save() {
        let mut b = NoteBuffer::with_seed("", "## Tasks\n");
        b.edit(9..9, "mine\n", 9, 1000);
        b.mark_saved();
        // Clearing the note and refilling it elsewhere is an ordinary merge.
        let (_, conflicts) = b.reconcile("", 0);
        assert!(conflicts.is_empty());
        b.reconcile("## Tasks\ntheirs\n", 0);
        assert_eq!(b.text(), "## Tasks\ntheirs\n");
        // An untouched seed maps positions too.
        let mut b = NoteBuffer::with_seed("", "## Tasks\n\n## Notes\n");
        let (at, _) = b.reconcile("intro\n## Tasks\n* t\n\n## Notes\n", 13);
        assert_eq!(&b.text()[at..], "Notes\n");
    }

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    /// Typing, deleting, saving, undoing and redoing while somebody else
    /// inserts, rewrites and deletes whole lines. Lines the outside wrote
    /// hold a `<`; the typing side never edits one, so every one of them has
    /// to stand, in order, until the outside itself changes it.
    #[test]
    fn random_editing_never_undoes_an_outside_line() {
        fn line_at(text: &str, at: usize) -> usize {
            text[..at].matches('\n').count()
        }
        fn outside(text: &str) -> Vec<String> {
            text.lines().filter(|l| l.contains('<')).map(str::to_string).collect()
        }
        let mut r = Rng(42);
        let (mut undone, mut merged) = (0, 0);
        for round in 0..1500 {
            let mut b = NoteBuffer::new("### T\n* one\n\n### N\ntext\n");
            let mut c = 5;
            let mut theirs: Vec<String> = Vec::new();
            for step in 0..30u64 {
                let ms = 1000 + step * 400;
                let own: Vec<Range<usize>> = {
                    let mut at = 0;
                    b.text()
                        .split('\n')
                        .map(|l| {
                            let line = at..at + l.len();
                            at = line.end + 1;
                            line
                        })
                        .filter(|l| !b.text()[l.clone()].contains('<'))
                        .collect()
                };
                match r.below(9) {
                    0..=2 if !own.is_empty() => {
                        let on_own = own.iter().any(|l| (l.start..=l.end).contains(&c));
                        if !on_own || r.below(3) == 0 {
                            c = own[r.below(own.len())].end;
                            b.break_undo_group();
                        }
                        let line = format!("\nline {round}-{step} ");
                        c = b.edit(c..c, ["x", "é", line.as_str()][r.below(3)], c, ms);
                    }
                    3 if !own.is_empty() => {
                        // The tail of a line of his own, or the whole line.
                        let line = own[r.below(own.len())].clone();
                        let whole = r.below(2) == 0 && line.end < b.text().len();
                        let range = if whole {
                            line.start..line.end + 1
                        } else {
                            line.start + line.len() / 2..line.end
                        };
                        c = b.edit(range, "", c, ms);
                    }
                    4 | 5 => {
                        if let Some(at) = b.undo() {
                            c = at;
                            undone += 1;
                        }
                    }
                    6 => {
                        if let Some(at) = b.redo() {
                            c = at;
                        }
                    }
                    _ => {
                        b.mark_saved();
                        let tag = format!("<{round}-{step}>");
                        let mut lines: Vec<String> =
                            b.text().split('\n').map(str::to_string).collect();
                        let before = line_at(b.text(), c);
                        let col = b.text()[..c].rsplit('\n').next().unwrap().to_string();
                        let at = r.below(lines.len());
                        let mut expected = before;
                        match r.below(4) {
                            0 if lines.len() > 1 => {
                                lines.remove(at);
                                expected -= usize::from(at < before);
                            }
                            1 => lines[at] = format!("{tag}{}", lines[at].replace('<', "")),
                            _ => {
                                lines.insert(at, tag);
                                expected += usize::from(at <= before);
                            }
                        }
                        let disk = lines.join("\n");
                        c = b.reconcile(&disk, c).0;
                        assert_eq!(b.text(), disk);
                        merged += 1;
                        // Blank lines are alike, so a caret on one may land
                        // on its neighbour.
                        if at != before && !col.is_empty() {
                            assert_eq!(line_at(&disk, c), expected, "caret left its line");
                            assert!(disk[..c].ends_with(&col), "caret left its column");
                        }
                        theirs = outside(&disk);
                    }
                }
                assert!(b.text().is_char_boundary(c));
                assert_eq!(outside(b.text()), theirs, "round {round}, step {step}");
                let now = b.text().to_string();
                let mut steps = 0;
                while b.undo().is_some() {
                    steps += 1;
                    assert_eq!(outside(b.text()), theirs, "round {round}, step {step}, undoing");
                }
                for _ in 0..steps {
                    assert!(b.redo().is_some());
                }
                assert_eq!(b.text(), now, "undo all, redo all");
            }
        }
        assert!(undone > 1000 && merged > 1000, "{undone} undos over {merged} merges");
    }
}
